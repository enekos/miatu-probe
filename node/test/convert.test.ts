import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  apportion,
  convertProfile,
  MAX_STACK_FRAMES,
  PROBE_FRAME_NAME,
  scriptUrls,
  type CpuProfile,
  type CpuProfileNode,
  type FrameLocator,
} from '../src/convert.js';
import { encodeProfile } from '../src/pprof.js';
import { decodeProfile, type DecodedProfile } from './pprof-decode.js';

const INTERVAL_MICROS = 10_000;
const APP = 'file:///repo/dist/app.js';
const PROBE = 'file:///repo/node_modules/@miatu/probe/dist/src/';

/** Built path as is; `app.js` maps to `src/app.ts`, forty lines further down. */
const frames: FrameLocator = {
  position(url, line) {
    if (url === APP) return { filename: 'src/app.ts', line: line + 1 + 40 };
    return { filename: url, line: line + 1 };
  },
  lineCount: (url) => (url === APP ? 30 : undefined),
};

function node(
  id: number,
  functionName: string,
  url: string,
  lineNumber: number,
  children: number[] = [],
  positionTicks?: Array<{ line: number; ticks: number }>,
): CpuProfileNode {
  return { id, callFrame: { functionName, url, lineNumber, columnNumber: 0 }, children, positionTicks };
}

function convert(profile: CpuProfile): { decoded: DecodedProfile; samples: number } {
  const converted = convertProfile({
    profile,
    startEpochMs: 1_797_498_302_536,
    intervalMicros: INTERVAL_MICROS,
    frames,
    ownUrlPrefix: PROBE,
  });
  return { decoded: decodeProfile(encodeProfile(converted.pprof)), samples: converted.samples };
}

function evenly(samples: number[]): Pick<CpuProfile, 'samples' | 'timeDeltas' | 'startTime' | 'endTime'> {
  return {
    samples,
    timeDeltas: samples.map(() => INTERVAL_MICROS),
    startTime: 0,
    endTime: (samples.length + 1) * INTERVAL_MICROS,
  };
}

const TREE: CpuProfileNode[] = [
  node(1, '(root)', '', -1, [2, 6, 7, 8]),
  node(2, 'main', APP, 0, [3, 5]),
  node(3, 'Ranker.score', APP, 9, [4], [
    { line: 12, ticks: 3 },
    { line: 14, ticks: 1 },
  ]),
  node(4, '', APP, 19),
  node(5, 'convertProfile', `${PROBE}convert.js`, 100),
  node(6, '(idle)', '', -1),
  node(7, '(garbage collector)', '', -1),
  node(8, '(program)', '', -1),
];

test('stacks come out leaf first with names, source paths and lines', () => {
  const { decoded, samples } = convert({ nodes: TREE, ...evenly([3, 3, 3, 3, 4]) });
  assert.equal(samples, 5);
  assert.deepEqual(decoded.sampleTypes, [
    { type: 'samples', unit: 'count' },
    { type: 'cpu', unit: 'nanoseconds' },
  ]);
  assert.deepEqual(decoded.periodType, { type: 'cpu', unit: 'nanoseconds' });
  assert.equal(decoded.period, INTERVAL_MICROS * 1000);
  assert.equal(decoded.timeNanos, 1_797_498_302_536_000_000n);
  assert.equal(decoded.durationNanos, 60_000_000n);

  const anonymous = decoded.samples.find((sample) => sample.frames[0]?.name === '(anonymous)');
  assert.deepEqual(anonymous?.frames, [
    { name: '(anonymous)', filename: 'src/app.ts', startLine: 60, line: 60 },
    { name: 'Ranker.score', filename: 'src/app.ts', startLine: 50, line: 50 },
    { name: 'main', filename: 'src/app.ts', startLine: 41, line: 41 },
  ]);
  assert.deepEqual(anonymous?.values, [1, INTERVAL_MICROS * 1000]);
  assert.deepEqual(anonymous?.labels, { thread: 'main' });
});

test('the sampled line of a leaf comes from positionTicks, split by ticks', () => {
  const { decoded } = convert({ nodes: TREE, ...evenly([3, 3, 3, 3]) });
  const byLine = new Map(decoded.samples.map((sample) => [sample.frames[0]?.line, sample.values]));
  assert.deepEqual(byLine.get(52), [3, 3 * INTERVAL_MICROS * 1000], 'generated line 12 → original 52');
  assert.deepEqual(byLine.get(54), [1, INTERVAL_MICROS * 1000]);
  assert.equal(decoded.samples.length, 2);
  for (const sample of decoded.samples) {
    assert.equal(sample.frames[0]?.name, 'Ranker.score');
    assert.equal(sample.frames[0]?.startLine, 50);
  }
});

test('ticks on lines the script does not have, or before the function, fall back to its start line', () => {
  const nodes = [
    node(1, '(root)', '', -1, [2, 3]),
    node(2, 'inliner', APP, 9, [], [
      { line: 548, ticks: 2 },
      { line: 3, ticks: 1 },
      { line: 11, ticks: 1 },
    ]),
    node(3, 'internal', 'node:internal/timers', 99, [], [{ line: 105, ticks: 1 }]),
  ];
  const { decoded } = convert({ nodes, ...evenly([2, 2, 2, 2, 3]) });
  const lines = decoded.samples.map((sample) => [sample.frames[0]?.name, sample.frames[0]?.line, sample.values[0]]);
  assert.deepEqual(lines.sort(), [
    ['inliner', 50, 3],
    ['inliner', 51, 1],
    ['internal', 100, 1],
  ]);
});

test('idle is dropped; garbage collection and program stay as synthetic frames', () => {
  const { decoded, samples } = convert({ nodes: TREE, ...evenly([6, 6, 6, 7, 8, 8]) });
  assert.equal(samples, 3);
  const names = decoded.samples.map((sample) => sample.frames.map((frame) => frame.name));
  assert.deepEqual(names.sort(), [['(garbage collector)'], ['(program)']]);
  const program = decoded.samples.find((sample) => sample.frames[0]?.name === '(program)');
  assert.deepEqual(program?.values, [2, 2 * INTERVAL_MICROS * 1000]);
  assert.equal(program?.frames[0]?.filename, '');
});

test("the probe's own stacks collapse into one synthetic frame", () => {
  const { decoded, samples } = convert({ nodes: TREE, ...evenly([5, 5, 4]) });
  assert.equal(samples, 3);
  const own = decoded.samples.find((sample) => sample.frames[0]?.name === PROBE_FRAME_NAME);
  assert.deepEqual(own?.frames, [{ name: PROBE_FRAME_NAME, filename: '', startLine: 0, line: 0 }]);
  assert.deepEqual(own?.values, [2, 2 * INTERVAL_MICROS * 1000]);
});

test('a sample weighs the time to the next one, capped at ten intervals', () => {
  const { decoded } = convert({
    nodes: TREE,
    samples: [4, 7, 4],
    timeDeltas: [INTERVAL_MICROS, 2 * INTERVAL_MICROS, 500 * INTERVAL_MICROS],
    startTime: 0,
    endTime: 503 * INTERVAL_MICROS + 4_000,
  });
  const anonymous = decoded.samples.find((sample) => sample.frames[0]?.name === '(anonymous)');
  const collector = decoded.samples.find((sample) => sample.frames[0]?.name === '(garbage collector)');
  assert.deepEqual(anonymous?.values, [2, (2 * INTERVAL_MICROS + 4_000) * 1000]);
  assert.deepEqual(collector?.values, [1, 10 * INTERVAL_MICROS * 1000], 'a 5 s hole is not charged to one sample');
});

test('a stack deeper than the wire limit keeps its leaf side', () => {
  const depth = 600;
  const nodes: CpuProfileNode[] = [node(1, '(root)', '', -1, [2])];
  for (let id = 2; id <= depth + 1; id++) {
    nodes.push(node(id, `f${id}`, 'file:///repo/dist/deep.js', id, id <= depth ? [id + 1] : []));
  }
  const { decoded } = convert({ nodes, ...evenly([depth + 1]) });
  const stack = decoded.samples[0]?.frames ?? [];
  assert.equal(stack.length, MAX_STACK_FRAMES);
  assert.equal(stack[0]?.name, `f${depth + 1}`);
});

test('an empty profile converts to no samples', () => {
  const { decoded, samples } = convert({ nodes: TREE, startTime: 0, endTime: 1000 });
  assert.equal(samples, 0);
  assert.equal(decoded.samples.length, 0);
});

test('script URLs are listed once and synthetic frames are skipped', () => {
  assert.deepEqual([...scriptUrls({ nodes: TREE, startTime: 0, endTime: 0 })].sort(), [`${PROBE}convert.js`, APP].sort());
});

test('apportioning keeps the total', () => {
  assert.deepEqual(apportion(10, [3, 1, 0]), [8, 2, 0]);
  assert.deepEqual(apportion(7, [1, 1, 1]), [3, 2, 2]);
  assert.deepEqual(apportion(5, [0, 0]), [0, 0]);
});
