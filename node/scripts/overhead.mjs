// Wall time of the burn workload with a fixed amount of work, probe off and on.
//   node scripts/overhead.mjs [rounds=7] [work=auto] [--budget=PERCENT] [--quick]
// With --budget, exits 1 when the default configuration (99 Hz, 60 s windows,
// loop/GC/heap on) slows the work's median by more than PERCENT.
import { spawn } from 'node:child_process';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const burn = path.join(root, 'dist', 'examples', 'burn.js');
const flags = process.argv.slice(2).filter((arg) => arg.startsWith('--'));
const positional = process.argv.slice(2).filter((arg) => !arg.startsWith('--'));
const rounds = Number(positional[0] ?? 7);
const budgetFlag = flags.find((flag) => flag.startsWith('--budget='));
const budget = budgetFlag === undefined ? undefined : Number(budgetFlag.slice('--budget='.length));
const quick = flags.includes('--quick');
const TARGET_MS = 5000;

const server = http.createServer((request, response) => {
  request.resume();
  request.on('end', () => response.end('{"samples":0,"stacks":0,"frames":0}'));
});
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
const origin = `http://127.0.0.1:${server.address().port}`;

const baseEnv = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith('MIATU_')));
const on = { MIATU_URL: origin, MIATU_KEY: 'bench' };
const register = ['--import', '@miatu/probe/register'];
const DEFAULT_VARIANT = '99 Hz, 60 s windows (default)';
const allVariants = [
  { name: 'no probe', args: [], env: {} },
  { name: 'registered, inert (no URL)', args: register, env: {} },
  { name: DEFAULT_VARIANT, args: register, env: { ...on, MIATU_PROFILE_HZ: '99' } },
  { name: '99 Hz, 60 s windows, CPU only', args: register, env: { ...on, MIATU_PROFILE_HZ: '99', MIATU_PROFILE_SIGNALS: 'none' } },
  { name: '99 Hz, 1 s windows', args: register, env: { ...on, MIATU_PROFILE_HZ: '99', MIATU_PROFILE_PERIOD: '1' } },
  { name: '1000 Hz (inspector default), 60 s windows', args: register, env: { ...on, MIATU_PROFILE_HZ: '1000' } },
  { name: '1000 Hz, 1 s windows', args: register, env: { ...on, MIATU_PROFILE_HZ: '1000', MIATU_PROFILE_PERIOD: '1' } },
];
const variants = quick
  ? allVariants.filter((variant) => ['no probe', DEFAULT_VARIANT, '99 Hz, 1 s windows'].includes(variant.name))
  : allVariants;

function run(variant, work) {
  return new Promise((resolve, reject) => {
    const started = performance.now();
    const child = spawn(process.execPath, [...variant.args, burn], {
      cwd: root,
      env: { ...baseEnv, ...variant.env, BURN_WORK: String(work) },
      stdio: ['ignore', 'pipe', 'inherit'],
    });
    let stdout = '';
    child.stdout.on('data', (chunk) => (stdout += chunk));
    child.on('error', reject);
    child.on('close', (code) => {
      if (code !== 0) reject(new Error(`${variant.name} exited ${code}`));
      else resolve({ wallMs: performance.now() - started, workMs: JSON.parse(stdout).elapsedMs });
    });
  });
}

const median = (values) => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)];

let work = Number(positional[1] ?? 0);
if (!(work > 0)) {
  const probeRun = await run(variants[0], 200);
  work = Math.round((200 * TARGET_MS) / probeRun.workMs);
}
const results = variants.map(() => ({ wall: [], work: [] }));
for (let round = 0; round < rounds; round++) {
  for (const [index, variant] of variants.entries()) {
    const result = await run(variant, work);
    results[index].wall.push(result.wallMs);
    results[index].work.push(result.workMs);
  }
}
server.close();

const baseline = { work: median(results[0].work), wall: median(results[0].wall), minWork: Math.min(...results[0].work) };
const percent = (value, base) => `${(((value - base) / base) * 100).toFixed(2)}%`.padStart(8);
console.log(`node ${process.version}, ${rounds} rounds, BURN_WORK=${work}`);
console.log('variant'.padEnd(44), 'work ms (median)', ' vs off', ' work ms (min)', ' vs off', ' wall ms (median)', ' vs off');
for (const [index, variant] of variants.entries()) {
  const work = median(results[index].work);
  const minWork = Math.min(...results[index].work);
  const wall = median(results[index].wall);
  console.log(
    variant.name.padEnd(44),
    String(work).padStart(16),
    percent(work, baseline.work),
    String(minWork).padStart(14),
    percent(minWork, baseline.minWork),
    wall.toFixed(0).padStart(17),
    percent(wall, baseline.wall),
  );
}

if (budget !== undefined) {
  const index = variants.findIndex((variant) => variant.name === DEFAULT_VARIANT);
  // Rounds alternate the variants, so each round's pair saw the same machine;
  // the median of the paired ratios shrugs off a noisy round.
  const slowdown = median(
    results[index].work.map((probed, round) => ((probed - results[0].work[round]) / results[0].work[round]) * 100),
  );
  console.log(`default configuration: ${slowdown.toFixed(2)}% slower, median of paired rounds (budget ${budget}%)`);
  if (slowdown > budget) {
    console.error(`overhead ${slowdown.toFixed(2)}% is over the ${budget}% budget`);
    process.exit(1);
  }
}
