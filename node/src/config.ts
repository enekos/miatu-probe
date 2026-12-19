/**
 * Probe configuration: environment first, code overrides it. The only place
 * the environment is read.
 */
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { ALL_SIGNALS, type SignalKind } from './signals.js';
import type { ProfileSink } from './sink.js';

export const DEFAULT_PROJECT = 'default';
export const DEFAULT_PROFILE_HZ = 99;
export const DEFAULT_PROFILE_PERIOD_SECONDS = 60;
export const MAX_PROFILE_HZ = 1000;
export const MIN_PROFILE_PERIOD_SECONDS = 0.25;
export const MAX_SERVICE_LENGTH = 100;
const MICROS_PER_SECOND = 1_000_000;
const PACKAGE_LOOKUP_DEPTH = 8;

export type Environment = Readonly<Record<string, string | undefined>>;
export type Logger = (message: string) => void;

export interface ProbeOptions {
  readonly url?: string;
  readonly key?: string;
  readonly project?: string;
  readonly service?: string;
  readonly version?: string;
  readonly env?: string;
  readonly revision?: string;
  readonly repository?: string;
  readonly profileHz?: number;
  readonly profilePeriodSeconds?: number;
  /**
   * Profiles sent beside CPU: `loop` (event-loop delay), `gc`, `heap`. All by
   * default; `MIATU_PROFILE_SIGNALS=loop,gc` or `none` to choose.
   */
  readonly signals?: readonly SignalKind[];
  /** `false` is `MIATU_PROBE=off`. */
  readonly enabled?: boolean;
  /** Receives every profile instead of the HTTP uploader; no URL or key needed. */
  readonly sink?: ProfileSink;
  /** Where the probe's rare one-line notices go. Default: stderr. */
  readonly logger?: Logger;
}

export interface Identity {
  readonly project: string;
  readonly service: string;
  readonly version?: string;
  readonly env?: string;
  readonly revision?: string;
  readonly repository?: string;
}

export interface Upstream {
  readonly origin: string;
  readonly key: string;
}

export interface ProbeConfig {
  readonly identity: Identity;
  readonly signals: ReadonlySet<SignalKind>;
  readonly intervalMicros: number;
  readonly periodMs: number;
  readonly upstream?: Upstream;
  readonly sink?: ProfileSink;
}

export type ConfigResult =
  | { readonly kind: 'on'; readonly config: ProbeConfig }
  | { readonly kind: 'off'; readonly reason: string; readonly silent: boolean };

function text(value: string | undefined): string | undefined {
  const trimmed = value?.trim();
  return trimmed === undefined || trimmed === '' ? undefined : trimmed;
}

function numberIn(value: number | undefined, fallback: number, min: number, max: number): number {
  if (value === undefined || !Number.isFinite(value) || value <= 0) return fallback;
  return Math.min(Math.max(value, min), max);
}

/** `MIATU_PROFILE_SIGNALS`: a comma list of signal kinds, `none`, or unset for all. */
export function parseSignals(value: string | undefined): readonly SignalKind[] {
  const raw = text(value)?.toLowerCase();
  if (raw === undefined || raw === 'all') return ALL_SIGNALS;
  if (raw === 'none') return [];
  const wanted = new Set(raw.split(',').map((part) => part.trim()));
  return ALL_SIGNALS.filter((kind) => wanted.has(kind));
}

function parseNumber(value: string | undefined): number | undefined {
  const raw = text(value);
  return raw === undefined ? undefined : Number(raw);
}

/** The package name nearest to the entry script, else the script's name. */
export function defaultServiceName(env: Environment, entryScript: string | undefined): string {
  const fromNpm = text(env['npm_package_name']);
  if (fromNpm !== undefined) return fromNpm;
  if (entryScript === undefined) return 'node';
  let directory = path.dirname(path.resolve(entryScript));
  for (let depth = 0; depth < PACKAGE_LOOKUP_DEPTH; depth++) {
    try {
      const manifest: unknown = JSON.parse(readFileSync(path.join(directory, 'package.json'), 'utf8'));
      if (typeof manifest === 'object' && manifest !== null && 'name' in manifest) {
        const name = typeof manifest.name === 'string' ? text(manifest.name) : undefined;
        if (name !== undefined) return name;
      }
    } catch {
      // No readable manifest here; the parent directory is next.
    }
    const parent = path.dirname(directory);
    if (parent === directory) break;
    directory = parent;
  }
  return path.basename(entryScript, path.extname(entryScript)) || 'node';
}

export function resolveConfig(
  env: Environment,
  options: ProbeOptions,
  serviceFallback: () => string,
): ConfigResult {
  const disabled = options.enabled === false || text(env['MIATU_PROBE'])?.toLowerCase() === 'off';
  if (disabled && options.enabled !== true) return { kind: 'off', reason: 'disabled', silent: true };

  const url = text(options.url) ?? text(env['MIATU_URL']);
  const key = text(options.key) ?? text(env['MIATU_KEY']);
  let upstream: Upstream | undefined;
  if (options.sink === undefined) {
    if (url === undefined || key === undefined) {
      return { kind: 'off', reason: 'MIATU_URL or MIATU_KEY is not set', silent: true };
    }
    let parsed: URL;
    try {
      parsed = new URL(url);
    } catch {
      return { kind: 'off', reason: 'MIATU_URL is not a URL', silent: false };
    }
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
      return { kind: 'off', reason: 'MIATU_URL is not http(s)', silent: false };
    }
    upstream = { origin: `${parsed.origin}${parsed.pathname.replace(/\/+$/, '')}`, key };
  }

  const hz = numberIn(
    options.profileHz ?? parseNumber(env['MIATU_PROFILE_HZ']),
    DEFAULT_PROFILE_HZ,
    1,
    MAX_PROFILE_HZ,
  );
  const periodSeconds = numberIn(
    options.profilePeriodSeconds ?? parseNumber(env['MIATU_PROFILE_PERIOD']),
    DEFAULT_PROFILE_PERIOD_SECONDS,
    MIN_PROFILE_PERIOD_SECONDS,
    Number.MAX_SAFE_INTEGER,
  );
  const version = text(options.version) ?? text(env['MIATU_VERSION']);
  const environment = text(options.env) ?? text(env['MIATU_ENV']);
  const revision = text(options.revision) ?? text(env['MIATU_REVISION']);
  const repository = text(options.repository) ?? text(env['MIATU_REPOSITORY']);
  const service = (text(options.service) ?? text(env['MIATU_SERVICE']) ?? serviceFallback()).slice(
    0,
    MAX_SERVICE_LENGTH,
  );

  return {
    kind: 'on',
    config: {
      signals: new Set(options.signals ?? parseSignals(env['MIATU_PROFILE_SIGNALS'])),
      identity: {
        project: text(options.project) ?? text(env['MIATU_PROJECT']) ?? DEFAULT_PROJECT,
        service,
        ...(version === undefined ? {} : { version }),
        ...(environment === undefined ? {} : { env: environment }),
        ...(revision === undefined ? {} : { revision }),
        ...(repository === undefined ? {} : { repository }),
      },
      intervalMicros: Math.round(MICROS_PER_SECOND / hz),
      periodMs: Math.round(periodSeconds * 1000),
      ...(upstream === undefined ? {} : { upstream }),
      ...(options.sink === undefined ? {} : { sink: options.sink }),
    },
  };
}

/** `{origin}/api/projects/{project}/profiles?service=…&runtime=node…` */
export function profilesEndpoint(origin: string, identity: Identity, probe: string): string {
  const query = new URLSearchParams({ service: identity.service, runtime: 'node' });
  if (identity.version !== undefined) query.set('version', identity.version);
  if (identity.env !== undefined) query.set('env', identity.env);
  if (identity.revision !== undefined) query.set('revision', identity.revision);
  if (identity.repository !== undefined) query.set('repository', identity.repository);
  query.set('probe', probe);
  return `${origin}/api/projects/${encodeURIComponent(identity.project)}/profiles?${query.toString()}`;
}
