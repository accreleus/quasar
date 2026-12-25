use anyhow::Context;
use quasar_node_agent::{agent, config, memstat, session};

use session::SessionConfig;

/// What this invocation should do.
#[derive(Debug)]
enum Mode {
    /// The production role: connect to the control plane (register / capacity / heartbeat).
    Agent,
    /// Dev path: one session behind a direct WebSocket signaling server. `--image` (or
    /// `QUASAR_APP_IMAGE`) launches that container; otherwise `--test-src` streams
    /// videotestsrc.
    Session {
        addr: String,
        use_test_src: bool,
        stun: Option<String>,
        image: Option<String>,
    },
    /// Reach ICE-connected against a running `session` server without a browser.
    SessionAnswerer { url: String },
    /// Synthetic input events into a live compositor; no browser or GPU needed.
    InjectSelfTest,
    /// Create the uinput devices, print their evdev nodes, emit events. Needs /dev/uinput.
    VirtualInputSelfTest,
    /// The input host probe: [`Mode::VirtualInputSelfTest`] under the probe stdout
    /// contract (one final line, exit 0 pass / 1 fail).
    InputProbe,
    /// The media host probe: composite + encode a few frames on one GPU, same stdout
    /// contract. Spawned as a child of the agent (`host_probe::media`).
    MediaProbe(session::probe_media::MediaProbeRequest),
    /// EGL dispatcher self-test. Spawned as a CHILD by the readiness probe
    /// (`nvidia_volume::probe_egl_runtime`) so a segfault in a broken vendor stack cannot
    /// take the agent down.
    EglSelfTest {
        vendor_lib: Option<String>,
        /// `--open-device`: also open a GPU, which is what the application-GPU host
        /// probe asks. Absent keeps the dispatcher-only stdout its other callers parse.
        open_device: bool,
        /// `--render-node <path>`: open that hardware device rather than the first
        /// enumerated one.
        render_node: Option<String>,
        /// `--vulkan`: also bring up a Vulkan device (NVIDIA GPUs only).
        vulkan: bool,
    },
    /// #500: one throwaway-home sweep, then exit. Same knobs, guards and code path as the
    /// daily timer; `make homes-gc` execs it in the running agent container.
    HomesGc { dry_run: bool },
    /// #407: holds or reconciles console mode's virtual terminal for the agent
    /// (`session::console_vt`). Spawned as a child; one answer line on stdout.
    ConsoleVt { args: Vec<String> },
    /// Inside the library-scan helper container (amendment 115): reads `/scan/<n>` and
    /// prints one JSON reply on stdout (`session::library_scan::helper_main`).
    LibraryScanHelper { args: Vec<String> },
    /// Builds the encoder branch through the same code a session uses. A hand-typed
    /// `gst-launch` probe shares no code with production and negotiated `profile=main-444`,
    /// which read as a driver regression.
    ProbeEncoder {
        codec: String,
        width: i32,
        height: i32,
        fps: i32,
        seconds: u64,
        json: bool,
    },
}

impl Mode {
    /// The modes that initialise GStreamer, and so need its environment prepared.
    fn uses_gstreamer(&self) -> bool {
        matches!(
            self,
            Mode::Agent
                | Mode::Session { .. }
                | Mode::SessionAnswerer { .. }
                | Mode::InjectSelfTest
                | Mode::MediaProbe(_)
                | Mode::ProbeEncoder { .. }
        )
    }
}

/// Parse `--size 1920x1080@60`. Any part omitted keeps the default.
fn parse_size(raw: Option<&str>) -> (i32, i32, i32) {
    let (mut w, mut h, mut fps) = (1920, 1080, 60);
    let Some(raw) = raw else { return (w, h, fps) };
    let (dims, rate) = match raw.split_once('@') {
        Some((d, r)) => (d, Some(r)),
        None => (raw, None),
    };
    if let Some((a, b)) = dims.split_once('x') {
        if let (Ok(a), Ok(b)) = (a.parse(), b.parse()) {
            w = a;
            h = b;
        }
    }
    if let Some(Ok(r)) = rate.map(str::parse) {
        fps = r;
    }
    (w, h, fps)
}

/// Refuses an unknown argv instead of falling through to agent mode: a probe container
/// runs the agent's own image with a subcommand, and an image that does not know it would
/// otherwise boot a second agent on the host (spec #252 "Host probes").
fn parse_args() -> Mode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_mode(&args) {
        Ok(mode) => mode,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
}

fn parse_mode(args: &[String]) -> Result<Mode, String> {
    let mode = match args.first().map(String::as_str) {
        Some("session") => {
            let addr = arg_value(args, "--addr").unwrap_or_else(|| "0.0.0.0:8443".to_string());
            let stun = arg_value(args, "--stun");
            let use_test_src = args.iter().any(|a| a == "--test-src");
            let image = arg_value(args, "--image");
            Mode::Session {
                addr,
                use_test_src,
                stun,
                image,
            }
        }
        Some("session-answerer") => {
            let url = args
                .get(1)
                .filter(|s| !s.starts_with("--"))
                .cloned()
                .unwrap_or_else(|| "ws://127.0.0.1:8443".to_string());
            Mode::SessionAnswerer { url }
        }
        Some(quasar_node_agent::nvidia_volume::EGL_SELFTEST_ARG) => Mode::EglSelfTest {
            vendor_lib: args.get(1).filter(|s| !s.starts_with("--")).cloned(),
            open_device: args.iter().any(|a| a == "--open-device"),
            render_node: arg_value(args, "--render-node"),
            vulkan: args.iter().any(|a| a == "--vulkan"),
        },
        Some("homes-gc") => Mode::HomesGc {
            dry_run: args.iter().any(|a| a == "--dry-run"),
        },
        Some("probe-encoder") => {
            let (width, height, fps) = parse_size(arg_value(args, "--size").as_deref());
            Mode::ProbeEncoder {
                codec: arg_value(args, "--codec").unwrap_or_else(|| "h264".to_string()),
                width,
                height,
                fps,
                seconds: arg_value(args, "--seconds")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(2),
                json: args.iter().any(|a| a == "--json"),
            }
        }
        Some(session::console_vt::HELPER_ARG) => Mode::ConsoleVt {
            args: args[1..].to_vec(),
        },
        Some(session::library_scan::HELPER_ARG) => Mode::LibraryScanHelper {
            args: args[1..].to_vec(),
        },
        Some("inject-selftest") => Mode::InjectSelfTest,
        Some("vinput-selftest") => Mode::VirtualInputSelfTest,
        Some("input-probe") => Mode::InputProbe,
        Some("media-probe") => {
            let d = session::probe_media::MediaProbeRequest::default();
            let (width, height, fps) = match arg_value(args, "--size") {
                Some(raw) => parse_size(Some(&raw)),
                None => (d.width, d.height, d.fps),
            };
            Mode::MediaProbe(session::probe_media::MediaProbeRequest {
                gpu: arg_value(args, "--gpu")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(d.gpu),
                codec: arg_value(args, "--codec").unwrap_or(d.codec),
                width,
                height,
                fps,
                frames: arg_value(args, "--frames")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(d.frames),
                budget: arg_value(args, "--budget-secs")
                    .and_then(|s| s.parse().ok())
                    .map(std::time::Duration::from_secs)
                    .unwrap_or(d.budget),
            })
        }
        None => Mode::Agent,
        Some(other) => return Err(format!("unknown subcommand: {other}")),
    };
    Ok(mode)
}

/// Fetch the value following `flag` (e.g. `--addr 0.0.0.0:8443`).
fn arg_value(args: &[String], flag: &str) -> Option<String> {
    let pos = args.iter().position(|a| a == flag)?;
    args.get(pos + 1).filter(|s| !s.starts_with("--")).cloned()
}

fn main() {
    let mode = parse_args();
    // Must run before the subscriber and any other setup: its stdout contract is
    // `KEY=value` lines only, and it must observe the loader in a virgin process.
    if let Mode::EglSelfTest {
        vendor_lib,
        open_device,
        render_node,
        vulkan,
    } = &mode
    {
        std::process::exit(quasar_node_agent::nvidia_volume::egl_selftest_main(
            vendor_lib.as_deref(),
            *open_device,
            render_node.as_deref(),
            *vulkan,
        ));
    }

    // Logs go to stderr: stdout belongs to machine-readable subcommands
    // (`probe-encoder --json`). Format knob: QUASAR_LOG_FORMAT.
    quasar_node_agent::logging::init_subscriber();
    prepare_environment(&mode);
    quasar_node_agent::crash_report::install(std::env::args().nth(1).as_deref().unwrap_or("agent"));

    // Built by hand, not `#[tokio::main]`, so everything above runs while this is the
    // only thread.
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(run(mode));
}

/// The writes this process makes to its own environment, made before the runtime's
/// threads exist (`session::prepare_gst_env` says why). One write is not here and does
/// not follow the rule: `nvidia_volume::apply_process_env` needs the adopted driver
/// volume, so it runs at agent start on a blocking-pool thread, after the workers exist.
fn prepare_environment(mode: &Mode) {
    // Belt-and-braces for launches that bypass the Dockerfile.vulkan entrypoint (dev
    // stacks, `scripts/dev/dev.sh run`, a bare `cargo run`): that entrypoint already
    // unsets these before exec, for the same reason (#94 — libva treats a present-but-
    // empty LIBVA_TRACE as tracing-on and writes a file per encode thread into cwd).
    unset_empty_presence_vars(&[
        "LIBVA_TRACE",
        "MESA_LOADER_DRIVER_OVERRIDE",
        "LIBGL_ALWAYS_SOFTWARE",
    ]);
    // `--image` is sugar for QUASAR_APP_IMAGE, which `SessionConfig::from_env` reads.
    if let Mode::Session {
        image: Some(image), ..
    } = mode
    {
        std::env::set_var("QUASAR_APP_IMAGE", image);
    }
    if mode.uses_gstreamer() {
        session::prepare_gst_env();
    }
}

async fn run(mode: Mode) {
    install_sigusr1_fallback();

    match mode {
        Mode::Agent => {
            install_shutdown_handler();
            spawn_agent().await
        }
        Mode::Session {
            addr,
            use_test_src,
            stun,
            image: _,
        } => run_session(addr, use_test_src, stun).await,
        Mode::SessionAnswerer { url } => run_session_answerer(url).await,
        Mode::HomesGc { dry_run } => run_homes_gc(dry_run),
        Mode::ConsoleVt { args } => std::process::exit(session::console_vt::helper_main(&args)),
        Mode::LibraryScanHelper { args } => {
            std::process::exit(session::library_scan::helper_main(&args))
        }
        Mode::ProbeEncoder {
            codec,
            width,
            height,
            fps,
            seconds,
            json,
        } => run_probe_encoder(&codec, width, height, fps, seconds, json),
        Mode::InjectSelfTest => run_inject_selftest(),
        Mode::VirtualInputSelfTest => run_vinput_selftest(),
        Mode::InputProbe => run_input_probe(),
        Mode::MediaProbe(request) => run_media_probe(request),
        // Handled above, before the subscriber is installed.
        Mode::EglSelfTest { .. } => unreachable!(),
    }
}

/// Some libraries treat a var's mere PRESENCE as "enabled", even empty (libva's
/// `LIBVA_TRACE` — #94: compose always passes it through, so an operator who never set it
/// gets a present-but-empty value, and libva starts tracing every VA thread to disk using
/// it as a file prefix). Unset any of `vars` found set-but-empty; a var that is absent or
/// non-empty is untouched.
fn unset_empty_presence_vars(vars: &[&str]) {
    unset_empty_presence_vars_with(
        vars,
        |name| std::env::var(name).ok(),
        |name| std::env::remove_var(name),
    );
}

/// Pure core of [`unset_empty_presence_vars`], parameterized on `get`/`unset` so it is
/// testable without touching the real process environment.
fn unset_empty_presence_vars_with(
    vars: &[&str],
    get: impl Fn(&str) -> Option<String>,
    mut unset: impl FnMut(&str),
) {
    for &name in vars {
        if get(name).is_some_and(|v| v.is_empty()) {
            unset(name);
            tracing::info!(
                token = "env-empty-presence-var-unset",
                "{name} was set but empty — unsetting (presence alone enables behavior in \
                 the underlying library)"
            );
        }
    }
}

/// SIGUSR1 must never be fatal (#429). The soak harness signals USR1 for the leaks tracer's
/// checkpoint dump, but the tracer installs its handler only when it loads; with no handler
/// the default disposition terminates the process, indistinguishable from a crash. Install
/// this before `gst::init()` so the tracer's raw `signal()` replaces ours when it does load.
fn install_sigusr1_fallback() {
    use tokio::signal::unix::{signal, SignalKind};
    match signal(SignalKind::user_defined1()) {
        Ok(mut sig) => {
            tokio::spawn(async move {
                while sig.recv().await.is_some() {
                    tracing::info!(
                        "SIGUSR1 received — no GStreamer leaks-tracer handler is active, ignoring \
                         (a leaks checkpoint was requested but the tracer did not load)"
                    );
                }
            });
        }
        Err(e) => tracing::warn!(
            token = "sigusr1-handler-install-failed",
            "could not install SIGUSR1 fallback handler: {e}"
        ),
    }
}

/// #407: SIGTERM (an engine stop, the recovery actor replacing this agent) and SIGINT exit
/// only once a console session's VT is back. The helper holding it cannot outlive this
/// process: it dies with the container. Bounded well inside an engine's default stop grace
/// (10 s); without a console session the exit is immediate, as it was.
fn install_shutdown_handler() {
    use tokio::signal::unix::{signal, SignalKind};
    const SESSION_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
    const RELEASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    for (kind, name, code) in [
        (SignalKind::terminate(), "SIGTERM", 143),
        (SignalKind::interrupt(), "SIGINT", 130),
    ] {
        match signal(kind) {
            Ok(mut sig) => {
                tokio::spawn(async move {
                    if sig.recv().await.is_some() {
                        tracing::info!(token = "agent-shutdown-signal", "{name} received, exiting");
                        let _ = tokio::task::spawn_blocking(|| {
                            session::console_vt::release_for_shutdown(SESSION_WAIT, RELEASE_TIMEOUT)
                        })
                        .await;
                        std::process::exit(code);
                    }
                });
            }
            Err(e) => tracing::warn!(
                token = "shutdown-handler-install-failed",
                "could not install the {name} handler: {e}; a console session's terminal \
                 is then left for the next start to restore"
            ),
        }
    }
}

/// Fail-fast on env combinations compose silently gets wrong, rather than letting sessions
/// fail at runtime.
fn check_env_sanity() {
    let encoder = std::env::var("QUASAR_ENCODER").unwrap_or_default();
    let is_va = encoder.eq_ignore_ascii_case("va") || encoder.eq_ignore_ascii_case("vaapi");

    if is_va {
        let mesa_override = std::env::var("MESA_LOADER_DRIVER_OVERRIDE").unwrap_or_default();
        if mesa_override.contains("softpipe") {
            // softpipe forces a software Mesa path with no VA encode entrypoint, hiding
            // the VA encoder even with /dev/dri present.
            tracing::error!(
                token = "boot-va-mesa-override-conflict",
                "QUASAR_ENCODER=va conflicts with MESA_LOADER_DRIVER_OVERRIDE={} — \
                 softpipe hides the VA encoder. Unset MESA_LOADER_DRIVER_OVERRIDE \
                 (and LIBGL_ALWAYS_SOFTWARE) in deploy/.env, then restart.",
                mesa_override
            );
            std::process::exit(1);
        }
        if !std::path::Path::new("/dev/dri").exists() {
            tracing::error!(
                token = "boot-va-no-dri",
                "QUASAR_ENCODER=va requires /dev/dri but the device is not present. \
                 Either mount /dev/dri in docker-compose.yml (uncomment the devices: \
                 entry) or switch to QUASAR_ENCODER=openh264 for software encode."
            );
            std::process::exit(1);
        }
    }
}

/// #532: the control loop must run as a SPAWNED task, never as the runtime's `block_on` future.
/// Tokio emits `runtime.spawn` spans only for spawned tasks, so on the main future the
/// busiest future in the process is absent from tokio-console, not merely slow. Panic
/// behaviour is unchanged: a panic still aborts, re-raised from the `JoinError`.
async fn spawn_agent() {
    join_agent(tokio::spawn(run_agent())).await
}

/// Split out so the spawn contract is testable without the real agent, which never returns.
async fn join_agent(handle: tokio::task::JoinHandle<()>) {
    match handle.await {
        Ok(()) => {}
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => {
            tracing::error!(
                token = "agent-task-cancelled",
                "agent control task did not complete: {e}"
            );
            std::process::exit(1);
        }
    }
}

async fn run_agent() {
    check_env_sanity();

    let cfg = match config::Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config error: {e}");
            std::process::exit(1);
        }
    };

    tracing::info!(
        "quasar node-agent {} starting (node_name={}, source_commit={}, built_at={})",
        quasar_node_agent::buildinfo::version(),
        cfg.node_name,
        quasar_node_agent::buildinfo::source_commit().unwrap_or("unknown"),
        quasar_node_agent::buildinfo::built_at().unwrap_or("unknown"),
    );
    // #419: records the allocator A/B arm plus baseline RSS, so a soak artifact is
    // self-describing.
    memstat::log_startup();
    label_runtime_dir();
    quasar_node_agent::session::launch_helper::install();
    quasar_node_agent::compat_tools::init();

    agent::run(cfg).await;
}

/// Give the runtime directory the container SELinux type, so the sessions and sidecars
/// that share it may write there (see `runtime_dir_label`). Never fatal.
fn label_runtime_dir() {
    use quasar_node_agent::runtime_dir_label::{ensure, Outcome};
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/quasar-agent".into());
    match ensure(std::path::Path::new(&dir)) {
        Ok(Outcome::Relabelled { from, to }) => tracing::info!(
            token = "runtime-dir-relabelled",
            "{dir}: SELinux label {from} -> {to}, so sessions and sidecars may use it"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(
            token = "runtime-dir-relabel-failed",
            "{dir}: could not give it the container SELinux type ({e}); on an SELinux host \
             the audio sidecar may then fail to start"
        ),
    }
}

async fn run_session(addr: String, use_test_src: bool, stun: Option<String>) {
    let cfg = SessionConfig::from_env(use_test_src, stun);
    if let Err(e) = session::init_gstreamer(&cfg) {
        eprintln!("gstreamer init failed: {e:#}");
        std::process::exit(1);
    }
    tracing::info!(
        "quasar node-agent {} — P1-5 session (direct signaling)",
        quasar_node_agent::buildinfo::version()
    );
    if let Err(e) = session::server::serve_direct(&addr, cfg).await {
        tracing::error!(
            token = "session-server-exited",
            "session server exited: {e:#}"
        );
        std::process::exit(1);
    }
}

async fn run_session_answerer(url: String) {
    let cfg = SessionConfig::from_env(false, None);
    if let Err(e) = session::init_gstreamer(&cfg) {
        eprintln!("gstreamer init failed: {e:#}");
        std::process::exit(1);
    }
    tracing::info!("quasar node-agent — loopback answerer");
    if let Err(e) = session::server::run_answerer(&url).await {
        tracing::error!(token = "answerer-exited", "answerer exited: {e:#}");
        std::process::exit(1);
    }
}

/// `quasar-node-agent homes-gc [--dry-run]`. Non-zero exit means the sweep could not run at
/// all, so the DX verb can tell that apart from "ran, deleted nothing".
fn run_homes_gc(dry_run: bool) {
    match session::homes_gc::run_once(dry_run) {
        Some(rep) => {
            tracing::info!(
                "homes-gc: done — deleted {} home(s), {:.1} MiB",
                rep.deleted,
                rep.bytes as f64 / (1024.0 * 1024.0)
            );
        }
        None => {
            tracing::error!(
                token = "homes-gc-not-configured",
                "homes-gc: nothing to do — QUASAR_HOME_ROOT is unset (no local-driver \
                 homes on this host) or QUASAR_HOMES_GC is off"
            );
            std::process::exit(1);
        }
    }
}

/// `quasar-node-agent probe-encoder --codec h264|h265|av1 [--size WxH@FPS] [--seconds N]
/// [--json]`. Exits non-zero when the encoder branch did not negotiate, so a harness can
/// gate on it.
fn run_probe_encoder(codec: &str, width: i32, height: i32, fps: i32, seconds: u64, json: bool) {
    let codec = match session::Codec::parse(codec) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e:#}");
            std::process::exit(2);
        }
    };
    // Must init GStreamer exactly as a session does (GST_REGISTRY for VA included), or the
    // probe answers a different question than the one the host will face.
    let cfg = SessionConfig::from_env(true, None);
    if let Err(e) = session::init_gstreamer(&cfg) {
        eprintln!("gstreamer init failed: {e:#}");
        std::process::exit(1);
    }
    let report = session::probe_encoder::run(codec, width, height, fps, seconds);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
        );
    } else {
        println!("codec               = {}", report.codec);
        println!("configured_encoder  = {}", report.configured_encoder);
        println!("effective_encoder   = {}", report.effective_encoder);
        println!(
            "encoder_factory     = {}",
            report.encoder_factory.as_deref().unwrap_or("-")
        );
        println!(
            "profile             = {}",
            report.profile.as_deref().unwrap_or("-")
        );
        println!(
            "level               = {}",
            report.level.as_deref().unwrap_or("-")
        );
        println!(
            "negotiated_sink_caps= {}",
            report.negotiated_sink_caps.as_deref().unwrap_or("-")
        );
        println!(
            "negotiated_src_caps = {}",
            report.negotiated_src_caps.as_deref().unwrap_or("-")
        );
        println!("ok                  = {}", report.ok);
        if let Some(err) = &report.error {
            println!("error               = {err}");
        }
    }
    if !report.ok {
        std::process::exit(1);
    }
}

fn run_inject_selftest() {
    let cfg = SessionConfig::from_env(false, None);
    if let Err(e) = session::init_gstreamer(&cfg) {
        eprintln!("gstreamer init failed: {e:#}");
        std::process::exit(1);
    }
    tracing::info!("quasar node-agent — input inject self-test");
    if let Err(e) = session::input::run_inject_selftest() {
        tracing::error!(
            token = "inject-selftest-failed",
            "inject self-test failed: {e:#}"
        );
        std::process::exit(1);
    }
}

/// Runs `write` only if `grab` succeeded; on a grab failure `write` is never
/// called and the grab error is returned instead. The seam that makes "grab
/// failed ⇒ nothing written" unit-testable without a real uinput/evdev node —
/// see `tests::grab_failure_skips_the_write` below.
fn write_if_grabbed<T>(
    grab: anyhow::Result<T>,
    write: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    // The grab must outlive the write: dropping it releases EVIOCGRAB.
    let _grab = grab.context("exclusive grab")?;
    write()
}

/// Proves the uinput path end-to-end (device creation, fake-udev node, event write) with no
/// compositor, GPU or browser. Needs `/dev/uinput`.
///
/// The devices must be dropped (destroyed) before the caller exits, so no `exit` inside:
/// each failure returns its one-line reason instead. Shared with `input-probe`.
///
/// Each write is gated on an exclusive `EVIOCGRAB` of that device's own node
/// (`session::virtual_input::ExclusiveGrab`), taken and dropped around the
/// write: nothing else holds these nodes at agent start, so an ungrabbed write
/// here also reaches the host's VT console (keyboard) or any other reader.
fn exercise_virtual_input() -> Result<(), String> {
    use session::virtual_input::ExclusiveGrab;

    let devices = session::virtual_input::VirtualDevices::create("selftest")
        .map_err(|e| format!("virtual device creation failed: {e:#}"))?;
    tracing::info!(
        "created: keyboard={}, mouse={}, gamepad={}",
        devices.keyboard_path.display(),
        devices.mouse_path.display(),
        devices.pads[0].path.display()
    );

    let step = |name: &str, result: anyhow::Result<()>| -> Result<(), String> {
        match result {
            Ok(()) => {
                tracing::info!("  ✅ {name}");
                Ok(())
            }
            Err(e) => Err(format!("{name} failed: {e:#}")),
        }
    };
    step(
        "key A down+up",
        write_if_grabbed(ExclusiveGrab::take(&devices.keyboard_path), || {
            devices.key(30, true).and_then(|_| devices.key(30, false))
        }),
    )?;
    step(
        "mouse move + left click",
        write_if_grabbed(ExclusiveGrab::take(&devices.mouse_path), || {
            devices
                .mouse_move_rel(10.0, -5.0)
                .and_then(|_| devices.mouse_button(0x110, true))
                .and_then(|_| devices.mouse_button(0x110, false))
        }),
    )?;
    step(
        "scroll",
        write_if_grabbed(ExclusiveGrab::take(&devices.mouse_path), || {
            devices.scroll(0.0, 120.0)
        }),
    )?;
    step(
        "gamepad A + left stick",
        write_if_grabbed(ExclusiveGrab::take(&devices.pads[0].path), || {
            devices.gamepad(0, &[1.0], &[0.5, -0.5])
        }),
    )?;
    Ok(())
}

fn run_vinput_selftest() {
    tracing::info!("quasar node-agent — virtual input self-test");
    if let Err(e) = exercise_virtual_input() {
        tracing::error!(token = "vinput-selftest-failed", "{e}");
        std::process::exit(1);
    }
    tracing::info!("✅ virtual input self-test PASS");
}

/// `quasar-node-agent input-probe` — the input host probe. Stdout is exactly one line
/// (the probe contract, `host_probe::outcome`); everything else goes to the log.
fn run_input_probe() {
    tracing::info!("quasar node-agent — input host probe");
    match exercise_virtual_input() {
        Ok(()) => println!("created keyboard, mouse and gamepad devices and wrote events"),
        Err(e) => {
            println!("{e}");
            std::process::exit(1);
        }
    }
}

/// `quasar-node-agent media-probe [--gpu N] [--codec h264|h265|av1|pyrowave] [--size WxH@FPS]
/// [--frames N] [--budget-secs N]`. The GPU binding and encoder selection arrive as env
/// from the parent (`host_probe::media`). One result line, preceded by a remediation line
/// on a pixel mismatch; exit 0 pass, 1 fail, 2 usage, 3 indeterminate, 4 unsupported (a
/// codec probe whose encoder cannot open on this device, #311).
fn run_media_probe(request: session::probe_media::MediaProbeRequest) {
    tracing::info!("quasar node-agent — media host probe");
    let verdict = session::probe_media::run(&request);
    if let Some(remediation) = verdict.remediation() {
        println!(
            "{}{remediation}",
            quasar_node_agent::host_probe::child::REMEDIATION_PREFIX
        );
    }
    println!("{}", verdict.line());
    std::process::exit(verdict.exit_code());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    /// `write_if_grabbed` is the seam behind the vinput self-test's fail-closed
    /// rule: a grab failure must never be followed by a write. Exercised with a
    /// plain `()` grab so it needs no real uinput/evdev node.
    #[test]
    fn grab_failure_skips_the_write() {
        let wrote = Arc::new(AtomicBool::new(false));
        let w = wrote.clone();
        let result = write_if_grabbed(Err::<(), _>(anyhow::anyhow!("no such device")), move || {
            w.store(true, Ordering::SeqCst);
            Ok(())
        });
        assert!(result.is_err());
        assert!(
            !wrote.load(Ordering::SeqCst),
            "write ran after a failed grab"
        );
    }

    #[test]
    fn grab_success_runs_the_write() {
        let wrote = Arc::new(AtomicBool::new(false));
        let w = wrote.clone();
        let result = write_if_grabbed(Ok::<_, anyhow::Error>(()), move || {
            w.store(true, Ordering::SeqCst);
            Ok(())
        });
        assert!(result.is_ok());
        assert!(
            wrote.load(Ordering::SeqCst),
            "write did not run after a successful grab"
        );
    }

    /// The grab is still held while the write runs, and released after it (a grab
    /// dropped before the write let the self-test's key reach the host console).
    #[test]
    fn the_grab_is_held_for_the_whole_write() {
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let held = Arc::new(AtomicBool::new(true));
        let seen_during_write = Arc::new(AtomicBool::new(false));
        let (h, s) = (held.clone(), seen_during_write.clone());
        write_if_grabbed(Ok::<_, anyhow::Error>(Guard(held.clone())), move || {
            s.store(h.load(Ordering::SeqCst), Ordering::SeqCst);
            Ok(())
        })
        .unwrap();
        assert!(
            seen_during_write.load(Ordering::SeqCst),
            "grab released before the write"
        );
        assert!(
            !held.load(Ordering::SeqCst),
            "grab not released after the write"
        );
    }

    /// The write's own failure still propagates once the grab succeeded — the
    /// gate only blocks the failed-grab case, not the write's own errors.
    #[test]
    fn write_failure_still_propagates_after_a_successful_grab() {
        let result = write_if_grabbed(Ok::<_, anyhow::Error>(()), || {
            Err(anyhow::anyhow!("write failed"))
        });
        assert!(result.is_err());
    }

    /// The production role: no arguments at all.
    #[test]
    fn no_arguments_is_agent_mode() {
        assert!(matches!(parse_mode(&[]), Ok(Mode::Agent)));
    }

    /// Falling through to agent mode on an unrecognised argv would boot a second agent
    /// inside a probe container (spec #252).
    #[test]
    fn an_unknown_first_argument_is_never_agent_mode() {
        for args in [
            vec!["media-probe-from-the-future"],
            vec!["--gpu", "0"],
            vec![""],
            vec!["session-answerer-typo"],
            vec!["Agent"],
        ] {
            let e = parse_mode(&argv(&args)).expect_err(&format!("{args:?} must be refused"));
            assert!(e.starts_with("unknown subcommand: "), "{args:?}: {e}");
        }
    }

    #[test]
    fn every_known_subcommand_still_parses() {
        // The mode's Debug name, so one list covers "parses" and "parses as itself".
        for (arg, expected) in [
            ("session", "Session"),
            ("session-answerer", "SessionAnswerer"),
            (
                quasar_node_agent::nvidia_volume::EGL_SELFTEST_ARG,
                "EglSelfTest",
            ),
            ("homes-gc", "HomesGc"),
            ("console-vt", "ConsoleVt"),
            ("library-scan-helper", "LibraryScanHelper"),
            ("probe-encoder", "ProbeEncoder"),
            ("inject-selftest", "InjectSelfTest"),
            ("vinput-selftest", "VirtualInputSelfTest"),
            ("input-probe", "InputProbe"),
            ("media-probe", "MediaProbe"),
        ] {
            let mode = parse_mode(&argv(&[arg])).unwrap_or_else(|e| panic!("{arg}: {e}"));
            assert!(
                format!("{mode:?}").starts_with(expected),
                "{arg} parsed as {mode:?}"
            );
        }
    }

    /// The readiness and launch-gate callers pass no flag and must keep the dispatcher
    /// stdout contract; only the application-GPU probe asks for a device.
    #[test]
    fn egl_selftest_opens_a_device_only_when_asked() {
        let egl = quasar_node_agent::nvidia_volume::EGL_SELFTEST_ARG;
        let vendor = "/vendor/libEGL_nvidia.so.0";
        for (args, expected) in [
            (vec![egl], (None, false)),
            (vec![egl, vendor], (Some(vendor), false)),
            (vec![egl, "--open-device"], (None, true)),
            (vec![egl, vendor, "--open-device"], (Some(vendor), true)),
        ] {
            let Ok(Mode::EglSelfTest {
                vendor_lib,
                open_device,
                ..
            }) = parse_mode(&argv(&args))
            else {
                panic!("{args:?} did not parse as the EGL self-test");
            };
            assert_eq!((vendor_lib.as_deref(), open_device), expected, "{args:?}");
        }
    }

    /// The application-GPU probe pins the exact GPU it was placed on.
    #[test]
    fn egl_selftest_render_node_is_optional_and_travels_with_open_device() {
        let egl = quasar_node_agent::nvidia_volume::EGL_SELFTEST_ARG;
        let Ok(Mode::EglSelfTest {
            open_device,
            render_node,
            ..
        }) = parse_mode(&argv(&[
            egl,
            "--open-device",
            "--render-node",
            "/dev/dri/renderD129",
        ]))
        else {
            panic!("did not parse as the EGL self-test");
        };
        assert!(open_device);
        assert_eq!(render_node.as_deref(), Some("/dev/dri/renderD129"));

        let Ok(Mode::EglSelfTest { render_node, .. }) = parse_mode(&argv(&[egl])) else {
            panic!("did not parse as the EGL self-test");
        };
        assert_eq!(render_node, None);
    }

    #[test]
    fn egl_selftest_vulkan_step_is_opt_in() {
        let egl = quasar_node_agent::nvidia_volume::EGL_SELFTEST_ARG;
        for (args, expected) in [
            (vec![egl, "--open-device"], false),
            (vec![egl, "--open-device", "--vulkan"], true),
        ] {
            let Ok(Mode::EglSelfTest { vulkan, .. }) = parse_mode(&argv(&args)) else {
                panic!("{args:?} did not parse as the EGL self-test");
            };
            assert_eq!(vulkan, expected, "{args:?}");
        }
    }

    #[test]
    fn media_probe_flags_override_the_defaults_and_absent_ones_do_not() {
        let Ok(Mode::MediaProbe(req)) = parse_mode(&argv(&[
            "media-probe",
            "--gpu",
            "1",
            "--size",
            "640x360@30",
            "--frames",
            "5",
            "--budget-secs",
            "7",
        ])) else {
            panic!("media-probe did not parse");
        };
        assert_eq!((req.gpu, req.width, req.height, req.fps), (1, 640, 360, 30));
        assert_eq!(req.frames, 5);
        assert_eq!(req.budget, std::time::Duration::from_secs(7));
        assert_eq!(req.codec, "h264");

        let Ok(Mode::MediaProbe(bare)) = parse_mode(&argv(&["media-probe"])) else {
            panic!("bare media-probe did not parse");
        };
        assert_eq!(bare, session::probe_media::MediaProbeRequest::default());
    }

    /// #94 regression: a set-but-empty var is removed.
    #[test]
    fn unset_empty_presence_vars_removes_an_empty_var() {
        let env: HashMap<&str, &str> = [("LIBVA_TRACE", "")].into_iter().collect();
        let mut removed = Vec::new();
        unset_empty_presence_vars_with(
            &["LIBVA_TRACE"],
            |name| env.get(name).map(|v| v.to_string()),
            |name| removed.push(name.to_string()),
        );
        assert_eq!(removed, vec!["LIBVA_TRACE"]);
    }

    /// A non-empty value is a deliberate operator choice (e.g. a bounded trace path) —
    /// must survive untouched.
    #[test]
    fn unset_empty_presence_vars_keeps_a_non_empty_var() {
        let env: HashMap<&str, &str> = [("LIBVA_TRACE", "/tmp/trace/x")].into_iter().collect();
        let mut removed = Vec::new();
        unset_empty_presence_vars_with(
            &["LIBVA_TRACE"],
            |name| env.get(name).map(|v| v.to_string()),
            |name| removed.push(name.to_string()),
        );
        assert!(removed.is_empty());
    }

    /// A var that was never set is left alone — no spurious "unset" call.
    #[test]
    fn unset_empty_presence_vars_ignores_an_absent_var() {
        let env: HashMap<&str, &str> = HashMap::new();
        let mut removed = Vec::new();
        unset_empty_presence_vars_with(
            &["LIBVA_TRACE"],
            |name| env.get(name).map(|v| v.to_string()),
            |name| removed.push(name.to_string()),
        );
        assert!(removed.is_empty());
    }

    /// Fails to COMPILE the day `agent::run`'s future stops being `Send + 'static` — the
    /// day the spawn would silently have to be reverted. The future is never polled.
    #[test]
    fn the_agent_control_loop_is_spawnable() {
        fn assert_spawnable<F: std::future::Future<Output = ()> + Send + 'static>(_f: F) {}
        assert_spawnable(run_agent());
    }

    /// Spawning must not change when `main` returns: the process lives exactly as long as
    /// the agent does.
    #[tokio::test]
    async fn join_agent_awaits_the_spawned_task_to_completion() {
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        join_agent(tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            flag.store(true, Ordering::SeqCst);
        }))
        .await;
        assert!(
            done.load(Ordering::SeqCst),
            "join_agent returned before the spawned task finished"
        );
    }

    /// A panic in the control loop must still abort, not become a shrugged-off `JoinError`.
    #[tokio::test]
    #[should_panic(expected = "agent exploded")]
    async fn join_agent_repropagates_a_panic() {
        join_agent(tokio::spawn(async { panic!("agent exploded") })).await;
    }
}
