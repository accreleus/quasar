// Amendment 111, the client's side (protocol/signaling-transport-failed.md §2.3), on the real
// runtime, QuasarSession and RecoveryEpisode. Only the browser objects and the page are fakes:
// the page re-seats on `onReplacementSignaling` as SessionPage does. Each test names its rows.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError } from "../../api/client";
import {
  DETECTION_BOUND_MS as D,
  EPISODE_DEADLINE_MS as E,
  REBUILD_BUDGET_MS as R,
  RecoveryEpisode,
} from "../../webrtc/recoveryEpisode";
import { createSessionRuntime, type SessionRuntime, type SessionRuntimeDeps } from "./sessionRuntime";

type Frame = Record<string, unknown> & { type: string; pc?: string };

class Pc {
  static all: Pc[] = [];
  iceConnectionState = "new";
  connectionState = "new";
  ontrack: ((e: unknown) => void) | null = null;
  ondatachannel: ((e: unknown) => void) | null = null;
  onicecandidate: ((e: unknown) => void) | null = null;
  oniceconnectionstatechange: (() => void) | null = null;
  onconnectionstatechange: (() => void) | null = null;
  closed = false;
  remote: string[] = [];
  /** What each getStats() adds: RTP bytes, input-channel messages. */
  rtp = 0;
  replies = 0;
  private bytes = 0;
  private messages = 0;
  gate: Promise<void> | null = null;
  refuse = false;
  constructor() {
    Pc.all.push(this);
  }
  async setRemoteDescription(d: { sdp: string }) {
    this.remote.push(d.sdp);
    if (this.gate) await this.gate;
    if (this.refuse) throw new Error("bad sdp");
  }
  async createAnswer() {
    return { type: "answer", sdp: `answer to ${this.remote.at(-1)}` };
  }
  async setLocalDescription() {}
  async addIceCandidate() {}
  getTransceivers() {
    return [];
  }
  getReceivers() {
    return [];
  }
  async getStats() {
    this.bytes += this.rtp;
    this.messages += this.replies;
    return new Map<string, unknown>([
      ["in", { type: "inbound-rtp", bytesReceived: this.bytes }],
      ["dc", { type: "data-channel", messagesReceived: this.messages }],
    ]);
  }
  close() {
    this.closed = true;
  }
  ice(s: string) {
    this.iceConnectionState = s;
    this.oniceconnectionstatechange?.();
  }
  conn(s: string) {
    this.connectionState = s;
    this.onconnectionstatechange?.();
  }
  /** ICE and DTLS up. */
  up() {
    this.ice("connected");
    this.conn("connected");
  }
}

class Ws {
  static OPEN = 1;
  static CLOSED = 3;
  static all: Ws[] = [];
  readyState = 0;
  sent: Frame[] = [];
  onopen: (() => void) | null = null;
  onclose: ((e: { code: number }) => void) | null = null;
  onerror: (() => void) | null = null;
  onmessage: ((e: MessageEvent<string>) => void) | null = null;
  constructor(readonly url: string) {
    Ws.all.push(this);
  }
  send(data: string) {
    this.sent.push(JSON.parse(data) as Frame);
  }
  close() {
    this.readyState = Ws.CLOSED;
  }
  open() {
    this.readyState = Ws.OPEN;
    this.onopen?.();
  }
  /** The control plane closes it. */
  end(code: number) {
    this.readyState = Ws.CLOSED;
    this.onclose?.({ code });
  }
  get(frame: Frame) {
    this.onmessage?.({ data: JSON.stringify(frame) } as MessageEvent<string>);
  }
  of(type: string) {
    return this.sent.filter((m) => m.type === type);
  }
}

const tick = (ms = 0) => vi.advanceTimersByTimeAsync(ms);
const failed = (pc = "video", reason = "ice_failed"): Frame => ({ type: "transport_failed", pc, reason });
const TAKEN_OVER: Frame = { type: "error", code: "taken_over", message: "x" };
const RATE_LIMITED: Frame = { type: "error", pc: "video", code: "takeover_rate_limited", message: "x" };

function startPage() {
  const episode = new RecoveryEpisode();
  let n = 0;
  const mint = vi.fn(async (): Promise<unknown> => ({
    signaling: { url: "wss://cp.test/v1/signal", token: `t${++n}` },
  }));
  const seen = { takenOver: vi.fn(), failed: vi.fn(), poll: vi.fn(), reseats: 0 };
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
        createTelemetry: () => ({
          onUpdate() {},
          start() {},
          stop() {},
          setDecodeFailed() {},
          clockOffsetMs: () => null,
        }),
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
  seat({ url: "wss://cp.test/v1/signal", token: "launch", replacement: false });
  return {
    episode,
    mint,
    seen,
    commit,
    video,
    ws: () => Ws.all.at(-1)!,
    runtime: () => runtime,
    input: () => sendInput!({ type: "key" }),
    refuseMint: () =>
      mint.mockRejectedValue(new ApiError(409, "session_not_reconnectable", "session has ended")),
  };
}

let seq = 0;
/** Open `ws`, negotiate both connections on it and bring them up. Returns video, audio. */
async function connect(ws: Ws): Promise<[Pc, Pc]> {
  ws.open();
  await negotiate(ws);
  const [video, audio] = Pc.all.slice(-2);
  video.up();
  audio.up();
  return [video, audio];
}
async function negotiate(ws: Ws) {
  ws.get({ type: "offer", pc: "video", offer_seq: ++seq, sdp: "V" });
  ws.get({ type: "offer", pc: "audio", offer_seq: ++seq, sdp: "A" });
  await tick();
}

/** A page streaming on its launch connections. */
async function live() {
  const page = startPage();
  const ws = page.ws();
  const [video, audio] = await connect(ws);
  return { page, ws, video, audio };
}

/** Live, then the video report, then the rebuild's handshake under way. */
async function rebuilding() {
  const s = await live();
  s.ws.get(failed());
  await tick();
  return { ...s, ws2: s.page.ws() };
}

const g = globalThis as unknown as Record<string, unknown>;
const real = { pc: g.RTCPeerConnection, ws: g.WebSocket };
beforeEach(() => {
  vi.useFakeTimers();
  Pc.all = [];
  Ws.all = [];
  seq = 0;
  g.RTCPeerConnection = Pc;
  g.WebSocket = Ws;
});
afterEach(() => {
  g.RTCPeerConnection = real.pc;
  g.WebSocket = real.ws;
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("answers name their offer (C1, C2, C2b)", () => {
  it("C2: an answer echoes offer_seq and declares transport_failed, on both connections", async () => {
    const { ws } = await live();
    expect(ws.of("answer")).toEqual([
      { type: "answer", pc: "video", offer_seq: 1, accepts: ["transport_failed"], sdp: "answer to V" },
      { type: "answer", pc: "audio", offer_seq: 2, accepts: ["transport_failed"], sdp: "answer to A" },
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
    video.ice("disconnected");
    await tick();
    expect(ws.of("restart_ice")).toEqual([{ type: "restart_ice", pc: "video" }]);
  });

  it("C4: an attempt that falls due while answering is spent, not sent", async () => {
    const { ws, video } = await live();
    video.gate = new Promise(() => {});
    ws.get({ type: "offer", pc: "video", offer_seq: 9, sdp: "V9" });
    video.ice("disconnected");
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
    video.ice("disconnected");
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
    video.ice("disconnected");
    await tick(D - 1);
    expect(page.episode.replacing).toBe(false);
    await tick(1);
    expect(page.episode.replacing).toBe(true);
  });

  it("C6: the old socket's request ends with it, and one restart_ice goes to the new socket", async () => {
    const { page, ws, video } = await live();
    video.ice("disconnected");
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
    expect(ws2.of("answer")).toHaveLength(2);
    expect(audio.closed).toBe(true);
    expect(video.closed).toBe(false);

    video2.rtp = 1_000;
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
    Pc.all.at(-2)!.rtp = 1;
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
    expect(video.remote).toEqual(["V"]);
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
    expect(ws2.of("answer")).toHaveLength(2);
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
    Pc.all.at(-2)!.rtp = 1;
    await tick(5_000);
    expect(page.mint).toHaveBeenCalledTimes(1);
  });
});

describe("an audio report (C8, C9, C13)", () => {
  /** Live with the input channel open and input just sent. */
  async function playing() {
    const s = await live();
    s.video.ondatachannel?.({ channel: { label: "input", readyState: "open", send() {}, bufferedAmount: 0 } });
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
    video.ice("disconnected");
    await tick();
    expect(ws.of("restart_ice")).toHaveLength(1);
    ws.get({ type: "offer", pc: "video", offer_seq: 9, sdp: "V9" });
    video.rtp = 1_000;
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

  it.each(["rtp", "replies"] as const)("C13: %s on the video connection ends it", async (media) => {
    const { page, video } = await live();
    video.ice("disconnected");
    await tick(2_000);
    expect(page.episode.running).toBe(true);
    video[media] = 1;
    await tick(1_000);
    expect(page.episode.running).toBe(false);
    await tick(E);
    expect(page.mint).not.toHaveBeenCalled();
  });

  it("C13: neither audio media nor ICE coming back ends it", async () => {
    const { page, video, audio } = await live();
    video.ice("disconnected");
    audio.rtp = 1_000;
    video.ice("connected");
    await tick(D - 1);
    expect(page.episode.running).toBe(true);
    expect(page.mint).not.toHaveBeenCalled();
    await tick(1);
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
    const { page, ws, video } = await live();
    let answer!: (v: unknown) => void;
    page.mint.mockReturnValueOnce(new Promise((r) => (answer = r)));
    ws.get(failed());
    await tick(E);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
    expect(video.closed).toBe(true);
    answer({ signaling: { url: "wss://cp.test/v1/signal", token: "late" } });
    await tick(1_000);
    expect(Ws.all).toHaveLength(1);
  });

  it("C14: a handshake still under way at E is abandoned with its connections", async () => {
    const { page, ws } = await live();
    ws.get(failed());
    await tick(E - 1);
    expect(page.episode.replacing).toBe(true);
    const attach = page.ws();
    await tick(1);
    expect(attach.readyState).toBe(Ws.CLOSED);
    expect(attach.sent).toEqual([]);
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
  });

  it("C14: a re-seat the page commits after E attaches nothing and shows the failure", async () => {
    const { page, ws } = await live();
    page.commit.hold = true;
    ws.get(failed());
    await tick(E);
    page.commit.run!();
    expect(Ws.all).toHaveLength(1);
    expect(page.runtime().getSnapshot().recovery?.phase).toBe("failed");
  });
});

describe("the session ended at the host (C14b)", () => {
  it("a mint refused with 409 ends the recovery: no retry, and the page asks why", async () => {
    const { page, ws, video } = await live();
    page.refuseMint();
    ws.get(failed());
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(video.closed).toBe(true);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
  });

  it("bye on the retired socket ends the rebuild without a failure", async () => {
    const { page, ws, ws2 } = await rebuilding();
    ws.get({ type: "bye" });
    await tick(E);
    expect(page.seen.poll).toHaveBeenCalled();
    expect(page.seen.failed).not.toHaveBeenCalled();
    expect(page.mint).toHaveBeenCalledTimes(1);
    expect(ws2.readyState).toBe(Ws.CLOSED);
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
  });

  it("bye on the current socket ends an episode without a failure", async () => {
    const { page, ws, video } = await live();
    video.ice("disconnected");
    await tick();
    ws.get({ type: "bye" });
    ws.end(1000);
    video.ice("failed");
    await tick(E);
    expect(page.mint).not.toHaveBeenCalled();
    expect(page.seen.failed).not.toHaveBeenCalled();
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
    page.refuseMint();
    page.ws().end(4404);
    await tick(E);
    expect(page.mint).toHaveBeenCalledTimes(2);
    expect(page.seen.failed).toHaveBeenCalledTimes(1);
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
    // 0 s at C17; 8 s spent on the outstanding request; 16 s after its lapse (C4l).
    expect(ws2.of("restart_ice").filter((m) => m.pc === "video")).toHaveLength(2);
    expect(page.seen.reseats).toBe(1);
    await tick(1);
    expect(page.seen.reseats).toBe(2);
  });

  it("C17: once the replacement has shown media, a new path loss rebuilds at once", async () => {
    const { page, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    video2.rtp = 1;
    await tick(1_000);
    video2.rtp = 0;
    video2.ice("disconnected");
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
    ["taken_over", (ws: Ws) => ws.get(TAKEN_OVER)],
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
    ["taken_over on the retired socket", (ws: Ws, _ws2: Ws) => ws.get(TAKEN_OVER)],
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
    ws2.get(TAKEN_OVER);
    await over(page);
    expect(video.closed).toBe(true);
  });

  it("C14d: taken_over on the retired socket after C17, before any answer, closes everything silently", async () => {
    const { page, ws, ws2 } = await rebuilding();
    ws2.open();
    const sent = ws2.sent.length;
    ws.get(TAKEN_OVER);
    await over(page);
    expect(ws2.sent).toHaveLength(sent);
    expect(ws2.readyState).toBe(Ws.CLOSED);
    expect(Pc.all.every((pc) => pc.closed)).toBe(true);
  });

  it("C14d: a stale taken_over is dropped once the rebuild answered", async () => {
    const { page, ws, ws2 } = await rebuilding();
    const [video2] = await connect(ws2);
    ws.get(TAKEN_OVER);
    video2.rtp = 1;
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
    ws.get(TAKEN_OVER);
    await over(page);
  });

  it("C14d: a refusal of the rebuild's last video answer revives a dropped taken_over", async () => {
    const { page, ws, ws2 } = await rebuilding();
    await connect(ws2);
    ws.get(TAKEN_OVER);
    ws2.get({ ...RATE_LIMITED, code: "takeover_abandoned" });
    ws2.get({ ...RATE_LIMITED, pc: "audio" });
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    ws2.get(RATE_LIMITED);
    await over(page);
  });

  it("C14d, C11b: with two rebuilds, both answers must be refused, each on its own socket", async () => {
    const { page, ws, ws2 } = await rebuilding();
    await connect(ws2);
    ws.get(TAKEN_OVER); // stale: rebuild 1 answered
    ws2.get(failed()); // rebuild 2 retires ws2
    await tick();
    const ws3 = page.ws();
    await connect(ws3);
    ws3.get(RATE_LIMITED);
    expect(page.seen.takenOver).not.toHaveBeenCalled();
    ws2.get(RATE_LIMITED); // late, on the retired socket it answers for
    await over(page);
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
    Pc.all[0].ice("disconnected");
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

  it.each([4500, 4404, 4401])("a launch closed %i before it connected is re-seated with no recovery deadline", async (code) => {
    const page = startPage();
    page.ws().open();
    page.ws().end(code);
    await tick();
    expect(page.seen.reseats).toBe(1);
    page.ws().open();
    await tick(2 * E);
    expect(page.seen.reseats).toBe(1);
    expect(page.seen.failed).not.toHaveBeenCalled();
  });
});

describe("leaving the page", () => {
  it("L4: closes the retired connection and says bye on what is still open", async () => {
    const { page, ws, video } = await live();
    page.mint.mockReturnValueOnce(new Promise(() => {}));
    ws.get(failed());
    await tick();
    page.runtime().destroy();
    expect(ws.of("bye")).toHaveLength(1);
    expect(ws.readyState).toBe(Ws.CLOSED);
    expect(video.closed).toBe(true);
    await tick(E);
    expect(page.seen.failed).not.toHaveBeenCalled();
  });
});
