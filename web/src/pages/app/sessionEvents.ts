// The session event stream, a latency optimization over the poll and never an
// authority: control-api.md §GET /v1/sessions/{id}/events. fetch rather than
// EventSource, so the Authorization header goes as on every other call.
import type { Session } from "../../api/types";
import { isTerminalState } from "./sessionLifecycle";

export interface EventTimings {
  /** The first event must arrive within this, or the stream counts as failed. */
  firstEventMs: number;
  /** Server heartbeat period; one arriving within 2x of it proves the stream on time. */
  heartbeatMs: number;
  /** Silence past this returns to polling. */
  silenceMs: number;
  /** Retry delay after the first failure. */
  retryMs: number;
}

export const EVENT_TIMINGS: EventTimings = {
  firstEventMs: 5_000,
  heartbeatMs: 25_000,
  silenceMs: 55_000,
  retryMs: 2_000,
};

/** Stream failures in one session after which it stays on polling. */
const MAX_FAILURES = 2;

export interface SessionEventHandlers {
  /** Every session event, unfiltered: the caller applies its revision gate. */
  onSession: (session: Session) => void;
  /** True while the stream is proven (first event and an on-time heartbeat): the poll may pause. */
  onLive: (live: boolean) => void;
  /** After the terminal event: the caller does one GET, tolerating 404. */
  onTerminal: () => void;
}

/** Opens the stream and keeps it (with retries) until stopped; returns the stop function. */
export function watchSessionEvents(
  token: string,
  sessionId: string,
  h: SessionEventHandlers,
  t: EventTimings = EVENT_TIMINGS,
  fetchImpl: typeof fetch = (...a) => fetch(...a),
): () => void {
  let stopped = false;
  let failures = 0;
  let abort: AbortController | null = null;
  let retry: ReturnType<typeof setTimeout> | undefined;

  const fail = () => {
    h.onLive(false);
    if (stopped || ++failures >= MAX_FAILURES) return;
    retry = setTimeout(() => void open(), t.retryMs * failures);
  };

  const open = async () => {
    if (stopped) return;
    const ac = new AbortController();
    abort = ac;
    let gotEvent = false;
    let live = false;
    let lastEventAt = Date.now();
    let silence: ReturnType<typeof setTimeout> | undefined;
    // Armed first for the first-event deadline, then re-armed on every message.
    const arm = (ms: number) => {
      clearTimeout(silence);
      silence = setTimeout(() => ac.abort(), ms);
    };
    arm(t.firstEventMs);
    let outcome: "terminal" | "unsupported" | "failed" = "failed";
    try {
      const res = await fetchImpl(`/v1/sessions/${sessionId}/events`, {
        headers: { Authorization: `Bearer ${token}`, Accept: "text/event-stream" },
        signal: ac.signal,
        cache: "no-store",
      });
      if (res.status === 404 || res.status === 501) {
        // An older server, or the session is gone: the poll handles both.
        outcome = "unsupported";
      } else if (res.ok && res.body) {
        const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
        // Ends a read the deadline or stop() interrupts, whatever the fetch does with the signal.
        ac.signal.addEventListener("abort", () => void reader.cancel().catch(() => undefined));
        let buf = "";
        for (;;) {
          const { value, done } = await reader.read();
          if (done) break;
          buf += value;
          let cut: number;
          while ((cut = buf.indexOf("\n\n")) >= 0) {
            const block = buf.slice(0, cut);
            buf = buf.slice(cut + 2);
            const now = Date.now();
            let event = "";
            let data = "";
            for (const line of block.split("\n")) {
              if (line.startsWith("event:")) event = line.slice(6).trim();
              else if (line.startsWith("data:")) data += line.slice(5).trim();
            }
            if (!event) {
              // A comment: the padding or a heartbeat. Before the first event it proves nothing.
              if (!gotEvent) continue;
              if (!live && now - lastEventAt <= t.heartbeatMs * 2) {
                live = true;
                h.onLive(true);
              }
              lastEventAt = now;
              arm(t.silenceMs);
              continue;
            }
            if (event === "stream_error") throw new Error(`stream_error ${data}`);
            if (event !== "session") continue;
            const session = (JSON.parse(data) as { session: Session }).session;
            gotEvent = true;
            lastEventAt = now;
            arm(t.silenceMs);
            h.onSession(session);
            if (isTerminalState(session.state)) {
              outcome = "terminal";
              ac.abort();
              break;
            }
          }
          if (outcome === "terminal") break;
        }
      }
    } catch {
      // Abort (deadline, silence, stop), network loss or a stream_error: all mean "poll".
    } finally {
      clearTimeout(silence);
    }
    if (stopped) return;
    if (outcome === "terminal") {
      stopped = true;
      h.onLive(false);
      h.onTerminal();
    } else if (outcome === "unsupported") {
      stopped = true;
      h.onLive(false);
    } else {
      fail();
    }
  };

  void open();
  return () => {
    stopped = true;
    clearTimeout(retry);
    abort?.abort();
    h.onLive(false);
  };
}
