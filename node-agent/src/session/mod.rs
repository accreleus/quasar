//! Session subsystem: the `compositor → encode → webrtcbin` media path and WebRTC
//! negotiation, as a launchable parameterized session. Resolution/framerate/bitrate are
//! per-session [`StreamParams`], mirroring `session_assign.stream` (`protocol/agent-api.md`).
//!
//! [`pipeline::build_session_pipeline`] is transport-agnostic: outbound signaling
//! (offer/ICE) goes on an mpsc channel, inbound via [`server::handle_inbound`]. Both the
//! direct WebSocket server ([`server::serve_direct`]) and the control-plane signaling
//! relay drive the same pipeline core.

pub mod abr;
pub mod adaptation;
pub mod audio;
pub mod media_evidence;
// Bounded, admin-only observation of a LIVE session (graph dot / encoder props /
// telemetry burst), driven from the runner's supervision tick. Never a pad probe,
// never on a streaming thread.
pub mod capture;
pub mod console_hotplug;
pub mod container;
// The grants a direct-display console container gets.
pub mod console_plan;
// Whether a console session is displaying.
pub mod displaying;
// Startup check that the console display can be taken and the console terminal held
// before a console agent reports healthy (#407 RH07-15).
pub(crate) mod console_preflight;
// Console mode's own virtual terminal, keyboard off, for a local console session (#407).
pub mod console_vt;
// The live display/external-size/ladder echo, and the one statement of the
// absent-when-default rule (`echo::Reported`).
pub mod echo;
/// `encoder.stall` detection: output silence with a reason.
pub mod encoder_stall;
// Loss-triggered ULPFEC ramp: mode derivation + hysteresis controller
// (glue in `pipeline::webrtc`).
pub mod fec;
pub mod gc;
pub mod home;
// #500: sweep of ephemeral (`agent-<8hex>-<8hex>`) managed homes that are unmounted
// and past retention. A floor under `gc` (#175), which only reaps tracked homes.
pub mod homes_gc;
mod storage_liveness;
// Steam ACF manifest scanner. Same HTTP-pull/report shape and node-secret auth as
// `gc`; never fatal to the agent.
pub mod library_scan;
pub mod settings;
// Shared GstCudaContext FFI (zero-copy NVENC). Only with `--features cuda`.
#[cfg(feature = "cuda")]
pub mod cuda_share;
pub mod host;
pub mod input;
pub(crate) mod keymap;
pub mod ladder;
/// The in-container Steam launch helper's socket, mount and wire (#731).
pub mod launch_helper;
pub mod lifecycle;
pub mod metrics;
// Host-path policy for wire-supplied bind mounts (QUASAR_APP_MOUNT_ALLOW).
pub mod mount_policy;
// #489: deferred NVENC encode-pipeline teardown (QUASAR_NVENC_DEFER_TEARDOWN).
pub mod nvenc_defer;
pub mod owner;
pub mod pipeline;
/// `probe-encoder`: what the encode branch negotiates, through the production builders.
pub mod probe_encoder;
/// `media-probe`: the media host probe's child half (compositor source + production
/// encode chain).
pub mod probe_media;
pub mod probe_pyrowave;
/// Adaptive external resolution rung ladder. Mirror of the control plane's
/// `internal/profile/rungs.go`; advertised to the guest compositor and checked
/// against `session_display_update.stream_*`.
pub mod rungs;
pub mod runner;
/// Answer-SDP m-line reading (`sdp.answer_applied`): which m-lines the peer refused.
pub mod sdp_answer;
pub mod server;
pub mod signaling;
pub mod source;
/// Session-end release of the app container, pulse sidecar and udev export.
pub mod teardown;
// #488: golden-home template store — path resolution, .meta.json, the reflink/copy
// clone ladder, atomic publish/remove. Pure filesystem module (see module doc).
pub mod template;
// Per-session fake-udev export directory lifecycle (publish/retire/reconcile).
pub mod udev_export;
// #260: shared GstVaDisplay FFI. The VA analogue of cuda_share; dlopen's libgstva at
// runtime, so it adds no link dependency.
pub mod va_share;
pub mod virtual_input;
pub mod vulkan_fault;
/// The golden-home warm-up job (build one template per image).
pub mod warmup;

use std::sync::Once;

use crate::env_value::non_blank;

/// The universal H.264 floor: every WebRTC browser decodes constrained-baseline.
/// The [`StreamParams`] default; the effective profile per encoder is resolved in
/// [`pipeline::h264_caps_profile`] (contract profiles: constrained-baseline/main/high).
pub const PROFILE_CONSTRAINED_BASELINE: &str = "constrained-baseline";

/// The session video codec, orthogonal to [`EncoderChoice`] (vendor). One codec per
/// session, chosen server-side and carried in `session_assign.stream.codec`
/// (`protocol/agent-api.md`); offered as the single video codec in SDP. `H264` is the
/// floor and the default.
///
/// (vendor × codec) resolves to a concrete encoder element at build time via
/// [`pipeline::encoder_candidates`]; `EncoderChoice` is not widened. Browser HEVC
/// decode is per-device (probed client-side); AV1 decodes everywhere in Chrome.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Codec {
    H264,
    H265,
    Av1,
}

impl Codec {
    /// Parse a wire/env codec string (case-insensitive). An unrecognised value must
    /// fail loudly, never fall back to H.264: a silent fallback desyncs
    /// `sessions.codec` from what the agent produces.
    pub fn parse(s: &str) -> anyhow::Result<Codec> {
        match s.trim().to_ascii_lowercase().as_str() {
            "h264" | "avc" => Ok(Codec::H264),
            "h265" | "hevc" => Ok(Codec::H265),
            "av1" => Ok(Codec::Av1),
            other => Err(anyhow::anyhow!(
                "unknown codec '{other}' (legal: h264, h265, av1)"
            )),
        }
    }

    /// The canonical wire string (matches `sessions.codec` / agent-api).
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::H265 => "h265",
            Codec::Av1 => "av1",
        }
    }

    /// The bitstream capsfilter media type between encoder and parser.
    pub fn caps_name(self) -> &'static str {
        match self {
            Codec::H264 => "video/x-h264",
            Codec::H265 => "video/x-h265",
            Codec::Av1 => "video/x-av1",
        }
    }

    /// The bitstream parser element.
    pub fn parser_element(self) -> &'static str {
        match self {
            Codec::H264 => "h264parse",
            Codec::H265 => "h265parse",
            Codec::Av1 => "av1parse",
        }
    }

    /// The RTP payloader element. `rtpav1pay` ships in gst-plugins-rs (`rsrtp`); its
    /// presence in the registry is what makes AV1 available (see `probe_codec_support`).
    pub fn rtp_payloader(self) -> &'static str {
        match self {
            Codec::H264 => "rtph264pay",
            Codec::H265 => "rtph265pay",
            Codec::Av1 => "rtpav1pay",
        }
    }

    /// The SDP `encoding-name` for the video RTP caps.
    pub fn rtp_encoding_name(self) -> &'static str {
        match self {
            Codec::H264 => "H264",
            Codec::H265 => "H265",
            Codec::Av1 => "AV1",
        }
    }

    /// Resolve the session codec. Precedence: `QUASAR_CODEC` (set + non-empty), else
    /// the wire value, else `H264`. An unrecognised string from either source errors.
    pub fn resolve(wire: Option<&str>) -> anyhow::Result<Codec> {
        Codec::resolve_from(wire, std::env::var("QUASAR_CODEC").ok().as_deref())
    }

    /// Pure core of [`Codec::resolve`]: `env_override` is the `QUASAR_CODEC` value as
    /// read from env, `None` for unset.
    fn resolve_from(wire: Option<&str>, env_override: Option<&str>) -> anyhow::Result<Codec> {
        if let Some(v) = env_override {
            if !v.trim().is_empty() {
                return Codec::parse(v);
            }
        }
        match wire {
            Some(s) => Codec::parse(s),
            None => Ok(Codec::H264),
        }
    }
}

/// Per-session stream parameters. Mirrors the `stream` object of `session_assign`
/// (`protocol/agent-api.md`); env/flags supply them on the standalone path.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamParams {
    pub width: i32,
    pub height: i32,
    pub fps: i32,
    /// Target video bitrate in **kbit/s** (agent-api `bitrate_kbps`). Encoder builders
    /// convert to each element's native unit (openh264enc wants bit/s; VA wants kbit/s).
    pub bitrate_kbps: u32,
    /// Requested H.264 profile (`schema.md` / agent-api `session_assign`).
    /// [`pipeline::h264_caps_profile`] resolves what the chosen encoder actually emits.
    pub h264_profile: String,
    /// The session video codec, from `session_assign.stream.codec` with the
    /// `QUASAR_CODEC` override (see [`Codec::resolve`]). `h264_profile` above is
    /// ignored by the pipeline when this is not `H264`.
    pub codec: Codec,
    /// The stream profile's ABR floor (kbit/s) from
    /// `session_assign.stream.abr_floor_kbps`. `0` = unset, in which case the agent's
    /// env/ratio-derived floor applies; non-zero overrides it
    /// (see [`SessionConfig::abr_config`]).
    pub abr_floor_kbps: u32,
    /// Microphone capture requested (`session_assign.stream.mic`). `false` ⇒ the audio
    /// offer is a single sendonly m-line. Also gated at pipeline build by
    /// `QUASAR_MIC_DISABLED` — see [`SessionConfig::mic_enabled`].
    pub mic: bool,
}

impl Default for StreamParams {
    fn default() -> Self {
        // 720p60 @ 8 Mbps.
        StreamParams {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 8000,
            h264_profile: PROFILE_CONSTRAINED_BASELINE.to_string(),
            codec: Codec::H264,
            abr_floor_kbps: 0,
            mic: false,
        }
    }
}

impl StreamParams {
    /// Read stream params from the environment, falling back to [`Default`]. Knobs:
    /// `QUASAR_WIDTH` / `QUASAR_HEIGHT` / `QUASAR_FPS` / `QUASAR_BITRATE_KBPS` /
    /// `QUASAR_H264_PROFILE` / `QUASAR_CODEC` / `QUASAR_MIC`.
    pub fn from_env() -> Self {
        let d = StreamParams::default();
        StreamParams {
            width: env_i32("QUASAR_WIDTH", d.width),
            height: env_i32("QUASAR_HEIGHT", d.height),
            fps: env_i32("QUASAR_FPS", d.fps),
            bitrate_kbps: env_i32("QUASAR_BITRATE_KBPS", d.bitrate_kbps as i32) as u32,
            h264_profile: std::env::var("QUASAR_H264_PROFILE").unwrap_or(d.h264_profile),
            // A junk QUASAR_CODEC degrades to h264 with a warning here rather than
            // failing the launch; the wire path errors the assignment instead.
            codec: Codec::resolve(None).unwrap_or_else(|e| {
                tracing::warn!(token = "codec-resolve-fallback", "{e}; using h264");
                Codec::H264
            }),
            // No wire floor on this path; QUASAR_ABR_FLOOR_KBPS / the ratio applies.
            abr_floor_kbps: 0,
            // QUASAR_MIC is a dev-only force; the wire grant is the source of truth.
            mic: env_bool("QUASAR_MIC"),
        }
    }
}

/// The ABR operating mode. Knob: `QUASAR_ABR_MODE`, else the legacy
/// `QUASAR_ABR=0` / `QUASAR_ABR_DISABLED=1` (→ `Off`), else `Smooth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbrMode {
    /// AS-03 governor: one-step-down / EWMA-gated-up. rtpgccbwe drives the CBR setpoint.
    Protective,
    /// Fixed CBR at the configured bitrate. rtpgccbwe stays attached so
    /// `transport.gcc_estimate_kbps` telemetry flows, but its estimate never retargets
    /// the encoder; zero `abr.retarget` events.
    Off,
    /// Smoothness-biased, encoder-aware down path; up-path identical to `Protective`.
    /// Caps a normal downshift to −12.5% with a longer dwell, smooths the estimate when
    /// the encoder is freshly saturated, and refuses a GCC-only >50% cliff while the
    /// encoder is over budget. Still drops fast (protective one-step, bypassing
    /// cap+dwell) on confirmed congestion, preserving the #68 emergency descent.
    Smooth,
}

/// Outcomes of classifying a raw `QUASAR_ABR_MODE`. Separates "unset or empty" (silent
/// fall-through) from "unrecognised" (warns).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbrModeEnv {
    Recognised(AbrMode),
    UnsetOrEmpty,
    Unrecognised,
}

impl AbrMode {
    /// Parse from a string (case-insensitive); unknown ⇒ `None`. Not named `from_str`:
    /// it returns `Option`, and that trips clippy's `should_implement_trait`.
    pub fn parse_env(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "protective" => Some(AbrMode::Protective),
            "off" => Some(AbrMode::Off),
            "smooth" => Some(AbrMode::Smooth),
            _ => None,
        }
    }

    /// The canonical wire string (matches the diagnostic bundle values).
    pub fn as_str(self) -> &'static str {
        match self {
            AbrMode::Protective => "protective",
            AbrMode::Off => "off",
            AbrMode::Smooth => "smooth",
        }
    }

    /// Classify a raw `QUASAR_ABR_MODE` (`None` if unset). A trimmed-empty value must
    /// classify exactly as unset: docker-compose forwards an unset host var as `""`,
    /// and that has to fall through silently, never as unrecognised.
    fn classify_env(raw: Option<&str>) -> AbrModeEnv {
        match raw.map(str::trim) {
            None | Some("") => AbrModeEnv::UnsetOrEmpty,
            Some(s) => match Self::parse_env(s) {
                Some(m) => AbrModeEnv::Recognised(m),
                None => AbrModeEnv::Unrecognised,
            },
        }
    }

    /// Resolve the ABR mode from the environment (see the type doc for precedence).
    pub fn from_env() -> Self {
        Self::from_lookup(&|k| std::env::var(k).ok())
    }

    /// Pure core of [`AbrMode::from_env`]: `lookup` supplies each var's raw value instead
    /// of reading process env directly.
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let raw = lookup("QUASAR_ABR_MODE");
        match Self::classify_env(raw.as_deref()) {
            AbrModeEnv::Recognised(m) => return m,
            // Empty-after-trim is treated as unset: silent fall-through, no WARN.
            AbrModeEnv::UnsetOrEmpty => {}
            AbrModeEnv::Unrecognised => {
                tracing::warn!(
                    token = "knob-invalid-abr-mode",
                    "QUASAR_ABR_MODE={:?} is not a recognised value (protective|off|smooth); \
                     falling back to legacy flags / default",
                    raw.as_deref().unwrap_or_default()
                );
            }
        }
        // Legacy disable flags.
        if matches!(
            lookup("QUASAR_ABR").as_deref(),
            Some("0") | Some("false") | Some("FALSE")
        ) || env_bool_from("QUASAR_ABR_DISABLED", lookup)
        {
            return AbrMode::Off;
        }
        // SPT-10: `smooth` ships as the default. Identical to `protective` on a clean
        // path; under netem it cut present σ p95 ~69→19 ms, freezes 14→2, browser fps
        // 47→60, and it preserves the #68 emergency fast-drop.
        AbrMode::Smooth
    }
}

/// Which encoder element to build. Agent-local; knob: `QUASAR_ENCODER`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderChoice {
    /// `openh264enc` — software, I420 in, emits constrained-baseline. Default.
    Openh264,
    /// `vah264lpenc` / `vah264enc` — VAAPI hardware (AMD/Intel), NV12 in.
    Va,
    /// `nvcudah264enc` — NVENC, `memory:CUDAMemory` NV12 in (ZC-02). Blackwell killed
    /// the legacy `nvh264enc` preset GUIDs, so the modern CUDA-memory encoder is the
    /// only option; `cudaconvert` feeds it NV12 from the compositor's BGRA.
    Nvenc,
    /// `vulkanh264enc` — Vulkan Video encode, `memory:VulkanImage` NV12 in. The
    /// compositor emits `memory:VulkanImage` directly, selected by `waylanddisplaysrc`'s
    /// `vulkan` property (see `source_branch::build_video_source`).
    Vulkan,
}

/// Everything needed to build and run one session pipeline. [`StreamParams`] is the
/// control-plane contract; the rest are agent-local realization knobs.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub stream: StreamParams,
    /// The encoder the pipeline actually builds as. The runner resolves any per-session
    /// codec fallback ([`pipeline::effective_encoder`]) once, after `gst::init`, and
    /// rewrites this, so every downstream site keys on it with no per-site branching.
    pub encoder: EncoderChoice,
    /// The host-configured encoder (`QUASAR_ENCODER` / hostcfg), retained across a codec
    /// fallback so `effective_media_snapshot` can surface configured-vs-actual.
    pub configured_encoder: EncoderChoice,
    /// The assigned codec (`sessions.codec` / `session_assign.stream.codec`), kept apart
    /// from `stream.codec` so the effective-media snapshot can surface an
    /// assigned-vs-streamed divergence.
    pub configured_codec: Codec,
    /// Whether `QUASAR_CODEC` moved this session off
    /// [`configured_codec`](Self::configured_codec), so a stray prod-agent desync is
    /// visible in the snapshot rather than silent.
    pub codec_env_override: bool,
    /// `waylanddisplaysrc` render-node: "software" (llvmpipe) or a DRM node path.
    /// Ignored under `use_test_src`.
    pub render_node: String,
    /// The operator-configured identity before canonicalization, so diagnostics can
    /// distinguish configured from resolved device paths.
    pub render_node_configured: String,
    /// CUDA device id shared by the compositor's `cuda-device-id`, the encoder's pin, and
    /// the SO-07 read-back. Knob: `QUASAR_CUDA_DEVICE`; ignored unless `encoder == Nvenc`.
    pub cuda_device_id: i32,
    /// Keyframe interval in frames (`QUASAR_GOP`).
    pub gop: u32,
    /// VA-only loss-resilience knob: slices per frame (`QUASAR_SLICES`). Default 8
    /// (SO-02) — more parallel VCN slices keep the encoder ahead of bitrate peaks,
    /// avoiding the drop-burst 4 slices still hit.
    pub num_slices: u32,
    /// VA encoder `target-usage` (`QUASAR_TARGET_USAGE`, 1=quality … 7=speed).
    /// Default 6 (Wolf's low-latency value). VA only.
    pub target_usage: u32,
    /// Interpipe→encoder leaky-queue depth in buffers (`QUASAR_QUEUE_BUFFERS`).
    /// Default 3 (≈50 ms @60fps); lower trims queueing latency.
    pub queue_buffers: u32,
    /// Host-stage latency probe (`QUASAR_LATENCY_PROBE`). Gates the per-frame stage
    /// timings the always-on pad probes publish as `probe_*` keys on `session_metrics`.
    /// Design: `docs/superpowers/specs/2026-08-18-latency-probe-design.md`.
    pub latency_probe: bool,
    /// Use `videotestsrc` instead of the compositor: transport/encode without a Wayland
    /// app (input is parsed + logged, not injected). An explicit test override.
    pub use_test_src: bool,
    /// Use a silent `audiotestsrc` instead of `pulsesrc`. Set when PulseAudio is
    /// unreachable (`QUASAR_USE_TEST_AUDIO`), or when `use_test_src` is true.
    pub use_test_audio: bool,
    /// STUN server URL for WAN ICE. LAN/host-local needs none.
    pub stun: Option<String>,
    /// The app container to launch into the session compositor. `None` ⇒ no app.
    pub container: Option<container::ContainerSpec>,
    /// `XDG_RUNTIME_DIR` holding the compositor's Wayland socket, bind-mounted into the
    /// app container. Must be a path the container runtime can resolve.
    pub runtime_dir: String,
    /// PulseAudio socket URI (`unix:/path/to/native`) for `pulsesrc` and the app
    /// container's `PULSE_SERVER`. `None` ⇒ no sidecar, and `use_test_audio` should then
    /// be true. Populated by [`host::SessionHost::prepare`].
    pub pulse_server: Option<String>,
    /// Why this session fell back to silent audio when it wanted real audio; `None` on
    /// the healthy path and under test audio. Reported on `effective_media.audio` so a
    /// muted session is visible above the agent, not just a WARN in a container log.
    pub audio_degraded_reason: Option<String>,
    /// `QUASAR_AUDIO_REQUIRED` — treat an unavailable PulseAudio sidecar as a session
    /// failure rather than degrading to silence. Off by default so headless/CI hosts
    /// still run; release deployments should turn it on.
    pub audio_required: bool,
    /// Idle-session reap window. After `running`, the WebRTC transport must establish
    /// within it and must not stay gone this long afterwards, or the runner tears the
    /// session down and reports `failed` so its reservation is reclaimed.
    /// `Duration::ZERO` disables. Knob: `QUASAR_IDLE_TIMEOUT_SECS`.
    pub idle_timeout: std::time::Duration,
    /// #484 app-boot watchdog budget; `None` disables it. Knob:
    /// `QUASAR_APP_BOOT_TIMEOUT_SECS` (hostcfg `app_boot_timeout_secs`).
    pub app_boot_timeout: Option<std::time::Duration>,
    /// ZC-03 full zero-copy VA: the compositor emits `memory:DMABuf` in a
    /// `vapostproc`-importable DRM modifier and `vapostproc` imports it, no system-memory
    /// hop. Knob: `QUASAR_ZEROCOPY`; gated by [`SessionConfig::dmabuf_zerocopy`].
    pub zerocopy: bool,
    /// ABR operating mode; see [`AbrMode`]. A control-plane host_settings push can
    /// overlay this via config_update (`abr_enabled` maps to Off/Protective).
    pub abr_mode: AbrMode,
    /// Explicit ABR floor (kbit/s) the governor never starves below. Precedence: the
    /// wire `session_assign.stream.abr_floor_kbps`, else `QUASAR_ABR_FLOOR_KBPS`, else
    /// (`None`) `ceiling × QUASAR_ABR_FLOOR_RATIO`.
    pub abr_floor_kbps: Option<u32>,
    /// The host/env ABR floor alone (`QUASAR_ABR_FLOOR_KBPS` or the `abr_floor_kbps` host
    /// setting), with the wire value NOT folded in. A profile floor travels with the
    /// rung; a host floor is absolute, so what the ladder may scale must be read here and
    /// never off merged [`abr_floor_kbps`](Self::abr_floor_kbps) — there a non-zero wire
    /// value wins, giving a host floor no effect whenever a profile also carries one.
    pub host_abr_floor_kbps: Option<u32>,
    /// Fraction of the ceiling used as the ABR floor when `abr_floor_kbps` is unset.
    /// Knob: `QUASAR_ABR_FLOOR_RATIO`.
    pub abr_floor_ratio: f64,
    /// SPT-08 ladder knobs snapshotted at assign time (live-class: a later
    /// `config_update` applies to the NEXT session, never this one).
    pub ladder: ladder::LadderSettings,
    /// ABR governor hysteresis knobs, snapshotted at assign time (live-class, as above).
    pub abr_governor: abr::AbrGovernorSettings,
    /// ULPFEC/RED redundancy percentage for the video transceiver (index 0). `0` leaves
    /// `fec-type`/`fec-percentage` untouched and puts no `red`/`ulpfec` lines in the
    /// offer. In `auto` mode this is reused as the *armed* level, not a static rate
    /// (default [`fec::DEFAULT_ARMED_PCT`]). Knob: `QUASAR_FEC_PERCENTAGE`.
    pub fec_percentage: u32,
    /// FEC operating mode. Knob: `QUASAR_FEC_MODE`, else derived from `fec_percentage`.
    /// `Auto` negotiates `ulp-red` at 0% up front and ramps `fec-percentage` on the
    /// agent-local loss signal ([`fec::FecController`]).
    pub fec_mode: fec::FecMode,
    /// Largest RTP packet the host sends, RTP header included, before SRTP/UDP/IP.
    /// Knob: `QUASAR_RTP_MTU`.
    pub rtp_mtu: u32,
    /// Shrink `rtp_mtu` mid-session when the path drops full-size packets (#1134).
    /// Knob: `QUASAR_RTP_MTU_SHRINK`.
    pub rtp_mtu_shrink: bool,
    /// The host's console-mode config, snapshotted from the agent's latched
    /// `config_update.console_config`. A `local_only` session needs it enabled; a streamed
    /// session never reads it.
    pub console_config: Option<crate::messages::ConsoleConfig>,
    /// Assignment-scoped output plan; defaults to stream-only for old control planes and
    /// standalone/dev sessions.
    pub video_topology: crate::messages::VideoTopology,
    /// #377: the session's effective `home_root`, driving pre-launch home provisioning
    /// and post-session home-usage measurement (`session::home`). Empty ⇒ both are
    /// no-ops. Held verbatim; absoluteness is validated at use.
    pub home_root: String,
    /// #375: host directory of 32-bit NVIDIA driver libs, bind-mounted read-only into the
    /// app container at `/opt/quasar/nvidia-lib32`, but only when the session has NVIDIA
    /// GPU access (gated in `container.rs`). Empty ⇒ no mount.
    pub nvidia_lib32_path: String,
    /// #227: rolling intra refresh on `vulkanh264enc`. Vulkan-only; needs the vendored
    /// `vkh264enc-intra-refresh.patch` (no-ops with a warning on an unpatched build, as
    /// `num_slices` does). Knob: `QUASAR_INTRA_REFRESH`.
    pub intra_refresh: bool,
    /// `vulkanh264enc` `intra-refresh-period` in frames (`QUASAR_INTRA_REFRESH_PERIOD`,
    /// 0 = continuous back-to-back cycles). Ignored unless `intra_refresh`.
    pub intra_refresh_period: u32,
    /// `QUASAR_NON_REF_P` ([`settings::RuntimeSettings::non_ref_p`]).
    pub non_ref_p: bool,
    /// `QUASAR_WEBRTC_PACER` ([`settings::webrtc_pacer`]): `rtpgccbwe` pacer properties.
    pub webrtc_pacer: settings::WebRtcPacer,
    /// Connection-scoped authorization for preparing and consuming Steam templates.
    pub source_policy: Option<std::sync::Arc<crate::source_policy::SourcePolicy>>,
    /// The `image_id` this session's container resolves to
    /// (`ImageManager::image_id_for_ref`; the wire's `AppSpec.image` carries none).
    /// `None` for test-src or an image never `image_ensure`'d, and seeding is then
    /// skipped rather than failing the launch.
    pub image_id: Option<String>,
    /// #425: the AUDIO webrtcbin's `latency` (rtpbin jitter-buffer target, ms); the video
    /// PC is untouched. Effectively the mic receive-leg jitter buffer, where webrtcbin's
    /// own 200 ms default dominates the ~250 ms round-trip on the mic loopback test.
    /// Knob: `QUASAR_MIC_JITTER_MS` (default 60, target 50-75 ms).
    pub mic_jitter_ms: u32,
    /// `session_assign.kind` (amendment 39); `None` from a control plane that predates it,
    /// whose sessions are never held or parked.
    pub kind: Option<crate::messages::SessionKind>,
    /// `session_assign.transport` is `"webtransport"` (amendment 54): the encode chain
    /// also feeds the agent's WebTransport listener. WebRTC stays available as fallback.
    pub webtransport: bool,
    /// `session_assign.pyrowave` (amendment 55), kept only for a served WebTransport session.
    pub pyrowave: Option<crate::webtransport::PyroWaveGrant>,
    /// The vendor behind `render_node`, `None` when unknown: looked up on first use by
    /// `pipeline::source_branch::linear_encode_src`. Clones share it, so an app swap or an
    /// encoder rebuild neither looks nor logs again.
    pub encode_src_vendor:
        std::sync::Arc<std::sync::OnceLock<Option<crate::gpu_vendor::GpuVendor>>>,
}

/// Default `XDG_RUNTIME_DIR` for the Wayland socket. Matches the deploy run scripts.
pub(crate) fn default_runtime_dir() -> String {
    std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp/runtime-quasar".to_string())
}

impl SessionConfig {
    /// Build from the environment plus the `use_test_src` / `stun` command-line flags.
    pub fn from_env(use_test_src: bool, stun: Option<String>) -> Self {
        let encoder = settings::resolve_encoder_choice();
        let stream = StreamParams::from_env();
        // On this path QUASAR_CODEC IS the codec source, not an override of a
        // control-plane value, so no override is recorded.
        let configured_codec = stream.codec;
        SessionConfig {
            stream,
            encoder,
            configured_encoder: encoder,
            configured_codec,
            codec_env_override: false,
            render_node: std::env::var("QUASAR_RENDER_NODE")
                .unwrap_or_else(|_| "software".to_string()),
            render_node_configured: std::env::var("QUASAR_RENDER_NODE")
                .unwrap_or_else(|_| "software".to_string()),
            // env_i32 rejects non-positive, so read directly to allow device 0.
            cuda_device_id: std::env::var("QUASAR_CUDA_DEVICE")
                .ok()
                .and_then(|s| s.parse::<i32>().ok())
                .filter(|&n| n >= 0)
                .unwrap_or(0),
            gop: env_i32("QUASAR_GOP", 60) as u32,
            num_slices: env_i32("QUASAR_SLICES", 8) as u32,
            target_usage: env_i32("QUASAR_TARGET_USAGE", 6) as u32,
            queue_buffers: env_i32("QUASAR_QUEUE_BUFFERS", 3) as u32,
            latency_probe: env_bool("QUASAR_LATENCY_PROBE"),
            use_test_src,
            use_test_audio: use_test_src || env_bool("QUASAR_USE_TEST_AUDIO"),
            stun,
            // QUASAR_APP_IMAGE on this path; the agent path fills it from the assign's
            // AppSpec (see for_assignment).
            container: container::ContainerSpec::from_env(),
            runtime_dir: default_runtime_dir(),
            pulse_server: None,
            audio_degraded_reason: None,
            audio_required: env_bool("QUASAR_AUDIO_REQUIRED"),
            idle_timeout: std::time::Duration::from_secs(env_u64("QUASAR_IDLE_TIMEOUT_SECS", 120)),
            app_boot_timeout: settings::app_boot_budget(settings::app_boot_timeout_from(
                std::env::var("QUASAR_APP_BOOT_TIMEOUT_SECS").ok(),
            )),
            zerocopy: env_bool("QUASAR_ZEROCOPY"),
            abr_mode: AbrMode::from_env(),
            abr_floor_kbps: std::env::var("QUASAR_ABR_FLOOR_KBPS")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&n| n > 0),
            // No wire floor on this path, so this equals the merged one. Kept a separate
            // read rather than an alias, so the two never drift if a wire source arrives.
            host_abr_floor_kbps: std::env::var("QUASAR_ABR_FLOOR_KBPS")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&n| n > 0),
            abr_floor_ratio: env_f64("QUASAR_ABR_FLOOR_RATIO", 0.3),
            ladder: ladder::LadderSettings::from_env(),
            abr_governor: abr::AbrGovernorSettings::from_env(),
            fec_percentage: env_fec_percentage("QUASAR_FEC_PERCENTAGE"),
            fec_mode: resolve_fec_mode(env_fec_percentage("QUASAR_FEC_PERCENTAGE")),
            rtp_mtu: env_rtp_mtu("QUASAR_RTP_MTU"),
            rtp_mtu_shrink: ladder::env_flag_default_true("QUASAR_RTP_MTU_SHRINK", &|k| {
                std::env::var(k).ok()
            }),
            console_config: None,
            video_topology: crate::messages::VideoTopology::StreamOnly,
            // env-direct: from_env has no settings overlay. The assign path snapshots
            // the effective values instead.
            home_root: std::env::var("QUASAR_HOME_ROOT").unwrap_or_default(),
            nvidia_lib32_path: crate::env_value::var("QUASAR_NV_LIB32_PATH").unwrap_or_default(),
            intra_refresh: env_bool("QUASAR_INTRA_REFRESH"),
            intra_refresh_period: env_u64("QUASAR_INTRA_REFRESH_PERIOD", 0) as u32,
            non_ref_p: env_bool("QUASAR_NON_REF_P"),
            webrtc_pacer: settings::webrtc_pacer(),
            // No connection-level agent state to snapshot here; callers that want
            // seeding set these explicitly after construction.
            source_policy: None,
            image_id: None,
            mic_jitter_ms: env_mic_jitter_ms("QUASAR_MIC_JITTER_MS"),
            kind: None,
            webtransport: false,
            pyrowave: None,
            encode_src_vendor: Default::default(),
        }
    }

    /// Whether this session negotiates a microphone (client → host) m-line. Both gates
    /// must pass: the wire grant `session_assign.stream.mic`, and the host kill switch
    /// `QUASAR_MIC_DISABLED` unset (`pipeline::mic_disabled`, mirror of
    /// `QUASAR_AUDIO_DISABLED`). Actually *building* the mic path additionally needs an
    /// audio webrtcbin and a live PulseAudio sidecar (`pipeline::build_encode_pipeline`).
    pub fn mic_enabled(&self) -> bool {
        self.stream.mic && !pipeline::mic_disabled()
    }

    /// The ABR governor configuration, or `None` in `Off` mode (static CBR). Ceiling is
    /// the configured profile/tier bitrate; floor is the resolved `abr_floor_kbps`,
    /// clamped to `[500, ceiling-1]`.
    pub fn abr_config(&self) -> Option<abr::AbrConfig> {
        if self.abr_mode == AbrMode::Off {
            return None;
        }
        let ceiling = self.stream.bitrate_kbps;
        let derived = (ceiling as f64 * self.abr_floor_ratio).round() as u32;
        let floor = self
            .abr_floor_kbps
            .unwrap_or(derived)
            .clamp(500, ceiling.saturating_sub(1).max(500));
        let fps = self.stream.fps.max(1) as u32;
        // `abr_governor` overlays the operator hysteresis knobs, resolved
        // `env ← config_update` like every other RuntimeSettings field; reading them off
        // the process env instead makes them unreachable from a Host Settings push.
        let base = match self.abr_mode {
            AbrMode::Smooth => abr::AbrConfig::new_smooth(floor, ceiling, fps),
            _ => abr::AbrConfig::new(floor, ceiling, fps),
        };
        Some(self.abr_governor.apply_to(base))
    }

    /// SPT-08 adaptation ladder config, or `None` when NO rung is armed. The ladder
    /// rides the `Smooth` mode's per-window classifier hook, so `Protective`/`Off` never
    /// engage any rung; that gate is announced by [`Self::ladder_gate_warning`].
    ///
    /// #502: each rung has its own switch. `abr_ladder` / `QUASAR_ABR_LADDER` is the
    /// encoder-speed-bias rung alone; off ⇒ `max_bias = 0`, which
    /// [`ladder::Ladder::observe`] treats as "rung disabled". It must never disarm
    /// `abr_ladder_resolution` / `abr_ladder_fps`: doing so silently ran two full netem
    /// experiments with no rung and no log line
    /// (`docs/reports/2026-08-22-vulkanscale-validation/REPORT.md`).
    ///
    /// Knobs come from the [`ladder`](Self::ladder) snapshot, not the process env, which
    /// is what makes them admin-editable per host.
    pub fn ladder_config(&self) -> Option<ladder::LadderConfig> {
        if self.abr_mode != AbrMode::Smooth {
            return None;
        }
        let s = &self.ladder.for_session(self.webtransport);
        if !s.enabled && !s.resolution_enabled && !s.fps_enabled {
            return None;
        }
        let mut cfg = s.to_config();
        if !s.enabled {
            // Retire the speed-bias rung only; every other rung keeps its own switch.
            // `max_bias = 0` is the ladder module's own "rung disabled" encoding, so no
            // new code path enters the decision machine.
            cfg.max_bias = 0;
        }
        Some(cfg)
    }

    /// The one-line operator warning for a ladder rung armed on this host that cannot run
    /// in this session's ABR mode, or `None` when there is nothing to say.
    ///
    /// The resolution/fps rungs ride the `Smooth` classifier hook, so `protective`/`off`
    /// leave them inert whatever the per-rung knobs say. That interaction is invisible in
    /// `GET /v1/admin/hosts/{id}/settings`, so the agent says it out loud once per
    /// session. Pure (the caller logs it) so it is testable with no tracing subscriber.
    pub fn ladder_gate_warning(&self) -> Option<String> {
        // The host's own settings: a default nobody set is not worth a warning.
        let s = &self.ladder;
        if self.abr_mode == AbrMode::Smooth || !(s.resolution_enabled || s.fps_enabled) {
            return None;
        }
        let armed = match (s.resolution_enabled, s.fps_enabled) {
            (true, true) => "abr_ladder_resolution + abr_ladder_fps are",
            (true, false) => "abr_ladder_resolution is",
            _ => "abr_ladder_fps is",
        };
        Some(format!(
            "SPT-08 ladder: {armed} ON for this host, but abr_mode={} — the ladder rungs \
             only run in `smooth` mode, so they are INERT for this session. Set \
             abr_mode=smooth on the host to arm them.",
            self.abr_mode.as_str(),
        ))
    }

    /// The resolved FEC setup: whether to negotiate `ulp-red`, the `fec-percentage` set
    /// at build, whether to run the auto controller, and the armed level. Pure
    /// derivation (see [`fec::derive_plan`]).
    pub fn fec_plan(&self) -> fec::FecPlan {
        fec::derive_plan(self.fec_mode, self.fec_percentage)
    }

    /// The auto FEC controller configuration, defaults overlaid by the operator
    /// `QUASAR_FEC_*` hysteresis knobs. Only meaningful when
    /// [`fec_plan().controller_enabled`](fec::FecPlan::controller_enabled).
    pub fn fec_controller_config(&self) -> fec::FecControllerConfig {
        fec::FecControllerConfig {
            arm_loss_pct: env_f64(
                "QUASAR_FEC_ARM_LOSS_PCT",
                fec::FecControllerConfig::DEFAULT_ARM_LOSS_PCT,
            ),
            arm_windows: env_i32(
                "QUASAR_FEC_ARM_WINDOWS",
                fec::FecControllerConfig::DEFAULT_ARM_WINDOWS as i32,
            ) as u32,
            disarm_windows: env_i32(
                "QUASAR_FEC_DISARM_WINDOWS",
                fec::FecControllerConfig::DEFAULT_DISARM_WINDOWS as i32,
            ) as u32,
            max_flaps: env_i32(
                "QUASAR_FEC_MAX_FLAPS",
                fec::FecControllerConfig::DEFAULT_MAX_FLAPS as i32,
            ) as u32,
            armed_pct: self.fec_plan().armed_pct,
            window_s: env_u64(
                "QUASAR_FEC_WINDOW_S",
                fec::FecControllerConfig::DEFAULT_WINDOW_S,
            )
            .max(1),
        }
    }

    /// ZC-03 active? Requires `QUASAR_ZEROCOPY` and the VA encoder. The DMABuf
    /// format/modifier is negotiated from `vapostproc`'s caps at pipeline build; with no
    /// compatible one the path falls back to ZC-01's read-back + upload.
    pub fn dmabuf_zerocopy(&self) -> bool {
        self.zerocopy && self.encoder == EncoderChoice::Va
    }

    /// Apply the `QUASAR_CODEC` force override loudly. The env beats the assigned wire
    /// codec, so a real change must WARN with both values and record
    /// [`codec_env_override`](Self::codec_env_override); otherwise a stray production
    /// `QUASAR_CODEC` silently desyncs `sessions.codec` from the streamed codec.
    /// [`configured_codec`](Self::configured_codec) stays at the assigned value. A junk
    /// value is warned and ignored: it must never reject a valid assignment. Idempotent
    /// when the env matches.
    pub fn apply_codec_env_override(&mut self) {
        self.apply_codec_override_from(std::env::var("QUASAR_CODEC").ok().as_deref());
    }

    /// Pure core of [`apply_codec_env_override`](Self::apply_codec_env_override): `raw`
    /// is the `QUASAR_CODEC` value as read from env, `None` for unset.
    fn apply_codec_override_from(&mut self, raw: Option<&str>) {
        let raw = match raw {
            Some(v) if !v.trim().is_empty() => v,
            _ => return,
        };
        let forced = match Codec::parse(raw) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    token = "knob-invalid-codec-override",
                    "QUASAR_CODEC={raw:?} is invalid ({e}); ignoring the codec override"
                );
                return;
            }
        };
        if forced != self.stream.codec {
            tracing::warn!(
                token = "codec-force-override-applied",
                "QUASAR_CODEC={} OVERRIDES the control-plane-assigned codec {} for this session — \
                 the stream will be {} while sessions.codec (DB) says {}. This is the agent-side \
                 force escape hatch; unset QUASAR_CODEC on production agents to avoid a silent desync.",
                forced.as_str(),
                self.stream.codec.as_str(),
                forced.as_str(),
                self.stream.codec.as_str(),
            );
            self.stream.codec = forced;
            self.codec_env_override = true;
        }
    }

    /// Build a config for an assigned session from the agent's resolved runtime settings
    /// (latest `config_update`, or the env baseline). Stream params and `container` come
    /// from the `session_assign`; agent-local knobs come from `settings`.
    pub fn for_assignment_with(
        settings: &settings::RuntimeSettings,
        stream: StreamParams,
        container: Option<container::ContainerSpec>,
    ) -> Self {
        let use_test_src = env_bool("QUASAR_USE_TEST_SRC");
        // Capture the wire floor before `stream` moves into the config.
        let wire_abr_floor_kbps = stream.abr_floor_kbps;
        // Still the assigned codec here: the QUASAR_CODEC override applies later, at
        // session build.
        let configured_codec = stream.codec;
        SessionConfig {
            stream,
            encoder: settings.encoder,
            configured_encoder: settings.encoder,
            configured_codec,
            codec_env_override: false,
            render_node: settings.render_node.clone(),
            render_node_configured: settings.render_node_configured.clone(),
            cuda_device_id: settings.cuda_device_id,
            gop: settings.gop,
            num_slices: settings.num_slices,
            target_usage: settings.target_usage,
            queue_buffers: settings.queue_buffers,
            latency_probe: settings.latency_probe,
            use_test_src,
            use_test_audio: use_test_src || env_bool("QUASAR_USE_TEST_AUDIO"),
            stun: None,
            container,
            runtime_dir: default_runtime_dir(),
            pulse_server: None,
            audio_degraded_reason: None,
            audio_required: env_bool("QUASAR_AUDIO_REQUIRED"),
            idle_timeout: std::time::Duration::from_secs(settings.idle_timeout_secs),
            app_boot_timeout: settings::app_boot_budget(settings.app_boot_timeout_secs),
            zerocopy: settings.zerocopy,
            abr_mode: settings.abr_mode,
            // A non-zero wire floor takes precedence; 0 means the env/ratio fallback
            // (`QUASAR_ABR_FLOOR_KBPS`) applies.
            abr_floor_kbps: if wire_abr_floor_kbps > 0 {
                Some(wire_abr_floor_kbps)
            } else {
                settings.abr_floor_kbps
            },
            // Unmerged and unconditional: the wire value must not mask a host floor,
            // which is absolute whether or not the profile also named one.
            host_abr_floor_kbps: settings.abr_floor_kbps,
            abr_floor_ratio: settings.abr_floor_ratio,
            ladder: settings.ladder,
            abr_governor: settings.abr_governor,
            // env-direct, not a RuntimeSettings/hostcfg knob.
            fec_percentage: env_fec_percentage("QUASAR_FEC_PERCENTAGE"),
            fec_mode: resolve_fec_mode(env_fec_percentage("QUASAR_FEC_PERCENTAGE")),
            rtp_mtu: env_rtp_mtu("QUASAR_RTP_MTU"),
            rtp_mtu_shrink: ladder::env_flag_default_true("QUASAR_RTP_MTU_SHRINK", &|k| {
                std::env::var(k).ok()
            }),
            console_config: None,
            video_topology: crate::messages::VideoTopology::StreamOnly,
            // Snapshot so provision + measurement use the value this session was
            // assigned under.
            home_root: settings.home_root.clone(),
            // Snapshot so a mid-session config change can't tear the running container.
            nvidia_lib32_path: settings.nvidia_lib32_path.clone(),
            intra_refresh: env_bool("QUASAR_INTRA_REFRESH"),
            intra_refresh_period: env_u64("QUASAR_INTRA_REFRESH_PERIOD", 0) as u32,
            non_ref_p: settings.non_ref_p,
            webrtc_pacer: settings::webrtc_pacer(),
            // `agent.rs`'s SessionAssign handler sets these right after construction,
            // alongside `cfg.console_config` / `cfg.video_topology`.
            source_policy: None,
            image_id: None,
            mic_jitter_ms: env_mic_jitter_ms("QUASAR_MIC_JITTER_MS"),
            kind: None,
            webtransport: false,
            pyrowave: None,
            encode_src_vendor: Default::default(),
        }
    }

    /// [`Self::for_assignment_with`] against the baseline runtime settings. The source
    /// defaults to the real compositor + container launch; `QUASAR_USE_TEST_SRC` is the
    /// only way to `videotestsrc`.
    pub fn for_assignment(
        stream: StreamParams,
        container: Option<container::ContainerSpec>,
    ) -> Self {
        Self::for_assignment_with(&settings::RuntimeSettings::baseline(), stream, container)
    }
}

static GST_INIT: Once = Once::new();

/// Has this process already scanned the GStreamer registry? A plugin feature that
/// appears on disk after the scan can never be registered, so `cuda_runtime` uses this
/// to decide whether freshly-placed NVRTC needs a process restart
/// (`cuda_runtime::restart_needed_after_placement`).
pub fn gst_initialised() -> bool {
    GST_INIT.is_completed()
}

/// Initialise GStreamer exactly once per process (see [`init_gstreamer`]). Safe from any
/// thread; subsequent calls are no-ops. The agent's init, and so the one place segtrap
/// goes off: it turns a SIGSEGV on any thread during a plugin load into `exit(-1)`
/// blamed on that plugin, and off, the fault keeps its signal and its core (#267). A
/// probe child calls [`init_gstreamer`] itself and keeps it: its exit code is its
/// verdict, and 255 reads as indeterminate where a signal reads as a failed check.
pub fn ensure_gst_init(cfg: &SessionConfig) -> anyhow::Result<()> {
    let mut result = Ok(());
    GST_INIT.call_once(|| {
        // SAFETY: sets one flag GStreamer reads at each plugin load. Called raw because
        // the safe wrapper panics after init, which a test process has already done.
        unsafe { gstreamer::ffi::gst_segtrap_set_enabled(glib::ffi::GFALSE) };
        result = init_gstreamer(cfg);
    });
    result
}

/// The per-process registry file. Per-process forces a scan against the runtime GPU:
/// VA/NVENC/Vulkan elements register only for a GPU present at scan time, and the image
/// bakes its registry with none.
fn gst_registry_path() -> String {
    format!("/tmp/quasar-gst-registry-{}.bin", std::process::id())
}

/// Every environment write GStreamer, Mesa and the compositor depend on. `main` calls it
/// before the runtime's threads exist: `setenv` beside a `getenv` on another thread is a
/// use-after-free on a libc that frees the old array, and all three read the environment
/// while a device comes up. Guarded by `tests/process_env_convention.rs`.
///
/// `GST_REGISTRY` is unconditional: a `config_update` can flip a software-env host to a
/// hardware encoder with no restart, and a scan gated on the encoder would strand it on
/// the baked registry.
pub fn prepare_gst_env() {
    std::env::set_var("GST_REGISTRY", gst_registry_path());
    apply_intel_vulkan_video_knob();
}

/// Initialise GStreamer. Must run before any other GStreamer API, and after
/// [`prepare_gst_env`] in a process that streams. Removes a registry file a previous
/// process left under this pid, which a container restart reuses.
pub fn init_gstreamer(_cfg: &SessionConfig) -> anyhow::Result<()> {
    use anyhow::Context;
    let _ = std::fs::remove_file(gst_registry_path());
    gstreamer::init().context("failed to initialise GStreamer")?;
    Ok(())
}

/// `ANV_DEBUG`, the Mesa knob that governs Intel Vulkan Video.
const ANV_DEBUG_VAR: &str = "ANV_DEBUG";
/// The flag `ANV_DEBUG` needs for an Intel host to advertise Vulkan Video at all. Only
/// the encode bit: Mesa's `KHR_video_queue` is `decode || encode`, and Quasar never
/// decodes on the host, so `video-decode` would register ANV decode elements for nothing.
const ANV_VIDEO_FLAG: &str = "video-encode";
/// Mesa's other video flag. Never added, only removed, so that turning the knob off
/// really does take Vulkan Video away from an operator who had set it by hand.
const ANV_VIDEO_DECODE_FLAG: &str = "video-decode";
/// Quasar's escape hatch for [`apply_intel_vulkan_video_knob`].
const INTEL_VULKAN_VIDEO_VAR: &str = "QUASAR_INTEL_VULKAN_VIDEO";

/// Reconcile `ANV_DEBUG` with `QUASAR_INTEL_VULKAN_VIDEO` before GStreamer initialises.
///
/// Mesa's Intel Vulkan driver gates the whole Vulkan Video extension family behind an
/// instance debug flag (`ANV_DEBUG`, parsed in Mesa's `anv_instance.c`; consumed in
/// `anv_physical_device.c::get_device_extensions`):
///
/// ```text
/// .KHR_video_queue        = video_decode_enabled || video_encode_enabled,
/// .KHR_video_encode_queue = video_encode_enabled,
/// ```
///
/// With neither bit set the physical device does not advertise `VK_KHR_video_queue`, and
/// because every other video extension declares it as a dependency, GStreamer's device
/// open logs one line — `Could not enable extension VK_KHR_video_queue` — and then
/// registers NO vulkan video element. The symptom is a host where `vulkansink` exists (so
/// the device plainly opened) while the codec probe reports an empty set, which reads like
/// a broken GPU and is not one (#126).
///
/// The image already sets `ANV_DEBUG` so that a `docker exec … gst-inspect-1.0` agrees
/// with the running agent. This runs anyway, because the image is not the only thing that
/// decides the agent's environment: an older image, or a compose file that sets
/// `ANV_DEBUG` for its own reasons, would otherwise silently lose the flag. It is also the
/// only thing that honours the knob, since nothing else can un-set an image `ENV`.
///
/// Deliberately NOT gated on the detected vendor. `ANV_DEBUG` is read by exactly one
/// driver, so setting it on an AMD or NVIDIA host does nothing at all, while gating on
/// [`crate::gpu_vendor::detect`] would strand an Intel host whose vendor cannot be read
/// from inside the container.
///
/// Must run before `gstreamer::init`: the vulkan plugin builds its instance during plugin
/// registration, and Mesa reads the variable once, when the instance is created.
///
/// Scope worth knowing before trusting the path. Mesa ships the flag off and does not
/// treat ANV Vulkan Video as validated. In the pinned Mesa the encode extensions are
/// gated only on the flag and on the driver being built with the H.264/H.265 encode
/// codecs (`anv_physical_device.c`), not on a platform generation; which Intel parts
/// actually expose a usable encode queue is not established here, and nobody on the
/// project has the hardware. Gen12 integrated parts are the expected target; DG2/Arc
/// is untested.
fn apply_intel_vulkan_video_knob() {
    let enabled = intel_vulkan_video_enabled(std::env::var(INTEL_VULKAN_VIDEO_VAR).ok().as_deref());
    let existing = std::env::var(ANV_DEBUG_VAR).ok();
    if !enabled && anv_debug_has_all(existing.as_deref()) {
        // Mesa's `all` turns on every flag, video included; the only way to honour the
        // knob would be to guess the full flag list, so say so instead of no-op'ing.
        tracing::warn!(
            token = "intel-vulkan-video-all-flag",
            prior = existing.as_deref().unwrap_or(""),
            "{INTEL_VULKAN_VIDEO_VAR} is off but {ANV_DEBUG_VAR} contains `all`, which keeps \
             Vulkan Video on; replace `all` with the specific flags you want"
        );
        return;
    }
    let Some(value) = anv_debug_for(existing.as_deref(), enabled) else {
        return;
    };
    if value.is_empty() {
        tracing::info!(
            token = "intel-vulkan-video-disabled",
            prior = existing.as_deref().unwrap_or(""),
            "{INTEL_VULKAN_VIDEO_VAR} is off — clearing {ANV_DEBUG_VAR}; on an Intel host Mesa \
             will not advertise Vulkan Video and no vulkan encoder element can register"
        );
        std::env::remove_var(ANV_DEBUG_VAR);
        return;
    }
    if enabled {
        tracing::info!(
            token = "intel-vulkan-video-enabled",
            prior = existing.as_deref().unwrap_or(""),
            "{ANV_DEBUG_VAR}={value} — Mesa's Intel Vulkan driver advertises Vulkan Video only \
             while this is set, and no other driver reads it"
        );
    } else {
        tracing::info!(
            token = "intel-vulkan-video-disabled",
            prior = existing.as_deref().unwrap_or(""),
            "{INTEL_VULKAN_VIDEO_VAR} is off — {ANV_DEBUG_VAR}={value} keeps the other flags but \
             drops the video ones; on an Intel host no vulkan encoder element can register"
        );
    }
    std::env::set_var(ANV_DEBUG_VAR, value);
}

/// Parse `QUASAR_INTEL_VULKAN_VIDEO`. Default ON, and an unrecognised value warns and
/// stays on: this knob exists only to back OUT of the opt-in, and a typo must not be the
/// thing that silently leaves an Intel host with no hardware encoder. Same accepted
/// values as the `QUASAR_VULKAN_*` codec knobs.
fn intel_vulkan_video_enabled(raw: Option<&str>) -> bool {
    let Some(v) = raw.map(str::trim) else {
        return true;
    };
    match v.to_ascii_lowercase().as_str() {
        "" | "1" | "true" | "on" => true,
        "0" | "false" | "off" => false,
        _ => {
            tracing::warn!(
                token = "knob-invalid-intel-vulkan-video",
                "{INTEL_VULKAN_VIDEO_VAR}='{v}' is not a recognised value (expected one of \
                 1/true/on/0/false/off) — ignoring it and leaving Vulkan Video enabled on this \
                 Intel host"
            );
            true
        }
    }
}

/// What `ANV_DEBUG` should become, or `None` when it already agrees with `enabled`. An
/// empty string means the variable should be REMOVED rather than set to `""` — Mesa
/// tolerates an empty value, but leaving one behind would misreport the host's state to
/// anyone reading its environment.
///
/// Mesa parses this as a separated flag list, so an operator's own flags are merged rather
/// than clobbered when enabling: someone debugging with `ANV_DEBUG=no-sparse` must not
/// silently lose it. Disabling removes BOTH video flags, including a `video-decode` this
/// never adds, because the knob's promise is that Vulkan Video is off afterwards.
fn anv_debug_for(existing: Option<&str>, enabled: bool) -> Option<String> {
    let mut flags: Vec<&str> = anv_debug_flags(existing);
    let before = flags.len();
    if enabled {
        if flags.contains(&ANV_VIDEO_FLAG) {
            return None;
        }
        flags.push(ANV_VIDEO_FLAG);
    } else {
        flags.retain(|f| *f != ANV_VIDEO_FLAG && *f != ANV_VIDEO_DECODE_FLAG);
        if flags.len() == before {
            return None;
        }
    }
    Some(flags.join(","))
}

/// Split `ANV_DEBUG` the way Mesa does (`u_debug.c`: comma, space or newline separated).
/// Splitting on commas alone would let `ANV_DEBUG="no-sparse video-encode"` hide the
/// video flag from the off-switch.
fn anv_debug_flags(existing: Option<&str>) -> Vec<&str> {
    existing
        .unwrap_or("")
        .split([',', ' ', '\n', '\t'])
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .collect()
}

/// Mesa's `all` token enables every flag, the video ones included.
fn anv_debug_has_all(existing: Option<&str>) -> bool {
    anv_debug_flags(existing).contains(&"all")
}

/// Parse an `i32` env var, keeping only strictly-positive values (empty/junk ⇒ default).
fn env_i32(var: &str, default: i32) -> i32 {
    std::env::var(var)
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

/// Parse a `u64` env var. `0` is accepted and meaningful (it disables the idle
/// timeout); junk/empty ⇒ default.
fn env_u64(var: &str, default: u64) -> u64 {
    std::env::var(var)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(default)
}

/// Parse `QUASAR_FEC_PERCENTAGE`: unset/empty ⇒ `0` (off, silently). Out of `0..=100`
/// or unparseable ⇒ warn and `0`, never a nonsensical redundancy on the transceiver.
fn env_fec_percentage(var: &str) -> u32 {
    fec_percentage_from(var, std::env::var(var).ok().as_deref())
}

/// Pure core of [`env_fec_percentage`]: `raw` is the env value as read, `None` for
/// unset; `var` names the knob for the warn message.
fn fec_percentage_from(var: &str, raw: Option<&str>) -> u32 {
    match raw {
        None | Some("") => 0,
        Some(s) => match s.parse::<u32>() {
            Ok(n) if n <= 100 => n,
            _ => {
                tracing::warn!(
                    token = "knob-invalid-fec-percentage",
                    "{var}={s:?} is not a valid percentage (0-100) — FEC disabled (0)"
                );
                0
            }
        },
    }
}

/// Default `QUASAR_RTP_MTU`: libwebrtc's own packet cap, so a 1280-MTU IPv6 path (VPN,
/// mobile tunnel) carries every packet with room for SRTP, UDP and IPv6 (#1131).
pub const DEFAULT_RTP_MTU: u32 = 1200;
/// `QUASAR_RTP_MTU` bounds. 1436 fills a 1500-byte IPv6 path after SRTP's largest tag
/// (16), UDP (8) and IPv6 (40). 900 is a packet-rate floor, not a path size (#1134 shrinks
/// no lower): its payload is 852 bytes, 1.6x the packets of the old 1400-byte default.
pub(crate) const RTP_MTU_RANGE: std::ops::RangeInclusive<u32> = 900..=1436;

fn env_rtp_mtu(var: &str) -> u32 {
    rtp_mtu_from(var, std::env::var(var).ok().as_deref())
}

/// Pure core of [`env_rtp_mtu`]: unset/empty ⇒ default; unparseable or out of range ⇒
/// warn and default.
fn rtp_mtu_from(var: &str, raw: Option<&str>) -> u32 {
    match non_blank(raw) {
        None => DEFAULT_RTP_MTU,
        Some(s) => match s.parse::<u32>() {
            Ok(n) if RTP_MTU_RANGE.contains(&n) => n,
            _ => {
                tracing::warn!(
                    token = "knob-invalid-rtp-mtu",
                    "{var}={s:?} is not a valid RTP packet size ({}-{} bytes) — \
                     falling back to the default ({DEFAULT_RTP_MTU})",
                    RTP_MTU_RANGE.start(),
                    RTP_MTU_RANGE.end()
                );
                DEFAULT_RTP_MTU
            }
        },
    }
}

/// The deepest microphone jitter buffer accepted. The WebTransport microphone queues at most
/// 100 packets (1 s), and a buffer that fills that before it primes resets on every push and
/// plays nothing: half of it leaves room.
pub(crate) const MIC_JITTER_MAX_MS: u32 = 500;

/// Parse `QUASAR_MIC_JITTER_MS`: unset/empty ⇒ 60 ms. Unparseable or `0` ⇒ warn and use
/// the default; a 0 ms jitter buffer turns any reorder or late arrival into an audible
/// gap. Over [`MIC_JITTER_MAX_MS`] ⇒ warn and use that.
fn env_mic_jitter_ms(var: &str) -> u32 {
    mic_jitter_ms_from(var, std::env::var(var).ok().as_deref())
}

/// Pure core of [`env_mic_jitter_ms`]: `raw` is the env value as read, `None` for
/// unset; `var` names the knob for the warn message.
fn mic_jitter_ms_from(var: &str, raw: Option<&str>) -> u32 {
    const DEFAULT_MIC_JITTER_MS: u32 = 60;
    match non_blank(raw) {
        None => DEFAULT_MIC_JITTER_MS,
        Some(s) => match s.parse::<u32>() {
            Ok(n) if n > MIC_JITTER_MAX_MS => {
                tracing::warn!(
                    token = "knob-clamped-mic-jitter-ms",
                    "{var}={s:?} is over the {MIC_JITTER_MAX_MS} ms the microphone buffer can hold \
                     — using {MIC_JITTER_MAX_MS} ms"
                );
                MIC_JITTER_MAX_MS
            }
            Ok(n) if n > 0 => n,
            _ => {
                tracing::warn!(
                    token = "knob-invalid-mic-jitter-ms",
                    "{var}={s:?} is not a valid positive millisecond value — \
                     falling back to the default ({DEFAULT_MIC_JITTER_MS} ms)"
                );
                DEFAULT_MIC_JITTER_MS
            }
        },
    }
}

/// Resolve the FEC mode: `QUASAR_FEC_MODE`, else derived from
/// `QUASAR_FEC_PERCENTAGE` (`0` ⇒ `Off`, `>0` ⇒ `Fixed`). An empty-after-trim value
/// falls through silently, exactly like absent (docker-compose forwards an unset host
/// var as `=""`); an unrecognised non-empty value warns, then derives.
fn resolve_fec_mode(percentage: u32) -> fec::FecMode {
    let derived = if percentage > 0 {
        fec::FecMode::Fixed
    } else {
        fec::FecMode::Off
    };
    let raw = std::env::var("QUASAR_FEC_MODE").ok();
    match fec::FecMode::classify_env(raw.as_deref()) {
        fec::FecModeEnv::Recognised(m) => m,
        fec::FecModeEnv::UnsetOrEmpty => derived,
        fec::FecModeEnv::Unrecognised => {
            tracing::warn!(
                token = "knob-invalid-fec-mode",
                "QUASAR_FEC_MODE={:?} is not a recognised value (off|fixed|auto); \
                 deriving from QUASAR_FEC_PERCENTAGE ({})",
                raw.as_deref().unwrap_or_default(),
                derived.as_str(),
            );
            derived
        }
    }
}

/// Parse an `f64` env var, keeping only finite, strictly-positive values.
fn env_f64(var: &str, default: f64) -> f64 {
    std::env::var(var)
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n > 0.0)
        .unwrap_or(default)
}

/// Parse a boolean-ish env var: `"1"`/`"true"`/`"TRUE"` ⇒ true, anything else
/// (including unset) ⇒ false.
pub(crate) fn env_bool(var: &str) -> bool {
    env_bool_from(var, &|k| std::env::var(k).ok())
}

/// Pure core of [`env_bool`]: `lookup` supplies the var's raw value instead of reading
/// process env directly.
pub(crate) fn env_bool_from(var: &str, lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    matches!(
        lookup(var).as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_rtp_mtu_and_mic_jitter_are_the_default_without_a_warning() {
        let lines = crate::test_log::logged(|| {
            for blank in ["", "  "] {
                let mtu = rtp_mtu_from("QUASAR_RTP_MTU", Some(blank));
                assert_eq!(mtu, DEFAULT_RTP_MTU);
                let jitter = mic_jitter_ms_from("QUASAR_MIC_JITTER_MS", Some(blank));
                assert_eq!(jitter, 60);
            }
        });
        assert!(lines.is_empty(), "{lines:?}");
    }

    // ---- ANV Vulkan Video opt-in (#126) ----

    #[test]
    fn anv_debug_adds_the_encode_flag_when_absent() {
        assert_eq!(anv_debug_for(None, true).as_deref(), Some("video-encode"));
        assert_eq!(
            anv_debug_for(Some(""), true).as_deref(),
            Some("video-encode")
        );
    }

    #[test]
    fn anv_debug_merges_rather_than_clobbers_operator_flags() {
        // Someone debugging Mesa with their own flags must not silently lose them.
        assert_eq!(
            anv_debug_for(Some("no-sparse"), true).as_deref(),
            Some("no-sparse,video-encode")
        );
        // Whitespace in a hand-typed list is not a reason to duplicate a flag.
        assert_eq!(anv_debug_for(Some("no-gpl, video-encode"), true), None);
    }

    #[test]
    fn anv_debug_is_a_noop_when_the_image_env_already_agrees() {
        // The image sets ANV_DEBUG=video-encode, so the common case must not log or rewrite.
        assert_eq!(anv_debug_for(Some("video-encode"), true), None);
        assert_eq!(anv_debug_for(Some("video-decode,video-encode"), true), None);
        // ...and disabling on a host that never had the flag is equally silent.
        assert_eq!(anv_debug_for(Some("no-sparse"), false), None);
        assert_eq!(anv_debug_for(None, false), None);
    }

    #[test]
    fn anv_debug_splits_on_every_separator_mesa_accepts() {
        // Mesa's parser splits on comma, space and newline; a hand-set value using
        // spaces must not hide the video flag from the off-switch (or duplicate it on).
        assert_eq!(
            anv_debug_for(Some("no-sparse video-encode"), false).as_deref(),
            Some("no-sparse")
        );
        assert_eq!(anv_debug_for(Some("no-sparse video-encode"), true), None);
        assert_eq!(
            anv_debug_for(Some("no-sparse\nvideo-decode"), false).as_deref(),
            Some("no-sparse")
        );
    }

    #[test]
    fn anv_debug_all_is_detected_so_the_off_switch_can_warn_instead_of_noop() {
        assert!(anv_debug_has_all(Some("all")));
        assert!(anv_debug_has_all(Some("no-sparse,all")));
        assert!(!anv_debug_has_all(Some("video-encode")));
        assert!(!anv_debug_has_all(None));
    }

    #[test]
    fn anv_debug_off_removes_both_video_flags_and_keeps_the_rest() {
        // video-decode is never ADDED, but the knob's promise is that Vulkan Video is off
        // afterwards, so an operator-set decode flag has to go too.
        assert_eq!(
            anv_debug_for(Some("no-sparse,video-encode,video-decode"), false).as_deref(),
            Some("no-sparse")
        );
        // Nothing left means REMOVE the variable, not set it to the empty string.
        assert_eq!(
            anv_debug_for(Some("video-encode"), false).as_deref(),
            Some("")
        );
    }

    #[test]
    fn intel_vulkan_video_knob_defaults_on_and_only_explicit_off_disables() {
        assert!(intel_vulkan_video_enabled(None));
        assert!(intel_vulkan_video_enabled(Some("")));
        assert!(intel_vulkan_video_enabled(Some(" ON ")));
        assert!(!intel_vulkan_video_enabled(Some("0")));
        assert!(!intel_vulkan_video_enabled(Some("False")));
        // A typo must not be how an Intel host loses hardware encode.
        assert!(intel_vulkan_video_enabled(Some("disabled")));
    }

    // ---- Codec parse / resolve ----

    #[test]
    fn codec_parse_accepts_legal_values_case_insensitive() {
        assert_eq!(Codec::parse("h264").unwrap(), Codec::H264);
        assert_eq!(Codec::parse("H264").unwrap(), Codec::H264);
        assert_eq!(Codec::parse("avc").unwrap(), Codec::H264);
        assert_eq!(Codec::parse("h265").unwrap(), Codec::H265);
        assert_eq!(Codec::parse("HEVC").unwrap(), Codec::H265);
        assert_eq!(Codec::parse(" av1 ").unwrap(), Codec::Av1);
    }

    // An unknown string must error, never fall back to h264 (that desyncs
    // sessions.codec from what the agent produces).
    #[test]
    fn codec_parse_rejects_unknown() {
        assert!(Codec::parse("vp9").is_err());
        assert!(Codec::parse("").is_err());
        assert!(Codec::parse("h266").is_err());
    }

    #[test]
    fn codec_as_str_roundtrips() {
        for c in [Codec::H264, Codec::H265, Codec::Av1] {
            assert_eq!(Codec::parse(c.as_str()).unwrap(), c);
        }
    }

    #[test]
    fn assignment_latches_the_app_boot_budget_from_runtime_settings() {
        // A typed or legacy app_boot_timeout_secs reaches the next launch's watchdog.
        let mut settings = settings::RuntimeSettings::baseline_with(&|_| None);
        let launch = |s: &settings::RuntimeSettings| {
            SessionConfig::for_assignment_with(s, stream_with_floor(0), None).app_boot_timeout
        };
        assert_eq!(launch(&settings), Some(std::time::Duration::from_secs(300)));
        settings.apply_json(&serde_json::json!({"app_boot_timeout_secs": 45}));
        let running = launch(&settings);
        assert_eq!(running, Some(std::time::Duration::from_secs(45)));
        settings.apply_json(&serde_json::json!({"app_boot_timeout_secs": 0}));
        assert_eq!(launch(&settings), None, "0 disables the watchdog");
        assert_eq!(
            running,
            Some(std::time::Duration::from_secs(45)),
            "a launched session keeps its copy"
        );
    }

    #[test]
    fn codec_resolve_env_override_and_wire() {
        assert_eq!(
            Codec::resolve_from(None, None).unwrap(),
            Codec::H264,
            "absent ⇒ h264"
        );
        assert_eq!(
            Codec::resolve_from(Some("av1"), None).unwrap(),
            Codec::Av1,
            "wire value used when no override"
        );
        assert!(
            Codec::resolve_from(Some("bogus"), None).is_err(),
            "unknown wire value errors"
        );

        assert_eq!(
            Codec::resolve_from(Some("av1"), Some("h265")).unwrap(),
            Codec::H265,
            "QUASAR_CODEC force override beats the wire value"
        );
        assert_eq!(
            Codec::resolve_from(Some("av1"), Some("")).unwrap(),
            Codec::Av1,
            "empty QUASAR_CODEC is treated as unset (wire wins)"
        );
        assert!(
            Codec::resolve_from(None, Some("junk")).is_err(),
            "a junk QUASAR_CODEC force errors"
        );

        // apply_codec_env_override: same precedence as resolve, but it preserves the
        // assigned codec in `configured_codec`, records `codec_env_override` on a real
        // divergence, and ignores junk instead of erroring.
        let assigned_h264 = || {
            let mut stream = stream_with_floor(0);
            stream.codec = Codec::H264;
            SessionConfig::for_assignment_with(
                &settings::RuntimeSettings::baseline_with(&|_| None),
                stream,
                None,
            )
        };

        let mut cfg = assigned_h264();
        cfg.apply_codec_override_from(None);
        assert_eq!(cfg.stream.codec, Codec::H264);
        assert!(!cfg.codec_env_override, "unset ⇒ no override");

        let mut cfg = assigned_h264();
        cfg.apply_codec_override_from(Some("h264"));
        assert!(
            !cfg.codec_env_override,
            "env == assigned ⇒ no divergence recorded"
        );

        let mut cfg = assigned_h264();
        cfg.apply_codec_override_from(Some("av1"));
        assert_eq!(cfg.stream.codec, Codec::Av1, "force override streams av1");
        assert_eq!(
            cfg.configured_codec,
            Codec::H264,
            "assigned codec preserved for configured.codec in the snapshot"
        );
        assert!(
            cfg.codec_env_override,
            "divergence recorded for the snapshot"
        );

        let mut cfg = assigned_h264();
        cfg.apply_codec_override_from(Some("vp9"));
        assert_eq!(
            cfg.stream.codec,
            Codec::H264,
            "junk QUASAR_CODEC is ignored, not fatal, and does not disturb the assignment"
        );
        assert!(!cfg.codec_env_override);
    }

    #[test]
    fn rtp_mtu_env_parsing() {
        const VAR: &str = "QUASAR_RTP_MTU";
        for (raw, want) in [
            (None, DEFAULT_RTP_MTU),
            (Some(""), DEFAULT_RTP_MTU),
            (Some("1000"), 1000),
            (Some("900"), 900),
            (Some("1436"), 1436),
            (Some("899"), DEFAULT_RTP_MTU),
            (Some("576"), DEFAULT_RTP_MTU),
            (Some("1437"), DEFAULT_RTP_MTU),
            (Some("1400 "), DEFAULT_RTP_MTU),
            (Some("junk"), DEFAULT_RTP_MTU),
        ] {
            assert_eq!(rtp_mtu_from(VAR, raw), want, "{VAR}={raw:?}");
        }
    }

    #[test]
    fn fec_percentage_env_parsing() {
        const VAR: &str = "QUASAR_FEC_PERCENTAGE";

        assert_eq!(fec_percentage_from(VAR, None), 0, "unset ⇒ 0 (disabled)");

        assert_eq!(fec_percentage_from(VAR, Some("20")), 20, "\"20\" ⇒ 20");

        assert_eq!(
            fec_percentage_from(VAR, Some("junk")),
            0,
            "unparseable ⇒ 0 with warn"
        );

        assert_eq!(
            fec_percentage_from(VAR, Some("150")),
            0,
            "out-of-range (>100) ⇒ 0 with warn"
        );

        assert_eq!(
            fec_percentage_from(VAR, Some("-5")),
            0,
            "negative ⇒ 0 with warn (u32 parse fails)"
        );

        assert_eq!(
            fec_percentage_from(VAR, Some("0")),
            0,
            "explicit 0 ⇒ 0 (disabled)"
        );

        assert_eq!(
            fec_percentage_from(VAR, Some("100")),
            100,
            "100 is the max valid value"
        );
    }

    #[test]
    fn mic_jitter_ms_env_parsing() {
        const VAR: &str = "QUASAR_MIC_JITTER_MS";

        assert_eq!(mic_jitter_ms_from(VAR, None), 60, "unset ⇒ 60 ms default");

        assert_eq!(
            mic_jitter_ms_from(VAR, Some("")),
            60,
            "empty ⇒ 60 ms default"
        );

        assert_eq!(mic_jitter_ms_from(VAR, Some("75")), 75, "\"75\" ⇒ 75");

        assert_eq!(mic_jitter_ms_from(VAR, Some("50")), 50, "\"50\" ⇒ 50");

        assert_eq!(
            mic_jitter_ms_from(VAR, Some("500")),
            500,
            "the largest value is kept"
        );
        for over in ["501", "1000", "60000", "4294967295"] {
            assert_eq!(
                mic_jitter_ms_from(VAR, Some(over)),
                MIC_JITTER_MAX_MS,
                "{over} ⇒ clamped"
            );
        }
        assert_eq!(
            mic_jitter_ms_from(VAR, Some("4294967296")),
            60,
            "past u32 does not parse: default"
        );

        assert_eq!(
            mic_jitter_ms_from(VAR, Some("junk")),
            60,
            "unparseable ⇒ default with warn"
        );

        assert_eq!(
            mic_jitter_ms_from(VAR, Some("-5")),
            60,
            "negative ⇒ default with warn (u32 parse fails)"
        );

        assert_eq!(
            mic_jitter_ms_from(VAR, Some("0")),
            60,
            "explicit 0 ⇒ default with warn (a 0 ms jitter buffer defeats its purpose)"
        );

        // Not clamped to the 50-75 ms target: a value outside it is an operator's
        // experiment, not junk.
        assert_eq!(
            mic_jitter_ms_from(VAR, Some("200")),
            200,
            "any positive value is accepted, including outside the suggested range"
        );
    }

    /// A `StreamParams` at a 10 Mbps ceiling with an explicit wire ABR floor (`0` ⇒ unset).
    fn stream_with_floor(wire_floor_kbps: u32) -> StreamParams {
        StreamParams {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 10000,
            h264_profile: PROFILE_CONSTRAINED_BASELINE.to_string(),
            codec: Codec::H264,
            abr_floor_kbps: wire_floor_kbps,
            mic: false,
        }
    }

    /// A baseline `RuntimeSettings` with ABR armed and a known ratio, plus an optional
    /// `QUASAR_ABR_FLOOR_KBPS`-equivalent floor.
    fn abr_settings(env_floor: Option<u32>, ratio: f64) -> settings::RuntimeSettings {
        let mut s = settings::RuntimeSettings::baseline_with(&|_| None);
        s.abr_mode = AbrMode::Protective;
        s.abr_floor_kbps = env_floor;
        s.abr_floor_ratio = ratio;
        s
    }

    // A trimmed-empty QUASAR_ABR_MODE must classify exactly as unset: silent
    // fall-through, no WARN.
    #[test]
    fn abr_mode_empty_env_classifies_as_unset() {
        assert_eq!(AbrMode::classify_env(None), AbrModeEnv::UnsetOrEmpty);
        assert_eq!(AbrMode::classify_env(Some("")), AbrModeEnv::UnsetOrEmpty);
        assert_eq!(AbrMode::classify_env(Some("   ")), AbrModeEnv::UnsetOrEmpty);
    }

    // A recognised value (case-insensitive, whitespace-trimmed) resolves to its mode.
    #[test]
    fn abr_mode_recognised_env_classifies_as_mode() {
        assert_eq!(
            AbrMode::classify_env(Some("smooth")),
            AbrModeEnv::Recognised(AbrMode::Smooth)
        );
        assert_eq!(
            AbrMode::classify_env(Some(" Protective ")),
            AbrModeEnv::Recognised(AbrMode::Protective)
        );
        assert_eq!(
            AbrMode::classify_env(Some("OFF")),
            AbrModeEnv::Recognised(AbrMode::Off)
        );
    }

    // A genuinely bad value still takes the WARN branch (distinct from empty).
    #[test]
    fn abr_mode_bogus_env_classifies_as_unrecognised() {
        assert_eq!(
            AbrMode::classify_env(Some("bogus")),
            AbrModeEnv::Unrecognised
        );
    }

    // The wire profile floor takes precedence over both the env floor and the ratio.
    #[test]
    fn abr_config_uses_explicit_profile_floor_from_wire() {
        let cfg = SessionConfig::for_assignment_with(
            &abr_settings(Some(2500), 0.3),
            stream_with_floor(4000),
            None,
        );
        let abr = cfg.abr_config().expect("ABR armed");
        assert_eq!(abr.floor_kbps, 4000, "wire profile floor must win");
        assert_eq!(abr.ceiling_kbps, 10000, "ceiling stays the nominal bitrate");
    }

    // No wire floor (0) ⇒ the agent-local env floor.
    #[test]
    fn abr_config_falls_back_to_env_floor_when_wire_absent() {
        let cfg = SessionConfig::for_assignment_with(
            &abr_settings(Some(2500), 0.3),
            stream_with_floor(0),
            None,
        );
        let abr = cfg.abr_config().expect("ABR armed");
        assert_eq!(abr.floor_kbps, 2500, "env floor applies when wire is unset");
    }

    // Neither wire nor env floor ⇒ ceiling × ratio.
    #[test]
    fn abr_config_falls_back_to_ratio_when_wire_and_env_absent() {
        let cfg = SessionConfig::for_assignment_with(
            &abr_settings(None, 0.3),
            stream_with_floor(0),
            None,
        );
        let abr = cfg.abr_config().expect("ABR armed");
        assert_eq!(abr.floor_kbps, 3000, "ratio floor = 10000 × 0.3");
    }

    // `ladder_config()` reads only the `ladder` snapshot on `self`, not the process env.

    /// A config whose `abr_mode` is set explicitly and whose `ladder` snapshot is built
    /// from `lookup`, so only the injected `QUASAR_ABR_LADDER*` values gate
    /// `ladder_config()`.
    fn cfg_with_mode_and_ladder(
        mode: AbrMode,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> SessionConfig {
        let mut s = settings::RuntimeSettings::baseline_with(&|_| None);
        s.abr_mode = mode;
        s.ladder = ladder::LadderSettings::from_lookup(lookup);
        SessionConfig::for_assignment_with(&s, stream_with_floor(0), None)
    }

    #[test]
    fn ladder_config_env_gating() {
        // Smooth + all ladder vars unset → Some(default ladder config).
        let lc = cfg_with_mode_and_ladder(AbrMode::Smooth, &crate::test_env::lookup(&[]))
            .ladder_config()
            .expect("Smooth + unset ⇒ Some(default)");
        assert_eq!(lc.max_bias, ladder::LadderConfig::DEFAULT_MAX_BIAS);
        assert!(!lc.fps_enabled, "fps rung defaults OFF");
        assert!(!lc.resolution_enabled, "resolution rung defaults OFF");

        // QUASAR_ABR_LADDER=0 with no other rung armed ⇒ nothing to build → None.
        assert!(
            cfg_with_mode_and_ladder(
                AbrMode::Smooth,
                &crate::test_env::lookup(&[("QUASAR_ABR_LADDER", "0")])
            )
            .ladder_config()
            .is_none(),
            "QUASAR_ABR_LADDER=0 + no rung ⇒ None"
        );
        assert!(cfg_with_mode_and_ladder(
            AbrMode::Smooth,
            &crate::test_env::lookup(&[("QUASAR_ABR_LADDER", "false")])
        )
        .ladder_config()
        .is_none());

        // #502: with a rung armed, the master flag does not disarm it; the config is
        // built and only the speed-bias rung is retired (max_bias == 0).
        let lc = cfg_with_mode_and_ladder(
            AbrMode::Smooth,
            &crate::test_env::lookup(&[
                ("QUASAR_ABR_LADDER", "0"),
                ("QUASAR_ABR_LADDER_RESOLUTION", "1"),
            ]),
        )
        .ladder_config()
        .expect("QUASAR_ABR_LADDER=0 + resolution rung on ⇒ Some");
        assert_eq!(lc.max_bias, 0, "master flag off ⇒ speed-bias rung inert");
        assert!(
            lc.resolution_enabled,
            "resolution rung survives the master flag"
        );

        // Protective never engages the ladder regardless of env → None.
        assert!(
            cfg_with_mode_and_ladder(AbrMode::Protective, &crate::test_env::lookup(&[]))
                .ladder_config()
                .is_none(),
            "Protective ⇒ None"
        );
        // Off never engages the ladder → None.
        assert!(
            cfg_with_mode_and_ladder(AbrMode::Off, &crate::test_env::lookup(&[]))
                .ladder_config()
                .is_none(),
            "Off ⇒ None"
        );

        // fps / resolution env flags map onto the config fields (Smooth, ladder on).
        let lc = cfg_with_mode_and_ladder(
            AbrMode::Smooth,
            &crate::test_env::lookup(&[
                ("QUASAR_ABR_LADDER_FPS", "1"),
                ("QUASAR_ABR_LADDER_RESOLUTION", "true"),
            ]),
        )
        .ladder_config()
        .expect("Smooth + ladder on ⇒ Some");
        assert!(lc.fps_enabled, "QUASAR_ABR_LADDER_FPS=1 ⇒ fps_enabled");
        assert!(
            lc.resolution_enabled,
            "QUASAR_ABR_LADDER_RESOLUTION=true ⇒ resolution_enabled"
        );

        // The Protective/Off short-circuit wins even with fps/resolution flags set.
        assert!(
            cfg_with_mode_and_ladder(
                AbrMode::Protective,
                &crate::test_env::lookup(&[("QUASAR_ABR_LADDER_FPS", "1")])
            )
            .ladder_config()
            .is_none(),
            "mode gate precedes the fps/resolution flags"
        );
    }

    // #1375: an unset resolution rung/order is on/res_first for a WebTransport session,
    // WebRTC keeps the host values, and an operator's explicit setting wins on both.
    #[test]
    fn webtransport_defaults_the_resolution_rung_on_unless_an_operator_set_it() {
        let ladder = |webtransport: bool, env: &[(&str, &str)], push: serde_json::Value| {
            let mut s = settings::RuntimeSettings::baseline_with(&crate::test_env::lookup(env));
            s.abr_mode = AbrMode::Smooth;
            s.apply_json(&push);
            let mut cfg = SessionConfig::for_assignment_with(&s, stream_with_floor(0), None);
            cfg.webtransport = webtransport;
            let lc = cfg
                .ladder_config()
                .expect("smooth + speed-bias rung ⇒ Some");
            (lc.resolution_enabled, lc.order)
        };
        let none = serde_json::json!({});
        assert_eq!(
            ladder(true, &[], none.clone()),
            (true, ladder::LadderOrder::ResFirst),
            "unset + WebTransport"
        );
        assert_eq!(
            ladder(false, &[], none.clone()),
            (false, ladder::LadderOrder::Hybrid),
            "unset + WebRTC"
        );
        assert_eq!(
            ladder(
                true,
                &[],
                serde_json::json!({"abr_ladder_resolution": false, "abr_ladder_order": "hybrid"})
            ),
            (false, ladder::LadderOrder::Hybrid),
            "override off + WebTransport"
        );
        assert_eq!(
            ladder(
                true,
                &[
                    ("QUASAR_ABR_LADDER_RESOLUTION", "0"),
                    ("QUASAR_ABR_LADDER_ORDER", "fps_first")
                ],
                none.clone()
            ),
            (false, ladder::LadderOrder::FpsFirst),
            "env off + WebTransport"
        );
        assert_eq!(
            ladder(
                true,
                &[],
                serde_json::json!({"abr_ladder_order": "fps_first"})
            ),
            (true, ladder::LadderOrder::FpsFirst),
            "only order set + WebTransport: rung default on, the host's order"
        );
        assert_eq!(
            ladder(
                true,
                &[],
                serde_json::json!({"abr_ladder_resolution": true})
            ),
            (true, ladder::LadderOrder::Hybrid),
            "rung set, order unset + WebTransport: the host's order, not res_first"
        );
        assert_eq!(
            ladder(
                true,
                &[],
                serde_json::json!({"abr_ladder_floor_follows_rung": false})
            ),
            (false, ladder::LadderOrder::Hybrid),
            "floor cannot follow the rung + WebTransport: no default"
        );
        assert_eq!(
            ladder(true, &[("QUASAR_ABR_LADDER_RESOLUTION", "")], none),
            (true, ladder::LadderOrder::ResFirst),
            "an empty env var is unset"
        );

        // A protective host warns only about a rung it set, not about the WT default.
        let mut s = settings::RuntimeSettings::baseline_with(&|_| None);
        s.abr_mode = AbrMode::Protective;
        let mut cfg = SessionConfig::for_assignment_with(&s, stream_with_floor(0), None);
        cfg.webtransport = true;
        assert_eq!(cfg.ladder_gate_warning(), None);
    }

    // Ladder settings are snapshotted at assign time: a later config_update cannot
    // retune a running session's ladder.
    #[test]
    fn ladder_config_comes_from_the_settings_snapshot_not_env() {
        let mut settings = settings::RuntimeSettings::baseline_with(&|_| None);
        settings.abr_mode = AbrMode::Smooth;
        settings.ladder.resolution_enabled = true;
        settings.ladder.res.min_height = 1080;
        let cfg = SessionConfig::for_assignment_with(&settings, StreamParams::default(), None);
        let lc = cfg.ladder_config().expect("smooth + ladder on ⇒ Some");
        assert!(lc.resolution_enabled);
        assert_eq!(lc.res.min_height, 1080);
        assert_eq!(cfg.ladder.res.min_height, 1080);
    }

    /// The master flag off with no other rung armed is the only "no ladder at all" case.
    #[test]
    fn ladder_config_is_none_when_no_rung_is_armed() {
        let mut settings = settings::RuntimeSettings::baseline_with(&|_| None);
        settings.abr_mode = AbrMode::Smooth;
        settings.ladder.enabled = false;
        settings.ladder.resolution_enabled = false;
        settings.ladder.fps_enabled = false;
        let cfg = SessionConfig::for_assignment_with(&settings, StreamParams::default(), None);
        assert!(cfg.ladder_config().is_none());
    }

    /// #502: `abr_ladder=false` retires the speed-bias rung only. A host that armed the
    /// resolution (or fps) rung keeps it, whatever the master flag says.
    #[test]
    fn a_rung_survives_the_master_flag_being_off() {
        for (res, fps) in [(true, false), (false, true), (true, true)] {
            let mut settings = settings::RuntimeSettings::baseline_with(&|_| None);
            settings.abr_mode = AbrMode::Smooth;
            settings.ladder.enabled = false;
            settings.ladder.resolution_enabled = res;
            settings.ladder.fps_enabled = fps;
            let cfg = SessionConfig::for_assignment_with(&settings, StreamParams::default(), None);
            let lc = cfg
                .ladder_config()
                .unwrap_or_else(|| panic!("res={res} fps={fps} with abr_ladder=false ⇒ Some"));
            assert_eq!(lc.max_bias, 0, "the speed-bias rung stays retired");
            assert_eq!(lc.resolution_enabled, res);
            assert_eq!(lc.fps_enabled, fps);
        }
    }

    /// The master flag ON passes `max_bias` through untouched. Every field is set
    /// explicitly rather than left to `baseline()`'s env read, so the serialized env
    /// test above cannot perturb it.
    #[test]
    fn the_master_flag_on_is_unchanged() {
        let mut settings = settings::RuntimeSettings::baseline_with(&|_| None);
        settings.abr_mode = AbrMode::Smooth;
        settings.ladder.enabled = true;
        settings.ladder.max_bias = 3;
        settings.ladder.resolution_enabled = false;
        settings.ladder.fps_enabled = false;
        let cfg = SessionConfig::for_assignment_with(&settings, StreamParams::default(), None);
        let lc = cfg.ladder_config().expect("smooth + master on ⇒ Some");
        assert_eq!(lc.max_bias, 3, "the operator's max_bias is passed through");
        assert!(!lc.resolution_enabled);
        assert!(!lc.fps_enabled);
    }

    /// The mode gate must speak, and only when a rung is actually armed.
    #[test]
    fn ladder_gate_warning_covers_the_mode_gate_only() {
        let armed = |mode: AbrMode, res: bool, fps: bool| {
            let mut s = settings::RuntimeSettings::baseline_with(&|_| None);
            s.abr_mode = mode;
            s.ladder.resolution_enabled = res;
            s.ladder.fps_enabled = fps;
            SessionConfig::for_assignment_with(&s, StreamParams::default(), None)
        };
        // Nothing armed, or Smooth: silence.
        assert!(armed(AbrMode::Protective, false, false)
            .ladder_gate_warning()
            .is_none());
        assert!(armed(AbrMode::Smooth, true, true)
            .ladder_gate_warning()
            .is_none());
        // Armed in a mode that cannot run it: one warning naming rung and mode.
        for (mode, res, fps, needle) in [
            (AbrMode::Protective, true, false, "abr_ladder_resolution is"),
            (AbrMode::Off, false, true, "abr_ladder_fps is"),
            (
                AbrMode::Protective,
                true,
                true,
                "abr_ladder_resolution + abr_ladder_fps are",
            ),
        ] {
            let w = armed(mode, res, fps)
                .ladder_gate_warning()
                .expect("armed rung + non-smooth mode ⇒ a warning");
            assert!(w.contains(needle), "{w}");
            assert!(w.contains(mode.as_str()), "{w}");
        }
    }
}

#[cfg(test)]
mod audio_docker_tests;
