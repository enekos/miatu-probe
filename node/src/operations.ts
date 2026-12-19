/**
 * Request labels: which operation the main thread was running when a CPU
 * sample was taken.
 *
 * `withOperation(name, fn)` runs `fn` in an `AsyncLocalStorage` context that
 * follows its callbacks and promises. The V8 profiler cannot ask for a label
 * at sample time, so the probe keeps a timeline instead: every time the main
 * thread starts or finishes running a callback, an `async_hooks` hook notes
 * the context's operation if it changed, with the same monotonic clock V8
 * stamps samples with (`process.hrtime`, microseconds). A sample takes the
 * operation in force at its timestamp.
 *
 * Accuracy, best effort:
 * - Synchronous work inside `withOperation` and every callback or `await`
 *   continuation that inherits its context is labelled.
 * - Native work started by an operation (a `zlib` or `crypto` call on the
 *   thread pool) is not main-thread CPU and is not sampled at all.
 * - Code that runs between hooks without a context (timers created outside
 *   any operation, the event loop itself) is unlabelled.
 * - The hook is installed only after the first `withOperation` call; it costs
 *   a few hundred nanoseconds per callback (promise hooks included), so an
 *   application that never labels pays nothing.
 */
import { AsyncLocalStorage, createHook, type AsyncHook } from 'node:async_hooks';

/** Distinct operation names kept; later ones share `(other)`. */
const MAX_OPERATIONS = 4096;
const MAX_NAME_LENGTH = 200;
const OVERFLOW_NAME = '(other)';
/** Transitions one window keeps; the rest of the window is unlabelled. */
export const MAX_TRANSITIONS = 1 << 20;
const NANOS_PER_MICRO = 1000n;

const storage = new AsyncLocalStorage<number>();
const ids = new Map<string, number>();
const names: string[] = [];

let hook: AsyncHook | undefined;
let recording = false;
let times = new Float64Array(1024);
let values = new Uint32Array(1024);
let length = 0;
let current = 0;
let overflowed = false;

function now(): number {
  return Number(process.hrtime.bigint() / NANOS_PER_MICRO);
}

function intern(name: string): number {
  const clipped = name.slice(0, MAX_NAME_LENGTH);
  const known = ids.get(clipped);
  if (known !== undefined) return known;
  const kept = names.length >= MAX_OPERATIONS ? OVERFLOW_NAME : clipped;
  const again = ids.get(kept);
  if (again !== undefined) return again;
  names.push(kept);
  ids.set(kept, names.length);
  return names.length;
}

/** The name of an operation id; `undefined` for 0. */
export function operationName(id: number): string | undefined {
  return id === 0 ? undefined : names[id - 1];
}

function note(id: number): void {
  if (!recording || id === current) return;
  current = id;
  if (length >= MAX_TRANSITIONS) {
    overflowed = true;
    return;
  }
  if (length === times.length) {
    const grownTimes = new Float64Array(times.length * 2);
    grownTimes.set(times);
    times = grownTimes;
    const grownValues = new Uint32Array(values.length * 2);
    grownValues.set(values);
    values = grownValues;
  }
  times[length] = now();
  values[length] = id;
  length++;
}

function ensureHook(): void {
  if (hook !== undefined) return;
  hook = createHook({
    before() {
      note(storage.getStore() ?? 0);
    },
    after() {
      note(0);
    },
  });
  hook.enable();
}

/**
 * Runs `fn` as the operation `name`: CPU samples of the main thread taken
 * while it, or anything it schedules, runs carry `operation=name`. Returns
 * what `fn` returns. Nesting keeps the outermost name.
 */
export function withOperation<T>(name: string, fn: () => T): T {
  const outer = storage.getStore();
  if (outer !== undefined) return fn();
  const id = intern(name);
  ensureHook();
  const previous = current;
  note(id);
  try {
    return storage.run(id, fn);
  } finally {
    note(previous);
  }
}

/** A window's transitions: `values[i]` is in force from `times[i]` (µs). */
export interface Timeline {
  readonly times: Float64Array;
  readonly values: Uint32Array;
  /** The operation in force before the first transition. */
  readonly initial: number;
  /** Transitions were lost: samples after the last one kept are unlabelled. */
  readonly overflowed: boolean;
}

export const EMPTY_TIMELINE: Timeline = {
  times: new Float64Array(0),
  values: new Uint32Array(0),
  initial: 0,
  overflowed: false,
};

let windowInitial = 0;

/** Starts noting transitions; the probe calls it when it starts profiling. */
export function startRecording(): void {
  recording = true;
  length = 0;
  overflowed = false;
  windowInitial = current;
}

export function stopRecording(): void {
  recording = false;
  length = 0;
}

/** Hands over the transitions noted since the last call and starts a new window. */
export function takeTimeline(): Timeline {
  if (length === 0 && windowInitial === 0 && current === 0 && !overflowed) {
    return EMPTY_TIMELINE;
  }
  const timeline: Timeline = {
    times: times.slice(0, length),
    values: values.slice(0, length),
    initial: windowInitial,
    overflowed,
  };
  length = 0;
  overflowed = false;
  windowInitial = current;
  return timeline;
}

/** The operation in force at `micros`. */
export function operationAt(timeline: Timeline, micros: number): number {
  const { times: at, values: ids } = timeline;
  if (at.length === 0) return timeline.overflowed ? 0 : timeline.initial;
  let low = 0;
  let high = at.length;
  while (low < high) {
    const middle = (low + high) >>> 1;
    if ((at[middle] ?? 0) <= micros) low = middle + 1;
    else high = middle;
  }
  if (low === 0) return timeline.initial;
  if (timeline.overflowed && low === at.length) return 0;
  return ids[low - 1] ?? 0;
}
