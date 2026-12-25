//! The session media pipeline + WebRTC negotiation.
//!
//! The agent is the OFFERER (`protocol/signaling.md`): it owns the media, creates the
//! `webrtcbin`, adds the video + audio tracks, creates the `"input"` DataChannel, and
//! drives offer/answer/trickle-ICE. Transport-agnostic — outbound signaling goes on an
//! mpsc channel ([`OutTx`]) that `server.rs` or the control-plane relay pumps.
//!
//! Pipeline (parameterized by [`SessionConfig`]):
//!   <source> -> videoscale -> videoconvert -> {I420|NV12}(WxH@fps)
//!     -> {openh264enc|vah264enc} -> [profile caps] -> h264parse -> rtph264pay
//!     -> application/x-rtp,media=video,encoding-name=H264,payload=96 -> webrtcbin
//!   <audio> -> audioconvert -> audioresample -> opusenc -> rtpopuspay -> webrtcbin
//!
//! Load-bearing invariants, all preserved: the single-offer guard (some browsers re-fire
//! negotiation-needed after the answer, and re-offering SIGABRTs), a real ICE `sdpMid`
//! (strict browsers reject a bare-index mid), NACK/RTX on the video transceiver, and the
//! input DataChannel created before the first offer.

use std::sync::Arc;

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use tokio::sync::mpsc::UnboundedSender;

use super::input::InputSink;
use super::metrics::SessionMetrics;
use super::signaling::{PcId, SignalMsg};
use super::virtual_input::VirtualDevices;
use super::{Codec, EncoderChoice, SessionConfig};

mod caps;
pub(crate) use caps::vulkan_image_transport;
use caps::{caps_profile, raw_video_caps};
mod codec_chain;
pub(crate) use codec_chain::rtp_mtu_of;
use codec_chain::{build_bitstream_chain, build_video_payloader, BitstreamChain};
pub(crate) mod audio_branch;
mod audio_health;
mod rtp_ext;
use audio_branch::add_audio_chain;
pub(crate) mod mic_branch;
mod mtu_shrink;
mod probes;
use probes::{
    attach_bitstream_capture, attach_encode_probes, attach_encoder_pts_trace, attach_queue_probes,
    attach_vulkan_parent_meta_probe, forced_keyframe_gop_for,
};
mod encoders;
pub use encoders::preload_encoder_plugins;
pub(crate) use encoders::{
    describe_codec_plan, non_ref_p_property, probe_codec_support, rearm_vulkan_rc, EncoderKnobs,
    ResolvedEncoder, VULKAN_ENCODER_NAME,
};
use encoders::{
    effective_encoder, make_nvenc_encoder, make_openh264_encoder, make_va_encoder,
    make_vulkan_encoder,
};
pub(crate) mod ref_recovery;
mod resize;
// Adaptive external resolution: the keyframe half of a live resize, exported alongside
// `ScaleStage` so the runner's `session_display_update.stream_*` handler has both halves.
pub use resize::{arm_on_next_caps, force_idr, force_idr_from_pad, force_key_unit_event};
/// Stable name for the selected encoder. Runtime diagnostics inspect the element that
/// actually reached PLAYING rather than echoing requested settings.
pub(crate) const VIDEO_ENCODER_NAME: &str = "quasar-video-encoder";
/// Stable name for the RTP payloader, for the same reason: `caps.negotiated` reports the
/// caps the payloader actually agreed, and `by_name` is the only way to reach it from
/// the runner without threading a handle through every builder.
pub(crate) const VIDEO_PAYLOADER_NAME: &str = "quasar-video-payloader";
mod source_branch;
#[cfg(test)]
pub(crate) use source_branch::keyboard_layout;
// Also the media host probe's source + convert stage (`session::probe_media`): the probe
// must build the compositor arm production builds, not a stand-in.
pub(crate) use source_branch::{build_gpu_convert_stage, build_video_source};
mod scale_stage;
use scale_stage::build_scale_stage;
pub use scale_stage::ScaleStage;
mod abr_glue;
// The interface the ABR ladder's resolution rung drives, and the runner's manual
// `session_display_update` path with it.
pub(crate) use abr_glue::{feedback_abr, resolution_lever_with_echo};
pub use abr_glue::{trigger, EncodeResolutionLever, ResolutionLever};
mod ice_interfaces;
mod webrtc;
use ice_interfaces::restrict_ice_gathering;
#[cfg(test)]
pub(crate) use webrtc::read_video_stats;
pub(crate) use webrtc::restart_ice;
pub(crate) use webrtc::{
    accepts_video, answer_from, apply_remote_description, build_answerer_pipeline,
    committed_refuses_video, configured_rtcp_interval, dtls_started, has_offered, holds_inbound,
    ice_ufrag, names_a_peer, promise_still_in_flight, read_video_stats_checked,
    remote_description_failure_reason, AnswerFrom, OfferNumbering, OnConfirmed,
    RemoteDescriptionApplied, RemoteDescriptionFailure, SrdFailTx, SrdOkTx, VideoStatsRead,
};
use webrtc::{
    connect_data_channel_open, connect_ice_candidate, connect_negotiation_needed,
    connect_state_logging, enable_video_fec, enable_video_rtx, make_webrtcbin,
};
pub(crate) mod pyrowave_branch;
mod transport;
pub use transport::{EncodedSession, Transport};
mod webrtc_transport;
pub use webrtc_transport::{AudioTransport, VideoTransport, WebRtcSlot};

/// Outbound signaling messages produced by GStreamer callback threads, drained
/// by whatever transport is driving this session (WS server / control relay).
pub type OutTx = UnboundedSender<SignalMsg>;

/// Bounded, non-blocking trace lane. Critical lifecycle/signaling events do not share
/// this sender.
pub type TraceTx = super::runner::DiagnosticEventTx;

fn input_data_channel_init() -> (gst::Structure, &'static str) {
    let mode = std::env::var("QUASAR_INPUT_CHANNEL_MODE").unwrap_or_default();
    if matches!(
        mode.as_str(),
        "legacy" | "unreliable" | "unordered" | "unreliable-unordered"
    ) {
        return (
            gst::Structure::builder("application/data-channel")
                .field("ordered", false)
                .field("max-retransmits", 0i32)
                .build(),
            "unreliable+unordered",
        );
    }

    (
        gst::Structure::builder("application/data-channel")
            .field("ordered", true)
            .build(),
        "reliable+ordered",
    )
}

/// Whether audio is disabled (`QUASAR_AUDIO_DISABLED`). Strips the audio m-line from the
/// offer so the browser's A/V sync has no audio track to couple the video jitter buffer
/// against (#304 diagnostic). `pub(crate)` so `effective_media.audio` reports from the
/// same source of truth the pipeline builds from rather than re-reading the env.
pub(crate) fn audio_disabled() -> bool {
    matches!(
        std::env::var("QUASAR_AUDIO_DISABLED").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    )
}

fn capture_path_from(lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    crate::env_value::non_blank(lookup("QUASAR_CAPTURE_BITSTREAM"))
        .or_else(|| crate::env_value::non_blank(lookup("QUASAR_CAPTURE_H264")))
}

/// Host-level microphone kill switch (`QUASAR_MIC_DISABLED`), flippable without touching
/// the control plane. When set, every session on this host behaves as if `stream.mic`
/// were false: no recvonly transceiver, no mic m-line, no receive bin. Mirrors
/// [`audio_disabled`], including the accepted values. `pub(crate)` for the same
/// single-source-of-truth reason.
pub(crate) fn mic_disabled() -> bool {
    matches!(
        std::env::var("QUASAR_MIC_DISABLED").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    )
}

/// Resolve the encoder this session's pipeline builds as for its codec, mutating
/// `cfg.encoder` in place (leaving `cfg.configured_encoder` alone) and returning the
/// [`ResolvedEncoder`] — vendor choice plus the exact registered factory name — to thread
/// down to [`build_encoder_element`] rather than have it re-scan.
///
/// The only per-session indirection where the pipeline may build as a different vendor
/// than configured: the Vulkan×AV1 vendor-HW fallback, taken when `QUASAR_VULKAN_AV1` is
/// off or `vulkanav1enc` is absent from the registry. An unsupported (encoder, codec)
/// pair is a hard error: the agent must never silently produce a codec other than
/// `sessions.codec`. Requires `gst::init` (registry probe).
///
/// Reads the Vulkan knobs from env here, at a session's build entry, so they hold for
/// the whole build. `cfg.render_node` (already resolved to the assigned GPU) goes
/// straight to [`effective_encoder`], so a VA factory name is device-pinned.
pub(crate) fn resolve_effective_encoder(cfg: &mut SessionConfig) -> Result<ResolvedEncoder> {
    let configured = cfg.encoder;
    let codec = cfg.stream.codec;
    if codec == Codec::Av1
        && matches!(configured, EncoderChoice::Vulkan | EncoderChoice::Nvenc)
        && crate::encoder_compatibility::av1_blocked()
    {
        anyhow::bail!(
            "{} {}",
            crate::encoder_compatibility::SUMMARY,
            crate::encoder_compatibility::REMEDIATION
        );
    }
    let knobs = EncoderKnobs::from_env();
    match effective_encoder(configured, codec, knobs, cfg.render_node.as_str()) {
        Some(resolved) => {
            if resolved.choice != configured {
                // Two situations reach the same fallback: a knob the operator set to 0
                // is intent (INFO); a knob left on whose vulkan element the image lacks
                // is a broken image (WARN), which must not scroll past as chatter.
                if configured == EncoderChoice::Vulkan && knobs.allows(codec) {
                    tracing::warn!(
                        token = "encoder-element-missing-fallback",
                        "{} not registered on this image, falling back to {}; check the image \
                         contract (deploy/image-contract.json) — this host is configured for the \
                         vulkan encoder but is not running it for codec={}",
                        encoders::vulkan_element(codec),
                        resolved.factory,
                        codec.as_str()
                    );
                } else {
                    tracing::info!(
                        "codec fallback: configured={configured:?} codec={} → effective={:?} \
                         (element={}; {}=0 disables the vulkan {} encoder on this host, so this \
                         session builds the vendor HW path)",
                        codec.as_str(),
                        resolved.choice,
                        resolved.factory,
                        EncoderKnobs::var_name(codec),
                        codec.as_str()
                    );
                }
                cfg.encoder = resolved.choice;
            }
            Ok(resolved)
        }
        None => Err(anyhow::anyhow!(
            "no encoder on this host can produce codec={} for the configured {configured:?} \
             encoder path — session cannot launch (the control plane should not have assigned \
             an unsupported codec for this host)",
            codec.as_str()
        )),
    }
}

/// The encoder-output `profile` caps field for this codec (`Some` for h264/h265, `None`
/// for av1), warning on the h264 openh264 constrained-baseline downgrade. Shared by both
/// pipeline builders so the warning stays identical.
fn resolve_codec_profile(cfg: &SessionConfig, codec: Codec) -> Result<Option<&'static str>> {
    let profile = caps_profile(codec, &cfg.stream.h264_profile, cfg.encoder)?;
    if codec == Codec::H264 {
        if let Some(effective) = profile {
            if effective != cfg.stream.h264_profile {
                tracing::warn!(
                    token = "h264-profile-downgraded",
                    "H.264 profile '{}' downgraded to '{}' for the {:?} encoder \
                     (openh264enc is constrained-baseline-class; use QUASAR_ENCODER=va for main/high)",
                    cfg.stream.h264_profile,
                    effective,
                    cfg.encoder
                );
            }
        }
    }
    Ok(profile)
}

/// Which vendor builder [`build_encoder_element`] calls for `choice`: the
/// codec-independent half of the vendor×codec dispatch, as a pure mapping. The match is
/// total over `EncoderChoice`, so it cannot drift per-codec the way the other three
/// matrix sites can; `encoders::matrix_tests` exercises it anyway, so a refactor that
/// folds these arms behind a wildcard `_` (silently swallowing a 5th vendor) is caught in
/// test rather than at a live launch. `build_encoder_element` matches on this rather than
/// `cfg.encoder` so the two can never diverge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EncoderBuilderKind {
    Va,
    Nvenc,
    Vulkan,
    Openh264,
}

pub(crate) fn encoder_builder_kind(choice: EncoderChoice) -> EncoderBuilderKind {
    match choice {
        EncoderChoice::Va => EncoderBuilderKind::Va,
        EncoderChoice::Nvenc => EncoderBuilderKind::Nvenc,
        EncoderChoice::Vulkan => EncoderBuilderKind::Vulkan,
        EncoderChoice::Openh264 => EncoderBuilderKind::Openh264,
    }
}

/// Build the video encoder element for `cfg`'s (already effective) encoder and `codec`,
/// instantiating `factory` — the exact name [`resolve_effective_encoder`] already
/// resolved, so the hardware builders never re-scan the registry. `va_ctx` is the shared
/// VA display, which must be injected at VA-element creation (`None` on the demo path).
///
/// Vendor×codec matrix: one of four sites edited together when a vendor/codec is added
/// (see [`encoders::encoder_candidates`]; `encoders::matrix_tests` pins them agreeing).
/// This match is total over [`EncoderChoice`] and forwards `codec` unchanged, so adding a
/// codec never touches this function — only `make_openh264_encoder`'s own gate
/// ([`encoders::openh264_supports`]) and the other three sites.
fn build_encoder_element(
    cfg: &SessionConfig,
    codec: Codec,
    va_ctx: Option<&gst::Context>,
    factory: &str,
) -> Result<gst::Element> {
    // The host `gop` is a keyframe interval in frames at the 60 fps REFERENCE; scale it
    // to the session fps so keyframe cadence in TIME is constant (gop=60 ⇒ one keyframe
    // per second at every fps). Unscaled, 120 fps halves the period: a 45 KB AV1 keyframe
    // burst every 500 ms under tight CBR reads as a 2 Hz micro-glitch.
    let gop = encoders::effective_gop(cfg.gop, cfg.stream.fps as u32);
    match encoder_builder_kind(cfg.encoder) {
        EncoderBuilderKind::Va => make_va_encoder(
            codec,
            cfg.stream.bitrate_kbps,
            cfg.stream.fps as u32,
            gop,
            cfg.num_slices,
            cfg.target_usage,
            cfg.render_node.as_str(),
            va_ctx,
            factory,
        ),
        EncoderBuilderKind::Nvenc => make_nvenc_encoder(
            codec,
            cfg.stream.bitrate_kbps,
            cfg.stream.fps as u32,
            gop,
            cfg.cuda_device_id,
            cfg.non_ref_p,
            factory,
        ),
        EncoderBuilderKind::Vulkan => make_vulkan_encoder(
            codec,
            cfg.stream.bitrate_kbps,
            cfg.stream.fps as u32,
            gop,
            cfg.num_slices,
            cfg.intra_refresh,
            cfg.intra_refresh_period,
            cfg.non_ref_p,
            factory,
        ),
        EncoderBuilderKind::Openh264 => make_openh264_encoder(codec, cfg.stream.bitrate_kbps, gop),
    }
}

/// Harness parity (`probe-encoder`): the production encoder builder, reachable from
/// outside this module. A thin re-export on purpose — `probe-encoder` exists because a
/// hand-typed `gst-launch` probe negotiated a profile production never uses, so the
/// harness must instantiate the same elements with the same properties and the same
/// output capsfilter. A second constructor for the probe would reintroduce that
/// divergence.
pub fn build_encoder_element_for_probe(
    cfg: &SessionConfig,
    codec: Codec,
    factory: &str,
) -> Result<gst::Element> {
    build_encoder_element(cfg, codec, None, factory)
}

/// The production encoder-output capsfilter + parser for `codec`, profile resolved
/// exactly as a session resolves it (`profile=main` for h265 — the field the `main-444`
/// trap turns on). No payloader: the probe has no RTP session, and an unused one would
/// only add a failure mode.
pub fn build_bitstream_chain_for_probe(
    codec: Codec,
    cfg: &SessionConfig,
) -> Result<(gst::Element, gst::Element)> {
    let profile = resolve_codec_profile(cfg, codec)?;
    let chain = build_bitstream_chain(codec, profile)?;
    Ok((chain.encoder_capsfilter, chain.parser))
}

/// The encoder-input caps the scale stage emits, for the probe's stand-in source.
pub fn encoder_input_caps_for(
    choice: EncoderChoice,
    width: i32,
    height: i32,
    fps: i32,
) -> gst::Caps {
    caps::encoder_input_caps_for(choice, width, height, fps)
}

// ─────────────────────────────────────────────────────────────────────────────
// Offerer pipeline (the real session)
// ─────────────────────────────────────────────────────────────────────────────

/// Build the offerer pipeline for `cfg`. Returns the pipeline, the `webrtcbin` (for
/// [`super::server::handle_inbound`] to apply remote SDP/ICE to), and the `"input"`
/// DataChannel (held alive by the caller for the session).
///
/// With `devices`, the compositor element is pointed at the mouse + keyboard evdev nodes
/// (so libinput forwards them to Wayland clients) and DataChannel input is routed to all
/// three devices. `None` ⇒ test-src, input is parse-only.
#[allow(clippy::type_complexity)]
pub fn build_session_pipeline(
    cfg: &SessionConfig,
    out_tx: OutTx,
    devices: Option<Arc<VirtualDevices>>,
) -> Result<(
    gst::Pipeline,
    gst::Element,
    Option<glib::Object>,
    Option<gst::Element>,
)> {
    // Resolve on a local copy so the whole pipeline (source caps, converters, encoder)
    // builds as the effective encoder. Hard-errors on an unsupported (encoder, codec).
    let mut cfg_local = cfg.clone();
    let resolved_encoder = resolve_effective_encoder(&mut cfg_local)?;
    let cfg = &cfg_local;
    let codec = cfg.stream.codec;

    let pipeline = gst::Pipeline::new();
    let (width, height, fps) = (cfg.stream.width, cfg.stream.height, cfg.stream.fps);
    tracing::info!(
        "session pipeline: {width}x{height}@{fps}, {} kbps, codec={}, profile={}, encoder={:?}, source={}",
        cfg.stream.bitrate_kbps,
        codec.as_str(),
        cfg.stream.h264_profile,
        cfg.encoder,
        if cfg.use_test_src {
            "videotestsrc"
        } else {
            "waylanddisplaysrc"
        }
    );
    let effective_profile = resolve_codec_profile(cfg, codec)?;

    // The source chain is added + linked into `pipeline`; `video_tail` is its tail
    // capsfilter. On the VA path that tail is system RGBx, and the GPU `vapostproc`
    // convert to memory:VAMemory NV12 is the `gpu_convert` stage below, linked between
    // the tail and the encoder so it shares the encoder's VADisplay.
    let video_tail = build_video_source(&pipeline, cfg, devices.as_deref())?;
    let gpu_convert = build_gpu_convert_stage(cfg, None)?;

    let encoder = build_encoder_element(cfg, codec, None, &resolved_encoder.factory)?;

    // The profile pinned in the caps between encoder and parser drives the VA/NVENC/
    // Vulkan encoder (none has a `profile` property) and lands verbatim in the SDP offer,
    // so it must equal the real bitstream profile.
    let BitstreamChain {
        encoder_capsfilter: h264_capsfilter,
        parser,
    } = build_bitstream_chain(codec, effective_profile)?;
    let pay = build_video_payloader(codec, cfg.rtp_mtu)?;

    // The caps webrtcbin advertises the video m-line from. Static, so the offer can be
    // generated before the first frame flows.
    let rtp_caps = gst::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("encoding-name", codec.rtp_encoding_name())
        .field("payload", 96_i32)
        .field("clock-rate", 90_000_i32)
        .build();
    let rtp_capsfilter = gst::ElementFactory::make("capsfilter")
        .property("caps", &rtp_caps)
        .build()
        .context("capsfilter not found")?;

    let webrtc = make_webrtcbin(cfg.stun.as_deref())?;
    restrict_ice_gathering(&webrtc, PcId::Video);

    pipeline.add_many([
        &encoder,
        &h264_capsfilter,
        &parser,
        &pay,
        &rtp_capsfilter,
        &webrtc,
    ])?;
    if !gpu_convert.is_empty() {
        pipeline.add_many(gpu_convert.iter())?;
    }
    // Link video_tail → [GPU convert stage →] encoder → … → rtp.
    let mut chain: Vec<&gst::Element> = vec![&video_tail];
    chain.extend(gpu_convert.iter());
    chain.extend_from_slice(&[&encoder, &h264_capsfilter, &parser, &pay, &rtp_capsfilter]);
    gst::Element::link_many(chain).context("failed to link video encode chain")?;

    // Audio: pulsesrc from the per-session PulseAudio sidecar, or audiotestsrc under
    // `use_test_audio` (audio must never kill video). The helper builds, adds, links,
    // and returns the tail capsfilter. Skipped under QUASAR_AUDIO_DISABLED.
    let audio_disabled = audio_disabled();
    let audio_rtp_capsfilter = if !audio_disabled {
        Some(add_audio_chain(&pipeline, cfg, "standalone")?)
    } else {
        tracing::info!(
            "audio disabled (QUASAR_AUDIO_DISABLED=1) — video-only offer for #304 validation"
        );
        None
    };

    // Link the video RTP tail into a freshly requested webrtcbin sink pad.
    let src_pad = rtp_capsfilter
        .static_pad("src")
        .context("rtp capsfilter has no src pad")?;
    let sink_pad = webrtc
        .request_pad_simple("sink_%u")
        .context("webrtcbin refused a sink pad request (video)")?;
    src_pad
        .link(&sink_pad)
        .context("failed to link video into webrtcbin")?;

    // NACK + RTX on the video transceiver (index 0): recover a lost packet by
    // retransmission instead of freezing until the next keyframe. Must be set before
    // PLAYING so it lands in the offer.
    enable_video_rtx(&webrtc);
    // ULPFEC/RED proactive burst-loss repair, no RTX round-trip. Demo path negotiates per
    // the plan; the loss-triggered auto ramp rides the encode pipeline instead.
    let fec_plan = cfg.fec_plan();
    enable_video_fec(&webrtc, fec_plan.negotiate, fec_plan.initial_pct);

    // #304: audio belongs in its OWN gst::Pipeline + webrtcbin — two webrtcbins in one
    // pipeline never reach PLAYING (the aggregate state transition stalls), and splitting
    // them keeps the browser's A/V sync from inflating video playout. The demo path does
    // not implement that split: `add_audio_chain` already linked the audio chain into
    // `pipeline`, so this falls back to single-webrtcbin audio. `build_encode_pipeline`
    // is the real path and builds the audio chain into the audio pipe from the start.
    let audio_webrtc = if let Some(audio_tail) = &audio_rtp_capsfilter {
        let audio_pipe = gst::Pipeline::new();
        let audio_webrtc =
            make_webrtcbin(cfg.stun.as_deref()).context("failed to create audio webrtcbin")?;
        restrict_ice_gathering(&audio_webrtc, PcId::Audio);
        audio_pipe.add(&audio_webrtc)?;
        drop(audio_pipe);
        let audio_src_pad = audio_tail
            .static_pad("src")
            .context("audio rtp capsfilter has no src pad")?;
        let audio_sink_pad = webrtc
            .request_pad_simple("sink_%u")
            .context("webrtcbin refused a sink pad request (audio)")?;
        audio_src_pad
            .link(&audio_sink_pad)
            .context("failed to link audio into webrtcbin")?;
        None // single-webrtcbin fallback on this path
    } else {
        None
    };

    // Wire the video callbacks before any state change, or negotiation-needed is missed.
    connect_ice_candidate(&webrtc, out_tx.clone(), PcId::Video);
    // Demo path: no virtual devices and no trace_tx (no control-plane WS to relay to).
    connect_state_logging(&webrtc, None, None, None, None, String::new());
    connect_negotiation_needed(&webrtc, out_tx, PcId::Video, String::new(), None);

    // webrtcbin must be at least READY before create-data-channel (it is "closed" in
    // NULL). READY does not fire negotiation-needed (that waits for PLAYING), so the
    // DataChannel still lands in the first offer.
    pipeline
        .set_state(gst::State::Ready)
        .context("session pipeline failed to reach READY")?;

    // Create the "input" DataChannel now so it rides the first (and only) offer instead
    // of triggering a renegotiation later. Reliable + ordered by default;
    // QUASAR_INPUT_CHANNEL_MODE=legacy restores unreliable+unordered for A/B.
    let (dc_init, input_channel_mode) = input_data_channel_init();
    let data_channel = webrtc
        .emit_by_name_with_values(
            "create-data-channel",
            &["input".to_value(), Some(dc_init).to_value()],
        )
        .and_then(|v| v.get::<glib::Object>().ok());
    // With test-src there are no devices, so input is parsed + logged only.
    let input_sink = match devices {
        Some(d) => InputSink::Virtual(d),
        None => InputSink::None,
    };
    match &data_channel {
        Some(dc) => {
            // No launcher↔game swap on this path, so a fresh per-channel InputState
            // (never reset) is sufficient.
            let input_state = Arc::new(crate::session::input::InputState::new());
            connect_data_channel_open(
                dc,
                input_sink,
                None,
                input_state,
                width,
                height,
                input_channel_mode,
                None, // the demo path keeps no session metrics: its pong has no `frames`
            );
            tracing::info!("created 'input' DataChannel ({input_channel_mode}, agent side)");
        }
        None => tracing::warn!(
            token = "datachannel-create-returned-nothing",
            "create-data-channel returned no object"
        ),
    }

    Ok((pipeline, webrtc, data_channel, audio_webrtc))
}

// Split pipeline: source ⇢ interpipe ⇢ encode (the launcher↔game swap path).
//
//   • a per-app SOURCE pipeline  : <source> → [scale → convert (sw)] → caps → interpipesink
//   • the persistent ENCODE pipe : interpipesrc → queue → [vapostproc (VA)] → encoder
//                                   → … → webrtcbin (+ audio)
//
// The VA GPU convert must live in the ENCODE pipe, not the source: there it is paced by
// the encoder and shares the encoder's VADisplay. The source just carries the
// compositor's system RGBx across the interpipe.
//
// The encode pipeline, and so the WebRTC transport, is NEVER structurally touched on a
// swap — only `interpipesrc.listen-to` is re-pointed at the new source's interpipesink,
// which is what keeps webrtcbin from renegotiating. Verify with the agent logging exactly
// one `offer created` for the whole session, across every swap.
// (`.claude/rules/gstreamer-gotchas.md`, gst-interpipe entry.)

/// Build one per-app SOURCE pipeline: the compositor (or videotestsrc) capturing
/// the app, normalized to [`raw_video_caps`], terminating at an `interpipesink`
/// named `sink_name`. The encode pipeline's `interpipesrc` listens to that name.
///
/// `forward-eos=false` is load-bearing: tearing this source down on a swap must NOT
/// propagate EOS across the interpipe to the live encoder, which would end the encode
/// pipeline and kill the transport. The compositor's Wayland socket is announced on THIS
/// pipeline's bus; the caller (AppSource) catches it and launches the app container.
pub fn build_source_pipeline(
    cfg: &SessionConfig,
    devices: Option<Arc<VirtualDevices>>,
    sink_name: &str,
) -> Result<gst::Pipeline> {
    let pipeline = gst::Pipeline::new();
    let (width, height, fps) = (cfg.stream.width, cfg.stream.height, cfg.stream.fps);
    tracing::info!(
        "source pipeline '{sink_name}': {width}x{height}@{fps}, source={}",
        if cfg.use_test_src {
            "videotestsrc"
        } else {
            "waylanddisplaysrc"
        }
    );

    let video_tail = build_video_source(&pipeline, cfg, devices.as_deref())?;
    let interpipesink = build_source_interpipe_sink(sink_name)?;

    pipeline.add(&interpipesink)?;
    gst::Element::link_many([&video_tail, &interpipesink])
        .context("failed to link source pipeline")?;
    Ok(pipeline)
}

/// The per-app source pipeline's terminating `interpipesink`. Factored out of
/// [`build_source_pipeline`] so its retention/EOS config is unit-testable.
fn build_source_interpipe_sink(sink_name: &str) -> Result<gst::Element> {
    gst::ElementFactory::make("interpipesink")
        .name(sink_name)
        .property("sync", false)
        .property("async", false)
        // GstInterPipeSink subclasses GstAppSink, which by default holds a ref to the last
        // GstSample forever. On the Vulkan path that sample also pins the compositor's
        // ParentBufferMeta child and so an encode-src ring slot, alive after every real
        // consumer reaches NULL: one slot of the HEVC pin's ring-depth=2 lost for good, so
        // the compositor grows its ring instead. Quasar never reads `last-sample`. Also
        // unblocks safe teardown.
        .property("enable-last-sample", false)
        // Never forward EOS to listeners: tearing this source down on a swap must not
        // end the live encode pipeline that is (or was) listening.
        .property("forward-eos", false)
        .property("forward-events", true)
        // Drop buffers with no ready listener so a not-yet-switched source never blocks.
        .property("drop", true)
        .build()
        .context("interpipesink not found — is gst-interpipe installed in the image?")
}

/// Build just the scale stage, for tests that exercise the resolution lever against a
/// live pipeline without standing up encode + webrtcbin (`runner`'s metrics-echo test).
#[cfg(test)]
pub(crate) fn build_scale_stage_for_test(cfg: &SessionConfig) -> Result<ScaleStage> {
    build_scale_stage(cfg, None)
}

/// Everything [`build_encode_pipeline`] hands back to the runner. A struct rather than a
/// tuple: a positional `.6`/`.7` at the call site is how two handles get swapped silently.
pub struct EncodePipeline<T> {
    /// The persistent encode pipeline. PLAYING for the whole session, across every swap.
    pub pipeline: gst::Pipeline,
    /// The session's transport, attached at the encoded-frame boundary.
    pub transport: T,
    /// The `interpipesrc` whose `listen-to` the runner re-points on a swap.
    pub interpipesrc: gst::Element,
    /// The encode-side resolution lever, metrics echo and IDR pairing already wired.
    /// Behind an `Arc` because the ABR ladder holds it too.
    pub resolution_lever: Arc<abr_glue::EncodeResolutionLever>,
}

/// Whether a session assigned `cfg` can change its external (encoded) resolution live:
/// the agent publishes this as `external_resize_supported` and validates
/// `session_display_update.stream_*` against it.
///
/// Keys on the EFFECTIVE encoder. A Vulkan host running an AV1 session falls back to the
/// vendor HW encoder, so that session does have a lever even though the host's configured
/// path does not. Agrees with the `ScaleStage` the runner later builds because both go
/// through [`scale_stage::supports_external_resize`].
///
/// Must NOT call [`effective_encoder`]: that probes the registry (needing `gst::init`),
/// while this is answered on the control-message path before any pipeline or session
/// thread exists. The only per-session indirection is Vulkan × AV1, and both landing
/// sites (NVENC, VA) have a scaler, so the answer is `true` without knowing which wins.
/// With neither registered the session cannot launch, so there is nothing to report.
pub fn external_resize_supported(cfg: &SessionConfig) -> bool {
    if cfg.encoder == EncoderChoice::Vulkan && cfg.stream.codec == crate::session::Codec::Av1 {
        return true;
    }
    scale_stage::supports_external_resize(cfg.encoder, cfg.stream.codec)
}

/// Build the persistent ENCODE pipeline: `interpipesrc` (listening to
/// `initial_sink_name`) → encoder → parser, then attach transport `T` at the parser's src
/// pad (the encoded-frame boundary), which builds what follows it, audio included.
///
/// This pipeline stays PLAYING for the whole session, across every swap, so the
/// transport never renegotiates. The runner re-points `interpipesrc.listen-to` on a swap.
#[allow(clippy::too_many_arguments)]
pub fn build_encode_pipeline<T: Transport>(
    cfg: &SessionConfig,
    out_tx: OutTx,
    devices: Option<Arc<VirtualDevices>>,
    input_state: Arc<crate::session::input::InputState>,
    initial_sink_name: &str,
    session_metrics: Arc<SessionMetrics>,
    va_ctx: Option<&gst::Context>,
    trace_tx: TraceTx,
    session_id: String,
    encoder_factory: &str,
    ownership: Arc<crate::session::owner::Ownership>,
    count_first_keyframe: bool,
) -> Result<EncodePipeline<T>> {
    // `cfg.encoder` is already the effective encoder (the runner ran
    // `resolve_effective_encoder` first), so every arm below keys on it, and
    // `encoder_factory` is the exact element name that resolution found.
    let pipeline = gst::Pipeline::new();
    let codec = cfg.stream.codec;
    let effective_profile = resolve_codec_profile(cfg, codec)?;

    // The swap boundary: interpipesrc pulls from whichever source's interpipesink
    // `listen-to` names. Caps are pinned so the offer's video format is known before any
    // frame flows; `allow-renegotiation=false` because the caps never change.
    //
    // `do-timestamp=false` is load-bearing (#68). Source and encode pipelines share one
    // `SystemClock` + base time (`runner::run_blocking`), so the source's PTS are already
    // valid running-time here and pass through untouched — and every source stamps in the
    // same timebase, so re-pointing `listen-to` introduces no PTS jump (`stream-sync`
    // stays at its default; `restart-ts` must never be used). `do-timestamp=true`
    // re-stamps each buffer at its bursty arrival instant, and rtpgccbwe then misreads a
    // clean LAN as congested: the estimate collapses to ~245 kbps and the encoder is
    // backpressured to ~0.5 fps. (`.claude/rules/gstreamer-gotchas.md`.)
    let raw_caps = raw_video_caps(cfg);
    let interpipesrc = gst::ElementFactory::make("interpipesrc")
        .name(format!("{initial_sink_name}-encsrc"))
        .property("listen-to", initial_sink_name)
        .property("is-live", true)
        .property("do-timestamp", false)
        .property_from_str("format", "time")
        .property("allow-renegotiation", false)
        .property("caps", &raw_caps)
        .build()
        .context("interpipesrc not found — is gst-interpipe installed in the image?")?;
    // The encoder input says what the source says: the compositor's NV12 is BT.601, or
    // BT.709 under a PyroWave grant (#1227). Read from the source actually listened to.
    if let Some(pad) = interpipesrc.static_pad("src") {
        pyrowave_branch::tag_caps_with_source_colorimetry(&pad);
    }
    // A short leaky queue decouples the interpipe pull from the encoder thread and drops
    // stale frames across a switch rather than building latency.
    let queue = gst::ElementFactory::make("queue")
        .property("max-size-buffers", cfg.queue_buffers)
        .property("max-size-bytes", 0u32)
        .property("max-size-time", 0u64)
        .property_from_str("leaky", "downstream")
        .build()
        .context("queue not found")?;

    let encoder = build_encoder_element(cfg, codec, va_ctx, encoder_factory)?;
    // VA path: the GPU convert (system RGBx → memory:VAMemory NV12) must sit between the
    // leaky queue and the encoder in THIS pipeline, not the source. Here it is paced by
    // the encoder and shares the encoder's VADisplay through normal GstContext
    // propagation; a `vapostproc` in the decoupled source pipeline instead runs
    // 60fps-ahead and contends for that VADisplay, roughly halving throughput.
    //
    // This stage is also the external-resolution lever: its tail capsfilter is the one
    // size in the graph that may move at runtime (`ScaleStage::set_size`), which is why
    // the whole handle goes back to the runner.
    let scale = build_scale_stage(cfg, va_ctx)?;
    let gpu_convert = scale.elements.clone();

    let BitstreamChain {
        encoder_capsfilter: h264_capsfilter,
        parser,
    } = build_bitstream_chain(codec, effective_profile)?;

    pipeline.add_many([&interpipesrc, &queue, &encoder, &h264_capsfilter, &parser])?;
    if !gpu_convert.is_empty() {
        pipeline.add_many(gpu_convert.iter())?;
    }
    // Link interpipesrc → queue → [GPU convert stage →] encoder → parser: the encode
    // chain ends at the encoded-frame boundary; the transport takes it from there.
    let mut chain: Vec<&gst::Element> = vec![&interpipesrc, &queue];
    chain.extend(gpu_convert.iter());
    chain.extend_from_slice(&[&encoder, &h264_capsfilter, &parser]);
    gst::Element::link_many(chain).context("failed to link encode chain")?;

    // Time each frame across the encoder + count frames/bytes. Pad probes on existing
    // elements: no graph change, so webrtcbin never renegotiates.
    //
    // Leak-bisection diagnostic: `QUASAR_DIAG_NO_OBS` skips every agent-side probe/signal
    // attachment so a per-session element leak can be attributed to the observability
    // layer or exonerated. Not for production — metrics windows come out empty.
    let diag_no_obs = std::env::var("QUASAR_DIAG_NO_OBS")
        .map(|v| v == "1")
        .unwrap_or(false);
    if !diag_no_obs {
        let forced_gop = forced_keyframe_gop_for(cfg.encoder, &encoder);
        attach_encode_probes(
            &encoder,
            session_metrics.clone(),
            cfg.latency_probe,
            forced_gop,
            count_first_keyframe,
        );
        attach_queue_probes(&queue, session_metrics.clone());
    }

    // G1 buffer-reuse gate: on the Vulkan-image path, verify the compositor's
    // ParentBufferMeta child survives interpipesink→interpipesrc→queue→encoder. Warns
    // once if a meta-stripping element reopened the gate; otherwise silent.
    if caps::vulkan_image_transport(cfg) {
        attach_vulkan_parent_meta_probe(&encoder);
    }

    // Diagnostic: localise a scrambled-RTP-TS defect to encoder input vs output PTS.
    // Knob: QUASAR_TRACE_ENC_PTS.
    if std::env::var("QUASAR_TRACE_ENC_PTS")
        .map(|v| v != "0" && !v.is_empty())
        .unwrap_or(false)
    {
        attach_encoder_pts_trace(&encoder);
    }

    // Capture the raw encoded bitstream to a file, to decode offline (content vs
    // profile/colorimetry) or feed the harness's strict ffmpeg decode gate. Knob:
    // QUASAR_CAPTURE_BITSTREAM=<path>, with QUASAR_CAPTURE_H264 as a legacy alias;
    // BITSTREAM wins if both are set.
    if let Some(path) = capture_path_from(&|k| std::env::var(k).ok()) {
        // Probe the ENCODER src, not the parser src: the parser src showed 0 buffers
        // despite vaBeginPicture>0.
        attach_bitstream_capture(&encoder, &path);
    }

    // The resolution lever is built here, not in the runner, because the ABR ladder
    // needs it at arm time. One `Arc`, two owners: the runner's manual PATCH path and the
    // ladder's `on_window` closure.
    let resolution_lever = resolution_lever_with_echo(scale, encoder.clone(), &session_metrics);
    // A PyroWave grant takes the raw frames, at the launch stream size, off the queue ahead
    // of the scale stage, by a probe: the encode graph is the same with or without it.
    // A grant rides only a WebTransport assign; an adoption's rebuild keeps it without the
    // sender, which the adoption attaches after (amendment 106 (d)).
    let pyrowave_feed = cfg.pyrowave.is_some().then_some(()).and_then(|()| {
        pyrowave_branch::feed_at(queue.static_pad("src")?, &raw_caps)
            .map_err(|e| {
                tracing::warn!(
                    token = "pyrowave-feed-unavailable",
                    "no PyroWave for this session on this encode path: {e:#}"
                )
            })
            .ok()
    });
    let transport = T::attach(EncodedSession {
        cfg: cfg.clone(),
        pipeline: pipeline.clone(),
        video: parser.static_pad("src").context("parser has no src pad")?,
        encoder,
        lever: resolution_lever.clone(),
        metrics: session_metrics,
        out_tx,
        devices,
        input_state,
        trace_tx,
        session_id,
        observe: !diag_no_obs,
        pyrowave_feed,
        ownership,
    })?;

    Ok(EncodePipeline {
        pipeline,
        transport,
        interpipesrc,
        resolution_lever,
    })
}

/// The transport-wide congestion control RTP header-extension URI Chrome negotiates.
/// Matches webrtcsink's `RTP_TWCC_URI`.
const RTP_TWCC_URI: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

/// The extmap id TWCC is declared under. Any free one-byte id (1–14) works; webrtcbin
/// allocates its own extension ids (mid, rid) around ids already in caps.
const TWCC_EXT_ID: u32 = 5;

/// Absolute capture time RTP header-extension URI (Chrome implements it for end-to-end
/// delay estimation). A UQ32.32 NTP-64 timestamp per packet: the hardware-independent g2g
/// foundation that replaces the pixel-overlay instrument on zero-copy DMABuf paths.
const ABS_CAPTURE_TIME_URI: &str = "http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time";

/// Extmap id for abs-capture-time. Must be in the one-byte-header range 1–14 and distinct
/// from TWCC's 5. webrtcbin derives `a=extmap:6 <URI>` from the payloader caps.
const ABS_CAPTURE_TIME_EXT_ID: u32 = 6;

/// How a test that needs the toolchain image's GStreamer returns where that is missing
/// (`make test-rust`'s devtools image, CI's node-agent job): named in the run's summary, or
/// failed when `QUASAR_REQUIRE_LIVE_WEBRTC` is set (#571, #1785). Never for an element that
/// registers only with a GPU (`vulkanscale`): CI sets the flag on runners that have none, so
/// such a test calls `self_skip("needs a GPU: ...")`.
#[cfg(test)]
pub(crate) fn live_skip(why: &str) {
    assert!(
        std::env::var_os("QUASAR_REQUIRE_LIVE_WEBRTC").is_none(),
        "{why}, and QUASAR_REQUIRE_LIVE_WEBRTC is set"
    );
    crate::test_skip::self_skip(&format!("needs the toolchain image: {why}"));
}

/// Whether this image has every element the calling test needs; [`live_skip`]s if not.
#[cfg(test)]
pub(crate) fn elements_or_skip(needed: &[&str]) -> bool {
    gstreamer::init().unwrap();
    let missing: Vec<_> = needed
        .iter()
        .filter(|name| gstreamer::ElementFactory::find(name).is_none())
        .collect();
    if !missing.is_empty() {
        live_skip(&format!("this image has no {missing:?}"));
    }
    missing.is_empty()
}

#[cfg(test)]
mod self_skip_tests {
    #[test]
    #[ignore = "child process of a_missing_element_is_named_and_fails_under_the_require_flag"]
    fn child_needs_a_missing_element() {
        assert!(!super::elements_or_skip(&["quasar-no-such-element"]));
    }

    /// In a child process: the flag is process-wide, and the line goes past libtest's capture.
    #[test]
    fn a_missing_element_is_named_and_fails_under_the_require_flag() {
        let name = "session::pipeline::self_skip_tests::child_needs_a_missing_element";
        let run = |required: bool| {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", name, "--ignored"]);
            child.env_remove("QUASAR_REQUIRE_LIVE_WEBRTC");
            if required {
                child.env("QUASAR_REQUIRE_LIVE_WEBRTC", "1");
            }
            let out = child.output().unwrap();
            let text = [out.stdout, out.stderr].concat();
            (
                out.status.success(),
                String::from_utf8_lossy(&text).into_owned(),
            )
        };
        let why = "needs the toolchain image: this image has no [\"quasar-no-such-element\"]";
        let line = format!("SELF-SKIP {name}: {why}\n");
        let (passed, text) = run(false);
        assert!(passed && text.contains(&line), "{text}");
        let (passed, text) = run(true);
        assert!(!passed && !text.contains(&line), "{text}");
        assert!(text.contains("LIVE_WEBRTC is set"), "{text}");
    }
}

#[cfg(test)]
pub(crate) mod takeover_tests;

#[cfg(test)]
mod source_interpipe_tests {
    use super::build_source_interpipe_sink;
    use gstreamer::prelude::*;

    /// The source interpipesink must NOT retain the last GstSample: on the Vulkan path a
    /// retained sample pins the compositor's ParentBufferMeta child and so an encode-src
    /// ring slot for good.
    /// `drop=true` is also load-bearing: a not-yet-switched source must never block.
    #[test]
    fn source_sink_does_not_retain_last_sample() {
        if !super::elements_or_skip(&["interpipesink", "interpipesrc"]) {
            return;
        }
        let sink = build_source_interpipe_sink("g1-retention-test").unwrap();
        assert!(
            !sink.property::<bool>("enable-last-sample"),
            "source interpipesink must disable last-sample retention (G1 gate, spec 2c)"
        );
        assert!(sink.property::<bool>("drop"));
    }

    use super::external_resize_supported;
    use crate::session::{EncoderChoice, SessionConfig};

    fn cfg_for(encoder: EncoderChoice, codec: crate::session::Codec) -> SessionConfig {
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.encoder = encoder;
        let stream = crate::session::StreamParams {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 8000,
            h264_profile: "constrained-baseline".to_string(),
            codec,
            abr_floor_kbps: 0,
            mic: false,
        };
        SessionConfig::for_assignment_with(&settings, stream, None)
    }

    // The agent answers this synchronously, before any pipeline exists, and it must agree
    // with the `ScaleStage` the runner later builds. Vulkan h264 and h265 are `false` in
    // THIS environment for one reason only — no `vulkanscale` factory registered (#501);
    // on an image whose gst-wayland-display pin carries it they are `true`, and
    // `vulkan_resize_validated_for_codec` no longer holds any codec back. Vulkan × AV1 is
    // `true` regardless: it falls back per session to a vendor HW encoder that always has
    // a scaler.
    #[test]
    fn external_resize_supported_matches_the_scale_stage_matrix() {
        use crate::session::Codec;
        if super::scale_stage::vulkanscale_present() {
            // The Vulkan x h264/h265 rows below assume it is absent (#533); see
            // scale_stage's paired "_with_vulkanscale" tests for that case.
            return crate::test_skip::self_skip("this registry carries vulkanscale");
        }
        for (encoder, codec, want) in [
            (EncoderChoice::Openh264, Codec::H264, true),
            (EncoderChoice::Va, Codec::H264, true),
            (EncoderChoice::Nvenc, Codec::H264, true),
            (EncoderChoice::Nvenc, Codec::Av1, true),
            (EncoderChoice::Vulkan, Codec::H264, false),
            (EncoderChoice::Vulkan, Codec::H265, false),
            // Per-session vendor-HW fallback: no vulkanav1enc, so this session encodes on
            // NVENC/VA and can be resized live.
            (EncoderChoice::Vulkan, Codec::Av1, true),
        ] {
            assert_eq!(
                external_resize_supported(&cfg_for(encoder, codec)),
                want,
                "{encoder:?} x {codec:?}"
            );
        }
    }

    // No GStreamer registry, no gst::init: the agent calls this on the control-message
    // path, where a registry probe would panic (and did — three agent tests caught it).
    #[test]
    fn external_resize_supported_needs_no_gstreamer_init() {
        // Deliberately no gst::init() here.
        assert!(external_resize_supported(&cfg_for(
            EncoderChoice::Nvenc,
            crate::session::Codec::H264
        )));
    }
}

#[cfg(test)]
mod capture_path_tests {
    use super::capture_path_from;

    #[test]
    fn a_blank_capture_path_does_not_shadow_the_legacy_alias() {
        for blank in ["", "  "] {
            let lookup = crate::test_env::lookup(&[
                ("QUASAR_CAPTURE_BITSTREAM", blank),
                ("QUASAR_CAPTURE_H264", "/tmp/a.h264"),
            ]);
            assert_eq!(capture_path_from(&lookup).as_deref(), Some("/tmp/a.h264"));
        }
        let lookup = crate::test_env::lookup(&[("QUASAR_CAPTURE_H264", " ")]);
        assert_eq!(capture_path_from(&lookup), None);
    }
}

#[cfg(test)]
mod forced_keyframe_gop_tests {
    use super::*;
    use crate::session::{Codec, SessionConfig, StreamParams};

    #[test]
    fn tracker_gop_reads_encoder_property_at_non_60_fps() {
        gst::init().unwrap();
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.encoder = EncoderChoice::Openh264;
        settings.gop = 60;
        let stream = StreamParams {
            width: 1920,
            height: 1080,
            fps: 120,
            bitrate_kbps: 8000,
            h264_profile: "constrained-baseline".to_string(),
            codec: Codec::H264,
            abr_floor_kbps: 0,
            mic: false,
        };
        let cfg = SessionConfig::for_assignment_with(&settings, stream, None);
        // `build_encoder_element` writes `effective_gop(60, 120) = 120` to `openh264enc`'s
        // `gop-size` property (the same property name NVENC exposes).
        let encoder = build_encoder_element(&cfg, Codec::H264, None, "openh264enc")
            .expect("build encoder element");
        let gop = forced_keyframe_gop_for(EncoderChoice::Nvenc, &encoder);
        assert_eq!(
            gop,
            Some(120),
            "tracker GOP at 120 fps must come from the element (120), not raw cfg.gop (60)"
        );

        // Drive the tracker probe with the read-back GOP: a keyframe at frame 90 is forced
        // (< 120), whereas using raw cfg.gop = 60 would misclassify it as scheduled (>= 60).
        let src = gstreamer_app::AppSrc::builder().build();
        let probe_el = gst::ElementFactory::make("identity").build().unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .unwrap();
        let pipe = gst::Pipeline::new();
        pipe.add_many([src.upcast_ref::<gst::Element>(), &probe_el, &sink])
            .unwrap();
        gst::Element::link_many([src.upcast_ref::<gst::Element>(), &probe_el, &sink]).unwrap();
        let metrics = Arc::new(SessionMetrics::new("off", 120));
        attach_encode_probes(&probe_el, metrics.clone(), false, gop, false);

        pipe.set_state(gst::State::Playing).unwrap();
        // Frame 0: initial K; frames 1..=89: D; frame 90: K (forced under GOP=120);
        // frames 91..=209: D (119 deltas); frame 210: K (scheduled at +120).
        let mut pattern = vec![true];
        pattern.extend(std::iter::repeat_n(false, 89));
        pattern.push(true);
        pattern.extend(std::iter::repeat_n(false, 119));
        pattern.push(true);
        for is_key in pattern {
            let mut buf = gst::Buffer::with_size(64).unwrap();
            if !is_key {
                buf.get_mut()
                    .unwrap()
                    .set_flags(gst::BufferFlags::DELTA_UNIT);
            }
            src.push_buffer(buf).unwrap();
        }
        src.end_of_stream().unwrap();
        let bus = pipe.bus().unwrap();
        let msg = bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(5),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        assert!(matches!(
            msg.as_ref().map(|m| m.view()),
            Some(gst::MessageView::Eos(_))
        ));
        pipe.set_state(gst::State::Null).unwrap();

        let w = metrics.drain_window(std::time::Instant::now());
        assert_eq!(w.encoder_forced_keyframes, Some(1));
    }
}
