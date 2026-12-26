/**
 * Where finished profiles go: the HTTP uploader of the wire contract, or
 * memory for tests.
 */

export interface ProfileBatch {
  /** Gzip-compressed pprof. */
  readonly body: Uint8Array;
  /** The profile's kind: `cpu`, `loop_delay_time`, `gc_time`, `inuse_space`. */
  readonly kind?: string;
  readonly startEpochMs: number;
  readonly durationMs: number;
  readonly samples: number;
}

export interface SinkStats {
  readonly uploadsOk: number;
  readonly uploadsFailed: number;
  readonly dropped: number;
  readonly queued: number;
  readonly queuedBytes: number;
}

export interface ProfileSink {
  /** Takes a batch without waiting and without throwing. */
  push(batch: ProfileBatch): void;
  /** One delivery attempt for what is queued, within the time given. Never rejects. */
  flush(timeoutMs: number): Promise<void>;
  stats(): SinkStats;
}

export interface MemorySink extends ProfileSink {
  readonly batches: readonly ProfileBatch[];
}

const DEFAULT_MEMORY_SINK_CAPACITY = 64;

/** Keeps the newest batches in memory. */
export function memorySink(capacity = DEFAULT_MEMORY_SINK_CAPACITY): MemorySink {
  const batches: ProfileBatch[] = [];
  let dropped = 0;
  return {
    batches,
    push(batch) {
      batches.push(batch);
      while (batches.length > capacity) {
        batches.shift();
        dropped++;
      }
    },
    flush: () => Promise.resolve(),
    stats: () => ({
      uploadsOk: 0,
      uploadsFailed: 0,
      dropped,
      queued: batches.length,
      queuedBytes: batches.reduce((total, batch) => total + batch.body.byteLength, 0),
    }),
  };
}

export const DEFAULT_MAX_QUEUE_BYTES = 8 * 1024 * 1024;
export const DEFAULT_MAX_ATTEMPTS = 5;
export const DEFAULT_REQUEST_TIMEOUT_MS = 5000;
export const DEFAULT_BACKOFF_BASE_MS = 1000;
export const DEFAULT_BACKOFF_MAX_MS = 60_000;
export const MAX_RETRY_AFTER_MS = 300_000;

const HTTP_TOO_MANY_REQUESTS = 429;
const GZIP_CONTENT_TYPE = 'application/octet-stream';

export interface HttpSinkOptions {
  readonly endpoint: string;
  readonly key: string;
  readonly log: (code: string, message: string) => void;
  readonly fetch?: typeof fetch;
  readonly random?: () => number;
  readonly maxQueueBytes?: number;
  readonly maxAttempts?: number;
  readonly requestTimeoutMs?: number;
  readonly backoffBaseMs?: number;
  readonly backoffMaxMs?: number;
}

interface Queued {
  readonly batch: ProfileBatch;
  attempts: number;
}

type Outcome = { readonly kind: 'done' } | { readonly kind: 'retry'; readonly delayMs: number };

function retryAfterMs(header: string | null): number | undefined {
  if (header === null) return undefined;
  const seconds = Number(header.trim());
  // 0 names no delay: the probe's own backoff applies.
  if (!Number.isFinite(seconds) || seconds <= 0) return undefined;
  return Math.min(seconds * 1000, MAX_RETRY_AFTER_MS);
}

export class HttpSink implements ProfileSink {
  private readonly endpoint: string;
  private readonly key: string;
  private readonly log: (code: string, message: string) => void;
  private readonly fetch: typeof fetch;
  private readonly random: () => number;
  private readonly maxQueueBytes: number;
  private readonly maxAttempts: number;
  private readonly requestTimeoutMs: number;
  private readonly backoffBaseMs: number;
  private readonly backoffMaxMs: number;

  private readonly queue: Queued[] = [];
  private queuedBytes = 0;
  private inFlight: Promise<void> | undefined;
  private retryTimer: NodeJS.Timeout | undefined;
  private flushing = false;
  private consecutiveFailures = 0;
  private uploadsOk = 0;
  private uploadsFailed = 0;
  private dropped = 0;

  constructor(options: HttpSinkOptions) {
    this.endpoint = options.endpoint;
    this.key = options.key;
    this.log = options.log;
    this.fetch = options.fetch ?? globalThis.fetch;
    this.random = options.random ?? Math.random;
    this.maxQueueBytes = options.maxQueueBytes ?? DEFAULT_MAX_QUEUE_BYTES;
    this.maxAttempts = options.maxAttempts ?? DEFAULT_MAX_ATTEMPTS;
    this.requestTimeoutMs = options.requestTimeoutMs ?? DEFAULT_REQUEST_TIMEOUT_MS;
    this.backoffBaseMs = options.backoffBaseMs ?? DEFAULT_BACKOFF_BASE_MS;
    this.backoffMaxMs = options.backoffMaxMs ?? DEFAULT_BACKOFF_MAX_MS;
  }

  stats(): SinkStats {
    return {
      uploadsOk: this.uploadsOk,
      uploadsFailed: this.uploadsFailed,
      dropped: this.dropped,
      queued: this.queue.length,
      queuedBytes: this.queuedBytes,
    };
  }

  push(batch: ProfileBatch): void {
    if (batch.body.byteLength > this.maxQueueBytes) {
      this.dropped++;
      return;
    }
    // A view into a larger buffer would keep all of it alive while queued.
    const body = batch.body;
    if (body.byteLength !== body.buffer.byteLength) batch = { ...batch, body: new Uint8Array(body) };
    this.queue.push({ batch, attempts: 0 });
    this.queuedBytes += batch.body.byteLength;
    while (this.queuedBytes > this.maxQueueBytes) this.dropOldest();
    this.pump();
  }

  async flush(timeoutMs: number): Promise<void> {
    const deadline = Date.now() + timeoutMs;
    this.flushing = true;
    try {
      this.cancelRetry();
      if (this.inFlight !== undefined) await this.inFlight;
      while (this.queue.length > 0) {
        const remaining = deadline - Date.now();
        if (remaining <= 0) break;
        const outcome = await this.sendOldest(Math.min(remaining, this.requestTimeoutMs));
        if (outcome.kind === 'retry') break;
      }
    } finally {
      this.flushing = false;
      if (this.queue.length > 0) this.scheduleRetry(this.backoffMs());
    }
  }

  private dropOldest(): void {
    const oldest = this.queue.shift();
    if (oldest === undefined) return;
    this.queuedBytes -= oldest.batch.body.byteLength;
    this.dropped++;
  }

  private pump(): void {
    if (this.inFlight !== undefined || this.retryTimer !== undefined || this.flushing) return;
    if (this.queue.length === 0) return;
    this.inFlight = this.sendOldest(this.requestTimeoutMs).then((outcome) => {
      this.inFlight = undefined;
      if (this.flushing) return;
      if (outcome.kind === 'retry') this.scheduleRetry(outcome.delayMs);
      else this.pump();
    });
  }

  private cancelRetry(): void {
    if (this.retryTimer === undefined) return;
    clearTimeout(this.retryTimer);
    this.retryTimer = undefined;
  }

  private scheduleRetry(delayMs: number): void {
    this.cancelRetry();
    this.retryTimer = setTimeout(() => {
      this.retryTimer = undefined;
      this.pump();
    }, delayMs);
    this.retryTimer.unref();
  }

  private backoffMs(): number {
    const exponent = Math.max(this.consecutiveFailures - 1, 0);
    const ceiling = Math.min(this.backoffBaseMs * 2 ** exponent, this.backoffMaxMs);
    return Math.round(ceiling * (0.5 + this.random() / 2));
  }

  /** Sends the oldest batch once and settles its fate. Never rejects. */
  private async sendOldest(timeoutMs: number): Promise<Outcome> {
    const item = this.queue.shift();
    if (item === undefined) return { kind: 'done' };
    this.queuedBytes -= item.batch.body.byteLength;

    let status: number | undefined;
    let retryAfter: number | undefined;
    try {
      const response = await this.fetch(this.endpoint, {
        method: 'POST',
        headers: { authorization: `Bearer ${this.key}`, 'content-type': GZIP_CONTENT_TYPE },
        body: item.batch.body,
        signal: AbortSignal.timeout(timeoutMs),
      });
      status = response.status;
      retryAfter = retryAfterMs(response.headers.get('retry-after'));
      await response.body?.cancel();
    } catch {
      // No answer: unreachable, reset or timed out. Handled as retryable below.
    }

    if (status !== undefined && status >= 200 && status < 300) {
      this.uploadsOk++;
      if (this.uploadsOk === 1) this.log('first-delivery', 'first profile delivered');
      this.consecutiveFailures = 0;
      return { kind: 'done' };
    }

    this.uploadsFailed++;
    const retryable = status === undefined || status === HTTP_TOO_MANY_REQUESTS || status >= 500;
    if (!retryable) {
      this.dropped++;
      this.log(`http-${status}`, `the server answered ${status}; the profile was dropped`);
      return { kind: 'done' };
    }

    this.consecutiveFailures++;
    item.attempts++;
    const fits = this.queuedBytes + item.batch.body.byteLength <= this.maxQueueBytes;
    if (item.attempts >= this.maxAttempts || !fits) {
      this.dropped++;
    } else {
      this.queue.unshift(item);
      this.queuedBytes += item.batch.body.byteLength;
    }
    this.log(
      status === undefined ? 'unreachable' : `http-${status}`,
      status === undefined ? 'the server cannot be reached; retrying' : `the server answered ${status}; retrying`,
    );
    return { kind: 'retry', delayMs: retryAfter ?? this.backoffMs() };
  }
}
