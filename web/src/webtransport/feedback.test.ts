import { describe, expect, it } from "vitest";
import { FeedbackRecorder, MAX_GAPS } from "./feedback";
import { base64Bytes } from "./framing";

/** A datagram on `channel` carrying `pktSeq` (§Channels: bytes 1..5). */
function dgram(pktSeq: number, channel = 0x01, size = 100): Uint8Array {
  const d = new Uint8Array(size);
  d[0] = channel;
  new DataView(d.buffer).setUint32(1, pktSeq >>> 0, true);
  return d;
}

const arrivals = (b64: string) => {
  const b = base64Bytes(b64);
  return Array.from({ length: b.length / 2 }, (_, i) => new DataView(b.buffer).getUint16(i * 2, true));
};

describe("FeedbackRecorder", () => {
  it("reports each pkt_seq in order: arrival in 50 µs units after the earliest, 0xFFFF for a gap", () => {
    const r = new FeedbackRecorder(0);
    r.record(dgram(10), 5.0);
    r.record(dgram(12, 0x02), 5.25);
    r.record(dgram(13, 0x04), 6.0);
    const m = r.take(50)!;
    expect(m).toMatchObject({ type: "feedback", seq: 1, first_pkt_seq: 10, count: 4, ref_us: 5000, lost: 1, interval_ms: 50 });
    expect(arrivals(m.arrivals_b64)).toEqual([0, 0xffff, 5, 20]);
    // 300 bytes over 50 ms.
    expect(m.recv_kbps).toBe(48);
  });

  it("continues the next message where the last ended, and sends nothing while no datagram arrives", () => {
    const r = new FeedbackRecorder(0);
    r.record(dgram(1), 1);
    expect(r.take(50)).toMatchObject({ first_pkt_seq: 1, count: 1 });
    expect(r.take(100)).toBeNull();
    r.record(dgram(1), 101); // already reported: ignored
    r.record(dgram(3), 102);
    expect(r.take(150)).toMatchObject({ seq: 2, first_pkt_seq: 2, count: 2, lost: 1, interval_ms: 100 });
  });

  it("holds back the newest 5 ms, so a datagram reordered by less is no loss", () => {
    const r = new FeedbackRecorder(0);
    r.record(dgram(1), 10);
    r.record(dgram(3), 12);
    expect(r.take(15.5)).toMatchObject({ first_pkt_seq: 1, count: 1, lost: 0 });
    r.record(dgram(2), 16);
    expect(r.take(25)).toMatchObject({ first_pkt_seq: 2, count: 2, lost: 0 });
  });

  it("wraps pkt_seq and ignores channels without one", () => {
    const r = new FeedbackRecorder(0);
    r.record(dgram(0xffff_ffff), 1);
    r.record(dgram(0), 2);
    r.record(dgram(1, 0x03), 2);
    expect(r.take(50)).toMatchObject({ first_pkt_seq: 0xffff_ffff, count: 2, lost: 0 });
  });

  it("reports a 0x06 audio copy by its own pkt_seq, so the agent does not read it as lost", () => {
    const r = new FeedbackRecorder(0);
    r.record(dgram(1, 0x02), 1);
    r.record(dgram(2, 0x06), 2);
    r.record(dgram(3, 0x02), 3);
    expect(r.take(50)).toMatchObject({ first_pkt_seq: 1, count: 3, lost: 0 });
  });

  it("reports at most 8192 per message and the rest in the next", () => {
    const r = new FeedbackRecorder(0);
    for (let s = 0; s < 9000; s++) r.record(dgram(s, 0x01, 5), 1);
    expect(r.take(50)).toMatchObject({ first_pkt_seq: 0, count: 8192 });
    expect(r.take(100)).toMatchObject({ first_pkt_seq: 8192, count: 808 });
  });

  describe("takeLate (#1330)", () => {
    it("counts each datagram that fills a gap a later one opened, once, and starts again from 0", () => {
      const r = new FeedbackRecorder(0);
      for (let ms = 0; ms < 100; ms++) r.record(dgram(ms), ms); // a rate, for the gap bound
      r.take(100);
      r.record(dgram(102), 101);
      r.record(dgram(100), 102);
      r.record(dgram(101), 103);
      expect(r.takeLate()).toBe(2);
      expect(r.takeLate()).toBe(0);
    });

    it("counts none on a path that loses without reordering", () => {
      const r = new FeedbackRecorder(0);
      for (let s = 0; s < 1_000; s++) if (s % 10 !== 3) r.record(dgram(s), s);
      r.take(1_000);
      expect(r.takeLate()).toBe(0);
    });

    it("keeps what fills a gap out of the reorder window until a message has judged the gap", () => {
      const r = new FeedbackRecorder(0);
      for (let s = 0; s < 100; s++) r.record(dgram(s), s); // one a millisecond
      r.take(100);
      // A 200-datagram gap, of which 8 come before the next message.
      r.record(dgram(300), 101);
      for (let s = 100; s < 108; s++) r.record(dgram(s), s + 2);
      expect(r.reorderMs(110)).toBe(0);
      r.take(150); // 192 still missing, wider than reordering opens at this rate: an outage
      expect(r.takeLate()).toBe(0);
      expect(r.reorderMs(150)).toBe(0);
    });

    it("judges a gap whole: fills that split it do not publish through a narrow remainder", () => {
      const r = new FeedbackRecorder(0);
      for (let s = 0; s < 100; s++) r.record(dgram(s), s); // one a millisecond
      r.take(100);
      // [100, 300) missing; 101..108 come, leaving 100 alone on the left and 191 on the right.
      r.record(dgram(300), 101);
      for (let s = 101; s < 109; s++) r.record(dgram(s), s + 2);
      r.take(150);
      expect(r.takeLate()).toBe(0);
      expect(r.reorderMs(150)).toBe(0);
    });

    it("a gap that lost part of its tracking never counts as all arrived", () => {
      const r = new FeedbackRecorder(0);
      r.record(dgram(0), 0);
      r.record(dgram(20_000), 1);
      // Every even one splits the gap: past MAX_GAPS ranges the oldest go, still missing.
      for (let s = 2; s < 20_000; s += 2) r.record(dgram(s), 2);
      // Every odd one still tracked comes; the evicted ones never do.
      for (let s = 3; s < 20_000; s += 2) r.record(dgram(s), 3);
      expect(r.takeLate()).toBe(0);
      expect(r.reorderMs(3)).toBe(0);
      expect(r.take(10)!.lost).toBeGreaterThan(0);
    });

    it("expires a gap before a fill can reach it past the 150 ms bound", () => {
      const r = new FeedbackRecorder(0);
      // Eight one-datagram gaps, each filled 151 ms after it opened, with no message between.
      for (let k = 0; k <= 8; k++) r.record(dgram(2 * k), k * 0.1);
      for (let k = 0; k < 8; k++) r.record(dgram(2 * k + 1), (k + 1) * 0.1 + 151);
      expect(r.takeLate()).toBe(0);
      expect(r.reorderMs(152)).toBe(0);
    });

    it("drops lateness a late take() would publish after the history has aged out (#1726)", () => {
      const r = new FeedbackRecorder(0);
      for (let s = 0; s < 10; s++) r.record(dgram(s), s * 20); // 0.05 a millisecond
      r.take(200);
      // [11, 20) is wider than that rate opens at, so it waits to be judged; 8 of its 9 fill at ~1 ms.
      r.record(dgram(10), 200);
      r.record(dgram(20), 200.5);
      for (let s = 21; s < 80; s++) r.record(dgram(s), 200.6);
      for (let s = 11; s < 19; s++) r.record(dgram(s), 201);
      r.take(1_300); // the timer fired late: the gap is judged a reordering, 1.1 s after its fills
      expect(r.takeLate()).toBe(0);
      expect(r.reorderMs(1_300)).toBe(0);
    });

    it("keeps what fills a pending gap as a histogram, not one entry per datagram", () => {
      const r = new FeedbackRecorder(0);
      for (let s = 0; s < 8_700; s++) r.record(dgram(s), s / 87); // 87 a millisecond
      r.take(100);
      // A 13,000 gap, 12,000 of it filled before the next message.
      r.record(dgram(21_700), 100.1);
      for (let s = 8_700; s < 20_700; s++) r.record(dgram(s), 100.2 + (s - 8_700) / 300);
      const gaps = (r as unknown as { gaps: { gap: { late: unknown[] | null } }[] }).gaps;
      for (const m of gaps) expect(m.gap.late?.length ?? 0).toBeLessThanOrEqual(150 / 5);
    });

    it("never holds what survives of a gap that lost a range to eviction", () => {
      const r = new FeedbackRecorder(0);
      r.capMs = () => 75;
      // Ten one-datagram gaps, each filled 60 ms after it opened: the window opens.
      const warm: [number, number][] = [[0, 0]];
      for (let k = 0; k < 10; k++) warm.push([2 * k + 2, k], [2 * k + 1, k + 60]);
      for (const [s, at] of warm.sort((a, b) => a[1] - b[1])) r.record(dgram(s), at);
      expect(r.take(80)).toMatchObject({ first_pkt_seq: 0, count: 21, lost: 0 });
      // [21, 14213) missing; filling every other one from 6021 leaves 6000 at the bottom and 4096
      // singles: one range past MAX_GAPS, so the 6000 go.
      r.record(dgram(14_213), 81);
      for (let s = 6_021; s < 14_213; s += 2) r.record(dgram(s), 82);
      // 10,096 missing, over what arrives in the hold at this rate (4097 in 50 ms, 75 ms hold): an
      // outage, though only the 4096 singles are still tracked: none of it is held, over two messages.
      expect(r.take(130)).toMatchObject({ first_pkt_seq: 21, count: 8192, lost: 7096 });
      expect(r.take(180)).toMatchObject({ first_pkt_seq: 8213, count: 6001, lost: 3000 });
    });

    it("bounds the gaps it holds, however many open at once", () => {
      const r = new FeedbackRecorder(0);
      // Every other datagram missing: 10,000 gaps within 100 ms.
      for (let s = 0; s < 20_000; s += 2) r.record(dgram(s), s / 200);
      expect((r as unknown as { gaps: unknown[] }).gaps.length).toBeLessThanOrEqual(MAX_GAPS);
    });

    it("holds a gap a sparse interval's rate would call an outage, by the open-time rate (#1622)", () => {
      const r = new FeedbackRecorder(0);
      // Establish a baseline rate first (matching 0.6.6's open-time window warmup).
      for (let s = 0; s < 10; s++) r.record(dgram(s), s);
      expect(r.take(50)).toMatchObject({ first_pkt_seq: 0, count: 10, lost: 0 });
      // Ten one-datagram gaps each filled 33 ms late: a 35 ms window, and 21 datagrams in 60 ms.
      r.record(dgram(10), 50);
      for (let k = 0; k < 10; k++) {
        r.record(dgram(10 + 2 * k + 2), 50 + k);
        r.record(dgram(10 + 2 * k + 1), 50 + k + 33);
      }
      expect(r.take(110)).toMatchObject({ first_pkt_seq: 10, count: 21, lost: 0 });
      expect(r.reorderMs(110)).toBe(35);
      // A keyframe burst of 47 after a quiet scene: 8 fragments before the tick, the other 39 after.
      // 8 in 37 ms is 32 over the 150 ms hold, under the 39 missing; the open-time rate (52.5) holds it.
      for (let s = 31; s < 38; s++) r.record(dgram(s), 140);
      r.record(dgram(77), 141);
      expect(r.take(147)).toMatchObject({ first_pkt_seq: 31, count: 7, lost: 0 });
      for (let s = 38; s < 77; s++) r.record(dgram(s), 151);
      expect(r.take(170)).toMatchObject({ first_pkt_seq: 38, count: 40, lost: 0 });
    });

    it("does not time a gap a message found wider than reordering could open, even when the burst fills it", () => {
      const run = (gap: number) => {
        const r = new FeedbackRecorder(0);
        let t = 0;
        // About one datagram a millisecond, with a message every 50 ms; the gap opens at 100 ms.
        for (let s = 0; s < 100; s++) r.record(dgram(s), t++);
        r.take(t);
        for (let s = 100 + gap; s < 200 + gap; s++) {
          r.record(dgram(s), t++);
          if (t === 150) r.take(t);
        }
        for (let s = 100; s < 100 + gap; s++) r.record(dgram(s), t);
        return r.takeLate();
      };
      expect(run(50)).toBe(50); // within the 150 ms bound at this rate: reordering
      expect(run(300)).toBe(0); // an outage, filled late: not reordering
    });
  });

  describe("drainLateness (#1446)", () => {
    it("assigns each fill to one monotonic one-second window: 970-977 ms fills never appear at 1950 or 2000 ms", () => {
      const r = new FeedbackRecorder(0);
      // 8 gaps opened at 935..942 ms and filled 35 ms later at 970..977 ms (all in window 0).
      r.record(dgram(0), 934);
      for (let k = 0; k < 8; k++) {
        r.record(dgram(2 * k + 2), 935 + k);
      }
      for (let k = 0; k < 8; k++) {
        r.record(dgram(2 * k + 1), 970 + k);
      }
      expect(r.drainLateness(1_000)).toEqual([{ window: 0, samples: 8, p99Ms: 35, expired: 0 }]);
      expect(r.drainLateness(1_950)).toEqual([]);
      expect(r.drainLateness(2_000)).toEqual([{ window: 1, samples: 0, p99Ms: null, expired: 0 }]);
    });

    it("keeps a late 1100 ms drain and an on-time 2000 ms drain disjoint without dropping the second window", () => {
      const r = new FeedbackRecorder(0);
      // Window 0 ([0, 1000)): 8 fills at 535..542 ms (35 ms late).
      r.record(dgram(0), 499);
      for (let k = 0; k < 8; k++) r.record(dgram(2 * k + 2), 500 + k);
      for (let k = 0; k < 8; k++) r.record(dgram(2 * k + 1), 535 + k);
      // Window 1 ([1000, 2000)): 4 fills before the late 1100 ms drain (at 1045..1048 ms)
      // and 4 more after (at 1545..1548 ms), all 35 ms late.
      for (let k = 8; k < 12; k++) r.record(dgram(2 * k + 2), 1_010 + (k - 8));
      for (let k = 8; k < 12; k++) r.record(dgram(2 * k + 1), 1_045 + (k - 8));
      expect(r.drainLateness(1_100)).toEqual([{ window: 0, samples: 8, p99Ms: 35, expired: 0 }]);
      for (let k = 12; k < 16; k++) r.record(dgram(2 * k + 2), 1_510 + (k - 12));
      for (let k = 12; k < 16; k++) r.record(dgram(2 * k + 1), 1_545 + (k - 12));
      expect(r.drainLateness(2_000)).toEqual([{ window: 1, samples: 8, p99Ms: 35, expired: 0 }]);
    });

    it("counts datagrams whose gap expired past MAX_REORDER_MS without arriving, and 0 when every gap fills", () => {
      const r = new FeedbackRecorder(0);
      r.record(dgram(0), 100);
      // Seq 1 and 2 never arrive (gap of 2 opened at 105 ms); seq 3 arrives at 105 ms.
      r.record(dgram(3), 105);
      // Seq 4 arrives 151 ms later at 256 ms -> gap [1, 3) expires in window 0 (expired = 2).
      r.record(dgram(4), 256);
      expect(r.drainLateness(1_000)).toEqual([{ window: 0, samples: 0, p99Ms: null, expired: 2 }]);
    });
  });
});
