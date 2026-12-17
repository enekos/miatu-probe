/** Stays alive and busy until it is signalled. With APP_HANDLES_SIGTERM it shuts itself down. */
let total = 0;
function work(): void {
  const until = performance.now() + 5;
  while (performance.now() < until) total += Math.sqrt(total + 1);
}
setInterval(work, 10);

if (process.env['APP_HANDLES_SIGTERM'] === '1') {
  process.on('SIGTERM', () => {
    process.stdout.write('app-handled-sigterm\n');
    setTimeout(() => process.exit(0), 300);
  });
}
setTimeout(() => process.stdout.write('ready\n'), 400);
