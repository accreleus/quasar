// Single revision-gated session observer for one session view (B4).
//
// Owns ONE SSE stream (watchSessionEvents) and ONE adaptive fallback poll
// (chained setTimeout: 1 s while any subscriber needs fast updates such as
// launch or swap, 5 s otherwise). While SSE is proven live, no fallback poll
// runs. Every read — SSE, fallback poll, or explicit pollNow — passes through
// the same revision gate and in-flight sequence guard before fanning out to
// every subscriber (useSessionStatus, useSwapTransition).
import { getSession } from "../../api/library";
import type { Session } from "../../api/types";
import { reportBestEffortFailure } from "../../lib/reportBestEffortFailure";
import { watchSessionEvents, type EventTimings } from "./sessionEvents";
import { createRevisionGate } from "./sessionLifecycle";

export const FAST_POLL_MS = 1_000;
export const SLOW_POLL_MS = 5_000;

export interface SessionObserver {
  subscribe: (fn: (session: Session) => void) => () => void;
  /** Request fast (1 s) fallback polling under `key` (e.g. "launch" or "swap").
   *  When no key requests fast polling, fallback polls at 5 s. No-op while SSE is live. */
  setFast: (key: string, fast: boolean) => void;
  /** One-shot GET routed through the same revision gate and fan-out. */
  pollNow: () => Promise<Session | null>;
  /** Latest accepted session snapshot, if any. */
  latest: () => Session | null;
  /** Tear down SSE and any pending fallback poll timer. */
  stop: () => void;
}

export interface SessionObserverDeps {
  getSession?: typeof getSession;
  watchEvents?: typeof watchSessionEvents;
  eventTimings?: EventTimings;
}

export function createSessionObserver(
  authToken: string,
  sessionId: string,
  deps: SessionObserverDeps = {},
): SessionObserver {
  const fetchSession = deps.getSession ?? getSession;
  const watch = deps.watchEvents ?? watchSessionEvents;

  let stopped = false;
  let streamLive = false;
  let inFlight = false;
  let lastSession: Session | null = null;
  let pollTimer: ReturnType<typeof setTimeout> | null = null;
  let issued = 0;
  let applied = 0;

  const fastKeys = new Set<string>();
  const listeners = new Set<(session: Session) => void>();
  const newEnough = createRevisionGate();

  const cadenceMs = () => (fastKeys.size > 0 ? FAST_POLL_MS : SLOW_POLL_MS);

  const clearPoll = () => {
    if (pollTimer !== null) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
  };

  const deliver = (session: Session, seq: number): boolean => {
    if (stopped) return false;
    if (!newEnough(session)) return false;
    // On older servers without `revision`, prevent a slower earlier GET from
    // overwriting a newer GET or SSE event.
    if (session.revision == null && seq < applied) return false;
    applied = Math.max(applied, seq);
    lastSession = session;
    for (const fn of [...listeners]) {
      fn(session);
    }
    return true;
  };

  const pollOnce = async (reason: string): Promise<Session | null> => {
    if (stopped) return null;
    const seq = ++issued;
    try {
      const { session } = await fetchSession(authToken, sessionId);
      deliver(session, seq);
      return session;
    } catch (err) {
      reportBestEffortFailure("silent-debug", reason, err);
      return null;
    }
  };

  const schedule = (delayMs?: number) => {
    clearPoll();
    if (stopped || streamLive) return;
    pollTimer = setTimeout(() => void runTick(), delayMs ?? cadenceMs());
  };

  const runTick = async () => {
    pollTimer = null;
    if (stopped || streamLive) return;
    if (inFlight) {
      schedule();
      return;
    }
    inFlight = true;
    try {
      await pollOnce("session: status poll");
    } finally {
      inFlight = false;
      schedule();
    }
  };

  const stopEvents = watch(
    authToken,
    sessionId,
    {
      onSession: (session) => {
        deliver(session, ++issued);
      },
      onLive: (live) => {
        if (stopped) return;
        streamLive = live;
        if (live) {
          clearPoll();
        } else if (pollTimer === null && !inFlight) {
          schedule(cadenceMs());
        }
      },
      onTerminal: () => {
        if (stopped) return;
        const seq = ++issued;
        void fetchSession(authToken, sessionId).then(
          ({ session }) => deliver(session, seq),
          () => undefined,
        );
      },
    },
    deps.eventTimings,
  );

  // Kick off one initial fallback read immediately (on a microtask / sync call)
  // so older servers without SSE and unit tests without SSE get immediate data.
  // If SSE proves live first, subsequent fallback ticks are cancelled.
  void runTick();

  return {
    subscribe: (fn) => {
      listeners.add(fn);
      return () => {
        listeners.delete(fn);
      };
    },
    setFast: (key, fast) => {
      const wasFast = fastKeys.size > 0;
      if (fast) fastKeys.add(key);
      else fastKeys.delete(key);
      const isFast = fastKeys.size > 0;
      if (stopped || streamLive) return;
      if (isFast && !wasFast) {
        // Switching from slow (5 s) to fast (1 s): poll immediately if idle,
        // otherwise the in-flight tick will reschedule at 1 s when it finishes.
        if (!inFlight) {
          clearPoll();
          void runTick();
        }
      } else if (!isFast && wasFast && pollTimer !== null) {
        schedule(SLOW_POLL_MS);
      }
    },
    pollNow: () => pollOnce("session: direct poll"),
    latest: () => lastSession,
    stop: () => {
      if (stopped) return;
      stopped = true;
      clearPoll();
      listeners.clear();
      stopEvents();
    },
  };
}
