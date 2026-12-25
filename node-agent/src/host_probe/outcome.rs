//! From a probe's end to the readiness check the operator reads.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use super::decision::EvidenceStamp;
use super::{ProbeCodec, ProbeKind, ProbeTarget};
use crate::readiness::report::ReadinessReport;
use crate::session::settings::{encoder_str, EncoderFallback};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    Pass {
        summary: String,
    },
    /// The media probe passed, on the vendor's other encoder: the auto-selected one crashed
    /// (#1784). A pass everywhere, plus a warning.
    PassOnFallback {
        summary: String,
        fallback: EncoderFallback,
    },
    Fail {
        summary: String,
        remediation: String,
    },
    /// A codec probe whose encoder could not open on the device (#311): the GPU has no
    /// encoder for that codec. Definitive like `Fail` (the codec leaves the GPU codec
    /// set) but a hardware fact, so the wire status is `unsupported` and there is no
    /// remediation (protocol/agent-api.md `readiness`).
    Unsupported {
        summary: String,
    },
    /// The path is never used on this host, so there is nothing to prove.
    NotApplicable {
        summary: String,
    },
    /// Could not be concluded. Never a failure, never a skip.
    Indeterminate {
        reason: String,
    },
}

/// How a child-process probe ended. `stdout` is the child's one-line result;
/// `remediation` is a child-supplied override of the per-kind default, from a
/// `quasar-probe-remediation:` line — see `host_probe::child::drain_stdout`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEnd {
    Exited {
        code: i32,
        stdout: String,
        remediation: Option<String>,
    },
    Signaled(i32),
    Deadline(Duration),
    Preempted,
    SpawnFailed(String),
}

/// The wire status of an indeterminate result (amendment 11, #261): neither a failure
/// nor a `skip` — a probe that could not be concluded.
pub fn indeterminate_status() -> &'static str {
    crate::readiness::UNKNOWN
}

/// Signals a process raises against itself by crashing. Anything else (SIGKILL from the
/// OOM killer, SIGTERM from an operator) says nothing about the path under test.
pub(crate) fn fault_signal(signal: i32) -> Option<&'static str> {
    match signal {
        libc::SIGSEGV => Some("SIGSEGV"),
        libc::SIGABRT => Some("SIGABRT"),
        libc::SIGBUS => Some("SIGBUS"),
        libc::SIGILL => Some("SIGILL"),
        libc::SIGFPE => Some("SIGFPE"),
        libc::SIGSYS => Some("SIGSYS"),
        libc::SIGTRAP => Some("SIGTRAP"),
        _ => None,
    }
}

/// (what passed, what failed, what was being exercised) for operator sentences.
pub(super) fn wording(target: ProbeTarget) -> (String, String, String) {
    let gpu = target
        .gpu
        .map_or("The GPU".to_string(), |i| format!("GPU {i}"));
    if let Some(codec) = target.codec {
        let codec = codec.as_str();
        return (
            format!("{gpu} encoded {codec}"),
            format!("{gpu} does not encode {codec}; sessions will not use {codec} on this GPU"),
            format!("{codec} encoding on {gpu}"),
        );
    }
    match target.kind {
        ProbeKind::Media => (
            format!("{gpu} composited and encoded frames"),
            format!("{gpu} could not composite and encode"),
            format!("compositing and encoding on {gpu}"),
        ),
        ProbeKind::ApplicationGpu => (
            format!("An application container opened {gpu}"),
            format!("An application container could not open {gpu}"),
            format!("application access to {gpu}"),
        ),
        ProbeKind::Input => (
            "Virtual input devices were created".into(),
            "Virtual input devices could not be created".into(),
            "virtual input".into(),
        ),
        ProbeKind::Audio => (
            "The audio sidecar started".into(),
            "The audio sidecar did not start".into(),
            "the audio sidecar".into(),
        ),
    }
}

/// The fix an operator reads for a failing probe of `kind`. Also used by the runner to
/// word a `Fail` it builds without going through [`child_outcome`] (a GPU that cannot be
/// bound for encoding never spawns a child).
pub fn remediation(kind: ProbeKind) -> String {
    match kind {
        ProbeKind::Media => "Check the render node is passed to the agent container, the \
            driver/driver volume, and the agent log for `token=\"host-probe-` lines."
            .into(),
        ProbeKind::Input => {
            "On a rootless engine, install Quasar's device rules (docs: Install, Device \
            rules): they give the Quasar user Quasar's own input devices. \
            On a rootful engine, check /dev/uinput and /dev/input are passed to the agent and \
            device_cgroup_rules allows `c 13:* rw`."
                .into()
        }
        ProbeKind::Audio => "Check the runtime lets the agent image start the audio sidecar as \
            a sibling container: the runtime_endpoint check, and the agent logs."
            .into(),
        ProbeKind::ApplicationGpu => "Check /dev/dri permissions/groups (the \
            dri_node_app_access check) and, on NVIDIA, the driver volume \
            (driver_volume_version check)."
            .into(),
    }
}

/// The fix for the application-GPU probe's Vulkan fail (#449): the container was not given
/// `/dev/nvidia-modeset`.
pub fn vulkan_remediation() -> String {
    "Containers on this host were not given /dev/nvidia-modeset and could not start NVIDIA \
     Vulkan; app launches will fail the same way. On the host run `sudo nvidia-modprobe -m`; \
     when the host uses a CDI spec, regenerate it (`sudo nvidia-ctk cdi generate \
     --output=/etc/cdi/nvidia.yaml`, or your driver plugin's own generator). Then restart the \
     agent container to re-run this check. Repeat after any boot that creates the spec before \
     the node exists (docs: Install, NVIDIA)."
        .into()
}

/// [`remediation`] for the target's kind, except a codec probe. A codec probe's fail is
/// a fault past the encoder opening (a missing encoder is `Unsupported`), so it points at
/// the driver.
pub fn remediation_for(target: ProbeTarget) -> String {
    match target.codec {
        Some(codec) => {
            let codec = codec.as_str();
            format!(
                "Sessions on this GPU use another codec until {codec} passes. Check the \
                 driver and the agent log for `token=\"host-probe-` lines."
            )
        }
        None => remediation(target.kind),
    }
}

/// The retained verdict of the codec probe for (`gpu`, `codec`): `Some(true)` pass,
/// `Some(false)` fail or unsupported, `None` when no definitive run is held (absent,
/// indeterminate, skip).
/// An indeterminate run never replaces a held verdict ([`record`]), so this is the last
/// definitive one.
pub fn codec_probe_verdict(report: &ReadinessReport, gpu: i32, codec: ProbeCodec) -> Option<bool> {
    let check = report.retained(&ProbeTarget::codec(gpu, codec).check_id())?;
    match check.status.as_str() {
        crate::readiness::PASS => Some(true),
        crate::readiness::FAIL | crate::readiness::UNSUPPORTED => Some(false),
        _ => None,
    }
}

/// Which stack each held codec-probe pass was proven under (#301) and which GPUs run on a
/// fallback encoder (#1784), kept beside the report and fed by the same updates. Agent-side
/// only.
#[derive(Debug, Default)]
pub struct CodecEvidence {
    passes: BTreeMap<ProbeTarget, EvidenceStamp>,
    fallbacks: BTreeMap<i32, EncoderFallback>,
}

impl CodecEvidence {
    /// Mirrors [`record`]: a pass takes the run's stamp, a fail, unsupported or skip drops
    /// it, and an indeterminate run leaves the held verdict — and its stamp — standing.
    pub fn note(
        &mut self,
        target: ProbeTarget,
        outcome: &ProbeOutcome,
        stamp: Option<EvidenceStamp>,
    ) {
        if target.codec.is_none() {
            if let (ProbeKind::Media, Some(gpu)) = (target.kind, target.gpu) {
                let encoder = |ledger: &Self| ledger.fallback(gpu).map(|f| f.encoder);
                let before = encoder(self);
                match outcome {
                    ProbeOutcome::Indeterminate { .. } => {}
                    ProbeOutcome::PassOnFallback { fallback, .. } => {
                        self.fallbacks.insert(gpu, *fallback);
                    }
                    _ => {
                        self.fallbacks.remove(&gpu);
                    }
                }
                // A codec proven on one encoder says nothing about the other.
                if encoder(self) != before {
                    self.passes.retain(|t, _| t.gpu != Some(gpu));
                }
            }
            return;
        }
        match (outcome, stamp) {
            (ProbeOutcome::Indeterminate { .. }, _) => {}
            (ProbeOutcome::Pass { .. }, Some(stamp)) => {
                self.passes.insert(target, stamp);
            }
            _ => {
                self.passes.remove(&target);
            }
        }
    }

    /// Keeps a GPU's fallback: a session launched before the re-probe concludes must not
    /// go back to the encoder that crashed.
    pub fn forget(&mut self, target: ProbeTarget) {
        self.passes.remove(&target);
    }

    /// The device at `gpu` left or was replaced: nothing held describes what is there now.
    pub fn forget_gpu(&mut self, gpu: i32) {
        self.fallbacks.remove(&gpu);
        self.passes.retain(|t, _| t.gpu != Some(gpu));
    }

    /// What the last concluded media probe on `gpu` found. The caller checks it still
    /// [`EncoderFallback::applies`].
    pub fn fallback(&self, gpu: i32) -> Option<EncoderFallback> {
        self.fallbacks.get(&gpu).copied()
    }

    /// The held codec-probe verdict for (`gpu`, `codec`) is a pass proven under
    /// `current`, the stamp the current stack gives that GPU index.
    pub fn proven(
        &self,
        report: &ReadinessReport,
        gpu: i32,
        codec: ProbeCodec,
        current: Option<&EvidenceStamp>,
    ) -> bool {
        codec_probe_verdict(report, gpu, codec) == Some(true)
            && current.is_some()
            && self.passes.get(&ProbeTarget::codec(gpu, codec)) == current
    }
}

/// The media probe's outcome on a fallback encoder. A failure names both encoders.
pub(super) fn on_fallback(outcome: ProbeOutcome, fallback: EncoderFallback) -> ProbeOutcome {
    match outcome {
        ProbeOutcome::Pass { summary } => ProbeOutcome::PassOnFallback { summary, fallback },
        ProbeOutcome::Fail {
            summary,
            remediation,
        } => ProbeOutcome::Fail {
            summary: format!(
                "{summary}. That was the {} encoder, tried because the default {} encoder \
                 crashed with {}",
                encoder_str(fallback.encoder),
                encoder_str(fallback.crashed),
                fallback.signal
            ),
            remediation,
        },
        other => other,
    }
}

pub const FALLBACK_CHECK_PREFIX: &str = "encoder_fallback_gpu";

fn fallback_check(gpu: i32, fallback: EncoderFallback) -> crate::messages::ReadinessCheck {
    let crashed = encoder_str(fallback.crashed);
    let encoder = encoder_str(fallback.encoder);
    crate::messages::ReadinessCheck {
        id: format!("{FALLBACK_CHECK_PREFIX}{gpu}"),
        status: crate::readiness::WARN.into(),
        summary: format!(
            "The default {crashed} encoder crashed with {} in its probe on GPU {gpu}; \
             sessions on this GPU encode with {encoder}",
            fallback.signal
        ),
        remediation: format!(
            "Sessions work. Set this host's encoder to {encoder} (recommended): the agent forgets \
             the fallback when it restarts, and until its first probe ends a session can start on \
             {crashed} and crash it."
        ),
        observed_at: None,
        source: Some("host_probe".into()),
        blocks: None,
    }
}

pub fn child_outcome(target: ProbeTarget, end: ChildEnd) -> ProbeOutcome {
    let (passed, failed, exercising) = wording(target);
    match end {
        ChildEnd::Exited {
            code: 0, stdout, ..
        } => ProbeOutcome::Pass {
            summary: format!("{passed}: {stdout}"),
        },
        ChildEnd::Exited {
            code: 1,
            stdout,
            remediation: child_remediation,
        } => ProbeOutcome::Fail {
            summary: format!("{failed}: {stdout}"),
            remediation: child_remediation.unwrap_or_else(|| remediation_for(target)),
        },
        // 4 is a codec probe whose encoder could not open (#311). Only a codec probe
        // answers it; from the H.264 media probe it would be a fault, so it reads as one.
        ChildEnd::Exited {
            code: crate::session::probe_media::UNSUPPORTED_EXIT,
            stdout,
            ..
        } => match target.codec {
            Some(_) => ProbeOutcome::Unsupported {
                summary: format!("{failed}: {stdout}"),
            },
            None => ProbeOutcome::Fail {
                summary: format!("{failed}: {stdout}"),
                remediation: remediation_for(target),
            },
        },
        // The child's contract is 0 pass, 1 fail, 4 unsupported. Anything else (2 is bad
        // argv) is not a statement about the host.
        ChildEnd::Exited {
            code, stdout, ..
        } => ProbeOutcome::Indeterminate {
            reason: format!("The host probe of {exercising} exited {code}: {stdout}"),
        },
        ChildEnd::Signaled(signal) => match fault_signal(signal) {
            Some(name) => ProbeOutcome::Fail {
                summary: format!("The host probe of {exercising} crashed with {name}"),
                remediation: remediation_for(target),
            },
            None => ProbeOutcome::Indeterminate {
                reason: format!(
                    "The host probe of {exercising} was killed from outside (signal {signal})"
                ),
            },
        },
        ChildEnd::Deadline(deadline) => ProbeOutcome::Indeterminate {
            reason: format!(
                "The host probe of {exercising} did not finish within {} s",
                deadline.as_secs()
            ),
        },
        ChildEnd::Preempted => ProbeOutcome::Indeterminate {
            reason: format!(
                "A session launch took priority over the host probe of {exercising}; it will run again"
            ),
        },
        ChildEnd::SpawnFailed(err) => ProbeOutcome::Indeterminate {
            reason: format!("The host probe of {exercising} could not start: {err}"),
        },
    }
}

/// Indeterminate never replaces a held pass, fail, unsupported or skip.
pub fn record(
    report: &mut ReadinessReport,
    target: ProbeTarget,
    outcome: ProbeOutcome,
    observed_at: SystemTime,
) {
    let id = target.check_id();
    // `blocks` rides on the check whatever the outcome: it says what a fail would block.
    let blocks = target.blocks();
    if let (ProbeKind::Media, Some(gpu), None) = (target.kind, target.gpu, target.codec) {
        match &outcome {
            ProbeOutcome::PassOnFallback { fallback, .. } => {
                report.retain(fallback_check(gpu, *fallback), observed_at)
            }
            ProbeOutcome::Indeterminate { .. } => {}
            _ => report.forget(&format!("{FALLBACK_CHECK_PREFIX}{gpu}")),
        }
    }
    match outcome {
        ProbeOutcome::Pass { summary } | ProbeOutcome::PassOnFallback { summary, .. } => report
            .retain(
                crate::messages::ReadinessCheck {
                    id,
                    status: crate::readiness::PASS.into(),
                    summary,
                    remediation: String::new(),
                    observed_at: None,
                    source: Some("host_probe".into()),
                    blocks,
                },
                observed_at,
            ),
        ProbeOutcome::Fail {
            summary,
            remediation,
        } => report.retain(
            crate::messages::ReadinessCheck {
                id,
                status: crate::readiness::FAIL.into(),
                summary,
                remediation,
                observed_at: None,
                source: Some("host_probe".into()),
                blocks,
            },
            observed_at,
        ),
        ProbeOutcome::Unsupported { summary } => report.retain(
            crate::messages::ReadinessCheck {
                id,
                status: crate::readiness::UNSUPPORTED.into(),
                summary,
                remediation: String::new(),
                observed_at: None,
                source: Some("host_probe".into()),
                blocks,
            },
            observed_at,
        ),
        ProbeOutcome::NotApplicable { summary } => report.retain(
            crate::messages::ReadinessCheck {
                id,
                status: crate::readiness::SKIP.into(),
                summary,
                remediation: String::new(),
                observed_at: None,
                source: Some("host_probe".into()),
                blocks,
            },
            observed_at,
        ),
        ProbeOutcome::Indeterminate { reason } => {
            let stands = matches!(
                report.retained(&id).map(|c| c.status.as_str()),
                Some(status) if status == crate::readiness::PASS
                    || status == crate::readiness::FAIL
                    || status == crate::readiness::UNSUPPORTED
                    || status == crate::readiness::SKIP
            );
            if stands {
                return;
            }
            report.retain(
                crate::messages::ReadinessCheck {
                    id,
                    status: indeterminate_status().into(),
                    summary: reason,
                    remediation: "The agent will run the host probe again on the next input \
                        change, launch failure, or agent restart."
                        .into(),
                    observed_at: None,
                    source: Some("host_probe".into()),
                    blocks,
                },
                observed_at,
            );
        }
    }
}

/// Kind-level skip for a host with no GPU: there is no index to scope a block to.
pub fn record_not_applicable(report: &mut ReadinessReport, kind: ProbeKind, at: SystemTime) {
    report.retain(
        crate::messages::ReadinessCheck {
            id: kind.check_id().to_string(),
            status: crate::readiness::SKIP.into(),
            summary: "This host has no GPU.".into(),
            remediation: String::new(),
            observed_at: None,
            source: Some("host_probe".into()),
            blocks: None,
        },
        at,
    );
}

pub fn forget(report: &mut ReadinessReport, target: ProbeTarget) {
    report.forget(&target.check_id());
}

#[cfg(test)]
mod tests {
    use super::*;

    const KINDS: [ProbeKind; 4] = [
        ProbeKind::Media,
        ProbeKind::Input,
        ProbeKind::Audio,
        ProbeKind::ApplicationGpu,
    ];

    fn exited(code: i32, remediation: Option<&str>) -> ChildEnd {
        ChildEnd::Exited {
            code,
            stdout: "x".into(),
            remediation: remediation.map(str::to_string),
        }
    }

    // ── `remediation(kind)` strings, pinned verbatim so they cannot drift ────────────

    #[test]
    fn remediation_text_is_verbatim_per_kind() {
        assert_eq!(
            remediation(ProbeKind::Media),
            "Check the render node is passed to the agent container, the driver/driver \
             volume, and the agent log for `token=\"host-probe-` lines."
        );
        assert_eq!(
            remediation(ProbeKind::Input),
            "On a rootless engine, install Quasar's device rules (docs: Install, Device \
             rules): they give the Quasar user Quasar's own input devices. On a rootful engine, check /dev/uinput \
             and /dev/input are passed to the agent and device_cgroup_rules allows `c 13:* rw`."
        );
        assert_eq!(
            remediation(ProbeKind::Audio),
            "Check the runtime lets the agent image start the audio sidecar as a sibling \
             container: the runtime_endpoint check, and the agent logs."
        );
        assert_eq!(
            remediation(ProbeKind::ApplicationGpu),
            "Check /dev/dri permissions/groups (the dri_node_app_access check) and, on \
             NVIDIA, the driver volume (driver_volume_version check)."
        );
    }

    #[test]
    fn a_fail_with_a_child_supplied_remediation_uses_it_over_the_per_kind_default() {
        for kind in KINDS {
            let outcome =
                child_outcome(ProbeTarget::host(kind), exited(1, Some("do this instead")));
            match outcome {
                ProbeOutcome::Fail { remediation, .. } => {
                    assert_eq!(remediation, "do this instead")
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_fail_with_no_child_remediation_falls_back_to_the_per_kind_default_for_every_kind() {
        for kind in KINDS {
            let outcome = child_outcome(ProbeTarget::host(kind), exited(1, None));
            match outcome {
                ProbeOutcome::Fail {
                    remediation: got, ..
                } => assert_eq!(got, remediation(kind)),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_pass_ignores_a_supplied_remediation() {
        let outcome = child_outcome(
            ProbeTarget::host(ProbeKind::Media),
            exited(0, Some("ignored")),
        );
        assert!(matches!(outcome, ProbeOutcome::Pass { .. }));
    }

    #[test]
    fn an_indeterminate_exit_ignores_a_supplied_remediation() {
        let outcome = child_outcome(
            ProbeTarget::host(ProbeKind::Media),
            exited(2, Some("ignored")),
        );
        assert!(matches!(outcome, ProbeOutcome::Indeterminate { .. }));
    }

    #[test]
    fn a_signal_uses_the_per_kind_default_a_crash_is_not_the_child_speaking() {
        let outcome = child_outcome(
            ProbeTarget::host(ProbeKind::Media),
            ChildEnd::Signaled(libc::SIGSEGV),
        );
        match outcome {
            ProbeOutcome::Fail {
                remediation: got, ..
            } => {
                assert_eq!(got, remediation(ProbeKind::Media))
            }
            other => panic!("{other:?}"),
        }
    }

    /// #311: exit 4 is `Unsupported` for a codec probe, carrying the evidence; from the
    /// H.264 media probe it is a `Fail`.
    #[test]
    fn exit_four_is_unsupported_for_a_codec_probe_and_a_fail_for_the_media_probe() {
        let av1 = ProbeTarget::codec(1, ProbeCodec::Av1);
        assert_eq!(
            child_outcome(av1, exited(4, Some("ignored"))),
            ProbeOutcome::Unsupported {
                summary: "GPU 1 does not encode av1; sessions will not use av1 on this GPU: x"
                    .into()
            }
        );
        let media = ProbeTarget::gpu(ProbeKind::Media, 1);
        assert!(matches!(
            child_outcome(media, exited(4, None)),
            ProbeOutcome::Fail { .. }
        ));
    }

    /// #311: `unsupported` is definitive. It is retained, an indeterminate rerun does not
    /// replace it, the codec verdict is `Some(false)` and the evidence stamp is dropped.
    #[test]
    fn unsupported_is_retained_like_a_fail_and_drops_the_evidence_stamp() {
        use crate::host_probe::decision::ProbeInputs;
        let stamp = ProbeInputs {
            agent_image: "sha256:a".into(),
            driver: "610".into(),
            gpus: [(0, "pci-0".to_string())].into(),
            settings: "encoder=vulkan".into(),
            codecs: Default::default(),
        }
        .evidence_stamp(0);
        let target = ProbeTarget::codec(0, ProbeCodec::Av1);
        let mut report = ReadinessReport::default();
        let mut evidence = CodecEvidence::default();
        let at = SystemTime::UNIX_EPOCH;
        let pass = ProbeOutcome::Pass {
            summary: "ok".into(),
        };
        evidence.note(target, &pass, stamp.clone());
        record(&mut report, target, pass, at);
        assert!(evidence.proven(&report, 0, ProbeCodec::Av1, stamp.as_ref()));

        let unsupported = child_outcome(target, exited(4, None));
        evidence.note(target, &unsupported, stamp.clone());
        record(&mut report, target, unsupported, at);
        let check = report.retained("media_probe_gpu0_av1").unwrap();
        assert_eq!(check.status, crate::readiness::UNSUPPORTED);
        assert_eq!(check.blocks, None);
        assert_eq!(
            check.remediation, "",
            "nothing to fix: the contract wants it empty"
        );
        assert_eq!(
            codec_probe_verdict(&report, 0, ProbeCodec::Av1),
            Some(false)
        );
        assert!(!evidence.proven(&report, 0, ProbeCodec::Av1, stamp.as_ref()));

        let indeterminate = ProbeOutcome::Indeterminate {
            reason: "pre-empted".into(),
        };
        evidence.note(target, &indeterminate, stamp.clone());
        record(&mut report, target, indeterminate, at);
        let check = report.retained("media_probe_gpu0_av1").unwrap();
        assert_eq!(check.status, crate::readiness::UNSUPPORTED);
        assert_eq!(
            codec_probe_verdict(&report, 0, ProbeCodec::Av1),
            Some(false)
        );
    }

    /// #1784: the GPU stays a pass for every reader of the media check, and the warning
    /// stands beside it until a probe concludes without a fallback.
    #[test]
    fn a_pass_on_the_fallback_is_a_pass_and_a_warning_that_blocks_nothing() {
        let target = ProbeTarget::gpu(ProbeKind::Media, 1);
        let mut report = ReadinessReport::default();
        let mut evidence = CodecEvidence::default();
        let mut conclude = |outcome: ProbeOutcome| {
            evidence.note(target, &outcome, None);
            record(&mut report, target, outcome, SystemTime::UNIX_EPOCH);
            (
                report.retained("media_probe_gpu1").unwrap().status.clone(),
                report.retained("encoder_fallback_gpu1").cloned(),
                evidence.fallback(1),
            )
        };
        let fallback = EncoderFallback {
            crashed: crate::session::EncoderChoice::Vulkan,
            signal: "SIGABRT",
            encoder: crate::session::EncoderChoice::Nvenc,
        };
        let (media, warning, held) = conclude(ProbeOutcome::PassOnFallback {
            summary: "ok".into(),
            fallback,
        });
        assert_eq!(media, crate::readiness::PASS);
        let warning = warning.expect("the warning");
        assert_eq!(warning.status, crate::readiness::WARN);
        assert_eq!(warning.blocks, None);
        for part in ["vulkan", "SIGABRT", "nvenc", "GPU 1"] {
            assert!(warning.summary.contains(part), "{}", warning.summary);
        }
        assert!(warning.remediation.contains("encoder to nvenc"));
        assert_eq!(held, Some(fallback));

        let (_, warning, held) = conclude(ProbeOutcome::Indeterminate {
            reason: "pre-empted".into(),
        });
        assert!(warning.is_some() && held.is_some());

        let (_, warning, held) = conclude(ProbeOutcome::Pass {
            summary: "ok".into(),
        });
        assert!(warning.is_none() && held.is_none());
    }

    /// #1784: an HEVC pass on the encoder that crashed is not one on its fallback, and the
    /// stamp cannot tell them apart.
    #[test]
    fn a_change_of_encoder_drops_only_that_gpus_codec_passes() {
        let media = ProbeTarget::gpu(ProbeKind::Media, 0);
        let hevc = |gpu| ProbeTarget::codec(gpu, ProbeCodec::H265);
        let pass = || ProbeOutcome::Pass {
            summary: "ok".into(),
        };
        let on_va = || ProbeOutcome::PassOnFallback {
            summary: "ok".into(),
            fallback: EncoderFallback {
                crashed: crate::session::EncoderChoice::Vulkan,
                signal: "SIGABRT",
                encoder: crate::session::EncoderChoice::Va,
            },
        };
        let stamp = crate::host_probe::decision::ProbeInputs {
            gpus: [(0, "pci-0".to_string())].into(),
            ..Default::default()
        }
        .evidence_stamp(0);
        let mut evidence = CodecEvidence::default();
        for gpu in [0, 1] {
            evidence.note(hevc(gpu), &pass(), stamp.clone());
        }
        let held = |e: &CodecEvidence| [0, 1].map(|gpu| e.passes.contains_key(&hevc(gpu)));
        evidence.note(media, &pass(), None);
        assert_eq!(held(&evidence), [true, true], "same encoder");
        evidence.note(media, &on_va(), None);
        assert_eq!(held(&evidence), [false, true]);
        evidence.note(hevc(0), &pass(), stamp.clone());
        evidence.note(media, &on_va(), None);
        assert_eq!(held(&evidence), [true, true], "still on the fallback");
        evidence.note(media, &pass(), None);
        assert_eq!(held(&evidence), [false, true], "back on the default");
    }

    /// #301: a pass counts only under the stack it was proven on; an indeterminate rerun
    /// keeps it, a fail or a `Forget` drops it.
    #[test]
    fn codec_evidence_counts_a_pass_only_under_its_own_stamp() {
        use crate::host_probe::decision::ProbeInputs;
        let inputs = |driver: &str| ProbeInputs {
            agent_image: "sha256:a".into(),
            driver: driver.into(),
            gpus: [(0, "pci-0".to_string())].into(),
            settings: "encoder=vulkan".into(),
            codecs: Default::default(),
        };
        let old = inputs("595").evidence_stamp(0);
        let new = inputs("610").evidence_stamp(0);
        let target = ProbeTarget::codec(0, ProbeCodec::H265);
        let pass = ProbeOutcome::Pass {
            summary: "ok".into(),
        };
        let mut report = ReadinessReport::default();
        let mut evidence = CodecEvidence::default();
        let at = SystemTime::UNIX_EPOCH;

        evidence.note(target, &pass, old.clone());
        record(&mut report, target, pass.clone(), at);
        assert!(evidence.proven(&report, 0, ProbeCodec::H265, old.as_ref()));
        assert!(!evidence.proven(&report, 0, ProbeCodec::H265, new.as_ref()));
        assert!(!evidence.proven(&report, 0, ProbeCodec::H265, None));
        assert!(!evidence.proven(&report, 0, ProbeCodec::Av1, old.as_ref()));

        let indeterminate = ProbeOutcome::Indeterminate {
            reason: "pre-empted".into(),
        };
        evidence.note(target, &indeterminate, new.clone());
        record(&mut report, target, indeterminate, at);
        assert!(evidence.proven(&report, 0, ProbeCodec::H265, old.as_ref()));

        // A pass with no stamp is never evidence.
        evidence.note(target, &pass, None);
        assert!(!evidence.proven(&report, 0, ProbeCodec::H265, old.as_ref()));

        evidence.note(target, &pass, new.clone());
        assert!(evidence.proven(&report, 0, ProbeCodec::H265, new.as_ref()));
        evidence.forget(target);
        assert!(!evidence.proven(&report, 0, ProbeCodec::H265, new.as_ref()));
    }
}
