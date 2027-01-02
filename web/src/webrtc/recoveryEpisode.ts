// The client's half of a media recovery that outlives one transport generation.
// Semantics: protocol/signaling-transport-failed.md §2.3 (row ids C…). The page view
// owns one and hands it to every runtime it builds, because a rebuild replaces the runtime.

import type { RecoveryState } from "./recovery";

/** `R`: from choosing a rebuild to video, one 15 s token consume included (C12b). */
export const REBUILD_BUDGET_MS = 26_000;
/** `D`: from a media loss, or from C17, to C15. Never under `R` (C12b). */
export const DETECTION_BOUND_MS = 26_000;
/** `E`: over 2D + 10 s + 2R (114 s) and at most 120 s (C12b). */
export const EPISODE_DEADLINE_MS = 118_000;
/** The last back-off before `E` ends this long before it: time to mint, attach and show video. */
export const FINAL_TRY_MS = 5_000;
/** A launch's first failed attaches are retried quickly: its host may only be reconnecting. */
const LAUNCH_QUICK_RETRIES = 3;
const LAUNCH_QUICK_RETRY_MS = 250;
const BACKOFF_BASE_MS = 1_000;
const BACKOFF_MAX_MS = 16_000;

interface Rebuild {
  answered: boolean;
  /** The socket its video connection's last answer was written on. */
  videoAnswerOn: WebSocket | null;
  /** The host refused that answer (`takeover_rate_limited`, amendment 42). */
  refused: boolean;
}

/** The runtime that currently acts for the page view. */
export interface EpisodeOwner {
  /** `E` passed (C14). */
  onExpired(): void;
  /** `R` passed before the rebuild attached, and another is chosen in its place (C17d). */
  onAttachExpired(): void;
  onTakenOver(): void;
  onHostBye(): void;
  /** Media ended the episode (C13). */
  onMediaBack(): void;
}

export class RecoveryEpisode {
  owner: EpisodeOwner | null = null;
  /** No later runtime may attach: the recovery failed, or the session ended or moved. */
  finished = false;
  /** What a runtime that starts after {@link finish} shows. */
  verdict: RecoveryState | null = null;
  /** The launch or rebuild in use has had no frame from the host yet. The relay can refuse an
   *  attach after the socket opened (4409, 4500), so its `open` proves nothing. */
  attaching = false;
  /** Nor has the socket in use. */
  socketUnproven = false;
  /** This page view has had no offer yet. There is no stream to recover, so no episode and no
   *  `E`: the launch attaches again for as long as the session lives. */
  launching = false;
  /** A rebuild was chosen, and none has had media since. Outlasts {@link replacing}, which ends
   *  when the rebuild's socket opens. */
  rebuildPending = false;

  /** Mints and attaches that failed since the last one that worked. The next runtime carries
   *  the back-off on. */
  private failures = 0;
  private quickRetries = 0;
  /** `failures` when the mints began to fail; null while they work. */
  private failuresBeforeOutage: number | null = null;
  private tokenRefused = false;
  private mintAtOnce = false;
  private deadlineAt = 0;
  private deadline: ReturnType<typeof setTimeout> | null = null;
  private attachDeadline: ReturnType<typeof setTimeout> | null = null;
  private rebuilding = false;
  private handshakeBegun = false;
  private retiredVideo: RTCPeerConnection[] = [];
  /** The last rebuild: the only one that can still answer. */
  private rebuild: Rebuild | null = null;
  /** The socket that rebuild retired, while it has not attached (C11b), and after it failed. */
  private rebuildFrom: WebSocket | null = null;
  /** Retired sockets still open, each with the rebuilds whose answers make its `taken_over`
   *  stale (§0). */
  private retiredSockets = new Map<WebSocket, Rebuild[]>();
  /** The same for each stale `taken_over` dropped so far (§0 "Reviving"). */
  private droppedTakeovers: Rebuild[][] = [];

  get running(): boolean {
    return this.deadline !== null;
  }

  get replacing(): boolean {
    return this.rebuilding;
  }

  /** C12b. A later trigger does not move the deadline (C12). */
  start(): void {
    if (this.running || this.finished) return;
    this.deadlineAt = performance.now() + EPISODE_DEADLINE_MS;
    this.deadline = setTimeout(() => {
      if (this.owner) this.owner.onExpired();
      else this.finish(null);
    }, EPISODE_DEADLINE_MS);
  }

  /** C7: takes over the retired video connection, and its socket while that is open. */
  rebuildChosen(video: RTCPeerConnection, socket: WebSocket | null): void {
    if (this.finished) return;
    this.start();
    if (socket) this.retireSocket(socket, false);
    this.rebuilding = true;
    this.rebuildPending = true;
    this.handshakeBegun = false;
    this.rebuildFrom = socket;
    this.retiredVideo.push(video);
    const rebuild = { answered: false, videoAnswerOn: null, refused: false };
    this.rebuild = rebuild;
    for (const counting of [...this.retiredSockets.values(), ...this.droppedTakeovers]) {
      counting.push(rebuild);
    }
    this.armAttachDeadline();
  }

  /** A launch's or a rebuild's connections exist, and its first socket is next. */
  attachStarted(launch: boolean): void {
    this.attaching = true;
    if (!launch || this.launching) return;
    this.launching = true;
    this.quickRetries = LAUNCH_QUICK_RETRIES;
  }

  /** The host sent a frame on the socket in use, or a quiet re-attach stayed up. */
  attachProven(): void {
    this.attaching = false;
    this.launching = false;
    this.socketUnproven = false;
    this.failures = 0;
    this.quickRetries = 0;
    this.failuresBeforeOutage = null;
    this.tokenRefused = false;
    this.mintAtOnce = false;
  }

  mintFailed(): void {
    this.failuresBeforeOutage ??= this.failures;
  }

  /** The control plane or the host is back: the mints that failed while it was away say nothing
   *  about the attaches that follow. The attaches that failed before still count. */
  minted(): void {
    this.failures = this.failuresBeforeOutage ?? this.failures;
    this.failuresBeforeOutage = null;
  }

  /** C17c, `4401`: the first since a frame arrived is answered with a new token at once. */
  attachTokenRefused(): void {
    this.mintAtOnce = !this.tokenRefused;
    this.tokenRefused = true;
  }

  /** The wait before the next mint, after one more failure. */
  nextBackoff(): number {
    if (this.mintAtOnce) {
      this.mintAtOnce = false;
      return 0;
    }
    if (this.quickRetries > 0) {
      this.quickRetries--;
      return LAUNCH_QUICK_RETRY_MS;
    }
    const delay = Math.min(BACKOFF_BASE_MS * 2 ** this.failures++, BACKOFF_MAX_MS);
    const finalTry = this.running ? this.deadlineAt - FINAL_TRY_MS - performance.now() : 0;
    return finalTry > 0 ? Math.min(delay, finalTry) : delay;
  }

  /** §0 "Retired": a socket replaced by a re-attach, or whose handshake was abandoned.
   *  `attaching`: the current rebuild has had no frame on any socket, so what it answers it
   *  answers as a new peer on a later one. After that, a same-peer answer never counts. */
  retireSocket(socket: WebSocket, attaching: boolean): void {
    this.retiredSockets.set(socket, attaching && this.rebuild ? [this.rebuild] : []);
  }

  /** From here a `4410` on the retired socket can be this client's own displacement. */
  handshakeStarted(): void {
    this.handshakeBegun = true;
  }

  /** C17. */
  established(): void {
    this.rebuilding = false;
    this.rebuildFrom = null;
    this.clearAttachDeadline();
  }

  answerWritten(pc: "video" | "audio", socket: WebSocket): void {
    if (!this.rebuild) return;
    this.rebuild.answered = true;
    if (pc !== "video") return;
    this.rebuild.videoAnswerOn = socket;
    this.rebuild.refused = false;
  }

  /** `takeover_rate_limited` for video: it counts only for the last answer written on `socket`. */
  answerRefused(socket: WebSocket): void {
    const known = [...this.retiredSockets.values(), ...this.droppedTakeovers].flat();
    if (this.rebuild) known.push(this.rebuild);
    for (const rebuild of known) {
      if (rebuild.videoAnswerOn === socket) rebuild.refused = true;
    }
    if (this.droppedTakeovers.some((counting) => !isStale(counting))) this.owner?.onTakenOver();
  }

  /** C13. */
  mediaArrived(): void {
    this.droppedTakeovers = [];
    if (this.rebuild) this.rebuild.videoAnswerOn = null; // applied: no refusal is left to come
    const ended = this.running;
    this.endEpisode();
    if (ended) this.owner?.onMediaBack();
  }

  /** C11, and its exceptions C11b, C14b and C14d. */
  retiredSocketFrame(socket: WebSocket, msg: { type: string; code?: string; pc?: string }): void {
    const counting = this.retiredSockets.get(socket);
    if (!counting || this.finished) return;
    if (msg.type === "bye") {
      this.owner?.onHostBye();
    } else if (msg.type === "error" && msg.code === "taken_over") {
      if (isStale(counting)) this.droppedTakeovers.push([...counting]);
      else this.owner?.onTakenOver();
    } else if (
      msg.type === "error" &&
      msg.code === "takeover_rate_limited" &&
      (msg.pc ?? "video") === "video"
    ) {
      this.answerRefused(socket);
    }
  }

  /** C11b: a `4410` is another client's only on the socket this rebuild retired, and only
   *  before its first handshake. */
  retiredSocketClosed(socket: WebSocket, takenOver: boolean): void {
    this.retiredSockets.delete(socket);
    if (this.finished || !takenOver) return;
    if (this.rebuilding && !this.handshakeBegun && socket === this.rebuildFrom) {
      this.owner?.onTakenOver();
    }
  }

  /** The recovery is over for good: C11b, C14, C14b, C14c, C14d, C15b. */
  finish(verdict: RecoveryState | null): void {
    if (this.finished) return;
    this.finished = true;
    this.verdict = verdict;
    this.rebuilding = false;
    if (verdict?.phase === "superseded") this.rebuildFrom = null; // the session is another's
    this.endEpisode();
  }

  /** The page view is gone, or its session was left. A rebuild that never attached has no
   *  other socket to say `bye` on. */
  dispose(): void {
    this.endEpisode();
    if (this.rebuildFrom?.readyState === WebSocket.OPEN) {
      this.rebuildFrom.send(JSON.stringify({ type: "bye" }));
    }
    for (const socket of this.retiredSockets.keys()) socket.close();
    this.retiredSockets.clear();
    this.droppedTakeovers = [];
    this.rebuild = null;
    this.rebuildFrom = null;
    this.rebuilding = false;
    this.finished = false;
    this.verdict = null;
    this.attachProven();
  }

  /** Each rebuild has its own `R`. The next one is chosen as the last is abandoned, and has
   *  answered nothing either, so the record and the retired socket stay as they are (C17d). */
  private armAttachDeadline(): void {
    this.clearAttachDeadline();
    this.attachDeadline = setTimeout(() => {
      this.armAttachDeadline();
      this.owner?.onAttachExpired();
    }, REBUILD_BUDGET_MS);
  }

  private clearAttachDeadline(): void {
    if (this.attachDeadline !== null) clearTimeout(this.attachDeadline);
    this.attachDeadline = null;
  }

  private endEpisode(): void {
    if (this.deadline !== null) clearTimeout(this.deadline);
    this.deadline = null;
    this.rebuildPending = false;
    this.clearAttachDeadline();
    for (const pc of this.retiredVideo) pc.close();
    this.retiredVideo = [];
  }
}

/** §0 "Stale `taken_over`": a rebuild that counts has answered, and was not refused. */
function isStale(counting: Rebuild[]): boolean {
  return counting.some((r) => r.answered && !r.refused);
}
