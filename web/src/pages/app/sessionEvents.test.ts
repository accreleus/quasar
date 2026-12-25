import { describe, expect, it, vi } from "vitest";
import { watchSessionEvents, type EventTimings } from "./sessionEvents";
import { createRevisionGate } from "./sessionLifecycle";
import type { Session } from "../../api/types";

const T: EventTimings = { firstEventMs: 80, heartbeatMs: 40, silenceMs: 120, retryMs: 10 };

const ev = (revision: number, state = "running") =>
  `id: ${revision}\nevent: session\ndata: ${JSON.stringify({ session: { revision, state } })}\n\n`;

/** A response whose body is fed by the test; `end()` closes it. */
function streamed() {
  let ctl!: ReadableStreamDefaultController<Uint8Array>;
  const body = new ReadableStream<Uint8Array>({ start: (c) => void (ctl = c) });
  const enc = new TextEncoder();
  return {
    res: new Response(body, { status: 200, headers: { "Content-Type": "text/event-stream" } }),
    push: (s: string) => ctl.enqueue(enc.encode(s)),
    end: () => ctl.close(),
  };
}

function handlers() {
  const live: boolean[] = [];
  const sessions: Session[] = [];
  const terminal = vi.fn();
  return {
    live,
    sessions,
    terminal,
    h: {
      onSession: (s: Session) => void sessions.push(s),
      onLive: (l: boolean) => void live.push(l),
      onTerminal: terminal,
    },
  };
}

const until = (cond: () => boolean) => vi.waitFor(() => expect(cond()).toBe(true), { timeout: 2_000 });

describe("watchSessionEvents", () => {
  it("an older server (404) means polling, with no retries", async () => {
    const fetchImpl = vi.fn(async () => new Response("", { status: 404 }));
    const { h, live } = handlers();
    watchSessionEvents("tok", "s1", h, T, fetchImpl);
    await until(() => live.length > 0);
    await new Promise((r) => setTimeout(r, 50));
    expect(fetchImpl).toHaveBeenCalledTimes(1);
    expect(live).toEqual([false]);
  });

  it("sends the bearer token and goes live only after the first event and an on-time heartbeat", async () => {
    const s = streamed();
    const fetchImpl = vi.fn(async (_url: RequestInfo | URL, init?: RequestInit) => {
      expect((init?.headers as Record<string, string>).Authorization).toBe("Bearer tok");
      return s.res;
    });
    const { h, live, sessions } = handlers();
    const stop = watchSessionEvents("tok", "s1", h, T, fetchImpl);
    s.push(":" + " ".repeat(2048) + "\n\n");
    s.push(ev(3));
    await until(() => sessions.length === 1);
    expect(live).toEqual([]);
    s.push(":\n\n");
    await until(() => live.includes(true));
    stop();
    expect(live.at(-1)).toBe(false);
  });

  it("silence returns to polling, retries once, and stays on polling after two failures", async () => {
    const fetchImpl = vi.fn(async () => {
      const s = streamed();
      s.push(ev(1));
      s.push(":\n\n");
      return s.res; // then silent
    });
    const { h, live } = handlers();
    watchSessionEvents("tok", "s1", h, T, fetchImpl);
    await until(() => live.filter((l) => !l).length === 2);
    await new Promise((r) => setTimeout(r, T.silenceMs * 2));
    expect(fetchImpl).toHaveBeenCalledTimes(2);
    expect(live).toEqual([true, false, true, false]);
  });

  it("a stream with no first event inside the deadline counts as a failure", async () => {
    const fetchImpl = vi.fn(async () => streamed().res);
    const { h, live } = handlers();
    watchSessionEvents("tok", "s1", h, T, fetchImpl);
    await until(() => fetchImpl.mock.calls.length === 2 && live.length === 2);
    expect(live).toEqual([false, false]);
  });

  it("a stream_error closes the stream without a session event", async () => {
    const s = streamed();
    const fetchImpl = vi.fn().mockResolvedValueOnce(s.res).mockResolvedValue(new Response("", { status: 404 }));
    const { h, live, sessions } = handlers();
    watchSessionEvents("tok", "s1", h, T, fetchImpl);
    s.push(ev(2));
    s.push(`event: stream_error\ndata: {"error":{"code":"unauthorized","message":"x"}}\n\n`);
    await until(() => fetchImpl.mock.calls.length === 2);
    expect(sessions.map((x) => x.revision)).toEqual([2]);
    expect(live.every((l) => !l)).toBe(true);
  });

  it("after the terminal event asks for one GET and never reconnects", async () => {
    const s = streamed();
    const fetchImpl = vi.fn(async () => s.res);
    const { h, terminal, sessions } = handlers();
    watchSessionEvents("tok", "s1", h, T, fetchImpl);
    s.push(ev(4));
    s.push(ev(5, "failed"));
    await until(() => terminal.mock.calls.length === 1);
    await new Promise((r) => setTimeout(r, 50));
    expect(fetchImpl).toHaveBeenCalledTimes(1);
    expect(sessions.map((x) => x.state)).toEqual(["running", "failed"]);
  });

  it("one revision gate orders the stream and the poll: an older GET after a newer event is dropped", () => {
    const newEnough = createRevisionGate();
    expect(newEnough({ revision: 7 })).toBe(true); // stream
    expect(newEnough({ revision: 6 })).toBe(false); // a slow poll answer
    expect(newEnough({ revision: 7 })).toBe(true); // equal revisions carry equal envelopes
  });
});
