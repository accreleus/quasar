// Differential and regression tests for FeedbackRecorder against the 0.6.6 (develop) oracle (#1622).
//
// Invariants tested:
// - I1 (no new false loss): on every generated trace, every pkt_seq reported lost by the new
//   recorder is also reported lost by develop's recorder (lost(new) ⊆ lost(develop)).
// - I2 (no slower real outage, asserted for EVERY never-arriving pkt_seq that develop reports lost
//   across all traces including dynamic-cap traces, with 0 unreported):
//   Each such pkt_seq belongs to a gap opened when a later arrival passed it, and falls into one of
//   four exhaustive classes:
//   1. `fromOpen`: fits the open-time rate (the 0.6.6 rule) -> reported <= reachedAt.
//   2. `blackout`: wider than open-time rate after silence > cap -> reported <= reachedAt.
//   3. `judgedOutage`: wider than open-time rate, not after a blackout, not rescued (perMs === 0,
//      expired before judged, or initial width > widest at judgement) -> reported <= reachedAt.
//   4. `rescued`: wider than open-time rate, not after a blackout, rescued by the current
//      interval's rate (!fromOpen && !blackout && rescued) -> reported <= gapOpen + reorderMs +
//      HOLD_BACK_MS + one tick (or reachedAt if an earlier held gap delayed reaching it).
// - I2 vs I3 conflict: any causal recorder that fixes #1622 (I3) MUST hold a burst gap at the
//   tick where develop reports it lost; deleting the remaining arrivals after that tick gives a
//   prefix-identical trace where those never-filling packets wait up to reorderMs (<= 150 ms).
// - I3 (#1622 fixed): quiet scene followed by a reordered keyframe burst reports 0 loss across
//   all 100 phases where develop reports loss.
import { describe, expect, it } from "vitest";
import { FeedbackRecorder as DevelopFeedbackRecorder } from "./__oracle__/feedback-develop";
import { FeedbackRecorder, HOLD_BACK_MS, MAX_REORDER_MS, type FeedbackMessage } from "./feedback";
import { base64Bytes } from "./framing";

/** Deterministic PRNG seed and trace count for the differential property suite. */
const SEED = 0x1622_0607;
const TRACE_COUNT = 600;

/** Mulberry32 deterministic PRNG. */
function mulberry32(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** Deterministic per-datagram jitter hash (same as reorder.test.ts). */
const jitter = (spanMs: number) => (n: number) => {
  let h = Math.imul(n ^ (n >>> 16), 0x45d9f3b);
  h = Math.imul(h ^ (h >>> 16), 0x45d9f3b);
  return (((h ^ (h >>> 16)) >>> 0) % (spanMs * 1000)) / 1000;
};

/** Video datagram carrying `pktSeq`. */
function dgram(pktSeq: number): Uint8Array {
  const d = new Uint8Array(100);
  d[0] = 0x01;
  new DataView(d.buffer).setUint32(1, pktSeq >>> 0, true);
  return d;
}

/** Decode every `pkt_seq` marked `0xFFFF` (not received) in a feedback message. */
function lostSeqs(msg: FeedbackMessage): number[] {
  const raw = base64Bytes(msg.arrivals_b64);
  const view = new DataView(raw.buffer, raw.byteOffset, raw.byteLength);
  const out: number[] = [];
  for (let i = 0; i < msg.count; i++) {
    if (view.getUint16(i * 2, true) === 0xffff) out.push((msg.first_pkt_seq + i) >>> 0);
  }
  return out;
}

type RecorderLike = {
  capMs: () => number;
  reorderMs(now: number): number;
  record(datagram: Uint8Array, at: number): void;
  take(now: number): FeedbackMessage | null;
};

interface RunResult {
  msgs: (FeedbackMessage & { at: number })[];
  /** Map from `pkt_seq` reported lost to the tick timestamp when it was reported. */
  lostAt: Map<number, number>;
  /** Map from tick index to `reorderMs(tick)` read just after `take(tick)`. */
  reorderTrace: number[];
}

function runTrace(
  rec: RecorderLike,
  arrivals: [number, number][],
  ticks: number[],
  capAtTick?: (tickIdx: number) => number,
): RunResult {
  const msgs: (FeedbackMessage & { at: number })[] = [];
  const lostAt = new Map<number, number>();
  const reorderTrace: number[] = [];
  let i = 0;
  for (let ti = 0; ti < ticks.length; ti++) {
    const t = ticks[ti];
    if (capAtTick) {
      const cap = capAtTick(ti);
      rec.capMs = () => cap;
    }
    for (; i < arrivals.length && arrivals[i][0] <= t; i++) {
      rec.record(dgram(arrivals[i][1]), arrivals[i][0]);
    }
    const m = rec.take(t);
    reorderTrace.push(rec.reorderMs(t));
    if (m) {
      msgs.push({ ...m, at: t });
      if (m.lost > 0) for (const s of lostSeqs(m)) lostAt.set(s, t);
    }
  }
  return { msgs, lostAt, reorderTrace };
}

const MAX_COUNT = 8192;

/** Serial-number comparison: is `a` strictly after `b` in u32 arithmetic? */
const after = (a: number, b: number) => {
  const d = (a - b) >>> 0;
  return d !== 0 && d < 0x8000_0000;
};

/** Serial-number comparison: is `cursor` at or past `target`? */
const atOrPast = (cursor: number | null, target: number) =>
  cursor !== null && (cursor === target || (((cursor - target) >>> 0) < 0x8000_0000));

interface GeneratedTrace {
  arrivals: [number, number][];
  arrivalMap: Map<number, number>;
  ticks: number[];
  tickInterval: number;
  capSeries: number[];
  desc: string;
}

function generateTrace(rand: () => number, idx: number): GeneratedTrace {
  const startSeq = rand() < 0.15 ? 0xffff_ff80 : 0;
  const dynamicCap = rand() < 0.25;
  const baseCap = rand() < 0.1 ? -Infinity : Math.floor(rand() * (MAX_REORDER_MS + 1));
  const reorderSpan = rand() < 0.1 ? 0 : Math.floor(rand() * (MAX_REORDER_MS + 5));
  const tickInterval = 20 + Math.floor(rand() * 81); // 20..100 ms (§Feedback)
  const tickPhase = rand() * tickInterval;
  const segments = 3 + Math.floor(rand() * 6);

  const sent: { seq: number; sentAt: number; dropped: boolean; delay: number }[] = [];
  let t = 0;
  let seq = startSeq;
  const parts: string[] = [];

  for (let seg = 0; seg < segments; seg++) {
    const kind = rand();
    if (kind < 0.25) {
      // Quiet scene: 0.02..0.15 pkts/ms.
      const rate = 0.02 + rand() * 0.13;
      const dur = 150 + rand() * 450;
      const end = t + dur;
      while (t < end) {
        sent.push({ seq: seq >>> 0, sentAt: t, dropped: rand() < 0.01, delay: rand() * reorderSpan });
        seq = (seq + 1) >>> 0;
        t += 1 / rate;
      }
      parts.push(`quiet(${rate.toFixed(2)},${dur.toFixed(0)})`);
    } else if (kind < 0.5) {
      // Keyframe burst: 15..120 pkts over a few ms (some with partial drops).
      const n = 15 + Math.floor(rand() * 105);
      const dropFrac = rand() < 0.7 ? 0 : rand() * 0.45;
      for (let i = 0; i < n; i++) {
        sent.push({ seq: seq >>> 0, sentAt: t + i * 0.08, dropped: rand() < dropFrac, delay: rand() * reorderSpan });
        seq = (seq + 1) >>> 0;
      }
      t += n * 0.08 + 5;
      parts.push(`burst(${n},drop=${dropFrac.toFixed(2)})`);
    } else if (kind < 0.72) {
      // Steady medium/high rate: 0.2..4.5 pkts/ms.
      const rate = 0.2 + rand() * 4.3;
      const dur = 100 + rand() * 300;
      const end = t + dur;
      const dropP = rand() < 0.5 ? 0 : rand() * 0.05;
      while (t < end) {
        sent.push({ seq: seq >>> 0, sentAt: t, dropped: rand() < dropP, delay: rand() * reorderSpan });
        seq = (seq + 1) >>> 0;
        t += 1 / rate;
      }
      parts.push(`steady(${rate.toFixed(2)},${dur.toFixed(0)})`);
    } else if (kind < 0.88) {
      // Real outage: contiguous drop of 10..190 datagrams over 20..350 ms.
      const n = 10 + Math.floor(rand() * 190);
      const dur = 20 + rand() * 330;
      for (let i = 0; i < n; i++) {
        sent.push({ seq: seq >>> 0, sentAt: t + (i / n) * dur, dropped: true, delay: 0 });
        seq = (seq + 1) >>> 0;
      }
      t += dur;
      parts.push(`outage(${n},${dur.toFixed(0)}ms)`);
    } else {
      // Sender silence (pause with no drops): 50..300 ms.
      const dur = 50 + rand() * 250;
      t += dur;
      parts.push(`pause(${dur.toFixed(0)}ms)`);
    }
  }

  // Tail packets so every held gap flushes before the trace ends.
  for (let i = 0; i < 15; i++) {
    sent.push({ seq: seq >>> 0, sentAt: t + i * 20, dropped: false, delay: 0 });
    seq = (seq + 1) >>> 0;
  }

  const endT = t + 600;
  const arrivals: [number, number][] = [];
  const arrivalMap = new Map<number, number>();
  for (const p of sent) {
    if (!p.dropped) {
      const at = p.sentAt + 5 + p.delay;
      arrivals.push([at, p.seq]);
      arrivalMap.set(p.seq, at);
    }
  }
  arrivals.sort((a, b) => a[0] - b[0]);

  const ticks: number[] = [];
  for (let tk = tickPhase || tickInterval; tk <= endT; tk += tickInterval) ticks.push(tk);

  let curCap = baseCap;
  const capSeries = ticks.map(() => {
    if (dynamicCap && rand() < 0.18) {
      curCap = rand() < 0.15 ? -Infinity : Math.floor(rand() * (MAX_REORDER_MS + 1));
    }
    return curCap;
  });

  return {
    arrivals,
    arrivalMap,
    ticks,
    tickInterval,
    capSeries,
    desc: `trace#${idx} cap=${baseCap}${dynamicCap ? "(dyn)" : ""} span=${reorderSpan} tick=${tickInterval} [${parts.join(" -> ")}]`,
  };
}

/** Warm up a 150 ms reorder window with a baseline rate (valid on both develop and new). */
function warmup150MsWindow(): { arrivals: [number, number][]; seq: number } {
  const arrivals: [number, number][] = [];
  let seq = 0;
  // 0..45 ms: 25 packets -> take(50) sets perMs = 0.5/ms (allows 75).
  for (let i = 0; i < 25; i++) arrivals.push([i * 1.5, seq++]);
  // 55..75 ms: 10 single-datagram gaps filled 146 ms late (at 201..221 ms) -> reorderMs = 150 ms.
  for (let k = 0; k < 10; k++) {
    arrivals.push([55 + k * 2, seq + 1]);
    arrivals.push([55 + k * 2 + 146, seq]);
    seq += 2;
  }
  // One packet at 240 ms so take(250) emits and the 250..300 ms interval is cleanly 50 ms.
  arrivals.push([240, seq++]);
  return { arrivals, seq };
}

interface GapRecord {
  from: number;
  to: number;
  width: number;
  at: number;
  openCap: number;
  openPerMs: number;
  quietMs: number;
  fromOpen: boolean;
  blackout: boolean;
}

/** Reconstruct every gap opened by `tr.arrivals` alongside develop's open-time rate (`perMs`). */
function reconstructGaps(tr: GeneratedTrace, devMsgs: (FeedbackMessage & { at: number })[]): GapRecord[] {
  const gaps: GapRecord[] = [];
  let highest: number | null = null;
  let lastAt: number | null = null;
  let devPerMs = 0;
  let devLastTake = 0;
  let devReceived = 0;
  let devMi = 0;
  let ai = 0;

  for (let ti = 0; ti < tr.ticks.length; ti++) {
    const t = tr.ticks[ti];
    const openCap = Math.min(MAX_REORDER_MS, tr.capSeries[ti]);
    for (; ai < tr.arrivals.length && tr.arrivals[ai][0] <= t; ai++) {
      const [at, seq] = tr.arrivals[ai];
      const quietMs = at - (lastAt ?? at);
      lastAt = at;
      if (highest === null || after(seq, highest)) {
        const width = (seq - (highest ?? seq) - 1) >>> 0;
        if (highest !== null && width > 0) {
          const fromOpen = width <= devPerMs * openCap;
          const blackout = !fromOpen && quietMs > openCap;
          gaps.push({
            from: (highest + 1) >>> 0,
            to: seq,
            width,
            at,
            openCap,
            openPerMs: devPerMs,
            quietMs,
            fromOpen,
            blackout,
          });
        }
        highest = seq;
      }
      devReceived++;
    }
    if (devMi < devMsgs.length && devMsgs[devMi].at === t) {
      const interval = Math.max(t - devLastTake, 1);
      devPerMs = devReceived / interval;
      devLastTake = t;
      devReceived = 0;
      devMi++;
    }
  }
  return gaps;
}

describe("FeedbackRecorder differential invariants vs 0.6.6 develop (#1622)", () => {
  it(`I1 (no new false loss) & I2 (every never-arriving loss classified and bounded) across ${TRACE_COUNT} seeded traces (seed=0x${SEED.toString(16)})`, () => {
    const rand = mulberry32(SEED);
    const i1Violations: string[] = [];
    const i2Violations: string[] = [];
    const i2Counts = { fromOpen: 0, blackout: 0, judgedOutage: 0, rescued: 0, unreported: 0 };

    for (let idx = 0; idx < TRACE_COUNT; idx++) {
      const tr = generateTrace(rand, idx);
      const dev = new DevelopFeedbackRecorder(0);
      const cur = new FeedbackRecorder(0);
      const capAt = (ti: number) => tr.capSeries[ti];
      const devRes = runTrace(dev, tr.arrivals, tr.ticks, capAt);
      const curRes = runTrace(cur, tr.arrivals, tr.ticks, capAt);

      // I1: every pkt_seq reported lost by the new recorder is also reported lost by develop.
      for (const [s, curAt] of curRes.lostAt) {
        if (!devRes.lostAt.has(s)) {
          i1Violations.push(`${tr.desc}: seq=${s} lost at ${curAt.toFixed(1)} (arr=${tr.arrivalMap.get(s)?.toFixed(1) ?? "never"}) not lost in develop`);
          break;
        }
      }

      // Precompute per-tick cursor and arrival counts for `cur` so every never-arriving loss
      // develop reports can be classified and checked independently.
      const gaps = reconstructGaps(tr, devRes.msgs);
      const gapBySeq = new Map<number, GapRecord>();
      for (const g of gaps) {
        for (let s = g.from; s !== g.to; s = (s + 1) >>> 0) {
          if (!tr.arrivalMap.has(s)) gapBySeq.set(s, g);
        }
      }

      // Per-tick cursor before/after `cur.take(t)`, plus arrival prefix counts and `cur`'s last
      // emitted message timestamp entering each tick.
      const curBefore: (number | null)[] = new Array(tr.ticks.length);
      const curAfter: (number | null)[] = new Array(tr.ticks.length);
      const curPrevMsgAt: number[] = new Array(tr.ticks.length);
      const curPrevMsgArrIdx: number[] = new Array(tr.ticks.length);
      const arrCountAtTick: number[] = new Array(tr.ticks.length);
      const maxArrAtTick: number[] = new Array(tr.ticks.length);
      {
        let mi = 0;
        let curEnd: number | null = null;
        let lastMsgAt = 0;
        let lastMsgArrCount = 0;
        let ai = 0;
        let lastArrAt = -Infinity;
        for (let ti = 0; ti < tr.ticks.length; ti++) {
          const t = tr.ticks[ti];
          while (ai < tr.arrivals.length && tr.arrivals[ai][0] <= t) {
            lastArrAt = tr.arrivals[ai][0];
            ai++;
          }
          arrCountAtTick[ti] = ai;
          maxArrAtTick[ti] = lastArrAt;
          curBefore[ti] = curEnd;
          curPrevMsgAt[ti] = lastMsgAt;
          curPrevMsgArrIdx[ti] = lastMsgArrCount;
          if (mi < curRes.msgs.length && curRes.msgs[mi].at === t) {
            curEnd = (curRes.msgs[mi].first_pkt_seq + curRes.msgs[mi].count) >>> 0;
            lastMsgAt = t;
            lastMsgArrCount = ai;
            mi++;
          }
          curAfter[ti] = curEnd;
        }
      }

      const lastTick = tr.ticks[tr.ticks.length - 1];
      let traceFailed = false;

      // I2: check EVERY pkt_seq that develop reports lost and that never arrives, on EVERY trace.
      for (const [s, devAt] of devRes.lostAt) {
        if (tr.arrivalMap.has(s)) continue; // arrived late; not a real loss

        const curAt = curRes.lostAt.get(s);
        // MUST A: a never-arriving loss develop reports must also be reported by `cur`, unless the
        // trace ends before devAt + MAX_REORDER_MS + one tick.
        if (curAt === undefined) {
          i2Counts.unreported++;
          if (lastTick >= devAt + MAX_REORDER_MS + tr.tickInterval && !traceFailed) {
            i2Violations.push(`${tr.desc}: seq=${s} unreported by new (devAt=${devAt.toFixed(1)}, lastTick=${lastTick.toFixed(1)})`);
            traceFailed = true;
          }
          continue;
        }

        const g = gapBySeq.get(s);
        if (!g) {
          i2Violations.push(`${tr.desc}: seq=${s} has no reconstructed gap (devAt=${devAt.toFixed(1)})`);
          traceFailed = true;
          break;
        }

        // First tick >= devAt where `cur` reaches `s` (no earlier held gap < g.from and within MAX_COUNT).
        let reachedTi = -1;
        for (let ti = 0; ti < tr.ticks.length; ti++) {
          if (tr.ticks[ti] < devAt) continue;
          const before = curBefore[ti];
          const afterCursor = curAfter[ti];
          const reachedGap = atOrPast(before, g.from) || atOrPast(afterCursor, g.from);
          const inCount = before === null || ((s - before) >>> 0) < MAX_COUNT || atOrPast(afterCursor, (s + 1) >>> 0);
          if (reachedGap && inCount) {
            reachedTi = ti;
            break;
          }
        }
        const reachedAt = reachedTi >= 0 ? tr.ticks[reachedTi] : devAt;

        // First tick where `cur.take` reaches `g` to judge it (g.at + HOLD_BACK_MS <= t and cursor >= g.from).
        let judgeTi = -1;
        for (let ti = 0; ti < tr.ticks.length; ti++) {
          if (tr.ticks[ti] < g.at + HOLD_BACK_MS) continue;
          if (atOrPast(curBefore[ti], g.from) || atOrPast(curAfter[ti], g.from)) {
            judgeTi = ti;
            break;
          }
        }

        // Classify into the four exhaustive I2 classes.
        let cls: "fromOpen" | "blackout" | "judgedOutage" | "rescued";
        if (g.fromOpen) {
          cls = "fromOpen";
        } else if (g.blackout) {
          cls = "blackout";
        } else {
          // Pending candidate: rescued iff openPerMs > 0, not expired before judgeTi, and initial
          // width fits the current interval's rate at judgeTi.
          let rescued = false;
          if (g.openPerMs > 0 && judgeTi >= 0) {
            const expired = maxArrAtTick[judgeTi] - g.at > MAX_REORDER_MS;
            if (!expired) {
              const interval = Math.max(tr.ticks[judgeTi] - curPrevMsgAt[judgeTi], 1);
              const received = arrCountAtTick[judgeTi] - curPrevMsgArrIdx[judgeTi];
              const cap = Math.max(0, Math.min(MAX_REORDER_MS, tr.capSeries[judgeTi]));
              const widest = (received / interval) * cap;
              rescued = g.width <= widest;
            }
          }
          cls = rescued ? "rescued" : "judgedOutage";
        }
        i2Counts[cls]++;

        if (cls === "rescued") {
          // Bound: gapOpen + reorderMs + HOLD_BACK_MS + one tick (using reorderMs at the last
          // holding tick before curAt, or at curAt if reported immediately at judgeTi), or
          // reachedAt if an earlier held gap delayed reaching it.
          const curTi = tr.ticks.indexOf(curAt);
          const holdReorderMs = curTi > 0 && curTi > judgeTi ? curRes.reorderTrace[curTi - 1] : curRes.reorderTrace[curTi];
          const bound = Math.max(reachedAt, g.at + holdReorderMs + HOLD_BACK_MS + tr.tickInterval);
          if (curAt > bound + 1e-9 && !traceFailed) {
            i2Violations.push(
              `${tr.desc}: rescued seq=${s} [${g.from},${g.to}) w=${g.width} gapOpen=${g.at.toFixed(1)} devAt=${devAt.toFixed(1)} curAt=${curAt.toFixed(1)} bound=${bound.toFixed(1)} (reorderMs=${holdReorderMs}, tick=${tr.tickInterval})`,
            );
            traceFailed = true;
          }
        } else {
          // fromOpen, blackout, and judgedOutage stay <= reachedAt (no later than develop).
          if (curAt > reachedAt + 1e-9 && !traceFailed) {
            i2Violations.push(
              `${tr.desc}: ${cls} seq=${s} [${g.from},${g.to}) w=${g.width} gapOpen=${g.at.toFixed(1)} devAt=${devAt.toFixed(1)} curAt=${curAt.toFixed(1)} reachedAt=${reachedAt.toFixed(1)}`,
            );
            traceFailed = true;
          }
        }
      }
    }

    expect(i1Violations).toEqual([]);
    expect(i2Counts.unreported).toBe(0);
    expect(i2Violations).toEqual([]);
    // Sanity: every class is exercised across the seeded traces.
    expect(i2Counts.fromOpen).toBeGreaterThan(0);
    expect(i2Counts.blackout).toBeGreaterThan(0);
    expect(i2Counts.judgedOutage).toBeGreaterThan(0);
    expect(i2Counts.rescued).toBeGreaterThan(0);
  });

  it("explicitly demonstrates the I2-vs-I3 causality conflict on prefix-identical traces", () => {
    // Quiet scene (60 fps = 1 pkt / 16.67 ms -> perMs = 0.06/ms -> develop allows 9) on a 40 ms
    // reordering link, followed by a 73-fragment keyframe burst at t = 5020 ms.
    const sentAt: number[] = [];
    for (let f = 0; f * (1000 / 60) < 5020; f++) sentAt.push(f * (1000 / 60));
    const kfStart = sentAt.length;
    for (let i = 0; i < 73; i++) sentAt.push(5020 + i * 0.1);
    for (let f = Math.ceil(5020 / (1000 / 60)); f * (1000 / 60) < 6020; f++) sentAt.push(f * (1000 / 60));

    // Reordered trace (I3): 51 keyframe fragments arrive by 5050 ms; 22 arrive at 5055 ms (30 ms late).
    const reordered: [number, number][] = sentAt
      .map((t, s): [number, number] => {
        if (s >= kfStart && s < kfStart + 73) {
          const idx = s - kfStart;
          if (idx === 72) return [5025, s]; // opens the 72-wide gap at 5025 ms (<= 5050 - 5)
          if (idx < 50) return [5026 + idx * 0.4, s]; // 50 fragments arrive before 5050 ms
          return [5055 + (idx - 50) * 0.1, s]; // 22 fragments arrive 30 ms late, after 5050 ms
        }
        return [t + 5 + jitter(40)(s), s];
      })
      .sort((a, b) => a[0] - b[0]);

    // Dropped trace (prefix-identical up to 5050 ms): the 22 still-missing fragments never arrive.
    const dropped = reordered.filter(([, s]) => !(s >= kfStart + 50 && s < kfStart + 72));

    const ticks: number[] = [];
    for (let t = 50; t <= 6500; t += 50) ticks.push(t);

    const devReord = runTrace(new DevelopFeedbackRecorder(0), reordered, ticks);
    const curReord = runTrace(new FeedbackRecorder(0), reordered, ticks);
    const devDrop = runTrace(new DevelopFeedbackRecorder(0), dropped, ticks);
    const curDrop = runTrace(new FeedbackRecorder(0), dropped, ticks);

    // On the reordered trace (I3): develop reports all 22 keyframe fragments lost at 5050 ms;
    // new reports 0 loss across the entire trace.
    for (let s = kfStart + 50; s < kfStart + 72; s++) expect(devReord.lostAt.get(s)).toBe(5050);
    expect(curReord.lostAt.size).toBe(0);

    // On the prefix-identical dropped trace: develop reports at 5050 ms; any causal recorder
    // satisfying I3 MUST hold at 5050 ms and report once the 40 ms reorder window passes (5100 ms).
    for (let s = kfStart + 50; s < kfStart + 72; s++) {
      expect(devDrop.lostAt.get(s)).toBe(5050);
      expect(curDrop.lostAt.get(s)).toBe(5100);
    }
  });

  it("regression (reviewer MUST #1): holds a 39-fragment gap whether it opens at 342 ms or inside 350 ms holdback at 347 ms", () => {
    for (const gapOpenAt of [342, 347]) {
      const { arrivals, seq: s0 } = warmup150MsWindow();
      let seq = s0;
      // 250..295 ms: 25 packets -> take(300) sets perMs = 0.5/ms (allows 75).
      for (let i = 0; i < 25; i++) arrivals.push([250 + i * 1.8, seq++]);
      // Sparse 300..350 ms: 7 packets at 340 ms, then 39-fragment gap opened at gapOpenAt.
      for (let i = 0; i < 7; i++) arrivals.push([340 + i * 0.2, seq++]);
      const gapStart = seq;
      const gapHi = seq + 39;
      arrivals.push([gapOpenAt, gapHi]);
      // All 39 arrive at 417 ms (inside the 150 ms reorder window).
      for (let i = 0; i < 39; i++) arrivals.push([417 + i * 0.05, gapStart + i]);
      arrivals.push([460, gapHi + 1]);
      arrivals.sort((a, b) => a[0] - b[0]);

      const ticks = [50, 100, 150, 200, 250, 300, 350, 400, 450, 500];
      const devRes = runTrace(new DevelopFeedbackRecorder(0), arrivals, ticks);
      const curRes = runTrace(new FeedbackRecorder(0), arrivals, ticks);

      // Count losses on the 39-fragment gap [gapStart, gapHi).
      const countGapLost = (m: Map<number, number>) => {
        let n = 0;
        for (let s = gapStart; s < gapHi; s++) if (m.has(s)) n++;
        return n;
      };
      expect(countGapLost(devRes.lostAt)).toBe(0);
      expect(countGapLost(curRes.lostAt)).toBe(0);
    }
  });

  it("regression (reviewer MUST #2): reports a real 40-datagram outage at 400 ms when previous interval allows 75 and current allows 3", () => {
    const { arrivals, seq: s0 } = warmup150MsWindow();
    let seq = s0;
    // 250..295 ms: 1 packet -> take(300) sets perMs = 0.02/ms (allows 3).
    arrivals.push([280, seq++]);
    // 300..344 ms: 24 packets, plus gap opener at 347 ms (inside 350 ms holdback -> 25 total ->
    // take(350) sets perMs = 0.5/ms, allowing 75).
    for (let i = 0; i < 24; i++) arrivals.push([301 + i * 1.8, seq++]);
    const gapStart = seq;
    const gapHi = seq + 40;
    arrivals.push([347, gapHi]);
    // 350..400 ms: 1 packet -> current interval rate = 0.02/ms (allows 3).
    arrivals.push([380, gapHi + 1]);
    // Subsequent arrivals keep ticks firing (avoiding 497..500 so a held gap would reach 550 ms).
    for (let t = 420; t <= 480; t += 20) arrivals.push([t, gapHi + 2 + Math.floor((t - 420) / 20)]);
    arrivals.push([510, gapHi + 10], [560, gapHi + 11]);
    arrivals.sort((a, b) => a[0] - b[0]);

    const ticks = [50, 100, 150, 200, 250, 300, 350, 400, 450, 500, 550, 600];
    const devRes = runTrace(new DevelopFeedbackRecorder(0), arrivals, ticks);
    const curRes = runTrace(new FeedbackRecorder(0), arrivals, ticks);

    // Both develop and the new recorder report all 40 lost at 400 ms (not held to 550 ms).
    expect(devRes.lostAt.get(gapStart)).toBe(400);
    expect(curRes.lostAt.get(gapStart)).toBe(400);
    for (let s = gapStart; s < gapHi; s++) expect(curRes.lostAt.get(s)).toBe(400);
  });

  it("regression (round-1 8/39): holds a 39-fragment gap when the current tick is sparse, matching develop", () => {
    const arrivals: [number, number][] = [];
    let seq = 0;
    // Warm up perMs so develop times the 10 late packets too.
    for (let s = 0; s < 10; s++) arrivals.push([s, seq++]);
    // 50..110 ms: 10 single-datagram gaps filled 33 ms late (35 ms window) + 1 anchor = 21 in 60 ms (0.35/ms -> 52.5).
    arrivals.push([50, seq++]);
    for (let k = 0; k < 10; k++) {
      arrivals.push([50 + k, seq + 1]);
      arrivals.push([50 + k + 33, seq]);
      seq += 2;
    }
    // Sparse current interval (8 fragments in 37 ms -> 32.4 < 39); remaining 39 arrive at 151 ms.
    for (let i = 0; i < 7; i++) arrivals.push([140, seq++]);
    const gapStart = seq;
    const gapHi = seq + 39;
    arrivals.push([141, gapHi]);
    for (let i = 0; i < 39; i++) arrivals.push([151, gapStart + i]);
    arrivals.sort((a, b) => a[0] - b[0]);

    const ticks = [50, 110, 147, 170];
    const devRes = runTrace(new DevelopFeedbackRecorder(0), arrivals, ticks);
    const curRes = runTrace(new FeedbackRecorder(0), arrivals, ticks);

    expect(devRes.lostAt.size).toBe(0);
    expect(curRes.lostAt.size).toBe(0);
  });

  it("I3 (#1622): reports zero loss on a reordered keyframe after a quiet scene where develop loses packets", () => {
    let devFailingPhases = 0;
    const curFailingPhases: string[] = [];

    for (let phase = 0; phase < 50; phase += 0.5) {
      const keyAt = 5_000 + phase;
      const sentAt: number[] = [];
      for (let f = 0; f * (1000 / 60) < keyAt; f++) sentAt.push(f * (1000 / 60));
      for (let i = 0; i < 73; i++) sentAt.push(keyAt + i * 0.1);
      for (let f = Math.ceil(keyAt / (1000 / 60)); f * (1000 / 60) < keyAt + 1000; f++) sentAt.push(f * (1000 / 60));

      const arrivals: [number, number][] = sentAt
        .map((t, s): [number, number] => [t + 5 + jitter(40)(s), s])
        .sort((a, b) => a[0] - b[0]);
      const ticks: number[] = [];
      for (let t = 50; t <= keyAt + 1500; t += 50) ticks.push(t);

      const devRes = runTrace(new DevelopFeedbackRecorder(0), arrivals, ticks);
      const curRes = runTrace(new FeedbackRecorder(0), arrivals, ticks);

      if (devRes.lostAt.size > 0) devFailingPhases++;
      if (curRes.lostAt.size > 0) curFailingPhases.push(`phase=${phase}: ${curRes.lostAt.size} lost`);
    }

    expect(devFailingPhases).toBeGreaterThan(50);
    expect(curFailingPhases).toEqual([]);
  });
});
