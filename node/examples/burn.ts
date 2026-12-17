/**
 * A workload with a known split: `burnA` takes about 70% of the CPU and
 * `burnB` about 30%.
 *
 *   node --import @miatu/probe/register dist/examples/burn.js
 *
 * BURN_SECONDS (default 10) runs for a fixed time. BURN_WORK=<rounds> runs a
 * fixed amount of work instead, for timing the probe's overhead.
 */
const SHARE_A = 7;
const SHARE_B = 3;
const BATCH = 20_000;
const DEFAULT_SECONDS = 10;
const MIN_SLICE_MS = 4;
const SLICE_SPREAD_MS = 8;
const WORK_BATCHES_PER_SHARE = 40;

let sink = 0;

function burnA(batches: number, untilMs: number): void {
  let state = 0x9e3779b9;
  for (let batch = 0; batch < batches && performance.now() < untilMs; batch++) {
    for (let index = 0; index < BATCH; index++) {
      state ^= state << 13;
      state ^= state >>> 17;
      state ^= state << 5;
    }
  }
  sink ^= state;
}

function burnB(batches: number, untilMs: number): void {
  let state = 0x85ebca6b;
  for (let batch = 0; batch < batches && performance.now() < untilMs; batch++) {
    for (let index = 0; index < BATCH; index++) {
      state = Math.imul(state ^ (state >>> 15), 0x2c1b3c6d);
      state ^= state >>> 12;
      state = (state + index) | 0;
    }
  }
  sink ^= state;
}

/** A small deterministic generator, so slice lengths never lock onto the sampler's period. */
function sliceLengths(): () => number {
  let seed = 0x12345678;
  return () => {
    seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
    return MIN_SLICE_MS + (seed / 0x100000000) * SLICE_SPREAD_MS;
  };
}

const yieldToEventLoop = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));

async function burnForSeconds(seconds: number): Promise<void> {
  const nextSlice = sliceLengths();
  const end = performance.now() + seconds * 1000;
  while (performance.now() < end) {
    const slice = nextSlice();
    burnA(Number.MAX_SAFE_INTEGER, Math.min(performance.now() + slice * SHARE_A, end));
    burnB(Number.MAX_SAFE_INTEGER, Math.min(performance.now() + slice * SHARE_B, end));
    await yieldToEventLoop();
  }
}

async function burnRounds(rounds: number): Promise<void> {
  for (let round = 0; round < rounds; round++) {
    burnA(SHARE_A * WORK_BATCHES_PER_SHARE, Number.POSITIVE_INFINITY);
    burnB(SHARE_B * WORK_BATCHES_PER_SHARE, Number.POSITIVE_INFINITY);
    await yieldToEventLoop();
  }
}

const started = performance.now();
const rounds = Number(process.env['BURN_WORK'] ?? '');
if (Number.isInteger(rounds) && rounds > 0) {
  await burnRounds(rounds);
} else {
  const seconds = Number(process.env['BURN_SECONDS'] ?? '');
  await burnForSeconds(Number.isFinite(seconds) && seconds > 0 ? seconds : DEFAULT_SECONDS);
}
const elapsedMs = performance.now() - started;
process.stdout.write(`${JSON.stringify({ elapsedMs: Math.round(elapsedMs), sink })}\n`);
