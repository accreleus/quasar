// WebRTC session management — the answerer side of protocol/signaling.md (P1-D).
// Browser connects with a single-use session token; control plane validates,
// consumes, relays to the node agent. Media + input DataChannel flow
// peer-to-peer once ICE connects; signaling does not.
//
// #304: audio and video use SEPARATE RTCPeerConnections to eliminate browser A/V
// clock-coupling latency — the host tags offers/ICE with `pc` ("video"/"audio"),
// this client routes by it and plays audio off a separate element so the
// browser's A/V sync has no audio track to couple the video jitter buffer
// against. The "input" DataChannel arrives on the video PC.
//
// No React here so it can be instantiated in a useEffect and cleaned up on unmount.

import { applyPlayout, resolveInitialPlayoutMs } from "./playout";
import { RecoveryController, type RecoveryState } from "./recovery";
import { DETECTION_BOUND_MS, REBUILD_BUDGET_MS, RecoveryEpisode } from "./recoveryEpisode";

export type StatusHandler = (msg: string) => void;

/** The host's reasons a taking client gets no media (signaling.md, amendment 42). */
export type TakeoverRefusal = "takeover_abandoned" | "takeover_rate_limited";

/** An `error`'s `code` as a {@link TakeoverRefusal}; null for none or one we do not know. */
export function takeoverRefusal(code: unknown): TakeoverRefusal | null {
  return code === "takeover_abandoned" || code === "takeover_rate_limited" ? code : null;
}
export type TrackHandler = (stream: MediaStream) => void;
export type ChannelHandler = (ch: RTCDataChannel) => void;

/** WS close codes from signaling.md P1-D. */
const WS_CLOSE_REASONS: Record<number, string> = {
  4401: "token invalid / expired / already used — re-launch to retry",
  4404: "session not found or already ended",
  4409: "session not yet assigned to a host",
  4500: "relay to node agent unavailable (host offline)",
};

/**
 * #526 — a later attach took this session's signaling over
 * (control-plane/internal/signal/handler.go, `wsCloseTakenOver`). Must NOT reach
 * `recovery.terminal()`: that phase re-attaches with a new token, displacing the
 * tab that just displaced us, looping.
 */
export const WS_CLOSE_TAKEN_OVER = 4410;

/**
 * #128 — the control plane refused the token (invalid / expired / already used).
 * Terminal for the in-place rebind: re-attaching the SAME media generation is
 * pointless once the control plane has rejected our credential. It does not
 * stop the runtime's ordinary re-seat, which mints a fresh token and can
 * legitimately succeed against an expired one — that path is unchanged.
 */
export const WS_CLOSE_TOKEN_REJECTED = 4401;

/** The relay refused a frame this client sent and forwarded nothing
 *  (control-plane/internal/signal/handler.go, `validateBrowserFrame`). */
export const WS_CLOSE_UNSUPPORTED_DATA = 1003;

/**
 * #128 — close codes that end the in-place re-attach loop, because another
 * attach of THIS media generation cannot help.
 *
 *   4401  the credential was refused.
 *   4404  the session is gone or terminal; the control plane sends this
 *         mid-session the moment the row terminalises (signal/handler.go), and
 *         a re-mint only 409s.
 *
 * Both fall through to the recovery machine's terminal phase, which the runtime
 * answers with its ordinary re-seat. That is deliberate: for 4401 a fresh token
 * may well work, and for 4404 the mint fails fast.
 */
const NON_REATTACHABLE_CLOSE_CODES: ReadonlySet<number> = new Set([4401, 4404]);

/**
 * #128 — how a {@link QuasarSession.rebindSignaling} attempt ended.
 *
 * `retry` and `terminal` must not be collapsed into one boolean: 4410 resolves
 * an attempt just like a 4500 does, and retrying a takeover re-attaches with a
 * new token, displacing the tab that just displaced us — the #526 loop, on a
 * new path.
 */
export type RebindOutcome = "open" | "retry" | "terminal";

/**
 * #128 — how long a rebind waits for its socket to come up before treating the
 * attempt as failed. A black-holed connect fires neither `open` nor `close` for
 * minutes, which would hold the runtime's reconnect latch forever. Well under
 * the signalling token's 60 s TTL, so a timed-out attempt never races a token
 * that is about to expire anyway.
 */
const REBIND_OPEN_TIMEOUT_MS = 10_000;

/** Which PeerConnection a signaling message belongs to (#304). */
type PcId = "video" | "audio";

/** #1776 / #1789 (amendment 110): terminal message for ICE/path loss that triggers a rebuild. */
const ICE_PATH_LOST_MESSAGE = "ICE failed — reconnecting with a new connection";

/** #1789 (amendment 110 / 111 C15b): terminal message for a non-rebuildable DTLS failure. */
const DTLS_FAILED_MESSAGE = "Peer connection failed (DTLS) — the media path cannot be recovered";

const FRAME_REFUSED_MESSAGE =
  "The server refused a message this browser sent, and would refuse it again. Try another browser.";

/** Amendment 111 C4l / G7: an unanswered `restart_ice` lapses after 15 s (independent timer). */
const RESTART_ICE_LAPSE_MS = 15_000;

/** Amendment 111 C8: how long an audio report may wait for a pause in the input. */
const AUDIO_WAIT_MS = 10_000;

/** Amendment 111 C9: no input for this long is a pause. */
const INPUT_QUIET_MS = 3_000;

/** How often a running recovery episode looks for media (amendment 111 C13). */
const MEDIA_POLL_MS = 1_000;

/** No reply on the input channel for this long is silence there; pings go every 500 ms. */
const REPLY_SILENCE_MS = 3_000;

const TAKEN_OVER_MESSAGE = "This session was opened in another tab or window";

/** RTP bytes received. The other half of amendment 110's "media", replies on the input channel,
 *  is seen on the channel itself: not every stats report counts them. */
async function rtpReceived(pc: RTCPeerConnection): Promise<number> {
  let total = 0;
  (await pc.getStats()).forEach((stat: { type: string; bytesReceived?: number }) => {
    if (stat.type === "inbound-rtp") total += stat.bytesReceived ?? 0;
  });
  return total;
}

/** Structural minimum of an RTCRtpTransceiver needed to pick the mic slot. */
interface MidBearing {
  mid: string | null;
}

/**
 * Mic capture (spec §3.4): a granted session's `pc:"audio"` offer carries TWO
 * audio m-lines (host->client sendonly, and the recvonly mic slot). Right after
 * setRemoteDescription neither has negotiated, so `currentDirection`/
 * `receiver.track` can't tell them apart — only the offer SDP's direction
 * attribute can. Returns null when the offer has no recvonly m=audio section
 * (mic not granted, or a pre-amendment host).
 */
export function selectMicTransceiver<T extends MidBearing>(
  offerSdp: string,
  transceivers: readonly T[],
): T | null {
  const mid = micMidFromOffer(offerSdp);
  if (mid == null) return null;
  return transceivers.find((t) => t.mid === mid) ?? null;
}

/** The `a=mid:` of the offer's recvonly audio m-section, or null. Exported for tests. */
export function micMidFromOffer(offerSdp: string): string | null {
  const sections = offerSdp.split(/\r?\n(?=m=)/); // index 0 is the session-level block
  for (const section of sections) {
    if (!/^m=audio\s/.test(section)) continue;
    // sendrecv (the m-section's default direction when omitted) is not our slot.
    if (!/^a=recvonly\s*$/m.test(section)) continue;
    const mid = /^a=mid:(\S+)\s*$/m.exec(section);
    if (mid) return mid[1];
  }
  return null;
}

/**
 * Manages the WebSocket + two RTCPeerConnections for one signaling session (#304).
 *
 * The browser is always the **answerer** (host is the offerer) per signaling.md.
 * Callers create one instance per session and call close() on cleanup.
 */
export class QuasarSession {
  /** The current socket; null once it is retired, until the next one. */
  private ws: WebSocket | null = null;
  private pcVideo: RTCPeerConnection;
  private pcAudio: RTCPeerConnection | null = null;
  private closed = false;
  /**
   * #128 — set while a {@link rebindSignaling} attempt is outstanding. The next
   * open/close on that socket is the attempt's verdict rather than a fresh
   * signalling event, so the waiter and the recovery machine cannot both act.
   */
  private pendingRebind: ((outcome: RebindOutcome) => void) | null = null;
  /** Set when the track arrives; exposed so the AS-05 {@link PlayoutController}
   * can re-target playout over the session's lifetime. */
  videoReceiver: RTCRtpReceiver | null = null;
  private readonly recovery: RecoveryController;
  /**
   * #1789 (amendment 111 C15 / C15b / C17): true for a rebuild/replacement
   * session until replacement media flows (`mediaPathFlowing`). While true,
   * neither the replacement's own recovery ladder nor any `restart_ice` it sent
   * counts as pending for C15 DTLS classification.
   */
  private replacementPending: boolean;

  // Amendment 111 (protocol/signaling-transport-failed.md §2.3); row ids at each use.
  /** This session is a rebuild inside a running episode, not a launch or a resume. */
  private readonly rebuild: boolean;
  /** A rebuild was chosen: nothing here may send or act again (C7, C11). */
  private retired = false;
  private established = false;
  /** `dtls(P)`: the handshake has completed at least once. */
  private readonly dtls: Record<PcId, boolean> = { video: false, audio: false };
  private readonly answered: Record<PcId, boolean> = { video: false, audio: false };
  private pathLost = false;
  /** The recovery or the session is over: nothing here may send again but `bye`. */
  private over = false;
  private ended = false;
  /** `W` (C8), on the performance clock. */
  private audioWaitUntil: number | null = null;
  private audioWaitTimer: ReturnType<typeof setTimeout> | null = null;
  private lastInputAt = -Infinity;
  private lastReplyAt = -Infinity;
  /** `D` on the original connection, `R` after C17 on a replacement. */
  private lossTimer: ReturnType<typeof setTimeout> | null = null;
  private handshakeTimer: ReturnType<typeof setTimeout> | null = null;
  private mediaTimer: ReturnType<typeof setTimeout> | null = null;
  private mediaMark: number | null = null;

  constructor(
    /** ws(s)://host/v1/signal URL from the launch response; token appended here. */
    signalingUrl: string,
    token: string,
    onTrack: TrackHandler,
    private readonly onStatus: StatusHandler,
    onChannel: ChannelHandler,
    /** `?playout=` override, else tier playout₀, else default; AS-05 controller
     * adapts from here. See {@link resolveInitialPlayoutMs}. */
    private readonly initialPlayoutMs: number = resolveInitialPlayoutMs(),
    onRecoveryState?: (state: RecoveryState) => void,
    requestOfferOnOpen = false,
    /**
     * #509: STUN/TURN servers from `signaling.ice_servers` (control-api.md). Held
     * as a field because the lazily-created audio PC must match the video PC's
     * config exactly — the two connections gather candidates independently, so a
     * mismatch would connect video but not audio. Empty (LAN default) means
     * host candidates only.
     */
    private readonly iceServers: RTCIceServer[] = [],
    /** Shared by every session of one page view; see {@link RecoveryEpisode}. */
    private readonly episode: RecoveryEpisode = new RecoveryEpisode(),
  ) {
    this.replacementPending = requestOfferOnOpen;
    this.rebuild = episode.replacing;
    episode.attachStarted(!this.rebuild);
    this.pcVideo = new RTCPeerConnection({
      iceServers: this.iceServers,
    });
    this.recovery = new RecoveryController({
      // Host is the offerer, so it creates the ICE-restart offer; we keep the
      // existing signaling socket and all media/input/telemetry attachments.
      onRetry: () => this.requestRestart("video"),
      onSpent: (message) => void this.silent(message),
      onState: (state) => {
        if (state.phase === "failed" && !state.failureKind && !this.over) this.retireForRebuild();
        if (state.phase === "superseded") this.stopForGood();
        onStatus(state.message);
        onRecoveryState?.(state);
      },
    });

    this.pcVideo.ontrack = (e) => {
      if (this.inactive) return;
      if (e.track.kind === "video" && e.receiver) {
        this.videoReceiver = e.receiver;
        applyPlayout(e.receiver, this.initialPlayoutMs);
      }
      const stream = e.streams[0] ?? new MediaStream([e.track]);
      onTrack(stream);
    };

    this.pcVideo.ondatachannel = (e) => {
      if (this.inactive || e.channel.label !== "input") return;
      e.channel.addEventListener("message", () => this.inputReply());
      onChannel(e.channel);
    };

    this.pcVideo.onicecandidate = (e) => {
      if (!e.candidate) return;
      this.wsSend({
        type: "ice",
        pc: "video",
        candidate: {
          candidate: e.candidate.candidate,
          sdpMid: e.candidate.sdpMid,
          sdpMLineIndex: e.candidate.sdpMLineIndex,
        },
      });
    };

    let prevIceState = "new";
    this.pcVideo.oniceconnectionstatechange = () => {
      if (this.retired) return;
      const s = this.pcVideo.iceConnectionState;
      if (s === "connected" || s === "completed") {
        // The original connection's ladder stops here. The episode, and a replacement's
        // ladder, wait for media (C13, C17).
        if (!this.rebuild || !this.replacementPending) this.recovery.connected();
        if (this.episode.running) void this.pollMedia();
      } else if (s === "failed") {
        // #1776, amendment 110: the host never restarts ICE and cannot stand a new
        // transport in under our kept DTLS, so `restart_ice` cannot recover this.
        // `failed` makes the runtime rebuild the peer connections at once.
        this.pathLossDetected();
      } else if (s === "disconnected") {
        this.mediaLost("Connection degraded — media path interrupted");
      } else {
        onStatus(`ICE: ${s}`);
      }
      this.onWebRtcStateChange?.("ice", prevIceState, s);
      prevIceState = s;
    };

    let prevConnectionState = "new";
    this.pcVideo.onconnectionstatechange = () => {
      if (this.retired) return;
      const s = this.pcVideo.connectionState;
      if (s === "connected") this.dtls.video = true;
      this.onWebRtcStateChange?.("connection", prevConnectionState, s);
      prevConnectionState = s;
      // #128 / #1776 / #1789 (amendment 110 / 111 C15, C15b): `connectionState`
      // goes `failed` when ANY transport fails, ICE included. An explicit ICE
      // `failed` is handled above; Chrome also reports a path loss as
      // `connectionState: "failed"` while `iceConnectionState` stays
      // `disconnected` or `checking` (or while an ICE restart is pending), never
      // emitting ICE `failed`. Both are ICE/path loss (rebuild at once). Only a
      // `failed` while ICE is `connected` or `completed` with no restart pending
      // reads as a DTLS failure (reported as client failure, no rebuild).
      // Neither a replacement's own ladder nor any `restart_ice` it sent on that
      // replacement counts as pending for C15.
      const ice = this.pcVideo.iceConnectionState;
      if (s === "failed" && ice !== "failed") {
        const restartPending =
          (this.restart.video === "requested" && !this.replacementRequest) ||
          (!this.replacementPending && this.recovery.mediaRecoveryPending());
        if ((ice === "connected" || ice === "completed") && !restartPending) {
          this.stopRecoveryTimers();
          this.recovery.terminal(DTLS_FAILED_MESSAGE, "dtls");
        } else {
          this.pathLossDetected();
        }
      }
    };

    this.attachSocket(signalingUrl, token, requestOfferOnOpen);
    if (this.rebuild || requestOfferOnOpen) {
      // A black-holed connect fires neither `open` nor `close` for minutes.
      this.handshakeTimer = setTimeout(() => {
        this.retireSocket();
        this.recovery.signalingLost("signaling did not open in time");
      }, REBIND_OPEN_TIMEOUT_MS);
    }
  }

  /** C15's condition holds: rebuild, unless this is a replacement still inside `R` (C17). */
  private pathLossDetected(): void {
    if (this.rebuild && this.replacementPending) return;
    this.losePath();
  }

  private losePath(message = ICE_PATH_LOST_MESSAGE): void {
    this.pathLost = true;
    this.recovery.terminal(message);
  }

  /** The silence bound or the attempts are spent. The last poll can be a second old, or much
   *  older in a hidden tab, so look once more before that is a loss. */
  private async silent(message?: string): Promise<void> {
    const loss = this.lossTimer;
    await this.pollMedia();
    if (loss !== null && this.lossTimer === loss) this.losePath(message);
  }

  /** Nothing here may act or send: closed, retired for a rebuild, or over. */
  private get inactive(): boolean {
    return this.closed || this.retired || this.over;
  }

  /** No frame has arrived on a socket of this rebuild yet (C14b, C17c). */
  private get attachUnproven(): boolean {
    return this.rebuild && this.episode.attaching;
  }

  /** A sign of media loss: the episode starts here, or goes on (C12, C12b). */
  private mediaLost(reason: string): void {
    if (this.inactive) return;
    this.watchEpisode(null);
    this.lossTimer ??= setTimeout(() => void this.silent(), DETECTION_BOUND_MS);
    this.recovery.interrupted(reason);
  }

  /** Start the episode if none runs, and look for the media that ends it. */
  private watchEpisode(mark: number | null): void {
    this.episode.start();
    if (this.mediaTimer !== null) return;
    this.mediaMark = mark;
    this.pollMediaLater();
    void this.pollMedia();
  }

  private pollMediaLater(): void {
    const timer = setTimeout(() => {
      void this.pollMedia().then(() => {
        if (this.mediaTimer === timer) this.pollMediaLater();
      });
    }, MEDIA_POLL_MS);
    this.mediaTimer = timer;
  }

  private async pollMedia(): Promise<void> {
    let received: number;
    try {
      received = await rtpReceived(this.pcVideo);
    } catch {
      return; // stats unavailable: replies, telemetry and the first frame still report media
    }
    if (this.inactive || this.mediaTimer === null) return;
    const before = this.mediaMark;
    this.mediaMark = received;
    if (before !== null && received > before && this.dtls.video) this.mediaArrived();
  }

  private inputReply(): void {
    this.lastReplyAt = performance.now();
    if (this.episode.running) this.mediaArrived();
  }

  /** C13. While `W` is set media stops the video ladder and nothing more. */
  private mediaArrived(): void {
    if (this.inactive) return;
    this.replacementPending = false;
    if (this.lossTimer !== null) clearTimeout(this.lossTimer);
    this.lossTimer = null;
    if (this.audioWaitUntil !== null) {
      if (this.recovery.mediaRecoveryPending()) this.recovery.connected();
      return;
    }
    this.recovery.connected();
    if (!this.dtls.video) return;
    if (this.mediaTimer !== null) clearTimeout(this.mediaTimer);
    this.mediaTimer = null;
    this.episode.mediaArrived();
  }

  /** C7: hand the video connection and the socket over, and stop everything here. */
  private retireForRebuild(): void {
    // A launch that never connected has no media to recover; the runtime re-seats it.
    if (this.episode.running || this.dtls.video || this.pathLost) this.chooseRebuild();
  }

  /** Also how the runtime re-seats a launch that never connected: a rebuild chosen for any
   *  reason runs under the episode and `E` (§0). */
  chooseRebuild(): void {
    if (this.inactive) return;
    this.retired = true;
    this.stopRecoveryTimers();
    const attaching = this.pendingRebind;
    const live = this.ws?.readyState === WebSocket.OPEN ? this.ws : null;
    if (live) this.ws = null;
    else this.retireSocket();
    this.episode.rebuildChosen(this.pcVideo, live);
    attaching?.("retry");
  }

  /** C17d: gives up the handshake in use. The next rebuild attaches these connections, which
   *  negotiated nothing. */
  abandonAttach(): void {
    if (this.handshakeTimer !== null) clearTimeout(this.handshakeTimer);
    this.handshakeTimer = null;
    this.retireSocket();
  }

  /** §0 "Retired": the current socket is replaced, or its handshake abandoned. Its handlers
   *  stay, for a `taken_over` or `bye` on it. A handshake is aborted at once; an open socket is
   *  closed by the relay when the next one registers, or with the episode. */
  private retireSocket(): void {
    const ws = this.ws;
    this.ws = null;
    if (!ws || ws.readyState === WebSocket.CLOSED) return;
    this.episode.retireSocket(ws, this.attachUnproven);
    if (ws.readyState !== WebSocket.OPEN) ws.close();
  }

  /** C11b, C14, C14b–C14d, C15b: pending work ends here, an answer still being produced and a
   *  handshake in use among it. An open socket stays, to say `bye` when the page leaves. */
  private stopForGood(): void {
    this.over = true;
    this.stopRecoveryTimers();
    if (this.ws?.readyState !== WebSocket.OPEN) this.retireSocket();
    this.pendingRebind?.("terminal");
  }

  private stopRecoveryTimers(): void {
    this.endRestart("video");
    this.endRestart("audio");
    for (const timer of [this.audioWaitTimer, this.lossTimer, this.handshakeTimer, this.mediaTimer]) {
      if (timer !== null) clearTimeout(timer);
    }
    this.audioWaitTimer = this.lossTimer = this.handshakeTimer = this.mediaTimer = null;
    this.audioWaitUntil = null;
  }

  /** C7, C8, C10. Every `reason` is read as `ice_failed`. */
  private transportFailed(pc: PcId): void {
    if (!this.dtls[pc]) return;
    if (pc === "video") {
      this.losePath();
    } else if (pc === "audio" && this.audioWaitUntil === null) {
      this.audioWaitUntil = performance.now() + AUDIO_WAIT_MS;
      this.watchEpisode(null);
      this.rebuildOnQuietInput();
    }
  }

  /** C9. */
  private rebuildOnQuietInput(): void {
    if (this.audioWaitUntil === null) return;
    const wait = Math.min(this.lastInputAt + INPUT_QUIET_MS, this.audioWaitUntil) - performance.now();
    if (wait <= 0) this.losePath();
    else this.audioWaitTimer = setTimeout(() => this.rebuildOnQuietInput(), wait);
  }

  /** The runtime sent input on the video connection's channel (C9). */
  noteInputSent(): void {
    this.lastInputAt = performance.now();
  }

  /**
   * Wire a signalling socket. Called once from the constructor and again by
   * {@link rebindSignaling}, which is why it takes the coordinates rather than
   * reading fields: a rebind arrives with a freshly minted single-use token.
   */
  private attachSocket(signalingUrl: string, token: string, requestOfferOnOpen: boolean): void {
    const wsUrl = `${signalingUrl}?token=${encodeURIComponent(token)}`;
    this.endRestart("video"); // C6: the old socket's exchanges end
    this.endRestart("audio");
    const ws = new WebSocket(wsUrl);
    this.ws = ws;
    this.episode.socketUnproven = true;
    if (this.rebuild) this.episode.handshakeStarted();

    ws.onopen = () => {
      if (ws !== this.ws) {
        ws.close(); // abandoned
        return;
      }
      if (this.handshakeTimer !== null) clearTimeout(this.handshakeTimer);
      this.handshakeTimer = null;
      // The launch screen's first step. A signal, not a status string: the
      // strings are prose and change.
      this.onSignalingOpen?.();
      this.onStatus(
        requestOfferOnOpen
          ? "signaling restored — requesting media"
          : this.pendingRebind
            ? "signaling reattached — stream continuing"
            : "ws open — waiting for offer",
      );
      // The peer connections exist since the constructor (audio's is created by its first
      // frame), so `open` is C17 and no frame can arrive before it (C17b).
      if (this.rebuild && !this.established) {
        this.established = true;
        this.episode.established();
        this.watchEpisode(0);
        this.lossTimer = setTimeout(() => void this.silent(), REBUILD_BUDGET_MS);
        this.recovery.startReplacement();
      }
      if (requestOfferOnOpen) {
        this.requestRestart("video");
        this.requestRestart("audio");
      } else if (this.rebuild && this.replacementPending) {
        // C14b, C17c: the retried attach asks again for what never got negotiated.
        if (!this.answered.video) this.requestRestart("video");
        if (!this.answered.audio) this.requestRestart("audio");
      }
      // #128: clear the signalling outage BEFORE resolving the waiter, so the
      // runtime never observes a resolved rebind against a stale phase.
      if (this.pendingRebind) {
        // Anything wsSend() dropped while the socket was down is gone: ICE
        // candidates and the recovery controller's own restart requests are
        // silently discarded when the socket is not OPEN. Regenerate them for a
        // ladder that had requests IN FLIGHT — but not for one that was merely
        // deferred, because signalingRestored() below starts that ladder and it
        // sends its own. Sending both puts two ICE-restart offers on the wire
        // before either is answered, which the control plane's dedupe cannot
        // absorb (it arms on an agent offer, not on the request).
        if (this.recovery.mediaRetryInFlight()) this.requestRestart("video");
        this.recovery.signalingRestored();
        this.pendingRebind("open");
      }
    };

    ws.onclose = (e) => {
      if (ws !== this.ws) {
        this.episode.retiredSocketClosed(ws, e.code === WS_CLOSE_TAKEN_OVER);
        return;
      }
      if (this.handshakeTimer !== null) clearTimeout(this.handshakeTimer);
      this.handshakeTimer = null;
      // C14b, C17c: on a rebuild's own socket before its first frame, these are a failed
      // attach to retry with a new token.
      const refused = NON_REATTACHABLE_CLOSE_CODES.has(e.code) && !this.attachUnproven;
      if (e.code === WS_CLOSE_TOKEN_REJECTED && this.attachUnproven) this.episode.attachTokenRefused();
      // #526: terminal but not a fault, so it must not escalate.
      if (e.code === WS_CLOSE_TAKEN_OVER) {
        this.recovery.superseded(TAKEN_OVER_MESSAGE);
        this.pendingRebind?.("terminal");
        return;
      }
      if (this.ended) {
        this.onHostGone?.();
        return;
      }
      // Final: every retry would send the same frame. A rebuild's socket before its first
      // frame is C17c's, which retries whatever the code.
      if (e.code === WS_CLOSE_UNSUPPORTED_DATA && !this.attachUnproven) {
        const why = e.reason ? `${e.code}: ${e.reason}` : `${e.code}`;
        this.recovery.terminal(`${FRAME_REFUSED_MESSAGE} (${why})`, "refused", why);
        return;
      }
      // A rebind attempt that ended before it came up: the waiter owns the
      // verdict, and must not also see this as a fresh signalling loss (that
      // would start a second, competing episode). The verdict is tri-state —
      // re-attaching cannot fix a refused token or a session the control plane
      // has already ended, and retrying either would just spend tokens.
      if (this.pendingRebind) {
        if (refused) {
          const why = WS_CLOSE_REASONS[e.code];
          this.recovery.terminal(why ? `signaling: ${why}` : `signaling closed (${e.code})`);
          this.pendingRebind?.("terminal");
        } else {
          this.pendingRebind("retry");
        }
        return;
      }
      // #128: the socket is NOT the session. Media and input are peer-to-peer
      // and keep flowing while the control plane is away, so a signalling close
      // is a recoverable signalling fault, not a terminal session fault. The
      // runtime re-attaches signalling in place; only a dead media path
      // escalates. 4401 is the exception below — a token the control plane
      // refused cannot be re-minted into a working attach.
      const reason = WS_CLOSE_REASONS[e.code];
      const message = reason ? `signaling: ${reason}` : `signaling closed (${e.code})`;
      if (refused) {
        this.recovery.terminal(message);
        return;
      }
      this.recovery.signalingLost(message);
    };

    ws.onerror = () => {
      if (ws !== this.ws) return;
      // Fires alongside onclose for a failed connect; onclose carries the code,
      // so leave the verdict there rather than racing it with a terminal here.
      if (ws.readyState === WebSocket.CLOSED) return;
      this.recovery.signalingLost("Control-plane signaling connection interrupted");
    };

    ws.onmessage = (ev: MessageEvent<string>) => {
      let msg: {
        type: string;
        sdp?: string;
        candidate?: RTCIceCandidateInit;
        message?: string;
        code?: string;
        pc?: PcId;
        offer_seq?: number;
      };
      try {
        msg = JSON.parse(ev.data) as typeof msg;
      } catch {
        return;
      }

      if (ws !== this.ws) {
        this.episode.retiredSocketFrame(ws, msg);
        return;
      }
      if (msg.type === "offer" || !this.episode.launching) this.episode.attachProven();
      // After a failed recovery a takeover and the session's end are still news; nothing else is.
      if (this.over && msg.type !== "bye" && msg.code !== "taken_over") return;

      const pc = (msg.pc ?? "video") as PcId;
      if (msg.type === "offer" && msg.sdp) {
        this.endRestart(pc);
        this.restart[pc] = "answering"; // C1
        const sdp = msg.sdp;
        const epoch = ++this.offerEpoch[pc];
        const seq = msg.offer_seq;
        this.inOrder(pc, ws, () => this.answerOffer(pc, sdp, epoch, ws, seq));
      } else if (msg.type === "transport_failed") {
        this.transportFailed(pc);
      } else if (msg.type === "ice" && msg.candidate) {
        const candidate = msg.candidate;
        // Behind the offer it followed: applied before that offer, a candidate
        // lands on the transport the offer is about to replace and is lost.
        this.inOrder(pc, ws, async () => {
          try {
            await this.pcFor(pc).addIceCandidate(candidate);
          } catch {
            /* ignore addIceCandidate failures — non-fatal trickle ICE errors */
          }
        });
      } else if (msg.type === "error") {
        // Amendment 111 C5: an error for this pc (absent pc defaults to "video")
        // ends any pending `restart_ice` so it is no longer pending for C15.
        if (this.restart[pc] === "requested") this.endRestart(pc);
        if (msg.code === "taken_over") {
          // C11b, C14c; amendment 54: the same verdict as the 4410 that follows it.
          this.recovery.superseded(TAKEN_OVER_MESSAGE);
          this.pendingRebind?.("terminal");
          return;
        }
        this.onStatus(`host error: ${msg.message ?? ""}`);
        // Amendment 42: the refusal is for the pc it names; a failed audio answer leaves video streaming.
        const refusal = (msg.pc ?? "video") === "video" ? takeoverRefusal(msg.code) : undefined;
        if (refusal) this.onTakeoverRefused?.(refusal);
        if (refusal === "takeover_rate_limited") this.episode.answerRefused(ws);
      } else if (msg.type === "bye") {
        this.onStatus("host ended the session");
        this.onHostBye?.();
      }
    };
  }

  /** Bumped by every offer for a pc; an offer whose epoch is no longer current
   *  was superseded. */
  private readonly offerEpoch: Record<PcId, number> = { video: 0, audio: 0 };
  /** The tail of each pc's inbound work. */
  private readonly inbound: Record<PcId, Promise<void>> = {
    video: Promise.resolve(),
    audio: Promise.resolve(),
  };

  /**
   * Run `job` after everything already queued for `pc`. The host can send two
   * offers for one pc a few ms apart (#535: a new transport's offer, then a
   * re-offer); handled on independent chains their steps interleave on the peer
   * connection. Semantics: signaling.md §Mid-session reconnection. What `ws` had queued ends
   * with it (C6).
   */
  private inOrder(pc: PcId, ws: WebSocket, job: () => Promise<void>): void {
    this.inbound[pc] = this.inbound[pc].then(async () => {
      if (this.inactive || ws !== this.ws) return;
      await job();
    });
  }

  /** Apply one offer and answer it, unless a later offer for `pc` arrives first. */
  private async answerOffer(
    pc: PcId,
    sdp: string,
    epoch: number,
    ws: WebSocket,
    offerSeq: number | undefined,
  ): Promise<void> {
    // The answer to a superseded offer is never sent: the later offer is next in
    // the queue and its answer is the one the host is waiting for. Nor is one whose socket
    // was replaced or whose session is over (C2b, C6, C14).
    const stale = () => epoch !== this.offerEpoch[pc] || ws !== this.ws || this.inactive;
    try {
      const target = this.pcFor(pc);
      await target.setRemoteDescription({ type: "offer", sdp });
      if (stale()) return;
      // Claim the mic transceiver as sendonly BEFORE createAnswer: left at its
      // post-SRD default it answers `inactive` and the slot is gone.
      if (pc === "audio") this.claimMicTransceiver(target, sdp);
      const answer = await target.createAnswer();
      if (stale()) return;
      await target.setLocalDescription(answer);
      if (stale()) return;
      this.restart[pc] = "idle";
      if (ws.readyState !== WebSocket.OPEN) return;
      this.wsSend({
        type: "answer",
        pc,
        offer_seq: offerSeq,
        accepts: ["transport_failed"],
        sdp: answer.sdp,
      });
      this.answered[pc] = true;
      this.episode.answerWritten(pc, ws);
      if (pc === "video") {
        this.onStatus("answer sent — awaiting ICE");
      }
    } catch (e) {
      if (!stale()) this.restart[pc] = "idle"; // C2b
      console.error(`[quasar] ${pc} PC offer/answer failed:`, e);
      this.onStatus(`${pc} PC negotiation failed: ${e}`);
    }
  }

  /** Audio PC is created lazily on the first `pc: "audio"` offer/ICE. */
  private pcFor(pc: PcId): RTCPeerConnection {
    if (pc === "video") return this.pcVideo;
    if (this.pcAudio) return this.pcAudio;
    this.pcAudio = new RTCPeerConnection({ iceServers: this.iceServers }); // #509: matches video PC
    this.pcAudio.onicecandidate = (e) => {
      if (!e.candidate) return;
      this.wsSend({
        type: "ice",
        pc: "audio",
        candidate: {
          candidate: e.candidate.candidate,
          sdpMid: e.candidate.sdpMid,
          sdpMLineIndex: e.candidate.sdpMLineIndex,
        },
      });
    };
    const audio = this.pcAudio;
    audio.onconnectionstatechange = () => {
      if (audio.connectionState === "connected") this.dtls.audio = true;
    };
    // Surfaced via onAudioTrack (not the caller's onTrack) so the browser never
    // couples this stream with the video PC's jitter buffer.
    this.pcAudio.ontrack = (e) => {
      const stream = e.streams[0] ?? new MediaStream([e.track]);
      this.onAudioTrack?.(stream);
    };
    return this.pcAudio;
  }

  /** Optional callback for the audio track (arrives on the audio PC). */
  onAudioTrack: TrackHandler | null = null;

  // Mic (spec §3.4) rides a reverse m-line on the SAME audio PC, negotiated
  // up-front. Enable/disable is purely local (replaceTrack) — mute/unmute never
  // renegotiates or sends a signaling message.

  /** The transceiver answering the host's mic m-line, once claimed. */
  private micTransceiver: RTCRtpTransceiver | null = null;

  /** Claim the offer's recvonly audio m-line as our send slot. */
  private claimMicTransceiver(pc: RTCPeerConnection, offerSdp: string): void {
    if (this.micTransceiver) return;
    const t = selectMicTransceiver(offerSdp, pc.getTransceivers());
    if (!t) return;
    try {
      t.direction = "sendonly";
      this.micTransceiver = t;
    } catch (e) {
      // No mic slot; rest of the session unaffected.
      console.warn("[quasar] mic transceiver claim failed:", e);
    }
  }

  /** True when this session negotiated a microphone m-line. */
  hasMicSlot(): boolean {
    return this.micTransceiver != null;
  }

  /**
   * Send the given capture track to the host. No renegotiation: replaceTrack on
   * an already-negotiated sendonly transceiver.
   */
  async attachMicTrack(track: MediaStreamTrack): Promise<void> {
    if (!this.micTransceiver) return;
    await this.micTransceiver.sender.replaceTrack(track);
  }

  /**
   * Stop sending microphone audio. The transceiver stays negotiated (so the mic
   * can be turned back on later); the caller separately stops the track to
   * release the device.
   */
  async detachMicTrack(): Promise<void> {
    if (!this.micTransceiver) return;
    await this.micTransceiver.sender.replaceTrack(null);
  }

  onWebRtcStateChange: ((kind: "ice" | "connection", from: string, to: string) => void) | null = null;

  /** Signalling socket opened. Assigned after construction, like the handlers
   *  above; `ws.onopen` cannot fire before the constructor returns. */
  onSignalingOpen: (() => void) | null = null;

  /** The host said `bye`: the session is ending, ask the control plane why (#753). */
  onHostBye: (() => void) | null = null;

  /** The socket that carried the host's `bye` closed: the session is over. */
  onHostGone: (() => void) | null = null;

  /** The host will send this page no media: its takeover was refused (amendment 42). */
  onTakeoverRefused: ((refusal: TakeoverRefusal) => void) | null = null;

  /** Amendment 111 `restart(P)`. `requested`: a `restart_ice` sent on the current socket that
   *  no offer or error has answered and that has not lapsed (C4l). */
  private restart: Record<PcId, "idle" | "requested" | "answering"> = {
    video: "idle",
    audio: "idle",
  };
  /** The outstanding video request is from a replacement's ladder. That stays true until the
   *  request ends (C4l, C5, C6), media or not, so that C15 never counts it. */
  private replacementRequest = false;
  private restartLapseTimers: Record<PcId, ReturnType<typeof setTimeout> | null> = {
    video: null,
    audio: null,
  };

  private endRestart(pc: PcId): void {
    if (pc !== "video" && pc !== "audio") return;
    this.restart[pc] = "idle";
    const timer = this.restartLapseTimers[pc];
    if (timer !== null) clearTimeout(timer);
    this.restartLapseTimers[pc] = null;
  }

  /** C3, C4: ask the host for an offer on `pc`, unless one is on its way or being answered;
   *  the attempt is spent either way. Repeats were the burst in #1774. */
  private requestRestart(pc: PcId): void {
    if (this.inactive || this.restart[pc] !== "idle") return;
    if (this.ws?.readyState !== WebSocket.OPEN) return;
    this.wsSend({ type: "restart_ice", pc });
    this.restart[pc] = "requested";
    if (pc === "video") this.replacementRequest = this.replacementPending;
    this.restartLapseTimers[pc] = setTimeout(() => this.endRestart(pc), RESTART_ICE_LAPSE_MS);
  }

  /** The runtime stops for good: the session ended at the host (C14b). */
  hostEnded(): void {
    this.ended = true;
    this.stopForGood();
    this.recovery.close();
  }

  /** Another client has the session, learned from a retired socket (C11b, C14d). */
  takenOver(): void {
    this.recovery.superseded(TAKEN_OVER_MESSAGE);
  }

  private wsSend(obj: { type: string } & Record<string, unknown>): void {
    if (this.over && obj.type !== "bye") return;
    if (this.ws?.readyState === WebSocket.OPEN) {
      this.ws.send(JSON.stringify(obj));
    }
  }

  /** Forward RTCPeerConnection stats for telemetry (P4-04). Uses the video PC. */
  getStats(): Promise<RTCStatsReport> {
    return this.pcVideo.getStats();
  }

  /** Query receiver parameters after negotiation for abs-capture-time evidence. */
  hasAbsCaptureTimeExtension(uri: string): boolean {
    return this.pcVideo
      .getReceivers()
      .find((receiver) => receiver.track?.kind === "video")
      ?.getParameters()
      // Firefox omits headerExtensions here; a throw would end every telemetry poll (#610).
      ?.headerExtensions?.some((extension) => extension.uri === uri) ?? false;
  }

  /**
   * #128 — the runtime exhausted its budget re-attaching signalling. Moves the
   * recovery machine to its terminal phase with the real reason, rather than
   * leaving the banner reporting an outage nobody is working on any more.
   */
  signalingUnrecoverable(message: string): void {
    this.stopForGood();
    this.recovery.terminal(message);
  }

  /** Stop bounded in-place recovery without tearing down the page first. */
  cancelRecovery(): void {
    this.recovery.cancel();
  }

  /** Trigger bounded ICE recovery when media telemetry stalls before the
   * browser's slower consent timer changes iceConnectionState. */
  recoverMediaPath(): void {
    this.mediaLost("Media stalled — refreshing the network path");
  }

  /** The video has stayed silent since {@link recoverMediaPath}. Replies on the input channel
   *  can have ended that recovery (C13); once they stop too, it is a loss again. */
  mediaStillStalled(): void {
    if (performance.now() - this.lastReplyAt >= REPLY_SILENCE_MS) this.recoverMediaPath();
  }

  /** Telemetry-level recovery signal for outages shorter than the browser's
   * ICE state transition threshold. Also ends a replacement's startup episode
   * once media arrives (amendment 111 C13). */
  mediaPathFlowing(): void {
    this.mediaArrived();
  }

  /**
   * #128 — re-attach signalling in place, keeping BOTH peer connections, the
   * tracks, the input DataChannel, telemetry and playout untouched.
   *
   * Media and input are agent<->browser; nothing in the media path needs a live
   * control-plane socket. So a control-plane restart must not cost the session:
   * only the socket is replaced. `requestOfferOnOpen` is deliberately false —
   * the agent re-offers only on an explicit `restart_ice`
   * (node-agent/src/session/server.rs), and media that never stopped needs no
   * renegotiation.
   *
   * Resolves true once the socket is open, false if it closed first (the agent
   * may not have finished re-registering, which the control plane answers with
   * 4500). The caller owns the retry and its budget.
   */
  rebindSignaling(signalingUrl: string, token: string): Promise<RebindOutcome> {
    if (this.inactive) return Promise.resolve("terminal");
    // Settle any attempt still outstanding rather than overwriting its
    // resolver: the orphan would never resolve, and its timeout would go on to
    // detach the socket this call is about to open.
    this.pendingRebind?.("retry");
    this.retireSocket();
    return new Promise<RebindOutcome>((resolve) => {
      const timer = setTimeout(() => {
        // Neither open nor close arrived. Abandon this socket explicitly —
        // left attached, a late open would resolve an attempt the caller has
        // already retried.
        if (!this.pendingRebind) return;
        this.pendingRebind = null;
        this.retireSocket();
        resolve("retry");
      }, REBIND_OPEN_TIMEOUT_MS);
      this.pendingRebind = (outcome) => {
        clearTimeout(timer);
        this.pendingRebind = null;
        resolve(outcome);
      };
      this.attachSocket(signalingUrl, token, false);
    });
  }

  /** Close the WS and both peer connections. Safe to call multiple times. */
  close(notifyPeer = true): void {
    if (this.closed) return;
    this.closed = true;
    this.stopRecoveryTimers();
    this.pendingRebind?.("terminal");
    this.recovery.close();
    if (notifyPeer) this.wsSend({ type: "bye" });
    this.pcAudio?.close();
    const ws = this.ws;
    this.ws = null;
    ws?.close();
    if (!this.retired) this.pcVideo.close(); // the episode closes a retired one (C7)
  }
}
