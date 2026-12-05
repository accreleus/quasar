//! #1715 pacer regression test: runs real frames through the `rtpgccbwe` element that
//! `enable_abr` hands `webrtcbin` and checks all three invariants together:
//! 1. No BWE ceiling dead zone: `max-bitrate` stays strictly at `ceiling_bps` (8000 kbps),
//!    and encoder bitrate / reported `gcc_estimate_kbps` never exceed `ceiling_kbps`.
//! 2. No standing queue (`held_p50 <= 16.67 ms`) across 0–15% CBR+RTP overshoot both at
//!    the session ceiling (8000 kbps) and below it under congestion (4000 kbps).
//! 3. Pacing stays genuinely active (`span_p50 >= 3.0 ms`, >= 2 ticks, not ~0.02 ms
//!    single-tick dumps) even after an idle period before streaming starts.
//!
//! Both (2) and (3) require `deploy/patches/rtp/rtpgccbwe-pacer-headroom.patch`.

use glib::translate::UnsafeFrom;

use super::*;
use crate::session::pipeline::{abr_glue, codec_chain::payloader_mtu};

const KBPS: u32 = 8000;
const LIMIT_MS: f64 = 1000.0 / 60.0;
const MIN_PACED_SPAN_MS: f64 = 3.0;

type Frame = (Duration, usize);

struct Run {
    name: String,
    packets_in: Vec<usize>,
    out: Vec<Vec<Instant>>,
    entered: Vec<Instant>,
    first: usize,
    max_bitrate: u32,
    est_kbps: u32,
    estimate_bps: u32,
    encoder_bps: u32,
    reported_gcc_kbps: f64,
}

fn percentile(sorted: &[f64], p: usize) -> f64 {
    sorted[(sorted.len() - 1) * p / 100]
}

impl Run {
    fn judge(&self) -> Result<(), String> {
        let frames = self.entered.len();
        let (packets_in, packets_out) = (
            self.packets_in.iter().sum::<usize>(),
            self.out.iter().map(Vec::len).sum::<usize>(),
        );
        let moved = format!(
            "{}: {frames} frames, {packets_in} packets in, {packets_out} out",
            self.name
        );
        if frames < self.first + 60
            || self
                .out
                .iter()
                .map(Vec::len)
                .ne(self.packets_in.iter().copied())
        {
            return Err(format!("{moved}: the run moved too little"));
        }
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let last = |i: usize| *self.out[i].last().unwrap();
        let sort = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v
        };
        let held = sort(
            (self.first..frames)
                .map(|i| ms(last(i) - self.entered[i]))
                .collect(),
        );
        let spans = sort(
            (self.first..frames)
                .map(|i| ms(last(i) - self.out[i][0]))
                .collect(),
        );
        let held_p50 = percentile(&held, 50);
        let span_p50 = percentile(&spans, 50);
        eprintln!(
            "pacer-queue arm={} held_p50={held_p50:.2} held_p95={:.2} span_p50={span_p50:.2} \
             max_bps={} est_bps={} enc_bps={} reported_gcc_kbps={:.1}",
            self.name,
            percentile(&held, 95),
            self.max_bitrate,
            self.estimate_bps,
            self.encoder_bps,
            self.reported_gcc_kbps,
        );
        if self.max_bitrate != KBPS * 1000 {
            return Err(format!(
                "{moved}: max-bitrate {} != ceiling {} (BWE ceiling dead zone)",
                self.max_bitrate,
                KBPS * 1000
            ));
        }
        // An estimate that climbed above the arm's rate would let the unpatched 1.0x element pass.
        if self.estimate_bps > self.est_kbps * 1000 {
            return Err(format!(
                "{moved}: estimate {} rose above the arm's {} kbps",
                self.estimate_bps, self.est_kbps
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
        if held_p50 > LIMIT_MS {
            return Err(format!(
                "{moved}: median frame stays {held_p50:.1} ms in pacer, over {LIMIT_MS:.1} ms"
            ));
        }
        if span_p50 < MIN_PACED_SPAN_MS {
            return Err(format!(
                "{moved}: median frame span {span_p50:.2} ms < {MIN_PACED_SPAN_MS:.1} ms (pacer bypassed)"
            ));
        }
        Ok(())
    }
}

fn steady(kbps: u32, frames: u32) -> Vec<Frame> {
    let bytes = kbps as usize * 1000 / 8 / 60;
    (0..frames)
        .map(|i| (Duration::from_secs(1) * i / 60, bytes))
        .collect()
}

fn run(name: &str, est_kbps: u32, feedback: bool, frames: &[Frame], first: usize) -> Run {
    let mut cfg = host_cfg(false);
    cfg.stream.bitrate_kbps = KBPS;
    cfg.stream.fps = 60;
    let payload = payloader_mtu(crate::session::DEFAULT_RTP_MTU) as usize - 12;
    let packets_in: Vec<usize> = frames
        .iter()
        .map(|(_, bytes)| bytes.div_ceil(payload))
        .collect();

    let webrtc = gst::ElementFactory::make("webrtcbin").build().unwrap();
    let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
    encoder.set_property("bitrate", est_kbps * 1000);
    let metrics = Arc::new(SessionMetrics::new("smooth", 60));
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
    if est_kbps != KBPS {
        bwe.set_property("estimated-bitrate", est_kbps * 1000);
    }

    let out = Arc::new(Mutex::new(vec![Vec::new(); frames.len()]));
    let into = out.clone();
    let epoch = Instant::now();
    let pending = Mutex::new((0u32, Vec::<gst::Structure>::new(), epoch));
    let sink = gst::Pad::builder(gst::PadDirection::Sink)
        .chain_function(move |pad, _, buffer| {
            let now = Instant::now();
            into.lock().unwrap()[buffer.offset() as usize].push(now);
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
            if feedback && now - *reported >= Duration::from_millis(50) {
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
    for (i, (at, bytes)) in frames.iter().enumerate() {
        std::thread::sleep((start + *at).saturating_duration_since(Instant::now()));
        entered.push(Instant::now());
        for packet in 0..packets_in[i] {
            let mut buffer =
                gst::Buffer::with_size(12 + payload.min(bytes - packet * payload)).unwrap();
            buffer.get_mut().unwrap().set_offset(i as u64);
            src.push(buffer).unwrap();
        }
    }
    std::thread::sleep(Duration::from_millis(200));
    let max_bitrate = bwe.property::<u32>("max-bitrate");
    let estimate_bps = bwe.property::<u32>("estimated-bitrate");
    let encoder_bps = encoder.property::<u32>("bitrate");
    let reported_gcc_kbps = metrics.gcc_estimate_kbps();
    bwe.set_state(gst::State::Null).unwrap();
    src.set_active(false).unwrap();
    sink.set_active(false).unwrap();
    metrics.clear_hooks();
    let out = std::mem::take(&mut *out.lock().unwrap());
    Run {
        name: name.into(),
        packets_in,
        out,
        entered,
        first,
        max_bitrate,
        est_kbps,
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
    let mut arms: Vec<_> = [0, 7, 10, 15]
        .into_iter()
        .map(|over| {
            (
                format!("overshoot-{over}"),
                KBPS,
                true,
                steady(KBPS * (100 + over) / 100, 300),
                120,
            )
        })
        .collect();
    // Congested setpoint (4000 kbps) with +10% CBR+RTP overhead: verifies 1.25x pacer
    // headroom works below the session ceiling too, not only at max-bitrate. No TWCC
    // feedback: lossless feedback would let GCC ramp the estimate past 4400 kbps.
    arms.push((
        "congested-4000-overshoot-10".into(),
        4000,
        false,
        steady(4400, 300),
        120,
    ));
    let errors: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = arms
            .iter()
            .map(|(name, est_kbps, feedback, frames, first)| {
                s.spawn(move || run(name, *est_kbps, *feedback, frames, *first))
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().unwrap().judge().err())
            .collect()
    });
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}
