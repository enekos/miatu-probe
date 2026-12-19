import assert from 'node:assert/strict';
import { test } from 'node:test';
import { parseSignals } from '../src/config.js';
import { memorySink, probe } from '../src/index.js';
import { LOOP_DELAY_FRAME_NAME } from '../src/convert.js';
import { decodeGzippedProfile, type DecodedProfile } from './pprof-decode.js';

function blockTheLoop(ms: number): number {
  let total = 0;
  const until = performance.now() + ms;
  while (performance.now() < until) total += Math.sqrt(total + 1);
  return total;
}

const retained: unknown[] = [];

function allocateRetained(count: number): void {
  for (let index = 0; index < count; index++) retained.push({ index, payload: new Array(64).fill(index) });
}

function churnGarbage(rounds: number): number {
  let kept = 0;
  for (let round = 0; round < rounds; round++) kept += new Array(10_000).fill(round).length;
  return kept;
}

const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

function total(profile: DecodedProfile, name?: string): number {
  let sum = 0;
  for (const sample of profile.samples) {
    if (name === undefined || sample.frames.some((frame) => frame.name === name)) sum += sample.values.at(-1) ?? 0;
  }
  return sum;
}

test('MIATU_PROFILE_SIGNALS picks the signals', () => {
  assert.deepEqual(parseSignals(undefined), ['loop', 'gc', 'heap']);
  assert.deepEqual(parseSignals('none'), []);
  assert.deepEqual(parseSignals(' GC, loop ,bogus'), ['loop', 'gc']);
});

test('loop delay, GC and heap arrive as profiles of their own kinds', async () => {
  const sink = memorySink();
  const handle = probe.start({ sink, profilePeriodSeconds: 3600, service: 'signals-test' });
  assert.equal(handle.active, true);
  await sleep(50);
  for (let index = 0; index < 4; index++) {
    blockTheLoop(80);
    await sleep(20);
  }
  allocateRetained(50_000);
  churnGarbage(400);
  await sleep(50);
  await handle.stop();

  const byKind = new Map(sink.batches.map((batch) => [batch.kind, decodeGzippedProfile(batch.body)]));
  assert.deepEqual([...byKind.keys()].sort(), ['cpu', 'gc_time', 'inuse_space', 'loop_delay_time']);

  const loop = byKind.get('loop_delay_time');
  assert.deepEqual(loop?.sampleTypes.at(-1), { type: 'loop_delay_time', unit: 'nanoseconds' });
  const lagMs = total(loop!) / 1e6;
  // Four stretches of 80 ms each delay the 10 ms timer by about 70 ms or more.
  assert.ok(lagMs > 200 && lagMs < 600, `loop delay ${lagMs.toFixed(0)} ms`);
  const blamed = total(loop!, 'blockTheLoop') / total(loop!);
  assert.ok(blamed > 0.8, `share of the delay on blockTheLoop: ${blamed.toFixed(2)}`);
  assert.ok(!loop!.samples.some((sample) => sample.frames[0]?.name === LOOP_DELAY_FRAME_NAME));

  const gc = byKind.get('gc_time');
  assert.deepEqual(gc?.sampleTypes.at(-1), { type: 'gc_time', unit: 'nanoseconds' });
  assert.ok(total(gc!) > 0);
  for (const sample of gc!.samples) {
    assert.equal(sample.frames.at(-1)?.name, '(garbage collector)');
    assert.match(sample.frames[0]?.name ?? '', /^\((minor|major|incremental|weak callbacks|other)\)$/);
  }

  const heap = byKind.get('inuse_space');
  assert.deepEqual(heap?.sampleTypes.at(-1), { type: 'inuse_space', unit: 'bytes' });
  const allocated = total(heap!, 'allocateRetained');
  assert.ok(allocated > 1_000_000, `live bytes under allocateRetained: ${allocated}`);
  const frame = heap!.samples.flatMap((sample) => sample.frames).find((f) => f.name === 'allocateRetained');
  assert.equal(frame?.filename, 'node/test/signals.test.ts');
  retained.length = 0;
});
