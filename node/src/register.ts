/**
 * `node --import @miatu/probe/register app.js`: starts the probe from the
 * environment, on the main thread only.
 */
import { isMainThread } from 'node:worker_threads';
import { start } from './probe.js';

if (isMainThread) start();
