//! `reconfigure` on a combined or control-only machine (#386): the control plane's inputs
//! changed through a verified control-plane replacement on the same digest, then the node
//! agent's where it moves too. Against the in-memory engine (with a simulated database, so a
//! migration would show) and a temporary machine-state directory, observed through the
//! actor's reconfigure, status and resume, engine state, machine state and
//! `reconfigure.json`.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use quasar_recovery::actor::{Actor, ActorConfig, OperatorInputs, ReplaceTiming, TrustConfig};
use quasar_recovery::engine::{
    Behaviour, EngineError, FakeContainer, FakeDatabase, FakeEngine, FakeState, Fault, Image, When,
};
use quasar_recovery::journal::Phase;
use quasar_recovery::recipe::names;
use quasar_recovery::reconfigure::{ReconfigureRequest, Settled};
use quasar_recovery::seed::Outcome;
use quasar_recovery::socket::{MachineRole, Reason, State};
use quasar_recovery::trust::{Caller, SignaturePolicy};
use support::*;

const CONTROL_IMAGE: &str = "registry.example.invalid/quasar/quasar-control-plane@sha256:c0de000000000000000000000000000000000000000000000000000000000050";
const POSTGRES_IMAGE: &str = "docker.io/library/postgres@sha256:dd55000000000000000000000000000000000000000000000000000000000000";
const SCHEMA: i64 = 80;
const NEW_HTTP: u16 = 18080;
const NEW_TLS: u16 = 18443;
const PUBLIC: &str = "quasar.example.invalid";

fn image(reference: &str, id: u64, labels: &[(&str, &str)]) -> Image {
    Image {
        id: format!("sha256:{id:064x}"),
        repo_digests: vec![reference.into()],
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

fn host(env: BTreeMap<String, String>) -> FakeState {
    let mut state = seeded_host(env);
    state
        .registry
        .insert(AGENT_IMAGE.into(), agent_image(Some("2")));
    let schema = SCHEMA.to_string();
    state.registry.insert(
        CONTROL_IMAGE.into(),
        image(
            CONTROL_IMAGE,
            0x1d50,
            &[
                ("org.quasar.recipe", "2"),
                ("org.quasar.schema.version", &schema),
            ],
        ),
    );
    state
        .registry
        .insert(POSTGRES_IMAGE.into(), image(POSTGRES_IMAGE, 0x9090, &[]));
    for reference in [CONTROL_IMAGE, POSTGRES_IMAGE] {
        state.behaviour.insert(
            reference.into(),
            Behaviour {
                health: Some("healthy".into()),
                logs: "listening\n".into(),
                ..Default::default()
            },
        );
    }
    state.database = Some(FakeDatabase {
        schema_version: 0,
        dirty: false,
        rows: "rows".into(),
        size_bytes: 1_000_000,
    });
    state
}

fn combined_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("QUASAR_ROLE".to_string(), "combined".to_string()),
        ("QUASAR_HOME_ROOT".into(), HOME.into()),
        ("QUASAR_AGENT_IMAGE".into(), AGENT_IMAGE.into()),
        ("QUASAR_CONTROL_PLANE_IMAGE".into(), CONTROL_IMAGE.into()),
        ("QUASAR_POSTGRES_IMAGE".into(), POSTGRES_IMAGE.into()),
    ])
}

fn control_only_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("QUASAR_ROLE".to_string(), "control-only".to_string()),
        ("QUASAR_CONTROL_PLANE_IMAGE".into(), CONTROL_IMAGE.into()),
        ("QUASAR_POSTGRES_IMAGE".into(), POSTGRES_IMAGE.into()),
    ])
}

struct Machine {
    engine: Arc<FakeEngine>,
    dir: tempfile::TempDir,
    _sockets: tempfile::TempDir,
    actor_id: String,
    clock: Arc<AtomicU64>,
}

impl Machine {
    fn install(env: BTreeMap<String, String>) -> Machine {
        Machine::install_on(host(env))
    }

    /// A machine whose control-plane image declares recipe revision `recipe`.
    fn install_at(env: BTreeMap<String, String>, recipe: &str) -> Machine {
        let mut state = host(env);
        let schema = SCHEMA.to_string();
        state.registry.insert(
            CONTROL_IMAGE.into(),
            image(
                CONTROL_IMAGE,
                0x1d50,
                &[
                    ("org.quasar.recipe", recipe),
                    ("org.quasar.schema.version", &schema),
                ],
            ),
        );
        Machine::install_on(state)
    }

    fn install_on(state: FakeState) -> Machine {
        let engine = Arc::new(FakeEngine::new(state));
        let dir = tempfile::tempdir().unwrap();
        let created = seed(&engine, dir.path(), SEED_ID).step();
        assert!(matches!(created, Outcome::Created { .. }), "{created:?}");
        let actor_id = engine
            .state()
            .container_named(names::RECOVERY_ACTOR)
            .unwrap()
            .id
            .clone();
        let m = Machine {
            engine,
            dir,
            _sockets: tempfile::tempdir().unwrap(),
            actor_id,
            clock: Arc::new(AtomicU64::new(0)),
        };
        m.actor().resume().expect("the install");
        m
    }

    fn config(&self) -> ActorConfig {
        let mut config =
            ActorConfig::new(self.dir.path(), MachineRole::Gpu, OperatorInputs::default());
        config.self_container = Some(self.actor_id.clone());
        config.seed_container = Some(SEED_ID.into());
        let clock = self.clock.clone();
        config.now = Box::new(move || {
            let n = clock.fetch_add(1, Ordering::SeqCst);
            format!("2026-09-26T10:{:02}:{:02}Z", (n / 60) % 60, n % 60)
        });
        config.gpus_probe_backoff = Duration::ZERO;
        config.healthy_wait = Duration::from_millis(20);
        config.timing = ReplaceTiming {
            verify_timeout: Duration::from_millis(150),
            poll: Duration::from_millis(1),
            stop_grace: Duration::from_secs(1),
            retries: 1,
            retry_backoff: Duration::ZERO,
        };
        config.trust = TrustConfig {
            allowed_namespaces: vec!["registry.example.invalid/quasar".into()],
            signature: SignaturePolicy::default(),
        };
        config.machine_dir_host = Some(self.dir.path().display().to_string());
        config.free_space = Box::new(|_| Ok(212_000_000_000));
        config.socket_dir = self._sockets.path().join("run");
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

    fn named(&self, name: &str) -> Option<FakeContainer> {
        self.engine.state().container_named(name).cloned()
    }

    fn control_plane(&self) -> FakeContainer {
        self.named(names::CONTROL_PLANE).expect("a control plane")
    }

    fn agent(&self) -> FakeContainer {
        self.named(names::NODE_AGENT).expect("a node agent")
    }

    fn inputs(&self) -> serde_json::Value {
        let m: serde_json::Value =
            serde_json::from_slice(&std::fs::read(self.dir.path().join("machine.json")).unwrap())
                .unwrap();
        m["inputs"].clone()
    }

    fn record(&self) -> Option<serde_json::Value> {
        std::fs::read(self.dir.path().join("reconfigure.json"))
            .ok()
            .map(|b| serde_json::from_slice(&b).unwrap())
    }

    fn settled(&self) -> String {
        self.record()
            .and_then(|r| r["outcome"]["settled"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "unsettled".into())
    }

    fn journal(&self, id: &str) -> serde_json::Value {
        let path = self.dir.path().join("journal").join(format!("{id}.json"));
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    /// The machine's control planes that run: there is always exactly one after a settle.
    fn running_control_planes(&self) -> Vec<String> {
        self.engine
            .state()
            .containers
            .values()
            .filter(|c| {
                c.spec
                    .labels
                    .get("io.quasar.platform-service")
                    .map(String::as_str)
                    == Some("control-plane")
                    && c.status == "running"
            })
            .map(|c| c.spec.name.clone())
            .collect()
    }

    /// Postgres and the recovery actor: never replaced by a reconfigure.
    fn untouchables(&self) -> (String, String) {
        (
            self.named(names::POSTGRES).expect("postgres").id,
            self.named(names::RECOVERY_ACTOR).expect("the actor").id,
        )
    }

    /// The database was not migrated, dumped or run under by an older control plane.
    fn never_a_migration(&self, at: &str) {
        let s = self.engine.state();
        assert_eq!(s.database.unwrap().schema_version, SCHEMA, "{at}");
        assert!(s.older_control_planes_started.is_empty(), "{at}");
        assert!(self.actor().status().dumps.is_empty(), "{at}: no dump");
    }
}

fn changes(pairs: &[(&str, &str)]) -> ReconfigureRequest {
    ReconfigureRequest {
        changes: pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        dry_run: false,
    }
}

fn dry(pairs: &[(&str, &str)]) -> ReconfigureRequest {
    ReconfigureRequest {
        dry_run: true,
        ..changes(pairs)
    }
}

fn ports() -> Vec<(&'static str, String)> {
    vec![
        ("QUASAR_PUBLIC_HOST", PUBLIC.to_string()),
        ("QUASAR_TLS_HOSTS", "play.example.invalid,192.0.2.10".into()),
        ("QUASAR_HTTP_PORT", NEW_HTTP.to_string()),
        ("QUASAR_TLS_PORT", NEW_TLS.to_string()),
    ]
}

fn ports_request() -> ReconfigureRequest {
    let owned = ports();
    let pairs: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    changes(&pairs)
}

fn env(c: &FakeContainer, key: &str) -> String {
    c.spec.env.get(key).cloned().unwrap_or_default()
}

fn host_ports(c: &FakeContainer) -> Vec<u16> {
    c.spec.ports.iter().map(|p| p.host_port).collect()
}

fn run(
    actor: &Arc<Actor>,
    req: ReconfigureRequest,
) -> (String, quasar_recovery::socket::AttemptResult) {
    let id = actor
        .reconfigure(req)
        .expect("admitted")
        .request_id
        .expect("a replacement");
    actor.wait_attempt();
    let result = actor.status_for(Some(&id)).result.expect("journalled");
    (id, result)
}

// ----- the replacement -----

#[test]
fn a_combined_hosts_public_host_and_ports_replace_the_control_plane_then_its_agent() {
    let m = Machine::install(combined_env());
    let actor = m.actor();
    let (old_cp, old_agent) = (m.control_plane(), m.agent());
    let untouchables = m.untouchables();
    assert_eq!(host_ports(&old_cp), vec![8080, 8443]);

    let owned = ports();
    let pairs: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let plan = actor.reconfigure(dry(&pairs)).expect("planned");
    assert_eq!(
        plan.replaced,
        vec!["control-plane", "node-agent"],
        "the control plane first"
    );
    assert!(plan.request_id.is_none());
    let notes = plan.notes.join("\n");
    for said in [
        "ends this host's sessions",
        "enrollment string",
        "re-issued",
        "restarts the console",
    ] {
        assert!(notes.contains(said), "{said:?} in {notes}");
    }
    assert_eq!(m.control_plane().id, old_cp.id, "a dry run changes nothing");
    assert!(m.record().is_none());

    let (id, result) = run(&actor, ports_request());
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    let steps: Vec<String> = m.journal(&id)["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(steps, vec!["control-plane", "node-agent"]);

    let (cp, agent) = (m.control_plane(), m.agent());
    assert_ne!(cp.id, old_cp.id);
    assert_eq!(cp.spec.image, old_cp.spec.image, "the same digest");
    assert_eq!(host_ports(&cp), vec![NEW_HTTP, NEW_TLS]);
    assert_eq!(env(&cp, "QUASAR_PUBLIC_HOST"), PUBLIC);
    assert_eq!(
        env(&cp, "QUASAR_TLS_HOSTS"),
        "play.example.invalid,192.0.2.10"
    );
    assert_eq!(env(&cp, "QUASAR_TLS_REDIRECT_PORT"), NEW_TLS.to_string());
    assert_ne!(agent.id, old_agent.id);
    assert_eq!(agent.spec.image, old_agent.spec.image);
    assert_eq!(
        env(&agent, "CONTROL_PLANE_URL"),
        format!("ws://127.0.0.1:{NEW_HTTP}"),
        "the agent dials the control plane's new port"
    );
    let inputs = m.inputs();
    assert_eq!(inputs["control"]["http_port"], NEW_HTTP);
    assert_eq!(inputs["control"]["tls_port"], NEW_TLS);
    assert_eq!(inputs["control"]["public_host"], PUBLIC);
    assert_eq!(m.settled(), "applied");
    assert_eq!(
        m.untouchables(),
        untouchables,
        "Postgres and the actor are never replaced"
    );
    assert!(m.named("quasar-control-plane.kept").is_none());
    assert!(m.named("quasar-node-agent.kept").is_none());
    assert_eq!(m.running_control_planes(), vec![names::CONTROL_PLANE]);
    m.never_a_migration("ports");
}

#[test]
fn hsts_max_age_reaches_the_control_plane_of_a_revision_4_image_and_bad_values_are_refused() {
    let m = Machine::install_at(combined_env(), "4");
    let actor = m.actor();
    assert_eq!(env(&m.control_plane(), "QUASAR_HSTS_MAX_AGE"), "");
    let agent = m.agent().id;
    for bad in ["-1", "1.5", "1y", "2147483648"] {
        let refused = actor
            .reconfigure(changes(&[("QUASAR_HSTS_MAX_AGE", bad)]))
            .expect_err(bad);
        assert_eq!(refused.reason, Reason::Invalid, "{bad}");
        assert!(
            refused.message.contains("QUASAR_HSTS_MAX_AGE"),
            "{bad}: {}",
            refused.message
        );
    }
    assert_eq!(
        env(&m.control_plane(), "QUASAR_HSTS_MAX_AGE"),
        "",
        "nothing changed"
    );
    let (_, result) = run(&actor, changes(&[("QUASAR_HSTS_MAX_AGE", "86400")]));
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(env(&m.control_plane(), "QUASAR_HSTS_MAX_AGE"), "86400");
    assert_eq!(m.inputs()["control"]["hsts_max_age"], "86400");
    assert_eq!(m.agent().id, agent, "the agent renders none of it");
    let (_, result) = run(&actor, changes(&[("QUASAR_HSTS_MAX_AGE", "")]));
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(env(&m.control_plane(), "QUASAR_HSTS_MAX_AGE"), "");
}

/// A revision-2 image renders no `QUASAR_HSTS_MAX_AGE`: setting it would look applied and do nothing.
#[test]
fn hsts_max_age_is_refused_on_a_control_plane_image_older_than_revision_4() {
    let m = Machine::install(combined_env());
    let refused = m
        .actor()
        .reconfigure(changes(&[("QUASAR_HSTS_MAX_AGE", "86400")]))
        .expect_err("revision 2");
    assert_eq!(refused.reason, Reason::Invalid);
    assert!(
        refused.message.contains("revision 4"),
        "{}",
        refused.message
    );
}

#[test]
fn the_play_document_switch_needs_a_revision_5_control_plane_and_a_boolean() {
    let m = Machine::install_at(combined_env(), "5");
    let actor = m.actor();
    assert_eq!(env(&m.control_plane(), "QUASAR_PLAY_DOCUMENT"), "");
    let refused = actor
        .reconfigure(changes(&[("QUASAR_PLAY_DOCUMENT", "off")]))
        .expect_err("not a boolean");
    assert_eq!(refused.reason, Reason::Invalid);
    assert!(
        refused.message.contains("QUASAR_PLAY_DOCUMENT"),
        "{}",
        refused.message
    );
    let (_, result) = run(&actor, changes(&[("QUASAR_PLAY_DOCUMENT", "false")]));
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(env(&m.control_plane(), "QUASAR_PLAY_DOCUMENT"), "false");
    assert_eq!(m.inputs()["control"]["play_document"], "false");
    let (_, result) = run(&actor, changes(&[("QUASAR_PLAY_DOCUMENT", "")]));
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(env(&m.control_plane(), "QUASAR_PLAY_DOCUMENT"), "");

    // Revision 4 takes HSTS and not this.
    let older = Machine::install_at(combined_env(), "4");
    let refused = older
        .actor()
        .reconfigure(changes(&[("QUASAR_PLAY_DOCUMENT", "false")]))
        .expect_err("revision 4");
    assert!(
        refused.message.contains("revision 5"),
        "{}",
        refused.message
    );
}

#[test]
fn the_agent_register_window_needs_a_revision_6_control_plane_and_5_to_30_seconds() {
    let m = Machine::install_at(combined_env(), "6");
    let actor = m.actor();
    assert_eq!(
        env(&m.control_plane(), "QUASAR_AGENT_REGISTER_TIMEOUT_S"),
        ""
    );
    // Never unbounded or below the default.
    for bad in ["0", "4", "31", "10s"] {
        let refused = actor
            .reconfigure(changes(&[("QUASAR_AGENT_REGISTER_TIMEOUT_S", bad)]))
            .expect_err(bad);
        assert_eq!(refused.reason, Reason::Invalid);
        assert!(
            refused.message.contains("QUASAR_AGENT_REGISTER_TIMEOUT_S"),
            "{}",
            refused.message
        );
    }
    let (_, result) = run(
        &actor,
        changes(&[("QUASAR_AGENT_REGISTER_TIMEOUT_S", "11")]),
    );
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(
        env(&m.control_plane(), "QUASAR_AGENT_REGISTER_TIMEOUT_S"),
        "11"
    );
    assert_eq!(m.inputs()["control"]["agent_register_timeout_s"], "11");
    let (_, result) = run(&actor, changes(&[("QUASAR_AGENT_REGISTER_TIMEOUT_S", "")]));
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(
        env(&m.control_plane(), "QUASAR_AGENT_REGISTER_TIMEOUT_S"),
        ""
    );

    let older = Machine::install_at(combined_env(), "5");
    let refused = older
        .actor()
        .reconfigure(changes(&[("QUASAR_AGENT_REGISTER_TIMEOUT_S", "11")]))
        .expect_err("revision 5");
    assert!(
        refused.message.contains("revision 6"),
        "{}",
        refused.message
    );
}

#[test]
fn a_combined_hosts_home_root_moves_the_control_plane_and_the_agent() {
    let m = Machine::install(combined_env());
    let actor = m.actor();
    let (_, result) = run(
        &actor,
        changes(&[("QUASAR_HOME_ROOT", "/mnt/quasar/homes")]),
    );
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(
        env(&m.control_plane(), "QUASAR_HOME_ROOT"),
        "/mnt/quasar/homes"
    );
    assert_eq!(env(&m.agent(), "QUASAR_HOME_ROOT"), "/mnt/quasar/homes");
    assert_eq!(m.inputs()["home_root"], "/mnt/quasar/homes");
    assert_eq!(m.settled(), "applied");
}

#[test]
fn release_trust_and_proxies_move_only_the_control_plane_and_a_signature_mode_is_only_recorded() {
    let m = Machine::install(combined_env());
    let actor = m.actor();
    let agent = m.agent().id;
    let plan = actor
        .reconfigure(dry(&[
            (
                "QUASAR_UPDATER_ALLOWED_NAMESPACES",
                "registry.example.invalid/quasar,registry.example.invalid/test",
            ),
            (
                "QUASAR_PLATFORM_INSECURE_REGISTRIES",
                "registry.example.invalid:5000",
            ),
            ("QUASAR_TRUSTED_PROXIES", "172.18.0.0/16"),
        ]))
        .unwrap();
    assert_eq!(plan.replaced, vec!["control-plane"]);
    assert!(
        !plan.notes.join(" ").contains("sessions."),
        "no agent is re-created: {:?}",
        plan.notes
    );
    let (_, result) = run(
        &actor,
        changes(&[
            (
                "QUASAR_UPDATER_ALLOWED_NAMESPACES",
                "registry.example.invalid/quasar,registry.example.invalid/test",
            ),
            (
                "QUASAR_PLATFORM_INSECURE_REGISTRIES",
                "registry.example.invalid:5000",
            ),
            ("QUASAR_TRUSTED_PROXIES", "172.18.0.0/16"),
        ]),
    );
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    let cp = m.control_plane();
    assert_eq!(env(&cp, "QUASAR_TRUSTED_PROXIES"), "172.18.0.0/16");
    assert_eq!(
        env(&cp, "QUASAR_PLATFORM_INSECURE_REGISTRIES"),
        "registry.example.invalid:5000"
    );
    assert_eq!(m.agent().id, agent, "the agent renders none of these");
    // The actor admits under machine state's trust from the next request on.
    let trusted = actor.trust().unwrap().allowed_namespaces;
    assert!(
        trusted
            .iter()
            .any(|n| n.contains("registry.example.invalid/test")),
        "{trusted:?}"
    );

    let before = m.control_plane().id;
    let plan = actor
        .reconfigure(changes(&[("QUASAR_UPDATER_SIGNATURE_MODE", "verify")]))
        .unwrap();
    assert!(plan.replaced.is_empty() && plan.request_id.is_none());
    assert_eq!(m.inputs()["trust"]["signature_mode"], "verify");
    assert_eq!(m.control_plane().id, before);
}

#[test]
fn a_control_only_machine_takes_every_control_plane_input_and_no_home_root() {
    let m = Machine::install(control_only_env());
    assert!(m.named(names::NODE_AGENT).is_none());
    let actor = m.actor();
    let (_, result) = run(
        &actor,
        changes(&[
            ("QUASAR_PUBLIC_HOST", PUBLIC),
            ("QUASAR_TLS_PORT", "18443"),
            ("QUASAR_HTTP_PORT", "18080"),
            ("QUASAR_TRUSTED_PROXIES", "10.0.0.1"),
            (
                "QUASAR_UPDATER_ALLOWED_NAMESPACES",
                "registry.example.invalid/quasar",
            ),
        ]),
    );
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(host_ports(&m.control_plane()), vec![NEW_HTTP, NEW_TLS]);
    assert_eq!(m.settled(), "applied");
    assert!(m.named(names::NODE_AGENT).is_none(), "no agent appears");

    let before = m.inputs();
    for (key, value) in [
        ("QUASAR_HOME_ROOT", "/mnt/quasar/homes"),
        ("QUASAR_TEMPLATE_ROOT", "/mnt/quasar/templates"),
        ("QUASAR_APP_PUID", "99"),
        ("QUASAR_APP_PGID", "100"),
        ("QUASAR_CONTAINER_NETWORK", "bridge"),
        ("QUASAR_APP_MOUNT_ALLOW", "/mnt/games"),
    ] {
        let refused = actor
            .reconfigure(changes(&[(key, value)]))
            .expect_err("no agent to act on it");
        assert_eq!(refused.reason, Reason::Invalid, "{key}");
        assert!(
            refused.message.contains("control-only"),
            "{key}: {}",
            refused.message
        );
    }
    assert_eq!(m.inputs(), before, "nothing was recorded");
    m.never_a_migration("control-only");
}

#[test]
fn agent_variables_from_the_seed_reach_the_agent_and_a_reconfigure_moves_only_the_agent() {
    let mut seed = combined_env();
    seed.insert("QUASAR_APP_MOUNT_ALLOW".into(), "/mnt/games".into());
    let m = Machine::install(seed);
    assert_eq!(env(&m.agent(), "QUASAR_APP_MOUNT_ALLOW"), "/mnt/games");
    assert_eq!(
        m.inputs()["agent_variables"]["QUASAR_APP_MOUNT_ALLOW"],
        "/mnt/games"
    );
    assert!(
        env(&m.control_plane(), "QUASAR_APP_MOUNT_ALLOW").is_empty(),
        "the control plane is not given agent variables"
    );

    let actor = m.actor();
    let control_plane = m.control_plane().id;
    let plan = actor
        .reconfigure(dry(&[
            ("QUASAR_APP_MOUNT_ALLOW", "/mnt/games,/srv/media:rw"),
            ("QUASAR_ENCODER", "va"),
        ]))
        .unwrap();
    assert_eq!(plan.replaced, vec!["node-agent"]);
    assert_eq!(
        plan.changed,
        vec!["QUASAR_APP_MOUNT_ALLOW", "QUASAR_ENCODER"]
    );
    let (_, result) = run(
        &actor,
        changes(&[
            ("QUASAR_APP_MOUNT_ALLOW", "/mnt/games,/srv/media:rw"),
            ("QUASAR_ENCODER", "va"),
        ]),
    );
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    let agent = m.agent();
    assert_eq!(
        env(&agent, "QUASAR_APP_MOUNT_ALLOW"),
        "/mnt/games,/srv/media:rw"
    );
    assert_eq!(
        env(&agent, "QUASAR_ENCODER"),
        "va",
        "over the recipe default"
    );
    assert_eq!(m.control_plane().id, control_plane);
    assert_eq!(m.settled(), "applied");

    let (_, result) = run(&actor, changes(&[("QUASAR_APP_MOUNT_ALLOW", "")]));
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert!(!m.agent().spec.env.contains_key("QUASAR_APP_MOUNT_ALLOW"));
    assert!(m.inputs()["agent_variables"]
        .get("QUASAR_APP_MOUNT_ALLOW")
        .is_none());
    m.never_a_migration("agent variables");
}

/// #1667: a machine state carrying an agent variable this actor does not know (a later
/// release's, the revert case) applies without it, keeps it in the state, can have it unset
/// by a reconfigure, and still refuses to be given a new unknown one.
#[test]
fn an_unknown_agent_variable_in_the_state_is_skipped_and_can_be_unset() {
    let m = Machine::install(combined_env());
    let fixture: serde_json::Value =
        serde_json::from_slice(
            &std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
                "../../../testdata/recovery/recipes/machine-state-unknown-agent-variable.json",
            ))
            .unwrap(),
        )
        .unwrap();
    let path = m.dir.path().join("machine.json");
    let mut machine: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    machine["inputs"]["agent_variables"] = fixture["agent_variables"].clone();
    std::fs::write(&path, serde_json::to_vec(&machine).unwrap()).unwrap();

    let actor = m.actor();
    let (_, result) = run(&actor, changes(&[("QUASAR_ENCODER", "va")]));
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    let agent = m.agent();
    assert_eq!(env(&agent, "QUASAR_ABR_MODE"), "protective");
    assert!(!agent.spec.env.keys().any(|k| k.contains("LATER_RELEASE")));
    assert_eq!(
        m.inputs()["agent_variables"]["QUASAR_FROM_A_LATER_RELEASE"],
        "1"
    );

    let refused = actor
        .reconfigure(changes(&[("QUASAR_NEW_UNKNOWN", "1")]))
        .expect_err("a new unknown variable");
    assert!(
        refused.message.contains("QUASAR_NEW_UNKNOWN"),
        "{}",
        refused.message
    );

    // Unsetting a variable the agent never saw changes nothing it runs: no replacement.
    let plan = actor
        .reconfigure(changes(&[
            ("QUASAR_FROM_A_LATER_RELEASE", ""),
            ("QUASAR_ALSO_FROM_A_LATER_RELEASE", ""),
        ]))
        .expect("admitted");
    assert!(
        plan.request_id.is_none() && plan.replaced.is_empty(),
        "{plan:?}"
    );
    let vars = m.inputs()["agent_variables"].clone();
    assert_eq!(
        vars,
        serde_json::json!({"QUASAR_ABR_MODE": "protective", "QUASAR_ENCODER": "va"})
    );
    m.never_a_migration("agent variables");
}

#[test]
fn the_rtp_mtu_is_an_agent_variable_a_reconfigure_sets() {
    let m = Machine::install(combined_env());
    assert!(
        env(&m.agent(), "QUASAR_RTP_MTU").is_empty(),
        "unset by default: the agent uses 1200"
    );
    let actor = m.actor();
    let (_, result) = run(&actor, changes(&[("QUASAR_RTP_MTU", "1400")]));
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(env(&m.agent(), "QUASAR_RTP_MTU"), "1400");
    m.never_a_migration("agent variables");
}

#[test]
fn the_webtransport_port_and_per_source_cap_are_agent_variables_a_reconfigure_sets() {
    let m = Machine::install(combined_env());
    for name in ["QUASAR_WT_PORT", "QUASAR_WT_UNAUTH_PER_SOURCE"] {
        assert!(
            env(&m.agent(), name).is_empty(),
            "{name} unset by default: the agent uses its own"
        );
    }
    let actor = m.actor();
    let (_, result) = run(
        &actor,
        changes(&[
            ("QUASAR_WT_PORT", "4440"),
            ("QUASAR_WT_UNAUTH_PER_SOURCE", "0"),
        ]),
    );
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(env(&m.agent(), "QUASAR_WT_PORT"), "4440");
    assert_eq!(env(&m.agent(), "QUASAR_WT_UNAUTH_PER_SOURCE"), "0");
    m.never_a_migration("agent variables");
}

#[test]
fn the_vulkan_encode_ring_is_an_agent_variable_a_reconfigure_sets() {
    let m = Machine::install(combined_env());
    assert!(env(&m.agent(), "QUASAR_VULKAN_RING").is_empty());
    let actor = m.actor();
    let (_, result) = run(&actor, changes(&[("QUASAR_VULKAN_RING", "4")]));
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(env(&m.agent(), "QUASAR_VULKAN_RING"), "4");
    m.never_a_migration("agent variables");
}

#[test]
fn a_setting_the_install_owns_or_a_misspelt_one_is_not_an_agent_variable() {
    let m = Machine::install(combined_env());
    let actor = m.actor();
    let before = m.inputs();
    for key in [
        "QUASAR_RENDER_NODE",
        "QUASAR_ENROLLMENT_FILE",
        "QUASAR_RECOVERY_SOCKET",
        "QUASAR_HEALTH_ADDR",
        "QUASAR_APP_MOUNT_ALOW",
    ] {
        let refused = actor.reconfigure(changes(&[(key, "x")])).expect_err(key);
        assert_eq!(refused.reason, Reason::Invalid, "{key}");
        assert!(
            refused.message.contains("Agent variables"),
            "{key}: {}",
            refused.message
        );
    }
    assert_eq!(m.inputs(), before);
    assert!(m.record().is_none());
}

// ----- what a reconfigure never does -----

#[test]
fn the_database_and_the_node_name_are_refused_naming_the_reinstall() {
    for env in [combined_env(), control_only_env()] {
        let m = Machine::install(env);
        let actor = m.actor();
        let before = m.inputs();
        for (key, value, says) in [
            (
                "QUASAR_DATABASE_HOST",
                "db.example.invalid",
                "database mode",
            ),
            ("QUASAR_DATABASE_PASSWORD", "x", "database mode"),
            ("QUASAR_NODE_NAME", "another", "identity"),
            ("QUASAR_POSTGRES_IMAGE", POSTGRES_IMAGE, "update"),
            ("QUASAR_CONTROL_PLANE_IMAGE", CONTROL_IMAGE, "update"),
        ] {
            let refused = actor.reconfigure(changes(&[(key, value)])).expect_err(key);
            assert_eq!(refused.reason, Reason::Invalid, "{key}");
            assert!(refused.message.contains(says), "{key}: {}", refused.message);
            if says != "update" {
                assert!(
                    refused.message.contains("reinstall"),
                    "{key}: {}",
                    refused.message
                );
            }
            assert!(refused.message.contains("nothing was changed"), "{key}");
        }
        assert_eq!(m.inputs(), before);
        assert!(m.record().is_none());
    }
}

#[test]
fn a_restore_holding_the_database_refuses_a_control_plane_reconfigure() {
    let m = Machine::install(combined_env());
    quasar_recovery::database::store_hold(
        m.dir.path(),
        &quasar_recovery::database::Hold {
            format: 1,
            reason: quasar_recovery::database::HoldReason::RestoreIncomplete,
            since: NOW.into(),
            request_id: None,
        },
    )
    .unwrap();
    let refused = m
        .actor()
        .reconfigure(changes(&[("QUASAR_TLS_PORT", "18443")]))
        .expect_err("held");
    assert!(
        refused.message.contains("restore holds"),
        "{}",
        refused.message
    );
    assert_eq!(m.inputs()["control"]["tls_port"], 8443);
}

#[test]
fn a_control_plane_on_another_image_than_recorded_is_not_reconfigured() {
    let m = Machine::install(combined_env());
    let other = "registry.example.invalid/quasar/quasar-control-plane@sha256:c0de000000000000000000000000000000000000000000000000000000000051";
    m.engine.with_state(|s| {
        let cp = s
            .containers
            .values_mut()
            .find(|c| c.spec.name == names::CONTROL_PLANE)
            .unwrap();
        cp.spec.image = other.into();
    });
    let refused = m
        .actor()
        .reconfigure(changes(&[("QUASAR_TLS_PORT", "18443")]))
        .expect_err("not the recorded image");
    assert!(
        refused.message.contains("keeps a service's image"),
        "{}",
        refused.message
    );
    assert!(m.record().is_none());
}

// ----- a control plane that does not verify -----

#[test]
fn a_control_plane_that_never_starts_on_a_taken_port_is_restored_with_the_old_inputs() {
    let m = Machine::install(combined_env());
    let actor = m.actor();
    let (old_cp, old_agent) = (m.control_plane(), m.agent());
    m.engine.with_state(|s| {
        s.ports_in_use.insert(NEW_HTTP);
    });
    let (_, result) = run(&actor, ports_request());
    assert_eq!(result.state, State::Failed);
    assert_eq!(
        result.reason,
        Some(Reason::NeverStarted),
        "{}",
        result.output
    );
    assert!(result.restored, "{}", result.output);
    assert!(
        result.output.contains("port is already allocated"),
        "{}",
        result.output
    );

    let cp = m.control_plane();
    assert_eq!(cp.id, old_cp.id, "the kept control plane is back");
    assert_eq!(cp.status, "running");
    assert_eq!(host_ports(&cp), vec![8080, 8443]);
    assert_eq!(m.agent().id, old_agent.id, "the agent was never touched");
    assert_eq!(
        m.inputs()["control"]["http_port"],
        8080,
        "the old inputs are back"
    );
    assert!(m.inputs()["control"]["public_host"].is_null());
    let record = m.record().unwrap();
    assert_eq!(record["outcome"]["settled"], "put_back");
    assert_eq!(record["outcome"]["reason"], "never_started");
    assert_eq!(record["outcome"]["restored"], true);
    assert_eq!(m.running_control_planes(), vec![names::CONTROL_PLANE]);

    // The port freed, the same reconfigure goes through.
    m.engine.with_state(|s| s.ports_in_use.clear());
    let (_, result) = run(&actor, ports_request());
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(m.settled(), "applied");
}

#[test]
fn a_control_plane_that_reports_unhealthy_is_restored_with_the_old_inputs() {
    let m = Machine::install(control_only_env());
    let actor = m.actor();
    let old = m.control_plane();
    m.engine.with_state(|s| {
        s.behaviour.get_mut(CONTROL_IMAGE).unwrap().health = Some("unhealthy".into());
    });
    let (_, result) = run(&actor, changes(&[("QUASAR_TLS_PORT", "18443")]));
    assert_eq!(result.state, State::Failed);
    assert_eq!(result.reason, Some(Reason::Unhealthy));
    assert!(result.restored);
    assert_eq!(m.control_plane().id, old.id);
    assert_eq!(m.inputs()["control"]["tls_port"], 8443);
    assert_eq!(m.settled(), "put_back");
    assert_eq!(m.running_control_planes(), vec![names::CONTROL_PLANE]);
}

#[test]
fn an_agent_that_does_not_verify_after_the_control_plane_did_is_partial_and_a_rerun_catches_it_up()
{
    let m = Machine::install(combined_env());
    let actor = m.actor();
    let old_agent = m.agent();
    m.engine.with_state(|s| {
        s.behaviour.insert(
            AGENT_IMAGE.into(),
            Behaviour {
                health: Some("unhealthy".into()),
                ..Default::default()
            },
        );
    });
    let (_, result) = run(&actor, changes(&[("QUASAR_HTTP_PORT", "18080")]));
    assert_eq!(result.state, State::Failed);
    assert!(result.restored);
    assert!(
        result.output.contains("control-plane") && result.output.contains("stays"),
        "the output says the verified control plane stays: {}",
        result.output
    );
    assert_eq!(
        host_ports(&m.control_plane())[0],
        NEW_HTTP,
        "the control plane verified"
    );
    assert_eq!(m.agent().id, old_agent.id, "the agent was put back");
    assert_eq!(
        m.inputs()["control"]["http_port"],
        NEW_HTTP,
        "what the control plane runs"
    );
    let record = m.record().unwrap();
    assert_eq!(record["outcome"]["settled"], "partial");
    assert_eq!(
        record["outcome"]["behind"],
        serde_json::json!(["node-agent"])
    );

    // A catch-up that fails again is put back to inputs its agent still does not run, and
    // stays behind for the next.
    let (_, result) = run(&actor, changes(&[("QUASAR_HTTP_PORT", "18080")]));
    assert_eq!(result.state, State::Failed);
    let record = m.record().unwrap();
    assert_eq!(record["outcome"]["settled"], "put_back");
    assert_eq!(
        record["outcome"]["behind"],
        serde_json::json!(["node-agent"])
    );
    assert_eq!(m.inputs()["control"]["http_port"], NEW_HTTP);

    m.engine.with_state(|s| {
        s.behaviour.remove(AGENT_IMAGE);
    });
    let plan = actor
        .reconfigure(dry(&[("QUASAR_HTTP_PORT", "18080")]))
        .unwrap();
    assert!(plan.changed.is_empty(), "the value is already in force");
    assert_eq!(plan.replaced, vec!["node-agent"], "the agent left behind");
    let (_, result) = run(&actor, changes(&[("QUASAR_HTTP_PORT", "18080")]));
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(
        env(&m.agent(), "CONTROL_PLANE_URL"),
        format!("ws://127.0.0.1:{NEW_HTTP}")
    );
    assert_eq!(m.settled(), "applied");
    let plan = actor
        .reconfigure(dry(&[("QUASAR_HTTP_PORT", "18080")]))
        .unwrap();
    assert!(plan.replaced.is_empty(), "nothing left behind: {plan:?}");
}

/// Setting a value back while the agent is behind on it moves only what does not run it:
/// the agent left on the old port already runs the old port again.
#[test]
fn a_service_already_on_the_new_inputs_is_not_re_created() {
    let m = Machine::install(combined_env());
    let actor = m.actor();
    let old_agent = m.agent().id;
    m.engine.with_state(|s| {
        s.behaviour.insert(
            AGENT_IMAGE.into(),
            Behaviour {
                health: Some("unhealthy".into()),
                ..Default::default()
            },
        );
    });
    run(&actor, changes(&[("QUASAR_HTTP_PORT", "18080")]));
    assert_eq!(m.settled(), "partial");
    m.engine.with_state(|s| {
        s.behaviour.remove(AGENT_IMAGE);
    });

    let plan = actor
        .reconfigure(dry(&[("QUASAR_HTTP_PORT", "8080")]))
        .unwrap();
    assert_eq!(
        plan.replaced,
        vec!["control-plane"],
        "the agent already runs 8080"
    );
    assert!(
        !plan.notes.join(" ").contains("sessions."),
        "no session ends: {:?}",
        plan.notes
    );
    let (_, result) = run(&actor, changes(&[("QUASAR_HTTP_PORT", "8080")]));
    assert_eq!(result.state, State::Succeeded, "{}", result.output);
    assert_eq!(m.agent().id, old_agent, "the agent was not re-created");
    assert_eq!(host_ports(&m.control_plane())[0], 8080);
    let record = m.record().unwrap();
    assert_eq!(record["outcome"]["settled"], "applied");
    assert!(record["outcome"].get("behind").is_none(), "{record}");
}

/// Two operators, one after the other: B's reconfigure arrives while A's worker is still
/// settling A. B waits for it, so A's settle cannot write A's record and inputs over B's.
#[test]
fn a_reconfigure_waits_for_the_previous_ones_settle_and_is_not_overwritten_by_it() {
    use std::sync::{Condvar, Mutex};
    #[derive(Default)]
    struct Hold {
        watch: Option<std::path::PathBuf>,
        holding: bool,
        released: bool,
        used: bool,
    }
    let m = Machine::install(combined_env());
    let hold = Arc::new((Mutex::new(Hold::default()), Condvar::new()));
    let clock = hold.clone();
    // The first clock read after A's journal is terminal is A's worker settling A: it is
    // held there until the test releases it.
    let actor = m.actor_with(move |c| {
        c.now = Box::new(move || {
            let (lock, cv) = &*clock;
            let mut h = lock.lock().unwrap();
            // Any finished journal: the machine has none before A's.
            let terminal = h.watch.as_ref().is_some_and(|dir| {
                std::fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|e| {
                        std::fs::read(e.path())
                            .ok()
                            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                            .is_some_and(|j| !j["result"]["finished_at"].is_null())
                    })
            });
            if terminal && !h.used {
                h.used = true;
                h.holding = true;
                cv.notify_all();
                while !h.released {
                    h = cv.wait(h).unwrap();
                }
            }
            NOW.to_string()
        });
    });
    hold.0.lock().unwrap().watch = Some(m.dir.path().join("journal"));
    actor
        .reconfigure(changes(&[("QUASAR_TLS_PORT", "18443")]))
        .unwrap()
        .request_id
        .unwrap();
    {
        let (lock, cv) = &*hold;
        let mut h = lock.lock().unwrap();
        while !h.holding {
            h = cv.wait(h).unwrap();
        }
    }

    let second = actor.clone();
    let b_thread = std::thread::spawn(move || {
        second.reconfigure(changes(&[("QUASAR_TRUSTED_PROXIES", "10.0.0.1")]))
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(!b_thread.is_finished(), "B waits for A's settle");
    {
        let (lock, cv) = &*hold;
        lock.lock().unwrap().released = true;
        cv.notify_all();
    }
    let b = b_thread
        .join()
        .unwrap()
        .expect("B admitted")
        .request_id
        .expect("B replaces the control plane");
    actor.wait_attempt();

    assert_eq!(
        actor.status_for(Some(&b)).result.unwrap().state,
        State::Succeeded
    );
    let record = m.record().unwrap();
    assert_eq!(record["request_id"], b.as_str(), "B's record, not A's");
    assert_eq!(record["outcome"]["settled"], "applied");
    let inputs = m.inputs();
    assert_eq!(inputs["control"]["tls_port"], NEW_TLS, "A's change");
    assert_eq!(
        inputs["control"]["trusted_proxies"], "10.0.0.1",
        "B's change"
    );
    let cp = m.control_plane();
    assert_eq!(env(&cp, "QUASAR_TRUSTED_PROXIES"), "10.0.0.1");
    assert_eq!(host_ports(&cp)[1], NEW_TLS);
}

// ----- a kill or an engine restart at every phase -----

/// Every phase `advance` commits; `admitted` is committed at admission, before any.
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

/// The actor dies right after `component` commits `phase`, optionally the engine restarts
/// too, and the next start settles the reconfigure: one running control plane, a terminal
/// attempt, a settled record, and machine inputs matching what runs.
fn crash_then_settle(
    component: &'static str,
    phase: Phase,
    daemon_restart: bool,
    fail_cp: bool,
) -> String {
    let at = format!("{component} {phase:?} daemon_restart={daemon_restart} fail_cp={fail_cp}");
    let m = Machine::install(combined_env());
    let untouchables = m.untouchables();
    if fail_cp {
        m.engine.with_state(|s| {
            s.behaviour.get_mut(CONTROL_IMAGE).unwrap().health = Some("unhealthy".into());
        });
    }
    let actor = m.actor_with(|c| {
        c.crash_after = Some(Box::new(move |name, p| name == component && p == phase));
    });
    let id = actor
        .reconfigure(ports_request())
        .expect("admitted")
        .request_id
        .unwrap();
    actor.wait_attempt();
    drop(actor);
    if daemon_restart {
        m.engine.restart_daemon();
    }
    m.actor().resume().unwrap_or_else(|e| panic!("{at}: {e}"));

    let result = m.actor().status_for(Some(&id)).result.expect("journalled");
    assert!(
        matches!(result.state, State::Succeeded | State::Failed),
        "{at}: {result:?}"
    );
    assert_eq!(
        m.running_control_planes(),
        vec![names::CONTROL_PLANE],
        "{at}"
    );
    assert_eq!(m.untouchables(), untouchables, "{at}");
    assert!(m.named("quasar-control-plane.kept").is_none(), "{at}");
    assert!(m.named("quasar-node-agent.kept").is_none(), "{at}");
    assert_eq!(m.agent().status, "running", "{at}");
    let cp_port = host_ports(&m.control_plane())[0];
    let agent_url = env(&m.agent(), "CONTROL_PLANE_URL");
    let inputs_port = m.inputs()["control"]["http_port"].as_u64().unwrap() as u16;
    match m.settled().as_str() {
        "applied" => {
            assert_eq!(result.state, State::Succeeded, "{at}");
            assert_eq!(cp_port, NEW_HTTP, "{at}");
            assert_eq!(agent_url, format!("ws://127.0.0.1:{NEW_HTTP}"), "{at}");
            assert_eq!(inputs_port, NEW_HTTP, "{at}");
        }
        "put_back" => {
            assert_eq!(cp_port, 8080, "{at}");
            assert_eq!(agent_url, "ws://127.0.0.1:8080", "{at}");
            assert_eq!(inputs_port, 8080, "{at}");
        }
        "partial" => {
            assert_eq!(cp_port, NEW_HTTP, "{at}");
            assert_eq!(agent_url, "ws://127.0.0.1:8080", "{at}");
            assert_eq!(inputs_port, NEW_HTTP, "{at}");
        }
        other => panic!("{at}: settled {other}"),
    }
    if fail_cp {
        assert_eq!(m.settled(), "put_back", "{at}");
    }
    // Before the control plane was touched, nothing changed; after it verified, it stays.
    let cp_untouched =
        component == "control-plane" && matches!(phase, Phase::Pulling | Phase::Checked);
    if cp_untouched {
        assert_eq!(result.reason, Some(Reason::Interrupted), "{at}");
        assert_eq!(m.settled(), "put_back", "{at}");
    }
    if component == "node-agent" && !fail_cp {
        assert_ne!(
            m.settled(),
            "put_back",
            "{at}: the verified control plane stays"
        );
    }
    m.never_a_migration(&at);

    // Settling again changes nothing, and the machine takes the next reconfigure.
    let before = m.record();
    m.actor().resume().unwrap();
    assert_eq!(m.record(), before, "{at}");
    m.engine.with_state(|s| {
        s.behaviour.get_mut(CONTROL_IMAGE).unwrap().health = Some("healthy".into());
    });
    let settled = m.settled();
    let (_, again) = run(&m.actor(), changes(&[("QUASAR_TLS_PORT", "28443")]));
    assert_eq!(again.state, State::Succeeded, "{at}: {}", again.output);
    settled
}

#[test]
fn a_kill_at_every_control_plane_phase_settles_to_a_stated_outcome() {
    let seen: std::collections::BTreeSet<String> = PHASES
        .iter()
        .map(|p| crash_then_settle("control-plane", *p, false, false))
        .collect();
    assert_eq!(
        seen,
        ["applied", "partial", "put_back"].map(String::from).into()
    );
}

#[test]
fn a_kill_at_every_node_agent_phase_settles_to_a_stated_outcome() {
    let seen: std::collections::BTreeSet<String> = PHASES
        .iter()
        .map(|p| crash_then_settle("node-agent", *p, false, false))
        .collect();
    assert_eq!(seen, ["applied", "partial"].map(String::from).into());
}

#[test]
fn a_kill_and_an_engine_restart_at_every_phase_settle_to_a_stated_outcome() {
    for component in ["control-plane", "node-agent"] {
        for phase in PHASES {
            crash_then_settle(component, phase, true, false);
        }
    }
}

#[test]
fn a_kill_while_a_control_plane_that_did_not_verify_is_being_restored_settles_put_back() {
    for phase in [Phase::Verifying, Phase::Restoring] {
        for daemon_restart in [false, true] {
            crash_then_settle("control-plane", phase, daemon_restart, true);
        }
    }
}

/// The actor dies on the attempt's first engine call, with only `admitted` journalled.
#[test]
fn a_kill_right_after_admission_settles_put_back() {
    for daemon_restart in [false, true] {
        let m = Machine::install(combined_env());
        let actor = m.actor();
        let old = m.control_plane().id;
        // The admission's list and two inspects, then the attempt's first look at the image.
        m.engine.inject(Fault {
            call: m.engine.calls() + 3,
            when: When::Before,
            error: EngineError::Crashed,
        });
        let id = actor
            .reconfigure(ports_request())
            .expect("admitted")
            .request_id
            .unwrap();
        actor.wait_attempt();
        drop(actor);
        m.engine.clear_faults();
        assert_eq!(m.inputs()["control"]["http_port"], NEW_HTTP, "mid-attempt");
        if daemon_restart {
            m.engine.restart_daemon();
        }
        m.actor().resume().unwrap();
        let result = m.actor().status_for(Some(&id)).result.unwrap();
        assert_eq!(result.reason, Some(Reason::Interrupted), "{result:?}");
        assert_eq!(m.settled(), "put_back");
        assert_eq!(m.inputs()["control"]["http_port"], 8080);
        assert_eq!(m.control_plane().id, old);
        assert_eq!(m.running_control_planes(), vec![names::CONTROL_PLANE]);
    }
}

/// A crash after the record and the new inputs were written but before the attempt was
/// journalled: the next start puts the old inputs back.
#[test]
fn a_reconfigure_never_journalled_is_put_back_on_the_next_start() {
    let m = Machine::install(combined_env());
    let actor = m.actor();
    let (id, _) = run(&actor, ports_request());
    drop(actor);
    // Rewind to the moment between machine state and the journal.
    let mut record = m.record().unwrap();
    record["outcome"] = serde_json::Value::Null;
    record["request_id"] = "0a1b2c3d-0000-4000-8000-000000000000".into();
    record["before"] = record["after"].clone();
    record["after"]["control"]["tls_port"] = 28443.into();
    std::fs::write(
        m.dir.path().join("reconfigure.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    let mut machine: serde_json::Value =
        serde_json::from_slice(&std::fs::read(m.dir.path().join("machine.json")).unwrap()).unwrap();
    machine["inputs"] = record["after"].clone();
    std::fs::write(
        m.dir.path().join("machine.json"),
        serde_json::to_vec(&machine).unwrap(),
    )
    .unwrap();

    m.actor().resume().unwrap();
    assert_eq!(m.settled(), "put_back");
    assert_eq!(m.inputs()["control"]["tls_port"], NEW_TLS);
    assert!(m.record().unwrap()["outcome"]["state"].is_null());
    assert!(m.actor().status_for(Some(&id)).result.is_some());
}

// ----- what the control plane sees of it -----

/// The control socket answers only for attempts submitted on it, so a control plane booted
/// by an operator's reconfigure never reads that attempt as one of its own: it sees only
/// that the machine is busy.
#[test]
fn the_control_socket_never_shows_an_operators_reconfigure() {
    let m = Machine::install(combined_env());
    let actor = m.actor_with(|c| {
        c.crash_after = Some(Box::new(|name, p| {
            name == "node-agent" && p == Phase::OldKept
        }));
    });
    let id = actor
        .reconfigure(ports_request())
        .unwrap()
        .request_id
        .unwrap();
    actor.wait_attempt();
    let open = actor.status_as(Caller::ControlPlane, Some(&id));
    assert_eq!(
        open.in_flight.as_deref(),
        Some(id.as_str()),
        "the machine is busy"
    );
    assert!(
        open.result.is_none(),
        "but the attempt is not the control plane's"
    );
    assert!(actor.status_as(Caller::ControlPlane, None).result.is_none());
    drop(actor);

    let settled = m.actor();
    settled.resume().unwrap();
    let st = settled.status_as(Caller::ControlPlane, Some(&id));
    assert!(st.in_flight.is_none() && st.result.is_none());
    assert_eq!(
        settled
            .status_operator(Some(&id))
            .result
            .unwrap()
            .request_id,
        id,
        "the operator's door shows it"
    );
}

#[test]
fn the_operator_socket_serves_the_settled_record() {
    let m = Machine::install(combined_env());
    let actor = m.actor();
    let (id, _) = run(&actor, changes(&[("QUASAR_TLS_PORT", "18443")]));
    let socket = m.dir.path().join("operator-test.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
    let served = actor.clone();
    std::thread::spawn(move || quasar_recovery::operator::serve(listener, served));
    let record = quasar_recovery::operator::reconfigure_record(&socket)
        .expect("answered")
        .expect("a record");
    assert_eq!(record.request_id, id);
    assert_eq!(record.outcome.unwrap().settled, Settled::Applied);
}
