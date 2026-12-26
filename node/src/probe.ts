/**
 * The probe's lifecycle: rotate the CPU profile every period, convert it off
 * the rotation path, hand it to the sink, and flush before the process ends.
 */
import { gzip } from 'node:zlib';
import {
  defaultServiceName,
  describe,
  gitAt,
  profilesEndpoint,
  resolveConfig,
  type Logger,
  type ProbeConfig,
  type ProbeOptions,
} from './config.js';
import { convertProfile, scriptUrls, type CpuProfile } from './convert.js';
import { startRecording, stopRecording, takeTimeline, type Timeline } from './operations.js';
import { encodeProfile, type PprofProfile } from './pprof.js';
import { startInspectorProfiler, type CpuProfiler, type RotationMode } from './profiler.js';
import { heapProfile, heapUrls, Signals, BLOCKING_MICROS } from './signals.js';
import { HttpSink, type ProfileSink } from './sink.js';
import { findRepositoryRoot, SourceResolver } from './sources.js';
import { PROBE_NAME, PROBE_VERSION } from './version.js';

export interface ProbeStats {
  /** `false` when the probe is inert or stopped. */
  readonly active: boolean;
  /** Profiles converted and handed to the sink. */
  readonly profiles: number;
  /** Samples in those profiles, idle left out. */
  readonly samples: number;
  readonly uploadsOk: number;
  readonly uploadsFailed: number;
  /** Profiles given up on: rejected, too large, out of retries or out of room. */
  readonly dropped: number;
  /** Failures inside the probe that were swallowed. */
  readonly errors: number;
  readonly queued: number;
  readonly sourceMaps: number;
  /** How windows are cut: `overlapping` has no gap; `stop-start` is the fallback. */
  readonly rotation: RotationMode | 'none';
}

export interface ProbeHandle {
  readonly active: boolean;
  stats(): ProbeStats;
  /** Ends the current window now and tries once to deliver everything. Never rejects. */
  flush(): Promise<void>;
  /** Flushes, then stops profiling and releases every hook. Never rejects. */
  stop(): Promise<void>;
}

export const MAX_PROFILE_BYTES = 16 * 1024 * 1024;
export const FLUSH_TIMEOUT_MS = 3000;
const MAX_PENDING_ROTATIONS = 2;
const LOG_PREFIX = '[miatu-probe]';
const OWN_URL_PREFIX = new URL('.', import.meta.url).href;

const INERT_STATS: ProbeStats = Object.freeze({
  active: false,
  profiles: 0,
  samples: 0,
  uploadsOk: 0,
  uploadsFailed: 0,
  dropped: 0,
  errors: 0,
  queued: 0,
  sourceMaps: 0,
  rotation: 'none',
});

const INERT_HANDLE: ProbeHandle = Object.freeze({
  active: false,
  stats: () => INERT_STATS,
  flush: () => Promise.resolve(),
  stop: () => Promise.resolve(),
});

function stderrLogger(message: string): void {
  try {
    process.stderr.write(`${message}\n`);
  } catch {
    // A closed stderr must not reach the application.
  }
}

function onceLogger(logger: Logger): (code: string, message: string) => void {
  const seen = new Set<string>();
  return (code, message) => {
    if (seen.has(code)) return;
    seen.add(code);
    try {
      logger(`${LOG_PREFIX} ${message}`);
    } catch {
      // A throwing logger must not reach the application.
    }
  };
}

function gzipAsync(data: Uint8Array): Promise<Uint8Array> {
  return new Promise((resolve, reject) => {
    gzip(data, (error, compressed) => {
      if (error) reject(error);
      else resolve(compressed);
    });
  });
}

interface BuiltProfile {
  readonly body: Uint8Array;
  readonly samples: number;
}

async function buildProfile(
  profile: CpuProfile,
  startEpochMs: number,
  intervalMicros: number,
  sources: SourceResolver,
  timeline: Timeline,
  loopDelay?: { lagMicros: number; blockingMicros: number },
): Promise<BuiltProfile | undefined> {
  await sources.prepare(scriptUrls(profile));
  const converted = convertProfile({
    profile,
    startEpochMs,
    intervalMicros,
    frames: sources,
    ownUrlPrefix: OWN_URL_PREFIX,
    timeline,
    ...(loopDelay === undefined ? {} : { loopDelay }),
  });
  if (converted.samples === 0) return { body: new Uint8Array(0), samples: 0 };
  return pack(converted.pprof, converted.samples);
}

/**
 * `bytes` in an ArrayBuffer of its own size. zlib hands back views into its
 * 64 KiB output chunk: a 300-byte GC profile queued while the server is down
 * would hold all 64 KiB, uncounted by the queue's byte limit.
 */
export function exact(bytes: Uint8Array): Uint8Array {
  return bytes.byteLength === bytes.buffer.byteLength ? bytes : new Uint8Array(bytes);
}

async function pack(pprof: PprofProfile, samples: number): Promise<BuiltProfile | undefined> {
  const encoded = encodeProfile(pprof);
  if (encoded.byteLength > MAX_PROFILE_BYTES) return undefined;
  return { body: exact(await gzipAsync(encoded)), samples };
}

class RunningProbe implements ProbeHandle {
  private readonly sink: ProfileSink;
  private readonly sources = new SourceResolver({ root: findRepositoryRoot(process.cwd()) });
  private profiler: CpuProfiler | undefined;
  private signals: Signals | undefined;
  private timer: NodeJS.Timeout | undefined;
  private work: Promise<void> = Promise.resolve();
  private pendingRotations = 0;
  private windowStartMs = Date.now();
  private stopping: Promise<void> | undefined;
  private running = true;
  private profiles = 0;
  private samples = 0;
  private droppedHere = 0;
  private errors = 0;
  private rotation: RotationMode | 'none' = 'none';

  private readonly onBeforeExit = (): void => {
    void this.stop();
  };

  private readonly onSigterm = (): void => {
    // This listener runs first, before the application's `once` handlers are
    // removed to be called: any other listener means the application decides
    // when to exit, and killing the process would cut its shutdown short.
    if (process.listeners('SIGTERM').some((listener) => listener !== this.onSigterm)) {
      void this.flush();
      return;
    }
    void this.stop().then(() => {
      if (process.listenerCount('SIGTERM') === 0) process.kill(process.pid, 'SIGTERM');
    });
  };

  constructor(
    private readonly config: ProbeConfig,
    private readonly log: (code: string, message: string) => void,
    private readonly onStopped: () => void,
  ) {
    this.sink =
      config.sink ??
      new HttpSink({
        endpoint: profilesEndpoint(
          config.upstream?.origin ?? '',
          config.identity,
          `${PROBE_NAME}/${PROBE_VERSION}`,
        ),
        key: config.upstream?.key ?? '',
        log,
      });
    this.begin();
  }

  get active(): boolean {
    return this.running;
  }

  stats(): ProbeStats {
    const sink = this.sink.stats();
    return {
      active: this.running,
      profiles: this.profiles,
      samples: this.samples,
      uploadsOk: sink.uploadsOk,
      uploadsFailed: sink.uploadsFailed,
      dropped: sink.dropped + this.droppedHere,
      errors: this.errors,
      queued: sink.queued,
      sourceMaps: this.sources.stats().mapsLoaded,
      rotation: this.rotation,
    };
  }

  flush(): Promise<void> {
    if (!this.running) return this.stopping ?? Promise.resolve();
    return this.enqueue(async () => {
      await this.rotate(false);
      await this.sink.flush(FLUSH_TIMEOUT_MS);
    });
  }

  stop(): Promise<void> {
    if (this.stopping !== undefined) return this.stopping;
    this.running = false;
    if (this.timer !== undefined) clearInterval(this.timer);
    process.removeListener('beforeExit', this.onBeforeExit);
    process.removeListener('SIGTERM', this.onSigterm);
    this.stopping = this.enqueue(async () => {
      try {
        await this.rotate(true);
        await this.sink.flush(FLUSH_TIMEOUT_MS);
      } finally {
        stopRecording();
        this.signals?.close();
        this.signals = undefined;
        this.profiler?.close();
        this.profiler = undefined;
        this.onStopped();
      }
    });
    return this.stopping;
  }

  /** Runs after everything queued before it; a failure is counted, never thrown. */
  private enqueue(step: () => Promise<void>): Promise<void> {
    this.work = this.work.then(step).catch((error: unknown) => {
      this.errors++;
      this.log('internal', `internal error, profiling goes on: ${String(error)}`);
    });
    return this.work;
  }

  private begin(): void {
    try {
      this.profiler = startInspectorProfiler(this.config.intervalMicros);
      startRecording();
      this.rotation = this.profiler.mode;
      if (this.config.signals.size > 0) {
        try {
          this.signals = new Signals(this.config.signals);
        } catch (error) {
          this.errors++;
          this.log('signals', `loop, GC and heap profiles are off: ${String(error)}`);
        }
      }
      this.windowStartMs = Date.now();
    } catch (error) {
      this.errors++;
      this.running = false;
      this.log('inspector', `the V8 profiler is not available, the probe stays off: ${String(error)}`);
      return;
    }
    this.timer = setInterval(() => this.tick(), this.config.periodMs);
    this.timer.unref();
    process.on('beforeExit', this.onBeforeExit);
    process.prependListener('SIGTERM', this.onSigterm);
  }

  private tick(): void {
    if (this.pendingRotations >= MAX_PENDING_ROTATIONS) {
      this.droppedHere++;
      return;
    }
    this.pendingRotations++;
    void this.enqueue(async () => {
      try {
        await this.rotate(false);
      } finally {
        this.pendingRotations--;
      }
    });
  }

  private async rotate(final: boolean): Promise<void> {
    const profiler = this.profiler;
    if (profiler === undefined) return;
    const startEpochMs = this.windowStartMs;
    const profile = final ? profiler.stop() : profiler.rotate();
    const timeline = takeTimeline();
    this.windowStartMs = Date.now();
    const durationMs = (profile.endTime - profile.startTime) / 1000;
    const signals = this.signals?.take(startEpochMs, durationMs);

    const built = await buildProfile(profile, startEpochMs, this.config.intervalMicros, this.sources, timeline);
    this.send('cpu', built, startEpochMs, durationMs);
    if (signals === undefined) return;
    if (signals.lagMicros !== undefined) {
      const loop = await buildProfile(profile, startEpochMs, this.config.intervalMicros, this.sources, timeline, {
        lagMicros: signals.lagMicros,
        blockingMicros: BLOCKING_MICROS,
      });
      this.send('loop_delay_time', loop, startEpochMs, durationMs);
    }
    if (signals.gc !== undefined) {
      this.send('gc_time', await pack(signals.gc, signals.gc.samples.length), startEpochMs, durationMs);
    }
    if (signals.heap !== undefined) {
      await this.sources.prepare(heapUrls(signals.heap));
      const heap = heapProfile(signals.heap, startEpochMs, durationMs, this.sources);
      if (heap.samples.length > 0) {
        this.send('inuse_space', await pack(heap, heap.samples.length), startEpochMs, durationMs);
      }
    }
  }

  private send(kind: string, built: BuiltProfile | undefined, startEpochMs: number, durationMs: number): void {
    if (built === undefined) {
      this.droppedHere++;
      this.log('too-large', 'a profile over 16 MiB was dropped');
      return;
    }
    if (built.samples === 0) return;
    this.profiles++;
    if (kind === 'cpu') this.samples += built.samples;
    this.sink.push({ body: built.body, kind, startEpochMs, durationMs, samples: built.samples });
  }
}

let current: RunningProbe | undefined;

/**
 * Starts the probe: environment first, `options` override it. Returns an
 * inert handle when it is switched off, lacks a URL or key, or is called off
 * the main thread. A second call while one probe runs returns that probe.
 * Never throws.
 */
export function start(options: ProbeOptions = {}): ProbeHandle {
  try {
    if (current !== undefined) return current;
    const log = onceLogger(options.logger ?? stderrLogger);
    const result = resolveConfig(
      process.env,
      options,
      () => defaultServiceName(process.env, process.argv[1]),
      gitAt(process.cwd()),
    );
    if (result.kind === 'off') {
      if (!result.silent) log('off', `the probe stays off: ${result.reason}`);
      return INERT_HANDLE;
    }
    const probe: RunningProbe = new RunningProbe(result.config, log, () => {
      if (current === probe) current = undefined;
    });
    if (probe.active) {
      current = probe;
      if (result.config.sink === undefined) log('started', describe(result.config));
    }
    return probe;
  } catch {
    return INERT_HANDLE;
  }
}

export interface ProfileForOptions {
  readonly hz?: number;
}

const MICROS_PER_SECOND = 1_000_000;
const DEFAULT_HZ = 99;

/** Profiles this thread for `ms` and returns the gzip-compressed pprof. For tests and one-off looks. */
export async function profileFor(ms: number, options: ProfileForOptions = {}): Promise<Uint8Array> {
  const intervalMicros = Math.round(MICROS_PER_SECOND / (options.hz ?? DEFAULT_HZ));
  const startEpochMs = Date.now();
  const profiler = startInspectorProfiler(intervalMicros);
  const recordingHere = current === undefined;
  if (recordingHere) startRecording();
  try {
    await new Promise<void>((resolve) => setTimeout(resolve, ms));
    const profile = profiler.stop();
    const timeline = recordingHere ? takeTimeline() : undefined;
    const sources = new SourceResolver({ root: findRepositoryRoot(process.cwd()) });
    await sources.prepare(scriptUrls(profile));
    const { pprof } = convertProfile({
      profile,
      startEpochMs,
      intervalMicros,
      frames: sources,
      ownUrlPrefix: OWN_URL_PREFIX,
      ...(timeline === undefined ? {} : { timeline }),
    });
    return await gzipAsync(encodeProfile(pprof));
  } finally {
    if (recordingHere) stopRecording();
    profiler.close();
  }
}
