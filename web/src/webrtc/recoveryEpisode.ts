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

interface Rebuild {
  answered: boolean;
  /** The socket its video connection's last answer was written on. */
  videoAnswerOn: WebSocket | null;
  /** The host refused that answer (`takeover_rate_limited`, amendment 42). */
  refused: boolean;
}

/** The runtime that currently acts for the page view. */
export interface EpisodeOwner {
  onExpired(): void;
  onTakenOver(): void;
  onHostBye(): void;
}

export class RecoveryEpisode {
  owner: EpisodeOwner | null = null;
  /** No later runtime may attach: the recovery failed, or the session ended or moved. */
  finished = false;
  /** What a runtime that starts after {@link finish} shows. */
  verdict: RecoveryState | null = null;

  private deadline: ReturnType<typeof setTimeout> | null = null;
  private rebuilding = false;
  private handshakeBegun = false;
  private retiredVideo: RTCPeerConnection[] = [];
  private rebuilds: Rebuild[] = [];
  /** Retired sockets still open, by the index of the rebuild that retired each. */
  private retiredSockets = new Map<WebSocket, number>();
  /** Stale `taken_over`s dropped so far, by the same index (§0 "Reviving"). */
  private droppedTakeovers: number[] = [];

  get running(): boolean {
    return this.deadline !== null;
  }

  get replacing(): boolean {
    return this.rebuilding;
  }

  /** C12b. A later trigger does not move the deadline (C12). */
  start(): void {
    if (this.running || this.finished) return;
    this.deadline = setTimeout(() => this.owner?.onExpired(), EPISODE_DEADLINE_MS);
  }

  /** C7: takes over the retired video connection, and its socket while that is open. */
  rebuildChosen(video: RTCPeerConnection, socket: WebSocket | null): void {
    if (this.finished) return;
    this.start();
    this.rebuilding = true;
    this.handshakeBegun = false;
    this.retiredVideo.push(video);
    if (socket) this.retiredSockets.set(socket, this.rebuilds.length);
    this.rebuilds.push({ answered: false, videoAnswerOn: null, refused: false });
  }

  /** From here a `4410` on the retired socket can be this client's own displacement. */
  handshakeStarted(): void {
    this.handshakeBegun = true;
  }

  /** C17. */
  established(): void {
    this.rebuilding = false;
  }

  answerWritten(pc: "video" | "audio", socket: WebSocket): void {
    const rebuild = this.rebuilds.at(-1);
    if (!rebuild) return;
    rebuild.answered = true;
    if (pc !== "video") return;
    rebuild.videoAnswerOn = socket;
    rebuild.refused = false;
  }

  /** `takeover_rate_limited` for video: it counts only for the last answer written on `socket`. */
  answerRefused(socket: WebSocket): void {
    for (const rebuild of this.rebuilds) {
      if (rebuild.videoAnswerOn === socket) rebuild.refused = true;
    }
    if (this.droppedTakeovers.some((index) => !this.isStale(index))) this.owner?.onTakenOver();
  }

  /** C13. */
  mediaArrived(): void {
    this.droppedTakeovers = [];
    this.endEpisode();
  }

  /** C11, and its exceptions C11b, C14b and C14d. */
  retiredSocketFrame(socket: WebSocket, msg: { type: string; code?: string; pc?: string }): void {
    const index = this.retiredSockets.get(socket);
    if (index === undefined || this.finished) return;
    if (msg.type === "bye") {
      this.owner?.onHostBye();
    } else if (msg.type === "error" && msg.code === "taken_over") {
      if (this.isStale(index)) this.droppedTakeovers.push(index);
      else this.owner?.onTakenOver();
    } else if (
      msg.type === "error" &&
      msg.code === "takeover_rate_limited" &&
      (msg.pc ?? "video") === "video"
    ) {
      this.answerRefused(socket);
    }
  }

  /** C11b: a `4410` is another client's only before this rebuild's first handshake. */
  retiredSocketClosed(socket: WebSocket, takenOver: boolean): void {
    const index = this.retiredSockets.get(socket);
    this.retiredSockets.delete(socket);
    if (this.finished || !takenOver) return;
    if (this.rebuilding && !this.handshakeBegun && index === this.rebuilds.length - 1) {
      this.owner?.onTakenOver();
    }
  }

  /** The recovery is over for good: C11b, C14, C14b, C14c, C14d, C15b. */
  finish(verdict: RecoveryState | null): void {
    if (this.finished) return;
    this.finished = true;
    this.verdict = verdict;
    this.rebuilding = false;
    this.endEpisode();
  }

  /** The page view is gone, or its session was left. */
  dispose(): void {
    this.endEpisode();
    for (const socket of this.retiredSockets.keys()) socket.close();
    this.retiredSockets.clear();
    this.rebuilds = [];
    this.droppedTakeovers = [];
    this.rebuilding = false;
    this.finished = false;
    this.verdict = null;
  }

  /** §0 "Stale `taken_over`": a rebuild that came after the socket was retired has answered,
   *  and that answer was not refused. */
  private isStale(index: number): boolean {
    return this.rebuilds.slice(index).some((r) => r.answered && !r.refused);
  }

  private endEpisode(): void {
    if (this.deadline !== null) clearTimeout(this.deadline);
    this.deadline = null;
    for (const pc of this.retiredVideo) pc.close();
    this.retiredVideo = [];
  }
}
