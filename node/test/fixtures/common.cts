/** A CommonJS application, for `node --require @miatu/probe/register`. */
function spinCommonJs(ms: number): number {
  let total = 0;
  const until = performance.now() + ms;
  while (performance.now() < until) total += Math.sqrt(total + 1);
  return total;
}

setTimeout(() => {
  spinCommonJs(600);
  process.stdout.write(`commonjs-done ${typeof require}\n`);
}, 50);
