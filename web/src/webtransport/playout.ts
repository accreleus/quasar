// The display cushion for WebTransport video: decoded frames are shown at their capture time plus
// the fastest path delay of the last 1.5 s plus a cushion sized from the rolling p98 of transit
// excess, dequeued on requestAnimationFrame so presents align to vsync and the cushion tracks the
// real excess rather than a mean. On a clean link the cushion is 0 and a frame is shown on
// arrival, as before. Not used by PyroWave, whose stage presents its own textures.

import { percentile } from "../lib/stats";

/** The cushion is this many frame intervals at most: 3 absorbs a late frame or two without
 *  adding the latency a viewer would notice before the stream stutters. */
const MAX_CUSHION_FRAMES = 3;
/** ... and never more than this, whatever the frame rate: 3 intervals at 30 fps is 100 ms. */
const MAX_CUSHION_MS = 50;
/** Transit-excess p98 at or below this stays 0, so a clean link pays no cushion (capture-to-present unchanged). */
const DEADBAND_MS = 2;
/** The cushion grows at once and shrinks this much per frame (about 6 ms/s at 120 fps). */
const SHRINK_MS_PER_FRAME = 0.05;
/** Frames waiting at once; a decoder holds few output frames, so more are dropped oldest first.
 *  Also bounds queued frames while a hidden tab pauses requestAnimationFrame. */
const MAX_QUEUED = 6;
/** The fastest path delay is the minimum over this window, so a delay that rises and stays up
 *  (bufferbloat, a route change) becomes the new base within it, and clock drift cannot pin it low. */
const BASE_WINDOW_MS = 1500;
/** Rolling window for the transit-excess p98 (2× BASE_WINDOW_MS: 180 frames at 60 fps, 360 at
 *  120 fps), wide enough for a stable 98th percentile (~3–7 tail samples) yet short enough to
 *  release the cushion within a few seconds once jitter clears. Excess is recorded at arrival
 *  against the current base; after a permanent +X ms delay step, the base catches up in 1.5 s,
 *  transition samples age out of this 3 s window, and the cushion then shrinks linearly at
 *  SHRINK_MS_PER_FRAME (~11 s total for a +20 ms step at 60 fps) — leaving delay drops at 0 ms
 *  and keeping steady-state RTT50J10 late frames at <= 2 %. */
const EXCESS_WINDOW_MS = 3000;
/** Hard cap on kept excess samples so a burst at one timestamp stays bounded in memory. */
const MAX_EXCESS_SAMPLES = 600;
/** Percentile of transit excess that sizes the cushion: leaves at most ~2 % of frames late. */
const EXCESS_PERCENTILE = 98;
/** A frame due within this is shown now: a timer cannot land closer, and would only add its own jitter. */
const TIMER_SLACK_MS = 1;
/** Nominal frame interval (ms) used before `setFps` is called or when fps is unknown. */
const DEFAULT_FRAME_MS = 1000 / 60;
/** Maximum age (in frame intervals) of the oldest due frame at which a two-frame rAF collision
 *  shows the oldest and keeps the second for the next tick instead of superseding. Absorbs a
 *  one-tick phase wobble without letting latency ratchet up, while staying below 2 frames (by
 *  more than TIMER_SLACK_MS at 60–120 fps) so sustained drift drops one frame at a time rather
 *  than waiting for a third due frame. */
const MAX_SLIP_FRAMES = 1.75;
/** Maximum wall-clock gap (in frame intervals) between consecutive rAF callbacks that still counts
 *  as a matched-or-faster display: absorbs main-thread rAF callback delay while rejecting 2:1 rate
 *  mismatches (e.g. 120 fps on 60 Hz) and missed-tick stalls. */
const MAX_RAF_GAP_FRAMES = 1.5;
/** RFC 3550 jitter smoothing (kept for arrivalJitterMs telemetry). */
const JITTER_SMOOTHING = 16;

const defaultRequestFrame = (fn: () => void): unknown =>
  typeof requestAnimationFrame === "function" ? requestAnimationFrame(() => fn()) : setTimeout(fn, 16);
const defaultCancelFrame = (id: unknown): void => {
  if (typeof cancelAnimationFrame === "function") cancelAnimationFrame(id as number);
  else clearTimeout(id as ReturnType<typeof setTimeout>);
};

export const SUPERSEDED_DROP_REASONS = [
  "three_or_more_due",
  "rate_gate",
  "age_bound",
  "not_in_raf",
  "inversion",
] as const;

export type SupersededDropReason = (typeof SUPERSEDED_DROP_REASONS)[number];

export type SupersededDropReasons = Record<SupersededDropReason, number>;

export interface PlayoutDrops {
  superseded: number;
  supersededByReason: SupersededDropReasons;
  overflow: number;
}

export function emptySupersededDropReasons(): SupersededDropReasons {
  return {
    three_or_more_due: 0,
    rate_gate: 0,
    age_bound: 0,
    not_in_raf: 0,
    inversion: 0,
  };
}

export interface PlayoutOptions {
  /** Shows the frame (and closes it). `inRaf` is true when called inside the playout's
   *  requestAnimationFrame callback (so the draw lands in the current rendering update). */
  show(frame: VideoFrame, captureUs: number, inRaf: boolean): void;
  now?: () => number;
  setTimer?: (fn: () => void, ms: number) => unknown;
  clearTimer?: (id: unknown) => void;
  /** Schedules a vsync-aligned dequeue when a cushion is in force; defaults to `requestAnimationFrame`. */
  requestFrame?: (fn: () => void) => unknown;
  /** Cancels a pending frame from `requestFrame`; defaults to `cancelAnimationFrame`. */
  cancelFrame?: (id: unknown) => void;
}

interface Queued {
  frame: VideoFrame;
  captureUs: number;
  dueMs: number;
}

export class Playout {
  private queue: Queued[] = [];
  private jitterMs = 0;
  private cushionMs = 0;
  /** Offsets (arrival − capture) over the base window, ascending: the head is the minimum. */
  private offsets: { atMs: number; offsetMs: number }[] = [];
  /** Transit excess (offset − fastest path offset) over the excess window, for the rolling p98. */
  private excess: { atMs: number; excessMs: number }[] = [];
  /** True when the previous pushed frame was a keyframe: its immediate follower is decoded right
   *  behind the larger IDR and excluded from the excess window too, so 1 Hz keyframes on a clean
   *  link never trip the cushion (#1790). */
  private afterKeyframe = false;
  /** Cumulative frames closed without being shown: superseded by a newer due frame, or evicted at MAX_QUEUED. */
  private supersededDrops = 0;
  private supersededByReason: SupersededDropReasons = emptySupersededDropReasons();
  private overflowDrops = 0;
  private measured = false;
  private last: { arrivalMs: number; captureMs: number } | null = null;
  private timer: unknown = null;
  private frame: unknown = null;
  /** Wall time (`now()`) of the previous in-rAF `pump()` call, for verifying display rate >= content rate. */
  private lastRafMs: number | null = null;
  private frameMs = DEFAULT_FRAME_MS;
  private maxCushionMs = MAX_CUSHION_MS;
  private readonly now: () => number;
  private readonly requestFrame: (fn: () => void) => unknown;
  private readonly cancelFrame: (id: unknown) => void;

  constructor(private readonly opts: PlayoutOptions) {
    this.now = opts.now ?? (() => performance.now());
    this.requestFrame = opts.requestFrame ?? defaultRequestFrame;
    this.cancelFrame = opts.cancelFrame ?? defaultCancelFrame;
  }

  /** The stream's frame rate, for the cushion's and slip's bounds; unknown (0) keeps the defaults. */
  setFps(fps: number): void {
    this.frameMs = fps > 0 ? 1000 / fps : DEFAULT_FRAME_MS;
    this.maxCushionMs = fps > 0 ? Math.min(MAX_CUSHION_MS, MAX_CUSHION_FRAMES * this.frameMs) : MAX_CUSHION_MS;
    this.cushionMs = Math.min(this.cushionMs, this.maxCushionMs);
  }

  /** Smoothed frame arrival jitter (ms): the transit time's change between consecutive frames;
   *  null until two frames have been measured. */
  arrivalJitterMs(): number | null {
    return this.measured ? this.jitterMs : null;
  }

  /** The cushion frames are held for beyond the path's fastest delay (ms). */
  cushion(): number {
    return this.cushionMs;
  }

  /** Cumulative client-side counts of frames closed without being shown (#1790). */
  drops(): PlayoutDrops {
    return {
      superseded: this.supersededDrops,
      supersededByReason: { ...this.supersededByReason },
      overflow: this.overflowDrops,
    };
  }

  /** A decoded frame, captured at `captureUs` on the agent's clock; the playout owns and closes it.
   *  `keyframe` marks an IDR frame so keyframe size and its immediate follower do not inflate the cushion. */
  push(frame: VideoFrame, captureUs: number, keyframe = false): void {
    const arrival = this.now();
    const captureMs = captureUs / 1000;
    this.update(arrival, captureMs, keyframe);
    // No cushion, nothing waiting: shown on arrival, with no timer or rAF in the path (a clean link).
    if (this.cushionMs === 0 && this.queue.length === 0) return this.opts.show(frame, captureUs, false);
    this.queue.push({ frame, captureUs, dueMs: captureMs + this.offsets[0].offsetMs + this.cushionMs });
    while (this.queue.length > MAX_QUEUED) {
      this.queue.shift()?.frame.close();
      this.overflowDrops++;
    }
    if (this.cushionMs > 0) {
      this.scheduleFrame();
    } else {
      this.pump(false);
    }
  }

  /** Drops what is waiting and forgets the path: after a reconnect, a hidden tab or a new configuration. */
  reset(): void {
    this.clear();
    this.offsets = [];
    this.excess = [];
    this.afterKeyframe = false;
    this.measured = false;
    this.last = null;
    this.jitterMs = 0;
    this.cushionMs = 0;
  }

  close(): void {
    this.clear();
  }

  private clear(): void {
    if (this.timer !== null) (this.opts.clearTimer ?? clearTimeout)(this.timer as never);
    this.timer = null;
    if (this.frame !== null) this.cancelFrame(this.frame);
    this.frame = null;
    this.lastRafMs = null;
    for (const q of this.queue) q.frame.close();
    this.queue = [];
  }

  private update(arrival: number, captureMs: number, keyframe: boolean): void {
    const offset = arrival - captureMs;
    while (this.offsets.length > 0 && this.offsets[this.offsets.length - 1].offsetMs >= offset) this.offsets.pop();
    this.offsets.push({ atMs: arrival, offsetMs: offset });
    while (this.offsets[0].atMs < arrival - BASE_WINDOW_MS) this.offsets.shift();
    if (this.last) {
      this.measured = true;
      const d = arrival - this.last.arrivalMs - (captureMs - this.last.captureMs);
      this.jitterMs += (Math.abs(d) - this.jitterMs) / JITTER_SMOOTHING;
    }
    this.last = { arrivalMs: arrival, captureMs };
    const skipExcess = keyframe || this.afterKeyframe;
    this.afterKeyframe = keyframe;
    if (!skipExcess) {
      const excessMs = offset - this.offsets[0].offsetMs;
      this.excess.push({ atMs: arrival, excessMs });
    }
    while (this.excess.length > MAX_EXCESS_SAMPLES || (this.excess.length > 0 && this.excess[0].atMs < arrival - EXCESS_WINDOW_MS)) {
      this.excess.shift();
    }
    const p98 = percentile(this.excess.map((e) => e.excessMs), EXCESS_PERCENTILE) ?? 0;
    const target = p98 <= DEADBAND_MS ? 0 : Math.min(this.maxCushionMs, p98);
    this.cushionMs = target > this.cushionMs ? target : Math.max(target, this.cushionMs - SHRINK_MS_PER_FRAME);
  }

  private scheduleFrame(): void {
    if (this.frame !== null) return;
    if (this.timer !== null) {
      (this.opts.clearTimer ?? clearTimeout)(this.timer as never);
      this.timer = null;
    }
    this.frame = this.requestFrame(() => {
      this.frame = null;
      this.pump(true);
    });
  }

  /** Shows a due frame, then waits for the next. On rAF ticks when the display is at least as fast
   *  as the content, a two-frame collision whose oldest frame is within MAX_SLIP_FRAMES shows the
   *  oldest and leaves the second for the next tick (phase-boundary slip, not real lag); faster
   *  content on a slower display, deeper backlogs, or overdue frames supersede to the newest due
   *  frame so cadence stays even and latency returns to the cushion. */
  private pump(inRaf: boolean): void {
    if (this.timer !== null) (this.opts.clearTimer ?? clearTimeout)(this.timer as never);
    this.timer = null;
    if (this.frame !== null) {
      this.cancelFrame(this.frame);
      this.frame = null;
    }
    const rawNow = this.now();
    const now = rawNow + TIMER_SLACK_MS;
    const prevRafMs = this.lastRafMs;
    this.lastRafMs = inRaf ? rawNow : null;
    let newest = -1;
    for (let i = 0; i < this.queue.length; i++) if (this.queue[i].dueMs <= now) newest = i;
    if (newest >= 0) {
      const oldest = this.queue[0];
      if (
        inRaf &&
        this.cushionMs > 0 &&
        newest === 1 &&
        prevRafMs !== null &&
        rawNow - prevRafMs <= MAX_RAF_GAP_FRAMES * this.frameMs &&
        oldest.dueMs <= now &&
        rawNow - oldest.dueMs <= MAX_SLIP_FRAMES * this.frameMs
      ) {
        this.queue.shift();
        this.opts.show(oldest.frame, oldest.captureUs, inRaf);
      } else {
        const due = this.queue.splice(0, newest + 1);
        const superseded = due.length - 1;
        if (superseded > 0) {
          const reason = this.supersededReason(inRaf, newest, prevRafMs, rawNow, now, oldest.dueMs);
          for (const q of due.slice(0, -1)) q.frame.close();
          this.supersededDrops += superseded;
          this.supersededByReason[reason] += superseded;
        }
        const shown = due[due.length - 1];
        this.opts.show(shown.frame, shown.captureUs, inRaf);
      }
    }
    if (this.queue.length > 0) {
      if (this.cushionMs > 0) {
        this.scheduleFrame();
      } else {
        const wait = Math.max(0, this.queue[0].dueMs - now);
        this.timer = (this.opts.setTimer ?? setTimeout)(() => this.pump(false), wait);
      }
    }
  }

  /** Classifies why `pump()` superseded `newest >= 1` frames instead of slipping the oldest. */
  private supersededReason(
    inRaf: boolean,
    newest: number,
    prevRafMs: number | null,
    rawNow: number,
    now: number,
    oldestDueMs: number,
  ): SupersededDropReason {
    if (!inRaf || this.cushionMs <= 0) return "not_in_raf";
    if (newest >= 2) return "three_or_more_due";
    if (prevRafMs === null || rawNow - prevRafMs > MAX_RAF_GAP_FRAMES * this.frameMs) return "rate_gate";
    if (oldestDueMs > now) return "inversion";
    return "age_bound";
  }
}
