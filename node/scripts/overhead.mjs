// Wall time of the burn workload with a fixed amount of work, probe off and on.
//   node scripts/overhead.mjs [rounds=7] [work=auto]
import { spawn } from 'node:child_process';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const burn = path.join(root, 'dist', 'examples', 'burn.js');
const rounds = Number(process.argv[2] ?? 7);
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
const variants = [
  { name: 'no probe', args: [], env: {} },
  { name: 'registered, inert (no URL)', args: register, env: {} },
  { name: '99 Hz, 60 s windows', args: register, env: { ...on, MIATU_PROFILE_HZ: '99' } },
  { name: '99 Hz, 1 s windows', args: register, env: { ...on, MIATU_PROFILE_HZ: '99', MIATU_PROFILE_PERIOD: '1' } },
  { name: '1000 Hz (inspector default), 60 s windows', args: register, env: { ...on, MIATU_PROFILE_HZ: '1000' } },
  { name: '1000 Hz, 1 s windows', args: register, env: { ...on, MIATU_PROFILE_HZ: '1000', MIATU_PROFILE_PERIOD: '1' } },
];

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

let work = Number(process.argv[3] ?? 0);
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
