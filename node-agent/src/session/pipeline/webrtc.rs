//! WebRTC negotiation + signaling glue: offer/answer creation, SDP munging, ICE
//! trickle, DataChannel input wiring, connection-state observation and the webrtcbin
//! factory. Transport implementation #1 (the `[transport slot]` of the media path).
//!
//! Wire contract: `protocol/signaling.md`. The TWCC / abs-capture-time RTP-extension
//! constants live in `super`, shared with the payloader caps in
//! `super::build_encode_pipeline` and `super::rtp_ext`.

use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;

use crate::session::fec::{self, FecAction, FecController, FecControllerConfig};
use crate::session::input::InputSink;
use crate::session::metrics::SessionMetrics;
use crate::session::runner::TraceEvent;
use crate::session::signaling::{IceCandidate, PcId, SignalMsg};
use crate::session::virtual_input::VirtualDevices;

use super::{OutTx, TraceTx};

/// On `on-negotiation-needed`, create the offer (agent only).
///
/// MUST negotiate exactly once: the offer already carries the video m-line, the audio
/// m-line and the "input" DataChannel, and the pipeline is static. Chrome ≥149 answers
/// in a way that re-fires negotiation-needed right after set-remote-description, and
/// re-offering trips an internal assertion (`sdp_media_from_transceiver: mline`) that
/// SIGABRTs the agent. Multi-session means a new webrtcbin per peer, each negotiating
/// once, so this is an invariant, not a workaround.
///
/// `session_id` reaches the "offer created" line, which the qses
/// "exactly one offer per SID" log assertion greps.
pub(super) fn connect_negotiation_needed(
    webrtc: &gst::Element,
    out_tx: OutTx,
    pc: PcId,
    session_id: String,
    numbering: OfferNumbering,
) {
    let weak = webrtc.downgrade();
    let offered = std::sync::atomic::AtomicBool::new(false);
    webrtc.connect("on-negotiation-needed", false, move |_values| {
        let webrtc = weak.upgrade()?;
        if offered.swap(true, std::sync::atomic::Ordering::SeqCst) {
            tracing::info!("ignoring renegotiation request ({pc} PC negotiates once)");
            return None;
        }
        tracing::info!("negotiation needed ({pc} PC) — creating offer");
        create_offer_with_options(
            &webrtc,
            out_tx.clone(),
            pc,
            None,
            session_id.clone(),
            numbering.clone(),
        );
        None
    });
}

/// Add two fmtp parameters webrtcbin does not emit. Only the transmitted text is munged,
/// not the local description: both are receiver-side parameters the answerer acts on, not
/// transport state webrtcbin must agree with.
/// - H.264 `profile-level-id` line: `level-asymmetry-allowed=1`, so a browser may answer
///   with a different H.264 level than it receives instead of rejecting/transcoding.
/// - RTX `apt=` lines: `rtx-time=125` bounds the receiver's retransmit buffer to 125 ms;
///   a retransmit older than ~2 frame intervals only delays recovery.
fn munge_offer_sdp(sdp: &str) -> String {
    sdp.split("\r\n")
        .map(|line| {
            if line.starts_with("a=fmtp:") {
                if line.contains("profile-level-id") && !line.contains("level-asymmetry-allowed") {
                    return format!("{line};level-asymmetry-allowed=1");
                }
                if line.contains("apt=") && !line.contains("rtx-time") {
                    return format!("{line};rtx-time=125");
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// The session's ownership and the id of the transport making the offer: its offers are
/// numbered as they are made (amendment 111 O1). `None` outside a session runtime.
pub(crate) type OfferNumbering = Option<(Arc<crate::session::owner::Ownership>, u64)>;

/// Generate a new offer with fresh ICE credentials while keeping the live
/// pipeline and transceivers intact.
pub(crate) fn restart_ice(
    webrtc: &gst::Element,
    out_tx: OutTx,
    pc: PcId,
    session_id: String,
    numbering: OfferNumbering,
) {
    let options = gst::Structure::builder("offer-options")
        .field("ice-restart", true)
        .build();
    create_offer_with_options(webrtc, out_tx, pc, Some(options), session_id, numbering);
}

fn create_offer_with_options(
    webrtc: &gst::Element,
    out_tx: OutTx,
    pc: PcId,
    options: Option<gst::Structure>,
    session_id: String,
    numbering: OfferNumbering,
) {
    let webrtc2 = webrtc.clone();
    let promise = gst::Promise::with_change_func(move |reply| {
        let sdp = match session_description_from_reply(reply, "offer") {
            Ok(desc) => desc,
            Err(e) => {
                tracing::error!(
                    token = "create-offer-failed",
                    "create-offer ({pc}) failed: {e}"
                );
                return;
            }
        };
        // Before the number is taken: an offer that cannot be sent must not become the
        // answerable one.
        let sdp_text = match sdp.sdp().as_text() {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(
                    token = "offer-serialize-failed",
                    "offer ({pc}) SDP failed to serialize: {e}"
                );
                return;
            }
        };
        // The guard must not outlive this statement: `webrtcbin` is called below.
        let offer_seq = numbering
            .as_ref()
            .map(|(ownership, transport)| ownership.lock().offer_created(pc, *transport));
        if offer_seq == Some(None) {
            tracing::info!(
                token = "signaling-offer-from-retired-transport",
                "{pc} PC: dropped an offer its retired transport made"
            );
            return;
        }
        webrtc2.emit_by_name::<()>("set-local-description", &[&sdp, &None::<gst::Promise>]);
        let text = munge_offer_sdp(&sdp_text);
        // The TWCC negotiation surface (extmap + rtcp-fb): both absent is normal with ABR
        // off, but with ABR armed either one missing means rtpgccbwe is blind. The
        // abs-capture-time extmap must always be present (always-on extension). The
        // `session=<id>` field is what the qses "one offer per SID" assertion greps.
        tracing::info!(
            "offer created ({pc} PC, {} bytes) session={session_id} — twcc extmap={} \
             rtcp-fb-transport-cc={} abs-capture-time extmap={} — sending to peer",
            text.len(),
            text.contains(super::RTP_TWCC_URI),
            text.contains("transport-cc"),
            text.contains(super::ABS_CAPTURE_TIME_URI),
        );
        let _ = out_tx.send(SignalMsg::offer(text, pc, offer_seq.flatten()));
    });
    webrtc.emit_by_name::<()>("create-offer", &[&options, &promise]);
}

fn create_answer(webrtc: &gst::Element, out_tx: OutTx) {
    let webrtc2 = webrtc.clone();
    let promise = gst::Promise::with_change_func(move |reply| {
        let sdp = match session_description_from_reply(reply, "answer") {
            Ok(desc) => desc,
            Err(e) => {
                tracing::error!(token = "create-answer-failed", "create-answer failed: {e}");
                return;
            }
        };
        webrtc2.emit_by_name::<()>("set-local-description", &[&sdp, &None::<gst::Promise>]);
        let text = match sdp.sdp().as_text() {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(
                    token = "answer-serialize-failed",
                    "answer SDP failed to serialize: {e}"
                );
                return;
            }
        };
        tracing::info!("answer created ({} bytes) — sending to agent", text.len());
        let _ = out_tx.send(SignalMsg::answer(text, None));
    });
    webrtc.emit_by_name::<()>("create-answer", &[&None::<gst::Structure>, &promise]);
}

// ─────────────────────────────────────────────────────────────────────────────
// Shared element builders + callbacks
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn make_webrtcbin() -> Result<gst::Element> {
    gst::ElementFactory::make("webrtcbin")
        .name("sendrecv")
        // max-bundle: one transport for everything (video + audio + DataChannel).
        .property_from_str("bundle-policy", "max-bundle")
        .build()
        .context("webrtcbin not found — is gstreamer1.0-plugins-bad installed?")
}

/// #425: set the rtpbin jitter-buffer target (ms) on the AUDIO webrtcbin. NEVER call it on
/// the video webrtcbin — the video PC's buffering is untouched by design. Knob:
/// `QUASAR_MIC_JITTER_MS`.
///
/// The audio PC's only receive direction is the microphone, so this is the mic receive-leg
/// jitter buffer; webrtcbin's 200 ms default dominated the ~250 ms round-trip measured on
/// the mic loopback test. `find_property`-guarded so a future binding regression warns
/// instead of panicking.
pub(super) fn set_audio_receive_latency(webrtc: &gst::Element, latency_ms: u32) {
    if webrtc.find_property("latency").is_none() {
        tracing::warn!(
            token = "mic-jitter-latency-unavailable",
            "audio webrtcbin has no 'latency' property on this build — \
             QUASAR_MIC_JITTER_MS ({latency_ms} ms) not applied, mic receive \
             latency stays at the webrtcbin default (200 ms)"
        );
        return;
    }
    webrtc.set_property("latency", latency_ms);
    // Grep this token post-deploy to confirm the audio PC took the configured target.
    tracing::info!(
        token = "mic-jitter-latency-applied",
        "audio webrtcbin latency = {latency_ms} ms (QUASAR_MIC_JITTER_MS; mic receive \
         leg only — video PC unaffected)"
    );
}

/// The real `a=mid` of the m-line at `index` in webrtcbin's local description. webrtcbin's
/// mids are not the bare index (it emits `video0`, `audio1`), and Chrome ≥149 rejects an
/// ICE candidate whose `sdpMid` matches no mid in the remote description, so mirroring the
/// index silently breaks ICE there.
fn mid_for_mline(webrtc: &gst::Element, index: u32) -> Option<String> {
    let desc = webrtc
        .property::<Option<gstreamer_webrtc::WebRTCSessionDescription>>("local-description")?;
    let media = desc.sdp().media(index)?;
    media.attribute_val("mid").map(|s| s.to_string())
}

/// Enable NACK-driven RTX on the video transceiver (index 0). Fails open: RTX is a
/// resilience optimisation, so a missing transceiver or `do-nack` logs and continues.
pub(super) fn enable_video_rtx(webrtc: &gst::Element) {
    let transceiver = webrtc.emit_by_name::<Option<gstreamer_webrtc::WebRTCRTPTransceiver>>(
        "get-transceiver",
        &[&0i32],
    );
    match transceiver {
        Some(t) if t.find_property("do-nack").is_some() => {
            t.set_property("do-nack", true);
            tracing::info!("enabled NACK/RTX on the video transceiver (do-nack=true)");
        }
        Some(_) => tracing::warn!(
            token = "rtx-no-do-nack",
            "video transceiver has no 'do-nack' — RTX not enabled"
        ),
        None => tracing::warn!(
            token = "rtx-transceiver-missing",
            "could not fetch video transceiver — RTX not enabled"
        ),
    }
}

/// Enable send-side ULPFEC/RED on the video transceiver (index 0), so a receiver on a
/// lossy link reconstructs immediately rather than waiting on a NACK/RTX round-trip or the
/// next keyframe. Knob: `QUASAR_FEC_PERCENTAGE`. Fails open like [`enable_video_rtx`].
///
/// `negotiate == false` leaves the transceiver untouched (no `red`/`ulpfec` in the offer).
/// `negotiate == true` sets `fec-type=ulp-red` and `fec-percentage=initial_pct` EVEN AT 0:
/// the `auto` premise is to negotiate those lines up front while no repair data flows, so
/// [`spawn_fec_controller`] can ramp 0→N→0 with no SDP renegotiation.
pub(super) fn enable_video_fec(webrtc: &gst::Element, negotiate: bool, initial_pct: u32) {
    if !negotiate {
        return;
    }
    let transceiver = webrtc.emit_by_name::<Option<gstreamer_webrtc::WebRTCRTPTransceiver>>(
        "get-transceiver",
        &[&0i32],
    );
    match transceiver {
        Some(t)
            if t.find_property("fec-type").is_some()
                && t.find_property("fec-percentage").is_some() =>
        {
            // Enum property, so `set_property_from_str` (.claude/rules/gstreamer-gotchas.md);
            // the typed `WebRTCFECType` is feature-gated off in gstreamer-webrtc 0.23.
            t.set_property_from_str("fec-type", "ulp-red");
            t.set_property("fec-percentage", initial_pct);
            tracing::info!(
                "enabled ULPFEC/RED on the video transceiver (fec-type=ulp-red, fec-percentage={initial_pct})"
            );
        }
        Some(_) => {
            tracing::warn!(
                token = "fec-properties-missing",
                "video transceiver has no 'fec-type'/'fec-percentage' — FEC not enabled"
            )
        }
        None => tracing::warn!(
            token = "fec-transceiver-missing",
            "could not fetch video transceiver — FEC not enabled"
        ),
    }
}

/// Cumulative `(packets_lost, packets_sent)` for auto FEC, from a synchronous `get-stats`
/// walked for `remote-inbound-rtp packets-lost` (RTCP RR-derived) and `outbound-rtp
/// packets-sent`. This webrtcbin carries VIDEO ONLY (audio is a separate pipeline/PC,
/// #304), so no SSRC/kind disambiguation is needed. `None` until a counter exists.
fn poll_video_loss(webrtc: &gst::Element) -> Option<(i64, u64)> {
    let promise = gst::Promise::new();
    webrtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
    // Blocks this thread until the stats are gathered. Not on the latency path: this is a
    // dedicated 0.2 Hz poll thread.
    let _ = promise.wait();
    let reply = promise.get_reply()?;

    let mut lost: Option<i64> = None;
    let mut sent: Option<u64> = None;
    for (_field, value) in reply.iter() {
        let Ok(stat) = value.get::<gst::Structure>() else {
            continue;
        };
        // `type` is a GstWebRTCStatsType enum; read its nick string.
        let ty = stat
            .value("type")
            .ok()
            .and_then(|v| v.serialize().ok())
            .map(|s| s.to_string());
        match ty.as_deref() {
            Some("remote-inbound-rtp") => {
                // A signed cumulative counter (gint / gint64).
                let v = stat
                    .get::<i64>("packets-lost")
                    .or_else(|_| stat.get::<i32>("packets-lost").map(i64::from));
                if let Ok(v) = v {
                    lost = Some(v);
                }
            }
            Some("outbound-rtp") => {
                if let Ok(v) = stat
                    .get::<u64>("packets-sent")
                    .or_else(|_| stat.get::<u32>("packets-sent").map(u64::from))
                {
                    sent = Some(v);
                }
            }
            _ => {}
        }
    }
    match (lost, sent) {
        (None, None) => None,
        // One counter missing (no RR yet) reads as zero for that side: a clean window,
        // never a spurious arm.
        (l, s) => Some((l.unwrap_or(0), s.unwrap_or(0))),
    }
}

/// Read the configured minimum regular RTCP interval (`rtcp-min-interval`, ns) from
/// `webrtcbin`'s internal `rtpsession`, defaulting to RFC 3550's 5 s.
pub(crate) fn configured_rtcp_interval(webrtc: &gst::Element) -> std::time::Duration {
    let Some(rtpbin) = webrtc
        .downcast_ref::<gst::Bin>()
        .and_then(|b| b.by_name("rtpbin"))
        .and_then(|e| e.downcast::<gst::Bin>().ok())
    else {
        return crate::session::owner::DEFAULT_RTCP_INTERVAL;
    };
    let mut iter = rtpbin.iterate_elements();
    while let Ok(Some(elem)) = iter.next() {
        if elem.factory().is_some_and(|f| f.name() == "rtpsession")
            && elem.find_property("rtcp-min-interval").is_some()
        {
            let ns = elem.property::<u64>("rtcp-min-interval");
            if ns > 0 {
                return std::time::Duration::from_nanos(ns);
            }
        }
    }
    crate::session::owner::DEFAULT_RTCP_INTERVAL
}

fn read_u32_field(s: &gst::StructureRef, name: &str) -> Option<u32> {
    s.get::<u32>(name)
        .ok()
        .or_else(|| s.get::<i32>(name).ok().and_then(|v| u32::try_from(v).ok()))
        .or_else(|| s.get::<u64>(name).ok().and_then(|v| u32::try_from(v).ok()))
}

fn read_u64_field(s: &gst::StructureRef, name: &str) -> Option<u64> {
    s.get::<u64>(name)
        .ok()
        .or_else(|| s.get::<u32>(name).ok().map(u64::from))
        .or_else(|| s.get::<i64>(name).ok().and_then(|v| u64::try_from(v).ok()))
        .or_else(|| s.get::<i32>(name).ok().and_then(|v| u64::try_from(v).ok()))
}

fn read_rr_timestamp_field(s: &gst::StructureRef, name: &str) -> Option<u64> {
    read_u64_field(s, name).or_else(|| {
        s.get::<f64>(name)
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v * 1_000.0).round() as u64)
    })
}

/// Extract peer-receipt RTCP receiver-report evidence and the selected ICE candidate pair
/// from a video `webrtcbin` `get-stats` reply (#1781).
///
/// Matches `remote-inbound-rtp` strictly to the current non-RTX outbound video SSRC when
/// `outbound-rtp` entries are present, rejects `kind == "audio"` and `have-rb == false`,
/// and never uses the local `get-stats` query `timestamp` as RR evidence.
pub(crate) fn extract_video_stats(
    reply: &gst::StructureRef,
    configured_rtcp_interval: std::time::Duration,
) -> crate::session::owner::VideoStatsReading {
    use crate::session::media_evidence::selected_pair;
    use crate::session::owner::{VideoRrSample, VideoStatsReading};
    use std::collections::HashMap;

    let selected_pair = selected_pair(reply);

    let mut codecs: HashMap<String, String> = HashMap::new();
    let mut outbound_entries: Vec<(u32, u64, bool, Option<String>)> = Vec::new();
    let mut has_any_outbound = false;

    for (id, value) in reply.iter() {
        let Ok(stat) = value.get::<gst::Structure>() else {
            continue;
        };
        let ty = stat
            .value("type")
            .ok()
            .and_then(|v| v.serialize().ok())
            .map(|s| s.to_string());
        match ty.as_deref() {
            Some("codec") => {
                if let Ok(mime) = stat.get::<String>("mime-type") {
                    codecs.insert(id.to_string(), mime.to_ascii_lowercase());
                }
            }
            Some("outbound-rtp") => {
                has_any_outbound = true;
                let kind = stat.get::<String>("kind").ok();
                if kind.as_deref() == Some("audio") {
                    continue;
                }
                if let Some(ssrc) = read_u32_field(&stat, "ssrc") {
                    let packets_sent = read_u64_field(&stat, "packets-sent").unwrap_or(0);
                    let codec_id = stat.get::<String>("codec-id").ok();
                    outbound_entries.push((
                        ssrc,
                        packets_sent,
                        kind.as_deref() == Some("video"),
                        codec_id,
                    ));
                }
            }
            _ => {}
        }
    }

    let current_video_ssrc = outbound_entries
        .into_iter()
        .filter(|(_, _, _, codec_id)| {
            !codec_id
                .as_deref()
                .and_then(|cid| codecs.get(cid))
                .is_some_and(|mime| {
                    mime.contains("/rtx") || mime.contains("/red") || mime.contains("/ulpfec")
                })
        })
        .max_by_key(|(_, packets_sent, is_video, _)| (*is_video, *packets_sent))
        .map(|(ssrc, _, _, _)| ssrc);

    let mut rr: Option<VideoRrSample> = None;
    for (_id, value) in reply.iter() {
        let Ok(stat) = value.get::<gst::Structure>() else {
            continue;
        };
        let ty = stat
            .value("type")
            .ok()
            .and_then(|v| v.serialize().ok())
            .map(|s| s.to_string());
        if ty.as_deref() != Some("remote-inbound-rtp") {
            continue;
        }
        let kind = stat.get::<String>("kind").ok();
        if kind.as_deref() == Some("audio") {
            continue;
        }
        let rtp_source = stat.get::<gst::Structure>("gst-rtpsource-stats").ok();
        if let Some(src) = rtp_source.as_ref() {
            if src.get::<bool>("have-rb") == Ok(false) {
                continue;
            }
        }
        let Some(video_ssrc) = read_u32_field(&stat, "ssrc").or_else(|| {
            rtp_source
                .as_ref()
                .and_then(|s| read_u32_field(s, "rb-ssrc"))
        }) else {
            continue;
        };
        if has_any_outbound && Some(video_ssrc) != current_video_ssrc {
            continue;
        }
        let remote_ssrc = rtp_source
            .as_ref()
            .and_then(|s| read_u32_field(s, "ssrc"))
            .or_else(|| read_u32_field(&stat, "remote-ssrc"))
            .unwrap_or(video_ssrc);
        let packets_received = read_u64_field(&stat, "packets-received");
        let ext_highest_seq = rtp_source
            .as_ref()
            .and_then(|s| read_u32_field(s, "rb-exthighestseq"));
        let rr_timestamp = read_rr_timestamp_field(&stat, "rr-timestamp")
            .or_else(|| read_rr_timestamp_field(&stat, "remote-timestamp"))
            .or_else(|| {
                rtp_source
                    .as_ref()
                    .and_then(|s| read_u32_field(s, "rb-lsr"))
                    .filter(|&v| v > 0)
                    .map(u64::from)
            });
        if packets_received.is_none() && ext_highest_seq.is_none() && rr_timestamp.is_none() {
            continue;
        }
        rr = Some(VideoRrSample {
            video_ssrc,
            remote_ssrc,
            packets_received,
            ext_highest_seq,
            rr_timestamp,
        });
        break;
    }

    VideoStatsReading {
        rr,
        selected_pair,
        configured_rtcp_interval,
        read_started_at: None,
    }
}

/// Maximum time to wait for a video `webrtcbin` `get-stats` reply before treating stats as
/// unreadable (not routed), so a stalled `webrtcbin` task thread cannot block the
/// idle-reap loop (#1781 S2 / Seat A F4).
pub(crate) const VIDEO_STATS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Result of a bounded video `webrtcbin` `get-stats` read (#1781 S2 / R6 S5 / N3).
pub(crate) enum VideoStatsRead {
    /// The promise completed within the timeout; `None` means unreadable.
    Completed(Option<crate::session::owner::VideoStatsReading>),
    /// The wait timed out and the promise was interrupted; holding it lets the caller tell
    /// whether `webrtcbin`'s task queue still holds a ref ([`promise_still_in_flight`]) so no
    /// new `get-stats` is started while one is still in flight.
    TimedOut(gst::Promise),
}

/// True while another owner (such as `webrtcbin`'s pending task queue) still holds a ref
/// to `promise`, i.e. its mini-object refcount is > 1 (#1781 R6 S5 / N3).
pub(crate) fn promise_still_in_flight(promise: &gst::Promise) -> bool {
    use gst::glib::translate::ToGlibPtr;
    let stash: gst::glib::translate::Stash<'_, *mut gst::ffi::GstPromise, _> =
        promise.to_glib_none();
    let ptr = stash.0 as *const gst::ffi::GstMiniObject;
    // SAFETY: `promise` is a valid, live `GstPromise` (a `GstMiniObject` subclass) owned by
    // the caller for the duration of this read-only refcount/lockstate query.
    unsafe { gst::ffi::gst_mini_object_is_writable(ptr) == 0 }
}

fn wait_stats_promise(
    rx: std::sync::mpsc::Receiver<Option<crate::session::owner::VideoStatsReading>>,
    promise: gst::Promise,
    timeout: std::time::Duration,
) -> VideoStatsRead {
    match rx.recv_timeout(timeout) {
        Ok(reading) => VideoStatsRead::Completed(reading),
        Err(_) => {
            promise.interrupt();
            VideoStatsRead::TimedOut(promise)
        }
    }
}

/// Synchronously read peer RTCP receiver-report evidence and the selected ICE candidate
/// pair from the video `webrtcbin` via `get-stats` with a bounded wait (#1781).
///
/// Uses the caller-supplied `configured_rtcp_interval` (read once per transport) so the
/// runner never walks `rtpbin` on every tick. Never call under the `Ownership` lock: lock
/// order is `webrtcbin` → `Ownership`. Returns [`VideoStatsRead::TimedOut`] with the
/// interrupted promise on timeout so the caller can avoid starting another `get-stats`
/// while this one is still queued on `webrtcbin`.
pub(crate) fn read_video_stats_checked_with_timeout(
    webrtc: &gst::Element,
    configured_rtcp_interval: std::time::Duration,
    timeout: std::time::Duration,
) -> VideoStatsRead {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let promise = gst::Promise::with_change_func(move |reply| {
        let reading = match reply {
            Ok(Some(structure)) => Some(extract_video_stats(structure, configured_rtcp_interval)),
            _ => None,
        };
        let _ = tx.send(reading);
    });
    webrtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
    wait_stats_promise(rx, promise, timeout)
}

/// Synchronously read peer RTCP receiver-report evidence and the selected ICE candidate
/// pair from the video `webrtcbin` via `get-stats` using [`VIDEO_STATS_TIMEOUT`] and a
/// pre-read `configured_rtcp_interval` (#1781 R6 S5 / N3).
pub(crate) fn read_video_stats_checked(
    webrtc: &gst::Element,
    configured_rtcp_interval: std::time::Duration,
) -> VideoStatsRead {
    read_video_stats_checked_with_timeout(webrtc, configured_rtcp_interval, VIDEO_STATS_TIMEOUT)
}

/// Synchronously read peer RTCP receiver-report evidence and the selected ICE candidate
/// pair from the video `webrtcbin` via `get-stats` using [`VIDEO_STATS_TIMEOUT`] and a
/// pre-read `configured_rtcp_interval` (#1781).
#[cfg(test)]
pub(crate) fn read_video_stats_with_interval(
    webrtc: &gst::Element,
    configured_rtcp_interval: std::time::Duration,
) -> Option<crate::session::owner::VideoStatsReading> {
    match read_video_stats_checked(webrtc, configured_rtcp_interval) {
        VideoStatsRead::Completed(reading) => reading,
        VideoStatsRead::TimedOut(_) => None,
    }
}

/// Convenience wrapper reading `configured_rtcp_interval` and `get-stats` in one call
/// (for tests and one-off callers).
#[cfg(test)]
pub(crate) fn read_video_stats(
    webrtc: &gst::Element,
) -> Option<crate::session::owner::VideoStatsReading> {
    let configured = configured_rtcp_interval(webrtc);
    read_video_stats_with_interval(webrtc, configured)
}

/// Spawn the auto-FEC controller: a `window_s` (default 5 s) poll thread reading the
/// agent-local loss signal off `get-stats`, feeding the pure hysteresis [`FecController`],
/// and writing `fec-percentage` on each transition — 0→N in one step on sustained loss,
/// N→0 after a clean run.
///
/// Lifetime: it holds a `std::sync::Weak<SessionMetrics>` for liveness (the glib `WeakRef`
/// is `!Send`) and exits within one poll tick of teardown dropping it, or of `retired`
/// being set when its transport is replaced. The transceiver + webrtcbin are strong glib
/// handles, released on exit.
pub(super) fn spawn_fec_controller(
    webrtc: &gst::Element,
    cfg: FecControllerConfig,
    metrics: std::sync::Weak<SessionMetrics>,
    retired: Arc<std::sync::atomic::AtomicBool>,
    trace_tx: TraceTx,
    session_id: String,
) {
    let transceiver = webrtc.emit_by_name::<Option<gstreamer_webrtc::WebRTCRTPTransceiver>>(
        "get-transceiver",
        &[&0i32],
    );
    let transceiver = match transceiver {
        Some(t) if t.find_property("fec-percentage").is_some() => t,
        _ => {
            tracing::warn!(
                token = "fec-auto-no-fec-percentage",
                "auto FEC: video transceiver has no 'fec-percentage' — controller not started"
            );
            return;
        }
    };
    let webrtc = webrtc.clone();
    let window = std::time::Duration::from_secs(cfg.window_s.max(1));
    let arm_secs = cfg.arm_windows as u64 * cfg.window_s;
    let disarm_secs = cfg.disarm_windows as u64 * cfg.window_s;
    tracing::info!(
        "auto FEC controller armed: window={}s, arm={} windows (≈{}s ≥{}% loss), \
         disarm={} windows (≈{}s clean), max_flaps={}, armed_pct={}%",
        cfg.window_s,
        cfg.arm_windows,
        arm_secs,
        cfg.arm_loss_pct,
        cfg.disarm_windows,
        disarm_secs,
        cfg.max_flaps,
        cfg.armed_pct,
    );

    let log_span = tracing::Span::current();
    let spawn = std::thread::Builder::new()
        .name("quasar-fec-ctl".into())
        .spawn(move || {
            // Re-enter the session span so this thread's lines carry session=<id>.
            let _log_span = log_span.enter();
            let mut controller = FecController::new(cfg);
            let mut last: Option<(i64, u64)> = None;
            // Liveness granularity, bounding teardown latency; the loss window is `window`.
            let tick = std::time::Duration::from_millis(500);
            let mut elapsed = std::time::Duration::ZERO;
            loop {
                std::thread::sleep(tick);
                if metrics.upgrade().is_none() || retired.load(std::sync::atomic::Ordering::SeqCst)
                {
                    break; // session or transport gone — inherit teardown
                }
                elapsed += tick;
                if elapsed < window {
                    continue;
                }
                elapsed = std::time::Duration::ZERO;

                let Some((lost, sent)) = poll_video_loss(&webrtc) else {
                    continue; // no stats yet
                };
                let (dlost, dsent) = match last {
                    Some((pl, ps)) => (lost - pl, sent.saturating_sub(ps)),
                    None => {
                        // First sample seeds the baseline; no window yet.
                        last = Some((lost, sent));
                        continue;
                    }
                };
                last = Some((lost, sent));
                let loss_pct = fec::window_loss_pct(dlost, dsent);

                match controller.observe(loss_pct) {
                    Some(FecAction::Arm(pct)) => {
                        transceiver.set_property("fec-percentage", pct);
                        tracing::info!(
                            "fec auto-armed: loss={loss_pct:.2}% over {arm_secs}s → {pct}% \
                             (armed FEC overhead counts against the tier ceiling)"
                        );
                        emit_fec_event(&trace_tx, &session_id, "fec_armed", loss_pct, pct);
                    }
                    Some(FecAction::Disarm) => {
                        transceiver.set_property("fec-percentage", 0u32);
                        tracing::info!("fec auto-disarmed after {disarm_secs}s clean");
                        emit_fec_event(&trace_tx, &session_id, "fec_disarmed", loss_pct, 0);
                    }
                    None => {}
                }
            }
            tracing::debug!("auto FEC controller thread exiting (session or transport gone)");
        });
    if let Err(e) = spawn {
        tracing::warn!(
            token = "fec-controller-spawn-failed",
            "auto FEC: failed to spawn controller thread: {e} — FEC stays at 0%"
        );
    }
}

/// Emit a `fec_armed` / `fec_disarmed` session-tracer event so transitions show up in the
/// diagnostic bundle and report time-series. Additive rows, no contract change.
fn emit_fec_event(
    trace_tx: &TraceTx,
    session_id: &str,
    event: &'static str,
    loss_pct: f64,
    pct: u32,
) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let payload = serde_json::json!({
        "loss_pct": (loss_pct * 100.0).round() / 100.0,
        "fec_percentage": pct,
    });
    trace_tx.try_emit(
        session_id.to_string(),
        TraceEvent {
            ts_unix_ms: ts,
            event,
            payload,
        },
    );
}

/// Trickle local ICE candidates to the peer (both roles).
pub(super) fn connect_ice_candidate(webrtc: &gst::Element, out_tx: OutTx, pc: PcId) {
    let weak = webrtc.downgrade();
    webrtc.connect("on-ice-candidate", false, move |values| {
        let mline_index = match values[1].get::<u32>() {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(
                    token = "ice-candidate-mline-failed","on-ice-candidate ({pc}): mline index extraction failed: {e} — skipping candidate");
                return None;
            }
        };
        let candidate = match values[2].get::<String>() {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(
                    token = "ice-candidate-string-failed","on-ice-candidate ({pc}): candidate string extraction failed: {e} — skipping candidate");
                return None;
            }
        };
        // The real mid from the local description, so strict browsers accept the
        // candidate; the index string is only a fallback.
        let sdp_mid = weak
            .upgrade()
            .and_then(|w| mid_for_mline(&w, mline_index))
            .or_else(|| Some(mline_index.to_string()));
        tracing::info!("ICE candidate ({pc} PC, mline={mline_index} mid={sdp_mid:?}): {candidate}");
        let msg = SignalMsg::Ice {
            candidate: IceCandidate {
                candidate,
                sdp_mid,
                sdp_m_line_index: Some(mline_index),
            },
            pc: Some(pc),
        };
        let _ = out_tx.send(msg);
        None
    });
}

/// Read this peer connection's ICE stats once its state settles and record what they prove
/// (`session::media_evidence`). The promise closure holds nothing of the element.
fn record_media_evidence(
    webrtc: &gst::Element,
    state: gstreamer_webrtc::WebRTCICEConnectionState,
    connected_once: &Arc<std::sync::atomic::AtomicBool>,
) {
    use crate::session::media_evidence::{ice_stats, record, IceOutcome};
    use gstreamer_webrtc::WebRTCICEConnectionState as S;
    use std::sync::atomic::Ordering;
    let outcome = match state {
        S::Connected | S::Completed => IceOutcome::Connected,
        S::Failed => IceOutcome::Failed,
        _ => return,
    };
    let before = if outcome == IceOutcome::Connected {
        connected_once.swap(true, Ordering::SeqCst)
    } else {
        connected_once.load(Ordering::SeqCst)
    };
    // A failed ICE agent's stats list no candidates: what signaling delivered stands in.
    let offered = crate::session::media_evidence::offered(webrtc);
    let promise = gst::Promise::with_change_func(move |reply| {
        if let Ok(Some(reply)) = reply {
            let mut stats = ice_stats(reply);
            if stats.remote.is_empty() {
                stats.remote = offered;
            }
            record(&stats, before, outcome);
        }
    });
    webrtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
}

/// Log ICE / peer-connection transitions and release held inputs on disconnect (Wolf
/// #302). The `Connected`/`Completed` line is the transport-established acceptance signal.
///
/// `devices` is `None` on the test-src pipeline and in tests. When present,
/// `Failed`/`Closed`/`Disconnected` triggers `release_viewer()` so a key held at disconnect
/// does not stay stuck in the compositor and game; releasing on a transient `Disconnected`
/// is intentional, since a stuck key is worse than a dropped hold. With `webtransport` the
/// release goes through the session's media client: it lifts nothing unless this transport's
/// peer holds the session, and `Failed`/`Closed` end that hold.
/// `trace_tx` / `session_id` are empty on the answerer.
pub(super) fn connect_state_logging(
    webrtc: &gst::Element,
    devices: Option<Arc<VirtualDevices>>,
    webtransport: Option<crate::webtransport::WebRtcSide>,
    ice_owner: Option<(Arc<crate::session::owner::Ownership>, PcId, u64)>,
    trace_tx: Option<TraceTx>,
    session_id: String,
) {
    let ice_trace = trace_tx.clone();
    let ice_sid = session_id.clone();
    let dtls_owner = ice_owner.clone();
    // Survives ICE restarts: a failure after the first connection is a dropped session.
    let connected_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    webrtc.connect_notify(Some("ice-connection-state"), move |webrtc, _pspec| {
        let state =
            webrtc.property::<gstreamer_webrtc::WebRTCICEConnectionState>("ice-connection-state");
        tracing::info!("ICE connection state: {state:?}");
        if state == gstreamer_webrtc::WebRTCICEConnectionState::Failed {
            if let Some((ref ownership, pc, transport)) = ice_owner {
                ownership
                    .lock()
                    .record_ice_failed(pc, transport, std::time::Instant::now());
            }
        }
        // RH-07 #403: a real session's settled ICE is the media-path evidence (test
        // pipelines carry no trace channel and are not).
        if ice_trace.is_some() {
            record_media_evidence(webrtc, state, &connected_once);
        }
        // ICE may jump Checking → Completed, skipping `Connected`. Both mean established.
        if matches!(
            state,
            gstreamer_webrtc::WebRTCICEConnectionState::Connected
                | gstreamer_webrtc::WebRTCICEConnectionState::Completed
        ) {
            tracing::info!("✅ ICE CONNECTED — peer reachable, transport established");
        }
        if let Some(ref tx) = ice_trace {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            let payload = serde_json::json!({
                "kind": "ice",
                "to": format!("{state:?}").to_lowercase(),
            });
            tx.try_emit(
                ice_sid.clone(),
                TraceEvent {
                    ts_unix_ms: ts,
                    event: "webrtc.state_changed",
                    payload,
                },
            );
        }
    });
    webrtc.connect_notify(Some("connection-state"), move |webrtc, _pspec| {
        let state =
            webrtc.property::<gstreamer_webrtc::WebRTCPeerConnectionState>("connection-state");
        tracing::info!("peer connection state: {state:?}");
        if state == gstreamer_webrtc::WebRTCPeerConnectionState::Connected {
            tracing::info!("✅ PEER CONNECTION CONNECTED");
            // `connected` needs the DTLS handshake complete (amendment 111 H6). Recorded
            // under the lock the ICE failure edge takes, so the two observations are ordered.
            if let Some((ref ownership, pc, transport)) = dtls_owner {
                ownership.lock().record_dtls(pc, transport);
            }
        }
        if matches!(
            state,
            gstreamer_webrtc::WebRTCPeerConnectionState::Failed
                | gstreamer_webrtc::WebRTCPeerConnectionState::Closed
                | gstreamer_webrtc::WebRTCPeerConnectionState::Disconnected
        ) {
            let gone = state != gstreamer_webrtc::WebRTCPeerConnectionState::Disconnected;
            let gated = webtransport
                .as_ref()
                .is_some_and(|side| side.disconnected(gone));
            if let Some(d) = devices.as_ref().filter(|_| !gated) {
                if let Err(e) = d.release_viewer() {
                    tracing::warn!(
                        token = "disconnect-release-all-failed",
                        "release_all on disconnect failed: {e:#}"
                    );
                }
            }
        }
        if let Some(ref tx) = trace_tx {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            let payload = serde_json::json!({
                "kind": "connection",
                "to": format!("{state:?}").to_lowercase(),
            });
            tx.try_emit(
                session_id.clone(),
                TraceEvent {
                    ts_unix_ms: ts,
                    event: "webrtc.state_changed",
                    payload,
                },
            );
        }
    });
}

/// The DataChannel `pong` (protocol/input.md §Clock sync), with amendment 122's `frames`
/// when the session has counters.
fn data_channel_pong(
    id: i64,
    host_ts: i64,
    frames: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut pong = serde_json::json!({ "t": "pong", "id": id, "ts": host_ts });
    if let Some(frames) = frames {
        pong["frames"] = frames;
    }
    pong
}

/// Wire the "input" DataChannel: log open, and translate each inbound message into device
/// input via `sink` (`None` under `use_test_src`). With `webtransport`, only while this
/// transport's peer holds the session. `metrics` feeds `pong.frames`; it is weak because
/// the channel belongs to the encode pipeline, whose elements the metrics' hooks hold.
#[allow(clippy::too_many_arguments)]
pub(super) fn connect_data_channel_open(
    data_channel: &glib::Object,
    sink: InputSink,
    webtransport: Option<crate::webtransport::WebRtcSide>,
    input_state: std::sync::Arc<crate::session::input::InputState>,
    width: i32,
    height: i32,
    transport_mode: &'static str,
    metrics: Option<std::sync::Weak<SessionMetrics>>,
) {
    let label: String = data_channel.property("label");

    let lbl = label.clone();
    data_channel.connect("on-open", false, move |_| {
        tracing::info!("DataChannel '{lbl}' open ({transport_mode})");
        None
    });

    // A clock-sync ping or an input event. Ping `{"t":"ping","id":<n>,"tc":<epoch_ms>}`
    // gets `{"t":"pong","id":<n>,"ts":<host unix epoch ms>}` back on the same channel;
    // `ts` is in the host's `ts_unix_ms` domain, so the client's
    // `offset = hostTs − epochMidpoint` satisfies trace-format.md §4. Everything else
    // routes to `input::handle`.
    //
    // GstWebRTCDataChannel is an untyped `glib::Object` whose `WeakRef` is not `Send`, so
    // it CANNOT be captured here — take it off `values[0]`, the signal emitter
    // (.claude/rules/gstreamer-gotchas.md).
    data_channel.connect("on-message-string", false, move |values| {
        let Ok(msg) = values[1].get::<String>() else {
            return None;
        };

        // Best-effort: any parse failure or non-ping type falls through to input handling.
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&msg) {
            if v.get("t").and_then(|t| t.as_str()) == Some("ping") {
                if let Some(id) = v.get("id").and_then(|i| i.as_i64()) {
                    let host_ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as i64;
                    let frames = metrics
                        .as_ref()
                        .and_then(std::sync::Weak::upgrade)
                        .map(|m| m.pong_frames());
                    let pong_str = data_channel_pong(id, host_ts, frames).to_string();
                    if let Ok(ch) = values[0].get::<glib::Object>() {
                        ch.emit_by_name::<()>("send-string", &[&pong_str]);
                    }
                    return None; // never pass a ping to input::handle
                }
            }
        }

        let inject = || crate::session::input::handle(&msg, &sink, &input_state, width, height);
        match &webtransport {
            Some(side) => side.input(inject),
            None => inject(),
        }
        None
    });
}

/// Extract a `WebRTCSessionDescription` ("offer" or "answer") from a create-offer /
/// create-answer promise reply.
fn session_description_from_reply(
    reply: Result<Option<&gst::StructureRef>, gst::PromiseError>,
    field: &str,
) -> Result<gstreamer_webrtc::WebRTCSessionDescription> {
    let structure = reply
        .map_err(|e| anyhow!("promise error: {e:?}"))?
        .ok_or_else(|| anyhow!("promise returned no reply"))?;
    let desc = structure
        .value(field)
        .map_err(|e| anyhow!("reply has no '{field}': {e}"))?
        .get::<gstreamer_webrtc::WebRTCSessionDescription>()
        .map_err(|e| anyhow!("'{field}' is not a session description: {e}"))?;
    Ok(desc)
}

/// Why a `set-remote-description` did not apply, and whether that ends the session (#503).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SrdFailureKind {
    /// webrtcbin refused a description it could have accepted; the PC will never carry
    /// media. Fatal.
    Rejected,
    /// A second answer for an already-settled negotiation (the PC is back in `stable`).
    /// Benign, and normal on the ICE-restart path — see [`answer_is_duplicate`].
    DuplicateAnswer,
}

impl SrdFailureKind {
    /// Does this end the session?
    pub(crate) fn is_benign(self) -> bool {
        matches!(self, SrdFailureKind::DuplicateAnswer)
    }

    /// Stable string for the trace payload's `kind` field.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SrdFailureKind::Rejected => "rejected",
            SrdFailureKind::DuplicateAnswer => "duplicate_answer",
        }
    }
}

/// A `set-remote-description` that did not apply, on one PeerConnection (#503). `reason` is
/// webrtcbin's own message; for [`SrdFailureKind::Rejected`] the runner turns it into the
/// session's `error_message` via [`remote_description_failure_reason`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteDescriptionFailure {
    pub pc: PcId,
    pub reason: String,
    pub kind: SrdFailureKind,
}

/// A remote ANSWER webrtcbin accepted, carried out of the promise's change-func so the
/// runner can read what the peer agreed to. An answer that APPLIES can still reject an
/// m-line inside it (port 0 / `inactive`), which fires nothing on the
/// [`RemoteDescriptionFailure`] path. See `session::sdp_answer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteDescriptionApplied {
    pub pc: PcId,
    /// The answer text, verbatim. Parsed by the runner on its own tick — never on the
    /// GStreamer thread this is sent from.
    pub sdp: String,
}

/// Where an applied answer is reported; unbounded for the same reason as [`SrdFailTx`].
pub(crate) type SrdOkTx = tokio::sync::mpsc::UnboundedSender<RemoteDescriptionApplied>;

/// Where a rejected `set-remote-description` is reported. Unbounded tokio: `send` never
/// blocks and needs no runtime context, so the promise's change-func can call it from a
/// GStreamer thread, while the runner drains it with `try_recv` on its 100 ms tick.
pub(crate) type SrdFailTx = tokio::sync::mpsc::UnboundedSender<RemoteDescriptionFailure>;

/// Bound on a webrtcbin message carried into a log line, a trace payload, and the
/// session's `error_message`. The `serialize()` fallback below runs over an arbitrary
/// GValue: one malformed reply must not write an unbounded string to the control plane.
const MAX_WEBRTCBIN_MESSAGE_BYTES: usize = 512;

/// Truncate on a char boundary, marking that it happened.
fn bound_message(mut text: String) -> String {
    if text.len() <= MAX_WEBRTCBIN_MESSAGE_BYTES {
        return text;
    }
    let mut end = MAX_WEBRTCBIN_MESSAGE_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("… (truncated)");
    text
}

/// Classify a `set-remote-description` promise reply. `_set_description_task` replies with
/// a structure carrying an `error` GError when it refuses and with NO structure on success,
/// so `Ok(None)` is the happy path and `error` is the only failure signal short of logs.
///
/// `PromiseError::Interrupted` is NOT a rejection but GStreamer cancellation, posted when
/// a pending promise is abandoned (teardown, source swap, renegotiation); failing on it
/// turns every shutdown racing an in-flight call into a spurious `failed`. `Expired` stays
/// fatal — never applied, and nobody cancelled it.
fn remote_description_error(
    reply: Result<Option<&gst::StructureRef>, gst::PromiseError>,
) -> Option<String> {
    let structure = match reply {
        Ok(Some(s)) => s,
        // No reply structure ⇒ webrtcbin accepted the description.
        Ok(None) => return None,
        Err(gst::PromiseError::Interrupted) => {
            tracing::debug!(
                "set-remote-description promise interrupted (cancelled by teardown or \
                 renegotiation) — not a rejection"
            );
            return None;
        }
        Err(e) => return Some(bound_message(format!("promise error: {e:?}"))),
    };
    if !structure.has_field("error") {
        return None;
    }
    // Typed first (webrtcbin uses G_TYPE_ERROR), then a serialized fallback so a
    // differently-typed `error` field is never silently treated as success.
    if let Ok(err) = structure.get::<glib::Error>("error") {
        return Some(bound_message(err.to_string()));
    }
    if let Ok(text) = structure.get::<String>("error") {
        return Some(bound_message(text));
    }
    let text = structure
        .value("error")
        .ok()
        .and_then(|v| v.serialize().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "unknown error".to_string());
    Some(bound_message(text))
}

/// webrtcbin's `signaling-state` as its enum nick (`stable`, `have-local-offer`, …).
/// Untyped: the typed `WebRTCSignalingState` is feature-gated off in gstreamer-webrtc 0.23.
fn signaling_state_nick(webrtc: &gst::Element) -> Option<String> {
    webrtc
        .property_value("signaling-state")
        .serialize()
        .ok()
        .map(|s| s.to_string())
}

/// Is this answer a duplicate for an already-settled negotiation?
///
/// The ICE-restart double-answer: the control plane BUFFERS the agent's offer for a
/// session whose browser has not attached and drains it on register
/// (`signal/handler.go`), and the SPA fires `restart_ice` on websocket open, so a
/// reconnecting client gets two offers per PC and answers both. webrtcbin does not match
/// an answer to its offer generation — it applies whichever lands first, goes `stable`,
/// and refuses the second. Nothing is broken.
///
/// An answer only applies from `have-local-offer`; any other state means no outstanding
/// offer, so it is duplicate or stale, never a peer rejecting our media. `closed` is NOT
/// folded in — a closed PC takes the normal error path. Checked before the call so the
/// duplicate never reaches webrtcbin; [`error_is_stale_answer`] covers the read-to-call
/// window.
fn answer_is_duplicate(state_nick: Option<&str>) -> bool {
    matches!(state_nick, Some("stable"))
}

/// The description webrtcbin holds from `webrtc`'s peer refuses the video m-line: port 0 or
/// `a=inactive`, as `sdp_answer::parse_answer` reads one (#1781). What the runner was
/// handed is not that: a duplicate answer never reaches webrtcbin.
pub(crate) fn committed_refuses_video(webrtc: &gst::Element) -> bool {
    webrtc
        .property::<Option<gstreamer_webrtc::WebRTCSessionDescription>>("remote-description")
        .is_some_and(|d| refuses_video(d.sdp()))
}

fn refuses_video(sdp: &gstreamer_sdp::SDPMessageRef) -> bool {
    sdp.medias().any(|m| {
        m.media() == Some("video") && (m.port() == 0 || m.attribute_val("inactive").is_some())
    })
}

/// webrtcbin would act on this attribute, and no client of ours sends it.
const UNSUPPORTED_ATTRIBUTE: &[u8] = b"key-mgmt";

/// Not `SDPAttribute::key`: that panics on a name that is not UTF-8, and GStreamer's parser
/// cuts a name at 8191 bytes, through a character if it falls there.
fn is_unsupported(attribute: &gstreamer_sdp::SDPAttribute) -> bool {
    let raw: *const gstreamer_sdp::SDPAttribute = attribute;
    // SAFETY: SDPAttribute is a transparent wrapper of GstSDPAttribute, and the `key` of an
    // attribute in a parsed message is a NUL-terminated string it owns.
    let name = unsafe {
        std::ffi::CStr::from_ptr((*raw.cast::<gstreamer_sdp::ffi::GstSDPAttribute>()).key)
    };
    name.to_bytes() == UNSUPPORTED_ATTRIBUTE
}

/// Parse a client's SDP and drop its unsupported attributes, at session level and in every
/// media section. Done on the parsed message, so the names compared are the ones webrtcbin
/// will read: the parser skips blanks that a search of the text would trip over.
fn parse_remote_sdp(text: &str) -> Result<gstreamer_sdp::SDPMessage> {
    let mut sdp = gstreamer_sdp::SDPMessage::parse_buffer(text.as_bytes())
        .map_err(|e| anyhow!("failed to parse SDP: {e:?}"))?;
    // Last to first: a removal moves the later ones down.
    for i in (0..sdp.attributes_len()).rev() {
        if sdp.attribute(i).is_some_and(is_unsupported) {
            sdp.remove_attribute(i)?;
        }
    }
    for media in sdp.medias_mut() {
        for i in (0..media.attributes_len()).rev() {
            if media.attribute(i).is_some_and(is_unsupported) {
                media.remove_attribute(i)?;
            }
        }
    }
    Ok(sdp)
}

/// Does this webrtcbin message mean "you already answered this negotiation"?
///
/// The state read and the `set-remote-description` emit are not atomic, so a duplicate can
/// still reach webrtcbin. Matched defensively over the lowercased message: the
/// SCTP-association classifier matched one exact string and was dead code for months.
fn error_is_stale_answer(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("not in the correct state") && m.contains("stable")
}

/// The session-level `error_message` for a rejected remote description (#503).
///
/// Must be diagnosable alone — it reaches an operator as a `failed` session row, not the
/// agent log — so it names the PC, quotes webrtcbin, and for video states the likely
/// cause. Before #503 the failure was invisible and the session sat `running` until the
/// 300 s app-never-presented timeout.
pub(crate) fn remote_description_failure_reason(pc: PcId, webrtcbin_message: &str) -> String {
    let hint = match pc {
        PcId::Video => {
            " — the peer most likely rejected the video m-line \
                        (client cannot decode the negotiated codec)"
        }
        PcId::Audio => "",
    };
    format!("webrtc: {pc} PeerConnection rejected the remote answer: {webrtcbin_message}{hint}")
}

/// The ICE ufrag and DTLS fingerprint of an SDP's first transport: what identifies the
/// endpoint that wrote it.
fn peer_identity(sdp: &str) -> (Option<&str>, Option<&str>) {
    let attr = |name: &str| {
        sdp.lines()
            .find_map(|l| l.trim().strip_prefix(name))
            .map(str::trim)
    };
    (attr("a=ice-ufrag:"), attr("a=fingerprint:"))
}

/// Does `sdp` carry both halves of a peer's identity? An answer that does not is not one a
/// transport can be said to have negotiated with.
pub(crate) fn names_a_peer(sdp: &str) -> bool {
    matches!(peer_identity(sdp), (Some(_), Some(_)))
}

/// Does `sdp` accept a video m-line? An answer whose video m-line is refused (port 0 or
/// `a=inactive`, per `sdp_answer::parse_answer`) — or that carries no video m-line — does
/// not select the session owner or displace a WebTransport client (#1781, amendment 111 H13).
pub(crate) fn accepts_video(sdp: &str) -> bool {
    crate::session::sdp_answer::parse_answer(sdp)
        .m_lines
        .iter()
        .any(|m| m.kind == "video" && !m.rejected)
}

/// Who wrote an answer, relative to the peer its transport negotiated with (#535).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnswerFrom {
    /// The negotiated peer, or the first to answer.
    ThisPeer,
    /// The negotiated peer under other ICE credentials: the description this transport
    /// holds is one that peer wrote for another transport's offer.
    ThisPeerCorrecting,
    /// A peer this transport cannot serve: its DTLS and SCTP associations are another's.
    NewPeer,
    /// Not an answer a peer wrote, and the transport has a peer: applying it would be
    /// rejected on whatever state that peer's transport is in (#591).
    NoPeer,
}

/// This host never changes a transport's ICE credentials (webrtcbin ignores
/// `ice-restart`), so its peer never changes theirs: another ufrag or certificate is
/// another peer connection. The exception is a transport no DTLS has started on. A
/// browser answers a new transport's offer with new credentials and the certificate it
/// had, so an answer of its to the old transport's offer that arrived late and was
/// applied here names credentials it has since dropped. Once DTLS has started the
/// association is one endpoint's, and the same certificate under other credentials is
/// another endpoint of one process (every webrtcbin in a process shares a certificate).
/// Guarded by `takeover_tests::a_restart_from_the_same_peer_keeps_the_transport`.
///
/// `negotiated` is the answer the transport was last handed, kept by the caller:
/// webrtcbin applies a description asynchronously, and two answers a fraction of a
/// millisecond apart must both be read against the first. `offer_pending` likewise: the
/// caller asked the transport for another offer since then.
pub(crate) fn answer_from(
    negotiated: Option<&str>,
    answer: &str,
    dtls_started: bool,
    offer_pending: bool,
) -> AnswerFrom {
    let Some(negotiated) = negotiated else {
        return AnswerFrom::ThisPeer; // nobody has answered on this transport yet
    };
    if !names_a_peer(answer) {
        return AnswerFrom::NoPeer;
    }
    let (was_ufrag, was_fingerprint) = peer_identity(negotiated);
    let (ufrag, fingerprint) = peer_identity(answer);
    if was_fingerprint != fingerprint {
        AnswerFrom::NewPeer
    } else if was_ufrag == ufrag {
        AnswerFrom::ThisPeer
    } else if dtls_started {
        AnswerFrom::NewPeer
    } else if offer_pending {
        AnswerFrom::ThisPeer // the correction itself: its answer to the offer in flight
    } else {
        AnswerFrom::ThisPeerCorrecting
    }
}

/// `webrtc`'s DTLS transport, once it has made an offer.
fn dtls_transport(webrtc: &gst::Element) -> Option<glib::Object> {
    webrtc
        .emit_by_name::<Option<glib::Object>>("get-transceiver", &[&0i32])?
        .property::<Option<glib::Object>>("sender")?
        .property::<Option<glib::Object>>("transport")
}

fn dtls_state(transport: &glib::Object) -> gstreamer_webrtc::WebRTCDTLSTransportState {
    transport.property("state")
}

/// Has a DTLS handshake started on `webrtc`'s transport?
pub(crate) fn dtls_started(webrtc: &gst::Element) -> bool {
    dtls_transport(webrtc)
        .is_some_and(|t| dtls_state(&t) != gstreamer_webrtc::WebRTCDTLSTransportState::New)
}

/// Is `webrtc` still holding back what its transport receives? `webrtcbin` blocks its
/// receive bin's source pads until the certificate the peer presented in DTLS matches
/// the answer's `a=fingerprint`, and through GStreamer 1.28.8 that block is the only
/// place the verdict shows: no property, signal or bus message, and DTLS reads
/// `connected` either way. One receive bin per `webrtcbin` (`max-bundle`). `None` when
/// it is not there to ask, which must read as no verdict.
pub(crate) fn holds_inbound(webrtc: &gst::Element) -> Option<bool> {
    let receive = webrtc
        .downcast_ref::<gst::Bin>()?
        .children()
        .into_iter()
        .find(|e| e.type_().name() == "TransportReceiveBin")?;
    Some(receive.static_pad("rtp_src")?.is_blocked())
}

/// Warn, once per transport, when its peer fails the fingerprint check (#577;
/// `protocol/signaling.md` §The answer's `a=fingerprint`). The session goes on.
pub(super) fn warn_on_fingerprint_mismatch(webrtc: &gst::Element, pc: PcId, session_id: String) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let watched = AtomicBool::new(false);
    // The DTLS transport exists from the first offer, and connects only after an answer.
    webrtc.connect_notify(Some("signaling-state"), move |webrtc, _| {
        let Some(dtls) = dtls_transport(webrtc) else {
            return;
        };
        if watched.swap(true, Ordering::SeqCst) {
            return;
        }
        let (weak, session_id) = (webrtc.downgrade(), session_id.clone());
        let said = AtomicBool::new(false);
        // `after` puts this behind webrtcbin's own handler within the same emission, and
        // that handler is where it makes the check. The pad read is `rtp_src`: `data_src`
        // keeps a second block, for SCTP, lifted later on webrtcbin's task thread, which
        // is the race a read at `connection-state` hits.
        dtls.connect("notify::state", true, move |values| {
            let dtls = values[0].get::<glib::Object>().ok()?;
            if dtls_state(&dtls) == gstreamer_webrtc::WebRTCDTLSTransportState::Connected
                && holds_inbound(&weak.upgrade()?) == Some(true)
                && !said.swap(true, Ordering::SeqCst)
            {
                tracing::warn!(
                    token = "transport-peer-fingerprint-mismatch",
                    session_id = %session_id,
                    "{pc} PC: this client failed the DTLS fingerprint check: the certificate \
                     it presented does not match its answer's a=fingerprint as the host \
                     reads it. It is sent media and nothing it sends is accepted (no input, \
                     no microphone, no RTCP feedback)"
                );
            }
            None
        });
    });
}

/// Has `webrtc` made an offer yet?
pub(crate) fn has_offered(webrtc: &gst::Element) -> bool {
    webrtc
        .property::<Option<gstreamer_webrtc::WebRTCSessionDescription>>("local-description")
        .is_some()
}

/// The ICE ufrag an SDP was written with.
pub(crate) fn ice_ufrag(sdp: &str) -> Option<&str> {
    peer_identity(sdp).0
}

/// Apply a remote SDP. For an inbound offer (answerer), `then_answer` runs once the remote
/// description is set, creating the answer. Called by
/// [`crate::session::server::apply_inbound_as_offerer`].
///
/// #503: a refusal is reported on `on_failure` rather than swallowed. Passing no promise
/// left the rejection existing only as a webrtcbin WARN.
#[allow(clippy::too_many_arguments)]
/// Run on webrtcbin's thread once it applied a remote description: never for one the
/// duplicate-answer gate dropped or webrtcbin refused.
pub(crate) type OnConfirmed = Box<dyn FnOnce() + Send + 'static>;

/// Outcome of a `set-remote-description` promise reply.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteDescriptionOutcome {
    /// webrtcbin accepted and applied the description.
    Applied,
    /// Promise cancelled (teardown, swap, renegotiation): neither a rejection nor applied.
    Interrupted,
    /// webrtcbin refused the description or the promise expired.
    Failed(String),
}

fn remote_description_outcome(
    reply: Result<Option<&gst::StructureRef>, gst::PromiseError>,
) -> RemoteDescriptionOutcome {
    if matches!(reply, Err(gst::PromiseError::Interrupted)) {
        tracing::debug!(
            "set-remote-description promise interrupted (cancelled by teardown or \
             renegotiation) — not a rejection and not applied"
        );
        return RemoteDescriptionOutcome::Interrupted;
    }
    match remote_description_error(reply) {
        Some(message) => RemoteDescriptionOutcome::Failed(message),
        None => RemoteDescriptionOutcome::Applied,
    }
}

/// Complete the `set-remote-description` promise callback for `reply`.
/// Extracted so `Interrupted` (which must skip confirmation, `on_applied` and `then_answer`
/// without reporting a failure) can be tested directly.
fn finish_remote_description(
    reply: Result<Option<&gst::StructureRef>, gst::PromiseError>,
    pc: PcId,
    on_failure: Option<SrdFailTx>,
    on_confirmed: Option<OnConfirmed>,
    on_applied: Option<SrdOkTx>,
    applied_sdp: Option<String>,
) -> bool {
    match remote_description_outcome(reply) {
        RemoteDescriptionOutcome::Interrupted => return false,
        RemoteDescriptionOutcome::Failed(message) => {
            let kind = if error_is_stale_answer(&message) {
                SrdFailureKind::DuplicateAnswer
            } else {
                SrdFailureKind::Rejected
            };
            if kind.is_benign() {
                tracing::warn!(
                    token = "webrtc-duplicate-answer",
                    "set-remote-description on the {pc} PeerConnection was a duplicate \
                     answer, ignored: {message}"
                );
            } else if on_failure.is_none() {
                // With a receiver, it decides what the refusal costs and says so.
                tracing::error!(
                    token = "webrtc-set-remote-failed",
                    "set-remote-description failed on the {pc} PeerConnection: {message}"
                );
            }
            if let Some(tx) = on_failure {
                let _ = tx.send(RemoteDescriptionFailure {
                    pc,
                    reason: message,
                    kind,
                });
            }
            return false;
        }
        RemoteDescriptionOutcome::Applied => {}
    }
    if let Some(confirmed) = on_confirmed {
        confirmed();
    }
    // Applied. Hand the text to the runner; parsing is its job, not this GStreamer
    // thread's.
    if let (Some(tx), Some(sdp)) = (on_applied, applied_sdp) {
        let _ = tx.send(RemoteDescriptionApplied { pc, sdp });
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_remote_description(
    webrtc: &gst::Element,
    sdp_text: &str,
    sdp_type: gstreamer_webrtc::WebRTCSDPType,
    then_answer: Option<OutTx>,
    pc: PcId,
    on_failure: Option<SrdFailTx>,
    on_applied: Option<SrdOkTx>,
    on_confirmed: Option<OnConfirmed>,
) -> Result<()> {
    if sdp_type == gstreamer_webrtc::WebRTCSDPType::Answer {
        tracing::info!(
            "remote answer received ({} bytes) — abs-capture-time extmap={} twcc extmap={}",
            sdp_text.len(),
            sdp_text.contains(super::ABS_CAPTURE_TIME_URI),
            sdp_text.contains(super::RTP_TWCC_URI),
        );
    }
    // Duplicate-answer gate: report and return WITHOUT touching webrtcbin. Handing it a
    // description it must refuse leaves the same benign error to classify later, inside a
    // promise on a GStreamer thread. Offers are unaffected.
    if sdp_type == gstreamer_webrtc::WebRTCSDPType::Answer {
        let state = signaling_state_nick(webrtc);
        if answer_is_duplicate(state.as_deref()) {
            let reason = format!(
                "{pc} PeerConnection is already in signaling-state=stable — \
                 duplicate/stale answer for a settled negotiation, ignored"
            );
            tracing::warn!(token = "webrtc-negotiation-warning", "{reason}");
            if let Some(tx) = &on_failure {
                let _ = tx.send(RemoteDescriptionFailure {
                    pc,
                    reason: bound_message(reason),
                    kind: SrdFailureKind::DuplicateAnswer,
                });
            }
            return Ok(());
        }
    }

    let sdp = parse_remote_sdp(sdp_text)?;
    let desc = gstreamer_webrtc::WebRTCSessionDescription::new(sdp_type, sdp);

    // One promise for both roles: the only place a webrtcbin refusal is observable.
    let webrtc2 = webrtc.clone();
    let applied_sdp = on_applied
        .as_ref()
        .filter(|_| sdp_type == gstreamer_webrtc::WebRTCSDPType::Answer)
        .map(|_| sdp_text.to_string());
    let promise = gst::Promise::with_change_func(move |reply| {
        if finish_remote_description(reply, pc, on_failure, on_confirmed, on_applied, applied_sdp) {
            if let Some(out_tx) = then_answer {
                create_answer(&webrtc2, out_tx);
            }
        }
    });
    webrtc.emit_by_name::<()>("set-remote-description", &[&desc, &promise]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        answer_from, answer_is_duplicate, data_channel_pong, enable_video_fec,
        error_is_stale_answer, finish_remote_description, make_webrtcbin, munge_offer_sdp,
        refuses_video, remote_description_error, remote_description_failure_reason,
        set_audio_receive_latency, signaling_state_nick, AnswerFrom, PcId, SrdFailureKind,
    };
    use gstreamer as gst;
    use gstreamer::prelude::*;

    fn init() {
        gst::init().unwrap();
    }

    /// Amendment 122: without counters the pong is an older host's, byte for byte in
    /// meaning; with them it gains `frames` and nothing else.
    #[test]
    fn the_data_channel_pong_carries_frames_only_when_the_session_has_counters() {
        assert_eq!(
            data_channel_pong(17, 5, None),
            serde_json::json!({ "t": "pong", "id": 17, "ts": 5 })
        );
        let metrics = crate::session::metrics::SessionMetrics::new("off", 60);
        metrics.record_compositor_frame(None);
        assert_eq!(
            data_channel_pong(17, 5, Some(metrics.pong_frames())),
            serde_json::json!({
                "t": "pong", "id": 17, "ts": 5,
                "frames": { "captured": 1, "encoded": 0 },
            })
        );
    }

    /// A standalone webrtcbin with transceiver 0 realized. webrtcbin creates it lazily on
    /// the first sink-pad request, mirroring `build_encode_pipeline`'s
    /// `request_pad_simple("sink_%u")`, so `get-transceiver(0)` resolves as in production.
    fn webrtcbin_with_video_transceiver() -> gst::Element {
        let webrtc =
            make_webrtcbin().expect("webrtcbin not found — is gstreamer1.0-plugins-bad installed?");
        webrtc
            .request_pad_simple("sink_%u")
            .expect("webrtcbin refused a sink pad request");
        webrtc
    }

    fn video_transceiver(webrtc: &gst::Element) -> gstreamer_webrtc::WebRTCRTPTransceiver {
        webrtc
            .emit_by_name::<Option<gstreamer_webrtc::WebRTCRTPTransceiver>>(
                "get-transceiver",
                &[&0i32],
            )
            .expect("video transceiver (index 0) not found")
    }

    /// #1781: the committed description is read as the runner reads an answer it was handed.
    #[test]
    fn a_refused_video_m_line_reads_as_parse_answer_reads_it() {
        init();
        let sdp = |video: &str, audio: &str| {
            format!(
                "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n\
                 {video}a=mid:video0\r\na=rtpmap:96 H264/90000\r\n\
                 m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\n{audio}\
                 a=mid:audio1\r\na=rtpmap:111 OPUS/48000/2\r\n"
            )
        };
        let m = "m=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\n";
        let port0 = "m=video 0 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\n";
        for (text, refused) in [
            (sdp(&format!("{m}a=recvonly\r\n"), "a=recvonly\r\n"), false),
            (sdp(&format!("{m}a=inactive\r\n"), "a=recvonly\r\n"), true),
            (
                sdp(&format!("{port0}a=recvonly\r\n"), "a=recvonly\r\n"),
                true,
            ),
            (sdp(&format!("{m}a=recvonly\r\n"), "a=inactive\r\n"), false),
        ] {
            let parsed = gstreamer_sdp::SDPMessage::parse_buffer(text.as_bytes()).unwrap();
            let answer = crate::session::sdp_answer::parse_answer(&text);
            let read = answer
                .m_lines
                .iter()
                .any(|m| m.kind == "video" && m.rejected);
            assert_eq!(read, refused, "parse_answer: {text}");
            assert_eq!(refuses_video(&parsed), refused, "{text}");
        }
    }

    /// A two-section description with `session` and the two `media` strings put in at the
    /// start and the end of the attributes of its three levels.
    fn description_with(session: &str, media: [&str; 2]) -> String {
        let section = |kind: &str, mid: &str, pt: u8, codec: &str, extra: &str| {
            format!(
                "m={kind} 9 UDP/TLS/RTP/SAVPF {pt}\r\nc=IN IP4 0.0.0.0\r\n{extra}\
                 a=ice-ufrag:abcd\r\na=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
                 a=fingerprint:sha-256 {}\r\na=setup:actpass\r\na=mid:{mid}\r\n\
                 a=sendonly\r\na=rtcp-mux\r\na=rtpmap:{pt} {codec}\r\n{extra}",
                ["AB"; 32].join(":")
            )
        };
        format!(
            "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n{session}\
             a=group:BUNDLE video0 audio1\r\n{session}{}{}",
            section("video", "video0", 96, "H264/90000", media[0]),
            section("audio", "audio1", 111, "OPUS/48000/2", media[1]),
        )
    }

    #[test]
    fn a_clients_description_is_parsed_without_unsupported_attributes() {
        init();
        let clean = description_with("", ["", ""]);
        let want = gstreamer_sdp::SDPMessage::parse_buffer(clean.as_bytes())
            .unwrap()
            .as_text()
            .unwrap();
        let (one, bare, blanks) = (
            "a=key-mgmt:unused\r\n",
            "a=key-mgmt\r\n",
            "  a= \tkey-mgmt:unused\r\n",
        );
        let several = format!("{one}{one}{bare}{blanks}");
        for dirty in [
            description_with("", ["", ""]),
            description_with(one, ["", ""]),
            description_with("", [one, ""]),
            description_with("", ["", one]),
            description_with(bare, [bare, bare]),
            description_with(blanks, [blanks, blanks]),
            description_with(&several, [&several, &several]),
            description_with(&several, [&several, &several]).replace("\r\n", "\n"),
        ] {
            let parsed = super::parse_remote_sdp(&dirty).unwrap();
            assert_eq!(parsed.as_text().unwrap(), want, "{dirty}");
        }

        let near = "a=key-mgmt2:1\r\na=x-key-mgmt:1\r\na=keymgmt:1\r\n";
        let kept = description_with(near, [near, near]);
        assert_eq!(
            super::parse_remote_sdp(&kept).unwrap().as_text().unwrap(),
            gstreamer_sdp::SDPMessage::parse_buffer(kept.as_bytes())
                .unwrap()
                .as_text()
                .unwrap(),
            "other attributes stay"
        );
    }

    /// The parser cuts a name at 8191 bytes: here in the middle of a two-byte character.
    #[test]
    fn an_attribute_name_cut_inside_a_character_is_read_without_a_panic() {
        init();
        let long = format!("a={}:1\r\n", "\u{e9}".repeat(4096));
        let video = format!("{long}a=key-mgmt:unused\r\na=inactive\r\n");
        let parsed = super::parse_remote_sdp(&description_with(&long, [&video, &long])).unwrap();
        assert!(refuses_video(&parsed));
        let video = parsed.media(0).unwrap();
        assert_eq!(video.attribute_val("key-mgmt"), None);
        let left = super::parse_remote_sdp(&description_with("", ["", ""])).unwrap();
        assert_eq!(
            video.attributes_len(),
            left.media(0).unwrap().attributes_len() + 4,
            "the long name and `inactive`, twice each"
        );
    }

    /// The description a real webrtcbin holds after `apply_remote_description`.
    #[test]
    fn webrtcbin_is_never_handed_an_unsupported_attribute() {
        init();
        if !super::super::elements_or_skip(&["webrtcbin", "nicesrc", "dtlsdec"]) {
            return;
        }
        let webrtc = make_webrtcbin().expect("webrtcbin not found");
        webrtc.set_state(gst::State::Ready).unwrap();
        let (fail_tx, mut fail_rx) = tokio::sync::mpsc::unbounded_channel();
        let (tx, rx) = std::sync::mpsc::channel();
        let one = "a=key-mgmt:unused\r\n";
        super::apply_remote_description(
            &webrtc,
            &description_with(one, [one, one]),
            gstreamer_webrtc::WebRTCSDPType::Offer,
            None,
            PcId::Video,
            Some(fail_tx),
            None,
            Some(Box::new(move || {
                let _ = tx.send(());
            })),
        )
        .unwrap();
        let applied = rx.recv_timeout(std::time::Duration::from_secs(10));
        let held = webrtc
            .property::<Option<gstreamer_webrtc::WebRTCSessionDescription>>("remote-description")
            .map(|d| d.sdp().as_text().unwrap());
        webrtc.set_state(gst::State::Null).unwrap();
        assert!(applied.is_ok(), "{:?}", fail_rx.try_recv());
        let held = held.expect("webrtcbin holds the offer");
        assert!(held.contains("a=mid:audio1"), "{held}");
        assert!(!held.contains("key-mgmt"), "{held}");
    }

    /// #1781 (amendment 111 H13): an answer accepts video only when it carries a video
    /// m-line that is neither port 0 nor `a=inactive`.
    #[test]
    fn accepts_video_rejects_port_zero_and_inactive_and_accepts_active_directions() {
        let with_video = |port: u16, dir: &str, audio: &str| {
            format!(
                "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n\
                 m=video {port} UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\n{dir}\
                 a=mid:video0\r\na=rtpmap:96 H264/90000\r\n{audio}"
            )
        };
        assert!(!super::accepts_video(&with_video(0, "", "")), "port 0");
        assert!(
            !super::accepts_video(&with_video(0, "a=recvonly\r\n", "")),
            "port 0 with recvonly"
        );
        assert!(
            !super::accepts_video(&with_video(0, "a=inactive\r\n", "")),
            "port 0 with inactive"
        );
        assert!(
            !super::accepts_video(&with_video(9, "a=inactive\r\n", "")),
            "a=inactive"
        );
        assert!(
            super::accepts_video(&with_video(9, "a=sendrecv\r\n", "")),
            "a=sendrecv"
        );
        assert!(
            super::accepts_video(&with_video(9, "a=recvonly\r\n", "")),
            "a=recvonly"
        );
        assert!(
            super::accepts_video(&with_video(9, "", "")),
            "default RFC sendrecv"
        );
        assert!(
            super::accepts_video(&with_video(
                9,
                "a=recvonly\r\n",
                "m=audio 0 UDP/TLS/RTP/SAVPF 111\r\na=inactive\r\n"
            )),
            "refused audio m-line does not refuse video"
        );
        assert!(
            !super::accepts_video("v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=recvonly\r\n"),
            "no video m-line"
        );
    }

    #[test]
    fn enable_video_fec_sets_ulp_red_and_percentage() {
        init();
        let webrtc = webrtcbin_with_video_transceiver();
        // `fixed` plan: negotiate ulp-red at the static level N.
        enable_video_fec(&webrtc, true, 20);
        let t = video_transceiver(&webrtc);
        // Read untyped: the typed WebRTCFECType is feature-gated off.
        let fec_type = t.property_value("fec-type");
        assert_eq!(
            fec_type.serialize().expect("serialize fec-type").as_str(),
            "ulp-red"
        );
        assert_eq!(t.property::<u32>("fec-percentage"), 20);
    }

    /// The `auto` path negotiates `ulp-red` at 0% up front: the `red`/`ulpfec` SDP lines
    /// are present while no repair data flows, so the controller can ramp later with no
    /// SDP renegotiation.
    #[test]
    fn enable_video_fec_auto_negotiates_ulp_red_at_zero() {
        init();
        let webrtc = webrtcbin_with_video_transceiver();
        // `auto` plan: negotiate = true, initial_pct = 0.
        enable_video_fec(&webrtc, true, 0);
        let t = video_transceiver(&webrtc);
        assert_eq!(
            t.property_value("fec-type")
                .serialize()
                .expect("serialize fec-type")
                .as_str(),
            "ulp-red",
            "auto must negotiate fec-type=ulp-red even at 0%"
        );
        assert_eq!(
            t.property::<u32>("fec-percentage"),
            0,
            "auto starts at 0% (armed later by the controller)"
        );
    }

    #[test]
    fn enable_video_fec_no_negotiate_is_a_noop() {
        init();
        let webrtc = webrtcbin_with_video_transceiver();
        let t = video_transceiver(&webrtc);
        let default_fec_type = t
            .property_value("fec-type")
            .serialize()
            .expect("serialize fec-type")
            .to_string();
        let default_percentage = t.property::<u32>("fec-percentage");

        // `off` plan: negotiate = false ⇒ transceiver untouched.
        enable_video_fec(&webrtc, false, 0);

        assert_eq!(
            t.property_value("fec-type")
                .serialize()
                .expect("serialize fec-type")
                .to_string(),
            default_fec_type,
            "percentage=0 must leave fec-type untouched"
        );
        assert_eq!(
            t.property::<u32>("fec-percentage"),
            default_percentage,
            "percentage=0 must leave fec-percentage untouched"
        );
        assert_ne!(
            default_fec_type, "ulp-red",
            "sanity: the untouched default must not already be ulp-red"
        );
    }

    // ── #425: mic receive jitter buffer (audio-PC-only `latency`) ──

    #[test]
    fn set_audio_receive_latency_applies_only_to_this_webrtcbin() {
        init();
        let audio_webrtc = make_webrtcbin().expect("webrtcbin not found");
        let video_webrtc = make_webrtcbin().expect("webrtcbin not found");
        let video_default = video_webrtc.property::<u32>("latency");

        set_audio_receive_latency(&audio_webrtc, 60);

        assert_eq!(
            audio_webrtc.property::<u32>("latency"),
            60,
            "the AUDIO webrtcbin's latency property must reflect the configured value"
        );
        assert_eq!(
            video_webrtc.property::<u32>("latency"),
            video_default,
            "a separate (video) webrtcbin must be completely unaffected"
        );
    }

    #[test]
    fn set_audio_receive_latency_accepts_the_issue_target_range() {
        init();
        // The #425 target is ~50-75 ms; both ends must apply cleanly.
        for ms in [50u32, 60, 75] {
            let webrtc = make_webrtcbin().expect("webrtcbin not found");
            set_audio_receive_latency(&webrtc, ms);
            assert_eq!(webrtc.property::<u32>("latency"), ms);
        }
    }

    // ── #535: which answers come from a peer this transport has not negotiated with ──

    fn answer(ufrag: &str, fingerprint: &str) -> String {
        format!(
            "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=ice-ufrag:{ufrag}\r\n\
             a=ice-pwd:pw\r\na=fingerprint:sha-256 {fingerprint}\r\na=setup:active\r\n"
        )
    }

    #[test]
    fn the_first_answer_on_a_transport_is_never_a_new_peer() {
        for dtls in [false, true] {
            assert_eq!(
                answer_from(None, &answer("aaaa", "AA:01"), dtls, true),
                AnswerFrom::ThisPeer
            );
        }
    }

    #[test]
    fn the_same_peer_answering_again_is_not_new() {
        let first = answer("aaaa", "AA:01");
        assert_eq!(
            answer_from(Some(&first), &answer("aaaa", "AA:01"), true, true),
            AnswerFrom::ThisPeer
        );
    }

    #[test]
    fn another_certificate_is_a_new_peer_whatever_the_transport_has_done() {
        let first = answer("aaaa", "AA:01");
        for (dtls, pending) in [(false, false), (false, true), (true, false), (true, true)] {
            for ufrag in ["aaaa", "bbbb"] {
                assert_eq!(
                    answer_from(Some(&first), &answer(ufrag, "BB:02"), dtls, pending),
                    AnswerFrom::NewPeer
                );
            }
        }
    }

    #[test]
    fn an_answer_that_names_no_peer_is_refused_once_the_transport_has_one() {
        let first = answer("aaaa", "AA:01");
        for malformed in ["", "not sdp", "v=0\r\na=ice-ufrag:bbbb\r\n"] {
            for (dtls, pending) in [(false, false), (false, true), (true, false), (true, true)] {
                assert_eq!(
                    answer_from(Some(&first), malformed, dtls, pending),
                    AnswerFrom::NoPeer,
                    "{malformed:?}"
                );
            }
            // The first answer a transport gets is applied, whatever it says.
            assert_eq!(
                answer_from(None, malformed, false, false),
                AnswerFrom::ThisPeer
            );
        }
    }

    /// Two peer connections of one process share a certificate (webrtcbin's do).
    #[test]
    fn other_ice_credentials_once_dtls_has_started_are_a_new_peer() {
        let first = answer("aaaa", "AA:01");
        for pending in [false, true] {
            assert_eq!(
                answer_from(Some(&first), &answer("bbbb", "AA:01"), true, pending),
                AnswerFrom::NewPeer
            );
        }
    }

    /// A browser's late answer to the old transport's offer was applied to the new one.
    #[test]
    fn other_ice_credentials_before_any_dtls_are_the_same_peer_correcting_itself() {
        let late = answer("old1", "AA:01");
        let current = answer("new2", "AA:01");
        assert_eq!(
            answer_from(Some(&late), &current, false, false),
            AnswerFrom::ThisPeerCorrecting
        );
        assert_eq!(
            answer_from(Some(&late), &current, false, true),
            AnswerFrom::ThisPeer,
            "the answer to the offer that correction asked for is applied"
        );
    }

    #[test]
    fn munge_offer_sdp_adds_fmtp_params() {
        let sdp = "v=0\r\n\
                   a=fmtp:96 packetization-mode=1;profile-level-id=42e01f\r\n\
                   a=fmtp:97 apt=96\r\n\
                   a=fmtp:111 minptime=10;useinbandfec=1\r\n";
        let out = munge_offer_sdp(sdp);
        assert!(out.contains(
            "a=fmtp:96 packetization-mode=1;profile-level-id=42e01f;level-asymmetry-allowed=1\r\n"
        ));
        assert!(out.contains("a=fmtp:97 apt=96;rtx-time=125\r\n"));
        // Opus fmtp untouched; idempotent on re-munge.
        assert!(out.contains("a=fmtp:111 minptime=10;useinbandfec=1\r\n"));
        assert_eq!(munge_offer_sdp(&out), out);
    }
    // ── #503: set-remote-description failure classification ──────────────────
    //
    // Promise-reply parsing and reason derivation without a pipeline; the reply shapes are
    // webrtcbin's `_set_description_task`'s.

    /// webrtcbin replies with NO structure when it accepts; treating that as a failure
    /// would fail every session.
    #[test]
    fn remote_description_error_is_none_on_empty_reply() {
        init();
        assert_eq!(remote_description_error(Ok(None)), None);
    }

    /// A reply structure with no `error` field is also success: webrtcbin may grow reply
    /// fields, and only `error` means refused.
    #[test]
    fn remote_description_error_is_none_without_an_error_field() {
        init();
        let s = gst::Structure::builder("application/x-gst-promise")
            .field("something", 1i32)
            .build();
        assert_eq!(remote_description_error(Ok(Some(s.as_ref()))), None);
    }

    /// The #503 signature: `_set_description_task` replies with a GError whose
    /// message is `Invalid bundle id 1, no session found`.
    #[test]
    fn remote_description_error_reads_the_gerror_message() {
        init();
        let err = glib::Error::new(
            gst::CoreError::Failed,
            "Invalid bundle id 1, no session found",
        );
        let s = gst::Structure::builder("application/x-gst-promise")
            .field("error", err)
            .build();
        let got = remote_description_error(Ok(Some(s.as_ref())))
            .expect("an `error` field must classify as a failure");
        assert!(
            got.contains("Invalid bundle id 1, no session found"),
            "reason must carry webrtcbin's own message, got {got}"
        );
    }

    /// A differently-typed `error` field must still fail, with a diagnosable string.
    #[test]
    fn remote_description_error_falls_back_for_a_non_gerror_field() {
        init();
        let s = gst::Structure::builder("application/x-gst-promise")
            .field("error", "something went wrong")
            .build();
        let got = remote_description_error(Ok(Some(s.as_ref())))
            .expect("a non-GError `error` field is still a failure");
        assert!(got.contains("something went wrong"), "got {got}");
    }

    /// Expired: never applied, and nobody cancelled it. A genuine failure.
    #[test]
    fn remote_description_error_reports_an_expired_promise() {
        init();
        let got = remote_description_error(Err(gst::PromiseError::Expired))
            .expect("an expired promise is a failure");
        assert!(got.contains("promise error"), "got {got}");
    }

    /// `Interrupted` is cancellation, not rejection: a teardown or renegotiation that
    /// abandons a pending promise must not fail the session.
    #[test]
    fn remote_description_error_ignores_an_interrupted_promise() {
        init();
        assert_eq!(
            remote_description_error(Err(gst::PromiseError::Interrupted)),
            None,
            "an interrupted (cancelled) promise must never fail a session"
        );
    }

    /// The `serialize()` fallback runs over an arbitrary GValue, so what reaches
    /// `error_message` must be bounded.
    #[test]
    fn remote_description_error_bounds_a_huge_message() {
        init();
        let huge = "x".repeat(50_000);
        let s = gst::Structure::builder("application/x-gst-promise")
            .field("error", huge.as_str())
            .build();
        let got = remote_description_error(Ok(Some(s.as_ref()))).expect("still a failure");
        assert!(
            got.len() < 600,
            "message must be bounded, got {} bytes",
            got.len()
        );
        assert!(
            got.ends_with("… (truncated)"),
            "truncation must be marked: {got}"
        );
    }

    /// The reason reaching the control plane must name the PC, quote webrtcbin, and (video
    /// only) name the likely cause: an operator reads it with no agent log to hand.
    #[test]
    fn failure_reason_names_the_pc_and_quotes_webrtcbin() {
        let reason =
            remote_description_failure_reason(PcId::Video, "Invalid bundle id 1, no session found");
        assert!(reason.contains("video"), "{reason}");
        assert!(reason.contains("Invalid bundle id 1"), "{reason}");
        assert!(
            reason.contains("decode"),
            "video must carry the codec hint: {reason}"
        );

        let audio = remote_description_failure_reason(PcId::Audio, "boom");
        assert!(audio.contains("audio"), "{audio}");
        assert!(audio.contains("boom"), "{audio}");
        assert!(
            !audio.contains("video m-line"),
            "the video-only hint must not leak onto the audio PC: {audio}"
        );
    }
    // ── duplicate-answer classification (ICE-restart double answer) ───────────
    //
    // Root cause: see `answer_is_duplicate`.

    /// Only `have-local-offer` has an outstanding offer for an answer to answer.
    #[test]
    fn answer_is_duplicate_only_in_stable() {
        assert!(
            answer_is_duplicate(Some("stable")),
            "stable means the negotiation already settled — the answer is a duplicate"
        );
        assert!(
            !answer_is_duplicate(Some("have-local-offer")),
            "have-local-offer is the ONLY state an answer applies from"
        );
        // `closed` is a real problem and takes the normal error path.
        assert!(!answer_is_duplicate(Some("closed")));
        assert!(!answer_is_duplicate(Some("have-remote-offer")));
        // Unreadable state: never benign, let webrtcbin decide.
        assert!(!answer_is_duplicate(None));
    }

    /// Defence in depth for the gap between the state read and the emit.
    #[test]
    fn error_is_stale_answer_matches_webrtcbins_wording() {
        assert!(error_is_stale_answer(
            "Not in the correct state (stable) for setting remote answer description"
        ));
        // Case-insensitive contains, never one exact string.
        assert!(error_is_stale_answer(
            "not in the correct state (STABLE) for setting remote answer description"
        ));
        // A genuine rejection must stay fatal.
        assert!(!error_is_stale_answer(
            "Invalid bundle id 1, no session found"
        ));
        // "not in the correct state" for a NON-stable state is not a duplicate.
        assert!(!error_is_stale_answer(
            "Not in the correct state (closed) for setting remote answer description"
        ));
    }

    #[test]
    fn failure_kinds_carry_their_disposition() {
        assert!(SrdFailureKind::DuplicateAnswer.is_benign());
        assert!(!SrdFailureKind::Rejected.is_benign());
        assert_eq!(SrdFailureKind::DuplicateAnswer.as_str(), "duplicate_answer");
        assert_eq!(SrdFailureKind::Rejected.as_str(), "rejected");
    }

    /// #1781 Must 3: an Interrupted promise was cancelled (teardown/renegotiation), not
    /// applied — it must return before on_confirmed, on_applied, and then_answer without
    /// reporting a rejection.
    #[test]
    fn an_interrupted_promise_skips_confirmation_and_applied() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let (fail_tx, mut fail_rx) = tokio::sync::mpsc::unbounded_channel();
        let (ok_tx, mut ok_rx) = tokio::sync::mpsc::unbounded_channel();
        let confirmed = Arc::new(AtomicBool::new(false));
        let flag = confirmed.clone();
        let applied = finish_remote_description(
            Err(gst::PromiseError::Interrupted),
            PcId::Video,
            Some(fail_tx),
            Some(Box::new(move || flag.store(true, Ordering::SeqCst))),
            Some(ok_tx),
            Some("v=0\r\n".to_string()),
        );
        assert!(!applied, "interrupted promise must not report applied");
        assert!(
            !confirmed.load(Ordering::SeqCst),
            "interrupted promise must not invoke on_confirmed"
        );
        assert!(
            ok_rx.try_recv().is_err(),
            "interrupted promise must not emit RemoteDescriptionApplied"
        );
        assert!(
            fail_rx.try_recv().is_err(),
            "interrupted promise is cancellation, not a rejection"
        );
    }

    /// The nicks `answer_is_duplicate` matches are webrtcbin's own, asserted against a REAL
    /// element so a rename cannot silently turn every duplicate back into a session kill.
    #[test]
    fn signaling_state_nick_reads_stable_from_a_real_webrtcbin() {
        init();
        let webrtc = make_webrtcbin().expect("webrtcbin not found");
        assert_eq!(
            signaling_state_nick(&webrtc).as_deref(),
            Some("stable"),
            "a fresh webrtcbin starts in `stable`, and that nick is what the \
             duplicate-answer gate matches on"
        );
    }

    #[test]
    fn extract_video_stats_reads_gstreamer_rtpsource_rr_and_filters_rtx_and_audio() {
        use crate::session::media_evidence::SelectedPair;
        use crate::session::owner::{VideoRrSample, DEFAULT_RTCP_INTERVAL};
        use gstreamer_webrtc::WebRTCStatsType as T;
        init();

        let video_ssrc = 0x1234_5678u32;
        let rtx_ssrc = 0x9999_0001u32;
        let peer_ssrc = 0xABCD_EF01u32;

        let rtp_source_stats = gst::Structure::builder("application/x-rtp-source-stats")
            .field("ssrc", peer_ssrc)
            .field("have-rb", true)
            .field("rb-ssrc", video_ssrc)
            .field("rb-exthighestseq", 42_100u32)
            .field("rb-lsr", 0x5566_7788u32)
            .build();

        let reply = gst::Structure::builder("application/x-webrtc-stats")
            .field(
                "codec-video",
                gst::Structure::builder("codec")
                    .field("type", T::Codec)
                    .field("mime-type", "video/H264")
                    .build(),
            )
            .field(
                "codec-rtx",
                gst::Structure::builder("codec")
                    .field("type", T::Codec)
                    .field("mime-type", "video/rtx")
                    .build(),
            )
            .field(
                "rtp-outbound-stream-stats_video",
                gst::Structure::builder("outbound-rtp")
                    .field("type", T::OutboundRtp)
                    .field("ssrc", video_ssrc)
                    .field("kind", "video")
                    .field("codec-id", "codec-video")
                    .field("packets-sent", 5000u64)
                    .build(),
            )
            .field(
                "rtp-outbound-stream-stats_rtx",
                gst::Structure::builder("outbound-rtp")
                    .field("type", T::OutboundRtp)
                    .field("ssrc", rtx_ssrc)
                    .field("kind", "video")
                    .field("codec-id", "codec-rtx")
                    .field("packets-sent", 9000u64)
                    .build(),
            )
            .field(
                "rtp-remote-inbound-stream-stats_rtx",
                gst::Structure::builder("remote-inbound-rtp")
                    .field("type", T::RemoteInboundRtp)
                    .field("ssrc", rtx_ssrc)
                    .field("kind", "video")
                    .field("packets-received", 9000u64)
                    .build(),
            )
            .field(
                "rtp-remote-inbound-stream-stats_video",
                gst::Structure::builder("remote-inbound-rtp")
                    .field("type", T::RemoteInboundRtp)
                    .field("ssrc", video_ssrc)
                    .field("kind", "video")
                    .field("timestamp", 1_700_000_000.0f64)
                    .field("gst-rtpsource-stats", rtp_source_stats)
                    .build(),
            )
            .field(
                "ice-candidate-pair_0",
                gst::Structure::builder("candidate-pair")
                    .field("type", T::CandidatePair)
                    .field("local-candidate-id", "lc_1")
                    .field("remote-candidate-id", "rc_1")
                    .build(),
            )
            .field(
                "lc_1",
                gst::Structure::builder("local-candidate")
                    .field("type", T::LocalCandidate)
                    .field("address", "192.0.2.10")
                    .field("port", 50000u32)
                    .build(),
            )
            .field(
                "rc_1",
                gst::Structure::builder("remote-candidate")
                    .field("type", T::RemoteCandidate)
                    .field("address", "198.51.100.7")
                    .field("port", 41234u32)
                    .build(),
            )
            .build();

        let reading = super::extract_video_stats(&reply, DEFAULT_RTCP_INTERVAL);
        assert_eq!(
            reading.rr,
            Some(VideoRrSample {
                video_ssrc,
                remote_ssrc: peer_ssrc,
                packets_received: None,
                ext_highest_seq: Some(42_100),
                rr_timestamp: Some(0x5566_7788),
            })
        );
        assert_eq!(
            reading.selected_pair,
            Some(SelectedPair {
                local: "192.0.2.10:50000".into(),
                remote: "198.51.100.7:41234".into(),
            })
        );
    }

    #[test]
    fn extract_video_stats_ignores_audio_missing_rb_and_query_timestamp_only() {
        use crate::session::owner::DEFAULT_RTCP_INTERVAL;
        use gstreamer_webrtc::WebRTCStatsType as T;
        init();

        let no_rb = gst::Structure::builder("application/x-rtp-source-stats")
            .field("ssrc", 0xABCDu32)
            .field("have-rb", false)
            .field("rb-exthighestseq", 99u32)
            .build();

        let reply = gst::Structure::builder("application/x-webrtc-stats")
            .field(
                "audio_rr",
                gst::Structure::builder("remote-inbound-rtp")
                    .field("type", T::RemoteInboundRtp)
                    .field("ssrc", 1u32)
                    .field("kind", "audio")
                    .field("packets-received", 500u64)
                    .build(),
            )
            .field(
                "video_no_rb",
                gst::Structure::builder("remote-inbound-rtp")
                    .field("type", T::RemoteInboundRtp)
                    .field("ssrc", 2u32)
                    .field("kind", "video")
                    .field("gst-rtpsource-stats", no_rb)
                    .build(),
            )
            .field(
                "video_query_ts_only",
                gst::Structure::builder("remote-inbound-rtp")
                    .field("type", T::RemoteInboundRtp)
                    .field("ssrc", 3u32)
                    .field("kind", "video")
                    .field("timestamp", 1_700_000_000.0f64)
                    .build(),
            )
            .build();

        let reading = super::extract_video_stats(&reply, DEFAULT_RTCP_INTERVAL);
        assert_eq!(reading.rr, None);
    }

    /// #1781 R5 S2 / Seat A F4 / R6 S2 / A5: a stalled `get-stats` promise times out instead
    /// of blocking the runner forever, interrupts the promise (verified via an `AtomicBool` in
    /// the change func rather than an unbounded `promise.wait()`, so reverting the interrupt
    /// fails promptly instead of hanging), and returns `TimedOut`.
    #[test]
    fn wait_stats_promise_times_out_and_interrupts_stalled_promise() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        init();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let interrupted = Arc::new(AtomicBool::new(false));
        let interrupted_cb = Arc::clone(&interrupted);
        let promise = gst::Promise::with_change_func(move |reply| {
            if matches!(reply, Err(gst::PromiseError::Interrupted)) {
                interrupted_cb.store(true, Ordering::SeqCst);
            }
            let _ = tx.send(None);
        });
        let started = std::time::Instant::now();
        let got = super::wait_stats_promise(rx, promise, std::time::Duration::from_millis(50));
        assert!(
            matches!(got, super::VideoStatsRead::TimedOut(_)),
            "stalled promise must time out"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "wait must bound on timeout, elapsed {:?}",
            started.elapsed()
        );
        assert!(
            interrupted.load(Ordering::SeqCst),
            "timed-out promise change func must run with PromiseError::Interrupted"
        );
    }

    #[test]
    fn promise_still_in_flight_tracks_shared_refs() {
        init();
        let promise = gst::Promise::new();
        assert!(
            !super::promise_still_in_flight(&promise),
            "sole owner must not read as in flight"
        );
        let queued_ref = promise.clone();
        assert!(
            super::promise_still_in_flight(&promise),
            "shared ref (simulating webrtcbin's task queue) must read as in flight"
        );
        drop(queued_ref);
        assert!(
            !super::promise_still_in_flight(&promise),
            "once extra ref drops, promise is no longer in flight"
        );
    }
}
