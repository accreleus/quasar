import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { ControlDecoder, ControlProtocolError, encodeControl, parseFecDatagram, parseVideoDatagram, serialAfter } from "./framing";
import { FEC_ACTIVE_MS, FEC_HOLD_MS, FrameAssembler, INITIAL_RTT_MS, KEY_REASK_MS, MAX_PENDING, MAX_PENDING_AGE_MS, RTT_SLACK_MS } from "./reassembly";
import {
  BACKLOG_MS,
  DecodeStage,
  HOLD_MS,
  MAX_DECODE_QUEUE,
  MAX_DECODE_QUEUE_HARD,
  MAX_DECODER_RESTARTS,
  av1CodecString,
  avcCodecString,
  codecString,
  hevcCodecString,
} from "./decodeStage";
import {
  containRect,
  createWebGpuPresenter,
  CROSSFADE_MS,
  CROSSFADE_STALE_MS,
  GPU_REQUEST_TIMEOUT_MS,
  presentGeometry,
  shouldUpscaleSharpen,
  SHARPEN_BEHIND_S,
  SHARPEN_WINDOW_S,
  SizeFade,
  upscaleSharpenStrength,
  UPSCALE_SHARPEN_FULL_SCALE,
} from "./presenter";
import { avcC, bytes, FakeChunk, FakeDecoder, fakeFrame, flush, packetize, repairOf, type FakeFrame, type UnitSpec } from "./testSupport";
import type { ClientHealth } from "../webrtc/clientHealth";

beforeEach(() => {
  vi.stubGlobal("EncodedVideoChunk", FakeChunk);
});
afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

const frags = (u: UnitSpec) => packetize(u).map((d) => parseVideoDatagram(d)!);
const unitOf = (frameSeq: number, keyframe: boolean, n = 1, extra: Partial<UnitSpec> = {}) =>
  frags({ configId: 0, frameSeq, keyframe, data: bytes(n, frameSeq), ...extra });

// ── Framing ─────────────────────────────────────────────────────────────────

describe("framing", () => {
  it("reads the agent's 25-byte video header", () => {
    const [d] = packetize({ configId: 7, frameSeq: 0xfffe, keyframe: true, data: bytes(10, 1), captureUs: 0x11223344556677 });
    const f = parseVideoDatagram(d)!;
    expect(f).toMatchObject({ keyframe: true, discardable: false, configId: 7, frameSeq: 0xfffe, fragIndex: 0, fragCount: 1 });
    expect(f.captureUs).toBe(0x11223344556677);
    expect(Array.from(f.payload)).toEqual(Array.from(bytes(10, 1)));
  });

  it("reads the recovery flag, bit 3 (#1348)", () => {
    const [d] = packetize({ configId: 0, frameSeq: 9, keyframe: false, recovery: true, data: bytes(4, 0) });
    expect(parseVideoDatagram(d)).toMatchObject({ keyframe: false, recovery: true, discardable: false });
    expect(parseVideoDatagram(packetize({ configId: 0, frameSeq: 9, keyframe: false, data: bytes(4, 0) })[0])!.recovery).toBe(false);
  });

  it("drops another channel and a frag_index past frag_count", () => {
    const [d] = packetize({ configId: 0, frameSeq: 1, keyframe: false, data: bytes(4, 0) });
    expect(parseVideoDatagram(Uint8Array.from([0x02, ...d.subarray(1)]))).toBeNull();
    const bad = d.slice();
    new DataView(bad.buffer).setUint16(9, 1, true);
    expect(parseVideoDatagram(bad)).toBeNull();
  });

  it("splits control messages across chunks and refuses one over 64 KiB", () => {
    const wire = new Uint8Array([...encodeControl({ type: "a" }), ...encodeControl({ type: "b" })]);
    const dec = new ControlDecoder();
    expect(dec.push(wire.subarray(0, 6))).toEqual([]);
    expect(dec.push(wire.subarray(6)).map((m) => m.type)).toEqual(["a", "b"]);
    const huge = new Uint8Array(4);
    new DataView(huge.buffer).setUint32(0, 65_537, true);
    expect(() => new ControlDecoder().push(huge)).toThrow(ControlProtocolError);
  });

  it("compares sequence numbers with wrap-around", () => {
    expect(serialAfter(0, 0xffff, 16)).toBe(true);
    expect(serialAfter(0xffff, 0, 16)).toBe(false);
    expect(serialAfter(0, 255, 8)).toBe(true);
    expect(serialAfter(5, 5, 8)).toBe(false);
  });
});

// ── Reassembly ──────────────────────────────────────────────────────────────

describe("FrameAssembler", () => {
  const seqs = (r: { units: { frameSeq: number }[] }) => r.units.map((u) => u.frameSeq);
  const NONE = { units: [], nacks: [], needKeyframe: false };

  it("rebuilds a unit from fragments in any order", () => {
    const data = bytes(3000, 3);
    const f = frags({ configId: 0, frameSeq: 9, keyframe: true, data });
    expect(f).toHaveLength(3);
    const a = new FrameAssembler(() => 0);
    expect(a.push(f[2]).units).toEqual([]);
    expect(a.push(f[0]).units).toEqual([]);
    const { units } = a.push(f[1]);
    expect(seqs({ units })).toEqual([9]);
    expect(Array.from(units[0].data)).toEqual(Array.from(data));
  });

  describe("onClosed, the per-frame record (#1323)", () => {
    /** An assembler on a clock, and what it said of each closed frame. */
    function closing() {
      const clock = { now: 0 };
      const closed: unknown[][] = [];
      const a = new FrameAssembler(() => clock.now, undefined, undefined, (...c) => void closed.push(c));
      const push = (f: Parameters<typeof a.push>[0], now: number) => ((clock.now = now), a.push(f));
      return { a, clock, closed, push };
    }
    const three = (frameSeq: number, keyframe = true) => frags({ configId: 0, frameSeq, keyframe, data: bytes(3000, 3), captureUs: 5_000 + frameSeq });

    it("tells a whole frame once, with its arrivals, its size and the fragments asked for again", () => {
      const { closed, push } = closing();
      const f = three(9);
      push(f[0], 10);
      push(f[2], 11);
      expect(closed).toEqual([]);
      push(f[1], 30);
      push(f[1], 31); // a duplicate of a released frame
      expect(closed).toEqual([[9, 5_009, true, true, 10, 30, 3000, 1, 0]]);
    });

    it("counts a fragment FEC rebuilt as repaired, not lost", () => {
      const { a, closed, push } = closing();
      const f = three(9);
      push(f[0], 10);
      push(f[1], 11);
      a.repair(parseFecDatagram(repairOf(f, 0, 3))!);
      expect(closed).toEqual([[9, 5_009, true, true, 10, 11, 3000, 0, 1]]);
    });

    it("tells a frame given up as incomplete, and nothing for one no fragment of which arrived", () => {
      const { a, clock, closed, push } = closing();
      push(three(9)[0], 10);
      push(three(11)[0], 12); // frame 10 is missing whole
      clock.now = 12 + MAX_PENDING_AGE_MS + 1;
      a.tick();
      expect(closed.map((c) => [c[0], c[3]])).toEqual([[9, false], [11, false]]);
      expect(closed[0]).toEqual([9, 5_009, true, false, 10, 10, three(9)[0].payload.length, 2, 0]);
    });

    it("tells the frames a stream jump abandons", () => {
      const { closed, push } = closing();
      push(three(9)[0], 10);
      push(three(9 + MAX_PENDING + 1)[0], 11);
      expect(closed.map((c) => [c[0], c[3]])).toEqual([[9, false]]);
    });
  });

  describe("FEC, scheme xor (#1046)", () => {
    // Five fragments; the last is shorter than the rest.
    const data = bytes(5000, 7);
    const five = () => frags({ configId: 0, frameSeq: 4, keyframe: true, data });
    const whole = (r: { units: { data: Uint8Array }[] }) => r.units.length === 1 && Array.from(r.units[0].data).join() === Array.from(data).join();

    it("rebuilds the one fragment its group lacks, byte for byte, and asks for nothing more", () => {
      const f = five();
      expect(f).toHaveLength(5);
      const a = new FrameAssembler(() => 0);
      // The last fragment is the one that never arrives, so no later datagram shows a gap to NACK.
      for (const i of [0, 1, 2, 3]) a.push(f[i]);
      const r = a.repair(parseFecDatagram(repairOf(f, 0, 5))!);
      expect(r.nacks).toEqual([]);
      expect(whole(r)).toBe(true);
      expect([a.lost, a.repaired]).toEqual([0, 1]);
    });

    it("does not count a fragment already NACKed as repaired: it is in lost, and the two never overlap (amendment 85)", () => {
      const f = five();
      const a = new FrameAssembler(() => 0);
      // Fragments 0 and 2 never arrive: both are NACKed (lost) as the later ones show the gap.
      for (const i of [1, 3, 4]) a.push(f[i]);
      expect(a.lost).toBe(2);
      // The group over 0, 2 and 4 is held with two missing; the resend of 0 lets it rebuild 2.
      a.repair(parseFecDatagram(repairOf(f, 0, 3, 2))!);
      a.push(f[0]);
      expect([a.lost, a.repaired]).toEqual([2, 0]);
    });

    it("rebuilds the last, shorter fragment at its own length", () => {
      const f = five();
      const a = new FrameAssembler(() => 0);
      for (const i of [0, 1, 2, 3]) a.push(f[i]);
      expect(whole(a.repair(parseFecDatagram(repairOf(f, 2, 3))!))).toBe(true);
    });

    it("holds a repair that arrives while two of its group are missing, and uses it when one of them arrives", () => {
      const f = five();
      const a = new FrameAssembler(() => 0);
      for (const i of [0, 1, 2]) a.push(f[i]);
      expect(a.repair(parseFecDatagram(repairOf(f, 0, 5))!).units).toEqual([]);
      expect(a.repaired).toBe(0);
      expect(whole(a.push(f[3]))).toBe(true); // fragment 4 comes from the held repair
      expect(a.repaired).toBe(1);
    });

    it("repairs a burst of two adjacent fragments with two interleaved groups", () => {
      const f = five();
      const a = new FrameAssembler(() => 0);
      for (const i of [0, 1, 2]) a.push(f[i]);
      a.repair(parseFecDatagram(repairOf(f, 0, 3, 2))!); // protects 0, 2 and 4: rebuilds 4
      expect(whole(a.repair(parseFecDatagram(repairOf(f, 1, 2, 2))!))).toBe(true); // 1 and 3: rebuilds 3
      expect(a.repaired).toBe(2);
    });

    it("leaves a group with two missing to NACK", () => {
      const f = five();
      const a = new FrameAssembler(() => 0);
      for (const i of [0, 3, 4]) a.push(f[i]);
      const first = a.repair(parseFecDatagram(repairOf(f, 0, 4))!);
      // Asked once when fragment 3 arrived; nothing rebuilt, nothing released.
      expect(first.units).toEqual([]);
      expect(a.repaired).toBe(0);
    });

    it("drops a repair for a frame it is not waiting for, one past the frame's end, and one whose length does not fit", () => {
      const f = five();
      const a = new FrameAssembler(() => 0);
      // Nothing of the frame has arrived: there is no sibling header to give a rebuilt fragment.
      expect(a.repair(parseFecDatagram(repairOf(f, 0, 4))!)).toEqual(NONE);
      for (const i of [0, 1, 3, 4]) a.push(f[i]);
      const past = parseFecDatagram(repairOf(f, 0, 4))!;
      a.repair({ ...past, firstFrag: 3 }); // would cover fragments 3 … 6 of 5
      const bad = parseFecDatagram(repairOf(f, 0, 4))!;
      a.repair({ ...bad, lengthXor: bad.lengthXor ^ 0x4000 }); // a length the payload cannot hold
      expect(a.repaired).toBe(0);
      // The frame is still waiting, and a good repair still completes it.
      expect(whole(a.repair(parseFecDatagram(repairOf(f, 0, 4))!))).toBe(true);
    });

    it("refuses a repair datagram of another scheme, or with a count or stride the contract excludes", () => {
      const good = repairOf(five(), 0, 4);
      expect(parseFecDatagram(good)).toMatchObject({ frameSeq: 4, firstFrag: 0, count: 4, stride: 1 });
      const with_ = (at: number, v: number) => {
        const d = good.slice();
        d[at] = v;
        return parseFecDatagram(d);
      };
      expect(with_(5, 2)).toBeNull(); // unknown scheme
      expect(with_(10, 1)).toBeNull(); // count below 2
      expect(with_(10, 49)).toBeNull(); // count above 48
      expect(with_(11, 0)).toBeNull(); // stride 0
      expect(parseFecDatagram(good.subarray(0, 14))).toBeNull(); // no payload
      expect(with_(0, 0x01)).toBeNull(); // not the FEC channel
    });

    it("rebuilds any one fragment from the agent's own repair datagrams (testdata/webtransport/fec-xor.json)", () => {
      const hex = (s: string) => Uint8Array.from(s.match(/../g)!, (b) => parseInt(b, 16));
      const vectors = JSON.parse(readFileSync(resolve(__dirname, "../../../testdata/webtransport/fec-xor.json"), "utf8")) as {
        fragments: string[];
        cases: { repairs: string[] }[];
      };
      const f = vectors.fragments.map((d) => parseVideoDatagram(hex(d))!);
      const unit = f.flatMap((x) => Array.from(x.payload)).join();
      const groups: number[] = [];
      for (const c of vectors.cases) {
        for (const d of c.repairs) {
          const r = parseFecDatagram(hex(d))!;
          groups.push(r.count);
          for (let k = r.firstFrag; k < r.firstFrag + r.count * r.stride; k += r.stride) {
            const a = new FrameAssembler(() => 0);
            f.forEach((x, i) => i !== k && a.push(x));
            expect(a.repair(r).units.map((u) => Array.from(u.data).join())).toEqual([unit]);
          }
        }
      }
      // One group over the frame, then two and three interleaved: each case covers all seven.
      expect(groups).toEqual([7, 4, 3, 3, 2, 2]);
    });

    describe("while the agent sends FEC, a gap's first NACK waits for the frame's repairs", () => {
      /** An assembler that has just had a whole frame and its repair: the agent is sending FEC. */
      const sending = (clock: { t: number }) => {
        const a = new FrameAssembler(() => clock.t);
        const k = frags({ configId: 0, frameSeq: 3, keyframe: true, data: bytes(3000, 1) });
        for (const x of k) a.push(x);
        a.repair(parseFecDatagram(repairOf(k, 0, 3))!);
        return a;
      };

      it("sends no NACK for a fragment the repair rebuilds, and does not count it lost", () => {
        const clock = { t: 0 };
        const a = sending(clock);
        const f = five();
        clock.t = 1;
        a.push(f[0]);
        a.push(f[1]);
        expect(a.push(f[3])).toMatchObject({ nacks: [], wakeMs: FEC_HOLD_MS });
        clock.t = 2;
        expect(a.push(f[4]).nacks).toEqual([]);
        clock.t = 3;
        const r = a.repair(parseFecDatagram(repairOf(f, 0, 5))!);
        expect(r.nacks).toEqual([]);
        expect(whole(r)).toBe(true);
        expect([a.lost, a.repaired]).toEqual([0, 1]);
      });

      it(`NACKs a loss the repair cannot cover ${FEC_HOLD_MS} ms after the gap showed, not later`, () => {
        const clock = { t: 0 };
        const a = sending(clock);
        const f = five();
        clock.t = 1;
        a.push(f[0]);
        expect(a.push(f[3]).nacks).toEqual([]); // 1 and 2 are missing
        a.push(f[4]);
        clock.t = 2;
        expect(a.repair(parseFecDatagram(repairOf(f, 0, 5))!).nacks).toEqual([]); // two of its group: no rebuild
        clock.t = 1 + FEC_HOLD_MS - 0.5;
        expect(a.tick()).toMatchObject({ nacks: [], wakeMs: 0.5 });
        clock.t = 1 + FEC_HOLD_MS;
        expect(a.tick().nacks).toEqual([{ frameSeq: 4, frags: [[1, 2]] }]);
        expect(a.lost).toBe(2);
      });

      it("NACKs at once when a later frame shows the repairs are not coming", () => {
        const clock = { t: 0 };
        const a = sending(clock);
        const f = five();
        clock.t = 1;
        a.push(f[0]);
        expect(a.push(f[2]).nacks).toEqual([]);
        const next = frags({ configId: 0, frameSeq: 5, keyframe: false, data: bytes(10, 9) });
        expect(a.push(next[0]).nacks).toEqual([{ frameSeq: 4, frags: [[1, 1], [3, 4]] }]);
      });

      it("does not wait once no repair has arrived for a second", () => {
        const clock = { t: 0 };
        const a = sending(clock);
        const f = five();
        clock.t = FEC_ACTIVE_MS + 1;
        a.push(f[0]);
        expect(a.push(f[2]).nacks).toEqual([{ frameSeq: 4, frags: [[1, 1]] }]);
      });
    });
  });

  it("carries on across the frame_seq wrap", () => {
    const a = new FrameAssembler(() => 0);
    const done = [0xfffe, 0xffff, 0, 1].flatMap((seq, i) => seqs(a.push(unitOf(seq, i === 0)[0])));
    expect(done).toEqual([0xfffe, 0xffff, 0, 1]);
  });

  it("NACKs a missing fragment, holds later frames behind it, and releases them in order on the retransmission", () => {
    let t = 0;
    const a = new FrameAssembler(() => t);
    expect(seqs(a.push(unitOf(1, true)[0]))).toEqual([1]);
    const two = unitOf(2, false, 3000); // three fragments; the middle one is lost
    a.push(two[0]);
    expect(a.push(two[2])).toEqual({ ...NONE, nacks: [{ frameSeq: 2, frags: [[1, 1]] }] });
    expect(a.lost).toBe(1);
    expect(a.push(unitOf(3, false)[0])).toEqual(NONE); // whole, but after the hole; asked once already
    t = 20;
    expect(seqs(a.push({ ...two[1], retransmit: true }))).toEqual([2, 3]);
    expect(a.rttMs).toBe(20);
    expect(a.lost).toBe(1); // counted once, when first found missing
  });

  it("NACKs fragment 0 of a frame lost whole, then the rest once its count is known", () => {
    const a = new FrameAssembler(() => 0);
    a.push(unitOf(1, true)[0]);
    const two = unitOf(2, false, 2500);
    expect(a.push(unitOf(3, false)[0]).nacks).toEqual([{ frameSeq: 2, frags: [[0, 0]] }]);
    const r = a.push({ ...two[0], retransmit: true });
    expect(r.nacks).toEqual([{ frameSeq: 2, frags: [[1, 2]] }]);
    a.push({ ...two[1], retransmit: true });
    expect(seqs(a.push({ ...two[2], retransmit: true }))).toEqual([2, 3]);
  });

  it("repeats an unanswered NACK once after a round trip, then gives the frame up as late", () => {
    let t = 0;
    const a = new FrameAssembler(() => t);
    a.push(unitOf(1, true)[0]);
    const lost = unitOf(2, false, 2000); // two fragments; only the first arrives
    a.push(lost[0]);
    expect(a.push(unitOf(3, false)[0]).nacks).toEqual([{ frameSeq: 2, frags: [[1, 1]] }]);
    t = INITIAL_RTT_MS + RTT_SLACK_MS - 1;
    expect(a.push(unitOf(4, false)[0])).toEqual(NONE);
    t += 1;
    expect(a.push(unitOf(5, false)[0])).toEqual({ ...NONE, nacks: [{ frameSeq: 2, frags: [[1, 1]] }] });
    t += INITIAL_RTT_MS + RTT_SLACK_MS;
    expect(a.push(unitOf(6, false)[0])).toEqual({ ...NONE, needKeyframe: true });
    expect(a.push(lost[1]).units).toEqual([]); // late: older than the frame given up
    expect(a.push(unitOf(7, false)[0]).units).toEqual([]); // deltas wait for the keyframe
    expect(seqs(a.push(unitOf(8, true)[0]))).toEqual([8]);
    expect(seqs(a.push(unitOf(9, false)[0]))).toEqual([9]);
  });

  it("repeats a NACK at the measured round trip plus the slack, not the initial guess", () => {
    let t = 0;
    const a = new FrameAssembler(() => t);
    a.push(unitOf(1, true)[0]);
    const two = unitOf(2, false, 2000);
    a.push(two[1]);
    t = 20;
    a.push({ ...two[0], retransmit: true });
    expect(a.rttMs).toBe(20);
    const three = unitOf(3, false, 2000);
    t = 100;
    expect(a.push(three[1]).nacks).toEqual([{ frameSeq: 3, frags: [[0, 0]] }]);
    t = 100 + 20 + RTT_SLACK_MS - 1;
    expect(a.tick().nacks).toEqual([]);
    t += 1;
    expect(a.tick().nacks).toEqual([{ frameSeq: 3, frags: [[0, 0]] }]);
  });

  it("uses the transport's path round trip for repeat NACKs once known, overriding the repair round trip (#1436)", () => {
    let t = 0;
    let pathRtt: number | null = null;
    const a = new FrameAssembler(() => t, () => 0, () => pathRtt);
    a.push(unitOf(1, true)[0]);
    // Before the first pong, a repair sample still drives rttMs.
    const two = unitOf(2, false, 2000);
    a.push(two[1]);
    t = 20;
    a.push({ ...two[0], retransmit: true });
    expect(a.rttMs).toBe(20);
    // Once the path round trip is known (the same smoothed estimate that caps the reorder window),
    // repeat NACKs wait on it rather than the 20 ms repair sample.
    pathRtt = 60;
    expect(a.rttMs).toBe(60);
    const three = unitOf(3, false, 2000);
    t = 100;
    expect(a.push(three[1]).nacks).toEqual([{ frameSeq: 3, frags: [[0, 0]] }]);
    t = 100 + 20 + RTT_SLACK_MS;
    expect(a.tick().nacks).toEqual([]);
    t = 100 + 60 + RTT_SLACK_MS - 1;
    expect(a.tick().nacks).toEqual([]);
    t += 1;
    expect(a.tick().nacks).toEqual([{ frameSeq: 3, frags: [[0, 0]] }]);
  });

  it("accepts an 80 ms first repair after a 20 ms path pong", () => {
    let t = 0;
    let pathRtt: number | null = null;
    const a = new FrameAssembler(() => t, () => 4, () => pathRtt);
    a.push(unitOf(1, true)[0]);
    pathRtt = 20;

    const reference = unitOf(2, false, 3000);
    a.push(reference[0]);
    expect(a.push(reference[2])).toEqual({ ...NONE, wakeMs: 4 });
    t = 4;
    expect(a.tick().nacks).toEqual([{ frameSeq: 2, frags: [[1, 1]] }]);

    // Drive the old repeat and drop deadlines (34 and 68 ms after the first NACK).
    const waiting = [0, 17, 34, 51, 68].map((elapsed, i) => {
      t = 4 + elapsed;
      return a.push(unitOf(3 + i, false)[0]);
    });
    t = 4 + 80;
    const repaired = a.push({ ...reference[1], retransmit: true });
    expect(seqs(repaired)).toEqual([2, 3, 4, 5, 6, 7]);
    expect(waiting).toEqual([NONE, NONE, NONE, NONE, NONE]);
    expect(a.rttMs).toBe(80);
  });

  it("waits on the longer measured repair round trip when it exceeds the path round trip (#1436)", () => {
    let t = 0;
    const pathRtt = 20;
    const a = new FrameAssembler(() => t, () => 0, () => pathRtt);
    a.push(unitOf(1, true)[0]);
    // Measure a 120 ms repair round trip (e.g. retransmits queued behind video on a congested link)
    // while the control-stream path round trip stays at 20 ms.
    const two = unitOf(2, false, 2000);
    a.push(two[1]);
    t = 120;
    a.push({ ...two[0], retransmit: true });
    expect(a.rttMs).toBe(120);
    const three = unitOf(3, false, 2000);
    t = 200;
    expect(a.push(three[1]).nacks).toEqual([{ frameSeq: 3, frags: [[0, 0]] }]);
    // At path RTT + slack (20 ms), the repeat must NOT fire before a repair can arrive.
    t = 200 + 20 + RTT_SLACK_MS;
    expect(a.tick().nacks).toEqual([]);
    // Wait until repair RTT + slack (120 ms).
    t = 200 + 120 + RTT_SLACK_MS - 1;
    expect(a.tick().nacks).toEqual([]);
    t += 1;
    expect(a.tick().nacks).toEqual([{ frameSeq: 3, frags: [[0, 0]] }]);
  });

  /** An assembler whose estimate is `rtt` ms (one loss, resent after `rtt`), at frame 3. */
  function measured(rtt: number) {
    const clock = { t: 0 };
    const a = new FrameAssembler(() => clock.t);
    a.push(unitOf(1, true)[0]);
    const two = unitOf(2, false, 2000);
    a.push(two[1]);
    clock.t = rtt;
    a.push({ ...two[0], retransmit: true });
    return { a, clock };
  }

  it("converges on a round trip that rises from 2 to 150 ms, at most doubling per sample", () => {
    const { a, clock } = measured(2);
    expect(a.rttMs).toBe(2);
    let seq = 3;
    const late: boolean[] = [];
    for (let i = 0; i < 12; i++) {
      const lossy = unitOf(seq++, false, 2000);
      const start = clock.t;
      const before = a.rttMs;
      a.push(lossy[1]);
      let wentLate = false;
      while (clock.t < start + 150) {
        clock.t += 1;
        if (a.tick().needKeyframe) wentLate = true;
      }
      const r = a.push({ ...lossy[0], retransmit: true }); // its first resend, 150 ms after the NACK
      late.push(wentLate);
      expect(a.rttMs).toBeLessThanOrEqual(2 * before);
      if (wentLate) a.push(unitOf(seq++, true)[0]);
      else expect(r.units.map((u) => u.frameSeq)).toEqual([lossy[0].frameSeq]);
      clock.t += 20;
    }
    // The first losses after the rise go late while the estimate doubles; then none do.
    const settled = late.indexOf(false);
    expect(late[0]).toBe(true);
    expect(settled).toBeGreaterThan(0);
    expect(settled).toBeLessThanOrEqual(7);
    expect(late.slice(settled)).not.toContain(true);
  });

  it("does not double the estimate when, in a burst, the first resend is lost and the repeat's arrives", () => {
    const { a, clock } = measured(20);
    const lossy = unitOf(3, false, 2000);
    clock.t = 100;
    a.push(lossy[1]);
    clock.t = 100 + 20 + RTT_SLACK_MS;
    expect(a.tick().nacks).toEqual([{ frameSeq: 3, frags: [[0, 0]] }]); // the repeat
    clock.t += 20; // the first resend was lost; the repeat's arrives one round trip later
    expect(seqs(a.push({ ...lossy[0], retransmit: true }))).toEqual([3]);
    expect(a.rttMs).toBe(20);
  });

  it("moves the estimate by at most 2x on a single 2 s outlier, and starts no higher than the age limit", () => {
    const { a, clock } = measured(20);
    const lossy = unitOf(3, false, 2000);
    clock.t = 100;
    a.push(lossy[1]);
    clock.t = 2_100;
    a.push({ ...lossy[0], retransmit: true });
    expect(a.rttMs).toBe(40);
    expect(measured(2_000).a.rttMs).toBe(MAX_PENDING_AGE_MS);
  });

  it(`asks for a keyframe once per wait, and again only after ${KEY_REASK_MS} ms without one`, () => {
    let t = 0;
    const a = new FrameAssembler(() => t);
    a.push(unitOf(1, true)[0]);
    a.push(unitOf(2, false, 2000)[0]);
    a.push(unitOf(3, false)[0]);
    expect(a.miss(2, [[1, 1]]).needKeyframe).toBe(true);
    a.push(unitOf(4, false, 2000)[0]);
    t = MAX_PENDING_AGE_MS + 1;
    expect(a.push(unitOf(5, false)[0]).needKeyframe).toBe(false); // frame 4 expired in the same wait
    t = KEY_REASK_MS - 1;
    expect(a.tick().needKeyframe).toBe(false);
    t = KEY_REASK_MS;
    expect(a.tick().needKeyframe).toBe(true);
    t += 1;
    expect(seqs(a.push(unitOf(6, true)[0]))).toEqual([6]);
    a.push(unitOf(7, false, 2000)[0]);
    a.push(unitOf(8, false)[0]);
    expect(a.miss(7, [[1, 1]]).needKeyframe).toBe(true); // a new wait asks at once
  });

  it("ends a loss wait at a recovery frame, as at a keyframe, and drops the deltas before it (#1348)", () => {
    const a = new FrameAssembler(() => 0);
    a.push(unitOf(1, true)[0]);
    a.push(unitOf(2, false, 2000)[0]);
    a.push(unitOf(3, false)[0]);
    expect(a.miss(2, [[1, 1]]).needKeyframe).toBe(true);
    expect(seqs(a.push(unitOf(4, false)[0]))).toEqual([]);
    const r = a.push(unitOf(5, false, 1, { recovery: true })[0]);
    expect(r.units.map((u) => [u.frameSeq, u.keyframe, u.recovery])).toEqual([[5, false, true]]);
    expect(seqs(a.push(unitOf(6, false)[0]))).toEqual([6]);
  });

  it("NACKs a recovery frame's missing fragment during a loss wait, as a keyframe's, and drops a delta's (#1348)", () => {
    const a = new FrameAssembler(() => 0);
    a.push(unitOf(1, true)[0]);
    a.push(unitOf(2, false, 2000)[0]);
    a.push(unitOf(3, false)[0]);
    expect(a.miss(2, [[1, 1]]).needKeyframe).toBe(true);
    const delta = unitOf(4, false, 3000);
    a.push(delta[0]);
    expect(a.push(delta[2]).nacks).toEqual([]);
    const recovery = unitOf(5, false, 3000, { recovery: true });
    a.push(recovery[0]);
    expect(a.push(recovery[2]).nacks).toEqual([{ frameSeq: 5, frags: [[1, 1]] }]);
    expect(seqs(a.push(recovery[1]))).toEqual([5]);
  });

  it("gives a frame up at once on a nack_miss for a fragment it lacks", () => {
    const a = new FrameAssembler(() => 0);
    a.push(unitOf(1, true)[0]);
    const lost = unitOf(2, false, 2000);
    a.push(lost[0]);
    a.push(unitOf(3, false)[0]);
    expect(a.miss(2, [[0, 0]])).toEqual(NONE); // fragment 0 arrived: not late
    expect(a.miss(2, [[1, 1]])).toEqual({ ...NONE, needKeyframe: true });
  });

  it("loses a discardable frame without a keyframe, and releases the frames after it", () => {
    const a = new FrameAssembler(() => 0);
    a.push(unitOf(1, true)[0]);
    a.push(unitOf(2, false, 2000, { discardable: true })[0]);
    expect(seqs(a.push(unitOf(3, false)[0]))).toEqual([]);
    expect(a.miss(2, [[1, 1]])).toEqual({ ...NONE, units: [expect.objectContaining({ frameSeq: 3 })] });
  });

  it("keeps a delta that completes behind a keyframe still arriving after a late frame", () => {
    const a = new FrameAssembler(() => 0);
    a.push(unitOf(1, true)[0]);
    a.push(unitOf(2, false, 2000)[0]);
    a.push(unitOf(3, false)[0]);
    expect(a.miss(2, [[1, 1]]).needKeyframe).toBe(true);
    const key = unitOf(4, true, 2000);
    expect(a.push(key[0]).units).toEqual([]);
    expect(a.push(unitOf(5, false)[0]).nacks).toEqual([{ frameSeq: 4, frags: [[1, 1]] }]);
    expect(seqs(a.push(key[1]))).toEqual([4, 5]);
  });

  it(`holds at most ${MAX_PENDING} frames, dropping the oldest as lost`, () => {
    const a = new FrameAssembler(() => 0);
    a.push(unitOf(0, true)[0]);
    const halves = Array.from({ length: MAX_PENDING + 1 }, (_, i) => unitOf(1 + i, false, 2000));
    const verdicts = halves.map((h) => a.push(h[0]));
    expect(verdicts.slice(0, MAX_PENDING).every((v) => !v.needKeyframe)).toBe(true);
    expect(verdicts[MAX_PENDING].needKeyframe).toBe(true);
    expect(a.push(halves[0][1]).units).toEqual([]); // the oldest is gone: its second half completes nothing
  });

  it("refuses a frag_count no unit within the byte budget needs, without holding it", () => {
    const a = new FrameAssembler(() => 0);
    const [first] = unitOf(1, true, 2000);
    // Not discardable: the frame it claims is lost, so a keyframe is asked for.
    expect(a.push({ ...first, fragCount: 60_000 })).toEqual({ ...NONE, needKeyframe: true });
    // Held, the forgery's count would disagree with the real frame 1 and drop it.
    expect(seqs(a.push(unitOf(1, true)[0]))).toEqual([1]);
  });

  it("drops a frame whose fragments disagree on its header", () => {
    const a = new FrameAssembler(() => 0);
    a.push(unitOf(1, true)[0]);
    const [p0, p1] = unitOf(2, false, 2000);
    a.push(p0);
    expect(a.push({ ...p1, ts90k: p1.ts90k + 1 })).toEqual({ ...NONE, needKeyframe: true });
    expect(a.push(p1).units).toEqual([]); // nothing of frame 2 is left to complete
  });

  it(`gives up an incomplete frame after ${MAX_PENDING_AGE_MS} ms with no fragment`, () => {
    let t = 0;
    const a = new FrameAssembler(() => t);
    a.push(unitOf(1, true)[0]);
    const [p0, p1] = unitOf(2, false, 2000);
    a.push(p0);
    t = MAX_PENDING_AGE_MS + 1;
    expect(a.push(p1)).toEqual({ ...NONE, needKeyframe: true }); // frame 2 expired; this half starts it anew
  });

  it("keeps a large frame whose fragments keep arriving, however long it takes", () => {
    let t = 0;
    const a = new FrameAssembler(() => t);
    const f = unitOf(1, true, 3000); // three fragments, 400 ms apart
    expect(a.push(f[0]).units).toEqual([]);
    t = 400;
    expect(a.push(f[1]).units).toEqual([]);
    t = 800;
    expect(seqs(a.push(f[2]))).toEqual([1]);
  });

  it("resyncs on a frame_seq jump instead of dropping everything as late", () => {
    const a = new FrameAssembler(() => 0);
    a.push(unitOf(10, true)[0]);
    // 40000 is 25546 behind 10 in serial arithmetic: no fragment is that late.
    expect(seqs(a.push(unitOf(40_000, true)[0]))).toEqual([40_000]);
    expect(seqs(a.push(unitOf(40_001, false)[0]))).toEqual([40_001]);
  });

  it("resyncs on a keyframe after a long run of late fragments", () => {
    const a = new FrameAssembler(() => 0);
    a.push(unitOf(100, true)[0]);
    for (let i = 0; i < 40; i++) expect(a.push(unitOf(90, false)[0]).units).toEqual([]);
    expect(seqs(a.push(unitOf(95, true)[0]))).toEqual([95]);
  });
});

// ── Decode stage ────────────────────────────────────────────────────────────

describe("DecodeStage", () => {
  const config = (configId: number, description = avcC()) => ({ configId, codec: "h264", description, width: 1280, height: 720, fps: 60 });
  const unit = (configId: number, frameSeq: number, keyframe: boolean) => ({
    configId,
    frameSeq,
    keyframe,
    ts90k: 0,
    captureUs: 1_000_000 + frameSeq,
    data: bytes(8, frameSeq),
  });

  function stage(opts: { now?: () => number; refuseConfigure?: boolean; isConfigSupported?: (c: VideoDecoderConfig) => Promise<VideoDecoderSupport> } = {}) {
    const decoders: FakeDecoder[] = [];
    const frames: FakeFrame[] = [];
    const keyframes: string[] = [];
    const fatal: string[] = [];
    const errorTotals: number[] = [];
    const s = new DecodeStage({
      onFrame: (f) => frames.push(f as unknown as FakeFrame),
      requestKeyframe: (r) => keyframes.push(r),
      onFatal: (r) => fatal.push(r),
      onDecodeError: (n) => errorTotals.push(n),
      createDecoder: (init) => {
        const d = new FakeDecoder(init);
        d.refuseConfigure = opts.refuseConfigure ?? false;
        decoders.push(d);
        return d as unknown as VideoDecoder;
      },
      isConfigSupported: opts.isConfigSupported ?? (async (c) => ({ supported: true, config: c })),
      now: opts.now ?? (() => 0),
    });
    return { s, decoders, frames, keyframes, fatal, errorTotals };
  }

  it("names the H.264 codec from the avcC", () => {
    expect(avcCodecString(avcC(0x34))).toBe("avc1.42e034");
  });

  it("tags decoded output frames with keyframe=true for IDR chunks and false for deltas (#1790)", async () => {
    const flags: boolean[] = [];
    const decoders: FakeDecoder[] = [];
    const s = new DecodeStage({
      onFrame: (f, keyframe) => {
        flags.push(keyframe);
        f.close();
      },
      requestKeyframe: () => {},
      onFatal: () => {},
      createDecoder: (init) => {
        const d = new FakeDecoder(init);
        decoders.push(d);
        return d as unknown as VideoDecoder;
      },
      isConfigSupported: async (c) => ({ supported: true, config: c }),
    });
    s.config({ configId: 0, codec: "h264", width: 1920, height: 1080, fps: 60, description: avcC(0x1f) });
    await Promise.resolve();
    await Promise.resolve();
    s.unit({ configId: 0, frameSeq: 0, keyframe: true, ts90k: 90, captureUs: 1000, data: new Uint8Array([1]) });
    s.unit({ configId: 0, frameSeq: 1, keyframe: false, ts90k: 180, captureUs: 2000, data: new Uint8Array([2]) });
    s.unit({ configId: 0, frameSeq: 2, keyframe: true, ts90k: 270, captureUs: 3000, data: new Uint8Array([3]) });
    expect(flags).toEqual([true, false, true]);
    s.close();
  });

  /** An hvcC record: profile space/tier/idc byte, compat flags, six constraint bytes, level. */
  const hvcC = (profileByte: number, compat: number, constraint0: number, level: number) => {
    const r = new Uint8Array(23);
    r[0] = 1;
    r[1] = profileByte;
    new DataView(r.buffer).setUint32(2, compat);
    r[6] = constraint0;
    r[12] = level;
    r[21] = 0x03;
    return r;
  };

  it("names the HEVC codec from the hvcC", () => {
    expect(hevcCodecString(hvcC(0x01, 0x60000000, 0xb0, 93))).toBe("hvc1.1.6.L93.B0");
    expect(hevcCodecString(hvcC(0x02, 0x20000000, 0xb0, 120))).toBe("hvc1.2.4.L120.B0");
    expect(hevcCodecString(hvcC(0x21, 0x60000000, 0, 153))).toBe("hvc1.1.6.H153");
    expect(codecString({ codec: "h265", description: hvcC(0x01, 0x60000000, 0xb0, 93) })).toBe("hvc1.1.6.L93.B0");
  });

  it("names the AV1 codec from the av1C, or the vetted Main 8-bit level 5.1 string without one", () => {
    expect(av1CodecString(Uint8Array.of(0x81, 0x08, 0x0c, 0))).toBe("av01.0.08M.08");
    expect(av1CodecString(Uint8Array.of(0x81, 0x4d, 0x6c, 0))).toBe("av01.2.13M.12");
    expect(av1CodecString(Uint8Array.of(0x81, 0x11, 0x4c, 0))).toBe("av01.0.17M.10");
    expect(av1CodecString(Uint8Array.of(0x81, 0x11, 0x8c, 0))).toBe("av01.0.17H.08");
    expect(codecString({ codec: "av1", description: new Uint8Array(0) })).toBe("av01.0.13M.08");
    expect(codecString({ codec: "h264", description: avcC(0x34) })).toBe("avc1.42e034");
    expect(codecString({ codec: "vp9", description: new Uint8Array(0) })).toBe("vp9");
  });

  it("configures the decoder with the negotiated codec's string, and no description for an AV1 without one", async () => {
    const hevc = stage();
    const description = hvcC(0x01, 0x60000000, 0xb0, 93);
    hevc.s.config({ ...config(0), codec: "h265", description });
    await flush();
    expect(hevc.decoders[0].configs[0]).toMatchObject({ codec: "hvc1.1.6.L93.B0", codedWidth: 1280 });
    expect(Array.from(hevc.decoders[0].configs[0].description as Uint8Array)).toEqual(Array.from(description));

    const av1 = stage();
    av1.s.config({ ...config(0), codec: "av1", description: new Uint8Array(0) });
    await flush();
    expect(av1.decoders[0].configs[0]).toMatchObject({ codec: "av01.0.13M.08" });
    expect("description" in av1.decoders[0].configs[0]).toBe(false);
    av1.s.unit(unit(0, 1, true));
    expect(av1.decoders[0].chunks).toHaveLength(1);
  });

  it("gives the decoder the signalled colour space (BT.601 or BT.709), and none when hello_ack has none", async () => {
    const bt601 = { primaries: "smpte170m", transfer: "smpte170m", matrix: "smpte170m", fullRange: false } as const;
    const a = stage();
    a.s.config({ ...config(0), colorSpace: bt601 });
    await flush();
    expect(a.decoders[0].configs[0].colorSpace).toEqual(bt601);

    const b = stage();
    b.s.config(config(0));
    await flush();
    // Absent: the decoder reads what the bitstream signals.
    expect("colorSpace" in b.decoders[0].configs[0]).toBe(false);
  });

  it("reconfigures the same decoder for a stream-resolution change and carries on at its keyframe (#1034)", async () => {
    const { s, decoders, keyframes, fatal } = stage();
    s.config(config(0));
    await flush();
    s.unit(unit(0, 1, true));
    // An ABR rung or the stream-size lever: a new config_id with a new size.
    s.config({ ...config(1), width: 1920, height: 1080 });
    await flush();
    s.unit(unit(1, 2, false)); // a delta of the new stream ahead of its keyframe is no use
    s.unit(unit(1, 3, true));
    s.unit(unit(1, 4, false));
    expect(decoders).toHaveLength(1);
    expect(decoders[0].configs.map((c) => [c.codedWidth, c.codedHeight])).toEqual([[1280, 720], [1920, 1080]]);
    expect(decoders[0].chunks.map((c) => c.type)).toEqual(["key", "key", "delta"]);
    expect(fatal).toEqual([]);
    expect(keyframes.length).toBeLessThanOrEqual(1);
  });

  it("drops a delta before the first keyframe and asks for one, once", async () => {
    const { s, decoders, keyframes } = stage();
    s.config(config(0));
    await flush();
    s.unit(unit(0, 1, false));
    s.unit(unit(0, 2, false));
    expect(decoders[0].chunks).toHaveLength(0);
    expect(keyframes).toEqual(["startup"]);
  });

  it("holds a unit for an unseen config_id until its hello_ack, then reconfigures", async () => {
    const { s, decoders, frames } = stage();
    s.config(config(0));
    await flush();
    s.unit(unit(0, 1, true));
    s.unit(unit(1, 2, true)); // overtook its hello_ack
    s.unit(unit(0, 3, false)); // an old-config straggler
    expect(decoders[0].chunks.map((c) => c.timestamp)).toEqual([1_000_001, 1_000_003]);
    const next = avcC(0x28);
    s.config(config(1, next));
    await flush();
    expect(decoders[0].configs).toHaveLength(2);
    expect(Array.from(decoders[0].configs[1].description as Uint8Array)).toEqual(Array.from(next));
    expect(decoders[0].configs[1].codec).toBe("avc1.42e028");
    expect(decoders[0].chunks.map((c) => c.timestamp)).toEqual([1_000_001, 1_000_003, 1_000_002]);
    s.unit(unit(0, 4, false)); // older than the current configuration: dropped
    expect(decoders[0].chunks).toHaveLength(3);
    expect(frames).toHaveLength(3);
  });

  it("gives up on held units after a second and asks for a keyframe", async () => {
    let t = 0;
    const { s, keyframes } = stage({ now: () => t });
    s.config(config(0));
    await flush();
    s.unit(unit(3, 1, true));
    t = HOLD_MS + 1;
    s.unit(unit(3, 2, false));
    expect(keyframes).toEqual(["decode_error"]);
  });

  it("reports a configure() that throws as unsupported, with no keyframe loop", async () => {
    const { s, keyframes, fatal } = stage({ refuseConfigure: true });
    s.config(config(0));
    await flush();
    for (let i = 0; i < 5; i++) s.unit(unit(0, i, i === 0));
    expect(fatal).toEqual(["decoder_unsupported"]);
    expect(keyframes).toEqual([]);
  });

  it("reports a configuration whose description cannot be read as unsupported", async () => {
    const { s, fatal } = stage();
    s.config({ ...config(0, new Uint8Array(3)), codec: "h265" });
    await flush();
    expect(fatal).toEqual(["decoder_unsupported"]);
  });

  it("does not skip after a short burst of decoder backlog", async () => {
    let t = 0;
    const { s, decoders, keyframes } = stage({ now: () => t });
    s.config(config(0));
    await flush();
    s.unit(unit(0, 1, true));
    decoders[0].decodeQueueSize = MAX_DECODE_QUEUE + 3;
    s.unit(unit(0, 2, false));
    t = BACKLOG_MS - 10;
    s.unit(unit(0, 3, false));
    decoders[0].decodeQueueSize = 0; // drained by itself
    t = BACKLOG_MS * 3;
    s.unit(unit(0, 4, false));
    expect(decoders[0].chunks.map((c) => c.type)).toEqual(["key", "delta", "delta", "delta"]);
    expect(keyframes).toEqual([]);
  });

  it(`skips to a keyframe after ${BACKLOG_MS} ms of backlog, once until that keyframe decodes`, async () => {
    let t = 0;
    const { s, decoders, keyframes } = stage({ now: () => t });
    s.config(config(0));
    await flush();
    s.unit(unit(0, 1, true));
    const d = decoders[0];
    d.holdOutput = true;
    d.decodeQueueSize = MAX_DECODE_QUEUE + 1;
    s.unit(unit(0, 2, false)); // backlog starts
    t = BACKLOG_MS + 1;
    s.unit(unit(0, 3, false)); // sustained: skip
    s.unit(unit(0, 4, false));
    expect(d.chunks.map((c) => c.type)).toEqual(["key", "delta"]);
    expect(keyframes).toEqual(["late"]);
    s.unit(unit(0, 5, true)); // the keyframe it asked for, still in the queue
    t = 200;
    s.unit(unit(0, 6, false)); // backlog again from here
    t = 200 + BACKLOG_MS + 10;
    s.unit(unit(0, 7, false)); // sustained, but that keyframe has not decoded: no second skip
    expect(keyframes).toEqual(["late"]);
    expect(d.chunks.map((c) => c.type)).toEqual(["key", "delta", "key", "delta", "delta"]);
    d.emit(); // the keyframe decodes: armed again
    t = 200 + BACKLOG_MS + 20;
    s.unit(unit(0, 8, false)); // the same backlog, still going: now it skips
    expect(keyframes).toEqual(["late", "late"]);
  });

  it(`never queues more than ${MAX_DECODE_QUEUE_HARD} frames in a decoder that never outputs`, async () => {
    const { s, decoders, keyframes } = stage(); // the clock stands still: only the hard cap can act
    s.config(config(0));
    await flush();
    const d = decoders[0];
    d.holdOutput = true;
    d.queueFollowsWaiting = true;
    let most = 0;
    for (let i = 0; i < 300; i++) {
      s.unit(unit(0, i, i % 30 === 0)); // a keyframe every 30 units
      most = Math.max(most, d.decodeQueueSize);
    }
    expect(most).toBe(MAX_DECODE_QUEUE_HARD);
    expect(d.chunks.length).toBe(MAX_DECODE_QUEUE_HARD);
    expect(keyframes.every((k) => k === "late")).toBe(true);
    expect(keyframes.length).toBeGreaterThan(0);
  });

  describe("decoded, the newest frame given with its whole chain (§Feedback, #1348)", () => {
    it("follows each unit given to the decoder, and a recovery frame decodes as a delta", async () => {
      const { s, decoders } = stage();
      expect(s.decoded).toBeNull();
      s.config(config(0));
      await flush();
      s.unit(unit(0, 1, false)); // dropped: no keyframe yet
      expect(s.decoded).toBeNull();
      s.unit(unit(0, 2, true));
      s.unit(unit(0, 3, false));
      expect(s.decoded).toBe(3);
      s.unit({ ...unit(0, 4, false), recovery: true });
      expect(s.decoded).toBe(4);
      expect(decoders[0].chunks.map((c) => c.type)).toEqual(["key", "delta", "delta"]);
    });

    it("is cleared by a new configuration, and a recovery frame does not end that wait", async () => {
      const { s, decoders, keyframes } = stage();
      s.config(config(0));
      await flush();
      s.unit(unit(0, 1, true));
      s.config(config(1));
      expect(s.decoded).toBeNull();
      await flush();
      s.unit({ ...unit(1, 2, false), recovery: true });
      expect(s.decoded).toBeNull();
      expect(keyframes).toEqual(["startup"]);
      expect(decoders[0].configs).toHaveLength(2); // reconfigured once, for config 1 only
      expect(decoders[0].chunks.map((c) => c.type)).toEqual(["key"]);
    });

    it("is cleared by a decoder error, until the restarted decoder takes a keyframe", async () => {
      const { s, decoders } = stage();
      s.config(config(0));
      await flush();
      s.unit(unit(0, 1, true));
      decoders[0].fail();
      expect(s.decoded).toBeNull();
      await flush();
      s.unit({ ...unit(0, 2, false), recovery: true });
      expect(s.decoded).toBeNull();
      s.unit(unit(0, 3, true));
      expect(s.decoded).toBe(3);
    });

    it("is cleared by a skip to a keyframe and by leave()", async () => {
      let t = 0;
      const { s, decoders } = stage({ now: () => t });
      s.config(config(0));
      await flush();
      s.unit(unit(0, 1, true));
      decoders[0].holdOutput = true;
      decoders[0].decodeQueueSize = MAX_DECODE_QUEUE + 1;
      s.unit(unit(0, 2, false));
      expect(s.decoded).toBe(2);
      t = BACKLOG_MS + 1;
      s.unit(unit(0, 3, false)); // the skip
      expect(s.decoded).toBeNull();
      s.unit(unit(0, 4, true));
      expect(s.decoded).toBe(4);
      s.leave();
      expect(s.decoded).toBeNull();
    });
  });

  it("re-creates a failed decoder and resumes at a keyframe", async () => {
    const { s, decoders, keyframes, frames } = stage();
    s.config(config(0));
    await flush();
    s.unit(unit(0, 1, true));
    decoders[0].fail();
    await flush();
    expect(decoders).toHaveLength(2);
    expect(decoders[1].configs).toHaveLength(1);
    expect(keyframes).toEqual(["decode_error"]);
    s.unit(unit(0, 2, false)); // a delta cannot start the new decoder
    expect(keyframes).toEqual(["decode_error"]); // and asks for no second keyframe
    s.unit(unit(0, 3, true));
    expect(decoders[1].chunks.map((c) => c.type)).toEqual(["key"]);
    expect(frames).toHaveLength(2);
  });

  it("logs each decoder failure once, with a running count (#1674)", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { s, decoders, errorTotals } = stage();
    s.config(config(0));
    await flush();
    s.unit(unit(0, 1, true));
    decoders[0].fail();
    decoders[0].fail(); // the same decoder again: neither counted nor restarted
    await flush();
    expect(decoders).toHaveLength(2);
    // decode() throws, then the decoder's error callback reports the same failure.
    decoders[1].decode = () => {
      throw new DOMException("closed", "InvalidStateError");
    };
    s.unit(unit(0, 2, true));
    decoders[1].fail();
    await flush();
    expect(decoders).toHaveLength(3);
    expect(warn.mock.calls.map((c) => c[0])).toEqual([
      "webtransport: video decoder restart (decode_error #1):",
      "webtransport: video decoder restart (decode_error #2):",
    ]);
    expect(errorTotals).toEqual([1, 2]); // the session's wt_decode_errors (amendment 100)
    warn.mockRestore();
  });

  it("does not re-arm or count a decoder error after leave(), and still logs it (#1700)", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { s, decoders, keyframes, errorTotals } = stage();
    s.config(config(0));
    await flush();
    s.unit(unit(0, 1, true));
    s.leave(); // PyroWave takes the picture
    decoders[0].fail();
    await flush();
    expect(s.needsKey()).toBe(false);
    expect(keyframes).toEqual([]);
    expect(decoders).toHaveLength(1);
    expect(warn).toHaveBeenCalledTimes(1);
    expect(String(warn.mock.calls[0][0])).toContain("late video decoder error after leave");
    expect(errorTotals).toEqual([]);
    s.config(config(1)); // the picture comes back: a new decoder replaces the closed one
    await flush();
    s.unit(unit(1, 2, true));
    expect(decoders[1].chunks.map((c) => c.type)).toEqual(["key"]);
    warn.mockRestore();
  });

  it.each(["is answered unsupported", "is refused by configure()"])(
    "does not end the session when a configure still in flight at leave() %s (#1702)",
    async (how) => {
      let answer = (_supported: boolean) => {};
      const { s, decoders, fatal, errorTotals } = stage({
        isConfigSupported: (c) => new Promise((done) => (answer = (supported) => done({ supported, config: c }))),
      });
      s.config(config(0));
      answer(true);
      await flush();
      s.config(config(1)); // still checking when PyroWave takes the picture
      s.leave();
      decoders[0].refuseConfigure = true;
      answer(how === "is answered unsupported" ? false : true);
      await flush();
      expect(fatal).toEqual([]);
      expect(errorTotals).toEqual([]); // no decoder failed (amendment 100)
      expect(decoders[0].configs).toHaveLength(1);
      expect(decoders[0].state).toBe("closed"); // the void configure does not leak its decoder
      s.config(config(2)); // the picture comes back
      answer(true);
      await flush();
      s.unit(unit(2, 2, true));
      expect(decoders[1].chunks.map((c) => c.type)).toEqual(["key"]);
    },
  );

  it(`goes terminal after ${MAX_DECODER_RESTARTS} failures in a row`, async () => {
    const { s, decoders, fatal } = stage();
    s.config(config(0));
    await flush();
    for (let i = 0; i <= MAX_DECODER_RESTARTS; i++) {
      decoders[decoders.length - 1].fail();
      await flush();
    }
    expect(fatal).toEqual(["decode_error"]);
    expect(decoders).toHaveLength(MAX_DECODER_RESTARTS + 1);
  });
});

// ── Presenter ───────────────────────────────────────────────────────────────

describe("createWebGpuPresenter", () => {
  function fakeGpu(importFails: boolean, opts: { compileFails?: boolean; blendFails?: "reject" | "validation" | "oom" } = {}) {
    const calls: string[] = [];
    let lose!: (info: { reason: string; message: string }) => void;
    const listeners: Record<string, (e: unknown) => void> = {};
    const viewports: number[][] = [];
    const crops: number[][] = [];
    const samplers: string[] = [];
    /** Every pipeline the presenter drew with, by its fragment shader's source. */
    const drawn: string[] = [];
    /** Whether each drawn pipeline blends (the cross-fade's), and the blend constants set. */
    const blends: boolean[] = [];
    const constants: number[] = [];
    let blendBuilt = false;
    const scopes: string[] = [];
    const textures = { destroyed: [] as { width: number }[] };
    const deviceDestroyed = { n: 0 };
    /** Bind group sizes, so a test can see whether the texel uniform was bound. */
    const bindings: number[] = [];
    const pass = {
      setPipeline(p: { code: string; blend: boolean }) {
        drawn.push(p.code);
        blends.push(p.blend);
      },
      setBlendConstant: (c: { r: number }) => void constants.push(c.r),
      setBindGroup() {},
      setViewport: (...v: number[]) => void viewports.push(v.slice(0, 4)),
      draw() {},
      end() {},
    };
    const device = {
      lost: new Promise((r) => (lose = r)),
      addEventListener: (type: string, fn: (e: unknown) => void) => void (listeners[type] = fn),
      queue: {
        submit: () => calls.push("submit"),
        copyExternalImageToTexture: () => calls.push("copy"),
        // Done at once, unless a test models a slower GPU.
        onSubmittedWorkDone: (): Promise<void> => Promise.resolve(),
        writeBuffer: (_b: unknown, _o: number, d: Float32Array) => void crops.push([...d]),
      },
      createBuffer: () => ({}),
      // A module carries its own source, so a test can tell the plain pass from the
      // upscale pass; `compileFails` is a browser rejecting the shader (#1349).
      createShaderModule: (d: { code: string }) => ({
        code: d.code,
        getCompilationInfo: async () => ({
          messages: opts.compileFails && d.code.includes("upscaleSharpen") ? [{ type: "error", message: "expected ;" }] : [],
        }),
      }),
      createRenderPipeline: (d: { vertex: { module: { code: string } } }) => ({ code: d.vertex.module.code, blend: false, getBindGroupLayout: () => ({}) }),
      createRenderPipelineAsync: async (d: { vertex: { module: { code: string } }; fragment: { targets: { blend?: unknown }[] } }) => {
        const blend = d.fragment.targets[0].blend != null;
        if (blend) blendBuilt = true;
        if (blend && opts.blendFails === "reject") throw new Error("pipeline refused");
        return { code: d.vertex.module.code, blend, getBindGroupLayout: () => ({}) };
      },
      pushErrorScope: (type: string) => void scopes.push(type),
      popErrorScope: async () => {
        const type = scopes.pop();
        const raised = blendBuilt && ((opts.blendFails === "validation" && type === "validation") || (opts.blendFails === "oom" && type === "out-of-memory"));
        if (scopes.length === 0) blendBuilt = false;
        return raised ? { message: `${type} error` } : null;
      },
      createSampler: (d: { magFilter: string }) => d.magFilter,
      importExternalTexture: (d: { source: { expired?: boolean } }) => {
        calls.push("import");
        if (importFails || d.source.expired) throw new Error("Failed to import texture from video");
        return {};
      },
      createTexture: (d: { size: number[] }) => {
        const t = { width: d.size[0], height: d.size[1], createView: () => ({}), destroy: () => void textures.destroyed.push(t) };
        return t;
      },
      createBindGroup: (d: { entries: { resource: unknown }[] }) => {
        samplers.push(d.entries[0].resource as string);
        bindings.push(d.entries.length);
      },
      createCommandEncoder: () => ({ beginRenderPass: () => pass, finish: () => ({}) }),
      destroy: () => void (deviceDestroyed.n += 1),
    };
    vi.stubGlobal("navigator", {
      gpu: { requestAdapter: async () => ({ requestDevice: async () => device }), getPreferredCanvasFormat: () => "bgra8unorm" },
    });
    vi.stubGlobal("GPUTextureUsage", { TEXTURE_BINDING: 4, COPY_DST: 2, RENDER_ATTACHMENT: 16 });
    vi.stubGlobal("GPUBufferUsage", { UNIFORM: 64, COPY_DST: 8 });
    vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const canvas = {
      width: 1600,
      height: 1000,
      dataset: {} as Record<string, string>,
      getContext: () => ({ configure() {}, getCurrentTexture: () => ({ createView: () => ({}) }) }),
    } as unknown as HTMLCanvasElement;
    return { device, calls, canvas, deviceDestroyed, lose, viewports, crops, samplers, drawn, blends, constants, textures, bindings, uncaptured: (message: string) => listeners.uncapturederror({ error: { message } }) };
  }

  it("falls back to copying each frame once an import fails, and closes every frame", async () => {
    const g = fakeGpu(true);
    const p = (await createWebGpuPresenter(g.canvas, () => {}))!;
    const [a, b] = [fakeFrame(), fakeFrame()];
    expect(p.present(a as unknown as VideoFrame)).toBe(true);
    expect(p.present(b as unknown as VideoFrame)).toBe(true);
    expect(g.calls).toEqual(["import", "copy", "submit", "copy", "submit"]);
    expect(a.closed && b.closed).toBe(true);
  });

  it("destroys the device when the canvas refuses a WebGPU context", async () => {
    const g = fakeGpu(false);
    (g.canvas as unknown as { getContext: () => null }).getContext = () => null;
    expect(await createWebGpuPresenter(g.canvas, () => {})).toBeNull();
    expect(g.deviceDestroyed.n).toBe(1);
  });

  describe("the adapter and device requests", () => {
    const withGpu = (requestAdapter: () => Promise<unknown>) => vi.stubGlobal("navigator", { gpu: { requestAdapter, getPreferredCanvasFormat: () => "bgra8unorm" } });
    beforeEach(() => vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] }));
    afterEach(() => vi.useRealTimers());

    it("gives up on an adapter that never answers, so the session falls back", async () => {
      const g = fakeGpu(false);
      withGpu(() => new Promise(() => {}));
      const p = createWebGpuPresenter(g.canvas, () => {});
      await vi.advanceTimersByTimeAsync(GPU_REQUEST_TIMEOUT_MS - 1);
      let settled = false;
      void p.then(() => (settled = true));
      await vi.advanceTimersByTimeAsync(0);
      expect(settled).toBe(false); // a slow GPU gets its full bound
      await vi.advanceTimersByTimeAsync(2);
      expect(await p).toBeNull();
    });

    it("gives up on a device that never answers, and destroys one that arrives after the bound", async () => {
      const g = fakeGpu(false);
      let late!: (d: unknown) => void;
      const device = { destroy: vi.fn() };
      withGpu(async () => ({ features: new Set(), requestDevice: () => new Promise((r) => (late = r)) }));
      const p = createWebGpuPresenter(g.canvas, () => {});
      await vi.advanceTimersByTimeAsync(GPU_REQUEST_TIMEOUT_MS + 1);
      expect(await p).toBeNull();
      late(device);
      await vi.advanceTimersByTimeAsync(0);
      expect(device.destroy).toHaveBeenCalledTimes(1);
    });

    it("lets a refused request reject, so it is reported with its own cause and not as no WebGPU", async () => {
      const g = fakeGpu(false);
      withGpu(async () => ({ features: new Set(), requestDevice: () => Promise.reject(new Error("device refused")) }));
      await expect(createWebGpuPresenter(g.canvas, () => {})).rejects.toThrow("device refused");
      withGpu(() => Promise.reject(new Error("adapter refused")));
      await expect(createWebGpuPresenter(g.canvas, () => {})).rejects.toThrow("adapter refused");
    });
  });

  it("stops drawing and reports once when the device is lost", async () => {
    const g = fakeGpu(false);
    const fatal: string[] = [];
    const p = (await createWebGpuPresenter(g.canvas, (m) => fatal.push(m)))!;
    expect(p.present(fakeFrame() as unknown as VideoFrame)).toBe(true);
    g.lose({ reason: "unknown", message: "GPU reset" });
    await flush();
    const after = fakeFrame();
    expect(p.present(after as unknown as VideoFrame)).toBe(false);
    expect(after.closed).toBe(true);
    g.uncaptured("another");
    expect(fatal).toHaveLength(1);
    expect(fatal[0]).toMatch(/lost/);
  });

  it("reports an uncaptured WebGPU error and draws nothing after it", async () => {
    const g = fakeGpu(false);
    const fatal: string[] = [];
    const p = (await createWebGpuPresenter(g.canvas, (m) => fatal.push(m)))!;
    g.uncaptured("validation failed");
    expect(p.present(fakeFrame() as unknown as VideoFrame)).toBe(false);
    expect(fatal).toEqual(["WebGPU error: validation failed"]);
  });

  describe("the presenter's scaling modes (#1034)", () => {
    // A 16:9 frame in a 16:10 canvas, the fake's 1600x1000.
    const draw = async (mode?: string) => {
      const g = fakeGpu(false);
      if (mode) g.canvas.dataset.scalingMode = mode;
      const p = (await createWebGpuPresenter(g.canvas, () => {}))!;
      expect(p.present(fakeFrame() as unknown as VideoFrame)).toBe(true);
      return { viewport: g.viewports[0], crop: g.crops[0], sampler: g.samplers[0] };
    };

    it("contain letterboxes the whole frame, and is the default", async () => {
      const want = { viewport: [0, 50, 1600, 900], crop: [1, 1, 0, 0], sampler: "linear" };
      expect(await draw("contain")).toEqual(want);
      expect(await draw()).toEqual(want);
    });

    it("cover fills the canvas and crops the frame's sides evenly", async () => {
      const d = await draw("cover");
      expect(d.viewport).toEqual([0, 0, 1600, 1000]);
      expect(d.crop.map((v) => +v.toFixed(4))).toEqual([0.9, 1, 0.05, 0]);
    });

    it("stretch fills the canvas with the whole frame", async () => {
      expect(await draw("stretch")).toEqual({ viewport: [0, 0, 1600, 1000], crop: [1, 1, 0, 0], sampler: "linear" });
    });

    it("integer is contain with nearest sampling, as the <video> draws it", async () => {
      expect(await draw("integer")).toEqual({ viewport: [0, 50, 1600, 900], crop: [1, 1, 0, 0], sampler: "nearest" });
    });

    it("follows a mode change between two frames", async () => {
      const g = fakeGpu(false);
      const p = (await createWebGpuPresenter(g.canvas, () => {}))!;
      p.present(fakeFrame() as unknown as VideoFrame);
      g.canvas.dataset.scalingMode = "stretch";
      p.present(fakeFrame() as unknown as VideoFrame);
      expect(g.viewports).toEqual([[0, 50, 1600, 900], [0, 0, 1600, 1000]]);
    });

    it("crops top and bottom when the frame is taller than the canvas", () => {
      expect(presentGeometry("cover", 1000, 500, 1000, 1000).crop).toEqual([1, 0.5, 0, 0.25]);
    });
  });

  // ── The upscale + sharpen pass (#1349) ────────────────────────────────────
  describe("the upscale + sharpen pass", () => {
    // In the fake's 1600x1000 canvas: 1280x720 is drawn at 1600x900 (1.25x up),
    // 1600x900 at 1600x900 (1:1) and 1920x1080 at 1600x900 (a downscale).
    const frame = (w: number, h: number) => ({ ...fakeFrame(), displayWidth: w, displayHeight: h });
    const SHARPEN = "upscaleSharpen";

    const present = async (
      w: number,
      h: number,
      opts: { mode?: string; off?: boolean; compileFails?: boolean } = {},
    ) => {
      const g = fakeGpu(false, { compileFails: opts.compileFails });
      if (opts.mode) g.canvas.dataset.scalingMode = opts.mode;
      if (opts.off) g.canvas.dataset.upscaleSharpen = "off";
      const fatal: string[] = [];
      const p = (await createWebGpuPresenter(g.canvas, (m) => fatal.push(m)))!;
      expect(p).not.toBeNull();
      expect(p.present(frame(w, h) as unknown as VideoFrame)).toBe(true);
      return { ...g, fatal, sharpened: g.drawn[0].includes(SHARPEN) };
    };

    it("draws an upscaled frame through the pass, with the source texel size bound", async () => {
      const g = await present(1280, 720);
      expect(g.sharpened).toBe(true);
      expect(g.samplers[0]).toBe("linear");
      expect(g.bindings[0]).toBe(4);
      // Crop first, then the texel uniform: one texel in uv, then the strength.
      expect(g.crops[1][0]).toBeCloseTo(1 / 1280, 6);
      expect(g.crops[1][1]).toBeCloseTo(1 / 720, 6);
    });

    it("keeps the plain pass at 1:1", async () => {
      const g = await present(1600, 900);
      expect(g.sharpened).toBe(false);
      expect(g.bindings[0]).toBe(3);
    });

    it("keeps the plain pass when the picture is downscaled", async () => {
      expect((await present(1920, 1080)).sharpened).toBe(false);
    });

    it("keeps the pixel-exact 1:1 mode out of it, nearest sampler and all", async () => {
      const g = await present(1280, 720, { mode: "integer" });
      expect(g.sharpened).toBe(false);
      expect(g.samplers[0]).toBe("nearest");
    });

    it("upscales through the pass in every other mode", async () => {
      for (const mode of ["contain", "cover", "stretch"]) {
        expect((await present(1280, 720, { mode })).sharpened).toBe(true);
      }
    });

    it("honours the switch the HUD writes", async () => {
      const g = await present(1280, 720, { off: true });
      expect(g.sharpened).toBe(false);
      expect(g.bindings[0]).toBe(3);
    });

    it("sharpens the PyroWave decoder's texture too", async () => {
      const g = fakeGpu(false);
      const p = (await createWebGpuPresenter(g.canvas, () => {}))!;
      const texture = { width: 1280, height: 720, createView: () => ({}) } as unknown as GPUTexture;
      expect(p.presentTexture!(texture)).toBe(true);
      expect(g.drawn[0]).toContain(SHARPEN);
      expect(g.samplers[0]).toBe("linear");
    });

    it("draws the plain way when the shader does not compile, logs once, and keeps going", async () => {
      const g = await present(1280, 720, { compileFails: true });
      expect(g.sharpened).toBe(false);
      expect(g.fatal).toEqual([]);
      expect(g.bindings[0]).toBe(3);
      expect(console.warn).toHaveBeenCalledTimes(1);
      expect(String((console.warn as unknown as { mock: { calls: unknown[][] } }).mock.calls[0][0])).toContain("upscale+sharpen");
    });

    it("scales the strength with the upscale factor instead of fixing it", async () => {
      // The texel uniform's z is the pass's gain: 1 at full strength, 2 for the old pass (#1377).
      const z = async (cw: number, ch: number, oldSharpen = false) => {
        const g = fakeGpu(false);
        g.canvas.width = cw;
        g.canvas.height = ch;
        const p = (await createWebGpuPresenter(g.canvas, () => {}, { oldSharpen }))!;
        p.present(frame(1280, 720) as unknown as VideoFrame);
        return g.crops[1][2];
      };
      expect(await z(1344, 756)).toBeCloseTo(upscaleSharpenStrength(1.05), 5);
      expect(await z(1600, 900)).toBeCloseTo(0.5, 5);
      expect(await z(1920, 1080)).toBeCloseTo(1, 5);
      expect(await z(2560, 1440)).toBeCloseTo(1, 5);
      expect(await z(1920, 1080, true)).toBeCloseTo(2, 5);
    });

    // #1449: only a GPU behind the frames it is given loses the pass.
    describe("turning itself off when the GPU falls behind", () => {
      /** A real presenter over a GPU that takes `gpuMs` per submit, one at a time, on a simulated clock. */
      const session = async (opts: { fps: number; gpuMs: number; off?: boolean; oldSharpen?: boolean }) => {
        let now = 0;
        vi.spyOn(performance, "now").mockImplementation(() => now);
        const g = fakeGpu(false);
        let free = 0;
        let waits = 0;
        const running: { at: number; done: () => void }[] = [];
        g.device.queue.onSubmittedWorkDone = () =>
          new Promise<void>((done) => {
            waits++;
            free = Math.max(free, now) + opts.gpuMs;
            running.push({ at: free, done });
          });
        if (opts.off) g.canvas.dataset.upscaleSharpen = "off";
        const p = (await createWebGpuPresenter(g.canvas, () => {}, { oldSharpen: opts.oldSharpen }))!;
        p.setFps?.(opts.fps);
        const advance = async (to: number) => {
          while (running.length > 0 && running[0].at <= to) {
            const next = running.shift()!;
            now = next.at;
            next.done();
            await Promise.resolve();
          }
          now = to;
        };
        let second = 1;
        let arrival = 0;
        /** Frames `gaps` apart (repeating), closing a window each second with `health`. */
        const play = async (seconds: number, gaps: number[], health: ClientHealth) => {
          const end = second + seconds;
          for (let i = 0; second < end; i++) {
            arrival += gaps[i % gaps.length];
            while (second < end && arrival >= second * 1000) {
              await advance(second++ * 1000);
              p.clientHealth!(health);
            }
            await advance(Math.max(now, arrival));
            p.present(frame(1280, 720) as unknown as VideoFrame);
          }
        };
        const sharpens = () => {
          p.present(frame(1280, 720) as unknown as VideoFrame);
          return g.drawn.at(-1)!.includes(SHARPEN);
        };
        return { ...g, p, play, sharpens, waits: () => waits };
      };

      /** `fps` on time. */
      const steady = (fps: number) => [1000 / fps];
      /** A game at about 12 fps on a 60 fps stream, in the clumps the lab saw (18 ms, then 217 ms). */
      const slowGame = [18, 18, 217];
      const uneven = [0, 0, 0, 0, 0, 0, 200, 8, 500, 2, 2, 16];
      /** 120 fps with a 600 ms network stall each second, its frames then arriving 2 ms apart. */
      const stalls = [600, ...Array<number>(39).fill(2), ...Array<number>(39).fill(1000 / 120)];

      // The class is what the browser reports in each case; none of it says the GPU is behind.
      it.each([
        { name: "a 12 fps source", fps: 60, gpuMs: 4, gaps: slowGame },
        { name: "an uneven source", fps: 120, gpuMs: 6, gaps: uneven },
        { name: "network stalls and the bursts after them", fps: 120, gpuMs: 4, gaps: stalls },
        { name: "a GPU just keeping up with 120 fps", fps: 120, gpuMs: 8, gaps: steady(120) },
      ])("keeps the pass through $name", async ({ fps, gpuMs, gaps }) => {
        const s = await session({ fps, gpuMs });
        await s.play(30, gaps, "presentation_degrading");
        await s.play(30, gaps, "decode_degrading");
        expect(s.sharpens()).toBe(true);
        expect(console.warn).not.toHaveBeenCalled();
      });

      it.each([
        { fps: 120, gpuMs: 10 },
        { fps: 60, gpuMs: 20 },
      ])("drops it within 10 s when $fps fps arrive on time and each draw takes $gpuMs ms, logging once", async ({ fps, gpuMs }) => {
        const s = await session({ fps, gpuMs });
        // "smooth": the class need not notice for the presenter to.
        await s.play(SHARPEN_WINDOW_S, steady(fps), "smooth");
        expect(s.sharpens()).toBe(false);
        expect(s.bindings.at(-1)).toBe(3);
        expect(s.canvas.dataset.upscaleSharpenDropped).toBe("late_draws");
        // It stays off.
        await s.play(SHARPEN_WINDOW_S * 2, steady(1), "smooth");
        expect(s.sharpens()).toBe(false);
        expect(console.warn).toHaveBeenCalledTimes(1);
      });

      it("needs that many late windows, and reports each window's count", async () => {
        const s = await session({ fps: 120, gpuMs: 12 });
        await s.play(SHARPEN_BEHIND_S - 1, steady(120), "smooth");
        expect(s.canvas.dataset.upscaleSharpenLate).toMatch(/^1\d\d\/1\d\d$/);
        expect(s.sharpens()).toBe(true);
      });

      it("does not count a hidden tab's windows", async () => {
        const s = await session({ fps: 120, gpuMs: 12 });
        await s.play(SHARPEN_WINDOW_S, steady(120), "backgrounded_or_hidden");
        expect(s.sharpens()).toBe(true);
      });

      it("tracks no submit completions while the pass is not drawn (#1754)", async () => {
        const s = await session({ fps: 60, gpuMs: 4, off: true });
        await s.play(3, steady(60), "smooth");
        expect(s.waits()).toBe(0);
        delete s.canvas.dataset.upscaleSharpen;
        s.sharpens();
        expect(s.waits()).toBe(1);
      });

      it("does not count windows the pass did not draw in", async () => {
        const s = await session({ fps: 120, gpuMs: 12, off: true });
        await s.play(SHARPEN_WINDOW_S, steady(120), "smooth");
        delete s.canvas.dataset.upscaleSharpen;
        expect(s.sharpens()).toBe(true);
        expect(console.warn).not.toHaveBeenCalled();
      });

      it("draws the old pass behind the lab switch, and never drops it", async () => {
        const s = await session({ fps: 120, gpuMs: 12, oldSharpen: true });
        await s.play(SHARPEN_WINDOW_S, steady(120), "decode_degrading");
        expect(s.sharpens()).toBe(true);
        // Catmull-Rom's merged middle weight: only the old pass has it.
        expect(s.drawn.at(-1)).toContain("w12");
        const now = await session({ fps: 120, gpuMs: 1 });
        now.sharpens();
        expect(now.drawn.at(-1)).not.toContain("w12");
      });
    });
  });

  // ── The size-change cross-fade (#1377) ────────────────────────────────────
  describe("the size-change cross-fade", () => {
    const BIG = [1920, 1080];
    const SMALL = [1280, 720];
    const MID = [1600, 900];
    /** A frame that can be cloned, as a VideoFrame is; every clone is kept so a test can see it closed. */
    const clones: ReturnType<typeof sized>[] = [];
    function sized(w: number, h: number) {
      const f = {
        displayWidth: w,
        displayHeight: h,
        closed: false,
        expired: false,
        close() {
          f.closed = true;
        },
        clone() {
          const c = sized(w, h);
          clones.push(c);
          return c;
        },
      };
      return f;
    }
    afterEach(() => void vi.useRealTimers());
    const open = async (opts: Parameters<typeof fakeGpu>[1] & { importFails?: boolean; mode?: string } = {}) => {
      clones.length = 0;
      // A clock the test owns: the fade is timed, and its deadline is a timer.
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "performance"] });
      const g = fakeGpu(opts.importFails ?? false, opts);
      if (opts.mode) g.canvas.dataset.scalingMode = opts.mode;
      const fatal: string[] = [];
      const p = (await createWebGpuPresenter(g.canvas, (m) => fatal.push(m)))!;
      /** Lets `dt` ms pass, presents one frame and returns how many draws that present took. */
      const show = (size: number[], dt = 25) => {
        vi.advanceTimersByTime(dt);
        const before = g.drawn.length;
        const f = sized(size[0], size[1]);
        expect(p.present(f as unknown as VideoFrame)).toBe(true);
        expect(f.closed).toBe(true);
        return g.drawn.length - before;
      };
      return { ...g, p, fatal, show };
    };

    it("blends the first frame at the new size in the same present, then fades out by its deadline", async () => {
      const g = await open();
      expect(g.show(BIG)).toBe(1);
      expect([g.show(SMALL), g.show(SMALL), g.show(SMALL), g.show(SMALL), g.show(SMALL)]).toEqual([2, 2, 2, 1, 1]);
      expect(g.constants).toEqual([0.25, 0.5, 0.75]);
      // The previous layer is the plain pipeline of the old frame; the newest blends.
      expect(g.blends.slice(1, 5)).toEqual([false, true, false, true]);
    });

    it("never fades when the size does not change", async () => {
      const g = await open();
      for (let i = 0; i < 5; i++) expect(g.show(BIG)).toBe(1);
      expect(g.constants).toEqual([]);
    });

    it("holds the previous picture for the fade only", async () => {
      const g = await open();
      g.show(BIG);
      g.show(SMALL);
      const old = clones[0];
      expect(old.closed).toBe(false);
      g.show(SMALL);
      g.show(SMALL);
      expect(old.closed).toBe(false);
      g.show(SMALL);
      expect(old.closed).toBe(true);
      // One clone is held while nothing fades.
      expect(clones.filter((c) => !c.closed)).toHaveLength(1);
    });

    it("cuts when the size changes again during a fade, and the deadline does not move", async () => {
      const g = await open();
      g.show(BIG);
      g.show(SMALL);
      g.show(SMALL);
      expect(g.show(MID)).toBe(1);
      expect(g.constants).toEqual([0.25, 0.5]);
      // The first fade's picture is released at the cut, and nothing is left to redraw.
      expect(clones[0].closed).toBe(true);
      const n = g.drawn.length;
      vi.advanceTimersByTime(1000);
      expect(g.drawn.length).toBe(n);
      expect(g.fatal).toEqual([]);
    });

    // #1377 round 2 (seat A, A1): a frame that never comes must not leave the newest picture part-blended.
    it("draws the newest picture alone at the deadline when no frame arrives", async () => {
      const g = await open();
      g.show(BIG);
      expect(g.show(SMALL)).toBe(2);
      const [before, imports] = [g.drawn.length, g.calls.filter((c) => c === "import").length];
      vi.advanceTimersByTime(CROSSFADE_MS - 1);
      expect(g.drawn.length).toBe(before);
      vi.advanceTimersByTime(1);
      expect(g.drawn.length).toBe(before + 1);
      expect(g.blends.at(-1)).toBe(false);
      expect(g.calls.filter((c) => c === "import").length).toBe(imports + 1);
      // The old picture is released, and a fade no longer running costs nothing.
      expect(clones[0].closed).toBe(true);
      vi.advanceTimersByTime(5000);
      expect(g.drawn.length).toBe(before + 1);
      expect(g.fatal).toEqual([]);
    });

    it("clears the deadline timer on the next present and on destroy", async () => {
      const g = await open();
      g.show(BIG);
      g.show(SMALL);
      expect(vi.getTimerCount()).toBe(1);
      g.show(SMALL);
      expect(vi.getTimerCount()).toBe(1);
      g.p.destroy();
      expect(vi.getTimerCount()).toBe(0);
      expect(clones.filter((c) => !c.closed)).toHaveLength(0);
    });

    it("redraws the copy fallback's newest texture at the deadline and frees the old one", async () => {
      const g = await open({ importFails: true });
      g.show(BIG);
      g.show(SMALL);
      const before = g.drawn.length;
      vi.advanceTimersByTime(CROSSFADE_MS);
      expect(g.drawn.length).toBe(before + 1);
      expect(g.textures.destroyed.map((t) => t.width)).toEqual([1920]);
    });

    // #1377 round 2 (seat B, B2): the previous picture must be recent.
    it("cuts when the previous picture is older than the stale bound", async () => {
      const g = await open();
      g.show(BIG);
      expect(g.show(SMALL, 1000)).toBe(1);
      expect(g.constants).toEqual([]);
      expect(vi.getTimerCount()).toBe(0);
      expect(g.show(BIG, CROSSFADE_STALE_MS)).toBe(2);
    });

    it("does not fade, or hold a frame, in the pixel-exact integer mode", async () => {
      const g = await open({ mode: "integer" });
      expect(g.show(BIG)).toBe(1);
      expect(g.show(SMALL)).toBe(1);
      expect(g.constants).toEqual([]);
      expect(clones).toHaveLength(0);
    });

    it("fades without the sharpen pass when the user's switch is off", async () => {
      const g = await open();
      g.canvas.dataset.upscaleSharpen = "off";
      g.show(BIG);
      expect(g.show(SMALL)).toBe(2);
      expect(g.drawn.slice(1).some((d) => d.includes("upscaleSharpen"))).toBe(false);
      expect(g.constants).toEqual([0.25]);
    });

    it("keeps the copy fallback's previous texture for the fade, then frees it", async () => {
      const g = await open({ importFails: true });
      g.show(BIG);
      expect(g.show(SMALL)).toBe(2);
      expect(g.textures.destroyed).toHaveLength(0);
      g.show(SMALL);
      g.show(SMALL);
      expect(g.textures.destroyed).toHaveLength(0);
      g.show(SMALL);
      expect(g.textures.destroyed.map((t) => t.width)).toEqual([1920]);
      expect(g.constants).toEqual([0.25, 0.5, 0.75]);
    });

    for (const failure of ["reject", "validation", "oom"] as const) {
      it(`cuts instead, without ending the session, when the blending pipeline fails (${failure})`, async () => {
        const g = await open({ blendFails: failure });
        expect(g.show(BIG)).toBe(1);
        expect(g.show(SMALL)).toBe(1);
        expect(g.fatal).toEqual([]);
        expect(g.constants).toEqual([]);
        expect(clones).toHaveLength(0);
        const msgs = (console.warn as unknown as { mock: { calls: unknown[][] } }).mock.calls.map((c) => String(c[0]));
        expect(msgs.some((m) => m.includes("cross-fade"))).toBe(true);
        // The sharpen pass is a separate feature and still runs.
        expect(g.drawn.at(-1)).toContain("upscaleSharpen");
      });
    }

    describe("redraw, for a copy of the canvas (#1861)", () => {
      const texture = { width: 1280, height: 720, createView: () => ({}) } as unknown as GPUTexture;

      it("draws the newest picture alone, whichever path it came by", async () => {
        for (const importFails of [false, true]) {
          const g = await open({ importFails });
          g.show(BIG);
          g.show(SMALL); // fading: two layers
          const before = g.drawn.length;
          expect(g.p.redraw!()).toBe(true);
          expect(g.drawn.length).toBe(before + 1);
          expect(g.blends.at(-1)).toBe(false);
          expect(g.calls.at(-1)).toBe("submit");
        }
      });

      it("draws the PyroWave picture, and after it a decoded frame's", async () => {
        const g = await open();
        expect(g.p.presentTexture!(texture)).toBe(true);
        expect(g.p.redraw!()).toBe(true);
        expect(g.drawn).toHaveLength(2);
        expect(g.calls).not.toContain("import");
        g.show(BIG);
        const imports = g.calls.filter((c) => c === "import").length;
        expect(g.p.redraw!()).toBe(true);
        expect(g.calls.filter((c) => c === "import")).toHaveLength(imports + 1);
      });

      it("draws nothing with no picture held, or after the device failed", async () => {
        const g = await open();
        expect(g.p.redraw!()).toBe(false);
        g.show(BIG);
        g.uncaptured("validation failed");
        const before = g.drawn.length;
        expect(g.p.redraw!()).toBe(false);
        expect(g.drawn.length).toBe(before);
        const integer = await open({ mode: "integer" });
        integer.show(BIG);
        expect(integer.p.redraw!()).toBe(false);
      });
    });

    it("cuts, and stays cut, when the previous frame can no longer be drawn", async () => {
      const g = await open();
      g.show(BIG);
      clones[0].expired = true;
      expect(g.show(SMALL)).toBe(1);
      expect(g.show(BIG)).toBe(1);
      expect(g.constants).toEqual([]);
      expect(g.fatal).toEqual([]);
    });
  });
});

describe("upscaleSharpenStrength (#1377)", () => {
  it("is 0 at 1:1 and below, full from the top of the ramp, and monotonic in between", () => {
    expect(upscaleSharpenStrength(0.5)).toBe(0);
    expect(upscaleSharpenStrength(1)).toBe(0);
    expect(upscaleSharpenStrength(UPSCALE_SHARPEN_FULL_SCALE)).toBe(1);
    expect(upscaleSharpenStrength(3)).toBe(1);
    let before = 0;
    for (let s = 1; s <= 1.6; s += 0.01) {
      const v = upscaleSharpenStrength(s);
      expect(v).toBeGreaterThanOrEqual(before);
      before = v;
    }
    expect(upscaleSharpenStrength(1.25)).toBeCloseTo(0.5, 6);
  });

  it("has no jump where the pass switches on (1.01x) or at the top", () => {
    expect(upscaleSharpenStrength(1.01)).toBeLessThan(0.005);
    expect(upscaleSharpenStrength(UPSCALE_SHARPEN_FULL_SCALE - 0.01)).toBeGreaterThan(0.99);
  });
});

describe("SizeFade (#1377)", () => {
  /** Steps frames at the given times; each is [w, h, ms]. */
  const run = (frames: [number, number, number][]) => {
    const f = new SizeFade();
    return frames.map(([w, h, t]) => f.step(w, h, t));
  };
  const D = CROSSFADE_MS;

  it("grows the newest frame's weight with elapsed time, from 1/4 to 1 at the deadline", () => {
    const f = new SizeFade();
    f.step(1920, 1080, 0);
    expect(f.step(1280, 720, 0)).toBe(0.25);
    expect(f.deadline).toBe(D);
    expect(f.step(1280, 720, D / 3)).toBeCloseTo(0.5);
    expect(f.step(1280, 720, (2 * D) / 3)).toBeCloseTo(0.75);
    expect(f.step(1280, 720, D)).toBe(1);
    expect(f.step(1280, 720, D + 5)).toBe(1);
  });

  it("weighs the previous frame by exactly what the newest does not", () => {
    const f = new SizeFade();
    f.step(1920, 1080, 0);
    f.step(1280, 720, 0);
    for (const t of [5, 20, 40, 60]) {
      const w = f.step(1280, 720, t);
      expect(w).toBeGreaterThan(0.25);
      expect(w).toBeLessThan(1);
      expect(w).toBeCloseTo(0.25 + (0.75 * t) / D);
    }
  });

  it("runs no fade without a size change, and none for the first frame", () => {
    expect(run(Array.from({ length: 8 }, (_, i): [number, number, number] => [1920, 1080, i * 10]))).toEqual(Array(8).fill(1));
  });

  it("starts a new fade after a completed one", () => {
    const w = run([[1, 1, 0], [2, 2, 10], [2, 2, 10 + D], [3, 3, 10 + D + 10]]);
    expect(w).toEqual([1, 0.25, 1, 0.25]);
  });

  // A1/S1: one frame, then nothing for 400 ms. A late frame is already at full weight.
  it("is at full weight for a frame that arrives after the deadline", () => {
    expect(run([[1920, 1080, 0], [1280, 720, 0], [1280, 720, 400]])).toEqual([1, 0.25, 1]);
  });

  // A1/S2: a size change every 20 ms for 300 ms must not hold the newest frame at 1/4.
  it("cuts a change inside a fade, so a burst of changes does not hold the newest frame low", () => {
    const frames = Array.from({ length: 16 }, (_, i): [number, number, number] => [1000 + i, 600, i * 20]);
    const w = run(frames);
    // Fades start at 20, 100, 180 and 260 only (each deadline bars the next start); the rest cut.
    expect(w.map((x, i) => (x < 1 ? i * 20 : null)).filter((x) => x !== null)).toEqual([20, 100, 180, 260]);
    expect(w.filter((x) => x < 1)).toEqual([0.25, 0.25, 0.25, 0.25]);
  });

  it("does not move the deadline when the size changes inside the fade", () => {
    const f = new SizeFade();
    f.step(1920, 1080, 0);
    f.step(1280, 720, 10);
    const until = f.deadline;
    expect(f.step(1600, 900, 30)).toBe(1);
    expect(f.deadline).toBe(until);
    expect(f.step(1600, 900, 40)).toBe(1);
  });

  // B2: the previous picture must be recent.
  it("cuts when the previous frame is older than the stale bound, and fades at the bound", () => {
    expect(run([[1920, 1080, 0], [1280, 720, 1000]])).toEqual([1, 1]);
    expect(run([[1920, 1080, 0], [1280, 720, CROSSFADE_STALE_MS + 1]])).toEqual([1, 1]);
    expect(run([[1920, 1080, 0], [1280, 720, CROSSFADE_STALE_MS]])).toEqual([1, 0.25]);
  });

  it("reports when a fade starts, and cancel() ends one", () => {
    const f = new SizeFade();
    f.step(1920, 1080, 0);
    expect(f.started).toBe(false);
    f.step(1280, 720, 1);
    expect(f.started).toBe(true);
    f.step(1280, 720, 2);
    expect(f.started).toBe(false);
    expect(f.cancel()).toBe(1);
    expect(f.step(1280, 720, 3)).toBe(1);
  });
});

describe("shouldUpscaleSharpen (#1349)", () => {
  // 1280x720 in a 1600x1000 canvas: 1.25x up in contain.
  it("runs when the frame is smaller than the picture on both axes", () => {
    expect(shouldUpscaleSharpen("contain", 1600, 1000, 1280, 720)).toBe(true);
    expect(shouldUpscaleSharpen(undefined, 1600, 1000, 1280, 720)).toBe(true);
  });

  it("never runs at 1:1 or when downscaling", () => {
    expect(shouldUpscaleSharpen("contain", 1600, 1000, 1600, 900)).toBe(false);
    expect(shouldUpscaleSharpen("contain", 1600, 1000, 1920, 1080)).toBe(false);
    expect(shouldUpscaleSharpen("stretch", 1600, 1000, 1600, 1000)).toBe(false);
  });

  it("never runs in the pixel-exact integer mode, upscaling or not", () => {
    expect(shouldUpscaleSharpen("integer", 1600, 1000, 1280, 720)).toBe(false);
    expect(shouldUpscaleSharpen("integer", 1600, 1000, 1920, 1080)).toBe(false);
  });

  it("never runs when the user turned it off", () => {
    expect(shouldUpscaleSharpen("contain", 1600, 1000, 1280, 720, false)).toBe(false);
  });

  it("counts an upscale into a cropped cover rect as an upscale", () => {
    // A 4:3 frame in a 16:10 canvas: cover crops the top and bottom and scales 1.25x.
    expect(shouldUpscaleSharpen("cover", 1600, 1000, 1280, 960)).toBe(true);
  });

  it("ignores a rounded layout's sub-percent difference, and a frame with no size", () => {
    expect(shouldUpscaleSharpen("stretch", 1601, 1000, 1600, 1000)).toBe(false);
    expect(shouldUpscaleSharpen("contain", 1600, 1000, 0, 0)).toBe(false);
  });
});

describe("containRect", () => {
  it("letterboxes and pillarboxes", () => {
    expect(containRect(1920, 1200, 1920, 1080)).toEqual({ x: 0, y: 60, w: 1920, h: 1080 });
    expect(containRect(1000, 1000, 2000, 1000)).toEqual({ x: 0, y: 250, w: 1000, h: 500 });
  });
});
