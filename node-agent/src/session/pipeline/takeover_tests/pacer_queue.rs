//! How long `rtpgccbwe` holds a frame when the encoder sends more than the session's bitrate.
//! The real element with the seed and bounds `enable_abr` gives it, fed frames without an
//! encoder or a network, on the real clock: its pacer reads `Instant` directly, so a
//! `GstTestClock` cannot drive it.

use glib::translate::UnsafeFrom;

use super::*;
use crate::session::pipeline::{abr_glue, codec_chain::payloader_mtu};

const KBPS: u32 = 8000;

/// The requirement: a frame has left the pacer before the next one enters it. A frame held
/// longer than the frame interval delays the one behind it, and if that is the typical frame
/// the queue never empties. So the limit is one frame interval at 60 fps, and it is held
/// against the median: a keyframe larger than one interval's bits may be spread over several
/// and is no standing queue, and one stalled CI thread must not decide the verdict.
const LIMIT_MS: f64 = 1000.0 / 60.0;

/// One frame the encoder hands over: when (from the start of the run) and how many bytes.
type Frame = (Duration, usize);

struct Run {
    name: String,
    /// Packets that went in and, per frame, the packets that came out and when.
    packets_in: Vec<usize>,
    out: Vec<Vec<Instant>>,
    entered: Vec<Instant>,
    /// Frames before this one are warm-up: the pacer saves up unused budget without limit,
    /// so it starts with what it saved between being built and the first frame.
    first: usize,
    estimate_kbps: u32,
}

fn percentile(sorted: &[f64], p: usize) -> f64 {
    sorted[(sorted.len() - 1) * p / 100]
}

impl Run {
    /// Prints the arm's figures; `Err` when it moved nothing, lost a packet, or queued.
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
        // 60 frames measured, and every packet of every frame through the pacer.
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
        let held: Vec<f64> = (self.first..frames)
            .map(|i| ms(last(i) - self.entered[i]))
            .collect();
        let sort = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v
        };
        let half = |h: &[f64]| percentile(&sort(h.to_vec()), 50);
        let (early, late) = held.split_at(held.len() / 2);
        let (early, late) = (half(early), half(late));
        let held = sort(held);
        // The receiver's view: between one frame complete and the next, and inside one frame.
        let gaps = sort(
            (self.first..frames)
                .map(|i| ms(last(i) - last(i - 1)))
                .collect(),
        );
        let spans = sort(
            (self.first..frames)
                .map(|i| ms(last(i) - self.out[i][0]))
                .collect(),
        );
        let mean = gaps.iter().sum::<f64>() / gaps.len() as f64;
        let sd = (gaps.iter().map(|g| (g - mean).powi(2)).sum::<f64>() / gaps.len() as f64).sqrt();
        let p50 = percentile(&held, 50);
        eprintln!(
            "pacer-queue arm={} held_p50={p50:.2} held_p95={:.2} held_max={:.2} early_p50={early:.2} \
             late_p50={late:.2} gap_sd={sd:.2} gap_p5={:.2} gap_p95={:.2} span_p50={:.2} \
             frames={} packets={packets_out} estimate_kbps={}",
            self.name,
            percentile(&held, 95),
            percentile(&held, 100),
            percentile(&gaps, 5),
            percentile(&gaps, 95),
            percentile(&spans, 50),
            held.len(),
            self.estimate_kbps,
        );
        if p50 > LIMIT_MS {
            return Err(format!(
                "{moved}: the median frame stays {p50:.1} ms in the pacer, over the {LIMIT_MS:.1} ms frame interval"
            ));
        }
        Ok(())
    }
}

/// The frames of an encoder that sends `kbps` as equal frames at 60 fps.
fn steady(kbps: u32, frames: u32) -> Vec<Frame> {
    let bytes = kbps as usize * 1000 / 8 / 60;
    (0..frames)
        .map(|i| (Duration::from_secs(1) * i / 60, bytes))
        .collect()
}

/// Runs `frames` through the `rtpgccbwe` that `enable_abr` sets up for an 8000 kbit/s session.
/// `pacer_kbps` replaces its seed and cap (the planted arms only).
fn run(name: &str, frames: &[Frame], first: usize, pacer_kbps: Option<u32>) -> Run {
    let mut cfg = host_cfg(false);
    cfg.stream.bitrate_kbps = KBPS;
    cfg.stream.fps = 60;
    // 12 bytes are the RTP header; the send path's header extensions are left out.
    let payload = payloader_mtu(crate::session::DEFAULT_RTP_MTU) as usize - 12;
    let packets_in: Vec<usize> = frames
        .iter()
        .map(|(_, bytes)| bytes.div_ceil(payload))
        .collect();

    // `enable_abr` as production calls it, up to the point where `webrtcbin` asks for the element.
    let webrtc = gst::ElementFactory::make("webrtcbin").build().unwrap();
    let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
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
    if let Some(kbps) = pacer_kbps {
        bwe.set_property("max-bitrate", kbps * 1000);
        bwe.set_property("estimated-bitrate", kbps * 1000);
    }

    let out = Arc::new(Mutex::new(vec![Vec::new(); frames.len()]));
    let into = out.clone();
    // What a clean link's TWCC feedback reports, every 50 ms: nothing lost, every packet 1 ms
    // after it left. Without it the element never applies `max-bitrate`.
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

    // Absolute times, so a late wake-up is caught up and the rate stays what the arm says.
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
    // The pacer holds at most 30 ms.
    std::thread::sleep(Duration::from_millis(500));
    let estimate_kbps = bwe.property::<u32>("estimated-bitrate") / 1000;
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
        estimate_kbps,
    }
}

/// The two traces of each version, each played twice: the first pass is the warm-up.
fn traces() -> Vec<(String, Vec<Frame>)> {
    let mut traces: Vec<(String, Vec<Frame>)> = Vec::new();
    for line in include_str!("../../../../../testdata/pacer/frames.csv").lines() {
        let [name, at, bytes] = line.split(',').collect::<Vec<_>>()[..] else {
            panic!("{line}");
        };
        if traces.last().is_none_or(|(n, _)| n != name) {
            traces.push((name.into(), Vec::new()));
        }
        let at = Duration::from_micros(at.parse().unwrap());
        traces
            .last_mut()
            .unwrap()
            .1
            .push((at, bytes.parse().unwrap()));
    }
    for (_, frames) in &mut traces {
        let again: Vec<Frame> = frames
            .iter()
            .map(|(at, b)| (*at + Duration::from_secs(10), *b))
            .collect();
        frames.extend(again);
    }
    traces
}

/// Every arm at once, each on its own element.
fn judge_all(arms: Vec<(String, Vec<Frame>, usize, Option<u32>)>) -> Vec<Result<(), String>> {
    std::thread::scope(|s| {
        let runs: Vec<_> = arms
            .iter()
            .map(|(name, frames, first, kbps)| s.spawn(move || run(name, frames, *first, *kbps)))
            .collect();
        runs.into_iter()
            .map(|r| r.join().unwrap().judge())
            .collect()
    })
}

#[test]
fn a_frame_leaves_the_pacer_before_the_next_one_enters() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut arms: Vec<_> = [0, 7, 10, 15]
        .into_iter()
        .map(|over| {
            (
                format!("overshoot-{over}"),
                steady(KBPS * (100 + over) / 100, 1200),
                600,
                None,
            )
        })
        .collect();
    let traces = traces();
    assert_eq!(traces.len(), 4);
    for (name, frames) in traces {
        assert_eq!(frames.len(), 1200, "{name}");
        arms.push((format!("replay-{name}"), frames, 600, None));
    }
    let queued: Vec<String> = judge_all(arms)
        .into_iter()
        .filter_map(Result::err)
        .collect();
    assert!(queued.is_empty(), "{}", queued.join("\n"));
}

/// The judgement itself: a pacer slower than the source fails it, one far faster passes, and
/// a run that moved nothing is not a pass.
#[test]
fn the_pacer_judgement_fails_a_planted_queue_and_passes_an_empty_one() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let arm = |name: &str, frames, kbps| (name.to_string(), steady(KBPS, frames), 120, Some(kbps));
    let verdicts = judge_all(vec![
        arm("planted-queue", 300, KBPS * 9 / 10),
        arm("planted-empty", 300, KBPS * 8),
        arm("planted-nothing", 0, KBPS * 8),
    ]);
    let queue = verdicts[0].as_ref().unwrap_err();
    assert!(queue.contains("stays"), "{queue}");
    assert_eq!(verdicts[1], Ok(()));
    let nothing = verdicts[2].as_ref().unwrap_err();
    assert!(nothing.contains("moved too little"), "{nothing}");
}
