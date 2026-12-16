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

/** Amendment 111 C4l / G7: an unanswered `restart_ice` lapses after 15 s (independent timer). */
const RESTART_ICE_LAPSE_MS = 15_000;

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
  private ws!: WebSocket;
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
  ) {
    this.replacementPending = requestOfferOnOpen;
    this.pcVideo = new RTCPeerConnection({
      iceServers: this.iceServers,
    });
    this.recovery = new RecoveryController({
      // Host is the offerer, so it creates the ICE-restart offer; we keep the
      // existing signaling socket and all media/input/telemetry attachments.
      onRetry: () => this.requestRestart("video"),
      onState: (state) => {
        onStatus(state.message);
        onRecoveryState?.(state);
      },
    });

    this.pcVideo.ontrack = (e) => {
      if (e.track.kind === "video" && e.receiver) {
        this.videoReceiver = e.receiver;
        applyPlayout(e.receiver, this.initialPlayoutMs);
      }
      const stream = e.streams[0] ?? new MediaStream([e.track]);
      onTrack(stream);
    };

    this.pcVideo.ondatachannel = (e) => {
      if (e.channel.label === "input") onChannel(e.channel);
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
      const s = this.pcVideo.iceConnectionState;
      if (s === "connected" || s === "completed") {
        this.recovery.connected();
      } else if (s === "failed") {
        // #1776, amendment 110: the host never restarts ICE and cannot stand a new
        // transport in under our kept DTLS, so `restart_ice` cannot recover this.
        // `failed` makes the runtime rebuild the peer connections at once.
        this.recovery.terminal(ICE_PATH_LOST_MESSAGE);
      } else if (s === "disconnected") {
        this.recovery.interrupted("Connection degraded — media path interrupted");
      } else {
        onStatus(`ICE: ${s}`);
      }
      this.onWebRtcStateChange?.("ice", prevIceState, s);
      prevIceState = s;
    };

    let prevConnectionState = "new";
    this.pcVideo.onconnectionstatechange = () => {
      const s = this.pcVideo.connectionState;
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
          !this.replacementPending &&
          (this.restartPending.video || this.recovery.mediaRecoveryPending());
        if ((ice === "connected" || ice === "completed") && !restartPending) {
          this.clearAllRestartPending();
          this.recovery.terminal(DTLS_FAILED_MESSAGE, "dtls");
        } else {
          this.recovery.terminal(ICE_PATH_LOST_MESSAGE);
        }
      }
    };

    this.attachSocket(signalingUrl, token, requestOfferOnOpen);
  }


  /**
   * Wire a signalling socket. Called once from the constructor and again by
   * {@link rebindSignaling}, which is why it takes the coordinates rather than
   * reading fields: a rebind arrives with a freshly minted single-use token.
   */
  private attachSocket(signalingUrl: string, token: string, requestOfferOnOpen: boolean): void {
    const wsUrl = `${signalingUrl}?token=${encodeURIComponent(token)}`;
    this.clearAllRestartPending();
    this.ws = new WebSocket(wsUrl);

    this.ws.onopen = () => {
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
      if (requestOfferOnOpen) {
        this.requestRestart("video");
        this.requestRestart("audio");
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

    this.ws.onclose = (e) => {
      // #526: terminal but not a fault, so it must not escalate.
      if (e.code === WS_CLOSE_TAKEN_OVER) {
        this.recovery.superseded("This session was opened in another tab or window");
        this.pendingRebind?.("terminal");
        return;
      }
      // A rebind attempt that ended before it came up: the waiter owns the
      // verdict, and must not also see this as a fresh signalling loss (that
      // would start a second, competing episode). The verdict is tri-state —
      // re-attaching cannot fix a refused token or a session the control plane
      // has already ended, and retrying either would just spend tokens.
      if (this.pendingRebind) {
        if (NON_REATTACHABLE_CLOSE_CODES.has(e.code)) {
          const why = WS_CLOSE_REASONS[e.code];
          this.recovery.terminal(why ? `signaling: ${why}` : `signaling closed (${e.code})`);
          this.pendingRebind("terminal");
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
      if (NON_REATTACHABLE_CLOSE_CODES.has(e.code)) {
        this.recovery.terminal(message);
        return;
      }
      this.recovery.signalingLost(message);
    };

    this.ws.onerror = () => {
      // Fires alongside onclose for a failed connect; onclose carries the code,
      // so leave the verdict there rather than racing it with a terminal here.
      if (this.ws.readyState === WebSocket.CLOSED) return;
      this.recovery.signalingLost("Control-plane signaling connection interrupted");
    };

    this.ws.onmessage = (ev: MessageEvent<string>) => {
      let msg: {
        type: string;
        sdp?: string;
        candidate?: RTCIceCandidateInit;
        message?: string;
        code?: string;
        pc?: PcId;
      };
      try {
        msg = JSON.parse(ev.data) as typeof msg;
      } catch {
        return;
      }

      const pc = (msg.pc ?? "video") as PcId;
      if (msg.type === "offer" && msg.sdp) {
        this.clearRestartPending(pc);
        const sdp = msg.sdp;
        const epoch = ++this.offerEpoch[pc];
        this.inOrder(pc, () => this.answerOffer(pc, sdp, epoch));
      } else if (msg.type === "ice" && msg.candidate) {
        const candidate = msg.candidate;
        // Behind the offer it followed: applied before that offer, a candidate
        // lands on the transport the offer is about to replace and is lost.
        this.inOrder(pc, async () => {
          try {
            await this.pcFor(pc).addIceCandidate(candidate);
          } catch {
            /* ignore addIceCandidate failures — non-fatal trickle ICE errors */
          }
        });
      } else if (msg.type === "error") {
        // Amendment 111 C5: an error for this pc (absent pc defaults to "video")
        // ends any pending `restart_ice` so it is no longer pending for C15.
        this.clearRestartPending(pc);
        this.onStatus(`host error: ${msg.message ?? ""}`);
        // Amendment 42: the refusal is for the pc it names; a failed audio answer leaves video streaming.
        const refusal = (msg.pc ?? "video") === "video" ? takeoverRefusal(msg.code) : undefined;
        if (refusal) this.onTakeoverRefused?.(refusal);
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
   * connection. Semantics: signaling.md §Mid-session reconnection.
   */
  private inOrder(pc: PcId, job: () => Promise<void>): void {
    this.inbound[pc] = this.inbound[pc].then(async () => {
      if (this.closed) return;
      await job();
    });
  }

  /** Apply one offer and answer it, unless a later offer for `pc` arrives first. */
  private async answerOffer(pc: PcId, sdp: string, epoch: number): Promise<void> {
    // The answer to a superseded offer is never sent: the later offer is next in
    // the queue and its answer is the one the host is waiting for.
    const superseded = () => epoch !== this.offerEpoch[pc];
    try {
      const target = this.pcFor(pc);
      await target.setRemoteDescription({ type: "offer", sdp });
      if (superseded()) return;
      // Claim the mic transceiver as sendonly BEFORE createAnswer: left at its
      // post-SRD default it answers `inactive` and the slot is gone.
      if (pc === "audio") this.claimMicTransceiver(target, sdp);
      const answer = await target.createAnswer();
      if (superseded()) return;
      await target.setLocalDescription(answer);
      if (superseded()) return;
      this.wsSend({ type: "answer", pc, sdp: answer.sdp });
      if (pc === "video") {
        this.onStatus("answer sent — awaiting ICE");
      }
    } catch (e) {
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

  /** The host will send this page no media: its takeover was refused (amendment 42). */
  onTakeoverRefused: ((refusal: TakeoverRefusal) => void) | null = null;

  /** #1776 / #1774 / #1789: per pc, a `restart_ice` sent on the current socket
   *  that no offer/error has answered and that has not lapsed (C4l, 15 s). */
  private restartPending: Record<PcId, boolean> = { video: false, audio: false };
  private restartLapseTimers: Record<PcId, ReturnType<typeof setTimeout> | null> = {
    video: null,
    audio: null,
  };

  private clearRestartPending(pc: PcId): void {
    if (pc !== "video" && pc !== "audio") return;
    this.restartPending[pc] = false;
    const timer = this.restartLapseTimers[pc];
    if (timer !== null) {
      clearTimeout(timer);
      this.restartLapseTimers[pc] = null;
    }
  }

  private clearAllRestartPending(): void {
    this.clearRestartPending("video");
    this.clearRestartPending("audio");
  }

  /** Ask the host for an offer on `pc`, at most once while one is unanswered on
   *  this socket: repeats were the burst in #1774. Lapses independently after
   *  15 s with no offer or error (amendment 111 C4l / G7). */
  private requestRestart(pc: PcId): void {
    if (this.closed || this.restartPending[pc] || this.ws.readyState !== WebSocket.OPEN) return;
    this.wsSend({ type: "restart_ice", pc });
    this.restartPending[pc] = true;
    this.restartLapseTimers[pc] = setTimeout(() => {
      this.restartLapseTimers[pc] = null;
      this.restartPending[pc] = false;
    }, RESTART_ICE_LAPSE_MS);
  }

  private wsSend(obj: unknown): void {
    if (this.ws.readyState === WebSocket.OPEN) {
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
    this.recovery.terminal(message);
  }

  /** Stop bounded in-place recovery without tearing down the page first. */
  cancelRecovery(): void {
    this.recovery.cancel();
  }

  /** Trigger bounded ICE recovery when media telemetry stalls before the
   * browser's slower consent timer changes iceConnectionState. */
  recoverMediaPath(): void {
    this.recovery.interrupted("Media stalled — refreshing the network path");
  }

  /** Telemetry-level recovery signal for outages shorter than the browser's
   * ICE state transition threshold. Also ends a replacement's startup episode
   * once media arrives (amendment 111 C13). */
  mediaPathFlowing(): void {
    this.replacementPending = false;
    this.recovery.connected();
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
    if (this.closed) return Promise.resolve("terminal");
    // Settle any attempt still outstanding rather than overwriting its
    // resolver: the orphan would never resolve, and its timeout would go on to
    // detach the socket this call is about to open.
    this.pendingRebind?.("retry");
    // Detach before closing: the old socket's handlers must not report this
    // deliberate close as another signalling loss.
    this.detachSocket(this.ws);
    return new Promise<RebindOutcome>((resolve) => {
      const timer = setTimeout(() => {
        // Neither open nor close arrived. Abandon this socket explicitly —
        // left attached, a late open would resolve an attempt the caller has
        // already retried.
        if (!this.pendingRebind) return;
        this.pendingRebind = null;
        this.detachSocket(this.ws);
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

  /** Silence and close a socket we are replacing: its handlers must not report
   *  a deliberate close as another signalling loss. */
  private detachSocket(ws: WebSocket): void {
    ws.onopen = null;
    ws.onclose = null;
    ws.onerror = null;
    ws.onmessage = null;
    try {
      ws.close();
    } catch {
      /* already closing */
    }
  }

  /** Close the WS and both peer connections. Safe to call multiple times. */
  close(notifyPeer = true): void {
    if (this.closed) return;
    this.closed = true;
    this.clearAllRestartPending();
    this.pendingRebind?.("terminal");
    this.recovery.close();
    if (notifyPeer) this.wsSend({ type: "bye" });
    this.ws.close();
    this.pcVideo.close();
    this.pcAudio?.close();
  }
}
