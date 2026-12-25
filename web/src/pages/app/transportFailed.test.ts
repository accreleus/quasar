// Amendment 111, the client's side (protocol/signaling-transport-failed.md §2.3), on the real
// runtime, QuasarSession and RecoveryEpisode. Only the browser objects and the page are fakes:
// the page re-seats on `onReplacementSignaling` as SessionPage does. Each test names its rows.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError } from "../../api/client";
import {
  DETECTION_BOUND_MS as D,
  EPISODE_DEADLINE_MS as E,
  FINAL_TRY_MS,
  REBUILD_BUDGET_MS as R,
  RecoveryEpisode,
} from "../../webrtc/recoveryEpisode";
import { EMPTY_SNAPSHOT, type TelemetrySnapshot } from "../../webrtc/telemetry";
import {
  connect as connectFake,
  installSignalingFakes,
  negotiate as negotiateFake,
  Pc,
  restoreSignalingFakes,
  Ws,
  type Frame,
} from "./__fixtures__/signalingFakes";
import { REPLACEMENT_RETRY_DELAYS_MS } from "../../webrtc/recovery";
import { createSessionRuntime, type SessionRuntime, type SessionRuntimeDeps } from "./sessionRuntime";

/** Every object the episode still holds, but for the runtime that owns it. */
function reachable(root: object): object[] {
  const seen = new Set<object>([root]);
  for (const o of seen) {
    const held = o instanceof Map ? [...o.entries()].flat() : Array.isArray(o) ? o : Object.entries(o).flatMap(([k, v]) => (k === "owner" ? [] : [v]));
    for (const v of held) if (typeof v === "object" && v !== null) seen.add(v as object);
  }
  return [...seen];
}

const tick = (ms = 0) => vi.advanceTimersByTimeAsync(ms);
const failed = (pc = "video", reason = "ice_failed"): Frame => ({ type: "transport_failed", pc, reason });
const RATE_LIMITED: Frame = { type: "error", pc: "video", code: "takeover_rate_limited", message: "x" };

/** SessionTelemetry's two loops: a ping every 500 ms, and a snapshot of getStats() every second. */
function fakeTelemetry({ channel, getStats }: { channel: RTCDataChannel; getStats(): Promise<Map<string, { bytesReceived?: number }>> }) {
  let push = (_: TelemetrySnapshot) => {};
  let timers: ReturnType<typeof setInterval>[] = [];
  let last: number | null = null;
  const poll = async () => {
    const bytes = (await getStats()).get("in")?.bytesReceived ?? 0;
    const got = last === null ? null : bytes - last;
    last = bytes;
    push({ ...EMPTY_SNAPSHOT, bitrateKbps: got === null ? null : (got * 8) / 1_000, fps: got ? 60 : 0 });
  };
  return {
    onUpdate: (fn: typeof push) => void (push = fn),
    start() {
      timers = [
        setInterval(() => channel.send(JSON.stringify({ t: "ping" })), 500),
        setInterval(() => void poll(), 1_000),
      ];
    },
    stop: () => timers.forEach(clearInterval),
    setDecodeFailed() {},
    clockOffsetMs: () => null,
  };
}

/** `replacement`: a page that was reloaded. */
function startPage(replacement = false) {
  const episode = new RecoveryEpisode();
  let n = 0;
  const mint = vi.fn(async (): Promise<unknown> => ({
    signaling: { url: "wss://cp.test/v1/signal", token: `t${++n}` },
  }));
  const seen = {
    takenOver: vi.fn(),
    failed: vi.fn(),
    poll: vi.fn((): void | Promise<void> => {}),
    reseats: 0,
  };
  /** Set to keep the page from committing a re-seat until the test does. */
  const commit: { hold: boolean; run: (() => void) | null } = { hold: false, run: null };
  const video = document.createElement("video");
  video.play = async () => {};
  let runtime!: SessionRuntime;
  let sendInput: ((m: Record<string, unknown>) => void) | null = null;

  const seat = (signaling: { url: string; token: string; replacement: boolean }) => {
    runtime = createSessionRuntime({
      sessionId: "s",
      authToken: "a",
      signaling,
      videoEl: video,
      episode,
      callbacks: {
        onSummonOverlay: () => {},
        onDisconnectSuspected: seen.poll,
        onReplacementSignaling: ({ url, token }) => {
          seen.reseats++;
          const old = runtime;
          const run = () => {
            old.destroy();
            seat({ url, token, replacement: true });
          };
          if (commit.hold) commit.run = run;
          else run();
        },
        onReconnectFailed: seen.failed,
        onSessionTakenOver: seen.takenOver,
      },
      deps: {
        createTracer: () => ({
          start() {},
          stop() {},
          emitPlayoutChanged() {},
          emitFreezeDetected() {},
          emitWebRtcStateChanged() {},
          emitBenchWindow() {},
        }),
        createTelemetry: fakeTelemetry as never,
        setupCapture: ((args: { sendInput: typeof sendInput }) => {
          sendInput = args.sendInput;
          return { cleanup() {}, getMetrics: () => null };
        }) as never,
        mintSignalingToken: mint as unknown as SessionRuntimeDeps["mintSignalingToken"],
        isBenchModeEnabled: () => false,
      },
    });
    runtime.start();
  };
  seat({ url: "wss://cp.test/v1/signal", token: "launch", replacement });
  return {
    episode,
    mint,
    seen,
    commit,
    video,
    ws: () => Ws.all.at(-1)!,
    runtime: () => runtime,
    input: () => sendInput!({ type: "key" }),
    /** `conflict` is what a control plane up to 0.6.8 sends. */
    refuseMint: (code = "conflict") =>
      mint.mockRejectedValue(new ApiError(409, code, "session is not reconnectable")),
  };
}

const connect = (ws: Ws) => connectFake(ws, tick);
const negotiate = (ws: Ws) => negotiateFake(ws, tick);

/** A page streaming on its launch connections. */
async function live() {
  const page = startPage();
  const ws = page.ws();
  const [video, audio] = await connect(ws);
  video.stream();
  await tick(2_000);
  return { page, ws, video, audio };
}

/** Live, then the video report, then the rebuild's handshake under way. */
async function rebuilding() {
  const s = await live();
  s.ws.get(failed());
  await tick();
  return { ...s, ws2: s.page.ws() };
}

/** With no media a rebuild that attaches at once lasts R (C17): the last one starts here. */
const LAST_REBUILD = 4 * R;

/** Rebuild after rebuild with no media, from the video report until `ms` after it. */
async function failing(ms: number) {
  const s = await live();
  s.ws.get(failed());
  await tick();
  for (let t = 0; t < ms; t += 1_000) {
    if (s.page.ws().readyState === 0) await connect(s.page.ws());
    await tick(Math.min(1_000, ms - t));
  }
  return s;
}

beforeEach(() => {
  vi.useFakeTimers();
  installSignalingFakes();
});
afterEach(() => {
  restoreSignalingFakes();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("answers name their offer (C1, C2, C2b)", () => {
  it("C2: an answer echoes offer_seq and declares transport_failed, on both connections", async () => {
    const { ws } = await live();
    expect(ws.of("answer")).toEqual([
      { type: "answer", pc: "video", offer_seq: 1, accepts: ["transport_failed"], sdp: "answer to V1" },
      { type: "answer", pc: "audio", offer_seq: 1, accepts: ["transport_failed"], sdp: "answer to A1" },
    ]);
  });

  it("B3: an offer with a field this client does not know is answered as if it were not there", async () => {
    const { ws } = await live();
    ws.sent = [];
    ws.get({ type: "offer", pc: "video", offer_seq: 7, sdp: "V7", from_a_later_amendment: { k: [1] } });
    await tick();
    expect(ws.sent).toEqual([
      { type: "answer", pc: "video", offer_seq: 7, accepts: ["transport_failed"], sdp: "answer to V7" },
    ]);
  });

  it("C1: a later offer supersedes the one being answered; only its number is echoed", async () => {
    const { ws } = await live();
    ws.sent = [];
    ws.get({ type: "offer", pc: "video", offer_seq: 7, sdp: "V7" });
    ws.get({ type: "offer", pc: "video", offer_seq: 8, sdp: "V8" });
    await tick();
    expect(ws.of("answer").map((m) => [m.offer_seq, m.sdp])).toEqual([[8, "answer to V8"]]);
  });

  it("C2b, C6: an answer whose socket was replaced is written on neither socket", async () => {
    const { page, ws, video } = await live();
    let release!: () => void;
    video.gate = new Promise((r) => (release = r));
    ws.sent = [];
    ws.get({ type: "offer", pc: "video", offer_seq: 9, sdp: "V9" });
    ws.end(1006);
    await tick();
    const ws2 = page.ws();
    ws2.open();
    release();
    await tick();
    expect(ws2).not.toBe(ws);
    expect([...ws.of("answer"), ...ws2.of("answer")]).toEqual([]);
  });

  it("C2b: an offer that cannot be applied ends `answering`, so the next attempt is sent", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const { ws, video } = await live();
    video.refuse = true;
    ws.get({ type: "offer", pc: "video", offer_seq: 9, sdp: "V9" });
    await tick();
    video.lose();
    await tick();
    expect(ws.of("restart_ice")).toEqual([{ type: "restart_ice", pc: "video" }]);
  });

  it("C4: an attempt that falls due while answering is spent, not sent", async () => {
    const { ws, video } = await live();
    video.gate = new Promise(() => {});
    ws.get({ type: "offer", pc: "video", offer_seq: 9, sdp: "V9" });
    video.lose();
    await tick(14_000);
    expect(ws.of("restart_ice")).toEqual([]);
  });
});

describe("the ladder across a lost socket (C4b, C6)", () => {
  it("C4b: holds an attempt while signaling is down, and sends it once a socket is open", async () => {
    const { page, ws, video } = await live();
    ws.end(1006);
    await tick();
    const ws2 = page.ws();
    video.lose();
    await tick(8_000);
    expect(ws2.of("restart_ice")).toEqual([]);
    ws2.open();
    await tick();
    expect(ws2.of("restart_ice")).toEqual([{ type: "restart_ice", pc: "video" }]);
  });

  it("C4b, C12b: a held ladder still reaches C15 within D", async () => {
    const { page, ws, video } = await live();
    page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
    ws.end(1006);
    video.lose();
    await tick(D - 1);
    expect(page.episode.replacing).toBe(false);
    await tick(1);
    expect(page.episode.replacing).toBe(true);
  });

  it("C6: the old socket's request ends with it, and one restart_ice goes to the new socket", async () => {
    const { page, ws, video } = await live();
    video.lose();
    await tick();
    expect(ws.of("restart_ice")).toHaveLength(1);
    ws.end(1006);
    await tick();
    const ws2 = page.ws();
    ws2.open();
    await tick();
    expect(ws2.of("restart_ice")).toEqual([{ type: "restart_ice", pc: "video" }]);
    expect(page.seen.reseats).toBe(0);
  });

  it("C6: a re-attach with no recovery under way asks for nothing", async () => {
    const { page, ws } = await live();
    ws.end(1006);
    await tick();
    page.ws().open();
    await tick(5_000);
    expect(page.ws()).not.toBe(ws);
    expect(page.ws().sent).toEqual([]);
  });
});

describe("a video report (C7, C10, C11, I2)", () => {
  it("C7: rebuilds at once, and closes the retired video connection only on replacement media", async () => {
    const { page, ws, video, audio } = await live();
    ws.get(failed());
    await tick();
    const ws2 = page.ws();
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(ws.of("restart_ice")).toEqual([]);

    const [video2] = await connect(ws2);
    await tick(3_000);
    expect(ws2.of("restart_ice").slice(0, 2).map((m) => m.pc)).toEqual(["video", "audio"]);
    expect(ws2.of("answer").map((m) => [m.pc, m.offer_seq])).toEqual([["video", 2], ["audio", 2], ["video", 3], ["audio", 3]]);
    expect(audio.closed).toBe(true);
    expect(video.closed).toBe(false);

    video2.stream();
    await tick(1_000);
    expect(video.closed).toBe(true);
    expect(page.episode.running).toBe(false);
    await tick(E);
    expect(page.seen.reseats).toBe(1);
    expect(page.seen.failed).not.toHaveBeenCalled();
  });

  it("C7: an unknown reason is read as ice_failed", async () => {
    const { page, ws } = await live();
    ws.get(failed("video", "something_new"));
    await tick();
    expect(page.seen.reseats).toBe(1);
  });

  it("C7: a re-attach under way is abandoned for the rebuild", async () => {
    const { page, ws, video } = await live();
    ws.end(1006);
    await tick();
    const attach = page.ws();
    video.ice("failed");
    await tick();
    expect(attach.readyState).toBe(Ws.CLOSED);
    expect(page.ws()).not.toBe(attach);
    expect(page.seen.reseats).toBe(1);
  });

  it("C10: drops a report for a connection whose DTLS never completed", async () => {
    const page = startPage();
    page.ws().open();
    await negotiate(page.ws());
    page.ws().get(failed());
    page.ws().get(failed("audio"));
    await tick(15_000);
    expect(page.mint).not.toHaveBeenCalled();
  });

  it("C10, I2: both reports and the browser's own failure give one rebuild", async () => {
    const { page, ws, video, ws2 } = await rebuilding();
    ws.get(failed("audio"));
    ws.get(failed());
    video.ice("failed");
    video.conn("failed");
    await connect(ws2);
    Pc.all.at(-2)!.stream();
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(1);
  });

  it("C11: a retired connection and socket get nothing and do nothing", async () => {
    const { page, ws, video, ws2 } = await rebuilding();
    const sent = ws.sent.length;
    ws.get({ type: "offer", pc: "video", offer_seq: 9, sdp: "late" });
    ws.get({ type: "ice", pc: "video", candidate: {} });
    video.onicecandidate?.({ candidate: { candidate: "c", sdpMid: "0", sdpMLineIndex: 0 } });
    await tick();
    expect(ws.sent).toHaveLength(sent);
    expect(video.remote).toEqual(["V1"]);
    await connect(ws2);
    ws.end(4410); // the relay displaces it when it registers ws2
    await tick();
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    expect(ws2.readyState).toBe(Ws.OPEN);
  });

  it("C11: a 4410 on the retired socket is dropped once the handshake started, even before `open`", async () => {
    const { page, ws, ws2 } = await rebuilding();
    ws.end(4410); // the relay registered ws2 before its 101 got here
    await connect(ws2);
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    expect(ws2.of("answer")).toHaveLength(4);
  });

  it("C11: a refusal on the retired socket is not shown", async () => {
    const { page, ws } = await live();
    page.mint.mockReturnValueOnce(new Promise(() => {}));
    ws.get(failed());
    ws.get(RATE_LIMITED);
    expect(page.runtime().getSnapshot().takeoverRefused).toBeNull();
  });

  it.each([4404, 4401])("C11: a close %i on the retired socket is dropped", async (code) => {
    const { page, ws, ws2 } = await rebuilding();
    ws.end(code);
    await connect(ws2);
    Pc.all.at(-2)!.stream();
    await tick(5_000);
    expect(page.mint).toHaveBeenCalledTimes(1);
  });
});

describe("an audio report (C8, C9, C13)", () => {
  /** Live with the input channel open and input just sent. */
  async function playing() {
    const s = await live();
    s.page.input();
    return s;
  }

  it("C9: rebuilds at once when no input was sent lately", async () => {
    const { page, ws } = await live();
    ws.get(failed("audio"));
    await tick();
    expect(page.seen.reseats).toBe(1);
  });

  it("C9: waits for a 3 s pause in the input", async () => {
    const { page, ws } = await playing();
    ws.get(failed("audio"));
    await tick(2_000);
    page.input();
    await tick(2_999);
    expect(page.mint).not.toHaveBeenCalled();
    await tick(1);
    expect(page.mint).toHaveBeenCalledTimes(1);
  });

  it("C8, C9, C10: W is 10 s from the first report, and a repeat does not move it", async () => {
    const { page, ws } = await playing();
    ws.get(failed("audio"));
    for (let t = 0; t < 9; t++) {
      await tick(1_000);
      page.input();
      ws.get(failed("audio"));
    }
    await tick(999);
    expect(page.mint).not.toHaveBeenCalled();
    await tick(1);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(ws.of("restart_ice")).toEqual([]);
  });

  it("C8: a socket replacement does not move W either", async () => {
    const { page, ws } = await playing();
    ws.get(failed("audio"));
    ws.end(1006);
    await tick();
    page.ws().open();
    for (let t = 0; t < 9; t++) {
      page.input();
      await tick(1_000);
    }
    expect(page.seen.reseats).toBe(0);
    page.input();
    await tick(1_000);
    expect(page.seen.reseats).toBe(1);
    expect(page.ws().of("restart_ice")).toEqual([]);
  });

  it("C13: media while W is set stops the video ladder but does not end the episode", async () => {
    const { page, ws, video } = await playing();
    ws.get(failed("audio"));
    video.lose();
    await tick();
    expect(ws.of("restart_ice")).toHaveLength(1);
    ws.get({ type: "offer", pc: "video", offer_seq: 9, sdp: "V9" });
    video.stream();
    for (let t = 0; t < 9; t++) {
      page.input();
      await tick(1_000);
    }
    expect(ws.of("restart_ice")).toHaveLength(1);
    expect(page.episode.running).toBe(true);
    page.input();
    await tick(1_000);
    expect(page.seen.reseats).toBe(1);
  });
});

describe("the episode (C12, C12b, C13, C14)", () => {
  it("C12b: E is over 2D + 10 s + 2R and at most 120 s, and D is at least R", () => {
    expect(D).toBeGreaterThanOrEqual(R);
    expect(E).toBeGreaterThan(2 * D + 10_000 + 2 * R);
    expect(E).toBeLessThanOrEqual(120_000);
  });

  it.each([
    ["RTP", (video: Pc) => video.rtp(true)],
    ["input replies", (video: Pc) => void (video.replying = true)],
  ])("C13: %s on the video connection ends it", async (_name, media) => {
    const { page, video } = await live();
    video.lose();
    await tick(2_000);
    expect(page.episode.running).toBe(true);
    media(video);
    await tick(1_100);
    expect(page.episode.running).toBe(false);
    await tick(E);
    expect(page.mint).not.toHaveBeenCalled();
  });

  it("C13: neither audio media nor ICE coming back ends it", async () => {
    const { page, video, audio } = await live();
    video.lose();
    audio.rtp(true);
    video.ice("connected");
    await tick(15_000);
    expect(page.episode.running).toBe(true);
    expect(page.mint).not.toHaveBeenCalled();
    await tick(D - 15_000);
    expect(page.mint).toHaveBeenCalledTimes(1);
  });

  it("C12, C14: rebuilds do not move E; when it passes the client reports once and stops", async () => {
    const { page, ws, video } = await live();
    ws.get(failed());
    await tick();
    for (let t = 0; t < E - 1; t += 1_000) {
      if (page.ws().readyState === 0) await connect(page.ws());
      await tick(Math.min(1_000, E - 1 - t));
    }
    expect(page.seen.reseats).toBeGreaterThan(1);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(video.closed).toBe(false); // kept across every retry of the episode
    await tick(1);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    expect(video.closed).toBe(true);
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("failed");
    const mints = page.mint.mock.calls.length;
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(mints);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
  });

  it("C14: a mint still pending at E is discarded", async () => {
    const { page } = await failing(LAST_REBUILD - 1);
    let answer!: (v: unknown) => void;
    page.mint.mockReturnValueOnce(new Promise((r) => (answer = r)));
    await tick(1);
    expect(page.episode.replacing).toBe(true);
    const sockets = Ws.all.length;
    await tick(E - LAST_REBUILD);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
    answer({ signaling: { url: "wss://cp.test/v1/signal", token: "late" } });
    await tick(1_000);
    expect(Ws.all).toHaveLength(sockets);
  });

  it("C14: a handshake still under way at E is abandoned with its connections", async () => {
    const { page } = await failing(LAST_REBUILD);
    await tick(E - LAST_REBUILD - 1);
    expect(page.episode.replacing).toBe(true);
    const attach = page.ws();
    expect(attach.readyState).toBe(0);
    await tick(1);
    expect(attach.readyState).toBe(Ws.CLOSED);
    attach.open();
    expect(attach.sent).toEqual([]);
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
  });

  it.each([
    ["before", 1],
    ["after", 0],
  ])("C14: an answer ready just %s E is written %i times", async (when, times) => {
    const { page } = await failing(E - 1_000);
    const ws = page.ws();
    let release!: () => void;
    Pc.all.at(-2)!.localGate = new Promise((r) => (release = r));
    ws.sent = [];
    ws.get({ type: "offer", pc: "video", offer_seq: 99, sdp: "V99" });
    await tick(999);
    if (when === "before") release();
    await tick(1);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    release();
    ws.get({ type: "offer", pc: "video", offer_seq: 100, sdp: "V100" });
    await tick(E);
    expect(ws.of("answer")).toHaveLength(times);
    expect(ws.of("restart_ice")).toEqual([]);
  });

  it("C14: an offer still being applied at E is not answered locally, and a later refusal is not shown", async () => {
    const { page } = await failing(E - 1_000);
    const ws = page.ws();
    const video = Pc.all.at(-2)!;
    let release!: () => void;
    video.gate = new Promise((r) => (release = r));
    const local = video.local.length;
    ws.get({ type: "offer", pc: "video", offer_seq: 99, sdp: "V99" });
    await tick(1_000);
    release();
    ws.get(RATE_LIMITED);
    await tick();
    expect(video.local).toHaveLength(local);
    expect(page.runtime().getSnapshot().takeoverRefused).toBeNull();
  });

  it("C14: a retried attach still in its handshake at E opens to nothing", async () => {
    const { page } = await failing(LAST_REBUILD);
    page.ws().open(); // C17, and `wsOpen` with it
    await tick(E - LAST_REBUILD - 1_001);
    page.ws().end(4404);
    await tick(1_000);
    const retry = page.ws();
    expect(retry.readyState).toBe(0);
    await tick(1);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    retry.open();
    await tick(E);
    expect(retry.sent).toEqual([]);
    expect(retry.readyState).toBe(Ws.CLOSED);
  });

  it("C14: a re-seat the page commits after E attaches nothing and shows the failure", async () => {
    const { page, ws } = await live();
    page.commit.hold = true;
    ws.get(failed());
    await tick(E);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    page.commit.run!();
    expect(Ws.all).toHaveLength(1);
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("failed");
  });
});

describe("the user cancels the recovery (#1853)", () => {
  const CANCELLED = { phase: "failed", message: "Recovery cancelled" };
  const recovery = (page: ReturnType<typeof startPage>) => page.runtime().getSnapshot().recovery;

  it("during the ladder: no mint, no socket and no restart_ice follow, and leaving still says bye", async () => {
    const { page, ws, video } = await live();
    video.lose();
    await tick();
    expect(recovery(page)?.phase).toBe("reconnecting");
    const asked = ws.of("restart_ice").length;
    page.runtime().cancelRecovery();
    await tick(2 * E);
    expect(page.mint).not.toHaveBeenCalled();
    expect(Ws.all).toHaveLength(1);
    expect(ws.of("restart_ice")).toHaveLength(asked);
    expect(page.episode.running).toBe(false);
    expect(recovery(page)).toMatchObject(CANCELLED);
    page.runtime().destroy();
    expect(ws.of("bye")).toHaveLength(1);
  });

  it("while a re-attach's mint is pending: its token is not used", async () => {
    const { page, ws, video } = await live();
    let answer = (_: unknown) => {};
    page.mint.mockReturnValue(new Promise((resolve) => (answer = resolve)));
    ws.end(1006);
    await tick();
    video.lose();
    expect(recovery(page)?.phase).toBe("degraded");
    page.runtime().cancelRecovery();
    answer({ signaling: { url: "wss://cp.test/v1/signal", token: "late" } });
    await tick(2 * E);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(Ws.all).toHaveLength(1);
    expect(recovery(page)).toMatchObject(CANCELLED);
  });

  it("during a rebuild whose mints fail: no further mint, and leaving still says bye", async () => {
    const { page, ws, video } = await live();
    page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
    ws.get(failed());
    await tick(5_000);
    expect(recovery(page)?.phase).toBe("reconnecting");
    const mints = page.mint.mock.calls.length;
    page.runtime().cancelRecovery();
    expect(recovery(page)).toMatchObject({ ...CANCELLED, failureKind: "cancelled" });
    await tick(2 * E);
    expect(page.mint).toHaveBeenCalledTimes(mints);
    expect(page.seen.reseats).toBe(0);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    expect(video.closed).toBe(true);
    expect(recovery(page)).toMatchObject(CANCELLED);
    page.runtime().destroy();
    expect(ws.of("bye")).toHaveLength(1);
  });

  it("while a rebuild's mint is pending: the late token opens no socket", async () => {
    const { page, ws } = await live();
    let answer = (_: unknown) => {};
    page.mint.mockReturnValue(new Promise((resolve) => (answer = resolve)));
    ws.get(failed());
    await tick();
    page.runtime().cancelRecovery();
    answer({ signaling: { url: "wss://cp.test/v1/signal", token: "late" } });
    await tick(2 * E);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(page.seen.reseats).toBe(0);
    expect(Ws.all).toHaveLength(1);
    expect(recovery(page)).toMatchObject(CANCELLED);
  });

  it("after the rebuild's mint, before the page commits the re-seat: nothing attaches", async () => {
    const { page, ws } = await live();
    page.commit.hold = true;
    ws.get(failed());
    await tick();
    page.runtime().cancelRecovery();
    page.commit.run!();
    await tick(2 * E);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(Ws.all).toHaveLength(1);
    expect(recovery(page)).toMatchObject(CANCELLED);
  });

  it("on a rebuild that shows no media: no further rebuild", async () => {
    const { page, ws2, video } = await rebuilding();
    await connect(ws2);
    await tick(REPLACEMENT_RETRY_DELAYS_MS[0]);
    expect(recovery(page)?.phase).toBe("reconnecting");
    page.runtime().cancelRecovery();
    await tick(2 * E);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(page.seen.reseats).toBe(1);
    expect(video.closed).toBe(true);
    expect(recovery(page)).toMatchObject(CANCELLED);
  });
});

describe("a Cancel once the rebuild's socket is open (#1853)", () => {
  it("before its video: closes the socket and both connections, sends nothing, mints nothing", async () => {
    const { page, ws2 } = await rebuilding();
    ws2.open();
    await negotiate(ws2);
    const [video2, audio2] = Pc.all.slice(-2);
    expect(page.episode.replacing).toBe(false);
    expect(ws2.of("answer")).toHaveLength(2);
    const sent = ws2.sent.length;
    page.runtime().cancelRecovery();
    expect(ws2.readyState).toBe(Ws.CLOSED);
    expect([video2.closed, audio2.closed]).toEqual([true, true]);
    await tick(60_000);
    expect(ws2.sent).toHaveLength(sent);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(Ws.all).toHaveLength(2);
    expect(page.runtime().getSnapshot().recovery).toMatchObject({ phase: "failed", message: "Recovery cancelled" });
  });
});

describe("a Cancel that lands too late (#1853)", () => {
  /** Clicks, and expects the runtime to publish nothing. */
  const ignored = (page: ReturnType<typeof startPage>) => {
    const before = page.runtime().getSnapshot();
    page.runtime().cancelRecovery();
    expect(page.runtime().getSnapshot()).toBe(before);
  };

  it("after media is back: the stream is left alone", async () => {
    const { page, video } = await live();
    video.lose();
    await tick();
    video.up();
    video.stream();
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("recovered");
    ignored(page);
    await tick(2 * E);
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("connected");
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(Ws.all).toHaveLength(1);
  });

  it("after a DTLS failure: its line stays", async () => {
    const { page, video } = await live();
    video.conn("failed");
    expect(page.runtime().getSnapshot().recovery).toMatchObject({ phase: "failed", failureKind: "dtls" });
    ignored(page);
  });

  it("after E: the failure's line stays", async () => {
    const { page } = await failing(E);
    expect(page.runtime().getSnapshot().recovery?.message).toContain("Reconnect failed");
    ignored(page);
  });

  it("a second click publishes nothing", async () => {
    const { page, video } = await live();
    video.lose();
    await tick();
    page.runtime().cancelRecovery();
    expect(page.runtime().getSnapshot().recovery).toMatchObject({ phase: "failed", message: "Recovery cancelled" });
    ignored(page);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
  });

  it.each<[string, (ws: Ws) => void]>([
    ["the host's bye", (ws) => ws.get({ type: "bye" })],
    ["a mint refused 409", (ws) => ws.end(1006)],
  ])("while the page reads why the session ended, after %s: shows the end at once", async (_, end) => {
    const { page, ws, video } = await live();
    page.refuseMint();
    video.lose();
    await tick();
    page.seen.poll.mockReturnValue(new Promise<void>(() => {}));
    end(ws);
    await tick();
    expect(page.episode.finished).toBe(true);
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("reconnecting");
    page.runtime().cancelRecovery();
    expect(page.runtime().getSnapshot().recovery).toMatchObject({ phase: "failed", message: "The session has ended." });
    expect(page.seen.failed).not.toHaveBeenCalled();
  });
});

describe("`failed` is shown only once nothing more is tried (#1853)", () => {
  it("a rebuild whose mints fail reads as reconnecting until E, then as failed", async () => {
    const { page, ws } = await live();
    page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
    ws.get(failed());
    await tick(E - 1);
    expect(page.runtime().getSnapshot().recovery).toMatchObject({
      phase: "reconnecting",
      message: "Connection lost. Reconnecting…",
    });
    await tick(1);
    expect(page.runtime().getSnapshot().recovery).toMatchObject({
      phase: "failed",
      message: expect.stringContaining("Reconnect failed"),
    });
  });

  it("a re-seat the page commits after the host's bye shows the end, not a reconnect", async () => {
    const { page, ws } = await live();
    page.commit.hold = true;
    ws.get(failed());
    await tick();
    ws.get({ type: "bye" });
    page.commit.run!();
    expect(page.runtime().getSnapshot().recovery).toMatchObject({ phase: "failed", message: "The session has ended." });
  });
});

describe("the session ended at the host (C14b)", () => {
  const ENDED = { phase: "failed", message: "The session has ended." };

  it("a mint refused with 409 ends the recovery: no retry, and the page asks why", async () => {
    const { page, ws, video } = await live();
    page.refuseMint();
    ws.get(failed());
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(video.closed).toBe(true);
    expect(page.seen.poll).toHaveBeenCalled();
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.runtime().getSnapshot().recovery).toMatchObject(ENDED);
  });

  it("the page's own reason for the end goes before the notice", async () => {
    const { page, ws } = await live();
    page.refuseMint("session_not_reconnectable");
    let read!: () => void;
    page.seen.poll.mockReturnValue(new Promise<void>((r) => (read = r)));
    ws.end(1006);
    await tick(1_000);
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("signaling-lost");
    read();
    await tick();
    expect(page.runtime().getSnapshot().recovery).toMatchObject(ENDED);
  });

  it("bye on the retired socket ends the rebuild without a failure", async () => {
    const { page, ws, ws2 } = await rebuilding();
    page.seen.poll.mockClear();
    ws.get({ type: "bye" });
    expect(page.seen.poll).toHaveBeenCalledTimes(1);
    await tick(E);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(ws2.readyState).toBe(Ws.CLOSED);
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
  });

  it("bye on the current socket ends an episode without a failure", async () => {
    const { page, ws, video } = await live();
    video.lose();
    await tick();
    page.seen.poll.mockClear();
    ws.get({ type: "bye" });
    expect(page.seen.poll).toHaveBeenCalledTimes(1);
    ws.end(4404);
    video.ice("failed");
    await tick(E);
    expect(page.mint).not.toHaveBeenCalled();
    expect(page.seen.failed).not.toHaveBeenCalled();
  });

  it("a bye leaves the page as it is until its socket closes, then says the session ended", async () => {
    const { page, ws } = await live();
    ws.get({ type: "bye" });
    await tick(1_000);
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("connected");
    page.seen.poll.mockClear();
    ws.end(4404);
    await tick(E);
    expect(page.runtime().getSnapshot().recovery).toMatchObject(ENDED);
    expect(page.seen.poll).toHaveBeenCalledTimes(1);
    expect(page.mint).not.toHaveBeenCalled();
  });

  it("and says so after 5 s if the socket stays open", async () => {
    const { page, ws } = await live();
    ws.get({ type: "bye" });
    await tick(4_999);
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("connected");
    page.seen.poll.mockClear();
    await tick(1);
    expect(page.runtime().getSnapshot().recovery).toMatchObject(ENDED);
    expect(page.seen.poll).toHaveBeenCalledTimes(1);
    await tick(E);
    expect(page.seen.poll).toHaveBeenCalledTimes(1);
  });

  it("the wait after a bye ends with the page", async () => {
    const { page, ws } = await live();
    ws.get({ type: "bye" });
    page.seen.poll.mockClear();
    page.runtime().destroy();
    await tick(E);
    expect(page.seen.poll).not.toHaveBeenCalled();
  });

  it("a 4404 on a current socket that carried frames goes to the mint", async () => {
    const { page, ws } = await live();
    page.refuseMint();
    ws.end(4404);
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(1);
  });

  it("a 4404 on an in-place re-attach goes to the mint too", async () => {
    const { page, ws } = await live();
    ws.end(1006);
    await tick();
    page.refuseMint("session_not_reconnectable");
    page.ws().end(4404);
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(2);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.runtime().getSnapshot().recovery).toMatchObject(ENDED);
  });
});

describe("the rebuild's own attach (C14b, C17, C17b, C17c)", () => {
  it.each([
    { code: 4404, opened: false },
    { code: 4401, opened: false },
    { code: 4404, opened: true },
    { code: 4401, opened: true },
  ])("C14b, C17c: $code before its first frame (opened: $opened) retries on the same connections", async ({ code, opened }) => {
    const { page, ws2 } = await rebuilding();
    const connections = Pc.all.length;
    if (opened) ws2.open();
    ws2.end(code);
    await tick(1_000);
    const ws3 = page.ws();
    expect(ws3).not.toBe(ws2);
    expect(page.mint).toHaveBeenCalledTimes(2);
    ws3.open();
    expect(ws3.of("restart_ice").map((m) => m.pc)).toEqual(["video", "audio"]);
    expect(Pc.all).toHaveLength(connections);
    expect(page.seen.reseats).toBe(1);
  });

  it("C14b: a 4404 after its first frame is no failed attach", async () => {
    const { page, ws2 } = await rebuilding();
    await connect(ws2);
    ws2.end(4404);
    await tick(1_000);
    expect(page.seen.reseats).toBe(2);
  });

  it("C17: a handshake that never opens is retried on the same connections", async () => {
    const { page, ws2 } = await rebuilding();
    await tick(10_000);
    expect(ws2.readyState).toBe(Ws.CLOSED);
    await tick(1_000);
    expect(page.ws()).not.toBe(ws2);
    expect(page.seen.reseats).toBe(1);
  });

  it("C17b: a frame that arrives with `open` is answered, not dropped", async () => {
    const { ws2 } = await rebuilding();
    ws2.open();
    ws2.get({ type: "offer", pc: "video", offer_seq: 4, sdp: "V4" });
    ws2.get(failed()); // C10: no DTLS yet
    await tick();
    expect(ws2.of("answer").map((m) => m.offer_seq)).toEqual([4]);
  });

  it("C15, C17: a path loss on the replacement waits for R after C17, then rebuilds", async () => {
    const { page, ws2 } = await rebuilding();
    ws2.open();
    await negotiate(ws2);
    Pc.all.at(-2)!.ice("failed");
    Pc.all.at(-2)!.conn("failed");
    await tick(R - 1);
    expect(page.seen.reseats).toBe(1);
    await tick(1);
    expect(page.seen.reseats).toBe(2);
  });

  it("C17: with no frame at all the ladder still runs, and C15 comes at R", async () => {
    const { page, ws2 } = await rebuilding();
    ws2.open();
    await tick(R - 1);
    // 0 s at C17; 8 s spent on the outstanding request; 17 s after its lapse (C4l).
    expect(ws2.of("restart_ice").filter((m) => m.pc === "video")).toHaveLength(2);
    expect(page.runtime().getSnapshot().recovery).toMatchObject({ phase: "reconnecting", attempt: 2 });
    expect(page.seen.reseats).toBe(1);
    await tick(1);
    expect(page.seen.reseats).toBe(2);
  });

  it("C17: the replacement's last attempt falls at R", () => {
    expect(REPLACEMENT_RETRY_DELAYS_MS.reduce((a, b) => a + b)).toBe(R);
  });

  it("R3, R8: an offer flushed as the socket opens outruns the request the relay then drops", async () => {
    const { ws2 } = await rebuilding();
    ws2.open();
    await negotiate(ws2);
    await tick(7_999);
    expect(ws2.of("restart_ice").map((m) => m.pc)).toEqual(["video", "audio"]);
    expect(ws2.of("answer").map((m) => m.pc)).toEqual(["video", "audio"]);
  });

  it("C17: once the replacement has shown media, a new path loss rebuilds at once", async () => {
    const { page, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    video2.stream();
    await tick(1_000);
    video2.lose();
    video2.ice("failed");
    await tick();
    expect(page.seen.reseats).toBe(2);
  });

  it("C7: a report on the replacement is not held back", async () => {
    const { page, ws2 } = await rebuilding();
    await connect(ws2);
    ws2.get(failed());
    await tick();
    expect(page.seen.reseats).toBe(2);
  });

  it("C15b: a DTLS failure on the replacement is the client's own, with no rebuild", async () => {
    const { page, video, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    video2.conn("failed");
    await tick(E);
    expect(page.seen.reseats).toBe(1);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    expect(video.closed).toBe(true);
  });

  it("C7, C13: frames of the retired connection do not count as replacement media", async () => {
    const { page, ws, ws2 } = await (async () => {
      const s = await live();
      s.page.video.srcObject = {} as MediaStream; // the picture still showing
      s.ws.get(failed());
      await tick();
      return { ...s, ws2: s.page.ws() };
    })();
    await connect(ws2);
    page.video.dispatchEvent(new Event("loadeddata"));
    expect(page.episode.running).toBe(true);
    expect(page.runtime().getSnapshot().firstFrame).toBe(false);
    page.video.srcObject = {} as MediaStream;
    page.video.dispatchEvent(new Event("loadeddata"));
    expect(page.episode.running).toBe(false);
    expect(ws.readyState).toBe(Ws.OPEN);
  });
});

describe("another client takes the session (C11b, C14c, C14d)", () => {
  const over = async (page: ReturnType<typeof startPage>) => {
    const mints = page.mint.mock.calls.length;
    await tick(E);
    expect(page.seen.takenOver).toHaveBeenCalledTimes(1);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.mint).toHaveBeenCalledTimes(mints);
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("superseded");
  };

  it.each([
    ["4410", (ws: Ws) => ws.end(4410)],
    ["taken_over", (ws: Ws) => ws.takeOver()],
  ])("C11b: %s on the retired socket before the first handshake ends the rebuild", async (_name, hit) => {
    const { page, ws, video } = await live();
    let answer!: (v: unknown) => void;
    page.mint.mockReturnValueOnce(new Promise((r) => (answer = r)));
    ws.get(failed());
    await tick();
    hit(ws);
    answer({ signaling: { url: "wss://cp.test/v1/signal", token: "late" } });
    await over(page);
    expect(Ws.all).toHaveLength(1);
    expect(video.closed).toBe(true);
  });

  it.each([
    ["taken_over on the retired socket", (ws: Ws, _ws2: Ws) => ws.takeOver()],
    ["4410 on the handshake socket", (_ws: Ws, ws2: Ws) => ws2.end(4410)],
  ])("C11b: %s ends the rebuild once its handshake started", async (_name, hit) => {
    const { page, ws, ws2 } = await rebuilding();
    hit(ws, ws2);
    await over(page);
    expect(ws2.sent).toEqual([]);
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
  });

  it("C14c: taken_over on the current socket ends the episode", async () => {
    const { page, video, ws2 } = await rebuilding();
    await connect(ws2);
    ws2.takeOver();
    await over(page);
    expect(video.closed).toBe(true);
  });

  it("C14d: taken_over on the retired socket after C17, before any answer, closes everything silently", async () => {
    const { page, ws, ws2 } = await rebuilding();
    ws2.open();
    const sent = ws2.sent.length;
    ws.takeOver();
    await over(page);
    expect(ws2.sent).toHaveLength(sent);
    expect(ws2.readyState).toBe(Ws.CLOSED);
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
  });

  it("C14d: a stale taken_over is dropped once the rebuild answered", async () => {
    const { page, ws, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    ws.takeOver();
    video2.stream();
    await tick(1_000);
    // Media settled it: a later refusal revives nothing.
    ws2.get(RATE_LIMITED);
    await tick();
    expect(page.seen.takenOver).not.toHaveBeenCalled();
  });

  it("C14d: a refusal before the taken_over leaves it not stale", async () => {
    const { page, ws, ws2 } = await rebuilding();
    await connect(ws2);
    ws2.get(RATE_LIMITED);
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    ws.takeOver();
    await over(page);
  });

  it("C14d: a refusal of the rebuild's last video answer revives a dropped taken_over", async () => {
    const { page, ws, ws2 } = await rebuilding();
    await connect(ws2);
    ws.takeOver();
    ws2.get({ ...RATE_LIMITED, code: "takeover_abandoned" });
    ws2.get({ ...RATE_LIMITED, pc: "audio" });
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    ws2.get(RATE_LIMITED);
    await over(page);
  });

  it("C14d, C11b: with two rebuilds, both answers must be refused, each on its own socket", async () => {
    const { page, ws, ws2 } = await rebuilding();
    await connect(ws2);
    ws.takeOver(); // stale: rebuild 1 answered
    ws2.get(failed()); // rebuild 2 retires ws2
    await tick();
    const ws3 = page.ws();
    await connect(ws3);
    ws3.get(RATE_LIMITED);
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    ws2.get(RATE_LIMITED); // late, on the retired socket it answers for
    await over(page);
  });

  /** A re-attach whose handshake is abandoned after 10 s, and the next one. */
  async function abandonedAttach(page: ReturnType<typeof startPage>) {
    const abandoned = page.ws();
    await tick(12_000);
    const next = page.ws();
    expect(next).not.toBe(abandoned);
    expect(abandoned.readyState).toBe(Ws.CLOSED); // aborted at once
    return { abandoned, next };
  }

  it("A13c, C14d: a same-peer re-attach that answered does not make an abandoned one's taken_over stale", async () => {
    Ws.aborts = false;
    const { page, ws, video } = await live();
    ws.end(1006);
    await tick();
    const { abandoned, next } = await abandonedAttach(page);
    next.open();
    video.lose();
    await tick();
    next.get({ type: "offer", pc: "video", offer_seq: 9, sdp: "V9" });
    await tick();
    expect(next.of("answer")).toHaveLength(1);
    const sent = next.sent.length;
    abandoned.takeOver();
    await over(page);
    expect(next.sent).toHaveLength(sent);
    expect(next.readyState).toBe(Ws.CLOSED);
    expect(video.closed).toBe(true);
  });

  it("C14d: the same with no episode running", async () => {
    Ws.aborts = false;
    const { page, ws } = await live();
    ws.end(1006);
    await tick();
    const { abandoned } = await abandonedAttach(page);
    abandoned.takeOver();
    await over(page);
  });

  it("A13c, C6: nor does the answer of an earlier rebuild that already streamed", async () => {
    Ws.aborts = false;
    const { page, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    video2.stream();
    await tick(2_000);
    ws2.end(1006);
    await tick();
    const { abandoned, next } = await abandonedAttach(page);
    next.open();
    abandoned.takeOver();
    await over(page);
  });

  it("C14c: the host's bye after a takeover does not change the verdict", async () => {
    const { page, ws } = await live();
    ws.get({ type: "error", code: "taken_over", message: "x" });
    ws.get({ type: "bye" });
    ws.end(1000);
    await over(page);
  });

  /** A13f up to the second retry's socket: B closed before a frame, B1 abandoned. */
  async function retriedAttach() {
    Ws.aborts = false;
    const { page, ws, ws2 } = await rebuilding();
    ws2.open();
    ws2.end(4404);
    await tick(1_000);
    ws.end(4410); // B1 registered late, or B2 did: not ours to tell (C11)
    return { page, ...(await abandonedAttach(page)) };
  }

  it("A13f, C11: a retried attach that answered makes it stale, and its refusal revives it", async () => {
    const { page, abandoned, next } = await retriedAttach();
    await connect(next);
    abandoned.takeOver();
    await tick();
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    next.get(RATE_LIMITED);
    await over(page);
  });

  it("A13f, C13: media after it clears the fact for good", async () => {
    const { page, abandoned, next } = await retriedAttach();
    const [video] = await connect(next);
    abandoned.takeOver();
    video.stream();
    await tick(2_000);
    next.get(RATE_LIMITED);
    await tick(E);
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    expect(page.seen.reseats).toBe(1);
  });

  it("A13f, C14d: before the retried attach answers it is not stale", async () => {
    const { page, abandoned, next } = await retriedAttach();
    next.open();
    abandoned.takeOver();
    await over(page);
    expect(next.readyState).toBe(Ws.CLOSED);
  });

  it("C11: a 4410 on an abandoned handshake is dropped, and one that opens is closed unused", async () => {
    const { page, abandoned, next } = await retriedAttach();
    abandoned.open();
    expect(abandoned.readyState).toBe(Ws.CLOSED);
    expect(abandoned.sent).toEqual([]);
    abandoned.end(4410);
    await connect(next);
    expect(page.seen.takenOver).not.toHaveBeenCalled();
  });

  it("C11b: a 4410 on a socket older than the one the rebuild retired is dropped", async () => {
    const { page, ws, video } = await live();
    ws.end(1006);
    await tick();
    const attach = page.ws();
    page.mint.mockReturnValueOnce(new Promise(() => {}));
    video.ice("failed"); // C7 abandons the attach
    await tick();
    attach.end(4410);
    await tick();
    expect(page.seen.takenOver).not.toHaveBeenCalled();
  });

  it("C14: E with no runtime seated ends the episode for good", async () => {
    const { page, video } = await rebuilding();
    page.episode.owner = null;
    await tick(E);
    expect(page.episode.finished).toBe(true);
    expect(page.episode.running).toBe(false);
    expect(video.closed).toBe(true);
  });

  it("a finished episode keeps no socket", async () => {
    const { page, ws, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    ws.end(4410);
    video2.stream();
    await tick(2_000);
    ws2.end(1006);
    expect(page.episode.running).toBe(false);
    expect(reachable(page.episode).some((o) => o instanceof Ws)).toBe(false);
  });

  it("C16: a report during a takeover_rate_limited hold rebuilds at once", async () => {
    const { page, ws } = await live();
    ws.get(RATE_LIMITED);
    await tick(1_000);
    expect(page.mint).not.toHaveBeenCalled();
    ws.get(failed());
    await tick();
    expect(page.seen.reseats).toBe(1);
  });
});

describe("a host or control plane from before the amendment", () => {
  it("§4: an offer without offer_seq gets an answer without one", async () => {
    const page = startPage();
    page.ws().open();
    page.ws().get({ type: "offer", sdp: "V" });
    await tick();
    const [answer] = page.ws().of("answer");
    expect(answer).not.toHaveProperty("offer_seq");
    expect(answer).toMatchObject({ type: "answer", pc: "video", sdp: "answer to V" });
  });

  it("I3: with no report the client still detects the loss itself: three attempts, then a rebuild at 15 s", async () => {
    const page = startPage();
    const ws = page.ws();
    ws.open();
    ws.get({ type: "offer", sdp: "V" });
    await tick();
    Pc.all[0].up();
    Pc.all[0].lose();
    await tick(1);
    ws.get({ type: "offer", sdp: "V" });
    await tick(5_000);
    ws.get({ type: "offer", sdp: "V" });
    await tick(9_998);
    expect(ws.of("restart_ice")).toHaveLength(2);
    expect(page.mint).not.toHaveBeenCalled();
    await tick(1);
    expect(ws.of("restart_ice")).toHaveLength(3);
    expect(page.mint).toHaveBeenCalledTimes(1);
  });

  it("I3: ICE failed still rebuilds at once", async () => {
    const { page, video } = await live();
    video.ice("failed");
    await tick();
    expect(page.seen.reseats).toBe(1);
  });

  it("a launch that is only waiting has no deadline", async () => {
    const page = startPage();
    page.ws().open();
    await tick(3 * E);
    expect(page.seen.reseats).toBe(0);
    expect(page.seen.failed).not.toHaveBeenCalled();
  });

  it.each([
    ["launch", 4500],
    ["launch", 4404],
    ["launch", 4401],
    ["launch", 1006],
    ["reload", 4500],
    ["reload", 4401],
  ] as const)("a %s closed %i again and again attaches past E, for as long as the session lives", async (how, code) => {
    const page = startPage(how === "reload");
    const from = performance.now();
    while (performance.now() - from < 3 * E) {
      if (page.ws().readyState === 0) {
        page.ws().open();
        await tick(10);
        page.ws().end(code);
      }
      await tick(100);
    }
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.episode.running).toBe(false);
    expect(page.mint.mock.calls.length).toBeLessThanOrEqual(3 + 5 + (3 * E) / 16_000);
    expect(Pc.all.slice(0, -1).every((pc) => pc.closed)).toBe(true);
    for (let t = 0; t <= 16_000 && page.ws().readyState !== 0; t += 100) await tick(100);
    const [video] = await connect(page.ws());
    video.stream();
    await tick(E);
    expect(page.seen.failed).not.toHaveBeenCalled();
    page.refuseMint("session_not_reconnectable");
    video.ice("failed");
    await tick();
    expect(page.runtime().getSnapshot().recovery?.message).toBe("The session has ended.");
  });

  it("a slow launch whose socket drops once at 10 s takes its first offer at 180 s", async () => {
    const page = startPage();
    page.ws().open();
    await tick(10_000);
    page.ws().end(1006);
    await tick(250);
    page.ws().open();
    await tick(169_750);
    expect(page.mint).toHaveBeenCalledTimes(1);
    const [video] = await connect(page.ws());
    video.stream();
    await tick(E);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.seen.reseats).toBe(1);
  });

  it("and so does one whose control plane is away for 170 s, however long the mints fail", async () => {
    const page = startPage();
    page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
    page.ws().open();
    await tick(10_000);
    page.ws().end(1006);
    await tick(170_000);
    expect(page.seen.failed).not.toHaveBeenCalled();
    page.mint.mockImplementation(async () => ({ signaling: { url: "wss://cp.test/v1/signal", token: "back" } }));
    for (let t = 0; t <= 16_000 && page.ws().readyState !== 0; t += 100) await tick(100);
    const [video] = await connect(page.ws());
    video.stream();
    await tick(E);
    expect(page.seen.failed).not.toHaveBeenCalled();
  });

  it("a re-attach of a launch whose handshake hangs is given up after 10 s", async () => {
    const page = startPage();
    page.ws().end(1006);
    await tick(250);
    const hung = page.ws();
    await tick(10_250);
    expect(hung.readyState).toBe(Ws.CLOSED);
    expect(page.ws()).not.toBe(hung);
  });

  it("a launch ends at once when its mint says the session is over", async () => {
    const page = startPage();
    page.ws().open();
    page.refuseMint("session_not_reconnectable");
    await tick(150_000);
    page.ws().end(4404);
    await tick(250);
    expect(page.runtime().getSnapshot().recovery?.message).toBe("The session has ended.");
    expect(page.seen.poll).toHaveBeenCalled();
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(1);
  });

  it("a frame other than an offer does not reset a launch's back-off", async () => {
    const page = startPage();
    for (let t = 0; t < 30_000; t += 100) {
      if (page.ws().readyState === 0) {
        page.ws().open();
        page.ws().get({ type: "error", message: "not started" });
        await tick(10);
        page.ws().end(4500);
      }
      await tick(100);
    }
    expect(page.mint.mock.calls.length).toBeLessThanOrEqual(8);
  });

  it("C12b, C14: a launch lost after its first offer is rebuilt under one E", async () => {
    const page = startPage();
    page.ws().open();
    await negotiate(page.ws());
    page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
    page.mint.mockResolvedValueOnce({ signaling: { url: "wss://cp.test/v1/signal", token: "t" } });
    page.ws().end(1006);
    await tick();
    expect(page.episode.running).toBe(true);
    page.ws().end(1006);
    await tick(E - 1);
    expect(page.seen.failed).not.toHaveBeenCalled();
    await tick(1);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
  });

  it("a launch whose control plane is away has chosen no rebuild before it has a token", async () => {
    const page = startPage();
    page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
    page.ws().open();
    page.ws().end(1006);
    await tick(70_000);
    expect(page.episode.running).toBe(false);
    expect(page.seen.failed).not.toHaveBeenCalled();
  });
});

describe("a rebuild that has not attached within R (C12b, C17d)", () => {
  const down = () => new TypeError("Failed to fetch");
  const granted = (token: string) => ({ signaling: { url: "wss://cp.test/v1/signal", token } });

  /** The report at `E`, once, with nothing before it and nothing left after it. */
  async function endsAtE(page: ReturnType<typeof startPage>, elapsed = 0) {
    await tick(E - elapsed - 1);
    expect(page.episode.replacing).toBe(true);
    expect(page.seen.failed).not.toHaveBeenCalled();
    await tick(1);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("failed");
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
    const [mints, sockets] = [page.mint.mock.calls.length, Ws.all.length];
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(mints);
    expect(Ws.all).toHaveLength(sockets);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
  }

  /** Video on the socket in use ends the episode, with one re-seat and no failure. */
  async function recovers(page: ReturnType<typeof startPage>) {
    const [video] = await connect(page.ws());
    video.stream();
    await tick(2_000);
    expect(page.episode.running).toBe(false);
    await tick(E);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.seen.reseats).toBe(1);
  }

  /** Past the back-off, to the next rebuild's handshake. */
  async function nextHandshake(page: ReturnType<typeof startPage>) {
    for (let t = 0; t <= 16 && page.ws().readyState !== 0; t++) await tick(1_000);
    expect(page.ws().readyState).toBe(0);
    return page.ws();
  }

  /** The handshake in use at R is abandoned, and the next rebuild has its own. */
  async function abandoned(aborts = true) {
    Ws.aborts = aborts;
    const s = await rebuilding();
    await tick(R - 1);
    const old = s.page.ws();
    expect(old.readyState).toBe(0);
    await tick(1);
    expect(old.readyState).toBe(Ws.CLOSED);
    return { ...s, old, next: await nextHandshake(s.page) };
  }

  it("a mint that never answers is given up at R, and its late token is discarded", async () => {
    const { page, ws, video } = await live();
    let answer = (_: unknown) => {};
    page.mint.mockReturnValueOnce(new Promise((resolve) => (answer = resolve)));
    ws.get(failed());
    await tick(R);
    expect(video.closed).toBe(false); // C7
    answer(granted("late"));
    await tick(999);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(Ws.all).toHaveLength(1);
    await tick(1);
    expect(page.mint).toHaveBeenCalledTimes(2);
    expect(page.ws().url).not.toContain("late");
    await recovers(page);
  });

  it.each(["pending", "granted"])("C14b: a late 409 of an abandoned mint ends the session, the next one %s", async (next) => {
    const { page, ws } = await live();
    let refuse = (_: unknown) => {};
    page.mint.mockReturnValueOnce(new Promise((_, reject) => (refuse = reject)));
    if (next === "pending") page.mint.mockReturnValueOnce(new Promise(() => {}));
    ws.get(failed());
    await tick(R);
    if (next === "granted") await nextHandshake(page);
    else await tick(1_000);
    refuse(new ApiError(409, "conflict", "session is not reconnectable"));
    await tick();
    expect(page.runtime().getSnapshot().recovery?.message).toBe("The session has ended.");
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
    const mints = page.mint.mock.calls.length;
    await tick(E);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.mint).toHaveBeenCalledTimes(mints);
  });

  it("a control plane away for 60 s, mints failing, ends in a recovery", async () => {
    const { page, ws } = await live();
    page.mint.mockRejectedValue(down());
    ws.get(failed());
    await tick(60_000);
    expect(page.seen.failed).not.toHaveBeenCalled();
    page.mint.mockImplementation(async () => granted("back"));
    expect((await nextHandshake(page)).url).toContain("back");
    await recovers(page);
  });

  it("a control plane away for 60 s, handshakes failing, ends in a recovery on the same connections", async () => {
    const { page } = await rebuilding();
    const connections = Pc.all.length;
    for (let t = 0; t < 60; t++) {
      if (page.ws().readyState === 0) page.ws().end(1006);
      await tick(1_000);
    }
    await nextHandshake(page);
    await recovers(page);
    expect(Pc.all).toHaveLength(connections + 1); // audio's comes with its first offer
  });

  it("C14: an outage past E is reported at E, mints failing, with one last mint shortly before it", async () => {
    const { page, ws } = await live();
    page.mint.mockRejectedValue(down());
    ws.get(failed());
    await endsAtE(page);
    expect(page.mint).toHaveBeenCalledTimes(12); // at 0, 1, 3, 7, 15, 31, … 111 s, and 113 s
  });

  it("C14: an outage past E is reported at E, mints never answering", async () => {
    const { page, ws } = await live();
    page.mint.mockReturnValue(new Promise(() => {}));
    ws.get(failed());
    await endsAtE(page);
    expect(page.mint).toHaveBeenCalledTimes(5); // one a rebuild
  });

  it("C14: an outage past E is reported at E, handshakes never opening", async () => {
    const { page } = await rebuilding();
    await endsAtE(page);
    expect(Ws.all.slice(1).every((w) => w.readyState === Ws.CLOSED)).toBe(true);
    expect(page.mint).toHaveBeenCalledTimes(8); // the back-off runs on across the rebuilds
  });

  it("C14: the last rebuild's own R does not outlast E", async () => {
    const { page, ws } = await live();
    page.mint.mockRejectedValue(down());
    ws.get(failed());
    await tick(LAST_REBUILD);
    page.mint.mockImplementation(async () => granted("back"));
    await tick(8_000);
    expect(page.ws().url).toContain("back");
    await endsAtE(page, LAST_REBUILD + 8_000);
  });

  it("C11: the browser's error and close on the abandoned handshake change nothing", async () => {
    const { page } = await rebuilding();
    await tick(R - 1);
    const old = page.ws();
    const [error, close] = [vi.fn(old.onerror!), vi.fn(old.onclose!)];
    old.onerror = error;
    old.onclose = close;
    const [mints, before] = [page.mint.mock.calls.length, page.runtime().getSnapshot()];
    await tick(100);
    expect(error).toHaveBeenCalledTimes(1);
    expect(close).toHaveBeenCalledTimes(1);
    expect(page.mint).toHaveBeenCalledTimes(mints);
    expect(page.runtime().getSnapshot()).toEqual(before);
    await nextHandshake(page);
    await recovers(page);
  });

  it("C11: late frames on the abandoned handshake change nothing", async () => {
    const { page, old, next } = await abandoned(false);
    const [mints, sockets, before] = [page.mint.mock.calls.length, Ws.all.length, page.runtime().getSnapshot()];
    old.open();
    expect(old.readyState).toBe(Ws.CLOSED);
    await negotiate(old);
    old.get({ type: "ice", pc: "video", candidate: { candidate: "candidate:1" } });
    old.get(failed());
    old.get(RATE_LIMITED);
    for (const code of [4404, 4401, 4410]) old.end(code);
    await tick();
    expect(old.sent).toEqual([]);
    expect(Pc.all.flatMap((pc) => pc.candidates)).toEqual([]);
    expect([page.mint.mock.calls.length, Ws.all.length]).toEqual([mints, sockets]);
    expect(page.ws()).toBe(next);
    expect(next.readyState).toBe(0);
    expect(page.runtime().getSnapshot()).toEqual(before);
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    await recovers(page);
  });

  it("C11b: taken_over on the abandoned handshake ends the next rebuild", async () => {
    const { page, old, next } = await abandoned(false);
    old.takeOver();
    await tick();
    expect(page.seen.takenOver).toHaveBeenCalledTimes(1);
    expect(next.readyState).toBe(Ws.CLOSED);
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
    await tick(E);
    expect(page.seen.failed).not.toHaveBeenCalled();
  });

  it("C11, C14d: it is stale once the next rebuild has answered", async () => {
    const { page, old, next } = await abandoned(false);
    await connect(next);
    old.takeOver();
    await tick();
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    next.get(RATE_LIMITED);
    await tick();
    expect(page.seen.takenOver).toHaveBeenCalledTimes(1);
  });

  it("C11b: a 4410 on the retired socket is a takeover until any rebuild has started a handshake", async () => {
    const { page, ws } = await live();
    page.mint.mockReturnValue(new Promise(() => {}));
    ws.get(failed());
    await tick(R);
    ws.end(4410);
    await tick();
    expect(page.seen.takenOver).toHaveBeenCalledTimes(1);
  });

  it("C11b: and not after one that was abandoned, whose late `open` attaches nothing", async () => {
    const { page, ws, ws2 } = await rebuilding();
    await tick(R - 1);
    const old = page.ws();
    page.mint.mockReturnValueOnce(new Promise(() => {}));
    await tick(1);
    expect(old.readyState).toBe(Ws.CLOSED);
    old.open();
    ws2.end(4410);
    ws.end(4410);
    await tick();
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    expect(old.readyState).toBe(Ws.CLOSED);
    expect(old.sent).toEqual([]);
    expect(page.episode.replacing).toBe(true);
    await tick(R);
    await nextHandshake(page);
    await recovers(page);
  });

  it("a handshake begun late in R leaves the next one its own 10 s", async () => {
    const { page, ws } = await live();
    page.mint.mockImplementationOnce(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20_000));
      return granted("slow");
    });
    ws.get(failed());
    await tick(R);
    const next = await nextHandshake(page);
    expect(next.url).not.toContain("slow");
    await tick(9_999);
    expect(next.readyState).toBe(0);
    await tick(1);
    expect(next.readyState).toBe(Ws.CLOSED);
  });

  it("an abandoned mint that answers during a later one does not let a second start", async () => {
    const { page, ws2 } = await rebuilding();
    let answer = (_: unknown) => {};
    page.mint.mockReturnValueOnce(new Promise((resolve) => (answer = resolve)));
    ws2.end(4404);
    await tick(R);
    const [video] = await connect(await nextHandshake(page));
    video.stream();
    await tick(2_000);
    page.mint.mockReturnValueOnce(new Promise(() => {}));
    page.ws().end(1006);
    await tick();
    const mints = page.mint.mock.calls.length;
    answer(granted("late"));
    await tick();
    video.ice("failed");
    await tick();
    expect(page.mint).toHaveBeenCalledTimes(mints);
  });

  it("C14: a 409 after E does not change the verdict", async () => {
    const { page, ws } = await live();
    let refuse = (_: unknown) => {};
    page.mint.mockReturnValue(new Promise((_, reject) => (refuse = reject)));
    ws.get(failed());
    await tick(E);
    const before = page.runtime().getSnapshot();
    refuse(new ApiError(409, "session_not_reconnectable", "session has ended"));
    await tick();
    expect(page.runtime().getSnapshot()).toEqual(before);
  });

  it("a rebuild chosen after one that attached starts the back-off again", async () => {
    const { page, ws } = await live();
    page.mint.mockRejectedValue(down());
    ws.get(failed());
    await tick(10_000); // failed at 0, 1, 3 and 7 s
    page.mint.mockImplementation(async () => granted("back"));
    await connect(await nextHandshake(page));
    page.mint.mockRejectedValue(down());
    await tick(R);
    const mints = page.mint.mock.calls.length;
    await tick(1_000);
    expect(page.mint).toHaveBeenCalledTimes(mints + 1);
  });

  it("and so does a socket lost while media flows", async () => {
    const { page, ws } = await live();
    page.mint.mockRejectedValue(down());
    ws.end(1006);
    await tick(10_000);
    page.mint.mockImplementation(async () => granted("back"));
    (await nextHandshake(page)).open();
    await tick(60_000);
    page.mint.mockRejectedValue(down());
    page.ws().end(1006);
    await tick();
    const mints = page.mint.mock.calls.length;
    await tick(1_000);
    expect(page.mint).toHaveBeenCalledTimes(mints + 1);
  });

  it("leaves no back-off running when the page goes", async () => {
    const { page, ws } = await live();
    page.mint.mockRejectedValue(down());
    ws.get(failed());
    await tick(R);
    page.runtime().destroy();
    page.episode.dispose();
    await tick(20); // the fake channel's last reply
    expect(vi.getTimerCount()).toBe(0);
  });

  it("a re-seat the page has not committed at R is replaced by the next rebuild's", async () => {
    const { page, ws } = await live();
    page.commit.hold = true;
    ws.get(failed());
    await tick(R + 1_000);
    page.commit.run!();
    expect(page.ws().url).toContain("t2");
    expect(page.seen.failed).not.toHaveBeenCalled();
  });

  it("C14b, C17c: ends at C17, so an attach that needs a second token consume may run past it", async () => {
    const { page, ws2 } = await rebuilding();
    await tick(9_000);
    ws2.open();
    await tick(R - 9_000 + 1_000); // the first consume failed late
    ws2.end(4401);
    await tick(1_000);
    const [video] = await connect(page.ws());
    video.stream();
    await tick(E);
    expect(page.seen.reseats).toBe(1);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.episode.running).toBe(false);
  });

  it("does not bound a lost socket while media flows", async () => {
    const { page, ws } = await live();
    page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
    ws.end(1006);
    await tick(100_000);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.seen.reseats).toBe(0);
  });
});

describe("an attach the relay refuses after the socket opened (C14b, C17c)", () => {
  /** The relay accepts the socket, reads what it sent, and closes it. */
  async function refuse(ws: Ws, code: number) {
    ws.open();
    await tick(10);
    ws.end(code);
    await tick();
  }

  /** The relay refuses every socket for `awayMs`. Returns when the host's offer came, from the
   *  first refusal. */
  async function hostAway(page: ReturnType<typeof startPage>, code: number, awayMs: number) {
    const from = performance.now();
    while (page.seen.failed.mock.calls.length === 0) {
      const ws = page.ws();
      if (ws.readyState === 0) {
        if (performance.now() - from >= awayMs) {
          const [video] = await connect(ws);
          const at = performance.now() - from;
          video.stream();
          await tick(1_000);
          return at;
        }
        await refuse(ws, code);
      }
      await tick(10);
    }
    return performance.now() - from;
  }

  const attaches = [4500, 4409].flatMap((code) => [
    { code, away: 1_000, rebuild: 1_000, mints: 2, launch: 1_750, launchMints: 4 },
    { code, away: 3_000, rebuild: 3_000, mints: 3, launch: 3_750, launchMints: 5 },
    { code, away: 10_000, rebuild: 15_000, mints: 5, launch: 15_750, launchMints: 7 },
    { code, away: 30_000, rebuild: 31_000, mints: 6, launch: 31_750, launchMints: 8 },
  ]);

  it.each(attaches)("a rebuild refused $code for $away ms attaches at $rebuild ms", async ({ code, away, rebuild, mints }) => {
    const { page, ws2 } = await rebuilding();
    const at = await hostAway(page, code, away);
    expect(ws2.of("restart_ice").map((m) => m.pc)).toEqual(["video", "audio"]);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(at).toBeGreaterThanOrEqual(away);
    expect(at).toBeLessThan(rebuild + 200);
    expect(page.mint).toHaveBeenCalledTimes(mints);
    expect(page.episode.running).toBe(false);
  });

  it.each(attaches.flatMap((a) => [{ ...a, page: "launch" }, { ...a, page: "reload" }]))(
    "a $page refused $code for $away ms attaches at $launch ms",
    async ({ code, away, launch, launchMints, page: how }) => {
      const page = startPage(how === "reload");
      const at = await hostAway(page, code, away);
      expect(page.seen.failed).not.toHaveBeenCalled();
      expect(at).toBeGreaterThanOrEqual(away);
      expect(at).toBeLessThan(launch + 200);
      expect(page.mint).toHaveBeenCalledTimes(launchMints);
      expect(page.episode.running).toBe(false);
    },
  );

  it("C14: a host away past E is reported at E, its mints bounded by the back-off", async () => {
    const { page } = await rebuilding();
    const at = await hostAway(page, 4500, 2 * E);
    expect(at).toBeGreaterThanOrEqual(E);
    expect(at).toBeLessThan(E + 50);
    expect(page.runtime().getSnapshot().recovery?.message).toContain("Reconnect failed");
    expect(page.mint.mock.calls.length).toBeLessThanOrEqual(12 + 4); // a rebuild C15 chooses mints at once
  });

  it("the picture is not said to be running while a rebuild attaches", async () => {
    const { page, ws2 } = await rebuilding();
    for (const fail of [() => ws2.end(1006), () => refuse(page.ws(), 4500)]) {
      await fail();
      await tick();
      expect(page.runtime().getSnapshot().recovery).toMatchObject({
        phase: "reconnecting",
        message: "Connection lost. Reconnecting…",
      });
      await tick(1_000);
    }
  });

  it("C17c: a first 4401 gets a new token at once, the next waits, and a frame starts that again", async () => {
    const { page } = await rebuilding();
    const mintsAfter = async (code: number, ms: number) => {
      const before = page.mint.mock.calls.length;
      await refuse(page.ws(), code);
      await tick(ms);
      return page.mint.mock.calls.length - before;
    };
    expect(await mintsAfter(4401, 0)).toBe(1);
    expect(await mintsAfter(4401, 900)).toBe(0);
    await tick(100);
    expect(await mintsAfter(4500, 1_900)).toBe(0); // the same sequence: now 2 s
    await tick(100);
    await connect(page.ws()); // frames
    page.ws().get(failed()); // and another rebuild
    await tick();
    expect(await mintsAfter(4401, 0)).toBe(1);
    expect(page.seen.failed).not.toHaveBeenCalled();
  });

  it.each([
    ["503 agent_not_connected", () => Promise.reject(new ApiError(503, "agent_not_connected", "x"))],
    ["429", () => Promise.reject(new ApiError(429, "rate_limited", "x"))],
    ["no network", () => Promise.reject(new TypeError("Failed to fetch"))],
    ["an empty answer", async () => undefined],
  ])("C17c: a rebuild's mint that fails with %s is retried after the back-off, inside E", async (_, answer) => {
    const { page, ws } = await live();
    page.mint.mockImplementation(answer);
    ws.get(failed());
    for (const [ms, mints] of [[0, 1], [999, 1], [1, 2], [1_999, 2], [1, 3]]) {
      await tick(ms);
      expect(page.mint).toHaveBeenCalledTimes(mints);
    }
    await tick(E - 3_001);
    expect(page.seen.failed).not.toHaveBeenCalled();
    await tick(1);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
  });

  it("C17c: a rebuild's mint refused 404 fails at once", async () => {
    const { page, ws } = await live();
    page.mint.mockRejectedValue(new ApiError(404, "not_found", "x"));
    ws.get(failed());
    await tick();
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(1);
  });

  it("mints that fail every other time do not undo the back-off", async () => {
    /** Mints a minute over the last minute of `ms`, every attach refused; and when it gave up. */
    async function flapping(page: ReturnType<typeof startPage>, ms: number) {
      let n = 0;
      page.mint.mockImplementation(async () => {
        if (n++ % 2 === 1) throw new ApiError(503, "agent_not_connected", "x");
        return { signaling: { url: "wss://cp.test/v1/signal", token: `f${n}` } };
      });
      const from = performance.now();
      let before = 0;
      while (performance.now() - from < ms && page.seen.failed.mock.calls.length === 0) {
        if (performance.now() - from <= ms - 60_000) before = page.mint.mock.calls.length;
        if (page.ws().readyState === 0) await refuse(page.ws(), 4500);
        await tick(50);
      }
      return { perMinute: page.mint.mock.calls.length - before, lasted: performance.now() - from };
    }
    const launch = startPage();
    launch.ws().end(1006);
    const launched = await flapping(launch, 5 * 60_000);
    launch.runtime().destroy();

    const rebuild = await rebuilding();
    const rebuilt = await flapping(rebuild.page, E - 1_000);
    rebuild.page.runtime().destroy();

    const inPlace = await live();
    inPlace.ws.end(1006);
    const held = await flapping(inPlace.page, 10 * 60_000);
    expect(launched.perMinute).toBeLessThanOrEqual(5);
    expect(launched.lasted).toBeGreaterThanOrEqual(5 * 60_000);
    expect(rebuilt.perMinute).toBeLessThan(10);
    expect(rebuilt.lasted).toBeGreaterThanOrEqual(E - 1_000);
    expect(held.lasted).toBeGreaterThan(250_000);
  });

  it("nor when path and socket are both lost before a rebuild, until media is back", async () => {
    const { page, ws, video } = await live();
    page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
    video.lose();
    await tick();
    ws.end(1006);
    await tick();
    const recovery = () => page.runtime().getSnapshot().recovery;
    expect(recovery()).toMatchObject({ phase: "reconnecting", message: "Connection lost. Reconnecting…" });
    video.up();
    video.stream();
    await tick(2_000);
    expect(page.episode.running).toBe(false);
    expect(recovery()?.phase).toBe("signaling-lost"); // the picture is live again
  });

  it("nor while a launch does", async () => {
    const page = startPage();
    await refuse(page.ws(), 4409);
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("reconnecting");
  });

  it("a launch has its quick retries once: after its first frame a failed mint waits 1 s", async () => {
    const { page, ws } = await live();
    page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
    ws.get(failed());
    await tick(999);
    expect(page.mint).toHaveBeenCalledTimes(1);
    await tick(1);
    expect(page.mint).toHaveBeenCalledTimes(2);
  });

  it("an in-place re-attach whose restart_ice is refused backs off, and keeps its connections", async () => {
    const { page, ws, video } = await live();
    video.lose();
    await tick();
    ws.end(4500);
    await tick();
    for (let t = 0; t < 10_000; t += 10) {
      if (page.ws().readyState === 0) await refuse(page.ws(), 4500);
      await tick(10);
    }
    expect(page.mint.mock.calls.length).toBeLessThanOrEqual(4); // at 0, 1, 3, 7 s
    for (let t = 0; t < 8_000 && page.ws().readyState !== 0; t += 10) await tick(10);
    page.ws().open();
    await negotiate(page.ws());
    video.up();
    video.stream();
    await tick(E);
    expect(page.seen.reseats).toBe(0);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.episode.running).toBe(false);
  });

  it("a quiet re-attach dropped at once, media flowing, backs off up to the cap on losses", async () => {
    const { page, ws } = await live();
    ws.end(1006);
    const from = performance.now();
    while (page.seen.failed.mock.calls.length === 0 && performance.now() - from < 200_000) {
      if (page.ws().readyState === 0) await refuse(page.ws(), 1006);
      await tick(10);
    }
    expect(page.mint).toHaveBeenCalledTimes(12);
    expect(performance.now() - from).toBeGreaterThan(100_000);
  });

  it("a re-attach dropped every 55 s reaches the longest back-off", async () => {
    const { page, ws } = await live();
    ws.end(1006);
    const waits: number[] = [];
    for (let i = 0; i < 6; i++) {
      const from = performance.now();
      while (page.ws().readyState !== 0) await tick(10);
      waits.push(Math.round((performance.now() - from) / 1_000));
      page.ws().open();
      await tick(55_000);
      page.ws().end(1006);
      await tick();
    }
    expect(waits).toEqual([0, 1, 2, 4, 8, 16]);
  });

  it.each(["the mints fail", "the mints fail, then a quiet re-attach"])(
    "an outage that is over does not slow the next attach (%s)",
    async (how) => {
      const { page, ws, video } = await live();
      page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
      ws.end(1006);
      if (!how.includes("quiet")) video.lose();
      await tick(40_000);
      page.mint.mockImplementation(async () => ({ signaling: { url: "wss://cp.test/v1/signal", token: "back" } }));
      while (page.ws().readyState !== 0) await tick(10);
      if (how.includes("quiet")) {
        page.ws().open();
        await tick(5_000);
        video.ice("failed");
        await tick();
      }
      const mints = page.mint.mock.calls.length;
      await refuse(page.ws(), 4500);
      await tick(1_000);
      expect(page.mint).toHaveBeenCalledTimes(mints + 1);
    },
  );

  it.each([0, 3])("#128: twelve sockets that each worked and dropped are the last (after %i refused attaches)", async (refused) => {
    const { page, ws } = await live();
    if (refused > 0) {
      ws.get(failed());
      await tick();
      await hostAway(page, 4500, 3_100);
      expect(page.mint).toHaveBeenCalledTimes(refused + 1);
    }
    page.mint.mockClear();
    page.ws().end(1006);
    for (let i = 1; i <= 12; i++) {
      await tick();
      expect(page.mint).toHaveBeenCalledTimes(i); // at once: the last attach worked
      expect(page.seen.failed).not.toHaveBeenCalled();
      page.ws().open();
      await tick();
      page.ws().get({ type: "ice", pc: "video", candidate: { candidate: "candidate:1" } });
      page.ws().end(1006);
    }
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(12);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    expect(page.runtime().getSnapshot().recovery?.message).toContain("Signalling kept dropping");
  });
});

describe("the whole network goes (C12b, C14)", () => {
  /** The path and the control plane are cut together. */
  async function cut() {
    const { page, video, ws } = await live();
    const from = performance.now();
    page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
    video.cut();
    ws.end(1006);
    return { page, at: () => performance.now() - from };
  }

  it("E counts from the first sign of the loss, not from the cut", async () => {
    const { page, at } = await cut();
    while (!page.episode.running) await tick(10);
    const seen = at();
    expect(seen).toBeGreaterThan(2_000);
    expect(seen).toBeLessThanOrEqual(4_000);
    while (page.seen.failed.mock.calls.length === 0) await tick(10);
    expect(at() - seen).toBeGreaterThanOrEqual(E - 10);
    expect(at() - seen).toBeLessThanOrEqual(E + 10);
  });

  it("a network back 6 s before E still recovers, on a last try 5 s before it", async () => {
    const { page } = await cut();
    while (!page.episode.running) await tick(10);
    await tick(E - 6_000);
    const mints = page.mint.mock.calls.length;
    page.mint.mockImplementation(async () => ({ signaling: { url: "wss://cp.test/v1/signal", token: "back" } }));
    await tick(6_000 - FINAL_TRY_MS + 10);
    expect(page.mint).toHaveBeenCalledTimes(mints + 1);
    const [video] = await connect(page.ws());
    video.stream();
    await tick(E);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.episode.running).toBe(false);
  });
});

describe("what counts as silence (C13, C15)", () => {
  it("input replies the stats do not count keep a rebuild whose screen is static", async () => {
    const { page, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    video2.countsReplies = false;
    video2.replying = true;
    await tick(E);
    expect(page.seen.reseats).toBe(1);
    expect(page.episode.running).toBe(false);
  });

  it("a reply after the last poll before R keeps the rebuild", async () => {
    const { page, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    await tick(R - 1);
    video2.replying = true;
    video2.channel!.reply();
    await tick(2_000);
    expect(page.seen.reseats).toBe(1);
  });

  it("RTP after the last poll before R is seen before R is acted on", async () => {
    const { page, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    await tick(R - 100);
    video2.rtp(true);
    await tick(5_000);
    expect(page.seen.reseats).toBe(1);
    expect(page.episode.running).toBe(false);
  });

  it("I3: and so is RTP after the last poll before the last attempt", async () => {
    const { page, video } = await live();
    video.lose();
    await tick(14_900);
    video.rtp(true);
    await tick(5_000);
    expect(page.mint).not.toHaveBeenCalled();
    expect(page.episode.running).toBe(false);
  });

  it("polling held up since long before R does not hide media", async () => {
    const { page, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    await tick(2_000);
    video2.statsGate = new Promise(() => {}); // the poll chain stands still
    await tick(5_000);
    video2.rtp(true);
    await tick(R - 7_100);
    video2.statsGate = null;
    await tick(5_000);
    expect(page.seen.reseats).toBe(1);
    expect(page.episode.running).toBe(false);
  });

  it("a cut that follows a static screen is still found, with ICE up and no report", async () => {
    const { page, ws, video } = await live();
    video.rtp(false); // static: the input still answers
    await tick(40_000);
    expect(ws.of("restart_ice").length).toBeLessThanOrEqual(1);
    expect(page.episode.running).toBe(false);
    expect(page.mint).not.toHaveBeenCalled();
    video.cut();
    await tick(5_000);
    expect(page.episode.running).toBe(true);
    await tick(16_000);
    expect(page.mint).toHaveBeenCalledTimes(1);
  });

  it("C15b, #1789: a request of the replacement's ladder is not pending once media has ended it", async () => {
    const { page, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    await tick(8_000);
    expect(ws2.of("restart_ice").at(-1)).toEqual({ type: "restart_ice", pc: "video" });
    video2.stream(); // before that request's offer
    await tick(2_000);
    expect(page.episode.running).toBe(false);
    video2.conn("failed");
    await tick();
    expect(page.seen.reseats).toBe(1);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
  });

  it("C15, #1789: a request the client makes after that is pending", async () => {
    const { page, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    video2.stream();
    await tick(2_000);
    video2.cut();
    video2.ice("disconnected");
    await tick();
    video2.iceConnectionState = "connected";
    video2.conn("failed");
    await tick();
    expect(page.seen.reseats).toBe(2);
  });
});

describe("what the old socket had queued (C6)", () => {
  /** An offer blocked at `gate`, then the socket replaced, then the gate released. */
  async function replacedBehind(gate: "gate" | "localGate") {
    const { page, ws, video } = await live();
    let release!: () => void;
    video[gate] = new Promise((r) => (release = r));
    ws.sent = [];
    const [local, candidates] = [video.local.length, video.candidates.length];
    ws.get({ type: "offer", pc: "video", offer_seq: 9, sdp: "V9" });
    ws.get({ type: "ice", pc: "video", candidate: { candidate: "old" } });
    await tick();
    ws.end(1006);
    await tick();
    page.ws().open();
    release();
    await tick();
    return { ws, video, local, candidates };
  }

  it("an offer already being applied goes no further", async () => {
    const { ws, video, local } = await replacedBehind("gate");
    expect(video.local).toHaveLength(local);
    expect(ws.of("answer")).toEqual([]);
  });

  it.each(["gate", "localGate"] as const)("a candidate queued behind it is dropped (%s)", async (gate) => {
    const { video, candidates } = await replacedBehind(gate);
    expect(video.candidates).toHaveLength(candidates);
  });
});

// The web client's own rule beside C14b, which names a mint's `409` and `bye`.
describe("the page reads a terminal state", () => {
  const ENDED = { phase: "failed", message: "The session has ended." };
  const away = () => new ApiError(503, "agent_not_connected", "the host agent is reconnecting");
  type Page = ReturnType<typeof startPage>;

  /** Nothing is asked for from now on, and the notice is the session's end. */
  async function staysStopped(page: Page) {
    const [mints, sockets, reseats] = [page.mint.mock.calls.length, Ws.all.length, page.seen.reseats];
    await tick(2 * E);
    expect(page.mint).toHaveBeenCalledTimes(mints);
    expect(Ws.all).toHaveLength(sockets);
    expect(page.seen.reseats).toBe(reseats);
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.runtime().getSnapshot().recovery).toMatchObject(ENDED);
  }

  it.each([
    ["a re-attach", (s: Awaited<ReturnType<typeof live>>) => s.ws.end(1006)],
    ["a rebuild", (s: Awaited<ReturnType<typeof live>>) => s.ws.get(failed())],
  ])("while %s waits out its back-off: no mint follows", async (_name, lose) => {
    const s = await live();
    s.page.mint.mockRejectedValue(away());
    lose(s);
    await tick(4_000); // mints at 0, 1 and 3 s, and the next is due at 7 s
    expect(s.page.mint).toHaveBeenCalledTimes(3);
    s.page.runtime().noteSessionEnded();
    await staysStopped(s.page);
  });

  it.each([
    ["granted", null],
    ["refused 503", away()],
    ["refused 409", new ApiError(409, "session_not_reconnectable", "session has ended")],
  ])("while a rebuild's mint is in flight, then %s: it is not acted on", async (_name, refusal) => {
    const { page, ws } = await live();
    let settle!: () => void;
    page.mint.mockReturnValueOnce(
      new Promise((resolve, reject) => {
        settle = () => (refusal ? reject(refusal) : resolve({ signaling: { url: "wss://cp.test/v1/signal", token: "late" } }));
      }),
    );
    ws.get(failed());
    await tick();
    page.runtime().noteSessionEnded();
    page.seen.poll.mockClear();
    settle();
    await staysStopped(page);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(page.seen.poll).not.toHaveBeenCalled();
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
  });

  it("while a re-attach's handshake is under way: it is abandoned", async () => {
    const { page, ws } = await live();
    ws.end(1006);
    await tick();
    const attach = page.ws();
    expect(attach.readyState).toBe(0);
    page.runtime().noteSessionEnded();
    expect(attach.readyState).toBe(Ws.CLOSED);
    await staysStopped(page);
  });

  it("while a rebuild's handshake is under way: it is abandoned, and every connection closes", async () => {
    const { page, ws2 } = await rebuilding();
    page.runtime().noteSessionEnded();
    expect(ws2.readyState).toBe(Ws.CLOSED);
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
    await staysStopped(page);
  });

  it("while an attached rebuild has no media yet: C15 does not rebuild again", async () => {
    const { page, ws2 } = await rebuilding();
    await connect(ws2);
    page.runtime().noteSessionEnded();
    await staysStopped(page);
  });

  it("between the mint and the re-seat: the next runtime attaches nothing", async () => {
    const { page, ws } = await live();
    page.commit.hold = true;
    ws.get(failed());
    await tick();
    page.runtime().noteSessionEnded();
    page.commit.run!();
    page.runtime().noteSessionEnded(); // the page tells each runtime it builds
    await staysStopped(page);
    expect(Ws.all).toHaveLength(1);
  });

  it("with the stream up: a later loss is not recovered, and leaving still says bye", async () => {
    const { page, ws, video } = await live();
    page.runtime().noteSessionEnded();
    video.lose();
    video.ice("failed");
    await staysStopped(page);
    page.runtime().destroy();
    expect(ws.of("bye")).toHaveLength(1);
  });

  it.each([
    ["a takeover", (s: Awaited<ReturnType<typeof live>>) => s.ws.takeOver(), { phase: "superseded" }],
    ["a DTLS failure", (s: Awaited<ReturnType<typeof live>>) => s.video.conn("failed"), { phase: "failed", failureKind: "dtls" }],
  ])("after %s: its notice stands", async (_name, end, notice) => {
    const s = await live();
    end(s);
    await tick();
    s.page.runtime().noteSessionEnded();
    expect(s.page.runtime().getSnapshot().recovery).toMatchObject(notice);
  });
});

describe("leaving the page", () => {
  /** SessionPage's unmount: the runtime, then the episode. */
  const leave = (page: ReturnType<typeof startPage>) => {
    page.runtime().destroy();
    page.episode.dispose();
  };
  const everythingClosed = () =>
    Pc.all.every((pc) => pc.closed) && Ws.all.every((ws) => ws.readyState === Ws.CLOSED);

  it("L4: with the mint pending, says bye once on the retired socket and closes everything", async () => {
    const { page, ws } = await live();
    page.mint.mockReturnValueOnce(new Promise(() => {}));
    ws.get(failed());
    await tick();
    leave(page);
    expect(ws.of("bye")).toHaveLength(1);
    expect(everythingClosed()).toBe(true);
    await tick(E);
    expect(page.seen.failed).not.toHaveBeenCalled();
  });

  it("L4: with the handshake under way, the same", async () => {
    const { page, ws, ws2 } = await rebuilding();
    leave(page);
    expect(ws.of("bye")).toHaveLength(1);
    expect(ws2.sent).toEqual([]);
    expect(everythingClosed()).toBe(true);
  });

  it("L4: with a re-seat not committed yet, the same", async () => {
    const { page, ws } = await live();
    page.commit.hold = true;
    ws.get(failed());
    await tick();
    leave(page);
    expect(ws.of("bye")).toHaveLength(1);
    expect(everythingClosed()).toBe(true);
  });

  it("L4: once the rebuild attached, bye goes on its own socket only", async () => {
    const { page, ws, ws2 } = await rebuilding();
    await connect(ws2);
    leave(page);
    expect(ws.of("bye")).toEqual([]);
    expect(ws2.of("bye")).toHaveLength(1);
    expect(everythingClosed()).toBe(true);
  });

  it("L4: after a failure that never attached, the host is still told", async () => {
    const { page, ws } = await live();
    page.mint.mockRejectedValue(new TypeError("Failed to fetch"));
    ws.get(failed());
    await tick(E);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    leave(page);
    expect(ws.of("bye")).toHaveLength(1);
  });

  it("C11b: a session another client took is not ended by leaving", async () => {
    const { page, ws, ws2 } = await rebuilding();
    ws2.end(4410);
    leave(page);
    expect(ws.of("bye")).toEqual([]);
  });
});

describe("a frame the relay refused: close 1003 (#1879)", () => {
  const REFUSED = { phase: "failed", failureKind: "refused", message: expect.stringContaining("The server refused a message") };

  it("ends a launch after one attempt, with nothing left to fire", async () => {
    const page = startPage();
    page.ws().open();
    await negotiate(page.ws());
    page.ws().end(1003);
    await tick();
    expect(vi.getTimerCount()).toBe(0);
    await tick(E);
    expect(Ws.all).toHaveLength(1);
    expect(page.mint).not.toHaveBeenCalled();
    expect(page.episode.running).toBe(false);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    expect(page.runtime().getSnapshot().recovery).toMatchObject(REFUSED);
  });

  it("ends an in-place re-attach too, with nothing left to fire", async () => {
    const page = startPage();
    page.ws().open();
    await negotiate(page.ws());
    Pc.all[0].up(); // no input channel, so no telemetry timers
    page.ws().end(1006);
    await tick();
    page.ws().open();
    await tick();
    expect(vi.getTimerCount()).toBeGreaterThan(0); // the stable-signaling reset
    page.ws().end(1003);
    await tick();
    expect(vi.getTimerCount()).toBe(0);
    await tick(E);
    expect(Ws.all).toHaveLength(2);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(page.runtime().getSnapshot().recovery).toMatchObject(REFUSED);
  });

  it("ends a rebuild once the host has sent it a frame", async () => {
    const { page, video, ws2 } = await rebuilding();
    ws2.open();
    await negotiate(ws2);
    ws2.end(1003);
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(page.seen.reseats).toBe(1);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    expect(video.closed).toBe(true);
    expect(page.runtime().getSnapshot().recovery).toMatchObject(REFUSED);
  });

  it("C17c: before that frame it is a failed attach, retried like any other close", async () => {
    const { page, ws2 } = await rebuilding();
    ws2.open();
    ws2.end(1003);
    await tick(1_000);
    expect(page.ws()).not.toBe(ws2);
    expect(page.mint).toHaveBeenCalledTimes(2);
    expect(page.seen.failed).not.toHaveBeenCalled();
  });

  it("1006 at the same point of a launch still retries", async () => {
    const page = startPage();
    page.ws().open();
    await negotiate(page.ws());
    page.ws().end(1006);
    await tick(1_000);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(Ws.all).toHaveLength(2);
    expect(page.seen.failed).not.toHaveBeenCalled();
  });
});
