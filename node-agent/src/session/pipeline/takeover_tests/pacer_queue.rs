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
//! 6. Repair j of a burst leaves within two ticks plus 2j packet times (half the rate while
//!    media waits), down to 1000 and 500 kbps, where a tick's budget is under one packet.
//! 7. Zero-tick carry (#1752): after an idle gap, a burst under the 30 ms leak still leaves
//!    packets queued after its first tick (the 1-tick carry cap holds), and every following
//!    tick whose predecessor exhausted its budget sends at most one tick's elapsed budget
//!    (no carried allowance).
//!
//! All but (1) require `deploy/patches/rtp/rtpgccbwe-pacer-headroom.patch`.

use std::ops::Range;

use glib::translate::UnsafeFrom;
use gstreamer_rtp::rtp_buffer::RTPBufferExt;

use super::*;
use crate::session::pipeline::{abr_glue, codec_chain::payloader_mtu};

const KBPS: u32 = 8000;
const TICK_MS: f64 = 5.0;
/// At least two ticks (not a single-tick dump), under three (one tick of credit carried).
const PACED: Range<f64> = 3.0..1.5 * TICK_MS;
/// Two ticks. On the unpatched queue order a retransmission waits ~30 ms (#1755).
const RTX_LIMIT_MS: f64 = 2.0 * TICK_MS;
/// How late the 5 ms clock wait may wake on a loaded machine and still pass.
const TIMER_SLACK_MS: f64 = 0.5;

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
    max_bitrate: u32,
    estimate_bps: u32,
    encoder_bps: u32,
    reported_gcc_kbps: f64,
}

fn percentile(sorted: &[f64], p: usize) -> f64 {
    sorted[(sorted.len() - 1) * p / 100]
}

impl Run<'_> {
    fn judge(&self) -> Result<(), String> {
        let arm = self.arm;
        let frames = self.entered.len();
        let (packets_in, packets_out) = (
            self.packets_in.iter().sum::<usize>(),
            self.out.iter().map(Vec::len).sum::<usize>(),
        );
        let moved = format!(
            "{}: {frames} frames, {packets_in} packets in, {packets_out} out",
            arm.name
        );
        if frames < arm.first + 60
            || self
                .out
                .iter()
                .map(Vec::len)
                .ne(self.packets_in.iter().copied())
        {
            return Err(format!("{moved}: the run moved too little"));
        }
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let last = |i: usize| self.out[i].last().unwrap().0;
        let first_out = |i: usize| self.out[i][0];
        let sort = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v
        };
        let held = sort(
            (arm.first..frames)
                .map(|i| ms(last(i) - self.entered[i]))
                .collect(),
        );
        let spans = sort(
            (arm.first..frames)
                .map(|i| ms(last(i) - first_out(i).0))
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
        let mut followed: Vec<usize> = arm.rtx_after.clone();
        followed.dedup();
        followed.retain(|f| *f >= arm.first);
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
        // rtpgccbwe paces at 1.25x and leaks whatever its queue holds past 30 ms.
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
        for (n, (left, _, _, rtx)) in seq.iter().enumerate() {
            let media_waiting = seq[n..]
                .iter()
                .any(|(_, queued, _, rtx)| !rtx && queued <= left);
            if *rtx && media_waiting {
                run_at[n] = 1 + n.checked_sub(1).map_or(0, |m| run_at[m]);
            }
            if arm.burst.is_some() {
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
        let interval_ms = 1000.0 / arm.fps as f64;
        eprintln!(
            "pacer-queue arm={} held_p50={held_p50:.2} held_p95={held_p95:.2} \
             span_p50={span_p50:.2} rtx_p95={rtx_p95:.2?} media_start={media_start:.2?} \
             burst_rate={burst_rate:.2?} rtx_runs={runs:?} queue_ms={queue_ms:.1} \
             rtx_worst={worst_rtx:.1?} rtx_4th={fourth:.1?} max_bps={} est_bps={} enc_bps={} \
             reported_gcc_kbps={:.1}",
            arm.name, self.max_bitrate, self.estimate_bps, self.encoder_bps, self.reported_gcc_kbps,
        );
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
            if queue_ms >= 30.0 {
                return Err(format!(
                    "{moved}: the queue reached {queue_ms:.1} ms, past the 30 ms leak"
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

fn run(arm: &Arm) -> Run<'_> {
    let mut cfg = host_cfg(false);
    cfg.stream.bitrate_kbps = KBPS;
    cfg.stream.fps = arm.fps as i32;
    let payload = payloader_mtu(crate::session::DEFAULT_RTP_MTU) as usize - 12;
    let frames = &arm.frames;
    let mut sizes: Vec<Vec<usize>> = frames
        .iter()
        .map(|(_, bytes)| {
            (0..bytes.div_ceil(payload))
                .map(|p| 12 + payload.min(bytes - p * payload))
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
    abr_glue::enable_abr(
        &webrtc,
        &encoder,
        &cfg,
        metrics.clone(),
        trace,
        "pacer".into(),
        None,
    );
    let bwe = webrtc
        .emit_by_name::<Option<gst::Element>>(
            "request-aux-sender",
            &[&None::<gstreamer_webrtc::WebRTCDTLSTransport>],
        )
        .expect("enable_abr hands webrtcbin an rtpgccbwe");
    if arm.est_kbps != KBPS {
        bwe.set_property("estimated-bitrate", arm.est_kbps * 1000);
    }

    let out = Arc::new(Mutex::new((vec![Vec::new(); packets_in.len()], 0usize)));
    let into = out.clone();
    let epoch = Instant::now();
    let feedback = arm.feedback;
    let pending = Mutex::new((0u32, Vec::<gst::Structure>::new(), epoch));
    let sink = gst::Pad::builder(gst::PadDirection::Sink)
        .chain_function(move |pad, _, buffer| {
            let now = Instant::now();
            let mut sent = into.lock().unwrap();
            let (out, n) = &mut *sent;
            out[buffer.offset() as usize].push((now, *n));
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
    src.push_event(gst::event::StreamStart::new("pacer"));
    src.push_event(gst::event::Caps::new(&gst::Caps::new_empty_simple(
        "application/x-rtp",
    )));
    src.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
        gst::ClockTime,
    >::new()));

    // Idle period before media begins: on unpatched rtpgccbwe this hoards ~5 Mbit of
    // positive budget_offset and disables pacing (~0.02 ms span) for every frame below.
    std::thread::sleep(Duration::from_millis(500));

    let start = Instant::now();
    let mut entered = Vec::new();
    let mut rtx_entered = Vec::new();
    let mut queued = Vec::new();
    let mut rtx_queued = Vec::new();
    let mut rtx_after = arm.rtx_after.iter().peekable();
    for (i, (at, _)) in frames.iter().enumerate() {
        std::thread::sleep((start + *at).saturating_duration_since(Instant::now()));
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
    Run {
        arm,
        packets_in,
        out,
        sizes,
        queued,
        entered,
        rtx_entered,
        max_bitrate,
        estimate_bps,
        encoder_bps,
        reported_gcc_kbps,
    }
}

#[test]
fn pacer_drains_within_frame_interval_and_keeps_pacing_active() {
    if !live_webrtc_available() {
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
    // A NACK naming 10 packets (a burst loss) at 8000 kbps, from a busy pacer: frames of over
    // two ticks, and a 2.5x frame before each burst still queued when it comes.
    let big =
        |(i, (at, bytes)): (usize, Frame)| (at, if i % 30 == 14 { bytes * 5 / 2 } else { bytes });
    arms.push(Arm {
        held: false,
        span_ms: PACED.start..f64::INFINITY,
        rtx_after: (15..300).step_by(30).flat_map(|f| [f; 10]).collect(),
        burst: Some(Burst {
            max_run: 3,
            media_start_ms: 1.5 * TICK_MS,
        }),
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
    });
    // The same at 3000 kbps, where a tick's budget is two packets: a per-tick allowance
    // with whole-packet overshoot gives each tick to repairs while media waits. Three frames
    // over the pacing rate build a backlog; a one-packet frame and five repairs then keep the
    // queue under the 30 ms leak.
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
    // second; at 500 kbps the 30 ms leak is two packets, so each burst leaks.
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
    let errors: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = arms.iter().map(|arm| s.spawn(move || run(arm))).collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().unwrap().judge().err())
            .collect()
    });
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
    rtx.set_state(gst::State::Playing).unwrap();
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

/// #1752 zero-tick carry: after an idle gap, a burst strictly below the 30 ms leak still leaves
/// queued packets after its first tick (proving the 1-tick carry cap held), and every subsequent
/// tick whose predecessor exhausted its budget sends no more than one tick's elapsed budget
/// (no carried allowance). Removing the carry cap dumps each burst in a single tick.
#[test]
fn pacer_carries_zero_allowance_after_exhausted_tick() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();

    // 8000 kbps estimate -> 10000 kbps (1.25x) pacing rate:
    // 1 tick (5 ms) = 50 kbit; 30 ms leak = 300 kbit.
    // A 30-packet burst of 1000 B (240 kbit = 24 ms) stays safely below the 30 ms leak while
    // spanning ~4 ticks with the 1-tick carry cap: ~13 packets on tick 0 (1 elapsed + 1 carry),
    // leaving ~17 packets to drain across zero-carry ticks (~6, ~6, ~5 packets).
    const PKT_BYTES: usize = 1000;
    const BURST_PACKETS: usize = 30;
    const TRIALS: usize = 5;
    const IDLE_MS: u64 = 120;
    let pacing_kbps = KBPS as f64 * 1.25;

    let bwe = gst::ElementFactory::make("rtpgccbwe").build().unwrap();
    bwe.set_property("estimated-bitrate", KBPS * 1000);

    let out = Arc::new(Mutex::new(Vec::<(Instant, usize, usize)>::new()));
    let into = out.clone();
    let sink = gst::Pad::builder(gst::PadDirection::Sink)
        .chain_function(move |_, _, buffer| {
            into.lock()
                .unwrap()
                .push((Instant::now(), buffer.size(), buffer.offset() as usize));
            Ok(gst::FlowSuccess::Ok)
        })
        .build();
    let src = gst::Pad::builder(gst::PadDirection::Src).build();
    src.link(&bwe.static_pad("sink").unwrap()).unwrap();
    bwe.static_pad("src").unwrap().link(&sink).unwrap();
    sink.set_active(true).unwrap();
    src.set_active(true).unwrap();
    bwe.set_state(gst::State::Playing).unwrap();
    src.push_event(gst::event::StreamStart::new("zero-carry"));
    src.push_event(gst::event::Caps::new(&gst::Caps::new_empty_simple(
        "application/x-rtp",
    )));
    src.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
        gst::ClockTime,
    >::new()));

    let mut pushed_at = Vec::with_capacity(TRIALS);
    for trial in 0..TRIALS {
        // Idle long enough (~20+ ticks) that removing the carry cap hoards multi-burst credit.
        std::thread::sleep(Duration::from_millis(IDLE_MS));
        for _ in 0..BURST_PACKETS {
            let mut buffer = gst::Buffer::with_size(PKT_BYTES).unwrap();
            buffer.get_mut().unwrap().set_offset(trial as u64);
            src.push(buffer).unwrap();
        }
        pushed_at.push(Instant::now());
        // Wait for the ~24 ms burst to drain before the next idle gap begins.
        std::thread::sleep(Duration::from_millis(80));
    }
    bwe.set_state(gst::State::Null).unwrap();
    src.set_active(false).unwrap();
    sink.set_active(false).unwrap();

    let out = std::mem::take(&mut *out.lock().unwrap());
    assert_eq!(
        out.len(),
        TRIALS * BURST_PACKETS,
        "expected {} packets out, got {}",
        TRIALS * BURST_PACKETS,
        out.len()
    );

    struct Tick {
        first_at: Instant,
        last_at: Instant,
        bits: usize,
        last_pkt_bits: usize,
    }

    let mut first_ticks_ms = Vec::new();
    let mut zero_carry_ticks = 0usize;
    let mut budget_limited_zero_carry = 0usize;
    let mut max_zero_carry_excess_ms = f64::NEG_INFINITY;

    for (trial, &push_done) in pushed_at.iter().enumerate() {
        // Packets from one create_buffer_list() leave microseconds apart; consecutive ticks are
        // scheduled 5 ms apart (BURST_TIME), so a 2 ms gap cleanly separates ticks.
        let mut ticks: Vec<Tick> = Vec::new();
        for &(at, size, _) in out.iter().filter(|&&(_, _, t)| t == trial) {
            let bits = size * 8;
            match ticks.last_mut() {
                Some(tick)
                    if at.saturating_duration_since(tick.last_at) < Duration::from_millis(2) =>
                {
                    tick.last_at = at;
                    tick.bits += bits;
                    tick.last_pkt_bits = bits;
                }
                _ => ticks.push(Tick {
                    first_at: at,
                    last_at: at,
                    bits,
                    last_pkt_bits: bits,
                }),
            }
        }
        assert!(
            !ticks.is_empty(),
            "trial {trial}: expected at least one pacing tick"
        );
        if ticks[0].first_at > push_done {
            first_ticks_ms.push((ticks[0].bits - ticks[0].last_pkt_bits) as f64 / pacing_kbps);
        }
        // Any tick k whose predecessor ran after `push_done` could not have emptied the queue
        // (tick k still carries packets from the same burst) and could not have leaked (the whole
        // burst is 24 ms < 30 ms). Therefore ticks[k - 1] exhausted its entire budget and carried
        // zero positive allowance into ticks[k].
        for k in 1..ticks.len() {
            if ticks[k - 1].first_at <= push_done {
                continue;
            }
            zero_carry_ticks += 1;
            if k + 1 < ticks.len() {
                budget_limited_zero_carry += 1;
            }
            let elapsed_ms = ticks[k]
                .first_at
                .saturating_duration_since(ticks[k - 1].first_at)
                .as_secs_f64()
                * 1000.0;
            // rtpgccbwe pops while `budget > 0`, so the bits sent before the final packet must
            // stay within this tick's elapsed budget alone (no carried positive allowance).
            let sent_before_last_ms = (ticks[k].bits - ticks[k].last_pkt_bits) as f64 / pacing_kbps;
            let allowed_ms = elapsed_ms + TIMER_SLACK_MS;
            max_zero_carry_excess_ms =
                max_zero_carry_excess_ms.max(sent_before_last_ms - elapsed_ms);
            assert!(
                sent_before_last_ms <= allowed_ms,
                "trial {trial} tick {k}: sent {sent_before_last_ms:.2} ms of budget before its \
                 last packet after {elapsed_ms:.2} ms elapsed (limit {allowed_ms:.2} ms; \
                 carried allowance past an exhausted tick)"
            );
        }
    }

    first_ticks_ms.sort_by(f64::total_cmp);
    let first_tick_p50 = (!first_ticks_ms.is_empty()).then(|| percentile(&first_ticks_ms, 50));
    eprintln!(
        "pacer-zero-carry trials={TRIALS} zero_carry_ticks={zero_carry_ticks} \
         budget_limited={budget_limited_zero_carry} max_excess_ms={max_zero_carry_excess_ms:.2} \
         first_tick_p50_ms={first_tick_p50:.2?}"
    );
    assert!(
        budget_limited_zero_carry >= TRIALS,
        "expected at least {TRIALS} budget-limited zero-carry ticks across {TRIALS} bursts, \
         got {budget_limited_zero_carry} (total zero-carry ticks: {zero_carry_ticks}; \
         carry cap missing or too large)"
    );
    let first_p50 = first_tick_p50.expect("expected at least one unstraddled post-idle tick");
    let first_limit_ms = 2.0 * TICK_MS + TIMER_SLACK_MS;
    assert!(
        first_p50 <= first_limit_ms,
        "post-idle first tick sent {first_p50:.2} ms of budget before its last packet (median), \
         over {first_limit_ms:.2} ms (carry cap exceeded 1 tick)"
    );
}
