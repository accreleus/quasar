/**
 * sessionRuntime — one live session's transport generation as an addressable
 * object: signaling transport, tracer, input capture, telemetry (via
 * telemetrySink), playout controller, bench instrument, and the
 * recovery/replacement-token flow. No React imports, so its races test with a
 * fake transport.
 *
 * The laws a caller depends on:
 *
 *   L1  One instance = one transport generation. New signaling coords never
 *       mutate a runtime; the page destroys and recreates.
 *       `signaling.replacement` maps to requestOfferOnOpen.
 *   L2  onTrack and onChannel have no guaranteed order. Playout is armed in
 *       onTrack; telemetry must read it lazily — passing the value at
 *       construction freezes playout_target_ms whenever the channel activates
 *       first, corrupting the σ-vs-buffer correlation.
 *   L3  Channel close is not destroy. `onChannelGone` stops peripherals but
 *       leaves the transport and its RecoveryController alive — a dead channel
 *       is when recovery escalates to `failed` and mints a replacement token.
 *       Collapsing the two makes a media outage never reconnect.
 *   L4  The handoff latch decides `bye`. A successful mint latches `handoff`
 *       before telling the page, so destroy() closes with notifyPeer=false and
 *       the host session survives the reconnect; an ordinary unmount says bye.
 *       Backwards, this kills the session every reconnect or orphans host
 *       sessions on unmount.
 *   L5  destroy() is idempotent and final: afterwards no callback fires and no
 *       snapshot transition happens (late continuations are guarded).
 *   L6  Not every terminal phase escalates (#526, amends L3). `superseded`
 *       (WS close 4410: a later attach took this session's signaling) is
 *       terminal WITHOUT a mint — minting re-attaches and the two tabs displace
 *       each other forever. L3 reads: a dead channel escalates unless the close
 *       code says someone else owns the session now.
 *   L7  A recovery outlives the runtime (amendment 111). What must survive a
 *       re-seat (the deadline, the retired connection and socket) lives in the
 *       page view's RecoveryEpisode; once that is finished no runtime attaches.
 */

import { mintSignalingToken } from "../../api/library";
import { ApiError } from "../../api/client";
import { dropHeldPicture, holdPicture } from "./heldPicture";
import type { ICEServer } from "../../api/types";
import { setupCapture, type GamepadIdentity } from "../../input/capture";
import type { VirtualPadState } from "../../input/virtualPad";
import { dataChannelSender } from "../../input/inputSender";
import { NEUTRAL_MOUSE, type MouseSettings } from "../../input/mouseScale";
import { QuasarSession, type RebindOutcome, type TakeoverRefusal } from "../../webrtc/session";
import type { RecoveryState } from "../../webrtc/recovery";
import { RecoveryEpisode, type EpisodeOwner } from "../../webrtc/recoveryEpisode";
import { PlayoutController, resolveInitialPlayoutMs } from "../../webrtc/playout";
import {
  SessionTelemetry,
  ABS_CAPTURE_TIME_URI,
  type PostedCounters,
  type TelemetrySnapshot,
} from "../../webrtc/telemetry";
import { TraceEventEmitter } from "../../webrtc/traceEvents";
import type { FrameRecordings } from "../../frames/frameRecorder";
import type { TransportState } from "./launchStall";
import { isBenchModeEnabled } from "../../bench/benchFlag";
import type { BenchController } from "../../bench/benchController";
import { reportBestEffortFailure } from "../../lib/reportBestEffortFailure";
import { createTelemetrySink, type SessionSummaryAccumulator } from "./telemetrySink";

// ── The snapshot the page renders from ──────────────────────────────────────

export interface SessionRuntimeSnapshot {
  status: string;
  channelOpen: boolean;
  /** What the session chrome reflects (strip actions hide, drawer says
   *  "Release input"). Can be true while pointerLocked is false on a device
   *  with no Pointer Lock API — see input/capture.ts. */
  inputCaptured: boolean;
  /** The REAL lock: a locked pointer cannot tap an on-screen control, which is
   *  what gates the floating session-menu button. */
  pointerLocked: boolean;
  recovery: RecoveryState | null;
  /** Sticky for the session — a hard decode failure does not self-heal. */
  clientUnsupported: boolean;
  displayRefreshHz: number | null;
  /** #482: last video-PC ICE state, null until the first transition. Lets the
   *  launch screen tell a transport failure from a scheduling one. */
  iceState: TransportState | null;
  /**
   * The launch screen's four steps (loaderPhases.ts). Latched: each says "this
   * has happened", not "this is true now", so a mid-launch blip cannot walk the
   * rail backwards. The fourth is `channelOpen` above — the input DataChannel
   * opening is the same event.
   */
  wsOpen: boolean;
  pcConnected: boolean;
  firstFrame: boolean;
  /** The host refused this page's takeover; it will get no media (amendment 42). */
  takeoverRefused: TakeoverRefusal | null;
}

const IDLE_SNAPSHOT: SessionRuntimeSnapshot = {
  status: "connecting…",
  channelOpen: false,
  inputCaptured: false,
  pointerLocked: false,
  recovery: null,
  clientUnsupported: false,
  displayRefreshHz: null,
  iceState: null,
  wsOpen: false,
  pcConnected: false,
  firstFrame: false,
  takeoverRefused: null,
};

export { IDLE_SNAPSHOT, SESSION_ENDED };

/** ICE states that mean the media path is up. */
const ICE_UP: readonly string[] = ["connected", "completed"];

/** #128: the replacement-token mint retry budget, sized to outlast a
 *  control-plane recreate (measured ~70s). Exponential from ~1s, capped ~16s. */
// Must OUTLAST the agent's own grace window (QUASAR_SESSION_GRACE_SECS, 90 s by
// default), because the host is the authority on whether the session still
// exists: the client should still be asking at the moment the host decides.
//
// At 90 s the attempts landed at 0, 1, 3, 7, 15, 31, 47, 63, 79 s and the budget
// expired before the next one, leaving 4-6 s of margin against a ~70 s
// control-plane recreate -- so a slightly slower recreate (an image pull, a long
// migration) ended the stream in the browser while the agent was still happily
// holding it. 120 s puts the last attempt at 111 s, past the host's decision
// point. Once the grace HAS expired the host answers 409, which fails fast, so
// the larger budget costs nothing in the genuinely-dead case.
const MINT_RETRY_BUDGET_MS = 120_000;
const RECONNECT_FAILED_MESSAGE = "Reconnect failed — this session can no longer be resumed";
const SESSION_ENDED: RecoveryState = {
  phase: "failed",
  attempt: 0,
  maxAttempts: 0,
  message: "The session has ended.",
};

/** The page's own reason for the end goes first, but a socket the control plane leaves open
 *  after the host's `bye` must not leave a frozen picture with no way out. */
const BYE_CLOSE_WAIT_MS = 5_000;

/**
 * #128: how many separate signalling outages one transport generation will
 * re-attach through. Each successful rebind resets the retry budget (the
 * control plane demonstrably answered), so without a cap a control plane that
 * accepts an attach and immediately drops it would mint tokens forever. Twelve
 * is far past any real restart and still bounded.
 */
const MAX_SIGNALING_EPISODES = 12;

/** #128: signalling up this long means the outage is genuinely over, so the
 *  episode count starts again. */
const SIGNALING_STABLE_RESET_MS = 60_000;

const TRANSPORT_STATES: readonly string[] = [
  "new",
  "checking",
  "connected",
  "completed",
  "failed",
  "disconnected",
  "closed",
];

/** Narrow, don't assert: an unrecognised state becomes null ("no ICE info" to
 *  resolveStall) rather than a bogus value that could pass for a verdict. */
function asTransportState(value: string): TransportState | null {
  return TRANSPORT_STATES.includes(value) ? (value as TransportState) : null;
}

// ── What the runtime needs from the page ────────────────────────────────────

export interface SessionRuntimeCallbacks {
  /** Ctrl+Alt+Shift+Q — capture.ts releases the lock itself, then asks the page
   *  to open the drawer. Esc and Ctrl+Alt+Shift+Z only release; they must NOT
   *  open it. */
  onSummonOverlay(): void;
  /** Keyboard Lock was refused (capture.ts fires this once per capture
   *  instance). Optional and purely informational: the page raises the
   *  explanatory toast; the runtime keeps working with browser-owned Esc. */
  onKeyboardLockRefused?(error: unknown): void;
  /** A controller the browser doesn't recognise started sending (capture.ts
   *  fires this once per pad). Optional and informational: the page explains
   *  that its buttons may be mixed up; the pad is still forwarded. */
  onNonStandardGamepad?(pad: GamepadIdentity): void;
  /** WebTransport moved off PyroWave to `codec` (`hello_ack.codec_switch_reason`,
   *  codec-pyrowave.md §Switching codec). Optional and informational: the page says why. */
  onCodecSwitched?(codec: string, reason: string): void;
  /** A disconnect signature was seen on the status channel. The host-lost poll
   *  stays on the page: hostLost is page state and the poller is page-owned. */
  onDisconnectSuspected(): void | Promise<void>;
  /** Recovery failed and a replacement token was minted. The page re-seats its
   *  signaling coords, which destroys this runtime and creates the next. */
  onReplacementSignaling(coords: { url: string; token: string; iceServers: ICEServer[] }): void;
  /** The mint failed. `serverDetail` is SERVER-authored text only (ApiError
   *  .message); any other throw is a client-side fault the user can do nothing
   *  with, and is reported to the console instead. Not for a session that ended:
   *  that is {@link onDisconnectSuspected}'s to explain (C14b). */
  onReconnectFailed(serverDetail?: string): void;
  /** #526 — a later attach took this session over (recovery phase
   *  `superseded`). The page posts its terminal verdict; there is nothing to
   *  retry, and retrying is the bug. */
  onSessionTakenOver(): void;
}

// ── Seams (production defaults; a test substitutes the browser boundary) ────

/** The transport surface the runtime uses. QuasarSession satisfies it; a test
 *  supplies a fake, because RTCPeerConnection/WebSocket/RTCDataChannel cannot
 *  exist in jsdom at all. */
export interface TransportLike {
  videoReceiver: RTCRtpReceiver | null;
  onAudioTrack: ((stream: MediaStream) => void) | null;
  /** The signalling WebSocket opened. Optional so a fake need not carry it. */
  onSignalingOpen?: (() => void) | null;
  /** The host's `bye`. Optional so a fake need not carry it. */
  onHostBye?: (() => void) | null;
  /** The socket that carried it closed. */
  onHostGone?: (() => void) | null;
  onTakeoverRefused?: ((refusal: TakeoverRefusal) => void) | null;
  onWebRtcStateChange:
    | ((kind: "ice" | "connection", from: string, to: string) => void)
    | null;
  getStats(): Promise<RTCStatsReport>;
  hasAbsCaptureTimeExtension(uri: string): boolean;
  hasMicSlot(): boolean;
  attachMicTrack(track: MediaStreamTrack): Promise<void>;
  detachMicTrack(): Promise<void>;
  cancelRecovery(): void;
  /** #128 — re-attach signalling in place, keeping the peer connections and the
   *  data channel. `retry` means the attach did not come up and another token
   *  is worth spending; `terminal` means re-attaching cannot help. */
  rebindSignaling(url: string, token: string): Promise<RebindOutcome>;
  /** #128 — give up re-attaching; moves recovery to its terminal phase. */
  signalingUnrecoverable(message: string): void;
  recoverMediaPath(): void;
  mediaPathFlowing(): void;
  /** Amendment 111. Optional so a fake need not carry them. */
  mediaStillStalled?(): void;
  chooseRebuild?(): void;
  abandonAttach?(): void;
  noteInputSent?(): void;
  hostEnded?(): void;
  takenOver?(): void;
  close(notifyPeer?: boolean): void;
}

export interface TransportHandlers {
  onTrack(stream: MediaStream): void;
  onStatus(message: string): void;
  onChannel(channel: RTCDataChannel): void;
  onRecoveryState(state: RecoveryState): void;
}

export interface TransportFactoryOptions extends TransportHandlers {
  url: string;
  token: string;
  initialPlayoutMs: number;
  requestOfferOnOpen: boolean;
  /** #509: the deployment's STUN/TURN servers, carried with the coords they
   *  arrived on. Empty is the LAN default. */
  iceServers: ICEServer[];
  episode: RecoveryEpisode;
}

export interface SessionRuntimeDeps {
  createTransport(opts: TransportFactoryOptions): TransportLike;
  createTelemetry(args: TelemetryFactoryArgs): TelemetryLike;
  createTracer(sessionId: string, authToken: string): TracerLike;
  setupCapture: typeof setupCapture;
  mintSignalingToken: typeof mintSignalingToken;
  loadBench(): Promise<{ BenchController: typeof BenchController }>;
  isBenchModeEnabled(): boolean;
}

export interface TelemetryFactoryArgs {
  videoEl: HTMLVideoElement;
  getStats: () => Promise<RTCStatsReport>;
  channel: RTCDataChannel;
  sessionId: string;
  authToken: string;
  playoutTargetMs: () => number;
  getCaptureMetrics: Parameters<typeof setupCapture> extends never ? never : () => unknown;
  tierFps?: number;
  hasAbsCaptureTime: () => boolean;
  counters?: PostedCounters;
  onFrame?: (metadata: VideoFrameCallbackMetadata) => void;
}

export interface TelemetryLike {
  onUpdate(fn: (snap: TelemetrySnapshot) => void): void;
  start(): void;
  stop(): void;
  setDecodeFailed(failed: boolean): void;
  clockOffsetMs(): number | null;
}

export interface TracerLike {
  start(): void;
  stop(): void;
  emitPlayoutChanged(from: number, to: number, reason: string): void;
  emitFreezeDetected(gapMs: number | null, isHidden: boolean): void;
  emitWebRtcStateChanged(kind: "ice" | "connection", from: string, to: string): void;
  emitBenchWindow(payload: unknown): void;
}

const productionDeps: SessionRuntimeDeps = {
  createTransport: (o) =>
    new QuasarSession(
      o.url,
      o.token,
      o.onTrack,
      o.onStatus,
      o.onChannel,
      o.initialPlayoutMs,
      o.onRecoveryState,
      o.requestOfferOnOpen,
      o.iceServers,
      o.episode,
    ) as unknown as TransportLike,
  createTelemetry: (a) =>
    new SessionTelemetry(
      a.videoEl,
      a.getStats,
      a.channel,
      a.sessionId,
      a.authToken,
      a.playoutTargetMs,
      a.getCaptureMetrics as never,
      a.tierFps,
      a.hasAbsCaptureTime,
      a.counters,
      a.onFrame,
    ) as unknown as TelemetryLike,
  createTracer: (sessionId, authToken) =>
    new TraceEventEmitter(sessionId, authToken) as unknown as TracerLike,
  setupCapture,
  mintSignalingToken,
  loadBench: () => import("../../bench/benchController"),
  isBenchModeEnabled,
};

// ── Config + public surface ─────────────────────────────────────────────────

export interface SessionRuntimeConfig {
  sessionId: string;
  authToken: string;
  /** #509: `iceServers` travels with the url/token it was minted alongside —
   *  a replacement mint may return a different list than the launch. */
  signaling: { url: string; token: string; replacement: boolean; iceServers?: ICEServer[] };
  /** The page renders the <video>; the runtime is handed the node. */
  videoEl: HTMLVideoElement;
  /** Shows the last picture over `videoEl` while a new track has no frame yet. */
  heldEl?: HTMLCanvasElement | null;
  playout0Ms?: number;
  /** `?playout=` — when present the adaptive controller stays off, because the
   *  measurement instrument is absolute. */
  playoutOverrideMs?: number | null;
  /** The launched profile's fps, for the client-health classifier's per-frame
   *  budget. Undefined when unknown. */
  tierFps?: number;
  /** The page view's posted cumulative counters; each runtime it builds continues them. */
  counters?: PostedCounters;
  /** The page view's per-frame recordings (`?frames=1`); null records nothing. */
  frames?: FrameRecordings | null;
  /** The page view's; each runtime it builds continues it (L7). */
  episode?: RecoveryEpisode;
  callbacks: SessionRuntimeCallbacks;
  deps?: Partial<SessionRuntimeDeps>;
}

export interface EngageResult {
  mode: string;
  [k: string]: unknown;
}

export interface SessionRuntime {
  getSnapshot(): SessionRuntimeSnapshot;
  subscribe(listener: () => void): () => void;
  start(): void;
  destroy(): void;
  /** null until the input channel activates — exactly when every control that
   *  offers capture is disabled. */
  engage(): ReturnType<ReturnType<typeof setupCapture>["engage"]> | null;
  release(): void;
  syncKeyboardLock(): void;
  /** Relative mouse speed; held for a channel that opens later. */
  setMouse(settings: MouseSettings): void;
  /** On-screen controls' pad; null clears it (the host is left nothing held). */
  setVirtualPad(pad: VirtualPadState | null): void;
  /** SYNCHRONOUS truth for gesture handlers, which must not read last-rendered
   *  state. This is why the runtime is an object and not a hook. */
  isCaptured(): boolean;
  cancelRecovery(): void;
  /** The page read a terminal state: no reconnect may start or go on. Idempotent. */
  noteSessionEnded(): void;
  hasMicSlot(): boolean;
  attachMicTrack(track: MediaStreamTrack): Promise<void>;
  detachMicTrack(): Promise<void>;
  /** Stable for the runtime's lifetime; subscribing never causes a snapshot
   *  transition, keeping the video/input subtree off the 1 Hz telemetry path. */
  registerTelemetry(fn: (snap: TelemetrySnapshot) => void): () => void;
  summary(): SessionSummaryAccumulator;
  /** Unmutes the session's sound. It starts muted so nothing the app plays before the
   *  reveal (Steam's startup sound under the loading screen) is heard; idempotent. */
  releaseAudio(): void;
  /** The mirror of releaseAudio: mutes the sound again, and keeps a replaced audio
   *  track muted, until the next releaseAudio. Idempotent. */
  holdAudio(): void;
}

export function createSessionRuntime(cfg: SessionRuntimeConfig): SessionRuntime {
  const deps: SessionRuntimeDeps = { ...productionDeps, ...cfg.deps };

  let snapshot: SessionRuntimeSnapshot = { ...IDLE_SNAPSHOT };
  const listeners = new Set<() => void>();

  const episode = cfg.episode ?? new RecoveryEpisode();

  let transport: TransportLike | null = null;
  let tracer: TracerLike | null = null;
  let telemetry: TelemetryLike | null = null;
  let playout: PlayoutController | null = null;
  let bench: BenchController | null = null;
  let captureCleanup: (() => void) | null = null;
  let captureKbSync: (() => void) | null = null;
  let captureEngage: ReturnType<typeof setupCapture>["engage"] | null = null;
  let captureRelease: (() => void) | null = null;
  let captureSetMouse: ((m: MouseSettings) => void) | null = null;
  let captureSetVirtualPad: ((p: VirtualPadState | null) => void) | null = null;
  let mouse: MouseSettings = NEUTRAL_MOUSE;
  let audioCleanup: (() => void) | null = null;
  let audioEl: HTMLAudioElement | null = null;
  let audioHeld = true;
  let firstFrameCleanup: (() => void) | null = null;
  let captured = false;

  let started = false;
  let destroyed = false;
  /** L4 — latched before the page is told, never cleared. */
  let handoff = false;
  /** Per-instance dedupe, so an old and a new runtime cannot double-mint. */
  let mintInFlight = false;
  /** The current mint loop. An earlier one was abandoned with its rebuild (C17d). */
  let mintRun = 0;
  /**
   * #128 — what the pending mint is FOR. `rebind` re-attaches signalling in
   * place and keeps the peer connection; `reseat` hands new coords to the page,
   * which destroys this runtime and builds the next one.
   *
   * Read when the mint RESOLVES, not when it is requested, and it only ever
   * upgrades `rebind` -> `reseat`: a mint started because signalling dropped
   * must re-seat if the media path died while it was in flight, because then a
   * fresh peer connection really is needed.
   */
  let reconnectIntent: "rebind" | "reseat" = "rebind";
  /** Read through a function: the loop mutates this ACROSS awaits, which
   *  narrowing would otherwise optimise away. */
  const currentIntent = (): "rebind" | "reseat" => reconnectIntent;
  /** #128 — signalling outages re-attached through, bounded by
   *  MAX_SIGNALING_EPISODES and forgiven after a spell of stable signalling. */
  let signalingEpisodes = 0;
  /** Clears the episode count once signalling has held for
   *  SIGNALING_STABLE_RESET_MS, so the cap catches a control plane that accepts
   *  and immediately drops (which would otherwise burn all 12 in a second or
   *  two) without ending a long, healthy session that saw a dozen unrelated
   *  blips hours apart. */
  let signalingStableTimer: ReturnType<typeof setTimeout> | null = null;
  /** #128 — set once reconnection has been abandoned, so the terminal phase it
   *  emits cannot re-enter the escalation it just left. */
  let reconnectGaveUp = false;
  /** The pending backoff wait between mint attempts (#128), so destroy() can
   *  cancel it instead of leaving a timer armed past teardown. */
  let mintRetryTimer: ReturnType<typeof setTimeout> | null = null;
  let mintRetryWake: (() => void) | null = null;
  /** The controller's last state, while that is `signaling-lost`. */
  let signalingLost: RecoveryState | null = null;
  /** Armed by the host's `bye`, until its socket closes. */
  let byeTimer: ReturnType<typeof setTimeout> | null = null;

  const telemetrySubs = new Set<(snap: TelemetrySnapshot) => void>();

  const hasOverride = cfg.playoutOverrideMs != null;
  const initialPlayoutMs = resolveInitialPlayoutMs(
    cfg.playout0Ms,
    hasOverride ? `?playout=${cfg.playoutOverrideMs}` : undefined,
  );

  const sink = createTelemetrySink({
    fanOut: (snap) => {
      for (const fn of telemetrySubs) fn(snap);
    },
    playoutSample: (sample) => playout?.sample(sample),
    recoverMediaPath: () => transport?.recoverMediaPath(),
    mediaStillStalled: () => transport?.mediaStillStalled?.(),
    mediaPathFlowing: () => transport?.mediaPathFlowing(),
    emitFreezeDetected: (gapMs, isHidden) => tracer?.emitFreezeDetected(gapMs, isHidden),
    setDecodeFailed: () => telemetry?.setDecodeFailed(true),
    onClientUnsupported: () => set({ clientUnsupported: true }),
    onDisplayRefreshHz: (hz) => set({ displayRefreshHz: hz }),
    now: () => performance.now(),
    isHidden: () => typeof document !== "undefined" && document.visibilityState === "hidden",
  });

  function set(next: Partial<SessionRuntimeSnapshot>): void {
    if (destroyed) return; // L5
    // A no-op write must not notify: the telemetry sink re-reports
    // displayRefreshHz every snapshot (~1 Hz), and an unconditional notify
    // re-rendered SessionPage each tick — which replayed the HUD shelf's
    // entry animation through Hud's per-render measure() (#78).
    let changed = false;
    for (const k in next) {
      const key = k as keyof SessionRuntimeSnapshot;
      if (!Object.is(snapshot[key], next[key])) {
        changed = true;
        break;
      }
    }
    if (!changed) return;
    snapshot = { ...snapshot, ...next };
    for (const listener of [...listeners]) listener();
  }

  /** L3 — peripherals only. The transport and its recovery controller live on. */
  function onChannelGone(): void {
    set({ channelOpen: false, pointerLocked: false, inputCaptured: false });
    captured = false;
    captureCleanup?.();
    captureCleanup = null;
    captureKbSync = null;
    captureEngage = null;
    captureRelease = null;
    captureSetMouse = null;
    captureSetVirtualPad = null;
    // Bench stops before telemetry: its final flush reads the clock offset off
    // the telemetry instance. __qBench stays on window for the harness.
    bench?.stop();
    bench = null;
    telemetry?.stop();
    telemetry = null;
    playout?.stop();
    playout = null;
    tracer?.stop();
    tracer = null;
  }

  function activateChannel(ch: RTCDataChannel): void {
    if (destroyed) return;
    set({ channelOpen: true });

    const { send } = dataChannelSender(ch);
    const sendInput: typeof send = (msg) => {
      transport?.noteInputSent?.();
      send(msg);
    };

    const capture = deps.setupCapture({
      videoEl: cfg.videoEl,
      sendInput,
      onCaptureChange: ({ captured: isCaptured, pointerLocked: locked }) => {
        captured = isCaptured;
        set({ inputCaptured: isCaptured, pointerLocked: locked });
      },
      channel: ch,
      // Keyboard Lock captures Escape for the game, but only in fullscreen;
      // capture.ts reads live fullscreen state through this.
      isFullscreen: () => document.fullscreenElement != null,
      onSummonOverlay: () => cfg.callbacks.onSummonOverlay(),
      onKeyboardLockRefused: (error) => cfg.callbacks.onKeyboardLockRefused?.(error),
      onNonStandardGamepad: (pad) => cfg.callbacks.onNonStandardGamepad?.(pad),
      mouse,
    });
    captureSetMouse = capture.setMouse;
    captureSetVirtualPad = capture.setVirtualPad;
    captureCleanup = capture.cleanup;
    captureKbSync = capture.syncKeyboardLock;
    captureEngage = capture.engage;
    captureRelease = capture.release;

    const tm = deps.createTelemetry({
      videoEl: cfg.videoEl,
      getStats: () => transport!.getStats(),
      channel: ch,
      sessionId: cfg.sessionId,
      authToken: cfg.authToken,
      // L2 — lazy on purpose. Reads the live controller if it exists yet.
      playoutTargetMs: () => playout?.currentMs() ?? initialPlayoutMs,
      getCaptureMetrics: capture.getMetrics as never,
      tierFps: cfg.tierFps,
      hasAbsCaptureTime: () => transport!.hasAbsCaptureTimeExtension(ABS_CAPTURE_TIME_URI),
      counters: cfg.counters,
      onFrame: cfg.frames?.recorder("webrtc").webrtc,
    });
    tm.onUpdate((snap) => sink.push(snap));
    tm.start();
    telemetry = tm;

    // ?bench=1 only — it reads back pixels every displayed frame, so it must
    // never start for an ordinary session.
    if (deps.isBenchModeEnabled() && bench === null) {
      void deps
        .loadBench()
        .then(({ BenchController: Ctor }) => {
          // channel may have closed while the chunk was in flight; arming onto
          // a dead session would leak an RVFC loop nothing stops
          if (destroyed || ch.readyState !== "open" || bench !== null) return;
          const b = new Ctor({
            video: cfg.videoEl,
            sendInput,
            emitWindow: (payload: unknown) => tracer?.emitBenchWindow(payload),
            getClockOffsetMs: () => tm.clockOffsetMs(),
            getStats: () => transport!.getStats(),
          } as never);
          b.start();
          bench = b;
          (window as unknown as Record<string, unknown>)["__qBench"] = b.handle();
        })
        .catch((err: unknown) => {
          reportBestEffortFailure("silent-debug", "bench: load instrument", err);
        });
    }
  }

  // #128: an ApiError's status is the only faithful transient/terminal signal
  // (see ApiError in api/client.ts). A non-ApiError rejection is the fetch
  // itself failing (network down, which is exactly the control-plane-restart
  // case) and is transient the same way, as is an answer that cannot be read. A 4xx but
  // 429 means the token or session is genuinely rejected, so it must fail fast
  // rather than burn the budget.
  function isTransientMintError(err: unknown): boolean {
    if (!(err instanceof ApiError)) return true;
    return err.status === 429 || (err.status >= 500 && err.status < 600);
  }

  /** C14b: the control plane's proof that the session is over, whatever the `409`'s code:
   *  older ones send `conflict`. */
  function isSessionEnded(err: unknown): boolean {
    return err instanceof ApiError && err.status === 409;
  }

  /** Resolves after `ms`, or immediately once cancelMintRetryWait() runs (destroy
   *  mid-backoff). The timer is cleared either way so nothing outlives destroy(). */
  function mintRetryWait(ms: number): Promise<void> {
    return new Promise((resolve) => {
      mintRetryWake = resolve;
      mintRetryTimer = setTimeout(() => {
        mintRetryTimer = null;
        mintRetryWake = null;
        resolve();
      }, ms);
    });
  }

  function cancelMintRetryWait(): void {
    if (mintRetryTimer !== null) {
      clearTimeout(mintRetryTimer);
      mintRetryTimer = null;
    }
    if (mintRetryWake !== null) {
      const wake = mintRetryWake;
      mintRetryWake = null;
      wake();
    }
  }

  function failReconnect(err: unknown): void {
    // only server-authored text is ever shown
    const detail = err instanceof ApiError ? err.message : undefined;
    if (!(err instanceof ApiError)) {
      reportBestEffortFailure("silent-debug", "session: mint replacement signaling token", err);
    }
    abandonReconnect(RECONNECT_FAILED_MESSAGE, detail);
  }

  /**
   * #128 — the single exit for "we are not getting signalling back".
   *
   * It MUST terminalise the recovery controller, not just latch the runtime.
   * On the rebind path the controller is sitting on `signaling-lost`, whose
   * banner says the stream is still running and offers no action; and
   * `reconnectGaveUp` then suppresses every later phase, so nothing would ever
   * replace it. The user would be left reading "Reconnecting to the control
   * plane" forever, with no way out. Before this change the mint was only ever
   * reached THROUGH `failed`, so a terminal banner always already existed —
   * which is exactly why it is easy to miss now.
   */
  function abandonReconnect(message: string, detail?: string): void {
    if (destroyed) return;
    reconnectGaveUp = true;
    if (signalingStableTimer !== null) clearTimeout(signalingStableTimer);
    signalingStableTimer = null;
    transport?.signalingUnrecoverable(message);
    set({ status: message });
    // A controller that a path loss already stopped does not report again.
    if (snapshot.recovery?.phase !== "failed") {
      set({ recovery: { phase: "failed", attempt: 0, maxAttempts: 0, message } });
    }
    finishEpisode();
    cfg.callbacks.onReconnectFailed(detail);
  }

  /** The recovery is over for good. While replacing, that closes every connection, a rebuild
   *  still attaching among them, so that none comes up later (amendment 111, C14). Otherwise
   *  the transport stays, to say `bye` when the page leaves. */
  function finishEpisode(closeTransport = episode.replacing || rebuildCancelled()): void {
    episode.finish(snapshot.recovery);
    if (!closeTransport) return;
    onChannelGone();
    transport?.close(false);
  }

  /** After a Cancel nothing of the rebuild stays open: no media may arrive under it (#1853). */
  function rebuildCancelled(): boolean {
    return snapshot.recovery?.failureKind === "cancelled" && episode.rebuildPending;
  }

  const episodeOwner: EpisodeOwner = {
    // C14
    onExpired: () => {
      cancelMintRetryWait();
      abandonReconnect(RECONNECT_FAILED_MESSAGE);
    },
    // C17d
    onAttachExpired: () => {
      transport?.abandonAttach?.();
      // With nothing under way but a back-off, the next rebuild waits it out.
      if (mintRetryTimer === null) startReconnect(true);
    },
    // C11b, C14d
    onTakenOver: () => {
      transport?.takenOver?.();
      finishEpisode(true);
    },
    onHostBye: () => void sessionEnded(),
    onMediaBack: () => {
      if (signalingLost) publishRecovery(signalingLost);
    },
  };

  /** C14b: a normal end. The page asks the control plane why (#753). */
  function hostEnded(): void | Promise<void> {
    stopReconnect();
    return cfg.callbacks.onDisconnectSuspected();
  }

  function stopReconnect(): void {
    reconnectGaveUp = true;
    cancelMintRetryWait();
    transport?.hostEnded?.();
    // The rebuild that `reconnecting` stood for is off, and with the input channel gone the
    // notice is the only way out (#812): it does not wait for the page's read.
    if (reconnectIntent === "reseat" && snapshot.recovery?.phase === "reconnecting") {
      set({ recovery: SESSION_ENDED });
    }
    finishEpisode();
  }

  /** The web client's own rule beside C14b: a terminal session read ends the session as a
   *  mint's `409` does. A takeover or a recovery that already failed keeps its own notice. */
  function noteSessionEnded(): void {
    if (destroyed || reconnectGaveUp || episode.finished) return;
    // First: a runtime seated after this one shows the verdict the episode finishes with.
    set({ recovery: SESSION_ENDED });
    stopReconnect();
  }

  /** The same with nothing left attached. The page's own reason goes first; a stop that has
   *  none keeps the recovery notice, whose "Back to library" is the only way out. */
  async function sessionEnded(): Promise<void> {
    try {
      await hostEnded();
    } catch (err) {
      reportBestEffortFailure("silent-debug", "session: read the end reason", err);
    }
    if (snapshot.recovery?.phase === "superseded") return;
    set({ recovery: SESSION_ENDED });
  }

  // Bounded retry around the mint (#128): a control-plane restart fails the
  // request on the network for ~60-90s, and one attempt used to end the
  // session outright. Only the mint call is retried — a successful response
  // with a malformed envelope is a local bug, not a transient condition, and
  // stays a single, immediate failure (matches the pre-#128 behaviour).
  async function mintReplacementWithRetry(run: number, afterFailure: boolean): Promise<void> {
    /** Destroyed, reconnection abandoned (including by a takeover), or this run's rebuild
     *  abandoned (C17d): a late mint or rebind result must be discarded, never acted on. */
    const halted = (): boolean => destroyed || reconnectGaveUp || run !== mintRun;
    let elapsedBackoffMs = 0;
    /** A rebuild's bound is `E` alone (C14); a launch's is the session's own end. */
    const withinBudget = (delay: number) =>
      episode.replacing || episode.launching || elapsedBackoffMs + delay <= MINT_RETRY_BUDGET_MS;
    if (afterFailure) await mintRetryWait(episode.nextBackoff());
    for (;;) {
      if (halted()) return;
      let signaling: Awaited<ReturnType<typeof deps.mintSignalingToken>>["signaling"];
      try {
        // apiFetch resolves a bodyless 2xx to undefined.
        signaling = (await deps.mintSignalingToken(cfg.authToken, cfg.sessionId))?.signaling;
        if (!signaling?.url || !signaling?.token) throw new Error("malformed signaling envelope");
      } catch (err) {
        if (isSessionEnded(err)) {
          // An abandoned mint's too (C14b), and a later generation may act by now.
          if (!episode.finished) episode.owner?.onHostBye();
          return;
        }
        if (halted()) return;
        episode.mintFailed();
        const delay = episode.nextBackoff();
        if (isTransientMintError(err) && withinBudget(delay)) {
          elapsedBackoffMs += delay;
          await mintRetryWait(delay);
          if (halted()) return;
          continue;
        }
        failReconnect(err);
        return;
      }
      if (halted()) return;
      episode.minted();
      // L1' — the intent is read HERE, not where the mint was requested, so a
      // rebind whose media path died mid-flight re-seats instead.
      if (currentIntent() === "reseat") {
        // A launch that had its offer and never connected is rebuilt too, from here on under
        // the episode. One still waiting for it starts over as a launch.
        if (!episode.replacing && !episode.launching) transport?.chooseRebuild?.();
        handoff = true; // L4 — latch BEFORE the page re-seats coords
        cfg.callbacks.onReplacementSignaling({
          url: signaling.url,
          token: signaling.token,
          // #509: from the mint that produced these coords, not the launch
          iceServers: signaling.ice_servers ?? [],
        });
        return;
      }

      // #128 — signalling only. `handoff` is deliberately NOT latched: it
      // suppresses the `bye` on destroy, and a rebind never destroys anything,
      // so latching it here would leave the flag set for a LATER genuine
      // unmount (L4).
      const outcome: RebindOutcome = await (transport?.rebindSignaling(
        signaling.url,
        signaling.token,
      ) ?? Promise.resolve<RebindOutcome>("terminal"));
      if (halted()) return;
      // Also how a 4401 or 4404 on the attach reaches the mint: the close code is no proof that
      // the session ended. The mint's 409 is (amendment 111, C14b), or a terminal session read
      // (noteSessionEnded).
      if (currentIntent() === "reseat") continue;

      // The recovery controller latches itself stopped on its terminal phase,
      // so a media failure that arrived while this rebind was in flight was
      // published exactly once and will never be republished. Re-read the
      // intent HERE or that upgrade is lost and the session sits on a
      // reconnected socket with a dead media path.
      if (outcome === "open") {
        if (signalingStableTimer !== null) clearTimeout(signalingStableTimer);
        signalingStableTimer = setTimeout(() => {
          signalingStableTimer = null;
          signalingEpisodes = 0;
          episode.attachProven();
        }, SIGNALING_STABLE_RESET_MS);
        return;
      }
      if (outcome === "terminal") {
        // The session has its verdict from the close code itself (takeover,
        // refused token, or a session the control plane already ended). Another
        // token cannot change it, and re-attaching a takeover would displace
        // the tab that displaced us — the #526 loop on a new path.
        reconnectGaveUp = true;
        return;
      }

      // `retry`: the attach did not come up — the agent may still be
      // re-registering. Another attach needs another single-use token, so this
      // loops back to the mint rather than reusing the one just spent.
      const delay = episode.nextBackoff();
      if (!withinBudget(delay)) {
        abandonReconnect("The control plane did not come back; this session can no longer be resumed");
        return;
      }
      elapsedBackoffMs += delay;
      await mintRetryWait(delay);
      if (halted()) return;
    }
  }



  /** `signaling-lost` says that the picture is live. It is not during a media recovery, or
   *  before the host has answered an attach. And the controller's `failed` is not the end while
   *  a rebuild follows it: the page shows `failed` as "stopped" (#1853). Nor is a rebuild's
   *  `connecting` a fresh start: the notice, and its Cancel, last until media. */
  function publishRecovery(next: RecoveryState): void {
    const rebuilding =
      (next.phase === "failed" && !next.failureKind && !reconnectGaveUp) ||
      (next.phase === "connecting" && episode.running);
    set({
      recovery:
        rebuilding || (next.phase === "signaling-lost" && (episode.attaching || episode.running))
          ? { ...next, phase: "reconnecting", message: "Connection lost. Reconnecting…" }
          : next,
    });
  }

  function handleRecovery(next: RecoveryState): void {
    signalingLost = next.phase === "signaling-lost" ? next : null;
    publishRecovery(next);
    // L6 — `superseded` must never reach the mint below; the controller has
    // already latched itself stopped, so this notification arrives once.
    if (next.phase === "superseded") {
      // A mint already in flight must not replace the transport afterwards: this
      // page has stopped, and the replacement would re-attach over the new owner.
      reconnectGaveUp = true;
      cancelMintRetryWait();
      finishEpisode();
      if (!destroyed) cfg.callbacks.onSessionTakenOver();
      return;
    }
    if (destroyed || reconnectGaveUp) return;

    // The ICE half of "is the host still there?" — a value, not prose. Both
    // phases mean the media path stopped working, which is what the status poll
    // exists to explain.
    if (next.phase === "degraded" || next.phase === "failed") {
      void cfg.callbacks.onDisconnectSuspected();
    }

    // #128 / L1' — signalling is down but media is not. Re-attach in place.
    if (next.phase === "signaling-lost") {
      if (signalingStableTimer !== null) clearTimeout(signalingStableTimer);
      signalingStableTimer = null;
      if (mintInFlight) return;
      // A launch or rebuild that has not attached is bounded by its back-off and `E`.
      if (!episode.attaching) {
        if (signalingEpisodes >= MAX_SIGNALING_EPISODES) {
          abandonReconnect("Signalling kept dropping; this session can no longer be resumed");
          return;
        }
        signalingEpisodes += 1;
      }
      // Never downgrade: a pending re-seat outranks a new signalling outage.
      // And before media is up there is nothing to protect — a silent
      // re-attach sends no `restart_ice`, so no offer would ever arrive and
      // the launch would hang. Re-seat, which requests one on open.
      // A rebuild's own attach is retried on its peer connections instead: another
      // generation would be a second rebuild (amendment 111, C14b, C17c).
      if (reconnectIntent !== "reseat") {
        reconnectIntent = snapshot.pcConnected || episode.running ? "rebind" : "reseat";
      }
      startReconnect(episode.socketUnproven);
      return;
    }

    if (next.phase !== "failed") return;
    if (next.failureKind) {
      // The client's own failure (#1789, amendment 110 / 111 C15b; #1879) or the user's Cancel:
      // report it and end reconnection with no rebuild.
      cancelMintRetryWait();
      abandonReconnect(next.message, next.detail ?? next.message);
      return;
    }
    // The media path is gone — only a fresh peer connection fixes that, so this
    // upgrades any in-flight rebind.
    reconnectIntent = "reseat";
    if (mintInFlight) return;
    startReconnect(episode.launching);
  }

  function startReconnect(afterFailure = false): void {
    mintInFlight = true;
    const run = ++mintRun;
    void mintReplacementWithRetry(run, afterFailure).finally(() => {
      if (run === mintRun) mintInFlight = false;
    });
  }

  return {
    getSnapshot: () => snapshot,

    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },

    start() {
      if (started || destroyed) return;
      started = true;
      if (episode.finished) {
        // The recovery ended between the mint and this re-seat: nothing may attach.
        set({ recovery: episode.verdict, status: episode.verdict?.message ?? snapshot.status });
        return;
      }
      episode.owner = episodeOwner;

      // First decoded frame. `loadeddata` is the portable signal; rVFC fires on
      // the first presented frame and is preferred where it exists. Both are
      // one-shot, and `set` is a no-op after destroy (L5).
      // A retired connection keeps playing in the element until the replacement's track
      // arrives; its frames are not this generation's.
      const inherited = cfg.videoEl.srcObject;
      const onFirstFrame = () => {
        // Any frame will do, the retired connection's too: the element has a picture again.
        dropHeldPicture(cfg.heldEl);
        if (inherited && cfg.videoEl.srcObject === inherited) {
          rvfcHandle = video.requestVideoFrameCallback?.(onFirstFrame) ?? null;
          return;
        }
        const wasFirstFrame = snapshot.firstFrame;
        set({ firstFrame: true });
        if (!wasFirstFrame && cfg.signaling.replacement) {
          transport?.mediaPathFlowing();
        }
      };
      cfg.videoEl.addEventListener("loadeddata", onFirstFrame);
      const video = cfg.videoEl as HTMLVideoElement & {
        requestVideoFrameCallback?: (cb: () => void) => number;
        cancelVideoFrameCallback?: (handle: number) => void;
      };
      let rvfcHandle =
        typeof video.requestVideoFrameCallback === "function"
          ? video.requestVideoFrameCallback(onFirstFrame)
          : null;
      firstFrameCleanup = () => {
        cfg.videoEl.removeEventListener("loadeddata", onFirstFrame);
        // A pending rVFC is not cancelled by removing the listener; left armed it
        // keeps firing at a destroyed session's element.
        if (rvfcHandle !== null) video.cancelVideoFrameCallback?.(rvfcHandle);
      };

      const tr = deps.createTracer(cfg.sessionId, cfg.authToken);
      tr.start();
      tracer = tr;

      transport = deps.createTransport({
        url: cfg.signaling.url,
        token: cfg.signaling.token,
        initialPlayoutMs,
        requestOfferOnOpen: cfg.signaling.replacement,
        // A missing key means the same thing as an empty list: no ICE servers
        // configured, host candidates only (control-api.md #509).
        iceServers: cfg.signaling.iceServers ?? [],
        episode,

        onTrack: (stream) => {
          holdPicture(cfg.heldEl, cfg.videoEl);
          cfg.videoEl.srcObject = stream;
          // No Cast/AirPlay probing on a WebRTC-fed element.
          cfg.videoEl.disableRemotePlayback = true;
          void cfg.videoEl.play();
          // L2 — armed here, where videoReceiver is guaranteed set.
          if (!hasOverride && transport?.videoReceiver && !playout) {
            let prevPlayoutMs = initialPlayoutMs;
            const ctl = new PlayoutController({
              receiver: transport.videoReceiver,
              playout0Ms: initialPlayoutMs,
              onChange: (ms) => {
                const from = prevPlayoutMs;
                prevPlayoutMs = ms;
                tracer?.emitPlayoutChanged(from, ms, ms > from ? "degrade" : "recover");
              },
            });
            ctl.start();
            playout = ctl;
          }
        },

        onStatus: (msg) => {
          set({ status: msg });
          // The signaling relay closes with 4500 when the host goes offline,
          // which is worth a status poll. Sniffing prose is the only signal for
          // that one, because the close code reaches the runtime only as text.
          // The ICE arm used to live here too, comparing a literal
          // ("ICE failed — network issue") that session.ts has not emitted for
          // some time — dead code. ICE now reports through the recovery phase
          // instead, which is a value rather than prose.
          if (msg.includes("4500") || msg.includes("host offline")) {
            void cfg.callbacks.onDisconnectSuspected();
          }
        },

        onChannel: (ch) => {
          // The channel may ALREADY be open when ondatachannel fires — check
          // readyState before wiring onopen, or the event is silently missed.
          if (ch.readyState === "open") activateChannel(ch);
          else ch.onopen = () => activateChannel(ch);
          ch.onclose = () => onChannelGone();
        },

        onRecoveryState: handleRecovery,
      });

      transport.onSignalingOpen = () => set({ wsOpen: true });
      // #753: a game exit says `bye` seconds before media stalling would tell us.
      transport.onHostBye = () => {
        byeTimer ??= setTimeout(() => void sessionEnded(), BYE_CLOSE_WAIT_MS);
        void hostEnded();
      };
      transport.onHostGone = () => {
        if (byeTimer !== null) clearTimeout(byeTimer);
        void sessionEnded();
      };
      transport.onTakeoverRefused = (refusal) => set({ takeoverRefused: refusal });

      transport.onWebRtcStateChange = (kind, from, to) => {
        tracer?.emitWebRtcStateChanged(kind, from, to);
        // Latched: `connected` may be followed by `disconnected` while recovery
        // works, and the launch step must not un-happen.
        if (kind === "ice" && ICE_UP.includes(to)) set({ pcConnected: true });
        // #482: the launch screen needs the ICE state to tell "nobody picked
        // this session up" apart from "the host is running it and media cannot
        // reach you". This callback already exists for the tracer, so the state
        // costs nothing extra to surface.
        if (kind === "ice") set({ iceState: asTransportState(to) });
      };

      // #304: audio arrives on a separate PeerConnection. Attach it to a hidden
      // <audio> element so it plays without coupling the video PC's jitter
      // buffer — the whole point of the split.
      transport.onAudioTrack = (stream) => {
        audioCleanup?.(); // a renegotiated track replaces the old element, not stacks on it
        const audio = document.createElement("audio");
        audio.autoplay = true;
        audio.muted = audioHeld;
        audio.srcObject = stream;
        audio.style.display = "none";
        document.body.appendChild(audio);
        audioEl = audio;
        audioCleanup = () => {
          audio.srcObject = null;
          audio.remove();
          audioEl = null;
        };
      };
    },

    destroy() {
      if (destroyed) return;
      onChannelGone();
      destroyed = true; // after onChannelGone, so its snapshot reset publishes
      // #128 — wakes a pending backoff wait so mintReplacementWithRetry sees
      // `destroyed` and returns instead of leaving the timer armed.
      cancelMintRetryWait();
      if (byeTimer !== null) clearTimeout(byeTimer);
      // #128 — nothing may outlive destroy (L5), including the episode-count reset.
      if (signalingStableTimer !== null) {
        clearTimeout(signalingStableTimer);
        signalingStableTimer = null;
      }
      audioCleanup?.();
      audioCleanup = null;
      firstFrameCleanup?.();
      firstFrameCleanup = null;
      // After a handoff the next runtime's first frame drops it.
      if (!handoff) dropHeldPicture(cfg.heldEl);
      // L4 — a replacement rebuilds the browser transports while deliberately
      // leaving the host session and its app alive; an ordinary unmount says bye.
      transport?.close(!handoff);
      transport = null;
      if (episode.owner === episodeOwner) episode.owner = null;
      if (!handoff) episode.dispose();
    },

    holdAudio() {
      audioHeld = true;
      if (audioEl) audioEl.muted = true;
    },

    releaseAudio() {
      audioHeld = false;
      if (!audioEl) return;
      audioEl.muted = false;
      if (!audioEl.paused) return;
      // A blocked muted autoplay leaves the element paused; unmuting alone would stay silent.
      audioEl
        .play()
        ?.catch((err) => reportBestEffortFailure("silent-debug", "session: play audio at reveal", err));
    },

    engage: () => captureEngage?.() ?? null,
    release: () => captureRelease?.(),
    syncKeyboardLock: () => captureKbSync?.(),
    setMouse: (m) => {
      mouse = m;
      captureSetMouse?.(m);
    },
    setVirtualPad: (p) => captureSetVirtualPad?.(p),
    isCaptured: () => captured,

    cancelRecovery() {
      // A click can land after the recovery it was meant for: only a running one is cancelled.
      const phase = snapshot.recovery?.phase;
      if (phase !== "degraded" && phase !== "reconnecting") return;
      // The host ended the session and the page is still reading why: nothing is left to cancel.
      if (episode.finished) set({ recovery: SESSION_ENDED });
      else transport?.cancelRecovery();
    },
    hasMicSlot: () => transport?.hasMicSlot() ?? false,
    attachMicTrack: (track) => transport?.attachMicTrack(track) ?? Promise.resolve(),
    detachMicTrack: () => transport?.detachMicTrack() ?? Promise.resolve(),
    noteSessionEnded,

    registerTelemetry(fn) {
      telemetrySubs.add(fn);
      return () => {
        telemetrySubs.delete(fn);
      };
    },

    summary: () => sink.summary(),
  };
}
