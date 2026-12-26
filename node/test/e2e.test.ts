import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import { decodeGzippedProfile, inclusiveShare, type DecodedProfile } from './pprof-decode.js';
import { BURN_SCRIPT, deadOrigin, fakeServer, FIXTURES, PACKAGE_ROOT, REGISTER, runNode } from './support.js';

const BURN_SOURCE = path.join(PACKAGE_ROOT, 'examples', 'burn.ts');
const BURN_SECONDS = 5;
const SHARE_TOLERANCE = 0.07;
const EXPECTED_HZ = 99;

function lineOf(source: string, needle: string): number {
  const index = source.split('\n').findIndex((line) => line.includes(needle));
  assert.ok(index >= 0, `${needle} is in the source`);
  return index + 1;
}

function sampleCount(profiles: readonly DecodedProfile[]): number {
  return profiles.reduce(
    (total, profile) => total + profile.samples.reduce((sum, sample) => sum + (sample.values[0] ?? 0), 0),
    0,
  );
}

test('the 70/30 workload is reported within 7 points, with .ts paths and lines', async () => {
  const server = await fakeServer();
  try {
    const result = await runNode(BURN_SCRIPT, {
      nodeArgs: REGISTER,
      env: {
        MIATU_URL: server.origin,
        MIATU_KEY: 'e2e-key',
        MIATU_PROJECT: 'demo project',
        MIATU_SERVICE: 'burn',
        MIATU_VERSION: '1.2.3',
        MIATU_ENV: 'test',
        MIATU_REVISION: 'abc123',
        MIATU_REPOSITORY: 'https://github.com/acme/burn',
        MIATU_PROFILE_PERIOD: '2',
        BURN_SECONDS: String(BURN_SECONDS),
      },
    });
    assert.equal(result.code, 0, result.stderr);
    assert.deepEqual(result.stderr.trim().split('\n'), [
      '[miatu-probe] profiling service=burn project=demo project env=test revision=abc123 to ' +
        `${server.origin}: cpu at 99 Hz, 2 s windows`,
      '[miatu-probe] first profile delivered',
    ]);
    assert.ok(server.requests.length >= 3, `uploads: ${server.requests.length}`);

    for (const request of server.requests) {
      assert.equal(request.method, 'POST');
      assert.equal(request.path, '/api/projects/demo%20project/profiles');
      assert.deepEqual(Object.fromEntries(request.query), {
        service: 'burn',
        runtime: 'node',
        version: '1.2.3',
        env: 'test',
        revision: 'abc123',
        repository: 'https://github.com/acme/burn',
        probe: 'miatu-probe-node/0.1.0',
      });
      assert.equal(request.headers.authorization, 'Bearer e2e-key');
      assert.equal(request.headers['content-type'], 'application/octet-stream');
      assert.deepEqual([...request.body.subarray(0, 2)], [0x1f, 0x8b]);
    }

    const profiles = server.requests.map((request) => decodeGzippedProfile(request.body));
    for (const profile of profiles) {
      assert.deepEqual(profile.sampleTypes, [
        { type: 'samples', unit: 'count' },
        { type: 'cpu', unit: 'nanoseconds' },
      ]);
      assert.equal(profile.period, 10_101_000);
      assert.ok(profile.durationNanos > 0n);
      assert.ok(Math.abs(Number(profile.timeNanos / 1_000_000n) - Date.now()) < 60_000);
    }

    const shareA = inclusiveShare(profiles, 'burnA');
    const shareB = inclusiveShare(profiles, 'burnB');
    const samples = sampleCount(profiles);
    const covered = profiles.reduce((total, profile) => total + Number(profile.durationNanos) / 1e9, 0);
    console.log(
      `burnA ${(shareA * 100).toFixed(1)}% burnB ${(shareB * 100).toFixed(1)}% ` +
        `samples ${samples} windows ${profiles.length} covered ${covered.toFixed(2)}s`,
    );
    assert.ok(Math.abs(shareA - 0.7) <= SHARE_TOLERANCE, `burnA share ${shareA}`);
    assert.ok(Math.abs(shareB - 0.3) <= SHARE_TOLERANCE, `burnB share ${shareB}`);
    assert.ok(samples >= 0.85 * EXPECTED_HZ * BURN_SECONDS, `samples ${samples}`);
    // The process also runs before and after the burn; a slow machine stretches both.
    assert.ok(samples <= 1.15 * EXPECTED_HZ * (BURN_SECONDS + 2), `samples ${samples}`);
    assert.ok(covered >= BURN_SECONDS * 0.98, `windows cover ${covered}s of ${BURN_SECONDS}s`);

    const source = readFileSync(BURN_SOURCE, 'utf8');
    const expected = {
      burnA: { start: lineOf(source, 'function burnA('), end: lineOf(source, 'function burnB(') },
      burnB: { start: lineOf(source, 'function burnB('), end: lineOf(source, 'function sliceLengths(') },
    };
    for (const [name, lines] of Object.entries(expected)) {
      const leaves = profiles
        .flatMap((profile) => profile.samples)
        .filter((sample) => sample.frames[0]?.name === name)
        .map((sample) => sample.frames[0]);
      assert.ok(leaves.length > 0, `${name} is a leaf`);
      const sampledLines = new Set<number>();
      for (const frame of leaves) {
        assert.equal(frame?.filename, 'node/examples/burn.ts');
        assert.equal(frame?.startLine, lines.start, `${name} starts at line ${lines.start}`);
        assert.ok((frame?.line ?? 0) >= lines.start && (frame?.line ?? 0) < lines.end, `${name} sampled at ${frame?.line}`);
        sampledLines.add(frame?.line ?? 0);
      }
      assert.ok([...sampledLines].some((line) => line > lines.start), `${name} has sampled lines inside its body`);
    }
  } finally {
    await server.close();
  }
});

test('without MIATU_URL or MIATU_KEY, or with MIATU_PROBE=off, nothing is sent', async () => {
  const server = await fakeServer();
  try {
    const cases: Array<[Record<string, string>, string]> = [
      [{}, ''],
      [{ MIATU_KEY: 'k' }, '[miatu-probe] the probe stays off: MIATU_URL is not set\n'],
      [{ MIATU_URL: server.origin }, '[miatu-probe] the probe stays off: MIATU_KEY is not set\n'],
      [{ MIATU_URL: server.origin, MIATU_KEY: 'k', MIATU_PROBE: 'off' }, ''],
    ];
    for (const [env, stderr] of cases) {
      const result = await runNode(BURN_SCRIPT, { nodeArgs: REGISTER, env: { ...env, BURN_SECONDS: '0.3' } });
      assert.equal(result.code, 0, result.stderr);
      assert.equal(result.stderr, stderr);
    }
    assert.equal(server.requests.length, 0);
  } finally {
    await server.close();
  }
});

test('the process exits promptly: a 60 s window does not hold it open', async () => {
  const server = await fakeServer();
  try {
    const result = await runNode(BURN_SCRIPT, {
      nodeArgs: REGISTER,
      env: { MIATU_URL: server.origin, MIATU_KEY: 'k', BURN_SECONDS: '0.5' },
    });
    const { elapsedMs } = JSON.parse(result.stdout) as { elapsedMs: number };
    console.log(`wall ${result.wallMs.toFixed(0)} ms for ${elapsedMs} ms of work`);
    assert.equal(result.code, 0, result.stderr);
    assert.ok(result.wallMs - elapsedMs < 1500, `exit took ${result.wallMs - elapsedMs} ms beyond the work`);
    assert.equal(server.requests.length, 1, 'the last window is flushed before exit');
  } finally {
    await server.close();
  }
});

test('with the server down the application runs, exits 0 and is not delayed', async () => {
  const result = await runNode(BURN_SCRIPT, {
    nodeArgs: REGISTER,
    env: { MIATU_URL: await deadOrigin(), MIATU_KEY: 'k', MIATU_PROFILE_PERIOD: '0.5', BURN_SECONDS: '1.5' },
  });
  const { elapsedMs } = JSON.parse(result.stdout) as { elapsedMs: number };
  console.log(`server down: wall ${result.wallMs.toFixed(0)} ms for ${elapsedMs} ms of work`);
  assert.equal(result.code, 0, result.stderr);
  assert.ok(result.wallMs - elapsedMs < 1500);
  const notices = result.stderr.trim().split('\n');
  assert.equal(notices.length, 2, `the start line and one notice, not one per failure: ${result.stderr}`);
  assert.match(notices[0] ?? '', /^\[miatu-probe\] profiling service=/);
  assert.match(notices[1] ?? '', /^\[miatu-probe\] the server cannot be reached/);
});

test('an application with its own SIGTERM handler still gets the signal, and the window is flushed', async () => {
  const server = await fakeServer();
  try {
    const result = await runNode(path.join(FIXTURES, 'busy.js'), {
      nodeArgs: REGISTER,
      env: { MIATU_URL: server.origin, MIATU_KEY: 'k', APP_HANDLES_SIGTERM: 'on' },
      onStdout: (text, kill) => {
        if (text.includes('ready')) kill('SIGTERM');
      },
    });
    assert.match(result.stdout, /app-handled-sigterm/);
    assert.equal(result.code, 0);
    assert.equal(result.signal, null);
    assert.ok(server.requests.length >= 1, 'flushed on SIGTERM');
    assert.ok(decodeGzippedProfile(server.requests[0]?.body ?? new Uint8Array()).samples.length > 0);
  } finally {
    await server.close();
  }
});

for (const late of [false, true]) {
  test(`a \`once\` handler set ${late ? 'before' : 'after'} the probe starts drains to its end`, async () => {
    const server = await fakeServer();
    try {
      const result = await runNode(path.join(FIXTURES, 'busy.js'), {
        nodeArgs: late ? [] : REGISTER,
        env: {
          MIATU_URL: server.origin,
          MIATU_KEY: 'k',
          APP_HANDLES_SIGTERM: 'once',
          APP_DRAINS_MS: '1000',
          ...(late ? { START_PROBE_LATE: '1' } : {}),
        },
        onStdout: (text, kill) => {
          if (text.includes('ready')) kill('SIGTERM');
        },
      });
      assert.match(result.stdout, /app-drained/);
      assert.equal(result.code, 0, result.stderr);
      assert.equal(result.signal, null);
      assert.ok(server.requests.length >= 1, 'flushed on SIGTERM');
    } finally {
      await server.close();
    }
  });
}

test('without an application handler SIGTERM still terminates the process, after a flush', async () => {
  const server = await fakeServer();
  try {
    const result = await runNode(path.join(FIXTURES, 'busy.js'), {
      nodeArgs: REGISTER,
      env: { MIATU_URL: server.origin, MIATU_KEY: 'k' },
      onStdout: (text, kill) => {
        if (text.includes('ready')) kill('SIGTERM');
      },
    });
    assert.equal(result.signal, 'SIGTERM');
    assert.equal(result.code, null);
    assert.equal(server.requests.length, 1);
    console.log(`SIGTERM to exit, flush included: ${(result.wallMs - 400).toFixed(0)} ms after ready`);
    assert.ok(result.wallMs < 3000);
  } finally {
    await server.close();
  }
});

test('SIGTERM with the server down still terminates the process', async () => {
  const result = await runNode(path.join(FIXTURES, 'busy.js'), {
    nodeArgs: REGISTER,
    env: { MIATU_URL: await deadOrigin(), MIATU_KEY: 'k' },
    onStdout: (text, kill) => {
      if (text.includes('ready')) kill('SIGTERM');
    },
  });
  assert.equal(result.signal, 'SIGTERM');
  assert.ok(result.wallMs < 3000);
});

test('--require starts the probe in a CommonJS application', async () => {
  const server = await fakeServer();
  try {
    const result = await runNode(path.join(FIXTURES, 'common.cjs'), {
      nodeArgs: ['--require', '@miatu/probe/register'],
      env: { MIATU_URL: server.origin, MIATU_KEY: 'k' },
    });
    assert.equal(result.code, 0, result.stderr);
    assert.match(result.stdout, /commonjs-done function/);
    assert.equal(server.requests.length, 1);
    const profile = decodeGzippedProfile(server.requests[0]?.body ?? new Uint8Array());
    assert.ok(inclusiveShare([profile], 'spinCommonJs') > 0.7);
    const leaf = profile.samples.find((sample) => sample.frames[0]?.name === 'spinCommonJs');
    assert.equal(leaf?.frames[0]?.filename, 'node/test/fixtures/common.cts');
  } finally {
    await server.close();
  }
});

test('worker threads are left alone: the probe starts on the main thread only', async () => {
  const server = await fakeServer();
  try {
    const result = await runNode(path.join(FIXTURES, 'with-worker.js'), {
      nodeArgs: REGISTER,
      env: { MIATU_URL: server.origin, MIATU_KEY: 'k' },
    });
    assert.equal(result.code, 0, result.stderr);
    assert.match(result.stdout, /worker-done/);
    const profiles = server.requests.map((request) => decodeGzippedProfile(request.body));
    assert.equal(inclusiveShare(profiles, 'spinInWorker'), 0, 'worker CPU is not profiled');
    for (const sample of profiles.flatMap((profile) => profile.samples)) {
      assert.equal(sample.labels['thread'], 'main');
    }
  } finally {
    await server.close();
  }
});
