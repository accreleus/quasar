// #535 — how QuasarSession handles offers that arrive close together on one pc.
//
// The host can send two offers for a pc a few ms apart: a replaced transport's
// offer and a re-offer. signaling.md §Mid-session reconnection: offers for a pc
// are applied one at a time, and the answer to an offer a later one superseded
// is not sent. The browser objects are stubbed so every step of the
// negotiation settles only when the test says so.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { QuasarSession } from "./session";
import type { RecoveryState } from "./recovery";

/** Let the session's promise chains run up to their next pending step. */
const settle = () => new Promise<void>((r) => setTimeout(r));

/** A peer connection whose negotiation steps stay pending until `step()`. */
class StubPeerConnection {
  static all: StubPeerConnection[] = [];
  /** Every step in the order the session called it. */
  calls: string[] = [];
  private pending: Array<{ open: () => void; fail: (e: Error) => void }> = [];
  private remote = "";
  iceConnectionState = "new";
  connectionState = "new";
  ontrack: unknown = null;
  ondatachannel: unknown = null;
  onicecandidate: unknown = null;
  oniceconnectionstatechange: unknown = null;
  onconnectionstatechange: unknown = null;
  constructor() {
    StubPeerConnection.all.push(this);
  }
  private gate<T>(name: string, value: () => T): Promise<T> {
    this.calls.push(name);
    return new Promise<T>((resolve, reject) => {
      this.pending.push({ open: () => resolve(value()), fail: reject });
    });
  }
  setRemoteDescription(d: { sdp: string }) {
    return this.gate(`setRemote ${d.sdp}`, () => {
      this.remote = d.sdp;
    });
  }
  createAnswer() {
    return this.gate("createAnswer", () => ({ type: "answer", sdp: `answer to ${this.remote}` }));
  }
  setLocalDescription(d: { sdp: string }) {
    return this.gate(`setLocal ${d.sdp}`, () => {});
  }
  addIceCandidate(c: { candidate: string }) {
    return this.gate(`candidate ${c.candidate}`, () => {});
  }
  transceivers: Array<{ mid: string; direction: string }> = [];
  getTransceivers() {
    return this.transceivers;
  }
  close() {}
  /** Settle the oldest pending step, as a failure when `error` is given. */
  async step(error?: Error): Promise<void> {
    const next = this.pending.shift();
    if (!next) throw new Error(`nothing pending after ${this.calls.join(", ")}`);
    if (error) next.fail(error);
    else next.open();
    await settle();
  }
  /** Settle steps until none is pending. */
  async drain(): Promise<void> {
    await settle();
    while (this.pending.length > 0) await this.step();
  }
}

class StubWebSocket {
  static OPEN = 1;
  static last: StubWebSocket | null = null;
  readyState = StubWebSocket.OPEN;
  sent: Array<{ type: string; pc?: string; sdp?: string }> = [];
  onopen: (() => void) | null = null;
  onclose: ((e: { code: number }) => void) | null = null;
  onerror: (() => void) | null = null;
  onmessage: ((e: MessageEvent<string>) => void) | null = null;
  constructor(public url: string) {
    StubWebSocket.last = this;
  }
  send(data: string) {
    this.sent.push(JSON.parse(data));
  }
  close() {}
  deliver(msg: unknown) {
    this.onmessage!({ data: JSON.stringify(msg) } as MessageEvent<string>);
  }
  answers(): string[] {
    return this.sent.filter((m) => m.type === "answer").map((m) => `${m.pc}: ${m.sdp}`);
  }
}

function startSession(requestOfferOnOpen = false) {
  const statuses: string[] = [];
  const phases: string[] = [];
  const states: RecoveryState[] = [];
  const session = new QuasarSession(
    "wss://cp.test/v1/signal",
    "tok",
    () => {},
    (s) => statuses.push(s),
    () => {},
    undefined,
    (state) => {
      phases.push(state.phase);
      states.push(state);
    },
    requestOfferOnOpen,
  );
  return { session, statuses, phases, states, ws: StubWebSocket.last!, video: StubPeerConnection.all[0] };
}

const offer = (sdp: string, pc = "video") => ({ type: "offer", pc, sdp });
const candidate = (name: string, pc = "video") => ({ type: "ice", pc, candidate: { candidate: name } });

/** An audio offer with the host's send m-line and a recvonly one for the microphone. */
const micOffer = (session: string) =>
  [
    "v=0",
    `o=- ${session} 0 IN IP4 0.0.0.0`,
    "m=audio 9 UDP/TLS/RTP/SAVPF 111",
    "a=mid:audio0",
    "a=sendonly",
    "m=audio 9 UDP/TLS/RTP/SAVPF 111",
    "a=mid:audio1",
    "a=recvonly",
    "",
  ].join("\r\n");

const g = globalThis as unknown as Record<string, unknown>;
let realPc: unknown;
let realWs: unknown;

beforeEach(() => {
  realPc = g.RTCPeerConnection;
  realWs = g.WebSocket;
  g.RTCPeerConnection = StubPeerConnection;
  g.WebSocket = StubWebSocket;
  StubPeerConnection.all = [];
  StubWebSocket.last = null;
});

afterEach(() => {
  g.RTCPeerConnection = realPc;
  g.WebSocket = realWs;
  vi.restoreAllMocks();
});

describe("QuasarSession offers for one pc (#535)", () => {
  it("answers an offer", async () => {
    const { ws, video } = startSession();
    ws.deliver(offer("A"));
    await video.drain();

    expect(video.calls).toEqual(["setRemote A", "createAnswer", "setLocal answer to A"]);
    expect(ws.answers()).toEqual(["video: answer to A"]);
  });

  it("applies a second offer only once the first has been dealt with", async () => {
    const { ws, video } = startSession();
    ws.deliver(offer("A"));
    ws.deliver(offer("B"));
    await settle();

    expect(video.calls).toEqual(["setRemote A"]);
    await video.drain();
    expect(video.calls.indexOf("setRemote B")).toBeGreaterThan(video.calls.indexOf("setRemote A"));
    expect(video.calls.filter((c) => c.startsWith("setRemote"))).toHaveLength(2);
  });

  // The later offer arrives while the earlier one is waiting on each of its
  // three steps in turn.
  it.each([
    { during: "setRemoteDescription", settled: 0 },
    { during: "createAnswer", settled: 1 },
    { during: "setLocalDescription", settled: 2 },
  ])("sends one answer, to the later offer, when it arrives during $during", async ({ settled }) => {
    const { ws, video, statuses } = startSession();
    ws.deliver(offer("A"));
    await settle();
    for (let i = 0; i < settled; i++) await video.step();

    ws.deliver(offer("B"));
    await video.drain();

    expect(ws.answers()).toEqual(["video: answer to B"]);
    expect(statuses.filter((s) => s.includes("negotiation failed"))).toEqual([]);
  });

  it("answers only the last of three offers that arrive together", async () => {
    const { ws, video } = startSession();
    ws.deliver(offer("A"));
    ws.deliver(offer("B"));
    ws.deliver(offer("C"));
    await video.drain();

    expect(video.calls.filter((c) => c.startsWith("setRemote"))).toEqual([
      "setRemote A",
      "setRemote B",
      "setRemote C",
    ]);
    expect(ws.answers()).toEqual(["video: answer to C"]);
  });

  it("still answers the next offer when one fails", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const { ws, video, statuses } = startSession();
    ws.deliver(offer("A"));
    await settle();
    await video.step(new Error("bad sdp"));

    ws.deliver(offer("B"));
    await video.drain();

    expect(statuses.filter((s) => s.includes("negotiation failed"))).toHaveLength(1);
    expect(ws.answers()).toEqual(["video: answer to B"]);
  });

  // Applied earlier, the candidate would land on the transport that offer is
  // about to replace.
  it("adds a candidate after the offer it followed", async () => {
    const { ws, video } = startSession();
    ws.deliver(offer("A"));
    ws.deliver({ type: "ice", pc: "video", candidate: { candidate: "c1" } });
    await settle();

    expect(video.calls).toEqual(["setRemote A"]);
    await video.drain();
    expect(video.calls).toEqual(["setRemote A", "createAnswer", "setLocal answer to A", "candidate c1"]);
  });

  it("does not hold the audio pc behind the video pc", async () => {
    const { ws, video } = startSession();
    ws.deliver(offer("A"));
    ws.deliver(offer("M", "audio"));
    await settle();

    const audio = StubPeerConnection.all[1];
    expect(video.calls).toEqual(["setRemote A"]);
    expect(audio.calls).toEqual(["setRemote M"]);
    await audio.drain();
    expect(ws.answers()).toEqual(["audio: answer to M"]);
  });

  it("answers both offers when the second arrives after the first answer went out", async () => {
    const { ws, video } = startSession();
    ws.deliver(offer("A"));
    await video.drain();
    ws.deliver(offer("B"));
    await video.drain();

    expect(ws.answers()).toEqual(["video: answer to A", "video: answer to B"]);
  });

  // Offer A is in flight when its candidate, the offer that supersedes it and that
  // offer's candidate arrive. A re-offer of the same transport shares A's candidates, so
  // A's is still added; each lands after the offer it followed and before the next one.
  it("keeps every candidate behind its own offer, a superseded offer's included", async () => {
    const { ws, video } = startSession();
    ws.deliver(offer("A"));
    ws.deliver(candidate("for A"));
    ws.deliver(offer("B"));
    ws.deliver(candidate("for B"));
    await video.drain();

    expect(video.calls).toEqual([
      "setRemote A",
      "candidate for A",
      "setRemote B",
      "createAnswer",
      "setLocal answer to B",
      "candidate for B",
    ]);
    expect(ws.answers()).toEqual(["video: answer to B"]);
  });

  it("carries on when a candidate is refused", async () => {
    const { ws, video } = startSession();
    ws.deliver(offer("A"));
    await video.drain();
    ws.deliver(candidate("refused"));
    ws.deliver(offer("B"));
    await settle();

    await video.step(new Error("no such m-line"));
    await video.drain();

    expect(ws.answers()).toEqual(["video: answer to A", "video: answer to B"]);
  });

  // The slot claimed on the first audio offer is the one the next offer names: claiming
  // again would be a second write to a transceiver the answer already settled.
  it("leaves the microphone claim in place on a second audio offer", async () => {
    const { ws, session } = startSession();
    let claims = 0;
    const mic = {
      mid: "audio1",
      held: "recvonly",
      get direction() {
        return this.held;
      },
      set direction(to: string) {
        claims += 1;
        this.held = to;
      },
    };
    ws.deliver(offer(micOffer("1"), "audio"));
    await settle();
    const audio = StubPeerConnection.all[1];
    audio.transceivers = [{ mid: "audio0", direction: "recvonly" }, mic];
    await audio.drain();
    expect(mic.direction).toBe("sendonly");

    ws.deliver(offer(micOffer("2"), "audio"));
    await audio.drain();

    expect(claims).toBe(1);
    expect(mic.direction).toBe("sendonly");
    expect(session.hasMicSlot()).toBe(true);
    expect(ws.answers()).toHaveLength(2);
  });

  // Recovery asks for a restart while an offer is still being applied. The request goes
  // out at once; the offer it brings waits its turn and supersedes the one in flight.
  it("sends restart_ice at once while an offer is being applied", async () => {
    const { ws, video, session } = startSession();
    ws.deliver(offer("A"));
    await settle();

    session.recoverMediaPath();
    await settle();
    expect(ws.sent.map((m) => m.type)).toEqual(["restart_ice"]);
    expect(video.calls).toEqual(["setRemote A"]);

    ws.deliver(offer("B"));
    await video.drain();
    session.close(false);

    expect(ws.sent.map((m) => m.type)).toEqual(["restart_ice", "answer"]);
    expect(ws.answers()).toEqual(["video: answer to B"]);
  });

  // A later offer does not excuse a DTLS failure: the pc has one DTLS transport, and
  // the offers of a handoff keep it. (On the old transport's offer a taking page never
  // starts ICE, so DTLS cannot fail there: harness scenario `spa-refused`.)
  it("keeps a DTLS failure terminal after a later offer was applied", async () => {
    const { ws, video, phases, states } = startSession();
    ws.deliver(offer("A"));
    await video.drain();
    ws.deliver(offer("B"));
    await video.drain();

    video.iceConnectionState = "connected";
    (video.oniceconnectionstatechange as () => void)();
    video.connectionState = "failed";
    (video.onconnectionstatechange as () => void)();

    expect(phases.at(-1)).toBe("failed");
    expect(states.at(-1)?.message).toContain("DTLS");
  });

  it("drops what is still queued when the session closes", async () => {
    const { ws, video, session } = startSession();
    ws.deliver(offer("A"));
    ws.deliver(offer("B"));
    await settle();

    session.close(false);
    await video.drain();

    expect(video.calls.filter((c) => c.startsWith("setRemote"))).toEqual(["setRemote A"]);
  });
});

describe("QuasarSession — the host's bye (#753)", () => {
  it("reports it once, and nothing else does", async () => {
    const { session, ws, video } = startSession();
    const bye = vi.fn();
    session.onHostBye = bye;
    ws.deliver(offer("A"));
    ws.deliver({ type: "error", message: "x" });
    await video.drain();
    expect(bye).not.toHaveBeenCalled();
    ws.deliver({ type: "bye" });
    expect(bye).toHaveBeenCalledTimes(1);
  });
});

describe("QuasarSession — a refused takeover (amendment 42)", () => {
  it("reports each known code, and an error with no code or an unknown one as before", async () => {
    const { session, ws, video } = startSession();
    const refused = vi.fn();
    session.onTakeoverRefused = refused;
    ws.deliver(offer("A"));
    ws.deliver({ type: "error", message: "x" });
    ws.deliver({ type: "error", message: "x", code: "something_new" });
    await video.drain();
    expect(refused).not.toHaveBeenCalled();
    ws.deliver({ type: "error", pc: "video", code: "takeover_abandoned", message: "x" });
    ws.deliver({ type: "error", code: "takeover_rate_limited", message: "x" });
    expect(refused.mock.calls).toEqual([["takeover_abandoned"], ["takeover_rate_limited"]]);
  });

  it("ignores a refusal that names the audio pc: video is still streaming", async () => {
    const { session, ws, video } = startSession();
    const refused = vi.fn();
    session.onTakeoverRefused = refused;
    ws.deliver(offer("A"));
    await video.drain();
    ws.deliver({ type: "error", pc: "audio", code: "takeover_abandoned", message: "x" });
    ws.deliver({ type: "error", pc: "audio", code: "takeover_rate_limited", message: "x" });
    expect(refused).not.toHaveBeenCalled();
  });
});

// #1776 (amendment 110): ICE `failed` rebuilds at once; `restart_ice` is for
// `disconnected`, and at most one is unanswered per pc per socket (#1774).
describe("QuasarSession ICE recovery (#1776)", () => {
  const ice = (video: StubPeerConnection, s: string) => {
    video.iceConnectionState = s;
    (video.oniceconnectionstatechange as () => void)();
  };
  const restarts = (ws: StubWebSocket) => ws.sent.filter((m) => m.type === "restart_ice").map((m) => m.pc);

  afterEach(() => vi.useRealTimers());

  it("goes straight to `failed` (the runtime's rebuild) on ICE failed, sending no restart_ice", () => {
    vi.useFakeTimers();
    const { ws, video, phases } = startSession();
    ice(video, "connected");
    ice(video, "failed");
    vi.advanceTimersByTime(60_000);

    expect(phases.at(-1)).toBe("failed");
    expect(phases).not.toContain("reconnecting");
    expect(restarts(ws)).toEqual([]);
  });

  it("on disconnected, retries restart_ice but never while one is unanswered", () => {
    vi.useFakeTimers();
    const { ws, video, phases } = startSession();
    ice(video, "connected");
    ice(video, "disconnected");
    vi.advanceTimersByTime(0);
    expect(restarts(ws)).toEqual(["video"]);

    vi.advanceTimersByTime(5_000); // ladder step 2: the first is still unanswered
    expect(restarts(ws)).toEqual(["video"]);

    ws.deliver(offer("A")); // the host answered it
    vi.advanceTimersByTime(10_000); // ladder step 3
    expect(restarts(ws)).toEqual(["video", "video"]);
    expect(phases).toContain("reconnecting");
  });

  it("a new signaling socket starts clean: the rebind resends the in-flight request", () => {
    vi.useFakeTimers();
    const { session, ws, video } = startSession();
    ice(video, "connected");
    ice(video, "disconnected");
    vi.advanceTimersByTime(0);
    expect(restarts(ws)).toEqual(["video"]);

    void session.rebindSignaling("wss://cp.test/v1/signal", "tok2");
    const ws2 = StubWebSocket.last!;
    expect(ws2).not.toBe(ws);
    ws2.onopen!();
    expect(restarts(ws2)).toEqual(["video"]);
  });
});

// #1789: Chrome can report ICE/path loss as `connectionState: "failed"` while
// `iceConnectionState` stays `disconnected` or `checking` (or while a restart
// is pending) without emitting ICE `failed`. Only a failure while ICE is
// `connected`/`completed` with no restart pending reads as DTLS.
describe("QuasarSession connectionState failure classification (#1789)", () => {
  const ice = (video: StubPeerConnection, s: string) => {
    video.iceConnectionState = s;
    (video.oniceconnectionstatechange as () => void)();
  };
  const conn = (video: StubPeerConnection, s: string) => {
    video.connectionState = s;
    (video.onconnectionstatechange as () => void)();
  };
  const restarts = (ws: StubWebSocket) => ws.sent.filter((m) => m.type === "restart_ice").map((m) => m.pc);

  afterEach(() => vi.useRealTimers());

  it("classifies restart_ice -> ICE disconnected -> connectionState failed (no ICE failed) as path loss, never DTLS", () => {
    vi.useFakeTimers();
    const { session, ws, video, states, statuses } = startSession();
    ice(video, "connected");
    conn(video, "connected");

    // Lab sequence: stall triggers first restart_ice, host answers, ICE goes
    // disconnected, ladder sends second restart_ice, then Chrome fires
    // connectionState: failed while iceConnectionState stays disconnected.
    session.recoverMediaPath();
    vi.advanceTimersByTime(0);
    expect(restarts(ws)).toEqual(["video"]);
    ws.deliver(offer("R1"));

    ice(video, "disconnected");
    vi.advanceTimersByTime(5_000);
    expect(restarts(ws)).toEqual(["video", "video"]);

    conn(video, "failed");

    expect(states.at(-1)?.phase).toBe("failed");
    expect(states.at(-1)?.message).toContain("ICE failed");
    expect(states.at(-1)?.message).toContain("reconnecting with a new connection");
    expect(states.map((s) => s.message).join("\n")).not.toContain("DTLS");
    expect(statuses.join("\n")).not.toContain("DTLS");
  });

  it("classifies connectionState failed while ICE is checking as path loss, never DTLS", () => {
    const { video, states, statuses } = startSession();
    ice(video, "checking");
    conn(video, "failed");

    expect(states.at(-1)?.phase).toBe("failed");
    expect(states.at(-1)?.message).toContain("ICE failed");
    expect(statuses.join("\n")).not.toContain("DTLS");
  });

  it("classifies connectionState failed while an ICE restart is pending as path loss even if ICE stays connected", () => {
    vi.useFakeTimers();
    const { session, ws, video, states, statuses } = startSession();
    ice(video, "connected");
    conn(video, "connected");

    session.recoverMediaPath();
    vi.advanceTimersByTime(0);
    expect(restarts(ws)).toEqual(["video"]);

    // Even after the host answers the restart offer, media recovery is still pending
    // until ICE/media settles.
    ws.deliver(offer("R1"));
    conn(video, "failed");

    expect(states.at(-1)?.phase).toBe("failed");
    expect(states.at(-1)?.message).toContain("ICE failed");
    expect(statuses.join("\n")).not.toContain("DTLS");
  });

  it("still reads connectionState failed as DTLS once ICE is connected and no restart is pending", () => {
    vi.useFakeTimers();
    const { session, ws, video, states } = startSession();
    ice(video, "connected");
    conn(video, "connected");

    // A prior recovery that completed does not poison a later genuine DTLS failure.
    session.recoverMediaPath();
    vi.advanceTimersByTime(0);
    ws.deliver(offer("R1"));
    ice(video, "connected");

    conn(video, "failed");

    expect(states.at(-1)?.phase).toBe("failed");
    expect(states.at(-1)?.failureKind).toBe("dtls");
    expect(states.at(-1)?.message).toContain("DTLS");
  });

  // T4 (amendment 111 C5 / C15 / C15b): an error answer to `restart_ice` clears
  // `restartPending[pc]`, so a subsequent `connectionState: failed` with ICE
  // connected classifies as DTLS rather than path loss.
  it("T4: restart_ice answered with an error, then failed with ICE connected classifies as DTLS", () => {
    vi.useFakeTimers();
    const { ws, video, states } = startSession();
    ice(video, "connected");
    conn(video, "connected");

    ice(video, "disconnected");
    vi.advanceTimersByTime(0);
    expect(restarts(ws)).toEqual(["video"]);
    ice(video, "connected");

    // An audio error must not clear video's pending restart; only video (or absent pc) does.
    ws.deliver({ type: "error", pc: "audio", message: "audio error" });
    ws.deliver({ type: "error", pc: "video", message: "restart_ice rejected" });

    conn(video, "failed");

    expect(states.at(-1)?.phase).toBe("failed");
    expect(states.at(-1)?.failureKind).toBe("dtls");
    expect(states.at(-1)?.message).toContain("DTLS");
  });

  it("T4b: error without pc defaults to video and clears video restartPending (signaling.md §pc / C5)", () => {
    vi.useFakeTimers();
    const { ws, video, states } = startSession();
    ice(video, "connected");
    conn(video, "connected");

    ice(video, "disconnected");
    vi.advanceTimersByTime(0);
    expect(restarts(ws)).toEqual(["video"]);
    ice(video, "connected");

    ws.deliver({ type: "error", message: "generic host error" });
    conn(video, "failed");

    expect(states.at(-1)?.phase).toBe("failed");
    expect(states.at(-1)?.failureKind).toBe("dtls");
    expect(states.at(-1)?.message).toContain("DTLS");
  });

  // T5 (amendment 111 C4l / C15 / C15b): an unanswered `restart_ice` lapses
  // independently after 15 s, so a later `connectionState: failed` with ICE
  // connected classifies as DTLS.
  it("T5: restart_ice with no offer for 15 s lapses, then failed with ICE connected classifies as DTLS", () => {
    vi.useFakeTimers();
    const { ws, video, states } = startSession();
    ice(video, "connected");
    conn(video, "connected");

    ice(video, "disconnected");
    vi.advanceTimersByTime(0);
    expect(restarts(ws)).toEqual(["video"]);
    ice(video, "connected");

    vi.advanceTimersByTime(15_000);
    conn(video, "failed");

    expect(states.at(-1)?.phase).toBe("failed");
    expect(states.at(-1)?.failureKind).toBe("dtls");
    expect(states.at(-1)?.message).toContain("DTLS");
  });

  it("T5b: after the 15 s C4l lapse, a subsequent restart_ice is no longer blocked", () => {
    vi.useFakeTimers();
    const { session, ws, video } = startSession();
    ice(video, "connected");
    conn(video, "connected");

    ice(video, "disconnected");
    vi.advanceTimersByTime(0);
    expect(restarts(ws)).toEqual(["video"]);
    ice(video, "connected");

    // Still blocked before 15 s.
    vi.advanceTimersByTime(14_999);
    session.recoverMediaPath();
    vi.advanceTimersByTime(0);
    expect(restarts(ws)).toEqual(["video"]);
    ice(video, "connected");

    // Once 15 s passes since the original write, the lapse clears it and a new request sends.
    vi.advanceTimersByTime(1);
    session.recoverMediaPath();
    vi.advanceTimersByTime(0);
    expect(restarts(ws)).toEqual(["video", "video"]);
  });

  // T6 (amendment 111 C4l / C15): while an unanswered `restart_ice` is still
  // within its 15 s lapse, `connectionState: failed` with ICE connected still
  // classifies as path loss.
  it("T6: restart_ice still within its 15 s lapse, then failed with ICE connected classifies as path loss", () => {
    vi.useFakeTimers();
    const { ws, video, states, statuses } = startSession();
    ice(video, "connected");
    conn(video, "connected");

    ice(video, "disconnected");
    vi.advanceTimersByTime(0);
    expect(restarts(ws)).toEqual(["video"]);
    ice(video, "connected");

    vi.advanceTimersByTime(14_999);
    conn(video, "failed");

    expect(states.at(-1)?.phase).toBe("failed");
    expect(states.at(-1)?.failureKind).toBeUndefined();
    expect(states.at(-1)?.message).toContain("ICE failed");
    expect(statuses.join("\n")).not.toContain("DTLS");
  });

  // T7 (amendment 111 C15 / C15b / C17): on a rebuild/replacement session,
  // neither the replacement's own recovery ladder nor any `restart_ice` it sent
  // counts as pending for C15. A DTLS failure is reported and cancels the ladder.
  it("T7 (session): replacement with active ladder and ICE connected classifies connectionState failed as DTLS and cancels ladder", () => {
    vi.useFakeTimers();
    const { session, ws, video, states } = startSession(true);
    ws.onopen!();
    expect(restarts(ws)).toEqual(["video", "audio"]);

    ice(video, "connected");
    // Replacement's own recovery ladder is active (waiting for replacement media).
    session.recoverMediaPath();
    vi.advanceTimersByTime(0);
    const restartsBeforeFail = restarts(ws).length;
    const statesBeforeFail = states.length;

    conn(video, "failed");

    expect(states.at(-1)?.phase).toBe("failed");
    expect(states.at(-1)?.failureKind).toBe("dtls");
    expect(states.at(-1)?.message).toContain("DTLS");

    // Ladder must be cancelled: advancing past all retry delays sends no more
    // restart_ice and emits no more recovery transitions.
    vi.advanceTimersByTime(60_000);
    expect(restarts(ws)).toHaveLength(restartsBeforeFail);
    expect(states).toHaveLength(statesBeforeFail + 1);
  });

  it("after replacement media flows, a later recovery ladder counts as pending for C15 again", () => {
    vi.useFakeTimers();
    const { session, ws, video, states } = startSession(true);
    ws.onopen!();
    ws.deliver(offer("R1"));
    ice(video, "connected");
    conn(video, "connected");
    session.mediaPathFlowing();

    // Later mid-session media stall starts a normal media-recovery ladder.
    session.recoverMediaPath();
    vi.advanceTimersByTime(0);
    conn(video, "failed");

    expect(states.at(-1)?.phase).toBe("failed");
    expect(states.at(-1)?.failureKind).toBeUndefined();
    expect(states.at(-1)?.message).toContain("ICE failed");
  });
});
