// #526 / #128 — how QuasarSession reads a WebSocket close code.
//
// Three arms in `ws.onclose`, and getting any of them wrong is invisible
// without a real second tab or a real control-plane restart, so they are pinned
// here at the boundary with the browser objects stubbed:
//
//   4410  takeover -> `superseded`. Terminal, no escalation. Escalating it
//         re-attaches with a new token and displaces the tab that just
//         displaced us, forever (#526).
//   4401  token refused -> `failed`. A rebind would mint another token and be
//         refused the same way, so re-attaching cannot help (#128).
//   else  -> `signaling-lost`. NON-terminal (#128). Media and input are
//         agent<->browser and keep flowing while the control plane is away, so
//         the runtime re-attaches signalling in place. This arm used to be
//         `failed`, which made the runtime re-seat its coords and destroy the
//         peer connection that was still carrying the stream — the session
//         survived the outage and was killed by its own recovery.

import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { QuasarSession, WS_CLOSE_TAKEN_OVER, WS_CLOSE_TOKEN_REJECTED } from "./session";
import type { RecoveryState } from "./recovery";

/** The minimum of RTCPeerConnection QuasarSession's constructor touches. */
let lastPc: StubPeerConnection | null = null;

class StubPeerConnection {
  constructor() {
    lastPc = this;
  }
  iceConnectionState = "new";
  connectionState = "new";
  ontrack: unknown = null;
  ondatachannel: unknown = null;
  onicecandidate: unknown = null;
  oniceconnectionstatechange: unknown = null;
  onconnectionstatechange: unknown = null;
  addTransceiver() {
    return { mid: null };
  }
  getTransceivers() {
    return [];
  }
  close() {}
}

/** A WebSocket that never connects and exposes its handlers to the test. */
class StubWebSocket {
  static last: StubWebSocket | null = null;
  readyState = 0;
  onopen: (() => void) | null = null;
  onclose: ((e: { code: number }) => void) | null = null;
  onerror: (() => void) | null = null;
  onmessage: ((e: MessageEvent<string>) => void) | null = null;
  constructor(public url: string) {
    StubWebSocket.last = this;
  }
  send() {}
  close() {}
}

function startSession(): {
  states: RecoveryState[];
  ws: StubWebSocket;
  session: QuasarSession;
  pc: StubPeerConnection;
} {
  const states: RecoveryState[] = [];
  const session = new QuasarSession(
    "wss://cp.test/v1/signal",
    "tok",
    () => {},
    () => {},
    () => {},
    undefined,
    (state) => states.push(state),
  );
  const ws = StubWebSocket.last!;
  return { states, ws, session, pc: lastPc! };
}

const g = globalThis as unknown as Record<string, unknown>;
let realPc: unknown;
let realWs: unknown;

beforeEach(() => {
  realPc = g.RTCPeerConnection;
  realWs = g.WebSocket;
  g.RTCPeerConnection = StubPeerConnection;
  g.WebSocket = StubWebSocket;
  StubWebSocket.last = null;
});

afterEach(() => {
  g.RTCPeerConnection = realPc;
  g.WebSocket = realWs;
});

describe("QuasarSession WebSocket close handling (#526)", () => {
  it("maps the takeover code to `superseded`, not `failed`", () => {
    const { states, ws } = startSession();
    ws.onclose!({ code: WS_CLOSE_TAKEN_OVER });

    expect(states.at(-1)?.phase).toBe("superseded");
    expect(states.map((s) => s.phase)).not.toContain("failed");
  });

  // #527: DTLS failure ends recovery while the socket is still open; a takeover
  // after that must still reach the runtime, once.
  it("reports a takeover that arrives after recovery already failed", () => {
    const { states, ws, pc } = startSession();
    pc.iceConnectionState = "connected";
    (pc.oniceconnectionstatechange as () => void)();
    pc.connectionState = "failed";
    (pc.onconnectionstatechange as () => void)();
    ws.onclose!({ code: WS_CLOSE_TAKEN_OVER });

    expect(states.map((s) => s.phase).filter((p) => p !== "connecting" && p !== "connected")).toEqual([
      "failed",
      "superseded",
    ]);
  });

  // #128: an ordinary close is a SIGNALLING fault, not a session fault. `failed`
  // is the media verdict and is what used to destroy a healthy peer connection.
  it("maps an ordinary close to `signaling-lost`, never `failed`", () => {
    const { states, ws } = startSession();
    ws.onclose!({ code: 1006 });

    expect(states.at(-1)?.phase).toBe("signaling-lost");
    expect(states.map((s) => s.phase)).not.toContain("failed");
  });

  it("maps a known contract close code to `signaling-lost`, keeping its reason", () => {
    const { states, ws } = startSession();
    ws.onclose!({ code: 4500 }); // relay unavailable — host offline

    expect(states.at(-1)).toMatchObject({ phase: "signaling-lost" });
    expect(states.at(-1)?.message).toContain("host offline");
    expect(states.map((s) => s.phase)).not.toContain("failed");
  });

  // The one close code re-attaching cannot fix: a refused token stays refused.
  it("keeps a refused token terminal", () => {
    const { states, ws } = startSession();
    ws.onclose!({ code: WS_CLOSE_TOKEN_REJECTED });

    expect(states.at(-1)?.phase).toBe("failed");
    expect(states.map((s) => s.phase)).not.toContain("signaling-lost");
  });

  it("maps a refused frame (1003) to a final failure that carries the server's reason", () => {
    const { states, ws } = startSession();
    ws.onclose!({ code: 1003, reason: "unsupported SDP attribute" } as { code: number });

    expect(states.at(-1)).toMatchObject({
      phase: "failed",
      failureKind: "refused",
      detail: "1003: unsupported SDP attribute",
    });
    expect(states.at(-1)?.message).toContain("(1003: unsupported SDP attribute)");
    expect(states.map((s) => s.phase)).not.toContain("signaling-lost");
  });

  it("says a refused frame's code in words when the server gave no reason", () => {
    const { states, ws } = startSession();
    ws.onclose!({ code: 1003 });
    expect(states.at(-1)?.detail).toBe("1003: unsupported data");
  });

  // #1776: ICE `failed` goes to `failed` (the runtime's rebuild) from the ICE arm,
  // once; the connection-state arm must not report it again as DTLS.
  it("reports an ICE failure once, from the ICE arm, not as DTLS", () => {
    const { states, pc } = startSession();
    pc.iceConnectionState = "failed";
    (pc.oniceconnectionstatechange as () => void)();
    pc.connectionState = "failed";
    (pc.onconnectionstatechange as () => void)();

    expect(states.filter((s) => s.phase === "failed")).toHaveLength(1);
    expect(states.at(-1)?.message).toContain("ICE failed");
    expect(states.at(-1)?.failureKind).toBeUndefined();
  });

  it.each(["connected", "completed"] as const)(
    "terminalises a DTLS failure while ICE is %s with no restart pending",
    (iceState) => {
      const { states, pc } = startSession();
      pc.iceConnectionState = iceState;
      (pc.oniceconnectionstatechange as () => void)();
      pc.connectionState = "failed";
      (pc.onconnectionstatechange as () => void)();

      expect(states.at(-1)?.phase).toBe("failed");
      expect(states.at(-1)?.failureKind).toBe("dtls");
      expect(states.at(-1)?.message).toContain("DTLS");
    },
  );

  // Media health is independent: ICE reporting connected must not paper over an
  // outstanding signalling outage.
  it("does not clear a signalling outage when the media path reports connected", () => {
    const { states, ws, session } = startSession();
    ws.onclose!({ code: 1006 });
    session.mediaPathFlowing();

    expect(states.at(-1)?.phase).toBe("signaling-lost");
  });
});
