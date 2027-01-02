//! #535: the production encode pipeline and the runner's transport state against real
//! `webrtcbin` peers, in process.
//!
//! A peer here is what a browser page is to the host: its own ICE agent and DTLS and
//! SCTP associations. Signaling is carried by hand, the way the control-plane relay
//! carries it: host frames reach only the attached peer. What a browser adds (an SCTP
//! abort when the page goes) is `scripts/harness/run-takeover-peers.sh`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use gstreamer as gst;
use gstreamer::prelude::*;
use tokio::sync::mpsc;

use super::webrtc::{connect_ice_candidate, connect_state_logging, make_webrtcbin};
use super::{
    apply_remote_description, build_encode_pipeline, build_source_pipeline,
    resolve_effective_encoder, EncodePipeline, OutTx,
};
use crate::session::metrics::SessionMetrics;
use crate::session::owner::{Owner, PEER_REJOIN_GRACE};
use crate::session::runner::{DiagnosticEventTx, RelaySignal, SessionEvent, SessionTransports};
use crate::session::signaling::{
    IceCandidate, PcId, SignalMsg, TAKEOVER_ABANDONED, TAKEOVER_RATE_LIMITED, TRANSPORT_FAILED,
};
use crate::session::{Codec, EncoderChoice, SessionConfig, StreamParams};

/// A minimal answerer pipeline: a `webrtcbin` consuming incoming media into fakesinks.
/// Reaches ICE connected and receives the tracks and the DataChannel without a browser.
fn build_answerer_pipeline(out_tx: OutTx) -> anyhow::Result<(gst::Pipeline, gst::Element)> {
    let pipeline = gst::Pipeline::new();
    let webrtc = make_webrtcbin()?;
    pipeline.add(&webrtc)?;

    connect_ice_candidate(&webrtc, out_tx, PcId::Video);
    // A loopback test peer: no virtual input devices, no control-plane WS.
    connect_state_logging(&webrtc, None, None, None, None, String::new());

    // Consume incoming media so the transport negotiates and the pipeline doesn't stall on
    // an unlinked pad.
    let pipeline_weak = pipeline.downgrade();
    webrtc.connect_pad_added(move |_webrtc, pad| {
        if pad.direction() != gst::PadDirection::Src {
            return;
        }
        let Some(pipeline) = pipeline_weak.upgrade() else {
            return;
        };
        let sink = match gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()
        {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    token = "answerer-fakesink-build-failed",
                    "answerer: fakesink build failed: {e}"
                );
                return;
            }
        };
        if pipeline.add(&sink).is_err() {
            return;
        }
        let _ = sink.sync_state_with_parent();
        if let Some(sink_pad) = sink.static_pad("sink") {
            if let Err(e) = pad.link(&sink_pad) {
                tracing::warn!(
                    token = "answerer-pad-link-failed",
                    "answerer: failed to link incoming pad: {e:?}"
                );
            } else {
                tracing::info!("answerer: incoming media linked to fakesink");
            }
        }
    });

    // Proves the agent's DataChannel arrived in the offer.
    webrtc.connect("on-data-channel", false, |values| {
        if let Ok(dc) = values[1].get::<glib::Object>() {
            let label: String = dc.property("label");
            tracing::info!("answerer: received DataChannel '{label}'");
        }
        None
    });

    Ok((pipeline, webrtc))
}

/// The dev/runtime image has libnice, gst-interpipe and openh264; the devtools image
/// `make test-rust` runs in has no gst-interpipe, and a CI runner may lack more.
pub(crate) fn live_webrtc_available() -> bool {
    super::elements_or_skip(&[
        "interpipesink",
        "interpipesrc",
        "nicesrc",
        "openh264enc",
        "dtlsdec",
        "sctpenc",
    ])
}

fn host_cfg(mic: bool) -> SessionConfig {
    host_cfg_with(mic, false)
}

/// `fps_rung`: the scale stage also carries the frame-rate lever (`abr_ladder_fps`).
fn host_cfg_with(mic: bool, fps_rung: bool) -> SessionConfig {
    let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
    settings.encoder = EncoderChoice::Openh264;
    settings.ladder.fps_enabled = fps_rung;
    let stream = StreamParams {
        width: 320,
        height: 240,
        fps: 30,
        bitrate_kbps: 2000,
        h264_profile: "constrained-baseline".to_string(),
        codec: Codec::H264,
        abr_floor_kbps: 0,
        mic,
    };
    let mut cfg = SessionConfig::for_assignment_with(&settings, stream, None);
    cfg.use_test_src = true;
    cfg.use_test_audio = true;
    // No scheduled keyframe inside a test: one that shows up was asked for.
    cfg.gop = 3600;
    cfg
}

/// Each test stands up some forty GStreamer threads and binds UDP ports; one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

pub(crate) fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// The host half of a session: a test source feeding the production encode pipeline.
struct Host {
    source: gst::Pipeline,
    pipeline: gst::Pipeline,
    /// The runner's own transport state and inbound dispatch.
    transports: SessionTransports,
    /// PCs whose transport was replaced for a new peer, in order.
    replaced: Vec<PcId>,
    /// Every offer the host sent and every answer it was handed, in order.
    wire: Vec<(&'static str, PcId, String)>,
    /// The `offer_seq` of every offer the host sent, per PC.
    offer_seqs: [Vec<u64>; 2],
    /// Every `ice` message that left the host through [`pump_with`], per PC.
    ice: [Vec<IceCandidate>; 2],
    /// What the control plane stamps on a relayed envelope (amendment 111 R7).
    attachment: Option<String>,
    /// The control-plane connection the relayed messages arrive on.
    control_plane: Arc<()>,
    /// What the client's answers declare, echoing `offer_seq` (amendment 111 C1, C2).
    /// `None` is a client from before the amendment: neither field.
    accepts: Option<Vec<String>>,
    /// The longest the runner's inbound dispatch took over one message.
    slowest_inbound: Duration,
    /// Rewrites an answer before the host sees it.
    munge_answer: Option<fn(String) -> String>,
    sig_tx: OutTx,
    sig_rx: mpsc::UnboundedReceiver<SignalMsg>,
    /// Every `error` the host sent the client, in order.
    errors: Vec<SignalMsg>,
    bus: gst::Bus,
    /// Every error the encode bus posted, message and debug text joined.
    bus_errors: Vec<String>,
    encoder: gst::Element,
    cfg: SessionConfig,
    interpipesrc: gst::Element,
    lever: Arc<super::EncodeResolutionLever>,
    /// When the encoder emitted each keyframe.
    keyframes: Arc<Mutex<Vec<Instant>>>,
    /// RECONFIGURE events that reached the encoder from downstream.
    reconfigures: Arc<AtomicU64>,
    metrics: Arc<SessionMetrics>,
    /// What the session's WebRTC input channels hand the devices (`delivered`).
    input_state: Arc<crate::session::input::InputState>,
    _trace_rx: mpsc::Receiver<(String, crate::session::runner::TraceEvent)>,
}

impl Host {
    fn start(tag: &str) -> Host {
        Host::start_with(tag, false)
    }

    /// `mic`: the session was launched with the microphone granted, so the audio PC
    /// offers a second, recvonly m-line (decoded into a fakesink here: no sidecar).
    fn start_with(tag: &str, mic: bool) -> Host {
        Host::start_cfg(tag, host_cfg(mic))
    }

    fn start_cfg(tag: &str, mut cfg: SessionConfig) -> Host {
        crate::test_log::trace_to_stderr();
        let resolved = resolve_effective_encoder(&mut cfg).expect("resolve encoder");
        let sink = format!("takeover-{tag}-{}", std::process::id());
        let source = build_source_pipeline(&cfg, None, &sink).expect("source pipeline");
        let (sig_tx, sig_rx) = mpsc::unbounded_channel();
        let (trace_tx, trace_rx) = mpsc::channel(256);
        let trace = DiagnosticEventTx::new(
            trace_tx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );
        let metrics = Arc::new(SessionMetrics::new("smooth", cfg.stream.fps as u32));
        let input_state = Arc::new(crate::session::input::InputState::new());
        let enc = build_encode_pipeline::<SessionTransports>(
            &cfg,
            sig_tx.clone(),
            None,
            input_state.clone(),
            &sink,
            metrics.clone(),
            None,
            trace,
            format!("takeover-{tag}"),
            &resolved.factory,
            Arc::default(),
            false,
        )
        .expect("encode pipeline");

        // One clock and base time across source and encode, as `runner::run_blocking`.
        let clock = gst::SystemClock::obtain();
        let base = clock.time();
        for p in [&source, &enc.pipeline] {
            p.set_start_time(None::<gst::ClockTime>);
            p.use_clock(Some(&clock));
            p.set_base_time(base);
        }
        source
            .set_state(gst::State::Playing)
            .expect("source PLAYING");
        enc.pipeline
            .set_state(gst::State::Playing)
            .expect("encode PLAYING");
        let EncodePipeline {
            pipeline,
            transport: transports,
            interpipesrc,
            resolution_lever: lever,
        } = enc;
        transports.audio_pipeline.play();
        let bus = pipeline.bus().expect("encode bus");
        let encoder = pipeline
            .by_name(super::VIDEO_ENCODER_NAME)
            .expect("video encoder");
        let keyframes = Arc::new(Mutex::new(Vec::new()));
        let seen = keyframes.clone();
        encoder
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(buffer) = info.buffer() {
                    if !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT) {
                        seen.lock().unwrap().push(Instant::now());
                    }
                }
                gst::PadProbeReturn::Ok
            });
        let reconfigures = Arc::new(AtomicU64::new(0));
        let count = reconfigures.clone();
        encoder.static_pad("src").unwrap().add_probe(
            gst::PadProbeType::EVENT_UPSTREAM,
            move |_, info| {
                if info.event().map(|e| e.type_()) == Some(gst::EventType::Reconfigure) {
                    count.fetch_add(1, Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            },
        );
        Host {
            source,
            pipeline,
            transports,
            replaced: Vec::new(),
            wire: Vec::new(),
            ice: Default::default(),
            offer_seqs: Default::default(),
            attachment: None,
            control_plane: Arc::new(()),
            accepts: None,
            slowest_inbound: Duration::ZERO,
            munge_answer: None,
            sig_tx,
            sig_rx,
            errors: Vec::new(),
            bus,
            bus_errors: Vec::new(),
            encoder,
            cfg,
            interpipesrc,
            lever,
            keyframes,
            reconfigures,
            metrics,
            input_state,
            _trace_rx: trace_rx,
        }
    }

    fn inbound(&mut self, msg: SignalMsg) {
        let msg = match (msg, self.munge_answer) {
            (SignalMsg::Answer { sdp, pc, .. }, Some(munge)) => SignalMsg::answer(munge(sdp), pc),
            (msg, _) => msg,
        };
        if let SignalMsg::Answer { sdp, pc, .. } = &msg {
            self.wire
                .push(("answer", pc.unwrap_or_default(), sdp.clone()));
        }
        let started = Instant::now();
        let replaced = self
            .transports
            .inbound_from(
                msg,
                self.attachment.as_deref(),
                &Arc::downgrade(&self.control_plane),
                &self.sig_tx,
                None,
                None,
            )
            .expect("replace the video transport");
        self.slowest_inbound = self.slowest_inbound.max(started.elapsed());
        self.replaced.extend(replaced);
    }

    /// What a size or frame-rate step does to the chain: new caps at the scale stage and
    /// a RECONFIGURE from there up to the source. Forced where the rig's encode path has
    /// no stage.
    fn step_the_size(&self) {
        use super::ResolutionLever;
        if self.lever.set_rung(160, 120).is_err() {
            let sink = self.encoder.static_pad("sink").unwrap();
            sink.push_event(gst::event::Reconfigure::new());
        }
    }

    /// Swap the source as `runner::perform_swap` does: a second one comes up, the encoder
    /// is re-pointed at it, the first goes down. Whether the first stopped in time.
    fn swap_source(&mut self, tag: &str) -> bool {
        let sink = format!("takeover-{tag}-{}", std::process::id());
        let next = build_source_pipeline(&self.cfg, None, &sink).expect("second source");
        next.set_start_time(None::<gst::ClockTime>);
        next.use_clock(Some(&gst::SystemClock::obtain()));
        next.set_base_time(self.pipeline.base_time().expect("encode base time"));
        next.set_state(gst::State::Playing)
            .expect("second source PLAYING");
        self.interpipesrc.set_property("listen-to", sink.as_str());
        let old = std::mem::replace(&mut self.source, next);
        stops_within(&old, Duration::from_secs(2))
    }

    fn drain_bus(&mut self) {
        while let Some(m) = self.bus.pop() {
            if let gst::MessageView::Error(e) = m.view() {
                self.bus_errors
                    .push(format!("{} {:?}", e.error(), e.debug()));
            }
        }
    }
}

// A failed assertion must still take the pipelines to NULL: an interpipe pair dropped
// while PLAYING leaves a dangling listener that segfaults the next test.
impl Drop for Host {
    fn drop(&mut self) {
        // The runner's order (`runner::stop_source`).
        self.transports.video.release();
        let _ = self.source.set_state(gst::State::Null);
        let _ = self.pipeline.set_state(gst::State::Null);
        self.transports.audio_pipeline.finish();
    }
}

/// A data channel shared between the webrtcbin thread that announces it and the test
/// thread that sends on it.
struct Channel(glib::Object);
// SAFETY: GObject reference counting and signal emission are thread-safe; only the
// binding is conservative, because GstWebRTCDataChannel has no typed wrapper.
unsafe impl Send for Channel {}
unsafe impl Sync for Channel {}

/// One of a peer's two peer connections.
struct PeerPc {
    id: PcId,
    pipeline: gst::Pipeline,
    webrtc: gst::Element,
    tx: OutTx,
    rx: mpsc::UnboundedReceiver<SignalMsg>,
    /// RTP buffers that came out of webrtcbin, so past SRTP: media this peer can decode.
    rtp: Arc<AtomicU64>,
    channel: Arc<Mutex<Option<Channel>>>,
    pongs: Arc<AtomicU64>,
    /// The newest `pong` the host sent, as it came.
    last_pong: Arc<Mutex<String>>,
    /// Everything else the host said on the input channel.
    told: Arc<Mutex<Vec<String>>>,
    /// The H.264 NAL unit type the first RTP packet out of webrtcbin starts with.
    first_nal: Arc<Mutex<Option<u8>>>,
    /// The `a=fingerprint` value of this PC's own certificate, when it was given one.
    fingerprint: Option<String>,
}

/// The NAL unit type an H.264 RTP packet starts with, looking inside a STAP-A or FU-A.
fn first_nal_type(info: &gst::PadProbeInfo) -> Option<u8> {
    let buffer: &gst::BufferRef = match info.buffer() {
        Some(buffer) => buffer.as_ref(),
        None => info.buffer_list()?.get(0)?,
    };
    let rtp = gstreamer_rtp::RTPBuffer::from_buffer_readable(buffer).ok()?;
    let payload = rtp.payload().ok()?;
    Some(match payload.first()? & 0x1f {
        24 => payload.get(3)? & 0x1f,
        28 => payload.get(1)? & 0x1f,
        nal => nal,
    })
}

/// A certificate of a peer's own, as each browser has. Every `webrtcbin` in a process
/// otherwise presents the one certificate GStreamer generates, and the host checks an
/// answer's `a=fingerprint` against the certificate it is shown in DTLS, so a peer that
/// stands for another browser needs a real one.
struct Certificate {
    /// Certificate and key, PEM.
    pem: String,
    /// What an SDP says of it: `sha-256 AB:CD:…`.
    fingerprint: String,
}

impl Certificate {
    fn mint() -> Certificate {
        use sha2::Digest;
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["peer".to_string()]).expect("certificate");
        let digest: Vec<String> = sha2::Sha256::digest(cert.der())
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect();
        Certificate {
            pem: cert.pem() + &signing_key.serialize_pem(),
            fingerprint: format!("sha-256 {}", digest.join(":")),
        }
    }
}

impl PeerPc {
    fn new(id: PcId, certificate: Option<&Certificate>) -> PeerPc {
        let (tx, rx) = mpsc::unbounded_channel();
        let (pipeline, webrtc) = build_answerer_pipeline(tx.clone()).expect("answerer");
        // A certificate must be set while the DTLS elements are in NULL: `dtlsenc` takes
        // its connection on the way to READY, and set after that the peer advertises this
        // certificate and presents the process's one. webrtcbin builds a transport and
        // starts it in one call, so the only moment is as the element is added.
        if let Some(pem) = certificate.map(|c| c.pem.clone()) {
            webrtc
                .downcast_ref::<gst::Bin>()
                .expect("webrtcbin is a bin")
                .connect_deep_element_added(move |_, _, element| {
                    if element.factory().is_some_and(|f| f.name() == "dtlsdec") {
                        element.set_property("pem", &pem);
                    }
                });
        }
        let rtp = Arc::new(AtomicU64::new(0));
        let counter = rtp.clone();
        let first_nal = Arc::new(Mutex::new(None));
        let first = first_nal.clone();
        webrtc.connect_pad_added(move |_, pad| {
            if pad.direction() != gst::PadDirection::Src {
                return;
            }
            let (counter, first) = (counter.clone(), first.clone());
            pad.add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                move |_, info| {
                    if counter.fetch_add(1, Ordering::Relaxed) == 0 {
                        *first.lock().unwrap() = first_nal_type(info);
                    }
                    gst::PadProbeReturn::Ok
                },
            );
        });
        let channel = Arc::new(Mutex::new(None));
        let pongs = Arc::new(AtomicU64::new(0));
        let last_pong = Arc::new(Mutex::new(String::new()));
        let told = Arc::new(Mutex::new(Vec::new()));
        let (slot, pong_count) = (channel.clone(), pongs.clone());
        let (pong_text, other) = (last_pong.clone(), told.clone());
        webrtc.connect("on-data-channel", false, move |values| {
            let dc = values[1].get::<glib::Object>().ok()?;
            let (pong_count, pong_text) = (pong_count.clone(), pong_text.clone());
            let other = other.clone();
            dc.connect("on-message-string", false, move |values| {
                let text = values[1].get::<String>().ok()?;
                if text.contains("\"pong\"") {
                    *pong_text.lock().unwrap() = text;
                    pong_count.fetch_add(1, Ordering::Relaxed);
                } else {
                    other.lock().unwrap().push(text);
                }
                None
            });
            *slot.lock().unwrap() = Some(Channel(dc));
            None
        });
        pipeline
            .set_state(gst::State::Playing)
            .expect("peer PLAYING");
        PeerPc {
            id,
            pipeline,
            webrtc,
            tx,
            rx,
            rtp,
            channel,
            pongs,
            last_pong,
            told,
            first_nal,
            fingerprint: certificate.map(|c| c.fingerprint.clone()),
        }
    }

    /// The next frame this PC has for the host. webrtcbin misstates the fingerprint of a
    /// certificate it was given (it hashes the key along with it,
    /// `_add_fingerprint_to_media`), so an answer is made to name the certificate's own.
    fn outbound(&mut self) -> Option<SignalMsg> {
        Some(match (self.rx.try_recv().ok()?, &self.fingerprint) {
            (SignalMsg::Answer { sdp, pc, .. }, Some(own)) => {
                SignalMsg::answer(with_fingerprint(&sdp, own), pc)
            }
            (msg, _) => msg,
        })
    }

    fn inbound(&self, msg: SignalMsg) {
        match msg {
            SignalMsg::Offer { sdp, .. } => apply_remote_description(
                &self.webrtc,
                &sdp,
                gstreamer_webrtc::WebRTCSDPType::Offer,
                Some(self.tx.clone()),
                self.id,
                None,
                None,
                None,
            )
            .expect("peer set-remote-description"),
            SignalMsg::Ice { candidate, .. } => self.webrtc.emit_by_name::<()>(
                "add-ice-candidate",
                &[
                    &candidate.sdp_m_line_index.unwrap_or(0),
                    &candidate.candidate,
                ],
            ),
            _ => {}
        }
    }

    /// The DTLS transport state of this PC's first transceiver, as its enum nick.
    fn dtls_state(&self) -> String {
        let nick = || -> Option<String> {
            let t = self
                .webrtc
                .emit_by_name::<Option<glib::Object>>("get-transceiver", &[&0i32])?;
            let receiver = t.property::<Option<glib::Object>>("receiver")?;
            let transport = receiver.property::<Option<glib::Object>>("transport")?;
            Some(
                transport
                    .property_value("state")
                    .serialize()
                    .ok()?
                    .to_string(),
            )
        };
        nick().unwrap_or_else(|| "none".into())
    }

    fn ice_state(&self) -> String {
        format!(
            "{:?}",
            self.webrtc
                .property::<gstreamer_webrtc::WebRTCICEConnectionState>("ice-connection-state")
        )
    }

    /// Send a clock-sync ping on the input channel; the host answers `pong` on the same
    /// channel, which is how a peer proves its input path reaches the host.
    fn ping(&self) {
        if let Some(dc) = self.channel.lock().unwrap().as_ref() {
            dc.0.emit_by_name::<()>("send-string", &[&r#"{"t":"ping","id":1,"tc":0}"#]);
        }
    }

    /// One `input.md` message on the input channel, as a page sends it.
    fn input(&self, json: &str) {
        if let Some(dc) = self.channel.lock().unwrap().as_ref() {
            dc.0.emit_by_name::<()>("send-string", &[&json]);
        }
    }

    /// One key press on the input channel, as a page sends it.
    fn key(&self) {
        if let Some(dc) = self.channel.lock().unwrap().as_ref() {
            dc.0.emit_by_name::<()>("send-string", &[&r#"{"t":"k","code":30,"pressed":true}"#]);
        }
    }

    fn stop(&self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }

    /// Replace this PC's next outbound SCTP packet with an ABORT, as a browser's `pc.close()`
    /// sends one (a webrtcbin peer going to NULL sends nothing), and ping so one goes out.
    /// True once it has.
    fn abort_sctp(&self) -> Arc<AtomicBool> {
        let sent = Arc::new(AtomicBool::new(false));
        let enc = self
            .webrtc
            .downcast_ref::<gst::Bin>()
            .unwrap()
            .iterate_recurse()
            .into_iter()
            .flatten()
            .find(|e| e.factory().is_some_and(|f| f.name() == "sctpenc"))
            .expect("the peer has an SCTP association");
        let done = sent.clone();
        enc.static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let Some(gst::PadProbeData::Buffer(buffer)) = &mut info.data else {
                    return gst::PadProbeReturn::Ok;
                };
                // The common header's ports and verification tag, then one ABORT chunk.
                let mut packet = buffer.map_readable().unwrap()[..8].to_vec();
                packet.extend_from_slice(&[0, 0, 0, 0, 6, 0, 0, 4]);
                let crc = crc32c(&packet).to_le_bytes();
                packet[8..12].copy_from_slice(&crc);
                *buffer = gst::Buffer::from_mut_slice(packet);
                done.store(true, Ordering::SeqCst);
                gst::PadProbeReturn::Remove
            });
        self.ping();
        sent
    }
}

/// SCTP's checksum (RFC 9260 appendix A).
fn crc32c(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |crc, &b| {
        (0..8).fold(crc ^ u32::from(b), |c, _| {
            (c >> 1) ^ (0x82F6_3B78 & (c & 1).wrapping_neg())
        })
    })
}

impl Drop for PeerPc {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A browser page: a video PC (media + input channel) and an audio PC.
struct Peer {
    video: PeerPc,
    audio: PeerPc,
}

impl Peer {
    /// A page of the one browser this process is: the certificate every peer here shares.
    fn new() -> Peer {
        Peer::with(None)
    }

    /// A page in another browser: a certificate of its own.
    fn another_browser() -> Peer {
        Peer::with(Some(&Certificate::mint()))
    }

    fn with(certificate: Option<&Certificate>) -> Peer {
        Peer {
            video: PeerPc::new(PcId::Video, certificate),
            audio: PeerPc::new(PcId::Audio, certificate),
        }
    }

    fn pc(&self, id: Option<PcId>) -> &PeerPc {
        match id {
            Some(PcId::Audio) => &self.audio,
            _ => &self.video,
        }
    }

    fn pc_mut(&mut self, id: PcId) -> &mut PeerPc {
        match id {
            PcId::Audio => &mut self.audio,
            PcId::Video => &mut self.video,
        }
    }

    fn stop(&self) {
        self.video.stop();
        self.audio.stop();
    }
}

/// Carry signaling between the host and the attached peer until `done` or the deadline.
/// Returns whether `done` held.
fn pump(
    host: &mut Host,
    attached: &mut Peer,
    within: Duration,
    done: impl FnMut(&Host, &Peer) -> bool,
) -> bool {
    pump_with(host, attached, within, true, done)
}

/// [`pump`], optionally losing every ICE candidate: a peer that answers and never connects.
fn pump_with(
    host: &mut Host,
    attached: &mut Peer,
    within: Duration,
    carry_ice: bool,
    mut done: impl FnMut(&Host, &Peer) -> bool,
) -> bool {
    let deadline = Instant::now() + within;
    loop {
        while let Ok(msg) = host.sig_rx.try_recv() {
            if matches!(msg, SignalMsg::Error { .. }) {
                host.errors.push(msg);
                continue;
            }
            // As the runner's outbound pump does.
            if !host.transports.offer_leaves(&msg) {
                continue;
            }
            let pc = match &msg {
                SignalMsg::Offer { sdp, pc, offer_seq } => {
                    let pc_id = pc.unwrap_or_default();
                    host.offer_seqs[pc_id as usize].extend(*offer_seq);
                    host.wire.push(("offer", pc_id, sdp.clone()));
                    *pc
                }
                SignalMsg::Ice { candidate, pc } => {
                    host.ice[pc.unwrap_or_default() as usize].push(candidate.clone());
                    if !carry_ice {
                        continue;
                    }
                    *pc
                }
                _ => continue,
            };
            attached.pc(pc).inbound(msg);
        }
        for id in [PcId::Video, PcId::Audio] {
            while let Some(msg) = attached.pc_mut(id).outbound() {
                // The answerer speaks the Phase-0 shapes; tag them as the SPA does.
                let msg = match msg {
                    SignalMsg::Answer { sdp, .. } => match &host.accepts {
                        Some(accepts) => SignalMsg::Answer {
                            sdp,
                            pc: Some(id),
                            offer_seq: host.offer_seqs[id as usize].last().copied(),
                            accepts: accepts.clone(),
                        },
                        None => SignalMsg::answer(sdp, Some(id)),
                    },
                    SignalMsg::Ice { candidate, .. } if carry_ice => SignalMsg::Ice {
                        candidate,
                        pc: Some(id),
                    },
                    _ => continue,
                };
                host.inbound(msg);
            }
        }
        host.drain_bus();
        if done(host, attached) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The PCs of session `tag` that warned their peer failed the fingerprint check, one
/// entry per line logged.
fn fingerprint_warnings(tag: &str) -> Vec<&'static str> {
    let session = format!("session_id=takeover-{tag} ");
    let lines = crate::test_log::warnings();
    let said = |pc: &str| {
        lines
            .iter()
            .filter(|l| l.contains(r#"token="transport-peer-fingerprint-mismatch""#))
            .filter(|l| l.contains(&session) && l.contains(&format!("{pc} PC:")))
            .count()
    };
    ["video", "audio"]
        .into_iter()
        .flat_map(|pc| std::iter::repeat_n(pc, said(pc)))
        .collect()
}

/// The PCs one runner tick reports as failing the check at `now` (#641), each with exactly
/// the documented payload.
fn fingerprint_tick(host: &mut Host, now: Instant) -> Vec<String> {
    host.transports
        .fingerprint_reports(now)
        .into_iter()
        .map(|payload| {
            let pc = payload["pc"].as_str().expect("pc").to_string();
            assert_eq!(
                payload,
                serde_json::json!({
                    "pc": pc,
                    "reason": "the certificate the client used in DTLS could not be matched to \
                               its answer's a=fingerprint, as the host reads it",
                    "kind": "fingerprint_mismatch",
                    "benign": false,
                })
            );
            pc
        })
        .collect()
}

/// What two ticks report: one alone never reports a peer the tick before did not see fail.
fn fingerprint_reports(host: &mut Host, now: Instant) -> Vec<String> {
    let mut told = fingerprint_tick(host, now);
    told.extend(fingerprint_tick(host, now));
    told
}

/// A peer that fails the check takes `host`'s stream and is reported on both PCs, once, as
/// at the returned time.
fn reported_forged_peer(host: &mut Host) -> (Peer, Instant) {
    host.munge_answer = Some(with_another_certificate);
    let (mut peer, now) = (Peer::new(), Instant::now());
    let mut told = Vec::new();
    let deadline = now + Duration::from_secs(20);
    while told.len() < 2 && Instant::now() < deadline {
        pump(host, &mut peer, Duration::from_millis(50), |_, _| false);
        told.extend(fingerprint_reports(host, now));
    }
    told.sort();
    assert_eq!(told, ["audio", "video"], "{}", describe(&peer));
    host.munge_answer = None;
    (peer, now)
}

/// Is the host's `webrtc` connected, ICE and DTLS?
fn host_connected(webrtc: &gst::Element) -> bool {
    webrtc.property::<gstreamer_webrtc::WebRTCPeerConnectionState>("connection-state")
        == gstreamer_webrtc::WebRTCPeerConnectionState::Connected
}

fn host_audio_connected(host: &Host) -> bool {
    let audio = host.transports.audio_webrtc.as_ref();
    audio.is_some_and(host_connected)
}

/// The first value of an SDP attribute or line prefix.
fn sdp_value<'a>(sdp: &'a str, prefix: &str) -> &'a str {
    sdp.lines()
        .find_map(|l| l.trim().strip_prefix(prefix))
        .unwrap_or("-")
}

fn sdp_values<'a>(sdp: &'a str, prefix: &str) -> Vec<&'a str> {
    sdp.lines()
        .filter_map(|l| l.trim().strip_prefix(prefix))
        .collect()
}

/// The MediaStream ids an SDP names, from its `a=ssrc:<id> msid:<stream> <track>` lines.
fn sdp_msids(sdp: &str) -> std::collections::BTreeSet<&str> {
    sdp_values(sdp, "a=ssrc:")
        .into_iter()
        .filter_map(|v| v.split_once(" msid:"))
        .filter_map(|(_, msid)| msid.split(' ').next())
        .collect()
}

/// What identifies an SDP's session and transport, one line.
fn sdp_facts(sdp: &str) -> String {
    let origin: Vec<&str> = sdp_value(sdp, "o=").split(' ').collect();
    let ssrcs: std::collections::BTreeSet<&str> = sdp_values(sdp, "a=ssrc:")
        .into_iter()
        .filter_map(|v| v.split(' ').next())
        .collect();
    format!(
        "o=(id {} v {}) ufrag={} fp={} setup={} mids={:?} bundle={} sctp-port={} ssrc={:?} msid={:?} m={:?}",
        origin.get(1).unwrap_or(&"-"),
        origin.get(2).unwrap_or(&"-"),
        sdp_value(sdp, "a=ice-ufrag:").chars().take(8).collect::<String>(),
        sdp_value(sdp, "a=fingerprint:").chars().take(24).collect::<String>(),
        sdp_value(sdp, "a=setup:"),
        sdp_values(sdp, "a=mid:"),
        sdp_value(sdp, "a=group:BUNDLE "),
        sdp_value(sdp, "a=sctp-port:"),
        ssrcs,
        sdp_msids(sdp),
        sdp_values(sdp, "m=")
            .iter()
            .map(|m| m.split(' ').take(2).collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>(),
    )
}

fn rtp(pc: &PeerPc) -> u64 {
    pc.rtp.load(Ordering::Relaxed)
}

/// Attach a fresh peer the way a page does on its first socket: answer the offers the
/// relay buffered, and wait for media and the input channel.
fn first_attach(host: &mut Host) -> Peer {
    let mut peer = Peer::new();
    let up = pump(host, &mut peer, Duration::from_secs(20), |_, p| {
        streaming(p)
    });
    assert!(
        up,
        "the first peer never received media: {} | {}",
        describe(&peer),
        describe_host(host),
    );
    peer
}

/// What a page that opens `/app/session/<id>` sends when its socket opens
/// (`web/src/webrtc/session.ts`, `requestOfferOnOpen`), then the wait for its media.
fn attach(host: &mut Host) -> Peer {
    attach_as(host, Peer::new())
}

fn attach_as(host: &mut Host, mut peer: Peer) -> Peer {
    request_offers(host);
    let up = pump(host, &mut peer, Duration::from_secs(20), |_, p| {
        streaming(p)
    });
    assert!(
        up,
        "the peer that attached never received media: {} | {}",
        describe(&peer),
        describe_host(host),
    );
    peer
}

fn streaming(peer: &Peer) -> bool {
    rtp(&peer.video) > 30 && rtp(&peer.audio) > 10 && peer.video.channel.lock().unwrap().is_some()
}

fn enum_prop(obj: &glib::Object, name: &str) -> String {
    if obj.find_property(name).is_none() {
        return "-".into();
    }
    let value = obj.property_value(name);
    if value.type_().is_a(glib::Type::ENUM) {
        if let Some((_, en)) = glib::EnumValue::from_value(&value) {
            return en.nick().to_string();
        }
        return "new(0)".into();
    }
    value
        .serialize()
        .map(|s| s.to_string())
        .unwrap_or_else(|_| "?".into())
}

fn dc_state(dc: Option<&glib::Object>) -> String {
    match dc {
        Some(dc) => format!(
            "{}({})",
            enum_prop(dc, "ready-state"),
            dc.property::<String>("label")
        ),
        None => "none".into(),
    }
}

fn describe_webrtc_detail(webrtc: &gst::Element) -> String {
    let obj: &glib::Object = webrtc.upcast_ref();
    let conn = enum_prop(obj, "connection-state");
    let ice = enum_prop(obj, "ice-connection-state");
    let sig = enum_prop(obj, "signaling-state");
    let sctp = webrtc
        .property::<Option<glib::Object>>("sctp-transport")
        .map(|t| {
            let dtls = t
                .property::<Option<glib::Object>>("transport")
                .map(|d| enum_prop(&d, "state"))
                .unwrap_or_else(|| "none".into());
            format!("{}(dtls={dtls})", enum_prop(&t, "state"))
        })
        .unwrap_or_else(|| "none".into());
    let mut sctp_elems = Vec::new();
    let mut rx_blocked = String::from("none");
    if let Some(bin) = webrtc.downcast_ref::<gst::Bin>() {
        for elem in bin.iterate_recurse().into_iter().flatten() {
            let fname = elem.factory().map(|f| f.name().to_string());
            if matches!(fname.as_deref(), Some("sctpenc" | "sctpdec")) {
                let assoc = elem.property::<u32>("sctp-association-id");
                sctp_elems.push(format!(
                    "{}(id={assoc},{:?})",
                    fname.unwrap_or_default(),
                    elem.current_state()
                ));
            } else if elem.type_().name() == "TransportReceiveBin" {
                let rtp_b = elem.static_pad("rtp_src").map(|p| p.is_blocked());
                let data_b = elem.static_pad("data_src").map(|p| p.is_blocked());
                rx_blocked = format!("rtp={rtp_b:?},data={data_b:?}");
            }
        }
    }
    let sdp_text = |prop: &str| {
        webrtc
            .property::<Option<gstreamer_webrtc::WebRTCSessionDescription>>(prop)
            .and_then(|d| d.sdp().as_text().ok())
    };
    let local_sdp = sdp_text("local-description");
    let remote_sdp = sdp_text("remote-description");
    let rtp_mlines = local_sdp
        .as_deref()
        .or(remote_sdp.as_deref())
        .map(|s| {
            sdp_values(s, "m=")
                .into_iter()
                .filter(|m| m.starts_with("video ") || m.starts_with("audio "))
                .count()
        })
        .unwrap_or(1)
        .max(1) as i32;
    let mut transceivers = Vec::new();
    for i in 0i32..rtp_mlines {
        let Some(t) = webrtc.emit_by_name::<Option<glib::Object>>("get-transceiver", &[&i]) else {
            break;
        };
        let mid = t
            .find_property("mid")
            .and_then(|_| t.property::<Option<String>>("mid"))
            .unwrap_or_else(|| "-".into());
        let dir = enum_prop(&t, "direction");
        let cur = enum_prop(&t, "current-direction");
        let tx = t
            .property::<Option<glib::Object>>("sender")
            .and_then(|s| s.property::<Option<glib::Object>>("transport"))
            .map(|d| enum_prop(&d, "state"))
            .unwrap_or_else(|| "none".into());
        let rx = t
            .property::<Option<glib::Object>>("receiver")
            .and_then(|r| r.property::<Option<glib::Object>>("transport"))
            .map(|d| enum_prop(&d, "state"))
            .unwrap_or_else(|| "none".into());
        transceivers.push(format!("#{i}(mid={mid},{dir}/{cur},tx={tx},rx={rx})"));
    }
    let facts = |sdp: Option<String>| {
        sdp.as_deref()
            .map(sdp_facts)
            .unwrap_or_else(|| "none".into())
    };
    format!(
        "conn={conn} ice={ice} sig={sig} sctp={sctp} sctp_elems={sctp_elems:?} rx_blocked=({rx_blocked}) transceivers={transceivers:?} local=[{}] remote=[{}]",
        facts(local_sdp),
        facts(remote_sdp),
    )
}

fn describe(peer: &Peer) -> String {
    let dc = {
        let guard = peer.video.channel.lock().unwrap();
        dc_state(guard.as_ref().map(|c| &c.0))
    };
    format!(
        "video rtp={} audio rtp={} ice={} dtls={} dc={dc} peer_video=[{}]",
        rtp(&peer.video),
        rtp(&peer.audio),
        peer.video.ice_state(),
        peer.video.dtls_state(),
        describe_webrtc_detail(&peer.video.webrtc),
    )
}

fn describe_host(host: &Host) -> String {
    let ans = {
        let own = host.transports.ownership.lock();
        [own.answerable(PcId::Video), own.answerable(PcId::Audio)]
    };
    format!(
        "host: offer_seqs={:?} answerable={ans:?} replaced={:?} sending={} holds_inbound={:?} keyframes={} dc={} bus_errors={:?} errors={:?} video=[{}]",
        host.offer_seqs,
        host.replaced,
        host.transports.video.sending(),
        super::webrtc::holds_inbound(&host.transports.video.webrtc),
        host.keyframes.lock().unwrap().len(),
        dc_state(host.transports.video.data_channel.as_ref()),
        host.bus_errors,
        host.errors,
        describe_webrtc_detail(&host.transports.video.webrtc),
    )
}

/// The amendment-42 `code` and `pc` of each `error` the host sent.
fn codes(errors: &[SignalMsg]) -> Vec<(String, PcId)> {
    errors
        .iter()
        .map(|e| match e {
            SignalMsg::Error { code, pc, .. } => {
                (code.clone().unwrap_or_default(), pc.unwrap_or_default())
            }
            other => panic!("not an error: {other:?}"),
        })
        .collect()
}

/// Does the host answer this peer's input channel?
fn input_reaches_host(host: &mut Host, peer: &mut Peer) -> bool {
    let before = peer.video.pongs.load(Ordering::Relaxed);
    peer.video.ping();
    pump(host, peer, Duration::from_secs(2), |_, p| {
        p.video.pongs.load(Ordering::Relaxed) > before
    })
}

fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").map_or(0, |d| d.count())
}

/// `pc.close()` in a browser: an SCTP ABORT, then the peer connections go — what a page does
/// on a reload (amendment 92: `owner::Owned::grace` holds the session for the rejoin).
fn close_as_a_browser(session: &mut Session, peer: &mut Peer) {
    let sent = peer.video.abort_sctp();
    let left = session.pump(peer, Duration::from_secs(2), |_, _| {
        sent.load(Ordering::SeqCst)
    });
    assert!(left, "the ABORT never left the peer");
    peer.stop();
}

/// The issue: a second page opens a session a first page is streaming.
#[test]
fn a_takeover_mid_stream_moves_the_stream_to_the_new_peer() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("midstream");
    let a = first_attach(&mut host);
    let first_transport = host.transports.video.webrtc.downgrade();
    let keyframes_before = host.keyframes.lock().unwrap().len();
    let reconfigures_before = host.reconfigures.load(Ordering::Relaxed);

    let mut b = attach(&mut host);

    let mut replaced = host.replaced.clone();
    replaced.sort_by_key(|pc| *pc as usize);
    assert_eq!(
        replaced,
        [PcId::Video, PcId::Audio],
        "each PC gets one new transport"
    );
    assert!(
        first_transport.upgrade().is_none(),
        "the displaced peer's transport is torn down by the host"
    );
    assert!(
        input_reaches_host(&mut host, &mut b),
        "the new peer's input channel must reach the host"
    );
    assert!(
        host.keyframes.lock().unwrap().len() > keyframes_before,
        "the new peer needs a keyframe to start decoding"
    );
    assert_eq!(
        host.pipeline.by_name(super::VIDEO_ENCODER_NAME).as_ref(),
        Some(&host.encoder),
        "the encoder is not rebuilt"
    );
    assert_eq!(
        host.reconfigures.load(Ordering::Relaxed),
        reconfigures_before,
        "the replacement made the encoder renegotiate"
    );

    // The displaced page: nothing reaches it any more, and its input is not heard.
    let a_video = rtp(&a.video);
    let a_pongs = a.video.pongs.load(Ordering::Relaxed);
    a.video.ping();
    pump(&mut host, &mut b, Duration::from_secs(1), |_, _| false);
    assert_eq!(
        rtp(&a.video),
        a_video,
        "the displaced peer still receives video"
    );
    assert_eq!(a.video.pongs.load(Ordering::Relaxed), a_pongs);

    // It leaves; the session carries on.
    a.stop();
    let b_video = rtp(&b.video);
    pump(&mut host, &mut b, Duration::from_secs(2), |_, _| false);
    assert!(
        rtp(&b.video) > b_video + 20,
        "the stream stopped when the displaced peer left"
    );
    assert_eq!(host.bus_errors, Vec::<String>::new());
    assert_eq!(
        fingerprint_warnings("midstream"),
        Vec::<&str>::new(),
        "neither honest peer failed the fingerprint check"
    );
}

/// Forgets the test's WebTransport registry.
struct WtRegistry;

impl Drop for WtRegistry {
    fn drop(&mut self) {
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = None;
    }
}

/// A host whose session was assigned WebTransport (amendment 54), and its media client,
/// ready for a WebTransport `hello`.
fn start_webtransport(tag: &str) -> (Host, Arc<crate::webtransport::Media>, WtRegistry) {
    start_webtransport_cfg(tag, host_cfg(false))
}

fn start_webtransport_cfg(
    tag: &str,
    mut cfg: SessionConfig,
) -> (Host, Arc<crate::webtransport::Media>, WtRegistry) {
    let registry = Arc::new(crate::webtransport::Registry::default());
    registry.assign(
        &format!("takeover-{tag}"),
        "00",
        std::time::SystemTime::now() + Duration::from_secs(60),
    );
    *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry);
    let guard = WtRegistry;
    cfg.webtransport = true;
    let host = Host::start_cfg(tag, cfg);
    let media = host
        .transports
        .webtransport_media()
        .expect("the session took a WebTransport tap");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !media.ready() {
        assert!(Instant::now() < deadline, "no caps reached the tap");
        std::thread::sleep(Duration::from_millis(20));
    }
    (host, media, guard)
}

/// Media keeps flowing to `peer`, video and audio.
fn receives_media(host: &mut Host, peer: &mut Peer) -> bool {
    let (video, audio) = (rtp(&peer.video), rtp(&peer.audio));
    pump(host, peer, Duration::from_secs(2), |_, p| {
        rtp(&p.video) > video + 20 && rtp(&p.audio) > audio + 10
    })
}

/// #1299: the runner reports the tap's `codec.switched` on its reliable lane, and only once
/// the session is `running` (the control plane drops a trace event before). This drives the
/// helper the loop calls at every tick and before every terminal event; the loop's own
/// call sites are not reached by this harness.
#[test]
fn a_queued_codec_switch_reaches_the_reliable_lane_after_running() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (host, media, _wt) = start_webtransport("switch");
    media.grant_pyrowave(
        crate::webtransport::PyroWaveGrant {
            wanted: true,
            target_kbps: 200_000,
            floor_kbps: 100_000,
            max_rtt_ms: 5,
        },
        (320, 192, 60),
        true,
    );
    let _client = media.attach(true, Duration::ZERO).expect("hello accepted");
    let report = |running| {
        let seen = Mutex::new(Vec::new());
        crate::session::runner::report_switches(&host.transports, running, &|e| {
            seen.lock().unwrap().push(e)
        });
        seen.into_inner().unwrap()
    };
    assert!(report(false).is_empty(), "nothing before running");
    let events = report(true);
    assert!(
        matches!(&events[..], [SessionEvent::Trace { event: "codec.switched", payload }]
            if payload["to"] == "pyrowave" && payload["reason"] == "launch"),
        "{events:?}"
    );
    assert!(report(true).is_empty(), "reported once");
}

/// `transport-webtransport.md` §Takeover across transports, through the runner's own calls: a
/// WebTransport client takes the session from a streaming WebRTC peer (its media stops and
/// the client holding signaling is told `taken_over`), and a new WebRTC peer takes it back
/// (the WebTransport client is displaced when that peer's answer applies, and the peer gets
/// video and audio).
#[test]
fn takeover_crosses_between_webrtc_and_webtransport() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (mut host, media, _wt) = start_webtransport("cross");
    let mut a = first_attach(&mut host);

    let wt = media
        .attach(false, Duration::ZERO)
        .expect("the WebTransport hello is accepted");
    assert!(
        host.transports.take_from_webrtc(&host.sig_tx),
        "the runner's tick sees the takeover"
    );
    assert!(!host.transports.take_from_webrtc(&host.sig_tx), "once");
    pump(&mut host, &mut a, Duration::from_millis(300), |_, _| false);
    let (video, audio) = (rtp(&a.video), rtp(&a.audio));
    pump(&mut host, &mut a, Duration::from_secs(1), |_, _| false);
    assert_eq!(
        (rtp(&a.video), rtp(&a.audio)),
        (video, audio),
        "the displaced WebRTC peer still receives media"
    );
    assert!(
        matches!(
            host.errors.as_slice(),
            [SignalMsg::Error { code: Some(code), pc: None, .. }] if code == "taken_over"
        ),
        "{:?}",
        host.errors
    );
    assert!(media.attached(), "the WebTransport client streams");

    let mut b = attach_as(&mut host, Peer::another_browser());
    assert!(
        wt.gone.get().is_some(),
        "the WebTransport client was displaced"
    );
    assert!(!media.attached());
    assert!(receives_media(&mut host, &mut b), "{}", describe(&b));
    assert_eq!(host.errors.len(), 1, "the new peer was told nothing");
    a.stop();
    assert_eq!(host.bus_errors, Vec::<String>::new());
}

/// `pong.frames.encoded` (amendment 122) as the session's metrics hold it.
fn encoded(host: &Host) -> u64 {
    host.metrics.pong_frames()["encoded"].as_u64().unwrap()
}

/// #1868: a PyroWave play parks with its client on PyroWave, and a WebRTC play adopts the
/// runtime (amendment 106 (d) releases the sender). The released sender must not leave the
/// session counting PyroWave frames only: `encoded` rises for the WebRTC peer, whose input
/// channel's pong carries the counters.
#[test]
fn a_webrtc_peer_after_a_released_pyrowave_sender_sees_encoded_rise() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (mut host, media, _wt) = start_webtransport("pyro-parked");
    assert!(media.pong_frames().is_some(), "the launch sender is bound");
    media.grant_pyrowave(
        crate::webtransport::PyroWaveGrant {
            wanted: true,
            target_kbps: 200_000,
            floor_kbps: 100_000,
            max_rtt_ms: 5,
        },
        (320, 192, 60),
        true,
    );
    let client = media.attach(true, Duration::ZERO).expect("hello accepted");
    assert_eq!(client.config.codec, "pyrowave");
    media.detach(client.id);

    host.transports.retransport(None).unwrap();
    let mut a = first_attach(&mut host);
    let before = encoded(&host);
    let rose = pump(&mut host, &mut a, Duration::from_secs(2), |h, _| {
        encoded(h) > before + 10
    });
    assert!(rose, "encoded stood at {before} on a streaming session");
    assert!(input_reaches_host(&mut host, &mut a));
    let pong = a.video.last_pong.lock().unwrap().clone();
    let pong: serde_json::Value = serde_json::from_str(&pong).expect("a JSON pong");
    assert!(pong["frames"]["encoded"].as_u64() > Some(before), "{pong}");
    assert!(pong["frames"]["captured"].is_u64(), "{pong}");
    a.stop();
}

/// The rebuild variant: a runtime rebuilt while its client was on PyroWave reaches the
/// adoption with no sender and the old one's flag, so `retransport` clears it with or
/// without a sender to release.
#[test]
fn retransport_clears_a_pyrowave_flag_no_sender_is_left_to_clear() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("pyro-rebuilt");
    host.metrics.set_pyrowave_active(true);
    host.transports.retransport(None).unwrap();
    let before = encoded(&host);
    let a = first_attach(&mut host);
    assert!(encoded(&host) > before, "encoded stood at {before}");
    a.stop();
}

/// Does a key `peer` presses reach the devices within `within`?
fn key_reaches_devices(host: &mut Host, peer: &mut Peer, within: Duration) -> bool {
    let before = host.input_state.delivered();
    peer.video.key();
    pump(host, peer, within, |h, _| {
        h.input_state.delivered() > before
    })
}

/// Amendment 106 (d) releases the sender of a runtime whose launch transport was never answered
/// (a WebTransport play that parked; its client opens WebRTC only once WebTransport closes). The
/// WebRTC peer that answers that transport afterwards is the session's only viewer: its input
/// reaches the devices.
#[test]
fn a_webrtc_peer_answering_after_the_sender_is_released_drives_the_devices() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (mut host, _media, _wt) = start_webtransport("released");
    host.transports.retransport(None).unwrap();
    let mut a = first_attach(&mut host);
    assert!(
        key_reaches_devices(&mut host, &mut a, Duration::from_secs(2)),
        "the WebRTC peer's input was gated by the released sender"
    );
    a.stop();
}

/// The reverse: (d) attaches a sender to a runtime whose WebRTC transport a peer answered. Once
/// the WebTransport client holds the session, that peer's input reaches nothing.
#[test]
fn a_webrtc_peer_on_a_runtime_given_a_sender_is_gated_by_its_client() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    const PLAY: &str = "takeover-play-gated";
    let registry = Arc::new(crate::webtransport::Registry::default());
    registry.assign(
        PLAY,
        "00",
        std::time::SystemTime::now() + Duration::from_secs(60),
    );
    *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());
    let _wt = WtRegistry;
    assert!(registry.begin_adoption(PLAY));
    let mut host = Host::start("gated");
    let mut a = first_attach(&mut host);
    assert!(
        key_reaches_devices(&mut host, &mut a, Duration::from_secs(2)),
        "before (d) nothing gates it"
    );
    host.transports
        .retransport(Some(&crate::session::runner::WtAdopt {
            session_id: PLAY.to_string(),
            pyrowave: None,
        }))
        .unwrap();
    registry.commit_adoption(PLAY);
    let media = registry.media_of(PLAY).expect("a sender under the play id");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !media.ready() {
        assert!(Instant::now() < deadline, "no caps reached the sender");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        media.pong_frames().is_some(),
        "the adopted sender is not bound to the session's metrics"
    );
    let _client = media.attach(false, Duration::ZERO).expect("hello accepted");
    assert!(
        !key_reaches_devices(&mut host, &mut a, Duration::from_secs(1)),
        "the WebRTC peer's input bypassed the WebTransport client's hold"
    );
    a.stop();
}

/// Seat A A1: a WebTransport client displaces the WebRTC holder while a new WebRTC peer's
/// replacement transport is still unanswered. The runner's tick stops only the transport whose
/// peer was displaced, which is retired already, so the new peer's answer makes it the holder
/// with video and audio, and nobody is told `taken_over`.
#[test]
fn a_new_peer_answering_after_a_webtransport_takeover_gets_media() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (mut host, media, _wt) = start_webtransport("pingpong");
    let _a = first_attach(&mut host);
    let wt = media
        .attach(false, Duration::ZERO)
        .expect("the WebTransport hello is accepted");

    let mut b = Peer::another_browser();
    request_offers(&mut host);
    let replaced = pump(&mut host, &mut b, Duration::from_secs(10), |h, _| {
        h.replaced.contains(&PcId::Video)
    });
    assert!(replaced, "the new peer got no transport: {:?}", host.errors);
    // The runner's tick lands before the new peer's answer.
    let stopped = host.transports.take_from_webrtc(&host.sig_tx);
    let up = pump(&mut host, &mut b, Duration::from_secs(20), |_, p| {
        streaming(p)
    });
    assert!(up, "the new peer got no media: {}", describe(&b));
    assert!(receives_media(&mut host, &mut b));
    assert!(
        wt.gone.get().is_some(),
        "the WebTransport client was displaced"
    );
    assert!(!stopped, "nothing current was stopped");
    assert!(host.errors.is_empty(), "{:?}", host.errors);
}

/// #1040 + #1781 S1: a new WebRTC peer's answer replaces the video transport under a
/// streaming WebTransport client, and that peer never connects. Because the retiring
/// WebRTC transport does not own ABR, the replacement leaves the WebTransport client's
/// encoder bitrate and ABR ownership alone, and the client's next estimates keep driving
/// the encoder.
#[test]
fn a_webtransport_client_keeps_its_abr_through_an_abandoned_webrtc_takeover() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut cfg = host_cfg(false);
    cfg.abr_governor.min_interval_ms = 1;
    cfg.abr_governor.down_dwell_ms = 1;
    let (mut host, media, _wt) = start_webtransport_cfg("orphan", cfg);
    let _a = first_attach(&mut host);
    let wt = media
        .attach(false, Duration::ZERO)
        .expect("the WebTransport hello is accepted");
    host.transports.take_from_webrtc(&host.sig_tx);
    let launch = host.cfg.stream.bitrate_kbps;
    let bitrate = |host: &Host| host.encoder.property::<u32>("bitrate") / 1000;
    // As `webtransport::Control` feeds it: one start per client, then its estimates.
    let rate = media.rate().expect("the session's ABR is armed");
    let congested = || {
        (rate.observe)(f64::from(launch) / 4.0, 0.0, false);
        std::thread::sleep(Duration::from_millis(5));
        (rate.observe)(f64::from(launch) / 4.0, 0.0, false);
    };
    (rate.start)();
    congested();
    let before = bitrate(&host);
    let wt_abr_owner = host.metrics.abr_owner();
    assert!(
        before < launch,
        "the client's estimate never moved the encoder"
    );
    assert_ne!(wt_abr_owner, 0, "the WT client must own ABR");

    abandon_a_takeover(&mut host);
    assert!(
        wt.gone.get().is_none() && media.attached(),
        "the client still holds the session"
    );
    assert_eq!(
        host.metrics.abr_owner(),
        wt_abr_owner,
        "the abandoned replacement must leave WT as ABR owner (#1781 S1)"
    );
    assert_eq!(
        bitrate(&host),
        before,
        "the abandoned replacement must not reset WT's encoder bitrate to launch (#1781 S1)"
    );

    congested();
    assert!(
        bitrate(&host) < before,
        "the abandoned takeover left the client unable to keep driving the encoder"
    );
    assert_eq!(host.bus_errors, Vec::<String>::new());
}

/// #1193 through the runner's dispatch: the page fell back to WebRTC while the host still held
/// its WebTransport client. The launch transport's first answer displaces that client at once,
/// so its control-stream silence later releases nothing, and the page is told nothing.
#[test]
fn a_fallback_answer_displaces_the_webtransport_client_at_once() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (mut host, media, _wt) = start_webtransport("fallback");
    let wt = media
        .attach(false, Duration::ZERO)
        .expect("the WebTransport hello is accepted");
    assert!(
        !host.transports.take_from_webrtc(&host.sig_tx),
        "no WebRTC peer held the session"
    );

    let _a = first_attach(&mut host);
    assert!(
        wt.gone.get().is_some(),
        "the WebTransport client was displaced"
    );
    assert!(!media.attached());
    assert!(host.errors.is_empty(), "{:?}", host.errors);
}

/// §Takeover's bound through the runner's dispatch (erratum 28). After 6 takeovers in 60 s a
/// WebRTC peer answering while a WebTransport client holds is still let in (seat B F1), and
/// counted; a further peer displacing that WebRTC holder is refused `takeover_rate_limited` on
/// each PC and gets no transport, and the holder keeps the stream.
#[test]
fn a_seventh_takeover_by_a_webrtc_peer_is_refused() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (mut host, media, _wt) = start_webtransport("bound");
    let _a = first_attach(&mut host);
    let mut clients = Vec::new();
    for n in 0..6 {
        clients.push(
            media
                .attach(false, Duration::ZERO)
                .unwrap_or_else(|e| panic!("takeover {n}: {e:?}")),
        );
    }
    assert!(host.transports.take_from_webrtc(&host.sig_tx));
    assert!(
        media.attach(false, Duration::ZERO).is_err(),
        "a 7th WebTransport hello is refused"
    );

    let mut b = attach_as(&mut host, Peer::another_browser());
    assert!(
        clients.last().unwrap().gone.get().is_some(),
        "the peer displaced the WebTransport client"
    );
    let replaced = host.replaced.len();

    let mut c = Peer::another_browser();
    request_offers(&mut host);
    let rate_limited = |h: &Host| {
        codes(&h.errors)
            .into_iter()
            .filter(|(code, _)| code == TAKEOVER_RATE_LIMITED)
            .map(|(_, pc)| pc as usize)
            .collect::<std::collections::BTreeSet<_>>()
    };
    let refused = pump(&mut host, &mut c, Duration::from_secs(10), |h, _| {
        rate_limited(h).len() == 2
    });
    assert!(refused, "errors: {:?}", host.errors);
    assert_eq!(
        host.replaced.len(),
        replaced,
        "no transport for the refused peer"
    );
    assert!(
        receives_media(&mut host, &mut b),
        "the holder keeps the stream"
    );
}

/// The first page answered but its transport never connected (its loader is still up),
/// and a second page attaches.
fn takeover_while_connecting(tag: &str, another_browser: bool) -> (Host, Peer) {
    let mut host = Host::start(tag);
    let mut a = Peer::new();
    let answered = pump_with(&mut host, &mut a, Duration::from_secs(10), false, |h, _| {
        h.transports
            .video
            .webrtc
            .property::<Option<gstreamer_webrtc::WebRTCSessionDescription>>("remote-description")
            .is_some()
    });
    assert!(answered, "the first peer's answer never applied");
    assert_eq!(rtp(&a.video), 0, "the first peer must not have connected");
    let b = if another_browser {
        Peer::another_browser()
    } else {
        Peer::new()
    };
    let mut b = attach_as(&mut host, b);
    assert!(input_reaches_host(&mut host, &mut b));
    assert_eq!(host.bus_errors, Vec::<String>::new());
    (host, b)
}

/// The encode chain is parked inside the transport that never connected, which is the
/// hard teardown.
#[test]
fn a_takeover_while_the_first_peer_is_still_connecting_reaches_the_new_peer() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (host, _b) = takeover_while_connecting("connecting", true);
    let mut replaced = host.replaced.clone();
    replaced.sort_by_key(|pc| *pc as usize);
    assert_eq!(replaced, [PcId::Video, PcId::Audio]);
}

/// The same from a peer with the first one's certificate, as two peer connections of one
/// process have: no DTLS has started on the transports, so it takes them as they are.
#[test]
fn a_peer_with_the_same_certificate_takes_a_transport_that_never_connected_in_place() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (host, _b) = takeover_while_connecting("inplace", false);
    assert_eq!(host.replaced, Vec::<PcId>::new());
}

/// The first page is gone before the second attaches (a reload, a resume). The agent
/// cannot tell this from a takeover: the first transport is still up as far as it knows.
#[test]
fn a_peer_that_attaches_after_the_first_is_gone_gets_the_stream() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("reload");
    let a = first_attach(&mut host);
    a.stop();

    let mut b = attach(&mut host);

    assert!(input_reaches_host(&mut host, &mut b));
    assert_eq!(host.bus_errors, Vec::<String>::new());
}

/// `restart_ice` from the peer the transport belongs to: media recovery, and an in-place
/// signaling re-attach that had a retry in flight. Replacing the transport here would
/// strand that peer's DTLS association: measured (#1775), a `webrtcbin` peer that keeps its
/// peer connection gets no RTP and no input channel from the new transport, so a Failed ICE
/// is not rebuilt host-side either. (An in-place re-attach with nothing in flight sends the
/// agent nothing at all.)
#[test]
fn a_restart_from_the_same_peer_keeps_the_transport() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("samepeer");
    let mut a = first_attach(&mut host);
    let transport = host.transports.video.webrtc.clone();

    request_offers(&mut host);
    let before = rtp(&a.video);
    pump(&mut host, &mut a, Duration::from_secs(2), |_, _| false);

    assert_eq!(host.replaced, [], "the same peer must keep its transport");
    assert_eq!(host.transports.video.webrtc, transport);
    assert!(
        rtp(&a.video) > before + 20,
        "media stopped across the re-offer"
    );
    assert!(input_reaches_host(&mut host, &mut a));
}

fn offers(host: &Host, pc: PcId) -> usize {
    host.wire
        .iter()
        .filter(|(w, p, _)| *w == "offer" && *p == pc)
        .count()
}

/// A client in recovery sent three `restart_ice` per PC in one millisecond (#1774). Each
/// offer replaced the transport's local description; the session never reconnected.
#[test]
fn a_burst_of_restart_requests_gets_one_offer_and_keeps_the_stream() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("burst");
    let mut a = first_attach(&mut host);
    let before = [PcId::Video, PcId::Audio].map(|pc| offers(&host, pc));

    for _ in 0..3 {
        request_offers(&mut host);
    }
    let media = rtp(&a.video);
    pump(&mut host, &mut a, Duration::from_secs(3), |_, _| false);

    for (pc, n) in [PcId::Video, PcId::Audio].into_iter().zip(before) {
        assert_eq!(offers(&host, pc), n + 1, "{pc}: one offer for the burst");
    }
    assert_eq!(host.replaced, []);
    assert!(
        rtp(&a.video) > media + 20,
        "media stopped across the re-offer"
    );
    assert!(input_reaches_host(&mut host, &mut a));

    // The exchange is over: the next request is served.
    request_offers(&mut host);
    pump(&mut host, &mut a, Duration::from_secs(2), |_, _| false);
    assert_eq!(offers(&host, PcId::Video), before[0] + 2);
}

fn offer_version(sdp: &str) -> u64 {
    let o = sdp
        .lines()
        .find_map(|l| l.strip_prefix("o="))
        .expect("o= line");
    o.split_whitespace().nth(2).unwrap().parse().unwrap()
}

/// The peer's answer to a restart offer is held past the bound while a second request
/// waits on that offer, so the host offers once more; the held answer lands on the newer
/// offer, the answer to that one after it. The transport keeps its peer and the stream.
#[test]
fn a_late_answer_to_a_superseded_restart_offer_keeps_the_stream() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("superseded");
    let mut a = first_attach(&mut host);
    let transport = host.transports.video.webrtc.clone();
    let video = Some(PcId::Video);

    // The second joins: the first's offer has not gone out.
    host.inbound(SignalMsg::RestartIce { pc: video });
    host.inbound(SignalMsg::RestartIce { pc: video });
    // Deliver the restart offer to the peer by hand and hold its answer.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut first = None;
    let held = loop {
        while let Ok(msg) = host.sig_rx.try_recv() {
            if !host.transports.offer_leaves(&msg) {
                continue;
            }
            if let SignalMsg::Offer { sdp, pc, .. } = &msg {
                if *pc == video {
                    assert!(first.is_none(), "the joined request made an offer");
                    first = Some(offer_version(sdp));
                }
                a.pc(*pc).inbound(msg);
            }
        }
        if let Some(SignalMsg::Answer { sdp, .. }) = a.pc_mut(PcId::Video).outbound() {
            break SignalMsg::answer(sdp, video);
        }
        assert!(
            Instant::now() < deadline,
            "the peer never answered the restart offer"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let first = first.unwrap();

    let before = offers(&host, PcId::Video);
    host.transports.expire_restarts(
        Instant::now() + crate::session::runner::RESTART_ANSWER_BOUND,
        &host.sig_tx,
        None,
        None,
    );
    let local = || {
        transport
            .property::<Option<gstreamer_webrtc::WebRTCSessionDescription>>("local-description")
            .and_then(|d| d.sdp().as_text().ok())
            .map(|t| offer_version(&t))
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while local() <= Some(first) {
        assert!(Instant::now() < deadline, "no re-issued offer was made");
        std::thread::sleep(Duration::from_millis(10));
    }
    host.inbound(held);
    let media = rtp(&a.video);
    pump(&mut host, &mut a, Duration::from_secs(3), |_, _| false);

    let reissued: Vec<_> = host
        .wire
        .iter()
        .filter(|(w, pc, _)| *w == "offer" && *pc == PcId::Video)
        .skip(before)
        .map(|(_, _, sdp)| offer_version(sdp))
        .collect();
    assert_eq!(reissued.len(), 1, "one re-issued offer: {reissued:?}");
    assert!(reissued[0] > first, "the re-issue is a newer offer");
    assert_eq!(host.replaced, [], "a late answer cost a transport");
    assert_eq!(host.transports.video.webrtc, transport);
    assert!(rtp(&a.video) > media + 20, "media stopped");
    assert!(input_reaches_host(&mut host, &mut a));
}

/// The `n`th SDP of one kind the wire carried for the video PC.
fn video_sdp<'a>(host: &'a Host, what: &str, n: usize) -> &'a str {
    host.wire
        .iter()
        .filter(|(w, pc, _)| *w == what && *pc == PcId::Video)
        .nth(n)
        .map(|(_, _, sdp)| sdp.as_str())
        .unwrap_or_else(|| panic!("no video {what} #{n} on the wire"))
}

fn request_offers(host: &mut Host) {
    host.inbound(SignalMsg::RestartIce {
        pc: Some(PcId::Video),
    });
    host.inbound(SignalMsg::RestartIce {
        pc: Some(PcId::Audio),
    });
}

/// What the taking page is sent, as `protocol/signaling.md` states it (amendment 27):
/// first the old transport's offer again, then the new transport's, which to the client
/// is an ICE restart on the same DTLS identity.
#[test]
fn the_new_transports_offer_differs_from_the_old_one_only_as_an_ice_restart_does() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start_with("offers", true);
    let _a = first_attach(&mut host);
    let _b = attach(&mut host);

    // The microphone m-line is in every audio offer, under the same mid: the slot a
    // client claimed on the first one is the slot the last one offers.
    let audio: Vec<&str> = host
        .wire
        .iter()
        .filter(|(what, pc, _)| *what == "offer" && *pc == PcId::Audio)
        .map(|(_, _, sdp)| sdp.as_str())
        .collect();
    assert_eq!(audio.len(), 3, "launch, again, and the new transport's");
    for offer in &audio {
        assert_eq!(
            sdp_msids(offer),
            sdp_msids(audio[0]),
            "a new stream to the client"
        );
        assert_eq!(sdp_values(offer, "a=mid:"), sdp_values(audio[0], "a=mid:"));
        assert_eq!(
            sdp_values(offer, "a=mid:").len(),
            2,
            "audio out and microphone in"
        );
        assert!(offer.lines().any(|l| l.trim() == "a=recvonly"));
    }

    let (launch, again, fresh) = (
        video_sdp(&host, "offer", 0),
        video_sdp(&host, "offer", 1),
        video_sdp(&host, "offer", 2),
    );
    let session = |sdp| sdp_value(sdp, "o=").split(' ').nth(1).map(str::to_string);
    let version = |sdp| sdp_value(sdp, "o=").split(' ').nth(2).map(str::to_string);

    // `restart_ice` on a transport: the same session, one version on, nothing restarted.
    assert_eq!(session(again), session(launch));
    assert_ne!(version(again), version(launch));
    assert_eq!(
        sdp_value(again, "a=ice-ufrag:"),
        sdp_value(launch, "a=ice-ufrag:"),
        "webrtcbin started honouring ice-restart: the same peer's answer will now look \
         like a new peer's (see webrtc::answer_from)"
    );

    // The new transport: another SDP session with new ICE credentials...
    assert_ne!(session(fresh), session(launch));
    assert_ne!(
        sdp_value(fresh, "a=ice-ufrag:"),
        sdp_value(launch, "a=ice-ufrag:")
    );
    // ...and nothing else a client has to act on.
    for same in [
        "a=fingerprint:",
        "a=setup:",
        "a=group:BUNDLE ",
        "a=sctp-port:",
    ] {
        assert_eq!(sdp_value(fresh, same), sdp_value(launch, same), "{same}");
    }
    assert_eq!(sdp_values(fresh, "a=mid:"), sdp_values(launch, "a=mid:"));
    assert_eq!(sdp_values(fresh, "m="), sdp_values(launch, "m="));
    // The same MediaStream: a client that wired the first offer's track keeps it.
    assert!(!sdp_msids(launch).is_empty());
    assert_eq!(sdp_msids(fresh), sdp_msids(launch));
}

/// The relay can deliver one frame the displaced page had already sent. Its answer must
/// not bind the transport built for the new page: the new page's own answer would then
/// read as yet another peer and cost a second transport and a third offer.
#[test]
fn an_answer_the_displaced_peer_had_sent_costs_no_transport() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("stale");
    let _a = first_attach(&mut host);
    let stale = SignalMsg::answer(video_sdp(&host, "answer", 0).to_string(), Some(PcId::Video));

    let mut b = Peer::new();
    request_offers(&mut host);
    // Up to the replacement: the new transport's offer has not reached B yet.
    let replaced = pump(&mut host, &mut b, Duration::from_secs(10), |h, _| {
        h.replaced.contains(&PcId::Video)
    });
    assert!(
        replaced,
        "the new peer's answer did not replace the transport"
    );
    host.inbound(stale.clone());
    let up = pump(&mut host, &mut b, Duration::from_secs(20), |_, p| {
        streaming(p)
    });
    assert!(up, "the new peer never streamed: {}", describe(&b));

    // And late, once the new peer streams: not a newer peer either.
    host.inbound(stale);
    pump(&mut host, &mut b, Duration::from_secs(1), |_, _| false);
    let mut replaced = host.replaced.clone();
    replaced.sort_by_key(|pc| *pc as usize);
    assert_eq!(
        replaced,
        [PcId::Video, PcId::Audio],
        "a stale answer cost a transport"
    );
    assert!(input_reaches_host(&mut host, &mut b));
}

/// A client's recovery can ask for an ICE restart in the gap between its answer to the
/// old transport's offer and the new transport's first offer. Forcing an offer out of a
/// transport that has no caps yet gives one with no stream in it, and the real offer
/// then never comes.
#[test]
fn a_restart_request_before_the_new_transport_has_offered_is_absorbed() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("gap");
    let _a = first_attach(&mut host);

    let mut b = Peer::new();
    request_offers(&mut host);
    let replaced = pump(&mut host, &mut b, Duration::from_secs(10), |h, _| {
        h.replaced.contains(&PcId::Video)
    });
    assert!(replaced);
    host.inbound(SignalMsg::RestartIce {
        pc: Some(PcId::Video),
    });
    let up = pump(&mut host, &mut b, Duration::from_secs(20), |_, p| {
        streaming(p)
    });

    assert!(up, "the new peer never streamed: {}", describe(&b));
    let fresh = video_sdp(&host, "offer", 2);
    assert!(
        !sdp_msids(fresh).is_empty(),
        "the new transport's offer names no stream"
    );
    assert!(input_reaches_host(&mut host, &mut b));
}

/// Past the budget a new peer's answer is ignored: no transport, and the peer the
/// session is streaming to keeps its own.
#[test]
fn past_the_replacement_budget_the_current_peer_keeps_the_transport() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("budget");
    host.transports.set_replacement_limit(1);
    let _a = first_attach(&mut host);
    let mut b = attach(&mut host);
    let transport = host.transports.video.webrtc.clone();
    assert_eq!(codes(&host.errors), [], "a takeover within the budget");

    let mut c = Peer::new();
    request_offers(&mut host);
    let b_video = rtp(&b.video);
    pump(&mut host, &mut c, Duration::from_secs(3), |_, _| false);

    assert_eq!(host.replaced.len(), 2, "replaced past the budget");
    assert_eq!(host.transports.video.webrtc, transport);
    assert_eq!(rtp(&c.video), 0);
    assert!(
        rtp(&b.video) > b_video + 30,
        "the current peer lost its stream"
    );
    assert!(input_reaches_host(&mut host, &mut b));
    // Amendment 42: one error per refused answer, to the peer it refused.
    let mut refused = codes(&host.errors);
    refused.sort_by_key(|(_, pc)| *pc as usize);
    let limited = TAKEOVER_RATE_LIMITED.to_string();
    assert_eq!(
        refused,
        [(limited.clone(), PcId::Video), (limited, PcId::Audio)]
    );
    // The peer streaming answers again, still past the budget: it is told nothing.
    request_offers(&mut host);
    pump(&mut host, &mut b, Duration::from_secs(3), |_, _| false);
    assert_eq!(host.errors.len(), 2, "{:?}", codes(&host.errors));
    assert!(input_reaches_host(&mut host, &mut b));

    // The window clears: the refused peer's next request is served like any other.
    host.transports.forget_replacements();
    request_offers(&mut host);
    let up = pump(&mut host, &mut c, Duration::from_secs(20), |_, p| {
        streaming(p)
    });
    assert!(
        up,
        "the refused peer was not served once the window cleared: {}",
        describe(&c)
    );
    assert_eq!(host.replaced.len(), 4);
    assert!(input_reaches_host(&mut host, &mut c));
}

/// Twenty takeovers in one session leave one transport's worth of everything.
#[test]
fn twenty_takeovers_leak_nothing() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("leak");
    // Twenty takeovers in half a minute is what the budget exists to refuse.
    host.transports.set_replacement_limit(usize::MAX);
    let mut current = first_attach(&mut host);
    let mut retired = Vec::new();
    let (mut elements, mut live_threads) = (0, 0);
    for round in 0..20 {
        retired.push(host.transports.video.webrtc.downgrade());
        retired.extend(host.transports.audio_webrtc.as_ref().map(|w| w.downgrade()));
        let next = attach(&mut host);
        current.stop();
        current = next;
        if round == 0 {
            // Past the first takeover, so both counts include a peer being stopped.
            elements = host.pipeline.children().len();
            live_threads = threads();
        }
    }
    assert!(input_reaches_host(&mut host, &mut current));
    assert_eq!(
        host.replaced.len(),
        40,
        "every takeover replaces both transports once"
    );
    let leaked = retired.iter().filter(|w| w.upgrade().is_some()).count();
    assert_eq!(leaked, 0, "retired webrtcbins still alive");
    assert_eq!(
        host.pipeline.children().len(),
        elements,
        "the encode pipeline grew"
    );
    // A leaked transport keeps its webrtcbin, ICE and RTCP threads: several per takeover.
    assert!(
        threads() < live_threads + 19,
        "threads grew from {live_threads} to {} over 19 takeovers",
        threads()
    );
    assert_eq!(host.bus_errors, Vec::<String>::new());
}

/// #564: a session a peer connected to gives back the contexts its encode pipeline was
/// handed. `webrtcbin`'s `get-stats`, asked for each time ICE settles, kept the video PC's
/// rtpsession alive past teardown, and an element keeps its contexts until it is
/// disposed: on a Vulkan session, the `GstVulkanDevice`.
#[test]
fn a_streamed_session_gives_back_the_encode_pipelines_contexts() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("contexts");
    // Stands in for the producer's device (`runner::install_vulkan_context_bridge`).
    let device = gst::Bin::new();
    let held = device.downgrade();
    let mut context = gst::Context::new("gst.vulkan.device", true);
    context
        .get_mut()
        .unwrap()
        .structure_mut()
        .set("device", device);
    host.pipeline.set_context(&context);
    drop(context);
    let peer = first_attach(&mut host);
    // A replaced transport too: a second browser takes the session over.
    let taker = attach_as(&mut host, Peer::another_browser());
    drop((peer, taker));
    // The runner's `MetricsHookGuard`.
    host.metrics.clear_hooks();
    drop(host);
    let deadline = Instant::now() + Duration::from_secs(2);
    while held.upgrade().is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        held.upgrade().is_none(),
        "an element of the ended session still holds the encode pipeline's contexts"
    );
}

/// #1914: `VideoTransport::release` sets the video `webrtcbin` to `NULL` ahead of source
/// teardown while the encode pipeline is still `PLAYING`, freeing its process-global
/// `sctp-association-id`. Without locking `webrtc`'s state, the later `encode_pipe`
/// `set_state(NULL)` bounces the stopped `webrtcbin` upward (`NULL -> READY -> PAUSED ->
/// READY -> NULL`), re-opening the same id and closing another session's association that
/// claimed it in the meantime.
#[test]
fn a_released_transport_never_reclaims_another_sessions_sctp_association() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let sctp_id = |webrtc: &gst::Element| -> Option<u32> {
        webrtc
            .downcast_ref::<gst::Bin>()?
            .iterate_recurse()
            .into_iter()
            .flatten()
            .find(|e| e.factory().is_some_and(|f| f.name() == "sctpdec"))
            .map(|e| e.property::<u32>("sctp-association-id"))
    };

    let mut first = Host::start("release-sctp-a");
    let peer_a = first_attach(&mut first);
    let id = sctp_id(&first.transports.video.webrtc).expect("session 1 has an sctpdec");
    drop(peer_a);

    // Step 1 of `runner::stop_source`: release the video transport while `first.pipeline`
    // is still PLAYING.
    first.transports.video.release();
    assert_eq!(
        first.transports.video.webrtc.current_state(),
        gst::State::Null
    );

    // While session 1 tears down its source, session 2 starts up and claims the freed
    // `sctp-association-id` before its peer connects.
    let mut second = Host::start("release-sctp-b");
    let deadline = Instant::now() + Duration::from_secs(5);
    while sctp_id(&second.transports.video.webrtc) != Some(id) {
        assert!(
            Instant::now() < deadline,
            "session 2 never claimed freed sctp-association-id {id} (got {:?})",
            sctp_id(&second.transports.video.webrtc)
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // Step 2 of `runner::run_blocking`: the encode pipeline goes to NULL.
    let _ = first.source.set_state(gst::State::Null);
    let _ = first.pipeline.set_state(gst::State::Null);
    first.transports.audio_pipeline.finish();

    let mut peer_b = Peer::new();
    let up = pump(&mut second, &mut peer_b, Duration::from_secs(5), |_, p| {
        streaming(p)
    });
    assert!(
        up,
        "session 2's peer never streamed after session 1 finished teardown: {} | {}",
        describe(&peer_b),
        describe_host(&second),
    );
    assert!(
        input_reaches_host(&mut second, &mut peer_b),
        "session 2's input channel did not reach the host"
    );
}

/// #1914: `VideoTransport::retire` sets the video `webrtcbin` to `NULL` while its
/// transport bin is still `PLAYING`, then waits for the tail to go idle before setting
/// the bin to `NULL`. Without locking `webrtc`'s state, the bin's `PLAYING -> PAUSED ->
/// READY -> NULL` walk bounces the stopped `webrtcbin` back through `PAUSED`, reclaiming
/// any `sctp-association-id` another session claimed in the meantime.
#[test]
fn a_retired_transport_keeps_its_webrtcbin_locked_at_null() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("retire-sctp");
    let _peer_a = first_attach(&mut host);
    let old_webrtc = host.transports.video.webrtc.clone();
    let old_bin = old_webrtc
        .parent()
        .and_then(|p| p.downcast::<gst::Bin>().ok())
        .expect("video webrtcbin lives in a transport bin");

    // A take-over retires the old video transport (`VideoTransport::retire`) and replaces
    // it with a fresh one.
    let _peer_b = attach(&mut host);
    assert_ne!(
        old_webrtc, host.transports.video.webrtc,
        "take-over must replace the video transport"
    );
    assert_eq!(old_webrtc.current_state(), gst::State::Null);
    assert!(
        old_webrtc.is_locked_state(),
        "retired webrtcbin must be state-locked so its bin's shutdown cannot bounce it \
         back through PAUSED"
    );
    // Verify the lock prevents the parent bin from bouncing `old_webrtc` back up to
    // PAUSED, the exact transition `GstBin::change_state(PLAYING -> PAUSED)` triggers on
    // an unlocked NULL child during `self.bin.set_state(Null)`.
    let _ = old_bin.set_state(gst::State::Paused);
    let bounced = old_webrtc.current_state();
    let _ = old_bin.set_state(gst::State::Null);
    assert_eq!(
        bounced,
        gst::State::Null,
        "parent bin transition bounced retired webrtcbin out of NULL to {bounced:?}"
    );
}

/// Evidence, not a gate: what the wire carries across a takeover, one line per SDP.
/// `cargo test wire_evidence -- --ignored --nocapture`
#[test]
#[ignore = "prints the offers and answers of a takeover"]
fn wire_evidence() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("wire");
    let _a = first_attach(&mut host);
    let first_cert = dtls_certificate(&host.transports.video.webrtc);
    let _b = attach(&mut host);
    for (n, (what, pc, sdp)) in host.wire.iter().enumerate() {
        eprintln!("WIRE {n} {what} {pc}: {}", sdp_facts(sdp));
    }
    eprintln!(
        "WIRE the replaced video transport presents the same DTLS certificate: {}",
        first_cert.is_some() && first_cert == dtls_certificate(&host.transports.video.webrtc)
    );
}

/// The PEM a webrtcbin's DTLS transport presents.
fn dtls_certificate(webrtc: &gst::Element) -> Option<String> {
    let t = webrtc.emit_by_name::<Option<glib::Object>>("get-transceiver", &[&0i32])?;
    let sender = t.property::<Option<glib::Object>>("sender")?;
    let transport = sender.property::<Option<glib::Object>>("transport")?;
    transport.property::<Option<String>>("certificate")
}

/// A second browser takes a streaming session over. Its certificate is its own, and the
/// host hears it only because its answer's fingerprint is that certificate's.
#[test]
fn a_takeover_by_a_peer_with_its_own_certificate_reaches_the_host() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("own-cert");
    let _a = first_attach(&mut host);

    let mut b = attach_as(&mut host, Peer::another_browser());

    assert_ne!(
        sdp_value(&last_answer(&host, PcId::Video), "a=fingerprint:"),
        sdp_value(video_sdp(&host, "answer", 0), "a=fingerprint:"),
        "the second peer answered with the first one's certificate"
    );
    let mut replaced = host.replaced.clone();
    replaced.sort_by_key(|pc| *pc as usize);
    assert_eq!(replaced, [PcId::Video, PcId::Audio]);
    assert!(
        input_reaches_host(&mut host, &mut b),
        "a peer with a certificate of its own, truthfully advertised, is not heard"
    );
    assert_eq!(host.bus_errors, Vec::<String>::new());
    assert_eq!(fingerprint_warnings("own-cert"), Vec::<&str>::new());
}

/// The host checks an answer's `a=fingerprint` against the certificate the peer presents
/// in DTLS (webrtcbin, GStreamer 1.28.5 on). A peer that fails it is still sent media, and
/// nothing it sends is heard: no input channel, no RTCP. If this fails the check is gone,
/// and the fingerprint `webrtc::answer_from` tells peers apart by authenticates nothing.
#[test]
fn a_peer_whose_fingerprint_is_not_its_certificates_gets_video_and_no_input_channel() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("forged");
    host.munge_answer = Some(with_another_certificate);
    let mut peer = Peer::new();
    let video = pump(&mut host, &mut peer, Duration::from_secs(20), |_, p| {
        rtp(&p.video) > 30
    });
    assert!(
        video,
        "outbound media must not wait on the fingerprint: {}",
        describe(&peer)
    );
    let reported = pump(&mut host, &mut peer, Duration::from_secs(20), |_, _| {
        fingerprint_warnings("forged").len() >= 2
    });
    assert!(reported, "no warning: {}", describe(&peer));
    assert!(
        !input_reaches_host(&mut host, &mut peer),
        "the host heard a peer whose answer names a certificate it did not present"
    );
    assert!(
        peer.video.channel.lock().unwrap().is_none(),
        "the input channel opened to a peer whose answer names a certificate it did not present"
    );
    assert_eq!(
        fingerprint_warnings("forged"),
        ["video", "audio"],
        "each transport says once that its peer failed the check"
    );
}

/// A failed check is reported every 60 s, and an honest peer taking the session over ends
/// it (#641).
#[test]
fn a_failed_fingerprint_check_is_reported_until_an_honest_peer_takes_over() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("forged-then-honest");
    let (_forged, first) = reported_forged_peer(&mut host);
    let none = Vec::<String>::new();
    assert_eq!(
        fingerprint_reports(&mut host, first + Duration::from_secs(59)),
        none
    );
    assert_eq!(
        fingerprint_reports(&mut host, first + Duration::from_secs(60)),
        ["video", "audio"]
    );

    let mut honest = attach(&mut host);
    assert!(receives_media(&mut host, &mut honest));
    assert_eq!(
        fingerprint_reports(&mut host, first + Duration::from_secs(600)),
        none,
        "an honest peer was reported"
    );
}

/// A WebTransport client taking the session ends the reports at once (#641): the failed
/// peer's transports stay connected and muted, and are sent nothing.
#[test]
fn a_webtransport_takeover_ends_the_fingerprint_reports() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (mut host, media, _wt) = start_webtransport("forged-wt");
    let (mut forged, first) = reported_forged_peer(&mut host);

    let _client = media
        .attach(false, Duration::ZERO)
        .expect("the WebTransport hello is accepted");
    assert!(host.transports.take_from_webrtc(&host.sig_tx));
    pump(&mut host, &mut forged, Duration::from_secs(1), |_, _| false);

    assert!(host_connected(&host.transports.video.webrtc));
    assert!(host_audio_connected(&host));
    assert_eq!(
        fingerprint_reports(&mut host, first + Duration::from_secs(600)),
        Vec::<String>::new(),
        "a displaced peer is still reported as sent the stream"
    );
}

/// A failed peer that leaves is not reported once the host's connection to it is gone,
/// though the session goes on (#641).
#[test]
fn a_failed_peer_that_leaves_is_not_reported_again() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("forged-leaves");
    let (forged, first) = reported_forged_peer(&mut host);

    forged.stop();
    // Consent lapses 30 s after the peer goes.
    let connected =
        |h: &Host| host_connected(&h.transports.video.webrtc) || host_audio_connected(h);
    let deadline = Instant::now() + Duration::from_secs(60);
    while connected(&host) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!connected(&host), "the host still reads the peer connected");

    assert_eq!(
        fingerprint_reports(&mut host, first + Duration::from_secs(600)),
        Vec::<String>::new(),
        "a peer that left is still reported as sent the stream"
    );
}

/// One tick that reads a failed check reports nothing; the next one does (#641).
#[test]
fn a_failed_fingerprint_check_is_reported_on_the_second_tick_that_reads_it() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("forged-ticks");
    host.munge_answer = Some(with_another_certificate);
    let mut peer = Peer::new();
    let up = pump(&mut host, &mut peer, Duration::from_secs(20), |h, p| {
        rtp(&p.video) > 30
            && rtp(&p.audio) > 10
            && host_connected(&h.transports.video.webrtc)
            && host_audio_connected(h)
    });
    assert!(up, "{}", describe(&peer));

    let now = Instant::now();
    assert_eq!(fingerprint_tick(&mut host, now), Vec::<String>::new());
    assert_eq!(fingerprint_tick(&mut host, now), ["video", "audio"]);
}

/// An adopted runtime keeps the previous viewer's transports until the new viewer answers,
/// the audio one also when the adoption restreamed the video. A check that viewer failed is
/// not the adopting session's; one its own viewer fails is (#641).
#[test]
fn an_adopting_session_is_not_told_of_the_previous_viewers_failed_check() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    for (tag, restreamed) in [("forged-adopt", false), ("forged-restream", true)] {
        let mut host = Host::start(tag);
        let (_old, first) = reported_forged_peer(&mut host);

        if restreamed {
            let to = host.cfg.stream.clone();
            host.transports.restream(&to).expect("restream");
        }
        host.transports.adopted();
        assert!(host_audio_connected(&host), "{tag}");
        assert_eq!(
            host_connected(&host.transports.video.webrtc),
            !restreamed,
            "{tag}"
        );
        assert_eq!(
            fingerprint_reports(&mut host, first + Duration::from_secs(600)),
            Vec::<String>::new(),
            "{tag}: the previous viewer's failed check was reported to the adopting session"
        );

        request_offers(&mut host);
        reported_forged_peer(&mut host);
    }
}

/// The runner's own loop puts the reports on the session's trace lane (#641).
#[test]
fn the_runner_traces_a_failed_fingerprint_check() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::start("forged-runner", Duration::from_secs(600));
    session.munge_answer = Some(with_another_certificate);
    let mut peer = Peer::new();
    let mut told = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while told.len() < 2 && Instant::now() < deadline {
        session.pump(&mut peer, Duration::from_millis(50), |_, _| false);
        while let Ok((id, event)) = session.diagnostics.try_recv() {
            if event.payload["kind"] == "fingerprint_mismatch" {
                assert_eq!(id, session.id);
                assert_eq!(event.event, "webrtc.remote_description_failed");
                told.push(event.payload["pc"].as_str().expect("pc").to_string());
            }
        }
    }
    told.sort();
    assert_eq!(told, ["audio", "video"], "{}", describe(&peer));
}

/// A transport built for a takeover reports a failed check as the launch one does, and
/// the honest peer it displaced was never reported (#577).
#[test]
fn a_takeover_by_a_peer_that_fails_the_fingerprint_check_is_reported() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("forged-takeover");
    let _a = first_attach(&mut host);

    host.munge_answer = Some(with_another_certificate);
    request_offers(&mut host);
    let mut b = Peer::new();
    let reported = pump(&mut host, &mut b, Duration::from_secs(20), |_, _| {
        fingerprint_warnings("forged-takeover").len() >= 2
    });
    assert!(reported, "no warning: {}", describe(&b));
    pump(&mut host, &mut b, Duration::from_secs(1), |_, _| false);

    let mut replaced = host.replaced.clone();
    replaced.sort_by_key(|pc| *pc as usize);
    assert_eq!(replaced, [PcId::Video, PcId::Audio]);
    assert_eq!(
        fingerprint_warnings("forged-takeover"),
        ["video", "audio"],
        "each replacement transport says once that its peer failed the check"
    );
    assert_eq!(host.bus_errors, Vec::<String>::new());
}

/// An answer naming a certificate nobody holds. With no peer behind it, it stands for
/// another browser's answer; a peer that connects behind it is shut out by the host.
fn with_another_certificate(sdp: String) -> String {
    with_fingerprint(&sdp, &format!("sha-256 {}", ["AB"; 32].join(":")))
}

/// `sdp` with every `a=fingerprint` naming `fingerprint`.
fn with_fingerprint(sdp: &str, fingerprint: &str) -> String {
    sdp.lines()
        .map(|l| match l.starts_with("a=fingerprint:") {
            true => format!("a=fingerprint:{fingerprint}"),
            false => l.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\r\n")
        + "\r\n"
}

/// An answer as another peer connection of the same process would have written it: other
/// ICE credentials, the same certificate.
fn with_other_ice(sdp: &str) -> String {
    sdp.replace("a=ice-ufrag:", "a=ice-ufrag:x")
}

/// The last answer the host was handed for `pc`.
fn last_answer(host: &Host, pc: PcId) -> String {
    host.wire
        .iter()
        .rev()
        .find(|(what, on, _)| *what == "answer" && *on == pc)
        .map(|(_, _, sdp)| sdp.clone())
        .unwrap_or_else(|| panic!("no {pc} answer on the wire"))
}

/// A page answered the old transports' offers and went away: each PC has a new transport
/// whose offer nobody will answer.
fn abandon_a_takeover(host: &mut Host) {
    for pc in [PcId::Video, PcId::Audio] {
        let sdp = with_other_ice(&last_answer(host, pc));
        host.inbound(SignalMsg::answer(sdp, Some(pc)));
    }
    assert_eq!(host.replaced, [PcId::Video, PcId::Audio]);
}

/// Does `pipeline` reach NULL within `within`? A state change that blocks is left behind
/// on its own thread.
fn stops_within(pipeline: &gst::Pipeline, within: Duration) -> bool {
    let pipeline = pipeline.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = pipeline.set_state(gst::State::Null);
        let _ = tx.send(());
    });
    rx.recv_timeout(within).is_ok()
}

/// Counts the frames the source hands to the encode pipeline.
fn source_frames(host: &Host) -> Arc<AtomicU64> {
    let frames = Arc::new(AtomicU64::new(0));
    let count = frames.clone();
    let sink = host
        .source
        .iterate_sinks()
        .into_iter()
        .next()
        .and_then(Result::ok)
        .expect("the source's interpipesink");
    sink.static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            count.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
    frames
}

/// A transport nobody answers holds the encode chain's RTP until its peer connects. The
/// source must not end up waiting on that: it could then be neither stopped nor swapped.
#[test]
fn a_new_transport_nobody_answers_does_not_hold_the_source() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("abandoned");
    let _a = first_attach(&mut host);
    let frames = source_frames(&host);

    abandon_a_takeover(&mut host);

    std::thread::sleep(Duration::from_millis(500));
    let before = frames.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        frames.load(Ordering::Relaxed) > before + 15,
        "the source stalled behind a transport nobody answered"
    );
    let audio = host.transports.audio_webrtc.clone().expect("audio PC");
    let audio_pipeline = audio
        .parent()
        .and_downcast::<gst::Pipeline>()
        .expect("audio pipeline");
    assert!(
        stops_within(&audio_pipeline, Duration::from_secs(2)),
        "the audio pipeline did not stop behind a transport nobody answered"
    );
    assert!(
        stops_within(&host.source, Duration::from_secs(2)),
        "the source did not stop behind a transport nobody answered"
    );
}

/// The session's audio capture, once it runs.
fn audio_capture(host: &Host) -> gst::Element {
    let capture = host
        .transports
        .audio_pipeline
        .as_ref()
        .expect("audio pipeline")
        .iterate_elements()
        .into_iter()
        .filter_map(Result::ok)
        .find(|e| e.factory().is_some_and(|f| f.name() == "audiotestsrc"))
        .expect("the audio capture");
    let (_, state, _) = capture.state(gst::ClockTime::from_seconds(5));
    assert_eq!(state, gst::State::Playing, "the audio capture never ran");
    capture
}

/// What `pulsesrc` posts when its server goes away under it.
fn sound_server_lost(capture: &gst::Element) {
    gst::element_error!(
        capture,
        gst::ResourceError::Failed,
        ("Disconnected: Connection terminated")
    );
}

/// What `f` logs on this thread. The audio bus handler logs on the thread that posts.
fn logged(f: impl FnOnce()) -> String {
    crate::test_log::logged(f).join("\n")
}

/// The session's sound server as its end sees it. Nothing here can count on a
/// PulseAudio-protocol server, so this one keeps what it found when it was stopped, and a
/// capture still running then reports the loss as `pulsesrc` does.
struct SoundServer {
    capture: gst::Element,
    /// The capture's state, and whether the audio bus still took a message.
    at_stop: Arc<Mutex<Option<(gst::State, bool)>>>,
}

impl crate::session::teardown::Sidecar for SoundServer {
    fn server_uri(&self) -> String {
        "unix:/nonexistent/native".into()
    }
    fn socket_dir(&self) -> std::path::PathBuf {
        "/nonexistent".into()
    }
    fn adopt_budget(&mut self, _: crate::session::teardown::RetryBudget) {}
    fn stop(&mut self) {
        let mut seen = self.at_stop.lock().unwrap();
        if seen.is_some() {
            return;
        }
        let state = self.capture.current_state();
        // A flushing bus refuses a post. This message is no warning or error, so the
        // handler drops it unlogged: its 60 s rate limit, which can hide the error below
        // on a bus that does report, has no part in the answer.
        let probe = gst::message::Application::new(gst::Structure::new_empty("probe"));
        let reporting = self
            .capture
            .parent()
            .and_downcast::<gst::Pipeline>()
            .and_then(|audio| audio.bus())
            .is_some_and(|bus| bus.post(probe).is_ok());
        *seen = Some((state, reporting));
        if matches!(state, gst::State::Paused | gst::State::Playing) {
            sound_server_lost(&self.capture);
        }
    }
}

/// agent-api.md, amendment 124: the transport release is inside the teardown deadline, so
/// a session end starts the deadline before it lets the transport go.
#[test]
fn a_session_end_starts_its_deadline_before_it_releases_the_transport() {
    use crate::session::source::{AppSource, SessionResources};
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let host = Host::start("deadline-end");
    let res = SessionResources::with_sidecar(
        "takeover-deadline-end",
        Box::new(SoundServer {
            capture: audio_capture(&host),
            at_stop: Arc::new(Mutex::new(None)),
        }),
    );
    let sink = format!("takeover-deadline-end-app-{}", std::process::id());
    let mut source = AppSource::new(&host.cfg, "takeover-deadline-end", &sink, &sink, &res, None)
        .expect("app source");

    let log = logged(|| crate::session::runner::stop_source(&mut source, &host.transports, None));
    crate::session::teardown::forget("takeover-deadline-end");

    let started = log.find("session-end-deadline");
    let released = log.find("session-transport-released");
    assert!(
        matches!((started, released), (Some(started), Some(released)) if started < released),
        "the deadline starts before the transport is released:\n{log}"
    );
}

/// #588: every session end stops the sound server under a capture that is still PLAYING
/// (`session::teardown`, "Audio ordering"), and the capture's report of that read as an
/// audio fault.
#[test]
fn a_session_end_does_not_report_its_sound_server_stopping() {
    use crate::session::source::{AppSource, SessionResources};
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let host = Host::start("audio-end");
    let at_stop = Arc::new(Mutex::new(None));
    let res = SessionResources::with_sidecar(
        "takeover-audio-end",
        Box::new(SoundServer {
            capture: audio_capture(&host),
            at_stop: at_stop.clone(),
        }),
    );
    let sink = format!("takeover-audio-end-app-{}", std::process::id());
    let mut source = AppSource::new(&host.cfg, "takeover-audio-end", &sink, &sink, &res, None)
        .expect("app source");

    let log = logged(|| crate::session::runner::stop_source(&mut source, &host.transports, None));

    // Read out first: a failed assertion that held this lock would poison it for the
    // stops the session's destructors still make.
    let at_stop = *at_stop.lock().unwrap();
    assert!(
        !log.contains("audio-pipeline-message"),
        "the session end logged an audio fault:\n{log}"
    );
    // The log alone could be quiet for another reason: the handler's rate limit, had
    // this pipeline logged anything in the minute before.
    assert_eq!(
        at_stop,
        Some((gst::State::Playing, false)),
        "when the sound server was stopped (capture state, audio bus still reporting): \
         the capture is still up, because taking it down first waits on that server, and \
         its bus reports nothing any more"
    );
}

/// The report itself is as it was: a sound server lost under a live session (#392, #351)
/// still reads as one.
#[test]
fn a_sound_server_lost_under_a_live_session_is_still_reported() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let host = Host::start("audio-lost");
    let capture = audio_capture(&host);

    let log = logged(|| sound_server_lost(&capture));

    assert!(
        log.contains("WARN")
            && log.contains("audio-pipeline-message")
            && log.contains("Disconnected: Connection terminated"),
        "a sound server lost under a live session was not reported:\n{log}"
    );
}

/// The last thing a source stop does is stop its sound server, after the app container
/// (`AppSource::teardown`); this one notes what the session end had done by then.
struct SourceStopWitness {
    emitted: Arc<Mutex<Vec<SessionEvent>>>,
    video: gst::Element,
    /// `(bye already emitted, the video transport's state)`.
    at_stop: Arc<Mutex<Option<(bool, gst::State)>>>,
}

impl crate::session::teardown::Sidecar for SourceStopWitness {
    fn server_uri(&self) -> String {
        "unix:/nonexistent/native".into()
    }
    fn socket_dir(&self) -> std::path::PathBuf {
        "/nonexistent".into()
    }
    fn adopt_budget(&mut self, _: crate::session::teardown::RetryBudget) {}
    fn stop(&mut self) {
        let said_bye = self
            .emitted
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, SessionEvent::Signaling(SignalMsg::Bye)));
        self.at_stop
            .lock()
            .unwrap()
            .get_or_insert((said_bye, self.video.current_state()));
    }
}

/// #753: on a game exit the browser hears `bye`, after the `stopping` row it reads, and the
/// video transport is gone before the source stop. No helper is passed: the sync wait is
/// `warm_steam`'s (#810).
#[test]
fn a_game_exit_says_bye_and_drops_the_video_before_the_source_stops() {
    use crate::session::source::{AppSource, SessionResources};
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let host = Host::start("game-exit");
    let emitted = Arc::new(Mutex::new(Vec::new()));
    let at_stop = Arc::new(Mutex::new(None));
    let res = SessionResources::with_sidecar(
        "takeover-game-exit",
        Box::new(SourceStopWitness {
            emitted: emitted.clone(),
            video: host.transports.video.webrtc.clone(),
            at_stop: at_stop.clone(),
        }),
    );
    let sink = format!("takeover-game-exit-app-{}", std::process::id());
    let mut source = AppSource::new(&host.cfg, "takeover-game-exit", &sink, &sink, &res, None)
        .expect("app source");

    let emit = |e: SessionEvent| emitted.lock().unwrap().push(e);
    crate::session::runner::stop_for_game_exit(&emit, &mut source, &host.transports, None);

    let at_stop = *at_stop.lock().unwrap();
    assert_eq!(
        at_stop,
        Some((true, gst::State::Null)),
        "(bye sent, video state) at the source stop"
    );
    let emitted = emitted.lock().unwrap();
    assert!(
        matches!(
            emitted.as_slice(),
            [
                SessionEvent::StoppingWith("game exited"),
                SessionEvent::Signaling(SignalMsg::Bye)
            ]
        ),
        "emitted {emitted:?}"
    );
}

/// A sound server with nothing to stop.
struct NoSoundServer;

impl crate::session::teardown::Sidecar for NoSoundServer {
    fn server_uri(&self) -> String {
        "unix:/nonexistent/native".into()
    }
    fn socket_dir(&self) -> std::path::PathBuf {
        "/nonexistent".into()
    }
    fn adopt_budget(&mut self, _: crate::session::teardown::RetryBudget) {}
    fn stop(&mut self) {}
}

/// Is the thread that replaces the audio transport (`runner::replace_audio`) alive?
fn audio_replacement_running() -> bool {
    std::fs::read_dir("/proc/self/task").is_ok_and(|tasks| {
        tasks.filter_map(Result::ok).any(|task| {
            std::fs::read_to_string(task.path().join("comm"))
                .is_ok_and(|name| name.trim_end() == "quasar-aud-repl")
        })
    })
}

/// #613: a takeover takes the old audio pipeline to NULL, and `pulsesrc` waits on its
/// sound server on the way: 30 s when that server is frozen. The runner must not wait
/// with it, so a stop is still served; and the stop the worker sees must neither be
/// reported (#588) nor be followed by another build.
#[test]
fn a_takeover_does_not_hold_the_runner_on_an_audio_pipeline_that_will_not_stop() {
    use crate::session::source::{AppSource, SessionResources};
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("audio-held");
    let _first = first_attach(&mut host);
    // Parks the capture's streaming thread, so its pipeline cannot reach NULL until
    // `release` drops: after 10 s at most, so a runner that waits fails and does not hang.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (parked_tx, parked) = std::sync::mpsc::channel::<()>();
    let probe = Mutex::new((held, parked_tx));
    audio_capture(&host).static_pad("src").unwrap().add_probe(
        gst::PadProbeType::BUFFER,
        move |_, _| {
            let probe = probe.lock().unwrap();
            let _ = probe.1.send(());
            let _ = probe.0.recv_timeout(Duration::from_secs(10));
            gst::PadProbeReturn::Ok
        },
    );
    parked
        .recv_timeout(Duration::from_secs(5))
        .expect("the audio capture never reached the probe");
    let old_bus = host
        .transports
        .audio_pipeline
        .as_ref()
        .unwrap()
        .bus()
        .unwrap();

    request_offers(&mut host);
    let mut next = Peer::new();
    let up = pump(&mut host, &mut next, Duration::from_secs(20), |h, p| {
        rtp(&p.video) > 30 && h.replaced.contains(&PcId::Audio)
    });
    assert!(
        up,
        "the peer that took over never got video, or its audio transport was not \
         replaced: {} (host replaced {:?})",
        describe(&next),
        host.replaced
    );
    assert!(
        host.slowest_inbound < Duration::from_secs(3),
        "the takeover held the runner {:?} on the old audio pipeline",
        host.slowest_inbound
    );
    assert!(
        host.transports.audio_webrtc.is_none(),
        "past the bound the new peer gets no audio"
    );
    let probe = gst::message::Application::new(gst::Structure::new_empty("probe"));
    assert!(
        old_bus.post(probe).is_err(),
        "the old audio pipeline still reports while it stops: a session end would log the \
         sound server's stop as a fault (#588)"
    );

    let res = SessionResources::with_sidecar("takeover-audio-held", Box::new(NoSoundServer));
    let sink = format!("takeover-audio-held-app-{}", std::process::id());
    let mut source = AppSource::new(&host.cfg, "takeover-audio-held", &sink, &sink, &res, None)
        .expect("app source");
    let stopping = Instant::now();
    crate::session::runner::stop_source(&mut source, &host.transports, None);
    assert!(
        stopping.elapsed() < Duration::from_secs(3),
        "the stop took {:?}",
        stopping.elapsed()
    );
    assert!(
        audio_replacement_running(),
        "the old audio pipeline was not held through the stop"
    );
    let builds = || {
        let all = super::webrtc_transport::AUDIO_BUILDS.lock().unwrap();
        all.iter().filter(|id| *id == "takeover-audio-held").count()
    };
    let built_before_release = builds();

    drop(release);
    let deadline = Instant::now() + Duration::from_secs(10);
    while audio_replacement_running() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !audio_replacement_running(),
        "the old audio pipeline never stopped once released"
    );
    assert_eq!(
        builds(),
        built_before_release,
        "the takeover's worker built an audio pipeline after the session stopped"
    );
}

/// The session's first transport holds no RTP either while nobody has answered: a source
/// that renegotiates then keeps running and can be stopped. (Held RTP is what
/// `runner::stop_source` releases a transport for first; none is held any more.)
#[test]
fn a_source_that_renegotiates_before_anyone_answered_keeps_running() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let host = Host::start("unanswered-reneg");
    let frames = source_frames(&host);
    std::thread::sleep(Duration::from_millis(800));
    let sink = host.source.iterate_sinks().into_iter().next();
    let sink = sink.and_then(Result::ok).expect("interpipesink");
    sink.static_pad("sink")
        .unwrap()
        .push_event(gst::event::Reconfigure::new());
    std::thread::sleep(Duration::from_millis(500));
    let before = frames.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        frames.load(Ordering::Relaxed) > before + 15,
        "the source stalled behind a transport nobody answered"
    );
    assert!(
        stops_within(&host.source, Duration::from_secs(2)),
        "the source did not stop"
    );
}

/// Hand `peer` the video offer the host has waiting and return its answer, undelivered.
fn answer_to_the_pending_video_offer(host: &mut Host, peer: &mut Peer) -> SignalMsg {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        while let Ok(msg) = host.sig_rx.try_recv() {
            if !host.transports.offer_leaves(&msg) {
                continue;
            }
            if let SignalMsg::Offer { pc, .. } | SignalMsg::Ice { pc, .. } = &msg {
                if pc.unwrap_or_default() == PcId::Video {
                    peer.video.inbound(msg);
                }
            }
        }
        // Its candidates follow the answer and stay queued for the next pump.
        if let Some(SignalMsg::Answer { sdp, .. }) = peer.video.outbound() {
            return SignalMsg::answer(sdp, Some(PcId::Video));
        }
        assert!(Instant::now() < deadline, "the peer never answered");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A page that answered two offers from the old transport has the second answer land on
/// the new one. A browser then answers the new transport's own offer with new ICE
/// credentials and the certificate it had, which must read as that page correcting
/// itself, not as one more peer: one more offer on the same transport, no third.
#[test]
fn a_late_answer_to_the_old_offer_costs_no_second_transport() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("late");
    let _a = first_attach(&mut host);
    // The taking page's two answers to the old transport's offers: the first replaces the
    // transport, the second arrives once the new one has offered.
    let to_old_offer = SignalMsg::answer(
        with_other_ice(&last_answer(&host, PcId::Video)),
        Some(PcId::Video),
    );
    host.inbound(to_old_offer.clone());
    assert_eq!(host.replaced, [PcId::Video]);
    let offered = Instant::now() + Duration::from_secs(10);
    while !super::has_offered(&host.transports.video.webrtc) {
        assert!(Instant::now() < offered, "the new transport never offered");
        std::thread::sleep(Duration::from_millis(10));
    }

    // The page itself answers the new transport's offer: other ICE credentials than the
    // answer above, the same certificate. Its two answers reach the host together, the
    // late one first as it sent them, with no time for the first to finish applying.
    let mut b = Peer::new();
    let to_new_offer = answer_to_the_pending_video_offer(&mut host, &mut b);
    host.inbound(to_old_offer);
    host.inbound(to_new_offer);

    host.inbound(SignalMsg::RestartIce {
        pc: Some(PcId::Audio),
    });
    let up = pump(&mut host, &mut b, Duration::from_secs(20), |_, p| {
        streaming(p)
    });

    assert!(up, "the taking page never streamed: {}", describe(&b));
    assert_eq!(
        host.replaced,
        [PcId::Video, PcId::Audio],
        "the late answer cost a second video transport"
    );
    assert!(input_reaches_host(&mut host, &mut b));
    assert_eq!(host.bus_errors, Vec::<String>::new());
}

/// A size step and an app swap while the page that took the session over is still
/// connecting. Neither may wait on its transport: RTP held there parks the encode chain,
/// and the renegotiation both cause queues behind it with the source's streaming thread.
#[test]
fn a_size_step_and_a_swap_do_not_wait_on_a_transport_nobody_answered() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("midway");
    let _a = first_attach(&mut host);
    abandon_a_takeover(&mut host);
    std::thread::sleep(Duration::from_millis(500));

    host.step_the_size();
    let frames = source_frames(&host);
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        frames.load(Ordering::Relaxed) > 15,
        "the source stalled after a size step with nobody connected"
    );

    assert!(
        host.swap_source("midway-2"),
        "the swapped-out source did not stop with nobody connected"
    );
    let frames = source_frames(&host);
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        frames.load(Ordering::Relaxed) > 15,
        "the swapped-in source is not running"
    );

    // The page arrives after all, and answers the offer that was waiting for it. (No
    // re-offer: after a size step it names another H.264 level, which a webrtcbin peer
    // refuses and a browser does not.)
    let mut b = first_attach(&mut host);
    assert!(input_reaches_host(&mut host, &mut b));
    assert_eq!(host.bus_errors, Vec::<String>::new());
}

/// The same two once the new peer is connected: nothing is left waiting on what the
/// replacement skipped.
#[test]
fn a_size_step_and_a_swap_still_work_on_a_replaced_transport() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("after");
    let _a = first_attach(&mut host);
    let mut b = attach(&mut host);

    host.step_the_size();
    let before = rtp(&b.video);
    pump(&mut host, &mut b, Duration::from_secs(1), |_, _| false);
    assert!(
        rtp(&b.video) > before + 15,
        "the stream stopped at a size step"
    );

    assert!(
        host.swap_source("after-2"),
        "the swapped-out source did not stop"
    );
    let before = rtp(&b.video);
    pump(&mut host, &mut b, Duration::from_secs(1), |_, _| false);
    assert!(rtp(&b.video) > before + 15, "the stream stopped at a swap");
    assert!(input_reaches_host(&mut host, &mut b));
    assert_eq!(host.bus_errors, Vec::<String>::new());
}

/// An answer that is not SDP is handed to nothing. It must not stand for a peer: not on a
/// transport nobody has answered, where the real first answer would then read as a second
/// peer, and not on one that is streaming, where it would cost the peer its transport.
#[test]
fn a_malformed_answer_costs_no_transport() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("malformed");
    let malformed = |sdp: &str| SignalMsg::answer(sdp.to_string(), Some(PcId::Video));
    // Once the transport is waiting for its answer: an empty one then fails to parse.
    let offered = Instant::now() + Duration::from_secs(10);
    while !super::has_offered(&host.transports.video.webrtc) {
        assert!(Instant::now() < offered, "the transport never offered");
        std::thread::sleep(Duration::from_millis(10));
    }
    host.inbound(malformed(""));

    let mut a = first_attach(&mut host);
    assert_eq!(
        host.replaced,
        Vec::<PcId>::new(),
        "the first real answer was taken for a second peer"
    );

    host.inbound(malformed("not sdp"));
    let before = rtp(&a.video);
    pump(&mut host, &mut a, Duration::from_secs(1), |_, _| false);
    assert_eq!(
        host.replaced,
        Vec::<PcId>::new(),
        "a malformed answer replaced a streaming peer's transport"
    );
    assert!(rtp(&a.video) > before + 15, "the stream stopped");
    assert!(input_reaches_host(&mut host, &mut a));
}

/// Holds every replacement's attach still for a while, so the encode chain is certain to
/// push while the new transport is half built. Without it that takes a frame landing in
/// under a millisecond: about one replacement in fifty.
struct AttachPause;

impl AttachPause {
    fn of(ms: u64) -> AttachPause {
        super::webrtc_transport::ATTACH_PAUSE_MS.store(ms, Ordering::Relaxed);
        AttachPause
    }
}

impl Drop for AttachPause {
    fn drop(&mut self) {
        super::webrtc_transport::ATTACH_PAUSE_MS.store(0, Ordering::Relaxed);
    }
}

/// A frame pushed while a replacement transport is being attached must not stop the
/// encode chain. It did when the tail was linked to a transport whose pads were not
/// active yet: the stream ended there, and the new transport never got caps, so it never
/// made its offer either. `QUASAR_REPLACE_ROUNDS` / `QUASAR_ATTACH_PAUSE_MS` for a soak.
#[test]
fn every_replacement_transport_makes_its_offer() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let env = |name: &str| std::env::var(name).ok().and_then(|s| s.parse::<u64>().ok());
    let rounds = env("QUASAR_REPLACE_ROUNDS").unwrap_or(6) as usize;
    let _pause = AttachPause::of(env("QUASAR_ATTACH_PAUSE_MS").unwrap_or(50));
    let mut host = Host::start("offers");
    host.transports.set_replacement_limit(usize::MAX);
    let _a = first_attach(&mut host);
    let answer = last_answer(&host, PcId::Video);
    let encoded = Arc::new(AtomicU64::new(0));
    let count = encoded.clone();
    host.encoder
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            count.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
    let mut silent = Vec::new();
    for round in 0..rounds {
        // Another browser each round: its own certificate and ICE credentials.
        let sdp = answer
            .replace(
                "a=fingerprint:sha-256 ",
                &format!("a=fingerprint:sha-256 {:02X}:", round % 256),
            )
            .replace("a=ice-ufrag:", &format!("a=ice-ufrag:r{round}"));
        host.inbound(SignalMsg::answer(sdp.clone(), Some(PcId::Video)));
        assert_eq!(
            host.replaced.len(),
            round + 1,
            "round {round} did not replace"
        );
        let before = encoded.load(Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !super::has_offered(&host.transports.video.webrtc) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        if !super::has_offered(&host.transports.video.webrtc) {
            let sink = host.transports.video.webrtc.sink_pads();
            silent.push(format!(
                "round {round}: no offer in 2 s; encoder emitted {} buffers meanwhile; \
                 transport sink caps {:?}; state {:?}",
                encoded.load(Ordering::Relaxed) - before,
                sink.first().and_then(|p| p.current_caps()).is_some(),
                host.transports.video.webrtc.current_state(),
            ));
            break;
        }
        // The new transport's own peer answers, so the next round reads as a new one.
        host.inbound(SignalMsg::answer(sdp, Some(PcId::Video)));
        let applied = |h: &Host| {
            h.transports
                .video
                .webrtc
                .property::<Option<gstreamer_webrtc::WebRTCSessionDescription>>(
                    "remote-description",
                )
                .is_some()
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !applied(&host) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(applied(&host), "round {round}: the answer never applied");
    }
    assert_eq!(silent, Vec::<String>::new());
}

/// A whole session on `runner::run_blocking`, with signaling carried by hand: what the
/// runner does on its way out, which the [`Host`] above does not have.
struct Session {
    stop: Arc<std::sync::atomic::AtomicBool>,
    events: mpsc::Receiver<(String, SessionEvent)>,
    /// The droppable trace lane.
    diagnostics: mpsc::Receiver<(String, crate::session::runner::TraceEvent)>,
    /// Rewrites an answer before the host sees it.
    munge_answer: Option<fn(String) -> String>,
    to_host: std::sync::mpsc::Sender<RelaySignal>,
    /// The control-plane session id currently owning this runtime (advances on adoption).
    active_id: String,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Offers the host sent, per PC.
    offers: [usize; 2],
    /// The last answer the peer gave, per PC.
    answers: [Option<String>; 2],
    /// The runner's last word: `Stopped` or `Failed`.
    ended: Option<SessionEvent>,
    /// Every `error` the host sent the client, in order.
    errors: Vec<SignalMsg>,
    /// Nothing the peer says reaches the host.
    mute: bool,
    /// The runner reported `SwapDone`.
    swapped: bool,
    swap: std::sync::mpsc::Sender<crate::session::runner::SwapRequest>,
    display: std::sync::mpsc::Sender<crate::session::runner::DisplayUpdateRequest>,
    adopt: std::sync::mpsc::Sender<crate::session::runner::AdoptRequest>,
    /// The runner's id.
    id: String,
    /// Every event the runner sent, in order.
    log: Vec<SessionEvent>,
    metrics: Arc<SessionMetrics>,
    /// What the control plane stamps on a relayed envelope (amendment 111 R7).
    attachment: Option<String>,
    /// The control-plane connection the relayed messages arrive on.
    control_plane: Arc<()>,
    /// The client is one that declares `transport_failed` and echoes `offer_seq`.
    declares: bool,
    /// The `offer_seq` of every offer the host sent, per PC.
    offer_seqs: [Vec<Option<u64>>; 2],
}

impl Session {
    fn start(tag: &str, idle_timeout: Duration) -> Session {
        Session::start_with(tag, idle_timeout, |_| {})
    }

    fn start_with(
        tag: &str,
        idle_timeout: Duration,
        edit: impl FnOnce(&mut SessionConfig),
    ) -> Session {
        crate::test_log::trace_to_stderr();
        let mut cfg = host_cfg(false);
        cfg.idle_timeout = idle_timeout;
        edit(&mut cfg);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (evt_tx, events) = mpsc::channel(256);
        let (diag_tx, diag_rx) = mpsc::channel(256);
        let diagnostics = DiagnosticEventTx::new(
            diag_tx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );
        let (to_host, sig_rx) = std::sync::mpsc::channel();
        let (swap, swap_rx) = std::sync::mpsc::channel();
        let (display, display_rx) = std::sync::mpsc::channel();
        let (_, capture_rx) = std::sync::mpsc::channel();
        let (adopt, adopt_rx) = std::sync::mpsc::channel();
        let metrics = Arc::new(SessionMetrics::new("smooth", cfg.stream.fps as u32));
        let (id, flag) = (format!("takeover-{tag}"), stop.clone());
        let session_id = id.clone();
        let active_id = id.clone();
        let runner_metrics = metrics.clone();
        let thread = std::thread::spawn(move || {
            crate::session::runner::run_blocking(
                id,
                cfg,
                evt_tx,
                diagnostics,
                flag,
                sig_rx,
                swap_rx,
                display_rx,
                capture_rx,
                runner_metrics,
                adopt_rx,
            )
        });
        Session {
            stop,
            events,
            diagnostics: diag_rx,
            munge_answer: None,
            to_host,
            active_id,
            thread: Some(thread),
            offers: [0; 2],
            answers: [None, None],
            ended: None,
            errors: Vec::new(),
            mute: false,
            swapped: false,
            swap,
            display,
            adopt,
            id: session_id,
            log: Vec::new(),
            metrics,
            attachment: None,
            control_plane: Arc::new(()),
            declares: false,
            offer_seqs: Default::default(),
        }
    }

    fn send_signal(&self, msg: SignalMsg) {
        self.send_signal_for(&self.active_id, msg);
    }

    fn send_signal_for(&self, session_id: &str, msg: SignalMsg) {
        let _ = self.to_host.send(RelaySignal {
            session_id: session_id.to_string(),
            msg,
            attachment_id: self.attachment.clone(),
            connection: Arc::downgrade(&self.control_plane),
        });
    }

    /// Carry signaling between the runner and `peer` until `done` or the deadline.
    fn pump(
        &mut self,
        peer: &mut Peer,
        within: Duration,
        mut done: impl FnMut(&Session, &Peer) -> bool,
    ) -> bool {
        let deadline = Instant::now() + within;
        loop {
            while let Ok((_, event)) = self.events.try_recv() {
                self.log.push(event.clone());
                match event {
                    SessionEvent::Signaling(msg) => {
                        if matches!(msg, SignalMsg::Error { .. }) {
                            self.errors.push(msg);
                            continue;
                        }
                        let pc = match &msg {
                            SignalMsg::Offer { pc, offer_seq, .. } => {
                                self.offers[pc.unwrap_or_default() as usize] += 1;
                                self.offer_seqs[pc.unwrap_or_default() as usize].push(*offer_seq);
                                *pc
                            }
                            SignalMsg::Ice { pc, .. } => *pc,
                            _ => continue,
                        };
                        peer.pc(pc).inbound(msg);
                    }
                    SessionEvent::Stopped { .. }
                    | SessionEvent::Failed(_)
                    | SessionEvent::AppFailed { .. } => self.ended = Some(event),
                    SessionEvent::SwapDone => self.swapped = true,
                    _ => {}
                }
            }
            for id in [PcId::Video, PcId::Audio] {
                while let Some(msg) = peer.pc_mut(id).outbound() {
                    let msg = match msg {
                        SignalMsg::Answer { sdp, .. } => {
                            let sdp = match self.munge_answer {
                                Some(munge) => munge(sdp),
                                None => sdp,
                            };
                            self.answers[id as usize] = Some(sdp.clone());
                            if self.declares {
                                // As the 0.6.9 web client answers (C1, C2).
                                SignalMsg::Answer {
                                    sdp,
                                    pc: Some(id),
                                    offer_seq: self.offer_seqs[id as usize]
                                        .last()
                                        .copied()
                                        .flatten(),
                                    accepts: vec![TRANSPORT_FAILED.to_string()],
                                }
                            } else {
                                SignalMsg::answer(sdp, Some(id))
                            }
                        }
                        SignalMsg::Ice { candidate, .. } => SignalMsg::Ice {
                            candidate,
                            pc: Some(id),
                        },
                        _ => continue,
                    };
                    if self.mute {
                        continue;
                    }
                    self.send_signal(msg);
                }
            }
            if done(self, peer) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A page streams; a second one answers the old transports' offers and goes away. Each
    /// PC is left on a new transport whose offer nobody will answer.
    fn with_an_abandoned_takeover(tag: &str, idle_timeout: Duration) -> Session {
        let mut session = Session::start(tag, idle_timeout);
        let mut a = Peer::new();
        let up = session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p));
        assert!(up, "the first peer never streamed: {}", describe(&a));
        for pc in [PcId::Video, PcId::Audio] {
            let sdp = with_other_ice(session.answers[pc as usize].as_ref().unwrap());
            session.send_signal(SignalMsg::answer(sdp, Some(pc)));
        }
        let replaced = session.pump(&mut a, Duration::from_secs(10), |s, _| s.offers == [2, 2]);
        assert!(
            replaced,
            "offers per PC after the takeover: {:?}",
            session.offers
        );
        // RTP reaches the new transports and parks there.
        session.pump(&mut a, Duration::from_millis(500), |_, _| false);
        session
    }

    /// Wait for the runner's last event and for its thread, which returns only once the
    /// source, the encode pipeline and the audio pipeline are down.
    fn ends_within(&mut self, within: Duration) -> Option<SessionEvent> {
        let mut nobody = Peer::new();
        self.pump(&mut nobody, within, |s, _| {
            s.ended.is_some() && s.thread.as_ref().is_some_and(|t| t.is_finished())
        });
        if self.thread.as_ref().is_some_and(|t| t.is_finished()) {
            let _ = self.thread.take().map(|t| t.join());
        }
        self.thread.is_none().then(|| self.ended.clone()).flatten()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// An answer that refuses its first m-line the way a browser does that cannot decode the
/// session's codec: port 0 and no ICE attributes there. webrtcbin cannot apply it
/// ("media 0 is missing or contains an empty 'ice-ufrag' attribute").
fn refusing_its_first_m_line(answer: &str) -> String {
    let mut section = 0;
    let mut refused_mid = String::new();
    let mut out: Vec<String> = Vec::new();
    for line in answer.lines() {
        if line.starts_with("m=") {
            section += 1;
        }
        if section != 1 {
            out.push(line.to_string());
            continue;
        }
        if let Some(rest) = line.strip_prefix("m=") {
            let mut parts: Vec<&str> = rest.split(' ').collect();
            parts[1] = "0";
            out.push(format!("m={}", parts.join(" ")));
        } else if let Some(mid) = line.strip_prefix("a=mid:") {
            refused_mid = mid.trim().to_string();
            out.push(line.to_string());
        } else if !["a=ice-", "a=fingerprint:", "a=setup:", "a=candidate:"]
            .iter()
            .any(|p| line.starts_with(p))
        {
            out.push(line.to_string());
        }
    }
    let bundle = format!(" {refused_mid}");
    out.iter()
        .map(|l| match l.strip_prefix("a=group:BUNDLE") {
            Some(mids) => format!("a=group:BUNDLE{}", mids.replacen(&bundle, "", 1)),
            None => l.clone(),
        })
        .collect::<Vec<_>>()
        .join("\r\n")
        + "\r\n"
}

impl Session {
    /// A page streams. A second browser takes the session over, and its answer to the new
    /// `refused` transport's offer is one webrtcbin cannot apply.
    fn with_a_takeover_that_cannot_be_applied(tag: &str, refused: PcId) -> Session {
        Session::with_a_takeover_answering(tag, refused, refusing_its_first_m_line)
    }

    /// The same, with the second browser's answer on `pc` made by `answer`.
    fn with_a_takeover_answering(tag: &str, refused: PcId, answer: fn(&str) -> String) -> Session {
        let mut session = Session::start(tag, Duration::from_secs(600));
        let mut a = Peer::new();
        let up = session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p));
        assert!(up, "the first peer never streamed: {}", describe(&a));
        let as_b = |sdp: &str| with_another_certificate(with_other_ice(sdp));
        let answers = session.answers.clone();
        for pc in [PcId::Video, PcId::Audio] {
            let sdp = as_b(answers[pc as usize].as_ref().unwrap());
            session.send_signal(SignalMsg::answer(sdp, Some(pc)));
        }
        let replaced = session.pump(&mut a, Duration::from_secs(10), |s, _| s.offers == [2, 2]);
        assert!(replaced, "offers per PC: {:?}", session.offers);

        let sdp = as_b(&answer(answers[refused as usize].as_ref().unwrap()));
        session.send_signal(SignalMsg::answer(sdp, Some(refused)));
        session.pump(&mut a, Duration::from_secs(2), |s, _| s.ended.is_some());
        session
    }

    /// The session is still there for a peer that can take it: it attaches, streams, and
    /// a stop then ends the session.
    fn serves_the_next_peer_and_stops(&mut self) {
        assert!(
            self.ended.is_none(),
            "an answer the host could not apply ended the session: {:?}",
            self.ended
        );
        let mut next = Peer::new();
        for pc in [PcId::Video, PcId::Audio] {
            self.send_signal(SignalMsg::RestartIce { pc: Some(pc) });
        }
        let up = self.pump(&mut next, Duration::from_secs(20), |_, p| streaming(p));
        assert!(up, "the next peer never streamed: {}", describe(&next));

        self.stop.store(true, Ordering::SeqCst);
        let ended = self.ends_within(Duration::from_secs(10));
        assert!(
            matches!(ended, Some(SessionEvent::Stopped { .. })),
            "the session did not stop: {ended:?}"
        );
    }
}

/// A browser that cannot decode the session's codec takes it over: the takeover is lost,
/// the session is not.
#[test]
fn a_takeover_whose_video_answer_cannot_be_applied_leaves_the_session_running() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::with_a_takeover_that_cannot_be_applied("refused-video", PcId::Video);
    let abandoned = TAKEOVER_ABANDONED.to_string();
    assert_eq!(codes(&session.errors), [(abandoned, PcId::Video)]);
    session.serves_the_next_peer_and_stops();
}

#[test]
fn a_takeover_whose_audio_answer_cannot_be_applied_leaves_the_session_running() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::with_a_takeover_that_cannot_be_applied("refused-audio", PcId::Audio);
    let abandoned = TAKEOVER_ABANDONED.to_string();
    assert_eq!(codes(&session.errors), [(abandoned, PcId::Audio)]);
    session.serves_the_next_peer_and_stops();
}

/// The same answer from the first peer a session ever had still fails the launch, as it
/// does on `develop`: there is no stream to keep. The rejection is the session's failure
/// reason; no takeover `error` is sent.
#[test]
fn a_first_answer_that_cannot_be_applied_still_fails_the_launch() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::start("refused-launch", Duration::from_secs(600));
    session.mute = true;
    let mut a = Peer::new();
    let answered = session.pump(&mut a, Duration::from_secs(20), |s, _| {
        s.answers[PcId::Video as usize].is_some()
    });
    assert!(answered, "the first peer never answered");
    let sdp = refusing_its_first_m_line(session.answers[PcId::Video as usize].as_ref().unwrap());
    session.send_signal(SignalMsg::answer(sdp, Some(PcId::Video)));

    let ended = session.ends_within(Duration::from_secs(10));
    assert!(
        matches!(&ended, Some(SessionEvent::Failed(reason)) if reason.contains("rejected the remote answer")),
        "the launch did not fail: {ended:?}"
    );
    assert_eq!(
        codes(&session.errors),
        [],
        "a launch transport is no takeover"
    );
}

/// `sdp` as a client that writes its own SDP might send it: no `a=fingerprint`.
fn without_fingerprint(sdp: &str) -> String {
    sdp.lines()
        .filter(|l| !l.starts_with("a=fingerprint:"))
        .collect::<Vec<_>>()
        .join("\r\n")
        + "\r\n"
}

/// A second client sends `restart_ice` and then an answer that names no peer, while the
/// first streams on the launch transport (#591). The answer is refused; the first keeps
/// its stream and the session its life.
#[test]
fn an_answer_naming_no_peer_from_a_second_client_leaves_the_streaming_peer_alone() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::start("peerless", Duration::from_secs(600));
    let mut a = Peer::new();
    let up = session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p));
    assert!(up, "the first peer never streamed: {}", describe(&a));
    let answer = session.answers[PcId::Video as usize].clone().unwrap();

    // The first peer answers nothing more; the second one's offer is the transport's.
    session.mute = true;
    session.send_signal(SignalMsg::RestartIce {
        pc: Some(PcId::Video),
    });
    let reoffered = session.pump(&mut a, Duration::from_secs(10), |s, _| s.offers[0] == 2);
    assert!(reoffered, "offers per PC: {:?}", session.offers);
    assert!(
        session.ended.is_none(),
        "ended on the re-offer: {:?}",
        session.ended
    );

    let sdp = without_fingerprint(&with_other_ice(&answer));
    session.send_signal(SignalMsg::answer(sdp, Some(PcId::Video)));
    let before = rtp(&a.video);
    session.pump(&mut a, Duration::from_secs(3), |s, _| s.ended.is_some());
    assert!(
        session.ended.is_none(),
        "an answer that names no peer ended the session: {:?}",
        session.ended
    );
    assert!(
        rtp(&a.video) > before + 30,
        "the first peer stopped receiving: {}",
        describe(&a)
    );
    assert_eq!(
        codes(&session.errors),
        [],
        "amendment 43: the client is sent nothing"
    );

    session.stop.store(true, Ordering::SeqCst);
    let ended = session.ends_within(Duration::from_secs(10));
    assert!(
        matches!(ended, Some(SessionEvent::Stopped { .. })),
        "the session did not stop: {ended:?}"
    );
}

/// `answer` with its video m-line refused in a way that leaves ICE, DTLS and BUNDLE
/// alone: `a=inactive`, or port 0.
fn refusing_video(answer: &str, port_zero: bool) -> String {
    let mut section = 0;
    let out = answer
        .lines()
        .map(|line| {
            if line.starts_with("m=") {
                section += 1;
            }
            match (section, line.strip_prefix("m=")) {
                (1, Some(rest)) if port_zero => {
                    let mut parts: Vec<&str> = rest.split(' ').collect();
                    parts[1] = "0";
                    format!("m={}", parts.join(" "))
                }
                (1, None) if !port_zero && ["a=recvonly", "a=sendrecv"].contains(&line) => {
                    "a=inactive".to_string()
                }
                _ => line.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n")
        + "\r\n";
    let video = crate::session::sdp_answer::parse_answer(&out);
    assert!(
        video
            .m_lines
            .first()
            .is_some_and(|m| m.kind == "video" && m.rejected),
        "the video m-line is not refused: {out}"
    );
    out
}

fn video_inactive(answer: &str) -> String {
    refusing_video(answer, false)
}

fn video_at_port_zero(answer: &str) -> String {
    refusing_video(answer, true)
}

/// A taking browser refuses the video m-line in an answer that keeps its ICE and DTLS
/// attributes. The host applies it, and amendment 42 tells the browser the takeover is
/// abandoned; the session keeps running.
#[test]
fn a_takeover_answer_that_refuses_video_is_told_it_is_abandoned() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let shapes = [
        ("inactive-video", video_inactive as fn(&str) -> String),
        ("port0-video", video_at_port_zero),
    ];
    for (tag, refuse) in shapes {
        let mut session = Session::with_a_takeover_answering(tag, PcId::Video, refuse);
        let applied = session.log.iter().any(|e| {
            matches!(e, SessionEvent::Trace { event: "sdp.answer_applied", payload }
                if payload["pc"] == "video" && payload["rejected_count"].as_u64() > Some(0))
        });
        // Measured on 1.28.8: webrtcbin applies both shapes; only the parsed answer tells.
        assert!(applied, "{tag}: the host did not apply the refusing answer");
        let abandoned = TAKEOVER_ABANDONED.to_string();
        assert_eq!(codes(&session.errors), [(abandoned, PcId::Video)], "{tag}");
        session.serves_the_next_peer_and_stops();
    }
}

/// Wait for `host`'s next video offer, hand it to `peer`, and return `peer`'s answer SDP
/// without applying it to `host` yet.
fn capture_video_answer(host: &mut Host, peer: &mut Peer) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got_offer = false;
    while Instant::now() < deadline {
        while let Ok(msg) = host.sig_rx.try_recv() {
            if !host.transports.offer_leaves(&msg) {
                continue;
            }
            if let SignalMsg::Offer { sdp, pc, .. } = &msg {
                let id = pc.unwrap_or_default();
                host.wire.push(("offer", id, sdp.clone()));
                if id == PcId::Video && !got_offer {
                    got_offer = true;
                    peer.pc(*pc).inbound(msg);
                }
            }
        }
        while let Some(msg) = peer.video.outbound() {
            if let SignalMsg::Answer { sdp, .. } = msg {
                return sdp;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("peer never produced a video answer (got_offer={got_offer})");
}

/// Apply `sdp` as a video answer on `host` and wait for webrtcbin's `set-remote-description`
/// promise to confirm it was applied (which runs AFTER `on_confirmed` would have fired).
fn apply_refused_video_answer(host: &mut Host, sdp: String, tag: &str) {
    let (srd_ok_tx, mut srd_ok_rx) = mpsc::unbounded_channel();
    let replaced = host
        .transports
        .inbound(
            SignalMsg::answer(sdp, Some(PcId::Video)),
            &host.sig_tx,
            None,
            Some(&srd_ok_tx),
        )
        .expect("inbound refused video answer");
    assert!(
        replaced.is_none(),
        "{tag}: first answer must not replace the launch transport"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let applied = loop {
        if let Ok(applied) = srd_ok_rx.try_recv() {
            break applied;
        }
        assert!(
            Instant::now() < deadline,
            "{tag}: webrtcbin never applied the refused video answer"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(applied.pc, PcId::Video, "{tag}");
    let parsed = crate::session::sdp_answer::parse_answer(&applied.sdp);
    assert!(
        parsed
            .m_lines
            .iter()
            .any(|m| m.kind == "video" && m.rejected),
        "{tag}: applied answer did not refuse video: {}",
        applied.sdp
    );
}

fn assert_refused_video_answer_leaves_owner_and_webtransport_untouched(
    tag: &str,
    refuse: fn(&str) -> String,
) {
    // 1. Fresh session with no owner yet: a refused video answer leaves the owner unselected
    //    (and ICE failure on that transport starts no idle deadline).
    {
        let mut host = Host::start(&format!("refused-none-{tag}"));
        assert_eq!(host.transports.owner(), Owner::None);
        let mut peer = Peer::new();
        let answer = capture_video_answer(&mut host, &mut peer);
        apply_refused_video_answer(&mut host, refuse(&answer), tag);
        assert_eq!(
            host.transports.owner(),
            Owner::None,
            "{tag}: a refused video answer must not select the session owner"
        );
        let video_id = host.transports.video.id;
        let mut own = host.transports.ownership.lock();
        assert!(
            !own.record_ice_failed(PcId::Video, video_id, Instant::now()),
            "{tag}: unowned transport's ICE failure must not be recorded"
        );
        assert_eq!(
            own.deadline, None,
            "{tag}: unowned transport's ICE failure must not start an idle deadline"
        );
    }

    // 2. WebTransport client owns the session: a refused video answer leaves ownership on the
    //    WT client and does NOT displace or close it (no 4410 / Gone::TakenOver, no
    //    `webrtc_attached`). A subsequent accepted video answer still takes over normally.
    {
        let (mut host, media, _wt) = start_webtransport(&format!("refused-wt-{tag}"));
        let wt = media
            .attach(false, Duration::ZERO)
            .expect("the WebTransport hello is accepted");
        let wt_owner = host.transports.owner();
        assert!(
            matches!(wt_owner, Owner::Wt { left: false, .. }),
            "{tag}: expected WT owner, got {wt_owner:?}"
        );
        assert!(media.attached(), "{tag}: WT client must be attached");
        assert_eq!(wt.gone.get(), None, "{tag}: WT client must not be closed");

        let mut peer = Peer::new();
        let answer = capture_video_answer(&mut host, &mut peer);
        let lines = crate::test_log::logged(|| {
            apply_refused_video_answer(&mut host, refuse(&answer), tag);
        });

        assert_eq!(
            host.transports.owner(),
            wt_owner,
            "{tag}: a refused video answer must leave ownership on the WT client"
        );
        assert_eq!(
            wt.gone.get(),
            None,
            "{tag}: a refused video answer must not close the WT client with 4410"
        );
        assert!(
            media.attached(),
            "{tag}: webrtc_attached must not run for a refused video answer"
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("webtransport-taken-over-by-webrtc")),
            "{tag}: unexpected WT takeover log: {lines:?}"
        );

        // Positive control: a subsequent peer whose answer accepts video DOES take ownership
        // and closes the WT client with 4410 (Gone::TakenOver).
        let _valid = attach_as(&mut host, Peer::another_browser());
        assert_eq!(
            host.transports.owner(),
            Owner::WebRtc(host.transports.video.id),
            "{tag}: accepted video answer must select the new WebRTC owner"
        );
        assert_eq!(
            wt.gone.get(),
            Some(&crate::webtransport::Gone::TakenOver),
            "{tag}: accepted video answer must displace the WT client with 4410"
        );
        assert!(
            !media.attached(),
            "{tag}: accepted video answer must detach the WT client"
        );
    }
}

/// #1781 (amendment 111 §0 / H13): a video answer that refuses the video m-line with port 0
/// must not select the session owner or displace an attached WebTransport client (no 4410).
#[test]
fn a_refused_video_answer_at_port_zero_leaves_owner_and_webtransport_untouched() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    assert_refused_video_answer_leaves_owner_and_webtransport_untouched(
        "port0",
        video_at_port_zero,
    );
}

/// #1781 (amendment 111 §0 / H13): a video answer that refuses the video m-line with
/// `a=inactive` must not select the session owner or displace an attached WebTransport
/// client (no 4410).
#[test]
fn an_inactive_video_answer_leaves_owner_and_webtransport_untouched() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    assert_refused_video_answer_leaves_owner_and_webtransport_untouched("inactive", video_inactive);
}

/// #1781 (amendment 111 H13, "the first answer that does not refuse"): a refused answer
/// does not use up the selection, so the same peer's later accepting answer on the same
/// transport selects the owner and takes the session from the WebTransport client.
#[test]
fn the_same_peers_accepting_answer_after_a_refused_one_selects_the_owner() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    for (tag, refuse) in [
        ("port0", video_at_port_zero as fn(&str) -> String),
        ("inactive", video_inactive),
    ] {
        let (mut host, media, _wt) = start_webtransport(&format!("refused-then-accepted-{tag}"));
        let wt = media
            .attach(false, Duration::ZERO)
            .expect("the WebTransport hello is accepted");
        let mut peer = Peer::new();
        let answer = capture_video_answer(&mut host, &mut peer);
        apply_refused_video_answer(&mut host, refuse(&answer), tag);
        assert!(
            matches!(host.transports.owner(), Owner::Wt { left: false, .. }),
            "{tag}: the refused answer must leave the WT owner"
        );
        let transport = host.transports.video.id;

        // The same peer asks again and answers the new offer without refusing video.
        let peer = attach_as(&mut host, peer);
        assert!(streaming(&peer), "{tag}");
        assert_eq!(
            host.replaced,
            [],
            "{tag}: the same peer must keep its transport"
        );
        assert_eq!(
            host.transports.video.id, transport,
            "{tag}: the same transport answers"
        );
        assert_eq!(
            host.transports.owner(),
            Owner::WebRtc(transport),
            "{tag}: the accepting answer after a refused one must select the owner"
        );
        assert_eq!(
            wt.gone.get(),
            Some(&crate::webtransport::Gone::TakenOver),
            "{tag}: the accepting answer must take the session from the WT client"
        );
    }
}

/// Capture `peer`'s video answer while buffering ICE candidates from both sides so the
/// caller can apply a munged (refused) video answer and still let ICE + DTLS reach
/// `Connected` on the shared BUNDLE transport.
fn capture_video_answer_with_ice(
    host: &mut Host,
    peer: &mut Peer,
) -> (String, Vec<SignalMsg>, Vec<SignalMsg>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got_offer = false;
    let mut host_ice = Vec::new();
    let mut peer_ice = Vec::new();
    while Instant::now() < deadline {
        while let Ok(msg) = host.sig_rx.try_recv() {
            if !host.transports.offer_leaves(&msg) {
                continue;
            }
            match &msg {
                SignalMsg::Offer { sdp, pc, .. } => {
                    let id = pc.unwrap_or_default();
                    host.wire.push(("offer", id, sdp.clone()));
                    if id == PcId::Video && !got_offer {
                        got_offer = true;
                        peer.pc(*pc).inbound(msg);
                    }
                }
                SignalMsg::Ice { pc, .. } if pc.unwrap_or_default() == PcId::Video => {
                    host_ice.push(msg);
                }
                _ => {}
            }
        }
        while let Some(msg) = peer.video.outbound() {
            match msg {
                SignalMsg::Answer { sdp, .. } => return (sdp, host_ice, peer_ice),
                SignalMsg::Ice { candidate, .. } => {
                    peer_ice.push(SignalMsg::Ice {
                        candidate,
                        pc: Some(PcId::Video),
                    });
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("peer never produced a video answer (got_offer={got_offer})");
}

/// Replay buffered video ICE candidates and pump until `host`'s video PC reaches
/// `Connected` (or return false at timeout).
fn connect_video_pc(
    host: &mut Host,
    peer: &mut Peer,
    host_ice: Vec<SignalMsg>,
    peer_ice: Vec<SignalMsg>,
) -> bool {
    for msg in host_ice {
        peer.video.inbound(msg);
    }
    for msg in peer_ice {
        host.inbound(msg);
    }
    pump(host, peer, Duration::from_secs(10), |h, _| {
        h.transports
            .video
            .webrtc
            .property::<gstreamer_webrtc::WebRTCPeerConnectionState>("connection-state")
            == gstreamer_webrtc::WebRTCPeerConnectionState::Connected
    })
}

/// Count `GstForceKeyUnit` upstream events (`resize::force_idr`) delivered to `encoder`'s
/// src pad from any thread (including `webrtcbin`'s `connection-state` thread).
fn count_forced_idrs(encoder: &gst::Element) -> Arc<AtomicU64> {
    let count = Arc::new(AtomicU64::new(0));
    let seen = count.clone();
    encoder.static_pad("src").expect("encoder src").add_probe(
        gst::PadProbeType::EVENT_UPSTREAM,
        move |_, info| {
            if info
                .event()
                .and_then(|e| e.structure())
                .is_some_and(|s| s.name() == "GstForceKeyUnit")
            {
                seen.fetch_add(1, Ordering::SeqCst);
            }
            gst::PadProbeReturn::Ok
        },
    );
    count
}

/// #1781 round 2 (amendment 111 §0 / H13): a WebRTC video transport whose peer refused the
/// video m-line (port 0 or `a=inactive`) on the session's original offer while WebTransport
/// owns the session must not touch the shared encoder — no ABR claim/take-over, no forced
/// IDR, and no tail open even once ICE/DTLS reaches `Connected`. When the same peer later
/// answers with video accepted, normal behaviour resumes on the same transport.
#[test]
fn a_refused_first_answer_never_touches_encoder_until_same_peer_accepts() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    for (tag, refuse) in [
        ("port0", video_at_port_zero as fn(&str) -> String),
        ("inactive", video_inactive),
    ] {
        let name = format!("refused-first-enc-{tag}");
        let session_id = format!("takeover-{name}");
        let (mut host, media, _wt) = start_webtransport(&name);
        let wt = media
            .attach(false, Duration::ZERO)
            .expect("the WebTransport hello is accepted");
        (media.rate().expect("WT ABR rate").start)();
        let wt_owner = host.transports.owner();
        let wt_abr_owner = host.metrics.abr_owner();
        assert!(
            matches!(wt_owner, Owner::Wt { left: false, .. }),
            "{tag}: expected WT owner, got {wt_owner:?}"
        );
        assert_ne!(
            wt_abr_owner, 0,
            "{tag}: WT ABR loop must own the encoder before the refusing peer answers"
        );

        let forced_idrs = count_forced_idrs(&host.encoder);
        let abr_claimed = Arc::new(AtomicBool::new(false));
        let hit = abr_claimed.clone();
        super::abr_glue::start_pause::arm(
            &session_id,
            super::abr_glue::start_pause::Step::BeforeClaim,
            move || {
                hit.store(true, Ordering::SeqCst);
            },
        );

        let mut peer = Peer::new();
        let (answer, host_ice, peer_ice) = capture_video_answer_with_ice(&mut host, &mut peer);
        let transport = host.transports.video.id;
        let idrs_before = forced_idrs.load(Ordering::SeqCst);
        apply_refused_video_answer(&mut host, refuse(&answer), tag);
        let connected = connect_video_pc(&mut host, &mut peer, host_ice, peer_ice);
        assert!(
            connected,
            "{tag}: refusing peer's PC must still reach Connected on its data-channel BUNDLE"
        );
        // Settle briefly so any deferred encoder probe or ABR callback would have fired.
        std::thread::sleep(Duration::from_millis(200));

        assert_eq!(
            host.transports.owner(),
            wt_owner,
            "{tag}: refused first answer must leave WT as session owner"
        );
        assert_eq!(
            wt.gone.get(),
            None,
            "{tag}: refused first answer must not close the WT client"
        );
        assert!(
            media.attached(),
            "{tag}: WT client must stay attached after a refused first answer"
        );
        assert_eq!(
            host.metrics.abr_owner(),
            wt_abr_owner,
            "{tag}: refused first answer must not claim/take over the encoder ABR from WT"
        );
        assert!(
            !abr_claimed.load(Ordering::SeqCst),
            "{tag}: abr_glue::start must not be entered for a refusing transport"
        );
        assert!(
            !host.transports.video.sending(),
            "{tag}: refused first answer must not open the RTP tail"
        );
        assert_eq!(
            forced_idrs.load(Ordering::SeqCst),
            idrs_before,
            "{tag}: refused first answer must not force an IDR on the shared encoder"
        );

        // Same peer now answers a fresh offer accepting video: normal behaviour resumes
        // on the same transport — claim ABR, force IDR, open tail, displace WT, stream.
        let peer = attach_as(&mut host, peer);
        assert!(streaming(&peer), "{tag}: peer must stream once accepted");
        assert_eq!(
            host.replaced,
            [],
            "{tag}: the same peer must keep its transport"
        );
        assert_eq!(
            host.transports.video.id, transport,
            "{tag}: the same transport must serve the accepting answer"
        );
        assert_eq!(
            host.transports.owner(),
            Owner::WebRtc(transport),
            "{tag}: accepting answer must select WebRTC owner"
        );
        assert_eq!(
            wt.gone.get(),
            Some(&crate::webtransport::Gone::TakenOver),
            "{tag}: accepting answer must displace the WT client"
        );
        assert!(
            abr_claimed.load(Ordering::SeqCst),
            "{tag}: abr_glue::start must run once the same peer accepts video"
        );
        assert_ne!(
            host.metrics.abr_owner(),
            0,
            "{tag}: WebRTC ABR must own the encoder after accepting video"
        );
        assert_ne!(
            host.metrics.abr_owner(),
            wt_abr_owner,
            "{tag}: WebRTC ABR must have taken the encoder from WT"
        );
        assert!(
            host.transports.video.sending(),
            "{tag}: RTP tail must open once the same peer accepts video"
        );
        assert!(
            forced_idrs.load(Ordering::SeqCst) > idrs_before,
            "{tag}: accepting answer on an already-connected transport must force an IDR"
        );
    }
}

/// #1781 round 2: the same encoder-access invariant covers REPLACEMENT transports too. A
/// replacement PC whose peer refuses video (`a=inactive` or port 0) and reaches `Connected`
/// must neither claim ABR, force an IDR, nor open its tail.
#[test]
fn a_refused_replacement_answer_never_opens_tail_forces_idr_or_claims_abr() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    for (tag, refuse) in [
        ("inactive", video_inactive as fn(&str) -> String),
        ("port0", video_at_port_zero),
    ] {
        let name = format!("refused-repl-enc-{tag}");
        let session_id = format!("takeover-{name}");
        let mut host = Host::start(&name);
        let _first = first_attach(&mut host);
        let first_id = host.transports.video.id;
        assert!(host.transports.video.sending(), "{tag}: first peer sending");
        assert_ne!(host.metrics.abr_owner(), 0, "{tag}: first peer claimed ABR");

        // Second browser triggers replacement of the video transport.
        let mut peer_b = Peer::another_browser();
        request_offers(&mut host);
        let trigger = capture_video_answer(&mut host, &mut peer_b);
        let replaced = host
            .transports
            .inbound(
                SignalMsg::answer(trigger, Some(PcId::Video)),
                &host.sig_tx,
                None,
                None,
            )
            .expect("new peer triggers replacement");
        assert_eq!(
            replaced,
            Some(PcId::Video),
            "{tag}: new peer must replace video transport"
        );
        let repl_id = host.transports.video.id;
        assert_ne!(
            repl_id, first_id,
            "{tag}: replacement gets a new transport id"
        );
        assert_eq!(
            host.metrics.abr_owner(),
            0,
            "{tag}: replace_video resets ABR owner to 0 before the replacement peer accepts"
        );

        let forced_idrs = count_forced_idrs(&host.encoder);
        let abr_claimed = Arc::new(AtomicBool::new(false));
        let hit = abr_claimed.clone();
        super::abr_glue::start_pause::arm(
            &session_id,
            super::abr_glue::start_pause::Step::BeforeClaim,
            move || {
                hit.store(true, Ordering::SeqCst);
            },
        );

        // Fresh peer on the replacement transport answers refusing video and connects ICE.
        let mut peer_b = Peer::another_browser();
        let (answer, host_ice, peer_ice) = capture_video_answer_with_ice(&mut host, &mut peer_b);
        let idrs_before = forced_idrs.load(Ordering::SeqCst);
        apply_refused_video_answer(&mut host, refuse(&answer), tag);
        let connected = connect_video_pc(&mut host, &mut peer_b, host_ice, peer_ice);
        assert!(
            connected,
            "{tag}: refusing replacement PC must reach Connected on its data-channel BUNDLE"
        );
        std::thread::sleep(Duration::from_millis(200));

        assert_ne!(
            host.transports.owner(),
            Owner::WebRtc(repl_id),
            "{tag}: refusing replacement must not become session owner"
        );
        assert_eq!(
            host.metrics.abr_owner(),
            0,
            "{tag}: refusing replacement must not claim the encoder ABR"
        );
        assert!(
            !abr_claimed.load(Ordering::SeqCst),
            "{tag}: abr_glue::start must not be entered for a refusing replacement transport"
        );
        assert!(
            !host.transports.video.sending(),
            "{tag}: refusing replacement must not open the RTP tail"
        );
        assert_eq!(
            forced_idrs.load(Ordering::SeqCst),
            idrs_before,
            "{tag}: refusing replacement must not force an IDR on the shared encoder"
        );

        // Positive control: a third browser accepting video replaces it, claims ABR, and streams.
        let peer_c = attach_as(&mut host, Peer::another_browser());
        assert!(streaming(&peer_c), "{tag}: third peer must stream");
        assert!(
            abr_claimed.load(Ordering::SeqCst),
            "{tag}: accepting replacement must enter abr_glue::start"
        );
        assert_ne!(
            host.metrics.abr_owner(),
            0,
            "{tag}: accepting replacement must claim ABR"
        );
        assert!(
            host.transports.video.sending(),
            "{tag}: accepting replacement must open the tail"
        );
        assert!(
            forced_idrs.load(Ordering::SeqCst) > idrs_before,
            "{tag}: accepting replacement must force an IDR"
        );
    }
}

/// #1781 S1: when a WebTransport viewer owns ABR, replacing the WebRTC video transport for
/// a new (refusing) peer must not reset the shared encoder (`reset_to_launch`), drop WT's
/// ABR ownership/hooks, or overwrite the encoder bitrate or published setpoint.
#[test]
fn a_refusing_replacement_while_wt_owns_abr_leaves_encoder_and_owner_untouched() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    for (tag, refuse) in [
        ("inactive", video_inactive as fn(&str) -> String),
        ("port0", video_at_port_zero),
    ] {
        let name = format!("refused-repl-wt-abr-{tag}");
        let (mut host, media, _wt) = start_webtransport(&name);
        let wt = media
            .attach(false, Duration::ZERO)
            .expect("the WebTransport hello is accepted");
        (media.rate().expect("WT ABR rate").start)();
        let wt_owner = host.transports.owner();
        let wt_abr_owner = host.metrics.abr_owner();
        assert!(
            matches!(wt_owner, Owner::Wt { left: false, .. }),
            "{tag}: expected WT owner, got {wt_owner:?}"
        );
        assert_ne!(wt_abr_owner, 0, "{tag}: WT must own ABR");
        assert_eq!(
            host.metrics.hooks_armed(),
            (true, true),
            "{tag}: WT drain and window hooks must be armed"
        );

        // Move the encoder and published setpoint off launch (2000 → 1000 kbps) so any
        // `reset_to_launch` or `arm()` setpoint overwrite is immediately observable.
        let adapted_kbps = 1_000u32;
        let launch_kbps = host.cfg.stream.bitrate_kbps;
        assert_ne!(adapted_kbps, launch_kbps, "{tag}: need distinct bitrate");
        host.encoder.set_property("bitrate", adapted_kbps * 1000);
        host.metrics.set_abr_setpoint(adapted_kbps);
        assert_eq!(host.encoder.property::<u32>("bitrate"), adapted_kbps * 1000);

        // First WebRTC peer refuses video on the original transport (records its identity
        // in `negotiation[Video]` without displacing WT).
        let mut peer_a = Peer::new();
        let answer_a = capture_video_answer(&mut host, &mut peer_a);
        apply_refused_video_answer(&mut host, refuse(&answer_a), tag);
        let first_id = host.transports.video.id;

        // Second browser sends an answer → triggers `NewPeer` → `replace_video`.
        let mut peer_b_trigger = Peer::another_browser();
        request_offers(&mut host);
        let trigger = capture_video_answer(&mut host, &mut peer_b_trigger);
        let replaced = host
            .transports
            .inbound(
                SignalMsg::answer(trigger, Some(PcId::Video)),
                &host.sig_tx,
                None,
                None,
            )
            .expect("new peer triggers replacement");
        assert_eq!(
            replaced,
            Some(PcId::Video),
            "{tag}: second peer must trigger video transport replacement"
        );
        assert_ne!(
            host.transports.video.id, first_id,
            "{tag}: replacement must build a new video transport"
        );

        // Immediately after `replace_video` (before any answer on the replacement): WT's
        // ABR ownership, hooks, encoder bitrate, and setpoint must all be untouched.
        assert_eq!(
            host.metrics.abr_owner(),
            wt_abr_owner,
            "{tag}: replace_video must leave WT as ABR owner"
        );
        assert_eq!(
            host.metrics.hooks_armed(),
            (true, true),
            "{tag}: replace_video must not drop WT's ABR hooks"
        );
        assert_eq!(
            host.encoder.property::<u32>("bitrate"),
            adapted_kbps * 1000,
            "{tag}: replace_video must not write the launch bitrate while WT owns ABR"
        );
        assert_eq!(
            host.metrics.drain_window(Instant::now()).abr_setpoint_kbps,
            Some(f64::from(adapted_kbps)),
            "{tag}: replace_video must not overwrite WT's live abr_setpoint"
        );

        // The replacement peer now answers refusing video and connects ICE: still no
        // encoder disturbance.
        let forced_idrs = count_forced_idrs(&host.encoder);
        let idrs_before = forced_idrs.load(Ordering::SeqCst);
        let mut peer_b = Peer::another_browser();
        let (answer_b, host_ice, peer_ice) = capture_video_answer_with_ice(&mut host, &mut peer_b);
        apply_refused_video_answer(&mut host, refuse(&answer_b), tag);
        assert!(
            connect_video_pc(&mut host, &mut peer_b, host_ice, peer_ice),
            "{tag}: refusing replacement PC must reach Connected"
        );
        std::thread::sleep(Duration::from_millis(200));

        assert_eq!(
            host.transports.owner(),
            wt_owner,
            "{tag}: WT must remain session owner"
        );
        assert_eq!(wt.gone.get(), None, "{tag}: WT client must stay open");
        assert_eq!(
            host.metrics.abr_owner(),
            wt_abr_owner,
            "{tag}: refusing replacement must leave WT as ABR owner"
        );
        assert_eq!(
            host.encoder.property::<u32>("bitrate"),
            adapted_kbps * 1000,
            "{tag}: refusing replacement must leave WT's encoder bitrate untouched"
        );
        assert!(!host.transports.video.sending(), "{tag}: tail stays gated");
        assert_eq!(
            forced_idrs.load(Ordering::SeqCst),
            idrs_before,
            "{tag}: refusing replacement must not force an IDR"
        );
    }
}

/// #1781 S1 positive control: when the retiring WebRTC transport's own ABR loop owns the
/// encoder, `replace_video` still resets the encoder back to its launch operating point
/// and clears ABR ownership/hooks.
#[test]
fn a_webrtc_owned_replacement_still_resets_the_encoder_to_launch() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("webrtc-owned-reset");
    let _first = first_attach(&mut host);
    let first_abr_owner = host.metrics.abr_owner();
    assert_ne!(first_abr_owner, 0, "first WebRTC peer must own ABR");
    assert_eq!(host.metrics.hooks_armed(), (true, true));

    // Move the encoder off launch (2000 → 1000 kbps) as if the retiring WebRTC ABR loop
    // had stepped it down.
    let adapted_kbps = 1_000u32;
    let launch_kbps = host.cfg.stream.bitrate_kbps;
    assert_ne!(adapted_kbps, launch_kbps);
    host.encoder.set_property("bitrate", adapted_kbps * 1000);
    host.metrics.set_abr_setpoint(adapted_kbps);
    assert_eq!(host.encoder.property::<u32>("bitrate"), adapted_kbps * 1000);

    // Second browser triggers `replace_video` while the retiring WebRTC loop owns ABR.
    let mut peer_b = Peer::another_browser();
    request_offers(&mut host);
    let trigger = capture_video_answer(&mut host, &mut peer_b);
    let replaced = host
        .transports
        .inbound(
            SignalMsg::answer(trigger, Some(PcId::Video)),
            &host.sig_tx,
            None,
            None,
        )
        .expect("new peer triggers replacement");
    assert_eq!(replaced, Some(PcId::Video));

    assert_eq!(
        host.metrics.abr_owner(),
        0,
        "WebRTC-owned replacement must clear ABR owner to 0"
    );
    assert_eq!(
        host.metrics.hooks_armed(),
        (false, false),
        "WebRTC-owned replacement must clear the retiring loop's hooks"
    );
    assert_eq!(
        host.encoder.property::<u32>("bitrate"),
        launch_kbps * 1000,
        "WebRTC-owned replacement must write the launch bitrate back to the encoder"
    );
    assert_eq!(
        host.metrics.drain_window(Instant::now()).abr_setpoint_kbps,
        Some(f64::from(launch_kbps)),
        "WebRTC-owned replacement must publish the launch setpoint"
    );

    // Accepting peer on the replacement transport claims ABR and streams cleanly.
    let peer_b = attach_as(&mut host, Peer::another_browser());
    assert!(streaming(&peer_b));
    assert_ne!(host.metrics.abr_owner(), 0);
    assert_ne!(host.metrics.abr_owner(), first_abr_owner);
}

/// Amendments 42 and 43 together: a peer-less answer on a transport that replaced another
/// and has a peer is dropped without a word, not reported as an abandoned takeover.
#[test]
fn a_peerless_answer_on_a_taken_over_transport_is_dropped_without_an_error() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::start("peerless-taken", Duration::from_secs(600));
    let mut a = Peer::new();
    let up = session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p));
    assert!(up, "the first peer never streamed: {}", describe(&a));
    for pc in [PcId::Video, PcId::Audio] {
        session.send_signal(SignalMsg::RestartIce { pc: Some(pc) });
    }
    let mut b = Peer::new();
    let up = session.pump(&mut b, Duration::from_secs(20), |_, p| streaming(p));
    assert!(up, "the taking peer never streamed: {}", describe(&b));
    let answer = session.answers[PcId::Video as usize].clone().unwrap();
    let offers = session.offers[PcId::Video as usize];

    session.mute = true;
    session.send_signal(SignalMsg::RestartIce {
        pc: Some(PcId::Video),
    });
    let reoffered = session.pump(&mut b, Duration::from_secs(10), |s, _| {
        s.offers[PcId::Video as usize] > offers
    });
    assert!(reoffered, "offers per PC: {:?}", session.offers);
    session.send_signal(SignalMsg::answer(
        without_fingerprint(&with_other_ice(&answer)),
        Some(PcId::Video),
    ));
    let before = rtp(&b.video);
    session.pump(&mut b, Duration::from_secs(3), |s, _| s.ended.is_some());
    assert!(session.ended.is_none(), "ended: {:?}", session.ended);
    assert!(
        rtp(&b.video) > before + 30,
        "the taking peer stopped receiving: {}",
        describe(&b)
    );
    assert_eq!(
        codes(&session.errors),
        [],
        "amendment 43: the client is sent nothing"
    );

    session.stop.store(true, Ordering::SeqCst);
    let ended = session.ends_within(Duration::from_secs(10));
    assert!(
        matches!(ended, Some(SessionEvent::Stopped { .. })),
        "the session did not stop: {ended:?}"
    );
}

/// The page that took the session over went away before answering. The operator's stop
/// must still end the session: terminal event, and the runner off its thread.
#[test]
fn an_abandoned_takeover_does_not_keep_the_session_from_stopping() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::with_an_abandoned_takeover("stop", Duration::from_secs(600));

    session.stop.store(true, Ordering::SeqCst);

    let ended = session.ends_within(Duration::from_secs(15));
    assert!(
        matches!(ended, Some(SessionEvent::Stopped { .. })),
        "the session did not stop: {ended:?}"
    );
}

/// The same, left alone: the idle reap ends it.
#[test]
fn an_abandoned_takeover_is_reaped_when_idle() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::with_an_abandoned_takeover("reap", Duration::from_secs(8));

    let ended = session.ends_within(Duration::from_secs(30));
    assert!(
        matches!(&ended, Some(SessionEvent::Failed(reason)) if reason.starts_with("idle:")),
        "the session was not reaped: {ended:?}"
    );
}

/// A peer that vanishes leaves the host's ICE `connected` until consent lapses, 30 s later
/// (measured on 1.28.8, no `disconnected` in between). True once `host`'s video transport
/// reads `failed`.
fn video_ice_fails(host: &Host) -> bool {
    let deadline = Instant::now() + Duration::from_secs(45);
    let failed = || {
        host.transports
            .video
            .webrtc
            .property::<gstreamer_webrtc::WebRTCICEConnectionState>("ice-connection-state")
            == gstreamer_webrtc::WebRTCICEConnectionState::Failed
    };
    while !failed() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    failed()
}

/// #1781: a transport whose ICE failed after the runner last read it, and that a takeover
/// retires before the next read, still starts the failure-held deadline.
#[test]
fn a_failure_is_read_from_the_transport_a_takeover_retires() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("retire-failed");
    let a = first_attach(&mut host);
    a.stop();
    assert!(video_ice_fails(&host), "the host's ICE never failed");
    assert_eq!(
        host.transports.failure_since(),
        None,
        "nothing has read it yet"
    );

    for pc in [PcId::Video, PcId::Audio] {
        let sdp = with_other_ice(&last_answer(&host, pc));
        host.inbound(SignalMsg::answer(sdp, Some(pc)));
    }

    assert_eq!(host.replaced, [PcId::Video, PcId::Audio]);
    assert!(
        host.transports.failure_since().is_some(),
        "the retired transport's failure was lost with it"
    );
}

/// #1839, `protocol/signaling.md` §Mid-session reconnection. The first copies of the
/// transports' candidates reached nobody and the host knows none of the client's, so only the
/// client can start the connection. Each offer it asks for is followed by the candidates
/// again, the end-of-candidates message too, each once however often it asks.
#[test]
fn a_later_offer_is_followed_by_the_transports_candidates_again() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("candidates-again");
    let mut peer = Peer::new();
    // Every candidate is lost, both ways; the offers and the answers arrive.
    let gathered = pump_with(
        &mut host,
        &mut peer,
        Duration::from_secs(10),
        false,
        |h, _| {
            h.ice
                .iter()
                .all(|pc| pc.iter().any(|c| c.candidate.is_empty()))
        },
    );
    assert!(
        gathered,
        "the host never finished gathering: {:?}",
        host.ice
    );
    // The peer's last ones too.
    pump_with(
        &mut host,
        &mut peer,
        Duration::from_secs(1),
        false,
        |_, _| false,
    );
    assert_eq!(rtp(&peer.video), 0, "nothing connects without a candidate");
    let lost = host.ice.clone();
    let once = lost.clone().map(|pc| {
        pc.into_iter().fold(Vec::new(), |mut once, c| {
            if !once.contains(&c) {
                once.push(c);
            }
            once
        })
    });

    request_offers(&mut host);
    let up = pump(&mut host, &mut peer, Duration::from_secs(20), |_, p| {
        streaming(p)
    });
    assert!(
        up,
        "no media from the candidates sent again: {}",
        describe(&peer)
    );
    request_offers(&mut host);
    let pcs = [PcId::Video as usize, PcId::Audio as usize];
    let want = pcs.map(|pc| [&lost[pc][..], &once[pc][..], &once[pc][..]].concat());
    // Until the second offers and what follows them are out.
    pump(&mut host, &mut peer, Duration::from_secs(20), |h, _| {
        pcs.iter().all(|&pc| h.ice[pc].len() >= want[pc].len())
    });

    for pc in pcs {
        assert_eq!(
            host.ice[pc], want[pc],
            "PC {pc}: each candidate again, once per offer"
        );
    }
}

/// #1781 Must 2: the video m-line is read from the description webrtcbin holds. A duplicate
/// answer keeping video never reaches webrtcbin (the transport is `stable`), so a peer that
/// refused video, connected over the bundled data channel, still holds the deadline.
#[test]
fn a_duplicate_answer_keeping_video_leaves_the_deadline_armed() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("dup-refused");
    let a = first_attach(&mut host);
    a.stop();
    assert!(video_ice_fails(&host), "the host's ICE never failed");
    host.transports.note_failures();
    assert!(host.transports.failure_since().is_some(), "not armed");

    // A second page takes over, refusing video; ICE and DTLS come up for its data channel.
    host.munge_answer = Some(|a: String| {
        if a.contains("m=video") {
            video_inactive(&a)
        } else {
            a
        }
    });
    request_offers(&mut host);
    let mut b = Peer::new();
    let connected = |h: &Host| {
        let webrtc = &h.transports.video.webrtc;
        webrtc.property::<gstreamer_webrtc::WebRTCPeerConnectionState>("connection-state")
            == gstreamer_webrtc::WebRTCPeerConnectionState::Connected
    };
    let up = pump(&mut host, &mut b, Duration::from_secs(20), |h, _| {
        connected(h)
    });
    assert!(up, "the refusing peer never connected: {}", describe(&b));
    assert_eq!(host.replaced.first(), Some(&PcId::Video));
    // Past the keyframe that opens the tail to it.
    pump(&mut host, &mut b, Duration::from_secs(2), |_, _| false);
    host.transports.note_failures();
    assert!(
        host.transports.failure_since().is_some(),
        "no video route yet"
    );

    host.munge_answer = None;
    let duplicate = last_answer(&host, PcId::Video).replacen("a=inactive", "a=recvonly", 1);
    assert_eq!(
        host.transports
            .video
            .webrtc
            .property::<gstreamer_webrtc::WebRTCSignalingState>("signaling-state"),
        gstreamer_webrtc::WebRTCSignalingState::Stable,
        "the duplicate-answer gate drops it"
    );
    host.inbound(SignalMsg::answer(duplicate, Some(PcId::Video)));
    pump(&mut host, &mut b, Duration::from_secs(1), |_, _| false);
    host.transports.note_failures();
    assert!(
        host.transports.failure_since().is_some(),
        "an answer webrtcbin never took ended the deadline"
    );
}

/// #1781 through the runner: the peer vanishes, its video transport's ICE fails and is
/// logged once, and the session ends a window after the failure although a takeover
/// replaced the transport since.
#[test]
fn a_failed_transport_ends_the_session_a_window_after_the_failure() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let window = Duration::from_secs(10);
    let mut session = Session::start("ice-failed", window);
    // A 0.6.9 control plane stamps this pre-amendment-111 client's answers too (B3).
    session.attachment = Some("att-old".into());
    let mut a = Peer::new();
    let up = session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p));
    assert!(up, "the first peer never streamed: {}", describe(&a));
    let said = || {
        crate::test_log::warnings()
            .iter()
            .filter(|l| l.contains("transport-ice-failed") && l.contains("video PC"))
            .count()
    };
    let before = said();
    a.stop();
    // Nobody answers the takeover's new transports.
    session.mute = true;
    let mut nobody = Peer::new();
    let failed = session.pump(&mut nobody, Duration::from_secs(45), |_, _| said() > before);
    assert!(failed, "the runner never logged the failure");
    let failed_at = Instant::now();
    session.pump(&mut nobody, Duration::from_secs(4), |_, _| false);
    for pc in [PcId::Video, PcId::Audio] {
        let sdp = with_other_ice(session.answers[pc as usize].as_ref().unwrap());
        session.send_signal(SignalMsg::answer(sdp, Some(pc)));
    }

    let reaped = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.log
            .iter()
            .any(|e| matches!(e, SessionEvent::StoppingFor("idle_timeout")))
    });
    let after = failed_at.elapsed();
    assert!(reaped, "the session was not reaped: {:?}", session.ended);
    assert_eq!(
        session.offers[PcId::Video as usize],
        2,
        "the takeover's transport offered"
    );
    // The takeover 4 s after the failure would have given its transport a window of its own.
    // The lower bound allows the runner's 100 ms tick and this pump's polling.
    assert!(
        after + Duration::from_millis(500) >= window && after < window + Duration::from_secs(2),
        "reaped {after:?} after the failure"
    );
    assert_eq!(said(), before + 1, "the failure is logged once");
    let ended = session.ends_within(Duration::from_secs(15));
    assert!(
        matches!(&ended, Some(SessionEvent::Failed(reason)) if reason.starts_with("idle:")),
        "{ended:?}"
    );
    // Amendment 111 H2: a client that declared nothing is never sent a report.
    assert!(
        !session
            .log
            .iter()
            .any(|e| matches!(e, SessionEvent::TransportFailed { .. })),
        "a transport_failed for a client that never declared it"
    );
}

/// #1795 through the runner: nobody ever connects, so the reap sends no ordinary `stopping`
/// and the session ends as a failed launch.
#[test]
fn a_session_nobody_connected_to_is_reaped_as_a_failed_launch() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::start("never-connected", Duration::from_secs(3));
    session.mute = true;
    let ended = session.ends_within(Duration::from_secs(30));
    assert!(
        matches!(
            &ended,
            Some(SessionEvent::AppFailed { reason, reason_code, .. })
                if reason == "idle: transport never established"
                    && *reason_code == crate::session::runner::REASON_CLIENT_NEVER_CONNECTED
        ),
        "{ended:?}"
    );
    assert!(
        !session.log.iter().any(|e| matches!(
            e,
            SessionEvent::Stopping | SessionEvent::StoppingFor(_) | SessionEvent::StoppingWith(_)
        )),
        "a `stopping` went out first: {:?}",
        session.log
    );
    // The manager relays this one only to a control plane that keeps the `failed` (#1862).
    // That it precedes the teardown itself is
    // `an_adopting_session_nobody_connects_to_is_reaped_as_a_failed_launch`'s to show.
    let at = |what: fn(&SessionEvent) -> bool| session.log.iter().position(what);
    let stopping = at(|e| matches!(e, SessionEvent::StoppingUnconnected));
    assert!(
        stopping.is_some() && stopping < at(|e| matches!(e, SessionEvent::AppFailed { .. })),
        "no `StoppingUnconnected` before the failure: {:?}",
        session.log
    );
}

/// The session's first transport, never answered by anyone: a stop ends it on `develop`
/// too, and still does.
#[test]
fn a_session_nobody_answered_stops() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::start("unanswered", Duration::from_secs(600));
    session.mute = true;
    let mut nobody = Peer::new();
    let offered = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.offers == [1, 1]
    });
    assert!(offered, "offers per PC: {:?}", session.offers);
    session.pump(&mut nobody, Duration::from_millis(800), |_, _| false);

    session.stop.store(true, Ordering::SeqCst);

    let ended = session.ends_within(Duration::from_secs(15));
    assert!(
        matches!(ended, Some(SessionEvent::Stopped { .. })),
        "the session did not stop: {ended:?}"
    );
}

/// Amendment 92 (#1005): a reload inside the peer-rejoin grace rejoins its own live session.
/// The page's peer connections close, the reloaded page recreates them and sends `restart_ice`
/// for each, and the same session continues with media and input on the new peer's transports.
#[test]
fn a_reload_inside_the_peer_rejoin_grace_rejoins_the_same_session() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::start("rejoin-attach", Duration::from_secs(600));
    let mut a = Peer::new();
    assert!(
        session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)),
        "the first peer never streamed: {}",
        describe(&a)
    );
    // The page reloads: its peer connections close, so the host sees the `"input"`
    // DataChannel's association end.
    close_as_a_browser(&mut session, &mut a);
    // The reloaded page mints a token for the same session, opens a new socket and recreates
    // its peer connections, sending one `restart_ice` for each inside the grace.
    let mut b = Peer::new();
    for pc in [PcId::Video, PcId::Audio] {
        session.send_signal(SignalMsg::RestartIce { pc: Some(pc) });
    }
    let up = session.pump(&mut b, Duration::from_secs(20), |_, p| streaming(p));
    assert!(
        up,
        "the reloaded peer never received media: {} (offers {:?})",
        describe(&b),
        session.offers
    );
    assert!(
        session.ended.is_none(),
        "the session ended instead of rejoining: {:?}",
        session.ended
    );
    // The same session: input reaches the host on the rejoined transport...
    let pongs = b.video.pongs.load(Ordering::Relaxed);
    b.video.ping();
    assert!(
        session.pump(&mut b, Duration::from_secs(2), |_, p| {
            p.video.pongs.load(Ordering::Relaxed) > pongs
        }),
        "input never reached the host on the rejoined transport"
    );
    // ...and media resumes.
    let before = rtp(&b.video);
    session.pump(&mut b, Duration::from_millis(400), |_, _| false);
    assert!(
        rtp(&b.video) > before + 10,
        "media stopped after the rejoin: video rtp {before} -> {}",
        rtp(&b.video)
    );

    session.stop.store(true, Ordering::SeqCst);
    let ended = session.pump(&mut b, Duration::from_secs(20), |s, _| s.ended.is_some());
    assert!(ended, "the rejoined session never stopped");
    assert!(
        matches!(session.ended, Some(SessionEvent::Stopped { .. })),
        "the rejoined session did not stop cleanly: {:?}",
        session.ended
    );
    session.thread.take().unwrap().join().unwrap();
}

/// Amendment 92 (#1005): a reload that never comes holds the session for the peer-rejoin
/// grace (ten seconds after the one-second stop-race grace) and only then ends it on today's
/// clean peer-disconnect path, with the exact detail.
#[test]
fn a_reload_that_never_comes_ends_the_session_after_the_peer_rejoin_grace() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::start("rejoin-expire", Duration::from_secs(600));
    let mut a = Peer::new();
    assert!(
        session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)),
        "the first peer never streamed: {}",
        describe(&a)
    );
    close_as_a_browser(&mut session, &mut a);
    // Nobody rejoins. Today's end used to arrive about a second after the association died;
    // amendment 92 holds the session for ten more seconds first.
    let mut nobody = Peer::new();
    assert!(
        !session.pump(&mut nobody, Duration::from_secs(3), |s, _| s
            .ended
            .is_some()),
        "the session ended without the peer-rejoin grace: {:?}",
        session.ended
    );
    let ended = session.ends_within(Duration::from_secs(20));
    assert!(ended.is_some(), "the session never ended after the grace");
    assert!(
        session
            .log
            .iter()
            .any(|e| matches!(e, SessionEvent::StoppingFor("client_disconnected"))),
        "the grace ends with Stopping first"
    );
    assert!(
        matches!(
            session.ended,
            Some(SessionEvent::Stopped { detail: Some(d), .. })
                if d == "peer disconnected: WebRTC data channel closed"
        ),
        "want stopped with the peer-disconnect detail: {:?}",
        session.ended
    );
}

/// The registry a `Session` with WebTransport attaches its tap to: assigned for the session
/// before the runner starts, so `Tap::attach` finds it assigned on the first transport build
/// (a listener-less test, `TEST_REGISTRY`).
fn webtransport_registry(tag: &str) -> Arc<crate::webtransport::Registry> {
    let registry = Arc::new(crate::webtransport::Registry::default());
    *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());
    registry.assign(
        &format!("takeover-{tag}"),
        "grace-test-token",
        SystemTime::now() + Duration::from_secs(3600),
    );
    registry
}

/// Drives a game exit on the named session's runner: the launch helper that reports one is
/// not installed beside the test binary.
struct ForcedGameExit;

impl ForcedGameExit {
    fn on(session_id: &str) -> ForcedGameExit {
        *crate::session::runner::FORCED_GAME_EXIT
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(session_id.to_string());
        ForcedGameExit
    }
}

impl Drop for ForcedGameExit {
    fn drop(&mut self) {
        *crate::session::runner::FORCED_GAME_EXIT
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Amendment 92 + 39 (#1005): a game exit during the peer-rejoin grace hands the runtime to
/// adoption (`Held`, `held_since`), so the grace's deadline must never send `Stopping` /
/// `Stopped(PEER_DISCONNECT_DETAIL)` and tear down a runtime a new session may adopt inside
/// the grace. Without the clear, the deadline ends the held runtime.
#[test]
fn a_game_exit_during_the_peer_rejoin_grace_never_ends_the_held_runtime() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::start_with("rejoin-held", Duration::from_secs(600), |cfg| {
        cfg.kind = Some(crate::messages::SessionKind::Play);
    });
    let mut a = Peer::new();
    assert!(
        session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)),
        "the first peer never streamed: {}",
        describe(&a)
    );
    close_as_a_browser(&mut session, &mut a);
    // The grace starts after the one-second stop-race grace; it is holding here.
    let mut nobody = Peer::new();
    assert!(
        !session.pump(&mut nobody, Duration::from_secs(3), |s, _| s
            .ended
            .is_some()),
        "the session ended without the peer-rejoin grace: {:?}",
        session.ended
    );
    let _exit = ForcedGameExit::on(&session.id);
    assert!(
        session.pump(&mut nobody, Duration::from_secs(3), |s, _| s
            .log
            .iter()
            .any(|e| matches!(e, SessionEvent::Held))),
        "the game exit never held the runtime: {:?}",
        session.log
    );
    // Past the grace's deadline (~11 s after the association died): the runtime stays held.
    assert!(
        !session.pump(&mut nobody, Duration::from_secs(10), |s, _| s
            .ended
            .is_some()),
        "the grace ended a runtime held for adoption: {:?}",
        session.ended
    );
    assert!(session.ended.is_none());
    assert!(
        !session.log.iter().any(|e| matches!(
            e,
            SessionEvent::Stopping | SessionEvent::StoppingFor(_) | SessionEvent::Stopped { .. }
        )),
        "the grace emitted Stopping/Stopped after Held: {:?}",
        session.log
    );

    drop(_exit);
    session.stop.store(true, Ordering::SeqCst);
    let ended = session.ends_within(Duration::from_secs(10));
    assert!(
        matches!(ended, Some(SessionEvent::Stopped { .. })),
        "the held runtime did not stop: {ended:?}"
    );
}

/// Amendment 92 (#1005): a WebTransport `hello` inside the peer-rejoin grace is a new peer
/// (amendment 92: every attach inside the grace continues the session), so its deadline must
/// not end the session while that client streams. Without the clear, the holder's transport
/// is muted (`take_from_webrtc`) and the session ends "peer disconnected" at the deadline.
#[test]
fn a_webtransport_takeover_inside_the_peer_rejoin_grace_keeps_the_session() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let registry = webtransport_registry("rejoin-wt");
    let mut session = Session::start_with("rejoin-wt", Duration::from_secs(600), |cfg| {
        cfg.webtransport = true;
    });
    let mut a = Peer::new();
    assert!(
        session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)),
        "the first peer never streamed: {}",
        describe(&a)
    );
    let media = {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(media) = registry.media_of(&session.id) {
                break media;
            }
            assert!(
                Instant::now() < deadline,
                "the session's WebTransport tap never registered"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    close_as_a_browser(&mut session, &mut a);
    // The grace starts after the one-second stop-race grace; it is holding here.
    let mut nobody = Peer::new();
    assert!(
        !session.pump(&mut nobody, Duration::from_secs(3), |s, _| s
            .ended
            .is_some()),
        "the session ended without the peer-rejoin grace: {:?}",
        session.ended
    );
    // Inside the grace a WebTransport client sends its `hello`: a new peer.
    let _wt = media
        .attach(false, Duration::ZERO)
        .expect("the WebTransport hello is accepted");
    assert!(media.attached(), "the WebTransport client is not attached");
    // Past the grace's deadline: the client still holds the session.
    assert!(
        !session.pump(&mut nobody, Duration::from_secs(11), |s, _| s
            .ended
            .is_some()),
        "the grace ended the session while its WebTransport client streamed: {:?}",
        session.ended
    );
    assert!(
        session.ended.is_none(),
        "the session ended: {:?}",
        session.ended
    );
    assert!(
        !session.log.iter().any(|e| matches!(
            e,
            SessionEvent::Stopping | SessionEvent::StoppingFor(_) | SessionEvent::Stopped { .. }
        )),
        "the grace emitted Stopping/Stopped after the takeover: {:?}",
        session.log
    );

    session.stop.store(true, Ordering::SeqCst);
    let ended = session.ends_within(Duration::from_secs(10));
    assert!(
        matches!(ended, Some(SessionEvent::Stopped { .. })),
        "the session did not stop: {ended:?}"
    );
}

/// #1781 Must 3 through the runner: the peer vanishes and its ICE failure (which also ends
/// its hold on the media) starts the deadline; a WebTransport client then attaches and
/// leaves between two ticks. It took the media, so the deadline ends and the window runs
/// from its leaving.
#[test]
fn a_webtransport_client_between_ticks_ends_a_failure_held_deadline() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let registry = webtransport_registry("wt-failed");
    let window = Duration::from_secs(10);
    let mut session = Session::start_with("wt-failed", window, |cfg| {
        cfg.webtransport = true;
    });
    let mut a = Peer::new();
    assert!(
        session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)),
        "the first peer never streamed: {}",
        describe(&a)
    );
    let media = {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(media) = registry.media_of(&session.id) {
                break media;
            }
            assert!(Instant::now() < deadline, "the tap never registered");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let said = || {
        crate::test_log::warnings()
            .iter()
            .filter(|l| l.contains("transport-ice-failed") && l.contains("video PC"))
            .count()
    };
    let before = said();
    a.stop();
    session.mute = true;
    let mut nobody = Peer::new();
    let failed = session.pump(&mut nobody, Duration::from_secs(45), |_, _| said() > before);
    assert!(failed, "the runner never logged the failure");
    session.pump(&mut nobody, Duration::from_secs(4), |_, _| false);

    let client = media
        .attach(false, Duration::ZERO)
        .expect("the WebTransport hello is accepted");
    media.detach(client.id);
    let left = Instant::now();

    let reaped = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.log
            .iter()
            .any(|e| matches!(e, SessionEvent::StoppingFor("idle_timeout")))
    });
    let after = left.elapsed();
    assert!(reaped, "the session was not reaped: {:?}", session.ended);
    // The failure's own deadline was 6 s after the client left.
    assert!(
        after + Duration::from_millis(500) >= window && after < window + Duration::from_secs(2),
        "reaped {after:?} after the client left"
    );
    let ended = session.ends_within(Duration::from_secs(15));
    assert!(
        matches!(&ended, Some(SessionEvent::Failed(reason)) if reason.starts_with("idle:")),
        "{ended:?}"
    );
}

/// #1781 finding 1: only an answer webrtcbin applied makes its peer the session's owner. After
/// an adoption nobody owns it; a duplicate the gate drops and an answer webrtcbin refuses
/// leave it so, and the viewer's answer to the next offer takes it.
#[test]
fn an_answer_owns_the_session_only_once_webrtcbin_applied_it() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("owner-confirmed");
    let mut a = first_attach(&mut host);
    let video = host.transports.video.id;
    assert_eq!(host.transports.owner(), Owner::WebRtc(video));
    host.transports.adopted();
    assert_eq!(host.transports.owner(), Owner::None);
    let answer = last_answer(&host, PcId::Video);
    host.inbound(SignalMsg::answer(answer.clone(), Some(PcId::Video)));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(host.transports.owner(), Owner::None, "a dropped duplicate");

    host.inbound(SignalMsg::RestartIce {
        pc: Some(PcId::Video),
    });
    let webrtc = host.transports.video.webrtc.clone();
    let offering = move || {
        webrtc.property::<gstreamer_webrtc::WebRTCSignalingState>("signaling-state")
            == gstreamer_webrtc::WebRTCSignalingState::HaveLocalOffer
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !offering() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(offering(), "no restart offer");
    // One m-line short of the offer: webrtcbin refuses it, and it still names A.
    let short = answer[..answer.rfind("m=").expect("two m-lines")].to_string();
    host.inbound(SignalMsg::answer(short, Some(PcId::Video)));
    std::thread::sleep(Duration::from_millis(500));
    assert!(offering(), "webrtcbin took the short answer");
    assert_eq!(host.transports.owner(), Owner::None, "a refused answer");

    let owned = pump(&mut host, &mut a, Duration::from_secs(10), |h, _| {
        h.transports.owner() == Owner::WebRtc(video)
    });
    assert!(
        owned,
        "the viewer's applied answer did not take the session"
    );
}

/// #1781 Must 1: a WebTransport `hello` accepted while the runner is sleeping inside the
/// 1 s `SCTP_STOP_RACE_GRACE` wait must not have amendment 92's peer-rejoin grace armed
/// behind it (which would reap the live WebTransport client 10 s later).
#[test]
fn a_webtransport_hello_during_the_sctp_stop_race_wait_is_not_reaped() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let registry = webtransport_registry("sctp-race-wt");
    let mut session = Session::start_with("sctp-race-wt", Duration::from_secs(600), |cfg| {
        cfg.webtransport = true;
    });
    let mut a = Peer::new();
    assert!(
        session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)),
        "the first peer never streamed: {}",
        describe(&a)
    );
    let media = {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(media) = registry.media_of(&session.id) {
                break media;
            }
            assert!(
                Instant::now() < deadline,
                "the session's WebTransport tap never registered"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            *crate::session::runner::SCTP_STOP_RACE_HOOK
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    let _guard = HookGuard;
    let (hook_tx, hook_rx) = std::sync::mpsc::channel();
    *crate::session::runner::SCTP_STOP_RACE_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(hook_tx);

    // Abort A's SCTP association and wait until the runner has passed the pre-wait check
    // and entered the 1 s stop-race wait.
    let sent = a.video.abort_sctp();
    let left = session.pump(&mut a, Duration::from_secs(2), |_, _| {
        sent.load(Ordering::SeqCst)
    });
    assert!(left, "the ABORT never left peer A");
    a.stop();
    let mut nobody = Peer::new();
    let in_wait = session.pump(&mut nobody, Duration::from_secs(10), |_, _| {
        hook_rx.try_recv().is_ok()
    });
    assert!(
        in_wait,
        "the runner never entered the 1 s SCTP stop-race wait"
    );

    // Accept a WebTransport hello DURING the 1 s wait.
    let _wt = media
        .attach(false, Duration::ZERO)
        .expect("WebTransport hello during 1 s stop-race wait must be accepted");
    assert!(media.attached(), "WebTransport client is not attached");
    drop(a);

    // Past the 1 s stop-race wait + 10 s peer-rejoin grace: the WT client must survive.
    assert!(
        !session.pump(&mut nobody, Duration::from_secs(13), |s, _| s
            .ended
            .is_some()),
        "a stale SCTP error armed grace over the WT client and reaped the session: {:?}",
        session.ended
    );
    assert!(
        !session.log.iter().any(|e| matches!(
            e,
            SessionEvent::Stopping | SessionEvent::StoppingFor(_) | SessionEvent::Stopped { .. }
        )),
        "grace emitted Stopping/Stopped while WT client streamed: {:?}",
        session.log
    );

    session.stop.store(true, Ordering::SeqCst);
    let ended = session.ends_within(Duration::from_secs(10));
    assert!(
        matches!(ended, Some(SessionEvent::Stopped { .. })),
        "the session did not stop cleanly: {ended:?}"
    );
}

/// #1781 Must 3: a rejected first SDP on a replacement transport must not consume its
/// first-answer ownership transition; a valid second SDP from that peer must take
/// ownership off the retired transport.
#[test]
fn a_rejected_first_answer_does_not_consume_ownership_for_a_valid_second_answer() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("reject-first-apply-second");
    let _a = first_attach(&mut host);
    let launch = host.transports.video.id;
    assert_eq!(host.transports.owner(), Owner::WebRtc(launch));

    // Trigger replacement of the video transport with a new peer identity (Peer B).
    let trigger = with_another_certificate(with_other_ice(&last_answer(&host, PcId::Video)));
    host.inbound(SignalMsg::answer(trigger, Some(PcId::Video)));
    let replacement = host.transports.video.id;
    assert_ne!(replacement, launch, "video transport was not replaced");
    assert_eq!(
        host.transports.owner(),
        Owner::WebRtc(launch),
        "ownership stays on the retired transport until the replacement confirms an answer"
    );

    // Wait for the replacement's offer and let Peer B generate a real valid answer for it.
    let mut b = Peer::another_browser();
    let got_offer = pump(&mut host, &mut b, Duration::from_secs(10), |h, _| {
        h.transports
            .video
            .webrtc
            .property::<gstreamer_webrtc::WebRTCSignalingState>("signaling-state")
            == gstreamer_webrtc::WebRTCSignalingState::HaveLocalOffer
    });
    assert!(got_offer, "replacement transport never made an offer");

    // Extract Peer B's real answer without letting pump() deliver it to the host yet.
    let mut valid_b_answer = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while valid_b_answer.is_none() && Instant::now() < deadline {
        while let Ok(msg) = host.sig_rx.try_recv() {
            if !host.transports.offer_leaves(&msg) {
                continue;
            }
            if let SignalMsg::Offer { pc, .. } = &msg {
                if pc.unwrap_or_default() == PcId::Video {
                    b.pc(*pc).inbound(msg);
                }
            }
        }
        while let Some(msg) = b.video.outbound() {
            if let SignalMsg::Answer { sdp, .. } = msg {
                valid_b_answer = Some(sdp);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let valid_b_answer = valid_b_answer.expect("Peer B never produced a valid answer");

    // First: send a rejected SDP naming Peer B (one m-line short of the offer).
    let short_b = valid_b_answer[..valid_b_answer.rfind("m=").expect("two m-lines")].to_string();
    host.inbound(SignalMsg::answer(short_b, Some(PcId::Video)));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        host.transports
            .video
            .webrtc
            .property::<gstreamer_webrtc::WebRTCSignalingState>("signaling-state"),
        gstreamer_webrtc::WebRTCSignalingState::HaveLocalOffer,
        "webrtcbin must reject the short SDP"
    );
    assert_eq!(
        host.transports.owner(),
        Owner::WebRtc(launch),
        "rejected SDP must not take ownership"
    );

    // Second: send Peer B's valid answer. It must apply and take ownership.
    host.inbound(SignalMsg::answer(valid_b_answer, Some(PcId::Video)));
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.transports.owner() != Owner::WebRtc(replacement) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        host.transports.owner(),
        Owner::WebRtc(replacement),
        "valid second answer after a rejected first must take ownership"
    );
}

/// #1781 Must 5: ICE failure is recorded at the `notify::ice-connection-state` edge with
/// that edge's timestamp (not poll time), so a blocking swap neither extends the idle
/// window nor hides a failure that cleared before the poll ran.
#[test]
fn an_ice_failure_is_timestamped_at_the_notify_edge_and_logs_even_if_cleared_before_poll() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("ice-edge-time");
    let a = first_attach(&mut host);
    let said = || {
        crate::test_log::warnings()
            .iter()
            .filter(|l| l.contains("transport-ice-failed") && l.contains("video PC"))
            .count()
    };
    let before = said();
    a.stop();
    // Wait for real webrtcbin ICE to enter Failed WITHOUT calling note_failures() (no poll).
    assert!(video_ice_fails(&host), "the host's ICE never failed");
    let edge_observed_at = Instant::now();

    // Simulate a blocking container swap delaying the runner's poll by 3 s, during which
    // ICE moved off Failed to Checking before the poll ran.
    std::thread::sleep(Duration::from_secs(3));
    let ownership = host.transports.ownership.clone();
    let poll_at = Instant::now();
    host.transports.note_failed_transports(
        &mut ownership.lock(),
        &(
            crate::session::owner::VideoReading {
                ice: gstreamer_webrtc::WebRTCICEConnectionState::Checking,
                connected: false,
                video_kept: false,
                sending: false,
                stats: None,
            },
            (gstreamer_webrtc::WebRTCICEConnectionState::Checking, false),
        ),
        poll_at,
    );
    assert_eq!(
        said(),
        before + 1,
        "a failure that moved off Failed before the poll must still log transport-ice-failed once"
    );
    let recorded = host
        .transports
        .failure_since()
        .expect("runner must arm the failure deadline from the notify handler's record");
    assert!(
        recorded <= edge_observed_at,
        "failure deadline was stamped at poll time instead of the ICE notify edge ({:?} later)",
        recorded.saturating_duration_since(edge_observed_at)
    );
}

/// #1781 R4 live check: a real streaming `webrtcbin` exposes an advancing video
/// `remote-inbound-rtp` receiver report and a selected candidate pair (`local` and `remote`
/// `address:port`) through `pipeline::read_video_stats`.
#[test]
fn live_video_stats_reads_advancing_rr_and_selected_pair() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("live-rr-stats");
    // Give the in-process test peer realistic video-session RTCP bandwidth and a short
    // regular RR cadence so the test observes two advancing receiver reports in ~2 s
    // rather than waiting on RFC 3550's default 64 kbps bandwidth throttle.
    let mut a = Peer::new();
    if let Some(rtpbin) = a
        .video
        .webrtc
        .downcast_ref::<gst::Bin>()
        .and_then(|b| b.by_name("rtpbin"))
        .and_then(|e| e.downcast::<gst::Bin>().ok())
    {
        rtpbin.connect_element_added(|_, element| {
            if element.factory().is_some_and(|f| f.name() == "rtpsession") {
                element.set_property("bandwidth", 2_000_000.0f64);
                element.set_property("rtcp-min-interval", 500_000_000u64);
            }
        });
    }
    assert!(
        pump(&mut host, &mut a, Duration::from_secs(20), |_, p| {
            streaming(p)
        }),
        "peer never streamed: {}",
        describe(&a)
    );

    // Wait for the first RR sample on the live video webrtcbin.
    let mut first = None;
    let got_first = pump(&mut host, &mut a, Duration::from_secs(15), |h, _| {
        if let Some(stats) = super::read_video_stats(&h.transports.video.webrtc) {
            if let Some(rr) = stats.rr {
                assert!(
                    stats.selected_pair.is_some(),
                    "connected webrtcbin should expose a selected candidate pair"
                );
                let pair = stats.selected_pair.unwrap();
                assert!(
                    pair.local.contains(':') && pair.remote.contains(':'),
                    "expected address:port endpoints, got {pair:?}"
                );
                first = Some(rr);
                return true;
            }
        }
        false
    });
    let first = first.filter(|_| got_first).expect(
        "live streaming video webrtcbin never reported a remote-inbound-rtp receiver report",
    );
    assert!(
        first.has_initial_evidence(),
        "initial RR sample must carry receipt evidence: {first:?}"
    );

    // Wait for a subsequent RR that strictly advances past the first.
    let mut second = None;
    let got_second = pump(&mut host, &mut a, Duration::from_secs(15), |h, _| {
        if let Some(stats) = super::read_video_stats(&h.transports.video.webrtc) {
            if let Some(rr) = stats.rr {
                if rr.advanced_from(&first) {
                    second = Some(rr);
                    return true;
                }
            }
        }
        false
    });
    assert!(
        got_second && second.is_some(),
        "live streaming video webrtcbin RR never advanced past {first:?}"
    );
}

/// Drop outgoing RTCP packets on the peer's video `rtpsession` `send_rtcp_src` pad(s) while
/// keeping ICE connectivity checks and video RTP untouched. Also hooks `rtpbin`
/// `element-added` and `rtpsession` `pad-added` so calling this on a fresh `Peer::new()`
/// before negotiation drops outgoing RTCP from the very first packet (#1781 R6 S3 / A4).
fn drop_peer_video_rtcp(peer: &Peer) -> usize {
    fn hook_rtpsession(elem: &gst::Element) -> usize {
        let mut hooked = 0;
        for pad in elem.src_pads() {
            if pad.name().starts_with("send_rtcp_src") {
                pad.add_probe(
                    gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                    |_pad, _info| gst::PadProbeReturn::Drop,
                );
                hooked += 1;
            }
        }
        elem.connect_pad_added(|_, pad| {
            if pad.name().starts_with("send_rtcp_src") {
                pad.add_probe(
                    gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                    |_pad, _info| gst::PadProbeReturn::Drop,
                );
            }
        });
        hooked
    }

    let mut hooked = 0;
    if let Some(rtpbin) = peer
        .video
        .webrtc
        .downcast_ref::<gst::Bin>()
        .and_then(|b| b.by_name("rtpbin"))
        .and_then(|e| e.downcast::<gst::Bin>().ok())
    {
        let mut iter = rtpbin.iterate_elements();
        while let Ok(Some(elem)) = iter.next() {
            if elem.factory().is_some_and(|f| f.name() == "rtpsession") {
                hooked += hook_rtpsession(&elem);
            }
        }
        rtpbin.connect_element_added(|_, elem| {
            if elem.factory().is_some_and(|f| f.name() == "rtpsession") {
                let _ = hook_rtpsession(elem);
            }
        });
    }
    hooked
}

/// #1781 R5 Item 10 live test 1 / R6 S3 / A4: a non-reporting GStreamer `webrtcbin` peer
/// (outgoing video RTCP dropped from the start via `drop_peer_video_rtcp`, class (b) by
/// construction). Playing for 5 minutes starts no idle deadline and never reaps the session;
/// logs `idle-evidence-rule` `rule=legacy` once.
#[test]
fn live_untuned_peer_plays_5_min_without_starting_deadline() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("live-untuned-5min");
    let mut a = Peer::new();
    // Hook outgoing video RTCP drop before negotiation so the peer is class (b) by
    // construction and never sends a stray RTCP receiver report.
    drop_peer_video_rtcp(&a);
    assert!(
        pump(&mut host, &mut a, Duration::from_secs(20), |_, p| {
            streaming(p)
        }),
        "the first peer never received media: {}",
        describe(&a)
    );
    assert!(
        drop_peer_video_rtcp(&a) > 0,
        "peer rtpsession send_rtcp_src pad must exist"
    );

    // Confirm the untuned peer really produces no video RR on the live webrtcbin.
    pump(&mut host, &mut a, Duration::from_secs(2), |_, _| false);
    let initial = super::read_video_stats(&host.transports.video.webrtc)
        .expect("connected live webrtcbin must yield readable get-stats");
    assert_eq!(
        initial.rr, None,
        "untuned GStreamer peer is expected to produce no video RR block on the harness stream"
    );

    let rtp_before = rtp(&a.video);
    let t0 = Instant::now();
    let idle_window = Duration::from_secs(120);
    let mut reaped = None;
    let lines = crate::test_log::logged(|| {
        // Drive 5 minutes (300 s) of runner reap ticks using real live webrtcbin readings,
        // refreshing live stats every 30 s of simulated time while pumping real media.
        let mut readings = host.transports.readings(t0);
        for secs in 0..=300u64 {
            let now = t0 + Duration::from_secs(secs);
            if secs > 0 && secs.is_multiple_of(60) {
                pump(&mut host, &mut a, Duration::from_millis(250), |_, _| false);
                readings = host.transports.readings(now);
                assert_eq!(
                    readings.0.stats.as_ref().and_then(|s| s.rr.as_ref()),
                    None,
                    "untuned peer stayed non-reporting at +{secs}s"
                );
            }
            if let Some(reason) = host.transports.apply_reap_tick(
                &readings,
                now,
                Duration::from_secs(secs),
                idle_window,
            ) {
                reaped = Some((secs, reason));
                break;
            }
            assert_eq!(
                host.transports.failure_since(),
                None,
                "untuned peer must not start an idle deadline at +{secs}s"
            );
        }
    });

    assert_eq!(reaped, None, "untuned peer must never be reaped over 5 min");
    assert!(
        rtp(&a.video) > rtp_before + 20,
        "untuned peer must keep receiving live video"
    );
    assert!(
        !lines.iter().any(|l| l.contains("idle-deadline-started")),
        "untuned peer must start zero deadlines over 5 min: {lines:?}"
    );
    let legacy_rules = lines
        .iter()
        .filter(|l| {
            l.contains("idle-evidence-rule")
                && (l.contains("rule=legacy") || l.contains("rule=\"legacy\""))
        })
        .count();
    assert_eq!(
        legacy_rules, 1,
        "idle-evidence-rule rule=legacy must log once for the untuned transport: {lines:?}"
    );
}

/// #1781 R5 Item 10 live test 2: an UNTUNED peer has a real ICE failure and a successful
/// rebuild onto a new untuned peer — the deadline arms on the failure, clears once the
/// rebuilt transport is routed (without waiting for an RR it will never send), and play
/// continues.
#[test]
fn live_untuned_peer_recovers_from_ice_failure_via_rebuild() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("live-untuned-rebuild");
    let a = first_attach(&mut host);
    host.transports.note_failures();
    assert_eq!(host.transports.failure_since(), None);

    // Drop peer A and wait for real webrtcbin ICE Failed.
    a.stop();
    assert!(video_ice_fails(&host), "host video ICE never failed");

    let mut cleared_lines = Vec::new();
    let lines = crate::test_log::logged(|| {
        host.transports.note_failures();
        assert!(
            host.transports.failure_since().is_some(),
            "ICE failure on untuned peer must arm the idle deadline"
        );

        // Rebuild onto a fresh untuned peer (another browser certificate triggers replace).
        // Hook outgoing video RTCP drop before negotiation so `b` is class (b) by
        // construction and never sends a stray RTCP receiver report (#1781 R7 A8).
        let peer_b = Peer::another_browser();
        drop_peer_video_rtcp(&peer_b);
        let mut b = attach_as(&mut host, peer_b);
        assert!(
            drop_peer_video_rtcp(&b) > 0,
            "rebuilt peer rtpsession send_rtcp_src pad must exist"
        );
        let stats_b = super::read_video_stats(&host.transports.video.webrtc)
            .expect("rebuilt webrtcbin must yield readable get-stats");
        assert_eq!(
            stats_b.rr, None,
            "rebuilt untuned peer produces no video RR block"
        );
        // Advance past the 1 Hz stats cache so the poll reads fresh stats on transport B.
        let now = Instant::now() + Duration::from_secs(2);
        let readings = host.transports.readings(now);
        let reaped = host.transports.apply_reap_tick(
            &readings,
            now,
            Duration::from_secs(2),
            Duration::from_secs(120),
        );
        assert_eq!(reaped, None);
        assert_eq!(
            host.transports.failure_since(),
            None,
            "rebuilt untuned transport (class b) must clear the deadline"
        );
        assert!(
            receives_media(&mut host, &mut b),
            "rebuilt untuned peer must continue playing: {}",
            describe(&b)
        );
        b.stop();
    });
    cleared_lines.extend(
        lines
            .iter()
            .filter(|l| l.contains("idle-deadline-cleared"))
            .cloned(),
    );
    assert_eq!(
        cleared_lines.len(),
        1,
        "expected one idle-deadline-cleared line on rebuild recovery: {lines:?}"
    );
}

/// #1781 R5 Item 10 live test 3 + Item 11: a TUNED peer reports advancing video RRs (moves
/// to class (a), `rule=rr`), then its outgoing RTCP is blocked while ICE stays Connected —
/// M2 detects the loss after the 30 s floor and reaps 120 s after detection.
#[test]
fn live_tuned_peer_stops_reporting_and_is_reaped_after_detection_plus_window() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("live-tuned-stop-rr");
    let mut a = Peer::new();
    if let Some(rtpbin) = a
        .video
        .webrtc
        .downcast_ref::<gst::Bin>()
        .and_then(|b| b.by_name("rtpbin"))
        .and_then(|e| e.downcast::<gst::Bin>().ok())
    {
        rtpbin.connect_element_added(|_, element| {
            if element.factory().is_some_and(|f| f.name() == "rtpsession") {
                element.set_property("bandwidth", 2_000_000.0f64);
                element.set_property("rtcp-min-interval", 500_000_000u64);
            }
        });
    }
    assert!(
        pump(&mut host, &mut a, Duration::from_secs(20), |_, p| {
            streaming(p)
        }),
        "tuned peer never streamed: {}",
        describe(&a)
    );

    // Wait for two advancing real RRs observed through SessionTransports so the transport
    // moves permanently to class (a) (`rule=rr`) with a measured ~1 s RR cadence.
    let mut clock = Instant::now();
    let mut last_rr_sample = None;
    let mut advances = 0usize;
    let idle_window = Duration::from_secs(120);
    let mut reaped: Option<(u64, &'static str)> = None;
    let mut detected_sec: Option<u64> = None;

    let lines = crate::test_log::logged(|| {
        let rr_deadline = Instant::now() + Duration::from_secs(15);
        while advances < 2 && Instant::now() < rr_deadline {
            pump(&mut host, &mut a, Duration::from_millis(200), |_, _| false);
            clock += Duration::from_secs(1);
            let readings = host.transports.readings(clock);
            let rr_now = readings.0.stats.as_ref().and_then(|s| s.rr.clone());
            let _ = host.transports.apply_reap_tick(
                &readings,
                clock,
                Duration::from_secs(10),
                idle_window,
            );
            if let Some(rr) = rr_now {
                let advanced = match last_rr_sample.as_ref() {
                    None => rr.has_initial_evidence(),
                    Some(prev) => rr.advanced_from(prev),
                };
                if advanced {
                    last_rr_sample = Some(rr);
                    advances += 1;
                }
            }
        }
        assert!(
            advances >= 2,
            "tuned live peer never produced two advancing RRs (got {advances})"
        );
        assert_eq!(host.transports.failure_since(), None);

        // Now drop all outgoing RTCP from the peer while keeping ICE + RTP alive.
        assert!(
            drop_peer_video_rtcp(&a) > 0,
            "peer rtpsession send_rtcp_src pad must exist"
        );
        pump(&mut host, &mut a, Duration::from_secs(2), |_, _| false);

        // Take a fresh live reading: ICE must still be connected and RR frozen.
        clock += Duration::from_millis(1100);
        let frozen_readings = host.transports.readings(clock);
        assert!(
            crate::session::owner::ice_is_connected(frozen_readings.0.ice),
            "ICE must remain connected when only RTCP is dropped, got {:?}",
            frozen_readings.0.ice
        );
        let baseline_rr = last_rr_sample.as_ref().unwrap();
        let after_drop_rr = frozen_readings
            .0
            .stats
            .as_ref()
            .and_then(|s| s.rr.as_ref())
            .expect("remote-inbound-rtp entry remains present with frozen counters");
        // One in-flight RR may have landed before the drop probe settled; feed it once so
        // `last_rr` matches the exact frozen counter.
        if after_drop_rr.advanced_from(baseline_rr) {
            let _ = host.transports.apply_reap_tick(
                &frozen_readings,
                clock,
                Duration::from_secs(12),
                idle_window,
            );
        }
        // Confirm a second live read 1.5 s later shows zero further advance.
        pump(&mut host, &mut a, Duration::from_millis(1500), |_, _| false);
        clock += Duration::from_millis(1100);
        let still_frozen = host.transports.readings(clock);
        assert!(
            !still_frozen
                .0
                .stats
                .as_ref()
                .and_then(|s| s.rr.as_ref())
                .is_some_and(|rr| rr.advanced_from(after_drop_rr)),
            "RR must be frozen once peer RTCP is dropped"
        );

        // Step the real runner reap tick forward 1 s at a time using the frozen live reading.
        let t_drop = clock;
        for secs in 1..=240u64 {
            let now = t_drop + Duration::from_secs(secs);
            if let Some(reason) = host.transports.apply_reap_tick(
                &still_frozen,
                now,
                Duration::from_secs(15 + secs),
                idle_window,
            ) {
                reaped = Some((secs, reason));
                break;
            }
            if detected_sec.is_none() && host.transports.failure_since().is_some() {
                detected_sec = Some(secs);
            }
        }
    });

    let det = detected_sec.expect("M2 must arm the deadline once evidence window elapses");
    let floor = crate::session::owner::VIDEO_RR_EVIDENCE_FLOOR.as_secs();
    assert!(
        det >= floor - 2 && det <= floor + 2,
        "detection must fire after the ~{floor}s evidence floor, fired at +{det}s"
    );
    assert_eq!(
        reaped,
        Some((det + 120, "idle: transport lost")),
        "tuned peer whose reports stop must be reaped 120 s after detection (+{det}s)"
    );
    assert!(
        lines.iter().any(|l| {
            l.contains("idle-evidence-rule") && (l.contains("rule=rr") || l.contains("rule=\"rr\""))
        }),
        "tuned peer must log idle-evidence-rule rule=rr: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("transport-video-evidence-lost")),
        "expected transport-video-evidence-lost warning: {lines:?}"
    );
    a.stop();
}

/// #1781 finding 2: a `hello` and the grace's expiry are ordered under the owner lock. One
/// accepted before the runner checks the expiry ends the grace; one after it decided is
/// refused.
#[test]
fn a_hello_and_the_grace_expiry_are_ordered_under_the_owner_lock() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (host, media, _wt) = start_webtransport("hello-expiry");
    let lapsed = Instant::now()
        .checked_sub(PEER_REJOIN_GRACE)
        .expect("monotonic clock past the grace");
    host.transports.ownership.lock().grace = Some(lapsed);
    let client = media
        .attach(false, Duration::ZERO)
        .expect("a hello before the expiry check is accepted");
    assert!(
        !host.transports.ownership.lock().grace_ends(Instant::now()),
        "the expiry ended a session its client had taken"
    );
    media.detach(client.id);

    host.transports.ownership.lock().grace = Some(lapsed);
    assert!(host.transports.ownership.lock().grace_ends(Instant::now()));
    assert!(
        matches!(
            media.attach(false, Duration::ZERO),
            Err(crate::webtransport::Refused::Ended)
        ),
        "a hello after the expiry was decided"
    );
}

/// #1781 finding 2: a `hello` inside the grace ends it at its acceptance, whoever owns the
/// session after it: here a WebRTC peer that takes it before the runner's next tick.
#[test]
fn a_hello_ends_the_grace_though_a_webrtc_peer_takes_the_session_after_it() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (mut host, media, _wt) = start_webtransport("hello-then-webrtc");
    let _a = first_attach(&mut host);
    let launch = host.transports.video.id;
    // A's data channel ended.
    host.transports.ownership.lock().grace = Some(Instant::now());
    let _client = media
        .attach(false, Duration::ZERO)
        .expect("the hello is accepted");
    assert_eq!(
        host.transports.ownership.lock().grace,
        None,
        "the hello left the grace armed"
    );

    let _b = attach(&mut host);
    assert_ne!(host.transports.video.id, launch);
    assert_eq!(
        host.transports.owner(),
        Owner::WebRtc(host.transports.video.id)
    );
    assert!(!host
        .transports
        .ownership
        .lock()
        .grace_ends(Instant::now() + PEER_REJOIN_GRACE));
}

/// #1781 finding 4 through the runner: WebRTC never connected (nothing the peer says reaches
/// the host), and a WebTransport client attaches and leaves between two ticks. It was the
/// session's client: the window runs from its leaving, not from the session's start.
#[test]
fn a_webtransport_client_between_ticks_starts_the_window_from_its_leaving() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let registry = webtransport_registry("wt-between");
    let window = Duration::from_secs(10);
    let started = Instant::now();
    let mut session = Session::start_with("wt-between", window, |cfg| {
        cfg.webtransport = true;
    });
    session.mute = true;
    let mut nobody = Peer::new();
    let media = {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            session.pump(&mut nobody, Duration::from_millis(20), |_, _| false);
            if let Some(media) = registry.media_of(&session.id) {
                if media.ready() {
                    break media;
                }
            }
            assert!(Instant::now() < deadline, "the tap never got caps");
        }
    };
    session.pump(&mut nobody, Duration::from_secs(4), |_, _| false);

    let client = media
        .attach(false, Duration::ZERO)
        .expect("the WebTransport hello is accepted");
    media.detach(client.id);
    let left = Instant::now();
    assert!(
        left.duration_since(started) + Duration::from_secs(2) < window,
        "too slow a start to tell the windows apart"
    );

    let reaped = session.pump(&mut nobody, window * 2, |s, _| {
        s.log
            .iter()
            .any(|e| matches!(e, SessionEvent::StoppingFor("idle_timeout")))
    });
    let after = left.elapsed();
    assert!(reaped, "the session was not reaped: {:?}", session.ended);
    assert!(
        after + Duration::from_millis(500) >= window && after < window + Duration::from_secs(2),
        "reaped {after:?} after the client left"
    );
    let ended = session.ends_within(Duration::from_secs(15));
    assert!(
        matches!(&ended, Some(SessionEvent::Failed(reason)) if reason == "idle: transport lost"),
        "{ended:?}"
    );
}

/// Keeps every swap waiting for its replacement, as a held game does.
struct SwapHold;

impl SwapHold {
    fn on() -> SwapHold {
        crate::session::runner::SWAP_HOLD.store(true, Ordering::Relaxed);
        SwapHold
    }
}

impl Drop for SwapHold {
    fn drop(&mut self) {
        crate::session::runner::SWAP_HOLD.store(false, Ordering::Relaxed);
    }
}

/// #1249: a stop sent while a swap waits for its replacement ends the session then, not at
/// the swap's 45 s budget, and the stopped session reports neither a swap nor a rollback.
#[test]
fn a_stop_during_a_held_swap_ends_the_session_without_swap_done() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let _hold = SwapHold::on();
    let mut session = Session::start("swap-stop", Duration::from_secs(600));
    session.mute = true;
    let mut nobody = Peer::new();
    let offered = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.offers == [1, 1]
    });
    assert!(offered, "offers per PC: {:?}", session.offers);

    session
        .swap
        .send(crate::session::runner::SwapRequest {
            container: None,
            in_place: false,
        })
        .expect("swap lane");
    // `Swapping` goes out on the runner's thread right before the swap: from here its next
    // look at the stop flag is the swap's own.
    let swapping = session.pump(&mut nobody, Duration::from_secs(10), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Swapping))
    });
    assert!(swapping, "the swap never started");

    session.stop.store(true, Ordering::SeqCst);

    let ended = session.ends_within(Duration::from_secs(15));
    assert!(
        matches!(ended, Some(SessionEvent::Stopped { .. })),
        "the session did not stop inside the held swap: {ended:?}"
    );
    let swap_reports: Vec<_> = session
        .log
        .iter()
        .filter(|e| {
            matches!(
                e,
                SessionEvent::SwapDone
                    | SessionEvent::SwapRolledBack(_)
                    | SessionEvent::AppPresented
                    | SessionEvent::Failed(_)
            )
        })
        .collect();
    assert!(
        swap_reports.is_empty(),
        "a stopped session reported {swap_reports:?}"
    );
}

impl Session {
    /// A size step, then an app swap, then a stop, with whatever the transports are
    /// waiting for still outstanding. The size step makes the source renegotiate; the
    /// swap re-points the encoder on the runner's own thread. If a transport holds RTP,
    /// the first waits behind it and the second waits on the first: no `SwapDone`, and a
    /// runner that never sees the stop.
    fn resize_swap_and_stop(&mut self) {
        use crate::session::runner::{DisplayUpdateRequest, SwapRequest};
        self.mute = true;
        let mut nobody = Peer::new();
        let step = DisplayUpdateRequest {
            stream: Some((160, 120)),
            ..Default::default()
        };
        self.display.send(step).expect("display lane");
        self.pump(&mut nobody, Duration::from_secs(1), |_, _| false);

        self.swap
            .send(SwapRequest {
                container: None,
                in_place: false,
            })
            .expect("swap lane");
        let swapped = self.pump(&mut nobody, Duration::from_secs(10), |s, _| s.swapped);
        assert!(swapped, "the swap never completed");

        self.stop.store(true, Ordering::SeqCst);
        let ended = self.ends_within(Duration::from_secs(10));
        assert!(
            matches!(ended, Some(SessionEvent::Stopped { .. })),
            "the session did not stop: {ended:?}"
        );
    }
}

/// One replacement per PC, nobody answering the new transports, is inside the budget.
#[test]
fn a_resize_and_a_swap_during_an_abandoned_takeover_leave_the_runner_free() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::with_an_abandoned_takeover("resize-swap", Duration::from_secs(600));
    session.resize_swap_and_stop();
}

/// The same on the session's first transport, before anybody answered at all.
#[test]
fn a_resize_and_a_swap_before_anyone_answered_leave_the_runner_free() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::start("launch-resize-swap", Duration::from_secs(600));
    session.mute = true;
    let mut nobody = Peer::new();
    let offered = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.offers == [1, 1]
    });
    assert!(offered, "offers per PC: {:?}", session.offers);
    session.pump(&mut nobody, Duration::from_millis(800), |_, _| false);
    session.resize_swap_and_stop();
}

/// A frame-rate step alone, with the fps rung on, renegotiates like a size step.
#[test]
fn an_fps_step_and_a_swap_do_not_wait_on_a_transport_nobody_answered() {
    if !live_webrtc_available() {
        return;
    }
    use super::ResolutionLever;
    let _serial = serial();
    let mut host = Host::start_cfg("fps", host_cfg_with(false, true));
    let _a = first_attach(&mut host);
    abandon_a_takeover(&mut host);
    std::thread::sleep(Duration::from_millis(500));

    assert_eq!(
        host.lever.set_fps(15).ok(),
        Some(true),
        "this rig has no frame-rate lever"
    );
    let frames = source_frames(&host);
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        frames.load(Ordering::Relaxed) > 15,
        "the source stalled after a frame-rate step with nobody connected"
    );
    assert!(
        host.swap_source("fps-2"),
        "the swapped-out source did not stop with nobody connected"
    );
}

/// RTP is dropped while a replacement waits for its peer, mid-GOP as it comes. What the
/// peer then receives must start at a keyframe: the rest of the GOP it has none of would
/// reach it undecodable. The encoder here acts on the keyframe request 300 ms late, as
/// one with frames in flight does, so frames of the old GOP are there to be sent.
#[test]
fn the_first_frame_a_new_peer_receives_is_a_keyframe() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("first-frame");
    let a = first_attach(&mut host);
    let first = *a.video.first_nal.lock().unwrap();
    assert!(
        matches!(first, Some(5 | 7 | 8)),
        "the first peer's first video packet starts with NAL type {first:?}"
    );
    let lost = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (lose, again) = (lost.clone(), host.encoder.clone());
    host.encoder.static_pad("src").unwrap().add_probe(
        gst::PadProbeType::EVENT_UPSTREAM,
        move |_, info| {
            let request = info
                .event()
                .is_some_and(|e| e.structure().is_some_and(|s| s.name() == "GstForceKeyUnit"));
            if request && !lose.swap(true, Ordering::SeqCst) {
                return gst::PadProbeReturn::Drop;
            }
            gst::PadProbeReturn::Ok
        },
    );
    std::thread::spawn(move || {
        while !lost.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(300));
        super::resize::force_idr(&again);
    });

    let b = attach(&mut host);

    let nal = *b.video.first_nal.lock().unwrap();
    // 7 and 8 are the parameter sets a keyframe leads with, 5 an IDR slice; 1 is a
    // slice of a frame that depends on earlier ones.
    assert!(
        matches!(nal, Some(5 | 7 | 8)),
        "the new peer's first video packet starts with NAL type {nal:?}"
    );
}

/// A stand-in for the control-plane relay, for real browsers: one signaling WebSocket per
/// page, the last attach wins and the displaced socket is closed 4410, host frames reach
/// only the attached socket and buffer until the first one (`protocol/signaling.md`).
/// Driven by `scripts/harness/run-takeover-peers.sh`; not a gate.
#[test]
#[ignore = "serves the encode pipeline to real browsers; needs QUASAR_TAKEOVER_WS"]
fn browser_host() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
    use tokio_tungstenite::tungstenite::Message;

    let Ok(addr) = std::env::var("QUASAR_TAKEOVER_WS") else {
        eprintln!("SKIP — QUASAR_TAKEOVER_WS not set");
        return;
    };
    if !live_webrtc_available() {
        return;
    }
    crate::test_log::trace_to_stderr();
    let secs: u64 = std::env::var("QUASAR_TAKEOVER_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let mic = std::env::var("QUASAR_TAKEOVER_MIC").is_ok();
        // Ask for an ICE restart the moment the video transport is replaced: a client's
        // recovery request landing between the old transport's offer and the new one's.
        // And again once that transport's offer is out and not yet answered.
        let restart_between = std::env::var("QUASAR_TAKEOVER_RESTART_BETWEEN").is_ok();
        let mut restart_after_offer = false;
        // Replay the answer that replaced the video transport once the new transport has
        // offered: the taking page's second answer to the old transport's offer.
        let late_answer = std::env::var("QUASAR_TAKEOVER_LATE_ANSWER").is_ok();
        let mut late: Option<SignalMsg> = None;
        // Past its budget for this long after the second page attaches: that page's
        // answers are ignored, then the window clears.
        let refuse_secs: Option<u64> = std::env::var("QUASAR_TAKEOVER_REFUSE_SECS")
            .ok()
            .and_then(|s| s.parse().ok());
        let mut refuse_until: Option<tokio::time::Instant> = None;
        let mut host = Host::start_with("browser", mic);
        if refuse_secs.is_some() {
            host.transports.set_replacement_limit(0);
        }
        let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind");
        eprintln!("HOST listening on ws://{addr} for {secs}s");
        let (in_tx, mut in_rx) = mpsc::unbounded_channel::<(u64, String)>();
        let mut attached: Option<(u64, mpsc::UnboundedSender<Message>)> = None;
        let mut buffered: Vec<Message> = Vec::new();
        let mut next_id = 0u64;
        let (mut seen_errors, mut seen_replaced) = (0, 0);
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let ws = match tokio_tungstenite::accept_async(stream).await {
                        Ok(ws) => ws,
                        Err(e) => {
                            eprintln!("HOST websocket handshake failed: {e}");
                            continue;
                        }
                    };
                    next_id += 1;
                    let id = next_id;
                    let (mut sink, mut source) = ws.split();
                    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
                    tokio::spawn(async move {
                        while let Some(m) = out_rx.recv().await {
                            let closing = matches!(m, Message::Close(_));
                            if sink.send(m).await.is_err() || closing {
                                break;
                            }
                        }
                    });
                    let in_tx = in_tx.clone();
                    tokio::spawn(async move {
                        while let Some(Ok(m)) = source.next().await {
                            if let Message::Text(t) = m {
                                let _ = in_tx.send((id, t.as_str().to_string()));
                            }
                        }
                    });
                    eprintln!("HOST socket {id} attached");
                    if let (2, Some(secs)) = (id, refuse_secs) {
                        refuse_until = Some(tokio::time::Instant::now() + Duration::from_secs(secs));
                    }
                    for m in buffered.drain(..) {
                        let _ = out_tx.send(m);
                    }
                    if let Some((old, old_tx)) = attached.replace((id, out_tx)) {
                        eprintln!("HOST socket {old} displaced (4410)");
                        let _ = old_tx.send(Message::Close(Some(CloseFrame {
                            code: CloseCode::from(4410),
                            reason: "session attached from another client".into(),
                        })));
                    }
                }
                Some((id, text)) = in_rx.recv() => {
                    if attached.as_ref().is_some_and(|(a, _)| *a == id) {
                        match SignalMsg::from_json(&text) {
                            Ok(msg) => {
                                if let SignalMsg::Answer { sdp, pc, .. } = &msg {
                                    eprintln!(
                                        "HOST answer {} from socket {id}: {}",
                                        pc.unwrap_or_default(),
                                        sdp_facts(sdp)
                                    );
                                }
                                host.inbound(msg)
                            }
                            Err(e) => eprintln!("HOST bad frame from {id}: {e}"),
                        }
                    }
                }
                _ = tick.tick() => {
                    if refuse_until.is_some_and(|at| tokio::time::Instant::now() >= at) {
                        refuse_until = None;
                        host.transports.set_replacement_limit(6);
                        host.transports.forget_replacements();
                        eprintln!("HOST the replacement window cleared");
                    }
                    while let Ok(msg) = host.sig_rx.try_recv() {
                        if !host.transports.offer_leaves(&msg) {
                            continue;
                        }
                        let mut video_offer = false;
                        if let SignalMsg::Offer { sdp, pc, .. } = &msg {
                            eprintln!("HOST offer {}: {}", pc.unwrap_or_default(), sdp_facts(sdp));
                            video_offer = pc.unwrap_or_default() == PcId::Video;
                        }
                        let frame = Message::Text(msg.to_json().unwrap().into());
                        match &attached {
                            Some((_, tx)) => { let _ = tx.send(frame); }
                            None => buffered.push(frame),
                        }
                        if video_offer && std::mem::take(&mut restart_after_offer) {
                            host.inbound(SignalMsg::RestartIce { pc: Some(PcId::Video) });
                        }
                        if let Some(answer) = late.take_if(|_| video_offer) {
                            eprintln!("HOST replaying the answer that replaced the video transport");
                            host.inbound(answer);
                        }
                    }
                    host.drain_bus();
                    for e in &host.bus_errors[seen_errors..] {
                        eprintln!("HOST bus error: {e}");
                    }
                    seen_errors = host.bus_errors.len();
                    let replaced: Vec<PcId> = host.replaced[seen_replaced..].to_vec();
                    seen_replaced = host.replaced.len();
                    for pc in replaced {
                        eprintln!("HOST replaced the {pc} transport");
                        if restart_between && pc == PcId::Video {
                            // One more offer either way: this request yields it if the
                            // new transport has already offered, else it is absorbed and
                            // the request after that offer does.
                            restart_after_offer =
                                !super::has_offered(&host.transports.video.webrtc);
                            host.inbound(SignalMsg::RestartIce { pc: Some(pc) });
                        }
                        if late_answer && pc == PcId::Video {
                            let answer = SignalMsg::answer(last_answer(&host, pc), Some(pc));
                            // Once the new transport has offered. If that offer is out
                            // already, now: held for the next one, it would land after
                            // the page had connected.
                            if super::has_offered(&host.transports.video.webrtc) {
                                eprintln!(
                                    "HOST replaying the answer that replaced the video transport"
                                );
                                host.inbound(answer);
                            } else {
                                late = Some(answer);
                            }
                        }
                    }
                }
            }
        }
    });
}

/// #1028: the WebRTC transport attaches the RTP stage probe to the payloader it builds
/// after the encoded-frame boundary. Without it `rtp_fps` and `rtp_bitrate_kbps` read 0.
#[test]
fn the_webrtc_transport_counts_what_its_payloader_sends() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let host = Host::start("rtp-out");
    // The payloader runs ahead of the tail's gate, so it sends with no peer attached.
    let start = Instant::now();
    host.metrics.drain_window(start);
    std::thread::sleep(Duration::from_secs(2));
    let window = host.metrics.drain_window(Instant::now());
    assert!(
        window.rtp_fps > 10.0 && window.rtp_bitrate_kbps > 0.0,
        "rtp_fps {} rtp_bitrate_kbps {} over a 30 fps stream",
        window.rtp_fps,
        window.rtp_bitrate_kbps
    );
}

/// What the host hands `webrtcbin` per transport, and whether it is given back.
mod aux_senders;

/// Amendment 39 (#759): parked, held, adopted and in-place-swapped runtimes.
mod warm_steam;

/// Amendment 111 (#1837): `offer_seq`, the binding and the `transport_failed` report.
mod transport_failed;

/// #1441: the first audio packet sent belongs to the stream that follows it.
mod audio_opening;
/// The transport seam (#1028) with a transport that is not WebRTC.
mod fake_transport;
/// #1134: packets shrink live on a path that drops the full-size ones.
mod mtu_shrink;
/// #1715 / #1755: rtpgccbwe pacer headroom, active pacing under capped budget_offset, and
/// retransmissions ahead of queued media.
mod pacer_queue;
/// #1131: every RTP packet fits `QUASAR_RTP_MTU`.
mod rtp_mtu;
