// Soak: the probe profiles a busy process while the server is unreachable;
// the process's memory must stay bounded.
//   node scripts/soak.mjs [--seconds=60] [--growth-mib=16] [--mode=silent|refused]
// `silent` is a server that accepts and never answers (every upload waits out
// its timeout); `refused`, a port nobody listens on. Windows are 0.5 s so the
// upload queue fills within seconds. RSS is read with `ps` every second; the
// check is the growth from the end of the first tenth of the run to the peak
// after it. Exits 1 above the budget.
import { spawn, execFileSync } from 'node:child_process';
import net from 'node:net';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const burn = path.join(root, 'dist', 'examples', 'burn.js');
const flag = (name, fallback) => {
  const found = process.argv.find((arg) => arg.startsWith(`--${name}=`));
  return found === undefined ? fallback : found.slice(name.length + 3);
};
const seconds = Number(flag('seconds', '60'));
const growthBudgetMib = Number(flag('growth-mib', '16'));
const mode = flag('mode', 'silent');
// For narrowing a leak down: `--signals=none`, `--probe=off`.
const extra = {};
if (flag('signals', undefined) !== undefined) extra.MIATU_PROFILE_SIGNALS = flag('signals', undefined);
if (flag('probe', undefined) !== undefined) extra.MIATU_PROBE = flag('probe', undefined);

const held = [];
const server = net.createServer((socket) => held.push(socket));
let origin;
if (mode === 'silent') {
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  origin = `http://127.0.0.1:${server.address().port}`;
} else {
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const port = server.address().port;
  await new Promise((resolve) => server.close(resolve));
  origin = `http://127.0.0.1:${port}`;
}

const env = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith('MIATU_')));
const child = spawn(process.execPath, ['--import', '@miatu/probe/register', burn], {
  cwd: root,
  env: { ...env, MIATU_URL: origin, MIATU_KEY: 'soak', MIATU_PROFILE_PERIOD: '0.5', BURN_SECONDS: String(seconds), ...extra },
  stdio: ['ignore', 'pipe', 'pipe'],
});
let stderr = '';
child.stderr.on('data', (chunk) => (stderr += chunk));
child.stdout.resume();

const rssKib = () => {
  try {
    return Number(execFileSync('ps', ['-o', 'rss=', '-p', String(child.pid)], { encoding: 'utf8' }).trim());
  } catch {
    return undefined;
  }
};
const started = performance.now();
let first;
let baseline;
let peak = 0;
const trace = [];
const timer = setInterval(() => {
  const rss = rssKib();
  if (rss === undefined || !(rss > 0)) return;
  first ??= rss;
  const tenth = Math.floor((performance.now() - started) / (seconds * 100));
  if (trace.length <= tenth) trace.push((rss / 1024).toFixed(0));
  if (performance.now() - started >= (seconds * 1000) / 10) {
    baseline ??= rss;
    peak = Math.max(peak, rss);
  }
}, 1000);
const code = await new Promise((resolve) => child.on('close', resolve));
clearInterval(timer);
for (const socket of held) socket.destroy();
server.close();

const mib = (kib) => (kib / 1024).toFixed(1);
const growth = Math.max(peak - (baseline ?? first ?? 0), 0);
console.log(
  `soak: ${seconds}s, server ${mode}: rss first ${mib(first ?? 0)} MiB, after warm-up ${mib(baseline ?? 0)} MiB, ` +
    `peak ${mib(peak)} MiB, growth ${mib(growth)} MiB (budget ${growthBudgetMib} MiB), exit ${code}; ` +
    `rss by tenths: ${trace.join(' ')} MiB`,
);
if (code !== 0) {
  console.error(`the application exited ${code}\n${stderr}`);
  process.exit(1);
}
if (growth > growthBudgetMib * 1024) {
  console.error(`memory grew ${mib(growth)} MiB`);
  process.exit(1);
}
