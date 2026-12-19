/**
 * V8 CPU profile (the `Profiler.stop` payload) → pprof model.
 */
import type {
  PprofFunction,
  PprofLabel,
  PprofLocation,
  PprofMapping,
  PprofProfile,
  PprofSample,
} from './pprof.js';
import { EMPTY_TIMELINE, operationAt, operationName, type Timeline } from './operations.js';
import type { FramePosition } from './sources.js';

export interface CpuCallFrame {
  readonly functionName: string;
  readonly url: string;
  /** 0-based line of the function start. */
  readonly lineNumber: number;
  /** 0-based column of the function start. */
  readonly columnNumber: number;
}

export interface CpuProfileNode {
  readonly id: number;
  readonly callFrame: CpuCallFrame;
  readonly children?: readonly number[] | undefined;
  /** Self ticks per 1-based source line. */
  readonly positionTicks?: ReadonlyArray<{ readonly line: number; readonly ticks: number }> | undefined;
}

export interface CpuProfile {
  readonly nodes: readonly CpuProfileNode[];
  /** Microseconds, monotonic. */
  readonly startTime: number;
  readonly endTime: number;
  readonly samples?: readonly number[] | undefined;
  /** Microseconds between consecutive samples. */
  readonly timeDeltas?: readonly number[] | undefined;
}

export interface FrameLocator {
  position(url: string, line: number, column?: number): FramePosition;
  /** Lines in the script, when known. */
  lineCount(url: string): number | undefined;
  /** The script as a pprof mapping: its path and its source map's debug id. */
  script?(url: string): { readonly filename: string; readonly debugId?: string } | undefined;
}

export interface ConvertOptions {
  readonly profile: CpuProfile;
  /** Unix time of the window start. */
  readonly startEpochMs: number;
  readonly intervalMicros: number;
  readonly frames: FrameLocator;
  /** Frames from scripts under this URL prefix are the probe itself. */
  readonly ownUrlPrefix?: string;
  /** Operation labels over the window ([`withOperation`]). */
  readonly timeline?: Timeline;
  /**
   * Instead of CPU time, a `loop_delay_time` profile: the event-loop delay
   * measured over the window (`lagMicros`), spread over the stacks of the
   * synchronous stretches of at least `blockingMicros` that caused it.
   */
  readonly loopDelay?: { readonly lagMicros: number; readonly blockingMicros: number };
}

export interface ConvertedProfile {
  readonly pprof: PprofProfile;
  /** Samples kept, idle left out. */
  readonly samples: number;
}

export const MAX_STACK_FRAMES = 512;
export const PROBE_FRAME_NAME = '(miatu probe)';
const IDLE_FRAME_NAME = '(idle)';
/** The frame of event-loop delay that no blocking stretch of the CPU profile explains. */
export const LOOP_DELAY_FRAME_NAME = '(event loop delay)';
const ROOT_FRAME_NAME = '(root)';
const ANONYMOUS_FRAME_NAME = '(anonymous)';
const MAX_DELTA_INTERVALS = 10;
const NANOS_PER_MICRO = 1000;
const MAIN_THREAD_LABELS: readonly PprofLabel[] = [{ key: 'thread', value: 'main' }];

/** The distinct script URLs a profile refers to. */
export function scriptUrls(profile: CpuProfile): Set<string> {
  const urls = new Set<string>();
  for (const node of profile.nodes) {
    if (node.callFrame.url !== '') urls.add(node.callFrame.url);
  }
  return urls;
}

/** Splits `total` over `weights` in whole units that add up to `total`. */
export function apportion(total: number, weights: readonly number[]): number[] {
  const sum = weights.reduce((accumulator, weight) => accumulator + weight, 0);
  if (sum <= 0) return weights.map(() => 0);
  const shares = weights.map((weight) => Math.floor((total * weight) / sum));
  let remainder = total - shares.reduce((accumulator, share) => accumulator + share, 0);
  for (let index = 0; remainder > 0 && index < shares.length; index++) {
    if ((weights[index] ?? 0) <= 0) continue;
    shares[index] = (shares[index] ?? 0) + 1;
    remainder--;
  }
  return shares;
}

export class Tables {
  readonly functions: PprofFunction[] = [];
  readonly locations: PprofLocation[] = [];
  readonly mappings: PprofMapping[] = [];
  private readonly functionIds = new Map<string, number>();
  private readonly locationIds = new Map<string, number>();
  private readonly mappingIds = new Map<string, number>();

  constructor(private readonly frames?: FrameLocator) {}

  /** The mapping of a script URL; 0 for frames of no script. */
  mapping(url: string): number {
    if (url === '') return 0;
    const known = this.mappingIds.get(url);
    if (known !== undefined) return known;
    const script = this.frames?.script?.(url);
    const id = this.mappings.length + 1;
    this.mappings.push({ id, filename: script?.filename ?? url, buildId: script?.debugId ?? '' });
    this.mappingIds.set(url, id);
    return id;
  }

  location(name: string, filename: string, startLine: number, line: number, mappingId = 0): number {
    const functionKey = `${name}\u0000${filename}\u0000${startLine}`;
    let functionId = this.functionIds.get(functionKey);
    if (functionId === undefined) {
      functionId = this.functions.length + 1;
      this.functions.push({ id: functionId, name, filename, startLine });
      this.functionIds.set(functionKey, functionId);
    }
    const locationKey = `${functionId}:${line}`;
    let locationId = this.locationIds.get(locationKey);
    if (locationId === undefined) {
      locationId = this.locations.length + 1;
      this.locations.push({ id: locationId, mappingId, lines: [{ functionId, line }] });
      this.locationIds.set(locationKey, locationId);
    }
    return locationId;
  }
}

interface Weight {
  count: number;
  micros: number;
}

/** Sample weights by node, then by operation id (0: none). */
function weighSamples(
  profile: CpuProfile,
  intervalMicros: number,
  timeline: Timeline,
  isIdle: (nodeId: number) => boolean,
  blockingMicros?: number,
): Map<number, Map<number, Weight>> {
  const samples = profile.samples ?? [];
  const deltas = profile.timeDeltas ?? [];
  const maxDelta = intervalMicros * MAX_DELTA_INTERVALS;
  const weights = new Map<number, Map<number, Weight>>();
  const labelled = timeline !== EMPTY_TIMELINE;
  const add = (nodeId: number, operation: number, micros: number): void => {
    let byOperation = weights.get(nodeId);
    if (byOperation === undefined) {
      byOperation = new Map();
      weights.set(nodeId, byOperation);
    }
    const weight = byOperation.get(operation);
    if (weight === undefined) byOperation.set(operation, { count: 1, micros });
    else {
      weight.count++;
      weight.micros += micros;
    }
  };
  // With `blockingMicros`, only runs of busy samples that long are kept.
  let run: Array<[number, number, number]> = [];
  let runMicros = 0;
  const endRun = (): void => {
    if (blockingMicros !== undefined && runMicros >= blockingMicros) {
      for (const [nodeId, operation, micros] of run) add(nodeId, operation, micros);
    }
    run = [];
    runMicros = 0;
  };
  let elapsed = 0;
  for (let index = 0; index < samples.length; index++) {
    elapsed += deltas[index] ?? 0;
    const nodeId = samples[index];
    if (nodeId === undefined) continue;
    // A sample stands for the time until the next one; the last, until the profile ends.
    const until = index + 1 < samples.length ? deltas[index + 1] : profile.endTime - profile.startTime - elapsed;
    const micros = until === undefined || until <= 0 ? intervalMicros : Math.min(until, maxDelta);
    const operation = labelled ? operationAt(timeline, profile.startTime + elapsed) : 0;
    if (blockingMicros === undefined) add(nodeId, operation, micros);
    else if (isIdle(nodeId)) endRun();
    else {
      run.push([nodeId, operation, micros]);
      runMicros += micros;
    }
  }
  endRun();
  return weights;
}

const labelCache = new Map<number, readonly PprofLabel[]>();

function labelsFor(operation: number): readonly PprofLabel[] {
  if (operation === 0) return MAIN_THREAD_LABELS;
  let labels = labelCache.get(operation);
  if (labels === undefined) {
    const name = operationName(operation);
    labels = name === undefined ? MAIN_THREAD_LABELS : [...MAIN_THREAD_LABELS, { key: 'operation', value: name }];
    labelCache.set(operation, labels);
  }
  return labels;
}

export function convertProfile(options: ConvertOptions): ConvertedProfile {
  const { profile, frames, intervalMicros, ownUrlPrefix } = options;
  const nodes = new Map<number, CpuProfileNode>();
  const parents = new Map<number, number>();
  for (const node of profile.nodes) {
    nodes.set(node.id, node);
    for (const child of node.children ?? []) parents.set(child, node.id);
  }

  const tables = new Tables(frames);
  const frameLocations = new Map<number, number | undefined>();
  const isRoot = (node: CpuProfileNode): boolean =>
    !parents.has(node.id) && node.callFrame.functionName === ROOT_FRAME_NAME;
  const isOwn = (node: CpuProfileNode): boolean =>
    ownUrlPrefix !== undefined && node.callFrame.url.startsWith(ownUrlPrefix);
  const functionName = (node: CpuProfileNode): string => node.callFrame.functionName || ANONYMOUS_FRAME_NAME;

  const start = (node: CpuProfileNode): FramePosition => {
    const { url, lineNumber, columnNumber } = node.callFrame;
    if (url === '') return { filename: '', line: 0 };
    return frames.position(url, Math.max(lineNumber, 0), Math.max(columnNumber, 0));
  };

  /** The location of a frame as a caller: the function at its start line. */
  const callerLocation = (node: CpuProfileNode): number | undefined => {
    if (frameLocations.has(node.id)) return frameLocations.get(node.id);
    let location: number | undefined;
    if (!isRoot(node)) {
      const position = start(node);
      location = tables.location(
        functionName(node),
        position.filename,
        position.line,
        position.line,
        tables.mapping(node.callFrame.url),
      );
    }
    frameLocations.set(node.id, location);
    return location;
  };

  const samples: PprofSample[] = [];
  let kept = 0;
  const emit = (
    locationIds: readonly number[],
    count: number,
    micros: number,
    labels: readonly PprofLabel[] = MAIN_THREAD_LABELS,
  ): void => {
    if (count === 0 && micros === 0) return;
    samples.push({
      locationIds,
      values: [count, micros * NANOS_PER_MICRO],
      labels,
    });
  };

  const own: Weight = { count: 0, micros: 0 };

  const isIdleNode = (nodeId: number): boolean => {
    const node = nodes.get(nodeId);
    return node === undefined || (node.callFrame.functionName === IDLE_FRAME_NAME && node.callFrame.url === '');
  };
  const loopDelay = options.loopDelay;
  const weighed: Array<[number, number, Weight]> = [];
  for (const [nodeId, byOperation] of weighSamples(
    profile,
    intervalMicros,
    options.timeline ?? EMPTY_TIMELINE,
    isIdleNode,
    loopDelay?.blockingMicros,
  )) {
    for (const [operation, weight] of byOperation) weighed.push([nodeId, operation, weight]);
  }
  if (loopDelay !== undefined) {
    // The blocking stretches carry the delay the loop measured, in proportion.
    const blocked = weighed.reduce((total, [, , weight]) => total + weight.micros, 0);
    if (blocked > 0) {
      const scale = loopDelay.lagMicros / blocked;
      for (const [, , weight] of weighed) weight.micros = Math.round(weight.micros * scale);
    }
  }

  for (const [nodeId, operation, weight] of weighed) {
    const labels = labelsFor(operation);
    const leaf = nodes.get(nodeId);
    if (leaf === undefined) continue;
    if (leaf.callFrame.functionName === IDLE_FRAME_NAME && leaf.callFrame.url === '') continue;
    if (isRoot(leaf)) continue;
    kept += weight.count;

    const callers: number[] = [];
    let touchesProbe = isOwn(leaf);
    for (let id = parents.get(nodeId); id !== undefined && !touchesProbe; id = parents.get(id)) {
      const node = nodes.get(id);
      if (node === undefined) break;
      if (isOwn(node)) touchesProbe = true;
      const location = callerLocation(node);
      if (location !== undefined) callers.push(location);
    }
    if (touchesProbe) {
      own.count += weight.count;
      own.micros += weight.micros;
      continue;
    }
    const callerLimit = MAX_STACK_FRAMES - 1;
    if (callers.length > callerLimit) callers.length = callerLimit;

    const position = start(leaf);
    const name = functionName(leaf);
    const { url, lineNumber, columnNumber } = leaf.callFrame;
    // V8 reports the ticks of an inlined callee under the callee's own line, which may
    // belong to another script: only lines this script is known to have are used.
    const lineCount = url === '' ? undefined : frames.lineCount(url);
    const ticks =
      lineCount === undefined
        ? []
        : (leaf.positionTicks ?? []).filter(
            (tick) => tick.ticks > 0 && tick.line > lineNumber && tick.line <= lineCount,
          );
    const ticked = ticks.reduce((accumulator, tick) => accumulator + tick.ticks, 0);
    const unticked = Math.max(weight.count - ticked, 0);
    const tickWeights = [...ticks.map((tick) => tick.ticks), unticked];
    const counts = apportion(weight.count, tickWeights);
    const micros = apportion(weight.micros, tickWeights);

    ticks.forEach((tick, index) => {
      let line = position.line;
      if (url !== '') {
        const generatedLine = tick.line - 1;
        const sampled = frames.position(url, generatedLine, generatedLine === lineNumber ? columnNumber : undefined);
        if (sampled.filename === position.filename && sampled.line >= position.line) line = sampled.line;
      }
      const leafLocation = tables.location(name, position.filename, position.line, line, tables.mapping(url));
      emit([leafLocation, ...callers], counts[index] ?? 0, micros[index] ?? 0, labels);
    });
    const startLocation = tables.location(name, position.filename, position.line, position.line, tables.mapping(url));
    emit([startLocation, ...callers], counts[ticks.length] ?? 0, micros[ticks.length] ?? 0, labels);
  }

  if (own.count > 0) {
    emit([tables.location(PROBE_FRAME_NAME, '', 0, 0)], own.count, own.micros);
  }
  if (loopDelay !== undefined && weighed.length === 0 && loopDelay.lagMicros > 0) {
    emit([tables.location(LOOP_DELAY_FRAME_NAME, '', 0, 0)], 1, Math.round(loopDelay.lagMicros));
    kept++;
  }

  const kind = loopDelay === undefined ? 'cpu' : 'loop_delay_time';
  return {
    samples: kept,
    pprof: {
      sampleTypes: [
        { type: 'samples', unit: 'count' },
        { type: kind, unit: 'nanoseconds' },
      ],
      samples,
      locations: tables.locations,
      functions: tables.functions,
      mappings: tables.mappings,
      timeNanos: BigInt(Math.round(options.startEpochMs)) * 1_000_000n,
      durationNanos: BigInt(Math.max(Math.round(profile.endTime - profile.startTime), 0)) * 1000n,
      periodType: { type: kind, unit: 'nanoseconds' },
      period: intervalMicros * NANOS_PER_MICRO,
    },
  };
}
