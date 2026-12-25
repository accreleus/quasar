// sessionRuntime — the lifecycle and races that were unreachable while this
// lived inside SessionPage's mount effect. No renderer, no router, no
// providers: a fake transport stands in for RTCPeerConnection / WebSocket /
// RTCDataChannel, which cannot exist in jsdom at all.
//
// What is deliberately NOT re-proved here: the per-tick ordering, which is
// covered without any fakes in telemetrySink.test.ts. These tests are about
// wiring and lifetime — above all the reconnect handoff, where getting `bye`
// wrong either kills the session on every reconnect or orphans host sessions.

import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import {
  createSessionRuntime,
  type SessionRuntime,
  type SessionRuntimeDeps,
  type TelemetryFactoryArgs,
  type TransportFactoryOptions,
  type TransportLike,
} from "./sessionRuntime";
import type { TelemetrySnapshot } from "../../webrtc/telemetry";
import type { ICEServer } from "../../api/types";
import { FrameRecordings } from "../../frames/frameRecorder";
import { QuasarSession, type RebindOutcome } from "../../webrtc/session";
import { ApiError } from "../../api/client";
import { mintSignalingToken } from "../../api/library";
import { RecoveryController, type RecoveryFailureKind } from "../../webrtc/recovery";

// ── fakes ───────────────────────────────────────────────────────────────────

class FakeChannel {
  readyState: RTCDataChannelState = "open";
  sent: string[] = [];
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  send(data: string) {
    this.sent.push(data);
  }
}

class FakeTransport implements TransportLike {
  videoReceiver: RTCRtpReceiver | null = { kind: "video" } as unknown as RTCRtpReceiver;
  onAudioTrack: ((s: MediaStream) => void) | null = null;
  onWebRtcStateChange:
    | ((kind: "ice" | "connection", from: string, to: string) => void)
    | null = null;
  onSignalingOpen: (() => void) | null = null;
  closedWith: (boolean | undefined)[] = [];
  recoverCalls = 0;
  flowingCalls = 0;
  cancelCalls = 0;
  micSlot = true;
  /** #128 — coords handed to each in-place signalling rebind. */
  rebinds: { url: string; token: string }[] = [];
  /** What the next rebind resolves to. */
  rebindResult: RebindOutcome = "open";
  /** When set, rebinds park here instead of resolving, so a test can fire other
   *  events while one is provably in flight. */
  rebindGate: Promise<void> | null = null;
  unrecoverable: string[] = [];

  constructor(readonly opts: TransportFactoryOptions) {}

  getStats = vi.fn(async () => ({}) as RTCStatsReport);
  hasAbsCaptureTimeExtension = vi.fn(() => true);
  hasMicSlot = () => this.micSlot;
  attachMicTrack = vi.fn(async () => {});
  detachMicTrack = vi.fn(async () => {});
  cancelRecovery = () => {
    this.cancelCalls++;
  };
  recoverMediaPath = () => {
    this.recoverCalls++;
  };
  mediaPathFlowing = () => {
    this.flowingCalls++;
  };
  close = (notifyPeer?: boolean) => {
    this.closedWith.push(notifyPeer);
  };
  rebindSignaling = async (url: string, token: string): Promise<RebindOutcome> => {
    this.rebinds.push({ url, token });
    if (this.rebindGate) await this.rebindGate;
    return this.rebindResult;
  };
  signalingUnrecoverable = (message: string) => {
    this.unrecoverable.push(message);
  };

  // ── drive the runtime from the outside ──
  fireTrack(stream = {} as MediaStream) {
    this.opts.onTrack(stream);
  }
  fireStatus(msg: string) {
    this.opts.onStatus(msg);
  }
  fireSignalingOpen() {
    this.onSignalingOpen?.();
  }
  fireIce(to: string) {
    this.onWebRtcStateChange?.("ice", "checking", to);
  }
  fireChannel(ch: FakeChannel) {
    this.opts.onChannel(ch as unknown as RTCDataChannel);
  }
  fireRecovery(phase: string, message = "…", failureKind?: RecoveryFailureKind) {
    this.opts.onRecoveryState(
      (failureKind ? { phase, message, failureKind } : { phase, message }) as never,
    );
  }
}

function snap(over: Partial<TelemetrySnapshot> = {}): TelemetrySnapshot {
  return {
    fps: 60,
    bitrateKbps: 8000,
    rttMs: 20,
    jbMs: null,
    decodeMs: null,
    packetsLost: 0,
    framesDropped: 0,
    freezeCount: 0,
    presentFps: 60,
    presentSdMs: 4,
    playoutTargetMs: 30,
    encodeMs: null,
    networkMs: null,
    decodeDisplayMs: null,
    inputMetrics: null,
    displayRefreshHz: 60,
    clientHealth: "smooth",
    clientHealthReason: "",
    negotiatedCodec: "h264",
    framesDecodedTotal: 1000,
    bytesReceivedTotal: 500_000,
    g2gMs: 45,
    ...over,
  } as TelemetrySnapshot;
}

function harness(
  opts: {
    mint?: () => Promise<unknown>;
    iceServers?: ICEServer[];
    video?: HTMLVideoElement;
    heldEl?: HTMLCanvasElement;
    replacement?: boolean;
    frames?: FrameRecordings | null;
  } = {},
) {
  let transport!: FakeTransport;
  let emit!: (s: TelemetrySnapshot) => void;
  let telemetryArgs: TelemetryFactoryArgs | null = null;

  const telemetry = {
    onUpdate: vi.fn((fn: (s: TelemetrySnapshot) => void) => {
      emit = fn;
    }),
    start: vi.fn(),
    stop: vi.fn(),
    setDecodeFailed: vi.fn(),
    clockOffsetMs: vi.fn(() => null),
  };
  const tracer = {
    start: vi.fn(),
    stop: vi.fn(),
    emitPlayoutChanged: vi.fn(),
    emitFreezeDetected: vi.fn(),
    emitWebRtcStateChanged: vi.fn(),
    emitBenchWindow: vi.fn(),
  };
  const capture = {
    cleanup: vi.fn(),
    getMetrics: vi.fn(() => null),
    syncKeyboardLock: vi.fn(),
    engage: vi.fn(async () => ({ mode: "pointer-lock" })),
    release: vi.fn(),
  };
  let captureArgs: Record<string, unknown> | null = null;

  const callbacks = {
    onSummonOverlay: vi.fn(),
    onDisconnectSuspected: vi.fn(),
    onReplacementSignaling: vi.fn(),
    onReconnectFailed: vi.fn(),
    onSessionTakenOver: vi.fn(),
  };

  const deps: Partial<SessionRuntimeDeps> = {
    createTransport: (o) => {
      transport = new FakeTransport(o);
      return transport;
    },
    createTelemetry: (a) => {
      telemetryArgs = a;
      return telemetry;
    },
    createTracer: () => tracer,
    setupCapture: ((args: Record<string, unknown>) => {
      captureArgs = args;
      return capture;
    }) as never,
    mintSignalingToken: (opts.mint ?? (async () => ({
      signaling: { url: "wss://new", token: "tok-2" },
    }))) as never,
    loadBench: vi.fn(async () => ({ BenchController: class {} }) as never),
    isBenchModeEnabled: () => false,
  };

  const video = opts.video ?? videoEl();
  const runtime: SessionRuntime = createSessionRuntime({
    sessionId: "sess-1",
    authToken: "auth-1",
    signaling: {
      url: "wss://old",
      token: "tok-1",
      replacement: opts.replacement ?? false,
      iceServers: opts.iceServers,
    },
    videoEl: video,
    heldEl: opts.heldEl,
    frames: opts.frames,
    callbacks,
    deps,
  });

  return {
    runtime,
    video,
    callbacks,
    telemetry,
    tracer,
    capture,
    get telemetryArgs() {
      return telemetryArgs;
    },
    get captureArgs() {
      return captureArgs;
    },
    get transport() {
      return transport;
    },
    emit: (s: TelemetrySnapshot) => emit(s),
  };
}

/** jsdom does not implement HTMLMediaElement.play, and the runtime calls it on
 *  every incoming track. */
function videoEl(): HTMLVideoElement {
  const el = document.createElement("video");
  el.play = vi.fn(async () => {});
  return el;
}

const flush = () => Promise.resolve().then(() => undefined);

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

// ── tests ───────────────────────────────────────────────────────────────────

describe("channel activation", () => {
  it("activates immediately when the channel is already open", () => {
    // The channel may already be "open" when ondatachannel fires; wiring onopen
    // after the fact would silently miss it.
    const h = harness();
    h.runtime.start();
    h.transport.fireChannel(new FakeChannel());

    expect(h.runtime.getSnapshot().channelOpen).toBe(true);
    expect(h.telemetry.start).toHaveBeenCalledTimes(1);
  });

  it("waits for onopen when the channel is still connecting", () => {
    const h = harness();
    h.runtime.start();
    const ch = new FakeChannel();
    ch.readyState = "connecting";
    h.transport.fireChannel(ch);
    expect(h.runtime.getSnapshot().channelOpen).toBe(false);

    ch.readyState = "open";
    ch.onopen?.();
    expect(h.runtime.getSnapshot().channelOpen).toBe(true);
  });

  it("sends input as JSON only while the channel is open", () => {
    const h = harness();
    h.runtime.start();
    const ch = new FakeChannel();
    h.transport.fireChannel(ch);

    const sendInput = h.captureArgs!.sendInput as (m: Record<string, unknown>) => void;
    sendInput({ type: "key", code: 30 });
    expect(ch.sent).toEqual(['{"type":"key","code":30}']);

    ch.readyState = "closed";
    sendInput({ type: "key", code: 31 });
    expect(ch.sent).toHaveLength(1);
  });

  it("reports capture transitions as two distinct booleans", () => {
    // inputCaptured is what the chrome reflects; pointerLocked is the real lock
    // that decides whether an on-screen control can be tapped at all.
    const h = harness();
    h.runtime.start();
    h.transport.fireChannel(new FakeChannel());

    const onCaptureChange = h.captureArgs!.onCaptureChange as (s: {
      captured: boolean;
      pointerLocked: boolean;
    }) => void;
    onCaptureChange({ captured: true, pointerLocked: false });

    expect(h.runtime.getSnapshot()).toMatchObject({ inputCaptured: true, pointerLocked: false });
    expect(h.runtime.isCaptured()).toBe(true); // synchronous, for gesture handlers
  });
});

describe("track / channel ordering (L2)", () => {
  it("arms the playout controller whichever arrives first", () => {
    for (const order of ["track-first", "channel-first"] as const) {
      const h = harness();
      h.runtime.start();
      if (order === "track-first") {
        h.transport.fireTrack();
        h.transport.fireChannel(new FakeChannel());
      } else {
        h.transport.fireChannel(new FakeChannel());
        h.transport.fireTrack();
      }
      // PlayoutController.start() applies its initial target and calls
      // onChange, which the runtime routes to the tracer — proof the controller
      // was armed, in both orders.
      expect(h.tracer.emitPlayoutChanged, order).toHaveBeenCalledTimes(1);
      expect(h.runtime.getSnapshot().channelOpen, order).toBe(true);
    }
  });

  it("does not arm a second controller when the track re-fires", () => {
    const h = harness();
    h.runtime.start();
    h.transport.fireTrack();
    const first = h.tracer.emitPlayoutChanged.mock.calls.length;
    h.transport.fireTrack();
    expect(h.tracer.emitPlayoutChanged.mock.calls.length).toBe(first);
  });
});

describe("telemetry wiring", () => {
  it("gives telemetry the per-frame recorder only when the page records (#1323)", () => {
    const frames = new FrameRecordings();
    for (const f of [frames, null]) {
      const h = harness({ frames: f });
      h.runtime.start();
      h.transport.fireChannel(new FakeChannel());
      expect(h.telemetryArgs?.onFrame).toBe(f ? frames.recorder("webrtc").webrtc : undefined);
    }
  });

  it("fans out to registered consumers and stops on unregister", () => {
    const h = harness();
    const seen: number[] = [];
    const off = h.runtime.registerTelemetry((s) => seen.push(s.fps));
    h.runtime.start();
    h.transport.fireChannel(new FakeChannel());

    h.emit(snap({ fps: 59 }));
    off();
    h.emit(snap({ fps: 61 }));
    expect(seen).toEqual([59]);
  });

  it("drives transport recovery from three stalled windows", () => {
    // The sink owns the counting; this asserts it is actually wired to the
    // transport — the path that made a media outage self-heal.
    const h = harness();
    h.runtime.start();
    h.transport.fireChannel(new FakeChannel());

    for (let i = 0; i < 3; i++) h.emit(snap({ bitrateKbps: 0, fps: 0 }));
    expect(h.transport.recoverCalls).toBe(1);

    h.emit(snap());
    expect(h.transport.flowingCalls).toBe(1);
  });

  it("latches the sticky client_unsupported verdict into the snapshot", () => {
    const h = harness();
    h.runtime.start();
    h.transport.fireChannel(new FakeChannel());

    h.emit(snap({ clientHealth: "client_unsupported" }));
    expect(h.runtime.getSnapshot().clientUnsupported).toBe(true);
    h.emit(snap({ clientHealth: "smooth" }));
    expect(h.runtime.getSnapshot().clientUnsupported).toBe(true); // does not self-heal
  });

  it("collects the end-of-session summary", () => {
    const h = harness();
    h.runtime.start();
    h.transport.fireChannel(new FakeChannel());
    h.emit(snap({ fps: 58, g2gMs: 40 }));
    h.emit(snap({ fps: 60, g2gMs: 44 }));

    expect(h.runtime.summary().fps).toEqual([58, 60]);
    expect(h.runtime.summary().latency).toEqual([40, 44]);
  });
});

describe("status routing", () => {
  // The 4500 close code reaches the runtime only as prose, so this arm still
  // sniffs strings. The ICE arm used to as well, comparing a literal session.ts
  // had stopped emitting — dead code that this test was pinning. ICE now
  // reports through the recovery PHASE, covered below.
  it.each([
    ["signaling relay closed: 4500", true],
    ["host offline", true],
    ["connected", false],
  ])("%s → disconnect suspected: %s", (msg, expected) => {
    const h = harness();
    h.runtime.start();
    h.transport.fireStatus(msg);

    expect(h.runtime.getSnapshot().status).toBe(msg);
    expect(h.callbacks.onDisconnectSuspected).toHaveBeenCalledTimes(expected ? 1 : 0);
  });

  it.each([
    ["degraded", true],
    ["failed", true],
    ["signaling-lost", false],
    ["connected", false],
  ])("recovery phase %s → disconnect suspected: %s", (phase, expected) => {
    // `signaling-lost` deliberately does NOT poll: the host is fine, the
    // control plane is the thing that went away.
    const h = harness();
    h.runtime.start();
    h.transport.fireIce("connected");
    h.transport.fireRecovery(phase);

    expect(h.callbacks.onDisconnectSuspected).toHaveBeenCalledTimes(expected ? 1 : 0);
  });
});

describe("#128 — signalling loss does not destroy a healthy media path", () => {
  it("re-attaches signalling IN PLACE and never re-seats the page", async () => {
    // The live-gate failure this exists to prevent: the control plane restarted,
    // the agent held the session, and then the client's own recovery re-seated
    // its coords, destroying the peer connection that was still carrying media.
    const h = harness();
    h.runtime.start();
    h.transport.fireIce("connected"); // media is up — that is what a rebind protects
    h.transport.fireRecovery("signaling-lost", "signaling closed (1006)");
    await flush();
    await flush();

    expect(h.transport.rebinds).toEqual([{ url: "wss://new", token: "tok-2" }]);
    // The three things that used to happen and must not:
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
    expect(h.transport.closedWith).toEqual([]);
    expect(h.callbacks.onReconnectFailed).not.toHaveBeenCalled();
  });

  it("does not latch the handoff on a rebind, so a later unmount still says bye", async () => {
    // `handoff` suppresses the `bye`. A rebind destroys nothing, so latching it
    // would orphan the host session on the next genuine unmount.
    const h = harness();
    h.runtime.start();
    h.transport.fireIce("connected");
    h.transport.fireRecovery("signaling-lost");
    await flush();
    await flush();
    h.runtime.destroy();

    expect(h.transport.closedWith).toEqual([true]);
  });

  it("keeps minting a fresh token while the attach itself keeps failing", async () => {
    // A single-use token is spent by each attach, so a 4500 (agent still
    // re-registering) must loop back to the mint rather than reuse it.
    const h = harness();
    h.runtime.start();
    h.transport.fireIce("connected");
    h.transport.rebindResult = "retry";
    h.transport.fireRecovery("signaling-lost");
    await flush();
    await flush();
    await vi.advanceTimersByTimeAsync(1_000);
    await flush();
    await flush();

    expect(h.transport.rebinds.length).toBeGreaterThanOrEqual(2);
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
  });

  it("gives up once the rebind budget is spent, and says so terminally", async () => {
    const h = harness();
    h.runtime.start();
    h.transport.fireIce("connected");
    h.transport.rebindResult = "retry";
    h.transport.fireRecovery("signaling-lost");
    for (let i = 0; i < 40; i++) {
      await flush();
      await vi.advanceTimersByTimeAsync(16_000);
      await flush();
    }

    expect(h.transport.unrecoverable.length).toBe(1);
    expect(h.callbacks.onReconnectFailed).toHaveBeenCalledTimes(1);
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
  });

  it("upgrades an in-flight rebind to a re-seat when the media path dies", async () => {
    // The intent is read when the mint RESOLVES. Media dying mid-flight means a
    // fresh peer connection really is needed, so the rebind must not win.
    // A deferred the test releases, so the mint is provably still in flight when
    // the media path dies. (`let release = ...` inside the executor narrows to
    // `null` for TS, hence the object.)
    const gate: { release: (() => void) | undefined } = { release: undefined };
    const minted = new Promise<void>((r) => {
      gate.release = r;
    });
    const h = harness({
      mint: (async () => {
        await minted;
        return { signaling: { url: "wss://new", token: "tok-2" } };
      }) as never,
    });
    h.runtime.start();
    h.transport.fireIce("connected");
    h.transport.fireRecovery("signaling-lost");
    await flush();
    h.transport.fireRecovery("failed"); // media gone while the mint was in flight
    gate.release?.();
    await flush();
    await flush();

    expect(h.transport.rebinds).toEqual([]);
    expect(h.callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
  });

  it("re-seats when the media path dies while a rebind is already in flight (B1)", async () => {
    // The RecoveryController latches itself stopped on `failed` and publishes it
    // exactly once. If the loop does not RE-READ the intent after the rebind
    // resolves, that upgrade is lost forever and the session sits on a
    // reconnected socket with a dead media path.
    const gate: { release: (() => void) | undefined } = { release: undefined };
    const parked = new Promise<void>((r) => {
      gate.release = r;
    });
    const h = harness();
    h.runtime.start();
    h.transport.fireIce("connected");
    h.transport.rebindGate = parked;
    h.transport.fireRecovery("signaling-lost");
    await flush();
    await flush();
    expect(h.transport.rebinds.length).toBe(1);

    h.transport.fireRecovery("failed"); // media dies mid-rebind
    gate.release?.();
    await flush();
    await flush();
    await flush();

    expect(h.callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
  });

  it("does not re-attach after a takeover close ends the attempt (B2)", async () => {
    // Retrying a takeover displaces the tab that displaced us — the #526 loop,
    // on a new path. A terminal outcome must stop the episode dead.
    const h = harness();
    h.runtime.start();
    h.transport.fireIce("connected");
    h.transport.rebindResult = "terminal";
    h.transport.fireRecovery("signaling-lost");
    await flush();
    await flush();
    await vi.advanceTimersByTimeAsync(60_000);
    await flush();

    expect(h.transport.rebinds.length).toBe(1);
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
  });

  it("re-seats a signalling loss that happens before media is up", async () => {
    // A silent re-attach sends no restart_ice, so no offer would ever arrive
    // and the launch would hang. Nothing is protected yet, so re-seat.
    const h = harness();
    h.runtime.start();
    h.transport.fireRecovery("signaling-lost");
    await flush();
    await flush();

    expect(h.transport.rebinds).toEqual([]);
    expect(h.callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
  });

  it("leaves a terminal, actionable state when the mint fails during a rebind (MB1)", async () => {
    // The rebind path sits on `signaling-lost`, whose banner says the stream is
    // still running and offers no action, and reconnectGaveUp then suppresses
    // every later phase. Without terminalising the controller the user reads
    // "Reconnecting to the control plane" forever with no way out.
    const h = harness({
      mint: (async () => {
        throw new ApiError(404, "not_found", "session not found");
      }) as never,
    });
    h.runtime.start();
    h.transport.fireIce("connected");
    h.transport.fireRecovery("signaling-lost");
    await flush();
    await flush();

    expect(h.transport.unrecoverable.length).toBe(1);
    expect(h.callbacks.onReconnectFailed).toHaveBeenCalledTimes(1);
  });

  it.each(["conflict", "session_not_reconnectable"])(
    "a mint refused 409 %s during a rebind is the session's end, not a failed reconnect (C14b)",
    async (code) => {
      const h = harness({
        mint: (async () => {
          throw new ApiError(409, code, "session is not reconnectable");
        }) as never,
      });
      h.runtime.start();
      h.transport.fireIce("connected");
      h.transport.fireRecovery("signaling-lost");
      await flush();
      await flush();

      expect(h.callbacks.onReconnectFailed).not.toHaveBeenCalled();
      expect(h.callbacks.onDisconnectSuspected).toHaveBeenCalledTimes(1);
      expect(h.runtime.getSnapshot().recovery).toMatchObject({
        phase: "failed",
        message: "The session has ended.",
      });
    },
  );

  it("forgives the episode count once signalling has held (N4)", async () => {
    // Without the reset, twelve unrelated blips over a long session end it; with
    // no floor, a control plane that accepts then drops burns all twelve in
    // seconds. This pins the reset half.
    const h = harness();
    h.runtime.start();
    h.transport.fireIce("connected");
    for (let i = 0; i < 3; i++) {
      h.transport.fireRecovery("signaling-lost");
      await flush();
      await flush();
    }
    expect(h.transport.rebinds.length).toBe(3);

    await vi.advanceTimersByTimeAsync(60_000); // signalling held
    for (let i = 0; i < 11; i++) {
      h.transport.fireRecovery("signaling-lost");
      await flush();
      await flush();
    }

    // Still re-attaching: the count restarted rather than carrying the first three.
    expect(h.transport.rebinds.length).toBe(14);
    expect(h.callbacks.onReconnectFailed).not.toHaveBeenCalled();
  });

  it("still re-seats when the media path is what died", async () => {
    // The pre-existing escalation must survive: `failed` is the media verdict.
    const h = harness();
    h.runtime.start();
    h.transport.fireRecovery("failed");
    await flush();
    await flush();

    expect(h.transport.rebinds).toEqual([]);
    expect(h.callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
  });
});

describe("recovery and the replacement handoff (L4)", () => {
  it("mints once, tells the page, and then closes WITHOUT bye", async () => {
    // The whole point: the host session and its app must survive a reconnect.
    const h = harness();
    h.runtime.start();
    h.transport.fireRecovery("failed");
    h.transport.fireRecovery("failed"); // a second failed tick must not re-mint
    await flush();
    await flush();

    expect(h.callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
    expect(h.callbacks.onReplacementSignaling).toHaveBeenCalledWith({
      url: "wss://new",
      token: "tok-2",
      // #509: a mint response with no ice_servers key reads as none configured.
      iceServers: [],
    });

    h.runtime.destroy();
    expect(h.transport.closedWith).toEqual([false]);
  });

  // #526 / L6 — the displacement loop, at the escalation point that caused it.
  it("does NOT mint when the session was taken over (L6)", async () => {
    const h = harness();
    h.runtime.start();
    h.transport.fireRecovery("superseded", "This session was opened in another tab or window");
    await flush();
    await flush();

    expect(h.callbacks.onSessionTakenOver).toHaveBeenCalledTimes(1);
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
    expect(h.callbacks.onReconnectFailed).not.toHaveBeenCalled();
    expect(h.runtime.getSnapshot().recovery).toMatchObject({ phase: "superseded" });
  });

  // #527 — recovery already ended (`failed`) and the mint is pending: the real
  // controller must still deliver the takeover, once, and the mint must lose.
  it("a takeover after `failed` discards the pending mint and reports once (#527)", async () => {
    const gate: { release: (() => void) | undefined } = { release: undefined };
    const minted = new Promise<void>((r) => {
      gate.release = r;
    });
    const mint = vi.fn(async () => {
      await minted;
      return { signaling: { url: "wss://new", token: "tok-2" } };
    });
    const h = harness({ mint: mint as never });
    h.runtime.start();
    const recovery = new RecoveryController({
      onRetry: () => {},
      onState: (state) => h.transport.opts.onRecoveryState(state),
    });

    recovery.terminal("Peer connection failed (DTLS)");
    await flush();
    expect(mint).toHaveBeenCalledTimes(1);

    recovery.superseded("This session was opened in another tab or window");
    recovery.superseded("This session was opened in another tab or window");
    gate.release?.();
    await flush();
    await flush();

    expect(h.callbacks.onSessionTakenOver).toHaveBeenCalledTimes(1);
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
    expect(h.callbacks.onReconnectFailed).not.toHaveBeenCalled();
    expect(h.runtime.getSnapshot().recovery).toMatchObject({ phase: "superseded" });
  });

  // The other half of the same claim: an ordinary terminal failure — a network
  // blip that exhausted bounded recovery — still escalates exactly as before.
  it("still mints on an ordinary terminal failure (L6 does not disarm L3)", async () => {
    const h = harness();
    h.runtime.start();
    h.transport.fireRecovery("failed");
    await flush();
    await flush();

    expect(h.callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
    expect(h.callbacks.onSessionTakenOver).not.toHaveBeenCalled();
  });

  it("publishes non-terminal recovery phases without minting", () => {
    const h = harness();
    h.runtime.start();
    h.transport.fireRecovery("reconnecting", "Recovering connection");

    expect(h.runtime.getSnapshot().recovery).toMatchObject({ phase: "reconnecting" });
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
  });

  it("retries a malformed envelope, then treats it as a failed reconnect, not a crash", async () => {
    // apiFetch resolves a bodyless 2xx to undefined; the old destructure threw a
    // TypeError inside .then and printed it at the user verbatim.
    const mint = vi.fn(async () => undefined);
    const h = harness({ mint });
    h.runtime.start();
    h.transport.fireRecovery("failed");
    await flush();
    expect(h.callbacks.onReconnectFailed).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(mint).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(130_000);

    expect(h.callbacks.onReconnectFailed).toHaveBeenCalledWith(undefined);
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
    expect(h.runtime.getSnapshot().status).toBe(
      "Reconnect failed — this session can no longer be resumed",
    );
  });

  it("still sends bye when the mint failed — that session is not being handed off", async () => {
    const h = harness({
      mint: async () => {
        throw new ApiError(404, "not_found", "session not found");
      },
    });
    h.runtime.start();
    h.transport.fireRecovery("failed");
    await flush();
    await flush();

    h.runtime.destroy();
    expect(h.transport.closedWith).toEqual([true]);
  });
});

// #128 phase 3 — a control-plane restart (~60-90s) fails the mint on the
// network; a session must outlast that, not end at the first failed attempt.
describe("mint retry with backoff (#128)", () => {
  it("retries a network error with backoff, then succeeds without failing the session", async () => {
    let calls = 0;
    const mint = vi.fn(async () => {
      calls++;
      if (calls < 3) throw new TypeError("Failed to fetch");
      return { signaling: { url: "wss://new", token: "tok-2" } };
    });
    const h = harness({ mint });
    h.runtime.start();
    h.transport.fireRecovery("failed");

    await flush(); // attempt 1 rejects, schedules ~1s backoff
    await vi.advanceTimersByTimeAsync(1_000); // attempt 2 rejects, schedules ~2s backoff
    await vi.advanceTimersByTimeAsync(2_000); // attempt 3 succeeds

    expect(mint).toHaveBeenCalledTimes(3);
    expect(h.callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
    expect(h.callbacks.onReplacementSignaling).toHaveBeenCalledWith({
      url: "wss://new",
      token: "tok-2",
      iceServers: [],
    });
    expect(h.callbacks.onReconnectFailed).not.toHaveBeenCalled();
  });

  it("gives up a mint that never answers after 10 s and mints again after the backoff (#1854)", async () => {
    let mints = 0;
    vi.stubGlobal("fetch", (_url: string, init?: RequestInit): Promise<unknown> =>
      ++mints === 1
        ? new Promise((_, reject) => init?.signal?.addEventListener("abort", () => reject(init.signal?.reason)))
        : Promise.resolve({
            ok: true,
            status: 201,
            text: async () => JSON.stringify({ signaling: { url: "wss://new", token: "tok-2" } }),
          }),
    );
    try {
      const h = harness({ mint: mintSignalingToken as unknown as () => Promise<unknown> });
      h.runtime.start();
      h.transport.fireRecovery("failed");

      await vi.advanceTimersByTimeAsync(10_999); // the limit, then all but 1 ms of the 1 s backoff
      expect(mints).toBe(1);
      await vi.advanceTimersByTimeAsync(1);
      expect(mints).toBe(2);
      expect(h.callbacks.onReplacementSignaling).toHaveBeenCalledWith({
        url: "wss://new",
        token: "tok-2",
        iceServers: [],
      });
      expect(h.callbacks.onReconnectFailed).not.toHaveBeenCalled();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("fails fast on a 4xx ApiError, without retrying or burning the budget", async () => {
    const mint = vi.fn(async () => {
      throw new ApiError(404, "session_not_found", "session gone");
    });
    const h = harness({ mint });
    h.runtime.start();
    h.transport.fireRecovery("failed");

    await flush();
    await flush();

    expect(mint).toHaveBeenCalledTimes(1);
    expect(h.callbacks.onReconnectFailed).toHaveBeenCalledTimes(1);
    expect(h.callbacks.onReconnectFailed).toHaveBeenCalledWith("session gone");
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
  });

  it("gives up after the retry budget is exhausted, calling onReconnectFailed exactly once", async () => {
    const mint = vi.fn(async () => {
      throw new ApiError(503, "internal", "control plane restarting");
    });
    const h = harness({ mint });
    h.runtime.start();
    h.transport.fireRecovery("failed");

    await flush();
    // Drain every scheduled backoff timer; the loop must stop on its own once
    // the ~90s budget is spent rather than retrying forever.
    await vi.runAllTimersAsync();

    expect(h.callbacks.onReconnectFailed).toHaveBeenCalledTimes(1);
    expect(h.callbacks.onReconnectFailed).toHaveBeenCalledWith("control plane restarting");
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
    // the budget must have actually been spent retrying, not given up on attempt 1
    expect(mint.mock.calls.length).toBeGreaterThan(1);
  });

  it("honours teardown mid-backoff: no callback fires and the timer does not resume the mint", async () => {
    const mint = vi.fn(async () => {
      throw new TypeError("Failed to fetch");
    });
    const h = harness({ mint });
    h.runtime.start();
    h.transport.fireRecovery("failed");

    await flush(); // attempt 1 rejects, backoff timer armed

    h.runtime.destroy();
    await vi.runAllTimersAsync();

    expect(mint).toHaveBeenCalledTimes(1);
    expect(h.callbacks.onReconnectFailed).not.toHaveBeenCalled();
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
  });
});

describe("teardown levels (L3, L5)", () => {
  it("channel close stops the peripherals but leaves the transport alive", () => {
    // A dead channel is exactly when recovery escalates and mints a replacement
    // token, so closing the transport here would strand the session.
    const h = harness();
    h.runtime.start();
    const ch = new FakeChannel();
    h.transport.fireChannel(ch);

    ch.onclose?.();

    expect(h.telemetry.stop).toHaveBeenCalledTimes(1);
    expect(h.capture.cleanup).toHaveBeenCalledTimes(1);
    expect(h.tracer.stop).toHaveBeenCalledTimes(1);
    expect(h.transport.closedWith).toEqual([]); // transport untouched
    expect(h.runtime.getSnapshot()).toMatchObject({
      channelOpen: false,
      inputCaptured: false,
      pointerLocked: false,
    });
  });

  it("destroy after a channel close does not double-stop the peripherals", () => {
    const h = harness();
    h.runtime.start();
    const ch = new FakeChannel();
    h.transport.fireChannel(ch);
    ch.onclose?.();
    h.runtime.destroy();

    expect(h.telemetry.stop).toHaveBeenCalledTimes(1);
    expect(h.transport.closedWith).toEqual([true]);
  });

  it("destroy before anything connects closes with bye and does not throw", () => {
    const h = harness();
    h.runtime.start();
    expect(() => h.runtime.destroy()).not.toThrow();
    expect(h.transport.closedWith).toEqual([true]);
  });

  it("is idempotent", () => {
    const h = harness();
    h.runtime.start();
    h.runtime.destroy();
    h.runtime.destroy();
    expect(h.transport.closedWith).toEqual([true]);
  });

  it("publishes nothing after destroy", () => {
    const h = harness();
    h.runtime.start();
    const listener = vi.fn();
    h.runtime.subscribe(listener);
    h.runtime.destroy();
    listener.mockClear();

    h.transport.fireStatus("late message");
    expect(listener).not.toHaveBeenCalled();
  });

  it("start is idempotent and does not build a second transport", () => {
    const h = harness();
    h.runtime.start();
    const first = h.transport;
    h.runtime.start();
    expect(h.transport).toBe(first);
  });
});

describe("transport commands", () => {
  it("forwards capture, mic and recovery commands, and is safe before start", async () => {
    const h = harness();
    expect(h.runtime.isCaptured()).toBe(false);
    expect(h.runtime.hasMicSlot()).toBe(false); // no transport yet
    await expect(h.runtime.attachMicTrack({} as MediaStreamTrack)).resolves.toBeUndefined();

    h.runtime.start();
    h.transport.fireChannel(new FakeChannel());
    expect(h.runtime.hasMicSlot()).toBe(true);

    h.runtime.release();
    expect(h.capture.release).toHaveBeenCalledTimes(1);
    h.runtime.syncKeyboardLock();
    expect(h.capture.syncKeyboardLock).toHaveBeenCalledTimes(1);
    h.transport.fireRecovery("degraded");
    h.runtime.cancelRecovery();
    expect(h.transport.cancelCalls).toBe(1);
  });

  it("offers no engage handle until the channel activates", () => {
    const h = harness();
    h.runtime.start();
    expect(h.runtime.engage()).toBeNull();

    h.transport.fireChannel(new FakeChannel());
    expect(h.runtime.engage()).not.toBeNull();
  });

  // ── ICE servers (#509) ────────────────────────────────────────────────────

  it("hands the transport an empty ICE list when the deployment configures none", () => {
    const h = harness();
    h.runtime.start();
    // The pre-#509 behaviour, pinned: host candidates only, never undefined
    // reaching the RTCPeerConnection constructor.
    expect(h.transport.opts.iceServers).toEqual([]);
  });

  it("hands the transport the deployment's ICE servers", () => {
    const servers: ICEServer[] = [
      { urls: ["stun:stun.example.net:3478"] },
      { urls: ["turn:turn.example.net:3478"], username: "u", credential: "c" },
    ];
    const h = harness({ iceServers: servers });
    h.runtime.start();
    expect(h.transport.opts.iceServers).toEqual(servers);
  });

  it("carries the replacement mint's ICE servers, not the launch's", async () => {
    const h = harness({
      iceServers: [{ urls: ["stun:old.example.net:3478"] }],
      mint: async () => ({
        signaling: {
          url: "wss://new",
          token: "tok-2",
          ice_servers: [{ urls: ["stun:new.example.net:3478"] }],
        },
      }),
    });
    h.runtime.start();
    h.transport.fireRecovery("failed", "gave up");
    await flush();

    expect(h.callbacks.onReplacementSignaling).toHaveBeenCalledWith({
      url: "wss://new",
      token: "tok-2",
      iceServers: [{ urls: ["stun:new.example.net:3478"] }],
    });
  });
});

// The launch screen's four steps are these signals and nothing else — a status
// string it does not recognise must never move the rail (#482).
describe("launch signals", () => {
  it("starts with every launch signal false", () => {
    const h = harness();
    h.runtime.start();
    expect(h.runtime.getSnapshot()).toMatchObject({
      wsOpen: false,
      pcConnected: false,
      firstFrame: false,
      channelOpen: false,
    });
  });

  it("records the signalling socket, the ICE path, the first frame and the channel", () => {
    const h = harness();
    h.runtime.start();

    h.transport.fireSignalingOpen();
    expect(h.runtime.getSnapshot().wsOpen).toBe(true);

    h.transport.fireIce("connected");
    expect(h.runtime.getSnapshot().pcConnected).toBe(true);

    h.video.dispatchEvent(new Event("loadeddata"));
    expect(h.runtime.getSnapshot().firstFrame).toBe(true);

    h.transport.fireChannel(new FakeChannel());
    expect(h.runtime.getSnapshot().channelOpen).toBe(true);
  });

  // A blip must not walk the rail backwards mid-launch: the loader's steps are
  // "has this happened", not "is this true now".
  it("keeps the ICE signal latched across a disconnect", () => {
    const h = harness();
    h.runtime.start();
    h.transport.fireIce("completed");
    h.transport.fireIce("disconnected");
    expect(h.runtime.getSnapshot().pcConnected).toBe(true);
    expect(h.runtime.getSnapshot().iceState).toBe("disconnected");
  });

  it("stops listening for the first frame once the runtime is destroyed", () => {
    const h = harness();
    h.runtime.start();
    h.runtime.destroy();
    h.video.dispatchEvent(new Event("loadeddata"));
    expect(h.runtime.getSnapshot().firstFrame).toBe(false);
  });

  // jsdom has no rVFC; the runtime prefers it where it exists, so the handle it
  // returns has to be cancelled too — removing the `loadeddata` listener leaves
  // a pending frame callback armed on a destroyed session's element.
  it("cancels a pending video-frame callback on destroy", () => {
    const h = harness();
    const cancelVideoFrameCallback = vi.fn();
    const requestVideoFrameCallback = vi.fn(() => 77);
    Object.assign(h.video, { requestVideoFrameCallback, cancelVideoFrameCallback });

    h.runtime.start();
    expect(requestVideoFrameCallback).toHaveBeenCalledTimes(1);

    h.runtime.destroy();
    expect(cancelVideoFrameCallback).toHaveBeenCalledWith(77);
  });
});

describe("the last picture through a rebuild (#1861)", () => {
  /** One page's <video> and held canvas. As in a browser, a new source leaves the element with
   *  no picture until its first frame. */
  function stage() {
    const video = videoEl();
    let src: unknown = null;
    let width = 0;
    Object.defineProperties(video, {
      srcObject: { get: () => src, set: (s: unknown) => void ((src = s), (width = 0)) },
      readyState: { get: () => (width ? 4 : 0) },
      videoWidth: { get: () => width },
      videoHeight: { get: () => (width * 9) / 16 },
    });
    const held = document.createElement("canvas");
    held.hidden = true;
    const drawn: number[] = [];
    held.getContext = (() => ({
      drawImage: (s: HTMLVideoElement) => void drawn.push(s.videoWidth),
    })) as never;
    const paint = (w: number) => void (width = w);
    const frame = (w = 1920) => {
      paint(w);
      video.dispatchEvent(new Event("loadeddata"));
    };
    const seat = (replacement: boolean) => {
      const h = harness({ video, heldEl: held, replacement });
      h.runtime.start();
      return h;
    };
    /** The media path fails, and the page re-seats on the replacement coords. */
    const rebuild = async (old: ReturnType<typeof harness>) => {
      old.transport.fireRecovery("failed");
      await vi.advanceTimersByTimeAsync(0);
      expect(old.callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
      old.runtime.destroy();
      return seat(true);
    };
    const live = () => {
      const h = seat(false);
      h.transport.fireTrack();
      frame();
      return h;
    };
    return { video, held, drawn, paint, frame, seat, rebuild, live };
  }

  it("holds nothing on the first launch", () => {
    const s = stage();
    const h = s.seat(false);
    h.transport.fireTrack();
    expect(s.held.hidden).toBe(true);
    s.frame();
    expect(s.held.hidden).toBe(true);
    expect(s.drawn).toEqual([]);
  });

  it("holds the old picture from the new track to its first frame, also when the old track ended", async () => {
    const s = stage();
    const b = await s.rebuild(s.live());
    s.video.dispatchEvent(new Event("ended"));
    expect(s.held.hidden).toBe(true); // the element still shows it itself

    const stream = {} as MediaStream;
    b.transport.fireTrack(stream);
    expect(s.video.srcObject).toBe(stream);
    expect(s.held.hidden).toBe(false);
    expect([s.held.width, s.held.height]).toEqual([1920, 1080]);
    expect(s.drawn).toEqual([1920]);
    expect(b.runtime.getSnapshot().firstFrame).toBe(false);
    expect(b.transport.flowingCalls).toBe(0);

    s.frame(1280);
    expect(s.held.hidden).toBe(true);
    expect(s.held.width).toBe(0);
    expect(b.runtime.getSnapshot().firstFrame).toBe(true);
    expect(b.transport.flowingCalls).toBe(1);
  });

  it("keeps it through a second rebuild that comes before the first one's first frame", async () => {
    const s = stage();
    const b = await s.rebuild(s.live());
    b.transport.fireTrack();
    const c = await s.rebuild(b);
    expect(s.held.hidden).toBe(false);
    c.transport.fireTrack();
    expect(s.held.hidden).toBe(false);
    expect(s.drawn).toEqual([1920]); // the empty element is not drawn over it
    s.frame();
    expect(s.held.hidden).toBe(true);
    expect(c.runtime.getSnapshot().firstFrame).toBe(true);
  });

  it("gives way to a late frame of the retired connection, which is not a first frame", async () => {
    const s = stage();
    const b = await s.rebuild(s.live());
    b.transport.fireTrack();
    const c = await s.rebuild(b);
    s.frame(1280);
    expect(s.held.hidden).toBe(true);
    expect(c.runtime.getSnapshot().firstFrame).toBe(false);
    c.transport.fireTrack();
    expect(s.held.hidden).toBe(false);
    expect(s.drawn).toEqual([1920, 1280]);
  });

  it("does not stand in for the frame a new track never produces", async () => {
    const s = stage();
    const b = await s.rebuild(s.live());
    b.transport.fireTrack();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(b.runtime.getSnapshot().firstFrame).toBe(false);
    b.transport.fireRecovery("degraded");
    expect(b.runtime.getSnapshot().recovery?.phase).toBe("degraded");
    expect(b.callbacks.onDisconnectSuspected).toHaveBeenCalled();
    b.transport.fireRecovery("failed");
    await vi.advanceTimersByTimeAsync(0);
    expect(b.callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
  });

  it("plays the new sound at once, and only once", async () => {
    const s = stage();
    const a = s.live();
    a.transport.onAudioTrack!({} as MediaStream);
    const b = await s.rebuild(a);
    expect(document.querySelectorAll("audio")).toHaveLength(0);
    b.transport.fireTrack();
    const sound = {} as MediaStream;
    b.transport.onAudioTrack!(sound);
    expect(s.held.hidden).toBe(false);
    expect([...document.querySelectorAll("audio")].map((el) => el.srcObject)).toEqual([sound]);
    s.frame();
    expect(document.querySelectorAll("audio")).toHaveLength(1);
    b.runtime.destroy();
  });

  it("swaps on a presented frame, or on loadeddata where a hidden tab presents none", async () => {
    for (const hiddenTab of [false, true]) {
      const s = stage();
      const requestVideoFrameCallback = vi.fn((_present: () => void) => 1);
      Object.assign(s.video, { requestVideoFrameCallback, cancelVideoFrameCallback: () => {} });
      const b = await s.rebuild(s.live());
      b.transport.fireTrack();
      expect(s.held.hidden).toBe(false);
      if (hiddenTab) s.frame();
      else {
        s.paint(1920);
        requestVideoFrameCallback.mock.lastCall![0]();
      }
      expect(s.held.hidden).toBe(true);
      expect(b.runtime.getSnapshot().firstFrame).toBe(true);
    }
  });

  it("holds a WebTransport picture through the fallback until WebRTC's first frame", () => {
    const s = stage();
    s.held.hidden = false; // as webTransportRuntime left it
    const h = s.seat(true);
    h.transport.fireTrack();
    expect(s.held.hidden).toBe(false);
    s.frame();
    expect(s.held.hidden).toBe(true);
  });

  it("leaves nothing behind when the page ends the session, and listens no more", async () => {
    const s = stage();
    const b = await s.rebuild(s.live());
    b.transport.fireTrack();
    b.runtime.destroy();
    expect(s.held.hidden).toBe(true);
    expect(s.held.width).toBe(0);
    s.held.hidden = false;
    s.frame();
    expect(s.held.hidden).toBe(false);
  });

  it("still swaps when the picture cannot be drawn", async () => {
    vi.spyOn(console, "debug").mockImplementation(() => {});
    const s = stage();
    const b = await s.rebuild(s.live());
    s.held.getContext = (() => {
      throw new Error("no memory");
    }) as never;
    const stream = {} as MediaStream;
    b.transport.fireTrack(stream);
    expect(s.video.srcObject).toBe(stream);
    expect(s.held.hidden).toBe(true);
  });
});

describe("snapshot notification dedupe (#78)", () => {
  // The telemetry sink re-reports displayRefreshHz on every ~1 Hz snapshot.
  // Before the dedupe, each report notified subscribers even when nothing
  // changed — SessionPage re-rendered every tick, and the HUD's per-render
  // measure() replayed the open shelf pane's entry animation as a visible
  // flash. A no-op write must not notify.
  it("does not notify subscribers when a telemetry tick changes nothing", () => {
    const h = harness();
    h.runtime.start();
    h.transport.fireChannel(new FakeChannel());
    const notify = vi.fn();
    h.runtime.subscribe(notify);

    h.emit(snap({ displayRefreshHz: 60 }));
    const afterFirst = notify.mock.calls.length;
    expect(h.runtime.getSnapshot().displayRefreshHz).toBe(60);

    h.emit(snap({ displayRefreshHz: 60 }));
    h.emit(snap({ displayRefreshHz: 60 }));
    expect(notify.mock.calls.length).toBe(afterFirst);

    h.emit(snap({ displayRefreshHz: 59 }));
    expect(notify.mock.calls.length).toBe(afterFirst + 1);
    expect(h.runtime.getSnapshot().displayRefreshHz).toBe(59);
  });
});

describe("session sound", () => {
  const audioEl = () => document.body.querySelector("audio");
  let play: ReturnType<typeof vi.spyOn>;
  beforeEach(() => {
    play = vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue(undefined);
  });
  afterEach(() => play.mockRestore());

  it("stays muted until the reveal releases it, then follows the runtime's life", () => {
    const h = harness();
    h.runtime.start();
    h.transport.onAudioTrack?.({} as MediaStream);
    // Steam's startup sound plays under the loading screen; it must not be heard.
    expect(audioEl()?.muted).toBe(true);

    h.runtime.releaseAudio();
    expect(audioEl()?.muted).toBe(false);
    // A muted autoplay the browser blocked is started again, not just unmuted.
    expect(play).toHaveBeenCalled();

    h.runtime.destroy();
    expect(audioEl()).toBeNull();
  });

  it("holds the sound again under the quick-switch screen, and releases it after", () => {
    const h = harness();
    h.runtime.start();
    h.transport.onAudioTrack?.({} as MediaStream);
    h.runtime.releaseAudio();
    expect(audioEl()?.muted).toBe(false);

    h.runtime.holdAudio();
    expect(audioEl()?.muted).toBe(true);
    h.runtime.holdAudio(); // idempotent
    expect(audioEl()?.muted).toBe(true);

    h.runtime.releaseAudio();
    expect(audioEl()?.muted).toBe(false);
    h.runtime.destroy();
  });

  it("keeps a replaced audio track muted while held", () => {
    const h = harness();
    h.runtime.start();
    h.runtime.releaseAudio();
    h.runtime.holdAudio();
    h.transport.onAudioTrack?.({} as MediaStream);
    expect(document.body.querySelectorAll("audio")).toHaveLength(1);
    expect(audioEl()?.muted).toBe(true);
    h.runtime.releaseAudio();
    expect(audioEl()?.muted).toBe(false);
    h.runtime.destroy();
  });

  it("plays a track that arrives after the reveal at once", () => {
    const h = harness();
    h.runtime.start();
    h.runtime.releaseAudio();
    h.transport.onAudioTrack?.({} as MediaStream);
    expect(audioEl()?.muted).toBe(false);
    h.runtime.destroy();
  });

  it("replaces the element when the audio track arrives again", () => {
    const h = harness();
    h.runtime.start();
    h.transport.onAudioTrack?.({} as MediaStream);
    h.transport.onAudioTrack?.({} as MediaStream);
    expect(document.body.querySelectorAll("audio")).toHaveLength(1);
    h.runtime.destroy();
    expect(audioEl()).toBeNull();
  });
});

// #1789 round 2 (amendment 110 / 111 C15, C15b, C17): DTLS failure is reported
// as a client-side fatal error with no rebuild, keyed on structured `failureKind`
// (never message prose); path loss and ICE `failed` still rebuild at once.
describe("DTLS vs path-loss recovery in sessionRuntime (#1789)", () => {
  it("uses structured failureKind (not message prose) to decide DTLS vs rebuild", async () => {
    const mint = vi.fn(async () => ({ signaling: { url: "wss://new", token: "tok-2" } }));
    // Without failureKind: "dtls", even a message containing "DTLS" still rebuilds.
    const hRebuild = harness({ mint });
    hRebuild.runtime.start();
    hRebuild.transport.fireRecovery("failed", "Peer connection failed (DTLS)");
    await flush();
    await flush();
    expect(mint).toHaveBeenCalledTimes(1);
    expect(hRebuild.callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
    expect(hRebuild.callbacks.onReconnectFailed).not.toHaveBeenCalled();

    // With failureKind: "dtls", no rebuild occurs regardless of wording.
    mint.mockClear();
    const hDtls = harness({ mint });
    hDtls.runtime.start();
    hDtls.transport.fireRecovery("failed", "custom client failure text", "dtls");
    await flush();
    await flush();
    expect(mint).not.toHaveBeenCalled();
    expect(hDtls.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
    expect(hDtls.callbacks.onReconnectFailed).toHaveBeenCalledTimes(1);
    expect(hDtls.callbacks.onReconnectFailed).toHaveBeenCalledWith("custom client failure text");
    expect(hDtls.runtime.getSnapshot().status).toBe("custom client failure text");
  });

  it("cancels an in-flight signaling-lost rebind when a DTLS failure arrives", async () => {
    const gate: { release: (() => void) | undefined } = { release: undefined };
    const parked = new Promise<void>((r) => {
      gate.release = r;
    });
    const mint = vi.fn(async () => {
      await parked;
      return { signaling: { url: "wss://new", token: "tok-2" } };
    });
    const h = harness({ mint });
    h.runtime.start();
    h.transport.fireIce("connected");
    h.transport.fireRecovery("signaling-lost");
    await flush();
    expect(mint).toHaveBeenCalledTimes(1);

    h.transport.fireRecovery("failed", "Peer connection failed (DTLS) — the media path cannot be recovered", "dtls");
    gate.release?.();
    await flush();
    await flush();

    expect(h.transport.rebinds).toEqual([]);
    expect(h.callbacks.onReplacementSignaling).not.toHaveBeenCalled();
    expect(h.callbacks.onReconnectFailed).toHaveBeenCalledTimes(1);
  });

  // End-to-end runtime + real QuasarSession tests for T1, T2, T3, T7.
  describe("wired with real QuasarSession (T1, T2, T3, T7)", () => {
    class StubPC {
      static all: StubPC[] = [];
      iceConnectionState = "new";
      connectionState = "new";
      ontrack: unknown = null;
      ondatachannel: unknown = null;
      onicecandidate: unknown = null;
      oniceconnectionstatechange: (() => void) | null = null;
      onconnectionstatechange: (() => void) | null = null;
      closed = false;
      constructor() {
        StubPC.all.push(this);
      }
      setRemoteDescription() {
        return Promise.resolve();
      }
      createAnswer() {
        return Promise.resolve({ type: "answer", sdp: "v=0" });
      }
      setLocalDescription() {
        return Promise.resolve();
      }
      addIceCandidate() {
        return Promise.resolve();
      }
      getTransceivers() {
        return [];
      }
      getReceivers() {
        return [];
      }
      getStats() {
        return Promise.resolve({} as RTCStatsReport);
      }
      close() {
        this.closed = true;
      }
    }

    class StubWS {
      static OPEN = 1;
      static CLOSED = 3;
      static last: StubWS | null = null;
      readyState = StubWS.OPEN;
      sent: Array<{ type: string; pc?: string }> = [];
      onopen: (() => void) | null = null;
      onclose: ((e: { code: number }) => void) | null = null;
      onerror: (() => void) | null = null;
      onmessage: ((e: MessageEvent<string>) => void) | null = null;
      constructor(public url: string) {
        StubWS.last = this;
      }
      send(data: string) {
        this.sent.push(JSON.parse(data));
      }
      close() {
        this.readyState = StubWS.CLOSED;
      }
      deliver(msg: unknown) {
        this.onmessage?.({ data: JSON.stringify(msg) } as MessageEvent<string>);
      }
    }

    const g = globalThis as unknown as Record<string, unknown>;
    let realPc: unknown;
    let realWs: unknown;

    beforeEach(() => {
      realPc = g.RTCPeerConnection;
      realWs = g.WebSocket;
      g.RTCPeerConnection = StubPC;
      g.WebSocket = StubWS;
      StubPC.all = [];
      StubWS.last = null;
    });

    afterEach(() => {
      g.RTCPeerConnection = realPc;
      g.WebSocket = realWs;
    });

    function wiredHarness(replacement = false) {
      let session!: QuasarSession;
      const mint = vi.fn(async () => ({
        signaling: { url: "wss://new", token: "tok-2" },
      }));
      const callbacks = {
        onSummonOverlay: vi.fn(),
        onDisconnectSuspected: vi.fn(),
        onReplacementSignaling: vi.fn(),
        onReconnectFailed: vi.fn(),
        onSessionTakenOver: vi.fn(),
      };
      const video = videoEl();
      const runtime = createSessionRuntime({
        sessionId: "sess-1",
        authToken: "auth-1",
        signaling: { url: "wss://old", token: "tok-1", replacement },
        videoEl: video,
        callbacks,
        deps: {
          createTransport: (o) => {
            session = new QuasarSession(
              o.url,
              o.token,
              o.onTrack,
              o.onStatus,
              o.onChannel,
              o.initialPlayoutMs,
              o.onRecoveryState,
              o.requestOfferOnOpen,
              o.iceServers,
            );
            return session as unknown as TransportLike;
          },
          createTracer: () => ({
            start: vi.fn(),
            stop: vi.fn(),
            emitPlayoutChanged: vi.fn(),
            emitFreezeDetected: vi.fn(),
            emitWebRtcStateChanged: vi.fn(),
            emitBenchWindow: vi.fn(),
          }),
          mintSignalingToken: mint as never,
          isBenchModeEnabled: () => false,
        },
      });
      runtime.start();
      const ws = StubWS.last!;
      const pc = StubPC.all[0]!;
      return { runtime, session, ws, pc, mint, callbacks, video };
    }

    const setIce = (pc: StubPC, s: string) => {
      pc.iceConnectionState = s;
      pc.oniceconnectionstatechange?.();
    };
    const setConn = (pc: StubPC, s: string) => {
      pc.connectionState = s;
      pc.onconnectionstatechange?.();
    };

    it("T1: path loss (restart_ice -> disconnected -> connectionState failed) starts a rebuild", async () => {
      const { session, ws, pc, mint, callbacks } = wiredHarness();
      setIce(pc, "connected");
      setConn(pc, "connected");

      session.recoverMediaPath();
      vi.advanceTimersByTime(0);
      ws.deliver({ type: "offer", pc: "video", sdp: "v=0" });
      setIce(pc, "disconnected");
      vi.advanceTimersByTime(5_000);
      setConn(pc, "failed");

      await flush();
      await flush();

      expect(mint).toHaveBeenCalledTimes(1);
      expect(callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
      expect(callbacks.onReconnectFailed).not.toHaveBeenCalled();
    });

    it("T2: DTLS (ICE connected, no restart pending, connectionState failed) reports DTLS with no rebuild", async () => {
      const { runtime, ws, pc, mint, callbacks } = wiredHarness();
      setIce(pc, "connected");
      setConn(pc, "connected");

      setConn(pc, "failed");
      await flush();
      await flush();
      await vi.advanceTimersByTimeAsync(60_000);

      expect(mint).not.toHaveBeenCalled();
      expect(callbacks.onReplacementSignaling).not.toHaveBeenCalled();
      expect(callbacks.onReconnectFailed).toHaveBeenCalledTimes(1);
      expect(callbacks.onReconnectFailed).toHaveBeenCalledWith(expect.stringContaining("DTLS"));
      expect(runtime.getSnapshot().recovery).toMatchObject({
        phase: "failed",
        failureKind: "dtls",
      });
      expect(runtime.getSnapshot().recovery?.message).toContain("DTLS");
      expect(runtime.getSnapshot().status).toContain("DTLS");

      // Session ended as client failure (not a replacement handoff): destroy sends bye.
      runtime.destroy();
      expect(ws.sent.some((m) => m.type === "bye")).toBe(true);
    });

    it("T3: ICE failed event still rebuilds at once (regression pin)", async () => {
      const { pc, mint, callbacks } = wiredHarness();
      setIce(pc, "connected");
      setIce(pc, "failed");

      await flush();
      await flush();

      expect(mint).toHaveBeenCalledTimes(1);
      expect(callbacks.onReplacementSignaling).toHaveBeenCalledTimes(1);
      expect(callbacks.onReconnectFailed).not.toHaveBeenCalled();
    });

    it("T7: after a rebuild, replacement ICE connected with its own ladder active -> DTLS, no rebuild, ladder cancelled", async () => {
      const { runtime, session, ws, pc, mint, callbacks } = wiredHarness(true);
      ws.onopen?.();
      expect(ws.sent.filter((m) => m.type === "restart_ice").map((m) => m.pc)).toEqual([
        "video",
        "audio",
      ]);

      setIce(pc, "connected");
      // Replacement's own recovery ladder is active before replacement media arrives.
      session.recoverMediaPath();
      vi.advanceTimersByTime(0);
      const restartsBeforeFail = ws.sent.filter((m) => m.type === "restart_ice").length;

      setConn(pc, "failed");
      await flush();
      await flush();

      expect(runtime.getSnapshot().recovery).toMatchObject({
        phase: "failed",
        failureKind: "dtls",
      });
      expect(runtime.getSnapshot().recovery?.message).toContain("DTLS");
      expect(mint).not.toHaveBeenCalled();
      expect(callbacks.onReplacementSignaling).not.toHaveBeenCalled();
      expect(callbacks.onReconnectFailed).toHaveBeenCalledTimes(1);
      expect(callbacks.onReconnectFailed).toHaveBeenCalledWith(expect.stringContaining("DTLS"));

      // Ladder is cancelled: advancing timers produces no more restart_ice and no rebuild.
      await vi.advanceTimersByTimeAsync(60_000);
      expect(ws.sent.filter((m) => m.type === "restart_ice")).toHaveLength(restartsBeforeFail);
      expect(mint).not.toHaveBeenCalled();
      expect(callbacks.onReplacementSignaling).not.toHaveBeenCalled();
    });
  });
});
