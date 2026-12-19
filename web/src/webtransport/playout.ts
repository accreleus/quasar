// The display cushion for WebTransport video: decoded frames are shown at their capture time plus
// the fastest path delay of the last 1.5 s plus a cushion sized from the rolling p98 of transit
// excess, dequeued on requestAnimationFrame so presents align to vsync and the cushion tracks the
// real excess rather than a mean. On a clean link the cushion is 0 and a frame is shown on
// arrival, as before. Not used by PyroWave, whose stage presents its own textures.

import { median, percentile } from "../lib/stats";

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
/** Transit-excess threshold (ms) for diagnostic counting of high-excess frames (#1790). */
const EXCESS_HIGH_MS = 20;
/** Fixed capacity of the per-window inter-arrival gap ring (>4 s at 120 fps, zero per-frame alloc). */
const INTER_ARRIVAL_RING_SIZE = 512;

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

/** Buffer-input diagnostics for the playout cushion (#1790). */
export interface PlayoutDiagnostics {
  /** Current rolling p98 of transit excess over EXCESS_WINDOW_MS (ms), or null before any sample. */
  excessP98Ms: number | null;
  /** Current rolling p50 of transit excess over EXCESS_WINDOW_MS (ms), or null before any sample. */
  excessP50Ms: number | null;
  /** Current base offset (`offsets[0].offsetMs`, ms), or null before any frame. */
  baseOffsetMs: number | null;
  /** Change in `baseOffsetMs` since the previous window (ms/window), or null on the first window / before frames. */
  baseOffsetDeltaMs: number | null;
  /** Minimum `arrival - capture` offset (ms) observed in the window, or null when empty. */
  offsetMinMs: number | null;
  /** Maximum `arrival - capture` offset (ms) observed in the window, or null when empty. */
  offsetMaxMs: number | null;
  /** Non-keyframe frames with excess > 20 ms (cumulative on `diagnostics()`, per-window on `takeDiagnosticsWindow()`). */
  excessOver20msCount: number;
  /** Mean inter-arrival gap (ms) observed in the window, or null when fewer than two frames arrived. */
  interArrivalMeanMs: number | null;
  /** 95th percentile inter-arrival gap (ms) observed in the window, or null when fewer than two frames arrived. */
  interArrivalP95Ms: number | null;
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
  /** Cached rolling p98 of `excess` from the last `update()`, or null when `excess` is empty. */
  private lastExcessP98Ms: number | null = null;
  /** Cumulative count of non-keyframe frames whose transit excess exceeded EXCESS_HIGH_MS (#1790). */
  private excessOver20Total = 0;
  /** Per-window diagnostic accumulators, reset by `takeDiagnosticsWindow()` (and `reset()`). */
  private winOffsetMinMs = Infinity;
  private winOffsetMaxMs = -Infinity;
  private winExcessOver20 = 0;
  private winInterArrivalSumMs = 0;
  private winInterArrivalCount = 0;
  private readonly interArrivalRing = new Float64Array(INTER_ARRIVAL_RING_SIZE);
  private interArrivalRingHead = 0;
  private interArrivalRingLen = 0;
  /** `baseOffsetMs` captured at the previous `takeDiagnosticsWindow()`, for ms/window drift. */
  private prevWindowBaseOffsetMs: number | null = null;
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

  /** Current/cumulative buffer-input diagnostics without resetting per-window accumulators (#1790). */
  diagnostics(): PlayoutDiagnostics {
    const baseOffsetMs = this.offsets.length > 0 ? this.offsets[0].offsetMs : null;
    return {
      excessP98Ms: this.lastExcessP98Ms,
      excessP50Ms: this.excessP50(),
      baseOffsetMs,
      baseOffsetDeltaMs:
        baseOffsetMs !== null && this.prevWindowBaseOffsetMs !== null
          ? baseOffsetMs - this.prevWindowBaseOffsetMs
          : null,
      offsetMinMs: Number.isFinite(this.winOffsetMinMs) ? this.winOffsetMinMs : null,
      offsetMaxMs: Number.isFinite(this.winOffsetMaxMs) ? this.winOffsetMaxMs : null,
      excessOver20msCount: this.excessOver20Total,
      interArrivalMeanMs:
        this.winInterArrivalCount > 0 ? this.winInterArrivalSumMs / this.winInterArrivalCount : null,
      interArrivalP95Ms: this.interArrivalP95(),
    };
  }

  /** Reads and resets the per-window buffer-input diagnostics for a bench window (#1790). */
  takeDiagnosticsWindow(): PlayoutDiagnostics {
    const baseOffsetMs = this.offsets.length > 0 ? this.offsets[0].offsetMs : null;
    const baseOffsetDeltaMs =
      baseOffsetMs !== null && this.prevWindowBaseOffsetMs !== null
        ? baseOffsetMs - this.prevWindowBaseOffsetMs
        : null;
    const out: PlayoutDiagnostics = {
      excessP98Ms: this.lastExcessP98Ms,
      excessP50Ms: this.excessP50(),
      baseOffsetMs,
      baseOffsetDeltaMs,
      offsetMinMs: Number.isFinite(this.winOffsetMinMs) ? this.winOffsetMinMs : null,
      offsetMaxMs: Number.isFinite(this.winOffsetMaxMs) ? this.winOffsetMaxMs : null,
      excessOver20msCount: this.winExcessOver20,
      interArrivalMeanMs:
        this.winInterArrivalCount > 0 ? this.winInterArrivalSumMs / this.winInterArrivalCount : null,
      interArrivalP95Ms: this.interArrivalP95(),
    };
    if (baseOffsetMs !== null) this.prevWindowBaseOffsetMs = baseOffsetMs;
    this.resetDiagWindow();
    return out;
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
    this.rafDeltas = [];
    this.estimatedDisplayPeriodMs = null;
    this.lastExcessP98Ms = null;
    this.prevWindowBaseOffsetMs = null;
    this.resetDiagWindow();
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

  private resetDiagWindow(): void {
    this.winOffsetMinMs = Infinity;
    this.winOffsetMaxMs = -Infinity;
    this.winExcessOver20 = 0;
    this.winInterArrivalSumMs = 0;
    this.winInterArrivalCount = 0;
    this.interArrivalRingHead = 0;
    this.interArrivalRingLen = 0;
  }

  private excessP50(): number | null {
    if (this.excess.length === 0) return null;
    return percentile(this.excess.map((e) => e.excessMs), 50);
  }

  private interArrivalP95(): number | null {
    if (this.interArrivalRingLen === 0) return null;
    return percentile(Array.from(this.interArrivalRing.subarray(0, this.interArrivalRingLen)), 95);
  }

  private update(arrival: number, captureMs: number, keyframe: boolean): void {
    const offset = arrival - captureMs;
    if (offset < this.winOffsetMinMs) this.winOffsetMinMs = offset;
    if (offset > this.winOffsetMaxMs) this.winOffsetMaxMs = offset;
    while (this.offsets.length > 0 && this.offsets[this.offsets.length - 1].offsetMs >= offset) this.offsets.pop();
    this.offsets.push({ atMs: arrival, offsetMs: offset });
    while (this.offsets[0].atMs < arrival - BASE_WINDOW_MS) this.offsets.shift();
    if (this.last) {
      this.measured = true;
      const gapMs = arrival - this.last.arrivalMs;
      this.winInterArrivalSumMs += gapMs;
      this.winInterArrivalCount++;
      this.interArrivalRing[this.interArrivalRingHead] = gapMs;
      this.interArrivalRingHead = (this.interArrivalRingHead + 1) % INTER_ARRIVAL_RING_SIZE;
      if (this.interArrivalRingLen < INTER_ARRIVAL_RING_SIZE) this.interArrivalRingLen++;
      const d = gapMs - (captureMs - this.last.captureMs);
      this.jitterMs += (Math.abs(d) - this.jitterMs) / JITTER_SMOOTHING;
    }
    this.last = { arrivalMs: arrival, captureMs };
    const skipExcess = keyframe || this.afterKeyframe;
    this.afterKeyframe = keyframe;
    if (!skipExcess) {
      const excessMs = offset - this.offsets[0].offsetMs;
      this.excess.push({ atMs: arrival, excessMs });
      if (excessMs > EXCESS_HIGH_MS) {
        this.excessOver20Total++;
        this.winExcessOver20++;
      }
    }
    while (this.excess.length > MAX_EXCESS_SAMPLES || (this.excess.length > 0 && this.excess[0].atMs < arrival - EXCESS_WINDOW_MS)) {
      this.excess.shift();
    }
    const rawP98 = percentile(this.excess.map((e) => e.excessMs), EXCESS_PERCENTILE);
    this.lastExcessP98Ms = rawP98;
    const p98 = rawP98 ?? 0;
    const target = p98 <= DEADBAND_MS ? 0 : Math.min(this.maxCushionMs, p98);
    this.cushionMs = target > this.cushionMs ? target : Math.max(target, this.cushionMs - SHRINK_MS_PER_FRAME);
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
