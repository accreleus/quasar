//! Session runner: drives the pipeline and relays signaling.
//!
//! Runs on a dedicated OS thread with a blocking GStreamer bus loop; progress goes
//! back over a Send tokio channel. Outbound offer/ICE become
//! `SessionEvent::Signaling`; inbound answer/ICE arrive on `sig_in_rx` and are
//! applied to `webrtcbin` on this thread.
//!
//! The first offer produced is the "running" signal (schema.md).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use tokio::sync::mpsc;

use super::capture::{Capture, CaptureCtx, CaptureRequest};
use super::container::{app_display_env, AppDisplayMode, AppExitStatus};
use super::encoder_stall;
use super::metrics::SessionMetrics;
use super::pipeline::{RemoteDescriptionApplied, RemoteDescriptionFailure};
use super::server;
use super::signaling::{self, IceCandidate, PcId, SignalMsg};
use super::source::{AppSource, SessionResources};
use super::vulkan_fault;
use super::{pipeline, SessionConfig};

mod direct_display;
use super::launch_helper::{HelperCommand, LaunchReports, STEAM_CLIENT_APPID};
use super::owner::{
    ice_is_connected, Binding, Connection, Owned, Owner, Ownership, VideoReading,
    VideoStatsReading, PEER_REJOIN_GRACE,
};
use crate::messages::{AppExitPolicy, SessionKind, VideoTopology};

const SCTP_STOP_RACE_GRACE: Duration = Duration::from_secs(1);

const SCTP_STOP_RACE_POLL: Duration = Duration::from_millis(20);

/// Test hook: fired once `stop_requested_for_transport_error` enters the 1 s stop-race wait,
/// so a test can race a WebTransport `hello` deterministically inside that window (#1781).
#[cfg(test)]
pub(crate) static SCTP_STOP_RACE_HOOK: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>> =
    std::sync::Mutex::new(None);

/// Case-insensitive substring signatures of a WebRTC DataChannel / SCTP association
/// failure on the encode bus. gst reports it as a generic `RESOURCE/WRITE` GError
/// whose message names nothing ("Could not write to resource."); the signature lives
/// only in the debug half, so callers must match `err.error()` and `err.debug()`
/// CONCATENATED — matching the message alone silently never fires.
/// See `.claude/rules/webrtc-testing.md`.
const SCTP_ASSOCIATION_SIGNATURES: &[&str] = &["sctp association", "sctpenc", "sctpdec"];

/// A session's first `running` report (#749). A launch that boots an app reports `running`
/// AS `app booting`, so a client never sees `running` before the app has started booting
/// and reveals a stream the app has not drawn on. A bare compositor and a parked Steam
/// (it draws nothing and is never revealed, amendment 39) report a plain `running`.
fn running_report(boots_app: bool, kind: Option<SessionKind>) -> SessionEvent {
    if boots_app && kind != Some(SessionKind::Parked) {
        SessionEvent::AppBooting
    } else {
        SessionEvent::Running
    }
}

/// True iff `text` (`error` + `debug` concatenated) carries an SCTP association
/// failure. These elements exist only in `webrtcbin`'s data-channel path, so a match
/// means the browser's peer connection is gone, not that the encoder or GPU broke.
fn is_sctp_association_error(message: &str) -> bool {
    let haystack = message.to_ascii_lowercase();
    SCTP_ASSOCIATION_SIGNATURES
        .iter()
        .any(|sig| haystack.contains(sig))
}

/// `state_detail` for a session ended by [`is_sctp_association_error`]: terminal
/// `stopped` with this detail and NO `error_message` (a peer disconnect, not an
/// agent fault).
const PEER_DISCONNECT_DETAIL: &str = "peer disconnected: WebRTC data channel closed";

/// `stopped` detail for a Steam game the player quit (#726): the browser returns to the
/// library. The text is matched by the web client; `control-api.md` specifies it.
pub(crate) const GAME_EXITED_DETAIL: &str = "game exited";

/// The browser can close its peer connection before the Stop command finishes
/// traversing control-plane -> agent WS, so the SCTP error can arrive before the stop
/// flag. Wait out the grace period only for this signature; every other pipeline error
/// fails immediately, and an SCTP error with no stop still fails after the deadline.
fn stop_requested_for_transport_error(stop: &AtomicBool, message: &str) -> bool {
    if stop.load(Ordering::Relaxed) {
        return true;
    }
    if !is_sctp_association_error(message) {
        return false;
    }

    let deadline = Instant::now() + SCTP_STOP_RACE_GRACE;
    #[cfg(test)]
    if let Some(tx) = SCTP_STOP_RACE_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        let _ = tx.send(());
    }
    while Instant::now() < deadline {
        std::thread::sleep(SCTP_STOP_RACE_POLL);
        if stop.load(Ordering::Relaxed) {
            return true;
        }
    }
    false
}

/// #378: fail closed on a detected renderer degradation rather than stream a silently
/// software-rendered (black, for GL clients) picture. Defaults to require, globally —
/// safe because the only producer of the marker is the vendored gst-wayland-display
/// dmabuf-import failure path, which a `render-node=software` compositor never takes.
/// Knob: `QUASAR_REQUIRE_HW_RENDER`.
fn require_hw_render() -> bool {
    !matches!(
        std::env::var("QUASAR_REQUIRE_HW_RENDER").ok().as_deref(),
        Some("0") | Some("false") | Some("FALSE")
    )
}

/// Log every compositor bus Warning at `warn`; return the error text iff it carries
/// the gst-wayland-display renderer-degradation marker. Kept narrow: a generic
/// "software"+"fallback" match is pure false-positive surface. Matches the unprefixed
/// `renderer-degraded` stem so both the `quasar-` and `wolf-` marker spellings work,
/// making a `GST_WAYLAND_DISPLAY_REF` bump not a flag day.
fn renderer_degraded_marker(warn: &gst::message::Warning) -> Option<String> {
    let element = warn
        .src()
        .map(|s| s.name().to_string())
        .unwrap_or_else(|| "<unknown>".to_string());
    let error_text = warn.error().to_string();
    let debug_text = format!("{:?}", warn.debug());
    tracing::warn!(
        token = "compositor-bus-warning",
        element = %element,
        error = %error_text,
        debug = %debug_text,
        "compositor bus warning"
    );
    let haystack = format!("{error_text} {debug_text}").to_lowercase();
    if haystack.contains("renderer-degraded") {
        Some(error_text)
    } else {
        None
    }
}

/// Debounce window. The vendored patch rate-limits the marker to 1/5s, so a sustained
/// degradation produces a second marker inside 30s; a one-off transient does not.
const RENDERER_DEGRADE_WINDOW: Duration = Duration::from_secs(30);

/// One tracker per bus-pump loop (`run_blocking`): the first marker
/// warns and arms the window; only a SECOND marker inside
/// [`RENDERER_DEGRADE_WINDOW`] fails the session closed.
#[derive(Default)]
struct RendererDegradeTracker {
    first_seen: Option<Instant>,
}

impl RendererDegradeTracker {
    /// Returns `true` iff this occurrence is the fail-closed trigger (an earlier one
    /// is still inside the window). Otherwise arms/re-arms the window and returns
    /// `false` (first marker, or window already expired).
    fn record(&mut self) -> bool {
        let now = Instant::now();
        if self
            .first_seen
            .is_some_and(|first| now.duration_since(first) <= RENDERER_DEGRADE_WINDOW)
        {
            self.first_seen = None;
            true
        } else {
            self.first_seen = Some(now);
            false
        }
    }
}

/// Marker detection + the fail-closed knob + the debounce window. Returns a reason
/// only on the debounced trigger; a non-triggering marker logs and returns `None`, so
/// the caller keeps the session running.
fn renderer_degraded_failure(
    warn: &gst::message::Warning,
    tracker: &mut RendererDegradeTracker,
) -> Option<String> {
    let error_text = renderer_degraded_marker(warn)?;
    if !require_hw_render() {
        return None;
    }
    if tracker.record() {
        Some(format!("compositor renderer degraded: {error_text}"))
    } else {
        tracing::warn!(
            token = "renderer-degradation",
            "renderer degradation reported; failing closed if it repeats within 30s"
        );
        None
    }
}

const VULKAN_INSTANCE_CONTEXT: &str = "gst.vulkan.instance";
const VULKAN_DEVICE_CONTEXT: &str = "gst.vulkan.device";

fn context_object_identity(context: &gst::Context, field: &str) -> Option<usize> {
    context
        .structure()
        .get::<gst::glib::Object>(field)
        .ok()
        .map(|object| object.as_ptr() as usize)
}

/// Interpipe forwards context queries only after its src/sink are connected, so the
/// VulkanImage contract must not depend on that timing: take the producer-owned
/// instance/device, inject both before READY, and keep the expected device identity.
#[derive(Clone)]
struct VulkanContextBridge {
    instance: gst::Context,
    device: gst::Context,
    device_identity: usize,
}

impl VulkanContextBridge {
    fn capture(source: &AppSource) -> anyhow::Result<Self> {
        let instance = source
            .source_context(VULKAN_INSTANCE_CONTEXT)
            .ok_or_else(|| {
                anyhow::anyhow!("Vulkan producer did not provide {VULKAN_INSTANCE_CONTEXT}")
            })?;
        let device = source
            .source_context(VULKAN_DEVICE_CONTEXT)
            .ok_or_else(|| {
                anyhow::anyhow!("Vulkan producer did not provide {VULKAN_DEVICE_CONTEXT}")
            })?;
        let device_identity = context_object_identity(&device, VULKAN_DEVICE_CONTEXT)
            .ok_or_else(|| anyhow::anyhow!("producer Vulkan context has no GstVulkanDevice"))?;
        Ok(Self {
            instance,
            device,
            device_identity,
        })
    }

    fn install_on_source(&self, source: &AppSource) {
        source.apply_context(&self.instance);
        source.apply_context(&self.device);
    }

    fn install_on_pipeline(&self, pipeline: &gst::Pipeline) {
        pipeline.set_context(&self.instance);
        pipeline.set_context(&self.device);
    }

    fn assert_source(&self, source: &AppSource) -> anyhow::Result<()> {
        let context = source
            .source_context(VULKAN_DEVICE_CONTEXT)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "replacement Vulkan producer did not provide {VULKAN_DEVICE_CONTEXT}"
                )
            })?;
        self.assert_device_context(&context)
    }

    fn assert_device_context(&self, context: &gst::Context) -> anyhow::Result<()> {
        let actual = context_object_identity(context, VULKAN_DEVICE_CONTEXT)
            .ok_or_else(|| anyhow::anyhow!("replacement Vulkan context has no GstVulkanDevice"))?;
        if actual != self.device_identity {
            anyhow::bail!(
                "Vulkan device mismatch before source swap: persistent encoder GstVulkanDevice={:#x}, replacement producer={actual:#x}",
                self.device_identity
            );
        }
        Ok(())
    }
}

fn install_vulkan_context_bridge(
    bridge: &VulkanContextBridge,
    encode_pipe: &gst::Pipeline,
) -> usize {
    bridge.install_on_pipeline(encode_pipe);
    let expected = bridge.device_identity;
    tracing::info!(
        gst_vulkan_device = format_args!("{expected:#x}"),
        "installed producer-owned Vulkan instance/device on encode pipeline before READY"
    );
    expected
}

/// After READY the Vulkan encoder answers with the device it resolved. Pointer equality
/// beats matching GPU names: one GstVulkanDevice owns one VkDevice, so equality proves
/// producer images and encoder queues share a device.
fn assert_vulkan_encoder_device(
    encode_pipe: &gst::Pipeline,
    expected: usize,
) -> anyhow::Result<()> {
    let encoder = encode_pipe
        .by_name(pipeline::VULKAN_ENCODER_NAME)
        .ok_or_else(|| anyhow::anyhow!("Vulkan encoder element is missing"))?;
    let mut query = gst::query::Context::new(VULKAN_DEVICE_CONTEXT);
    if !encoder.query(&mut query) {
        anyhow::bail!("Vulkan encoder did not answer its resolved device context query");
    }
    let context = query
        .context_owned()
        .ok_or_else(|| anyhow::anyhow!("Vulkan encoder returned an empty device context"))?;
    let actual = context_object_identity(&context, VULKAN_DEVICE_CONTEXT)
        .ok_or_else(|| anyhow::anyhow!("Vulkan encoder context has no GstVulkanDevice"))?;
    if actual != expected {
        anyhow::bail!(
            "Vulkan device mismatch before first frame: producer GstVulkanDevice={expected:#x}, encoder={actual:#x}"
        );
    }
    tracing::info!(
        gst_vulkan_device = format_args!("{actual:#x}"),
        "verified producer and encoder share one GstVulkanDevice/VkDevice"
    );
    Ok(())
}

/// Lifecycle + signaling events emitted by a runner.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Starting,
    /// Amendment 59: an adoption's restream finished (how long it took), or failed at a
    /// step. For the agent only; nothing goes out for it.
    Restreamed(Result<Duration, RestreamFailure>),
    HomeSeed(super::home::HomeSeedOutcome),
    /// Fine-grained launch progress while the top-level state remains starting.
    Progress(&'static str),
    Running,
    /// A console session's desktop is displaying at the connector's mode (`None` when the
    /// card reports no mode). The first one is the session's `running`; later ones carry a
    /// mode change or the display coming back.
    Displaying(Option<super::displaying::ScanoutMode>),
    /// A running console session's desktop stopped displaying; the session goes on.
    NotDisplaying(String),
    Stopping,
    /// `Stopping` with the reason as its `state_detail` (the game exit, #726): the browser
    /// must learn why while the container stop is still running, not after it.
    StoppingWith(&'static str),
    /// A play session's Steam game exited and the runtime is kept for adoption (amendment
    /// 39): `session_state{stopped, detail:"game exited", runtime_held:true}`. The runner
    /// lives on, quiet, until the agent adopts or releases it.
    Held,
    /// Steam's shader percentage while the app boots: `session_state{running,
    /// detail:"app booting", launch_progress}` (amendment 39).
    LaunchProgress(u8),
    /// Session stopped cleanly. `bytes_used` is the post-session du measurement when
    /// `QUASAR_HOME_ROOT` is set, else `None`. `detail` is the terminal `stopped` row's
    /// `state_detail`: `None` for an ordinary stop, `Some(PEER_DISCONNECT_DETAIL)` when
    /// the peer's transport died (still a clean stop, never an `error_message`).
    Stopped {
        bytes_used: Option<u64>,
        detail: Option<&'static str>,
    },
    Failed(String),
    /// Terminal failure carrying a machine-readable classification plus the app
    /// container's log tail. Same `session_state{failed}` callback as
    /// [`SessionEvent::Failed`] (`reason` lands in `error_message`), with
    /// `reason_code`/`app_log_tail` additive.
    ///
    /// A separate variant, not extra fields on `Failed`: `Failed(String)` has 40+
    /// construction sites and the Vulkan GPU-global fault detector pattern-matches its
    /// reason text. An app container exiting is never a device-lost.
    AppFailed {
        reason: String,
        /// [`REASON_APP_EXITED_EARLY`], [`REASON_APP_NEVER_PRESENTED`] (#484) or
        /// [`REASON_CLIENT_NEVER_CONNECTED`], which is no fault of the app.
        reason_code: &'static str,
        /// Oldest first; may be empty (a genuinely silent app).
        app_log_tail: Vec<String>,
    },
    /// Snapshot read from the live pipeline's elements/caps. Reliable lifecycle lane,
    /// not the droppable diagnostics lane.
    EffectiveMedia(serde_json::Value),
    /// `session_capture` result ([`crate::session::capture`]). Reliable lane: an admin
    /// asked for it by `capture_id` and is polling, so a drop presents as a capture
    /// that never completes.
    Capture {
        /// `diag.pipeline_dot` | `diag.encoder_props` | `diag.burst_stats`.
        event: &'static str,
        payload: serde_json::Value,
    },
    /// A trace event that must NOT be dropped. [`DiagnosticEventTx`] stays the default for
    /// trace events; three are exceptions. `caps.negotiated` is the only statement of what
    /// the encode branch agreed; `sdp.answer_applied` records a rejected m-line, which
    /// explains a live-looking session with no media; `encoder.stall` is one open stall
    /// plus its recovery, and a dropped half is worse than neither.
    Trace {
        event: &'static str,
        payload: serde_json::Value,
    },
    /// A signaling message (offer/ICE) to relay to the control plane.
    Signaling(SignalMsg),
    /// Amendment 111 H5: `pc`'s transport failed, for the attachment `to` names. The agent
    /// loop writes it only while `to` still stands on its connection (H1, H2, H8–H11).
    TransportFailed {
        pc: PcId,
        to: Binding,
    },
    /// Swap in progress; `session_state{running, detail:"swapping"}`.
    Swapping,
    /// Swap succeeded: the new app is the source AND has presented at least one frame
    /// through the live encoder, never the compositor's own empty frame.
    /// `session_state{running, detail:"swap complete"}`; the control plane commits
    /// `sessions.app_id` on it, and it is the client's quick-switch reveal signal.
    SwapDone,
    /// Swap failed, previous app restored and still running.
    /// `session_state{running, detail:"swap failed; rolled back: <reason>"}`; `app_id`
    /// unchanged.
    SwapRolledBack(String),
    /// #484: app container up but not drawn yet.
    /// `session_state{running, detail:"app booting"}` — top-level state stays `running`
    /// because the transport is live. Once per generation, and only for a generation that
    /// launches an app container. It is that generation's FIRST `running` report: `Running`
    /// is not emitted before it, because a client that reads `running` with any other
    /// detail takes the launch for booted (#749). Later boots (a swap) follow `Running`.
    AppBooting,
    /// The app committed its first mapped top-level surface AND a compositor frame
    /// followed it (`swap_source_ready`, the #487 mitigation).
    /// `session_state{running, detail:"app presented"}`; the launch-loading-screen reveal
    /// signal. Latched: at most once per generation, after `AppBooting`.
    AppPresented,
    /// Steam's helper changed what it needs from the user while the app boots. Feeds the
    /// `session_lifecycle` snapshot only; no `session_state` goes out for it.
    NeedsUser(Option<super::launch_helper::NeedsUser>),
    /// The helper's launch state changed while the app boots; snapshot only, like `NeedsUser`.
    LaunchState(Option<super::launch_helper::LaunchState>),
    /// Why the `AppPresented` that follows shows the stream (`AppBootStep::Present`,
    /// `swap_reveal`); snapshot only.
    Revealed(&'static str),
    /// This generation's app-boot watchdog and reveal cap (`None` is off); snapshot only.
    Budgets {
        app_boot: Option<Duration>,
        reveal_cap: Option<Duration>,
    },
    /// `Stopping` the runner started itself, with the amendment 108 `end_reason`.
    StoppingFor(&'static str),
    /// `Stopping` for the idle reap of a session nobody connected to (`idle_timeout`). The
    /// manager relays it only where the control plane echoed `idle_reap_stopping_v1`.
    StoppingUnconnected,
}

fn serialized_property(element: &gst::Element, name: &str) -> Option<String> {
    element.find_property(name)?;
    element
        .property_value(name)
        .serialize()
        .ok()
        .map(|value| value.to_string())
}

fn current_caps(element: &gst::Element, pad_name: &str) -> Option<String> {
    element
        .static_pad(pad_name)?
        .current_caps()
        .map(|caps| caps.to_string())
}

/// Map an encoder src-caps string (`video/x-h264, …`) to the session codec name.
/// Ordered so `x-h264` doesn't shadow `x-h265`.
fn codec_from_caps_str(caps: &str) -> Option<&'static str> {
    if caps.contains("x-h265") {
        Some("h265")
    } else if caps.contains("x-av1") {
        Some("av1")
    } else if caps.contains("x-h264") {
        Some("h264")
    } else {
        None
    }
}

fn effective_encoder_device_path(
    encoder_factory: Option<&str>,
    reported_device_path: Option<String>,
    resolved_render_node: &str,
) -> Option<String> {
    reported_device_path.or_else(|| {
        // vulkanh264enc has no device-path property, but its device is known:
        // build_video_source picks the GstVulkanDevice by this DRM render node and
        // interpipe forwards that context. Report it so the admin readback is unambiguous.
        (encoder_factory == Some("vulkanh264enc")).then(|| resolved_render_node.to_string())
    })
}

/// Wall-clock milliseconds for a trace event's `ts_unix_ms`.
pub(crate) fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The `effective_media.audio.path` label. Pure so the precedence is unit tested.
///
/// The silent fallback also sets `use_test_audio` (that is how it swaps `pulsesrc` for
/// `audiotestsrc`), so `degraded` must be tested BEFORE `test_audio` or a muted session
/// reports itself as a deliberate test tone.
fn audio_path_label(disabled: bool, degraded: bool, test_audio: bool) -> &'static str {
    if disabled {
        "disabled"
    } else if degraded {
        "silent-fallback"
    } else if test_audio {
        "test-tone"
    } else {
        "sidecar"
    }
}

/// The `effective_media.mic` label (`"off" | "negotiated" | "active"`,
/// `protocol/agent-api.md` microphone amendment §3.1). Pure, so the precedence is unit
/// tested.
///
/// `"negotiated"` requires the control-plane grant (`stream.mic`), the host kill switch
/// `QUASAR_MIC_DISABLED` off, and an audio PeerConnection (the mic m-line rides it).
/// `"active"` is never produced here: the snapshot is emitted once at the first offer,
/// before the inbound track can exist.
fn mic_state_label(granted: bool, host_disabled: bool, audio_pc: bool) -> &'static str {
    if granted && !host_disabled && audio_pc {
        "negotiated"
    } else {
        "off"
    }
}

fn effective_media_snapshot(
    cfg: &SessionConfig,
    encode_pipe: &gst::Pipeline,
    interpipesrc: &gst::Element,
) -> serde_json::Value {
    let encoder = encode_pipe
        .by_name(pipeline::VIDEO_ENCODER_NAME)
        .or_else(|| encode_pipe.by_name(pipeline::VULKAN_ENCODER_NAME));
    let encoder_factory = encoder
        .as_ref()
        .and_then(|e| e.factory())
        .map(|f| f.name().to_string());
    let encoder_device_path = effective_encoder_device_path(
        encoder_factory.as_deref(),
        encoder
            .as_ref()
            .and_then(|e| serialized_property(e, "device-path")),
        &cfg.render_node,
    );
    let encoder_sink_caps = encoder.as_ref().and_then(|e| current_caps(e, "sink"));
    // actual codec: the media type on the encoder's SRC (bitstream) caps.
    let actual_codec = encoder
        .as_ref()
        .and_then(|e| current_caps(e, "src"))
        .as_deref()
        .and_then(codec_from_caps_str);
    let source_caps = current_caps(interpipesrc, "src");
    let prop = |name: &str| encoder.as_ref().and_then(|e| serialized_property(e, name));
    let app_gpu_requested = cfg.container.as_ref().is_some_and(|c| c.gpu);
    let memory_path = encoder_sink_caps
        .as_deref()
        .and_then(|caps| {
            ["CUDAMemory", "VAMemory", "VulkanImage", "DMABuf"]
                .into_iter()
                .find(|feature| caps.contains(feature))
        })
        .unwrap_or("system");
    // #384: what the app container was told its display is, which the stream mode alone
    // cannot answer (rendered at 1440p, or rendered at 1080p and upscaled?). Computed by
    // the same function the launch uses over the same catalog env, so it cannot drift
    // from what was injected.
    let app_display_mode = AppDisplayMode {
        width: cfg.stream.width,
        height: cfg.stream.height,
        fps: cfg.stream.fps,
    };
    let app_display = app_display_env(
        app_display_mode,
        &cfg.container
            .as_ref()
            .map(|c| c.env.clone())
            .unwrap_or_default(),
    );
    let app_display_injected: serde_json::Map<String, serde_json::Value> = app_display
        .vars
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();
    let audio_path = audio_path_label(
        pipeline::audio_disabled(),
        cfg.audio_degraded_reason.is_some(),
        cfg.use_test_audio,
    );
    // Must stay the same condition `pipeline::build_encode_pipeline` builds the audio
    // pipeline on: it is what a mic m-line can exist under.
    let has_audio_pc = !pipeline::audio_disabled();
    let mic_state = mic_state_label(cfg.stream.mic, pipeline::mic_disabled(), has_audio_pc);

    serde_json::json!({
        "configured": {
            "render_node": cfg.render_node_configured,
            // The host-configured encoder, retained across a per-session codec fallback;
            // the actual factory below reveals the fallback.
            "encoder": format!("{:?}", cfg.configured_encoder).to_lowercase(),
            // The control-plane-assigned codec (sessions.codec). Under a QUASAR_CODEC
            // override this stays the assigned value; `actual.codec` reveals the real one.
            "codec": cfg.configured_codec.as_str(),
            "bitrate_kbps": cfg.stream.bitrate_kbps,
            "profile": cfg.stream.h264_profile,
            "gop": cfg.gop,
            "slices": cfg.num_slices,
            "game_gpu_access": app_gpu_requested
        },
        "resolved": {
            "render_node": cfg.render_node,
            "cuda_device_id": cfg.cuda_device_id,
            "stream": true
        },
        "actual": {
            "game_gpu_access": app_gpu_requested,
            "compositor_render_node": cfg.render_node,
            "source_caps": source_caps,
            "encoder_sink_caps": encoder_sink_caps,
            "memory_path": memory_path,
            "zero_copy": memory_path != "system",
            "codec": actual_codec,
            // True when QUASAR_CODEC forced a codec different from the assigned one.
            "codec_env_override": cfg.codec_env_override,
            "encoder_factory": encoder_factory,
            "encoder_device_path": encoder_device_path,
            "encoder_cuda_device_id": prop("cuda-device-id"),
            "rate_control": prop("rate-control"),
            "bitrate": prop("bitrate"),
            "profile": prop("profile"),
            "gop": prop("gop-size").or_else(|| prop("key-int-max")).or_else(|| prop("idr-period")),
            "slices": prop("num-slices"),
            "source_topology": "interpipe",
            "stream": true
        },
        // The app container's own display mode (what the app and any nested gamescope
        // see), distinct from the streamed mode above. `source`: `agent` |
        // `app-catalog` | `disabled` (knob `QUASAR_APP_DISPLAY_ENV`). Configured, not
        // measured: waylanddisplaysrc exposes no app-surface geometry.
        "app_display": {
            "width": app_display_mode.width,
            "height": app_display_mode.height,
            "refresh_hz": app_display_mode.fps,
            "source": app_display.source.as_str(),
            "gamescope_env": app_display.gamescope_env,
            "injected": app_display_injected
        },
        // `path`: sidecar (real app audio) | test-tone (QUASAR_USE_TEST_AUDIO) |
        // silent-fallback (sidecar wanted but unavailable, the session is MUTE) |
        // disabled (QUASAR_AUDIO_DISABLED, no audio m-line, #304). `degraded` is true
        // only for silent-fallback. Exists because a mute session was otherwise
        // indistinguishable from a healthy one above the agent: the fallback logged one
        // WARN and still reported `running`. `QUASAR_AUDIO_REQUIRED` makes it terminal.
        "audio": {
            "path": audio_path,
            "degraded": cfg.audio_degraded_reason.is_some(),
            "reason": cfg.audio_degraded_reason,
            "required": cfg.audio_required,
            "pulse_server": cfg.pulse_server.is_some()
        },
        // Mic capture state; see `mic_state_label`. Oversight sees state only, never
        // content: the agent decodes straight into the sidecar and records nothing.
        "mic": mic_state
    })
}

/// Does this bus message text say the graph could not agree a format? Used only to pick
/// `encoder.stall`'s reason discriminant; never fails a session. Matched over GError +
/// debug text, because GStreamer spells it several ways.
fn is_negotiation_message(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("not-negotiated") || t.contains("not negotiated") || t.contains("could not link")
}

/// Read one string-valued field off a caps' first structure.
fn caps_field_str(caps: &gst::Caps, field: &str) -> Option<String> {
    caps.structure(0)?.get::<String>(field).ok()
}

/// The frame size + rate the encoder input is negotiated at, read off live caps.
/// `None` for a field the caps do not carry (an unnegotiated pad, an odd format).
fn caps_size(caps: &gst::Caps) -> serde_json::Value {
    let Some(st) = caps.structure(0) else {
        return serde_json::Value::Null;
    };
    let fps = st
        .get::<gst::Fraction>("framerate")
        .ok()
        .filter(|f| f.denom() != 0)
        .map(|f| f.numer() / f.denom());
    serde_json::json!({
        "w": st.get::<i32>("width").ok(),
        "h": st.get::<i32>("height").ok(),
        "fps": fps,
    })
}

/// The `caps.negotiated` payload: what the encode branch agreed, right now. Separate from
/// the one-shot `session.effective_media`, which goes stale after the first rung step.
/// Pure reads of live pad caps and element properties on the runner's tick: no probes, no
/// property writes, nothing that can renegotiate (#270).
fn caps_negotiated_payload(
    trigger: &str,
    encode_pipe: &gst::Pipeline,
    encode_size: (i32, i32),
    fps: i32,
) -> serde_json::Value {
    let encoder = encode_pipe
        .by_name(pipeline::VIDEO_ENCODER_NAME)
        .or_else(|| encode_pipe.by_name(pipeline::VULKAN_ENCODER_NAME));
    let encoder_factory = encoder
        .as_ref()
        .and_then(|e| e.factory())
        .map(|f| f.name().to_string());
    let sink_caps = encoder
        .as_ref()
        .and_then(|e| e.static_pad("sink"))
        .and_then(|p| p.current_caps());
    let src_caps = encoder
        .as_ref()
        .and_then(|e| e.static_pad("src"))
        .and_then(|p| p.current_caps());
    let pay_caps = encode_pipe
        .by_name(pipeline::VIDEO_PAYLOADER_NAME)
        .and_then(|e| e.static_pad("src"))
        .and_then(|p| p.current_caps());
    // VA/NVENC/Vulkan encoders expose no `profile` property (the downstream capsfilter
    // selects it), so the negotiated src caps are the authority; the property is only a
    // fallback for an encoder that has one (openh264).
    let profile = src_caps
        .as_ref()
        .and_then(|c| caps_field_str(c, "profile"))
        .or_else(|| {
            encoder
                .as_ref()
                .and_then(|e| serialized_property(e, "profile"))
        });
    let level = src_caps.as_ref().and_then(|c| caps_field_str(c, "level"));
    let codec = src_caps
        .as_ref()
        .map(|c| c.to_string())
        .as_deref()
        .and_then(codec_from_caps_str);
    // Prefer the size the encoder input really negotiated; fall back to the session's
    // pinned encode size when the pad has no caps yet (a pre-roll race on the tick).
    let size = match sink_caps.as_ref() {
        Some(c) => caps_size(c),
        None => serde_json::json!({ "w": encode_size.0, "h": encode_size.1, "fps": fps }),
    };
    serde_json::json!({
        "trigger": trigger,
        "encoder_factory": encoder_factory,
        "codec": codec,
        "profile": profile,
        "level": level,
        "encoder_sink_caps": sink_caps.map(|c| c.to_string()),
        "encoder_src_caps": src_caps.map(|c| c.to_string()),
        "payloader_src_caps": pay_caps.map(|c| c.to_string()),
        "size": size,
    })
}

/// The scale-stage / display context an `encoder_props` capture reports. Built here from
/// state the runner already holds so `session::capture` never reaches into pipeline
/// internals. Pure reads: no locks, no property sets, nothing that can renegotiate.
fn capture_stage_snapshot(
    lever: &pipeline::EncodeResolutionLever,
    encode_size: (i32, i32),
    current_render: Option<(i32, i32)>,
    current_ui_scale: Option<f64>,
    ring_depth: Option<u32>,
) -> serde_json::Value {
    let stage = lever.stage();
    let (req_w, req_h) = stage.requested();
    let (cur_w, cur_h) = stage.current();
    serde_json::json!({
        "external_resize_supported": stage.supported,
        "fps_lever": stage.fps_lever,
        "launch": { "width": stage.launch.0, "height": stage.launch.1, "fps": stage.fps },
        // Asked-for vs negotiated: a persistent gap is a resize that never completed.
        "requested": { "width": req_w, "height": req_h },
        "current": { "width": cur_w, "height": cur_h, "fps": stage.current_fps() },
        // The pinned encode size and the compositor's app-facing mode, the same pair
        // `session_metrics` echoes.
        "encode_size": { "width": encode_size.0, "height": encode_size.1 },
        "render": current_render.map(|(w, h)| serde_json::json!({ "width": w, "height": h })),
        "ui_scale": current_ui_scale,
        // The ring-depth the compositor was given (WOLF_VULKAN_RING or the HEVC pin).
        "encode_src_ring_depth": ring_depth,
    })
}

/// A discrete host-side trace event, forwarded on the bounded diagnostic lane.
#[derive(Debug, Clone)]
pub struct TraceEvent {
    pub ts_unix_ms: i64,
    pub event: &'static str,
    pub payload: serde_json::Value,
}

/// Bounded, non-blocking diagnostics lane. Lifecycle, terminal, swap and
/// signaling events use a separate reliable channel, so a trace flood cannot
/// consume its memory or delay critical events.
#[derive(Clone)]
pub struct DiagnosticEventTx {
    tx: mpsc::Sender<(String, TraceEvent)>,
    dropped_interval: Arc<AtomicU64>,
    dropped_total: Arc<AtomicU64>,
}

impl DiagnosticEventTx {
    pub fn new(
        tx: mpsc::Sender<(String, TraceEvent)>,
        dropped_interval: Arc<AtomicU64>,
        dropped_total: Arc<AtomicU64>,
    ) -> Self {
        Self {
            tx,
            dropped_interval,
            dropped_total,
        }
    }

    pub fn try_emit(&self, session_id: String, event: TraceEvent) {
        if self.tx.try_send((session_id, event)).is_err() {
            self.dropped_interval.fetch_add(1, Ordering::Relaxed);
            self.dropped_total.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A request to swap the session's source app, from `session_swap_app`.
#[derive(Debug, Clone)]
pub struct SwapRequest {
    /// The new app container to launch, or `None` for a bare compositor.
    pub container: Option<super::container::ContainerSpec>,
    /// Amendment 39: switch Steam games in the running container when this runner can.
    pub in_place: bool,
}

/// Why an adoption's restream failed (amendment 59): the logged step and why, and whether
/// it is the hardware's own answer (an element, caps or encoder refusal), which the agent
/// remembers for the connection epoch. A start failure, a lost device or a load-dependent
/// step never is.
#[derive(Debug, Clone, PartialEq)]
pub struct RestreamFailure {
    pub step: &'static str,
    pub why: String,
    pub deterministic: bool,
}

impl RestreamFailure {
    pub(crate) fn new(step: &'static str, why: impl Into<String>) -> Self {
        Self {
            step,
            why: why.into(),
            deterministic: false,
        }
    }

    fn hardware(step: &'static str, why: impl Into<String>) -> Self {
        Self {
            deterministic: true,
            ..Self::new(step, why)
        }
    }
}

/// How long a rebuilt encoder has to put out its first buffer; the agent's deadline
/// (agent.rs `ADOPT_RESTREAM_DEADLINE`) usually stops it sooner.
const REBUILD_OUTPUT_WAIT: Duration = Duration::from_secs(5);

/// Test hook: a rebuild's new encoder is given caps nothing can meet, as a caps
/// negotiation failure would.
#[cfg(test)]
pub(crate) static REBUILD_BREAK_CAPS: AtomicBool = AtomicBool::new(false);

/// Test hook: how long a rebuild stands still with the old encoder gone and the new one
/// not built, so a test can land the agent's deadline there.
#[cfg(test)]
pub(crate) static REBUILD_PAUSE_MS: AtomicU64 = AtomicU64::new(0);

/// Test hook: how long a restream stands still before it starts, so a test can stop the
/// session while one is in flight.
#[cfg(test)]
pub(crate) static RESTREAM_PAUSE_MS: AtomicU64 = AtomicU64::new(0);

/// Test hook: how long an authorized adoption stands still after `decision.wait` returns
/// `true` and before adoption bookkeeping runs, so a test can land a WebTransport `hello`
/// between the manager's publish and the runner's post-wait steps.
#[cfg(test)]
pub(crate) static ADOPT_POST_AUTH_PAUSE_MS: AtomicU64 = AtomicU64::new(0);

/// Test hook: a swap's replacement is never taken as shown, as a held game's is not, so a
/// test can stop the session while the swap waits.
#[cfg(test)]
pub(crate) static SWAP_HOLD: AtomicBool = AtomicBool::new(false);

/// Test hook (#1005): the launch helper that reports a game exit is not installed beside the
/// test binary, so a live test names the session whose game exit it drives.
#[cfg(test)]
pub(crate) static FORCED_GAME_EXIT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Whether this session's game exit is forced by [`FORCED_GAME_EXIT`]; never in production.
#[cfg(test)]
fn forced_game_exit(session_id: &str) -> bool {
    FORCED_GAME_EXIT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_deref()
        == Some(session_id)
}

#[cfg(not(test))]
fn forced_game_exit(_: &str) -> bool {
    false
}

/// The single commit decision for an adoption restream/retransport (amendments 59, 106). One
/// deadline is shared by both sides and the first to reach the state wins: the manager claims
/// it before the deadline, then relabels, publishes any staged WebTransport sender and
/// authorizes; or the runner rejects it at the deadline, however stalled the manager is. A
/// manager that loses the claim never publishes the sender.
#[derive(Debug, Clone)]
pub struct AdoptDecision(Arc<AdoptGate>);

#[derive(Debug)]
struct AdoptGate {
    state: std::sync::Mutex<Decision>,
    decided: std::sync::Condvar,
    deadline: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Open,
    /// The manager won; it is committing synchronously and authorizes next.
    Claimed,
    Authorized,
    Rejected,
}

impl AdoptDecision {
    pub(crate) fn new(deadline: Instant) -> Self {
        Self(Arc::new(AdoptGate {
            state: std::sync::Mutex::new(Decision::Open),
            decided: std::sync::Condvar::new(),
            deadline,
        }))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Decision> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The manager's claim, before it commits anything: `false` once the deadline has passed
    /// or the runner left, and the adoption is then a failure.
    pub(crate) fn claim(&self, now: Instant) -> bool {
        let mut state = self.state();
        if *state == Decision::Open {
            *state = if now < self.0.deadline {
                Decision::Claimed
            } else {
                Decision::Rejected
            };
            self.0.decided.notify_all();
        }
        *state == Decision::Claimed
    }

    /// After a won [`Self::claim`]: the runner may emit adopting reports and launch the helper,
    /// only while still claimed and before the shared deadline.
    pub(crate) fn authorize(&self) -> bool {
        self.authorize_at(Instant::now())
    }

    pub(crate) fn authorize_at(&self, now: Instant) -> bool {
        let mut state = self.state();
        if *state == Decision::Claimed && now < self.0.deadline {
            *state = Decision::Authorized;
            self.0.decided.notify_all();
            return true;
        }
        if matches!(*state, Decision::Open | Decision::Claimed) {
            *state = Decision::Rejected;
            self.0.decided.notify_all();
        }
        false
    }

    pub(crate) fn reject(&self) {
        let mut state = self.state();
        if matches!(*state, Decision::Open | Decision::Claimed) {
            *state = Decision::Rejected;
            self.0.decided.notify_all();
        }
    }

    /// The runner's wait: bounded by the shared deadline (whether Open or Claimed), never by
    /// the manager's progress.
    pub(crate) fn wait(&self, stop: &AtomicBool) -> bool {
        let mut state = self.state();
        loop {
            match *state {
                Decision::Authorized => return !stop.load(Ordering::Relaxed),
                Decision::Rejected => return false,
                Decision::Open | Decision::Claimed => {
                    let now = Instant::now();
                    if stop.load(Ordering::Relaxed) || now >= self.0.deadline {
                        *state = Decision::Rejected;
                        self.0.decided.notify_all();
                        return false;
                    }
                    let wait = self
                        .0
                        .deadline
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(20));
                    let (guard, _) = self
                        .0
                        .decided
                        .wait_timeout(state, wait)
                        .unwrap_or_else(|e| e.into_inner());
                    state = guard;
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn decided(&self) -> Option<bool> {
        match *self.state() {
            Decision::Open | Decision::Claimed => None,
            Decision::Authorized => Some(true),
            Decision::Rejected => Some(false),
        }
    }
}

/// One relay signaling message queued from the agent loop to the runner, carrying the
/// control-plane session id it was addressed to (#1781) so a stale viewer's queued answer
/// drained after an adoption is dropped rather than applied to the adopting session.
#[derive(Debug, Clone)]
pub struct RelaySignal {
    pub session_id: String,
    pub msg: SignalMsg,
    /// The envelope's `attachment_id` (agent-api.md §Signaling relay), when it is a
    /// non-empty string.
    pub attachment_id: Option<String>,
    /// The control-plane connection that carried it.
    pub connection: Connection,
}

/// A `session_assign` that adopts this runner's runtime (amendment 39, `adopt_session_id`).
/// The agent has already checked that it may, and re-labels the runtime's reports.
#[derive(Debug, Clone)]
pub struct AdoptRequest {
    /// The adopting session's control-plane id (#1781): inbound signaling must match it.
    pub session_id: String,
    /// As on the adopting assign: `Play`, `Parked`, or `None` from a control plane that sends
    /// no `kind` (the switch off), whose session is then never held.
    pub kind: Option<SessionKind>,
    /// The adopting session's app: what a play session launches, and what an in-place swap
    /// is compared against from now on.
    pub container: Option<super::container::ContainerSpec>,
    pub idle_timeout: Duration,
    pub app_boot_timeout: Option<Duration>,
    /// Amendment 59: the adopting session's stream, when its codec, H.264 profile, bitrate
    /// or fps differs (its size moves by the display update that follows the adoption). The runner moves the
    /// runtime to it and answers [`SessionEvent::Restreamed`] before anything else of the
    /// adoption; the agent re-labels only on `Ok`.
    pub restream: Option<super::StreamParams>,
    /// Amendment 106 (d): move the runtime to the adopting session's transport, after any
    /// restream and answered by the same [`SessionEvent::Restreamed`].
    pub retransport: bool,
    /// The adopting session's WebTransport, when the agent serves it: `None` is WebRTC only.
    pub webtransport: Option<WtAdopt>,
    /// The manager's authorization gate for a restream/retransport adoption; `None` when
    /// already committed synchronously (non-restream adoption or direct runner tests).
    pub commit: Option<AdoptDecision>,
}

/// Amendment 106 (d): the WebTransport sender an adoption attaches.
#[derive(Debug, Clone)]
pub struct WtAdopt {
    /// The id its client presents in `hello`: the play session's, never the runtime's (#1197).
    pub session_id: String,
    pub pyrowave: Option<crate::webtransport::PyroWaveGrant>,
}

/// `to` runs in `from`'s container with only `STEAM_STARTUP_FLAGS` changed (amendment 39).
/// `require_local_image` is launch policy, not part of the app.
fn same_container_but_flags(
    from: &super::container::ContainerSpec,
    to: &super::container::ContainerSpec,
) -> bool {
    let strip = |spec: &super::container::ContainerSpec| {
        let mut spec = spec.clone();
        spec.env.remove("STEAM_STARTUP_FLAGS");
        spec.require_local_image = false;
        spec
    };
    strip(from) == strip(to)
}

/// `session_swap_app` carries no compatibility tools, so the swap target gets the session's
/// (`compat_tools::carry`) before anything compares or launches it.
fn inherit_session_tools(current: Option<&super::container::ContainerSpec>, req: &mut SwapRequest) {
    if let (Some(current), Some(next)) = (current, req.container.as_mut()) {
        crate::compat_tools::carry(current, next);
    }
}

/// The games an in-place swap moves between, `(A, B)`, or `None` for today's container
/// swap: it needs the session's launch helper connected, and the two apps differing in
/// `STEAM_STARTUP_FLAGS` alone, each naming its game (amendment 39).
fn in_place_plan(
    current: Option<&super::container::ContainerSpec>,
    req: &SwapRequest,
    reports: Option<LaunchReports>,
) -> Option<(u32, u32)> {
    let (current, next) = (current?, req.container.as_ref()?);
    if !req.in_place
        || !reports.is_some_and(|r| r.helper_connected)
        || !same_container_but_flags(current, next)
    {
        return None;
    }
    let appid = super::launch_helper::appid_from_env;
    Some((appid(&current.env)?, appid(&next.env)?))
}

/// How long each half of an in-place swap may take: `swap complete` or the session's end
/// follows the ack within 100 s (amendment 39). The quit half covers the helper's 20 s close,
/// 10 s SIGTERM and SIGKILL, and its 60 s wait for a started exit cloud sync.
const IN_PLACE_QUIT_BOUND: Duration = Duration::from_secs(94);
const IN_PLACE_LAUNCH_BOUND: Duration = Duration::from_secs(5);

/// How long a session end waits for a Steam game to quit and its exit cloud sync to end before
/// the container stop (#742); a game the player already quit has only the sync left (#810). The
/// #759 spike measured close + sync at 2.8–9.3 s, uploads 1–3 s. Raise neither number alone: this bound, the 10 s container stop and the
/// teardown after it must fit the web's 45 s closing wait (`MAX_CLOSING_RETRY_WAIT_MS`,
/// `web/src/pages/app/capacityRetry.ts`). A container swap (#809) also spends it inside the
/// swap budget: 20 s compositor + this bound + 10 s stop + 45 s app ready must stay under the
/// web's 110 s (`CLIENT_SWAP_TIMEOUT_MS`) and the control plane's 120 s
/// (`swapUnresolvedAfter`). It must cover the helper's timeline for a game
/// that ignores the close (`QUIT_CLOSE_GRACE` 20 s, then SIGTERM: about 21–24 s to the sync).
const END_QUIT_BOUND: Duration = Duration::from_secs(30);

/// Any session end with a Steam game that runs, or that the player just quit (#742, #810), and a
/// container swap away from one (#809): quit the game the in-place swap's way and wait for
/// Steam's cloud sync, at most `bound`: [`END_QUIT_BOUND`], or less where a session end's
/// deadline leaves less. `when` names the caller in the log lines. No
/// helper, or no target game (held, parked), returns at once.
fn quit_game_for_end(
    launch: Option<&super::launch_helper::LaunchSocket>,
    when: &str,
    bound: Duration,
) {
    use super::launch_helper::EndQuit;
    let Some(launch) = launch else {
        return;
    };
    let started = Instant::now();
    let (appid, why) = match launch.quit_running_game(bound) {
        EndQuit::NoGame => return,
        EndQuit::Done {
            appid,
            ok: true,
            cloud_synced: true,
            ..
        } => {
            tracing::info!(
                token = "session-end-cloud-synced",
                appid,
                "{when}: Steam app {appid} quit and its cloud sync ended in {:?}",
                started.elapsed()
            );
            return;
        }
        EndQuit::Done {
            appid,
            ok: true,
            cloud_sync_started: false,
            ..
        } => {
            tracing::info!(
                token = "session-end-no-cloud-sync",
                appid,
                "{when}: Steam app {appid} quit with no exit cloud sync in {:?}",
                started.elapsed()
            );
            return;
        }
        EndQuit::Done {
            appid, ok: true, ..
        } => (
            appid,
            "quit, but no end of its cloud sync was seen".to_string(),
        ),
        EndQuit::Done { appid, .. } => (appid, "would not quit".to_string()),
        EndQuit::TimedOut { appid } => (
            appid,
            format!("did not quit and sync within {}s", bound.as_secs()),
        ),
    };
    tracing::warn!(
        token = "session-end-cloud-sync-unfinished",
        appid,
        "{when}: Steam app {appid} {why}; tearing down"
    );
}

/// An in-place swap in progress, advanced on the runner's tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InPlaceStep {
    Quitting { from: u32, to: u32, since: Instant },
    Launching { to: u32, since: Instant },
}

#[derive(Debug, PartialEq, Eq)]
enum InPlaceAction {
    Wait,
    /// A has quit: arm the reader on B and send `launch B`.
    Launch(u32),
    /// The helper ran `launch B`.
    Done,
    /// B cannot be started; A is gone, so the session ends.
    Fail(&'static str),
}

impl InPlaceStep {
    /// Pure: what the helper's latest result means at `now`. A result for another command is
    /// a replay, not this one's.
    fn advance(&mut self, now: Instant, reports: LaunchReports) -> InPlaceAction {
        let done = reports.last_command;
        match *self {
            InPlaceStep::Quitting { from, to, since } => match done {
                Some(d) if d.command == HelperCommand::Quit(from) && d.ok => {
                    tracing::info!(
                        token = "swap-in-place-quit",
                        cloud_synced = ?d.cloud_synced,
                        cloud_sync_started = ?d.cloud_sync_started,
                        "in-place swap: Steam app {from} quit; launching {to}"
                    );
                    *self = InPlaceStep::Launching { to, since: now };
                    InPlaceAction::Launch(to)
                }
                Some(d) if d.command == HelperCommand::Quit(from) => {
                    InPlaceAction::Fail("the game it switched from would not quit")
                }
                _ if now.saturating_duration_since(since) >= IN_PLACE_QUIT_BOUND => {
                    InPlaceAction::Fail("the game it switched from did not quit in time")
                }
                _ => InPlaceAction::Wait,
            },
            InPlaceStep::Launching { to, since } => match done {
                Some(d) if d.command == HelperCommand::Launch(to) && d.ok => InPlaceAction::Done,
                Some(d) if d.command == HelperCommand::Launch(to) => {
                    InPlaceAction::Fail("Steam could not be asked to launch the game")
                }
                _ if now.saturating_duration_since(since) >= IN_PLACE_LAUNCH_BOUND => {
                    InPlaceAction::Fail("the launch helper did not launch the game")
                }
                _ => InPlaceAction::Wait,
            },
        }
    }
}

/// `launch_progress` while an app boots (amendment 39): on change, at most once a second.
#[derive(Default)]
struct ProgressThrottle {
    sent: Option<(u8, Instant)>,
}

impl ProgressThrottle {
    fn next(&mut self, now: Instant, percent: Option<u8>) -> Option<u8> {
        let percent = percent?;
        match self.sent {
            Some((last, _)) if last == percent => None,
            Some((_, at)) if now.saturating_duration_since(at) < Duration::from_secs(1) => None,
            _ => {
                self.sent = Some((percent, now));
                Some(percent)
            }
        }
    }
}

/// `protocol/agent-api.md` `session_display_update`. Partial: `None` means "leave as is".
/// Validated before it reaches the runner ([`validate_display_update`], called
/// synchronously in the agent loop so a rejection can be acked `ok:false`); the runner
/// only applies.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DisplayUpdateRequest {
    pub render_width: Option<i32>,
    pub render_height: Option<i32>,
    pub ui_scale: Option<f64>,
    /// The new external (encoded) size, i.e. the frame size on the wire. `None` leaves
    /// it as is. One `(w, h)` rather than two Options: meaningless by halves.
    pub stream: Option<(i32, i32)>,
}

/// Floor for a render dimension (agent-api.md `session_display_update`).
const RENDER_DIM_MIN: i32 = 16;
/// UI-scale bounds (agent-api.md `session_display_update`).
const UI_SCALE_MIN: f64 = 1.0;
const UI_SCALE_MAX: f64 = 3.0;

/// What the agent loop needs to validate a `session_display_update` synchronously, before
/// it must ack. Held per running session in `agent::RunningHandle`.
///
/// The render and external axes are INDEPENDENT: each is bounded only by `launch`, neither
/// bounds the other, and `render` may sit above `external` (4K internal on a wire degraded
/// to 1080p). The compositor always composites into its launch-size framebuffer and
/// `session::pipeline::scale_stage` resamples it to `external`, so an external step is
/// invisible to the app and can never move `render`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionDisplayState {
    /// The assigned (pinned) encode size: the ceiling and the top rung.
    pub launch: (i32, i32),
    /// The live external (encoded) size. Equals `launch` until a `stream_*` update.
    pub external: (i32, i32),
    /// The live render size; `None` is the launch size.
    pub render: Option<(i32, i32)>,
    /// The live UI scale; `None` is the compositor's default (1.0).
    pub ui_scale: Option<f64>,
    /// `pipeline::external_resize_supported`. A `stream_*` request is rejected when
    /// false, never silently ignored.
    pub external_resize_supported: bool,
}

impl SessionDisplayState {
    /// A freshly started session: at its launch size, no render override.
    pub fn new(launch: (i32, i32), external_resize_supported: bool) -> Self {
        Self {
            launch,
            external: launch,
            render: None,
            ui_scale: None,
            external_resize_supported,
        }
    }

    /// Fold an accepted update (`eff` as returned by [`validate_display_update`]) forward.
    /// Independent axes: each half moves only its own field. `render` must move only
    /// through [`fold_render_size`], shared with the runner's fold, so the agent's mirror
    /// and the runner's live state cannot drift.
    pub fn apply(&mut self, eff: &DisplayUpdateRequest) {
        if let Some((w, h)) = eff.stream {
            self.external = (w, h);
        }
        if let (Some(w), Some(h)) = (eff.render_width, eff.render_height) {
            fold_render_size(&mut self.render, (w, h), self.launch);
        }
        if let Some(scale) = eff.ui_scale {
            self.ui_scale = (scale != UI_SCALE_MIN).then_some(scale);
        }
    }
}

/// The one render-size fold rule, shared by the runner's live state
/// ([`fold_display_update`]) and the agent's mirror ([`SessionDisplayState::apply`]) so
/// the two cannot drift.
///
/// A render size equal to the LAUNCH size folds to `None`, which stops the
/// `session_metrics` echo and makes the runner send the compositor its `"0x0"`
/// follow-the-framebuffer reset. Compared against launch, never the current external
/// size: the external size lives downstream of the compositor.
fn fold_render_size(render: &mut Option<(i32, i32)>, requested: (i32, i32), launch: (i32, i32)) {
    *render = if requested == launch {
        None
    } else {
        Some(requested)
    };
}

/// Validate a `session_display_update` against a session's live display state and return
/// the effective request for the runner. `Err(why)` makes the agent ack `ok:false` with
/// `display_update_rejected: <why>`, leaving the session untouched; a rejected update
/// never fails the session (`protocol/agent-api.md`).
///
/// Rules:
/// - `render_width`/`render_height` both-or-neither; `16 ≤ dim ≤` the LAUNCH size; even.
/// - `1.0 ≤ ui_scale ≤ 3.0`.
/// - `stream_*` must be a rung of this session's aspect family (`session::rungs`, the
///   mirror of the control plane's table) and needs a live-resize lever.
///
/// Never rewrites the request: the render and external axes are independent and there is
/// no `internal ≤ external` clamp, because the scale stage downsamples the launch-size
/// framebuffer to the external rung. The return is always `*req` modulo rejections.
pub fn validate_display_update(
    req: &DisplayUpdateRequest,
    st: &SessionDisplayState,
) -> Result<DisplayUpdateRequest, String> {
    let eff = *req;

    if let Some((w, h)) = req.stream {
        if !st.external_resize_supported {
            return Err("encoder does not support live resize".to_string());
        }
        if !crate::session::rungs::is_rung(w, h, st.launch.0, st.launch.1) {
            return Err(format!(
                "stream size {w}x{h} is not a rung of this session (launch {}x{})",
                st.launch.0, st.launch.1
            ));
        }
    }
    match (req.render_width, req.render_height) {
        (Some(w), Some(h)) => {
            // Bounded by the LAUNCH size, not the current external size: a render size
            // above external is legal and is resolved downstream by the scale stage.
            for (label, v, max) in [
                ("render_width", w, st.launch.0),
                ("render_height", h, st.launch.1),
            ] {
                if v < RENDER_DIM_MIN {
                    return Err(format!("{label} {v} below floor {RENDER_DIM_MIN}"));
                }
                if v > max {
                    return Err(format!("{label} {v} above the session launch size {max}"));
                }
                if v % 2 != 0 {
                    return Err(format!("{label} {v} is not even"));
                }
            }
        }
        // External-only: an external step never touches the render size.
        (None, None) => {}
        _ => {
            return Err("render_width and render_height must be sent together".to_string());
        }
    }

    if let Some(s) = req.ui_scale {
        if !s.is_finite() || !(UI_SCALE_MIN..=UI_SCALE_MAX).contains(&s) {
            return Err(format!(
                "ui_scale {s} outside {UI_SCALE_MIN}..={UI_SCALE_MAX}"
            ));
        }
    }
    if req.render_width.is_none() && req.ui_scale.is_none() && req.stream.is_none() {
        return Err("empty display update".to_string());
    }
    Ok(eff)
}

/// Fold a partial display update into the session's live values; `None` leaves as is.
/// Split out from [`apply_display_update`] so it is unit-testable without a pipeline.
fn fold_display_update(
    req: &DisplayUpdateRequest,
    current_render: &mut Option<(i32, i32)>,
    current_ui_scale: &mut f64,
    encode: (i32, i32),
) {
    if let (Some(w), Some(h)) = (req.render_width, req.render_height) {
        fold_render_size(current_render, (w, h), encode);
    }
    if let Some(s) = req.ui_scale {
        *current_ui_scale = s;
    }
}

/// Apply the external half of a display update: retarget the encode-side scale stage.
///
/// Returns nothing, because the resize completes asynchronously (the capsfilter
/// renegotiates on the next buffer) and `ScaleStage::current()` here is deterministically
/// one step stale. The `session_metrics` echo is written from the lever's completion
/// callback instead — see [`resolution_lever_with_echo`] and `resize::arm_on_next_caps`.
///
/// Fail-open: a refused retarget warns and changes nothing rather than failing the
/// session.
fn apply_stream_update(lever: &pipeline::EncodeResolutionLever, w: i32, h: i32) {
    // `set_rung_tagged`, not `set_rung`: a human resize, so its `caps.negotiated` must
    // carry `trigger:"scale_rebuild"` rather than the ladder's `rung_step`.
    match lever.set_rung_tagged(w, h, pipeline::trigger::SCALE_REBUILD) {
        Ok(_) => {
            // D4: a HUMAN set this size (this function is only ever reached from a
            // `session_display_update`, i.e. PATCH /v1/sessions/{id}/display). A
            // non-launch size PINS the session so the ABR ladder stops moving it; the
            // launch size RELEASES it back to `auto`. `Ok(false)` (a no-op resize) still
            // counts — re-picking the size you are already on is still a statement of
            // ownership. A refused (`Err`) retarget changes nothing: the size never moved,
            // so neither does its ownership.
            let pinned = (w, h) != lever.stage().launch;
            lever.set_pinned(pinned);
            tracing::info!(
                "external resolution: retarget to {w}x{h} issued by request — session is now {}",
                if pinned {
                    "PINNED (ladder will not move it)"
                } else {
                    "AUTO (ladder may move it)"
                }
            );
        }
        Err(e) => tracing::warn!(
            token = "external-resolution-retarget-refused",
            "external resolution: retarget to {w}x{h} refused: {e:#}"
        ),
    }
}

/// Apply an already-validated display update to a source generation's compositor element
/// and fold it into the echo state.
///
/// Must NOT re-inject `QUASAR_STREAM_*`: those describe the encode size, while apps read
/// render size from `wl_output.mode`.
///
/// Fail-open on a compositor image predating the `render-width`/`render-height`/`ui-scale`
/// properties: warn and change nothing, since `set_property` on an absent property panics
/// in gstreamer-rs and a panicking runner thread kills the session.
fn apply_display_update(
    source: &AppSource,
    req: &DisplayUpdateRequest,
    current_render: &mut Option<(i32, i32)>,
    current_ui_scale: &mut f64,
    encode: (i32, i32),
    metrics: &SessionMetrics,
    // The encode-side lever. `None` on a local-only console session, which has no encode
    // pipeline; the agent loop already rejects `stream_*` there.
    lever: Option<&pipeline::EncodeResolutionLever>,
) {
    if let Some((w, h)) = req.stream {
        match lever {
            // The SIZE echo is written from the lever's completion callback when the
            // renegotiation lands; only the OWNER half belongs here, because ownership is
            // decided by the request, not by the renegotiation.
            Some(lever) => {
                apply_stream_update(lever, w, h);
                metrics.set_external_owner_pinned(lever.pinned());
            }
            None => tracing::warn!(
                token = "display-update-no-encode-pipeline",
                "display update carried stream {w}x{h} but this session has no encode \
                 pipeline — ignored"
            ),
        }
    }
    fold_display_update(req, current_render, current_ui_scale, encode);
    push_display_to_source(source, *current_render, *current_ui_scale, metrics);
}

/// Push the live render size / UI scale onto a compositor generation and update the
/// metrics echo to match what the compositor took. `render == None` goes over the wire as
/// the compositor's `"0x0"` reset, not as the encode numbers. The echo resets to defaults
/// when the compositor did not take the properties, so `session_metrics` never reports a
/// value that is not on screen.
fn push_display_to_source(
    source: &AppSource,
    render: Option<(i32, i32)>,
    ui_scale: f64,
    metrics: &SessionMetrics,
) {
    if source.set_display_properties(render, ui_scale) {
        metrics.set_display(render, ui_scale);
    } else {
        metrics.set_display(None, 1.0);
    }
}

/// Bus poll cadence — also the responsiveness of stop, offer detection, and
/// inbound signaling dispatch.
const POLL: u64 = 100;

/// #408: RAII owner of the session's optional audio `gst::Pipeline`.
///
/// `gst::Pipeline` has no Drop-to-NULL (unlike `AppSource`): a READY audio pipeline that
/// is merely dropped LEAKS its `webrtcbin` + libnice agent + `GMainContext` thread + bound
/// UDP sockets forever. The guard is created at the destructure so every return path is
/// covered.
///
/// [`Self::finish`] is the explicit idempotent teardown, called by the ordered exit paths
/// at the exact point audio must go NULL relative to source/encode teardown; Drop is a
/// no-op afterwards and only fires for a path that forgot. `finished` is a `Cell` so
/// `finish()` takes `&self` (one owner at a time: a takeover moves it to its worker).
pub(crate) struct AudioPipelineGuard {
    pipeline: Option<gst::Pipeline>,
    finished: std::cell::Cell<bool>,
}

impl AudioPipelineGuard {
    pub(crate) fn new(pipeline: Option<gst::Pipeline>) -> Self {
        Self {
            pipeline,
            finished: std::cell::Cell::new(false),
        }
    }

    #[cfg(test)]
    pub(crate) fn as_ref(&self) -> Option<&gst::Pipeline> {
        self.pipeline.as_ref()
    }

    /// #304: the audio pipeline is set PLAYING on its own, so neither it nor the encode
    /// pipeline blocks the other's state transition.
    ///
    /// Never force the session's shared clock here (#351): the pipeline must run on the
    /// capture's own clock. Slaved to the SystemClock, the monitor's sample count drifts
    /// ahead of it (~80 ppm measured), audiobasesrc's skew slaving only corrects a capture
    /// that runs slow, and webrtcbin's internal `clocksync sync=true` then holds each
    /// buffer until its timestamp. After ~40 min that wait passes the 200 ms capture ring
    /// buffer and the capture drops ~200 ms of every ~270 ms. Nothing needs the shared
    /// clock: this PC is not lip-synced to video (#304).
    pub(crate) fn play(&self) {
        let Some(audio_pipe) = &self.pipeline else {
            return;
        };
        if let Err(e) = audio_pipe.set_state(gst::State::Playing) {
            tracing::warn!(
                token = "audio-pipeline-play-failed",
                "audio pipeline set PLAYING failed: {e:#} (audio disabled)"
            );
        } else {
            let clock = audio_pipe
                .clock()
                .map(|c| c.name().to_string())
                .unwrap_or_else(|| "none yet".into());
            tracing::info!("audio pipeline PLAYING (separate from encode, clock {clock})");
        }
    }

    /// The session is ending: report nothing more from this pipeline's bus (#588). The
    /// source's teardown stops the sound server under a capture that is still PLAYING
    /// (`teardown`'s "Audio ordering"), and `pulsesrc` answers that with an error.
    ///
    /// One-way: only NULL→READY clears a flushing bus, and this pipeline never makes
    /// that step again. Call it only on a path that ends the session.
    pub(crate) fn stop_reporting(&self) {
        if let Some(bus) = self.pipeline.as_ref().and_then(|p| p.bus()) {
            bus.set_flushing(true);
        }
    }

    /// Explicit NULL, idempotent: a second call (and the subsequent Drop) does nothing.
    pub(crate) fn finish(&self) {
        if self.finished.replace(true) {
            return;
        }
        if let Some(p) = &self.pipeline {
            let _ = p.set_state(gst::State::Null);
            tracing::info!(token = "audio-pipeline-stopped", "audio pipeline at NULL");
        }
    }
}

impl Drop for AudioPipelineGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

/// How many times one PC's transport may be replaced in [`REPLACEMENT_WINDOW`] (#535).
///
/// A replacement is one new page taking the session over: a person changing device does
/// it once, and cannot usefully do it more often than every ten seconds. Each one costs
/// the runner up to 2 s and resets this session's encoder to its launch bitrate, so a
/// client that loops answers (a displacement loop between two pages, or abuse) must not
/// be served past this.
const MAX_REPLACEMENTS_PER_WINDOW: usize = 6;
const REPLACEMENT_WINDOW: Duration = Duration::from_secs(60);

/// How long a takeover waits on its audio replacement (#613). Stopping the old capture
/// and starting the new one each wait on the sound server, and a frozen one holds each
/// for libpulse's 30 s reply timeout (90 s with the mic's `pulsesink`).
const AUDIO_REPLACE_BOUND: Duration = Duration::from_secs(2);

/// How often a failed fingerprint check is reported again (#641). Trace reads cover the last
/// 5 minutes by default, so a single event would drop out of sight while it still holds.
const FINGERPRINT_REPORT_EVERY: Duration = Duration::from_secs(60);

/// How many displaced peers each PC remembers. The relay leaks at most one frame per
/// displaced socket, so a short chain of takeovers is all there is to recognise.
const DISPLACED_REMEMBERED: usize = 4;

/// The sliding window behind [`MAX_REPLACEMENTS_PER_WINDOW`].
struct ReplacementBudget {
    limit: usize,
    recent: std::collections::VecDeque<Instant>,
    /// A refusal was logged and nothing has been admitted since.
    refusing: bool,
}

/// What [`ReplacementBudget::admit`] decided.
#[derive(Debug, PartialEq, Eq)]
enum Admission {
    Admitted,
    /// Over the limit; `first` on the first refusal since the last admission.
    Refused {
        first: bool,
    },
}

impl ReplacementBudget {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            recent: std::collections::VecDeque::new(),
            refusing: false,
        }
    }

    fn admit(&mut self, now: Instant) -> Admission {
        while self
            .recent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= REPLACEMENT_WINDOW)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= self.limit {
            let first = !std::mem::replace(&mut self.refusing, true);
            return Admission::Refused { first };
        }
        self.recent.push_back(now);
        self.refusing = false;
        Admission::Admitted
    }
}

/// How long a restart offer waits for its answer before the gate lets go.
pub(crate) const RESTART_ANSWER_BOUND: Duration = Duration::from_secs(15);

/// One PC's `restart_ice` exchange (#1774). Each new offer replaces `webrtcbin`'s local
/// description, so only one may wait for an answer at a time; further requests are
/// duplicates (`protocol/signaling.md` §Mid-session reconnection).
#[derive(Default)]
struct RestartGate {
    /// When the outstanding restart offer was asked of `webrtcbin`.
    outstanding: Option<Instant>,
    /// The newest offer to go out since: its SDP and `offer_seq` (G4). Never an older one
    /// than the answerable offer, or its answer would be refused (O3).
    sent: Option<(String, u64)>,
    /// A request joined it before it went out.
    queued: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum RestartAction {
    /// Ask `webrtcbin` for an offer.
    Offer,
    /// The offer being made serves it.
    Join,
    /// Send the waiting offer again, unchanged: the request may come over a socket that
    /// never got it, and `webrtcbin` is not touched.
    Resend(String, u64),
}

#[derive(Debug, PartialEq, Eq)]
enum RestartExpiry {
    Waiting,
    /// Unanswered and nobody asked again: the next request makes a new offer.
    GaveUp,
    /// Unanswered and asked again meanwhile: the one follow-up offer goes now.
    Reissue,
}

impl RestartGate {
    fn request(&mut self, now: Instant) -> RestartAction {
        if self.outstanding.is_none() {
            self.issued(now);
            return RestartAction::Offer;
        }
        match &self.sent {
            Some((sdp, seq)) => RestartAction::Resend(sdp.clone(), *seq),
            None => {
                self.queued = true;
                RestartAction::Join
            }
        }
    }

    /// An offer was asked of `webrtcbin` for this exchange.
    fn issued(&mut self, now: Instant) {
        *self = Self {
            outstanding: Some(now),
            ..Self::default()
        };
    }

    /// A new offer for the PC went out, the answerable one.
    fn offer_sent(&mut self, sdp: &str, seq: u64) {
        if self.outstanding.is_some() {
            self.sent = Some((sdp.to_string(), seq));
        }
    }

    /// An answer that can be to the outstanding offer was applied: the exchange is over.
    /// One that arrives before that offer went out answers an earlier one.
    fn answered(&mut self) {
        if self.outstanding.is_none() || self.sent.is_some() {
            *self = Self::default();
        }
    }

    fn expire(&mut self, now: Instant) -> RestartExpiry {
        match self.outstanding {
            Some(since) if now.duration_since(since) >= RESTART_ANSWER_BOUND => {
                let queued = self.queued;
                *self = Self::default();
                if queued {
                    RestartExpiry::Reissue
                } else {
                    RestartExpiry::GaveUp
                }
            }
            _ => RestartExpiry::Waiting,
        }
    }
}

/// What one PC's current transport has been told by its peer (#535).
///
/// Kept here, not read back from webrtcbin, which applies a description asynchronously: a
/// second answer half a millisecond behind the first would be read against a transport
/// that still looks unanswered, applied as a duplicate and lost.
#[derive(Default)]
struct Negotiation {
    /// The answer the transport was last handed.
    answer: Option<String>,
    /// The transport was asked for another offer since that answer.
    reoffered: bool,
    restart: RestartGate,
    /// `offer_seq` of the newest offer that left for the peer.
    left: u64,
    /// The current transport's first offer has left for the peer (G2).
    first_left: bool,
    /// The `ice` messages the current transport has sent, each once, oldest first.
    sent_ice: Vec<IceCandidate>,
}

/// How many of a transport's `ice` messages are kept to send again: what the control plane
/// keeps for a session with no client socket (`relayBufMax`), so a longer repeat could not
/// all reach a client that attaches later.
const SENT_ICE_REMEMBERED: usize = 256;

impl Negotiation {
    fn who(&self, answer: &str, dtls_started: bool) -> pipeline::AnswerFrom {
        pipeline::answer_from(self.answer.as_deref(), answer, dtls_started, self.reoffered)
    }

    /// `answer` was handed to the transport. One that names no peer is not what the next
    /// answer is read against: the transport has negotiated with nobody through it.
    fn applied(&mut self, answer: String) {
        if pipeline::names_a_peer(&answer) {
            self.reoffered = false;
            self.answer = Some(answer);
        }
    }

    /// `sdp`, numbered `seq`, is leaving for the peer. A resend, no newer than the last to
    /// leave, is not the offer an outstanding restart waits for.
    ///
    /// Returns the `ice` messages to send again behind it (#1839): the peer it reaches may
    /// never have had them. None behind the transport's first offer, whose candidates are
    /// still to come: the record starts there, so an `ice` its predecessor had still queued
    /// is not kept (a transport's candidates queue behind its first offer, G2).
    fn offer_left(&mut self, sdp: &str, seq: u64) -> &[IceCandidate] {
        if !std::mem::replace(&mut self.first_left, true) {
            self.sent_ice.clear();
        }
        if seq > self.left {
            self.left = seq;
            self.restart.offer_sent(sdp, seq);
        }
        &self.sent_ice
    }

    /// An `ice` message of the current transport is leaving for the peer. One sent again
    /// passes here too and must not be kept twice.
    // shortcut: an `ice` message does not name its transport, so one its predecessor made
    // that leaves after the transport's first offer is kept as its own; tag it if that matters.
    fn ice_left(&mut self, candidate: &IceCandidate) {
        if self.sent_ice.len() < SENT_ICE_REMEMBERED && !self.sent_ice.contains(candidate) {
            self.sent_ice.push(candidate.clone());
        }
    }

    /// The transport is being replaced. Returns the ICE ufrag of the peer it leaves.
    fn replaced(&mut self) -> Option<String> {
        self.reoffered = false;
        self.restart = RestartGate::default();
        self.first_left = false;
        self.sent_ice.clear();
        let gone = self.answer.take()?;
        pipeline::ice_ufrag(&gone).map(str::to_string)
    }
}

/// Minimum interval between `webrtcbin` `get-stats` reads on the runner's ~100 ms loop
/// (#1781 S2 / Seat A F4): at most 1 Hz per session.
const VIDEO_STATS_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Tracks a timed-out `get-stats` read that may still be queued on `webrtcbin` (#1781 R6
/// S5 / N3): while `is_in_flight()` is true, no new `get-stats` is started.
enum InFlightStats {
    /// Backed by the interrupted `gst::Promise`: `webrtcbin` holds a ref while the task is
    /// still queued, so `!promise.is_writable()` (`refcount > 1`) means still in flight.
    Promise(gst::Promise),
    #[cfg(test)]
    Flag(Arc<AtomicBool>),
}

impl InFlightStats {
    fn is_in_flight(&self) -> bool {
        match self {
            Self::Promise(p) => pipeline::promise_still_in_flight(p),
            #[cfg(test)]
            Self::Flag(f) => f.load(Ordering::Acquire),
        }
    }
}

/// Outcome of a single `VideoStatsCache` refresh.
enum StatsReadOutcome {
    Completed(Option<VideoStatsReading>),
    TimedOut(InFlightStats),
}

/// Per-transport 1 Hz cache for video `get-stats` readings and the once-per-transport
/// `configured_rtcp_interval` lookup (#1781 S2 / Seat A F4 / R6 S5 / N3).
#[derive(Default)]
struct VideoStatsCache {
    transport_id: Option<u64>,
    configured_rtcp_interval: Option<Duration>,
    last_read_at: Option<Instant>,
    last_stats: Option<VideoStatsReading>,
    in_flight: Option<InFlightStats>,
}

impl VideoStatsCache {
    /// Return the cached reading when less than [`VIDEO_STATS_MIN_INTERVAL`] has elapsed
    /// since the last read finished for `transport_id`, skip starting a new `get-stats`
    /// while a prior timed-out read is still in flight on `webrtcbin`, and otherwise refresh
    /// via `read_stats`, reading `configured_rtcp_interval` at most once per transport.
    ///
    /// Stamps `last_read_at` AFTER the read completes or times out (`now_after()`) and tags
    /// any returned snapshot with `read_started_at = Some(now)` so pre-edge reads cannot
    /// satisfy `need_fresh_rr`.
    fn read_or_cached(
        &mut self,
        transport_id: u64,
        now: Instant,
        now_after: impl FnOnce() -> Instant,
        read_interval: impl FnOnce() -> Duration,
        read_stats: impl FnOnce(Duration) -> StatsReadOutcome,
    ) -> Option<VideoStatsReading> {
        if self.transport_id != Some(transport_id) {
            self.transport_id = Some(transport_id);
            self.configured_rtcp_interval = None;
            self.last_read_at = None;
            self.last_stats = None;
            self.in_flight = None;
        }
        if let Some(ref pending) = self.in_flight {
            if pending.is_in_flight() {
                return None;
            }
            self.in_flight = None;
        }
        if let Some(prev_at) = self.last_read_at {
            if now.saturating_duration_since(prev_at) < VIDEO_STATS_MIN_INTERVAL {
                return self.last_stats.clone();
            }
        }
        let configured = *self
            .configured_rtcp_interval
            .get_or_insert_with(read_interval);
        let outcome = read_stats(configured);
        self.last_read_at = Some(now_after());
        match outcome {
            StatsReadOutcome::Completed(mut reading) => {
                if let Some(ref mut r) = reading {
                    r.read_started_at = Some(now);
                }
                self.last_stats = reading.clone();
                reading
            }
            StatsReadOutcome::TimedOut(pending) => {
                self.last_stats = None;
                if pending.is_in_flight() {
                    self.in_flight = Some(pending);
                }
                None
            }
        }
    }
}

/// The session's WebRTC transports: the WebRTC implementation of the transport slot
/// (`pipeline::Transport`). Each is replaced, under the running encoder, when a peer
/// other than the one it negotiated with answers on it (#535).
pub(crate) struct SessionTransports {
    slot: Arc<pipeline::WebRtcSlot>,
    pub(crate) video: pipeline::VideoTransport,
    video_stats_cache: VideoStatsCache,
    audio_id: Option<u64>,
    pub(crate) audio_webrtc: Option<gst::Element>,
    /// The audio transport [`Self::take_from_webrtc`] muted. An id, so its replacement is
    /// not muted.
    muted_audio: Option<u64>,
    pub(crate) audio_pipeline: AudioPipelineGuard,
    /// Per PC: the transport this session's viewer answered. An adoption clears it, and may
    /// leave the previous viewer's transport in place until the new viewer answers.
    answered: [Option<u64>; 2],
    /// Per PC: the transport the last tick read as failing the fingerprint check.
    fingerprint_failing: [Option<u64>; 2],
    /// Per PC: the transport last reported by [`Self::fingerprint_reports`], and when.
    fingerprint_reported: [Option<(u64, Instant)>; 2],
    /// Per PC (video, audio): replaced, and that offer not answered yet.
    unanswered: [bool; 2],
    /// Per PC: the ICE ufrags of the peers whose transport was retired, newest last.
    displaced: [Vec<String>; 2],
    negotiation: [Negotiation; 2],
    budget: [ReplacementBudget; 2],
    /// The session's WebTransport client, beside its WebRTC fallback (amendment 54).
    webtransport: Option<crate::webtransport::Tap>,
    /// Where an adoption attaches a WebTransport sender (amendment 106 (d)): the encoded
    /// video, and the PyroWave feed of an encode chain built for a grant.
    wt_source: Option<(gst::Pad, Option<pipeline::pyrowave_branch::Feed>)>,
    /// The session's media owner, the grace and the idle clock (#1781).
    pub(crate) ownership: Arc<Ownership>,
    session_id: String,
}

impl pipeline::Transport for SessionTransports {
    fn attach(mut session: pipeline::EncodedSession) -> anyhow::Result<Self> {
        let wt_source = (session.video.clone(), session.pyrowave_feed.clone());
        let ownership = session.ownership.clone();
        let session_id = session.session_id.clone();
        let webtransport = crate::webtransport::registry()
            .filter(|_| session.cfg.webtransport)
            .and_then(|registry| {
                let feed = session.pyrowave_feed.take();
                crate::webtransport::Tap::attach(
                    &registry,
                    &session.video,
                    &session.encoder,
                    &session.session_id,
                    crate::webtransport::Input::devices(
                        session.devices.clone(),
                        session.input_state.clone(),
                        session.cfg.stream.width,
                        session.cfg.stream.height,
                    ),
                    crate::webtransport::Tap::plan(&session.cfg),
                    session
                        .cfg
                        .pyrowave
                        .map(|grant| (&session.cfg, grant, feed)),
                    pipeline::feedback_abr(
                        &session.encoder,
                        &session.cfg,
                        session.metrics.clone(),
                        session.trace_tx.clone(),
                        session.session_id.clone(),
                        Some(session.lever.clone()),
                    ),
                    ownership.clone(),
                )
            });
        let slot = pipeline::WebRtcSlot::new(session)?;
        if let Some(tap) = &webtransport {
            slot.bind_metrics(tap.media());
            slot.share_input(Some(tap.media().clone()));
            slot.tap_audio_for_stream(Some(tap.audio()));
        }
        // Audio first: `attach_video` takes the encode pipeline to READY.
        let (audio, audio_pipeline) = slot.build_audio()?;
        let (audio_id, audio_webrtc) = match audio {
            Some(a) => (Some(a.id), Some(a.webrtc)),
            None => (None, None),
        };
        let video = slot.attach_video(false, None)?;
        let mut transports = Self::new(
            slot,
            video,
            audio_id,
            audio_webrtc,
            audio_pipeline,
            ownership,
        );
        transports.webtransport = webtransport;
        transports.wt_source = Some(wt_source);
        transports.session_id = session_id;
        Ok(transports)
    }

    fn release(&self) {
        self.video.release();
        if let Some(tap) = &self.webtransport {
            tap.release();
        }
        if let Some(audio) = &self.audio_webrtc {
            let _ = audio.set_state(gst::State::Null);
        }
    }
}

impl SessionTransports {
    fn new(
        slot: pipeline::WebRtcSlot,
        video: pipeline::VideoTransport,
        audio_id: Option<u64>,
        audio_webrtc: Option<gst::Element>,
        audio_pipeline: Option<gst::Pipeline>,
        ownership: Arc<Ownership>,
    ) -> Self {
        {
            let mut own = ownership.lock();
            own.set_video_transport(video.id);
            own.set_audio_transport(audio_id);
        }
        Self {
            slot: Arc::new(slot),
            video,
            video_stats_cache: VideoStatsCache::default(),
            audio_id,
            audio_webrtc,
            muted_audio: None,
            answered: [None; 2],
            fingerprint_failing: [None; 2],
            fingerprint_reported: [None; 2],
            // #408: owned by a Drop-to-NULL guard from the moment the pipeline exists.
            audio_pipeline: AudioPipelineGuard::new(audio_pipeline),
            unanswered: [false; 2],
            displaced: [Vec::new(), Vec::new()],
            negotiation: Default::default(),
            budget: [
                ReplacementBudget::new(MAX_REPLACEMENTS_PER_WINDOW),
                ReplacementBudget::new(MAX_REPLACEMENTS_PER_WINDOW),
            ],
            webtransport: None,
            wt_source: None,
            ownership,
            session_id: String::new(),
        }
    }

    /// Amendment 106 (d): the runtime moves to the adopting session's transport. A sender an
    /// earlier session left is released; a WebTransport session gets one on the live encode
    /// chain, registered under the id its client presents (#1197). Neither the encoder nor
    /// the WebRTC tail is touched. A session this agent cannot serve WebTransport now gets
    /// no sender, and its client falls back (amendment 54).
    /// `Err` (step `transport`) for a wanted PyroWave grant this encode chain cannot serve, and
    /// for a sender the listener could take that did not attach (the adoption was given up).
    pub(crate) fn retransport(&mut self, to: Option<&WtAdopt>) -> Result<(), RestreamFailure> {
        if let Some(old) = self.webtransport.take() {
            self.slot.share_input(None);
            self.slot.tap_audio_for_stream(None);
            drop(old);
        }
        // Outside the `if`: a rebuilt runtime arrives with no sender and the old one's flag.
        // The old tap must be gone before `attach_webtransport` below: its `end()` clears the
        // flag (`Media::leave_pyrowave`), which a new tap's PyroWave client must never lose.
        self.slot.clear_pyrowave();
        let (Some(to), Some((video, feed))) = (to, &self.wt_source) else {
            return Ok(());
        };
        if to.pyrowave.is_some_and(|g| g.wanted) {
            match feed {
                None => {
                    return Err(RestreamFailure::new(
                        "transport",
                        "feed-missing: this encode chain has no PyroWave feed",
                    ))
                }
                Some(f) if f.size().is_none() => {
                    return Err(RestreamFailure::new(
                        "transport",
                        "config-unproducible: the PyroWave feed states no size",
                    ))
                }
                Some(_) => {}
            }
        }
        let pyrowave = to.pyrowave.map(|grant| (grant, feed.clone()));
        let tap = self
            .slot
            .attach_webtransport(video, &to.session_id, pyrowave)
            .map_err(|e| RestreamFailure::new("transport", format!("{e:#}")))?;
        if tap.is_none() && crate::webtransport::registry().is_some() {
            return Err(RestreamFailure::new(
                "transport",
                "the sender did not attach: the adoption is no longer in flight",
            ));
        }
        if let Some(tap) = &tap {
            // Later audio pipelines are tapped as they are built (`build_audio`).
            if let Some(opus) = self
                .audio_pipeline
                .pipeline
                .as_ref()
                .and_then(|p| p.by_name(pipeline::audio_branch::OPUS_ENC_NAME))
            {
                tap.audio().tap(&opus);
            }
        }
        self.webtransport = tap;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn webtransport_media(&self) -> Option<Arc<crate::webtransport::Media>> {
        self.webtransport.as_ref().map(|tap| tap.media().clone())
    }

    /// Is `pc`'s transport one built for a peer that took the session over, not the one
    /// the session launched on?
    pub(crate) fn is_replacement(&self, pc: PcId) -> bool {
        !self.displaced[pc as usize].is_empty()
    }

    #[cfg(test)]
    pub(crate) fn set_replacement_limit(&mut self, limit: usize) {
        for budget in &mut self.budget {
            budget.limit = limit;
        }
    }

    /// The window clearing, without the wait.
    #[cfg(test)]
    pub(crate) fn forget_replacements(&mut self) {
        for budget in &mut self.budget {
            budget.recent.clear();
        }
    }

    /// A restart offer unanswered past [`RESTART_ANSWER_BOUND`] lets go of its PC, and makes
    /// the one follow-up offer when a request joined it.
    pub(crate) fn expire_restarts(
        &mut self,
        now: Instant,
        out_tx: &pipeline::OutTx,
        srd_fail_tx: Option<&pipeline::SrdFailTx>,
        srd_ok_tx: Option<&pipeline::SrdOkTx>,
    ) {
        for pc in [PcId::Video, PcId::Audio] {
            let bound = RESTART_ANSWER_BOUND.as_secs();
            match self.negotiation[pc as usize].restart.expire(now) {
                RestartExpiry::Waiting => {}
                RestartExpiry::GaveUp => tracing::warn!(
                    token = "signaling-restart-unanswered",
                    "{pc} PC: the ICE-restart offer went unanswered for {bound} s; the next \
                     restart_ice makes a new offer"
                ),
                RestartExpiry::Reissue => {
                    tracing::warn!(
                        token = "signaling-restart-reissued",
                        "{pc} PC: the ICE-restart offer went unanswered for {bound} s and the \
                         peer asked again; offering once more"
                    );
                    self.restart_again(pc, out_tx, srd_fail_tx, srd_ok_tx);
                }
            }
        }
    }

    fn restart_again(
        &mut self,
        pc: PcId,
        out_tx: &pipeline::OutTx,
        srd_fail_tx: Option<&pipeline::SrdFailTx>,
        srd_ok_tx: Option<&pipeline::SrdOkTx>,
    ) {
        let restart = SignalMsg::RestartIce { pc: Some(pc) };
        if let Err(e) = self.inbound(restart, out_tx, srd_fail_tx, srd_ok_tx) {
            tracing::warn!(
                token = "signaling-restart-reissue-failed",
                "{pc} PC: re-offer failed: {e:#}"
            );
        }
    }

    /// The next `restart_ice` on each PC makes an offer: the viewer it is for is new.
    pub(crate) fn forget_restarts(&mut self) {
        for negotiation in &mut self.negotiation {
            negotiation.restart = RestartGate::default();
        }
    }

    /// The peer is gone: a request that joined its offer may be the next page's, so it is
    /// served now; nothing else waits on that offer.
    pub(crate) fn release_restarts(
        &mut self,
        out_tx: &pipeline::OutTx,
        srd_fail_tx: Option<&pipeline::SrdFailTx>,
        srd_ok_tx: Option<&pipeline::SrdOkTx>,
    ) {
        for pc in [PcId::Video, PcId::Audio] {
            let queued = std::mem::take(&mut self.negotiation[pc as usize].restart).queued;
            if queued {
                self.restart_again(pc, out_tx, srd_fail_tx, srd_ok_tx);
            }
        }
    }

    /// The outbound pump's step for `msg`. False for an offer that is not the answerable
    /// one any more (its transport was retired, or a newer offer was made since): its
    /// answer would be refused (O3), so it does not leave (O2).
    ///
    /// An offer that is not its transport's first is followed by that transport's `ice`
    /// messages again (`protocol/signaling.md` §Mid-session reconnection).
    pub(crate) fn offer_leaves(&mut self, msg: &SignalMsg) -> bool {
        let SignalMsg::Offer { sdp, pc, offer_seq } = msg else {
            if let SignalMsg::Ice { candidate, pc } = msg {
                self.negotiation[pc.unwrap_or_default() as usize].ice_left(candidate);
            }
            return true;
        };
        let pc = pc.unwrap_or_default();
        let ans = self.ownership.lock().answerable(pc);
        match offer_seq {
            Some(seq) if ans == Some(*seq) => {
                // On the queue this offer is leaving from, so behind it. Every resend (G5)
                // costs these too: only the control plane's duplicate filter bounds that.
                let again = self.negotiation[pc as usize].offer_left(sdp, *seq);
                if !again.is_empty() {
                    tracing::info!(
                        token = "signaling-candidates-repeated",
                        "{pc} PC: offer {seq} is followed by {} `ice` messages sent before",
                        again.len()
                    );
                }
                for candidate in again {
                    let _ = self.slot.out_tx.send(SignalMsg::Ice {
                        candidate: candidate.clone(),
                        pc: Some(pc),
                    });
                }
                true
            }
            _ => {
                tracing::info!(
                    token = "signaling-offer-superseded",
                    "{pc} PC: dropped offer {offer_seq:?}; the answerable offer is {ans:?}"
                );
                false
            }
        }
    }

    fn webrtc(&self, pc: PcId) -> Option<&gst::Element> {
        match pc {
            PcId::Video => Some(&self.video.webrtc),
            PcId::Audio => self.audio_webrtc.as_ref(),
        }
    }

    /// Is the session sending media to `pc`'s transport: its peer is connected, and no
    /// WebTransport client took the session from it?
    fn sending_to(&self, pc: PcId) -> bool {
        let routed = match pc {
            PcId::Video => self.video.sending(),
            PcId::Audio => self.audio_id != self.muted_audio,
        };
        routed && self.webrtc(pc).is_some_and(established)
    }

    /// The `webrtc.remote_description_failed` payloads due at `now`: one per PC whose peer
    /// failed the DTLS fingerprint check (#641), and again every
    /// [`FINGERPRINT_REPORT_EVERY`], only while the session sends that peer media. They
    /// leave the host, so they must never carry a fingerprint, ICE credential or address.
    pub(crate) fn fingerprint_reports(&mut self, now: Instant) -> Vec<serde_json::Value> {
        let mut due = Vec::new();
        for (pc, id) in [
            (PcId::Video, Some(self.video.id)),
            (PcId::Audio, self.audio_id),
        ] {
            let i = pc as usize;
            let Some(id) = id else { continue };
            // A report goes only to the session whose viewer answered this transport.
            let failing = self.answered[i] == Some(id)
                && self.sending_to(pc)
                && self.webrtc(pc).and_then(pipeline::holds_inbound) == Some(true);
            // Two ticks in a row: an ICE change already queued can publish `connected` just
            // before webrtcbin makes the check and lets an honest peer's media in.
            let before = std::mem::replace(&mut self.fingerprint_failing[i], failing.then_some(id));
            let recent = self.fingerprint_reported[i].is_some_and(|(of, at)| {
                of == id && now.duration_since(at) < FINGERPRINT_REPORT_EVERY
            });
            if !failing || before != Some(id) || recent {
                continue;
            }
            self.fingerprint_reported[i] = Some((id, now));
            due.push(serde_json::json!({
                "pc": pc.to_string(),
                "reason": "the certificate the client used in DTLS could not be matched to \
                           its answer's a=fingerprint, as the host reads it",
                "kind": "fingerprint_mismatch",
                "benign": false,
            }));
        }
        due
    }

    /// Video transport reading gathered outside the `Ownership` lock: ICE/PC state, whether
    /// video was kept, sending state, and a rate-limited (≤ 1 Hz) bounded `get-stats` read
    /// for peer RR evidence and selected candidate pair (#1781 S2 / Seat A F4).
    fn video_reading(&mut self, now: Instant) -> VideoReading {
        let webrtc = &self.video.webrtc;
        let ice =
            webrtc.property::<gstreamer_webrtc::WebRTCICEConnectionState>("ice-connection-state");
        let connected = established(webrtc);
        let video_kept = !pipeline::committed_refuses_video(webrtc);
        let sending = self.video.sending();
        let real_start = Instant::now();
        let stats = self.video_stats_cache.read_or_cached(
            self.video.id,
            now,
            || now + real_start.elapsed(),
            || pipeline::configured_rtcp_interval(webrtc),
            |configured| match pipeline::read_video_stats_checked(webrtc, configured) {
                pipeline::VideoStatsRead::Completed(r) => StatsReadOutcome::Completed(r),
                pipeline::VideoStatsRead::TimedOut(p) => {
                    StatsReadOutcome::TimedOut(InFlightStats::Promise(p))
                }
            },
        );
        VideoReading {
            ice,
            connected,
            video_kept,
            sending,
            stats,
        }
    }

    /// Audio transport reading: ICE and DTLS up (unchanged).
    fn audio_reading(&self) -> (gstreamer_webrtc::WebRTCICEConnectionState, bool) {
        let Some(webrtc) = self.webrtc(PcId::Audio) else {
            return (gstreamer_webrtc::WebRTCICEConnectionState::New, false);
        };
        let ice =
            webrtc.property::<gstreamer_webrtc::WebRTCICEConnectionState>("ice-connection-state");
        let routed = established(webrtc) && ice_is_connected(ice);
        (ice, routed)
    }

    /// Both PCs' transport readings. Never taken under the owner lock: webrtcbin may run
    /// [`Self::on_confirmed`] holding its own lock, which a property read or `get-stats`
    /// promise takes (deadlock — lock order is `webrtcbin` → `Ownership`).
    pub(crate) fn readings(
        &mut self,
        now: Instant,
    ) -> (
        VideoReading,
        (gstreamer_webrtc::WebRTCICEConnectionState, bool),
    ) {
        (self.video_reading(now), self.audio_reading())
    }

    /// Reconcile each transport's polled reading against the owner (#1781): logs ICE
    /// failures once per failure and lost video RR evidence once per episode; video failure
    /// or lost RR evidence starts or keeps the held idle deadline (when the idle window is
    /// non-zero), and a connection the host counts as routed (fresh peer RR evidence for
    /// class (a), or a never-failed class (b) transport with readable stats) ends it. Only
    /// the current video transport's owner records anything. The transport stays.
    pub(crate) fn note_failed_transports(
        &mut self,
        own: &mut Owned,
        readings: &(
            VideoReading,
            (gstreamer_webrtc::WebRTCICEConnectionState, bool),
        ),
        now: Instant,
    ) {
        self.note_video(own, &readings.0, now);
        self.note_audio(own, readings.1 .0, readings.1 .1);
    }

    fn warn_ice_failed(pc: PcId) {
        tracing::warn!(
            token = "transport-ice-failed",
            "{pc} PC: the transport's ICE failed"
        );
    }

    fn note_video(&mut self, own: &mut Owned, reading: &VideoReading, now: Instant) {
        let outcome = own.observe_video_poll(self.video.id, reading, now);
        if outcome.log_ice_failed {
            Self::warn_ice_failed(PcId::Video);
        }
        if outcome.log_media_evidence_lost {
            let (local, remote) = reading
                .stats
                .as_ref()
                .and_then(|s| s.selected_pair.as_ref())
                .map_or(("none", "none"), |p| (p.local.as_str(), p.remote.as_str()));
            tracing::warn!(
                token = "transport-video-evidence-lost",
                local = local,
                remote = remote,
                "{} PC: peer RTCP receiver reports stopped while ICE stayed connected \
                 (local={local}, remote={remote})",
                PcId::Video
            );
        }
    }

    fn note_audio(
        &mut self,
        own: &mut Owned,
        ice: gstreamer_webrtc::WebRTCICEConnectionState,
        routed: bool,
    ) {
        let Some(id) = self.audio_id else {
            return;
        };
        if own.observe_audio_poll(id, ice, routed) {
            Self::warn_ice_failed(PcId::Audio);
        }
    }

    /// A takeover retires the current video transport, its last reading first and under one
    /// lock: an ICE failure since the last tick counts against the transport it happened on
    /// (`protocol/signaling-transport-failed.md` H8, D2). Not for an adoption's restream or
    /// rebuild: the viewer it would speak of has left, and `adopted` clears the failure.
    fn retire_video(&mut self) {
        let now = Instant::now();
        // Before the lock: the lock order is `webrtcbin` → `Ownership` (`Self::readings`).
        let reading = self.video_reading(now);
        let ownership = self.ownership.clone();
        let mut own = ownership.lock();
        self.note_video(&mut own, &reading, now);
        own.retire_video_transport(self.video.id);
    }

    /// The runner's failure note, now.
    #[cfg(test)]
    pub(crate) fn note_failures(&mut self) {
        let now = Instant::now();
        let (ownership, readings) = (self.ownership.clone(), self.readings(now));
        self.note_failed_transports(&mut ownership.lock(), &readings, now);
    }

    /// Run one runner reap tick against `readings` at `now` (identical to the main loop's
    /// reap block), returning `Some(reason)` when the session is reaped.
    #[cfg(test)]
    pub(crate) fn apply_reap_tick(
        &mut self,
        readings: &(
            VideoReading,
            (gstreamer_webrtc::WebRTCICEConnectionState, bool),
        ),
        now: Instant,
        running_for: Duration,
        window: Duration,
    ) -> Option<&'static str> {
        let ownership = self.ownership.clone();
        let mut own = ownership.lock();
        own.set_idle_enabled(!window.is_zero());
        self.note_failed_transports(&mut own, readings, now);
        let link = own.link(
            self.video.id,
            client_link(readings.0.ice, own.ever_connected),
        );
        own.fold(link, now);
        let unhealthy_for = own.lost_since.map(|u| now.saturating_duration_since(u));
        let reason = idle_reap_reason(
            window,
            running_for,
            own.ever_connected,
            unhealthy_for,
            false,
            own.deadline.is_some(),
        )?;
        let age = own
            .deadline
            .map(|d| now.saturating_duration_since(d))
            .or(unhealthy_for)
            .unwrap_or(running_for);
        own.fire_idle_reap(age, "idle_timeout", reason);
        Some(reason)
    }

    /// When the held idle deadline started, while it holds.
    #[cfg(test)]
    pub(crate) fn failure_since(&self) -> Option<Instant> {
        self.ownership.lock().deadline
    }

    #[cfg(test)]
    pub(crate) fn owner(&self) -> Owner {
        self.ownership.lock().owner
    }

    /// The current video transport's peer holds the session, outside a grace: its data
    /// channel ending is the session's peer leaving.
    pub(crate) fn video_peer_holds(&self) -> bool {
        let own = self.ownership.lock();
        own.owner == Owner::WebRtc(self.video.id) && own.grace.is_none()
    }

    /// A runtime was adopted (amendment 39): the previous viewer owns nothing, its transports
    /// record nothing for the new session, and a failure-held deadline ends.
    pub(crate) fn adopted(&mut self) {
        self.ownership.lock().adopted();
        self.answered = [None; 2];
        self.fingerprint_reported = [None; 2];
    }

    /// Apply one inbound signaling message as the offerer. An answer from a new peer
    /// replaces that PC's transport instead, and the new transport offers: `Ok(Some(pc))`.
    /// `Err` only when the video transport could not be replaced, which leaves the
    /// session nothing to stream on.
    /// Amendment 59: make `to` the launch point of the live video transport, without
    /// replacing it (a rebuild's transports are new already).
    pub(crate) fn move_launch_point(
        &self,
        to: &super::StreamParams,
    ) -> Result<(), (&'static str, anyhow::Error)> {
        self.slot.move_launch_point(to)
    }

    /// A rebuild's new transports take over the old ones' displaced peers, replacement
    /// budget and negotiation: a late answer or ICE from the old viewer is then stale,
    /// never applied to the new `webrtcbin`.
    pub(crate) fn inherit(&mut self, old: &mut SessionTransports) {
        for i in [PcId::Video as usize, PcId::Audio as usize] {
            if let Some(gone) = old.negotiation[i].replaced() {
                old.displaced[i].push(gone);
            }
            let displaced = &mut old.displaced[i];
            while displaced.len() > DISPLACED_REMEMBERED {
                displaced.remove(0);
            }
            self.displaced[i] = std::mem::take(displaced);
            self.budget[i] = std::mem::replace(
                &mut old.budget[i],
                ReplacementBudget::new(MAX_REPLACEMENTS_PER_WINDOW),
            );
        }
        self.unanswered = [true, self.audio_webrtc.is_some()];
    }

    /// Amendment 59 (a)–(b) on an adopted runtime: the video PC gets a new transport
    /// starting from `to`, recorded as a replacement so a late answer from the old viewer
    /// is told apart. On `Err`, the step that failed.
    pub(crate) fn restream(
        &mut self,
        to: &super::StreamParams,
    ) -> Result<(), (&'static str, anyhow::Error)> {
        let i = PcId::Video as usize;
        if let Some(gone) = self.negotiation[i].replaced() {
            let displaced = &mut self.displaced[i];
            displaced.push(gone);
            if displaced.len() > DISPLACED_REMEMBERED {
                displaced.remove(0);
            }
        }
        if let Some(tap) = &self.webtransport {
            tap.media().webrtc_retired(self.video.id);
        }
        self.ownership.lock().retire_video_transport(self.video.id);
        self.slot.restream(&mut self.video, to)?;
        self.ownership.lock().set_video_transport(self.video.id);
        self.unanswered[i] = true;
        Ok(())
    }

    pub(crate) fn inbound(
        &mut self,
        msg: SignalMsg,
        out_tx: &pipeline::OutTx,
        srd_fail_tx: Option<&pipeline::SrdFailTx>,
        srd_ok_tx: Option<&pipeline::SrdOkTx>,
    ) -> anyhow::Result<Option<PcId>> {
        self.inbound_from(
            msg,
            None,
            &Connection::new(),
            out_tx,
            srd_fail_tx,
            srd_ok_tx,
        )
    }

    /// [`Self::inbound`] for a relayed message: `attachment_id` is its envelope's, and
    /// `connection` the control-plane connection that carried it (amendment 111 H1).
    pub(crate) fn inbound_from(
        &mut self,
        mut msg: SignalMsg,
        attachment_id: Option<&str>,
        connection: &Connection,
        out_tx: &pipeline::OutTx,
        srd_fail_tx: Option<&pipeline::SrdFailTx>,
        srd_ok_tx: Option<&pipeline::SrdOkTx>,
    ) -> anyhow::Result<Option<PcId>> {
        let pc = match &msg {
            SignalMsg::Answer { pc, .. }
            | SignalMsg::Ice { pc, .. }
            | SignalMsg::RestartIce { pc } => pc.unwrap_or_default(),
            _ => PcId::Video,
        };
        let i = pc as usize;
        // O3, ahead of everything an answer can change: this one is not a new peer, spends
        // none of amendment 27's bound and does not end a restart exchange (G6).
        // One that names no offer is read as before amendment 111 (O5).
        if let SignalMsg::Answer {
            offer_seq: Some(seq),
            ..
        } = &msg
        {
            let ans = self.ownership.lock().answerable(pc);
            if ans != Some(*seq) {
                tracing::info!(
                    token = "signaling-answer-names-another-offer",
                    "{pc} PC: dropped an answer to offer_seq {seq}; the answerable offer is \
                     {ans:?}"
                );
                return Ok(None);
            }
        }
        let target = match pc {
            PcId::Video => Some(&self.video.webrtc),
            PcId::Audio => self.audio_webrtc.as_ref(),
        };
        let negotiation = &self.negotiation[i];
        let verdict =
            server::classify_inbound(&msg, &mut self.unanswered[i], &self.displaced[i], |sdp| {
                negotiation.who(sdp, target.is_some_and(pipeline::dtls_started))
            });
        // Replacements and re-offers share one budget: both are a client making the host
        // do work with an answer.
        let over_budget = |budget: &mut ReplacementBudget| match budget.admit(Instant::now()) {
            Admission::Admitted => false,
            Admission::Refused { first } => {
                if first {
                    tracing::warn!(
                        token = "transport-replace-rate-limited",
                        "{pc} PC: {MAX_REPLACEMENTS_PER_WINDOW} transport replacements or \
                         re-offers in {} s — an answer that asks for another is ignored \
                         until the window clears. The peer already connected keeps the \
                         stream; the newer one gets no offer, only a takeover_rate_limited \
                         error",
                        REPLACEMENT_WINDOW.as_secs()
                    );
                }
                true
            }
        };
        match verdict {
            server::Inbound::Stale => {
                if matches!(msg, SignalMsg::Answer { .. }) {
                    tracing::info!(
                        token = "signaling-answer-from-displaced-peer",
                        "{pc} PC: dropped an answer from a peer whose transport was replaced"
                    );
                }
                return Ok(None);
            }
            server::Inbound::Refused => {
                tracing::warn!(
                    token = "signaling-answer-names-no-peer",
                    "{pc} PC: dropped an answer with no ICE ufrag or no DTLS fingerprint; \
                     the transport already has a peer and keeps it"
                );
                return Ok(None);
            }
            server::Inbound::NewPeer(pc) => {
                // With a WebTransport side the session's takeover bound is asked first, so a
                // refusal there spends none of this PC's budget.
                let video = self.video.id;
                let budget = &mut self.budget[i];
                let admitted = match (self.webtransport.as_ref().map(|tap| tap.media()), pc) {
                    (Some(media), PcId::Video) => {
                        media.webrtc_replace(video, || !over_budget(budget))
                    }
                    (Some(media), PcId::Audio) => {
                        !media.webrtc_refuses(video) && !over_budget(budget)
                    }
                    (None, _) => !over_budget(budget),
                };
                // Not applied either: it would rebind the current peer's transport.
                if !admitted {
                    self.negotiation[i].restart.answered();
                    // To this answer's sender only; the streaming peer's late answers
                    // classify `ThisPeer` (same ufrag) and are told nothing (amendment 42).
                    let _ = out_tx.send(SignalMsg::takeover_error(
                        signaling::TAKEOVER_RATE_LIMITED,
                        pc,
                        "too many takeovers of this session in the last minute; try again shortly",
                    ));
                    return Ok(None);
                }
                tracing::info!(
                    token = "transport-replaced",
                    "{pc} PC: the answer is from a peer this transport has not negotiated \
                     with — replacing the transport"
                );
                // Its last reading first, so a failure since the last tick is not lost with it
                // (video: `retire_video`).
                if pc == PcId::Audio {
                    let (ice, routed) = self.audio_reading();
                    let ownership = self.ownership.clone();
                    self.note_audio(&mut ownership.lock(), ice, routed);
                }
                if let Some(gone) = self.negotiation[i].replaced() {
                    let displaced = &mut self.displaced[i];
                    displaced.push(gone);
                    if displaced.len() > DISPLACED_REMEMBERED {
                        displaced.remove(0);
                    }
                }
                match pc {
                    PcId::Video => {
                        self.retire_video();
                        self.slot.replace_video(&mut self.video)?;
                        self.ownership.lock().set_video_transport(self.video.id);
                    }
                    PcId::Audio => {
                        self.ownership.lock().set_audio_transport(None);
                        let old = std::mem::replace(
                            &mut self.audio_pipeline,
                            AudioPipelineGuard::new(None),
                        );
                        let (audio, pipe) = replace_audio(&self.slot, old);
                        (self.audio_id, self.audio_webrtc) = match audio {
                            Some(a) => (Some(a.id), Some(a.webrtc)),
                            None => (None, None),
                        };
                        self.audio_pipeline = pipe;
                        self.ownership.lock().set_audio_transport(self.audio_id);
                        self.audio_pipeline.play();
                    }
                }
                self.unanswered[i] = true;
                if matches!(pc, PcId::Video) || self.audio_webrtc.is_some() {
                    tracing::info!(
                        token = "transport-replacement-built",
                        "{pc} PC: new transport built and offering; {} replacement(s) on \
                         this PC in the last {} s",
                        self.budget[i].recent.len(),
                        REPLACEMENT_WINDOW.as_secs()
                    );
                }
                return Ok(Some(pc));
            }
            server::Inbound::Reoffer(pc) => {
                if over_budget(&mut self.budget[i]) {
                    return Ok(None);
                }
                tracing::info!(
                    token = "transport-reoffered",
                    "{pc} PC: the negotiated peer answered with other ICE credentials \
                     before any DTLS — its earlier answer was for another offer; offering \
                     again on the same transport"
                );
                self.negotiation[i].reoffered = true;
                self.negotiation[i].restart.issued(Instant::now());
                msg = SignalMsg::RestartIce { pc: Some(pc) };
            }
            server::Inbound::Apply => {
                // No target: an absent audio PC, which `server` drops aloud (#523).
                if matches!(msg, SignalMsg::RestartIce { .. }) && target.is_some() {
                    // G2: absorbed until the transport's first offer has left: one made
                    // sooner leaves after the first one's ICE candidates, which a browser
                    // then loses. And until `webrtcbin` holds it: it would make none
                    // (#535) while the gate waited 15 s on it.
                    if !self.negotiation[i].first_left || !target.is_some_and(pipeline::has_offered)
                    {
                        tracing::info!(
                            token = "signaling-restart-before-first-offer",
                            "{pc} PC: ICE restart requested before the transport's first \
                             offer left and was set — that offer answers it"
                        );
                        return Ok(None);
                    }
                    match self.negotiation[i].restart.request(Instant::now()) {
                        RestartAction::Offer => {}
                        RestartAction::Join => {
                            tracing::info!(
                                token = "signaling-restart-coalesced",
                                "{pc} PC: ICE restart requested while the last restart offer \
                                 awaits its answer — that offer answers it"
                            );
                            return Ok(None);
                        }
                        RestartAction::Resend(sdp, seq) => {
                            tracing::info!(
                                token = "signaling-restart-resent",
                                "{pc} PC: ICE restart requested again while the restart offer \
                                 awaits its answer — sending that offer again"
                            );
                            let _ = out_tx.send(SignalMsg::Offer {
                                sdp,
                                pc: Some(pc),
                                offer_seq: Some(seq),
                            });
                            return Ok(None);
                        }
                    }
                    self.negotiation[i].reoffered = true;
                } else if matches!(msg, SignalMsg::Answer { .. }) {
                    self.negotiation[i].restart.answered();
                }
            }
        }
        let (answer, declared) = match &msg {
            SignalMsg::Answer { sdp, accepts, .. } => (
                Some(sdp.clone()),
                attachment_id.filter(|_| accepts.iter().any(|a| a == signaling::TRANSPORT_FAILED)),
            ),
            _ => (None, None),
        };
        let selects = answer
            .as_deref()
            .filter(|sdp| {
                pc == PcId::Video && pipeline::names_a_peer(sdp) && pipeline::accepts_video(sdp)
            })
            .map(|_| self.on_confirmed());
        let transport = match pc {
            PcId::Video => Some(self.video.id),
            PcId::Audio => self.audio_id,
        };
        // H1 before H13, both once webrtcbin applied the answer.
        let confirm = answer.as_ref().and(transport).map(|transport| {
            let binds = self.on_applied(pc, transport, connection, declared);
            Box::new(move || {
                binds();
                if let Some(selects) = selects {
                    selects();
                }
            }) as pipeline::OnConfirmed
        });
        match server::apply_inbound_as_offerer(
            msg,
            &self.video.webrtc,
            self.audio_webrtc.as_ref(),
            out_tx,
            srd_fail_tx,
            srd_ok_tx,
            confirm,
            transport.map(|transport| (self.ownership.clone(), transport)),
        ) {
            // Recorded only now: an answer that does not parse was handed to nothing, and
            // must not stand for the peer the next answer is read against.
            Ok(()) => {
                if let Some(answer) = answer {
                    self.negotiation[i].applied(answer);
                    self.answered[i] = match pc {
                        PcId::Video => Some(self.video.id),
                        PcId::Audio => self.audio_id,
                    };
                }
            }
            Err(e) => tracing::warn!(
                token = "signaling-apply-failed",
                "apply inbound signaling: {e:#}"
            ),
        }
        Ok(None)
    }

    /// What runs once webrtcbin applied an answer on `pc`'s `transport` (amendment 111
    /// H1–H3): the transport is bound to the answer's attachment if it declared
    /// `transport_failed`, and unbound if not. Read against this adoption, as
    /// [`Self::on_confirmed`].
    fn on_applied(
        &self,
        pc: PcId,
        transport: u64,
        connection: &Connection,
        declared: Option<&str>,
    ) -> pipeline::OnConfirmed {
        let ownership = self.ownership.clone();
        let epoch = ownership.lock().epoch();
        let (connection, declared) = (connection.clone(), declared.map(str::to_string));
        Box::new(move || {
            ownership
                .lock()
                .answer_applied(pc, transport, epoch, &connection, declared);
        })
    }

    /// What runs once webrtcbin applied a video answer naming a peer and accepting video
    /// (amendment 111 H13): the peer owns the session if [`Owned::webrtc_applied`] says so
    /// (the first confirmed answer for this transport in this adoption epoch), and then takes
    /// it from a WebTransport client (`transport-webtransport.md` §Takeover) at once, so that
    /// client's delayed silence release cannot lift what the peer holds (#1193). Read against
    /// this adoption: an answer applied after the next is the previous viewer's.
    fn on_confirmed(&self) -> pipeline::OnConfirmed {
        let ownership = self.ownership.clone();
        let epoch = ownership.lock().epoch();
        let transport = self.video.id;
        let gate = self.video.encoder_gate();
        let media = self.webtransport.as_ref().map(|tap| tap.media().clone());
        let session_id = self.session_id.clone();
        Box::new(move || {
            {
                let mut own = ownership.lock();
                if !own.webrtc_applied(transport, epoch) {
                    return;
                }
                if media.is_some_and(|media| media.webrtc_attached(transport)) {
                    tracing::info!(
                        token = "webtransport-taken-over-by-webrtc",
                        session_id = %session_id,
                        "a WebRTC peer took the session from its WebTransport client: that client \
                         is closed 4410 and its keys and buttons are released"
                    );
                }
            }
            gate.accept_video();
        })
    }

    /// A WebTransport client took the session from the peer of the current video transport
    /// since the last call: that peer's media stops, and the client holding signaling is told
    /// `taken_over` (`transport-webtransport.md` §Takeover). True when it happened.
    pub(crate) fn take_from_webrtc(&mut self, out_tx: &pipeline::OutTx) -> bool {
        let displaced = self
            .webtransport
            .as_ref()
            .and_then(|tap| tap.media().take_to_mute());
        // A transport retired since sends nothing already, and its signaling now belongs to
        // the peer that replaced it.
        if displaced != Some(self.video.id) {
            return false;
        }
        self.slot.mute(&self.video);
        self.muted_audio = self.audio_id;
        // Its audio transport is replaced too when a new WebRTC peer answers, so the probes
        // go with it.
        for pad in self.audio_webrtc.iter().flat_map(|a| a.sink_pads()) {
            pad.add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                |_, _| gst::PadProbeReturn::Drop,
            );
        }
        let _ = out_tx.send(SignalMsg::taken_over());
        tracing::info!(
            token = "webtransport-took-over-webrtc",
            "a WebTransport client took the session from its WebRTC peer: that peer's media \
             stopped and it was told taken_over"
        );
        true
    }
}

/// Tell the client holding signaling that its takeover on `pc` gets no media (amendment 42).
fn abandon_takeover(out_tx: &pipeline::OutTx, pc: PcId) {
    let _ = out_tx.send(SignalMsg::takeover_error(
        signaling::TAKEOVER_ABANDONED,
        pc,
        "this device cannot take the session over; the session keeps running",
    ));
}

/// Take `old` to NULL and build the audio PC for a new peer on a thread of their own,
/// waiting at most [`AUDIO_REPLACE_BOUND`]: both wait on the sound server, and the runner
/// must stay free to serve a stop (#613). Past the bound the new peer gets no audio.
fn replace_audio(
    slot: &Arc<pipeline::WebRtcSlot>,
    old: AudioPipelineGuard,
) -> (Option<pipeline::AudioTransport>, AudioPipelineGuard) {
    // What the old capture posts on its way down is no fault, and a session end can no
    // longer reach its bus once the worker has it (#588).
    old.stop_reporting();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let slot = Arc::clone(slot);
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel = Arc::clone(&cancelled);
    let log_span = tracing::Span::current();
    // Named, in the 15 bytes the kernel keeps. If it cannot start, `old` stops here and
    // the closed channel reads as a failed build.
    let _ = std::thread::Builder::new()
        .name("quasar-aud-repl".into())
        .spawn(move || {
            let _log_span = log_span.enter();
            drop(old);
            if cancel.load(Ordering::SeqCst) {
                return;
            }
            let built = slot.build_audio();
            drop(slot);
            // Guarded, so a pipeline nobody takes any more still goes to NULL (#408).
            let _ = tx.send(built.map(|(webrtc, pipe)| (webrtc, AudioPipelineGuard::new(pipe))));
        });
    let built = match rx.recv_timeout(AUDIO_REPLACE_BOUND) {
        Ok(built) => built,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            // Nobody takes what the worker builds from now on. A session end relies on
            // this too: no worker outlives this call uncancelled.
            cancelled.store(true, Ordering::SeqCst);
            tracing::warn!(
                token = "audio-transport-replace-timed-out",
                "the audio transport for the new peer was not ready within {} s: the \
                 sound server is not answering (this peer gets no audio)",
                AUDIO_REPLACE_BOUND.as_secs()
            );
            return (None, AudioPipelineGuard::new(None));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(anyhow::anyhow!("its thread ended without a result"))
        }
    };
    built.unwrap_or_else(|e| {
        // Audio must never kill video.
        tracing::warn!(
            token = "audio-transport-replace-failed",
            "audio transport for the new peer failed to build: {e:#} \
             (this peer gets no audio)"
        );
        (None, AudioPipelineGuard::new(None))
    })
}

/// Stop the source on the session's way out. The video transport lets go first: one whose
/// peer never connected holds the encode chain's push, and a source that waits on that
/// chain through interpipe never reaches NULL (#535).
///
/// Session ends only: the audio pipeline reports nothing after this
/// (`AudioPipelineGuard::stop_reporting`), so a caller must never keep the session.
///
/// A Steam game that runs, or that the player just quit, has its cloud sync waited for (#742,
/// #810) once the client's media and input have ended and before the container goes. The source keeps
/// running meanwhile, so the game can draw its way out.
pub(crate) fn stop_source(
    source: &mut AppSource,
    transports: &SessionTransports,
    launch: Option<&super::launch_helper::LaunchSocket>,
) {
    // First: an end the runner decided itself has no clock yet, and the transport release
    // below must be inside it (agent-api.md, amendment 124). Guarded by
    // `takeover_tests::a_session_end_starts_its_deadline_before_it_releases_the_transport`.
    let deadline = super::teardown::deadline(source.session_id());
    tracing::info!(
        token = "session-end-deadline",
        "session end: {:?} of the teardown bound left",
        deadline.saturating_duration_since(Instant::now())
    );
    pipeline::Transport::release(transports);
    tracing::info!(
        token = "session-transport-released",
        "video transport released ahead of the source teardown"
    );
    transports.audio_pipeline.stop_reporting();
    let quit = end_quit_wait(
        deadline,
        Instant::now(),
        super::container::app_stop_timeout(),
    );
    quit_game_for_end(launch, "session end", quit);
    source.teardown();
}

/// The game-quit wait of a session end: [`END_QUIT_BOUND`], or what `deadline` leaves once
/// the container stops after it are kept back. The stop may have been asked long before the
/// runner got here (a swap in flight).
fn end_quit_wait(deadline: Instant, now: Instant, stop_timeout: Duration) -> Duration {
    super::teardown::step_allowance(
        END_QUIT_BOUND,
        deadline,
        super::teardown::after_quit_reserve(stop_timeout),
        now,
    )
}

/// The `codec.switched` events the WebTransport tap queued, onto the reliable lane (#1299).
/// Run before every terminal event too: the control plane drops a trace event for a session
/// that has stopped, and a switch queued since the tick's drain would otherwise be lost.
pub(crate) fn report_switches(
    transports: &SessionTransports,
    running: bool,
    emit: &dyn Fn(SessionEvent),
) {
    if let Some(tap) = &transports.webtransport {
        for payload in tap.media().take_switched(running) {
            emit(SessionEvent::Trace {
                event: "codec.switched",
                payload,
            });
        }
    }
}

/// [`stop_source`] for a game the player quit (#726). The source stop can take seconds, so the
/// browser is told first (#753). `launch` is the game's helper: the exit cloud sync is waited
/// for before the container goes (#810); `None` where the game's sync was already waited for.
/// `bye` must follow the `stopping` row on this ordered lane,
/// because the control plane commits that row before it relays the next frame, and the web
/// client answers `bye` by reading the row.
pub(crate) fn stop_for_game_exit(
    emit: &dyn Fn(SessionEvent),
    source: &mut AppSource,
    transports: &SessionTransports,
    launch: Option<&super::launch_helper::LaunchSocket>,
) {
    emit(SessionEvent::StoppingWith(GAME_EXITED_DETAIL));
    emit(SessionEvent::Signaling(SignalMsg::Bye));
    stop_source(source, transports, launch);
}

/// Should an idle `running` session be reaped? `Some(reason)` to reap. Pure so the policy
/// is unit tested. `window` is the idle timeout; `Duration::ZERO` disables reaping.
///
/// A session whose transport NEVER established is reaped after a full window of `running`.
/// One whose transport DID establish is reaped only after the transport has been
/// continuously gone for the window, so a blip does not kill it (schema.md invariant #4:
/// transport state is not session state).
///
/// `booting` (#484) exempts a session whose app container is up but has not presented: it
/// is starting, not idle. The caller measures `running_for` from the app-presented instant
/// (falling back to `running_since` for an appless session) and pairs this with a bounded
/// boot watchdog, so deferring here cannot make a session unkillable.
///
/// `failure_held` (`Owned::failure`, #1781): the deadline is the failure's, `unhealthy_for`,
/// whether or not the transport ever established, booting or not.
fn idle_reap_reason(
    window: Duration,
    running_for: Duration,
    ever_connected: bool,
    unhealthy_for: Option<Duration>,
    booting: bool,
    failure_held: bool,
) -> Option<&'static str> {
    if window.is_zero() {
        return None;
    }
    if failure_held {
        let reason = if ever_connected {
            "idle: transport lost"
        } else {
            "idle: transport never established"
        };
        return unhealthy_for.is_some_and(|d| d >= window).then_some(reason);
    }
    if !ever_connected {
        if booting {
            return None;
        }
        return (running_for >= window).then_some("idle: transport never established");
    }
    match unhealthy_for {
        Some(d) if d >= window => Some("idle: transport lost"),
        _ => None,
    }
}

/// A WebRTC owner's link this tick, for the idle reap (`Owned::link`): `Some(true)`
/// connected, `Some(false)` gone, `None` still connecting.
fn client_link(
    ice: gstreamer_webrtc::WebRTCICEConnectionState,
    ever_connected: bool,
) -> Option<bool> {
    use gstreamer_webrtc::WebRTCICEConnectionState as S;
    if ice_is_connected(ice) {
        return Some(true);
    }
    (ice_is_dead(ice) || (ever_connected && ice == S::New)).then_some(false)
}

/// `webrtc`'s aggregate connection state is connected: ICE and DTLS up.
fn established(webrtc: &gst::Element) -> bool {
    webrtc.property::<gstreamer_webrtc::WebRTCPeerConnectionState>("connection-state")
        == gstreamer_webrtc::WebRTCPeerConnectionState::Connected
}

/// Was `msg` posted by an element that is still in `pipeline`?
fn posted_by_live_graph(msg: &gst::Message, pipeline: &gst::Pipeline) -> bool {
    msg.src().is_none_or(|src| {
        src == pipeline.upcast_ref::<gst::Object>() || src.has_as_ancestor(pipeline)
    })
}

/// Whether an ICE connection state counts as "transport durably gone" (as opposed
/// to the transient New/Checking phase before a first connection).
fn ice_is_dead(state: gstreamer_webrtc::WebRTCICEConnectionState) -> bool {
    use gstreamer_webrtc::WebRTCICEConnectionState as S;
    matches!(state, S::Failed | S::Disconnected | S::Closed)
}

/// How long a swap waits for the new generation's compositor to announce its Wayland
/// socket before rolling back. Nothing has been taken from the outgoing generation yet, so
/// a timeout here is a free rollback.
const SWAP_COMPOSITOR_TIMEOUT: Duration = Duration::from_secs(20);

/// Budget for the second swap phase: the replacement app container must present a frame.
/// Much larger than the compositor budget because a Steam-derived image takes 4.5–10.6 s
/// to reach its ready gate (#384), plus any cold image pull. Knob:
/// `QUASAR_SWAP_APP_READY_TIMEOUT_MS`.
const SWAP_APP_READY_TIMEOUT_DEFAULT_MS: u64 = 45_000;

/// [`SWAP_APP_READY_TIMEOUT_DEFAULT_MS`] with its env override. A non-numeric or zero
/// value falls back to the default rather than making every swap fail instantly.
fn swap_app_ready_timeout() -> Duration {
    let ms = std::env::var("QUASAR_SWAP_APP_READY_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(SWAP_APP_READY_TIMEOUT_DEFAULT_MS);
    Duration::from_millis(ms)
}

/// Poll interval for both swap wait loops.
const SWAP_POLL: Duration = Duration::from_millis(20);

/// How often the boot watcher logs that it is still waiting.
const APP_BOOT_WAIT_LOG_INTERVAL: Duration = Duration::from_secs(15);

/// The session-start reveal (#484, #727): latches the app's first genuine draw, then holds
/// `AppPresented` for a derived tile's game. Pure apart from the `now` it is given.
#[derive(Clone)]
struct AppBootGate {
    /// How long a draw may be held for the game; `None` holds nothing.
    cap: Option<Duration>,
    budget: Option<Duration>,
    frames_at_first_commit: Option<u64>,
    drawn_at: Option<Instant>,
    /// Presented, or ended by a swap: nothing more to decide.
    done: bool,
    /// The cap's clock: time held since the draw, less any time Steam's shader percentage
    /// was rising (amendment 39, spec #759 "Shader progress").
    held_for: Duration,
    last_tick: Option<Instant>,
    shader: Option<(u8, Instant)>,
}

/// The reveal cap resumes this long after Steam's shader percentage last rose.
const SHADER_PAUSE: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
enum AppBootStep {
    /// Nothing drawn yet, or a held draw still waiting.
    Wait,
    /// The first draw, held for the game.
    Held,
    /// Show the stream, and why.
    Present(&'static str),
    /// No draw within the watchdog's budget.
    NeverPresented,
}

impl AppBootGate {
    /// `cap` is `Some` only for a derived tile with a launch helper; a cap of 0 holds nothing.
    fn new(cap: Option<Duration>, budget: Option<Duration>) -> Self {
        Self {
            cap: cap.filter(|cap| !cap.is_zero()),
            budget,
            frames_at_first_commit: None,
            drawn_at: None,
            done: false,
            held_for: Duration::ZERO,
            last_tick: None,
            shader: None,
        }
    }

    /// A swap ends the wait: the swap presents what it launches, and the web client reveals
    /// on a swap anyway. `true` when the wait was still running.
    fn end_for_swap(&mut self) -> bool {
        !std::mem::replace(&mut self.done, true)
    }

    /// One tick. `commits` are sampled before `frames` (`swap_source_ready`); `reports` are
    /// the launch helper's, read only while a draw is held.
    fn tick(
        &mut self,
        now: Instant,
        boot_started: Instant,
        commits: Option<u64>,
        frames: u64,
        reports: super::launch_helper::LaunchReports,
    ) -> AppBootStep {
        if self.done {
            return AppBootStep::Wait;
        }
        if let Some(percent) = reports.shader_percent {
            if self.shader.is_none_or(|(last, _)| percent > last) {
                self.shader = Some((percent, now));
            }
        }
        let last = self.last_tick.replace(now).unwrap_or(now);
        // The cap's clock stands still until SHADER_PAUSE after the figure last rose.
        let from = match self.shader {
            Some((_, rose)) => last.max(rose + SHADER_PAUSE),
            None => last,
        };
        if self.drawn_at.is_some() {
            self.held_for += now.saturating_duration_since(from);
        }
        // `swap_source_ready`'s gate: the counter also counts unmapped surfaces (#487).
        let drew = self.drawn_at.is_none()
            && swap_source_ready(true, commits, frames, &mut self.frames_at_first_commit);
        if drew {
            self.drawn_at = Some(now);
        }
        if self.drawn_at.is_none() {
            let booting_for = now.saturating_duration_since(boot_started);
            return if self.budget.is_some_and(|budget| booting_for >= budget) {
                AppBootStep::NeverPresented
            } else {
                AppBootStep::Wait
            };
        }
        // Drawn: the cap, not the watchdog, bounds the hold.
        let reveal = match self.cap {
            None => Some("first frame"),
            // An image whose launcher never started the helper: shown as before.
            Some(_) if !reports.helper_connected => Some("no launch helper"),
            Some(cap) => reports
                .reveal_reason()
                .or((self.held_for >= cap).then_some("reveal cap reached")),
        };
        match reveal {
            Some(reveal) => {
                self.done = true;
                AppBootStep::Present(reveal)
            }
            None if drew => AppBootStep::Held,
            None => AppBootStep::Wait,
        }
    }
}

/// A container swap's ready wait, one tick after its `AppBootGate` (#1234): why to show the
/// replacement now, or `None` to keep holding. A held app that exits is shown so the normal
/// exit policy takes it; the swap's budget ends any other hold. Pure.
fn swap_reveal(
    step: AppBootStep,
    drawn: bool,
    exited: bool,
    past_deadline: bool,
) -> Option<&'static str> {
    match step {
        AppBootStep::Present(reveal) => Some(reveal),
        _ if drawn && exited => Some("app exited while held"),
        _ if drawn && past_deadline => Some("swap budget reached"),
        _ => None,
    }
}

/// How a swap that did not fail ended.
enum SwapOutcome {
    /// The encoder is on the replacement.
    Done,
    /// The session was stopped while the replacement was awaited (#1249): the replacement is
    /// gone, nothing was rolled back, and the caller's stop path tears the rest down.
    Stopped,
}

/// Why a swap did not complete, and whether the session survived it.
///
/// `fatal = false` is the ordinary rollback: the previous app runs again and the session
/// keeps streaming it (`SwapRolledBack`). `fatal = true` means the outgoing app was
/// already stopped and could not be brought back, leaving a live compositor with nothing
/// in it, so the caller must fail the session rather than report a rollback.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SwapFailure {
    reason: String,
    fatal: bool,
}

impl SwapFailure {
    fn rolled_back(reason: impl Into<String>) -> Self {
        SwapFailure {
            reason: reason.into(),
            fatal: false,
        }
    }
}

/// Is the new source generation showing the application, rather than the compositor's own
/// empty scene?
///
/// The caller MUST sample `app_commits` before `sink_frames`, so `sink_frames` is observed
/// no earlier than the commit it is compared against. The gate: at least one app-surface
/// commit, plus at least one compositor frame reaching the interpipe boundary after it.
///
/// `expects_app == false` and a compositor that does not export the counter both fall back
/// to "the compositor produced a frame", the only signal available there.
fn swap_source_ready(
    expects_app: bool,
    app_commits: Option<u64>,
    sink_frames: u64,
    frames_at_first_commit: &mut Option<u64>,
) -> bool {
    match app_commits {
        Some(commits) if expects_app => {
            if commits == 0 {
                return false;
            }
            let baseline = *frames_at_first_commit.get_or_insert(sink_frames);
            sink_frames > baseline
        }
        _ => sink_frames > 0,
    }
}

/// Starts generation 0 (compositor plus first app container) behind `sink0`; on failure
/// emits `Failed` and returns `None`. Keep the returned Vulkan contexts for the runner's
/// life: every replacement compositor must receive them before start, or it may create a
/// second VkDevice while the encoder stays bound to generation 0.
#[allow(clippy::too_many_arguments)]
fn start_first_source<F: Fn(SessionEvent)>(
    cfg: &SessionConfig,
    session_id: &str,
    sink0: &str,
    res: &SessionResources,
    session_metrics: &Arc<SessionMetrics>,
    shared_clock: &gst::Clock,
    shared_base: gst::ClockTime,
    cuda_ctx: Option<&gst::Context>,
    va_ctx: Option<&gst::Context>,
    emit: &F,
) -> Option<(AppSource, Option<VulkanContextBridge>)> {
    let cname0 = app_container_name(session_id, 0);
    stage("source-build");
    let mut source =
        match AppSource::new(cfg, session_id, sink0, &cname0, res, cfg.container.clone()) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(
                    token = "runner-source-build-failed",
                    error = %format_args!("{e:#}"),
                    "build source pipeline failed"
                );
                emit(SessionEvent::Failed(format!(
                    "build source pipeline: {e:#}"
                )));
                return None;
            }
        };
    if std::env::var("QUASAR_DIAG_NO_OBS")
        .map(|v| v == "1")
        .unwrap_or(false)
    {
        tracing::warn!(
            token = "diag-observability-disabled",
            "QUASAR_DIAG_NO_OBS=1: compositor/encode/stage probes disabled (leak bisection)"
        );
    } else {
        source.attach_compositor_metrics(session_metrics.clone(), cfg.latency_probe);
    }
    source.apply_shared_clock(shared_clock, shared_base);
    // Both contexts must be injected before the source leaves NULL (no-op when None).
    if let Some(ctx) = cuda_ctx {
        source.apply_cuda_context(ctx);
    }
    if let Some(ctx) = va_ctx {
        source.apply_va_context(ctx);
    }
    // Advertise the session's mode ladder as `wl_output` modes BEFORE the compositor
    // starts, so a guest that reads its mode list once at startup sees all of them. No-op
    // on a compositor image without the property. This is the internal half: what the app
    // may pick from, independent of the external size. It is the rung ladder less the
    // sizes meant only for a starved link (#1418).
    source.set_mode_ladder(&super::rungs::mode_ladder(
        cfg.stream.width,
        cfg.stream.height,
    ));
    stage("source-start");
    if let Err(e) = source.start() {
        tracing::error!(
            token = "runner-source-start-failed",
            error = %format_args!("{e:#}"),
            "start source pipeline failed"
        );
        emit(SessionEvent::Failed(format!(
            "start source pipeline: {e:#}"
        )));
        return None;
    }
    let vulkan_contexts = if pipeline::vulkan_image_transport(cfg) {
        stage("vulkan-capture");
        match VulkanContextBridge::capture(&source) {
            Ok(contexts) => Some(contexts),
            Err(e) => {
                tracing::error!(
                    token = "runner-vulkan-capture-failed",
                    error = %format_args!("{e:#}"),
                    "capture Vulkan producer contexts failed"
                );
                emit(SessionEvent::Failed(format!(
                    "capture Vulkan producer contexts: {e:#}"
                )));
                source.teardown();
                return None;
            }
        }
    } else {
        None
    };
    Some((source, vulkan_contexts))
}

/// Clock, GPU contexts, then READY (with the Vulkan device check) and PLAYING for an encode
/// pipeline: the session's first, or an adoption's rebuild (amendment 59). On `Err`, the
/// reason, already logged; the caller tears down.
fn start_encode_pipeline(
    pipe: &gst::Pipeline,
    cfg: &SessionConfig,
    shared_clock: &gst::Clock,
    shared_base: gst::ClockTime,
    vulkan_contexts: Option<&VulkanContextBridge>,
    cuda_ctx: Option<&gst::Context>,
    va_ctx: Option<&gst::Context>,
) -> Result<(), String> {
    // Same clock + base as the source pipeline(s) so interpipesrc's pass-through PTS land
    // in this pipeline's running-time (#68).
    pipe.set_start_time(None::<gst::ClockTime>);
    pipe.use_clock(Some(shared_clock));
    pipe.set_base_time(shared_base);
    // The VulkanImage crosses an interpipe boundary between two GstPipelines: install the
    // producer-owned contexts explicitly before READY rather than relying on the timing of
    // interpipe's forwarded context query, then verify what the encoder resolved.
    let expected_vulkan_device =
        vulkan_contexts.map(|contexts| install_vulkan_context_bridge(contexts, pipe));
    // Inject the SAME shared CUDA context before PLAYING so cudaconvert + the NVENC encoder
    // adopt it rather than making a new one, keeping the interpipe's CUDAMemory surfaces
    // valid. set_context at READY is in time: elements bind it at READY->PAUSED.
    if let Some(ctx) = cuda_ctx {
        pipe.set_context(ctx);
    }
    // Same for the shared VA display, so the encoder reuses the compositor's NV12 surfaces
    // instead of importing.
    if let Some(ctx) = va_ctx {
        pipe.set_context(ctx);
        // set_context lands too late for device-pinned vapostproc/vah264enc: they bind a
        // display on NULL->READY before the stored context is read ("Can't replace VA
        // display while operating"). A sync handler answers their NEED_CONTEXT in time.
        super::va_share::install_need_context_handler(pipe, ctx);
    }
    if let Some(expected) = expected_vulkan_device {
        // A pre-session device-open/verify failure carrying a device-lost signature means
        // the fresh Vulkan device is unusable before any session owns it: a GPU-global
        // `device_open_failed`, which the agent escalates to a drain+restart. A plain
        // build error stays per-session; `build_failure_reason` picks.
        stage("encode-ready");
        if let Err(e) = pipe.set_state(gst::State::Ready) {
            let reason = vulkan_fault::build_failure_reason(
                "encode set READY for Vulkan device verification",
                &e.to_string(),
            );
            tracing::error!(
                token = "runner-vulkan-ready-failed",
                reason = %reason,
                "encode pipeline READY transition (Vulkan device verification) failed"
            );
            return Err(reason);
        }
        if let Err(e) = assert_vulkan_encoder_device(pipe, expected) {
            let reason = vulkan_fault::build_failure_reason(
                "verify Vulkan context identity",
                &format!("{e:#}"),
            );
            tracing::error!(
                token = "runner-vulkan-identity-failed",
                reason = %reason,
                "verify Vulkan context identity failed"
            );
            return Err(reason);
        }
    }
    stage("encode-play");
    if let Err(e) = pipe.set_state(gst::State::Playing) {
        tracing::error!(
            token = "runner-encode-playing-failed",
            error = %e,
            "encode pipeline PLAYING transition failed"
        );
        return Err(format!("encode set PLAYING: {e}"));
    }
    // VK-05: the encode pipeline just reached PLAYING — rearm vulkanh264enc's
    // rate-control/bitrate now (gst 1.28.4 drops a pre-PLAYING rate-control set,
    // silently falling back to CQP; see pipeline::rearm_vulkan_rc).
    if pipeline::vulkan_image_transport(cfg) {
        if let Some(enc) = pipe.by_name(pipeline::VULKAN_ENCODER_NAME) {
            pipeline::rearm_vulkan_rc(&enc, cfg.stream.bitrate_kbps);
        } else {
            tracing::warn!(
                token = "vulkan-encoder-rearm-not-found",
                "VK-05: could not find the Vulkan encoder ({}) in the encode pipeline to \
                 rearm rate-control post-PLAYING — encoder may be stuck at CQP",
                pipeline::VULKAN_ENCODER_NAME
            );
        }
    }
    Ok(())
}

/// The rebuilt encoder's config: `to`'s codec, profile and bitrate, at the packet size the
/// old payloader was shrunk to (#1134), which `cfg` does not record.
fn rebuild_config(
    cfg: &SessionConfig,
    to: &super::StreamParams,
    old_pipe: &gst::Pipeline,
) -> SessionConfig {
    let mut next = cfg.clone();
    next.stream.codec = to.codec;
    next.stream.h264_profile = to.h264_profile.clone();
    next.stream.bitrate_kbps = to.bitrate_kbps;
    next.encoder = cfg.configured_encoder;
    if let Some(shrunk) = old_pipe
        .by_name(pipeline::VIDEO_PAYLOADER_NAME)
        .and_then(|pay| pipeline::rtp_mtu_of(&pay))
    {
        next.rtp_mtu = next.rtp_mtu.min(shrunk);
    }
    next
}

/// Amendment 106 (d): a PyroWave adoption is done warm only on a runtime whose compositor was
/// built for a PyroWave grant (on the Vulkan path it converts with BT.709 for PyroWave's zero
/// copy); otherwise the failure branch, step `transport`, without trying. A grant with
/// `wanted: false` needs no branch.
fn pyrowave_refused(cfg: &SessionConfig, to: Option<&WtAdopt>) -> Result<(), RestreamFailure> {
    let wanted = to.and_then(|wt| wt.pyrowave).is_some_and(|g| g.wanted);
    if wanted && !(cfg.webtransport && cfg.pyrowave.is_some()) {
        return Err(RestreamFailure::new(
            "transport",
            "compositor-incompatible: a PyroWave adoption needs a runtime built for a \
             PyroWave grant",
        ));
    }
    Ok(())
}

/// The rebuilds amendment 59 (c) refuses before anything is touched: what the compositor
/// emits is fixed by the encoder family it was built for. A WebTransport tap is no longer a
/// refusal: it is expected to survive the rebuild, its client reconnecting onto the new
/// encoder (`webtransport::Tap`, `Media::hand_over`).
fn rebuild_refused(
    current: super::EncoderChoice,
    next: super::EncoderChoice,
) -> Option<(&'static str, String)> {
    (next != current).then(|| {
        (
            "encoder_family",
            format!("{current:?} would encode on {next:?}"),
        )
    })
}

/// Amendment 59 (c): the encode pipeline rebuilt for `to`'s codec or H.264 profile on a
/// warm runtime. The source (compositor, app container, Steam) is not touched: the new
/// pipeline listens to the same interpipe sink, at the size and fps it was built with
/// (`cfg`, which the runner keeps at them); fps then moves by the lever and size by the
/// display update. The old encoder is at NULL, its transports released first, before the
/// new one is built. `Ok` only once the new encoder has put out a buffer. On `Err`
/// (`encoder_family` and `nvenc_drain` touch nothing) the caller takes the failure branch.
#[allow(clippy::too_many_arguments)]
fn rebuild_encode(
    cfg: &SessionConfig,
    to: &super::StreamParams,
    webtransport: Option<&WtAdopt>,
    old_pipe: &gst::Pipeline,
    old_transports: &SessionTransports,
    sink: &str,
    defer: bool,
    stop: &AtomicBool,
    sig_tx: pipeline::OutTx,
    res: &SessionResources,
    metrics: &Arc<SessionMetrics>,
    contexts: (
        Option<&VulkanContextBridge>,
        Option<&gst::Context>,
        Option<&gst::Context>,
    ),
    diagnostic_tx: &DiagnosticEventTx,
    session_id: &str,
    clock: (&gst::Clock, gst::ClockTime),
) -> Result<
    (
        SessionConfig,
        pipeline::EncodePipeline<SessionTransports>,
        gst::Bus,
    ),
    RestreamFailure,
> {
    let (vulkan_contexts, cuda_ctx, va_ctx) = contexts;
    let mut next = rebuild_config(cfg, to, old_pipe);
    // The new tail carries no WebTransport sender: the adoption attaches the play session's
    // under its own id after, (d) (#1197). A PyroWave grant still builds its feed.
    next.webtransport = false;
    // A compositor built for a grant keeps its feed, so a later PyroWave adoption has one.
    next.pyrowave = webtransport.and_then(|wt| wt.pyrowave).or(cfg.pyrowave);
    let resolved = pipeline::resolve_effective_encoder(&mut next)
        .map_err(|e| RestreamFailure::hardware("encoder", format!("{e:#}")))?;
    if let Some((step, why)) = rebuild_refused(cfg.encoder, next.encoder) {
        return Err(RestreamFailure::new(step, why));
    }
    let drain = || RestreamFailure::new("nvenc_drain", "another encoder is live on this host");
    if super::nvenc_defer::others_encoding(defer) {
        return Err(drain());
    }
    pipeline::Transport::release(old_transports);
    if !super::nvenc_defer::destroy_if_alone(old_pipe, defer) {
        return Err(drain());
    }
    // The old tap stays registered until the new one registers over it (`webtransport::Tap`),
    // and its client is let go to reconnect onto the new encoder (#1197).
    if let Some(tap) = &old_transports.webtransport {
        tap.media().hand_over();
    }
    old_transports.audio_pipeline.finish();
    // The old ABR loop's hooks hold the old encoder.
    metrics.clear_hooks();
    #[cfg(test)]
    std::thread::sleep(Duration::from_millis(
        REBUILD_PAUSE_MS.load(Ordering::Relaxed),
    ));
    if stop.load(Ordering::Relaxed) {
        return Err(RestreamFailure::new(
            "deadline",
            "stopped before the new encoder was built",
        ));
    }
    pipeline::preload_encoder_plugins(&[&resolved.factory]);
    let built = pipeline::build_encode_pipeline::<SessionTransports>(
        &next,
        sig_tx,
        res.devices.clone(),
        res.input_state.clone(),
        sink,
        metrics.clone(),
        va_ctx,
        diagnostic_tx.clone(),
        session_id.to_string(),
        &resolved.factory,
        old_transports.ownership.clone(),
        true,
    )
    .map_err(|e| RestreamFailure::hardware("encoder", format!("{e:#}")))?;
    // Every way out after this tears the new pipeline down as the old one went.
    let discard = |failure: RestreamFailure| {
        pipeline::Transport::release(&built.transport);
        built.transport.audio_pipeline.finish();
        if !super::nvenc_defer::destroy_if_alone(&built.pipeline, defer) {
            // Beside another live encoder: parked, so two slots are held until the drain.
            super::nvenc_defer::finish_encode(&built.pipeline, defer);
        }
        Err(failure)
    };
    let encoder = built
        .pipeline
        .by_name(pipeline::VIDEO_ENCODER_NAME)
        .or_else(|| built.pipeline.by_name(pipeline::VULKAN_ENCODER_NAME));
    let Some(encoder) = encoder else {
        return discard(RestreamFailure::hardware(
            "encoder",
            "no encoder in the new pipeline",
        ));
    };
    // (d) attaches its sender to the running encoder, which reads `num-anchors` only up to
    // READY: written here so the adoption's client gets reference recovery.
    if webtransport.is_some()
        && encoder
            .find_property(pipeline::ref_recovery::NUM_ANCHORS)
            .is_some()
    {
        let k = encoder.factory().map_or(0, |f| {
            pipeline::ref_recovery::anchors_for(&f.name(), super::settings::wt_ref_recovery())
        });
        encoder.set_property(pipeline::ref_recovery::NUM_ANCHORS, k);
    }
    #[cfg(test)]
    if REBUILD_BREAK_CAPS.load(Ordering::Relaxed) {
        if let Some(filter) = encoder
            .static_pad("src")
            .and_then(|p| p.peer())
            .and_then(|p| p.parent_element())
        {
            filter.set_property("caps", gst::Caps::builder("video/x-nothing").build());
        }
    }
    let Some(bus) = built.pipeline.bus() else {
        return discard(RestreamFailure::new(
            "encoder",
            "the new encode pipeline has no bus",
        ));
    };
    let output = Arc::new(AtomicBool::new(false));
    if let Some(pad) = encoder.static_pad("src") {
        let seen = output.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            seen.store(true, Ordering::Relaxed);
            gst::PadProbeReturn::Remove
        });
    }
    // A start failure (PLAYING refused, a lost device) is not the hardware's answer to
    // this codec, and its `build_failure_reason` text is kept for the fresh build's log.
    if let Err(why) = start_encode_pipeline(
        &built.pipeline,
        &next,
        clock.0,
        clock.1,
        vulkan_contexts,
        cuda_ctx,
        va_ctx,
    ) {
        return discard(RestreamFailure::new("encoder", why));
    }
    if let Err(failure) = first_output(&output, &bus, stop, REBUILD_OUTPUT_WAIT) {
        return discard(failure);
    }
    if let Err((step, e)) = built.transport.move_launch_point(to) {
        return discard(RestreamFailure::new(step, format!("{e:#}")));
    }
    built.transport.audio_pipeline.play();
    metrics.set_external_resize_supported(built.resolution_lever.stage().supported);
    Ok((next, built, bus))
}

/// Whether a rebuilt encoder's bus error is the hardware's answer to this codec, which the
/// agent remembers (amendment 59). Only a caps refusal, a format the encoder will not take
/// or a missing element; out of memory, a session limit, a source or interpipe error and a
/// lost device are load or state, never remembered. A streaming task stopped with
/// `not-negotiated` is not remembered either: Vulkan encoders return that flow when their
/// per-frame output buffer cannot be allocated in device memory, which is load.
fn rebuild_error_is_deterministic(error: &gst::glib::Error, debug: &str) -> bool {
    if vulkan_fault::is_device_lost(&format!("{error} {debug}")) {
        return false;
    }
    error.matches(gst::CoreError::Negotiation)
        || error.matches(gst::StreamError::Format)
        || error.matches(gst::CoreError::MissingPlugin)
}

/// Wait for a new encoder's first buffer (live sources reach PLAYING before any caps).
/// A bus error first is the encoder's own failure (`encoder`; deterministic unless the
/// device was lost); a stop or `wait` passing is `deadline`.
fn first_output(
    output: &AtomicBool,
    bus: &gst::Bus,
    stop: &AtomicBool,
    wait: Duration,
) -> Result<(), RestreamFailure> {
    let until = Instant::now() + wait;
    while !output.load(Ordering::Relaxed) {
        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(10),
            &[gst::MessageType::Error],
        ) {
            if let gst::MessageView::Error(err) = msg.view() {
                let debug = err.debug().map(|d| d.to_string()).unwrap_or_default();
                let why = format!("{} ({debug})", err.error());
                return Err(if rebuild_error_is_deterministic(&err.error(), &debug) {
                    RestreamFailure::hardware("encoder", why)
                } else {
                    RestreamFailure::new("encoder", why)
                });
            }
        }
        if stop.load(Ordering::Relaxed) || Instant::now() >= until {
            return Err(RestreamFailure::new(
                "deadline",
                "the new encoder put out nothing in time",
            ));
        }
    }
    Ok(())
}

/// One line per step of a launch, so the last one before a crash says how far the runner
/// thread had got. The compositor logs from its own thread, and without these the runner
/// is silent from the assignment to the encoder's line (#267).
fn stage(name: &'static str) {
    tracing::info!(stage = name, "session stage: {name}");
}

/// Run one session to completion on the calling (dedicated) thread, over the split
/// pipeline so the source app can be swapped while encode + `webrtcbin` stay live.
///
/// `sig_in_rx` carries inbound answer/ICE from the control-plane relay; outbound offer/ICE
/// goes out via `evt_tx`. `swap_rx` carries `session_swap_app` requests.
#[allow(clippy::too_many_arguments)]
pub fn run_blocking(
    session_id: String,
    mut cfg: SessionConfig,
    evt_tx: mpsc::Sender<(String, SessionEvent)>,
    diagnostic_tx: DiagnosticEventTx,
    stop: Arc<AtomicBool>,
    sig_in_rx: std::sync::mpsc::Receiver<RelaySignal>,
    swap_rx: std::sync::mpsc::Receiver<SwapRequest>,
    display_rx: std::sync::mpsc::Receiver<DisplayUpdateRequest>,
    // `session_capture` requests; the agent loop has already admitted each one and
    // reserved its single-flight slot.
    capture_rx: std::sync::mpsc::Receiver<CaptureRequest>,
    session_metrics: Arc<SessionMetrics>,
    // A `session_assign` adopting this runtime (amendment 39). The runner's `session_id` stays
    // the runtime's own name (its containers, sockets and events); the agent re-labels it.
    adopt_rx: std::sync::mpsc::Receiver<AdoptRequest>,
) {
    // Everything this thread logs belongs to one session, so name it once here rather
    // than threading `session_id` through every call site. Spawned threads re-enter a
    // clone (`Span::current()`); GStreamer's streaming threads cannot, which is why
    // probe/callback sites keep an explicit `session_id` field
    // (`.claude/rules/agent-logging.md`).
    let session_span = crate::logging::session_span(&session_id);
    let _session_span_guard = session_span.enter();

    let emit = |e: SessionEvent| {
        // Dedicated runner thread: blocking gives bounded backpressure without blocking
        // the async control loop or dropping a critical event.
        let _ = evt_tx.blocking_send((session_id.clone(), e));
    };

    // Break the ABR hook ref cycle on EVERY exit path. `abr_glue`'s `on_drain`/`on_window`
    // hooks hold the encoder + rtpgccbwe strong while the encoder's pad probes hold this
    // `SessionMetrics` Arc, so encoder -> probe -> metrics -> hook -> encoder never
    // finalizes and LEAKS the encoder's VkDevice/DPB (~0.5 GiB VRAM per Vulkan session)
    // past teardown. See `.claude/rules/gstreamer-gotchas.md`.
    struct MetricsHookGuard(Arc<SessionMetrics>);
    impl Drop for MetricsHookGuard {
        fn drop(&mut self) {
            // `end_hooks`, not `clear_hooks`: this is the session's end, so no ABR loop may
            // register a hook afterwards (#1295). A replacement or a rebuild keeps
            // `clear_hooks`, which a new loop may follow.
            self.0.end_hooks();
        }
    }
    let _metrics_hook_guard = MetricsHookGuard(session_metrics.clone());

    // A console session has no media pipeline at all: its desktop drives the display.
    if cfg.video_topology == VideoTopology::LocalOnly {
        drop(capture_rx);
        direct_display::run_direct(
            &session_id,
            &cfg,
            &emit,
            diagnostic_tx,
            stop,
            session_metrics,
        );
        return;
    }

    if let Err(e) = super::ensure_gst_init(&cfg) {
        tracing::error!(
            token = "runner-gst-init-failed",
            error = %format_args!("{e:#}"),
            "gstreamer init failed"
        );
        emit(SessionEvent::Failed(format!("gstreamer init: {e:#}")));
        return;
    }
    // Apply the QUASAR_CODEC agent-side force override (harness/diagnostic) before
    // resolving the encoder — it rewrites `cfg.stream.codec` (loudly, WARN) while
    // leaving `cfg.configured_codec` at the control-plane-assigned value, so the
    // effective-media snapshot can surface the assigned-vs-streamed divergence.
    cfg.apply_codec_env_override();
    // Resolve the per-session effective encoder now the GStreamer registry is populated.
    // Rewrites `cfg.encoder` in place so every downstream setup keys on the effective
    // encoder with no per-site branching; `configured_encoder` keeps the host-configured
    // value for the effective-media snapshot. `resolved_encoder` is held alive to
    // `build_encode_pipeline` so its `.factory` is threaded through, not re-scanned.
    let resolved_encoder = match pipeline::resolve_effective_encoder(&mut cfg) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(
                token = "runner-encoder-resolution-failed",
                error = %format_args!("{e:#}"),
                "codec/encoder resolution failed"
            );
            emit(SessionEvent::Failed(format!(
                "codec/encoder resolution: {e:#}"
            )));
            return;
        }
    };
    // Must stay ahead of the source start, so the plugin's init is over before this
    // session's compositor exists. A no-op when the agent preloaded it; after a live
    // encoder change it is the only load, and other sessions may be running beside it.
    pipeline::preload_encoder_plugins(&[&resolved_encoder.factory]);
    emit(SessionEvent::Starting);
    emit(SessionEvent::Progress("preparing resources and image"));

    // Session-level resources (input devices + PulseAudio sidecar) shared across
    // swaps. Dropping `res` releases the sidecar; each AppSource borrows its nodes.
    let (mut res, pulse_server) = match SessionResources::prepare(&session_id, &cfg) {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(
                token = "runner-session-resources-failed",
                error = %format_args!("{e:#}"),
                "prepare session resources failed"
            );
            emit(SessionEvent::Failed(format!(
                "prepare session resources: {e:#}"
            )));
            return;
        }
    };
    if let Some(outcome) = res.home_seed {
        emit(SessionEvent::HomeSeed(outcome));
    }
    res.set_launch(super::launch_helper::LaunchSocket::open(
        &cfg.runtime_dir,
        &session_id,
        cfg.container.as_ref().map(|c| &c.env),
        cfg.kind == Some(SessionKind::Parked),
        session_metrics.clone(),
        diagnostic_tx.clone(),
    ));
    cfg.pulse_server = pulse_server;
    if cfg.pulse_server.is_none() && !cfg.use_test_audio {
        // The sidecar was wanted and is not there: this session will stream SILENCE. A
        // WARN alone left a mute stack invisible above the agent, so record a reason on
        // effective_media, emit a trace event, and let QUASAR_AUDIO_REQUIRED make it
        // terminal.
        let reason = res
            .audio_degraded_reason()
            .unwrap_or("audio sidecar unavailable")
            .to_string();
        if cfg.audio_required {
            tracing::error!(
                token = "audio-required-but-unavailable",
                "{reason} — QUASAR_AUDIO_REQUIRED is set, failing the session"
            );
            emit(SessionEvent::Failed(format!(
                "audio required but unavailable: {reason}"
            )));
            return;
        }
        tracing::warn!(
            token = "audio-fallback-silent",
            "{reason} — switching to silent audio fallback"
        );
        cfg.audio_degraded_reason = Some(reason);
        cfg.use_test_audio = true;
    }

    // One clock + base time shared by the source pipeline(s), the encode pipeline and
    // audio (#68). interpipe spans two GstPipelines; without a shared timebase and
    // `do-timestamp=false`, arrival re-stamping collapses GCC to ~245 kbps and ~0.5 fps.
    // Every swap's source gets the same clock+base so PTS stay continuous.
    // See `.claude/rules/gstreamer-gotchas.md`.
    let shared_clock: gst::Clock = gst::SystemClock::obtain();
    // gstreamer-rs 0.25 made `ClockExt::time()` infallible (it returned
    // `Option<ClockTime>` through 0.23, hence the old `.unwrap_or(ZERO)`). The system
    // clock's `gst_clock_get_time` never yields GST_CLOCK_TIME_NONE, so the fallback
    // was unreachable and the base time is unchanged.
    let shared_base = shared_clock.time();

    // The process-global application-owned GstCudaContext, injected into every pipeline
    // before start so the compositor adopts ours and its memory:CUDAMemory surfaces are
    // valid across the interpipe. Global, not per-session: gst-wayland-display LEAKS a ref
    // on the injected context (`cuda_share::shared_cuda_context`), and a per-session
    // context leaked ~500 MiB VRAM per session. `None` on VA/software/non-cuda builds,
    // where the NVENC path is system RGBx + cudaupload.
    #[cfg(feature = "cuda")]
    let cuda_ctx: Option<gst::Context> = if cfg.encoder == super::EncoderChoice::Nvenc {
        match super::cuda_share::shared_cuda_context(cfg.cuda_device_id) {
            Ok(ctx) => Some(ctx),
            Err(e) => {
                tracing::error!(
                    token = "runner-cuda-context-failed",
                    error = %format_args!("{e:#}"),
                    "create shared CUDA context failed"
                );
                emit(SessionEvent::Failed(format!(
                    "create shared CUDA context: {e:#}"
                )));
                return;
            }
        }
    } else {
        None
    };
    #[cfg(not(feature = "cuda"))]
    let cuda_ctx: Option<gst::Context> = None;

    // `va_share` provided a shared GstVaDisplay for the retired in-compositor-NV12 path
    // (#367). No current path constructs one, so `va_ctx` is always `None`; the plumbing
    // is kept in case a future zero-copy path needs cross-pipeline VA display sharing.
    let va_ctx: Option<gst::Context> = None;

    // gen 0: the initial source (compositor + first app container) behind the interpipe
    // boundary; `sink_name` is the node the encoder listens to.
    let mut gen: u64 = 0;
    let sink0 = ipsink_name(&session_id, gen);
    let Some((mut current_source, vulkan_contexts)) = start_first_source(
        &cfg,
        &session_id,
        &sink0,
        &res,
        &session_metrics,
        &shared_clock,
        shared_base,
        cuda_ctx.as_ref(),
        va_ctx.as_ref(),
        &emit,
    ) else {
        return;
    };
    emit(SessionEvent::Progress(
        "container started; first frame ready",
    ));

    // session-display-update state: the compositor's app-facing render size (`None` is the
    // pinned encode size) and UI scale. Re-applied to each new source generation after a
    // swap; echoed on `session_metrics` only once the compositor has taken it.
    let encode_size = (cfg.stream.width, cfg.stream.height);
    let mut current_render: Option<(i32, i32)> = None;
    let mut current_ui_scale: f64 = 1.0;

    // The persistent encode pipeline: interpipesrc(listen-to=sink0) → encoder →
    // webrtcbin. Stays PLAYING across every swap — the transport never restarts.
    let (sig_tx, mut sig_rx) = tokio::sync::mpsc::unbounded_channel::<SignalMsg>();
    // GStreamer callbacks (ABR retarget, ICE/connection state) use the bounded diagnostic
    // lane; lifecycle/signaling stays on evt_tx.
    stage("encode-build");
    let built = match pipeline::build_encode_pipeline::<SessionTransports>(
        &cfg,
        sig_tx.clone(),
        res.devices.clone(),
        res.input_state.clone(),
        &sink0,
        session_metrics.clone(),
        va_ctx.as_ref(),
        diagnostic_tx.clone(),
        session_id.clone(),
        &resolved_encoder.factory,
        Arc::default(),
        false,
    ) {
        Ok(t) => t,
        Err(e) => {
            // On a Vulkan session a device-lost-flavored build failure is a pre-session
            // device-open failure (GPU-global); otherwise a per-session build error.
            let err_text = format!("{e:#}");
            let reason = if pipeline::vulkan_image_transport(&cfg) {
                vulkan_fault::build_failure_reason("build encode pipeline", &err_text)
            } else {
                format!("build encode pipeline: {err_text}")
            };
            tracing::error!(
                token = "runner-encode-build-failed",
                reason = %reason,
                "build encode pipeline failed"
            );
            emit(SessionEvent::Failed(reason));
            return;
        }
    };
    let pipeline::EncodePipeline {
        pipeline: mut encode_pipe,
        transport,
        mut interpipesrc,
        mut resolution_lever,
    } = built;
    // The scale stage and the IDR that must follow a change are paired inside the lever.
    // Publish the capability BEFORE the first window can drain, so
    // `external_resize_supported` is present from the session's first sample.
    session_metrics.set_external_resize_supported(resolution_lever.stage().supported);
    // #489 (NVENC teardown UAF): under `QUASAR_NVENC_DEFER_TEARDOWN` the encode pipeline
    // is PARKED at teardown and destroyed only once the host holds no live encode lease.
    // The lease MUST be taken here, before the encode pipeline reaches READY/PLAYING and
    // NVENC is opened; it is released on return (Drop covers every exit path) and the last
    // lease out drains the parked pipelines. Keys on the EFFECTIVE encoder.
    let defer_encode_teardown = super::nvenc_defer::deferral_enabled(cfg.encoder);
    let _encode_lease = super::nvenc_defer::EncodeLease::acquire(defer_encode_teardown);
    if defer_encode_teardown {
        tracing::info!(
            "#489: deferred NVENC teardown active — this session's encode pipeline is \
             kept alive (~190 MiB VRAM) after the session ends, until the host has no \
             live encoders. Prevents the driver use-after-free that otherwise takes \
             down every session on the host. Opt out with QUASAR_NVENC_DEFER_TEARDOWN=0"
        );
    }
    // Bound after the lease so it drops first: on every return below, the audio pipeline
    // goes to NULL (#408) before the lease drains parked NVENC pipelines (#489).
    let mut transports = transport;
    transports
        .ownership
        .lock()
        .set_idle_enabled(!cfg.idle_timeout.is_zero());
    if let Err(reason) = start_encode_pipeline(
        &encode_pipe,
        &cfg,
        &shared_clock,
        shared_base,
        vulkan_contexts.as_ref(),
        cuda_ctx.as_ref(),
        va_ctx.as_ref(),
    ) {
        emit(SessionEvent::Failed(reason));
        stop_source(&mut current_source, &transports, res.launch());
        super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
        return;
    }
    emit(SessionEvent::Progress(
        "media pipeline ready; negotiating transport",
    ));
    // Teardown is the idempotent `audio_pipeline.finish()`, the one mechanism no exit
    // path can skip.
    transports.audio_pipeline.play();
    let Some(mut encode_bus) = encode_pipe.bus() else {
        tracing::error!(
            token = "runner-encode-bus-missing",
            "encode pipeline has no bus"
        );
        emit(SessionEvent::Failed("encode pipeline has no bus".into()));
        stop_source(&mut current_source, &transports, res.launch());
        super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
        transports.audio_pipeline.finish();
        return;
    };

    let mut running = false;
    let mut effective_media_sent = false;
    // On-demand observation, idle until a `session_capture` lands. The encoder handle is
    // resolved here and again after an adoption's encoder rebuild (amendment 59), the one
    // time the encode pipeline is replaced.
    let mut capture = Capture::new();
    let mut capture_encoder = encode_pipe
        .by_name(pipeline::VIDEO_ENCODER_NAME)
        .or_else(|| encode_pipe.by_name(pipeline::VULKAN_ENCODER_NAME));
    let mut running_since: Option<Instant> = None;
    // The session has streamed on some transport, counted anew from an adoption;
    // `Owned::ever_connected` is the owner's.
    let mut streamed = false;
    // When the video transport was last replaced for a new peer (#535), or adopted.
    let mut transport_since: Option<Instant> = None;
    // One debounce tracker for the session's lifetime, so a repeat marker across separate
    // bus-pump iterations is what trips the fail-closed path.
    let mut renderer_degrade_tracker = RendererDegradeTracker::default();
    // App-liveness is cadence-gated, never on the 100 ms POLL tick, to keep it off the hot
    // path.
    let mut liveness_cadence_at = Instant::now();
    // #484 gen-0 app-boot gate. `AppBooting` is the `running` report of any generation that
    // launches an app container; `AppPresented` latches the first genuine draw. Both are
    // single-shot.
    let mut app_boot_budget = cfg.app_boot_timeout;
    let mut app_boot_started_at: Option<Instant> = None;
    let mut app_presented_at: Option<Instant> = None;
    let mut needs_user_sent = None;
    let mut launch_state_sent = None;
    // Takes `res` rather than capturing it: a swap may give the session its launch helper.
    let cap_for = |res: &SessionResources, budget: Option<Duration>| {
        res.launch().map(|_| {
            super::launch_helper::reveal_cap(
                std::env::var("QUASAR_STEAM_REVEAL_CAP_SECS").ok(),
                budget,
            )
        })
    };
    let mut reveal_cap = cap_for(&res, app_boot_budget);
    let budgets = |app_boot, reveal_cap| SessionEvent::Budgets {
        app_boot,
        reveal_cap,
    };
    emit(budgets(app_boot_budget, reveal_cap));
    let mut app_boot = AppBootGate::new(reveal_cap, app_boot_budget);
    // Amendment 39 (#759): what this runtime is now and what it is doing.
    let mut active_session_id = session_id.clone();
    let mut kind = cfg.kind;
    let mut current_app = cfg.container.clone();
    // A play session's game exited and the session ended; the runtime waits for adoption.
    let mut held_since: Option<Instant> = None;
    let mut in_place: Option<(InPlaceStep, Option<super::container::ContainerSpec>)> = None;
    let mut progress = ProgressThrottle::default();
    let mut app_boot_counter_warned = false;
    let mut app_boot_last_wait_log = Instant::now();
    // #503: a `set-remote-description` webrtcbin refuses (e.g. the peer rejected the video
    // m-line because it cannot decode the negotiated codec) is only a webrtcbin WARN,
    // leaving the session `running` until the 300 s app-never-presented timeout. The
    // promise's change-func reports it here instead, drained on the `sig_in_rx` tick.
    let (srd_fail_tx, mut srd_fail_rx) =
        tokio::sync::mpsc::unbounded_channel::<RemoteDescriptionFailure>();
    // The other half of #503: an answer that APPLIED. Accepting an answer says nothing
    // about whether the peer accepted our media — a port-0 / `inactive` m-line is a refusal
    // inside a successful answer.
    let (srd_ok_tx, mut srd_ok_rx) =
        tokio::sync::mpsc::unbounded_channel::<RemoteDescriptionApplied>();
    // `encoder.stall`: output silence with a reason, evaluated on this loop's tick from the
    // two relaxed atomics the existing encode probes already stamp. No new probe, nothing
    // on a streaming thread (#270).
    let mut stall = encoder_stall::StallDetector::default();
    let stall_threshold = Duration::from_millis(encoder_stall::ENCODER_STALL_MS);
    // Sticky for one threshold window, so a stall beginning just after a not-negotiated
    // message still classifies as `negotiation` rather than as a throughput problem.
    let mut negotiation_seen_at: Option<Instant> = None;
    // Per-PC ICE ufrag of the last applied answer, so a re-answer can be told apart from
    // an ICE restart without keeping the SDP itself around.
    let mut last_ice_ufrag: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    'tick: loop {
        if stop.load(Ordering::Relaxed) {
            report_switches(&transports, running, &emit);
            emit(SessionEvent::Stopping);
            stop_source(&mut current_source, &transports, res.launch());
            super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
            transports.audio_pipeline.finish();
            emit(SessionEvent::Stopped {
                bytes_used: reported_bytes_used(&cfg, held_since.is_some(), &adopt_rx),
                detail: None,
            });
            return;
        }

        // Amendment 92 (#1005): a peer-rejoin grace holds the session after its peer's
        // `"input"` DataChannel association ended. A reload inside it clears the grace (a
        // new peer's transport replaces the old one); with no rejoin, the deadline ends
        // the session on the same clean peer-disconnect path as before.
        // Decided under the owner lock: a `hello` accepted before it clears the grace, and
        // one after it is refused.
        if transports.ownership.lock().grace_ends(Instant::now()) {
            tracing::warn!(
                token = "peer-rejoin-grace-expired",
                session_id = %session_id,
                "no peer rejoined inside the {}s peer-rejoin grace (amendment 92); ending the \
                 session cleanly",
                PEER_REJOIN_GRACE.as_secs()
            );
            report_switches(&transports, running, &emit);
            emit(SessionEvent::StoppingFor("client_disconnected"));
            stop_source(&mut current_source, &transports, res.launch());
            super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
            transports.audio_pipeline.finish();
            emit(SessionEvent::Stopped {
                bytes_used: compute_bytes_used(&cfg),
                detail: Some(PEER_DISCONNECT_DETAIL),
            });
            return;
        }

        // The player quit the Steam game (#726): a normal end, not a container exit (Steam
        // keeps running). One mutex read per 100 ms tick, so the end follows the helper's
        // 250 ms poll by at most one tick. With a `kind` on the assign the runtime is kept
        // for adoption (amendment 39); the viewer is told at once either way.
        let game_exited = in_place.is_none()
            && held_since.is_none()
            && (res.launch().is_some_and(|l| l.reports().game_exited())
                || forced_game_exit(&session_id));
        if game_exited && kind.is_some() && cfg.video_topology == VideoTopology::StreamOnly {
            tracing::info!(
                token = "launch-game-exited-held",
                "the Steam game exited; ending the session and keeping its runtime for adoption"
            );
            // No `stopping` first: the control plane parks only a session still `running` when
            // the held report arrives (agent-api.md §session_state `runtime_held`).
            // Before `Held`: the agent drops this session's trace events after it.
            report_switches(&transports, running, &emit);
            emit(SessionEvent::Signaling(SignalMsg::Bye));
            emit(SessionEvent::Held);
            held_since = Some(Instant::now());
            // The runtime is held for adoption: the peer-rejoin grace's deadline must never
            // tear it down (a new session that adopted it inside the grace would be killed).
            transports.ownership.lock().grace = None;
            app_boot_started_at = None;
            app_presented_at = None;
            if let Some(launch) = res.launch() {
                launch.mount().arm(None);
            }
        } else if game_exited {
            tracing::info!(
                token = "launch-game-exited",
                session_id = %session_id,
                "the Steam game exited; ending the session"
            );
            report_switches(&transports, running, &emit);
            stop_for_game_exit(&emit, &mut current_source, &transports, res.launch());
            super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
            transports.audio_pipeline.finish();
            emit(SessionEvent::Stopped {
                bytes_used: compute_bytes_used(&cfg),
                detail: Some(GAME_EXITED_DETAIL),
            });
            return;
        }

        while let Ok(req) = adopt_rx.try_recv() {
            let restreamed = req.restream.is_some();
            let rebuilt = req.restream.as_ref().is_some_and(|to| {
                to.codec != cfg.stream.codec || to.h264_profile != cfg.stream.h264_profile
            });
            if restreamed || req.retransport {
                let began = Instant::now();
                #[cfg(test)]
                {
                    let pause = RESTREAM_PAUSE_MS.load(Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(pause));
                }
                // What the compositor emits was fixed when it was built: a rebuild keeps the
                // source's transport fields, which `caps::source_caps` reads on a swap.
                let source = (cfg.webtransport, cfg.pyrowave);
                let mut moved = pyrowave_refused(&cfg, req.webtransport.as_ref());
                if let (Ok(()), Some(to)) = (&moved, &req.restream) {
                    moved = if rebuilt {
                        let sink = interpipesrc.property::<String>("listen-to");
                        rebuild_encode(
                            &cfg,
                            to,
                            req.webtransport.as_ref(),
                            &encode_pipe,
                            &transports,
                            &sink,
                            defer_encode_teardown,
                            &stop,
                            sig_tx.clone(),
                            &res,
                            &session_metrics,
                            (vulkan_contexts.as_ref(), cuda_ctx.as_ref(), va_ctx.as_ref()),
                            &diagnostic_tx,
                            &session_id,
                            (&shared_clock, shared_base),
                        )
                        .map(|(next, built, bus)| {
                            cfg = next;
                            (cfg.webtransport, cfg.pyrowave) = source;
                            encode_pipe = built.pipeline;
                            let mut fresh = built.transport;
                            fresh.inherit(&mut transports);
                            transports = fresh;
                            interpipesrc = built.interpipesrc;
                            resolution_lever = built.resolution_lever;
                            encode_bus = bus;
                            capture_encoder = encode_pipe
                                .by_name(pipeline::VIDEO_ENCODER_NAME)
                                .or_else(|| encode_pipe.by_name(pipeline::VULKAN_ENCODER_NAME));
                        })
                    } else {
                        transports
                            .restream(to)
                            .map_err(|(step, e)| RestreamFailure::new(step, format!("{e:#}")))
                    };
                }
                // Amendment 106 (d), after (a)–(c): on a rebuild, the new tail's. Not once the
                // runtime is stopping (the agent gave up, a drain): it attaches nothing under the
                // play id, and the adoption fails rather than commit with no sender.
                if moved.is_ok() && req.retransport {
                    moved = if stop.load(Ordering::Relaxed) {
                        Err(RestreamFailure::new(
                            "deadline",
                            "stopped before the transport move",
                        ))
                    } else {
                        transports.retransport(req.webtransport.as_ref())
                    };
                }
                match moved {
                    Ok(()) => {
                        // Size and fps stay as built: a swap builds its compositor, and
                        // the interpipe caps, from them. The lever and the display update
                        // move what is encoded.
                        if let Some(to) = &req.restream {
                            cfg.stream.bitrate_kbps = to.bitrate_kbps;
                            cfg.stream.codec = to.codec;
                            cfg.stream.h264_profile = to.h264_profile.clone();
                        }
                        let elapsed = began.elapsed();
                        let to = req.restream.as_ref().unwrap_or(&cfg.stream);
                        tracing::info!(
                            token = "runtime-adopt-restreamed",
                            elapsed_ms = elapsed.as_millis() as u64,
                            rebuild = rebuilt,
                            webtransport = req.webtransport.is_some(),
                            "adopted runtime moved to {:?} {}x{}@{} at {} kbit/s",
                            to.codec,
                            to.width,
                            to.height,
                            to.fps,
                            to.bitrate_kbps
                        );
                        // H10 before the manager can publish the adopting session's sender: a
                        // client served from the publish on must not be reset by this adoption,
                        // and its departure sees the adopting session's idle policy (D8).
                        transports
                            .ownership
                            .lock()
                            .set_idle_enabled(!req.idle_timeout.is_zero());
                        transports.adopted();
                        emit(SessionEvent::Restreamed(Ok(elapsed)));
                        // Wait for the manager's single commit decision (deadline -> relabel ->
                        // publish sender -> authorize) before emitting adopting reports or
                        // launching the helper.
                        let authorized = match &req.commit {
                            Some(decision) => decision.wait(&stop),
                            None => !stop.load(Ordering::Relaxed),
                        };
                        if !authorized {
                            stop.store(true, Ordering::Relaxed);
                            continue 'tick;
                        }
                        #[cfg(test)]
                        {
                            let pause = ADOPT_POST_AUTH_PAUSE_MS.load(Ordering::Relaxed);
                            if pause > 0 {
                                std::thread::sleep(Duration::from_millis(pause));
                            }
                        }
                    }
                    Err(failure) => {
                        emit(SessionEvent::Restreamed(Err(failure)));
                        // Torn down as a declined runtime: the stop path's terminal report
                        // goes out under the adopted id (the agent has not re-labelled).
                        // Nothing else of this tick runs against the released pipeline.
                        stop.store(true, Ordering::Relaxed);
                        continue 'tick;
                    }
                }
            }
            let now = Instant::now();
            held_since = None;
            if in_place.take().is_some() {
                tracing::info!(
                    token = "runtime-adopted-swap-dropped",
                    "an in-place swap was still pending on the adopted runtime; dropped"
                );
            }
            active_session_id = req.session_id;
            transports.session_id.clone_from(&active_session_id);
            kind = req.kind;
            cfg.idle_timeout = req.idle_timeout;
            transports
                .ownership
                .lock()
                .set_idle_enabled(!cfg.idle_timeout.is_zero());
            cfg.app_boot_timeout = req.app_boot_timeout;
            app_boot_budget = req.app_boot_timeout;
            reveal_cap = cap_for(&res, app_boot_budget);
            emit(budgets(app_boot_budget, reveal_cap));
            current_app = req.container;
            follow_app(&mut current_source, &res, current_app.as_ref());
            tracing::info!(
                token = "runtime-adopted",
                kind = ?req.kind,
                "runtime adopted by a new session"
            );
            // The adopting session starts here: its reports, its clocks, its first offer.
            emit(SessionEvent::Starting);
            let mount = res.launch().map(|l| l.mount().clone());
            // The first offer decides on `expects_app_container()`, this on the launch
            // helper: an adopted runtime boots its app only through the helper, which
            // exists only for a generation with a container spec (`LaunchSocket::open`).
            emit(running_report(mount.is_some(), req.kind));
            emit(SessionEvent::EffectiveMedia(effective_media_snapshot(
                &cfg,
                &encode_pipe,
                &interpipesrc,
            )));
            // Already reported for this session: the restart offer below must not again.
            running = true;
            effective_media_sent = true;
            running_since = Some(now);
            transport_since = Some(now);
            streamed = false;
            if !(restreamed || req.retransport) {
                transports.adopted();
            }
            app_boot_started_at = None;
            app_presented_at = None;
            if req.kind == Some(SessionKind::Parked) {
                if let Some(mount) = mount {
                    mount.arm(None);
                }
                continue;
            }
            let Some(mount) = mount else {
                let reason = "the adopted runtime has no launch helper to start the game";
                tracing::error!(token = "runtime-adopted-without-helper", "{reason}");
                report_switches(&transports, running, &emit);
                emit(SessionEvent::Failed(reason.to_string()));
                stop_source(&mut current_source, &transports, res.launch());
                super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                transports.audio_pipeline.finish();
                return;
            };
            match current_app
                .as_ref()
                .and_then(|app| super::launch_helper::appid_from_env(&app.env))
            {
                Some(appid) => {
                    mount.arm(Some(appid));
                    mount.send(HelperCommand::Launch(appid));
                }
                None => {
                    mount.arm(Some(STEAM_CLIENT_APPID));
                    mount.send(HelperCommand::BigPicture);
                }
            }
            app_boot_started_at = Some(now);
            app_boot_last_wait_log = now;
            app_boot = AppBootGate::new(reveal_cap, app_boot_budget);
            progress = ProgressThrottle::default();
            // A fresh offer per PC for the new viewer, as `restart_ice` gets; a transport that
            // negotiated with the ended session's viewer is replaced on the answer (#535).
            transports.forget_restarts();
            for pc in [PcId::Video, PcId::Audio] {
                if pc == PcId::Audio && transports.audio_webrtc.is_none() {
                    continue;
                }
                // A restream's new video transport, and a rebuild's new transports, offer
                // on their own.
                if restreamed && (pc == PcId::Video || rebuilt) {
                    continue;
                }
                let restart = SignalMsg::RestartIce { pc: Some(pc) };
                if let Err(e) =
                    transports.inbound(restart, &sig_tx, Some(&srd_fail_tx), Some(&srd_ok_tx))
                {
                    tracing::warn!(
                        token = "runtime-adopted-offer-failed",
                        "{pc} PC: no fresh offer for the adopting session: {e:#}"
                    );
                }
            }
        }

        // Outbound signaling (offer/ICE) to the control-plane relay; the first offer means
        // live. The running-transition is single-shot via the `!running` guard, and
        // `AppSource::first_frame` is an idempotent `AtomicBool` store rather than a
        // one-shot promise, so there is no double-satisfy crash path.
        while let Ok(msg) = sig_rx.try_recv() {
            if !transports.offer_leaves(&msg) {
                continue;
            }
            if matches!(msg, SignalMsg::Offer { .. }) && !running {
                running = true;
                running_since = Some(Instant::now());
                let report = running_report(current_source.expects_app_container(), kind);
                if matches!(report, SessionEvent::AppBooting) {
                    app_boot_started_at = Some(Instant::now());
                    app_boot_last_wait_log = Instant::now();
                    tracing::info!(
                        session_id = %session_id,
                        "app boot: container {} started; waiting for its first presented frame (gen {gen})",
                        app_container_name(&session_id, gen)
                    );
                }
                emit(report);
                if !effective_media_sent {
                    emit(SessionEvent::EffectiveMedia(effective_media_snapshot(
                        &cfg,
                        &encode_pipe,
                        &interpipesrc,
                    )));
                    effective_media_sent = true;
                    // Emit the audio-degradation trace event here, not at detection: the
                    // control plane drops an `agent_trace_event` for a session not yet
                    // owned+running (`AgentTraceEventAllowed`), and the sidecar failure
                    // happens during resource prepare, long before the first offer.
                    if let Some(reason) = cfg.audio_degraded_reason.as_deref() {
                        diagnostic_tx.try_emit(
                            session_id.clone(),
                            TraceEvent {
                                ts_unix_ms: now_unix_ms(),
                                event: "audio.degraded",
                                payload: serde_json::json!({
                                    "reason": reason,
                                    "required": cfg.audio_required,
                                }),
                            },
                        );
                    }
                }
                // Outside the `effective_media_sent` latch: `session.effective_media` is a
                // one-shot by contract, this event is re-emitted on every later
                // renegotiation (rung step, scale rebuild, source swap).
                emit(SessionEvent::Trace {
                    event: "caps.negotiated",
                    payload: caps_negotiated_payload(
                        pipeline::trigger::LAUNCH,
                        &encode_pipe,
                        encode_size,
                        cfg.stream.fps,
                    ),
                });
            }
            emit(SessionEvent::Signaling(msg));
        }

        // After the offer above, so a `hello` that beat it is reported behind `running`.
        report_switches(&transports, running, &emit);

        // Apply-only: the agent loop already validated the numbers. See
        // `apply_display_update`.
        while let Ok(req) = display_rx.try_recv() {
            apply_display_update(
                &current_source,
                &req,
                &mut current_render,
                &mut current_ui_scale,
                encode_size,
                &session_metrics,
                Some(&resolution_lever),
            );
        }

        // `encoder.stall` — see `session::encoder_stall`. Only while running: before the
        // first offer a "stall" is pre-roll, not a fault.
        if let Some(since_running) = running_since {
            let now = Instant::now();
            let (since_in, since_out) = session_metrics.encode_flow(now);
            let negotiation = negotiation_seen_at.is_some_and(|t| t.elapsed() < stall_threshold);
            stall.observe(since_out, since_running.elapsed());
            if let Some(ev) = stall.poll(
                stall_threshold,
                since_in,
                since_out,
                since_running.elapsed(),
                negotiation,
            ) {
                let payload = match ev {
                    encoder_stall::StallEvent::Detected { reason, since_ms } => {
                        tracing::warn!(
                            token = "encoder-stall",
                            session_id = %session_id,
                            "encoder-stall: no encoder output for {since_ms} ms (reason={}) —                              {}",
                            reason.as_str(),
                            match reason {
                                encoder_stall::StallReason::NoOutput =>
                                    "frames are still reaching the encoder; the encoder itself                                      has stopped producing",
                                encoder_stall::StallReason::InputStarved =>
                                    "the encoder is being fed nothing — look upstream                                      (compositor / interpipe / app), not at the encoder",
                                encoder_stall::StallReason::Negotiation =>
                                    "a caps/not-negotiated message was on the encode bus —                                      the graph cannot agree a format",
                            }
                        );
                        serde_json::json!({
                            "phase": "detected",
                            "reason": reason.as_str(),
                            "since_ms": since_ms,
                        })
                    }
                    encoder_stall::StallEvent::Recovered { reason, stalled_ms } => {
                        tracing::info!(
                            session_id = %session_id,
                            "encoder-stall: recovered after {stalled_ms} ms (reason={})",
                            reason.as_str()
                        );
                        serde_json::json!({
                            "phase": "recovered",
                            "reason": reason.as_str(),
                            "stalled_ms": stalled_ms,
                        })
                    }
                };
                emit(SessionEvent::Trace {
                    event: "encoder.stall",
                    payload,
                });
            }
        }

        // `caps.negotiated` after a live renegotiation. The completion probe (a streaming
        // thread) parked only a `&'static str`; all graph reading must happen here on the
        // 100 ms tick, never behind a pad probe (#270).
        if let Some(trigger) = resolution_lever.renegotiation().take() {
            emit(SessionEvent::Trace {
                event: "caps.negotiated",
                payload: caps_negotiated_payload(
                    trigger,
                    &encode_pipe,
                    encode_size,
                    cfg.stream.fps,
                ),
            });
        }

        // Arm anything the agent loop admitted, then advance the in-flight capture. Both
        // must run on THIS thread, never on a streaming thread or behind a pad probe
        // (#270).
        while let Ok(req) = capture_rx.try_recv() {
            if let Err(why) = capture.arm(req, &session_metrics) {
                // Only reachable if the slot reservation and the runner disagree. Fail
                // open: warn and carry on, never fail the session over observability.
                tracing::warn!(
                    token = "capture-arm-failed",
                    session_id = %session_id,
                    "session_capture could not be armed: {}",
                    why.as_str()
                );
            }
        }
        if capture.is_active() {
            let ctx = CaptureCtx {
                encode_pipe: &encode_pipe,
                encoder: capture_encoder.as_ref(),
                metrics: &session_metrics,
                stage: capture_stage_snapshot(
                    &resolution_lever,
                    encode_size,
                    current_render,
                    Some(current_ui_scale),
                    current_source.ring_depth(),
                ),
            };
            if let Some(report) = capture.poll(&ctx) {
                match report.error {
                    None => tracing::info!(
                        session_id = %session_id,
                        capture_id = %report.capture_id,
                        kind = report.kind,
                        bytes = report.compressed_bytes,
                        duration_ms = report.duration_ms,
                        "session_capture complete"
                    ),
                    Some(err) => tracing::warn!(
                        token = "capture-finished-with-error",
                        session_id = %session_id,
                        capture_id = %report.capture_id,
                        kind = report.kind,
                        bytes = report.compressed_bytes,
                        duration_ms = report.duration_ms,
                        "session_capture finished with error: {err}"
                    ),
                }
                emit(SessionEvent::Capture {
                    event: report.event,
                    payload: report.payload,
                });
            }
        }

        // Before the inbound answers: a WebRTC peer accepted after the WebTransport client
        // must not have its new transport muted.
        transports.take_from_webrtc(&sig_tx);

        // Inbound relay signaling (answer/ICE from the browser). A held runtime has no
        // viewer, and any queued message addressed to a previous session on this runtime is
        // dropped before apply (#1781).
        while let Ok(RelaySignal {
            session_id: relay_sid,
            msg,
            attachment_id,
            connection,
        }) = sig_in_rx.try_recv()
        {
            if held_since.is_some() {
                continue;
            }
            if relay_sid != active_session_id {
                tracing::info!(
                    token = "signaling-stale-session-dropped",
                    relay_session_id = %relay_sid,
                    active_session_id = %active_session_id,
                    "dropped queued signaling from a previous session on this runtime"
                );
                continue;
            }
            match transports.inbound_from(
                msg,
                attachment_id.as_deref(),
                &connection,
                &sig_tx,
                Some(&srd_fail_tx),
                Some(&srd_ok_tx),
            ) {
                Ok(None) => {}
                // The idle reap watches the new video transport, which has yet to connect.
                Ok(Some(PcId::Video)) => {
                    // Amendment 92 (#1005): a reload inside the peer-rejoin grace attached
                    // a new peer, so the session continues on the same id and stream.
                    transports.ownership.lock().new_transport();
                    transport_since = Some(Instant::now());
                }
                Ok(Some(PcId::Audio)) => {}
                Err(e) => {
                    let reason = format!("replace video transport for a new peer: {e:#}");
                    tracing::error!(
                        token = "runner-transport-replace-failed",
                        reason = %reason,
                        "video transport replacement failed"
                    );
                    report_switches(&transports, running, &emit);
                    emit(SessionEvent::Failed(reason));
                    stop_source(&mut current_source, &transports, res.launch());
                    super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                    transports.audio_pipeline.finish();
                    return;
                }
            }
        }
        // After the inbound answers: one already queued ends its exchange, not the bound.
        if held_since.is_none() {
            transports.expire_restarts(
                Instant::now(),
                &sig_tx,
                Some(&srd_fail_tx),
                Some(&srd_ok_tx),
            );
            for payload in transports.fingerprint_reports(Instant::now()) {
                diagnostic_tx.try_emit(
                    session_id.clone(),
                    TraceEvent {
                        ts_unix_ms: now_unix_ms(),
                        event: "webrtc.remote_description_failed",
                        payload,
                    },
                );
            }
        }

        // `sdp.answer_applied`: what the peer agreed to, per applied answer. Parsing runs
        // on the supervision tick; the promise's change-func only handed over the text.
        while let Ok(applied) = srd_ok_rx.try_recv() {
            let pc = applied.pc.to_string();
            let answer = crate::session::sdp_answer::parse_answer(&applied.sdp);
            let rejected = answer.rejected_count();
            let ufrag_changed = answer.ice_ufrag.as_ref().map(|u| {
                let changed = last_ice_ufrag.get(&pc).is_some_and(|prev| prev != u);
                last_ice_ufrag.insert(pc.clone(), u.clone());
                changed
            });
            let m_lines: Vec<serde_json::Value> = answer
                .m_lines
                .iter()
                .map(|m| {
                    serde_json::json!({
                        "mid": m.mid,
                        "kind": m.kind,
                        "codec": m.codec,
                        "port": m.port,
                        "direction": m.direction,
                        "rejected": m.rejected,
                    })
                })
                .collect();
            let mut payload = serde_json::json!({
                "pc": pc,
                "m_lines": m_lines,
                "rejected_count": rejected,
            });
            if let Some(changed) = ufrag_changed {
                payload["ice_ufrag_changed"] = serde_json::Value::Bool(changed);
            }
            if applied.pc == PcId::Video
                && transports.is_replacement(PcId::Video)
                && answer
                    .m_lines
                    .iter()
                    .any(|m| m.kind == "video" && m.rejected)
            {
                tracing::warn!(
                    token = "transport-replacement-video-refused",
                    session_id = %session_id,
                    "the peer taking the session over refused the video m-line; that \
                     takeover is abandoned and the session keeps running"
                );
                abandon_takeover(&sig_tx, PcId::Video);
            }
            if rejected > 0 {
                // Names the codec: "an m-line was rejected" is the symptom, "the peer will
                // not take h265" is the cause.
                tracing::warn!(
                    token = "sdp-mline-rejected",
                    session_id = %session_id,
                    pc = %pc,
                    "sdp-mline-rejected: the peer ACCEPTED the answer but refused {rejected}                      m-line(s) [{}] — that media will never flow on this PeerConnection.                      A headless/Linux Chrome peer always refuses h265 (hardware-decode                      gated, see docs/testing-bench-mode.md); this is not an encoder stall.",
                    answer.rejected_codecs().join(", ")
                );
            }
            emit(SessionEvent::Trace {
                event: "sdp.answer_applied",
                payload,
            });
        }

        // #503: fail fast on a REJECTED remote description on either PC; that
        // PeerConnection will never carry media and waiting out the timeout hides the
        // cause. A DUPLICATE answer is not terminal: it is normal on the ICE-restart path
        // (the control plane replays the buffered offer to a reconnecting client), and
        // failing on it killed every `qses matrix` reconnect. Drained in a loop, not once
        // per tick, so a duplicate cannot queue the second PC's event behind it.
        while let Ok(failure) = srd_fail_rx.try_recv() {
            if held_since.is_some() {
                continue;
            }
            // Emit the trace event BEFORE any terminal state: the control plane drops an
            // `agent_trace_event` for a session no longer running on this host. The lanes
            // differ, so this ordering is only real via the agent loop's pre-terminal
            // flush (`agent::flush_pending_diagnostics`); do not reorder without reading
            // it.
            diagnostic_tx.try_emit(
                session_id.clone(),
                TraceEvent {
                    ts_unix_ms: now_unix_ms(),
                    event: "webrtc.remote_description_failed",
                    payload: serde_json::json!({
                        "pc": failure.pc.to_string(),
                        "reason": failure.reason,
                        "kind": failure.kind.as_str(),
                        "benign": failure.kind.is_benign(),
                    }),
                },
            );
            if failure.kind.is_benign() {
                tracing::warn!(
                    token = "webrtc-duplicate-answer",
                    session_id = %session_id,
                    pc = %failure.pc,
                    kind = failure.kind.as_str(),
                    "webrtc: ignoring a duplicate remote answer: {}",
                    failure.reason
                );
                continue;
            }
            let reason = pipeline::remote_description_failure_reason(failure.pc, &failure.reason);
            // On a replacement the takeover is lost, not the session: it has streamed,
            // and a second device that cannot take it (a browser without the session's
            // codec answers like this) must not cost the app that is running. The
            // transport stays as an abandoned one; the next peer gets its own.
            if transports.is_replacement(failure.pc) {
                tracing::warn!(
                    token = "transport-replacement-answer-rejected",
                    session_id = %session_id,
                    pc = %failure.pc,
                    "the peer taking the session over sent an answer the host cannot \
                     apply; that takeover is abandoned and the session keeps running: \
                     {reason}"
                );
                abandon_takeover(&sig_tx, failure.pc);
                continue;
            }
            tracing::error!(
                token = "webrtc-set-remote-failed",
                session_id = %session_id,
                pc = %failure.pc,
                "webrtc: set-remote-description failed — failing session: {reason}"
            );
            report_switches(&transports, running, &emit);
            emit(SessionEvent::Failed(reason));
            stop_source(&mut current_source, &transports, res.launch());
            super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
            transports.audio_pipeline.finish();
            return;
        }

        // Swap: bring up the new compositor, stop the outgoing app and wait for it to
        // exit, launch the replacement, wait for it to present, then re-point the encoder
        // and drop the old source. The encode pipeline and the browser's transport stay
        // untouched on the old compositor until the single `listen-to` switch, so they are
        // never starved and never renegotiate. `SwapDone` is not emitted until the new app
        // is on screen (`perform_swap`), which is the client's reveal signal.
        while let Ok(mut req) = swap_rx.try_recv() {
            // The session has ended; the control plane's unresolved-swap limit answers it.
            if held_since.is_some() {
                tracing::info!(
                    token = "swap-on-held-runtime-dropped",
                    "a swap reached a runtime whose session just ended; dropped"
                );
                continue;
            }
            if in_place.is_some() {
                tracing::warn!(
                    token = "swap-during-in-place-swap",
                    "a swap arrived while an in-place swap is running; it is dropped"
                );
                continue;
            }
            inherit_session_tools(current_app.as_ref(), &mut req);
            let reports = res
                .launch()
                .map(super::launch_helper::LaunchSocket::reports);
            if let Some((from, to)) = in_place_plan(current_app.as_ref(), &req, reports) {
                emit(SessionEvent::Swapping);
                if app_boot_started_at.is_some() && app_boot.end_for_swap() {
                    app_presented_at = Some(Instant::now());
                }
                if let Some(launch) = res.launch() {
                    launch.mount().send(HelperCommand::Quit(from));
                }
                tracing::info!(
                    token = "swap-in-place",
                    "in-place swap: quitting Steam app {from} for {to}"
                );
                in_place = Some((
                    InPlaceStep::Quitting {
                        from,
                        to,
                        since: Instant::now(),
                    },
                    req.container,
                ));
                continue;
            }
            if req.in_place {
                tracing::info!(
                    token = "swap-in-place-declined",
                    "in-place swap not possible (no connected launch helper, or the apps \
                     differ beyond STEAM_STARTUP_FLAGS); swapping the container"
                );
            }
            // The helper is opened only for a session that starts on a Steam game. One that
            // started on another app (a desktop) gets it for the first Steam game it swaps
            // to, so that game's start-up is held like a launch's (#1241) and later
            // game-to-game swaps can go in place.
            if res.launch().is_none()
                && req
                    .container
                    .as_ref()
                    .and_then(|c| super::launch_helper::appid_from_env(&c.env))
                    .is_some()
            {
                res.set_launch(super::launch_helper::LaunchSocket::open(
                    &cfg.runtime_dir,
                    &session_id,
                    req.container.as_ref().map(|c| &c.env),
                    false,
                    session_metrics.clone(),
                    diagnostic_tx.clone(),
                ));
                reveal_cap = cap_for(&res, app_boot_budget);
                emit(budgets(app_boot_budget, reveal_cap));
            }
            let next_app = req.container.clone();
            gen += 1;
            emit(SessionEvent::Swapping);
            needs_user_sent = None;
            launch_state_sent = None;
            if app_boot_started_at.is_some() && app_boot.end_for_swap() {
                app_presented_at = Some(Instant::now());
                tracing::info!(
                    session_id = %session_id,
                    "app boot: a swap started before the app was revealed; the boot wait \
                     ends here and the stream is shown"
                );
            }
            let from_image = cfg.container.as_ref().map(|c| c.image.clone());
            let to_image = req.container.as_ref().map(|c| c.image.clone());
            match perform_swap(
                &cfg,
                &session_id,
                gen,
                &res,
                &interpipesrc,
                &mut current_source,
                req,
                &shared_clock,
                shared_base,
                cuda_ctx.as_ref(),
                va_ctx.as_ref(),
                vulkan_contexts.as_ref(),
                session_metrics.clone(),
                (current_render, current_ui_scale),
                &stop,
                &emit,
            ) {
                // No `SwapDone`, no rollback: the stop path at the top of the tick ends it.
                Ok(SwapOutcome::Stopped) => continue 'tick,
                Ok(SwapOutcome::Done) => {
                    emit(SessionEvent::SwapDone);
                    current_app = next_app;
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    let mut payload = serde_json::json!({});
                    if let Some(from) = from_image {
                        payload["from_app"] = serde_json::Value::String(from);
                    }
                    if let Some(to) = to_image {
                        payload["to_app"] = serde_json::Value::String(to);
                    }
                    diagnostic_tx.try_emit(
                        session_id.clone(),
                        TraceEvent {
                            ts_unix_ms: ts,
                            event: "pipeline.source_swapped",
                            payload,
                        },
                    );
                    // The encode pipeline is not rebuilt, but upstream caps can change with
                    // the generation, so re-state what the branch agreed.
                    emit(SessionEvent::Trace {
                        event: "caps.negotiated",
                        payload: caps_negotiated_payload(
                            pipeline::trigger::SOURCE_SWAP,
                            &encode_pipe,
                            encode_size,
                            cfg.stream.fps,
                        ),
                    });
                }
                // A `fatal` failure means the previous app could not be brought back, so
                // the session is a live compositor with nothing in it: end it with the
                // real reason rather than report a rollback that did not happen.
                Err(failure) if failure.fatal => {
                    tracing::error!(
                        token = "runner-swap-fatal-failed",
                        reason = %failure.reason,
                        "swap failed fatally; ending session"
                    );
                    report_switches(&transports, running, &emit);
                    emit(SessionEvent::Failed(failure.reason));
                    stop_source(&mut current_source, &transports, res.launch());
                    super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                    transports.audio_pipeline.finish();
                    return;
                }
                Err(failure) => emit(SessionEvent::SwapRolledBack(failure.reason)),
            }
        }

        if let Some((step, _)) = in_place.as_mut() {
            let reports = res
                .launch()
                .map(super::launch_helper::LaunchSocket::reports)
                .unwrap_or_default();
            match step.advance(Instant::now(), reports) {
                InPlaceAction::Wait => {}
                InPlaceAction::Launch(to) => {
                    if let Some(launch) = res.launch() {
                        launch.mount().arm(Some(to));
                        launch.mount().send(HelperCommand::Launch(to));
                    }
                }
                InPlaceAction::Done => {
                    current_app = in_place.take().and_then(|(_, app)| app);
                    follow_app(&mut current_source, &res, current_app.as_ref());
                    emit(SessionEvent::SwapDone);
                    diagnostic_tx.try_emit(
                        session_id.clone(),
                        TraceEvent {
                            ts_unix_ms: now_unix_ms(),
                            event: "pipeline.source_swapped",
                            payload: serde_json::json!({ "in_place": true }),
                        },
                    );
                    let now = Instant::now();
                    app_boot_started_at = Some(now);
                    app_presented_at = None;
                    app_boot_last_wait_log = now;
                    app_boot = AppBootGate::new(reveal_cap, app_boot_budget);
                    progress = ProgressThrottle::default();
                    emit(SessionEvent::AppBooting);
                }
                InPlaceAction::Fail(reason) => {
                    tracing::error!(
                        token = "swap-in-place-failed",
                        reason,
                        "in-place swap failed: {reason}; the session ends"
                    );
                    report_switches(&transports, running, &emit);
                    stop_for_game_exit(&emit, &mut current_source, &transports, None);
                    super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                    transports.audio_pipeline.finish();
                    emit(SessionEvent::Stopped {
                        bytes_used: compute_bytes_used(&cfg),
                        detail: Some(GAME_EXITED_DETAIL),
                    });
                    return;
                }
            }
        }

        // The failure note and the idle reap, decided under the owner lock against the owner
        // as it is now (#1781). A parked or held runtime has no viewer to wait for, and
        // neither does a session inside its peer-rejoin grace (amendment 92): that grace owns
        // its own deadline.
        // Amendment 111 H5. Emitted outside the owner lock: the event lane can block.
        let mut reports = Vec::new();
        let reaped = held_since.is_none().then(|| {
            let now = Instant::now();
            let readings = transports.readings(now);
            let ownership = transports.ownership.clone();
            let mut own = ownership.lock();
            transports.note_failed_transports(&mut own, &readings, now);
            reports = own.due_reports();
            let since = running_since
                .filter(|_| own.grace.is_none() && kind != Some(SessionKind::Parked))?;
            let ice = readings.0.ice;
            let link = own.link(transports.video.id, client_link(ice, own.ever_connected));
            own.fold(link, now);
            streamed |= own.has_connected(transports.video.id, ice_is_connected(ice));
            // #484: charge the never-connected window from the app-presented instant, not
            // the first offer — a cold app boot is 30–50 s. Appless sessions keep the old
            // clock. A replaced transport gets the whole window to connect, from its own
            // start, unless the video transport failed.
            let running_for = app_presented_at
                .unwrap_or(since)
                .max(transport_since.unwrap_or(since))
                .elapsed();
            let booting = app_boot_started_at.is_some() && app_presented_at.is_none();
            let unhealthy_for = own.lost_since.map(|u| now.saturating_duration_since(u));
            let reason = idle_reap_reason(
                cfg.idle_timeout,
                running_for,
                own.ever_connected,
                unhealthy_for,
                booting,
                own.deadline.is_some(),
            )?;
            let age = own
                .deadline
                .map(|d| now.saturating_duration_since(d))
                .or(unhealthy_for)
                .unwrap_or(running_for);
            own.fire_idle_reap(age, "idle_timeout", reason);
            Some((reason, own.ever_connected, running_for))
        });
        for (pc, to) in reports {
            tracing::info!(
                token = "transport-failed-reported",
                "{pc} PC: ICE failed; told attachment {}",
                to.attachment_id
            );
            emit(SessionEvent::TransportFailed { pc, to });
        }
        if let Some((reason, ever_connected, running_for)) = reaped.flatten() {
            tracing::warn!(
                token = "session-teardown-summary",
                session_id = %session_id,
                "session teardown: reason={reason} ever_connected={streamed} \
                 transport_connected={ever_connected} running_for={}s app_presented={}",
                running_for.as_secs(),
                app_presented_at.is_some()
            );
            report_switches(&transports, running, &emit);
            emit(if streamed {
                SessionEvent::StoppingFor("idle_timeout")
            } else {
                SessionEvent::StoppingUnconnected
            });
            stop_source(&mut current_source, &transports, res.launch());
            super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
            transports.audio_pipeline.finish();
            // A session that streamed and then went idle is an ended session (the
            // takeover-abandoned path leaves it to this reap), not a fault.
            if streamed {
                tracing::warn!(
                    token = "runner-idle-reap-after-stream",
                    reason = %reason,
                    "session ended via idle reap (it had streamed)"
                );
            } else {
                tracing::error!(
                    token = "runner-idle-reap-failed",
                    reason = %reason,
                    "session ended via idle reap (it never streamed)"
                );
            }
            report_switches(&transports, running, &emit);
            emit(idle_reap_end(streamed, reason));
            return;
        }

        // Pump the current source's bus (non-blocking): launch its container on the
        // Wayland-socket announcement. A source error fails the session, and so does a
        // renderer-degraded Warning when hardware rendering is required.
        if let Some(sbus) = current_source.bus() {
            while let Some(m) = sbus.pop() {
                current_source.on_bus_message(&m);
                match m.view() {
                    gst::MessageView::Error(err) => {
                        // DEVICE_LOST can also surface on the source (compositor) bus;
                        // classify it the same way so it fails per-session with the
                        // recognizable reason.
                        let debug_text = format!("{:?}", err.debug());
                        let reason = if vulkan_fault::is_device_lost(&format!(
                            "{} {debug_text}",
                            err.error()
                        )) {
                            vulkan_fault::device_lost_reason(&err.error().to_string(), &debug_text)
                        } else {
                            format!("source pipeline error: {} ({:?})", err.error(), err.debug())
                        };
                        tracing::error!(
                            token = "runner-source-bus-error",
                            reason = %reason,
                            "source pipeline bus error"
                        );
                        report_switches(&transports, running, &emit);
                        emit(SessionEvent::Failed(reason));
                        stop_source(&mut current_source, &transports, res.launch());
                        super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                        transports.audio_pipeline.finish();
                        return;
                    }
                    gst::MessageView::Warning(warn) => {
                        if let Some(reason) =
                            renderer_degraded_failure(warn, &mut renderer_degrade_tracker)
                        {
                            tracing::error!(
                                token = "runner-renderer-degraded-failed",
                                reason = %reason,
                                "renderer degraded; failing session"
                            );
                            report_switches(&transports, running, &emit);
                            emit(SessionEvent::Failed(reason));
                            stop_source(&mut current_source, &transports, res.launch());
                            super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                            transports.audio_pipeline.finish();
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }
        // #378: a container-launch failure (e.g. bad image tag) never posts a gst bus
        // Error — the compositor keeps running empty and the session would sit `running`
        // forever. Fail closed like the source-error arm above.
        if let Some(err) = current_source.take_launch_error() {
            tracing::error!(
                token = "runner-container-launch-failed",
                error = %err,
                "container launch failed"
            );
            report_switches(&transports, running, &emit);
            emit(SessionEvent::Failed(format!(
                "container launch failed: {err}"
            )));
            stop_source(&mut current_source, &transports, res.launch());
            super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
            transports.audio_pipeline.finish();
            return;
        }

        // #484 gen-0 app-presented watcher (`AppBootGate`, the swap path's gate).
        // `app_has_presented()` alone will NOT do: #487.
        if let Some(boot_started) = app_boot_started_at {
            if app_presented_at.is_none() {
                // Order matters: commits first, then frames — see `swap_source_ready`.
                let commits = current_source.app_surface_commits();
                let frames = current_source.sink_frames();
                if commits.is_none() && !app_boot_counter_warned {
                    app_boot_counter_warned = true;
                    tracing::warn!(
                        token = "appboot-no-surface-commits",
                        "app boot: this compositor build does not export 'app-surface-commits' — \
                         revealing on the compositor's own first frame instead, which can happen \
                         before the app has drawn (rebuild the image from the Quasar \
                         gst-wayland-display fork)"
                    );
                }
                let reports = res
                    .launch()
                    .map(super::launch_helper::LaunchSocket::reports)
                    .unwrap_or_default();
                if let Some(percent) = progress.next(Instant::now(), reports.shader_percent) {
                    emit(SessionEvent::LaunchProgress(percent));
                }
                if reports.needs_user != needs_user_sent {
                    needs_user_sent = reports.needs_user;
                    emit(SessionEvent::NeedsUser(needs_user_sent));
                }
                if reports.launch_state != launch_state_sent {
                    launch_state_sent = reports.launch_state;
                    emit(SessionEvent::LaunchState(launch_state_sent));
                }
                match app_boot.tick(Instant::now(), boot_started, commits, frames, reports) {
                    AppBootStep::Held => tracing::info!(
                        session_id = %session_id,
                        "app boot: first frame after {} ms; holding the reveal for the game \
                         (cap {}s)",
                        boot_started.elapsed().as_millis(),
                        reveal_cap.unwrap_or_default().as_secs()
                    ),
                    AppBootStep::Present(reveal) => {
                        let elapsed = boot_started.elapsed();
                        app_presented_at = Some(Instant::now());
                        emit(SessionEvent::Revealed(reveal));
                        emit(SessionEvent::AppPresented);
                        tracing::info!(
                            session_id = %session_id,
                            reveal,
                            "app boot: app presented its first frame after {} ms \
                             (app_surface_commits={}, sink_frames={frames}, gen={gen})",
                            elapsed.as_millis(),
                            commits.unwrap_or(0)
                        );
                    }
                    AppBootStep::NeverPresented => {
                        // Bounded, so the reaper exemption above can never become an
                        // unkillable session, and the verdict names the app instead of a mute
                        // idle reap.
                        let budget_secs = app_boot_budget.map(|b| b.as_secs()).unwrap_or(0);
                        tracing::error!(
                            token = "appboot-never-presented",
                            session_id = %session_id,
                            "app boot: FAILED — no frame within {budget_secs}s; \
                             failing session as {REASON_APP_NEVER_PRESENTED}"
                        );
                        report_switches(&transports, running, &emit);
                        emit(SessionEvent::AppFailed {
                            reason: format!(
                                "app produced no frame within {budget_secs}s of container start"
                            ),
                            reason_code: REASON_APP_NEVER_PRESENTED,
                            app_log_tail: current_source.app_log_tail(),
                        });
                        stop_source(&mut current_source, &transports, res.launch());
                        super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                        transports.audio_pipeline.finish();
                        return;
                    }
                    AppBootStep::Wait => {
                        if app_boot.drawn_at.is_none()
                            && app_boot_last_wait_log.elapsed() >= APP_BOOT_WAIT_LOG_INTERVAL
                        {
                            app_boot_last_wait_log = Instant::now();
                            tracing::info!(
                                session_id = %session_id,
                                "app boot: app has not presented after {} ms; still waiting \
                                 (budget {}s)",
                                boot_started.elapsed().as_millis(),
                                app_boot_budget.map(|b| b.as_secs()).unwrap_or(0)
                            );
                        }
                    }
                }
            }
        }

        // App-liveness on a 5 s cadence, aligned with the metrics heartbeat.
        if liveness_cadence_at.elapsed() >= Duration::from_secs(5) {
            liveness_cadence_at = Instant::now();
            if let Some(status) = current_source.take_container_exit() {
                // Its helper went with it: a stale `game_running` must not hold the end (#742).
                if let Some(launch) = res.launch() {
                    launch.mount().mute();
                }
                let policy = current_source.exit_policy();
                // Read BOTH before any teardown: the app-surface counter lives on the
                // compositor element and the log ring is filled by threads whose streams
                // close with the container, so tearing down first erases the evidence.
                let presented = current_source.app_has_presented();
                let app_log_tail = current_source.app_log_tail();
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                diagnostic_tx.try_emit(
                    session_id.clone(),
                    TraceEvent {
                        ts_unix_ms: ts,
                        event: "app.exited",
                        payload: serde_json::json!({
                            "status": format!("{status:?}"),
                            "policy": format!("{policy:?}"),
                        }),
                    },
                );
                match policy {
                    AppExitPolicy::Keep => {
                        tracing::info!(
                            "app container exited ({status:?}); on_app_exit=keep — session continues"
                        );
                    }
                    AppExitPolicy::Unknown => {
                        // An unrecognized wire value must degrade fail-closed, never panic
                        // or silently keep (`messages::AppExitPolicy`). `serde(other)`
                        // discards the original string, so it cannot be named here.
                        tracing::warn!(
                            token = "app-exit-disposition-unrecognized",
                            "unrecognized on_app_exit value, treating as fail"
                        );
                        tracing::error!(
                            token = "runner-app-exit-unrecognized-failed",
                            status = ?status,
                            presented,
                            "app container exited; unrecognized disposition treated as fail"
                        );
                        report_switches(&transports, running, &emit);
                        emit(app_exit_event(status, presented, app_log_tail));
                        stop_source(&mut current_source, &transports, res.launch());
                        super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                        transports.audio_pipeline.finish();
                        return;
                    }
                    AppExitPolicy::Fail => {
                        tracing::error!(
                            token = "runner-app-exit-failed",
                            status = ?status,
                            presented,
                            "app container exited; on_app_exit=fail"
                        );
                        report_switches(&transports, running, &emit);
                        emit(app_exit_event(status, presented, app_log_tail));
                        stop_source(&mut current_source, &transports, res.launch());
                        super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                        transports.audio_pipeline.finish();
                        return;
                    }
                }
            }
        }

        // Pump the encode bus (the transport); this paces the loop at ~POLL ms.
        if let Some(m) = encode_bus.timed_pop(gst::ClockTime::from_mseconds(POLL)) {
            match m.view() {
                // The viewer of an ended session left (amendment 39), or the transport's peer
                // does not hold the session: its association dying ends nothing.
                gst::MessageView::Error(err)
                    if (held_since.is_some() || !transports.video_peer_holds())
                        && is_sctp_association_error(&format!(
                            "{} {:?}",
                            err.error(),
                            err.debug()
                        )) =>
                {
                    tracing::info!(
                        token = "peer-transport-gone-left-viewer",
                        "the transport of a viewer who left closed; nothing ends"
                    );
                }
                // A transport retired for a new peer may have posted before it left the
                // pipeline. Its SCTP association dying is not this session's peer leaving.
                gst::MessageView::Error(err) if !posted_by_live_graph(&m, &encode_pipe) => {
                    tracing::debug!(
                        "ignoring an error from a retired transport: {} ({:?})",
                        err.error(),
                        err.debug()
                    );
                }
                gst::MessageView::Error(err) => {
                    let event_transport = transports.video.id;
                    // The SCTP signature lives in the DEBUG text, not the GError message
                    // (SCTP_ASSOCIATION_SIGNATURES): classify on both, concatenated.
                    let debug_text = format!("{:?}", err.debug());
                    let error_text = err.error().to_string();
                    let classify_text = format!("{error_text} {debug_text}");
                    // Teardown-race guard: after a stop is requested the transport is torn
                    // down and the SCTP association errors, racing the stop-flag check at
                    // the top of the loop. That is a CLEAN teardown, so complete via the
                    // normal Stopping/Stopped path and do not emit Failed. An error on a
                    // session nobody asked to stop is a real failure (below).
                    if stop_requested_for_transport_error(&stop, &classify_text) {
                        tracing::info!(
                            "ignoring encode pipeline error during teardown: {} ({:?})",
                            err.error(),
                            err.debug()
                        );
                        report_switches(&transports, running, &emit);
                        emit(SessionEvent::Stopping);
                        stop_source(&mut current_source, &transports, res.launch());
                        super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                        transports.audio_pipeline.finish();
                        emit(SessionEvent::Stopped {
                            bytes_used: reported_bytes_used(&cfg, held_since.is_some(), &adopt_rx),
                            detail: None,
                        });
                        return;
                    }
                    // Peer disconnect: the DataChannel's SCTP association died with no stop
                    // requested. Amendment 92 (#1005): with no stop in flight the session
                    // does not end here. It holds for the peer-rejoin grace (encoding to
                    // nobody, draining signaling, `running`), so a reload inside it attaches
                    // a new peer and the session continues; the deadline above ends it on
                    // the SAME clean teardown path as an operator stop: `stopped` +
                    // PEER_DISCONNECT_DETAIL, NO error_message. Must stay ordered BEFORE the
                    // device-lost check: an SCTP error is never a GPU fault, and mis-tagging
                    // it would feed the GPU-global fault detector.
                    if is_sctp_association_error(&classify_text) {
                        // Checked and armed in one Ownership acquisition after the 1 s wait
                        // so a WebTransport hello accepted during the wait is never reaped.
                        if transports
                            .ownership
                            .lock()
                            .arm_grace_if_owner(event_transport, Instant::now())
                        {
                            tracing::warn!(
                                token = "peer-transport-gone",
                                session_id = %session_id,
                                "peer transport gone (SCTP association error); holding this session \
                                 for the {}s peer-rejoin grace (amendment 92): {} ({:?})",
                                PEER_REJOIN_GRACE.as_secs(),
                                err.error(),
                                err.debug()
                            );
                            diagnostic_tx.try_emit(
                                session_id.clone(),
                                TraceEvent {
                                    ts_unix_ms: std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_millis() as i64)
                                        .unwrap_or(0),
                                    event: "transport.peer_disconnected",
                                    payload: serde_json::json!({
                                        "error": error_text,
                                        "debug": debug_text,
                                    }),
                                },
                            );
                            transports.release_restarts(
                                &sig_tx,
                                Some(&srd_fail_tx),
                                Some(&srd_ok_tx),
                            );
                        } else {
                            tracing::info!(
                                token = "peer-transport-gone-left-viewer",
                                "the transport of a viewer who left closed; nothing ends"
                            );
                        }
                    } else {
                        // A VK_ERROR_DEVICE_LOST on the encode bus fails only THIS session
                        // closed; dropping its element retires that per-element device and the
                        // other sessions keep theirs. The agent-side detector escalates to a
                        // GPU-global drain+restart only if 2 or more sessions report it inside
                        // the window.
                        let reason = if vulkan_fault::is_device_lost(&classify_text) {
                            vulkan_fault::device_lost_reason(&error_text, &debug_text)
                        } else {
                            format!("encode pipeline error: {} ({:?})", err.error(), err.debug())
                        };
                        tracing::error!(
                            token = "runner-encode-bus-error",
                            reason = %reason,
                            "encode pipeline bus error"
                        );
                        report_switches(&transports, running, &emit);
                        emit(SessionEvent::Failed(reason));
                        stop_source(&mut current_source, &transports, res.launch());
                        super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                        transports.audio_pipeline.finish();
                        return;
                    }
                }
                // `encoder.stall` reason discriminant only; this arm changes no behaviour.
                // A caps/not-negotiated WARNING is not fatal (the graph may recover on the
                // next buffer) but separates "the encoder is slow" from "the graph cannot
                // agree a format".
                gst::MessageView::Warning(warn) => {
                    if is_negotiation_message(&format!("{} {:?}", warn.error(), warn.debug())) {
                        negotiation_seen_at = Some(Instant::now());
                    }
                }
                gst::MessageView::Eos(_) => {
                    stop_source(&mut current_source, &transports, res.launch());
                    super::nvenc_defer::finish_encode(&encode_pipe, defer_encode_teardown);
                    transports.audio_pipeline.finish();
                    report_switches(&transports, running, &emit);
                    emit(SessionEvent::Stopped {
                        bytes_used: reported_bytes_used(&cfg, held_since.is_some(), &adopt_rx),
                        detail: None,
                    });
                    return;
                }
                _ => {}
            }
        }
    }
}

/// The container now runs `app` (an adoption or an in-place swap): a rollback relaunches it,
/// with the launch helper on it.
fn follow_app(
    source: &mut AppSource,
    res: &SessionResources,
    app: Option<&super::container::ContainerSpec>,
) {
    let Some(app) = app else {
        return;
    };
    source.set_app_spec(app.clone());
    if let Some(launch) = res.launch() {
        launch.mount().rebase(&app.env);
    }
}

/// Bytes used by the session's local-driver home dirs after the container is torn down,
/// against the session's effective `home_root` (#377). `None` when that root is
/// empty/invalid, and the caller then omits `bytes_used`.
fn compute_bytes_used(cfg: &SessionConfig) -> Option<u64> {
    let mounts = cfg
        .container
        .as_ref()
        .map(|c| c.mounts.as_slice())
        .unwrap_or(&[]);
    super::home::measure_home_dirs(mounts, &cfg.home_root)
}

/// [`compute_bytes_used`] for a session's own end. `None`, with no walk, where the agent
/// discards the size (`SessionManager::release_terminal`): a held runtime, or a declined one,
/// whose adoption channel the agent closed (`RunningHandle::release`). A warm-up's channel is
/// closed from launch, and nothing reads its size.
fn reported_bytes_used(
    cfg: &SessionConfig,
    held: bool,
    adopt_rx: &std::sync::mpsc::Receiver<AdoptRequest>,
) -> Option<u64> {
    let declined = loop {
        if let Err(e) = adopt_rx.try_recv() {
            break e == std::sync::mpsc::TryRecvError::Disconnected;
        }
    };
    if held || declined {
        return None;
    }
    compute_bytes_used(cfg)
}

/// The `SessionEvent::Failed` message for a `fail`-policy app-container exit. Pure so the
/// classification is unit tested.
fn app_exit_failure_reason(status: AppExitStatus) -> String {
    match status {
        AppExitStatus::OomKilled => "app container OOM-killed".to_string(),
        AppExitStatus::Code(0) => "app exited (0)".to_string(),
        AppExitStatus::Code(n) => format!("app exited with code {n}"),
        AppExitStatus::Unknown => "app exited (status unavailable)".to_string(),
    }
}

/// Whether a `Failed` reason is [`app_exit_failure_reason`]'s: an app that exited after it
/// presented, which amendment 108 ends with `end_reason: app_exited` (#1770).
pub fn is_app_exit_failure(reason: &str) -> bool {
    reason == "app container OOM-killed" || reason.starts_with("app exited")
}

/// Reason code: the app container exited before it ever presented a frame. Stable wire
/// value; the admin UI and the client key off it.
pub const REASON_APP_EXITED_EARLY: &str = "app_exited_early";

/// #484 reason code: the app container is alive but never presented a frame within
/// `QUASAR_APP_BOOT_TIMEOUT_SECS`. Same `AppFailed` shape as
/// [`REASON_APP_EXITED_EARLY`]; this case used to surface as a mute
/// `idle: transport never established` reap.
pub const REASON_APP_NEVER_PRESENTED: &str = "app_never_presented";

/// #1795 reason code: the idle reap of a session no client's media transport ever connected
/// to. semantics: control-api.md §Session lifecycle fields
pub const REASON_CLIENT_NEVER_CONNECTED: &str = "client_never_connected";

/// The idle reap's last report. A session that streamed sent `stopping` first, so its
/// `failed` is stored `stopped`; one nobody connected to is a failed launch.
fn idle_reap_end(streamed: bool, reason: &'static str) -> SessionEvent {
    if streamed {
        return SessionEvent::Failed(reason.to_string());
    }
    SessionEvent::AppFailed {
        reason: reason.to_string(),
        reason_code: REASON_CLIENT_NEVER_CONNECTED,
        app_log_tail: Vec::new(),
    }
}

/// The terminal event for a `fail`-policy app-container exit.
///
/// `presented` is [`AppSource::app_has_presented`]: whether the APP, not the compositor,
/// ever drew. When it did not, the session never had a picture and the real cause lives in
/// a container the daemon has already reaped (#463), so that case gets a reason code,
/// prose saying what happened, and the log tail. An app that exits after streaming keeps
/// its existing wording.
///
/// Pure, so the classification is unit tested.
fn app_exit_event(status: AppExitStatus, presented: bool, log_tail: Vec<String>) -> SessionEvent {
    if presented {
        return SessionEvent::Failed(app_exit_failure_reason(status));
    }
    let what = match status {
        AppExitStatus::OomKilled => "was OOM-killed".to_string(),
        AppExitStatus::Code(n) => format!("exited with code {n}"),
        AppExitStatus::Unknown => "exited (status unavailable)".to_string(),
    };
    let hint = if log_tail.is_empty() {
        " The app container produced no log output.".to_string()
    } else {
        String::new()
    };
    SessionEvent::AppFailed {
        reason: format!(
            "the app {what} before producing any video. Check the app container log.{hint}"
        ),
        reason_code: REASON_APP_EXITED_EARLY,
        app_log_tail: log_tail,
    }
}

/// The interpipe node name a source generation publishes (and the encoder listens
/// to). Unique per session + generation across the whole agent process.
fn ipsink_name(session_id: &str, gen: u64) -> String {
    format!("quasar-ipsink-{session_id}-{gen}")
}

/// The app-container name for a source generation. Per-generation so old and new can run
/// at once during a swap; the `quasar-sess-` prefix keeps it within the orphan-sweep's
/// reach.
fn app_container_name(session_id: &str, gen: u64) -> String {
    format!("quasar-sess-{session_id}-g{gen}")
}

/// Perform one serialised source swap. Step order is load-bearing:
///  1. Build + start the new generation's compositor and wait for its Wayland socket. The
///     outgoing app is untouched, so any failure up to here is a free rollback.
///  2. Quit a running Steam game and wait, up to `END_QUIT_BOUND`, for its exit cloud sync
///     (#809), then stop the outgoing app container and WAIT for it to exit. Mandatory, not an
///     optimisation: both generations bind-mount the same managed home, and a second
///     instance of a home-locking app (Steam) finds the first's lock, hands off and exits
///     0 ~1.2 s later, which an overlapping design surfaced as `app exited (0)` right
///     after `swap complete`. The outgoing COMPOSITOR keeps running, so the encoder is fed
///     real frames for the whole gap: PTS stay continuous, the encoder never starves and
///     the transport never sees a dead media path.
///  3. Launch the replacement app container.
///  4. Wait until it has actually PRESENTED: an app-surface commit followed by a
///     compositor frame (`swap_source_ready`), never the compositor's own first frame,
///     which fires milliseconds after PLAYING with an empty scene and caused the black
///     screen. `SwapDone` must not be emitted before this succeeds.
///  5. Re-point the encoder and adopt the new generation.
///
/// `Err(SwapFailure)` is a rollback; `fatal` separates "still running the previous app"
/// from "the previous app could not be brought back". The encode pipeline, `webrtcbin`,
/// the transport and the DataChannel are never touched in any outcome.
#[allow(clippy::too_many_arguments)]
fn perform_swap(
    cfg: &SessionConfig,
    session_id: &str,
    gen: u64,
    res: &SessionResources,
    interpipesrc: &gst::Element,
    current_source: &mut AppSource,
    req: SwapRequest,
    shared_clock: &gst::Clock,
    shared_base: gst::ClockTime,
    cuda_ctx: Option<&gst::Context>,
    va_ctx: Option<&gst::Context>,
    vulkan_contexts: Option<&VulkanContextBridge>,
    session_metrics: Arc<SessionMetrics>,
    // The live render size (`None` is the pinned encode size) and UI scale, pushed onto
    // the new compositor BEFORE it boots; see the apply site below.
    display: (Option<(i32, i32)>, f64),
    stop: &AtomicBool,
    emit: &dyn Fn(SessionEvent),
) -> Result<SwapOutcome, SwapFailure> {
    let sink = ipsink_name(session_id, gen);
    let cname = app_container_name(session_id, gen);
    // `AppSource::launch` validates these too; a refusal here costs the running app nothing.
    if let Some(spec) = &req.container {
        super::home::validate_nested_mounts(spec, &cfg.home_root)
            .map_err(|e| SwapFailure::rolled_back(format!("{e:#}")))?;
    }
    let mut new_source = AppSource::new(cfg, session_id, &sink, &cname, res, req.container)
        .map_err(|e| SwapFailure::rolled_back(format!("build new source: {e:#}")))?;
    // Hold the replacement container back until the outgoing one has exited (step 2).
    // Without this the launch fires straight off the Wayland announcement, ~90 ms into the
    // swap, with the old app still holding the shared managed home.
    new_source.defer_app_launch();
    // Same shared clock+base as every other source so PTS stay continuous across the swap
    // (#68) and the step-5 `listen-to` re-point introduces no PTS jump.
    new_source.apply_shared_clock(shared_clock, shared_base);
    // The new compositor MUST adopt the SAME shared CUDA/VA contexts before it starts, or
    // its surfaces are not valid in the live encoder. No-op when None.
    if let Some(ctx) = cuda_ctx {
        new_source.apply_cuda_context(ctx);
    }
    if let Some(ctx) = va_ctx {
        new_source.apply_va_context(ctx);
    }
    if let Some(contexts) = vulkan_contexts {
        contexts.install_on_source(&new_source);
    }
    // Push the live render size / UI scale onto the new generation BEFORE it starts.
    // Applying it after the swap would boot the replacement at the encode-size
    // `wl_output` mode and only then resize, and an app that reads `wl_output.mode` once
    // at startup would keep the wrong size forever. Skipped at the defaults.
    let (swap_render, swap_ui_scale) = display;
    if swap_render.is_some() || swap_ui_scale != 1.0 {
        push_display_to_source(&new_source, swap_render, swap_ui_scale, &session_metrics);
    }
    // The mode ladder is per-generation state on the compositor element, so the
    // replacement needs it too, with the same pre-boot reasoning as the render size.
    // Derived from the LAUNCH size, so it is identical for every generation and unaffected
    // by the current external size.
    new_source.set_mode_ladder(&super::rungs::mode_ladder(
        cfg.stream.width,
        cfg.stream.height,
    ));
    new_source
        .start()
        .map_err(|e| SwapFailure::rolled_back(format!("start new source: {e:#}")))?;

    // ── Step 1: the new compositor comes up ──────────────────────────────────
    // The outgoing app is still on screen, so every early return below is a free rollback.
    //
    // Benign transient, do not chase as a bug: the two compositors overlap here, so the
    // new one may log `OtherEGLDisplayAlreadyBound` and one CUDA `Failed to acquire buffer
    // from pool: -2` while its buffer pool warms up. It self-recovers.
    let expects_app = new_source.expects_app_container();
    let deadline = Instant::now() + SWAP_COMPOSITOR_TIMEOUT;
    let new_bus = new_source.bus();
    loop {
        pump_new_source_bus(&new_bus, &mut new_source).map_err(SwapFailure::rolled_back)?;
        // A generation with no app container never announces a launch target; its
        // readiness is the compositor's own frame, checked in step 4.
        if !expects_app || new_source.compositor_socket_ready() {
            break;
        }
        if Instant::now() >= deadline {
            return Err(SwapFailure::rolled_back(
                "new compositor did not announce a Wayland socket within timeout",
            ));
        }
        std::thread::sleep(SWAP_POLL);
    }

    if let Some(contexts) = vulkan_contexts {
        contexts.assert_source(&new_source).map_err(|e| {
            SwapFailure::rolled_back(format!("verify replacement Vulkan context identity: {e:#}"))
        })?;
    }

    // A Steam game the swap leaves behind gets a session end's quit and cloud-sync wait before
    // its container goes (#809); the switch screen covers it. The runner loop is paused for up
    // to the bound: a stop flag or a second swap is handled when this returns. The mute below
    // clears the exit this quit makes the helper report.
    quit_game_for_end(res.launch(), "container swap", END_QUIT_BOUND);

    // Past here the outgoing game closes because we closed it, not because the player
    // quit: stop reading the helper (#726). A rollback relaunch re-arms it.
    if let Some(launch) = res.launch() {
        launch.mount().mute();
    }

    // ── Step 2: stop the outgoing app and WAIT for it to exit ────────────────
    // Past this line a failure costs the previous app's process state, so everything
    // cheaply validatable must already have been validated above.
    //
    // `stop_app_container` rides out a runtime client that refuses the call on its
    // own retry budget (`session::teardown`), so a transient busy client does not
    // end a live session here. What stays fatal is a stop that was ASKED and not
    // proven, and a refusal that outlives the budget: either way the outgoing app
    // may still hold its managed home, and the replacement must not write into it.
    let stopped_previous_app =
        current_source
            .stop_app_container()
            .map_err(|error| SwapFailure {
                // The stop request may have reached Docker before its cleanup reply was lost.
                // We cannot honestly claim the old process was rolled back or start another
                // managed-home writer while that exact teardown remains unresolved.
                reason: format!("previous application teardown remains unproven: {error}"),
                fatal: true,
            })?;
    if stopped_previous_app {
        tracing::info!(
            "swap: previous app container stopped and reaped (gen {} -> {gen}); its compositor \
             keeps feeding the encoder while the replacement starts",
            gen.saturating_sub(1)
        );
    }

    // A stop that landed during the two waits above: do not start the replacement (a Steam
    // container on the managed home) only to kill it a moment later. Nothing of it runs yet
    // and the helper is already muted, so there is nothing to roll back.
    if stop.load(Ordering::Relaxed) {
        tracing::info!(
            token = "swap-stopped",
            "swap: the session was stopped before the replacement was launched; not launching it"
        );
        drop(new_source);
        return Ok(SwapOutcome::Stopped);
    }

    // ── Step 3: launch the replacement app ───────────────────────────────────
    new_source.launch_deferred_app();

    // ── Step 4: wait until the replacement app has actually PRESENTED ────────
    if expects_app && new_source.app_surface_commits().is_none() {
        tracing::warn!(
            token = "swap-no-surface-commits",
            "swap: this compositor build does not export 'app-surface-commits' — falling back \
             to the compositor's own first frame, which can re-point the encoder before the \
             app has drawn (black-screen risk; rebuild the image from the Quasar \
             gst-wayland-display fork)"
        );
    }
    // #484: the swap's app-boot window speaks the same vocabulary as a launch, so a client
    // implements one reveal rule for both. `SwapDone`'s `"swap complete"` string must stay
    // unchanged; these are additive details around it.
    if expects_app {
        emit(SessionEvent::AppBooting);
    }
    let budget = swap_app_ready_timeout();
    let started = Instant::now();
    let deadline = started + budget;
    let mut frames_at_first_commit: Option<u64> = None;
    let mut needs_user_sent = None;
    let mut launch_state_sent = None;
    // A Steam game the helper follows is held like a launch (#727): a new container's first
    // draw is Steam starting, so the switch screen stays up until the game is on screen.
    // This budget, not the reveal cap (90 s by default), is what ends a long hold. Any other
    // app, or no helper, is shown on its first draw.
    let mut gate = AppBootGate::new(
        res.launch().map(|_| {
            super::launch_helper::reveal_cap(
                std::env::var("QUASAR_STEAM_REVEAL_CAP_SECS").ok(),
                cfg.app_boot_timeout,
            )
        }),
        None,
    );
    let ready = loop {
        // Before the reveal below: a stopped session gets no `AppPresented`.
        if stop.load(Ordering::Relaxed) {
            tracing::info!(
                token = "swap-stopped",
                "swap: the session was stopped while the replacement was awaited; dropping it"
            );
            // The replacement's helper dies with its container: without this the session
            // end's quit would wait `END_QUIT_BOUND` on a game it reported running.
            if let Some(launch) = res.launch() {
                launch.mount().mute();
            }
            drop(new_source);
            return Ok(SwapOutcome::Stopped);
        }
        if let Err(e) = pump_new_source_bus(&new_bus, &mut new_source) {
            break Err(e);
        }
        // A container-launch failure never posts a gst bus Error, so without this check
        // the swap sits out the whole budget below.
        if let Some(err) = new_source.take_launch_error() {
            break Err(format!("new source container launch failed: {err}"));
        }
        // Order matters: commits first, then frames — see `swap_source_ready`.
        let commits = new_source.app_surface_commits();
        let frames = new_source.sink_frames();
        let shown = if expects_app {
            let reports = res
                .launch()
                .map(super::launch_helper::LaunchSocket::reports)
                .unwrap_or_default();
            if reports.needs_user != needs_user_sent {
                needs_user_sent = reports.needs_user;
                emit(SessionEvent::NeedsUser(needs_user_sent));
            }
            if reports.launch_state != launch_state_sent {
                launch_state_sent = reports.launch_state;
                emit(SessionEvent::LaunchState(launch_state_sent));
            }
            let step = gate.tick(Instant::now(), started, commits, frames, reports);
            if step == AppBootStep::Held {
                tracing::info!(
                    session_id = %session_id,
                    "swap: first frame after {} ms; holding the switch for the game (up to {}s)",
                    started.elapsed().as_millis(),
                    budget.as_secs()
                );
            }
            let drawn = gate.drawn_at.is_some();
            swap_reveal(
                step,
                drawn,
                drawn && new_source.container_exited(),
                Instant::now() >= deadline,
            )
        } else {
            swap_source_ready(false, commits, frames, &mut frames_at_first_commit)
                .then_some("first frame")
        };
        #[cfg(test)]
        let shown = shown.filter(|_| !SWAP_HOLD.load(Ordering::Relaxed));
        if let Some(reveal) = shown {
            tracing::info!(
                app_surface_commits = commits.unwrap_or(0),
                sink_frames = frames,
                reveal,
                "swap: replacement app has presented its first frame"
            );
            if expects_app {
                emit(SessionEvent::Revealed(reveal));
                emit(SessionEvent::AppPresented);
            }
            break Ok(());
        }
        // A replacement that exits before it ever presents: its own generation's observer
        // reports the exit with its final lines, so the swap fails NOW with the real cause
        // rather than sitting out the budget and reporting "no frame". Not once it has drawn
        // (a held game): `swap_reveal` adopts that one, and the normal exit policy takes it.
        if gate.drawn_at.is_some() {
            std::thread::sleep(SWAP_POLL);
            continue;
        }
        if let Some(status) = new_source.take_container_exit() {
            let tail = new_source.app_log_tail();
            tracing::warn!(
                token = "swap-replacement-exited-before-presenting",
                status = ?status,
                lines = tail.len(),
                "swap: replacement app exited before presenting; its final lines: {}",
                tail.join(" | ")
            );
            break Err(format!(
                "replacement app exited before presenting ({status:?})"
            ));
        }
        if Instant::now() >= deadline {
            // A parked Steam draws nothing until its game does (#1243). One whose helper has
            // launched the game (it reports a launch state) and whose container still runs is
            // switched to at the budget (an update, a slow sign-in), not rolled back. A Steam
            // that never came up still rolls back.
            let launched = res.launch().is_some_and(|l| {
                let r = l.reports();
                r.helper_connected && r.launch_state.is_some()
            });
            if expects_app && launched && !new_source.container_exited() {
                tracing::info!(
                    session_id = %session_id,
                    "swap: Steam is still starting at the {budget:?} budget; switching to it"
                );
                emit(SessionEvent::Revealed("swap budget reached"));
                emit(SessionEvent::AppPresented);
                break Ok(());
            }
            break Err(format!(
                "replacement app produced no frame within {budget:?} \
                 (app_surface_commits={commits:?})"
            ));
        }
        std::thread::sleep(SWAP_POLL);
    };
    if let Err(reason) = ready {
        // Discard the half-built generation first (Drop removes the replacement container
        // and NULLs its compositor), so the rollback relaunch below cannot race it for the
        // shared managed home.
        drop(new_source);
        return Err(roll_back_stopped_app(
            current_source,
            res,
            stopped_previous_app,
            reason,
        ));
    }

    // ── Step 5: re-point the encoder ─────────────────────────────────────────
    // Release held inputs so a key held in the launcher does not bleed into the incoming
    // game. Must stay HERE rather than beside the container stop in step 2: the new
    // compositor is live and receiving input by now and needs to observe the release
    // events itself.
    if let Some(d) = res.devices.as_ref() {
        if let Err(e) = d.release_all() {
            tracing::warn!(
                token = "swap-release-all-failed",
                "perform_swap: release_all failed: {e:#}"
            );
        }
    }

    // Re-arm the controller-first pointer nudge for the incoming app process. The "input"
    // DataChannel and its InputState persist across the swap, so without this reset a swap
    // into a fresh Steam Big Picture container inherits `nudge_sent=true` (heal spent) and
    // a stale `mouse_seen=true`, both of which block the heal the new BPM needs.
    res.input_state.reset();

    // The single operation that makes the swap visible: re-point the live encoder
    // at the new source. No element restarts; the transport is undisturbed.
    current_source.detach_compositor_metrics();
    interpipesrc.set_property("listen-to", sink.as_str());
    new_source.attach_compositor_metrics(session_metrics, cfg.latency_probe);
    tracing::info!("swap: encoder now listening to '{sink}' (gen {gen})");

    // The previous AppSource drops here, tearing down its container + source pipeline.
    // That drop runs `AppSource::teardown` -> `RunningContainer::stop`, which sets the old
    // generation's `removed` flag BEFORE the `docker stop`, so its waiter thread discards
    // whatever exit it observes and it is never misclassified as an app failure. Its
    // `exit_result` slot drops with it, so the caller's `take_container_exit` poll only
    // ever sees the new generation. The old app container is already gone (step 2), so
    // this drop only NULLs its compositor; application cleanup remains an owned durable API obligation.
    *current_source = new_source;
    Ok(SwapOutcome::Done)
}

/// Drain the new generation's bus into its [`AppSource`], turning a pipeline
/// error into the swap's rollback reason.
fn pump_new_source_bus(bus: &Option<gst::Bus>, source: &mut AppSource) -> Result<(), String> {
    let Some(b) = bus else {
        return Ok(());
    };
    while let Some(m) = b.pop() {
        source.on_bus_message(&m);
        if let gst::MessageView::Error(err) = m.view() {
            return Err(format!("new source error: {}", err.error()));
        }
    }
    Ok(())
}

/// Undo step 2 of a failed serialised swap: put the previous app back into its still-live
/// compositor.
///
/// The previous app RESTARTS: its process state is gone, because stopping it is what
/// releases the shared managed home. The session itself survives — compositor, encode
/// pipeline, `webrtcbin`, transport and DataChannel are untouched.
///
/// A failed relaunch leaves a live compositor with no app in it, reported as `fatal` so
/// the caller ends the session accurately instead of claiming a rollback.
fn roll_back_stopped_app(
    current_source: &mut AppSource,
    res: &SessionResources,
    stopped_previous_app: bool,
    reason: String,
) -> SwapFailure {
    if !stopped_previous_app {
        return SwapFailure::rolled_back(reason);
    }
    // The previous app becomes a fresh process too, so it gets the same input hygiene the
    // forward path gives the incoming app.
    if let Some(d) = res.devices.as_ref() {
        if let Err(e) = d.release_all() {
            tracing::warn!(
                token = "swap-rollback-release-all-failed",
                "swap rollback: release_all failed: {e:#}"
            );
        }
    }
    res.input_state.reset();
    match current_source.relaunch_app() {
        Ok(()) => {
            tracing::warn!(
                token = "swap-failed-rolled-back",
                "swap failed ({reason}); previous app relaunched"
            );
            SwapFailure::rolled_back(format!("{reason}; previous app was restarted"))
        }
        Err(e) => {
            tracing::error!(
                token = "swap-failed-unrecoverable",
                "swap failed ({reason}) and the previous app could not be relaunched: {e}"
            );
            SwapFailure {
                reason: format!("{reason}; previous app could not be relaunched: {e}"),
                fatal: true,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// A session end's game-quit wait gives way to the container stops its deadline covers.
    #[test]
    fn a_session_ends_quit_wait_gives_way_to_the_container_stops() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let wait = |left: u64, stop: u64| {
            super::end_quit_wait(
                now + Duration::from_secs(left),
                now,
                Duration::from_secs(stop),
            )
        };
        assert_eq!(wait(90, 10), super::END_QUIT_BOUND);
        assert_eq!(wait(40, 10), Duration::from_secs(8));
        assert_eq!(wait(20, 10), Duration::ZERO);
        // A longer `QUASAR_APP_STOP_TIMEOUT_SECS` takes more of it.
        assert_eq!(wait(90, 30), Duration::from_secs(18));
        assert_eq!(wait(90, 45), Duration::ZERO);
    }

    use super::{
        app_exit_event, audio_path_label, client_link, context_object_identity,
        effective_encoder_device_path, fold_display_update, ice_is_connected, idle_reap_reason,
        is_sctp_association_error, mic_state_label, running_report,
        stop_requested_for_transport_error, swap_reveal, swap_source_ready,
        validate_display_update, AppBootGate, AppBootStep, AppExitStatus, AudioPipelineGuard,
        DiagnosticEventTx, DisplayUpdateRequest, Negotiation, Owned, Owner, RestartAction,
        RestartExpiry, RestartGate, SessionEvent, TraceEvent, VideoReading, VulkanContextBridge,
        PEER_REJOIN_GRACE, REASON_APP_EXITED_EARLY, RESTART_ANSWER_BOUND, VULKAN_DEVICE_CONTEXT,
    };
    use super::{
        in_place_plan, inherit_session_tools, InPlaceAction, InPlaceStep, ProgressThrottle,
        SwapRequest, IN_PLACE_LAUNCH_BOUND, IN_PLACE_QUIT_BOUND,
    };
    use super::{IceCandidate, SENT_ICE_REMEMBERED};

    // #1214 round 3: a manager that never answers (blocked on a backpressured WebSocket
    // write) cannot hold the runner past the shared deadline, and loses the claim after it.
    #[test]
    fn adopt_decision_wait_ends_at_the_deadline_without_the_manager() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};
        let decision = super::AdoptDecision::new(Instant::now() + Duration::from_millis(60));
        let runner = decision.clone();
        let started = Instant::now();
        let waited = std::thread::spawn(move || runner.wait(&AtomicBool::new(false)));
        assert!(
            !waited.join().unwrap(),
            "the runner must leave the gate rejected"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(
            !decision.claim(Instant::now() - Duration::from_secs(1)),
            "a late manager must not win the decision the runner already took"
        );
        assert!(!decision.authorize());
        assert_eq!(decision.decided(), Some(false));
    }

    #[test]
    fn adopt_decision_claim_then_authorize_releases_the_runner() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};
        let decision = super::AdoptDecision::new(Instant::now() + Duration::from_secs(60));
        assert!(decision.claim(Instant::now()));
        assert_eq!(decision.decided(), None, "claimed is not yet authorized");
        decision.reject();
        assert!(!decision.wait(&AtomicBool::new(false)));
        let decision = super::AdoptDecision::new(Instant::now() + Duration::from_secs(60));
        assert!(decision.claim(Instant::now()));
        assert!(decision.authorize());
        assert!(decision.wait(&AtomicBool::new(false)));
        let past = super::AdoptDecision::new(Instant::now());
        assert!(!past.claim(Instant::now()), "a claim at the deadline loses");
    }

    // #1214 round 4 (I-a / F1): once claimed, both the runner's wait and `authorize` stay
    // bounded by the single adoption deadline.
    #[test]
    fn adopt_decision_wait_and_authorize_are_bounded_after_claim() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_millis(60);
        let decision = super::AdoptDecision::new(deadline);
        assert!(decision.claim(Instant::now()));
        let runner = decision.clone();
        let started = Instant::now();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let waited = std::thread::spawn(move || {
            let _ = done_tx.send(runner.wait(&AtomicBool::new(false)));
        });
        let authorized = match done_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(v) => v,
            Err(_) => {
                decision.reject();
                let _ = waited.join();
                panic!("wait hung in Claimed past the deadline");
            }
        };
        waited.join().unwrap();
        assert!(!authorized, "the runner must leave the gate rejected");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(
            !decision.authorize(),
            "authorize after deadline/rejection must return false"
        );
        assert_eq!(decision.decided(), Some(false));

        // Even with no runner waiting yet, authorize itself checks the deadline as state.
        let decision2 = super::AdoptDecision::new(Instant::now() + Duration::from_millis(40));
        assert!(decision2.claim(Instant::now()));
        assert!(
            !decision2.authorize_at(Instant::now() + Duration::from_secs(1)),
            "authorize past the deadline must reject even if no waiter ran"
        );
        assert_eq!(decision2.decided(), Some(false));
        assert!(!decision2.wait(&AtomicBool::new(false)));
    }
    use gstreamer::prelude::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    // Amendment 59: only a caps refusal, a refused format or a missing element is
    // remembered; load, state and a lost device never are.
    #[test]
    fn a_rebuild_error_is_deterministic_only_for_caps_format_or_a_missing_element() {
        gstreamer::init().unwrap();
        let e =
            |err: gst::glib::Error, debug: &str| super::rebuild_error_is_deterministic(&err, debug);
        let stream = |c: gst::StreamError| gst::glib::Error::new(c, "x");
        let resource = |c: gst::ResourceError| gst::glib::Error::new(c, "x");
        for (name, got, want) in [
            (
                "not negotiated",
                e(gst::glib::Error::new(gst::CoreError::Negotiation, "x"), ""),
                true,
            ),
            (
                "format refused",
                e(
                    stream(gst::StreamError::Format),
                    "Video profile format not supported",
                ),
                true,
            ),
            (
                "missing element",
                e(
                    gst::glib::Error::new(gst::CoreError::MissingPlugin, "x"),
                    "",
                ),
                true,
            ),
            (
                // Also what a Vulkan encoder's failed device-memory allocation looks like.
                "not-negotiated flow via the source task",
                e(
                    stream(gst::StreamError::Failed),
                    "streaming stopped, reason not-negotiated (-4)",
                ),
                false,
            ),
            (
                "interpipe or source error",
                e(
                    stream(gst::StreamError::Failed),
                    "streaming stopped, reason error (-5)",
                ),
                false,
            ),
            (
                "out of memory",
                e(
                    resource(gst::ResourceError::NoSpaceLeft),
                    "NV_ENC_ERR_OUT_OF_MEMORY",
                ),
                false,
            ),
            (
                "session limit",
                e(
                    resource(gst::ResourceError::Busy),
                    "NV_ENC_ERR_OUT_OF_MEMORY: OpenEncodeSessionEx",
                ),
                false,
            ),
            (
                "encoder start failure",
                e(gst::glib::Error::new(gst::LibraryError::Init, "x"), ""),
                false,
            ),
            (
                "device lost",
                e(
                    gst::glib::Error::new(gst::CoreError::Negotiation, "x"),
                    "VK_ERROR_DEVICE_LOST",
                ),
                false,
            ),
        ] {
            assert_eq!(got, want, "{name}");
        }
    }

    // #1134: a packet size the old payloader was shrunk to survives a codec rebuild.
    #[test]
    fn a_rebuild_keeps_the_packet_size_the_old_payloader_was_shrunk_to() {
        gst::init().unwrap();
        let settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        let stream = crate::session::StreamParams {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 8000,
            h264_profile: "constrained-baseline".into(),
            codec: crate::session::Codec::H264,
            abr_floor_kbps: 0,
            mic: false,
        };
        let mut cfg = crate::session::SessionConfig::for_assignment_with(&settings, stream, None);
        cfg.rtp_mtu = 1200;
        let to = crate::session::StreamParams {
            codec: crate::session::Codec::H265,
            h264_profile: "main".into(),
            ..cfg.stream.clone()
        };
        let old = gst::Pipeline::new();
        assert_eq!(
            super::rebuild_config(&cfg, &to, &old).rtp_mtu,
            1200,
            "no payloader: the configured size"
        );
        let pay = gst::ElementFactory::make("rtph264pay")
            .name(pipeline::VIDEO_PAYLOADER_NAME)
            .build()
            .unwrap();
        old.add(&pay).unwrap();
        // Shrunk twice, 1200 to 1000, as the old transport's watcher would have.
        let overhead = pipeline::rtp_mtu_of(&pay).unwrap() - pay.property::<u32>("mtu");
        pay.set_property("mtu", 1000 - overhead);
        let next = super::rebuild_config(&cfg, &to, &old);
        assert_eq!(next.rtp_mtu, 1000);
        assert_eq!(next.stream.codec, crate::session::Codec::H265);
    }

    /// #1800: only a session's own end measures its home; the agent discards the size of a
    /// held or a declined runtime.
    #[test]
    fn only_a_sessions_own_end_measures_its_home() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("u1");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("save"), [0u8; 128]).unwrap();
        let settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        let stream = crate::session::StreamParams {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 8000,
            h264_profile: "constrained-baseline".into(),
            codec: crate::session::Codec::H264,
            abr_floor_kbps: 0,
            mic: false,
        };
        let mut cfg = crate::session::SessionConfig::for_assignment_with(&settings, stream, None);
        cfg.home_root = root.path().to_str().unwrap().into();
        cfg.container = Some(crate::session::container::ContainerSpec {
            mounts: vec![format!("{}:/home/quasar:rw", home.display())],
            ..Default::default()
        });

        let (adopt, adopt_rx) = std::sync::mpsc::channel();
        assert_eq!(
            super::reported_bytes_used(&cfg, false, &adopt_rx),
            Some(128)
        );
        assert_eq!(
            super::reported_bytes_used(&cfg, true, &adopt_rx),
            None,
            "held"
        );
        drop(adopt);
        assert_eq!(
            super::reported_bytes_used(&cfg, false, &adopt_rx),
            None,
            "declined"
        );
    }

    // Amendment 59 (c): what a rebuild refuses before it touches the old encoder. A
    // WebTransport tap is no longer one of them (#1197: the tap is kept across the rebuild).
    #[test]
    fn a_rebuild_refuses_another_encoder_family() {
        use crate::session::EncoderChoice::{Nvenc, Vulkan};
        assert_eq!(super::rebuild_refused(Vulkan, Vulkan), None);
        assert_eq!(
            super::rebuild_refused(Vulkan, Nvenc).map(|r| r.0),
            Some("encoder_family")
        );
    }
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const WINDOW: Duration = Duration::from_secs(120);

    // ── session-display-update: validation (agent-api.md) ────────────────────
    // Validation runs synchronously in the agent loop so a bad number is acked
    // {ok:false, "display_update_rejected: …"} and the session is untouched.

    use super::{apply_stream_update, SessionDisplayState};
    use crate::session::metrics::SessionMetrics;
    use crate::session::pipeline;
    use gstreamer as gst;

    fn du(w: Option<i32>, h: Option<i32>, s: Option<f64>) -> DisplayUpdateRequest {
        DisplayUpdateRequest {
            render_width: w,
            render_height: h,
            ui_scale: s,
            stream: None,
        }
    }

    /// A display update carrying only the external (stream) half.
    fn du_stream(w: i32, h: i32) -> DisplayUpdateRequest {
        DisplayUpdateRequest {
            stream: Some((w, h)),
            ..du(None, None, None)
        }
    }

    /// A 1080p session on an encode path that CAN resize live, at its launch size.
    fn state_1080p() -> SessionDisplayState {
        SessionDisplayState::new((1920, 1080), true)
    }

    /// Validate + fold as the agent loop does, returning the effective request handed to
    /// the runner.
    fn accept(st: &mut SessionDisplayState, req: DisplayUpdateRequest) -> DisplayUpdateRequest {
        let eff = validate_display_update(&req, st).expect("expected an accepted update");
        st.apply(&eff);
        eff
    }

    #[test]
    fn display_update_accepts_a_lowered_even_render_size() {
        assert!(validate_display_update(&du(Some(1280), Some(720), None), &state_1080p()).is_ok());
        // Equal to the pinned stream size is allowed (the default), too.
        assert!(validate_display_update(&du(Some(1920), Some(1080), None), &state_1080p()).is_ok());
    }

    #[test]
    fn display_update_rejects_out_of_range_odd_and_half_pairs() {
        // Above the LAUNCH size; the external size has no say here.
        let err = validate_display_update(&du(Some(1921), Some(1080), None), &state_1080p())
            .expect_err("above launch width");
        assert!(err.contains("render_width"), "{err}");
        // Below the 16px floor.
        assert!(validate_display_update(&du(Some(15), Some(15), None), &state_1080p()).is_err());
        // Odd (and hence not encodable-aligned).
        let err = validate_display_update(&du(Some(1281), Some(720), None), &state_1080p())
            .expect_err("odd width");
        assert!(err.contains("even"), "{err}");
        // Width without height.
        assert!(validate_display_update(&du(Some(1280), None, None), &state_1080p()).is_err());
        // Height without width.
        assert!(validate_display_update(&du(None, Some(720), None), &state_1080p()).is_err());
        // Nothing at all to do.
        assert!(validate_display_update(&du(None, None, None), &state_1080p()).is_err());
    }

    #[test]
    fn display_update_folds_partially_and_collapses_an_encode_sized_render_to_default() {
        let encode = (1920, 1080);
        let mut render = None;
        let mut scale = 1.0;

        // Size only: scale untouched.
        fold_display_update(
            &du(Some(1280), Some(720), None),
            &mut render,
            &mut scale,
            encode,
        );
        assert_eq!(render, Some((1280, 720)));
        assert_eq!(scale, 1.0);

        // Scale only: size untouched.
        fold_display_update(&du(None, None, Some(1.5)), &mut render, &mut scale, encode);
        assert_eq!(render, Some((1280, 720)));
        assert_eq!(scale, 1.5);

        // Back to the pinned encode size folds to `None`, stopping the metrics echo.
        fold_display_update(
            &du(Some(1920), Some(1080), None),
            &mut render,
            &mut scale,
            encode,
        );
        assert_eq!(render, None);
        assert_eq!(scale, 1.5);
    }

    #[test]
    fn display_update_bounds_ui_scale() {
        assert!(validate_display_update(&du(None, None, Some(3.0)), &state_1080p()).is_ok());
        assert!(validate_display_update(&du(None, None, Some(1.0)), &state_1080p()).is_ok());
        let err = validate_display_update(&du(None, None, Some(0.5)), &state_1080p())
            .expect_err("below 1.0");
        assert!(err.contains("ui_scale"), "{err}");
        assert!(validate_display_update(&du(None, None, Some(3.5)), &state_1080p()).is_err());
        assert!(validate_display_update(&du(None, None, Some(f64::NAN)), &state_1080p()).is_err());
    }

    // ── adaptive external resolution: the stream half of the same validation ───

    #[test]
    fn stream_update_accepts_a_rung_and_rejects_anything_else() {
        let st = state_1080p();
        // Every rung of a 1080p session's 16:9 family, including the launch size.
        for (w, h) in [(1920, 1080), (1600, 900), (1280, 720)] {
            let eff = validate_display_update(&du_stream(w, h), &st)
                .unwrap_or_else(|e| panic!("{w}x{h} should be a rung: {e}"));
            assert_eq!(eff.stream, Some((w, h)));
            // The stream half never touches the render axis, at any rung.
            assert_eq!(
                (eff.render_width, eff.render_height),
                (None, None),
                "{w}x{h}"
            );
        }
        // Above the launch size, off the ladder, and another family's rung.
        for (w, h) in [(2560, 1440), (1366, 768), (1440, 900)] {
            let err =
                validate_display_update(&du_stream(w, h), &st).expect_err("{w}x{h} is not a rung");
            assert!(err.contains("not a rung"), "{err}");
        }
    }

    // A session with no lever must be told NO, never silently left at its launch size.
    #[test]
    fn stream_update_is_rejected_when_the_encode_path_cannot_resize() {
        let st = SessionDisplayState::new((1920, 1080), false);
        let err = validate_display_update(&du_stream(1280, 720), &st).expect_err("unsupported");
        assert_eq!(err, "encoder does not support live resize");
        // …but the render/scale half of the same session still works.
        assert!(validate_display_update(&du(Some(1280), Some(720), None), &st).is_ok());
    }

    // Render is validated against the LAUNCH size, not the external size: a render size
    // above external is legal and resolved by the encode-side downsample.
    #[test]
    fn render_is_checked_against_the_launch_size_not_the_external_size() {
        let st = state_1080p();
        let both = DisplayUpdateRequest {
            render_width: Some(1600),
            render_height: Some(900),
            ui_scale: None,
            stream: Some((1280, 720)),
        };
        let eff = validate_display_update(&both, &st).expect("render above external is legal");
        assert_eq!(
            (eff.render_width, eff.render_height),
            (Some(1600), Some(900))
        );
        assert_eq!(eff.stream, Some((1280, 720)));

        // Above the LAUNCH size is still a rejection, and the message says so.
        let err = validate_display_update(&du(Some(1922), Some(1080), None), &st)
            .expect_err("above launch");
        assert!(err.contains("above the session launch size 1920"), "{err}");
    }

    // A stream step DOWN below an explicit render override leaves the render size where it
    // is and carries no render fields: the compositor is never told anything.
    #[test]
    fn a_stream_step_down_leaves_an_explicit_render_size_untouched() {
        let mut st = state_1080p();
        let eff = accept(&mut st, du(Some(1600), Some(900), None));
        assert_eq!(eff.render_width, Some(1600));
        assert_eq!(st.render, Some((1600, 900)));

        let eff = accept(&mut st, du_stream(1280, 720));
        assert_eq!(eff.stream, Some((1280, 720)));
        assert_eq!(
            (eff.render_width, eff.render_height),
            (None, None),
            "an external step must synthesise no render fields"
        );
        assert_eq!(st.external, (1280, 720));
        assert_eq!(
            st.render,
            Some((1600, 900)),
            "the render size is independent of the external size"
        );
        assert!(
            st.render.unwrap() > st.external,
            "render ABOVE external is the whole point — the encoder downsamples"
        );
    }

    // `render == None` stays `None` across a step down: nothing is synthesised, so the
    // compositor keeps rendering at its launch-size framebuffer.
    #[test]
    fn a_stream_step_down_leaves_a_default_render_as_none() {
        let mut st = state_1080p();
        assert_eq!(st.render, None, "no explicit override");

        let eff = accept(&mut st, du_stream(1280, 720));
        assert_eq!((eff.render_width, eff.render_height), (None, None));
        assert_eq!(st.render, None, "still the session default");
        assert_eq!(st.external, (1280, 720));
    }

    // Stepping the external size back UP changes nothing on the render axis: no clamp, so
    // nothing to release.
    #[test]
    fn a_stream_step_up_changes_nothing_on_the_render_axis() {
        let mut st = state_1080p();
        accept(&mut st, du(Some(1280), Some(720), None));
        accept(&mut st, du_stream(1280, 720));
        assert_eq!(st.render, Some((1280, 720)));

        for (w, h) in [(1600, 900), (1920, 1080)] {
            let eff = accept(&mut st, du_stream(w, h));
            assert_eq!(
                (eff.render_width, eff.render_height),
                (None, None),
                "step up to {w}x{h} must not rewrite the render size"
            );
            assert_eq!(st.external, (w, h));
            assert_eq!(st.render, Some((1280, 720)), "unchanged at {w}x{h}");
        }
    }

    // The render axis's bounds are the launch size: above it is rejected, equal to it folds
    // to `None` (the compositor's "0x0" reset, stopping the metrics echo), anything between
    // is accepted, including a size above the current external size.
    #[test]
    fn render_bounds_are_the_launch_size_while_the_external_size_is_lower() {
        let mut st = state_1080p();
        accept(&mut st, du_stream(1280, 720));
        assert_eq!(st.external, (1280, 720));

        // Above launch ⇒ rejected.
        let err = validate_display_update(&du(Some(1920), Some(1082), None), &st)
            .expect_err("above launch height");
        assert!(err.contains("above the session launch size 1080"), "{err}");

        // Between the external size and the launch size ⇒ accepted, and kept.
        let eff = accept(&mut st, du(Some(1600), Some(900), None));
        assert_eq!(
            (eff.render_width, eff.render_height),
            (Some(1600), Some(900))
        );
        assert_eq!(st.render, Some((1600, 900)));
        assert_eq!(st.external, (1280, 720), "the external size did not move");

        // Exactly the launch size ⇒ folds to the default.
        accept(&mut st, du(Some(1920), Some(1080), None));
        assert_eq!(st.render, None);
        assert_eq!(st.external, (1280, 720));
    }

    // The agent's copy of the state must track what the runner will do, or the NEXT update
    // is validated against a stale ceiling.
    #[test]
    fn display_state_folds_stream_and_render_forward() {
        let mut st = state_1080p();
        assert_eq!(st.external, (1920, 1080));
        assert_eq!(st.render, None);

        st.apply(&du_stream(1280, 720));
        assert_eq!(st.external, (1280, 720));

        // A render size below launch is a real override even when it equals the current
        // external size: `None` means the LAUNCH size, not the external one.
        st.apply(&du(Some(1280), Some(720), None));
        assert_eq!(st.render, Some((1280, 720)));

        st.apply(&du(Some(640), Some(360), None));
        assert_eq!(st.render, Some((640, 360)));

        // Back up the ladder: the render size is untouched (it is still legal).
        st.apply(&du_stream(1920, 1080));
        assert_eq!(st.external, (1920, 1080));
        assert_eq!(st.render, Some((640, 360)));

        // Back at the launch size folds to the default, stopping the metrics echo.
        st.apply(&du(Some(1920), Some(1080), None));
        assert_eq!(st.render, None);
    }

    // Regression test for the one-step-stale echo: reading `ScaleStage::current()`
    // immediately after `set_size` returns the PREVIOUS size (the pad still carries the old
    // caps), so a 1080->720 step echoed 1080 and a return-to-launch was never reported. The
    // echo comes off the CAPS event.
    #[test]
    fn the_metrics_echo_follows_the_negotiated_size_after_a_live_step() {
        use crate::session::pipeline::ScaleStage;
        gst::init().unwrap();

        // A 1280x720 "launch" software session (openh264 arm: videoscale + capsfilter).
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.encoder = crate::session::EncoderChoice::Openh264;
        let stream = crate::session::StreamParams {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 8000,
            h264_profile: "constrained-baseline".to_string(),
            codec: crate::session::Codec::H264,
            abr_floor_kbps: 0,
            mic: false,
        };
        let cfg = crate::session::SessionConfig::for_assignment_with(&settings, stream, None);
        let stage: ScaleStage = pipeline::build_scale_stage_for_test(&cfg).unwrap();

        // videotestsrc -> videoconvert -> [stage] -> identity (stands in for the encoder;
        // a real element with a sink pad is all the completion probe needs) -> fakesink.
        let gpipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
        let encoder = gst::ElementFactory::make("identity").build().unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .unwrap();
        gpipeline
            .add_many([&src, &convert, &encoder, &sink])
            .unwrap();
        gpipeline.add_many(stage.elements.iter()).unwrap();
        let mut chain: Vec<&gst::Element> = vec![&src, &convert];
        chain.extend(stage.elements.iter());
        chain.extend_from_slice(&[&encoder, &sink]);
        gst::Element::link_many(chain).unwrap();

        let metrics = Arc::new(SessionMetrics::new("off", 60));
        let lever = pipeline::resolution_lever_with_echo(stage, encoder, &metrics);

        gpipeline.set_state(gst::State::Playing).unwrap();
        let _ = gpipeline.state(gst::ClockTime::from_seconds(5));

        let echo = |m: &Arc<SessionMetrics>| {
            let w = m.drain_window(std::time::Instant::now());
            (w.stream_width, w.stream_height)
        };
        // Up to 5 s: a live renegotiation is quick alone but can take over a second while
        // the whole suite runs in parallel, and 1 s made this flaky.
        let wait_for_echo = |want: (Option<i32>, Option<i32>)| {
            for _ in 0..200 {
                if echo(&metrics) == want {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            false
        };

        // At the launch size, nothing is echoed.
        assert_eq!(echo(&metrics), (None, None));

        // Step DOWN: the echo must become the new size. The stale read returned
        // the launch size, which folds to "default", so this assertion catches the bug.
        apply_stream_update(&lever, 640, 360);
        assert!(
            wait_for_echo((Some(640), Some(360))),
            "the echo never followed the step down: {:?}",
            echo(&metrics)
        );

        // Step back UP to the launch size: the echo must STOP, since that absence is how a
        // consumer sees "back at the launch size".
        apply_stream_update(&lever, 1280, 720);
        assert!(
            wait_for_echo((None, None)),
            "the echo never returned to the launch default: {:?}",
            echo(&metrics)
        );

        gpipeline.set_state(gst::State::Null).unwrap();
    }

    // ── auto/pinned ownership of the external size ──────────────────────────────

    fn test_lever(
        metrics: &Arc<SessionMetrics>,
        launch: (i32, i32),
    ) -> Arc<pipeline::EncodeResolutionLever> {
        gst::init().unwrap();
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.encoder = crate::session::EncoderChoice::Openh264;
        let stream = crate::session::StreamParams {
            width: launch.0,
            height: launch.1,
            fps: 60,
            bitrate_kbps: 8000,
            h264_profile: "constrained-baseline".to_string(),
            codec: crate::session::Codec::H264,
            abr_floor_kbps: 0,
            mic: false,
        };
        let cfg = crate::session::SessionConfig::for_assignment_with(&settings, stream, None);
        let stage = pipeline::build_scale_stage_for_test(&cfg).unwrap();
        let encoder = gst::ElementFactory::make("identity").build().unwrap();
        pipeline::resolution_lever_with_echo(stage, encoder, metrics)
    }

    // A manual PATCH to a non-launch size pins the session; a PATCH back to the launch size
    // releases it. There is no wire field: "back to launch" IS the release.
    #[test]
    fn a_manual_stream_update_pins_and_the_launch_size_releases() {
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let lever = test_lever(&metrics, (1920, 1080));
        apply_stream_update(&lever, 1280, 720);
        assert!(lever.pinned(), "a non-launch manual size pins");
        assert_eq!(
            metrics
                .drain_window(std::time::Instant::now())
                .external_owner,
            None,
            "the owner key only appears once the size echo does"
        );
        apply_stream_update(&lever, 1920, 1080);
        assert!(!lever.pinned(), "back to launch releases the pin");
    }

    // A REFUSED manual update must not change ownership (the size never moved).
    #[test]
    fn a_refused_manual_stream_update_leaves_ownership_alone() {
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let lever = test_lever(&metrics, (1920, 1080));
        apply_stream_update(&lever, 3840, 2160); // above launch ⇒ refused
        assert!(!lever.pinned());
    }

    // A launch size on no ladder can still be stepped to itself, but nowhere else.
    #[test]
    fn an_unknown_ratio_session_has_only_its_own_rung() {
        let st = SessionDisplayState::new((1280, 1024), true);
        assert!(validate_display_update(&du_stream(1280, 1024), &st).is_ok());
        assert!(validate_display_update(&du_stream(1280, 720), &st).is_err());
    }

    // ── app-exit-before-frames classification (#463) ──────────────────────────
    // An app container exiting before producing a frame surfaced only as "media path
    // interrupted", and the decisive log lines died with the --rm container.

    /// #749: a launch that boots an app never reports a plain `running` first.
    #[test]
    fn a_launch_that_boots_an_app_reports_running_as_app_booting() {
        use crate::messages::SessionKind;
        for kind in [None, Some(SessionKind::Play)] {
            assert!(matches!(
                running_report(true, kind),
                SessionEvent::AppBooting
            ));
            assert!(matches!(running_report(false, kind), SessionEvent::Running));
        }
        // A parked Steam draws nothing: plain `running` even with a container.
        assert!(matches!(
            running_report(true, Some(SessionKind::Parked)),
            SessionEvent::Running
        ));
    }

    #[test]
    fn an_app_that_never_presented_is_classified_early_with_its_log_tail() {
        let logs = vec![
            "Steam needs to be online to update".to_string(),
            "Please confirm your network connection and try again.".to_string(),
        ];
        match app_exit_event(AppExitStatus::Code(0), false, logs.clone()) {
            SessionEvent::AppFailed {
                reason,
                reason_code,
                app_log_tail,
            } => {
                assert_eq!(reason_code, REASON_APP_EXITED_EARLY);
                assert_eq!(app_log_tail, logs, "the captured log must travel with it");
                assert!(
                    reason.contains("before producing any video"),
                    "the reason must say what actually happened: {reason}"
                );
                assert!(
                    reason.contains("code 0"),
                    "the exit code must be named: {reason}"
                );
            }
            other => panic!("expected AppFailed, got {other:?}"),
        }
    }

    /// A clean exit code 0 is the #463 shape and must NOT be softened into
    /// "app exited (0)" when nothing was ever on screen.
    #[test]
    fn early_exit_classification_is_independent_of_the_exit_code() {
        for status in [
            AppExitStatus::Code(0),
            AppExitStatus::Code(137),
            AppExitStatus::OomKilled,
            AppExitStatus::Unknown,
        ] {
            match app_exit_event(status, false, vec![]) {
                SessionEvent::AppFailed {
                    reason_code,
                    reason,
                    ..
                } => {
                    assert_eq!(reason_code, REASON_APP_EXITED_EARLY, "{status:?}");
                    assert!(
                        reason.contains("produced no log output"),
                        "an empty capture must say so rather than looking like a missing feature: {reason}"
                    );
                }
                other => panic!("{status:?}: expected AppFailed, got {other:?}"),
            }
        }
    }

    /// An app that streamed and then exited is a different event: its wording must stay
    /// unchanged, and it must not acquire a reason code the UI renders as an early exit.
    #[test]
    fn an_app_that_presented_keeps_the_existing_failure_wording() {
        match app_exit_event(AppExitStatus::Code(1), true, vec!["noise".to_string()]) {
            SessionEvent::Failed(reason) => assert_eq!(reason, "app exited with code 1"),
            other => panic!("expected the unchanged Failed variant, got {other:?}"),
        }
        match app_exit_event(AppExitStatus::OomKilled, true, vec![]) {
            SessionEvent::Failed(reason) => assert_eq!(reason, "app container OOM-killed"),
            other => panic!("expected the unchanged Failed variant, got {other:?}"),
        }
    }

    /// #1770: every presented app-exit reason is recognised as one, so `end_reason` says
    /// `app_exited`; a reason built elsewhere is not.
    #[test]
    fn every_app_exit_failure_reason_is_recognised() {
        for status in [
            AppExitStatus::OomKilled,
            AppExitStatus::Code(0),
            AppExitStatus::Code(124),
            AppExitStatus::Unknown,
        ] {
            assert!(crate::session::runner::is_app_exit_failure(
                &crate::session::runner::app_exit_failure_reason(status)
            ));
        }
        assert!(!crate::session::runner::is_app_exit_failure(
            "idle: transport lost"
        ));
    }

    // ── swap readiness gate (black-screen fix) ────────────────────────────────
    // A compositor frame is NOT evidence the app has drawn: gst-wayland-display renders its
    // empty scene whether or not a client surface is mapped, which is how a live swap
    // re-pointed the encoder 3 ms after the container launched and cut to black.

    #[test]
    fn compositor_frames_alone_never_satisfy_an_app_swap() {
        let mut baseline = None;
        // Hundreds of compositor frames, zero app-surface commits: still not ready.
        assert!(!swap_source_ready(true, Some(0), 1, &mut baseline));
        assert!(!swap_source_ready(true, Some(0), 600, &mut baseline));
        assert_eq!(baseline, None, "no commit observed ⇒ no frame baseline yet");
    }

    #[test]
    fn app_swap_needs_a_compositor_frame_after_the_first_app_commit() {
        let mut baseline = None;
        // First commit seen at frame 42: that frame may predate the commit, so it does not
        // count.
        assert!(!swap_source_ready(true, Some(1), 42, &mut baseline));
        assert_eq!(baseline, Some(42));
        assert!(!swap_source_ready(true, Some(3), 42, &mut baseline));
        // The next frame is necessarily post-commit, so it carries the app.
        assert!(swap_source_ready(true, Some(3), 43, &mut baseline));
    }

    #[test]
    fn generations_with_no_app_container_fall_back_to_the_compositor_frame() {
        // No app surface will ever commit, so waiting for one times out every swap.
        let mut baseline = None;
        assert!(!swap_source_ready(false, None, 0, &mut baseline));
        assert!(swap_source_ready(false, None, 1, &mut baseline));
    }

    #[test]
    fn a_compositor_without_the_commit_counter_degrades_to_the_old_gate() {
        // An image without the app-cadence patch exports no counter: degrade (with a WARN
        // at the call site) rather than making every swap fail.
        let mut baseline = None;
        assert!(!swap_source_ready(true, None, 0, &mut baseline));
        assert!(swap_source_ready(true, None, 1, &mut baseline));
    }

    #[test]
    fn swap_app_ready_timeout_rejects_junk_and_zero() {
        // A typo in the env override must not make every swap fail instantly.
        assert_eq!(
            super::swap_app_ready_timeout(),
            Duration::from_millis(super::SWAP_APP_READY_TIMEOUT_DEFAULT_MS)
        );
    }

    // ── effective_media.audio.path ────────────────────────────────────────────
    // A session that fell back to silence must never be reportable as healthy or as a
    // deliberate test tone. The fallback sets `use_test_audio`, so precedence is the test.

    // ── effective_media.mic ───────────────────────────────────────────────────
    // Every gate must veto on its own: the control-plane grant, the host kill switch, and
    // the presence of an audio PeerConnection (the mic m-line rides it).

    #[test]
    fn mic_reports_negotiated_only_when_every_gate_passes() {
        assert_eq!(mic_state_label(true, false, true), "negotiated");
    }

    #[test]
    fn mic_reports_off_when_any_single_gate_vetoes() {
        // Not granted by the control plane.
        assert_eq!(mic_state_label(false, false, true), "off");
        // QUASAR_MIC_DISABLED=1 host kill switch.
        assert_eq!(mic_state_label(true, true, true), "off");
        // No audio PeerConnection to hang the m-line on.
        assert_eq!(mic_state_label(true, false, false), "off");
        assert_eq!(mic_state_label(false, true, false), "off");
    }

    #[test]
    fn audio_path_reports_sidecar_on_the_healthy_path() {
        assert_eq!(audio_path_label(false, false, false), "sidecar");
    }

    #[test]
    fn audio_path_reports_test_tone_when_deliberately_requested() {
        assert_eq!(audio_path_label(false, false, true), "test-tone");
    }

    #[test]
    fn audio_path_reports_silent_fallback_even_though_test_audio_is_set() {
        // The degraded path flips use_test_audio to swap pulsesrc for audiotestsrc. With
        // the precedence reversed, a MUTE session would advertise an intentional test tone.
        assert_eq!(audio_path_label(false, true, true), "silent-fallback");
    }

    #[test]
    fn audio_path_reports_disabled_regardless_of_other_flags() {
        // QUASAR_AUDIO_DISABLED strips the audio m-line (#304), so nothing can degrade.
        assert_eq!(audio_path_label(true, true, true), "disabled");
        assert_eq!(audio_path_label(true, false, false), "disabled");
    }

    #[test]
    fn vulkan_context_identity_is_the_embedded_object_pointer() {
        gstreamer::init().unwrap();
        let object = gstreamer::Pipeline::new();
        let expected = object.as_ptr() as usize;
        let mut context = gstreamer::Context::new(VULKAN_DEVICE_CONTEXT, true);
        context
            .get_mut()
            .unwrap()
            .structure_mut()
            .set(VULKAN_DEVICE_CONTEXT, &object);
        assert_eq!(
            context_object_identity(&context, VULKAN_DEVICE_CONTEXT),
            Some(expected)
        );
    }

    fn device_context(object: &gstreamer::Pipeline) -> gstreamer::Context {
        let mut context = gstreamer::Context::new(VULKAN_DEVICE_CONTEXT, true);
        context
            .get_mut()
            .unwrap()
            .structure_mut()
            .set(VULKAN_DEVICE_CONTEXT, object);
        context
    }

    #[test]
    fn retained_vulkan_context_rejects_replacement_device_drift() {
        gstreamer::init().unwrap();
        let expected = gstreamer::Pipeline::new();
        let replacement = gstreamer::Pipeline::new();
        let expected_context = device_context(&expected);
        let bridge = VulkanContextBridge {
            instance: gstreamer::Context::new("gst.vulkan.instance", true),
            device: expected_context.clone(),
            device_identity: expected.as_ptr() as usize,
        };
        assert!(bridge.assert_device_context(&expected_context).is_ok());
        assert!(bridge
            .assert_device_context(&device_context(&replacement))
            .is_err());
    }

    #[test]
    fn sctp_stop_race_waits_for_late_intentional_stop() {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signal = stop.clone();
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            signal.store(true, Ordering::Relaxed);
        });

        assert!(stop_requested_for_transport_error(
            &stop,
            "SCTP association went into error state"
        ));
        setter.join().unwrap();
    }

    #[test]
    fn non_sctp_transport_error_does_not_wait_for_future_stop() {
        let stop = std::sync::atomic::AtomicBool::new(false);
        assert!(!stop_requested_for_transport_error(
            &stop,
            "encoder device was lost"
        ));
        assert!(is_sctp_association_error(
            "encode pipeline error: SCTP association went into error state"
        ));
        assert!(!is_sctp_association_error("ICE connection failed"));
    }

    /// The exact text three live sessions failed with. It must classify as a peer
    /// disconnect, NOT as a generic encode failure.
    const GPU_TEST_20260725_SCTP_ERROR: &str = "encode pipeline error: Could not write to resource. \
         (gstsctpenc.c(898): on_sctp_association_state_changed: SCTP association went into error state)";

    #[test]
    fn classifies_the_live_gpu_test_sctp_association_error() {
        assert!(is_sctp_association_error(GPU_TEST_20260725_SCTP_ERROR));
        // The GError message alone names nothing: only the debug half carries the
        // signature, so classification MUST run over `error` + `debug` concatenated.
        assert!(!is_sctp_association_error("Could not write to resource."));
        assert!(is_sctp_association_error(&format!(
            "{} {:?}",
            "Could not write to resource.",
            Some(
                "gstsctpenc.c(898): on_sctp_association_state_changed (): \
                 /GstPipeline:enc/GstWebRTCBin:webrtc/GstSctpEnc:sctpenc0: \
                 SCTP association went into error state"
            )
        )));
    }

    #[test]
    fn sctp_classifier_matches_defensively_but_not_unrelated_errors() {
        // Case-insensitive; element-name and cause-text shapes both hit.
        assert!(is_sctp_association_error("sctp association shutdown"));
        assert!(is_sctp_association_error(
            "SCTP ASSOCIATION WENT INTO ERROR STATE"
        ));
        assert!(is_sctp_association_error(
            "GstSctpDec:sctpdec0: Failed to parse SCTP packet"
        ));
        for s in [
            "encode pipeline error: Internal data stream error",
            "container launch failed: no such image",
            "not-negotiated: caps mismatch",
            "ICE connection failed",
            "VK_ERROR_DEVICE_LOST",
            "",
        ] {
            assert!(!is_sctp_association_error(s), "false positive on {s:?}");
        }
    }

    /// A peer disconnect must never be mistaken for a GPU fault: it would feed the
    /// GPU-global device-lost detector and trip a drain + agent restart.
    #[test]
    fn sctp_error_is_not_a_vulkan_device_loss() {
        assert!(!super::vulkan_fault::is_device_lost(
            GPU_TEST_20260725_SCTP_ERROR
        ));
    }

    /// The peer-disconnect terminal event is a clean `stopped` with a detail and NO
    /// error_message.
    #[test]
    fn peer_disconnect_stop_event_carries_detail_and_no_error() {
        let event = SessionEvent::Stopped {
            bytes_used: None,
            detail: Some(super::PEER_DISCONNECT_DETAIL),
        };
        match event {
            SessionEvent::Stopped { detail, .. } => {
                assert_eq!(
                    detail,
                    Some("peer disconnected: WebRTC data channel closed")
                )
            }
            other => panic!("expected Stopped, got {other:?}"),
        }
    }

    /// Amendment 92 (#1005): the peer-rejoin grace holds the session past the instant the
    /// peer disconnect used to end it, and its deadline ends it on today's clean
    /// peer-disconnect path. Guards the disposition and the ten seconds; the live suite
    /// (`takeover_tests`) covers what the runner emits and every attach that clears it.
    #[test]
    fn the_peer_rejoin_grace_holds_until_its_deadline_then_ends_with_the_exact_detail() {
        assert_eq!(PEER_REJOIN_GRACE, Duration::from_secs(10));
        let mut own = Owned::default();
        let started = Instant::now();
        assert!(!own.grace_ends(started + PEER_REJOIN_GRACE), "no grace");

        own.grace.get_or_insert(started);
        // A second association error from the same transport does not restart the clock.
        own.grace.get_or_insert(started + Duration::from_secs(3));
        assert!(!own.grace_ends(started));
        assert!(
            !own.grace_ends(started + Duration::from_secs(9)),
            "the grace holds the session before its deadline"
        );

        // A reload's new peer clears the grace: the session continues, so nothing ends.
        own.new_transport();
        assert!(
            !own.grace_ends(started + PEER_REJOIN_GRACE),
            "a cleared grace cannot end the session"
        );
        own.grace = Some(started);
        assert!(
            own.grace_ends(started + PEER_REJOIN_GRACE),
            "the deadline ends the session"
        );
        assert!(own.closed());
    }

    /// A game exit tells the browser why on the `stopping` row too, before the container
    /// stop finishes, and keeps it on `stopped` (#726). The web client matches this text.
    #[test]
    fn game_exit_carries_its_detail_on_stopping_and_stopped() {
        assert_eq!(super::GAME_EXITED_DETAIL, "game exited");
        match SessionEvent::StoppingWith(super::GAME_EXITED_DETAIL) {
            SessionEvent::StoppingWith(detail) => assert_eq!(detail, "game exited"),
            other => panic!("expected StoppingWith, got {other:?}"),
        }
        match (SessionEvent::Stopped {
            bytes_used: None,
            detail: Some(super::GAME_EXITED_DETAIL),
        }) {
            SessionEvent::Stopped { detail, .. } => assert_eq!(detail, Some("game exited")),
            other => panic!("expected Stopped, got {other:?}"),
        }
    }

    #[test]
    fn vulkan_effective_media_reports_shared_render_device() {
        assert_eq!(
            effective_encoder_device_path(Some("vulkanh264enc"), None, "/dev/dri/renderD128")
                .as_deref(),
            Some("/dev/dri/renderD128")
        );
        assert_eq!(
            effective_encoder_device_path(
                Some("vah264enc"),
                Some("/dev/dri/renderD129".into()),
                "/dev/dri/renderD128"
            )
            .as_deref(),
            Some("/dev/dri/renderD129")
        );
        assert_eq!(
            effective_encoder_device_path(Some("openh264enc"), None, "software"),
            None
        );
    }

    #[test]
    fn diagnostic_flood_is_bounded_and_exactly_counted() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let interval = Arc::new(AtomicU64::new(0));
        let total = Arc::new(AtomicU64::new(0));
        let diagnostics = DiagnosticEventTx::new(tx, interval.clone(), total.clone());
        for i in 0..10 {
            diagnostics.try_emit(
                "session".to_string(),
                TraceEvent {
                    ts_unix_ms: i,
                    event: "flood",
                    payload: serde_json::json!({ "i": i }),
                },
            );
        }
        assert_eq!(interval.load(Ordering::Relaxed), 8);
        assert_eq!(total.load(Ordering::Relaxed), 8);
        assert_eq!(rx.try_recv().unwrap().1.ts_unix_ms, 0);
        assert_eq!(rx.try_recv().unwrap().1.ts_unix_ms, 1);
        assert!(rx.try_recv().is_err());

        assert_eq!(interval.swap(0, Ordering::Relaxed), 8);
        assert_eq!(interval.load(Ordering::Relaxed), 0);
        assert_eq!(total.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn bounded_critical_lane_backpressures_without_drop_or_reorder() {
        let (critical_tx, mut critical_rx) = tokio::sync::mpsc::channel(1);
        let producer = std::thread::spawn(move || {
            for i in 0..100_u64 {
                critical_tx
                    .blocking_send((
                        "session".to_string(),
                        if i == 99 {
                            SessionEvent::Stopped {
                                bytes_used: Some(i),
                                detail: None,
                            }
                        } else {
                            SessionEvent::SwapRolledBack(i.to_string())
                        },
                    ))
                    .unwrap();
            }
        });

        for i in 0..100_u64 {
            let (_, event) = critical_rx.blocking_recv().unwrap();
            if i == 99 {
                assert!(matches!(
                    event,
                    SessionEvent::Stopped {
                        bytes_used: Some(99),
                        detail: None,
                    }
                ));
            } else {
                assert!(
                    matches!(event, SessionEvent::SwapRolledBack(ref n) if n == &i.to_string())
                );
            }
        }
        producer.join().unwrap();
        assert!(critical_rx.try_recv().is_err());
    }

    // Idle-reap policy.
    #[test]
    fn zero_window_never_reaps() {
        assert!(idle_reap_reason(
            Duration::ZERO,
            Duration::from_secs(9999),
            false,
            None,
            false,
            false
        )
        .is_none());
    }

    #[test]
    fn never_connected_reaps_after_window() {
        // Before the window, ICE may still be negotiating.
        assert!(
            idle_reap_reason(WINDOW, Duration::from_secs(60), false, None, false, false).is_none()
        );
        assert!(idle_reap_reason(WINDOW, WINDOW, false, None, false, false).is_some());
        assert!(
            idle_reap_reason(WINDOW, Duration::from_secs(200), false, None, false, false).is_some()
        );
    }

    #[test]
    fn connected_then_healthy_is_kept() {
        assert!(
            idle_reap_reason(WINDOW, Duration::from_secs(9999), true, None, false, false).is_none()
        );
    }

    #[test]
    fn connected_then_briefly_gone_is_kept() {
        // A blip under the window must not reap an established session (schema.md
        // invariant #4: transport state is not session state).
        assert!(idle_reap_reason(
            WINDOW,
            Duration::from_secs(9999),
            true,
            Some(Duration::from_secs(5)),
            false,
            false
        )
        .is_none());
    }

    #[test]
    fn connected_then_durably_gone_reaps() {
        assert!(idle_reap_reason(
            WINDOW,
            Duration::from_secs(9999),
            true,
            Some(WINDOW),
            false,
            false
        )
        .is_some());
    }

    // ── #1179 the client on either transport ───────────────────────────────────
    use gstreamer_webrtc::WebRTCICEConnectionState as Ice;

    /// The runner's idle-reap bookkeeping over 1 s ticks of (ICE state, WebTransport client
    /// attached): the second it reaps at, if any. A WebTransport client is accepted when it
    /// attaches; a WebRTC peer whose ICE moves off `New` had its first answer applied.
    fn reaped_at(ticks: impl IntoIterator<Item = (Ice, bool)>) -> Option<u64> {
        use super::super::owner::{VideoRrSample, VideoStatsReading, DEFAULT_RTCP_INTERVAL};
        let (t0, mut own, mut client) = (Instant::now(), Owned::default(), 0);
        own.set_video_transport(0);
        let mut packets = 0u64;
        for (t, (ice, wt_attached)) in (0u64..).zip(ticks) {
            let now = t0 + Duration::from_secs(t);
            let holds = matches!(own.owner, Owner::Wt { left: false, .. });
            if wt_attached && !holds {
                client += 1;
                own.wt_accepted(client);
            } else if !wt_attached && holds {
                own.wt_left(client, now);
            }
            if ice != Ice::New && !wt_attached && !matches!(own.owner, Owner::WebRtc(_)) {
                assert!(own.webrtc_applied(0, own.epoch()));
            }
            let connected = ice_is_connected(ice);
            if connected {
                packets += 60;
            }
            let reading = VideoReading {
                ice,
                connected,
                video_kept: connected,
                sending: connected,
                stats: Some(VideoStatsReading {
                    rr: (packets > 0).then_some(VideoRrSample {
                        video_ssrc: 0x1111_2222,
                        remote_ssrc: 0x3333_4444,
                        packets_received: Some(packets),
                        ext_highest_seq: None,
                        rr_timestamp: None,
                    }),
                    selected_pair: None,
                    configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                    read_started_at: None,
                }),
            };
            own.observe_video_poll(0, &reading, now);
            own.fold(own.link(0, client_link(ice, own.ever_connected)), now);
            let unhealthy_for = own.lost_since.map(|s| now - s);
            let running_for = Duration::from_secs(t);
            if idle_reap_reason(
                WINDOW,
                running_for,
                own.ever_connected,
                unhealthy_for,
                false,
                own.deadline.is_some(),
            )
            .is_some()
            {
                return Some(t);
            }
        }
        None
    }

    fn secs(n: u64, tick: (Ice, bool)) -> impl Iterator<Item = (Ice, bool)> {
        std::iter::repeat_n(tick, n as usize)
    }

    #[test]
    fn a_streaming_webtransport_session_is_never_reaped() {
        // Its WebRTC fallback is never answered, so ICE stays `New` for the whole session.
        let ticks = secs(5, (Ice::New, false)).chain(secs(600, (Ice::New, true)));
        assert_eq!(reaped_at(ticks), None);
    }

    #[test]
    fn a_webtransport_client_that_never_attaches_is_reaped_after_the_window() {
        assert_eq!(reaped_at(secs(600, (Ice::New, false))), Some(120));
    }

    #[test]
    fn a_webtransport_client_that_leaves_is_reaped_a_window_later() {
        let ticks = secs(300, (Ice::New, true)).chain(secs(600, (Ice::New, false)));
        assert_eq!(reaped_at(ticks), Some(300 + 120));
    }

    #[test]
    fn a_webtransport_reconnect_inside_the_window_keeps_the_session() {
        let ticks = secs(300, (Ice::New, true))
            .chain(secs(100, (Ice::New, false)))
            .chain(secs(600, (Ice::New, true)));
        assert_eq!(reaped_at(ticks), None);
    }

    #[test]
    fn a_webtransport_client_that_falls_back_to_webrtc_keeps_the_session() {
        let ticks = secs(300, (Ice::New, true))
            .chain(secs(10, (Ice::New, false)))
            .chain(secs(5, (Ice::Checking, false)))
            .chain(secs(600, (Ice::Connected, false)));
        assert_eq!(reaped_at(ticks), None);
    }

    #[test]
    fn webrtc_links_read_as_before() {
        assert_eq!(client_link(Ice::Connected, false), Some(true));
        assert_eq!(client_link(Ice::Completed, true), Some(true));
        assert_eq!(client_link(Ice::Disconnected, true), Some(false));
        assert_eq!(client_link(Ice::Failed, false), Some(false));
        assert_eq!(client_link(Ice::New, false), None);
        // An ICE restart after a connection gets a fresh clock, as it always did.
        assert_eq!(client_link(Ice::Checking, true), None);
        let mut own = Owned::default();
        own.set_video_transport(7);
        assert!(own.webrtc_applied(7, 0));
        // A WebTransport client attached is connected whatever ICE says.
        own.wt_accepted(1);
        assert_eq!(own.link(7, Some(false)), Some(true));
        // A failed transport stays gone through a restart and at ICE alone (#1781).
        own.set_video_transport(8);
        assert!(own.webrtc_applied(8, 0));
        own.deadline = Some(Instant::now());
        assert_eq!(own.link(8, Some(true)), Some(false));
        // Only the owner's transport is read: another's ICE is nobody's link.
        own.deadline = None;
        assert_eq!(own.link(9, Some(false)), None);
    }

    /// One second of the idle-reap simulation. The current video transport reads `ice`, its
    /// aggregate state (`dtls`), whether its answer kept the video m-line and whether the host
    /// sends to it; a WebTransport client is attached (`wt`). Events, in the runner's order: a
    /// WebTransport client accepted since the last tick (`hello`), a new peer's answer
    /// replacing the video transport (whose last reading is `retired_reads`, or the previous
    /// tick's), the current transport's first answer applied, a runtime adopted. Then the
    /// tick's reading, and the reap unless inside amendment 92's grace.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RrMode {
        /// Peer sends advancing RTCP receiver reports every `period` seconds.
        Advancing { period: u64 },
        /// `get-stats` succeeds with the stale previous RR sample (no advance).
        Frozen,
        /// `get-stats` succeeds with no `remote-inbound-rtp` entry yet.
        Absent,
        /// `get-stats` cannot be read (no element / promise error).
        Unreadable,
    }

    #[derive(Clone, Copy)]
    struct Tick {
        ice: Ice,
        dtls: bool,
        video_kept: bool,
        sending: bool,
        rr: RrMode,
        wt: bool,
        hello: bool,
        replaced: bool,
        retired_reads: Option<Ice>,
        answered: bool,
        in_place: bool,
        adopted: bool,
        watched: bool,
    }

    fn at(ice: Ice) -> Tick {
        Tick {
            ice,
            dtls: ice_is_connected(ice),
            video_kept: true,
            sending: true,
            rr: if ice_is_connected(ice) {
                RrMode::Advancing { period: 1 }
            } else {
                RrMode::Frozen
            },
            wt: false,
            hello: false,
            replaced: false,
            retired_reads: None,
            answered: false,
            in_place: false,
            adopted: false,
            watched: true,
        }
    }

    impl Tick {
        fn wt(self) -> Self {
            Self { wt: true, ..self }
        }
        fn hello(self) -> Self {
            Self {
                hello: true,
                ..self
            }
        }
        /// A new peer's answer replaced the transport, and its first answer was applied.
        fn replaced(self) -> Self {
            Self {
                replaced: true,
                answered: true,
                ..self
            }
        }
        /// A new peer's answer replaced the transport, and the replacement goes unanswered.
        fn replaced_unanswered(self) -> Self {
            Self {
                replaced: true,
                answered: false,
                ..self
            }
        }
        /// The same, the old transport having read `ice` since the last tick.
        fn replaced_after(self, ice: Ice) -> Self {
            Self {
                retired_reads: Some(ice),
                ..self.replaced()
            }
        }
        /// The transport's first answer.
        fn answered(self) -> Self {
            Self {
                answered: true,
                ..self
            }
        }
        /// An answer after the transport's first, applied in place.
        fn answered_in_place(self) -> Self {
            Self {
                in_place: true,
                ..self
            }
        }
        fn adopted(self) -> Self {
            Self {
                adopted: true,
                ..self
            }
        }
        fn in_grace(self) -> Self {
            Self {
                watched: false,
                ..self
            }
        }
        fn dtls_pending(self) -> Self {
            Self {
                dtls: false,
                ..self
            }
        }
        fn video_refused(self) -> Self {
            Self {
                video_kept: false,
                ..self
            }
        }
        fn not_sending(self) -> Self {
            Self {
                sending: false,
                ..self
            }
        }
        fn rr_every(self, period: u64) -> Self {
            Self {
                rr: RrMode::Advancing { period },
                ..self
            }
        }
        fn rr_frozen(self) -> Self {
            Self {
                rr: RrMode::Frozen,
                ..self
            }
        }
        fn no_rr(self) -> Self {
            Self {
                rr: RrMode::Absent,
                ..self
            }
        }
        fn unreadable_stats(self) -> Self {
            Self {
                rr: RrMode::Unreadable,
                ..self
            }
        }
    }

    fn run(n: u64, tick: Tick) -> impl Iterator<Item = Tick> {
        std::iter::repeat_n(tick, n as usize)
    }

    fn reaped_with_failures(ticks: impl IntoIterator<Item = Tick>) -> Option<u64> {
        simulate(ticks).0
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct SimOutcome {
        reaped_at: Option<u64>,
        reason: Option<&'static str>,
        ice_failed_logs: usize,
        evidence_lost_logs: usize,
    }

    /// The idle reap over `ticks`, through the runner's own steps on [`Owned`]. The launch
    /// transport's peer answered before the first tick. Returns the second the session is
    /// reaped at and how many ICE failures were logged.
    fn simulate(ticks: impl IntoIterator<Item = Tick>) -> (Option<u64>, usize) {
        let out = simulate_detail(true, ticks);
        (out.reaped_at, out.ice_failed_logs)
    }

    fn simulate_from_launch(
        launch_answered: bool,
        ticks: impl IntoIterator<Item = Tick>,
    ) -> (Option<u64>, usize) {
        let out = simulate_detail(launch_answered, ticks);
        (out.reaped_at, out.ice_failed_logs)
    }

    fn simulate_detail(launch_answered: bool, ticks: impl IntoIterator<Item = Tick>) -> SimOutcome {
        use super::super::media_evidence::SelectedPair;
        use super::super::owner::{VideoRrSample, VideoStatsReading, DEFAULT_RTCP_INTERVAL};
        let (t0, mut own) = (Instant::now(), Owned::default());
        own.set_video_transport(0);
        if launch_answered {
            assert!(own.webrtc_applied(0, own.epoch()));
        }
        let (mut generation, mut client) = (0u64, 0u64);
        let mut transport_since = None::<u64>;
        let (mut ice_failed_logs, mut evidence_lost_logs, mut last) = (0, 0, at(Ice::New));
        let mut packets_by_gen: u64 = 0;
        let pair = || {
            Some(SelectedPair {
                local: "192.0.2.10:50000".into(),
                remote: "198.51.100.7:41234".into(),
            })
        };
        let build_reading = |k: &Tick, t: u64, packets: &mut u64| -> VideoReading {
            let stats = match k.rr {
                RrMode::Unreadable => None,
                RrMode::Absent => Some(VideoStatsReading {
                    rr: None,
                    selected_pair: pair(),
                    configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                    read_started_at: None,
                }),
                RrMode::Frozen => Some(VideoStatsReading {
                    rr: (*packets > 0).then_some(VideoRrSample {
                        video_ssrc: 0x1111_2222,
                        remote_ssrc: 0x3333_4444,
                        packets_received: Some(*packets),
                        ext_highest_seq: None,
                        rr_timestamp: None,
                    }),
                    selected_pair: pair(),
                    configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                    read_started_at: None,
                }),
                RrMode::Advancing { period } => {
                    if *packets == 0 || (period > 0 && t.is_multiple_of(period)) {
                        *packets += 60;
                    }
                    Some(VideoStatsReading {
                        rr: Some(VideoRrSample {
                            video_ssrc: 0x1111_2222,
                            remote_ssrc: 0x3333_4444,
                            packets_received: Some(*packets),
                            ext_highest_seq: None,
                            rr_timestamp: None,
                        }),
                        selected_pair: pair(),
                        configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                        read_started_at: None,
                    })
                }
            };
            VideoReading {
                ice: k.ice,
                connected: k.dtls,
                video_kept: k.video_kept,
                sending: k.sending,
                stats,
            }
        };
        for (t, k) in (0u64..).zip(ticks) {
            let now = t0 + Duration::from_secs(t);
            if k.hello {
                client += 1;
                own.wt_accepted(client);
            }
            if !k.wt {
                own.wt_left(client, now);
            }
            if k.replaced {
                let was = Tick {
                    ice: k.retired_reads.unwrap_or(last.ice),
                    rr: RrMode::Frozen,
                    ..last
                };
                let was_reading = build_reading(&was, t, &mut packets_by_gen);
                let out = own.observe_video_poll(generation, &was_reading, now);
                ice_failed_logs += usize::from(out.log_ice_failed);
                evidence_lost_logs += usize::from(out.log_media_evidence_lost);
                own.retire_video_transport(generation);
                generation += 1;
                packets_by_gen = 0;
                own.set_video_transport(generation);
                own.new_transport();
                transport_since = Some(t);
            }
            if k.answered || k.in_place {
                own.webrtc_applied(generation, own.epoch());
            }
            if k.adopted {
                transport_since = Some(t);
                own.adopted();
            }
            let reading = build_reading(&k, t, &mut packets_by_gen);
            let out = own.observe_video_poll(generation, &reading, now);
            ice_failed_logs += usize::from(out.log_ice_failed);
            evidence_lost_logs += usize::from(out.log_media_evidence_lost);
            last = k;
            if !k.watched {
                continue;
            }
            let link = own.link(generation, client_link(k.ice, own.ever_connected));
            own.fold(link, now);
            let unhealthy_for = own.lost_since.map(|s| now - s);
            let running_for = Duration::from_secs(t - transport_since.unwrap_or(0));
            if let Some(reason) = idle_reap_reason(
                WINDOW,
                running_for,
                own.ever_connected,
                unhealthy_for,
                false,
                own.deadline.is_some(),
            ) {
                let age = own
                    .deadline
                    .map(|d| now.saturating_duration_since(d))
                    .or(unhealthy_for)
                    .unwrap_or(running_for);
                own.fire_idle_reap(age, "idle_timeout", reason);
                return SimOutcome {
                    reaped_at: Some(t),
                    reason: Some(reason),
                    ice_failed_logs,
                    evidence_lost_logs,
                };
            }
        }
        SimOutcome {
            reaped_at: None,
            reason: None,
            ice_failed_logs,
            evidence_lost_logs,
        }
    }

    /// #1781: a failed video transport starts the idle window, and a restart offer moving its
    /// ICE off `failed` does not renew it; the session ends at it.
    #[test]
    fn a_failed_video_transport_is_reaped_at_the_idle_window() {
        let t = run(60, at(Ice::Connected))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(reaped_with_failures(t), Some(60 + 120));
    }

    /// #1781 R6 Item 1 (B M1 / A A1): an ICE failure after `Disconnected` starts the
    /// failure-held deadline at the failure instant (no backdating to `Disconnected`) and
    /// reaps one idle window after the failure.
    #[test]
    fn a_failure_inside_a_running_window_keeps_its_deadline() {
        let t = run(60, at(Ice::Connected))
            .chain(run(10, at(Ice::Disconnected)))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(reaped_with_failures(t), Some(70 + 120));
    }

    /// #1781 R6 Item 1 (B M1 / A A1): `Disconnected` at t, `Failed` at t+20 s gives deadline
    /// origin = the failure, and a reap at failure + 120 s (not t + 120).
    #[test]
    fn r6_item1_disconnected_then_failed_reaps_at_failure_plus_120s() {
        let ticks = run(20, at(Ice::Completed).rr_every(5))
            .chain(run(20, at(Ice::Disconnected).rr_frozen()))
            .chain(run(1, at(Ice::Failed).rr_frozen()))
            .chain(run(600, at(Ice::Checking).rr_frozen()));
        let out = simulate_detail(true, ticks);
        assert_eq!(
            out.reaped_at,
            Some(40 + 120),
            "Disconnected at t=20 then Failed at t=40 must reap at failure + 120 s (160), not 20 + 120 (140)"
        );
        assert_eq!(out.reason, Some("idle: transport lost"));
        assert_eq!(out.ice_failed_logs, 1);
    }

    /// (a) A rebuild after the failure whose new transport does not come up keeps the original
    /// deadline: the replacement, its offer and answer neither end nor renew it.
    #[test]
    fn a_failed_rebuild_keeps_the_original_deadline() {
        let t = run(60, at(Ice::Connected))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(20, at(Ice::Checking)))
            .chain(run(1, at(Ice::New).replaced()))
            .chain(run(30, at(Ice::Checking)))
            .chain(run(600, at(Ice::Failed)));
        assert_eq!(reaped_with_failures(t), Some(60 + 120));
    }

    /// A session whose first transport failed before ever connecting is reaped a window
    /// after the failure, through a rebuild; with no failure, a window after its start.
    #[test]
    fn a_failed_first_connection_keeps_its_window_through_a_rebuild() {
        let t = run(30, at(Ice::Checking))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(1, at(Ice::New).replaced()))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(reaped_with_failures(t), Some(30 + 120));
        assert_eq!(reaped_with_failures(run(600, at(Ice::Checking))), Some(120));
    }

    /// Must 1: a failure-held deadline is the failure's, never connected or booting.
    #[test]
    fn a_failure_held_deadline_ignores_the_startup_reap_and_the_boot_exemption() {
        let reap = |running: u64, connected, lost: u64, booting| {
            idle_reap_reason(
                WINDOW,
                Duration::from_secs(running),
                connected,
                Some(Duration::from_secs(lost)),
                booting,
                true,
            )
        };
        assert_eq!(reap(9999, false, 119, false), None, "the startup window");
        assert_eq!(
            reap(0, false, 120, true),
            Some("idle: transport never established"),
            "booting"
        );
        assert_eq!(reap(0, true, 120, false), Some("idle: transport lost"));
    }

    /// Must 1: an adopting viewer whose answer lands on the transport it found (same
    /// certificate, never connected) holds the session: its failure starts the deadline.
    #[test]
    fn an_adopting_answer_in_place_selects_the_transport() {
        let t = run(60, at(Ice::Connected))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(30, at(Ice::Checking)))
            .chain(run(1, at(Ice::Checking).adopted()))
            .chain(run(1, at(Ice::Checking).answered_in_place()))
            .chain(run(27, at(Ice::Checking)))
            .chain(run(600, at(Ice::Failed)));
        assert_eq!(simulate(t), (Some(120 + 120), 2));
    }

    /// Without an adoption an in-place answer selects nothing: a WebTransport client holds.
    #[test]
    fn an_in_place_answer_after_a_webtransport_takeover_selects_nothing() {
        let t = run(1, at(Ice::New).wt().hello())
            .chain(run(1, at(Ice::Checking).wt().answered_in_place()))
            .chain(run(600, at(Ice::Failed).wt()));
        assert_eq!(simulate(t), (None, 0));
    }

    /// A deadline for a loss other than an ICE failure behaves as before: a replacement gets
    /// the whole window from its own start.
    #[test]
    fn a_replacement_during_a_non_failure_loss_gets_a_fresh_window() {
        let t = run(60, at(Ice::Connected))
            .chain(run(10, at(Ice::Disconnected)))
            .chain(run(1, at(Ice::Checking).replaced()))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(reaped_with_failures(t), Some(70 + 120));
    }

    /// A Disconnected blip followed by an ICE restart still gets a fresh clock.
    #[test]
    fn a_disconnected_blip_then_an_ice_restart_gets_a_fresh_clock() {
        let t = run(60, at(Ice::Connected))
            .chain(run(10, at(Ice::Disconnected)))
            .chain(run(50, at(Ice::Checking)))
            .chain(run(600, at(Ice::Disconnected)));
        assert_eq!(reaped_with_failures(t), Some(120 + 120));
    }

    /// A non-failure deadline still clears at ICE connected, DTLS or not.
    #[test]
    fn a_non_failure_deadline_still_clears_at_ice_connected() {
        let t = run(60, at(Ice::Connected))
            .chain(run(10, at(Ice::Disconnected)))
            .chain(run(50, at(Ice::Connected).dtls_pending()))
            .chain(run(600, at(Ice::Disconnected)));
        assert_eq!(reaped_with_failures(t), Some(120 + 120));
    }

    /// With no deadline running, a replacement transport gets the whole window from its own
    /// start, as before.
    #[test]
    fn a_replacement_with_no_deadline_running_gets_a_fresh_window() {
        let t = run(100, at(Ice::Connected))
            .chain(run(1, at(Ice::Checking).replaced()))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(reaped_with_failures(t), Some(100 + 120));
    }

    /// (b) Recovery clears the deadline once the current video transport is routed, not at
    /// ICE alone; a later restart then starts clean.
    #[test]
    fn recovery_clears_the_deadline_at_dtls_and_routing() {
        let ice_only = run(60, at(Ice::Connected))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(30, at(Ice::Checking)))
            .chain(run(600, at(Ice::Connected).dtls_pending()));
        assert_eq!(reaped_with_failures(ice_only), Some(60 + 120));

        let recovered = run(60, at(Ice::Connected))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(30, at(Ice::Checking)))
            .chain(run(10, at(Ice::Connected)))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(reaped_with_failures(recovered), None);
    }

    /// M1: a failure between ticks is taken from the transport a replacement queued on the
    /// same tick retires, so the failure deadline starts at the failure (no backdating to
    /// `Disconnected`) and is kept across later replacements rather than renewed.
    #[test]
    fn a_failure_seen_only_by_the_replacement_keeps_the_deadline() {
        let t = run(60, at(Ice::Connected))
            .chain(run(10, at(Ice::Disconnected)))
            .chain(run(1, at(Ice::Checking).replaced_after(Ice::Failed)))
            .chain(run(20, at(Ice::Checking)))
            .chain(run(1, at(Ice::New).replaced()))
            .chain(run(600, at(Ice::Checking)));
        let out = simulate_detail(true, t);
        assert_eq!(out.reaped_at, Some(70 + 120));
        assert_eq!(out.reason, Some("idle: transport lost"));
        assert_eq!(out.ice_failed_logs, 1);
    }

    /// M2: a replacement whose ICE and DTLS come up without a video route (its answer refused
    /// the video m-line, or the tail has not opened for it) is no recovery.
    #[test]
    fn a_connected_replacement_without_a_video_route_lets_the_deadline_expire() {
        for unrouted in [
            at(Ice::Connected).video_refused(),
            at(Ice::Connected).not_sending(),
        ] {
            let t = run(60, at(Ice::Connected))
                .chain(run(1, at(Ice::Failed)))
                .chain(run(10, at(Ice::Checking)))
                .chain(run(1, at(Ice::New).replaced()))
                .chain(run(600, unrouted));
            assert_eq!(reaped_with_failures(t), Some(60 + 120));
        }
    }

    /// M3: a WebTransport client that took the session and left between two ticks still
    /// ended the deadline; the window runs again from its leaving.
    #[test]
    fn a_webtransport_takeover_between_ticks_ends_the_deadline() {
        let t = run(60, at(Ice::Connected))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(30, at(Ice::Checking)))
            .chain(run(1, at(Ice::Failed).hello()))
            .chain(run(600, at(Ice::Failed)));
        assert_eq!(reaped_with_failures(t), Some(91 + 120));
    }

    /// M3: the WebRTC tail a WebTransport client displaced failing (while WT streams or
    /// after WT leaves) is not the session's transport: it logs nothing and starts no
    /// deadline of its own; the idle deadline runs from WT's departure and survives the
    /// fallback replacement until video is routed again.
    #[test]
    fn a_displaced_tail_failing_before_fallback_starts_no_deadline() {
        let t = run(60, at(Ice::Connected))
            .chain(run(1, at(Ice::Connected).not_sending().wt().hello()))
            .chain(run(19, at(Ice::Connected).not_sending().wt()))
            .chain(run(80, at(Ice::Failed).not_sending().wt()))
            .chain(run(5, at(Ice::Connected).not_sending()))
            .chain(run(35, at(Ice::Failed)))
            .chain(run(1, at(Ice::New).replaced()))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(simulate(t), (Some(160 + 120), 0));
    }

    /// M4: a failure first seen inside amendment 92's grace starts the deadline then; a rejoin
    /// just before the grace ends keeps it.
    #[test]
    fn a_failure_first_seen_during_the_rejoin_grace_starts_the_deadline_then() {
        let t = run(60, at(Ice::Connected))
            .chain(run(5, at(Ice::Disconnected).in_grace()))
            .chain(run(5, at(Ice::Failed).in_grace()))
            .chain(run(1, at(Ice::New).replaced()))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(reaped_with_failures(t), Some(65 + 120));
    }

    /// M5: a runtime adopted without a restream keeps the previous viewer's transport until
    /// the new viewer's answer replaces it; that transport's failure is not the new session's.
    #[test]
    fn an_adoption_ends_the_previous_viewers_failure() {
        let t = run(60, at(Ice::Connected))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(30, at(Ice::Checking)))
            .chain(run(1, at(Ice::Failed).adopted()))
            .chain(run(19, at(Ice::Failed)))
            .chain(run(1, at(Ice::New).replaced()))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(reaped_with_failures(t), Some(111 + 120));
    }

    /// M6: each transport that fails is logged once, and a replacement that fails too shares
    /// the original deadline.
    #[test]
    fn two_failing_transports_log_one_failure_each_and_share_the_deadline() {
        let t = run(60, at(Ice::Connected))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(10, at(Ice::Checking)))
            .chain(run(1, at(Ice::New).replaced()))
            .chain(run(20, at(Ice::Checking)))
            .chain(run(600, at(Ice::Failed)));
        assert_eq!(simulate(t), (Some(60 + 120), 2));
    }

    /// (d) An unused WebRTC tail failing while WebTransport carries the media is not the
    /// session's transport: it records nothing and never starts the deadline.
    #[test]
    fn an_idle_webtransport_tail_never_starts_the_deadline() {
        let streaming = run(1, at(Ice::New).wt().hello()).chain(run(600, at(Ice::Failed).wt()));
        assert_eq!(simulate(streaming), (None, 0));
        let left = run(1, at(Ice::New).wt().hello())
            .chain(run(299, at(Ice::New).wt()))
            .chain(run(600, at(Ice::Failed)));
        assert_eq!(simulate(left), (Some(300 + 120), 0));
    }

    /// An accepted WebTransport takeover ends the deadline.
    #[test]
    fn an_accepted_webtransport_takeover_ends_the_deadline() {
        let t = run(60, at(Ice::Connected))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(30, at(Ice::Checking)))
            .chain(run(1, at(Ice::Failed).wt().hello()))
            .chain(run(600, at(Ice::Failed).wt()));
        assert_eq!(reaped_with_failures(t), None);
    }

    /// (e) After a fallback from WebTransport, the running idle deadline from WT's departure
    /// survives the handoff (in-place at ICE Checking, across a later ICE failure and
    /// rebuild) until video is routed again (#1781).
    #[test]
    fn the_deadline_survives_a_fallback_handoff() {
        let t = run(1, at(Ice::New).wt().hello())
            .chain(run(299, at(Ice::New).wt()))
            .chain(run(10, at(Ice::New).answered()))
            .chain(run(20, at(Ice::Checking)))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(10, at(Ice::Checking)))
            .chain(run(1, at(Ice::New).replaced()))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(simulate_from_launch(false, t), (Some(300 + 120), 1));
    }

    /// #1781 Must 2: WT departure starts a running idle deadline that survives both an
    /// unanswered WebRTC replacement and an in-place WebRTC fallback sitting at ICE Checking
    /// (or ICE Connected without routed video), and clears only when video is routed again.
    #[test]
    fn wt_departure_deadline_survives_unanswered_replacement_and_in_place_checking() {
        // Unanswered WebRTC replacement after WT left at t=300.
        let unanswered_replacement = run(1, at(Ice::New).wt().hello())
            .chain(run(299, at(Ice::New).wt()))
            .chain(run(10, at(Ice::New)))
            .chain(run(1, at(Ice::New).replaced_unanswered()))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(
            simulate_from_launch(false, unanswered_replacement),
            (Some(300 + 120), 0),
            "unanswered replacement must not drop the WT departure deadline"
        );

        // In-place fallback after WT left at t=300, staying in ICE Checking (never failing).
        let in_place_checking = run(1, at(Ice::New).wt().hello())
            .chain(run(299, at(Ice::New).wt()))
            .chain(run(1, at(Ice::New).answered()))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(
            simulate_from_launch(false, in_place_checking),
            (Some(300 + 120), 0),
            "in-place fallback must not drop the WT departure deadline at ICE Checking"
        );

        // In-place fallback reaching ICE Connected without routed video does not clear it.
        for unrouted in [
            at(Ice::Connected).dtls_pending(),
            at(Ice::Connected).video_refused(),
            at(Ice::Connected).not_sending(),
        ] {
            let t = run(1, at(Ice::New).wt().hello())
                .chain(run(299, at(Ice::New).wt()))
                .chain(run(1, at(Ice::New).answered()))
                .chain(run(600, unrouted));
            assert_eq!(
                simulate_from_launch(false, t),
                (Some(300 + 120), 0),
                "unrouted video must not clear the WT departure deadline"
            );
        }

        // Routed video clears the WT departure deadline.
        let recovered = run(1, at(Ice::New).wt().hello())
            .chain(run(299, at(Ice::New).wt()))
            .chain(run(1, at(Ice::New).answered()))
            .chain(run(10, at(Ice::Checking)))
            .chain(run(10, at(Ice::Connected)))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(
            simulate_from_launch(false, recovered),
            (None, 0),
            "routed video must clear the WT departure deadline"
        );
    }

    /// (f) A rejoin inside amendment 92's grace keeps the original deadline until the video
    /// recovers.
    #[test]
    fn a_rejoin_keeps_the_original_deadline() {
        let t = run(60, at(Ice::Connected))
            .chain(run(1, at(Ice::Failed)))
            .chain(run(10, at(Ice::Checking)))
            .chain(run(5, at(Ice::Failed).in_grace()))
            .chain(run(1, at(Ice::New).replaced()))
            .chain(run(600, at(Ice::Checking)));
        assert_eq!(reaped_with_failures(t), Some(60 + 120));
    }

    /// A failure is recorded once, and again after the media path was routed.
    #[test]
    fn a_failure_is_recorded_once_per_failure() {
        use super::super::owner::{VideoRrSample, VideoStatsReading, DEFAULT_RTCP_INTERVAL};
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));
        let poll = |ice, local, packets: Option<u64>| VideoReading {
            ice,
            connected: local,
            video_kept: local,
            sending: local,
            stats: Some(VideoStatsReading {
                rr: packets.map(|p| VideoRrSample {
                    video_ssrc: 1,
                    remote_ssrc: 2,
                    packets_received: Some(p),
                    ext_highest_seq: None,
                    rr_timestamp: None,
                }),
                selected_pair: None,
                configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                read_started_at: None,
            }),
        };
        // Establish transport 1 as a class (a) reporting transport via two advancing RRs
        // (Item 9) before failing.
        assert!(
            !own.observe_video_poll(1, &poll(Ice::Connected, true, Some(5)), t0)
                .log_ice_failed
        );
        assert!(
            !own.observe_video_poll(
                1,
                &poll(Ice::Connected, true, Some(8)),
                t0 + Duration::from_millis(500)
            )
            .log_ice_failed
        );
        assert!(
            !own.observe_video_poll(
                1,
                &poll(Ice::Checking, false, None),
                t0 + Duration::from_secs(1)
            )
            .log_ice_failed
        );
        assert!(
            own.observe_video_poll(
                1,
                &poll(Ice::Failed, false, None),
                t0 + Duration::from_secs(2)
            )
            .log_ice_failed
        );
        assert!(
            !own.observe_video_poll(
                1,
                &poll(Ice::Failed, false, None),
                t0 + Duration::from_secs(3)
            )
            .log_ice_failed,
            "once"
        );
        assert!(
            !own.observe_video_poll(
                1,
                &poll(Ice::Connected, false, None),
                t0 + Duration::from_secs(4)
            )
            .log_ice_failed
        );
        assert!(own.deadline.is_some(), "ICE alone is no recovery");
        assert!(
            !own.observe_video_poll(
                1,
                &poll(Ice::Connected, true, None),
                t0 + Duration::from_secs(5)
            )
            .log_ice_failed
        );
        assert!(
            own.deadline.is_some(),
            "on a reporting transport, ICE + DTLS + sending without RR is no recovery"
        );
        // First reading carrying an RR after the failure establishes the post-failure
        // baseline without clearing the deadline (#1781 R7 A6: prior rr-less polls keep
        // `rebaseline_after` set).
        assert!(
            !own.observe_video_poll(
                1,
                &poll(Ice::Connected, true, Some(10)),
                t0 + Duration::from_secs(6)
            )
            .log_ice_failed
        );
        assert!(
            own.deadline.is_some(),
            "first RR after failure is the post-failure baseline and does not clear yet"
        );
        assert!(
            !own.observe_video_poll(
                1,
                &poll(Ice::Connected, true, Some(12)),
                t0 + Duration::from_secs(7)
            )
            .log_ice_failed
        );
        assert!(
            own.deadline.is_none(),
            "routed video with advancing RR clears the deadline"
        );
        assert!(
            own.observe_video_poll(
                1,
                &poll(Ice::Failed, false, Some(12)),
                t0 + Duration::from_secs(8)
            )
            .log_ice_failed,
            "a new failure"
        );
    }

    /// #1781 R4 T1: the +25.2 s lab case — ICE fails at +25 s, then flips to Completed +
    /// Connected + video_kept + sending on another pair with NO RTCP RR advance. The
    /// deadline must stay armed and fire 120 s after the failure with the peer-loss reason.
    #[test]
    fn t1_false_completed_without_rr_advance_keeps_deadline_and_reaps_at_120s() {
        let mut outcome = None;
        let lines = crate::test_log::logged(|| {
            let ticks = run(25, at(Ice::Connected).rr_every(5))
                .chain(run(1, at(Ice::Failed).rr_frozen()))
                .chain(run(600, at(Ice::Completed).rr_frozen()));
            outcome = Some(simulate_detail(true, ticks));
        });
        let out = outcome.unwrap();
        assert_eq!(out.reaped_at, Some(25 + 120));
        assert_eq!(out.reason, Some("idle: transport lost"));
        assert_eq!(out.ice_failed_logs, 1);
        assert!(
            !lines.iter().any(|l| l.contains("idle-deadline-cleared")),
            "false Completed without RR advance must never clear the deadline: {lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("idle-deadline-started") && l.contains("ice_failed"))
                .count(),
            1,
            "expected one idle-deadline-started line: {lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("idle-deadline-fired") && l.contains("idle_timeout"))
                .count(),
            1,
            "expected one idle-deadline-fired line: {lines:?}"
        );
    }

    /// #1781 R4 T2: same +25.2 s case, WITH RTCP RR advancing — the deadline clears and
    /// `idle-deadline-cleared` cause=`video_received` is logged exactly once.
    #[test]
    fn t2_completed_with_rr_advance_clears_deadline_and_logs_once() {
        let mut outcome = None;
        let lines = crate::test_log::logged(|| {
            let ticks = run(25, at(Ice::Connected).rr_every(5))
                .chain(run(1, at(Ice::Failed).rr_frozen()))
                .chain(run(5, at(Ice::Completed).rr_frozen()))
                .chain(run(200, at(Ice::Completed).rr_every(5)));
            outcome = Some(simulate_detail(true, ticks));
        });
        let out = outcome.unwrap();
        assert_eq!(
            out.reaped_at, None,
            "peer receiving every 5 s must stay routed"
        );
        assert_eq!(out.ice_failed_logs, 1);
        let cleared: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("idle-deadline-cleared"))
            .collect();
        assert_eq!(
            cleared.len(),
            1,
            "idle-deadline-cleared must log exactly once: {cleared:?}"
        );
        assert!(
            cleared[0].contains("video_received"),
            "expected cause=video_received: {}",
            cleared[0]
        );
        assert!(
            cleared[0].contains("192.0.2.10:50000") && cleared[0].contains("198.51.100.7:41234"),
            "expected selected candidate pair on cleared log: {}",
            cleared[0]
        );
    }

    /// #1781 R5 T3 (Item 4 + Item 11): routed with RR (reporting every 5 s), then RR stops
    /// while ICE stays Completed — armed at DETECTION (last RR + 30 s floor, no backdating)
    /// and reaped 120 s after detection (`last_rr + window + 120`), logging both
    /// `detected_at` and `last_evidence_at` as RFC 3339 UTC wall clock.
    #[test]
    fn t3_rr_stopping_while_ice_stays_completed_rearms_at_detection() {
        use super::super::owner::VIDEO_RR_EVIDENCE_FLOOR;
        let mut outcome = None;
        let lines = crate::test_log::logged(|| {
            // Last RR advance lands at t=50 (0, 5, 10, ..., 50); from t=51 onward RR is frozen
            // while ICE stays Completed. Detection fires at t = 50 + 30 + 1 = 81.
            let ticks = run(51, at(Ice::Completed).rr_every(5))
                .chain(run(600, at(Ice::Completed).rr_frozen()));
            outcome = Some(simulate_detail(true, ticks));
        });
        let out = outcome.unwrap();
        let detected_at = 50 + VIDEO_RR_EVIDENCE_FLOOR.as_secs() + 1;
        assert_eq!(
            out.reaped_at,
            Some(detected_at + 120),
            "must reap 120 s after detection (t={detected_at}, last RR at t=50 + 30 s floor)"
        );
        assert_eq!(out.reason, Some("idle: transport lost"));
        assert_eq!(out.evidence_lost_logs, 1, "evidence loss logged once");
        let started: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("idle-deadline-started") && l.contains("media_evidence_lost"))
            .collect();
        assert_eq!(
            started.len(),
            1,
            "expected one media_evidence_lost start line: {lines:?}"
        );
        assert!(
            started[0].contains("detected_at=") && started[0].contains("last_evidence_at="),
            "expected detected_at and last_evidence_at wall-clock fields: {}",
            started[0]
        );
        assert!(
            !started[0].contains("last_evidence_at=none"),
            "media_evidence_lost must carry the real RFC 3339 UTC last_evidence_at: {}",
            started[0]
        );
    }

    /// #1781 R4 T4: unreadable stats (no element / promise error) and missing
    /// `remote-inbound-rtp` are treated as not routed and never clear the deadline.
    #[test]
    fn t4_unreadable_stats_are_treated_as_not_routed() {
        for unreadable in [
            at(Ice::Completed).unreadable_stats(),
            at(Ice::Completed).no_rr(),
        ] {
            let ticks = run(25, at(Ice::Connected).rr_every(5))
                .chain(run(1, at(Ice::Failed).rr_frozen()))
                .chain(run(600, unreadable));
            let out = simulate_detail(true, ticks);
            assert_eq!(
                out.reaped_at,
                Some(25 + 120),
                "unreadable or empty stats must not clear the deadline"
            );
            assert_eq!(out.reason, Some("idle: transport lost"));
        }
    }

    /// #1781 R4/R5 M1: a healthy peer reporting RTCP receiver reports every 5 s stays routed
    /// indefinitely with no false deadline start.
    #[test]
    fn a_peer_reporting_every_5s_stays_routed() {
        let mut outcome = None;
        let lines = crate::test_log::logged(|| {
            outcome = Some(simulate_detail(
                true,
                run(600, at(Ice::Completed).rr_every(5)),
            ));
        });
        let out = outcome.unwrap();
        assert_eq!(out.reaped_at, None);
        assert_eq!(out.evidence_lost_logs, 0);
        assert!(
            !lines.iter().any(|l| l.contains("idle-deadline-started")),
            "5 s RR cadence must never arm a deadline: {lines:?}"
        );
    }

    /// Helper: drive `Owned` over arbitrary millisecond-spaced RR advance timestamps for
    /// 10 minutes (600 s), returning `(reaped_at_ms, evidence_lost_logs, deadline_arm_count,
    /// log_lines)`.
    fn simulate_rr_schedule(
        duration_ms: u64,
        step_ms: u64,
        rr_times_ms: &[u64],
    ) -> (Option<u64>, usize, usize, Vec<String>) {
        use super::super::media_evidence::SelectedPair;
        use super::super::owner::{VideoRrSample, VideoStatsReading, DEFAULT_RTCP_INTERVAL};
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));
        let mut rr_idx = 0usize;
        let mut packets = 0u64;
        let mut evidence_lost_logs = 0usize;
        let mut arm_transitions = 0usize;
        let mut reaped_at_ms = None;
        let pair = Some(SelectedPair {
            local: "192.0.2.10:50000".into(),
            remote: "198.51.100.7:41234".into(),
        });

        let lines = crate::test_log::logged(|| {
            let mut t_ms = 0u64;
            while t_ms <= duration_ms {
                while rr_idx < rr_times_ms.len() && rr_times_ms[rr_idx] <= t_ms {
                    packets += 60;
                    rr_idx += 1;
                }
                let now = t0 + Duration::from_millis(t_ms);
                let reading = VideoReading {
                    ice: Ice::Completed,
                    connected: true,
                    video_kept: true,
                    sending: true,
                    stats: Some(VideoStatsReading {
                        rr: (packets > 0).then_some(VideoRrSample {
                            video_ssrc: 0x1111_2222,
                            remote_ssrc: 0x3333_4444,
                            packets_received: Some(packets),
                            ext_highest_seq: None,
                            rr_timestamp: None,
                        }),
                        selected_pair: pair.clone(),
                        configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                        read_started_at: None,
                    }),
                };
                let was_armed = own.deadline.is_some();
                let out = own.observe_video_poll(1, &reading, now);
                if !was_armed && own.deadline.is_some() {
                    arm_transitions += 1;
                }
                evidence_lost_logs += usize::from(out.log_media_evidence_lost);
                let link = own.link(1, client_link(Ice::Completed, own.ever_connected));
                own.fold(link, now);
                let unhealthy_for = own.lost_since.map(|s| now.saturating_duration_since(s));
                if let Some(reason) = idle_reap_reason(
                    WINDOW,
                    Duration::from_millis(t_ms),
                    own.ever_connected,
                    unhealthy_for,
                    false,
                    own.deadline.is_some(),
                ) {
                    let age = own
                        .deadline
                        .map(|d| now.saturating_duration_since(d))
                        .or(unhealthy_for)
                        .unwrap_or(Duration::from_millis(t_ms));
                    own.fire_idle_reap(age, "idle_timeout", reason);
                    reaped_at_ms = Some(t_ms);
                    break;
                }
                t_ms += step_ms;
            }
        });
        (reaped_at_ms, evidence_lost_logs, arm_transitions, lines)
    }

    /// #1781 R5 S1: a slow reporter learns its interval (> current window), logs each of
    /// `evidence-lost` / `started` / `cleared` at most once per episode, and is never
    /// reaped while reports keep arriving; a peer that stops sending RRs after a drop is
    /// reaped ~120 s after detection / ICE failure.
    #[test]
    fn s1_slow_reporter_learns_interval_and_logs_once_per_episode() {
        // (1) 12 s reporter for 10 minutes: at most one evidence-lost/started/cleared, not reaped.
        let mut outcome_12 = None;
        let lines_12 = crate::test_log::logged(|| {
            outcome_12 = Some(simulate_detail(
                true,
                run(600, at(Ice::Completed).rr_every(12)),
            ));
        });
        let out_12 = outcome_12.unwrap();
        assert_eq!(out_12.reaped_at, None, "12 s reporter must never be reaped");
        assert!(out_12.evidence_lost_logs <= 1);
        assert!(
            lines_12
                .iter()
                .filter(|l| l.contains("idle-deadline-started"))
                .count()
                <= 1
        );
        assert!(
            lines_12
                .iter()
                .filter(|l| l.contains("idle-deadline-cleared"))
                .count()
                <= 1
        );

        // (2) Slow reporter after promotion: promotes on two initial 5 s reports (window
        // 30 s), then slows to 35 s gaps (> 30 s floor) for 10 minutes — arms ONCE at t=36,
        // learns 35 s at t=40 (window widens to 70 s), and never arms again.
        let mut schedule_35 = vec![0u64, 5_000];
        let mut t35 = 40_000u64;
        while t35 <= 600_000 {
            schedule_35.push(t35);
            t35 += 35_000;
        }
        let (reaped_35, lost_35, arms_35, lines_35) =
            simulate_rr_schedule(600_000, 1000, &schedule_35);
        assert_eq!(reaped_35, None, "35 s reporter must never be reaped");
        assert_eq!(
            arms_35, 1,
            "after learning 35 s -> 70 s window at t=40, deadline must never re-arm"
        );
        assert_eq!(lost_35, 1, "evidence-lost logged once");
        assert_eq!(
            lines_35
                .iter()
                .filter(|l| l.contains("idle-deadline-started"))
                .count(),
            1
        );
        assert_eq!(
            lines_35
                .iter()
                .filter(|l| l.contains("idle-deadline-cleared"))
                .count(),
            1
        );

        // (3) Escalating slow reporter after promotion (0 s, 5 s, 40 s [gap 35 s > 30 s],
        // 120 s [gap 80 s > learned 70 s], then every 35 s): triggers TWO arm/clear cycles
        // before steady evidence completes a full window, yet evidence-lost, started, and
        // cleared still log AT MOST ONCE for the episode.
        let mut schedule_esc = vec![0, 5_000, 40_000, 120_000];
        let mut t = 155_000;
        while t <= 600_000 {
            schedule_esc.push(t);
            t += 35_000;
        }
        let (reaped_esc, lost_esc, arms_esc, lines_esc) =
            simulate_rr_schedule(600_000, 1000, &schedule_esc);
        assert_eq!(
            reaped_esc, None,
            "escalating slow reporter must not be reaped"
        );
        assert_eq!(
            arms_esc, 2,
            "sanity: escalating cadence must exercise two arm/clear cycles in one episode"
        );
        assert_eq!(
            lost_esc, 1,
            "evidence-lost must log once per episode across arm/clear cycles"
        );
        assert_eq!(
            lines_esc
                .iter()
                .filter(|l| l.contains("idle-deadline-started"))
                .count(),
            1,
            "idle-deadline-started must log once per episode: {lines_esc:?}"
        );
        assert_eq!(
            lines_esc
                .iter()
                .filter(|l| l.contains("idle-deadline-cleared"))
                .count(),
            1,
            "idle-deadline-cleared must log once per episode: {lines_esc:?}"
        );

        // (4) Peer that sends NO RR after the drop is reaped 120 s after ICE failure.
        let dropped = run(25, at(Ice::Connected).rr_every(5))
            .chain(run(1, at(Ice::Failed).rr_frozen()))
            .chain(run(600, at(Ice::Completed).no_rr()));
        let out_drop = simulate_detail(true, dropped);
        assert_eq!(
            out_drop.reaped_at,
            Some(25 + 120),
            "peer sending no RR after drop must be reaped at 120 s"
        );
    }

    /// #1781 R5 S2 / Seat A F4: stats reads are throttled to at most 1 Hz per session (≤ 11
    /// reads over 10 s of 100 ms ticks), and `configured_rtcp_interval` is read once per
    /// transport.
    #[test]
    fn s2_video_stats_cache_throttles_to_1hz_and_reads_interval_once_per_transport() {
        use super::{StatsReadOutcome, VideoStatsCache, VideoStatsReading};
        let t0 = Instant::now();
        let mut cache = VideoStatsCache::default();
        let mut stats_reads = 0usize;
        let mut interval_reads = 0usize;
        for step in 0..=100u64 {
            let now = t0 + Duration::from_millis(step * 100);
            let got = cache.read_or_cached(
                1,
                now,
                || now,
                || {
                    interval_reads += 1;
                    Duration::from_secs(5)
                },
                |interval| {
                    stats_reads += 1;
                    StatsReadOutcome::Completed(Some(VideoStatsReading {
                        rr: None,
                        selected_pair: None,
                        configured_rtcp_interval: interval,
                        read_started_at: None,
                    }))
                },
            );
            assert!(got.is_some());
        }
        assert!(
            stats_reads <= 11,
            "10 s of 100 ms ticks must read get-stats at most 11 times, got {stats_reads}"
        );
        assert_eq!(
            interval_reads, 1,
            "configured_rtcp_interval must be read once per transport"
        );

        // Switching transport id resets the cache immediately.
        let switch_at = t0 + Duration::from_millis(10_050);
        let _ = cache.read_or_cached(
            2,
            switch_at,
            || switch_at,
            || {
                interval_reads += 1;
                Duration::from_secs(5)
            },
            |interval| {
                stats_reads += 1;
                StatsReadOutcome::Completed(Some(VideoStatsReading {
                    rr: None,
                    selected_pair: None,
                    configured_rtcp_interval: interval,
                    read_started_at: None,
                }))
            },
        );
        assert_eq!(stats_reads, 12, "new transport must read immediately");
        assert_eq!(
            interval_reads, 2,
            "new transport must read its own configured_rtcp_interval once"
        );
    }

    /// #1781 R6 Item 6 (B S5 / A N3): `last_read_at` is stamped AFTER the read completes or
    /// times out, and no new `get-stats` starts while an earlier timed-out read is still in
    /// flight.
    #[test]
    fn r6_item6_video_stats_cache_stamps_after_read_and_skips_while_in_flight() {
        use super::{InFlightStats, StatsReadOutcome, VideoStatsCache, VideoStatsReading};
        use std::sync::atomic::AtomicBool;
        let t0 = Instant::now();
        let mut cache = VideoStatsCache::default();
        let mut reads = 0usize;

        // (1) Read starts at t=0 and times out at t=1.0 s, with the queued task no longer in
        // flight: `last_read_at` is stamped at t=1.0 s (after timeout), so a tick at t=1.1 s
        // or t=1.9 s must NOT immediately start another read.
        let cleared_flag = Arc::new(AtomicBool::new(false));
        let got = cache.read_or_cached(
            1,
            t0,
            || t0 + Duration::from_secs(1),
            || Duration::from_secs(5),
            |_| {
                reads += 1;
                StatsReadOutcome::TimedOut(InFlightStats::Flag(Arc::clone(&cleared_flag)))
            },
        );
        assert_eq!(got, None);
        assert_eq!(reads, 1);

        for ms in [1_100u64, 1_500, 1_900] {
            let now = t0 + Duration::from_millis(ms);
            let got = cache.read_or_cached(
                1,
                now,
                || now,
                || Duration::from_secs(5),
                |_| {
                    reads += 1;
                    StatsReadOutcome::Completed(None)
                },
            );
            assert_eq!(got, None);
            assert_eq!(
                reads, 1,
                "cooldown must run from post-timeout completion (t=1.0s), not start (t=0): ms={ms}"
            );
        }

        // (2) At t=2.0 s, a new read starts and times out while STILL in flight on webrtcbin.
        let in_flight = Arc::new(AtomicBool::new(true));
        let got = cache.read_or_cached(
            1,
            t0 + Duration::from_secs(2),
            || t0 + Duration::from_secs(3),
            || Duration::from_secs(5),
            |_| {
                reads += 1;
                StatsReadOutcome::TimedOut(InFlightStats::Flag(Arc::clone(&in_flight)))
            },
        );
        assert_eq!(got, None);
        assert_eq!(reads, 2);

        // Even well past the 1 s cooldown (t=5 s, t=10 s), no new get-stats starts while the
        // previous one is still in flight.
        for s in [4u64, 5, 10] {
            let now = t0 + Duration::from_secs(s);
            let got = cache.read_or_cached(
                1,
                now,
                || now,
                || Duration::from_secs(5),
                |_| {
                    reads += 1;
                    StatsReadOutcome::Completed(None)
                },
            );
            assert_eq!(got, None);
            assert_eq!(
                reads, 2,
                "must not start a new get-stats while one is still in flight at t={s}s"
            );
        }

        // Once the stalled read finishes in webrtcbin, the next tick starts a fresh read and
        // stamps `read_started_at`.
        in_flight.store(false, Ordering::Release);
        let t_ok = t0 + Duration::from_secs(11);
        let got = cache.read_or_cached(
            1,
            t_ok,
            || t_ok + Duration::from_millis(5),
            || Duration::from_secs(5),
            |interval| {
                reads += 1;
                StatsReadOutcome::Completed(Some(VideoStatsReading {
                    rr: None,
                    selected_pair: None,
                    configured_rtcp_interval: interval,
                    read_started_at: None,
                }))
            },
        );
        assert_eq!(reads, 3);
        assert_eq!(
            got.as_ref().and_then(|r| r.read_started_at),
            Some(t_ok),
            "fresh read must carry read_started_at"
        );
    }

    /// #1781 R5 S3b + Item 4:
    /// - RFC 3550 randomized intervals in [2.5 s, 7.5 s] (T=5 s) stay routed for 10 min with
    ///   zero `idle-deadline-started`.
    /// - Photon lab pattern (first gap 12 s, then steady 5–7.5 s gaps) stays routed for
    ///   10 min with zero `idle-deadline-started` (goes red if floor reverts to 10 s).
    /// - A 20 s peer whose randomized gaps reach 35 s stays routed after learning 20 s ->
    ///   40 s (goes red if the 2× factor in `rr_evidence_window` is removed).
    #[test]
    fn s3_randomized_rfc3550_cadence_and_photon_first_gap_stay_routed() {
        // Deterministic LCG producing gaps in [min_ms, max_ms].
        let gen_schedule = |first_gap_ms: Option<u64>, min_ms: u64, max_ms: u64, seed: u64| {
            let mut state = seed;
            let mut times = vec![0u64];
            let mut t = 0u64;
            if let Some(first) = first_gap_ms {
                t += first;
                times.push(t);
            }
            let span = max_ms - min_ms + 1;
            while t < 600_000 {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let gap = min_ms + ((state >> 32) % span);
                t += gap;
                times.push(t);
            }
            times
        };

        // (1) RFC 3550 [2.5 s, 7.5 s] for T=5 s over 10 min.
        let rfc_times = gen_schedule(None, 2_500, 7_500, 0x1781_0001);
        let (reaped, lost, arms, lines) = simulate_rr_schedule(600_000, 500, &rfc_times);
        assert_eq!(reaped, None);
        assert_eq!(lost, 0);
        assert_eq!(arms, 0);
        assert!(
            !lines.iter().any(|l| l.contains("idle-deadline-started")),
            "RFC 3550 [2.5s, 7.5s] cadence must log zero started: {lines:?}"
        );

        // (2) Item 4: Photon lab pattern — first gap 12 s, then steady 5–7.5 s for 10 min.
        let photon_times = gen_schedule(Some(12_000), 5_000, 7_500, 0x1781_0002);
        let (reaped_p, lost_p, arms_p, lines_p) = simulate_rr_schedule(600_000, 500, &photon_times);
        assert_eq!(reaped_p, None);
        assert_eq!(lost_p, 0);
        assert_eq!(arms_p, 0);
        assert!(
            !lines_p.iter().any(|l| l.contains("idle-deadline-started")),
            "12 s first gap + 5-7.5 s steady gaps must log zero started under 30 s floor: {lines_p:?}"
        );

        // (3) S3b 2× factor proof above the 30 s floor: first gap 20 s (learns 20 s ->
        // window 2 × 20 s = 40 s), then a 35 s gap, alternating 20 s / 35 s for 10 min.
        // Without the 2× factor, window = max(30 s, 20 s) = 30 s, so the 35 s gap arms!
        let mut two_x_times = vec![0u64, 20_000];
        let mut t = 20_000u64;
        let mut long_next = true;
        while t < 600_000 {
            t += if long_next { 35_000 } else { 20_000 };
            long_next = !long_next;
            two_x_times.push(t);
        }
        let (reaped_2x, lost_2x, arms_2x, lines_2x) =
            simulate_rr_schedule(600_000, 1000, &two_x_times);
        assert_eq!(reaped_2x, None);
        assert_eq!(lost_2x, 0);
        assert_eq!(
            arms_2x, 0,
            "2× learned interval (40 s) must cover 35 s randomized gap with zero starts"
        );
        assert!(
            !lines_2x.iter().any(|l| l.contains("idle-deadline-started")),
            "2× cadence must log zero started: {lines_2x:?}"
        );
    }

    /// #1781 R5 Item 11: whichever indication comes first (evidence loss at detection, or ICE
    /// failure) sets the deadline, and a later indication never moves it.
    #[test]
    fn item11_first_indication_sets_deadline_and_later_one_never_moves_it() {
        use super::super::owner::VIDEO_RR_EVIDENCE_FLOOR;
        let floor = VIDEO_RR_EVIDENCE_FLOOR.as_secs();

        // Case 1: Evidence loss detected FIRST at t = 50 + 30 + 1 = 81, then ICE fails at
        // t = 100. Deadline stays at 81 (reaps at 81 + 120 = 201), NOT moved to 100 or 50.
        let mut out1 = None;
        let lines1 = crate::test_log::logged(|| {
            let ticks = run(51, at(Ice::Completed).rr_every(5))
                .chain(run(49, at(Ice::Completed).rr_frozen()))
                .chain(run(1, at(Ice::Failed).rr_frozen()))
                .chain(run(600, at(Ice::Checking).rr_frozen()));
            out1 = Some(simulate_detail(true, ticks));
        });
        let out1 = out1.unwrap();
        let detected = 50 + floor + 1;
        assert_eq!(
            out1.reaped_at,
            Some(detected + 120),
            "later ICE failure must not move deadline armed at evidence-loss detection"
        );
        assert_eq!(out1.evidence_lost_logs, 1);
        assert_eq!(out1.ice_failed_logs, 1);
        assert_eq!(
            lines1
                .iter()
                .filter(|l| l.contains("idle-deadline-started"))
                .count(),
            1,
            "later ICE failure must not log a second idle-deadline-started: {lines1:?}"
        );

        // Case 2: ICE fails FIRST at t = 55 (before the 30 s evidence window expires at t = 81),
        // then ICE flips to Completed with frozen RR past t = 81. Deadline stays at 55 (reaps
        // at 55 + 120 = 175), and later evidence-window expiry does not move it.
        let mut out2 = None;
        let lines2 = crate::test_log::logged(|| {
            let ticks = run(51, at(Ice::Completed).rr_every(5))
                .chain(run(4, at(Ice::Completed).rr_frozen()))
                .chain(run(1, at(Ice::Failed).rr_frozen()))
                .chain(run(600, at(Ice::Completed).rr_frozen()));
            out2 = Some(simulate_detail(true, ticks));
        });
        let out2 = out2.unwrap();
        assert_eq!(
            out2.reaped_at,
            Some(55 + 120),
            "later evidence-window expiry must not move deadline armed at ICE failure (t=55)"
        );
        assert_eq!(out2.ice_failed_logs, 1);
        assert_eq!(out2.evidence_lost_logs, 0);
        assert_eq!(
            lines2
                .iter()
                .filter(|l| l.contains("idle-deadline-started"))
                .count(),
            1,
            "later evidence-window expiry must not log a second idle-deadline-started: {lines2:?}"
        );
    }

    /// #1781 R5 Item 13 (amendment 111 r11 H12/D2/D3) — class (a): evidence loss arms the
    /// deadline at detection, then returning RR evidence clears it and the session survives.
    #[test]
    fn item13_class_a_evidence_loss_then_evidence_returns_clears_deadline() {
        let mut outcome = None;
        let lines = crate::test_log::logged(|| {
            // Last RR at t=50; frozen for 40 s (arms at detection t=81), then RR resumes.
            let ticks = run(51, at(Ice::Completed).rr_every(5))
                .chain(run(40, at(Ice::Completed).rr_frozen()))
                .chain(run(200, at(Ice::Completed).rr_every(5)));
            outcome = Some(simulate_detail(true, ticks));
        });
        let out = outcome.unwrap();
        assert_eq!(
            out.reaped_at, None,
            "returning RR evidence must clear the deadline"
        );
        assert_eq!(out.evidence_lost_logs, 1);
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("idle-deadline-started") && l.contains("media_evidence_lost"))
                .count(),
            1
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("idle-deadline-cleared") && l.contains("video_received"))
                .count(),
            1
        );
    }

    /// #1781 R5 Item 13 — class (a): ICE failure followed by false Completed with no new
    /// receiver report does NOT clear the deadline and reaps one idle window after failure.
    #[test]
    fn item13_class_a_ice_failure_then_false_completed_without_rr_does_not_clear() {
        let ticks = run(25, at(Ice::Completed).rr_every(5))
            .chain(run(1, at(Ice::Failed).rr_frozen()))
            .chain(run(600, at(Ice::Completed).rr_frozen()));
        let out = simulate_detail(true, ticks);
        assert_eq!(out.reaped_at, Some(25 + 120));
        assert_eq!(out.reason, Some("idle: transport lost"));
        assert_eq!(out.ice_failed_logs, 1);
    }

    /// #1781 R5 Item 13 — class (a): after receipt evidence clears `failed` and the
    /// deadline, a new ICE failure on the SAME transport re-arms and fires one window later.
    #[test]
    fn item13_class_a_cleared_deadline_then_new_failure_rearms_and_fires() {
        let ticks = run(20, at(Ice::Completed).rr_every(5))
            .chain(run(1, at(Ice::Failed).rr_frozen()))
            .chain(run(5, at(Ice::Completed).rr_every(1)))
            .chain(run(14, at(Ice::Checking).rr_frozen()))
            .chain(run(1, at(Ice::Failed).rr_frozen()))
            .chain(run(600, at(Ice::Checking).rr_frozen()));
        let out = simulate_detail(true, ticks);
        assert_eq!(
            out.ice_failed_logs, 2,
            "receipt evidence must clear `failed` so a new ICE failure on the same transport records again"
        );
        assert_eq!(
            out.reaped_at,
            Some(40 + 120),
            "second ICE failure must arm a new deadline firing one idle window later (t=160)"
        );
        assert_eq!(out.reason, Some("idle: transport lost"));
    }

    /// #1781 R5 Item 13 — class (b): once a non-reporting transport's ICE fails, it never
    /// leaves `failed` on a Completed in place; the deadline does NOT clear and fires one
    /// idle window after the failure.
    #[test]
    fn item13_class_b_ice_failure_then_completed_in_place_does_not_clear_and_fires() {
        let mut outcome = None;
        let lines = crate::test_log::logged(|| {
            let ticks = run(25, at(Ice::Completed).no_rr())
                .chain(run(1, at(Ice::Failed).no_rr()))
                .chain(run(600, at(Ice::Completed).no_rr()));
            outcome = Some(simulate_detail(true, ticks));
        });
        let out = outcome.unwrap();
        assert_eq!(
            out.reaped_at,
            Some(25 + 120),
            "a failed class (b) transport must not clear its deadline on in-place Completed"
        );
        assert_eq!(out.reason, Some("idle: transport lost"));
        assert_eq!(out.ice_failed_logs, 1);
        assert!(
            !lines.iter().any(|l| l.contains("idle-deadline-cleared")),
            "in-place Completed on a failed class (b) transport must never log cleared: {lines:?}"
        );
    }

    /// #1781 R5 Item 13 — class (b): after an ICE failure on a non-reporting transport, a
    /// successor transport (which has never failed) routed under the pre-r4 test clears the
    /// deadline and play continues.
    #[test]
    fn item13_class_b_ice_failure_then_successor_transport_routed_clears_deadline() {
        let mut outcome = None;
        let lines = crate::test_log::logged(|| {
            let ticks = run(25, at(Ice::Completed).no_rr())
                .chain(run(1, at(Ice::Failed).no_rr()))
                .chain(run(10, at(Ice::Checking).no_rr()))
                .chain(run(1, at(Ice::New).replaced().no_rr()))
                .chain(run(200, at(Ice::Completed).no_rr()));
            outcome = Some(simulate_detail(true, ticks));
        });
        let out = outcome.unwrap();
        assert_eq!(
            out.reaped_at, None,
            "a never-failed class (b) successor transport must clear the deadline"
        );
        assert_eq!(out.ice_failed_logs, 1);
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("idle-deadline-cleared"))
                .count(),
            1,
            "successor transport routing must clear the deadline once: {lines:?}"
        );
    }

    /// #1781 R5 Item 13 / R6 Item 9 — class (b) promotion: after an ICE failure on a
    /// non-reporting transport, advancing receiver reports on the SAME transport promote it to
    /// class (a) on the second report and clear `failed` and the deadline.
    #[test]
    fn item13_class_b_ice_failure_then_first_rr_promotes_to_class_a_and_clears() {
        let mut outcome = None;
        let lines = crate::test_log::logged(|| {
            let ticks = run(25, at(Ice::Completed).no_rr())
                .chain(run(1, at(Ice::Failed).no_rr()))
                .chain(run(10, at(Ice::Completed).no_rr()))
                .chain(run(200, at(Ice::Completed).rr_every(5)));
            outcome = Some(simulate_detail(true, ticks));
        });
        let out = outcome.unwrap();
        assert_eq!(
            out.reaped_at, None,
            "advancing RR after ICE failure promotes class (b) to class (a) on the second report and clears the deadline"
        );
        assert_eq!(out.ice_failed_logs, 1);
        assert!(
            lines.iter().any(|l| {
                l.contains("idle-evidence-rule")
                    && (l.contains("rule=rr") || l.contains("rule=\"rr\""))
            }),
            "promotion to class (a) must log idle-evidence-rule rule=rr: {lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("idle-deadline-cleared"))
                .count(),
            1,
            "promoted transport with evidence must clear the deadline: {lines:?}"
        );
    }

    /// #1781 R6 Item 9a: one stray receiver report followed by 10 minutes of silence while
    /// playing keeps the transport in class (b) — never reaped, zero `idle-deadline-started`,
    /// and `idle-evidence-rule` stays `rule=legacy`.
    #[test]
    fn r6_item9a_one_stray_report_then_silence_10_min_stays_class_b_not_reaped() {
        let (reaped, lost, arms, lines) = simulate_rr_schedule(600_000, 1000, &[0]);
        assert_eq!(
            reaped, None,
            "one stray report followed by 10 min silence must stay class (b) and never reap"
        );
        assert_eq!(lost, 0, "no transport-video-evidence-lost on one report");
        assert_eq!(arms, 0, "zero deadline arms on one stray report");
        assert!(
            !lines.iter().any(|l| l.contains("idle-deadline-started")),
            "zero idle-deadline-started expected: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| {
                l.contains("idle-evidence-rule")
                    && (l.contains("rule=legacy") || l.contains("rule=\"legacy\""))
            }),
            "transport with one report must log rule=legacy: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| {
                l.contains("idle-evidence-rule")
                    && (l.contains("rule=rr") || l.contains("rule=\"rr\""))
            }),
            "transport with one report must NOT promote to rule=rr: {lines:?}"
        );
    }

    /// #1781 R6 Item 9b: two reports 60 s apart, then regular 60 s reports for 10 minutes —
    /// transport stays class (b) until report #2 at 60 s, then promotes to class (a) with
    /// the learned 60 s interval (120 s window), so it is never reaped and arms zero times.
    #[test]
    fn r6_item9b_two_reports_60s_apart_then_regular_60s_for_10_min_not_reaped() {
        let schedule: Vec<u64> = (0..=600).step_by(60).map(|s| s * 1000).collect();
        let (reaped, lost, arms, lines) = simulate_rr_schedule(600_000, 1000, &schedule);
        assert_eq!(
            reaped, None,
            "60 s reporter must never be reaped over 10 minutes"
        );
        assert_eq!(
            arms, 0,
            "promoting on the second report learns the 60 s interval immediately with zero false arms"
        );
        assert_eq!(lost, 0, "zero transport-video-evidence-lost expected");
        assert!(
            !lines.iter().any(|l| l.contains("idle-deadline-started")),
            "zero idle-deadline-started expected: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| {
                l.contains("idle-evidence-rule")
                    && (l.contains("rule=legacy") || l.contains("rule=\"legacy\""))
            }),
            "transport must start in rule=legacy before report #2: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| {
                l.contains("idle-evidence-rule")
                    && (l.contains("rule=rr") || l.contains("rule=\"rr\""))
            }),
            "transport must promote to rule=rr on report #2: {lines:?}"
        );
    }

    /// #1781 R6 Item 9c: two reports, then silence while ICE stays connected — stays class (b)
    /// (`rule=legacy`) on report #1, promotes to class (a) (`rule=rr`) on report #2, then
    /// reaps as class (a): `transport-video-evidence-lost` at detection window, fired at
    /// detection window + 120 s after the last report.
    #[test]
    fn r6_item9c_two_reports_then_silence_reaps_as_class_a_at_window_plus_120s() {
        use super::super::owner::VIDEO_RR_EVIDENCE_FLOOR;
        let floor_ms = VIDEO_RR_EVIDENCE_FLOOR.as_millis() as u64;
        // Report #1 at t=0 (stays class (b)), report #2 at t=5 s (promotes to class (a),
        // observed interval 5 s -> 30 s floor), then silence while ICE stays Completed.
        let (reaped, lost, arms, lines) = simulate_rr_schedule(300_000, 1000, &[0, 5_000]);
        assert_eq!(lost, 1, "expected transport-video-evidence-lost once");
        assert_eq!(arms, 1, "expected one M2 deadline arm");
        let detected_ms = 5_000 + floor_ms + 1_000;
        assert_eq!(
            reaped,
            Some(detected_ms + 120_000),
            "must reap at detection window + 120 s after the second (last) report"
        );
        // Must have logged `rule=legacy` on report #1 before promoting to `rule=rr` on #2.
        let legacy_idx = lines.iter().position(|l| {
            l.contains("idle-evidence-rule")
                && (l.contains("rule=legacy") || l.contains("rule=\"legacy\""))
        });
        let rr_idx = lines.iter().position(|l| {
            l.contains("idle-evidence-rule") && (l.contains("rule=rr") || l.contains("rule=\"rr\""))
        });
        assert!(
            matches!((legacy_idx, rr_idx), (Some(l), Some(r)) if l < r),
            "must log rule=legacy on report #1 before promoting to rule=rr on report #2: {lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("idle-deadline-started") && l.contains("media_evidence_lost"))
                .count(),
            1,
            "expected one media_evidence_lost idle-deadline-started: {lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("idle-deadline-fired") && l.contains("idle_timeout"))
                .count(),
            1,
            "expected one idle-deadline-fired: {lines:?}"
        );
    }

    /// #1781 R6 Item 9d: a repeated/duplicated receiver report (same extended highest
    /// sequence, packets, and RR timestamp — no advance) does NOT promote to class (a) and
    /// does not count as the second report; followed by 10 minutes without any advance while
    /// playing, the session is not reaped and stays class (b) (`rule=legacy`).
    #[test]
    fn r6_item9d_duplicate_report_does_not_promote_stays_class_b_10_min() {
        use super::super::media_evidence::SelectedPair;
        use super::super::owner::{VideoRrSample, VideoStatsReading, DEFAULT_RTCP_INTERVAL};
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        let dup_sample = VideoRrSample {
            video_ssrc: 0x1111_2222,
            remote_ssrc: 0x3333_4444,
            packets_received: Some(60),
            ext_highest_seq: Some(1000),
            rr_timestamp: Some(5000),
        };
        let pair = Some(SelectedPair {
            local: "192.0.2.10:50000".into(),
            remote: "198.51.100.7:41234".into(),
        });

        let mut reaped_at = None;
        let mut evidence_lost = 0usize;
        let mut arms = 0usize;
        let lines = crate::test_log::logged(|| {
            for secs in 0..=600u64 {
                let now = t0 + Duration::from_secs(secs);
                // First report at t=0, identical duplicate report at t=5 s (and still the
                // same unadvanced report across the remaining 10 minutes).
                let reading = VideoReading {
                    ice: Ice::Completed,
                    connected: true,
                    video_kept: true,
                    sending: true,
                    stats: Some(VideoStatsReading {
                        rr: Some(dup_sample.clone()),
                        selected_pair: pair.clone(),
                        configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                        read_started_at: Some(now),
                    }),
                };
                let was_armed = own.deadline.is_some();
                let out = own.observe_video_poll(1, &reading, now);
                if !was_armed && own.deadline.is_some() {
                    arms += 1;
                }
                evidence_lost += usize::from(out.log_media_evidence_lost);
                let link = own.link(1, client_link(Ice::Completed, own.ever_connected));
                own.fold(link, now);
                let unhealthy_for = own.lost_since.map(|s| now.saturating_duration_since(s));
                if idle_reap_reason(
                    WINDOW,
                    Duration::from_secs(secs),
                    own.ever_connected,
                    unhealthy_for,
                    false,
                    own.deadline.is_some(),
                )
                .is_some()
                {
                    reaped_at = Some(secs);
                    break;
                }
            }
        });

        assert_eq!(
            reaped_at, None,
            "duplicate non-advancing report followed by 10 min silence must not reap"
        );
        assert_eq!(arms, 0, "duplicate report must arm zero deadlines");
        assert_eq!(
            evidence_lost, 0,
            "duplicate report must log zero transport-video-evidence-lost"
        );
        assert!(
            !lines.iter().any(|l| l.contains("idle-deadline-started")),
            "duplicate report must log zero idle-deadline-started: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| {
                l.contains("idle-evidence-rule")
                    && (l.contains("rule=legacy") || l.contains("rule=\"legacy\""))
            }),
            "transport must stay class (b) (rule=legacy): {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| {
                l.contains("idle-evidence-rule")
                    && (l.contains("rule=rr") || l.contains("rule=\"rr\""))
            }),
            "duplicate non-advancing report must NOT promote to class (a) (rule=rr): {lines:?}"
        );
    }

    // ── #484 app-boot visibility ──────────────────────────────────────────────
    // A cold app boot is 30–50 s, and charging it against the never-connected idle budget
    // killed real sessions at 120 s with `idle: transport never established`.

    #[test]
    fn booting_defers_the_never_connected_reap_at_every_age() {
        // The boot window is not idleness: no age of it may reap.
        for secs in [0u64, 60, 119, 120, 300, 9999] {
            assert!(
                idle_reap_reason(WINDOW, Duration::from_secs(secs), false, None, true, false)
                    .is_none(),
                "booting session reaped after {secs}s"
            );
        }
    }

    #[test]
    fn booting_does_not_defer_the_lost_transport_reap() {
        // A durably dead transport is reclaimed on the same rule, boot flag or not.
        assert!(idle_reap_reason(
            WINDOW,
            Duration::from_secs(9999),
            true,
            Some(WINDOW),
            true,
            false
        )
        .is_some());
    }

    #[test]
    fn swap_reveal_holds_a_drawn_game_until_shown_exited_or_out_of_budget() {
        use AppBootStep::*;
        // The gate's own answer wins.
        assert_eq!(
            swap_reveal(Present("first frame"), true, false, false),
            Some("first frame")
        );
        // Held, nothing else: keep the switch screen up.
        assert_eq!(swap_reveal(Held, true, false, false), None);
        assert_eq!(swap_reveal(Wait, true, false, false), None);
        // A held app that died is shown at once, so the exit policy takes it (#1234 review).
        assert_eq!(
            swap_reveal(Wait, true, true, false),
            Some("app exited while held")
        );
        // The swap budget ends a hold, even on the tick the draw is first held.
        assert_eq!(
            swap_reveal(Held, true, false, true),
            Some("swap budget reached")
        );
        // Nothing drawn: no hold to end, the caller's exit and deadline checks decide.
        assert_eq!(swap_reveal(Wait, false, true, true), None);
    }

    /// Ticks for an app that commits its first surface at `t` and has a frame after it at
    /// `t + 1`, the shape `swap_source_ready` latches on.
    fn draw(
        gate: &mut AppBootGate,
        t: Instant,
        boot: Instant,
        reports: crate::session::launch_helper::LaunchReports,
    ) -> AppBootStep {
        assert_eq!(gate.tick(t, boot, Some(1), 100, reports), AppBootStep::Wait);
        gate.tick(t + Duration::from_secs(1), boot, Some(1), 101, reports)
    }

    const CAP: Option<Duration> = Some(Duration::from_secs(90));
    const BUDGET: Option<Duration> = Some(Duration::from_secs(300));

    #[test]
    fn the_boot_gate_holds_a_tile_until_its_game_or_steam_needing_the_user_or_the_cap() {
        use crate::session::launch_helper::{LaunchReports, NeedsUser};
        let boot = Instant::now();
        let at = |secs: u64| boot + Duration::from_secs(secs);
        let waiting = LaunchReports {
            helper_connected: true,
            ..Default::default()
        };
        let gate = AppBootGate::new(CAP, BUDGET);

        let mut cap = gate.clone();
        assert_eq!(draw(&mut cap, at(5), boot, waiting), AppBootStep::Held);
        assert_eq!(
            cap.tick(at(95), boot, Some(9), 200, waiting),
            AppBootStep::Wait
        );
        assert_eq!(
            cap.tick(at(400), boot, Some(9), 300, waiting),
            AppBootStep::Present("reveal cap reached"),
            "the cap counts from the draw, and a held draw is never the watchdog's"
        );

        let mut game = gate.clone();
        assert_eq!(draw(&mut game, at(5), boot, waiting), AppBootStep::Held);
        let on_screen = LaunchReports {
            game_window_on_screen: Some(true),
            ..waiting
        };
        assert_eq!(
            game.tick(at(20), boot, Some(9), 200, on_screen),
            AppBootStep::Present("game window on screen")
        );

        let mut steam = gate.clone();
        let needs_user = LaunchReports {
            needs_user: Some(NeedsUser::SignIn),
            ..waiting
        };
        assert_eq!(
            draw(&mut steam, at(5), boot, needs_user),
            AppBootStep::Present("Steam needs the user")
        );
    }

    #[test]
    fn the_boot_gate_presents_any_other_app_on_its_first_draw() {
        use crate::session::launch_helper::LaunchReports;
        let boot = Instant::now();
        let at = |secs: u64| boot + Duration::from_secs(secs);
        let reports = LaunchReports::default();
        let mut other = AppBootGate::new(None, BUDGET);
        assert_eq!(
            draw(&mut other, at(5), boot, reports),
            AppBootStep::Present("first frame")
        );
        let mut no_cap = AppBootGate::new(Some(Duration::ZERO), BUDGET);
        assert_eq!(
            draw(&mut no_cap, at(5), boot, reports),
            AppBootStep::Present("first frame"),
            "a cap of 0 holds nothing"
        );
        let mut never = AppBootGate::new(None, BUDGET);
        assert_eq!(
            never.tick(at(299), boot, Some(0), 9, reports),
            AppBootStep::Wait
        );
        assert_eq!(
            never.tick(at(300), boot, Some(0), 10, reports),
            AppBootStep::NeverPresented
        );
        let mut no_helper = AppBootGate::new(CAP, BUDGET);
        assert_eq!(
            draw(&mut no_helper, at(5), boot, reports),
            AppBootStep::Present("no launch helper"),
            "an image that never started the helper is shown as before"
        );
        let mut no_watchdog = AppBootGate::new(None, None);
        assert_eq!(
            no_watchdog.tick(at(9999), boot, Some(0), 9, reports),
            AppBootStep::Wait,
            "QUASAR_APP_BOOT_TIMEOUT_SECS=0 turns the watchdog off"
        );
    }

    #[test]
    fn without_a_commit_counter_the_first_compositor_frame_reveals() {
        // Fail-open: an image without the vendored patch has no counter, and a stuck loader
        // must be impossible.
        let boot = Instant::now();
        let reports = crate::session::launch_helper::LaunchReports::default();
        let mut gate = AppBootGate::new(None, BUDGET);
        assert_eq!(gate.tick(boot, boot, None, 0, reports), AppBootStep::Wait);
        assert_eq!(
            gate.tick(boot, boot, None, 1, reports),
            AppBootStep::Present("first frame")
        );
    }

    #[test]
    fn the_reveal_cap_waits_while_steams_shader_percentage_rises() {
        use crate::session::launch_helper::LaunchReports;
        let boot = Instant::now();
        let at = |secs: u64| boot + Duration::from_secs(secs);
        let shaders = |percent: Option<u8>| LaunchReports {
            helper_connected: true,
            shader_percent: percent,
            ..Default::default()
        };
        let mut gate = AppBootGate::new(CAP, BUDGET);
        assert_eq!(
            draw(&mut gate, at(5), boot, shaders(None)),
            AppBootStep::Held
        );
        // 60 s of the 90 s cap held, then the figure rises every 20 s: the cap waits.
        assert_eq!(
            gate.tick(at(66), boot, Some(9), 200, shaders(None)),
            AppBootStep::Wait
        );
        for (t, percent) in [(86, 15), (106, 20), (126, 50), (146, 60), (166, 100)] {
            assert_eq!(
                gate.tick(at(t), boot, Some(9), 200, shaders(Some(percent))),
                AppBootStep::Wait,
                "rising at {t}s"
            );
        }
        // A drop (Steam's next stage) is no rise; 30 s after the last rise the cap resumes.
        assert_eq!(
            gate.tick(at(190), boot, Some(9), 200, shaders(Some(50))),
            AppBootStep::Wait
        );
        assert_eq!(
            gate.tick(at(196), boot, Some(9), 200, shaders(Some(50))),
            AppBootStep::Wait
        );
        assert_eq!(
            gate.tick(at(225), boot, Some(9), 200, shaders(Some(50))),
            AppBootStep::Wait
        );
        assert_eq!(
            gate.tick(at(226), boot, Some(9), 200, shaders(Some(50))),
            AppBootStep::Present("reveal cap reached"),
            "60 s before the rises and 30 s after them"
        );
    }

    #[test]
    fn launch_progress_goes_out_on_change_at_most_once_a_second() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut throttle = ProgressThrottle::default();
        assert_eq!(throttle.next(t0, None), None);
        assert_eq!(throttle.next(t0, Some(10)), Some(10));
        assert_eq!(throttle.next(ms(100), Some(10)), None, "no change");
        assert_eq!(throttle.next(ms(500), Some(20)), None, "too soon");
        assert_eq!(throttle.next(ms(1000), Some(20)), Some(20));
        assert_eq!(throttle.next(ms(3000), Some(20)), None);
        assert_eq!(
            throttle.next(ms(3000), Some(5)),
            Some(5),
            "a change either way"
        );
    }

    fn steam_app(flags: &str) -> crate::session::container::ContainerSpec {
        crate::session::container::ContainerSpec {
            image: "steam".into(),
            env: std::collections::BTreeMap::from([
                ("STEAM_STARTUP_FLAGS".to_string(), flags.to_string()),
                ("QUASAR_STREAM_FPS".to_string(), "60".to_string()),
            ]),
            mounts: vec!["/homes/u1:/home/quasar".into()],
            ..Default::default()
        }
    }

    #[test]
    fn a_swap_target_gets_the_sessions_compat_tools_and_stays_in_place() {
        use crate::compat_tools::{ENV_ENTRIES, ENV_TOOLS_PATH};
        use crate::session::launch_helper::LaunchReports;
        let connected = Some(LaunchReports {
            helper_connected: true,
            ..Default::default()
        });
        // As `session_assign` leaves the running game: the tools env and the mounted tool.
        let mut running = steam_app("-silent -applaunch 620");
        running.env.insert(ENV_ENTRIES.into(), "0=proton_10".into());
        running
            .env
            .insert(ENV_TOOLS_PATH.into(), "/quasar/compat".into());
        running.compat_tools = vec!["GE-Proton11-12-x86_64".into()];
        // As `session_swap_app` hands the target over: no compat tools at all.
        let mut req = SwapRequest {
            container: Some(steam_app("-silent -applaunch 730")),
            in_place: true,
        };
        assert_eq!(in_place_plan(Some(&running), &req, connected), None);
        inherit_session_tools(Some(&running), &mut req);
        assert_eq!(
            in_place_plan(Some(&running), &req, connected),
            Some((620, 730))
        );
        let next = req.container.unwrap();
        assert_eq!(next.env[ENV_ENTRIES], "0=proton_10");
        assert_eq!(next.compat_tools, running.compat_tools);
    }

    #[test]
    fn an_in_place_swap_needs_the_helper_and_the_same_app_but_its_flags() {
        use crate::session::launch_helper::LaunchReports;
        let connected = Some(LaunchReports {
            helper_connected: true,
            ..Default::default()
        });
        let req = |app: Option<crate::session::container::ContainerSpec>, in_place| SwapRequest {
            container: app,
            in_place,
        };
        let mut running = steam_app("-silent -applaunch 620");
        // Launch policy set on the running container is not part of the app.
        running.require_local_image = true;
        let to_730 = req(Some(steam_app("-silent -applaunch 730")), true);
        assert_eq!(
            in_place_plan(Some(&running), &to_730, connected),
            Some((620, 730))
        );

        let other_image = crate::session::container::ContainerSpec {
            image: "other".into(),
            ..steam_app("-applaunch 730")
        };
        let other_home = crate::session::container::ContainerSpec {
            mounts: vec!["/homes/u2:/home/quasar".into()],
            ..steam_app("-applaunch 730")
        };
        let mut other_env = steam_app("-applaunch 730");
        other_env
            .env
            .insert("QUASAR_STREAM_FPS".into(), "120".into());
        for (why, current, swap, reports) in [
            (
                "not asked",
                Some(&running),
                req(Some(steam_app("-applaunch 730")), false),
                connected,
            ),
            (
                "no helper",
                Some(&running),
                req(Some(steam_app("-applaunch 730")), true),
                None,
            ),
            (
                "helper never connected",
                Some(&running),
                req(Some(steam_app("-applaunch 730")), true),
                Some(LaunchReports::default()),
            ),
            (
                "another image",
                Some(&running),
                req(Some(other_image), true),
                connected,
            ),
            (
                "another home",
                Some(&running),
                req(Some(other_home), true),
                connected,
            ),
            (
                "another env",
                Some(&running),
                req(Some(other_env), true),
                connected,
            ),
            (
                "no game to switch to",
                Some(&running),
                req(Some(steam_app("-bigpicture")), true),
                connected,
            ),
            (
                "no app now",
                None,
                req(Some(steam_app("-applaunch 730")), true),
                connected,
            ),
            ("to no app", Some(&running), req(None, true), connected),
        ] {
            assert_eq!(in_place_plan(current, &swap, reports), None, "{why}");
        }
        let plain = steam_app("-bigpicture");
        assert_eq!(
            in_place_plan(Some(&plain), &to_730, connected),
            None,
            "nothing named to quit"
        );
    }

    #[test]
    fn an_in_place_swap_quits_then_launches_within_its_bounds() {
        use crate::session::launch_helper::{CommandDone, HelperCommand, LaunchReports};
        let t0 = Instant::now();
        let secs = |n: u64| t0 + Duration::from_secs(n);
        let reports = |done: Option<CommandDone>| LaunchReports {
            last_command: done,
            ..Default::default()
        };
        let quit = |ok| {
            Some(CommandDone {
                command: HelperCommand::Quit(620),
                ok,
                cloud_synced: Some(true),
                cloud_sync_started: None,
            })
        };
        let launch = |appid, ok| {
            Some(CommandDone {
                command: HelperCommand::Launch(appid),
                ok,
                cloud_synced: None,
                cloud_sync_started: None,
            })
        };
        let quitting = InPlaceStep::Quitting {
            from: 620,
            to: 730,
            since: t0,
        };

        let mut step = quitting;
        assert_eq!(step.advance(t0, reports(None)), InPlaceAction::Wait);
        assert_eq!(
            step.advance(t0, reports(launch(620, true))),
            InPlaceAction::Wait,
            "another command's result is a replay"
        );
        assert_eq!(
            step.advance(secs(4), reports(quit(true))),
            InPlaceAction::Launch(730)
        );
        assert_eq!(step.advance(secs(4), reports(None)), InPlaceAction::Wait);
        assert_eq!(
            step.advance(secs(4), reports(launch(620, true))),
            InPlaceAction::Wait
        );
        assert_eq!(
            step.advance(secs(5), reports(launch(730, true))),
            InPlaceAction::Done
        );

        for (mut step, at, done) in [
            (quitting, t0, quit(false)),
            (quitting, t0 + IN_PLACE_QUIT_BOUND, None),
            (
                InPlaceStep::Launching { to: 730, since: t0 },
                t0,
                launch(730, false),
            ),
            (
                InPlaceStep::Launching { to: 730, since: t0 },
                t0 + IN_PLACE_LAUNCH_BOUND,
                None,
            ),
        ] {
            assert!(
                matches!(step.advance(at, reports(done)), InPlaceAction::Fail(_)),
                "{step:?}"
            );
        }
        assert!(
            IN_PLACE_QUIT_BOUND + IN_PLACE_LAUNCH_BOUND <= Duration::from_secs(100),
            "the swap resolves within 100 s of the ack"
        );
    }

    #[test]
    fn a_swap_ends_the_wait_and_the_gate_never_presents_again() {
        use crate::session::launch_helper::LaunchReports;
        let boot = Instant::now();
        let at = |secs: u64| boot + Duration::from_secs(secs);
        let waiting = LaunchReports {
            helper_connected: true,
            ..Default::default()
        };
        let on_screen = LaunchReports {
            game_window_on_screen: Some(true),
            ..waiting
        };

        let mut held = AppBootGate::new(CAP, BUDGET);
        assert_eq!(draw(&mut held, at(5), boot, waiting), AppBootStep::Held);
        assert!(held.end_for_swap(), "the hold was running");
        assert!(!held.end_for_swap(), "once");
        for (t, reports) in [(20, on_screen), (200, waiting), (400, waiting)] {
            assert_eq!(
                held.tick(at(t), boot, Some(9), 500, reports),
                AppBootStep::Wait
            );
        }

        let mut undrawn = AppBootGate::new(CAP, BUDGET);
        assert!(undrawn.end_for_swap(), "nothing drawn yet");
        assert_eq!(
            undrawn.tick(at(400), boot, Some(0), 9, waiting),
            AppBootStep::Wait,
            "no watchdog after a swap"
        );

        let mut shown = AppBootGate::new(None, BUDGET);
        assert_eq!(
            draw(&mut shown, at(5), boot, waiting),
            AppBootStep::Present("first frame")
        );
        assert!(
            !shown.end_for_swap(),
            "a swap after the reveal changes nothing"
        );
    }

    // ---- #408: audio pipeline guard ----

    /// A stand-in for the #304 audio pipeline, brought to READY as
    /// `build_encode_pipeline` leaves it.
    /// #535: a PC's transport is replaced at most `limit` times a minute. The refusal is
    /// reported once per streak, and the window slides.
    #[test]
    fn the_replacement_budget_admits_a_handful_a_minute_and_reports_a_refusal_once() {
        use super::{
            Admission, ReplacementBudget, MAX_REPLACEMENTS_PER_WINDOW, REPLACEMENT_WINDOW,
        };
        let mut budget = ReplacementBudget::new(MAX_REPLACEMENTS_PER_WINDOW);
        let t0 = std::time::Instant::now();
        for n in 0..MAX_REPLACEMENTS_PER_WINDOW {
            let at = t0 + Duration::from_secs(n as u64);
            assert_eq!(budget.admit(at), Admission::Admitted, "replacement {n}");
        }
        let later = t0 + Duration::from_secs(30);
        assert_eq!(budget.admit(later), Admission::Refused { first: true });
        assert_eq!(budget.admit(later), Admission::Refused { first: false });
        // The first replacement leaves the window; one more is admitted, then refused
        // again, and that is a new streak.
        let cleared = t0 + REPLACEMENT_WINDOW;
        assert_eq!(budget.admit(cleared), Admission::Admitted);
        assert_eq!(budget.admit(cleared), Admission::Refused { first: true });
    }

    /// #535: an error a retired transport posted before it left the pipeline is not the
    /// session's. Reading it as one ends the session the new peer just took over.
    #[test]
    fn a_message_from_an_element_no_longer_in_the_pipeline_is_not_the_sessions() {
        use gstreamer::prelude::*;
        gstreamer::init().unwrap();
        let pipeline = gstreamer::Pipeline::new();
        let bin = gstreamer::Bin::new();
        let inner = gstreamer::ElementFactory::make("identity").build().unwrap();
        bin.add(&inner).unwrap();
        pipeline.add(&bin).unwrap();
        let error = |src: &gstreamer::Element| {
            gstreamer::message::Error::builder(gstreamer::CoreError::Failed, "x")
                .src(src)
                .build()
        };
        assert!(super::posted_by_live_graph(&error(&inner), &pipeline));
        pipeline.remove(&bin).unwrap();
        assert!(!super::posted_by_live_graph(&error(&inner), &pipeline));
    }

    fn ready_audio_pipeline() -> gstreamer::Pipeline {
        gstreamer::init().unwrap();
        let pipe = gstreamer::Pipeline::new();
        let src = gstreamer::ElementFactory::make("fakesrc")
            .build()
            .expect("fakesrc");
        let sink = gstreamer::ElementFactory::make("fakesink")
            .build()
            .expect("fakesink");
        pipe.add_many([&src, &sink]).unwrap();
        gstreamer::Element::link_many([&src, &sink]).unwrap();
        pipe.set_state(gstreamer::State::Ready).expect("READY");
        pipe
    }

    /// The hazard the guard exists for: `gst::Pipeline` has no Drop-to-NULL, so dropping
    /// the `Option<gst::Pipeline>` LEAKS it in READY with its webrtcbin/libnice/
    /// GMainContext resources alive.
    #[test]
    fn dropping_a_bare_pipeline_does_not_reach_null() {
        let pipe = ready_audio_pipeline();
        let observer = pipe.clone();
        let bare: Option<gstreamer::Pipeline> = Some(pipe);
        drop(bare);
        assert_eq!(
            observer.current_state(),
            gstreamer::State::Ready,
            "a dropped gst::Pipeline is expected to stay READY — that is the leak"
        );
        let _ = observer.set_state(gstreamer::State::Null);
    }

    /// #408: the guard NULLs on drop, so an early return can no longer leak.
    #[test]
    fn audio_pipeline_guard_nulls_on_drop() {
        let pipe = ready_audio_pipeline();
        let observer = pipe.clone();
        let guard = AudioPipelineGuard::new(Some(pipe));
        assert_eq!(observer.current_state(), gstreamer::State::Ready);
        drop(guard);
        assert_eq!(
            observer.current_state(),
            gstreamer::State::Null,
            "AudioPipelineGuard::drop must set the audio pipeline to NULL"
        );
    }

    /// The ordered teardown paths call `finish()` at a specific point relative to
    /// source/encode teardown, after which it must be a no-op so Drop never re-enters a
    /// NULL transition.
    #[test]
    fn audio_pipeline_guard_finish_is_idempotent_and_drop_is_a_noop_after_it() {
        let pipe = ready_audio_pipeline();
        let observer = pipe.clone();
        let guard = AudioPipelineGuard::new(Some(pipe));
        guard.finish();
        assert_eq!(observer.current_state(), gstreamer::State::Null);
        guard.finish();
        assert!(guard.finished.get());
        drop(guard);
        assert_eq!(observer.current_state(), gstreamer::State::Null);
    }

    /// A `QUASAR_AUDIO_DISABLED` session carries `None`; the guard must be inert, never
    /// panic.
    #[test]
    fn audio_pipeline_guard_tolerates_absent_audio() {
        let guard = AudioPipelineGuard::new(None);
        assert!(guard.as_ref().is_none());
        guard.finish();
        drop(guard);
    }
    // ── #535: what a transport has been told, kept ahead of webrtcbin ──────────────

    fn answer_sdp(ufrag: &str, fingerprint: &str) -> String {
        format!("v=0\r\na=ice-ufrag:{ufrag}\r\na=fingerprint:sha-256 {fingerprint}\r\n")
    }

    /// The race the harness loop found: the page's late answer to the old transport's
    /// offer and its answer to the new one arrive together. The second must be read
    /// against the first at once, not against what webrtcbin has applied so far.
    #[test]
    fn an_answer_right_behind_another_is_read_against_the_first() {
        let mut negotiation = Negotiation::default();
        let (late, current) = (answer_sdp("old1", "AA:01"), answer_sdp("new2", "AA:01"));
        assert_eq!(
            negotiation.who(&late, false),
            pipeline::AnswerFrom::ThisPeer
        );
        negotiation.applied(late.clone());

        assert_eq!(
            negotiation.who(&current, false),
            pipeline::AnswerFrom::ThisPeerCorrecting
        );
    }

    fn ice(n: usize) -> IceCandidate {
        IceCandidate {
            candidate: format!("candidate:{n} 1 UDP 1 192.0.2.1 {n} typ host"),
            sdp_mid: Some("video0".into()),
            sdp_m_line_index: Some(0),
        }
    }

    /// #1839: a transport's `ice` messages follow each offer after its first, once each,
    /// however often it offers; a new transport starts with none.
    #[test]
    fn a_later_offer_is_followed_by_the_transports_candidates_and_the_record_does_not_grow() {
        let mut negotiation = Negotiation::default();
        assert!(negotiation.offer_left("first", 1).is_empty());
        let end = IceCandidate {
            candidate: String::new(),
            ..ice(0)
        };
        let sent = [ice(1), ice(2), end];
        for candidate in sent.iter().chain(&sent[..1]) {
            negotiation.ice_left(candidate);
        }
        for seq in [2, 3, 3] {
            let again = negotiation.offer_left("later", seq).to_vec();
            assert_eq!(again, sent, "offer {seq}");
            // As the pump does: what is sent again passes it too.
            again.iter().for_each(|c| negotiation.ice_left(c));
        }

        // The replaced transport's end-of-candidates was still queued: it leaves before the
        // successor's first offer and is none of the successor's.
        negotiation.replaced();
        negotiation.ice_left(&sent[2]);
        assert!(negotiation.offer_left("its first", 4).is_empty());
        let own = [ice(9), sent[2].clone()];
        own.iter().for_each(|c| negotiation.ice_left(c));
        assert_eq!(negotiation.offer_left("its next", 5), own);

        (0..2 * SENT_ICE_REMEMBERED).for_each(|n| negotiation.ice_left(&ice(100 + n)));
        let kept = negotiation.offer_left("after a flood", 6);
        assert_eq!(kept.len(), SENT_ICE_REMEMBERED);
        assert_eq!(kept[..2], own, "the earliest are kept");
    }

    #[test]
    fn a_correction_is_applied_once_the_transport_was_asked_to_offer_again() {
        let mut negotiation = Negotiation::default();
        let (late, current) = (answer_sdp("old1", "AA:01"), answer_sdp("new2", "AA:01"));
        negotiation.applied(late.clone());
        negotiation.reoffered = true;

        assert_eq!(
            negotiation.who(&current, false),
            pipeline::AnswerFrom::ThisPeer
        );
        negotiation.applied(current.clone());
        assert!(!negotiation.reoffered);
        assert_eq!(
            negotiation.who(&late, false),
            pipeline::AnswerFrom::ThisPeerCorrecting,
            "the transport now holds the correction"
        );
    }

    /// Three `restart_ice` in one millisecond make one offer; its answer answers all three.
    #[test]
    fn a_burst_of_restart_requests_makes_one_offer() {
        let mut gate = RestartGate::default();
        let now = Instant::now();
        let actions: Vec<_> = (0..3).map(|_| gate.request(now)).collect();
        assert_eq!(
            actions,
            [
                RestartAction::Offer,
                RestartAction::Join,
                RestartAction::Join
            ]
        );
        gate.offer_sent("v=0 offer", 7);
        gate.answered();
        assert_eq!(
            gate.expire(now + RESTART_ANSWER_BOUND),
            RestartExpiry::Waiting
        );
        assert_eq!(
            gate.request(now),
            RestartAction::Offer,
            "served after the answer"
        );
    }

    /// An answer that lands before the restart offer went out answers an earlier offer.
    #[test]
    fn an_answer_before_the_restart_offer_went_out_does_not_end_it() {
        let mut gate = RestartGate::default();
        let now = Instant::now();
        assert_eq!(gate.request(now), RestartAction::Offer);
        gate.answered();
        assert_eq!(gate.request(now), RestartAction::Join);
        gate.offer_sent("v=0 offer", 7);
        gate.answered();
        assert_eq!(gate.request(now), RestartAction::Offer);
    }

    /// Once the offer went out, a request (a retry, or one over a socket that never got
    /// it) is sent that same offer; `webrtcbin` makes no new one.
    #[test]
    fn a_request_after_the_offer_went_out_is_sent_it_again() {
        let mut gate = RestartGate::default();
        let t0 = Instant::now();
        assert_eq!(gate.request(t0), RestartAction::Offer);
        gate.offer_sent("v=0 offer", 7);
        assert_eq!(
            gate.request(t0),
            RestartAction::Resend("v=0 offer".into(), 7)
        );
        assert_eq!(
            gate.expire(t0 + RESTART_ANSWER_BOUND),
            RestartExpiry::GaveUp
        );
    }

    /// A resend passes the outbound pump too: it must not stand for the next offer.
    #[test]
    fn a_resent_offer_is_not_taken_for_the_next_one() {
        let mut negotiation = Negotiation::default();
        let now = Instant::now();
        assert_eq!(negotiation.restart.request(now), RestartAction::Offer);
        negotiation.offer_left("v=0 a", 2);
        negotiation.restart.answered();
        assert_eq!(negotiation.restart.request(now), RestartAction::Offer);
        negotiation.offer_left("v=0 a", 2);
        assert_eq!(negotiation.restart.request(now), RestartAction::Join);
        negotiation.offer_left("v=0 b", 3);
        assert_eq!(
            negotiation.restart.request(now),
            RestartAction::Resend("v=0 b".into(), 3),
            "G5: with the number it went out under"
        );
    }

    /// G4 with O3: a request joined an offer, the peer's association ended
    /// (`release_restarts`) and the next request made a second offer before the first
    /// left. The offer sent again is the newer, answerable one; an answer to the older
    /// would be refused on every retry until the gate lapses.
    #[test]
    fn g4_the_restart_offer_sent_again_is_the_newest_to_leave() {
        let mut gate = RestartGate::default();
        let now = Instant::now();
        assert_eq!(gate.request(now), RestartAction::Offer);
        assert_eq!(gate.request(now), RestartAction::Join);
        assert!(std::mem::take(&mut gate).queued);
        assert_eq!(gate.request(now), RestartAction::Offer);
        gate.offer_sent("v=0 a", 7);
        gate.offer_sent("v=0 b", 8);
        assert_eq!(gate.request(now), RestartAction::Resend("v=0 b".into(), 8));
    }

    #[test]
    fn an_unanswered_restart_offer_is_reissued_once_then_let_go() {
        let mut gate = RestartGate::default();
        let t0 = Instant::now();
        assert_eq!(gate.request(t0), RestartAction::Offer);
        assert_eq!(gate.request(t0), RestartAction::Join);
        assert_eq!(
            gate.request(t0),
            RestartAction::Join,
            "at most one follow-up"
        );
        assert_eq!(
            gate.expire(t0 + RESTART_ANSWER_BOUND - Duration::from_millis(1)),
            RestartExpiry::Waiting
        );
        let t1 = t0 + RESTART_ANSWER_BOUND;
        assert_eq!(gate.expire(t1), RestartExpiry::Reissue);
        assert_eq!(
            gate.request(t1),
            RestartAction::Offer,
            "the re-issue is an offer"
        );
        assert_eq!(
            gate.expire(t1 + RESTART_ANSWER_BOUND),
            RestartExpiry::GaveUp
        );
        assert_eq!(
            gate.request(t1 + RESTART_ANSWER_BOUND),
            RestartAction::Offer,
            "never wedged"
        );
    }

    #[test]
    fn a_replaced_transport_forgets_its_restart_offer() {
        let mut negotiation = Negotiation::default();
        assert_eq!(
            negotiation.restart.request(Instant::now()),
            RestartAction::Offer
        );
        negotiation.replaced();
        assert_eq!(
            negotiation.restart.request(Instant::now()),
            RestartAction::Offer
        );
    }

    #[test]
    fn an_answer_that_names_no_peer_is_not_recorded() {
        let mut negotiation = Negotiation::default();
        negotiation.applied(String::new());
        assert_eq!(
            negotiation.who(&answer_sdp("aaaa", "AA:01"), false),
            pipeline::AnswerFrom::ThisPeer,
            "the first real answer is still the first"
        );

        negotiation.applied(answer_sdp("aaaa", "AA:01"));
        negotiation.applied("not sdp".to_string());
        assert_eq!(negotiation.replaced(), Some("aaaa".to_string()));
    }

    /// A transport's first answer is the one applied while it holds none
    /// (`SessionTransports::on_confirmed`); one naming no peer is not recorded.
    #[test]
    fn only_a_transports_first_answer_is_a_peer_the_host_accepts() {
        let mut negotiation = Negotiation::default();
        negotiation.applied(String::new());
        assert!(negotiation.answer.is_none(), "it names no peer");
        negotiation.applied(answer_sdp("aaaa", "AA:01"));
        assert!(negotiation.answer.is_some(), "the next is not a first");
        negotiation.replaced();
        assert!(negotiation.answer.is_none(), "a new transport's is");
    }

    #[test]
    fn a_replaced_transport_starts_unanswered_and_names_the_peer_it_left() {
        let mut negotiation = Negotiation::default();
        negotiation.applied(answer_sdp("aaaa", "AA:01"));
        negotiation.reoffered = true;

        assert_eq!(negotiation.replaced(), Some("aaaa".to_string()));
        assert_eq!(
            negotiation.who(&answer_sdp("bbbb", "BB:02"), false),
            pipeline::AnswerFrom::ThisPeer
        );
        assert!(!negotiation.reoffered);
        assert_eq!(negotiation.replaced(), None);
    }
}
