import assert from 'node:assert/strict';
import { test } from 'node:test';
import { memorySink, probe, withOperation } from '../src/index.js';
import {
  EMPTY_TIMELINE,
  operationAt,
  operationName,
  startRecording,
  stopRecording,
  takeTimeline,
} from '../src/operations.js';
import { decodeGzippedProfile, type DecodedProfile } from './pprof-decode.js';

function spinLabelled(ms: number): number {
  let total = 0;
  const until = performance.now() + ms;
  while (performance.now() < until) total += Math.sqrt(total + 1);
  return total;
}

const yieldToEventLoop = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));

async function spinFor(ms: number): Promise<void> {
  const until = performance.now() + ms;
  while (performance.now() < until) {
    spinLabelled(10);
    await yieldToEventLoop();
  }
}

function valueFor(profiles: readonly DecodedProfile[], operation: string | undefined): number {
  let total = 0;
  for (const profile of profiles) {
    for (const sample of profile.samples) {
      if (sample.labels['operation'] === operation) total += sample.values.at(-1) ?? 0;
    }
  }
  return total;
}

test('a timeline answers the operation in force at a time', () => {
  const timeline = {
    times: new Float64Array([10, 20, 30]),
    values: new Uint32Array([1, 0, 2]),
    initial: 3,
    overflowed: false,
  };
  assert.equal(operationAt(timeline, 5), 3);
  assert.equal(operationAt(timeline, 10), 1);
  assert.equal(operationAt(timeline, 25), 0);
  assert.equal(operationAt(timeline, 99), 2);
  assert.equal(operationAt({ ...timeline, overflowed: true }, 99), 0, 'past an overflow: unlabelled');
  assert.equal(operationAt(EMPTY_TIMELINE, 1), 0);
});

test('withOperation notes its transitions and nesting keeps the outer name', async () => {
  startRecording();
  try {
    const inner = await withOperation('ops-test outer', async () => {
      await yieldToEventLoop();
      return withOperation('ops-test inner', () => 'done');
    });
    assert.equal(inner, 'done');
    const timeline = takeTimeline();
    const named = [...timeline.values].map((id) => operationName(id) ?? '-');
    assert.ok(named.includes('ops-test outer'), named.join(','));
    assert.ok(!named.includes('ops-test inner'), named.join(','));
    assert.equal(named.at(-1), '-', 'ends unlabelled');
  } finally {
    stopRecording();
  }
});

test('samples taken inside an operation carry its label, through awaits', async () => {
  const sink = memorySink();
  const handle = probe.start({ sink, profilePeriodSeconds: 3600, service: 'ops-test', signals: [] });
  assert.equal(handle.active, true);
  await withOperation('GET /labelled', () => spinFor(600));
  await spinFor(400);
  await handle.stop();

  const profiles = sink.batches.map((batch) => decodeGzippedProfile(batch.body));
  const labelled = valueFor(profiles, 'GET /labelled');
  const plain = valueFor(profiles, undefined);
  const share = labelled / (labelled + plain);
  // 600 ms of 1000 ms, give or take the event loop's own turns.
  assert.ok(Math.abs(share - 0.6) < 0.12, `labelled share ${share.toFixed(3)}`);
});
