import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import {
  defaultServiceName,
  gitRevision,
  NO_GIT,
  profilesEndpoint,
  resolveConfig,
  withoutCredentials,
  type ProbeOptions,
} from '../src/config.js';
import { memorySink } from '../src/sink.js';
import { PROBE_VERSION } from '../src/version.js';
import { BURN_SCRIPT, PACKAGE_ROOT } from './support.js';

const BASE = { MIATU_URL: 'https://miatu.example/', MIATU_KEY: 'secret' };
const resolve = (env: Record<string, string | undefined>, options: ProbeOptions = {}) =>
  resolveConfig(env, options, () => 'fallback-service');

test('the probe stays off without a URL or a key, or when switched off', () => {
  assert.equal(resolve({}).kind, 'off');
  assert.equal(resolve({ MIATU_URL: BASE.MIATU_URL }).kind, 'off');
  assert.equal(resolve({ MIATU_KEY: 'secret' }).kind, 'off');
  assert.equal(resolve({ ...BASE, MIATU_KEY: '  ' }).kind, 'off');
  assert.equal(resolve({ ...BASE, MIATU_PROBE: 'off' }).kind, 'off');
  assert.equal(resolve({ ...BASE, MIATU_PROBE: 'OFF' }).kind, 'off');
  assert.equal(resolve(BASE, { enabled: false }).kind, 'off');
  assert.equal(resolve({ ...BASE, MIATU_URL: 'not a url' }).kind, 'off');
  assert.equal(resolve({ ...BASE, MIATU_URL: 'ftp://miatu.example' }).kind, 'off');
  assert.equal(resolve({ MIATU_PROBE: 'off' }, { sink: memorySink() }).kind, 'off');
});

test('defaults follow the wire contract', () => {
  const result = resolve(BASE);
  assert.equal(result.kind, 'on');
  if (result.kind !== 'on') return;
  assert.deepEqual(result.config.identity, { project: 'default', service: 'fallback-service' });
  assert.equal(result.config.intervalMicros, 10_101);
  assert.equal(result.config.periodMs, 60_000);
  assert.deepEqual(result.config.upstream, { origin: 'https://miatu.example', key: 'secret' });
});

test('the environment configures the probe and code overrides it', () => {
  const env = {
    ...BASE,
    MIATU_PROJECT: 'join',
    MIATU_SERVICE: 'gateway',
    MIATU_VERSION: '1.2.3',
    MIATU_ENV: 'staging',
    MIATU_REVISION: 'abc123',
    MIATU_REPOSITORY: 'https://github.com/acme/gateway',
    MIATU_PROFILE_HZ: '250',
    MIATU_PROFILE_PERIOD: '30',
  };
  const fromEnv = resolve(env);
  assert.equal(fromEnv.kind, 'on');
  if (fromEnv.kind !== 'on') return;
  assert.deepEqual(fromEnv.config.identity, {
    project: 'join',
    service: 'gateway',
    version: '1.2.3',
    env: 'staging',
    revision: 'abc123',
    repository: 'https://github.com/acme/gateway',
  });
  assert.equal(fromEnv.config.intervalMicros, 4000);
  assert.equal(fromEnv.config.periodMs, 30_000);

  const overridden = resolve(env, { service: 'worker', profileHz: 50, key: 'other', enabled: true });
  assert.equal(overridden.kind, 'on');
  if (overridden.kind !== 'on') return;
  assert.equal(overridden.config.identity.service, 'worker');
  assert.equal(overridden.config.intervalMicros, 20_000);
  assert.equal(overridden.config.upstream?.key, 'other');
});

test('nonsense rates and periods fall back or are clamped', () => {
  const junk = resolve({ ...BASE, MIATU_PROFILE_HZ: 'fast', MIATU_PROFILE_PERIOD: '-3' });
  const extreme = resolve({ ...BASE, MIATU_PROFILE_HZ: '1000000', MIATU_PROFILE_PERIOD: '0.001' });
  assert.ok(junk.kind === 'on' && extreme.kind === 'on');
  assert.equal(junk.config.intervalMicros, 10_101);
  assert.equal(junk.config.periodMs, 60_000);
  assert.equal(extreme.config.intervalMicros, 1000);
  assert.equal(extreme.config.periodMs, 250);
});

test('a service name is cut to 100 characters', () => {
  const result = resolve({ ...BASE, MIATU_SERVICE: 'x'.repeat(150) });
  assert.ok(result.kind === 'on');
  assert.equal(result.config.identity.service.length, 100);
});

test('a sink replaces the uploader and needs no URL or key', () => {
  const result = resolve({}, { sink: memorySink() });
  assert.ok(result.kind === 'on');
  assert.equal(result.config.upstream, undefined);
});

test('the endpoint carries identity as URL-encoded query parameters', () => {
  const endpoint = new URL(
    profilesEndpoint(
      'https://miatu.example/base',
      { project: 'my project', service: 'api & co', version: '1.0', env: 'staging', revision: 'abc', repository: 'https://x/y?z' },
      'miatu-probe-node/0.1.0',
    ),
  );
  assert.equal(endpoint.pathname, '/base/api/projects/my%20project/profiles');
  assert.deepEqual(Object.fromEntries(endpoint.searchParams), {
    service: 'api & co',
    runtime: 'node',
    version: '1.0',
    env: 'staging',
    revision: 'abc',
    repository: 'https://x/y?z',
    probe: 'miatu-probe-node/0.1.0',
  });
});

test('the default service is the package name nearest to the entry script', () => {
  assert.equal(defaultServiceName({}, BURN_SCRIPT), '@miatu/probe');
  assert.equal(defaultServiceName({ npm_package_name: 'from-npm' }, BURN_SCRIPT), 'from-npm');
  assert.equal(defaultServiceName({}, '/nonexistent-miatu/worker.js'), 'worker');
  assert.equal(defaultServiceName({}, undefined), 'node');
});

test('the probe version matches the package manifest', () => {
  const manifest: unknown = JSON.parse(readFileSync(path.join(PACKAGE_ROOT, 'package.json'), 'utf8'));
  assert.ok(typeof manifest === 'object' && manifest !== null && 'version' in manifest);
  assert.equal(manifest.version, PROBE_VERSION);
});

test('revision, repository and project default from CI variables, then the checkout', () => {
  const on = { MIATU_URL: 'http://127.0.0.1:1', MIATU_KEY: 'k' };
  const fromCi = resolveConfig(
    { ...on, GITHUB_SHA: 'a'.repeat(40), GITHUB_REPOSITORY: 'acme/api' },
    {},
    () => 'svc',
    { revision: () => 'b'.repeat(40), origin: () => 'git@github.com:acme/other.git' },
  );
  assert.equal(fromCi.kind, 'on');
  if (fromCi.kind !== 'on') return;
  assert.equal(fromCi.config.identity.revision, 'a'.repeat(40));
  assert.equal(fromCi.config.identity.repository, 'https://github.com/acme/api');
  assert.equal(fromCi.config.identity.project, 'api');

  const fromGit = resolveConfig(on, {}, () => 'svc', {
    revision: () => 'b'.repeat(40),
    origin: () => 'git@github.com:acme/other.git',
  });
  assert.equal(fromGit.kind === 'on' && fromGit.config.identity.revision, 'b'.repeat(40));
  assert.equal(fromGit.kind === 'on' && fromGit.config.identity.project, 'other');

  const explicit = resolveConfig({ ...on, MIATU_PROJECT: 'core', CIRCLE_SHA1: 'c1' }, {}, () => 'svc', NO_GIT);
  assert.equal(explicit.kind === 'on' && explicit.config.identity.project, 'core');
  assert.equal(explicit.kind === 'on' && explicit.config.identity.revision, 'c1');
});

test('this checkout is read without running git', () => {
  assert.match(gitRevision(process.cwd()) ?? '', /^[0-9a-f]{40}$/);
});

test('credentials in a repository URL never leave the process', () => {
  for (const [given, kept] of [
    ['https://x-access-token:ghp_1@github.com/a/b.git', 'https://github.com/a/b.git'],
    ['https://ghp_1@github.com/a/b', 'https://github.com/a/b'],
    ['https://u:p@ss@github.com/a/b', 'https://github.com/a/b'],
    ['ghp_1@github.com:a/b.git', 'github.com:a/b.git'],
    ['https://u:p/q@github.com/a/b', undefined],
    ['git@github.com:a/b.git', 'git@github.com:a/b.git'],
    ['ssh://git@github.com/a/b', 'ssh://git@github.com/a/b'],
    ['https://github.com/a/b?x=1', 'https://github.com/a/b?x=1'],
    ['a/b', 'a/b'],
  ] as const) {
    assert.equal(withoutCredentials(given), kept, given);
    for (const result of [
      resolve({ ...BASE, BUILDKITE_REPO: given }),
      resolve({ ...BASE, CIRCLE_REPOSITORY_URL: given }),
      resolve({ ...BASE, MIATU_REPOSITORY: given }),
      resolve(BASE, { repository: given }),
    ]) {
      assert.equal(result.kind === 'on' ? result.config.identity.repository : 'off', kept, given);
    }
  }
});
