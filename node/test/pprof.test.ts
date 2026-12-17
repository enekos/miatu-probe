import assert from 'node:assert/strict';
import { test } from 'node:test';
import { encodeProfile, ProtoWriter, type PprofProfile } from '../src/pprof.js';
import { decodeProfile } from './pprof-decode.js';

test('varints match the protobuf encoding at the boundaries', () => {
  const cases: ReadonlyArray<[number, number[]]> = [
    [0, [0]],
    [1, [1]],
    [127, [0x7f]],
    [128, [0x80, 0x01]],
    [300, [0xac, 0x02]],
    [2 ** 32, [0x80, 0x80, 0x80, 0x80, 0x10]],
    [Number.MAX_SAFE_INTEGER, [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x0f]],
  ];
  for (const [value, bytes] of cases) {
    const writer = new ProtoWriter();
    writer.varint(value);
    assert.deepEqual([...writer.finish()], bytes, `varint ${value}`);
  }
  const wide = new ProtoWriter();
  wide.varint64(0xffffffffffffffffn);
  assert.deepEqual([...wide.finish()], [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01]);
  assert.throws(() => new ProtoWriter().varint(-1), RangeError);
  assert.throws(() => new ProtoWriter().varint(1.5), RangeError);
});

test('a profile survives encoding and an independent decoding', () => {
  const profile: PprofProfile = {
    sampleTypes: [
      { type: 'samples', unit: 'count' },
      { type: 'cpu', unit: 'nanoseconds' },
    ],
    samples: [
      { locationIds: [2, 1], values: [3, 30_303_000], labels: [{ key: 'thread', value: 'main' }] },
      { locationIds: [1], values: [1, 10_101_000], labels: [] },
    ],
    locations: [
      { id: 1, lines: [{ functionId: 1, line: 10 }] },
      { id: 2, lines: [{ functionId: 2, line: 42 }] },
    ],
    functions: [
      { id: 1, name: 'main', filename: 'src/main.ts', startLine: 10 },
      { id: 2, name: 'Ranker.score', filename: 'src/ranker.ts', startLine: 40 },
    ],
    timeNanos: 1_797_498_302_536_000_000n,
    durationNanos: 60_000_000_000n,
    periodType: { type: 'cpu', unit: 'nanoseconds' },
    period: 10_101_000,
  };
  const decoded = decodeProfile(encodeProfile(profile));

  assert.deepEqual(decoded.sampleTypes, profile.sampleTypes);
  assert.deepEqual(decoded.periodType, { type: 'cpu', unit: 'nanoseconds' });
  assert.equal(decoded.period, 10_101_000);
  assert.equal(decoded.timeNanos, profile.timeNanos);
  assert.equal(decoded.durationNanos, profile.durationNanos);
  assert.deepEqual(decoded.samples[0], {
    frames: [
      { name: 'Ranker.score', filename: 'src/ranker.ts', startLine: 40, line: 42 },
      { name: 'main', filename: 'src/main.ts', startLine: 10, line: 10 },
    ],
    values: [3, 30_303_000],
    labels: { thread: 'main' },
  });
  assert.deepEqual(decoded.samples[1]?.values, [1, 10_101_000]);
});
