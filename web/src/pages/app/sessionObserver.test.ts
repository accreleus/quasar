import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Session } from "../../api/types";
import type { SessionEventHandlers } from "./sessionEvents";
import { createSessionObserver, FAST_POLL_MS, SLOW_POLL_MS } from "./sessionObserver";

const makeSession = (over: Partial<Session> = {}): Session =>
  ({
    id: "s1",
    user_id: "u1",
    app_id: "a1",
    host_id: "h1",
    state: "running",
    state_detail: null,
    error_message: null,
    failure_code: null,
    app_log_tail: null,
    stop_reason: null,
    stream: {
      width: 1920,
      height: 1080,
      fps: 60,
      bitrate_kbps: 8000,
      h264_profile: "high",
      codec: "h264",
      playout0_ms: 0,
      mic: false,
      rungs: [[1920, 1080]],
    },
    created_at: "2026-01-01T00:00:00Z",
    started_at: "2026-01-01T00:00:01Z",
    ended_at: null,
    ...over,
  }) as Session;

describe("createSessionObserver (B4)", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("stops fallback polling once SSE proves live and fans out one stream to multiple subscribers", async () => {
    let handlers: SessionEventHandlers | null = null;
    const stopEvents = vi.fn();
    const watchEvents = vi.fn((_tok: string, _sid: string, h: SessionEventHandlers) => {
      handlers = h;
      return stopEvents;
    });
    const getSession = vi.fn().mockResolvedValue({ session: makeSession({ revision: 1 }) });

    const obs = createSessionObserver("tok", "s1", { getSession, watchEvents });
    const statusSub = vi.fn();
    const swapSub = vi.fn();
    obs.subscribe(statusSub);
    obs.subscribe(swapSub);

    // Initial fallback read fires once on creation; SSE opens once.
    await vi.advanceTimersByTimeAsync(0);
    expect(watchEvents).toHaveBeenCalledTimes(1);
    expect(getSession).toHaveBeenCalledTimes(1);

    // SSE delivers event rev 2 and proves live (immediate heartbeat): fallback polling stops.
    handlers!.onSession(makeSession({ revision: 2, app_id: "a2" }));
    handlers!.onLive(true);
    expect(statusSub).toHaveBeenLastCalledWith(expect.objectContaining({ revision: 2, app_id: "a2" }));
    expect(swapSub).toHaveBeenLastCalledWith(expect.objectContaining({ revision: 2, app_id: "a2" }));

    // Even switching to fast mode (e.g. a swap starting) runs ZERO polls while SSE is live.
    obs.setFast("swap", true);
    await vi.advanceTimersByTimeAsync(30_000);
    expect(getSession).toHaveBeenCalledTimes(1);

    // Stale revision from SSE or pollNow is dropped by the shared revision gate.
    handlers!.onSession(makeSession({ revision: 1, app_id: "a1" }));
    expect(statusSub).toHaveBeenLastCalledWith(expect.objectContaining({ revision: 2, app_id: "a2" }));

    obs.stop();
    expect(stopEvents).toHaveBeenCalledTimes(1);
  });

  it("uses one adaptive fallback poll (1 s fast / 5 s slow) when SSE is unavailable and never stacks", async () => {
    const watchEvents = vi.fn(() => () => {});
    let rev = 1;
    const getSession = vi.fn(async () => ({ session: makeSession({ revision: rev++ }) }));

    const obs = createSessionObserver("tok", "s1", { getSession, watchEvents });
    await vi.advanceTimersByTimeAsync(0);
    expect(getSession).toHaveBeenCalledTimes(1);

    // Slow mode (5 s): nothing fires at 4 s, one fires at 5 s.
    await vi.advanceTimersByTimeAsync(SLOW_POLL_MS - 1_000);
    expect(getSession).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1_000);
    expect(getSession).toHaveBeenCalledTimes(2);

    // Fast mode (1 s) for swap: triggers immediately and ticks every 1 s.
    obs.setFast("swap", true);
    await vi.advanceTimersByTimeAsync(0);
    expect(getSession).toHaveBeenCalledTimes(3);
    await vi.advanceTimersByTimeAsync(FAST_POLL_MS);
    expect(getSession).toHaveBeenCalledTimes(4);

    // Back to slow mode (5 s).
    obs.setFast("swap", false);
    await vi.advanceTimersByTimeAsync(FAST_POLL_MS * 3);
    expect(getSession).toHaveBeenCalledTimes(4);
    await vi.advanceTimersByTimeAsync(SLOW_POLL_MS - FAST_POLL_MS * 3);
    expect(getSession).toHaveBeenCalledTimes(5);

    // Non-stacking: a hanging poll blocks further ticks until it resolves.
    let resolveSlow!: (v: { session: Session }) => void;
    getSession.mockImplementationOnce(
      () => new Promise<{ session: Session }>((r) => { resolveSlow = r; }),
    );
    await vi.advanceTimersByTimeAsync(SLOW_POLL_MS);
    expect(getSession).toHaveBeenCalledTimes(6);
    await vi.advanceTimersByTimeAsync(SLOW_POLL_MS * 3);
    expect(getSession).toHaveBeenCalledTimes(6);
    resolveSlow({ session: makeSession({ revision: rev++ }) });
    await vi.advanceTimersByTimeAsync(0);

    obs.stop();
  });

  it("drops out-of-order responses on older servers without revision", async () => {
    const watchEvents = vi.fn(() => () => {});
    const pending: Array<(v: { session: Session }) => void> = [];
    const getSession = vi.fn(() => new Promise<{ session: Session }>((r) => pending.push(r)));

    const obs = createSessionObserver("tok", "s1", { getSession, watchEvents });
    const received: string[] = [];
    obs.subscribe((s) => received.push(s.app_id));

    await vi.advanceTimersByTimeAsync(0);
    expect(pending.length).toBe(1);

    // Trigger a concurrent pollNow() while the fallback tick is still in flight.
    const p2 = obs.pollNow();
    expect(pending.length).toBe(2);

    // Resolve the newer request first, then the older request.
    pending[1]({ session: makeSession({ app_id: "new-app" }) });
    await p2;
    pending[0]({ session: makeSession({ app_id: "stale-app" }) });
    await vi.advanceTimersByTimeAsync(0);

    expect(received).toEqual(["new-app"]);
    obs.stop();
  });

  it("gives up a read that never answers after 10 s and polls again at its cadence (#1854)", async () => {
    let reads = 0;
    vi.stubGlobal("fetch", (_url: string, init?: RequestInit): Promise<unknown> =>
      ++reads === 1
        ? new Promise((_, reject) => init?.signal?.addEventListener("abort", () => reject(init.signal?.reason)))
        : Promise.resolve({ ok: true, status: 200, text: async () => JSON.stringify({ session: makeSession() }) }),
    );

    const obs = createSessionObserver("tok", "s1", { watchEvents: () => () => {} });
    const received = vi.fn();
    obs.subscribe(received);

    await vi.advanceTimersByTimeAsync(10_000 + SLOW_POLL_MS - 1);
    expect(reads).toBe(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(reads).toBe(2);
    expect(received).toHaveBeenCalledTimes(1);
    obs.stop();
  });
});
