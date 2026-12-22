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
    assert_eq!(reply.mounts[1].unusable_manifests, 1);
    assert_eq!(reply.mounts[1].unreadable_folders, 0);
    assert_eq!(appids(&reply)[1], vec!["3".to_owned()]);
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

fn named(dir: &Path, appid: &str, name: &str, install_dir: &str) {
    fs::create_dir_all(dir).unwrap();
    let text = format!(
        "\"AppState\" {{ \"appid\" \"{appid}\" \"name\" \"{name}\" \"installdir\" \"{install_dir}\" \"SizeOnDisk\" \"1\" \"StateFlags\" \"4\" }}"
    );
    fs::write(dir.join(format!("appmanifest_{appid}.acf")), text).unwrap();
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

#[test]
fn walk_drops_an_entry_with_a_field_over_the_cap_and_reads_the_rest() {
    let base = tempfile::tempdir().unwrap();
    let dir = base.path().join("0/a");
    put(&dir, "1");
    named(&dir, "2", &"x".repeat(600), "g2");
    // 85 control characters spell 512 bytes in JSON; 86 spell 518.
    named(&dir, "3", &"\u{1}".repeat(86), "g3");
    named(&dir, "4", &"y".repeat(MAX_FIELD_JSON_BYTES - 2), "g4");
    named(&dir, "5", "Five", &"z".repeat(600));
    let reply = walk(base.path(), &request(vec![(0, vec!["a"])]), far());
    assert_eq!(sorted(appids(&reply).concat()), vec!["1", "4"]);
    assert_eq!(reply.mounts[0].long_entries, 3);
    assert_eq!(reply.mounts[0].unusable_manifests, 0);
    assert_eq!(reply.mounts[0].unreadable_folders, 0);
}

#[test]
fn the_largest_reply_fits_the_stdout_cap() {
    let field = "\u{1}".repeat((MAX_FIELD_JSON_BYTES - 2) / 6);
    assert_eq!(
        serde_json::to_string(&field).unwrap().len(),
        MAX_FIELD_JSON_BYTES
    );
    let entry = ManifestEntry {
        external_id: "9999999999".into(),
        name: field.clone(),
        install_dir: field,
        size_on_disk: u64::MAX,
        state_flags: i64::MIN,
    };
    let mounts = (0..crate::runtime::MAX_LIBRARY_SCAN_BINDS)
        .map(|i| MountReply {
            index: usize::MAX,
            entries: if i == 0 {
                vec![entry.clone(); MAX_HELPER_ENTRIES]
            } else {
                Vec::new()
            },
            unreadable_folders: usize::MAX,
            unreadable: false,
            unusable_manifests: usize::MAX,
            long_entries: usize::MAX,
        })
        .collect();
    let len = serde_json::to_vec(&HelperReply { mounts }).unwrap().len();
    assert!(len <= crate::runtime::MAX_LIBRARY_SCAN_STDOUT, "{len}");
}

#[test]
fn plan_refuses_more_entries_than_one_reply_can_carry() {
    let now = Instant::now();
    let mut req = read_request(0, "/srv/games", now + Duration::from_secs(4));
    req.remaining_entries = MAX_HELPER_ENTRIES + 1;
    assert_eq!(plan(&[req], now), Err("too many entries"));
}

#[test]
fn walk_skips_an_unusable_manifest_and_reads_every_other_one() {
    let base = tempfile::tempdir().unwrap();
    let dir = base.path().join("0/a");
    let good: Vec<String> = (100..120).map(|n| n.to_string()).collect();
    for appid in &good {
        put(&dir, appid);
    }
    fs::write(dir.join("appmanifest_7.acf"), "not vdf {").unwrap();
    fs::write(dir.join("appmanifest_8.acf"), [0xff, 0xfe, 0x00]).unwrap();
    named(&dir, "9", &"o".repeat(5000), "g9");
    let mut req = request(vec![(0, vec!["a"])]);
    req.max_manifest_bytes = 4096;
    let reply = walk(base.path(), &req, far());
    assert_eq!(sorted(appids(&reply).concat()), good);
    assert_eq!(reply.mounts[0].unusable_manifests, 3);
    assert_eq!(reply.mounts[0].unreadable_folders, 0);
}

#[test]
fn walk_never_opens_a_manifest_that_is_not_a_regular_file() {
    let base = tempfile::tempdir().unwrap();
    let dir = base.path().join("0/a");
    put(&dir, "1");
    // Opening a socket fails (ENXIO); the type check before any open skips it.
    let _socket = std::os::unix::net::UnixListener::bind(dir.join("appmanifest_2.acf")).unwrap();
    let reply = walk(base.path(), &request(vec![(0, vec!["a"])]), far());
    assert_eq!(appids(&reply), vec![vec!["1".to_owned()]]);
    assert_eq!(reply.mounts[0].unreadable_folders, 0);
    assert_eq!(reply.mounts[0].unusable_manifests, 0);
}
