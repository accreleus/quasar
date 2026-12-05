// Receiver feedback for congestion control: protocol/transport-webtransport.md §Feedback.
// The agent turns it into the rate estimate that drives the session's ABR.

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
const BUCKET_MS = 5;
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
 *  read by every rule (#1622). While `pending`, what fills it waits in `late`, per lateness bucket,
 *  and is measured only if it is judged a reordering. `missing` and `ranges`: what is still
 *  missing and how many ranges hold it. A gap that loses a range (aged or evicted) is an outage. */
interface Gap {
  at: number;
  state: "pending" | "reorder" | "outage";
  late: number[] | null;
  missing: number;
  ranges: number;
}

/** A range [`from`, `to`) of missing `pkt_seq`s, all of one gap. */
interface Missing {
  from: number;
  to: number;
  gap: Gap;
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
  /** Lateness measured in the last {@link REORDER_HISTORY_MS} (from `head` on), and how many fall
   *  in each {@link BUCKET_MS} bucket. */
  private lateness: { at: number; bucket: number; n: number }[] = [];
  private head = 0;
  private samples = 0;
  private readonly buckets = new Array<number>(Math.ceil(MAX_REORDER_MS / BUCKET_MS)).fill(0);
  /** Datagrams that arrived since the last message, and the rate of the last message's interval. */
  private received = 0;
  private perMs = 0;
  /** Lateness measured since the last {@link takeLate}. */
  private late = 0;

  constructor(private lastTake: number) {}

  /** The most the window may be, in ms: the media path sets it so a held NACK still finds its
   *  fragment in the agent's retransmit window (§Hello ack `retransmit_window_ms`). */
  capMs: () => number = () => MAX_REORDER_MS;

  /** How long a gap may stay open before it is a loss, in ms beyond {@link HOLD_BACK_MS}: how
   *  late reordered datagrams have recently come, 0 on a path that does not reorder. The frame
   *  assembler holds its NACKs by it too, so a late fragment is neither lost nor resent. */
  reorderMs(now: number): number {
    for (; this.head < this.lateness.length && now - this.lateness[this.head].at > REORDER_HISTORY_MS; this.head++) {
      this.buckets[this.lateness[this.head].bucket] -= this.lateness[this.head].n;
      this.samples -= this.lateness[this.head].n;
    }
    if (this.head > 1024) {
      this.lateness = this.lateness.slice(this.head);
      this.head = 0;
    }
    const n = this.samples;
    if (n < REORDER_MIN_SAMPLES) return 0;
    let b = 0;
    for (let k = Math.ceil(REORDER_PERCENTILE * n); (k -= this.buckets[b]) > 0; b++);
    return Math.max(0, Math.min((b + 1) * BUCKET_MS, this.capMs()));
  }

  /** One datagram as it arrived, at `at` ms on the monotonic clock. */
  record(datagram: Uint8Array, at: number): void {
    if (datagram.length < 5 || !COUNTED.has(datagram[0])) return;
    const pktSeq = new DataView(datagram.buffer, datagram.byteOffset, datagram.byteLength).getUint32(1, true);
    this.timeReordering(pktSeq, at);
    this.received++;
    if (this.next === null) this.next = pktSeq;
    else if (after(this.next, pktSeq)) return; // already reported as lost
    // A bound on what a stalled reader holds: past it, the oldest go first.
    if (this.arrivals.size >= MAX_HELD) this.arrivals.delete(this.arrivals.keys().next().value!);
    this.arrivals.set(pktSeq, at);
    this.bytes += datagram.length;
  }

  private timeReordering(pktSeq: number, at: number): void {
    // Expire first: a fill past the bound is not reordering.
    let old = 0;
    while (old < this.gaps.length && at - this.gaps[old].gap.at > MAX_REORDER_MS) old++;
    this.drop(old);
    const quietMs = at - (this.lastAt ?? at);
    this.lastAt = at;
    if (this.highest === null || after(pktSeq, this.highest)) {
      const width = (pktSeq - (this.highest ?? pktSeq) - 1) >>> 0;
      if (this.highest !== null && width > 0) {
        // With nothing arriving in the longest hold the rate was 0, so the gap is an outage whatever
        // arrives after it (a keyframe after an outage); otherwise a message judges it ({@link take}).
        const silent = quietMs > Math.min(MAX_REORDER_MS, this.capMs());
        const gap: Gap = { at, state: silent ? "outage" : "pending", late: null, missing: width, ranges: 1 };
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
    gap.missing--;
    const bucket = Math.min(Math.floor((at - gap.at) / BUCKET_MS), this.buckets.length - 1);
    if (gap.state === "reorder") this.measure(bucket, 1, at);
    else if (gap.state === "pending") (gap.late ??= new Array<number>(this.buckets.length).fill(0))[bucket]++;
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

  private measure(bucket: number, n: number, at: number): void {
    if (n === 0 || this.capMs() <= 0) return;
    this.lateness.push({ at, bucket, n });
    this.buckets[bucket] += n;
    this.samples += n;
    this.late += n;
  }

  /** Judges a pending gap, once: a reordering's lateness so far is measured as of `now`, an outage's dropped. */
  private judge(gap: Gap, outage: boolean, now: number): void {
    if (gap.state !== "pending") return;
    gap.state = outage ? "outage" : "reorder";
    if (!outage) gap.late?.forEach((n, bucket) => this.measure(bucket, n, now));
    gap.late = null;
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
    // A gap wider than what arrives in the longest hold at the current rate is an outage (§Loss
    // recovery 5): never held. The rate is the larger of the last interval's and this one's, so a
    // keyframe burst's own arrivals count and a sparse interval never narrows it; the gap is judged
    // once, by all it still misses (#1622).
    const widest = Math.max(this.perMs, this.received / interval) * Math.min(MAX_REORDER_MS, this.capMs());
    const end = (first + count) >>> 0;
    // In order, up to the first held: a gap behind it waits to be judged until a message reaches it.
    const held = this.gaps.find((m) => {
      if (!after(end, m.from) || !after(m.to, first)) return false;
      this.judge(m.gap, m.gap.missing > widest, now);
      // After judging, so the lateness of a reordering just judged widens the window.
      return m.gap.state === "reorder" && m.gap.at > now - HOLD_BACK_MS - this.reorderMs(now);
    });
    if (held) count = after(held.from, first) ? (held.from - first) >>> 0 : 0;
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
    this.perMs = this.received / interval;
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
