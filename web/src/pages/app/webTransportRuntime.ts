// The session runtime for a WebTransport session (#1031, #1032, #1033): transport -> DecodeStage
// (or PyroWaveStage) -> presenter, with input capture on the transport's input paths, game audio
// through AudioOut and the microphone through MicOut, behind the same SessionRuntime surface the
// page drives for WebRTC.

import { getSession, mintTransportToken } from "../../api/library";
import { ApiError } from "../../api/client";
import type { WebTransportCoords } from "../../api/types";
import { setupCapture } from "../../input/capture";
import { NEUTRAL_MOUSE, type MouseSettings } from "../../input/mouseScale";
import type { BenchController } from "../../bench/benchController";
import { isBenchModeEnabled } from "../../bench/benchFlag";
import type { PostedCounters, TelemetrySnapshot } from "../../webrtc/telemetry";
import { TraceEventEmitter } from "../../webrtc/traceEvents";
import { AudioOut, type AudioOutDeps } from "../../webtransport/audioOut";
import { MicOut, type MicOutDeps } from "../../webtransport/micOut";
import { DecodeStage, type DecodeFailure, type DecodeStageOptions } from "../../webtransport/decodeStage";
import { fallbackCause, fallbackReason } from "../../webtransport/fallback";
import { Playout } from "../../webtransport/playout";
import { createWebGpuPresenter, type Presenter } from "../../webtransport/presenter";
import { WtTelemetry, type WtTelemetryOptions } from "../../webtransport/telemetry";
import { oldSharpenPreference } from "../../webtransport/transportSwitch";
import { PyroWaveStage, warmPyroWave, type PyroWaveStageOptions } from "../../pyrowave/stage";
import { TransportError, type MediaTransport, type TransportEnd } from "../../webtransport/transport";
import { webTransportInputSender } from "../../webtransport/inputSender";
import { PING_MS, WebTransportMedia } from "../../webtransport/webTransportMedia";
import { latenessWindow, REORDER_HISTORY_MS, type Lateness } from "../../webtransport/feedback";
import {
  IDLE_SNAPSHOT,
  type SessionRuntime,
  type SessionRuntimeCallbacks,
  type SessionRuntimeSnapshot,
} from "./sessionRuntime";
import { fallbackStreamRungs } from "./StreamResolutionControl";
import type { SessionSummaryAccumulator } from "./telemetrySink";

const CLOSE_ENDED = 4404;
const CLOSE_TAKEN_OVER = 4410;
const TELEMETRY_MS = 1_000;
/** Stats samples and the clock row are posted on WebRTC's cadence. */
const POST_MS = 5_000;
/** No video frame for this long on a visible tab ends the connection as lost. The compositor
 *  source yields a frame every interval, a still screen included (33 ms at 30 fps): 150 of them. */
export const MEDIA_SILENCE_MS = 5_000;
/** The longest a keyframe wait may last, however slow the path: a connection that never shows a
 *  picture must still end (#1426). */
export const KEY_WAIT_MAX_MS = 30_000;
/** Seconds the reordering rule must hold within the last REORDER_WINDOW_S (#1330, #1446: at 360p a frame
 *  is a datagram or two, so on a badly reordering link the damage comes every few seconds and a 5 s
 *  window fired late or never). */
export const REORDER_DAMAGE_S = 3;
export const REORDER_WINDOW_S = 10;
/** Reordering is severe when the 99th percentile of how late datagrams fill gaps is at least this
 *  (#1446). Lab pass 2: `delay 10ms 10ms` measured 17-19 ms, `delay 5ms 5ms` 9-10, so 15 leaves 5 ms margin. */
export const REORDER_SEVERE_MS = 15;
/** The mime form telemetry's negotiatedCodec uses, from the hello_ack's wire codec. */
const CODEC_MIME: Record<string, string> = { h264: "video/H264", h265: "video/H265", av1: "video/AV1", pyrowave: "video/pyrowave" };
/** The failure card's sentence for a failure that stops the view. Every other failure falls back
 *  to WebRTC (fallbackReason) and never reaches the card. */
export function transportFailureDetail(code: string): string {
  return code === "session_ended" ? "The session ended." : "The WebTransport connection failed.";
}

/**
 * Epoch ms of the display frame after the one the picture is drawn in (two rAFs after submit):
 * the counterpart of RVFC's expectedDisplayTime, so WebTransport bench g2g includes
 * present-to-display (#1791).
 */
export function nextDisplayEpochMs(
  raf: (cb: FrameRequestCallback) => number = (cb) => requestAnimationFrame(cb),
  timeOrigin: number = performance.timeOrigin,
): Promise<number> {
  return new Promise((resolve) => {
    raf(() => raf((t) => resolve(timeOrigin + t)));
  });
}

export interface WebTransportRuntimeDeps {
  createTransport(opts: {
    sessionId: string;
    coords: WebTransportCoords;
    mintToken(): Promise<WebTransportCoords>;
    pyrowave?: boolean;
  }): MediaTransport;
  createPresenter(canvas: HTMLCanvasElement, onFatal: (message: string) => void, opts?: { pyrowave?: boolean; oldSharpen?: boolean }): Promise<Presenter | null>;
  decoder?: Pick<DecodeStageOptions, "createDecoder" | "isConfigSupported">;
  audio?: AudioOutDeps;
  mic?: Partial<Omit<MicOutDeps, "send">>;
  /** Builds the PyroWave decoder's pipelines on the presenter's device; false: do not offer it. */
  warmPyroWave(device: GPUDevice): Promise<boolean>;
  loadPyroWave?: PyroWaveStageOptions["load"];
  setupCapture: typeof setupCapture;
  /** Test seams of the telemetry (its fetch and clocks). */
  telemetry?: Partial<WtTelemetryOptions>;
  createTracer(sessionId: string, authToken: string): Pick<TraceEventEmitter, "start" | "stop" | "emitBenchWindow">;
  loadBench(): Promise<{ BenchController: typeof BenchController }>;
  isBenchModeEnabled(): boolean;
}

export interface WebTransportRuntimeConfig {
  sessionId: string;
  authToken: string;
  coords: WebTransportCoords;
  canvas: HTMLCanvasElement;
  /** The launched tier's fps, for client health's per-frame budget; absent: unknown. */
  tierFps?: number;
  /** The launched stream's height in pixels, for the reorder collapse check; falls back to the first video config. */
  launchHeight?: number;
  /** The session's external resolution ladder (`session.stream.rungs`, descending `[w, h]` pairs
   *  starting at launch), or a getter reading the latest server-polled list (#1446). */
  streamRungs?: ReadonlyArray<readonly [number, number]> | (() => ReadonlyArray<readonly [number, number]>);
  /** The page view's posted cumulative counters; a WebRTC fallback continues them. */
  counters?: PostedCounters;
  /** The session wants PyroWave (`session.pyrowave.wanted`): offer it in `hello` if this browser can decode it. */
  pyrowave?: boolean;
  callbacks: Pick<SessionRuntimeCallbacks, "onDisconnectSuspected" | "onSessionTakenOver"> &
    Partial<Pick<SessionRuntimeCallbacks, "onSummonOverlay" | "onKeyboardLockRefused" | "onNonStandardGamepad" | "onCodecSwitched">> & {
    /** Terminal and not a fallback: the session ended or WebTransport cannot be used. `detail` is
     *  human copy for the failure card. */
    onTransportFailed(detail: string): void;
    /** WebTransport has been closed and the page should carry on over WebRTC.
     *  `reason` is the `transport.fallback` reason (control-api.md §Transport fallback); `cause`
     *  is the error's own text, for the HUD only (never sent anywhere). */
    onFallback(reason: string, cause: string): void;
  };
  deps?: Partial<WebTransportRuntimeDeps>;
}

const productionDeps: WebTransportRuntimeDeps = {
  createTransport: (o) => new WebTransportMedia(o),
  createPresenter: createWebGpuPresenter,
  createTracer: (sessionId, authToken) => new TraceEventEmitter(sessionId, authToken),
  loadBench: () => import("../../bench/benchController"),
  isBenchModeEnabled,
  warmPyroWave: (device) => warmPyroWave(device),
  setupCapture,
};

export function createWebTransportRuntime(cfg: WebTransportRuntimeConfig): SessionRuntime {
  const deps: WebTransportRuntimeDeps = { ...productionDeps, ...cfg.deps };
  let snapshot: SessionRuntimeSnapshot = {
    ...IDLE_SNAPSHOT,
    status: "connecting over WebTransport…",
  };
  const listeners = new Set<() => void>();
  const telemetrySubs = new Set<(snap: TelemetrySnapshot) => void>();
  let destroyed = false;
  let started = false;
  /** One media reconnect before fallback; connectivity retries leave it unspent. */
  let reconnected = false;
  let stableVideoSince: number | null = null;
  // Thirty seconds of arriving video separates a recovered stream from repeated quick failures.
  const MEDIA_RETRY_RESET_MS = 30_000;
  function noteVideo(keyframe: boolean): void {
    const now = performance.now();
    // The count for "arriving but never shown" starts at the first keyframe: until then nothing can be decoded.
    if (presentRefAt === null && keyframe) presentRefAt = now;
    if (stableVideoSince === null || lastVideoAt === null || now - lastVideoAt > MEDIA_SILENCE_MS) stableVideoSince = now;
    lastVideoAt = now;
    if (now - stableVideoSince >= MEDIA_RETRY_RESET_MS) reconnected = false;
  }
  let recovering = false;
  /** Our own 4400 for a dead datagram reader (#1403): its reason is the cause of a later stream_lost. */
  let lostCause: string | undefined;
  /** The step-down reasons the player was told: a resync's `hello_ack` repeats the session's
   *  record, and the notice is shown at most once per session (#1430). */
  const announcedSwitches = new Set<string>();
  let recoveryDeadline: ReturnType<typeof setTimeout> | null = null;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;
  let wakeRetry: (() => void) | null = null;
  /** Set by the first terminal failure; nothing runs after it. */
  let failed = false;
  let transport: MediaTransport | null = null;
  let presenter: Presenter | null = null;
  let stage: DecodeStage | null = null;
  let playout: Playout | null = null;
  let pyroStage: PyroWaveStage | null = null;
  /** Whether `hello` offers PyroWave; decided once, so a reconnect offers the same. */
  let pyroOffer = false;
  let timer: ReturnType<typeof setInterval> | null = null;
  let capture: ReturnType<typeof setupCapture> | null = null;
  let inputSender: ReturnType<typeof webTransportInputSender> | null = null;
  let captured = false;
  let mouse: MouseSettings = NEUTRAL_MOUSE;
  const telemetry = new WtTelemetry({ sessionId: cfg.sessionId, authToken: cfg.authToken, profileFps: cfg.tierFps, counters: cfg.counters, getCaptureMetrics: () => capture?.getMetrics() ?? null, ...deps.telemetry });
  let postTimer: ReturnType<typeof setInterval> | null = null;
  // The trace is HTTP, not the transport's: bench windows are posted through it as on WebRTC.
  const tracer = deps.createTracer(cfg.sessionId, cfg.authToken);
  let bench: BenchController | null = null;
  /** The decoded frame the bench marker reader reads, for the length of one `onFrame`. */
  let benchFrame: VideoFrame | null = null;
  let benchFaulted = false;
  let audioOut: AudioOut | null = null;
  /** The current AudioOut's dropout totals already given to telemetry; a new AudioOut counts from 0. */
  let audioSeen = { samples: 0, events: 0, underruns: 0 };
  /** The sound starts muted (webrtc/sessionRuntime holdAudio): nothing the app plays before the reveal is heard. */
  let audioHeld = true;
  let micSlot = false;
  let mic: MicOut | null = null;
  const startedAt = performance.now();
  /** When video last arrived; null until the stream has started. */
  let lastVideoAt: number | null = null;
  /** When a picture was last shown, or (before the first one) when the first keyframe arrived, or the
   *  tab last became visible; null until a keyframe has. A hidden tab shows nothing, so this is only
   *  judged while visible. */
  let presentRefAt: number | null = null;
  /** Times the no-picture check has tripped on this session. */
  let noPictureTrips = 0;
  /** When this connection began waiting for a keyframe with video arriving; null while it is not. */
  let keyWaitSince: number | null = null;
  /** When a video datagram last arrived on this connection, whether or not its frame completed. */
  let lastDatagramAt: number | null = null;
  /** When this connection opened; the clock for a connection that has carried no video datagram
   *  yet, which no other check watches, so a silent first connection would never end (#1436). */
  let openedAt: number | null = null;
  /** This connection's latest pong: when it came and its round trip; null until one has. */
  let pong: { at: number; rttMs: number } | null = null;
  /** When this connection first showed a picture; null until it has. */
  let shownAt: number | null = null;
  /** Per-window keyframe requests, picture height tracking for the collapse leg, and damaged
   *  windows within the last REORDER_WINDOW_S (all keyed by the shared monotonic one-second
   *  window boundary `latenessWindow`). */
  const keyAsksByWindow = new Map<number, number>();
  let launchWidth: number | null = null;
  let launchHeight: number | null = cfg.launchHeight && cfg.launchHeight > 0 ? cfg.launchHeight : null;
  let lastHeight: number | null = null;
  const heightChanges: { win: number; height: number }[] = [];
  const pictureShrankWindows = new Set<number>();
  let reorderDamage: { win: number; note: string }[] = [];
  /** Last monotonic one-second window judged by the reorder rule; null before the first on this connection. */
  let lastReorderWindow: number | null = null;
  /** Monotonic one-second window index where reordering was last seen severe; null since one was not. */
  let severeWindow: number | null = null;
  /** When the last tick ran; null until ticking starts (connecting is not a stall). */
  let lastTickAt: number | null = null;

  const fpsSeries: number[] = [];
  const latencySeries: number[] = [];

  const set = (patch: Partial<SessionRuntimeSnapshot>) => {
    if (destroyed) return;
    snapshot = { ...snapshot, ...patch };
    for (const fn of listeners) fn();
  };

  /** The last transport's close: a fallback waits for it, also when a reconnect closed it. */
  let closing: Promise<void> | void = undefined;

  const stop = () => {
    if (recoveryDeadline !== null) clearTimeout(recoveryDeadline);
    recoveryDeadline = null;
    wakeRetry?.();
    if (timer !== null) clearInterval(timer);
    timer = null;
    if (postTimer !== null) clearInterval(postTimer);
    postTimer = null;
    // Bench stops first: its last window reads the clock offset and goes out through the tracer.
    bench?.stop();
    bench = null;
    tracer.stop();
    // The last windows, and the clock row a short session has not posted yet.
    void telemetry.flush();
    document.removeEventListener("visibilitychange", onVisible);
    teardownInput();
    mic?.stop();
    harvestAudio();
    audioOut?.close();
    closing = transport?.close() ?? closing;
    stage?.close();
    playout?.close();
    pyroStage?.close();
    presenter?.destroy();
    return closing;
  };

  // A failure the contract falls back on hands the session to WebRTC; the rest end this view.
  const fail = (code: string, terminal = false, message?: string, err?: unknown) => {
    if (failed || destroyed) return;
    failed = true;
    const closed = stop();
    const reason = terminal ? null : fallbackReason(code);
    if (reason) {
      const cause = fallbackCause(code, err);
      console.warn("webtransport: falling back to WebRTC:", cause);
      // WebRTC's own input path takes over; nothing is left capturing for this connection.
      set({ status: "falling back to WebRTC…", channelOpen: false, inputCaptured: false, pointerLocked: false });
      // Close first (control-api.md §Transport fallback): the page opens WebRTC only once the
      // WebTransport session has been told to close, which close() bounds to a short wait.
      void Promise.resolve(closed).then(() => {
        if (!destroyed) cfg.callbacks.onFallback(reason, cause);
      });
      return;
    }
    const detail = message ?? transportFailureDetail(code);
    // Before the reveal the loader shows the page's failure card; after it, `recovery`
    // `failed` puts the reason on the session's existing recovery banner.
    set({ status: detail, channelOpen: false, inputCaptured: false, pointerLocked: false, recovery: { phase: "failed", attempt: 0, maxAttempts: 0, message: detail } });
    cfg.callbacks.onTransportFailed(detail);
  };

  // A hidden tab's decoder falls behind; one keyframe when it shows again resyncs it.
  function onVisible(): void {
    if (document.visibilityState !== "visible") return;
    // A tab back from hidden gets the whole bound again.
    if (lastVideoAt !== null) lastVideoAt = performance.now();
    if (presentRefAt !== null) presentRefAt = performance.now();
    keyWaitSince = null;
    openedAt = performance.now();
    stableVideoSince = null;
    telemetry.breakCadence();
    playout?.reset();
    transport?.requestKeyframe("loss");
  }

  /** Gives telemetry the dropouts the current player counted since the last call, once it is measuring. */
  const harvestAudio = () => {
    const audio = audioOut?.stats();
    if (audio?.measured) {
      telemetry.addAudioDropouts(audio.concealedSamples - audioSeen.samples, audio.concealmentEvents - audioSeen.events);
      // Silence runs are cumulative per player, and a player that has not played audio has none.
      if (audio.buffer) telemetry.addAudioUnderruns(audio.buffer.underruns - audioSeen.underruns);
      audioSeen = {
        samples: audio.concealedSamples,
        events: audio.concealmentEvents,
        underruns: audio.buffer?.underruns ?? audioSeen.underruns,
      };
    }
    telemetry.setAudioBuffer(audio?.buffer?.minMs ?? null, audio?.buffer?.targetMs ?? null);
    telemetry.setAudioArrivalP99(audio?.arrivalP99Ms ?? null);
    return audio;
  };

  const tick = () => {
    // A late tick is a stalled page, not a silent connection: its datagrams are still queued.
    // Only the stall itself is excused, or a page whose ticks always run late would never fire.
    const now = performance.now();
    if (lastTickAt !== null && now - lastTickAt > 2 * TELEMETRY_MS) {
      const stall = now - lastTickAt - TELEMETRY_MS;
      if (lastVideoAt !== null) lastVideoAt = Math.min(now, lastVideoAt + stall);
      if (presentRefAt !== null) presentRefAt = Math.min(now, presentRefAt + stall);
      if (keyWaitSince !== null) keyWaitSince = Math.min(now, keyWaitSince + stall);
      if (openedAt !== null) openedAt = Math.min(now, openedAt + stall);
      if (pong) pong.at = Math.min(now, pong.at + stall);
      stableVideoSince = null;
    }
    lastTickAt = now;
    // A keyframe wait may last 5 s plus four of the path's round trips (the request up, the keyframe
    // behind the queue, a resend), at most KEY_WAIT_MAX_MS, counted from when it began: a fragment
    // arriving does not restart it, a completed keyframe ends it. A slow link after a size step
    // needs that long (5–6 s round trips at 1 Mbit/s, #1330 D7); a fast one still ends at about
    // 5 s. The round trip is the latest pong's, or the age of an overdue one (pings go every
    // second); before the first pong the path is unknown and the wait is the plain 5 s.
    const pathMs = pong ? Math.max(pong.rttMs, now - pong.at - PING_MS) : 0;
    const keyWaitMs = Math.min(KEY_WAIT_MAX_MS, MEDIA_SILENCE_MS + 4 * pathMs);
    const arriving = lastDatagramAt !== null && now - lastDatagramAt <= MEDIA_SILENCE_MS;
    // How long no video — or, with video arriving, no picture — may go on: the keyframe wait's
    // path-scaled bound while frames still arrive, the plain 5 s otherwise. On a slow link the
    // picture trails the frames that arrived by many seconds, and a fixed 5 s ended the view
    // before the keyframe wait's own bound was spent (#1445).
    const silenceMs = arriving ? keyWaitMs : MEDIA_SILENCE_MS;
    const keyWaitEnd = (t: MediaTransport, reason: string, waitedMs: number) => {
      onEnd(t, { code: null, reason });
      lostCause = `keyframe_wait: none for ${(waitedMs / 1000).toFixed(1)} s, round trip ${Math.round(pathMs)} ms, limit ${(keyWaitMs / 1000).toFixed(1)} s`;
      console.warn("webtransport:", lostCause);
    };
    // A connection that is up and carries no media never ends by itself. With nothing arriving
    // that is 5 s; frames that stop while their datagrams still arrive are a keyframe wait (after
    // a lost frame the assembler releases nothing until a keyframe completes).
    if (
      transport &&
      snapshot.channelOpen &&
      lastVideoAt !== null &&
      document.visibilityState === "visible" &&
      now - lastVideoAt > silenceMs
    ) {
      if (arriving) keyWaitEnd(transport, "media_silent", now - lastVideoAt);
      else onEnd(transport, { code: null, reason: "media_silent" });
      if (failed) return;
    }
    // A connection that has carried no video datagram at all ends on no check above: each of them
    // starts from video arriving. Bound it from when it opened, as a silent stream is. A hidden tab
    // shows nothing, so it is not judged there.
    if (
      transport &&
      snapshot.channelOpen &&
      lastDatagramAt === null &&
      openedAt !== null &&
      document.visibilityState === "visible" &&
      now - openedAt > MEDIA_SILENCE_MS
    ) {
      onEnd(transport, { code: null, reason: "media_silent" });
      if (failed) return;
    }
    // No picture can come while a keyframe is awaited, by the decode stage or on a connection none has
    // reached yet. A wait begun with video arriving that outlasts the limit is a path that loses
    // keyframes: the stream is lost, whether or not this connection ever showed a picture (#1426).
    // Arrivals stopping do not end the wait, so datagrams in clumps cannot restart it.
    const awaitingKey = presentRefAt === null || !!stage?.needsKey();
    keyWaitSince = awaitingKey ? (keyWaitSince ?? (arriving ? now : null)) : null;
    if (
      transport &&
      snapshot.channelOpen &&
      keyWaitSince !== null &&
      document.visibilityState === "visible" &&
      now - keyWaitSince > keyWaitMs
    ) {
      keyWaitEnd(transport, "keyframe_lost", now - keyWaitSince);
      if (failed) return;
    }
    // Video keeps arriving but no picture has been shown: a decoder or presenter that takes the
    // data and never outputs. (Video not arriving at all is the check above.)
    // Time spent waiting for a keyframe, or with no frame to decode (the assembler holds them all
    // until one completes), is not a decoder showing nothing: it counts from the keyframe.
    if (presentRefAt !== null && (awaitingKey || (lastVideoAt !== null && now - lastVideoAt > 2 * TELEMETRY_MS))) presentRefAt = now;
    if (
      transport &&
      snapshot.channelOpen &&
      presentRefAt !== null &&
      document.visibilityState === "visible" &&
      now - presentRefAt > silenceMs
    ) {
      // The cause names the check that fired and the bound it used, so a fallback that follows it
      // says which check ended the view (#1445).
      const waitedMs = now - presentRefAt;
      const cause = `no_picture: no picture shown for ${(waitedMs / 1000).toFixed(1)} s, round trip ${Math.round(pathMs)} ms, limit ${(silenceMs / 1000).toFixed(1)} s`;
      // The first trip gets the one media reconnect media_silent gets; a second one is a decoder that cannot show.
      if (noPictureTrips++ === 0 && !reconnected) {
        onEnd(transport, { code: null, reason: "no_picture" });
        if (failed) return;
        // A reconnect that cannot be made reports `stream_lost`, whose cause is this one.
        lostCause = cause;
        console.warn("webtransport:", lostCause);
      } else {
        fail("decode_error", false, undefined, cause);
        return;
      }
    }
    const audio = harvestAudio();
    telemetry.setPlayout(playout?.cushion() ?? 0, playout?.arrivalJitterMs() ?? null);
    const snap = telemetry.tick();
    presenter?.clientHealth?.(snap.clientHealth);
    if (audio?.avOffsetMs != null) {
      // Read by the bench and the hardware pass: how much later than its video the sound is heard.
      cfg.canvas.dataset.avOffsetMs = audio.avOffsetMs.toFixed(1);
      cfg.canvas.dataset.audioUnderrunMs = audio.underrunMs.toFixed(0);
    }
    if (snap.pyrowavePendingDrops !== undefined) {
      cfg.canvas.dataset.pyrowavePendingDrops = String(snap.pyrowavePendingDrops);
    }
    if (snap.pyrowaveDecodeDrops !== undefined) {
      cfg.canvas.dataset.pyrowaveDecodeDrops = String(snap.pyrowaveDecodeDrops);
    }
    fpsSeries.push(snap.fps);
    if (snap.g2gMs != null) latencySeries.push(snap.g2gMs);
    for (const fn of telemetrySubs) fn(snap);
  };

  /** A takeover is the page's own verdict, not a transport failure. */
  const takenOver = () => {
    if (failed || destroyed) return;
    failed = true;
    stop();
    set({ status: "taken over", channelOpen: false, inputCaptured: false, pointerLocked: false });
    cfg.callbacks.onSessionTakenOver();
  };

  async function run(): Promise<void> {
    let p: Presenter | null;
    try {
      p = await deps.createPresenter(
        cfg.canvas,
        (message) => {
          console.warn("presenter:", message);
          fail("gpu_failed", false, undefined, message);
        },
        { pyrowave: cfg.pyrowave === true, oldSharpen: oldSharpenPreference() },
      );
    } catch (err) {
      // requestAdapter, requestDevice or configure refused.
      console.warn("presenter:", err);
      fail("gpu_failed", false, undefined, err);
      return;
    }
    // Destroyed, or the device failed while the presenter was being made: no transport then.
    if (destroyed || failed) {
      p?.destroy();
      return;
    }
    if (!p) {
      fail("no_webgpu");
      return;
    }
    presenter = p;
    const device = p.device;
    pyroOffer =
      cfg.pyrowave === true && device !== undefined && p.presentTexture !== undefined && (await deps.warmPyroWave(device));
    if (destroyed || failed) return;
    const presented = (captureUs: number) => {
      audioOut?.noteVideo(captureUs);
      presentRefAt = performance.now();
      shownAt ??= presentRefAt;
      telemetry.presented(captureUs);
      if (!snapshot.firstFrame) set({ firstFrame: true, status: "streaming over WebTransport" });
    };
    if (pyroOffer && device) {
      let pyroDecodeDropsSeen = 0;
      pyroStage = new PyroWaveStage({
        device,
        present: (texture) => {
          if (!p.presentTexture?.(texture)) return false;
          bench?.onTexture(device, texture);
          return true;
        },
        onPresented: (captureUs) => presented(captureUs),
        onInFlightDrop: (total) => {
          telemetry.addPyroWaveDecodeDrops(total - pyroDecodeDropsSeen);
          pyroDecodeDropsSeen = total;
        },
        fallback: (reason) => transport?.codecFallback(reason),
        load: deps.loadPyroWave,
      });
    }
    const pl = new Playout({
      show: (frame, captureUs) => {
        readBench(frame);
        if (p.present(frame)) presented(captureUs);
      },
    });
    playout = pl;
    const s = new DecodeStage({
      ...deps.decoder,
      onFrame: (frame) => {
        const captureUs = frame.timestamp;
        const wPx = frame.displayWidth;
        const h = frame.displayHeight;
        if (wPx > 0) launchWidth ??= wPx;
        if (h > 0) {
          const w = latenessWindow(performance.now());
          launchHeight ??= h;
          if (lastHeight !== null && h < lastHeight) pictureShrankWindows.add(w);
          if (h !== lastHeight) {
            lastHeight = h;
            const tail = heightChanges.at(-1);
            if (tail && tail.win === w) tail.height = h;
            else heightChanges.push({ win: w, height: h });
          }
        }
        telemetry.decodeOut(captureUs);
        pl.push(frame, captureUs);
      },
      requestKeyframe: (reason) => transport?.requestKeyframe(reason),
      onFatal: (reason: DecodeFailure) => fail(reason),
      onDecodeError: (total) => telemetry.setDecodeErrors(total),
    });
    stage = s;
    await connectTransport(cfg.coords, false);
  }

  function heightForWindow(win: number): number | null {
    let h: number | null = null;
    for (const c of heightChanges) {
      if (c.win <= win) h = c.height;
      else break;
    }
    return h;
  }

  function pruneHeights(win: number): void {
    let keep = -1;
    for (let i = 0; i < heightChanges.length; i++) {
      if (heightChanges[i].win <= win) keep = i;
      else break;
    }
    if (keep > 0) heightChanges.splice(0, keep);
  }

  /** Height of the ladder rung two distinct steps below launch (e.g. 720p for 1080p, 1080p for
   *  2160p), read from `cfg.streamRungs` (`session.stream.rungs` via `SessionPage`) or, before the
   *  first poll / in unit tests, `fallbackStreamRungs` (`StreamResolutionControl.tsx`). Null when
   *  the ladder has fewer than two rungs below launch. */
  function collapseHeight(): number | null {
    const provided = typeof cfg.streamRungs === "function" ? cfg.streamRungs() : cfg.streamRungs;
    const rungs =
      provided && provided.length > 0
        ? provided
        : launchWidth !== null && launchHeight !== null
          ? fallbackStreamRungs({ w: launchWidth, h: launchHeight })
          : [];
    if (rungs.length === 0) return null;
    const launchH = launchHeight ?? rungs[0][1];
    const start = rungs.findIndex(([, rh]) => rh <= launchH);
    if (start < 0) return null;
    let steps = 0;
    let prevH = launchH;
    for (let i = start; i < rungs.length; i++) {
      const rh = rungs[i][1];
      if (rh < prevH) {
        steps += 1;
        prevH = rh;
        if (steps >= 2) return rh;
      }
    }
    return null;
  }

  /** #1330, #1446, #1759: Leave WebTransport when reordering damages the picture, not when
   *  lateness is measured on an intact one. Chrome discards the datagrams a reordering path
   *  delivers late, so there packets are lost for good. The view leaves WebTransport, without the
   *  reconnect (the same path loses the same way), when REORDER_DAMAGE_S damaged seconds accumulate
   *  within REORDER_WINDOW_S monotonic one-second windows. A window counts only when reordering is
   *  judged severe AND carries direct damage evidence:
   *  - Keyframe leg: reordering is severe (this window's uncapped p99 lateness >= REORDER_SEVERE_MS,
   *    or the last verdict from enough fills was severe and is within REORDER_WINDOW_S windows when
   *    this window has too few fills to judge) AND damage evidence = a keyframe was requested in
   *    that window (`asks > 0`: a frame was given up as incomplete/late).
   *  - Collapse leg: THIS window has current severe reorder evidence (p99 >= REORDER_SEVERE_MS; a
   *    null p99 from clean in-order delivery never carries forward a prior severe verdict), the
   *    decoded picture shrank in that window or sits at least two ladder rungs below the launch
   *    rung (720p at a 1080p launch, 1080p at a 2160p launch), AND damage evidence = at least one
   *    counted media datagram's `pkt_seq` gap expired past MAX_REORDER_MS (150 ms) without arriving
   *    in that window (`expired > 0`: Chrome discarded late datagrams rather than a rate cap merely
   *    stretching lateness on an intact stream).
   *  Every late-fill sample, expired datagram, keyframe ask, and shrink belongs to a single
   *  monotonic one-second window (`latenessWindow`), and each window votes at most once. Not before
   *  this connection has shown a picture for MEDIA_SILENCE_MS, nor in a hidden tab. */
  function judgeReordering(late: Lateness, nowMs?: number): void {
    const now = nowMs ?? performance.now();
    const win = late.window ?? latenessWindow(now);
    // Monotonic one-second window boundary: each window is judged and votes at most once (#1446).
    if (lastReorderWindow !== null && win <= lastReorderWindow) return;
    lastReorderWindow = win;
    const asks = keyAsksByWindow.get(win) ?? 0;
    const shrank = pictureShrankWindows.has(win);
    for (const k of keyAsksByWindow.keys()) if (k <= win) keyAsksByWindow.delete(k);
    for (const k of pictureShrankWindows) if (k <= win) pictureShrankWindows.delete(k);
    const height = heightForWindow(win);
    pruneHeights(win);
    const currentSevere = late.p99Ms !== null && late.p99Ms >= REORDER_SEVERE_MS;
    if (late.p99Ms !== null) severeWindow = currentSevere ? win : null;
    const severe = severeWindow !== null && win - severeWindow < REORDER_WINDOW_S;
    const expired = late.expired ?? 0;
    const collapseH = collapseHeight();
    const collapsed = shrank || (height !== null && collapseH !== null && height <= collapseH);
    const collapseVote = currentSevere && collapsed && expired > 0;
    const winEnd = late.window !== undefined ? (win + 1) * REORDER_HISTORY_MS : now;
    const counts =
      shownAt !== null &&
      winEnd - shownAt >= MEDIA_SILENCE_MS &&
      document.visibilityState === "visible" &&
      ((severe && asks > 0) || collapseVote);
    // Votes expire against the latest closed window, not the still-open one or a replayed older
    // window, keeping exactly the REORDER_WINDOW_S completed windows [closedThrough - 9, closedThrough].
    const closedThrough = latenessWindow(now) - 1;
    const cutoff = Math.max(win, closedThrough) - REORDER_WINDOW_S;
    reorderDamage = reorderDamage.filter((d) => d.win > cutoff);
    if (counts && win > cutoff) {
      const p99 = late.p99Ms === null ? "?" : `${late.p99Ms}`;
      const detail = `${asks} kf${collapseVote && height !== null ? ` ${height}p ${expired} lost` : ""}`;
      reorderDamage.push({ win, note: `${late.samples} late p99 ${p99} ms ${detail}` });
    }
    // The per-second numbers go into the cause, which fail() logs once.
    if (reorderDamage.length >= REORDER_DAMAGE_S) {
      fail("stream_lost", false, undefined, `reorder: ${reorderDamage.map((d) => d.note).join(", ")}`);
    }
  }

  /** ?bench=1 only: the marker is read off the frame about to be presented, at its own size, before
   *  the presenter takes (and closes) it. A fault in the instrument must not cost the frame. */
  function readBench(frame: VideoFrame): void {
    if (!bench) return;
    benchFrame = frame;
    try {
      bench.onFrame();
    } catch (err) {
      // Once: a persistent fault would otherwise log every frame.
      if (!benchFaulted) console.warn("bench:", err);
      benchFaulted = true;
    } finally {
      benchFrame = null;
    }
  }

  /** Opens a transport with `coords` and returns once it is up, or the view has failed.
   *  A `reconnecting` failure is rethrown so the recovery loop can check connectivity. */
  async function connectTransport(coords: WebTransportCoords, reconnecting: boolean): Promise<void> {
    // A mint that was in flight when the view ended must not open a connection.
    if (destroyed || failed) return;
    const t = deps.createTransport({ sessionId: cfg.sessionId, coords, mintToken: mintCoords, pyrowave: pyroOffer });
    transport = t;
    if (reconnecting) {
      telemetry.breakCadence();
      playout?.reset();
    }
    let lostOnThisConnection = 0;
    let pyroPendingDropsOnThisConnection = 0;
    // Amendment 85: the fragments FEC rebuilt on THIS connection, so a reconnect sums instead
    // of replacing the page's total (as `lostOnThisConnection` does for packets_lost).
    let repairedOnThisConnection = 0;
    try {
      await t.connect({
        streams: (streams) => {
          micSlot = streams.mic !== null;
          // A reconnect's streams replace the previous connection's player: its dropouts so far are kept.
          harvestAudio();
          audioOut?.close();
          audioOut = null;
          audioSeen = { samples: 0, events: 0, underruns: 0 };
          if (!streams.audio || failed || destroyed) return;
          const out = (audioOut = new AudioOut(deps.audio));
          if (!audioHeld) out.release();
          // Audio must never end the session: a failure to start leaves the stream silent.
          void out.start(streams.audio).catch((err: unknown) => console.warn("audio:", err));
        },
        audio: (packet) => audioOut?.packet(packet),
        config: (c) => {
          if (destroyed || failed || t !== transport) return;
          telemetry.setCodec(CODEC_MIME[c.codec] ?? c.codec);
          // Amendment 85: the FEC keys are posted only while this connection is sent repairs.
          telemetry.setFec(typeof c.fec === "string");
          if (c.switchReason) console.info(`WebTransport codec ${c.codec}: ${c.switchReason}`);
          // A resync's hello_ack repeats the step-down the session already recorded, and the player
          // is told once per reason rather than once per connect (#1430).
          if (c.switchReason && c.codec !== "pyrowave" && !announcedSwitches.has(c.switchReason)) {
            announcedSwitches.add(c.switchReason);
            cfg.callbacks.onCodecSwitched?.(c.codec, c.switchReason);
          }
          // capture.ts scales the mouse by the stream size, which a canvas does not know.
          cfg.canvas.dataset.streamW = String(c.width);
          cfg.canvas.dataset.streamH = String(c.height);
          if (c.width > 0) launchWidth ??= c.width;
          if (c.height > 0) launchHeight ??= c.height;
          presenter?.setFps?.(c.fps);
          if (c.codec !== "pyrowave") {
            pyroStage?.leave();
            playout?.setFps(c.fps);
            stage?.config(c);
          } else if (pyroStage) {
            pyroStage.config(c);
            // The standard decoder no longer draws the picture: its keyframe wait is not this
            // connection's, and must not end it as a lost stream (#1436).
            stage?.leave();
          } else {
            // Never offered, so never expected: say so, and the agent sends the standard codec.
            t.codecFallback("decode_error");
          }
        },
        videoDatagram: () => {
          if (t === transport) lastDatagramAt = performance.now();
        },
        unit: (u) => {
          if (destroyed || failed || t !== transport) return;
          noteVideo(u.keyframe);
          telemetry.bytes(u.data.length);
          telemetry.decodeIn(u.captureUs);
          stage?.unit(u);
        },
        pyrowave: (f) => {
          if (destroyed || failed || t !== transport) return;
          noteVideo(true); // every PyroWave frame is intra
          for (const b of f.packets) telemetry.bytes(b.byteLength);
          pyroStage?.frame(f);
        },
        decoded: () => stage?.decoded ?? null,
        keyframeRequested: () => {
          telemetry.keyframeRequested();
          if (t === transport) {
            const w = latenessWindow(performance.now());
            keyAsksByWindow.set(w, (keyAsksByWindow.get(w) ?? 0) + 1);
          }
        },
        second: (late, now) => {
          if (t === transport) {
            telemetry.reorderLateness(late);
            judgeReordering(late, now);
          }
        },
        lost: (fragments) => {
          // The count is this connection's own, from 0: a reconnect's must add, not replace.
          if (t === transport) telemetry.addLost(fragments - lostOnThisConnection);
          lostOnThisConnection = fragments;
        },
        pyrowavePendingDrops: (frames) => {
          if (t === transport) telemetry.addPyroWavePendingDrops(frames - pyroPendingDropsOnThisConnection);
          pyroPendingDropsOnThisConnection = frames;
        },
        repaired: (fragments) => {
          // Same rule for the FEC repairs: this connection's own count, added to the page's.
          if (t === transport) telemetry.addRepaired(fragments - repairedOnThisConnection);
          repairedOnThisConnection = fragments;
        },
        rtt: (ms, agentWallMs) => {
          if (t !== transport) return;
          telemetry.pong(ms, agentWallMs);
          pong = { at: performance.now(), rttMs: ms };
        },
        end: (e) => onEnd(t, e),
      });
    } catch (err) {
      if (destroyed || failed) return;
      if (reconnecting) throw err;
      const code = err instanceof TransportError ? err.code : "internal";
      if (code === "taken_over") {
        takenOver();
      } else if (code !== "closed") {
        if (code === "session_ended") cfg.callbacks.onDisconnectSuspected();
        fail(code, false, undefined, err);
      }
      return;
    }
    if (destroyed || failed || t !== transport) return;
    // hello_ack: the control stream is up, and it is what carries input on this transport.
    set({ wsOpen: true, pcConnected: true, channelOpen: true, iceState: "connected" });
    // A reconnect's connection gets the whole bound to deliver its first frame.
    if (lastVideoAt !== null) lastVideoAt = performance.now();
    presentRefAt = null; // a new connection counts from its own first keyframe
    keyWaitSince = null;
    lastDatagramAt = null;
    openedAt = performance.now();
    pong = null;
    shownAt = null;
    keyAsksByWindow.clear();
    lastHeight = null;
    heightChanges.length = 0;
    pictureShrankWindows.clear();
    reorderDamage = [];
    lastReorderWindow = null;
    severeWindow = null;
    startInput(t);
    if (timer === null) {
      telemetry.startWindow();
      lastTickAt = performance.now();
      timer = setInterval(tick, TELEMETRY_MS);
      postTimer = setInterval(() => void telemetry.flush(), POST_MS);
      tracer.start();
      startBench();
      document.addEventListener("visibilitychange", onVisible);
    }
  }

  /** `?bench=1` only: it reads pixels back every frame, so an ordinary session never loads it. */
  function startBench(): void {
    if (!deps.isBenchModeEnabled() || bench !== null) return;
    void deps
      .loadBench()
      .then(({ BenchController: Ctor }) => {
        if (destroyed || failed || bench !== null) return;
        // Every other bench.window counter is per-window, so diff the running totals per window.
        let lastBenchDrops = { pending: 0, decode: 0 };
        const b = new Ctor({
          source: () => (benchFrame ? { image: benchFrame, width: benchFrame.displayWidth, height: benchFrame.displayHeight } : null),
          sendInput: (msg) => inputSender?.send(msg),
          emitWindow: (payload) => tracer.emitBenchWindow(payload as unknown as Record<string, unknown>),
          getClockOffsetMs: () => telemetry.clockOffsetMs(),
          // The canvas is drawn in the next rendering update (first rAF) and on screen by the one after
          // it: the counterpart of RVFC's expectedDisplayTime, so g2g includes present-to-display (#1791).
          displayTime: () => nextDisplayEpochMs(),
          extraWindowFields: () => {
            const drops = telemetry.pyroWaveDrops();
            if (!drops) return null;
            const pending = drops.pending - lastBenchDrops.pending;
            const decode = drops.decode - lastBenchDrops.decode;
            lastBenchDrops = drops;
            return { pyrowave_pending_drops: pending, pyrowave_decode_drops: decode };
          },
        });
        b.start();
        bench = b;
        (window as unknown as Record<string, unknown>)["__qBench"] = b.handle();
      })
      .catch((err: unknown) => console.warn("bench: load instrument", err));
  }

  /** Input capture belongs to one connection: built from its input paths, torn down with it. */
  function startInput(t: MediaTransport): void {
    teardownInput();
    const sender = (inputSender = webTransportInputSender(t.input));
    capture = deps.setupCapture({
      videoEl: cfg.canvas,
      sendInput: sender.send,
      channel: sender,
      onCaptureChange: ({ captured: isCaptured, pointerLocked }) => {
        captured = isCaptured;
        set({ inputCaptured: isCaptured, pointerLocked });
      },
      isFullscreen: () => document.fullscreenElement != null,
      onSummonOverlay: () => cfg.callbacks.onSummonOverlay?.(),
      onKeyboardLockRefused: (error) => cfg.callbacks.onKeyboardLockRefused?.(error),
      onNonStandardGamepad: (pad) => cfg.callbacks.onNonStandardGamepad?.(pad),
      mouse,
    });
  }

  /** Releases held keys through the connection they were sent on, so this goes before it closes. */
  function teardownInput(): void {
    capture?.cleanup();
    capture = null;
    inputSender?.dispose();
    inputSender = null;
    captured = false;
  }

  const mintCoords = async () =>
    (await mintTransportToken(cfg.authToken, cfg.sessionId)).transport_options.webtransport;

  /** One connection lost after it was up: a fresh transport token gets one try, then WebRTC. */
  function onEnd(t: MediaTransport, e: TransportEnd): void {
    if (destroyed || failed || t !== transport) return;
    if (e.code === CLOSE_TAKEN_OVER) {
      takenOver();
      return;
    }
    // The page asks the control plane why; its verdict outranks this one.
    cfg.callbacks.onDisconnectSuspected();
    if (e.code === CLOSE_ENDED) {
      fail("session_ended");
      return;
    }
    lostCause = e.code === 4400 && e.reason.startsWith("datagrams:") ? e.reason : undefined;
    stableVideoSince = null;
    transport = null; // the closed one's own `end` is then not this view's
    telemetry.setFec(false); // no connection is sent repairs until the next hello_ack says so
    teardownInput();
    closing = t.close();
    // The active recovery loop notices that its replacement ended and tries again.
    set({ channelOpen: false, inputCaptured: false, pointerLocked: false });
    if (!recovering) void recoverTransport();
  }

  // Like signaling recovery, connectivity failures defer rather than spend the media retry.
  async function recoverTransport(): Promise<void> {
    recovering = true;
    set({ status: "reconnecting over WebTransport…", channelOpen: false, inputCaptured: false, pointerLocked: false,
      recovery: { phase: "reconnecting", attempt: 0, maxAttempts: 1, message: "Connection lost. Reconnecting…" } });
    recoveryDeadline = setTimeout(() => fail("stream_lost", true), 60_000);
    let attempt = 0;
    let connectivityFailed = false;
    let endedAtOnce = 0;
    try {
      while (!destroyed && !failed) {
        const attemptedAt = performance.now();
        try {
          const { session } = await getSession(cfg.authToken, cfg.sessionId);
          if (destroyed || failed) return;
          if (session.state !== "running") {
            fail("session_ended");
            return;
          }
          if (reconnected && !connectivityFailed) {
            fail("stream_lost", false, undefined, lostCause);
            return;
          }
          const coords = await mintCoords();
          if (destroyed || failed) return;
          await connectTransport(coords, true);
          if (destroyed || failed) return;
          if (transport === null) {
            // The replacement connected and ended at once. With the network up that is a broken
            // media path: one more try, then fall back, never a tight loop of token mints.
            if (connectivityFailed) await retryWait(Math.min(1_000 * 2 ** attempt++, 4_000), attemptedAt);
            else if (endedAtOnce++ >= 1) {
              fail("stream_lost", false, undefined, lostCause);
              return;
            }
            continue;
          }
          // A network outage is independent of the bounded retry for a broken media path.
          if (!connectivityFailed) reconnected = true;
          set({ recovery: { phase: "recovered", attempt: 1, maxAttempts: 1, message: "Connection recovered" },
            status: "streaming over WebTransport" });
          return;
        } catch (err) {
          if (destroyed || failed) return;
          if (err instanceof TransportError && err.code === "taken_over") {
            takenOver();
            return;
          }
          if ((err instanceof TransportError && err.code === "session_ended") ||
              (err instanceof ApiError && err.status === 404)) {
            fail("session_ended");
            return;
          }
          if (!(err instanceof TypeError) && !(err instanceof ApiError && err.status >= 500)) {
            // A failed QUIC path is a fallback only if the control plane is still reachable.
            try {
              const { session } = await getSession(cfg.authToken, cfg.sessionId);
              if (destroyed || failed) return;
              const why = lostCause ? `${lostCause}; then ${err instanceof Error ? err.message : String(err)}` : err;
              fail(session.state === "running" ? "stream_lost" : "session_ended", false, undefined, why);
              return;
            } catch (probeError) {
              if (probeError instanceof ApiError && probeError.status < 500) {
                fail(probeError.status === 404 ? "session_ended" : "stream_lost", true);
                return;
              }
            }
          }
          if (destroyed || failed) return;
          connectivityFailed = true;
          const t = transport;
          transport = null;
          closing = t?.close() ?? closing;
          await retryWait(Math.min(1_000 * 2 ** attempt++, 4_000), attemptedAt);
        }
      }
    } finally {
      recovering = false;
      if (recoveryDeadline !== null) clearTimeout(recoveryDeadline);
      recoveryDeadline = null;
    }
  }

  function retryWait(ms: number, attemptedAt: number): Promise<void> {
    return new Promise((resolve) => {
      const wake = () => {
        if (retryTimer !== null) clearTimeout(retryTimer);
        retryTimer = null;
        window.removeEventListener("online", online);
        wakeRetry = null;
        resolve();
      };
      const online = () => {
        // navigator.onLine is a hint; only the next successful HTTPS read proves reachability.
        if (!navigator.onLine) return;
        if (retryTimer !== null) clearTimeout(retryTimer);
        retryTimer = setTimeout(wake, Math.max(0, 1_000 - (performance.now() - attemptedAt)));
      };
      wakeRetry = wake;
      window.addEventListener("online", online);
      retryTimer = setTimeout(wake, ms);
    });
  }

  return {
    getSnapshot: () => snapshot,
    subscribe(fn) {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    start() {
      if (started || destroyed) return;
      started = true;
      void run();
    },
    destroy() {
      if (destroyed) return;
      destroyed = true;
      stop();
      listeners.clear();
      telemetrySubs.clear();
    },
    engage: () => capture?.engage() ?? null,
    release: () => capture?.release(),
    syncKeyboardLock: () => capture?.syncKeyboardLock(),
    setMouse(settings) {
      mouse = settings;
      capture?.setMouse(settings);
    },
    setVirtualPad: (pad) => capture?.setVirtualPad(pad),
    isCaptured: () => captured,
    cancelRecovery() {
      if (recovering) fail("stream_lost", true, "Connection recovery cancelled.");
    },
    hasMicSlot: () => micSlot && !failed && !destroyed,
    async attachMicTrack(track) {
      // Nothing may start after stop(): the transport is closed and nobody would tear it down.
      if (failed || destroyed) return;
      mic ??= new MicOut({ send: (d) => transport?.sendMic(d) ?? false, ...deps.mic });
      mic.start(track);
    },
    async detachMicTrack() {
      mic?.stop();
    },
    registerTelemetry(fn) {
      telemetrySubs.add(fn);
      return () => telemetrySubs.delete(fn);
    },
    summary: (): SessionSummaryAccumulator => ({
      elapsedMs: performance.now() - startedAt,
      fps: fpsSeries,
      latency: latencySeries,
    }),
    releaseAudio() {
      audioHeld = false;
      audioOut?.release();
    },
    holdAudio() {
      audioHeld = true;
      audioOut?.hold();
    },
  };
}
