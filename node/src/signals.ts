/**
 * Signals beside CPU, each sent as a pprof profile of its own per window:
 *
 * - `loop_delay_time` (nanoseconds): how late the event loop ran its timers,
 *   from `monitorEventLoopDelay`, spread over the stacks of the synchronous
 *   stretches of the CPU profile that blocked it (`convert.ts`).
 * - `gc_time` (nanoseconds): time in garbage collection from
 *   `PerformanceObserver('gc')`, as `(garbage collector)` > `(major)`,
 *   `(minor)`, `(incremental)` or `(weak callbacks)`.
 * - `inuse_space` (bytes): live memory sampled by V8's heap profiler
 *   (`HeapProfiler.startSampling`), by the stack that allocated it, at the end
 *   of the window. It is a level, not a flow: the server adds windows up, so
 *   compare shares, not totals across hours.
 *
 * Pure JavaScript, main thread only, every failure swallowed.
 */
import { createRequire } from 'node:module';
import type { Session } from 'node:inspector';
import { monitorEventLoopDelay, PerformanceObserver } from 'node:perf_hooks';
import { Tables, type CpuCallFrame, type FrameLocator } from './convert.js';
import type { PprofProfile, PprofSample } from './pprof.js';

export type SignalKind = 'loop' | 'gc' | 'heap';
export const ALL_SIGNALS: readonly SignalKind[] = ['loop', 'gc', 'heap'];

/** Event-loop timer resolution, ms: a tick later than this counts as delay. */
export const LOOP_RESOLUTION_MS = 10;
/** A busy stretch of the CPU profile this long or longer can explain delay. */
export const BLOCKING_MICROS = 20_000;
/** Bytes between heap samples: V8's default, about 1% overhead. */
export const HEAP_SAMPLING_INTERVAL = 512 * 1024;
const NANOS_PER_MILLI = 1_000_000;
const NANOS_PER_MICRO = 1000;
const MAX_HEAP_DEPTH = 512;

const GC_ROOT = '(garbage collector)';
// `perf_hooks.constants.NODE_PERFORMANCE_GC_*`
const GC_KINDS: ReadonlyMap<number, string> = new Map([
  [1, '(minor)'],
  [2, '(major)'],
  [4, '(incremental)'],
  [8, '(weak callbacks)'],
]);

export interface HeapNode {
  readonly callFrame: CpuCallFrame;
  readonly selfSize: number;
  readonly children?: readonly HeapNode[];
}

function post(session: Session, method: string, params?: object): unknown {
  let answered = false;
  let failure: Error | null = null;
  let answer: unknown;
  session.post(method, params, (error: Error | null, result?: unknown) => {
    answered = true;
    failure = error;
    answer = result;
  });
  if (!answered) throw new Error(`${method} was not answered synchronously`);
  if (failure !== null) throw failure;
  return answer;
}

function heapHead(answer: unknown): HeapNode | undefined {
  if (typeof answer !== 'object' || answer === null || !('profile' in answer)) return undefined;
  const profile = answer.profile;
  if (typeof profile !== 'object' || profile === null || !('head' in profile)) return undefined;
  return profile.head as HeapNode;
}

export interface WindowSignals {
  /** Delay beyond the timer resolution, summed over the window, µs. */
  readonly lagMicros?: number;
  readonly gc?: PprofProfile;
  /** The sampling heap profile's tree; [`heapProfile`] makes it a profile. */
  readonly heap?: HeapNode;
}

/** The script URLs a heap profile refers to. */
export function heapUrls(head: HeapNode): Set<string> {
  const urls = new Set<string>();
  const pending: HeapNode[] = [head];
  for (let node = pending.pop(); node !== undefined; node = pending.pop()) {
    if (node.callFrame.url !== '') urls.add(node.callFrame.url);
    pending.push(...(node.children ?? []));
  }
  return urls;
}

/** The signals of one window, collected on the main thread. */
export class Signals {
  private loop: ReturnType<typeof monitorEventLoopDelay> | undefined;
  private loopCount = 0;
  private loopSum = 0;
  private observer: PerformanceObserver | undefined;
  private readonly gc = new Map<string, { count: number; nanos: number }>();
  private session: Session | undefined;

  constructor(readonly kinds: ReadonlySet<SignalKind>) {
    if (kinds.has('loop')) {
      this.loop = monitorEventLoopDelay({ resolution: LOOP_RESOLUTION_MS });
      this.loop.enable();
    }
    if (kinds.has('gc')) {
      this.observer = new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          const detail = (entry as { detail?: { kind?: number } }).detail;
          const kind = GC_KINDS.get(detail?.kind ?? 0) ?? '(other)';
          const total = this.gc.get(kind) ?? { count: 0, nanos: 0 };
          total.count++;
          total.nanos += Math.round(entry.duration * NANOS_PER_MILLI);
          this.gc.set(kind, total);
        }
      });
      this.observer.observe({ entryTypes: ['gc'] });
    }
    if (kinds.has('heap')) {
      const inspector = createRequire(import.meta.url)('node:inspector') as typeof import('node:inspector');
      const session = new inspector.Session();
      session.connect();
      try {
        post(session, 'HeapProfiler.enable');
        post(session, 'HeapProfiler.startSampling', { samplingInterval: HEAP_SAMPLING_INTERVAL });
        this.session = session;
      } catch {
        session.disconnect();
      }
    }
  }

  /** Ends the window: what was measured since the last call. */
  take(startEpochMs: number, durationMs: number): WindowSignals {
    const out: { lagMicros?: number; gc?: PprofProfile; heap?: HeapNode } = {};
    if (this.loop !== undefined) {
      const count = this.loop.count;
      const sum = this.loop.mean * count;
      const ticks = count - this.loopCount;
      const nanos = sum - this.loopSum - ticks * LOOP_RESOLUTION_MS * NANOS_PER_MILLI;
      this.loopCount = count;
      this.loopSum = sum;
      if (ticks > 0 && nanos > 0) out.lagMicros = nanos / NANOS_PER_MICRO;
    }
    if (this.gc.size > 0) {
      out.gc = gcProfile(this.gc, startEpochMs, durationMs);
      this.gc.clear();
    }
    if (this.session !== undefined) {
      try {
        const head = heapHead(post(this.session, 'HeapProfiler.getSamplingProfile'));
        if (head !== undefined) out.heap = head;
      } catch {
        // No heap profile this window; the others are unaffected.
      }
    }
    return out;
  }

  close(): void {
    this.loop?.disable();
    this.observer?.disconnect();
    if (this.session !== undefined) {
      try {
        this.session.post('HeapProfiler.stopSampling');
        this.session.disconnect();
      } catch {
        // Already gone.
      }
    }
    this.loop = undefined;
    this.observer = undefined;
    this.session = undefined;
  }
}

function timing(startEpochMs: number, durationMs: number): Pick<PprofProfile, 'timeNanos' | 'durationNanos'> {
  return {
    timeNanos: BigInt(Math.round(startEpochMs)) * 1_000_000n,
    durationNanos: BigInt(Math.max(Math.round(durationMs), 0)) * 1_000_000n,
  };
}

export function gcProfile(
  totals: ReadonlyMap<string, { count: number; nanos: number }>,
  startEpochMs: number,
  durationMs: number,
): PprofProfile {
  const tables = new Tables();
  const root = tables.location(GC_ROOT, '', 0, 0);
  const samples: PprofSample[] = [];
  for (const [kind, total] of totals) {
    if (total.nanos <= 0) continue;
    samples.push({
      locationIds: [tables.location(kind, '', 0, 0), root],
      values: [total.count, total.nanos],
      labels: [{ key: 'thread', value: 'main' }],
    });
  }
  return {
    sampleTypes: [
      { type: 'samples', unit: 'count' },
      { type: 'gc_time', unit: 'nanoseconds' },
    ],
    samples,
    locations: tables.locations,
    functions: tables.functions,
    ...timing(startEpochMs, durationMs),
    periodType: { type: 'gc_time', unit: 'nanoseconds' },
    period: 1,
  };
}

export function heapProfile(
  head: HeapNode,
  startEpochMs: number,
  durationMs: number,
  frames: FrameLocator,
): PprofProfile {
  const tables = new Tables(frames);
  const samples: PprofSample[] = [];
  const walk = (node: HeapNode, callers: readonly number[]): void => {
    const { functionName, url, lineNumber, columnNumber } = node.callFrame;
    let stack = callers;
    const isRoot = functionName === '(root)' && url === '' && callers.length === 0;
    if (!isRoot) {
      const position =
        url === '' ? { filename: '', line: 0 } : frames.position(url, Math.max(lineNumber, 0), Math.max(columnNumber, 0));
      const location = tables.location(
        functionName || '(anonymous)',
        position.filename,
        position.line,
        position.line,
        tables.mapping(url),
      );
      stack = [location, ...callers].slice(0, MAX_HEAP_DEPTH);
      if (node.selfSize > 0) {
        samples.push({ locationIds: stack, values: [1, node.selfSize], labels: [] });
      }
    }
    for (const child of node.children ?? []) walk(child, stack);
  };
  walk(head, []);
  return {
    sampleTypes: [
      { type: 'samples', unit: 'count' },
      { type: 'inuse_space', unit: 'bytes' },
    ],
    samples,
    locations: tables.locations,
    functions: tables.functions,
    mappings: tables.mappings,
    ...timing(startEpochMs, durationMs),
    periodType: { type: 'space', unit: 'bytes' },
    period: HEAP_SAMPLING_INTERVAL,
  };
}
