/** Burns CPU in a worker thread while the main thread does a little of its own. */
import { isMainThread, parentPort, Worker } from 'node:worker_threads';

function spinInWorker(ms: number): number {
  let total = 0;
  const until = performance.now() + ms;
  while (performance.now() < until) total += Math.sqrt(total + 1);
  return total;
}

function spinOnMain(ms: number): number {
  let total = 0;
  const until = performance.now() + ms;
  while (performance.now() < until) total += Math.cbrt(total + 1);
  return total;
}

if (isMainThread) {
  const worker = new Worker(new URL(import.meta.url));
  worker.on('message', (message: string) => {
    spinOnMain(100);
    process.stdout.write(`${message}\n`);
  });
} else {
  spinInWorker(500);
  parentPort?.postMessage('worker-done');
}
