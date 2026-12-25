//! The production [`MountReader`]: one owned library-scan helper container per scan
//! (amendment 115), on the agent's own image, running [`helper_main`]. The helper sees
//! only the scan's mount sources, read-only at `/scan/<mount_index>`, as the scanned
//! home's owner, with no network, no devices and no capabilities
//! (`runtime::LibraryScanRun`). It walks only the mapped relative paths, each component
//! opened with `O_NOFOLLOW`, and prints one JSON reply on stdout.
//!
//! Nothing the helper prints reaches a log above debug or `ScanReport.error`: every
//! failure is a fixed `HelperFailed` cause.

use super::{
    collect_manifests_from_fd, open_rel_dir_nofollow, DirResolveFd, ManifestEntry, MountReadError,
    MountReadOutcome, MountReadRequest, MountReader, OnUnusable,
};
use crate::runtime::{
    DiagnosticHelper, LibraryScanRun, LibraryScanStart, OwnedHelperId, ReadOnlyHostBind,
    RuntimeClient,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The agent subcommand the helper container runs.
pub const HELPER_ARG: &str = "library-scan-helper";
const AGENT_BINARY: &str = "/usr/local/bin/quasar-node-agent";
const SCAN_ROOT: &str = "/scan";
/// The most entries one helper reports, as `max_entries` is (control-api.md).
const MAX_HELPER_ENTRIES: usize = 512;
/// Cap on `name` and `install_dir` as the reply spells them, escapes included.
const MAX_FIELD_JSON_BYTES: usize = 512;
/// Worst-case JSON bytes of one entry besides its two capped fields.
const ENTRY_OVERHEAD: usize = 160;
/// Worst-case JSON bytes of one mount's reply besides its entries.
const MOUNT_OVERHEAD: usize = 200;
// The largest reply fits the stdout cap, so a long field can never fail the helper.
const _: () = assert!(
    MAX_HELPER_ENTRIES * (2 * MAX_FIELD_JSON_BYTES + ENTRY_OVERHEAD)
        + crate::runtime::MAX_LIBRARY_SCAN_BINDS * MOUNT_OVERHEAD
        <= crate::runtime::MAX_LIBRARY_SCAN_STDOUT
);

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct HelperRequest {
    remaining_entries: usize,
    max_manifest_bytes: u64,
    budget_ms: u64,
    mounts: Vec<HelperMount>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct HelperMount {
    index: usize,
    paths: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct HelperReply {
    mounts: Vec<MountReply>,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct MountReply {
    index: usize,
    entries: Vec<ManifestEntry>,
    unreadable_folders: usize,
    /// `/scan/<index>` itself could not be opened.
    unreadable: bool,
    #[serde(default)]
    unusable_manifests: usize,
    #[serde(default)]
    long_entries: usize,
}

// ── Inside the helper container ─────────────────────────────────────────────

/// `library-scan-helper <request-json>`: exit 0 with the reply on stdout, 2 on a bad
/// request. Prints nothing else.
pub fn helper_main(args: &[String]) -> i32 {
    let Some(Ok(req)) = args
        .first()
        .map(|raw| serde_json::from_str::<HelperRequest>(raw))
    else {
        return 2;
    };
    let deadline = Instant::now() + Duration::from_millis(req.budget_ms);
    let reply = walk(Path::new(SCAN_ROOT), &req, deadline);
    match serde_json::to_string(&reply) {
        Ok(json) => {
            println!("{json}");
            0
        }
        Err(_) => 1,
    }
}

/// Walk each mount's relative paths under `base/<index>`. A symlink at any component
/// is never followed (`open_rel_dir_nofollow`, then `collect_manifests_from_fd`).
fn walk(base: &Path, req: &HelperRequest, deadline: Instant) -> HelperReply {
    let mut budget = req.remaining_entries;
    let mut seen_appids = HashSet::new();
    let mut reply = HelperReply::default();
    for mount in &req.mounts {
        let mut out = MountReply {
            index: mount.index,
            ..Default::default()
        };
        let root = match crate::nofollow_dir::open_dir(&base.join(mount.index.to_string())) {
            Ok(fd) => fd,
            Err(_) => {
                out.unreadable = true;
                reply.mounts.push(out);
                continue;
            }
        };
        for rel in &mount.paths {
            if budget == 0 {
                break;
            }
            if Instant::now() >= deadline {
                out.unreadable_folders += 1;
                continue;
            }
            match open_rel_dir_nofollow(&root, rel) {
                Ok(DirResolveFd::Dir(dir)) => {
                    let mut found = Vec::new();
                    // A folder that cannot be read keeps what was found before it.
                    match collect_manifests_from_fd(
                        &dir,
                        Path::new(rel),
                        &mut found,
                        &mut seen_appids,
                        budget,
                        req.max_manifest_bytes,
                        MAX_FIELD_JSON_BYTES,
                        OnUnusable::Count,
                        deadline,
                    ) {
                        Ok(skips) => {
                            out.unusable_manifests += skips.unusable;
                            out.long_entries += skips.too_long;
                        }
                        Err(_) => out.unreadable_folders += 1,
                    }
                    budget -= found.len().min(budget);
                    out.entries.extend(found);
                }
                Ok(DirResolveFd::Missing) => {}
                Ok(DirResolveFd::SymlinkOrNotDir) => {
                    tracing::debug!(
                        "library-scan-helper: refusing a symlinked or non-directory folder"
                    );
                }
                Err(_) => out.unreadable_folders += 1,
            }
        }
        reply.mounts.push(out);
    }
    reply
}

// ── In the agent ────────────────────────────────────────────────────────────

/// Runs one helper per scan through the owned runtime. `engine` is `None` in
/// production: the agent's runtime client and its own image are resolved per scan.
#[derive(Default)]
pub struct HelperMountReader {
    engine: Option<(RuntimeClient, String)>,
}

impl HelperMountReader {
    #[cfg(test)]
    pub(crate) fn with_engine(client: RuntimeClient, image: String) -> Self {
        HelperMountReader {
            engine: Some((client, image)),
        }
    }
}

impl MountReader for HelperMountReader {
    fn read_mount(&self, req: &MountReadRequest) -> Result<MountReadOutcome, MountReadError> {
        self.read_mounts(std::slice::from_ref(req))
            .pop()
            .unwrap_or(Err(MountReadError::HelperFailed("no result")))
    }

    fn read_mounts(
        &self,
        reqs: &[MountReadRequest],
    ) -> Vec<Result<MountReadOutcome, MountReadError>> {
        let (reply, missing) = match self.run(reqs) {
            Ok(read) => read,
            Err(cause) => {
                tracing::debug!("library-scan: helper failed ({cause})");
                return reqs
                    .iter()
                    .map(|_| Err(MountReadError::HelperFailed(cause)))
                    .collect();
            }
        };
        reqs.iter()
            .map(|req| {
                if missing.contains(&req.mount_index) {
                    return Err(MountReadError::SourceMissing);
                }
                let mount = reply
                    .mounts
                    .iter()
                    .find(|m| m.index == req.mount_index)
                    .ok_or(MountReadError::HelperFailed("reply lacks a mount"))?;
                if mount.unreadable {
                    return Err(MountReadError::Unreadable);
                }
                Ok(MountReadOutcome {
                    entries: mount.entries.clone(),
                    unreadable_folders: mount.unreadable_folders,
                    unusable_manifests: mount.unusable_manifests,
                    long_entries: mount.long_entries,
                })
            })
            .collect()
    }
}

/// Stops and removes the helper on every way out of [`HelperMountReader::run`],
/// panic unwind included. A failure leaves the journal for `recover_library_scans`
/// and boot retirement.
pub(crate) struct Teardown<'a> {
    pub(crate) api: &'a RuntimeClient,
    pub(crate) id: OwnedHelperId,
}

impl Drop for Teardown<'_> {
    fn drop(&mut self) {
        let _ = self.api.stop_diagnostic(self.id.clone()).wait();
        if let Err(error) = self.api.cleanup_diagnostic(self.id.clone()).wait() {
            tracing::debug!("library-scan: helper cleanup pending: {error}");
        }
    }
}

/// The helper's name and operation, distinct across concurrent scans and processes.
pub(crate) fn helper_identity(image: String) -> DiagnosticHelper {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let unique = format!(
        "{}-{nanos}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    DiagnosticHelper {
        operation: format!("library-scan-{unique}"),
        name: format!(
            "{}{unique}",
            crate::container_ownership::LIBRARY_SCAN_NAME_PREFIX
        ),
        image,
    }
}

/// The run for one scan's requests: one bind per mount, the in-container `timeout` and
/// the helper's own budget both taken from the scan deadline.
pub(crate) fn plan(
    reqs: &[MountReadRequest],
    now: Instant,
) -> Result<LibraryScanRun, &'static str> {
    let first = reqs.first().ok_or("no mounts")?;
    if reqs.len() > crate::runtime::MAX_LIBRARY_SCAN_BINDS {
        return Err("too many mounts");
    }
    if first.uid_gid.0 == 0 {
        return Err("uid 0");
    }
    if first.remaining_entries > MAX_HELPER_ENTRIES {
        return Err("too many entries");
    }
    if reqs.iter().any(|r| {
        r.uid_gid != first.uid_gid
            || r.deadline != first.deadline
            || r.remaining_entries != first.remaining_entries
            || r.max_manifest_bytes != first.max_manifest_bytes
    }) {
        return Err("requests disagree");
    }
    let budget = first.deadline.saturating_duration_since(now);
    if budget.is_zero() {
        return Err("deadline passed");
    }
    let request = HelperRequest {
        remaining_entries: first.remaining_entries,
        max_manifest_bytes: first.max_manifest_bytes,
        budget_ms: budget.as_millis() as u64,
        mounts: reqs
            .iter()
            .map(|r| HelperMount {
                index: r.mount_index,
                paths: r.relative_paths.clone(),
            })
            .collect(),
    };
    Ok(LibraryScanRun {
        entrypoint: vec!["/usr/bin/timeout".into()],
        command: vec![
            format!("{}s", budget.as_secs() + 1),
            AGENT_BINARY.into(),
            HELPER_ARG.into(),
            serde_json::to_string(&request).map_err(|_| "request")?,
        ],
        binds: reqs
            .iter()
            .map(|r| ReadOnlyHostBind {
                source: r.source.clone(),
                target: format!("{SCAN_ROOT}/{}", r.mount_index),
            })
            .collect(),
        uid: first.uid_gid.0,
        gid: first.uid_gid.1,
    })
}

impl HelperMountReader {
    /// The reply, and the mount indices whose source the engine reported absent.
    fn run(&self, reqs: &[MountReadRequest]) -> Result<(HelperReply, Vec<usize>), &'static str> {
        if reqs.is_empty() {
            return Ok(Default::default());
        }
        let mut run = plan(reqs, Instant::now())?;
        let deadline = reqs[0].deadline;
        let past = || Instant::now() >= deadline;
        let (api, image) = match &self.engine {
            Some((api, image)) => (api, image.clone()),
            None => {
                let api = crate::runtime::configured().map_err(|_| "runtime unavailable")?;
                let left = deadline.saturating_duration_since(Instant::now());
                let image = crate::session::container::ContainerRuntime::from_env()
                    .own_image_within(left.min(crate::runtime::ENGINE_INSPECTION_BUDGET))
                    .map_err(|_| "own image unknown")?;
                (api, image)
            }
        };
        // Finishes what an earlier scan of this process could not clean up. Never blocks
        // this scan: names are unique.
        if let Err(error) = api.recover_library_scans().wait_with_cancel(past) {
            tracing::debug!("library-scan: earlier helper cleanup still pending: {error}");
        }
        let mut active = reqs.to_vec();
        let mut missing = Vec::new();
        // The engine names one absent source per refused create, so each retry drops one.
        let id = loop {
            match api
                .run_library_scan(helper_identity(image.clone()), run)
                .wait()
                .map_err(|_| "launch")?
            {
                LibraryScanStart::Started(id) => break id,
                LibraryScanStart::SourceMissing(pos) if pos < active.len() => {
                    missing.push(active.remove(pos).mount_index);
                    if active.is_empty() {
                        return Ok((HelperReply::default(), missing));
                    }
                    run = plan(&active, Instant::now())?;
                }
                LibraryScanStart::SourceMissing(_) => return Err("launch"),
            }
        };
        let _teardown = Teardown {
            api,
            id: id.clone(),
        };
        let result = api
            .observe_diagnostic(id)
            .wait_with_cancel(past)
            .map_err(|_| if past() { "timeout" } else { "observe" })?;
        if result.exit_code != Some(0) {
            return Err("exit");
        }
        // The runtime keeps one byte past the cap, so a longer stdout is over it.
        if result.stdout.len() > crate::runtime::MAX_LIBRARY_SCAN_STDOUT {
            return Err("output over the cap");
        }
        let reply = serde_json::from_str(&result.stdout).map_err(|_| "unparsable reply")?;
        Ok((reply, missing))
    }
}

#[cfg(test)]
pub(crate) mod tests;
