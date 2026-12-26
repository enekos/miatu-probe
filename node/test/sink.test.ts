import assert from 'node:assert/strict';
import { setTimeout as sleep } from 'node:timers/promises';
import { test } from 'node:test';
import { gzipSync } from 'node:zlib';
import { HttpSink, memorySink, type HttpSinkOptions, type ProfileBatch } from '../src/sink.js';
import { exact } from '../src/probe.js';
import { deadOrigin, fakeServer, type FakeServer } from './support.js';

const GZIP_MAGIC = [0x1f, 0x8b];

function batch(tag: string, size = 64): ProfileBatch {
  const body = gzipSync(Buffer.from(tag));
  const padded = new Uint8Array(Math.max(size, body.length));
  padded.set(body);
  return { body: padded, startEpochMs: 0, durationMs: 1000, samples: 1 };
}

function sinkFor(server: FakeServer | string, overrides: Partial<HttpSinkOptions> = {}) {
  const logs: string[] = [];
  const origin = typeof server === 'string' ? server : server.origin;
  const sink = new HttpSink({
    endpoint: `${origin}/api/projects/default/profiles?service=svc&runtime=node`,
    key: 'secret-key',
    log: (code) => logs.push(code),
    backoffBaseMs: 20,
    backoffMaxMs: 40,
    random: () => 1,
    ...overrides,
  });
  return { sink, logs };
}

async function until(condition: () => boolean, timeoutMs = 5000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!condition()) {
    if (Date.now() > deadline) throw new Error('condition not met in time');
    await sleep(5);
  }
}

test('an upload is a bearer-authenticated POST of gzip bytes', async () => {
  const server = await fakeServer();
  try {
    const { sink } = sinkFor(server);
    const sent = batch('one');
    sink.push(sent);
    await until(() => sink.stats().uploadsOk === 1);

    const request = server.requests[0];
    assert.equal(request?.method, 'POST');
    assert.equal(request?.path, '/api/projects/default/profiles');
    assert.equal(request?.query.get('service'), 'svc');
    assert.equal(request?.query.get('runtime'), 'node');
    assert.equal(request?.headers.authorization, 'Bearer secret-key');
    assert.equal(request?.headers['content-type'], 'application/octet-stream');
    assert.deepEqual([...(request?.body.subarray(0, 2) ?? [])], GZIP_MAGIC);
    assert.deepEqual(new Uint8Array(request?.body ?? []), sent.body);
    assert.deepEqual(sink.stats(), { uploadsOk: 1, uploadsFailed: 0, dropped: 0, queued: 0, queuedBytes: 0 });
  } finally {
    await server.close();
  }
});

test('a 429 is retried after Retry-After with the same bytes', async () => {
  const server = await fakeServer((_request, index) =>
    index === 0 ? { status: 429, headers: { 'retry-after': '1' } } : { status: 200 },
  );
  try {
    const { sink } = sinkFor(server);
    sink.push(batch('limited'));
    await until(() => sink.stats().uploadsOk === 1);

    assert.equal(server.requests.length, 2);
    const [first, second] = server.requests;
    assert.ok(first && second);
    assert.ok(second.atMs - first.atMs >= 950, `retried after ${second.atMs - first.atMs} ms`);
    assert.deepEqual(second.body, first.body);
    assert.deepEqual(sink.stats(), { uploadsOk: 1, uploadsFailed: 1, dropped: 0, queued: 0, queuedBytes: 0 });
  } finally {
    await server.close();
  }
});

test('a Retry-After of 0 is retried with backoff, not at once', async () => {
  const server = await fakeServer((_request, index) =>
    index < 2 ? { status: 503, headers: { 'retry-after': '0' } } : { status: 200 },
  );
  try {
    const { sink } = sinkFor(server, { backoffBaseMs: 200, backoffMaxMs: 1000 });
    sink.push(batch('limited'));
    await until(() => sink.stats().uploadsOk === 1);
    const at = server.requests.map((request) => request.atMs);
    assert.equal(at.length, 3);
    assert.ok((at[1] ?? 0) - (at[0] ?? 0) >= 190, `first retry ${at.join()}`);
    assert.ok((at[2] ?? 0) - (at[1] ?? 0) >= 390, `second retry ${at.join()}`);
  } finally {
    await server.close();
  }
});

test('a 5xx is retried with backoff, then the batch is dropped after the last attempt', async () => {
  const server = await fakeServer(() => ({ status: 503 }));
  try {
    const { sink } = sinkFor(server, { maxAttempts: 3 });
    sink.push(batch('unlucky'));
    await until(() => sink.stats().dropped === 1);
    await sleep(100);
    assert.equal(server.requests.length, 3);
    assert.deepEqual(sink.stats(), { uploadsOk: 0, uploadsFailed: 3, dropped: 1, queued: 0, queuedBytes: 0 });
  } finally {
    await server.close();
  }
});

for (const status of [400, 401, 403, 413]) {
  test(`a ${status} drops the batch without a retry and the next one is still tried`, async () => {
    const server = await fakeServer((_request, index) => ({ status: index === 0 ? status : 200 }));
    try {
      const { sink, logs } = sinkFor(server);
      sink.push(batch('refused'));
      await until(() => sink.stats().dropped === 1);
      await sleep(100);
      assert.equal(server.requests.length, 1);

      sink.push(batch('next window'));
      await until(() => sink.stats().uploadsOk === 1);
      assert.deepEqual(sink.stats(), { uploadsOk: 1, uploadsFailed: 1, dropped: 1, queued: 0, queuedBytes: 0 });
      assert.deepEqual(logs, [`http-${status}`, 'first-delivery']);
    } finally {
      await server.close();
    }
  });
}

test('an unreachable server never throws and the queue stays bounded, oldest dropped first', async () => {
  const { sink } = sinkFor(await deadOrigin(), { maxQueueBytes: 300, maxAttempts: 1000 });
  for (let index = 0; index < 20; index++) sink.push(batch(`window ${index}`, 100));
  await until(() => sink.stats().uploadsFailed >= 3);

  const stats = sink.stats();
  assert.equal(stats.uploadsOk, 0);
  assert.ok(stats.queuedBytes <= 300, `queued ${stats.queuedBytes} bytes`);
  assert.ok(stats.dropped >= 17, `dropped ${stats.dropped}`);
  await sink.flush(200);
  assert.ok(sink.stats().queuedBytes <= 300);
});

test('once the server is back the newest batches are delivered', async () => {
  let down = true;
  const server = await fakeServer(() => ({ status: down ? 503 : 200 }));
  try {
    const { sink } = sinkFor(server, { maxQueueBytes: 250, maxAttempts: 1000 });
    for (let index = 0; index < 5; index++) sink.push(batch(`window ${index}`, 100));
    await until(() => sink.stats().uploadsFailed >= 2);
    down = false;
    // Not `queued === 0`: the batch being sent has already left the queue.
    await until(() => sink.stats().uploadsOk + sink.stats().dropped === 5);

    const delivered = server.requests.filter((_request, index) => index >= server.requests.length - sink.stats().uploadsOk);
    assert.equal(sink.stats().uploadsOk, 2);
    assert.equal(sink.stats().dropped, 3);
    assert.deepEqual(new Uint8Array(delivered.at(-1)?.body ?? []), batch('window 4', 100).body);
  } finally {
    await server.close();
  }
});

test('a batch larger than the whole queue is dropped at the door', () => {
  const { sink } = sinkFor('http://127.0.0.1:9', { maxQueueBytes: 50 });
  sink.push(batch('huge', 100));
  assert.deepEqual(sink.stats(), { uploadsOk: 0, uploadsFailed: 0, dropped: 1, queued: 0, queuedBytes: 0 });
});

test('flush delivers what a backoff was holding and gives up at its deadline', async () => {
  let down = true;
  const server = await fakeServer(() => ({ status: down ? 503 : 200 }));
  try {
    const { sink } = sinkFor(server, { backoffBaseMs: 60_000, backoffMaxMs: 60_000 });
    sink.push(batch('held'));
    await until(() => sink.stats().uploadsFailed === 1);
    down = false;
    await sink.flush(1000);
    assert.equal(sink.stats().uploadsOk, 1);
    assert.equal(sink.stats().queued, 0);
  } finally {
    await server.close();
  }
});

test('a server that never answers is cut off by the request timeout', async () => {
  const { createServer } = await import('node:net');
  const silent = createServer(() => undefined);
  await new Promise<void>((resolve) => silent.listen(0, '127.0.0.1', resolve));
  const address = silent.address();
  assert.ok(typeof address === 'object' && address !== null);
  try {
    const { sink } = sinkFor(`http://127.0.0.1:${address.port}`, { requestTimeoutMs: 150 });
    const started = Date.now();
    sink.push(batch('ignored'));
    await until(() => sink.stats().uploadsFailed === 1);
    assert.ok(Date.now() - started < 2000);
  } finally {
    silent.close();
  }
});

test('the memory sink keeps the newest batches', () => {
  const sink = memorySink(2);
  sink.push(batch('a'));
  sink.push(batch('b'));
  sink.push(batch('c'));
  assert.equal(sink.batches.length, 2);
  assert.equal(sink.stats().dropped, 1);
});

test('a small gzipped profile does not keep the whole zlib output chunk alive', () => {
  const gzipped = gzipSync(Buffer.from('tiny'));
  assert.ok(gzipped.buffer.byteLength > 1024, 'zlib returns a view into a larger chunk');
  const body = exact(gzipped);
  assert.equal(body.buffer.byteLength, body.byteLength);
  assert.deepEqual(Buffer.from(body), gzipped);
  const whole = new Uint8Array(8);
  assert.equal(exact(whole), whole);
});
