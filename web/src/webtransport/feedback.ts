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
/** Upper bound on retained closed one-second lateness windows if `drainLateness` is delayed or unused. */
const MAX_RETAINED_LATENESS_WINDOWS = 60;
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

  bucket(now: number): number | null {
    this.expire(now);
    const n = this.samples;
    if (n < REORDER_MIN_SAMPLES) return null;
    let b = 0;
    for (let k = Math.ceil(REORDER_PERCENTILE * n); (k -= this.buckets[b]) > 0; b++);
    return b;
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

/** Monotonic one-second window index for `at` ms: every late-fill sample belongs to exactly one
 *  window `[w * REORDER_HISTORY_MS, (w + 1) * REORDER_HISTORY_MS)` (#1446). */
export function latenessWindow(at: number): number {
  return Math.floor(at / REORDER_HISTORY_MS);
}

/** Disjoint one-second 99th-percentile lateness windows: every fill at `at` is assigned to
 *  exactly one monotonic window `latenessWindow(at)` and each completed window is drained at most
 *  once, so overlapping callbacks can never double-count a burst (#1446). */
class WindowedLateness {
  private readonly windows = new Map<number, { samples: number; buckets: number[]; expired: number }>();
  private lastDrained: number;
  private readonly bucketCount = Math.ceil(MAX_REORDER_MS / BUCKET_MS);

  constructor(startAt: number) {
    this.lastDrained = latenessWindow(startAt) - 1;
  }

  private getOrCreate(win: number): { samples: number; buckets: number[]; expired: number } | null {
    if (win <= this.lastDrained) return null;
    let entry = this.windows.get(win);
    if (!entry) {
      entry = { samples: 0, buckets: new Array<number>(this.bucketCount).fill(0), expired: 0 };
      this.windows.set(win, entry);
    }
    if (this.windows.size > MAX_RETAINED_LATENESS_WINDOWS) {
      const oldest = win - MAX_RETAINED_LATENESS_WINDOWS;
      for (const k of this.windows.keys()) {
        if (k < oldest) this.windows.delete(k);
      }
    }
    return entry;
  }

  add(bucket: number, n: number, at: number): void {
    const entry = this.getOrCreate(latenessWindow(at));
    if (!entry) return;
    entry.buckets[bucket] += n;
    entry.samples += n;
  }

  /** Records `n` counted media datagrams whose `pkt_seq` gap expired past {@link MAX_REORDER_MS}
   *  (or was evicted) without arriving in the monotonic window containing `at` (#1446). */
  addExpired(n: number, at: number): void {
    if (n <= 0) return;
    const entry = this.getOrCreate(latenessWindow(at));
    if (!entry) return;
    entry.expired += n;
  }

  /** Drains every monotonic one-second window strictly before `latenessWindow(now)` that has not
   *  been drained yet, in ascending order. Each window is returned at most once. */
  drain(now: number): Lateness[] {
    const closedThrough = latenessWindow(now) - 1;
    if (closedThrough <= this.lastDrained) return [];
    const first = Math.max(this.lastDrained + 1, closedThrough - MAX_RETAINED_LATENESS_WINDOWS + 1);
    const out: Lateness[] = [];
    for (let win = first; win <= closedThrough; win++) {
      const entry = this.windows.get(win);
      this.windows.delete(win);
      const expired = entry?.expired ?? 0;
      if (!entry || entry.samples < REORDER_MIN_SAMPLES) {
        out.push({ window: win, samples: entry?.samples ?? 0, p99Ms: null, expired });
        continue;
      }
      let b = 0;
      for (let k = Math.ceil(REORDER_PERCENTILE * entry.samples); (k -= entry.buckets[b]) > 0; b++);
      out.push({ window: win, samples: entry.samples, p99Ms: b * BUCKET_MS, expired });
    }
    for (const k of this.windows.keys()) {
      if (k <= closedThrough) this.windows.delete(k);
    }
    this.lastDrained = closedThrough;
    return out;
  }
}

export interface Lateness {
  /** Monotonic one-second window index (`latenessWindow`); set by {@link FeedbackRecorder.drainLateness}. */
  window?: number;
  samples: number;
  p99Ms: number | null;
  /** Counted media datagrams whose `pkt_seq` gap expired past {@link MAX_REORDER_MS} (or was
   *  evicted) without arriving in this window — direct evidence of undelivered / Chrome-discarded
   *  datagrams (#1446). */
  expired?: number;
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
  /** Every fill of a gap still tracked, whatever the gap was judged and whatever {@link capMs} is,
   *  partitioned into disjoint monotonic one-second windows for the reorder fallback (#1446). */
  private readonly rawWin: WindowedLateness;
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
    this.rawWin = new WindowedLateness(lastTake);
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

  /** Drains every completed monotonic one-second window strictly before `latenessWindow(now)`,
   *  uncapped by the NACK hold budget ({@link capMs}). Every late-fill sample belongs to a single
   *  window and each window is returned at most once: the fills and the 99th percentile's 5 ms
   *  bucket as its lower edge in ms (at least that late), null below {@link REORDER_MIN_SAMPLES}
   *  fills. Only datagrams that reached the page count: Chrome discards some of the latest unread
   *  (#1446). */
  drainLateness(now: number): Lateness[] {
    return this.rawWin.drain(now);
  }

  /** One datagram as it arrived, at `at` ms on the monotonic clock. */
  record(datagram: Uint8Array, at: number): void {
    if (datagram.length < 5 || !COUNTED.has(datagram[0])) return;
    const pktSeq = new DataView(datagram.buffer, datagram.byteOffset, datagram.byteLength).getUint32(1, true);
    this.timeReordering(pktSeq, at);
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

  private timeReordering(pktSeq: number, at: number): void {
    // Expire first: a fill past the bound is not reordering.
    let old = 0;
    while (old < this.gaps.length && at - this.gaps[old].gap.at > MAX_REORDER_MS) old++;
    this.drop(old, at);
    const quietMs = at - (this.lastAt ?? at);
    this.lastAt = at;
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
        this.drop(this.gaps.length - MAX_GAPS, at);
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
    const bucket = Math.min(Math.floor((at - gap.at) / BUCKET_MS), this.bucketCount - 1);
    this.rawWin.add(bucket, 1, at);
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
      this.drop(this.gaps.length - MAX_GAPS, at);
    }
  }

  /** Stops tracking the `n` oldest ranges: what they hold is read as lost, and their gaps are
   *  outages, so what is left of them is never held and measures nothing. */
  private drop(n: number, at: number): void {
    if (n <= 0) return;
    let expired = 0;
    for (const m of this.gaps.slice(0, n)) {
      expired += (m.to - m.from) >>> 0;
      m.gap.ranges--;
      m.gap.state = "outage";
      m.gap.late = null;
    }
    this.rawWin.addExpired(expired, at);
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
