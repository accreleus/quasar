use super::*;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

fn manifest(appid: &str) -> String {
    format!(
        r#""AppState" {{ "appid" "{appid}" "name" "Game {appid}" "installdir" "g{appid}" "SizeOnDisk" "1" "StateFlags" "4" }}"#
    )
}

fn put(dir: &Path, appid: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join(format!("appmanifest_{appid}.acf")),
        manifest(appid),
    )
    .unwrap();
}

fn request(mounts: Vec<(usize, Vec<&str>)>) -> HelperRequest {
    HelperRequest {
        remaining_entries: 512,
        max_manifest_bytes: 1 << 20,
        budget_ms: 60_000,
        mounts: mounts
            .into_iter()
            .map(|(index, paths)| HelperMount {
                index,
                paths: paths.into_iter().map(str::to_owned).collect(),
            })
            .collect(),
    }
}

fn far() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

fn appids(reply: &HelperReply) -> Vec<Vec<String>> {
    reply
        .mounts
        .iter()
        .map(|m| m.entries.iter().map(|e| e.external_id.clone()).collect())
        .collect()
}

#[test]
fn walk_reads_only_the_mapped_paths_of_each_mount() {
    let base = tempfile::tempdir().unwrap();
    put(&base.path().join("0/steamapps"), "100");
    put(&base.path().join("0/unmapped/steamapps"), "999");
    put(&base.path().join("3/SteamLibrary/steamapps"), "200");
    let reply = walk(
        base.path(),
        &request(vec![
            (0, vec!["steamapps"]),
            (3, vec!["SteamLibrary/steamapps", "absent/steamapps"]),
        ]),
        far(),
    );
    assert_eq!(appids(&reply), vec![vec!["100"], vec!["200"]]);
    assert!(reply
        .mounts
        .iter()
        .all(|m| !m.unreadable && m.unreadable_folders == 0));
}

#[test]
fn walk_never_follows_a_symlink_at_any_component() {
    let base = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    put(&outside.path().join("steamapps"), "666");
    put(&outside.path().join("x"), "667");
    let mount = base.path().join("0");
    fs::create_dir_all(mount.join("real")).unwrap();
    // A middle component, the steamapps folder itself, and one manifest file.
    symlink(outside.path(), mount.join("mid")).unwrap();
    symlink(outside.path().join("x"), mount.join("real/steamapps")).unwrap();
    fs::create_dir_all(mount.join("lib/steamapps")).unwrap();
    symlink(
        outside.path().join("x/appmanifest_667.acf"),
        mount.join("lib/steamapps/appmanifest_668.acf"),
    )
    .unwrap();
    // The mount root itself.
    symlink(outside.path(), base.path().join("1")).unwrap();
    let reply = walk(
        base.path(),
        &request(vec![
            (0, vec!["mid/steamapps", "real/steamapps", "lib/steamapps"]),
            (1, vec!["steamapps"]),
        ]),
        far(),
    );
    assert_eq!(appids(&reply), vec![Vec::<String>::new(), vec![]]);
    assert!(
        reply.mounts[1].unreadable,
        "a symlinked mount root is not opened"
    );
}

#[test]
fn walk_refuses_a_folder_swapped_for_a_symlink_after_the_agent_mapped_it() {
    let base = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    put(&outside.path().join("steamapps"), "777");
    let lib: PathBuf = base.path().join("0/lib");
    put(&lib.join("steamapps"), "100");
    // The agent mapped and vetted `lib/steamapps`; the tree changes before the helper reads.
    let req = request(vec![(0, vec!["lib/steamapps"])]);
    fs::rename(&lib, base.path().join("0/lib-old")).unwrap();
    symlink(outside.path(), &lib).unwrap();
    let reply = walk(base.path(), &req, far());
    assert_eq!(appids(&reply), vec![Vec::<String>::new()]);
}

#[test]
fn walk_refuses_dot_dot_in_a_path() {
    let base = tempfile::tempdir().unwrap();
    put(&base.path().join("1/steamapps"), "300");
    fs::create_dir_all(base.path().join("0")).unwrap();
    let reply = walk(
        base.path(),
        &request(vec![(0, vec!["../1/steamapps"])]),
        far(),
    );
    assert_eq!(appids(&reply), vec![Vec::<String>::new()]);
}

#[test]
fn walk_stops_at_the_shared_entry_budget_and_counts_unusable_manifests() {
    let base = tempfile::tempdir().unwrap();
    put(&base.path().join("0/a"), "1");
    put(&base.path().join("0/b"), "2");
    put(&base.path().join("1/c"), "3");
    fs::write(base.path().join("1/c/appmanifest_4.acf"), "not vdf {").unwrap();
    let mut req = request(vec![(0, vec!["a", "b"]), (1, vec!["c"])]);
    req.remaining_entries = 1;
    let reply = walk(base.path(), &req, far());
    assert_eq!(appids(&reply).concat().len(), 1);

    req.remaining_entries = 10;
    req.max_manifest_bytes = 4096;
    let reply = walk(base.path(), &req, far());
    assert_eq!(
        reply.mounts[1].unreadable_folders, 1,
        "a malformed manifest is unreadable"
    );
}

#[test]
fn walk_counts_folders_past_the_deadline_as_unreadable() {
    let base = tempfile::tempdir().unwrap();
    put(&base.path().join("0/a"), "1");
    let reply = walk(base.path(), &request(vec![(0, vec!["a"])]), Instant::now());
    assert_eq!(reply.mounts[0].unreadable_folders, 1);
    assert!(reply.mounts[0].entries.is_empty());
}

#[test]
fn helper_main_refuses_a_bad_request() {
    assert_eq!(helper_main(&[]), 2);
    assert_eq!(helper_main(&["{".into()]), 2);
}

pub(crate) fn read_request(index: usize, source: &str, deadline: Instant) -> MountReadRequest {
    MountReadRequest {
        mount_index: index,
        source: PathBuf::from(source),
        bind_spec: format!("{source}:/scan/{index}:ro"),
        relative_paths: vec!["SteamLibrary/steamapps".into()],
        remaining_entries: 64,
        max_manifest_bytes: 1 << 20,
        deadline,
        uid_gid: (1000, 1001),
    }
}

#[test]
fn plan_binds_each_source_read_only_at_its_index_as_the_home_owner() {
    let now = Instant::now();
    let deadline = now + Duration::from_millis(4200);
    let reqs = [
        read_request(0, "/srv/games", deadline),
        read_request(5, "/mnt/disk2", deadline),
    ];
    let run = plan(&reqs, now).unwrap();
    assert_eq!(
        run.binds,
        vec![
            ReadOnlyHostBind {
                source: "/srv/games".into(),
                target: "/scan/0".into()
            },
            ReadOnlyHostBind {
                source: "/mnt/disk2".into(),
                target: "/scan/5".into()
            },
        ]
    );
    assert_eq!((run.uid, run.gid), (1000, 1001));
    assert_eq!(run.entrypoint, vec!["/usr/bin/timeout"]);
    assert_eq!(&run.command[..3], &["5s", AGENT_BINARY, HELPER_ARG]);
    let sent: HelperRequest = serde_json::from_str(&run.command[3]).unwrap();
    assert_eq!(sent.budget_ms, 4200);
    assert_eq!(sent.mounts[1].index, 5);
    assert_eq!(sent.mounts[1].paths, vec!["SteamLibrary/steamapps"]);
}

#[test]
fn plan_refuses_uid_0_too_many_mounts_and_a_spent_deadline() {
    let now = Instant::now();
    let deadline = now + Duration::from_secs(1);
    let mut root = read_request(0, "/srv/games", deadline);
    root.uid_gid = (0, 0);
    assert_eq!(plan(&[root], now), Err("uid 0"));
    let nine: Vec<_> = (0..9)
        .map(|i| read_request(i, "/srv/games", deadline))
        .collect();
    assert_eq!(plan(&nine, now), Err("too many mounts"));
    assert_eq!(
        plan(&[read_request(0, "/srv/games", now)], now),
        Err("deadline passed")
    );
}

#[test]
fn concurrent_scans_get_distinct_helper_names_and_operations() {
    let names: HashSet<_> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..8)
            .map(|_| s.spawn(|| helper_identity("img".into())))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flat_map(|h| [h.name, h.operation])
    .collect();
    assert_eq!(names.len(), 16);
}
