import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  BYE_FLUSH_MS,
  CONNECT_DEADLINE_MS,
  HANDSHAKE_DEADLINE_MS,
  KEYFRAME_SPACING_MS,
  REMINT_MIN_INTERVAL_MS,
  TOKEN_REFRESH_AGE_MS,
  WebTransportMedia,
} from "./webTransportMedia";
import type { InputMsg } from "../input/inputSender";
import type { Presenter } from "./presenter";
import { TransportError, type MediaSink, type MediaTransport, type TransportEnd } from "./transport";
import {
  createWebTransportRuntime as createRuntime,
  MEDIA_SILENCE_MS,
  nextDisplayEpochMs,
  REORDER_WINDOW_S,
  type WebTransportRuntimeConfig,
  type WebTransportRuntimeDeps,
} from "../pages/app/webTransportRuntime";
import type { BenchDeps } from "../bench/benchController";
import { ApiError } from "../api/client";
import { getSession, mintTransportToken } from "../api/library";
import {
  avcC,
  b64,
  bytes,
  COORDS,
  FakeAgent,
  FakeChunk,
  FakeDecoder,
  flush,
  helloAck,
  packetize,
  repairOf,
  type FakeFrame,
} from "./testSupport";
import { parseVideoDatagram } from "./framing";
import { FEC_HOLD_MS, RTT_SLACK_MS } from "./reassembly";
import { oldSharpenPreference } from "./transportSwitch";

/** Every runtime a test builds: one left running ticks after the test's `document` is gone. */
const live: ReturnType<typeof createRuntime>[] = [];
const createWebTransportRuntime: typeof createRuntime = (cfg) => {
  const rt = createRuntime(cfg);
  live.push(rt);
  return rt;
};

beforeEach(() => {
  vi.stubGlobal("EncodedVideoChunk", FakeChunk);
});
afterEach(() => {
  for (const rt of live.splice(0)) rt.destroy();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

vi.mock("../api/library", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../api/library")>()),
  mintTransportToken: vi.fn(),
  getSession: vi.fn(),
}));

const NO_SINK: MediaSink = { config: () => {}, unit: () => {}, pyrowave: () => {}, end: () => {} };

function transport(agent: FakeAgent, extra: Partial<ConstructorParameters<typeof WebTransportMedia>[0]> = {}) {
  return new WebTransportMedia({
    sessionId: "s1",
    coords: COORDS,
    mintToken: async () => ({ ...COORDS, token: "tok-2" }),
    createWebTransport: agent.create,
    sleep: async () => {},
    ...extra,
  });
}

// ── The transport ───────────────────────────────────────────────────────────

describe("WebTransportMedia connect", () => {
  it("passes every certificate hash, base64-decoded, and sends the contract's hello", async () => {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const second = { algorithm: "sha-256" as const, value: b64(Uint8Array.from([9, 9])) };
    await transport(agent, { coords: { ...COORDS, cert_hashes: [...COORDS.cert_hashes, second] } }).connect(NO_SINK);
    expect(agent.last.options.serverCertificateHashes!.map((h) => Array.from(h.value as Uint8Array))).toEqual([
      [1, 2, 3, 4],
      [9, 9],
    ]);
    expect(agent.sent("hello")[0]).toEqual({
      type: "hello",
      wt_proto: 1,
      token: "tok-1",
      session_id: "s1",
      client: "browser",
      fec: ["xor"],
      // §Audio redundancy: the client takes channel 0x06, so the agent repeats the packet before.
      audio_red: true,
    });
  });

  it("sends no certificate hashes for an edge URL", async () => {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    await transport(agent, { coords: { ...COORDS, cert_hashes: [] } }).connect(NO_SINK);
    expect(agent.last.options).toEqual({});
  });

  it("retries session_not_ready with the same token and mints once on auth_failed", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ type: "error", code: "session_not_ready" }], [{ type: "error", code: "auth_failed" }], [helloAck(0, avcC())]];
    const mint = vi.fn(async () => ({ ...COORDS, token: "tok-2" }));
    await transport(agent, { mintToken: mint }).connect(NO_SINK);
    expect(agent.sent("hello").map((h) => h.token)).toEqual(["tok-1", "tok-1", "tok-2"]);
    expect(mint).toHaveBeenCalledTimes(1);
  });

  it("gives up after a second auth_failed", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ type: "error", code: "auth_failed" }]];
    await expect(transport(agent).connect(NO_SINK)).rejects.toMatchObject({ code: "auth_failed" });
  });

  it("retries a connection torn down before its answer could be read", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ type: "teardown" }], [helloAck(0, avcC())]];
    await transport(agent).connect(NO_SINK);
    expect(agent.sent("hello").map((h) => h.token)).toEqual(["tok-1", "tok-1"]);
  });

  it.each([
    [4404, "session_ended"],
    [4400, "internal"],
    [4410, "taken_over"],
  ])("ends at once on close %i during connect (%s)", async (code, refusal) => {
    const agent = new FakeAgent();
    agent.replies = [[{ type: "close", code }]];
    await expect(transport(agent).connect(NO_SINK)).rejects.toMatchObject({ code: refusal });
    expect(agent.sent("hello")).toHaveLength(1);
  });

  it("re-mints once on close 4401 during connect", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ type: "close", code: 4401 }], [helloAck(0, avcC())]];
    const mint = vi.fn(async () => ({ ...COORDS, token: "tok-2" }));
    await transport(agent, { mintToken: mint }).connect(NO_SINK);
    expect(agent.sent("hello").map((h) => h.token)).toEqual(["tok-1", "tok-2"]);
  });

  it("does not retry a failed handshake or certificate", async () => {
    const agent = new FakeAgent();
    agent.refuseHandshake = true;
    await expect(transport(agent).connect(NO_SINK)).rejects.toMatchObject({ code: "connect_failed" });
    expect(agent.conns).toHaveLength(1);
  });

  it("stops retrying at the connect deadline", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ type: "error", code: "session_not_ready" }]];
    let now = 0;
    const t = transport(agent, { sleep: async (ms) => void (now += ms * 40), now: () => now, mintToken: async () => COORDS });
    await expect(t.connect(NO_SINK)).rejects.toMatchObject({ code: "connect_timeout" });
    expect(now).toBeGreaterThanOrEqual(CONNECT_DEADLINE_MS);
  });

  it("closes the connection on every early return, and a stale one never feeds the sink", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ type: "error", code: "session_not_ready" }], [{ type: "teardown" }], [helloAck(0, avcC())]];
    agent.closeEndsDatagrams = false;
    const units: number[] = [];
    await transport(agent).connect({ ...NO_SINK, unit: (u) => units.push(u.frameSeq) });
    expect(agent.conns.map((c) => c.closes.length > 0)).toEqual([true, true, false]);
    agent.conns[0].datagrams(packetize({ configId: 0, frameSeq: 7, keyframe: true, data: bytes(10, 7) }));
    agent.conns[2].datagrams(packetize({ configId: 0, frameSeq: 8, keyframe: true, data: bytes(10, 8) }));
    await vi.waitFor(() => expect(units).toEqual([8]));
    await flush();
    expect(units).toEqual([8]);
  });

  it("closes with 4400 on a malformed hello_ack", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ type: "hello_ack", wt_proto: 1, config_id: 0, video: null }]];
    // The refusal keeps our own close code and reason, which is all a phone user can read (#1403).
    await expect(transport(agent).connect(NO_SINK)).rejects.toMatchObject({ code: "internal", message: "close 4400 malformed hello_ack" });
    expect(agent.last.closes[0]).toMatchObject({ closeCode: 4400 });
  });

  it("sends datagrams through createWritable() where there is no datagrams.writable, as on Safari", async () => {
    const agent = new FakeAgent();
    agent.safariDatagrams = true;
    agent.replies = [[helloAck(0, avcC())]];
    const t = transport(agent);
    await t.connect(NO_SINK);
    expect(t.input.datagram(Uint8Array.from([3, 0x7b, 0x7d]))).toBe(true);
    await flush();
    expect(agent.datagramsSent.map((d) => Array.from(d))).toEqual([[3, 0x7b, 0x7d]]);
    t.close();
  });

  it("a browser with no datagram API at all falls back as connect_failed, with a cause (#1412)", async () => {
    // Some iOS builds ship WebTransport with no `datagrams` (WebKit bug 322201): media cannot
    // travel in either direction, and the reader's bare TypeError used to be reported as
    // `internal` with no cause the listener could read.
    const agent = new FakeAgent();
    agent.noDatagrams = true;
    await expect(transport(agent).connect(NO_SINK)).rejects.toMatchObject({
      code: "connect_failed",
      message: "datagrams: this browser's WebTransport has no datagram API",
    });
    expect(agent.last.closes[0]).toMatchObject({
      closeCode: 4400,
      reason: "datagrams: this browser's WebTransport has no datagram API",
    });
  });

  it("lets the session's own close outrank a datagram reader that failed first, as Safari's does", async () => {    const agent = new FakeAgent();
    agent.hold = "answer";
    const up = transport(agent).connect(NO_SINK);
    await vi.waitFor(() => expect(agent.reached).toBe("answer"));
    agent.last.failDatagrams(new DOMException("A network error occurred.", "NetworkError"));
    await flush();
    agent.last.closeWith(4404);
    await expect(up).rejects.toMatchObject({ code: "session_ended" });
    expect(agent.last.closes.every((c) => c?.closeCode !== 4400)).toBe(true);
  });

  it.each<[number, string]>([
    [4404, "session_ended"],
    [4410, "taken_over"],
  ])(
    "reports the session's own close (%i) delivered after hello_ack on a dead reader (#1478)",
    async (code, expected) => {
      vi.useFakeTimers();
      const agent = new FakeAgent();
      agent.hold = "answer";
      const t = transport(agent);
      const up = t.connect(NO_SINK);
      await vi.waitFor(() => expect(agent.reached).toBe("answer"));
      agent.last.failDatagrams(NETWORK_ERROR());
      await vi.advanceTimersByTimeAsync(0);
      // The agent sends hello_ack, then the terminal bye, then closes the session.
      agent.last.control(helloAck(0, avcC()));
      agent.last.control({ type: "bye", reason: expected });
      const refused = expect(up).rejects.toMatchObject({ code: expected });
      void refused.catch(() => {}); // The old accept check rejects before the browser reports closed.
      await vi.advanceTimersByTimeAsync(1);
      agent.last.closeWith(code);
      await refused;
      expect(agent.last.closes.every((c) => c?.closeCode !== 4400)).toBe(true);
      t.close();
    },
  );

  it("names the datagram reader in its 4400 when the session stays up without it", async () => {
    const agent = new FakeAgent();
    agent.hold = "answer";
    const up = transport(agent).connect(NO_SINK);
    await vi.waitFor(() => expect(agent.reached).toBe("answer"));
    agent.last.failDatagrams(new DOMException("A network error occurred.", "NetworkError"));
    await expect(up).rejects.toMatchObject({ code: "internal", message: "close 4400 datagrams: NetworkError: A network error occurred." });
  });

  const NETWORK_ERROR = () => new DOMException("A network error occurred.", "NetworkError");
  const READER_DETAIL = "datagrams: NetworkError: A network error occurred.";

  it("retries a not-ready refusal whose datagram reader Safari failed first, and sends no 4400 (#1403)", async () => {
    // The agent's real order (webtransport/mod.rs): the error message, the stream finished, close code 0.
    const agent = new FakeAgent();
    agent.hold = "answer";
    const t = transport(agent);
    const up = t.connect(NO_SINK);
    await vi.waitFor(() => expect(agent.reached).toBe("answer"));
    agent.hold = null;
    agent.replies = [[helloAck(0, avcC())]];
    agent.last.failDatagrams(NETWORK_ERROR());
    await flush();
    agent.last.control({ type: "error", code: "session_not_ready" });
    agent.last.closeWith(0);
    await up;
    expect(agent.conns).toHaveLength(2);
    expect(agent.conns.flatMap((c) => c.closes).some((c) => c?.closeCode === 4400)).toBe(false);
    t.close();
  });

  it("does not take a hello_ack on an attempt whose datagram reader already died (#1403)", async () => {
    const agent = new FakeAgent();
    agent.hold = "answer";
    const t = transport(agent);
    const up = t.connect(NO_SINK);
    await vi.waitFor(() => expect(agent.reached).toBe("answer"));
    agent.last.failDatagrams(NETWORK_ERROR());
    await flush();
    agent.last.control(helloAck(0, avcC()));
    await expect(up).rejects.toMatchObject({ code: "internal", message: READER_DETAIL });
    expect(agent.last.closes).toEqual([{ closeCode: 4400, reason: READER_DETAIL }]);
    expect(agent.sent("ping")).toHaveLength(0);
  });

  it("ends a connected session whose datagram reader died with one 4400 that names it (#1403)", async () => {
    vi.useFakeTimers();
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const ends: TransportEnd[] = [];
    await transport(agent).connect({ ...NO_SINK, end: (e) => ends.push(e) });
    agent.last.failDatagrams(NETWORK_ERROR());
    await vi.advanceTimersByTimeAsync(999);
    expect(agent.last.closes).toHaveLength(0);
    await vi.advanceTimersByTimeAsync(1);
    expect(agent.last.closes).toEqual([{ closeCode: 4400, reason: READER_DETAIL }]);
    expect(ends).toEqual([{ code: 4400, reason: READER_DETAIL }]);
  });

  it("lets a connected session's own close inside the wait outrank its dead datagram reader (#1403)", async () => {
    vi.useFakeTimers();
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const ends: TransportEnd[] = [];
    await transport(agent).connect({ ...NO_SINK, end: (e) => ends.push(e) });
    agent.last.failDatagrams(NETWORK_ERROR());
    await vi.advanceTimersByTimeAsync(500);
    agent.last.closeWith(4404);
    await vi.advanceTimersByTimeAsync(2_000);
    expect(agent.last.closes).toHaveLength(0);
    expect(ends).toEqual([{ code: 4404, reason: "" }]);
  });

  it("sends datagrams through datagrams.writable when the browser has both shapes (#1403)", async () => {
    const writes: string[] = [];
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const t = transport(agent, {
      createWebTransport: (url, o) => {
        const wt = agent.create(url, o);
        const dg = wt.datagrams as unknown as { createWritable?: () => WritableStream<Uint8Array> };
        dg.createWritable = () => new WritableStream({ write: () => void writes.push("createWritable") });
        return wt;
      },
    });
    await t.connect(NO_SINK);
    expect(t.input.datagram(Uint8Array.from([3, 1]))).toBe(true);
    await flush();
    expect(writes).toEqual([]);
    expect(agent.datagramsSent).toHaveLength(1);
    t.close();
  });

  it("refuses a PyroWave hello_ack whose picture size no PWV1 header can state", async () => {
    const agent = new FakeAgent();
    const ack = helloAck(0, avcC(), 1_000_000, 1_000_000);
    agent.replies = [[{ ...ack, video: { ...ack.video, codec: "pyrowave" } }]];
    await expect(transport(agent, { pyrowave: true, ticker: () => () => {} }).connect(NO_SINK)).rejects.toMatchObject({ code: "internal" });
    expect(agent.last.closes[0]).toMatchObject({ closeCode: 4400 });
  });

  it("re-mints an old token after a failed attempt, by its own clock, and never twice within 10 s", async () => {
    const agent = new FakeAgent();
    const notReady = [{ type: "error", code: "session_not_ready" }];
    agent.replies = [...Array.from({ length: 24 }, () => notReady), [{ type: "error", code: "auth_failed" }]];
    let now = 0;
    const mint = vi.fn(async () => ({ ...COORDS, token: `tok-m${mint.mock.calls.length}` }));
    // The server's expiry is long past on this page's wall clock: it must not matter.
    const t = transport(agent, {
      coords: { ...COORDS, expires_at: "2000-01-01T00:00:00Z" },
      mintToken: mint,
      now: () => now,
      sleep: async (ms) => void (now += ms * 8), // 2 s per retry
    });
    // The auth_failed comes 2 s after the age-based mint: inside REMINT_MIN_INTERVAL_MS, so no second mint.
    await expect(t.connect(NO_SINK)).rejects.toMatchObject({ code: "auth_failed" });
    const tokens = agent.sent("hello").map((h) => h.token);
    expect(tokens.indexOf("tok-m1")).toBe(Math.ceil(TOKEN_REFRESH_AGE_MS / 2_000));
    expect(tokens.slice(0, tokens.indexOf("tok-m1")).every((tok) => tok === "tok-1")).toBe(true);
    expect(mint).toHaveBeenCalledTimes(1);
    expect(REMINT_MIN_INTERVAL_MS).toBeGreaterThan(2_000);
  });
});

describe("WebTransportMedia close during connect", () => {
  it.each(["ready", "stream", "write", "answer"] as const)(
    "closes the connection when closed while connect awaits %s, and never resolves with it",
    async (stage) => {
      const agent = new FakeAgent();
      agent.replies = [[helloAck(0, avcC())]];
      agent.hold = stage;
      const t = transport(agent);
      const sinkCalls: string[] = [];
      const connecting = t.connect({ ...NO_SINK, config: () => sinkCalls.push("config") });
      await vi.waitFor(() => expect(agent.reached).toBe(stage));
      t.close();
      expect(agent.last.closes.length).toBeGreaterThan(0); // at once, not when the agent next answers
      agent.release();
      await expect(connecting).rejects.toMatchObject({ code: "closed" });
      expect(agent.conns).toHaveLength(1);
      expect(agent.last.closes.length).toBeGreaterThan(0);
      expect(sinkCalls).toEqual([]);
    },
  );
});

describe("WebTransportMedia close as the answer lands", () => {
  it("does not publish a connection whose hello_ack arrives with close()", async () => {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    agent.hold = "answer";
    const t = transport(agent);
    const sinkCalls: string[] = [];
    const connecting = t.connect({ ...NO_SINK, config: () => sinkCalls.push("config") });
    await vi.waitFor(() => expect(agent.reached).toBe("answer"));
    agent.release(); // the hello_ack is queued on the stream...
    t.close(); // ...and the page closes before the attempt reads it
    await expect(connecting).rejects.toMatchObject({ code: "closed" });
    expect(sinkCalls).toEqual([]);
    expect(agent.last.closes.length).toBeGreaterThan(0);
  });
});

describe("WebTransportMedia keyframe requests", () => {
  it(`sends at most one per ${KEYFRAME_SPACING_MS} ms, with the last asked sent at the end of the window`, async () => {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    let now = 1_000;
    const t = transport(agent, { now: () => now });
    const counted: string[] = [];
    await t.connect({ ...NO_SINK, keyframeRequested: (r) => void counted.push(r) });
    vi.useFakeTimers();
    t.requestKeyframe("loss");
    t.requestKeyframe("late");
    t.requestKeyframe("decode_error");
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("keyframe_request").map((k) => k.reason)).toEqual(["loss"]);
    now += KEYFRAME_SPACING_MS;
    await vi.advanceTimersByTimeAsync(KEYFRAME_SPACING_MS);
    expect(agent.sent("keyframe_request").map((k) => k.reason)).toEqual(["loss", "decode_error"]);
    // Telemetry counts what went on the wire, not what was asked.
    expect(counted).toEqual(["loss", "decode_error"]);
  });
});

describe("WebTransportMedia decoded (§Feedback, #1348)", () => {
  it("carries the sink's decoded on keyframe_request and feedback, read when each is sent, and leaves it out while there is none", async () => {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    let decoded: number | null = 41;
    const t = transport(agent);
    await t.connect({ ...NO_SINK, decoded: () => decoded });
    t.requestKeyframe("late");
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(10, 0) }, { n: 0 }));
    await vi.waitFor(() => expect(agent.sent("feedback")).toHaveLength(1));
    expect(agent.sent("keyframe_request")).toEqual([{ type: "keyframe_request", reason: "late", decoded: 41 }]);
    expect(agent.sent("feedback")[0].decoded).toBe(41);
    decoded = null;
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(10, 1) }, { n: 1 }));
    await vi.waitFor(() => expect(agent.sent("feedback")).toHaveLength(2));
    expect("decoded" in agent.sent("feedback")[1]).toBe(false);
    t.close();
  });
});

describe("WebTransportMedia loss recovery", () => {
  it("repeats a NACK and gives the frame up on its timer when no datagram follows", async () => {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const t = transport(agent);
    await t.connect(NO_SINK);
    const pkt = { n: 0 };
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(10, 0) }, pkt));
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(2000, 1) }, pkt).slice(1));
    await vi.waitFor(() => expect(agent.sent("nack")).toHaveLength(1));
    // Nothing more arrives: a still picture. The repeat and the lateness come off the timer.
    await vi.waitFor(() => expect(agent.sent("nack")).toHaveLength(2));
    await vi.waitFor(() => expect(agent.sent("keyframe_request")).toEqual([{ type: "keyframe_request", reason: "late" }]));
    t.close();
  });

  it("reports the fragments FEC rebuilt, cumulatively, to the sink (amendment 85)", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ ...helloAck(0, avcC()), fec: "xor" }]];
    const t = transport(agent);
    const reported: number[] = [];
    await t.connect({ ...NO_SINK, repaired: (n) => void reported.push(n) });
    const pkt = { n: 0 };
    // Five fragments; the last never arrives (no later datagram shows a gap to NACK) and the
    // frame's repair rebuilds it.
    const five = packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(5000, 0) }, pkt);
    const f = five.map((d) => parseVideoDatagram(d)!);
    agent.last.datagrams(five.filter((_, i) => i !== 4));
    agent.last.datagrams([repairOf(f, 0, 5)]);
    await vi.waitFor(() => expect(reported).toEqual([1]));
    t.close();
  });

  it("reports a fragment a held repair rebuilds when the video fragment that completes it arrives (amendment 85)", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ ...helloAck(0, avcC()), fec: "xor" }]];
    const t = transport(agent);
    const reported: number[] = [];
    await t.connect({ ...NO_SINK, repaired: (n) => void reported.push(n) });
    const pkt = { n: 0 };
    const five = packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(5000, 0) }, pkt);
    const f = five.map((d) => parseVideoDatagram(d)!);
    // The last two are missing, so the repair is held; the next video fragment rebuilds the other.
    agent.last.datagrams([five[0], five[1], five[2]]);
    agent.last.datagrams([repairOf(f, 0, 5)]);
    expect(reported).toEqual([]);
    agent.last.datagrams([five[3]]);
    await vi.waitFor(() => expect(reported).toEqual([1]));
    t.close();
  });

  it(`sends a NACK held for FEC ${FEC_HOLD_MS} ms after the gap showed, with no datagram to carry it`, async () => {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    let now = 1_000;
    const t = transport(agent, { now: () => now });
    await t.connect(NO_SINK);
    vi.useFakeTimers();
    const pkt = { n: 0 };
    const key = packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(3000, 0) }, pkt);
    // A whole frame and its repair (the agent is sending FEC), then a frame with a gap.
    agent.last.datagrams([...key, repairOf(key.map((d) => parseVideoDatagram(d)!), 0, 3)]);
    const gapped = packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(3000, 1) }, pkt);
    agent.last.datagrams([gapped[0], gapped[2]]);
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toEqual([]);
    now += FEC_HOLD_MS;
    await vi.advanceTimersByTimeAsync(FEC_HOLD_MS);
    expect(agent.sent("nack")).toEqual([{ type: "nack", frame_seq: 1, frags: [[1, 1]] }]);
    t.close();
  });

  it("carries a datagram-armed deadline from the next datagram when the page timer never gets its turn (#1436)", async () => {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    let now = 1_000;
    const t = transport(agent, { now: () => now });
    await t.connect(NO_SINK);
    vi.useFakeTimers();
    const pkt = { n: 0 };
    const key = packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(3000, 0) }, pkt);
    // A whole frame and its repair (the agent is sending FEC), then a frame with a gap.
    agent.last.datagrams([...key, repairOf(key.map((d) => parseVideoDatagram(d)!), 0, 3)]);
    const gapped = packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(3000, 1) }, pkt);
    agent.last.datagrams([gapped[0], gapped[2]]);
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toEqual([]);
    // The held NACK's deadline falls due with no timer to carry it (a hidden tab throttles page
    // timers): a datagram arriving after the hold sends it, at that datagram's time.
    now += FEC_HOLD_MS;
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 2, keyframe: false, data: bytes(10, 2) }, pkt));
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toEqual([{ type: "nack", frame_seq: 1, frags: [[1, 1]] }]);
    t.close();
  });

  it("repeats a NACK on the path's smoothed round trip rather than the repair round trip (#1436)", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ ...helloAck(0, avcC()), retransmit_window_ms: 250 }]];
    let now = 1_000;
    const t = transport(agent, { now: () => now, ticker: () => () => {} });
    await t.connect(NO_SINK);
    vi.useFakeTimers();
    const pkt = { n: 0 };
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(10, 0) }, pkt));
    // Measure a 20 ms repair round trip before any pong arrives.
    const one = packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(2000, 1) }, pkt);
    agent.last.datagrams([one[1]]);
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(1);
    now += 20;
    const resend = one[0].slice();
    resend[5] |= 0x04; // FLAG_RETRANSMIT
    agent.last.datagrams([resend]);
    await vi.advanceTimersByTimeAsync(0);
    // Now the path's pong reports 60 ms: both the reorder-window cap and the repeat NACK wait use it.
    now = 2_000;
    agent.last.control({ type: "pong", id: 1, tc: now - 60, ts: 0, tw: 0 });
    await vi.advanceTimersByTimeAsync(0);
    const two = packetize({ configId: 0, frameSeq: 2, keyframe: false, data: bytes(2000, 2) }, pkt);
    agent.last.datagrams([two[1]]);
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(2);
    // At 20 ms + slack (the repair round trip), the repeat must NOT fire yet.
    now = 2_000 + 20 + RTT_SLACK_MS;
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 3, keyframe: false, data: bytes(10, 3) }, pkt));
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(2);
    // At 60 ms + slack - 1, still not due; at 60 ms + slack, the repeat fires.
    now = 2_000 + 60 + RTT_SLACK_MS - 1;
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 4, keyframe: false, data: bytes(10, 4) }, pkt));
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(2);
    now += 1;
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 5, keyframe: false, data: bytes(10, 5) }, pkt));
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(3);
    expect(agent.sent("nack")[2]).toEqual({ type: "nack", frame_seq: 2, frags: [[0, 0]] });
    t.close();
  });

  it("waits on a longer measured repair round trip than the 20 ms path round trip (#1436)", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ ...helloAck(0, avcC()), retransmit_window_ms: 250 }]];
    let now = 1_000;
    const t = transport(agent, { now: () => now, ticker: () => () => {} });
    await t.connect(NO_SINK);
    vi.useFakeTimers();
    // Control-stream pong reports a 20 ms path round trip.
    agent.last.control({ type: "pong", id: 1, tc: now - 20, ts: 0, tw: 0 });
    await vi.advanceTimersByTimeAsync(0);
    const pkt = { n: 0 };
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(10, 0) }, pkt));
    // Measure a 120 ms repair round trip while retransmits queue behind video.
    const one = packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(2000, 1) }, pkt);
    agent.last.datagrams([one[1]]);
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(1);
    now += 120;
    const resend = one[0].slice();
    resend[5] |= 0x04; // FLAG_RETRANSMIT
    agent.last.datagrams([resend]);
    await vi.advanceTimersByTimeAsync(0);
    // Next loss: repeat NACK must wait for the 120 ms repair RTT, not fire early at 20 ms.
    now = 2_000;
    const two = packetize({ configId: 0, frameSeq: 2, keyframe: false, data: bytes(2000, 2) }, pkt);
    agent.last.datagrams([two[1]]);
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(2);
    now = 2_000 + 20 + RTT_SLACK_MS;
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 3, keyframe: false, data: bytes(10, 3) }, pkt));
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(2);
    now = 2_000 + 120 + RTT_SLACK_MS - 1;
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 4, keyframe: false, data: bytes(10, 4) }, pkt));
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(2);
    now += 1;
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 5, keyframe: false, data: bytes(10, 5) }, pkt));
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(3);
    expect(agent.sent("nack")[2]).toEqual({ type: "nack", frame_seq: 2, frags: [[0, 0]] });
    t.close();
  });
});

describe("WebTransportMedia receiver feedback", () => {
  it("reports the datagrams that arrived on the control stream, in the contract's shape", async () => {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const t = transport(agent);
    await t.connect(NO_SINK);
    const pkt = { n: 7 };
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(3000, 0) }, pkt));
    await vi.waitFor(() => expect(agent.sent("feedback")).toHaveLength(1));
    const [fb] = agent.sent("feedback");
    expect(fb).toMatchObject({ seq: 1, first_pkt_seq: 7, count: pkt.n - 7, lost: 0 });
    expect(typeof fb.arrivals_b64).toBe("string");
    t.close();
  });

  /** How long after a later datagram passes a lost one the feedback reports it, on a link where ten
   *  datagrams in the last second came 100 ms late. One datagram a millisecond, a message every 5 ms.
   *  `spikeMs`: a second pong 3 s late at 600 ms; `noPong`: the first pong never comes. */
  async function heldFor(ack: Record<string, unknown>, rttMs: number, opts: { spikeMs?: number; noPong?: boolean } = {}): Promise<number> {
    let clock = 0;
    let report = () => {};
    const agent = new FakeAgent();
    agent.replies = [[ack]];
    const t = transport(agent, {
      now: () => clock,
      ticker: (ms, fn) => {
        if (ms === 50) report = fn;
        return () => {};
      },
    });
    await t.connect(NO_SINK);
    clock = rttMs;
    const pong = (tc: number) => agent.last.control({ type: "pong", id: 1, tc, ts: 0, tw: 0 });
    if (!opts.noPong) pong(agent.sent("ping")[0].tc as number);
    await flush();
    const late = (s: number) => s >= 100 && s <= 550 && s % 50 === 0;
    const at = new Map<number, number[]>();
    for (let s = 0; s < 1000; s++) if (s !== 800) at.set(late(s) ? s + 100 : s, [...(at.get(late(s) ? s + 100 : s) ?? []), s]);
    for (let ms = 0; ms < 1000; ms++) {
      clock = rttMs + ms;
      const due = at.get(ms) ?? [];
      if (due.length) {
        agent.last.datagrams(due.map((s) => Uint8Array.of(0x01, s & 0xff, (s >> 8) & 0xff, 0, 0)));
        await flush();
      }
      if (ms === 600 && opts.spikeMs) {
        // One pong 3 s late, on the path that otherwise answers in 50 ms.
        pong(rttMs + ms - opts.spikeMs);
        await flush();
      }
      if (ms % 5 === 0) report();
      const fb = agent.sent("feedback").find((m) => (m.first_pkt_seq as number) <= 800 && (m.first_pkt_seq as number) + (m.count as number) > 800);
      if (fb) {
        t.close();
        return ms - 801;
      }
    }
    throw new Error("the gap was never reported");
  }

  it("holds a gap no longer than the agent can still repair: retransmit window less a frame and a round trip (#1330)", async () => {
    // No retransmit_window_ms: nothing is held, as on a link that does not reorder.
    expect(await heldFor(helloAck(0, avcC()), 20)).toBeLessThan(15);
    // 250 ms window, 60 fps, 50 ms round trip: room for the whole 100 ms the link reorders by.
    expect(await heldFor({ ...helloAck(0, avcC()), retransmit_window_ms: 250 }, 50)).toBeGreaterThan(100);
    // A 200 ms round trip leaves 250 − 16.7 − 200 = 33 ms.
    const capped = await heldFor({ ...helloAck(0, avcC()), retransmit_window_ms: 250 }, 200);
    expect(capped).toBeGreaterThan(30);
    expect(capped).toBeLessThan(50);
  });

  it("holds nothing before the first ping: the path's round trip is unknown (#1436)", async () => {
    expect(await heldFor({ ...helloAck(0, avcC()), retransmit_window_ms: 250 }, 50, { noPong: true })).toBeLessThan(15);
  });

  it("does not drop the cap to 0 on one ping spike (#1436)", async () => {
    // 250 ms window, 60 fps, a 50 ms path: about 133 ms of hold. A pong 3 s late is smoothed as a
    // longer round-trip sample (at most doubling), so the cap does not fall to 0 for its second.
    expect(await heldFor({ ...helloAck(0, avcC()), retransmit_window_ms: 250 }, 50, { spikeMs: 3_000 })).toBeGreaterThan(100);
  });

  it("grows the path round trip after a 0 ms first pong (#1436)", async () => {
    const agent = new FakeAgent();
    agent.replies = [[{ ...helloAck(0, avcC()), retransmit_window_ms: 250 }]];
    let now = 1_000;
    const t = transport(agent, { now: () => now, ticker: () => () => {} });
    await t.connect(NO_SINK);
    vi.useFakeTimers();
    // A 0 ms first pong followed by nine 160 ms pongs (distinct from INITIAL_RTT_MS = 100):
    // doubling from the 1 ms floor reaches 160 ms instead of staying trapped at 0.
    agent.last.control({ type: "pong", id: 1, tc: now, ts: 0, tw: 0 });
    await vi.advanceTimersByTimeAsync(0);
    for (let i = 0; i < 9; i++) {
      now += 1_000;
      agent.last.control({ type: "pong", id: 2 + i, tc: now - 160, ts: 0, tw: 0 });
      await vi.advanceTimersByTimeAsync(0);
    }
    const pkt = { n: 0 };
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(10, 0) }, pkt));
    const one = packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(2000, 1) }, pkt);
    agent.last.datagrams([one[1]]);
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(1);
    // Neither trapped at 0 ms (10 ms) nor stuck on INITIAL_RTT_MS (110 ms): waits for 160 + slack.
    now += RTT_SLACK_MS + 100;
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 2, keyframe: false, data: bytes(10, 2) }, pkt));
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(1);
    now += 60;
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 3, keyframe: false, data: bytes(10, 3) }, pkt));
    await vi.advanceTimersByTimeAsync(0);
    expect(agent.sent("nack")).toHaveLength(2);
    t.close();
  });

  it("reports on the transport's ticker, the Worker clock a hidden tab keeps running", async () => {
    const periods: number[] = [];
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const t = transport(agent, {
      ticker: (ms) => {
        periods.push(ms);
        return () => {};
      },
    });
    await t.connect(NO_SINK);
    expect(periods).toEqual([1000, 50]);
    t.close();
  });
});

// ── The runtime, end to end against the fake agent ─────────────────────────

describe("nextDisplayEpochMs", () => {
  it("resolves on the second rAF at timeOrigin + t, never at submit or the first rAF (#1791)", async () => {
    const queue: FrameRequestCallback[] = [];
    const raf = (cb: FrameRequestCallback) => queue.push(cb);
    const origin = 1_700_000_000_000;

    let resolved: number | null = null;
    const p = nextDisplayEpochMs(raf, origin).then((v) => {
      resolved = v;
      return v;
    });

    await flush();
    expect(resolved).toBeNull();
    expect(queue).toHaveLength(1);

    queue.shift()!(100.5);
    await flush();
    expect(resolved).toBeNull();
    expect(queue).toHaveLength(1);

    queue.shift()!(117.2);
    await expect(p).resolves.toBeCloseTo(origin + 117.2, 6);
  });
});

describe("createWebTransportRuntime", () => {
  function setup(opts: { draws?: boolean; noWebGpu?: boolean; deps?: Partial<WebTransportRuntimeDeps> } = {}) {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const decoders: FakeDecoder[] = [];
    const presented: FakeFrame[] = [];
    let presenterFatal: ((m: string) => void) | null = null;
    const presenter: Presenter = {
      present: (f) => {
        presented.push(f as unknown as FakeFrame);
        f.close();
        return opts.draws ?? true;
      },
      destroy: vi.fn(),
    };
    const callbacks = { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback: vi.fn() };
    const rt = createWebTransportRuntime({
      sessionId: "s1",
      authToken: "auth",
      coords: COORDS,
      canvas: document.createElement("canvas"),
      callbacks,
      deps: {
        createTransport: (o) => new WebTransportMedia({ ...o, createWebTransport: agent.create, sleep: async () => {} }),
        createPresenter: async (_c, onFatal) => {
          presenterFatal = onFatal;
          return opts.noWebGpu ? null : presenter;
        },
        decoder: {
          createDecoder: (init) => {
            const d = new FakeDecoder(init);
            decoders.push(d);
            return d as unknown as VideoDecoder;
          },
          isConfigSupported: async (c) => ({ supported: true, config: c }),
        },
        // No network from a unit test: the trace and the stats posts go nowhere.
        createTracer: () => ({ start() {}, stop() {}, emitBenchWindow() {} }),
        telemetry: { fetch: async () => new Response("{}") },
        ...opts.deps,
      },
    });
    return { agent, decoders, presented, presenter, callbacks, rt, presenterFatal: () => presenterFatal! };
  }

  it("in bench mode gives the marker reader each decoded frame before the presenter takes it, and posts its windows through the trace (#1035)", async () => {
    const read: { width: number; closed: boolean }[] = [];
    const windows: unknown[] = [];
    const tracer = { start: vi.fn(), stop: vi.fn(), emitBenchWindow: (p: unknown) => void windows.push(p) };
    class FakeBench {
      constructor(private readonly deps: BenchDeps) {}
      start() {}
      // The real one flushes its last window on stop.
      stop() {
        this.deps.emitWindow({ n: read.length } as never);
      }
      handle() {
        return { enabled: true };
      }
      onFrame() {
        const src = this.deps.source!()!;
        read.push({ width: src.width, closed: (src.image as unknown as FakeFrame).closed });
      }
    }
    const { agent, presented, rt } = setup({
      deps: {
        isBenchModeEnabled: () => true,
        loadBench: async () => ({ BenchController: FakeBench as never }),
        createTracer: () => tracer,
      },
    });
    rt.start();
    await vi.waitFor(() => expect((window as unknown as Record<string, unknown>).__qBench).toEqual({ enabled: true }));
    const pkt = { n: 0 };
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(900, 0) }, pkt));
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(900, 1) }, pkt));
    await vi.waitFor(() => expect(presented).toHaveLength(2));
    // Read at the frame's own size while it was still open; the presenter closed it afterwards.
    expect(read).toEqual([{ width: 1920, closed: false }, { width: 1920, closed: false }]);
    expect(tracer.start).toHaveBeenCalledTimes(1);
    rt.destroy();
    expect(windows).toEqual([{ n: 2 }]);
    expect(tracer.stop).toHaveBeenCalledTimes(1);
    delete (window as unknown as Record<string, unknown>).__qBench;
  });

  it("in bench mode stamps displayTime on the second rAF after submit (#1791)", async () => {
    let benchDeps: BenchDeps | null = null;
    class FakeBench {
      constructor(deps: BenchDeps) {
        benchDeps = deps;
      }
      start() {}
      stop() {}
      handle() {
        return { enabled: true };
      }
    }
    const { rt } = setup({
      deps: {
        isBenchModeEnabled: () => true,
        loadBench: async () => ({ BenchController: FakeBench as never }),
        // Avoid setupCapture's gamepad rAF loop sharing the stubbed global requestAnimationFrame.
        setupCapture: (() => ({ cleanup: vi.fn(), getMetrics: () => null })) as never,
      },
    });
    rt.start();
    await vi.waitFor(() => expect(benchDeps).not.toBeNull());

    const rafQueue: FrameRequestCallback[] = [];
    vi.stubGlobal(
      "requestAnimationFrame",
      vi.fn((cb: FrameRequestCallback) => rafQueue.push(cb)),
    );

    expect(benchDeps!.displayTime).toBeDefined();
    let resolved: number | null = null;
    const p = benchDeps!.displayTime!().then((v) => {
      resolved = v;
      return v;
    });

    // Never at submit.
    await flush();
    expect(resolved).toBeNull();
    expect(rafQueue).toHaveLength(1);

    // Never at the first rAF (the frame the picture is drawn in).
    rafQueue.shift()!(200.25);
    await flush();
    expect(resolved).toBeNull();
    expect(rafQueue).toHaveLength(1);

    // Resolves at the start of the display frame after the draw frame (second rAF).
    rafQueue.shift()!(216.95);
    await expect(p).resolves.toBeCloseTo(performance.timeOrigin + 216.95, 6);

    rt.destroy();
    delete (window as unknown as Record<string, unknown>).__qBench;
  });

  it("keeps presenting when the bench instrument throws", async () => {
    class BrokenBench {
      start() {}
      stop() {}
      handle() {
        return { enabled: true };
      }
      onFrame() {
        throw new Error("marker decode failed");
      }
    }
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { agent, presented, rt } = setup({
      deps: { isBenchModeEnabled: () => true, loadBench: async () => ({ BenchController: BrokenBench as never }) },
    });
    rt.start();
    await vi.waitFor(() => expect((window as unknown as Record<string, unknown>).__qBench).toEqual({ enabled: true }));
    const pkt = { n: 0 };
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(900, 0) }, pkt));
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(900, 1) }, pkt));
    await vi.waitFor(() => expect(presented).toHaveLength(2));
    expect(presented.every((f) => f.closed)).toBe(true);
    // Said once, not per frame.
    expect(warn.mock.calls.filter((c) => c[0] === "bench:")).toHaveLength(1);
    rt.destroy();
    delete (window as unknown as Record<string, unknown>).__qBench;
  });

  it("in bench mode reads a held frame when it is shown, and never one that was given up unshown", async () => {
    vi.useFakeTimers();
    const read: number[] = [];
    class FakeBench {
      start() {}
      stop() {}
      handle() {
        return { enabled: true };
      }
      onFrame() {
        read.push(performance.now());
      }
    }
    const { agent, presented, rt } = setup({
      deps: { isBenchModeEnabled: () => true, loadBench: async () => ({ BenchController: FakeBench as never }) },
    });
    rt.start();
    await vi.advanceTimersByTimeAsync(10);
    const pkt = { n: 0 };
    let seq = 0;
    const arrivals: number[] = [];
    const send = () => {
      arrivals.push(performance.now());
      agent.last.datagrams(packetize({ configId: 0, frameSeq: seq, keyframe: seq++ === 0, data: bytes(10, seq) }, pkt));
    };
    // A link whose frames arrive 5 and 28 ms after one another: the playout holds frames for a cushion.
    for (let i = 0; i < 80; i++) {
      send();
      await vi.advanceTimersByTimeAsync(i % 2 ? 5 : 28);
      expect(read).toHaveLength(presented.length);
    }
    await vi.advanceTimersByTimeAsync(100);
    expect(read).toHaveLength(presented.length);
    // Each was read when it was shown, which for a held frame is after it arrived.
    const heldBy = presented.map((f, k) => read[k] - arrivals[Math.round((f.timestamp - 1_762_400_000_000_000) / 16_667)]);
    expect(heldBy.every((ms) => ms >= 0)).toBe(true);
    expect(heldBy.filter((ms) => ms > 1).length).toBeGreaterThan(20);
    // Ten frames at one instant: the oldest overflow the hold and are closed, the rest are released at
    // their capture cadence. What was never shown was never read.
    const shown0 = presented.length;
    for (let i = 0; i < 10; i++) send();
    await vi.advanceTimersByTimeAsync(200);
    expect(read).toHaveLength(presented.length);
    expect(presented.length - shown0).toBeLessThan(10);
    rt.destroy();
    delete (window as unknown as Record<string, unknown>).__qBench;
  });

  it("opens the first telemetry window at connect, and reports a fragment it had to NACK as lost (#1035)", async () => {
    // The telemetry's clock, so the windows are exact whatever the real timer does.
    let now = 0;
    const snaps: { fps: number; packetsLost: number }[] = [];
    const { agent, presented, rt } = setup({ deps: { telemetry: { nowMs: () => now, fetch: async () => new Response("{}") } } });
    now = 5_000; // made, then five seconds getting a presenter, a token and a connection
    rt.registerTelemetry((s) => snaps.push(s));
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    const pkt = { n: 0 };
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(10, 0) }, pkt));
    const one = packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(3000, 1) }, pkt);
    agent.last.datagrams(one.slice(1)); // its first fragment is lost
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 2, keyframe: false, data: bytes(10, 2) }, pkt));
    await vi.waitFor(() => expect(agent.sent("nack")).toHaveLength(1));
    const resent = one[0].slice();
    resent[5] |= 4;
    agent.last.datagrams([resent]);
    await vi.waitFor(() => expect(presented).toHaveLength(3));
    now = 6_000;
    await vi.waitFor(() => expect(snaps.length).toBeGreaterThan(0), { timeout: 3_000 });
    // Three frames in the one second since the ticks started: not three over six.
    expect(snaps[0].fps).toBeCloseTo(3, 6);
    expect(snaps[0].packetsLost).toBe(1);
    rt.destroy();
  });

  it("hands the presenter the stream's fps, each window's client health and the remembered ?sharpen=old switch (#1449)", async () => {
    // Seen in an earlier URL of this tab, as the library page's launch leaves it.
    oldSharpenPreference("?sharpen=old");
    const clientHealth = vi.fn();
    const setFps = vi.fn();
    const createPresenter = vi.fn(async () => ({ present: () => true, destroy() {}, setFps, clientHealth }) as Presenter);
    const { rt } = setup({ deps: { createPresenter } });
    rt.start();
    await vi.waitFor(() => expect(clientHealth).toHaveBeenCalledWith("smooth"), { timeout: 3_000 });
    expect(createPresenter).toHaveBeenCalledWith(expect.anything(), expect.anything(), { pyrowave: false, oldSharpen: true });
    // helloAck's rate.
    expect(setFps).toHaveBeenCalledWith(60);
    rt.destroy();
    sessionStorage.clear();
  });

  it("starts no bench instrument for an ordinary session", async () => {
    const loadBench = vi.fn();
    const { rt } = setup({ deps: { loadBench } });
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    expect(loadBench).not.toHaveBeenCalled();
    rt.destroy();
  });

  it("connects with the contract's hello, decodes reassembled frames and presents each one", async () => {
    const { agent, decoders, presented, rt } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    const units = [
      { configId: 0, frameSeq: 0, keyframe: true, data: bytes(5000, 0) },
      { configId: 0, frameSeq: 1, keyframe: false, data: bytes(700, 1) },
      { configId: 0, frameSeq: 2, keyframe: false, data: bytes(2400, 2) },
    ];
    const pkt = { n: 0 };
    // Fragments of a frame arrive reversed: datagrams are unordered.
    // Feed and present each frame before the next: the display cushion holds a frame behind a
    // timer, so two frames due under one late timer make the playout show the newer and drop
    // the older (#1531) — which a loaded machine makes likely. Waiting for each presentation
    // leaves at most one frame behind that timer.
    for (let i = 0; i < units.length; i++) {
      agent.last.datagrams(packetize(units[i], pkt).reverse());
      await vi.waitFor(() => expect(presented).toHaveLength(i + 1), { timeout: 8_000 });
    }

    expect(decoders[0].configs[0]).toMatchObject({ codec: "avc1.42e01f", codedWidth: 1920, codedHeight: 1080 });
    expect(decoders[0].chunks.map((c) => c.type)).toEqual(["key", "delta", "delta"]);
    decoders[0].chunks.forEach((c, i) => expect(Array.from(c.data)).toEqual(Array.from(units[i].data)));
    expect(presented.map((f) => f.timestamp)).toEqual(units.map((u) => 1_762_400_000_000_000 + u.frameSeq * 16_667));
    expect(presented.every((f) => f.closed)).toBe(true);
    expect(rt.getSnapshot()).toMatchObject({ firstFrame: true, wsOpen: true, pcConnected: true });

    rt.destroy();
    await flush();
    expect(agent.sent("bye")).toEqual([{ type: "bye", reason: "client_closed" }]);
  }, 15_000); // #1360: above the 8 s wait inside, which the default 5 s cut short on a busy machine

  it("re-configures the decoder on a new config_id, holding frames that beat their hello_ack", async () => {
    const { agent, decoders, presented, rt } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    const pkt = { n: 0 };
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(100, 0) }, pkt));
    await vi.waitFor(() => expect(presented).toHaveLength(1));
    agent.last.datagrams(packetize({ configId: 1, frameSeq: 1, keyframe: true, data: bytes(100, 1) }, pkt));
    await flush();
    expect(presented).toHaveLength(1);
    agent.last.control(helloAck(1, avcC(0x28), 1280, 720));
    await vi.waitFor(() => expect(presented).toHaveLength(2));
    expect(decoders[0].configs[1]).toMatchObject({ codec: "avc1.42e028", codedWidth: 1280, codedHeight: 720 });
    expect(decoders[0].chunks[1].type).toBe("key");
  });

  it("NACKs a lost fragment, presents the frame on its retransmission, and asks for a keyframe on nack_miss", async () => {
    const { agent, presented, rt } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    const pkt = { n: 0 };
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(10, 0) }, pkt));
    const one = packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(3000, 1) }, pkt);
    agent.last.datagrams(one.slice(1));
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 2, keyframe: false, data: bytes(10, 2) }, pkt));
    await vi.waitFor(() => expect(agent.sent("nack")).toEqual([{ type: "nack", frame_seq: 1, frags: [[0, 0]] }]));
    expect(presented).toHaveLength(1);
    const resent = one[0].slice();
    resent[5] |= 4;
    agent.last.datagrams([resent]);
    await vi.waitFor(() => expect(presented).toHaveLength(3));

    const four = packetize({ configId: 0, frameSeq: 3, keyframe: false, data: bytes(2000, 3) }, pkt);
    agent.last.datagrams(four.slice(0, 1));
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 4, keyframe: false, data: bytes(10, 4) }, pkt));
    await vi.waitFor(() => expect(agent.sent("nack")).toHaveLength(2));
    agent.last.control({ type: "nack_miss", frame_seq: 3, frags: [[1, 1]] });
    // The last frame decoded before the loss, the agent's restart point (#1348).
    await vi.waitFor(() => expect(agent.sent("keyframe_request")).toEqual([{ type: "keyframe_request", reason: "late", decoded: 2 }]));
    expect(presented).toHaveLength(3);
  });

  it("resumes at a recovery frame after a late frame, on the same decoder with no reset or keyframe (#1348)", async () => {
    const { agent, decoders, presented, rt } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    const pkt = { n: 0 };
    for (let i = 0; i < 2; i++) {
      agent.last.datagrams(packetize({ configId: 0, frameSeq: i, keyframe: i === 0, data: bytes(10, i) }, pkt));
      await vi.waitFor(() => expect(presented).toHaveLength(i + 1));
    }
    const lost = packetize({ configId: 0, frameSeq: 2, keyframe: false, data: bytes(2000, 2) }, pkt);
    agent.last.datagrams(lost.slice(0, 1));
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 3, keyframe: false, data: bytes(10, 3) }, pkt));
    await vi.waitFor(() => expect(agent.sent("nack")).toHaveLength(1));
    agent.last.control({ type: "nack_miss", frame_seq: 2, frags: [[1, 1]] });
    await vi.waitFor(() => expect(agent.sent("keyframe_request")).toEqual([{ type: "keyframe_request", reason: "late", decoded: 1 }]));
    // Frame 4 codes from frame 1 only, which this client reported decoded.
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 4, keyframe: false, recovery: true, data: bytes(10, 4) }, pkt));
    await vi.waitFor(() => expect(presented).toHaveLength(3));
    expect(decoders).toHaveLength(1);
    expect(decoders[0].configs).toHaveLength(1);
    expect(decoders[0].chunks.map((c) => c.type)).toEqual(["key", "delta", "delta"]);
    expect(agent.sent("keyframe_request")).toHaveLength(1);
    rt.destroy();
  });

  it("treats close 4410 as a takeover", async () => {
    const { agent, callbacks, rt } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.closeWith(4410);
    await vi.waitFor(() => expect(callbacks.onSessionTakenOver).toHaveBeenCalled());
    expect(callbacks.onTransportFailed).not.toHaveBeenCalled();
    expect(callbacks.onFallback).not.toHaveBeenCalled();
    expect(rt.getSnapshot().channelOpen).toBe(false);
  });

  it("ends the view with its reason when the session ends mid-stream (close 4404)", async () => {
    const { agent, callbacks, presented, rt } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(10, 0) }));
    await vi.waitFor(() => expect(presented).toHaveLength(1));
    agent.last.closeWith(4404);
    await vi.waitFor(() => expect(callbacks.onTransportFailed).toHaveBeenCalledTimes(1));
    expect(callbacks.onDisconnectSuspected).toHaveBeenCalled();
    expect(callbacks.onTransportFailed.mock.calls[0][0]).toMatch(/session ended/);
    expect(callbacks.onFallback).not.toHaveBeenCalled();
    expect(rt.getSnapshot()).toMatchObject({ channelOpen: false, recovery: { phase: "failed" } });
  });

  it("reports a browser with no WebGPU adapter", async () => {
    const { callbacks, rt } = setup({ noWebGpu: true });
    rt.start();
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("decoder_unsupported", expect.any(String)));
    expect(callbacks.onTransportFailed).not.toHaveBeenCalled();
  });

  it("reports a presenter failure, and counts no frame it did not draw", async () => {
    const { agent, callbacks, rt, presented, presenterFatal } = setup({ draws: false });
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.datagrams(packetize({ configId: 0, frameSeq: 0, keyframe: true, data: bytes(10, 0) }));
    await vi.waitFor(() => expect(presented).toHaveLength(1));
    expect(rt.getSnapshot().firstFrame).toBe(false);
    vi.spyOn(console, "warn").mockImplementation(() => {});
    presenterFatal()("the GPU device was lost");
    // The fallback follows the close (control-api.md §Transport fallback, "Close first").
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("internal", expect.any(String)));
  });

  it("reports a presenter that cannot be made, and builds no transport", async () => {
    const agent = new FakeAgent();
    const callbacks = { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback: vi.fn() };
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const createTransport = vi.fn();
    const rt = createWebTransportRuntime({
      sessionId: "s1",
      authToken: "auth",
      coords: COORDS,
      canvas: document.createElement("canvas"),
      callbacks,
      deps: { createTransport, createPresenter: () => Promise.reject(new Error("requestDevice failed")) },
    });
    rt.start();
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("internal", expect.any(String)));
    expect(createTransport).not.toHaveBeenCalled();
    expect(agent.conns).toHaveLength(0);
  });

  it("does not connect when the presenter fails while it is being made", async () => {
    const callbacks = { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback: vi.fn() };
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const createTransport = vi.fn();
    const destroy = vi.fn();
    const rt = createWebTransportRuntime({
      sessionId: "s1",
      authToken: "auth",
      coords: COORDS,
      canvas: document.createElement("canvas"),
      callbacks,
      deps: {
        createTransport,
        createPresenter: async (_c, onFatal) => {
          onFatal("the GPU device was lost");
          return { present: () => false, destroy };
        },
      },
    });
    rt.start();
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledTimes(1));
    await flush();
    expect(createTransport).not.toHaveBeenCalled();
    expect(destroy).toHaveBeenCalled();
  });

  it("calls the page back for nothing once destroyed", async () => {
    let refuse!: (e: unknown) => void;
    let sink!: MediaSink;
    const fake: MediaTransport = {
      connect: (s) => {
        sink = s;
        return new Promise((_, reject) => (refuse = reject));
      },
      requestKeyframe: () => {},
      sendMic: () => false,
      codecFallback: () => {},
      input: { reliable: () => {}, datagram: () => false },
      close: () => {},
    };
    const callbacks = { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback: vi.fn() };
    const presenter: Presenter = { present: () => true, destroy: () => {} };
    const make = () =>
      createWebTransportRuntime({
        sessionId: "s1",
        authToken: "auth",
        coords: COORDS,
        canvas: document.createElement("canvas"),
        callbacks,
        deps: { createTransport: () => fake, createPresenter: async () => presenter },
      });
    for (const code of ["taken_over", "session_ended", "auth_failed"]) {
      const rt = make();
      rt.start();
      await vi.waitFor(() => expect(refuse).toBeDefined());
      rt.destroy();
      refuse(new TransportError(code));
      sink.end({ code: 4410, reason: "" });
      sink.end({ code: 4404, reason: "" });
      await flush();
      refuse = undefined as never;
    }
    expect(callbacks.onSessionTakenOver).not.toHaveBeenCalled();
    expect(callbacks.onDisconnectSuspected).not.toHaveBeenCalled();
    expect(callbacks.onTransportFailed).not.toHaveBeenCalled();
    expect(callbacks.onFallback).not.toHaveBeenCalled();
  });

  it("falls back, not fails, when the browser cannot decode the stream", async () => {
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const callbacks = { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback: vi.fn() };
    const presenter: Presenter = { present: () => true, destroy: () => {} };
    const rt = createWebTransportRuntime({
      sessionId: "s1",
      authToken: "auth",
      coords: COORDS,
      canvas: document.createElement("canvas"),
      callbacks,
      deps: {
        createTransport: (o) => new WebTransportMedia({ ...o, createWebTransport: agent.create, sleep: async () => {} }),
        createPresenter: async () => presenter,
        decoder: { isConfigSupported: async (c) => ({ supported: false, config: c }) },
      },
    });
    rt.start();
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("decoder_unsupported", expect.any(String)));
    expect(callbacks.onTransportFailed).not.toHaveBeenCalled();
  });

  it("asks for one keyframe when the tab becomes visible again", async () => {
    const { agent, rt } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    const vis = vi.spyOn(document, "visibilityState", "get");
    vis.mockReturnValue("hidden");
    document.dispatchEvent(new Event("visibilitychange"));
    vis.mockReturnValue("visible");
    document.dispatchEvent(new Event("visibilitychange"));
    await vi.waitFor(() => expect(agent.sent("keyframe_request")).toEqual([{ type: "keyframe_request", reason: "loss" }]));
    rt.destroy();
  });
});

describe("WebTransportMedia close once connected", () => {
  async function connected(agent: FakeAgent, sink: Partial<MediaSink> = {}) {
    agent.replies = [[helloAck(0, avcC())]];
    const t = transport(agent, { ticker: () => () => {} });
    await t.connect({ ...NO_SINK, ...sink });
    return t;
  }
  const keyframe = (frameSeq: number) => packetize({ configId: 0, frameSeq, keyframe: true, data: bytes(10, frameSeq) });

  it.each([
    ["reset", (a: FakeAgent) => void (a.controlReset = true)],
    ["blocked", (a: FakeAgent) => void (a.hold = "write")],
  ])("closes the session though its control stream is %s and the bye cannot leave", async (_, breakControl) => {
    vi.useFakeTimers();
    const agent = new FakeAgent();
    const t = await connected(agent);
    breakControl(agent);
    t.close();
    await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS);
    expect(agent.last.closes).toEqual([{ closeCode: 0, reason: "" }]);
  });

  it("feeds the sink nothing after close(), from datagrams already in flight", async () => {
    const agent = new FakeAgent();
    agent.closeEndsDatagrams = false;
    const units: number[] = [];
    const t = await connected(agent, { unit: (u) => units.push(u.frameSeq) });
    agent.last.datagrams(keyframe(1));
    await vi.waitFor(() => expect(units).toEqual([1]));
    t.close();
    agent.last.datagrams(keyframe(2));
    await flush();
    expect(units).toEqual([1]);
  });

  it("ends the connection when the datagram path throws, not left up with no video", async () => {
    const agent = new FakeAgent();
    const ends: TransportEnd[] = [];
    await connected(agent, {
      unit: () => {
        throw new Error("boom");
      },
      end: (e) => ends.push(e),
    });
    agent.last.datagrams(keyframe(1));
    await vi.waitFor(() => expect(ends).toEqual([{ code: 4400, reason: "boom" }]));
  });
});

// ── Fallback to WebRTC (control-api.md §Transport fallback) ─────────────────

describe("WebTransportMedia loss-recovery timer", () => {
  /** Connects with only the recovery tick as an interval, and returns the handle of that tick. */
  async function connected(agent: FakeAgent) {
    vi.useFakeTimers();
    agent.replies = [[helloAck(0, avcC())]];
    const set = vi.spyOn(globalThis, "setInterval");
    const cleared = vi.spyOn(globalThis, "clearInterval");
    const t = transport(agent, { ticker: () => () => {} });
    await t.connect(NO_SINK);
    expect(set).toHaveBeenCalledTimes(1);
    return { t, tick: set.mock.results[0].value, cleared };
  }

  it("is stopped by close(), not left to a `closed` that a connection may never report", async () => {
    const agent = new FakeAgent();
    agent.closeNeverSettles = true;
    const { t, tick, cleared } = await connected(agent);
    t.close();
    expect(cleared).toHaveBeenCalledWith(tick);
  });

  it("is stopped when the connection closes by itself", async () => {
    const agent = new FakeAgent();
    const { tick, cleared } = await connected(agent);
    agent.last.closeWith(4400);
    await vi.waitFor(() => expect(cleared).toHaveBeenCalledWith(tick));
  });
});

describe("WebTransportMedia unreachable agent", () => {
  it("gives up on a handshake that never finishes, well before the connect deadline", async () => {
    vi.useFakeTimers();
    const agent = new FakeAgent();
    agent.hold = "ready";
    const result = transport(agent).connect(NO_SINK).catch((e: TransportError) => e);
    await vi.advanceTimersByTimeAsync(HANDSHAKE_DEADLINE_MS + 1);
    expect(await result).toMatchObject({ code: "connect_timeout" });
    expect(HANDSHAKE_DEADLINE_MS).toBeLessThan(CONNECT_DEADLINE_MS);
    expect(agent.conns[0].closes).toHaveLength(1);
  });

  it("keeps retrying a host that completed the handshake, up to the connect deadline", async () => {
    // Not ready, or an answer Chrome dropped: both are a reachable host, so neither counts toward
    // the handshake bound.
    const agent = new FakeAgent();
    agent.replies = [[{ type: "teardown" }]];
    let now = 0;
    const clock = { sleep: async (ms: number) => void (now += ms * 40), now: () => now };
    await expect(transport(agent, clock).connect(NO_SINK)).rejects.toMatchObject({ code: "connect_timeout" });
    expect(now).toBeGreaterThanOrEqual(CONNECT_DEADLINE_MS);
  });
});

describe("createWebTransportRuntime fallback", () => {
  function setup(
    deps: Partial<WebTransportRuntimeDeps> = {},
    extraCfg: Partial<Pick<WebTransportRuntimeConfig, "launchHeight" | "streamRungs">> = {},
  ) {
    /** One per connection the runtime brought up; `sendInput` is what that capture sends with. */
    const captures: { sendInput: (m: InputMsg) => void; cleanup: ReturnType<typeof vi.fn>; engage: ReturnType<typeof vi.fn> }[] = [];
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    const presenter: Presenter = { present: (f) => (f.close(), true), destroy: vi.fn() };
    const callbacks = { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback: vi.fn(), onCodecSwitched: vi.fn() };
    const rt = createWebTransportRuntime({
      sessionId: "s1",
      authToken: "auth",
      coords: COORDS,
      canvas: document.createElement("canvas"),
      ...extraCfg,
      callbacks,
      deps: {
        createTransport: (o) => new WebTransportMedia({ ...o, createWebTransport: agent.create, sleep: async () => {} }),
        createPresenter: async () => presenter,
        decoder: {
          createDecoder: (init) => new FakeDecoder(init) as unknown as VideoDecoder,
          isConfigSupported: async (c) => ({ supported: true, config: c }),
        },
        setupCapture: ((o: { sendInput: (m: InputMsg) => void }) => {
          const c = { sendInput: o.sendInput, getMetrics: vi.fn(() => ({ gamepadCount: 0 })), cleanup: vi.fn(), engage: vi.fn(() => null), release: vi.fn(), syncKeyboardLock: vi.fn(), setMouse: vi.fn(), setVirtualPad: vi.fn() };
          captures.push(c);
          return c;
        }) as never,
        ...deps,
      },
    });
    return { agent, callbacks, rt, captures };
  }

  beforeEach(() => {
    vi.mocked(getSession).mockReset();
    vi.mocked(getSession).mockResolvedValue({ session: { state: "running" } } as never);
    vi.mocked(mintTransportToken).mockReset();
    vi.mocked(mintTransportToken).mockResolvedValue({
      transport_options: { webtransport: { ...COORDS, token: "tok-2" } },
    } as never);
  });

  it("connect refused: falls back with connect_failed and the connection closed", async () => {
    const { agent, callbacks, rt } = setup();
    agent.refuseHandshake = true;
    rt.start();
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("connect_failed", expect.any(String)));
    expect(agent.conns).toHaveLength(1);
    expect(agent.sent("hello")).toHaveLength(0);
    expect(callbacks.onTransportFailed).not.toHaveBeenCalled();
    expect(rt.getSnapshot().status).toMatch(/falling back to WebRTC/);
  });

  it("connect timeout: falls back with connect_timeout", async () => {
    vi.useFakeTimers();
    const { agent, callbacks, rt } = setup();
    agent.hold = "ready";
    rt.start();
    await vi.advanceTimersByTimeAsync(HANDSHAKE_DEADLINE_MS + 1);
    expect(callbacks.onFallback).toHaveBeenCalledWith("connect_timeout", expect.any(String));
    expect(callbacks.onFallback).toHaveBeenCalledTimes(1);
  });

  it("handshake version mismatch: falls back with unsupported_version", async () => {
    const { agent, callbacks, rt } = setup();
    agent.replies = [[{ ...helloAck(0, avcC()), wt_proto: 2 }]];
    rt.start();
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("unsupported_version", expect.any(String)));
    expect(agent.conns[0].closes).toHaveLength(1);
  });

  it("hello refused: falls back with the agent's reason, after one re-mint for auth_failed", async () => {
    const { agent, callbacks, rt } = setup();
    agent.replies = [[{ type: "error", code: "auth_failed" }]];
    rt.start();
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("auth_failed", expect.any(String)));
    expect(agent.sent("hello").map((h) => h.token)).toEqual(["tok-1", "tok-2"]);

    const other = setup();
    other.agent.replies = [[{ type: "error", code: "takeover_rate_limited" }]];
    other.rt.start();
    await vi.waitFor(() => expect(other.callbacks.onFallback).toHaveBeenCalledWith("takeover_rate_limited", expect.any(String)));
  });

  it("a non-TransportError thrown during connect falls back as internal and keeps its name and message (#1403)", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { callbacks, rt } = setup({
      createTransport: () => ({ connect: () => Promise.reject(new TypeError("datagrams are not readable")), close: async () => {} }) as never,
    });
    rt.start();
    await vi.waitFor(() =>
      expect(callbacks.onFallback).toHaveBeenCalledWith("internal", "internal: TypeError: datagrams are not readable"),
    );
    expect(warn).toHaveBeenCalledWith("webtransport: falling back to WebRTC:", "internal: TypeError: datagrams are not readable");
  });

  it("a refusal falls back with its code in the cause (#1403)", async () => {
    const { agent, callbacks, rt } = setup();
    agent.replies = [[{ type: "error", code: "unsupported_version" }]];
    rt.start();
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("unsupported_version", "unsupported_version"));
  });

  it("a code outside the contract's vocabulary is reported as internal", async () => {
    const { agent, callbacks, rt } = setup();
    agent.replies = [[{ type: "error", code: "bad_request" }]];
    rt.start();
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("internal", expect.any(String)));
  });

  it("mid-session loss: one reconnect on a fresh token, then falls back with stream_lost", async () => {
    const { agent, callbacks, rt } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.closeWith(4400);
    await vi.waitFor(() => expect(agent.sent("hello").map((h) => h.token)).toEqual(["tok-1", "tok-2"]));
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    expect(callbacks.onFallback).not.toHaveBeenCalled();
    agent.last.closeWith(4400);
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.any(String)));
    expect(callbacks.onFallback).toHaveBeenCalledTimes(1);
  });

  describe("a path that reorders and damages the picture (#1330)", () => {
    /** Up with a known round trip and retransmit window (the reorder window opens only then), then
     *  60 fps, a keyframe every `gop` frames (30): `swap` sends each pair of frames second one first, the first
     *  that many ms later (`true`: 25 ms, as a 20 ms spread; a function of the time: per pair, `false`
     *  in order); `lose` drops one delta in ten, which the
     *  client gives up and asks a keyframe for; `discard` skips a `pkt_seq` without dropping the
     *  frame (modeling Chrome discarding a late datagram that NACK repaired under a fresh `pkt_seq`,
     *  so the gap expires past MAX_REORDER_MS with 0 keyframe requests). Runs `ms` or until the
     *  connection closes; returns how long it ran. */
    async function streamFor(s: ReturnType<typeof setup>, ms: number, o: { swap: boolean | number | ((ms: number) => number | false); lose: boolean | ((ms: number) => boolean); discard?: boolean; gop?: number; configId?: number; keyFirst?: boolean }, from = { seq: 0, pkt: { n: 0 } }) {
      let ran = 0;
      const configId = o.configId ?? 0;
      for (; ran < ms && s.rt.getSnapshot().channelOpen; ran += 33) {
        const lose = typeof o.lose === "function" ? o.lose(ran) : o.lose;
        const swap = typeof o.swap === "function" ? o.swap(ran) : o.swap;
        const lateMs = swap === true ? 25 : Number(swap);
        if (o.discard && from.seq % 10 === 2) from.pkt.n++;
        const pair = [from.seq, from.seq + 1].filter((q) => !(lose && q % 10 === 3));
        from.seq += 2;
        const d = pair.map((q, i) => packetize({ configId, frameSeq: q & 0xffff, keyframe: (o.keyFirst && ran === 0 && i === 0) || q % (o.gop ?? 30) === 0, data: bytes(10, q) }, from.pkt));
        if (swap === false || d.length < 2) {
          s.agent.last.datagrams(d.flat());
          await vi.advanceTimersByTimeAsync(33);
          continue;
        }
        s.agent.last.datagrams(d[1]);
        await vi.advanceTimersByTimeAsync(lateMs);
        if (!s.rt.getSnapshot().channelOpen) break;
        s.agent.last.datagrams(d[0]);
        await vi.advanceTimersByTimeAsync(33 - lateMs);
      }
      return ran;
    }
    async function up(
      rttMs = 20,
      init?: { width: number; height: number; streamRungs?: ReadonlyArray<readonly [number, number]> },
    ) {
      vi.useFakeTimers();
      const s = setup({}, init?.streamRungs ? { streamRungs: init.streamRungs, launchHeight: init.height } : {});
      s.agent.replies = [[{ ...helloAck(0, avcC(), init?.width ?? 1920, init?.height ?? 1080), retransmit_window_ms: 250 }]];
      s.rt.start();
      await vi.advanceTimersByTimeAsync(10);
      s.agent.last.control({ type: "pong", id: 1, tc: performance.now() - rttMs, ts: 0, tw: 0 });
      return s;
    }
    /** One second the reorder rule counted, as its cause names it. */
    const SECOND = String.raw`\d+ late p99 (\d+|\?) ms \d+ kf`;

    it("falls back with a reorder: cause, without the reconnect, once the picture has been up 5 s and frames are given up 3 seconds running", async () => {
      const s = await up();
      const from = { seq: 0, pkt: { n: 0 } };
      expect(await streamFor(s, 7_500, { swap: true, lose: true }, from)).toBeGreaterThanOrEqual(7_500);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      await streamFor(s, 2_000, { swap: true, lose: true }, from);
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(new RegExp(`^stream_lost: reorder: ${SECOND}, `)));
      expect(s.agent.sent("hello")).toHaveLength(1);
      s.rt.destroy();
    });

    it("falls back once frames are given up in 3 of 5 seconds, never 3 in a row (#1446)", async () => {
      const s = await up();
      // Loss 300-700 ms into every second second: the reorder rule ticks each second from the connect.
      const ran = await streamFor(s, 15_000, { swap: true, lose: (ms) => ms % 2_000 >= 1_300 && ms % 2_000 < 1_700 });
      expect(ran).toBeLessThan(15_000);
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(new RegExp(`^stream_lost: reorder: (${SECOND}, ){2}${SECOND}$`)));
      s.rt.destroy();
    });

    it("falls back once frames are given up in 3 of 10 seconds, never 3 of 5 (#1446: a 20 ms spread at 360p)", async () => {
      const s = await up();
      // The same loss in every fourth second: no five seconds hold three damaged, nine do.
      const ran = await streamFor(s, 20_000, { swap: true, lose: (ms) => ms % 4_000 >= 1_300 && ms % 4_000 < 1_700 });
      expect(ran).toBeLessThan(20_000);
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(new RegExp(`^stream_lost: reorder: (${SECOND}, ){2}${SECOND}$`)));
      s.rt.destroy();
    });

    it("falls back on the 3rd damaged second when severe reordering collapses 1080 -> 720 -> 540 with no keyframe asks (#1446, #1759)", async () => {
      const s = await up();
      const from = { seq: 0, pkt: { n: 0 } };
      // Clean for 6 s so the startup grace (MEDIA_SILENCE_MS) has passed at 1080p.
      expect(await streamFor(s, 6_000, { swap: false, lose: false }, from)).toBeGreaterThanOrEqual(6_000);
      // Severe reordering (p99 20 ms) with Chrome datagram discards, zero keyframe asks: step 1080 -> 720 (damaged #1).
      s.agent.last.control(helloAck(1, avcC(), 1280, 720));
      await vi.advanceTimersByTimeAsync(0);
      expect(await streamFor(s, 1_000, { swap: 20, lose: false, discard: true, configId: 1, keyFirst: true }, from)).toBeGreaterThanOrEqual(1_000);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      // Step 720 -> 540 (damaged #2: shrank and >= 2 rungs below launch).
      s.agent.last.control(helloAck(2, avcC(), 960, 540));
      await vi.advanceTimersByTimeAsync(0);
      expect(await streamFor(s, 1_000, { swap: 20, lose: false, discard: true, configId: 2, keyFirst: true }, from)).toBeGreaterThanOrEqual(1_000);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      // Hold at 540 (damaged #3: still >= 2 rungs below launch -> falls back).
      await streamFor(s, 1_500, { swap: 20, lose: false, discard: true, configId: 2 }, from);
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(s.agent.sent("keyframe_request")).toHaveLength(0);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
      expect(s.agent.sent("hello")).toHaveLength(1);
      s.rt.destroy();
    });

    it("never falls back when p99 lateness is 10 ms even if the ladder collapses to 360p (#1446, #1759)", async () => {
      const s = await up();
      const from = { seq: 0, pkt: { n: 0 } };
      expect(await streamFor(s, 6_000, { swap: false, lose: false }, from)).toBeGreaterThanOrEqual(6_000);
      for (const [id, w, h] of [[1, 1280, 720], [2, 960, 540], [3, 640, 360]] as const) {
        s.agent.last.control(helloAck(id, avcC(), w, h));
        await vi.advanceTimersByTimeAsync(0);
        expect(await streamFor(s, 1_000, { swap: 10, lose: false, discard: true, configId: id, keyFirst: true }, from)).toBeGreaterThanOrEqual(1_000);
      }
      expect(await streamFor(s, 10_000, { swap: 10, lose: false, discard: true, configId: 3 }, from)).toBeGreaterThanOrEqual(10_000);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      s.rt.destroy();
    });

    it("never falls back on a rate cap with no reordering even if the ladder collapses to 360p (#1446, #1759)", async () => {
      const s = await up();
      const from = { seq: 0, pkt: { n: 0 } };
      expect(await streamFor(s, 6_000, { swap: false, lose: false }, from)).toBeGreaterThanOrEqual(6_000);
      for (const [id, w, h] of [[1, 1280, 720], [2, 960, 540], [3, 640, 360]] as const) {
        s.agent.last.control(helloAck(id, avcC(), w, h));
        await vi.advanceTimersByTimeAsync(0);
        expect(await streamFor(s, 1_000, { swap: false, lose: false, configId: id, keyFirst: true }, from)).toBeGreaterThanOrEqual(1_000);
      }
      expect(await streamFor(s, 10_000, { swap: false, lose: false, configId: 3 }, from)).toBeGreaterThanOrEqual(10_000);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      s.rt.destroy();
    });

    it("never falls back when a clean rate-capped link settles at 720p for 60 s with no severe reordering (#1446)", async () => {
      const s = await up();
      const from = { seq: 0, pkt: { n: 0 } };
      // Startup grace passes cleanly at 1080p.
      expect(await streamFor(s, 6_000, { swap: false, lose: false }, from)).toBeGreaterThanOrEqual(6_000);
      // Rate cap steps the ladder down to 720p (two rungs below 1080p) and holds there for 65 s with no reordering.
      s.agent.last.control(helloAck(1, avcC(), 1280, 720));
      await vi.advanceTimersByTimeAsync(0);
      expect(await streamFor(s, 65_000, { swap: false, lose: false, configId: 1, keyFirst: true }, from)).toBeGreaterThanOrEqual(65_000);
      expect(s.agent.sent("keyframe_request")).toHaveLength(0);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      s.rt.destroy();
    });

    it("never falls back on a CREORD-style capped link with 15-60 ms late p99 and an intact picture at 720p (#1446)", async () => {
      const s = await up();
      const from = { seq: 0, pkt: { n: 0 } };
      // Startup grace passes cleanly at 1080p.
      expect(await streamFor(s, 6_000, { swap: false, lose: false }, from)).toBeGreaterThanOrEqual(6_000);
      // Capped link + mild 5 ms reordering: cap queue stretches late p99 to 25-30 ms (>= 15 ms),
      // ladder steps 1080p -> 900p -> 720p, but every datagram arrives (0 expired, 0 keyframe asks).
      s.agent.last.control(helloAck(1, avcC(), 1600, 900));
      await vi.advanceTimersByTimeAsync(0);
      expect(await streamFor(s, 3_000, { swap: 25, lose: false, discard: false, configId: 1, keyFirst: true }, from)).toBeGreaterThanOrEqual(3_000);
      s.agent.last.control(helloAck(2, avcC(), 1280, 720));
      await vi.advanceTimersByTimeAsync(0);
      expect(await streamFor(s, 20_000, { swap: 30, lose: false, discard: false, configId: 2, keyFirst: true }, from)).toBeGreaterThanOrEqual(20_000);
      expect(s.agent.sent("keyframe_request")).toHaveLength(0);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      s.rt.destroy();
    });

    it("at 4K (2160p), stepping one rung to 1440p under severe reordering does not count as collapse; two rungs down (1080p) does (#1446)", async () => {
      const rungs4k: [number, number][] = [
        [3840, 2160],
        [2560, 1440],
        [1920, 1080],
        [1600, 900],
        [1280, 720],
        [960, 540],
        [640, 360],
      ];
      const s = await up(20, { width: 3840, height: 2160, streamRungs: rungs4k });
      const from = { seq: 0, pkt: { n: 0 } };
      expect(await streamFor(s, 6_000, { swap: false, lose: false }, from)).toBeGreaterThanOrEqual(6_000);
      // Step one rung down (2160 -> 1440) and hold for 12 s under severe reordering + Chrome discards.
      // 1440p is only one rung below 2160p (not sustained collapse), so it must not fall back.
      s.agent.last.control(helloAck(1, avcC(), 2560, 1440));
      await vi.advanceTimersByTimeAsync(0);
      expect(await streamFor(s, 12_000, { swap: 20, lose: false, discard: true, configId: 1, keyFirst: true }, from)).toBeGreaterThanOrEqual(12_000);
      expect(s.agent.sent("keyframe_request")).toHaveLength(0);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      // Step two rungs below launch (1440 -> 1080) under the same severe reordering + discards -> falls back within 15 s.
      s.agent.last.control(helloAck(2, avcC(), 1920, 1080));
      await vi.advanceTimersByTimeAsync(0);
      const afterTwoRungs = await streamFor(s, 15_000, { swap: 20, lose: false, discard: true, configId: 2, keyFirst: true }, from);
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(afterTwoRungs).toBeLessThan(15_000);
      expect(s.agent.sent("keyframe_request")).toHaveLength(0);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
      s.rt.destroy();
    });

    it("falls back within 15 s when a 10 ms-style severe reordering link sits at 720p with no keyframe asks (#1446)", async () => {
      const s = await up();
      const from = { seq: 0, pkt: { n: 0 } };
      // Startup grace passes cleanly at 1080p.
      expect(await streamFor(s, 6_000, { swap: false, lose: false }, from)).toBeGreaterThanOrEqual(6_000);
      // Severe reordering (p99 >= 15 ms) with Chrome datagram discards, zero keyframe asks: 4 s at 1080p before the ladder steps to 720p.
      const beforeShrink = await streamFor(s, 4_000, { swap: 18, lose: false, discard: true }, from);
      expect(beforeShrink).toBeGreaterThanOrEqual(4_000);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      // Step to 720p (two rungs below 1080p) and stay at 720p (never reaching 540p) under continuous severe reordering + discards.
      s.agent.last.control(helloAck(1, avcC(), 1280, 720));
      await vi.advanceTimersByTimeAsync(0);
      const afterShrink = await streamFor(s, 11_000, { swap: 18, lose: false, discard: true, configId: 1, keyFirst: true }, from);
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(beforeShrink + afterShrink).toBeLessThan(15_000);
      expect(s.agent.sent("keyframe_request")).toHaveLength(0);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
      expect(s.agent.sent("hello")).toHaveLength(1);
      s.rt.destroy();
    });

    it("never falls back on collapse when one severe second is followed by clean in-order seconds at half height (#1446)", async () => {
      const s = await up();
      const from = { seq: 0, pkt: { n: 0 } };
      // Startup grace passes at 1080p.
      expect(await streamFor(s, 6_000, { swap: false, lose: false }, from)).toBeGreaterThanOrEqual(6_000);
      // Step to 540p (three rungs below launch) and inject one severe second with discards and zero keyframe asks.
      s.agent.last.control(helloAck(1, avcC(), 960, 540));
      await vi.advanceTimersByTimeAsync(0);
      expect(await streamFor(s, 1_000, { swap: 20, lose: false, discard: true, configId: 1, keyFirst: true }, from)).toBeGreaterThanOrEqual(1_000);
      // Reordering ends: 10 s of completely in-order delivery (p99 === null) while still at 540p.
      expect(await streamFor(s, 10_000, { swap: false, lose: false, configId: 1 }, from)).toBeGreaterThanOrEqual(10_000);
      expect(s.agent.sent("keyframe_request")).toHaveLength(0);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      s.rt.destroy();
    });

    it("counts a burst of queued worker ticks 2 ms apart as at most one damaged second (#1446)", async () => {
      vi.useFakeTimers();
      let secondTick: () => void = () => {};
      let feedbackTick: () => void = () => {};
      const agent = new FakeAgent();
      agent.replies = [[{ ...helloAck(0, avcC()), retransmit_window_ms: 250 }]];
      const s = setup({
        createTransport: (o) =>
          new WebTransportMedia({
            ...o,
            createWebTransport: agent.create,
            sleep: async () => {},
            ticker: (ms, onTick) => {
              if (ms === 1_000) secondTick = onTick;
              else if (ms === 50) feedbackTick = onTick;
              return () => {};
            },
          }),
      });
      const from = { seq: 0, pkt: { n: 0 } };
      s.rt.start();
      await vi.advanceTimersByTimeAsync(10);
      agent.last.control({ type: "pong", id: 1, tc: performance.now() - 20, ts: 0, tw: 0 });
      // Drive startup grace cleanly at 1080p, advancing feedback and second ticks manually.
      for (let sec = 0; sec < 6; sec++) {
        for (let k = 0; k < 31; k++) {
          const d = packetize({ configId: 0, frameSeq: from.seq & 0xffff, keyframe: from.seq % 30 === 0, data: bytes(10, from.seq) }, from.pkt);
          from.seq++;
          agent.last.datagrams(d);
          await vi.advanceTimersByTimeAsync(33);
          feedbackTick();
        }
        secondTick();
      }
      // Step down to 540p and produce 1 s (~1023 ms) of severe reordering (p99 = 20 ms) + datagram discard in the rolling window.
      agent.last.control(helloAck(1, avcC(), 960, 540));
      await vi.advanceTimersByTimeAsync(0);
      for (let k = 0; k < 31; k++) {
        if (k === 1) from.pkt.n++;
        const d0 = packetize({ configId: 1, frameSeq: from.seq & 0xffff, keyframe: k === 0, data: bytes(10, from.seq) }, from.pkt);
        from.seq++;
        const d1 = packetize({ configId: 1, frameSeq: from.seq & 0xffff, keyframe: false, data: bytes(10, from.seq) }, from.pkt);
        from.seq++;
        agent.last.datagrams(d1);
        await vi.advanceTimersByTimeAsync(20);
        agent.last.datagrams(d0);
        await vi.advanceTimersByTimeAsync(13);
        feedbackTick();
      }
      // Simulate a main-thread stall releasing 3 queued Worker ticks 2 ms apart on the same window:
      // ping cadence stays independent of the reorder decision, while the window votes at most once.
      const pingsBefore = agent.sent("ping").length;
      secondTick();
      await vi.advanceTimersByTimeAsync(2);
      secondTick();
      await vi.advanceTimersByTimeAsync(2);
      secondTick();
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(agent.sent("ping")).toHaveLength(pingsBefore + 3);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();

      // Two more genuine elapsed one-second windows with severe reordering + datagram discards reach 3 and fall back.
      for (let extra = 0; extra < 2; extra++) {
        for (let k = 0; k < 31; k++) {
          if (k === 1) from.pkt.n++;
          const d0 = packetize({ configId: 1, frameSeq: from.seq & 0xffff, keyframe: false, data: bytes(10, from.seq) }, from.pkt);
          from.seq++;
          const d1 = packetize({ configId: 1, frameSeq: from.seq & 0xffff, keyframe: false, data: bytes(10, from.seq) }, from.pkt);
          from.seq++;
          agent.last.datagrams(d1);
          await vi.advanceTimersByTimeAsync(20);
          agent.last.datagrams(d0);
          await vi.advanceTimersByTimeAsync(13);
        }
        secondTick();
      }
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
      s.rt.destroy();
    });

    it("counts one 8-fill burst at 970-977 ms once even when callbacks fire at 1000 and 1950 ms (#1446)", async () => {
      vi.useFakeTimers();
      let secondTick: () => void = () => {};
      let feedbackTick: () => void = () => {};
      const agent = new FakeAgent();
      agent.replies = [[{ ...helloAck(0, avcC()), retransmit_window_ms: 250 }]];
      const s = setup({
        createTransport: (o) =>
          new WebTransportMedia({
            ...o,
            createWebTransport: agent.create,
            sleep: async () => {},
            ticker: (ms, onTick) => {
              if (ms === 1_000) secondTick = onTick;
              else if (ms === 50) feedbackTick = onTick;
              return () => {};
            },
          }),
      });
      const from = { seq: 0, pkt: { n: 0 } };
      const pushClean = (configId: number, keyframe: boolean) => {
        const d = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe, data: bytes(10, from.seq) }, from.pkt);
        from.seq++;
        agent.last.datagrams(d);
      };
      const pushLateBurst = async (configId: number, openBaseMs: number, lateMs: number, count: number) => {
        // Open one discarded `pkt_seq` gap 200 ms earlier so it expires (> MAX_REORDER_MS) inside this window.
        await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs - 200 - performance.now()));
        from.pkt.n++;
        pushClean(configId, false);
        const delayed: Uint8Array[][] = [];
        for (let k = 0; k < count; k++) {
          const d0 = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe: false, data: bytes(10, from.seq) }, from.pkt);
          from.seq++;
          const d1 = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe: false, data: bytes(10, from.seq) }, from.pkt);
          from.seq++;
          delayed.push(d0);
          await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs + k - performance.now()));
          agent.last.datagrams(d1);
        }
        for (let k = 0; k < count; k++) {
          await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs + lateMs + k - performance.now()));
          agent.last.datagrams(delayed[k]);
        }
      };

      s.rt.start();
      await vi.advanceTimersByTimeAsync(10);
      agent.last.control({ type: "pong", id: 1, tc: performance.now() - 20, ts: 0, tw: 0 });
      for (let sec = 1; sec <= 6; sec++) {
        pushClean(0, sec === 1);
        await vi.advanceTimersByTimeAsync(sec * 1_000 - performance.now());
        feedbackTick();
        secondTick();
      }
      // Step to 540p (half launch height) at t = 6000 ms.
      agent.last.control(helloAck(1, avcC(), 960, 540));
      await vi.advanceTimersByTimeAsync(0);
      pushClean(1, true);

      // Eight severe fills (35 ms late) at 6970..6977 ms (970..977 ms into window 6).
      await pushLateBurst(1, 6_935, 35, 8);
      // Callback 1 at 7000 ms (1000 ms) -> counts window 6 (vote #1).
      await vi.advanceTimersByTimeAsync(7_000 - performance.now());
      const pingsBefore = agent.sent("ping").length;
      secondTick();
      // Callback 2 at 7950 ms (1950 ms, 950 ms later) -> must NOT recount the 6970..6977 ms burst.
      await vi.advanceTimersByTimeAsync(7_950 - performance.now());
      secondTick();
      await vi.advanceTimersByTimeAsync(0);
      expect(agent.sent("ping")).toHaveLength(pingsBefore + 2);
      // Clean window 7 completes at 8000 ms with 0 fills -> still 1 vote.
      await vi.advanceTimersByTimeAsync(8_000 - performance.now());
      pushClean(1, false);
      secondTick();
      // One more genuine severe window (window 8) -> total votes MUST be 2, not 3 (no fallback).
      await pushLateBurst(1, 8_500, 35, 8);
      await vi.advanceTimersByTimeAsync(9_000 - performance.now());
      secondTick();
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();

      // A third genuine severe window (window 9) reaches 3 votes and falls back.
      await pushLateBurst(1, 9_500, 35, 8);
      await vi.advanceTimersByTimeAsync(10_000 - performance.now());
      secondTick();
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
      s.rt.destroy();
    });

    it("a late callback that drains three old severe windows does not fall back on expired votes (#1446)", async () => {
      vi.useFakeTimers();
      let secondTick: () => void = () => {};
      let feedbackTick: () => void = () => {};
      const agent = new FakeAgent();
      agent.replies = [[{ ...helloAck(0, avcC()), retransmit_window_ms: 250 }]];
      const s = setup({
        createTransport: (o) =>
          new WebTransportMedia({
            ...o,
            createWebTransport: agent.create,
            sleep: async () => {},
            ticker: (ms, onTick) => {
              if (ms === 1_000) secondTick = onTick;
              else if (ms === 50) feedbackTick = onTick;
              return () => {};
            },
          }),
      });
      const from = { seq: 0, pkt: { n: 0 } };
      const pushClean = (configId: number, keyframe: boolean) => {
        const d = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe, data: bytes(10, from.seq) }, from.pkt);
        from.seq++;
        agent.last.datagrams(d);
      };
      const pushLateBurst = async (configId: number, openBaseMs: number, lateMs: number, count: number) => {
        // Open one discarded `pkt_seq` gap 200 ms earlier so it expires (> MAX_REORDER_MS) inside this window.
        await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs - 200 - performance.now()));
        from.pkt.n++;
        pushClean(configId, false);
        const delayed: Uint8Array[][] = [];
        for (let k = 0; k < count; k++) {
          const d0 = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe: false, data: bytes(10, from.seq) }, from.pkt);
          from.seq++;
          const d1 = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe: false, data: bytes(10, from.seq) }, from.pkt);
          from.seq++;
          delayed.push(d0);
          await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs + k - performance.now()));
          agent.last.datagrams(d1);
        }
        for (let k = 0; k < count; k++) {
          await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs + lateMs + k - performance.now()));
          agent.last.datagrams(delayed[k]);
        }
      };

      s.rt.start();
      await vi.advanceTimersByTimeAsync(10);
      agent.last.control({ type: "pong", id: 1, tc: performance.now() - 20, ts: 0, tw: 0 });
      for (let sec = 1; sec <= 6; sec++) {
        pushClean(0, sec === 1);
        await vi.advanceTimersByTimeAsync(sec * 1_000 - performance.now());
        feedbackTick();
        secondTick();
      }
      // Step to 540p (half launch height) at t = 6000 ms.
      agent.last.control(helloAck(1, avcC(), 960, 540));
      await vi.advanceTimersByTimeAsync(0);
      pushClean(1, true);

      // Three severe windows (6, 7, 8), each its own vote, but no callback runs until 21000 ms.
      await pushLateBurst(1, 6_500, 35, 8);
      await pushLateBurst(1, 7_500, 35, 8);
      await pushLateBurst(1, 8_500, 35, 8);
      // One delayed callback at 21000 ms drains windows 6..20. Votes 6..8 are older than the
      // 10-window history ending at the latest closed window (20, keeping 11..20), so they must not fall back.
      // Pictures keep arriving (so no silence fallback), but no once-a-second callback runs.
      for (let t = 9_500; t <= 21_000; t += 500) {
        await vi.advanceTimersByTimeAsync(t - performance.now());
        pushClean(1, false);
      }
      secondTick();
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      s.rt.destroy();
    });

    async function runReorderWindowSchedule(opts: {
      severeWindows: number[];
      drainAtMs: number;
      onTime?: boolean;
      freezeMediaNowAtMs?: number;
    }) {
      vi.useRealTimers();
      vi.useFakeTimers();
      let secondTick: () => void = () => {};
      let feedbackTick: () => void = () => {};
      let frozenNow: number | null = null;
      const agent = new FakeAgent();
      agent.replies = [[{ ...helloAck(0, avcC()), retransmit_window_ms: 250 }]];
      const s = setup({
        createTransport: (o) =>
          new WebTransportMedia({
            ...o,
            createWebTransport: agent.create,
            sleep: async () => {},
            now: () => frozenNow ?? performance.now(),
            ticker: (ms, onTick) => {
              if (ms === 1_000) secondTick = onTick;
              else if (ms === 50) feedbackTick = onTick;
              return () => {};
            },
          }),
      });
      const from = { seq: 0, pkt: { n: 0 } };
      const pushClean = (configId: number, keyframe: boolean) => {
        const d = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe, data: bytes(10, from.seq) }, from.pkt);
        from.seq++;
        agent.last.datagrams(d);
      };
      const pushLateBurst = async (configId: number, openBaseMs: number, lateMs: number, count: number) => {
        // Open one discarded `pkt_seq` gap 200 ms earlier so it expires (> MAX_REORDER_MS) inside this window.
        await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs - 200 - performance.now()));
        from.pkt.n++;
        pushClean(configId, false);
        const delayed: Uint8Array[][] = [];
        for (let k = 0; k < count; k++) {
          const d0 = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe: false, data: bytes(10, from.seq) }, from.pkt);
          from.seq++;
          const d1 = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe: false, data: bytes(10, from.seq) }, from.pkt);
          from.seq++;
          delayed.push(d0);
          await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs + k - performance.now()));
          agent.last.datagrams(d1);
        }
        for (let k = 0; k < count; k++) {
          await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs + lateMs + k - performance.now()));
          agent.last.datagrams(delayed[k]);
        }
      };

      s.rt.start();
      await vi.advanceTimersByTimeAsync(10);
      agent.last.control({ type: "pong", id: 1, tc: performance.now() - 20, ts: 0, tw: 0 });
      for (let sec = 1; sec <= 6; sec++) {
        pushClean(0, sec === 1);
        await vi.advanceTimersByTimeAsync(sec * 1_000 - performance.now());
        feedbackTick();
        secondTick();
      }
      // Step to 540p (half launch height) at t = 6000 ms.
      agent.last.control(helloAck(1, avcC(), 960, 540));
      await vi.advanceTimersByTimeAsync(0);
      pushClean(1, true);

      const severe = new Set(opts.severeWindows);
      const lastSec = Math.floor(opts.drainAtMs / 1_000);
      for (let sec = 7; sec <= lastSec; sec++) {
        const win = sec - 1;
        if (severe.has(win)) {
          await pushLateBurst(1, win * 1_000 + 500, 35, 8);
        } else {
          await vi.advanceTimersByTimeAsync(Math.max(0, win * 1_000 + 500 - performance.now()));
          pushClean(1, false);
        }
        await vi.advanceTimersByTimeAsync(Math.max(0, sec * 1_000 - performance.now()));
        if (opts.onTime && sec < lastSec) {
          feedbackTick();
          secondTick();
        }
      }
      if (opts.freezeMediaNowAtMs !== undefined) {
        frozenNow = opts.freezeMediaNowAtMs;
        // Advance performance.now() across the next second boundary while WebTransportMedia's
        // drain pass still holds `freezeMediaNowAtMs`, simulating a boundary between clock reads.
        await vi.advanceTimersByTimeAsync(1_000);
      }
      secondTick();
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      const onFallback = s.callbacks.onFallback;
      s.rt.destroy();
      return onFallback;
    }

    it("pins both sides of the 10-completed-window cutoff at 21 000 ms (10,11,12 expires 10; 11,12,20 falls back) (#1446)", async () => {
      // At t = 21 000 ms (closedThrough = 20), the 10 completed windows are 11..20 (cutoff = 10):
      // (a) severe windows 10, 11 and 12 -> window 10 has expired, only 2 count, so no fallback.
      const expired = await runReorderWindowSchedule({ severeWindows: [10, 11, 12], drainAtMs: 21_000 });
      expect(expired).not.toHaveBeenCalled();

      // (b) severe windows 11, 12 and 20 -> all 3 are inside 11..20, so it falls back.
      const included = await runReorderWindowSchedule({ severeWindows: [11, 12, 20], drainAtMs: 21_000 });
      expect(included).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
    });

    it("falls back when on-time ticks drain severe windows 10, 14 and 19 ending at 20 000 ms (#1446)", async () => {
      // At t = 20 000 ms (closedThrough = 19), the 10 completed windows are 10..19 (cutoff = 9),
      // so severe windows 10, 14 and 19 all count and fall back.
      const onFallback = await runReorderWindowSchedule({
        severeWindows: [10, 14, 19],
        drainAtMs: 20_000,
        onTime: true,
      });
      expect(onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
    });

    it("uses the drain pass clock reading so a second boundary before judgeReordering cannot shift the cutoff (#1446)", async () => {
      // WebTransportMedia drains at 20 000 ms (closedThrough = 19, keeping 10..19), even if
      // performance.now() crosses into 21 000 ms before judgeReordering runs.
      const onFallback = await runReorderWindowSchedule({
        severeWindows: [10, 14, 19],
        drainAtMs: 20_000,
        onTime: true,
        freezeMediaNowAtMs: 20_000,
      });
      expect(onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
    });

    it("expires severe-reorder carry-forward on the keyframe leg after 10 completed windows (#1446)", async () => {
      async function runKeyframeCarryForward(askWindows: number[]) {
        vi.useRealTimers();
        vi.useFakeTimers();
        let sink!: MediaSink;
        const callbacks = {
          onDisconnectSuspected: vi.fn(),
          onSessionTakenOver: vi.fn(),
          onTransportFailed: vi.fn(),
          onFallback: vi.fn(),
        };
        const fake: MediaTransport = {
          connect: async (s) => void (sink = s),
          requestKeyframe: () => {},
          sendMic: () => false,
          codecFallback: () => {},
          input: { reliable: () => {}, datagram: () => false },
          close: () => {},
        };
        const rt = createWebTransportRuntime({
          sessionId: "s1",
          authToken: "auth",
          coords: COORDS,
          canvas: document.createElement("canvas"),
          launchHeight: 1080,
          callbacks,
          deps: {
            createTransport: () => fake,
            createPresenter: async () => ({ present: (f) => (f.close(), true), destroy: () => {} }),
            decoder: {
              createDecoder: (init) => new FakeDecoder(init) as unknown as VideoDecoder,
              isConfigSupported: async (c) => ({ supported: true, config: c }),
            },
            createTracer: () => ({ start() {}, stop() {}, emitBenchWindow() {} }),
            telemetry: { fetch: async () => new Response("{}") },
          },
        });
        rt.start();
        await vi.advanceTimersByTimeAsync(10);
        let frameSeq = 0;
        const pushUnit = (keyframe: boolean) => {
          sink.videoDatagram?.();
          sink.unit({
            configId: 0,
            frameSeq: frameSeq++,
            keyframe,
            ts90k: frameSeq * 1500,
            captureUs: frameSeq * 16_667,
            data: bytes(10, frameSeq),
          });
        };
        sink.config({ configId: 0, codec: "h264", description: avcC(), width: 1920, height: 1080, fps: 60 });
        await vi.advanceTimersByTimeAsync(0);
        for (let sec = 1; sec <= 6; sec++) {
          pushUnit(sec === 1);
          await vi.advanceTimersByTimeAsync(sec * 1_000 - performance.now());
        }
        // Window 6 sets severeWindow = 6 with no keyframe ask.
        await vi.advanceTimersByTimeAsync(7_000 - performance.now());
        sink.second?.({ window: 6, samples: 20, p99Ms: 20 }, 7_000);
        const asks = new Set(askWindows);
        const lastWin = Math.max(...askWindows);
        for (let win = 7; win <= lastWin; win++) {
          await vi.advanceTimersByTimeAsync(win * 1_000 + 500 - performance.now());
          pushUnit(false);
          if (asks.has(win)) sink.keyframeRequested?.("loss");
          const endMs = (win + 1) * 1_000;
          await vi.advanceTimersByTimeAsync(endMs - performance.now());
          sink.second?.({ window: win, samples: 0, p99Ms: null }, endMs);
        }
        await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
        rt.destroy();
        return callbacks.onFallback;
      }

      // Window 16 is 10 windows after severeWindow = 6 (outside the 10-window span 7..16): only 14 and 15 count.
      expect(await runKeyframeCarryForward([14, 15, 16])).not.toHaveBeenCalled();
      // Window 15 is 9 windows after severeWindow = 6 (inside the 10-window span 6..15): 13, 14 and 15 all count.
      expect(await runKeyframeCarryForward([13, 14, 15])).toHaveBeenCalledWith(
        "stream_lost",
        expect.stringMatching(/^stream_lost: reorder: /),
      );
    });

    it("delivers both observation and ping when a 1000 ms callback lands at 1100 ms and the next lands on time at 2000 ms (#1446)", async () => {
      vi.useFakeTimers();
      let secondTick: () => void = () => {};
      let feedbackTick: () => void = () => {};
      const agent = new FakeAgent();
      agent.replies = [[{ ...helloAck(0, avcC()), retransmit_window_ms: 250 }]];
      const s = setup({
        createTransport: (o) =>
          new WebTransportMedia({
            ...o,
            createWebTransport: agent.create,
            sleep: async () => {},
            ticker: (ms, onTick) => {
              if (ms === 1_000) secondTick = onTick;
              else if (ms === 50) feedbackTick = onTick;
              return () => {};
            },
          }),
      });
      const from = { seq: 0, pkt: { n: 0 } };
      const pushClean = (configId: number, keyframe: boolean) => {
        const d = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe, data: bytes(10, from.seq) }, from.pkt);
        from.seq++;
        agent.last.datagrams(d);
      };
      const pushLateBurst = async (configId: number, openBaseMs: number, lateMs: number, count: number) => {
        // Open one discarded `pkt_seq` gap 200 ms earlier so it expires (> MAX_REORDER_MS) inside this window.
        await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs - 200 - performance.now()));
        from.pkt.n++;
        pushClean(configId, false);
        const delayed: Uint8Array[][] = [];
        for (let k = 0; k < count; k++) {
          const d0 = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe: false, data: bytes(10, from.seq) }, from.pkt);
          from.seq++;
          const d1 = packetize({ configId, frameSeq: from.seq & 0xffff, keyframe: false, data: bytes(10, from.seq) }, from.pkt);
          from.seq++;
          delayed.push(d0);
          await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs + k - performance.now()));
          agent.last.datagrams(d1);
        }
        for (let k = 0; k < count; k++) {
          await vi.advanceTimersByTimeAsync(Math.max(0, openBaseMs + lateMs + k - performance.now()));
          agent.last.datagrams(delayed[k]);
        }
      };

      s.rt.start();
      await vi.advanceTimersByTimeAsync(10);
      agent.last.control({ type: "pong", id: 1, tc: performance.now() - 20, ts: 0, tw: 0 });
      for (let sec = 1; sec <= 6; sec++) {
        pushClean(0, sec === 1);
        await vi.advanceTimersByTimeAsync(sec * 1_000 - performance.now());
        feedbackTick();
        secondTick();
      }
      // Step to 540p (half launch height) at t = 6000 ms.
      agent.last.control(helloAck(1, avcC(), 960, 540));
      await vi.advanceTimersByTimeAsync(0);
      pushClean(1, true);

      // Window 6 ([6000, 7000)): severe burst, callback arrives 100 ms late at 7100 ms (vote #1).
      await pushLateBurst(1, 6_500, 35, 8);
      await vi.advanceTimersByTimeAsync(7_100 - performance.now());
      const pingsBefore = agent.sent("ping").length;
      secondTick();
      await vi.advanceTimersByTimeAsync(0);
      expect(agent.sent("ping")).toHaveLength(pingsBefore + 1);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();

      // Window 7 ([7000, 8000)): severe burst, callback arrives on time at 8000 ms (only 900 ms after
      // the late 7100 ms callback). Both the ping AND the window-7 observation must go through (vote #2).
      await pushLateBurst(1, 7_500, 35, 8);
      await vi.advanceTimersByTimeAsync(8_000 - performance.now());
      secondTick();
      await vi.advanceTimersByTimeAsync(0);
      expect(agent.sent("ping")).toHaveLength(pingsBefore + 2);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();

      // Window 8 ([8000, 9000)): severe burst, callback arrives at 9000 ms -> vote #3 -> fallback.
      await pushLateBurst(1, 8_500, 35, 8);
      await vi.advanceTimersByTimeAsync(9_000 - performance.now());
      secondTick();
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(agent.sent("ping")).toHaveLength(pingsBefore + 3);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
      s.rt.destroy();
    });

    it("coalesces burst sink.second callbacks and expires reorder damage by elapsed time (#1446)", async () => {
      vi.useFakeTimers();
      let sink!: MediaSink;
      const callbacks = { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback: vi.fn() };
      const fake: MediaTransport = {
        connect: async (s) => void (sink = s),
        requestKeyframe: () => {},
        sendMic: () => false,
        codecFallback: () => {},
        input: { reliable: () => {}, datagram: () => false },
        close: () => {},
      };
      const rt = createWebTransportRuntime({
        sessionId: "s1",
        authToken: "auth",
        coords: COORDS,
        canvas: document.createElement("canvas"),
        launchHeight: 1080,
        callbacks,
        deps: {
          createTransport: () => fake,
          createPresenter: async () => ({ present: (f) => (f.close(), true), destroy: () => {} }),
          decoder: {
            createDecoder: (init) => new FakeDecoder(init) as unknown as VideoDecoder,
            isConfigSupported: async (c) => ({ supported: true, config: c }),
          },
          createTracer: () => ({ start() {}, stop() {}, emitBenchWindow() {} }),
          telemetry: { fetch: async () => new Response("{}") },
        },
      });
      rt.start();
      await vi.advanceTimersByTimeAsync(10);
      expect(sink).toBeDefined();
      let frameSeq = 0;
      const pushUnit = (configId: number, keyframe: boolean) => {
        sink.videoDatagram?.();
        sink.unit({ configId, frameSeq: frameSeq++, keyframe, ts90k: frameSeq * 1500, captureUs: frameSeq * 16_667, data: bytes(10, frameSeq) });
      };
      sink.config({ configId: 0, codec: "h264", description: avcC(), width: 1920, height: 1080, fps: 60 });
      await vi.advanceTimersByTimeAsync(0);
      for (let sec = 0; sec < 6; sec++) {
        pushUnit(0, sec === 0);
        await vi.advanceTimersByTimeAsync(1_000);
      }
      // Step to 540p (half launch height) and present one frame.
      sink.config({ configId: 1, codec: "h264", description: avcC(), width: 960, height: 540, fps: 60 });
      await vi.advanceTimersByTimeAsync(0);
      pushUnit(1, true);
      await vi.advanceTimersByTimeAsync(20);

      // Burst of 3 callbacks 2 ms apart counts as 1 damaged second, not 3.
      sink.second?.({ samples: 20, p99Ms: 20, expired: 1 });
      await vi.advanceTimersByTimeAsync(2);
      sink.second?.({ samples: 20, p99Ms: 20, expired: 1 });
      await vi.advanceTimersByTimeAsync(2);
      sink.second?.({ samples: 20, p99Ms: 20, expired: 1 });
      await vi.advanceTimersByTimeAsync(20);
      expect(callbacks.onFallback).not.toHaveBeenCalled();

      // A second genuine damaged window 1 s later reaches 2 (still under 3).
      await vi.advanceTimersByTimeAsync(1_000);
      pushUnit(1, false);
      sink.second?.({ samples: 20, p99Ms: 20, expired: 1 });
      await vi.advanceTimersByTimeAsync(20);
      expect(callbacks.onFallback).not.toHaveBeenCalled();

      // After REORDER_WINDOW_S of elapsed time with NO sink.second callbacks (while video keeps
      // arriving so media_silent does not fire), the prior 2 damaged seconds expire by elapsed time.
      for (let sec = 0; sec < REORDER_WINDOW_S + 1; sec++) {
        await vi.advanceTimersByTimeAsync(1_000);
        pushUnit(1, false);
      }
      sink.second?.({ samples: 20, p99Ms: 20, expired: 1 });
      await vi.advanceTimersByTimeAsync(20);
      expect(callbacks.onFallback).not.toHaveBeenCalled();

      // Two more genuine seconds (3 total in the fresh window) now trigger fallback.
      await vi.advanceTimersByTimeAsync(1_000);
      pushUnit(1, false);
      sink.second?.({ samples: 20, p99Ms: 20, expired: 1 });
      await vi.advanceTimersByTimeAsync(1_000);
      pushUnit(1, false);
      sink.second?.({ samples: 20, p99Ms: 20, expired: 1 });
      await vi.advanceTimersByTimeAsync(20);
      expect(callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
      rt.destroy();
    });

    it("never on Wi-Fi's few-ms swaps beside interference bursts that lose frames (#1446)", async () => {
      const s = await up();
      // 2 ms late in every pair, and a burst losing frames in every fourth second: damaged 3 of 10.
      expect(await streamFor(s, 30_000, { swap: 2, lose: (ms) => ms % 4_000 >= 1_300 && ms % 4_000 < 1_700 })).toBeGreaterThanOrEqual(30_000);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      s.rt.destroy();
    });

    it("never on fills 14 ms late, just under REORDER_SEVERE_MS, that lose frames every second (#1446)", async () => {
      const s = await up();
      expect(await streamFor(s, 15_000, { swap: 14, lose: true })).toBeGreaterThanOrEqual(15_000);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      s.rt.destroy();
    });

    it("falls back within 10 s of the onset on fills 15 ms late, at REORDER_SEVERE_MS, that lose frames (#1446)", async () => {
      const s = await up();
      const from = { seq: 0, pkt: { n: 0 } };
      expect(await streamFor(s, 6_000, { swap: false, lose: false }, from)).toBeGreaterThanOrEqual(6_000);
      expect(await streamFor(s, 10_000, { swap: 15, lose: true }, from)).toBeLessThan(10_000);
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
      s.rt.destroy();
    });

    it("falls back at a 225 ms round trip, where the NACK budget caps the reorder window near 8 ms (#1446)", async () => {
      const s = await up(225);
      const from = { seq: 0, pkt: { n: 0 } };
      // A keyframe every 10 s: at this round trip a lost frame is given up only at the pending bound,
      // after a 0.5 s keyframe would already have replaced it.
      expect(await streamFor(s, 6_000, { swap: false, lose: false }, from)).toBeGreaterThanOrEqual(6_000);
      expect(await streamFor(s, 10_000, { swap: true, lose: true, gop: 600 }, from)).toBeLessThan(10_000);
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(/^stream_lost: reorder: /));
      s.rt.destroy();
    });

    it("falls back when frames keep being lost with too few late fills to judge, once reordering was seen severe (#1446)", async () => {
      const s = await up();
      const from = { seq: 0, pkt: { n: 0 } };
      expect(await streamFor(s, 6_000, { swap: true, lose: false }, from)).toBeGreaterThanOrEqual(6_000);
      // One late pair in eight: about 4 fills a second, under REORDER_MIN_SAMPLES.
      expect(await streamFor(s, 10_000, { swap: (ms) => ms % 264 === 0 && 25, lose: true }, from)).toBeLessThan(10_000);
      await vi.advanceTimersByTimeAsync(BYE_FLUSH_MS + 100);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringMatching(new RegExp(`^stream_lost: reorder: .*p99 \\? ms`)));
      s.rt.destroy();
    });

    it("never on a synthetic Wi-Fi trace: fills 2 ms late, a 30 ms tail on 1 datagram in 300, a frame lost every 3.5 s (#1446)", async () => {
      // No real Wi-Fi trace is in the repo: this one is made up to that shape.
      const s = await up();
      const pkt = { n: 0 };
      let tail: Uint8Array[] = [];
      let tailDue = 0;
      for (let q = 0, ms = 0; ms < 30_000; q++, ms += 16) {
        expect(s.rt.getSnapshot().channelOpen).toBe(true);
        const d = q % 210 === 105 ? [] : packetize({ configId: 0, frameSeq: q & 0xffff, keyframe: q % 30 === 0, data: bytes(8_000, q) }, pkt);
        const now: Uint8Array[] = [];
        const later: Uint8Array[] = [];
        for (const g of d) {
          const n = new DataView(g.buffer, g.byteOffset).getUint32(1, true);
          if (n % 300 === 150) (tail = [...tail, g]), (tailDue = ms + 32);
          else (n % 2 ? later : now).push(g);
        }
        s.agent.last.datagrams(now);
        await vi.advanceTimersByTimeAsync(2);
        s.agent.last.datagrams(later);
        if (tail.length && ms >= tailDue) (s.agent.last.datagrams(tail), (tail = []));
        await vi.advanceTimersByTimeAsync(14);
      }
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      s.rt.destroy();
    });

    it("never when frames are given up in 2 of 10 seconds (#1446)", async () => {
      const s = await up();
      // The same loss in every sixth second: no ten seconds hold three damaged.
      expect(await streamFor(s, 25_000, { swap: true, lose: (ms) => ms % 6_000 >= 1_300 && ms % 6_000 < 1_700 })).toBeGreaterThanOrEqual(25_000);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      s.rt.destroy();
    });

    it("never on loss without reordering, nor on reordering that costs no frame", async () => {
      for (const o of [{ swap: false, lose: true }, { swap: true, lose: false }]) {
        const s = await up();
        expect(await streamFor(s, 12_000, o)).toBeGreaterThanOrEqual(12_000);
        expect(s.callbacks.onFallback).not.toHaveBeenCalled();
        s.rt.destroy();
      }
    });

    it("never in a hidden tab", async () => {
      const s = await up();
      const vis = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
      expect(await streamFor(s, 12_000, { swap: true, lose: true })).toBeGreaterThanOrEqual(12_000);
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      vis.mockRestore();
      s.rt.destroy();
    });
  });

  it("a datagram reader that dies after connect ends the session, reconnects once, then falls back naming it (#1403)", async () => {
    const { agent, callbacks, rt } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.failDatagrams(new DOMException("A network error occurred.", "NetworkError"));
    await vi.waitFor(() => expect(agent.conns).toHaveLength(2), { timeout: 3_000 });
    expect(agent.conns[0].closes[0]).toEqual({ closeCode: 4400, reason: "datagrams: NetworkError: A network error occurred." });
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.failDatagrams(new DOMException("A network error occurred.", "NetworkError"));
    await vi.waitFor(
      () => expect(callbacks.onFallback).toHaveBeenCalledWith("stream_lost", "stream_lost: datagrams: NetworkError: A network error occurred."),
      { timeout: 3_000 },
    );
    expect(callbacks.onFallback).toHaveBeenCalledTimes(1);
  });

  it("falls back after two replacements end at once with the network up, without a mint loop", async () => {
    let connections = 0;
    const onFallback = vi.fn();
    const rt = createWebTransportRuntime({
      sessionId: "s1", authToken: "auth", coords: COORDS, canvas: document.createElement("canvas"),
      callbacks: { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback },
      deps: {
        createPresenter: async () => ({ present: () => true, destroy() {} }),
        createTransport: () => ({
          // Every connection after the first is accepted and ended by the agent at once.
          connect: async (s) => { if (++connections > 1) s.end({ code: null, reason: "closed at once" }); else first = s; },
          close() {}, requestKeyframe() {}, sendMic: () => false, codecFallback() {},
          input: { reliable() {}, datagram: () => false },
        }),
      },
    });
    let first!: MediaSink;
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    first.end({ code: null, reason: "lost" });
    await vi.waitFor(() => expect(onFallback).toHaveBeenCalledWith("stream_lost", expect.any(String)));
    expect(connections).toBe(3); // the lost one and two replacements, not hundreds
    rt.destroy();
  });

  it("handles the replacement ending before its recovery connect finishes", async () => {
    let sink!: MediaSink;
    let finish!: () => void;
    let connections = 0;
    const onFallback = vi.fn();
    const rt = createWebTransportRuntime({
      sessionId: "s1", authToken: "auth", coords: COORDS, canvas: document.createElement("canvas"),
      callbacks: { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback },
      deps: {
        createPresenter: async () => ({ present: () => true, destroy() {} }),
        createTransport: () => ({
          connect: async (s) => {
            sink = s;
            if (++connections === 2) await new Promise<void>((resolve) => { finish = resolve; });
          },
          close() {}, requestKeyframe() {}, sendMic: () => false, codecFallback() {},
          input: { reliable() {}, datagram: () => false },
        }),
      },
    });
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    sink.end({ code: null, reason: "lost" });
    await vi.waitFor(() => expect(finish).toBeDefined());
    sink.end({ code: null, reason: "replacement lost" });
    finish();
    await vi.waitFor(() => expect(connections).toBe(3));
    expect(rt.getSnapshot().channelOpen).toBe(true);
    expect(onFallback).not.toHaveBeenCalled();
    rt.destroy();
  });

  it("restores a media reconnect budget after 30 seconds of continuous video", async () => {
    vi.useFakeTimers();
    const { agent, callbacks, rt } = setup();
    rt.start();
    await vi.advanceTimersByTimeAsync(10);
    agent.last.closeWith(4400);
    await vi.advanceTimersByTimeAsync(10);
    for (let seq = 0; seq <= 31; seq++) {
      agent.last.datagrams(packetize({ configId: 0, frameSeq: seq, keyframe: true, data: bytes(10, seq) }));
      await vi.advanceTimersByTimeAsync(1_000);
    }
    agent.last.closeWith(4400);
    await vi.advanceTimersByTimeAsync(10);
    expect(agent.conns).toHaveLength(3);
    expect(rt.getSnapshot().channelOpen).toBe(true);
    expect(callbacks.onFallback).not.toHaveBeenCalled();
  });

  describe("network outage recovery (#1370)", () => {
    async function offline() {
      vi.useFakeTimers();
      const s = setup();
      s.rt.start();
      await vi.advanceTimersByTimeAsync(10);
      expect(s.rt.getSnapshot().channelOpen).toBe(true);
      vi.spyOn(navigator, "onLine", "get").mockReturnValue(false);
      vi.mocked(getSession).mockRejectedValue(new TypeError("Failed to fetch"));
      vi.mocked(mintTransportToken).mockRejectedValue(new TypeError("Failed to fetch"));
      s.agent.last.closeWith(4400);
      await vi.advanceTimersByTimeAsync(10_000);
      return s;
    }

    function networkBack(onlineEvent = true) {
      vi.spyOn(navigator, "onLine", "get").mockReturnValue(true);
      vi.mocked(getSession).mockResolvedValue({ session: { state: "running" } } as never);
      vi.mocked(mintTransportToken).mockResolvedValue({
        transport_options: { webtransport: { ...COORDS, token: "tok-returned" } },
      } as never);
      if (onlineEvent) window.dispatchEvent(new Event("online"));
    }

    it.each([true, false])("recovers after 10s offline, online event=%s, with fresh token and capture", async (event) => {
      const { agent, callbacks, rt, captures } = await offline();
      expect(callbacks.onFallback).not.toHaveBeenCalled();
      expect(mintTransportToken).not.toHaveBeenCalled();
      expect(agent.conns).toHaveLength(1);
      expect(rt.getSnapshot().recovery?.phase).toBe("reconnecting");
      networkBack(event);
      await vi.advanceTimersByTimeAsync(4_000);
      expect(agent.sent("hello").map((h) => h.token)).toEqual(["tok-1", "tok-returned"]);
      expect(rt.getSnapshot().channelOpen).toBe(true);
      expect(captures).toHaveLength(2);
      expect(callbacks.onFallback).not.toHaveBeenCalled();
      expect(callbacks.onTransportFailed).not.toHaveBeenCalled();
    });

    it("connectivity recovery leaves the media reconnect available immediately", async () => {
      const { agent, callbacks, rt } = await offline();
      networkBack();
      await vi.advanceTimersByTimeAsync(4_000);
      agent.last.closeWith(4400);
      await vi.advanceTimersByTimeAsync(10);
      expect(agent.conns).toHaveLength(3);
      expect(rt.getSnapshot().channelOpen).toBe(true);
      expect(callbacks.onFallback).not.toHaveBeenCalled();
    });

    it("recovers two Wi-Fi drops minutes apart on WebTransport", async () => {
      const { agent, callbacks, rt } = await offline();
      networkBack();
      await vi.advanceTimersByTimeAsync(4_000);
      for (let seq = 0; seq < 120; seq++) {
        agent.last.datagrams(packetize({ configId: 0, frameSeq: seq, keyframe: true, data: bytes(10, seq) }));
        await vi.advanceTimersByTimeAsync(1_000);
      }
      vi.mocked(getSession).mockRejectedValue(new TypeError("Failed to fetch"));
      agent.last.closeWith(4400);
      await vi.advanceTimersByTimeAsync(10_000);
      networkBack();
      await vi.advanceTimersByTimeAsync(4_000);
      expect(agent.conns).toHaveLength(3);
      expect(rt.getSnapshot().channelOpen).toBe(true);
      expect(callbacks.onFallback).not.toHaveBeenCalled();
    });

    it("describes the lost connection without blaming the host", async () => {
      const { rt } = await offline();
      expect(rt.getSnapshot().recovery?.message).toBe("Connection lost. Reconnecting…");
    });

    it("ends with the existing failed banner after 60s, without an offline fallback", async () => {
      const { agent, callbacks, rt } = await offline();
      await vi.advanceTimersByTimeAsync(50_100);
      expect(rt.getSnapshot().recovery?.phase).toBe("failed");
      expect(callbacks.onTransportFailed).toHaveBeenCalledWith("The WebTransport connection failed.");
      expect(callbacks.onFallback).not.toHaveBeenCalled();
      expect(vi.mocked(getSession).mock.calls.length).toBeLessThanOrEqual(18);
      networkBack();
      await vi.advanceTimersByTimeAsync(10_000);
      expect(agent.conns).toHaveLength(1);
    });

    it("falls back when connectivity returns but WebTransport is refused", async () => {
      const { agent, callbacks } = await offline();
      expect(callbacks.onFallback).not.toHaveBeenCalled();
      agent.refuseHandshake = true;
      networkBack();
      await vi.advanceTimersByTimeAsync(4_000);
      expect(callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.any(String));
      expect(callbacks.onFallback).toHaveBeenCalledTimes(1);
    });

    it.each(["mint", "QUIC"])("defers a failed %s when the network drops after the session read", async (step) => {
      vi.useFakeTimers();
      const { agent, callbacks, rt } = setup();
      rt.start();
      await vi.advanceTimersByTimeAsync(10);
      if (step === "mint") {
        vi.mocked(mintTransportToken).mockRejectedValueOnce(new TypeError("Failed to fetch"));
      } else {
        agent.refuseHandshake = true;
        vi.mocked(getSession).mockResolvedValueOnce({ session: { state: "running" } } as never)
          .mockRejectedValue(new TypeError("Failed to fetch"));
      }
      agent.last.closeWith(4400);
      await vi.advanceTimersByTimeAsync(500);
      expect(callbacks.onFallback).not.toHaveBeenCalled();
      agent.refuseHandshake = false;
      networkBack();
      await vi.advanceTimersByTimeAsync(4_000);
      expect(rt.getSnapshot().channelOpen).toBe(true);
      expect(agent.sent("hello").at(-1)?.token).toBe("tok-returned");
      expect(callbacks.onFallback).not.toHaveBeenCalled();
    });

    it("treats onLine as a hint and succeeds with a stale offline flag", async () => {
      const { rt, callbacks } = await offline();
      networkBack(false);
      vi.spyOn(navigator, "onLine", "get").mockReturnValue(false);
      await vi.advanceTimersByTimeAsync(4_000);
      expect(rt.getSnapshot().channelOpen).toBe(true);
      expect(callbacks.onFallback).not.toHaveBeenCalled();
    });

    it.each(["destroy", "deadline"])("ignores a late session read after %s", async (end) => {
      vi.useFakeTimers();
      const { agent, rt, callbacks } = setup();
      rt.start();
      await vi.advanceTimersByTimeAsync(10);
      let reply!: (v: Awaited<ReturnType<typeof getSession>>) => void;
      vi.mocked(getSession).mockReturnValue(new Promise((resolve) => { reply = resolve; }));
      agent.last.closeWith(4400);
      await vi.advanceTimersByTimeAsync(100);
      if (end === "destroy") rt.destroy();
      else await vi.advanceTimersByTimeAsync(60_000);
      reply({ session: { state: "running" } } as never);
      window.dispatchEvent(new Event("online"));
      await vi.advanceTimersByTimeAsync(10_000);
      expect(mintTransportToken).not.toHaveBeenCalled();
      expect(agent.conns).toHaveLength(1);
      expect(callbacks.onFallback).not.toHaveBeenCalled();
      expect(callbacks.onTransportFailed).toHaveBeenCalledTimes(end === "deadline" ? 1 : 0);
    });

    it("cancels the wait and ignores later online events", async () => {
      const { agent, rt, callbacks } = await offline();
      rt.cancelRecovery();
      expect(callbacks.onTransportFailed).toHaveBeenCalledWith("Connection recovery cancelled.");
      networkBack();
      await vi.advanceTimersByTimeAsync(60_000);
      expect(agent.conns).toHaveLength(1);
      expect(callbacks.onFallback).not.toHaveBeenCalled();
      expect(callbacks.onTransportFailed).toHaveBeenCalledTimes(1);
      expect(rt.getSnapshot().recovery?.phase).toBe("failed");
    });

    it.each([401, 404])("stops on a terminal HTTP %s", async (status) => {
      const { agent, callbacks } = await offline();
      networkBack();
      vi.mocked(getSession).mockRejectedValue(new ApiError(status, "refused", "refused"));
      await vi.advanceTimersByTimeAsync(60_000);
      expect(agent.conns).toHaveLength(1);
      expect(callbacks.onFallback).not.toHaveBeenCalled();
      expect(callbacks.onTransportFailed).toHaveBeenCalledTimes(1);
    });

    it("does not reconnect a session that ended during the outage", async () => {
      const { agent, callbacks, rt } = await offline();
      networkBack();
      vi.mocked(getSession).mockResolvedValue({ session: { state: "stopped" } } as never);
      await vi.advanceTimersByTimeAsync(60_000);
      expect(callbacks.onTransportFailed).toHaveBeenCalledWith("The session ended.");
      expect(rt.getSnapshot().recovery?.phase).toBe("failed");
      expect(mintTransportToken).not.toHaveBeenCalled();
      expect(agent.conns).toHaveLength(1);
      expect(callbacks.onFallback).not.toHaveBeenCalled();
    });
  });

  describe("media watchdog (#1297)", () => {
    const frame = (agent: FakeAgent, frameSeq: number) =>
      agent.last.datagrams(packetize({ configId: 0, frameSeq, keyframe: true, data: bytes(10, frameSeq) }));
    async function streaming() {
      vi.useFakeTimers();
      const s = setup();
      s.rt.start();
      await vi.advanceTimersByTimeAsync(10);
      expect(s.rt.getSnapshot().channelOpen).toBe(true);
      frame(s.agent, 0);
      await vi.advanceTimersByTimeAsync(10);
      return s;
    }
    const SILENT = MEDIA_SILENCE_MS + 1_100; // the bound, and the 1 s tick that checks it

    it("control stream alive, video stopped: one reconnect, then falls back with stream_lost", async () => {
      const { agent, callbacks } = await streaming();
      await vi.advanceTimersByTimeAsync(SILENT);
      expect(agent.sent("hello").map((h) => h.token)).toEqual(["tok-1", "tok-2"]);
      expect(callbacks.onFallback).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(SILENT + BYE_FLUSH_MS);
      expect(callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.any(String));
      expect(agent.conns).toHaveLength(2);
    });

    it("does not fire on a still screen's cadence", async () => {
      const { agent, rt } = await streaming();
      for (let seq = 1; seq <= 12; seq++) {
        await vi.advanceTimersByTimeAsync(1_000);
        frame(agent, seq);
      }
      expect(agent.sent("hello")).toHaveLength(1);
      rt.destroy();
    });

    it("a connection that has carried no video datagram ends by itself, once, then falls back (#1436)", async () => {
      // No check above starts from video arriving, so an untouched first connection never ended
      // by itself. It is now bounded from when it opened, as a silent stream is.
      vi.useFakeTimers();
      const s = setup();
      s.rt.start();
      await vi.advanceTimersByTimeAsync(10);
      expect(s.rt.getSnapshot().channelOpen).toBe(true);
      expect(s.agent.sent("hello")).toHaveLength(1);
      await vi.advanceTimersByTimeAsync(SILENT);
      expect(s.agent.sent("hello")).toHaveLength(2); // the one reconnect
      expect(s.callbacks.onFallback).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(SILENT + BYE_FLUSH_MS);
      expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.any(String));
      s.rt.destroy();
    });

    it("tells the player a step-down once per session, not on every connect (#1430)", async () => {
      vi.useFakeTimers();
      const { agent, callbacks, rt } = setup();
      const ack = (configId: number) => ({ ...helloAck(configId, avcC()), codec_switch_reason: "client_no_decoder" });
      agent.replies = [[ack(1)]];
      rt.start();
      await vi.advanceTimersByTimeAsync(10);
      expect(rt.getSnapshot().channelOpen).toBe(true);
      expect(callbacks.onCodecSwitched).toHaveBeenCalledTimes(1);
      expect(callbacks.onCodecSwitched).toHaveBeenCalledWith("h264", "client_no_decoder");
      // A picture, then silence: the watchdog reconnects, and its hello_ack repeats the session's
      // step-down record. The player is not told twice.
      agent.last.datagrams(packetize({ configId: 1, frameSeq: 0, keyframe: true, data: bytes(10, 0) }));
      await vi.advanceTimersByTimeAsync(10);
      await vi.advanceTimersByTimeAsync(SILENT);
      expect(agent.sent("hello")).toHaveLength(2);
      expect(callbacks.onCodecSwitched).toHaveBeenCalledTimes(1);
      rt.destroy();
    });

    it("does not fire on a tick that ran late: a stalled page has its datagrams still queued", async () => {
      const { agent, rt } = await streaming();
      const real = performance.now.bind(performance);
      const stall = vi.spyOn(performance, "now").mockImplementation(() => real() + MEDIA_SILENCE_MS + 1_000);
      await vi.advanceTimersByTimeAsync(1_000);
      expect(agent.sent("hello")).toHaveLength(1);
      // Still silent a whole bound after the stall: that is a lost stream.
      await vi.advanceTimersByTimeAsync(SILENT);
      expect(agent.sent("hello")).toHaveLength(2);
      stall.mockRestore();
      rt.destroy();
    });

    it("fires on a page whose ticks always run late: only each stall is excused", async () => {
      const { agent, rt } = await streaming();
      const real = performance.now.bind(performance);
      const t0 = real();
      // Every 1 s tick reads as 3 s apart.
      const slow = vi.spyOn(performance, "now").mockImplementation(() => t0 + (real() - t0) * 3);
      await vi.advanceTimersByTimeAsync(8_000);
      expect(agent.sent("hello")).toHaveLength(2);
      slow.mockRestore();
      rt.destroy();
    });

    it("excuses no more than the time since the last frame: a frame just before a late tick, then silence, still fires", async () => {
      const { agent, rt } = await streaming();
      const real = performance.now.bind(performance);
      let skew = 0;
      vi.spyOn(performance, "now").mockImplementation(() => real() + skew);
      await vi.advanceTimersByTimeAsync(1_900);
      skew = 4_000; // the page stalls for 4 s and a frame is the first thing it handles
      frame(agent, 1);
      await vi.advanceTimersByTimeAsync(110); // the next tick, 5 s after the last one
      expect(agent.sent("hello")).toHaveLength(1);
      // Silent from there on: a whole bound later it is a lost stream. Excusing the 4 s again past
      // the frame's own time would put that off by 4 s.
      await vi.advanceTimersByTimeAsync(SILENT);
      expect(agent.sent("hello")).toHaveLength(2);
      rt.destroy();
    });

    it("counts the bound from when ticking starts, not from when the runtime was made", async () => {
      vi.useFakeTimers();
      const s = setup();
      await vi.advanceTimersByTimeAsync(10_000); // a slow page before the stream is started
      s.rt.start();
      await vi.advanceTimersByTimeAsync(10);
      frame(s.agent, 0);
      await vi.advanceTimersByTimeAsync(SILENT);
      expect(s.agent.sent("hello")).toHaveLength(2);
      s.rt.destroy();
    });

    describe("video arrives but no picture is shown", () => {
      const delta = (agent: FakeAgent, frameSeq: number) =>
        agent.last.datagrams(packetize({ configId: 0, frameSeq, keyframe: false, data: bytes(10, frameSeq) }));
      /** A decoder that takes every unit and outputs nothing. */
      async function stuckDecoder() {
        vi.useFakeTimers();
        const s = setup({
          decoder: {
            createDecoder: (init) => {
              const d = new FakeDecoder(init);
              d.holdOutput = true;
              return d as unknown as VideoDecoder;
            },
            isConfigSupported: async (c) => ({ supported: true, config: c }),
          },
        });
        s.rt.start();
        await vi.advanceTimersByTimeAsync(10);
        return s;
      }
      const feed = async (s: { agent: FakeAgent; callbacks: { onFallback: unknown } }, seconds: number, from = 0, send = frame) => {
        for (let i = 0; i < seconds; i++) {
          if (vi.mocked(s.callbacks.onFallback as () => void).mock.calls.length) return; // the connection is closed
          send(s.agent, from + i);
          await vi.advanceTimersByTimeAsync(1_000);
        }
      };

      it("reconnects once on the first trip, then falls back with decode_error and a cause, and stops asking for keyframes", async () => {
        const s = await stuckDecoder();
        await feed(s, 7);
        expect(s.agent.sent("hello")).toHaveLength(2);
        expect(s.callbacks.onFallback).not.toHaveBeenCalled();
        await feed(s, 8, 7);
        expect(s.callbacks.onFallback).toHaveBeenCalledWith("decode_error", expect.stringMatching(/^decode_error: no_picture: no picture shown for \d\.\d s, round trip 0 ms, limit 5\.0 s$/));
        const asked = s.agent.sent("keyframe_request").length;
        await vi.advanceTimersByTimeAsync(3_000);
        expect(s.agent.sent("keyframe_request")).toHaveLength(asked);
        expect(s.callbacks.onFallback).toHaveBeenCalledTimes(1);
      });

      it("waits the path-scaled bound for a picture, not a fixed 5 s, on a slow link (#1445)", async () => {
        const s = await stuckDecoder();
        // A 5 s round trip: the picture may trail the frames that arrived by 5 s plus four round trips.
        for (let i = 0; i < 6; i++) {
          pongWith(s.agent, 5_000);
          await feed(s, 1, i);
        }
        expect(s.agent.sent("hello")).toHaveLength(1); // the fixed 5 s check would have ended the view here
        for (let i = 6; i < 27; i++) {
          pongWith(s.agent, 5_000);
          await feed(s, 1, i);
        }
        expect(s.agent.sent("hello")).toHaveLength(2); // the path's own 25 s bound
        s.rt.destroy();
      });

      it("records the no-picture check as the cause of the stream_lost that follows (#1445)", async () => {
        const s = await stuckDecoder();
        vi.mocked(mintTransportToken).mockRejectedValue(new Error("link saturated"));
        await feed(s, 7);
        expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringContaining("no_picture: no picture shown for"));
        s.rt.destroy();
      });

      it("does not fire on a normal start", async () => {
        vi.useFakeTimers();
        const ok = setup();
        ok.rt.start();
        await vi.advanceTimersByTimeAsync(10);
        await feed(ok, 12);
        expect(ok.callbacks.onFallback).not.toHaveBeenCalled();
        ok.rt.destroy();
      });

      it("takes a first connection whose keyframe never comes for a lost stream: reconnects at about 5 s, then falls back with stream_lost", async () => {
        vi.useFakeTimers();
        const s = setup();
        s.rt.start();
        await vi.advanceTimersByTimeAsync(10);
        await feed(s, 5, 0, delta);
        expect(s.agent.sent("hello")).toHaveLength(1);
        await feed(s, 2, 5, delta);
        expect(s.agent.sent("hello")).toHaveLength(2);
        expect(s.callbacks.onFallback).not.toHaveBeenCalled();
        await feed(s, 8, 7, delta);
        expect(vi.mocked(s.callbacks.onFallback).mock.calls.map((c) => c[0])).toEqual(["stream_lost"]);
        s.rt.destroy();
      });

      it("does not count a hidden tab, which shows nothing, and gives it the whole bound once visible", async () => {
        const s = await stuckDecoder();
        await feed(s, 1);
        const vis = vi.spyOn(document, "visibilityState", "get");
        vis.mockReturnValue("hidden");
        document.dispatchEvent(new Event("visibilitychange"));
        await feed(s, 15, 1);
        expect(s.callbacks.onFallback).not.toHaveBeenCalled();
        vis.mockReturnValue("visible");
        document.dispatchEvent(new Event("visibilitychange"));
        await feed(s, 3, 16);
        expect(s.callbacks.onFallback).not.toHaveBeenCalled();
        await feed(s, 4, 19);
        expect(s.agent.sent("hello")).toHaveLength(2); // the first trip: a reconnect
        s.rt.destroy();
      });

      const delta1 = (agent: FakeAgent, seq: number) =>
        agent.last.datagrams(packetize({ configId: 1, frameSeq: seq, keyframe: false, data: bytes(10, seq) }));

      it("does not count the wait for a keyframe: units of a new configuration arrive for 3 s before its keyframe", async () => {
        vi.useFakeTimers();
        const s = setup();
        s.rt.start();
        await vi.advanceTimersByTimeAsync(10);
        await feed(s, 2);
        // A rung change: the live connection announces configuration 1, whose deltas reach the decode stage first.
        s.agent.last.control(helloAck(1, avcC(0x28), 1280, 720));
        await feed(s, 3, 2, delta1);
        // The keyframe lands and is shown; the clock then starts from it.
        s.agent.last.datagrams(packetize({ configId: 1, frameSeq: 5, keyframe: true, data: bytes(10, 5) }));
        await feed(s, 8, 6, delta1);
        expect(s.agent.sent("hello")).toHaveLength(1);
        expect(s.callbacks.onFallback).not.toHaveBeenCalled();
        s.rt.destroy();
      });

      it("takes a keyframe wait longer than the bound for a lost stream: reconnects at about 5 s, falls back with stream_lost on the second (#1426)", async () => {
        vi.useFakeTimers();
        const s = setup();
        s.rt.start();
        await vi.advanceTimersByTimeAsync(10);
        await feed(s, 2);
        // Deltas keep arriving and the keyframe they need never does (a path that loses it).
        s.agent.last.control(helloAck(1, avcC(0x28), 1280, 720));
        await feed(s, 5, 2, delta1);
        expect(s.agent.sent("hello")).toHaveLength(1);
        await feed(s, 2, 7, delta1);
        expect(s.agent.sent("hello")).toHaveLength(2);
        expect(s.callbacks.onFallback).not.toHaveBeenCalled();
        // The reconnect's first keyframe is lost too, while its deltas keep arriving: nothing shows on it.
        await feed(s, 8, 9, delta);
        expect(vi.mocked(s.callbacks.onFallback).mock.calls.map((c) => c[0])).toEqual(["stream_lost"]);
        // The path that fell back is named for the diagnostic bundle (#1436): a log, and the
        // fallback's cause, not only the bare reason.
        expect(s.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.stringContaining("keyframe_wait: none for"));
        expect(s.agent.sent("hello")).toHaveLength(2);
      });

      const pongWith = (agent: FakeAgent, rttMs: number) =>
        agent.last.control({ type: "pong", id: 0, tc: performance.now() - rttMs, ts: 0, tw: 0 });
      /** A delta, then a keyframe short of its last fragment: the assembler gives the keyframe up and
       *  releases nothing after it, while keyframe fragments keep arriving. */
      const trickle = (agent: FakeAgent, seq: number) => {
        delta(agent, 2 * seq);
        agent.last.datagrams(packetize({ configId: 0, frameSeq: 2 * seq + 1, keyframe: true, data: bytes(3_000, seq) }).slice(0, -1));
      };

      it("ends a fast path whose keyframes arrive but never complete in about 6 s (#1330 D7, #1426)", async () => {
        vi.useFakeTimers();
        const s = setup();
        s.rt.start();
        await vi.advanceTimersByTimeAsync(10);
        await feed(s, 2);
        for (let i = 0; i < 7; i++) {
          pongWith(s.agent, 50);
          await feed(s, 1, 2 + i, trickle);
        }
        expect(s.agent.sent("hello")).toHaveLength(2);
        s.rt.destroy();
      });

      it("waits about 25 s for a keyframe on a 5 s round-trip path, from when the wait began (#1330 D7)", async () => {
        vi.useFakeTimers();
        const s = setup();
        s.rt.start();
        await vi.advanceTimersByTimeAsync(10);
        await feed(s, 2);
        s.agent.last.control(helloAck(1, avcC(0x28), 640, 360));
        for (let i = 0; i < 22; i++) {
          pongWith(s.agent, 5_000);
          await feed(s, 1, 2 + i, delta1);
        }
        expect(s.agent.sent("hello")).toHaveLength(1);
        for (let i = 22; i < 27; i++) {
          pongWith(s.agent, 5_000);
          await feed(s, 1, 2 + i, delta1);
        }
        expect(s.agent.sent("hello")).toHaveLength(2);
        s.rt.destroy();
      });

      it("pongs stopped: the wait runs to the 30 s cap and no further (#1330 D7, #1426)", async () => {
        vi.useFakeTimers();
        const s = setup();
        s.rt.start();
        await vi.advanceTimersByTimeAsync(10);
        await feed(s, 2);
        pongWith(s.agent, 50);
        s.agent.last.control(helloAck(1, avcC(0x28), 640, 360));
        await feed(s, 26, 2, delta1);
        expect(s.agent.sent("hello")).toHaveLength(1);
        await feed(s, 6, 28, delta1);
        expect(s.agent.sent("hello")).toHaveLength(2);
        s.rt.destroy();
      });

      it("datagrams in clumps do not restart a first connection's keyframe wait (#1426)", async () => {
        vi.useFakeTimers();
        const s = setup();
        s.rt.start();
        await vi.advanceTimersByTimeAsync(10);
        for (let i = 0; i < 3 && s.agent.sent("hello").length === 1; i++) {
          delta(s.agent, i);
          await vi.advanceTimersByTimeAsync(6_000);
        }
        expect(s.agent.sent("hello")).toHaveLength(2);
        s.rt.destroy();
      });

      it("does not fire the datagram-armed keyframe wait in a hidden tab, and gives a tab that shows again the whole bound (#1436)", async () => {
        vi.useFakeTimers();
        const vis = vi.spyOn(document, "visibilityState", "get");
        vis.mockReturnValue("hidden");
        const s = setup();
        s.rt.start();
        await vi.advanceTimersByTimeAsync(10);
        // Deltas arrive with no keyframe while the tab is hidden: the deadline is armed by video
        // datagrams, yet must not end the connection in the background.
        await feed(s, 10, 0, delta);
        expect(s.agent.sent("hello")).toHaveLength(1);
        expect(s.callbacks.onFallback).not.toHaveBeenCalled();
        // Showing the tab clears the armed wait so it gets the full 5 s bound once visible.
        vis.mockReturnValue("visible");
        document.dispatchEvent(new Event("visibilitychange"));
        await feed(s, 3, 10, delta);
        expect(s.agent.sent("hello")).toHaveLength(1);
        await feed(s, 4, 13, delta);
        expect(s.agent.sent("hello")).toHaveLength(2);
        s.rt.destroy();
      });
    });

    it("does not fire in a hidden tab, and gives a tab that shows again the whole bound", async () => {
      const { agent, rt } = await streaming();
      const vis = vi.spyOn(document, "visibilityState", "get");
      vis.mockReturnValue("hidden");
      document.dispatchEvent(new Event("visibilitychange"));
      await vi.advanceTimersByTimeAsync(3 * SILENT);
      expect(agent.sent("hello")).toHaveLength(1);
      vis.mockReturnValue("visible");
      document.dispatchEvent(new Event("visibilitychange"));
      await vi.advanceTimersByTimeAsync(MEDIA_SILENCE_MS - 1_000);
      expect(agent.sent("hello")).toHaveLength(1);
      await vi.advanceTimersByTimeAsync(2_100);
      expect(agent.sent("hello")).toHaveLength(2);
      rt.destroy();
    });
  });

  it("a reconnect that cannot be made reports stream_lost, whatever refused it", async () => {
    const { agent, callbacks, rt } = setup();
    vi.mocked(mintTransportToken).mockRejectedValue(new Error("409"));
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.closeWith(4400);
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.any(String)));

    const refused = setup();
    refused.rt.start();
    await vi.waitFor(() => expect(refused.rt.getSnapshot().channelOpen).toBe(true));
    refused.agent.replies = [[{ type: "error", code: "takeover_rate_limited" }]];
    refused.agent.last.closeWith(4400);
    await vi.waitFor(() => expect(refused.callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.any(String)));
    expect(refused.callbacks.onFallback).toHaveBeenCalledTimes(1);
  });

  it("opens no connection from a reconnect whose mint was in flight when the view was destroyed", async () => {
    const { agent, callbacks, rt } = setup();
    let release!: () => void;
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    vi.mocked(mintTransportToken).mockReturnValue(
      new Promise((r) => (release = () => r({ transport_options: { webtransport: { ...COORDS, token: "tok-2" } } } as never))),
    );
    agent.last.closeWith(4400);
    await vi.waitFor(() => expect(release).toBeDefined());
    rt.destroy();
    release();
    await flush();
    expect(agent.conns).toHaveLength(1);
    expect(callbacks.onFallback).not.toHaveBeenCalled();
  });

  it("opens no connection from a reconnect whose mint was in flight when the view failed", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const agent = new FakeAgent();
    agent.replies = [[helloAck(0, avcC())]];
    let fatal!: (m: string) => void;
    const callbacks = { onDisconnectSuspected: vi.fn(), onSessionTakenOver: vi.fn(), onTransportFailed: vi.fn(), onFallback: vi.fn() };
    const rt = createWebTransportRuntime({
      sessionId: "s1",
      authToken: "auth",
      coords: COORDS,
      canvas: document.createElement("canvas"),
      callbacks,
      deps: {
        createTransport: (o) => new WebTransportMedia({ ...o, createWebTransport: agent.create, sleep: async () => {} }),
        createPresenter: async (_c, onFatal) => ((fatal = onFatal), { present: () => true, destroy: () => {} }),
        decoder: {
          createDecoder: (init) => new FakeDecoder(init) as unknown as VideoDecoder,
          isConfigSupported: async (c) => ({ supported: true, config: c }),
        },
      },
    });
    let release!: () => void;
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    vi.mocked(mintTransportToken).mockReturnValue(
      new Promise((r) => (release = () => r({ transport_options: { webtransport: COORDS } } as never))),
    );
    agent.last.closeWith(4400);
    await vi.waitFor(() => expect(release).toBeDefined());
    fatal("the GPU device was lost");
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("internal", expect.any(String)));
    release();
    await flush();
    expect(agent.conns).toHaveLength(1);
    expect(callbacks.onFallback).toHaveBeenCalledTimes(1);
  });

  it("does not ask the page to fall back until the WebTransport session has been told to close (#1250)", async () => {
    let sink!: MediaSink;
    let closed!: () => void;
    const onFallback = vi.fn();
    const fake: MediaTransport = {
      connect: async (s) => void (sink = s),
      requestKeyframe: () => {},
      sendMic: () => false,
      codecFallback: () => {},
      input: { reliable: () => {}, datagram: () => false },
      // A close that is still flushing its bye, or waiting out its bound.
      close: () => new Promise<void>((r) => (closed = r)),
    };
    const rt = createWebTransportRuntime({
      sessionId: "s1",
      authToken: "auth",
      coords: COORDS,
      canvas: document.createElement("canvas"),
      callbacks: { onDisconnectSuspected: () => {}, onSessionTakenOver: () => {}, onTransportFailed: () => {}, onFallback },
      deps: { createTransport: () => fake, createPresenter: async () => ({ present: () => true, destroy: () => {} }) },
    });
    rt.start();
    await vi.waitFor(() => expect(sink).toBeDefined());
    vi.mocked(mintTransportToken).mockRejectedValue(new Error("409"));
    sink.end({ code: null, reason: "" });
    await vi.waitFor(() => expect(closed).toBeDefined());
    await flush();
    expect(onFallback).not.toHaveBeenCalled();
    closed();
    await vi.waitFor(() => expect(onFallback).toHaveBeenCalledTimes(1));
  });

  it("closes WebTransport before it asks the page to fall back", async () => {
    let sink!: MediaSink;
    const order: string[] = [];
    const fake: MediaTransport = {
      connect: async (s) => void (sink = s),
      requestKeyframe: () => {},
      sendMic: () => false,
      codecFallback: () => {},
      input: { reliable: () => {}, datagram: () => false },
      close: () => void order.push("close"),
    };
    const rt = createWebTransportRuntime({
      sessionId: "s1",
      authToken: "auth",
      coords: COORDS,
      canvas: document.createElement("canvas"),
      callbacks: {
        onDisconnectSuspected: () => {},
        onSessionTakenOver: () => {},
        onTransportFailed: () => {},
        onFallback: () => void order.push("fallback"),
      },
      deps: { createTransport: () => fake, createPresenter: async () => ({ present: () => true, destroy: () => {} }) },
    });
    rt.start();
    await vi.waitFor(() => expect(sink).toBeDefined());
    vi.mocked(mintTransportToken).mockRejectedValue(new Error("409"));
    sink.end({ code: null, reason: "" });
    await vi.waitFor(() => expect(order).toContain("fallback"));
    expect(order.indexOf("close")).toBeLessThan(order.indexOf("fallback"));
  });

  it("does not fall back when the session ended or another device took it", async () => {
    for (const code of [4404, 4410]) {
      const { agent, callbacks, rt } = setup();
      rt.start();
      await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
      agent.last.closeWith(code);
      await vi.waitFor(() => expect(callbacks.onTransportFailed.mock.calls.length + callbacks.onSessionTakenOver.mock.calls.length).toBe(1));
      expect(callbacks.onFallback).not.toHaveBeenCalled();
    }
  });

  const key = { t: "k", c: "KeyA", d: 1 } as InputMsg;
  const inputs = (agent: FakeAgent) => agent.received.filter((m) => m.type === "input");

  it("rebuilds input capture on a reconnect: the old one is released, the new one sends on the new connection", async () => {
    const { agent, rt, captures } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    expect(captures).toHaveLength(1);
    captures[0].sendInput(key);
    await vi.waitFor(() => expect(inputs(agent)).toHaveLength(1));

    agent.last.closeWith(4400);
    await vi.waitFor(() => expect(captures).toHaveLength(2));
    expect(captures[0].cleanup).toHaveBeenCalledTimes(1);
    expect(captures[1].cleanup).not.toHaveBeenCalled();
    expect(agent.conns).toHaveLength(2);

    // A late handler of the old capture reaches nothing; the new one reaches the new connection.
    captures[0].sendInput(key);
    await flush();
    expect(inputs(agent)).toHaveLength(1);
    captures[1].sendInput({ t: "k", c: "KeyB", d: 1 } as InputMsg);
    await vi.waitFor(() => expect(inputs(agent)).toHaveLength(2));
    expect(inputs(agent)[1]).toEqual({ type: "input", event: { t: "k", c: "KeyB", d: 1 } });
    expect(rt.engage()).toBeNull();
    expect(captures[1].engage).toHaveBeenCalled();
    expect(captures[0].engage).not.toHaveBeenCalled();
  });

  it("tears input capture down on fallback: nothing is sent over the dead connection and the page sees no capture", async () => {
    const { agent, callbacks, rt, captures } = setup();
    rt.start();
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.closeWith(4400); // first loss: one reconnect
    await vi.waitFor(() => expect(captures).toHaveLength(2));
    await vi.waitFor(() => expect(rt.getSnapshot().channelOpen).toBe(true));
    agent.last.closeWith(4400); // second loss: fallback, from a connection with a live capture
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("stream_lost", expect.any(String)));
    expect(captures[1].cleanup).toHaveBeenCalledTimes(1);
    const before = inputs(agent).length;
    captures[1].sendInput(key);
    await flush();
    expect(inputs(agent)).toHaveLength(before);
    expect(rt.engage()).toBeNull();
    expect(captures[1].engage).not.toHaveBeenCalled();
    expect(rt.getSnapshot()).toMatchObject({ inputCaptured: false, pointerLocked: false, channelOpen: false });
  });

  it("builds no capture for a connection that never came up", async () => {
    const { agent, callbacks, rt, captures } = setup();
    agent.refuseHandshake = true;
    rt.start();
    await vi.waitFor(() => expect(callbacks.onFallback).toHaveBeenCalledWith("connect_failed", expect.any(String)));
    expect(captures).toHaveLength(0);
  });
});
