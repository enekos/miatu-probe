/**
 * The V8 CPU profiler of the current thread, driven through `node:inspector`.
 *
 * A same-thread inspector session answers inside `post`, so everything here
 * is synchronous: with `--import` the profiler runs before the application's
 * first line.
 *
 * Windows are rotated with overlapping `console.profile` / `profileEnd`
 * pairs when the runtime supports it. The next profile starts before the
 * current one ends, so V8 keeps one profiler alive: no sampling gap, and no
 * re-listing of compiled code, which costs milliseconds and loses the frames
 * of loops V8 optimised while they ran (OSR) until they are entered again.
 * `Profiler.stop` then `Profiler.start` is the fallback.
 */
import { createRequire } from 'node:module';
import type { Session } from 'node:inspector';
import type { CpuProfile } from './convert.js';

export type RotationMode = 'overlapping' | 'stop-start';

export interface CpuProfiler {
  readonly mode: RotationMode;
  /** Ends the running profile and has the next one running in the same turn. */
  rotate(): CpuProfile;
  stop(): CpuProfile;
  close(): void;
}

const CONSOLE_PROFILE_FINISHED = 'Profiler.consoleProfileFinished';
let sequence = 0;

function nextTitle(): string {
  sequence++;
  return `miatu-probe:${process.pid}:${sequence}`;
}

function post(session: Session, method: string, params?: object): unknown {
  let answered = false;
  let failure: Error | null = null;
  let answer: unknown;
  session.post(method, params, (error: Error | null, result?: unknown) => {
    answered = true;
    failure = error;
    answer = result;
  });
  if (!answered) throw new Error(`${method} was not answered synchronously`);
  if (failure !== null) throw failure;
  return answer;
}

function asProfile(candidate: unknown): CpuProfile | undefined {
  if (typeof candidate !== 'object' || candidate === null) return undefined;
  if (!('nodes' in candidate) || !Array.isArray(candidate.nodes)) return undefined;
  return candidate as CpuProfile;
}

function profileIn(holder: unknown): CpuProfile | undefined {
  if (typeof holder !== 'object' || holder === null || !('profile' in holder)) return undefined;
  return asProfile(holder.profile);
}

/** Starts profiling this thread. Throws when this Node build has no inspector. */
export function startInspectorProfiler(intervalMicros: number): CpuProfiler {
  const inspector = createRequire(import.meta.url)('node:inspector') as typeof import('node:inspector');
  const session = new inspector.Session();
  session.connect();

  const finished = new Map<string, CpuProfile>();
  let awaited: string | undefined;
  session.on(CONSOLE_PROFILE_FINISHED, (message: { params?: unknown }) => {
    const params = message.params;
    if (typeof params !== 'object' || params === null || !('title' in params)) return;
    if (params.title !== awaited) return;
    const profile = profileIn(params);
    if (profile !== undefined && typeof params.title === 'string') finished.set(params.title, profile);
  });

  const endConsoleProfile = (title: string): CpuProfile | undefined => {
    awaited = title;
    try {
      console.profileEnd(title);
    } finally {
      awaited = undefined;
    }
    const profile = finished.get(title);
    finished.delete(title);
    return profile;
  };

  let closed = false;
  const close = (): void => {
    if (closed) return;
    closed = true;
    try {
      session.post('Profiler.disable');
      session.disconnect();
    } catch {
      // The session is already gone; there is nothing left to release.
    }
  };

  try {
    post(session, 'Profiler.enable');
    post(session, 'Profiler.setSamplingInterval', { interval: intervalMicros });

    let current = nextTitle();
    let overlapping = false;
    try {
      console.profile(current);
      const check = nextTitle();
      console.profile(check);
      overlapping = endConsoleProfile(check) !== undefined;
    } catch {
      overlapping = false;
    }

    if (overlapping) {
      return {
        mode: 'overlapping',
        rotate() {
          const next = nextTitle();
          console.profile(next);
          const profile = endConsoleProfile(current);
          current = next;
          if (profile === undefined) throw new Error('console.profileEnd returned no profile');
          return profile;
        },
        stop() {
          const profile = endConsoleProfile(current);
          if (profile === undefined) throw new Error('console.profileEnd returned no profile');
          return profile;
        },
        close,
      };
    }

    post(session, 'Profiler.start');
    const stop = (): CpuProfile => {
      const profile = profileIn(post(session, 'Profiler.stop'));
      if (profile === undefined) throw new Error('Profiler.stop returned no profile');
      return profile;
    };
    return {
      mode: 'stop-start',
      rotate() {
        const profile = stop();
        post(session, 'Profiler.start');
        return profile;
      },
      stop,
      close,
    };
  } catch (error) {
    close();
    throw error;
  }
}
