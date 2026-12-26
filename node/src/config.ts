/**
 * Probe configuration: environment first, code overrides it. The only place
 * the environment is read.
 */
import { readFileSync, statSync } from 'node:fs';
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

/** Commit variables CI systems and hosts set, most specific first. */
const REVISION_VARIABLES = [
  'GITHUB_SHA',
  'CI_COMMIT_SHA',
  'CIRCLE_SHA1',
  'BUILDKITE_COMMIT',
  'VERCEL_GIT_COMMIT_SHA',
  'RENDER_GIT_COMMIT',
  'RAILWAY_GIT_COMMIT_SHA',
  'SOURCE_VERSION',
  'GIT_COMMIT',
  'COMMIT_SHA',
] as const;
const MAX_GIT_FILE_BYTES = 1024 * 1024;

function ciRepository(env: Environment): string | undefined {
  const github = text(env['GITHUB_REPOSITORY']);
  if (github !== undefined) {
    const server = (text(env['GITHUB_SERVER_URL']) ?? 'https://github.com').replace(/\/+$/, '');
    return `${server}/${github}`;
  }
  for (const name of ['CI_PROJECT_URL', 'CIRCLE_REPOSITORY_URL', 'BUILDKITE_REPO', 'VERCEL_GIT_REPO_SLUG']) {
    const value = text(env[name]);
    if (value !== undefined) return value;
  }
  return undefined;
}

/**
 * `repository` without the user and password or token CI systems put in clone
 * URLs; `git@host:path` names no secret and stays. `undefined` when an `@`
 * is left that could still end a credential.
 */
export function withoutCredentials(repository: string): string | undefined {
  const [, scheme = '', rest = ''] = repository.match(/^([a-z][a-z0-9+.-]*:\/\/)?(.*)$/is) ?? [];
  const authority = rest.split(/[/?#]/, 1)[0] ?? '';
  const at = authority.lastIndexOf('@');
  const user = authority.slice(0, at + 1);
  const bare = rest.slice(at + 1);
  if (bare.includes('@')) return undefined;
  return `${scheme}${user === 'git@' ? user : ''}${bare}`;
}

/** `git@github.com:acme/api.git` and `https://github.com/acme/api/` are `api`. */
export function repositoryName(repository: string): string | undefined {
  const last = repository.replace(/\/+$/, '').split(/[/:]/).pop()?.replace(/\.git$/, '');
  return last === undefined || last === '' ? undefined : last;
}

function readSmall(file: string): string | undefined {
  try {
    if (statSync(file).size > MAX_GIT_FILE_BYTES) return undefined;
    return readFileSync(file, 'utf8');
  } catch {
    return undefined;
  }
}

/** The `.git` directory at or above `from`; a worktree's `.git` file is followed. */
function gitDirectory(from: string): string | undefined {
  let directory = path.resolve(from);
  for (;;) {
    const candidate = path.join(directory, '.git');
    try {
      const info = statSync(candidate);
      if (info.isDirectory()) return candidate;
      const target = readSmall(candidate)?.match(/^gitdir:\s*(.+)$/m)?.[1]?.trim();
      return target === undefined ? undefined : path.resolve(directory, target);
    } catch {
      // Not here; the parent is next.
    }
    const parent = path.dirname(directory);
    if (parent === directory) return undefined;
    directory = parent;
  }
}

function commonDirectory(git: string): string {
  const common = readSmall(path.join(git, 'commondir'))?.trim();
  return common === undefined ? git : path.resolve(git, common);
}

const SHA = /^[0-9a-f]{40,64}$/i;

/** The commit `HEAD` of the checkout at or above `from` points at, read without running git. */
export function gitRevision(from: string): string | undefined {
  const git = gitDirectory(from);
  if (git === undefined) return undefined;
  const head = readSmall(path.join(git, 'HEAD'))?.trim();
  if (head === undefined) return undefined;
  if (!head.startsWith('ref:')) return SHA.test(head) ? head : undefined;
  const reference = head.slice(4).trim();
  for (const base of [git, commonDirectory(git)]) {
    const loose = readSmall(path.join(base, reference))?.trim();
    if (loose !== undefined) return SHA.test(loose) ? loose : undefined;
    const packed = readSmall(path.join(base, 'packed-refs'));
    const line = packed?.split('\n').find((entry) => entry.endsWith(` ${reference}`));
    const sha = line?.split(' ')[0];
    if (sha !== undefined && SHA.test(sha)) return sha;
  }
  return undefined;
}

/** The `origin` remote's URL, unless it carries credentials. */
export function gitOrigin(from: string): string | undefined {
  const git = gitDirectory(from);
  if (git === undefined) return undefined;
  const config = readSmall(path.join(commonDirectory(git), 'config'));
  if (config === undefined) return undefined;
  let inOrigin = false;
  for (const raw of config.split('\n')) {
    const line = raw.trim();
    if (line.startsWith('[')) inOrigin = line === '[remote "origin"]';
    else if (inOrigin && line.startsWith('url')) {
      const url = line.replace(/^url\s*=\s*/, '');
      return url.includes('@') && !url.startsWith('git@') ? undefined : url;
    }
  }
  return undefined;
}

/** Where the checkout is looked for: the working directory. */
export interface GitLookup {
  readonly revision: () => string | undefined;
  readonly origin: () => string | undefined;
}

export const NO_GIT: GitLookup = { revision: () => undefined, origin: () => undefined };

export function gitAt(from: string): GitLookup {
  return { revision: () => gitRevision(from), origin: () => gitOrigin(from) };
}

export function resolveConfig(
  env: Environment,
  options: ProbeOptions,
  serviceFallback: () => string,
  git: GitLookup = NO_GIT,
): ConfigResult {
  const disabled = options.enabled === false || text(env['MIATU_PROBE'])?.toLowerCase() === 'off';
  if (disabled && options.enabled !== true) return { kind: 'off', reason: 'disabled', silent: true };

  const url = text(options.url) ?? text(env['MIATU_URL']);
  const key = text(options.key) ?? text(env['MIATU_KEY']);
  let upstream: Upstream | undefined;
  if (options.sink === undefined) {
    if (url === undefined || key === undefined) {
      // Nobody configured the probe: quiet. Half a configuration is a mistake: say so.
      const reason = url === undefined ? 'MIATU_URL is not set' : 'MIATU_KEY is not set';
      return { kind: 'off', reason, silent: url === undefined && key === undefined };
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
  const revision =
    text(options.revision) ??
    text(env['MIATU_REVISION']) ??
    REVISION_VARIABLES.map((name) => text(env[name])).find((value) => value !== undefined) ??
    git.revision();
  const named =
    text(options.repository) ?? text(env['MIATU_REPOSITORY']) ?? ciRepository(env) ?? git.origin();
  const repository = named === undefined ? undefined : withoutCredentials(named);
  const service = (text(options.service) ?? text(env['MIATU_SERVICE']) ?? serviceFallback()).slice(
    0,
    MAX_SERVICE_LENGTH,
  );

  return {
    kind: 'on',
    config: {
      signals: new Set(options.signals ?? parseSignals(env['MIATU_PROFILE_SIGNALS'])),
      identity: {
        project:
          text(options.project) ??
          text(env['MIATU_PROJECT']) ??
          (repository === undefined ? undefined : repositoryName(repository)) ??
          DEFAULT_PROJECT,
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

/** One line saying what a started probe sends where. */
export function describe(config: ProbeConfig): string {
  const { identity } = config;
  const where = config.upstream === undefined ? 'a custom sink' : config.upstream.origin;
  const signals = config.signals.size === 0 ? '' : ` + ${[...config.signals].join(', ')}`;
  return (
    `profiling service=${identity.service} project=${identity.project} env=${identity.env ?? 'production'} ` +
    `revision=${identity.revision?.slice(0, 12) ?? '-'} to ${where}: cpu at ` +
    `${Math.round(MICROS_PER_SECOND / config.intervalMicros)} Hz${signals}, ${config.periodMs / 1000} s windows`
  );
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
