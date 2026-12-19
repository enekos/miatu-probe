import assert from 'node:assert/strict';
import { test } from 'node:test';
import { memorySink, probe } from '../src/index.js';
import { decodeGzippedProfile, inclusiveShare } from './pprof-decode.js';

function spinInTest(ms: number): number {
  let total = 0;
  const until = performance.now() + ms;
  while (performance.now() < until) total += Math.sqrt(total + 1);
  return total;
}

const yieldToEventLoop = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));

async function spinFor(ms: number): Promise<void> {
  const until = performance.now() + ms;
  while (performance.now() < until) {
    spinInTest(20);
    await yieldToEventLoop();
  }
}

test('without a URL, a key or a sink the probe is inert', async () => {
  const handle = probe.start({ url: '', key: '' });
  assert.equal(handle.active, false);
  assert.equal(handle.stats().profiles, 0);
  await handle.flush();
  await handle.stop();
});

test('a started probe rotates windows into the sink and reports its counters', async () => {
  const sink = memorySink();
  const handle = probe.start({ sink, profilePeriodSeconds: 0.5, service: 'probe-test', signals: [] });
  assert.equal(handle.active, true);
  assert.equal(probe.start({ sink: memorySink() }), handle, 'a second start returns the running probe');

  await spinFor(1300);
  await handle.stop();
  assert.equal(handle.active, false);

  const stats = handle.stats();
  assert.ok(stats.profiles >= 3, `profiles: ${stats.profiles}`);
  assert.equal(stats.profiles, sink.batches.length);
  assert.equal(stats.errors, 0);
  assert.equal(stats.rotation, 'overlapping');
  assert.equal(stats.samples, sink.batches.reduce((total, batch) => total + batch.samples, 0));
  assert.ok(stats.samples > 0.8 * 99 * 1.3, `samples: ${stats.samples}`);
  assert.ok(stats.sourceMaps >= 1);

  const profiles = sink.batches.map((batch) => decodeGzippedProfile(batch.body));
  assert.ok(inclusiveShare(profiles, 'spinInTest') > 0.8);
  const leaf = profiles.flatMap((profile) => profile.samples).find((sample) => sample.frames[0]?.name === 'spinInTest');
  assert.equal(leaf?.frames[0]?.filename, 'node/test/probe.test.ts');

  const windows = sink.batches.map((batch) => [batch.startEpochMs, batch.startEpochMs + batch.durationMs] as const);
  for (let index = 1; index < windows.length; index++) {
    const gap = (windows[index]?.[0] ?? 0) - (windows[index - 1]?.[1] ?? 0);
    assert.ok(Math.abs(gap) < 50, `window ${index} starts ${gap} ms after the previous one ends`);
  }

  await handle.stop();
  const again = probe.start({ sink: memorySink() });
  assert.notEqual(again, handle, 'after a stop a new probe can start');
  await again.stop();
});

test('flush ends the current window early and profiling goes on', async () => {
  const sink = memorySink();
  const handle = probe.start({ sink, profilePeriodSeconds: 3600, signals: [] });
  await spinFor(200);
  await handle.flush();
  assert.equal(sink.batches.length, 1);
  assert.equal(handle.active, true);
  await spinFor(200);
  await handle.stop();
  assert.equal(sink.batches.length, 2);
});

test('without console.profile the probe falls back to stop and start', async () => {
  const original = console.profile;
  console.profile = () => undefined;
  const sink = memorySink();
  try {
    const handle = probe.start({ sink, profilePeriodSeconds: 0.3, signals: [] });
    assert.equal(handle.stats().rotation, 'stop-start');
    await spinFor(700);
    await handle.stop();
    assert.equal(handle.stats().errors, 0);
    assert.ok(sink.batches.length >= 2, `windows: ${sink.batches.length}`);
    const profiles = sink.batches.map((batch) => decodeGzippedProfile(batch.body));
    assert.ok(inclusiveShare(profiles, 'spinFor') > 0.7);
  } finally {
    console.profile = original;
  }
});

test('a throwing sink is counted and never reaches the caller', async () => {
  const handle = probe.start({
    sink: {
      push() {
        throw new Error('sink broke');
      },
      flush: () => Promise.reject(new Error('flush broke')),
      stats: () => ({ uploadsOk: 0, uploadsFailed: 0, dropped: 0, queued: 0, queuedBytes: 0 }),
    },
    logger: () => undefined,
    signals: [],
  });
  await spinFor(100);
  await handle.flush();
  await handle.stop();
  assert.ok(handle.stats().errors >= 1);
});

test('profileFor returns a gzip-compressed pprof of this thread', async () => {
  const pending = probe.profileFor(400);
  await spinFor(350);
  const body = await pending;
  assert.deepEqual([...body.subarray(0, 2)], [0x1f, 0x8b]);
  const profile = decodeGzippedProfile(body);
  assert.deepEqual(profile.sampleTypes.at(-1), { type: 'cpu', unit: 'nanoseconds' });
  // By now V8 has optimised `spinFor` with `spinInTest` inlined, and a profiler started
  // afterwards sees such code without its inlined frames: the caller is what it can name.
  const share = inclusiveShare([profile], 'spinFor');
  assert.ok(share > 0.7, `spinFor share ${share}`);
});
