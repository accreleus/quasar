// The display cushion for WebTransport video: decoded frames are shown at their capture time plus
// the fastest path delay of the last 1.5 s plus a cushion sized from the rolling p98 of transit
// excess, dequeued on requestAnimationFrame so presents align to vsync and the cushion tracks the
// real excess rather than a mean. On a clean link (p98 within the frame-period-scaled deadband,
// with hysteresis between half a frame to engage and a third of a frame to release) the cushion is
// 0 and a frame is shown on arrival, as before. Not used by PyroWave, whose stage presents its own
// textures.

import { median, percentile } from "../lib/stats";

/** The cushion is this many frame intervals at most: 3 absorbs a late frame or two without
 *  adding the latency a viewer would notice before the stream stutters. */
const MAX_CUSHION_FRAMES = 3;
/** ... and never more than this, whatever the frame rate: 3 intervals at 30 fps is 100 ms. */
const MAX_CUSHION_MS = 50;
/** Excess below half a frame cannot be told apart from vsync quantisation, and the rAF path costs up to a refresh (#1790). */
const ENGAGE_FRAMES = 1 / 2;
/** Lower release bound so a p98 hovering at the engage edge does not flap between paths. */
const RELEASE_FRAMES = 1 / 3;
/** Floor shrink rate (3 ms/s at any frame rate: 0.05 ms/frame at 60 fps, 0.025 ms/frame at 120 fps) once the gap is small, so decay reaches exact 0. */
const SHRINK_MS_PER_S = 3;
/** A cushion far above its target closes the gap with this time constant, so a one-off spike costs seconds, not 17 s (#1790). */
const SHRINK_TAU_MS = 1000;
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
 *  transition samples age out of this 3 s window, and the cushion then decays toward its target
 *  with time constant SHRINK_TAU_MS and floor SHRINK_MS_PER_S (~7.5 s total for a +20 ms step
 *  at 60 fps) — leaving delay drops at 0 ms and keeping steady-state RTT50J10 late frames at <= 2 %. */
const EXCESS_WINDOW_MS = 3000;
/** #1790 S1: an early spike must not lock in the release band; release hysteresis expires after two excess windows without an engage-band crossing. */
const RELEASE_HOLD_MS = 2 * EXCESS_WINDOW_MS;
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
/** Consecutive empty-queue rAF ticks to coast while a cushion is in force, keeping the
 *  consecutive-tick rAF chain unbroken across routine 1–2 tick queue drains (e.g. a cushion just
 *  under one refresh period) while still releasing rAF promptly when a stream stops. */
const IDLE_RAF_TICKS = 8;
/** Rolling window of consecutive rAF timestamp deltas (ms) for the median display refresh period. */
const DISPLAY_PERIOD_WINDOW = 11;
/** Plausible single-refresh interval bounds (ms): 1000 Hz down to >10 Hz. Deltas outside this
 *  range (duplicate timestamps, stalls, hidden tabs) are ignored so they never corrupt the
 *  display period estimate. */
const MIN_DISPLAY_PERIOD_MS = 1;
const MAX_DISPLAY_PERIOD_MS = 100;
/** RFC 3550 jitter smoothing (kept for arrivalJitterMs telemetry). */
const JITTER_SMOOTHING = 16;

const defaultRequestFrame = (fn: (rafMs: number) => void): unknown =>
  typeof requestAnimationFrame === "function"
    ? requestAnimationFrame(fn)
    : setTimeout(() => fn(performance.now()), 16);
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
  /** Schedules a vsync-aligned dequeue when a cushion is in force; defaults to `requestAnimationFrame`.
   *  Passes the rAF callback's timestamp (`DOMHighResTimeStamp`, same clock as `now()`). */
  requestFrame?: (fn: (rafMs: number) => void) => unknown;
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
  private lastEngageAtMs = -Infinity;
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
  /** rAF timestamp of the immediately preceding tick in an unbroken rAF chain, or null when the
   *  pending rAF was not scheduled directly from the prior rAF tick. */
  private chainRafMs: number | null = null;
  /** Consecutive empty-queue rAF ticks elapsed while coasting with an active cushion. */
  private idleRafTicks = 0;
  /** Recent consecutive-tick rAF timestamp deltas (ms), bounded to DISPLAY_PERIOD_WINDOW. */
  private rafDeltas: number[] = [];
  /** Cached median of `rafDeltas` (ms), or null until a consecutive rAF tick pair is observed. */
  private estimatedDisplayPeriodMs: number | null = null;
  private closed = false;
  private frameMs = DEFAULT_FRAME_MS;
  private maxCushionMs = MAX_CUSHION_MS;
  private readonly now: () => number;
  private readonly requestFrame: (fn: (rafMs: number) => void) => unknown;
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

  /** Estimated display refresh period (ms) from consecutive rAF timestamps, or null until measured. */
  displayPeriodMs(): number | null {
    return this.estimatedDisplayPeriodMs;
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
    if (this.cushionMs === 0 && this.queue.length === 0) {
      this.cancelPendingFrame();
      return this.opts.show(frame, captureUs, false);
    }
    this.queue.push({ frame, captureUs, dueMs: captureMs + this.offsets[0].offsetMs + this.cushionMs });
    while (this.queue.length > MAX_QUEUED) {
      this.queue.shift()?.frame.close();
      this.overflowDrops++;
    }
    this.idleRafTicks = 0;
    if (this.cushionMs > 0) {
      this.scheduleFrame(null);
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
    this.lastEngageAtMs = -Infinity;
    this.rafDeltas = [];
    this.estimatedDisplayPeriodMs = null;
  }

  close(): void {
    this.closed = true;
    this.clear();
  }

  private cancelPendingFrame(): void {
    if (this.frame !== null) {
      this.cancelFrame(this.frame);
      this.frame = null;
    }
    this.chainRafMs = null;
    this.idleRafTicks = 0;
  }

  private clear(): void {
    if (this.timer !== null) (this.opts.clearTimer ?? clearTimeout)(this.timer as never);
    this.timer = null;
    this.cancelPendingFrame();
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
    const quantum = Math.min(this.frameMs, DEFAULT_FRAME_MS); // shortcut: assumes a ≥60 Hz display; use the measured display period if 30 Hz panels matter
    const engageBand = ENGAGE_FRAMES * quantum;
    if (p98 > engageBand) this.lastEngageAtMs = arrival;
    const holdRelease = this.cushionMs > 0 && arrival - this.lastEngageAtMs <= RELEASE_HOLD_MS;
    const band = holdRelease ? RELEASE_FRAMES * quantum : engageBand;
    const target = p98 <= band ? 0 : Math.min(this.maxCushionMs, p98);
    const gap = this.cushionMs - target;
    const floor = (SHRINK_MS_PER_S * this.frameMs) / 1000;
    this.cushionMs =
      gap <= 0
        ? target
        : this.cushionMs - Math.min(gap, Math.max(floor, (gap * this.frameMs) / SHRINK_TAU_MS));
  }

  private recordDisplayPeriod(dt: number): void {
    if (dt < MIN_DISPLAY_PERIOD_MS || dt >= MAX_DISPLAY_PERIOD_MS) return;
    this.rafDeltas.push(dt);
    if (this.rafDeltas.length > DISPLAY_PERIOD_WINDOW) this.rafDeltas.shift();
    this.estimatedDisplayPeriodMs = median(this.rafDeltas);
  }

  private scheduleFrame(prevRafMs: number | null): void {
    if (this.frame !== null) return;
    if (this.timer !== null) {
      (this.opts.clearTimer ?? clearTimeout)(this.timer as never);
      this.timer = null;
    }
    this.chainRafMs = prevRafMs;
    this.frame = this.requestFrame((rafMs) => {
      this.frame = null;
      const ts = typeof rafMs === "number" && Number.isFinite(rafMs) ? rafMs : this.now();
      const prev = this.chainRafMs;
      this.chainRafMs = null;
      if (prev !== null) this.recordDisplayPeriod(ts - prev);
      this.pump(true, ts);
    });
  }

  /** Shows a due frame, then waits for the next. On rAF ticks when the measured display refresh
   *  period is at least as fast as the content, a two-frame collision whose oldest frame is within
   *  MAX_SLIP_FRAMES shows the oldest and leaves the second for the next tick (phase-boundary slip,
   *  not real lag); faster content on a slower display, deeper backlogs, or overdue frames
   *  supersede to the newest due frame so cadence stays even and latency returns to the cushion. */
  private pump(inRaf: boolean, rafMs?: number): void {
    if (this.timer !== null) (this.opts.clearTimer ?? clearTimeout)(this.timer as never);
    this.timer = null;
    if (this.frame !== null) {
      this.cancelPendingFrame();
    }
    const rawNow = inRaf && rafMs !== undefined ? rafMs : this.now();
    const now = rawNow + TIMER_SLACK_MS;
    const displayFastEnough =
      this.estimatedDisplayPeriodMs !== null &&
      this.estimatedDisplayPeriodMs <= this.frameMs + TIMER_SLACK_MS;
    let newest = -1;
    for (let i = 0; i < this.queue.length; i++) if (this.queue[i].dueMs <= now) newest = i;
    if (newest >= 0) {
      const oldest = this.queue[0];
      if (
        inRaf &&
        this.cushionMs > 0 &&
        newest === 1 &&
        displayFastEnough &&
        oldest.dueMs <= now &&
        rawNow - oldest.dueMs <= MAX_SLIP_FRAMES * this.frameMs
      ) {
        this.queue.shift();
        this.opts.show(oldest.frame, oldest.captureUs, inRaf);
      } else {
        const due = this.queue.splice(0, newest + 1);
        const superseded = due.length - 1;
        if (superseded > 0) {
          const reason = this.supersededReason(inRaf, newest, displayFastEnough, now, oldest.dueMs);
          for (const q of due.slice(0, -1)) q.frame.close();
          this.supersededDrops += superseded;
          this.supersededByReason[reason] += superseded;
        }
        const shown = due[due.length - 1];
        this.opts.show(shown.frame, shown.captureUs, inRaf);
      }
    }
    if (this.closed) return;
    if (this.queue.length > 0) {
      this.idleRafTicks = 0;
      if (this.cushionMs > 0) {
        this.scheduleFrame(inRaf ? rawNow : null);
      } else {
        const wait = Math.max(0, this.queue[0].dueMs - now);
        this.timer = (this.opts.setTimer ?? setTimeout)(() => this.pump(false), wait);
      }
    } else if (inRaf && this.cushionMs > 0 && this.idleRafTicks < IDLE_RAF_TICKS) {
      this.idleRafTicks++;
      this.scheduleFrame(rawNow);
    }
  }

  /** Classifies why `pump()` superseded `newest >= 1` frames instead of slipping the oldest. */
  private supersededReason(
    inRaf: boolean,
    newest: number,
    displayFastEnough: boolean,
    now: number,
    oldestDueMs: number,
  ): SupersededDropReason {
    if (!inRaf || this.cushionMs <= 0) return "not_in_raf";
    if (newest >= 2) return "three_or_more_due";
    if (!displayFastEnough) return "rate_gate";
    if (oldestDueMs > now) return "inversion";
    return "age_bound";
  }
}
