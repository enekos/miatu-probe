import { spawn } from 'node:child_process';
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const PACKAGE_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
export const BURN_SCRIPT = path.join(PACKAGE_ROOT, 'dist', 'examples', 'burn.js');
export const FIXTURES = path.join(PACKAGE_ROOT, 'dist', 'test', 'fixtures');

export interface ReceivedRequest {
  readonly method: string;
  readonly path: string;
  readonly query: URLSearchParams;
  readonly headers: http.IncomingHttpHeaders;
  readonly body: Buffer;
  readonly atMs: number;
}

export interface Reply {
  readonly status: number;
  readonly headers?: Record<string, string>;
}

export interface FakeServer {
  readonly origin: string;
  readonly requests: ReceivedRequest[];
  close(): Promise<void>;
}

/** An ingest server that records what it gets; `reply` picks the answer per request. */
export async function fakeServer(reply: (request: ReceivedRequest, index: number) => Reply = () => ({ status: 200 })): Promise<FakeServer> {
  const requests: ReceivedRequest[] = [];
  const server = http.createServer((incoming, response) => {
    const chunks: Buffer[] = [];
    incoming.on('data', (chunk: Buffer) => chunks.push(chunk));
    incoming.on('end', () => {
      const url = new URL(incoming.url ?? '/', 'http://localhost');
      const request: ReceivedRequest = {
        method: incoming.method ?? '',
        path: url.pathname,
        query: url.searchParams,
        headers: incoming.headers,
        body: Buffer.concat(chunks),
        atMs: Date.now(),
      };
      requests.push(request);
      const answer = reply(request, requests.length - 1);
      response.writeHead(answer.status, { 'content-type': 'application/json', ...answer.headers });
      response.end(answer.status === 200 ? '{"samples":1,"stacks":1,"frames":1}' : '{"error":"scripted"}');
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address() as AddressInfo;
  return {
    origin: `http://127.0.0.1:${port}`,
    requests,
    close: () =>
      new Promise((resolve) => {
        server.closeAllConnections();
        server.close(() => resolve());
      }),
  };
}

/** An origin nothing listens on. */
export async function deadOrigin(): Promise<string> {
  const server = await fakeServer();
  await server.close();
  return server.origin;
}

export interface ChildResult {
  readonly code: number | null;
  readonly signal: NodeJS.Signals | null;
  readonly stdout: string;
  readonly stderr: string;
  readonly wallMs: number;
}

export interface ChildOptions {
  readonly nodeArgs?: readonly string[];
  readonly env?: Record<string, string>;
  /** Called with each stdout chunk; lets a test signal the child once it is ready. */
  readonly onStdout?: (text: string, kill: (signal: NodeJS.Signals) => void) => void;
  readonly timeoutMs?: number;
}

const PROBE_VARIABLES = /^MIATU_/;

/** Runs `node [...nodeArgs] script` from the package root with only the MIATU_* variables given. */
export function runNode(script: string, options: ChildOptions = {}): Promise<ChildResult> {
  const env: Record<string, string> = {};
  for (const [name, value] of Object.entries(process.env)) {
    if (value !== undefined && !PROBE_VARIABLES.test(name) && name !== 'NODE_OPTIONS') env[name] = value;
  }
  // CPU only unless a test asks for the other signals: they add a request each.
  env['MIATU_PROFILE_SIGNALS'] = 'none';
  Object.assign(env, options.env);
  const started = performance.now();
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [...(options.nodeArgs ?? []), script], {
      cwd: PACKAGE_ROOT,
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    const timer = setTimeout(() => {
      child.kill('SIGKILL');
      reject(new Error(`child did not exit within ${options.timeoutMs ?? 30_000} ms\n${stdout}\n${stderr}`));
    }, options.timeoutMs ?? 30_000);
    child.stdout.setEncoding('utf8').on('data', (text: string) => {
      stdout += text;
      options.onStdout?.(text, (signal) => child.kill(signal));
    });
    child.stderr.setEncoding('utf8').on('data', (text: string) => {
      stderr += text;
    });
    child.on('error', reject);
    child.on('close', (code, signal) => {
      clearTimeout(timer);
      resolve({ code, signal, stdout, stderr, wallMs: performance.now() - started });
    });
  });
}

export const REGISTER = ['--import', '@miatu/probe/register'] as const;
