//! The production [`ProbeRunner`]: one probe target to one bounded run.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

use crate::messages::GpuCapacity;
use crate::session::settings::{EncoderFallback, RuntimeSettings};
use crate::session::warmup::gate::{GateRefusal, WarmupControl};

use super::app_gpu;
use super::audio;
use super::child::{run_child, ChildSpec};
use super::container::{ContainerProbeEnd, Observed};
use super::media;
use super::orchestrator::{BoxFuture, ProbeRunner, RunEnd};
use super::outcome::{child_outcome, ChildEnd, ProbeOutcome};
use super::{ProbeCodec, ProbeKind, ProbeTarget};

const INPUT_DEADLINE: Duration = Duration::from_secs(20);
/// Must exceed the media child's own 15 s encode budget plus GStreamer init.
const MEDIA_DEADLINE: Duration = Duration::from_secs(45);
/// Must exceed the codec probe's own 10 s budget plus GStreamer init.
const CODEC_DEADLINE: Duration = Duration::from_secs(25);

fn media_deadline(codec: Option<ProbeCodec>) -> Duration {
    if codec.is_some() {
        CODEC_DEADLINE
    } else {
        MEDIA_DEADLINE
    }
}
/// Must exceed the application-GPU probe's own 20 s in-container timeout.
const APPLICATION_GPU_DEADLINE: Duration = Duration::from_secs(30);

/// A fresh identity for one probe run: never minted over an unreconciled one, since the
/// runner never starts a container probe of a kind still waiting on `reconcile`.
fn probe_nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    )
}

/// `None` when the host is unpinned or pinned to `gpu` itself; `Some(summary)` when a
/// probe there would be a false alarm because the scheduler never places a session on
/// any other GPU.
fn pin_mismatch(settings: &RuntimeSettings, inventory: &[GpuCapacity], gpu: i32) -> Option<String> {
    let gpu_cap = inventory.iter().find(|g| g.index == gpu)?;
    let pinned = &settings.render_node;
    if pinned.is_empty() || pinned == "software" {
        return None;
    }
    let matches_pin = gpu_cap.render_node.as_deref() == Some(pinned.as_str())
        || gpu_cap.device_path.as_deref() == Some(pinned.as_str());
    (!matches_pin)
        .then(|| format!("This host is pinned to {pinned}; sessions are never placed on GPU {gpu}"))
}

/// What a probe run needs from the agent loop. Refreshed before every `registered` /
/// `inputs_observed` send, so a `Start` the orchestrator issues right after always sees
/// current settings and inventory.
pub struct ProbeContext {
    pub settings: RuntimeSettings,
    pub inventory: Vec<GpuCapacity>,
    pub warmup: Option<Arc<WarmupControl>>,
}

/// The seam a test replaces to avoid spawning a real child process, while the
/// production path (`RealExec`) is the actual `run_child`/`media::run` calls a session
/// launch would use. Kept at the exec boundary rather than higher up so the gate
/// discipline in `media::run` (hold across the whole child life) is exercised for real
/// whenever a probe reaches it.
trait ProbeExec: Send + Sync {
    fn run_child(&self, spec: ChildSpec, preempt: watch::Receiver<bool>) -> BoxFuture<ChildEnd>;
    fn run_media(
        &self,
        warmup: Option<Arc<WarmupControl>>,
        spec: ChildSpec,
        preempt: watch::Receiver<bool>,
    ) -> BoxFuture<Result<ChildEnd, GateRefusal>>;
}

struct RealExec;

impl ProbeExec for RealExec {
    fn run_child(&self, spec: ChildSpec, preempt: watch::Receiver<bool>) -> BoxFuture<ChildEnd> {
        Box::pin(run_child(spec, preempt))
    }

    fn run_media(
        &self,
        warmup: Option<Arc<WarmupControl>>,
        spec: ChildSpec,
        preempt: watch::Receiver<bool>,
    ) -> BoxFuture<Result<ChildEnd, GateRefusal>> {
        Box::pin(async move { media::run(warmup.as_deref(), spec, preempt).await })
    }
}

pub struct HostProbeRunner {
    context: Mutex<Option<ProbeContext>>,
    exec: Arc<dyn ProbeExec>,
}

impl Default for HostProbeRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl HostProbeRunner {
    pub fn new() -> Self {
        Self::with_exec(Arc::new(RealExec))
    }

    fn with_exec(exec: Arc<dyn ProbeExec>) -> Self {
        HostProbeRunner {
            context: Mutex::new(None),
            exec,
        }
    }

    pub fn set_context(&self, ctx: ProbeContext) {
        *self.context.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
    }

    fn snapshot(
        &self,
    ) -> Option<(
        RuntimeSettings,
        Vec<GpuCapacity>,
        Option<Arc<WarmupControl>>,
    )> {
        self.context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|c| (c.settings.clone(), c.inventory.clone(), c.warmup.clone()))
    }
}

/// Free functions, not methods: the returned future must be `'static` (it is spawned
/// on its own task), so each takes everything it needs by value rather than borrowing
/// `&HostProbeRunner` across the `.await`.
async fn run_input(exec: Arc<dyn ProbeExec>, preempt: watch::Receiver<bool>) -> RunEnd {
    let program = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            return RunEnd::Concluded {
                outcome: ProbeOutcome::Indeterminate {
                    reason: format!(
                        "the agent cannot find its own binary to run the input probe: {e}"
                    ),
                },
                reconciled: true,
            };
        }
    };
    run_input_at(exec, program, preempt).await
}

async fn run_input_at(
    exec: Arc<dyn ProbeExec>,
    program: PathBuf,
    preempt: watch::Receiver<bool>,
) -> RunEnd {
    let spec = ChildSpec {
        program,
        args: vec!["input-probe".into()],
        env: Vec::new(),
        deadline: INPUT_DEADLINE,
    };
    let end = exec.run_child(spec, preempt).await;
    RunEnd::Concluded {
        outcome: child_outcome(ProbeTarget::host(ProbeKind::Input), end),
        reconciled: true,
    }
}

async fn run_media(
    exec: Arc<dyn ProbeExec>,
    snapshot: Option<(
        RuntimeSettings,
        Vec<GpuCapacity>,
        Option<Arc<WarmupControl>>,
    )>,
    gpu: i32,
    codec: Option<ProbeCodec>,
    fallback: Option<EncoderFallback>,
    preempt: watch::Receiver<bool>,
) -> RunEnd {
    let Some((settings, inventory, warmup)) = snapshot else {
        return RunEnd::Concluded {
            outcome: ProbeOutcome::Indeterminate {
                reason: "The agent has no GPU inventory yet".into(),
            },
            reconciled: true,
        };
    };

    // The host pins one render node: the scheduler never places a session on any
    // other GPU, so a bind failure there would be a false alarm, not evidence.
    if let Some(summary) = pin_mismatch(&settings, &inventory, gpu) {
        return RunEnd::Concluded {
            outcome: ProbeOutcome::NotApplicable { summary },
            reconciled: true,
        };
    }

    let run = |spec| {
        let run = exec.run_media(warmup.clone(), spec, preempt.clone());
        async move {
            match run.await {
                Ok(end) => Some(end),
                Err(GateRefusal::Busy | GateRefusal::HostBusy { .. }) => None,
            }
        }
    };
    let deadline = media_deadline(codec);
    let outcome = match codec {
        None => media::probe_floor(&settings, &inventory, gpu, fallback, deadline, run).await,
        Some(codec) => {
            // On the encoder this GPU's floor passed on; a codec probe never falls back.
            let device = inventory.iter().find(|g| g.index == gpu);
            let settings =
                match fallback.filter(|f| device.is_some_and(|d| f.applies(&settings, d))) {
                    Some(f) => settings.with_encoder(f.encoder),
                    None => settings,
                };
            let target = ProbeTarget::codec(gpu, codec);
            match media::child_spec(&settings, &inventory, gpu, Some(codec), deadline) {
                Ok(spec) => run(spec).await.map(|end| child_outcome(target, end)),
                Err(e) => Some(media::unbindable(target, gpu, e)),
            }
        }
    };
    match outcome {
        None => RunEnd::Deferred,
        Some(outcome) => RunEnd::Concluded {
            outcome,
            reconciled: true,
        },
    }
}

/// The application-GPU probe's in-container command. `--vulkan` rides only on an NVIDIA
/// GPU: AMD and Intel hosts keep the EGL-only probe.
fn selftest_command(driver_volume: bool, is_nvidia: bool, device_path: &str) -> Vec<String> {
    let mut command = vec![
        "20s".to_string(),
        "/usr/local/bin/quasar-node-agent".to_string(),
        "egl-selftest".to_string(),
    ];
    if driver_volume {
        command.push(format!(
            "{}/lib64/libEGL_nvidia.so.0",
            crate::nvidia_volume::VOLUME_MOUNT
        ));
    }
    if is_nvidia {
        command.push("--vulkan".to_string());
    }
    command.extend(["--open-device", "--render-node", device_path].map(String::from));
    command
}

/// Everything blocking (`own_image`, `app_gpu_access_live`, `runtime::configured`) runs
/// inside `spawn_blocking`, never on the orchestrator loop.
async fn run_application_gpu(
    snapshot: Option<(
        RuntimeSettings,
        Vec<GpuCapacity>,
        Option<Arc<WarmupControl>>,
    )>,
    gpu: i32,
    preempt: watch::Receiver<bool>,
) -> RunEnd {
    let target = ProbeTarget::gpu(ProbeKind::ApplicationGpu, gpu);
    let Some((settings, inventory, _warmup)) = snapshot else {
        return RunEnd::Concluded {
            outcome: ProbeOutcome::Indeterminate {
                reason: "The agent has no GPU inventory yet".into(),
            },
            reconciled: true,
        };
    };
    let Some(gpu_cap) = inventory.iter().find(|g| g.index == gpu) else {
        return RunEnd::Concluded {
            outcome: ProbeOutcome::Indeterminate {
                reason: format!("GPU {gpu} is absent from the agent's latest capacity report"),
            },
            reconciled: true,
        };
    };
    if let Some(summary) = pin_mismatch(&settings, &inventory, gpu) {
        return RunEnd::Concluded {
            outcome: ProbeOutcome::NotApplicable { summary },
            reconciled: true,
        };
    }
    let Some(device_path) = gpu_cap.device_path.clone() else {
        return RunEnd::Concluded {
            outcome: ProbeOutcome::Indeterminate {
                reason: format!("GPU {gpu} has no reported device path"),
            },
            reconciled: true,
        };
    };

    let is_nvidia = gpu_cap.vendor == "nvidia";
    let watch_preempt = preempt.clone();
    let end = tokio::task::spawn_blocking(move || {
        let is_preempted = || *watch_preempt.borrow();
        let api = crate::runtime::configured().ok()?;
        let runtime = crate::session::container::ContainerRuntime::from_env();
        let access = runtime.app_gpu_access_live();
        let image = match runtime.own_image() {
            Ok(image) => image,
            Err(error) => {
                return Some(Ok(ContainerProbeEnd {
                    observed: Observed::RuntimeError(format!(
                        "identifying the agent's own image: {error}"
                    )),
                    reconciled: true,
                }));
            }
        };
        let command = selftest_command(access.carries_driver_volume(), is_nvidia, &device_path);
        let gpu_run = match access.probe_run(vec!["/usr/bin/timeout".to_string()], command) {
            Ok(run) => run,
            Err(refused) => return Some(Err(refused)),
        };
        let nonce = probe_nonce();
        Some(Ok(app_gpu::run(
            api,
            &image,
            gpu_run,
            &nonce,
            APPLICATION_GPU_DEADLINE,
            &is_preempted,
        )))
    })
    .await;

    match end {
        Ok(Some(Ok(end))) => RunEnd::Concluded {
            outcome: app_gpu::outcome(target, is_nvidia, &end),
            reconciled: end.reconciled,
        },
        // The launch this probe stands for is refused the same way (#464).
        Ok(Some(Err(refused))) => RunEnd::Concluded {
            outcome: ProbeOutcome::Fail {
                summary: format!("A streamed app cannot be given GPU {gpu}: {refused}"),
                remediation: super::outcome::remediation(ProbeKind::ApplicationGpu),
            },
            reconciled: true,
        },
        Ok(None) => RunEnd::Concluded {
            outcome: ProbeOutcome::Indeterminate {
                reason: "The agent's container runtime is not configured".into(),
            },
            reconciled: true,
        },
        Err(_) => RunEnd::Concluded {
            outcome: ProbeOutcome::Indeterminate {
                reason: "The host probe task ended unexpectedly".into(),
            },
            reconciled: false,
        },
    }
}

async fn run_audio(preempt: watch::Receiver<bool>) -> RunEnd {
    let watch_preempt = preempt.clone();
    let end = tokio::task::spawn_blocking(move || {
        let is_preempted = || *watch_preempt.borrow();
        let api = crate::runtime::configured().ok()?;
        let runtime = crate::session::container::ContainerRuntime::from_env();
        let image = match crate::session::audio::sidecar_image(&runtime) {
            Ok(image) => image,
            Err(error) => {
                return Some(ContainerProbeEnd {
                    observed: Observed::RuntimeError(format!(
                        "selecting the audio probe image: {error}"
                    )),
                    reconciled: true,
                });
            }
        };
        let runtime_dir = crate::session::default_runtime_dir();
        let nonce = probe_nonce();
        Some(audio::run(api, &image, &runtime_dir, &nonce, &is_preempted))
    })
    .await;

    match end {
        Ok(Some(end)) => RunEnd::Concluded {
            outcome: audio::outcome(&end),
            reconciled: end.reconciled,
        },
        Ok(None) => RunEnd::Concluded {
            outcome: ProbeOutcome::Indeterminate {
                reason: "The agent's container runtime is not configured".into(),
            },
            reconciled: true,
        },
        Err(_) => RunEnd::Concluded {
            outcome: ProbeOutcome::Indeterminate {
                reason: "The host probe task ended unexpectedly".into(),
            },
            reconciled: false,
        },
    }
}

impl ProbeRunner for HostProbeRunner {
    fn run(
        &self,
        target: ProbeTarget,
        fallback: Option<EncoderFallback>,
        preempt: watch::Receiver<bool>,
    ) -> BoxFuture<RunEnd> {
        match target.kind {
            ProbeKind::Input => {
                let exec = self.exec.clone();
                Box::pin(run_input(exec, preempt))
            }
            ProbeKind::Media => {
                let gpu = target
                    .gpu
                    .expect("a Media ProbeTarget always carries a GPU index");
                let exec = self.exec.clone();
                let snapshot = self.snapshot();
                Box::pin(run_media(
                    exec,
                    snapshot,
                    gpu,
                    target.codec,
                    fallback,
                    preempt,
                ))
            }
            ProbeKind::ApplicationGpu => {
                let gpu = target
                    .gpu
                    .expect("an ApplicationGpu ProbeTarget always carries a GPU index");
                let snapshot = self.snapshot();
                Box::pin(run_application_gpu(snapshot, gpu, preempt))
            }
            ProbeKind::Audio => Box::pin(run_audio(preempt)),
        }
    }

    fn reconcile(&self, kind: ProbeKind) -> BoxFuture<bool> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let Ok(api) = crate::runtime::configured() else {
                    return false;
                };
                match kind {
                    ProbeKind::ApplicationGpu => api.recover_diagnostics().wait().is_ok(),
                    ProbeKind::Audio => api.recover_audio_sidecars().wait().is_ok(),
                    ProbeKind::Input | ProbeKind::Media => true,
                }
            })
            .await
            .unwrap_or(false)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use crate::session::warmup::gate::HostActivity;

    const BOUND: Duration = Duration::from_secs(5);

    #[test]
    fn the_vulkan_step_is_asked_for_on_an_nvidia_gpu_only() {
        let node = "/dev/dri/renderD128";
        let has = |c: &[String], flag: &str| c.contains(&flag.to_string());
        let nvidia = selftest_command(false, true, node);
        assert!(has(&nvidia, "--vulkan"), "{nvidia:?}");
        let other = selftest_command(true, false, node);
        assert!(!has(&other, "--vulkan"), "{other:?}");
        assert_eq!(
            other[3],
            format!(
                "{}/lib64/libEGL_nvidia.so.0",
                crate::nvidia_volume::VOLUME_MOUNT
            )
        );
        assert_eq!(
            &other[other.len() - 3..],
            ["--open-device", "--render-node", node]
        );
    }

    fn gpu(index: i32, vendor: &str, render_node: Option<&str>) -> GpuCapacity {
        GpuCapacity {
            index,
            vendor: vendor.into(),
            model: "test".into(),
            vram_mb_total: 8192,
            encode_slots_total: 2,
            render_node: render_node.map(str::to_string),
            device_path: render_node.map(str::to_string),
            driver_identity: None,
            codecs: None,
            vulkan_encode_excluded: false,
        }
    }

    fn settings() -> RuntimeSettings {
        let mut s = RuntimeSettings::baseline_with(&|_| None);
        s.encoder = crate::session::EncoderChoice::Vulkan;
        s.render_node = String::new();
        s
    }

    fn never() -> watch::Receiver<bool> {
        watch::channel(false).1
    }

    #[derive(Default)]
    struct FakeExec {
        child_calls: Mutex<Vec<ChildSpec>>,
        media_calls: Mutex<Vec<ChildSpec>>,
        result: Mutex<Option<ChildEnd>>,
        /// Media children's ends in order; `result` answers once they are used up.
        media_ends: Mutex<Vec<ChildEnd>>,
    }

    impl FakeExec {
        fn media(ends: &[ChildEnd]) -> Self {
            FakeExec {
                media_ends: Mutex::new(ends.to_vec()),
                ..Default::default()
            }
        }

        fn returning(end: ChildEnd) -> Self {
            FakeExec {
                result: Mutex::new(Some(end)),
                ..Default::default()
            }
        }
    }

    impl ProbeExec for FakeExec {
        fn run_child(
            &self,
            spec: ChildSpec,
            _preempt: watch::Receiver<bool>,
        ) -> BoxFuture<ChildEnd> {
            self.child_calls.lock().unwrap().push(spec);
            let end = self.result.lock().unwrap().clone().unwrap();
            Box::pin(async move { end })
        }

        fn run_media(
            &self,
            _warmup: Option<Arc<WarmupControl>>,
            spec: ChildSpec,
            _preempt: watch::Receiver<bool>,
        ) -> BoxFuture<Result<ChildEnd, GateRefusal>> {
            self.media_calls.lock().unwrap().push(spec);
            let mut ends = self.media_ends.lock().unwrap();
            let end = if ends.is_empty() {
                self.result.lock().unwrap().clone().unwrap()
            } else {
                ends.remove(0)
            };
            Box::pin(async move { Ok(end) })
        }
    }

    fn runner_with(exec: FakeExec) -> (HostProbeRunner, Arc<FakeExec>) {
        let exec = Arc::new(exec);
        (HostProbeRunner::with_exec(exec.clone()), exec)
    }

    #[tokio::test]
    async fn input_target_runs_the_agents_own_binary_with_the_input_probe_subcommand() {
        let (runner, exec) = runner_with(FakeExec::returning(ChildEnd::Exited {
            code: 0,
            stdout: "ok".into(),
            remediation: None,
        }));
        let end = tokio::time::timeout(
            BOUND,
            runner.run(ProbeTarget::host(ProbeKind::Input), None, never()),
        )
        .await
        .unwrap();
        assert!(matches!(
            end,
            RunEnd::Concluded {
                outcome: ProbeOutcome::Pass { .. },
                reconciled: true
            }
        ));
        let calls = exec.child_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args, vec!["input-probe".to_string()]);
        assert_eq!(calls[0].deadline, INPUT_DEADLINE);
    }

    #[tokio::test]
    async fn media_on_a_gpu_the_host_is_not_pinned_to_is_not_applicable_and_runs_no_child() {
        let (runner, exec) = runner_with(FakeExec::returning(ChildEnd::Exited {
            code: 0,
            stdout: "ok".into(),
            remediation: None,
        }));
        let mut s = settings();
        s.render_node = "/dev/dri/renderD128".into();
        runner.set_context(ProbeContext {
            settings: s,
            inventory: vec![
                gpu(0, "amd", Some("/dev/dri/renderD128")),
                gpu(1, "amd", Some("/dev/dri/renderD129")),
            ],
            warmup: None,
        });
        let end = tokio::time::timeout(
            BOUND,
            runner.run(ProbeTarget::gpu(ProbeKind::Media, 1), None, never()),
        )
        .await
        .unwrap();
        match end {
            RunEnd::Concluded {
                outcome: ProbeOutcome::NotApplicable { summary },
                reconciled: true,
            } => {
                assert!(summary.contains("/dev/dri/renderD128"), "{summary}");
                assert!(summary.contains("GPU 1"), "{summary}");
            }
            other => panic!("{other:?}"),
        }
        assert!(exec.media_calls.lock().unwrap().is_empty());
        assert!(exec.child_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn media_for_a_gpu_missing_from_the_inventory_fails_and_runs_no_child() {
        let (runner, exec) = runner_with(FakeExec::returning(ChildEnd::Exited {
            code: 0,
            stdout: "ok".into(),
            remediation: None,
        }));
        runner.set_context(ProbeContext {
            settings: settings(),
            inventory: vec![gpu(0, "amd", Some("/dev/dri/renderD128"))],
            warmup: None,
        });
        let end = tokio::time::timeout(
            BOUND,
            runner.run(ProbeTarget::gpu(ProbeKind::Media, 7), None, never()),
        )
        .await
        .unwrap();
        match end {
            RunEnd::Concluded {
                outcome: ProbeOutcome::Fail { summary, .. },
                reconciled: true,
            } => assert!(summary.contains("GPU 7"), "{summary}"),
            other => panic!("{other:?}"),
        }
        assert!(exec.media_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn media_with_no_context_is_indeterminate() {
        let (runner, _exec) = runner_with(FakeExec::returning(ChildEnd::Exited {
            code: 0,
            stdout: "ok".into(),
            remediation: None,
        }));
        let end = tokio::time::timeout(
            BOUND,
            runner.run(ProbeTarget::gpu(ProbeKind::Media, 0), None, never()),
        )
        .await
        .unwrap();
        assert!(matches!(
            end,
            RunEnd::Concluded {
                outcome: ProbeOutcome::Indeterminate { .. },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_media_probe_deadline_is_the_real_gate_and_a_held_warmup_defers_it() {
        // No exec substitution: the gate check happens before any child spawn, so this
        // stays safe with the real `media::run` — RealExec.run_media never reaches
        // run_child while the gate refuses.
        let runner = HostProbeRunner::new();
        let control = Arc::new(WarmupControl::new());
        let activity = HostActivity::new();
        let held = control
            .try_acquire(&activity, Duration::ZERO, Instant::now())
            .unwrap();

        runner.set_context(ProbeContext {
            settings: settings(),
            inventory: vec![gpu(0, "amd", Some("/dev/dri/renderD128"))],
            warmup: Some(control.clone()),
        });
        let end = tokio::time::timeout(
            BOUND,
            runner.run(ProbeTarget::gpu(ProbeKind::Media, 0), None, never()),
        )
        .await
        .unwrap();
        assert_eq!(end, RunEnd::Deferred);
        drop(held);
    }

    #[tokio::test]
    async fn the_media_childs_env_carries_the_gpus_render_node() {
        let (runner, exec) = runner_with(FakeExec::returning(ChildEnd::Exited {
            code: 0,
            stdout: "ok".into(),
            remediation: None,
        }));
        let mut s = settings();
        s.render_node = String::new();
        runner.set_context(ProbeContext {
            settings: s,
            inventory: vec![
                gpu(0, "amd", Some("/dev/dri/renderD128")),
                gpu(1, "amd", Some("/dev/dri/renderD129")),
            ],
            warmup: None,
        });
        let end = tokio::time::timeout(
            BOUND,
            runner.run(ProbeTarget::gpu(ProbeKind::Media, 1), None, never()),
        )
        .await
        .unwrap();
        assert!(matches!(
            end,
            RunEnd::Concluded {
                outcome: ProbeOutcome::Pass { .. },
                ..
            }
        ));
        let calls = exec.media_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0]
            .env
            .iter()
            .any(|(k, v)| k == "QUASAR_RENDER_NODE" && v == "/dev/dri/renderD129"));
    }

    #[tokio::test]
    async fn a_codec_target_runs_the_media_child_for_its_codec_and_words_the_result_for_it() {
        let (runner, exec) = runner_with(FakeExec::returning(ChildEnd::Exited {
            code: 1,
            stdout: "vulkanav1enc: the encode pipeline could not reach READY".into(),
            remediation: None,
        }));
        runner.set_context(ProbeContext {
            settings: settings(),
            inventory: vec![gpu(0, "amd", Some("/dev/dri/renderD128"))],
            warmup: None,
        });
        let end = tokio::time::timeout(
            BOUND,
            runner.run(ProbeTarget::codec(0, ProbeCodec::Av1), None, never()),
        )
        .await
        .unwrap();
        match end {
            RunEnd::Concluded {
                outcome: ProbeOutcome::Fail { summary, .. },
                reconciled: true,
            } => assert!(summary.contains("GPU 0 does not encode av1"), "{summary}"),
            other => panic!("{other:?}"),
        }
        let calls = exec.media_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].args.windows(2).any(|w| w == ["--codec", "av1"]),
            "{:?}",
            calls[0].args
        );
        assert_eq!(calls[0].deadline, CODEC_DEADLINE);
    }

    const ABORT: ChildEnd = ChildEnd::Signaled(libc::SIGABRT);

    fn passed() -> ChildEnd {
        ChildEnd::Exited {
            code: 0,
            stdout: "encoded 30 frames".into(),
            remediation: None,
        }
    }

    /// The media probe of GPU 0 on an AMD host whose auto-selected encoder is Vulkan: its
    /// outcome and the encoder of each child it ran. AMD because binding NVENC asks
    /// `nvidia-smi` for the CUDA ordinal.
    async fn probe_amd(
        ends: &[ChildEnd],
        target: ProbeTarget,
        known: Option<EncoderFallback>,
        change: impl FnOnce(&mut RuntimeSettings),
    ) -> (ProbeOutcome, Vec<String>) {
        let (runner, exec) = runner_with(FakeExec::media(ends));
        let mut settings = settings();
        change(&mut settings);
        runner.set_context(ProbeContext {
            settings,
            inventory: vec![gpu(0, "amd", Some("/dev/dri/renderD128"))],
            warmup: None,
        });
        let end = tokio::time::timeout(BOUND, runner.run(target, known, never()))
            .await
            .unwrap();
        let RunEnd::Concluded { outcome, .. } = end else {
            panic!("{end:?}")
        };
        let encoders = exec
            .media_calls
            .lock()
            .unwrap()
            .iter()
            .map(|spec| {
                let (_, encoder) = spec
                    .env
                    .iter()
                    .find(|(k, _)| k == "QUASAR_ENCODER")
                    .unwrap();
                encoder.clone()
            })
            .collect();
        (outcome, encoders)
    }

    const MEDIA_GPU0: ProbeTarget = ProbeTarget {
        kind: ProbeKind::Media,
        gpu: Some(0),
        codec: None,
    };

    const TO_VA: EncoderFallback = EncoderFallback {
        crashed: crate::session::EncoderChoice::Vulkan,
        signal: "SIGABRT",
        encoder: crate::session::EncoderChoice::Va,
    };

    #[tokio::test]
    async fn a_crash_of_the_default_encoder_passes_on_the_vendors_other_one() {
        let (outcome, ran) = probe_amd(&[ABORT, passed()], MEDIA_GPU0, None, |_| {}).await;
        assert!(
            matches!(outcome, ProbeOutcome::PassOnFallback { fallback, .. } if fallback == TO_VA),
            "{outcome:?}"
        );
        assert_eq!(ran, ["vulkan", "va"]);
    }

    #[tokio::test]
    async fn a_crash_of_a_chosen_encoder_blocks_and_tries_no_other() {
        let (outcome, ran) = probe_amd(&[ABORT, passed()], MEDIA_GPU0, None, |s| {
            s.apply_json(&serde_json::json!({ "encoder": "vulkan" }));
        })
        .await;
        assert!(
            matches!(&outcome, ProbeOutcome::Fail { summary, .. } if summary.contains("SIGABRT")),
            "{outcome:?}"
        );
        assert_eq!(ran, ["vulkan"]);
    }

    /// A plain failure, a timeout and a kill from outside say nothing the other encoder
    /// could answer: each ends as it did before #1784.
    #[tokio::test]
    async fn only_a_crash_tries_the_other_encoder() {
        let failed = ChildEnd::Exited {
            code: 1,
            stdout: "vulkanh264enc: device lost".into(),
            remediation: None,
        };
        for end in [
            failed,
            ChildEnd::Deadline(MEDIA_DEADLINE),
            ChildEnd::Signaled(libc::SIGKILL),
        ] {
            let (outcome, ran) =
                probe_amd(&[end.clone(), passed()], MEDIA_GPU0, None, |_| {}).await;
            assert_eq!(outcome, child_outcome(MEDIA_GPU0, end));
            assert_eq!(ran, ["vulkan"]);
        }
    }

    #[tokio::test]
    async fn when_both_encoders_crash_the_failure_names_both() {
        let ends = [ABORT, ChildEnd::Signaled(libc::SIGSEGV)];
        let (outcome, ran) = probe_amd(&ends, MEDIA_GPU0, None, |_| {}).await;
        let ProbeOutcome::Fail { summary, .. } = &outcome else {
            panic!("{outcome:?}")
        };
        for part in ["vulkan", "SIGABRT", "va encoder", "SIGSEGV"] {
            assert!(summary.contains(part), "{part}: {summary}");
        }
        assert_eq!(ran, ["vulkan", "va"]);
    }

    /// The crash was seen, so the GPU is not left on an earlier or unknown verdict because
    /// the second child told nothing.
    #[tokio::test]
    async fn a_crash_is_a_failure_when_the_other_encoders_probe_does_not_conclude() {
        for second in [ChildEnd::Deadline(MEDIA_DEADLINE), ChildEnd::Preempted] {
            let ends = [ABORT, second];
            let (outcome, ran) = probe_amd(&ends, MEDIA_GPU0, None, |_| {}).await;
            let ProbeOutcome::Fail { summary, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            for part in ["vulkan", "SIGABRT", "va encoder did not conclude"] {
                assert!(summary.contains(part), "{part}: {summary}");
            }
            assert_eq!(ran, ["vulkan", "va"]);
        }
        // With no crash in this run it stays inconclusive.
        let ends = [ChildEnd::Preempted];
        let (outcome, _) = probe_amd(&ends, MEDIA_GPU0, Some(TO_VA), |_| {}).await;
        assert!(matches!(outcome, ProbeOutcome::Indeterminate { .. }));
    }

    /// The scheduler hands back a fallback only while the inputs stand, so a re-run after a
    /// failed launch does not go back to the encoder that crashed.
    #[tokio::test]
    async fn a_known_fallback_is_probed_directly_unless_an_operator_chose_since() {
        let (outcome, ran) = probe_amd(&[passed()], MEDIA_GPU0, Some(TO_VA), |_| {}).await;
        assert!(matches!(outcome, ProbeOutcome::PassOnFallback { .. }));
        assert_eq!(ran, ["va"]);

        let (outcome, ran) = probe_amd(&[ABORT], MEDIA_GPU0, Some(TO_VA), |_| {}).await;
        assert!(
            matches!(&outcome, ProbeOutcome::Fail { summary, .. } if summary.contains("vulkan"))
        );
        assert_eq!(
            ran,
            ["va"],
            "a crash of the fallback does not go round again"
        );

        let (outcome, ran) = probe_amd(&[passed()], MEDIA_GPU0, Some(TO_VA), |s| {
            s.encoder_auto = false;
        })
        .await;
        assert!(matches!(outcome, ProbeOutcome::Pass { .. }));
        assert_eq!(ran, ["vulkan"]);
    }

    #[tokio::test]
    async fn a_codec_probe_runs_on_the_gpus_fallback_and_never_falls_back_itself() {
        let av1 = ProbeTarget::codec(0, ProbeCodec::Av1);
        let (_, ran) = probe_amd(&[passed()], av1, Some(TO_VA), |_| {}).await;
        assert_eq!(ran, ["va"]);
        let (outcome, ran) = probe_amd(&[ABORT, passed()], av1, None, |_| {}).await;
        assert_eq!(outcome, child_outcome(av1, ABORT));
        assert_eq!(ran, ["vulkan"]);
    }

    #[test]
    fn a_codec_probe_is_killed_sooner_than_the_media_probe() {
        assert_eq!(media_deadline(None), MEDIA_DEADLINE);
        assert_eq!(media_deadline(Some(ProbeCodec::H265)), CODEC_DEADLINE);
        assert!(CODEC_DEADLINE < MEDIA_DEADLINE);
    }

    #[tokio::test]
    async fn application_gpu_with_no_context_is_indeterminate_and_never_panics() {
        let (runner, _exec) = runner_with(FakeExec::returning(ChildEnd::Exited {
            code: 0,
            stdout: "ok".into(),
            remediation: None,
        }));
        let end = tokio::time::timeout(
            BOUND,
            runner.run(
                ProbeTarget::gpu(ProbeKind::ApplicationGpu, 0),
                None,
                never(),
            ),
        )
        .await
        .unwrap();
        assert!(matches!(
            end,
            RunEnd::Concluded {
                outcome: ProbeOutcome::Indeterminate { .. },
                reconciled: true,
            }
        ));
    }

    /// This process has no reachable container runtime, so the probe cannot get past
    /// its own recovery step — never a panic, always an indeterminate verdict.
    #[tokio::test]
    async fn audio_target_never_panics_with_no_reachable_runtime() {
        let (runner, _exec) = runner_with(FakeExec::returning(ChildEnd::Exited {
            code: 0,
            stdout: "ok".into(),
            remediation: None,
        }));
        let end = tokio::time::timeout(
            BOUND,
            runner.run(ProbeTarget::host(ProbeKind::Audio), None, never()),
        )
        .await
        .unwrap();
        assert!(matches!(
            end,
            RunEnd::Concluded {
                outcome: ProbeOutcome::Indeterminate { .. },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn reconcile_never_panics_for_every_kind() {
        let runner = HostProbeRunner::new();
        // Child-process kinds have nothing to reconcile and always report done; the
        // container kinds depend on a reachable runtime, which this process has none
        // of — the assertion here is "never panics", not a specific verdict.
        assert!(runner.reconcile(ProbeKind::Input).await);
        assert!(runner.reconcile(ProbeKind::Media).await);
        for kind in [ProbeKind::Audio, ProbeKind::ApplicationGpu] {
            let _ = runner.reconcile(kind).await;
        }
    }
}
