//! Console mode on an owned install (RH-07 #395, rootless #407): the node agent's `POST
//! /v1/console` re-creates the agent alone with the console additions on or off, verified
//! and put back if it does not verify. Against the in-memory engine with crash injection
//! and a temporary machine-state directory, observed through the actor's console request
//! and status, its sockets, `resume`, engine state and machine state.

mod support;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use quasar_recovery::actor::{Actor, ActorConfig, ReplaceTiming, ResumeError, TrustConfig};
use quasar_recovery::console::{ConsolePreflight, ConsoleRequest, ConsoleStatus};
use quasar_recovery::engine::{Behaviour, FakeContainer, FakeEngine, FakeState, Lifecycle};
use quasar_recovery::journal::Phase;
use quasar_recovery::recipe::names;
use quasar_recovery::reconfigure::{ReconfigureRequest, Settled};
use quasar_recovery::socket::{
    Component, MachineRole, Reason, Release, Request, RequestKind, State,
};
use quasar_recovery::trust::{Caller, SignaturePolicy};
use support::*;

const MARKER: &str = "QUASAR_CONSOLE_ACCESS";
const NEW_AGENT: &str = "registry.example.invalid/quasar/quasar-node-agent@sha256:dd44000000000000000000000000000000000000000000000000000000000000";
const RELEASE_ID: &str = "7a1f6f1e-2c33-4a58-9a5e-0b6b0f7a1c22";

/// The AMD probe's report, on a host that also has sound devices.
const PROBE_AMD_SOUND: &str =
    "quasar-probe 1\ndev uinput\ndev kmsg\ndev snd\nnode /dev/dri/renderD129 226:129 0x1002\nend\n";

/// The recipe revision this tree's agent image declares (`node-agent/src/recipe.rs`).
const AGENT_RECIPE: &str = "4";

/// A rootful AMD GPU host with sound whose agent image carries the current recipe revision.
/// `resume`, as the next actor process would: a sibling test's fork (the probe script's
/// `sh`) copies the previous actor's lease fd until the child's exec closes it, and a
/// `flock` lives as long as any copy, so a just-released lease can read as held for an
/// instant. No other process holds it on a real machine.
fn resume(actor: &Actor) -> Result<(), ResumeError> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match actor.resume() {
            Err(ResumeError::LeaseHeld) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10))
            }
            result => return result,
        }
    }
}

fn rootful() -> FakeState {
    let mut state = amd_host();
    state.probe_output = PROBE_AMD_SOUND.into();
    state
        .registry
        .insert(AGENT_IMAGE.into(), agent_image(Some(AGENT_RECIPE)));
    state
}

/// Whether the agent itself was given the host's sound device (revision 3 only).
fn binds_sound(agent: &FakeContainer) -> bool {
    agent.spec.binds.iter().any(|b| b.source == "/dev/snd")
        || agent
            .spec
            .device_cgroup_rules
            .iter()
            .any(|r| r.starts_with("c 116:"))
}

/// What the agent was told about the host's sound device (revision 4).
fn told_sound(agent: &FakeContainer) -> Option<&str> {
    agent.spec.env.get("QUASAR_HOST_SOUND").map(String::as_str)
}

struct Machine {
    engine: Arc<FakeEngine>,
    dir: tempfile::TempDir,
}

impl Machine {
    fn install(state: FakeState) -> Machine {
        let m = Machine {
            engine: Arc::new(FakeEngine::new(state)),
            dir: tempfile::tempdir().unwrap(),
        };
        resume(&m.actor()).expect("a clean install");
        m
    }

    fn config(&self) -> ActorConfig {
        let mut config = ActorConfig::new(self.dir.path(), MachineRole::Gpu, operator());
        config.self_container = Some(ACTOR_ID.into());
        config.new_installation_id = Box::new(|| INSTALLATION.to_string());
        config.now = Box::new(|| NOW.to_string());
        config.gpus_probe_backoff = Duration::ZERO;
        config.trust = TrustConfig {
            allowed_namespaces: vec!["registry.example.invalid/quasar".into()],
            signature: SignaturePolicy::default(),
        };
        config.timing = ReplaceTiming {
            verify_timeout: Duration::from_millis(150),
            poll: Duration::from_millis(1),
            stop_grace: Duration::from_secs(1),
            retries: 1,
            retry_backoff: Duration::ZERO,
        };
        config
    }

    fn actor(&self) -> Arc<Actor> {
        Arc::new(Actor::new(self.engine.clone(), self.config()))
    }

    fn actor_with(&self, adjust: impl FnOnce(&mut ActorConfig)) -> Arc<Actor> {
        let mut config = self.config();
        adjust(&mut config);
        Arc::new(Actor::new(self.engine.clone(), config))
    }

    fn agent(&self) -> FakeContainer {
        self.engine
            .state()
            .container_named(names::NODE_AGENT)
            .cloned()
            .expect("a node agent")
    }

    fn agents(&self) -> Vec<FakeContainer> {
        self.engine
            .state()
            .containers
            .values()
            .filter(|c| {
                c.spec
                    .labels
                    .get("io.quasar.platform-service")
                    .map(String::as_str)
                    == Some("node-agent")
            })
            .cloned()
            .collect()
    }

    fn inputs(&self) -> serde_json::Value {
        let m: serde_json::Value =
            serde_json::from_slice(&std::fs::read(self.dir.path().join("machine.json")).unwrap())
                .unwrap();
        m["inputs"].clone()
    }

    fn console_input(&self) -> bool {
        self.inputs()["console"].as_bool().unwrap_or(false)
    }

    /// One agent, running, under its name: nothing kept or left behind.
    fn one_running_agent(&self, at: &str) -> FakeContainer {
        let agents = self.agents();
        assert_eq!(agents.len(), 1, "{at}: {agents:#?}");
        let agent = &agents[0];
        assert_eq!(agent.spec.name, names::NODE_AGENT, "{at}");
        assert_eq!(agent.status, "running", "{at}");
        agent.clone()
    }
}

fn console_on(agent: &FakeContainer) -> bool {
    agent.spec.env.get(MARKER).map(String::as_str) == Some("1")
}

fn enable() -> ConsoleRequest {
    ConsoleRequest { enabled: true }
}

fn disable() -> ConsoleRequest {
    ConsoleRequest { enabled: false }
}

/// A console request driven to its end.
fn run(actor: &Arc<Actor>, req: ConsoleRequest) -> String {
    let id = actor
        .console(req)
        .expect("admitted")
        .expect("a replacement");
    actor.wait_attempt();
    id
}

fn release_request() -> Request {
    Request {
        request_id: RELEASE_ID.into(),
        kind: RequestKind::Replace,
        components: vec![Component {
            name: "node-agent".into(),
            image: "registry.example.invalid/quasar/quasar-node-agent".into(),
            digest: NEW_AGENT.split_once('@').unwrap().1.into(),
        }],
        release: Release {
            id: "rel-0.4.0".into(),
            version: Some("0.4.0".into()),
            source_commit: "cccccccccccccccccccccccccccccccccccccccc".into(),
        },
        migrates: false,
        schema_version: None,
        external_backup_confirmed: false,
        dump: None,
        purge: false,
        wait_timeout_s: 0,
        from_version: None,
        force_again: false,
    }
}

fn with_release(mut state: FakeState) -> FakeState {
    let mut image = agent_image(Some(AGENT_RECIPE));
    image.id = "sha256:d0d0000000000000000000000000000000000000000000000000000000000000".into();
    image.repo_digests = vec![NEW_AGENT.into()];
    state.registry.insert(NEW_AGENT.into(), image);
    state
}

// ----- on and off -----

#[test]
fn enabling_replaces_only_the_agent_with_the_console_additions_and_disabling_takes_them_away() {
    let m = Machine::install(rootful());
    let actor = m.actor();
    let old = m.agent();
    assert!(!console_on(&old));
    let before = actor.console_status();
    assert_eq!(
        before,
        ConsoleStatus {
            enabled: false,
            in_flight: None,
            in_flight_target: None,
            in_flight_started_at: None,
            last: None,
            supported: true,
            why: None,
        }
    );
    let untouched: Vec<String> = m
        .engine
        .state()
        .containers
        .values()
        .filter(|c| c.spec.name != names::NODE_AGENT)
        .map(|c| c.id.clone())
        .collect();

    let id = run(&actor, enable());
    let result = actor.status_operator(Some(&id)).result.expect("journalled");
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    let agent = m.one_running_agent("enabled");
    assert_ne!(agent.id, old.id);
    assert_eq!(agent.spec.image, old.spec.image, "the same digest");
    assert!(console_on(&agent));
    // The console desktop's container holds the screen and the sound device, not the
    // agent: no capability, no sound device, only the host's answer about it.
    assert!(agent.spec.cap_add.is_empty(), "{:?}", agent.spec.cap_add);
    assert!(!binds_sound(&agent), "{:?}", agent.spec);
    assert_eq!(told_sound(&agent), Some("1"));
    assert!(m.console_input());
    let status = actor.console_status();
    assert!(status.enabled && status.in_flight.is_none(), "{status:?}");
    let last = status.last.expect("the change settled");
    assert!(last.target && !last.restored && last.reason.is_none());
    assert_eq!(last.settled, Settled::Applied);
    for id in &untouched {
        assert!(
            m.engine.state().containers.contains_key(id),
            "{id} was re-created"
        );
    }

    // Asked again, nothing is re-created.
    assert_eq!(actor.console(enable()).expect("answered"), None);
    assert_eq!(m.agent().id, agent.id);

    run(&actor, disable());
    let off = m.one_running_agent("disabled");
    assert!(!console_on(&off));
    assert!(off.spec.cap_add.is_empty());
    assert_eq!(off.spec.device_cgroup_rules, old.spec.device_cgroup_rules);
    assert_eq!(off.spec.binds, old.spec.binds);
    assert!(m.inputs().get("console").is_none(), "{}", m.inputs());
    let status = actor.console_status();
    assert!(!status.enabled);
    assert!(!status.last.unwrap().target);
    assert_eq!(actor.console(disable()).expect("answered"), None);
}

/// Sound is read when console mode is turned on, not only at the install: the agent is told
/// the host has none, and once a sound card appeared, that it has one. The agent itself is
/// never given the device.
#[test]
fn console_mode_tells_the_agent_about_the_host_sound_device_as_it_is_now() {
    let mut state = rootful();
    state.probe_output = PROBE_AMD.into();
    let m = Machine::install(state);
    let actor = m.actor();

    run(&actor, enable());
    let quiet = m.one_running_agent("enabled without sound");
    assert!(console_on(&quiet));
    assert!(!binds_sound(&quiet), "{:?}", quiet.spec);
    assert_eq!(told_sound(&quiet), Some("0"));
    assert!(quiet
        .spec
        .device_cgroup_rules
        .contains(&"c 89:* rmw".to_string()));
    run(&actor, disable());

    // A sound card appears; the next enable reads it.
    m.engine
        .with_state(|s| s.probe_output = PROBE_AMD_SOUND.into());
    run(&actor, enable());
    let loud = m.one_running_agent("enabled with sound");
    assert!(console_on(&loud) && !binds_sound(&loud), "{:?}", loud.spec);
    assert_eq!(told_sound(&loud), Some("1"));
}

/// A revision-3 agent (one an actor may put back) is still given the grants its own
/// console drew with: `SYS_ADMIN` and the host's sound device (ADR 0008 Rule B).
#[test]
fn a_revision_3_agent_still_gets_the_grants_its_console_used() {
    let mut state = rootful();
    state
        .registry
        .insert(AGENT_IMAGE.into(), agent_image(Some("3")));
    let m = Machine::install(state);
    let actor = m.actor();
    run(&actor, enable());
    let agent = m.one_running_agent("revision 3 console");
    assert!(console_on(&agent));
    assert_eq!(agent.spec.cap_add, vec!["SYS_ADMIN".to_string()]);
    assert!(binds_sound(&agent), "{:?}", agent.spec);
    assert_eq!(told_sound(&agent), None);
}

/// An operator reconfigure keeps console mode as it is, and cannot set it.
#[test]
fn the_operator_reconfigure_keeps_console_mode_and_cannot_set_it() {
    let m = Machine::install(rootful());
    let actor = m.actor();
    run(&actor, enable());
    for key in ["console", "QUASAR_CONSOLE", "QUASAR_CONSOLE_ACCESS"] {
        let refused = actor
            .reconfigure(ReconfigureRequest {
                changes: [(key.to_string(), "0".to_string())].into(),
                dry_run: false,
            })
            .expect_err(key);
        assert_eq!(refused.reason, Reason::Invalid, "{key}");
    }
    assert!(
        serde_json::from_str::<ReconfigureRequest>(r#"{"changes":{},"console":false}"#).is_err()
    );

    let admitted = actor
        .reconfigure(ReconfigureRequest {
            changes: [("QUASAR_APP_PUID".to_string(), "1001".to_string())].into(),
            dry_run: false,
        })
        .expect("admitted");
    assert!(admitted.request_id.is_some());
    actor.wait_attempt();
    let agent = m.one_running_agent("after the operator's reconfigure");
    assert_eq!(agent.spec.env["QUASAR_APP_PUID"], "1001");
    assert!(console_on(&agent), "console mode stays on");
    assert!(m.console_input());
    let status = actor.console_status();
    assert!(status.enabled && status.in_flight.is_none());
    assert!(
        status.last.is_none(),
        "the last reconfigure was not a console change"
    );
}

// ----- an agent that does not verify -----

fn failed_enable(m: &Machine, reason: Reason) {
    let actor = m.actor();
    let old = m.agent();
    let id = run(&actor, enable());
    let result = actor.status_operator(Some(&id)).result.expect("journalled");
    assert_eq!(result.state, State::Failed, "{reason:?}");
    assert_eq!(result.reason, Some(reason.clone()), "{}", result.output);
    assert!(result.restored, "{}", result.output);
    let agent = m.one_running_agent(&format!("{reason:?}"));
    assert_eq!(agent.id, old.id, "the previous agent is back");
    assert!(!console_on(&agent));
    assert!(!m.console_input(), "the old inputs are back");
    let status = actor.console_status();
    assert!(!status.enabled && status.in_flight.is_none());
    let last = status.last.expect("settled");
    assert_eq!(last.settled, Settled::PutBack);
    assert!(last.target && last.restored);
    assert_eq!(last.reason, Some(reason));
}

#[test]
fn an_agent_that_reports_unhealthy_is_put_back_without_console_mode() {
    let m = Machine::install(rootful());
    m.engine.with_state(|s| {
        s.behaviour.insert(
            AGENT_IMAGE.into(),
            Behaviour {
                health: Some("unhealthy".into()),
                ..Default::default()
            },
        );
    });
    failed_enable(&m, Reason::Unhealthy);
}

/// The engine refuses to start the new agent: from when the old one stops until the refused
/// one is removed, so the old one starts again.
#[test]
fn an_agent_that_never_starts_is_put_back_without_console_mode() {
    let m = Machine::install(rootful());
    let old = m.agent().id;
    let engine = Arc::downgrade(&m.engine);
    m.engine.on_lifecycle(move |event| {
        let refuse = match event {
            Lifecycle::Stopped(id) if *id == old => true,
            Lifecycle::Removed(_) => false,
            _ => return,
        };
        if let Some(engine) = engine.upgrade() {
            engine.with_state(|s| {
                s.behaviour.insert(
                    AGENT_IMAGE.into(),
                    Behaviour {
                        refuse_start: refuse.then(|| "error gathering device information".into()),
                        ..Default::default()
                    },
                );
            });
        }
    });
    failed_enable(&m, Reason::NeverStarted);
}

#[test]
fn an_agent_the_engine_will_not_create_is_put_back_without_console_mode() {
    let m = Machine::install(rootful());
    m.engine.with_state(|s| {
        s.host_devices.remove("/dev/dri");
    });
    failed_enable(&m, Reason::RecreateFailed);
}

// ----- a kill or an engine restart at every phase -----

const PHASES: [Phase; 9] = [
    Phase::Pulling,
    Phase::Checked,
    Phase::OldKept,
    Phase::Created,
    Phase::Started,
    Phase::Verifying,
    Phase::Verified,
    Phase::OldDiscarded,
    Phase::Done,
];

/// The actor dies right after the agent's step commits `phase` (optionally the engine
/// restarts too) and the next start settles: `applied` with the console agent running, or
/// `put_back` with the previous one, and machine state never holds console mode no running
/// agent was verified with.
fn crash_then_settle(phase: Phase, daemon_restart: bool) -> Settled {
    let at = format!("{phase:?} daemon_restart={daemon_restart}");
    let m = Machine::install(rootful());
    let actor = m.actor_with(|c| {
        c.crash_after = Some(Box::new(move |name, p| name == "node-agent" && p == phase));
    });
    let id = actor
        .console(enable())
        .expect("admitted")
        .expect("an attempt");
    actor.wait_attempt();
    drop(actor);
    let open = m.actor().console_status();
    if open.in_flight.is_some() {
        assert_eq!(open.in_flight.as_deref(), Some(id.as_str()), "{at}");
        assert!(!open.enabled, "{at}: not in force before it settles");
    }
    if daemon_restart {
        m.engine.restart_daemon();
    }
    resume(&m.actor()).unwrap_or_else(|e| panic!("{at}: {e}"));

    let status = m.actor().console_status();
    assert!(status.in_flight.is_none(), "{at}");
    let last = status.last.clone().expect("settled");
    let agent = m.one_running_agent(&at);
    assert_eq!(console_on(&agent), m.console_input(), "{at}");
    assert_eq!(status.enabled, m.console_input(), "{at}");
    match last.settled {
        Settled::Applied => assert!(console_on(&agent), "{at}"),
        Settled::PutBack => assert!(!console_on(&agent), "{at}"),
        Settled::Partial => panic!("{at}: one service cannot be partly applied"),
    }
    if matches!(phase, Phase::Pulling | Phase::Checked) {
        assert_eq!(last.settled, Settled::PutBack, "{at}");
        assert_eq!(last.reason, Some(Reason::Interrupted), "{at}");
    }

    // Settling again changes nothing, and the machine takes the next request.
    resume(&m.actor()).unwrap();
    assert_eq!(m.actor().console_status(), status, "{at}");
    let next = if console_on(&agent) {
        disable()
    } else {
        enable()
    };
    let actor = m.actor();
    run(&actor, next.clone());
    assert_eq!(
        console_on(&m.one_running_agent(&at)),
        next.enabled,
        "{at}: the next request"
    );
    last.settled
}

#[test]
fn a_kill_at_every_phase_settles_applied_or_put_back() {
    let seen: std::collections::BTreeSet<String> = PHASES
        .iter()
        .map(|p| format!("{:?}", crash_then_settle(*p, false)))
        .collect();
    assert_eq!(
        seen,
        ["Applied", "PutBack"].map(String::from).into(),
        "both outcomes are reached"
    );
}

#[test]
fn a_kill_and_an_engine_restart_at_every_phase_settle_applied_or_put_back() {
    for phase in PHASES {
        crash_then_settle(phase, true);
    }
}

// ----- one attempt at a time -----

#[test]
fn a_console_change_is_busy_while_a_release_is_in_flight() {
    let m = Machine::install(with_release(rootful()));
    let actor = m.actor_with(|c| {
        c.crash_after = Some(Box::new(|name, p| {
            name == "node-agent" && p == Phase::OldKept
        }));
    });
    actor
        .submit(Caller::Agent, release_request())
        .expect("admitted");
    actor.wait_attempt();
    drop(actor);
    let refused = m.actor().console(enable()).expect_err("busy");
    assert_eq!(refused.reason, Reason::Busy, "{}", refused.message);
    assert!(!m.console_input());
    assert!(m.actor().console_status().in_flight.is_none());
}

#[test]
fn a_release_is_busy_while_a_console_change_is_in_flight_and_never_adopts_it() {
    let m = Machine::install(with_release(rootful()));
    let actor = m.actor_with(|c| {
        c.crash_after = Some(Box::new(|name, p| {
            name == "node-agent" && p == Phase::OldKept
        }));
    });
    let id = actor
        .console(enable())
        .expect("admitted")
        .expect("an attempt");
    actor.wait_attempt();
    drop(actor);
    let actor = m.actor();
    let refused = actor
        .submit(Caller::Agent, release_request())
        .expect_err("busy");
    assert_eq!(refused.reason, Reason::Busy, "{}", refused.message);
    assert_eq!(
        actor.console(disable()).expect_err("busy").reason,
        Reason::Busy
    );
    // The agent's release relay reads its own attempts only.
    let seen = actor.status_as(Caller::Agent, None);
    assert_eq!(seen.in_flight.as_deref(), Some(id.as_str()));
    assert!(seen.result.is_none());
    assert!(actor.status_as(Caller::Agent, Some(&id)).result.is_none());
}

// ----- where console mode cannot be given -----

#[test]
fn a_host_without_dri_is_refused() {
    let mut state = host(PROBE_NONE, &["runc"], false, &["/dev/uinput", "/dev/kmsg"]);
    state
        .registry
        .insert(AGENT_IMAGE.into(), agent_image(Some(AGENT_RECIPE)));
    let m = Machine::install(state);
    let actor = m.actor();
    assert!(!actor.console_status().supported);
    let refused = actor.console(enable()).expect_err("no /dev/dri");
    assert_eq!(refused.reason, Reason::Invalid);
    assert!(refused.message.contains("/dev/dri"), "{}", refused.message);
    assert!(!m.console_input());
}

#[test]
fn an_agent_on_an_older_recipe_revision_is_refused() {
    let mut state = amd_host();
    state
        .registry
        .insert(AGENT_IMAGE.into(), agent_image(Some("2")));
    let m = Machine::install(state);
    let actor = m.actor();
    let status = actor.console_status();
    assert!(!status.supported);
    assert!(status.why.unwrap().contains("revision 3"));
    let refused = actor.console(enable()).expect_err("revision 2");
    assert_eq!(refused.reason, Reason::Invalid);
    assert!(!m.console_input());
}

// ----- the sockets -----

fn raw(path: &std::path::Path, request: &str) -> (String, String) {
    let mut stream = UnixStream::connect(path).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    (head.lines().next().unwrap().to_owned(), body.to_owned())
}

fn post(body: &str) -> String {
    format!(
        "POST /v1/console HTTP/1.0\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn serve(actor: &Arc<Actor>, dir: &std::path::Path, caller: Caller) -> std::path::PathBuf {
    let path = dir.join(format!("{caller:?}.sock"));
    let listener = quasar_recovery::server::bind(&path).unwrap();
    let serving = actor.clone();
    std::thread::spawn(move || {
        quasar_recovery::server::serve(listener, serving, caller, Arc::new(AtomicBool::new(false)))
    });
    path
}

#[test]
fn only_the_agent_socket_serves_console_mode() {
    let m = Machine::install(rootful());
    let actor = m.actor();
    let sockets = tempfile::tempdir().unwrap();
    let agent = serve(&actor, sockets.path(), Caller::Agent);
    let control = serve(&actor, sockets.path(), Caller::ControlPlane);

    // No body: the control socket answers without reading one.
    for request in [
        "GET /v1/console HTTP/1.0\r\n\r\n",
        "POST /v1/console HTTP/1.0\r\nContent-Length: 0\r\n\r\n",
    ] {
        let (status, _) = raw(&control, request);
        assert!(status.starts_with("HTTP/1.1 404"), "{status}");
    }
    assert!(!m.console_input(), "the control socket changed nothing");

    let (status, body) = raw(&agent, "GET /v1/console HTTP/1.0\r\n\r\n");
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    assert_eq!(
        serde_json::from_str::<ConsoleStatus>(&body).unwrap(),
        actor.console_status()
    );
    let (status, _) = raw(&agent, "PUT /v1/console HTTP/1.0\r\n\r\n");
    assert!(status.starts_with("HTTP/1.1 405"), "{status}");
    let (status, body) = raw(&agent, &post(r#"{"enabled":true,"force":true}"#));
    assert!(status.starts_with("HTTP/1.1 400"), "{status}");
    assert!(body.contains("invalid"), "{body}");

    let (status, body) = raw(&agent, &post(r#"{"enabled":true}"#));
    assert!(status.starts_with("HTTP/1.1 202"), "{status} {body}");
    serde_json::from_str::<ConsoleStatus>(&body).expect("a console status");
    actor.wait_attempt();
    let (_, body) = raw(&agent, "GET /v1/console HTTP/1.0\r\n\r\n");
    let served: ConsoleStatus = serde_json::from_str(&body).unwrap();
    assert!(served.enabled);
    assert_eq!(served.last.unwrap().settled, Settled::Applied);
    let (status, _) = raw(&agent, &post(r#"{"enabled":true}"#));
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
}

// ----- rootless engines (#407) -----

/// A rootless AMD host with sound, logind, and two i2c buses.
const PROBE_ROOTLESS: &str = "quasar-probe 1\ndev uinput\ndev kmsg\ndev snd\ni2c 3\ni2c 5\nlogind seats\nlogind sessions\nnode /dev/dri/renderD129 226:129 0x1002\nend\n";

fn rootless() -> FakeState {
    let mut state = rootful();
    state.host.rootless = true;
    state.probe_output = PROBE_ROOTLESS.into();
    state
        .host_devices
        .extend(["/dev/i2c-3".to_string(), "/dev/i2c-5".to_string()]);
    state
}

fn i2c_devices(agent: &FakeContainer) -> Vec<String> {
    agent
        .spec
        .devices
        .iter()
        .filter(|d| d.host.starts_with("/dev/i2c-"))
        .map(|d| d.host.clone())
        .collect()
}

fn binds_logind(agent: &FakeContainer) -> bool {
    agent
        .spec
        .binds
        .iter()
        .any(|b| b.source.starts_with("/run/systemd/") && b.read_only)
}

#[test]
fn a_rootless_engine_takes_console_mode_without_a_capability_or_device_rules() {
    let m = Machine::install(rootless());
    let actor = m.actor();
    let status = actor.console_status();
    assert!(status.supported && status.why.is_none(), "{status:?}");
    let old = m.agent();

    let id = run(&actor, enable());
    let result = actor.status_operator(Some(&id)).result.expect("journalled");
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    let agent = m.one_running_agent("rootless console");
    assert_ne!(agent.id, old.id);
    assert!(console_on(&agent));
    assert!(agent.spec.cap_add.is_empty(), "{:?}", agent.spec.cap_add);
    assert!(
        agent.spec.device_cgroup_rules.is_empty(),
        "{:?}",
        agent.spec.device_cgroup_rules
    );
    assert_eq!(i2c_devices(&agent), vec!["/dev/i2c-3", "/dev/i2c-5"]);
    assert!(!binds_sound(&agent), "{:?}", agent.spec);
    assert_eq!(told_sound(&agent), Some("1"));
    assert!(binds_logind(&agent));
    assert_eq!(m.inputs()["devices"]["i2c"], serde_json::json!([3, 5]));
    assert_eq!(m.inputs()["devices"]["logind"], true);
    let last = actor.console_status().last.expect("settled");
    assert_eq!(last.settled, Settled::Applied);
    assert_eq!(last.detail, None);

    run(&actor, disable());
    let off = m.one_running_agent("rootless console off");
    assert!(!console_on(&off) && i2c_devices(&off).is_empty() && !binds_logind(&off));
    assert_eq!(off.spec.binds, old.spec.binds);
    assert_eq!(off.spec.devices, old.spec.devices);
}

/// logind and i2c are each given only where the host has them now, and the agent is told
/// the host has no sound device.
#[test]
fn a_rootless_host_without_sound_logind_or_i2c_gets_none_of_them() {
    let mut state = rootless();
    state.probe_output = PROBE_AMD.into();
    let m = Machine::install(state);
    let actor = m.actor();
    run(&actor, enable());
    let agent = m.one_running_agent("bare rootless console");
    assert!(console_on(&agent));
    assert!(!binds_sound(&agent), "{:?}", agent.spec);
    assert_eq!(told_sound(&agent), Some("0"));
    assert!(!binds_logind(&agent), "{:?}", agent.spec);
    assert!(i2c_devices(&agent).is_empty(), "{:?}", agent.spec);
    assert!(agent.spec.cap_add.is_empty() && agent.spec.device_cgroup_rules.is_empty());
    let devices = &m.inputs()["devices"];
    assert!(
        devices.get("i2c").is_none() && devices.get("logind").is_none(),
        "{devices}"
    );
}

/// #443: the real probe script run against a host `/dev` where `i2c-3` is a character
/// device and `i2c-8` / `i2c-9` are empty regular files (stale placeholders). Before the
/// fix the probe listed all three, the engine refused the agent the placeholders, and
/// console mode was put back to off.
fn probe_of_a_host_with_i2c_placeholders() -> String {
    let root = tempfile::tempdir().unwrap();
    let dev = root.path().join("host/dev");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::create_dir_all(root.path().join("host/run")).unwrap();
    // A genuine character device without root: a symlink to /dev/null.
    std::os::unix::fs::symlink("/dev/null", dev.join("i2c-3")).unwrap();
    for placeholder in ["i2c-8", "i2c-9"] {
        std::fs::write(dev.join(placeholder), "").unwrap();
    }
    let script = quasar_recovery::probe::SCRIPT.replace(
        "/host/",
        &format!("{}/", root.path().join("host").display()),
    );
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .output()
        .expect("sh");
    let printed = String::from_utf8_lossy(&out.stdout);
    // The script reads no GPU from a fake tree; give the machine the rootless AMD node.
    printed.replace("\nend", "\nnode /dev/dri/renderD129 226:129 0x1002\nend")
}

/// #443: an `/dev/i2c-N` that is not a character device is skipped, so console mode turns
/// on with the real buses only instead of being put back.
#[test]
fn a_regular_file_at_dev_i2c_is_skipped_and_console_mode_still_turns_on() {
    let mut state = rootless();
    state.probe_output = probe_of_a_host_with_i2c_placeholders();
    state.host_devices.retain(|d| !d.starts_with("/dev/i2c-"));
    // The engine has only the real node; the placeholders are no devices to it.
    state.host_devices.insert("/dev/i2c-3".to_string());
    let m = Machine::install(state);
    let actor = m.actor();
    let id = run(&actor, enable());
    let result = actor.status_operator(Some(&id)).result.expect("journalled");
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    let last = actor.console_status().last.expect("settled");
    assert_eq!(last.settled, Settled::Applied, "{last:?}");
    let agent = m.one_running_agent("console on past the placeholders");
    assert!(console_on(&agent));
    assert_eq!(i2c_devices(&agent), vec!["/dev/i2c-3"]);
    assert_eq!(m.inputs()["devices"]["i2c"], serde_json::json!([3]));
}

/// D13: a host prepared with `--console-audio-user` has the PipeWire socket directory.
/// Turning console mode on still reads it (machine state a revision-3 agent renders with),
/// but from revision 4 the console desktop plays its own audio and the agent is not
/// given it; a revision-3 agent still is.
#[test]
fn the_console_audio_directory_is_read_but_bound_only_into_a_revision_3_agent() {
    let binds_pipewire = |agent: &FakeContainer| {
        agent.spec.binds.iter().any(|b| {
            b.source == "/run/quasar-console-audio"
                && b.target == "/run/quasar-console-audio"
                && !b.read_only
        })
    };
    for (revision, bound) in [(AGENT_RECIPE, false), ("3", true)] {
        let mut state = rootless();
        state.probe_output = PROBE_ROOTLESS.replace("\nend\n", "\nconsole_audio dir\nend\n");
        state
            .registry
            .insert(AGENT_IMAGE.into(), agent_image(Some(revision)));
        let m = Machine::install(state);
        let actor = m.actor();
        run(&actor, enable());
        let agent = m.one_running_agent("rootless console with PipeWire");
        assert_eq!(
            binds_pipewire(&agent),
            bound,
            "revision {revision}: {:?}",
            agent.spec.binds
        );
        assert_eq!(m.inputs()["devices"]["console_audio"], true);

        run(&actor, disable());
        let off = m.one_running_agent("console off");
        assert!(!binds_pipewire(&off), "revision {revision}");
    }
}

// ----- the console agent's preflight (#407) -----

fn held() -> ConsolePreflight {
    ConsolePreflight {
        ok: false,
        detail: Some("gdm, the login screen, holds the display".into()),
    }
}

/// Stands in for the new console agent: when a node-agent container other than `old`
/// starts, it posts `report` on the agent socket's preflight route (called directly).
fn agent_posts_preflight(m: &Machine, old: String, report: ConsolePreflight) {
    let caller = m.actor();
    let engine = Arc::downgrade(&m.engine);
    m.engine.on_lifecycle(move |event| {
        let Lifecycle::Started(id) = event else {
            return;
        };
        let Some(engine) = engine.upgrade() else {
            return;
        };
        let console = engine
            .state()
            .containers
            .get(id)
            .is_some_and(|c| c.spec.env.get(MARKER).map(String::as_str) == Some("1"));
        if *id != old && console {
            caller
                .console_preflight(report.clone())
                .expect("a preflight is kept");
        }
    });
}

#[test]
fn a_console_agent_whose_preflight_fails_is_put_back_naming_why() {
    let m = Machine::install(rootless());
    let old = m.agent().id;
    agent_posts_preflight(&m, old.clone(), held());
    failed_enable(&m, Reason::Unhealthy);
    let actor = m.actor();
    let last = actor.console_status().last.expect("settled");
    assert_eq!(
        last.detail.as_deref(),
        Some("gdm, the login screen, holds the display")
    );
    let id = last.request_id.clone();
    let result = actor.status_operator(Some(&id)).result.unwrap();
    assert!(
        result.output.contains("holds the display"),
        "{}",
        result.output
    );

    // Once the display is free the next attempt verifies, and its outcome names nothing.
    agent_posts_preflight(
        &m,
        old,
        ConsolePreflight {
            ok: true,
            detail: None,
        },
    );
    run(&actor, enable());
    assert!(console_on(&m.one_running_agent("the display freed")));
    let last = actor.console_status().last.unwrap();
    assert_eq!(last.settled, Settled::Applied);
    assert_eq!(last.detail, None);
}

/// A failed preflight an earlier console agent reported is not the next attempt's.
#[test]
fn a_stale_failed_preflight_does_not_fail_the_next_attempt() {
    let m = Machine::install(rootless());
    let actor = m.actor();
    actor.console_preflight(held()).unwrap();
    run(&actor, enable());
    assert!(console_on(&m.one_running_agent("stale preflight")));
    assert_eq!(
        actor.console_status().last.unwrap().settled,
        Settled::Applied
    );
}

/// The preflight is kept in machine state: a verification a restart interrupted reads it.
#[test]
fn a_failed_preflight_survives_a_restart_mid_verification() {
    let m = Machine::install(rootless());
    let old = m.agent().id;
    agent_posts_preflight(&m, old.clone(), held());
    let actor = m.actor_with(|c| {
        c.crash_after = Some(Box::new(|name, p| {
            name == "node-agent" && p == Phase::Verifying
        }));
    });
    actor
        .console(enable())
        .expect("admitted")
        .expect("an attempt");
    actor.wait_attempt();
    drop(actor);
    resume(&m.actor()).expect("settles");
    let agent = m.one_running_agent("after the restart");
    assert_eq!(agent.id, old, "the previous agent is back");
    let last = m.actor().console_status().last.expect("settled");
    assert_eq!(last.settled, Settled::PutBack);
    assert_eq!(last.reason, Some(Reason::Unhealthy));
    assert_eq!(
        last.detail.as_deref(),
        Some("gdm, the login screen, holds the display")
    );
    assert!(!m.console_input());
}

#[test]
fn a_preflight_that_fails_must_say_why() {
    let m = Machine::install(rootless());
    let actor = m.actor();
    for detail in [None, Some("  ".to_string()), Some("two\nlines".to_string())] {
        let refused = actor
            .console_preflight(ConsolePreflight { ok: false, detail })
            .expect_err("refused");
        assert_eq!(refused.reason, Reason::Invalid);
    }
    let long = ConsolePreflight {
        ok: false,
        detail: Some("x".repeat(2000)),
    };
    assert_eq!(
        actor.console_preflight(long).expect_err("too long").reason,
        Reason::Invalid
    );
}

// ----- console devices read again at every start (#407, owner decision 4) -----

/// The agent's release relay reads its own attempts only: a re-creation for changed
/// console devices is the actor's own.
fn assert_actors_own(actor: &Arc<Actor>, id: &str) {
    let result = actor.status_operator(Some(id)).result.expect("journalled");
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert!(actor.status_as(Caller::Agent, Some(id)).result.is_none());
    assert!(actor.status_as(Caller::Agent, None).in_flight.is_none());
}

#[test]
fn renumbered_i2c_buses_at_a_start_re_create_the_agent_through_a_verified_replacement() {
    let m = Machine::install(rootless());
    let actor = m.actor();
    run(&actor, enable());
    let before = m.one_running_agent("console on");
    // A failed preflight left over from an earlier agent does not gate the actor's own
    // re-creation: it is not a console change.
    actor.console_preflight(held()).unwrap();
    drop(actor);

    // A reboot renumbers the buses.
    m.engine.with_state(|s| {
        s.probe_output = PROBE_ROOTLESS.replace("i2c 3\ni2c 5", "i2c 4\ni2c 6");
        s.host_devices.retain(|d| !d.starts_with("/dev/i2c-"));
        s.host_devices
            .extend(["/dev/i2c-4".to_string(), "/dev/i2c-6".to_string()]);
    });
    let actor = m.actor();
    resume(&actor).unwrap();
    let id = actor
        .recheck_on_start()
        .expect("a re-creation was admitted");
    actor.wait_attempt();
    assert_actors_own(&actor, &id);
    let agent = m.one_running_agent("re-created");
    assert_ne!(agent.id, before.id);
    assert!(console_on(&agent));
    assert_eq!(i2c_devices(&agent), vec!["/dev/i2c-4", "/dev/i2c-6"]);
    assert_eq!(m.inputs()["devices"]["i2c"], serde_json::json!([4, 6]));
    let status = actor.console_status();
    assert!(status.enabled && status.in_flight.is_none(), "{status:?}");
    assert!(status.last.is_none(), "not a console change: {status:?}");

    // Nothing changed since: the next start re-creates nothing.
    drop(actor);
    let actor = m.actor();
    resume(&actor).unwrap();
    assert_eq!(actor.recheck_on_start(), None);
    assert_eq!(m.agent().id, agent.id);
}

/// A bus gone after a reboot leaves an agent the engine will not start (it names a node
/// the host lacks). The start re-creates it without that node.
#[test]
fn a_vanished_i2c_node_never_leaves_the_agent_unstartable() {
    let m = Machine::install(rootless());
    run(&m.actor(), enable());
    let before = m.one_running_agent("console on");
    m.engine.with_state(|s| {
        s.probe_output = PROBE_ROOTLESS.replace("i2c 3\ni2c 5\n", "i2c 3\n");
        s.host_devices.remove("/dev/i2c-5");
        // What a reboot left: the engine could not start the agent.
        let c = s.containers.get_mut(&before.id).unwrap();
        c.status = "exited".into();
        c.exit_code = Some(128);
    });
    let actor = m.actor();
    resume(&actor).unwrap();
    let id = actor.recheck_on_start().expect("re-created");
    actor.wait_attempt();
    assert_actors_own(&actor, &id);
    let agent = m.one_running_agent("without the vanished node");
    assert_eq!(i2c_devices(&agent), vec!["/dev/i2c-3"]);
    assert!(console_on(&agent));

    // Every bus gone: console mode stays on, with no i2c device.
    m.engine.with_state(|s| {
        s.probe_output = PROBE_ROOTLESS.replace("i2c 3\ni2c 5\n", "");
        s.host_devices.remove("/dev/i2c-3");
    });
    drop(actor);
    let actor = m.actor();
    resume(&actor).unwrap();
    actor.recheck_on_start().expect("re-created");
    actor.wait_attempt();
    let agent = m.one_running_agent("no i2c at all");
    assert!(i2c_devices(&agent).is_empty() && console_on(&agent));
    assert!(m.inputs()["devices"].get("i2c").is_none());
}

/// Rootful DDC makes its own nodes, so renumbered buses move nothing there; with console
/// mode off, nothing is read at all.
#[test]
fn a_start_re_creates_nothing_that_does_not_move_the_agent() {
    let mut state = rootful();
    state.probe_output = PROBE_ROOTLESS.into();
    let m = Machine::install(state);
    let actor = m.actor();
    assert_eq!(actor.recheck_on_start(), None, "console mode is off");
    run(&actor, enable());
    let agent = m.one_running_agent("rootful console");
    assert!(i2c_devices(&agent).is_empty());
    m.engine.with_state(|s| {
        s.probe_output = PROBE_ROOTLESS.replace("i2c 3\ni2c 5", "i2c 9");
    });
    drop(actor);
    let actor = m.actor();
    resume(&actor).unwrap();
    assert_eq!(actor.recheck_on_start(), None);
    assert_eq!(m.agent().id, agent.id, "not re-created");
    assert_eq!(m.inputs()["devices"]["i2c"], serde_json::json!([9]));
}

/// A probe that cannot run keeps the agent as it is.
#[test]
fn a_start_whose_probe_fails_keeps_the_agent() {
    let m = Machine::install(rootless());
    run(&m.actor(), enable());
    let agent = m.one_running_agent("console on");
    m.engine
        .with_state(|s| s.probe_output = "not a report".into());
    let actor = m.actor();
    resume(&actor).unwrap();
    assert_eq!(actor.recheck_on_start(), None);
    assert_eq!(m.agent().id, agent.id);
}

#[test]
fn only_the_agent_socket_takes_a_preflight() {
    let m = Machine::install(rootless());
    let actor = m.actor();
    let sockets = tempfile::tempdir().unwrap();
    let agent = serve(&actor, sockets.path(), Caller::Agent);
    let control = serve(&actor, sockets.path(), Caller::ControlPlane);
    let post = |body: &str| {
        format!(
            "POST /v1/console/preflight HTTP/1.0\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    // No body: the control socket answers without reading one.
    let (status, _) = raw(
        &control,
        "POST /v1/console/preflight HTTP/1.0\r\nContent-Length: 0\r\n\r\n",
    );
    assert!(status.starts_with("HTTP/1.1 404"), "{status}");
    let (status, _) = raw(&agent, "GET /v1/console/preflight HTTP/1.0\r\n\r\n");
    assert!(status.starts_with("HTTP/1.1 405"), "{status}");
    let (status, body) = raw(&agent, &post(r#"{"ok":false,"detail":null}"#));
    assert!(status.starts_with("HTTP/1.1 400"), "{status}");
    assert!(body.contains("invalid"), "{body}");
    let (status, _) = raw(&agent, &post(r#"{"ok":true,"detail":null,"more":1}"#));
    assert!(status.starts_with("HTTP/1.1 400"), "{status}");
    let (status, body) = raw(
        &agent,
        &post(r#"{"ok":false,"detail":"  gdm, the login screen, holds the display "}"#),
    );
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    assert_eq!(
        serde_json::from_str::<ConsolePreflight>(&body).unwrap(),
        held()
    );
}

fn has_console_vt(agent: &FakeContainer) -> bool {
    agent
        .spec
        .devices
        .iter()
        .any(|d| d.host == "/dev/tty8" && d.container == "/dev/tty8" && d.permissions == "rw")
}

/// RH-07 #407: the console VT is given with console mode, and kept once it has been on, so
/// the agent that replaces a console agent killed holding the VT can put it back. Nothing
/// else of console mode stays, and no capability or device rule comes with it.
#[test]
fn the_console_vt_is_kept_after_console_mode_is_turned_off() {
    let mut state = rootless();
    state.probe_output = PROBE_ROOTLESS.replace("dev snd\n", "dev snd\ndev tty8\n");
    state.host_devices.insert("/dev/tty8".to_string());
    let m = Machine::install(state);
    let actor = m.actor();
    let before = m.agent();
    assert!(!has_console_vt(&before), "never given before console mode");

    run(&actor, enable());
    let on = m.one_running_agent("console on");
    assert!(
        console_on(&on) && has_console_vt(&on),
        "{:?}",
        on.spec.devices
    );
    assert_eq!(m.inputs()["devices"]["console_vt"], true);
    assert_eq!(m.inputs()["console_vt_kept"], true);

    run(&actor, disable());
    let off = m.one_running_agent("console off");
    assert!(
        !console_on(&off) && has_console_vt(&off),
        "{:?}",
        off.spec.devices
    );
    assert!(off.spec.cap_add.is_empty() && off.spec.device_cgroup_rules.is_empty());
    assert!(i2c_devices(&off).is_empty() && !binds_logind(&off));
    let mut devices = off.spec.devices.clone();
    devices.retain(|d| d.host != "/dev/tty8");
    assert_eq!(devices, before.spec.devices);
    assert_eq!(m.inputs()["console_vt_kept"], true);
}

/// Whether the host has a sound device is read when console mode is turned on and
/// told to a revision-4 agent; an actor start never reads it, so a sound card that appears
/// during a live console session re-creates no agent until console mode is turned on again.
#[test]
fn host_sound_is_read_when_console_mode_is_turned_on_and_never_at_a_start() {
    let mut state = rootful();
    state.probe_output = PROBE_AMD.into();
    let m = Machine::install(state);
    let actor = m.actor();
    run(&actor, enable());
    let agent = m.one_running_agent("console on without sound");
    assert_eq!(told_sound(&agent), Some("0"));
    assert_eq!(m.inputs()["devices"]["host_sound"], false);

    m.engine
        .with_state(|s| s.probe_output = PROBE_AMD_SOUND.into());
    drop(actor);
    let actor = m.actor();
    resume(&actor).unwrap();
    assert_eq!(actor.recheck_on_start(), None);
    assert_eq!(
        m.agent().id,
        agent.id,
        "a start re-created the console agent"
    );
    assert_eq!(told_sound(&m.agent()), Some("0"));
    assert_eq!(m.inputs()["devices"]["host_sound"], false);

    // Turned off and on again, it is read.
    run(&actor, disable());
    run(&actor, enable());
    assert_eq!(
        told_sound(&m.one_running_agent("console on again")),
        Some("1")
    );
    assert_eq!(m.inputs()["devices"]["host_sound"], true);
}

/// #460: turning console mode on reads whether the host has udev's database and tells the
/// agent; an actor start never reads it, so a host whose answer changed (or a machine that
/// predates the fact) re-creates nothing until console mode is turned on again.
#[test]
fn udev_data_is_read_when_console_mode_is_turned_on_and_never_at_a_start() {
    let mut state = rootless();
    state.probe_output = PROBE_ROOTLESS.replace("end\n", "udev data\nend\n");
    let m = Machine::install(state);
    let actor = m.actor();
    run(&actor, enable());
    let agent = m.one_running_agent("console on");
    assert_eq!(
        agent
            .spec
            .env
            .get("QUASAR_HOST_UDEV_DATA")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(m.inputs()["devices"]["udev_data"], true);

    m.engine
        .with_state(|s| s.probe_output = PROBE_ROOTLESS.to_string());
    drop(actor);
    let actor = m.actor();
    resume(&actor).unwrap();
    assert_eq!(actor.recheck_on_start(), None);
    assert_eq!(m.agent().id, agent.id);
    assert_eq!(m.inputs()["devices"]["udev_data"], true);
}
