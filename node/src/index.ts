import { profileFor, start } from './probe.js';

export type { ProbeOptions, Logger } from './config.js';
export type { ProbeHandle, ProbeStats, ProfileForOptions } from './probe.js';
export type { RotationMode } from './profiler.js';
export type { MemorySink, ProfileBatch, ProfileSink, SinkStats } from './sink.js';
export { memorySink } from './sink.js';
export { withOperation } from './operations.js';
export { PROBE_NAME, PROBE_VERSION } from './version.js';

export const probe = { start, profileFor } as const;
