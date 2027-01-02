//! #1715 / #1755 pacer regression test: runs real frames through the `rtpgccbwe` element that
//! `enable_abr` hands `webrtcbin` and checks these invariants together:
//! 1. No BWE ceiling dead zone: `max-bitrate` stays strictly at `ceiling_bps` (8000 kbps),
//!    and encoder bitrate / reported `gcc_estimate_kbps` never exceed `ceiling_kbps`.
//! 2. No standing queue (`held_p50` within one frame interval) across 0–15% CBR+RTP overshoot
//!    at the session ceiling, below it under congestion (4000 kbps), and at 120 fps, where
//!    even the slow frames (`held_p95`) leave before the next one arrives.
//! 3. Pacing stays genuinely active (`span_p50 >= 3.0 ms`, >= 2 ticks, not ~0.02 ms
//!    single-tick dumps) even after an idle period before streaming starts, and one tick of
//!    credit is carried (`span_p50 < 7.5 ms`; with none a frame takes three ticks, ~10 ms).
//!    Two arms are exempt from the ceiling: overshoot-15, whose 17-packet frame needs three
//!    exact ticks (`< 12.5 ms`), and 120 fps, where one tick of carry may send a whole frame
//!    (it is held to its frame interval instead).
//! 4. Under loss, a retransmission leaves within two ticks even behind a keyframe tail or a
//!    standing queue (an estimate cut below the stream), one from a real `rtprtxsend` too.
//! 5. A burst of repairs leads queued media in arrival order but is still paced, and media
//!    keeps its share while repairs wait (at most three or four repairs in a row), from a busy
//!    pacer with no idle credit at 8000 kbps and at 3000 kbps, where a tick is two packets.
//!    Those two arms raise the leak line to 30 ms to hold a backlog; `loss-burst-8000-default`
//!    runs the first under the shipped 10 ms, where a burst may leak past the rate (#1826). In
//!    all of them a tick of a burst sends no more than its budget or the queue past the leak
//!    line, whichever is larger, and one packet.
//! 6. Repair j of a burst leaves within two ticks plus 2j packet times (half the rate while
//!    media waits), down to 1000 and 500 kbps, where a tick's budget is under one packet.
//! 7. Zero-tick carry (#1752): using `rtpgccbwe`'s own per-tick `TRACE` log, carry-over credit
//!    never exceeds one pacing tick even after idle gaps (independent of tick wake jitter),
//!    a burst under the 30 ms leak leaves packets queued across multiple ticks, and every tick
//!    that exhausts its budget with packets still queued carries `<= 0` stored allowance
//!    (preserving whole-packet debt, never positive credit).
//! 8. With FEC on (#1756) the pacing rate grows by the FEC share, so media plus FEC meets the
//!    same bound (2), and only for a peer that took ULPFEC.
//!
//! All but (1) require `deploy/patches/rtp/rtpgccbwe-pacer-headroom.patch`.
//!
//! The pacer runs on the real clock, so a busy machine that wakes it late looks like a slow
//! pacer (#1820). (2) to (6) are therefore judged only on frames and repairs that no such stall
//! touched. The pacer's lateness is the machine's only where a second witness accounts for it
//! ([`Late::by_machine`]). A run where the pacer woke late with no such witness, or with too few
//! frames left, is run again, and the arm fails if every run is like that: a hosted machine can
//! be late where neither witness sees it, but a pacer that oversleeps does it in every run. The
//! bounds don't move with load.

use std::collections::BTreeMap;
use std::ops::Range;

use glib::translate::UnsafeFrom;
use gstreamer_rtp::rtp_buffer::RTPBufferExt;

use super::rtp_mtu::accept_red_ulpfec_rtx;
use super::*;
use crate::session::fec::FecMode;
use crate::session::pipeline::{abr_glue, audio_health, codec_chain::payloader_mtu};

const KBPS: u32 = 8000;
const TICK_MS: f64 = 5.0;
/// At least two ticks (not a single-tick dump), under three (one tick of credit carried).
const PACED: Range<f64> = 3.0..1.5 * TICK_MS;
/// Two ticks. On the unpatched queue order a retransmission waits ~30 ms (#1755).
const RTX_LIMIT_MS: f64 = 2.0 * TICK_MS;
/// How late the 5 ms clock wait may wake and still count as on time.
const TIMER_SLACK: Duration = Duration::from_micros(500);
const TIMER_SLACK_MS: f64 = TIMER_SLACK.as_micros() as f64 / 1000.0;
/// The longest a stall can show in a queue that never empties: past the 30 ms leak line, or
/// one repair's debt at 500 kbps.
const PACER_MEMORY: Duration = Duration::from_millis(50);
/// How often [`judge_all`]'s sentinel thread wakes.
const SENTINEL_PERIOD: Duration = Duration::from_millis(1);
/// One tick in this many may wake late with the machine on time: a quarter of the 1 in 5 that
/// [`late_clock`] makes late.
const OWN_LATE_ONE_IN: usize = 20;
/// How often an arm runs before it fails for want of a run that can be judged.
const RUNS: usize = 5;

type Window = (Instant, Instant);
/// When the sentinel thread, which only sleeps, woke late: from when it was due to when it ran.
type Sentinel = Arc<Mutex<Vec<Window>>>;

/// Sets a GStreamer element back to `Null` on drop (including panic unwind) so an assertion
/// failure while `rtpgccbwe` is `Playing` cannot hit `rtpgccbwe`'s drop-while-running `expect`
/// and abort the whole test process.
struct NullOnDrop(gst::Element);

impl Drop for NullOnDrop {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

type Frame = (Duration, usize);

struct Arm {
    name: String,
    est_kbps: u32,
    feedback: bool,
    fps: u32,
    frames: Vec<Frame>,
    first: usize,
    /// `held_p50` must stay within one frame interval.
    held: bool,
    /// `held_p95` too, give or take [`TIMER_SLACK_MS`].
    tail: bool,
    span_ms: Range<f64>,
    /// Frames each followed by a retransmission, as rtprtxsend answers a NACK; a frame listed
    /// more than once is followed by a burst.
    rtx_after: Vec<usize>,
    /// Limits for arms built to keep the pacer busy and under the leak at each burst.
    burst: Option<Burst>,
    /// Optional `QUASAR_WEBRTC_PACER` override applied to `rtpgccbwe` before playing.
    pacer: Option<&'static str>,
    /// ULPFEC share: the pacer is told of it as in a session, and each frame is followed by
    /// its FEC packets.
    fec_pct: u32,
    /// Idle gap before frames start (tests carry-over credit hoarding).
    idle_ms: u64,
    /// Optional mid-run estimate cut: `(frame_index, new_estimated_kbps)`.
    cut_estimate_at: Option<(usize, u32)>,
    /// The pacer's thread loses 25 ms while it sends every 90th frame, from the 14th, and the
    /// sentinel's record says it slept through them too.
    stall: bool,
}

struct Burst {
    /// Repairs in a row while media waits, the most in any burst.
    max_run: usize,
    /// From the whole burst queued to the next media packet out (median).
    media_start_ms: f64,
}

impl Arm {
    fn paced(name: String, est_kbps: u32, feedback: bool, frames: Vec<Frame>) -> Self {
        Arm {
            name,
            est_kbps,
            feedback,
            fps: 60,
            frames,
            first: 120,
            held: true,
            tail: false,
            span_ms: PACED,
            rtx_after: Vec::new(),
            burst: None,
            pacer: None,
            fec_pct: 0,
            idle_ms: 500,
            cut_estimate_at: None,
            stall: false,
        }
    }
}

struct Run<'a> {
    arm: &'a Arm,
    packets_in: Vec<usize>,
    /// Per frame (then per repair): when each packet left and its place in the output.
    out: Vec<Vec<(Instant, usize)>>,
    /// Per frame (then per repair): its packets' sizes, and when the last was pushed.
    sizes: Vec<Vec<usize>>,
    queued: Vec<Instant>,
    entered: Vec<Instant>,
    rtx_entered: Vec<Instant>,
    /// From the pacer's `TRACE` log, which only [`ran_in_trace_child`] turns on.
    ticks: Vec<Tick>,
    /// When the machine, not the pacer, was late.
    stalls: Vec<Window>,
    /// Ticks from the first judged frame on, and how many woke late with the machine on time.
    judged_ticks: usize,
    own_late_ticks: usize,
    max_bitrate: u32,
    estimate_bps: u32,
    encoder_bps: u32,
    reported_gcc_kbps: f64,
}

fn percentile(sorted: &[f64], p: usize) -> f64 {
    sorted[(sorted.len() - 1) * p / 100]
}

/// One pacer tick: when it had picked what to send, how long after the one before, and how long
/// its thread had waited for a CPU by then.
struct Tick {
    at: Instant,
    elapsed: Duration,
    cpu_wait: Duration,
}

/// How long this thread has been ready to run and waited for a CPU, by the kernel's account.
/// Zero where that can't be read: then it excuses nothing.
fn cpu_wait() -> Duration {
    static SAID: std::sync::Once = std::sync::Once::new();
    let Some(stat) = audio_health::read_thread_schedstat() else {
        SAID.call_once(|| {
            eprintln!("pacer-queue no schedstat: only the sentinel can excuse a late wake")
        });
        return Duration::ZERO;
    };
    Duration::from_nanos(stat.wait_ns)
}

/// Something that ran late, and how long its thread waited for a CPU meanwhile.
struct Late {
    from: Instant,
    to: Instant,
    cpu_wait: Duration,
}

impl Late {
    /// The machine did it if at least half the time went to waiting for a CPU, or the sentinel
    /// slept through it too. A pacer that oversleeps does neither.
    fn by_machine(&self, sentinel: &[Window]) -> bool {
        let seen: Duration = sentinel
            .iter()
            .map(|(from, to)| {
                (*to)
                    .min(self.to)
                    .saturating_duration_since((*from).max(self.from))
            })
            .sum();
        self.cpu_wait.max(seen) * 2 >= self.to - self.from
    }
}

/// The ticks that woke late.
fn late_wakes(ticks: &[Tick]) -> Vec<Late> {
    let period = Duration::from_secs_f64(TICK_MS / 1000.0);
    ticks
        .iter()
        .enumerate()
        .filter_map(|(k, tick)| {
            let late = tick.elapsed.checked_sub(period)?;
            let waited_before = k
                .checked_sub(1)
                .map_or(tick.cpu_wait, |k| ticks[k].cpu_wait);
            (late > TIMER_SLACK).then(|| Late {
                from: tick.at - late,
                to: tick.at,
                cpu_wait: tick.cpu_wait.saturating_sub(waited_before),
            })
        })
        .collect()
}

impl Run<'_> {
    /// When a frame and the repairs that follow it had left.
    fn left_by(&self, frame: usize) -> Instant {
        let frames = self.entered.len();
        let repairs = self.arm.rtx_after.iter().enumerate();
        let repairs = repairs.filter(|(_, after)| **after == frame);
        std::iter::once(frame)
            .chain(repairs.map(|(j, _)| frames + j))
            .filter_map(|i| Some(self.out[i].last()?.0))
            .max()
            .unwrap_or(self.entered[frame])
    }

    /// From when the queue a frame met began to build until the frame had left. An empty queue
    /// forgets what came before it.
    fn busy(&self, frame: usize) -> (Instant, Instant) {
        let mut first = frame;
        while first > 0
            && self.left_by(first - 1) > self.entered[first]
            && self.entered[frame] - self.entered[first] < PACER_MEMORY
        {
            first -= 1;
        }
        (self.entered[first], self.left_by(frame))
    }

    /// The frames, and those followed by repairs, that no stall touched.
    fn on_time(&self) -> (Vec<usize>, Vec<usize>) {
        let frames: Vec<usize> = (self.arm.first..self.entered.len())
            .filter(|f| {
                let (from, to) = self.busy(*f);
                !self.stalls.iter().any(|(a, b)| *b > from && *a < to)
            })
            .collect();
        let mut followed = self.arm.rtx_after.clone();
        followed.dedup();
        followed.retain(|f| frames.contains(f));
        (frames, followed)
    }

    fn enough_on_time(&self) -> bool {
        let (frames, followed) = self.on_time();
        let mut repaired = self.arm.rtx_after.clone();
        repaired.dedup();
        repaired.retain(|f| *f >= self.arm.first);
        // A third, for the medians and p95s below. A steady fault is in every frame, and a rare
        // late wake is counted over every tick (`judgeable`), so neither hides in the rest.
        let judged = self.entered.len() - self.arm.first;
        frames.len() * 3 >= judged
            && (repaired.is_empty() || followed.len() >= repaired.len().div_ceil(3).max(3))
    }

    /// What the arm really pushed at the pacer: a slow test thread offers less than it asks.
    fn offered_kbps(&self) -> f64 {
        let bits = 8 * self.sizes.iter().flatten().sum::<usize>();
        let frames = self.entered.len();
        let took = (self.entered[frames - 1] - self.entered[0]).as_secs_f64();
        bits as f64 / 1000.0 / (took + 1.0 / self.arm.fps as f64)
    }

    fn moved(&self) -> String {
        format!(
            "{}: {} frames at {:.0} kbit/s, {} packets in, {} out",
            self.arm.name,
            self.entered.len(),
            self.offered_kbps(),
            self.packets_in.iter().sum::<usize>(),
            self.out.iter().map(Vec::len).sum::<usize>(),
        )
    }

    /// What must hold however busy the machine was, so a run that fails it is never run again.
    fn sound(&self) -> Result<(), String> {
        let arm = self.arm;
        let moved = self.moved();
        let frames = self.entered.len();
        if frames < arm.first + 60
            || self
                .out
                .iter()
                .map(Vec::len)
                .ne(self.packets_in.iter().copied())
        {
            return Err(format!("{moved}: the run moved too little"));
        }
        if self.ticks.is_empty() {
            return Err(format!("{moved}: no pacer tick log to tell a stall by"));
        }
        if self.max_bitrate != KBPS * 1000 {
            return Err(format!(
                "{moved}: max-bitrate {} != ceiling {} (BWE ceiling dead zone)",
                self.max_bitrate,
                KBPS * 1000
            ));
        }
        // An estimate that climbed above the arm's rate would let the unpatched 1.0x element pass.
        if self.estimate_bps > arm.est_kbps * 1000 {
            return Err(format!(
                "{moved}: estimate {} rose above the arm's {} kbps",
                self.estimate_bps, arm.est_kbps
            ));
        }
        if self.encoder_bps > KBPS * 1000 {
            return Err(format!(
                "{moved}: encoder bitrate {} exceeded ceiling {}",
                self.encoder_bps,
                KBPS * 1000
            ));
        }
        if self.reported_gcc_kbps > KBPS as f64 {
            return Err(format!(
                "{moved}: reported gcc_estimate_kbps {:.1} exceeded ceiling {KBPS}",
                self.reported_gcc_kbps
            ));
        }
        Ok(())
    }

    /// Whether the frames of a [`sound`](Self::sound) run can be judged. A run that can't is run
    /// again, and fails the arm only if the last of [`RUNS`] can't be either.
    fn judgeable(&self) -> Result<(), String> {
        let moved = self.moved();
        if self.own_late_ticks * OWN_LATE_ONE_IN > self.judged_ticks {
            return Err(format!(
                "{moved}: the pacer woke late by itself at {} of {} ticks, over 1 in \
                 {OWN_LATE_ONE_IN}, cpu_wait_ms={:.1}",
                self.own_late_ticks,
                self.judged_ticks,
                self.cpu_wait_ms()
            ));
        }
        if !self.enough_on_time() {
            let (on_time, followed) = self.on_time();
            return Err(format!(
                "{moved}: not judged, the machine stalled {} times and left {} frames and {} \
                 repairs or bursts on time",
                self.stalls.len(),
                on_time.len(),
                followed.len()
            ));
        }
        Ok(())
    }

    /// How long the pacer's thread waited for a CPU, from its first tick to its last.
    fn cpu_wait_ms(&self) -> f64 {
        let waited = |tick: Option<&Tick>| tick.map_or(Duration::ZERO, |tick| tick.cpu_wait);
        let run = waited(self.ticks.last()).saturating_sub(waited(self.ticks.first()));
        run.as_secs_f64() * 1000.0
    }

    fn judge(&self) -> Result<(), String> {
        self.sound()?;
        self.judgeable()?;
        let arm = self.arm;
        let moved = self.moved();
        let frames = self.entered.len();
        let packets_out = self.out.iter().map(Vec::len).sum::<usize>();
        let (on_time, followed) = self.on_time();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let last = |i: usize| self.out[i].last().unwrap().0;
        let first_out = |i: usize| self.out[i][0];
        let sort = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v
        };
        let held = sort(
            on_time
                .iter()
                .map(|i| ms(last(*i) - self.entered[*i]))
                .collect(),
        );
        let spans = sort(
            on_time
                .iter()
                .map(|i| ms(last(*i) - first_out(*i).0))
                .collect(),
        );
        // Repairs by the frame they follow: (index among all repairs, frame).
        let repairs = |frame: usize| {
            arm.rtx_after
                .iter()
                .enumerate()
                .filter(move |(_, after)| **after == frame)
                .map(|(j, _)| frames + j)
        };
        // A burst's first repair, like a lone one, must leave within two ticks.
        let rtx = sort(
            followed
                .iter()
                .map(|f| {
                    let j = repairs(*f).next().unwrap();
                    ms(last(j) - self.rtx_entered[j - frames])
                })
                .collect(),
        );
        let bursts: Vec<usize> = followed
            .iter()
            .copied()
            .filter(|f| repairs(*f).nth(1).is_some())
            .collect();
        // rtpgccbwe paces at 1.25x and leaks whatever its queue holds past `leak_ms`.
        let leak_ms = crate::session::settings::parse_webrtc_pacer(arm.pacer).max_queue_ms;
        let pacing_kbps = arm.est_kbps as f64 * 1.25;
        let packet_ms = self.sizes[frames..]
            .first()
            .map_or(0.0, |r| r[0] as f64 * 8.0)
            / pacing_kbps;
        // While media waits, repairs get half the rate: repair j of a burst leaves within two
        // ticks, one packet of shared-budget debt and two packet times per repair before it.
        let rtx_bound = |j: usize| 2.0 * TICK_MS + (2 * j + 1) as f64 * packet_ms + TIMER_SLACK_MS;
        // (repair, its place in the burst, wait, bound) for the repair furthest over or nearest.
        let worst_rtx = followed
            .iter()
            .flat_map(|f| repairs(*f).enumerate())
            .map(|(k, j)| {
                let wait = ms(last(j) - self.rtx_entered[j - frames]);
                (j - frames, k, wait, rtx_bound(k))
            })
            .max_by(|a, b| (a.2 - a.3).total_cmp(&(b.2 - b.3)));
        let fourth = sort(
            bursts
                .iter()
                .filter_map(|f| repairs(*f).nth(3))
                .map(|j| ms(last(j) - self.rtx_entered[j - frames]))
                .collect(),
        );
        // Every packet by its place in the output: (left, queued, bits, repair).
        let mut seq = vec![None; packets_out];
        for (i, packets) in self.out.iter().enumerate() {
            for (p, &(left, n)) in packets.iter().enumerate() {
                seq[n] = Some((left, self.queued[i], self.sizes[i][p] * 8, i >= frames));
            }
        }
        let seq: Vec<_> = seq.into_iter().map(Option::unwrap).collect();
        // From when a whole burst is queued to the next media packet out.
        let media_start = sort(
            bursts
                .iter()
                .map(|f| {
                    let z = repairs(*f).next_back().unwrap();
                    let at = self.queued[z];
                    let next = seq.iter().find(|(left, _, _, rtx)| !rtx && *left >= at);
                    next.map_or(f64::INFINITY, |(left, ..)| ms(*left - at))
                })
                .collect(),
        );
        // Per output: how many repairs in a row have left ahead of waiting media.
        let mut run_at = vec![0usize; packets_out];
        let mut queue_bits = 0usize;
        let busy: Vec<_> = bursts.iter().map(|f| self.busy(*f)).collect();
        for (n, (left, _, _, rtx)) in seq.iter().enumerate() {
            let media_waiting = seq[n..]
                .iter()
                .any(|(_, queued, _, rtx)| !rtx && queued <= left);
            if *rtx && media_waiting {
                run_at[n] = 1 + n.checked_sub(1).map_or(0, |m| run_at[m]);
            }
            if busy.iter().any(|(from, to)| (from..=to).contains(&left)) {
                let bits = seq[n..]
                    .iter()
                    .filter(|(_, queued, ..)| queued <= left)
                    .map(|(_, _, bits, _)| bits)
                    .sum();
                queue_bits = queue_bits.max(bits);
            }
        }
        let runs: Vec<usize> = {
            let mut runs: Vec<usize> = bursts
                .iter()
                .map(|f| repairs(*f).map(|j| run_at[first_out(j).1]).max().unwrap())
                .collect();
            runs.sort();
            runs
        };
        let queue_ms = queue_bits as f64 / pacing_kbps;
        // A burst's decision tick, the tick that sent its first repair: the shared budget there
        // had no idle credit iff the queue never emptied since the tick before that sent
        // anything (a tick that sends stops with budget <= 0 or the queue empty, and one that
        // sends nothing with packets queued had budget <= 0). Outputs of one tick are µs apart.
        let tick_start = |mut n: usize| {
            while n > 0 && ms(seq[n].0 - seq[n - 1].0) < 1.0 {
                n -= 1;
            }
            n
        };
        let idle_at = |f: usize| {
            let d = tick_start(first_out(repairs(f).next().unwrap()).1);
            let Some(prev) = d.checked_sub(1).map(tick_start) else {
                return Some("no tick sent before it");
            };
            let (prev_at, at) = (seq[prev].0, seq[d].0);
            if !seq[d..].iter().any(|(_, queued, ..)| *queued < prev_at) {
                return Some("idle credit (the queue emptied since the tick before)");
            }
            let media_at = seq[d..]
                .iter()
                .any(|(_, queued, _, rtx)| !rtx && *queued < at);
            (!media_at).then_some("no media queued")
        };
        // What left from a burst's first repair to the tick of its last, over the pacing rate.
        let burst_rate = sort(
            bursts
                .iter()
                .map(|f| {
                    let (a, z) = (
                        first_out(repairs(*f).next().unwrap()),
                        first_out(repairs(*f).next_back().unwrap()),
                    );
                    let bits: usize = seq[a.1..z.1]
                        .iter()
                        .filter(|(left, ..)| ms(z.0 - *left) > 1.0)
                        .map(|(_, _, bits, _)| bits)
                        .sum();
                    let span = ms(z.0 - a.0);
                    // A one-tick dump leaves nothing before its last tick: no pacing at all.
                    if span <= 1.0 || bits == 0 {
                        return f64::INFINITY;
                    }
                    bits as f64 / span / pacing_kbps
                })
                .collect(),
        );
        let held_p50 = percentile(&held, 50);
        let held_p95 = percentile(&held, 95);
        let span_p50 = percentile(&spans, 50);
        let rtx_p95 = (!rtx.is_empty()).then(|| percentile(&rtx, 95));
        // What each tick of a burst sent, against the most the leaky bucket allows it: its budget
        // (the time since the tick before, and at most one tick of carry) or what it held past
        // the leak line, whichever is larger, and the packet that crosses that limit. It takes one
        // tick at a time, so it does not catch a pacer that spends the tick of carry anew on every
        // tick (up to twice the rate), nor one that is wrong about who goes first. `burst_rate`,
        // the run length and `media_start` below do, but only on the arms that never leak:
        // nothing does under the shipped leak line.
        let packets: Vec<(Instant, Instant, f64)> = self
            .out
            .iter()
            .enumerate()
            .flat_map(|(i, out)| {
                let entered = i
                    .checked_sub(frames)
                    .map_or_else(|| self.entered[i], |j| self.rtx_entered[j]);
                out.iter()
                    .zip(&self.sizes[i])
                    .map(move |((left, _), size)| (entered, *left, *size as f64 * 8.0))
            })
            .collect();
        let largest = packets.iter().map(|p| p.2).fold(0.0, f64::max);
        let tick_of = |left: Instant| self.ticks.partition_point(|tick| tick.at <= left) - 1;
        // (bits sent, bits allowed) for the tick furthest over or nearest.
        let worst_tick = bursts
            .iter()
            .flat_map(|f| {
                let from = first_out(repairs(*f).next().unwrap()).0;
                let to = first_out(repairs(*f).next_back().unwrap()).0;
                tick_of(from)..=tick_of(to)
            })
            .map(|k| {
                let tick = &self.ticks[k];
                let left_after = |at: Instant| packets.iter().filter(move |p| p.1 >= at);
                let held: f64 = left_after(tick.at)
                    .filter(|p| p.0 <= tick.at)
                    .map(|p| p.2)
                    .sum();
                let next = self.ticks.get(k + 1).map(|next| next.at);
                let sent: f64 = left_after(tick.at)
                    .filter(|p| next.is_none_or(|next| p.1 < next))
                    .map(|p| p.2)
                    .sum();
                let budget = (ms(tick.elapsed) + TICK_MS) * pacing_kbps;
                let leak = held - f64::from(leak_ms) * pacing_kbps;
                (sent, budget.max(leak) + largest)
            })
            .max_by(|a, b| (a.0 - a.1).total_cmp(&(b.0 - b.1)));
        let interval_ms = 1000.0 / arm.fps as f64;
        eprintln!(
            "pacer-queue arm={} offered_kbps={:.0} held_p50={held_p50:.2} held_p95={held_p95:.2} \
             span_p50={span_p50:.2} rtx_p95={rtx_p95:.2?} media_start={media_start:.2?} \
             burst_rate={burst_rate:.2?} rtx_runs={runs:?} queue_ms={queue_ms:.1} \
             rtx_worst={worst_rtx:.1?} rtx_4th={fourth:.1?} \
             burst_tick_bits={worst_tick:.0?} stalls={} on_time={}/{} \
             own_late_ticks={}/{} cpu_wait_ms={:.1} max_bps={} est_bps={} enc_bps={} \
             reported_gcc_kbps={:.1}",
            arm.name,
            self.offered_kbps(),
            self.stalls.len(),
            on_time.len(),
            frames - arm.first,
            self.own_late_ticks,
            self.judged_ticks,
            self.cpu_wait_ms(),
            self.max_bitrate,
            self.estimate_bps,
            self.encoder_bps,
            self.reported_gcc_kbps,
        );
        if arm.held && held_p50 > interval_ms {
            return Err(format!(
                "{moved}: median frame stays {held_p50:.1} ms in pacer, over {interval_ms:.1} ms"
            ));
        }
        if arm.tail && held_p95 > interval_ms + TIMER_SLACK_MS {
            return Err(format!(
                "{moved}: slow frames (p95) stay {held_p95:.1} ms in pacer, past the next frame \
                 at {interval_ms:.1} ms"
            ));
        }
        if !arm.span_ms.contains(&span_p50) {
            return Err(format!(
                "{moved}: median frame span {span_p50:.2} ms outside {:?} ms (under: pacer \
                 bypassed; over: no credit carried between ticks)",
                arm.span_ms
            ));
        }
        // Below a packet per tick the first repair may wait out one packet's debt.
        let rtx_limit = RTX_LIMIT_MS.max(TICK_MS + packet_ms);
        if let Some(p95) = rtx_p95.filter(|p95| *p95 > rtx_limit) {
            return Err(format!(
                "{moved}: retransmissions wait {p95:.1} ms (p95) in pacer, over \
                 {rtx_limit:.1} ms (queued behind media)"
            ));
        }
        if let Some((r, k, wait, bound)) = worst_rtx.filter(|w| w.2 > w.3) {
            return Err(format!(
                "{moved}: repair {r} (number {k} of its burst) waited {wait:.1} ms, over \
                 {bound:.1} ms (repairs get under half the rate)"
            ));
        }
        if let Some((sent, allowed)) = worst_tick.filter(|w| w.0 > w.1) {
            return Err(format!(
                "{moved}: a tick of a burst sent {sent:.0} bits, over the {allowed:.0} its budget \
                 or the {leak_ms} ms leak line allows"
            ));
        }
        for &f in &bursts {
            let order: Vec<usize> = repairs(f).map(|j| first_out(j).1).collect();
            if !order.is_sorted() {
                return Err(format!(
                    "{moved}: repairs after frame {f} left out of arrival order"
                ));
            }
            if order[0] > self.out[f].last().unwrap().1 {
                return Err(format!(
                    "{moved}: repairs after frame {f} left after all of its media (queued behind it)"
                ));
            }
        }
        if let (Some(limits), false) = (&arm.burst, bursts.is_empty()) {
            // The arm's premise: a leak would send past the budget and hide the split.
            if queue_ms >= f64::from(leak_ms) {
                return Err(format!(
                    "{moved}: the queue reached {queue_ms:.1} ms, past the {leak_ms} ms leak"
                ));
            }
            if let Some((f, why)) = bursts.iter().find_map(|f| idle_at(*f).map(|why| (f, why))) {
                return Err(format!(
                    "{moved}: the burst after frame {f} met {why} at its decision tick"
                ));
            }
            // Half a tick of allowance caps a call's repairs, whatever the tick schedule: three
            // at 8000 kbps (media follows in the same tick), four at 3000 (two per tick, and a
            // late tick's allowance is still capped). Unbounded, the whole burst goes first.
            let run = runs.last().copied().unwrap_or(0);
            if run > limits.max_run {
                return Err(format!(
                    "{moved}: {run} repairs in a row left while media waited, over {} \
                     (repairs starve media)",
                    limits.max_run
                ));
            }
            let start = percentile(&media_start, 50);
            if start > limits.media_start_ms {
                return Err(format!(
                    "{moved}: media waits {start:.1} ms (median) behind a burst of repairs, \
                     over {:.1} ms (repairs starve media)",
                    limits.media_start_ms
                ));
            }
            // Repairs are charged to the budget like media: a burst may not raise the rate.
            let rate = percentile(&burst_rate, 50);
            if rate > 1.25 {
                return Err(format!(
                    "{moved}: a burst of repairs left at {rate:.2}x the pacing rate (median), \
                     over 1.25x (repairs bypass the budget)"
                ));
            }
        }
        Ok(())
    }
}

fn steady(kbps: u32, fps: u32, frames: u32) -> Vec<Frame> {
    let bytes = kbps as usize * 1000 / 8 / fps as usize;
    (0..frames)
        .map(|i| (Duration::from_secs(1) * i / fps, bytes))
        .collect()
}

fn run<'a>(arm: &'a Arm, sentinel: &Sentinel) -> Run<'a> {
    let mut cfg = host_cfg(false);
    cfg.stream.bitrate_kbps = KBPS;
    cfg.stream.fps = arm.fps as i32;
    let payload = payloader_mtu(crate::session::DEFAULT_RTP_MTU) as usize - 12;
    let frames = &arm.frames;
    // rtpulpfecenc sends a share of the packet count, and each is as long as the longest it
    // protects.
    let mut fec_due = 0;
    let mut sizes: Vec<Vec<usize>> = frames
        .iter()
        .map(|(_, bytes)| {
            let media = bytes.div_ceil(payload);
            fec_due += media * arm.fec_pct as usize;
            let fec = fec_due / 100;
            fec_due %= 100;
            (0..media)
                .map(|p| 12 + payload.min(bytes - p * payload))
                .chain(std::iter::repeat_n(12 + payload, fec))
                .collect()
        })
        .collect();
    sizes.extend(arm.rtx_after.iter().map(|_| vec![12 + payload]));
    let packets_in: Vec<usize> = sizes.iter().map(Vec::len).collect();

    let webrtc = gst::ElementFactory::make("webrtcbin").build().unwrap();
    let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
    encoder.set_property("bitrate", arm.est_kbps * 1000);
    let metrics = Arc::new(SessionMetrics::new("smooth", arm.fps));
    let (tx, _trace) = mpsc::channel(16);
    let trace = DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
    let expected_pacer = crate::session::settings::parse_webrtc_pacer(arm.pacer);
    cfg.webrtc_pacer = expected_pacer;
    abr_glue::enable_abr(
        &webrtc,
        &encoder,
        &cfg,
        metrics.clone(),
        trace,
        "pacer".into(),
        None,
        super::super::webrtc_transport::VideoEncoderGate::accepted_for_test(),
    );
    let bwe = webrtc
        .emit_by_name::<Option<gst::Element>>(
            "request-aux-sender",
            &[&None::<gstreamer_webrtc::WebRTCDTLSTransport>],
        )
        .expect("enable_abr hands webrtcbin an rtpgccbwe");
    assert_eq!(
        bwe.property::<f64>("pacing-factor"),
        expected_pacer.pacing_factor,
        "arm {}: request-aux-sender did not apply pacing-factor",
        arm.name
    );
    assert_eq!(
        bwe.property::<i32>("max-carry-ticks"),
        expected_pacer.max_carry_ticks,
        "arm {}: request-aux-sender did not apply max-carry-ticks",
        arm.name
    );
    assert_eq!(
        bwe.property::<u32>("max-queue-ms"),
        expected_pacer.max_queue_ms,
        "arm {}: request-aux-sender did not apply max-queue-ms",
        arm.name
    );
    assert_eq!(
        bwe.property::<bool>("rtx-lead"),
        expected_pacer.rtx_lead,
        "arm {}: request-aux-sender did not apply rtx-lead",
        arm.name
    );
    if arm.est_kbps != KBPS {
        bwe.set_property("estimated-bitrate", arm.est_kbps * 1000);
    }
    if arm.fec_pct > 0 {
        // What webrtcbin adds for a peer that took ULPFEC, after the pacer when it bundles.
        let fec = gst::ElementFactory::make("rtpulpfecenc")
            .property("pt", 98u32)
            .property("percentage", arm.fec_pct)
            .build()
            .unwrap();
        webrtc
            .downcast_ref::<gst::Bin>()
            .unwrap()
            .add(&fec)
            .unwrap();
    }

    let trace = PacerTraceCapture::start(&bwe);
    let out = Arc::new(Mutex::new((vec![Vec::new(); packets_in.len()], 0usize)));
    let into = out.clone();
    let stalled = if arm.stall { frames.len() } else { 0 };
    // This run's own stalls, which must not excuse another arm's pacer.
    let slept_through = Sentinel::default();
    let sleeps = slept_through.clone();
    let late_sends = Arc::new(Mutex::new(Vec::new()));
    let sent_late = late_sends.clone();
    let ticked = trace.lines.clone();
    let epoch = Instant::now();
    let feedback = arm.feedback;
    let pending = Mutex::new((0u32, Vec::<gst::Structure>::new(), epoch));
    let sink = gst::Pad::builder(gst::PadDirection::Sink)
        .chain_function(move |pad, _, buffer| {
            let i = buffer.offset() as usize;
            if i < stalled && i % 90 == 14 && into.lock().unwrap().0[i].is_empty() {
                let from = Instant::now();
                std::thread::sleep(Duration::from_millis(25));
                sleeps.lock().unwrap().push((from, Instant::now()));
            }
            let now = Instant::now();
            // The tick that sends this packet logged its line on this thread just before.
            if let Some(tick) = ticked.lock().unwrap().last() {
                if now - tick.at > TIMER_SLACK {
                    sent_late.lock().unwrap().push(Late {
                        from: tick.at,
                        to: now,
                        cpu_wait: cpu_wait().saturating_sub(tick.cpu_wait),
                    });
                }
            }
            let mut sent = into.lock().unwrap();
            let (out, n) = &mut *sent;
            out[i].push((now, *n));
            *n += 1;
            drop(sent);
            if !feedback {
                return Ok(gst::FlowSuccess::Ok);
            }
            let mut held = pending.lock().unwrap();
            let (seq, packets, reported) = &mut *held;
            let left = gst::ClockTime::from_nseconds((now - epoch).as_nanos() as u64);
            packets.push(
                gst::Structure::builder("RTPTWCCPacket")
                    .field("seqnum", *seq & 0xffff)
                    .field("local-ts", left)
                    .field("remote-ts", left + gst::ClockTime::from_mseconds(1))
                    .field("size", buffer.size() as u32)
                    .field("lost", false)
                    .build(),
            );
            *seq += 1;
            if now - *reported >= Duration::from_millis(50) {
                *reported = now;
                let packets = glib::ValueArray::new(std::mem::take(packets));
                drop(held);
                let mut report = gst::Structure::new_empty("RTPTWCCPackets");
                // SAFETY: the array holds only `gst::Structure`s, which are `Send`.
                report.set_value("packets", unsafe {
                    glib::SendValue::unsafe_from(packets.to_value().into_raw())
                });
                pad.push_event(gst::event::CustomUpstream::new(report));
            }
            Ok(gst::FlowSuccess::Ok)
        })
        .build();
    let src = gst::Pad::builder(gst::PadDirection::Src).build();
    src.link(&bwe.static_pad("sink").unwrap()).unwrap();
    bwe.static_pad("src").unwrap().link(&sink).unwrap();
    sink.set_active(true).unwrap();
    src.set_active(true).unwrap();
    bwe.set_state(gst::State::Playing).unwrap();
    let _bwe_guard = NullOnDrop(bwe.clone());
    src.push_event(gst::event::StreamStart::new("pacer"));
    src.push_event(gst::event::Caps::new(&gst::Caps::new_empty_simple(
        "application/x-rtp",
    )));
    src.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
        gst::ClockTime,
    >::new()));

    // Idle period before media begins: on unpatched rtpgccbwe this hoards ~5 Mbit of
    // positive budget_offset and disables pacing (~0.02 ms span) for every frame below.
    if arm.idle_ms > 0 {
        std::thread::sleep(Duration::from_millis(arm.idle_ms));
    }

    let mut start = Instant::now();
    let mut slow_pushes = Vec::new();
    let mut entered = Vec::new();
    let mut rtx_entered = Vec::new();
    let mut queued = Vec::new();
    let mut rtx_queued = Vec::new();
    let mut rtx_after = arm.rtx_after.iter().peekable();
    for (i, (at, _)) in frames.iter().enumerate() {
        std::thread::sleep((start + *at).saturating_duration_since(Instant::now()));
        // A push the machine held up moves the rest back with it: frames never bunch behind it.
        let late = Instant::now().saturating_duration_since(start + *at);
        if late > TIMER_SLACK {
            start += late;
        }
        if let Some((cut_frame, cut_kbps)) = arm.cut_estimate_at {
            if i == cut_frame {
                bwe.set_property("estimated-bitrate", cut_kbps * 1000);
            }
        }
        let waited = cpu_wait();
        entered.push(Instant::now());
        for size in &sizes[i] {
            let mut buffer = gst::Buffer::with_size(*size).unwrap();
            buffer.get_mut().unwrap().set_offset(i as u64);
            src.push(buffer).unwrap();
        }
        queued.push(Instant::now());
        while rtx_after.next_if_eq(&&i).is_some() {
            let mut buffer = gst::Buffer::with_size(12 + payload).unwrap();
            let buf = buffer.get_mut().unwrap();
            buf.set_offset((frames.len() + rtx_entered.len()) as u64);
            buf.set_flags(gst::BufferFlags::from_bits_retain(
                gstreamer_rtp::RTPBufferFlags::RETRANSMISSION.bits(),
            ));
            rtx_entered.push(Instant::now());
            src.push(buffer).unwrap();
            rtx_queued.push(Instant::now());
        }
        let to = Instant::now();
        if to - entered[i] > TIMER_SLACK {
            slow_pushes.push(Late {
                from: entered[i],
                to,
                cpu_wait: cpu_wait().saturating_sub(waited),
            });
        }
    }
    queued.extend(rtx_queued);
    std::thread::sleep(Duration::from_millis(200));
    let max_bitrate = bwe.property::<u32>("max-bitrate");
    let estimate_bps = bwe.property::<u32>("estimated-bitrate");
    let encoder_bps = encoder.property::<u32>("bitrate");
    let reported_gcc_kbps = metrics.gcc_estimate_kbps();
    bwe.set_state(gst::State::Null).unwrap();
    src.set_active(false).unwrap();
    sink.set_active(false).unwrap();
    metrics.clear_hooks();
    let out = std::mem::take(&mut out.lock().unwrap().0);
    let ticks: Vec<Tick> = trace
        .finish()
        .iter()
        .filter_map(|line| {
            Some(Tick {
                at: line.at,
                elapsed: Duration::from_nanos(
                    parse_pacer_tick_trace(&line.text)?.elapsed_ns as u64,
                ),
                cpu_wait: line.cpu_wait,
            })
        })
        .collect();
    let mut sentinel = sentinel.lock().unwrap().clone();
    sentinel.append(&mut slept_through.lock().unwrap());
    let late_sends = std::mem::take(&mut *late_sends.lock().unwrap());
    let judged_from = entered[arm.first];
    let wakes = late_wakes(&ticks);
    let own_late_ticks = wakes
        .iter()
        .filter(|wake| wake.to >= judged_from && !wake.by_machine(&sentinel))
        .count();
    let stalls = wakes
        .into_iter()
        .chain(late_sends)
        .chain(slow_pushes)
        .filter(|late| late.by_machine(&sentinel))
        .map(|late| (late.from, late.to))
        .collect();
    Run {
        arm,
        packets_in,
        out,
        sizes,
        queued,
        entered,
        rtx_entered,
        judged_ticks: ticks.iter().filter(|tick| tick.at >= judged_from).count(),
        own_late_ticks,
        ticks,
        stalls,
        max_bitrate,
        estimate_bps,
        encoder_bps,
        reported_gcc_kbps,
    }
}

/// Runs every arm at once, again where a run can't be judged, and returns each arm's verdict.
fn judge_all(arms: &[Arm]) -> Vec<Result<(), String>> {
    let sentinel = Sentinel::default();
    std::thread::scope(|s| {
        // Dropped, on a panic too, it ends the sentinel.
        let (_running, ended) = std::sync::mpsc::channel::<()>();
        let slept_through = sentinel.clone();
        s.spawn(move || {
            let mut due = Instant::now() + SENTINEL_PERIOD;
            while ended.recv_timeout(SENTINEL_PERIOD)
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                let now = Instant::now();
                if now.saturating_duration_since(due) > TIMER_SLACK {
                    slept_through.lock().unwrap().push((due, now));
                }
                due = Instant::now() + SENTINEL_PERIOD;
            }
        });
        let handles: Vec<_> = arms
            .iter()
            .map(|arm| {
                let sentinel = &sentinel;
                s.spawn(move || {
                    let mut last = run(arm, sentinel);
                    for _ in 1..RUNS {
                        if last.sound().is_err() {
                            break;
                        }
                        let Err(why) = last.judgeable() else {
                            break;
                        };
                        eprintln!("pacer-queue run again: {why}");
                        last = run(arm, sentinel);
                    }
                    last.judge()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

/// A system clock that wakes one waiter in five 2 ms late, for its first `late_for` waits: a
/// pacer late by its own timer.
mod late_clock {
    use std::sync::atomic::{AtomicU32, Ordering};

    use glib::subclass::prelude::*;
    use gstreamer as gst;
    use gstreamer::subclass::prelude::*;

    #[derive(Default)]
    pub struct Imp {
        waits: AtomicU32,
        late_for: AtomicU32,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Imp {
        const NAME: &'static str = "QuasarTestLateClock";
        type Type = LateClock;
        type ParentType = gst::SystemClock;
    }

    impl ObjectImpl for Imp {}
    impl GstObjectImpl for Imp {}
    impl ClockImpl for Imp {
        fn wait(
            &self,
            id: &gst::ClockId,
        ) -> (
            Result<gst::ClockSuccess, gst::ClockError>,
            gst::ClockTimeDiff,
        ) {
            let woke = self.parent_wait(id);
            let n = self.waits.fetch_add(1, Ordering::Relaxed);
            if n % 5 == 4 && n < self.late_for.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            woke
        }
    }
    impl SystemClockImpl for Imp {}

    glib::wrapper! {
        pub struct LateClock(ObjectSubclass<Imp>)
            @extends gst::SystemClock, gst::Clock, gst::Object;
    }

    impl LateClock {
        pub fn new(late_for: u32) -> Self {
            let clock: Self = glib::Object::new();
            clock.imp().late_for.store(late_for, Ordering::Relaxed);
            clock
        }
    }
}

/// A NACK naming 10 packets (a burst loss) at 8000 kbps, from a busy pacer: frames of over two
/// ticks, and a 2.5x frame before each burst still queued when it comes. Pins
/// `max-queue-ms=30` so the ~27 ms backlog stays below the leak ceiling across the 16.67 ms
/// frame interval and exercises the non-leaking RTX/media split (the 10 ms default drains
/// before the next 60 fps frame and leaks the burst past 1.25x).
fn loss_burst_8000() -> Arm {
    let big =
        |(i, (at, bytes)): (usize, Frame)| (at, if i % 30 == 14 { bytes * 5 / 2 } else { bytes });
    Arm {
        held: false,
        span_ms: PACED.start..f64::INFINITY,
        rtx_after: (15..300).step_by(30).flat_map(|f| [f; 10]).collect(),
        burst: Some(Burst {
            max_run: 3,
            media_start_ms: 1.5 * TICK_MS,
        }),
        pacer: Some("max-queue-ms=30"),
        ..Arm::paced(
            "loss-burst-8000".into(),
            KBPS,
            false,
            steady(6400, 60, 300)
                .into_iter()
                .enumerate()
                .map(big)
                .collect(),
        )
    }
}

#[test]
fn a_late_wake_is_the_machines_only_with_a_second_witness() {
    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let tick = |ms, elapsed, waited| Tick {
        at: at(ms),
        elapsed: Duration::from_millis(elapsed),
        cpu_wait: Duration::from_millis(waited),
    };
    // 2 ms late three times: alone, waiting for a CPU, and while the sentinel overslept.
    let ticks = [
        tick(5, 5, 7),
        tick(12, 7, 7),
        tick(19, 7, 9),
        tick(26, 7, 9),
        tick(31, 5, 9),
    ];
    let late = late_wakes(&ticks);
    let sentinel = [(at(24), at(26))];
    let by_machine: Vec<bool> = late.iter().map(|l| l.by_machine(&sentinel)).collect();
    assert_eq!(by_machine, [false, true, true]);
}

/// #1820: a machine that stalls the pacer's thread is not a slow pacer (each stall holds a
/// burst's backlog past the leak line), and does not hide one, nor one that wakes late with the
/// machine on time.
#[test]
fn a_stalled_machine_neither_fails_a_good_pacer_nor_hides_a_slow_one() {
    if !live_webrtc_available() {
        return;
    }
    if ran_in_trace_child("a_stalled_machine_neither_fails_a_good_pacer_nor_hides_a_slow_one") {
        return;
    }
    let _serial = serial();
    let good = Arm {
        name: "stalled-loss-burst-8000".into(),
        stall: true,
        ..loss_burst_8000()
    };
    let slow = Arm {
        stall: true,
        pacer: Some("pacing-factor=1.0,max-queue-ms=30"),
        ..Arm::paced(
            "stalled-slow-overshoot-10".into(),
            KBPS,
            false,
            steady(KBPS * 110 / 100, 60, 300),
        )
    };
    let verdicts = judge_all(&[good, slow]);
    assert_eq!(verdicts[0], Ok(()));
    let slow = verdicts[1].as_ref().expect_err("a 1.0x pacer passed");
    assert!(slow.contains("median frame stays"), "{slow}");

    // The pacer takes its clock when it starts, from the process: this one is the test's own.
    let on_late_clock = |late_for: u32| {
        gst::SystemClock::set_default(Some(&late_clock::LateClock::new(late_for)));
        let verdict = judge_all(&[Arm::paced(
            format!("late-wakes-overshoot-10-for-{late_for}"),
            KBPS,
            false,
            steady(KBPS * 110 / 100, 60, 300),
        )]);
        gst::SystemClock::set_default(None::<&gst::Clock>);
        verdict.into_iter().next().unwrap()
    };
    let late = on_late_clock(u32::MAX).expect_err("a pacer that oversleeps passed");
    assert!(late.contains("woke late by itself"), "{late}");
    // Late in its first run only (over 1000 ticks), as a hosted machine can be.
    assert_eq!(on_late_clock(1000), Ok(()));
}

#[test]
fn pacer_drains_within_frame_interval_and_keeps_pacing_active() {
    if !live_webrtc_available() {
        return;
    }
    if ran_in_trace_child("pacer_drains_within_frame_interval_and_keeps_pacing_active") {
        return;
    }
    let _serial = serial();
    let mut arms: Vec<Arm> = [0, 7, 10, 15]
        .into_iter()
        .map(|over| Arm {
            // A 17-packet frame at 9200 kbps (157 kbit) fits two ticks of 10000 kbps only with
            // nearly a full tick of credit, which depends on where it lands between ticks.
            span_ms: if over == 15 {
                PACED.start..2.5 * TICK_MS
            } else {
                PACED
            },
            ..Arm::paced(
                format!("overshoot-{over}"),
                KBPS,
                true,
                steady(KBPS * (100 + over) / 100, 60, 300),
            )
        })
        .collect();
    // Congested setpoint (4000 kbps) with +10% CBR+RTP overhead: verifies 1.25x pacer
    // headroom works below the session ceiling too, not only at max-bitrate. No TWCC
    // feedback: lossless feedback would let GCC ramp the estimate past 4400 kbps.
    arms.push(Arm::paced(
        "congested-4000-overshoot-10".into(),
        4000,
        false,
        steady(4400, 60, 300),
    ));
    // 120 fps: a frame interval (8.3 ms) is under two ticks, so one tick of carry may send a
    // whole frame at once; what must hold is that it drains within its interval. With no
    // carry a frame takes two ticks and the slow ones miss it.
    arms.push(Arm {
        fps: 120,
        first: 240,
        tail: true,
        span_ms: 0.0..f64::INFINITY,
        ..Arm::paced(
            "fps120-overshoot-10".into(),
            KBPS,
            true,
            steady(KBPS * 110 / 100, 120, 600),
        )
    });
    // #1756: the overshoot-10 stream with 20 % FEC, about 1.32x the setpoint. Under
    // `max-queue-ms=30` a pacer that does not cover the FEC keeps a standing queue. Under the
    // shipped 10 ms it leaks that queue away in bursts instead, so that arm shows the shipped
    // pacer still paces with FEC on, and passes with or without the FEC share.
    for (name, pacer) in [
        ("fec-20-overshoot-10", Some("max-queue-ms=30")),
        ("fec-20-overshoot-10-default", None),
    ] {
        arms.push(Arm {
            fec_pct: 20,
            pacer,
            // 20 packets on a 1.5x tick, as overshoot-15's 17 on a 1.25x one: two or three ticks.
            span_ms: PACED.start..2.5 * TICK_MS,
            ..Arm::paced(name.into(), KBPS, true, steady(KBPS * 110 / 100, 60, 300))
        });
    }
    // #1755, under 2% loss: a retransmission for about one packet in fifty. Behind a 6x
    // keyframe every 30 frames (what a PLI brings), and behind the standing queue left when
    // loss cuts the estimate below what the encoder still sends.
    let keyframes =
        |(i, (at, bytes)): (usize, Frame)| (at, bytes * if i % 30 == 0 { 6 } else { 1 });
    arms.push(Arm {
        span_ms: 0.0..f64::INFINITY,
        rtx_after: (0..300).step_by(30).collect(),
        ..Arm::paced(
            "loss-keyframe".into(),
            KBPS,
            false,
            steady(6000, 60, 300)
                .into_iter()
                .enumerate()
                .map(keyframes)
                .collect(),
        )
    });
    arms.push(Arm {
        held: false,
        span_ms: 0.0..f64::INFINITY,
        rtx_after: (0..300).step_by(3).collect(),
        ..Arm::paced(
            "loss-estimate-cut-6000".into(),
            6000,
            false,
            steady(KBPS * 110 / 100, 60, 300),
        )
    });
    arms.push(loss_burst_8000());
    // The same frames and repairs under the shipped leak line, about 10 packets here. A leak
    // passes the 1.25x of `burst` by design; what each tick may send still holds.
    arms.push(Arm {
        name: "loss-burst-8000-default".into(),
        pacer: None,
        burst: None,
        ..loss_burst_8000()
    });
    // The same at 3000 kbps, where a tick's budget is two packets: a per-tick allowance
    // with whole-packet overshoot gives each tick to repairs while media waits. Three frames
    // over the pacing rate build a backlog; a one-packet frame and five repairs then keep the
    // queue under the 30 ms leak (pinned explicitly so the ~22 ms backlog does not leak under
    // the 10 ms default).
    let payload = payloader_mtu(crate::session::DEFAULT_RTP_MTU) as usize - 12;
    arms.push(Arm {
        held: false,
        span_ms: 0.0..f64::INFINITY,
        rtx_after: (15..300).step_by(30).flat_map(|f| [f; 5]).collect(),
        // Two repairs fill the first tick, so media goes in the second.
        burst: Some(Burst {
            max_run: 4,
            media_start_ms: 2.0 * TICK_MS,
        }),
        pacer: Some("max-queue-ms=30"),
        ..Arm::paced(
            "contention-3000".into(),
            3000,
            false,
            (0..300u32)
                .map(|i| {
                    let packets = match i % 30 {
                        12 => 8,
                        13..=14 => 9,
                        15 => 1,
                        _ => 3,
                    };
                    (Duration::from_secs(1) * i / 60, packets * payload)
                })
                .collect(),
        )
    });
    // Below a packet per tick (1000 and 500 kbps: a tick is 0.68 and 0.34 of a 1152 B
    // packet), one-packet frames at ~75% of the pacing rate and four repairs every half
    // second; the 10 ms leak is about one packet and under one, so each burst leaks.
    for (kbps, fps) in [(1000, 100), (500, 50)] {
        arms.push(Arm {
            fps,
            first: fps as usize,
            held: false,
            span_ms: 0.0..f64::INFINITY,
            rtx_after: (fps as usize / 2..5 * fps as usize)
                .step_by(fps as usize / 2)
                .flat_map(|f| [f; 4])
                .collect(),
            ..Arm::paced(
                format!("sub-packet-{kbps}"),
                kbps,
                false,
                (0..5 * fps)
                    .map(|i| (Duration::from_secs(1) * i / fps, payload))
                    .collect(),
            )
        });
    }
    let errors: Vec<String> = judge_all(&arms)
        .into_iter()
        .filter_map(Result::err)
        .collect();
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

/// The repair a real `rtprtxsend` makes (webrtcbin puts one in front of the pacer) carries
/// the flag the pacer reads, and leaves ahead of the media queued before it.
#[test]
fn a_real_rtprtxsend_repair_leaves_ahead_of_queued_media() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (pt, rtx_pt, ssrc) = (96u8, 97u8, 0x1234_5678u32);
    let rtx = gst::ElementFactory::make("rtprtxsend")
        .property(
            "payload-type-map",
            gst::Structure::builder("application/x-rtp-pt-map")
                .field(pt.to_string(), rtx_pt as u32)
                .build(),
        )
        .build()
        .unwrap();
    let bwe = gst::ElementFactory::make("rtpgccbwe").build().unwrap();
    // 2.5 Mbit/s paced: the 30 packets below leave over ~30 ms once the leak has run.
    bwe.set_property("estimated-bitrate", 2_000_000u32);

    let out = Arc::new(Mutex::new(Vec::<(Instant, u8, bool)>::new()));
    let into = out.clone();
    let sink = gst::Pad::builder(gst::PadDirection::Sink)
        .chain_function(move |_, _, buffer| {
            // SAFETY: reads a plain field; `flags()` would drop the RTP-specific bit.
            let flags = unsafe { (*buffer.as_ptr()).mini_object.flags };
            let flagged = flags & gstreamer_rtp::RTPBufferFlags::RETRANSMISSION.bits() != 0;
            let pt = gstreamer_rtp::RTPBuffer::from_buffer_readable(&buffer)
                .unwrap()
                .payload_type();
            into.lock().unwrap().push((Instant::now(), pt, flagged));
            Ok(gst::FlowSuccess::Ok)
        })
        .build();
    let src = gst::Pad::builder(gst::PadDirection::Src).build();
    src.link(&rtx.static_pad("sink").unwrap()).unwrap();
    rtx.static_pad("src")
        .unwrap()
        .link(&bwe.static_pad("sink").unwrap())
        .unwrap();
    bwe.static_pad("src").unwrap().link(&sink).unwrap();
    sink.set_active(true).unwrap();
    src.set_active(true).unwrap();
    bwe.set_state(gst::State::Playing).unwrap();
    let _bwe_guard = NullOnDrop(bwe.clone());
    rtx.set_state(gst::State::Playing).unwrap();
    let _rtx_guard = NullOnDrop(rtx.clone());
    src.push_event(gst::event::StreamStart::new("rtx"));
    src.push_event(gst::event::Caps::new(
        &gst::Caps::builder("application/x-rtp")
            .field("media", "video")
            .field("clock-rate", 90000)
            .field("encoding-name", "H264")
            .field("payload", pt as i32)
            .field("ssrc", ssrc)
            .build(),
    ));
    src.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
        gst::ClockTime,
    >::new()));
    std::thread::sleep(Duration::from_millis(100));

    for seq in 0..30u16 {
        let mut buffer = gst::Buffer::new_rtp_with_sizes(1100, 0, 0).unwrap();
        {
            let mut rtp =
                gstreamer_rtp::RTPBuffer::from_buffer_writable(buffer.get_mut().unwrap()).unwrap();
            rtp.set_payload_type(pt);
            rtp.set_seq(seq);
            rtp.set_ssrc(ssrc);
        }
        src.push(buffer).unwrap();
    }
    let asked = Instant::now();
    bwe.static_pad("src")
        .unwrap()
        .send_event(gst::event::CustomUpstream::new(
            gst::Structure::builder("GstRTPRetransmissionRequest")
                .field("seqnum", 3u32)
                .field("ssrc", ssrc)
                .build(),
        ));
    std::thread::sleep(Duration::from_millis(200));
    rtx.set_state(gst::State::Null).unwrap();
    bwe.set_state(gst::State::Null).unwrap();
    src.set_active(false).unwrap();
    sink.set_active(false).unwrap();

    let out = std::mem::take(&mut *out.lock().unwrap());
    let repairs: Vec<usize> = (0..out.len()).filter(|i| out[*i].1 == rtx_pt).collect();
    let media_last = (0..out.len()).rfind(|i| out[*i].1 == pt);
    let [repair] = repairs[..] else {
        panic!("expected one repair from rtprtxsend, got {}", repairs.len());
    };
    let (left, _, flagged) = out[repair];
    let waited = (left - asked).as_secs_f64() * 1000.0;
    eprintln!(
        "pacer-rtx repair at {repair} of {}, last media at {media_last:?}, waited {waited:.2} ms",
        out.len()
    );
    assert!(
        flagged,
        "rtprtxsend's repair lacks GST_RTP_BUFFER_FLAG_RETRANSMISSION"
    );
    assert!(
        media_last.is_some_and(|m| repair < m),
        "the repair left after all the media queued before it"
    );
    assert!(
        waited <= RTX_LIMIT_MS + TIMER_SLACK_MS,
        "the repair waited {waited:.1} ms, over {RTX_LIMIT_MS:.1} ms"
    );
}

/// #1963: the element `enable_abr` hands `webrtcbin` passes on retransmission requests only up
/// to the resend share, and every other upstream event.
#[test]
fn requests_past_the_resend_share_do_not_reach_rtprtxsend() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut cfg = host_cfg(false);
    cfg.stream.bitrate_kbps = KBPS;
    cfg.stream.fps = 60;
    let webrtc = gst::ElementFactory::make("webrtcbin").build().unwrap();
    let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
    encoder.set_property("bitrate", KBPS * 1000);
    let metrics = Arc::new(SessionMetrics::new("smooth", 60));
    let (tx, _trace) = mpsc::channel(16);
    let trace = DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
    abr_glue::enable_abr(
        &webrtc,
        &encoder,
        &cfg,
        metrics.clone(),
        trace,
        "resend-limit".into(),
        None,
        super::super::webrtc_transport::VideoEncoderGate::accepted_for_test(),
    );
    let bwe = webrtc
        .emit_by_name::<Option<gst::Element>>(
            "request-aux-sender",
            &[&None::<gstreamer_webrtc::WebRTCDTLSTransport>],
        )
        .expect("enable_abr hands webrtcbin an rtpgccbwe");

    // Stands where `rtprtxsend` does.
    let passed = Arc::new(Mutex::new(BTreeMap::<String, usize>::new()));
    let into = passed.clone();
    let before = gst::Pad::builder(gst::PadDirection::Src)
        .event_function(move |_, _, event| {
            if let Some(s) = event.structure() {
                *into
                    .lock()
                    .unwrap()
                    .entry(s.name().to_string())
                    .or_default() += 1;
            }
            true
        })
        .build();
    before.link(&bwe.static_pad("sink").unwrap()).unwrap();
    before.set_active(true).unwrap();
    bwe.set_state(gst::State::Paused).unwrap();
    let _bwe_guard = NullOnDrop(bwe.clone());

    let src = bwe.static_pad("src").unwrap();
    let ask = |name: &str, n: u32| {
        for seq in 0..n {
            src.send_event(gst::event::CustomUpstream::new(
                gst::Structure::builder(name)
                    .field("seqnum", seq)
                    .field("ssrc", 1u32)
                    .build(),
            ));
        }
    };
    let asked = Instant::now();
    ask("GstRTPRetransmissionRequest", 1000);
    let took = asked.elapsed().as_secs_f64();
    ask("GstForceKeyUnit", 50);

    let passed = std::mem::take(&mut *passed.lock().unwrap());
    // One second of a quarter of 8 Mbit/s, and what the asking itself earned.
    let packets = 2_000_000.0 / (f64::from(cfg.rtp_mtu) * 8.0);
    let resends = passed.get("GstRTPRetransmissionRequest").copied();
    let resends = resends.unwrap_or(0) as f64;
    assert!(
        (packets - 1.0..=packets * (1.0 + took) + 1.0).contains(&resends),
        "{resends} of 1000 requests passed, not {packets:.0}"
    );
    assert_eq!(passed.get("GstForceKeyUnit"), Some(&50));
    bwe.set_state(gst::State::Null).unwrap();
    before.set_active(false).unwrap();
    metrics.clear_hooks();
}

/// Parsed `rtpgccbwe` per-tick `TRACE` log emitted by `State::create_buffer_list()`:
/// `"{elapsed} bitrate: {est}kbps budget: {budget}kb/{total_budget}kb sending: {sending}kb Remaining: {remaining}kb/{total_size}kb"`.
#[derive(Debug, PartialEq)]
struct PacerTick {
    elapsed_ns: u128,
    bitrate_kbps: f64,
    /// Remaining budget at tick exit, right before `State::budget_offset` is updated.
    budget_kb: f64,
    /// `elapsed_bits + previous budget_offset` at tick entry.
    total_budget_kb: f64,
    sending_kb: f64,
    remaining_kb: f64,
    total_size_kb: f64,
}

fn parse_time_duration_ns(s: &str) -> Option<u128> {
    if s.is_empty() {
        return None;
    }
    let mut total: u128 = 0;
    let mut rest = s;
    while !rest.is_empty() {
        let digits_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits_end == 0 {
            return None;
        }
        let val: u128 = rest[..digits_end].parse().ok()?;
        rest = &rest[digits_end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        if unit_end == 0 {
            return None;
        }
        let scale: u128 = match &rest[..unit_end] {
            "d" => 86_400_000_000_000,
            "h" => 3_600_000_000_000,
            "m" => 60_000_000_000,
            "s" => 1_000_000_000,
            "ms" => 1_000_000,
            "µs" | "μs" | "us" => 1_000,
            "ns" => 1,
            _ => return None,
        };
        total = total.checked_add(val.checked_mul(scale)?)?;
        rest = &rest[unit_end..];
    }
    Some(total)
}

fn parse_pacer_tick_trace(msg: &str) -> Option<PacerTick> {
    let mut parts = msg.split_whitespace();
    let elapsed_ns = parse_time_duration_ns(parts.next()?)?;
    if parts.next()? != "bitrate:" {
        return None;
    }
    let bitrate_kbps = parts.next()?.strip_suffix("kbps")?.parse::<f64>().ok()?;
    if parts.next()? != "budget:" {
        return None;
    }
    let (budget_s, total_budget_s) = parts.next()?.split_once('/')?;
    let budget_kb = budget_s.strip_suffix("kb")?.parse::<f64>().ok()?;
    let total_budget_kb = total_budget_s.strip_suffix("kb")?.parse::<f64>().ok()?;
    if parts.next()? != "sending:" {
        return None;
    }
    let sending_kb = parts.next()?.strip_suffix("kb")?.parse::<f64>().ok()?;
    if parts.next()? != "Remaining:" {
        return None;
    }
    let (remaining_s, total_size_s) = parts.next()?.split_once('/')?;
    let remaining_kb = remaining_s.strip_suffix("kb")?.parse::<f64>().ok()?;
    let total_size_kb = total_size_s.strip_suffix("kb")?.parse::<f64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(PacerTick {
        elapsed_ns,
        bitrate_kbps,
        budget_kb,
        total_budget_kb,
        sending_kb,
        remaining_kb,
        total_size_kb,
    })
}

/// Captures `rtpgccbwe` `TRACE` lines for one `bwe` instance. The log function is removed on
/// drop (including unwind); `gst_debug_set_active` and thresholds are never touched here because
/// they are process-wide and not thread-safe, so the test runs in its own process with
/// `GST_DEBUG` set before GStreamer initializes.
struct PacerTraceCapture {
    log_fn: Option<gst::log::DebugLogFunction>,
    lines: Arc<Mutex<Vec<TraceLine>>>,
}

/// A line, when it was logged, and the logging thread's [`cpu_wait`] then.
struct TraceLine {
    at: Instant,
    cpu_wait: Duration,
    text: String,
}

/// `GST_DEBUG` is read once, at GStreamer's start, so a test that needs [`PacerTraceCapture`]
/// calls this right after its [`live_webrtc_available`] check, whose skip message libtest would
/// drop in the child: it runs the named test of this module in a process of its own with the log
/// on and returns true, or returns false in that process.
fn ran_in_trace_child(test: &str) -> bool {
    const CHILD_ENV: &str = "QUASAR_PACER_TRACE_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        return false;
    }
    let _serial = serial();
    let name = format!("{}::{test}", module_path!().split_once("::").unwrap().1);
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .env("GST_DEBUG", "rtpgccbwe:7")
        .env("GST_DEBUG_FILE", "/dev/null")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "trace child failed ({}):\n{stdout}\n{stderr}",
        out.status
    );
    // Past libtest's capture, which drops what a passing test prints: a green run's log is where
    // the arms' numbers are read.
    let numbers: String = stderr
        .split_inclusive('\n')
        .filter(|line| line.starts_with("pacer-"))
        .collect();
    let _ = std::io::Write::write_all(&mut std::io::stderr(), numbers.as_bytes());
    true
}

impl PacerTraceCapture {
    fn start(bwe: &gst::Element) -> Self {
        let bwe_addr = bwe.as_ptr() as usize;
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let log_fn = gst::log::add_log_function(move |cat, level, _file, func, _line, obj, msg| {
            if cat.name() == "rtpgccbwe"
                && level == gst::DebugLevel::Trace
                && func.ends_with("create_buffer_list")
                && obj.is_some_and(|o| o.as_ptr() as usize == bwe_addr)
            {
                if let Some(text) = msg.get() {
                    let line = TraceLine {
                        at: Instant::now(),
                        cpu_wait: cpu_wait(),
                        text: text.to_string(),
                    };
                    sink.lock().unwrap().push(line);
                }
            }
        });
        Self {
            log_fn: Some(log_fn),
            lines,
        }
    }

    fn finish(mut self) -> Vec<TraceLine> {
        self.restore();
        std::mem::take(&mut *self.lines.lock().unwrap())
    }

    fn restore(&mut self) {
        if let Some(log_fn) = self.log_fn.take() {
            gst::log::remove_log_function(log_fn);
        }
    }
}

impl Drop for PacerTraceCapture {
    fn drop(&mut self) {
        self.restore();
    }
}

#[test]
fn parse_pacer_tick_trace_handles_signed_budget_and_compound_durations() {
    let tick = parse_pacer_tick_trace(
        "5ms685µs359ns bitrate: 8000.00kbps budget: -3.60kb/100.40kb sending: 104.00kb Remaining: 136.00kb/240.00kb",
    )
    .expect("valid tick trace");
    assert_eq!(tick.elapsed_ns, 5_685_359);
    assert_eq!(tick.bitrate_kbps, 8000.0);
    assert_eq!(tick.budget_kb, -3.60);
    assert_eq!(tick.total_budget_kb, 100.40);
    assert_eq!(tick.sending_kb, 104.00);
    assert_eq!(tick.remaining_kb, 136.00);
    assert_eq!(tick.total_size_kb, 240.00);

    let zero = parse_pacer_tick_trace(
        "0s bitrate: 8000.00kbps budget: 0.00kb/0.00kb sending: 0.00kb Remaining: 0.00kb/0.00kb",
    )
    .expect("zero duration trace");
    assert_eq!(zero.elapsed_ns, 0);

    let compound = parse_time_duration_ns("1s2ms3µs4ns").expect("compound duration");
    assert_eq!(compound, 1_002_003_004);
}

/// #1752 zero-tick carry: reads `rtpgccbwe`'s own per-tick `TRACE` log (`elapsed`, `budget`,
/// `total_budget`, `Remaining`) to verify directly against the pacer's real tick boundaries:
/// 1. Carry-over into any tick never exceeds one pacing tick (`5 ms`), even after 120 ms idle
///    gaps, regardless of scheduler wake jitter (subtracting the tick's exact `elapsed` budget).
/// 2. After any tick that exhausts its budget with packets still queued below the 30 ms leak
///    threshold, the stored `budget_offset` carried into the next tick is `<= 0` (and preserves
///    negative whole-packet debt rather than carrying positive credit).
#[test]
fn pacer_carries_zero_allowance_after_exhausted_tick() {
    if !live_webrtc_available() {
        return;
    }
    if ran_in_trace_child("pacer_carries_zero_allowance_after_exhausted_tick") {
        return;
    }
    let _serial = serial();

    // 8000 kbps estimate -> 10000 kbps (1.25x) pacing rate:
    // 1 tick (5 ms) = 50 kb; 30 ms leak = 300 kb.
    // A 30-packet burst of 1000 B (240 kb = 24 ms) stays strictly below the 30 ms leak while
    // spanning ~4 ticks with the 1-tick carry cap: tick 0 exhausts its budget with ~136 kb still
    // queued, and subsequent ticks drain with <= 0 stored allowance carried from their predecessor.
    const PKT_BYTES: usize = 1000;
    const BURST_PACKETS: usize = 30;
    const TRIALS: usize = 5;
    const IDLE_MS: u64 = 120;
    // `human_kbits` formats to 0.01 kb (0.001 ms at 10 Mbps); 0.05 kb (0.005 ms) absorbs
    // rounding error across two formatted fields while rejecting any positive carry >= 0.01 ms.
    const TRACE_ROUND_KB: f64 = 0.05;

    let pacing_kbps = KBPS as f64 * 1.25;
    let pacing_kb_per_ms = pacing_kbps / 1000.0;
    let tick_budget_kb = TICK_MS * pacing_kb_per_ms;
    let max_remaining_kb = 30.0 * pacing_kb_per_ms;

    let bwe = gst::ElementFactory::make("rtpgccbwe").build().unwrap();
    bwe.set_property("estimated-bitrate", KBPS * 1000);
    let trace = PacerTraceCapture::start(&bwe);

    let out_count = Arc::new(Mutex::new(0usize));
    let into = out_count.clone();
    let sink = gst::Pad::builder(gst::PadDirection::Sink)
        .chain_function(move |_, _, _buffer| {
            *into.lock().unwrap() += 1;
            Ok(gst::FlowSuccess::Ok)
        })
        .build();
    let src = gst::Pad::builder(gst::PadDirection::Src).build();
    src.link(&bwe.static_pad("sink").unwrap()).unwrap();
    bwe.static_pad("src").unwrap().link(&sink).unwrap();
    sink.set_active(true).unwrap();
    src.set_active(true).unwrap();
    bwe.set_state(gst::State::Playing).unwrap();
    let _bwe_guard = NullOnDrop(bwe.clone());
    src.push_event(gst::event::StreamStart::new("zero-carry"));
    src.push_event(gst::event::Caps::new(&gst::Caps::new_empty_simple(
        "application/x-rtp",
    )));
    src.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
        gst::ClockTime,
    >::new()));

    for trial in 0..TRIALS {
        // Idle long enough (~24 ticks) that removing or widening the carry cap hoards credit.
        std::thread::sleep(Duration::from_millis(IDLE_MS));
        for _ in 0..BURST_PACKETS {
            let mut buffer = gst::Buffer::with_size(PKT_BYTES).unwrap();
            buffer.get_mut().unwrap().set_offset(trial as u64);
            src.push(buffer).unwrap();
        }
        // Wait for the ~24 ms burst to drain completely before the next idle gap begins.
        std::thread::sleep(Duration::from_millis(80));
    }
    bwe.set_state(gst::State::Null).unwrap();
    src.set_active(false).unwrap();
    sink.set_active(false).unwrap();

    let raw_lines = trace.finish();
    let packets_out = *out_count.lock().unwrap();
    assert_eq!(
        packets_out,
        TRIALS * BURST_PACKETS,
        "expected {} packets out, got {packets_out}",
        TRIALS * BURST_PACKETS,
    );

    let ticks: Vec<PacerTick> = raw_lines
        .iter()
        .map(|TraceLine { text: line, .. }| {
            parse_pacer_tick_trace(line)
                .unwrap_or_else(|| panic!("unexpected rtpgccbwe TRACE line: {line:?}"))
        })
        .collect();
    assert!(
        !ticks.is_empty(),
        "expected rtpgccbwe per-tick TRACE lines, captured none"
    );

    let expected_sent_kb = (TRIALS * BURST_PACKETS * PKT_BYTES * 8) as f64 / 1000.0;
    let trace_sent_kb: f64 = ticks.iter().map(|t| t.sending_kb).sum();
    assert!(
        (trace_sent_kb - expected_sent_kb).abs() <= 1.0,
        "trace recorded {trace_sent_kb:.2} kb sent, expected {expected_sent_kb:.2} kb"
    );

    // Exact elapsed budget credited at tick entry, in kb (`elapsed_s * pacing_kbps`).
    let elapsed_kb = |t: &PacerTick| t.elapsed_ns as f64 * pacing_kbps / 1e9;
    // Stored `budget_offset` carried into tick `t`: `total_budget - elapsed_bits`.
    let carried_in_kb = |t: &PacerTick| t.total_budget_kb - elapsed_kb(t);

    let mut idle_ticks = 0usize;
    let mut exhausted_ticks = 0usize;
    let mut max_carry_ms = f64::NEG_INFINITY;
    let mut max_exhausted_carry_ms = f64::NEG_INFINITY;
    let mut max_debt_drift_ms = 0.0f64;

    for (i, tick) in ticks.iter().enumerate() {
        assert!(
            (tick.bitrate_kbps - KBPS as f64).abs() < 0.01,
            "tick {i}: estimated bitrate drifted to {:.2} kbps (expected {KBPS})",
            tick.bitrate_kbps,
        );
        if tick.total_size_kb == 0.0 {
            idle_ticks += 1;
        }
        let carry_kb = carried_in_kb(tick);
        let carry_ms = carry_kb / pacing_kb_per_ms;
        max_carry_ms = max_carry_ms.max(carry_ms);
        assert!(
            carry_kb <= tick_budget_kb + TRACE_ROUND_KB,
            "tick {i}: carried {carry_ms:.3} ms ({carry_kb:.2} kb) into tick \
             (total_budget={:.2} kb, elapsed={:.3} ms), over 1-tick cap {TICK_MS:.2} ms",
            tick.total_budget_kb,
            tick.elapsed_ns as f64 / 1e6,
        );
    }

    for i in 0..ticks.len().saturating_sub(1) {
        let tick = &ticks[i];
        // A tick that leaves packets queued while strictly below the 30 ms leak threshold did not
        // leak, so the `while budget > 0` loop exited only after exhausting its budget (`<= 0`).
        if tick.remaining_kb <= 0.0 || tick.total_size_kb >= max_remaining_kb - 1.0 {
            continue;
        }
        exhausted_ticks += 1;
        assert!(
            tick.budget_kb <= TRACE_ROUND_KB,
            "tick {i}: left {:.2} kb queued below the leak threshold with positive budget {:.2} kb",
            tick.remaining_kb,
            tick.budget_kb,
        );
        let next = &ticks[i + 1];
        let stored_kb = carried_in_kb(next);
        let stored_ms = stored_kb / pacing_kb_per_ms;
        max_exhausted_carry_ms = max_exhausted_carry_ms.max(stored_ms);
        assert!(
            stored_kb <= TRACE_ROUND_KB,
            "tick {i} -> {}: stored allowance after exhausted tick was {stored_ms:+.3} ms \
             ({stored_kb:+.2} kb; prev budget={:.2} kb, remaining={:.2}/{:.2} kb, \
             next total_budget={:.2} kb, elapsed={:.3} ms); expected <= 0",
            i + 1,
            tick.budget_kb,
            tick.remaining_kb,
            tick.total_size_kb,
            next.total_budget_kb,
            next.elapsed_ns as f64 / 1e6,
        );
        // Whole-packet overshoot debt must carry intact into the next tick (not be forgiven or
        // padded with positive credit).
        let drift_kb = stored_kb - tick.budget_kb;
        max_debt_drift_ms = max_debt_drift_ms.max(drift_kb.abs() / pacing_kb_per_ms);
        assert!(
            drift_kb <= 2.0 * TRACE_ROUND_KB,
            "tick {i} -> {}: stored allowance {stored_kb:+.2} kb exceeded prior tick's ending \
             budget {:.2} kb by {drift_kb:+.2} kb (debt forgiven or positive credit added)",
            i + 1,
            tick.budget_kb,
        );
    }

    eprintln!(
        "pacer-zero-carry trials={TRIALS} ticks={} idle_ticks={idle_ticks} \
         exhausted_ticks={exhausted_ticks} max_carry_ms={max_carry_ms:.3} \
         max_exhausted_carry_ms={max_exhausted_carry_ms:.3} max_debt_drift_ms={max_debt_drift_ms:.3}",
        ticks.len(),
    );
    assert!(
        idle_ticks >= TRIALS * 5,
        "expected at least {} idle ticks across {TRIALS} idle gaps, got {idle_ticks}",
        TRIALS * 5,
    );
    assert!(
        exhausted_ticks >= TRIALS,
        "expected at least {TRIALS} exhausted non-leaking ticks across {TRIALS} bursts, \
         got {exhausted_ticks} (carry cap missing or too large)",
    );
}

impl Run<'_> {
    fn frame_metrics(&self, range: Range<usize>) -> (f64, f64, f64, f64) {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let sort = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v
        };
        let held = sort(
            range
                .clone()
                .map(|i| ms(self.out[i].last().unwrap().0 - self.entered[i]))
                .collect(),
        );
        let spans = sort(
            range
                .map(|i| ms(self.out[i].last().unwrap().0 - self.out[i][0].0))
                .collect(),
        );
        (
            percentile(&held, 50),
            percentile(&held, 95),
            percentile(&spans, 50),
            percentile(&spans, 95),
        )
    }
}

/// `QUASAR_WEBRTC_PACER=upstream` reproduces unpatched gst-plugins-rs `rtpgccbwe` (0.6.6):
/// 1. 500 ms of startup idle hoards unbounded carry credit and dumps each frame in one tick.
/// 2. Without startup idle credit, +10 % CBR overshoot at 1.0x pacing builds a standing queue
///    over a full 60 fps frame interval (#1715).
///
/// Both assertions fail if the preset is ignored.
#[test]
fn upstream_preset_reproduces_unpatched_element() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let idle_arm = Arm {
        pacer: Some("upstream"),
        idle_ms: 500,
        first: 30,
        ..Arm::paced(
            "upstream-idle-credit".into(),
            KBPS,
            false,
            steady(KBPS, 60, 180),
        )
    };
    let overshoot_arm = Arm {
        pacer: Some("upstream"),
        idle_ms: 0,
        first: 60,
        ..Arm::paced(
            "upstream-overshoot-10".into(),
            KBPS,
            false,
            steady(KBPS * 110 / 100, 60, 240),
        )
    };

    let (idle_run, overshoot_run) = std::thread::scope(|s| {
        let a = s.spawn(|| run(&idle_arm, &Sentinel::default()));
        let b = s.spawn(|| run(&overshoot_arm, &Sentinel::default()));
        (a.join().unwrap(), b.join().unwrap())
    });

    let (idle_held_p50, _, idle_span_p50, _) =
        idle_run.frame_metrics(idle_arm.first..idle_run.entered.len());
    let (over_held_p50, over_held_p95, over_span_p50, _) =
        overshoot_run.frame_metrics(overshoot_arm.first..overshoot_run.entered.len());
    eprintln!(
        "pacer-upstream arm=upstream-idle-credit span_p50={idle_span_p50:.2} held_p50={idle_held_p50:.2}"
    );
    eprintln!(
        "pacer-upstream arm=upstream-overshoot-10 span_p50={over_span_p50:.2} held_p50={over_held_p50:.2} held_p95={over_held_p95:.2}"
    );

    assert!(
        idle_span_p50 < 1.0,
        "upstream idle credit should dump frames in one tick (< 1.0 ms), got span_p50={idle_span_p50:.2} ms"
    );
    let interval_ms = 1000.0 / 60.0;
    assert!(
        over_held_p50 > interval_ms,
        "upstream overshoot-10 should hold p50 over a frame interval ({interval_ms:.2} ms), got held_p50={over_held_p50:.2} ms"
    );
}

/// #1755 "estimate cut under loss": stream at 8000 kbps, then GCC cuts the estimate to 3500 kbps
/// for 2 s with ~2 % drops (1 RTX every 3 frames) and ~1/s keyframes of 8 average frames.
/// Compares default (`max-queue-ms=10`), `upstream`, `max-queue-ms=30` (0.6.7), and
/// `max-carry-ticks=4`; asserts the default keeps p95 frame span <= 12 ms where
/// `max-queue-ms=30` does not.
#[test]
fn estimate_cut_under_loss_compares_pacer_presets() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let keyframes = [90usize, 150usize];
    let base_frames: Vec<Frame> = steady(KBPS, 60, 180)
        .into_iter()
        .enumerate()
        .map(|(i, (at, bytes))| {
            if keyframes.contains(&i) {
                (at, bytes * 8)
            } else {
                (at, bytes)
            }
        })
        .collect();
    // 2% drops over ~15 packets/frame ~= 1 repair every 3 frames during the 2 s cut window.
    let rtx_after: Vec<usize> = (60..180).step_by(3).collect();
    let presets: [(&str, Option<&'static str>); 4] = [
        ("default", None),
        ("upstream", Some("upstream")),
        ("max-queue-ms=30", Some("max-queue-ms=30")),
        ("max-carry-ticks=4", Some("max-carry-ticks=4")),
    ];
    let arms: Vec<Arm> = presets
        .iter()
        .map(|(label, spec)| Arm {
            pacer: *spec,
            idle_ms: 0,
            first: 65,
            cut_estimate_at: Some((60, 3500)),
            rtx_after: rtx_after.clone(),
            ..Arm::paced(
                format!("cut-loss-{label}"),
                KBPS,
                false,
                base_frames.clone(),
            )
        })
        .collect();

    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let results: Vec<(&str, f64, f64)> = std::thread::scope(|s| {
        let handles: Vec<_> = arms
            .iter()
            .zip(presets.iter().map(|(l, _)| *l))
            .map(|(arm, label)| s.spawn(move || (label, run(arm, &Sentinel::default()))))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                let (label, r) = h.join().unwrap();
                let (held_p50, held_p95, span_p50, span_p95) =
                    r.frame_metrics(r.arm.first..r.entered.len());
                let kf_complete: Vec<f64> = keyframes
                    .iter()
                    .map(|&kf| ms(r.out[kf].last().unwrap().0 - r.entered[kf]))
                    .collect();
                let kf_span: Vec<f64> = keyframes
                    .iter()
                    .map(|&kf| ms(r.out[kf].last().unwrap().0 - r.out[kf][0].0))
                    .collect();
                eprintln!(
                    "pacer-cut-loss preset={label} span_p50={span_p50:.2} span_p95={span_p95:.2} \
                     held_p50={held_p50:.2} held_p95={held_p95:.2} kf_complete_ms={kf_complete:.2?} \
                     kf_span_ms={kf_span:.2?}"
                );
                (label, span_p50, span_p95)
            })
            .collect()
    });

    let default_span_p95 = results.iter().find(|(l, _, _)| *l == "default").unwrap().2;
    let mq30_span_p95 = results
        .iter()
        .find(|(l, _, _)| *l == "max-queue-ms=30")
        .unwrap()
        .2;
    assert!(
        default_span_p95 <= 12.0,
        "default (max-queue-ms=10) should keep cut-window p95 frame span <= 12.0 ms, got {default_span_p95:.2} ms"
    );
    assert!(
        mq30_span_p95 > 12.0,
        "max-queue-ms=30 (0.6.7) should exceed 12.0 ms p95 frame span under cut, got {mq30_span_p95:.2} ms"
    );
}

/// Production `request-aux-sender` callback in `enable_abr` applies every `QUASAR_WEBRTC_PACER`
/// property with no second write; removing the call or any single property write fails here.
#[test]
fn request_aux_sender_applies_all_four_pacer_properties() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut cfg = host_cfg(false);
    cfg.stream.bitrate_kbps = KBPS;
    cfg.stream.fps = 60;
    let want = crate::session::settings::parse_webrtc_pacer(Some(
        "pacing-factor=1.5,max-carry-ticks=4,max-queue-ms=10,rtx-lead=false",
    ));
    cfg.webrtc_pacer = want;

    let webrtc = gst::ElementFactory::make("webrtcbin").build().unwrap();
    let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
    encoder.set_property("bitrate", KBPS * 1000);
    let metrics = Arc::new(SessionMetrics::new("smooth", 60));
    let (tx, _trace) = mpsc::channel(16);
    let trace = DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
    abr_glue::enable_abr(
        &webrtc,
        &encoder,
        &cfg,
        metrics.clone(),
        trace,
        "pacer-props".into(),
        None,
        super::super::webrtc_transport::VideoEncoderGate::accepted_for_test(),
    );
    let bwe = webrtc
        .emit_by_name::<Option<gst::Element>>(
            "request-aux-sender",
            &[&None::<gstreamer_webrtc::WebRTCDTLSTransport>],
        )
        .expect("enable_abr hands webrtcbin an rtpgccbwe");

    assert_eq!(bwe.property::<f64>("pacing-factor"), 1.5);
    assert_eq!(bwe.property::<i32>("max-carry-ticks"), 4);
    assert_eq!(bwe.property::<u32>("max-queue-ms"), 10);
    assert!(!bwe.property::<bool>("rtx-lead"));
    metrics.clear_hooks();
}

/// #1756 through a real offer and answer, where `webrtcbin` adds the FEC encoder: the pacing
/// rate follows the FEC share live, and FEC off, or a peer that takes no ULPFEC (it is sent
/// none), leaves the rate alone.
#[test]
fn the_pacing_rate_covers_fec_only_for_a_peer_that_takes_it() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let element = |host: &Host, factory: &str| {
        let webrtc = host.transports.video.webrtc.clone();
        let webrtc = webrtc.downcast::<gst::Bin>().expect("webrtcbin is a bin");
        webrtc
            .iterate_recurse()
            .into_iter()
            .flatten()
            .find(|e| e.factory().is_some_and(|f| f.name() == factory))
    };
    let explicit = "pacing-factor=1.5";
    for (what, mode, takes_fec, pacer) in [
        ("taken", FecMode::Fixed, true, "default"),
        ("refused", FecMode::Fixed, false, "default"),
        ("off", FecMode::Off, false, "default"),
        ("taken-explicit-factor", FecMode::Fixed, true, explicit),
        ("taken-upstream", FecMode::Fixed, true, "upstream"),
    ] {
        let mut cfg = host_cfg(false);
        cfg.fec_mode = mode;
        cfg.fec_percentage = 20;
        cfg.webrtc_pacer = crate::session::settings::parse_webrtc_pacer(Some(pacer));
        let configured = cfg.webrtc_pacer.pacing_factor;
        let mut host = Host::start_cfg(&format!("pacer-fec-{what}"), cfg);
        if takes_fec {
            host.munge_answer = Some(accept_red_ulpfec_rtx);
        }
        let mut peer = Peer::new();
        assert!(
            pump(&mut host, &mut peer, Duration::from_secs(20), |h, p| {
                p.video.dtls_state() == "connected" && element(h, "rtpulpfecenc").is_some()
            }),
            "FEC {what}: the peer never connected: {}",
            describe(&peer)
        );
        let bwe = element(&host, "rtpgccbwe").expect("rtpgccbwe in the video transport");
        let video = host
            .transports
            .video
            .webrtc
            .emit_by_name::<Option<gstreamer_webrtc::WebRTCRTPTransceiver>>(
                "get-transceiver",
                &[&0i32],
            )
            .expect("video transceiver");
        // The launch share, then what the auto controller writes on disarm and arm.
        for (percentage, write) in [(20u32, false), (0, true), (40, true)] {
            if write {
                video.set_property("fec-percentage", percentage);
            }
            let covered = takes_fec && pacer != "upstream";
            let share = if covered { percentage } else { 0 };
            let want = configured * f64::from(100 + share) / 100.0;
            let got = bwe.property::<f64>("pacing-factor");
            assert!(
                (got - want).abs() < 1e-9,
                "FEC {what}, {percentage}%: pacing-factor {got}, want {want}"
            );
        }
    }
}

/// `pacing_factor * estimated_bitrate` must truncate (not round to nearest) so the default 1.25x
/// is byte-identical to integration's `estimated_bitrate * 5 / 4`: at 3_500_002 bps truncation
/// yields 4_375_002 bps (rounding yields 4_375_003 bps). With `max-queue-ms=8000` the leak
/// threshold is exactly `pacing_bitrate` bytes (35_000_016 bits vs 35_000_024 bits).
#[test]
fn pacing_bitrate_truncates_instead_of_rounding() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let bwe = gst::ElementFactory::make("rtpgccbwe").build().unwrap();
    bwe.set_property("estimated-bitrate", 3_500_002u32);
    bwe.set_property("pacing-factor", 1.25f64);
    bwe.set_property("max-carry-ticks", 0i32);
    bwe.set_property("max-queue-ms", 8_000u32);

    let (tx, rx) = std::sync::mpsc::channel::<usize>();
    let sink = gst::Pad::builder(gst::PadDirection::Sink)
        .chain_function(move |_, _, buffer| {
            let _ = tx.send(buffer.size());
            Ok(gst::FlowSuccess::Ok)
        })
        .build();
    let src = gst::Pad::builder(gst::PadDirection::Src).build();
    src.link(&bwe.static_pad("sink").unwrap()).unwrap();
    bwe.static_pad("src").unwrap().link(&sink).unwrap();
    sink.set_active(true).unwrap();
    src.set_active(true).unwrap();
    bwe.set_state(gst::State::Playing).unwrap();
    let _bwe_guard = NullOnDrop(bwe.clone());
    src.push_event(gst::event::StreamStart::new("trunc"));
    src.push_event(gst::event::Caps::new(&gst::Caps::new_empty_simple(
        "application/x-rtp",
    )));
    src.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
        gst::ClockTime,
    >::new()));

    // Prime ~900 ms of negative budget debt (500_000 B = 4_000_000 bits at 4.375 Mbit/s).
    src.push(gst::Buffer::with_size(500_000).unwrap()).unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(500))
            .expect("priming buffer should leave on first tick"),
        500_000
    );

    // Push exactly 4_375_002 B (35_000_016 bits == truncated maximum_remaining_bits): must NOT leak.
    for size in [1_000_000usize, 1_000_000, 1_000_000, 1_000_000, 375_002] {
        src.push(gst::Buffer::with_size(size).unwrap()).unwrap();
    }
    assert!(
        rx.recv_timeout(Duration::from_millis(60)).is_err(),
        "4_375_002 B equals the truncated 8000 ms ceiling and must not leak while in budget debt"
    );

    // One more byte reaches 4_375_003 B (35_000_024 bits): strictly over 4_375_002 (truncation ->
    // leaks on the next 5 ms tick), but equal to 4_375_003 (rounding -> would NOT leak for ~800 ms).
    src.push(gst::Buffer::with_size(1).unwrap()).unwrap();
    let leaked = rx.recv_timeout(Duration::from_millis(150));

    bwe.set_state(gst::State::Null).unwrap();
    src.set_active(false).unwrap();
    sink.set_active(false).unwrap();

    assert!(
        leaked.is_ok(),
        "4_375_003 B must leak immediately under truncated pacing_bitrate=4_375_002 (rounding to 4_375_003 would hold it)"
    );
}

/// `rtx-lead` is startup-only (`MUTABLE_READY`, not `MUTABLE_PLAYING`): mutable before streaming,
/// refused (keeps value) once `Playing`, so queued repairs cannot strand behind media.
#[test]
fn rtx_lead_is_startup_only_and_refuses_live_change() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();

    let bwe = gst::ElementFactory::make("rtpgccbwe").build().unwrap();
    let pspec = bwe
        .find_property("rtx-lead")
        .expect("rtpgccbwe exposes rtx-lead");
    let flags = pspec.flags();
    assert!(
        flags.contains(gst::PARAM_FLAG_MUTABLE_READY),
        "rtx-lead must be MUTABLE_READY, got {flags:?}"
    );
    assert!(
        !flags.contains(gst::PARAM_FLAG_MUTABLE_PLAYING),
        "rtx-lead must not be MUTABLE_PLAYING, got {flags:?}"
    );

    // Before Playing (Null/Ready), rtx-lead can be changed freely.
    assert!(bwe.property::<bool>("rtx-lead"));
    bwe.set_property("rtx-lead", false);
    assert!(!bwe.property::<bool>("rtx-lead"));
    bwe.set_property("rtx-lead", true);
    assert!(bwe.property::<bool>("rtx-lead"));

    bwe.set_property("estimated-bitrate", 2_000_000u32);
    bwe.set_property("max-queue-ms", 200u32);
    let out = Arc::new(Mutex::new(Vec::<bool>::new()));
    let into = out.clone();
    let sink = gst::Pad::builder(gst::PadDirection::Sink)
        .chain_function(move |_, _, buffer| {
            // SAFETY: reads plain mini_object flags field.
            let raw_flags = unsafe { (*buffer.as_ptr()).mini_object.flags };
            let is_rtx = raw_flags & gstreamer_rtp::RTPBufferFlags::RETRANSMISSION.bits() != 0;
            into.lock().unwrap().push(is_rtx);
            Ok(gst::FlowSuccess::Ok)
        })
        .build();
    let src = gst::Pad::builder(gst::PadDirection::Src).build();
    src.link(&bwe.static_pad("sink").unwrap()).unwrap();
    bwe.static_pad("src").unwrap().link(&sink).unwrap();
    sink.set_active(true).unwrap();
    src.set_active(true).unwrap();
    bwe.set_state(gst::State::Playing).unwrap();
    let _bwe_guard = NullOnDrop(bwe.clone());
    src.push_event(gst::event::StreamStart::new("rtx-startup"));
    src.push_event(gst::event::Caps::new(&gst::Caps::new_empty_simple(
        "application/x-rtp",
    )));
    src.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
        gst::ClockTime,
    >::new()));
    std::thread::sleep(Duration::from_millis(50));

    // Attempt live toggle true -> false while Playing: must be refused and stay true.
    bwe.set_property("rtx-lead", false);
    assert!(
        bwe.property::<bool>("rtx-lead"),
        "rtx-lead change true -> false while Playing must be refused"
    );

    // Queue 25 media packets followed by 1 RTX packet; RTX must still lead queued media.
    for _ in 0..25 {
        src.push(gst::Buffer::with_size(1100).unwrap()).unwrap();
    }
    let mut rtx_buf = gst::Buffer::with_size(1100).unwrap();
    rtx_buf
        .get_mut()
        .unwrap()
        .set_flags(gst::BufferFlags::from_bits_retain(
            gstreamer_rtp::RTPBufferFlags::RETRANSMISSION.bits(),
        ));
    src.push(rtx_buf).unwrap();
    std::thread::sleep(Duration::from_millis(200));

    bwe.set_state(gst::State::Null).unwrap();
    src.set_active(false).unwrap();
    sink.set_active(false).unwrap();

    let order = std::mem::take(&mut *out.lock().unwrap());
    let rtx_pos = order
        .iter()
        .position(|&is_rtx| is_rtx)
        .expect("RTX buffer must leave");
    assert!(
        rtx_pos < order.len() - 1,
        "after refused live toggle, RTX must still lead queued media (left at {rtx_pos} of {})",
        order.len()
    );

    // Opposite direction: set false before Playing, then attempt false -> true while Playing.
    let bwe2 = gst::ElementFactory::make("rtpgccbwe").build().unwrap();
    bwe2.set_property("rtx-lead", false);
    assert!(!bwe2.property::<bool>("rtx-lead"));
    bwe2.set_state(gst::State::Playing).unwrap();
    let _bwe2_guard = NullOnDrop(bwe2.clone());
    bwe2.set_property("rtx-lead", true);
    assert!(
        !bwe2.property::<bool>("rtx-lead"),
        "rtx-lead change false -> true while Playing must be refused"
    );
    bwe2.set_state(gst::State::Null).unwrap();
}

/// `rtx-lead=false` disables the separate RTX FIFO: flagged retransmissions enter the shared
/// media queue and leave strictly after earlier queued media (arrival order).
#[test]
fn rtx_lead_false_queues_repairs_behind_media_in_arrival_order() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();

    const MEDIA_COUNT: usize = 25;
    const TOTAL_COUNT: usize = MEDIA_COUNT + 1;

    let bwe = gst::ElementFactory::make("rtpgccbwe").build().unwrap();
    // Configure at NULL before Playing (`rtx-lead` is startup-only).
    bwe.set_property("rtx-lead", false);
    assert!(!bwe.property::<bool>("rtx-lead"));
    bwe.set_property("estimated-bitrate", 2_000_000u32);
    bwe.set_property("max-queue-ms", 200u32);

    let (tx, rx) = std::sync::mpsc::channel::<(u64, bool)>();
    let sink = gst::Pad::builder(gst::PadDirection::Sink)
        .chain_function(move |_, _, buffer| {
            // SAFETY: reads plain mini_object flags field (`flags()` truncates RTP bits).
            let raw_flags = unsafe { (*buffer.as_ptr()).mini_object.flags };
            let is_rtx = raw_flags & gstreamer_rtp::RTPBufferFlags::RETRANSMISSION.bits() != 0;
            let _ = tx.send((buffer.offset(), is_rtx));
            Ok(gst::FlowSuccess::Ok)
        })
        .build();
    let src = gst::Pad::builder(gst::PadDirection::Src).build();
    src.link(&bwe.static_pad("sink").unwrap()).unwrap();
    bwe.static_pad("src").unwrap().link(&sink).unwrap();
    sink.set_active(true).unwrap();
    src.set_active(true).unwrap();
    bwe.set_state(gst::State::Playing).unwrap();
    let _bwe_guard = NullOnDrop(bwe.clone());
    src.push_event(gst::event::StreamStart::new("rtx-lead-false"));
    src.push_event(gst::event::Caps::new(&gst::Caps::new_empty_simple(
        "application/x-rtp",
    )));
    src.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
        gst::ClockTime,
    >::new()));
    std::thread::sleep(Duration::from_millis(50));

    for i in 0..MEDIA_COUNT {
        let mut buffer = gst::Buffer::with_size(1100).unwrap();
        buffer.get_mut().unwrap().set_offset(i as u64);
        src.push(buffer).unwrap();
    }
    let mut rtx_buf = gst::Buffer::with_size(1100).unwrap();
    {
        let buf = rtx_buf.get_mut().unwrap();
        buf.set_offset(MEDIA_COUNT as u64);
        buf.set_flags(gst::BufferFlags::from_bits_retain(
            gstreamer_rtp::RTPBufferFlags::RETRANSMISSION.bits(),
        ));
    }
    src.push(rtx_buf).unwrap();

    let mut order = Vec::with_capacity(TOTAL_COUNT);
    let deadline = Instant::now() + Duration::from_secs(2);
    while order.len() < TOTAL_COUNT {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(pkt) => order.push(pkt),
            Err(_) => break,
        }
    }

    bwe.set_state(gst::State::Null).unwrap();
    src.set_active(false).unwrap();
    sink.set_active(false).unwrap();

    assert_eq!(
        order.len(),
        TOTAL_COUNT,
        "expected {TOTAL_COUNT} packets out, got {}",
        order.len()
    );
    let rtx_pos = order
        .iter()
        .position(|&(_, is_rtx)| is_rtx)
        .expect("flagged repair must leave");
    assert_eq!(
        rtx_pos, MEDIA_COUNT,
        "with rtx-lead=false, repair must leave after all {MEDIA_COUNT} media packets (left at {rtx_pos} of {TOTAL_COUNT})"
    );
    let offsets: Vec<u64> = order.iter().map(|&(off, _)| off).collect();
    let expected: Vec<u64> = (0..TOTAL_COUNT as u64).collect();
    assert_eq!(
        offsets, expected,
        "with rtx-lead=false, packets must leave in arrival order"
    );
}
