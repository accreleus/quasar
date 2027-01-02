// Receiver feedback for congestion control: protocol/transport-webtransport.md §Feedback.
// The agent turns it into the rate estimate that drives the session's ABR.

import { CHANNEL_AUDIO } from "./framing";

/** §Feedback: every 50 ms while datagrams arrive. */
export const FEEDBACK_MS = 50;
const MAX_COUNT = 8192;
const MAX_HELD = 4 * MAX_COUNT;
/** Arrival offsets are in 50 µs units; this one means not received (yet). */
const NOT_RECEIVED = 0xffff;
/** A datagram is reported only once it is this old: one reordered by less is not a loss. */
export const HOLD_BACK_MS = 5;
/** The reorder window never grows past this, so a real loss is still reported within it (#1330).
 *  The media path also caps it by the agent's retransmit window ({@link FeedbackRecorder.capMs}). */
export const MAX_REORDER_MS = 150;
/** The window is a high percentile of the lateness measured over this much recent time, and none
 *  until there are enough measurements: one late datagram is a spike, not a path that reorders. */
export const REORDER_HISTORY_MS = 1_000;
export const REORDER_MIN_SAMPLES = 8;
/** Below about 100 measurements in the history this is the largest one or two. */
const REORDER_PERCENTILE = 0.99;
/** Below this many fills `ceil(0.99 * n) === n` (the single largest fill); `lateness` uses the
 *  2nd-largest instead, so it is not one outlier in a sparse second (#1446). */
const REORDER_PERCENTILE_MIN_SAMPLES = 100;
const BUCKET_MS = 5;
/** A fill at least this late is one the reorder fallback counts (#1446), a multiple of
 *  {@link BUCKET_MS}: the most a 5 ms spread (netem `delay 5ms 5ms`) delivers late. */
export const REORDER_LATE_MS = 10;
/** No agent datagram read for longer than this is a stall, not the stream: audio sends one every
 *  10 ms. The reorder fallback takes a fill's longest stall off its lateness (#1446). */
export const STALL_MS = 10;
/** Audio leaves the agent every 10 ms whatever the picture does, in a rhythm: its sound server's
 *  blocks (512 or 1024 samples, `deploy/audio/`) against Opus packets of 480. That repeats every 16
 *  or 32 packets, so two packets this many apart leave exactly this many times 10 ms apart. */
const AUDIO_LAG = 32;
const AUDIO_PACKET_MS = 10;
/** Fewer pairs than this in a second give no jitter: half of what a second of audio has. */
const AUDIO_MIN_PAIRS = 50;
/** The most missing ranges held for the reorder window: past it, the oldest go first (read as lost). */
export const MAX_GAPS = 4096;
/** Channels whose datagrams carry `pkt_seq` (§Channels): video, audio, audio redundancy, FEC. */
const COUNTED = new Set([0x01, 0x02, 0x04, 0x06]);

/** Is `a` after `b`, in u32 serial-number arithmetic (§Channels, "Wrap-around")? */
const after = (a: number, b: number) => {
  const d = (a - b) >>> 0;
  return d !== 0 && d < 0x8000_0000;
};

/** One gap a later arrival opened, however fills split it into ranges: judged once, whole, and
 *  read by every rule (#1622). A gap that fits the baseline open-time rate (the 0.6.6 rule) is
 *  immediately `reorder` (`fromOpen: true`), measures lateness into both windows at once, and is
 *  held by the baseline window (`baseWin`) so it matches 0.6.6 identically (neither shorter nor
 *  longer). A wider gap while `perMs === 0` (cold start or drained rate) or after a silence over
 *  the longest hold is immediately `outage`; otherwise it starts `pending`, buffers fills in `late`
 *  (one histogram over the reorder buckets), and is judged once when a message first reaches it by
 *  comparing its initial `width` against that interval's own rate — rescuing a reordered keyframe
 *  burst and widening `allWin` from its own fills without a stale previous rate masking a real
 *  outage. A gap that loses a range (aged or evicted) becomes an outage. */
interface Gap {
  at: number;
  state: "pending" | "reorder" | "outage";
  fromOpen: boolean;
  late: number[] | null;
  width: number;
  ranges: number;
}

/** A range [`from`, `to`) of missing `pkt_seq`s, all of one gap. */
interface Missing {
  from: number;
  to: number;
  gap: Gap;
}

/** Sliding 99th-percentile lateness window over the last {@link REORDER_HISTORY_MS}. */
class LatenessWindow {
  private entries: { at: number; bucket: number; n: number }[] = [];
  private head = 0;
  private samples = 0;
  private readonly buckets = new Array<number>(Math.ceil(MAX_REORDER_MS / BUCKET_MS)).fill(0);

  add(bucket: number, n: number, at: number): void {
    this.entries.push({ at, bucket, n });
    this.buckets[bucket] += n;
    this.samples += n;
  }

  percentile(now: number, capMs: number): number {
    const b = this.bucket(now);
    return b === null ? 0 : Math.max(0, Math.min((b + 1) * BUCKET_MS, capMs));
  }

  /** The samples in the history as of `now`, and the bucket holding their 99th percentile (null
   *  below {@link REORDER_MIN_SAMPLES}). */
  count(now: number): number {
    this.expire(now);
    return this.samples;
  }

  /** The bucket holding the 99th percentile (null below {@link REORDER_MIN_SAMPLES}). When
   *  `excludeSingleOutlier` is set, counts below {@link REORDER_PERCENTILE_MIN_SAMPLES} (where
   *  `ceil(0.99 * n) === n`) use the 2nd-largest sample so a single outlier cannot decide severity. */
  bucket(now: number, excludeSingleOutlier = false): number | null {
    this.expire(now);
    const n = this.samples;
    if (n < REORDER_MIN_SAMPLES) return null;
    const rank =
      excludeSingleOutlier && n < REORDER_PERCENTILE_MIN_SAMPLES ? n - 1 : Math.ceil(REORDER_PERCENTILE * n);
    let b = 0;
    for (let k = rank; (k -= this.buckets[b]) > 0; b++);
    return b;
  }

  /** The samples in the history as of `now` at least `ms` late; `ms` is a multiple of {@link BUCKET_MS}. */
  atLeast(ms: number, now: number): number {
    this.expire(now);
    return this.buckets.slice(ms / BUCKET_MS).reduce((n, k) => n + k, 0);
  }

  private expire(now: number): void {
    for (; this.head < this.entries.length && now - this.entries[this.head].at > REORDER_HISTORY_MS; this.head++) {
      this.buckets[this.entries[this.head].bucket] -= this.entries[this.head].n;
      this.samples -= this.entries[this.head].n;
    }
    if (this.head > 1024) {
      this.entries = this.entries.slice(this.head);
      this.head = 0;
    }
  }
}

export interface Lateness {
  samples: number;
  p99Ms: number | null;
}

/** What the reorder fallback judges of the last second: its fills, those {@link REORDER_LATE_MS} late,
 *  and how unevenly the path delivered the audio (null: too little of it, or none). */
export interface PathLateness {
  fills: number;
  late: number;
  jitterMs: number | null;
}

export interface FeedbackMessage {
  type: "feedback";
  seq: number;
  first_pkt_seq: number;
  count: number;
  ref_us: number;
  arrivals_b64: string;
  recv_kbps: number;
  lost: number;
  interval_ms: number;
}

/** Records when each agent → client datagram arrived and reports them in `pkt_seq` order. */
export class FeedbackRecorder {
  /** The first `pkt_seq` not reported yet. */
  private next: number | null = null;
  private readonly arrivals = new Map<number, number>();
  private bytes = 0;
  private seq = 0;
  /** The highest `pkt_seq` arrived and when the last datagram did, and the missing ranges below it
   *  in `pkt_seq` (so also opening) order; dropped once older than {@link MAX_REORDER_MS}. */
  private highest: number | null = null;
  private lastAt: number | null = null;
  private gaps: Missing[] = [];
  /** `baseWin` tracks only `fromOpen` fills (matching 0.6.6 identically); `allWin` also includes
   *  fills from rescued burst gaps. Taking `max(baseWin, allWin)` lets a keyframe burst widen the
   *  window to the path's true jitter while ensuring rescued fills can never dilute the 99th
   *  percentile below 0.6.6. */
  private readonly baseWin = new LatenessWindow();
  private readonly allWin = new LatenessWindow();
  /** Every fill of a gap still tracked, whatever the gap was judged and whatever {@link capMs} is:
   *  how late the path really delivers, for the reorder fallback (#1446). */
  private readonly rawWin = new LatenessWindow();
  /** The same fills less the longest stall each waited through: a page that reads late, in bursts,
   *  makes mild reordering look severe (#1446 lab: 5 ms read as 15-25 ms late for 7 s). */
  private readonly pathWin = new LatenessWindow();
  /** The stalls of the last {@link MAX_REORDER_MS}, when each ended; longest first, each later one
   *  shorter, so the first after a gap opened is the longest it saw. */
  private stalls: { at: number; ms: number }[] = [];
  /** When each of the last 64 audio packets arrived, by `packet_seq`. */
  private readonly audioAt: { seq: number; at: number }[] = [];
  /** The last second's audio packets: how much later than {@link AUDIO_LAG} packets before it each
   *  came than it was sent, squared. */
  private audioShifts: { at: number; sq: number }[] = [];
  private readonly bucketCount = Math.ceil(MAX_REORDER_MS / BUCKET_MS);
  /** Datagrams that arrived since the last emitted message (for judging pending burst gaps). */
  private received = 0;
  /** Baseline rate tracker synced to the non-rescued (0.6.6) message cadence, so holding a
   *  rescued burst never shifts `perMs` out of phase with the open-time rule. */
  private rateNext: number | null = null;
  private rateAt: number;
  private rateReceived = 0;
  private perMs = 0;
  /** Lateness measured since the last {@link takeLate}. */
  private late = 0;

  constructor(private lastTake: number) {
    this.rateAt = lastTake;
  }

  /** The most the window may be, in ms: the media path sets it so a held NACK still finds its
   *  fragment in the agent's retransmit window (§Hello ack `retransmit_window_ms`). */
  capMs: () => number = () => MAX_REORDER_MS;

  /** How long a gap may stay open before it is a loss, in ms beyond {@link HOLD_BACK_MS}: how
   *  late reordered datagrams have recently come, 0 on a path that does not reorder. The frame
   *  assembler holds its NACKs by it too, so a late fragment is neither lost nor resent. */
  reorderMs(now: number): number {
    const cap = this.capMs();
    return Math.max(this.baseWin.percentile(now, cap), this.allWin.percentile(now, cap));
  }

  /** How late datagrams filled gaps over the last {@link REORDER_HISTORY_MS}, uncapped by the NACK
   *  hold budget ({@link capMs}): the fills, and the 99th percentile's 5 ms bucket as its lower edge
   *  in ms (at least that late), null below {@link REORDER_MIN_SAMPLES} fills. Below
   *  {@link REORDER_PERCENTILE_MIN_SAMPLES} fills, `ceil(0.99 * n)` is the single largest fill, so
   *  the 2nd-largest fill is used instead, so it is not one outlier in a sparse second. Only
   *  datagrams that reached the page count: Chrome discards some of the latest unread (#1446). */
  lateness(now: number): Lateness {
    const b = this.rawWin.bucket(now, true);
    return { samples: this.rawWin.count(now), p99Ms: b === null ? null : b * BUCKET_MS };
  }

  /** The same fills, less the page's own stalls ({@link STALL_MS}), and the standard deviation of the
   *  path's delay as the audio saw it, for the reorder fallback: that measures the link, whatever
   *  the picture's size (#1446 lab: 3 ms at a 5 ms spread, 5.7 ms at 10 ms). */
  pathLateness(now: number): PathLateness {
    this.audioShifts = this.audioShifts.filter((d) => now - d.at <= REORDER_HISTORY_MS);
    const n = this.audioShifts.length;
    // Each shift is the difference of two packets' delays: twice the variance of one.
    const jitterMs = n < AUDIO_MIN_PAIRS ? null : Math.sqrt(this.audioShifts.reduce((sum, d) => sum + d.sq, 0) / n / 2);
    return { fills: this.pathWin.count(now), late: this.pathWin.atLeast(REORDER_LATE_MS, now), jitterMs };
  }

  /** One datagram as it arrived, at `at` ms on the monotonic clock. */
  record(datagram: Uint8Array, at: number): void {
    if (datagram.length < 5 || !COUNTED.has(datagram[0])) return;
    const view = new DataView(datagram.buffer, datagram.byteOffset, datagram.byteLength);
    const pktSeq = view.getUint32(1, true);
    this.timeReordering(pktSeq, at);
    // §Audio: the u16 `packet_seq` follows. Not its `0x06` copy, which leaves one packet later.
    if (datagram[0] === CHANNEL_AUDIO && datagram.length >= 7) this.timeAudio(view.getUint16(5, true), at);
    this.received++;
    this.rateReceived++;
    if (this.next === null) this.next = pktSeq;
    if (this.rateNext === null) this.rateNext = pktSeq;
    if (after(this.next, pktSeq)) return; // already reported as lost
    // A bound on what a stalled reader holds: past it, the oldest go first.
    if (this.arrivals.size >= MAX_HELD) this.arrivals.delete(this.arrivals.keys().next().value!);
    this.arrivals.set(pktSeq, at);
    this.bytes += datagram.length;
  }

  private timeAudio(seq: number, at: number): void {
    const before = (seq - AUDIO_LAG) & 0xffff;
    const was = this.audioAt[before % 64];
    if (was?.seq === before) this.audioShifts.push({ at, sq: (at - was.at - AUDIO_LAG * AUDIO_PACKET_MS) ** 2 });
    this.audioAt[seq % 64] = { seq, at };
  }

  private timeReordering(pktSeq: number, at: number): void {
    // Expire first: a fill past the bound is not reordering.
    let old = 0;
    while (old < this.gaps.length && at - this.gaps[old].gap.at > MAX_REORDER_MS) old++;
    this.drop(old);
    const quietMs = at - (this.lastAt ?? at);
    this.lastAt = at;
    if (quietMs > STALL_MS) {
      this.stalls = this.stalls.filter((q) => q.ms > quietMs && at - q.at <= MAX_REORDER_MS);
      this.stalls.push({ at, ms: quietMs });
    }
    if (this.highest === null || after(pktSeq, this.highest)) {
      const width = (pktSeq - (this.highest ?? pktSeq) - 1) >>> 0;
      if (this.highest !== null && width > 0) {
        // First check the open-time baseline rate (0.6.6): if the gap already fits it, classify
        // as reorder immediately so an intervening sparse tick or holdback shift can never turn it
        // into false loss. Otherwise, no rescue while `perMs === 0` (cold start or drained rate)
        // or after a silence over the longest hold (both follow 0.6.6 as an outage); else defer to
        // the message that first reaches it.
        const cap = Math.min(MAX_REORDER_MS, this.capMs());
        const fromOpen = width <= this.perMs * cap;
        const state: Gap["state"] = fromOpen ? "reorder" : this.perMs === 0 || quietMs > cap ? "outage" : "pending";
        const gap: Gap = { at, state, fromOpen, late: null, width, ranges: 1 };
        this.gaps.push({ from: (this.highest + 1) >>> 0, to: pktSeq, gap });
        this.drop(this.gaps.length - MAX_GAPS);
      }
      this.highest = pktSeq;
      return;
    }
    // The range holding it: the last one starting at or before it.
    const base = this.gaps[0]?.from ?? 0;
    let lo = 0;
    for (let hi = this.gaps.length; lo < hi; ) {
      const mid = (lo + hi) >> 1;
      if (((pktSeq - base) >>> 0) < ((this.gaps[mid].from - base) >>> 0)) hi = mid;
      else lo = mid + 1;
    }
    const m = this.gaps[lo - 1];
    if (!m || ((pktSeq - m.from) >>> 0) >= ((m.to - m.from) >>> 0)) return;
    const gap = m.gap;
    const bucketOf = (ms: number) => Math.min(Math.floor(ms / BUCKET_MS), this.bucketCount - 1);
    const bucket = bucketOf(at - gap.at);
    this.rawWin.add(bucket, 1, at);
    this.pathWin.add(bucketOf(at - gap.at - (this.stalls.find((q) => q.at > gap.at)?.ms ?? 0)), 1, at);
    if (gap.state === "reorder") this.measure(bucket, 1, at, gap.fromOpen);
    else if (gap.state === "pending") (gap.late ??= new Array<number>(this.bucketCount).fill(0))[bucket]++;
    if (((m.to - m.from) >>> 0) === 1) {
      this.gaps.splice(lo - 1, 1);
      gap.ranges--;
      // Every one arrived: it was reordering.
      if (gap.ranges === 0 && gap.state === "pending") this.judge(gap, false, at);
    } else if (pktSeq === m.from) m.from = (m.from + 1) >>> 0;
    else if (pktSeq === ((m.to - 1) >>> 0)) m.to = pktSeq;
    else {
      this.gaps.splice(lo, 0, { from: (pktSeq + 1) >>> 0, to: m.to, gap });
      m.to = pktSeq;
      gap.ranges++;
      this.drop(this.gaps.length - MAX_GAPS);
    }
  }

  /** Stops tracking the `n` oldest ranges: what they hold is read as lost, and their gaps are
   *  outages, so what is left of them is never held and measures nothing. */
  private drop(n: number): void {
    if (n <= 0) return;
    for (const m of this.gaps.slice(0, n)) {
      m.gap.ranges--;
      m.gap.state = "outage";
      m.gap.late = null;
    }
    this.gaps = this.gaps.slice(n);
  }

  /** Adds `n` samples to the windows as of `at`; one whose fill (`fillAt`) is already older than
   *  {@link REORDER_HISTORY_MS} is stale evidence (a late `take()`) and is dropped (#1726). */
  private measure(bucket: number, n: number, at: number, fromOpen: boolean, fillAt = at): void {
    if (n === 0 || at - fillAt > REORDER_HISTORY_MS) return;
    if (fromOpen) {
      this.baseWin.add(bucket, n, at);
      this.allWin.add(bucket, n, at);
      this.late += n;
      return;
    }
    if (this.capMs() <= 0) return;
    this.allWin.add(bucket, n, at);
    this.late += n;
  }

  /** Judges a pending gap, once: a reordering's lateness so far is measured into `allWin` as of `now`, an outage's dropped. */
  private judge(gap: Gap, outage: boolean, now: number): void {
    if (gap.state !== "pending") return;
    gap.state = outage ? "outage" : "reorder";
    if (!outage) gap.late?.forEach((n, bucket) => this.measure(bucket, n, now, false, gap.at + bucket * BUCKET_MS));
    gap.late = null;
  }

  /** Advances the baseline rate tracker along the non-rescued (`fromOpen` + `baseWin`) cadence so
   *  `perMs` stays identical to 0.6.6 even while a rescued burst gap is held. */
  private advanceRate(now: number, baseOpen: number): void {
    const rFirst = this.rateNext;
    if (rFirst === null) return;
    let rLast: number | null = null;
    for (const [s, at] of this.arrivals) {
      if (at <= now - HOLD_BACK_MS && !after(rFirst, s) && (rLast === null || after(s, rLast))) rLast = s;
    }
    if (rLast === null) return;
    let rCount = Math.min(((rLast - rFirst) >>> 0) + 1, MAX_COUNT);
    const rEnd = (rFirst + rCount) >>> 0;
    const rHeld = this.gaps.find((m) => {
      if (!after(rEnd, m.from) || !after(m.to, rFirst)) return false;
      return m.gap.fromOpen && m.gap.state === "reorder" && m.gap.at > baseOpen;
    });
    if (rHeld) rCount = after(rHeld.from, rFirst) ? (rHeld.from - rFirst) >>> 0 : 0;
    if (rCount === 0) return;
    const rateInterval = Math.max(now - this.rateAt, 1);
    this.rateNext = (rFirst + rCount) >>> 0;
    this.perMs = this.rateReceived / rateInterval;
    this.rateAt = now;
    this.rateReceived = 0;
  }

  /** How many late datagrams were measured since the last call. Only a datagram that fills a gap
   *  a later one opened counts: a path that loses without reordering (a resend has its own
   *  `pkt_seq`) or an outage (a gap a message found too wide, or one after a silence) measures none, a
   *  gap no message has judged yet counts once one judges it a reordering (or all of it arrives), a
   *  gap that lost a range counts nothing more, and nothing is measured at all
   *  while {@link capMs} is 0 or less (before the first pong, or a round trip near the agent's
   *  retransmit window), so a rule reading this is off then (#1330). */
  takeLate(): number {
    const n = this.late;
    this.late = 0;
    return n;
  }

  /** The message for everything up to the newest `pkt_seq` that arrived at least
   *  {@link HOLD_BACK_MS} ago, ending before any gap a later datagram passed less than the
   *  reorder window ago; null when there is none. */
  take(now: number): FeedbackMessage | null {
    const first = this.next;
    if (first === null) return null;
    let last: number | null = null;
    for (const [s, at] of this.arrivals) {
      if (at <= now - HOLD_BACK_MS && (last === null || after(s, last))) last = s;
    }
    if (last === null) return null;
    let count = Math.min(((last - first) >>> 0) + 1, MAX_COUNT);
    const interval = Math.max(now - this.lastTake, 1);
    // A gap still inside the window may be a datagram on its way (#1330): it waits, with all after it.
    // A `fromOpen` gap (already fit the open-time rate) is held by `baseWin` (exact 0.6.6 parity);
    // a `pending` gap (wider than the open-time rate, not after a silence) is judged once against
    // the current interval's rate alone and, if rescued, held by `reorderMs(now)` so a keyframe
    // burst's own fills can widen the window to the path's true jitter (#1622).
    const capMs = this.capMs();
    const baseOpen = now - HOLD_BACK_MS - this.baseWin.percentile(now, capMs);
    const cap = Math.max(0, Math.min(MAX_REORDER_MS, capMs));
    const widest = (this.received / interval) * cap;
    const end = (first + count) >>> 0;
    // In order, up to the first held: a gap behind it waits to be judged until a message reaches it.
    const held = this.gaps.find((m) => {
      if (!after(end, m.from) || !after(m.to, first)) return false;
      this.judge(m.gap, m.gap.width > widest, now);
      if (m.gap.state !== "reorder") return false;
      const open = m.gap.fromOpen ? baseOpen : now - HOLD_BACK_MS - this.reorderMs(now);
      return m.gap.at > open;
    });
    if (held) count = after(held.from, first) ? (held.from - first) >>> 0 : 0;
    // Advance the baseline rate tracker before deleting [first, first+count) from `arrivals`.
    this.advanceRate(now, baseOpen);
    if (count === 0) return null;
    let ref = Infinity;
    for (let i = 0; i < count; i++) ref = Math.min(ref, this.arrivals.get((first + i) >>> 0) ?? Infinity);
    if (ref === Infinity) ref = now; // nothing in range arrived: every entry is 0xFFFF
    const out = new Uint8Array(count * 2);
    const view = new DataView(out.buffer);
    let lost = 0;
    for (let i = 0; i < count; i++) {
      const s = (first + i) >>> 0;
      const at = this.arrivals.get(s);
      this.arrivals.delete(s);
      if (at === undefined) lost++;
      const unit = at === undefined ? NOT_RECEIVED : Math.min(Math.round(((at - ref) * 1000) / 50), NOT_RECEIVED - 1);
      view.setUint16(i * 2, unit, true);
    }
    this.next = (first + count) >>> 0;
    this.lastTake = now;
    this.received = 0;
    const recvKbps = Math.round((this.bytes * 8) / interval);
    this.bytes = 0;
    let bin = "";
    for (const b of out) bin += String.fromCharCode(b);
    return {
      type: "feedback",
      seq: ++this.seq,
      first_pkt_seq: first,
      count,
      ref_us: Math.round(ref * 1000),
      arrivals_b64: btoa(bin),
      recv_kbps: recvKbps,
      lost,
      interval_ms: Math.round(interval),
    };
  }
}
