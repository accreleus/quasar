//! The agent's control loop: the control-plane WebSocket (register, capacity,
//! heartbeat, signaling relay) and [`SessionManager`], which owns every session's
//! handles. All session state lives in the single `connect_and_run` task — no locks;
//! runner threads only emit `SessionEvent`s into a channel this loop drains.
//!
//! This loop is outside the per-session tracing span (see `.claude/rules/agent-logging.md`),
//! so lines here carry an explicit `session_id` field.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::sleep;
use tokio_tungstenite::{connect_async_tls_with_config, tungstenite, tungstenite::Message};
use tracing::{debug, error, info, warn};

use crate::capacity;
use crate::config::Config;
use crate::health::HealthState;
use crate::host_probe;
use crate::host_probe::outcome::{ProbeOutcome, FALLBACK_CHECK_PREFIX};
use crate::images::ImageManager;
use crate::messages::{
    AgentMsg, AppSpec, Auth, CodecThroughput, ControlMsg, LaunchProgress, SessionKind, StreamSpec,
    VideoTopology,
};
use crate::release::ReleaseManager;
use crate::session::capture::{self, CaptureRequest, CaptureSlot};
use crate::session::console_hotplug::ConsoleHotplugWatcher;
use crate::session::container::{ContainerRuntime, ContainerSpec};
use crate::session::gc::{self, LiveRefs};
use crate::session::library_scan::{HelperMountReader, LibraryScanClient};
use crate::session::metrics::SessionMetrics;
use crate::session::mount_policy::MountPolicy;
use crate::session::runner::{
    run_blocking, validate_display_update, AdoptDecision, AdoptRequest, DiagnosticEventTx,
    DisplayUpdateRequest, RelaySignal, RestreamFailure, SessionEvent, SwapRequest, WtAdopt,
};
use crate::session::signaling::SignalMsg;
use crate::session::vulkan_fault::{self, GpuGlobalFaultDetector};
use crate::session::{Codec, EncoderChoice, SessionConfig, StreamParams};
use crate::vram::{VramCache, VramTarget};
use crate::webtransport::ClientReport;

const CRITICAL_EVENT_CAPACITY: usize = 256;
const DIAGNOSTIC_EVENT_CAPACITY: usize = 128;

/// #409: how long a runner thread may stay `is_finished()` with its session still
/// `running` before the heartbeat sweep reaps it. The normal terminal path finishes
/// the thread microseconds before the loop drains its event; the grace is what keeps
/// that race from producing a spurious `failed`.
const RUNNER_REAP_GRACE: Duration = Duration::from_secs(10);

/// How long an assigned-but-never-started session may sit in `pending`. The control
/// plane's 10 s `assignAckTimeout` fails the session without dispatching a
/// `session_stop`, so nothing else ever releases the assignment.
const PENDING_ASSIGNMENT_TTL: Duration = Duration::from_secs(60);

/// The per-session runner. `Arc`-boxed so tests can inject a panicking or
/// immediately-returning runner with no pipeline, GPU or container runtime.
type RunnerFn = Arc<
    dyn Fn(
            String,
            SessionConfig,
            mpsc::Sender<(String, SessionEvent)>,
            DiagnosticEventTx,
            Arc<AtomicBool>,
            std::sync::mpsc::Receiver<RelaySignal>,
            std::sync::mpsc::Receiver<SwapRequest>,
            std::sync::mpsc::Receiver<DisplayUpdateRequest>,
            std::sync::mpsc::Receiver<CaptureRequest>,
            Arc<SessionMetrics>,
            std::sync::mpsc::Receiver<AdoptRequest>,
        ) + Send
        + Sync,
>;

/// The production runner: the real session pipeline.
fn default_runner() -> RunnerFn {
    Arc::new(
        |session_id,
         cfg,
         evt_tx,
         diagnostic_tx,
         stop,
         sig_rx,
         swap_rx,
         display_rx,
         capture_rx,
         metrics,
         adopt_rx| {
            let runtime = session_id.clone();
            run_blocking(
                session_id,
                cfg,
                evt_tx,
                diagnostic_tx,
                stop,
                sig_rx,
                swap_rx,
                display_rx,
                capture_rx,
                metrics,
                adopt_rx,
            );
            // A deadline the runner started after the manager dropped its handle has no
            // one else to forget it.
            crate::session::teardown::forget(&runtime);
        },
    )
}

/// Best-effort rendering of a `catch_unwind` payload. `panic!("literal")` yields
/// a `&str`; `panic!("{fmt}")` yields a `String`; anything else is opaque.
fn panic_payload_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Throttles the crash-loop a compose restart policy spins on the "can never
/// register" exit. Not the reconnect backoff — that ramps to 30 s on its own.
const ENROLLMENT_UNCONFIGURED_EXIT_DELAY: Duration = Duration::from_secs(5);

/// Run the agent forever, reconnecting with exponential backoff on failure.
pub async fn run(cfg: Config) {
    // #12: precedence decisions the transport resolver made before tracing existed.
    for w in &cfg.startup_warnings {
        warn!(token = "cp-transport-precedence", "{w}");
    }
    // #519: no persisted node_secret and no ENROLLMENT_TOKEN can never succeed, so
    // exit rather than retry forever. Checked before any other startup work.
    if let Err(msg) = enrollment_reachable(&cfg) {
        error!(token = "boot-enrollment-unconfigured", "{msg}");
        sleep(ENROLLMENT_UNCONFIGURED_EXIT_DELAY).await;
        crate::restart::exit_now(1);
    }

    if let Err(message) = crate::container_ownership::initialize(&cfg.node_secret_path) {
        error!(token = "boot-container-ownership-unavailable", "{message}");
        sleep(ENROLLMENT_UNCONFIGURED_EXIT_DELAY).await;
        crate::restart::exit_now(1);
    }

    crate::ddc::set_state_path(cfg.console_input_state_path());

    // Consume a restart journal marker once per process, before probes or
    // session runtime initialization can observe the affected hardware group.
    let policy_path = std::path::PathBuf::from(format!("{}.policy.json", cfg.node_secret_path));
    // Consume any restart marker before loading runtime policy. A corrupt
    // journal or a requested recovery restart is handled after the independent
    // startup container and managed-home cleanup has run.
    let policy_boot = crate::policy::PolicyAgent::bootstrap(&policy_path);

    crate::runtime::initialize_image_state(
        format!("{}.runtime-images", cfg.node_secret_path).into(),
    );

    // A prior process can leave an application holding a managed home after
    // SIGKILL. Retire it through the durable API before audio/home GC or any
    // control-plane registration. An unresolved pass enters diagnostic mode below.
    let (runtime, first_cleanup) = offload_probe(|| {
        let runtime = ContainerRuntime::from_env();
        let attempt = crate::diagnostic::startup_cleanup_configured();
        (runtime, attempt)
    })
    .await;

    let health = HealthState::new();
    // #407: this agent was created with console access — hold `/health` at
    // not-ready BEFORE the endpoint is even bound, so no window exists where a
    // fast prober reads healthy before the preflight below has run and been
    // posted to the recovery actor (chunk 2's note: otherwise verification can
    // pass on health alone).
    let console_marker =
        std::env::var(crate::release::console::MARKER_ENV).is_ok_and(|v| v.trim() == "1");
    if console_marker {
        health.set_not_ready(Some("console preflight pending (#407)".into()));
    }
    // #152 — a health endpoint another process answers is worse than none. The
    // stack uses host networking, so agents on one machine share this port; the
    // loser of the bind used to carry on while its container HEALTHCHECK, and
    // any operator probing by hand, read the winner's status. Bind before
    // anything else starts, and treat failure like the other boot-fatal
    // conditions above — same throttled exit, so a restart loop is bounded.
    // Also before the homes GC below, so diagnostic mode has an endpoint to be
    // not-ready on.
    match crate::health::bind_if_enabled() {
        Ok(Some(listener)) => crate::health::spawn(listener, health.clone()),
        Ok(None) => {}
        Err((addr, e)) => {
            error!(
                token = "health-bind-failed",
                "health: failed to bind {addr}: {e} — refusing to start, because a \
                 health endpoint answered by another process is worse than none. Set \
                 QUASAR_HEALTH_ADDR to an address of this agent's own, or to an empty \
                 value to run without the endpoint."
            );
            sleep(ENROLLMENT_UNCONFIGURED_EXIT_DELAY).await;
            crate::restart::exit_now(1);
        }
    }

    crate::webtransport::start_from_env().await;

    // #407: run the preflight and tell the recovery actor before anything else. A
    // failed preflight leaves `/health` not-ready with the detail text as its reason;
    // the actor's own verification of this agent (if it is mid-replacement) already
    // failed the instant the POST landed, so this agent staying unhealthy locally is
    // belt-and-suspenders for an operator who reads `/health` directly.
    if console_marker {
        let socket = crate::buildinfo::owned_socket();
        let result = offload_probe(crate::session::console_preflight::run).await;
        crate::session::console_preflight::post(socket.as_deref(), &result);
        if result.ok {
            health.set_ready();
        } else {
            warn!(
                token = "console-preflight-startup-unhealthy",
                detail = result.detail.as_deref().unwrap_or(""),
                "console preflight failed at startup: {}",
                result.detail.as_deref().unwrap_or("no detail")
            );
            health.set_not_ready(result.detail.clone());
        }
    } else if let Some(Err(why)) =
        offload_probe(crate::session::console_vt::reconcile_if_given).await
    {
        // #407: a console agent killed holding the VT left the host's console switched
        // away with its keyboard off, and this agent (console mode off) could not undo it.
        warn!(
            token = "console-vt-reconcile-failed",
            "could not check the console terminal a console agent may have left: {why}"
        );
    }

    // Returns only once the cleanup has succeeded; everything below is withheld until then.
    if let Some(station) = crate::diagnostic::Station::enter(&first_cleanup) {
        run_diagnostic_mode(&cfg, &health, &station, true, None).await;
    }

    // Install mode + updater presence, for the startup identity banner;
    // `connect_and_run` re-discovers before every register. Failure is
    // silent-by-design — the fields go absent and the host reads as
    // identity-unknown (agent-api.md §register).
    let runtime = {
        let (runtime, facts) = offload_probe(move || {
            let facts = crate::buildinfo::discover(
                &runtime,
                crate::buildinfo::owned_socket().as_deref(),
                crate::buildinfo::ACTOR_REGISTER_BUDGET,
            );
            (runtime, facts)
        })
        .await;
        crate::buildinfo::set_install_facts(facts.clone());
        crate::buildinfo::log_startup_identity(&facts);
        runtime
    };

    // #500 throwaway-home sweep. Only ever removes `agent-<8hex>-<8hex>` homes
    // (the ephemeral-username shape) that no live container mounts and that are
    // past the retention window — a real account's home is never a candidate.
    // Process-level: it must run whether or not this agent reaches the control plane.
    if policy_boot.is_ok() && crate::diagnostic::may_start(crate::diagnostic::Work::HomesGc) {
        crate::session::homes_gc::spawn_sweeper();
    }

    // Adopt an already-provisioned NVIDIA driver volume BEFORE anything can touch
    // EGL: the post-restart path (the provisioner exits so a fresh process lands
    // here) and the steady state on a provisioned host.
    let (runtime, nvidia_lib32_probed) = offload_probe(move || {
        if runtime.is_nvidia() {
            crate::nvidia_volume::adopt_current();
            crate::nvidia_volume::apply_process_env();
            crate::cuda_runtime::adopt_current();
        }

        // #375: the host's 32-bit NVIDIA driver-lib dir, resolved once per process
        // for read-only injection into NVIDIA app containers. Never fatal.
        let lib32 = resolve_nvidia_lib32(&runtime);
        (runtime, lib32)
    })
    .await;

    // QUASAR_CODEC overrides every control-plane codec assignment, so sessions.codec
    // silently diverges from the streamed codec. Banner it once at startup.
    if let Ok(v) = std::env::var("QUASAR_CODEC") {
        if !v.trim().is_empty() {
            warn!(
                token = "codec-force-override-active",
                "QUASAR_CODEC={v:?} is set — the agent-side codec force override is ACTIVE and will \
                 override EVERY control-plane codec assignment on this host (sessions.codec in the DB \
                 will NOT match the streamed codec). Unset QUASAR_CODEC on production agents."
            );
        }
    }

    // ONE ImageManager per process. Pull threads outlive a disconnect, so a
    // per-connection manager would give a reconnect a second in-flight map +
    // semaphore: duplicate pulls, concurrency cap exceeded across generations.
    // The `image_state` channel is attached/detached per connection instead.
    let image_mgr = {
        let state_path = cfg.image_state_path();
        match tokio::task::spawn_blocking(move || {
            ImageManager::new(ContainerRuntime::from_env(), state_path)
        })
        .await
        {
            Ok(mgr) => mgr,
            Err(e) => {
                error!(
                    token = "image-manager-init-panicked",
                    "image manager init panicked: {e}; agent cannot continue"
                );
                return;
            }
        }
    };

    // One ReleaseManager per process, for the same reason the ImageManager is:
    // a poller outlives a disconnect, and normally outlives the process itself.
    let release_mgr = ReleaseManager::from_env();

    // Materialise a missing NVIDIA graphics userspace into the driver volume. The
    // trigger is the readiness check set itself, so what provisions and what the
    // admin card shows can never disagree.
    if policy_boot.is_ok()
        && crate::diagnostic::may_start(crate::diagnostic::Work::DriverVolumeProvisioner)
    {
        spawn_nvidia_volume_provisioner(&runtime, &nvidia_lib32_probed);
    }

    // #545: the CUDA half. NOT chained onto the driver volume — that one returns
    // immediately on a CDI-injected host, and NVRTC is needed on those too. The two
    // share the volume and nothing else (separate lock, manifest, backoff), so
    // running them concurrently is safe.
    if policy_boot.is_ok()
        && crate::diagnostic::may_start(crate::diagnostic::Work::CudaRuntimeProvisioner)
    {
        spawn_cuda_runtime_provisioner(&runtime);
    }

    // The host-probe input "agent image". A new image is a new process, which re-runs
    // every probe anyway, so the build identity is enough and costs no engine call.
    let agent_image_identity = format!(
        "{}@{}",
        crate::buildinfo::source_commit().unwrap_or(crate::buildinfo::version()),
        crate::buildinfo::built_at().unwrap_or("unknown"),
    );

    // #128: built ONCE, outside the reconnect loop. Everything a running session
    // needs lives here, so a control-plane restart no longer takes the stream
    // down with it.
    let live_refs: LiveRefs = Arc::new(Mutex::new(HashSet::new()));
    let mut sessions = HostSessions::new(
        live_refs,
        health.clone(),
        nvidia_lib32_probed.to_string(),
        image_mgr.clone(),
        release_mgr.clone(),
    );
    sessions.mgr.console_access = crate::release::console::ConsoleAccessManager::from_env();
    match crate::home_cleanup::verified_ledger_path(&cfg.node_secret_path) {
        Some(path) => {
            let result = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(path)
                .and_then(|mut ledger| {
                    ledger.recover_active(|id| {
                        crate::runtime::configured()
                            .map_err(std::io::Error::other)?
                            .retire_session_applications(id)
                            .wait()
                            .map_err(std::io::Error::other)
                    })?;
                    Ok(ledger)
                });
            match result {
                Ok(ledger) => sessions.mgr.home_cleanup = Some(ledger),
                Err(_) => {
                    error!(token = "home-cleanup-proof-unavailable",
                        "persistent home cleanup state is uncertain; refusing agent admission");
                    sleep(ENROLLMENT_UNCONFIGURED_EXIT_DELAY).await;
                    crate::restart::exit_now(1);
                }
            }
        }
        None if !matches!(crate::home_cleanup::ledger_truly_absent(&cfg.node_secret_path), Ok(true)) => {
            error!(token = "home-cleanup-existing-ledger-unverified",
                "existing home cleanup ledger lacks verified persistence; refusing agent admission");
            sleep(ENROLLMENT_UNCONFIGURED_EXIT_DELAY).await;
            crate::restart::exit_now(1);
        }
        None => warn!(
            token = "home-cleanup-ledger-unverified",
            "node identity directory is not a verified persistent mount; cleanup proof capability withheld"
        ),
    }
    let grace = session_grace();

    // Only records that already asked for terminal cleanup are eligible here.
    // This task never adopts or stops a running application; boot retirement above
    // remains the fail-closed policy for applications left by a previous agent.
    let _application_cleanup_guard = spawn_application_cleanup_recovery();

    let policy_boot = match policy_boot {
        Ok(crate::policy::BootOutcome::Recovery(id)) => {
            info!(token = "policy-recovery-restart", attempt_id = %id,
                "restarting once to activate the last verified hardware configuration");
            crate::restart::exit_now(0);
        }
        Ok(outcome) => outcome,
        Err(crate::policy::BootError::Write(error)) => {
            error!(token = "policy-journal-write-failed",
                    "host configuration journal could not be updated after independent cleanup: {error}");
            let station = crate::diagnostic::Station::policy_journal_write_failed();
            run_diagnostic_mode(&cfg, &health, &station, false, Some(&image_mgr)).await;
            return;
        }
        Err(error) => {
            error!(
                token = "policy-journal-corrupt",
                "host configuration journal cannot be loaded after independent cleanup: {error}"
            );
            let station = crate::diagnostic::Station::policy_journal_corrupt();
            run_diagnostic_mode(&cfg, &health, &station, false, Some(&image_mgr)).await;
            return;
        }
    };
    if matches!(
        policy_boot,
        crate::policy::BootOutcome::Candidate(_) | crate::policy::BootOutcome::RecoveryVerify(_)
    ) {
        let mut settings = crate::session::settings::RuntimeSettings::baseline();
        seed_nvidia_lib32(&mut settings, &nvidia_lib32_probed);
        let mut verifier = match crate::policy::PolicyAgent::open(
            policy_path,
            String::new(),
            String::new(),
            String::new(),
            &mut settings,
        ) {
            Ok(agent) => agent,
            Err(error) => {
                error!(
                    token = "policy-boot-open-failed",
                    "cannot load policy for startup verification: {error}"
                );
                health.set_not_ready(Some("configuration verification unavailable".into()));
                return;
            }
        };
        let prepared = match verifier.prepare_boot(&policy_boot, &settings) {
            Ok(prepared) => prepared,
            Err(error) => {
                error!(
                    token = "policy-boot-prepare-failed",
                    "cannot prepare startup verification: {error}"
                );
                health.set_not_ready(Some("configuration verification unavailable".into()));
                return;
            }
        };
        let result = match prepared {
            crate::policy::BootPreparation::Complete(result) => Ok(result),
            crate::policy::BootPreparation::Verify(readback) => {
                let proved = verify_hardware_boot(readback.settings().clone()).await;
                verifier.complete_boot(*readback, proved, &mut settings)
            }
        };
        match result {
            Ok(crate::policy::BootOutcome::Recovery(id)) => {
                info!(token = "policy-recovery-restart", attempt_id = %id,
                    "candidate failed startup verification; restarting once to restore the last verified hardware configuration");
                crate::restart::exit_now(0);
            }
            Ok(crate::policy::BootOutcome::Uncertain(id)) => {
                warn!(token = "policy-recovery-uncertain", attempt_id = %id,
                    "hardware recovery is unverified; admission remains protected");
            }
            Ok(_) => {}
            Err(error) => {
                error!(
                    token = "policy-boot-verification-failed",
                    "cannot persist startup verification: {error}"
                );
                health.set_not_ready(Some("configuration verification unavailable".into()));
                return;
            }
        }
    }

    run_connection_loop(
        &cfg,
        &health,
        &nvidia_lib32_probed,
        &agent_image_identity,
        &image_mgr,
        &release_mgr,
        &mut sessions,
        grace,
        Duration::from_secs(1),
        None,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_connection_loop(
    cfg: &Config,
    health: &Arc<HealthState>,
    nvidia_lib32_probed: &str,
    agent_image_identity: &str,
    image_mgr: &Arc<ImageManager>,
    release_mgr: &Arc<ReleaseManager>,
    sessions: &mut HostSessions,
    grace: Duration,
    base_backoff: Duration,
    max_attempts: Option<usize>,
) {
    let mut backoff = base_backoff;
    // #199: see `EnrollmentFallback` — one token attempt per stale-secret reject.
    let mut enrollment_fallback = EnrollmentFallback::default();
    let mut attempts = 0usize;
    loop {
        attempts += 1;
        match connect_and_run(
            cfg,
            health,
            nvidia_lib32_probed,
            agent_image_identity,
            image_mgr,
            release_mgr,
            sessions,
            enrollment_fallback.take_for_attempt(),
        )
        .await
        {
            Ok(()) => {
                // A clean shutdown IS the end of the agent, so nothing is coming
                // back to reconcile against: stop the sessions rather than leave
                // their containers behind.
                if let Some(handle) = &sessions.mgr.probe_handle {
                    handle.disconnected();
                }
                sessions.mgr.stop_all();
                info!("agent exiting cleanly");
                return;
            }
            Err(e) => {
                if let Some(handle) = &sessions.mgr.probe_handle {
                    handle.disconnected();
                }
                health.set_connected(false);
                if e.downcast_ref::<PolicySeedReconnect>().is_some() {
                    sessions.registered_this_connection = false;
                    info!(token = "policy-seed-reconnect", "durable legacy seed applied; reconnecting once to negotiate typed ownership");
                    if max_attempts.is_some_and(|max| attempts >= max) {
                        return;
                    }
                    sleep(Duration::from_millis(250)).await;
                    continue;
                }
                if e.downcast_ref::<ActorIdentityReconnect>().is_some() {
                    sessions.registered_this_connection = false;
                    if max_attempts.is_some_and(|max| attempts >= max) {
                        return;
                    }
                    sleep(Duration::from_millis(250)).await;
                    continue;
                }
                // #128: hold the running sessions instead of stopping them. The
                // media path is agent-to-browser and needs nothing from the
                // control plane while it is away, and on reconnect the control
                // plane reconciles against the heartbeat rather than assuming
                // they all died. Give up only if it does not come back.
                // A restream in flight answers nobody now: its play id is the control plane's to
                // re-drive.
                sessions.mgr.drop_restreams("disconnected");
                sessions.mgr.stop_gated_builds();
                let held = sessions.running_count();
                if held > 0 {
                    if grace.is_zero() {
                        info!(
                            token = "session-grace-disabled",
                            "connection lost with {held} running session(s); grace window is 0, stopping them now"
                        );
                        sessions.mgr.stop_all();
                    } else if sessions.grace_timer.is_none() {
                        info!(
                            token = "sessions-held-for-grace",
                            "connection lost with {held} running session(s); holding them for {grace:?} \
                             while the control plane comes back"
                        );
                        let flags = sessions.stop_flags();
                        sessions.grace_timer = Some(tokio::spawn(async move {
                            tokio::time::sleep(grace).await;
                            warn!(
                                token = "session-grace-expired",
                                "control plane did not return within the grace window; stopping {} held session(s)",
                                flags.len()
                            );
                            for f in flags {
                                f.store(true, Ordering::Relaxed);
                            }
                        }));
                    }
                }
                // #199 follow-up: a rate-limited upgrade is downstream of the
                // refused registers already logged, so it gets its own token and
                // WARN rather than reading as a fresh, unrelated ERROR.
                // ONE predicate drives both the token and the counting gate below:
                // split, the next status added to describe_upgrade_refusal would be
                // counted-suppressed while still logging as an unexplained ERROR.
                let explained_refusal = e
                    .downcast_ref::<UpgradeRefused>()
                    .is_some_and(|r| describe_upgrade_refusal(r.status).is_some());
                if explained_refusal {
                    warn!(
                        token = "cp-connect-rate-limited",
                        "agent connection failed: {e:#}"
                    );
                } else {
                    error!(
                        token = "agent-connection-failed",
                        "agent connection failed: {e:#}"
                    );
                }
                // #199: a stale-secret reject makes the next attempt present the
                // enrollment token instead. A refused upgrade carried no credential
                // at all, so it cannot (and must not) arm this.
                enrollment_fallback.observe(&e);
                // One line on the cycle that crosses the threshold: every retry
                // already logs above, so this fires only when transient becomes
                // sustained.
                if counts_as_registration_failure(explained_refusal, health.unhealthy()) {
                    let failures = health.record_registration_failure(&format!("{e:#}"));
                    if failures == crate::health::UNHEALTHY_AFTER_CONSECUTIVE_FAILURES {
                        error!(
                            token = "agent-registration-unhealthy",
                            "agent has failed to connect/register {failures} times in a row with no \
                             successful registration since; the health endpoint now reports \
                             unhealthy so the container engine surfaces this — check that the \
                             enrollment token is one this control plane minted and not yet spent, \
                             and control-plane reachability"
                        );
                    }
                }
                // A connection that actually registered restarts the ramp, so a
                // long-lived connection dropping does not inherit a 30 s delay
                // from some earlier outage.
                if sessions.registered_this_connection {
                    sessions.registered_this_connection = false;
                    backoff = base_backoff;
                }
                if max_attempts.is_some_and(|max| attempts >= max) {
                    return;
                }
                // The tight cap exists to reach a returning control plane before the
                // grace expires. Once it HAS expired there is nothing left to save,
                // and `running` still holds the stopped sessions until the next
                // connection prunes them -- so without the is_finished() term the
                // agent would poll a dead control plane every 5 s forever.
                let grace_spent = sessions
                    .grace_timer
                    .as_ref()
                    .map(|t| t.is_finished())
                    .unwrap_or(false);
                let cap = if sessions.running_count() > 0 && !grace_spent {
                    HELD_SESSION_BACKOFF_CAP
                } else {
                    Duration::from_secs(30)
                };
                let wait = backoff.min(cap);
                info!("reconnecting in {wait:?}");
                sleep(wait).await;
                backoff = (wait * 2).min(Duration::from_secs(30));
            }
        }
    }
}

/// Grace between "provisioned" and the self-restart, so the final log lines and
/// one more capacity report reach the control plane before the process goes.
const NVIDIA_VOLUME_RESTART_GRACE: Duration = Duration::from_secs(10);

/// How long a self-restart waits for OTHER provisions to finish before giving up and
/// leaving the restart to the next agent start (#66).
///
/// Sized for the slow case this exists to protect: a 441 MB driver installer downloading
/// and extracting on a domestic link. Overshooting costs only a delayed restart of an
/// agent that is already serving; undershooting kills a live provision, which is the
/// defect itself.
pub const PROVISION_QUIESCENCE_WAIT: Duration = Duration::from_secs(30 * 60);

/// How long the CUDA-userspace restart waits for the agent to hold no sessions (#388).
/// A host that is never idle for this long gets the `cuda*` elements on its next start.
const CUDART_RESTART_IDLE_WAIT: Duration = Duration::from_secs(12 * 60 * 60);

/// Kick off driver-volume auto-provisioning only when the readiness probe reports a
/// real NVIDIA graphics gap.
///
/// Fire-and-forget on a plain `std::thread`, never a tokio task: the whole body is
/// blocking I/O (hundreds of MB of download, a child process, thousands of file
/// copies) and parking a runtime worker on it for minutes starves the heartbeat. The
/// gap decision must stay inside the thread too — it forks the EGL self-test.
fn spawn_nvidia_volume_provisioner(runtime: &ContainerRuntime, nvidia_lib32_probed: &str) {
    if !runtime.is_nvidia() {
        return;
    }
    let nvidia_lib32_probed = nvidia_lib32_probed.to_string();
    std::thread::Builder::new()
        .name("quasar-nvvol".into())
        .spawn(move || loop {
            // ONE `ProbeEnv::live`: building it forks the EGL self-test, and the gap
            // and the card must answer about the same instant.
            let env = crate::readiness::ProbeEnv::live(true, &nvidia_lib32_probed);
            let gap = crate::readiness::nvidia_gap(&env);
            if !gap.any() {
                return;
            }
            match crate::nvidia_volume::provision_blocking(true, gap) {
                crate::nvidia_volume::Outcome::Provisioned {
                    restart_required: true,
                    ..
                } => crate::nvidia_volume::restart_for_egl(NVIDIA_VOLUME_RESTART_GRACE),
                crate::nvidia_volume::Outcome::Provisioned {
                    restart_required: false,
                    ..
                } => {
                    // 32-bit-only gap: the mount is computed per app-container
                    // launch, so the next session picks it up with no restart.
                    info!(
                        "nvidia driver volume provisioned (32-bit half only) — it takes effect on \
                         the next session launch; no agent restart needed"
                    );
                }
                crate::nvidia_volume::Outcome::Failed(_) => {
                    // The artifact layer owns download backoff and integrity refusal.
                    // Rechecking also recovers from another provisioner's stale lock.
                    std::thread::sleep(Duration::from_secs(60));
                    continue;
                }
                _ => {}
            }
            return;
        })
        .map(|_| ())
        .unwrap_or_else(|e| {
            warn!(
                token = "drvvol-provisioner-spawn-failed",
                "could not spawn the nvidia driver-volume provisioner thread: {e}"
            )
        });
}

/// #545: fetch the CUDA userspace (NVRTC) the `cuda*` GStreamer elements need, so
/// the universal agent image can serve the per-session NVENC fallback.
///
/// Fire-and-forget on a plain `std::thread` for the same reason as the driver volume:
/// blocking I/O must not park a runtime worker.
///
/// Every outcome is soft. A refusal (pre-r580 driver), a failure (no network) and an
/// opt-out all leave the host as the image finds it: no `cuda*` elements, Vulkan
/// encode untouched. Nothing here may block registration or a launch.
fn spawn_cuda_runtime_provisioner(runtime: &ContainerRuntime) {
    if !runtime.is_nvidia() {
        return;
    }
    std::thread::Builder::new()
        .name("quasar-cudart".into())
        .spawn(move || {
            let placed = matches!(
                crate::cuda_runtime::provision_blocking(true),
                crate::cuda_runtime::Outcome::Provisioned(_)
            );
            // A registry scanned before NVRTC existed will never grow `cudaconvert`;
            // an unscanned one finds it unaided, and restarting for that would delay
            // registration for nothing. See `restart_needed_after_placement`.
            let scanned = crate::session::gst_initialised();
            let present = scanned && gstreamer::ElementFactory::find("cudaconvert").is_some();
            if !crate::cuda_runtime::restart_needed_after_placement(placed, scanned, present) {
                return;
            }
            warn!(
                token = "cudart-agent-restart-scheduled",
                grace_s = NVIDIA_VOLUME_RESTART_GRACE.as_secs(),
                "CUDA userspace (NVRTC) provisioned, but this process had already scanned the \
                 GStreamer registry without it — RESTARTING the node agent so cudaconvert & co \
                 register. Plugin features are registered at scan time, so this cannot be applied \
                 in place. The container restart policy brings the agent straight back."
            );
            std::thread::sleep(NVIDIA_VOLUME_RESTART_GRACE);
            // #66: the driver-volume provisioner runs on its own thread and may still be
            // extracting a 441 MB installer. NVRTC is the smaller fetch and routinely wins
            // that race, so exiting on this thread's own schedule killed the extraction
            // mid-write and stranded its lockfile. Wait for the volume to go quiescent.
            if !crate::artifact::wait_for_quiescence(PROVISION_QUIESCENCE_WAIT) {
                warn!(
                    token = "cudart-agent-restart-deferred",
                    waited_s = PROVISION_QUIESCENCE_WAIT.as_secs(),
                    in_flight = crate::artifact::provisioning_in_flight(),
                    "another provision is still in flight — NOT restarting; cudaconvert & co \
                     will register on the next agent start instead. Killing a live provision \
                     is worse than deferring the elements."
                );
                return;
            }
            // #388: the elements are optional, so this restart waits for the players.
            // Sessions keep coming until the agent is idle; then it refuses new ones.
            if !crate::restart::wait_until_idle_then_seal(
                CUDART_RESTART_IDLE_WAIT,
                Duration::from_secs(15),
            ) {
                warn!(
                    token = "cudart-agent-restart-never-idle",
                    waited_s = CUDART_RESTART_IDLE_WAIT.as_secs(),
                    live_sessions = crate::restart::live_sessions(),
                    "the agent was never idle — NOT restarting; cudaconvert & co will register \
                     on the next agent start instead"
                );
                return;
            }
            warn!(
                token = "cudart-agent-restart-now",
                "restarting node agent now"
            );
            crate::restart::exit_now(0);
        })
        .map(|_| ())
        .unwrap_or_else(|e| {
            warn!(
                token = "cudart-provisioner-spawn-failed",
                "could not spawn the CUDA-userspace provisioner thread: {e}"
            )
        });
}

// ── boot-time sanity gate (#98) ──────────────────────────────────────────────

/// Delay before a boot-fault exit. Short: the restart policy's own backoff is what paces the
/// retries, this only buys the log lines a moment to be shipped.
const BOOT_SANITY_EXIT_DELAY: Duration = Duration::from_secs(5);

/// Consecutive boot exits, in the CONTAINER's filesystem. A restart-policy restart reuses the
/// container, so the count survives exactly the retries it counts and resets on the recreate
/// that the other race needs anyway.
fn boot_exit_counter_path() -> std::path::PathBuf {
    std::env::temp_dir().join("quasar-boot-sanity-exits")
}

fn read_boot_exits(path: &std::path::Path) -> u32 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// Returns the new count. A write failure costs only the escalation, never the retry.
fn record_boot_exit(path: &std::path::Path) -> u32 {
    let next = read_boot_exits(path).saturating_add(1);
    let _ = std::fs::write(path, next.to_string());
    next
}

/// The gate's effects, injected so the decide→sleep→recheck→exit sequence is testable with no
/// device, no real sleep and no exit.
struct BootGateEffects<'a> {
    /// #66 barrier: provisions this process holds. Sampled before deciding AND after the
    /// delay — a provision that starts inside the delay must still cancel the exit.
    in_flight: &'a dyn Fn() -> usize,
    record_exit: &'a dyn Fn() -> u32,
    clear_exits: &'a dyn Fn(),
    sleep: &'a dyn Fn(Duration),
    exit: &'a dyn Fn(i32),
}

/// Act on the boot-time readiness verdict: exit for the fault a fresh container start fixes,
/// stay and name the fix for one it does not. The decision is
/// [`crate::readiness::boot_action`]; this is only its effects. Returns whether the exit
/// effect fired.
fn run_boot_gate(
    checks: &[crate::messages::ReadinessCheck],
    gpu_present: bool,
    container_has_render_node: bool,
    prior_exits: u32,
    fx: &BootGateEffects<'_>,
) -> bool {
    use crate::readiness::{BootAction, BootInputs, BOOT_EXIT_MAX_ATTEMPTS, SANITY_LOG_TOKEN};
    let in_flight = (fx.in_flight)();
    let action = crate::readiness::boot_action(BootInputs {
        checks,
        gpu_present,
        container_has_render_node,
        provision_in_flight: in_flight > 0,
        prior_exits,
    });
    let fault = match action {
        BootAction::Continue => {
            // Streak over: a later fault gets a full retry budget.
            (fx.clear_exits)();
            return false;
        }
        BootAction::Stay(f) => {
            log_boot_stay(&f, prior_exits, in_flight);
            return false;
        }
        BootAction::ExitForRetry(f) => f,
    };
    let attempt = (fx.record_exit)();
    error!(
        token = "boot-render-node-missing",
        check = %fault.check,
        attempt,
        max_attempts = BOOT_EXIT_MAX_ATTEMPTS,
        exit_in_s = BOOT_SANITY_EXIT_DELAY.as_secs(),
        "{SANITY_LOG_TOKEN} boot: {} — waiting for a /dev/dri/renderD* node to be visible \
         INSIDE this container. A device list is fixed at container creation, so exiting in \
         {}s and letting the restart policy start a fresh container is what picks the node up. \
         Attempt {attempt} of {}. RUN (only if this repeats): {}",
        fault.summary,
        BOOT_SANITY_EXIT_DELAY.as_secs(),
        BOOT_EXIT_MAX_ATTEMPTS,
        fault.remediation
    );
    (fx.sleep)(BOOT_SANITY_EXIT_DELAY);
    let in_flight = (fx.in_flight)();
    if in_flight > 0 {
        warn!(
            token = "boot-render-node-exit-deferred",
            in_flight,
            "a provision started while the boot exit was pending — staying up; the retry \
             happens on the next agent start"
        );
        return false;
    }
    (fx.exit)(1);
    true
}

/// One line per Stay, keyed on the fault's token. The tokens are repeated as literals because
/// the log-convention test requires a literal first field.
fn log_boot_stay(f: &crate::readiness::BootFault, prior_exits: u32, in_flight: usize) {
    use crate::readiness::{
        BOOT_DRI_MODES_TOKEN, BOOT_EXIT_MAX_ATTEMPTS, BOOT_HOST_RENDER_NODE_TOKEN,
        BOOT_RENDER_NODE_DEFERRED_TOKEN, BOOT_RENDER_NODE_UNOPENABLE_TOKEN, SANITY_LOG_TOKEN,
    };
    match f.token {
        BOOT_DRI_MODES_TOKEN => error!(
            token = "boot-dri-modes-stale-cdi",
            check = %f.check,
            "{SANITY_LOG_TOKEN} boot: {} — NOT restarting for this: CDI device edits are \
             applied when a container is CREATED, so every restart reproduces the same modes \
             from the same stale spec and nothing inside this container can re-read them. \
             Regenerate the spec on the HOST, then recreate the containers. RUN: {}",
            f.summary,
            f.remediation
        ),
        BOOT_HOST_RENDER_NODE_TOKEN => error!(
            token = "boot-host-render-node-missing",
            check = %f.check,
            "{SANITY_LOG_TOKEN} boot: {} — NOT restarting for this: the node has to be created \
             by the HOST kernel first, which no container restart can do. RUN: {}",
            f.summary,
            f.remediation
        ),
        BOOT_RENDER_NODE_UNOPENABLE_TOKEN => error!(
            token = "boot-render-node-unopenable",
            check = %f.check,
            "{SANITY_LOG_TOKEN} boot: {} — the node IS in this container and the agent cannot \
             open it, so this is a mode/group/device-cgroup fault rather than the boot race, \
             and a fresh container re-creates the same node with the same permissions. NOT \
             restarting. RUN: {}",
            f.summary,
            f.remediation
        ),
        BOOT_RENDER_NODE_DEFERRED_TOKEN => warn!(
            token = "boot-render-node-retry-deferred",
            check = %f.check,
            in_flight,
            "{SANITY_LOG_TOKEN} boot: {} — a restart would fix it, but {in_flight} provision(s) \
             are still writing a shared volume and killing one mid-write is worse than waiting: \
             the retry happens on the next agent start instead",
            f.summary
        ),
        // The only remaining Stay token: the retry budget is spent.
        _ => error!(
            token = "boot-render-node-retries-spent",
            check = %f.check,
            prior_exits,
            "{SANITY_LOG_TOKEN} boot: {} — {prior_exits} restarts have already failed to bring \
             the device in, so the pass-through is missing rather than late (budget: {}). NOT \
             exiting again; staying up so the readiness card shows this. RUN: {}",
            f.summary,
            BOOT_EXIT_MAX_ATTEMPTS,
            f.remediation
        ),
    }
}

/// Wire the gate to the real world. First connection of the process only: a later reconnect is
/// not a boot, and by then live sessions exist that an exit would kill.
async fn boot_sanity_gate(readiness: &[crate::messages::ReadinessCheck], gpu_present: bool) {
    static EVALUATED: AtomicBool = AtomicBool::new(false);
    if EVALUATED.swap(true, Ordering::SeqCst) {
        return;
    }
    let checks = readiness.to_vec();
    let prior_exits = read_boot_exits(&boot_exit_counter_path());
    // Blocking pool: the exit path sleeps, and parking a runtime worker for that would stall
    // the heartbeat of a process that may yet be told to stay.
    offload_probe(move || {
        let counter = boot_exit_counter_path();
        let has_node = crate::readiness::container_has_render_node(std::path::Path::new("/"));
        let fx = BootGateEffects {
            in_flight: &crate::artifact::provisioning_in_flight,
            record_exit: &|| record_boot_exit(&counter),
            clear_exits: &|| {
                let _ = std::fs::remove_file(&counter);
            },
            sleep: &std::thread::sleep,
            exit: &|code: i32| {
                crate::restart::exit_now(code);
            },
        };
        run_boot_gate(&checks, gpu_present, has_node, prior_exits, &fx);
    })
    .await;
}

/// #375: resolve the 32-bit NVIDIA driver-lib directory to inject into NVIDIA app
/// containers. Returns the PROBED value only — empty when nothing was found or when
/// `QUASAR_NV_LIB32_PATH` is set, since the override already rides the
/// `RuntimeSettings` env baseline. Non-NVIDIA hosts skip the probe.
fn resolve_nvidia_lib32(runtime: &ContainerRuntime) -> String {
    if !runtime.is_nvidia() {
        return String::new();
    }
    let override_path = crate::env_value::var("QUASAR_NV_LIB32_PATH").unwrap_or_default();
    if !override_path.is_empty() {
        info!("nvidia lib32 path: {override_path} (override)");
        // Carried by the RuntimeSettings env baseline; nothing to seed.
        return String::new();
    }
    match runtime.probe_nvidia_lib32_path() {
        Some(p) => {
            info!("nvidia lib32 path: {p} (probed)");
            p
        }
        None => {
            // Before declaring 32-bit GL unavailable, fall back to the
            // Quasar-provisioned driver volume — a plain host path through the same
            // mount mechanism, so nothing downstream knows the difference.
            if let Some(p) =
                crate::nvidia_volume::lib32_host_path(crate::nvidia_volume::current().as_ref())
            {
                info!("nvidia lib32 path: {p} (Quasar-provisioned driver volume)");
                return p;
            }
            info!(
                "nvidia lib32 path: none detected — native 32-bit GL unavailable in app containers"
            );
            String::new()
        }
    }
}

/// Seed the startup-probed 32-bit NVIDIA lib dir into a freshly (re)derived
/// `RuntimeSettings` when the configured value is empty. An explicit override always
/// wins and is left untouched, so `effective_map` still reports it.
fn seed_nvidia_lib32(settings: &mut crate::session::settings::RuntimeSettings, probed: &str) {
    if settings.nvidia_lib32_path.is_empty() && !probed.is_empty() {
        settings.nvidia_lib32_path = probed.to_string();
    }
}

/// What the agent advertises about its encode capability: the wire codec set
/// (`capacity.codecs`) and the per-codec throughput hint (`capacity.codec_throughput`,
/// #506).
///
/// ONE value, not two fields: the throughput map is keyed on the elements the codec
/// probe resolved to, so a `config_update` that flips the effective encoder
/// invalidates both together. Two fields would let a re-probe refresh the codec set
/// and leave a stale hint — and a stale hint gates real launches.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct HostCodecReport {
    /// `["h264", ...]` — the codecs the active encoder path can produce.
    codecs: Vec<String>,
    /// Wire codec → sustained throughput, for the SUBSET of `codecs` whose resolved
    /// element has a measured rate. A codec absent from here is unknown, and the
    /// control plane gates nothing on unknown.
    throughput: BTreeMap<String, CodecThroughput>,
}

/// The `capacity.codec_throughput` field for a (possibly failed) probe. A SUCCESSFUL
/// probe that measured nothing must report `{}`, not `None`: the empty map clears the
/// stored hints, which is what a host has to say once a `config_update` moved it off a
/// measured encoder path. `None` would leave the old path's hints gating launches.
pub(crate) fn advertised_codec_throughput(
    report: &Option<HostCodecReport>,
) -> Option<BTreeMap<String, CodecThroughput>> {
    report.as_ref().map(|r| r.throughput.clone())
}

/// How long register preparation may take before the agent says so. Register
/// preparation (the image reconcile and the install probe, both against the
/// container runtime) runs before the socket is dialled, so it never eats the
/// control plane's register window (agentws `registerReadTimeout`); a runtime
/// this slow still deserves a log line naming it rather than a slow, mysterious
/// reconnect (#191).
const REGISTER_PREP_BUDGET: Duration = Duration::from_secs(10);

fn register_prep_over_budget(elapsed: Duration) -> bool {
    elapsed > REGISTER_PREP_BUDGET
}

/// #192: how long a register preparation may be reused by the next attempt.
const REGISTER_PREP_TTL: Duration = Duration::from_secs(60);

/// What register preparation gathered from the container runtime. An attempt that
/// dies at the dial (control plane down) leaves it behind and the next one reuses
/// it for [`REGISTER_PREP_TTL`]: a refused connection cannot have changed the install
/// facts, and re-probing a slow runtime on every retry ate the held-session grace
/// (#128). The image records are NOT kept: an image op can finish while the agent is
/// disconnected, so a reused attempt sends the manager's current records rather than
/// the list from the failed dial (#192, review of PR #1519). An attempt that gets past
/// the dial drops the prep, so the reconnect after a registration re-verifies images
/// (agent-api.md §register).
struct RegisterPrep {
    at: Instant,
    install: crate::buildinfo::InstallFacts,
    actor_dark: bool,
}

impl RegisterPrep {
    fn fresh(&self) -> bool {
        self.at.elapsed() < REGISTER_PREP_TTL
    }
}

/// #531: run one synchronous host probe on the blocking pool, never on the runtime
/// worker polling the agent's control future.
///
/// Everything this wraps forks subprocesses (`docker`, `nvidia-smi`, the EGL
/// self-test) and reads tens of sysfs files. Inline it produced a
/// single 1311 ms poll of the future that also owns heartbeats, the signalling relay
/// and `session_stop` — against a 20 s stale-host deadline. Ordering is unchanged
/// (the result is awaited immediately) and a probe panic still reaches the caller.
async fn offload_probe<T, F>(f: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(v) => v,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        // The blocking pool only cancels on runtime shutdown, at which point
        // there is no meaningful capacity/readiness answer to return.
        Err(e) => panic!("host probe task did not complete: {e}"),
    }
}

/// What the readiness refresh task reports to the control loop.
#[derive(Debug, PartialEq)]
enum ReadinessRefresh {
    /// The probe ended. `Err` is a panic.
    Done(Result<Vec<crate::messages::ReadinessCheck>, String>),
    /// The probe is past its deadline and still running. `Done` follows when it ends,
    /// and the control loop must not start another refresh before then: a blocking
    /// probe cannot be cancelled, so a second one would stack behind a hung first.
    Overdue,
}

const READINESS_REFRESH_DEADLINE: Duration = Duration::from_secs(60);

/// How often the connected agent re-probes host readiness. One capacity report leaves on
/// each refresh, so this is also the report cadence — and the reason no engine call in a
/// refresh may cost more than a small fraction of the control plane's staleness window
/// (#274): a hung engine's failing check has to catch the very next report.
pub(crate) const READINESS_REFRESH_INTERVAL: Duration = Duration::from_secs(15);

async fn run_readiness_refresh<F>(
    probe: F,
    deadline: Duration,
    sender: mpsc::Sender<ReadinessRefresh>,
) where
    F: FnOnce() -> Vec<crate::messages::ReadinessCheck> + Send + 'static,
{
    let mut probe = tokio::task::spawn_blocking(probe);
    let result = match tokio::time::timeout(deadline, &mut probe).await {
        Ok(result) => result,
        Err(_) => {
            let _ = sender.send(ReadinessRefresh::Overdue).await;
            probe.await
        }
    };
    let _ = sender
        .send(ReadinessRefresh::Done(result.map_err(|e| e.to_string())))
        .await;
}

/// The blocking half of every capacity re-detect: `capacity::detect()` plus an
/// unconditional warm of the memoized `nvidia-smi` row table.
///
/// The warm must happen here: `bind_assignment` maps a render node to a CUDA ordinal
/// from the synchronous `handle_control`, where the `OnceLock`ed `nvidia-smi` fork
/// cannot be awaited. Paying it before any assignment arrives leaves that a cache read.
fn detect_capacity_blocking() -> capacity::SystemCapacity {
    let mut cap = capacity::detect();
    // Amendment 18: every capacity carries the current console access (#395).
    cap.console.access = crate::release::console::published();
    if cap.gpus.iter().any(|g| g.vendor == "nvidia") {
        capacity::prewarm_nvidia_smi_rows();
    }
    cap
}

/// Load the plugins behind `elements` (`SessionManager::encoders_to_preload`) off the
/// runtime's workers.
async fn preload_encoders(elements: Vec<String>) {
    if !elements.is_empty() {
        offload_probe(move || {
            crate::session::pipeline::preload_encoder_plugins(&elements);
        })
        .await;
    }
}

/// The encoder of a GPU or of the whole host changed: re-probe what the host advertises,
/// load what its sessions will build, and give the next warm-up the same encoder.
async fn refresh_encoder_plan(mgr: &mut SessionManager) {
    if mgr.host_codecs_stale() {
        let settings = mgr.codec_stack().host_settings();
        let encoder = settings.encoder;
        let nvidia_host = mgr.gpu_inventory.iter().any(|g| g.vendor == "nvidia");
        mgr.host_codec_report =
            offload_probe(move || probe_host_codecs(&settings, nvidia_host)).await;
        mgr.probed_encoder = Some(encoder);
        info!(
            "effective encoder changed to {encoder:?}; re-probed codecs: {:?}",
            mgr.host_codec_report
        );
    }
    mgr.sync_warmup_settings();
    let preload = mgr.encoders_to_preload(&mgr.codec_stack());
    preload_encoders(preload).await;
}

/// A restart marker is proved before registration. This uses fresh device
/// inventory and a bounded media child in the new process; prior connection
/// probe results are deliberately not reused as startup proof.
async fn verify_hardware_boot(settings: crate::session::settings::RuntimeSettings) -> bool {
    if settings.render_node == "software" {
        if settings.encoder != EncoderChoice::Openh264 {
            return false;
        }
        let probed = offload_probe(move || probe_host_codecs(&settings, false)).await;
        return probed.is_some_and(|report| report.codecs.iter().any(|codec| codec == "h264"));
    }
    let inventory = offload_probe(detect_capacity_blocking).await.gpus;
    verify_boot_device_with(&settings, &inventory, |spec| async move {
        let (_sender, preempt) = tokio::sync::watch::channel(false);
        crate::host_probe::media::run(None, spec, preempt)
            .await
            .ok()
    })
    .await
}

async fn verify_boot_device_with<F, Fut>(
    settings: &crate::session::settings::RuntimeSettings,
    inventory: &[crate::messages::GpuCapacity],
    probe: F,
) -> bool
where
    F: FnMut(crate::host_probe::child::ChildSpec) -> Fut,
    Fut: std::future::Future<Output = Option<crate::host_probe::outcome::ChildEnd>>,
{
    let mut matching = inventory.iter().filter(|gpu| {
        (gpu.render_node.as_deref() == Some(settings.render_node_configured.as_str())
            || gpu.render_node.as_deref() == Some(settings.render_node.as_str())
            || gpu.device_path.as_deref() == Some(settings.render_node.as_str()))
            && gpu.encode_slots_total > 0
            && gpu
                .driver_identity
                .as_ref()
                .is_some_and(|id| !id.is_empty())
    });
    let Some(gpu) = matching.next() else {
        return false;
    };
    if matching.next().is_some() {
        return false;
    }
    if std::fs::File::open(gpu.device_path.as_deref().unwrap_or(&settings.render_node)).is_err() {
        return false;
    }
    let outcome = crate::host_probe::media::probe_floor(
        settings,
        inventory,
        gpu.index,
        None,
        Duration::from_secs(45),
        probe,
    )
    .await;
    match outcome {
        Some(ProbeOutcome::Pass { .. } | ProbeOutcome::PassOnFallback { .. }) => true,
        other => {
            warn!(
                token = "policy-boot-probe-not-passed",
                "the hardware startup probe did not pass: {other:?}"
            );
            false
        }
    }
}

/// Why a vulkan codec plan is degraded, which decides the log line.
#[derive(Debug, PartialEq, Eq)]
enum VulkanPlanDegradation {
    /// NVIDIA host, driver volume still provisioning: the Vulkan ICD is invisible to
    /// the registry scan and the agent self-restarts when provisioning finishes.
    PendingDriverVolume,
    /// No NVIDIA GPU, and an enabled codec has no Vulkan encoder on this host (the GPU
    /// may not support it, or the image lacks the element): it is not advertised.
    NoVulkanEncoder,
    /// No NVIDIA GPU, and an enabled codec is served by the vendor encoder because its
    /// Vulkan element is missing: possibly an image problem.
    VendorFallback,
    /// NVIDIA userspace is present or provisioning failed: an image defect.
    ImageDefect,
}

/// Pure so it is testable without the module's process-global state; `volume_current`
/// is true once `nvidia_volume` has adopted a manifest.
fn classify_vulkan_plan_degradation(
    nvidia_host: bool,
    vendor_fallback: bool,
    volume_current: bool,
    status: &crate::nvidia_volume::Status,
) -> VulkanPlanDegradation {
    if !nvidia_host {
        return if vendor_fallback {
            VulkanPlanDegradation::VendorFallback
        } else {
            VulkanPlanDegradation::NoVulkanEncoder
        };
    }
    // Driver userspace present: a missing vulkan element is the image's fault. `Failed`
    // means provisioning gave up, so no restart is coming to fix it either.
    if volume_current || matches!(status, crate::nvidia_volume::Status::Failed(_)) {
        VulkanPlanDegradation::ImageDefect
    } else {
        VulkanPlanDegradation::PendingDriverVolume
    }
}

/// Probe the host's codec set and per-codec throughput hint. See [`HostCodecReport`]
/// for why the two travel together. `None` ⇒ gst init failed, and the host is then
/// advertised as `["h264"]`. The effective encoder is not restart-class —
/// a `config_update` can flip it live — so the connect loop re-probes on that flip,
/// keeping `hosts.codecs` equal to what sessions actually build.
fn probe_host_codecs(
    settings: &crate::session::settings::RuntimeSettings,
    nvidia_host: bool,
) -> Option<HostCodecReport> {
    let probe_cfg = SessionConfig::for_assignment_with(settings, StreamParams::default(), None);
    if let Err(e) = crate::session::ensure_gst_init(&probe_cfg) {
        warn!(
            token = "codec-probe-gst-init-failed",
            "codec probe: gstreamer init failed ({e:#}); host reported as h264-only"
        );
        return None;
    }
    // One of the `EncoderKnobs` ambient edges (see its doc): the knobs are read fresh
    // here and threaded as data from this point on.
    let knobs = crate::session::pipeline::EncoderKnobs::from_env();
    let support =
        crate::session::pipeline::probe_codec_support(settings.encoder, knobs, "software");
    let codecs = support.codec_strings();
    let throughput: BTreeMap<String, CodecThroughput> = support
        .pixel_rates_mpix_s()
        .into_iter()
        .map(|(codec, rate)| {
            (
                codec,
                CodecThroughput {
                    max_pixel_rate_mpix_s: rate,
                },
            )
        })
        .collect();
    if settings.encoder == crate::session::EncoderChoice::Vulkan {
        // WARN, not INFO, when a codec whose knob is ENABLED lost its vulkan element:
        // a mis-built image has to be loud at startup.
        let plan = crate::session::pipeline::describe_codec_plan(knobs);
        if plan.degraded {
            match classify_vulkan_plan_degradation(
                nvidia_host,
                plan.vendor_fallback,
                crate::nvidia_volume::current().is_some(),
                &crate::nvidia_volume::status(),
            ) {
                // Expected on a virgin NVIDIA deploy: the provisioner restarts the
                // agent when it finishes and the second boot re-probes against a
                // healthy ICD. A distinct token keeps dashboards keyed on
                // `vulkan-codec-plan-degraded` free of this.
                VulkanPlanDegradation::PendingDriverVolume => info!(
                    token = "vulkan-codec-plan-pending-driver-volume",
                    "vulkan codec plan: {} — expected on first boot: the NVIDIA driver volume is \
                     still provisioning (or has not started); the agent will self-restart once it \
                     completes and re-probe the codec plan",
                    plan.line
                ),
                VulkanPlanDegradation::NoVulkanEncoder => info!(
                    token = "vulkan-codec-plan-no-vulkan-encoder",
                    "vulkan codec plan: {} — this host has no NVIDIA GPU, and at least one enabled \
                     codec has no Vulkan encoder here (this GPU may not support it, or the image \
                     lacks its element); a codec marked unavailable is not advertised",
                    plan.line
                ),
                VulkanPlanDegradation::VendorFallback => warn!(
                    token = "vulkan-codec-plan-vendor-fallback",
                    "vulkan codec plan: {} — at least one enabled codec is served by the vendor \
                     encoder (fallback:) because its Vulkan element is not registered; if this GPU \
                     should encode it through Vulkan, check the image contract \
                     (deploy/image-contract.json)",
                    plan.line
                ),
                VulkanPlanDegradation::ImageDefect => warn!(
                    token = "vulkan-codec-plan-degraded",
                    "vulkan codec plan: {} — at least one ENABLED codec is not running on the vulkan \
                     encoder because its element is not registered on this image; check the image \
                     contract (deploy/image-contract.json)",
                    plan.line
                ),
            }
        } else {
            info!("vulkan codec plan: {}", plan.line);
        }
    }
    info!(
        "codec support probed for {:?} encoder: {codecs:?}; throughput hints (Mpix/s): {:?}",
        settings.encoder,
        throughput
            .iter()
            .map(|(c, t)| (c.as_str(), t.max_pixel_rate_mpix_s))
            .collect::<Vec<_>>()
    );
    Some(HostCodecReport { codecs, throughput })
}

/// The render node whose registry plan (#301 layer 1) speaks for this GPU: the
/// in-container `renderD*` form when reported (what makes a VA candidate
/// device-prefixed), else the by-path identity, else `"software"`.
fn gpu_render_node_for_plan(gpu: &crate::messages::GpuCapacity) -> &str {
    gpu.device_path
        .as_deref()
        .or(gpu.render_node.as_deref())
        .unwrap_or("software")
}

/// #301 layer 1 in production: what the registry builds on this render node. Needs
/// `gst::init`, so it is only called once the host-level probe returned a report. A
/// non-default VA GPU's plan may name the generic `va<codec>enc`, because a session on
/// that GPU tries the same list; its codec probe, not the plan, is what admits a codec.
fn registry_codec_plan(encoder: EncoderChoice, render_node: &str) -> BTreeSet<Codec> {
    let knobs = crate::session::pipeline::EncoderKnobs::from_env();
    crate::session::pipeline::probe_codec_support(encoder, knobs, render_node)
        .codecs
        .into_iter()
        .collect()
}

/// #301 layer 2 in production: the driver-compatibility exclusion for this GPU.
fn gpu_excluded_codecs(gpu: &crate::messages::GpuCapacity) -> BTreeSet<Codec> {
    crate::encoder_compatibility::excluded_codecs(
        std::path::Path::new("/"),
        gpu_render_node_for_plan(gpu),
    )
}

/// The registry and sysfs reads behind layers 1 and 2, as data so tests inject them.
#[derive(Clone, Copy)]
struct CodecLayers {
    plan: fn(EncoderChoice, &str) -> BTreeSet<Codec>,
    excluded: fn(&crate::messages::GpuCapacity) -> BTreeSet<Codec>,
    /// `pyrowaveenc` is registered: every GPU gets a PyroWave codec probe.
    pyrowave: fn() -> bool,
}

impl Default for CodecLayers {
    fn default() -> Self {
        CodecLayers {
            plan: registry_codec_plan,
            excluded: gpu_excluded_codecs,
            pyrowave: || gstreamer::ElementFactory::find("pyrowaveenc").is_some(),
        }
    }
}

/// The current stack, as the codec advertisement and the probe scheduler both read it:
/// one source for the probe inputs and for the stamps a codec pass is checked against.
struct CodecStack<'a> {
    agent_image: &'a str,
    gpus: &'a [crate::messages::GpuCapacity],
    settings: &'a crate::session::settings::RuntimeSettings,
    evidence: &'a crate::host_probe::outcome::CodecEvidence,
    /// `gst::init` succeeded (the host-level probe returned a report): without it there
    /// is no registry to plan from, and every GPU is H.264-only.
    registry: bool,
    layers: CodecLayers,
}

impl CodecStack<'_> {
    fn fallback(
        &self,
        gpu: &crate::messages::GpuCapacity,
    ) -> Option<crate::session::settings::EncoderFallback> {
        self.evidence
            .fallback(gpu.index)
            .filter(|f| f.applies(self.settings, gpu))
    }

    /// The encoder sessions on `gpu` get (#1784). Whatever describes a GPU asks here, never
    /// `settings.encoder`, which stays what was configured.
    fn encoder(&self, gpu: &crate::messages::GpuCapacity) -> EncoderChoice {
        self.fallback(gpu)
            .map_or(self.settings.encoder, |f| f.encoder)
    }

    fn settings_on(&self, gpu_index: i32) -> crate::session::settings::RuntimeSettings {
        let gpu = self.gpus.iter().find(|g| g.index == gpu_index);
        match gpu.and_then(|g| self.fallback(g)) {
            Some(f) => self.settings.with_encoder(f.encoder),
            None => self.settings.clone(),
        }
    }

    /// The settings for what the host reports or runs as a whole, where the wire has one
    /// encoder: the one every usable GPU is on, else the configured one.
    /// shortcut: a host whose GPUs differ reports the default for all, until the contract
    /// carries an encoder per GPU.
    fn host_settings(&self) -> crate::session::settings::RuntimeSettings {
        match self.shared_encoder() {
            Some(encoder) if encoder != self.settings.encoder => {
                self.settings.with_encoder(encoder)
            }
            _ => self.settings.clone(),
        }
    }

    /// The encoder every usable GPU is on. `None` when they differ.
    fn shared_encoder(&self) -> Option<EncoderChoice> {
        let mut encoders = self
            .gpus
            .iter()
            .filter(|g| g.encode_slots_total > 0)
            .map(|g| self.encoder(g));
        let first = encoders.next().unwrap_or(self.settings.encoder);
        encoders.all(|e| e == first).then_some(first)
    }

    /// `report` as sent: a fallback's warning goes as soon as the fallback no longer
    /// applies, not when the re-probe concludes.
    fn readiness(
        &self,
        report: &crate::readiness::report::ReadinessReport,
    ) -> Vec<crate::messages::ReadinessCheck> {
        let current: Vec<String> = self
            .gpus
            .iter()
            .filter(|g| self.fallback(g).is_some())
            .map(|g| format!("{FALLBACK_CHECK_PREFIX}{}", g.index))
            .collect();
        let mut checks = report.merged();
        checks.retain(|c| !c.id.starts_with(FALLBACK_CHECK_PREFIX) || current.contains(&c.id));
        checks
    }

    fn plan(&self, gpu: &crate::messages::GpuCapacity) -> BTreeSet<Codec> {
        if !self.registry {
            return BTreeSet::new();
        }
        (self.layers.plan)(self.encoder(gpu), gpu_render_node_for_plan(gpu))
    }

    fn pyrowave(&self) -> bool {
        self.registry && (self.layers.pyrowave)()
    }

    /// What decides whether a host probe's earlier result still applies.
    fn probe_inputs(&self) -> crate::host_probe::decision::ProbeInputs {
        let mut inputs = self.identity();
        // Codec-probe targets: each GPU's own plan minus its exclusion, never gated on a
        // verdict (the verdict is what a codec probe produces).
        inputs.codecs = self
            .gpus
            .iter()
            .filter_map(|g| {
                let mut targets =
                    crate::gpu_codecs::probeable_codecs(&self.plan(g), &(self.layers.excluded)(g));
                if self.pyrowave() {
                    targets.insert(crate::host_probe::ProbeCodec::PyroWave);
                }
                (!targets.is_empty()).then_some((g.index, targets))
            })
            .collect();
        inputs
    }

    /// [`Self::probe_inputs`] without the codec plan: all an evidence stamp reads.
    fn identity(&self) -> crate::host_probe::decision::ProbeInputs {
        let mut driver_parts: Vec<String> = self
            .gpus
            .iter()
            .filter_map(|g| g.driver_identity.clone())
            .collect();
        if let Some(volume) = crate::nvidia_volume::current() {
            driver_parts.push(format!(
                "{}:{}",
                volume.name.as_deref().unwrap_or(""),
                volume.manifest.sha256
            ));
        }
        let gpus = self
            .gpus
            .iter()
            .map(|g| {
                let identity = g
                    .render_node
                    .clone()
                    .or_else(|| g.device_path.clone())
                    .unwrap_or_else(|| format!("{} {}", g.vendor, g.model));
                (g.index, identity)
            })
            .collect();
        crate::host_probe::decision::ProbeInputs {
            agent_image: self.agent_image.to_string(),
            driver: driver_parts.join(","),
            gpus,
            // `encoder_auto`: the default made explicit is a new question for the probe.
            settings: format!(
                "{},encoder_auto={}",
                probe_relevant_settings(&self.settings.effective_map()),
                self.settings.encoder_auto
            ),
            codecs: BTreeMap::new(),
        }
    }
}

/// Per-GPU codec sets under the current stack, indexed like `stack.gpus` — the ONE
/// computation both `capacity.gpus[].codecs` (#302, `apply_gpu_codecs`) and the
/// host-level union `capacity.codecs` (#301, `host_codecs_from_sets`) derive from.
/// Never recompute the rule a second time from the same stack.
fn gpu_codec_sets(
    stack: &CodecStack<'_>,
    report: &crate::readiness::report::ReadinessReport,
) -> GpuCodecSets {
    let evidence = stack.evidence;
    let identity = stack.identity();
    let pyrowave = stack
        .gpus
        .iter()
        .filter(|gpu| {
            gpu.encode_slots_total > 0
                && stack.pyrowave()
                && evidence.proven(
                    report,
                    gpu.index,
                    crate::host_probe::ProbeCodec::PyroWave,
                    identity.evidence_stamp(gpu.index).as_ref(),
                )
        })
        .map(|gpu| gpu.index)
        .collect();
    let sets = stack
        .gpus
        .iter()
        .map(|gpu| {
            let current = identity.evidence_stamp(gpu.index);
            let set = crate::gpu_codecs::gpu_codec_set(
                &stack.plan(gpu),
                &(stack.layers.excluded)(gpu),
                |codec| {
                    crate::host_probe::ProbeCodec::above_floor(codec).is_some_and(|probe| {
                        evidence.proven(report, gpu.index, probe, current.as_ref())
                    })
                },
                gpu.encode_slots_total > 0,
            );
            (gpu.index, set)
        })
        .collect();
    GpuCodecSets { sets, pyrowave }
}

/// Per-GPU session-codec sets, and the GPUs whose PyroWave probe passed under the current
/// stack. PyroWave is a wire codec only (codec-pyrowave.md §Wire vocabulary), so it never
/// enters `sets`, which the assign belt reads.
struct GpuCodecSets {
    sets: Vec<(i32, BTreeSet<Codec>)>,
    pyrowave: BTreeSet<i32>,
}

/// A `session_assign` the codec belt refuses: the log line and the ack error, decided
/// without I/O so tests assert on it rather than capture `tracing` events, whose
/// process-global interest cache races parallel tests (#313).
#[derive(Debug, Clone, PartialEq, Eq)]
struct AssignCodecRefusal {
    log: String,
    ack_error: String,
}

/// The #302 belt's decision: refuse `codec` on `gpu_index` unless that GPU's current
/// set (from [`gpu_codec_sets`]) carries it. H.264 is exempt — it is the floor of
/// every usable GPU's set by construction (`gpu_codecs::gpu_codec_set`) and never
/// fails to resolve. A GPU absent from `sets` has an empty set.
fn assign_codec_refusal(
    session_id: &str,
    gpu_index: i32,
    codec: Codec,
    sets: &[(i32, BTreeSet<Codec>)],
) -> Option<AssignCodecRefusal> {
    if codec == Codec::H264 {
        return None;
    }
    let empty = BTreeSet::new();
    let gpu_codecs = sets
        .iter()
        .find(|(index, _)| *index == gpu_index)
        .map_or(&empty, |(_, set)| set);
    if gpu_codecs.contains(&codec) {
        return None;
    }
    Some(AssignCodecRefusal {
        log: format!(
            "session {session_id} assignment rejected: gpu={gpu_index} codec={} not in \
             this GPU's current codec set {gpu_codecs:?}",
            codec.as_str()
        ),
        ack_error: format!(
            "gpu {gpu_index} cannot encode {}: not in its current codec set",
            codec.as_str()
        ),
    })
}

/// The host union (`capacity.codecs`, #301, agent-api.md amendment 12) as wire strings,
/// from already-computed per-GPU sets: H.264 plus every codec any usable GPU's set
/// carries. Always non-empty.
fn host_codecs_from_sets(sets: &GpuCodecSets) -> Vec<String> {
    crate::gpu_codecs::host_codec_set(sets.sets.iter().map(|(_, s)| s))
        .into_iter()
        .map(|c| c.as_str().to_string())
        .chain(
            (!sets.pyrowave.is_empty()).then(|| crate::session::probe_media::PYROWAVE.to_string()),
        )
        .collect()
}

/// `capacity.gpus[].codecs` (#302, agent-api.md amendment 12): stamps each GPU's own
/// wire codec set from the SAME per-GPU sets the host union is derived from — never a
/// second, possibly-diverging pass. A zero-slot (pinned-out) GPU's set is empty
/// (`gpu_codec_set`'s unusable case) and is sent as `[]`, not omitted: the control
/// plane stores an explicit `[]` as-is (never inherited), so this is the only way to
/// tell an operator "this GPU encodes nothing" apart from "this GPU never reported,
/// go by the host set". Omission is left to the case this stack never actually
/// produces — a GPU present in inventory but absent from `sets` — rather than
/// collapsed into the zero-slot case.
fn apply_gpu_codecs(gpus: &mut [crate::messages::GpuCapacity], sets: &GpuCodecSets) {
    for gpu in gpus.iter_mut() {
        let pyrowave = sets.pyrowave.contains(&gpu.index);
        gpu.codecs = sets
            .sets
            .iter()
            .find(|(index, _)| *index == gpu.index)
            .map(|(_, set)| {
                set.iter()
                    .map(|c| c.as_str().to_string())
                    .chain(pyrowave.then(|| crate::session::probe_media::PYROWAVE.to_string()))
                    .collect()
            });
    }
}

/// Poll a `select!` arm's receiver without ever resolving `Ready(None)` twice (#530).
/// An `mpsc::Receiver` whose senders have all dropped resolves `recv()` to
/// `Ready(None)` immediately and forever, so a bare arm wins every poll and spins the
/// loop at 100% of a core. Every caller MUST set its `Option` to `None` on a `None`,
/// which disables the arm for good.
async fn recv_or_disabled<T>(rx: &mut Option<mpsc::Receiver<T>>) -> Option<T> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

/// Unbounded-channel counterpart of [`recv_or_disabled`] — `gpu_fault_rx` is
/// the one arm here backed by an `UnboundedReceiver`.
async fn recv_or_disabled_unbounded<T>(rx: &mut Option<mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

/// The two lines that say what this agent is about to connect to and how. Emitted
/// before the register preparation, so a slow prep is visible as a gap after them.
fn log_connect_intent(cfg: &Config) {
    info!(policy = ?cfg.transport, "connecting to {}", cfg.ws_url());
    if cfg.webpki_from_blob {
        // `qenr1..` (a mispaste that dropped the fingerprint) and a real CA deployment
        // produce the same policy; only this line tells them apart in a log.
        info!(
            token = "cp-tls-webpki-from-blob",
            "the enrollment string carried an empty fingerprint segment: verifying the control \
             plane against the WebPKI roots, not a pin"
        );
    }
}

type CpSink = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Message,
>;
type CpStream = futures_util::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

#[derive(Debug)]
struct PolicySeedReconnect;

impl std::fmt::Display for PolicySeedReconnect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RH05 seed reconnect")
    }
}

impl std::error::Error for PolicySeedReconnect {}

/// The recovery actor was replaced, or its reported identity changed (the seed went
/// missing or came back, the actor stopped or started answering), under this connection
/// (agent-api.md §register, owned installs): reconnect once so `register` reports it. Not
/// an enrollment, and it ends no session.
#[derive(Debug)]
struct ActorIdentityReconnect;

impl std::fmt::Display for ActorIdentityReconnect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the recovery actor's identity changed")
    }
}

impl std::error::Error for ActorIdentityReconnect {}

/// Open the control-plane socket and split it.
///
/// #12: the connector is chosen by policy, never by tokio-tungstenite's default — a
/// wss:// URL must not silently validate against the OS/bundled roots when a pin was
/// configured, and a ws:// URL is explicitly Plain.
/// A refused upgrade never reaches `register`, so its status is all the agent gets
/// to explain the failure with (#199 follow-up); `upgrade_error` is where that
/// explanation is attached.
async fn dial(cfg: &Config) -> anyhow::Result<(CpSink, CpStream)> {
    let (ws_stream, _) = connect_async_tls_with_config(
        &cfg.ws_url(),
        None,
        false,
        Some(crate::cp_tls::ws_connector(&cfg.transport)),
    )
    .await
    .map_err(upgrade_error)?;
    Ok(ws_stream.split())
}

/// The `register` this connection presents. `images` differs by caller: the normal path
/// reconciles against the daemon first, diagnostic mode reads the state file.
fn register_message(
    cfg: &Config,
    prefer_enrollment_token: bool,
    images: Vec<crate::messages::RegisterImageEntry>,
    install: &crate::buildinfo::InstallFacts,
    home_cleanup_capable: bool,
    policy_available: bool,
    image_mgr: Option<&ImageManager>,
) -> anyhow::Result<AgentMsg> {
    register_message_with(
        cfg,
        prefer_enrollment_token,
        images,
        install,
        home_cleanup_capable,
        policy_available,
        image_mgr,
        crate::session::settings::hotload_cross_transport(),
    )
}

#[allow(clippy::too_many_arguments)]
fn register_message_with(
    cfg: &Config,
    prefer_enrollment_token: bool,
    images: Vec<crate::messages::RegisterImageEntry>,
    install: &crate::buildinfo::InstallFacts,
    home_cleanup_capable: bool,
    policy_available: bool,
    image_mgr: Option<&ImageManager>,
    hotload_cross_transport: bool,
) -> anyhow::Result<AgentMsg> {
    let (image_versions_complete, image_versions) = image_mgr
        .map(ImageManager::version_snapshot)
        .unwrap_or((false, Vec::new()));
    // Amendment 14: the actor's identity rides only beside `install_mode: "owned"`.
    let owned = install.install_mode == Some(crate::buildinfo::InstallMode::Owned);
    Ok(AgentMsg::Register {
        source_policy_versions: Some(serde_json::json!({"steam_preparation": 1, "template_publish_permit": 1})),
        config_policy_versions: policy_available.then(||
            serde_json::json!({"typed_settings":2,"execution_journal":1,"deployment_baseline":1,"idle_apply":1,"recovery_release":1})),
        config_policy_groups: policy_available.then(|| crate::policy::PolicyAgent::advertised_groups(
            &std::path::PathBuf::from(format!("{}.policy.json", cfg.node_secret_path)))),
        terminal_home_cleanup_v1: home_cleanup_capable.then_some(true),
        parked_sessions_v1: crate::session::launch_helper::installed().then_some(true),
        adopt_restream_v1: crate::session::launch_helper::installed().then_some(true),
        // Amendment 106 (#1214): gated behind QUASAR_HOTLOAD_CROSS_TRANSPORT (default off).
        adopt_restream_transport_v1: (crate::session::launch_helper::installed()
            && hotload_cross_transport)
            .then_some(true),
        // The runner, `capacity.compat_tools` and the mounts all need the usable tools directory.
        compat_tools_v1: crate::compat_tools::supported().then_some(true),
        session_lifecycle_v1: Some(true),
        idle_reap_stopping_v1: Some(true),
        media_client_v1: Some(true),
        node_name: cfg.node_name.clone(),
        agent_version: crate::buildinfo::version().to_string(),
        auth: choose_auth(cfg, prefer_enrollment_token)?,
        images,
        image_cleanup_v1: image_mgr.is_some_and(ImageManager::cleanup_capable),
        image_versions_complete,
        image_versions,
        source_commit: crate::buildinfo::source_commit().map(str::to_string),
        built_at: crate::buildinfo::built_at().map(str::to_string),
        install_mode: install.install_mode.map(|m| m.as_str().to_string()),
        updater_present: install.updater_present,
        recovery_actor_version: owned
            .then(|| install.recovery_actor_version.clone())
            .flatten()
            .filter(|v| crate::buildinfo::actor_version_shape(v)),
        recovery_actor_source_commit: owned
            .then(|| install.recovery_actor_source_commit.clone())
            .flatten(),
        seed_version: owned.then(|| install.seed_version.clone()).flatten(),
        engine: install.engine.engine.clone(),
        engine_version: install.engine.engine_version.clone(),
        engine_mode: install.engine.engine_mode.clone(),
    })
}

/// What `registered` settled: host id, heartbeat interval, the RH05 policy identity and
/// groups, and whether the control plane echoed `session_lifecycle_v1` and, beside it,
/// `idle_reap_stopping_v1`, and whether it echoed `media_client_v1`.
type Registration = (
    String,
    u64,
    Option<(String, String)>,
    Option<Vec<String>>,
    bool,
    bool,
    bool,
);

/// `register` + the `registered` reply, with the identity persistence a successful
/// handshake owes. Shared by the normal connect loop and the diagnostic one; everything
/// after it differs between them.
async fn register_and_await_registered<S, R>(
    cfg: &Config,
    tx: &mut S,
    rx: &mut R,
    register_msg: AgentMsg,
) -> anyhow::Result<Registration>
where
    S: SinkExt<Message, Error = tungstenite::Error> + Unpin,
    R: StreamExt<Item = Result<Message, tungstenite::Error>> + Unpin,
{
    // Which credential this attempt carries decides what a reject means (#199).
    let presented_saved_secret = matches!(
        &register_msg,
        AgentMsg::Register {
            auth: Auth::Reconnect { .. },
            ..
        }
    );
    send(tx, &register_msg).await?;
    info!("sent register (node_name={})", cfg.node_name);

    let raw = recv(rx).await?;
    let ctrl_msg: ControlMsg = serde_json::from_str(&raw)?;
    match ctrl_msg {
        ControlMsg::Registered {
            host_id,
            node_secret,
            heartbeat_interval_ms,
            boot_incarnation,
            connection_incarnation,
            config_policy_groups,
            session_lifecycle_v1,
            idle_reap_stopping_v1,
            media_client_v1,
        } => {
            // A returned node_secret IS the enrollment signal: reconnect never mints one.
            let enrolled = node_secret.is_some();
            if let Some(secret) = node_secret {
                persist_node_secret(&cfg.node_secret_path, &secret)?;
                info!(
                    "enrolled as host {host_id}; node_secret saved to {}",
                    cfg.node_secret_path
                );
            } else {
                info!("reconnected as host {host_id}");
            }
            // #12: the pin that just verified this connection outlives the enrollment
            // string, so the operator can delete QUASAR_ENROLLMENT from the environment.
            persist_pin_if_new(cfg, enrolled);
            Ok((
                host_id,
                heartbeat_interval_ms,
                boot_incarnation.zip(connection_incarnation),
                config_policy_groups,
                session_lifecycle_v1 == Some(true),
                // agent-api.md §register: read only beside `session_lifecycle_v1`.
                session_lifecycle_v1 == Some(true) && idle_reap_stopping_v1 == Some(true),
                media_client_v1 == Some(true),
            ))
        }
        ControlMsg::Error { code, message } => Err(register_reject_error(
            cfg,
            &code,
            &message,
            presented_saved_secret,
        )),
        _ => anyhow::bail!("unexpected message type before registered"),
    }
}

/// How often a diagnostic connection re-detects capacity and re-probes readiness. Slower
/// than the normal path's event-driven re-sends: nothing here can change but the host
/// itself, and every pass forks the same probes a normal refresh does.
const DIAGNOSTIC_CAPACITY_REFRESH: Duration = Duration::from_secs(60);

/// Hold this process in diagnostic registration. Startup cleanup retries can
/// resume normal startup; a corrupt policy journal remains here for operator repair.
async fn run_diagnostic_mode(
    cfg: &Config,
    health: &Arc<HealthState>,
    station: &Arc<crate::diagnostic::Station>,
    cleanup_retry: bool,
    image_mgr: Option<&Arc<ImageManager>>,
) {
    crate::diagnostic::install_process_wide(station);
    let phase = station.phase();
    let fault = match &phase {
        crate::diagnostic::Phase::Diagnostic(fault) => fault.code(),
        crate::diagnostic::Phase::Normal => "none",
    };
    if cleanup_retry {
        error!(token = "boot-diagnostic-mode", fault,
            "startup cleanup is unresolved; diagnostic registration refuses every launch and retries cleanup. {}",
            phase.launch_refusal().unwrap_or_default());
    } else {
        error!(token = "boot-policy-journal-diagnostic", fault,
            "host configuration journal is unreadable; diagnostic registration refuses every launch until operator repair and agent restart. {}",
            phase.launch_refusal().unwrap_or_default());
    }
    health.set_not_ready(phase.launch_refusal());

    // Independent of the control plane by construction: this task is what resumes the
    // host, and it never reads a connection.
    let retry = cleanup_retry.then(|| {
        tokio::spawn(crate::diagnostic::retry_until_resumed(
            station.clone(),
            crate::diagnostic::startup_cleanup_configured,
            crate::diagnostic::RetryPace::PRODUCTION,
        ))
    });

    let mut backoff = Duration::from_secs(1);
    // #199: see `EnrollmentFallback` — one token attempt per stale-secret reject.
    let mut enrollment_fallback = EnrollmentFallback::default();
    loop {
        let attempt = tokio::select! {
            biased;
            () = station.resumed() => break,
            attempt = diagnostic_connection(
                cfg, health, station, enrollment_fallback.take_for_attempt(), image_mgr,
            ) => attempt,
        };
        let Err(error) = attempt else { break };
        health.set_connected(false);
        // Same predicate for the token and the counting gate, as in the normal loop.
        let explained_refusal = error
            .downcast_ref::<UpgradeRefused>()
            .is_some_and(|r| describe_upgrade_refusal(r.status).is_some());
        if explained_refusal {
            warn!(
                token = "cp-connect-rate-limited",
                "agent connection failed: {error:#}"
            );
        } else {
            error!(
                token = "diagnostic-connection-failed",
                "diagnostic connection failed: {error:#}"
            );
        }
        enrollment_fallback.observe(&error);
        if counts_as_registration_failure(explained_refusal, health.unhealthy()) {
            health.record_registration_failure(&format!("{error:#}"));
        }
        let wait = backoff.min(Duration::from_secs(30));
        info!("reconnecting in {wait:?}");
        // A dead control plane must never delay the resume.
        tokio::select! {
            biased;
            () = station.resumed() => break,
            () = sleep(wait) => {}
        }
        backoff = (wait * 2).min(Duration::from_secs(30));
    }
    if let Some(retry) = retry {
        retry.abort();
    }
    if cleanup_retry {
        info!(
            token = "boot-diagnostic-resumed",
            "the startup cleanup succeeded; leaving diagnostic mode and continuing normal startup"
        );
        health.set_ready();
        health.set_connected(false);
    }
}

/// One diagnostic control-plane connection. Reads nothing from the container runtime it
/// could mutate: the images come from the persisted state file and the install facts from
/// read-only inspections that already degrade to `None` on a dead engine.
async fn diagnostic_connection(
    cfg: &Config,
    health: &Arc<HealthState>,
    station: &Arc<crate::diagnostic::Station>,
    prefer_enrollment_token: bool,
    image_mgr: Option<&Arc<ImageManager>>,
) -> anyhow::Result<crate::diagnostic::ConnectionEnd> {
    log_connect_intent(cfg);
    let images = crate::images::register_images_from_state(&cfg.image_state_path());
    let install = offload_probe(|| {
        let runtime = ContainerRuntime::from_env();
        crate::buildinfo::discover(
            &runtime,
            crate::buildinfo::owned_socket().as_deref(),
            crate::buildinfo::ACTOR_REGISTER_BUDGET,
        )
    })
    .await;
    crate::buildinfo::set_install_facts(install.clone());

    let (mut tx, mut rx) = dial(cfg).await?;
    let (
        _host_id,
        heartbeat_interval_ms,
        _policy_identity,
        _policy_groups,
        _lifecycle,
        _reap,
        _media,
    ) = register_and_await_registered(
        cfg,
        &mut tx,
        &mut rx,
        register_message(
            cfg,
            prefer_enrollment_token,
            images,
            &install,
            false,
            station.phase().policy_available(),
            None,
        )?,
    )
    .await?;
    health.set_connected(true);
    // Clear the failure streak before a stale count can flip /health unhealthy; the
    // diagnostic not-ready state is separate and stays.
    health.record_registered();

    crate::diagnostic::serve_registered(
        &mut tx,
        &mut rx,
        heartbeat_interval_ms,
        station,
        {
            let (health, station) = (health.clone(), station.clone());
            move || {
                // Keeps `/health`'s reason on the current fault; never re-arms after a resume.
                if let Some(reason) = station.phase().launch_refusal() {
                    health.set_not_ready(Some(reason));
                }
                diagnostic_observe()
            }
        },
        DIAGNOSTIC_CAPACITY_REFRESH,
        image_mgr,
    )
    .await
}

/// What a diagnostic capacity message reports: the host as detected, and the local
/// readiness checks. No codec probe (it would initialise GStreamer) and no effective
/// settings (no session may start). Blocking; the caller offloads it.
fn diagnostic_observe() -> (AgentMsg, Vec<crate::messages::ReadinessCheck>) {
    let cap = detect_capacity_blocking();
    let nvidia_host = cap.gpus.iter().any(|g| g.vendor == "nvidia");
    let gpu_present = !cap.gpus.is_empty();
    let checks = crate::readiness::probe(
        &crate::readiness::ProbeEnv::live(nvidia_host, "")
            .with_gpu_present(gpu_present)
            .with_gpus(&cap.gpus)
            .with_codec_probe(None),
    )
    .into_iter()
    // Not observed in this mode, so not reported: the 32-bit GL path is resolved through
    // the engine, and the codec probe would initialise GStreamer before the driver
    // volume is adopted.
    .filter(|check| !matches!(check.id.as_str(), "nvidia_lib32_gl" | "encoder_codecs"))
    .collect();
    (
        AgentMsg::Capacity {
            transports: crate::webtransport::capacity(),
            compat_tools: crate::compat_tools::capacity(),
            source_preparation: None,
            deployment_settings: None,
            config_policy_accepted_groups: None,
            config_policy_legacy_map_applied_id: None,
            host: cap.host,
            gpus: cap.gpus,
            gpu_detection: cap.gpu_detection,
            gpu_detection_reason: cap.gpu_detection_reason,
            console_capabilities: Some(cap.console),
            effective_settings: None,
            codecs: None,
            codec_throughput: None,
            readiness: None,
        },
        checks,
    )
}

// Each argument is a distinct process-lifetime handle.
#[allow(clippy::too_many_arguments)]
async fn connect_and_run(
    cfg: &Config,
    health: &Arc<HealthState>,
    nvidia_lib32_probed: &str,
    agent_image_identity: &str,
    image_mgr: &Arc<ImageManager>,
    release_mgr: &Arc<ReleaseManager>,
    sessions: &mut HostSessions,
    // #199: set for exactly one attempt, by a previous attempt this control plane
    // refused with `host_not_found`. See `stale_identity`.
    prefer_enrollment_token: bool,
) -> anyhow::Result<()> {
    log_connect_intent(cfg);

    // Everything `register` needs from the container runtime is gathered BEFORE the
    // socket is opened (#191). The control plane gives a fresh connection its
    // register window (agentws `registerReadTimeout`) to send `register`; these
    // two probes used to run after the dial, and on a host whose docker daemon
    // answers `inspect` slowly (each is bounded at 30 s) they pushed `register` past
    // that deadline. The control plane closed the socket without a close frame, the
    // agent wrote `register` into a dead connection, and every reconnect repeated
    // the same probes into the same wall.
    let prep_started = Instant::now();
    image_mgr.begin_connection();
    // #192: the last attempt died at the dial, so what it learned still holds.
    let reused = sessions.register_prep.take().filter(RegisterPrep::fresh);

    // agent-api.md: recorded images are verified against the docker daemon on startup
    // AND reconnect — an image `docker rmi`'d out from under a long-lived agent must
    // not keep reporting `ready`. Runs before the upstream attaches, so the
    // attach-time flush reports post-reconciliation states.
    let images = match &reused {
        // #192 (review of PR #1519): not the prep's cached list — an image op that
        // finished while the agent was disconnected would register with its old
        // state until the attach flush corrected it. The in-memory records are
        // current, and reading them skips the reconcile a fresh attempt runs.
        Some(_) => image_mgr.register_images(),
        None => {
            let mgr = image_mgr.clone();
            tokio::task::spawn_blocking(move || mgr.refresh_register_images()).await?
        }
    };

    // Re-discovered per connection, not once at boot: an updater that starts
    // after the agent must not leave the host reporting updater_present=false
    // forever. Offloaded because it shells out to docker. The recovery actor gets
    // `ACTOR_REGISTER_BUDGET` in all (here and in the console read below): a dark one
    // never holds the dial, and the readiness refresh reports it once it answers.
    let actor_deadline = Instant::now() + crate::buildinfo::ACTOR_REGISTER_BUDGET;
    let actor_socket = release_mgr.actor_socket().map(std::path::Path::to_path_buf);
    let (install, actor_dark) = match &reused {
        Some(prep) => (prep.install.clone(), prep.actor_dark),
        None => {
            offload_probe(move || {
                let runtime = ContainerRuntime::from_env();
                crate::buildinfo::discover_observed(
                    &runtime,
                    actor_socket.as_deref(),
                    crate::buildinfo::ACTOR_REGISTER_BUDGET,
                )
            })
            .await
        }
    };
    crate::buildinfo::set_install_facts(install.clone());
    // Before the first `capacity`, which carries `console_capabilities.access`.
    let console_access = sessions.mgr.console_access.clone();
    console_access.set_engine_mode(install.engine.engine_mode.as_deref());
    crate::ddc::set_rootless(install.engine.engine_mode.as_deref() == Some("rootless"));
    let mut console_access_rx = console_access.owned().then(|| console_access.subscribe());
    // A read that outlasts the budget finishes on its own thread; its change wakes
    // `console_access_rx`, which re-sends `capacity`.
    let console_read = reused.is_none().then(|| {
        let ca = console_access.clone();
        tokio::spawn(async move {
            let read = tokio::task::spawn_blocking(move || {
                ca.refresh();
                ca.watch_if_applying();
            });
            if let Err(e) = read.await {
                warn!(
                    token = "register-console-read-failed",
                    "the console access read failed: {e}"
                );
            }
        })
    });
    if let Some(console_read) = console_read {
        if tokio::time::timeout_at(actor_deadline.into(), console_read)
            .await
            .is_err()
        {
            // `capacity` carries `access`, and an absent one clears the control plane's stored
            // state (agent-api.md): say what is known until the read lands.
            console_access.publish_known();
        }
    }

    if actor_dark && reused.is_none() {
        warn!(
            token = "register-actor-dark",
            "the recovery actor gave no usable status within {:?}: registering without \
             waiting for it; it is reported once it answers",
            crate::buildinfo::ACTOR_REGISTER_BUDGET
        );
    }
    // Kept until the dial succeeds; a reused prep keeps its own age, so reuse cannot
    // stretch the TTL. #1558: a freshly prepared one is stamped when it FINISHES, not
    // when it starts — a preparation slower than REGISTER_PREP_TTL would otherwise be
    // born stale and never reused by the next attempt.
    let prep_finished = Instant::now();
    sessions.register_prep = Some(RegisterPrep {
        at: reused.as_ref().map_or(prep_finished, |p| p.at),
        install: install.clone(),
        actor_dark,
    });
    let prep = prep_started.elapsed();
    // Only a dark actor's share is taken out: one that answers `/v1/status` but is slow on
    // `/v1/console` leaves up to the budget of its wait in here, so `register-prep-slow` can
    // still name the runtime for it.
    let runtime_prep = if actor_dark {
        prep.saturating_sub(crate::buildinfo::ACTOR_REGISTER_BUDGET)
    } else {
        prep
    };
    if register_prep_over_budget(runtime_prep) {
        warn!(
            token = "register-prep-slow",
            elapsed_ms = runtime_prep.as_millis() as u64,
            "register preparation (image reconcile + install probe against the container \
             runtime) took {runtime_prep:?} — the container runtime is answering slowly; \
             registration still proceeds, but sessions on this host will feel it"
        );
    }

    let (mut tx, mut rx) = dial(cfg).await?;
    sessions.register_prep = None;

    // Attach this connection's upstream channel to the process-wide ImageManager.
    // Attaching also flushes every op-free record's current state (terminal states
    // reached while disconnected, plus a reconnect resync). The guard detaches on
    // every exit path; a pull that outlives the connection is re-delivered on the
    // next attach.
    let (image_tx, image_rx) = mpsc::channel::<AgentMsg>(64);
    // `Option`-wrapped for `recv_or_disabled`.
    let mut image_rx = Some(image_rx);
    let _image_upstream_guard = image_mgr.attach_upstream(image_tx);

    // Same shape for `release_state`. Attaching re-emits the current state of every
    // updater result file still present, which is how an apply that destroyed the
    // previous agent still gets reported (agent-api.md `release_state`).
    let (release_tx, release_rx) = mpsc::channel::<AgentMsg>(16);
    let mut release_rx = Some(release_rx);
    let _release_upstream_guard = release_mgr.attach_upstream(release_tx);

    // --- Steps 1 and 2: send register, receive registered ---
    let (
        host_id,
        heartbeat_interval_ms,
        policy_identity,
        policy_groups,
        lifecycle_v1,
        idle_reap_stopping,
        media_v1,
    ) = register_and_await_registered(
        cfg,
        &mut tx,
        &mut rx,
        register_message(
            cfg,
            prefer_enrollment_token,
            images,
            &install,
            sessions.mgr.home_cleanup.is_some(),
            true,
            Some(image_mgr),
        )?,
    )
    .await?;
    let path = std::path::PathBuf::from(format!("{}.policy.json", cfg.node_secret_path));
    let advertised = crate::policy::PolicyAgent::advertised_groups(&path);
    let mut baseline = crate::session::settings::RuntimeSettings::baseline();
    seed_nvidia_lib32(&mut baseline, nvidia_lib32_probed);
    sessions.mgr.deployment_baseline = baseline.clone();
    sessions.mgr.runtime_settings = baseline;
    let (boot, connection) = policy_identity.clone().unwrap_or_default();
    let mut policy = crate::policy::PolicyAgent::open(
        path,
        host_id.clone(),
        boot,
        connection.clone(),
        &mut sessions.mgr.runtime_settings,
    )?;
    if let Some(groups) = &policy_groups {
        if let Err(code) = policy.confirm_groups(&advertised, groups) {
            send(
                &mut tx,
                &AgentMsg::ConfigPolicyFeatureError {
                    code,
                    group: None,
                    connection_incarnation: connection,
                },
            )
            .await?;
            anyhow::bail!("RH05 ownership echo invalid");
        }
    }
    sessions.mgr.policy_ready_unless_uncertain =
        policy_identity.is_none() && !policy.has_sticky_ownership();
    sessions.mgr.policy_session_ready =
        sessions.mgr.policy_ready_unless_uncertain && !policy.has_uncertain_restart();
    sessions.mgr.policy_accepted_groups = policy_groups;
    sessions.mgr.policy_delivery_ack = None;
    sessions.mgr.policy_inventory_complete = false;
    sessions.mgr.policy_agent = Some(policy);
    // #1771: the snapshots go out after `capacity`, the handshake's next message.
    let mut lifecycle_resend = sessions.mgr.lifecycle_connected(lifecycle_v1);
    sessions.mgr.idle_reap_stopping = idle_reap_stopping;
    let (clients, client_rx) = sessions
        .mgr
        .media_clients_connected(media_v1, crate::webtransport::registry().as_deref());
    lifecycle_resend.extend(clients);
    let mut client_rx = Some(client_rx);
    health.set_connected(true);
    // #128: the control plane is back, so the sessions held across the outage are
    // safe. Disarmed HERE rather than at the top of the reconnect loop: doing it
    // there ran before each connection ATTEMPT, so every failed retry re-armed a
    // fresh 90 s and a control plane that never returned never stopped anything.
    sessions.registered_this_connection = true;
    if let Some(t) = sessions.grace_timer.take() {
        // is_finished() distinguishes "we beat the deadline" from "we did not".
        // Aborting a completed task is a no-op, so without this check a control
        // plane returning at 91 s logged `session-grace-expired` and then
        // `session-grace-cleared` while the sessions were being torn down --
        // exactly the pair a live gate reads to decide whether this works.
        if t.is_finished() {
            warn!(
                token = "session-grace-missed",
                "control plane returned AFTER the grace window; the held sessions were already stopped"
            );
        } else {
            t.abort();
            info!(
                token = "session-grace-cleared",
                "control plane returned within the grace window; held sessions continue"
            );
        }
    }
    // Clear the failure streak before a stale count can flip /health unhealthy.
    health.record_registered();

    // --- Step 3: send capacity ---
    let mut cap = offload_probe(detect_capacity_blocking).await;
    info!(
        "detected capacity: {} cores, {} MB RAM, {} GPU(s)",
        cap.host.cpu_cores,
        cap.host.mem_mb,
        cap.gpus.len()
    );
    for g in &cap.gpus {
        info!(
            "  GPU {}: {} {} — {} MB VRAM, {} encode slots",
            g.index, g.vendor, g.model, g.vram_mb_total, g.encode_slots_total
        );
    }
    if let Some(storage) = &cap.host.storage {
        for v in storage {
            info!(
                "  storage {}: {} — {} MB total, {} MB available",
                v.label, v.path, v.total_mb, v.available_mb
            );
        }
    }
    info!(
        "console capabilities: {} connector(s), {} input device(s)",
        cap.console.connectors.len(),
        cap.console.input_devices.len()
    );
    let gpu_inventory = cap.gpus.clone();
    let vram_targets: Vec<VramTarget> = cap.vram_targets;
    // The env baseline with the startup-probed lib32 path seeded in, so the very first
    // capacity report already carries the auto-detected value. Matches what
    // `SessionManager::new` seeds; the first config_update re-sends the overlay view.
    let first_settings = sessions.mgr.runtime_settings.clone();
    // A host-probe result produced while disconnected: pure in-memory work, and it decides
    // the encoder everything below describes.
    while let Ok(update) = sessions.probe_updates.try_recv() {
        crate::host_probe::orchestrator::apply(
            &mut sessions.mgr.readiness,
            &mut sessions.mgr.codec_evidence,
            update,
        );
    }
    // Not yet `mgr`'s stack (`begin_connection` adopts it below), so built from the same
    // locals the first capacity message reports.
    let mut first_stack = CodecStack {
        agent_image: agent_image_identity,
        gpus: &gpu_inventory,
        settings: &first_settings,
        evidence: &sessions.mgr.codec_evidence,
        registry: false,
        layers: sessions.mgr.codec_layers,
    };
    let first_host_settings = first_stack.host_settings();
    // Probed once (the gst registry is process-stable) and reused in every capacity
    // re-send below.
    let nvidia_host = cap.gpus.iter().any(|g| g.vendor == "nvidia");
    let host_codec_report = {
        let settings = first_host_settings.clone();
        offload_probe(move || probe_host_codecs(&settings, nvidia_host)).await
    };
    first_stack.registry = host_codec_report.is_some();
    // Before the first capacity report, so before any assignment is handled.
    let preload = sessions.mgr.encoders_to_preload(&first_stack);
    preload_encoders(preload).await;
    // The host readiness check set: advisory only, reported and logged, never gating.
    // Every input is already paid for (the vendor read, the #375 lib32 probe, the
    // codec probe above), so nothing here re-probes or launches a container.
    let gpu_present = !cap.gpus.is_empty();
    let readiness_gpus = cap.gpus.clone();
    let readiness = {
        let lib32 = first_settings.nvidia_lib32_path.clone();
        let probed_codecs = host_codec_report.as_ref().map(|r| r.codecs.clone());
        let gpus = readiness_gpus.clone();
        offload_probe(move || {
            crate::readiness::probe(
                &crate::readiness::ProbeEnv::live(nvidia_host, &lib32)
                    .with_gpu_present(gpu_present)
                    .with_gpus(&gpus)
                    .with_codec_probe(probed_codecs.as_deref()),
            )
        })
        .await
    };
    crate::readiness::log_report(&readiness);
    sessions
        .mgr
        .readiness
        .refreshed(readiness.clone(), SystemTime::now());
    sessions.mgr.agent_image_identity = agent_image_identity.to_string();
    let first_gpu_codec_sets = gpu_codec_sets(&first_stack, &sessions.mgr.readiness);
    let first_codecs = Some(host_codecs_from_sets(&first_gpu_codec_sets));
    apply_gpu_codecs(&mut cap.gpus, &first_gpu_codec_sets);
    let capacity_msg = AgentMsg::Capacity {
        transports: crate::webtransport::capacity(),
        compat_tools: crate::compat_tools::capacity(),
        source_preparation: None,
        deployment_settings: Some(sessions.mgr.deployment_baseline.deployment_map()),
        config_policy_accepted_groups: sessions.mgr.policy_accepted_groups.clone(),
        config_policy_legacy_map_applied_id: None,
        host: cap.host,
        gpus: cap.gpus,
        gpu_detection: cap.gpu_detection,
        gpu_detection_reason: cap.gpu_detection_reason,
        console_capabilities: Some(cap.console),
        effective_settings: Some(capacity_effective_settings(&first_host_settings)),
        codecs: first_codecs,
        codec_throughput: advertised_codec_throughput(&host_codec_report),
        readiness: Some(first_stack.readiness(&sessions.mgr.readiness)),
    };
    send(&mut tx, &capacity_msg).await?;
    info!("capacity report sent");
    // Amendment 59 via 106: ahead of any report a fresh build waiting on them makes.
    for proof in sessions.mgr.undelivered_proofs() {
        send(&mut tx, &proof).await?;
        sessions.mgr.proof_delivered(&proof, &sessions.evt_tx);
    }
    for msg in lifecycle_resend {
        send(&mut tx, &msg).await?;
    }
    if let Some(ledger) = sessions.mgr.home_cleanup.as_mut() {
        for session_id in ledger.take_recovered() {
            let lifecycle_v1 = sessions.mgr.lifecycle_v1;
            send(&mut tx, &recovered_terminal(&session_id, lifecycle_v1)).await?;
        }
    }

    // Sent first on purpose: the card carries the remediation, and the gate below may end
    // the process a few seconds later.
    boot_sanity_gate(&readiness, gpu_present).await;

    // CM-06/07: re-send capacity on a debounced console hotplug so the control plane's
    // connector-diff auto-start/stop sees it promptly. Spawned after `registered`; the
    // guard's Drop stops the thread on every disconnect path, so it never survives
    // into a reconnect.
    let (hotplug_tx, hotplug_rx) = mpsc::channel::<String>(1);
    // `Option`-wrapped for `recv_or_disabled`.
    let mut hotplug_rx = Some(hotplug_rx);
    let _hotplug_guard = ConsoleHotplugWatcher::spawn(hotplug_tx);

    // --- Step 4: lifecycle loop ---
    let interval = Duration::from_millis(heartbeat_interval_ms);
    let mut hb_timer = tokio::time::interval(interval);
    hb_timer.tick().await; // discard the immediate first tick

    // #128: the session map, its channels and the home refs OUTLIVE this
    // connection, so sessions survive a control-plane restart. Everything scoped
    // to one connection is reset here instead of by the struct being rebuilt.
    let HostSessions {
        mgr,
        evt_tx,
        evt_rx,
        diagnostic_tx,
        diagnostic_rx,
        diagnostic_dropped_interval,
        diagnostic_dropped_total,
        probe_updates,
        registered_this_connection: _,
        grace_timer: _,
        register_prep: _,
    } = sessions;
    mgr.begin_connection(gpu_inventory, vram_targets);
    // Amendment 111 H11: dropped on every way out of this function, which ends each
    // binding that names this connection and each report not yet written to it.
    let connection_up = Arc::new(());
    mgr.connection = Arc::downgrade(&connection_up);
    // #175: home refs mounted by live sessions. The GC reaper consults it so it
    // can never reap a backing store an active session is using. Hoisted with the
    // map: a fresh set would let the next connection's GC reap a home a surviving
    // session still has mounted.
    let live_refs: LiveRefs = mgr.live_refs.clone();
    // Cached with the encoder it was probed for, so capacity re-sends reuse it unless
    // a config_update flips the effective encoder and marks it stale.
    mgr.host_codec_report = host_codec_report.clone();
    mgr.probed_encoder = Some(first_host_settings.encoder);

    // #488: the golden-home warm-up. Scheduled by the control plane and claimed over
    // the additive `/v1/agent/jobs/*` HTTP pull, so `protocol/agent-api.md` is
    // untouched. Registered EVEN WHEN THE FEATURE IS OFF: the runner then reports
    // `skipped` with a reason, so "not configured" and "nothing to do" stay
    // distinguishable, and the gate collaborators stay wired either way.
    let warmup_store = crate::session::warmup::resolve_store(&mgr.runtime_settings.home_root);
    let warmup_activity = Arc::new(crate::session::warmup::HostActivity::new());
    let warmup_control = Arc::new(crate::session::warmup::WarmupControl::new());
    image_mgr.track_warmup_control(&warmup_control);
    if let Some(handle) = mgr.probe_handle.clone() {
        // A probe's own release fires this too; the scheduler ignores it when
        // nothing waits on the gate.
        warmup_control.set_release_listener(move || handle.encode_gate_freed());
    }
    let source_policy = crate::source_policy::SourcePolicy::new(
        &mgr.runtime_settings.home_root,
        warmup_control.clone(),
        image_mgr.clone(),
    );
    let _source_policy_guard = crate::source_policy::ConnectionGuard(source_policy.clone());
    mgr.source_policy = Some(source_policy.clone());
    let warmup_runner = crate::session::warmup::WarmupJobRunner::new(
        crate::session::warmup::WarmupConfig::from_env(),
        warmup_store.clone(),
        Arc::new(crate::session::warmup::host::AgentWarmupHost::new(
            ContainerRuntime::from_env(),
            mgr.warmup_settings.clone(),
        )),
        warmup_control.clone(),
        warmup_activity.clone(),
        app_uid_gid(),
    )
    .with_policy(source_policy.clone());
    mgr.warmup_activity = Some(warmup_activity);
    mgr.warmup_control = Some(warmup_control.clone());
    mgr.note_session_count();
    // Outside the registration handshake window (it closed with the capacity
    // message sent above) and after `warmup_control` is set, so a `Start` the
    // orchestrator issues right away sees this connection's real gate.
    mgr.set_probe_context();
    if let Some(handle) = mgr.probe_handle.clone() {
        let inputs = probe_inputs(mgr);
        mgr.notified_probe_inputs = Some(inputs.clone());
        handle.registered(inputs);
    }
    // The one image-lifecycle duty that stayed agent-side: drop a template whose image
    // was uninstalled. Detached on disconnect (the ImageManager is process-wide); the
    // guard also aborts a warm-up that would otherwise outlive its connection (#489).
    image_mgr.set_lifecycle_observer(Some(source_policy));
    let _warmup_guard =
        crate::session::warmup::WarmupConnectionGuard::new(warmup_control, image_mgr.clone());
    // Tracks the reservation across heartbeats so a flip triggers exactly one
    // capacity re-send.
    let mut last_warmup_reserved = false;
    let mut last_source_report: Option<serde_json::Value> = None;
    // Device-lost failures across sessions on this connection: ≥2 within
    // GPU_GLOBAL_WINDOW escalate to a GPU-global drain+restart; one stays per-session.
    let mut gpu_fault = GpuGlobalFaultDetector::default();
    // `host.xid` / `host.gpu_fault`: the kernel ring-buffer tailer, on its own thread
    // off the media path. `spawn` returns `None` and drops `tx` when `/dev/kmsg` is
    // unreadable (the container default) — the busy-spin path `recv_or_disabled` fixes.
    let (gpu_fault_tx, gpu_fault_rx) = mpsc::unbounded_channel::<crate::gpu_kmsg::GpuFault>();
    let mut gpu_fault_rx = Some(gpu_fault_rx);
    let _gpu_kmsg_thread = crate::gpu_kmsg::spawn(gpu_fault_tx);

    // Steam library discovery: the ACF manifest scanner. Per-connection lifetime
    // (aborted by `_library_scan_guard`'s Drop), node_secret auth, never fatal to the
    // agent. The agent never learns a user — it walks a path the control plane gives
    // it and reports the manifests it finds.
    let _library_scan_guard = match current_node_secret(cfg).map(|s| cp_client(cfg, s)) {
        Some(Ok(cp)) => Some(spawn_library_scanner(cp)),
        Some(Err(e)) => {
            warn!(
                token = "library-scan-client-unavailable",
                "library-scan: {e} — skipping library scanner this connection"
            );
            None
        }
        None => {
            warn!(
                token = "library-scan-no-secret",
                "library-scan: no node_secret available — skipping library scanner this connection"
            );
            None
        }
    };

    // The generic job poller: claims control-plane-scheduled runs for this host and
    // dispatches each to a registered `JobRunner`. Same posture as the scanner above.
    // Two runners are registered (`template.warmup`, `home.gc`), both host-scoped with
    // their schedules in the control plane's `jobs` table; adding a third is a
    // `register` here plus a `Definition` there. Runners are built before the poller
    // because an empty registry spawns no task at all.
    let _job_poller_guard = match current_node_secret(cfg).map(|s| cp_client(cfg, s)) {
        Some(Err(e)) => {
            warn!(
                token = "job-poller-client-unavailable",
                "job: {e} — skipping the job poller this connection"
            );
            None
        }
        Some(Ok(cp)) => {
            let mut registry = crate::jobs::JobRegistry::new();
            registry.register(Arc::new(warmup_runner.with_publish_client(cp.clone())));
            registry.register(std::sync::Arc::new(
                crate::session::gc::HomeGcJobRunner::new(cp.clone(), live_refs.clone()),
            ));
            if let Some(runner) = crate::compat_tools::runner() {
                registry.register(Arc::new(runner));
            }
            crate::jobs::spawn_job_poller(cp, std::sync::Arc::new(registry))
        }
        None => {
            warn!(
                token = "job-poller-no-secret",
                "job: no node_secret available — skipping the job poller this connection \
                 (template.warmup and home.gc will not run)"
            );
            None
        }
    };

    // Readiness observes filesystem and provisioning state, which can change while
    // connected. Keep probes off the WebSocket loop and allow only one in flight.
    let mut readiness_timer = tokio::time::interval(READINESS_REFRESH_INTERVAL);
    readiness_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (readiness_tx, mut readiness_rx) = tokio::sync::mpsc::channel(1);
    let mut readiness_busy = false;

    let runner_exit_wake = mgr.runner_exit_wake.clone();

    loop {
        if policy_identity.is_some()
            && !mgr.policy_seed_reconnect_used
            && mgr.policy_delivery_ack.is_some()
            && mgr
                .policy_agent
                .as_ref()
                .is_some_and(|agent| agent.has_seed() && agent.has_unadvertised_groups(&advertised))
            && mgr.pending.is_empty()
            && mgr.running.is_empty()
            && !mgr.warmup_reserved()
        {
            mgr.policy_seed_reconnect_used = true;
            return Err(PolicySeedReconnect.into());
        }
        let restream_due = mgr.next_restream_deadline();
        let home_terminal_due = mgr.next_pending_home_terminal_retry();
        tokio::select! {
            _ = restream_timer(restream_due) => {
                mgr.expire_restreams(Instant::now(), evt_tx, diagnostic_tx);
            }
            _ = runner_exit_wake.notified() => {
                for proof in mgr.flush_pending_home_terminals() {
                    send(&mut tx, &proof).await?;
                    mgr.proof_delivered(&proof, evt_tx);
                }
            }
            _ = pending_home_terminal_timer(home_terminal_due) => {
                for proof in mgr.flush_pending_home_terminals_due(Instant::now()) {
                    send(&mut tx, &proof).await?;
                    mgr.proof_delivered(&proof, evt_tx);
                }
            }
            _ = readiness_timer.tick(), if !readiness_busy => {
                readiness_busy = true;
                let sender = readiness_tx.clone();
                let lib32 = mgr.runtime_settings.nvidia_lib32_path.clone();
                let codecs = mgr.host_codec_report.as_ref().map(|r| r.codecs.clone());
                let gpus = readiness_gpus.clone();
                tokio::spawn(run_readiness_refresh(
                    move || crate::readiness::probe(
                        &crate::readiness::ProbeEnv::live(nvidia_host, &lib32)
                            .with_gpu_present(gpu_present)
                            .with_gpus(&gpus)
                            .with_codec_probe(codecs.as_deref()),
                    ),
                    READINESS_REFRESH_DEADLINE,
                    sender,
                ));
            }
            Some(refresh) = readiness_rx.recv() => {
                match refresh {
                    ReadinessRefresh::Done(Ok(checks)) => {
                        readiness_busy = false;
                        mgr.readiness.refreshed(checks, SystemTime::now());
                        if crate::buildinfo::owned_identity_changed() {
                            info!(token = "owned-identity-redial", "the recovery actor now reports a different identity (actor, seed or whether it answers); reconnecting so register carries it");
                            return Err(ActorIdentityReconnect.into());
                        }
                    }
                    ReadinessRefresh::Done(Err(error)) => {
                        readiness_busy = false;
                        warn!(token = "readiness-refresh-failed", "host readiness refresh failed: {error}");
                        mgr.readiness.refresh_failed();
                    }
                    // Still busy: `Done` follows when the probe ends.
                    ReadinessRefresh::Overdue => {
                        warn!(token = "readiness-refresh-overdue", "host readiness refresh is past its {} s deadline and still running", READINESS_REFRESH_DEADLINE.as_secs());
                        mgr.readiness.refresh_failed();
                    }
                }
                send_fresh_capacity(&mut tx, &mut *mgr).await?;
            }

            _ = hb_timer.tick() => {
                image_mgr.flush_terminal_states();
                image_mgr.maybe_refresh_version_inventory();
                let ts_unix_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                // #383: this tick's live-VRAM sample never blocks the heartbeat —
                // single-flighted so a hung sampler is not re-entered, and bounded by
                // killing the `nvidia-smi` fork. The heartbeat attaches whatever the
                // cache already holds; it never awaits a fresh sample.
                mgr.vram_cache.spawn_tick(mgr.vram_targets.clone());
                let gpu_vram = mgr.vram_cache.read();
                // Reconcile BEFORE running_ids/drain_metrics, so a session whose runner
                // died without a terminal event is neither reported live nor drained.
                for reaped in mgr.reconcile(
                    Instant::now(),
                    RUNNER_REAP_GRACE,
                    PENDING_ASSIGNMENT_TTL,
                    evt_tx,
                    diagnostic_tx,
                ) {
                    send(&mut tx, &reaped).await?;
                    mgr.proof_delivered(&reaped, evt_tx);
                }
                mgr.expire_restreams(Instant::now(), evt_tx, diagnostic_tx);
                let running = mgr.running_ids();
                let running_count = running.len();
                let hb = AgentMsg::Heartbeat {
                    running_sessions: running,
                    ts_unix_ms,
                    gpu_vram,
                };
                send(&mut tx, &hb).await?;
                debug!("heartbeat sent (host={host_id}, running={})", running_count);
                // P4-03: one session_metrics per running session, same cadence.
                for m in mgr.drain_metrics(ts_unix_ms) {
                    send(&mut tx, &m).await?;
                }
                // The reservation is taken and released by the warm-up thread, which
                // cannot send on this socket, so the heartbeat notices the flip. A
                // report one beat late costs nothing — the gate is what serializes.
                let source_report = mgr.source_policy.as_ref().and_then(|p| p.report());
                if source_report != last_source_report {
                    last_source_report = source_report;
                    send_fresh_capacity(&mut tx, &mut *mgr).await?;
                }
                if mgr.warmup_reserved() != last_warmup_reserved {
                    last_warmup_reserved = mgr.warmup_reserved();
                    send_fresh_capacity(&mut tx, &mut *mgr).await?;
                    info!(
                        "re-sent capacity: warm-up encode-slot reservation {}",
                        if last_warmup_reserved { "taken" } else { "released" }
                    );
                }
                let dropped = diagnostic_dropped_interval.swap(0, Ordering::Relaxed);
                if dropped > 0 {
                    let dropped_total = diagnostic_dropped_total.load(Ordering::Relaxed);
                    warn!(
                        token = "diagnostic-lane-dropped",dropped, dropped_total, "bounded diagnostic event lane dropped trace events since last heartbeat");
                }
            }
            inbound = rx.next() => {
                match inbound {
                    Some(Ok(Message::Text(raw))) => {
                        let ctrl: ControlMsg = match serde_json::from_str(&raw) {
                            Ok(c) => c,
                            Err(e) => { warn!(
                                token = "control-message-malformed","malformed control message: {e} (raw={raw})"); continue; }
                        };
                        // Handled here, not in handle_control, so the ack flushes before
                        // the process exits. The restart policy brings us back.
                        if let ControlMsg::Restart { id } = &ctrl {
                            if mgr.policy_agent.as_ref().is_some_and(|policy| policy.has_open_restart()) {
                                send(&mut tx, &AgentMsg::Ack { id: id.clone(), ok: false,
                                    error: Some("attempt_conflict".into()) }).await?;
                                continue;
                            }
                            info!("restart requested (cmd {id}); acking then exiting for config reload");
                            let reply = AgentMsg::Ack { id: id.clone(), ok: true, error: None };
                            let _ = send(&mut tx, &reply).await;
                            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                            crate::restart::exit_now(0);
                        }
                        // A config_update changes the reported effective settings; check
                        // before handle_control consumes ctrl.
                        let was_config_update = matches!(ctrl, ControlMsg::ConfigUpdate { .. });
                        if let Some(reply) = mgr.handle_control(ctrl, evt_tx, diagnostic_tx) {
                            let restart_accepted = matches!(&reply, AgentMsg::ConfigPolicyState {
                                scope, phase, ..
                            } if scope == "restart" && phase == "awaiting_startup");
                            let restart_requires_reconcile = matches!(&reply, AgentMsg::ConfigPolicyState {
                                scope, phase, ..
                            } if scope == "restart" && phase == "accepted");
                            let journal_uncertain = matches!(&reply, AgentMsg::ConfigPolicyState {
                                scope, phase, error, ..
                            } if scope == "restart" && phase == "failed" && error.as_deref() == Some("journal_write_failed"));
                            let reply_result = send_control_reply(&mut tx, &mut *mgr, reply).await;
                            if journal_uncertain {
                                warn!(token = "policy-journal-write-uncertain", "journal write failed; restarting to reconcile durable execution before another offer");
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                                crate::restart::exit_now(1);
                            }
                            if restart_requires_reconcile {
                                warn!(token = "policy-accepted-reconcile", "restart attempt is durably accepted without an activation marker; restarting for bounded reconciliation");
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                                crate::restart::exit_now(1);
                            }
                            if restart_accepted {
                                info!(token = "policy-candidate-restart", "durable hardware candidate accepted; restarting for startup verification");
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                                crate::restart::exit_now(0);
                            }
                            reply_result?;
                        }
                        for report in std::mem::take(&mut mgr.home_cleanup_reports) {
                            send(&mut tx, &report).await?;
                            mgr.proof_delivered(&report, evt_tx);
                        }
                        if was_config_update {
                            // The overlay may have flipped the effective encoder live, so
                            // re-probe before re-sending capacity: a stale hosts.codecs
                            // either hides a codec or routes (say) an h265 session to a
                            // host whose live encoder cannot produce it, which fails it.
                            if mgr.host_codecs_stale() {
                                refresh_encoder_plan(&mut *mgr).await;
                            }
                            let cap = offload_probe(detect_capacity_blocking).await;
                            mgr.adopt_inventory(cap.gpus.clone(), cap.vram_targets);
                            // A `config_update` can move the encoder/render node/GPU set a
                            // probe result depended on.
                            mgr.notify_probe_inputs();
                            // Reported-copy only — see `send_fresh_capacity`.
                            let mut cap_gpus = cap.gpus;
                            crate::session::warmup::apply_encode_slot_reservation(
                                &mut cap_gpus,
                                mgr.warmup_reserved(),
                            );
                            let gpu_sets = mgr.gpu_codec_sets();
                            apply_gpu_codecs(&mut cap_gpus, &gpu_sets);
                            let capacity_msg = AgentMsg::Capacity {
            transports: crate::webtransport::capacity(),
            compat_tools: crate::compat_tools::capacity(),
            deployment_settings: Some(mgr.deployment_baseline.deployment_map()),
            config_policy_accepted_groups: mgr.policy_accepted_groups.clone(),
            config_policy_legacy_map_applied_id: mgr.policy_delivery_ack.clone(),

            source_preparation: mgr.source_policy.as_ref().and_then(|p| p.report()),
                                host: cap.host,
                                gpus: cap_gpus,
                                gpu_detection: cap.gpu_detection,
                                gpu_detection_reason: cap.gpu_detection_reason,
                                console_capabilities: Some(cap.console),
                                effective_settings: Some(capacity_effective_settings(&mgr.codec_stack().host_settings())),
                                codecs: Some(host_codecs_from_sets(&gpu_sets)),
                                codec_throughput: advertised_codec_throughput(&mgr.host_codec_report),
                                readiness: Some(mgr.codec_stack().readiness(&mgr.readiness)),
                            };
                            send(&mut tx, &capacity_msg).await?;
                            info!("re-sent capacity after config_update (fresh effective_settings)");
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        anyhow::bail!("control-plane WebSocket closed");
                    }
                    Some(Ok(_)) => {} // ignore binary / ping / pong
                    Some(Err(e)) => return Err(e.into()),
                }
            }
            hp = recv_or_disabled(&mut hotplug_rx) => {
                // Also fires on the watcher's debounced storage-delta tick, reused
                // rather than adding a second poll thread. `None` means the watcher's
                // sender is gone: disable the arm (see `recv_or_disabled`).
                let Some(reason) = hp else {
                    error!(
                        token = "hotplug-channel-closed",
                        "hotplug sender dropped unexpectedly; disabling console hotplug \
                         capacity refresh for the rest of this connection"
                    );
                    hotplug_rx = None;
                    continue;
                };
                {
                    let cap = offload_probe(detect_capacity_blocking).await;
                    mgr.adopt_inventory(cap.gpus.clone(), cap.vram_targets);
                    // A hotplug can change the GPU set a probe result depended on.
                    mgr.notify_probe_inputs();
                    info!(
                        "console hotplug: {reason}; re-sending capacity ({} connector(s), {} input device(s))",
                        cap.console.connectors.len(),
                        cap.console.input_devices.len()
                    );
                    // Reported-copy only — see `send_fresh_capacity`.
                    let mut cap_gpus = cap.gpus;
                    crate::session::warmup::apply_encode_slot_reservation(
                        &mut cap_gpus,
                        mgr.warmup_reserved(),
                    );
                    let gpu_sets = mgr.gpu_codec_sets();
                    apply_gpu_codecs(&mut cap_gpus, &gpu_sets);
                    let capacity_msg = AgentMsg::Capacity {
            transports: crate::webtransport::capacity(),
            compat_tools: crate::compat_tools::capacity(),
            deployment_settings: Some(mgr.deployment_baseline.deployment_map()),
            config_policy_accepted_groups: mgr.policy_accepted_groups.clone(),
            config_policy_legacy_map_applied_id: mgr.policy_delivery_ack.clone(),

            source_preparation: mgr.source_policy.as_ref().and_then(|p| p.report()),
                        host: cap.host,
                        gpus: cap_gpus,
                        gpu_detection: cap.gpu_detection,
                        gpu_detection_reason: cap.gpu_detection_reason,
                        console_capabilities: Some(cap.console),
                        effective_settings: Some(capacity_effective_settings(&mgr.codec_stack().host_settings())),
                        codecs: Some(host_codecs_from_sets(&gpu_sets)),
                        codec_throughput: advertised_codec_throughput(&mgr.host_codec_report),
                        readiness: Some(mgr.codec_stack().readiness(&mgr.readiness)),
                    };
                    send(&mut tx, &capacity_msg).await?;
                }
            }
            _ = crate::compat_tools::changed().notified() => {
                info!("compat tools changed; re-sending capacity");
                send_fresh_capacity(&mut tx, &mut *mgr).await?;
            }
            report = recv_or_disabled_unbounded(&mut client_rx) => {
                // Closed from the start when the control plane did not echo `media_client_v1`.
                let Some(report) = report else {
                    client_rx = None;
                    continue;
                };
                send(&mut tx, &media_client(report)).await?;
            }
            changed = recv_or_disabled(&mut console_access_rx) => {
                if changed.is_none() {
                    console_access_rx = None;
                    continue;
                }
                info!("console access changed; re-sending capacity");
                send_fresh_capacity(&mut tx, &mut *mgr).await?;
            }
            evt = recv_or_disabled(&mut *evt_rx) => {
                // `None` means every sender is gone — disable the arm.
                let Some((session_id, event)) = evt else {
                    error!(
                        token = "evt-channel-closed",
                        "session-event sender dropped unexpectedly; disabling session-event \
                         handling for the rest of this connection"
                    );
                    *evt_rx = None;
                    continue;
                };
                let session_id = mgr.label(&session_id);
                let event = match event {
                    SessionEvent::Restreamed(result) => {
                        mgr.restreamed(&session_id, result, evt_tx, diagnostic_tx);
                        continue;
                    }
                    other => other,
                };
                let terminal = matches!(
                    &event,
                    SessionEvent::Stopped { .. }
                        | SessionEvent::Failed(_)
                        | SessionEvent::AppFailed { .. }
                );
                // A held runtime's end is its release, not a session failure.
                let live = mgr.running.get(&session_id).is_none_or(|h| h.live());
                // After `live`: a lost device mid-restream still counts toward the GPU fault.
                if terminal {
                    mgr.runtime_ended_mid_restream(&session_id, evt_tx, diagnostic_tx);
                }
                // Classify for the GPU-global detector BEFORE `relay` consumes the event. A
                // pre-session device-open failure is GPU-global at once; a DEVICE_LOST only
                // once ≥2 land in the window.
                let gpu_global = live
                    && match &event {
                        SessionEvent::Failed(reason)
                            if vulkan_fault::reason_is_device_open_failed(reason) =>
                        {
                            true
                        }
                        SessionEvent::Failed(reason)
                            if vulkan_fault::reason_is_device_lost(reason) =>
                        {
                            gpu_fault.record_device_lost(Instant::now())
                        }
                        _ => false,
                    };
                // Which host probes could explain this, and the GPU it ran on — captured
                // before `relay` drops the `running` entry.
                let launch_failure = launch_failure(&event).filter(|_| live);
                let failed_on = mgr
                    .running
                    .get(&session_id)
                    .map(|h| (h.gpu_index, h.codec));
                let msgs = send_report(
                    &mut tx,
                    &mut *mgr,
                    &mut *diagnostic_rx,
                    evt_tx,
                    &session_id,
                    event,
                )
                .await?;
                if terminal && msgs.iter().any(|m| matches!(m, AgentMsg::SessionState { .. })) {
                    // Console auto-start is level-triggered by capacity.
                    send_fresh_capacity(&mut tx, &mut *mgr).await?;
                    info!("re-sent capacity after a session ended, for console reconciliation");
                }
                if let (Some((reason, app_failed)), Some((gpu, codec))) =
                    (launch_failure, failed_on)
                {
                    let explains = host_probe::launch_failure::explains(&reason, app_failed);
                    if !explains.is_empty() {
                        if let Some(handle) = &mgr.probe_handle {
                            handle.launch_failed(gpu, explains, codec);
                        }
                    }
                }
                if gpu_global && !mgr.draining {
                    error!(
                        token = "gpu-fault-drain-started",
                        "GPU-global Vulkan fault detected (session {session_id}); \
                         draining sessions and restarting agent for a clean gst reset"
                    );
                    // The restart is the clean reset: `gst::init` is a process-wide `Once`.
                    // Arm the guarded exit BEFORE sending the drain reports so a failed send
                    // cannot prevent the restart.
                    start_gpu_global_drain(
                        &mut *mgr,
                        &mut tx,
                        vulkan_fault::GPU_GLOBAL_DRAIN_TIMEOUT,
                        |code| crate::restart::exit_now(code),
                    )
                    .await?;
                }
            }
            diagnostic = recv_or_disabled(&mut *diagnostic_rx) => {
                // `None` means every sender is gone — disable the arm.
                let Some((session_id, te)) = diagnostic else {
                    error!(
                        token = "diagnostic-channel-closed",
                        "diagnostic-event sender dropped unexpectedly; disabling diagnostic \
                         trace forwarding for the rest of this connection"
                    );
                    *diagnostic_rx = None;
                    continue;
                };
                // A held runtime's session has ended: its traces stop here.
                let Some(session_id) = mgr.trace_label(&session_id) else {
                    continue;
                };
                let msg = AgentMsg::SessionTraceEvent {
                    session_id,
                    ts_unix_ms: te.ts_unix_ms,
                    event: te.event.to_string(),
                    payload: te.payload,
                };
                send(&mut tx, &msg).await?;
            }
            // A kernel-reported GPU fault belongs to the host, not a session (the kernel
            // does not know whose work faulted), so it goes to every running session and
            // to none when there are none. Always on `tx`, never the bounded diagnostics
            // lane: an Xid must not be droppable.
            fault = recv_or_disabled_unbounded(&mut gpu_fault_rx) => {
                // `None` is EXPECTED whenever `/dev/kmsg` is unreadable (the container
                // default: `gpu_kmsg::spawn` drops `tx` immediately), hence info rather
                // than warn. Disable the arm either way.
                let Some(fault) = fault else {
                    info!(
                        token = "gpu-fault-channel-closed",
                        "gpu-fault sender gone (kmsg tailer not running); disabling the \
                         host.gpu_fault forwarding arm for the rest of this connection"
                    );
                    gpu_fault_rx = None;
                    continue;
                };
                {
                    for session_id in mgr.running_ids() {
                        let msg = AgentMsg::SessionTraceEvent {
                            session_id,
                            ts_unix_ms: fault.payload["ts_unix_ms"].as_i64().unwrap_or_default(),
                            event: fault.event.to_string(),
                            payload: fault.payload.clone(),
                        };
                        send(&mut tx, &msg).await?;
                    }
                }
            }
            // `image_state` emissions from the ImageManager's pull/remove threads.
            img = recv_or_disabled(&mut image_rx) => {
                // `None` means every sender is gone — disable the arm.
                let Some(msg) = img else {
                    error!(
                        token = "image-channel-closed",
                        "image-state sender dropped unexpectedly; disabling image-state \
                         forwarding for the rest of this connection"
                    );
                    image_rx = None;
                    continue;
                };
                send(&mut tx, &msg).await?;
            }
            // `release_state` emissions from the release poller thread.
            rel = recv_or_disabled(&mut release_rx) => {
                let Some(msg) = rel else {
                    error!(
                        token = "release-channel-closed",
                        "release-state sender dropped unexpectedly; disabling release-state \
                         forwarding for the rest of this connection"
                    );
                    release_rx = None;
                    continue;
                };
                send(&mut tx, &msg).await?;
                let terminal = matches!(&msg, AgentMsg::ReleaseState { state, .. } if state == "succeeded" || state == "failed");
                if terminal && release_mgr.take_redial() {
                    info!(token = "release-actor-redial", "this host's recovery actor was replaced; reconnecting so register carries its identity");
                    return Err(ActorIdentityReconnect.into());
                }
            }
            // A host probe concluded, was deferred, or its check went not-applicable /
            // forgotten. Applying is pure in-memory work; the result reaches the
            // control plane on the next capacity message, per spec #252.
            Some(update) = probe_updates.recv() => {
                let before = mgr.gpu_encoders();
                host_probe::orchestrator::apply(&mut mgr.readiness, &mut mgr.codec_evidence, update);
                if mgr.gpu_encoders() != before {
                    refresh_encoder_plan(&mut *mgr).await;
                }
                send_fresh_capacity(&mut tx, &mut *mgr).await?;
            }
        }
    }
}

/// Where trace events go (amendment 39): runtime id → session, and the held sessions whose
/// traces are dropped.
struct TraceRoutes {
    labels: HashMap<String, String>,
    held: HashSet<String>,
}

impl TraceRoutes {
    fn label(&self, runtime_id: &str) -> Option<String> {
        let id = self
            .labels
            .get(runtime_id)
            .cloned()
            .unwrap_or_else(|| runtime_id.to_string());
        (!self.held.contains(&id)).then_some(id)
    }
}

/// Send what one runner report puts on the wire, and return it.
///
/// The report is relayed before anything is sent: a failed send ends the connection, and a
/// terminal report `relay` had not seen by then would be gone instead of kept for the next one.
async fn send_report<S>(
    tx: &mut S,
    mgr: &mut SessionManager,
    diagnostic_rx: &mut Option<mpsc::Receiver<(String, crate::session::runner::TraceEvent)>>,
    evt_tx: &mpsc::Sender<(String, SessionEvent)>,
    session_id: &str,
    event: SessionEvent,
) -> anyhow::Result<Vec<AgentMsg>>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    // #503: get pending trace events out before the terminal state — the control plane drops
    // them afterwards. The held `stopped` is terminal for the session. Routed as they stood
    // before `relay`, which drops the session's label.
    let routes = matches!(
        &event,
        SessionEvent::Stopped { .. }
            | SessionEvent::Failed(_)
            | SessionEvent::AppFailed { .. }
            | SessionEvent::Held
    )
    .then(|| mgr.trace_routes());
    let msgs = mgr.relay(session_id, event);
    if let Some(routes) = routes {
        flush_pending_diagnostics(tx, diagnostic_rx, &routes).await?;
    }
    for msg in &msgs {
        send(tx, msg).await?;
        mgr.proof_delivered(msg, evt_tx);
    }
    Ok(msgs)
}

/// Drain every pending diagnostic trace event so it reaches the control plane BEFORE
/// a terminal `session_state` for the same session (#503).
///
/// The control plane drops an `agent_trace_event` whose session is no longer `running`
/// on this host (`agent-api.md`), so a trace emitted microseconds before the failure
/// that caused it loses the race and is never stored. Flushes the whole lane, not just
/// the caller's session — `audio.degraded` and `session.effective_media` share it.
async fn flush_pending_diagnostics<S>(
    tx: &mut S,
    // `None` when the `select!` arm already disabled itself: then there is nothing
    // pending and this is a no-op.
    diagnostic_rx: &mut Option<mpsc::Receiver<(String, crate::session::runner::TraceEvent)>>,
    // Amendment 39: the session a runtime's trace goes out under, if any.
    routes: &TraceRoutes,
) -> anyhow::Result<()>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let Some(rx) = diagnostic_rx else {
        return Ok(());
    };
    while let Ok((session_id, te)) = rx.try_recv() {
        let Some(session_id) = routes.label(&session_id) else {
            continue;
        };
        let msg = AgentMsg::SessionTraceEvent {
            session_id,
            ts_unix_ms: te.ts_unix_ms,
            event: te.event.to_string(),
            payload: te.payload,
        };
        send(tx, &msg).await?;
    }
    Ok(())
}

/// Tracks the agent's sessions: those prepared by `session_assign` (awaiting
/// start) and those started (with a stop flag + signaling channel). Owned by
/// the connection loop — no locking. On disconnect the manager drops; the
/// control plane reaps non-terminal sessions to failed (invariant #3).
/// Default grace window: how long running sessions are held after the control
/// plane goes away, before the agent gives up and stops them (#128).
///
/// 90 s covers the ~70 s a `docker compose up -d --force-recreate` of the
/// control plane takes. It must stay BELOW the control plane's own
/// `QUASAR_SESSION_GRACE_SECS` (120 s) minus this agent's maximum reconnect
/// backoff (30 s), or the control plane would terminalise sessions this agent is
/// still holding and about to re-report.
const DEFAULT_SESSION_GRACE_SECS: u64 = 90;

/// Reconnect backoff cap WHILE sessions are being held (#128).
///
/// The ordinary cap is 30 s, which ramps cumulative attempt times to
/// 1, 3, 7, 15, 31, 61, 91 s. A control plane back at ~70 s -- the measured
/// recreate -- would not be contacted until 91 s, one second after the grace
/// window stopped every session it was holding. Polling every 5 s while
/// sessions are at stake closes that gap; the cost is a handful of extra
/// connect attempts against a control plane that is coming back anyway.
const HELD_SESSION_BACKOFF_CAP: Duration = Duration::from_secs(5);

/// `QUASAR_SESSION_GRACE_SECS`, or the default. `0` disables the hold entirely,
/// restoring the pre-#128 behaviour of stopping every session the moment the
/// connection drops.
fn session_grace() -> Duration {
    session_grace_from(std::env::var("QUASAR_SESSION_GRACE_SECS").ok().as_deref())
}

/// Pure core of [`session_grace`]: `raw` is the `QUASAR_SESSION_GRACE_SECS` value as read
/// from env, `None` for unset.
fn session_grace_from(raw: Option<&str>) -> Duration {
    let secs = raw
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_SESSION_GRACE_SECS);
    Duration::from_secs(secs)
}

/// Session state that OUTLIVES a control-plane connection (#128).
///
/// Before this existed, `SessionManager` was built inside `connect_and_run` and
/// dropped with it, and its `Drop` stopped every session. A control-plane
/// restart therefore ended every stream on the host even though the media path
/// is agent-to-browser and needs nothing from the control plane while it is
/// away.
///
/// The channels move with the map, and that is not incidental: each runner
/// thread captures a CLONE of `evt_tx`/`diagnostic_tx` when it is spawned. Keep
/// the map but rebuild the channels and a survivor's terminal events go into a
/// dead channel, leaving a finished session wedged in `running` until the
/// reconcile sweep notices, reported with the wrong state. The dropped-event
/// counters move for the same reason: the survivors' senders hold clones of
/// those exact Arcs.
struct HostSessions {
    mgr: SessionManager,
    evt_tx: mpsc::Sender<(String, SessionEvent)>,
    /// `Option` for `recv_or_disabled`. The sender now lives here too, so the
    /// "sender gone, disable the arm" path can no longer fire in practice.
    evt_rx: Option<mpsc::Receiver<(String, SessionEvent)>>,
    diagnostic_tx: DiagnosticEventTx,
    diagnostic_rx: Option<mpsc::Receiver<(String, crate::session::runner::TraceEvent)>>,
    diagnostic_dropped_interval: Arc<AtomicU64>,
    diagnostic_dropped_total: Arc<AtomicU64>,
    /// True once a connection has registered. The reconnect ramp restarts from
    /// 1 s after a working connection drops, instead of resuming wherever the
    /// previous outage left it.
    registered_this_connection: bool,
    /// Armed at the FIRST disconnect and aborted only once a connection has
    /// registered. Deliberately not re-armed per reconnect attempt: doing that
    /// reset the window on every retry, so a control plane that never came back
    /// meant the sessions were held forever.
    grace_timer: Option<tokio::task::JoinHandle<()>>,
    /// Host-probe results. Process lifetime, like the orchestrator that feeds
    /// it — a result produced while disconnected is applied when the next
    /// connection's loop runs.
    probe_updates: mpsc::UnboundedReceiver<crate::host_probe::orchestrator::ReportUpdate>,
    /// The last register preparation, kept only while the attempt that made it died
    /// at the dial (#192). See [`RegisterPrep`].
    register_prep: Option<RegisterPrep>,
}

impl HostSessions {
    fn new(
        live_refs: LiveRefs,
        health: Arc<HealthState>,
        nvidia_lib32_probed: String,
        image_mgr: Arc<ImageManager>,
        release_mgr: Arc<ReleaseManager>,
    ) -> Self {
        let (evt_tx, evt_rx) = mpsc::channel::<(String, SessionEvent)>(CRITICAL_EVENT_CAPACITY);
        let (diagnostic_raw_tx, diagnostic_rx) = mpsc::channel(DIAGNOSTIC_EVENT_CAPACITY);
        let diagnostic_dropped_interval = Arc::new(AtomicU64::new(0));
        let diagnostic_dropped_total = Arc::new(AtomicU64::new(0));
        let diagnostic_tx = DiagnosticEventTx::new(
            diagnostic_raw_tx,
            diagnostic_dropped_interval.clone(),
            diagnostic_dropped_total.clone(),
        );
        let probe_runner = Arc::new(crate::host_probe::runner::HostProbeRunner::new());
        let (probe_handle, probe_updates) =
            crate::host_probe::orchestrator::spawn(probe_runner.clone());
        let mut mgr = SessionManager::new(
            live_refs,
            health,
            Vec::new(),
            Vec::new(),
            nvidia_lib32_probed,
            image_mgr,
            release_mgr,
        );
        mgr.probe_handle = Some(probe_handle);
        mgr.probe_runner = Some(probe_runner);
        Self {
            mgr,
            evt_tx,
            evt_rx: Some(evt_rx),
            diagnostic_tx,
            diagnostic_rx: Some(diagnostic_rx),
            diagnostic_dropped_interval,
            diagnostic_dropped_total,
            probe_updates,
            registered_this_connection: false,
            grace_timer: None,
            register_prep: None,
        }
    }

    /// Every running session's stop flag, for the grace-window timer.
    fn stop_flags(&self) -> Vec<Arc<AtomicBool>> {
        self.mgr.running.values().map(|h| h.stop.clone()).collect()
    }

    fn running_count(&self) -> usize {
        self.mgr.running.len()
    }
}

type HomeSourceRetire = Arc<dyn Fn(&str) -> bool + Send + Sync>;
#[cfg(test)]
type OnAdoptRelabel = Box<dyn FnMut(&str) + Send>;

struct SessionManager {
    /// This manager's owner id on compatibility-tool mount holds (`compat_tools`).
    hold_owner: u64,
    /// This connection's control plane echoed `session_lifecycle_v1` (#1763).
    lifecycle_v1: bool,
    /// This connection's control plane echoed `idle_reap_stopping_v1` (#1862).
    idle_reap_stopping: bool,
    /// This connection's `media_client` queue, when its control plane echoed
    /// `media_client_v1` (amendment 121). The WebTransport registry sends to the same one.
    client_reports: Option<mpsc::UnboundedSender<ClientReport>>,
    /// Sessions assigned WebTransport that this agent cannot serve, so no registry entry
    /// speaks for them. May name sessions that ended, until `prune_unserved`.
    wt_unserved: HashSet<String>,
    /// `QUASAR_HOTLOAD_CROSS_TRANSPORT` (#1214): default off. When false, step (d) is
    /// unreachable even if a cross-transport adoption arrives.
    hotload_cross_transport: bool,
    /// Test hook invoked inside `finish_adopt` right before inserting the relabeled handle,
    /// to observe concurrent WebTransport `hello` and runner commit authorization across the
    /// relabel boundary.
    #[cfg(test)]
    on_adopt_relabel: Option<OnAdoptRelabel>,
    /// Test override for [`ADOPT_RESTREAM_DEADLINE`] so deadline tests finish quickly.
    #[cfg(test)]
    adopt_restream_deadline: Duration,
    /// Test flag to retain a seeded `gpu_inventory` when `connect_and_run` probes a GPU-less
    /// container.
    #[cfg(test)]
    keep_gpu_inventory: bool,
    /// `session_lifecycle` snapshots a control message produced, sent after its reply.
    lifecycle_out: Vec<AgentMsg>,
    /// Assigned but not yet started. Aged out by the heartbeat sweep — see
    /// [`PENDING_ASSIGNMENT_TTL`].
    pending: HashMap<String, PendingAssignment>,
    /// (GPU, codec, H.264 profile) whose encoder rebuild failed deterministically on this
    /// connection epoch: a later adoption needing it builds fresh at once (amendment 59).
    failed_rebuilds: std::collections::HashSet<RebuildKey>,
    /// The control-plane connection now up (amendment 111 `C`); dead between connections.
    connection: crate::session::owner::Connection,
    /// Keyed by the session id the control plane addresses, held runtimes included.
    running: HashMap<String, RunningHandle>,
    /// Amendment 39: a runner reports under its runtime's first session id
    /// ([`RunningHandle::runtime_id`]); an adopted runtime's reports go out under the id
    /// that adopted it. Only re-labelled runtimes are listed.
    labels: HashMap<String, String>,
    /// Agent-local runtime knobs, starting at the env baseline and overlaid by
    /// `config_update` pushes. Read when building each session's SessionConfig.
    runtime_settings: crate::session::settings::RuntimeSettings,
    deployment_baseline: crate::session::settings::RuntimeSettings,
    policy_agent: Option<crate::policy::PolicyAgent>,
    policy_accepted_groups: Option<Vec<String>>,
    policy_session_ready: bool,
    /// `policy_session_ready` without its `uncertain` term, so a release can
    /// lift exactly that block and no other (`config_policy_release`).
    policy_ready_unless_uncertain: bool,
    policy_delivery_ack: Option<String>,
    policy_inventory_complete: bool,
    policy_seed_reconnect_used: bool,
    /// Latest capacity inventory on this connection. An assignment's `gpu_index` is
    /// resolved against this exact inventory, never treated as an alias for a
    /// host-wide render/CUDA setting.
    gpu_inventory: Vec<crate::messages::GpuCapacity>,
    /// #383: sampling descriptors for `vram::sample`, same index/order as
    /// `gpu_inventory` and re-captured wherever capacity is re-detected, so a GPU-set
    /// change updates both together. Every reassignment site MUST also call
    /// `vram_cache.invalidate()`.
    vram_targets: Vec<VramTarget>,
    /// The live-VRAM sampler's cache + single-flight guard. On the manager so
    /// `send_fresh_capacity` can reach it. MUST be invalidated in lockstep with every
    /// `vram_targets` reassignment: `index` is a position over sorted cardN paths, so
    /// a stale cache misattributes a sample to the wrong physical GPU.
    vram_cache: Arc<VramCache>,
    /// CM-01: the host's console-mode config, latched from `config_update`
    /// (agent-api.md). `None` until one is pushed: console mode is off.
    console_config: Option<crate::messages::ConsoleConfig>,
    /// #175: home refs mounted by live sessions, shared with the GC reaper so it never
    /// reaps a store an active session uses. Updated on start/stop/swap.
    live_refs: LiveRefs,
    /// Shared with the health endpoint: the running-session count.
    health: Arc<HealthState>,
    /// The codec set + throughput hint the host's active encoder path can produce.
    /// Re-probed whenever a `config_update` flips the effective encoder, since that
    /// overlay is live-class. `None` ⇒ `gst::init` failed: no registry to plan from,
    /// so `capacity.codecs` is `["h264"]`. Its flat `codecs` are never `capacity.codecs` (#301).
    host_codec_report: Option<HostCodecReport>,
    /// The process's agent image identity, part of every probe input.
    agent_image_identity: String,
    /// #301 layers 1 and 2, read live from the current inventory at every send.
    codec_layers: CodecLayers,
    /// Which stack each held codec-probe pass was proven under, and each GPU's encoder
    /// fallback; lives beside `readiness`.
    codec_evidence: crate::host_probe::outcome::CodecEvidence,
    /// What the scheduler was last told, so a refresh re-notifies only on a change.
    notified_probe_inputs: Option<crate::host_probe::decision::ProbeInputs>,
    /// Every capacity message carries `merged()`. Outlives a connection, so retained
    /// checks survive a control-plane restart; registration and the 15 s refresh only
    /// replace the locally computed set.
    readiness: crate::readiness::report::ReadinessReport,
    /// The encoder `host_codec_report` was probed for; compared against the host's
    /// effective one to decide staleness.
    probed_encoder: Option<crate::session::EncoderChoice>,
    /// What the next template warm-up runs with, shared with its host. `None`: skip it.
    warmup_settings: Arc<Mutex<Option<crate::session::settings::RuntimeSettings>>>,
    /// True once a GPU-global Vulkan fault is detected: new assigns are rejected and
    /// every running session is signalled to stop, then the guarded restart exits for a
    /// clean `gst::init`.
    draining: bool,
    /// The function spawned per session. Production is [`default_runner`]; tests swap
    /// in a panicking or immediately-returning stand-in.
    runner: RunnerFn,
    /// The live-session count the warm-up gate reads. `None` when the golden-home
    /// feature is off, in which case no warm-up path does anything.
    warmup_activity: Option<Arc<crate::session::warmup::HostActivity>>,
    /// The host-global warm-up gate: a `session_assign` raises its abort flag, the
    /// capacity path reads its reservation flag.
    warmup_control: Option<Arc<crate::session::warmup::WarmupControl>>,
    /// `image_ensure`/`image_remove` dispatch target. Process-wide, so its
    /// docker-reconciled state and idempotency bookkeeping outlive sessions.
    image_mgr: Arc<ImageManager>,
    /// `release_apply` dispatch target. Process-wide for the same reason as
    /// `image_mgr`: its poller outlives this connection.
    release_mgr: Arc<ReleaseManager>,
    /// Console access on an owned install (amendment 18). Process-wide: its worker
    /// watches an attempt that outlives this connection.
    console_access: Arc<crate::release::console::ConsoleAccessManager>,
    /// Present only after startup proved prior API-owned source cleanup and
    /// opened the durable session-ID ledger. This is the advertised capability.
    home_cleanup: Option<crate::home_cleanup::HomeCleanupLedger>,
    /// Ack-less qualified terminals emitted after a repeated or never-recorded
    /// session_stop. The control loop drains these after the command ack.
    home_cleanup_reports: Vec<AgentMsg>,
    /// Terminal reports produced and not yet sent, proofs where the agent has a cleanup
    /// ledger, stored as semantic events and encoded for the current connection at send time
    /// (amendment 59 via 106, amendment 108).
    undelivered_proofs: Vec<UndeliveredProof>,
    /// A deterministic runtime seam for cleanup-proof tests. Production uses
    /// the durable application journal adapter when this is absent.
    home_source_retire: Option<HomeSourceRetire>,
    /// Connection-scoped source policy shared with workers and session seeding.
    /// Its authorization is invalidated on disconnect even if sessions retain an Arc.
    source_policy: Option<Arc<crate::source_policy::SourcePolicy>>,
    /// Primary wake signalled as each runner thread's last act after its locals unwind,
    /// so `pending_home_terminal` proofs run immediately instead of waiting for the 5 s
    /// heartbeat tick. Lives on `SessionManager` so it survives reconnects alongside
    /// surviving runner threads.
    runner_exit_wake: Arc<tokio::sync::Notify>,
    /// Test override for the bounded backstop retry cadence (`None` disables the backstop
    /// so the primary runner-exit wake can be exercised in isolation).
    #[cfg(test)]
    pending_home_terminal_backstop: Option<Duration>,
    /// Test fault-injection: drop the runner thread's last-act wake signal so the bounded
    /// backstop retry can be exercised in isolation.
    #[cfg(test)]
    drop_runner_exit_signal: bool,
    /// Process-lifetime host-probe orchestrator handle. `None` only in tests
    /// that build a `SessionManager` directly — every send on it is a non-blocking
    /// unbounded-channel push, so nothing on the launch path can be delayed by it.
    probe_handle: Option<crate::host_probe::orchestrator::ProbeHandle>,
    /// The runner the orchestrator drives, so `set_context` can be refreshed before
    /// `registered`/`inputs_observed` without threading it through every call site.
    probe_runner: Option<Arc<crate::host_probe::runner::HostProbeRunner>>,
}

/// The uid/gid an app container's entrypoint drops to
/// (`QUASAR_APP_PUID`/`QUASAR_APP_PGID`), used to own a warm-up's scratch home before
/// the container starts. `None` leaves the home owned by the agent, which is correct
/// for an image that runs as root.
pub(crate) fn app_uid_gid() -> Option<(u32, u32)> {
    let uid = std::env::var("QUASAR_APP_PUID").ok()?.trim().parse().ok()?;
    let gid = std::env::var("QUASAR_APP_PGID")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(uid);
    Some((uid, gid))
}

/// A `session_assign` awaiting its `session_start`, stamped so the heartbeat sweep
/// can age out an orphan (see [`PENDING_ASSIGNMENT_TTL`]).
struct PendingAssignment {
    cfg: SessionConfig,
    assigned_at: Instant,
    preparation: Option<crate::runtime::ImageOperation<crate::runtime::ImageInfo>>,
    /// Carried to `RunningHandle` at `session_start`: `LaunchArrived` needs the GPU a
    /// probe might be running on, and a `session_start` cannot re-derive it (the wire
    /// message carries no `gpu_index`).
    gpu_index: i32,
    /// `session_assign.adopt_session_id` (amendment 39), decided at `session_start`.
    adopt: Option<String>,
}

/// How long a held runtime waits for a `session_assign` that adopts it (amendment 39).
const HELD_RUNTIME_TTL: Duration = Duration::from_secs(30);

/// How long a fresh build waits for the runtime it did not adopt to finish its teardown,
/// which includes the Steam container's stop window.
const ADOPT_RELEASE_WAIT: Duration = Duration::from_secs(90);

/// Short backstop retry cadence for `pending_home_terminal` if a runner thread's last-act
/// exit wake signal is missed. Bounded by [`PENDING_HOME_TERMINAL_RETRY_WINDOW`], after
/// which the 5 s heartbeat reconcile remains the last resort.
const PENDING_HOME_TERMINAL_RETRY_INTERVAL: Duration = Duration::from_millis(30);

/// Maximum duration the fast backstop retries a `pending_home_terminal` while waiting for
/// its runner thread to finish before handing off to the 5 s heartbeat tick.
const PENDING_HOME_TERMINAL_RETRY_WINDOW: Duration = Duration::from_secs(5);

/// Bounded fast-retry schedule for a `pending_home_terminal` waiting on runner exit.
#[derive(Debug, Clone, Copy)]
struct PendingHomeTerminalRetry {
    next_at: Instant,
    deadline: Instant,
}

/// Marks the runner thread exited and wakes the agent loop as the thread closure's last
/// act, after `catch_unwind` and every runner local have unwound and dropped.
struct RunnerExitGuard {
    exited: Arc<AtomicBool>,
    wake: Option<Arc<tokio::sync::Notify>>,
}

impl Drop for RunnerExitGuard {
    fn drop(&mut self) {
        self.exited.store(true, Ordering::Release);
        if let Some(wake) = &self.wake {
            wake.notify_one();
        }
    }
}

/// What `session_start` does with an `adopt_session_id`.
enum Adoption {
    Adopted,
    /// Build the session fresh, once `after` (the not-adopted runtime's runner) has exited.
    Fresh {
        after: Option<Arc<AtomicBool>>,
    },
}

/// A held runtime (amendment 39): its session has ended `stopped` with `runtime_held`.
#[derive(Debug, Clone, Copy)]
struct Held {
    since: Instant,
    /// Asked to stop: the runtime is going and can no longer be adopted.
    released: bool,
}

/// Semantic terminal proof held until delivered on a connection: re-encoded for the current
/// connection's `session_lifecycle_v1` capability on replay (amendments 59, 106, 108).
struct UndeliveredProof {
    session_id: String,
    event: SessionEvent,
    /// Raw swap id when the terminal was swap-caused; stamped iff the sending connection
    /// negotiated `session_lifecycle_v1`.
    swap_id: Option<String>,
    released: Arc<AtomicBool>,
}

impl UndeliveredProof {
    fn state_str(&self) -> &'static str {
        match &self.event {
            SessionEvent::Stopped { .. } => "stopped",
            SessionEvent::Failed(_) | SessionEvent::AppFailed { .. } => "failed",
            _ => "",
        }
    }

    fn encode(&self, lifecycle_v1: bool) -> AgentMsg {
        encode_terminal_session_state(
            &self.session_id,
            &self.event,
            self.swap_id.as_deref(),
            lifecycle_v1,
        )
    }
}

/// A failure's text and whether the app caused it, for `host_probe::launch_failure::explains`.
fn launch_failure(event: &SessionEvent) -> Option<(String, bool)> {
    match event {
        SessionEvent::Failed(reason) => Some((reason.clone(), false)),
        SessionEvent::AppFailed {
            reason,
            reason_code,
            ..
        } => Some((
            reason.clone(),
            *reason_code != crate::session::runner::REASON_CLIENT_NEVER_CONNECTED,
        )),
        _ => None,
    }
}

/// Encode a terminal `SessionEvent` (`Stopped`, `Failed`, `AppFailed`) as a wire
/// `session_state` for a connection with capability `lifecycle_v1`.
fn encode_terminal_session_state(
    session_id: &str,
    event: &SessionEvent,
    raw_swap_id: Option<&str>,
    lifecycle_v1: bool,
) -> AgentMsg {
    let end_reason = crate::session::lifecycle::end_reason(event).filter(|_| lifecycle_v1);
    let swap_id = lifecycle_v1
        .then(|| raw_swap_id.map(str::to_string))
        .flatten();
    match event {
        SessionEvent::AppFailed {
            reason,
            reason_code,
            app_log_tail,
        } => AgentMsg::SessionState {
            session_id: session_id.to_string(),
            state: "failed".to_string(),
            detail: None,
            error: Some(reason.clone()),
            reason_code: Some(reason_code.to_string()),
            app_log_tail: (!app_log_tail.is_empty()).then(|| app_log_tail.join("\n")),
            home_seed: None,
            runtime_held: None,
            launch_progress: None,
            swap_id,
            end_reason,
        },
        SessionEvent::Stopped { detail, .. } => AgentMsg::SessionState {
            session_id: session_id.to_string(),
            state: "stopped".to_string(),
            detail: detail.map(str::to_string),
            error: None,
            reason_code: None,
            app_log_tail: None,
            home_seed: None,
            runtime_held: None,
            launch_progress: None,
            swap_id,
            end_reason,
        },
        SessionEvent::Failed(e) => AgentMsg::SessionState {
            session_id: session_id.to_string(),
            state: "failed".to_string(),
            detail: None,
            error: Some(e.clone()),
            reason_code: None,
            app_log_tail: None,
            home_seed: None,
            runtime_held: None,
            launch_progress: None,
            swap_id,
            end_reason,
        },
        _ => unreachable!("encode_terminal_session_state only encodes terminal events"),
    }
}

/// Begin a GPU-global drain, arm the guarded process restart BEFORE delivering any drain
/// reports (so a dropped socket or failed write cannot stop the restart), and send them.
async fn start_gpu_global_drain<S>(
    mgr: &mut SessionManager,
    sink: &mut S,
    timeout: Duration,
    exit: impl FnOnce(i32) + Send + 'static,
) -> anyhow::Result<()>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let reports = mgr.begin_drain();
    // Guarded restart: let in-flight sessions unwind for a bounded window, then
    // exit(0) and let the container restart policy bring the agent back. Never
    // an exit from a `Drop` — that remains banned.
    tokio::spawn(async move {
        sleep(timeout).await;
        error!(
            token = "gpu-fault-restart-now",
            "GPU-global drain window elapsed; restarting agent process now"
        );
        exit(0);
    });
    for report in reports {
        send(sink, &report).await?;
    }
    Ok(())
}

/// Wait for a launch's image preparation. An admission `Busy` never reached the
/// engine and wrote nothing, so the preparation is submitted again until `budget`
/// is spent or the launch is stopped; any other error ends the wait as it is.
fn await_image_preparation(
    session: &str,
    first: crate::runtime::ImageOperation<crate::runtime::ImageInfo>,
    mut resubmit: impl FnMut() -> Result<
        crate::runtime::ImageOperation<crate::runtime::ImageInfo>,
        crate::runtime::RuntimeError,
    >,
    stop: &AtomicBool,
    budget: &crate::session::teardown::RetryBudget,
    pause: Duration,
) -> Result<crate::runtime::ImageInfo, crate::runtime::RuntimeError> {
    use crate::runtime::ErrorKind;
    let mut operation = first;
    loop {
        match operation.wait_with_cancel(|_| {}, || stop.load(Ordering::Relaxed)) {
            Err(error) if error.kind == ErrorKind::Busy && budget.live() => {
                warn!(
                    token = "launch-image-busy",
                    session_id = %session,
                    "image preparation was refused a runtime slot; asking again"
                );
                std::thread::sleep(pause);
                // A resubmitted pull ignores cancellation, so ask only while still wanted.
                if stop.load(Ordering::Relaxed) {
                    return Err(ErrorKind::Cancelled.into());
                }
                operation = resubmit()?;
            }
            result => return result,
        }
    }
}

/// The per-running-session handles the agent loop holds.
struct RunningHandle {
    stop: Arc<AtomicBool>,
    sig: std::sync::mpsc::Sender<RelaySignal>,
    swap: std::sync::mpsc::Sender<SwapRequest>,
    display: std::sync::mpsc::Sender<DisplayUpdateRequest>,
    /// Admitted capture requests. Paired with [`RunningHandle::capture_slot`]: the
    /// agent loop reserves the slot to decide the ack, the runner releases it.
    capture: std::sync::mpsc::Sender<CaptureRequest>,
    /// The single-flight reservation, held here so `busy` is answered SYNCHRONOUSLY
    /// at ack time rather than discovered by the runner a tick later.
    capture_slot: CaptureSlot,
    /// Launch size, current external and render size, and whether this encode path
    /// can be resized live. Mirrored here so `session_display_update` is validated
    /// synchronously — which is what lets a bad request be acked `ok:false` instead of
    /// accepted and then silently dropped by the runner.
    display_state: crate::session::runner::SessionDisplayState,
    metrics: Arc<SessionMetrics>,
    /// Home refs this session contributed to `live_refs`; removed on teardown.
    home_refs: Vec<String>,
    /// Local-only console sessions are invisible to the session API (no signaling), so
    /// disabling console mode via `config_update` is the only remote lever that stops
    /// them — the ConfigUpdate handler keys off this.
    video_topology: crate::messages::VideoTopology,
    /// Kept solely so the reconciliation sweep can ask `is_finished()`. A runner that
    /// dies without a terminal event otherwise leaks this entry for the connection's
    /// life: dead session_metrics every heartbeat, `remove_live_refs` never runs so
    /// the #175 GC reaper stays blocked on that home, and `/health` over-reports.
    thread: Option<std::thread::JoinHandle<()>>,
    /// When the sweep first saw `thread.is_finished()`. Reaping waits
    /// [`RUNNER_REAP_GRACE`] past this so the ordinary terminal path is never mistaken
    /// for an abandoned slot.
    finished_seen_at: Option<Instant>,
    /// The GPU this session is bound to, for the host-probe scheduler's live-GPU set
    /// and a launch failure's `launch_failed(gpu, ..)`.
    gpu_index: i32,
    /// The assigned codec, before any `QUASAR_CODEC` diagnostic override (the runner
    /// applies that later): a launch failure on it selects that GPU's codec probe.
    codec: crate::session::Codec,
    /// Set by the first `running` report (`Running`, `AppBooting`, `Displaying`). Until then the launch is in flight and no host
    /// probe starts.
    reached_running: bool,
    /// A runner-reported terminal (and its raw swap_id if swap-caused) waits here until its
    /// thread has exited and every source generation has been retired and verified absent.
    pending_home_terminal: Option<(SessionEvent, Option<String>)>,
    /// Bounded fast backstop schedule while `pending_home_terminal` waits for the runner
    /// thread to finish (cleared once the runner exits or the retry window expires).
    pending_home_terminal_retry: Option<PendingHomeTerminalRetry>,
    /// Amendment 39: the adoption channel into the runner.
    adopt: std::sync::mpsc::Sender<AdoptRequest>,
    kind: Option<SessionKind>,
    /// `Some` while this entry is a held runtime rather than a session.
    held: Option<Held>,
    /// The session id the runtime was built under: its containers, sockets and runner
    /// events carry it whatever id now owns the runtime.
    runtime_id: String,
    /// Earlier owners of this runtime, retired with it once its cleanup is proven.
    adopted: Vec<String>,
    /// A swap was handed to the runner and has not resolved: another is declined (an
    /// in-place swap takes up to 100 s, amendment 39).
    swapping: bool,
    /// What the runtime encodes, for an adoption's match check.
    stream: StreamParams,
    /// The size and fps it was built with: an adoption may not ask for more (amendment 59).
    built: (i32, i32, i32),
    /// An adoption waiting on the runner's restream; the runtime keeps its own id meanwhile.
    restreaming: Option<Restreaming>,
    /// Its session was served WebTransport: the runtime may carry a sender to release or
    /// move (amendment 106 (d)).
    webtransport: bool,
    /// The Region and Input keys its container was started with (amendment 49), for the
    /// same check, and those of a swap the runner has not yet completed.
    region_env: BTreeMap<String, String>,
    swap_region_env: Option<BTreeMap<String, String>>,
    /// The compatibility tools its container bind-mounts, for an adoption's check.
    compat_tools: Vec<String>,
    /// Set once the runner thread has returned, for a fresh build that must wait for it.
    exited: Arc<AtomicBool>,
    /// Set once `prove_home_terminal` has verified source removal, persisted durable
    /// retirement, and produced the qualified terminal proof (amendment 59 via 106).
    home_released: Arc<AtomicBool>,
    /// A fresh build's wait on the declined runtime's proof being sent (amendment 59 via 106):
    /// until then its report is parked, so none precedes that proof.
    proof_gate: Option<Arc<AtomicBool>>,
    parked_report: Option<SessionEvent>,
    /// The `session_lifecycle` snapshot (#1763).
    lifecycle: crate::session::lifecycle::Tracker,
}

impl RunningHandle {
    /// A session, not a held runtime: what the control plane may address.
    fn live(&self) -> bool {
        self.held.is_none()
    }

    /// Stop the runtime as one no session will adopt. Its id has ended at the control plane:
    /// what it reports from here is the release, as for a held runtime. The closed adoption
    /// channel tells its runner so (`runner::reported_bytes_used`), and closes before the stop.
    fn release(&mut self) {
        self.adopt = std::sync::mpsc::channel().0;
        self.stop.store(true, Ordering::Relaxed);
        self.held = Some(Held {
            since: self.held.map_or_else(Instant::now, |held| held.since),
            released: true,
        });
    }

    /// True while a declined runtime's terminal proof has not yet been delivered.
    fn proof_blocked(&self) -> bool {
        self.proof_gate
            .as_ref()
            .is_some_and(|g| !g.load(Ordering::Acquire))
    }

    /// True once the runner thread has unwound its body (all locals dropped) or its
    /// `JoinHandle` reports finished.
    fn runner_finished(&self) -> bool {
        self.exited.load(Ordering::Acquire) || self.thread.as_ref().is_some_and(|t| t.is_finished())
    }

    /// Whether `stream` may run on this runtime (amendment 59): the same mic, and no larger
    /// or faster than it was built. Bitrate and fps follow the stream by a restream.
    fn fits(&self, stream: &StreamParams) -> bool {
        let (w, h, fps) = self.built;
        self.stream.mic == stream.mic
            && stream.width <= w
            && stream.height <= h
            && stream.fps <= fps
    }

    /// Whether adopting `stream` needs the encoder rebuilt, amendment 59 (c).
    fn needs_encoder(&self, stream: &StreamParams) -> bool {
        self.stream.codec != stream.codec || self.stream.h264_profile != stream.h264_profile
    }

    /// Whether adopting `stream` needs the runner's restream, (a)–(b).
    fn needs_restream(&self, stream: &StreamParams) -> bool {
        self.stream.bitrate_kbps != stream.bitrate_kbps || self.stream.fps != stream.fps
    }

    /// Whether adopting `cfg` needs amendment 106 (d): a WebTransport sender to attach under
    /// the adopting session's id, or one an earlier session left to release.
    fn needs_transport(&self, cfg: &SessionConfig) -> bool {
        self.webtransport || cfg.webtransport
    }
}

/// Rejects an undecided [`AdoptDecision`] on drop so no non-commit exit can leave a runner
/// thread blocked waiting for commit authorization.
struct AdoptCommitGuard(AdoptDecision);

impl AdoptCommitGuard {
    fn claim(&self, now: Instant) -> bool {
        self.0.claim(now)
    }

    fn authorize(&self) -> bool {
        self.0.authorize()
    }

    fn reject(&self) {
        self.0.reject();
    }
}

impl Drop for AdoptCommitGuard {
    fn drop(&mut self) {
        self.0.reject();
    }
}

/// An adoption whose restream the runner is running (amendment 59). On failure the
/// assignment is started again, and finds the runtime declined.
struct Restreaming {
    session_id: String,
    /// `Some` when it rebuilds the encoder, (c): the key a deterministic failure records.
    rebuild: Option<RebuildKey>,
    assignment: PendingAssignment,
    deadline: Instant,
    /// Manager-to-runner commit authorization gate: never authorized until deadline check,
    /// relabel, and staged WebTransport sender publish all complete. Rejected on Drop if not
    /// already authorized.
    commit: AdoptCommitGuard,
}

/// Tear a runtime down as a declined one: its reports from here are the release, under its
/// own id. A restream's claim moved the runtime's tool hold to the play id, so the runtime holds
/// its tools again under its own id until that release (`drop_running`): the container still
/// bind-mounts them while it stops (#1160).
fn decline(owner: u64, id: &str, h: &mut RunningHandle) {
    crate::compat_tools::rehold(id, h.compat_tools.clone(), false, owner);
    h.release();
}

fn media_client(report: ClientReport) -> AgentMsg {
    AgentMsg::MediaClient {
        session_id: report.session_id,
        transport: "webtransport",
        state: if report.attached {
            "attached"
        } else {
            "detached"
        },
        token_hash: report.token_hash,
    }
}

/// End `session_id`'s WebTransport registration, if it has one (idempotent).
fn end_webtransport(session_id: &str) {
    if let Some(registry) = crate::webtransport::registry() {
        registry.end(session_id);
    }
}

/// Amendment 106 (d): publish any staged WebTransport sender and authorize the runner
/// atomically under the registry lock (lock order: registry, then decision). Returns `false`
/// if the deadline passed or the runner already rejected the adoption.
fn commit_and_authorize(session_id: &str, commit: &AdoptCommitGuard) -> bool {
    if let Some(registry) = crate::webtransport::registry() {
        registry.commit_adoption_if(session_id, || commit.authorize())
    } else {
        commit.authorize()
    }
}

/// Snapshot of the fields [`SessionManager::finish_adopt_tracked`] mutates, so a late
/// deadline miss at publish/authorize time can cleanly roll the runtime back to its own id.
struct AdoptUndo {
    prev_label: Option<String>,
    prev_held: Option<Held>,
    added_home_refs: Vec<String>,
    prev_stream: StreamParams,
    prev_webtransport: bool,
    prev_kind: Option<SessionKind>,
    prev_display_state: crate::session::runner::SessionDisplayState,
}

/// Amendment 106 (d): an aborted adoption gives up whatever sender it staged for `session_id`.
fn abandon_adoption(session_id: &str) {
    if let Some(registry) = crate::webtransport::registry() {
        registry.abandon_adoption(session_id);
    }
}

/// Fires at the earliest restream deadline; never with none in flight.
async fn restream_timer(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await,
        None => std::future::pending().await,
    }
}

/// Fires at the earliest pending-home-terminal backstop retry; never with none armed.
async fn pending_home_terminal_timer(due: Option<Instant>) {
    restream_timer(due).await;
}

/// The failed report of a play session a GPU-global drain dropped mid-adoption.
const DRAIN_FAILURE: &str = "agent draining for GPU-global restart";

/// Amendment 59's one deadline for (a)–(c). Provisional: to be measured on the lab
/// (accreleus/quasar#1133).
const ADOPT_RESTREAM_DEADLINE: Duration = Duration::from_secs(5);

/// The decline of an adoption whose encoder rebuild already failed on this epoch.
const REBUILD_FAILED_BEFORE: &str = "its encoder rebuild for this codec failed before";

type RebuildKey = (i32, crate::session::Codec, String);

fn rebuild_key(gpu_index: i32, stream: &StreamParams) -> RebuildKey {
    (gpu_index, stream.codec, stream.h264_profile.clone())
}

/// Why `h` may not be adopted by an assign for `gpu_index` with `cfg`, `None` when it may.
fn adopt_declined(
    h: &RunningHandle,
    gpu_index: i32,
    cfg: &SessionConfig,
    hotload_cross_transport: bool,
) -> Option<&'static str> {
    let adoptable = !h.stop.load(Ordering::Relaxed)
        && h.restreaming.is_none()
        && match h.held {
            Some(held) => !held.released,
            None => h.kind == Some(SessionKind::Parked) && h.reached_running,
        };
    if !adoptable {
        Some("it is neither held nor a running parked session")
    } else if h.gpu_index != gpu_index {
        Some("it is on another GPU")
    } else if h.video_topology != VideoTopology::StreamOnly {
        Some("it is not a streamed session")
    } else if !h.fits(&cfg.stream) {
        Some("it was built smaller or slower, or with another mic")
    } else if !hotload_cross_transport && h.needs_transport(cfg) {
        Some("cross-transport adoption is disabled")
    } else if h.region_env != region_env(cfg.container.as_ref()) {
        Some("its container was started with other Region and Input values")
    } else if cfg.kind != Some(SessionKind::Parked) && !h.metrics.launch_helper_connected() {
        // A runtime whose helper never connected cannot start the game.
        Some("its launch helper never connected")
    } else {
        None
    }
}

const TOOL_NOT_INSTALLED: &str = "a compatibility tool it mounts is no longer installed";

/// The gate every reuse of a runtime passes (`adopt_runtime` and `begin_restream`, #1133's
/// adopt, restream and rebuild), right before the runner is sent the adoption: it claims the
/// runtime's compatibility tools for `session_id` atomically with the removal check
/// (`compat_tools::claim_for_adopt`). `false`: a tool is gone or being removed, so decline and
/// build fresh; a removal may delete a tree under a parked runtime's bind mount, and that runtime
/// must never reach Steam. Pair every claim whose reuse does not complete with
/// [`unclaim_runtime`].
fn claim_runtime(
    owner: u64,
    from: &str,
    session_id: &str,
    h: &RunningHandle,
    cfg: &SessionConfig,
) -> bool {
    crate::compat_tools::claim_for_adopt(
        from,
        session_id,
        &h.compat_tools,
        cfg.kind == Some(SessionKind::Parked),
        owner,
    )
}

/// Undoes a [`claim_runtime`] whose reuse did not complete: `session_id` holds exactly what its
/// assign gave it again, for its fresh build. A session's hold is otherwise made once, at assign,
/// and released only when it ends.
fn unclaim_runtime(owner: u64, session_id: &str, cfg: &SessionConfig) {
    crate::compat_tools::rehold(
        session_id,
        cfg.container
            .as_ref()
            .map(|c| c.compat_tools.clone())
            .unwrap_or_default(),
        cfg.kind == Some(SessionKind::Parked),
        owner,
    );
}

impl SessionManager {
    fn restart_idle(&self) -> bool {
        if !self.policy_session_ready
            || !self.policy_inventory_complete
            || !self.pending.is_empty()
            || !self.running.is_empty()
            || self.warmup_reserved()
            || self.image_mgr.has_in_flight_operations()
        {
            return false;
        }
        self.source_policy
            .as_ref()
            .and_then(|policy| policy.report())
            .and_then(|report| report.pointer("/steam/images").cloned())
            .and_then(|images| images.as_array().cloned())
            .is_some_and(|images| {
                images.iter().all(|image| {
                    !matches!(
                        image["state"].as_str(),
                        Some("queued" | "preparing" | "waiting_image" | "deferred" | "failed")
                    )
                })
            })
    }
    fn new(
        live_refs: LiveRefs,
        health: Arc<HealthState>,
        gpu_inventory: Vec<crate::messages::GpuCapacity>,
        vram_targets: Vec<VramTarget>,
        nvidia_lib32_probed: String,
        image_mgr: Arc<ImageManager>,
        release_mgr: Arc<ReleaseManager>,
    ) -> Self {
        let mut runtime_settings = crate::session::settings::RuntimeSettings::baseline();
        seed_nvidia_lib32(&mut runtime_settings, &nvidia_lib32_probed);
        let deployment_baseline = runtime_settings.clone();
        let warmup_settings = Arc::new(Mutex::new(Some(runtime_settings.clone())));
        SessionManager {
            hold_owner: crate::compat_tools::new_hold_owner(),
            lifecycle_v1: false,
            idle_reap_stopping: false,
            client_reports: None,
            wt_unserved: HashSet::new(),
            hotload_cross_transport: crate::session::settings::hotload_cross_transport(),
            #[cfg(test)]
            on_adopt_relabel: None,
            #[cfg(test)]
            adopt_restream_deadline: ADOPT_RESTREAM_DEADLINE,
            #[cfg(test)]
            keep_gpu_inventory: false,
            lifecycle_out: Vec::new(),
            pending: HashMap::new(),
            failed_rebuilds: Default::default(),
            connection: Default::default(),
            running: HashMap::new(),
            labels: HashMap::new(),
            runtime_settings,
            deployment_baseline,
            policy_agent: None,
            policy_accepted_groups: None,
            policy_session_ready: true,
            policy_ready_unless_uncertain: true,
            policy_delivery_ack: None,
            policy_inventory_complete: false,
            policy_seed_reconnect_used: false,
            gpu_inventory,
            vram_targets,
            vram_cache: Arc::new(VramCache::new()),
            console_config: None,
            live_refs,
            health,
            host_codec_report: None,
            agent_image_identity: String::new(),
            codec_layers: CodecLayers::default(),
            codec_evidence: Default::default(),
            notified_probe_inputs: None,
            readiness: Default::default(),
            probed_encoder: None,
            warmup_settings,
            draining: false,
            runner: default_runner(),
            warmup_activity: None,
            warmup_control: None,
            image_mgr,
            release_mgr,
            console_access: crate::release::console::ConsoleAccessManager::without_actor(),
            home_cleanup: None,
            home_cleanup_reports: Vec::new(),
            undelivered_proofs: Vec::new(),
            home_source_retire: None,
            source_policy: None,
            runner_exit_wake: Arc::new(tokio::sync::Notify::new()),
            #[cfg(test)]
            pending_home_terminal_backstop: Some(PENDING_HOME_TERMINAL_RETRY_INTERVAL),
            #[cfg(test)]
            drop_runner_exit_signal: false,
            probe_handle: None,
            probe_runner: None,
        }
    }

    /// Publish the live-session count to the warm-up gate, and the live-GPU set (every
    /// pending-or-running assignment's GPU — the GPU is spoken for either way) to the
    /// host-probe scheduler. Called from every site that changes `pending` or
    /// `running`, so the two views can never disagree about host busyness.
    fn note_session_count(&self) {
        crate::restart::note_sessions(self.pending.len() + self.running.len());
        // Every session that may still mount its tools keeps its hold: a play id whose restream
        // is in flight is in neither map until `finish_adopt`, yet holds the claimed tools.
        crate::compat_tools::retain_holds(self.hold_owner, &|sid| {
            self.pending.contains_key(sid)
                || self.running.contains_key(sid)
                || self.restreaming_for(sid).is_some()
        });
        if let Some(a) = &self.warmup_activity {
            a.set_live(self.running.len(), Instant::now());
        }
        if let Some(handle) = &self.probe_handle {
            let live_gpus: std::collections::BTreeSet<i32> = self
                .pending
                .values()
                .map(|p| p.gpu_index)
                .chain(self.running.values().map(|h| h.gpu_index))
                .collect();
            let launching =
                !self.pending.is_empty() || self.running.values().any(|h| !h.reached_running);
            handle.sessions_changed(live_gpus, launching);
        }
    }

    /// The encoder elements to load ahead of the next launch: what a session resolves to
    /// host-wide and on each GPU, whose plan (#301) can fall back to another vendor's
    /// plugin. Empty while a session or a warm-up is held, because a plugin's init
    /// beside a live compositor is the overlap the preload exists to avoid; the runner
    /// then loads it ahead of its own source.
    fn encoders_to_preload(&self, stack: &CodecStack<'_>) -> Vec<String> {
        if !stack.registry
            || !self.pending.is_empty()
            || !self.running.is_empty()
            || self.warmup_reserved()
        {
            return Vec::new();
        }
        let knobs = crate::session::pipeline::EncoderKnobs::from_env();
        std::iter::once((stack.host_settings().encoder, "software"))
            .chain(
                stack
                    .gpus
                    .iter()
                    .map(|g| (stack.encoder(g), gpu_render_node_for_plan(g))),
            )
            .flat_map(|(encoder, node)| {
                crate::session::pipeline::probe_codec_support(encoder, knobs, node).elements
            })
            .collect()
    }

    /// Is a warm-up currently holding an encode slot?
    fn warmup_reserved(&self) -> bool {
        self.warmup_control
            .as_ref()
            .map(|c| c.reserved())
            .unwrap_or(false)
    }

    fn sync_warmup_settings(&self) {
        let stack = self.codec_stack();
        *self
            .warmup_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            stack.shared_encoder().map(|_| stack.host_settings());
    }

    /// The encoder sessions on each GPU get, in inventory order.
    fn gpu_encoders(&self) -> Vec<EncoderChoice> {
        let stack = self.codec_stack();
        stack.gpus.iter().map(|g| stack.encoder(g)).collect()
    }

    /// Refresh what a probe run reads. Called before every `registered`/
    /// `inputs_observed` send so a `Start` the orchestrator issues right after always
    /// sees the settings/inventory this exact message describes.
    fn set_probe_context(&self) {
        self.sync_warmup_settings();
        if let Some(runner) = &self.probe_runner {
            runner.set_context(crate::host_probe::runner::ProbeContext {
                settings: self.runtime_settings.clone(),
                inventory: self.gpu_inventory.clone(),
                warmup: self.warmup_control.clone(),
            });
        }
    }

    /// A probe input changed (capacity re-detection, a `config_update`): refresh the
    /// context and tell the scheduler. A no-op with no probe handle wired (tests).
    fn notify_probe_inputs(&mut self) {
        self.set_probe_context();
        if let Some(handle) = self.probe_handle.clone() {
            let inputs = probe_inputs(self);
            self.notified_probe_inputs = Some(inputs.clone());
            handle.inputs_observed(inputs);
        }
    }

    /// [`Self::notify_probe_inputs`] only when the inputs differ from the last ones sent.
    fn notify_probe_inputs_if_changed(&mut self) {
        if self.notified_probe_inputs.as_ref() != Some(&probe_inputs(self)) {
            self.notify_probe_inputs();
        }
    }

    /// Replace the true inventory after a capacity re-detection.
    fn adopt_inventory(
        &mut self,
        gpus: Vec<crate::messages::GpuCapacity>,
        vram_targets: Vec<VramTarget>,
    ) {
        #[cfg(test)]
        let gpus = if gpus.is_empty() && !self.gpu_inventory.is_empty() && self.keep_gpu_inventory {
            self.gpu_inventory.clone()
        } else {
            gpus
        };
        self.gpu_inventory = gpus;
        self.vram_targets = vram_targets;
        // Must ride every `vram_targets` reassignment — see `vram_cache`'s doc.
        self.vram_cache.invalidate();
    }

    fn codec_stack(&self) -> CodecStack<'_> {
        CodecStack {
            agent_image: &self.agent_image_identity,
            gpus: &self.gpu_inventory,
            settings: &self.runtime_settings,
            evidence: &self.codec_evidence,
            registry: self.host_codec_report.is_some(),
            layers: self.codec_layers,
        }
    }

    /// Per-GPU codec sets for the current stack (#301/#302) — the one computation
    /// `advertised_codecs` (the host union) and `apply_gpu_codecs` (the per-GPU wire
    /// field) both derive from.
    fn gpu_codec_sets(&self) -> GpuCodecSets {
        gpu_codec_sets(&self.codec_stack(), &self.readiness)
    }

    /// `capacity.codecs` for the current stack (#301). Test-only: a real capacity send
    /// needs `gpu_codec_sets()` anyway (to stamp `apply_gpu_codecs`), so production call
    /// sites derive the union from that same value with `host_codecs_from_sets` instead
    /// of computing it twice through this wrapper.
    #[cfg(test)]
    fn advertised_codecs(&self) -> Option<Vec<String>> {
        Some(host_codecs_from_sets(&self.gpu_codec_sets()))
    }

    /// Built per assign/swap rather than cached: `settings.home_root` is a live-class
    /// setting a `config_update` can move under a long-lived connection, and a stale
    /// root would refuse the managed home it just relocated to.
    fn mount_policy(&self) -> MountPolicy {
        MountPolicy::from_env_with_deployment_mount(
            &self.runtime_settings.home_root,
            &self.deployment_baseline.home_root,
        )
    }

    /// A user launch always wins. Raised on `session_assign`, the earliest point the
    /// agent knows a real session is coming and well before it needs the GPU.
    fn abort_any_warmup(&self) {
        if let Some(c) = &self.warmup_control {
            if c.active() {
                info!("template: a session was assigned; aborting the running warm-up");
            }
            c.abort_for_user_launch();
        }
    }

    /// Begin a GPU-global drain: latch `draining` (rejecting new assigns) and signal
    /// every running session to stop so in-flight work unwinds before the guarded
    /// restart. Idempotent.
    /// The play sessions whose adoption the drain dropped are reported failed.
    fn begin_drain(&mut self) -> Vec<AgentMsg> {
        self.draining = true;
        let dropped = self.drop_restreams("draining");
        for (id, h) in self.running.iter() {
            h.stop.store(true, Ordering::Relaxed);
            info!("gpu-global drain: signalling session {id} to stop");
        }
        dropped
            .iter()
            .filter_map(|play| self.drained_play(play))
            .collect()
    }

    /// A play session a drain dropped mid-adoption never runs: its id is retired in the ledger
    /// first, and its report withheld when that cannot be persisted.
    fn drained_play(&mut self, play: &str) -> Option<AgentMsg> {
        if let Some(ledger) = self.home_cleanup.as_mut() {
            if ledger
                .retire(play, crate::home_cleanup::TerminalKind::Failed)
                .is_err()
            {
                warn!(
                    token = "drain-retirement-unavailable",
                    "session {play}: dropped by the drain, but its retirement could not be \
                     persisted; its failed report is withheld"
                );
                return None;
            }
        }
        Some(AgentMsg::SessionState {
            session_id: play.to_string(),
            state: "failed".to_string(),
            detail: None,
            error: Some(DRAIN_FAILURE.to_string()),
            reason_code: None,
            app_log_tail: None,
            home_seed: None,
            runtime_held: None,
            launch_progress: None,
            swap_id: None,
            end_reason: self.lifecycle_v1.then_some("launch_failed"),
        })
    }

    /// True when the cached report was probed for a different encoder than the current
    /// effective one, so it must be re-probed before the next capacity report.
    fn host_codecs_stale(&self) -> bool {
        self.probed_encoder != Some(self.codec_stack().host_settings().encoder)
    }

    fn bind_assignment(&self, gpu_index: i32, cfg: &mut SessionConfig) -> anyhow::Result<()> {
        bind_gpu(&self.gpu_inventory, gpu_index, cfg)
    }

    /// Home refs (volume names / host paths) for a session's container mounts.
    fn home_refs_of(cfg: &SessionConfig) -> Vec<String> {
        cfg.container
            .as_ref()
            .map(|c| {
                c.mounts
                    .iter()
                    .filter_map(|m| gc::ref_of_mount(m))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Add a started session's home refs to the shared live set (#175).
    fn add_live_refs(&self, refs: &[String]) {
        if refs.is_empty() {
            return;
        }
        if let Ok(mut g) = self.live_refs.lock() {
            for r in refs {
                g.insert(r.clone());
            }
        }
    }

    /// Remove a torn-down session's home refs from the shared live set (#175).
    fn remove_live_refs(&self, refs: &[String]) {
        if refs.is_empty() {
            return;
        }
        if let Ok(mut g) = self.live_refs.lock() {
            for r in refs {
                g.remove(r);
            }
        }
    }

    /// Session ids the agent currently considers live. Reported in heartbeats.
    fn running_ids(&self) -> Vec<String> {
        self.running
            .iter()
            .filter(|(_, h)| {
                h.live()
                    && h.parked_report.is_none()
                    && !(h.proof_blocked() && h.stop.load(Ordering::Relaxed))
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// `session_swap_app` minus its `swap_id` bookkeeping: the ack.
    fn swap_app(&mut self, id: String, session_id: &str, app: AppSpec, in_place: bool) -> AgentMsg {
        let session_id = session_id.to_string();
        if self.home_cleanup.as_ref().is_some_and(|ledger| {
            ledger.state(&session_id).is_some() || !ledger.has_record(&session_id)
        }) {
            return ack(id, false, Some("session id is not active".to_string()));
        }
        // A rejected swap is a no-op: ack{ok:false} and the session keeps its
        // previous app. Unlike assign/start, a rejected swap never fails the
        // session (agent-api.md).
        let container = match app_to_container(app, &self.mount_policy()) {
            Ok(c) => c,
            Err(error) => {
                warn!(
                    token = "session-swap-rejected",
                    "session {session_id} swap rejected: {error:#}"
                );
                return ack(id, false, Some(error.to_string()));
            }
        };
        match self.running.get_mut(&session_id).filter(|h| h.live()) {
            Some(h) if h.swapping => {
                warn!(
                    token = "session-swap-busy",
                    "session {session_id} swap rejected: a swap is already running"
                );
                ack(id, false, Some("a swap is already running".to_string()))
            }
            Some(h) => {
                // #175: refs accumulate and are only removed at teardown, so a
                // swapped-away home just waits to become reapable — the reaper
                // can never take a home this session swapped into.
                let new_refs: Vec<String> = container
                    .as_ref()
                    .map(|c| {
                        c.mounts
                            .iter()
                            .filter_map(|m| gc::ref_of_mount(m))
                            .collect()
                    })
                    .unwrap_or_default();
                for r in &new_refs {
                    if !h.home_refs.contains(r) {
                        h.home_refs.push(r.clone());
                    }
                }
                let swap_region_env = region_env(container.as_ref());
                match h.swap.send(SwapRequest {
                    container,
                    in_place,
                }) {
                    Ok(()) => {
                        h.swapping = true;
                        h.swap_region_env = Some(swap_region_env);
                        if let Ok(mut g) = self.live_refs.lock() {
                            for r in &new_refs {
                                g.insert(r.clone());
                            }
                        }
                        info!("session {session_id} swap accepted");
                        ack(id, true, None)
                    }
                    Err(_) => ack(
                        id,
                        false,
                        Some(format!("session {session_id} runner is gone")),
                    ),
                }
            }
            None => ack(
                id,
                false,
                Some(format!("session {session_id} is not running")),
            ),
        }
    }

    /// The session's snapshot when it changed and the control plane takes it (#1763).
    fn lifecycle_msg(&mut self, session_id: &str) -> Option<AgentMsg> {
        if !self.lifecycle_v1 {
            return None;
        }
        let h = self.running.get_mut(session_id).filter(|h| h.live())?;
        let (swap_id, facts) = h.lifecycle.take()?;
        Some(AgentMsg::SessionLifecycle {
            session_id: session_id.to_string(),
            swap_id,
            facts,
        })
    }

    fn queue_lifecycle(&mut self, session_id: &str) {
        if let Some(msg) = self.lifecycle_msg(session_id) {
            self.lifecycle_out.push(msg);
        }
    }

    /// A new connection: one `media_client` for each live WebTransport session, those this
    /// agent cannot serve included, and the queue of what happens to them after. Both empty
    /// when the control plane did not echo the capability. The control plane knows nothing of
    /// a session on a new connection until then (agent-api.md §media_client).
    fn media_clients_connected(
        &mut self,
        echoed: bool,
        registry: Option<&crate::webtransport::Registry>,
    ) -> (Vec<AgentMsg>, mpsc::UnboundedReceiver<ClientReport>) {
        let (tx, rx) = mpsc::unbounded_channel();
        self.client_reports = echoed.then_some(tx);
        let mut standing = registry
            .map(|r| r.report_to(self.client_reports.clone()))
            .unwrap_or_default();
        self.prune_unserved();
        standing.extend(
            self.wt_unserved
                .iter()
                .map(|id| ClientReport::standing(id, None)),
        );
        if !echoed {
            standing.clear();
        }
        (standing.into_iter().map(media_client).collect(), rx)
    }

    fn prune_unserved(&mut self) {
        // As in `note_session_count`: a play id whose restream is in flight is in neither map.
        self.wt_unserved.retain(|id| {
            self.pending.contains_key(id)
                || self.running.contains_key(id)
                || self
                    .running
                    .values()
                    .any(|h| h.restreaming.as_ref().is_some_and(|r| r.session_id == *id))
        });
    }

    /// A new connection: whether it takes snapshots, and for each live session its last swap
    /// resolution (the send may have died with the old connection; the control plane takes a
    /// repeat as a no-op) then its snapshot.
    fn lifecycle_connected(&mut self, echoed: bool) -> Vec<AgentMsg> {
        self.lifecycle_v1 = echoed;
        self.lifecycle_out.clear();
        if !echoed {
            return Vec::new();
        }
        let mut out = Vec::new();
        for id in self.running_ids() {
            let Some(h) = self.running.get_mut(&id) else {
                continue;
            };
            if h.proof_blocked() {
                // Must emit nothing under a gated play ahead of the declined runtime's proof.
                continue;
            }
            h.lifecycle.resend();
            if let Some((detail, swap_id)) = h.lifecycle.last_resolution().cloned() {
                out.push(AgentMsg::SessionState {
                    session_id: id.clone(),
                    state: "running".to_string(),
                    detail: Some(detail),
                    error: None,
                    reason_code: None,
                    app_log_tail: None,
                    home_seed: None,
                    runtime_held: None,
                    launch_progress: None,
                    swap_id: Some(swap_id),
                    end_reason: None,
                });
            }
            out.extend(self.lifecycle_msg(&id));
        }
        out
    }

    /// A completed swap's container now holds the runtime's Region and Input values.
    fn swap_resolved(&mut self, session_id: &str, done: bool) {
        if let Some(handle) = self.running.get_mut(session_id) {
            handle.swapping = false;
            if let Some(env) = handle.swap_region_env.take().filter(|_| done) {
                handle.region_env = env;
            }
        }
    }

    /// `id` ended by handing its runtime to a session that still runs it.
    fn adopted_by_another(&self, id: &str) -> bool {
        self.running
            .values()
            .any(|h| h.adopted.iter().any(|a| a == id))
    }

    /// The session id a runner's report goes out under (amendment 39 re-labelling).
    fn label(&self, runtime_id: &str) -> String {
        self.labels
            .get(runtime_id)
            .cloned()
            .unwrap_or_else(|| runtime_id.to_string())
    }

    /// Drain each running session's telemetry window into a `session_metrics` message
    /// on the heartbeat cadence, plus an `encoder.drop_detected` trace event for any
    /// session with non-zero `frames_dropped` in the window. Glass-to-glass latency is
    /// browser-side (abs-capture-time RTP extension), never a host overlay.
    fn drain_metrics(&self, ts_unix_ms: i64) -> Vec<AgentMsg> {
        let now = std::time::Instant::now();
        let mut out = Vec::with_capacity(self.running.len() * 2);
        for (sid, h) in self
            .running
            .iter()
            .filter(|(_, h)| h.live() && h.parked_report.is_none() && !h.proof_blocked())
        {
            let w = h.metrics.drain_window(now);
            if w.frames_dropped > 0 {
                out.push(AgentMsg::SessionTraceEvent {
                    session_id: sid.clone(),
                    ts_unix_ms,
                    event: "encoder.drop_detected".to_string(),
                    payload: serde_json::json!({
                        "frames_dropped": w.frames_dropped,
                        "window_ms": w.window_ms,
                    }),
                });
            }
            out.push(AgentMsg::session_metrics(sid.clone(), ts_unix_ms, &w, None));
        }
        out
    }

    /// Reset the state that belongs to ONE control-plane connection (#128).
    ///
    /// The manager now outlives a connection, so anything scoped to the old one
    /// has to be dropped explicitly rather than by the struct going away.
    /// `pending` is the load-bearing one: an assignment that never got its
    /// `session_start` is owned by a control plane that has since restarted, and
    /// it will re-drive the assign. Everything the caller re-derives per
    /// connection (readiness, codec report, source policy, warm-up handles) is
    /// assigned immediately after this and is not cleared here.
    ///
    /// Running sessions survive it; that is the whole point. The one exception is a
    /// restream in flight (amendment 59): its play id may be gone, so its runtime is
    /// declined.
    fn begin_connection(
        &mut self,
        gpu_inventory: Vec<crate::messages::GpuCapacity>,
        vram_targets: Vec<VramTarget>,
    ) {
        let dropped = self.pending.len();
        self.pending.clear();
        self.failed_rebuilds.clear();
        // As a pending start is dropped: the control plane may have reaped the play id, so
        // a restream in flight relabels nothing and builds nothing. The runtime, already
        // handed the adoption, is torn down as a declined one, its proof under its own id.
        self.drop_restreams("reconnected");
        // After the loop: a declined runtime holds its tools under its own id by now, and the
        // dropped play id's hold goes.
        crate::compat_tools::retain_holds(self.hold_owner, &|sid| self.running.contains_key(sid));
        #[cfg(test)]
        let gpu_inventory = if gpu_inventory.is_empty()
            && !self.gpu_inventory.is_empty()
            && self.keep_gpu_inventory
        {
            self.gpu_inventory.clone()
        } else {
            gpu_inventory
        };
        self.gpu_inventory = gpu_inventory;
        self.vram_targets = vram_targets;
        // The cache indexes by position over the inventory, so it must be
        // invalidated in lockstep with vram_targets or a sample is attributed to
        // the wrong physical GPU.
        self.vram_cache.invalidate();
        if dropped > 0 {
            info!(
                token = "pending-assignments-dropped",
                "dropped {dropped} pending assignment(s) from the previous connection; \
                 the control plane re-drives them"
            );
        }
        if !self.running.is_empty() {
            info!(
                token = "sessions-survived-reconnect",
                "carried {} running session(s) across the control-plane connection",
                self.running.len()
            );
        }
    }

    /// Signal every running session to stop. Called when the grace window expires
    /// with no control plane, and on a clean agent shutdown.
    ///
    /// Not called on an ordinary disconnect any more (#128): the control plane
    /// reconciles against `heartbeat.running_sessions` on reconnect, so a session
    /// the agent is still running is preserved rather than reaped.
    fn stop_all(&mut self) {
        self.drop_restreams("the agent is stopping");
        for (id, h) in &self.running {
            h.stop.store(true, Ordering::Relaxed);
            info!("signalling session {id} to stop");
        }
    }

    /// Handle a downstream control message; returns an optional reply (an ack)
    /// to send back to the control plane.
    fn handle_control(
        &mut self,
        ctrl: ControlMsg,
        evt_tx: &mpsc::Sender<(String, SessionEvent)>,
        diagnostic_tx: &DiagnosticEventTx,
    ) -> Option<AgentMsg> {
        match ctrl {
            ControlMsg::SessionAssign {
                id,
                session_id,
                gpu_index,
                kind,
                adopt_session_id,
                mut app,
                stream,
                resources,
                video_topology,
                transport,
                wt_token_hash,
                wt_token_expires_at,
                compat_tools,
                pyrowave,
            } => {
                if kind == Some(SessionKind::Unknown) {
                    warn!(
                        token = "session-assign-rejected",
                        "session {session_id} assignment rejected: unknown session kind"
                    );
                    return Some(ack(id, false, Some("unknown session kind".to_string())));
                }
                if !self.policy_session_ready {
                    return Some(ack(
                        id,
                        false,
                        Some("settings delivery not yet applied".to_string()),
                    ));
                }
                // #388: nor does one about to restart itself to finish host setup; the
                // exit would take the new session with it.
                if crate::restart::pending() {
                    warn!(
                        token = "session-assign-refused-restart-pending",
                        "session {session_id} assignment rejected: agent restarting to finish host setup"
                    );
                    return Some(ack(
                        id,
                        false,
                        Some(crate::restart::REFUSAL_REASON.to_string()),
                    ));
                }
                // A draining agent accepts no new sessions.
                if self.draining {
                    warn!(
                        token = "session-assign-refused-draining",
                        "session {session_id} assignment rejected: agent draining for GPU-global restart"
                    );
                    return Some(ack(
                        id,
                        false,
                        Some("agent draining for restart".to_string()),
                    ));
                }
                if let Some(refusal) = self.console_access.launch_refusal(video_topology) {
                    warn!(
                        token = "session-assign-rejected",
                        "session {session_id} assignment rejected: {refusal}"
                    );
                    return Some(ack(id, false, Some(refusal)));
                }
                if self
                    .home_cleanup
                    .as_ref()
                    .is_some_and(|ledger| ledger.has_record(&session_id))
                {
                    return Some(ack(
                        id,
                        false,
                        Some("session id already recorded".to_string()),
                    ));
                }
                // Raised BEFORE anything else in the assign path: a warm-up's NVENC
                // teardown must never overlap the encoder this session is about to
                // create (#489). The assign→start gap is the abort's budget.
                self.abort_any_warmup();
                // A probe running on this GPU must yield the moment a launch could
                // need it, well before the config below can fail — never delayed by,
                // or delaying, anything else in this arm (an unbounded channel send).
                if let Some(handle) = &self.probe_handle {
                    handle.launch_arrived(gpu_index);
                }
                let compat_mounts = crate::compat_tools::apply_assign(
                    &mut app.env,
                    compat_tools.as_ref(),
                    &session_id,
                    kind == Some(SessionKind::Parked),
                    self.hold_owner,
                );
                let container = match app_to_container(app, &self.mount_policy()) {
                    Ok(c) => c.map(|mut c| {
                        c.compat_tools = compat_mounts;
                        c
                    }),
                    Err(error) => {
                        warn!(
                            token = "session-assign-rejected",
                            "session {session_id} assignment rejected: {error:#}"
                        );
                        // Nothing was inserted into `pending`: tell the probe scheduler
                        // this GPU was never really claimed.
                        self.note_session_count();
                        return Some(ack(id, false, Some(error.to_string())));
                    }
                };
                if let Some(refusal) = crate::session::console_plan::topology_refusal(
                    video_topology,
                    container.as_ref().is_some_and(|c| c.direct_display),
                ) {
                    warn!(
                        token = "session-assign-rejected",
                        "session {session_id} assignment rejected: {refusal}"
                    );
                    self.note_session_count();
                    return Some(ack(id, false, Some(refusal)));
                }
                let params = match stream_to_params(stream) {
                    Ok(p) => p,
                    Err(error) => {
                        warn!(
                            token = "session-assign-rejected",
                            "session {session_id} assignment rejected: {error:#}"
                        );
                        self.note_session_count();
                        return Some(ack(id, false, Some(error.to_string())));
                    }
                };
                let mut cfg = SessionConfig::for_assignment_with(
                    &self.codec_stack().settings_on(gpu_index),
                    params,
                    container.clone(),
                );
                if let Err(error) = self.bind_assignment(gpu_index, &mut cfg) {
                    warn!(
                        token = "session-assign-rejected",
                        "session {session_id} assignment rejected: {error:#}"
                    );
                    self.note_session_count();
                    return Some(ack(id, false, Some(error.to_string())));
                }
                // #302 belt: the control plane guarantees `stream.codec` is in the
                // assigned GPU's codec set (agent-api.md amendment 12), but this is the
                // check behind that guarantee — a stale control-plane read of a GPU's set
                // (it can shrink faster than a report reaches the control plane, e.g.
                // right after an agent restart) must refuse here rather than let
                // `pipeline::resolve_effective_encoder` build a pipeline that fails later.
                // The decision (incl. the H.264 exemption) is `assign_codec_refusal`.
                if let Some(refusal) = assign_codec_refusal(
                    &session_id,
                    gpu_index,
                    cfg.stream.codec,
                    &self.gpu_codec_sets().sets,
                ) {
                    // guarded by assign_refusal_logs_the_codec_not_in_gpu_set_token
                    warn!(token = "assign-codec-not-in-gpu-set", "{}", refusal.log);
                    self.note_session_count();
                    return Some(ack(id, false, Some(refusal.ack_error)));
                }
                cfg.console_config = self.console_config.clone();
                cfg.video_topology = video_topology;
                cfg.kind = kind;
                // The wire carries no image_id on AppSpec, so resolve it from the
                // launch ref via the ImageManager's map. `None` on either side means
                // no seeding for this session, never an assignment failure.
                cfg.source_policy = self.source_policy.clone();
                cfg.image_id = container
                    .as_ref()
                    .and_then(|c| self.image_mgr.image_id_for_ref(&c.image));
                let image = container
                    .as_ref()
                    .map(|c| c.image.clone())
                    .unwrap_or_else(|| "<none>".to_string());
                let (vram, slots) = resources
                    .map(|r| (r.vram_mb, r.encode_slots))
                    .unwrap_or((0, 0));
                info!(
                    "session {session_id} assigned: {}x{}@{}, gpu_index={gpu_index}, \
                     image={image}, reserved vram={vram}MB slots={slots}",
                    cfg.stream.width, cfg.stream.height, cfg.stream.fps
                );
                if let Some(ledger) = self.home_cleanup.as_mut() {
                    match ledger.record_active(&session_id) {
                        Ok(true) => {}
                        Ok(false) => {
                            warn!(
                                token = "session-assign-already-recorded",
                                "session {session_id} assignment refused: the home-cleanup \
                                 ledger already holds an active record for this id"
                            );
                            return Some(ack(
                                id,
                                false,
                                Some("session id already recorded".to_string()),
                            ));
                        }
                        Err(error) => {
                            warn!(
                                token = "session-assign-admission-unavailable",
                                "session {session_id} assignment refused: durable session \
                                 admission unavailable: {error:#}"
                            );
                            return Some(ack(
                                id,
                                false,
                                Some("durable session admission unavailable".to_string()),
                            ));
                        }
                    }
                }
                // Preparation belongs to the runtime executor, not this connection.
                // Retain its observation so session_start cannot race or ignore it.
                let preparation = if let Some(spec) = container {
                    match crate::runtime::configured() {
                        Ok(runtime) => {
                            Some(runtime.ensure_image(spec.image, Duration::from_secs(600)))
                        }
                        Err(error) => {
                            warn!(
                                token = "session-assign-runtime-unavailable",
                                "session {session_id} assignment refused: the runtime \
                                 configuration is unavailable: {error:#}"
                            );
                            self.note_session_count();
                            return Some(ack(id, false, Some(error.to_string())));
                        }
                    }
                } else {
                    None
                };
                if transport.as_deref() == Some("webtransport") {
                    let expires = wt_token_expires_at
                        .as_deref()
                        .and_then(crate::webtransport::parse_expiry);
                    match (crate::webtransport::listener(), wt_token_hash, expires) {
                        (Some(listener), Some(hash), Some(expires)) => {
                            listener.registry().assign(&session_id, &hash, expires);
                            cfg.webtransport = true;
                            cfg.pyrowave = pyrowave;
                        }
                        // The session is sound; its client falls back to WebRTC (agent-api.md).
                        _ => {
                            warn!(
                                token = "webtransport-assign-unserved",
                                "session {session_id}: assigned WebTransport, which this agent \
                             cannot serve now; its client falls back to WebRTC"
                            );
                            // Queued, so it goes out after this assign's ack.
                            if let Some(reports) = &self.client_reports {
                                let _ = reports.send(ClientReport::standing(&session_id, None));
                            }
                            self.prune_unserved();
                            self.wt_unserved.insert(session_id.clone());
                        }
                    }
                }
                self.pending.insert(
                    session_id,
                    PendingAssignment {
                        cfg,
                        assigned_at: Instant::now(),
                        preparation,
                        gpu_index,
                        adopt: adopt_session_id,
                    },
                );
                self.note_session_count();
                Some(ack(id, true, None))
            }
            ControlMsg::SessionStart { id, session_id } if self.begin_restream(&session_id) => {
                Some(ack(id, true, None))
            }
            ControlMsg::SessionStart { id, session_id } => match self.pending.remove(&session_id) {
                Some(PendingAssignment {
                    mut cfg,
                    preparation,
                    gpu_index,
                    adopt,
                    ..
                }) => {
                    // The assign already raised this, but a `session_start` for an
                    // assignment that landed on a previous connection would not have.
                    self.abort_any_warmup();
                    if let Some(handle) = &self.probe_handle {
                        handle.launch_arrived(gpu_index);
                    }
                    // Amendment 39: take the runtime over, or build fresh once it is gone.
                    let mut after: Option<Arc<AtomicBool>> = None;
                    if let Some(from) = adopt {
                        match self.adopt_runtime(&session_id, &from, gpu_index, &cfg) {
                            Adoption::Adopted => return Some(ack(id, true, None)),
                            Adoption::Fresh { after: exited } => after = exited,
                        }
                    }
                    let proof_gate = after.clone().filter(|_| self.home_cleanup.is_some());
                    let stop = Arc::new(AtomicBool::new(false));
                    let (adopt_tx, adopt_rx) = std::sync::mpsc::channel::<AdoptRequest>();
                    let exited = Arc::new(AtomicBool::new(false));
                    let exited_flag = exited.clone();
                    let runtime_stream = cfg.stream.clone();
                    let built = (cfg.stream.width, cfg.stream.height, cfg.stream.fps);
                    let app_boot_timeout = cfg.app_boot_timeout;
                    let runtime_webtransport = cfg.webtransport;
                    let runtime_region_env = region_env(cfg.container.as_ref());
                    let runtime_compat_tools = cfg
                        .container
                        .as_ref()
                        .map(|c| c.compat_tools.clone())
                        .unwrap_or_default();
                    let kind = cfg.kind;
                    let (sig_in_tx, sig_in_rx) = std::sync::mpsc::channel::<RelaySignal>();
                    let (swap_tx, swap_rx) = std::sync::mpsc::channel::<SwapRequest>();
                    let (display_tx, display_rx) =
                        std::sync::mpsc::channel::<DisplayUpdateRequest>();
                    let (capture_tx, capture_rx) = std::sync::mpsc::channel::<CaptureRequest>();
                    let capture_slot = CaptureSlot::new();
                    // Shared telemetry: the runner's encode probes write it, the
                    // heartbeat drains it. Seeded with the ABR mode (so every window
                    // reports it rather than deriving it) and the target fps (so the
                    // adaptation classifier scales the per-frame encode budget).
                    let metrics = Arc::new(SessionMetrics::new(
                        cfg.abr_mode.as_str(),
                        cfg.stream.fps.max(1) as u32,
                    ));
                    let home_refs = Self::home_refs_of(&cfg);
                    self.add_live_refs(&home_refs);
                    let video_topology = cfg.video_topology;
                    let codec = cfg.stream.codec;
                    // Snapshotted before `cfg` moves into the runner thread, because the
                    // ack must be produced before the runner has built the encode
                    // pipeline that owns the real `ScaleStage`. Both sides go through
                    // `scale_stage::supports_external_resize`, so they cannot disagree.
                    // A local-only session has no encode pipeline, hence no lever.
                    let display_state = crate::session::runner::SessionDisplayState::new(
                        (cfg.stream.width, cfg.stream.height),
                        cfg.video_topology != crate::messages::VideoTopology::LocalOnly
                            && crate::session::pipeline::external_resize_supported(&cfg),
                    );
                    let stop_handle = stop.clone();
                    let metrics_handle = metrics.clone();
                    let evt_tx2 = evt_tx.clone();
                    let diagnostic_tx2 = diagnostic_tx.clone();
                    // #409: a panicking runner emits no terminal event, so
                    // `drop_running` never runs and the session slot leaks for the life
                    // of the WS connection. Contain it here.
                    let runner = self.runner.clone();
                    let panic_tx = evt_tx.clone();
                    let panic_sid = session_id.clone();
                    let exit_wake = {
                        #[cfg(test)]
                        {
                            (!self.drop_runner_exit_signal).then(|| self.runner_exit_wake.clone())
                        }
                        #[cfg(not(test))]
                        {
                            Some(self.runner_exit_wake.clone())
                        }
                    };
                    // Named: an unnamed thread keeps its creator's name, and a crash in
                    // the runner then reads as a tokio worker's.
                    let thread = std::thread::Builder::new()
                        .name("quasar-session".into())
                        .spawn(move || {
                        // Declared first so it drops last — after `catch_unwind` and every
                        // captured local below have unwound and dropped.
                        let _exit_guard = RunnerExitGuard {
                            exited: exited_flag,
                            wake: exit_wake,
                        };
                        let (panic_tx, panic_sid) = (panic_tx, panic_sid);
                        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                            || {
                                // The runtime it was to adopt shares its managed home: it
                                // must be gone before this session's container starts.
                                if let Some(after) = after {
                                    let deadline = Instant::now() + ADOPT_RELEASE_WAIT;
                                    if let Some(event) = await_adopted_release(&after, &stop, deadline) {
                                        let _ = evt_tx2.try_send((panic_sid.clone(), event));
                                        return;
                                    }
                                }
                                if let Some(preparation) = preparation {
                                    let image = cfg
                                        .container
                                        .as_ref()
                                        .map(|c| c.image.clone())
                                        .unwrap_or_default();
                                    if let Err(error) = await_image_preparation(
                                        &panic_sid,
                                        preparation,
                                        || {
                                            crate::runtime::configured().map(|runtime| {
                                                runtime
                                                    .ensure_image(image.clone(), Duration::from_secs(600))
                                            })
                                        },
                                        &stop,
                                        &crate::session::teardown::RetryBudget::new(
                                            crate::runtime::LAUNCH_BUSY_BUDGET,
                                        ),
                                        crate::session::teardown::STOP_PAUSE,
                                    ) {
                                        let event = if error.kind
                                            == crate::runtime::ErrorKind::Cancelled
                                        {
                                            SessionEvent::Stopped {
                                                bytes_used: None,
                                                detail: None,
                                            }
                                        } else {
                                            SessionEvent::Failed(format!("image preparation failed: {error}; reconcile engine state before retrying"))
                                        };
                                        let _ = evt_tx2.try_send((panic_sid.clone(), event));
                                        return;
                                    }
                                    if let Some(container) = cfg.container.as_mut() {
                                        container.require_local_image = true;
                                    }
                                }
                                if stop.load(Ordering::Relaxed) {
                                    let _ = evt_tx2.try_send((
                                        panic_sid.clone(),
                                        SessionEvent::Stopped {
                                            bytes_used: None,
                                            detail: None,
                                        },
                                    ));
                                    return;
                                }
                                runner(
                                    panic_sid.clone(),
                                    cfg,
                                    evt_tx2,
                                    diagnostic_tx2,
                                    stop,
                                    sig_in_rx,
                                    swap_rx,
                                    display_rx,
                                    capture_rx,
                                    metrics,
                                    adopt_rx,
                                );
                            },
                        ));
                        if let Err(payload) = outcome {
                            let text = panic_payload_text(payload.as_ref());
                            error!(
                                token = "session-runner-panicked",
                                "session {panic_sid} runner thread panicked: {text}"
                            );
                            // `try_send`, never `blocking_send`: a full lane (or a gone
                            // loop) would park this thread forever, and a thread that
                            // never finishes is what the sweep cannot reap. Dropping
                            // the event is safe — the sweep is the backstop.
                            let event =
                                SessionEvent::Failed(format!("runner thread panicked: {text}"));
                            if panic_tx.try_send((panic_sid.clone(), event)).is_err() {
                                error!(
                                    token = "session-panic-event-undeliverable",
                                    "session {panic_sid}: could not deliver the panic failure \
                                     event; the heartbeat reconciliation sweep will reap the slot"
                                );
                            }
                        }
                    })
                    // What `std::thread::spawn` does on failure.
                    .expect("failed to spawn the session runner thread");
                    self.running.insert(
                        session_id.clone(),
                        RunningHandle {
                            stop: stop_handle,
                            sig: sig_in_tx,
                            swap: swap_tx,
                            display: display_tx,
                            capture: capture_tx,
                            capture_slot,
                            display_state,
                            metrics: metrics_handle,
                            home_refs,
                            video_topology,
                            thread: Some(thread),
                            finished_seen_at: None,
                            gpu_index,
                            codec,
                            reached_running: false,
                            pending_home_terminal: None,
                            pending_home_terminal_retry: None,
                            adopt: adopt_tx,
                            kind,
                            held: None,
                            runtime_id: session_id.clone(),
                            adopted: Vec::new(),
                            swapping: false,
                            stream: runtime_stream,
                            region_env: runtime_region_env,
                            swap_region_env: None,
                            compat_tools: runtime_compat_tools,
                            exited,
                            home_released: Arc::new(AtomicBool::new(false)),
                            proof_gate,
                            parked_report: None,
                            built,
                            restreaming: None,
                            lifecycle: crate::session::lifecycle::Tracker::new(app_boot_timeout),
                            webtransport: runtime_webtransport,
                        },
                    );
                    self.health.set_sessions(self.running.len());
                    self.note_session_count();
                    // #419: the per-cycle RSS series. Sampling at start as well as at
                    // teardown brackets the session's own transient allocation, so the
                    // delta between successive `start` samples is the retention.
                    crate::memstat::log_session_boundary("start", &session_id);
                    Some(ack(id, true, None))
                }
                None => {
                    warn!(
                        token = "session-start-unknown",
                        "session_start for unknown session {session_id}"
                    );
                    Some(ack(
                        id,
                        false,
                        Some(format!("no assignment for session {session_id}")),
                    ))
                }
            },
            ControlMsg::SessionTransportToken {
                id,
                session_id,
                wt_token_hash,
                wt_token_expires_at,
            } => {
                let held = match (
                    crate::webtransport::listener(),
                    crate::webtransport::parse_expiry(&wt_token_expires_at),
                ) {
                    (Some(listener), Some(expires)) => {
                        listener
                            .registry()
                            .add_token(&session_id, &wt_token_hash, expires)
                    }
                    _ => false,
                };
                Some(ack(
                    id,
                    held,
                    (!held).then(|| "no WebTransport session held".to_string()),
                ))
            }
            ControlMsg::SessionStop {
                id,
                session_id,
                reason,
            } => {
                end_webtransport(&session_id);
                self.stop_mid_restream(&session_id, evt_tx, diagnostic_tx);
                let adopted_away = self.adopted_by_another(&session_id);
                if let Some(ledger) = self.home_cleanup.as_mut() {
                    if let Some(terminal) = ledger.state(&session_id) {
                        self.home_cleanup_reports
                            .push(qualified_home_terminal(&session_id, terminal));
                        return Some(ack(id, true, None));
                    }
                    if adopted_away {
                        // Its runtime lives on under the session that adopted it (amendment
                        // 39): there is nothing of its own to stop, and no proof yet.
                        debug!("session {session_id}: stop for an adopted runtime's old id; nothing to do");
                        return Some(ack(id, true, None));
                    }
                    if !self.running.contains_key(&session_id) {
                        // No runner can still create a source. This includes a
                        // lost assign frame and a never-recorded ID. Persist
                        // retirement before reporting a terminal state.
                        let terminal = match ledger
                            .retire(&session_id, crate::home_cleanup::TerminalKind::Stopped)
                        {
                            Ok(value) => value,
                            Err(_) => {
                                return Some(ack(
                                    id,
                                    false,
                                    Some("durable session retirement unavailable".to_string()),
                                ))
                            }
                        };
                        if self.pending.remove(&session_id).is_some() {
                            info!(
                                token = "session-stop-dropped-assignment",
                                "session {session_id}: stop dropped a pending assignment that had not started"
                            );
                            self.note_session_count();
                        }
                        self.home_cleanup_reports
                            .push(qualified_home_terminal(&session_id, terminal));
                        return Some(ack(id, true, None));
                    }
                }
                if self.pending.remove(&session_id).is_some() {
                    info!(
                        token = "session-stop-dropped-assignment",
                        "session {session_id}: stop dropped a pending assignment that had not started"
                    );
                    self.note_session_count();
                }
                if let Some(h) = self.running.get_mut(&session_id) {
                    h.stop.store(true, Ordering::Relaxed);
                    crate::session::teardown::deadline(&h.runtime_id);
                    if let Some(held) = h.held.as_mut() {
                        // Amendment 39: a stop for an ended session releases its runtime.
                        held.released = true;
                        info!("session {session_id}: held runtime released (reason={reason})");
                    } else {
                        info!("session {session_id} stop requested (reason={reason})");
                    }
                }
                Some(ack(id, true, None))
            }
            ControlMsg::SessionSwapApp {
                id,
                session_id,
                app,
                in_place,
                swap_id,
            } => {
                let reply = self.swap_app(id, &session_id, app, in_place);
                let refused = matches!(&reply, AgentMsg::Ack { ok: false, .. });
                if let Some(h) = self.running.get_mut(&session_id).filter(|h| h.live()) {
                    if refused {
                        h.lifecycle.swap_rejected();
                    } else {
                        h.lifecycle.swap_received(swap_id.clone());
                    }
                }
                self.queue_lifecycle(&session_id);
                Some(reply)
            }
            ControlMsg::SessionDisplayUpdate {
                id,
                session_id,
                render_width,
                render_height,
                ui_scale,
                stream_width,
                stream_height,
            } => {
                // agent-api.md `session_display_update`. Same rejected-is-a-no-op
                // contract as the swap: a rejection acks
                // {ok:false, "display_update_rejected: …"} and never fails the session.
                //
                // Validation is SYNCHRONOUS against the handle's pinned encode size so
                // a bad number gets a real ok:false. LIMITATION: a compositor image
                // predating the render-size properties cannot be detected before the
                // ack — that acks ok:true while nothing changes and the runner warns.
                // The metrics echo is written only when the properties were taken, so
                // `session_metrics` still tells the truth.
                //
                // `stream_*` is both-or-neither, caught before the request is formed.
                let stream = match (stream_width, stream_height) {
                    (Some(w), Some(h)) => Some((w, h)),
                    (None, None) => None,
                    _ => {
                        return Some(ack(
                            id,
                            false,
                            Some(
                                "display_update_rejected: stream_width and stream_height \
                                 must be sent together"
                                    .to_string(),
                            ),
                        ));
                    }
                };
                let req = DisplayUpdateRequest {
                    render_width,
                    render_height,
                    ui_scale,
                    stream,
                };
                match self.running.get_mut(&session_id).filter(|h| h.live()) {
                    Some(h) => {
                        // Render and external are independent axes, each bounded only by
                        // the launch size — see `validate_display_update`.
                        let eff = match validate_display_update(&req, &h.display_state) {
                            Ok(eff) => eff,
                            Err(why) => {
                                warn!(
                                    token = "display-update-rejected",
                                    "session {session_id} display update rejected: {why}"
                                );
                                return Some(ack(
                                    id,
                                    false,
                                    Some(format!("display_update_rejected: {why}")),
                                ));
                            }
                        };
                        match h.display.send(eff) {
                            Ok(()) => {
                                // Fold forward ONLY on a successful hand-off, so the
                                // next update is validated against the state the runner
                                // is actually about to be in.
                                h.display_state.apply(&eff);
                                info!("session {session_id} display update accepted: {eff:?}");
                                Some(ack(id, true, None))
                            }
                            Err(_) => Some(ack(
                                id,
                                false,
                                Some(format!(
                                    "display_update_rejected: session {session_id} runner is gone"
                                )),
                            )),
                        }
                    }
                    None => Some(ack(
                        id,
                        false,
                        Some(format!(
                            "display_update_rejected: session {session_id} is not running"
                        )),
                    )),
                }
            }
            ControlMsg::SessionCapture {
                id,
                session_id,
                capture_id,
                kind,
                budget,
                params,
            } => {
                // The ack means ARMED, not DONE: `ok:true` says a capture is running and
                // its `diag.<kind>` trace event follows on the reliable lane. So every
                // refusal must be answerable without the runner — `capture::admit`
                // reserves the single-flight slot here, making `busy` a fact about the
                // state the runner will observe rather than a guess.
                //
                // A rejected capture is a pure no-op: it never touches the pipeline and
                // can never fail the session (#270 — the old host-side deep probe could
                // crash a stream; nothing on this surface can).
                let Some(handle) = self.running.get(&session_id).filter(|h| h.live()) else {
                    warn!(
                        token = "capture-session-not-running",
                        "session_capture for a session that is not running: {session_id}"
                    );
                    return Some(ack(id, false, Some("no_such_session".to_string())));
                };
                // A local-only session has no encode pipeline, so every kind is
                // `unsupported` — decided from the handle's topology, never by asking
                // the runner.
                let has_encode_pipeline = handle.video_topology != VideoTopology::LocalOnly;
                if let Err(why) = capture::admit(&kind, has_encode_pipeline, &handle.capture_slot) {
                    warn!(
                        token = "capture-refused",
                        "session {session_id} capture {capture_id} ({}) refused: {}",
                        kind.as_str(),
                        why.as_str()
                    );
                    return Some(ack(id, false, Some(why.as_str().to_string())));
                }
                let req = CaptureRequest {
                    capture_id: capture_id.clone(),
                    kind,
                    budget,
                    params,
                    slot: handle.capture_slot.clone(),
                };
                let kind_name = req.kind.as_str().to_string();
                match handle.capture.send(req) {
                    Ok(()) => {
                        info!(
                            "session {session_id} capture {capture_id} ({kind_name}) armed \
                             (budget {} bytes / {} ms)",
                            budget.max_bytes, budget.max_ms
                        );
                        Some(ack(id, true, None))
                    }
                    Err(_) => {
                        // The runner went away between the topology read and the send.
                        // Hand the slot back or this session can never be captured again.
                        handle.capture_slot.release();
                        warn!(
                            token = "capture-runner-gone",
                            "session {session_id} capture {capture_id}: runner is gone"
                        );
                        Some(ack(id, false, Some("no_such_session".to_string())))
                    }
                }
            }
            ControlMsg::Signaling {
                session_id,
                attachment_id,
                msg,
            } => {
                if let Some(h) = self.running.get(&session_id).filter(|h| h.live()) {
                    let raw = serde_json::to_string(&msg).unwrap_or_default();
                    match SignalMsg::from_json(&raw) {
                        Ok(sig) => {
                            if h.sig
                                .send(RelaySignal {
                                    session_id: session_id.clone(),
                                    msg: sig,
                                    // Anything but a non-empty string is an unstamped
                                    // envelope, never a refused frame (amendment 111 H2).
                                    attachment_id: attachment_id
                                        .as_str()
                                        .filter(|a| !a.is_empty())
                                        .map(str::to_string),
                                    connection: self.connection.clone(),
                                })
                                .is_err()
                            {
                                warn!(
                                    token = "signaling-channel-dropped",
                                    "session {session_id}: runner dropped sig channel"
                                );
                            }
                        }
                        Err(e) => warn!(
                            token = "signaling-relay-malformed",
                            "malformed relay signaling for {session_id}: {e}"
                        ),
                    }
                } else {
                    warn!(
                        token = "signaling-relay-unknown-session",
                        "relay signaling for unknown/not-running session {session_id}"
                    );
                }
                None // no ack for signaling relay messages
            }
            ControlMsg::Error { code, message } => {
                error!(
                    token = "control-plane-error",
                    "control plane error: {code}: {message}"
                );
                None
            }
            ControlMsg::ConfigUpdate {
                settings,
                settings_delivery_id,
                console_config,
                source_policies,
            } => {
                let mut feature_error = None;
                if let (Some(policy), Some(snapshot)) =
                    (&self.source_policy, source_policies.as_ref())
                {
                    policy.apply(snapshot);
                }
                // #194: re-derive from the env baseline, then overlay the host's sparse
                // overrides (agent-api.md `config_update` sends only those). An absent
                // key keeps the env value, so a cleared override reverts to env rather
                // than to the catalog default and a host's QUASAR_ENCODER survives.
                // A console-only PATCH sends settings as JSON null; that must NOT
                // rebaseline and silently undo a persisted encoder override.
                if !settings.is_null() {
                    if let Some(policy) = self.policy_agent.as_mut() {
                        let result = policy.apply_legacy_overlay(
                            &self.deployment_baseline,
                            &mut self.runtime_settings,
                            &settings,
                            settings_delivery_id.as_deref(),
                        );
                        match result {
                            Ok(conflict) => {
                                self.policy_delivery_ack = settings_delivery_id;
                                self.policy_ready_unless_uncertain =
                                    match &self.policy_accepted_groups {
                                        Some(groups) => {
                                            self.policy_inventory_complete
                                                && policy.sticky_groups_accepted(groups)
                                                && (!groups.is_empty() || !policy.has_seed())
                                        }
                                        None => !policy.has_sticky_ownership(),
                                    };
                                self.policy_session_ready = self.policy_ready_unless_uncertain
                                    && !policy.has_uncertain_restart();
                                if let Some(group) = conflict {
                                    feature_error = Some(AgentMsg::ConfigPolicyFeatureError {
                                        code: "attempt_conflict".into(),
                                        group: Some(group),
                                        connection_incarnation: policy
                                            .connection_incarnation()
                                            .into(),
                                    });
                                }
                            }
                            Err(code) => {
                                self.policy_session_ready = false;
                                self.policy_ready_unless_uncertain = false;
                                feature_error = Some(AgentMsg::ConfigPolicyFeatureError {
                                    code,
                                    group: None,
                                    connection_incarnation: policy.connection_incarnation().into(),
                                });
                            }
                        }
                    } else {
                        let mut next = self.deployment_baseline.clone();
                        next.apply_json(&settings);
                        self.runtime_settings = next;
                    }
                    if let Some(policy) = &self.source_policy {
                        policy.update_root(&self.runtime_settings.home_root);
                    }
                    info!(
                        "runtime settings updated: encoder={:?} gop={} abr_mode={} \
                         target_usage={} home_root={:?}",
                        self.runtime_settings.encoder,
                        self.runtime_settings.gop,
                        self.runtime_settings.abr_mode.as_str(),
                        self.runtime_settings.target_usage,
                        self.runtime_settings.home_root
                    );
                }
                // Latch for the next session build. Absent ⇒ keep the current value.
                if let Some(cc) = console_config {
                    info!(
                        "console config updated: enabled={} output_id={:?} input_devices={} auto_start_on_display={} default_app={:?}",
                        cc.enabled,
                        cc.output_id,
                        cc.input_devices,
                        cc.auto_start_on_display,
                        cc.default_app
                    );
                    // #411: the DDC power probe forks `ddcutil` per connected connector
                    // on the 2 s hotplug poll, and nothing consumes a reading unless
                    // console mode is on — latch it so `ddc` can short-circuit.
                    crate::ddc::set_console_enabled(cc.enabled);
                    crate::readiness::console::set_config(
                        cc.output_id.clone(),
                        cc.input_devices.clone(),
                    );
                    self.console_access.request(cc.enabled);
                    // The control plane's capacity-report diff is the primary stop path
                    // for a local-only session, but its tracker is in-memory and lost on
                    // a control-plane restart. Stopping them here too means such a
                    // session can never outlive the config that authorized it.
                    if !cc.enabled {
                        for (id, h) in &self.running {
                            if h.video_topology == crate::messages::VideoTopology::LocalOnly {
                                h.stop.store(true, Ordering::Relaxed);
                                info!("console mode disabled: stopping local-only console session {id}");
                            }
                        }
                    }
                    self.console_config = Some(cc);
                }
                feature_error // no ordinary config_update ack
            }
            ControlMsg::ConfigPolicyOffer {
                attempt_id,
                host_id,
                boot_incarnation,
                connection_incarnation,
                group,
                revision,
                content_sha256,
                scope,
                expires_at,
                prerequisites_sha256,
                prerequisites,
                settings,
                resolved_settings,
            } => {
                let offer = crate::policy::Offer {
                    attempt_id,
                    host_id,
                    boot_incarnation,
                    connection_incarnation,
                    group,
                    revision,
                    content_sha256,
                    scope,
                    expires_at,
                    prerequisites_sha256,
                    prerequisites,
                    settings,
                    resolved_settings,
                };
                let restart_idle = self.restart_idle();
                let readiness = self.readiness.merged();
                let hardware = crate::policy::HardwareEvidence {
                    gpus: &self.gpu_inventory,
                    readiness: &readiness,
                };
                let reply = self.policy_agent.as_mut().map(|policy| {
                    if offer.scope == "restart" {
                        policy.accept_restart(
                            offer,
                            &self.runtime_settings,
                            restart_idle,
                            Some(hardware),
                        )
                    } else {
                        policy.accept(offer, &mut self.runtime_settings)
                    }
                });
                if matches!(&reply, Some(AgentMsg::ConfigPolicyState { phase, .. }) if phase == "applied")
                {
                    // The same launch boundary as the legacy map path: new homes
                    // seed from the new root's templates, and a probe input
                    // (`zerocopy`) withdraws its evidence until re-probed.
                    if let Some(policy) = &self.source_policy {
                        policy.update_root(&self.runtime_settings.home_root);
                    }
                    self.notify_probe_inputs_if_changed();
                }
                reply
            }
            ControlMsg::ConfigPolicyRelease {
                attempt_id,
                boot_incarnation,
                connection_incarnation,
            } => {
                let policy = self.policy_agent.as_mut()?;
                let reply = policy.release(&attempt_id, &boot_incarnation, &connection_incarnation);
                let uncertain = policy.has_uncertain_restart();
                Some(match reply {
                    Ok(state) => {
                        info!(token = "policy-recovery-released", attempt_id = %attempt_id,
                            "administrator released the uncertain restart record");
                        self.policy_session_ready =
                            self.policy_ready_unless_uncertain && !uncertain;
                        state
                    }
                    Err(code) => {
                        warn!(token = "policy-recovery-release-refused", attempt_id = %attempt_id, code = %code,
                            "recovery release refused");
                        AgentMsg::ConfigPolicyFeatureError {
                            code,
                            group: None,
                            connection_incarnation,
                        }
                    }
                })
            }
            ControlMsg::ConfigPolicyJournalInventoryRequest {
                inventory_id,
                boot_incarnation,
                connection_incarnation,
                cursor,
            } => self.policy_agent.as_mut().map(|policy| {
                match policy.inventory_page(
                    &inventory_id,
                    &boot_incarnation,
                    &connection_incarnation,
                    cursor.as_deref(),
                ) {
                    Ok(page) => {
                        if matches!(
                            &page,
                            AgentMsg::ConfigPolicyJournalInventoryPage {
                                next_cursor: None,
                                ..
                            }
                        ) {
                            self.policy_inventory_complete = true;
                        }
                        page
                    }
                    Err(code) => AgentMsg::ConfigPolicyFeatureError {
                        code,
                        group: None,
                        connection_incarnation,
                    },
                }
            }),
            // `restart` is intercepted in the receive loop (so the ack flushes
            // before the process exits); it never reaches here in practice.
            ControlMsg::Restart { .. } => None,
            // The ImageManager acks immediately and pulls/removes on its own thread.
            ControlMsg::ImageEnsure {
                id,
                image_id,
                registry_ref,
                version,
            } => Some(
                self.image_mgr
                    .handle_ensure(id, image_id, registry_ref, version),
            ),
            ControlMsg::ImageRemove { id, image_id } => {
                Some(self.image_mgr.handle_remove(id, image_id))
            }
            ControlMsg::ImageInventoryReconcile { id, identities } => {
                self.image_mgr.handle_inventory_reconcile(id, identities)
            }
            ControlMsg::ImageCleanup {
                id,
                attempt_id,
                image_id,
                version,
                image_ref,
                runtime_image_id,
                expected_generation,
            } => self.image_mgr.handle_cleanup(
                id,
                crate::images::cleanup_attempt(
                    attempt_id,
                    image_id,
                    version,
                    image_ref,
                    runtime_image_id,
                    expected_generation,
                ),
            ),
            ControlMsg::ImageCleanupJournalRequest { id, attempt_ids } => Some(
                self.image_mgr
                    .handle_cleanup_journal_request(id, attempt_ids),
            ),
            ControlMsg::ImageCleanupStateAck {
                id,
                attempt_id,
                generation,
            } => Some(
                self.image_mgr
                    .handle_cleanup_state_ack(id, attempt_id, generation),
            ),
            // Same shape as ImageEnsure: acks immediately, then downloads the context
            // and runs `docker build` on its own thread.
            ControlMsg::ImageBuild {
                id,
                image_id,
                context_url,
                context_subdir,
                dockerfile,
                build_args,
                local_tag,
                version,
            } => Some(self.image_mgr.handle_build(
                id,
                image_id,
                context_url,
                context_subdir,
                dockerfile,
                build_args,
                local_tag,
                version,
            )),
            // The updater does the work; the agent validates, acks acceptance and
            // relays. It never recreates itself and runs no compose command.
            ControlMsg::ReleaseApply {
                id,
                request_id,
                release,
                components,
                force,
            } => Some(
                self.release_mgr
                    .handle_apply(id, request_id, release, components, force),
            ),
            ControlMsg::HostRemove { id, request_id } => {
                Some(crate::host_remove::handle(id, &request_id))
            }
            ControlMsg::Registered { .. } => {
                warn!(
                    token = "duplicate-registered",
                    "unexpected duplicate 'registered' message"
                );
                None
            }
            ControlMsg::Unknown => None,
        }
    }

    /// #409: heartbeat-tick reconciliation sweep. Two independent leaks, one pass:
    ///
    /// 1. `running` entries whose runner thread is gone — reaped only after
    ///    `runner_grace` since the thread was FIRST seen finished, so the ordinary
    ///    terminal path is never mistaken for one. Each yields a synthetic
    ///    `session_state{failed}` so the control plane converges too.
    /// 2. `pending` assignments never started — see [`PENDING_ASSIGNMENT_TTL`].
    ///
    /// The durations are parameters, not the consts, so tests need not sleep.
    fn reconcile(
        &mut self,
        now: Instant,
        runner_grace: Duration,
        pending_ttl: Duration,
        evt_tx: &mpsc::Sender<(String, SessionEvent)>,
        diagnostic_tx: &DiagnosticEventTx,
    ) -> Vec<AgentMsg> {
        let mut abandoned: Vec<String> = Vec::new();
        let mut overdue: Vec<(String, String, u32)> = Vec::new();
        for (sid, h) in self.running.iter_mut() {
            // A stop the agent decided itself (drain, shutdown, a declined runtime) starts
            // its deadline here; `session_stop` already started its own.
            if h.stop.load(Ordering::Relaxed) {
                crate::session::teardown::deadline(&h.runtime_id);
            }
            if !h.runner_finished() {
                if let Some(attempt) = crate::session::teardown::kill_due(&h.runtime_id, now) {
                    overdue.push((sid.clone(), h.runtime_id.clone(), attempt));
                }
            }
            // A restream in flight is bounded by its own deadline, not the held TTL.
            let restreaming = h.restreaming.is_some();
            if let Some(held) = h.held.as_mut().filter(|held| {
                !restreaming
                    && !held.released
                    && now.saturating_duration_since(held.since) >= HELD_RUNTIME_TTL
            }) {
                held.released = true;
                h.stop.store(true, Ordering::Relaxed);
                info!(
                    token = "held-runtime-released",
                    "session {sid}: no session adopted its held runtime within {}s; releasing it",
                    HELD_RUNTIME_TTL.as_secs()
                );
            }
            if h.proof_blocked() {
                // Its report waits for the proof; a reap would send one ahead of it.
                continue;
            }
            if let Some(event) = h.parked_report.take() {
                // Proof was delivered, so re-queue any parked report that missed a full lane.
                if let Err(mpsc::error::TrySendError::Full((_, event))) =
                    evt_tx.try_send((sid.clone(), event))
                {
                    h.parked_report = Some(event);
                }
                continue;
            }
            let finished = h.runner_finished();
            if !finished {
                // A thread cannot un-finish, but clearing keeps the field honest.
                h.finished_seen_at = None;
                continue;
            }
            if self.home_cleanup.is_some() && h.pending_home_terminal.is_some() {
                abandoned.push(sid.clone());
                continue;
            }
            match h.finished_seen_at {
                None => h.finished_seen_at = Some(now),
                Some(seen) => {
                    if now.duration_since(seen) >= runner_grace {
                        abandoned.push(sid.clone());
                    }
                }
            }
        }
        for (sid, runtime_id, attempt) in overdue {
            self.force_overdue_teardown(&sid, runtime_id, attempt);
        }
        let mut out = Vec::with_capacity(abandoned.len());
        for sid in abandoned {
            // A held runtime's session already ended `stopped`: its runner's end is the
            // release, never a failure (amendment 39).
            let held = self.running.get(&sid).is_some_and(|h| !h.live());
            // A restream its runner never answered, past the grace an answer had to drain in:
            // settled here, so the play session builds fresh.
            let why = "the runtime's runner ended without answering";
            let failure = RestreamFailure::new("runtime", why);
            self.restream_failed(&sid, failure, evt_tx, diagnostic_tx);
            if held && self.home_cleanup.is_none() {
                info!("session {sid}: the held runtime's runner ended; released");
                self.drop_running(&sid);
                continue;
            }
            if self.home_cleanup.is_some() {
                // The runner is gone: its client is told now, not once the proof lands.
                end_webtransport(&sid);
                let (event, raw_swap_id) = self
                    .running
                    .get_mut(&sid)
                    .and_then(|h| h.pending_home_terminal.take())
                    .unwrap_or_else(|| {
                        let ev = if held {
                            SessionEvent::Stopped {
                                bytes_used: None,
                                detail: None,
                            }
                        } else {
                            SessionEvent::Failed(
                                "runner thread ended without reporting a terminal state"
                                    .to_string(),
                            )
                        };
                        (ev, None)
                    });
                if let Some(message) = self.prove_home_terminal(&sid, event, raw_swap_id) {
                    out.push(message);
                }
                continue;
            }
            error!(
                token = "session-runner-no-terminal-event",
                "session {sid}: runner thread ended without a terminal event \
                 (panic or abandoned runner); reaping the session slot"
            );
            if let Some(t) = self.running.get_mut(&sid).and_then(|h| h.thread.take()) {
                let _ = t.join();
            }
            self.drop_running(&sid);
            let event = SessionEvent::Failed(
                "runner thread ended without reporting a terminal state".to_string(),
            );
            out.push(self.keep_until_sent(&sid, event, None, Arc::default()));
        }
        self.health.set_sessions(self.running.len());
        self.note_session_count();

        let stale: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| now.duration_since(p.assigned_at) >= pending_ttl)
            .map(|(sid, _)| sid.clone())
            .collect();
        if !stale.is_empty() {
            for sid in &stale {
                if let Some(listener) = crate::webtransport::listener() {
                    listener.registry().end(sid);
                }
                if let Some(ledger) = self.home_cleanup.as_mut() {
                    if ledger
                        .retire(sid, crate::home_cleanup::TerminalKind::Failed)
                        .is_err()
                    {
                        warn!(token = "home-pending-retirement-unavailable",
                            "stale assignment retirement could not be persisted; terminal proof withheld");
                        continue;
                    }
                    out.push(qualified_home_terminal(
                        sid,
                        crate::home_cleanup::TerminalKind::Failed,
                    ));
                }
                warn!(
                    token = "session-assign-never-started",
                    "session {sid}: assignment never started within {pending_ttl:?}; \
                     dropping the orphaned pending config"
                );
                self.pending.remove(sid);
            }
            self.note_session_count();
        }
        out
    }

    /// Reuses a runtime through [`claim_runtime`], the gate every reuse passes.
    ///
    /// Amendment 39 `adopt_session_id`: hand `from`'s held or parked runtime to
    /// `session_id`, or say why it is built fresh. A runtime held here that is not adopted
    /// is released, and the fresh build waits for it: the two share a managed home.
    fn adopt_runtime(
        &mut self,
        session_id: &str,
        from: &str,
        gpu_index: i32,
        cfg: &SessionConfig,
    ) -> Adoption {
        let Some(h) = self.running.get_mut(from) else {
            info!(
                token = "runtime-adopt-none",
                "session {session_id}: no runtime of {from} is held here; building it fresh"
            );
            return Adoption::Fresh { after: None };
        };
        let mut declined = adopt_declined(h, gpu_index, cfg, self.hotload_cross_transport);
        if declined.is_none()
            && h.needs_encoder(&cfg.stream)
            && self
                .failed_rebuilds
                .contains(&rebuild_key(gpu_index, &cfg.stream))
        {
            warn!(
                token = "adopt-restream-rebuild-skipped",
                step = "encoder",
                "adopt_restream_failed: session {session_id}: the encoder rebuild for {:?} \
                 failed before on this GPU; building fresh",
                cfg.stream.codec
            );
            declined = Some(REBUILD_FAILED_BEFORE);
        }
        // Last, so nothing after it can decline: the claim moved the hold to `session_id`.
        if declined.is_none() && !claim_runtime(self.hold_owner, from, session_id, h, cfg) {
            declined = Some(TOOL_NOT_INSTALLED);
        }
        let request = AdoptRequest {
            session_id: session_id.to_string(),
            kind: cfg.kind,
            container: cfg.container.clone(),
            idle_timeout: cfg.idle_timeout,
            app_boot_timeout: cfg.app_boot_timeout,
            restream: None,
            retransport: false,
            webtransport: None,
            commit: None,
        };
        let refused = match declined {
            Some(why) => Some(why),
            None => h
                .adopt
                .send(request)
                .is_err()
                .then_some("its runner is gone"),
        };
        if let Some(why) = refused {
            // A session's hold is made once, at assign, and released only when it ends: a
            // decline leaves it for the fresh build. Only a claim that moved the runtime's
            // tools onto this session before its runner turned out gone is undone, back to
            // exactly the hold the assign gave it.
            if declined.is_none() {
                unclaim_runtime(self.hold_owner, session_id, cfg);
            }
            info!(
                token = "runtime-adopt-declined",
                "session {session_id}: not adopting the runtime of {from} ({why}); it is torn \
                 down and the session is built fresh"
            );
            h.release();
            // Amendment 59 via 106: on a cleanup-capable agent the fresh build must wait for
            // the old runtime's qualified terminal proof (verified source removal + durable
            // retirement), not merely thread exit.
            let gate = if self.home_cleanup.is_some() {
                h.home_released.clone()
            } else {
                h.exited.clone()
            };
            return Adoption::Fresh { after: Some(gate) };
        }
        self.finish_adopt(session_id, from, cfg)
    }

    /// Amendment 59: start an adoption that needs the runner's restream. The runtime keeps
    /// its own id until [`Self::restreamed`]. `false` leaves `session_start` to today's path,
    /// which adopts without a restream or declines.
    fn begin_restream(&mut self, session_id: &str) -> bool {
        let Some(pa) = self.pending.get(session_id) else {
            return false;
        };
        let Some(from) = pa.adopt.clone() else {
            return false;
        };
        let Some(h) = self.running.get(&from) else {
            return false;
        };
        let rebuild = h.needs_encoder(&pa.cfg.stream);
        let restream = rebuild || h.needs_restream(&pa.cfg.stream);
        let retransport = h.needs_transport(&pa.cfg);
        let key = rebuild_key(pa.gpu_index, &pa.cfg.stream);
        if adopt_declined(h, pa.gpu_index, &pa.cfg, self.hotload_cross_transport).is_some()
            || !(restream || retransport)
            || (rebuild && self.failed_rebuilds.contains(&key))
        {
            return false;
        }
        let Some(pa) = self.pending.remove(session_id) else {
            return false;
        };
        self.abort_any_warmup();
        if let Some(handle) = &self.probe_handle {
            handle.launch_arrived(pa.gpu_index);
        }
        #[cfg(test)]
        let deadline = Instant::now() + self.adopt_restream_deadline;
        #[cfg(not(test))]
        let deadline = Instant::now() + ADOPT_RESTREAM_DEADLINE;
        let commit = AdoptDecision::new(deadline);
        let request = AdoptRequest {
            session_id: session_id.to_string(),
            kind: pa.cfg.kind,
            container: pa.cfg.container.clone(),
            idle_timeout: pa.cfg.idle_timeout,
            app_boot_timeout: pa.cfg.app_boot_timeout,
            restream: restream.then(|| pa.cfg.stream.clone()),
            retransport,
            webtransport: pa.cfg.webtransport.then(|| WtAdopt {
                session_id: session_id.to_string(),
                pyrowave: pa.cfg.pyrowave,
            }),
            commit: Some(commit.clone()),
        };
        let Some(h) = self.running.get_mut(&from) else {
            self.pending.insert(session_id.to_string(), pa);
            return false;
        };
        // A refused claim leaves `session_start` to `adopt_runtime`, which declines on it.
        if !claim_runtime(self.hold_owner, &from, session_id, h, &pa.cfg) {
            self.pending.insert(session_id.to_string(), pa);
            return false;
        }
        // Before the runner can stage a sender: a `hello` waits for the commit (S-3).
        if request.webtransport.is_some() {
            if let Some(registry) = crate::webtransport::registry() {
                registry.begin_adoption(session_id);
            }
        }
        if h.adopt.send(request).is_err() {
            commit.reject();
            abandon_adoption(session_id);
            unclaim_runtime(self.hold_owner, session_id, &pa.cfg);
            self.pending.insert(session_id.to_string(), pa);
            return false;
        }
        info!(
            token = "runtime-adopt-restreaming",
            "session {session_id}: adopting the runtime of {from}; moving it to {}x{}@{} at {}              kbit/s first",
            pa.cfg.stream.width,
            pa.cfg.stream.height,
            pa.cfg.stream.fps,
            pa.cfg.stream.bitrate_kbps
        );
        h.restreaming = Some(Restreaming {
            session_id: session_id.to_string(),
            rebuild: rebuild.then_some(key),
            assignment: pa,
            deadline,
            commit: AdoptCommitGuard(commit),
        });
        true
    }

    /// The runner's answer to [`Self::begin_restream`]: settle against the deadline, then
    /// relabel and reset the tracker, then publish any staged WebTransport sender, then
    /// authorize the runner to emit adopting reports and launch the helper.
    fn restreamed(
        &mut self,
        runtime_id: &str,
        result: Result<Duration, RestreamFailure>,
        evt_tx: &mpsc::Sender<(String, SessionEvent)>,
        diagnostic_tx: &DiagnosticEventTx,
    ) {
        self.restreamed_at(runtime_id, result, Instant::now(), evt_tx, diagnostic_tx);
    }

    fn restreamed_at(
        &mut self,
        runtime_id: &str,
        result: Result<Duration, RestreamFailure>,
        now: Instant,
        evt_tx: &mpsc::Sender<(String, SessionEvent)>,
        diagnostic_tx: &DiagnosticEventTx,
    ) {
        // One decision shared with the runner: a late `Ok` (dequeued ahead of the timer arm,
        // or after the runner gave up at the deadline) loses the claim and commits nothing.
        match result {
            Ok(took) => {
                let Some(claimed) = self
                    .running
                    .get(runtime_id)
                    .and_then(|h| h.restreaming.as_ref())
                    .map(|r| r.commit.claim(now))
                else {
                    return;
                };
                if !claimed {
                    let why = format!("not done within {} s", ADOPT_RESTREAM_DEADLINE.as_secs());
                    let failure = RestreamFailure::new("deadline", why);
                    self.restream_failed(runtime_id, failure, evt_tx, diagnostic_tx);
                    return;
                }
                let Some(r) = self
                    .running
                    .get_mut(runtime_id)
                    .and_then(|h| h.restreaming.take())
                else {
                    return;
                };
                let cfg = r.assignment.cfg.clone();
                // 1. Relabel the runtime and reset its lifecycle tracker first.
                let Some(undo) = self.finish_adopt_tracked(&r.session_id, runtime_id, &cfg) else {
                    return;
                };
                // 2. Under the WebTransport registry lock (lock order: registry, then decision),
                //    verify the deadline and authorize the runner atomically with sender publish.
                if !commit_and_authorize(&r.session_id, &r.commit) {
                    self.undo_finish_adopt(runtime_id, undo, r);
                    let why = format!("not done within {} s", ADOPT_RESTREAM_DEADLINE.as_secs());
                    let failure = RestreamFailure::new("deadline", why);
                    self.restream_failed(runtime_id, failure, evt_tx, diagnostic_tx);
                    return;
                }
                info!(
                    token = "runtime-adopt-restream-done",
                    elapsed_ms = took.as_millis() as u64,
                    "session {}: the runtime of {runtime_id} moved to the new stream",
                    r.session_id
                );
            }
            Err(failure) => self.restream_failed(runtime_id, failure, evt_tx, diagnostic_tx),
        }
    }

    /// The one abort settle point of an adoption's restream (amendments 59, 106 (d)): every
    /// non-commit end takes it here. Nothing it registered for the play id is served, the
    /// runner's commit gate is rejected, and the runtime is declined. `None`: settled already.
    fn settle_restream(&mut self, runtime_id: &str) -> Option<Restreaming> {
        let h = self.running.get_mut(runtime_id)?;
        let r = h.restreaming.take()?;
        abandon_adoption(&r.session_id);
        r.commit.reject();
        decline(self.hold_owner, runtime_id, h);
        Some(r)
    }

    /// Restreams that end with nothing built (a reconnect, a drain, the agent stopping): the
    /// play session ends with its registration, as a dropped pending start would.
    fn drop_restreams(&mut self, why: &str) -> Vec<String> {
        let mut dropped = Vec::new();
        let restreaming: Vec<String> = self
            .running
            .iter()
            .filter(|(_, h)| h.restreaming.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for id in restreaming {
            if let Some(r) = self.settle_restream(&id) {
                end_webtransport(&r.session_id);
                crate::compat_tools::release(&r.session_id);
                info!(
                    token = "runtime-adopt-restream-dropped",
                    "session {}: {why} while the runtime of {id} was moving to its stream; the \
                     runtime is torn down and nothing is built",
                    r.session_id
                );
                dropped.push(r.session_id);
            }
        }
        dropped
    }

    /// Amendment 59's failure branch: the runtime is torn down as a declined runtime (its
    /// terminal report under its own id), and the session is started again, fresh.
    fn restream_failed(
        &mut self,
        runtime_id: &str,
        failure: RestreamFailure,
        evt_tx: &mpsc::Sender<(String, SessionEvent)>,
        diagnostic_tx: &DiagnosticEventTx,
    ) {
        let Some(r) = self.settle_restream(runtime_id) else {
            return;
        };
        let RestreamFailure {
            step,
            why,
            deterministic,
        } = failure;
        warn!(
            token = "adopt-restream-failed",
            step,
            "adopt_restream_failed: session {}: moving the runtime of {runtime_id} to the new \
             stream failed at {step}: {why}; it is torn down and the session is built fresh",
            r.session_id
        );
        // Only an element, caps or encoder refusal is the hardware's answer to this codec;
        // a start failure, a lost device, a deadline or a busy NVENC is not.
        if deterministic {
            if let Some(key) = r.rebuild.clone() {
                self.failed_rebuilds.insert(key);
            }
        }
        let session_id = r.session_id;
        unclaim_runtime(self.hold_owner, &session_id, &r.assignment.cfg);
        self.pending.insert(session_id.clone(), r.assignment);
        // The control plane's own `session_start` was acked; this one answers nobody.
        let start = ControlMsg::SessionStart {
            id: format!("restream-fallback-{session_id}"),
            session_id,
        };
        let _ = self.handle_control(start, evt_tx, diagnostic_tx);
    }

    /// The earliest restream deadline, for the event loop's timer.
    fn next_restream_deadline(&self) -> Option<Instant> {
        self.running
            .values()
            .filter_map(|h| h.restreaming.as_ref().map(|r| r.deadline))
            .min()
    }

    /// While a restream is in flight its play session lives only here: the runtime that
    /// carries it, by the play id.
    fn restreaming_for(&self, play_id: &str) -> Option<String> {
        self.running
            .iter()
            .find(|(_, h)| {
                h.restreaming
                    .as_ref()
                    .is_some_and(|r| r.session_id == play_id)
            })
            .map(|(id, _)| id.clone())
    }

    /// A `session_stop` during a restream. For the play id: the runtime is declined (its
    /// proof under its own id) and the play session ends; the stop path then reports it,
    /// retired with the ledger, here without one. For the runtime's own id: the failure
    /// branch, so the play session builds fresh.
    fn stop_mid_restream(
        &mut self,
        session_id: &str,
        evt_tx: &mpsc::Sender<(String, SessionEvent)>,
        diagnostic_tx: &DiagnosticEventTx,
    ) {
        if let Some(runtime) = self.restreaming_for(session_id) {
            self.settle_restream(&runtime);
            end_webtransport(session_id);
            // The play session ends here: its hold (claimed from the runtime) goes with it.
            crate::compat_tools::release(session_id);
            info!(
                token = "runtime-adopt-restream-stopped",
                "session {session_id}: stopped while the runtime of {runtime} was moving to its \
                 stream; the runtime is torn down"
            );
            if self.home_cleanup.is_none() {
                self.home_cleanup_reports.push(qualified_home_terminal(
                    session_id,
                    crate::home_cleanup::TerminalKind::Stopped,
                ));
            }
            return;
        }
        let failure = RestreamFailure::new("stopped", "its own id was stopped");
        self.restream_failed(session_id, failure, evt_tx, diagnostic_tx);
    }

    /// The runtime's runner ended (failed or stopped) while a restream was in flight: the
    /// failure branch, so the play session builds fresh instead of staying assigned.
    fn runtime_ended_mid_restream(
        &mut self,
        runtime_id: &str,
        evt_tx: &mpsc::Sender<(String, SessionEvent)>,
        diagnostic_tx: &DiagnosticEventTx,
    ) {
        let failure = RestreamFailure::new("runtime", "the runtime ended");
        self.restream_failed(runtime_id, failure, evt_tx, diagnostic_tx);
    }

    /// Restreams past their deadline take the failure branch (amendment 59, step `deadline`).
    fn expire_restreams(
        &mut self,
        now: Instant,
        evt_tx: &mpsc::Sender<(String, SessionEvent)>,
        diagnostic_tx: &DiagnosticEventTx,
    ) {
        let late: Vec<String> = self
            .running
            .iter()
            .filter(|(_, h)| h.restreaming.as_ref().is_some_and(|r| now >= r.deadline))
            .map(|(id, _)| id.clone())
            .collect();
        for id in late {
            let why = format!("not done within {} s", ADOPT_RESTREAM_DEADLINE.as_secs());
            let failure = RestreamFailure::new("deadline", why);
            self.restream_failed(&id, failure, evt_tx, diagnostic_tx);
        }
    }

    /// Re-label `from`'s runtime as `session_id`: the adoption proper, once nothing is left
    /// that could make it decline.
    fn finish_adopt(&mut self, session_id: &str, from: &str, cfg: &SessionConfig) -> Adoption {
        if self.finish_adopt_tracked(session_id, from, cfg).is_some() {
            Adoption::Adopted
        } else {
            Adoption::Fresh { after: None }
        }
    }

    /// [`Self::finish_adopt`] returning an [`AdoptUndo`] snapshot so a late deadline miss at
    /// publish/authorize time can cleanly revert the relabel before falling back to a fresh build.
    fn finish_adopt_tracked(
        &mut self,
        session_id: &str,
        from: &str,
        cfg: &SessionConfig,
    ) -> Option<AdoptUndo> {
        let mut h = self.running.remove(from)?;
        let prev_label = self.labels.get(&h.runtime_id).cloned();
        let prev_held = h.held;
        let prev_stream = h.stream.clone();
        let prev_webtransport = h.webtransport;
        let prev_kind = h.kind;
        let prev_display_state = h.display_state;
        h.metrics.drain_window(Instant::now());
        h.stream = cfg.stream.clone();
        h.webtransport = cfg.webtransport;
        h.held = None;
        h.swapping = false;
        h.kind = cfg.kind;
        h.reached_running = false;
        h.adopted.push(from.to_string());
        let mut added_home_refs = Vec::new();
        for r in Self::home_refs_of(cfg) {
            if !h.home_refs.contains(&r) {
                self.add_live_refs(std::slice::from_ref(&r));
                h.home_refs.push(r.clone());
                added_home_refs.push(r);
            }
        }
        // A new session gets new display defaults: the claim's size for both the render and
        // the stream, whatever the old viewer chose, and the default UI scale.
        let size = (cfg.stream.width, cfg.stream.height);
        let state = h.display_state;
        if size != state.external
            || state.render.unwrap_or(state.launch) != size
            || state.ui_scale.is_some()
        {
            let both = DisplayUpdateRequest {
                render_width: Some(size.0),
                render_height: Some(size.1),
                ui_scale: state.ui_scale.map(|_| 1.0),
                stream: (size != state.external).then_some(size),
            };
            let render_only = DisplayUpdateRequest {
                stream: None,
                ..both
            };
            // An encoder that cannot resize live keeps the held stream size.
            let update = validate_display_update(&both, &h.display_state)
                .or_else(|_| validate_display_update(&render_only, &h.display_state));
            match update {
                Ok(eff) if h.display.send(eff).is_ok() => h.display_state.apply(&eff),
                Ok(_) => {}
                Err(why) => warn!(
                    token = "runtime-adopt-resize-rejected",
                    "session {session_id}: the adopted runtime keeps its size: {why}"
                ),
            }
        }
        info!(
            token = "runtime-adopted",
            "session {session_id} adopted the runtime of {from} (built as {})", h.runtime_id
        );
        self.labels
            .insert(h.runtime_id.clone(), session_id.to_string());
        h.lifecycle = crate::session::lifecycle::Tracker::new(cfg.app_boot_timeout);
        #[cfg(test)]
        if let Some(hook) = self.on_adopt_relabel.as_mut() {
            hook(session_id);
        }
        self.running.insert(session_id.to_string(), h);
        self.health.set_sessions(self.running.len());
        self.note_session_count();
        Some(AdoptUndo {
            prev_label,
            prev_held,
            added_home_refs,
            prev_stream,
            prev_webtransport,
            prev_kind,
            prev_display_state,
        })
    }

    /// Revert [`Self::finish_adopt_tracked`] when publish/authorize misses the adoption deadline:
    /// re-key to `from`, restore its label, pop `adopted`, drop any home refs added for the play,
    /// and restore `restreaming` so [`Self::restream_failed`] settles and declines cleanly.
    fn undo_finish_adopt(&mut self, from: &str, undo: AdoptUndo, restreaming: Restreaming) {
        let Some(mut h) = self.running.remove(&restreaming.session_id) else {
            return;
        };
        match undo.prev_label {
            Some(prev) => {
                self.labels.insert(h.runtime_id.clone(), prev);
            }
            None => {
                self.labels.remove(&h.runtime_id);
            }
        }
        h.adopted.pop();
        if !undo.added_home_refs.is_empty() {
            h.home_refs.retain(|r| !undo.added_home_refs.contains(r));
            self.remove_live_refs(&undo.added_home_refs);
        }
        h.held = undo.prev_held;
        h.stream = undo.prev_stream;
        h.webtransport = undo.prev_webtransport;
        h.kind = undo.prev_kind;
        h.display_state = undo.prev_display_state;
        h.restreaming = Some(restreaming);
        self.running.insert(from.to_string(), h);
        self.health.set_sessions(self.running.len());
        self.note_session_count();
    }

    /// What the control plane is sent for one runner report, in order. The event loop
    /// flushes the diagnostic lane before a terminal report and re-sends capacity after one;
    /// nothing else goes out for it.
    fn relay(&mut self, session_id: &str, event: SessionEvent) -> Vec<AgentMsg> {
        // A control plane that did not echo `idle_reap_stopping_v1` stores a `failed` after a
        // `stopping` as `stopped`, so this one must never reach it (agent-api.md, amendment 123).
        if matches!(event, SessionEvent::StoppingUnconnected) && !self.idle_reap_stopping {
            return Vec::new();
        }
        // No session state: it must not park over, or wait behind, a held report.
        if matches!(event, SessionEvent::TransportFailed { .. }) {
            return self.relay_event(session_id, event, None, None);
        }
        if let Some(h) = self.running.get_mut(session_id) {
            if h.proof_blocked() {
                h.parked_report = Some(event);
                return Vec::new();
            }
        }
        // A WebTransport registration ends as soon as the session begins stopping (agent-
        // initiated `StoppingFor`/`StoppingWith`/`Stopping`) as well as on every terminal or
        // held `stopped` report, so a client reads `session_ended` at once rather than while
        // teardown (e.g. cloud sync wait) or home cleanup proof is still open. `drop_running`
        // ends it too, for a runner reaped with no report.
        if matches!(
            event,
            SessionEvent::Stopping
                | SessionEvent::StoppingFor(_)
                | SessionEvent::StoppingUnconnected
                | SessionEvent::StoppingWith(_)
                | SessionEvent::Stopped { .. }
                | SessionEvent::Failed(_)
                | SessionEvent::AppFailed { .. }
                | SessionEvent::Held
        ) {
            end_webtransport(session_id);
        }
        if let Some(release) = self.held_report(session_id, &event) {
            return release.into_iter().collect();
        }
        let mut raw_swap_id = None;
        if let Some(h) = self.running.get_mut(session_id) {
            raw_swap_id = h.lifecycle.pending_swap().cloned();
            h.lifecycle.observe(&event);
        }
        // Amendment 108: `session_state.swap_id` only on a connection that echoed the capability.
        let swap_echo = raw_swap_id.clone().filter(|_| self.lifecycle_v1);
        // Amendment 108: a failed or ending report the in-flight swap caused carries its id.
        let swap_caused = matches!(
            &event,
            SessionEvent::Failed(_)
                | SessionEvent::AppFailed { .. }
                | SessionEvent::StoppingWith(_)
                | SessionEvent::Stopped {
                    detail: Some(_),
                    ..
                }
        );
        let terminal_swap_id = swap_caused.then_some(raw_swap_id).flatten();
        let mut out = self.relay_event(session_id, event, swap_echo.clone(), terminal_swap_id);
        if swap_caused {
            for msg in &mut out {
                if let AgentMsg::SessionState { swap_id, .. } = msg {
                    swap_id.clone_from(&swap_echo);
                }
            }
        }
        out.extend(self.lifecycle_msg(session_id));
        out
    }

    fn relay_event(
        &mut self,
        session_id: &str,
        event: SessionEvent,
        swap_echo: Option<String>,
        terminal_swap_id: Option<String>,
    ) -> Vec<AgentMsg> {
        let now_ms = || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64
        };
        let trace = |event: &str, payload| AgentMsg::SessionTraceEvent {
            session_id: session_id.to_string(),
            ts_unix_ms: now_ms(),
            event: event.to_string(),
            payload,
        };
        match event {
            SessionEvent::Signaling(sig_msg) => vec![AgentMsg::Signaling {
                session_id: session_id.to_string(),
                attachment_id: None,
                msg: serde_json::to_value(&sig_msg).unwrap_or(serde_json::Value::Null),
            }],
            // H5: written only while its binding stands on this connection (H1, H2, H8–H11).
            SessionEvent::TransportFailed { pc, to } => to
                .writable(&self.connection)
                .then(|| AgentMsg::Signaling {
                    session_id: session_id.to_string(),
                    attachment_id: Some(to.attachment_id),
                    msg: serde_json::to_value(SignalMsg::transport_failed(pc))
                        .unwrap_or(serde_json::Value::Null),
                })
                .into_iter()
                .collect(),
            // P5-03: pre-terminal bytes_used must arrive BEFORE session_state{stopped} so the
            // control plane still sees the session as running when it processes the metric.
            SessionEvent::Stopped { bytes_used, detail } => {
                let mut out = Vec::new();
                if let (Some(bu), Some(h)) = (bytes_used, self.running.get(session_id)) {
                    let w = h.metrics.drain_window(std::time::Instant::now());
                    out.push(AgentMsg::session_metrics(
                        session_id.to_string(),
                        now_ms(),
                        &w,
                        Some(bu),
                    ));
                }
                out.extend(self.prove_home_terminal(
                    session_id,
                    SessionEvent::Stopped { bytes_used, detail },
                    terminal_swap_id,
                ));
                out
            }
            SessionEvent::EffectiveMedia(payload) => {
                vec![trace("session.effective_media", payload)]
            }
            // The reliable ORDERED lifecycle lane, so these are already sequenced before this
            // session's terminal `session_state` — the ordering `flush_pending_diagnostics`
            // manufactures for the droppable lane comes free here.
            SessionEvent::Capture { event, payload } | SessionEvent::Trace { event, payload } => {
                vec![trace(event, payload)]
            }
            other @ (SessionEvent::Failed(_) | SessionEvent::AppFailed { .. }) => self
                .prove_home_terminal(session_id, other, terminal_swap_id)
                .into_iter()
                .collect(),
            SessionEvent::NeedsUser(_)
            | SessionEvent::LaunchState(_)
            | SessionEvent::Revealed(_)
            | SessionEvent::Budgets { .. } => Vec::new(),
            swap @ (SessionEvent::Swapping
            | SessionEvent::SwapDone
            | SessionEvent::SwapRolledBack(_)) => {
                let resolves = !matches!(swap, SessionEvent::Swapping);
                let mut msg = self.on_event(session_id, swap);
                if let AgentMsg::SessionState {
                    swap_id, detail, ..
                } = &mut msg
                {
                    if let (true, Some(id), Some(detail), Some(h)) = (
                        resolves,
                        &swap_echo,
                        detail.as_ref(),
                        self.running.get_mut(session_id),
                    ) {
                        h.lifecycle.resolved(detail.clone(), id.clone());
                    }
                    *swap_id = swap_echo;
                }
                vec![msg]
            }
            other => vec![self.on_event(session_id, other)],
        }
    }

    /// The session a runtime's trace event goes out under, or `None` while the runtime is
    /// held: its session has ended (amendment 39).
    fn trace_label(&self, runtime_id: &str) -> Option<String> {
        let session_id = self.label(runtime_id);
        self.running
            .get(&session_id)
            .is_none_or(|h| h.live())
            .then_some(session_id)
    }

    /// [`Self::trace_label`] as owned data, for a flush across awaits.
    fn trace_routes(&self) -> TraceRoutes {
        TraceRoutes {
            labels: self.labels.clone(),
            held: self
                .running
                .iter()
                .filter(|(_, h)| !h.live())
                .map(|(id, _)| id.clone())
                .collect(),
        }
    }

    /// A report from a held runtime's runner (amendment 39), or `None` when `session_id` is a
    /// session. Its session has ended, so the runner's own reports stop here; its end is the
    /// release, `Some(proof)` when RH05 terminal proof is due now.
    fn held_report(&mut self, session_id: &str, event: &SessionEvent) -> Option<Option<AgentMsg>> {
        if self.running.get(session_id).is_none_or(|h| h.live()) {
            return None;
        }
        let terminal = matches!(
            event,
            SessionEvent::Stopped { .. } | SessionEvent::Failed(_) | SessionEvent::AppFailed { .. }
        );
        Some(
            terminal
                .then(|| self.release_terminal(session_id))
                .flatten(),
        )
    }

    /// The end of a held runtime's runner: the release. Its session already ended
    /// `stopped`, so only an agent that owes RH05 terminal proof sends anything, and only
    /// once the cleanup is verified (a pending proof is retried by [`Self::reconcile`]).
    fn release_terminal(&mut self, session_id: &str) -> Option<AgentMsg> {
        if self.home_cleanup.is_some() {
            return self.prove_home_terminal(
                session_id,
                SessionEvent::Stopped {
                    bytes_used: None,
                    detail: None,
                },
                None,
            );
        }
        self.drop_running(session_id);
        None
    }

    /// A teardown past its bound whose runner has not finished: stop the runtime's
    /// containers from here, off the control loop. The entry stays in `running`, so it is
    /// still listed in heartbeats and no terminal is sent: the runner may hold the GPU,
    /// and a container that would not stop holds the home (agent-api.md, amendment 124).
    /// `attempt` counts from 1; one follows every 30 s while the runner has not ended.
    fn force_overdue_teardown(&self, session_id: &str, runtime_id: String, attempt: u32) {
        if attempt == 1 {
            error!(
                token = "session-teardown-overdue",
                "session {session_id}: teardown has not finished within {}s; stopping its \
                 containers and holding its report until the runner ends",
                crate::session::teardown::TEARDOWN_BOUND.as_secs()
            );
        }
        let retire = self.home_source_retire.clone();
        let session_id = session_id.to_string();
        let unspawned = runtime_id.clone();
        let spawned = std::thread::Builder::new()
            .name("quasar-td-kill".into())
            .spawn(move || {
                let kill = crate::session::teardown::KillAttempt {
                    runtime: runtime_id,
                };
                let gone = retire.as_ref().map_or_else(
                    || {
                        crate::runtime::configured()
                            .and_then(|runtime| {
                                runtime.retire_session_applications(&kill.runtime).wait()
                            })
                            .is_ok()
                    },
                    |retire| retire(&kill.runtime),
                );
                if gone {
                    info!(
                        token = "session-teardown-containers-gone",
                        "session {session_id}: no container of the overdue teardown is left \
                         (attempt {attempt}); checking again while its runner has not ended"
                    );
                } else {
                    warn!(
                        token = "session-teardown-containers-unverified",
                        "session {session_id}: the overdue teardown's containers could not \
                         be proven gone (attempt {attempt}); asking again"
                    );
                }
            });
        if let Err(e) = spawned {
            warn!(
                token = "session-teardown-kill-unspawned",
                "could not start the overdue teardown's container stop for {unspawned}: {e}"
            );
            crate::session::teardown::kill_done(&unspawned);
        }
    }

    /// Remove a terminal session from `running` and free its home refs from the
    /// shared live set (#175), so the GC reaper may reap a now-tombstoned home.
    /// The one place a session's handle goes, however it ended (a terminal report, its proof,
    /// or a runner reaped with none): its WebTransport registration ends with it. A runtime's
    /// tap never ends it (amendment 106), and the control plane sends no stop for a session
    /// that is already terminal.
    fn drop_running(&mut self, session_id: &str) {
        if let Some(h) = self.running.remove(session_id) {
            end_webtransport(session_id);
            crate::session::teardown::forget(&h.runtime_id);
            self.labels.remove(&h.runtime_id);
            self.remove_live_refs(&h.home_refs);
            crate::compat_tools::release(session_id);
            self.health.set_sessions(self.running.len());
            self.note_session_count();
            // Sample RSS and return freed glibc arena pages at session teardown
            // (`QUASAR_MALLOC_TRIM`, on by default; #1788).
            crate::memstat::on_session_teardown(session_id);
        }
    }

    fn pending_home_terminal_backstop_interval(&self) -> Option<Duration> {
        #[cfg(test)]
        {
            self.pending_home_terminal_backstop
        }
        #[cfg(not(test))]
        {
            Some(PENDING_HOME_TERMINAL_RETRY_INTERVAL)
        }
    }

    /// Earliest scheduled backstop retry for any `pending_home_terminal` waiting on its
    /// runner thread to finish.
    fn next_pending_home_terminal_retry(&self) -> Option<Instant> {
        self.home_cleanup.as_ref()?;
        self.running
            .values()
            .filter(|h| !h.proof_blocked() && h.pending_home_terminal.is_some())
            .filter_map(|h| h.pending_home_terminal_retry.map(|r| r.next_at))
            .min()
    }

    /// Primary wake handler: prove every `pending_home_terminal` whose runner thread has
    /// now finished, without waiting for the 5 s heartbeat tick.
    fn flush_pending_home_terminals(&mut self) -> Vec<AgentMsg> {
        if self.home_cleanup.is_none() {
            return Vec::new();
        }
        let ready: Vec<String> = self
            .running
            .iter()
            .filter(|(_, h)| {
                !h.proof_blocked() && h.pending_home_terminal.is_some() && h.runner_finished()
            })
            .map(|(sid, _)| sid.clone())
            .collect();
        self.prove_ready_home_terminals(ready)
    }

    /// Bounded backstop timer handler: for every due `pending_home_terminal`, prove it if
    /// its runner thread has finished, or advance its retry schedule up to its deadline
    /// (after which the 5 s heartbeat reconcile remains the last resort).
    fn flush_pending_home_terminals_due(&mut self, now: Instant) -> Vec<AgentMsg> {
        if self.home_cleanup.is_none() {
            return Vec::new();
        }
        let interval = self.pending_home_terminal_backstop_interval();
        let mut ready = Vec::new();
        for (sid, h) in self.running.iter_mut() {
            if h.proof_blocked() || h.pending_home_terminal.is_none() {
                continue;
            }
            let Some(retry) = h.pending_home_terminal_retry else {
                continue;
            };
            if retry.next_at > now {
                continue;
            }
            if h.runner_finished() {
                ready.push(sid.clone());
            } else {
                h.pending_home_terminal_retry = interval.and_then(|step| {
                    let next_at = now + step;
                    (next_at <= retry.deadline).then_some(PendingHomeTerminalRetry {
                        next_at,
                        deadline: retry.deadline,
                    })
                });
            }
        }
        self.prove_ready_home_terminals(ready)
    }

    fn prove_ready_home_terminals(&mut self, ready: Vec<String>) -> Vec<AgentMsg> {
        let mut out = Vec::with_capacity(ready.len());
        for sid in ready {
            end_webtransport(&sid);
            let Some((event, raw_swap_id)) = self
                .running
                .get_mut(&sid)
                .and_then(|h| h.pending_home_terminal.take())
            else {
                continue;
            };
            if let Some(message) = self.prove_home_terminal(&sid, event, raw_swap_id) {
                out.push(message);
            }
        }
        out
    }

    /// A cleanup-capable terminal waits for its runner to finish, then uses
    /// the runtime's durable operation journals to stop/remove every source
    /// generation and verify absence. On any uncertainty the terminal stays
    /// pending and home refs remain live for a later retry.
    fn prove_home_terminal(
        &mut self,
        session_id: &str,
        event: SessionEvent,
        raw_swap_id: Option<String>,
    ) -> Option<AgentMsg> {
        if self.home_cleanup.is_none() {
            self.drop_running(session_id);
            return Some(self.keep_until_sent(session_id, event, raw_swap_id, Arc::default()));
        }
        let backstop = self.pending_home_terminal_backstop_interval();
        let handle = self.running.get_mut(session_id)?;
        if !handle.runner_finished() {
            handle.pending_home_terminal = Some((event, raw_swap_id));
            if handle.pending_home_terminal_retry.is_none() {
                if let Some(interval) = backstop {
                    let now = Instant::now();
                    handle.pending_home_terminal_retry = Some(PendingHomeTerminalRetry {
                        next_at: now + interval,
                        deadline: now + PENDING_HOME_TERMINAL_RETRY_WINDOW,
                    });
                }
            }
            return None;
        }
        // The runner is finished: disarm the fast backstop so any runtime/ledger retry
        // below rides on the 5 s heartbeat instead of polling Docker/disk every 30 ms.
        handle.pending_home_terminal_retry = None;
        // Every container the runtime made carries the id it was built under.
        let runtime_id = handle.runtime_id.clone();
        let cleaned = self.home_source_retire.as_ref().map_or_else(
            || {
                crate::runtime::configured()
                    .and_then(|runtime| runtime.retire_session_applications(&runtime_id).wait())
                    .is_ok()
            },
            |retire| retire(&runtime_id),
        );
        if !cleaned {
            handle.pending_home_terminal = Some((event, raw_swap_id));
            warn!(
                token = "home-terminal-cleanup-unverified",
                "session source cleanup could not be verified; terminal proof withheld"
            );
            return None;
        }
        let terminal = match &event {
            SessionEvent::Stopped { .. } => crate::home_cleanup::TerminalKind::Stopped,
            SessionEvent::Failed(_) | SessionEvent::AppFailed { .. } => {
                crate::home_cleanup::TerminalKind::Failed
            }
            _ => return None,
        };
        let ledger = self.home_cleanup.as_mut().unwrap();
        // The runtime's earlier owners ended long ago; their record goes with it.
        let earlier = handle.adopted.iter().all(|id| {
            ledger
                .retire(id, crate::home_cleanup::TerminalKind::Stopped)
                .is_ok()
        });
        if !earlier || ledger.retire(session_id, terminal).is_err() {
            handle.pending_home_terminal = Some((event, raw_swap_id));
            warn!(
                token = "home-terminal-retirement-unavailable",
                "session identity retirement could not be persisted; terminal proof withheld"
            );
            return None;
        }
        // `runner_finished` can hold just before the thread itself ends; it then ends detached.
        if let Some(thread) = handle.thread.take_if(|t| t.is_finished()) {
            let _ = thread.join();
        }
        let released = handle.home_released.clone();
        self.drop_running(session_id);
        // A fresh build waiting on this runtime starts once the proof is sent, not produced:
        // a failed send would otherwise let its progress reach the next connection first.
        Some(self.keep_until_sent(session_id, event, raw_swap_id, released))
    }

    /// A terminal report for the wire, kept until [`Self::proof_delivered`] so that one whose
    /// send fails goes out on the next connection. Without it the control plane learns from the
    /// heartbeat only that the session is gone, and records `session_lost` (#1863).
    fn keep_until_sent(
        &mut self,
        session_id: &str,
        event: SessionEvent,
        swap_id: Option<String>,
        released: Arc<AtomicBool>,
    ) -> AgentMsg {
        let proof = UndeliveredProof {
            session_id: session_id.to_string(),
            event,
            swap_id,
            released,
        };
        let msg = proof.encode(self.lifecycle_v1);
        self.undelivered_proofs.push(proof);
        msg
    }

    /// `msg` was sent: a terminal proof it carries releases whatever waits on it, and a report
    /// parked behind it is queued again.
    fn proof_delivered(&mut self, msg: &AgentMsg, evt_tx: &mpsc::Sender<(String, SessionEvent)>) {
        let AgentMsg::SessionState {
            session_id, state, ..
        } = msg
        else {
            return;
        };
        self.undelivered_proofs.retain(|proof| {
            let same = proof.session_id == *session_id && proof.state_str() == state;
            if same {
                proof.released.store(true, Ordering::Release);
            }
            !same
        });
        for (id, h) in self.running.iter_mut() {
            if h.proof_gate
                .as_ref()
                .is_some_and(|g| g.load(Ordering::Acquire))
            {
                if let Some(event) = h.parked_report.take() {
                    if let Err(mpsc::error::TrySendError::Full((_, event))) =
                        evt_tx.try_send((id.clone(), event))
                    {
                        h.parked_report = Some(event);
                    }
                }
            }
        }
    }

    /// The connection is gone: the control plane reaps a play still waiting on an unsent proof,
    /// so that build must never start once a replay releases it. It reports `stopped` instead.
    fn stop_gated_builds(&mut self) {
        for h in self.running.values() {
            if h.proof_blocked() {
                h.stop.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Proofs a lost connection never carried, encoded for the CURRENT connection's
    /// capabilities (`session_lifecycle_v1`), to send before any report.
    fn undelivered_proofs(&self) -> Vec<AgentMsg> {
        self.undelivered_proofs
            .iter()
            .map(|proof| proof.encode(self.lifecycle_v1))
            .collect()
    }

    /// The session's launch is over: no host-wide quiet period is owed for it any more.
    fn reached_running(&mut self, session_id: &str) {
        if let Some(handle) = self.running.get_mut(session_id) {
            handle.reached_running = true;
        }
        self.note_session_count();
    }

    /// Map a runner lifecycle event onto a session_state message.
    fn on_event(&mut self, session_id: &str, event: SessionEvent) -> AgentMsg {
        let end_reason =
            crate::session::lifecycle::end_reason(&event).filter(|_| self.lifecycle_v1);
        // Handled ahead of the generic mapping so `reason_code`/`app_log_tail` need not
        // be threaded through every other arm as `None`.
        if let SessionEvent::AppFailed {
            reason,
            reason_code,
            app_log_tail,
        } = event
        {
            self.drop_running(session_id);
            return AgentMsg::SessionState {
                session_id: session_id.to_string(),
                state: "failed".to_string(),
                detail: None,
                error: Some(reason),
                reason_code: Some(reason_code.to_string()),
                // Omitted entirely when empty: an empty array renders as an empty
                // log panel that reads as a broken feature rather than a silent app.
                app_log_tail: (!app_log_tail.is_empty()).then(|| app_log_tail.join("\n")),
                home_seed: None,
                runtime_held: None,
                launch_progress: None,
                swap_id: None,
                end_reason,
            };
        }
        let home_seed = if let SessionEvent::HomeSeed(outcome) = &event {
            Some(*outcome)
        } else {
            None
        };
        let mut runtime_held = None;
        let mut launch_progress = None;
        let (state, detail, error) = match event {
            SessionEvent::Starting => ("starting", Some("building pipeline".to_string()), None),
            // The session ends; its runtime stays, and stops being a session (amendment 39).
            SessionEvent::Held => {
                if let Some(handle) = self.running.get_mut(session_id) {
                    handle.held = Some(Held {
                        since: Instant::now(),
                        released: false,
                    });
                }
                runtime_held = Some(true);
                self.note_session_count();
                (
                    "stopped",
                    Some(crate::session::runner::GAME_EXITED_DETAIL.to_string()),
                    None,
                )
            }
            SessionEvent::LaunchProgress(percent) => {
                launch_progress = Some(LaunchProgress::shaders(percent));
                ("running", Some("app booting".to_string()), None)
            }
            SessionEvent::HomeSeed(_) => ("starting", None, None),
            // Never relayed: the event loop hands it to `restreamed` first.
            SessionEvent::Restreamed(_) => ("starting", None, None),
            SessionEvent::Progress(detail) => ("starting", Some(detail.to_string()), None),
            SessionEvent::Running => {
                self.reached_running(session_id);
                (
                    "running",
                    Some("pipeline live; offer ready".to_string()),
                    None,
                )
            }
            SessionEvent::Displaying(mode) => {
                self.reached_running(session_id);
                let detail = match mode {
                    Some(m) => format!(
                        "displaying {}×{} @ {} Hz",
                        m.width,
                        m.height,
                        m.refresh_hz()
                    ),
                    None => "displaying".to_string(),
                };
                ("running", Some(detail), None)
            }
            SessionEvent::NotDisplaying(why) => {
                ("running", Some(format!("not displaying: {why}")), None)
            }
            SessionEvent::Stopping
            | SessionEvent::StoppingFor(_)
            | SessionEvent::StoppingUnconnected => {
                ("stopping", Some("tearing down".to_string()), None)
            }
            SessionEvent::StoppingWith(why) => ("stopping", Some(why.to_string()), None),
            // A clean stop never carries an `error_message`. `detail` carries a reason
            // on a peer disconnect, recorded as `state_detail`, so operators see why it
            // ended without the row being classified `failed`.
            SessionEvent::Stopped { detail, .. } => {
                self.drop_running(session_id);
                ("stopped", detail.map(str::to_string), None)
            }
            SessionEvent::Failed(e) => {
                self.drop_running(session_id);
                ("failed", None, Some(e))
            }
            // Top-level state stays `running` throughout a swap; the detail carries
            // progress. The control plane maps these onto state_detail and commits the
            // new app_id on SwapDone (agent-api.md).
            SessionEvent::Swapping => ("running", Some("swapping".to_string()), None),
            SessionEvent::SwapDone => {
                self.swap_resolved(session_id, true);
                ("running", Some("swap complete".to_string()), None)
            }
            SessionEvent::SwapRolledBack(reason) => {
                self.swap_resolved(session_id, false);
                (
                    "running",
                    Some(format!("swap failed; rolled back: {reason}")),
                    None,
                )
            }
            // Same trick as the swap details: the transport IS live, so only `detail`
            // moves. These two strings are the client's loading-screen contract — hold
            // the loader through "app booting", reveal on "app presented".
            // The first report of a launch that boots an app is this one, not `Running`: a
            // `running` session whose detail is anything but `app booting` is, to a client,
            // one that has nothing left to wait for (#749).
            SessionEvent::AppBooting => {
                self.reached_running(session_id);
                ("running", Some("app booting".to_string()), None)
            }
            SessionEvent::AppPresented => ("running", Some("app presented".to_string()), None),
            SessionEvent::Signaling(_) | SessionEvent::TransportFailed { .. } => {
                unreachable!("Signaling handled in event loop")
            }
            SessionEvent::EffectiveMedia(_) => {
                unreachable!("EffectiveMedia handled in event loop")
            }
            SessionEvent::Capture { .. } | SessionEvent::Trace { .. } => {
                unreachable!("reliable-lane trace events are handled in the event loop")
            }
            SessionEvent::AppFailed { .. } => unreachable!("handled above"),
            SessionEvent::NeedsUser(_)
            | SessionEvent::LaunchState(_)
            | SessionEvent::Revealed(_)
            | SessionEvent::Budgets { .. } => unreachable!("snapshot-only events end in relay"),
        };
        AgentMsg::SessionState {
            session_id: session_id.to_string(),
            state: state.to_string(),
            detail,
            error,
            reason_code: None,
            app_log_tail: None,
            home_seed,
            runtime_held,
            launch_progress,
            swap_id: None,
            end_reason,
        }
    }
}

// No `impl Drop for SessionManager`. It used to stop every session, on the
// reasoning that the manager dropped exactly when `connect_and_run` returned so
// this covered every exit path. That is precisely why a control-plane restart
// ended every stream on the host (#128). The manager now outlives a connection,
// and `run()` decides when to give up: sessions are held for a bounded grace
// window and stopped only if the control plane does not come back within it.

/// `RuntimeSettings::effective_map()` keys that select the media path a host probe
/// exercises. Anything containing `vulkan` or `cuda` is included too (the Vulkan
/// per-codec knobs are process env, not in this map, so today that adds only
/// `cuda_device`; a future settings key needs no change here).
const PROBE_SETTINGS_KEYS: &[&str] = &["encoder", "render_node", "zerocopy"];

/// The media-relevant settings, as one comparable string (`host_probe::decision`'s
/// `ProbeInputs::settings`): an unrelated setting (e.g. `home_root`) must not cause a
/// probe re-run.
fn probe_relevant_settings(map: &std::collections::BTreeMap<String, String>) -> String {
    map.iter()
        .filter(|(k, _)| {
            PROBE_SETTINGS_KEYS.contains(&k.as_str()) || k.contains("vulkan") || k.contains("cuda")
        })
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// What decides whether a host probe's earlier result still applies.
fn probe_inputs(mgr: &SessionManager) -> crate::host_probe::decision::ProbeInputs {
    mgr.codec_stack().probe_inputs()
}

/// The env keys the control plane sets from a user's Region and Input settings
/// (`agent-api.md` amendment 49).
const REGION_INPUT_ENV_KEYS: [&str; 9] = [
    "TZ",
    "LANG",
    "LC_TIME",
    "LC_NUMERIC",
    "LC_MONETARY",
    "LC_MEASUREMENT",
    "LC_PAPER",
    "XKB_DEFAULT_LAYOUT",
    "XKB_DEFAULT_VARIANT",
];

/// The Region and Input keys of an app's env; a runtime is adopted only by an app whose
/// keys are equal (a key absent from both is equal).
fn region_env(container: Option<&ContainerSpec>) -> BTreeMap<String, String> {
    container
        .map(|c| {
            REGION_INPUT_ENV_KEYS
                .iter()
                .filter_map(|k| c.env.get(*k).map(|v| (k.to_string(), v.clone())))
                .collect()
        })
        .unwrap_or_default()
}

/// Turn the assign's `AppSpec` into a launchable container spec, or `None` when
/// no image is set (a bare/compositor-only session).
///
/// The single point where wire-supplied mounts become agent data, so it is where
/// [`MountPolicy`] runs. Mounts the agent itself appends later (the Wayland socket,
/// the pulse runtime dir) are agent-authored and deliberately not re-checked.
/// A rejection fails the assign or the swap; nothing is spawned.
fn app_to_container(app: AppSpec, mounts: &MountPolicy) -> anyhow::Result<Option<ContainerSpec>> {
    if app.image.is_empty() {
        return Ok(None);
    }
    let mut env = app.env;
    crate::session::keymap::settle(&mut env);
    Ok(Some(ContainerSpec {
        image: app.image,
        args: app.args,
        env,
        mounts: mounts.check_all(&app.mounts)?,
        gpu: app.gpu,
        no_new_privileges: app.no_new_privileges,
        on_app_exit: app.on_app_exit,
        network: app.network,
        systempaths_unconfined: app.systempaths_unconfined,
        require_local_image: false,
        direct_display: app.direct_display,
        compat_tools: Vec::new(),
    }))
}

/// Convert the wire `StreamSpec` into agent `StreamParams`, storing the assigned codec
/// verbatim — `QUASAR_CODEC` is applied later at session build so the assigned value
/// survives for the effective-media snapshot. An unrecognised wire codec is a hard
/// error: the assignment must be rejected rather than silently streaming H.264 while
/// `sessions.codec` claims otherwise.
fn stream_to_params(s: StreamSpec) -> anyhow::Result<StreamParams> {
    let codec = match s.codec.as_deref() {
        Some(c) => crate::session::Codec::parse(c)?,
        None => crate::session::Codec::H264,
    };
    Ok(StreamParams {
        width: s.width,
        height: s.height,
        fps: s.fps,
        bitrate_kbps: s.bitrate_kbps,
        h264_profile: s.h264_profile,
        codec,
        abr_floor_kbps: s.abr_floor_kbps,
        mic: s.mic,
    })
}

fn ack(id: String, ok: bool, error: Option<String>) -> AgentMsg {
    AgentMsg::Ack { id, ok, error }
}

/// A fresh build's wait for the runtime it was to adopt (amendment 59): `None` once released,
/// else the session's end, once stopped or past `deadline`. The manager parks that report until
/// the runtime's proof is sent ([`SessionManager::relay`]).
fn await_adopted_release(
    released: &AtomicBool,
    stop: &AtomicBool,
    deadline: Instant,
) -> Option<SessionEvent> {
    while !released.load(Ordering::Acquire) {
        if stop.load(Ordering::Relaxed) {
            return Some(SessionEvent::Stopped {
                bytes_used: None,
                detail: None,
            });
        }
        if Instant::now() >= deadline {
            return Some(SessionEvent::Failed(
                "the runtime it was to adopt did not shut down".to_string(),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

/// `session_state.error` for a session the previous agent process was still running when it
/// ended. No `reason_code` fits (agent-api.md defines only `app_exited_early`), so the prose
/// field carries it: an agent update ends that host's sessions (#352 decision 9).
const RECOVERED_SESSION_ERROR: &str = "the node agent restarted while this session was running \
     (the agent was updated, replaced or stopped), so the session ended";

/// The terminal report for a session found live in the previous agent process's ledger.
fn recovered_terminal(session_id: &str, lifecycle_v1: bool) -> AgentMsg {
    let mut msg = qualified_home_terminal(session_id, crate::home_cleanup::TerminalKind::Failed);
    if let AgentMsg::SessionState {
        error, end_reason, ..
    } = &mut msg
    {
        *error = Some(RECOVERED_SESSION_ERROR.to_string());
        *end_reason = lifecycle_v1.then_some("agent_restarted");
    }
    msg
}

fn qualified_home_terminal(
    session_id: &str,
    terminal: crate::home_cleanup::TerminalKind,
) -> AgentMsg {
    AgentMsg::SessionState {
        session_id: session_id.to_owned(),
        state: terminal.as_str().to_owned(),
        detail: None,
        error: None,
        reason_code: None,
        app_log_tail: None,
        home_seed: None,
        runtime_held: None,
        launch_progress: None,
        swap_id: None,
        end_reason: None,
    }
}

/// Run startup work which is only safe after API-owned applications have retired.
/// A failed retirement blocks this process before it can sweep legacy containers or
/// register with the control plane, so a supervisor retries without releasing a home.
pub(crate) fn post_application_retirement<F, G>(
    applications_retired: bool,
    retire_audio: F,
    sweep_legacy: G,
) -> Option<usize>
where
    F: FnOnce(),
    G: FnOnce() -> usize,
{
    if !applications_retired {
        return None;
    }
    retire_audio();
    Some(sweep_legacy())
}

/// The boot-only legacy sweep: remove this agent's own pre-API `quasar-sess-*`
/// siblings through the runtime API, and report how many were removed. Foreign,
/// unlabelled and API-owned containers are preserved and only counted — they are
/// somebody else's to reap. A listing failure is logged and the boot continues,
/// exactly as the CLI sweep's `ps` failure did: a legacy container left behind is
/// retried next boot, while refusing to start would strand the host.
pub(crate) fn legacy_container_sweep(api: &crate::runtime::RuntimeClient) -> usize {
    match api
        .retire_legacy_containers(vec![
            crate::session::container::SESSION_NAME_PREFIX.to_owned()
        ])
        .wait()
    {
        Ok(outcome) => {
            if outcome.preserved > 0 || outcome.unresolved > 0 {
                info!(
                    token = "legacy-container-sweep-summary",
                    removed = outcome.removed,
                    preserved = outcome.preserved,
                    unresolved = outcome.unresolved,
                    "startup legacy sweep finished; preserved containers this agent cannot \
                     prove it owns were left for operator review"
                );
            }
            outcome.removed
        }
        Err(error) => {
            warn!(
                token = "legacy-container-list-failed",
                %error,
                "the startup legacy container listing failed; pre-API containers from an \
                 older agent may remain and will be retried on the next boot"
            );
            0
        }
    }
}

/// Aborts the process-lifetime application cleanup maintenance task on orderly shutdown.
struct ApplicationCleanupGuard(tokio::task::JoinHandle<()>);

impl Drop for ApplicationCleanupGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One maintenance pass over every durable journal an interrupted teardown can leave
/// behind: the caller's pending map, then the application, audio and diagnostic
/// journals. Caller obligations run first because runtime recovery correctly skips
/// `Running` records; a caller-map error never starves durable journal cleanup.
///
/// Each journal is recovered INDEPENDENTLY and its failure is aggregated, never
/// propagated early: a wedged application record must not leave an audio sidecar
/// running until the next agent restart, which is exactly the shape of the defect
/// this pass exists to close. `audio` is the ROUTINE variant, which never stops a
/// live sidecar — `runtime::helper_tests::ordinary_audio_recovery_preserves_live_work_but_boot_retirement_stops_it`.
fn application_cleanup_maintenance_tick<F, G, H, I>(
    pending: F,
    journal: G,
    audio: H,
    diagnostics: I,
) -> Result<(), crate::runtime::RuntimeError>
where
    F: FnOnce() -> anyhow::Result<()>,
    G: FnOnce() -> Result<(), crate::runtime::RuntimeError>,
    H: FnOnce() -> Result<(), crate::runtime::RuntimeError>,
    I: FnOnce() -> Result<(), crate::runtime::RuntimeError>,
{
    if let Err(error) = pending() {
        tracing::warn!(
            token = "application-pending-map-unavailable",
            "caller application pending map could not be scanned: {error}"
        );
    }
    let mut failure = journal().err();
    if let Err(error) = audio() {
        tracing::warn!(
            token = "runtime-audio-cleanup-maintenance-pending",
            "audio sidecar cleanup maintenance remains pending: {error}"
        );
        failure = failure.or(Some(error));
    }
    if let Err(error) = diagnostics() {
        tracing::warn!(
            token = "runtime-diagnostic-cleanup-maintenance-pending",
            "diagnostic helper cleanup maintenance remains pending: {error}"
        );
        failure = failure.or(Some(error));
    }
    failure.map_or(Ok(()), Err)
}

/// Retry every durable cleanup obligation a teardown can leave unproven: application,
/// audio-sidecar and diagnostic-helper journals. A live workload has no cleanup intent
/// and is therefore invisible to this pass; boot retirement, not this, ends prior work.
fn spawn_application_cleanup_recovery() -> ApplicationCleanupGuard {
    let handle = tokio::spawn(async move {
        // Startup already performed a bounded pass. Delay the first maintenance retry
        // so it cannot immediately duplicate that boot work, then keep the steady cadence.
        sleep(Duration::from_secs(30)).await;
        let mut ticker = tokio::time::interval(Duration::from_secs(30));
        ticker.tick().await; // discard interval's immediate tick
        loop {
            let outcome = tokio::task::spawn_blocking(|| {
                application_cleanup_maintenance_tick(
                    || {
                        crate::session::container::recover_pending_application_operations(
                            |operation| {
                                crate::runtime::configured()
                                    .and_then(|api| {
                                        api.abandon_application(operation.to_owned()).wait()
                                    })
                                    .map_err(|error| anyhow::anyhow!(error))
                            },
                        )
                    },
                    || {
                        crate::runtime::configured()
                            .and_then(|api| api.recover_application_cleanup().wait())
                    },
                    || {
                        crate::runtime::configured()
                            .and_then(|api| api.recover_audio_sidecars().wait())
                    },
                    || {
                        crate::runtime::configured()
                            .and_then(|api| api.recover_diagnostics().wait())
                    },
                )
            })
            .await;
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn!(
                    token = "runtime-application-cleanup-maintenance-pending",
                    "application cleanup maintenance remains pending: {error}"
                ),
                Err(error) => warn!(
                    token = "runtime-application-cleanup-maintenance-join",
                    "application cleanup maintenance task failed: {error}"
                ),
            }
            ticker.tick().await;
        }
    });
    ApplicationCleanupGuard(handle)
}

/// Aborts the library-scan task when this connection ends: a stale scanner must never
/// outlive its node_secret.
struct LibraryScanGuard(tokio::task::JoinHandle<()>);

impl Drop for LibraryScanGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Spawn the Steam library discovery scanner: one pass 30 s after registration (so it
/// does not contend with the post-reconnect burst), then every 60 s. Each pass runs on
/// a blocking thread and swallows its own errors — a scan failure must never be fatal.
/// The node-secret HTTP client for this connection's pull channels: same transport policy
/// as the websocket (#12), so a pinned host never has one client accept the control plane
/// while the other refuses it.
fn cp_client(cfg: &Config, node_secret: String) -> Result<crate::cp_http::CpClient, String> {
    crate::cp_http::CpClient::new(
        &cfg.transport,
        cfg.http_base_url(),
        cfg.node_name.clone(),
        node_secret,
    )
}

fn spawn_library_scanner(cp: crate::cp_http::CpClient) -> LibraryScanGuard {
    let handle = tokio::spawn(async move {
        sleep(Duration::from_secs(30)).await;
        // Poll cadence is NOT scan cadence. This ticker only asks whether a scan is
        // queued for this host; the control plane's janitor decides how often a home is
        // walked (QUASAR_LIBRARY_SCAN_INTERVAL). Matching the two meant a queued scan
        // could sit unclaimed for another full interval, so this is a cheap indexed
        // query at 60 s while the filesystem walk stays paced by the janitor.
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        ticker.tick().await; // discard the immediate first tick
        loop {
            let client = LibraryScanClient::with_mount_reader(
                cp.clone(),
                std::sync::Arc::new(HelperMountReader::default()),
            );
            if let Err(e) = tokio::task::spawn_blocking(move || client.run_pass()).await {
                warn!(
                    token = "library-scan-join-error",
                    "library-scan: scanner task join error: {e}"
                );
            }
            ticker.tick().await;
        }
    });
    LibraryScanGuard(handle)
}

/// The host's node_secret for the pull channels' HTTP auth, read from the file written
/// at enrollment. `None` when the file is missing or empty.
fn current_node_secret(cfg: &Config) -> Option<String> {
    std::fs::read_to_string(&cfg.node_secret_path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// #519: is there any path left for this process to register — a persisted
/// `node_secret` or an `ENROLLMENT_TOKEN`? With neither, retrying is pointless:
/// nothing later can conjure a token that was never in the environment.
fn enrollment_reachable(cfg: &Config) -> Result<(), String> {
    if current_node_secret(cfg).is_some() {
        return Ok(());
    }
    match &cfg.enrollment_token {
        Some(t) if !t.trim().is_empty() => Ok(()),
        _ => Err(format!(
            "no persisted node_secret at {} and neither QUASAR_ENROLLMENT nor ENROLLMENT_TOKEN \
             is set: this agent can never register as-is. Paste the enrollment string from \
             Admin -> Fleet -> Add host into QUASAR_ENROLLMENT (or set ENROLLMENT_TOKEN; see \
             docs/configuration.md#enrollment_token), then restart the container.",
            cfg.node_secret_path
        )),
    }
}

/// The configured enrollment token, whitespace-only folded to `None` — the same
/// view [`enrollment_reachable`] takes, so "can register" and "what to present"
/// cannot disagree.
fn configured_enrollment_token(cfg: &Config) -> Option<&str> {
    cfg.enrollment_token
        .as_deref()
        .filter(|t| !t.trim().is_empty())
}

/// Pick the credential for one `register`.
///
/// A saved node secret normally wins: it is the steady-state credential, and
/// enrolling again rotates it (and is refused outright against a live agent, #96).
/// `prefer_enrollment_token` is the single #199 exception — see [`stale_identity`].
/// It is a *preference*, never a way to make a registerable agent unregisterable:
/// with no token configured the saved secret is still used.
fn choose_auth(cfg: &Config, prefer_enrollment_token: bool) -> anyhow::Result<Auth> {
    let token = configured_enrollment_token(cfg).map(str::to_string);
    if prefer_enrollment_token {
        if let Some(enrollment_token) = token.clone() {
            return Ok(Auth::Enrollment { enrollment_token });
        }
    }
    if let Ok(secret) = std::fs::read_to_string(&cfg.node_secret_path) {
        let secret = secret.trim().to_string();
        if !secret.is_empty() {
            return Ok(Auth::Reconnect {
                node_secret: secret,
            });
        }
    }
    match token {
        Some(enrollment_token) => Ok(Auth::Enrollment { enrollment_token }),
        None => anyhow::bail!(
            "no node_secret at {} and ENROLLMENT_TOKEN not set; cannot register",
            cfg.node_secret_path
        ),
    }
}

/// Log a refused `register` and produce the error `connect_and_run` returns.
///
/// A function rather than three `bail!`s inline so the #199 loop can be tested without
/// a socket: this is the same call the live path makes, and its result is what
/// [`EnrollmentFallback::observe`] reads.
fn register_reject_error(
    cfg: &Config,
    code: &str,
    message: &str,
    presented_saved_secret: bool,
) -> anyhow::Error {
    // #199: `host_not_found` for a register carrying a SAVED secret is the one reject
    // the agent can act on itself. The control plane's remedy ("enroll with an
    // enrollment token") is exactly what the operator already did — the token just
    // never gets presented while a secret exists on disk.
    match stale_identity(
        code,
        presented_saved_secret,
        configured_enrollment_token(cfg).is_some(),
    ) {
        Some(StaleIdentity::ReEnroll) => {
            let detail = stale_identity_message(&cfg.node_secret_path, StaleIdentity::ReEnroll);
            warn!(token = "cp-register-stale-identity", "{detail}");
            anyhow::Error::new(StaleNodeSecret(format!(
                "control plane rejected register: {code}: {message} — {detail}"
            )))
        }
        Some(StaleIdentity::Unresolvable) => {
            let detail = stale_identity_message(&cfg.node_secret_path, StaleIdentity::Unresolvable);
            error!(
                token = "cp-register-stale-identity-unresolvable",
                "{detail}"
            );
            anyhow::anyhow!("control plane rejected register: {code}: {message} — {detail}")
        }
        None => anyhow::anyhow!("control plane rejected register: {code}: {message}"),
    }
}

/// The one piece of credential state the reconnect loop carries between attempts (#199).
///
/// Armed by a stale-secret reject, consumed by the very next attempt. The consumption is
/// the whole point: a latch would keep presenting the enrollment token forever, and a
/// single-use token that has already been spent would then leave a host that a returning
/// control plane could still have re-admitted on its saved secret with nothing to offer
/// it. Alternating costs one extra attempt on the backoff ramp and gives both
/// credentials a turn.
#[derive(Default)]
struct EnrollmentFallback {
    armed: bool,
}

impl EnrollmentFallback {
    /// Hand the arming to the attempt about to be made, and disarm. The attempt AFTER
    /// this one goes back to the saved secret unless another reject arms it again.
    fn take_for_attempt(&mut self) -> bool {
        std::mem::take(&mut self.armed)
    }

    /// Arm iff this failure was the stale-secret reject. Every other failure — a dead
    /// socket, a bad token, a TLS pin mismatch — leaves the preference where it is.
    fn observe(&mut self, err: &anyhow::Error) {
        if err.downcast_ref::<StaleNodeSecret>().is_some() {
            self.armed = true;
        }
    }
}

/// The control plane's answer to a reconnect naming a host it has never heard of.
/// Not an enum value in `agent-api.md` — matched as the string the handler writes.
const HOST_NOT_FOUND: &str = "host_not_found";

/// What a `host_not_found` reject means for the credential this agent holds (#199).
///
/// The reject is *correct* whenever an agent data volume outlives the enrollment
/// that filled it: the secret inside was minted by a DIFFERENT control plane (or
/// this host row was deleted), so the new one has never seen the node. What the
/// control plane cannot know is that the operator already did what its message
/// asks — an enrollment token is sitting right there in the environment, losing
/// to the saved secret on every attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaleIdentity {
    /// A token is configured: present it on the next attempt instead. Enrollment
    /// mints a fresh identity here and overwrites the saved secret, so the
    /// following reconnect is ordinary.
    ReEnroll,
    /// No token: nothing this process can do makes the saved secret valid here.
    Unresolvable,
}

/// Classify a rejected `register`. `None` for anything that is not "the saved
/// secret is unknown here" — notably a `host_not_found` answering a register that
/// already carried the enrollment token, where re-sending it would be a loop
/// rather than a recovery.
fn stale_identity(
    code: &str,
    presented_saved_secret: bool,
    has_enrollment_token: bool,
) -> Option<StaleIdentity> {
    if code != HOST_NOT_FOUND || !presented_saved_secret {
        return None;
    }
    Some(if has_enrollment_token {
        StaleIdentity::ReEnroll
    } else {
        StaleIdentity::Unresolvable
    })
}

/// The operator-facing line for each case. The control plane's own message cannot
/// carry this: only the agent knows where its secret is kept.
fn stale_identity_message(node_secret_path: &str, kind: StaleIdentity) -> String {
    let cause = format!(
        "the node secret saved at {node_secret_path} identifies no host on this control plane. \
         That is what a saved identity from a DIFFERENT control plane looks like — an agent data \
         volume that outlived an earlier enrollment — or a host row that was deleted here"
    );
    match kind {
        // What is about to happen, not how it will turn out. The enrollment token is
        // single-use and expiring: a spent one is refused too, and a line promising the
        // operator that nothing is needed would then repeat next to every failure.
        StaleIdentity::ReEnroll => format!(
            "{cause}. Presenting the configured enrollment token on the next attempt instead of \
             the saved secret. If the control plane accepts it this host gets a fresh identity \
             there and {node_secret_path} is replaced; if the token has already been used or has \
             expired, that attempt is refused too and a fresh enrollment string is needed."
        ),
        // The volume is NOT named: it is the compose project that decides its name, the
        // agent cannot see one, and an agent that is not in a container has none.
        StaleIdentity::Unresolvable => format!(
            "{cause}, and no enrollment token is configured — every reconnect will be refused the \
             same way. Clear the saved identity and enroll again: the command from \
             Admin -> Fleet -> Add host does the clearing with QUASAR_RESET_IDENTITY=1, or \
             stop this agent and delete {node_secret_path} yourself (in a container install that \
             file is inside the agent's data volume, so removing that volume is the same thing)."
        ),
    }
}

/// `connect_and_run`'s error when a register was refused as [`StaleIdentity::ReEnroll`].
/// Typed rather than a string so the run loop can act on it without matching prose:
/// it forces exactly the NEXT attempt to present the enrollment token.
#[derive(Debug)]
struct StaleNodeSecret(String);

impl std::fmt::Display for StaleNodeSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StaleNodeSecret {}

/// What the agent has to say about an HTTP status the control plane answered the
/// WebSocket upgrade with, before any `register` was sent (#199 follow-up).
///
/// `429` is the one status the agent can explain better than the transport can: it
/// is the control plane's enrollment-failure limiter, and by construction the agent
/// has just watched its own registers be refused ten times in a minute. Logged bare
/// — `HTTP error: 429 Too Many Requests` — it reads as a second, unrelated fault,
/// which is exactly how it was reported. Everything else gets `None` and stays an
/// ordinary connection failure: inventing prose for a status the agent has no
/// insight into is how a log line starts lying.
///
/// The *accounting* deliberately did not change. Not counting the `host_not_found`
/// rejects that trip the limiter would make `/agent/ws` a rate-unbounded node-name
/// oracle (an unknown name answers `host_not_found`, a known one `auth_failed`, so
/// misses would be free), so the limiter keeps counting them and this is presentation.
fn describe_upgrade_refusal(status: u16) -> Option<&'static str> {
    match status {
        429 => Some(
            "the control plane is rate-limiting this address. Usually that is its \
             enrollment-failure limiter, tripped by the refused registers above: ten refused \
             registers with no minute's gap between them, lifting a minute after the LAST \
             refusal — so a run of refusals on a backoff that never idles a full minute trips it \
             however long it takes. It also answers 429 when more than ten handshakes from this \
             address are in flight at once, which is what a fleet of agents behind one NAT can do \
             on a simultaneous reconnect; in that case there will be no refusals above. Either \
             way this is a consequence of something else, not a separate fault: the agent keeps \
             retrying on its backoff and is admitted again once the window passes. Act on what \
             the refusals said — if a line above reports the saved identity is unresolvable here, \
             that is the fault to fix; the 429 needs nothing done about it on its own.",
        ),
        _ => None,
    }
}

/// A WebSocket upgrade the control plane refused with a status
/// [`describe_upgrade_refusal`] has an explanation for. Carried as a concrete type so
/// the reconnect loop can recognise it through `anyhow` — the same trick
/// [`StaleNodeSecret`] uses — and pick its log token and its counting by status.
#[derive(Debug)]
struct UpgradeRefused {
    status: u16,
    detail: &'static str,
}

impl std::fmt::Display for UpgradeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "control plane refused the connection with HTTP {}: {}",
            self.status, self.detail
        )
    }
}

impl std::error::Error for UpgradeRefused {}

/// Turn a failed WebSocket connect into the error `connect_and_run` returns.
///
/// Only an [`Error::Http`](tungstenite::Error::Http) — the upgrade reaching the control
/// plane and being answered with a plain HTTP response — can carry a status, and only a
/// status this agent can explain becomes an [`UpgradeRefused`]. Everything else (a dead
/// socket, a TLS pin mismatch, DNS) passes through unchanged.
fn upgrade_error(err: tungstenite::Error) -> anyhow::Error {
    if let tungstenite::Error::Http(resp) = &err {
        let status = resp.status().as_u16();
        if let Some(detail) = describe_upgrade_refusal(status) {
            return anyhow::Error::new(UpgradeRefused { status, detail });
        }
    }
    anyhow::Error::new(err)
}

/// Whether a failed connect/register cycle should bump
/// `consecutive_registration_failures` (#199 follow-up).
///
/// A refused upgrade is not a registration attempt — no `register` was sent — and the
/// refusals that caused it were each counted already. Letting it count again buries the
/// cause: `/health`'s `reason` is the LAST recorded failure, so the 429 would overwrite
/// the stale-identity line that says what to actually fix.
///
/// It is suppressed only once the verdict is already out. An agent that sees nothing
/// *but* 429s — its own counter reset by a restart, or another agent behind the same
/// address having spent the budget — has to be able to reach unhealthy, or a host that
/// never connects would answer `/health` with `ok` forever.
fn counts_as_registration_failure(refused_upgrade: bool, already_unhealthy: bool) -> bool {
    !(refused_upgrade && already_unhealthy)
}

/// Write the verified pin beside the node secret the first time a pinned connection
/// registers. Never overwrites what a reconnect merely re-learned; two cases do
/// overwrite, and both are a pin that differs from the file AND has just verified a real
/// handshake:
///   - a rotation the operator drove through CONTROL_PLANE_FINGERPRINT;
///   - `enrolled` — this register minted a NEW node identity (#199). The saved pin
///     belongs to the identity that was just replaced: on the re-enrollment path it is a
///     DIFFERENT control plane's certificate, and leaving it would strand the host the
///     moment `QUASAR_ENROLLMENT` is removed from the environment — which is exactly what
///     the docs tell operators to do once enrolled.
fn persist_pin_if_new(cfg: &Config, enrolled: bool) {
    let crate::enrollment::TransportPolicy::Pinned(fp) = &cfg.transport else {
        return;
    };
    let path = cfg.pin_path();
    // Compared as fingerprints, not as bytes: the file may have been hand-written
    // lowercase or with a `sha256:` prefix.
    let saved = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| crate::enrollment::Fingerprint::parse(&s).ok());
    if saved.as_ref() == Some(fp) {
        return;
    }
    let occupied = std::fs::symlink_metadata(&path).is_ok();
    let rotating =
        occupied && (enrolled || cfg.pin_source == Some(crate::enrollment::PinSource::Env));
    if occupied && !rotating {
        return;
    }
    let written = if rotating {
        replace_pin_file(&path, fp)
    } else {
        create_pin_file(&path, fp)
    };
    match written {
        // `Ok(false)` = the path was taken between the check and the create. Another
        // agent (or an attacker's symlink) owns it; leaving it alone is the safe answer.
        Ok(false) => {}
        Ok(true) => {
            info!(token = "cp-tls-pin-persisted", path = %path, rotated = rotating, "control-plane certificate pin saved")
        }
        Err(e) => {
            warn!(token = "cp-tls-pin-persist-failed", path = %path, "could not save the certificate pin: {e}")
        }
    }
}

/// `O_CREAT|O_EXCL` at 0600: no symlink is followed (EEXIST even for a dangling one), no
/// TOCTOU window behind the occupancy check above, and no umask widening. `Ok(false)`
/// means the path was already taken.
fn create_pin_file(path: &str, fp: &crate::enrollment::Fingerprint) -> std::io::Result<bool> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = std::path::Path::new(path).parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e),
    };
    f.write_all(format!("{fp}\n").as_bytes())?;
    Ok(true)
}

/// The rotation path, the only one allowed to overwrite. Writes a pid-scoped temp with the
/// same `create_new` + 0600 rules and renames over the target: `rename(2)` replaces the
/// symlink itself rather than writing through it, and a reader never sees a half-file.
fn replace_pin_file(path: &str, fp: &crate::enrollment::Fingerprint) -> std::io::Result<bool> {
    let tmp = format!("{path}.{}.tmp", std::process::id());
    if !create_pin_file(&tmp, fp)? {
        return Ok(false);
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(true),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn persist_node_secret(path: &str, secret: &str) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = std::path::Path::new(path).parent() {
        std::fs::create_dir_all(parent)?;
    }
    // 0600: this is the host's credential and the default path is under
    // world-readable /tmp. `mode()` only applies on create, so a pre-existing file
    // must be tightened explicitly below.
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(secret.as_bytes())?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// `RuntimeSettings::effective_map()` plus the env-only WebTransport sender
/// settings latched at agent start (`agent-api.md §capacity`, amendment 113).
/// Assembled here — never inside `RuntimeSettings::effective_map()` — because
/// `effective_map()` feeds `deployment_settings` (`deployment_map()`), which
/// expects only catalog keys and parses non-string catalog values as JSON.
fn capacity_effective_settings(
    settings: &crate::session::settings::RuntimeSettings,
) -> std::collections::BTreeMap<String, String> {
    capacity_effective_settings_with(
        settings,
        crate::session::settings::wt_audio_pacing(),
        crate::session::settings::wt_capacity(),
    )
}

fn capacity_effective_settings_with(
    settings: &crate::session::settings::RuntimeSettings,
    wt_audio_pacing: crate::session::settings::WtAudioPacing,
    wt_capacity: crate::session::settings::WtCapacity,
) -> std::collections::BTreeMap<String, String> {
    let mut map = settings.effective_map();
    map.insert(
        "wt_audio_pacing".to_string(),
        wt_audio_pacing.as_str().to_string(),
    );
    map.insert("wt_capacity".to_string(), wt_capacity.as_str().to_string());
    map
}

async fn send_fresh_capacity<S>(sink: &mut S, mgr: &mut SessionManager) -> anyhow::Result<()>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let cap = offload_probe(detect_capacity_blocking).await;
    mgr.adopt_inventory(cap.gpus.clone(), cap.vram_targets);
    // Some inventory changes are only seen here (the 15 s refresh): without this their
    // stale checks are never forgotten and the new GPU is never probed (#301).
    mgr.notify_probe_inputs_if_changed();
    // A warm-up holds an encode slot for its duration. Applied to the REPORTED copy
    // only: `mgr.gpu_inventory` keeps the true inventory, so an assignment is still
    // validated against the hardware that exists.
    let mut cap_gpus = cap.gpus;
    crate::session::warmup::apply_encode_slot_reservation(&mut cap_gpus, mgr.warmup_reserved());
    let gpu_sets = mgr.gpu_codec_sets();
    apply_gpu_codecs(&mut cap_gpus, &gpu_sets);
    let msg = AgentMsg::Capacity {
        transports: crate::webtransport::capacity(),
        compat_tools: crate::compat_tools::capacity(),
        source_preparation: mgr.source_policy.as_ref().and_then(|p| p.report()),
        deployment_settings: Some(mgr.deployment_baseline.deployment_map()),
        config_policy_accepted_groups: mgr.policy_accepted_groups.clone(),
        config_policy_legacy_map_applied_id: mgr.policy_delivery_ack.clone(),
        host: cap.host,
        gpus: cap_gpus,
        gpu_detection: cap.gpu_detection,
        gpu_detection_reason: cap.gpu_detection_reason,
        console_capabilities: Some(cap.console),
        effective_settings: Some(capacity_effective_settings(
            &mgr.codec_stack().host_settings(),
        )),
        codecs: Some(host_codecs_from_sets(&gpu_sets)),
        codec_throughput: advertised_codec_throughput(&mgr.host_codec_report),
        readiness: Some(mgr.codec_stack().readiness(&mgr.readiness)),
    };
    send(sink, &msg).await
}

/// Send a `handle_control` reply with the capacity reports it needs.
async fn send_control_reply<S>(
    sink: &mut S,
    mgr: &mut SessionManager,
    reply: AgentMsg,
) -> anyhow::Result<()>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let typed_applied =
        matches!(&reply, AgentMsg::ConfigPolicyState { phase, .. } if phase == "applied");
    // agent-api.md §RH05: the fresh baseline precedes a
    // `deployment_baseline_changed` rejection on this ordered socket, so the
    // control plane reads the rejection against current evidence.
    if matches!(&reply, AgentMsg::ConfigPolicyState { error: Some(code), .. }
        if code == "deployment_baseline_changed")
    {
        send_fresh_capacity(sink, mgr).await?;
    }
    send(sink, &reply).await?;
    for msg in std::mem::take(&mut mgr.lifecycle_out) {
        send(sink, &msg).await?;
    }
    // A typed apply can withdraw probe-proven codecs (`zerocopy`); the control
    // plane must not keep routing on the old set.
    if typed_applied {
        send_fresh_capacity(sink, mgr).await?;
    }
    Ok(())
}

pub(crate) async fn send<S>(sink: &mut S, msg: &AgentMsg) -> anyhow::Result<()>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let json = serde_json::to_string(msg)?;
    sink.send(Message::Text(json.into())).await?;
    Ok(())
}

pub(crate) async fn recv<S>(stream: &mut S) -> anyhow::Result<String>
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        match stream.next().await {
            None => anyhow::bail!("WebSocket closed by server"),
            Some(Err(e)) => return Err(e.into()),
            Some(Ok(Message::Text(t))) => return Ok(t.to_string()),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue, // handled by tungstenite
            Some(Ok(Message::Close(_))) => anyhow::bail!("WebSocket closed by server"),
            Some(Ok(other)) => {
                debug!(
                    token = "ws-non-text-message",
                    "ignoring non-text WS message: {other:?}"
                );
            }
        }
    }
}

/// Validate the scheduled GPU against `inventory` and pin the session to it: render node,
/// and the CUDA ordinal on the NVENC path. The media host probe binds through this same
/// function (`host_probe::media`), so a probe exercises the binding a session gets.
pub(crate) fn bind_gpu(
    inventory: &[crate::messages::GpuCapacity],
    gpu_index: i32,
    cfg: &mut SessionConfig,
) -> anyhow::Result<()> {
    let gpu = inventory
        .iter()
        .find(|gpu| gpu.index == gpu_index)
        .ok_or_else(|| {
            anyhow::anyhow!(
            "scheduled GPU index {gpu_index} is absent from the agent's latest capacity inventory"
        )
        })?;

    if cfg.encoder == EncoderChoice::Openh264 {
        return Ok(());
    }

    // `app.gpu=false` is not invalid: a benchmark app may feed a hardware
    // compositor without needing GPU access itself, and the app contract has no
    // separate "this workload requires a GPU" signal to validate against.

    let reported = gpu.render_node.as_deref().ok_or_else(|| anyhow::anyhow!(
        "scheduled GPU {gpu_index} ({} {}) has no reported render node; hardware encode cannot be pinned safely",
        gpu.vendor, gpu.model
    ))?;
    if cfg.render_node == "software" {
        anyhow::bail!(
            "hardware encoder {:?} cannot run with render_node=software; configure the reported node {reported}",
            cfg.encoder
        );
    }
    // Accept either exact identity capacity carries: the stable by-path
    // `render_node` or the in-container `device_path`. Never resolve the host's
    // by-path symlink here — it is not necessarily mounted even when the
    // corresponding renderD node is. An empty render_node (QUASAR_RENDER_NODE
    // unset) is unpinned: adopt the scheduled GPU's node below, matching the
    // scheduler's schedulableBindingSQL — the two resolvers must not diverge.
    let resolved_reported = gpu.device_path.as_deref().unwrap_or(reported);
    if !cfg.render_node.is_empty()
        && cfg.render_node != reported
        && cfg.render_node != resolved_reported
    {
        anyhow::bail!(
            "configured render node {} does not match scheduled GPU {gpu_index} node {reported} (resolved {resolved_reported})",
            cfg.render_node
        );
    }

    match cfg.encoder {
        EncoderChoice::Va if !matches!(gpu.vendor.as_str(), "amd" | "intel") => {
            anyhow::bail!(
                "VA encoder is incompatible with scheduled {} GPU {gpu_index}",
                gpu.vendor
            )
        }
        EncoderChoice::Nvenc if gpu.vendor != "nvidia" => {
            anyhow::bail!(
                "NVENC is incompatible with scheduled {} GPU {gpu_index}",
                gpu.vendor
            )
        }
        EncoderChoice::Nvenc => {
            cfg.cuda_device_id = capacity::nvidia_cuda_index_for_render_node(reported)
                .ok_or_else(|| anyhow::anyhow!(
                    "cannot map scheduled NVIDIA GPU {gpu_index} node {reported} to a CUDA device by PCI identity"
                ))?;
        }
        // Vulkan is pinned by the compositor-created GstVulkanDevice —
        // waylanddisplaysrc selects it from this render node and interpipe
        // forwards the context query — so it needs no ordinal.
        EncoderChoice::Vulkan => {}
        _ => {}
    }
    cfg.render_node = resolved_reported.to_string();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{AbrMode, EncoderChoice};

    #[tokio::test]
    async fn restart_readback_requires_open_device_and_fresh_passing_media_child() {
        let dir = tempfile::tempdir().unwrap();
        let device = dir.path().join("render-node");
        std::fs::write(&device, b"device").unwrap();
        let path = device.to_str().unwrap();
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.apply_json(&serde_json::json!({"encoder":"va","render_node":path}));
        let gpu = crate::messages::GpuCapacity {
            index: 0,
            vendor: "amd".into(),
            model: "test".into(),
            vram_mb_total: 1,
            encode_slots_total: 1,
            render_node: Some(path.into()),
            device_path: Some(path.into()),
            driver_identity: Some("driver:test".into()),
            codecs: None,
            vulkan_encode_excluded: false,
        };
        let inventory = [gpu];
        use crate::host_probe::outcome::ChildEnd;
        let exited = |code| {
            Some(ChildEnd::Exited {
                code,
                stdout: String::new(),
                remediation: None,
            })
        };
        assert!(
            verify_boot_device_with(&settings, &inventory, |_| std::future::ready(exited(0))).await
        );
        assert!(
            !verify_boot_device_with(&settings, &inventory, |_| std::future::ready(exited(1)))
                .await
        );
        // A crash is proof against a chosen encoder; the auto-selected one gets the
        // vendor's other encoder, as it does once connected (#1784).
        let crash_then_pass = |auto: bool| {
            let mut settings = settings.clone();
            settings.encoder = EncoderChoice::Vulkan;
            settings.encoder_auto = auto;
            let inventory = inventory.clone();
            async move {
                let mut ends = vec![exited(0), Some(ChildEnd::Signaled(libc::SIGABRT))];
                verify_boot_device_with(&settings, &inventory, |_| {
                    std::future::ready(ends.pop().flatten())
                })
                .await
            }
        };
        assert!(!crash_then_pass(false).await);
        assert!(crash_then_pass(true).await);
        std::fs::remove_file(device).unwrap();
        let called = std::cell::Cell::new(false);
        assert!(
            !verify_boot_device_with(&settings, &inventory, |_| {
                called.set(true);
                std::future::ready(exited(0))
            })
            .await
        );
        assert!(
            !called.get(),
            "an inaccessible device must not spawn a media child"
        );
    }

    #[test]
    fn failed_application_retirement_prevents_audio_and_legacy_sweep_before_admission() {
        let calls = std::cell::RefCell::new(Vec::new());
        assert_eq!(
            post_application_retirement(
                false,
                || calls.borrow_mut().push("audio"),
                || {
                    calls.borrow_mut().push("sweep");
                    1
                },
            ),
            None
        );
        assert!(calls.borrow().is_empty());
        assert_eq!(
            post_application_retirement(
                true,
                || calls.borrow_mut().push("audio"),
                || {
                    calls.borrow_mut().push("sweep");
                    1
                },
            ),
            Some(1)
        );
        assert_eq!(&*calls.borrow(), &["audio", "sweep"]);
    }

    #[test]
    fn application_maintenance_runs_journal_recovery_after_a_pending_map_error() {
        let calls = std::cell::RefCell::new(Vec::new());
        application_cleanup_maintenance_tick(
            || {
                calls.borrow_mut().push("pending");
                anyhow::bail!("map poisoned")
            },
            || {
                calls.borrow_mut().push("journal");
                Ok(())
            },
            || {
                calls.borrow_mut().push("audio");
                Ok(())
            },
            || {
                calls.borrow_mut().push("diagnostics");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            &*calls.borrow(),
            &["pending", "journal", "audio", "diagnostics"]
        );
    }

    /// Every journal is its own obligation. An application record this agent cannot
    /// finish must not leave a stopped-but-unremoved audio sidecar running until the
    /// next restart — the live defect this pass closes — so one failure never skips
    /// the journals after it, and the pass still reports that something is pending.
    #[test]
    fn a_failed_journal_never_starves_the_ones_after_it_and_the_tick_still_reports_it() {
        for failing in ["journal", "audio", "diagnostics"] {
            let calls = std::cell::RefCell::new(Vec::new());
            let run = |name: &'static str| {
                calls.borrow_mut().push(name);
                if name == failing {
                    Err(crate::runtime::RuntimeError::from(
                        crate::runtime::ErrorKind::Unavailable,
                    ))
                } else {
                    Ok(())
                }
            };
            let outcome = application_cleanup_maintenance_tick(
                || {
                    calls.borrow_mut().push("pending");
                    anyhow::bail!("map poisoned")
                },
                || run("journal"),
                || run("audio"),
                || run("diagnostics"),
            );
            assert_eq!(
                &*calls.borrow(),
                &["pending", "journal", "audio", "diagnostics"],
                "{failing} failing must not skip the journals after it"
            );
            assert_eq!(
                outcome.unwrap_err().kind,
                crate::runtime::ErrorKind::Unavailable,
                "a pass with an unfinished obligation is not a clean pass"
            );
        }
        // All clean is still clean.
        assert!(
            application_cleanup_maintenance_tick(|| Ok(()), || Ok(()), || Ok(()), || Ok(()))
                .is_ok()
        );
    }

    /// A `Config` on a scratch `node_secret_path`, so these tests never touch a real
    /// `/tmp/quasar-*-secret` left by another test or a live agent.
    fn test_cfg(node_secret_path: &str, enrollment_token: Option<&str>) -> Config {
        Config {
            control_plane_url: "ws://localhost:8080".to_string(),
            node_name: "test-node".to_string(),
            enrollment_token: enrollment_token.map(str::to_string),
            node_secret_path: node_secret_path.to_string(),
            transport: crate::enrollment::TransportPolicy::Plaintext,
            pin_source: None,
            webpki_from_blob: false,
            startup_warnings: Vec::new(),
        }
    }

    #[test]
    fn journal_diagnostics_register_without_policy_capability() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        let cfg = test_cfg(path.to_str().unwrap(), Some("enrollment-token"));
        let normal = register_message(
            &cfg,
            false,
            Vec::new(),
            &crate::buildinfo::InstallFacts::default(),
            true,
            true,
            None,
        )
        .unwrap();
        let normal = serde_json::to_value(normal).unwrap();
        for station in [
            crate::diagnostic::Station::policy_journal_corrupt(),
            crate::diagnostic::Station::policy_journal_write_failed(),
        ] {
            let diagnostic = register_message(
                &cfg,
                false,
                Vec::new(),
                &crate::buildinfo::InstallFacts::default(),
                false,
                station.phase().policy_available(),
                None,
            )
            .unwrap();
            let diagnostic = serde_json::to_value(diagnostic).unwrap();
            assert!(diagnostic.get("config_policy_versions").is_none());
            assert!(diagnostic.get("config_policy_groups").is_none());
        }
        assert!(normal.get("config_policy_versions").is_some());
        assert!(normal.get("config_policy_groups").is_some());
    }

    /// Amendment 17 (#396): any install reports the engine it runs on; a host whose engine
    /// could not be inspected sends none of the three, which the control plane stores as
    /// unknown.
    #[test]
    fn register_carries_the_engine_facts_when_known_and_omits_them_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        let cfg = test_cfg(path.to_str().unwrap(), Some("enrollment-token"));
        let register = |install: &crate::buildinfo::InstallFacts| {
            serde_json::to_value(
                register_message(&cfg, false, Vec::new(), install, true, true, None).unwrap(),
            )
            .unwrap()
        };
        let known = crate::buildinfo::InstallFacts {
            engine: crate::buildinfo::EngineIdentity {
                engine: Some("podman".into()),
                engine_version: Some("5.8.4".into()),
                engine_mode: Some("rootless".into()),
            },
            ..Default::default()
        };
        let json = register(&known);
        assert_eq!(json["engine"], "podman");
        assert_eq!(json["engine_version"], "5.8.4");
        assert_eq!(json["engine_mode"], "rootless");
        let json = register(&crate::buildinfo::InstallFacts::default());
        for key in ["engine", "engine_version", "engine_mode"] {
            assert!(json.get(key).is_none(), "{key} sent while unknown");
        }
    }

    /// Amendment 14: an owned install registers `install_mode: "owned"` with its recovery
    /// actor's identity; every other install registers exactly as before, without the
    /// three owned-only fields even if discovery somehow carried them.
    #[test]
    fn only_an_owned_install_registers_the_recovery_actor_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        let cfg = test_cfg(path.to_str().unwrap(), Some("enrollment-token"));
        let register = |install: &crate::buildinfo::InstallFacts| {
            serde_json::to_value(
                register_message(&cfg, false, Vec::new(), install, true, true, None).unwrap(),
            )
            .unwrap()
        };
        let owned_only = [
            "recovery_actor_version",
            "recovery_actor_source_commit",
            "seed_version",
        ];

        let owned = register(&crate::buildinfo::InstallFacts {
            install_mode: Some(crate::buildinfo::InstallMode::Owned),
            updater_present: Some(true),
            recovery_actor_version: Some("0.4.0".into()),
            recovery_actor_source_commit: Some("cccccccccccccccccccccccccccccccccccccccc".into()),
            seed_version: None,
            engine: Default::default(),
        });
        assert_eq!(owned["install_mode"], "owned");
        assert_eq!(owned["updater_present"], true);
        assert_eq!(owned["recovery_actor_version"], "0.4.0");
        assert_eq!(
            owned["recovery_actor_source_commit"],
            "cccccccccccccccccccccccccccccccccccccccc"
        );
        assert!(
            owned.get("seed_version").is_none(),
            "absent, not null: {owned}"
        );

        let owned_dev = register(&crate::buildinfo::InstallFacts {
            install_mode: Some(crate::buildinfo::InstallMode::Owned),
            updater_present: Some(true),
            recovery_actor_version: Some("dev".into()),
            recovery_actor_source_commit: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
            seed_version: None,
            engine: Default::default(),
        });
        assert_eq!(owned_dev["install_mode"], "owned");
        assert!(
            owned_dev.get("recovery_actor_version").is_none(),
            "non-semver version should be filtered: {owned_dev}"
        );
        assert_eq!(
            owned_dev["recovery_actor_source_commit"],
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );

        let compose = register(&crate::buildinfo::InstallFacts {
            install_mode: Some(crate::buildinfo::InstallMode::Registry),
            updater_present: Some(true),
            recovery_actor_version: Some("0.4.0".into()),
            recovery_actor_source_commit: Some("cccccccccccccccccccccccccccccccccccccccc".into()),
            seed_version: Some("0.4.0".into()),
            engine: Default::default(),
        });
        assert_eq!(compose["install_mode"], "registry");
        let unknown = register(&crate::buildinfo::InstallFacts::default());
        assert!(unknown.get("install_mode").is_none());
        for key in owned_only {
            assert!(
                compose.get(key).is_none(),
                "{key} beside a registry install"
            );
            assert!(
                unknown.get(key).is_none(),
                "{key} beside an unknown install"
            );
        }
    }

    /// A pinned `Config` for the pin-file tests.
    fn pinned_cfg(
        node_secret_path: &str,
        fp: crate::enrollment::Fingerprint,
        pin_source: crate::enrollment::PinSource,
    ) -> Config {
        Config {
            transport: crate::enrollment::TransportPolicy::Pinned(fp),
            pin_source: Some(pin_source),
            ..test_cfg(node_secret_path, None)
        }
    }

    fn pin_fixture(byte: u8) -> crate::enrollment::Fingerprint {
        crate::enrollment::Fingerprint([byte; 32])
    }

    /// A readiness check by hand: `run_boot_gate` only reads id + status + wording, and a
    /// real probe would need devices these tests must not touch.
    fn gate_check(id: &str, status: &str) -> crate::messages::ReadinessCheck {
        crate::messages::ReadinessCheck {
            id: id.to_string(),
            status: status.to_string(),
            summary: format!("{id} is {status}"),
            remediation: format!("fix {id}"),
            observed_at: None,
            source: None,
            blocks: None,
        }
    }

    /// The #98 boot race as the gate sees it: host kernel has a node, this container has none.
    fn race_1_checks() -> Vec<crate::messages::ReadinessCheck> {
        vec![
            gate_check("render_node", crate::readiness::FAIL),
            gate_check("host_render_node", crate::readiness::PASS),
            gate_check("dri_node_app_access", crate::readiness::PASS),
        ]
    }

    /// Recorded effects, so a test asserts on what the gate DID rather than on log text.
    #[derive(Default)]
    struct GateSpy {
        in_flight_calls: AtomicU64,
        sleeps: AtomicU64,
        exits: AtomicU64,
        recorded: AtomicU64,
        cleared: AtomicU64,
    }

    #[test]
    fn a_provision_that_starts_during_the_delay_cancels_the_boot_exit() {
        let spy = GateSpy::default();
        // Quiescent when the decision is taken, busy by the time the delay ends: the exact
        // #66 race the post-sleep re-check exists for.
        let in_flight = || -> usize {
            if spy.in_flight_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                0
            } else {
                1
            }
        };
        let fx = BootGateEffects {
            in_flight: &in_flight,
            record_exit: &|| spy.recorded.fetch_add(1, Ordering::SeqCst) as u32 + 1,
            clear_exits: &|| {
                spy.cleared.fetch_add(1, Ordering::SeqCst);
            },
            sleep: &|_| {
                spy.sleeps.fetch_add(1, Ordering::SeqCst);
            },
            exit: &|_| {
                spy.exits.fetch_add(1, Ordering::SeqCst);
            },
        };
        let exited = run_boot_gate(&race_1_checks(), true, false, 0, &fx);
        assert!(
            !exited,
            "a provision in flight must never be killed by the exit"
        );
        assert_eq!(spy.exits.load(Ordering::SeqCst), 0);
        assert_eq!(spy.sleeps.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_quiescent_boot_race_exits_once_and_records_the_attempt() {
        let spy = GateSpy::default();
        let fx = BootGateEffects {
            in_flight: &|| 0usize,
            record_exit: &|| spy.recorded.fetch_add(1, Ordering::SeqCst) as u32 + 1,
            clear_exits: &|| {
                spy.cleared.fetch_add(1, Ordering::SeqCst);
            },
            sleep: &|_| {
                spy.sleeps.fetch_add(1, Ordering::SeqCst);
            },
            exit: &|code| {
                assert_eq!(code, 1, "the restart policy keys on a non-zero exit");
                spy.exits.fetch_add(1, Ordering::SeqCst);
            },
        };
        assert!(run_boot_gate(&race_1_checks(), true, false, 0, &fx));
        assert_eq!(spy.exits.load(Ordering::SeqCst), 1);
        assert_eq!(spy.recorded.load(Ordering::SeqCst), 1);
        assert_eq!(spy.sleeps.load(Ordering::SeqCst), 1);
        assert_eq!(spy.cleared.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_stay_verdict_neither_sleeps_nor_exits() {
        let spy = GateSpy::default();
        let fx = BootGateEffects {
            in_flight: &|| 0usize,
            record_exit: &|| spy.recorded.fetch_add(1, Ordering::SeqCst) as u32 + 1,
            clear_exits: &|| {
                spy.cleared.fetch_add(1, Ordering::SeqCst);
            },
            sleep: &|_| {
                spy.sleeps.fetch_add(1, Ordering::SeqCst);
            },
            exit: &|_| {
                spy.exits.fetch_add(1, Ordering::SeqCst);
            },
        };
        // Stale CDI modes: a restart reproduces them, so the gate must not spend a boot on it.
        let checks = vec![
            gate_check("render_node", crate::readiness::PASS),
            gate_check("host_render_node", crate::readiness::PASS),
            gate_check("dri_node_app_access", crate::readiness::FAIL),
        ];
        assert!(!run_boot_gate(&checks, true, true, 0, &fx));
        assert_eq!(spy.sleeps.load(Ordering::SeqCst), 0);
        assert_eq!(spy.exits.load(Ordering::SeqCst), 0);
        assert_eq!(spy.recorded.load(Ordering::SeqCst), 0);
        assert_eq!(
            spy.cleared.load(Ordering::SeqCst),
            0,
            "a fault is not a clean boot"
        );
    }

    #[test]
    fn a_clean_boot_clears_the_retry_streak() {
        let spy = GateSpy::default();
        let fx = BootGateEffects {
            in_flight: &|| 0usize,
            record_exit: &|| spy.recorded.fetch_add(1, Ordering::SeqCst) as u32 + 1,
            clear_exits: &|| {
                spy.cleared.fetch_add(1, Ordering::SeqCst);
            },
            sleep: &|_| {
                spy.sleeps.fetch_add(1, Ordering::SeqCst);
            },
            exit: &|_| {
                spy.exits.fetch_add(1, Ordering::SeqCst);
            },
        };
        let checks = vec![
            gate_check("render_node", crate::readiness::PASS),
            gate_check("host_render_node", crate::readiness::PASS),
        ];
        assert!(!run_boot_gate(&checks, true, true, 3, &fx));
        assert_eq!(spy.cleared.load(Ordering::SeqCst), 1);
        assert_eq!(spy.exits.load(Ordering::SeqCst), 0);
    }

    /// The boot-exit streak has to survive a restart-policy restart (same container, same
    /// /tmp) and be clearable, or the retry bound is not a bound.
    #[test]
    fn boot_exits_count_up_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("boot-exits");
        assert_eq!(read_boot_exits(&counter), 0, "no file is a fresh streak");
        assert_eq!(record_boot_exit(&counter), 1);
        assert_eq!(record_boot_exit(&counter), 2);
        assert_eq!(read_boot_exits(&counter), 2);
        std::fs::remove_file(&counter).unwrap();
        assert_eq!(read_boot_exits(&counter), 0);
        // A truncated or hand-edited file must read as a fresh streak, never panic.
        std::fs::write(&counter, "not-a-number").unwrap();
        assert_eq!(read_boot_exits(&counter), 0);
    }

    #[test]
    fn a_fresh_pin_lands_at_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        let cfg = pinned_cfg(
            secret_path.to_str().unwrap(),
            pin_fixture(0xAB),
            crate::enrollment::PinSource::Blob,
        );
        persist_pin_if_new(&cfg, false);

        let written = std::fs::read_to_string(cfg.pin_path()).unwrap();
        assert_eq!(written.trim(), pin_fixture(0xAB).to_colon_hex());
        let mode = std::fs::metadata(cfg.pin_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "mode was {:o}", mode & 0o777);
    }

    /// A reconnect must never re-learn a pin: a file already there is the operator's.
    #[test]
    fn an_existing_pin_file_is_not_overwritten_by_a_blob_or_persisted_pin() {
        for source in [
            crate::enrollment::PinSource::Blob,
            crate::enrollment::PinSource::Persisted,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let secret_path = dir.path().join("node-secret");
            let cfg = pinned_cfg(secret_path.to_str().unwrap(), pin_fixture(0xAB), source);
            std::fs::write(cfg.pin_path(), "not-a-fingerprint\n").unwrap();

            persist_pin_if_new(&cfg, false);
            assert_eq!(
                std::fs::read_to_string(cfg.pin_path()).unwrap(),
                "not-a-fingerprint\n",
                "{source:?}"
            );
        }
    }

    /// CONTROL_PLANE_FINGERPRINT is the rotation vehicle, and the new pin has just
    /// verified a real handshake — the one case overwriting is right.
    #[test]
    fn an_operator_driven_rotation_refreshes_the_pin_file() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        let cfg = pinned_cfg(
            secret_path.to_str().unwrap(),
            pin_fixture(0xCD),
            crate::enrollment::PinSource::Env,
        );
        std::fs::write(cfg.pin_path(), format!("{}\n", pin_fixture(0xAB))).unwrap();

        persist_pin_if_new(&cfg, false);
        assert_eq!(
            std::fs::read_to_string(cfg.pin_path()).unwrap().trim(),
            pin_fixture(0xCD).to_colon_hex()
        );
        // No temp file survives the rename.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .filter(|n| n.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// A file whose content only differs in case/prefix is the same pin — an equality
    /// check on bytes would rewrite it on every connect.
    #[test]
    fn a_pin_file_in_another_spelling_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        let cfg = pinned_cfg(
            secret_path.to_str().unwrap(),
            pin_fixture(0xAB),
            crate::enrollment::PinSource::Env,
        );
        let lowercase = format!(
            "sha256:{}\n",
            pin_fixture(0xAB).to_colon_hex().to_lowercase()
        );
        std::fs::write(cfg.pin_path(), &lowercase).unwrap();

        persist_pin_if_new(&cfg, false);
        assert_eq!(std::fs::read_to_string(cfg.pin_path()).unwrap(), lowercase);
    }

    /// A symlink planted at the pin path must not become a write primitive: neither the
    /// create nor the rotation path may create the symlink's target.
    #[test]
    fn a_dangling_symlink_at_the_pin_path_is_never_followed() {
        for source in [
            crate::enrollment::PinSource::Blob,
            crate::enrollment::PinSource::Env,
        ] {
            // Both write paths, including the #199 enrollment refresh.
            for enrolled in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let secret_path = dir.path().join("node-secret");
                let cfg = pinned_cfg(secret_path.to_str().unwrap(), pin_fixture(0xAB), source);
                let target = dir.path().join("victim");
                std::os::unix::fs::symlink(&target, cfg.pin_path()).unwrap();

                persist_pin_if_new(&cfg, enrolled);
                assert!(
                    !target.exists(),
                    "{source:?} enrolled={enrolled} wrote through the symlink to {target:?}"
                );
            }
        }
    }

    /// #199: the re-enrollment fallback mints a new identity on a control plane that is
    /// not the one whose certificate is pinned in the file beside the old node secret.
    /// The pin that just verified THIS handshake is the one that must survive.
    #[test]
    fn enrolling_again_refreshes_a_pin_left_by_a_previous_control_plane() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        let cfg = pinned_cfg(
            secret_path.to_str().unwrap(),
            pin_fixture(0xCD),
            crate::enrollment::PinSource::Blob,
        );
        std::fs::write(cfg.pin_path(), format!("{}\n", pin_fixture(0xAB))).unwrap();

        persist_pin_if_new(&cfg, true);
        assert_eq!(
            std::fs::read_to_string(cfg.pin_path()).unwrap().trim(),
            pin_fixture(0xCD).to_colon_hex()
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .filter(|n| n.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// Fixture manifest for `nvidia_volume::Status::Provisioned` — field values
    /// are irrelevant to the classification, only the variant is.
    fn nvvol_manifest() -> crate::nvidia_volume::Manifest {
        crate::nvidia_volume::Manifest {
            driver_version: "610.57.04".to_string(),
            sha256: "test".to_string(),
            url: crate::nvidia_volume::run_url("610.57.04"),
            provisioned_at_unix: 1,
            agent_version: "test".to_string(),
            lib64_count: 1,
            lib32_count: 1,
            layout_version: 1,
        }
    }

    /// NVIDIA first boot: no volume adopted, provisioning not started or mid-flight.
    #[test]
    fn degraded_plan_is_pending_on_nvidia_when_no_volume_adopted_and_not_yet_failed() {
        use crate::nvidia_volume::Status;

        for fallback in [false, true] {
            assert_eq!(
                classify_vulkan_plan_degradation(true, fallback, false, &Status::Idle),
                VulkanPlanDegradation::PendingDriverVolume
            );
            assert_eq!(
                classify_vulkan_plan_degradation(
                    true,
                    fallback,
                    false,
                    &Status::Provisioning {
                        phase: "downloading".to_string(),
                        percent: Some(42),
                    },
                ),
                VulkanPlanDegradation::PendingDriverVolume
            );
        }
    }

    /// NVIDIA, provisioning gave up (no restart is coming) or a volume is adopted but a
    /// vulkan element is still missing: an image defect, whatever the recorded status.
    #[test]
    fn degraded_plan_on_nvidia_is_an_image_defect_once_failed_or_adopted() {
        use crate::nvidia_volume::Status;

        assert_eq!(
            classify_vulkan_plan_degradation(
                true,
                false,
                false,
                &Status::Failed("network unreachable".to_string())
            ),
            VulkanPlanDegradation::ImageDefect
        );
        assert_eq!(
            classify_vulkan_plan_degradation(
                true,
                false,
                true,
                &Status::Provisioned(nvvol_manifest())
            ),
            VulkanPlanDegradation::ImageDefect
        );
        assert_eq!(
            classify_vulkan_plan_degradation(true, false, true, &Status::Idle),
            VulkanPlanDegradation::ImageDefect
        );
    }

    /// #308: no NVIDIA GPU means no driver volume to wait for, whatever its status. A
    /// codec served by the vendor encoder is the case that may be an image problem.
    #[test]
    fn degraded_plan_without_nvidia_gpu_is_never_blamed_on_the_driver_volume() {
        use crate::nvidia_volume::Status;

        for status in [
            Status::Idle,
            Status::Failed("network unreachable".to_string()),
        ] {
            assert_eq!(
                classify_vulkan_plan_degradation(false, false, false, &status),
                VulkanPlanDegradation::NoVulkanEncoder
            );
            assert_eq!(
                classify_vulkan_plan_degradation(false, true, false, &status),
                VulkanPlanDegradation::VendorFallback
            );
        }
    }

    /// #531: the defect was a poll that never yielded, so the assertion is on progress.
    /// Replace `offload_probe(f)` with `async { f() }` and `ticks` is 0; with the
    /// offload it is ~15.
    #[tokio::test]
    async fn offload_probe_lets_the_calling_future_keep_making_progress() {
        const PROBE: Duration = Duration::from_millis(300);
        const TICK: Duration = Duration::from_millis(20);

        let probe = offload_probe(|| {
            // A genuinely blocking, non-async wait, standing in for the real probes'
            // subprocess forks and sysfs reads.
            std::thread::sleep(PROBE);
            "capacity"
        });
        tokio::pin!(probe);

        let mut ticks = 0u32;
        let answer = loop {
            tokio::select! {
                v = &mut probe => break v,
                _ = tokio::time::sleep(TICK) => ticks += 1,
            }
        };

        assert_eq!(
            answer, "capacity",
            "the probe's result must still be awaited"
        );
        // 15 in the ideal case; assert clear of both 0 (the defect) and scheduler noise.
        assert!(
            ticks >= 5,
            "the sibling select! arm fired only {ticks} times while the probe ran — \
             the probe is still blocking the calling future's poll"
        );
    }

    /// Every probe entry point stays `Send + 'static`-callable: a non-`Send` capture
    /// would break the offload, and this fails at compile time.
    #[test]
    fn probe_entry_points_are_offloadable() {
        fn assert_offloadable<T: Send + 'static, F: FnOnce() -> T + Send + 'static>(_f: F) {}

        assert_offloadable(detect_capacity_blocking);
        assert_offloadable(capacity::detect);
        assert_offloadable(crate::capacity::prewarm_nvidia_smi_rows);

        let settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        assert_offloadable(move || probe_host_codecs(&settings, false));

        let lib32 = String::new();
        assert_offloadable(move || {
            crate::readiness::probe(
                &crate::readiness::ProbeEnv::live(false, &lib32)
                    .with_gpu_present(false)
                    .with_codec_probe(None),
            )
        });
    }

    /// A panic inside an offloaded probe must reach the caller as a panic:
    /// `spawn_blocking` otherwise turns it into an easily-swallowed `JoinError`.
    #[tokio::test]
    #[should_panic(expected = "probe exploded")]
    async fn offload_probe_repropagates_a_panic() {
        let _: () = offload_probe(|| panic!("probe exploded")).await;
    }

    fn refresh_check(id: &str) -> crate::messages::ReadinessCheck {
        crate::messages::ReadinessCheck {
            id: id.into(),
            status: crate::readiness::PASS.into(),
            summary: String::new(),
            remediation: String::new(),
            observed_at: None,
            source: None,
            blocks: None,
        }
    }

    #[tokio::test]
    async fn a_readiness_refresh_inside_its_deadline_reports_its_checks() {
        let (tx, mut rx) = mpsc::channel(1);
        run_readiness_refresh(|| vec![refresh_check("uinput")], Duration::from_secs(5), tx).await;

        assert_eq!(
            rx.recv().await,
            Some(ReadinessRefresh::Done(Ok(vec![refresh_check("uinput")])))
        );
        assert_eq!(rx.recv().await, None);
    }

    #[tokio::test]
    async fn a_readiness_refresh_that_panics_is_a_refresh_error() {
        let (tx, mut rx) = mpsc::channel(1);
        run_readiness_refresh(|| panic!("probe exploded"), Duration::from_secs(5), tx).await;

        assert!(matches!(
            rx.recv().await,
            Some(ReadinessRefresh::Done(Err(_)))
        ));
        assert_eq!(rx.recv().await, None);
    }

    /// Overdue first, so the report gains its warning while the probe is still hung;
    /// then exactly one `Done` when it ends, which is what frees the next refresh.
    #[tokio::test]
    async fn a_readiness_refresh_past_its_deadline_is_overdue_then_done() {
        let (tx, mut rx) = mpsc::channel(1);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let task = tokio::spawn(run_readiness_refresh(
            move || {
                let _ = held.recv();
                vec![refresh_check("uinput")]
            },
            Duration::from_millis(20),
            tx,
        ));

        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await;
        assert_eq!(first, Ok(Some(ReadinessRefresh::Overdue)));
        // Nothing more while the probe is still running.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err(),
            "the refresh must stay in flight until its probe ends"
        );

        release.send(()).unwrap();
        assert_eq!(
            rx.recv().await,
            Some(ReadinessRefresh::Done(Ok(vec![refresh_check("uinput")])))
        );
        task.await.unwrap();
        assert_eq!(rx.recv().await, None);
    }

    #[test]
    fn enrollment_reachable_errs_with_no_secret_and_no_token() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        let cfg = test_cfg(secret_path.to_str().unwrap(), None);
        let err = enrollment_reachable(&cfg).expect_err("should be unreachable");
        assert!(err.contains("ENROLLMENT_TOKEN"), "err: {err}");
        assert!(err.contains(secret_path.to_str().unwrap()), "err: {err}");
    }

    #[test]
    fn enrollment_reachable_errs_on_whitespace_only_token() {
        // `Config::from_env` already folds this to None, but this function re-checks
        // rather than trusting that invariant.
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        let cfg = test_cfg(secret_path.to_str().unwrap(), Some("   "));
        assert!(enrollment_reachable(&cfg).is_err());
    }

    #[test]
    fn enrollment_reachable_ok_with_token_and_no_secret() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        let cfg = test_cfg(secret_path.to_str().unwrap(), Some("tok-123"));
        assert!(enrollment_reachable(&cfg).is_ok());
    }

    #[test]
    fn enrollment_reachable_ok_with_persisted_secret_and_no_token() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        std::fs::write(&secret_path, "persisted-secret\n").unwrap();
        let cfg = test_cfg(secret_path.to_str().unwrap(), None);
        assert!(enrollment_reachable(&cfg).is_ok());
    }

    #[test]
    fn enrollment_reachable_errs_on_empty_persisted_secret_file() {
        // A zero-byte secret file (a truncated write) must not count as reachable.
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        std::fs::write(&secret_path, "   \n").unwrap();
        let cfg = test_cfg(secret_path.to_str().unwrap(), None);
        assert!(enrollment_reachable(&cfg).is_err());
    }

    // ── #199: a saved node secret this control plane never minted ───────────
    //
    // The reported failure: a machine enrolled to control plane A is re-enrolled
    // against control plane B, the agent data volume survives, and `choose_auth`
    // keeps presenting A's node secret. B answers `host_not_found` forever and the
    // enrollment token the operator just pasted is never tried.

    #[test]
    fn stale_identity_re_enrolls_when_a_token_is_configured() {
        assert_eq!(
            stale_identity("host_not_found", true, true),
            Some(StaleIdentity::ReEnroll)
        );
    }

    #[test]
    fn stale_identity_is_unresolvable_without_a_token() {
        assert_eq!(
            stale_identity("host_not_found", true, false),
            Some(StaleIdentity::Unresolvable)
        );
    }

    #[test]
    fn stale_identity_ignores_a_reject_of_an_enrollment_register() {
        // The fallback already ran (or this was a first enrollment): re-sending the
        // same token is a loop, not a recovery.
        assert_eq!(stale_identity("host_not_found", false, true), None);
    }

    #[test]
    fn stale_identity_ignores_every_other_code() {
        for code in ["auth_failed", "protocol_error", "internal_error", ""] {
            assert_eq!(stale_identity(code, true, true), None, "code {code}");
        }
    }

    #[test]
    fn stale_identity_message_names_the_secret_and_the_remedy() {
        let re_enroll = stale_identity_message("/var/lib/x/node-secret", StaleIdentity::ReEnroll);
        assert!(re_enroll.contains("/var/lib/x/node-secret"), "{re_enroll}");
        assert!(
            re_enroll.contains("enrollment token"),
            "the re-enroll line must say what it is about to do: {re_enroll}"
        );
        let stuck = stale_identity_message("/var/lib/x/node-secret", StaleIdentity::Unresolvable);
        assert!(stuck.contains("/var/lib/x/node-secret"), "{stuck}");
        assert!(
            stuck.contains("QUASAR_RESET_IDENTITY"),
            "the unrecoverable line must name the way to clear the identity: {stuck}"
        );
    }

    /// Neither line may promise an outcome that has not happened yet. The enrollment
    /// token is single-use and expiring: when it has been spent the fallback is refused
    /// too, and a reassuring line would then print beside every failure forever.
    #[test]
    fn the_re_enroll_line_does_not_promise_success() {
        let re_enroll = stale_identity_message("/var/lib/x/node-secret", StaleIdentity::ReEnroll);
        let lower = re_enroll.to_lowercase();
        assert!(
            !lower.contains("no operator action") && !lower.contains("nothing is needed"),
            "the line promises an outcome it cannot know: {re_enroll}"
        );
        assert!(
            lower.contains("expired") || lower.contains("already been used"),
            "the line must admit the token can be refused too: {re_enroll}"
        );
    }

    /// The agent cannot know its data volume's name — the compose project decides it
    /// (`QUASAR_PROJECT`), and an agent outside a container has none. Naming one would
    /// be a remedy that silently points at the wrong volume.
    #[test]
    fn no_stale_identity_line_asserts_a_volume_name() {
        for kind in [StaleIdentity::ReEnroll, StaleIdentity::Unresolvable] {
            let msg = stale_identity_message("/var/lib/x/node-secret", kind);
            assert!(
                !msg.contains("quasar-agent-data") && !msg.contains("docker volume rm"),
                "{kind:?} asserts a volume name the agent cannot know: {msg}"
            );
        }
    }

    /// The run loop arms the one-shot token fallback by downcasting the error out of
    /// `connect_and_run`. That only works if `anyhow` keeps the concrete type across the
    /// bail, which is easy to break by "simplifying" the bail into a formatted string.
    #[test]
    fn a_stale_secret_reject_survives_the_anyhow_boundary() {
        fn rejected() -> anyhow::Result<()> {
            anyhow::bail!(StaleNodeSecret(
                "the saved secret is unknown here".to_string()
            ));
        }
        let err = rejected().expect_err("should be an error");
        assert!(
            err.downcast_ref::<StaleNodeSecret>().is_some(),
            "the run loop cannot see the stale-secret reject: {err:#}"
        );
        assert!(format!("{err:#}").contains("the saved secret is unknown here"));
    }

    // ── #199 follow-up: the 429 that follows the refused registers ──────────
    //
    // Ten refused registers with no minute's gap between them trip the control
    // plane's enrollment-failure limiter (its window slides off the LAST
    // refusal, so a backoff that never idles a full minute trips it however long
    // it takes), and the WebSocket upgrade is then refused with 429 before any
    // register is sent. The same 429 also answers an address with more than ten
    // handshakes in flight, where there are no refusals above it at all. The
    // operator's complaint was that this reads as a second, unrelated fault. It
    // is not accounting that is wrong — an uncounted `host_not_found` would turn
    // `/agent/ws` into a rate-unbounded node-name oracle — it is the presentation.

    #[test]
    fn a_rate_limited_upgrade_is_explained_as_a_consequence() {
        let line = describe_upgrade_refusal(429).expect("429 must be explained");
        let lower = line.to_lowercase();
        assert!(
            lower.contains("rate-limit"),
            "the line must name what the control plane is doing: {line}"
        );
        assert!(
            lower.contains("consequence"),
            "the line must say this is downstream of the refusals, not a new fault: {line}"
        );
        assert!(
            lower.contains("minute"),
            "the line must say when it lifts: {line}"
        );
        assert!(
            lower.contains("unresolvable"),
            "the line must point at the reject above as the thing to act on: {line}"
        );
        // The limiter's window slides off the LAST refusal, so "ten inside a
        // minute" is false — and false in the direction that sends an operator
        // hunting for another client, which is the misreading this line exists
        // to stop. An agent on a 30 s backoff trips it in about three minutes.
        assert!(
            lower.contains("no minute's gap"),
            "the line must state the limiter's real rule, not 'ten inside a minute': {line}"
        );
        // A 429 is not proof of refused registers: the in-flight cap answers the
        // same status for a fleet behind one NAT reconnecting together.
        assert!(
            lower.contains("in flight"),
            "the line must name the other thing that answers 429: {line}"
        );
    }

    #[test]
    fn an_unexplained_upgrade_status_gets_no_line() {
        for status in [503, 502, 500, 401, 404, 200] {
            assert_eq!(
                describe_upgrade_refusal(status),
                None,
                "status {status} has no explanation to offer"
            );
        }
    }

    /// The run loop reads the status back off the error to choose its token, so the
    /// refusal has to survive the `anyhow` boundary the same way `StaleNodeSecret` does.
    #[test]
    fn a_rate_limited_upgrade_survives_the_anyhow_boundary() {
        let err = upgrade_error(tungstenite::Error::Http(Box::new(
            http_response_with_status(429),
        )));
        let refusal = err
            .downcast_ref::<UpgradeRefused>()
            .expect("the run loop cannot see the refusal");
        assert_eq!(refusal.status, 429);
        assert!(
            format!("{err:#}").contains("429"),
            "the logged line must still name the status: {err:#}"
        );
    }

    /// An upgrade refused with a status the agent has nothing to say about stays an
    /// ordinary connection failure — generic token, ordinary counting.
    #[test]
    fn an_unexplained_upgrade_refusal_stays_an_ordinary_failure() {
        let err = upgrade_error(tungstenite::Error::Http(Box::new(
            http_response_with_status(503),
        )));
        assert!(
            err.downcast_ref::<UpgradeRefused>().is_none(),
            "503 must not be dressed up as an explained refusal: {err:#}"
        );
    }

    /// The 429 is not a register: it must not arm the #199 one-shot token fallback,
    /// or every rate-limited reconnect would spend a single-use enrollment string.
    #[test]
    fn a_rate_limited_upgrade_does_not_arm_the_enrollment_fallback() {
        let mut fallback = EnrollmentFallback::default();
        fallback.observe(&upgrade_error(tungstenite::Error::Http(Box::new(
            http_response_with_status(429),
        ))));
        assert!(
            !fallback.take_for_attempt(),
            "a refused upgrade carried no credential, so it cannot tell the agent to \
             switch credentials"
        );
    }

    /// Counting a rate-limited upgrade as one more registration failure would overwrite
    /// `/health`'s `reason` with the 429 and bury the reject that caused it. Suppressed
    /// only once the verdict is already out: a cold agent that sees nothing BUT 429s
    /// (its own counter reset by a restart, or another agent behind the same address
    /// spent the budget) must still reach unhealthy rather than report `ok` forever.
    #[test]
    fn a_rate_limited_upgrade_stops_counting_once_the_agent_is_already_unhealthy() {
        assert!(!counts_as_registration_failure(true, true));
        assert!(counts_as_registration_failure(true, false));
        assert!(counts_as_registration_failure(false, true));
        assert!(counts_as_registration_failure(false, false));
    }

    fn http_response_with_status(status: u16) -> tungstenite::http::Response<Option<Vec<u8>>> {
        tungstenite::http::Response::builder()
            .status(status)
            .body(None)
            .expect("build response")
    }

    // ── the reconnect loop's one-shot alternation (#199) ────────────────────
    //
    // `EnrollmentFallback` is the loop semantics the commit message, the CHANGELOG and
    // docs/configuration.md all describe: one token attempt per reject, never a latch.
    // These drive the same `register_reject_error` the live path calls.

    /// The reported scenario, end to end without a socket: the saved secret goes out,
    /// the control plane refuses it, the NEXT attempt carries the token.
    #[test]
    fn a_stale_secret_reject_makes_the_next_attempt_present_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        std::fs::write(&secret_path, "secret-from-the-other-control-plane\n").unwrap();
        let cfg = test_cfg(secret_path.to_str().unwrap(), Some("tok-123"));
        let mut fallback = EnrollmentFallback::default();

        let first = choose_auth(&cfg, fallback.take_for_attempt()).unwrap();
        assert!(
            matches!(first, Auth::Reconnect { .. }),
            "the saved secret goes first: {first:?}"
        );

        let err = register_reject_error(
            &cfg,
            "host_not_found",
            "node not enrolled",
            matches!(first, Auth::Reconnect { .. }),
        );
        fallback.observe(&err);

        let second = choose_auth(&cfg, fallback.take_for_attempt()).unwrap();
        assert!(
            matches!(second, Auth::Enrollment { .. }),
            "the reject did not arm the token fallback: {second:?}"
        );
    }

    /// The arming is CONSUMED, not latched. A spent single-use token is refused too, and
    /// a latch would leave a host that a returning control plane could still have
    /// re-admitted on its saved secret with nothing else to offer.
    #[test]
    fn the_token_fallback_is_consumed_by_one_attempt_and_does_not_latch() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        std::fs::write(&secret_path, "saved-secret\n").unwrap();
        let cfg = test_cfg(secret_path.to_str().unwrap(), Some("tok-123"));
        let mut fallback = EnrollmentFallback::default();

        fallback.observe(&register_reject_error(&cfg, "host_not_found", "", true));
        assert!(fallback.take_for_attempt(), "the reject should arm it");
        // The token attempt is refused in its turn — the control plane says nothing
        // about a saved secret, because none was presented.
        fallback.observe(&register_reject_error(
            &cfg,
            "auth_failed",
            "authentication failed",
            false,
        ));
        assert!(
            !fallback.take_for_attempt(),
            "the token preference latched; the saved secret would never be offered again"
        );
        assert!(
            matches!(choose_auth(&cfg, false).unwrap(), Auth::Reconnect { .. }),
            "the attempt after a spent token must go back to the saved secret"
        );
    }

    /// Two takes on one arming: the second is already false even with no failure in
    /// between. Pins `take_for_attempt` against being rewritten as a plain read.
    #[test]
    fn one_arming_survives_exactly_one_attempt() {
        let mut fallback = EnrollmentFallback::default();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_cfg(
            dir.path().join("node-secret").to_str().unwrap(),
            Some("tok-123"),
        );
        fallback.observe(&register_reject_error(&cfg, "host_not_found", "", true));
        assert!(fallback.take_for_attempt());
        assert!(
            !fallback.take_for_attempt(),
            "the arming outlived its attempt"
        );
    }

    /// Only the stale-secret reject arms it. Everything else the loop meets — a dropped
    /// socket, a bad token, a pin mismatch, and a `host_not_found` answering a register
    /// that already carried the token — must leave the preference alone.
    #[test]
    fn nothing_but_a_stale_secret_reject_arms_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        let cfg = test_cfg(secret_path.to_str().unwrap(), Some("tok-123"));

        let cases: Vec<anyhow::Error> = vec![
            anyhow::anyhow!("connection reset without closing handshake"),
            register_reject_error(&cfg, "auth_failed", "authentication failed", true),
            register_reject_error(&cfg, "protocol_error", "expected register", true),
            // The fallback already ran: re-sending the token is a loop, not a recovery.
            register_reject_error(&cfg, "host_not_found", "node not enrolled", false),
        ];
        for err in cases {
            let mut fallback = EnrollmentFallback::default();
            fallback.observe(&err);
            assert!(
                !fallback.take_for_attempt(),
                "armed the token fallback on: {err:#}"
            );
        }
    }

    /// With no token configured there is nothing to fall back to, so the reject must not
    /// arm anything — the agent reports the stale identity instead.
    #[test]
    fn a_stale_secret_reject_arms_nothing_without_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        std::fs::write(&secret_path, "saved-secret\n").unwrap();
        let cfg = test_cfg(secret_path.to_str().unwrap(), None);
        let mut fallback = EnrollmentFallback::default();

        let err = register_reject_error(&cfg, "host_not_found", "node not enrolled", true);
        fallback.observe(&err);
        assert!(!fallback.take_for_attempt());
        assert!(
            format!("{err:#}").contains(secret_path.to_str().unwrap()),
            "the unresolvable reject must name the saved secret: {err:#}"
        );
    }

    #[test]
    fn choose_auth_prefers_the_saved_secret() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        std::fs::write(&secret_path, "saved-secret\n").unwrap();
        let cfg = test_cfg(secret_path.to_str().unwrap(), Some("tok-123"));
        match choose_auth(&cfg, false).unwrap() {
            Auth::Reconnect { node_secret } => assert_eq!(node_secret, "saved-secret"),
            other => panic!("want Reconnect, got {other:?}"),
        }
    }

    #[test]
    fn choose_auth_forced_presents_the_token_over_the_saved_secret() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        std::fs::write(&secret_path, "stale-secret\n").unwrap();
        let cfg = test_cfg(secret_path.to_str().unwrap(), Some("tok-123"));
        match choose_auth(&cfg, true).unwrap() {
            Auth::Enrollment { enrollment_token } => assert_eq!(enrollment_token, "tok-123"),
            other => panic!("want Enrollment, got {other:?}"),
        }
    }

    #[test]
    fn choose_auth_forced_without_a_token_still_uses_the_saved_secret() {
        // The force flag is a preference, never a way to make a registerable agent
        // unregisterable: with no token there is nothing to prefer.
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        std::fs::write(&secret_path, "saved-secret\n").unwrap();
        let cfg = test_cfg(secret_path.to_str().unwrap(), None);
        match choose_auth(&cfg, true).unwrap() {
            Auth::Reconnect { node_secret } => assert_eq!(node_secret, "saved-secret"),
            other => panic!("want Reconnect, got {other:?}"),
        }
    }

    #[test]
    fn choose_auth_falls_back_to_the_token_with_no_saved_secret() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        let cfg = test_cfg(secret_path.to_str().unwrap(), Some("tok-123"));
        match choose_auth(&cfg, false).unwrap() {
            Auth::Enrollment { enrollment_token } => assert_eq!(enrollment_token, "tok-123"),
            other => panic!("want Enrollment, got {other:?}"),
        }
    }

    #[test]
    fn choose_auth_errs_with_neither_credential() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("node-secret");
        let cfg = test_cfg(secret_path.to_str().unwrap(), None);
        assert!(choose_auth(&cfg, false).is_err());
    }

    fn gpu(index: i32, vendor: &str, render_node: Option<&str>) -> crate::messages::GpuCapacity {
        crate::messages::GpuCapacity {
            index,
            vendor: vendor.to_string(),
            model: "fixture".to_string(),
            vram_mb_total: 8192,
            encode_slots_total: 2,
            render_node: render_node.map(str::to_string),
            device_path: render_node.map(crate::session::settings::canonicalize_render_node),
            driver_identity: None,
            codecs: None,
            vulkan_encode_excluded: false,
        }
    }

    fn assignment_config(encoder: EncoderChoice, render_node: &str) -> SessionConfig {
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.encoder = encoder;
        settings.render_node = render_node.to_string();
        SessionConfig::for_assignment_with(
            &settings,
            StreamParams {
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 10_000,
                h264_profile: "constrained-baseline".to_string(),
                codec: crate::session::Codec::H264,
                abr_floor_kbps: 0,
                mic: false,
            },
            None,
        )
    }

    fn manager_with(gpus: Vec<crate::messages::GpuCapacity>) -> SessionManager {
        SessionManager::new(
            Arc::new(Mutex::new(HashSet::new())),
            HealthState::new(),
            gpus,
            Vec::new(),
            String::new(),
            test_image_mgr(),
            test_release_mgr(),
        )
    }

    fn diagnostic_sender() -> DiagnosticEventTx {
        let (tx, _rx) = mpsc::channel(1);
        DiagnosticEventTx::new(tx, Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)))
    }

    // ---- #191: register preparation runs before the dial ----

    #[test]
    fn register_prep_budget_names_a_slow_runtime() {
        assert!(!register_prep_over_budget(Duration::from_millis(800)));
        assert!(register_prep_over_budget(Duration::from_secs(11)));
        // The field case: one 30 s inspect timeout.
        assert!(register_prep_over_budget(Duration::from_secs(30)));
    }

    /// #627: a recovery actor that never answers must not hold the connection's only
    /// reader. `register` has to beat agentws `registerReadTimeout`, and the ack of an
    /// assign sent right after `capacity` (the console auto-start) has to beat the control
    /// plane's 10 s `assignAckTimeout`, the same 10 s the actor's status read may take.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_recovery_actor_delays_neither_register_nor_an_ack() {
        // `connect_and_run` records the install facts it discovers.
        let _facts = crate::buildinfo::INSTALL_FACTS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        // Never accepts: a status request connects through the backlog, then waits.
        let actor = dir.path().join("actor.sock");
        let _actor = std::os::unix::net::UnixListener::bind(&actor).unwrap();
        let release_mgr = ReleaseManager::owned(&actor);

        let cp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let secret = dir.path().join("secret");
        let cfg = Config {
            control_plane_url: format!("ws://{}", cp.local_addr().unwrap()),
            ..test_cfg(secret.to_str().unwrap(), Some("enrollment-token"))
        };
        let (timings_tx, timings_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            fn next_text(ws: &mut tungstenite::WebSocket<std::net::TcpStream>) -> String {
                loop {
                    if let Message::Text(t) = ws.read().expect("the agent stays connected") {
                        return t.to_string();
                    }
                }
            }
            let (stream, _) = cp.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let opened = Instant::now();
            let register = next_text(&mut ws);
            let register_after = opened.elapsed();
            assert!(register.contains(r#""type":"register""#), "{register}");
            ws.send(Message::Text(
                r#"{"type":"registered","host_id":"h1","node_secret":null,"heartbeat_interval_ms":5000}"#
                    .into(),
            ))
            .unwrap();
            while !next_text(&mut ws).contains(r#""type":"capacity""#) {}
            ws.send(Message::Text(
                serde_json::json!({
                    "type": "session_assign", "id": "assign-1", "session_id": "s1",
                    "gpu_index": 0,
                    "stream": {"width": 1920, "height": 1080, "fps": 60,
                        "bitrate_kbps": 15000, "h264_profile": "constrained-baseline"}
                })
                .to_string()
                .into(),
            ))
            .unwrap();
            let assigned = Instant::now();
            loop {
                let frame = next_text(&mut ws);
                if frame.contains(r#""type":"ack""#) && frame.contains(r#""id":"assign-1""#) {
                    break;
                }
            }
            let _ = timings_tx.send((register_after, assigned.elapsed()));
            // Dropping `ws` closes the socket, which ends the attempt.
        });

        let health = HealthState::new();
        let image_mgr = test_image_mgr();
        let mut sessions = HostSessions::new(
            LiveRefs::default(),
            health.clone(),
            String::new(),
            image_mgr.clone(),
            release_mgr.clone(),
        );
        let attempt = connect_and_run(
            &cfg,
            &health,
            "",
            "test",
            &image_mgr,
            &release_mgr,
            &mut sessions,
            false,
        );
        let _ = tokio::time::timeout(Duration::from_secs(90), attempt).await;
        let (register_after, ack_after) = timings_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the fake control plane saw register and the assign's ack");
        assert!(
            register_after < Duration::from_secs(1),
            "register reached the control plane {register_after:?} after the upgrade"
        );
        assert!(
            ack_after < Duration::from_secs(3),
            "the assign was acked {ack_after:?} after it was sent"
        );
    }

    /// #687: register preparation waits for a recovery actor that never answers (a paused
    /// one) only `ACTOR_REGISTER_BUDGET`, in all: the install probe and the console read
    /// both ask it, and each used to wait its own 8 s and 10 s before the dial. The fake
    /// control plane follows agentws's order: `register`, `registered`, then the agent's
    /// `capacity`, after which it assigns a session.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dark_recovery_actor_does_not_hold_the_dial() {
        let _facts = crate::buildinfo::INSTALL_FACTS_TEST_LOCK.lock().await;
        crate::buildinfo::forget_observed();
        let dir = tempfile::tempdir().unwrap();
        let actor = dir.path().join("actor.sock");
        let _actor = std::os::unix::net::UnixListener::bind(&actor).unwrap();
        let release_mgr = ReleaseManager::owned(&actor);

        let cp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let secret = dir.path().join("secret");
        let cfg = Config {
            control_plane_url: format!("ws://{}", cp.local_addr().unwrap()),
            ..test_cfg(secret.to_str().unwrap(), Some("enrollment-token"))
        };
        let started = Instant::now();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            fn next_text(ws: &mut tungstenite::WebSocket<std::net::TcpStream>) -> String {
                loop {
                    if let Message::Text(t) = ws.read().expect("the agent stays connected") {
                        return t.to_string();
                    }
                }
            }
            let (stream, _) = cp.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let register = next_text(&mut ws);
            let registered_after = started.elapsed();
            ws.send(Message::Text(
                r#"{"type":"registered","host_id":"h1","node_secret":null,"heartbeat_interval_ms":5000}"#
                    .into(),
            ))
            .unwrap();
            while !next_text(&mut ws).contains(r#""type":"capacity""#) {}
            ws.send(Message::Text(
                serde_json::json!({
                    "type": "session_assign", "id": "assign-1", "session_id": "s1",
                    "gpu_index": 0,
                    "stream": {"width": 1920, "height": 1080, "fps": 60,
                        "bitrate_kbps": 15000, "h264_profile": "constrained-baseline"}
                })
                .to_string()
                .into(),
            ))
            .unwrap();
            loop {
                let frame = next_text(&mut ws);
                if frame.contains(r#""type":"ack""#) && frame.contains(r#""id":"assign-1""#) {
                    break;
                }
            }
            let _ = seen_tx.send((register, registered_after));
        });

        let health = HealthState::new();
        let image_mgr = test_image_mgr();
        let mut sessions = HostSessions::new(
            LiveRefs::default(),
            health.clone(),
            String::new(),
            image_mgr.clone(),
            release_mgr.clone(),
        );
        sessions.mgr.console_access =
            crate::release::console::ConsoleAccessManager::owned_for_test(&actor, false);
        let attempt = connect_and_run(
            &cfg,
            &health,
            "",
            "test",
            &image_mgr,
            &release_mgr,
            &mut sessions,
            false,
        );
        let _ = tokio::time::timeout(Duration::from_secs(60), attempt).await;
        let (register, after) = seen_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the fake control plane saw register and the assign's ack");
        assert!(
            after < Duration::from_secs(8),
            "register reached the control plane {after:?} after the attempt began"
        );
        assert!(register.contains(r#""install_mode":"owned""#), "{register}");
        assert!(
            register.contains(r#""updater_present":false"#),
            "{register}"
        );
    }

    /// #192: an attempt that dies at the dial leaves its register preparation for the next
    /// one (an `owned` install is the marker: no probe in this test can report it), a
    /// stale one is re-run, and getting past the dial drops it, so the reconnect after a
    /// registration re-verifies the images.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_dial_leaves_the_register_prep_for_the_next_attempt() {
        let _facts = crate::buildinfo::INSTALL_FACTS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        let marked = |at: Instant| RegisterPrep {
            at,
            install: crate::buildinfo::InstallFacts {
                install_mode: Some(crate::buildinfo::InstallMode::Owned),
                ..Default::default()
            },
            actor_dark: false,
        };
        let health = HealthState::new();
        let image_mgr = test_image_mgr();
        let release_mgr = test_release_mgr();
        let mut sessions = HostSessions::new(
            LiveRefs::default(),
            health.clone(),
            String::new(),
            image_mgr.clone(),
            release_mgr.clone(),
        );
        let cp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let live_url = format!("ws://{}", cp.local_addr().unwrap());
        let dead_url = {
            let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("ws://{}", gone.local_addr().unwrap())
        };
        // Reads each connection's `register`, then hangs up.
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok((stream, _)) = cp.accept() {
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                while let Ok(m) = ws.read() {
                    if let Message::Text(t) = m {
                        let _ = seen_tx.send(t.to_string());
                        break;
                    }
                }
            }
        });
        async fn attempt(
            url: &str,
            secret: &std::path::Path,
            sessions: &mut HostSessions,
            image_mgr: &Arc<ImageManager>,
            release_mgr: &Arc<ReleaseManager>,
            health: &Arc<HealthState>,
        ) {
            let cfg = Config {
                control_plane_url: url.to_string(),
                ..test_cfg(secret.to_str().unwrap(), Some("enrollment-token"))
            };
            let _ = tokio::time::timeout(
                Duration::from_secs(60),
                connect_and_run(
                    &cfg,
                    health,
                    "",
                    "test",
                    image_mgr,
                    release_mgr,
                    sessions,
                    false,
                ),
            )
            .await;
        }

        // 1. Fresh prep, dial refused: kept, and not re-stamped.
        let seeded = Instant::now();
        sessions.register_prep = Some(marked(seeded));
        attempt(
            &dead_url,
            &secret,
            &mut sessions,
            &image_mgr,
            &release_mgr,
            &health,
        )
        .await;
        assert_eq!(sessions.register_prep.as_ref().map(|p| p.at), Some(seeded));

        // 2. Dial succeeds: the attempt registers with the kept facts, then drops them.
        attempt(
            &live_url,
            &secret,
            &mut sessions,
            &image_mgr,
            &release_mgr,
            &health,
        )
        .await;
        let register = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(register.contains(r#""install_mode":"owned""#), "{register}");
        assert!(sessions.register_prep.is_none());

        // 3. A prep past the TTL is not reused.
        let stale = Instant::now() - REGISTER_PREP_TTL - Duration::from_secs(1);
        sessions.register_prep = Some(marked(stale));
        attempt(
            &live_url,
            &secret,
            &mut sessions,
            &image_mgr,
            &release_mgr,
            &health,
        )
        .await;
        let register = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            !register.contains(r#""install_mode":"owned""#),
            "{register}"
        );
    }

    /// #1558: the preparation's timestamp is taken when it FINISHES. A preparation
    /// slower than REGISTER_PREP_TTL (here, a dark recovery actor costing it the whole
    /// register budget) must not arrive already stale: the next attempt can still reuse
    /// it. The assertion fails if the stamp is taken at the preparation's start.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_register_prep_is_stamped_when_it_finishes() {
        let _facts = crate::buildinfo::INSTALL_FACTS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        let socket = dir.path().join("dark.sock");
        // A paused actor accepts the connection and never answers: discovery gives up
        // at ACTOR_REGISTER_BUDGET, which is a slow preparation.
        let _dark = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let health = HealthState::new();
        let image_mgr = test_image_mgr();
        let release_mgr = crate::release::ReleaseManager::owned(socket.clone());
        let mut sessions = HostSessions::new(
            LiveRefs::default(),
            health.clone(),
            String::new(),
            image_mgr.clone(),
            release_mgr.clone(),
        );
        let dead_url = {
            let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("ws://{}", gone.local_addr().unwrap())
        };
        let cfg = Config {
            control_plane_url: dead_url.clone(),
            ..test_cfg(secret.to_str().unwrap(), Some("enrollment-token"))
        };
        let started = Instant::now();
        let _ = tokio::time::timeout(
            Duration::from_secs(60),
            connect_and_run(
                &cfg,
                &health,
                "",
                "test",
                &image_mgr,
                &release_mgr,
                &mut sessions,
                false,
            ),
        )
        .await;
        let prep = sessions
            .register_prep
            .as_ref()
            .expect("a failed dial keeps the preparation");
        let age = prep.at.duration_since(started);
        assert!(
            age > crate::buildinfo::ACTOR_REGISTER_BUDGET / 2,
            "the preparation's timestamp was taken before it ran: {age:?}"
        );
    }

    /// #192 (review of PR #1519): a reused register preparation sends the image
    /// manager's CURRENT records, not the list the failed dial cached. An image op
    /// that finishes while the agent is disconnected is otherwise registered with
    /// its old state, until the attach-time `flush_op_free_states` corrects it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reused_register_prep_sends_the_current_image_records() {
        let _facts = crate::buildinfo::INSTALL_FACTS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        let health = HealthState::new();
        let image_mgr = ImageManager::empty_for_test();
        image_mgr.set_ready_for_test("image-before-the-outage", "registry.invalid/before:1", "1");
        let release_mgr = test_release_mgr();
        let mut sessions = HostSessions::new(
            LiveRefs::default(),
            health.clone(),
            String::new(),
            image_mgr.clone(),
            release_mgr.clone(),
        );
        let cp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let live_url = format!("ws://{}", cp.local_addr().unwrap());
        let dead_url = {
            let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("ws://{}", gone.local_addr().unwrap())
        };
        // Reads each connection's `register`, then hangs up.
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok((stream, _)) = cp.accept() {
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                while let Ok(m) = ws.read() {
                    if let Message::Text(t) = m {
                        let _ = seen_tx.send(t.to_string());
                        break;
                    }
                }
            }
        });
        async fn attempt(
            url: &str,
            secret: &std::path::Path,
            sessions: &mut HostSessions,
            image_mgr: &Arc<ImageManager>,
            release_mgr: &Arc<ReleaseManager>,
            health: &Arc<HealthState>,
        ) {
            let cfg = Config {
                control_plane_url: url.to_string(),
                ..test_cfg(secret.to_str().unwrap(), Some("enrollment-token"))
            };
            let _ = tokio::time::timeout(
                Duration::from_secs(60),
                connect_and_run(
                    &cfg,
                    health,
                    "",
                    "test",
                    image_mgr,
                    release_mgr,
                    sessions,
                    false,
                ),
            )
            .await;
        }

        // 1. The attempt dies at the dial, so its preparation is kept for reuse.
        attempt(
            &dead_url,
            &secret,
            &mut sessions,
            &image_mgr,
            &release_mgr,
            &health,
        )
        .await;
        assert!(
            sessions.register_prep.is_some(),
            "no prep left by a failed dial"
        );
        let kept_at = sessions.register_prep.as_ref().unwrap().at;

        // 2. The next attempt REUSES it, not re-prepares: its timestamp still holds
        // the first attempt's, so a broken reuse cannot pass this test (#1533).
        attempt(
            &dead_url,
            &secret,
            &mut sessions,
            &image_mgr,
            &release_mgr,
            &health,
        )
        .await;
        assert_eq!(
            sessions.register_prep.as_ref().map(|p| p.at),
            Some(kept_at),
            "the second attempt did not reuse the register preparation"
        );

        // 3. An image operation finishes while the agent is disconnected (the
        // control plane it would report to is down); the next attempt reuses the
        // prep and must carry this record, not the list from step 1.
        image_mgr.set_ready_for_test(
            "image-finished-during-the-outage",
            "registry.invalid/during:1",
            "1",
        );
        attempt(
            &live_url,
            &secret,
            &mut sessions,
            &image_mgr,
            &release_mgr,
            &health,
        )
        .await;
        let register = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            register.contains(r#""image_id":"image-before-the-outage""#),
            "the reused register lost its pre-outage record: {register}"
        );
        assert!(
            register.contains(r#""image_id":"image-finished-during-the-outage""#),
            "the reused register sent a cached image list: {register}"
        );
    }

    /// #687: a console read that outlasts the register budget leaves the first `capacity`
    /// carrying `access` as `applying` (an absent one clears the control plane's stored
    /// state, agent-api.md, and a settled `on`/`off` lifts its placement hold on a
    /// replacement this process cannot see), and the late read then sends the actor's answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_console_read_is_published_before_the_dial_and_re_sent_when_it_lands() {
        use std::io::{Read, Write};
        let _facts = crate::buildinfo::INSTALL_FACTS_TEST_LOCK.lock().await;
        crate::buildinfo::forget_observed();
        crate::release::console::forget_published();
        let dir = tempfile::tempdir().unwrap();
        let actor = dir.path().join("actor.sock");
        let listener = std::os::unix::net::UnixListener::bind(&actor).unwrap();
        // /v1/status never answers; /v1/console answers 3 s after it is asked.
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).unwrap_or(0) == 1 {
                        head.push(byte[0]);
                    }
                    if String::from_utf8_lossy(&head).contains("/v1/status") {
                        std::thread::sleep(Duration::from_secs(60));
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(3));
                    let body = r#"{"enabled":false,"supported":true}"#;
                    let _ = write!(
                        conn,
                        "HTTP/1.1 200 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        let release_mgr = ReleaseManager::owned(&actor);

        let cp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let secret = dir.path().join("secret");
        let cfg = Config {
            control_plane_url: format!("ws://{}", cp.local_addr().unwrap()),
            ..test_cfg(secret.to_str().unwrap(), Some("enrollment-token"))
        };
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (stream, _) = cp.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut capacities = Vec::new();
            let mut registered = false;
            while !capacities
                .last()
                .is_some_and(|c: &String| c.contains(r#""access":{"state":"off""#))
            {
                let Ok(Message::Text(t)) = ws.read() else {
                    continue;
                };
                let t = t.to_string();
                if t.contains(r#""type":"register""#) && !registered {
                    registered = true;
                    ws.send(Message::Text(
                        r#"{"type":"registered","host_id":"h1","node_secret":null,"heartbeat_interval_ms":5000}"#
                            .into(),
                    ))
                    .unwrap();
                } else if t.contains(r#""type":"capacity""#) {
                    capacities.push(t);
                }
            }
            let _ = seen_tx.send(capacities);
        });

        let health = HealthState::new();
        let image_mgr = test_image_mgr();
        let mut sessions = HostSessions::new(
            LiveRefs::default(),
            health.clone(),
            String::new(),
            image_mgr.clone(),
            release_mgr.clone(),
        );
        sessions.mgr.console_access =
            crate::release::console::ConsoleAccessManager::owned_for_test_publishing(&actor, false);
        let attempt = connect_and_run(
            &cfg,
            &health,
            "",
            "test",
            &image_mgr,
            &release_mgr,
            &mut sessions,
            false,
        );
        let _ = tokio::time::timeout(Duration::from_secs(25), attempt).await;
        let capacities = seen_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("a capacity carried the late console read");
        assert!(
            capacities[0].contains(r#""access":{"state":"applying""#),
            "before any actor answer the first capacity must say applying: {}",
            capacities[0]
        );
        for early in &capacities[..capacities.len() - 1] {
            assert!(
                !early.contains(r#""access":{"state":"off""#)
                    && !early.contains(r#""access":{"state":"on""#),
                "a settled state was published before the actor answered: {early}"
            );
        }
        crate::release::console::forget_published();
    }

    /// A throwaway `ImageManager`: an empty state_path means `ImageManager::new`
    /// touches neither disk nor a docker daemon.
    /// A ReleaseManager with no recovery actor: `present()` is false, so nothing in
    /// these tests can reach a socket.
    fn test_release_mgr() -> Arc<ReleaseManager> {
        ReleaseManager::without_actor()
    }

    fn test_image_mgr() -> Arc<ImageManager> {
        ImageManager::new(ContainerRuntime::from_env(), String::new())
    }

    /// `app_to_container` is a field-by-field copy, and a missed field silently drops
    /// that knob at launch.
    #[test]
    fn app_to_container_carries_systempaths_unconfined() {
        let mut app = AppSpec {
            image: "quasar-desktop:latest".to_string(),
            ..Default::default()
        };
        app.systempaths_unconfined = true;
        let policy = MountPolicy::default();
        let container = app_to_container(app, &policy)
            .expect("no mounts ⇒ accepted")
            .expect("image set ⇒ Some");
        assert!(container.systempaths_unconfined);

        let app_default = AppSpec {
            image: "quasar-desktop:latest".to_string(),
            ..Default::default()
        };
        let container_default = app_to_container(app_default, &policy)
            .expect("no mounts ⇒ accepted")
            .expect("image set ⇒ Some");
        assert!(!container_default.systempaths_unconfined);
    }

    /// The assign is the boundary: a manifest mount this host has not allowed must
    /// fail before any container is spawned, and never reach `docker run -v`.
    #[test]
    fn app_to_container_refuses_a_disallowed_wire_mount() {
        let policy = MountPolicy::new("/var/lib/quasar/homes", "");
        let escape = AppSpec {
            image: "evil:latest".to_string(),
            mounts: vec!["/var/run:/hostrun".to_string()],
            ..Default::default()
        };
        assert!(app_to_container(escape, &policy).is_err());

        let ok = AppSpec {
            image: "quasar-steam:latest".to_string(),
            mounts: vec!["/var/lib/quasar/homes/alice/steam:/home/quasar".to_string()],
            ..Default::default()
        };
        let spec = app_to_container(ok, &policy).unwrap().unwrap();
        assert_eq!(
            spec.mounts,
            vec!["/var/lib/quasar/homes/alice/steam:/home/quasar".to_string()]
        );
    }

    #[test]
    fn binding_rejects_unknown_gpu_and_missing_render_node() {
        let mgr = manager_with(vec![gpu(0, "amd", None)]);
        let mut cfg = assignment_config(EncoderChoice::Va, "/dev/dri/renderD128");
        assert!(mgr
            .bind_assignment(9, &mut cfg)
            .unwrap_err()
            .to_string()
            .contains("absent"));
        assert!(mgr
            .bind_assignment(0, &mut cfg)
            .unwrap_err()
            .to_string()
            .contains("no reported render node"));
    }

    #[test]
    fn binding_rejects_hardware_software_and_mismatched_nodes() {
        let reported = "/dev/dri/by-path/pci-0000:04:00.0-render";
        let mgr = manager_with(vec![gpu(0, "amd", Some(reported))]);
        let mut software = assignment_config(EncoderChoice::Va, "software");
        assert!(mgr
            .bind_assignment(0, &mut software)
            .unwrap_err()
            .to_string()
            .contains("render_node=software"));
        let mut wrong = assignment_config(EncoderChoice::Va, "/dev/dri/renderD999");
        assert!(mgr
            .bind_assignment(0, &mut wrong)
            .unwrap_err()
            .to_string()
            .contains("does not match"));
    }

    #[test]
    fn binding_rejects_vendor_encoder_mismatch() {
        let node = "/dev/dri/by-path/pci-0000:04:00.0-render";
        let mgr = manager_with(vec![gpu(0, "nvidia", Some(node))]);
        let mut cfg = assignment_config(EncoderChoice::Va, node);
        assert!(mgr
            .bind_assignment(0, &mut cfg)
            .unwrap_err()
            .to_string()
            .contains("incompatible"));
    }

    #[test]
    fn binding_accepts_matching_va_and_software_diagnostic_mode() {
        let node = "/dev/dri/by-path/pci-0000:04:00.0-render";
        let mgr = manager_with(vec![gpu(0, "amd", Some(node))]);
        let mut va = assignment_config(EncoderChoice::Va, node);
        mgr.bind_assignment(0, &mut va).unwrap();
        assert_eq!(
            va.render_node,
            crate::session::settings::canonicalize_render_node(node)
        );
        let mut software = assignment_config(EncoderChoice::Openh264, "software");
        mgr.bind_assignment(0, &mut software).unwrap();
    }

    // QUASAR_RENDER_NODE unset (compose passes "") is unpinned: the assign
    // must adopt the scheduled GPU's node, matching schedulableBindingSQL's
    // empty-means-any-GPU rule on the control plane.
    #[test]
    fn binding_empty_render_node_adopts_scheduled_gpu() {
        let node = "/dev/dri/by-path/pci-0000:04:00.0-render";
        let mgr = manager_with(vec![gpu(0, "amd", Some(node))]);
        let mut cfg = assignment_config(EncoderChoice::Va, "");
        mgr.bind_assignment(0, &mut cfg).unwrap();
        assert_eq!(
            cfg.render_node,
            crate::session::settings::canonicalize_render_node(node)
        );
    }

    #[test]
    fn binding_accepts_nonzero_vulkan_via_render_node_context() {
        let node = "/dev/dri/by-path/pci-0000:05:00.0-render";
        let mgr = manager_with(vec![gpu(1, "amd", Some(node))]);
        let mut cfg = assignment_config(EncoderChoice::Vulkan, node);
        mgr.bind_assignment(1, &mut cfg).unwrap();
        assert_eq!(cfg.render_node, node);
    }

    #[test]
    fn config_update_applies_to_runtime_settings_no_ack() {
        let live_refs =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let mut mgr = SessionManager::new(
            live_refs,
            HealthState::new(),
            Vec::new(),
            Vec::new(),
            String::new(),
            test_image_mgr(),
            test_release_mgr(),
        );
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let msg = ControlMsg::ConfigUpdate {
            source_policies: None,
            settings_delivery_id: None,
            settings: serde_json::json!({ "gop": 120, "abr_enabled": true, "encoder": "va" }),
            console_config: None,
        };
        let reply = mgr.handle_control(msg, &evt_tx, &diagnostic_sender());
        assert!(reply.is_none(), "config_update must not ack");
        assert_eq!(mgr.runtime_settings.gop, 120);
        // abr_enabled:true defers to abr_mode; the baseline Smooth is already non-Off,
        // so it stays rather than being forced to Protective.
        assert_eq!(mgr.runtime_settings.abr_mode, AbrMode::Smooth);
        assert_eq!(mgr.runtime_settings.encoder, EncoderChoice::Va);
    }

    #[test]
    fn config_update_rebaselines_cleared_keys_to_env() {
        // #194: a key omitted from a later push must revert to the ENV baseline, never
        // keeping a previously-pushed value or falling to the catalog default. That is
        // what preserves a host's QUASAR_ENCODER when no override is set.
        let live_refs =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let mut mgr = SessionManager::new(
            live_refs,
            HealthState::new(),
            Vec::new(),
            Vec::new(),
            String::new(),
            test_image_mgr(),
            test_release_mgr(),
        );
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let env_encoder = crate::session::settings::RuntimeSettings::baseline().encoder;
        let env_gop = crate::session::settings::RuntimeSettings::baseline().gop;

        mgr.handle_control(
            ControlMsg::ConfigUpdate {
                source_policies: None,
                settings_delivery_id: None,
                settings: serde_json::json!({ "encoder": "va", "gop": 120 }),
                console_config: None,
            },
            &evt_tx,
            &diagnostic_sender(),
        );
        assert_eq!(mgr.runtime_settings.encoder, EncoderChoice::Va);
        assert_eq!(mgr.runtime_settings.gop, 120);

        // Encoder override cleared, only gop set.
        mgr.handle_control(
            ControlMsg::ConfigUpdate {
                source_policies: None,
                settings_delivery_id: None,
                settings: serde_json::json!({ "gop": 90 }),
                console_config: None,
            },
            &evt_tx,
            &diagnostic_sender(),
        );
        assert_eq!(
            mgr.runtime_settings.encoder, env_encoder,
            "cleared encoder must revert to env baseline, not stay va"
        );
        assert_eq!(mgr.runtime_settings.gop, 90);

        // Empty push → full env baseline.
        mgr.handle_control(
            ControlMsg::ConfigUpdate {
                source_policies: None,
                settings_delivery_id: None,
                settings: serde_json::json!({}),
                console_config: None,
            },
            &evt_tx,
            &diagnostic_sender(),
        );
        assert_eq!(mgr.runtime_settings.encoder, env_encoder);
        assert_eq!(mgr.runtime_settings.gop, env_gop);
    }

    #[test]
    fn console_only_config_update_preserves_runtime_settings() {
        let live_refs =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let mut mgr = SessionManager::new(
            live_refs,
            HealthState::new(),
            Vec::new(),
            Vec::new(),
            String::new(),
            test_image_mgr(),
            test_release_mgr(),
        );
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        mgr.runtime_settings.encoder = EncoderChoice::Vulkan;
        mgr.runtime_settings.gop = 120;

        mgr.handle_control(
            ControlMsg::ConfigUpdate {
                source_policies: None,
                settings_delivery_id: None,
                settings: serde_json::Value::Null,
                console_config: None,
            },
            &evt_tx,
            &diagnostic_sender(),
        );

        assert_eq!(mgr.runtime_settings.encoder, EncoderChoice::Vulkan);
        assert_eq!(mgr.runtime_settings.gop, 120);
    }

    /// A probe that SUCCEEDED but measured nothing must reach the wire as `{}`, not as
    /// an omitted field: `{}` clears the stored hints, an absent key keeps them.
    /// Pinned because the tempting `.filter(|m| !m.is_empty())` or
    /// `skip_serializing_if` reads as tidying and silently breaks that case.
    #[test]
    fn a_probe_that_measured_nothing_clears_the_hint_rather_than_omitting_it() {
        let measured_nothing = Some(HostCodecReport {
            codecs: vec!["h264".to_string()],
            throughput: BTreeMap::new(),
        });
        assert_eq!(
            advertised_codec_throughput(&measured_nothing),
            Some(BTreeMap::new()),
            "a successful probe with no measurements must report Some({{}}) — an \
             explicit clear, not 'nothing to say'"
        );
        let json = serde_json::to_value(AgentMsg::Capacity {
            transports: crate::webtransport::capacity(),
            compat_tools: crate::compat_tools::capacity(),
            deployment_settings: None,
            config_policy_accepted_groups: None,
            config_policy_legacy_map_applied_id: None,

            source_preparation: None,
            host: crate::messages::HostCapacity {
                cpu_cores: 1,
                mem_mb: 1,
                storage: None,
                cpu_model: None,
            },
            gpus: vec![],
            gpu_detection: "ok".to_string(),
            gpu_detection_reason: None,
            console_capabilities: None,
            effective_settings: None,
            codecs: Some(vec!["h264".to_string()]),
            codec_throughput: advertised_codec_throughput(&measured_nothing),
            readiness: None,
        })
        .unwrap();
        assert_eq!(
            json["codec_throughput"],
            serde_json::json!({}),
            "an empty hint map must serialize as {{}}, not be omitted"
        );

        // A FAILED probe reports nothing at all, which is keep-if-absent.
        assert_eq!(advertised_codec_throughput(&None), None);
    }

    // ---- #301: only a codec proven on the current stack is advertised above H.264 ----

    fn plan_all(_: EncoderChoice, _: &str) -> BTreeSet<Codec> {
        BTreeSet::from([Codec::H264, Codec::H265, Codec::Av1])
    }

    fn plan_none(_: EncoderChoice, _: &str) -> BTreeSet<Codec> {
        BTreeSet::new()
    }

    fn exclude_none(_: &crate::messages::GpuCapacity) -> BTreeSet<Codec> {
        BTreeSet::new()
    }

    /// A GPU host whose flat host-level probe says all three codecs: the flat set must
    /// never reach the wire on its own.
    fn codec_mgr(
        gpus: Vec<crate::messages::GpuCapacity>,
        plan: fn(EncoderChoice, &str) -> BTreeSet<Codec>,
    ) -> SessionManager {
        let mut mgr = manager_with(gpus);
        mgr.agent_image_identity = "sha256:agent".into();
        mgr.codec_layers = CodecLayers {
            plan,
            excluded: exclude_none,
            pyrowave: || false,
        };
        mgr.host_codec_report = Some(HostCodecReport {
            codecs: vec!["h264".into(), "h265".into(), "av1".into()],
            throughput: BTreeMap::new(),
        });
        mgr
    }

    /// A codec-probe pass as the orchestrator reports it, stamped with the stack `mgr`
    /// has right now.
    fn prove(mgr: &mut SessionManager, gpu: i32, codec: crate::host_probe::ProbeCodec) {
        let evidence = probe_inputs(mgr).evidence_stamp(gpu);
        crate::host_probe::orchestrator::apply(
            &mut mgr.readiness,
            &mut mgr.codec_evidence,
            crate::host_probe::orchestrator::ReportUpdate::Record {
                target: crate::host_probe::ProbeTarget::codec(gpu, codec),
                outcome: crate::host_probe::outcome::ProbeOutcome::Pass {
                    summary: "ok".into(),
                },
                observed_at: SystemTime::now(),
                evidence,
            },
        );
    }

    const TO_VA: crate::session::settings::EncoderFallback =
        crate::session::settings::EncoderFallback {
            crashed: EncoderChoice::Vulkan,
            signal: "SIGABRT",
            encoder: EncoderChoice::Va,
        };

    /// The media probe of `gpu` concludes: on the fallback, or on the default again.
    fn conclude_media(mgr: &mut SessionManager, gpu: i32, on_fallback: bool) {
        let summary = "ok".to_string();
        crate::host_probe::orchestrator::apply(
            &mut mgr.readiness,
            &mut mgr.codec_evidence,
            crate::host_probe::orchestrator::ReportUpdate::Record {
                target: crate::host_probe::ProbeTarget::gpu(
                    crate::host_probe::ProbeKind::Media,
                    gpu,
                ),
                outcome: if on_fallback {
                    ProbeOutcome::PassOnFallback {
                        summary,
                        fallback: TO_VA,
                    }
                } else {
                    ProbeOutcome::Pass { summary }
                },
                observed_at: SystemTime::now(),
                evidence: None,
            },
        );
    }

    /// An AMD host on the auto-selected Vulkan encoder. AMD because binding NVENC asks
    /// `nvidia-smi` for the CUDA ordinal.
    fn auto_vulkan_mgr(gpus: Vec<crate::messages::GpuCapacity>) -> SessionManager {
        let mut mgr = codec_mgr(gpus, plan_all);
        mgr.runtime_settings.encoder = EncoderChoice::Vulkan;
        mgr.runtime_settings.encoder_auto = true;
        mgr.runtime_settings.render_node = String::new();
        mgr
    }

    fn reported_encoder(mgr: &SessionManager) -> String {
        capacity_effective_settings(&mgr.codec_stack().host_settings())["encoder"].clone()
    }

    fn warmup_encoder(mgr: &SessionManager) -> Option<EncoderChoice> {
        mgr.sync_warmup_settings();
        let settings = mgr.warmup_settings.lock().unwrap();
        settings.as_ref().map(|s| s.encoder)
    }

    fn fallback_warnings(mgr: &SessionManager) -> Vec<String> {
        mgr.codec_stack()
            .readiness(&mgr.readiness)
            .into_iter()
            .filter(|c| c.status == crate::readiness::WARN)
            .map(|c| c.id)
            .collect()
    }

    fn assigned_cfg(mgr: &mut SessionManager, session_id: &str, gpu_index: i32) -> SessionConfig {
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let reply = mgr.handle_control(
            session_assign_msg_codec(session_id, gpu_index, "h264"),
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(
            matches!(reply, Some(AgentMsg::Ack { ok: true, .. })),
            "{reply:?}"
        );
        mgr.pending[session_id].cfg.clone()
    }

    /// #1784: after a fallback every reader of the encoder sees the same one.
    #[test]
    fn after_a_fallback_every_reader_sees_the_same_encoder() {
        let mut mgr = auto_vulkan_mgr(vec![gpu(0, "amd", Some("/dev/dri/renderD128"))]);
        // The plan tells which encoder it was asked for.
        mgr.codec_layers.plan = |encoder, _| match encoder {
            EncoderChoice::Va => BTreeSet::from([Codec::H264, Codec::H265]),
            _ => BTreeSet::from([Codec::H264, Codec::Av1]),
        };
        mgr.probed_encoder = Some(EncoderChoice::Vulkan);
        assert!(!mgr.host_codecs_stale());
        let before = probe_inputs(&mgr);

        conclude_media(&mut mgr, 0, true);

        assert_eq!(fallback_warnings(&mgr), ["encoder_fallback_gpu0"]);
        assert_eq!(reported_encoder(&mgr), "va");
        assert!(mgr.host_codecs_stale(), "the flat codec report is Vulkan's");
        assert_eq!(warmup_encoder(&mgr), Some(EncoderChoice::Va));
        let after = probe_inputs(&mgr);
        assert_eq!(
            after.codecs[&0],
            BTreeSet::from([crate::host_probe::ProbeCodec::H265])
        );
        assert_eq!(
            after.settings, before.settings,
            "a fallback must not look like a settings change: it would re-probe for ever"
        );
        let cfg = assigned_cfg(&mut mgr, "s1", 0);
        // `configured_encoder` too: a running session rebuilds on it.
        assert_eq!(
            (cfg.encoder, cfg.configured_encoder),
            (EncoderChoice::Va, EncoderChoice::Va)
        );

        // A later probe passes on the default. New sessions go back to it.
        conclude_media(&mut mgr, 0, false);
        assert!(fallback_warnings(&mgr).is_empty());
        assert_eq!(reported_encoder(&mgr), "vulkan");
        assert_eq!(
            assigned_cfg(&mut mgr, "s2", 0).encoder,
            EncoderChoice::Vulkan
        );
        assert_eq!(
            mgr.pending["s1"].cfg.encoder,
            EncoderChoice::Va,
            "a session keeps the encoder it was assigned with"
        );
    }

    #[test]
    fn a_fallback_moves_only_its_own_gpu() {
        let mut mgr = auto_vulkan_mgr(vec![
            gpu(0, "amd", Some("/dev/dri/renderD128")),
            gpu(1, "amd", Some("/dev/dri/renderD129")),
        ]);
        conclude_media(&mut mgr, 0, false);
        conclude_media(&mut mgr, 1, true);
        assert_eq!(
            mgr.gpu_encoders(),
            [EncoderChoice::Vulkan, EncoderChoice::Va]
        );
        assert_eq!(
            assigned_cfg(&mut mgr, "s0", 0).encoder,
            EncoderChoice::Vulkan
        );
        assert_eq!(assigned_cfg(&mut mgr, "s1", 1).encoder, EncoderChoice::Va);
        assert_eq!(
            reported_encoder(&mgr),
            "vulkan",
            "the GPUs differ, so the host reports what is configured"
        );
        assert_eq!(warmup_encoder(&mgr), None, "and warms nothing up");
        conclude_media(&mut mgr, 0, true);
        assert_eq!(reported_encoder(&mgr), "va");
    }

    /// The choice wins at once, before the re-probe it causes has concluded; making the
    /// default explicit counts as one.
    #[test]
    fn an_operators_choice_ends_the_fallback_and_reruns_the_probe() {
        let mut mgr = auto_vulkan_mgr(vec![gpu(0, "amd", Some("/dev/dri/renderD128"))]);
        conclude_media(&mut mgr, 0, true);
        let auto = probe_inputs(&mgr).settings;
        mgr.runtime_settings
            .apply_json(&serde_json::json!({ "encoder": "vulkan" }));
        assert_ne!(probe_inputs(&mgr).settings, auto);
        assert_eq!(mgr.gpu_encoders(), [EncoderChoice::Vulkan]);
        assert!(fallback_warnings(&mgr).is_empty());
    }

    /// The re-probe can wait behind live sessions for hours; what crashed must not come
    /// back in the meantime.
    #[test]
    fn a_fallback_holds_until_the_re_probe_concludes() {
        let mut mgr = auto_vulkan_mgr(vec![gpu(0, "amd", Some("/dev/dri/renderD128"))]);
        conclude_media(&mut mgr, 0, true);
        crate::host_probe::orchestrator::apply(
            &mut mgr.readiness,
            &mut mgr.codec_evidence,
            crate::host_probe::orchestrator::ReportUpdate::Forget(
                crate::host_probe::ProbeTarget::gpu(crate::host_probe::ProbeKind::Media, 0),
            ),
        );
        assert_eq!(mgr.gpu_encoders(), [EncoderChoice::Va]);
        assert_eq!(fallback_warnings(&mgr), ["encoder_fallback_gpu0"]);

        // Another device under the same index never crashed anything.
        crate::host_probe::orchestrator::apply(
            &mut mgr.readiness,
            &mut mgr.codec_evidence,
            crate::host_probe::orchestrator::ReportUpdate::GpuGone(0),
        );
        assert_eq!(mgr.gpu_encoders(), [EncoderChoice::Vulkan]);
        assert!(mgr.readiness.retained("encoder_fallback_gpu0").is_none());
    }

    fn wire(codecs: &[&str]) -> Option<Vec<String>> {
        Some(codecs.iter().map(|c| c.to_string()).collect())
    }

    #[test]
    fn a_codec_pass_is_advertised_only_on_the_stack_it_was_proven_on() {
        use crate::host_probe::ProbeCodec;
        let gpus = vec![
            gpu(0, "nvidia", Some("/dev/dri/renderD128")),
            gpu(1, "nvidia", Some("/dev/dri/renderD129")),
        ];
        let mut mgr = codec_mgr(gpus, plan_all);
        assert_eq!(
            mgr.advertised_codecs(),
            wire(&["h264"]),
            "nothing proven yet"
        );
        prove(&mut mgr, 0, ProbeCodec::H265);
        assert_eq!(mgr.advertised_codecs(), wire(&["h264", "h265"]));

        // Settings: an encoder flip, before the scheduler's `Forget` has landed.
        let proven_on = mgr.runtime_settings.encoder;
        mgr.runtime_settings.encoder = if proven_on == EncoderChoice::Nvenc {
            EncoderChoice::Vulkan
        } else {
            EncoderChoice::Nvenc
        };
        assert_eq!(mgr.advertised_codecs(), wire(&["h264"]), "encoder");
        mgr.runtime_settings.encoder = proven_on;
        mgr.runtime_settings.zerocopy = !mgr.runtime_settings.zerocopy;
        assert_eq!(mgr.advertised_codecs(), wire(&["h264"]), "zerocopy");
        mgr.runtime_settings.zerocopy = !mgr.runtime_settings.zerocopy;
        assert_eq!(
            mgr.advertised_codecs(),
            wire(&["h264", "h265"]),
            "same stack"
        );

        // Driver identity.
        mgr.gpu_inventory[0].driver_identity = Some("nvidia:610.57.04".into());
        assert_eq!(mgr.advertised_codecs(), wire(&["h264"]), "driver");
        mgr.gpu_inventory[0].driver_identity = None;

        // GPU identity under the same index.
        mgr.gpu_inventory[0].render_node = Some("/dev/dri/renderD130".into());
        assert_eq!(mgr.advertised_codecs(), wire(&["h264"]), "GPU identity");
    }

    #[test]
    fn a_reused_gpu_index_does_not_inherit_the_vanished_gpus_pass() {
        use crate::host_probe::ProbeCodec;
        let mut mgr = codec_mgr(
            vec![
                gpu(0, "nvidia", Some("/dev/dri/renderD128")),
                gpu(1, "nvidia", Some("/dev/dri/renderD129")),
            ],
            plan_all,
        );
        prove(&mut mgr, 0, ProbeCodec::Av1);
        assert_eq!(mgr.advertised_codecs(), wire(&["h264", "av1"]));
        // GPU 0 vanishes; the old GPU 1 re-enumerates as index 0.
        mgr.gpu_inventory = vec![gpu(0, "nvidia", Some("/dev/dri/renderD129"))];
        assert_eq!(mgr.advertised_codecs(), wire(&["h264"]));
    }

    #[test]
    fn a_gpu_host_without_a_per_gpu_plan_never_falls_back_to_the_flat_set() {
        use crate::host_probe::ProbeCodec;
        let mut mgr = codec_mgr(vec![gpu(0, "amd", Some("/dev/dri/renderD128"))], plan_none);
        prove(&mut mgr, 0, ProbeCodec::H265);
        assert_eq!(
            mgr.advertised_codecs(),
            wire(&["h264"]),
            "a GPU with no plan still has the floor, and nothing above it"
        );
        // No GPU at all: H.264 only, whatever the flat probe says.
        mgr.gpu_inventory.clear();
        assert_eq!(mgr.advertised_codecs(), wire(&["h264"]));
    }

    #[test]
    fn gst_init_failure_on_a_gpu_host_sends_h264_not_an_absent_field() {
        use crate::host_probe::ProbeCodec;
        let mut mgr = codec_mgr(
            vec![gpu(0, "nvidia", Some("/dev/dri/renderD128"))],
            plan_all,
        );
        prove(&mut mgr, 0, ProbeCodec::H265);
        mgr.host_codec_report = None;
        assert_eq!(mgr.advertised_codecs(), wire(&["h264"]));
        // Per-GPU consistency (#302 review): gst-init failure is "no codec knowledge
        // beyond the floor", not "no knowledge at all" — a usable GPU still gets an
        // explicit ["h264"], never an omitted field.
        let mut gpus = vec![gpu(0, "nvidia", Some("/dev/dri/renderD128"))];
        apply_gpu_codecs(&mut gpus, &mgr.gpu_codec_sets());
        assert_eq!(gpus[0].codecs, Some(vec!["h264".to_string()]));
    }

    #[test]
    fn a_pinned_out_gpu_and_an_excluded_codec_drop_out_of_the_union() {
        use crate::host_probe::ProbeCodec;
        let mut pinned_out = gpu(1, "amd", Some("/dev/dri/renderD129"));
        pinned_out.encode_slots_total = 0;
        let mut mgr = codec_mgr(
            vec![gpu(0, "nvidia", Some("/dev/dri/renderD128")), pinned_out],
            plan_all,
        );
        mgr.codec_layers.excluded = |_| BTreeSet::from([Codec::Av1]);
        prove(&mut mgr, 0, ProbeCodec::Av1);
        prove(&mut mgr, 1, ProbeCodec::H265);
        assert_eq!(mgr.advertised_codecs(), wire(&["h264"]));
        let mut pinned_out_again = gpu(1, "amd", Some("/dev/dri/renderD129"));
        pinned_out_again.encode_slots_total = 0;
        let mut gpus = vec![
            gpu(0, "nvidia", Some("/dev/dri/renderD128")),
            pinned_out_again,
        ];
        apply_gpu_codecs(&mut gpus, &mgr.gpu_codec_sets());
        assert_eq!(
            gpus[1].codecs,
            Some(Vec::<String>::new()),
            "the pinned-out GPU reports [] on the wire, not an omitted field"
        );
    }

    // ---- #302: capacity.gpus[].codecs, and the assign-time belt ----

    /// `apply_gpu_codecs` and the host union it derives from must read the SAME
    /// per-GPU sets: a usable GPU's wire field always carries h264, a zero-slot GPU
    /// reports an explicit `[]` (never omits the field), and the union is exactly
    /// what the per-GPU fields say.
    #[test]
    fn apply_gpu_codecs_stamps_each_gpu_including_an_empty_set_for_a_zero_slot_gpu() {
        let mut gpus = vec![
            gpu(0, "nvidia", Some("/dev/dri/renderD128")),
            gpu(1, "amd", Some("/dev/dri/renderD129")),
        ];
        gpus[1].encode_slots_total = 0;
        let sets = GpuCodecSets {
            sets: vec![
                (0, BTreeSet::from([Codec::H264, Codec::H265])),
                (1, BTreeSet::new()),
            ],
            pyrowave: BTreeSet::new(),
        };
        apply_gpu_codecs(&mut gpus, &sets);
        assert_eq!(
            gpus[0].codecs,
            Some(vec!["h264".to_string(), "h265".to_string()])
        );
        assert_eq!(
            gpus[1].codecs,
            Some(Vec::<String>::new()),
            "a zero-slot GPU reports an explicit empty codec set, never an omitted field"
        );
        assert_eq!(
            host_codecs_from_sets(&sets),
            vec!["h264".to_string(), "h265".to_string()],
            "the host union is derived from the same per-GPU sets, not recomputed"
        );
    }

    /// `SessionManager::gpu_codec_sets` is the single computation `advertised_codecs`
    /// (the host union) and a capacity send's `apply_gpu_codecs` (the per-GPU field)
    /// both read — proving a codec on one GPU must not appear on the other's set even
    /// though it appears in the union.
    #[test]
    fn gpu_codec_sets_are_per_gpu_and_the_union_matches_advertised_codecs() {
        use crate::host_probe::ProbeCodec;
        let mut mgr = codec_mgr(
            vec![
                gpu(0, "nvidia", Some("/dev/dri/renderD128")),
                gpu(1, "nvidia", Some("/dev/dri/renderD129")),
            ],
            plan_all,
        );
        prove(&mut mgr, 0, ProbeCodec::H265);
        prove(&mut mgr, 1, ProbeCodec::Av1);
        let sets = mgr.gpu_codec_sets().sets;
        let gpu0 = sets.iter().find(|(i, _)| *i == 0).unwrap();
        let gpu1 = sets.iter().find(|(i, _)| *i == 1).unwrap();
        assert_eq!(gpu0.1, BTreeSet::from([Codec::H264, Codec::H265]));
        assert_eq!(gpu1.1, BTreeSet::from([Codec::H264, Codec::Av1]));
        assert_eq!(
            mgr.advertised_codecs(),
            wire(&["h264", "h265", "av1"]),
            "the host union is the per-GPU sets' union"
        );
    }

    /// #309 item 1: a reconnect must re-advertise the codecs for the agent's *current*
    /// runtime settings, not a stale baseline. `begin_connection` is the reconnect entry
    /// point the loop calls on every dial — it drops pending assignments and adopts the
    /// fresh inventory, but it must not reset `runtime_settings` to `baseline()`. Doing so
    /// would (a) re-plan from the Openh264 baseline, dropping every codec a live
    /// `config_update` overlay had chosen, and (b) change the evidence stamp, which reads
    /// the same settings, withdrawing every proven codec; the registration capacity then
    /// falls back to `["h264"]` until the next send. Pin that `begin_connection` leaves
    /// `runtime_settings` — and therefore the advertised set — untouched.
    #[test]
    fn begin_connection_keeps_runtime_settings_so_reconnect_readvertises_the_live_stack() {
        let gpu = || gpu(0, "nvidia", Some("/dev/dri/renderD128"));
        // A plan that separates the encoders: the Openh264 baseline plans only H.264; a
        // Vulkan overlay plans H.265 + AV1 as well.
        let mut mgr = codec_mgr(vec![gpu()], |encoder, _node| match encoder {
            EncoderChoice::Openh264 => BTreeSet::from([Codec::H264]),
            _ => BTreeSet::from([Codec::H264, Codec::H265, Codec::Av1]),
        });
        // The effective settings the control plane last sent carry a live overlay: Vulkan.
        mgr.runtime_settings.encoder = EncoderChoice::Vulkan;
        // A codec proven under that overlay is advertised on the live stack.
        prove(&mut mgr, 0, crate::host_probe::ProbeCodec::H265);
        prove(&mut mgr, 0, crate::host_probe::ProbeCodec::Av1);
        assert_eq!(
            mgr.advertised_codecs(),
            wire(&["h264", "h265", "av1"]),
            "the live stack advertises its proven codecs"
        );

        // The reconnect: `begin_connection` is exactly what the loop calls on every dial.
        mgr.begin_connection(vec![gpu()], Vec::new());

        assert_eq!(
            mgr.runtime_settings.encoder,
            EncoderChoice::Vulkan,
            "begin_connection must not reset runtime_settings to the baseline"
        );
        assert_eq!(
            mgr.advertised_codecs(),
            wire(&["h264", "h265", "av1"]),
            "a reconnect re-advertises the live stack, not a baseline h264-only set"
        );
    }

    /// #1056: with `pyrowaveenc` registered every GPU gets a PyroWave codec probe, and a
    /// pass puts `pyrowave` on that GPU's wire set and the host union, never in the
    /// session-codec sets the assign belt reads.
    #[test]
    fn a_pyrowave_pass_is_a_wire_codec_of_that_gpu_only() {
        use crate::host_probe::ProbeCodec;
        let gpus = || {
            vec![
                gpu(0, "nvidia", Some("/dev/dri/renderD128")),
                gpu(1, "amd", Some("/dev/dri/renderD129")),
            ]
        };
        let mut mgr = codec_mgr(gpus(), |_, _| BTreeSet::from([Codec::H264]));
        prove(&mut mgr, 0, ProbeCodec::PyroWave);
        assert_eq!(
            mgr.advertised_codecs(),
            wire(&["h264"]),
            "no pyrowaveenc in the registry: a held pass advertises nothing"
        );
        assert!(probe_inputs(&mgr).codecs.is_empty());

        mgr.codec_layers.pyrowave = || true;
        let targets = probe_inputs(&mgr).codecs;
        for index in [0, 1] {
            assert_eq!(
                targets.get(&index),
                Some(&BTreeSet::from([ProbeCodec::PyroWave]))
            );
        }
        prove(&mut mgr, 0, ProbeCodec::PyroWave);
        let sets = mgr.gpu_codec_sets();
        let mut reported = gpus();
        apply_gpu_codecs(&mut reported, &sets);
        assert_eq!(reported[0].codecs, wire(&["h264", "pyrowave"]));
        assert_eq!(reported[1].codecs, wire(&["h264"]));
        assert_eq!(mgr.advertised_codecs(), wire(&["h264", "pyrowave"]));
        assert!(sets
            .sets
            .iter()
            .all(|(_, set)| set == &BTreeSet::from([Codec::H264])));
    }

    fn session_assign_msg_codec(session_id: &str, gpu_index: i32, codec: &str) -> ControlMsg {
        serde_json::from_value(serde_json::json!({
            "type": "session_assign",
            "id": "c1",
            "session_id": session_id,
            "gpu_index": gpu_index,
            "stream": {"width": 1920, "height": 1080, "fps": 60,
                "bitrate_kbps": 15000, "h264_profile": "constrained-baseline",
                "codec": codec}
        }))
        .unwrap()
    }

    /// The belt: `session_assign` must refuse a codec the bound GPU has not (yet, or
    /// ever) proven, even though nothing upstream of it caught the mistake.
    #[test]
    fn assign_refuses_a_codec_outside_the_bound_gpus_set() {
        let mut mgr = codec_mgr(
            vec![gpu(0, "nvidia", Some("/dev/dri/renderD128"))],
            plan_all,
        );
        // Nothing proven yet: GPU 0's set is h264-only, even though the flat probe
        // and the plan both claim h265/av1.
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let reply = mgr.handle_control(
            session_assign_msg_codec("s1", 0, "h265"),
            &evt_tx,
            &diagnostic_sender(),
        );
        match reply {
            Some(AgentMsg::Ack {
                ok: false, error, ..
            }) => {
                assert!(
                    error.unwrap().contains("h265"),
                    "the ack error should name the refused codec"
                );
            }
            other => panic!("expected ack{{ok:false}}, got {other:?}"),
        }
    }

    /// The refusal decision: codec, GPU and session in the log line, the ack error
    /// naming the codec; a GPU absent from the sets proves nothing.
    #[test]
    fn assign_codec_refusal_refuses_a_codec_outside_the_gpus_set() {
        let h264_only = vec![(0, BTreeSet::from([Codec::H264]))];
        let refusal = assign_codec_refusal("s1", 0, Codec::H265, &h264_only)
            .expect("h265 is outside GPU 0's h264-only set");
        assert!(refusal.log.contains("session s1 "), "{refusal:?}");
        assert!(refusal.log.contains("gpu=0 codec=h265"), "{refusal:?}");
        assert_eq!(
            refusal.ack_error,
            "gpu 0 cannot encode h265: not in its current codec set"
        );
        assert!(assign_codec_refusal("s1", 7, Codec::Av1, &h264_only).is_some());
    }

    /// H.264 is the floor, and a codec in the GPU's set passes.
    #[test]
    fn assign_codec_refusal_passes_h264_and_codecs_in_the_set() {
        let sets = vec![(0, BTreeSet::from([Codec::H264, Codec::H265]))];
        assert_eq!(assign_codec_refusal("s1", 0, Codec::H264, &sets), None);
        assert_eq!(assign_codec_refusal("s1", 9, Codec::H264, &[]), None);
        assert_eq!(assign_codec_refusal("s1", 0, Codec::H265, &sets), None);
    }

    /// The handler takes the refusal path: its ack{ok:false} error is exactly the
    /// decision's, so the refusal's `warn!` (token checked below) is what it logged.
    #[test]
    fn assign_refusal_ack_is_the_refusal_decisions() {
        let mut mgr = codec_mgr(
            vec![gpu(0, "nvidia", Some("/dev/dri/renderD128"))],
            plan_all,
        );
        let expected = assign_codec_refusal("s1", 0, Codec::H265, &mgr.gpu_codec_sets().sets)
            .expect("GPU 0 has proven nothing yet");
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        match mgr.handle_control(
            session_assign_msg_codec("s1", 0, "h265"),
            &evt_tx,
            &diagnostic_sender(),
        ) {
            Some(AgentMsg::Ack {
                ok: false, error, ..
            }) => assert_eq!(error, Some(expected.ack_error)),
            other => panic!("expected ack{{ok:false}}, got {other:?}"),
        }
    }

    /// An operator greps the refusal by token (`.claude/rules/agent-logging.md`). The
    /// token must be a literal (`tests/log_convention.rs`), so this checks the one
    /// `warn!` that logs the refusal in source rather than capturing `tracing` events,
    /// whose process-global interest cache made a capture flake under parallel tests.
    #[test]
    fn assign_refusal_logs_the_codec_not_in_gpu_set_token() {
        // Split literals so this test's own text never matches what it searches for.
        let logged = concat!("refusal.", "log);");
        let site = concat!(
            "warn!(token = \"assign-codec-not-in-gpu-set\", \"{}\", ",
            "refusal.",
            "log);"
        );
        let source = include_str!("agent.rs");
        assert_eq!(
            source.matches(logged).count(),
            1,
            "exactly one site logs the refusal"
        );
        assert!(
            source.contains(site),
            "the refusal's warn! must be `{site}`"
        );
    }

    /// A codec-probe pass on the bound GPU lifts the belt.
    #[test]
    fn assign_accepts_a_codec_once_the_bound_gpu_has_proven_it() {
        use crate::host_probe::ProbeCodec;
        let mut mgr = codec_mgr(
            vec![gpu(0, "nvidia", Some("/dev/dri/renderD128"))],
            plan_all,
        );
        prove(&mut mgr, 0, ProbeCodec::H265);
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let reply = mgr.handle_control(
            session_assign_msg_codec("s1", 0, "h265"),
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(
            matches!(reply, Some(AgentMsg::Ack { ok: true, .. })),
            "{reply:?}"
        );
    }

    /// H.264 is exempt from the belt: it is the floor of every usable GPU's set by
    /// construction, so a plan/probe gap must never refuse it.
    #[test]
    fn assign_never_refuses_h264_even_with_no_plan_and_nothing_proven() {
        let mut mgr = codec_mgr(
            vec![gpu(0, "nvidia", Some("/dev/dri/renderD128"))],
            plan_none,
        );
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let reply = mgr.handle_control(session_assign_msg("s1", 0), &evt_tx, &diagnostic_sender());
        assert!(
            matches!(reply, Some(AgentMsg::Ack { ok: true, .. })),
            "{reply:?}"
        );
    }

    /// #395: on an owned host, an agent created without console access refuses a console
    /// launch (fail closed); a stream-only launch is unaffected.
    #[test]
    fn an_owned_agent_without_console_access_refuses_a_console_launch() {
        let mut mgr = codec_mgr(
            vec![gpu(0, "nvidia", Some("/dev/dri/renderD128"))],
            plan_none,
        );
        mgr.console_access = crate::release::console::ConsoleAccessManager::owned_for_test(
            "/nonexistent/agent.sock",
            false,
        );
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(4);
        // `dual_output` is retired: refused as a topology, whatever the access.
        for (topology, refusal) in [
            ("local_only", "without console access"),
            ("dual_output", "dual_output is retired"),
        ] {
            let msg = serde_json::json!({
                "type": "session_assign", "id": "c1", "session_id": topology, "gpu_index": 0,
                "stream": {"width": 1920, "height": 1080, "fps": 60,
                    "bitrate_kbps": 15000, "h264_profile": "constrained-baseline"},
                "video_topology": topology
            });
            let reply = mgr.handle_control(
                serde_json::from_value(msg).unwrap(),
                &evt_tx,
                &diagnostic_sender(),
            );
            match reply {
                Some(AgentMsg::Ack {
                    ok: false,
                    error: Some(e),
                    ..
                }) => assert!(e.contains(refusal), "{topology}: {e}"),
                other => panic!("{topology}: expected a refusal, got {other:?}"),
            }
        }
        let reply = mgr.handle_control(session_assign_msg("s1", 0), &evt_tx, &diagnostic_sender());
        assert!(
            matches!(reply, Some(AgentMsg::Ack { ok: true, .. })),
            "{reply:?}"
        );
    }

    #[tokio::test]
    async fn the_capacity_refresh_notifies_the_scheduler_of_an_inventory_change() {
        use crate::host_probe::decision::Event;
        use crate::host_probe::orchestrator::ProbeHandle;
        let mut mgr = codec_mgr(
            vec![gpu(0, "nvidia", Some("/dev/dri/renderD128"))],
            plan_all,
        );
        let (handle, mut rx) = ProbeHandle::detached();
        mgr.probe_handle = Some(handle);
        mgr.notify_probe_inputs();
        next_probe_event(&mut rx).await;

        mgr.adopt_inventory(
            vec![gpu(0, "nvidia", Some("/dev/dri/renderD128"))],
            Vec::new(),
        );
        mgr.notify_probe_inputs_if_changed();
        assert!(
            tokio::time::timeout(Duration::from_millis(150), rx.recv())
                .await
                .is_err(),
            "an unchanged inventory is not re-notified"
        );

        mgr.adopt_inventory(
            vec![gpu(0, "nvidia", Some("/dev/dri/renderD129"))],
            Vec::new(),
        );
        mgr.notify_probe_inputs_if_changed();
        match next_probe_event(&mut rx).await {
            Event::InputsObserved(inputs) => {
                assert_eq!(
                    inputs.gpus.get(&0).map(String::as_str),
                    Some("/dev/dri/renderD129")
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn config_update_encoder_flip_marks_host_codecs_stale() {
        // The advertised hosts.codecs set must track the EFFECTIVE encoder, not the env
        // one — a config_update overlay flips it live. The connect loop re-probes when
        // this reports stale.
        let live_refs =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let mut mgr = SessionManager::new(
            live_refs,
            HealthState::new(),
            Vec::new(),
            Vec::new(),
            String::new(),
            test_image_mgr(),
            test_release_mgr(),
        );
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let env_encoder = crate::session::settings::RuntimeSettings::baseline().encoder;

        assert!(mgr.host_codecs_stale());
        mgr.probed_encoder = Some(env_encoder); // simulate the startup probe cache

        // Console-only push (settings null) leaves runtime settings — still fresh.
        mgr.handle_control(
            ControlMsg::ConfigUpdate {
                source_policies: None,
                settings_delivery_id: None,
                settings: serde_json::Value::Null,
                console_config: None,
            },
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(!mgr.host_codecs_stale());

        // Empty overrides rebaseline to env — same encoder, still fresh.
        mgr.handle_control(
            ControlMsg::ConfigUpdate {
                source_policies: None,
                settings_delivery_id: None,
                settings: serde_json::json!({}),
                console_config: None,
            },
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(!mgr.host_codecs_stale());

        // Flip the encoder to something other than the env baseline — stale.
        let flip = if env_encoder == EncoderChoice::Va {
            "nvenc"
        } else {
            "va"
        };
        mgr.handle_control(
            ControlMsg::ConfigUpdate {
                source_policies: None,
                settings_delivery_id: None,
                settings: serde_json::json!({ "encoder": flip }),
                console_config: None,
            },
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(mgr.host_codecs_stale());

        // After the loop re-probes it records the new encoder — fresh again, and a
        // repeat push of the same override stays fresh (no redundant re-probe).
        mgr.probed_encoder = Some(mgr.runtime_settings.encoder);
        assert!(!mgr.host_codecs_stale());
        mgr.handle_control(
            ControlMsg::ConfigUpdate {
                source_policies: None,
                settings_delivery_id: None,
                settings: serde_json::json!({ "encoder": flip }),
                console_config: None,
            },
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(!mgr.host_codecs_stale());
    }

    fn running_handle(
        topology: crate::messages::VideoTopology,
    ) -> (RunningHandle, Arc<AtomicBool>) {
        let stop = Arc::new(AtomicBool::new(false));
        let (sig_tx, _sig_rx) = std::sync::mpsc::channel();
        let (swap_tx, _swap_rx) = std::sync::mpsc::channel();
        let (display_tx, _display_rx) = std::sync::mpsc::channel();
        let (capture_tx, _capture_rx) = std::sync::mpsc::channel();
        (
            RunningHandle {
                stop: stop.clone(),
                sig: sig_tx,
                swap: swap_tx,
                display: display_tx,
                capture: capture_tx,
                capture_slot: CaptureSlot::new(),
                display_state: crate::session::runner::SessionDisplayState::new((1920, 1080), true),
                metrics: Arc::new(SessionMetrics::new("off", 60)),
                home_refs: Vec::new(),
                video_topology: topology,
                thread: None,
                finished_seen_at: None,
                gpu_index: 0,
                codec: crate::session::Codec::H264,
                reached_running: true,
                pending_home_terminal: None,
                pending_home_terminal_retry: None,
                adopt: std::sync::mpsc::channel().0,
                kind: None,
                held: None,
                runtime_id: String::new(),
                adopted: Vec::new(),
                swapping: false,
                stream: StreamParams::default(),
                region_env: BTreeMap::new(),
                swap_region_env: None,
                compat_tools: Vec::new(),
                built: (1920, 1080, 60),
                restreaming: None,
                webtransport: false,
                exited: Arc::new(AtomicBool::new(false)),
                home_released: Arc::new(AtomicBool::new(false)),
                proof_gate: None,
                parked_report: None,
                lifecycle: crate::session::lifecycle::Tracker::new(None),
            },
            stop,
        )
    }

    // ── session-display-update dispatch (agent-api.md) ───────────────────────

    /// A handle whose display receiver the caller keeps alive — the shared
    /// `running_handle` drops its receivers, which makes every send fail.
    fn display_handle(
        launch: (i32, i32),
    ) -> (
        RunningHandle,
        std::sync::mpsc::Receiver<DisplayUpdateRequest>,
    ) {
        display_handle_with(launch, true)
    }

    /// `external_resize_supported` explicit — the Vulkan / local-only arm.
    fn display_handle_with(
        launch: (i32, i32),
        external_resize_supported: bool,
    ) -> (
        RunningHandle,
        std::sync::mpsc::Receiver<DisplayUpdateRequest>,
    ) {
        let (sig_tx, _sig_rx) = std::sync::mpsc::channel();
        let (swap_tx, _swap_rx) = std::sync::mpsc::channel();
        let (display_tx, display_rx) = std::sync::mpsc::channel();
        let (capture_tx, _capture_rx) = std::sync::mpsc::channel();
        (
            RunningHandle {
                stop: Arc::new(AtomicBool::new(false)),
                sig: sig_tx,
                swap: swap_tx,
                display: display_tx,
                capture: capture_tx,
                capture_slot: CaptureSlot::new(),
                display_state: crate::session::runner::SessionDisplayState::new(
                    launch,
                    external_resize_supported,
                ),
                metrics: Arc::new(SessionMetrics::new("off", 60)),
                home_refs: Vec::new(),
                video_topology: crate::messages::VideoTopology::StreamOnly,
                thread: None,
                finished_seen_at: None,
                gpu_index: 0,
                codec: crate::session::Codec::H264,
                reached_running: true,
                pending_home_terminal: None,
                pending_home_terminal_retry: None,
                adopt: std::sync::mpsc::channel().0,
                kind: None,
                held: None,
                runtime_id: String::new(),
                adopted: Vec::new(),
                swapping: false,
                stream: StreamParams::default(),
                region_env: BTreeMap::new(),
                swap_region_env: None,
                compat_tools: Vec::new(),
                built: (1920, 1080, 60),
                restreaming: None,
                webtransport: false,
                exited: Arc::new(AtomicBool::new(false)),
                home_released: Arc::new(AtomicBool::new(false)),
                proof_gate: None,
                parked_report: None,
                lifecycle: crate::session::lifecycle::Tracker::new(None),
            },
            display_rx,
        )
    }

    fn display_update(
        session_id: &str,
        w: Option<i32>,
        h: Option<i32>,
        s: Option<f64>,
    ) -> ControlMsg {
        ControlMsg::SessionDisplayUpdate {
            id: "c1".to_string(),
            session_id: session_id.to_string(),
            render_width: w,
            render_height: h,
            ui_scale: s,
            stream_width: None,
            stream_height: None,
        }
    }

    /// A `session_display_update` carrying only the external (stream) half.
    fn stream_update(session_id: &str, w: Option<i32>, h: Option<i32>) -> ControlMsg {
        ControlMsg::SessionDisplayUpdate {
            id: "c1".to_string(),
            session_id: session_id.to_string(),
            render_width: None,
            render_height: None,
            ui_scale: None,
            stream_width: w,
            stream_height: h,
        }
    }

    #[test]
    fn display_update_routes_to_the_runner_and_acks_true() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let (h, display_rx) = display_handle((1920, 1080));
        mgr.running.insert("s1".to_string(), h);

        let reply = mgr
            .handle_control(
                display_update("s1", Some(1280), Some(720), Some(1.5)),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("display update always acks");
        assert!(matches!(reply, AgentMsg::Ack { ok: true, .. }), "{reply:?}");
        assert_eq!(
            display_rx.try_recv().unwrap(),
            DisplayUpdateRequest {
                render_width: Some(1280),
                render_height: Some(720),
                ui_scale: Some(1.5),
                stream: None,
            }
        );
    }

    #[test]
    fn display_update_rejection_is_a_no_op_with_a_prefixed_error() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let (h, display_rx) = display_handle((1920, 1080));
        mgr.running.insert("s1".to_string(), h);

        // Above the pinned stream size: rejected, nothing routed, session untouched.
        let reply = mgr
            .handle_control(
                display_update("s1", Some(3840), Some(2160), None),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("rejection still acks");
        match reply {
            AgentMsg::Ack { ok, error, .. } => {
                assert!(!ok);
                let e = error.expect("rejection carries a reason");
                assert!(e.starts_with("display_update_rejected: "), "{e}");
            }
            other => panic!("wrong reply: {other:?}"),
        }
        assert!(
            display_rx.try_recv().is_err(),
            "nothing must reach the runner"
        );
        assert!(mgr.running.contains_key("s1"), "the session stays running");

        // Unknown session ⇒ same rejected-is-a-no-op shape.
        let reply = mgr
            .handle_control(
                display_update("nope", Some(1280), Some(720), None),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("unknown session still acks");
        assert!(
            matches!(reply, AgentMsg::Ack { ok: false, .. }),
            "{reply:?}"
        );
    }

    // ── adaptive external resolution: stream_* dispatch ──────────────────────

    fn ack_error(reply: &AgentMsg) -> String {
        match reply {
            AgentMsg::Ack {
                ok: false,
                error: Some(e),
                ..
            } => e.clone(),
            other => panic!("expected a rejection ack, got {other:?}"),
        }
    }

    #[test]
    fn stream_update_routes_a_rung_and_folds_the_handle_state_forward() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let (h, display_rx) = display_handle((1920, 1080));
        mgr.running.insert("s1".to_string(), h);

        let reply = mgr
            .handle_control(
                stream_update("s1", Some(1280), Some(720)),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("stream update always acks");
        assert!(matches!(reply, AgentMsg::Ack { ok: true, .. }), "{reply:?}");
        assert_eq!(display_rx.try_recv().unwrap().stream, Some((1280, 720)));
        // The render ceiling is unaffected: it is, and stays, the LAUNCH size.
        let st = mgr.running["s1"].display_state;
        assert_eq!(st.external, (1280, 720));
        assert_eq!(st.launch, (1920, 1080));

        // A render size above the new external size is accepted (encoder downsamples)…
        let reply = mgr
            .handle_control(
                display_update("s1", Some(1600), Some(900), None),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("acks");
        assert!(matches!(reply, AgentMsg::Ack { ok: true, .. }), "{reply:?}");
        assert_eq!(
            mgr.running["s1"].display_state.render,
            Some((1600, 900)),
            "render is bounded by launch, not by external"
        );
        // …and one above the LAUNCH size is still rejected.
        let reply = mgr
            .handle_control(
                display_update("s1", Some(2560), Some(1440), None),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("acks");
        assert!(ack_error(&reply).contains("above the session launch size"));
    }

    #[test]
    fn stream_update_is_acked_false_on_an_encoder_without_a_live_resize_lever() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        // No scale stage, so the answer must be a real rejection rather than an accepted
        // command that changes nothing.
        let (h, display_rx) = display_handle_with((1920, 1080), false);
        mgr.running.insert("s1".to_string(), h);

        let reply = mgr
            .handle_control(
                stream_update("s1", Some(1280), Some(720)),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("rejection still acks");
        assert_eq!(
            ack_error(&reply),
            "display_update_rejected: encoder does not support live resize"
        );
        assert!(
            display_rx.try_recv().is_err(),
            "nothing must reach the runner"
        );
        // The render/scale half of the SAME session is unaffected by the capability.
        let reply = mgr
            .handle_control(
                display_update("s1", Some(1280), Some(720), None),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("acks");
        assert!(matches!(reply, AgentMsg::Ack { ok: true, .. }), "{reply:?}");
    }

    #[test]
    fn stream_update_rejects_a_non_rung_and_a_half_sent_pair() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let (h, display_rx) = display_handle((1920, 1080));
        mgr.running.insert("s1".to_string(), h);

        let reply = mgr
            .handle_control(
                stream_update("s1", Some(1366), Some(768)),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("acks");
        assert!(ack_error(&reply).contains("not a rung"));

        // Both-or-neither.
        let reply = mgr
            .handle_control(
                stream_update("s1", Some(1280), None),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("acks");
        assert!(ack_error(&reply).contains("must be sent together"));

        assert!(
            display_rx.try_recv().is_err(),
            "nothing must reach the runner"
        );
        assert_eq!(
            mgr.running["s1"].display_state.external,
            (1920, 1080),
            "a rejected update must not move the handle's state"
        );
    }

    // Independent axes: a stream step carries ONLY the stream fields, in either
    // direction. The encode-side scale stage downsamples the compositor's launch-size
    // framebuffer to the external rung, so the app never sees a mode change.
    #[test]
    fn a_stream_step_never_rewrites_an_explicit_render_size() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let (h, display_rx) = display_handle((1920, 1080));
        mgr.running.insert("s1".to_string(), h);

        mgr.handle_control(
            display_update("s1", Some(1600), Some(900), None),
            &evt_tx,
            &diagnostic_sender(),
        );
        assert_eq!(
            display_rx.try_recv().unwrap().render_width,
            Some(1600),
            "the render request itself"
        );

        // Step the stream DOWN below the render size: legal, and render-silent.
        let reply = mgr
            .handle_control(
                stream_update("s1", Some(1280), Some(720)),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("acks");
        assert!(matches!(reply, AgentMsg::Ack { ok: true, .. }), "{reply:?}");
        let routed = display_rx.try_recv().unwrap();
        assert_eq!(routed.stream, Some((1280, 720)));
        assert_eq!(
            (routed.render_width, routed.render_height),
            (None, None),
            "an external step must carry no render fields at all"
        );
        let st = mgr.running["s1"].display_state;
        assert_eq!(st.external, (1280, 720));
        assert_eq!(st.render, Some((1600, 900)), "render is untouched");

        // …and back UP: still render-silent, still 1600x900.
        mgr.handle_control(
            stream_update("s1", Some(1920), Some(1080)),
            &evt_tx,
            &diagnostic_sender(),
        );
        let up = display_rx.try_recv().unwrap();
        assert_eq!(up.stream, Some((1920, 1080)));
        assert_eq!((up.render_width, up.render_height), (None, None));
        let st = mgr.running["s1"].display_state;
        assert_eq!(st.external, (1920, 1080));
        assert_eq!(st.render, Some((1600, 900)));
    }

    // The default (`render == None`) case: a stream round trip synthesises nothing, so
    // the compositor is never touched and the mirror stays `None`.
    #[test]
    fn a_stream_round_trip_leaves_the_default_render_alone() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let (h, display_rx) = display_handle((1920, 1080));
        mgr.running.insert("s1".to_string(), h);

        for (w, h_) in [(1280, 720), (1920, 1080)] {
            let reply = mgr
                .handle_control(
                    stream_update("s1", Some(w), Some(h_)),
                    &evt_tx,
                    &diagnostic_sender(),
                )
                .expect("acks");
            assert!(matches!(reply, AgentMsg::Ack { ok: true, .. }), "{reply:?}");
            let routed = display_rx.try_recv().unwrap();
            assert_eq!(routed.stream, Some((w, h_)));
            assert_eq!(
                (routed.render_width, routed.render_height),
                (None, None),
                "no render field may be synthesised at {w}x{h_}"
            );
        }
        let st = mgr.running["s1"].display_state;
        assert_eq!(st.external, (1920, 1080));
        assert_eq!(st.render, None);
    }

    #[test]
    fn console_disable_stops_local_only_sessions_only() {
        // `console_config.enabled=false` must stop every running local-only session —
        // they have no signaling and no session-API presence, so this is the only
        // remote lever. Stream-only sessions are untouched.
        let live_refs =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let mut mgr = SessionManager::new(
            live_refs,
            HealthState::new(),
            Vec::new(),
            Vec::new(),
            String::new(),
            test_image_mgr(),
            test_release_mgr(),
        );
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);

        let (console_h, console_stop) = running_handle(crate::messages::VideoTopology::LocalOnly);
        let (stream_h, stream_stop) = running_handle(crate::messages::VideoTopology::StreamOnly);
        mgr.running.insert("console-sess".to_string(), console_h);
        mgr.running.insert("stream-sess".to_string(), stream_h);

        // Enabled push: nothing stops.
        mgr.handle_control(
            ControlMsg::ConfigUpdate {
                source_policies: None,
                settings_delivery_id: None,
                settings: serde_json::Value::Null,
                console_config: Some(
                    serde_json::from_value(serde_json::json!({ "enabled": true })).unwrap(),
                ),
            },
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(!console_stop.load(Ordering::Relaxed));
        assert!(!stream_stop.load(Ordering::Relaxed));

        // Disable push: the local-only session stops, the stream session doesn't.
        mgr.handle_control(
            ControlMsg::ConfigUpdate {
                source_policies: None,
                settings_delivery_id: None,
                settings: serde_json::Value::Null,
                console_config: Some(
                    serde_json::from_value(serde_json::json!({ "enabled": false })).unwrap(),
                ),
            },
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(console_stop.load(Ordering::Relaxed));
        assert!(!stream_stop.load(Ordering::Relaxed));
    }

    // ── #409: panic containment + heartbeat reconciliation ───────────────────

    fn manager_with_runner(runner: RunnerFn) -> (SessionManager, LiveRefs) {
        let live_refs: LiveRefs = Arc::new(Mutex::new(HashSet::new()));
        let mut mgr = SessionManager::new(
            live_refs.clone(),
            HealthState::new(),
            Vec::new(),
            Vec::new(),
            String::new(),
            test_image_mgr(),
            test_release_mgr(),
        );
        mgr.runner = runner;
        // SessionManager::new seeds these from the process env; pin them so tests stay hermetic.
        mgr.runtime_settings.encoder = crate::session::EncoderChoice::Openh264;
        mgr.runtime_settings.render_node = "software".to_string();
        (mgr, live_refs)
    }

    /// Assign + start a session through the real `handle_control` path.
    fn start_seam_session(
        mgr: &mut SessionManager,
        session_id: &str,
        evt_tx: &mpsc::Sender<(String, SessionEvent)>,
    ) {
        mgr.pending.insert(
            session_id.to_string(),
            PendingAssignment {
                cfg: assignment_config(EncoderChoice::Openh264, "software"),
                assigned_at: Instant::now(),
                preparation: None,
                gpu_index: 0,
                adopt: None,
            },
        );
        mgr.handle_control(
            ControlMsg::SessionStart {
                id: "cmd-1".to_string(),
                session_id: session_id.to_string(),
            },
            evt_tx,
            &diagnostic_sender(),
        );
    }

    /// Bounded `try_recv` poll, never `blocking_recv`: a regression that stops emitting
    /// the terminal event must fail the test, not hang the suite.
    fn recv_event_within(
        rx: &mut mpsc::Receiver<(String, SessionEvent)>,
        within: Duration,
    ) -> Option<(String, SessionEvent)> {
        let deadline = Instant::now() + within;
        loop {
            match rx.try_recv() {
                Ok(v) => return Some(v),
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => return None,
            }
        }
    }

    fn wait_for_finished_thread(mgr: &SessionManager, session_id: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let finished = mgr
                .running
                .get(session_id)
                .and_then(|h| h.thread.as_ref())
                .map(|t| t.is_finished())
                .unwrap_or(false);
            if finished {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "runner thread for {session_id} never finished"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn capable_terminal_waits_for_source_absence_and_preserves_home_refs() {
        let directory = tempfile::tempdir().unwrap();
        let (mut mgr, live_refs) =
            manager_with_runner(Arc::new(|_, _, _, _, _, _, _, _, _, _, _| {}));
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            directory.path().join("ledger"),
        )
        .unwrap();
        assert!(ledger.record_active("held").unwrap());
        mgr.home_cleanup = Some(ledger);
        let clean = Arc::new(AtomicBool::new(false));
        let observed = clean.clone();
        mgr.home_source_retire = Some(Arc::new(move |_| observed.load(Ordering::SeqCst)));
        let (tx, _rx) = mpsc::channel(8);
        start_seam_session(&mut mgr, "held", &tx);
        wait_for_finished_thread(&mgr, "held");
        mgr.running
            .get_mut("held")
            .unwrap()
            .home_refs
            .push("managed-home".into());
        mgr.add_live_refs(&["managed-home".into()]);
        assert!(mgr
            .prove_home_terminal("held", SessionEvent::Failed("runner failed".into()), None)
            .is_none());
        assert!(mgr.running.contains_key("held"));
        assert!(live_refs.lock().unwrap().contains("managed-home"));
        assert_eq!(mgr.home_cleanup.as_ref().unwrap().state("held"), None);
        clean.store(true, Ordering::SeqCst);
        let reports = mgr.reconcile(
            Instant::now(),
            Duration::ZERO,
            Duration::from_secs(60),
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        assert!(
            matches!(reports.as_slice(), [AgentMsg::SessionState { state, .. }] if state == "failed")
        );
        assert!(!mgr.running.contains_key("held"));
        assert!(!live_refs.lock().unwrap().contains("managed-home"));
        assert_eq!(
            mgr.home_cleanup.as_ref().unwrap().state("held"),
            Some(crate::home_cleanup::TerminalKind::Failed)
        );
    }

    #[test]
    fn repeated_stop_retires_a_lost_assign_before_terminal_and_blocks_reuse() {
        let directory = tempfile::tempdir().unwrap();
        let mut mgr = manager_with(Vec::new());
        mgr.home_cleanup = Some(
            crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
                directory.path().join("ledger"),
            )
            .unwrap(),
        );
        let (tx, _rx) = mpsc::channel(8);
        for _ in 0..2 {
            let ack = mgr.handle_control(
                ControlMsg::SessionStop {
                    id: "stop".into(),
                    session_id: "lost-assign".into(),
                    reason: "error".into(),
                },
                &tx,
                &diagnostic_sender(),
            );
            assert!(matches!(ack, Some(AgentMsg::Ack { ok: true, .. })));
            assert!(matches!(mgr.home_cleanup_reports.pop(),
                Some(AgentMsg::SessionState { state, .. }) if state == "stopped"));
            assert_eq!(
                mgr.home_cleanup.as_ref().unwrap().state("lost-assign"),
                Some(crate::home_cleanup::TerminalKind::Stopped)
            );
        }
        let refused = mgr.handle_control(
            session_assign_msg("lost-assign", 0),
            &tx,
            &diagnostic_sender(),
        );
        assert!(matches!(refused, Some(AgentMsg::Ack { ok: false, .. })));
    }

    #[test]
    fn verified_assignment_preparation_requires_a_local_image_at_launch() {
        use std::io::{Read, Write};
        let directory = tempfile::tempdir().unwrap();
        let socket_path = directory.path().join("engine.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let engine = std::thread::spawn(move || {
            for (path, body) in [
                (
                    "/version",
                    r#"{"Version":"28.0.0","ApiVersion":"1.48","MinAPIVersion":"1.40"}"#,
                ),
                (
                    "/v1.48/images/test/json",
                    r#"{"Id":"sha256:fixture","Size":100}"#,
                ),
            ] {
                let until = Instant::now() + Duration::from_secs(3);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < until =>
                        {
                            std::thread::sleep(Duration::from_millis(5))
                        }
                        Err(e) => panic!("image preparation did not inspect: {e}"),
                    }
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                assert!(
                    String::from_utf8_lossy(&request).starts_with(&format!("GET {path} HTTP/1.1"))
                );
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let mut runtime_config = crate::runtime::RuntimeConfig::unix(socket_path);
        runtime_config.image_state_path = Some(directory.path().join("operations"));
        let runtime = crate::runtime::RuntimeClient::new(runtime_config).unwrap();
        let observed = Arc::new(AtomicBool::new(false));
        let result = observed.clone();
        let (mut mgr, _refs) =
            manager_with_runner(Arc::new(move |_, cfg, _, _, _, _, _, _, _, _, _| {
                result.store(cfg.container.unwrap().require_local_image, Ordering::SeqCst);
            }));
        let mut cfg = assignment_config(EncoderChoice::Openh264, "software");
        cfg.container = Some(ContainerSpec {
            image: "test".into(),
            ..Default::default()
        });
        mgr.pending.insert(
            "prepared".into(),
            PendingAssignment {
                cfg,
                assigned_at: Instant::now(),
                preparation: Some(runtime.ensure_image("test", Duration::from_secs(2))),
                gpu_index: 0,
                adopt: None,
            },
        );
        let (tx, _rx) = mpsc::channel(8);
        mgr.handle_control(
            ControlMsg::SessionStart {
                id: "start".into(),
                session_id: "prepared".into(),
            },
            &tx,
            &diagnostic_sender(),
        );
        wait_for_finished_thread(&mgr, "prepared");
        engine.join().unwrap();
        assert!(
            observed.load(Ordering::SeqCst),
            "prepared assignment could implicitly pull through CLI"
        );
    }

    /// A runtime client with one slot, held for `hold`, and an engine that has the
    /// image: what a launch sees when its preparation is refused for lack of a slot.
    fn one_slot_runtime(
        hold: Duration,
    ) -> (
        tempfile::TempDir,
        crate::runtime::RuntimeClient,
        crate::runtime::Operation<()>,
    ) {
        use std::io::{Read, Write};
        let directory = tempfile::tempdir().unwrap();
        let socket_path = directory.path().join("engine.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        std::thread::spawn(move || {
            // Every request is answered; the client's own calls decide how many arrive.
            while let Ok((mut socket, _)) = listener.accept() {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    if socket.read_exact(&mut byte).is_err() {
                        break;
                    }
                    request.push(byte[0]);
                }
                let body = if String::from_utf8_lossy(&request).contains("/version") {
                    r#"{"Version":"28.0.0","ApiVersion":"1.48","MinAPIVersion":"1.40"}"#
                } else {
                    r#"{"Id":"sha256:fixture","Size":100}"#
                };
                let _ = write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let mut config = crate::runtime::RuntimeConfig::unix(socket_path);
        config.image_state_path = Some(directory.path().join("operations"));
        config.max_in_flight = 1;
        let runtime = crate::runtime::RuntimeClient::new(config).unwrap();
        let holder = runtime.submit_owned(
            async move {
                tokio::time::sleep(hold).await;
                Ok(())
            },
            Duration::from_secs(60),
            false,
        );
        (directory, runtime, holder)
    }

    #[test]
    fn a_launch_refused_a_slot_waits_for_one_and_prepares_its_image() {
        let (_dir, runtime, _holder) = one_slot_runtime(Duration::from_millis(300));
        let first = runtime.ensure_image("test", Duration::from_secs(5));
        let mut resubmitted = 0;
        let image = await_image_preparation(
            "s",
            first,
            || {
                resubmitted += 1;
                Ok(runtime.ensure_image("test", Duration::from_secs(5)))
            },
            &AtomicBool::new(false),
            &crate::session::teardown::RetryBudget::new(Duration::from_secs(5)),
            Duration::from_millis(20),
        )
        .unwrap();
        assert_eq!(image.id, "sha256:fixture");
        assert!(resubmitted >= 1);
    }

    #[test]
    fn a_launch_that_is_never_given_a_slot_fails_busy_when_the_budget_is_spent() {
        let (_dir, runtime, _holder) = one_slot_runtime(Duration::from_secs(60));
        let first = runtime.ensure_image("test", Duration::from_secs(5));
        let mut resubmitted = 0;
        let started = Instant::now();
        let error = await_image_preparation(
            "s",
            first,
            || {
                resubmitted += 1;
                Ok(runtime.ensure_image("test", Duration::from_secs(5)))
            },
            &AtomicBool::new(false),
            &crate::session::teardown::RetryBudget::new(Duration::from_millis(300)),
            Duration::from_millis(20),
        )
        .unwrap_err();
        assert_eq!(error.kind, crate::runtime::ErrorKind::Busy);
        assert!(resubmitted >= 2, "resubmitted {resubmitted} times");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_cancelled_launch_stops_waiting_for_a_slot_at_once() {
        let (_dir, runtime, _holder) = one_slot_runtime(Duration::from_secs(60));
        let first = runtime.ensure_image("test", Duration::from_secs(5));
        let stop = Arc::new(AtomicBool::new(false));
        let stopper = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            stopper.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let error = await_image_preparation(
            "s",
            first,
            || Ok(runtime.ensure_image("test", Duration::from_secs(5))),
            &stop,
            &crate::session::teardown::RetryBudget::new(Duration::from_secs(30)),
            Duration::from_millis(20),
        )
        .unwrap_err();
        assert_eq!(error.kind, crate::runtime::ErrorKind::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn image_preparation_failure_prevents_the_session_runner_from_launching() {
        let called = Arc::new(AtomicBool::new(false));
        let observed = called.clone();
        let (mut mgr, _refs) =
            manager_with_runner(Arc::new(move |_, _, _, _, _, _, _, _, _, _, _| {
                observed.store(true, Ordering::SeqCst);
            }));
        let directory = tempfile::tempdir().unwrap();
        let runtime = crate::runtime::RuntimeClient::new(crate::runtime::RuntimeConfig::unix(
            directory.path().join("missing.sock"),
        ))
        .unwrap();
        mgr.pending.insert(
            "preparing".into(),
            PendingAssignment {
                cfg: assignment_config(EncoderChoice::Openh264, "software"),
                assigned_at: Instant::now(),
                preparation: Some(runtime.ensure_image("test", Duration::from_secs(2))),
                gpu_index: 0,
                adopt: None,
            },
        );
        let (tx, mut rx) = mpsc::channel(8);
        mgr.handle_control(
            ControlMsg::SessionStart {
                id: "start".into(),
                session_id: "preparing".into(),
            },
            &tx,
            &diagnostic_sender(),
        );
        let event = recv_event_within(&mut rx, Duration::from_secs(3));
        wait_for_finished_thread(&mgr, "preparing");
        assert!(!called.load(Ordering::SeqCst));
        assert!(
            matches!(event,Some((_,SessionEvent::Failed(message))) if message.contains("image preparation failed"))
        );
    }

    /// #267: an unnamed thread keeps its creator's kernel name, so a crash in the runner
    /// read as a tokio worker's.
    #[test]
    fn the_session_runner_thread_has_a_name_of_its_own() {
        let (name_tx, name_rx) = std::sync::mpsc::channel();
        let name_tx = Mutex::new(name_tx);
        let (mut mgr, _live_refs) = manager_with_runner(Arc::new(
            move |_sid,
                  _cfg,
                  _evt,
                  _diag,
                  _stop,
                  _sig,
                  _swap,
                  _display,
                  _capture,
                  _metrics,
                  _adopt| {
                let name = std::thread::current().name().map(str::to_string);
                let _ = name_tx.lock().unwrap().send(name);
            },
        ));
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(8);
        start_seam_session(&mut mgr, "named", &evt_tx);
        assert_eq!(
            name_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Some("quasar-session".to_string())
        );
    }

    /// #267: a plugin's init must not run beside a live compositor, so nothing is
    /// preloaded while a session is held, whatever the registry holds.
    #[test]
    fn no_encoder_is_preloaded_while_a_session_is_held() {
        gstreamer::init().unwrap();
        let (mut mgr, _live_refs) = manager_with_runner(Arc::new(
            |_sid, _cfg, _evt, _diag, _stop, _sig, _swap, _display, _capture, _metrics, _adopt| {},
        ));
        mgr.runtime_settings.encoder = EncoderChoice::Openh264;
        mgr.host_codec_report = Some(HostCodecReport::default());
        let idle = mgr.encoders_to_preload(&mgr.codec_stack());
        if crate::session::pipeline::elements_or_skip(&["openh264enc"]) {
            assert_eq!(
                idle,
                ["openh264enc"],
                "an idle agent preloads what it would build"
            );
        }
        let no_registry = CodecStack {
            registry: false,
            ..mgr.codec_stack()
        };
        assert!(
            mgr.encoders_to_preload(&no_registry).is_empty(),
            "no registry, nothing to resolve"
        );

        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(8);
        start_seam_session(&mut mgr, "live", &evt_tx);
        assert_eq!(mgr.running.len(), 1, "setup: one running session");
        assert!(mgr.encoders_to_preload(&mgr.codec_stack()).is_empty());
    }

    /// #128: a new connection must not disturb the sessions the agent carried
    /// across the outage, and must drop the assignments it did not.
    #[test]
    fn begin_connection_clears_pending_but_keeps_running_sessions() {
        // A runner that returns immediately. The handle stays in `running` until
        // the event loop reconciles it, which this test never runs, so the map is
        // still populated for the assertion. Deliberately NOT a sleeping runner:
        // that leaks a live thread for the rest of the suite and it takes the
        // agent's exclusive container-ownership lease with it, which fails an
        // unrelated test.
        let (mut mgr, _live_refs) = manager_with_runner(Arc::new(
            |_sid, _cfg, _evt, _diag, _stop, _sig, _swap, _display, _capture, _metrics, _adopt| {},
        ));
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(8);
        start_seam_session(&mut mgr, "survivor", &evt_tx);
        assert_eq!(mgr.running.len(), 1, "setup: one running session");

        // An assignment that never received its session_start.
        mgr.pending.insert(
            "orphan".to_string(),
            PendingAssignment {
                cfg: assignment_config(EncoderChoice::Openh264, "software"),
                assigned_at: Instant::now(),
                preparation: None,
                gpu_index: 0,
                adopt: None,
            },
        );
        assert_eq!(mgr.pending.len(), 1, "setup: one pending assignment");

        mgr.begin_connection(Vec::new(), Vec::new());

        assert!(
            mgr.running.contains_key("survivor"),
            "a running session must survive the reconnect: that is the whole point of #128"
        );
        assert!(
            mgr.pending.is_empty(),
            "a pending assignment belongs to the old connection; the control plane re-drives it"
        );
    }

    /// #128: the grace window is a knob, and 0 restores the old stop-on-drop
    /// behaviour rather than meaning "no wait at all by accident".
    #[test]
    fn session_grace_reads_its_knob() {
        assert_eq!(
            session_grace_from(None),
            Duration::from_secs(DEFAULT_SESSION_GRACE_SECS)
        );

        assert_eq!(session_grace_from(Some("5")), Duration::from_secs(5));

        assert!(
            session_grace_from(Some("0")).is_zero(),
            "0 must disable the hold"
        );

        // Garbage falls back rather than disabling the hold silently.
        assert_eq!(
            session_grace_from(Some("not-a-number")),
            Duration::from_secs(DEFAULT_SESSION_GRACE_SECS)
        );
    }

    /// A panicking runner must produce a terminal `Failed` carrying the panic payload.
    /// Without `catch_unwind` the thread dies silently and the slot leaks for the life
    /// of the connection.
    #[test]
    fn panicking_runner_emits_failed_with_the_panic_payload() {
        let (mut mgr, live_refs) = manager_with_runner(Arc::new(
            |_sid, _cfg, _evt, _diag, _stop, _sig, _swap, _display, _capture, _metrics, _adopt| {
                panic!("set_property on an absent element property")
            },
        ));
        let (evt_tx, mut evt_rx) = mpsc::channel::<(String, SessionEvent)>(8);
        start_seam_session(&mut mgr, "panic-sess", &evt_tx);
        mgr.running
            .get_mut("panic-sess")
            .unwrap()
            .home_refs
            .push("home-panic".to_string());
        mgr.add_live_refs(&["home-panic".to_string()]);

        let (sid, event) = recv_event_within(&mut evt_rx, Duration::from_secs(5))
            .expect("a panicking runner must still emit a terminal event");
        assert_eq!(sid, "panic-sess");
        let reason = match &event {
            SessionEvent::Failed(reason) => reason.clone(),
            other => panic!("expected Failed, got {other:?}"),
        };
        assert!(
            reason.contains("panicked") && reason.contains("absent element property"),
            "the panic payload must reach the control plane: {reason}"
        );

        let msg = mgr.on_event(&sid, event);
        match msg {
            AgentMsg::SessionState { state, .. } => assert_eq!(state, "failed"),
            other => panic!("expected session_state, got {other:?}"),
        }
        assert!(mgr.running.is_empty(), "the session slot must be released");
        assert!(
            live_refs.lock().unwrap().is_empty(),
            "live_refs must be released or the #175 GC reaper stays blocked on this home"
        );
    }

    /// The backstop: a runner that ends emitting nothing at all must be reaped by the
    /// sweep, but only after the grace window.
    #[test]
    fn reconcile_reaps_a_runner_that_ended_without_a_terminal_event() {
        let (mut mgr, live_refs) = manager_with_runner(Arc::new(
            |_sid, _cfg, _evt, _diag, _stop, _sig, _swap, _display, _capture, _metrics, _adopt| {},
        ));
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(8);
        start_seam_session(&mut mgr, "ghost-sess", &evt_tx);
        mgr.running
            .get_mut("ghost-sess")
            .unwrap()
            .home_refs
            .push("home-ghost".to_string());
        mgr.add_live_refs(&["home-ghost".to_string()]);
        wait_for_finished_thread(&mgr, "ghost-sess");

        // Finished but within the grace window: the normal terminal path finishes its
        // thread just before the loop drains the event and must not be reaped from
        // under it.
        let first = mgr.reconcile(
            Instant::now(),
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        assert!(first.is_empty(), "the grace window must protect the race");
        assert!(mgr.running.contains_key("ghost-sess"));

        // Past the grace: reaped, with a terminal state for the control plane.
        let second = mgr.reconcile(
            Instant::now(),
            Duration::ZERO,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        assert_eq!(second.len(), 1);
        match &second[0] {
            AgentMsg::SessionState {
                session_id,
                state,
                error,
                ..
            } => {
                assert_eq!(session_id, "ghost-sess");
                assert_eq!(state, "failed");
                assert!(error.is_some());
            }
            other => panic!("expected session_state, got {other:?}"),
        }
        assert_eq!(
            mgr.undelivered_proofs().len(),
            1,
            "kept until its send succeeds"
        );
        assert!(mgr.running.is_empty());
        assert!(live_refs.lock().unwrap().is_empty());
    }

    /// A live runner must never be reaped, however many sweeps run.
    #[test]
    fn reconcile_leaves_a_live_runner_alone() {
        let hold = Arc::new(AtomicBool::new(false));
        let hold2 = hold.clone();
        let (mut mgr, _live_refs) = manager_with_runner(Arc::new(
            move |_sid,
                  _cfg,
                  _evt,
                  _diag,
                  _stop,
                  _sig,
                  _swap,
                  _display,
                  _capture,
                  _metrics,
                  _adopt| {
                while !hold2.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            },
        ));
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(8);
        start_seam_session(&mut mgr, "live-sess", &evt_tx);
        for _ in 0..3 {
            assert!(mgr
                .reconcile(
                    Instant::now(),
                    Duration::ZERO,
                    PENDING_ASSIGNMENT_TTL,
                    &mpsc::channel(8).0,
                    &diagnostic_sender()
                )
                .is_empty());
        }
        assert!(mgr.running.contains_key("live-sess"));
        hold.store(true, Ordering::Relaxed);
    }

    /// agent-api.md, amendment 124: past the bound the sweep stops the containers of a
    /// teardown whose runner is stuck, and reports nothing while that runner still goes.
    #[test]
    fn an_overdue_teardown_has_its_containers_stopped_and_stays_listed() {
        let hold = Arc::new(AtomicBool::new(false));
        let hold2 = hold.clone();
        let entered = Arc::new(AtomicBool::new(false));
        let entered2 = entered.clone();
        let (mut mgr, _live_refs) = manager_with_runner(Arc::new(
            move |_sid,
                  _cfg,
                  _evt,
                  _diag,
                  _stop,
                  _sig,
                  _swap,
                  _display,
                  _capture,
                  _metrics,
                  _adopt| {
                entered2.store(true, Ordering::Relaxed);
                // Stuck in a step no stop flag reaches.
                while !hold2.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            },
        ));
        let forced = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = forced.clone();
        mgr.home_source_retire = Some(Arc::new(move |id: &str| {
            seen.lock().unwrap().push(id.to_string());
            true
        }));
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(8);
        start_seam_session(&mut mgr, "stuck-sess", &evt_tx);
        // A stop that lands before the runner is entered ends its thread at once.
        let until = Instant::now() + Duration::from_secs(5);
        while !entered.load(Ordering::Relaxed) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(entered.load(Ordering::Relaxed), "the runner never started");
        let reply = mgr.handle_control(
            ControlMsg::SessionStop {
                id: "stop".into(),
                session_id: "stuck-sess".into(),
                reason: "user".into(),
            },
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(matches!(reply, Some(AgentMsg::Ack { ok: true, .. })));
        let asked = Instant::now();
        std::thread::sleep(Duration::from_millis(10));
        let bound = crate::session::teardown::TEARDOWN_BOUND;
        assert!(
            crate::session::teardown::deadline("stuck-sess") <= asked + bound,
            "session_stop did not start the deadline"
        );
        let sweep = |mgr: &mut SessionManager, after: Duration| {
            mgr.reconcile(
                Instant::now() + after,
                RUNNER_REAP_GRACE,
                PENDING_ASSIGNMENT_TTL,
                &mpsc::channel(8).0,
                &diagnostic_sender(),
            )
        };

        assert!(sweep(&mut mgr, bound - Duration::from_secs(5)).is_empty());
        assert!(
            forced.lock().unwrap().is_empty(),
            "containers were forced inside the bound"
        );

        let reported = sweep(&mut mgr, bound + Duration::from_secs(1));
        assert!(
            reported.is_empty(),
            "a terminal was reported for a runner still going: {reported:?}"
        );
        let until = Instant::now() + Duration::from_secs(5);
        while forced.lock().unwrap().is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*forced.lock().unwrap(), vec!["stuck-sess".to_string()]);
        assert!(
            mgr.running_ids().contains(&"stuck-sess".to_string()),
            "the heartbeat must still list a session whose runner has not finished"
        );
        hold.store(true, Ordering::Relaxed);
    }

    /// A stop the agent decides itself gets no `session_stop`: the sweep starts its
    /// deadline. Dropping the handle forgets the deadline with it.
    #[test]
    fn a_stop_the_agent_decided_starts_its_deadline_at_the_sweep_and_ends_it_with_the_handle() {
        let hold = Arc::new(AtomicBool::new(false));
        let hold2 = hold.clone();
        let (mut mgr, _live_refs) = manager_with_runner(Arc::new(
            move |_sid,
                  _cfg,
                  _evt,
                  _diag,
                  _stop,
                  _sig,
                  _swap,
                  _display,
                  _capture,
                  _metrics,
                  _adopt| {
                while !hold2.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            },
        ));
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(8);
        start_seam_session(&mut mgr, "self-stop", &evt_tx);
        mgr.running["self-stop"].stop.store(true, Ordering::Relaxed);
        mgr.reconcile(
            Instant::now(),
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        let swept = Instant::now();
        std::thread::sleep(Duration::from_millis(10));
        let first = crate::session::teardown::deadline("self-stop");
        assert!(
            first <= swept + crate::session::teardown::TEARDOWN_BOUND,
            "the sweep did not start the deadline of a stop the agent decided"
        );

        mgr.drop_running("self-stop");
        assert!(
            crate::session::teardown::deadline("self-stop") > first,
            "the dropped handle's deadline was kept"
        );
        crate::session::teardown::forget("self-stop");
        hold.store(true, Ordering::Relaxed);
    }

    /// An assign past the control plane's `assignAckTimeout` (which fails the session
    /// WITHOUT dispatching a stop) otherwise pins a full `SessionConfig` for the
    /// connection's lifetime.
    #[test]
    fn reconcile_ages_out_an_orphaned_pending_assignment() {
        let (mut mgr, _live_refs) = manager_with_runner(default_runner());
        mgr.pending.insert(
            "orphan-sess".to_string(),
            PendingAssignment {
                cfg: assignment_config(EncoderChoice::Openh264, "software"),
                assigned_at: Instant::now(),
                preparation: None,
                gpu_index: 0,
                adopt: None,
            },
        );
        mgr.reconcile(
            Instant::now(),
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        assert_eq!(
            mgr.pending.len(),
            1,
            "a fresh assignment must survive the sweep"
        );
        mgr.reconcile(
            Instant::now(),
            RUNNER_REAP_GRACE,
            Duration::ZERO,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        assert!(mgr.pending.is_empty(), "an aged-out assignment is dropped");
    }

    // ── session_capture dispatch ─────────────────────────────────────────────

    /// A handle whose capture receiver the caller keeps alive — the shared
    /// `running_handle` drops its receivers, which makes every send fail.
    fn capture_handle(
        topology: crate::messages::VideoTopology,
    ) -> (RunningHandle, std::sync::mpsc::Receiver<CaptureRequest>) {
        let (sig_tx, _sig_rx) = std::sync::mpsc::channel();
        let (swap_tx, _swap_rx) = std::sync::mpsc::channel();
        let (display_tx, _display_rx) = std::sync::mpsc::channel();
        let (capture_tx, capture_rx) = std::sync::mpsc::channel();
        (
            RunningHandle {
                stop: Arc::new(AtomicBool::new(false)),
                sig: sig_tx,
                swap: swap_tx,
                display: display_tx,
                capture: capture_tx,
                capture_slot: CaptureSlot::new(),
                display_state: crate::session::runner::SessionDisplayState::new((1920, 1080), true),
                metrics: Arc::new(SessionMetrics::new("off", 60)),
                home_refs: Vec::new(),
                video_topology: topology,
                thread: None,
                finished_seen_at: None,
                gpu_index: 0,
                codec: crate::session::Codec::H264,
                reached_running: true,
                pending_home_terminal: None,
                pending_home_terminal_retry: None,
                adopt: std::sync::mpsc::channel().0,
                kind: None,
                held: None,
                runtime_id: String::new(),
                adopted: Vec::new(),
                swapping: false,
                stream: StreamParams::default(),
                region_env: BTreeMap::new(),
                swap_region_env: None,
                compat_tools: Vec::new(),
                built: (1920, 1080, 60),
                restreaming: None,
                webtransport: false,
                exited: Arc::new(AtomicBool::new(false)),
                home_released: Arc::new(AtomicBool::new(false)),
                proof_gate: None,
                parked_report: None,
                lifecycle: crate::session::lifecycle::Tracker::new(None),
            },
            capture_rx,
        )
    }

    fn session_capture(session_id: &str, kind: &str) -> ControlMsg {
        serde_json::from_value(serde_json::json!({
            "type": "session_capture",
            "id": "cmd-1",
            "session_id": session_id,
            "capture_id": "cap-1",
            "kind": kind,
            "budget": { "max_bytes": 262144, "max_ms": 10000 }
        }))
        .expect("a well-formed session_capture")
    }

    fn nack_error(reply: &AgentMsg) -> String {
        match reply {
            AgentMsg::Ack {
                ok: false,
                error: Some(e),
                ..
            } => e.clone(),
            other => panic!("expected a nack, got {other:?}"),
        }
    }

    #[test]
    fn capture_routes_to_the_runner_and_acks_true() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let (h, capture_rx) = capture_handle(crate::messages::VideoTopology::StreamOnly);
        mgr.running.insert("s1".to_string(), h);

        let reply = mgr
            .handle_control(
                session_capture("s1", "pipeline_dot"),
                &evt_tx,
                &diagnostic_sender(),
            )
            .expect("session_capture always acks");
        assert!(matches!(reply, AgentMsg::Ack { ok: true, .. }), "{reply:?}");

        let routed = capture_rx
            .try_recv()
            .expect("the request reached the runner");
        assert_eq!(routed.capture_id, "cap-1");
        assert_eq!(routed.kind, crate::messages::CaptureKind::PipelineDot);
        assert_eq!(routed.budget.max_bytes, 262_144);
        assert_eq!(routed.budget.max_ms, 10_000);
        assert!(
            routed.slot.is_busy(),
            "the ack reserved the slot, so the runner receives it already held"
        );
    }

    /// `ok:true` means ARMED: nothing changes at ack time and no result rides the ack —
    /// the `diag.*` trace event carries it later.
    #[test]
    fn capture_is_single_flight_and_the_second_is_acked_busy() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let (h, capture_rx) = capture_handle(crate::messages::VideoTopology::StreamOnly);
        mgr.running.insert("s1".to_string(), h);

        let first = mgr
            .handle_control(
                session_capture("s1", "burst_stats"),
                &evt_tx,
                &diagnostic_sender(),
            )
            .unwrap();
        assert!(matches!(first, AgentMsg::Ack { ok: true, .. }));

        let second = mgr
            .handle_control(
                session_capture("s1", "pipeline_dot"),
                &evt_tx,
                &diagnostic_sender(),
            )
            .unwrap();
        assert_eq!(nack_error(&second), "busy");
        assert!(capture_rx.try_recv().is_ok(), "the first one was routed");
        assert!(
            capture_rx.try_recv().is_err(),
            "a refused capture must never be queued behind the running one"
        );
    }

    #[test]
    fn capture_for_an_unknown_kind_acks_unknown_kind_and_routes_nothing() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let (h, capture_rx) = capture_handle(crate::messages::VideoTopology::StreamOnly);
        let slot = h.capture_slot.clone();
        mgr.running.insert("s1".to_string(), h);

        let reply = mgr
            .handle_control(
                session_capture("s1", "bitstream_dump"),
                &evt_tx,
                &diagnostic_sender(),
            )
            .unwrap();
        assert_eq!(nack_error(&reply), "unknown_kind");
        assert!(capture_rx.try_recv().is_err());
        assert!(
            !slot.is_busy(),
            "a refused capture must leave the session capturable"
        );
    }

    /// A local-only session has no encode pipeline, so every kind is `unsupported`.
    #[test]
    fn capture_on_a_local_only_session_acks_unsupported() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let (h, capture_rx) = capture_handle(crate::messages::VideoTopology::LocalOnly);
        mgr.running.insert("s1".to_string(), h);

        let reply = mgr
            .handle_control(
                session_capture("s1", "encoder_props"),
                &evt_tx,
                &diagnostic_sender(),
            )
            .unwrap();
        assert_eq!(nack_error(&reply), "unsupported");
        assert!(capture_rx.try_recv().is_err());
    }

    #[test]
    fn capture_for_a_session_that_is_not_running_acks_no_such_session() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);

        let reply = mgr
            .handle_control(
                session_capture("nope", "pipeline_dot"),
                &evt_tx,
                &diagnostic_sender(),
            )
            .unwrap();
        assert_eq!(nack_error(&reply), "no_such_session");
    }

    /// A runner that died between the topology read and the send must hand the slot
    /// back, or the session is permanently `busy`.
    #[test]
    fn capture_with_a_dead_runner_acks_and_returns_the_slot() {
        let mut mgr = manager_with(Vec::new());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let (h, capture_rx) = capture_handle(crate::messages::VideoTopology::StreamOnly);
        let slot = h.capture_slot.clone();
        mgr.running.insert("s1".to_string(), h);
        drop(capture_rx);

        let reply = mgr
            .handle_control(
                session_capture("s1", "pipeline_dot"),
                &evt_tx,
                &diagnostic_sender(),
            )
            .unwrap();
        assert_eq!(nack_error(&reply), "no_such_session");
        assert!(
            !slot.is_busy(),
            "the slot must not leak on a failed hand-off"
        );
    }

    /// #530: locks in the tokio fact the bug rests on — `recv()` on a channel whose
    /// senders are all dropped resolves `Ready(None)` on every poll, never `Pending`.
    /// That made `gpu_fault_rx` a ~99%-of-one-core busy spin on every production host.
    /// If a tokio upgrade ever parks instead, this fails and flags that
    /// `recv_or_disabled` is no longer load-bearing.
    #[tokio::test]
    async fn closed_channel_recv_never_yields_pending() {
        let (tx, mut rx) = mpsc::channel::<()>(1);
        drop(tx);
        const BUDGET: usize = 1000;
        let start = std::time::Instant::now();
        for _ in 0..BUDGET {
            assert_eq!(rx.recv().await, None);
        }
        // 1000 immediately-ready polls take microseconds; the 50 ms bound only rules
        // out an accidental await point, not scheduling noise.
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "closed-channel recv() no longer resolves instantly — the #530 spin \
             mechanism assumption changed; revisit recv_or_disabled's need"
        );
    }

    /// Once an arm built on `recv_or_disabled` sees `Ready(None)` and the caller nulls
    /// its `Option`, it must contribute exactly one resolution to the loop's whole
    /// lifetime. Under a paused clock (virtual time advances only when every polled
    /// future is `Pending`), a regression that re-spins the arm hangs this test.
    #[tokio::test(start_paused = true)]
    async fn select_arm_disables_and_never_refires_after_close() {
        let (tx, rx) = mpsc::channel::<u32>(1);
        drop(tx); // gpu_kmsg::spawn's default path: the only sender is gone
        let mut rx = Some(rx);
        let mut resolutions = 0u32;
        let mut ticks = 0u32;
        let mut ticker = tokio::time::interval(Duration::from_millis(1));
        while ticks < 200 {
            tokio::select! {
                v = recv_or_disabled(&mut rx) => {
                    resolutions += 1;
                    if v.is_none() {
                        rx = None;
                    }
                }
                _ = ticker.tick() => {
                    ticks += 1;
                }
            }
        }
        assert_eq!(
            resolutions, 1,
            "the closed-channel arm resolved more than once — it is being \
             re-polled instead of staying disabled, i.e. it is spinning (#530)"
        );
    }

    /// Same proof, unbounded-channel variant (`gpu_fault_rx`'s actual type).
    #[tokio::test(start_paused = true)]
    async fn select_arm_disables_and_never_refires_after_close_unbounded() {
        let (tx, rx) = mpsc::unbounded_channel::<u32>();
        drop(tx);
        let mut rx = Some(rx);
        let mut resolutions = 0u32;
        let mut ticks = 0u32;
        let mut ticker = tokio::time::interval(Duration::from_millis(1));
        while ticks < 200 {
            tokio::select! {
                v = recv_or_disabled_unbounded(&mut rx) => {
                    resolutions += 1;
                    if v.is_none() {
                        rx = None;
                    }
                }
                _ = ticker.tick() => {
                    ticks += 1;
                }
            }
        }
        assert_eq!(
            resolutions, 1,
            "the closed-channel arm resolved more than once — it is being \
             re-polled instead of staying disabled, i.e. it is spinning (#530)"
        );
    }

    fn session_assign_msg(session_id: &str, gpu_index: i32) -> ControlMsg {
        serde_json::from_value(serde_json::json!({
            "type": "session_assign",
            "id": "c1",
            "session_id": session_id,
            "gpu_index": gpu_index,
            "stream": {"width": 1920, "height": 1080, "fps": 60,
                "bitrate_kbps": 15000, "h264_profile": "constrained-baseline"}
        }))
        .unwrap()
    }

    async fn next_probe_event(
        rx: &mut mpsc::UnboundedReceiver<crate::host_probe::decision::Event>,
    ) -> crate::host_probe::decision::Event {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("no probe event")
            .expect("probe handle's forwarding task ended")
    }

    #[tokio::test]
    async fn a_session_assign_sends_launch_arrived_and_a_rejection_corrects_the_live_set() {
        use crate::host_probe::decision::Event;
        use crate::host_probe::orchestrator::ProbeHandle;

        let (mut mgr, _live_refs) = manager_with_runner(default_runner());
        let (handle, mut rx) = ProbeHandle::detached();
        mgr.probe_handle = Some(handle);
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);

        // gpu_index 9 is absent from this manager's (empty) inventory, so
        // `bind_assignment` rejects it — after `abort_any_warmup`/`launch_arrived`,
        // which is the point: a probe must be told the GPU is wanted before the
        // config below can possibly fail.
        let reply = mgr.handle_control(
            session_assign_msg("rejected", 9),
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(matches!(reply, Some(AgentMsg::Ack { ok: false, .. })));

        assert_eq!(
            next_probe_event(&mut rx).await,
            Event::LaunchArrived { gpu: 9 }
        );
        match next_probe_event(&mut rx).await {
            Event::SessionsChanged { live_gpus, .. } => {
                assert!(
                    !live_gpus.contains(&9),
                    "a rejected assign must not leave the GPU marked live: {live_gpus:?}"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_accepted_assign_marks_its_gpu_live() {
        use crate::host_probe::decision::Event;
        use crate::host_probe::orchestrator::ProbeHandle;
        use crate::messages::GpuCapacity;

        let (mut mgr, _live_refs) = manager_with_runner(default_runner());
        mgr.gpu_inventory = vec![GpuCapacity {
            index: 0,
            vendor: "software".into(),
            model: "test".into(),
            vram_mb_total: 0,
            encode_slots_total: 0,
            render_node: None,
            device_path: None,
            driver_identity: None,
            codecs: None,
            vulkan_encode_excluded: false,
        }];
        let (handle, mut rx) = ProbeHandle::detached();
        mgr.probe_handle = Some(handle);
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);

        // openh264 (this manager's default) never needs a render node, so
        // `bind_assignment` accepts GPU 0 with no further configuration.
        let reply = mgr.handle_control(
            session_assign_msg("accepted", 0),
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(matches!(reply, Some(AgentMsg::Ack { ok: true, .. })));

        assert_eq!(
            next_probe_event(&mut rx).await,
            Event::LaunchArrived { gpu: 0 }
        );
        match next_probe_event(&mut rx).await {
            Event::SessionsChanged { live_gpus, .. } => {
                assert!(live_gpus.contains(&0), "{live_gpus:?}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn probe_inputs_lists_every_gpu_and_reacts_only_to_media_relevant_settings() {
        let (mut mgr, _live_refs) = manager_with_runner(default_runner());
        mgr.gpu_inventory = vec![
            crate::messages::GpuCapacity {
                index: 0,
                vendor: "amd".into(),
                model: "test".into(),
                vram_mb_total: 0,
                encode_slots_total: 0,
                render_node: Some("/dev/dri/renderD128".into()),
                device_path: None,
                driver_identity: Some("amd:1.2.3".into()),
                codecs: None,
                vulkan_encode_excluded: false,
            },
            crate::messages::GpuCapacity {
                index: 1,
                vendor: "amd".into(),
                model: "test2".into(),
                vram_mb_total: 0,
                encode_slots_total: 0,
                render_node: Some("/dev/dri/renderD129".into()),
                device_path: None,
                driver_identity: Some("amd:1.2.3".into()),
                codecs: None,
                vulkan_encode_excluded: false,
            },
        ];
        mgr.agent_image_identity = "sha256:agent".into();
        let inputs = probe_inputs(&mgr);
        assert_eq!(inputs.agent_image, "sha256:agent");
        assert_eq!(inputs.gpus.len(), 2);
        assert!(
            inputs.codecs.is_empty(),
            "no registry (gst::init never succeeded), no codec probes"
        );

        // #301: codec-probe targets come from each GPU's OWN registry plan, not a
        // host-wide set — GPU 0 and GPU 1 get different plans here to prove it.
        mgr.host_codec_report = Some(HostCodecReport::default());
        mgr.codec_layers = CodecLayers {
            plan: |_, node| match node {
                "/dev/dri/renderD128" => BTreeSet::from([Codec::H264, Codec::H265, Codec::Av1]),
                "/dev/dri/renderD129" => BTreeSet::from([Codec::H264, Codec::H265]),
                _ => BTreeSet::new(),
            },
            excluded: exclude_none,
            pyrowave: || false,
        };
        let with_codecs = probe_inputs(&mgr);
        assert_eq!(
            with_codecs.codecs.get(&0),
            Some(&std::collections::BTreeSet::from([
                crate::host_probe::ProbeCodec::H265,
                crate::host_probe::ProbeCodec::Av1,
            ]))
        );
        assert_eq!(
            with_codecs.codecs.get(&1),
            Some(&std::collections::BTreeSet::from([
                crate::host_probe::ProbeCodec::H265
            ]))
        );

        // An h264-only plan has no above-floor target.
        mgr.codec_layers.plan = |_, _| BTreeSet::from([Codec::H264]);
        assert!(probe_inputs(&mgr).codecs.is_empty());
        mgr.host_codec_report = None;
        assert_eq!(
            inputs.gpus.get(&0).map(String::as_str),
            Some("/dev/dri/renderD128")
        );
        assert_eq!(
            inputs.gpus.get(&1).map(String::as_str),
            Some("/dev/dri/renderD129")
        );

        let baseline = probe_inputs(&mgr).settings;
        mgr.runtime_settings.encoder = EncoderChoice::Vulkan;
        let after_encoder_change = probe_inputs(&mgr).settings;
        assert_ne!(
            baseline, after_encoder_change,
            "an encoder change must be visible to the probe scheduler"
        );

        mgr.runtime_settings.home_root = "/mnt/unrelated".into();
        let after_unrelated_change = probe_inputs(&mgr).settings;
        assert_eq!(
            after_encoder_change, after_unrelated_change,
            "home_root does not select the media path and must not trigger a re-probe"
        );
    }

    /// #309 item 3: end-to-end liveness — a codec probe driven through the *real*
    /// scheduler, then applied to the manager's evidence, makes the codec appear in the
    /// advertised set. Safety proves no unproven codec is advertised; this proves the
    /// opposite seam works: a pass recorded on the stack the manager last notified does
    /// reach the wire. It also pins the invariant the issue flags — the scheduler runs on
    /// exactly the inputs the manager sent (`mgr.notified_probe_inputs`): drive
    /// `registered` with an AV1 target, and only that target's pass makes AV1 appear.
    #[tokio::test]
    async fn a_codec_pass_driven_through_the_scheduler_is_advertised() {
        use crate::host_probe::orchestrator::{apply, BoxFuture, ProbeRunner, RunEnd};
        use crate::host_probe::outcome::ProbeOutcome;
        use crate::host_probe::{ProbeKind, ProbeTarget};
        use tokio::sync::watch;

        /// A probe runner that concludes every probe with a pass, so a single `registered`
        /// drives the whole ladder (input → audio → media → application → codec) to
        /// completion with no GPU, container or child in sight.
        struct PassAllRunner;
        impl ProbeRunner for PassAllRunner {
            fn run(
                &self,
                _: ProbeTarget,
                _: Option<crate::session::settings::EncoderFallback>,
                _: watch::Receiver<bool>,
            ) -> BoxFuture<RunEnd> {
                Box::pin(async move {
                    RunEnd::Concluded {
                        outcome: ProbeOutcome::Pass {
                            summary: "ok".into(),
                        },
                        reconciled: true,
                    }
                })
            }
            fn reconcile(&self, _: ProbeKind) -> BoxFuture<bool> {
                Box::pin(async { true })
            }
        }

        let (handle, mut updates) = crate::host_probe::orchestrator::spawn(Arc::new(PassAllRunner));
        let (mut mgr, _live_refs) = manager_with_runner(default_runner());
        mgr.gpu_inventory = vec![gpu(0, "nvidia", Some("/dev/dri/renderD128"))];
        mgr.agent_image_identity = "sha256:agent".into();
        mgr.codec_layers = CodecLayers {
            plan: |_, _| BTreeSet::from([Codec::H264, Codec::H265, Codec::Av1]),
            excluded: exclude_none,
            pyrowave: || false,
        };
        mgr.host_codec_report = Some(HostCodecReport::default());
        mgr.probe_handle = Some(handle.clone());

        // The manager's view of what to probe, sent once on `registered`: the value the
        // invariant `scheduler.inputs == mgr.notified_probe_inputs` compares the scheduler
        // against. It must select the AV1 probe under test.
        let inputs = probe_inputs(&mgr);
        assert!(
            inputs
                .codecs
                .get(&0)
                .is_some_and(|c| c.contains(&crate::host_probe::ProbeCodec::Av1)),
            "the inputs the manager notifies must select the AV1 probe under test"
        );
        mgr.notified_probe_inputs = Some(inputs.clone());
        handle.registered(inputs.clone());

        // The scheduler runs the whole ladder and then goes quiet: drain updates until
        // none arrives for two short windows, applying each as the loop would. A codec
        // pass only advertises under the stamp the run started with, which — the stack
        // being unchanged — is the same stamp `advertised_codecs` checks.
        let mut saw_codec = false;
        let mut quiet = 0;
        while quiet < 2 {
            match tokio::time::timeout(Duration::from_millis(300), updates.recv()).await {
                Ok(Some(update)) => {
                    quiet = 0;
                    if let crate::host_probe::orchestrator::ReportUpdate::Record {
                        target, ..
                    } = &update
                    {
                        saw_codec |= target.codec.is_some();
                    }
                    apply(&mut mgr.readiness, &mut mgr.codec_evidence, update);
                }
                Ok(None) => panic!("the update channel closed before the scheduler finished"),
                Err(_) => quiet += 1,
            }
        }

        assert!(
            saw_codec,
            "the scheduler must have started at least one codec probe"
        );
        assert_eq!(
            mgr.advertised_codecs(),
            wire(&["h264", "h265", "av1"]),
            "a codec pass applied on the notified stack is advertised"
        );
        assert_eq!(
            mgr.notified_probe_inputs,
            Some(inputs),
            "the scheduler ran on exactly the inputs the manager notified"
        );
    }

    #[test]
    fn a_probe_handle_of_none_leaves_session_assign_behaviour_unchanged() {
        // Every pre-existing test builds a `SessionManager` with no probe
        // wiring, so this is really a proof that `note_session_count` and the two
        // `launch_arrived` call sites are no-ops rather than panics with no handle.
        let (mut mgr, _live_refs) = manager_with_runner(default_runner());
        assert!(mgr.probe_handle.is_none());
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let reply = mgr.handle_control(
            session_assign_msg("no-probe", 9),
            &evt_tx,
            &diagnostic_sender(),
        );
        assert!(matches!(reply, Some(AgentMsg::Ack { ok: false, .. })));
    }

    // ---- RH05 #336: a typed next-session apply reaches the next launch ----

    fn typed_offer_msg(offer: crate::policy::Offer) -> ControlMsg {
        ControlMsg::ConfigPolicyOffer {
            attempt_id: offer.attempt_id,
            host_id: offer.host_id,
            boot_incarnation: offer.boot_incarnation,
            connection_incarnation: offer.connection_incarnation,
            group: offer.group,
            revision: offer.revision,
            content_sha256: offer.content_sha256,
            scope: offer.scope,
            expires_at: offer.expires_at,
            prerequisites_sha256: offer.prerequisites_sha256,
            prerequisites: offer.prerequisites,
            settings: offer.settings,
            resolved_settings: offer.resolved_settings,
        }
    }

    /// Owns `group` on a durable temp journal and applies `value` to it through
    /// `handle_control`, as the connection loop does.
    fn apply_typed(
        mgr: &mut SessionManager,
        dir: &std::path::Path,
        group: &str,
        value: serde_json::Value,
    ) -> Option<AgentMsg> {
        use crate::policy::test_support::{explicit, owned_agent};
        let agent = owned_agent(dir, &[group], &mut mgr.runtime_settings);
        let offer = explicit(&agent, "attempt", "1", group, value);
        mgr.policy_agent = Some(agent);
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        mgr.handle_control(typed_offer_msg(offer), &evt_tx, &diagnostic_sender())
    }

    /// agent-api.md `config_policy_release`: the release lifts the uncertain block on
    /// sessions, and nothing else the connection has not yet satisfied.
    #[tokio::test]
    async fn a_recovery_release_lifts_only_the_uncertain_session_block() {
        use crate::policy::test_support::uncertain_agent;
        let release = |id: &str, conn: &str| ControlMsg::ConfigPolicyRelease {
            attempt_id: id.into(),
            boot_incarnation: "boot".into(),
            connection_incarnation: conn.into(),
        };
        for map_applied in [true, false] {
            let (mut mgr, _live_refs) = manager_with_runner(default_runner());
            let dir = tempfile::tempdir().unwrap();
            let (agent, id) = uncertain_agent(dir.path(), &mut mgr.runtime_settings);
            mgr.policy_agent = Some(agent);
            mgr.policy_ready_unless_uncertain = map_applied;
            mgr.policy_session_ready = false;
            let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);

            let stale = mgr.handle_control(release(&id, "old-conn"), &evt_tx, &diagnostic_sender());
            assert!(
                matches!(&stale, Some(AgentMsg::ConfigPolicyFeatureError { code, .. }) if code == "stale_release_request"),
                "{stale:?}"
            );
            assert!(!mgr.policy_session_ready);

            let reply = mgr.handle_control(release(&id, "conn"), &evt_tx, &diagnostic_sender());
            assert!(
                matches!(&reply, Some(AgentMsg::ConfigPolicyState { phase, .. }) if phase == "released"),
                "{reply:?}"
            );
            assert_eq!(
                mgr.policy_session_ready, map_applied,
                "map applied: {map_applied}"
            );
        }
    }

    /// agent-api.md §RH05: a `deployment_baseline_changed` rejection is
    /// preceded on the same ordered socket by a fresh capacity baseline, so
    /// the control plane never reads the rejection against stale evidence.
    #[tokio::test]
    async fn a_baseline_changed_rejection_follows_a_fresh_capacity_baseline() {
        use crate::policy::test_support::{offer, owned_agent};
        let (mut mgr, _live_refs) = manager_with_runner(default_runner());
        let dir = tempfile::tempdir().unwrap();
        let agent = owned_agent(dir.path(), &["gop"], &mut mgr.runtime_settings);
        let current = mgr.deployment_baseline.deployment_map()["gop"]
            .as_u64()
            .unwrap();
        let stale = offer(
            &agent,
            "stale",
            "1",
            "gop",
            serde_json::json!({"source":"deployment"}),
            serde_json::json!(current + 30),
        );
        mgr.policy_agent = Some(agent);
        let (evt_tx, _evt_rx) = mpsc::channel::<(String, SessionEvent)>(1);
        let reply = mgr
            .handle_control(typed_offer_msg(stale), &evt_tx, &diagnostic_sender())
            .unwrap();

        let mut wire: Vec<Message> = Vec::new();
        let mut sink = (&mut wire).sink_map_err(
            |never: std::convert::Infallible| -> tokio_tungstenite::tungstenite::Error {
                match never {}
            },
        );
        send_control_reply(&mut sink, &mut mgr, reply)
            .await
            .unwrap();
        let sent: Vec<serde_json::Value> = wire
            .iter()
            .map(|m| serde_json::from_str(m.to_text().unwrap()).unwrap())
            .collect();
        let types: Vec<&str> = sent.iter().map(|m| m["type"].as_str().unwrap()).collect();
        assert_eq!(types, ["capacity", "config_policy_state"], "{sent:?}");
        assert_eq!(
            sent[0]["deployment_settings"]["gop"],
            serde_json::json!(current),
            "the capacity carries the agent's current baseline"
        );
        assert_eq!(sent[1]["phase"], "failed");
        assert_eq!(sent[1]["error"], "deployment_baseline_changed");
    }

    fn applied(reply: &Option<AgentMsg>) -> bool {
        matches!(reply, Some(AgentMsg::ConfigPolicyState { phase, .. }) if phase == "applied")
    }

    /// `zerocopy` stays next-session, but it is a host-probe input: a typed
    /// change must withdraw codecs proven under the old value and ask the
    /// scheduler for a fresh probe, exactly as a legacy `config_update` does.
    #[tokio::test]
    async fn a_typed_zerocopy_apply_withdraws_probe_proven_codecs_and_requests_a_probe() {
        use crate::host_probe::decision::Event;
        use crate::host_probe::orchestrator::ProbeHandle;
        use crate::host_probe::ProbeCodec;
        let mut mgr = codec_mgr(
            vec![gpu(0, "nvidia", Some("/dev/dri/renderD128"))],
            plan_all,
        );
        let (handle, mut rx) = ProbeHandle::detached();
        mgr.probe_handle = Some(handle);
        mgr.notify_probe_inputs();
        next_probe_event(&mut rx).await;
        prove(&mut mgr, 0, ProbeCodec::H265);
        assert_eq!(mgr.advertised_codecs(), wire(&["h264", "h265"]));

        let dir = tempfile::tempdir().unwrap();
        let flipped = !mgr.runtime_settings.zerocopy;
        let reply = apply_typed(&mut mgr, dir.path(), "zerocopy", serde_json::json!(flipped));
        assert!(applied(&reply), "{reply:?}");
        assert_eq!(mgr.runtime_settings.zerocopy, flipped);
        assert_eq!(
            mgr.advertised_codecs(),
            wire(&["h264"]),
            "h265 was proven under the old zerocopy value"
        );
        match next_probe_event(&mut rx).await {
            Event::InputsObserved(inputs) => {
                assert!(
                    inputs.settings.contains(&format!("zerocopy={flipped}")),
                    "{}",
                    inputs.settings
                );
            }
            other => panic!("{other:?}"),
        }
    }

    /// The warm-up template store follows a typed `home_root` at the same
    /// boundary the next launch does; existing homes stay where they are.
    #[test]
    fn a_typed_home_root_apply_rebinds_template_seeding_for_the_next_launch() {
        let (fixture, source_policy) = crate::source_policy::tests::fixture();
        let mount = fixture.path().join("homes");
        let existing = mount.join("existing-user");
        std::fs::create_dir(&existing).unwrap();
        std::fs::write(existing.join("save.dat"), "kept").unwrap();
        let mut mgr = manager_with(Vec::new());
        mgr.runtime_settings.home_root = mount.to_str().unwrap().into();
        mgr.source_policy = Some(source_policy.clone());
        assert_eq!(source_policy.store().unwrap().home_root(), mount.as_path());
        let running = SessionConfig::for_assignment_with(
            &mgr.runtime_settings,
            StreamParams::default(),
            None,
        );

        let next_root = mount.join("v2");
        let dir = tempfile::tempdir().unwrap();
        let reply = apply_typed(
            &mut mgr,
            dir.path(),
            "home_root",
            serde_json::json!(next_root.to_str().unwrap()),
        );
        assert!(applied(&reply), "{reply:?}");
        let next = SessionConfig::for_assignment_with(
            &mgr.runtime_settings,
            StreamParams::default(),
            None,
        );
        assert_eq!(next.home_root, next_root.to_str().unwrap());
        // `session::source` seeds only when the store's root equals the launch's.
        assert_eq!(
            source_policy.store().unwrap().home_root(),
            std::path::Path::new(&next.home_root)
        );
        assert_eq!(
            running.home_root,
            mount.to_str().unwrap(),
            "running session keeps its root"
        );
        assert_eq!(
            std::fs::read_to_string(existing.join("save.dat")).unwrap(),
            "kept"
        );
    }

    #[test]
    fn a_typed_app_boot_timeout_apply_reaches_the_next_launch_only() {
        let mut mgr = manager_with(Vec::new());
        let running = SessionConfig::for_assignment_with(
            &mgr.runtime_settings,
            StreamParams::default(),
            None,
        );
        let dir = tempfile::tempdir().unwrap();
        let reply = apply_typed(
            &mut mgr,
            dir.path(),
            "app_boot_timeout_secs",
            serde_json::json!(42),
        );
        assert!(applied(&reply), "{reply:?}");
        let next = SessionConfig::for_assignment_with(
            &mgr.runtime_settings,
            StreamParams::default(),
            None,
        );
        assert_eq!(next.app_boot_timeout, Some(Duration::from_secs(42)));
        assert_ne!(running.app_boot_timeout, next.app_boot_timeout);
    }

    /// A session live when the previous agent process ended (an agent update ends that
    /// host's sessions) is reported failed with a stated reason, not with every field null.
    #[test]
    fn a_session_the_previous_agent_process_ran_ends_failed_with_a_stated_reason() {
        let json = serde_json::to_value(recovered_terminal(
            "0b9f5d3a-0000-4000-8000-000000000001",
            true,
        ))
        .unwrap();
        assert_eq!(json["end_reason"], "agent_restarted");
        assert_eq!(json["type"], "session_state");
        assert_eq!(json["state"], "failed");
        assert!(
            json["error"]
                .as_str()
                .is_some_and(|e| e.contains("node agent restarted")),
            "{json}"
        );
        assert!(json.get("reason_code").is_none(), "{json}");
        let older = serde_json::to_value(recovered_terminal("s", false)).unwrap();
        assert!(
            older.get("end_reason").is_none(),
            "no echo, no end_reason: {older}"
        );
    }

    // ── amendment 39: parked sessions, adoption, held runtimes (#759) ─────────

    #[test]
    fn register_advertises_parked_sessions_only_with_an_installed_helper() {
        use crate::session::launch_helper::INSTALLED;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        let cfg = test_cfg(path.to_str().unwrap(), Some("enrollment-token"));
        let parked = || {
            let register = register_message(
                &cfg,
                false,
                Vec::new(),
                &crate::buildinfo::InstallFacts::default(),
                true,
                true,
                None,
            )
            .unwrap();
            serde_json::to_value(register).unwrap()["parked_sessions_v1"].clone()
        };
        INSTALLED.store(false, Ordering::Relaxed);
        assert_eq!(parked(), serde_json::Value::Null, "no helper: absent");
        INSTALLED.store(true, Ordering::Relaxed);
        assert_eq!(parked(), true);
        INSTALLED.store(false, Ordering::Relaxed);
    }

    // #1214: adopt_restream_transport_v1 is advertised only when both the launch helper is
    // installed AND QUASAR_HOTLOAD_CROSS_TRANSPORT is enabled (default off).
    #[test]
    fn register_advertises_adopt_restream_transport_only_when_flag_and_helper_on() {
        use crate::session::launch_helper::INSTALLED;
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        let cfg = test_cfg(path.to_str().unwrap(), Some("enrollment-token"));
        let cap = |flag: Option<bool>| {
            let register = match flag {
                None => register_message(
                    &cfg,
                    false,
                    Vec::new(),
                    &crate::buildinfo::InstallFacts::default(),
                    true,
                    true,
                    None,
                ),
                Some(on) => register_message_with(
                    &cfg,
                    false,
                    Vec::new(),
                    &crate::buildinfo::InstallFacts::default(),
                    true,
                    true,
                    None,
                    on,
                ),
            }
            .unwrap();
            serde_json::to_value(register).unwrap()["adopt_restream_transport_v1"].clone()
        };
        INSTALLED.store(true, Ordering::Relaxed);
        assert_eq!(
            cap(None),
            serde_json::Value::Null,
            "default flag off: capability omitted even with launch helper"
        );
        assert_eq!(cap(Some(false)), serde_json::Value::Null);
        assert_eq!(cap(Some(true)), true);
        INSTALLED.store(false, Ordering::Relaxed);
        assert_eq!(
            cap(Some(true)),
            serde_json::Value::Null,
            "flag on without launch helper: capability omitted"
        );
    }

    /// What the fake runtimes below were told.
    struct Warm {
        started: std::sync::mpsc::Receiver<(String, Option<SessionKind>)>,
        adopted: std::sync::mpsc::Receiver<(String, AdoptRequest)>,
        swaps: std::sync::mpsc::Receiver<(String, SwapRequest)>,
        evt_tx: mpsc::Sender<(String, SessionEvent)>,
        _evt_rx: mpsc::Receiver<(String, SessionEvent)>,
    }

    /// A manager whose runners stand in for a runtime: alive until stopped, forwarding what
    /// they are sent.
    fn warm_manager() -> (SessionManager, Warm) {
        let (started_tx, started) = std::sync::mpsc::channel();
        let (adopted_tx, adopted) = std::sync::mpsc::channel();
        let (swaps_tx, swaps) = std::sync::mpsc::channel();
        let runner: RunnerFn = Arc::new(
            move |sid,
                  cfg,
                  _evt,
                  _diag,
                  stop,
                  _sig,
                  swap_rx,
                  _display,
                  _capture,
                  _metrics,
                  adopt_rx| {
                let _ = started_tx.send((sid.clone(), cfg.kind));
                while !stop.load(Ordering::Relaxed) {
                    while let Ok(req) = adopt_rx.try_recv() {
                        let _ = adopted_tx.send((sid.clone(), req));
                    }
                    while let Ok(req) = swap_rx.try_recv() {
                        let _ = swaps_tx.send((sid.clone(), req));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            },
        );
        let (mgr, _refs) = manager_with_runner(runner);
        let (evt_tx, _evt_rx) = mpsc::channel(64);
        (
            mgr,
            Warm {
                started,
                adopted,
                swaps,
                evt_tx,
                _evt_rx,
            },
        )
    }

    fn steam_cfg(kind: SessionKind, flags: &str, size: (i32, i32)) -> SessionConfig {
        let mut cfg = assignment_config(EncoderChoice::Openh264, "software");
        cfg.kind = Some(kind);
        (cfg.stream.width, cfg.stream.height) = size;
        cfg.container = Some(ContainerSpec {
            image: "steam".into(),
            env: BTreeMap::from([("STEAM_STARTUP_FLAGS".to_string(), flags.to_string())]),
            mounts: vec!["/homes/u1:/home/quasar".into()],
            ..Default::default()
        });
        cfg
    }

    fn start(
        mgr: &mut SessionManager,
        warm: &Warm,
        id: &str,
        cfg: SessionConfig,
        adopt: Option<&str>,
    ) -> Option<AgentMsg> {
        mgr.pending.insert(
            id.to_string(),
            PendingAssignment {
                cfg,
                assigned_at: Instant::now(),
                preparation: None,
                gpu_index: 0,
                adopt: adopt.map(str::to_string),
            },
        );
        mgr.handle_control(
            ControlMsg::SessionStart {
                id: format!("start-{id}"),
                session_id: id.to_string(),
            },
            &warm.evt_tx,
            &diagnostic_sender(),
        )
    }

    fn acked(reply: Option<AgentMsg>) -> bool {
        matches!(reply, Some(AgentMsg::Ack { ok: true, .. }))
    }

    const WAIT: Duration = Duration::from_secs(5);

    /// A parked session that has reached `running`.
    fn parked(mgr: &mut SessionManager, warm: &Warm, id: &str, size: (i32, i32)) {
        assert!(acked(start(
            mgr,
            warm,
            id,
            steam_cfg(SessionKind::Parked, "-silent", size),
            None
        )));
        assert_eq!(
            warm.started.recv_timeout(WAIT).unwrap(),
            (id.into(), Some(SessionKind::Parked))
        );
        mgr.on_event(id, SessionEvent::Running);
        mgr.running[id].metrics.set_launch_helper_connected();
    }

    /// A play session whose game exited with its runtime held.
    fn held(mgr: &mut SessionManager, warm: &Warm, id: &str) -> serde_json::Value {
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        assert!(acked(start(mgr, warm, id, cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event(id, SessionEvent::Running);
        mgr.running[id].metrics.set_launch_helper_connected();
        serde_json::to_value(mgr.on_event(id, SessionEvent::Held)).unwrap()
    }

    #[test]
    fn signaling_relay_carries_session_id_and_adopt_carries_adopting_session_id() {
        let (sig_tx, sig_rx) = std::sync::mpsc::channel();
        let (adopted_tx, adopted_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let runner: RunnerFn = Arc::new(
            move |sid,
                  cfg,
                  _evt,
                  _diag,
                  stop,
                  sig_in_rx,
                  _swap,
                  _display,
                  _capture,
                  _metrics,
                  adopt_rx| {
                let _ = started_tx.send((sid.clone(), cfg.kind));
                while !stop.load(Ordering::Relaxed) {
                    while let Ok(sig) = sig_in_rx.try_recv() {
                        let _ = sig_tx.send(sig);
                    }
                    while let Ok(req) = adopt_rx.try_recv() {
                        let _ = adopted_tx.send(req);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            },
        );
        let (mut mgr, _refs) = manager_with_runner(runner);
        let (evt_tx, _evt_rx) = mpsc::channel(64);
        let warm = Warm {
            started: started_rx,
            adopted: std::sync::mpsc::channel().1,
            swaps: std::sync::mpsc::channel().1,
            evt_tx,
            _evt_rx,
        };
        parked(&mut mgr, &warm, "s1", (1920, 1080));

        mgr.handle_control(
            ControlMsg::Signaling {
                session_id: "s1".into(),
                attachment_id: serde_json::Value::Null,
                msg: serde_json::json!({"type": "restart_ice", "pc": "video"}),
            },
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        let queued = sig_rx.recv_timeout(WAIT).unwrap();
        assert_eq!(queued.session_id, "s1");

        assert!(acked(start(
            &mut mgr,
            &warm,
            "s2",
            steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080)),
            Some("s1"),
        )));
        let req = adopted_rx.recv_timeout(WAIT).unwrap();
        assert_eq!(req.session_id, "s2");

        mgr.handle_control(
            ControlMsg::Signaling {
                session_id: "s2".into(),
                attachment_id: serde_json::Value::Null,
                msg: serde_json::json!({"type": "restart_ice", "pc": "video"}),
            },
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        let queued2 = sig_rx.recv_timeout(WAIT).unwrap();
        assert_eq!(queued2.session_id, "s2");

        mgr.stop_all();
    }

    /// Amendment 111 on the agent socket (agent-api.md §Signaling relay), in the shapes
    /// a 0.6.9 control plane writes: a stamped answer reaches the runner with its
    /// attachment and this connection (R7, H1); anything else is an unstamped envelope
    /// (B2, H2); unknown fields are ignored (B3, B4).
    #[test]
    fn a_relayed_answer_carries_its_envelopes_attachment_to_the_runner() {
        let (sig_tx, sig_rx) = std::sync::mpsc::channel();
        let (started_tx, started) = std::sync::mpsc::channel();
        let runner: RunnerFn = Arc::new(
            move |sid, cfg, _evt, _diag, stop, sig_in_rx, _swap, _display, _cap, _m, _adopt| {
                let _ = started_tx.send((sid.clone(), cfg.kind));
                while !stop.load(Ordering::Relaxed) {
                    while let Ok(sig) = sig_in_rx.try_recv() {
                        let _ = sig_tx.send(sig);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            },
        );
        let (mut mgr, _refs) = manager_with_runner(runner);
        let (evt_tx, _evt_rx) = mpsc::channel(64);
        let warm = Warm {
            started,
            adopted: std::sync::mpsc::channel().1,
            swaps: std::sync::mpsc::channel().1,
            evt_tx,
            _evt_rx,
        };
        parked(&mut mgr, &warm, "s1", (1920, 1080));
        let control_plane = Arc::new(());
        mgr.connection = Arc::downgrade(&control_plane);
        let mut relay = |frame: serde_json::Value| {
            let msg: ControlMsg = serde_json::from_value(frame).expect("the frame parses");
            mgr.handle_control(msg, &warm.evt_tx, &diagnostic_sender());
            sig_rx.recv_timeout(WAIT).expect("the runner got it")
        };
        let answer = serde_json::json!({
            "type": "answer", "pc": "video", "offer_seq": 7,
            "accepts": ["transport_failed", "some_later_capability"],
            "sdp": "v=0", "some_later_field": {"x": 1},
        });

        let stamped = relay(serde_json::json!({
            "type": "signaling", "session_id": "s1", "attachment_id": "att-7",
            "some_later_field": true, "msg": answer,
        }));
        assert_eq!(stamped.attachment_id.as_deref(), Some("att-7"));
        assert!(stamped.connection.ptr_eq(&Arc::downgrade(&control_plane)));
        assert!(matches!(
            &stamped.msg,
            SignalMsg::Answer { offer_seq: Some(7), accepts, .. } if accepts.len() == 2
        ));

        for unstamped in [
            serde_json::json!({"type": "signaling", "session_id": "s1", "msg": answer}),
            serde_json::json!({"type": "signaling", "session_id": "s1", "attachment_id": "", "msg": answer}),
            serde_json::json!({"type": "signaling", "session_id": "s1", "attachment_id": 7, "msg": answer}),
            serde_json::json!({"type": "signaling", "session_id": "s1", "attachment_id": null, "msg": answer}),
        ] {
            let got = relay(unstamped.clone());
            assert_eq!(got.attachment_id, None, "{unstamped}");
            assert!(
                matches!(got.msg, SignalMsg::Answer { .. }),
                "the answer is kept"
            );
        }
        mgr.stop_all();
    }

    /// Amendment 111 H1, H11 over a real socket: an answer relayed on a connection names
    /// it while it is up, and the socket closing ends it.
    #[tokio::test(flavor = "multi_thread")]
    async fn h11_a_relayed_answer_names_its_connection_until_the_socket_closes() {
        let _facts = crate::buildinfo::INSTALL_FACTS_TEST_LOCK.lock().await;
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let (got_tx, got_rx) = std::sync::mpsc::channel();
        let (started_tx, started) = std::sync::mpsc::channel();
        let runner: RunnerFn = Arc::new(
            move |sid, cfg, _evt, _diag, stop, sig_in_rx, _swap, _display, _cap, _m, _adopt| {
                let _ = started_tx.send((sid.clone(), cfg.kind));
                while !stop.load(Ordering::Relaxed) {
                    while let Ok(sig) = sig_in_rx.try_recv() {
                        let up = sig.connection.strong_count() > 0;
                        let _ = seen_tx.send((sig, up));
                        let _ = got_tx.send(());
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            },
        );
        let (mut mgr, _refs) = manager_with_runner(runner);
        let (evt_tx, _evt_rx) = mpsc::channel(64);
        let warm = Warm {
            started,
            adopted: std::sync::mpsc::channel().1,
            swaps: std::sync::mpsc::channel().1,
            evt_tx,
            _evt_rx,
        };
        parked(&mut mgr, &warm, "s1", (1920, 1080));

        let dir = tempfile::tempdir().unwrap();
        let cp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let secret = dir.path().join("secret");
        let cfg = Config {
            control_plane_url: format!("ws://{}", cp.local_addr().unwrap()),
            ..test_cfg(secret.to_str().unwrap(), Some("enrollment-token"))
        };
        std::thread::spawn(move || {
            fn next_text(ws: &mut tungstenite::WebSocket<std::net::TcpStream>) -> String {
                loop {
                    if let Message::Text(t) = ws.read().expect("the agent stays connected") {
                        return t.to_string();
                    }
                }
            }
            let (stream, _) = cp.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            assert!(next_text(&mut ws).contains(r#""type":"register""#));
            ws.send(Message::Text(
                r#"{"type":"registered","host_id":"h1","node_secret":null,"heartbeat_interval_ms":5000}"#
                    .into(),
            ))
            .unwrap();
            while !next_text(&mut ws).contains(r#""type":"capacity""#) {}
            ws.send(Message::Text(
                serde_json::json!({
                    "type": "signaling", "session_id": "s1", "attachment_id": "att-7",
                    "msg": {"type": "answer", "pc": "video", "offer_seq": 1,
                        "accepts": ["transport_failed"], "sdp": "v=0"}
                })
                .to_string()
                .into(),
            ))
            .unwrap();
            let _ = got_rx.recv_timeout(Duration::from_secs(30));
            // Dropping `ws` closes the socket, which ends the attempt.
        });

        let health = HealthState::new();
        let image_mgr = test_image_mgr();
        let release_mgr = test_release_mgr();
        let mut sessions = HostSessions::new(
            LiveRefs::default(),
            health.clone(),
            String::new(),
            image_mgr.clone(),
            release_mgr.clone(),
        );
        sessions.mgr = mgr;
        let attempt = connect_and_run(
            &cfg,
            &health,
            "",
            "test",
            &image_mgr,
            &release_mgr,
            &mut sessions,
            false,
        );
        let ended = tokio::time::timeout(Duration::from_secs(60), attempt).await;
        assert!(ended.is_ok(), "the attempt outlived its socket");
        let (sig, up) = seen_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the runner got the relayed answer");
        assert_eq!(sig.attachment_id.as_deref(), Some("att-7"));
        assert!(up, "H1: the answer named no live connection");
        assert_eq!(
            sig.connection.strong_count(),
            0,
            "H11: the connection outlived its socket"
        );
        sessions.mgr.stop_all();
    }

    /// Amendment 111 H5, H11 at the write: a `transport_failed` leaves with its
    /// attachment on the envelope, only on the connection its binding names and only
    /// while that binding stands. Other signaling carries no `attachment_id`.
    #[test]
    fn a_transport_failed_is_written_only_to_the_connection_it_is_bound_to() {
        use crate::session::owner::Binding;
        use crate::session::signaling::PcId;
        let (mut mgr, _warm) = warm_manager();
        let control_plane = Arc::new(());
        mgr.connection = Arc::downgrade(&control_plane);
        let report = |mgr: &SessionManager| SessionEvent::TransportFailed {
            pc: PcId::Video,
            to: Binding::new("att-7".into(), mgr.connection.clone()),
        };

        let event = report(&mgr);
        assert_eq!(
            as_wire(mgr.relay("s1", event)),
            [serde_json::json!({
                "type": "signaling", "session_id": "s1", "attachment_id": "att-7",
                "msg": {"type": "transport_failed", "pc": "video", "reason": "ice_failed"},
            })]
        );
        let plain = serde_json::to_value(AgentMsg::Signaling {
            session_id: "s1".into(),
            attachment_id: None,
            msg: serde_json::json!({"type": "bye"}),
        })
        .unwrap();
        assert_eq!(plain.get("attachment_id"), None);

        // H11: queued for a connection that ended, then relayed on the next one.
        let queued = report(&mgr);
        drop(control_plane);
        assert!(mgr.relay("s1", queued).is_empty(), "the connection is down");
        let queued = report(&mgr);
        let next = Arc::new(());
        mgr.connection = Arc::downgrade(&next);
        assert!(mgr.relay("s1", queued).is_empty(), "another connection");
    }

    #[test]
    fn a_held_runtime_reports_stopped_and_leaves_the_heartbeat_but_not_the_host() {
        let (mut mgr, warm) = warm_manager();
        let stopped = held(&mut mgr, &warm, "p0");
        assert_eq!(stopped["state"], "stopped");
        assert_eq!(stopped["detail"], "game exited");
        assert_eq!(stopped["runtime_held"], true);
        assert!(stopped.get("launch_progress").is_none());
        assert!(mgr.running.contains_key("p0"), "the runtime is kept");
        assert!(mgr.running_ids().is_empty(), "not a session any more");
        assert!(mgr.drain_metrics(0).is_empty());
        // Nothing addresses it as a session.
        let swap = mgr.handle_control(
            ControlMsg::SessionSwapApp {
                id: "swap".into(),
                session_id: "p0".into(),
                app: AppSpec::default(),
                in_place: true,
                swap_id: None,
            },
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(matches!(swap, Some(AgentMsg::Ack { ok: false, .. })));
        assert!(warm.swaps.try_recv().is_err());
    }

    #[test]
    fn a_stop_for_the_ended_id_releases_its_held_runtime() {
        let (mut mgr, warm) = warm_manager();
        held(&mut mgr, &warm, "p0");
        let reply = mgr.handle_control(
            ControlMsg::SessionStop {
                id: "stop".into(),
                session_id: "p0".into(),
                reason: "parked_superseded".into(),
            },
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(acked(reply));
        let h = &mgr.running["p0"];
        assert!(h.stop.load(Ordering::Relaxed));
        assert!(h.held.is_some_and(|held| held.released));
        // The runner's end is the release: nothing more goes out without RH05 proof owed.
        let thread = mgr.running.get_mut("p0").unwrap().thread.take().unwrap();
        thread.join().unwrap();
        assert!(mgr.release_terminal("p0").is_none());
        assert!(!mgr.running.contains_key("p0"));
    }

    #[test]
    fn a_held_runtime_nobody_adopts_is_released_after_30_s() {
        let (mut mgr, warm) = warm_manager();
        held(&mut mgr, &warm, "p0");
        let since = mgr.running["p0"].held.unwrap().since;
        mgr.reconcile(
            since + Duration::from_secs(29),
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        assert!(!mgr.running["p0"].stop.load(Ordering::Relaxed));
        mgr.reconcile(
            since + HELD_RUNTIME_TTL,
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        assert!(mgr.running["p0"].stop.load(Ordering::Relaxed));
        assert!(mgr.running["p0"].held.unwrap().released);
    }

    #[test]
    fn an_adoption_relabels_the_runtime_and_hands_it_the_play_app() {
        let (mut mgr, warm) = warm_manager();
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1280, 720));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("k1"))));

        let (runner, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        assert_eq!(runner, "k1", "the parked runtime's runner, not a new one");
        assert_eq!(req.kind, Some(SessionKind::Play));
        assert_eq!(
            req.container.unwrap().env["STEAM_STARTUP_FLAGS"],
            "-applaunch 730"
        );
        assert!(warm.started.try_recv().is_err(), "nothing was built");
        assert_eq!(mgr.running_ids(), vec!["p1".to_string()]);
        assert_eq!(mgr.label("k1"), "p1", "its reports go out under the new id");
        let h = &mgr.running["p1"];
        assert_eq!(h.runtime_id, "k1");
        assert_eq!(h.adopted, vec!["k1".to_string()]);
        assert_eq!(h.kind, Some(SessionKind::Play));
        assert!(h.live());
        // The claim's smaller size moved both the render and the stream size.
        assert_eq!(h.display_state.external, (1280, 720));
        assert_eq!(h.display_state.render, Some((1280, 720)));
        mgr.drop_running("p1");
        assert_eq!(mgr.label("k1"), "k1");
    }

    #[test]
    fn a_park_on_exit_adopts_the_held_runtime_as_a_parked_session() {
        let (mut mgr, warm) = warm_manager();
        held(&mut mgr, &warm, "p0");
        let cfg = steam_cfg(SessionKind::Parked, "-silent", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "k2", cfg, Some("p0"))));
        let (runner, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        assert_eq!(
            (runner.as_str(), req.kind),
            ("p0", Some(SessionKind::Parked))
        );
        assert_eq!(mgr.running_ids(), vec!["k2".to_string()]);
        assert!(mgr.running["k2"].held.is_none());
    }

    #[test]
    fn an_adoption_with_no_runtime_here_builds_fresh() {
        let (mut mgr, warm) = warm_manager();
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("lost"))));
        assert_eq!(
            warm.started.recv_timeout(WAIT).unwrap(),
            ("p1".into(), Some(SessionKind::Play))
        );
        assert!(warm.adopted.try_recv().is_err());
        assert_eq!(mgr.running["p1"].runtime_id, "p1");
    }

    #[test]
    fn a_runtime_that_does_not_match_is_torn_down_and_the_session_built_after_it() {
        let (mut mgr, warm) = warm_manager();
        parked(&mut mgr, &warm, "k1", (1280, 720));
        let exited = mgr.running["k1"].exited.clone();
        // Larger than the runtime's launch size: the agent's backstop refuses it.
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("k1"))));
        assert!(mgr.running["k1"].stop.load(Ordering::Relaxed));
        assert!(
            !mgr.running["k1"].live(),
            "its reports from here are the release"
        );
        let (built, _) = warm.started.recv_timeout(WAIT).unwrap();
        assert_eq!(built, "p1");
        assert!(
            exited.load(Ordering::Relaxed),
            "built only once the old runtime was gone"
        );
        assert!(warm.adopted.try_recv().is_err());
    }

    #[test]
    fn an_adoption_checks_the_stream_against_what_the_runtime_was_built_with() {
        let (mut mgr, warm) = warm_manager();
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let h = &mgr.running["k1"];
        let base = h.stream.clone();
        let with = |f: &dyn Fn(&mut StreamParams)| {
            let mut s = base.clone();
            f(&mut s);
            s
        };
        assert!(h.fits(&base) && !h.needs_restream(&base) && !h.needs_encoder(&base));
        let smaller = with(&|s| (s.width, s.height) = (1280, 720));
        assert!(h.fits(&smaller) && !h.needs_restream(&smaller));
        // Amendment 59: bitrate and a lower fps follow the stream by a restream.
        for restream in [with(&|s| s.bitrate_kbps /= 2), with(&|s| s.fps = 30)] {
            assert!(
                h.fits(&restream) && h.needs_restream(&restream),
                "{restream:?}"
            );
        }
        for encoder in [
            with(&|s| s.codec = crate::session::Codec::H265),
            with(&|s| s.h264_profile = "high".into()),
        ] {
            assert!(h.fits(&encoder) && h.needs_encoder(&encoder), "{encoder:?}");
        }
        for other in [
            with(&|s| s.mic = !s.mic),
            with(&|s| s.width = 2560),
            with(&|s| s.fps = 120),
        ] {
            assert!(!h.fits(&other), "{other:?}");
        }
        // Another GPU is no adoption either.
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.stream = base;
        mgr.pending.insert(
            "p1".into(),
            PendingAssignment {
                cfg,
                assigned_at: Instant::now(),
                preparation: None,
                gpu_index: 1,
                adopt: Some("k1".into()),
            },
        );
        assert!(acked(mgr.handle_control(
            ControlMsg::SessionStart {
                id: "start".into(),
                session_id: "p1".into(),
            },
            &warm.evt_tx,
            &diagnostic_sender(),
        )));
        assert!(mgr.running["k1"].stop.load(Ordering::Relaxed));
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p1");
    }

    /// A claim on another rung: half the bitrate at the park's 1080p.
    fn restream_claim(mgr: &mut SessionManager, warm: &Warm) -> StreamParams {
        parked(mgr, warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.stream.bitrate_kbps = mgr.running["k1"].stream.bitrate_kbps / 2;
        let want = cfg.stream.clone();
        assert!(acked(start(mgr, warm, "p1", cfg, Some("k1"))));
        want
    }

    // Amendment 59: the runtime keeps its own id until the runner has moved it.
    #[test]
    fn a_restream_relabels_only_once_the_runner_has_moved_the_runtime() {
        let (mut mgr, warm) = warm_manager();
        let want = restream_claim(&mut mgr, &warm);
        let (runner, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        assert_eq!(runner, "k1");
        assert_eq!(req.restream.as_ref(), Some(&want));
        assert_eq!(mgr.label("k1"), "k1", "no report under the play id yet");
        assert!(mgr.running.contains_key("k1") && !mgr.running.contains_key("p1"));

        mgr.restreamed(
            "k1",
            Ok(Duration::from_millis(40)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert_eq!(mgr.label("k1"), "p1");
        assert_eq!(mgr.running["p1"].stream, want);
        assert!(warm.started.try_recv().is_err(), "nothing was built");
    }

    // Amendment 106 (d): a WebTransport claim on a WebRTC park with the same stream goes through
    // the restream path with only (d), naming the play id its sender registers under; the WebRTC
    // play that later adopts the runtime has it released.
    #[test]
    fn a_webtransport_claim_moves_the_runtime_to_its_transport_under_the_play_id() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let (mut mgr, warm) = warm_manager();
        mgr.hotload_cross_transport = true;
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("k1"))));
        let (runner, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        assert_eq!(runner, "k1");
        assert!(req.restream.is_none(), "the stream did not change");
        assert!(req.retransport);
        assert_eq!(
            req.webtransport.as_ref().map(|wt| wt.session_id.as_str()),
            Some("p1")
        );
        assert_eq!(mgr.label("k1"), "k1", "relabelled only once (d) is done");
        mgr.restreamed(
            "k1",
            Ok(Duration::from_millis(5)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert_eq!(mgr.label("k1"), "p1");
        assert!(mgr.running["p1"].webtransport);

        // The play's game exits and a WebRTC park adopts the held runtime: (d) releases it.
        mgr.on_event("p1", SessionEvent::Running);
        mgr.on_event("p1", SessionEvent::Held);
        let cfg = steam_cfg(SessionKind::Parked, "-silent", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "k2", cfg, Some("p1"))));
        let (_, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        assert!(req.retransport && req.webtransport.is_none());
    }

    // #1214: with QUASAR_HOTLOAD_CROSS_TRANSPORT off (the default), cross-transport adoption
    // in either direction is declined on the agent and falls back to a fresh build; step (d)
    // is never entered.
    #[test]
    fn cross_transport_adoption_is_declined_when_flag_is_off() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        // WebRTC park -> WebTransport play: declined, built fresh.
        let (mut mgr, warm) = warm_manager();
        assert!(!mgr.hotload_cross_transport, "default must be off");
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut wt_play = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        wt_play.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, "p1", wt_play, Some("k1"))));
        assert!(
            warm.adopted.try_recv().is_err(),
            "flag off must not send an AdoptRequest across transports"
        );
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p1");
        assert!(mgr.running["k1"].stop.load(Ordering::Relaxed));

        // WebTransport held play -> WebRTC park: declined, built fresh.
        let (mut mgr, warm) = warm_manager();
        assert!(!mgr.hotload_cross_transport, "default must be off");
        let mut wt_play = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        wt_play.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, "p2", wt_play, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event("p2", SessionEvent::Running);
        mgr.on_event("p2", SessionEvent::Held);
        let rtc_park = steam_cfg(SessionKind::Parked, "-silent", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "k2", rtc_park, Some("p2"))));
        assert!(
            warm.adopted.try_recv().is_err(),
            "flag off must not adopt a held WebTransport play onto a WebRTC park"
        );
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "k2");
    }

    // Amendment 106 ("The lifecycle of a claim") + Amendment 108: adopting a runtime across
    // transports resets the lifecycle tracker so the play id's fresh snapshot has swap_id=null
    // and its own reveal state, whatever swaps the runtime saw under an earlier id.
    #[test]
    fn cross_transport_adoption_resets_lifecycle_tracker_for_play_id() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let (mut mgr, warm) = warm_manager();
        mgr.hotload_cross_transport = true;
        mgr.lifecycle_connected(true);
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        // Simulate an earlier swap + reveal recorded on the runtime before the claim.
        mgr.running
            .get_mut("k1")
            .unwrap()
            .lifecycle
            .swap_received(Some("old-swap".into()));
        mgr.running
            .get_mut("k1")
            .unwrap()
            .lifecycle
            .observe(&SessionEvent::Revealed("app_drawn"));
        mgr.running
            .get_mut("k1")
            .unwrap()
            .lifecycle
            .observe(&SessionEvent::AppPresented);

        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("k1"))));
        warm.adopted.recv_timeout(WAIT).unwrap();
        mgr.restreamed(
            "k1",
            Ok(Duration::from_millis(5)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        let out = mgr.relay(
            "p1",
            SessionEvent::LaunchState(Some(crate::session::launch_helper::LaunchState::Starting)),
        );
        let lc = lifecycles(&out);
        assert_eq!(
            lc.len(),
            1,
            "expected fresh session_lifecycle snapshot: {out:?}"
        );
        assert_eq!(lc[0]["session_id"], "p1");
        assert!(
            lc[0]["swap_id"].is_null(),
            "swap_id must be null: {}",
            lc[0]
        );
        assert_eq!(lc[0]["revealed"], false, "reveal must reset: {}", lc[0]);
    }

    // #1214 review: a WebTransport play whose game exits is held, not stopped; its registration
    // ends there, so its client stops feeding input into the held Steam.
    #[test]
    fn a_held_webtransport_play_ends_its_registration() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let registry = Arc::new(crate::webtransport::Registry::default());
        let expires = SystemTime::now() + Duration::from_secs(60);
        registry.assign("p1214", "00", expires);
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());
        let (mut mgr, warm) = warm_manager();
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, "p1214", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event("p1214", SessionEvent::Running);
        assert!(
            registry.add_token("p1214", "01", expires),
            "live before the exit"
        );
        mgr.relay("p1214", SessionEvent::Held);
        let live = registry.add_token("p1214", "02", expires);
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = None;
        assert!(
            !live,
            "the held play's WebTransport registration is still live"
        );
    }

    // #1214 review: an adopted WebTransport play that fails ends its registration; its
    // adoption tap never does, and the control plane sends no stop for a failed session.
    #[test]
    fn an_adopted_webtransport_play_that_fails_ends_its_registration() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let registry = Arc::new(crate::webtransport::Registry::default());
        let expires = SystemTime::now() + Duration::from_secs(60);
        registry.assign("p1214-fails", "00", expires);
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());
        let (mut mgr, warm) = warm_manager();
        mgr.hotload_cross_transport = true;
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(
            &mut mgr,
            &warm,
            "p1214-fails",
            cfg,
            Some("k1")
        )));
        warm.adopted.recv_timeout(WAIT).unwrap();
        mgr.restreamed(
            "k1",
            Ok(Duration::from_millis(5)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        let label = mgr.label("k1");
        assert_eq!(label, "p1214-fails");
        assert!(
            registry.add_token(&label, "00a", expires),
            "live before the failure"
        );
        mgr.relay(&label, SessionEvent::Failed("encoder fault".into()));
        let live = registry.add_token("p1214-fails", "01", expires);
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = None;
        assert!(
            !live,
            "the failed play's WebTransport registration is still live"
        );
    }

    // #1214 review: an adopted WebTransport play whose runner ends with no terminal event (a
    // panic) is reaped, and its registration ends with the handle.
    #[test]
    fn an_adopted_webtransport_play_whose_runner_is_reaped_ends_its_registration() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let registry = Arc::new(crate::webtransport::Registry::default());
        let expires = SystemTime::now() + Duration::from_secs(60);
        registry.assign("p1214-reaped", "00", expires);
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());
        let (mut mgr, warm) = warm_manager();
        mgr.hotload_cross_transport = true;
        mgr.home_cleanup = None;
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(
            &mut mgr,
            &warm,
            "p1214-reaped",
            cfg,
            Some("k1")
        )));
        warm.adopted.recv_timeout(WAIT).unwrap();
        mgr.restreamed(
            "k1",
            Ok(Duration::from_millis(5)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(
            registry.add_token("p1214-reaped", "00a", expires),
            "live before the reap"
        );
        // The fake runner returns with no terminal event, as a panicked one does.
        mgr.running["p1214-reaped"]
            .stop
            .store(true, Ordering::Relaxed);
        wait_for_finished_thread(&mgr, "p1214-reaped");
        mgr.reconcile(
            Instant::now(),
            Duration::ZERO,
            Duration::from_secs(60),
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        let reaped = mgr.reconcile(
            Instant::now(),
            Duration::ZERO,
            Duration::from_secs(60),
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        let live = registry.add_token("p1214-reaped", "01", expires);
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = None;
        assert!(
            !mgr.running.contains_key("p1214-reaped"),
            "not reaped: {reaped:?}"
        );
        assert!(
            !live,
            "the reaped play's WebTransport registration is still live"
        );
    }

    // #1214 review: on a home-cleanup host a terminal report waits for its proof before the
    // handle goes, but the WebTransport registration ends at the report.
    #[test]
    fn a_terminal_report_ends_the_registration_before_the_home_cleanup_proof() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(crate::webtransport::Registry::default());
        let expires = SystemTime::now() + Duration::from_secs(60);
        registry.assign("p1214-proof", "00", expires);
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());
        let (mut mgr, warm) = warm_manager();
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            directory.path().join("ledger"),
        )
        .unwrap();
        assert!(ledger.record_active("p1214-proof").unwrap());
        mgr.home_cleanup = Some(ledger);
        mgr.home_source_retire = Some(Arc::new(|_| false));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, "p1214-proof", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        assert!(
            registry.add_token("p1214-proof", "00a", expires),
            "live before the report"
        );
        mgr.relay("p1214-proof", SessionEvent::Failed("encoder fault".into()));
        let live = registry.add_token("p1214-proof", "01", expires);
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = None;
        assert!(
            mgr.running.contains_key("p1214-proof"),
            "the handle waits for its proof"
        );
        assert!(
            !live,
            "the failed play's registration waits for the home cleanup proof"
        );
        mgr.running["p1214-proof"]
            .stop
            .store(true, Ordering::Relaxed);
    }

    // #1214 council S-6: on a home-cleanup host a runner that ends with no terminal event is
    // reaped with its proof withheld; its WebTransport registration ends then, not at the proof.
    #[test]
    fn a_reaped_runner_ends_its_registration_before_the_home_cleanup_proof() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(crate::webtransport::Registry::default());
        let expires = SystemTime::now() + Duration::from_secs(60);
        let id = "p1214-reaped-unproven";
        registry.assign(id, "00", expires);
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());
        let (mut mgr, warm) = warm_manager();
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            directory.path().join("ledger"),
        )
        .unwrap();
        assert!(ledger.record_active(id).unwrap());
        mgr.home_cleanup = Some(ledger);
        mgr.home_source_retire = Some(Arc::new(|_| false));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, id, cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        assert!(
            registry.add_token(id, "01", expires),
            "live before the reap"
        );
        // The fake runner returns with no terminal event, as a panicked one does.
        mgr.running[id].stop.store(true, Ordering::Relaxed);
        wait_for_finished_thread(&mgr, id);
        mgr.reconcile(
            Instant::now(),
            Duration::ZERO,
            Duration::from_secs(60),
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        mgr.reconcile(
            Instant::now(),
            Duration::ZERO,
            Duration::from_secs(60),
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        let live = registry.add_token(id, "02", expires);
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = None;
        assert!(
            mgr.running.contains_key(id),
            "the handle waits for its proof"
        );
        assert!(
            !live,
            "the reaped runner's registration waits for the home cleanup proof"
        );
    }

    // A WebRTC claim on a WebRTC park with the same stream is today's plain adoption.
    #[test]
    fn a_webrtc_claim_on_a_webrtc_park_needs_no_transport_move() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let (mut mgr, warm) = warm_manager();
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("k1"))));
        let (_, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        assert!(!req.retransport && req.webtransport.is_none() && req.restream.is_none());
        assert_eq!(mgr.label("k1"), "p1", "adopted at once");
    }

    /// A WebTransport claim by `play` on the park `k1`, its adoption handed to the runner: the
    /// play's registration assigned and its adoption in flight.
    fn wt_restream_claim(play: &str) -> (SessionManager, Warm, Arc<crate::webtransport::Registry>) {
        let registry = Arc::new(crate::webtransport::Registry::default());
        registry.assign(play, "00", SystemTime::now() + Duration::from_secs(60));
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());
        let (mut mgr, warm) = warm_manager();
        mgr.hotload_cross_transport = true;
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, play, cfg, Some("k1"))));
        warm.adopted.recv_timeout(WAIT).unwrap();
        assert!(registry.stage_synthetic(play), "(d) staged its sender");
        assert_eq!(registry.adoption_of(play), (true, true), "in flight");
        (mgr, warm, registry)
    }

    /// Clears the test registry however the test ends.
    struct TestRegistry;

    impl Drop for TestRegistry {
        fn drop(&mut self) {
            *crate::webtransport::TEST_REGISTRY.lock().unwrap() = None;
        }
    }

    type ExitPath = fn(&mut SessionManager, &Warm, &str);

    // #1214 council round 2: every way an adoption's restream ends settles what it registered
    // for the play id (`settle_restream`). The play session lives on (committed, or built
    // fresh) or ends with its registration; no path leaves an adoption in flight.
    #[test]
    fn every_way_a_webtransport_adoption_ends_settles_its_registration() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        // (path, the play session lives on, it is built fresh)
        let paths: [(&str, ExitPath, bool, bool); 10] = [
            (
                "committed",
                |m, w, _| {
                    m.restreamed(
                        "k1",
                        Ok(Duration::from_millis(5)),
                        &w.evt_tx,
                        &diagnostic_sender(),
                    )
                },
                true,
                false,
            ),
            (
                "failed",
                |m, w, _| {
                    let failure = RestreamFailure::new("transport", "no sender");
                    m.restreamed("k1", Err(failure), &w.evt_tx, &diagnostic_sender());
                },
                true,
                true,
            ),
            (
                "deadline",
                |m, w, _| {
                    let late = Instant::now() + ADOPT_RESTREAM_DEADLINE + Duration::from_millis(1);
                    m.expire_restreams(late, &w.evt_tx, &diagnostic_sender());
                },
                true,
                true,
            ),
            (
                "runtime ended",
                |m, w, _| m.runtime_ended_mid_restream("k1", &w.evt_tx, &diagnostic_sender()),
                true,
                true,
            ),
            (
                "runtime's own id stopped",
                |m, w, _| assert!(acked(stop(m, w, "k1"))),
                true,
                true,
            ),
            (
                "runner reaped past its grace (G-4, R2-1)",
                |m, w, _| {
                    m.running["k1"].stop.store(true, Ordering::Relaxed);
                    wait_for_finished_thread(m, "k1");
                    let ttl = Duration::from_secs(60);
                    m.reconcile(
                        Instant::now(),
                        RUNNER_REAP_GRACE,
                        ttl,
                        &w.evt_tx,
                        &diagnostic_sender(),
                    );
                    m.expire_restreams(Instant::now(), &w.evt_tx, &diagnostic_sender());
                    assert!(
                        m.running["k1"].restreaming.is_some(),
                        "settled within the grace"
                    );
                    m.reconcile(
                        Instant::now(),
                        Duration::ZERO,
                        ttl,
                        &w.evt_tx,
                        &diagnostic_sender(),
                    );
                },
                true,
                true,
            ),
            (
                "play id stopped",
                |m, w, play| assert!(acked(stop(m, w, play))),
                false,
                false,
            ),
            (
                "reconnect (G-3)",
                |m, _, _| m.begin_connection(Vec::new(), Vec::new()),
                false,
                false,
            ),
            ("drain (G-2)", |m, _, _| drop(m.begin_drain()), false, false),
            ("agent stopping (G-2)", |m, _, _| m.stop_all(), false, false),
        ];
        let _registry = TestRegistry;
        for (i, (path, exit, lives, fresh)) in paths.into_iter().enumerate() {
            let play = format!("p1214-exit-{i}");
            let (mut mgr, warm, registry) = wt_restream_claim(&play);
            exit(&mut mgr, &warm, &play);
            let expires = SystemTime::now() + Duration::from_secs(60);
            let (adopting, staged) = registry.adoption_of(&play);
            let served = registry.media_of(&play).is_some();
            let live = registry.add_token(&play, "01", expires);
            let built = warm.started.recv_timeout(Duration::from_secs(2)).ok();
            assert_eq!(
                served,
                path == "committed",
                "{path}: the staged sender is served"
            );
            assert!(
                !adopting && !staged,
                "{path}: the adoption is still in flight"
            );
            assert_eq!(live, lives, "{path}: the play's registration");
            assert_eq!(
                built.map(|(id, _)| id == play),
                fresh.then_some(true),
                "{path}: the fresh build"
            );
            if !lives {
                assert_eq!(
                    mgr.label("k1"),
                    "k1",
                    "{path}: re-labelled onto the play id"
                );
            }
        }
    }

    #[test]
    fn a_failed_restream_tears_the_runtime_down_and_builds_fresh() {
        let (mut mgr, warm) = warm_manager();
        restream_claim(&mut mgr, &warm);
        warm.adopted.recv_timeout(WAIT).unwrap();
        let exited = mgr.running["k1"].exited.clone();
        mgr.restreamed(
            "k1",
            Err(RestreamFailure::new("transport", "no webrtcbin")),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(mgr.running["k1"].stop.load(Ordering::Relaxed));
        assert!(!mgr.running["k1"].live(), "its end is a declined runtime's");
        assert_eq!(mgr.label("k1"), "k1");
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p1");
        assert!(
            exited.load(Ordering::Relaxed),
            "built once the old runtime was gone"
        );
    }

    #[test]
    fn a_restream_past_its_deadline_builds_fresh_and_a_late_answer_is_ignored() {
        let (mut mgr, warm) = warm_manager();
        restream_claim(&mut mgr, &warm);
        warm.adopted.recv_timeout(WAIT).unwrap();
        mgr.expire_restreams(Instant::now(), &warm.evt_tx, &diagnostic_sender());
        assert!(
            !mgr.running["k1"].stop.load(Ordering::Relaxed),
            "not yet due"
        );
        mgr.expire_restreams(
            Instant::now() + ADOPT_RESTREAM_DEADLINE + Duration::from_millis(1),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(mgr.running["k1"].stop.load(Ordering::Relaxed));
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p1");
        mgr.restreamed(
            "k1",
            Ok(Duration::from_secs(6)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert_eq!(mgr.label("k1"), "k1", "a late success re-labels nothing");
    }

    fn stop(mgr: &mut SessionManager, warm: &Warm, id: &str) -> Option<AgentMsg> {
        mgr.handle_control(
            ControlMsg::SessionStop {
                id: format!("stop-{id}"),
                session_id: id.into(),
                reason: "user_requested".into(),
            },
            &warm.evt_tx,
            &diagnostic_sender(),
        )
    }

    /// The play id was handed to nothing: no handle, no pending start, no label onto it.
    fn assert_play_not_adopted(mgr: &SessionManager) {
        assert_eq!(
            mgr.label("k1"),
            "k1",
            "the runtime was re-labelled onto the play id"
        );
        assert!(!mgr.pending.contains_key("p1"));
        assert!(mgr.running["k1"].restreaming.is_none());
        assert!(
            !mgr.running["k1"].live(),
            "its end is a declined runtime's, under k1"
        );
    }

    // Amendment 59: during a restream the play id is still a session of that runtime.
    #[test]
    fn a_stop_for_the_play_id_mid_restream_ends_it_and_declines_the_runtime() {
        let (mut mgr, warm) = warm_manager();
        restream_claim(&mut mgr, &warm);
        warm.adopted.recv_timeout(WAIT).unwrap();
        assert!(acked(stop(&mut mgr, &warm, "p1")));
        assert_play_not_adopted(&mgr);
        assert!(mgr.running["k1"].stop.load(Ordering::Relaxed));
        let reported = mgr.home_cleanup_reports.iter().any(|m| {
            matches!(m, AgentMsg::SessionState { session_id, state, .. }
                if session_id == "p1" && state == "stopped")
        });
        assert!(
            reported,
            "p1's stop is reported: {:?}",
            mgr.home_cleanup_reports
        );
        // The runner's late answer re-labels nothing, and nothing is built.
        mgr.restreamed(
            "k1",
            Ok(Duration::from_millis(10)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert_play_not_adopted(&mgr);
        assert!(warm.started.try_recv().is_err());
    }

    #[test]
    fn a_reconnect_mid_restream_relabels_nothing_and_builds_nothing() {
        let (mut mgr, warm) = warm_manager();
        restream_claim(&mut mgr, &warm);
        warm.adopted.recv_timeout(WAIT).unwrap();
        mgr.begin_connection(Vec::new(), Vec::new());
        assert_play_not_adopted(&mgr);
        assert!(mgr.running["k1"].stop.load(Ordering::Relaxed));
        mgr.restreamed(
            "k1",
            Ok(Duration::from_millis(10)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert_play_not_adopted(&mgr);
        assert!(warm.started.try_recv().is_err(), "nothing was built");
    }

    #[test]
    fn a_runtime_that_ends_mid_restream_builds_the_play_session_fresh() {
        let (mut mgr, warm) = warm_manager();
        restream_claim(&mut mgr, &warm);
        warm.adopted.recv_timeout(WAIT).unwrap();
        mgr.runtime_ended_mid_restream("k1", &warm.evt_tx, &diagnostic_sender());
        assert_play_not_adopted(&mgr);
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p1");
    }

    #[test]
    fn a_stop_for_the_runtimes_own_id_mid_restream_builds_the_play_session_fresh() {
        let (mut mgr, warm) = warm_manager();
        restream_claim(&mut mgr, &warm);
        warm.adopted.recv_timeout(WAIT).unwrap();
        assert!(acked(stop(&mut mgr, &warm, "k1")));
        assert_play_not_adopted(&mgr);
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p1");
    }

    // The event loop's timer: the failure branch is decided at the deadline itself, not
    // on the next heartbeat.
    #[tokio::test(start_paused = true)]
    async fn the_restream_timer_fires_at_its_deadline() {
        let begun = tokio::time::Instant::now();
        restream_timer(Some(begun.into_std() + ADOPT_RESTREAM_DEADLINE)).await;
        let waited = begun.elapsed();
        assert!(
            waited >= ADOPT_RESTREAM_DEADLINE
                && waited < ADOPT_RESTREAM_DEADLINE + Duration::from_millis(5),
            "fired after {waited:?}"
        );
        let never = tokio::time::timeout(Duration::from_secs(3600), restream_timer(None)).await;
        assert!(never.is_err(), "no restream in flight, no timer");
    }

    /// A claim at the park's size and bitrate, in HEVC: needs the encoder rebuilt, (c).
    fn rebuild_claim(mgr: &mut SessionManager, warm: &Warm, park: &str, play: &str) {
        parked(mgr, warm, park, (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.stream.codec = crate::session::Codec::H265;
        assert!(acked(start(mgr, warm, play, cfg, Some(park))));
    }

    /// The claim's runner ends before its answer drains, through one heartbeat: the reap's
    /// grace leaves the answer to settle the restream.
    fn runner_gone_before_its_answer(mgr: &mut SessionManager, warm: &Warm) {
        rebuild_claim(mgr, warm, "k1", "p1");
        warm.adopted.recv_timeout(WAIT).unwrap();
        mgr.running["k1"].stop.store(true, Ordering::Relaxed);
        wait_for_finished_thread(mgr, "k1");
        let (now, ttl) = (Instant::now(), PENDING_ASSIGNMENT_TTL);
        mgr.reconcile(
            now,
            RUNNER_REAP_GRACE,
            ttl,
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        mgr.expire_restreams(now, &warm.evt_tx, &diagnostic_sender());
    }

    // #1214 council round 3, R2-1: a runner's own answer, drained after it exited, decides
    // the restream: its encoder refusal keeps its step and is remembered for the epoch.
    #[test]
    fn a_runners_refusal_drained_after_it_exited_is_remembered() {
        let (mut mgr, warm) = warm_manager();
        runner_gone_before_its_answer(&mut mgr, &warm);
        let refused = RestreamFailure {
            step: "encoder",
            why: "vulkanh265enc refused caps".into(),
            deterministic: true,
        };
        mgr.restreamed("k1", Err(refused), &warm.evt_tx, &diagnostic_sender());
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p1");
        assert_eq!(
            mgr.failed_rebuilds.len(),
            1,
            "the encoder refusal was not remembered"
        );
    }

    // R2-1: an `Ok` drained after the runner exited is the adoption, not a failure.
    #[test]
    fn a_runners_success_drained_after_it_exited_adopts() {
        let (mut mgr, warm) = warm_manager();
        runner_gone_before_its_answer(&mut mgr, &warm);
        let took = Ok(Duration::from_millis(30));
        mgr.restreamed("k1", took, &warm.evt_tx, &diagnostic_sender());
        assert_eq!(mgr.label("k1"), "p1", "the adoption was failed");
        assert!(warm.started.try_recv().is_err(), "built fresh");
    }

    // R2-3: a held runtime mid-restream is bounded by the restream's deadline, not the held TTL.
    #[test]
    fn the_held_ttl_does_not_stop_a_runtime_mid_restream() {
        let (mut mgr, warm) = warm_manager();
        restream_claim(&mut mgr, &warm);
        warm.adopted.recv_timeout(WAIT).unwrap();
        let since = Instant::now() - HELD_RUNTIME_TTL - Duration::from_secs(1);
        mgr.running.get_mut("k1").unwrap().held = Some(Held {
            since,
            released: false,
        });
        let ttl = PENDING_ASSIGNMENT_TTL;
        mgr.reconcile(
            Instant::now(),
            RUNNER_REAP_GRACE,
            ttl,
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        let h = &mgr.running["k1"];
        assert!(!h.stop.load(Ordering::Relaxed), "stopped mid-restream");
        assert!(h.restreaming.is_some());
    }

    // R2-2: a drain that drops an adoption reports its play session failed, retired in the
    // ledger first.
    #[test]
    fn a_drain_reports_the_play_session_it_dropped_mid_adoption() {
        let directory = tempfile::tempdir().unwrap();
        for ledgered in [false, true] {
            let (mut mgr, warm) = warm_manager();
            if ledgered {
                let mut ledger =
                    crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
                        directory.path().join("ledger"),
                    )
                    .unwrap();
                assert!(ledger.record_active("p1").unwrap());
                mgr.home_cleanup = Some(ledger);
            }
            restream_claim(&mut mgr, &warm);
            warm.adopted.recv_timeout(WAIT).unwrap();
            let reports = mgr.begin_drain();
            let failed = reports.iter().any(|m| {
                matches!(m, AgentMsg::SessionState { session_id, state, error, .. }
                    if session_id == "p1" && state == "failed"
                        && error.as_deref() == Some(DRAIN_FAILURE))
            });
            assert!(failed, "ledgered={ledgered}: {reports:?}");
            if let Some(ledger) = &mgr.home_cleanup {
                assert_eq!(
                    ledger.state("p1"),
                    Some(crate::home_cleanup::TerminalKind::Failed)
                );
            }
        }
    }

    #[test]
    fn another_codec_asks_the_runner_for_a_rebuild() {
        let (mut mgr, warm) = warm_manager();
        rebuild_claim(&mut mgr, &warm, "k1", "p1");
        let (runner, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        assert_eq!(runner, "k1");
        assert_eq!(
            req.restream.map(|s| s.codec),
            Some(crate::session::Codec::H265)
        );
        assert_eq!(mgr.label("k1"), "k1", "no report under the play id yet");
        assert!(warm.started.try_recv().is_err(), "nothing was built");
    }

    // An element, caps or encoder-creation failure is the hardware's answer: the next
    // adoption needing the same rebuild builds fresh at once, until the epoch ends.
    #[test]
    fn a_failed_encoder_rebuild_is_remembered_for_the_epoch() {
        let (mut mgr, warm) = warm_manager();
        rebuild_claim(&mut mgr, &warm, "k1", "p1");
        warm.adopted.recv_timeout(WAIT).unwrap();
        mgr.restreamed(
            "k1",
            Err(RestreamFailure {
                step: "encoder",
                why: "vulkanh265enc refused caps".into(),
                deterministic: true,
            }),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p1");

        rebuild_claim(&mut mgr, &warm, "k2", "p2");
        assert!(
            warm.adopted.try_recv().is_err(),
            "the rebuild is not tried again"
        );
        assert!(mgr.running["k2"].stop.load(Ordering::Relaxed));
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p2");

        mgr.begin_connection(Vec::new(), Vec::new());
        assert!(mgr.failed_rebuilds.is_empty(), "a new epoch tries again");
    }

    // A busy NVENC or a missed deadline depends on load: never remembered.
    #[test]
    fn a_load_dependent_rebuild_failure_is_not_remembered() {
        // "encoder" here is a start failure or a lost device: not deterministic.
        for step in ["nvenc_drain", "deadline", "encoder_family", "encoder"] {
            let (mut mgr, warm) = warm_manager();
            rebuild_claim(&mut mgr, &warm, "k1", "p1");
            warm.adopted.recv_timeout(WAIT).unwrap();
            mgr.restreamed(
                "k1",
                Err(RestreamFailure::new(step, "x")),
                &warm.evt_tx,
                &diagnostic_sender(),
            );
            assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p1");
            assert!(mgr.failed_rebuilds.is_empty(), "{step} recorded");
        }
    }

    #[test]
    fn an_in_place_swap_reaches_the_runner() {
        let (mut mgr, warm) = warm_manager();
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        let reply = mgr.handle_control(
            ControlMsg::SessionSwapApp {
                id: "swap".into(),
                session_id: "p1".into(),
                app: AppSpec::default(),
                in_place: true,
                swap_id: None,
            },
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(acked(reply));
        let (_, req) = warm.swaps.recv_timeout(WAIT).unwrap();
        assert!(req.in_place);
    }

    /// The runner thread is done, as the terminal proof requires; it stays in its handle.
    fn wait_finished(mgr: &SessionManager, id: &str) {
        let deadline = Instant::now() + WAIT;
        while !mgr.running[id]
            .thread
            .as_ref()
            .is_some_and(|thread| thread.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "the runner of {id} never finished"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_runtimes_cleanup_proof_covers_the_sessions_it_served() {
        let directory = tempfile::tempdir().unwrap();
        let (mut mgr, warm) = warm_manager();
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            directory.path().join("ledger"),
        )
        .unwrap();
        for id in ["p0", "p1"] {
            ledger.record_active(id).unwrap();
        }
        mgr.home_cleanup = Some(ledger);
        let retired = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = retired.clone();
        mgr.home_source_retire = Some(Arc::new(move |id: &str| {
            seen.lock().unwrap().push(id.to_string());
            true
        }));
        held(&mut mgr, &warm, "p0");
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("p0"))));
        warm.adopted.recv_timeout(WAIT).unwrap();
        mgr.running["p1"].stop.store(true, Ordering::Relaxed);
        wait_finished(&mgr, "p1");
        let proof = mgr.prove_home_terminal(
            "p1",
            SessionEvent::Stopped {
                bytes_used: None,
                detail: None,
            },
            None,
        );
        assert!(
            matches!(proof, Some(AgentMsg::SessionState { ref state, ref session_id, .. })
            if state == "stopped" && session_id == "p1")
        );
        assert_eq!(
            *retired.lock().unwrap(),
            ["p0"],
            "the containers carry the runtime's id"
        );
        let ledger = mgr.home_cleanup.as_ref().unwrap();
        for id in ["p0", "p1"] {
            assert_eq!(
                ledger.state(id),
                Some(crate::home_cleanup::TerminalKind::Stopped)
            );
        }
    }

    /// A held `p0` is released by `release`; its runner's way out is routed as the event loop
    /// routes it. Exactly one cleanup-proven `stopped` goes out, once the container is gone, and
    /// a recovery stop for the id afterwards is answered the same way.
    fn released_with_proof(release: impl FnOnce(&mut SessionManager, &Warm, Instant)) {
        let directory = tempfile::tempdir().unwrap();
        let (mut mgr, warm) = warm_manager();
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            directory.path().join("ledger"),
        )
        .unwrap();
        ledger.record_active("p0").unwrap();
        mgr.home_cleanup = Some(ledger);
        let gone = Arc::new(AtomicBool::new(false));
        let container_gone = gone.clone();
        mgr.home_source_retire = Some(Arc::new(move |_: &str| {
            container_gone.load(Ordering::Relaxed)
        }));
        held(&mut mgr, &warm, "p0");
        assert_eq!(
            mgr.home_cleanup.as_ref().unwrap().state("p0"),
            None,
            "held is no proof"
        );
        let since = mgr.running["p0"].held.unwrap().since;
        release(&mut mgr, &warm, since);
        assert!(mgr.running["p0"].stop.load(Ordering::Relaxed));
        assert!(mgr.running["p0"].held.unwrap().released);

        let stopped = SessionEvent::Stopped {
            bytes_used: None,
            detail: None,
        };
        assert!(matches!(
            mgr.held_report("p0", &SessionEvent::Stopping),
            Some(None)
        ));
        wait_finished(&mgr, "p0");
        assert!(
            matches!(mgr.held_report("p0", &stopped), Some(None)),
            "no proof while the container is still there"
        );
        let later = since + HELD_RUNTIME_TTL + Duration::from_secs(1);
        assert!(mgr
            .reconcile(
                later,
                RUNNER_REAP_GRACE,
                PENDING_ASSIGNMENT_TTL,
                &mpsc::channel(8).0,
                &diagnostic_sender()
            )
            .is_empty());
        // A recovery stop meanwhile changes nothing and reports nothing.
        let reply = mgr.handle_control(
            ControlMsg::SessionStop {
                id: "again".into(),
                session_id: "p0".into(),
                reason: "error".into(),
            },
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(acked(reply));
        assert!(mgr.home_cleanup_reports.is_empty());

        gone.store(true, Ordering::Relaxed);
        let proofs: Vec<serde_json::Value> = mgr
            .reconcile(
                later,
                RUNNER_REAP_GRACE,
                PENDING_ASSIGNMENT_TTL,
                &mpsc::channel(8).0,
                &diagnostic_sender(),
            )
            .into_iter()
            .map(|m| serde_json::to_value(m).unwrap())
            .collect();
        assert_eq!(proofs.len(), 1, "{proofs:?}");
        assert_eq!(proofs[0]["type"], "session_state");
        assert_eq!(proofs[0]["session_id"], "p0");
        assert_eq!(proofs[0]["state"], "stopped");
        assert!(proofs[0].get("runtime_held").is_none());
        assert!(mgr
            .reconcile(
                later,
                RUNNER_REAP_GRACE,
                PENDING_ASSIGNMENT_TTL,
                &mpsc::channel(8).0,
                &diagnostic_sender()
            )
            .is_empty());
        assert!(!mgr.running.contains_key("p0"));
        assert_eq!(
            mgr.home_cleanup.as_ref().unwrap().state("p0"),
            Some(crate::home_cleanup::TerminalKind::Stopped)
        );

        let reply = mgr.handle_control(
            ControlMsg::SessionStop {
                id: "recovery".into(),
                session_id: "p0".into(),
                reason: "error".into(),
            },
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(acked(reply));
        let answers: Vec<serde_json::Value> = mgr
            .home_cleanup_reports
            .drain(..)
            .map(|m| serde_json::to_value(m).unwrap())
            .collect();
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0]["session_id"], "p0");
        assert_eq!(answers[0]["state"], "stopped");
    }

    #[test]
    fn a_runtime_released_by_a_stop_sends_one_proven_stopped_once_its_container_is_gone() {
        released_with_proof(|mgr, warm, _| {
            let reply = mgr.handle_control(
                ControlMsg::SessionStop {
                    id: "release".into(),
                    session_id: "p0".into(),
                    reason: "parked_superseded".into(),
                },
                &warm.evt_tx,
                &diagnostic_sender(),
            );
            assert!(acked(reply));
            assert!(
                mgr.home_cleanup_reports.is_empty(),
                "nothing before the cleanup"
            );
        });
    }

    #[test]
    fn a_runtime_released_after_30_s_sends_one_proven_stopped_once_its_container_is_gone() {
        released_with_proof(|mgr, _, since| {
            assert!(mgr
                .reconcile(
                    since + HELD_RUNTIME_TTL,
                    RUNNER_REAP_GRACE,
                    PENDING_ASSIGNMENT_TTL,
                    &mpsc::channel(8).0,
                    &diagnostic_sender()
                )
                .is_empty());
        });
    }

    /// Writes captured tracing output where a test can read it back.
    #[derive(Clone, Default)]
    struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLog {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = CapturedLog;
        fn make_writer(&'a self) -> CapturedLog {
            self.clone()
        }
    }

    /// #1451: a stop that lands between the assign and the start drops the
    /// pending-only assignment, so the launch the control plane is about to start
    /// no longer exists. Without a line for it, that launch reads as a start the
    /// agent refused for no reason.
    ///
    /// Both arms are exercised, because both are real: an agent with the
    /// home-cleanup ledger retires the id and reports the stopped row itself, and
    /// one that registered without it (an unverified identity directory) can only
    /// log — the control plane ends that row on the refusal (#940).
    #[test]
    fn a_stop_that_drops_a_pending_assignment_says_so() {
        for ledger in [false, true] {
            let (mut mgr, warm) = warm_manager();
            let dir = tempfile::tempdir().unwrap();
            if ledger {
                mgr.home_cleanup = Some(
                    crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
                        dir.path().join("ledger"),
                    )
                    .unwrap(),
                );
            }
            mgr.pending.insert(
                "p0".to_string(),
                PendingAssignment {
                    cfg: steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080)),
                    assigned_at: Instant::now(),
                    preparation: None,
                    gpu_index: 0,
                    adopt: None,
                },
            );
            let captured = CapturedLog::default();
            let reply = {
                let _guard = crate::test_log::begin(&captured.0);
                mgr.handle_control(
                    ControlMsg::SessionStop {
                        id: "stop".into(),
                        session_id: "p0".into(),
                        reason: "user_requested".into(),
                    },
                    &warm.evt_tx,
                    &diagnostic_sender(),
                )
            };
            assert!(acked(reply));
            assert!(
                mgr.pending.is_empty(),
                "ledger={ledger}: the assignment is gone"
            );
            let text = captured.text();
            assert!(
                text.contains("stop dropped a pending assignment"),
                "ledger={ledger}: the drop is not logged: {text}"
            );
            let reports: Vec<serde_json::Value> = mgr
                .home_cleanup_reports
                .drain(..)
                .map(|m| serde_json::to_value(m).unwrap())
                .collect();
            if ledger {
                assert_eq!(reports.len(), 1, "{reports:?}");
                assert_eq!(reports[0]["session_id"], "p0");
                assert_eq!(reports[0]["state"], "stopped");
            } else {
                assert!(
                    reports.is_empty(),
                    "a ledger-less agent reports nothing for the dropped id: {reports:?}"
                );
            }
        }
    }

    #[test]
    fn without_rh05_a_released_runtime_sends_nothing() {
        let (mut mgr, warm) = warm_manager();
        held(&mut mgr, &warm, "p0");
        mgr.running["p0"].stop.store(true, Ordering::Relaxed);
        mgr.running
            .get_mut("p0")
            .unwrap()
            .held
            .as_mut()
            .unwrap()
            .released = true;
        let stopped = SessionEvent::Stopped {
            bytes_used: None,
            detail: None,
        };
        assert!(matches!(mgr.held_report("p0", &stopped), Some(None)));
        assert!(!mgr.running.contains_key("p0"));
        assert!(
            mgr.held_report("p1", &stopped).is_none(),
            "a session is not routed here"
        );
    }

    #[test]
    fn launch_progress_rides_on_app_booting() {
        let (mut mgr, _warm) = warm_manager();
        let msg =
            serde_json::to_value(mgr.on_event("p1", SessionEvent::LaunchProgress(42))).unwrap();
        assert_eq!(msg["state"], "running");
        assert_eq!(msg["detail"], "app booting");
        assert_eq!(
            msg["launch_progress"],
            serde_json::json!({"step":"shaders","percent":42})
        );
        let plain = serde_json::to_value(mgr.on_event("p1", SessionEvent::AppBooting)).unwrap();
        assert!(plain.get("launch_progress").is_none());
    }

    /// #749: `AppBooting` is a fresh app launch's first `running` report: it carries detail
    /// `app booting` and ends the launch's quiet period. The runner's order (no plain
    /// `Running`) is pinned by `takeover_tests::warm_steam`.
    #[test]
    fn app_booting_is_the_first_running_report_and_ends_the_launch() {
        let (mut mgr, warm) = warm_manager();
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        assert!(!mgr.running["p0"].reached_running);
        let seen = as_wire(mgr.relay("p0", SessionEvent::AppBooting));
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0]["state"], "running");
        assert_eq!(seen[0]["detail"], "app booting");
        assert!(
            mgr.running["p0"].reached_running,
            "app booting is the launch's running report"
        );
    }

    #[test]
    fn an_unknown_session_kind_is_refused() {
        let (mut mgr, warm) = warm_manager();
        let assign: ControlMsg = serde_json::from_value(serde_json::json!({
            "type": "session_assign", "id": "c1", "session_id": "s1", "gpu_index": 0,
            "kind": "lurking",
            "stream": {"width": 1920, "height": 1080, "fps": 60,
                "bitrate_kbps": 15000, "h264_profile": "constrained-baseline"}
        }))
        .unwrap();
        let reply = mgr.handle_control(assign, &warm.evt_tx, &diagnostic_sender());
        assert!(
            matches!(reply, Some(AgentMsg::Ack { ok: false, error: Some(ref e), .. })
            if e == "unknown session kind")
        );
        assert!(mgr.pending.is_empty());
    }

    fn as_wire(msgs: Vec<AgentMsg>) -> Vec<serde_json::Value> {
        msgs.into_iter()
            .map(|m| serde_json::to_value(m).unwrap())
            .collect()
    }

    /// #1795: what the control plane receives for the idle reap of a session nobody
    /// connected to: one `failed` with its code, and no app probe is asked for.
    #[test]
    fn a_never_connected_reap_reaches_the_control_plane_as_one_failed_with_its_code() {
        let never = || SessionEvent::AppFailed {
            reason: "idle: transport never established".to_string(),
            reason_code: crate::session::runner::REASON_CLIENT_NEVER_CONNECTED,
            app_log_tail: Vec::new(),
        };
        for negotiated in [true, false] {
            let (mut mgr, warm) = warm_manager();
            mgr.lifecycle_v1 = negotiated;
            let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
            assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
            warm.started.recv_timeout(WAIT).unwrap();
            mgr.relay("p0", SessionEvent::Running);
            let out = as_wire(mgr.relay("p0", never()));
            let states: Vec<_> = out
                .iter()
                .filter(|m| m["type"] == "session_state")
                .collect();
            assert_eq!(states.len(), 1, "{out:?}");
            let failed = states[0];
            assert_eq!(failed["state"], "failed");
            assert_eq!(failed["error"], "idle: transport never established");
            assert_eq!(failed["reason_code"], "client_never_connected");
            assert!(failed.get("app_log_tail").is_none(), "{failed}");
            if negotiated {
                assert_eq!(failed["end_reason"], "idle_timeout");
            } else {
                assert!(failed.get("end_reason").is_none(), "{failed}");
            }
        }
        let (reason, app_failed) = launch_failure(&never()).unwrap();
        assert!(!app_failed, "an absent client is no fault of the app");
        assert!(host_probe::launch_failure::explains(&reason, app_failed).is_empty());
    }

    /// #1863: a report whose send fails is kept and sent on the next connection, whether the
    /// failing send was the report's own or that of a trace event flushed ahead of it.
    #[tokio::test]
    async fn a_never_connected_report_whose_send_fails_goes_out_on_the_next_connection() {
        for (ledgered, traced) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("ledger {ledgered}, trace pending {traced}");
            let directory = tempfile::tempdir().unwrap();
            let (mut mgr, warm) = warm_manager();
            mgr.lifecycle_v1 = true;
            if ledgered {
                let mut ledger =
                    crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
                        directory.path().join("ledger"),
                    )
                    .unwrap();
                ledger.record_active("p0").unwrap();
                mgr.home_cleanup = Some(ledger);
                mgr.home_source_retire = Some(Arc::new(|_: &str| true));
            }
            let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
            assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
            warm.started.recv_timeout(WAIT).unwrap();
            mgr.relay("p0", SessionEvent::Running);
            mgr.running["p0"].stop.store(true, Ordering::Relaxed);
            wait_finished(&mgr, "p0");

            let (trace_tx, trace_rx) = mpsc::channel(1);
            if traced {
                let trace = crate::session::runner::TraceEvent {
                    ts_unix_ms: 1,
                    event: "transport.failed",
                    payload: serde_json::json!({}),
                };
                trace_tx.try_send(("p0".to_string(), trace)).unwrap();
            }
            let mut dead = Box::pin(futures_util::sink::unfold((), |(), _msg: Message| async {
                Err::<(), tungstenite::Error>(tungstenite::Error::ConnectionClosed)
            }));
            let sent = send_report(
                &mut dead,
                &mut mgr,
                &mut Some(trace_rx),
                &warm.evt_tx,
                "p0",
                SessionEvent::AppFailed {
                    reason: "idle: transport never established".to_string(),
                    reason_code: crate::session::runner::REASON_CLIENT_NEVER_CONNECTED,
                    app_log_tail: Vec::new(),
                },
            )
            .await;
            assert!(sent.is_err(), "{case}: the socket was dead");
            assert!(
                mgr.running_ids().is_empty(),
                "{case}: the next heartbeat omits it, so only the report can say why"
            );

            mgr.begin_connection(Vec::new(), Vec::new());
            let replay = as_wire(mgr.undelivered_proofs());
            assert_eq!(replay.len(), 1, "{case}: {replay:?}");
            assert_eq!(replay[0]["session_id"], "p0", "{case}");
            assert_eq!(replay[0]["state"], "failed", "{case}");
            assert_eq!(replay[0]["reason_code"], "client_never_connected", "{case}");
            assert_eq!(replay[0]["end_reason"], "idle_timeout", "{case}");
            assert_eq!(
                replay[0]["error"], "idle: transport never established",
                "{case}"
            );
            mgr.proof_delivered(&mgr.undelivered_proofs()[0], &warm.evt_tx);
            assert!(
                mgr.undelivered_proofs().is_empty(),
                "{case}: sent once, never again"
            );
        }
    }

    /// A report that was sent is not kept: the next connection must not repeat it.
    #[tokio::test]
    async fn a_sent_terminal_report_is_not_kept_for_the_next_connection() {
        let (mut mgr, warm) = warm_manager();
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.running["p0"].stop.store(true, Ordering::Relaxed);
        let mut live = Box::pin(futures_util::sink::unfold((), |(), _msg: Message| async {
            Ok::<(), tungstenite::Error>(())
        }));
        let sent = send_report(
            &mut live,
            &mut mgr,
            &mut None,
            &warm.evt_tx,
            "p0",
            SessionEvent::Failed("encoder lost".to_string()),
        )
        .await
        .unwrap();
        assert!(
            matches!(sent.as_slice(), [AgentMsg::SessionState { state, .. }] if state == "failed"),
            "{sent:?}"
        );
        assert!(mgr.undelivered_proofs().is_empty());
    }

    /// #1862: the never-connected reap's `stopping` goes out only where the control plane
    /// echoed `idle_reap_stopping_v1`, and a stop during the teardown still ends it `failed`.
    #[test]
    fn a_never_connected_reap_reports_stopping_only_where_the_control_plane_echoed_it() {
        let states = |out: Vec<AgentMsg>| -> Vec<serde_json::Value> {
            as_wire(out)
                .into_iter()
                .filter(|m| m["type"] == "session_state")
                .collect()
        };
        for echoed in [true, false] {
            let (mut mgr, warm) = warm_manager();
            mgr.lifecycle_v1 = true;
            mgr.idle_reap_stopping = echoed;
            let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
            assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
            warm.started.recv_timeout(WAIT).unwrap();
            mgr.relay("p0", SessionEvent::Running);

            let stopping = states(mgr.relay("p0", SessionEvent::StoppingUnconnected));
            if echoed {
                assert_eq!(stopping.len(), 1, "{stopping:?}");
                assert_eq!(stopping[0]["state"], "stopping");
                assert_eq!(stopping[0]["end_reason"], "idle_timeout");
                assert!(stopping[0]["error"].is_null(), "{stopping:?}");
                assert!(stopping[0]["reason_code"].is_null(), "{stopping:?}");
            } else {
                assert!(stopping.is_empty(), "{stopping:?}");
            }

            stop(&mut mgr, &warm, "p0");
            let failed = states(mgr.relay(
                "p0",
                SessionEvent::AppFailed {
                    reason: "idle: transport never established".to_string(),
                    reason_code: crate::session::runner::REASON_CLIENT_NEVER_CONNECTED,
                    app_log_tail: Vec::new(),
                },
            ));
            assert_eq!(failed.len(), 1, "{failed:?}");
            assert_eq!(failed[0]["state"], "failed");
            assert_eq!(failed[0]["reason_code"], "client_never_connected");
        }
    }

    /// What the control plane receives for the runner's held exit, in order: the old
    /// viewer's bye, then the held stop, and no `stopping` (a `stopping` row is never parked).
    #[test]
    fn a_held_game_exit_reaches_the_control_plane_as_bye_then_the_held_stop() {
        let (mut mgr, warm) = warm_manager();
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.relay("p0", SessionEvent::Running);
        let mut seen = Vec::new();
        for event in [
            SessionEvent::Signaling(crate::session::signaling::SignalMsg::Bye),
            SessionEvent::Held,
        ] {
            seen.extend(as_wire(mgr.relay("p0", event)));
        }
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0]["type"], "signaling");
        assert_eq!(seen[0]["session_id"], "p0");
        assert_eq!(seen[0]["msg"], serde_json::json!({"type": "bye"}));
        assert_eq!(seen[1]["type"], "session_state");
        assert_eq!(seen[1]["state"], "stopped");
        assert_eq!(seen[1]["detail"], "game exited");
        assert_eq!(seen[1]["runtime_held"], true);
        // The runner's own end afterwards is the release, not another report.
        assert!(mgr.relay("p0", SessionEvent::Stopping).is_empty());
    }

    #[test]
    fn a_play_claim_does_not_adopt_a_runtime_whose_helper_never_connected() {
        let (mut mgr, warm) = warm_manager();
        assert!(acked(start(
            &mut mgr,
            &warm,
            "k1",
            steam_cfg(SessionKind::Parked, "-silent", (1920, 1080)),
            None
        )));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event("k1", SessionEvent::Running);
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("k1"))));
        assert!(mgr.running["k1"].stop.load(Ordering::Relaxed), "torn down");
        assert_eq!(
            warm.started.recv_timeout(WAIT).unwrap().0,
            "p1",
            "built fresh"
        );
        assert!(warm.adopted.try_recv().is_err());

        // A parked session needs no helper of its own to take a held runtime over.
        let (mut mgr, warm) = warm_manager();
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event("p0", SessionEvent::Running);
        mgr.on_event("p0", SessionEvent::Held);
        let cfg = steam_cfg(SessionKind::Parked, "-silent", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "k2", cfg, Some("p0"))));
        assert_eq!(
            warm.adopted.recv_timeout(WAIT).unwrap().1.kind,
            Some(SessionKind::Parked)
        );
    }

    /// The process's one tools store for agent tests, with one installed tool per test that needs
    /// a real hold (each test removes only its own).
    fn test_tools_store() -> &'static Arc<crate::compat_tools::install::ToolStore> {
        crate::compat_tools::test_store(|| {
            let root = tempfile::tempdir().unwrap().keep();
            let tools: Vec<serde_json::Value> = ["GE-Proton9-99", "GE-Proton9-98", "GE-Proton9-97"]
                .iter()
                .map(|t| {
                    std::fs::create_dir_all(root.join("tools").join(t)).unwrap();
                    serde_json::json!({"name": t, "tag": t, "sha512": "c".repeat(128),
                        "bytes": 1, "state": "installed"})
                })
                .collect();
            let record = serde_json::json!({ "tools": tools });
            std::fs::write(root.join("record.json"), record.to_string()).unwrap();
            crate::compat_tools::install::ToolStore::open(&root, &[], false).unwrap()
        })
    }

    /// A `compat_tools.converge` removal of `tool` from [`test_tools_store`].
    fn remove_test_tool(tool: &str) -> crate::jobs::JobOutcome {
        use crate::jobs::JobRunner as _;
        // The store's record update is not atomic across threads (production runs one converge
        // job at a time), so tests sharing the process's one store remove one at a time.
        static ONE_REMOVAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE_REMOVAL.lock().unwrap_or_else(|e| e.into_inner());
        struct NoSource;
        impl crate::compat_tools::fetch::Source for NoSource {
            fn get(
                &self,
                _: &str,
            ) -> Result<crate::compat_tools::fetch::Hop, crate::compat_tools::fetch::HopError>
            {
                Err(crate::compat_tools::fetch::HopError::Other(
                    "no network in tests".into(),
                ))
            }
        }
        crate::compat_tools::install::ConvergeRunner::new(
            test_tools_store().clone(),
            Arc::new(NoSource),
            Arc::new(|| {}),
        )
        .run(
            &serde_json::json!({"action": "remove", "tool_id": null, "name": tool,
                "sha512": "c".repeat(128)}),
            &crate::jobs::AbortFlag::new(),
        )
    }

    /// A play session whose claim restreams a parked runtime keeps the claimed hold while the
    /// restream is in flight, whatever recounts the sessions meanwhile, and runs with it after.
    #[test]
    fn a_restreaming_claim_keeps_its_tool_hold_through_a_session_recount() {
        const TOOL: &str = "GE-Proton9-98";
        test_tools_store();
        let (mut mgr, warm) = warm_manager();
        let hold = |mgr: &SessionManager, sid: &str, parked: bool| {
            let mut env = BTreeMap::new();
            let sent = serde_json::json!({"mount": [TOOL], "entries": []});
            crate::compat_tools::apply_assign(&mut env, Some(&sent), sid, parked, mgr.hold_owner)
        };
        // Ids no other test uses: holds live in the process's one store, released by session id.
        let mut cfg = steam_cfg(SessionKind::Parked, "-silent", (1920, 1080));
        cfg.container.as_mut().unwrap().compat_tools = hold(&mgr, "k1073", true);
        assert!(acked(start(&mut mgr, &warm, "k1073", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event("k1073", SessionEvent::Running);
        mgr.running["k1073"].metrics.set_launch_helper_connected();
        let mut play = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        play.container.as_mut().unwrap().compat_tools = hold(&mgr, "p1073", false);
        play.stream.bitrate_kbps = mgr.running["k1073"].stream.bitrate_kbps / 2;
        assert!(acked(start(&mut mgr, &warm, "p1073", play, Some("k1073"))));
        assert!(
            warm.adopted
                .recv_timeout(WAIT)
                .unwrap()
                .1
                .restream
                .is_some(),
            "restreaming"
        );
        mgr.note_session_count();
        mgr.restreamed(
            "k1073",
            Ok(Duration::from_millis(40)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(mgr.running.contains_key("p1073"), "adopted");
        assert_eq!(
            remove_test_tool(TOOL),
            crate::jobs::JobOutcome::Deferred("in_use".into()),
            "the adopted play session runs with its tool held"
        );
        crate::compat_tools::release("p1073");
        assert!(matches!(
            remove_test_tool(TOOL),
            crate::jobs::JobOutcome::Succeeded(_)
        ));
    }

    /// A restream's claim moves the hold to the play id, so declining the runtime (a reconnect,
    /// a stop, a failed restream) must give it its own hold back: a tool removed while the
    /// declined runtime stops would delete files its container still bind-mounts (#1160).
    #[test]
    fn a_declined_restreaming_runtime_holds_its_tools_until_it_is_gone() {
        const TOOL: &str = "GE-Proton9-97";
        test_tools_store();
        let (mut mgr, warm) = warm_manager();
        let hold = |mgr: &SessionManager, sid: &str, parked: bool| {
            let mut env = BTreeMap::new();
            let sent = serde_json::json!({"mount": [TOOL], "entries": []});
            crate::compat_tools::apply_assign(&mut env, Some(&sent), sid, parked, mgr.hold_owner)
        };
        // Ids no other test uses: holds live in the process's one store, released by session id.
        let mut cfg = steam_cfg(SessionKind::Parked, "-silent", (1920, 1080));
        cfg.container.as_mut().unwrap().compat_tools = hold(&mgr, "k1160", true);
        assert!(acked(start(&mut mgr, &warm, "k1160", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event("k1160", SessionEvent::Running);
        mgr.running["k1160"].metrics.set_launch_helper_connected();
        let mut play = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        play.container.as_mut().unwrap().compat_tools = hold(&mgr, "p1160", false);
        play.stream.bitrate_kbps = mgr.running["k1160"].stream.bitrate_kbps / 2;
        assert!(acked(start(&mut mgr, &warm, "p1160", play, Some("k1160"))));
        assert!(warm
            .adopted
            .recv_timeout(WAIT)
            .unwrap()
            .1
            .restream
            .is_some());
        // Reconnect: the play id is dropped, the runtime is declined and starts stopping.
        mgr.begin_connection(Vec::new(), Vec::new());
        assert!(mgr.running["k1160"].stop.load(Ordering::Relaxed));
        mgr.note_session_count();
        assert_eq!(
            remove_test_tool(TOOL),
            crate::jobs::JobOutcome::Deferred("in_use".into()),
            "the stopping runtime still mounts its tool"
        );
        // Its terminal report drops it: the hold goes with it.
        mgr.drop_running("k1160");
        assert!(matches!(
            remove_test_tool(TOOL),
            crate::jobs::JobOutcome::Succeeded(_)
        ));
    }

    /// A session's tool hold is made at assign and survives a decline of any kind into the fresh
    /// build: with a real tools store, a removal of that tool defers `in_use`.
    #[test]
    fn a_declined_adoption_keeps_the_sessions_own_tool_hold() {
        const TOOL: &str = "GE-Proton9-99";
        test_tools_store();
        let remove = || remove_test_tool(TOOL);

        // Ids no other test uses: holds live in the process's one store, released by session id.
        let (mut mgr, warm) = warm_manager();
        assert!(acked(start(
            &mut mgr,
            &warm,
            "k1071",
            steam_cfg(SessionKind::Parked, "-silent", (1920, 1080)),
            None
        )));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event("k1071", SessionEvent::Running);
        // The play claim's assign holds its tool, as `session_assign` does.
        let mut env = BTreeMap::new();
        let mounted = crate::compat_tools::apply_assign(
            &mut env,
            Some(&serde_json::json!({"mount": [TOOL], "entries": []})),
            "p1071",
            false,
            mgr.hold_owner,
        );
        assert_eq!(mounted, vec![TOOL.to_string()]);
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.container.as_mut().unwrap().compat_tools = mounted;
        // Declined (its launch helper never connected), so built fresh.
        assert!(acked(start(&mut mgr, &warm, "p1071", cfg, Some("k1071"))));
        assert_eq!(
            warm.started.recv_timeout(WAIT).unwrap().0,
            "p1071",
            "built fresh"
        );
        assert_eq!(
            remove(),
            crate::jobs::JobOutcome::Deferred("in_use".into()),
            "the fresh build mounts its tool held"
        );
        crate::compat_tools::release("p1071");
        assert!(matches!(remove(), crate::jobs::JobOutcome::Succeeded(_)));
    }

    /// The restream path (a claim on other stream settings) passes the same gate: a parked
    /// runtime whose tool is no longer Installed is declined before the runner is sent anything,
    /// and the claim builds fresh.
    #[test]
    fn a_restream_claim_on_a_runtime_whose_compat_tool_is_gone_builds_fresh() {
        let (mut mgr, warm) = warm_manager();
        let mut cfg = steam_cfg(SessionKind::Parked, "-silent", (1920, 1080));
        cfg.container.as_mut().unwrap().compat_tools = vec!["GE-Proton11-12-x86_64".into()];
        assert!(acked(start(&mut mgr, &warm, "k1072", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event("k1072", SessionEvent::Running);
        mgr.running["k1072"].metrics.set_launch_helper_connected();
        // Half the bitrate at the park's 1080p: a restream, not a plain adoption.
        let mut play = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        play.stream.bitrate_kbps = mgr.running["k1072"].stream.bitrate_kbps / 2;
        assert!(mgr.running["k1072"].needs_restream(&play.stream));
        // No tools store in tests: nothing is Installed, as after the tool's removal.
        assert!(acked(start(&mut mgr, &warm, "p1072", play, Some("k1072"))));
        assert!(
            warm.adopted
                .recv_timeout(Duration::from_millis(300))
                .is_err(),
            "the runner was sent nothing"
        );
        assert!(
            mgr.running["k1072"].stop.load(Ordering::Relaxed),
            "declined"
        );
        assert_eq!(
            warm.started.recv_timeout(WAIT).unwrap().0,
            "p1072",
            "built fresh"
        );
    }

    /// A runtime whose container mounts a compatibility tool that is no longer Installed (gone,
    /// or Removing) is never adopted: the claim builds fresh, through the ordinary decline.
    #[test]
    fn a_runtime_whose_compat_tool_is_gone_is_not_adopted() {
        let tool = |cfg: &mut SessionConfig| {
            cfg.container.as_mut().unwrap().compat_tools = vec!["GE-Proton11-12-x86_64".into()];
        };
        let (mut mgr, warm) = warm_manager();
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        tool(&mut cfg);
        assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event("p0", SessionEvent::Running);
        mgr.on_event("p0", SessionEvent::Held);
        // No tools store in tests: nothing is Installed, as after the tool's removal.
        let cfg = steam_cfg(SessionKind::Parked, "-silent", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "k2", cfg, Some("p0"))));
        assert!(mgr.running["p0"].stop.load(Ordering::Relaxed), "torn down");
        assert_eq!(
            warm.started.recv_timeout(WAIT).unwrap().0,
            "k2",
            "built fresh"
        );
        assert!(warm.adopted.try_recv().is_err());
    }

    /// A Steam config whose app is what the control plane sends (amendment 49): its
    /// `session_assign` app with the nine Region and Input keys over the runtime spec's env.
    fn steam_cfg_from_wire(kind: SessionKind, flags: &str, tz: &str) -> SessionConfig {
        let assign: ControlMsg = serde_json::from_value(serde_json::json!({
            "type": "session_assign", "id": "c1", "session_id": "s1", "gpu_index": 0,
            "kind": if kind == SessionKind::Parked { "parked" } else { "play" },
            "app": {"image": "steam", "env": {
                "STEAM_STARTUP_FLAGS": flags, "TZ": tz, "LANG": "de_DE.UTF-8",
                "LC_TIME": "de_DE.UTF-8", "LC_NUMERIC": "de_DE.UTF-8",
                "LC_MONETARY": "de_DE.UTF-8", "LC_MEASUREMENT": "de_DE.UTF-8",
                "LC_PAPER": "de_DE.UTF-8", "XKB_DEFAULT_LAYOUT": "de",
                "XKB_DEFAULT_VARIANT": ""}},
            "stream": {"width": 1920, "height": 1080, "fps": 60,
                "bitrate_kbps": 15000, "h264_profile": "constrained-baseline"}
        }))
        .unwrap();
        let ControlMsg::SessionAssign { app, .. } = assign else {
            unreachable!()
        };
        let mut cfg = steam_cfg(kind, flags, (1920, 1080));
        cfg.container = app_to_container(app, &MountPolicy::default()).unwrap();
        cfg
    }

    #[test]
    fn an_adoption_needs_the_region_and_input_values_the_runtime_started_with() {
        // The control plane's order: the parked assign and start, its running report,
        // then the claim's assign naming it and the claim's start.
        let park = |mgr: &mut SessionManager, warm: &Warm| {
            let cfg = steam_cfg_from_wire(SessionKind::Parked, "-silent", "Europe/Berlin");
            assert!(acked(start(mgr, warm, "k1", cfg, None)));
            warm.started.recv_timeout(WAIT).unwrap();
            mgr.on_event("k1", SessionEvent::Running);
            mgr.running["k1"].metrics.set_launch_helper_connected();
        };

        let (mut mgr, warm) = warm_manager();
        park(&mut mgr, &warm);
        let same = steam_cfg_from_wire(SessionKind::Play, "-applaunch 730", "Europe/Berlin");
        assert!(acked(start(&mut mgr, &warm, "p1", same, Some("k1"))));
        assert_eq!(warm.adopted.recv_timeout(WAIT).unwrap().0, "k1", "adopted");

        let (mut mgr, warm) = warm_manager();
        park(&mut mgr, &warm);
        let moved = steam_cfg_from_wire(SessionKind::Play, "-applaunch 730", "Europe/London");
        assert!(acked(start(&mut mgr, &warm, "p1", moved, Some("k1"))));
        assert!(mgr.running["k1"].stop.load(Ordering::Relaxed), "torn down");
        assert_eq!(
            warm.started.recv_timeout(WAIT).unwrap().0,
            "p1",
            "built fresh"
        );
        assert!(warm.adopted.try_recv().is_err());
    }

    #[test]
    fn the_compositor_keymap_is_the_xkb_pair_the_control_plane_sends() {
        // The assign as the control plane writes it (amendment 49): both keys, variant "".
        let cfg = steam_cfg_from_wire(SessionKind::Play, "-applaunch 730", "Europe/Berlin");
        assert_eq!(
            crate::session::pipeline::keyboard_layout(cfg.container.as_ref()),
            Some(("de", ""))
        );
    }

    #[test]
    fn an_unreal_layout_reaches_neither_the_app_nor_the_compositor() {
        // Without xkeyboard-config the agent cannot tell a real layout from `zz`.
        if !std::path::Path::new("/usr/share/X11/xkb").is_dir() {
            return crate::test_skip::self_skip("no xkeyboard-config here");
        }
        let app: AppSpec = serde_json::from_value(serde_json::json!({
            "image": "steam", "env": {"XKB_DEFAULT_LAYOUT": "zz", "XKB_DEFAULT_VARIANT": ""}
        }))
        .unwrap();
        let container = app_to_container(app, &MountPolicy::default()).unwrap();
        let env = &container.as_ref().unwrap().env;
        assert_eq!(env["XKB_DEFAULT_LAYOUT"], "us");
        assert_eq!(env["XKB_DEFAULT_VARIANT"], "");
        assert_eq!(
            crate::session::pipeline::keyboard_layout(container.as_ref()),
            Some(("us", ""))
        );
    }

    #[test]
    fn a_completed_swap_carries_its_region_and_input_values_to_the_runtime() {
        let (mut mgr, warm) = warm_manager();
        let cfg = steam_cfg_from_wire(SessionKind::Play, "-applaunch 620", "Europe/Berlin");
        assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event("p0", SessionEvent::Running);
        let swap = |mgr: &mut SessionManager, tz: &str| {
            let app = AppSpec {
                image: "steam".into(),
                env: BTreeMap::from([("TZ".to_string(), tz.to_string())]),
                ..Default::default()
            };
            let ctrl = ControlMsg::SessionSwapApp {
                id: "swap".into(),
                session_id: "p0".into(),
                app,
                in_place: false,
                swap_id: None,
            };
            assert!(acked(mgr.handle_control(
                ctrl,
                &warm.evt_tx,
                &diagnostic_sender()
            )));
        };
        swap(&mut mgr, "Asia/Tokyo");
        mgr.relay("p0", SessionEvent::SwapRolledBack("x".into()));
        assert_eq!(mgr.running["p0"].region_env["TZ"], "Europe/Berlin");
        swap(&mut mgr, "Asia/Tokyo");
        mgr.relay("p0", SessionEvent::SwapDone);
        assert_eq!(
            mgr.running["p0"].region_env,
            BTreeMap::from([("TZ".to_string(), "Asia/Tokyo".to_string())])
        );
    }

    #[test]
    fn a_completed_swap_records_exactly_the_canonical_region_keys() {
        let (mut mgr, warm) = warm_manager();
        let cfg = steam_cfg_from_wire(SessionKind::Play, "-applaunch 620", "Europe/Berlin");
        assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.on_event("p0", SessionEvent::Running);
        // The control plane sends all nine; the app's own keys ride along.
        let mut env: BTreeMap<String, String> = REGION_INPUT_ENV_KEYS
            .iter()
            .map(|k| (k.to_string(), format!("v-{k}")))
            .collect();
        env.insert("KEEP".into(), "1".into());
        let app = AppSpec {
            image: "steam".into(),
            env,
            ..Default::default()
        };
        let ctrl = ControlMsg::SessionSwapApp {
            id: "swap".into(),
            session_id: "p0".into(),
            app,
            in_place: false,
            swap_id: None,
        };
        assert!(acked(mgr.handle_control(
            ctrl,
            &warm.evt_tx,
            &diagnostic_sender()
        )));
        mgr.relay("p0", SessionEvent::SwapDone);
        let recorded = &mgr.running["p0"].region_env;
        assert_eq!(recorded.keys().map(String::as_str).collect::<Vec<_>>(), {
            let mut want = REGION_INPUT_ENV_KEYS.to_vec();
            want.sort_unstable();
            want
        });
        assert_eq!(recorded["TZ"], "v-TZ");
    }

    fn lifecycle_swap(mgr: &mut SessionManager, warm: &Warm, swap_id: &str) -> AgentMsg {
        let ctrl = ControlMsg::SessionSwapApp {
            id: "swap".into(),
            session_id: "p0".into(),
            app: AppSpec {
                image: "steam".into(),
                ..Default::default()
            },
            in_place: false,
            swap_id: Some(swap_id.into()),
        };
        mgr.handle_control(ctrl, &warm.evt_tx, &diagnostic_sender())
            .unwrap()
    }

    fn lifecycles(msgs: &[AgentMsg]) -> Vec<serde_json::Value> {
        msgs.iter()
            .filter(|m| matches!(m, AgentMsg::SessionLifecycle { .. }))
            .map(|m| serde_json::to_value(m).unwrap())
            .collect()
    }

    /// #1763: an older control plane (no echo) is sent no `session_lifecycle`.
    #[test]
    fn no_session_lifecycle_without_the_capability_echo() {
        let (mut mgr, warm) = warm_manager();
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        assert!(mgr.lifecycle_connected(false).is_empty());
        let mut out = mgr.relay("p0", SessionEvent::AppBooting);
        out.extend(mgr.relay("p0", SessionEvent::AppPresented));
        lifecycle_swap(&mut mgr, &warm, "s1");
        out.extend(mgr.relay("p0", SessionEvent::SwapDone));
        out.extend(mgr.relay(
            "p0",
            SessionEvent::StoppingWith(crate::session::runner::GAME_EXITED_DETAIL),
        ));
        assert!(lifecycles(&out).is_empty());
        for state in as_wire(out) {
            assert!(
                state.get("swap_id").is_none() && state.get("end_reason").is_none(),
                "{state}"
            );
        }
        assert!(mgr.lifecycle_out.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        let register = register_message(
            &test_cfg(path.to_str().unwrap(), Some("enrollment-token")),
            false,
            Vec::new(),
            &crate::buildinfo::InstallFacts::default(),
            true,
            true,
            None,
        )
        .unwrap();
        let register = serde_json::to_value(register).unwrap();
        assert_eq!(register["session_lifecycle_v1"], true);
        assert_eq!(register["idle_reap_stopping_v1"], true);
        assert_eq!(register["media_client_v1"], true);
    }

    /// Amendment 123: the echo of `idle_reap_stopping_v1` counts only beside
    /// `session_lifecycle_v1`.
    #[tokio::test]
    async fn the_idle_reap_echo_is_read_only_beside_session_lifecycle_v1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        let cfg = test_cfg(path.to_str().unwrap(), Some("enrollment-token"));
        for (lifecycle, reap) in [(true, true), (true, false), (false, true)] {
            let registered = serde_json::json!({
                "type": "registered", "host_id": "h1", "node_secret": null,
                "heartbeat_interval_ms": 5000,
                "session_lifecycle_v1": lifecycle, "idle_reap_stopping_v1": reap,
            });
            let mut tx = Box::pin(futures_util::sink::unfold((), |(), _msg: Message| async {
                Ok::<(), tungstenite::Error>(())
            }));
            let mut rx = futures_util::stream::iter([Ok::<_, tungstenite::Error>(Message::Text(
                registered.to_string().into(),
            ))]);
            let register = register_message(
                &cfg,
                false,
                Vec::new(),
                &crate::buildinfo::InstallFacts::default(),
                true,
                true,
                None,
            )
            .unwrap();
            let (.., lifecycle_v1, idle_reap_stopping, _) =
                register_and_await_registered(&cfg, &mut tx, &mut rx, register)
                    .await
                    .unwrap();
            assert_eq!(
                (lifecycle_v1, idle_reap_stopping),
                (lifecycle, lifecycle && reap),
                "{registered}"
            );
        }
    }

    fn wt_assign_msg(session_id: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "session_assign", "id": format!("assign-{session_id}"),
            "session_id": session_id, "gpu_index": 0,
            "stream": {"width": 1920, "height": 1080, "fps": 60,
                "bitrate_kbps": 15000, "h264_profile": "constrained-baseline"},
            "transport": "webtransport", "wt_token_hash": "00",
            "wt_token_expires_at": "2099-01-01T00:00:00Z"
        })
    }

    /// Amendment 121: `media_client` goes only to a control plane that echoed
    /// `media_client_v1`, whether the registry reports or an assign it cannot serve.
    #[test]
    fn media_client_is_sent_only_after_the_capability_echo() {
        let (mut mgr, warm) = warm_manager();
        mgr.gpu_inventory = vec![gpu(0, "software", None)];
        let registry = crate::webtransport::Registry::default();
        let later = SystemTime::now() + Duration::from_secs(60);
        registry.assign("before", "00", later);
        let (sent, mut queue) = mgr.media_clients_connected(false, Some(&registry));
        assert!(sent.is_empty());
        registry.assign("after", "01", later);
        assert!(acked(mgr.handle_control(
            serde_json::from_value(wt_assign_msg("unserved")).unwrap(),
            &warm.evt_tx,
            &diagnostic_sender(),
        )));
        assert_eq!(
            queue.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        );
    }

    /// Amendment 121, case 1: a WebTransport session this agent cannot serve (no listener
    /// runs in this process) is reported once at its assign and once per registration, as
    /// having no client, until it ends.
    #[test]
    fn an_unserved_webtransport_session_is_reported_clientless() {
        let (mut mgr, warm) = warm_manager();
        mgr.gpu_inventory = vec![gpu(0, "software", None)];
        let (_, mut queue) = mgr.media_clients_connected(true, None);
        assert!(acked(mgr.handle_control(
            serde_json::from_value(wt_assign_msg("s1")).unwrap(),
            &warm.evt_tx,
            &diagnostic_sender(),
        )));
        assert_eq!(queue.try_recv(), Ok(ClientReport::standing("s1", None)));
        assert_eq!(queue.try_recv(), Err(mpsc::error::TryRecvError::Empty));

        let (sent, _queue) = mgr.media_clients_connected(true, None);
        assert_eq!(
            as_wire(sent),
            [
                serde_json::json!({"type": "media_client", "session_id": "s1",
                "transport": "webtransport", "state": "detached"})
            ]
        );
        mgr.pending.clear();
        let (sent, _queue) = mgr.media_clients_connected(true, None);
        assert!(sent.is_empty(), "an ended session: {sent:?}");
    }

    /// Amendment 121: after a registration every live WebTransport session is reported once,
    /// with its client or as having none, and an ended session not at all.
    #[test]
    fn a_registration_reports_every_live_webtransport_session_once() {
        let (mut mgr, _warm) = warm_manager();
        let registry = crate::webtransport::Registry::default();
        let later = SystemTime::now() + Duration::from_secs(60);
        let hash = crate::webtransport::Registry::token_hash_for_test;
        for (id, token) in [("with", "t1"), ("without", "t2"), ("ended", "t3")] {
            registry.assign(id, &hash(token), later);
            assert!(registry.set_ready_synthetic(id).is_some());
        }
        // Two hellos on one session: the last accepted is its client.
        assert!(registry.add_token("with", &hash("t4"), later));
        registry.probe_hello("with", "t1").unwrap();
        registry.probe_hello("with", "t4").unwrap();
        registry.probe_hello("ended", "t3").unwrap();
        registry.end("ended");

        let (sent, _queue) = mgr.media_clients_connected(true, Some(&registry));
        let mut sent = as_wire(sent);
        sent.sort_by_key(|m| m["session_id"].as_str().map(str::to_string));
        assert_eq!(
            sent,
            [
                serde_json::json!({"type": "media_client", "session_id": "with",
                    "transport": "webtransport", "state": "attached", "token_hash": hash("t4")}),
                serde_json::json!({"type": "media_client", "session_id": "without",
                    "transport": "webtransport", "state": "detached"}),
            ]
        );
    }

    /// Amendment 121 on the socket: the snapshot follows `capacity`, a `hello` accepted later
    /// reaches the control plane from the registry alone, and an assign's clientless report
    /// follows its ack with no `session_start` and so no runner.
    #[test]
    fn media_clients_reach_the_control_plane_with_no_runner() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let _registry = TestRegistry;
        let hash = crate::webtransport::Registry::token_hash_for_test;
        let registry = Arc::new(crate::webtransport::Registry::default());
        let later = SystemTime::now() + Duration::from_secs(600);
        registry.assign("s0", &hash("t1"), later);
        assert!(registry.add_token("s0", &hash("t2"), later));
        assert!(registry.set_ready_synthetic("s0").is_some());
        registry.probe_hello("s0", "t1").unwrap();
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());

        let dir = tempfile::tempdir().unwrap();
        let actor = dir.path().join("actor.sock");
        let _actor = std::os::unix::net::UnixListener::bind(&actor).unwrap();
        let release_mgr = ReleaseManager::owned(&actor);
        let cp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let secret = dir.path().join("secret");
        let cfg = Config {
            control_plane_url: format!("ws://{}", cp.local_addr().unwrap()),
            ..test_cfg(secret.to_str().unwrap(), Some("enrollment-token"))
        };
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // Every frame up to and including the next `media_client`.
            fn to_media_client(
                ws: &mut tungstenite::WebSocket<std::net::TcpStream>,
            ) -> Vec<serde_json::Value> {
                let mut seen: Vec<serde_json::Value> = Vec::new();
                while seen.last().is_none_or(|v| v["type"] != "media_client") {
                    if let Message::Text(t) = ws.read().expect("the agent stays connected") {
                        seen.push(serde_json::from_str(&t).unwrap());
                    }
                }
                seen
            }
            let (stream, _) = cp.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            ws.send(Message::Text(
                r#"{"type":"registered","host_id":"h1","node_secret":null,"heartbeat_interval_ms":5000,"media_client_v1":true}"#
                    .into(),
            ))
            .unwrap();
            let _ = seen_tx.send(to_media_client(&mut ws));
            registry.probe_hello("s0", "t2").unwrap();
            let _ = seen_tx.send(to_media_client(&mut ws));
            ws.send(Message::Text(wt_assign_msg("s1").to_string().into()))
                .unwrap();
            let _ = seen_tx.send(to_media_client(&mut ws));
            // Dropping `ws` closes the socket, which ends the attempt.
        });

        let (mut mgr, _warm) = warm_manager();
        mgr.gpu_inventory = vec![gpu(0, "software", None)];
        mgr.keep_gpu_inventory = true;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let _facts = crate::buildinfo::INSTALL_FACTS_TEST_LOCK.lock().await;
            let health = HealthState::new();
            let image_mgr = test_image_mgr();
            let mut sessions = HostSessions::new(
                LiveRefs::default(),
                health.clone(),
                String::new(),
                image_mgr.clone(),
                release_mgr.clone(),
            );
            sessions.mgr = mgr;
            let attempt = connect_and_run(
                &cfg,
                &health,
                "",
                "test",
                &image_mgr,
                &release_mgr,
                &mut sessions,
                false,
            );
            let _ = tokio::time::timeout(Duration::from_secs(90), attempt).await;
        });

        let next = || {
            seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the fake control plane saw a media_client")
        };
        let attached = |token: &str| {
            serde_json::json!({"type": "media_client", "session_id": "s0",
                "transport": "webtransport", "state": "attached", "token_hash": hash(token)})
        };
        let snapshot = next();
        assert_eq!(snapshot.last(), Some(&attached("t1")));
        assert!(snapshot.iter().any(|v| v["type"] == "capacity"));
        assert_eq!(next().last(), Some(&attached("t2")));
        let assigned = next();
        assert_eq!(
            assigned.last(),
            Some(
                &serde_json::json!({"type": "media_client", "session_id": "s1",
                    "transport": "webtransport", "state": "detached"})
            )
        );
        assert!(
            assigned
                .iter()
                .any(|v| v["type"] == "ack" && v["id"] == "assign-s1" && v["ok"] == true),
            "the ack comes first: {assigned:?}"
        );
    }

    /// #1771: on a (re)connect with a live session the control plane's handshake reads
    /// `capacity` straight after `registered`; the session's swap resolution and
    /// `session_lifecycle` resend must follow it, never precede it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reconnect_with_a_live_session_sends_capacity_before_its_snapshot() {
        let _facts = crate::buildinfo::INSTALL_FACTS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let actor = dir.path().join("actor.sock");
        let _actor = std::os::unix::net::UnixListener::bind(&actor).unwrap();
        let release_mgr = ReleaseManager::owned(&actor);
        let cp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let secret = dir.path().join("secret");
        let cfg = Config {
            control_plane_url: format!("ws://{}", cp.local_addr().unwrap()),
            ..test_cfg(secret.to_str().unwrap(), Some("enrollment-token"))
        };
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            fn next_type(ws: &mut tungstenite::WebSocket<std::net::TcpStream>) -> String {
                loop {
                    if let Message::Text(t) = ws.read().expect("the agent stays connected") {
                        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                        return v["type"].as_str().unwrap_or_default().to_string();
                    }
                }
            }
            let (stream, _) = cp.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            assert_eq!(next_type(&mut ws), "register");
            ws.send(Message::Text(
                r#"{"type":"registered","host_id":"h1","node_secret":null,"heartbeat_interval_ms":5000,"session_lifecycle_v1":true,"idle_reap_stopping_v1":true}"#
                    .into(),
            ))
            .unwrap();
            let mut types = Vec::new();
            while types.last().map(String::as_str) != Some("session_lifecycle") {
                types.push(next_type(&mut ws));
            }
            let _ = seen_tx.send(types);
        });

        let (mut mgr, warm) = warm_manager();
        let scfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p0", scfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        let health = HealthState::new();
        let image_mgr = test_image_mgr();
        let mut sessions = HostSessions::new(
            LiveRefs::default(),
            health.clone(),
            String::new(),
            image_mgr.clone(),
            release_mgr.clone(),
        );
        sessions.mgr = mgr;
        let attempt = connect_and_run(
            &cfg,
            &health,
            "",
            "test",
            &image_mgr,
            &release_mgr,
            &mut sessions,
            false,
        );
        let _ = tokio::time::timeout(Duration::from_secs(60), attempt).await;
        let types = seen_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the fake control plane saw the snapshot");
        let capacity = types.iter().position(|t| t == "capacity");
        let snapshot = types.iter().position(|t| t == "session_lifecycle");
        assert!(
            capacity.is_some() && capacity < snapshot,
            "capacity must come first after registered: {types:?}"
        );
        assert!(
            sessions.mgr.idle_reap_stopping,
            "the echo never reached the manager"
        );
        sessions.mgr.stop_all();
    }

    /// Amendment 108: with the echo, every change sends the whole snapshot, the swap reports
    /// carry the `swap_id`, a rollback or refusal reverts the stamp, and a new registration
    /// replays the last swap resolution before the snapshot.
    #[test]
    fn session_lifecycle_follows_launch_and_swaps_when_echoed() {
        let (mut mgr, warm) = warm_manager();
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        let first = lifecycles(&mgr.lifecycle_connected(true));
        assert_eq!(
            first.len(),
            1,
            "a new registration gets every live snapshot"
        );
        assert_eq!(first[0]["swap_id"], serde_json::Value::Null);
        assert_eq!(first[0]["revealed"], false);

        let out = mgr.relay("p0", SessionEvent::AppBooting);
        assert!(
            matches!(out[0], AgentMsg::SessionState { .. }),
            "state first"
        );
        mgr.relay("p0", SessionEvent::Revealed("first frame"));
        let l = lifecycles(&mgr.relay("p0", SessionEvent::AppPresented));
        assert_eq!(
            (l[0]["revealed"].as_bool(), l[0]["reveal_reason"].as_str()),
            (Some(true), Some("app_drawn"))
        );
        assert!(lifecycles(&mgr.relay("p0", SessionEvent::AppPresented)).is_empty());

        assert!(acked(Some(lifecycle_swap(&mut mgr, &warm, "s1"))));
        let queued = lifecycles(&std::mem::take(&mut mgr.lifecycle_out));
        assert_eq!(queued[0]["swap_id"], "s1");
        assert_eq!(
            queued[0]["revealed"], false,
            "nothing of the outgoing app under s1"
        );
        let out = as_wire(mgr.relay("p0", SessionEvent::Swapping));
        assert_eq!(out[0]["swap_id"], "s1");
        mgr.relay("p0", SessionEvent::AppBooting);
        mgr.relay("p0", SessionEvent::AppPresented);
        let out = as_wire(mgr.relay("p0", SessionEvent::SwapDone));
        assert_eq!(out[0]["detail"], "swap complete");
        assert_eq!(out[0]["swap_id"], "s1");
        assert_eq!(
            (out[1]["swap_id"].as_str(), out[1]["revealed"].as_bool()),
            (Some("s1"), Some(true))
        );

        let replay = as_wire(mgr.lifecycle_connected(true));
        assert_eq!(replay[0]["type"], "session_state");
        assert_eq!(
            (replay[0]["detail"].as_str(), replay[0]["swap_id"].as_str()),
            (Some("swap complete"), Some("s1"))
        );
        assert_eq!(
            (replay[1]["type"].as_str(), replay[1]["swap_id"].as_str()),
            (Some("session_lifecycle"), Some("s1"))
        );

        lifecycle_swap(&mut mgr, &warm, "s2");
        mgr.lifecycle_out.clear();
        mgr.relay("p0", SessionEvent::Swapping);
        let out = as_wire(mgr.relay("p0", SessionEvent::SwapRolledBack("x".into())));
        assert_eq!(out[0]["swap_id"], "s2", "the resolution carries its swap");
        assert_eq!(
            out[1]["swap_id"], "s1",
            "the snapshot reverts to the committed swap"
        );
        assert_eq!(out[1]["revealed"], true);

        // A swap refused as busy resends, stamped with the last committed swap.
        mgr.running.get_mut("p0").unwrap().swapping = true;
        assert!(!acked(Some(lifecycle_swap(&mut mgr, &warm, "s3"))));
        let resent = lifecycles(&std::mem::take(&mut mgr.lifecycle_out));
        assert_eq!(resent.len(), 1);
        assert_eq!(resent[0]["swap_id"], "s1");

        let out = as_wire(mgr.relay(
            "p0",
            SessionEvent::StoppingWith(crate::session::runner::GAME_EXITED_DETAIL),
        ));
        assert_eq!(out[0]["end_reason"], "game_exited");
    }

    #[test]
    fn an_adoption_resets_the_old_viewers_render_size_and_ui_scale() {
        let (mut mgr, warm) = warm_manager();
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        // The ended viewer chose 1280x720 rendering and a 1.5 UI scale; the stream is unchanged.
        let h = mgr.running.get_mut("k1").unwrap();
        h.display_state.render = Some((1280, 720));
        h.display_state.ui_scale = Some(1.5);
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("k1"))));
        let state = mgr.running["p1"].display_state;
        assert_eq!(state.render, None, "back to the launch size");
        assert_eq!(state.ui_scale, None, "back to the default");
        assert_eq!(state.external, (1920, 1080));
    }

    #[test]
    fn a_second_swap_is_declined_until_the_first_resolves() {
        let (mut mgr, warm) = warm_manager();
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        let swap = |mgr: &mut SessionManager| {
            mgr.handle_control(
                ControlMsg::SessionSwapApp {
                    id: "swap".into(),
                    session_id: "p1".into(),
                    app: AppSpec::default(),
                    in_place: true,
                    swap_id: None,
                },
                &warm.evt_tx,
                &diagnostic_sender(),
            )
        };
        assert!(acked(swap(&mut mgr)));
        let second = swap(&mut mgr);
        assert!(
            matches!(second, Some(AgentMsg::Ack { ok: false, error: Some(ref e), .. })
                if e == "a swap is already running"),
            "{second:?}"
        );
        warm.swaps.recv_timeout(WAIT).unwrap();
        assert!(
            warm.swaps.try_recv().is_err(),
            "the second never reached the runner"
        );
        mgr.relay("p1", SessionEvent::SwapDone);
        assert!(acked(swap(&mut mgr)), "accepted once the first completed");
        mgr.relay("p1", SessionEvent::SwapRolledBack("x".into()));
        assert!(acked(swap(&mut mgr)), "and once one rolled back");
    }

    #[test]
    fn a_held_runtime_whose_runner_ends_without_a_report_is_released_not_failed() {
        let (mut mgr, warm) = warm_manager();
        held(&mut mgr, &warm, "p0");
        mgr.running["p0"].stop.store(true, Ordering::Relaxed);
        wait_finished(&mgr, "p0");
        let now = Instant::now();
        let mut out = mgr.reconcile(
            now,
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        out.extend(mgr.reconcile(
            now + RUNNER_REAP_GRACE,
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        ));
        assert!(
            out.is_empty(),
            "no failed for an ended session: {:?}",
            as_wire(out)
        );
        assert!(!mgr.running.contains_key("p0"));

        // Owing RH05 proof, it is the release's one qualified stopped.
        let directory = tempfile::tempdir().unwrap();
        let (mut mgr, warm) = warm_manager();
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            directory.path().join("ledger"),
        )
        .unwrap();
        ledger.record_active("p0").unwrap();
        mgr.home_cleanup = Some(ledger);
        mgr.home_source_retire = Some(Arc::new(|_: &str| true));
        held(&mut mgr, &warm, "p0");
        mgr.running["p0"].stop.store(true, Ordering::Relaxed);
        wait_finished(&mgr, "p0");
        // After the usual reap grace for a runner that ended without a word.
        let now = Instant::now();
        let mut out = as_wire(mgr.reconcile(
            now,
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        ));
        out.extend(as_wire(mgr.reconcile(
            now + RUNNER_REAP_GRACE,
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        )));
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0]["state"], "stopped");
    }

    // #1214 round 3, flag off: the one wire change is that a terminal proof whose send failed
    // is sent again first on the next connection; before, it was lost with that connection.
    #[test]
    fn with_the_flag_off_an_unsent_terminal_proof_is_replayed_on_reconnect() {
        let directory = tempfile::tempdir().unwrap();
        let (mut mgr, warm) = warm_manager();
        assert!(!mgr.hotload_cross_transport);
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            directory.path().join("ledger"),
        )
        .unwrap();
        ledger.record_active("p0").unwrap();
        mgr.home_cleanup = Some(ledger);
        mgr.home_source_retire = Some(Arc::new(|_: &str| true));
        held(&mut mgr, &warm, "p0");
        let released = mgr.running["p0"].home_released.clone();
        mgr.running["p0"].stop.store(true, Ordering::Relaxed);
        wait_finished(&mgr, "p0");
        let now = Instant::now();
        let mut proof = mgr.reconcile(
            now,
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        );
        proof.extend(mgr.reconcile(
            now + RUNNER_REAP_GRACE,
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &mpsc::channel(8).0,
            &diagnostic_sender(),
        ));
        assert_eq!(proof.len(), 1);
        assert!(!released.load(Ordering::Acquire), "produced is not sent");
        mgr.begin_connection(Vec::new(), Vec::new());
        let replay = as_wire(mgr.undelivered_proofs());
        assert_eq!(replay, as_wire(proof), "the same message, unchanged");
        mgr.proof_delivered(&mgr.undelivered_proofs()[0], &warm.evt_tx);
        assert!(released.load(Ordering::Acquire));
        assert!(
            mgr.undelivered_proofs().is_empty(),
            "sent once, never again"
        );
    }

    #[test]
    fn a_stop_for_an_adopted_runtimes_old_id_stops_nothing_and_proves_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let (mut mgr, warm) = warm_manager();
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            directory.path().join("ledger"),
        )
        .unwrap();
        for id in ["k1", "p1"] {
            ledger.record_active(id).unwrap();
        }
        mgr.home_cleanup = Some(ledger);
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("k1"))));
        warm.adopted.recv_timeout(WAIT).unwrap();
        let reply = mgr.handle_control(
            ControlMsg::SessionStop {
                id: "late".into(),
                session_id: "k1".into(),
                reason: "parked_expired".into(),
            },
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(acked(reply));
        assert!(
            mgr.home_cleanup_reports.is_empty(),
            "its containers run on under p1"
        );
        assert!(!mgr.running["p1"].stop.load(Ordering::Relaxed));
        assert_eq!(mgr.home_cleanup.as_ref().unwrap().state("k1"), None);
    }

    #[test]
    fn a_held_runtimes_traces_are_dropped_and_an_adopted_ones_relabelled() {
        let (mut mgr, warm) = warm_manager();
        held(&mut mgr, &warm, "p0");
        assert_eq!(mgr.trace_label("p0"), None);
        assert!(mgr.trace_routes().label("p0").is_none());
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("p0"))));
        warm.adopted.recv_timeout(WAIT).unwrap();
        assert_eq!(mgr.trace_label("p0").as_deref(), Some("p1"));
        assert_eq!(mgr.trace_routes().label("p0").as_deref(), Some("p1"));
        assert_eq!(mgr.trace_label("other").as_deref(), Some("other"));
    }

    /// The real runner's held game exit, through the agent's own relay: the exact order of
    /// what the control plane receives (amendment 39, park on exit).
    #[test]
    fn a_real_runners_held_game_exit_reaches_the_wire_as_bye_then_the_held_stop() {
        use std::io::Write as _;
        if !crate::session::pipeline::takeover_tests::live_webrtc_available() {
            return;
        }
        let runtime = tempfile::tempdir().unwrap();
        std::fs::write(runtime.path().join("quasar-launch-helper"), b"").unwrap();
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (320, 240));
        cfg.stream.fps = 30;
        cfg.stream.bitrate_kbps = 2000;
        cfg.use_test_src = true;
        cfg.use_test_audio = true;
        cfg.gop = 3600;
        cfg.runtime_dir = runtime.path().to_str().unwrap().to_string();
        if let Some(app) = cfg.container.as_mut() {
            app.mounts.clear();
        }
        let (mut mgr, _refs) = manager_with_runner(default_runner());
        let (evt_tx, mut evt_rx) = mpsc::channel(256);
        mgr.pending.insert(
            "real".into(),
            PendingAssignment {
                cfg,
                assigned_at: Instant::now(),
                preparation: None,
                gpu_index: 0,
                adopt: None,
            },
        );
        assert!(acked(mgr.handle_control(
            ControlMsg::SessionStart {
                id: "start".into(),
                session_id: "real".into(),
            },
            &evt_tx,
            &diagnostic_sender(),
        )));
        let mut seen: Vec<serde_json::Value> = Vec::new();
        let mut pump = |mgr: &mut SessionManager,
                        seen: &mut Vec<serde_json::Value>,
                        done: &dyn Fn(&[serde_json::Value]) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !done(seen) {
                assert!(Instant::now() < deadline, "{seen:#?}");
                match evt_rx.try_recv() {
                    Ok((runtime_id, event)) => {
                        let id = mgr.label(&runtime_id);
                        seen.extend(as_wire(mgr.relay(&id, event)));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        };
        let state = |m: &serde_json::Value, state: &str| {
            m["type"] == "session_state" && m["state"] == state
        };
        pump(&mut mgr, &mut seen, &|w| {
            w.iter().any(|m| state(m, "running"))
        });
        let socket =
            crate::session::launch_helper::socket_path(runtime.path().to_str().unwrap(), "real");
        let mut helper = std::os::unix::net::UnixStream::connect(socket).unwrap();
        for line in [
            r#"{"type":"launch_state","v":1,"state":"game_running"}"#,
            r#"{"type":"launch_state","v":1,"state":"game_exited"}"#,
        ] {
            writeln!(helper, "{line}").unwrap();
        }
        pump(&mut mgr, &mut seen, &|w| {
            w.iter().any(|m| m["runtime_held"] == true)
        });
        let bye = seen
            .iter()
            .position(|m| m["type"] == "signaling" && m["msg"]["type"] == "bye")
            .expect("the bye");
        assert_eq!(seen[bye]["session_id"], "real");
        let held = &seen[bye + 1];
        assert!(
            state(held, "stopped"),
            "the held stop right after the bye: {held}"
        );
        assert_eq!(held["detail"], "game exited");
        assert_eq!(held["runtime_held"], true);
        assert!(
            !seen.iter().any(|m| state(m, "stopping")),
            "no stopping before the held stop: {seen:#?}"
        );
        assert_eq!(seen.len(), bye + 2, "nothing after the held stop");

        // Its release says nothing more without RH05 proof owed.
        assert!(acked(mgr.handle_control(
            ControlMsg::SessionStop {
                id: "stop".into(),
                session_id: "real".into(),
                reason: "parked_superseded".into(),
            },
            &evt_tx,
            &diagnostic_sender(),
        )));
        let deadline = Instant::now() + Duration::from_secs(30);
        while mgr.running.contains_key("real") {
            assert!(Instant::now() < deadline, "the held runtime never went");
            if let Ok((runtime_id, event)) = evt_rx.try_recv() {
                let id = mgr.label(&runtime_id);
                seen.extend(as_wire(mgr.relay(&id, event)));
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert_eq!(seen.len(), bye + 2, "the release sent nothing: {seen:#?}");
    }

    /// With `steam_warm_enabled` off the control plane still claims a parked runtime but sends
    /// no `kind`: the runner is handed none, so the session is never held.
    #[test]
    fn a_claim_without_kind_hands_the_runner_no_kind() {
        let (mut mgr, warm) = warm_manager();
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.kind = None;
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("k1"))));
        let (runner, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        assert_eq!((runner.as_str(), req.kind), ("k1", None));
        assert_eq!(mgr.running["p1"].kind, None);
    }

    // #1214 round 2 (must 1): adoption commit order is
    // deadline check -> relabel + tracker reset -> publish WT sender -> authorize helper launch.
    // A concurrent `hello` across the relabel boundary must still get `session_not_ready`
    // without redeeming its play token, and must succeed only after relabel completes.
    #[test]
    fn hello_across_adoption_commit_boundary_waits_for_relabel_and_helper_auth_is_last() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let _guard = TestRegistry;
        let play = "p1-commit-boundary";
        let play_token = "commit-boundary-token";
        let registry = Arc::new(crate::webtransport::Registry::default());
        registry.assign(
            play,
            &crate::webtransport::Registry::token_hash_for_test(play_token),
            SystemTime::now() + Duration::from_secs(60),
        );
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());

        let (mut mgr, warm) = warm_manager();
        mgr.hotload_cross_transport = true;
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, play, cfg, Some("k1"))));
        let (_, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        let decision = req.commit.expect("restream adoption carries commit gate");
        assert!(registry.stage_ready_synthetic(play));

        // Probe `hello` and `decision` right inside `finish_adopt` (during relabel).
        let probe_reg = registry.clone();
        let probe_decision = decision.clone();
        let saw_relabel = Arc::new(AtomicBool::new(false));
        let saw_relabel_hook = saw_relabel.clone();
        mgr.on_adopt_relabel = Some(Box::new(move |sid| {
            saw_relabel_hook.store(true, Ordering::SeqCst);
            assert_eq!(sid, play);
            assert_eq!(
                probe_reg.probe_hello(play, play_token),
                Err("session_not_ready"),
                "hello redeemed the play token before finish_adopt completed"
            );
            assert_eq!(
                probe_decision.decided(),
                None,
                "helper launch authorized before relabel + publish completed"
            );
        }));

        mgr.restreamed(
            "k1",
            Ok(Duration::from_millis(12)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );

        assert!(saw_relabel.load(Ordering::SeqCst));
        assert_eq!(mgr.label("k1"), play, "runtime relabeled to play id");
        assert!(mgr.running.contains_key(play));
        assert_eq!(
            decision.decided(),
            Some(true),
            "helper launch authorized after relabel and sender publish"
        );
        assert_eq!(
            registry.probe_hello(play, play_token),
            Ok(()),
            "same play token redeems after commit completes"
        );
    }

    // #1214 round 2 (must 1): a late `Ok` result queued alongside the 5 s timer must be
    // rejected against the stored deadline rather than committing a timed-out adoption.
    #[test]
    fn late_restream_ok_queued_alongside_timer_is_rejected_by_deadline() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let _guard = TestRegistry;
        let play = "p1-late-ok";
        let play_token = "late-ok-token";
        let registry = Arc::new(crate::webtransport::Registry::default());
        registry.assign(
            play,
            &crate::webtransport::Registry::token_hash_for_test(play_token),
            SystemTime::now() + Duration::from_secs(60),
        );
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());

        let (mut mgr, warm) = warm_manager();
        mgr.hotload_cross_transport = true;
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, play, cfg, Some("k1"))));
        let (_, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        let decision = req.commit.expect("restream adoption carries commit gate");
        assert!(registry.stage_ready_synthetic(play));

        // Deliver `Ok` AT/PAST the stored deadline without calling `expire_restreams` first
        // (the `tokio::select!` race where `evt_rx` wins ahead of `restream_timer`).
        let past = mgr.running["k1"].restreaming.as_ref().unwrap().deadline;
        mgr.restreamed_at(
            "k1",
            Ok(Duration::from_secs(5)),
            past,
            &warm.evt_tx,
            &diagnostic_sender(),
        );

        assert_eq!(
            decision.decided(),
            Some(false),
            "late Ok must reject the runner's commit gate"
        );
        assert_eq!(mgr.label("k1"), "k1", "late Ok must not relabel runtime");
        assert!(mgr.running["k1"].stop.load(Ordering::Relaxed));
        assert_eq!(
            registry.probe_hello(play, play_token),
            Err("session_not_ready"),
            "abandoned sender must not be served and token must stay intact"
        );
        assert_eq!(
            warm.started.recv_timeout(WAIT).unwrap().0,
            play,
            "fresh build must start after deadline rejection"
        );
    }

    // #1214 round 3 (must 1): the manager stalls after the runner queued `Restreamed(Ok)`
    // (a backpressured WebSocket write); the runner leaves the gate on its own. When the
    // manager finally dequeues `Ok`, before its own timer fired, it must not relabel, publish
    // the staged sender or authorize: the runner's rejection is the one decision.
    #[test]
    fn a_stalled_manager_cannot_commit_after_the_runner_left_the_gate() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let _guard = TestRegistry;
        let play = "p1-stalled-manager";
        let play_token = "stalled-manager-token";
        let registry = Arc::new(crate::webtransport::Registry::default());
        registry.assign(
            play,
            &crate::webtransport::Registry::token_hash_for_test(play_token),
            SystemTime::now() + Duration::from_secs(60),
        );
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());

        let (mut mgr, warm) = warm_manager();
        mgr.hotload_cross_transport = true;
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, play, cfg, Some("k1"))));
        let (_, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        let decision = req.commit.expect("restream adoption carries commit gate");
        assert!(registry.stage_ready_synthetic(play));

        // The runner's side of the gate, as `run_blocking` takes it once it gives up.
        assert!(!decision.wait(&AtomicBool::new(true)));

        let before_deadline = Instant::now();
        assert!(before_deadline < mgr.running["k1"].restreaming.as_ref().unwrap().deadline);
        mgr.restreamed_at(
            "k1",
            Ok(Duration::from_millis(40)),
            before_deadline,
            &warm.evt_tx,
            &diagnostic_sender(),
        );

        assert_eq!(decision.decided(), Some(false));
        assert_eq!(mgr.label("k1"), "k1", "a lost claim must not relabel");
        assert_eq!(
            registry.probe_hello(play, play_token),
            Err("session_not_ready"),
            "a lost claim must not publish the staged sender"
        );
        assert_eq!(
            warm.started.recv_timeout(WAIT).unwrap().0,
            play,
            "the play session is built fresh"
        );
    }

    // #1214 round 2 (must 3): decline ordering (amendment 59 via 106). On a cleanup-capable
    // agent, a fresh build after a PyroWave decline must wait for the old runtime's qualified
    // terminal proof (`prove_home_terminal`: verified source removal + durable retirement),
    // not merely runner thread exit.
    #[test]
    fn pyrowave_decline_waits_for_home_terminal_proof_before_fresh_build_starts() {
        // The WebTransport registry is process-global: another test's play id must not settle here.
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let dir = tempfile::tempdir().unwrap();
        let (mut mgr, warm) = warm_manager();
        mgr.hotload_cross_transport = true;
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            dir.path().join("ledger"),
        )
        .unwrap();
        assert!(ledger.record_active("k1").unwrap());
        assert!(ledger.record_active("p1").unwrap());
        mgr.home_cleanup = Some(ledger);
        let allow_retire = Arc::new(AtomicBool::new(false));
        let allow_retire_cb = allow_retire.clone();
        mgr.home_source_retire = Some(Arc::new(move |_| allow_retire_cb.load(Ordering::SeqCst)));

        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        cfg.pyrowave = Some(crate::webtransport::PyroWaveGrant {
            wanted: true,
            target_kbps: 200_000,
            floor_kbps: 100_000,
            max_rtt_ms: 10,
        });
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("k1"))));
        let (_, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        assert!(
            req.retransport
                && req
                    .webtransport
                    .as_ref()
                    .and_then(|w| w.pyrowave)
                    .is_some_and(|g| g.wanted),
            "PyroWave claim entered restream/retransport"
        );
        // The runner refuses PyroWave on a non-PyroWave compositor (`pyrowave_refused`)
        // and reports step `transport`; the manager declines k1 and starts p1 fresh.
        mgr.restreamed(
            "k1",
            Err(RestreamFailure::new(
                "transport",
                "compositor-incompatible: a PyroWave adoption needs a runtime built for a PyroWave grant",
            )),
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(
            mgr.running["k1"].stop.load(Ordering::Relaxed),
            "PyroWave decline stops k1"
        );

        // Old runner thread exits, and its Stopped event arrives, while source retirement is
        // still held pending.
        wait_for_finished_thread(&mgr, "k1");
        assert!(
            mgr.running["k1"].exited.load(Ordering::Acquire),
            "old thread has exited"
        );
        let held_out = mgr.relay(
            "k1",
            SessionEvent::Stopped {
                bytes_used: None,
                detail: None,
            },
        );
        assert!(
            held_out.is_empty(),
            "proof withheld while source retire fails"
        );
        let rec_out = mgr.reconcile(
            Instant::now(),
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(rec_out.is_empty(), "proof still withheld on reconcile");

        // Fresh build must NOT have started (no `starting` / no home-hold move) before proof.
        assert!(
            warm.started
                .recv_timeout(Duration::from_millis(150))
                .is_err(),
            "fresh build started before old runtime's qualified terminal proof"
        );

        // Release source retirement: reconcile produces qualified terminal proof for k1,
        // retires k1 in the durable ledger, and unblocks p1's fresh build.
        allow_retire.store(true, Ordering::SeqCst);
        let proof = mgr.reconcile(
            Instant::now(),
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(
            proof.iter().any(|m| matches!(
                m,
                AgentMsg::SessionState { session_id, state, .. }
                    if session_id == "k1" && state == "stopped"
            )),
            "expected qualified terminal proof for k1: {proof:?}"
        );
        assert_eq!(
            mgr.home_cleanup.as_ref().unwrap().state("k1"),
            Some(crate::home_cleanup::TerminalKind::Stopped)
        );
        // #1214 round 3 (must 3): the send of that proof fails (the connection drops), so it
        // was produced but never carried: the fresh build still waits.
        assert!(
            warm.started
                .recv_timeout(Duration::from_millis(150))
                .is_err(),
            "fresh build started on a proof that was never sent"
        );
        // On a connection that stays up, its send releases p1.
        let sent = mgr.undelivered_proofs();
        assert!(
            matches!(sent.as_slice(), [AgentMsg::SessionState { session_id, state, .. }]
                if session_id == "k1" && state == "stopped"),
            "{sent:?}"
        );
        mgr.proof_delivered(&sent[0], &warm.evt_tx);
        assert!(mgr.undelivered_proofs().is_empty());
        assert_eq!(
            warm.started.recv_timeout(WAIT).unwrap().0,
            "p1",
            "fresh build starts once k1's terminal proof is sent"
        );
    }

    /// The next event the manager's runners queued, as the event loop would take it.
    fn next_event(warm: &mut Warm) -> (String, SessionEvent) {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Ok(event) = warm._evt_rx.try_recv() {
                return event;
            }
            assert!(Instant::now() < deadline, "no event queued");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // #1214 round 4 (R3-1): k1's proof is produced but its send fails, and the connection
    // drops. The control plane reaps p1 meanwhile, so the replay on the next connection must
    // not build it: p1 reports `stopped` after the proof and never starts, and a relaunch on
    // the same home is the only build that mounts it.
    #[test]
    fn a_replayed_proof_never_builds_the_play_the_control_plane_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let (mut mgr, mut warm) = warm_manager();
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            dir.path().join("ledger"),
        )
        .unwrap();
        for id in ["k1", "p1", "p2"] {
            assert!(ledger.record_active(id).unwrap());
        }
        mgr.home_cleanup = Some(ledger);
        mgr.home_source_retire = Some(Arc::new(|_: &str| true));
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        // Larger than k1 was built: declined, and p1 is built fresh once k1's proof is out.
        let bigger = steam_cfg(SessionKind::Play, "-applaunch 730", (2560, 1440));
        assert!(acked(start(
            &mut mgr,
            &warm,
            "p1",
            bigger.clone(),
            Some("k1")
        )));
        wait_for_finished_thread(&mgr, "k1");
        let proof = mgr.relay(
            "k1",
            SessionEvent::Stopped {
                bytes_used: None,
                detail: None,
            },
        );
        assert!(proof.iter().any(|m| matches!(m,
            AgentMsg::SessionState { session_id, state, .. } if session_id == "k1" && state == "stopped")));
        // Its send fails: the connection is gone.
        mgr.drop_restreams("disconnected");
        mgr.stop_gated_builds();
        let (sid, gave_up) = next_event(&mut warm);
        assert_eq!(sid, "p1");
        assert!(
            mgr.relay(&sid, gave_up).is_empty(),
            "no report under p1 before k1's proof"
        );
        assert!(
            !mgr.running_ids().contains(&"p1".to_string()),
            "p1 has ended"
        );
        let reaped = mgr.reconcile(
            Instant::now() + RUNNER_REAP_GRACE * 2,
            RUNNER_REAP_GRACE,
            PENDING_ASSIGNMENT_TTL,
            &warm.evt_tx,
            &diagnostic_sender(),
        );
        assert!(
            reaped.is_empty(),
            "a reap must not report ahead of the proof: {reaped:?}"
        );

        wait_for_finished_thread(&mgr, "p1");
        // The next connection: the replayed proof first, then p1's `stopped`.
        mgr.begin_connection(Vec::new(), Vec::new());
        let replay = mgr.undelivered_proofs();
        assert_eq!(replay.len(), 1);
        mgr.proof_delivered(&replay[0], &warm.evt_tx);
        let (sid, event) = next_event(&mut warm);
        let out = as_wire(mgr.relay(&sid, event));
        assert!(
            out.iter()
                .any(|m| m["session_id"] == "p1" && m["state"] == "stopped"),
            "{out:?}"
        );
        assert!(!mgr.running.contains_key("p1"));

        // A quick relaunch on the same home: the only build that ever mounts it.
        assert!(acked(start(&mut mgr, &warm, "p2", bigger, None)));
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p2");
        assert!(
            warm.started
                .recv_timeout(Duration::from_millis(150))
                .is_err(),
            "the reaped p1 was built: the home is mounted twice"
        );
    }

    // #1214 round 4 (R3-2): a fresh build that gives up (the 90 s wait, or a stop) ends its
    // thread at once; the manager holds its report behind the old proof
    // (`a_replayed_proof_never_builds_the_play_the_control_plane_reaped`).
    #[test]
    fn a_fresh_build_that_gives_up_ends_without_waiting_for_the_proof() {
        let released = AtomicBool::new(false);
        let past = Instant::now() - Duration::from_millis(1);
        assert!(matches!(
            await_adopted_release(&released, &AtomicBool::new(false), past),
            Some(SessionEvent::Failed(_))
        ));
        let later = Instant::now() + Duration::from_secs(60);
        assert!(matches!(
            await_adopted_release(&released, &AtomicBool::new(true), later),
            Some(SessionEvent::Stopped { .. })
        ));
        released.store(true, Ordering::Release);
        assert!(await_adopted_release(&released, &AtomicBool::new(false), later).is_none());
    }

    // #1214 round 2 (must 4): agent-initiated stop (any `Stopping*` event) must end
    // the WebTransport entry immediately (`session_ended`), even while teardown (e.g. cloud
    // sync wait in `stop_source`) holds the runner open before terminal `Stopped`.
    #[test]
    fn agent_initiated_stop_ends_webtransport_while_teardown_is_held_open() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let _guard = TestRegistry;
        let registry = Arc::new(crate::webtransport::Registry::default());
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());

        for (sid, stop_event) in [
            ("p-idle", SessionEvent::StoppingFor("idle_timeout")),
            ("p-disc", SessionEvent::StoppingFor("client_disconnected")),
            ("p-unseen", SessionEvent::StoppingUnconnected),
            (
                "p-game",
                SessionEvent::StoppingWith(crate::session::runner::GAME_EXITED_DETAIL),
            ),
        ] {
            let tok = format!("tok-{sid}");
            registry.assign(
                sid,
                &crate::webtransport::Registry::token_hash_for_test(&tok),
                SystemTime::now() + Duration::from_secs(60),
            );
            let media = registry.set_ready_synthetic(sid).expect("media set");
            let attached = media
                .attach(false, Duration::ZERO)
                .expect("client attached");

            let teardown_release = Arc::new(AtomicBool::new(false));
            let teardown_gate = teardown_release.clone();
            let (mut mgr, _warm) = warm_manager();
            mgr.idle_reap_stopping = true;
            mgr.runner = Arc::new(move |_, _, _, _, _, _, _, _, _, _, _| {
                // Hold teardown open (simulating cloud sync wait in `stop_source`).
                while !teardown_gate.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            let (evt_tx, _evt_rx) = mpsc::channel(16);
            let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
            cfg.webtransport = true;
            mgr.pending.insert(
                sid.to_string(),
                PendingAssignment {
                    cfg,
                    assigned_at: Instant::now(),
                    preparation: None,
                    gpu_index: 0,
                    adopt: None,
                },
            );
            assert!(acked(mgr.handle_control(
                ControlMsg::SessionStart {
                    id: format!("start-{sid}"),
                    session_id: sid.to_string(),
                },
                &evt_tx,
                &diagnostic_sender(),
            )));

            // Runner emits its `stopping` event while still blocked in teardown (no Stopped yet).
            let out = mgr.relay(sid, stop_event);
            assert!(
                out.iter().any(
                    |m| matches!(m, AgentMsg::SessionState { state, .. } if state == "stopping")
                ),
                "{sid}: expected stopping report"
            );
            assert!(
                mgr.running.contains_key(sid),
                "{sid}: runner still in teardown"
            );
            assert_eq!(
                registry.probe_hello(sid, &tok),
                Err("session_ended"),
                "{sid}: WT hello must fail with session_ended while teardown is held open"
            );
            assert!(
                !registry.add_token(sid, "ff", SystemTime::now() + Duration::from_secs(60)),
                "{sid}: ended WT entry must refuse new tokens"
            );
            assert_eq!(
                attached.gone.get(),
                Some(&crate::webtransport::Gone::SessionEnded),
                "{sid}: live WT client must be ended immediately on stopping"
            );

            teardown_release.store(true, Ordering::Release);
            if let Some(t) = mgr.running.get_mut(sid).and_then(|h| h.thread.take()) {
                let _ = t.join();
            }
        }
    }

    // #1214 round 2 (must 6, agent side): the drain `failed` report carries a typed
    // `end_reason` on connections that negotiated `session_lifecycle_v1`, and omits it
    // on connections that did not.
    #[test]
    fn drained_play_sets_typed_end_reason_only_when_lifecycle_v1_negotiated() {
        for negotiated in [false, true] {
            let (mut mgr, warm) = warm_manager();
            // A flag-off wire change, pinned: before, a drain left this play to a fresh build.
            assert!(!mgr.hotload_cross_transport);
            mgr.lifecycle_v1 = negotiated;
            restream_claim(&mut mgr, &warm);
            warm.adopted.recv_timeout(WAIT).unwrap();
            let reports = mgr.begin_drain();
            let wire = as_wire(reports);
            let failed = wire
                .iter()
                .find(|m| m["type"] == "session_state" && m["session_id"] == "p1")
                .expect("drained play failed report");
            assert_eq!(failed["state"], "failed");
            if negotiated {
                assert_eq!(failed["end_reason"], "launch_failed");
            } else {
                assert!(
                    failed.get("end_reason").is_none(),
                    "must omit end_reason without session_lifecycle_v1: {failed}"
                );
            }
        }
    }

    // #1214 round 4 (I-a / F1): one adoption deadline from decision through relabel and
    // WebTransport publish. Stalling inside `on_adopt_relabel` past the deadline must let
    // the runner leave `wait` (never hang in `Claimed`), publish nothing, keep the label on
    // k1 (re-keyed, `adopted` popped, added home refs dropped), and build p1 fresh.
    #[test]
    fn stall_in_relabel_past_deadline_rejects_runner_publishes_nothing_and_builds_fresh() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let _guard = TestRegistry;
        let play = "p1-relabel-stall";
        let play_token = "relabel-stall-token";
        let registry = Arc::new(crate::webtransport::Registry::default());
        registry.assign(
            play,
            &crate::webtransport::Registry::token_hash_for_test(play_token),
            SystemTime::now() + Duration::from_secs(60),
        );
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());

        let (mut mgr, warm) = warm_manager();
        mgr.hotload_cross_transport = true;
        mgr.adopt_restream_deadline = Duration::from_millis(80);
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        // Add an extra home ref on p1 that k1 did not carry, to verify undo removes it.
        if let Some(c) = cfg.container.as_mut() {
            c.mounts.push("p1-extra-home:/tmp/p1-extra".to_string());
        }
        assert!(acked(start(&mut mgr, &warm, play, cfg, Some("k1"))));
        let (_, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        let decision = req.commit.expect("restream adoption carries commit gate");
        assert!(registry.stage_ready_synthetic(play));

        // Runner enters `wait` concurrently; stall inside `on_adopt_relabel` past the deadline
        // and verify the runner leaves `wait` (returning false) even while in `Claimed`.
        let runner_decision = decision.clone();
        let (wait_tx, wait_rx) = std::sync::mpsc::channel();
        let runner_wait = std::thread::spawn(move || {
            let _ = wait_tx.send(runner_decision.wait(&AtomicBool::new(false)));
        });
        let runner_wait_slot = Arc::new(std::sync::Mutex::new(Some(runner_wait)));
        let hook_wait = runner_wait_slot.clone();
        let hook_decision = decision.clone();
        let hook_seen_false = Arc::new(AtomicBool::new(false));
        let hook_seen_false_clone = hook_seen_false.clone();
        mgr.on_adopt_relabel = Some(Box::new(move |_| {
            std::thread::sleep(Duration::from_millis(120));
            let authorized = match wait_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(v) => v,
                Err(_) => {
                    hook_decision.reject();
                    if let Some(handle) = hook_wait.lock().unwrap().take() {
                        let _ = handle.join();
                    }
                    panic!("runner wait hung in Claimed during on_adopt_relabel past deadline");
                }
            };
            let handle = hook_wait.lock().unwrap().take().unwrap();
            handle.join().unwrap();
            assert!(!authorized, "runner wait must return false past deadline");
            hook_seen_false_clone.store(true, Ordering::SeqCst);
        }));

        mgr.restreamed(
            "k1",
            Ok(Duration::from_millis(5)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );

        assert!(
            hook_seen_false.load(Ordering::SeqCst),
            "on_adopt_relabel ran and observed runner wait returning false"
        );
        assert_eq!(decision.decided(), Some(false));
        assert_eq!(
            registry.probe_hello(play, play_token),
            Err("session_not_ready"),
            "staged sender must not be published past the deadline"
        );
        assert!(
            registry.media_of(play).is_none(),
            "no media published under play id"
        );
        assert_eq!(mgr.label("k1"), "k1", "label must stay on k1");
        assert!(mgr.running.contains_key("k1"), "k1 must remain re-keyed");
        assert!(
            mgr.running["k1"].adopted.is_empty(),
            "k1 adopted list must be popped"
        );
        assert!(
            !mgr.running["k1"]
                .home_refs
                .contains(&"p1-extra-home".to_string()),
            "p1's added home ref must be removed from k1"
        );
        assert!(mgr.running["k1"].stop.load(Ordering::Relaxed));
        assert_eq!(
            warm.started.recv_timeout(WAIT).unwrap().0,
            play,
            "p1 must be built fresh after relabel deadline miss"
        );
    }

    // #1214 round 4 (I-a / F1): even without a runner thread racing `wait`, `authorize` inside
    // the WebTransport registry lock checks the deadline as state at publish time.
    #[test]
    fn stall_in_relabel_without_waiter_still_fails_deadline_state_check_at_publish() {
        let _serial = crate::session::pipeline::takeover_tests::serial();
        let _guard = TestRegistry;
        let play = "p1-relabel-state-check";
        let play_token = "relabel-state-check-token";
        let registry = Arc::new(crate::webtransport::Registry::default());
        registry.assign(
            play,
            &crate::webtransport::Registry::token_hash_for_test(play_token),
            SystemTime::now() + Duration::from_secs(60),
        );
        *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());

        let (mut mgr, warm) = warm_manager();
        mgr.hotload_cross_transport = true;
        mgr.adopt_restream_deadline = Duration::from_millis(60);
        parked(&mut mgr, &warm, "k1", (1920, 1080));
        let mut cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        cfg.webtransport = true;
        assert!(acked(start(&mut mgr, &warm, play, cfg, Some("k1"))));
        let (_, req) = warm.adopted.recv_timeout(WAIT).unwrap();
        let decision = req.commit.expect("restream adoption carries commit gate");
        assert!(registry.stage_ready_synthetic(play));

        mgr.on_adopt_relabel = Some(Box::new(move |_| {
            std::thread::sleep(Duration::from_millis(100));
        }));

        mgr.restreamed(
            "k1",
            Ok(Duration::from_millis(5)),
            &warm.evt_tx,
            &diagnostic_sender(),
        );

        assert!(!decision.wait(&AtomicBool::new(false)));
        assert_eq!(
            registry.probe_hello(play, play_token),
            Err("session_not_ready")
        );
        assert_eq!(mgr.label("k1"), "k1");
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, play);
    }

    // #1214 round 5 (I-b / F2, F3, S3): real `run_connection_loop` two-connection integration
    // test with a fake control plane exercising the REAL disconnect wiring (`drop_restreams` +
    // `stop_gated_builds`) without the test calling either helper itself.
    //
    // Connection 1 assigns and starts p1 adopting k1 at a larger size (declined; p1 is gated on
    // k1's proof), then drops before k1's proof arrives. `run_connection_loop` runs its real
    // disconnect handler and reconnects on Connection 2, where the fake control plane reaps
    // assigned sessions from its live state map BEFORE reading `capacity`, then receives k1's
    // proof, then p1's `stopped` (never ahead of k1's proof, and no `session_lifecycle` for p1),
    // clears the home hold, and launches p2. Reverting `stop_gated_builds()` in the real
    // disconnect path lets p1 build fresh on Connection 2 and turns this test red.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_gated_fresh_build_never_runs_and_reports_after_replayed_proof() {
        let _facts = crate::buildinfo::INSTALL_FACTS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let actor = dir.path().join("actor.sock");
        let _actor = std::os::unix::net::UnixListener::bind(&actor).unwrap();
        let release_mgr = ReleaseManager::owned(&actor);
        let cp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let secret = dir.path().join("secret");
        let cfg = Config {
            control_plane_url: format!("ws://{}", cp.local_addr().unwrap()),
            ..test_cfg(secret.to_str().unwrap(), Some("enrollment-token"))
        };

        let (started_tx, started_rx) = std::sync::mpsc::channel::<(String, Option<SessionKind>)>();
        let ws1_dropped = Arc::new(AtomicBool::new(false));
        let ws1_dropped_runner = ws1_dropped.clone();
        let runner: RunnerFn = Arc::new(
            move |sid,
                  cfg,
                  evt,
                  _diag,
                  stop,
                  _sig,
                  _swap_rx,
                  _display,
                  _capture,
                  _metrics,
                  _adopt_rx| {
                let _ = started_tx.send((sid.clone(), cfg.kind));
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                if sid == "k1" {
                    // Hold k1's Stopped event until Connection 1 has dropped so k1's proof
                    // cannot be delivered on Connection 1.
                    while !ws1_dropped_runner.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let _ = evt.try_send((
                        sid.clone(),
                        SessionEvent::Stopped {
                            bytes_used: None,
                            detail: None,
                        },
                    ));
                }
            },
        );
        let (mut mgr, _refs) = manager_with_runner(runner);
        let (evt_tx, evt_rx) = mpsc::channel(64);
        mgr.gpu_inventory = vec![gpu(0, "software", None)];
        mgr.keep_gpu_inventory = true;
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            dir.path().join("ledger"),
        )
        .unwrap();
        // Only k1 is pre-recorded; p1 and p2 are recorded via real `session_assign` frames.
        assert!(ledger.record_active("k1").unwrap());
        mgr.home_cleanup = Some(ledger);
        mgr.home_source_retire = Some(Arc::new(|_: &str| true));

        // Park k1 at 1920x1080 before Connection 1 opens.
        mgr.pending.insert(
            "k1".to_string(),
            PendingAssignment {
                cfg: steam_cfg(SessionKind::Parked, "-silent", (1920, 1080)),
                assigned_at: Instant::now(),
                preparation: None,
                gpu_index: 0,
                adopt: None,
            },
        );
        assert!(acked(mgr.handle_control(
            ControlMsg::SessionStart {
                id: "start-k1".to_string(),
                session_id: "k1".to_string(),
            },
            &evt_tx,
            &diagnostic_sender(),
        )));
        assert_eq!(
            started_rx.recv_timeout(WAIT).unwrap(),
            ("k1".into(), Some(SessionKind::Parked))
        );
        mgr.on_event("k1", SessionEvent::Running);
        mgr.running["k1"].metrics.set_launch_helper_connected();

        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let ws1_dropped_cp = ws1_dropped.clone();
        std::thread::spawn(move || {
            fn next_json(
                ws: &mut tungstenite::WebSocket<std::net::TcpStream>,
            ) -> Result<serde_json::Value, tungstenite::Error> {
                loop {
                    match ws.read()? {
                        Message::Text(t) => return Ok(serde_json::from_str(&t).unwrap()),
                        Message::Ping(p) => {
                            let _ = ws.send(Message::Pong(p));
                        }
                        Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
                        Message::Close(_) => return Err(tungstenite::Error::ConnectionClosed),
                    }
                }
            }

            // Real fake-CP session table and home hold state across both connections.
            let mut cp_sessions: std::collections::BTreeMap<String, &'static str> =
                std::collections::BTreeMap::from([("k1".to_string(), "running")]);
            let mut home_holder: Option<String> = Some("k1".to_string());

            // --- Connection 1: register, receive capacity, claim k1 with larger p1, then drop ---
            let (stream1, _) = cp.accept().unwrap();
            stream1
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut ws1 = tungstenite::accept(stream1).unwrap();
            assert_eq!(next_json(&mut ws1).unwrap()["type"], "register");
            ws1.send(Message::Text(
                r#"{"type":"registered","host_id":"h1","node_secret":null,"heartbeat_interval_ms":60000,"session_lifecycle_v1":true}"#
                    .into(),
            ))
            .unwrap();
            assert_eq!(next_json(&mut ws1).unwrap()["type"], "capacity");

            // Claim k1 with p1 at 2560x1440 (larger than k1 -> agent declines and gates p1).
            cp_sessions.insert("k1".to_string(), "stopped");
            cp_sessions.insert("p1".to_string(), "assigned");
            ws1.send(Message::Text(
                serde_json::json!({
                    "type": "session_assign", "id": "assign-p1", "session_id": "p1",
                    "gpu_index": 0, "kind": "play", "adopt_session_id": "k1",
                    "stream": {"width": 2560, "height": 1440, "fps": 60,
                        "bitrate_kbps": 15000, "h264_profile": "constrained-baseline"}
                })
                .to_string()
                .into(),
            ))
            .unwrap();
            loop {
                let v = next_json(&mut ws1).unwrap();
                if v["type"] == "ack" && v["id"] == "assign-p1" {
                    assert_eq!(v["ok"], true, "p1 assign ack: {v}");
                    break;
                }
            }
            ws1.send(Message::Text(
                serde_json::json!({
                    "type": "session_start", "id": "start-p1", "session_id": "p1"
                })
                .to_string()
                .into(),
            ))
            .unwrap();
            loop {
                let v = next_json(&mut ws1).unwrap();
                if v["type"] == "ack" && v["id"] == "start-p1" {
                    assert_eq!(v["ok"], true, "p1 start ack: {v}");
                    break;
                }
            }
            // Drop Connection 1 before k1's proof arrives, then release k1's runner exit.
            drop(ws1);
            ws1_dropped_cp.store(true, Ordering::Release);

            // --- Connection 2: register, reap assigned sessions BEFORE capacity, collect frames ---
            let (stream2, _) = cp.accept().unwrap();
            stream2
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut ws2 = tungstenite::accept(stream2).unwrap();
            assert_eq!(next_json(&mut ws2).unwrap()["type"], "register");
            ws2.send(Message::Text(
                r#"{"type":"registered","host_id":"h1","node_secret":null,"heartbeat_interval_ms":60000,"session_lifecycle_v1":true}"#
                    .into(),
            ))
            .unwrap();

            // Real CP reconnect order (AgentReconnected runs BEFORE handleCapacity):
            // reap every stale `assigned` session from the live state table.
            let mut reaped_before_capacity = Vec::new();
            for (sid, state) in cp_sessions.iter_mut() {
                if *state == "assigned" {
                    *state = "failed";
                    reaped_before_capacity.push(sid.clone());
                }
            }

            let mut frames = Vec::new();
            let mut saw_k1_proof = false;
            let mut saw_p1_stopped = false;
            let mut p1_state_at_capacity = None;
            while !(saw_k1_proof && saw_p1_stopped) {
                let v = match next_json(&mut ws2) {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = seen_tx.send(Err(format!(
                            "connection 2 ended before k1 proof and p1 stopped (saw_k1={saw_k1_proof}, saw_p1={saw_p1_stopped}): {err}; frames={frames:?}"
                        )));
                        return;
                    }
                };
                if v["type"] == "capacity" {
                    p1_state_at_capacity = cp_sessions.get("p1").copied();
                }
                if v["type"] == "session_state"
                    && v["session_id"] == "k1"
                    && v["state"] == "stopped"
                {
                    saw_k1_proof = true;
                    // Reaped p1 is no longer live, so k1's proof clears the home hold.
                    if cp_sessions.get("p1") == Some(&"failed")
                        && home_holder.as_deref() == Some("k1")
                    {
                        home_holder = None;
                    }
                }
                if v["type"] == "session_state"
                    && v["session_id"] == "p1"
                    && v["state"] == "stopped"
                {
                    saw_p1_stopped = true;
                }
                frames.push(v);
            }
            assert!(
                home_holder.is_none(),
                "k1 proof must clear the home hold before p2 launches: {home_holder:?}"
            );

            // Quick relaunch on the same home: assign + start p2.
            ws2.send(Message::Text(
                serde_json::json!({
                    "type": "session_assign", "id": "assign-p2", "session_id": "p2",
                    "gpu_index": 0,
                    "stream": {"width": 1920, "height": 1080, "fps": 60,
                        "bitrate_kbps": 15000, "h264_profile": "constrained-baseline"}
                })
                .to_string()
                .into(),
            ))
            .unwrap();
            loop {
                let v = next_json(&mut ws2).unwrap();
                if v["type"] == "ack" && v["id"] == "assign-p2" {
                    assert_eq!(v["ok"], true, "p2 assign ack: {v}");
                    break;
                }
            }
            ws2.send(Message::Text(
                serde_json::json!({
                    "type": "session_start", "id": "start-p2", "session_id": "p2"
                })
                .to_string()
                .into(),
            ))
            .unwrap();
            loop {
                let v = next_json(&mut ws2).unwrap();
                if v["type"] == "ack" && v["id"] == "start-p2" {
                    assert_eq!(v["ok"], true, "p2 start ack: {v}");
                    break;
                }
            }
            let _ = seen_tx.send(Ok((reaped_before_capacity, p1_state_at_capacity, frames)));
            // Drop `ws2` to end Connection 2.
        });

        let health = HealthState::new();
        let image_mgr = test_image_mgr();
        let mut sessions = HostSessions::new(
            LiveRefs::default(),
            health.clone(),
            String::new(),
            image_mgr.clone(),
            release_mgr.clone(),
        );
        sessions.mgr = mgr;
        sessions.evt_tx = evt_tx;
        sessions.evt_rx = Some(evt_rx);

        let loop_fut = run_connection_loop(
            &cfg,
            &health,
            "",
            "test",
            &image_mgr,
            &release_mgr,
            &mut sessions,
            Duration::from_secs(30),
            Duration::from_millis(20),
            Some(2),
        );
        let _ = tokio::time::timeout(Duration::from_secs(20), loop_fut).await;

        let (reaped, p1_at_cap, frames) = seen_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("fake control plane completed exchange")
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            reaped,
            vec!["p1".to_string()],
            "fake CP must reap assigned p1 before capacity"
        );
        assert_eq!(
            p1_at_cap,
            Some("failed"),
            "p1 must already be failed when capacity arrives"
        );
        let cap_pos = frames.iter().position(|v| v["type"] == "capacity");
        let k1_pos = frames.iter().position(|v| {
            v["type"] == "session_state" && v["session_id"] == "k1" && v["state"] == "stopped"
        });
        let p1_pos = frames.iter().position(|v| {
            v["type"] == "session_state" && v["session_id"] == "p1" && v["state"] == "stopped"
        });
        assert!(
            cap_pos.is_some() && cap_pos < k1_pos && k1_pos < p1_pos,
            "order must be capacity < k1 proof < p1 stopped: {frames:?}"
        );
        assert!(
            !frames[..k1_pos.unwrap()]
                .iter()
                .any(|v| v["session_id"] == "p1"),
            "no message under p1 may precede k1's proof: {frames:?}"
        );
        assert!(
            !frames
                .iter()
                .any(|v| v["type"] == "session_lifecycle" && v["session_id"] == "p1"),
            "stopped gated p1 must not emit session_lifecycle: {frames:?}"
        );
        // p2 is the ONLY fresh build that ever mounts the home; reaped p1 is never built.
        let mut started_ids = Vec::new();
        started_ids.push(started_rx.recv_timeout(WAIT).unwrap().0);
        while let Ok((sid, _)) = started_rx.recv_timeout(Duration::from_millis(150)) {
            started_ids.push(sid);
        }
        assert_eq!(
            started_ids,
            vec!["p2".to_string()],
            "reaped p1 must never be built; only p2 mounts the home: {started_ids:?}"
        );
        sessions.mgr.stop_all();
    }

    // #1214 round 4 (I-d / F6): arm the GPU-global drain restart BEFORE sending the drain
    // reports, so a failed send still restarts the agent process.
    #[tokio::test]
    async fn a_failed_drain_send_still_restarts() {
        let (mut mgr, warm) = warm_manager();
        restream_claim(&mut mgr, &warm);
        warm.adopted.recv_timeout(WAIT).unwrap();

        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<i32>();
        let exit_slot = Arc::new(std::sync::Mutex::new(Some(exit_tx)));
        let mut sink = Box::pin(futures_util::sink::unfold((), |(), _msg: Message| async {
            Err::<(), _>(tokio_tungstenite::tungstenite::Error::ConnectionClosed)
        }));
        let res = start_gpu_global_drain(
            &mut mgr,
            &mut sink,
            Duration::from_millis(20),
            move |code| {
                if let Some(tx) = exit_slot.lock().unwrap().take() {
                    let _ = tx.send(code);
                }
            },
        )
        .await;
        assert!(res.is_err(), "failed drain send should propagate its error");
        let code = tokio::time::timeout(Duration::from_secs(2), exit_rx)
            .await
            .expect("restart must still fire after a failed drain send")
            .unwrap();
        assert_eq!(code, 0);
        assert!(mgr.draining);
    }

    // #1214 round 4 (I-d / F6): once a GPU-global drain starts, a reconnect (`begin_connection`)
    // must NOT clear `draining`; new `session_assign` commands are still refused.
    #[test]
    fn drain_survives_begin_connection_and_still_refuses_session_assign() {
        let (mut mgr, warm) = warm_manager();
        let _ = mgr.begin_drain();
        assert!(mgr.draining);
        mgr.begin_connection(Vec::new(), Vec::new());
        assert!(mgr.draining, "begin_connection must not clear draining");
        let assign: ControlMsg = serde_json::from_value(serde_json::json!({
            "type": "session_assign",
            "id": "assign-after-drain",
            "session_id": "s-after-drain",
            "gpu_index": 0,
            "stream": {
                "width": 1920,
                "height": 1080,
                "fps": 60,
                "bitrate_kbps": 15000,
                "h264_profile": "constrained-baseline"
            }
        }))
        .unwrap();
        let reply = mgr.handle_control(assign, &warm.evt_tx, &diagnostic_sender());
        assert!(
            matches!(reply, Some(AgentMsg::Ack { ok: false, .. })),
            "session_assign after drain + begin_connection must be refused: {reply:?}"
        );
    }

    // #1214 round 4 (I-d / F5): terminal proofs are cached semantically and encoded for the
    // CURRENT connection — replaying a proof produced on a `session_lifecycle_v1` connection
    // to a non-lifecycle connection carries no `end_reason`.
    #[test]
    fn a_replayed_proof_to_a_non_lifecycle_connection_carries_no_end_reason() {
        let dir = tempfile::tempdir().unwrap();
        let (mut mgr, warm) = warm_manager();
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            dir.path().join("ledger"),
        )
        .unwrap();
        assert!(ledger.record_active("p1").unwrap());
        mgr.home_cleanup = Some(ledger);
        mgr.home_source_retire = Some(Arc::new(|_: &str| true));
        mgr.lifecycle_connected(true);

        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();
        mgr.running["p1"].stop.store(true, Ordering::Relaxed);
        wait_for_finished_thread(&mgr, "p1");

        // Live send on a lifecycle_v1=true connection carries end_reason="launch_failed".
        let live = as_wire(mgr.relay(
            "p1",
            SessionEvent::AppFailed {
                reason: "app never drew".to_string(),
                reason_code: crate::session::runner::REASON_APP_NEVER_PRESENTED,
                app_log_tail: Vec::new(),
            },
        ));
        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["end_reason"], "launch_failed");

        // Reconnect to a control plane that did NOT echo session_lifecycle_v1:
        // replay must omit `end_reason`.
        mgr.lifecycle_connected(false);
        let replay_old = as_wire(mgr.undelivered_proofs());
        assert_eq!(replay_old.len(), 1);
        assert!(
            replay_old[0].get("end_reason").is_none(),
            "non-lifecycle connection must not receive end_reason: {:?}",
            replay_old[0]
        );
        assert_eq!(replay_old[0]["session_id"], "p1");
        assert_eq!(replay_old[0]["state"], "failed");

        // And reconnecting to a lifecycle_v1=true connection includes it again.
        mgr.lifecycle_connected(true);
        let replay_new = as_wire(mgr.undelivered_proofs());
        assert_eq!(replay_new[0]["end_reason"], "launch_failed");
    }

    // #1214 round 4 (I-d / F5): a replayed swap-caused terminal keeps its `swap_id` on a
    // `session_lifecycle_v1` connection (and omits it on a non-lifecycle connection).
    #[test]
    fn a_replayed_stamped_terminal_keeps_its_swap_id() {
        let dir = tempfile::tempdir().unwrap();
        let (mut mgr, warm) = warm_manager();
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            dir.path().join("ledger"),
        )
        .unwrap();
        assert!(ledger.record_active("p0").unwrap());
        mgr.home_cleanup = Some(ledger);
        mgr.home_source_retire = Some(Arc::new(|_: &str| true));
        mgr.lifecycle_connected(true);

        let cfg = steam_cfg(SessionKind::Play, "-applaunch 620", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();

        // Start a stamped swap so `pending_swap()` holds "swap-1".
        assert!(acked(Some(lifecycle_swap(&mut mgr, &warm, "swap-1"))));
        mgr.running["p0"].stop.store(true, Ordering::Relaxed);
        wait_for_finished_thread(&mgr, "p0");

        // Swap-caused failure: live wire message carries swap_id="swap-1" and end_reason.
        let live = as_wire(mgr.relay(
            "p0",
            SessionEvent::AppFailed {
                reason: "swap app exited early".to_string(),
                reason_code: crate::session::runner::REASON_APP_NEVER_PRESENTED,
                app_log_tail: Vec::new(),
            },
        ));
        let live_state = live
            .iter()
            .find(|m| m["type"] == "session_state")
            .expect("live session_state");
        assert_eq!(live_state["swap_id"], "swap-1");
        assert_eq!(live_state["end_reason"], "launch_failed");

        // Send failed -> replayed on a lifecycle_v1=true connection keeps swap_id="swap-1".
        mgr.lifecycle_connected(true);
        let replay_v1 = as_wire(mgr.undelivered_proofs());
        assert_eq!(replay_v1.len(), 1);
        assert_eq!(
            replay_v1[0]["swap_id"], "swap-1",
            "replayed stamped terminal must keep swap_id: {:?}",
            replay_v1[0]
        );
        assert_eq!(replay_v1[0]["end_reason"], "launch_failed");

        // On a non-lifecycle connection, both swap_id and end_reason are omitted.
        mgr.lifecycle_connected(false);
        let replay_plain = as_wire(mgr.undelivered_proofs());
        assert_eq!(replay_plain.len(), 1);
        assert!(
            replay_plain[0].get("swap_id").is_none(),
            "non-lifecycle connection must omit swap_id: {:?}",
            replay_plain[0]
        );
        assert!(
            replay_plain[0].get("end_reason").is_none(),
            "non-lifecycle connection must omit end_reason: {:?}",
            replay_plain[0]
        );
    }

    /// Drives a real `run_connection_loop` declined-adoption teardown with a 60 s heartbeat
    /// (so no heartbeat tick fires) where `k1` emits `Stopped` BEFORE unwinding its body,
    /// forcing `prove_home_terminal` onto `pending_home_terminal`. Returns the elapsed time
    /// from `k1` finishing its runner body to the control plane receiving `k1`'s proof.
    async fn run_declined_pending_terminal_delivery(
        backstop: Option<Duration>,
        drop_signal: bool,
    ) -> Duration {
        let _facts = crate::buildinfo::INSTALL_FACTS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let actor = dir.path().join("actor.sock");
        let _actor = std::os::unix::net::UnixListener::bind(&actor).unwrap();
        let release_mgr = ReleaseManager::owned(&actor);
        let cp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let secret = dir.path().join("secret");
        let cfg = Config {
            control_plane_url: format!("ws://{}", cp.local_addr().unwrap()),
            ..test_cfg(secret.to_str().unwrap(), Some("enrollment-token"))
        };

        let (started_tx, started_rx) = std::sync::mpsc::channel::<String>();
        let k1_finished_at = Arc::new(Mutex::new(None::<Instant>));
        let k1_finished_runner = k1_finished_at.clone();
        let runner: RunnerFn = Arc::new(
            move |sid,
                  _cfg,
                  evt,
                  _diag,
                  stop,
                  _sig,
                  _swap_rx,
                  _display,
                  _capture,
                  _metrics,
                  _adopt_rx| {
                let _ = started_tx.send(sid.clone());
                if sid == "p1" {
                    let _ = evt.try_send((sid.clone(), SessionEvent::Starting));
                }
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                if sid == "k1" {
                    // Emit `Stopped` BEFORE unwinding locals, reproducing the real runner's
                    // `emit(Stopped); return;` order so `evt_rx` always hits `!runner_finished()`
                    // and parks the proof in `pending_home_terminal`.
                    let _ = evt.try_send((
                        sid.clone(),
                        SessionEvent::Stopped {
                            bytes_used: None,
                            detail: None,
                        },
                    ));
                    // Wait until `evt_rx` has dequeued `Stopped`, plus a short unwind pause so
                    // `prove_home_terminal` has stashed `pending_home_terminal` before exit.
                    let drain_deadline = Instant::now() + Duration::from_secs(2);
                    while evt.capacity() < evt.max_capacity() && Instant::now() < drain_deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    std::thread::sleep(Duration::from_millis(40));
                    *k1_finished_runner.lock().unwrap() = Some(Instant::now());
                }
            },
        );

        let (mut mgr, _refs) = manager_with_runner(runner);
        let (evt_tx, evt_rx) = mpsc::channel(64);
        mgr.gpu_inventory = vec![gpu(0, "software", None)];
        mgr.keep_gpu_inventory = true;
        mgr.pending_home_terminal_backstop = backstop;
        mgr.drop_runner_exit_signal = drop_signal;
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            dir.path().join("ledger"),
        )
        .unwrap();
        assert!(ledger.record_active("k1").unwrap());
        mgr.home_cleanup = Some(ledger);
        let retire_calls = Arc::new(Mutex::new(Vec::<(String, Instant)>::new()));
        let retire_calls_cb = retire_calls.clone();
        mgr.home_source_retire = Some(Arc::new(move |id: &str| {
            retire_calls_cb
                .lock()
                .unwrap()
                .push((id.to_string(), Instant::now()));
            true
        }));

        // Park k1 at 1920x1080 before the connection opens.
        mgr.pending.insert(
            "k1".to_string(),
            PendingAssignment {
                cfg: steam_cfg(SessionKind::Parked, "-silent", (1920, 1080)),
                assigned_at: Instant::now(),
                preparation: None,
                gpu_index: 0,
                adopt: None,
            },
        );
        assert!(acked(mgr.handle_control(
            ControlMsg::SessionStart {
                id: "start-k1".to_string(),
                session_id: "k1".to_string(),
            },
            &evt_tx,
            &diagnostic_sender(),
        )));
        assert_eq!(started_rx.recv_timeout(WAIT).unwrap(), "k1");
        mgr.on_event("k1", SessionEvent::Running);
        mgr.running["k1"].metrics.set_launch_helper_connected();

        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            fn next_json(
                ws: &mut tungstenite::WebSocket<std::net::TcpStream>,
            ) -> Result<serde_json::Value, tungstenite::Error> {
                loop {
                    match ws.read()? {
                        Message::Text(t) => return Ok(serde_json::from_str(&t).unwrap()),
                        Message::Ping(p) => {
                            let _ = ws.send(Message::Pong(p));
                        }
                        Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
                        Message::Close(_) => return Err(tungstenite::Error::ConnectionClosed),
                    }
                }
            }

            let (stream, _) = cp.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            assert_eq!(next_json(&mut ws).unwrap()["type"], "register");
            // 60 s heartbeat so no heartbeat tick fires during the test.
            ws.send(Message::Text(
                r#"{"type":"registered","host_id":"h1","node_secret":null,"heartbeat_interval_ms":60000,"session_lifecycle_v1":true}"#
                    .into(),
            ))
            .unwrap();
            assert_eq!(next_json(&mut ws).unwrap()["type"], "capacity");

            // Claim k1 with p1 at 2560x1440 (larger -> declined; p1 gated on k1's proof).
            ws.send(Message::Text(
                serde_json::json!({
                    "type": "session_assign", "id": "assign-p1", "session_id": "p1",
                    "gpu_index": 0, "kind": "play", "adopt_session_id": "k1",
                    "stream": {"width": 2560, "height": 1440, "fps": 60,
                        "bitrate_kbps": 15000, "h264_profile": "constrained-baseline"}
                })
                .to_string()
                .into(),
            ))
            .unwrap();
            loop {
                let v = next_json(&mut ws).unwrap();
                if v["type"] == "ack" && v["id"] == "assign-p1" {
                    assert_eq!(v["ok"], true, "p1 assign ack: {v}");
                    break;
                }
            }
            ws.send(Message::Text(
                serde_json::json!({
                    "type": "session_start", "id": "start-p1", "session_id": "p1"
                })
                .to_string()
                .into(),
            ))
            .unwrap();
            loop {
                let v = next_json(&mut ws).unwrap();
                if v["type"] == "ack" && v["id"] == "start-p1" {
                    assert_eq!(v["ok"], true, "p1 start ack: {v}");
                    break;
                }
            }

            // Now wait for k1's terminal proof and p1's `starting` with a tight 2 s read
            // timeout (30x shorter than the 60 s heartbeat).
            ws.get_ref()
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut frames = Vec::new();
            let mut proof_received_at = None;
            let mut saw_p1_starting = false;
            while !(proof_received_at.is_some() && saw_p1_starting) {
                let v = match next_json(&mut ws) {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = seen_tx.send(Err(format!(
                            "timed out waiting for k1 proof / p1 starting without heartbeat (proof={}, p1_starting={saw_p1_starting}): {err}; frames={frames:?}",
                            proof_received_at.is_some()
                        )));
                        return;
                    }
                };
                if v["type"] == "session_state"
                    && v["session_id"] == "k1"
                    && v["state"] == "stopped"
                {
                    proof_received_at = Some(Instant::now());
                }
                if v["type"] == "session_state"
                    && v["session_id"] == "p1"
                    && v["state"] == "starting"
                {
                    saw_p1_starting = true;
                }
                frames.push(v);
            }
            let _ = seen_tx.send(Ok((proof_received_at.unwrap(), frames)));
        });

        let health = HealthState::new();
        let image_mgr = test_image_mgr();
        let mut sessions = HostSessions::new(
            LiveRefs::default(),
            health.clone(),
            String::new(),
            image_mgr.clone(),
            release_mgr.clone(),
        );
        sessions.mgr = mgr;
        sessions.evt_tx = evt_tx;
        sessions.evt_rx = Some(evt_rx);

        let loop_fut = run_connection_loop(
            &cfg,
            &health,
            "",
            "test",
            &image_mgr,
            &release_mgr,
            &mut sessions,
            Duration::from_secs(30),
            Duration::from_millis(20),
            Some(1),
        );
        let _ = tokio::time::timeout(Duration::from_secs(10), loop_fut).await;

        let (proof_received_at, frames) = seen_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("fake control plane completed exchange")
            .unwrap_or_else(|e| panic!("{e}"));

        assert!(
            !frames.iter().any(|v| v["type"] == "heartbeat"),
            "no heartbeat tick may fire during the test: {frames:?}"
        );
        let k1_pos = frames.iter().position(|v| {
            v["type"] == "session_state" && v["session_id"] == "k1" && v["state"] == "stopped"
        });
        let p1_pos = frames.iter().position(|v| {
            v["type"] == "session_state" && v["session_id"] == "p1" && v["state"] == "starting"
        });
        assert!(
            k1_pos.is_some() && p1_pos.is_some() && k1_pos < p1_pos,
            "k1 proof must precede p1 starting on the wire: {frames:?}"
        );
        assert!(
            !frames[..k1_pos.unwrap()]
                .iter()
                .any(|v| v["session_id"] == "p1"),
            "no message under p1 may precede k1's proof: {frames:?}"
        );
        assert_eq!(
            sessions.mgr.home_cleanup.as_ref().unwrap().state("k1"),
            Some(crate::home_cleanup::TerminalKind::Stopped),
            "k1 must be durably retired in the ledger"
        );
        let finished_at = k1_finished_at
            .lock()
            .unwrap()
            .expect("k1 runner must have finished");
        let retires = retire_calls.lock().unwrap();
        assert_eq!(
            retires.len(),
            1,
            "k1 sources must be retired once: {retires:?}"
        );
        assert_eq!(retires[0].0, "k1");
        assert!(
            retires[0].1 >= finished_at,
            "verified retire must run only after k1 finished unwinding"
        );
        let latency = proof_received_at.saturating_duration_since(finished_at);
        assert!(
            latency < Duration::from_millis(200),
            "k1 terminal proof took {latency:?} after runner exit (expected < 200ms)"
        );
        assert_eq!(started_rx.recv_timeout(WAIT).unwrap(), "p1");
        sessions.mgr.stop_all();
        latency
    }

    // #1214 U1 (a) Primary path: when `prove_home_terminal` defers on `!runner_finished()`,
    // the runner thread's last-act exit wake delivers the proof within 200 ms after runner
    // exit with NO heartbeat tick and with the backstop timer disabled.
    #[tokio::test(flavor = "multi_thread")]
    async fn pending_home_terminal_primary_wake_delivers_proof_without_heartbeat_or_backstop() {
        let _ = run_declined_pending_terminal_delivery(None, false).await;
    }

    // #1214 U1 (b) Missed signal: if the runner thread's last-act wake signal is dropped,
    // the short bounded backstop retry still delivers the proof within 200 ms after runner
    // exit with NO heartbeat tick.
    #[tokio::test(flavor = "multi_thread")]
    async fn pending_home_terminal_backstop_delivers_proof_when_exit_signal_is_dropped() {
        let _ = run_declined_pending_terminal_delivery(
            Some(PENDING_HOME_TERMINAL_RETRY_INTERVAL),
            true,
        )
        .await;
    }

    /// #1800: a runner thread that has marked its exit and not ended yet does not hold up the
    /// terminal proof.
    #[test]
    fn the_terminal_proof_does_not_wait_for_a_thread_past_its_exit_mark() {
        let dir = tempfile::tempdir().unwrap();
        let (mut mgr, _refs) = manager_with_runner(Arc::new(|_, _, _, _, _, _, _, _, _, _, _| {}));
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            dir.path().join("ledger"),
        )
        .unwrap();
        assert!(ledger.record_active("p0").unwrap());
        mgr.home_cleanup = Some(ledger);
        mgr.home_source_retire = Some(Arc::new(|_: &str| true));
        let (tx, _rx) = mpsc::channel(8);
        start_seam_session(&mut mgr, "p0", &tx);
        wait_for_finished_thread(&mgr, "p0");

        // Stands in for the thread between the two; it ends by itself so that a join fails
        // the test instead of hanging it.
        let (let_go, held_open) = std::sync::mpsc::channel::<()>();
        let ended = Arc::new(AtomicBool::new(false));
        let ended_flag = ended.clone();
        let handle = mgr.running.get_mut("p0").unwrap();
        assert!(handle.exited.load(Ordering::Acquire));
        handle.thread = Some(std::thread::spawn(move || {
            let _ = held_open.recv_timeout(WAIT);
            ended_flag.store(true, Ordering::Release);
        }));

        let proof = mgr.prove_home_terminal(
            "p0",
            SessionEvent::Stopped {
                bytes_used: None,
                detail: None,
            },
            None,
        );
        assert!(
            !ended.load(Ordering::Acquire),
            "the proof waited for the thread to end"
        );
        assert!(
            matches!(proof, Some(AgentMsg::SessionState { ref state, .. }) if state == "stopped")
        );
        assert!(!mgr.running.contains_key("p0"));
        drop(let_go);
    }

    /// #1800: declining a parked runtime closes its adoption channel before its runner sees
    /// the stop, which is how the runner knows not to measure a home nobody reads. A session's
    /// own stop leaves the channel open.
    #[test]
    fn a_declined_parked_runtimes_runner_finds_its_adoption_channel_closed() {
        use std::sync::mpsc::TryRecvError;
        let (started_tx, started) = std::sync::mpsc::channel();
        let (ended_tx, ended) = std::sync::mpsc::channel();
        let runner: RunnerFn = Arc::new(
            move |sid, cfg, _evt, _diag, stop, _sig, _swap, _display, _cap, _m, adopt_rx| {
                let _ = started_tx.send((sid.clone(), cfg.kind));
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let _ = ended_tx.send((sid, adopt_rx.try_recv().err()));
            },
        );
        let (mut mgr, _refs) = manager_with_runner(runner);
        let (evt_tx, _evt_rx) = mpsc::channel(64);
        let warm = Warm {
            started,
            adopted: std::sync::mpsc::channel().1,
            swaps: std::sync::mpsc::channel().1,
            evt_tx,
            _evt_rx,
        };
        parked(&mut mgr, &warm, "k1", (1280, 720));
        // Larger than k1 was built: declined, and p1 is built fresh.
        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p1", cfg, Some("k1"))));
        assert_eq!(
            ended.recv_timeout(WAIT).unwrap(),
            ("k1".to_string(), Some(TryRecvError::Disconnected))
        );
        assert_eq!(warm.started.recv_timeout(WAIT).unwrap().0, "p1");
        assert!(acked(stop(&mut mgr, &warm, "p1")));
        assert_eq!(
            ended.recv_timeout(WAIT).unwrap(),
            ("p1".to_string(), Some(TryRecvError::Empty))
        );
    }

    // #1214 U1: the fast backstop retry for `pending_home_terminal` is bounded and disarms
    // once its window expires, leaving the 5 s heartbeat reconcile as the last resort.
    #[test]
    fn pending_home_terminal_backstop_is_bounded_and_hands_off_to_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let (mut mgr, warm) = warm_manager();
        let mut ledger = crate::home_cleanup::HomeCleanupLedger::open_after_startup_cleanup(
            dir.path().join("ledger"),
        )
        .unwrap();
        assert!(ledger.record_active("p0").unwrap());
        mgr.home_cleanup = Some(ledger);
        mgr.home_source_retire = Some(Arc::new(|_: &str| true));

        let cfg = steam_cfg(SessionKind::Play, "-applaunch 730", (1920, 1080));
        assert!(acked(start(&mut mgr, &warm, "p0", cfg, None)));
        warm.started.recv_timeout(WAIT).unwrap();

        // Runner is still live -> `prove_home_terminal` defers and arms the backstop.
        assert!(mgr
            .prove_home_terminal(
                "p0",
                SessionEvent::Stopped {
                    bytes_used: None,
                    detail: None,
                },
                None,
            )
            .is_none());
        let first_due = mgr
            .next_pending_home_terminal_retry()
            .expect("backstop retry must be armed");

        // While inside the window, a due tick advances `next_at` by one backstop step.
        assert!(mgr.flush_pending_home_terminals_due(first_due).is_empty());
        let second_due = mgr
            .next_pending_home_terminal_retry()
            .expect("backstop retry stays armed inside window");
        assert!(second_due > first_due);

        // Past the retry window, the backstop disarms so the 5 s heartbeat takes over.
        let past_window = first_due + PENDING_HOME_TERMINAL_RETRY_WINDOW + Duration::from_secs(1);
        assert!(mgr.flush_pending_home_terminals_due(past_window).is_empty());
        assert_eq!(
            mgr.next_pending_home_terminal_retry(),
            None,
            "backstop must disarm after its bounded window"
        );
        assert!(
            mgr.running["p0"].pending_home_terminal.is_some(),
            "pending terminal remains queued for the 5 s heartbeat last resort"
        );
        mgr.stop_all();
    }

    #[test]
    fn capacity_effective_settings_carries_wt_sender_knobs_and_deployment_settings_omits_them() {
        use crate::session::settings::{RuntimeSettings, WtAudioPacing, WtCapacity};

        let settings = RuntimeSettings::baseline_with(&|_| None);
        // deployment_map() reads effective_map() and parses non-string catalog values as JSON:
        // it must not panic and must not contain either env-only WT sender key.
        let deployment = settings.deployment_map();
        assert!(
            !deployment.contains_key("wt_audio_pacing"),
            "deployment_settings must not carry wt_audio_pacing"
        );
        assert!(
            !deployment.contains_key("wt_capacity"),
            "deployment_settings must not carry wt_capacity"
        );
        assert!(!settings.effective_map().contains_key("wt_audio_pacing"));
        assert!(!settings.effective_map().contains_key("wt_capacity"));

        for (pacing, want_pacing) in [
            (WtAudioPacing::On, "on"),
            (WtAudioPacing::Keyed, "keyed"),
            (WtAudioPacing::Off, "off"),
        ] {
            for (cap, want_cap) in [(WtCapacity::Legacy, "legacy"), (WtCapacity::V2, "v2")] {
                let eff = capacity_effective_settings_with(&settings, pacing, cap);
                assert_eq!(
                    eff.get("wt_audio_pacing").map(String::as_str),
                    Some(want_pacing)
                );
                assert_eq!(eff.get("wt_capacity").map(String::as_str), Some(want_cap));
            }
        }
    }

    #[tokio::test]
    async fn send_fresh_capacity_includes_wt_sender_settings_and_omits_them_from_deployment() {
        use futures_util::sink;

        let live_refs =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let mut mgr = SessionManager::new(
            live_refs,
            HealthState::new(),
            Vec::new(),
            Vec::new(),
            String::new(),
            test_image_mgr(),
            test_release_mgr(),
        );
        let sent = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink_buf = sent.clone();
        let mut ws = Box::pin(sink::unfold((), move |(), msg: Message| {
            let sink_buf = sink_buf.clone();
            async move {
                if let Message::Text(t) = msg {
                    sink_buf.lock().unwrap().push(t.to_string());
                }
                Ok::<(), tokio_tungstenite::tungstenite::Error>(())
            }
        }));
        send_fresh_capacity(&mut ws, &mut mgr).await.unwrap();
        let texts = sent.lock().unwrap();
        assert_eq!(texts.len(), 1);
        let json: serde_json::Value = serde_json::from_str(&texts[0]).unwrap();
        assert_eq!(json["type"], "capacity");
        let eff = json["effective_settings"]
            .as_object()
            .expect("capacity report carries effective_settings");
        assert_eq!(
            eff.get("wt_audio_pacing").and_then(|v| v.as_str()),
            Some(crate::session::settings::wt_audio_pacing().as_str())
        );
        assert_eq!(
            eff.get("wt_capacity").and_then(|v| v.as_str()),
            Some(crate::session::settings::wt_capacity().as_str())
        );
        let dep = json["deployment_settings"]
            .as_object()
            .expect("capacity report carries deployment_settings");
        assert!(!dep.contains_key("wt_audio_pacing"));
        assert!(!dep.contains_key("wt_capacity"));
    }
}
