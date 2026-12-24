import { describe, expect, it } from "vitest";
import { median } from "../lib/stats";
import { summarizePresentWindow } from "../webrtc/presentCadence";
import {
  emptySupersededDropReasons,
  Playout,
  SUPERSEDED_DROP_REASONS,
  type SupersededDropReasons,
} from "./playout";

const sumSupersededReasons = (r: SupersededDropReasons): number =>
  SUPERSEDED_DROP_REASONS.reduce((acc, key) => acc + r[key], 0);

const FRAME_MS = 1000 / 120;
const FRAME_60_MS = 1000 / 60;

/** A fake frame; `closes` counts the playout giving it up without showing it, `shows` its being shown. */
type FakeFrame = VideoFrame & { closed: boolean; closes: number; shows: number; shownAt: number };
const fakeFrame = (): FakeFrame => {
  const f = { closed: false, closes: 0, shows: 0, shownAt: NaN, close: () => void ((f.closed = true), f.closes++) };
  return f as unknown as FakeFrame;
};
/** Every frame was shown exactly once or closed exactly once, never both and never neither. */
const exactlyOnce = (frames: FakeFrame[]) =>
  expect(frames.filter((f) => f.shows + f.closes !== 1 || f.shows > 1 || f.closes > 1)).toHaveLength(0);

interface RunOptions {
  /** Display refresh period in ms (defaults to 1000 / fps). */
  rafPeriodMs?: number;
  /** Origin of the display vsync grid in ms (defaults to the first frame's arrival). */
  rafOriginMs?: number;
  /** Seeded uniform callback delay in [0, rafJitterMs) ms simulating main-thread rAF lateness. */
  rafJitterMs?: number;
  /** Marks which frame indices are keyframes (defaults to none). */
  isKeyframe?: (i: number) => boolean;
}

/**
 * Runs a stream through a Playout on a fake clock. `arrivals` are (wall ms, capture ms) pairs in
 * arrival order; returns when each frame was shown. Timers and display rAF ticks fire in order
 * between arrivals.
 */
function run(arrivals: [number, number][], fps = 120, opts: RunOptions = {}) {
  let clock = 0;
  const rafPeriod = opts.rafPeriodMs ?? (fps > 0 ? 1000 / fps : 1000 / 60);
  const rafOrigin = opts.rafOriginMs ?? arrivals[0]?.[0] ?? 0;
  const events: { at: number; rafTs?: number; fn: (rafMs?: number) => void; id: number; kind: "timer" | "raf"; tick?: number }[] = [];
  let nextId = 1;
  let timerCalls = 0;
  let rafCalls = 0;
  let currentRafTick: number | null = null;
  const shown: number[] = [];
  const shownCaptureUs: number[] = [];
  const shownInRaf: boolean[] = [];
  const shownInRafArg: boolean[] = [];
  const shownTick: (number | null)[] = [];
  const frames: FakeFrame[] = [];
  // rate_gate drops made while the display period was still unmeasured (a cold first rAF tick).
  let coldRateGate = 0;
  const p: Playout = new Playout({
    show: (f, captureUs, inRaf) => {
      if (p.displayPeriodMs() === null) coldRateGate = p.drops().supersededByReason.rate_gate;
      (f as FakeFrame).shows++;
      (f as FakeFrame).shownAt = clock;
      shown.push(clock);
      shownCaptureUs.push(captureUs);
      shownInRaf.push(currentRafTick !== null);
      shownInRafArg.push(inRaf);
      shownTick.push(currentRafTick);
    },
    now: () => clock,
    setTimer: (fn, ms) => {
      timerCalls++;
      const id = nextId++;
      events.push({ at: clock + ms, fn: () => fn(), id, kind: "timer" });
      return id;
    },
    clearTimer: (id) => {
      const i = events.findIndex((t) => t.id === id && t.kind === "timer");
      if (i >= 0) events.splice(i, 1);
    },
    requestFrame: (fn) => {
      rafCalls++;
      const id = nextId++;
      // Next vsync strictly after `clock` (with 1e-9 epsilon so a tick at `k * period` advances to `k + 1`).
      const k = Math.floor((clock - rafOrigin) / rafPeriod + 1e-9) + 1;
      const rafTs = rafOrigin + k * rafPeriod;
      const delay = opts.rafJitterMs ? noise(k + 911) * opts.rafJitterMs : 0;
      events.push({ at: rafTs + delay, rafTs, fn: (ts) => fn(ts!), id, kind: "raf", tick: k });
      return id;
    },
    cancelFrame: (id) => {
      const i = events.findIndex((t) => t.id === id && t.kind === "raf");
      if (i >= 0) events.splice(i, 1);
    },
  });
  p.setFps(fps);
  const fire = (until: number) => {
    for (;;) {
      events.sort((a, b) => a.at - b.at);
      const t = events[0];
      if (!t || t.at > until) return;
      events.shift();
      clock = Math.max(clock, t.at);
      currentRafTick = t.kind === "raf" ? (t.tick ?? null) : null;
      try {
        t.fn(t.rafTs);
      } finally {
        currentRafTick = null;
      }
    }
  };
  let maxCushion = 0;
  const cushions: number[] = [];
  const rafCallsAfterPush: number[] = [];
  for (let idx = 0; idx < arrivals.length; idx++) {
    const [at, captureMs] = arrivals[idx];
    fire(at);
    clock = at;
    const f = fakeFrame();
    frames.push(f);
    p.push(f, captureMs * 1000, opts.isKeyframe?.(idx) ?? false);
    const c = p.cushion();
    cushions.push(c);
    rafCallsAfterPush.push(rafCalls);
    maxCushion = Math.max(maxCushion, c);
  }
  fire(Infinity);
  return {
    shown,
    shownCaptureUs,
    shownInRaf,
    shownInRafArg,
    shownTick,
    frames,
    p,
    maxCushion,
    cushions,
    rafCallsAfterPush,
    coldRateGate,
    timerCalls,
    rafCalls,
    endClock: () => clock,
  };
}

/** Frames captured every `frameMs`, arriving after a transit time from `transit(i)`, in capture order. */
function stream(n: number, transit: (i: number) => number, from = 0, frameMs = FRAME_MS): [number, number][] {
  const out: [number, number][] = [];
  let lastArrival = 0;
  for (let i = 0; i < n; i++) {
    const capture = 1_000_000 + (from + i) * frameMs;
    const arrival = Math.max(lastArrival, capture + transit(from + i));
    out.push([arrival, capture]);
    lastArrival = arrival;
  }
  return out;
}

/** Deterministic noise in [0, 1). */
const noise = (i: number) => {
  const x = Math.sin(i * 12.9898) * 43758.5453;
  return x - Math.floor(x);
};

/** Deterministic standard normal sample via Box-Muller from `noise`. */
const normal = (i: number) => {
  const u1 = Math.max(1e-7, noise(i * 2 + 1));
  const u2 = noise(i * 2 + 2);
  return Math.sqrt(-2 * Math.log(u1)) * Math.cos(2 * Math.PI * u2);
};

/**
 * Synthetic RTT 50 ms + 10 ms jitter (60 fps): correlated normal transit around 50 ms (σ = 5 ms,
 * ±2σ = ±10 ms, ρ = 0.45), matching the lab shape where RFC 3550 (3 × jitter − 2) yields ~12 ms
 * and leaves ~43–50 % of frames arriving after their due time. Optional 1 Hz keyframe excess
 * (`kfMs`, `nextMs`) models IDR wire + decode time (AMD-like +3/+2.5 ms or NVIDIA-like +38 ms span).
 */
function rtt50J10Stream(n: number, kfMs = 0, nextMs = 0): [number, number][] {
  const transits: number[] = [];
  const rho = 0.45;
  const sigma = 5;
  const scale = Math.sqrt(1 - rho * rho);
  let state = 0;
  for (let i = 0; i < n; i++) {
    state = rho * state + scale * normal(i + 17);
    let t = Math.max(25, 50 + sigma * state);
    if (kfMs > 0 && i % 60 === 0) t += kfMs;
    else if (nextMs > 0 && i % 60 === 1) t += nextMs;
    transits.push(t);
  }
  return stream(n, (i) => transits[i], 0, FRAME_60_MS);
}

/** Computes each frame's transit excess against the 1.5 s rolling minimum, matching playout.ts. */
function transitExcesses(arrivals: [number, number][]): number[] {
  const offsets: { atMs: number; offsetMs: number }[] = [];
  return arrivals.map(([at, captureMs]) => {
    const offset = at - captureMs;
    while (offsets.length > 0 && offsets[offsets.length - 1].offsetMs >= offset) offsets.pop();
    offsets.push({ atMs: at, offsetMs: offset });
    while (offsets[0].atMs < at - 1500) offsets.shift();
    return offset - offsets[0].offsetMs;
  });
}

/** One frame in six is held up 10 to 20 ms: a bumpy link. */
const bumpy = (i: number) => 20 + noise(i) * 2 + (noise(i + 7919) < 1 / 6 ? 10 + noise(i + 104729) * 10 : 0);

const intervals = (times: number[]) => times.slice(1).map((t, i) => t - times[i]);
const longFrames = (times: number[]) => summarizePresentWindow(intervals(times), null, 120).longFrames ?? 0;

describe("Playout", () => {
  it("shows every frame the moment it arrives on a clean link", () => {
    const a = stream(600, (i) => 20 + noise(i) * 0.3);
    const { shown, maxCushion, timerCalls, rafCalls } = run(a);
    expect(maxCushion).toBe(0);
    expect(timerCalls).toBe(0);
    expect(rafCalls).toBe(0);
    expect(shown).toEqual(a.map(([at]) => at));
  });

  it("uses no timer or rAF on a clean link with ordinary sub-millisecond noise", () => {
    let clock = 0;
    let timers = 0;
    let rafs = 0;
    let shown = 0;
    const shownAt: number[] = [];
    const expectedAt: number[] = [];
    const p = new Playout({
      show: () => {
        shown++;
        shownAt.push(clock);
      },
      now: () => clock,
      setTimer: () => ++timers,
      clearTimer: () => {},
      requestFrame: () => ++rafs,
      cancelFrame: () => {},
    });
    p.setFps(120);
    for (let i = 0; i < 600; i++) {
      // The fastest frame first, so every later one is a little after its due time's base.
      clock = 20 + i * FRAME_MS + (i === 0 ? 0 : 0.2 + 0.3 * Math.sin(i));
      expectedAt.push(clock);
      p.push(fakeFrame(), i * FRAME_MS * 1000);
    }
    expect(shown).toBe(600);
    expect(timers).toBe(0);
    expect(rafs).toBe(0);
    expect(p.cushion()).toBe(0);
    expect(shownAt).toEqual(expectedAt);
  });

  it("gives a bumpy link fewer long frames than showing frames as they arrive, within a bound", () => {
    const a = stream(600, bumpy);
    const asArrived = a.map(([at]) => at);
    const { shown, maxCushion } = run(a);
    expect(longFrames(asArrived)).toBeGreaterThan(10);
    expect(longFrames(shown)).toBeLessThan(longFrames(asArrived) / 4);
    expect(maxCushion).toBeGreaterThan(5);
    expect(maxCushion).toBeLessThanOrEqual(3 * FRAME_MS + 1e-9);
  });

  it("bounds the cushion by 3 frame intervals, and by 50 ms at a low frame rate", () => {
    const hold = (i: number) => (i % 2 ? 80 : 20);
    expect(run(stream(300, hold), 120).maxCushion).toBeLessThanOrEqual(25 + 1e-9);
    expect(run(stream(300, hold), 30).maxCushion).toBeLessThanOrEqual(50 + 1e-9);
  });

  it("shrinks back to nothing once the link is clean again", () => {
    const a = stream(300, bumpy);
    const b = stream(900, (i) => 20 + noise(i) * 0.3, 300);
    const first = run(a);
    expect(first.p.cushion()).toBeGreaterThan(0);
    const both = run([...a, ...b]);
    expect(both.p.cushion()).toBe(0);
    expect(both.p.arrivalJitterMs()).toBeLessThan(0.5);
  });

  it("shows every frame once or closes it once, on a bumpy link and on a bound-hit one", () => {
    exactlyOnce(run(stream(600, bumpy)).frames);
    exactlyOnce(run(stream(300, (i) => (i % 2 ? 80 : 20)), 30).frames);
  });

  it("gets fewer long frames again within the window after a delay that rose and stayed up", () => {
    // 2 s clean at 20 ms, then the path delay is 120 ms for good, and bumpy.
    const a = stream(1100, (i) => (i < 240 ? 20 + noise(i) * 0.3 : 100 + bumpy(i)));
    const { shown, frames } = run(a);
    exactlyOnce(frames);
    const cut = a[800][0]; // 560 frames (4.7 s) after the step: well past the base window
    const tail = (times: number[]) => times.filter((t) => t >= cut);
    const asArrived = a.map(([at]) => at);
    expect(longFrames(tail(asArrived))).toBeGreaterThan(8);
    expect(longFrames(tail(shown))).toBeLessThan(longFrames(tail(asArrived)) / 4);
  });

  it("follows a delay that fell at once: the old, higher base is not held", () => {
    const a = stream(900, (i) => (i < 300 ? 120 + noise(i) * 0.3 : 20 + noise(i) * 0.3));
    const { frames } = run(a);
    exactlyOnce(frames);
    // Past the frames bunched up by the step, a shown frame is at most the new path delay plus the
    // cushion bound old, never the old 120 ms.
    for (let i = 330; i < 900; i++) {
      if (frames[i].shows) expect(frames[i].shownAt - a[i][1]).toBeLessThanOrEqual(20.3 + 3 * FRAME_MS + 1e-6);
    }
    expect(frames.slice(330).filter((f) => f.shows).length).toBeGreaterThan(300);
  });

  it("drains a burst after a 300 ms outage at once and leaves no standing latency", () => {
    // Frames 300 to 335 are held by the outage and arrive together; the rest are on time.
    const a = stream(1500, (i) => (i >= 300 && i < 336 ? 20 + (336 - i) * FRAME_MS : 20 + noise(i) * 0.3));
    const { frames } = run(a);
    exactlyOnce(frames);
    // Under rAF pacing the overdue burst frames are closed rather than coalesced into one instant,
    // and every burst frame that is shown — including the newest — lands within the cushion bound.
    const at = a[335][0];
    const burst = frames.slice(300, 336);
    expect(burst[burst.length - 1].shows).toBe(1);
    expect(burst.some((f) => f.closes === 1)).toBe(true);
    expect(burst.filter((f) => f.shows === 1).every((f) => f.shownAt - at <= 3 * FRAME_MS + 1e-6)).toBe(true);
    // After it, the delay is the path's plus a cushion no larger than its bound, and shrinks to nothing.
    // Returning 3 frame intervals of cushion on a 120 Hz vsync grid supersedes at most ~3 frames.
    for (let i = 336; i < 1500; i++) {
      if (frames[i].shows) expect(frames[i].shownAt - a[i][1]).toBeLessThanOrEqual(20.3 + 3 * FRAME_MS + 1e-6);
    }
    expect(frames.slice(336).filter((f) => f.shows === 1).length).toBeGreaterThanOrEqual(1160);
    expect(frames[1499].shownAt - a[1499][1]).toBeLessThan(21);
  });

  it("counts a frame superseded by a later due one as closed, not shown", () => {
    let clock = 0;
    const rafQueue: ((rafMs: number) => void)[] = [];
    const fireRaf = () => {
      const fn = rafQueue.shift();
      if (fn) fn(clock);
    };
    const p = new Playout({
      show: (f) => void (f as FakeFrame).shows++,
      now: () => clock,
      setTimer: () => 1,
      clearTimer: () => {},
      requestFrame: (fn) => {
        rafQueue.push(fn);
        return rafQueue.length;
      },
      cancelFrame: () => {
        rafQueue.length = 0;
      },
    });
    p.setFps(120);
    const fs: FakeFrame[] = [];
    // Teach it a bumpy link so a cushion is in force, then push two frames that fall due together.
    for (const [at, c] of stream(120, bumpy)) {
      clock = at;
      const f = fakeFrame();
      fs.push(f);
      p.push(f, c * 1000);
      fireRaf();
    }
    exactlyOnce(fs.filter((f) => f.shows + f.closes > 0));
    const a = fakeFrame();
    const b = fakeFrame();
    clock += 1;
    p.push(a, (clock - 20) * 1000 + 1_000); // not yet due
    p.push(b, (clock - 20) * 1000 + 2_000); // due a ms later than a
    clock += 100; // both overdue, the rAF tick arriving late
    const c = fakeFrame();
    p.push(c, (clock - 20) * 1000);
    expect(rafQueue).toHaveLength(1);
    fireRaf();
    expect([a.shows, a.closes, b.shows, b.closes]).toEqual([0, 1, 1, 0]);
    expect([c.shows, c.closes]).toEqual([0, 0]); // not due yet
    p.close();
    exactlyOnce([a, b, c]);
  });

  it("closes the oldest when more are waiting than it holds, and every one still waiting on close", () => {
    let clock = 0;
    const p = new Playout({
      show: (f) => void (f as FakeFrame).shows++,
      now: () => clock,
      setTimer: () => 1,
      clearTimer: () => {},
      requestFrame: () => 1,
      cancelFrame: () => {},
    });
    p.setFps(120);
    for (const [at, c] of stream(120, bumpy)) {
      clock = at;
      p.push(fakeFrame(), c * 1000);
    }
    expect(p.cushion()).toBeGreaterThan(1);
    // Twenty frames all captured "now", so each is due a cushion from now: none is.
    const held = Array.from({ length: 20 }, () => {
      const f = fakeFrame();
      p.push(f, (clock - 20) * 1000);
      return f;
    });
    expect(held.filter((f) => f.closes === 1)).toHaveLength(14);
    expect(held.slice(14).every((f) => f.closes === 0 && f.shows === 0)).toBe(true);
    p.close();
    exactlyOnce(held);
    expect(held.every((f) => f.closes === 1 && f.shows === 0)).toBe(true);
  });

  it("reports no arrival jitter until two frames have been measured, and again after a reset", () => {
    const p = new Playout({ show: () => {}, now: () => 0 });
    expect(p.arrivalJitterMs()).toBeNull();
    p.push(fakeFrame(), 0);
    expect(p.arrivalJitterMs()).toBeNull();
    p.push(fakeFrame(), 1000);
    expect(p.arrivalJitterMs()).not.toBeNull();
    p.reset();
    expect(p.arrivalJitterMs()).toBeNull();
  });

  it("closes every frame it did not show, on reset and on close", () => {
    let clock = 0;
    const shown = new Set<unknown>();
    // rAF never fires: whatever is queued stays queued until reset/close.
    const p = new Playout({
      show: (f) => shown.add(f),
      now: () => clock,
      setTimer: () => 1,
      clearTimer: () => {},
      requestFrame: () => 1,
      cancelFrame: () => {},
    });
    p.setFps(120);
    const frames = stream(120, bumpy).map(([at, captureMs]) => {
      clock = at;
      const f = fakeFrame();
      p.push(f, captureMs * 1000);
      return f;
    });
    const held = frames.filter((f) => !shown.has(f) && !f.closed);
    expect(held.length).toBeGreaterThan(0);
    p.reset();
    expect(held.every((f) => f.closed)).toBe(true);
    expect(p.cushion()).toBe(0);
    p.close();
  });

  it("under RTT 50 ms + 10 ms jitter, rolling p98 cushion cuts late frames to <= 2 %", () => {
    const arrivals = rtt50J10Stream(1200); // 20 s at 60 fps: 5 s warmup + 15 s steady state
    const { frames, cushions } = run(arrivals, 60, { rafPeriodMs: FRAME_60_MS, rafOriginMs: arrivals[0][0] });
    exactlyOnce(frames);
    const excesses = transitExcesses(arrivals);
    const steady = arrivals.slice(300);
    let late = 0;
    for (let i = 300; i < arrivals.length; i++) {
      if (excesses[i] > cushions[i]) late++;
    }
    const lateRatio = late / steady.length;
    expect(lateRatio).toBeLessThanOrEqual(0.02);
  });

  it("under RTT 50 ms + 10 ms jitter, rAF pacing lands presents one per rAF tick with no coalescing and steady cadence", () => {
    const arrivals = rtt50J10Stream(1200);
    const directMed = median(arrivals.slice(300).map(([at, captureMs]) => at - captureMs))!;
    const steadyStart = arrivals[300][0];
    const addedByPhase: number[] = [];
    const shownCounts: number[] = [];
    const oneTickShares: number[] = [];
    const sds: number[] = [];

    for (let pi = 0; pi < 8; pi++) {
      const phaseFrac = pi / 8;
      const { shown, shownInRaf, shownInRafArg, shownTick, frames, timerCalls, rafCalls } = run(arrivals, 60, {
        rafPeriodMs: FRAME_60_MS,
        rafOriginMs: 1_000_000 + phaseFrac * FRAME_60_MS,
      });
      exactlyOnce(frames);
      expect(rafCalls).toBeGreaterThan(800);
      expect(timerCalls).toBe(0);

      // Every steady-state present runs inside a rAF callback, at most one per display tick.
      const steadyTicks: number[] = [];
      const steadyShown: number[] = [];
      for (let i = 0; i < shown.length; i++) {
        if (shown[i] < steadyStart) continue;
        expect(shownInRaf[i]).toBe(true);
        expect(shownInRafArg[i]).toBe(true);
        expect(shownTick[i]).not.toBeNull();
        steadyTicks.push(shownTick[i]!);
        steadyShown.push(shown[i]);
      }
      // Even on the worst-case vsync boundary phase, >= 880/900 frames show and present-σ < 2.5 ms.
      expect(steadyTicks.length).toBeGreaterThanOrEqual(880);
      expect(new Set(steadyTicks).size).toBe(steadyTicks.length);
      let oneTick = 0;
      for (let i = 1; i < steadyTicks.length; i++) {
        const dt = steadyTicks[i] - steadyTicks[i - 1];
        expect(dt).toBeGreaterThan(0);
        if (dt === 1) oneTick++;
      }
      const oneTickShare = oneTick / (steadyTicks.length - 1);
      expect(oneTickShare, `phase ${phaseFrac} one-tick share ${(oneTickShare * 100).toFixed(2)} %`).toBeGreaterThanOrEqual(0.98);
      const sd = summarizePresentWindow(intervals(steadyShown), null, 60).sdMs ?? Infinity;
      expect(sd, `phase ${phaseFrac} present-σ ${sd.toFixed(2)} ms`).toBeLessThan(2.5);

      shownCounts.push(steadyTicks.length);
      oneTickShares.push(oneTickShare);
      sds.push(sd);

      const pacedLatencies = frames
        .slice(300)
        .map((f, idx) => (f.shows === 1 ? f.shownAt - arrivals[300 + idx][1] : null))
        .filter((v): v is number => v !== null);
      addedByPhase.push(median(pacedLatencies)! - directMed);
    }

    // Across display phases: >= 890/900 steady frames shown, >= 99 % one-tick intervals, present-σ < 1.5 ms.
    const meanShown = shownCounts.reduce((a, b) => a + b, 0) / shownCounts.length;
    const meanOneTick = oneTickShares.reduce((a, b) => a + b, 0) / oneTickShares.length;
    const meanSd = sds.reduce((a, b) => a + b, 0) / sds.length;
    expect(meanShown, `mean steady shown ${meanShown.toFixed(1)}/900`).toBeGreaterThanOrEqual(890);
    expect(meanOneTick, `mean one-tick share ${(meanOneTick * 100).toFixed(2)} %`).toBeGreaterThanOrEqual(0.99);
    expect(meanSd, `mean present-σ ${meanSd.toFixed(2)} ms`).toBeLessThan(1.5);

    const meanAddedMs = addedByPhase.reduce((a, b) => a + b, 0) / addedByPhase.length;
    expect(meanAddedMs, `mean added median latency ${meanAddedMs.toFixed(1)} ms`).toBeGreaterThanOrEqual(14);
    expect(meanAddedMs, `mean added median latency ${meanAddedMs.toFixed(1)} ms`).toBeLessThanOrEqual(29);
  });

  it("keeps cushion 0 and rAF off on a clean link with 1 Hz keyframes at 30, 60 and 120 fps (seat reproduction)", () => {
    // Ported from review-1790-kit/h.ts: ±0.15 ms noise (0..0.3 ms) plus 1 Hz keyframes and
    // the frame decoded right behind them.
    const cases: [number, number, number][] = [
      [30, 3, 0],
      [30, 5, 0],
      [60, 3, 2.5],
      [60, 4, 2.5],
      [60, 6, 3],
      [120, 3, 2.5],
      [120, 6, 4],
    ];
    for (const [fps, kfMs, nextMs] of cases) {
      const fms = 1000 / fps;
      const arrivals = stream(
        1800,
        (i) => 20 + noise(i) * 0.3 + (i % fps === 0 ? kfMs : i % fps === 1 ? nextMs : 0),
        0,
        fms,
      );
      const { shown, shownInRafArg, cushions, maxCushion, rafCalls, timerCalls, frames } = run(arrivals, fps, {
        rafPeriodMs: fms,
        rafOriginMs: arrivals[0][0] + 0.5 * fms,
        isKeyframe: (i) => i % fps === 0,
      });
      exactlyOnce(frames);
      const zeroShare = cushions.filter((c) => c === 0).length / cushions.length;
      expect(zeroShare, `${fps} fps kf+${kfMs} next+${nextMs}`).toBeGreaterThanOrEqual(0.99);
      expect(maxCushion, `${fps} fps kf+${kfMs} next+${nextMs}`).toBe(0);
      expect(rafCalls, `${fps} fps kf+${kfMs} next+${nextMs}`).toBe(0);
      expect(timerCalls, `${fps} fps kf+${kfMs} next+${nextMs}`).toBe(0);
      expect(shown).toEqual(arrivals.map(([at]) => at));
      expect(shownInRafArg.every((v) => v === false)).toBe(true);
    }
  });

  it("keeps pacing engaged under RTT 50 ms + 10 ms jitter with 1 Hz keyframes (AMD-like and NVIDIA 38 ms span)", () => {
    const measure = (kfMs: number, nextMs: number) => {
      const arrivals = rtt50J10Stream(1200, kfMs, nextMs);
      const directMed = median(arrivals.slice(300).map(([at, captureMs]) => at - captureMs))!;
      const excesses = transitExcesses(arrivals);
      const addedByPhase: number[] = [];
      let lateAll = 0;
      let lateDelta = 0;
      let deltaCount = 0;
      let rafCalls0 = 0;
      let maxCushion0 = 0;
      for (let pi = 0; pi < 8; pi++) {
        const res = run(arrivals, 60, {
          rafPeriodMs: FRAME_60_MS,
          rafOriginMs: 1_000_000 + (pi / 8) * FRAME_60_MS,
          isKeyframe: (i) => i % 60 === 0,
        });
        exactlyOnce(res.frames);
        if (pi === 0) {
          rafCalls0 = res.rafCalls;
          maxCushion0 = res.maxCushion;
          for (let i = 300; i < arrivals.length; i++) {
            const isKfOrNext = i % 60 === 0 || i % 60 === 1;
            if (excesses[i] > res.cushions[i]) lateAll++;
            if (!isKfOrNext) {
              deltaCount++;
              if (excesses[i] > res.cushions[i]) lateDelta++;
            }
          }
        }
        const pacedLatencies = res.frames
          .slice(300)
          .map((f, idx) => (f.shows === 1 ? f.shownAt - arrivals[300 + idx][1] : null))
          .filter((v): v is number => v !== null);
        addedByPhase.push(median(pacedLatencies)! - directMed);
      }
      const meanAddedMs = addedByPhase.reduce((a, b) => a + b, 0) / addedByPhase.length;
      return {
        rafCalls: rafCalls0,
        maxCushion: maxCushion0,
        lateAllRatio: lateAll / 900,
        lateDeltaRatio: lateDelta / deltaCount,
        meanAddedMs,
      };
    };

    const amd = measure(3, 2.5);
    expect(amd.rafCalls).toBeGreaterThan(800);
    expect(amd.maxCushion).toBeGreaterThan(15);
    expect(amd.lateAllRatio, `AMD+1Hz kf late ${(amd.lateAllRatio * 100).toFixed(2)} %`).toBeLessThanOrEqual(0.02);
    expect(amd.meanAddedMs, `AMD+1Hz kf mean added latency ${amd.meanAddedMs.toFixed(1)} ms`).toBeGreaterThan(10);

    // NVIDIA-like: 38 ms keyframe span every second under RTT50J10 (reported latency, no bound on added ms).
    const nvidia = measure(38, 0);
    expect(nvidia.rafCalls).toBeGreaterThan(800);
    expect(nvidia.maxCushion).toBeGreaterThan(15);
    expect(nvidia.lateDeltaRatio, `NVIDIA+38ms kf delta late ${(nvidia.lateDeltaRatio * 100).toFixed(2)} %`).toBeLessThanOrEqual(0.02);
    expect(
      Number.isFinite(nvidia.meanAddedMs),
      `NVIDIA+38ms kf mean added latency ${nvidia.meanAddedMs.toFixed(1)} ms, all late ${(nvidia.lateAllRatio * 100).toFixed(2)} %`,
    ).toBe(true);
  });

  it("pins added latency and recovery time after a +20 ms delay step at 60 fps", () => {
    // 3 s clean at 20 ms, then a permanent +20 ms step (40 ms) for 15 s.
    const arrivals = stream(1080, (i) => (i < 180 ? 20 : 40) + noise(i) * 0.3, 0, FRAME_60_MS);
    const { frames, cushions } = run(arrivals, 60, {
      rafPeriodMs: FRAME_60_MS,
      rafOriginMs: arrivals[0][0],
      isKeyframe: (i) => i % 60 === 0,
    });
    exactlyOnce(frames);
    // Before the step: clean link stays at cushion 0.
    expect(cushions[179]).toBe(0);
    // During base catch-up (1.5 s) + excess window (3 s): cushion peaks at the +20 ms step.
    const peakCushion = Math.max(...cushions.slice(180));
    expect(peakCushion, `peak cushion ${peakCushion.toFixed(1)} ms`).toBeGreaterThan(18);
    expect(peakCushion, `peak cushion ${peakCushion.toFixed(1)} ms`).toBeLessThanOrEqual(21);
    // After base catch-up (1.5 s) + 3 s window + ~2.8 s proportional/floor shrink (~7.3 s),
    // cushion returns to 0 and capture-to-present latency returns to the new 40 ms path delay.
    const backAtZero = cushions.findIndex((c, i) => i >= 270 && c === 0);
    expect(backAtZero).toBeGreaterThan(180);
    const recoverySec = (backAtZero - 180) / 60;
    expect(recoverySec, `step recovery ${recoverySec.toFixed(2)} s`).toBeLessThanOrEqual(8);
    expect(frames[1079].shownAt - arrivals[1079][1]).toBeLessThan(41);
  });

  it("counts superseded and MAX_QUEUED overflow drops cumulatively without counting reset or close", () => {
    let clock = 0;
    const rafQueue: ((rafMs: number) => void)[] = [];
    const fireRaf = () => {
      const fn = rafQueue.shift();
      if (fn) fn(clock);
    };
    const p = new Playout({
      show: (f) => void (f as FakeFrame).shows++,
      now: () => clock,
      setTimer: () => 1,
      clearTimer: () => {},
      requestFrame: (fn) => {
        rafQueue.push(fn);
        return rafQueue.length;
      },
      cancelFrame: () => {
        rafQueue.length = 0;
      },
    });
    p.setFps(120);
    expect(p.drops()).toEqual({
      superseded: 0,
      supersededByReason: emptySupersededDropReasons(),
      overflow: 0,
    });
    for (const [at, c] of stream(120, bumpy)) {
      clock = at;
      p.push(fakeFrame(), c * 1000);
      fireRaf();
    }
    // Drain any frames left queued from the warmup before measuring exact drop deltas.
    clock += 100;
    fireRaf();
    const baseDrops = p.drops();
    expect(sumSupersededReasons(baseDrops.supersededByReason)).toBe(baseDrops.superseded);
    // Push 2 frames that become overdue together -> 1 superseded drop on the next rAF tick.
    clock += 1;
    p.push(fakeFrame(), (clock - 20) * 1000 + 1_000);
    p.push(fakeFrame(), (clock - 20) * 1000 + 2_000);
    clock += 100;
    fireRaf();
    expect(p.drops()).toEqual({
      superseded: baseDrops.superseded + 1,
      supersededByReason: {
        ...baseDrops.supersededByReason,
        age_bound: baseDrops.supersededByReason.age_bound + 1,
      },
      overflow: baseDrops.overflow,
    });

    // Push 10 not-yet-due frames with no rAF firing -> 4 overflow drops (10 - MAX_QUEUED 6).
    for (let i = 0; i < 10; i++) p.push(fakeFrame(), (clock - 20) * 1000);
    const afterOverflow = p.drops();
    expect(afterOverflow).toEqual({
      superseded: baseDrops.superseded + 1,
      supersededByReason: {
        ...baseDrops.supersededByReason,
        age_bound: baseDrops.supersededByReason.age_bound + 1,
      },
      overflow: baseDrops.overflow + 4,
    });

    // reset() and close() close waiting frames but must not inflate either drop counter.
    p.reset();
    p.close();
    expect(p.drops()).toEqual(afterOverflow);
  });

  it("bounds queued frames while a hidden tab pauses rAF and recovers on return (with reset and without)", () => {
    const arrivals = rtt50J10Stream(400);
    let clock = 0;
    const pending: { id: number; fn: (rafMs: number) => void }[] = [];
    let nextRafId = 1;
    let cancels = 0;
    const fireRaf = () => {
      const next = pending.shift();
      if (next) next.fn(clock);
    };
    const shown: number[] = [];
    const p = new Playout({
      show: (f) => {
        (f as FakeFrame).shows++;
        (f as FakeFrame).shownAt = clock;
        shown.push(clock);
      },
      now: () => clock,
      setTimer: () => 1,
      clearTimer: () => {},
      requestFrame: (fn) => {
        const id = nextRafId++;
        pending.push({ id, fn });
        return id;
      },
      cancelFrame: (id) => {
        const idx = pending.findIndex((entry) => entry.id === id);
        if (idx >= 0) {
          pending.splice(idx, 1);
          cancels++;
        }
      },
    });
    p.setFps(60);

    // 1. Warm up on a visible tab so a cushion is active and rAF is pacing.
    const warmup: FakeFrame[] = [];
    for (let i = 0; i < 120; i++) {
      const [at, captureMs] = arrivals[i];
      clock = at;
      const f = fakeFrame();
      warmup.push(f);
      p.push(f, captureMs * 1000);
      fireRaf();
    }
    expect(p.cushion()).toBeGreaterThan(0);

    // 2. Tab hides: rAF stops firing while 120 frames (2 s) arrive.
    const shownBeforeHide = shown.length;
    const hiddenFrames: FakeFrame[] = [];
    for (let i = 120; i < 240; i++) {
      const [at, captureMs] = arrivals[i];
      clock = at;
      const f = fakeFrame();
      hiddenFrames.push(f);
      p.push(f, captureMs * 1000);
    }
    // Nothing drawn while hidden; queue never grows past MAX_QUEUED (6); at most one rAF pending.
    expect(shown.length).toBe(shownBeforeHide);
    expect(pending).toHaveLength(1);
    const stillHeld = hiddenFrames.filter((f) => f.shows === 0 && f.closes === 0);
    expect(stillHeld.length).toBeLessThanOrEqual(6);
    expect(hiddenFrames.filter((f) => f.closes === 1).length).toBeGreaterThanOrEqual(114);

    // 3. Return without reset: first rAF tick drains superseded overdue frames and resumes playout.
    clock += FRAME_60_MS;
    fireRaf();
    expect(shown.length).toBe(shownBeforeHide + 1);
    const afterResume: FakeFrame[] = [];
    for (let i = 240; i < 300; i++) {
      const [at, captureMs] = arrivals[i];
      clock = at;
      const f = fakeFrame();
      afterResume.push(f);
      p.push(f, captureMs * 1000);
      fireRaf();
    }
    expect(shown.length).toBeGreaterThan(shownBeforeHide + 40);

    // 4. Hide again, then return via reset() (matching webTransportRuntime's visibilitychange handler).
    const hiddenAgain: FakeFrame[] = [];
    for (let i = 300; i < 360; i++) {
      const [at, captureMs] = arrivals[i];
      clock = at;
      const f = fakeFrame();
      hiddenAgain.push(f);
      p.push(f, captureMs * 1000);
    }
    const cancelsBeforeReset = cancels;
    p.reset();
    expect(cancels).toBe(cancelsBeforeReset + 1);
    expect(pending).toHaveLength(0);
    expect(p.cushion()).toBe(0);
    expect(hiddenAgain.every((f) => f.closes === 1 && f.shows === 0)).toBe(true);

    // Fresh frames after reset present cleanly.
    const postReset: FakeFrame[] = [];
    for (let i = 360; i < 400; i++) {
      const [at, captureMs] = arrivals[i];
      clock = at;
      const f = fakeFrame();
      postReset.push(f);
      p.push(f, captureMs * 1000);
      fireRaf();
    }
    p.close();
    expect(postReset.some((f) => f.shows === 1)).toBe(true);
    exactlyOnce([...warmup, ...hiddenFrames, ...afterResume, ...hiddenAgain, ...postReset]);
  });

  it("has zero superseded drops over 3000 frames when 60 fps due times jitter around 60 Hz rAF boundaries", () => {
    // Steady 20 ms cushion: every 25th frame hits +20 ms excess (4 %, pinning p98 = 20 ms) while
    // the following frame pins the 1.5 s rolling minimum base at 40 ms. Capture timestamps jitter
    // ±3 ms around the 60 Hz grid so dueMs = captureMs + 60 straddles rAF ticks at 1_000_060 + k*F.
    const count = 3000;
    const arrivals: [number, number][] = [];
    let lastArrival = 0;
    for (let i = 0; i < count; i++) {
      const captureMs = 1_000_000 + i * FRAME_60_MS + (noise(i + 5) * 6 - 3);
      const transitMs = i % 25 === 0 ? 60 : i % 25 === 1 ? 40 : 45;
      const arrivalMs = Math.max(lastArrival, captureMs + transitMs);
      arrivals.push([arrivalMs, captureMs]);
      lastArrival = arrivalMs;
    }
    const { frames, shown, shownCaptureUs, cushions, rafCalls, p } = run(arrivals, 60, {
      rafPeriodMs: FRAME_60_MS,
      rafOriginMs: 1_000_060,
    });
    exactlyOnce(frames);
    expect(p.drops()).toEqual({
      superseded: 0,
      supersededByReason: emptySupersededDropReasons(),
      overflow: 0,
    });
    expect(shown).toHaveLength(count);
    expect(shownCaptureUs).toEqual(arrivals.map(([, c]) => c * 1000));
    expect(cushions[count - 1]).toBeGreaterThan(15);
    expect(rafCalls).toBeGreaterThan(count - 100);
  });

  it("catches up within bounded ticks via supersession after a 100 ms rAF stall and returns latency to the cushion", () => {
    const arrivals = rtt50J10Stream(900); // 15 s at 60 fps
    const stallAt = arrivals[360][0];
    const stallMs = 100;
    let clock = 0;
    const rafOrigin = 1_000_000;
    const events: { at: number; fn: (rafMs?: number) => void; id: number; kind: "timer" | "raf"; tick?: number }[] = [];
    let nextId = 1;
    let lastRafTick = -1e9;
    let stalled = false;
    let stallEndTick = -1;
    let currentRafTick: number | null = null;
    const shownEvents: { tick: number; at: number; captureMs: number }[] = [];
    const frames: FakeFrame[] = [];
    const p = new Playout({
      show: (f, captureUs) => {
        (f as FakeFrame).shows++;
        (f as FakeFrame).shownAt = clock;
        if (currentRafTick !== null) {
          shownEvents.push({ tick: currentRafTick, at: clock, captureMs: captureUs / 1000 });
        }
      },
      now: () => clock,
      setTimer: (fn, ms) => {
        const id = nextId++;
        events.push({ at: clock + ms, fn: () => fn(), id, kind: "timer" });
        return id;
      },
      clearTimer: (id) => {
        const i = events.findIndex((t) => t.id === id && t.kind === "timer");
        if (i >= 0) events.splice(i, 1);
      },
      requestFrame: (fn) => {
        const id = nextId++;
        let k = Math.max(lastRafTick + 1, Math.floor((clock - rafOrigin) / FRAME_60_MS + 1e-9) + 1);
        let at = rafOrigin + k * FRAME_60_MS;
        if (!stalled && at >= stallAt) {
          stalled = true;
          k += Math.round(stallMs / FRAME_60_MS);
          at = rafOrigin + k * FRAME_60_MS;
          stallEndTick = k;
        }
        events.push({ at, fn: (ts) => fn(ts!), id, kind: "raf", tick: k });
        return id;
      },
      cancelFrame: (id) => {
        const i = events.findIndex((t) => t.id === id && t.kind === "raf");
        if (i >= 0) events.splice(i, 1);
      },
    });
    p.setFps(60);
    const fire = (until: number) => {
      for (;;) {
        events.sort((a, b) => a.at - b.at);
        const t = events[0];
        if (!t || t.at > until) return;
        events.shift();
        clock = Math.max(clock, t.at);
        if (t.kind === "raf") {
          currentRafTick = t.tick ?? null;
          lastRafTick = t.tick ?? lastRafTick;
        } else {
          currentRafTick = null;
        }
        try {
          t.fn(t.kind === "raf" ? t.at : undefined);
        } finally {
          currentRafTick = null;
        }
      }
    };
    let dropsBeforeStall = 0;
    for (let i = 0; i < arrivals.length; i++) {
      const [at, captureMs] = arrivals[i];
      fire(at);
      if (i === 359) dropsBeforeStall = p.drops().superseded;
      clock = at;
      const f = fakeFrame();
      frames.push(f);
      p.push(f, captureMs * 1000);
    }
    fire(Infinity);
    p.close();
    exactlyOnce(frames);

    expect(stallEndTick).toBeGreaterThan(0);
    // Genuine stall backlog must be drained via supersession.
    expect(p.drops().superseded - dropsBeforeStall).toBeGreaterThanOrEqual(3);

    const preLatencies = shownEvents
      .filter((e) => e.tick >= stallEndTick - 120 && e.tick < stallEndTick - 10)
      .map((e) => e.at - e.captureMs);
    const preMedian = median(preLatencies)!;

    // Within 2 ticks of rAF resuming, shown latency is back at the cushion (not carrying the 100 ms stall).
    const recovered = shownEvents.find((e) => e.tick >= stallEndTick && e.at - e.captureMs <= preMedian + FRAME_60_MS);
    expect(recovered).toBeDefined();
    expect(recovered!.tick - stallEndTick).toBeLessThanOrEqual(2);

    const postLatencies = shownEvents
      .filter((e) => e.tick >= stallEndTick + 10 && e.tick < stallEndTick + 120)
      .map((e) => e.at - e.captureMs);
    expect(Math.abs(median(postLatencies)! - preMedian)).toBeLessThanOrEqual(FRAME_60_MS / 2);
  });

  it("keeps steady 2-frame content steps with no 3-1 judder when 120 fps content runs on a 60 Hz rAF", () => {
    // Steady 20 ms cushion at 120 fps (maxCushionMs = 25 ms): base pinned at 20 ms on i % 25 === 0
    // and p98 excess 20 ms on i % 25 === 5 (4 % of frames), so dueMs = captureMs + 40 ms.
    const count = 1200;
    const arrivals = stream(count, (i) => (i % 25 === 0 ? 20 : i % 25 === 5 ? 40 : 25), 0, FRAME_MS);
    const { frames, shownCaptureUs, cushions, p } = run(arrivals, 120, {
      rafPeriodMs: FRAME_60_MS,
      rafOriginMs: 1_000_040 + 0.5 * FRAME_MS,
    });
    exactlyOnce(frames);
    expect(p.drops().overflow).toBe(0);
    expect(cushions[count - 1]).toBeGreaterThan(15);

    const shownIndices = shownCaptureUs.map((us) => Math.round((us / 1000 - 1_000_000) / FRAME_MS));
    const steadyIndices = shownIndices.filter((idx) => idx >= 120 && idx < count - 10);
    expect(steadyIndices.length).toBeGreaterThan(500);
    const steps = steadyIndices.slice(1).map((idx, i) => idx - steadyIndices[i]);
    expect(steps.every((step) => step === 2), `unexpected steps: ${[...new Set(steps)].join(",")}`).toBe(true);
  });

  it("bounds latency and drops only rate-forced frames when 60 fps content runs on a 59.94 Hz rAF", () => {
    // 6000 frames (100 s) at 60.00 fps into a 59.94 Hz display: the 0.06 fps rate mismatch forces
    // ~6 drops over 100 s. Steady 20 ms cushion (base 40 ms on i % 25 === 0, p98 excess 20 ms on
    // i % 25 === 5 -> dueMs = captureMs + 60 ms without clamping the base frame).
    const count = 6000;
    const arrivals = stream(count, (i) => (i % 25 === 0 ? 40 : i % 25 === 5 ? 60 : 45), 0, FRAME_60_MS);
    const { frames, cushions, p } = run(arrivals, 60, {
      rafPeriodMs: 1000 / 59.94,
      rafOriginMs: 1_000_060,
    });
    exactlyOnce(frames);
    expect(p.drops().overflow).toBe(0);
    const forcedDrops = Math.round((count * (60 - 59.94)) / 60);
    expect(p.drops().superseded).toBeGreaterThanOrEqual(forcedDrops - 1);
    expect(p.drops().superseded).toBeLessThanOrEqual(forcedDrops + 1);

    // Every steady-state shown frame stays within the 1.75-frame slip bound past its due time.
    let maxLatenessMs = 0;
    for (let i = 120; i < count; i++) {
      if (frames[i].shows !== 1) continue;
      const dueMs = arrivals[i][1] + 40 + cushions[i];
      maxLatenessMs = Math.max(maxLatenessMs, frames[i].shownAt - dueMs);
    }
    expect(maxLatenessMs).toBeLessThanOrEqual(1.75 * FRAME_60_MS + 1e-6);
  });

  it("keeps superseded drops near zero on 60 fps / 60 Hz when rAF callbacks fire 0–2 ms late", () => {
    // 60 s at 60 fps under RTT 50 ms + 10 ms jitter with seeded U(0, 2) ms rAF callback lateness
    // across 4 display phases (14,400 frames total): measuring display period from consecutive rAF
    // timestamps (instead of callback wall-clock gaps) keeps drops well under 0.1 % (<= 14 total).
    const arrivals = rtt50J10Stream(3600);
    let totalSuperseded = 0;
    let totalOverflow = 0;
    for (let pi = 0; pi < 4; pi++) {
      const { frames, p } = run(arrivals, 60, {
        rafPeriodMs: FRAME_60_MS,
        rafOriginMs: 1_000_000 + (pi / 4) * FRAME_60_MS,
        rafJitterMs: 2,
      });
      exactlyOnce(frames);
      totalSuperseded += p.drops().superseded;
      totalOverflow += p.drops().overflow;
    }
    expect(totalOverflow).toBe(0);
    expect(totalSuperseded, `total superseded ${totalSuperseded} / 14400`).toBeLessThanOrEqual(14);
  });

  it("keeps rate_gate at zero on 60 fps / 60 Hz when a sub-frame cushion regularly drains the queue", () => {
    // Lab reproduction (AMD RTT50/J10, 60 fps on 60 Hz): median cushion ~15.1 ms (just under one
    // 60 Hz period = 16.67 ms) with 1 Hz keyframes (+5/+2.5 ms) and 0-1 ms callback delay. The
    // queue routinely drains to empty for 1-2 ticks; measuring the display period from consecutive
    // rAF timestamps keeps rate_gate at 0 (vs 22 on 95a2998e3 across the same 8 phases).
    const count = 3600;
    const arrivals: [number, number][] = [];
    let lastArrival = 0;
    let state = 0;
    const rho = 0.25;
    const sigma = 2.8;
    const scale = Math.sqrt(1 - rho * rho);
    for (let i = 0; i < count; i++) {
      state = rho * state + scale * normal(i + 17);
      let transitMs = Math.max(42, 50 + sigma * state);
      if (noise(i + 520) < 0.03) transitMs += 6 + noise(i + 1014) * 6;
      if (i % 60 === 0) transitMs += 5;
      else if (i % 60 === 1) transitMs += 2.5;
      const captureMs = 1_000_000 + i * FRAME_60_MS;
      const arrivalMs = Math.max(lastArrival, captureMs + transitMs);
      arrivals.push([arrivalMs, captureMs]);
      lastArrival = arrivalMs;
    }

    let totalSuperseded = 0;
    let totalRateGate = 0;
    let totalOverflow = 0;
    const coldByPhase: number[] = [];
    for (let pi = 0; pi < 8; pi++) {
      const { frames, cushions, coldRateGate, p } = run(arrivals, 60, {
        rafPeriodMs: FRAME_60_MS,
        rafOriginMs: 1_000_000 + (pi / 8) * FRAME_60_MS,
        rafJitterMs: 1,
        isKeyframe: (i) => i % 60 === 0,
      });
      exactlyOnce(frames);
      const medCushion = median(cushions.slice(180))!;
      expect(medCushion, `phase ${pi}/8 median cushion ${medCushion.toFixed(2)} ms`).toBeGreaterThan(12);
      expect(medCushion, `phase ${pi}/8 median cushion ${medCushion.toFixed(2)} ms`).toBeLessThan(FRAME_60_MS);
      const drops = p.drops();
      expect(sumSupersededReasons(drops.supersededByReason)).toBe(drops.superseded);
      totalSuperseded += drops.superseded;
      // A cold engage with two frames due before the period is measured drops one (sub-case 1 of the
      // rate_gate attribution test); at most one per reset. Pinned exactly below, not absorbed.
      totalRateGate += drops.supersededByReason.rate_gate - coldRateGate;
      coldByPhase.push(coldRateGate);
      totalOverflow += drops.overflow;
    }
    expect(totalOverflow).toBe(0);
    expect(totalRateGate, `rate_gate drops ${totalRateGate} / ${count * 8}`).toBe(0);
    expect(coldByPhase).toEqual([0, 0, 0, 1, 0, 0, 0, 0]);
    // Bound <= 3 (<= 0.01 % of 28,800 frames; 0 measured here vs 22 on 95a2998e3).
    expect(totalSuperseded, `total superseded ${totalSuperseded} / ${count * 8}`).toBeLessThanOrEqual(3);
  });

  it("uses the rAF callback timestamp so 0–8 ms callback lag produces the same decisions as no lag", () => {
    // Steady 20 ms cushion from frame 1 onward (base 40 ms on i % 50 === 0, p98 excess 20 ms on
    // i % 50 === 1). Every frame arrives strictly before its vsync tick while dueMs straddles the
    // 60 Hz rAF grid by ±3 ms. Delaying callback execution by U(0, 8) ms past rafMs must not
    // change which frames are shown, which tick shows them, or any drop counter.
    const count = 1800;
    const arrivals: [number, number][] = [];
    let lastArrival = 0;
    for (let i = 0; i < count; i++) {
      const jitter = i % 50 === 1 ? -2 : noise(i + 5) * 6 - 3;
      const captureMs = 1_000_000 + i * FRAME_60_MS + jitter;
      const transitMs = i % 50 === 0 ? 40 : i % 50 === 1 ? 60 : 45;
      const arrivalMs = Math.max(lastArrival, captureMs + transitMs);
      arrivals.push([arrivalMs, captureMs]);
      lastArrival = arrivalMs;
    }

    const noLag = run(arrivals, 60, {
      rafPeriodMs: FRAME_60_MS,
      rafOriginMs: 1_000_060,
      rafJitterMs: 0,
    });
    const lagged = run(arrivals, 60, {
      rafPeriodMs: FRAME_60_MS,
      rafOriginMs: 1_000_060,
      rafJitterMs: 8,
    });

    exactlyOnce(noLag.frames);
    exactlyOnce(lagged.frames);
    expect(lagged.shownCaptureUs).toEqual(noLag.shownCaptureUs);
    expect(lagged.shownTick).toEqual(noLag.shownTick);
    expect(lagged.p.drops()).toEqual(noLag.p.drops());
    expect(lagged.p.drops().superseded).toBe(0);
  });

  it("estimates the display refresh period accurately at 60, 59.94, 120 and 144 Hz", () => {
    const arrivals = rtt50J10Stream(600);
    for (const hz of [60, 59.94, 120, 144]) {
      const expectedPeriodMs = 1000 / hz;
      const { frames, p } = run(arrivals, 60, {
        rafPeriodMs: expectedPeriodMs,
        rafOriginMs: 1_000_000,
        rafJitterMs: Math.min(5, expectedPeriodMs * 0.5),
      });
      exactlyOnce(frames);
      const est = p.displayPeriodMs();
      expect(est, `${hz} Hz period estimate`).not.toBeNull();
      expect(Math.abs(est! - expectedPeriodMs), `${hz} Hz est=${est!.toFixed(3)} expected=${expectedPeriodMs.toFixed(3)}`).toBeLessThan(0.05);
      p.reset();
      expect(p.displayPeriodMs()).toBeNull();
    }
  });

  it("keeps the display period measured across multi-tick empty-queue stretches via idle rAF coast", () => {
    // Sub-frame cushion (~10 ms < 16.67 ms) where every normal frame drains the queue on its first
    // rAF tick, followed by a 4-tick empty-queue stretch and then two fresh frames landing due on
    // the same 60 Hz tick. Without idle rAF coasting, every drain breaks the rAF chain so the
    // display period stays unmeasured (null) and the 2-due tick drops under rate_gate.
    const arrivals: [number, number][] = [];
    // Frame 0 pins minOffset = 40 ms (cushion 0); frame 1 adds +10 ms excess -> cushion 10 ms.
    arrivals.push([1_000_040, 1_000_000]);
    arrivals.push([1_000_050 + FRAME_60_MS, 1_000_000 + FRAME_60_MS]);
    // Frames 2..9 arrive at +45 ms (due at capture + 50 ms, shown at rafTs = capture + 54 ms),
    // draining the queue to empty on every tick.
    for (let i = 2; i < 10; i++) {
      const cap = 1_000_000 + i * FRAME_60_MS;
      arrivals.push([cap + 45, cap]);
    }
    // 4-tick idle stretch (ticks 10..13 have no frames), then two fresh frames land due together
    // on tick 15 (rafTs = 1_000_054 + 15 * F): frame 14 (due 1_000_050 + 14 * F, ~1.24 F old
    // <= 1.75 F) and frame 15 (due 1_000_050 + 15 * F).
    const cap14 = 1_000_000 + 14 * FRAME_60_MS;
    const cap15 = 1_000_000 + 15 * FRAME_60_MS;
    arrivals.push([cap14 + 55, cap14]); // arrives just after tick 14 (cap14 + 54), due at tick 15
    arrivals.push([cap15 + 45, cap15]); // arrives on time before tick 15, also due at tick 15

    const { frames, shown, p } = run(arrivals, 60, {
      rafPeriodMs: FRAME_60_MS,
      rafOriginMs: 1_000_054,
    });
    exactlyOnce(frames);
    expect(p.cushion()).toBeGreaterThan(5);
    expect(p.cushion()).toBeLessThan(FRAME_60_MS);
    expect(p.drops()).toEqual({
      superseded: 0,
      supersededByReason: emptySupersededDropReasons(),
      overflow: 0,
    });
    expect(shown).toHaveLength(arrivals.length);
    expect(p.displayPeriodMs()).not.toBeNull();
    expect(Math.abs(p.displayPeriodMs()! - FRAME_60_MS)).toBeLessThan(0.05);
  });

  describe("superseded drop reasons (#1790)", () => {
    function manualHarness(fps = 60) {
      let clock = 0;
      const rafQueue: ((rafMs: number) => void)[] = [];
      const timerQueue: (() => void)[] = [];
      const frames: FakeFrame[] = [];
      const p = new Playout({
        show: (f) => {
          (f as FakeFrame).shows++;
          (f as FakeFrame).shownAt = clock;
        },
        now: () => clock,
        setTimer: (fn) => {
          timerQueue.push(fn);
          return timerQueue.length;
        },
        clearTimer: () => {
          timerQueue.length = 0;
        },
        requestFrame: (fn) => {
          rafQueue.push(fn);
          return rafQueue.length;
        },
        cancelFrame: () => {
          rafQueue.length = 0;
        },
      });
      p.setFps(fps);
      return {
        p,
        frames,
        getClock: () => clock,
        setClock: (ms: number) => {
          clock = ms;
        },
        advance: (ms: number) => {
          clock += ms;
        },
        push: (captureMs: number, keyframe = false) => {
          const f = fakeFrame();
          frames.push(f);
          p.push(f, captureMs * 1000, keyframe);
          return f;
        },
        fireRaf: (rafMs = clock) => {
          const fn = rafQueue.shift();
          if (fn) fn(rafMs);
        },
        rafPending: () => rafQueue.length,
      };
    }

    it("attributes newest >= 2 on a cushioned rAF tick to three_or_more_due", () => {
      const h = manualHarness(60);
      // Establish a 20 ms cushion and start the consecutive rAF chain so the next tick measures 60 Hz.
      h.setClock(20);
      h.push(0); // offset 20, cushion 0 (shown immediately)
      h.setClock(50);
      h.push(10); // offset 40, excess 20 -> cushion 20, dueMs 50
      h.fireRaf(); // drains queue, starts rAF chain at rafMs = 50

      // Queue 3 frames that are all due by the next 60 Hz rAF tick (50 + 16.67).
      h.setClock(51);
      h.push(20); // dueMs 60
      h.setClock(52);
      h.push(22); // dueMs 62
      h.setClock(53);
      h.push(24); // dueMs 64
      h.setClock(50 + FRAME_60_MS);
      h.fireRaf();

      const drops = h.p.drops();
      expect(drops.superseded).toBe(2);
      expect(drops.supersededByReason).toEqual({
        ...emptySupersededDropReasons(),
        three_or_more_due: 2,
      });
      expect(sumSupersededReasons(drops.supersededByReason)).toBe(drops.superseded);
      h.p.close();
      exactlyOnce(h.frames);
    });

    it("attributes two due frames refused by the display-period rate gate (unmeasured or slower than content) to rate_gate", () => {
      const h = manualHarness(60);
      // Sub-case 1: displayPeriodMs() === null (first rAF tick, no consecutive pair yet), two fresh due frames.
      h.setClock(20);
      h.push(0); // offset 20, cushion 0
      h.setClock(50);
      h.push(10); // offset 40, excess 20 -> cushion 20, dueMs 50
      h.setClock(52);
      h.push(12); // dueMs 52
      h.setClock(53);
      h.fireRaf(); // displayPeriodMs() is null -> rate_gate (+1); starts rAF chain at rafMs = 53

      let drops = h.p.drops();
      expect(drops.superseded).toBe(1);
      expect(drops.supersededByReason).toEqual({
        ...emptySupersededDropReasons(),
        rate_gate: 1,
      });
      expect(sumSupersededReasons(drops.supersededByReason)).toBe(drops.superseded);

      // Sub-case 2: a consecutive rAF tick pair 26.67 ms apart (1.6 F ≈ 37.5 Hz) enters the median
      // display-period estimate (> frameMs + TIMER_SLACK_MS), while the oldest due frame is fresh.
      h.setClock(74);
      h.push(34); // dueMs 74
      h.setClock(76);
      h.push(36); // dueMs 76
      h.setClock(53 + 1.6 * FRAME_60_MS); // ~79.67: consecutive delta 26.67 ms > frameMs + 1 ms, oldest age ~5.67 ms < 1.75 F
      h.fireRaf();

      expect(h.p.displayPeriodMs()).toBeCloseTo(1.6 * FRAME_60_MS, 5);
      drops = h.p.drops();
      expect(drops.superseded).toBe(2);
      expect(drops.supersededByReason).toEqual({
        ...emptySupersededDropReasons(),
        rate_gate: 2,
      });
      expect(sumSupersededReasons(drops.supersededByReason)).toBe(drops.superseded);
      h.p.close();
      exactlyOnce(h.frames);
    });

    it("attributes two due frames on a paced rAF tick whose oldest exceeds MAX_SLIP_FRAMES to age_bound", () => {
      const h = manualHarness(60);
      // Establish max cushion (50 ms at 60 fps) and start the consecutive rAF chain.
      h.setClock(100);
      h.push(80); // offset 20, cushion 0
      h.setClock(170);
      h.push(100); // offset 70, excess 50 -> cushion 50, dueMs 170
      h.fireRaf(); // drains queue, starts rAF chain at rafMs = 170

      // Next consecutive rAF at 170 + 1.0 F (~186.67): displayPeriodMs = 16.67 ms <= frameMs + 1 ms,
      // newest === 1, oldest is due at 146 (~40.67 ms late > 1.75 F ≈ 29.17 ms).
      h.setClock(180);
      h.push(76); // offset 104, cushion stays 50, dueMs = 76 + 20 + 50 = 146
      h.setClock(185);
      h.push(115); // offset 70, cushion 50, dueMs = 115 + 20 + 50 = 185
      h.setClock(170 + FRAME_60_MS);
      h.fireRaf();

      const drops = h.p.drops();
      expect(drops.superseded).toBe(1);
      expect(drops.supersededByReason).toEqual({
        ...emptySupersededDropReasons(),
        age_bound: 1,
      });
      expect(sumSupersededReasons(drops.supersededByReason)).toBe(drops.superseded);
      h.p.close();
      exactlyOnce(h.frames);
    });

    it("attributes superseded frames on the non-rAF/no-cushion pump(false) path to not_in_raf", () => {
      const h = manualHarness(60);
      // Establish a small cushion just above the engage band (half a frame), then feed clean frames while
      // draining each rAF until cushion shrinks into (0, 0.05] so the next clean push hits 0.
      h.setClock(20);
      h.push(0); // offset 20, cushion 0
      h.setClock(20 + FRAME_60_MS + FRAME_60_MS / 2 + 0.1);
      h.push(FRAME_60_MS); // excess just over half a frame -> cushion engages
      h.fireRaf();
      let capture = FRAME_60_MS;
      for (let i = 0; i < 400 && h.p.cushion() > 0.1; i++) {
        capture += FRAME_60_MS;
        h.setClock(capture + 20);
        h.push(capture);
        h.setClock(capture + 20 + h.p.cushion());
        h.fireRaf();
      }
      expect(h.p.cushion()).toBeGreaterThan(0.05);
      expect(h.p.cushion()).toBeLessThanOrEqual(0.1);
      expect(h.p.drops().superseded).toBe(0);

      // Push frame A so cushion shrinks into (0, 0.05] (queued, rAF not fired), then advance one
      // frame and push clean frame B so cushion hits 0 and push() calls pump(false) with [A, B] due.
      capture += FRAME_60_MS;
      h.setClock(capture + 20);
      h.push(capture); // cushion > 0 -> queued
      expect(h.p.cushion()).toBeGreaterThan(0);
      expect(h.p.cushion()).toBeLessThanOrEqual(0.05);
      capture += FRAME_60_MS;
      h.setClock(capture + 20);
      h.push(capture); // cushion shrinks to 0 -> pump(false) supersedes A with B

      expect(h.p.cushion()).toBe(0);
      const drops = h.p.drops();
      expect(drops.superseded).toBe(1);
      expect(drops.supersededByReason).toEqual({
        ...emptySupersededDropReasons(),
        not_in_raf: 1,
      });
      expect(sumSupersededReasons(drops.supersededByReason)).toBe(drops.superseded);
      h.p.close();
      exactlyOnce(h.frames);
    });

    it("attributes two queued frames with oldest.dueMs > now (due-time inversion) to inversion", () => {
      const h = manualHarness(60);
      // Establish a 10 ms cushion, then feed 55 clean frames so p98 drops to 0 and the cushion
      // is shrinking by 0.05 ms/frame while still > 0 and queue is empty after each rAF.
      h.setClock(100);
      h.push(60); // offset 40, cushion 0
      h.setClock(120);
      h.push(70); // offset 50, excess 10 -> cushion 10
      h.fireRaf();
      let capture = 70;
      for (let i = 0; i < 55; i++) {
        capture += FRAME_60_MS;
        h.setClock(capture + 40);
        h.push(capture);
        h.setClock(capture + 40 + h.p.cushion());
        h.fireRaf();
      }
      expect(h.p.cushion()).toBeGreaterThan(5);
      expect(h.p.drops().superseded).toBe(0);

      const prevRaf = h.getClock();
      const cBefore = h.p.cushion();
      // Frame A arrives at minOffset 40; cushion shrinks by 0.05 -> dueA = arrival + cA.
      const arrival = prevRaf + 4;
      h.setClock(arrival);
      h.push(arrival - 40);
      const cA = h.p.cushion();
      expect(cA).toBeLessThan(cBefore);
      const dueA = arrival + cA;

      // Frame B arrives at the same instant after a delay drop (new minOffset = 40 - FRAME_60_MS);
      // cushion shrinks another 0.05 -> dueB = arrival + cB = dueA - 0.05 < dueA.
      h.push(arrival - 40 + FRAME_60_MS);
      const cB = h.p.cushion();
      expect(cB).toBeLessThan(cA);
      const dueB = arrival + cB;
      expect(dueB).toBeLessThan(dueA);

      // Fire rAF at rawNow = dueB - 0.98 so now = rawNow + 1 = dueB + 0.02:
      // queue[1].dueMs (dueB) <= now < queue[0].dueMs (dueA), while displayPeriodMs stays <= frameMs + 1 ms.
      const rawNow = dueB - 0.98;
      expect(h.p.displayPeriodMs()).not.toBeNull();
      expect(h.p.displayPeriodMs()!).toBeLessThanOrEqual(FRAME_60_MS + 1);
      h.setClock(rawNow);
      h.fireRaf();

      const drops = h.p.drops();
      expect(drops.superseded).toBe(1);
      expect(drops.supersededByReason).toEqual({
        ...emptySupersededDropReasons(),
        inversion: 1,
      });
      expect(sumSupersededReasons(drops.supersededByReason)).toBe(drops.superseded);
      h.p.close();
      exactlyOnce(h.frames);
    });

    it("keeps per-reason counts summing to total superseded drops across mixed workloads", () => {
      const a1 = rtt50J10Stream(1200);
      const r1 = run(a1, 60, { rafPeriodMs: FRAME_60_MS, rafOriginMs: 1_000_000, rafJitterMs: 2 });
      expect(sumSupersededReasons(r1.p.drops().supersededByReason)).toBe(r1.p.drops().superseded);

      const a2 = stream(600, (i) => (i % 25 === 0 ? 20 : i % 25 === 5 ? 40 : 25), 0, FRAME_MS);
      const r2 = run(a2, 120, { rafPeriodMs: FRAME_60_MS, rafOriginMs: 1_000_040 });
      expect(r2.p.drops().superseded).toBeGreaterThan(100);
      expect(sumSupersededReasons(r2.p.drops().supersededByReason)).toBe(r2.p.drops().superseded);
      expect(r2.p.drops().supersededByReason.rate_gate).toBeGreaterThan(0);
    });
  });

  describe("frame-period-scaled deadband with hysteresis (#1790)", () => {
    it("keeps cushion 0 and shows every frame inside push on a bimodal clean link (+3 ± 0.8 ms bulk excess, 1 fast frame in 60)", () => {
      const arrivals = stream(
        3600,
        (i) => (i % 60 === 0 ? 20 : 23 + (noise(i) * 1.6 - 0.8)),
        0,
        FRAME_60_MS,
      );
      const { frames, shown, shownInRaf, shownInRafArg, maxCushion, rafCalls, timerCalls, p } = run(arrivals, 60, {
        rafPeriodMs: FRAME_60_MS,
        rafOriginMs: arrivals[0][0],
      });
      exactlyOnce(frames);
      expect(maxCushion).toBe(0);
      expect(p.cushion()).toBe(0);
      expect(rafCalls).toBe(0);
      expect(timerCalls).toBe(0);
      expect(shown).toEqual(arrivals.map(([at]) => at));
      expect(shownInRaf.every((v) => v === false)).toBe(true);
      expect(shownInRafArg.every((v) => v === false)).toBe(true);
    });

    it("keeps cushion 0 and shows every frame inside push on a uniform clean link (0–4.9 ms excess)", () => {
      const arrivals = stream(3600, (i) => 20 + noise(i) * 4.9, 0, FRAME_60_MS);
      const { frames, shown, shownInRaf, shownInRafArg, maxCushion, rafCalls, timerCalls, p } = run(arrivals, 60, {
        rafPeriodMs: FRAME_60_MS,
        rafOriginMs: arrivals[0][0],
      });
      exactlyOnce(frames);
      expect(maxCushion).toBe(0);
      expect(p.cushion()).toBe(0);
      expect(rafCalls).toBe(0);
      expect(timerCalls).toBe(0);
      expect(shown).toEqual(arrivals.map(([at]) => at));
      expect(shownInRaf.every((v) => v === false)).toBe(true);
      expect(shownInRafArg.every((v) => v === false)).toBe(true);
    });

    it("scales the engage threshold with frame period: p98 of 5 ms engages at 120 fps and not at 60 or 30 fps", () => {
      const runAtFps = (fps: number) => {
        const fms = 1000 / fps;
        const arrivals = stream(fps * 5, (i) => (i % 25 === 0 ? 20 : 25), 0, fms);
        return { arrivals, ...run(arrivals, fps, { rafPeriodMs: fms, rafOriginMs: arrivals[0][0] }) };
      };

      const at120 = runAtFps(120);
      exactlyOnce(at120.frames);
      expect(at120.maxCushion).toBeCloseTo(5, 6);
      expect(at120.p.cushion()).toBeCloseTo(5, 6);
      expect(at120.rafCalls).toBeGreaterThan(0);

      for (const fps of [60, 30]) {
        const res = runAtFps(fps);
        exactlyOnce(res.frames);
        expect(res.maxCushion, `${fps} fps maxCushion`).toBe(0);
        expect(res.p.cushion(), `${fps} fps cushion`).toBe(0);
        expect(res.rafCalls, `${fps} fps rafCalls`).toBe(0);
        expect(res.timerCalls, `${fps} fps timerCalls`).toBe(0);
        expect(res.shown).toEqual(res.arrivals.map(([at]) => at));
      }
    });

    it("applies hysteresis at 60 fps: 7 ms stays at 0, 9 ms engages, back to 7 ms stays engaged, 5 ms releases to 0", () => {
      // 4 s at 7 ms, 4 s at 9 ms, 6 s at 7 ms, 8 s at 5 ms (total 22 s = 1320 frames at 60 fps).
      // Every 30th frame (0.5 s < BASE_WINDOW_MS) pins the base delay at 20 ms.
      const excessFor = (i: number): number => {
        if (i < 240) return 7;
        if (i < 480) return 9;
        if (i < 840) return 7;
        return 5;
      };
      const arrivals = stream(1320, (i) => (i % 30 === 0 ? 20 : 20 + excessFor(i)), 0, FRAME_60_MS);
      const { frames, cushions, p } = run(arrivals, 60, {
        rafPeriodMs: FRAME_60_MS,
        rafOriginMs: arrivals[0][0],
      });
      exactlyOnce(frames);

      // Phase 1 (7 ms from 0): stays disengaged (below ENGAGE_FRAMES * 16.67 ms = 8.33 ms).
      expect(Math.max(...cushions.slice(0, 240))).toBe(0);
      // Phase 2 (9 ms): engages once 9 ms reaches the 3 s rolling p98 (4 samples out of 180).
      expect(cushions[244]).toBeCloseTo(9, 6);
      expect(cushions[479]).toBeCloseTo(9, 6);
      // Phase 3 (back to 7 ms): above RELEASE_FRAMES * 16.67 ms = 5.56 ms, so stays engaged at 7 ms.
      expect(Math.min(...cushions.slice(480, 840))).toBeGreaterThan(5.5);
      expect(cushions[839]).toBeCloseTo(7, 6);
      // Phase 4 (5 ms): below release band, shrinks linearly to exact 0.
      expect(cushions[1319]).toBe(0);
      expect(p.cushion()).toBe(0);
    });

    it("makes at most one engage transition in 30 s when p98 wobbles between 7 and 9 ms at 60 fps", () => {
      // Alternate 4 s (240 frames > 3 s excess window) at 7 ms and 9 ms over 30 s (1800 frames).
      const arrivals = stream(
        1800,
        (i) => (i % 30 === 0 ? 20 : 20 + (Math.floor(i / 240) % 2 === 1 ? 9 : 7)),
        0,
        FRAME_60_MS,
      );
      const { frames, cushions } = run(arrivals, 60, {
        rafPeriodMs: FRAME_60_MS,
        rafOriginMs: arrivals[0][0],
      });
      exactlyOnce(frames);

      let engageTransitions = 0;
      for (let i = 0; i < cushions.length; i++) {
        const prev = i === 0 ? 0 : cushions[i - 1];
        if (prev === 0 && cushions[i] > 0) engageTransitions++;
      }
      expect(engageTransitions).toBeLessThanOrEqual(1);
      expect(engageTransitions).toBe(1);
      // Verify the cushion actually tracked down to 7 ms and back to 9 ms without releasing.
      expect(cushions[719]).toBeCloseTo(7, 6);
      expect(cushions[959]).toBeCloseTo(9, 6);
    });
  });

  describe("proportional cushion shrink (#1790)", () => {
    it("recovers from an early startup stall to cushion 0 by 8 s at 60 fps and shows every later frame inside push with no rAF", () => {
      // 60 fps, keyframe at frame 0, clean arrivals except frames 6–9 arrive +60, +43, +27, +10 ms
      // late (one ~60 ms stall at t = 100 ms), followed by 20 s of clean arrivals.
      const stallExcess: Record<number, number> = { 6: 60, 7: 43, 8: 27, 9: 10 };
      const arrivals = stream(10 + 20 * 60, (i) => 20 + (stallExcess[i] ?? 0), 0, FRAME_60_MS);
      const { frames, shown, shownInRaf, shownInRafArg, cushions, maxCushion, rafCalls, rafCallsAfterPush, p } = run(
        arrivals,
        60,
        {
          rafPeriodMs: FRAME_60_MS,
          rafOriginMs: arrivals[0][0],
          isKeyframe: (i) => i === 0,
        },
      );
      exactlyOnce(frames);
      expect(maxCushion).toBe(50);

      const zeroIdx = cushions.findIndex((c, i) => i >= 10 && c === 0);
      expect(zeroIdx).toBeGreaterThan(10);
      const recoverySec = zeroIdx / 60;
      expect(recoverySec, `60 fps startup stall recovery ${recoverySec.toFixed(2)} s`).toBeLessThanOrEqual(8);
      expect(p.cushion()).toBe(0);

      // Every frame after reaching cushion 0 is shown synchronously inside push() with no rAF requested.
      expect(rafCalls).toBe(rafCallsAfterPush[zeroIdx]);
      for (let i = zeroIdx + 1; i < arrivals.length; i++) {
        expect(cushions[i]).toBe(0);
        expect(frames[i].shows).toBe(1);
        expect(frames[i].shownAt).toBe(arrivals[i][0]);
      }
      const afterZeroAt = arrivals[zeroIdx + 1][0];
      let afterZeroShown = 0;
      for (let k = 0; k < shown.length; k++) {
        if (shown[k] < afterZeroAt) continue;
        afterZeroShown++;
        expect(shownInRaf[k]).toBe(false);
        expect(shownInRafArg[k]).toBe(false);
      }
      expect(afterZeroShown).toBe(arrivals.length - (zeroIdx + 1));
    });

    it("recovers from the same 60 ms startup stall at 120 fps within 0.5 s of the 60 fps time", () => {
      const stall60: Record<number, number> = { 6: 60, 7: 43, 8: 27, 9: 10 };
      const arrivals60 = stream(10 + 20 * 60, (i) => 20 + (stall60[i] ?? 0), 0, FRAME_60_MS);
      const res60 = run(arrivals60, 60, {
        rafPeriodMs: FRAME_60_MS,
        rafOriginMs: arrivals60[0][0],
        isKeyframe: (i) => i === 0,
      });
      const zero60 = res60.cushions.findIndex((c, i) => i >= 10 && c === 0);
      expect(zero60).toBeGreaterThan(10);
      const sec60 = zero60 / 60;

      // Same 60 ms stall starting at t = 100 ms (frame 12 at 120 fps), followed by 20 s clean.
      const arrivals120 = stream(20 + 20 * 120, (i) => 20 + (i === 12 ? 60 : 0), 0, FRAME_MS);
      const res120 = run(arrivals120, 120, {
        rafPeriodMs: FRAME_MS,
        rafOriginMs: arrivals120[0][0],
        isKeyframe: (i) => i === 0,
      });
      exactlyOnce(res120.frames);
      expect(res120.maxCushion).toBeCloseTo(25, 6);

      const zero120 = res120.cushions.findIndex((c, i) => i >= 20 && c === 0);
      expect(zero120).toBeGreaterThan(20);
      const sec120 = zero120 / 120;
      expect(sec120, `120 fps startup stall recovery ${sec120.toFixed(2)} s`).toBeLessThanOrEqual(8);
      expect(Math.abs(sec120 - sec60), `|120fps ${sec120.toFixed(3)}s - 60fps ${sec60.toFixed(3)}s|`).toBeLessThanOrEqual(
        0.5,
      );
      expect(res120.rafCalls).toBe(res120.rafCallsAfterPush[zero120]);
    });
  });

  describe("time-bounded release hold (#1790 S1)", () => {
    it("clears a 4-frame 60 fps startup stall to cushion 0 with no rAF hold when steady excess sits between release and engage (6.5 ms)", () => {
      // S1: 60 fps, 4-frame startup stall (+60/+43.3/+26.7/+10 ms from frame 6), then steady
      // 6.5 ms bulk excess (between RELEASE_FRAMES 5.56 ms and ENGAGE_FRAMES 8.33 ms) with a
      // fast base-pinning frame every 0.5 s (30 frames) over a 60 s session.
      const arrivals = stream(
        60 * 60,
        (i) => (i === 6 ? 80 : i % 30 === 0 ? 20 : 26.5),
        0,
        FRAME_60_MS,
      );
      const { frames, shown, shownInRaf, shownInRafArg, cushions, maxCushion, rafCalls, rafCallsAfterPush, p } = run(
        arrivals,
        60,
        {
          rafPeriodMs: FRAME_60_MS,
          rafOriginMs: arrivals[0][0],
        },
      );
      exactlyOnce(frames);
      expect(maxCushion).toBe(50);

      const zeroIdx = cushions.findIndex((c, i) => i >= 10 && c === 0);
      expect(zeroIdx).toBeGreaterThan(10);
      const clearSec = zeroIdx / 60;
      expect(clearSec, `60 fps S1 clear time ${clearSec.toFixed(2)} s`).toBeLessThanOrEqual(11.5);
      expect(p.cushion()).toBe(0);

      // Every frame after clearing stays at cushion 0 and is shown inside push() with no rAF hold.
      expect(rafCalls).toBe(rafCallsAfterPush[zeroIdx]);
      for (let i = zeroIdx + 1; i < arrivals.length; i++) {
        expect(cushions[i]).toBe(0);
        expect(frames[i].shows).toBe(1);
        expect(frames[i].shownAt).toBe(arrivals[i][0]);
      }
      const afterZeroAt = arrivals[zeroIdx + 1][0];
      let afterZeroShown = 0;
      for (let k = 0; k < shown.length; k++) {
        if (shown[k] < afterZeroAt) continue;
        afterZeroShown++;
        expect(shownInRaf[k]).toBe(false);
        expect(shownInRafArg[k]).toBe(false);
      }
      expect(afterZeroShown).toBe(arrivals.length - (zeroIdx + 1));
    });

    it("clears the same 4-frame 60 fps stall placed mid-session (at 30 s) back to cushion 0 with no rAF hold", () => {
      // 60 s at 60 fps: steady 6.5 ms bulk excess with a fast frame every 0.5 s, and a 4-frame
      // 60 ms stall at t = 30.1 s (frame 1806, preserving the base pin at frame 1800).
      const stallIdx = 30 * 60 + 6;
      const arrivals = stream(
        60 * 60,
        (i) => (i === stallIdx ? 80 : i % 30 === 0 ? 20 : 26.5),
        0,
        FRAME_60_MS,
      );
      const { frames, shown, shownInRaf, shownInRafArg, cushions, rafCalls, rafCallsAfterPush, p } = run(arrivals, 60, {
        rafPeriodMs: FRAME_60_MS,
        rafOriginMs: arrivals[0][0],
      });
      exactlyOnce(frames);

      // Before the mid-session stall: never engages and never touches rAF.
      expect(Math.max(...cushions.slice(0, stallIdx))).toBe(0);
      expect(rafCallsAfterPush[stallIdx - 1]).toBe(0);
      // With a full 3 s window (180 samples), p98 is the 4th-largest value: the 4th stall frame (+10 ms > 8.33 ms).
      expect(Math.max(...cushions.slice(stallIdx))).toBeCloseTo(10, 6);

      const zeroIdx = cushions.findIndex((c, i) => i >= stallIdx + 4 && c === 0);
      expect(zeroIdx).toBeGreaterThan(stallIdx + 4);
      const clearSec = (zeroIdx - stallIdx) / 60;
      expect(clearSec, `60 fps mid-session clear time ${clearSec.toFixed(2)} s`).toBeLessThanOrEqual(11.5);
      expect(p.cushion()).toBe(0);

      expect(rafCalls).toBe(rafCallsAfterPush[zeroIdx]);
      for (let i = zeroIdx + 1; i < arrivals.length; i++) {
        expect(cushions[i]).toBe(0);
        expect(frames[i].shows).toBe(1);
        expect(frames[i].shownAt).toBe(arrivals[i][0]);
      }
      const afterZeroAt = arrivals[zeroIdx + 1][0];
      let afterZeroShown = 0;
      for (let k = 0; k < shown.length; k++) {
        if (shown[k] < afterZeroAt) continue;
        afterZeroShown++;
        expect(shownInRaf[k]).toBe(false);
        expect(shownInRafArg[k]).toBe(false);
      }
      expect(afterZeroShown).toBe(arrivals.length - (zeroIdx + 1));
    });

    it("clears a 120 fps startup stall to cushion 0 with no rAF hold when steady excess sits between release and engage (3.25 ms)", () => {
      // 120 fps: RELEASE_FRAMES * 8.33 ms = 2.78 ms, ENGAGE_FRAMES * 8.33 ms = 4.17 ms.
      // 60 ms startup stall at t = 100 ms (frame 12), then steady 3.25 ms bulk excess with a fast
      // frame every 0.5 s (60 frames) over a 60 s session.
      const arrivals = stream(
        60 * 120,
        (i) => (i === 12 ? 80 : i % 60 === 0 ? 20 : 23.25),
        0,
        FRAME_MS,
      );
      const { frames, shown, shownInRaf, shownInRafArg, cushions, maxCushion, rafCalls, rafCallsAfterPush, p } = run(
        arrivals,
        120,
        {
          rafPeriodMs: FRAME_MS,
          rafOriginMs: arrivals[0][0],
        },
      );
      exactlyOnce(frames);
      expect(maxCushion).toBeCloseTo(25, 6);

      const zeroIdx = cushions.findIndex((c, i) => i >= 20 && c === 0);
      expect(zeroIdx).toBeGreaterThan(20);
      const clearSec = zeroIdx / 120;
      expect(clearSec, `120 fps S1 clear time ${clearSec.toFixed(2)} s`).toBeLessThanOrEqual(10.5);
      expect(p.cushion()).toBe(0);

      expect(rafCalls).toBe(rafCallsAfterPush[zeroIdx]);
      for (let i = zeroIdx + 1; i < arrivals.length; i++) {
        expect(cushions[i]).toBe(0);
        expect(frames[i].shows).toBe(1);
        expect(frames[i].shownAt).toBe(arrivals[i][0]);
      }
      const afterZeroAt = arrivals[zeroIdx + 1][0];
      let afterZeroShown = 0;
      for (let k = 0; k < shown.length; k++) {
        if (shown[k] < afterZeroAt) continue;
        afterZeroShown++;
        expect(shownInRaf[k]).toBe(false);
        expect(shownInRafArg[k]).toBe(false);
      }
      expect(afterZeroShown).toBe(arrivals.length - (zeroIdx + 1));
    });

    it("keeps a genuinely jittery link engaged past the release-hold window at 60 and 120 fps", () => {
      // Sustained excess above ENGAGE_FRAMES * quantum for 30 s (5x RELEASE_HOLD_MS):
      // 10 ms (> 8.33 ms) at 60 fps and 5 ms (> 4.17 ms) at 120 fps.
      const cases: [number, number][] = [
        [60, 10],
        [120, 5],
      ];
      for (const [fps, bulkExcessMs] of cases) {
        const fms = 1000 / fps;
        const fastEvery = fps / 2;
        const arrivals = stream(
          30 * fps,
          (i) => (i % fastEvery === 0 ? 20 : 20 + bulkExcessMs),
          0,
          fms,
        );
        const { frames, cushions, rafCalls, p } = run(arrivals, fps, {
          rafPeriodMs: fms,
          rafOriginMs: arrivals[0][0],
        });
        exactlyOnce(frames);
        expect(p.cushion(), `${fps} fps end cushion`).toBeCloseTo(bulkExcessMs, 6);
        expect(Math.min(...cushions.slice(10)), `${fps} fps min cushion after warmup`).toBeCloseTo(bulkExcessMs, 6);
        expect(rafCalls, `${fps} fps rafCalls`).toBeGreaterThan(25 * fps);
      }

      // Realistic 30 s RTT 50 ms + 10 ms jitter stream at 60 fps with engage-band crossings spread
      // across the entire run keeps its cushion engaged throughout without releasing to 0.
      const jittery = rtt50J10Stream(30 * 60);
      const res = run(jittery, 60, {
        rafPeriodMs: FRAME_60_MS,
        rafOriginMs: jittery[0][0],
      });
      exactlyOnce(res.frames);
      expect(Math.min(...res.cushions.slice(60)), "30 s RTT50J10 min cushion after 1 s").toBeGreaterThan(8);
      expect(res.p.cushion(), "30 s RTT50J10 end cushion").toBeGreaterThan(8);
      expect(res.rafCalls).toBeGreaterThan(1700);
    });
  });
});
