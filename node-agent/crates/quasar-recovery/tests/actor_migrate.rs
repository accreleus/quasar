//! A migrating control-plane update and the operator's `restore` (#364), against the
//! in-memory engine (whose database helpers act on a simulated database and write real
//! dump files) and a temporary machine-state directory. Observed through the actor's
//! submit, status and resume, engine state, the simulated database and `dumps/`.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use quasar_recovery::actor::{Actor, ActorConfig, OperatorInputs, ReplaceTiming, TrustConfig};
use quasar_recovery::engine::{
    dump_bytes, Behaviour, CrashLoop, EngineError, FakeDatabase, FakeEngine, FakeState, Fault,
    Image, PlatformEngine, RestartPolicy, When,
};
use quasar_recovery::journal::Phase;
use quasar_recovery::recipe::{names, Book, Role};
use quasar_recovery::reconfigure::ReconfigureRequest;
use quasar_recovery::restore::{self, RestorePhase};
use quasar_recovery::seed::Outcome;
use quasar_recovery::socket::{
    AttemptResult, Component, DatabaseMode, MachineRole, Reason, Release, Request, RequestKind,
    State,
};
use quasar_recovery::trust::{Caller, SignaturePolicy};
use support::*;

const REPO: &str = "registry.example.invalid/quasar/quasar-control-plane";
const POSTGRES_IMAGE: &str = "docker.io/library/postgres@sha256:dd55000000000000000000000000000000000000000000000000000000000000";
const ID: &str = "7a1f6f1e-2c33-4a58-9a5e-0b6b0f7a1c22";
const COMMIT: &str = "cccccccccccccccccccccccccccccccccccccccc";
const KEPT: &str = "quasar-control-plane.kept";
/// The installed control plane's schema.
const OLD_SCHEMA: i64 = 80;

fn digest(schema: i64) -> String {
    format!("sha256:{:064x}", 0xc0de_0000_u64 + schema as u64)
}

/// The control-plane image that migrates the database to `schema`.
fn control_image(schema: i64) -> String {
    format!("{REPO}@{}", digest(schema))
}

fn nth_id(n: u64) -> String {
    format!("{:08x}-2c33-4a58-9a5e-0b6b0f7a1c22", n)
}

fn image(reference: &str, labels: &[(&str, &str)]) -> Image {
    Image {
        id: format!(
            "sha256:{:064x}",
            reference.len() as u64 * 7919 + labels.len() as u64
        ),
        repo_digests: vec![reference.into()],
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

/// A clean machine with only a combined (or control-only) host's seed on it, control-plane
/// images of schema 80 to 85 in the registry, and a database the first control plane
/// migrates to schema 80.
fn control_host(env: BTreeMap<String, String>, healthy: bool) -> FakeState {
    let mut state = seeded_host(env);
    state
        .registry
        .insert(AGENT_IMAGE.into(), agent_image(Some("2")));
    for schema in OLD_SCHEMA..=85 {
        let reference = control_image(schema);
        let s = schema.to_string();
        let mut img = image(
            &reference,
            &[
                ("org.quasar.recipe", "1"),
                ("org.quasar.schema.version", &s),
                ("org.quasar.source.commit", COMMIT),
            ],
        );
        img.id = format!("sha256:{:064x}", 0x1d00 + schema as u64);
        state.registry.insert(reference.clone(), img);
        let health = if schema == OLD_SCHEMA || healthy {
            "healthy"
        } else {
            "starting"
        };
        state.behaviour.insert(
            reference,
            Behaviour {
                health: Some(health.into()),
                logs: format!("control plane at schema {schema}\n"),
                ..Default::default()
            },
        );
    }
    state
        .registry
        .insert(POSTGRES_IMAGE.into(), image(POSTGRES_IMAGE, &[]));
    // What an external database's schema is read with.
    let default_postgres = quasar_recovery::recipe::control::DEFAULT_POSTGRES_IMAGE;
    state
        .registry
        .insert(default_postgres.into(), image(default_postgres, &[]));
    state.behaviour.insert(
        POSTGRES_IMAGE.into(),
        Behaviour {
            health: Some("healthy".into()),
            ..Default::default()
        },
    );
    state.database = Some(FakeDatabase {
        schema_version: 0,
        dirty: false,
        rows: "empty".into(),
        size_bytes: 1_400_000_000,
    });
    state
}

fn combined_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("QUASAR_ROLE".to_string(), "combined".to_string()),
        ("QUASAR_HOME_ROOT".into(), HOME.into()),
        ("QUASAR_AGENT_IMAGE".into(), AGENT_IMAGE.into()),
        (
            "QUASAR_CONTROL_PLANE_IMAGE".into(),
            control_image(OLD_SCHEMA),
        ),
        ("QUASAR_POSTGRES_IMAGE".into(), POSTGRES_IMAGE.into()),
    ])
}

fn external_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("QUASAR_ROLE".to_string(), "control-only".to_string()),
        (
            "QUASAR_CONTROL_PLANE_IMAGE".into(),
            control_image(OLD_SCHEMA),
        ),
        ("QUASAR_DATABASE_HOST".into(), "db.example.invalid".into()),
        (
            "QUASAR_DATABASE_PASSWORD".into(),
            "operators-password".into(),
        ),
    ])
}

/// What a test tunes on the actor processes of one machine.
#[derive(Clone)]
struct Knobs {
    free: Arc<AtomicU64>,
    clock: Arc<AtomicU64>,
    sockets: std::path::PathBuf,
}

impl Knobs {
    fn new(sockets: &std::path::Path) -> Knobs {
        Knobs {
            free: Arc::new(AtomicU64::new(212_000_000_000)),
            clock: Arc::new(AtomicU64::new(0)),
            sockets: sockets.to_path_buf(),
        }
    }
}

struct Machine {
    engine: Arc<FakeEngine>,
    dir: tempfile::TempDir,
    _sockets: tempfile::TempDir,
    actor_id: String,
    knobs: Knobs,
}

impl Machine {
    /// Installed the documented way: the seed, then its actor's first `resume`.
    fn install(env: BTreeMap<String, String>, healthy: bool) -> Machine {
        Machine::install_on(control_host(env, healthy))
    }

    fn install_on(host: FakeState) -> Machine {
        let engine = Arc::new(FakeEngine::new(host));
        let dir = tempfile::tempdir().unwrap();
        let sockets = tempfile::tempdir().unwrap();
        let created = seed(&engine, dir.path(), SEED_ID).step();
        assert!(matches!(created, Outcome::Created { .. }), "{created:?}");
        let actor_id = engine
            .state()
            .container_named(names::RECOVERY_ACTOR)
            .unwrap()
            .id
            .clone();
        let knobs = Knobs::new(&sockets.path().join("run"));
        let m = Machine {
            engine,
            dir,
            _sockets: sockets,
            actor_id,
            knobs,
        };
        m.actor().resume().expect("the install");
        m
    }

    fn config(&self) -> ActorConfig {
        let mut config =
            ActorConfig::new(self.dir.path(), MachineRole::Gpu, OperatorInputs::default());
        config.self_container = Some(self.actor_id.clone());
        config.seed_container = Some(SEED_ID.into());
        let clock = self.knobs.clock.clone();
        config.now = Box::new(move || {
            let n = clock.fetch_add(1, Ordering::SeqCst);
            format!(
                "2026-09-25T{:02}:{:02}:{:02}Z",
                10 + n / 3600,
                (n / 60) % 60,
                n % 60
            )
        });
        config.gpus_probe_backoff = Duration::ZERO;
        config.healthy_wait = Duration::from_millis(20);
        config.timing = ReplaceTiming {
            verify_timeout: Duration::from_millis(150),
            poll: Duration::from_millis(1),
            stop_grace: Duration::from_secs(1),
            retries: 2,
            retry_backoff: Duration::ZERO,
        };
        config.trust = TrustConfig {
            allowed_namespaces: vec!["registry.example.invalid/quasar".into()],
            signature: SignaturePolicy::default(),
        };
        config.machine_dir_host = Some(self.dir.path().display().to_string());
        let free = self.knobs.free.clone();
        config.free_space = Box::new(move |_| Ok(free.load(Ordering::SeqCst)));
        config.socket_dir = self.knobs.sockets.clone();
        // `chown` to the fixed production uid needs real privilege this test process may
        // not have; chown to its own uid/gid, read off a file it owns, always succeeds.
        {
            use std::os::unix::fs::MetadataExt;
            let owned = std::fs::metadata(self.dir.path()).unwrap();
            config.control_socket_owner = Some((owned.uid(), owned.gid()));
        }
        config
    }

    /// A new actor process on this machine.
    fn actor(&self) -> Arc<Actor> {
        Arc::new(Actor::new(self.engine.clone(), self.config()))
    }

    fn actor_with(&self, adjust: impl FnOnce(&mut ActorConfig)) -> Arc<Actor> {
        let mut config = self.config();
        adjust(&mut config);
        Arc::new(Actor::new(self.engine.clone(), config))
    }

    fn db(&self) -> FakeDatabase {
        self.engine.state().database.expect("a simulated database")
    }

    fn control_plane(&self) -> quasar_recovery::engine::FakeContainer {
        self.engine
            .state()
            .container_named(names::CONTROL_PLANE)
            .cloned()
            .expect("a control plane")
    }

    fn kept(&self) -> Option<quasar_recovery::engine::FakeContainer> {
        self.engine.state().container_named(KEPT).cloned()
    }

    fn dump_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.path().join("dumps"))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn never_an_older_control_plane(&self, at: &str) {
        assert_eq!(
            self.engine.state().older_control_planes_started,
            Vec::<String>::new(),
            "{at}: an older control plane was started against a newer schema"
        );
    }
}

fn update(id: &str, schema: i64) -> Request {
    Request {
        request_id: id.into(),
        kind: RequestKind::Replace,
        components: vec![Component {
            name: "control-plane".into(),
            image: REPO.into(),
            digest: digest(schema),
        }],
        release: Release {
            id: format!("rel-0.{schema}.0"),
            version: Some(format!("0.{schema}.0")),
            source_commit: COMMIT.into(),
        },
        migrates: true,
        schema_version: Some(schema),
        external_backup_confirmed: false,
        dump: None,
        purge: false,
        wait_timeout_s: 0,
        from_version: Some(format!("0.{}.0", schema - 1)),
        force_again: false,
    }
}

fn apply(actor: &Arc<Actor>, req: Request) -> AttemptResult {
    let id = req.request_id.clone();
    actor
        .submit(Caller::ControlPlane, req)
        .unwrap_or_else(|r| panic!("refused: {r:?}"));
    actor.wait_attempt();
    actor.status_for(Some(&id)).result.expect("a result")
}

fn restore_request(id: &str, dump: Option<&str>, to: Option<&str>) -> Request {
    restore::request(id.into(), dump.map(Into::into), to.map(Into::into))
}

fn run_restore(actor: &Arc<Actor>, req: Request) -> AttemptResult {
    let id = req.request_id.clone();
    actor
        .submit_restore(req)
        .unwrap_or_else(|r| panic!("refused: {r:?}"));
    actor.wait_attempt();
    actor.status_operator(Some(&id)).result.expect("a result")
}

/// The `format` a journal is stored in, as an older actor reads it.
fn journal_format(m: &Machine, id: &str) -> u64 {
    let raw = std::fs::read(m.dir.path().join("journal").join(format!("{id}.json"))).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    v["format"].as_u64().unwrap()
}

fn last_line(output: &str) -> &str {
    output
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
}

#[test]
fn a_migrating_update_dumps_the_database_first_and_records_the_dump() {
    let m = Machine::install(combined_env(), true);
    assert_eq!(m.db().schema_version, OLD_SCHEMA);
    let actor = m.actor();
    let result = apply(&actor, update(ID, 81));

    assert_eq!(result.state, State::Succeeded, "{result:?}");
    let dump = result.dump.clone().expect("the result names its dump");
    assert!(dump.ends_with("-schema-80"), "{dump}");
    // The dump holds the database as it was under the old control plane.
    let archived = std::fs::read(m.dir.path().join("dumps").join(format!("{dump}.dump"))).unwrap();
    assert_eq!(
        archived,
        dump_bytes(&FakeDatabase {
            schema_version: OLD_SCHEMA,
            dirty: false,
            rows: "empty".into(),
            size_bytes: 1_400_000_000,
        })
    );
    assert_eq!(m.db().schema_version, 81);
    assert_eq!(m.control_plane().spec.image, control_image(81));
    assert!(m.kept().is_none());
    let status = actor.status();
    assert_eq!(status.database, DatabaseMode::Owned);
    assert_eq!(status.dumps.len(), 1);
    assert_eq!(status.dumps[0].name, dump);
    assert_eq!(status.dumps[0].schema_version, OLD_SCHEMA);
    assert_eq!(status.dump_free_bytes, Some(212_000_000_000));
    // No helper is left behind.
    assert!(m
        .engine
        .state()
        .container_named("quasar-db-helper")
        .is_none());
    m.never_an_older_control_plane("after the update");
}

#[test]
fn a_dump_that_fails_or_does_not_fit_refuses_the_update_and_changes_nothing() {
    for case in [
        "dump fails",
        "no space",
        "unreadable dump",
        "dirty database",
    ] {
        let m = Machine::install(combined_env(), true);
        let before = m.control_plane();
        match case {
            "dump fails" => m.engine.with_state(|s| {
                s.db_failures.insert(
                    "db-dump".into(),
                    (
                        1,
                        "pg_dump: error: could not write: No space left on device\n".into(),
                    ),
                );
            }),
            "no space" => m.knobs.free.store(600_000_000, Ordering::SeqCst),
            "unreadable dump" => m.engine.with_state(|s| {
                s.db_failures.insert(
                    "db-inspect".into(),
                    (1, "pg_restore: error: could not read input file\n".into()),
                );
            }),
            _ => m
                .engine
                .with_state(|s| s.database.as_mut().unwrap().dirty = true),
        }
        let result = apply(&m.actor(), update(ID, 81));
        assert_eq!(result.state, State::Failed, "{case}: {result:?}");
        assert_eq!(result.reason, Some(Reason::BackupFailed), "{case}");
        assert!(!result.restored, "{case}");
        assert_eq!(result.dump, None, "{case}");
        assert!(
            result.output.contains("the control plane was not replaced"),
            "{case}: {}",
            result.output
        );
        if case == "no space" {
            assert!(
                result
                    .output
                    .contains("it needs about 1.5 GB and 600 MB is free"),
                "{}",
                result.output
            );
        }
        // The old control plane was never touched, and no dump or partial is left.
        let now = m.control_plane();
        assert_eq!(now.id, before.id, "{case}");
        assert_eq!(now.status, "running", "{case}");
        assert_eq!(now.restart, RestartPolicy::UnlessStopped, "{case}");
        assert!(m.kept().is_none(), "{case}");
        assert_eq!(m.dump_files(), Vec::<String>::new(), "{case}");
        assert_eq!(m.db().schema_version, OLD_SCHEMA, "{case}");
    }
}

#[test]
fn the_last_three_dumps_are_kept_with_their_schema_versions() {
    let m = Machine::install(combined_env(), true);
    let actor = m.actor();
    for (n, schema) in (81..=84).enumerate() {
        let result = apply(&actor, update(&nth_id(n as u64 + 1), schema));
        assert_eq!(result.state, State::Succeeded, "{schema}: {result:?}");
    }
    let dumps = actor.status().dumps;
    let schemas: Vec<i64> = dumps.iter().map(|d| d.schema_version).collect();
    assert_eq!(schemas, vec![83, 82, 81], "newest first, the oldest gone");
    assert_eq!(m.dump_files().len(), 6, "three dumps and their records");
}

#[test]
fn an_external_database_needs_the_confirmed_backup_and_is_never_dumped() {
    let m = Machine::install(external_env(), true);
    let actor = m.actor();
    let refused = actor
        .submit(Caller::ControlPlane, update(ID, 81))
        .unwrap_err();
    assert_eq!(refused.reason, Reason::BackupUnconfirmed, "{refused:?}");
    assert_eq!(
        actor.status_for(Some(ID)).result,
        None,
        "nothing journalled"
    );

    // A request that says it does not migrate, for an image whose schema label says it
    // does, is caught before anything stops.
    let mut unflagged = update(&nth_id(2), 81);
    unflagged.migrates = false;
    let result = apply(&actor, unflagged);
    assert_eq!(result.reason, Some(Reason::BackupUnconfirmed), "{result:?}");
    assert_eq!(m.control_plane().spec.image, control_image(OLD_SCHEMA));
    assert_eq!(m.control_plane().status, "running");

    let mut confirmed = update(&nth_id(3), 81);
    confirmed.external_backup_confirmed = true;
    let result = apply(&actor, confirmed);
    assert_eq!(result.state, State::Succeeded, "{result:?}");
    assert_eq!(result.dump, None);
    assert_eq!(m.dump_files(), Vec::<String>::new());
    assert_eq!(actor.status().database, DatabaseMode::External);
    assert_eq!(actor.status().dump_free_bytes, None);
}

#[test]
fn a_failed_migrating_update_is_not_restored_and_prints_the_restore_command() {
    let m = Machine::install(combined_env(), false);
    let old = m.control_plane();
    let result = apply(&m.actor(), update(ID, 81));

    assert_eq!(result.state, State::Failed, "{result:?}");
    assert_eq!(result.reason, Some(Reason::Unhealthy));
    assert!(!result.restored);
    let dump = result.dump.clone().expect("the dump is named");
    assert_eq!(
        last_line(&result.output),
        format!("docker exec quasar-recovery quasar-recovery restore --dump {dump} --to 0.80.0")
    );
    // The old control plane is kept, stopped and disabled; the new one is left as it is.
    let kept = m.kept().expect("the old control plane is kept");
    assert_eq!(kept.id, old.id);
    assert_eq!(kept.status, "exited");
    assert_eq!(kept.restart, RestartPolicy::No);
    assert_eq!(m.control_plane().spec.image, control_image(81));
    assert_eq!(m.control_plane().status, "running");
    assert_eq!(m.db().schema_version, 81, "its migration ran");

    // A restart, a daemon restart, or the new container vanishing never brings the older
    // control plane back against the newer schema.
    m.engine.restart_daemon();
    m.actor().resume().unwrap();
    m.never_an_older_control_plane("after a restart");
    m.engine.with_state(|s| {
        let id = s.container_named(names::CONTROL_PLANE).unwrap().id.clone();
        s.containers.remove(&id);
    });
    let refused = m.actor().resume().unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("an older control plane never runs against a newer schema"),
        "{refused}"
    );
    assert!(m
        .engine
        .state()
        .container_named(names::CONTROL_PLANE)
        .is_none());
    m.never_an_older_control_plane("after the new container was removed");
}

#[test]
fn restore_loads_the_dump_and_starts_the_control_plane_it_was_taken_under() {
    let m = Machine::install(combined_env(), false);
    let failed = apply(&m.actor(), update(ID, 81));
    let dump = failed.dump.clone().unwrap();

    let actor = m.actor();
    let result = run_restore(
        &actor,
        restore_request(&nth_id(9), Some(&dump), Some("0.80.0")),
    );
    assert_eq!(result.state, State::Succeeded, "{result:?}");
    assert_eq!(m.db().schema_version, OLD_SCHEMA);
    assert_eq!(m.db().rows, "empty");
    let cp = m.control_plane();
    assert_eq!(cp.spec.image, control_image(OLD_SCHEMA));
    assert_eq!(cp.status, "running");
    assert_eq!(cp.restart, RestartPolicy::UnlessStopped);
    assert!(
        m.kept().is_none(),
        "the kept and the failed control planes are gone"
    );
    let cps = m
        .engine
        .state()
        .containers
        .values()
        .filter(|c| {
            c.spec
                .labels
                .get("io.quasar.platform-service")
                .map(String::as_str)
                == Some("control-plane")
        })
        .count();
    assert_eq!(cps, 1);
    m.never_an_older_control_plane("after the restore");
    assert!(!m.dir.path().join("database-hold.json").exists());

    // The machine is whole again: a further start changes nothing, and the next
    // migrating update from the restored control plane works.
    let settled = m.engine.state().by_name();
    m.actor().resume().unwrap();
    assert_eq!(m.engine.state().by_name(), settled);
}

/// Podman with the published images (#543): the engine keeps no image healthcheck, so only
/// a container's own reports. `revision` is the recipe revision each schema's image declares.
fn podman_host(revision: impl Fn(i64) -> u32) -> FakeState {
    let mut host = control_host(combined_env(), true);
    host.image_healthchecks_dropped = true;
    for image in host.registry.values_mut() {
        if let Some(schema) = image.labels.get("org.quasar.schema.version") {
            let declared = revision(schema.parse().unwrap()).to_string();
            image.labels.insert("org.quasar.recipe".into(), declared);
        }
    }
    host
}

/// A control plane must pass a healthcheck to be verified, and from revision 3 its recipe
/// carries one: install, update and restore see it on an engine that keeps no image's.
#[test]
fn a_control_plane_passes_its_health_gates_on_an_engine_that_drops_the_images_healthcheck() {
    let newest = *Book::window(Role::ControlPlane).unwrap().end();
    let m = Machine::install_on(podman_host(|_| newest));
    assert_eq!(
        m.control_plane().health.as_deref(),
        Some("healthy"),
        "installed"
    );

    let updated = apply(&m.actor(), update(ID, 81));
    assert_eq!(updated.state, State::Succeeded, "{updated:?}");
    assert_eq!(m.control_plane().spec.image, control_image(81));

    let dump = updated.dump.clone().unwrap();
    let restored = run_restore(
        &m.actor(),
        restore_request(&nth_id(9), Some(&dump), Some("0.80.0")),
    );
    assert_eq!(restored.state, State::Succeeded, "{restored:?}");
    assert_eq!(m.control_plane().spec.image, control_image(OLD_SCHEMA));
    assert_eq!(m.control_plane().health.as_deref(), Some("healthy"));
}

/// The release that brings revision 3, on such an engine: the installed revision-2 control
/// plane has no healthcheck and is left as it is, the update to a revision-3 image is
/// verified healthy, and a restore back to the revision-2 one still cannot be
/// (`docs/upgrading.md`): the dump is loaded and that control plane left running on it.
#[test]
fn an_update_from_a_control_plane_without_a_healthcheck_verifies_and_a_restore_back_cannot() {
    let m = Machine::install_on(podman_host(
        |schema| if schema == OLD_SCHEMA { 2 } else { 3 },
    ));
    let revision = |m: &Machine| m.control_plane().spec.labels["io.quasar.recipe"].clone();
    let old = m.control_plane();
    assert_eq!(
        (revision(&m).as_str(), &old.spec.healthcheck, &old.health),
        ("2", &None, &None)
    );
    m.actor().resume().unwrap();
    assert_eq!(m.control_plane(), old, "left as it is, not re-created");

    let updated = apply(&m.actor(), update(ID, 81));
    assert_eq!(updated.state, State::Succeeded, "{updated:?}");
    let new = m.control_plane();
    assert_eq!(new.spec.image, control_image(81));
    assert_eq!(
        (revision(&m).as_str(), new.health.as_deref()),
        ("3", Some("healthy"))
    );
    assert!(m.kept().is_none());

    let dump = updated.dump.clone().unwrap();
    let restored = run_restore(
        &m.actor(),
        restore_request(&nth_id(9), Some(&dump), Some("0.80.0")),
    );
    assert_eq!(restored.state, State::Failed, "{restored:?}");
    assert_eq!(restored.reason, Some(Reason::Unhealthy));
    assert!(
        restored.output.contains("the database is restored")
            && restored.output.contains("state=running health=none"),
        "{}",
        restored.output
    );
    assert_eq!(m.db().schema_version, OLD_SCHEMA);
    let back = m.control_plane();
    assert_eq!(back.spec.image, control_image(OLD_SCHEMA));
    assert_eq!(
        (revision(&m).as_str(), back.status.as_str(), &back.health),
        ("2", "running", &None)
    );
    assert!(!m.dir.path().join("database-hold.json").exists());
    m.never_an_older_control_plane("after the restore");
    // The machine is whole: a further start changes nothing, and the next update gives the
    // control plane its healthcheck.
    let settled = m.engine.state().by_name();
    m.actor().resume().unwrap();
    assert_eq!(m.engine.state().by_name(), settled);
    let again = apply(&m.actor(), update(&nth_id(10), 81));
    assert_eq!(again.state, State::Succeeded, "{again:?}");
    assert_eq!(m.control_plane().health.as_deref(), Some("healthy"));
}

/// `QUASAR_HSTS_MAX_AGE` (#874) is a revision-4 input. A restore back to a revision-3
/// control plane must still render the machine state revision 4 accepted: it starts, without
/// the variable, rather than failing after the old control plane is gone (ADR 0008 Rules B, C).
#[test]
fn a_restore_back_to_a_revision_3_control_plane_succeeds_with_hsts_set_and_leaves_it_off() {
    let m = Machine::install_on(podman_host(
        |schema| if schema == OLD_SCHEMA { 3 } else { 4 },
    ));
    let actor = m.actor();
    // The revision-3 control plane the machine runs refuses the input before anything moves.
    let before = m.control_plane().id;
    let refused = actor
        .reconfigure(ReconfigureRequest {
            changes: BTreeMap::from([("QUASAR_HSTS_MAX_AGE".to_string(), "86400".to_string())]),
            dry_run: false,
        })
        .expect_err("revision 3");
    assert!(
        refused.message.contains("revision 4"),
        "{}",
        refused.message
    );
    assert_eq!(m.control_plane().id, before, "nothing moved");

    let updated = apply(&actor, update(ID, 81));
    assert_eq!(updated.state, State::Succeeded, "{updated:?}");
    let id = actor
        .reconfigure(ReconfigureRequest {
            changes: BTreeMap::from([("QUASAR_HSTS_MAX_AGE".to_string(), "86400".to_string())]),
            dry_run: false,
        })
        .expect("a revision-4 control plane takes it")
        .request_id
        .expect("a replacement");
    actor.wait_attempt();
    assert_eq!(
        actor.status_for(Some(&id)).result.unwrap().state,
        State::Succeeded
    );
    assert_eq!(m.control_plane().spec.env["QUASAR_HSTS_MAX_AGE"], "86400");

    let dump = updated.dump.clone().unwrap();
    let restored = run_restore(
        &m.actor(),
        restore_request(&nth_id(9), Some(&dump), Some("0.80.0")),
    );
    assert_eq!(restored.state, State::Succeeded, "{restored:?}");
    let back = m.control_plane();
    assert_eq!(back.spec.image, control_image(OLD_SCHEMA));
    assert_eq!(back.status, "running");
    assert_eq!(back.spec.labels["io.quasar.recipe"], "3");
    assert!(!back.spec.env.contains_key("QUASAR_HSTS_MAX_AGE"));
    assert_eq!(m.db().schema_version, OLD_SCHEMA);
    assert_eq!(
        m.engine
            .state()
            .by_name()
            .keys()
            .filter(|n| n.starts_with("quasar-control-plane"))
            .count(),
        1
    );
}

#[test]
fn a_corrupt_or_mismatched_dump_is_refused_before_the_database_is_touched() {
    let m = Machine::install(combined_env(), false);
    let failed = apply(&m.actor(), update(ID, 81));
    let dump = failed.dump.clone().unwrap();
    let actor = m.actor();

    let refused = actor
        .submit_restore(restore_request(&nth_id(2), Some(&dump), Some("0.79.0")))
        .unwrap_err();
    assert_eq!(refused.reason, Reason::Invalid);
    assert!(
        refused.message.contains("returns to 0.80.0"),
        "{}",
        refused.message
    );
    let refused = actor
        .submit_restore(restore_request(&nth_id(3), Some("../../secrets/x"), None))
        .unwrap_err();
    assert_eq!(refused.reason, Reason::Invalid, "{refused:?}");

    let file = m.dir.path().join("dumps").join(format!("{dump}.dump"));
    let mut bytes = std::fs::read(&file).unwrap();
    bytes.extend_from_slice(b"garbage");
    std::fs::write(&file, &bytes).unwrap();
    let before = m.engine.state();
    let result = run_restore(&actor, restore_request(&nth_id(4), Some(&dump), None));
    assert_eq!(result.state, State::Failed);
    assert!(result.output.contains("corrupt"), "{}", result.output);
    assert!(
        result.output.contains("Nothing was changed"),
        "{}",
        result.output
    );
    assert_eq!(m.engine.state().by_name(), before.by_name());
    assert_eq!(m.db(), before.database.unwrap());
}

#[test]
fn an_interrupted_restore_finishes_on_the_next_start_and_can_be_run_again() {
    let reference = Machine::install(combined_env(), false);
    let dump = apply(&reference.actor(), update(ID, 81)).dump.unwrap();
    let start = reference.engine.calls();
    run_restore(
        &reference.actor(),
        restore_request(&nth_id(9), Some(&dump), Some("0.80.0")),
    );
    let total = reference.engine.calls() - start;
    assert!(total > 10, "the sweep must not be vacuous ({total} calls)");

    let mut interrupted = 0;
    let mut continued = 0;
    // The failed update before it polls its verification on a clock, so each crash point
    // is counted from the start of the restore.
    for offset in 0..total {
        let m = Machine::install(combined_env(), false);
        let dump = apply(&m.actor(), update(ID, 81)).dump.unwrap();
        let at = format!("call {offset}");
        m.engine.inject(Fault {
            call: m.engine.calls() + offset,
            when: When::After,
            error: EngineError::Crashed,
        });
        let actor = m.actor();
        let id = nth_id(9);
        let submitted = actor.submit_restore(restore_request(&id, Some(&dump), Some("0.80.0")));
        actor.wait_attempt();
        m.engine.clear_faults();
        if submitted.is_err() {
            assert_eq!(m.db().schema_version, 81, "{at}");
            continue;
        }
        let before = actor.status_operator(Some(&id)).result.unwrap();
        drop(actor);
        m.actor()
            .resume()
            .unwrap_or_else(|e| panic!("{at}: the next start failed: {e}"));
        let result = m.actor().status_operator(Some(&id)).result.unwrap();
        assert!(result.state.is_terminal(), "{at}: {result:?}");
        m.never_an_older_control_plane(&at);
        if before.state == State::Pulling || before.state == State::Pending {
            interrupted += 1;
            assert_eq!(result.reason, Some(Reason::Interrupted), "{at}: {result:?}");
            assert_eq!(m.db().schema_version, 81, "{at}: nothing changed");
            // Running the command again restores.
            let again = run_restore(
                &m.actor(),
                restore_request(&nth_id(10), Some(&dump), Some("0.80.0")),
            );
            assert_eq!(again.state, State::Succeeded, "{at}: {again:?}");
        } else {
            continued += 1;
            assert_eq!(result.state, State::Succeeded, "{at}: {result:?}");
        }
        assert_eq!(m.db().schema_version, OLD_SCHEMA, "{at}");
        assert_eq!(
            m.control_plane().spec.image,
            control_image(OLD_SCHEMA),
            "{at}"
        );
        assert_eq!(m.control_plane().status, "running", "{at}");
        assert!(m.kept().is_none(), "{at}");
    }
    assert!(
        interrupted > 0 && continued > 0,
        "interrupted {interrupted}, continued {continued}"
    );
}

#[test]
fn a_restore_whose_load_fails_keeps_every_control_plane_off_the_database_until_it_is_run_again() {
    let m = Machine::install(combined_env(), false);
    let dump = apply(&m.actor(), update(ID, 81)).dump.unwrap();
    m.engine.with_state(|s| {
        s.db_failures.insert(
            "db-load".into(),
            (
                1,
                "pg_restore: error: could not execute query: disk full\n".into(),
            ),
        );
    });
    let result = run_restore(&m.actor(), restore_request(&nth_id(2), Some(&dump), None));
    assert_eq!(result.state, State::Failed);
    assert!(
        result.output.contains("Run the same command again"),
        "{}",
        result.output
    );
    assert!(m.dir.path().join("database-hold.json").exists());
    // Nothing starts a control plane meanwhile, a daemon restart included.
    m.engine.restart_daemon();
    m.actor().resume().unwrap();
    assert!(
        m.engine
            .state()
            .containers
            .values()
            .filter(|c| c.spec.name.starts_with(names::CONTROL_PLANE))
            .all(|c| c.status != "running"),
        "a control plane runs against a partly loaded database"
    );
    let refused = m
        .actor()
        .submit(Caller::ControlPlane, update(&nth_id(3), 82))
        .unwrap_err();
    assert!(
        refused.message.contains("a restore holds"),
        "{}",
        refused.message
    );
    // The hold is the control plane's only: a combined machine's node agent that went is
    // still re-created.
    m.engine.with_state(|s| {
        let id = s.container_named(names::NODE_AGENT).unwrap().id.clone();
        s.containers.remove(&id);
    });
    m.actor().resume().unwrap();
    assert_eq!(
        m.engine
            .state()
            .container_named(names::NODE_AGENT)
            .map(|c| c.status.clone()),
        Some("running".to_string()),
        "the node agent is re-created while the control plane is held"
    );
    assert!(m
        .engine
        .state()
        .containers
        .values()
        .filter(|c| c.spec.name.starts_with(names::CONTROL_PLANE))
        .all(|c| c.status != "running"));

    m.engine.with_state(|s| s.db_failures.clear());
    let again = run_restore(&m.actor(), restore_request(&nth_id(4), Some(&dump), None));
    assert_eq!(again.state, State::Succeeded, "{again:?}");
    assert_eq!(m.db().schema_version, OLD_SCHEMA);
    assert_eq!(m.control_plane().status, "running");
    m.never_an_older_control_plane("after the second restore");
}

#[test]
fn every_crash_point_of_a_migrating_update_settles_with_nothing_half_done() {
    let reference = Machine::install(combined_env(), true);
    let start = reference.engine.calls();
    apply(&reference.actor(), update(ID, 81));
    let total = reference.engine.calls() - start;

    let mut interrupted = 0;
    let mut continued = 0;
    for call in start..start + total {
        let m = Machine::install(combined_env(), true);
        let at = format!("call {}", call - start);
        m.engine.inject(Fault {
            call,
            when: When::Before,
            error: EngineError::Crashed,
        });
        let actor = m.actor();
        if actor.submit(Caller::ControlPlane, update(ID, 81)).is_err() {
            continue;
        }
        actor.wait_attempt();
        m.engine.clear_faults();
        let before = actor.status_for(Some(ID)).result.unwrap();
        drop(actor);
        m.actor()
            .resume()
            .unwrap_or_else(|e| panic!("{at}: the next start failed: {e}"));
        let result = m.actor().status_for(Some(ID)).result.unwrap();
        assert!(result.state.is_terminal(), "{at}: {result:?}");
        m.never_an_older_control_plane(&at);
        match before.state {
            State::Pending | State::Pulling => {
                interrupted += 1;
                assert_eq!(result.reason, Some(Reason::Interrupted), "{at}: {result:?}");
                assert_eq!(
                    m.control_plane().spec.image,
                    control_image(OLD_SCHEMA),
                    "{at}"
                );
                assert_eq!(m.control_plane().status, "running", "{at}");
                assert_eq!(m.db().schema_version, OLD_SCHEMA, "{at}");
                assert_eq!(
                    m.dump_files(),
                    Vec::<String>::new(),
                    "{at}: a dump was left"
                );
            }
            _ => {
                continued += 1;
                assert_eq!(result.state, State::Succeeded, "{at}: {result:?}");
                assert!(result.dump.is_some(), "{at}");
                assert_eq!(m.control_plane().spec.image, control_image(81), "{at}");
                assert_eq!(m.db().schema_version, 81, "{at}");
            }
        }
    }
    assert!(
        interrupted > 0 && continued > 0,
        "interrupted {interrupted}, continued {continued}"
    );
}

#[test]
fn a_crash_at_every_restore_phase_is_settled_by_the_next_start() {
    for phase in [
        RestorePhase::Checking,
        RestorePhase::Stopping,
        RestorePhase::Loading,
        RestorePhase::Starting,
        RestorePhase::Verifying,
    ] {
        let m = Machine::install(combined_env(), false);
        let dump = apply(&m.actor(), update(ID, 81)).dump.unwrap();
        let point = restore::crash_point(phase);
        let actor = m.actor_with(|c| {
            c.crash_after = Some(Box::new(move |component, p| {
                component == restore::COMPONENT && p == point
            }))
        });
        let id = nth_id(5);
        actor
            .submit_restore(restore_request(&id, Some(&dump), None))
            .unwrap();
        actor.wait_attempt();
        drop(actor);
        m.actor().resume().unwrap();
        let result = m.actor().status_operator(Some(&id)).result.unwrap();
        let at = format!("{phase:?}");
        if phase == RestorePhase::Checking {
            assert_eq!(result.reason, Some(Reason::Interrupted), "{at}: {result:?}");
            assert_eq!(m.db().schema_version, 81, "{at}");
        } else {
            assert_eq!(result.state, State::Succeeded, "{at}: {result:?}");
            assert_eq!(m.db().schema_version, OLD_SCHEMA, "{at}");
            assert_eq!(
                m.control_plane().spec.image,
                control_image(OLD_SCHEMA),
                "{at}"
            );
        }
        m.never_an_older_control_plane(&at);
    }
    let _ = Phase::Dumping;
}

#[test]
fn an_external_database_is_restored_by_the_operator_then_started_only_on_a_matching_schema() {
    let m = Machine::install(external_env(), false);
    let mut req = update(ID, 81);
    req.external_backup_confirmed = true;
    let failed = apply(&m.actor(), req);
    assert_eq!(failed.state, State::Failed);
    assert_eq!(failed.dump, None);
    assert_eq!(
        last_line(&failed.output),
        "docker exec quasar-recovery quasar-recovery restore --to 0.80.0"
    );
    // The failed control plane is stopped, its restart disabled: left running it would
    // migrate the operator's restored backup again on its next boot.
    assert!(
        failed.output.contains("stopped with its restart disabled"),
        "{}",
        failed.output
    );
    assert!(
        failed.output.contains("docker stop quasar-control-plane"),
        "{}",
        failed.output
    );
    assert_eq!(m.control_plane().spec.image, control_image(81));
    assert_eq!(m.control_plane().status, "exited");
    assert_eq!(m.control_plane().restart, RestartPolicy::No);
    m.engine.restart_daemon();
    m.actor().resume().unwrap();
    assert_eq!(
        m.control_plane().status,
        "exited",
        "nothing starts it again"
    );
    let actor = m.actor();
    let refused = actor
        .submit_restore(restore_request(
            &nth_id(2),
            Some("20260925T100000Z-schema-80"),
            None,
        ))
        .unwrap_err();
    assert!(
        refused.message.contains("holds no dump"),
        "{}",
        refused.message
    );

    // The operator has not restored their backup yet: the schema does not match.
    let result = run_restore(&actor, restore_request(&nth_id(3), None, Some("0.80.0")));
    assert_eq!(result.state, State::Failed);
    assert!(result.output.contains("schema 81"), "{}", result.output);
    assert_eq!(m.control_plane().spec.image, control_image(81));

    // Restored with their own tools, the old control plane starts again.
    m.engine
        .with_state(|s| s.database.as_mut().unwrap().schema_version = OLD_SCHEMA);
    let result = run_restore(&actor, restore_request(&nth_id(4), None, Some("0.80.0")));
    assert_eq!(result.state, State::Succeeded, "{result:?}");
    assert_eq!(m.control_plane().spec.image, control_image(OLD_SCHEMA));
    assert_eq!(m.control_plane().status, "running");
    m.never_an_older_control_plane("after the external restore");
    assert!(!m.dir.path().join("restore-point.json").exists());
    let refused = actor
        .submit_restore(restore_request(&nth_id(5), None, Some("0.80.0")))
        .unwrap_err();
    assert!(
        refused.message.contains("already been run"),
        "{}",
        refused.message
    );
}

/// #425: a failed migrating control plane on the operator's database that crash-loops, a
/// stop between two of its runs not being recorded (as on Podman), is stopped for good:
/// its restart is disabled before the stop, so it never runs again and never migrates the
/// operator's restored backup.
#[test]
fn a_crash_looping_failed_control_plane_is_stopped_for_good() {
    let m = Machine::install(external_env(), false);
    m.engine.with_state(|s| {
        s.behaviour.get_mut(&control_image(81)).unwrap().crash_loop = Some(u32::MAX);
    });
    let mut req = update(ID, 81);
    req.external_backup_confirmed = true;
    let failed = apply(&m.actor(), req);
    assert_eq!(failed.state, State::Failed, "{failed:?}");
    assert!(
        failed.output.contains("stopped with its restart disabled"),
        "{}",
        failed.output
    );
    assert_eq!(
        m.engine.state().restarted_after_stop,
        Vec::<String>::new(),
        "the engine started the failed control plane again after it was stopped"
    );
    let cp = m.control_plane();
    assert_eq!(cp.spec.image, control_image(81));
    assert_eq!(cp.status, "exited");
    assert_eq!(cp.restart, RestartPolicy::No);
    // The engine acts between calls: nothing starts it again.
    for _ in 0..4 {
        m.engine.host().unwrap();
    }
    assert_eq!(m.control_plane().starts, cp.starts, "it ran again");
}

/// #425: the control plane a restore stops exits by itself at every engine call of the
/// restore in turn and its policy starts it again (a stop between two runs not recorded,
/// as on Podman). Its restart is disabled before the stop, so no stop is undone and no
/// control plane runs while the dump is loaded.
#[test]
fn a_control_plane_that_exits_at_any_call_of_a_restore_stays_down_for_the_load() {
    let reference = Machine::install(combined_env(), false);
    let dump = apply(&reference.actor(), update(ID, 81)).dump.unwrap();
    let start = reference.engine.calls();
    run_restore(
        &reference.actor(),
        restore_request(&nth_id(9), Some(&dump), Some("0.80.0")),
    );
    let total = reference.engine.calls() - start;
    assert!(total > 10, "the sweep must not be vacuous ({total} calls)");

    for offset in 0..total {
        let at = format!("exits after call {offset}");
        let m = Machine::install(combined_env(), false);
        let dump = apply(&m.actor(), update(ID, 81)).dump.unwrap();
        let failed = m.control_plane();
        assert_eq!(failed.status, "running", "{at}");
        let from_call = m.engine.calls() + offset;
        m.engine.with_state(|s| {
            s.crash_loops.insert(
                failed.id.clone(),
                CrashLoop {
                    from_call,
                    ..Default::default()
                },
            );
        });
        let result = run_restore(
            &m.actor(),
            restore_request(&nth_id(9), Some(&dump), Some("0.80.0")),
        );
        assert_eq!(
            m.engine.state().restarted_after_stop,
            Vec::<String>::new(),
            "{at}: the engine started a control plane again after the restore stopped it"
        );
        assert_eq!(result.state, State::Succeeded, "{at}: {result:?}");
        assert_eq!(m.db().schema_version, OLD_SCHEMA, "{at}");
        assert_eq!(
            m.control_plane().spec.image,
            control_image(OLD_SCHEMA),
            "{at}"
        );
        m.never_an_older_control_plane(&at);
    }
}

#[test]
fn an_external_restore_is_refused_while_a_control_plane_runs() {
    let m = Machine::install(external_env(), false);
    let mut req = update(ID, 81);
    req.external_backup_confirmed = true;
    assert_eq!(apply(&m.actor(), req).state, State::Failed);
    // The operator starts the failed control plane by hand, then restores their backup.
    let id = m.control_plane().id;
    m.engine
        .with_state(|s| s.containers.get_mut(&id).unwrap().status = "running".into());
    m.engine
        .with_state(|s| s.database.as_mut().unwrap().schema_version = OLD_SCHEMA);
    let before = m.engine.state().by_name();
    let result = run_restore(
        &m.actor(),
        restore_request(&nth_id(2), None, Some("0.80.0")),
    );
    assert_eq!(result.state, State::Failed, "{result:?}");
    assert!(
        result.output.contains("docker stop quasar-control-plane"),
        "{}",
        result.output
    );
    assert!(
        result.output.contains("Nothing was changed"),
        "{}",
        result.output
    );
    assert_eq!(m.engine.state().by_name(), before);

    // Stopped, the same command restores.
    m.engine
        .with_state(|s| s.containers.get_mut(&id).unwrap().status = "exited".into());
    let result = run_restore(
        &m.actor(),
        restore_request(&nth_id(3), None, Some("0.80.0")),
    );
    assert_eq!(result.state, State::Succeeded, "{result:?}");
    assert_eq!(m.control_plane().spec.image, control_image(OLD_SCHEMA));
    m.never_an_older_control_plane("after the external restore");
}

#[test]
fn a_restore_whose_engine_goes_away_mid_load_says_the_database_may_be_empty_and_holds() {
    let m = Machine::install(combined_env(), false);
    let dump = apply(&m.actor(), update(ID, 81)).dump.unwrap();
    m.engine.with_state(|s| {
        s.db_interrupted.insert("db-load".into());
    });
    let result = run_restore(&m.actor(), restore_request(&nth_id(2), Some(&dump), None));
    assert_eq!(result.state, State::Failed, "{result:?}");
    assert!(
        result.output.contains("The database may now be empty"),
        "{}",
        result.output
    );
    assert!(
        result.output.contains("Run the same command again"),
        "{}",
        result.output
    );
    assert!(
        !result.output.contains("Nothing was changed"),
        "{}",
        result.output
    );
    assert_eq!(m.db().rows, "", "the load dropped the database");
    assert!(m.dir.path().join("database-hold.json").exists());
    m.engine.restart_daemon();
    m.actor().resume().unwrap();
    assert!(
        m.engine
            .state()
            .containers
            .values()
            .filter(|c| c.spec.name.starts_with(names::CONTROL_PLANE))
            .all(|c| c.status != "running"),
        "a control plane runs against an emptied database"
    );

    m.engine.with_state(|s| s.db_interrupted.clear());
    let again = run_restore(&m.actor(), restore_request(&nth_id(3), Some(&dump), None));
    assert_eq!(again.state, State::Succeeded, "{again:?}");
    assert_eq!(m.db().schema_version, OLD_SCHEMA);
    assert!(!m.dir.path().join("database-hold.json").exists());
}

#[test]
fn a_restored_dump_is_not_restored_again_without_force_again() {
    let m = Machine::install(combined_env(), false);
    let dump = apply(&m.actor(), update(ID, 81)).dump.unwrap();
    let done = run_restore(
        &m.actor(),
        restore_request(&nth_id(2), Some(&dump), Some("0.80.0")),
    );
    assert_eq!(done.state, State::Succeeded, "{done:?}");
    assert!(
        !m.dir.path().join("restore-point.json").exists(),
        "the point is cleared once its restore succeeded"
    );
    // A pre-#364 actor reads the finished restore as a closed attempt.
    assert_eq!(journal_format(&m, &nth_id(2)), 1);

    let refused = m
        .actor()
        .submit_restore(restore_request(&nth_id(3), Some(&dump), Some("0.80.0")))
        .unwrap_err();
    assert_eq!(refused.reason, Reason::Invalid);
    assert!(
        refused.message.contains("already restored") && refused.message.contains("--force-again"),
        "{}",
        refused.message
    );
    let again = run_restore(
        &m.actor(),
        restore::request_again(nth_id(4), Some(dump.clone()), Some("0.80.0".into()), true),
    );
    assert_eq!(again.state, State::Succeeded, "{again:?}");
    assert_eq!(m.db().schema_version, OLD_SCHEMA);
    // Both restores name the dump: the first is no update that the second undid.
    let first = m.actor().status_operator(Some(&nth_id(2))).result.unwrap();
    assert_eq!(first.state, State::Succeeded, "{first:?}");
}

/// What the control plane reads on its own socket for the update it sent as `id`.
fn verdict(m: &Machine, id: &str) -> AttemptResult {
    m.actor()
        .status_as(Caller::ControlPlane, Some(id))
        .result
        .expect("a result")
}

/// #1870: the restored database holds the update's attempt open again, and the control
/// plane restored with it asks for its verdict.
#[test]
fn a_restore_rolls_back_the_verdict_of_the_update_its_dump_was_taken_by() {
    let m = Machine::install(combined_env(), true);
    let (first, second, third) = (nth_id(1), nth_id(2), nth_id(4));
    assert_eq!(
        apply(&m.actor(), update(&first, 81)).state,
        State::Succeeded
    );
    let dump = apply(&m.actor(), update(&second, 82)).dump.unwrap();
    assert_eq!(verdict(&m, &second).state, State::Succeeded);

    let done = run_restore(
        &m.actor(),
        restore_request(&nth_id(3), Some(&dump), Some("0.81.0")),
    );
    assert_eq!(done.state, State::Succeeded, "{done:?}");
    let undone = verdict(&m, &second);
    assert_eq!(undone.state, State::Failed, "{undone:?}");
    assert_eq!(undone.reason, Some(Reason::RolledBack));
    assert_eq!(undone.dump.as_deref(), Some(dump.as_str()));
    assert!(!undone.restored, "the operator put it back, not the actor");
    assert!(
        undone.output.contains(&dump)
            && undone.output.contains(&nth_id(3))
            && undone.output.contains("0.81.0"),
        "{}",
        undone.output
    );
    // The update that installed the release the restore went back to still succeeded.
    assert_eq!(verdict(&m, &first).state, State::Succeeded);
    // Never journalled: an actor put back to an older version reads what it wrote.
    let raw = std::fs::read_to_string(m.dir.path().join("journal").join(format!("{second}.json")))
        .unwrap();
    assert!(!raw.contains("rolled_back"), "{raw}");

    // Applied again, the same release is a success of its own.
    assert_eq!(
        apply(&m.actor(), update(&third, 82)).state,
        State::Succeeded
    );
    assert_eq!(verdict(&m, &third).state, State::Succeeded);
    assert_eq!(verdict(&m, &second).reason, Some(Reason::RolledBack));
}

/// The restored control plane boots, and asks, while its restore is still verifying it.
/// Before the dump is loaded nothing was undone.
#[test]
fn the_rolled_back_verdict_is_served_from_the_moment_the_dump_is_loaded() {
    for (phase, undone) in [
        (RestorePhase::Checking, false),
        (RestorePhase::Stopping, false),
        (RestorePhase::Loading, false),
        (RestorePhase::Starting, true),
        (RestorePhase::Verifying, true),
    ] {
        let m = Machine::install(combined_env(), true);
        let dump = apply(&m.actor(), update(ID, 81)).dump.unwrap();
        let point = restore::crash_point(phase);
        let actor = m.actor_with(|c| {
            c.crash_after = Some(Box::new(move |component, p| {
                component == restore::COMPONENT && p == point
            }))
        });
        actor
            .submit_restore(restore_request(&nth_id(5), Some(&dump), None))
            .unwrap();
        actor.wait_attempt();
        drop(actor);
        let want = if undone {
            Some(Reason::RolledBack)
        } else {
            None
        };
        assert_eq!(verdict(&m, ID).reason, want, "{phase:?}");
    }
}

#[test]
fn an_external_restore_rolls_back_the_verdict_of_the_update_it_undid() {
    let m = Machine::install(external_env(), true);
    let mut req = update(ID, 81);
    req.external_backup_confirmed = true;
    assert_eq!(apply(&m.actor(), req).state, State::Succeeded);
    // The operator stops the control plane and restores their backup.
    let id = m.control_plane().id;
    m.engine.with_state(|s| {
        s.containers.get_mut(&id).unwrap().status = "exited".into();
        s.database.as_mut().unwrap().schema_version = OLD_SCHEMA;
    });
    let done = run_restore(
        &m.actor(),
        restore_request(&nth_id(2), None, Some("0.80.0")),
    );
    assert_eq!(done.state, State::Succeeded, "{done:?}");
    let undone = verdict(&m, ID);
    assert_eq!(undone.reason, Some(Reason::RolledBack), "{undone:?}");
    assert!(undone.output.contains("0.80.0"), "{}", undone.output);
}

/// An update that had already failed keeps its own reason through its restore.
#[test]
fn a_restore_leaves_a_failed_updates_verdict_as_it_was() {
    let m = Machine::install(combined_env(), false);
    let failed = apply(&m.actor(), update(ID, 81));
    let done = run_restore(
        &m.actor(),
        restore_request(&nth_id(2), failed.dump.as_deref(), Some("0.80.0")),
    );
    assert_eq!(done.state, State::Succeeded, "{done:?}");
    assert_eq!(verdict(&m, ID), failed);
}

#[test]
fn a_failed_restore_is_stored_as_a_journal_an_older_actor_reads() {
    let m = Machine::install(combined_env(), false);
    let dump = apply(&m.actor(), update(ID, 81)).dump.unwrap();
    let file = m.dir.path().join("dumps").join(format!("{dump}.dump"));
    let mut bytes = std::fs::read(&file).unwrap();
    bytes.extend_from_slice(b"garbage");
    std::fs::write(&file, &bytes).unwrap();
    let result = run_restore(&m.actor(), restore_request(&nth_id(2), Some(&dump), None));
    assert_eq!(result.state, State::Failed);
    assert_eq!(journal_format(&m, &nth_id(2)), 1);
}

#[test]
fn an_update_whose_running_schema_cannot_be_read_is_refused() {
    let m = Machine::install(combined_env(), true);
    // The running control plane's image is gone from the engine: its schema is unknown.
    m.engine.with_state(|s| {
        s.images
            .retain(|reference, _| *reference != control_image(OLD_SCHEMA))
    });
    let mut req = update(ID, 81);
    req.migrates = false;
    let result = apply(&m.actor(), req);
    assert_eq!(result.state, State::Failed, "{result:?}");
    assert_eq!(result.reason, Some(Reason::Invalid));
    assert!(
        result.output.contains("cannot be read"),
        "{}",
        result.output
    );
    assert_eq!(m.control_plane().spec.image, control_image(OLD_SCHEMA));
    assert_eq!(m.control_plane().status, "running");
    assert_eq!(m.db().schema_version, OLD_SCHEMA);
}

#[test]
fn a_migrating_update_after_an_unrestored_failure_takes_no_dump_it_could_not_restore() {
    let m = Machine::install(combined_env(), false);
    let first = apply(&m.actor(), update(ID, 81));
    assert_eq!(first.state, State::Failed);
    let dumps = m.dump_files();
    let result = apply(&m.actor(), update(&nth_id(2), 82));
    assert_eq!(result.state, State::Failed, "{result:?}");
    assert_eq!(result.reason, Some(Reason::BackupFailed));
    assert!(
        result.output.contains("restore the dump"),
        "{}",
        result.output
    );
    assert_eq!(
        m.dump_files(),
        dumps,
        "the first update's dump is kept, no other taken"
    );
    assert_eq!(
        last_line(&first.output),
        format!(
            "docker exec quasar-recovery quasar-recovery restore --dump {} --to 0.80.0",
            first.dump.clone().unwrap()
        )
    );
    // The first update's way back still works.
    let restored = run_restore(
        &m.actor(),
        restore_request(&nth_id(3), first.dump.as_deref(), Some("0.80.0")),
    );
    assert_eq!(restored.state, State::Succeeded, "{restored:?}");
}

/// A fresh install started with `QUASAR_AWAIT_RESTORE=1`, awaiting a pre-RH-06 dump.
fn awaiting_restore() -> Machine {
    let mut env = combined_env();
    env.insert("QUASAR_AWAIT_RESTORE".into(), "1".into());
    Machine::install(env, true)
}

const IMPORT: &str = "import-20260925T090000Z";

/// An old stack's `pg_dump --format=custom`, at a schema older than this install's.
fn old_stack() -> FakeDatabase {
    FakeDatabase {
        schema_version: 74,
        dirty: false,
        rows: "accounts, apps and saves".into(),
        size_bytes: 900_000_000,
    }
}

/// What `restore --dump -` leaves for the actor: the operator's file, with no record.
fn put_import(m: &Machine, bytes: &[u8]) {
    std::fs::create_dir_all(m.dir.path().join("dumps")).unwrap();
    std::fs::write(
        m.dir.path().join("dumps").join(format!("{IMPORT}.dump")),
        bytes,
    )
    .unwrap();
}

fn hold_reason(m: &Machine) -> Option<String> {
    let raw = std::fs::read(m.dir.path().join("database-hold.json")).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    v["reason"].as_str().map(str::to_owned)
}

#[test]
fn a_pre_rh06_dump_is_restored_into_a_fresh_install_before_its_first_boot() {
    let m = awaiting_restore();
    // Postgres runs; no control plane boots until the restore, so the database is
    // untouched, and no agent either: it would have nothing to enroll with.
    let state = m.engine.state();
    assert!(state.container_named(names::POSTGRES).is_some());
    assert!(state.container_named(names::CONTROL_PLANE).is_none());
    assert!(state.container_named(names::NODE_AGENT).is_none());
    assert_eq!(m.db().schema_version, 0, "the database never booted");
    assert_eq!(hold_reason(&m).as_deref(), Some("await_restore"));
    // A further start keeps holding it.
    m.actor().resume().unwrap();
    assert!(m
        .engine
        .state()
        .container_named(names::CONTROL_PLANE)
        .is_none());

    put_import(&m, &dump_bytes(&old_stack()));
    let result = run_restore(&m.actor(), restore_request(&nth_id(2), Some(IMPORT), None));
    assert_eq!(result.state, State::Succeeded, "{result:?}");
    assert!(
        result.output.contains("Add host")
            && result.output.contains("old node name")
            && result.output.contains("its agent takes back as"),
        "{}",
        result.output
    );
    // The installed control plane booted on the restored data and migrated it forward.
    assert_eq!(m.db().rows, "accounts, apps and saves");
    assert_eq!(m.db().schema_version, OLD_SCHEMA);
    assert_eq!(m.control_plane().spec.image, control_image(OLD_SCHEMA));
    assert_eq!(m.control_plane().status, "running");
    assert!(m
        .engine
        .state()
        .container_named(names::NODE_AGENT)
        .is_some());
    // The old install's hosts were set offline by the load, so they re-enroll.
    assert_eq!(m.engine.state().imported_hosts_set_offline, 1);
    assert!(!m.dir.path().join("database-hold.json").exists());
    // The operator's copy is gone, and an import is never listed as a pre-update dump.
    assert!(m.dump_files().is_empty(), "{:?}", m.dump_files());
    assert!(m.actor().status_operator(None).dumps.is_empty());
    let floor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(m.dir.path().join("schema-floor.json")).unwrap())
            .unwrap();
    assert_eq!(floor["schema_version"], OLD_SCHEMA);
    m.never_an_older_control_plane("after the fresh restore");

    // The machine is whole: a further start changes nothing.
    let settled = m.engine.state().by_name();
    m.actor().resume().unwrap();
    assert_eq!(m.engine.state().by_name(), settled);

    // Once the control plane has booted, an import is refused before anything is read.
    put_import(&m, &dump_bytes(&old_stack()));
    let refused = m
        .actor()
        .submit_restore(restore_request(&nth_id(3), Some(IMPORT), None))
        .unwrap_err();
    assert_eq!(refused.reason, Reason::Invalid);
    assert!(
        refused.message.contains("fresh install") && refused.message.contains("uninstall --purge"),
        "{}",
        refused.message
    );
    assert_eq!(m.db().rows, "accounts, apps and saves");
}

/// Boots an awaiting install, loads an import, then asks for a second one on an engine
/// of `kind` whose socket the install recorded as `socket`: the refusal's text (#589).
fn second_import_refusal(kind: quasar_runtime::EngineKind, socket: &str) -> String {
    second_import_refusal_with(kind, socket, |_| {})
}

/// The same, after `adjust` has changed the engine (the seed's fate).
fn second_import_refusal_with(
    kind: quasar_runtime::EngineKind,
    socket: &str,
    adjust: impl FnOnce(&quasar_recovery::engine::FakeEngine),
) -> String {
    let m = awaiting_restore();
    put_import(&m, &dump_bytes(&old_stack()));
    let first = run_restore(&m.actor(), restore_request(&nth_id(2), Some(IMPORT), None));
    assert_eq!(first.state, State::Succeeded, "{first:?}");
    let dir = quasar_recovery::machine::MachineDir::new(m.dir.path());
    let mut machine = dir.load_machine().unwrap().unwrap();
    machine.inputs.docker_socket = socket.into();
    dir.machine().store(&machine).unwrap();
    m.engine.with_state(|s| s.host.kind = kind);
    adjust(&m.engine);
    put_import(&m, &dump_bytes(&old_stack()));
    m.actor()
        .submit_restore(restore_request(&nth_id(3), Some(IMPORT), None))
        .unwrap_err()
        .message
}

#[test]
fn the_refused_import_names_an_uninstall_that_runs_for_the_engine_the_install_is_on() {
    use quasar_runtime::EngineKind::{Docker, Podman};
    let cases = [
        (Docker, "/var/run/docker.sock", "docker run --rm -it --security-opt label=disable -v /var/run/docker.sock:/var/run/docker.sock "),
        (Docker, "/run/user/1001/docker.sock", "docker run --rm -it --security-opt label=disable -v /run/user/1001/docker.sock:/var/run/docker.sock "),
        (Podman, "/run/user/1001/podman/podman.sock", "podman run --rm -it --security-opt label=disable -v /run/user/1001/podman/podman.sock:/var/run/docker.sock "),
    ];
    for (kind, socket, start) in cases {
        let message = second_import_refusal(kind, socket);
        assert!(message.contains(start), "{message}");
        // The seed goes the way it was started: a Podman seed is a unit that restarts a
        // removed container, so `systemctl stop` comes before any `podman rm -f`.
        if kind == Podman {
            let stop = message.find("systemctl stop quasar-seed").expect(&message);
            assert!(
                message.find("podman rm -f").is_none_or(|rm| stop < rm),
                "{message}"
            );
        } else {
            assert!(message.contains("docker rm -f quasar-seed"), "{message}");
        }
        assert!(message.contains(" uninstall --purge`"), "{message}");
        assert!(
            message.contains("quasar-recovery@sha256:") || message.contains("<registry>"),
            "{message}"
        );
        // The refused form: `uninstall` stops the actor, so it cannot run inside it.
        assert!(
            !message.contains("exec quasar-recovery quasar-recovery uninstall"),
            "{message}"
        );
    }
}

#[test]
fn the_seed_clause_follows_the_seed_a_redeploy_gave_a_new_id_and_is_dropped_without_one() {
    use quasar_runtime::EngineKind::Docker;
    let sock = "/var/run/docker.sock";
    // A stack manager's redeploy: the seed has a new id (and name), the recorded one is gone.
    let moved = second_import_refusal_with(Docker, sock, |engine| {
        engine.with_state(|s| {
            let mut seed = s.containers.remove(SEED_ID).expect("the seed");
            seed.id = "5eed999999999999999999999999999999999999999999999999999999999999".into();
            seed.spec.name = "quasar-seed-2".into();
            s.containers.insert(seed.id.clone(), seed);
        })
    });
    assert!(moved.contains("docker rm -f quasar-seed-2"), "{moved}");
    // No seed on the machine: no clause, and no invented name.
    let gone = second_import_refusal_with(Docker, sock, |engine| {
        engine.with_state(|s| {
            s.containers.remove(SEED_ID);
        })
    });
    assert!(!gone.contains("first remove the seed"), "{gone}");
    assert!(gone.contains(" uninstall --purge`"), "{gone}");
}

#[test]
fn a_dump_newer_than_the_fresh_install_or_corrupt_is_refused_before_it_is_loaded() {
    let m = awaiting_restore();
    for (n, bytes, why) in [
        (
            4,
            dump_bytes(&FakeDatabase {
                schema_version: 90,
                ..Default::default()
            }),
            "newer than this install",
        ),
        (
            5,
            b"-- PostgreSQL database dump\nCREATE TABLE".to_vec(),
            "custom-format",
        ),
        // A truncated archive: `pg_restore` cannot read it through.
        (6, b"PGDMP truncated".to_vec(), "corrupt"),
        (
            7,
            dump_bytes(&FakeDatabase {
                schema_version: 70,
                dirty: true,
                ..Default::default()
            }),
            "dirty",
        ),
    ] {
        put_import(&m, &bytes);
        m.engine.with_state(|s| {
            s.db_failures.clear();
            if n == 6 {
                s.db_failures.insert(
                    "db-inspect".into(),
                    (
                        1,
                        "pg_restore: error: could not read from input file: end of file\n".into(),
                    ),
                );
            }
        });
        let result = run_restore(&m.actor(), restore_request(&nth_id(n), Some(IMPORT), None));
        assert_eq!(result.state, State::Failed, "{why}");
        assert!(result.output.contains(why), "{why}: {}", result.output);
        assert!(
            result.output.contains("Nothing was changed")
                && result.output.contains("run the same command again with it"),
            "{why}: {}",
            result.output
        );
        assert_eq!(m.db().schema_version, 0, "{why}: the database was touched");
        assert!(
            m.engine
                .state()
                .container_named(names::CONTROL_PLANE)
                .is_none(),
            "{why}"
        );
        assert_eq!(hold_reason(&m).as_deref(), Some("await_restore"), "{why}");
        assert!(m.dump_files().is_empty(), "{why}: {:?}", m.dump_files());
    }
    // The install still awaits its restore, and a good dump then loads.
    m.engine.with_state(|s| s.db_failures.clear());
    put_import(&m, &dump_bytes(&old_stack()));
    let result = run_restore(&m.actor(), restore_request(&nth_id(8), Some(IMPORT), None));
    assert_eq!(result.state, State::Succeeded, "{result:?}");
    assert_eq!(m.db().rows, "accounts, apps and saves");
}

#[test]
fn an_import_is_refused_where_it_does_not_belong() {
    // An install that did not await a restore has booted its control plane.
    let m = Machine::install(combined_env(), true);
    put_import(&m, &dump_bytes(&old_stack()));
    let refused = m
        .actor()
        .submit_restore(restore_request(&nth_id(2), Some(IMPORT), None))
        .unwrap_err();
    assert!(
        refused.message.contains("QUASAR_AWAIT_RESTORE=1"),
        "{}",
        refused.message
    );
    // An import starts the installed control plane: there is no version to name.
    let m = awaiting_restore();
    put_import(&m, &dump_bytes(&old_stack()));
    let refused = m
        .actor()
        .submit_restore(restore_request(&nth_id(3), Some(IMPORT), Some("0.3.0")))
        .unwrap_err();
    assert!(
        refused.message.contains("without --to"),
        "{}",
        refused.message
    );
    // An operator's own database is never loaded by Quasar.
    let m = Machine::install(external_env(), true);
    put_import(&m, &dump_bytes(&old_stack()));
    let refused = m
        .actor()
        .submit_restore(restore_request(&nth_id(4), Some(IMPORT), None))
        .unwrap_err();
    assert!(
        refused.message.contains("your own tools"),
        "{}",
        refused.message
    );
}

#[test]
fn an_import_interrupted_at_any_phase_is_settled_and_can_be_run_again() {
    for phase in [
        RestorePhase::Checking,
        RestorePhase::Stopping,
        RestorePhase::Loading,
        RestorePhase::Starting,
        RestorePhase::Verifying,
    ] {
        let at = format!("{phase:?}");
        let m = awaiting_restore();
        put_import(&m, &dump_bytes(&old_stack()));
        let point = restore::crash_point(phase);
        let actor = m.actor_with(|c| {
            c.crash_after = Some(Box::new(move |component, p| {
                component == restore::COMPONENT && p == point
            }))
        });
        let id = nth_id(5);
        actor
            .submit_restore(restore_request(&id, Some(IMPORT), None))
            .unwrap();
        actor.wait_attempt();
        drop(actor);
        m.actor().resume().unwrap();
        let result = m.actor().status_operator(Some(&id)).result.unwrap();
        m.never_an_older_control_plane(&at);
        if phase == RestorePhase::Checking {
            assert_eq!(result.reason, Some(Reason::Interrupted), "{at}: {result:?}");
            assert_eq!(m.db().schema_version, 0, "{at}");
            assert!(
                m.engine
                    .state()
                    .container_named(names::CONTROL_PLANE)
                    .is_none(),
                "{at}"
            );
            // The command is run again, with the file.
            put_import(&m, &dump_bytes(&old_stack()));
            let again = run_restore(&m.actor(), restore_request(&nth_id(6), Some(IMPORT), None));
            assert_eq!(again.state, State::Succeeded, "{at}: {again:?}");
        } else {
            assert_eq!(result.state, State::Succeeded, "{at}: {result:?}");
        }
        assert_eq!(m.db().rows, "accounts, apps and saves", "{at}");
        assert_eq!(m.db().schema_version, OLD_SCHEMA, "{at}");
        assert_eq!(m.control_plane().status, "running", "{at}");
        assert!(!m.dir.path().join("database-hold.json").exists(), "{at}");
        assert!(m.dump_files().is_empty(), "{at}: {:?}", m.dump_files());
    }
}

#[test]
fn an_import_whose_load_fails_keeps_the_control_plane_off_until_it_is_run_again() {
    let m = awaiting_restore();
    put_import(&m, &dump_bytes(&old_stack()));
    m.engine.with_state(|s| {
        s.db_failures.insert(
            "db-import".into(),
            (
                1,
                "pg_restore: error: could not execute query: disk full\n".into(),
            ),
        );
    });
    let result = run_restore(&m.actor(), restore_request(&nth_id(2), Some(IMPORT), None));
    assert_eq!(result.state, State::Failed, "{result:?}");
    assert!(
        result.output.contains("Run the same command again"),
        "{}",
        result.output
    );
    assert!(hold_reason(&m).is_some());
    m.engine.restart_daemon();
    m.actor().resume().unwrap();
    assert!(m
        .engine
        .state()
        .container_named(names::CONTROL_PLANE)
        .is_none());

    m.engine.with_state(|s| s.db_failures.clear());
    put_import(&m, &dump_bytes(&old_stack()));
    let again = run_restore(&m.actor(), restore_request(&nth_id(3), Some(IMPORT), None));
    assert_eq!(again.state, State::Succeeded, "{again:?}");
    assert_eq!(m.db().rows, "accounts, apps and saves");
    assert_eq!(m.db().schema_version, OLD_SCHEMA);
}

#[test]
fn only_the_operator_socket_takes_a_restore() {
    let m = Machine::install(combined_env(), false);
    let dump = apply(&m.actor(), update(ID, 81)).dump.unwrap();
    let actor = m.actor();
    assert!(actor.serve().is_empty());
    let body = serde_json::to_string(&restore_request(&nth_id(2), Some(&dump), None)).unwrap();
    let control = m.knobs.sockets.join("control/control.sock");
    let (code, answer) =
        quasar_recovery::operator::call(&control, "POST", "/v1/submit", Some(&body)).unwrap();
    assert_eq!(code, 400, "{answer}");
    assert!(answer.contains("operator's command"), "{answer}");

    // The operator socket as main.rs serves it (its real path is inside the actor's own
    // container, outside the socket volume), on a path of this test's own.
    let dir = std::env::temp_dir().join(format!("qr-op-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let operator = dir.join("operator.sock");
    let _ = std::fs::remove_file(&operator);
    let listener = std::os::unix::net::UnixListener::bind(&operator).unwrap();
    {
        let actor = actor.clone();
        std::thread::spawn(move || quasar_recovery::operator::serve(listener, actor));
    }
    let (code, answer) =
        quasar_recovery::operator::call(&operator, "POST", "/v1/restore", Some(&body)).unwrap();
    assert_eq!(code, 202, "{answer}");
    actor.wait_attempt();
    let (code, answer) = quasar_recovery::operator::call(
        &operator,
        "GET",
        &format!("/v1/status?request_id={}", nth_id(2)),
        None,
    )
    .unwrap();
    assert_eq!(code, 200);
    let status: quasar_recovery::socket::Status = serde_json::from_str(&answer).unwrap();
    assert_eq!(status.result.unwrap().state, State::Succeeded);
    assert_eq!(
        actor
            .status_operator(Some(&nth_id(2)))
            .result
            .unwrap()
            .state,
        State::Succeeded,
        "the restore is the operator's"
    );
    // The control socket never sees the operator's attempt.
    let (_, answer) = quasar_recovery::operator::call(
        &control,
        "GET",
        &format!("/v1/status?request_id={}", nth_id(2)),
        None,
    )
    .unwrap();
    let status: quasar_recovery::socket::Status = serde_json::from_str(&answer).unwrap();
    assert!(status.result.is_none());
    // Nor does a replacement request on the operator socket become a restore.
    let replace = serde_json::to_string(&update(&nth_id(3), 81)).unwrap();
    let (code, answer) =
        quasar_recovery::operator::call(&operator, "POST", "/v1/restore", Some(&replace)).unwrap();
    assert_eq!(code, 400, "{answer}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The request fields #364 added, as a finished journal stores its request: none, so an
/// older actor, whose `Request` denies unknown fields, reads it.
fn stored_request_keys(m: &Machine, id: &str) -> Vec<String> {
    let raw = std::fs::read(m.dir.path().join("journal").join(format!("{id}.json"))).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    v["request"].as_object().unwrap().keys().cloned().collect()
}

#[test]
fn a_finished_journal_stores_only_the_request_an_older_actor_reads() {
    let m = Machine::install(combined_env(), false);
    let failed = apply(&m.actor(), update(ID, 81));
    assert_eq!(failed.state, State::Failed);
    // The restore command it fed is in the output all the same.
    assert!(
        last_line(&failed.output).ends_with("--to 0.80.0"),
        "{}",
        failed.output
    );
    let keys = stored_request_keys(&m, ID);
    assert!(!keys.iter().any(|k| k == "from_version"), "{keys:?}");

    let dump = failed.dump.unwrap();
    assert_eq!(
        run_restore(&m.actor(), restore_request(&nth_id(2), Some(&dump), None)).state,
        State::Succeeded
    );
    let again = run_restore(
        &m.actor(),
        restore::request_again(nth_id(3), Some(dump), None, true),
    );
    assert_eq!(again.state, State::Succeeded, "{again:?}");
    let keys = stored_request_keys(&m, &nth_id(3));
    assert!(!keys.iter().any(|k| k == "force_again"), "{keys:?}");
    assert_eq!(journal_format(&m, &nth_id(3)), 1);
}

#[test]
fn a_migrating_control_plane_that_never_started_is_removed_on_quasars_own_database() {
    let m = Machine::install(combined_env(), false);
    m.engine.with_state(|s| {
        s.behaviour.insert(
            control_image(81),
            Behaviour {
                refuse_start: Some("the engine refused the start".into()),
                ..Default::default()
            },
        );
    });
    let result = apply(&m.actor(), update(ID, 81));
    assert_eq!(result.state, State::Failed, "{result:?}");
    assert_eq!(result.reason, Some(Reason::NeverStarted), "{result:?}");
    assert!(
        result.output.contains("It was removed"),
        "{}",
        result.output
    );
    let dump = result.dump.clone().expect("the dump was taken first");
    assert!(
        last_line(&result.output)
            .starts_with("docker exec quasar-recovery quasar-recovery restore --dump"),
        "{}",
        result.output
    );
    let leftover = |m: &Machine| {
        m.engine
            .state()
            .containers
            .values()
            .any(|c| c.spec.image == control_image(81))
    };
    assert!(
        !leftover(&m),
        "the created control plane is left for a resume to start"
    );
    // A restart starts nothing that would migrate the database outside the attempt.
    m.engine.restart_daemon();
    let _ = m.actor().resume();
    assert!(!leftover(&m));
    assert_eq!(m.db().schema_version, OLD_SCHEMA, "no migration ran");
    m.never_an_older_control_plane("after the restart");

    // The printed restore is the way back.
    let back = run_restore(
        &m.actor(),
        restore_request(&nth_id(2), Some(&dump), Some("0.80.0")),
    );
    assert_eq!(back.state, State::Succeeded, "{back:?}");
    assert_eq!(m.control_plane().spec.image, control_image(OLD_SCHEMA));
    assert_eq!(m.control_plane().status, "running");
}

/// A migrating update that stopped at `phase` after moving the recovery actor, settled by
/// the previous actor, whose successor is gone (#794).
fn settled_by_the_previous_actor(phase: Phase) -> (Machine, AttemptResult) {
    let m = Machine::install(combined_env(), true);
    let actor = m.actor_with(|c| {
        c.crash_after = Some(Box::new(move |component, p| {
            component == "control-plane" && p == phase
        }))
    });
    actor
        .submit(Caller::ControlPlane, update(ID, 81))
        .unwrap_or_else(|r| panic!("refused: {r:?}"));
    actor.wait_attempt();
    drop(actor);

    let path = m.dir.path().join("journal").join(format!("{ID}.json"));
    let mut journal: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let steps = journal["steps"].as_array_mut().unwrap();
    assert_eq!(steps[0]["phase"], serde_json::to_value(phase).unwrap());
    assert_eq!(steps[0]["migrating"], true);
    let mut moved = steps[0].clone();
    moved["name"] = "recovery-actor".into();
    moved["phase"] = "done".into();
    moved["migrating"] = false.into();
    moved["old_container"] = m.actor_id.clone().into();
    moved["new_container"] = "a-successor-that-is-gone".into();
    steps.insert(0, moved);
    std::fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();

    let actor = m.actor();
    actor.resume().unwrap();
    let result = actor.status_for(Some(ID)).result.unwrap();
    m.never_an_older_control_plane(&format!("{phase:?}"));
    (m, result)
}

#[test]
fn a_yield_to_nobody_interrupts_a_migrating_update_while_the_old_control_plane_runs() {
    let (m, result) = settled_by_the_previous_actor(Phase::Dumping);
    assert_eq!(result.state, State::Failed, "{result:?}");
    assert_eq!(result.reason, Some(Reason::Interrupted), "{result:?}");
    assert_eq!(m.control_plane().spec.image, control_image(OLD_SCHEMA));
    assert_eq!(m.control_plane().status, "running");
    assert_eq!(m.db().schema_version, OLD_SCHEMA);
    assert_eq!(m.dump_files(), Vec::<String>::new());
}

#[test]
fn a_yield_to_nobody_finishes_a_migrating_update_past_the_old_control_plane() {
    let (m, result) = settled_by_the_previous_actor(Phase::OldKept);
    assert_eq!(result.state, State::Succeeded, "{result:?}");
    assert!(result.dump.is_some(), "{result:?}");
    assert_eq!(m.control_plane().spec.image, control_image(81));
    assert_eq!(m.control_plane().status, "running");
    assert_eq!(m.db().schema_version, 81);
}
