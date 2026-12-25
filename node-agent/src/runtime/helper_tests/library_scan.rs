//! The library-scan helper profile (amendment 115) against the scripted Engine double:
//! the realized create body, the uid-0 refusal, the unjournaled output and its cap,
//! removal on every way out of a scan, and boot retirement after a crash.

use super::*;
use crate::runtime::LibraryScanStart;
use crate::session::library_scan::helper::{helper_identity, plan, tests::read_request, Teardown};
use crate::session::library_scan::{HelperMountReader, MountReadError, MountReader};
use std::time::Instant;

const IMAGE: &str = "quasar-agent:test";

fn deadline(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms)
}

fn reply_logs(engine: &Engine, stdout: Vec<u8>, exit: i64) {
    let mut s = engine.state.lock().unwrap();
    s.logs = vec![(1, stdout), (2, b"/srv/games: secret path".to_vec())];
    s.exit = Some(exit);
}

fn started(start: LibraryScanStart) -> OwnedHelperId {
    let LibraryScanStart::Started(id) = start else {
        panic!("not started: {start:?}")
    };
    id
}

fn reader(engine: &Engine) -> HelperMountReader {
    HelperMountReader::with_engine(engine.client(), IMAGE.into())
}

/// Every file in the helper journal directory: journals, lock files and temporaries.
fn helper_files(engine: &Engine) -> Vec<String> {
    let helpers = engine
        .config
        .image_state_path
        .as_ref()
        .unwrap()
        .join("helpers");
    match std::fs::read_dir(helpers) {
        Ok(dir) => dir
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn lock_file(engine: &Engine, operation: &str) -> std::path::PathBuf {
    let key: String = Sha256::digest(operation.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let state = engine.config.image_state_path.as_ref().unwrap();
    state.join("helpers").join(format!("{key}.lock"))
}

fn only_intent(engine: &Engine) -> HelperIntent {
    let helpers = engine
        .config
        .image_state_path
        .as_ref()
        .unwrap()
        .join("helpers");
    let mut intents: Vec<HelperIntent> = std::fs::read_dir(helpers)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_none())
        .map(|e| serde_json::from_slice(&std::fs::read(e.path()).unwrap()).unwrap())
        .collect();
    assert_eq!(intents.len(), 1);
    intents.pop().unwrap()
}

#[test]
fn the_realized_create_body_is_only_the_referenced_sources_read_only_as_the_home_owner() {
    let engine = Engine::new();
    engine.state.lock().unwrap().keep_running = true;
    let client = engine.client();
    let d = deadline(4000);
    let run = plan(
        &[
            read_request(0, "/srv/games", d),
            read_request(2, "/mnt/disk2", d),
        ],
        Instant::now(),
    )
    .unwrap();
    let id = client
        .run_library_scan(helper_identity(IMAGE.into()), run)
        .wait()
        .map(started)
        .unwrap();
    let body = engine.state.lock().unwrap().body.clone().unwrap();
    let host = &body["HostConfig"];
    assert_eq!(body["User"], json!("1000:1001"));
    assert_eq!(host["NetworkMode"], json!("none"));
    assert_eq!(host["ReadonlyRootfs"], json!(true));
    assert_eq!(host["Privileged"], json!(false));
    assert_eq!(host["CapDrop"], json!(["ALL"]));
    assert_eq!(host["SecurityOpt"], json!(["no-new-privileges"]));
    assert_eq!(host["Devices"], json!([]));
    assert!(host["Binds"].is_null() && host["DeviceRequests"].is_null());
    assert_eq!(
        host["Mounts"],
        json!([
            {"Type":"bind","Source":"/srv/games","Target":"/scan/0","ReadOnly":true,
             "BindOptions":{"CreateMountpoint":false}},
            {"Type":"bind","Source":"/mnt/disk2","Target":"/scan/2","ReadOnly":true,
             "BindOptions":{"CreateMountpoint":false}},
        ])
    );
    assert_eq!(body["Entrypoint"], json!(["/usr/bin/timeout"]));
    assert_eq!(body["Cmd"][2], json!("library-scan-helper"));
    let name = engine.state.lock().unwrap().name.clone();
    assert!(name.starts_with(crate::container_ownership::LIBRARY_SCAN_NAME_PREFIX));
    client.stop_diagnostic(id.clone()).wait().unwrap();
    client.cleanup_diagnostic(id).wait().unwrap();
}

#[test]
fn a_realized_bind_made_writable_is_refused() {
    let engine = Engine::new();
    engine.state.lock().unwrap().realized_mount_override = Some(json!([
        {"Type":"bind","Source":"/srv/games","Destination":"/scan/0","RW":true}
    ]));
    let run = plan(
        &[read_request(0, "/srv/games", deadline(4000))],
        Instant::now(),
    )
    .unwrap();
    let error = engine
        .client()
        .run_library_scan(helper_identity(IMAGE.into()), run)
        .wait()
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Protocol);
}

#[test]
fn uid_0_and_a_ninth_bind_are_refused_at_the_runtime_boundary() {
    let engine = Engine::new();
    let client = engine.client();
    let run = plan(
        &[read_request(0, "/srv/games", deadline(4000))],
        Instant::now(),
    )
    .unwrap();
    let mut root = run.clone();
    root.uid = 0;
    let mut nine = run.clone();
    nine.binds = (0..9)
        .map(|i| ReadOnlyHostBind {
            source: "/srv/games".into(),
            target: format!("/scan/{i}"),
        })
        .collect();
    let mut outside = run;
    outside.binds[0].target = "/etc".into();
    for refused in [root, nine, outside] {
        let error = client
            .run_library_scan(helper_identity(IMAGE.into()), refused)
            .wait()
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidConfiguration);
    }
    assert_eq!(engine.requests("POST /containers/create"), 0);
    assert_eq!(
        engine.requests("GET /version"),
        0,
        "refused before the engine"
    );
}

#[test]
fn a_scan_reads_through_one_helper_returns_the_output_and_never_journals_it() {
    let engine = Engine::new();
    let reply = json!({"mounts":[
        {"index":0,"entries":[{"external_id":"200","name":"Disk Two","install_dir":"d",
            "size_on_disk":1,"state_flags":4}],"unreadable_folders":0,"unreadable":false},
        {"index":1,"entries":[],"unreadable_folders":0,"unreadable":true}
    ]});
    let mut stdout = serde_json::to_vec(&reply).unwrap();
    // Exactly at the cap still parses: the cap is 256 KiB, not the 4 KiB journal one.
    stdout.resize(crate::runtime::MAX_LIBRARY_SCAN_STDOUT, b' ');
    reply_logs(&engine, stdout, 0);
    let d = deadline(4000);
    let results = reader(&engine).read_mounts(&[
        read_request(0, "/srv/games", d),
        read_request(1, "/mnt/disk2", d),
    ]);
    assert_eq!(
        engine.requests("POST /containers/create"),
        1,
        "one helper per scan"
    );
    let first = results[0].as_ref().unwrap();
    assert_eq!(first.entries[0].external_id, "200");
    assert_eq!(results[1], Err(MountReadError::Unreadable));
    assert_eq!(engine.requests("DELETE /containers/"), 1);
    assert!(engine.state.lock().unwrap().body.is_none());
    assert_eq!(helper_files(&engine), Vec::<String>::new());
}

fn assert_failed_and_removed(engine: &Engine, cause: &'static str, scan_ms: u64) {
    let results = reader(engine).read_mounts(&[read_request(0, "/srv/games", deadline(scan_ms))]);
    assert_eq!(results, vec![Err(MountReadError::HelperFailed(cause))]);
    assert_eq!(engine.requests("DELETE /containers/"), 1);
    assert!(engine.state.lock().unwrap().body.is_none());
}

#[test]
fn stdout_over_the_cap_fails_the_helper_and_removes_it() {
    let engine = Engine::new();
    reply_logs(
        &engine,
        vec![b' '; crate::runtime::MAX_LIBRARY_SCAN_STDOUT + 1],
        0,
    );
    assert_failed_and_removed(&engine, "output over the cap", 4000);
}

#[test]
fn a_non_zero_exit_fails_the_helper_and_removes_it() {
    let engine = Engine::new();
    reply_logs(&engine, b"{\"mounts\":[]}".to_vec(), 1);
    assert_failed_and_removed(&engine, "exit", 4000);
}

#[test]
fn unparsable_output_fails_the_helper_and_removes_it() {
    let engine = Engine::new();
    reply_logs(&engine, b"/srv/games/x".to_vec(), 0);
    assert_failed_and_removed(&engine, "unparsable reply", 4000);
}

#[test]
fn a_helper_past_the_scan_deadline_is_stopped_and_removed() {
    let mut engine = Engine::new();
    engine.config.deadline = Duration::from_secs(30);
    engine.state.lock().unwrap().keep_running = true;
    let started = Instant::now();
    assert_failed_and_removed(&engine, "timeout", 1000);
    // The scan deadline (1 s) ends the wait, not the client's 30 s deadline.
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(engine.requests(&format!("POST /containers/{ID}/stop")), 1);
}

#[test]
fn a_launch_failure_fails_the_helper() {
    let engine = Engine::new();
    engine.state.lock().unwrap().refuse_create = true;
    let results = reader(&engine).read_mounts(&[read_request(0, "/srv/games", deadline(4000))]);
    assert_eq!(results, vec![Err(MountReadError::HelperFailed("launch"))]);
    assert!(engine.state.lock().unwrap().body.is_none());
    assert_eq!(helper_files(&engine), Vec::<String>::new());
}

#[test]
fn a_panic_while_the_helper_runs_still_stops_and_removes_it() {
    let engine = Engine::new();
    engine.state.lock().unwrap().keep_running = true;
    let client = engine.client();
    let run = plan(
        &[read_request(0, "/srv/games", deadline(4000))],
        Instant::now(),
    )
    .unwrap();
    let id = client
        .run_library_scan(helper_identity(IMAGE.into()), run)
        .wait()
        .map(started)
        .unwrap();
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _teardown = Teardown { api: &client, id };
        panic!("scan panicked");
    }));
    assert!(unwound.is_err());
    assert_eq!(engine.requests(&format!("POST /containers/{ID}/stop")), 1);
    assert_eq!(engine.requests("DELETE /containers/"), 1);
    assert!(engine.state.lock().unwrap().body.is_none());
}

/// The agent dies after the helper started: the next boot stops and removes it.
#[test]
fn boot_retirement_removes_a_helper_left_running_by_a_crashed_agent() {
    let engine = Engine::new();
    engine.state.lock().unwrap().keep_running = true;
    let client = engine.client();
    let run = plan(
        &[read_request(0, "/srv/games", deadline(4000))],
        Instant::now(),
    )
    .unwrap();
    client
        .run_library_scan(helper_identity(IMAGE.into()), run)
        .wait()
        .map(started)
        .unwrap();
    drop(client);
    let restarted = engine.client();
    restarted.retire_gpu_probes().wait().unwrap();
    assert_eq!(engine.requests(&format!("POST /containers/{ID}/stop")), 1);
    assert!(engine.state.lock().unwrap().body.is_none());
    assert_eq!(helper_files(&engine), Vec::<String>::new());
}

/// The agent dies with the create reply lost (created, never started), or with the
/// start reply lost: the next boot finds the journaled name and removes the container.
#[test]
fn boot_retirement_removes_a_helper_whose_create_or_start_reply_was_lost() {
    for lose_create in [true, false] {
        let engine = Engine::new();
        {
            let mut s = engine.state.lock().unwrap();
            s.keep_running = true;
            s.lose_create = lose_create;
            s.lose_start = !lose_create;
        }
        let client = engine.client();
        let run = plan(
            &[read_request(0, "/srv/games", deadline(4000))],
            Instant::now(),
        )
        .unwrap();
        assert!(client
            .run_library_scan(helper_identity(IMAGE.into()), run)
            .wait()
            .is_err());
        drop(client);
        assert!(engine.state.lock().unwrap().body.is_some());
        engine.client().retire_gpu_probes().wait().unwrap();
        assert!(
            engine.state.lock().unwrap().body.is_none(),
            "lose_create={lose_create}"
        );
        assert_eq!(helper_files(&engine), Vec::<String>::new());
    }
}

/// A removal that failed during a scan is finished by the next scan's recovery, which
/// leaves other profiles' journals alone.
#[test]
fn the_next_scan_finishes_a_removal_an_earlier_scan_could_not() {
    let engine = Engine::new();
    {
        let mut s = engine.state.lock().unwrap();
        s.refuse_remove = true;
        s.logs = vec![(1, b"{\"mounts\":[]}".to_vec())];
        s.exit = Some(0);
    }
    let _ = reader(&engine).read_mounts(&[read_request(0, "/srv/games", deadline(4000))]);
    assert!(engine.state.lock().unwrap().body.is_some());
    let pending = only_intent(&engine);
    assert_eq!(pending.phase, HelperPhase::CleanupPending);
    // The helper's output never reaches the journal, only its exit code.
    let result = pending.result.unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert!(result.stdout.is_empty() && result.stderr.is_empty());
    engine.client().recover_library_scans().wait().unwrap();
    assert!(engine.state.lock().unwrap().body.is_none());
    assert_eq!(helper_files(&engine), Vec::<String>::new());
}

/// An older agent fails closed on a journal of a profile it does not know, so a
/// finished scan leaves none behind, whatever its outcome.
#[test]
fn a_finished_scan_leaves_no_journal_or_lock_file() {
    for case in ["ok", "exit", "timeout"] {
        let engine = Engine::new();
        match case {
            "ok" => reply_logs(&engine, b"{\"mounts\":[]}".to_vec(), 0),
            "exit" => reply_logs(&engine, b"{\"mounts\":[]}".to_vec(), 1),
            _ => engine.state.lock().unwrap().keep_running = true,
        }
        let _ = reader(&engine).read_mounts(&[read_request(0, "/srv/games", deadline(1000))]);
        assert!(engine.state.lock().unwrap().body.is_none(), "{case}");
        assert_eq!(helper_files(&engine), Vec::<String>::new(), "{case}");
    }
}

fn start_scan(client: &RuntimeClient) -> OwnedHelperId {
    let run = plan(
        &[read_request(0, "/srv/games", deadline(4000))],
        Instant::now(),
    )
    .unwrap();
    client
        .run_library_scan(helper_identity(IMAGE.into()), run)
        .wait()
        .map(started)
        .unwrap()
}

/// Waits until this process holds `count` open descriptors on `lock`: the holder's, and
/// one per operation that is waiting for it.
fn wait_for_openers(lock: &std::path::Path, count: usize) {
    use std::os::unix::fs::MetadataExt;
    let until = deadline(10_000);
    loop {
        let want = std::fs::symlink_metadata(lock).map(|m| (m.dev(), m.ino()));
        let open = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|e| std::fs::metadata(e.ok()?.path()).ok())
            .filter(|m| want.as_ref().is_ok_and(|w| *w == (m.dev(), m.ino())))
            .count();
        if open == count {
            return;
        }
        assert!(
            Instant::now() < until,
            "{open} openers of {}, want {count}",
            lock.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A second scan's recovery removes the helper of a first scan that has exited but not
/// yet cleaned up. The first scan's own stop and cleanup then find no journal.
#[test]
fn two_overlapping_scans_leave_no_lock_file() {
    let engine = Engine::new();
    reply_logs(&engine, b"{\"mounts\":[]}".to_vec(), 0);
    let client = engine.client();
    let first = start_scan(&client);
    client.recover_library_scans().wait().unwrap();
    assert!(engine.state.lock().unwrap().body.is_none());
    drop(Teardown {
        api: &client,
        id: first.clone(),
    });
    assert_eq!(helper_files(&engine), Vec::<String>::new());
    assert!(client.observe_diagnostic(first).wait().is_err());
    assert_eq!(helper_files(&engine), Vec::<String>::new());
}

/// Runs `sweep` over a running scan's journal. While it waits for that journal's lock, the
/// scan finishes, deleting both, and the files in `deleted` go too.
fn sweep_while_a_scan_finishes(
    engine: &Engine,
    sweep: fn(&RuntimeClient) -> Operation<()>,
    deleted: &[std::path::PathBuf],
) -> Result<(), RuntimeError> {
    let operation = only_intent(engine).operation;
    for path in deleted {
        std::fs::copy(helper_intent_path(engine, &operation), path).unwrap();
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let finishing = rt
        .block_on(HelperJournal::acquire(&engine.config, &operation))
        .unwrap();
    let sweeping = {
        let client = engine.client();
        std::thread::spawn(move || sweep(&client).wait())
    };
    wait_for_openers(&lock_file(engine, &operation), 2);
    for path in deleted {
        std::fs::remove_file(path).unwrap();
    }
    finishing.delete_completed().unwrap();
    drop(finishing);
    let result = sweeping.join().unwrap();
    assert_eq!(helper_files(engine), Vec::<String>::new());
    result
}

fn engine_with_a_running_scan() -> Engine {
    let engine = Engine::new();
    engine.state.lock().unwrap().keep_running = true;
    start_scan(&engine.client());
    engine
}

#[test]
fn recovery_skips_a_scan_that_finishes_while_it_waits_for_the_lock() {
    let engine = engine_with_a_running_scan();
    sweep_while_a_scan_finishes(&engine, RuntimeClient::recover_library_scans, &[]).unwrap();
}

#[test]
fn boot_retirement_skips_a_scan_that_finishes_while_it_waits_for_the_lock() {
    let engine = engine_with_a_running_scan();
    sweep_while_a_scan_finishes(&engine, RuntimeClient::retire_gpu_probes, &[]).unwrap();
}

/// Recovery opens journals in name order, so the second is listed and not yet open.
#[test]
fn recovery_skips_a_journal_deleted_after_the_listing() {
    let engine = engine_with_a_running_scan();
    let second = engine.config.image_state_path.as_ref().unwrap();
    let second = second.join("helpers/second");
    sweep_while_a_scan_finishes(&engine, RuntimeClient::recover_library_scans, &[second]).unwrap();
}

#[test]
fn boot_retirement_deletes_only_lock_files_with_no_journal_and_no_holder() {
    let engine = engine_with_a_running_scan();
    let mut completed = only_intent(&engine);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let acquire = |operation: &str| {
        rt.block_on(HelperJournal::acquire(&engine.config, operation))
            .unwrap()
    };
    completed.phase = HelperPhase::Completed;
    acquire(&completed.operation).write(&completed).unwrap();
    let held = acquire("held");
    drop(acquire("left behind"));
    let mut kept = helper_files(&engine);
    let unused = lock_file(&engine, "left behind");
    kept.retain(|name| !unused.ends_with(name));
    assert_eq!(kept.len(), 3, "{kept:?}");
    engine.client().retire_gpu_probes().wait().unwrap();
    let mut left = helper_files(&engine);
    kept.sort();
    left.sort();
    assert_eq!(left, kept);
    drop(held);
}

/// The lock file a waiter was queued on is deleted and a third operation locks a new one:
/// the waiter queues again, so it can never delete the new holder's file.
#[test]
fn a_waiter_on_a_deleted_lock_file_never_deletes_the_next_holders() {
    let engine = Engine::new();
    let operation = "library-scan-fixture";
    let lock = lock_file(&engine, operation);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let acquire = || HelperJournal::acquire(&engine.config, operation);
    let first = rt.block_on(acquire()).unwrap();
    let waiter = {
        let config = engine.config.clone();
        rt.spawn(async move {
            let journal = HelperJournal::acquire(&config, operation).await.unwrap();
            assert!(journal.read_recorded().unwrap().is_none());
        })
    };
    wait_for_openers(&lock, 2);
    first.delete_completed().unwrap();
    let next = rt.block_on(acquire()).unwrap();
    drop(first);
    wait_for_openers(&lock, 2);
    assert!(!waiter.is_finished());
    drop(next);
    rt.block_on(waiter).unwrap();
    assert_eq!(helper_files(&engine), Vec::<String>::new());
}

/// A scan finishes and deletes its journal after a GPU probe listed it: that is no
/// unreadable record, which would refuse the probe as `Busy`.
#[test]
fn a_journal_deleted_after_the_listing_is_not_a_failure() {
    let engine = Engine::new();
    engine.state.lock().unwrap().keep_running = true;
    let client = engine.client();
    start_scan(&client);
    let (records, failure) = docker::helpers::scan_journals_with_hook(&engine.config, |journal| {
        std::fs::remove_file(journal).unwrap();
    })
    .unwrap();
    assert!(records.is_empty());
    assert_eq!(failure, None);
}

/// Runs a scan that must fail after it took its lock and before any create.
fn assert_failed_start_leaves_nothing(engine: &Engine) {
    let run = plan(
        &[read_request(0, "/srv/games", deadline(4000))],
        Instant::now(),
    )
    .unwrap();
    let client = engine.client();
    client
        .run_library_scan(helper_identity(IMAGE.into()), run)
        .wait()
        .unwrap_err();
    // The name inspect is the first request made under the lock.
    assert_eq!(engine.requests("GET /containers/"), 1);
    assert_eq!(engine.requests("POST /containers/create"), 0);
    // A cancelled operation is dropped just after its caller hears of the timeout.
    let until = deadline(2000);
    while !helper_files(engine).is_empty() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(helper_files(engine), Vec::<String>::new());
}

#[test]
fn a_scan_whose_image_cannot_be_pinned_leaves_no_lock_file() {
    let engine = Engine::new();
    {
        let mut s = engine.state.lock().unwrap();
        s.podman = true;
        s.image_missing = true;
    }
    assert_failed_start_leaves_nothing(&engine);
}

#[test]
fn a_scan_cancelled_before_its_first_journal_leaves_no_lock_file() {
    let mut engine = Engine::new();
    engine.config.deadline = Duration::from_millis(500);
    let gate = Arc::new(LogGate::default());
    engine.state.lock().unwrap().pause_mutation_reply =
        Some(("GET /containers/".into(), gate.clone()));
    assert_failed_start_leaves_nothing(&engine);
    gate.released.store(true, Ordering::SeqCst);
}

/// Over-cap output, a failed helper and a timeout each leave the scan ok and incomplete,
/// keeping what the home itself holds.
#[test]
fn a_failed_helper_leaves_the_scan_ok_and_incomplete() {
    for case in ["over-cap", "exit", "timeout"] {
        let engine = Engine::new();
        match case {
            "over-cap" => reply_logs(
                &engine,
                vec![b' '; crate::runtime::MAX_LIBRARY_SCAN_STDOUT + 1],
                0,
            ),
            "exit" => reply_logs(&engine, b"{\"mounts\":[]}".to_vec(), 1),
            _ => engine.state.lock().unwrap().keep_running = true,
        }
        let dir = tempfile::tempdir().unwrap();
        let (ok, incomplete, appids, _) =
            crate::session::library_scan::tests::reporter_shape_scan(dir.path(), &reader(&engine));
        assert!(ok && incomplete, "{case}");
        assert!(appids.is_empty(), "{case}");
        assert!(engine.state.lock().unwrap().body.is_none(), "{case}");
    }
}

const MISSING: &str = "invalid mount config for type \"bind\": bind source path does not exist: ";

fn source(root: &std::path::Path, name: &str) -> String {
    root.join(name).to_string_lossy().into_owned()
}

#[test]
fn a_missing_mount_source_is_dropped_and_the_rest_read_complete() {
    let engine = Engine::new();
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = engine.state.lock().unwrap();
        s.missing_sources = vec![source(dir.path(), "overlay-steamapps")];
        // Keeps the retried container, so its realized body can be read.
        s.refuse_remove = true;
    }
    let reply = json!({"mounts":[{"index":1,"entries":[{"external_id":"200","name":"Disk Two",
        "install_dir":"d","size_on_disk":1,"state_flags":4}],"unreadable_folders":0,
        "unreadable":false}]});
    reply_logs(&engine, serde_json::to_vec(&reply).unwrap(), 0);
    let (ok, incomplete, appids, source_missing) =
        crate::session::library_scan::tests::reporter_shape_scan(dir.path(), &reader(&engine));
    assert!(ok && !incomplete);
    assert_eq!(appids, vec!["200".to_owned()]);
    assert_eq!(source_missing, 1);
    assert_eq!(engine.requests("POST /containers/create"), 2, "one retry");
    let body = engine.state.lock().unwrap().body.clone().unwrap();
    let mounts = body["HostConfig"]["Mounts"].as_array().unwrap();
    assert_eq!(mounts.len(), 1);
    assert_eq!(mounts[0]["Target"], "/scan/1");
    let request = body["Cmd"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .as_str()
        .unwrap();
    assert!(!request.contains("\"index\":0"), "{request}");
}

#[test]
fn a_missing_mount_source_scan_leaves_no_journal_or_lock_file() {
    let engine = Engine::new();
    let dir = tempfile::tempdir().unwrap();
    engine.state.lock().unwrap().missing_sources = vec![source(dir.path(), "overlay-steamapps")];
    let reply = json!({"mounts":[{"index":1,"entries":[{"external_id":"200","name":"Disk Two",
        "install_dir":"d","size_on_disk":1,"state_flags":4}],"unreadable_folders":0,
        "unreadable":false}]});
    reply_logs(&engine, serde_json::to_vec(&reply).unwrap(), 0);
    let (ok, incomplete, appids, source_missing) =
        crate::session::library_scan::tests::reporter_shape_scan(dir.path(), &reader(&engine));
    assert!(ok && !incomplete);
    assert_eq!(appids, vec!["200".to_owned()]);
    assert_eq!(source_missing, 1);
    assert_eq!(engine.requests("POST /containers/create"), 2, "one retry");
    assert!(engine.state.lock().unwrap().body.is_none());
    assert_eq!(helper_files(&engine), Vec::<String>::new());
}

#[test]
fn every_mount_source_missing_reads_nothing_and_stays_complete() {
    let engine = Engine::new();
    let dir = tempfile::tempdir().unwrap();
    engine.state.lock().unwrap().missing_sources = vec![
        source(dir.path(), "overlay-steamapps"),
        source(dir.path(), "disk2"),
    ];
    let (ok, incomplete, appids, source_missing) =
        crate::session::library_scan::tests::reporter_shape_scan(dir.path(), &reader(&engine));
    assert!(ok && !incomplete);
    assert!(appids.is_empty());
    assert_eq!(source_missing, 2);
    assert_eq!(engine.requests("POST /containers/create"), 2);
    assert_eq!(engine.requests(&format!("POST /containers/{ID}/start")), 0);
    assert!(engine.state.lock().unwrap().body.is_none());
    assert_eq!(helper_files(&engine), Vec::<String>::new());
}

#[test]
fn another_create_refusal_is_still_a_failed_helper() {
    for (status, path) in [(404, "overlay-steamapps"), (400, "elsewhere"), (400, "")] {
        let engine = Engine::new();
        let dir = tempfile::tempdir().unwrap();
        let message = if path.is_empty() {
            "invalid bind source".to_owned()
        } else {
            format!("{MISSING}{}", source(dir.path(), path))
        };
        engine.state.lock().unwrap().create_error = Some((status, message));
        let (ok, incomplete, appids, source_missing) =
            crate::session::library_scan::tests::reporter_shape_scan(dir.path(), &reader(&engine));
        assert!(ok && incomplete, "{status} {path}");
        assert!(appids.is_empty() && source_missing == 0, "{status} {path}");
        assert_eq!(
            engine.requests("POST /containers/create"),
            1,
            "{status} {path}"
        );
        assert_eq!(
            helper_files(&engine),
            Vec::<String>::new(),
            "{status} {path}"
        );
    }
}
