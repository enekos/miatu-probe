/** Stays alive and busy until it is signalled. With APP_HANDLES_SIGTERM (`on` or `once`) it shuts itself down. */
let total = 0;
function work(): void {
  const until = performance.now() + 5;
  while (performance.now() < until) total += Math.sqrt(total + 1);
}
setInterval(work, 10);

const handled = process.env['APP_HANDLES_SIGTERM'];
const drainMs = Number(process.env['APP_DRAINS_MS'] ?? 300);
if (handled === 'on' || handled === 'once') {
  process[handled]('SIGTERM', () => {
    process.stdout.write('app-handled-sigterm\n');
    setTimeout(() => {
      process.stdout.write('app-drained\n');
      process.exit(0);
    }, drainMs);
  });
}
// The probe started after the application's own handlers were in place.
if (process.env['START_PROBE_LATE'] === '1') {
  const { probe } = await import('@miatu/probe');
  probe.start();
}
setTimeout(() => process.stdout.write('ready\n'), 400);
