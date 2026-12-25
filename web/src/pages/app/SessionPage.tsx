// Live session view: browser↔node webrtcbin through the control-plane signaling
// relay (protocol/signaling.md P1-D).
//
// Signaling coords arrive via router state from AppHome's launch action; the
// token is single-use. A missing pair re-mints via
// `POST /v1/sessions/{id}/signaling-token` (#524) — see the resume effect below.
//
// Re-render isolation (#139): high-frequency telemetry lives only in sibling
// subtrees of <video> (the HUD bar's readout, the stats and input panes),
// subscribed via a stable ref fan-out — SessionPage never holds the per-tick
// snapshot, so the video/input subtree re-renders only on status/channelOpen/
// pointerLocked/stopping/hostLost/health, never per telemetry tick.

import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useLocation, useNavigate, useParams } from "react-router-dom";
import "../../styles/session.css";
import "../../styles/hud.css";
import { getSession, listApps, mintSignalingToken, mintTransportToken, stopSession } from "../../api/library";
import { ApiError } from "../../api/client";
import { PartialLoadError } from "../../api/paginate";
import type { AppsResponse, ICEServer, Session, WebTransportCoords } from "../../api/types";
import { useAuth } from "../../auth/context";
import {
  keyboardLockSupported,
  pointerLockSupported,
  touchLookSupported,
} from "../../input/capture";
import {
  createSessionRuntime,
  IDLE_SNAPSHOT,
  type SessionRuntime,
  type SessionRuntimeCallbacks,
  type SessionRuntimeSnapshot,
} from "./sessionRuntime";
import { createWebTransportRuntime } from "./webTransportRuntime";
import { RecoveryEpisode } from "../../webrtc/recoveryEpisode";
import { frameRecordings } from "../../frames/frameRecorder";
import { TraceEventEmitter } from "../../webrtc/traceEvents";
// Aliased: `fallbackCause` is also this page's state for the overlay's row.
import { fallbackCause as describeFallback, rememberedFallback, rememberedFallbackCause, rememberFallback } from "../../webtransport/fallback";
import { MicCapture, MicCaptureError, withUntrustedCertContext } from "../../webrtc/mic";
import { probeCertificateTrust, type CertTrust } from "../../lib/certTrust";
import { useToast } from "../../components/Toast";
import { playoutOverride } from "../../webrtc/playout";
import { newPostedCounters, type TelemetrySnapshot } from "../../webrtc/telemetry";
import { Button } from "../../components/Button";
import { IconClose } from "../../components/icons";
import { Hud, type HudHandle } from "./hud/Hud";
import {
  NON_STANDARD_PAD_ADVICE,
  escReleases,
  releaseHint,
  shortGamepadLabel,
  type ReleaseInputs,
} from "./hud/panes/InputPane";
import { fallbackStreamRungs } from "./StreamResolutionControl";
import { SessionSwapController } from "./SessionSwapController";
import {
  useSessionToast,
  SessionToastHost,
  SessionBanner,
  SessionBannerHost,
} from "./sessionAlerts";
import { LOCK_TO_STREAM_MS, SessionLoader } from "./SessionLoader";
import { accessRevokedFailure, isBannerVerdict, isRevealReady, refusedFailure, takenOverFailure, unreachableFailure } from "./sessionFailure";
import {
  isRecoveryActive,
  isSessionOver,
  isTerminalState,
  loaderExitStops,
  loaderSessionState,
  resumeDecision,
  showRecoveryBanner,
} from "./sessionLifecycle";
import { useOverlaySummon } from "./useOverlaySummon";
import { useMouseSettings } from "./useMouseSettings";
import { OnScreenControls } from "./OnScreenControls";
import type { VirtualPadState } from "../../input/virtualPad";
import { useSessionStatus } from "./useSessionStatus";
import type { SessionObserver } from "./sessionObserver";
import { useDisplayPatch, type ServerDisplay } from "./useDisplayPatch";
import { enterLaunchFullscreen, leaveLaunchFullscreen } from "../../input/launchFullscreen";
import { sendEscComboEnabled } from "../../input/summonCombo";
import {
  launchImmersive,
  loadDisplayPreferences,
  saveDisplayPreferences,
  upscaleSharpen,
  onScreenControls,
  type ScalingMode,
} from "../../settings/displayPreferences";
import { reportBestEffortFailure } from "../../lib/reportBestEffortFailure";
import { useScreenWakeLock } from "../../lib/screenWakeLock";
import { useDarkLock } from "../../settings/ThemeContext";
import { percentileFraction, recommendation } from "./sessionSummary";

const SWITCHING_STATUS = "Switching to WebRTC…";

/**
 * Amendment 106 (transport-webtransport.md §Hello): a WebTransport fallback to
 * WebRTC waits while the session is `assigned` or `starting` (e.g. a fresh build
 * after a declined adoption), proceeds once `running`, and abandons on `stopping`
 * or a terminal state.
 */
function fallbackAttachDecision(state: string): "proceed" | "abandon" | "wait" {
  if (state === "running") return "proceed";
  if (state === "stopping" || state === "stopped" || state === "failed") return "abandon";
  return "wait";
}

function waitForFallbackAttachState(
  observer: SessionObserver,
  signal: AbortSignal,
): Promise<"proceed" | "abandon"> {
  const initial = observer.latest();
  if (initial) {
    const decision = fallbackAttachDecision(initial.state);
    if (decision !== "wait") return Promise.resolve(decision);
  }
  if (signal.aborted) return Promise.resolve("abandon");
  return new Promise((resolve) => {
    let settled = false;
    const finish = (verdict: "proceed" | "abandon") => {
      if (settled) return;
      settled = true;
      unsubscribe();
      signal.removeEventListener("abort", onAbort);
      resolve(verdict);
    };
    const onAbort = () => finish("abandon");
    const unsubscribe = observer.subscribe((session) => {
      const decision = fallbackAttachDecision(session.state);
      if (decision !== "wait") finish(decision);
    });
    signal.addEventListener("abort", onAbort, { once: true });
    const latest = observer.latest();
    if (latest) {
      const decision = fallbackAttachDecision(latest.state);
      if (decision !== "wait") finish(decision);
    }
  });
}

/**
 * Stream size out of the tier string ("1920×1080@60" → {w:1920,h:1080}).
 * Null on a session opened without a tier (resume, deep link) — display
 * controls hide rather than guess a ceiling `PATCH .../display` would reject.
 * Separator is U+00D7 (×), matching the producer.
 */
export function parseTierSize(tier: string | undefined): { w: number; h: number } | null {
  const m = /^(\d+)×(\d+)/.exec(tier ?? "");
  if (!m) return null;
  const w = parseInt(m[1], 10);
  const h = parseInt(m[2], 10);
  return w > 0 && h > 0 ? { w, h } : null;
}

/** #748: how long the recovery banner is held. */
const RECOVERY_BANNER_GRACE_MS = 500;

/**
 * #1490: a resume's transport token may be refused with the contract's retryable
 * `503 agent_not_connected` (control-api.md §transport-token — the host agent is
 * reconnecting, or did not ack within 5 s), which is not "this session can no longer
 * use WebTransport". It is retried against a WALL-CLOCK deadline of about 15 s, not a
 * count of backoff delays: each attempt can also wait the server's own 5 s agent-ack
 * timeout, so five delays ("about 15 s") were ~45 s of loader in the worst case. An
 * attempt's own wait spends the deadline like a delay does, and each delay is clamped
 * to the time left, so the fallback lands at about 15 s of wall clock (an in-flight
 * attempt can carry past the deadline by its own server wait; ~20 s worst case, not
 * ~45 s). Deliberately NOT the replacement mint's 120 s (#128): that budget outlasts
 * the agent's 90 s grace window and made the resume's loader LONGER than before.
 */
const TRANSPORT_RESUME_RETRY_BUDGET_MS = 15_000;
const TRANSPORT_RESUME_RETRY_BASE_DELAY_MS = 500;
const TRANSPORT_RESUME_RETRY_MAX_DELAY_MS = 8_000;

interface SessionState {
  signalingUrl: string;
  signalingToken: string;
  /** #509: STUN/TURN servers from `signaling.ice_servers`. Absent means host
   *  candidates only. */
  iceServers?: ICEServer[];
  appName?: string;
  /** Task 13: for the drawer's quick-switch rail (the "currently playing" tile). */
  appId?: string;
  /** AS-05: tier-selected playout₀ (ms); start point for the adaptive controller. */
  playout0Ms?: number;
  /** #146: assigned stream tier ("1920×1080@60"), shown in the diag panel. */
  tier?: string;
  /** Multi-codec §4: server-resolved session codec (wire id: h264|h265|av1). */
  resolvedCodec?: string;
  /** Mic spec §3.5: whether the server GRANTED a mic m-line for this session. */
  micGranted?: boolean;
  /** ?playout= override from the App page URL, carried through navigation. */
  playoutOverride?: number | null;
  /** Amendment 54: present when the stream plan chose WebTransport. */
  webtransport?: WebTransportCoords;
  /** Amendment 58: the session wants PyroWave, so its WebTransport client offers it. */
  pyrowave?: boolean;
}

/** Why WebTransport left PyroWave (codec-pyrowave.md §Switching codec, open strings). */
const CODEC_SWITCH_COPY: Record<string, string> = {
  congestion: "Ultra-low latency is off: the connection can't carry it.",
  rtt_too_high: "Ultra-low latency is off: the connection takes too long to reach the host.",
  client_no_decoder: "Ultra-low latency is off: this browser can't decode it.",
  client_decode_error: "Ultra-low latency is off: this browser couldn't decode the stream.",
  encoder_error: "Ultra-low latency is off: the host couldn't encode it.",
};
const CODEC_SWITCH_FALLBACK = "Ultra-low latency is off for this session.";

// Keyed on the id so a route change between two sessions (a toast's "Go to
// session", back/forward) starts the next one with fresh state (#560).
export function SessionPage() {
  const { id } = useParams<{ id: string }>();
  return <SessionPageBody key={id} />;
}

function SessionPageBody() {
  const { id: sessionId } = useParams<{ id: string }>();
  const { state } = useLocation() as { state: SessionState | null };
  const { token: authToken } = useAuth();
  const navigate = useNavigate();
  const { addToast } = useToast();

  // UI-08: dark-lock this page — loader and live session must always be dark.
  useDarkLock();

  const videoRef = useRef<HTMLVideoElement>(null);
  // WebTransport draws here; the <video> stays mounted and empty.
  const canvasRef = useRef<HTMLCanvasElement>(null);
  // The runtimes show and hide it (heldPicture.ts).
  const heldRef = useRef<HTMLCanvasElement>(null);
  // Set when WebTransport gave up and the session carries on over WebRTC.
  // A reload of a session that already fell back goes straight to WebRTC.
  const [remembered] = useState(() => rememberedFallback(sessionId));
  const [fallbackReason, setFallbackReason] = useState<string | null>(remembered);
  const [fallbackCause, setFallbackCause] = useState(() => rememberedFallbackCause(sessionId));
  // Latest-value refs for the one-shot resume effect: neither must trigger a re-run.
  const rememberedRef = useRef(remembered);
  rememberedRef.current = remembered;
  const fallbackCauseRef = useRef(fallbackCause);
  fallbackCauseRef.current = fallbackCause;
  // The status line from the moment WebTransport gives up until WebRTC's signaling is open.
  const [switching, setSwitching] = useState(false);
  // The launch's WebTransport coordinates arrive in router state; a resume (#1415)
  // mints its own into here, so a session planned on WebTransport comes back on it.
  const [wtCoords, setWtCoords] = useState<WebTransportCoords | undefined>(state?.webtransport);
  const webtransport = fallbackReason ? undefined : wtCoords;
  // A resumed WebTransport session keeps its launch's PyroWave want (#1415): the
  // server records it, and a `hello` that does not offer PyroWave steps the
  // session down to the standard codec for good.
  const [resumedPyrowave, setResumedPyrowave] = useState(false);
  const containerRef = useRef<HTMLDivElement>(null);
  // The HUD owns whether it is open and on which section; this page only asks
  // it to open (summon chord, stage click, touch button) and to collapse.
  const hudRef = useRef<HudHandle>(null);
  // Mic spec §3.4: start() only from a user gesture; stop() releases the device
  // so the OS recording indicator goes off.
  const micRef = useRef<MicCapture | null>(null);
  if (micRef.current === null) micRef.current = new MicCapture();

  // Stable telemetry fan-out: isolated consumers (SessionStrip, DiagPanel,
  // gamepad readout, the `quality` subscriber below) each register a setState
  // handler here. SessionPage never holds the per-tick snapshot itself, keeping
  // the video/input subtree off the 1 Hz telemetry path (#139).
  const telemetrySubsRef = useRef<Set<(snap: TelemetrySnapshot) => void>>(new Set());
  // One for the page view: every runtime built here (re-seat, fallback) continues it.
  const postedCountersRef = useRef(newPostedCounters());
  const [frames] = useState(frameRecordings);
  // Same lifetime: a recovery outlives the runtime it started in (sessionRuntime L7).
  const [recoveryEpisode] = useState(() => new RecoveryEpisode());

  const [signalCoords, setSignalCoords] = useState(() => ({
    // Empty after a remembered fallback: the launch token was meant for WebTransport's fallback
    // only once, so the resume path below mints a fresh one.
    url: remembered ? "" : state?.signalingUrl ?? "",
    token: remembered ? "" : state?.signalingToken ?? "",
    replacement: false,
    // #509 — kept in the same state object as its url/token so re-seating
    // coords can never leave a stale ICE list behind.
    iceServers: state?.iceServers ?? [],
  }));
  // Two booleans, not one (see input/capture.ts header): `pointerLocked` is the
  // real lock, gating the floating session-menu button (a touch user's only way
  // out); `inputCaptured` is what the chrome reflects (strip/drawer labels).
  // They diverge on a device with no Pointer Lock API.
  const [stopping, setStopping] = useState(false);
  // #1824: in-memory per-session dismiss for the warning health banner.
  // SessionPageBody is keyed on `id`, so a new session resets it automatically.
  const [healthWarningDismissed, setHealthWarningDismissed] = useState(false);
  // AS10-14: scaling mode (persisted) and display refresh estimate (from telemetry).
  const [scalingMode, setScalingMode] = useState<ScalingMode>(
    () => loadDisplayPreferences().scalingMode,
  );
  // #1349: the upscale + sharpen pass, device-local beside the scaling mode.
  const [sharpenOn, setSharpenOn] = useState(upscaleSharpen);
  const [controlsOn, setControlsOn] = useState(onScreenControls);
  // Mic spec §3.4: never persisted/restored — every session starts mic-off.
  const [micOn, setMicOn] = useState(false);
  const [micBusy, setMicBusy] = useState(false);
  // Certificate-trust verdict for THIS origin (lib/certTrust.ts), "unknown"
  // until the async probe lands. Advisory only: it re-words the Esc hint and
  // the mic permission error for the bypassed-certificate case, which no
  // synchronous feature detect can see (isSecureContext is true there).
  const [certTrust, setCertTrust] = useState<CertTrust>("unknown");
  // Ref mirror so the keyboard-lock-refused callback (wired once per runtime
  // generation) reads the live verdict, not the value captured at wiring time.
  const certTrustRef = useRef<CertTrust>("unknown");
  const rawNoticeRef = useRef(false);
  // Every engage result goes through here, so a capture path added later cannot miss the notice.
  // Said once per session view: every re-capture would otherwise repeat it.
  const noteRawUnavailable = useCallback(
    (result: { rawUnavailable?: boolean }) => {
      if (!result.rawUnavailable || rawNoticeRef.current) return;
      rawNoticeRef.current = true;
      addToast({
        variant: "info",
        title: "Raw mouse input isn’t available",
        body: "This browser can’t switch off mouse acceleration, so the mouse works as it normally does.",
      });
    },
    [addToast],
  );
  useEffect(() => {
    let cancelled = false;
    void probeCertificateTrust().then((verdict) => {
      certTrustRef.current = verdict;
      if (!cancelled) setCertTrust(verdict);
    });
    return () => {
      cancelled = true;
    };
  }, []);
  // Sticky: keyboard.lock() was observed refused this session. Drives the
  // honest Esc wording even though keyboardLockSupported() (pure API presence)
  // says the feature exists.
  const [kbLockRefused, setKbLockRefused] = useState(false);
  // Currently-running app: seeded from router state, re-seated by a quick-switch
  // swap (final review, finding 3) — router state is write-once, and the
  // server's `app_id` still names the OLD app until the agent confirms the swap
  // (control-plane swapper.go), so neither is live identity on its own.
  const [currentApp, setCurrentApp] = useState<{ id?: string; name: string }>(() => ({
    id: state?.appId,
    name: state?.appName ?? "Session",
  }));

  // Resume without router state (#524): arriving via Resume/bookmark/reload
  // carries no router state, so read the session and, if still attachable,
  // mint via `POST /v1/sessions/{id}/signaling-token`. Must bounce with a
  // toast, never silently, on 404 / terminal / mint 409 "not reconnectable".
  //
  // `replacement` must always be true here: it maps to `requestOfferOnOpen`
  // (sessionRuntime L1 → webrtc/session.ts); false would sit waiting on a host
  // offer that was already sent to the now-gone peer, hanging forever. A true
  // one's `restart_ice` is what makes media flow again; on the still-booting
  // arm the worst case is a benign double offer, absorbed by #505's suppression.
  //
  // The mint is single-use, so this must run at most once per mount — enforced
  // by the ref, not the effect deps, because StrictMode runs the effect body
  // twice and a second mint would burn the first one's token. Ignored once
  // sessionRuntime's own replacement-mint path (L4) re-seats `signalCoords`.
  //
  // Two tabs, last mint wins, loser is told (#526): this mint is the newest, so
  // the relay displaces the incumbent peer — control plane closes the loser's
  // socket with 4410 (not 1000), transport maps it
  // to recovery phase `superseded`, sessionRuntime L6 renders
  // `takenOverFailure()` instead of minting.
  //
  // Name stays "Session" on resume: `GET /v1/apps` isn't fetched for one
  // string; `app_id` is seated below so the quick-switch rail resolves it.
  const resumeAttemptedRef = useRef(false);
  // Must not toast/navigate from an unmounted page on a route change mid-GET.
  // A `let cancelled` in this effect's own cleanup would be wrong under
  // StrictMode: the effect tears down and reruns, so the once-only (via the
  // ref) async chain would find itself pre-cancelled. Tracks component
  // lifetime via an empty-dep effect instead (same as AppHomeNext's `mountedRef`).
  const resumeMountedRef = useRef(true);
  useEffect(() => {
    resumeMountedRef.current = true;
    return () => {
      resumeMountedRef.current = false;
    };
  }, []);
  useEffect(() => {
    if (signalCoords.url && signalCoords.token) return;
    if (resumeAttemptedRef.current) return;
    resumeAttemptedRef.current = true;

    const cancelled = () => !resumeMountedRef.current;

    const bounce = (body: string, title = "Can't resume that session") => {
      if (cancelled()) return;
      addToast({ variant: "danger", title, body });
      navigate("/app", { replace: true });
    };
    // #516: an ended session says why when the server does. The generic copy
    // invites relaunching an app the user can no longer open.
    const bounceIfRevoked = (session: Parameters<typeof accessRevokedFailure>[0]) => {
      const revoked = accessRevokedFailure(session);
      if (revoked) bounce(revoked.message, revoked.title);
      return revoked != null;
    };

    if (!authToken || !sessionId) {
      navigate("/app", { replace: true });
      return;
    }

    void (async () => {
      try {
        const { session } = await getSession(authToken, sessionId);
        if (cancelled()) return;
        if (bounceIfRevoked(session)) return;
        const decision = resumeDecision(session.state);
        if (decision === "ended") {
          bounce("That session has already ended. Launch it again from your library.");
          return;
        }
        // No mint, no bounce, no toast: the poller's verdict renders it.
        if (decision === "leave") return;
        // #1415: a session whose plan is WebTransport resumes on it. Minting only
        // WebRTC's token here silently moved every reloaded WebTransport session
        // (PyroWave included) onto WebRTC with nothing said about it.
        if (!rememberedRef.current && session.transport === "webtransport") {
          /**
           * The resume's transport token. The contract's `503 agent_not_connected` is retryable
           * (control-api.md §transport-token: the host agent is reconnecting, or did not ack
           * within 5 s), so it is retried with backoff; `spent` says the budget ran out with the
           * agent still away. Any other refusal is thrown, for the page's own can't-resume path.
           */
          const mintResumeTransport = async (): Promise<
            { coords: WebTransportCoords } | { refused: ApiError; spent: boolean }
          > => {
            // #1490: the budget is a deadline, not a delay list — an attempt's own
            // server-side wait (the agent's 5 s ack) counts against it like a retry
            // delay does. `attempt` only drives the backoff's growth.
            const deadline = Date.now() + TRANSPORT_RESUME_RETRY_BUDGET_MS;
            for (let attempt = 0; ; attempt++) {
              try {
                const { transport_options } = await mintTransportToken(authToken, sessionId);
                const wt = transport_options?.webtransport;
                // A 201 with no coordinates is a broken server, not a session on another
                // transport: the graceful answer is the same as `transport_unavailable`.
                if (wt) return { coords: wt };
                return { refused: new ApiError(409, "transport_unavailable", "the server did not return WebTransport coordinates"), spent: false };
              } catch (err) {
                const retryable = err instanceof ApiError && err.status === 503;
                if (!retryable) {
                  // Every other API refusal is the caller's to judge; only a non-API
                  // failure (the network) is thrown from here.
                  if (err instanceof ApiError) return { refused: err, spent: false };
                  throw err;
                }
                const remaining = deadline - Date.now();
                if (remaining <= 0) return { refused: err, spent: true };
                const waitMs = Math.min(
                  Math.min(TRANSPORT_RESUME_RETRY_BASE_DELAY_MS * 2 ** attempt, TRANSPORT_RESUME_RETRY_MAX_DELAY_MS),
                  remaining,
                );
                await new Promise((r) => setTimeout(r, waitMs));
                if (cancelled()) throw err;
              }
            }
          };
          const mint = await mintResumeTransport();
          if (cancelled()) return;
          if ("coords" in mint) {
            setCurrentApp((prev) => (prev.id ? prev : { id: session.app_id, name: prev.name }));
            setResumedPyrowave(session.pyrowave?.wanted === true);
            setWtCoords(mint.coords);
            return; // no signaling mint: this session is WebTransport's
          }
          // Only `409 transport_unavailable` — or a retryable 503 whose budget is spent, the
          // agent still away — means this session is not on WebTransport now. That is a
          // fallback like any other, so the page's one fallback path records it (the
          // `transport.fallback` trace and the reason a reload keeps) and mints WebRTC's
          // coordinates. A 404, a `session_not_reconnectable` or a network failure was thrown
          // above: the session cannot be resumed at all, so the page's own bounce says that
          // and nothing claims a transport switch that did not happen.
          const { refused, spent } = mint;
          if (!spent && !(refused.status === 409 && refused.code === "transport_unavailable")) throw refused;
          // #1490: a spent budget can mean the session ended while the agent was away, and
          // the last 503 does not say which. Re-read the session before claiming a switch,
          // as the signaling-token path does for its refusal: "already ended" (or the
          // revoke's own words) is the honest answer, and a fallback would promise a WebRTC
          // connect that cannot happen.
          if (spent) {
            const again = await getSession(authToken, sessionId);
            if (cancelled()) return;
            if (bounceIfRevoked(again.session)) return;
            if (resumeDecision(again.session.state) === "ended") {
              bounce("That session has already ended. Launch it again from your library.");
              return;
            }
          }
          fallBackToWebRtc("stream_lost", describeFallback(refused.code, refused), session.app_id);
          return;
        }
        const rememberedReason = rememberedRef.current;
        if (rememberedReason) {
          // Reload of a session that already fell back to WebRTC: keep it on the same
          // state gate (amendment 106) so a reload while `assigned`/`starting` waits
          // for `running` instead of minting at once.
          setCurrentApp((prev) => (prev.id ? prev : { id: session.app_id, name: prev.name }));
          if (fallbackAttachDecision(session.state) === "wait") {
            setSwitching(true);
          }
          setPendingFallback({
            reason: rememberedReason,
            cause: fallbackCauseRef.current ?? "",
            alreadyRemembered: true,
            appId: session.app_id,
          });
          return;
        }
        let res: Awaited<ReturnType<typeof mintSignalingToken>>;
        try {
          res = await mintSignalingToken(authToken, sessionId);
        } catch (err) {
          // A revoke can land between the read and the mint. The refusal does
          // not say why; the session does.
          if (!(err instanceof ApiError)) throw err;
          const again = await getSession(authToken, sessionId).catch(() => null);
          if (cancelled()) return;
          if (again && bounceIfRevoked(again.session)) return;
          throw err;
        }
        if (cancelled()) return;
        const signaling = res?.signaling;
        // Same shape check the runtime applies: a 2xx whose body isn't a
        // signaling envelope is a failed resume, not a TypeError at the user.
        if (!signaling?.url || !signaling?.token) {
          bounce("The server did not return usable signaling coordinates.");
          return;
        }
        // Seat the app id so the strip and the quick-switch rail are not stuck
        // on an empty identity.
        setCurrentApp((prev) => (prev.id ? prev : { id: session.app_id, name: prev.name }));
        setSignalCoords({
          url: signaling.url,
          token: signaling.token,
          replacement: true,
          iceServers: signaling.ice_servers ?? [],
        });
      } catch (err) {
        if (cancelled()) return;
        // Only SERVER-authored text is ever shown (same rule as the runtime's
        // mint failure); anything else is a client fault the user can do
        // nothing with.
        if (err instanceof ApiError) {
          bounce(
            err.status === 404
              ? "That session no longer exists."
              : err.message || "The server refused to reconnect this session.",
          );
        } else {
          reportBestEffortFailure("silent-debug", "session: resume without router state", err);
          bounce("Could not reach the server to reconnect this session.");
        }
      }
    })();
  }, [signalCoords, authToken, sessionId, navigate, addToast]);

  // Latched true when the loader's reveal begins (see revealReady). Read by the
  // status hook's end-reason poll, which runs from callbacks that outlive a render.
  const revealStartedRef = useRef(false);

  // Session status polling (host-lost, AS10-06 health, launch progress, #484
  // §3.2 reveal-cap) lives in useSessionStatus.ts. `pollEndReason` and
  // `noteFailure` are called from the WebRTC mount effect below: a
  // signaling-relay disconnect polls once to explain itself, a failed
  // reconnect posts its own terminal verdict.
  const {
    observer: sessionObserver,
    hostLost,
    health,
    startedAt,
    polledStreamSize,
    polledAppId,
    externalSize,
    setExternalSize,
    streamRungs,
    externalResizeSupported,
    setExternalResizeSupported,
    externalOwner,
    polledRenderSize,
    polledUiScale,
    launchDetail,
    serverLaunch,
    shaderPercent,
    launchFailure,
    noteFailure,
    appPresented,
    hostAssigned,
    sessionRunning,
    pollEndReason,
  } = useSessionStatus(authToken, sessionId, stopping, revealStartedRef);
  const statusCallbacksRef = useRef({ noteFailure, pollEndReason });
  statusCallbacksRef.current = { noteFailure, pollEndReason };

  // The server's app_id is the truth for the current app: router state survives a
  // reload and a swap's own poll can end unseen.
  const currentAppIdRef = useRef(currentApp.id);
  currentAppIdRef.current = currentApp.id;
  useEffect(() => {
    if (!authToken || !polledAppId || polledAppId === currentAppIdRef.current) return;
    const from = currentAppIdRef.current;
    const load = new AbortController();
    let retry: ReturnType<typeof setTimeout> | undefined;
    const seat = () =>
      listApps(authToken, load.signal).then(
        (apps) => {
          if (load.signal.aborted) return;
          const name = apps.items.find((a) => a.id === polledAppId)?.name ?? "Session";
          // A swap commit the page saw while the lookup ran wins.
          setCurrentApp((prev) => (prev.id === from ? { id: polledAppId, name } : prev));
        },
        (err: unknown) => {
          if (load.signal.aborted) return;
          if (err instanceof PartialLoadError) {
            const match = (err.data as AppsResponse).items.find((a) => a.id === polledAppId);
            if (match) {
              setCurrentApp((prev) => (prev.id === from ? { id: polledAppId, name: match.name } : prev));
              return;
            }
          }
          retry = setTimeout(() => void seat(), 5_000);
        },
      );
    void seat();
    return () => {
      load.abort();
      clearTimeout(retry);
    };
  }, [authToken, polledAppId]);

  // sessionRuntime.ts: one runtime instance per transport generation (law L1)
  // — a replacement token re-seats signalCoords, destroying this runtime and
  // creating the next.
  const runtimeRef = useRef<SessionRuntime | null>(null);
  const [runtimeSnap, setRuntimeSnap] = useState<SessionRuntimeSnapshot>(IDLE_SNAPSHOT);
  // The page holds no second copy of what the transport owns.
  const {
    status,
    channelOpen,
    pointerLocked,
    inputCaptured,
    recovery,
    clientUnsupported,
    iceState,
    wsOpen,
    pcConnected,
    firstFrame,
    takeoverRefused,
  } = runtimeSnap;

  // A quick-switch to another app re-resolves "Auto" for the new app.
  const mouse = useMouseSettings(currentApp.id);
  const mouseRef = useRef(mouse);
  mouseRef.current = mouse;
  useEffect(() => {
    runtimeRef.current?.setMouse(mouse);
  }, [mouse]);

  type PendingFallbackAttach = {
    reason: string;
    cause: string;
    /** True when resuming a fallback already recorded in sessionStorage (reload):
     *  do not emit a second transport.fallback trace or overwrite the stored marker. */
    alreadyRemembered: boolean;
    /** Optional app_id discovered during resume before installing signalCoords. */
    appId?: string;
  };
  const [pendingFallback, setPendingFallback] = useState<PendingFallbackAttach | null>(null);

  // The runtime has already closed WebTransport (control-api.md §Transport fallback, "Close first").
  // Every WebTransport fallback attach — live onFallback, early mount fallback before the
  // observer reaches the component, resume 409/503 fallback, and reload of a remembered
  // fallback — passes through this single state gate (amendment 106, transport-webtransport.md
  // §Hello): wait while `assigned`/`starting`, persist + mint at `running`, abandon at
  // `stopping` or a terminal state, and recheck state before installing in-flight coordinates.
  const fallBackToWebRtc = (reason: string, cause: string, appId?: string) => {
    setSwitching(true);
    // Capture went with the WebTransport connection: ask for it again once WebRTC is up.
    // `||`: a first reveal still owed keeps its "Click to play".
    if (!autoArmedRef.current) resumeFullscreenRef.current = document.fullscreenElement !== null;
    autoArmedRef.current ||= "resume";
    // Before the mint: a mint that hangs or fails must not hide why WebTransport gave up.
    setFallbackCause(cause);
    setPendingFallback({ reason, cause, alreadyRemembered: false, appId });
  };

  useEffect(() => {
    if (stopping || !pendingFallback || !sessionObserver || !authToken || !sessionId) return;
    const controller = new AbortController();
    const { signal } = controller;
    let abandonedByState = false;
    const noteState = (state: string) => {
      if (fallbackAttachDecision(state) === "abandon") {
        abandonedByState = true;
      }
    };
    const initial = sessionObserver.latest();
    if (initial) noteState(initial.state);
    sessionObserver.setFast("wt-fallback", true);
    const unsubGuard = sessionObserver.subscribe((s) => noteState(s.state));

    const isAbandoned = () => {
      if (abandonedByState) return true;
      const latest = sessionObserver.latest();
      return latest != null && fallbackAttachDecision(latest.state) === "abandon";
    };

    void (async () => {
      const verdict = await waitForFallbackAttachState(sessionObserver, signal);
      if (signal.aborted) return;
      if (verdict === "abandon" || isAbandoned()) {
        setPendingFallback(null);
        setSwitching(false);
        void statusCallbacksRef.current.pollEndReason();
        return;
      }
      if (!pendingFallback.alreadyRemembered) {
        rememberFallback(sessionId, pendingFallback.reason, pendingFallback.cause);
        new TraceEventEmitter(sessionId, authToken).emitTransportFallback(pendingFallback.reason);
      }
      try {
        const { signaling } = await mintSignalingToken(authToken, sessionId);
        if (signal.aborted) return;
        // Recheck state before installing coordinates from an in-flight mint.
        if (isAbandoned()) {
          setPendingFallback(null);
          setSwitching(false);
          void statusCallbacksRef.current.pollEndReason();
          return;
        }
        if (!signaling?.url || !signaling?.token) throw new Error("no signaling coordinates");
        setPendingFallback(null);
        if (pendingFallback.appId) {
          setCurrentApp((prev) => (prev.id ? prev : { id: pendingFallback.appId, name: prev.name }));
        }
        setFallbackReason(pendingFallback.reason);
        setSignalCoords({
          url: signaling.url,
          token: signaling.token,
          replacement: true,
          iceServers: signaling.ice_servers ?? [],
        });
      } catch (err) {
        if (signal.aborted) return;
        setPendingFallback(null);
        setSwitching(false);
        if (isAbandoned()) {
          void statusCallbacksRef.current.pollEndReason();
          return;
        }
        statusCallbacksRef.current.noteFailure(
          unreachableFailure(err instanceof ApiError ? err.message : undefined),
        );
        void statusCallbacksRef.current.pollEndReason();
      }
    })();

    return () => {
      controller.abort();
      unsubGuard();
      sessionObserver.setFast("wt-fallback", false);
    };
  }, [pendingFallback, sessionObserver, authToken, sessionId, stopping]);

  // Latest non-triggering setup values for the runtime effect: changes to
  // authToken, router state, or toast callbacks must not tear down a live transport.
  const runtimeSetupRef = useRef({ addToast, authToken, sessionId, state });
  runtimeSetupRef.current = { addToast, authToken, sessionId, state };

  useEffect(() => {
    // A WebTransport view needs no signaling coordinates: a resume (#1415) seats
    // only the transport token, and the <video> stays empty until a fallback mints one.
    if (!webtransport && (!signalCoords.url || !signalCoords.token)) return;
    if (!videoRef.current) return;

    const { authToken: token, sessionId: sid, state: launchState } = runtimeSetupRef.current;

    const inputCallbacks: Pick<
      SessionRuntimeCallbacks,
      "onSummonOverlay" | "onKeyboardLockRefused" | "onNonStandardGamepad" | "onCodecSwitched"
    > = {
      // capture.ts owns the chord while the pointer is locked: it releases
      // the lock, swallows the key, then calls back here. The HUD's own
      // listener answers the unlocked case (hudKeys.ts).
      onSummonOverlay: () => hudRef.current?.open(),
      // Never silently degrade: a refused lock means Esc quits the game, so
      // say it before the user finds out the hard way. The bypassed-cert case
      // does NOT arrive here — lock() resolves there (lib/certTrust.ts).
      onKeyboardLockRefused: (error) => {
        reportBestEffortFailure("silent-debug", "session: keyboard.lock", error);
        setKbLockRefused(true);
        runtimeSetupRef.current.addToast({
          variant: "danger",
          title: "Esc will leave the game",
          body:
            certTrustRef.current === "untrusted-cert"
              ? "The browser refused to hand Esc to the game — this address uses " +
                "a certificate your device doesn't trust. Download the server " +
                "certificate from /v1/tls/certificate.pem, trust it, then reload."
              : "The browser refused to hand Esc to the game (Keyboard Lock), so " +
                "pressing Esc releases input instead of reaching the game. " +
                "Re-entering fullscreen usually restores it.",
        });
      },
      // quasar#348: the browser didn't recognise this pad, so its raw
      // button order is going out as if it were the standard layout. Say so
      // once per pad; the Controller & input pane repeats it under the pad.
      onNonStandardGamepad: (pad) => {
        runtimeSetupRef.current.addToast({
          variant: "info",
          title: "Controller not recognised by your browser",
          body: `${shortGamepadLabel(pad.id)}: ${NON_STANDARD_PAD_ADVICE}`,
          duration: 10000,
        });
      },
      // #1058: PyroWave stepped down for the rest of the session; say why once.
      onCodecSwitched: (_codec, reason) => {
        runtimeSetupRef.current.addToast({
          variant: "info",
          title: CODEC_SWITCH_COPY[reason] ?? CODEC_SWITCH_FALLBACK,
        });
      },
    };

    // A replacement re-seat is WebRTC's recovery; it never comes back here as WebTransport.
    const rt = webtransport && canvasRef.current && !signalCoords.replacement
      ? createWebTransportRuntime({
          sessionId: sid ?? "",
          authToken: token ?? "",
          coords: webtransport,
          canvas: canvasRef.current,
          heldEl: heldRef.current,
          pyrowave: launchState?.pyrowave === true || resumedPyrowave,
          tierFps: launchState?.tier ? parseInt(launchState.tier.split("@")[1] ?? "", 10) || undefined : undefined,
          counters: postedCountersRef.current,
          frames,
          callbacks: {
            ...inputCallbacks,
            onDisconnectSuspected: () => void statusCallbacksRef.current.pollEndReason(),
            onSessionTakenOver: () => statusCallbacksRef.current.noteFailure(takenOverFailure()),
            // A poll verdict about the session's end outranks this one (settleFailure).
            onTransportFailed: (detail) =>
              statusCallbacksRef.current.noteFailure(unreachableFailure(detail)),
            onFallback: (reason, cause) => void fallBackToWebRtc(reason, cause),
          },
        })
      : createSessionRuntime({
      sessionId: sid ?? "",
      authToken: token ?? "",
      signaling: signalCoords,
      videoEl: videoRef.current,
      heldEl: heldRef.current,
      playout0Ms: launchState?.playout0Ms,
      // `?playout=` pins the buffer and keeps the adaptive controller off.
      playoutOverrideMs: launchState?.playoutOverride ?? playoutOverride(),
      // Parsed from tier "W×H@fps"; undefined falls back to an absolute decode ceiling.
      tierFps: launchState?.tier ? parseInt(launchState.tier.split("@")[1] ?? "", 10) || undefined : undefined,
      counters: postedCountersRef.current,
      frames,
      episode: recoveryEpisode,
      callbacks: {
        ...inputCallbacks,
        onDisconnectSuspected: () => statusCallbacksRef.current.pollEndReason(),
        onReplacementSignaling: ({ url, token, iceServers }) =>
          setSignalCoords({ url, token, replacement: true, iceServers }),
        // Any other refusal may still be a session the control plane stopped,
        // so ask it why before settling on "unreachable".
        onReconnectFailed: (detail) => {
          const kind = runtimeRef.current?.getSnapshot().recovery?.failureKind;
          statusCallbacksRef.current.noteFailure(kind === "refused" ? refusedFailure(detail) : unreachableFailure(detail));
          void statusCallbacksRef.current.pollEndReason();
        },
        // #526: another attach won this session. Terminal HERE only — the
        // session and the app are still running, in the tab that took it. The
        // page states it and stops; it must not re-mint (sessionRuntime L6).
        onSessionTakenOver: () => statusCallbacksRef.current.noteFailure(takenOverFailure()),
      },
    });
    runtimeRef.current = rt;
    rt.setMouse(mouseRef.current);
    // Forwards to the page's stable fan-out set so a child that registered in
    // its own effect (children mount first) is never dropped.
    const unsubscribeTelemetry = rt.registerTelemetry((snap) => {
      for (const fn of telemetrySubsRef.current) fn(snap);
    });
    const unsubscribe = rt.subscribe(() => {
      const snap = rt.getSnapshot();
      setRuntimeSnap(snap);
      if (snap.wsOpen || snap.recovery?.phase === "failed") setSwitching(false);
    });
    rt.start();
    setRuntimeSnap(rt.getSnapshot());

    return () => {
      unsubscribeTelemetry();
      unsubscribe();
      rt.destroy();
      runtimeRef.current = null;
      setRuntimeSnap(IDLE_SNAPSHOT);
    };
  }, [signalCoords, webtransport, resumedPyrowave, recoveryEpisode, frames]);
  // Below the runtime's effect, and re-run with it: a runtime built after the terminal read is
  // told too. The status hook subscribed first, so the page's own verdict is already in.
  useEffect(() => {
    if (!sessionObserver) return;
    const note = (s: Session | null) => {
      if (s && isTerminalState(s.state)) runtimeRef.current?.noteSessionEnded();
    };
    note(sessionObserver.latest());
    return sessionObserver.subscribe(note);
  }, [sessionObserver, signalCoords, webtransport, resumedPyrowave, recoveryEpisode, frames]);
  // After the runtime's own teardown: this is for a re-seat the page left before it committed.
  useEffect(() => () => recoveryEpisode.dispose(), [recoveryEpisode]);

  // Mic spec §3.4: release the device and reset to off on transport
  // rebuild/teardown — never carried across a reconnect.
  useEffect(() => {
    return () => {
      micRef.current?.stop();
      setMicOn(false);
    };
  }, [signalCoords]);

  // This page can no longer continue the session. A takeover counts too: the
  // single-peer agent is serving the other tab.
  const sessionOver = isSessionOver({
    hostLost,
    failureKind: launchFailure?.kind ?? null,
    recoveryPhase: recovery?.phase ?? null,
    channelOpen,
  });

  // Per-frame records go up once the stream is over: when `sessionOver` turns, or when the page is
  // left, after the runtime's own teardown (this effect is declared after it).
  useEffect(() => {
    if (!frames) return;
    return () => {
      const { authToken: token, sessionId: sid } = runtimeSetupRef.current;
      if (token && sid) void frames.upload(sid, token);
    };
  }, [frames, sessionOver]);

  // #726: the player quit the game; the session ended normally, so go back to the library.
  const gameExited = launchFailure?.kind === "game_exited";
  useEffect(() => {
    if (gameExited) navigate("/app", { replace: true });
  }, [gameExited, navigate]);

  // #748: a stall can fire a beat before the end-reason read lands (showRecoveryBanner).
  const recoveryActive = isRecoveryActive(recovery?.phase ?? null);
  const [recoveryGraceDone, setRecoveryGraceDone] = useState(false);
  useEffect(() => {
    setRecoveryGraceDone(false);
    if (!recoveryActive) return;
    const t = setTimeout(() => setRecoveryGraceDone(true), RECOVERY_BANNER_GRACE_MS);
    return () => clearTimeout(t);
  }, [recoveryActive]);
  const recoveryShown = showRecoveryBanner({
    recoveryPhase: recovery?.phase ?? null,
    graceDone: recoveryGraceDone,
    channelOpen,
    gameExited,
    stopping,
  });

  // Release what leaving the page releases, without destroying the transport:
  // a destroy would say `bye` to a session another tab now owns.
  useEffect(() => {
    if (!sessionOver) return;
    micRef.current?.stop();
    setMicOn(false);
    // Same as the explicit disable: a stopped track must not stay on the sender.
    runtimeRef.current
      ?.detachMicTrack()
      .catch((err) => reportBestEffortFailure("silent-debug", "session: detach mic on session end", err));
    runtimeRef.current?.release();
  }, [sessionOver]);

  // Must toggle, not just request: the drawer's row relabels to "Release
  // input" while captured, and in fallback mode it's a primary way out.
  const unmute = useCallback(() => {
    if (!videoRef.current) return;
    // Unmute on user gesture (browsers require it for audio autoplay).
    videoRef.current.muted = false;
    void videoRef.current.play();
    // The session's sound too, once revealed: a reload with no click has no activation to unmute it.
    if (revealStartedRef.current && !swapScreenUpRef.current) runtimeRef.current?.releaseAudio();
  }, []);

  const handleGrab = useCallback(() => {
    if (!videoRef.current) return;
    unmute();

    // Synchronous truth, not last-rendered state — a gesture handler must not
    // read a stale render (sessionRuntime.isCaptured).
    const rt = runtimeRef.current;
    if (rt?.isCaptured()) {
      rt.release();
      return;
    }
    // engage() itself runs synchronously inside the gesture (requestPointerLock
    // requires that); only its RESULT is awaited. Null means the channel is not
    // open, and every control offering this is disabled in that state.
    if (sessionOver) return;
    const engaging = rt?.engage();
    if (!engaging) return;

    void engaging.then((result) => {
      if (result.mode === "fallback") {
        // On touch, gestures ARE the mouse (input/capture.ts) — this is the
        // only place a tablet player is told so. Without touch, say plainly
        // there's no Pointer Lock and no look-around, or it reads as a bug.
        addToast({
          variant: "info",
          title: "Input captured",
          body: touchLookSupported()
            ? "Drag to look, tap to click, press and hold for right-click, and drag " +
              "two fingers to scroll. Your keyboard and controller are going to the " +
              "game too. Tap the menu button to stop."
            : "This browser has no mouse capture (Pointer Lock) and no touchscreen, " +
              "so mouse look isn’t available here. Your keyboard, controller, clicks " +
              "and scrolling are going to the game. Press Esc or use the session " +
              "menu to stop.",
        });
        return;
      }
      noteRawUnavailable(result);
      if (result.mode === "failed") {
        // Must not silently degrade a lock-capable browser: say what happened.
        reportBestEffortFailure("silent-debug", "session: requestPointerLock", result.error);
        addToast({
          variant: "danger",
          title: "Couldn’t capture input",
          body:
            "Your browser refused to lock the mouse pointer. Click the picture and " +
            "try Capture input again.",
        });
      }
    });

    // The HUD collapses itself when capture engages (Hud.tsx): the picture is
    // the point of capturing, and a shelf over it is not.
  }, [addToast, sessionOver, unmute, noteRawUnavailable]);

  // Mic spec §3.4: enable runs from the button click and is the only path
  // that calls getUserMedia; disable detaches the sender track and stops the device.
  const handleToggleMic = useCallback(async () => {
    const mic = micRef.current;
    const sess = runtimeRef.current;
    if (!mic || micBusy || sessionOver) return;
    setMicBusy(true);
    try {
      if (micOn) {
        await sess?.detachMicTrack();
        mic.stop();
        setMicOn(false);
        return;
      }
      if (!sess?.hasMicSlot()) {
        addToast({
          variant: "danger",
          title: "Microphone unavailable",
          body: "This session did not negotiate a microphone channel. Relaunch the app to try again.",
        });
        return;
      }
      const track = await mic.start(loadDisplayPreferences().preferredMicDeviceId);
      // Device disappeared (unplug / OS revoke): fall back to off. The track is
      // already dead — MicCapture has released whatever remained.
      mic.onEnded = () => {
        setMicOn(false);
        void runtimeRef.current?.detachMicTrack();
        addToast({
          variant: "info",
          title: "Microphone disconnected",
          body: "The capture device went away, so the microphone was turned off.",
        });
      };
      await sess.attachMicTrack(track);
      // stop() ran while the attach was pending (session over, transport
      // rebuilt, page left): the track on the sender is dead, take it off.
      if (mic.track !== track) {
        await sess
          .detachMicTrack()
          .catch((err) => reportBestEffortFailure("silent-debug", "session: detach stopped mic", err));
        return;
      }
      setMicOn(true);
    } catch (err) {
      mic.stop();
      setMicOn(false);
      // stop() ran during the permission prompt; that was the user's or the page's own doing.
      if (err instanceof MicCaptureError && err.detail.kind === "cancelled") return;
      let detail =
        err instanceof MicCaptureError
          ? err.detail
          : { kind: "unknown" as const, title: "Microphone failed", message: "The microphone could not be started." };
      // Bypassed-certificate origins pass microphoneSupported() (secure
      // context is true there), so the denial arrives as permission-denied
      // with advice — "fix the address-bar permission" — the browser won't
      // honour on an origin it distrusts. Re-word it to the actionable truth.
      if (certTrustRef.current === "untrusted-cert") {
        detail = withUntrustedCertContext(detail);
      }
      addToast({ variant: "danger", title: detail.title, body: detail.message });
    } finally {
      setMicBusy(false);
    }
  }, [micOn, micBusy, sessionOver, addToast]);

  // Release the capture device on unmount — a mic left hot after leaving the
  // session page would keep the OS recording indicator lit.
  useEffect(() => {
    const mic = micRef.current;
    return () => {
      mic?.stop();
    };
  }, []);

  const handleStop = useCallback(async () => {
    setStopping(true);
    // Close WS + PC immediately so the user sees the stop is happening.
    // destroy() stops capture, telemetry, playout, bench and the tracer and
    // closes the transport with `bye` (this is an explicit stop, never a
    // replacement handoff — sessionRuntime L4).
    runtimeRef.current?.destroy();
    // Release the mic immediately on an explicit stop (spec §3.4).
    micRef.current?.stop();
    setMicOn(false);
    // Best-effort teardown on the server (non-blocking; navigate regardless).
    if (authToken && sessionId) {
      try {
        await stopSession(authToken, sessionId);
      } catch (err) {
        if (!(err instanceof ApiError)) console.warn("stop session:", err);
      }
    }
    const runtimeSummary = runtimeRef.current?.summary() ?? { elapsedMs: 0, fps: [], latency: [] };
    const fpsP50 = percentileFraction(runtimeSummary.fps, 0.5);
    const targetFps = state?.tier ? parseInt(state.tier.split("@")[1] ?? "", 10) || null : null;
    navigate("/app", {
      state: {
        sessionSummary: {
          appName: currentApp.name,
          durationSeconds: Math.max(1, Math.round(runtimeSummary.elapsedMs / 1_000)),
          fpsP50,
          fpsP95: percentileFraction(runtimeSummary.fps, 0.95),
          latencyP50Ms: percentileFraction(runtimeSummary.latency, 0.5),
          latencyP95Ms: percentileFraction(runtimeSummary.latency, 0.95),
          endReason: "Stopped by user",
          recommendation: recommendation(fpsP50, targetFps),
        },
      },
    });
  }, [authToken, sessionId, navigate, state, currentApp.name]);

  // Adding/removing a subscriber never re-renders SessionPage (mutates the
  // ref's Set only).
  const registerTelemetry = useCallback(
    (onUpdate: (snap: TelemetrySnapshot) => void) => {
      telemetrySubsRef.current.add(onUpdate);
      return () => {
        telemetrySubsRef.current.delete(onUpdate);
      };
    },
    [],
  );

  const { toast, push: pushToast } = useSessionToast();

  // The HUD owns its own open state (it is the only thing that can be open);
  // this page keeps a boolean only to dim the stage behind it. One class per
  // open/close is not a re-render path — telemetry never comes up here (#139).
  const [hudOpen, setHudOpen] = useState(false);

  // Bootstrap affordances (final review, finding 1): the HUD shelf is the only
  // route to "Controller & input" / display controls, reachable via the
  // keyboard chord (useOverlaySummon; capture.ts owns the captured case), a
  // stage click, or the touch summon button. None holds state or subscribes to
  // telemetry (#139).
  //
  // Must release() explicitly here: without Pointer Lock the summon button is
  // tappable during capture, and opening with the keyboard still captured
  // would fight Tab/Enter with the menu and leave the gamepad driving the game
  // behind it. No-op when already released (the desktop case).
  const openHud = useCallback(() => {
    runtimeRef.current?.release();
    hudRef.current?.open();
  }, []);
  useOverlaySummon(openHud);

  const handleStageClick = useCallback(() => {
    // Gated on capture state, not document.pointerLockElement: that property
    // is permanently null without Pointer Lock, which would throw the shelf
    // open on every tap meant for the game. The floating session-menu button
    // is the way out on those devices instead.
    hudRef.current?.stageClick();
  }, []);

  const handleRelease = useCallback(() => {
    runtimeRef.current?.release();
  }, []);

  // AS10-14: persist scaling mode on change; purely CSS, no stream resize.
  const handleScalingChange = useCallback((mode: ScalingMode) => {
    setScalingMode(mode);
    saveDisplayPreferences({ scalingMode: mode });
  }, []);

  // #1349: the presenter reads this off the canvas per frame, so it applies at once.
  const handleUpscaleSharpenChange = useCallback((on: boolean) => {
    setSharpenOn(on);
    saveDisplayPreferences({ upscaleSharpen: on });
  }, []);

  const setVirtualPad = useCallback((pad: VirtualPadState | null) => runtimeRef.current?.setVirtualPad(pad), []);

  const handleOnScreenControlsChange = useCallback((on: boolean) => {
    setControlsOn(on);
    saveDisplayPreferences({ onScreenControls: on });
  }, []);

  // Render resolution + interface size (control-api.md session-display-update)
  // lives in useDisplayPatch.ts. `externalSize`/`externalResizeSupported` live
  // in useSessionStatus above (the 5s poll can also change them); this hook
  // gets their raw setters and writes them on ack/revert.
  // Amendment 84 (#996): what the SESSION reports about its render size and UI
  // scale, so a second tab, a reload or a takeover starts from the session's real
  // values instead of this tab's stored ack or the launch size. A render size equal
  // to the pinned stream size is the session default, which this page models as
  // "match the stream" (null) — passing it as a concrete size would stop it
  // following the stream.
  const serverDisplay = useMemo<ServerDisplay | undefined>(() => {
    const d: ServerDisplay = {};
    if (polledRenderSize) {
      d.render =
        polledStreamSize &&
        polledRenderSize.w === polledStreamSize.w &&
        polledRenderSize.h === polledStreamSize.h
          ? null
          : polledRenderSize;
    }
    if (polledUiScale != null) d.uiScale = polledUiScale;
    return d.render !== undefined || d.uiScale !== undefined ? d : undefined;
  }, [polledRenderSize, polledUiScale, polledStreamSize]);

  const {
    renderSize,
    uiScale,
    displayBusy,
    streamChanging,
    handleRenderSizeChange,
    handleStreamSizeChange,
    handleUiScaleChange,
  } = useDisplayPatch({
    authToken,
    sessionId,
    addToast,
    serverDisplay,
    setExternalSize,
    setExternalResizeSupported,
  });

  // AS10-14: request fullscreen on the video container; release pointer lock on exit.
  // Toggle: if already fullscreen, exit instead of re-requesting (no-op otherwise).
  const handleFullscreen = useCallback(() => {
    if (document.fullscreenElement) {
      document.exitFullscreen().catch((err: unknown) => {
        console.warn("exit fullscreen failed:", err);
      });
      return;
    }
    const el = containerRef.current;
    if (!el) return;
    el.requestFullscreen().catch((err: unknown) => {
      console.warn("fullscreen request failed:", err);
    });
  }, []);

  // Tracks fullscreen state for the drawer's fullscreen/exit-fullscreen button.
  // #647: a launch arrives already full screen (the Play click did it).
  const [fullscreen, setFullscreen] = useState(() => !!document.fullscreenElement);

  // AS10-14: on fullscreen exit, release pointer lock if held (correct order per spec:
  // fullscreen is released first by the browser, then we clean up pointer lock).
  useEffect(() => {
    const onFullscreenChange = () => {
      setFullscreen(!!document.fullscreenElement);
      if (!document.fullscreenElement && document.pointerLockElement) {
        document.exitPointerLock();
      }
      // Entering fullscreen while captured engages Keyboard Lock (Esc → game);
      // exiting disengages it. capture.ts owns the lock; we just nudge it.
      runtimeRef.current?.syncKeyboardLock();
    };
    document.addEventListener("fullscreenchange", onFullscreenChange);
    return () => document.removeEventListener("fullscreenchange", onFullscreenChange);
  }, []);

  // Live identity — follows a quick-switch swap (finding 3), unlike the
  // launch-time router state it is seeded from.
  const appTitle = currentApp.name;

  // How long the loader stays mounted after the reveal gate opens: the v3
  // handoff is 1180ms of lock (quasar collapse + aperture) then a 220ms fade.
  // Unmounting earlier cuts the white iris off mid-wipe.
  const LOADER_UNMOUNT_MS = 1_400;
  // A held verdict the page could not show after the reveal keeps the loader (and
  // its card) up instead; see showsAfterReveal.
  const revealReady = isRevealReady(channelOpen, appPresented, launchFailure);
  // Layout, not passive: set synchronously at commit, before any network callback can run.
  useLayoutEffect(() => {
    if (revealReady) revealStartedRef.current = true;
  }, [revealReady]);
  const [loaderInert, setLoaderInert] = useState(false);
  const [loaderDone, setLoaderDone] = useState(false);
  const loaderTimersRef = useRef<ReturnType<typeof setTimeout>[] | null>(null);
  const [swapScreenUp, setSwapScreenUp] = useState(false);
  const swapScreenUpRef = useRef(false);
  swapScreenUpRef.current = swapScreenUp;
  // Latched, like SessionLoader's own handoff: the gate can retract (the channel
  // closes inside the reveal), and the loader is transparent and inert by then
  // either way. A removal cancelled on the retract never happened again, and
  // the revoke banner waits for `loaderInert`.
  useEffect(() => {
    if (revealReady && loaderTimersRef.current === null) {
      loaderTimersRef.current = [
        setTimeout(() => setLoaderInert(true), LOCK_TO_STREAM_MS),
        setTimeout(() => setLoaderDone(true), LOADER_UNMOUNT_MS),
      ];
    }
  }, [revealReady]);
  // The sound flips with the picture: the loader turns see-through at `loaderInert`, not at
  // `revealReady` (its lock animation is opaque). `runtimeSnap` re-runs this for a runtime
  // built after the reveal (a replacement transport).
  // The quick-switch screen is opaque too, and an in-place swap keeps the stream, so Steam's
  // and the new game's sound is held under it as the launch loader holds it.
  useEffect(() => {
    if (swapScreenUp) runtimeRef.current?.holdAudio();
    else if (loaderInert) runtimeRef.current?.releaseAudio();
  }, [loaderInert, swapScreenUp, runtimeSnap]);
  useEffect(
    () => () => {
      loaderTimersRef.current?.forEach(clearTimeout);
      loaderTimersRef.current = null;
    },
    [],
  );

  // #647: Play went full screen; capture once the picture shows, with no second
  // click. Chromium grants Pointer Lock with no fresh gesture while full screen.
  // Anything else (refused, Esc during the loader, a resume or takeover that
  // never went full screen) gets one "Click to play" layer, never a retry loop.
  // Armed again by a quick switch, which spends its own click the same way.
  const [immersive] = useState(launchImmersive);
  // `resume`: armed mid-session by a transport that changed under a picture already showing.
  // It takes capture back without a click; a refused lock offers the existing gesture layer.
  const autoArmedRef = useRef<false | "reveal" | "resume">(immersive ? "reveal" : false);
  const [clickToPlay, setClickToPlay] = useState(false);
  const resumeFullscreenRef = useRef(false);
  const clickFullscreenRef = useRef(true);
  // A WebTransport connection lost and rebuilt takes capture with it: arm again for the new one.
  const wasOpenRef = useRef(false);
  useEffect(() => {
    if (webtransport && wasOpenRef.current && !channelOpen && !autoArmedRef.current) {
      resumeFullscreenRef.current = document.fullscreenElement !== null;
      autoArmedRef.current = "resume";
    }
    wasOpenRef.current = channelOpen;
  }, [channelOpen, webtransport]);
  useEffect(() => {
    // A channel that is not open has nothing to capture for yet; stays armed.
    if (!autoArmedRef.current || !loaderInert || !channelOpen || swapScreenUp || sessionOver) return;
    const rt = runtimeRef.current;
    if (!rt || !videoRef.current) return; // stays armed for the runtime to arrive
    const offerClick = autoArmedRef.current === "reveal";
    autoArmedRef.current = false;
    clickFullscreenRef.current = offerClick || resumeFullscreenRef.current;
    if (rt.isCaptured()) return;
    // No Pointer Lock (touch, gesture mode): engaging needs no gesture at all.
    if (offerClick && pointerLockSupported() && !document.fullscreenElement) {
      setClickToPlay(true);
      return;
    }
    // Sticky activation from the Play click; without one, play() would pause the video.
    const ua = (navigator as Navigator & { userActivation?: { hasBeenActive: boolean } }).userActivation;
    if (ua?.hasBeenActive) unmute();
    const engaging = rt.engage();
    if (!engaging) {
      if (offerClick) setClickToPlay(true);
      return;
    }
    void engaging.then((result) => {
      noteRawUnavailable(result);
      // Pointer Lock refusals (including NotAllowedError) do not reliably distinguish
      // a post-Esc cool-down/lost gesture from a persistent denial; offer a manual retry.
      if (result.mode === "failed") setClickToPlay(true);
    });
  }, [loaderInert, channelOpen, swapScreenUp, sessionOver, runtimeSnap, unmute, noteRawUnavailable]);
  useEffect(() => {
    if (inputCaptured) setClickToPlay(false);
  }, [inputCaptured]);
  // A fresh gesture: the grab first (requestFullscreen consumes the activation
  // in Firefox and Safari), then full screen again if it was left.
  const handleClickToPlay = useCallback(() => {
    setClickToPlay(false);
    handleGrab();
    if (clickFullscreenRef.current) enterLaunchFullscreen();
  }, [handleGrab]);
  // Leaving the session leaves the full screen Play entered (a quick switch stays on this page).
  useEffect(() => () => leaveLaunchFullscreen(), []);

  // #434: hold a screen wake lock while the session is LIVE. Liveness is the
  // page's existing notion — the input DataChannel being open is what every
  // other "we are streaming" decision here keys off (SessionStrip's
  // `streaming=`, the loader dismissal, the quality clamp) — minus the two
  // states where the picture is already gone. No second definition of "live".
  //
  // MUST stay above the hostLost early-return below: hooks cannot be
  // conditional. (A dead host also flips `hostLost`, which drops it anyway.)
  useScreenWakeLock(channelOpen && !stopping && !hostLost);

  // One set of inputs for the Input pane's Esc row and the release hint (#647).
  const releaseInputs: ReleaseInputs = {
    pointerLockAvailable: pointerLockSupported(),
    touchLook: touchLookSupported(),
    fullscreen,
    keyboardLockAvailable: keyboardLockSupported(),
    lockRefused: kbLockRefused,
    certUntrusted: certTrust === "untrusted-cert",
    escCombo: sendEscComboEnabled(),
  };

  // Host-lost overlay: replaces the normal session UI when the host crashed.
  if (hostLost) {
    return (
      <div className="session-root session-lost">
        <div className="session-lost-card">
          <h2>Host went offline</h2>
          <p className="muted">
            The game host lost its connection. Your session has ended — no data was
            lost on your end. Launch again and the scheduler will pick a healthy host.
          </p>
          <Button variant="primary" onClick={() => navigate("/app")}>
            Back to library
          </Button>
        </div>
      </div>
    );
  }

  // #85: the display-cadence warning used to be computed here from the tier
  // and `displayRefreshHz` alone. It now lives in StatsPane, which already
  // subscribes to the telemetry it needs to check whether frames are in fact
  // being dropped — the check the old predicate never made.

  // Poll is authoritative; the tier string is only the pre-first-poll seed.
  const streamSize = polledStreamSize ?? parseTierSize(state?.tier);

  // The size the host moves the cursor in (Match cursor, input/mouseScale.ts): the render size
  // when one is set, else the launch size. Not externalSize: the lever and ABR move the stream, not
  // the compositor. A console session is never streamed, so it never reaches this video element.
  const compositorSize = renderSize ?? streamSize;

  // Server owns this list; the client-side 16:9 ladder is a stand-in until the
  // first poll answers (or for a control plane older than the amendment).
  const effectiveRungs =
    streamRungs ?? (streamSize ? fallbackStreamRungs(streamSize) : []);
  // Badge is about divergence from launch size; at launch the tier already says it.
  const badgeExternalSize =
    externalSize && streamSize && (externalSize.w !== streamSize.w || externalSize.h !== streamSize.h)
      ? externalSize
      : null;

  // #516: the control plane's reason stands in for the recovery notice the dead
  // transport raises; #527: so does a takeover. Until the loader is inert it
  // states the verdict itself.
  const bannerVerdict = launchFailure && isBannerVerdict(launchFailure) ? launchFailure : null;
  const verdictBanner = loaderInert ? bannerVerdict : null;
  // Any other held verdict too: a recovery notice under the loader's card is a second alert.
  const recoveryBanner = recoveryShown && (loaderInert || !launchFailure);

  // #1824: warning health banners can be dismissed for the session; critical
  // banners always show regardless of whether an earlier warning was dismissed.
  const visibleHealth =
    health && (health.kind === "critical" || !healthWarningDismissed) ? health : null;

  // Whether any of the banner blocks below is on screen. The HUD takes
  // no banner-state input, so it is carried as a class on the shared ancestor
  // instead — `.session-root.banner-on` pushes a top-docked HUD down (hud.css).
  // A held verdict is the only banner: the others' Stop would end a session
  // another tab now owns.
  const bannerOn =
    verdictBanner != null ||
    (!bannerVerdict &&
      (visibleHealth != null ||
        clientUnsupported ||
        recoveryBanner));

  // Same shape, for the mic "hot" pill vs the toast host (`.session-root.mic-on`).
  const rootClassName =
    "session-root" +
    (bannerOn ? " banner-on" : "") +
    (micOn ? " mic-on" : "") +
    (hudOpen ? " hud-open" : "");

  return (
    <div className={rootClassName} ref={containerRef}>
      {/* Must stay mounted/unreordered: a shift in <video>'s reconciliation
          slot (e.g. from loaderDone/health changes) remounts it, clearing
          srcObject and breaking the stream. onClick lives on the wrapper, not
          <video>, for the same reason — not focusable on purpose, no
          persistent on-screen button by design. */}
      <div className="session-video-wrap" onClick={handleStageClick}>
        <video
          ref={videoRef}
          className="session-video"
          data-scaling-mode={scalingMode}
          data-compositor-w={compositorSize?.w}
          data-compositor-h={compositorSize?.h}
          muted
          playsInline
          autoPlay
          hidden={webtransport !== undefined}
        />
        {webtransport && (
          <canvas
            ref={canvasRef}
            className="session-video"
            data-scaling-mode={scalingMode}
            data-upscale-sharpen={sharpenOn ? undefined : "off"}
            data-compositor-w={compositorSize?.w}
            data-compositor-h={compositorSize?.h}
          />
        )}
        <canvas ref={heldRef} className="session-held-picture" data-scaling-mode={scalingMode} aria-hidden="true" hidden />
      </div>

      {/* The launch/status line stays bottom-anchored and click-through. */}
      <div className="session-bottom-stack">
        {!channelOpen && <div className="session-hint muted">{switching ? SWITCHING_STATUS : status}</div>}
      </div>

      {/* Actionable notices: full-width at the top, stacked so two live ones
          can never cover each other (handoff §E). `banner-on` above offsets a
          top-docked HUD. */}
      {bannerOn && (
        <SessionBannerHost>
          {/* AS10-06: stream health. Warning (degrading) is non-blocking info
              that can be dismissed for the session (#1824); critical
              (unsustainable) offers Stop / Retry — the user always chooses,
              the client never auto-acts. */}
          {visibleHealth && !bannerVerdict && (
            <SessionBanner
              variant={visibleHealth.kind === "critical" ? "critical" : "warning"}
              title={visibleHealth.title}
              message={visibleHealth.message}
              actions={
                visibleHealth.kind === "critical" ? (
                  visibleHealth.actionable && (
                    <>
                      <Button variant="ghost" onClick={() => navigate("/app")}>
                        Retry
                      </Button>
                      <Button
                        variant="primary"
                        disabled={stopping}
                        onClick={() => void handleStop()}
                      >
                        {stopping ? "Stopping…" : "Stop"}
                      </Button>
                    </>
                  )
                ) : (
                  <button
                    type="button"
                    className="btn-icon btn-ghost banner-dismiss"
                    onClick={() => setHealthWarningDismissed(true)}
                    aria-label="Dismiss warning"
                  >
                    <IconClose />
                  </button>
                )
              }
            />
          )}

          {/* Multi-codec spec §6.1: client_unsupported. */}
          {clientUnsupported && !bannerVerdict && (
            <SessionBanner
              title={<>This stream isn&rsquo;t supported on your device</>}
              message={
                <>
                  Your browser received video data but couldn&rsquo;t decode it — the
                  negotiated codec or profile isn&rsquo;t supported here. Stop and try a
                  different stream quality.
                </>
              }
              actions={
                <Button variant="primary" disabled={stopping} onClick={() => void handleStop()}>
                  {stopping ? "Stopping…" : "Stop"}
                </Button>
              }
            />
          )}

          {verdictBanner && (
            <SessionBanner
              title={verdictBanner.title}
              message={verdictBanner.message}
              actions={
                <Button variant="primary" onClick={() => navigate("/app")}>
                  Back to library
                </Button>
              }
            />
          )}

          {!bannerVerdict &&
            recovery &&
            recoveryBanner && (
              <SessionBanner
                variant={recovery.phase === "failed" ? "critical" : "warning"}
                title={
                  recovery.phase === "failed"
                    ? // #1879: a refused message ran no recovery.
                      recovery.failureKind === "refused"
                      ? "The server closed the connection"
                      : "Connection recovery stopped"
                    : // #128: signalling and media are independent. While only
                      // signalling is down the stream is still playing, so the
                      // banner must not imply the picture is at risk.
                      recovery.phase === "signaling-lost"
                      ? "Reconnecting to the control plane"
                      : "Recovering connection"
                }
                message={
                  recovery.phase === "signaling-lost"
                    ? // Lead with what the user cares about — the stream is
                      // fine — but keep the controller's reason, which names
                      // the close code and is what a bug report needs.
                      `Your stream is still running. Session controls are unavailable until this reconnects. (${recovery.message})`
                    : recovery.message
                }
                actions={
                  recovery.phase === "failed" ? (
                    <Button variant="primary" onClick={() => navigate("/app")}>
                      Back to library
                    </Button>
                  ) : recovery.phase === "signaling-lost" || !loaderInert ? null : (
                    // Not under the loader, which has its own exit: Tab would still reach it.
                    <Button variant="ghost" onClick={() => runtimeRef.current?.cancelRecovery()}>
                      Cancel
                    </Button>
                  )
                }
              />
            )}
        </SessionBannerHost>
      )}

      {/* UI-08: connection loader overlay — full-bleed dark screen until the
          stream is BOTH connected and the app has presented (#484 §3.2).
          Unmounted from DOM after the fade-out completes to free resources. */}
      {!loaderDone && (
        <SessionLoader
          statusMsg={launchDetail ?? status}
          notice={switching ? SWITCHING_STATUS : undefined}
          streaming={revealReady}
          appName={state?.appName}
          failure={launchFailure}
          // The four launch signals the phase machine walks. The input
          // DataChannel opening is channelOpen — there is no second notion of it.
          wsOpen={wsOpen}
          pcConnected={pcConnected}
          firstFrame={firstFrame}
          inputOpen={channelOpen}
          sessionState={loaderSessionState(hostAssigned, sessionRunning)}
          // Booting (#484 §3.2): the app is up and may not be shown yet.
          appLaunchState={
            serverLaunch?.phase === "app" || launchDetail === "app booting" ? "starting" : undefined
          }
          serverLaunch={serverLaunch}
          shaderPercent={shaderPercent}
          // #482: without these the loader falls back to "finding a host" for
          // anything the status string doesn't recognise.
          hostAssigned={hostAssigned}
          sessionRunning={sessionRunning}
          iceState={iceState}
          transport={webtransport ? "webtransport" : "webrtc"}
          takeoverRefused={takeoverRefused}
          // handleStop tears the session down server-side so "Back to
          // library" from a dead launch never orphans a session (loaderExitStops).
          onExit={() =>
            loaderExitStops(takeoverRefused != null, launchFailure != null && isBannerVerdict(launchFailure))
              ? void handleStop()
              : navigate("/app")
          }
        />
      )}

      {/* The HUD is a sibling of <video>, subscribing to the telemetry fan-out
          directly (#139). SessionSwapController owns all quick-switch wiring as
          one unit so the bar's `swappingTo` and the Games pane can never see a
          different `transition` than the overlay renders. The controller stays
          mounted for the page's life (an in-flight swap's poll must survive a
          transient `sessionOver`); `sessionOver` only stops it drawing. */}
      <SessionSwapController
        sessionOver={sessionOver}
        sessionId={sessionId}
        authToken={authToken}
        observer={sessionObserver}
        currentApp={currentApp}
        onCommitted={(appId, appName) => setCurrentApp({ id: appId, name: appName })}
        onToast={pushToast}
        onSwapStart={() => {
          // Hold the old game's sound THE INSTANT the swap starts — before the
          // switching screen is up — so it cannot leak through the one-render gap
          // between the click and the sound-hold effect. The
          // effect still releases it when the screen clears; holdAudio is idempotent.
          runtimeRef.current?.holdAudio();
          hudRef.current?.close();
          // #647: the tile click is a gesture; spend it like Play does.
          if (immersive && enterLaunchFullscreen()) autoArmedRef.current = "reveal";
        }}
        onScreenChange={setSwapScreenUp}
      >
        {({ quickSwitch, swappingTo }) => (
          <Hud
            ref={hudRef}
            register={registerTelemetry}
            channelOpen={channelOpen}
            appPresented={appPresented}
            appName={appTitle}
            tier={state?.tier}
            resolvedCodec={state?.resolvedCodec}
            transport={webtransport ? "webtransport" : "webrtc"}
            transportFallbackReason={fallbackReason}
            transportFallbackCause={fallbackCause}
            sessionId={sessionId}
            inputCaptured={inputCaptured}
            onGrab={handleGrab}
            onRelease={handleRelease}
            pointerLockAvailable={pointerLockSupported()}
            touchLook={touchLookSupported()}
            escReleases={escReleases(releaseInputs)}
            releaseHint={immersive ? releaseHint(releaseInputs) : null}
            escInsecureContext={
              pointerLockSupported() && !keyboardLockSupported() && window.isSecureContext === false
            }
            escNoKeyboardLock={
              pointerLockSupported() && !keyboardLockSupported() && window.isSecureContext !== false
            }
            // API presence alone cannot see these two, and both used to render
            // the cheerful fullscreen hint exactly where it was wrong: on a
            // bypassed-certificate origin the Keyboard Lock API exists
            // (isSecureContext is true there), and a refused lock() leaves the
            // API "supported" while Esc quits.
            escCertUntrusted={certTrust === "untrusted-cert"}
            escLockRefused={kbLockRefused}
            escCombo={releaseInputs.escCombo}
            micGranted={state?.micGranted === true}
            micOn={micOn}
            micBusy={micBusy}
            onToggleMic={() => void handleToggleMic()}
            fullscreen={fullscreen}
            onFullscreen={handleFullscreen}
            stopping={stopping}
            onStop={() => void handleStop()}
            swappingTo={swappingTo}
            games={quickSwitch}
            scalingMode={scalingMode}
            onScalingChange={handleScalingChange}
            upscaleSharpen={sharpenOn}
            onUpscaleSharpenChange={handleUpscaleSharpenChange}
            onScreenControls={controlsOn}
            onOnScreenControlsChange={handleOnScreenControlsChange}
            startedAt={startedAt}
            streamSize={streamSize}
            // Null = "match the stream" / still at launch size — the pane
            // resolves it against `streamSize`, so this page never duplicates
            // the stream size into state.
            externalSize={externalSize}
            onStreamSizeChange={handleStreamSizeChange}
            streamRungs={effectiveRungs}
            externalResizeSupported={externalResizeSupported}
            // ABR resolution ladder (T6b): server truth only, never
            // client-side-simulate. `session.stream.external_owner`.
            externalOwner={externalOwner}
            streamAdapting={streamChanging}
            renderSize={renderSize}
            onRenderSizeChange={handleRenderSizeChange}
            uiScale={uiScale}
            onUiScaleChange={handleUiScaleChange}
            displayBusy={displayBusy}
            badgeExternalSize={badgeExternalSize}
            onOpenChange={setHudOpen}
          />
        )}
      </SessionSwapController>

      {/* #647: auto-capture was refused or never possible. Under the HUD (z 20),
          so End session and the menu stay reachable. */}
      {clickToPlay && !sessionOver && (
        <div className="session-play" onClick={handleClickToPlay}>
          <Button variant="primary" size="lg">
            Click to play
          </Button>
        </div>
      )}

      {/* Touch route into the shelf (UX assessment §2.3): the Ctrl+Alt+Shift+Q
          chord bootstrap can't be pressed on a phone. Shown only on a
          coarse-pointer device (CSS `@media (hover: none) and (pointer:
          coarse)`, else `display:none`) except while captured without a
          pointer lock, where `.always` force-shows it — it must not depend on
          the media query alone to decide whether a captured user can escape.

          Gated on real pointer-lock state, not capture: a locked pointer can't
          reach this button (it hides on desktop during play), but where nothing
          is ever locked, taps still land here — the only route back for a
          controller-only tablet player. */}
      {!sessionOver && !pointerLocked && !hudOpen && (
        <button
          type="button"
          className={`session-summon${inputCaptured ? " always" : ""}`}
          aria-label="Session menu"
          title="Session menu"
          onClick={openHud}
        >
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" aria-hidden="true">
            <path d="M4 7h16M4 12h16M4 17h16" />
          </svg>
        </button>
      )}

      {/* #1401: touch pad. Own gate for "captured on a touch device": the HUD switch is the user's. */}
      {controlsOn && touchLookSupported() && inputCaptured && !sessionOver && (
        <OnScreenControls register={registerTelemetry} setPad={setVirtualPad} />
      )}

      {/* A swap finishing under a held verdict must not announce itself next to the notice. */}
      <SessionToastHost toast={bannerVerdict ? null : toast} />

      {/* Rendered outside every auto-hiding surface on purpose: a live
          microphone must not be able to become invisible, including under the
          "never show the strip" preference. */}
      {micOn && (
        <div className="mic-hot" role="status" aria-label="Microphone is on" title="Microphone is on">
          <span className="dot" aria-hidden="true" />
          MIC
        </div>
      )}
    </div>
  );
}
