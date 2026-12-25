//! Steam library discovery: the agent-side scanner and ACF manifest parser
//! (Phase 4 of `docs/design/plans/2026-07-29-steam-library-discovery-spec.md`).
//!
//! Walks a control-plane-supplied home directory for Steam `appmanifest_*.acf`
//! files and reports what it finds. Follows #175's `session::gc` shape: an HTTP
//! pull/report pair reusing the agent's node-secret auth, a bounded blocking
//! pass that never fails the agent, and a scan that swallows its own errors.
//!
//! **The agent never learns a user.** The wire payload (`GET
//! /v1/agent/library/scan-pending`, `POST /v1/agent/library/scan-report`) has no
//! user id, username, or user-derived field — the control plane holds the
//! `scan_id -> (user_id, app_id, host_id)` mapping and resolves it on receipt
//! (spec §7.3).
//!
//! ## The PII rule (spec §9)
//!
//! `appmanifest_*.acf` carries `LastOwner`, a SteamID64 — a persistent,
//! globally unique, externally resolvable identifier for a real Steam account.
//! **`LastOwner` is never read, logged, transmitted or persisted.** The
//! mechanism is a parser **key allow-list, not a denylist**, applied at parse
//! time before any value crosses a function boundary: `appid | name |
//! installdir | SizeOnDisk | StateFlags`. Everything else — including
//! `LastOwner` and any future Valve key — is discarded while tokenizing, inside
//! [`parse_acf`], and never reaches [`ManifestEntry`]. That struct has exactly
//! five fields, so there is nowhere for a sixth value to travel even if the
//! parser were wrong.
//!
//! ## Security of the appid (spec §10)
//!
//! `appid` is validated as a bare positive integer (`^[1-9][0-9]{0,9}$`,
//! [`is_valid_appid`]) before it may leave [`parse_acf`]. A manifest whose
//! `appid` fails that check is dropped, with a debug log that does not echo the
//! value — validation point 1 of 4 (the other three: control-plane ingest, a
//! database CHECK, and the launch-time render).

use crate::cp_http::CpClient;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::session::home;
use crate::session::mount_policy::{self, MountPolicy};

pub(crate) mod helper;
pub use helper::{helper_main, HelperMountReader, HELPER_ARG};

/// Wall-clock budget for one scan's filesystem walk. Smaller than
/// `session::home::DU_TIMEOUT` (10s) because this glob is shallow — a handful
/// of `steamapps` directories and a direct listing of `appmanifest_*.acf`
/// inside each, never a recursive size summation.
const SCAN_WALK_TIMEOUT: Duration = Duration::from_secs(5);

/// Max depth under `root_path` to search for a directory literally named
/// `steamapps` that isn't already named in `relative_roots` (spec §7.4 item
/// 1). Mirrors `session::home::DU_DEPTH_CAP`'s discipline of a fixed cap, just
/// a much shallower one — this walk is looking for one directory name, not
/// summing an entire tree.
const SCAN_STEAMAPPS_MAX_DEPTH: u32 = 4;

/// Amendment 115 bounds: max distinct `libraryfolders.vdf` entries across a scan,
/// max container/host path length in bytes, max `scan_mounts` items considered,
/// and max referenced mounts bound per scan.
const MAX_VDF_FOLDERS: usize = 32;
const MAX_CONTAINER_PATH_BYTES: usize = 4096;
const MAX_SCAN_MOUNTS: usize = 16;
/// Cap on a manifest's `name` and `install_dir` as JSON spells them, escapes included.
/// 512 entries at the cap fit the control plane's 1 MiB frame.
const MAX_FIELD_JSON_BYTES: usize = 512;
const MAX_BOUND_MOUNTS: usize = 8;

// ── Wire shapes (protocol/control-api.md, additive HTTP surface) ───────────

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Deserialize)]
struct ScanPendingResp {
    scans: Vec<ScanTask>,
}

/// One provider-app declared mount carried on [`ScanTask`] (amendment 115).
/// Always re-checked against [`MountPolicy`] before any read.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
pub struct ScanMount {
    pub source: String,
    pub destination: String,
}

/// One scan the control plane wants this host to run. `root_path` is
/// control-plane-supplied, so it is validated for containment before anything
/// under it is touched (spec §7.3) — the agent trusts it no more than a
/// client's path.
#[derive(Debug, Deserialize, Clone)]
pub struct ScanTask {
    pub scan_id: String,
    pub root_path: String,
    pub relative_roots: Vec<String>,
    pub max_entries: usize,
    pub max_manifest_bytes: u64,
    #[serde(default)]
    pub home_container_path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub scan_mounts: Vec<ScanMount>,
}

/// The exactly-five fields extractable from an ACF manifest under the §9
/// allow-list. **No field here can hold `LastOwner`** — a parser bug cannot
/// make a SteamID64 cross this boundary because there is nowhere for it to live.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub external_id: String,
    pub name: String,
    pub install_dir: String,
    pub size_on_disk: u64,
    pub state_flags: i64,
}

/// The report POSTed for one scan. A failure is reported with `ok: false` and a
/// non-empty `error`; never fatal to the agent (spec §7.4 step 4).
#[derive(Debug, Serialize)]
struct ScanReport {
    scan_id: String,
    ok: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    entries: Vec<ManifestEntry>,
    #[serde(skip_serializing_if = "String::is_empty")]
    error: String,
    #[serde(skip_serializing_if = "is_false")]
    incomplete: bool,
}

impl ScanReport {
    fn ok(scan_id: String, entries: Vec<ManifestEntry>, incomplete: bool) -> Self {
        ScanReport {
            scan_id,
            ok: true,
            entries,
            error: String::new(),
            incomplete,
        }
    }

    fn failed(scan_id: String, error: String) -> Self {
        ScanReport {
            scan_id,
            ok: false,
            entries: Vec::new(),
            error,
            incomplete: false,
        }
    }
}

// ── MountReader seam (amendment 115, implemented by unit D's helper) ───────

/// Policy-vetted read request for one scan mount, handed to [`MountReader`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountReadRequest {
    /// Index into `ScanTask::scan_mounts` (matches `/scan/{mount_index}`).
    pub mount_index: usize,
    /// Lexically normalized host mount source admitted by [`MountPolicy`].
    pub source: PathBuf,
    /// Policy-vetted read-only bind specification (`<source>:/scan/<mount_index>:ro`).
    pub bind_spec: String,
    /// Validated relative subpaths under the mount destination (empty = mount root).
    pub relative_paths: Vec<String>,
    /// Remaining `max_entries` budget for this scan.
    pub remaining_entries: usize,
    /// Per-manifest byte cap from `ScanTask::max_manifest_bytes`.
    pub max_manifest_bytes: u64,
    /// Scan wall-clock deadline.
    pub deadline: Instant,
    /// Owner `(uid, gid)` of the scanned home's `root_path` (`uid` is never 0).
    pub uid_gid: (u32, u32),
}

/// Manifests read from one vetted scan mount.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MountReadOutcome {
    pub entries: Vec<ManifestEntry>,
    /// Mapped folders under this mount that existed but could not be read.
    pub unreadable_folders: usize,
    /// Manifests skipped as over the size cap, not UTF-8 or malformed.
    pub unusable_manifests: usize,
    /// Entries dropped for a field over the helper's cap.
    pub long_entries: usize,
}

/// Error returned by [`MountReader::read_mount`]; never carries a host path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountReadError {
    /// Production default when no helper backend is wired; does not set `incomplete`.
    ReaderAbsent,
    /// One or more mapped folders under the mount could not be read; sets `incomplete`.
    Unreadable,
    /// Isolated helper failed (launch, exit, timeout, output cap or parse); sets `incomplete`.
    HelperFailed(&'static str),
    /// The mount's source does not exist on the host: a setup state, so its games are
    /// withdrawn and `incomplete` is not set (design item 77).
    SourceMissing,
}

/// Isolated reader seam for vetted scan mounts (amendment 115).
pub trait MountReader: Send + Sync {
    fn read_mount(&self, req: &MountReadRequest) -> Result<MountReadOutcome, MountReadError>;

    /// Every vetted mount of one scan, one result per request in order. The requests
    /// share one `remaining_entries` budget. The helper reader overrides this to run
    /// one helper for the whole scan.
    fn read_mounts(
        &self,
        reqs: &[MountReadRequest],
    ) -> Vec<Result<MountReadOutcome, MountReadError>> {
        reqs.iter().map(|req| self.read_mount(req)).collect()
    }
}

/// Default reader when no helper backend is wired: reads nothing without setting `incomplete`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMountReader;

impl MountReader for NoopMountReader {
    fn read_mount(&self, _req: &MountReadRequest) -> Result<MountReadOutcome, MountReadError> {
        Err(MountReadError::ReaderAbsent)
    }
}

// ── HTTP client (mirrors session::gc::GcClient) ─────────────────────────────

/// Configuration the scanner needs, captured once per pass.
pub struct LibraryScanClient {
    cp: CpClient,
    mount_reader: Arc<dyn MountReader>,
}

const SCAN_PENDING_PATH: &str = "/v1/agent/library/scan-pending";
const SCAN_REPORT_PATH: &str = "/v1/agent/library/scan-report";

impl LibraryScanClient {
    pub fn new(cp: CpClient) -> Self {
        Self::with_mount_reader(cp, Arc::new(NoopMountReader))
    }

    pub fn with_mount_reader(cp: CpClient, mount_reader: Arc<dyn MountReader>) -> Self {
        LibraryScanClient { cp, mount_reader }
    }

    /// Run one full pass: pull pending scans, run each, report the result.
    /// Blocking; call from a spawned thread. Logs and swallows all errors —
    /// never panics, never returns Err (a scan failure must never be fatal to
    /// the agent), matching the GC reaper's posture.
    pub fn run_pass(&self) {
        let scans = match self.fetch_pending() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    token = "library-scan-fetch-failed",
                    "library-scan: fetch pending failed: {e}"
                );
                return;
            }
        };
        if scans.is_empty() {
            debug!("library-scan: no pending scans");
            return;
        }
        tracing::info!("library-scan: {} pending scan(s)", scans.len());
        for scan in &scans {
            let report = run_scan_with_reader(scan, self.mount_reader.as_ref());
            if let Err(e) = self.post_report(&report) {
                tracing::warn!(
                    token = "library-scan-report-failed",
                    "library-scan: scan {} report post failed (will be re-pulled next pass): {e}",
                    scan.scan_id
                );
            }
        }
    }

    fn fetch_pending(&self) -> Result<Vec<ScanTask>, String> {
        let parsed: ScanPendingResp = self.cp.get_json(SCAN_PENDING_PATH)?;
        Ok(parsed.scans)
    }

    fn post_report(&self, report: &ScanReport) -> Result<(), String> {
        self.cp.post_json_no_body(SCAN_REPORT_PATH, report)
    }
}

// ── Failure classes (#534) ──────────────────────────────────────────────────

pub(crate) const CLASS_NO_HOME_ROOT: &str = "home root not configured";
pub(crate) const CLASS_ROOT_OUTSIDE: &str = "root outside the home root";
pub(crate) const CLASS_ROOT_NOT_DIR: &str = "root is not a directory";
pub(crate) const CLASS_TIMED_OUT: &str = "walk timed out";
pub(crate) const CLASS_UNREADABLE_OTHER: &str = "path unreadable (other)";
pub(crate) const CLASS_MANIFEST_OVER_CAP: &str = "manifest over the size cap";
pub(crate) const CLASS_MANIFEST_NOT_UTF8: &str = "manifest not valid UTF-8";
pub(crate) const CLASS_MANIFEST_UNPARSABLE: &str = "manifest unparsable";

/// The io error kinds the log names; any other is `CLASS_UNREADABLE_OTHER`.
const UNREADABLE_CLASSES: [(std::io::ErrorKind, &str); 9] = [
    (
        std::io::ErrorKind::PermissionDenied,
        "path unreadable (PermissionDenied)",
    ),
    (
        std::io::ErrorKind::NotADirectory,
        "path unreadable (NotADirectory)",
    ),
    (
        std::io::ErrorKind::IsADirectory,
        "path unreadable (IsADirectory)",
    ),
    (
        std::io::ErrorKind::InvalidData,
        "path unreadable (InvalidData)",
    ),
    (
        std::io::ErrorKind::Interrupted,
        "path unreadable (Interrupted)",
    ),
    (std::io::ErrorKind::TimedOut, "path unreadable (TimedOut)"),
    (
        std::io::ErrorKind::ResourceBusy,
        "path unreadable (ResourceBusy)",
    ),
    (
        std::io::ErrorKind::ReadOnlyFilesystem,
        "path unreadable (ReadOnlyFilesystem)",
    ),
    (
        std::io::ErrorKind::StorageFull,
        "path unreadable (StorageFull)",
    ),
];

/// Why a scan failed. `message` is what the report carries (and the scan row stores);
/// `class` is the only part that may reach a log: a fixed label with no path, file name
/// or appid in it. The control plane re-derives the same label from `message`
/// (`scanFailureClass`); both are pinned by `testdata/library/scan-failure-classes.json`.
#[derive(Debug, PartialEq, Eq)]
struct ScanError {
    class: &'static str,
    message: String,
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl ScanError {
    fn new(class: &'static str, message: impl Into<String>) -> Self {
        ScanError {
            class,
            message: message.into(),
        }
    }
}

// ── The walk (spec §7.4) ────────────────────────────────────────────────────

// ── Non-fatal skip counters (amendment 115) ─────────────────────────────────

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct SkipCounts {
    bad_path: usize,
    unmapped: usize,
    foreign_prefix: usize,
    ambiguous: usize,
    refused_by_policy: usize,
    mount_unreadable: usize,
    vdf_unusable: usize,
    helper_failed: usize,
    mount_reader_absent: usize,
    mount_source_missing: usize,
    manifest_unusable: usize,
    entry_too_long: usize,
    home_unopenable: usize,
    root_owned_home: usize,
}

impl SkipCounts {
    fn is_incomplete(&self) -> bool {
        self.vdf_unusable > 0
            || self.mount_unreadable > 0
            || self.helper_failed > 0
            || self.manifest_unusable > 0
            || self.home_unopenable > 0
    }

    fn total(&self) -> usize {
        self.bad_path
            + self.unmapped
            + self.foreign_prefix
            + self.ambiguous
            + self.refused_by_policy
            + self.mount_unreadable
            + self.vdf_unusable
            + self.helper_failed
            + self.mount_reader_absent
            + self.mount_source_missing
            + self.manifest_unusable
            + self.entry_too_long
            + self.home_unopenable
            + self.root_owned_home
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ScanOutcome {
    entries: Vec<ManifestEntry>,
    incomplete: bool,
    counts: SkipCounts,
}

struct ScanHostEnv {
    configured_root: Option<PathBuf>,
    template_root: Option<PathBuf>,
    mount_policy: MountPolicy,
    deadline: Instant,
    #[cfg(test)]
    root_owner_override: Option<(u32, u32)>,
    /// Drops the home's descriptor after the home walk.
    #[cfg(test)]
    fail_root_open: bool,
}

impl ScanHostEnv {
    fn from_env() -> Self {
        let configured_root = home::configured_home_root();
        let template_root = configured_root.as_deref().and_then(|h| {
            default_template_root(h, std::env::var("QUASAR_TEMPLATE_ROOT").ok().as_deref())
        });
        let home_str = configured_root
            .as_deref()
            .and_then(|p| p.to_str())
            .unwrap_or("");
        ScanHostEnv {
            mount_policy: MountPolicy::from_env(home_str),
            configured_root,
            template_root,
            deadline: Instant::now() + SCAN_WALK_TIMEOUT,
            #[cfg(test)]
            root_owner_override: None,
            #[cfg(test)]
            fail_root_open: false,
        }
    }
}

/// Pure template-root path resolution matching `session::template::resolve_template_root`
/// without creating directories or probing the filesystem.
fn default_template_root(home_root: &Path, configured: Option<&str>) -> Option<PathBuf> {
    match configured.map(str::trim) {
        Some(s) if !s.is_empty() => {
            let p = PathBuf::from(s);
            p.is_absolute().then_some(p)
        }
        _ => home_root.parent().map(|parent| parent.join("templates")),
    }
}

fn log_skip_counts(scan_id: &str, counts: &SkipCounts) {
    if counts.total() == 0 {
        return;
    }
    tracing::warn!(
        token = "library-scan-folders-skipped",
        scan_id = %scan_id,
        bad_path = counts.bad_path,
        unmapped = counts.unmapped,
        foreign_prefix = counts.foreign_prefix,
        ambiguous = counts.ambiguous,
        refused_by_policy = counts.refused_by_policy,
        mount_unreadable = counts.mount_unreadable,
        vdf_unusable = counts.vdf_unusable,
        helper_failed = counts.helper_failed,
        mount_reader_absent = counts.mount_reader_absent,
        mount_source_missing = counts.mount_source_missing,
        manifest_unusable = counts.manifest_unusable,
        entry_too_long = counts.entry_too_long,
        home_unopenable = counts.home_unopenable,
        root_owned_home = counts.root_owned_home,
        "library-scan: skipped {} library folder(s)",
        counts.total()
    );
}

// ── The walk (spec §7.4 + amendment 115) ────────────────────────────────────

/// Run one scan end to end: validate containment, walk, parse, build the
/// report. Never panics — a read failure on a home library directory or manifest
/// becomes a `{ok: false, error}` report, never an empty success.
fn run_scan_with_reader(scan: &ScanTask, mount_reader: &dyn MountReader) -> ScanReport {
    let env = ScanHostEnv::from_env();
    match scan_root_path_with(scan, &env, mount_reader) {
        Ok(outcome) => {
            log_skip_counts(&scan.scan_id, &outcome.counts);
            ScanReport::ok(scan.scan_id.clone(), outcome.entries, outcome.incomplete)
        }
        Err(e) => {
            tracing::warn!(
                token = "library-scan-failed",
                "library-scan: scan {} failed: {}",
                scan.scan_id,
                e.class
            );
            ScanReport::failed(scan.scan_id.clone(), e.message)
        }
    }
}

#[cfg(test)]
fn scan_root_path(
    scan: &ScanTask,
    configured_root: Option<PathBuf>,
) -> Result<Vec<ManifestEntry>, ScanError> {
    let template_root = configured_root
        .as_deref()
        .and_then(|h| default_template_root(h, None));
    let home_str = configured_root
        .as_deref()
        .and_then(|p| p.to_str())
        .unwrap_or("");
    let env = ScanHostEnv {
        mount_policy: MountPolicy::new(home_str, ""),
        configured_root,
        template_root,
        deadline: Instant::now() + SCAN_WALK_TIMEOUT,
        root_owner_override: None,
        fail_root_open: false,
    };
    scan_root_path_with(scan, &env, &NoopMountReader).map(|o| o.entries)
}

fn scan_root_path_with(
    scan: &ScanTask,
    env: &ScanHostEnv,
    mount_reader: &dyn MountReader,
) -> Result<ScanOutcome, ScanError> {
    let Some(configured_root) = env.configured_root.as_deref() else {
        return Err(ScanError::new(
            CLASS_NO_HOME_ROOT,
            "agent has no configured home root",
        ));
    };
    let root_path = PathBuf::from(&scan.root_path);

    // Containment BEFORE anything under root_path is touched (spec §7.3).
    // `is_under_root` is component-aware but does not resolve `..`, so a
    // literal `..` must be rejected first or `<root>/../../etc` would
    // lexically "start with" root while escaping it once resolved.
    if has_traversal(&root_path) {
        debug!(
            token = "library-scan-path-traversal",
            "library-scan: scan {} root_path contains a '..' component — refusing", scan.scan_id
        );
        return Err(ScanError::new(
            CLASS_ROOT_OUTSIDE,
            "root_path outside configured home root",
        ));
    }
    if !home::is_under_root(configured_root, &root_path) {
        debug!(
            token = "library-scan-path-outside-root",
            "library-scan: scan {} root_path is outside the configured home root — refusing",
            scan.scan_id
        );
        return Err(ScanError::new(
            CLASS_ROOT_OUTSIDE,
            "root_path outside configured home root",
        ));
    }

    let Some(home) = open_home(configured_root, &root_path)? else {
        // Not provisioned yet: nothing to scan, not an error.
        return Ok(ScanOutcome {
            entries: Vec::new(),
            incomplete: false,
            counts: SkipCounts::default(),
        });
    };

    let mut home_walk = walk_home_until(
        &home,
        &root_path,
        &scan.relative_roots,
        scan.max_entries,
        scan.max_manifest_bytes,
        env.deadline,
    )?;

    // Amendment 115: absent or invalid `home_container_path` runs today's scan verbatim.
    let Some(home_comps) = scan
        .home_container_path
        .as_deref()
        .and_then(parse_container_path)
        .filter(|c| !c.is_empty())
    else {
        return Ok(ScanOutcome {
            entries: home_walk.entries,
            incomplete: false,
            counts: SkipCounts::default(),
        });
    };

    let mut counts = SkipCounts::default();
    // Without the home's descriptor the amendment-115 reads are skipped and the home
    // walk's result stands.
    let root = Some(home);
    #[cfg(test)]
    let root = root.filter(|_| !env.fail_root_open);
    let Some((root_fd, root_owner)) = root.and_then(|fd| {
        use std::os::unix::fs::MetadataExt;
        let meta = fd.metadata().ok()?;
        Some((fd, (meta.uid(), meta.gid())))
    }) else {
        counts.home_unopenable += 1;
        return Ok(ScanOutcome {
            entries: home_walk.entries,
            incomplete: counts.is_incomplete(),
            counts,
        });
    };
    #[cfg(test)]
    let root_owner = env.root_owner_override.unwrap_or(root_owner);
    extend_with_library_folders(
        scan,
        &root_path,
        &root_fd,
        configured_root,
        root_owner,
        &home_comps,
        env,
        mount_reader,
        &mut home_walk,
        &mut counts,
    );

    Ok(ScanOutcome {
        entries: home_walk.entries,
        incomplete: counts.is_incomplete(),
        counts,
    })
}

/// Reject any path with a literal `..` component (mirrors
/// `home::host_path_of`'s traversal rejection).
fn has_traversal(p: &Path) -> bool {
    p.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
}

/// Opens the home at `root_path` by stepping down from `configured_root`, so a
/// `{user}` or `{app}` folder swapped for a symlink fails the scan instead of leading it
/// out of the root. The configured root is the operator's own path and may be a symlink.
///
/// `None` is a home that is absent, or unreachable through a directory's permissions.
/// Any other error fails the scan, as in [`read_failure`].
fn open_home(configured_root: &Path, root_path: &Path) -> Result<Option<std::fs::File>, ScanError> {
    use std::os::unix::fs::OpenOptionsExt;
    let rel = root_path.strip_prefix(configured_root).map_err(|_| {
        ScanError::new(CLASS_ROOT_OUTSIDE, "root_path outside configured home root")
    })?;
    let root = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(configured_root);
    let home = root.and_then(|root| {
        rel.iter().try_fold(root, |dir, name| {
            crate::nofollow_dir::path_dir_at(&dir, name)
        })
    });
    match home {
        Ok(home) => Ok(Some(home)),
        Err(e) if crate::nofollow_dir::is_symlink_or_not_dir(&e) => Err(root_not_a_dir()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(read_failure(root_path, &e)),
    }
}

#[derive(Default)]
struct HomeWalkResult {
    entries: Vec<ManifestEntry>,
    seen_dirs: HashSet<PathBuf>,
    seen_inodes: HashSet<(u64, u64)>,
    seen_appids: HashSet<String>,
}

/// The walk described in spec §7.4: `relative_roots` under `root_path`, plus
/// any directory named `steamapps` at depth `<= SCAN_STEAMAPPS_MAX_DEPTH`, each
/// globbed for `appmanifest_*.acf`, capped at `max_entries` total /
/// `max_manifest_bytes` per file. A read failure on a directory or manifest
/// the walk chose to read, or running out of `SCAN_WALK_TIMEOUT`, is an `Err`,
/// never a shorter list (see `read_failure`). `max_entries` is the documented
/// per-scan cap (openapi `max_entries`) and stays a quiet stop.
#[cfg(test)]
fn walk_and_parse(
    root_path: &Path,
    relative_roots: &[String],
    max_entries: usize,
    max_manifest_bytes: u64,
) -> Result<Vec<ManifestEntry>, ScanError> {
    walk_until(
        root_path,
        relative_roots,
        max_entries,
        max_manifest_bytes,
        Instant::now() + SCAN_WALK_TIMEOUT,
    )
}

/// `walk_and_parse` with the deadline passed in. Passing the deadline in keeps
/// the timeout path testable without sleeping.
#[cfg(test)]
fn walk_until(
    root_path: &Path,
    relative_roots: &[String],
    max_entries: usize,
    max_manifest_bytes: u64,
    deadline: Instant,
) -> Result<Vec<ManifestEntry>, ScanError> {
    walk_home_until(
        &crate::nofollow_dir::open_dir(root_path).unwrap(),
        root_path,
        relative_roots,
        max_entries,
        max_manifest_bytes,
        deadline,
    )
    .map(|r| r.entries)
}

fn walk_home_until(
    root: &std::fs::File,
    root_path: &Path,
    relative_roots: &[String],
    max_entries: usize,
    max_manifest_bytes: u64,
    deadline: Instant,
) -> Result<HomeWalkResult, ScanError> {
    walk_home_until_with_hook(
        root,
        root_path,
        relative_roots,
        max_entries,
        max_manifest_bytes,
        deadline,
        &|_| {},
    )
}

/// The user controls every path component under their home, so nothing here reads
/// by path: each directory is opened from its parent's descriptor with `O_NOFOLLOW`
/// and read through its own. A symlink out of the home would otherwise report
/// another user's library as this one's. Paths are labels for messages and dedupe.
///
/// `on_open` runs with a directory's path once it is open and before it is read.
fn walk_home_until_with_hook(
    root: &std::fs::File,
    root_path: &Path,
    relative_roots: &[String],
    max_entries: usize,
    max_manifest_bytes: u64,
    deadline: Instant,
    on_open: &dyn Fn(&Path),
) -> Result<HomeWalkResult, ScanError> {
    let mut walk = HomeWalkResult::default();

    // Each directory is read as soon as it is open: a home can hold any number of
    // `steamapps` directories, and queueing their descriptors could exhaust the agent's.
    let mut collect = |dir: std::fs::File, path: PathBuf| {
        on_open(&path);
        walk.seen_inodes.extend(dir_inode(&dir));
        collect_manifests_from_fd(
            &dir,
            &path,
            &mut walk.entries,
            &mut walk.seen_appids,
            max_entries,
            max_manifest_bytes,
            OnLongField::Cut,
            OnUnusable::Fail,
            deadline,
        )?;
        Ok::<_, ScanError>(walk.entries.len() >= max_entries)
    };

    let mut full = max_entries == 0;
    for rel in relative_roots {
        if full {
            break;
        }
        // Grows by each component as it is opened, so a failure names the one that caused it.
        let mut path = root_path.to_path_buf();
        match open_rel_dir_nofollow_with_hook(root, rel, |seg| path.push(seg)) {
            Ok(DirResolveFd::Dir(dir)) => {
                if walk.seen_dirs.insert(path.clone()) {
                    full = collect(dir, path)?;
                }
            }
            Ok(DirResolveFd::Missing | DirResolveFd::SymlinkOrNotDir) => {}
            // An unreadable ancestor must fail the scan, not make the library vanish
            // from a report that still lists another one.
            Err(e) => return Err(read_failure(&path, &e)),
        }
    }

    find_steamapps_dirs(
        root,
        root_path,
        1,
        deadline,
        on_open,
        &mut |parent, path| {
            if full || !walk.seen_dirs.insert(path.clone()) {
                return Ok(());
            }
            if let Some(dir) = open_listed_dir(parent, &path)? {
                full = collect(dir, path)?;
            }
            Ok(())
        },
    )?;
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    Ok(walk)
}

fn root_not_a_dir() -> ScanError {
    ScanError::new(CLASS_ROOT_NOT_DIR, "root_path is not a real directory")
}

/// The scan-report `error` for a walk that ran out of time. A shorter list
/// would read as "the rest was uninstalled", same as an unreadable directory.
fn timed_out() -> ScanError {
    ScanError::new(
        CLASS_TIMED_OUT,
        format!("library scan timed out after {SCAN_WALK_TIMEOUT:?}"),
    )
}

/// The scan-report `error` for a failed read. An empty result from an
/// unreadable library would read as "everything uninstalled" and revoke the
/// provider entitlements, so only `NotFound` (absent, or removed mid-scan) is
/// benign — callers skip that and propagate this for everything else.
fn read_failure(path: &Path, e: &std::io::Error) -> ScanError {
    let class = UNREADABLE_CLASSES
        .iter()
        .find(|(kind, _)| *kind == e.kind())
        .map_or(CLASS_UNREADABLE_OTHER, |(_, class)| class);
    ScanError::new(
        class,
        format!("reading {} failed: {:?}", path.display(), e.kind()),
    )
}

/// One item of a directory listing. `None` is an entry that vanished mid-walk
/// (`NotFound`), skipped like the same error from `read_dir` or `symlink_metadata`.
fn listed(
    dir: &Path,
    item: std::io::Result<std::fs::DirEntry>,
) -> Result<Option<std::fs::DirEntry>, ScanError> {
    match item {
        Ok(e) => Ok(Some(e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(read_failure(dir, &e)),
    }
}

/// Open the listed entry `path` of `parent` as a directory. `None` is an entry that
/// vanished, a symlink, or not a directory.
fn open_listed_dir(
    parent: &std::fs::File,
    path: &Path,
) -> Result<Option<std::fs::File>, ScanError> {
    match crate::nofollow_dir::open_dir_at(parent, path.file_name().unwrap_or_default()) {
        Ok(dir) => Ok(Some(dir)),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || crate::nofollow_dir::is_symlink_or_not_dir(&e) =>
        {
            Ok(None)
        }
        Err(e) => Err(read_failure(path, &e)),
    }
}

/// Bounded, depth-capped search for entries named `steamapps`, modelled on
/// `home::du`'s wall-clock + depth discipline. `depth` is the depth of `dir`'s
/// immediate children. `found` gets the directory holding the entry and the entry's
/// path; the entry is not opened here, so it may be a symlink or a file.
///
/// A directory the search must read but cannot (anything but one that vanished) is an
/// `Err`: skipping it could hide a whole library from a report that still lists
/// another one. Running out of time is an `Err` for the same reason. The depth
/// cap and the symlink refusal are deliberate limits, not failures.
fn find_steamapps_dirs(
    dir: &std::fs::File,
    dir_path: &Path,
    depth: u32,
    deadline: Instant,
    on_open: &dyn Fn(&Path),
    found: &mut dyn FnMut(&std::fs::File, PathBuf) -> Result<(), ScanError>,
) -> Result<(), ScanError> {
    on_open(dir_path);
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    // `dir` is open, so even `NotFound` here is a failure (no `/proc`), not an absent home.
    let rd = crate::nofollow_dir::read_dir(dir).map_err(|e| read_failure(dir_path, &e))?;
    for entry in rd {
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        let Some(entry) = listed(dir_path, entry)? else {
            continue;
        };
        let name = entry.file_name();
        let path = dir_path.join(&name);
        if name == "steamapps" {
            found(dir, path)?;
            continue; // steamapps is never nested inside steamapps
        }
        if depth >= SCAN_STEAMAPPS_MAX_DEPTH {
            continue;
        }
        if let Some(child) = open_listed_dir(dir, &path)? {
            find_steamapps_dirs(&child, &path, depth + 1, deadline, on_open, found)?;
        }
    }
    Ok(())
}

/// The scan-report `error` for an `appmanifest_*.acf` whose content cannot be
/// read (damaged or incomplete, not UTF-8, over the size cap). It may be a known
/// game's manifest, so omitting it would read as "uninstalled" and revoke the
/// entitlement. A parsed appid that fails validation after trimming is different:
/// the control plane rejects the same values, so it was never ingested and is safe to skip.
fn unusable_manifest(path: &Path, class: &'static str, reason: &str) -> ScanError {
    ScanError::new(class, format!("manifest {} {reason}", path.display()))
}

// ── The parser (spec §9) ────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
enum AcfParseError {
    /// Structurally invalid VDF (unbalanced braces, missing `AppState`
    /// wrapper, a truncated/torn read, or no `appid` key at all).
    Malformed,
    /// `appid` was present but failed `^[1-9][0-9]{0,9}$`.
    InvalidAppid,
}

#[derive(Debug, PartialEq, Eq)]
enum Tok {
    Str(String),
    Open,
    Close,
}

/// Tokenize Valve KeyValues (VDF) text: quoted strings (with `\"`/`\\`
/// unescaping) and bare `{`/`}` as structural tokens. `//` starts a line
/// comment (not exercised by real manifests but cheap to honour). Any other
/// bare character is skipped — well-formed VDF never has one outside a string.
fn tokenize(input: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c == '/' {
            chars.next();
            if chars.peek() == Some(&'/') {
                for c2 in chars.by_ref() {
                    if c2 == '\n' {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '{' {
            out.push(Tok::Open);
            chars.next();
            continue;
        }
        if c == '}' {
            out.push(Tok::Close);
            chars.next();
            continue;
        }
        if c == '"' {
            chars.next(); // consume opening quote
            let mut val = String::new();
            // `while let` (not `for chars.by_ref()`): each iteration's borrow
            // ends before the loop body runs, so `continue_escape` can take
            // its own `&mut chars` to consume the char after a backslash.
            while let Some(c2) = chars.next() {
                if c2 == '\\' {
                    continue_escape(&mut val, &mut chars);
                } else if c2 == '"' {
                    break;
                } else {
                    val.push(c2);
                }
            }
            // A torn read with no closing quote: emit the partial token so the
            // structural walk terminates by running out of tokens (Malformed).
            out.push(Tok::Str(val));
            continue;
        }
        // Unknown bare character outside a quoted string/brace — skip one
        // char at a time so a stray byte can never spin the loop forever.
        chars.next();
    }
    out
}

/// Consume the character after a `\` and push its unescaped form onto `val`.
/// `\"` -> `"`, `\\` -> `\`, anything else is pushed back as a literal
/// backslash-plus-char (defensive; the real manifests only use the first two).
fn continue_escape(val: &mut String, chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('"') => val.push('"'),
        Some('\\') => val.push('\\'),
        Some('n') => val.push('\n'),
        Some('t') => val.push('\t'),
        Some(other) => {
            val.push('\\');
            val.push(other);
        }
        None => val.push('\\'),
    }
}

/// `^[1-9][0-9]{0,9}$` — a bare positive integer, 1 to 10 digits, no leading
/// zero. Matches spec §10 exactly (also enforced independently by the
/// control-plane ingest, a database CHECK, and the launch-time render).
fn is_valid_appid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 10 {
        return false;
    }
    if !(b'1'..=b'9').contains(&bytes[0]) {
        return false;
    }
    bytes[1..].iter().all(|b| b.is_ascii_digit())
}

/// Parse one ACF manifest, extracting only the five allow-listed keys:
/// `appid | name | installdir | SizeOnDisk | StateFlags`. Every other key —
/// including `LastOwner` — is discarded while walking the token stream and
/// never touches [`ManifestEntry`].
///
/// The manifest is a flat `"AppState" { "key" "value" ... }` object with
/// occasional nested objects (`InstalledDepots`, `UserConfig`, ...), skipped
/// wholesale by brace-depth tracking — none of the five allow-listed keys
/// live inside one.
fn parse_acf(text: &str) -> Result<ManifestEntry, AcfParseError> {
    let toks = tokenize(text);
    let mut i = 0usize;

    match toks.first() {
        Some(Tok::Str(s)) if s == "AppState" => i += 1,
        _ => return Err(AcfParseError::Malformed),
    }
    match toks.get(i) {
        Some(Tok::Open) => i += 1,
        _ => return Err(AcfParseError::Malformed),
    }

    let mut entry = ManifestEntry::default();
    let mut appid_raw: Option<String> = None;
    let mut depth: u32 = 1;

    while depth > 0 {
        match toks.get(i) {
            None => return Err(AcfParseError::Malformed), // ran out of tokens: torn/truncated
            Some(Tok::Close) => {
                depth -= 1;
                i += 1;
            }
            Some(Tok::Open) => {
                // Unexpected without a preceding key; skip as an unlabeled
                // nested object rather than looping or panicking.
                i += 1;
                skip_nested(&toks, &mut i)?;
            }
            Some(Tok::Str(key)) => {
                let key = key.clone();
                i += 1;
                match toks.get(i) {
                    Some(Tok::Open) => {
                        i += 1;
                        skip_nested(&toks, &mut i)?;
                    }
                    Some(Tok::Str(val)) => {
                        let val = val.clone();
                        i += 1;
                        if depth == 1 {
                            match key.as_str() {
                                "appid" => appid_raw = Some(val),
                                "name" => entry.name = val,
                                "installdir" => entry.install_dir = val,
                                "SizeOnDisk" => entry.size_on_disk = val.parse().unwrap_or(0),
                                "StateFlags" => entry.state_flags = val.parse().unwrap_or(0),
                                // Allow-list: every other key, including
                                // `LastOwner`, is discarded here.
                                _ => {}
                            }
                        }
                    }
                    _ => return Err(AcfParseError::Malformed), // key with no value/object
                }
            }
        }
    }

    let Some(appid) = appid_raw else {
        return Err(AcfParseError::Malformed);
    };
    // Trimmed like the control plane's ingest (`strings.TrimSpace`; Rust's
    // `trim` and Go's both use the Unicode White_Space set), so both
    // validators accept the same ids.
    let appid = appid.trim();
    if !is_valid_appid(appid) {
        return Err(AcfParseError::InvalidAppid);
    }
    entry.external_id = appid.to_string();
    Ok(entry)
}

/// Consume tokens up to and including the `Close` balancing the `Open` already
/// consumed by the caller (`*i` points just past it). Skips a nested object
/// wholesale, regardless of its internal structure.
fn skip_nested(toks: &[Tok], i: &mut usize) -> Result<(), AcfParseError> {
    let mut nd: u32 = 1;
    while nd > 0 {
        match toks.get(*i) {
            None => return Err(AcfParseError::Malformed),
            Some(Tok::Open) => {
                nd += 1;
                *i += 1;
            }
            Some(Tok::Close) => {
                nd -= 1;
                *i += 1;
            }
            Some(Tok::Str(_)) => {
                *i += 1;
            }
        }
    }
    Ok(())
}

// ── Library folders & scan mounts (amendment 115) ───────────────────────────

#[derive(Debug, PartialEq, Eq)]
enum VdfParseError {
    Malformed,
}

fn is_numbered_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit())
}

/// Parse Steam's `libraryfolders.vdf`, keeping only the `"path"` key inside
/// numbered child blocks of `"libraryfolders"`. Every other key and nested
/// object (such as `"apps"`) is skipped while validating brace balance.
fn parse_libraryfolders_vdf(text: &str) -> Result<Vec<String>, VdfParseError> {
    let toks = tokenize(text);
    let mut i = 0usize;

    match toks.first() {
        Some(Tok::Str(s)) if s.eq_ignore_ascii_case("libraryfolders") => i += 1,
        _ => return Err(VdfParseError::Malformed),
    }
    match toks.get(i) {
        Some(Tok::Open) => i += 1,
        _ => return Err(VdfParseError::Malformed),
    }

    let mut paths = Vec::new();
    loop {
        match toks.get(i) {
            None => return Err(VdfParseError::Malformed),
            Some(Tok::Close) => {
                i += 1;
                break;
            }
            Some(Tok::Open) => return Err(VdfParseError::Malformed),
            Some(Tok::Str(key)) => {
                let numbered = is_numbered_key(key);
                i += 1;
                match toks.get(i) {
                    Some(Tok::Str(_)) => {
                        // Top-level scalar metadata (e.g. ContentStatsID); ignored.
                        i += 1;
                    }
                    Some(Tok::Open) => {
                        i += 1;
                        if numbered {
                            parse_vdf_folder_block(&toks, &mut i, &mut paths)?;
                        } else {
                            skip_nested(&toks, &mut i).map_err(|_| VdfParseError::Malformed)?;
                        }
                    }
                    _ => return Err(VdfParseError::Malformed),
                }
            }
        }
    }

    if i != toks.len() {
        return Err(VdfParseError::Malformed);
    }
    Ok(paths)
}

fn parse_vdf_folder_block(
    toks: &[Tok],
    i: &mut usize,
    paths: &mut Vec<String>,
) -> Result<(), VdfParseError> {
    loop {
        match toks.get(*i) {
            None => return Err(VdfParseError::Malformed),
            Some(Tok::Close) => {
                *i += 1;
                return Ok(());
            }
            Some(Tok::Open) => return Err(VdfParseError::Malformed),
            Some(Tok::Str(subkey)) => {
                let is_path = subkey == "path";
                *i += 1;
                match toks.get(*i) {
                    Some(Tok::Open) => {
                        *i += 1;
                        skip_nested(toks, i).map_err(|_| VdfParseError::Malformed)?;
                    }
                    Some(Tok::Str(val)) => {
                        if is_path {
                            paths.push(val.clone());
                        }
                        *i += 1;
                    }
                    _ => return Err(VdfParseError::Malformed),
                }
            }
        }
    }
}

/// Validate an absolute POSIX container/host path and split into components.
/// Splits raw segments on `/` rather than using `Path::components()` because
/// `Path::components()` silently drops non-leading `.` segments.
fn parse_container_path(raw: &str) -> Option<Vec<String>> {
    if raw.is_empty()
        || raw.len() > MAX_CONTAINER_PATH_BYTES
        || !raw.starts_with('/')
        || raw.contains('\0')
        || raw.contains('\\')
    {
        return None;
    }
    let mut out = Vec::new();
    for seg in raw[1..].split('/') {
        if seg == "." || seg == ".." {
            return None;
        }
        if !seg.is_empty() {
            out.push(seg.to_string());
        }
    }
    Some(out)
}

/// Validate a clean relative path (no leading `/`, `.`, `..`, NUL, or `\`).
fn parse_relative_path(raw: &str) -> Option<Vec<String>> {
    if raw.is_empty()
        || raw.len() > MAX_CONTAINER_PATH_BYTES
        || raw.starts_with('/')
        || raw.contains('\0')
        || raw.contains('\\')
    {
        return None;
    }
    let mut out = Vec::new();
    for seg in raw.split('/') {
        if seg == "." || seg == ".." {
            return None;
        }
        if !seg.is_empty() {
            out.push(seg.to_string());
        }
    }
    if out.is_empty() {
        return None;
    }
    Some(out)
}

/// Replace the final component of a relative root (e.g. `.local/share/Steam/steamapps`)
/// with `config` (`.local/share/Steam/config`).
fn config_rel_for_relative_root(rel_comps: &[String]) -> String {
    if rel_comps.len() <= 1 {
        return "config".to_string();
    }
    let mut parts: Vec<&str> = rel_comps[..rel_comps.len() - 1]
        .iter()
        .map(String::as_str)
        .collect();
    parts.push("config");
    parts.join("/")
}

fn is_foreign_main_library(path_comps: &[String]) -> bool {
    let ends_with = |suffix: &[&str]| {
        path_comps.len() >= suffix.len()
            && path_comps[path_comps.len() - suffix.len()..]
                .iter()
                .zip(suffix.iter())
                .all(|(a, b)| a == b)
    };
    ends_with(&[".local", "share", "Steam"]) || ends_with(&[".steam", "steam"])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrefixTarget {
    Home,
    Mount(usize),
    /// Keeps an invalid-source mount's valid destination in the table so a folder
    /// matching it never falls through to a shorter parent mount or the home.
    InvalidMount,
}

#[derive(Debug, PartialEq, Eq)]
enum PrefixMatch {
    Matched { target: PrefixTarget, rel: String },
    Ambiguous,
    None,
}

struct PrefixEntry {
    components: Vec<String>,
    target: PrefixTarget,
}

struct PrefixTable {
    entries: Vec<PrefixEntry>,
}

impl PrefixTable {
    fn lookup(&self, target_comps: &[String]) -> PrefixMatch {
        let mut best_len: usize = 0;
        let mut best_target: Option<PrefixTarget> = None;
        let mut tied = false;

        for entry in &self.entries {
            let plen = entry.components.len();
            if plen == 0 || plen > target_comps.len() {
                continue;
            }
            if target_comps[..plen] == entry.components[..] {
                if plen > best_len {
                    best_len = plen;
                    best_target = Some(entry.target);
                    tied = false;
                } else if plen == best_len {
                    tied = true;
                }
            }
        }

        if tied {
            return PrefixMatch::Ambiguous;
        }
        match best_target {
            Some(target) => PrefixMatch::Matched {
                target,
                rel: target_comps[best_len..].join("/"),
            },
            None => PrefixMatch::None,
        }
    }
}

enum DirResolveFd {
    Dir(std::fs::File),
    Missing,
    SymlinkOrNotDir,
}

/// Walk `rel` component-by-component from an already-open directory descriptor
/// using `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` so a directory
/// swapped for a symlink between steps can never redirect the open.
fn open_rel_dir_nofollow(
    base_fd: &std::fs::File,
    rel: &str,
) -> Result<DirResolveFd, std::io::Error> {
    open_rel_dir_nofollow_with_hook(base_fd, rel, |_| {})
}

fn open_rel_dir_nofollow_with_hook(
    base_fd: &std::fs::File,
    rel: &str,
    mut on_step: impl FnMut(&str),
) -> Result<DirResolveFd, std::io::Error> {
    if rel.contains('\0') || rel.contains('\\') {
        return Ok(DirResolveFd::SymlinkOrNotDir);
    }
    let relp = Path::new(rel);
    if relp.is_absolute() || has_traversal(relp) {
        return Ok(DirResolveFd::SymlinkOrNotDir);
    }
    if rel.split('/').any(|seg| seg == "." || seg == "..") {
        return Ok(DirResolveFd::SymlinkOrNotDir);
    }

    let mut current = base_fd.try_clone()?;
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        on_step(seg);
        match crate::nofollow_dir::open_dir_at(&current, std::ffi::OsStr::new(seg)) {
            Ok(next) => current = next,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DirResolveFd::Missing);
            }
            Err(e) if crate::nofollow_dir::is_symlink_or_not_dir(&e) => {
                return Ok(DirResolveFd::SymlinkOrNotDir);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(DirResolveFd::Dir(current))
}

fn dir_inode(fd: &std::fs::File) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fd.metadata().ok().map(|m| (m.dev(), m.ino()))
}

enum VdfRead {
    MissingOrSymlink,
    Unusable,
    Parsed(Vec<String>),
}

/// Open and parse `libraryfolders.vdf` directly inside `dir_fd` with `O_NOFOLLOW`,
/// closing any check-then-open gap. Absent, symlinked (`ELOOP`) or non-regular
/// entries skip quietly; I/O errors, over-cap sizes, non-UTF-8 and malformed VDF
/// return `Unusable` (sets `incomplete`).
fn read_vdf_at(dir_fd: &std::fs::File, max_manifest_bytes: u64) -> VdfRead {
    use std::io::Read;
    let file =
        match crate::nofollow_dir::open_file_at(dir_fd, std::ffi::OsStr::new("libraryfolders.vdf"))
        {
            Ok(Some(f)) => f,
            Ok(None) => return VdfRead::MissingOrSymlink,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || matches!(e.raw_os_error(), Some(libc::ELOOP)) =>
            {
                debug!("library-scan: skipping absent or symlinked libraryfolders.vdf");
                return VdfRead::MissingOrSymlink;
            }
            Err(_) => return VdfRead::Unusable,
        };
    let Ok(meta) = file.metadata() else {
        return VdfRead::Unusable;
    };
    if !meta.is_file() {
        return VdfRead::MissingOrSymlink;
    }
    if meta.len() > max_manifest_bytes {
        return VdfRead::Unusable;
    }
    let mut bytes = Vec::new();
    if file
        .take(max_manifest_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return VdfRead::Unusable;
    }
    if bytes.len() as u64 > max_manifest_bytes {
        return VdfRead::Unusable;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return VdfRead::Unusable;
    };
    match parse_libraryfolders_vdf(text) {
        Ok(paths) => VdfRead::Parsed(paths),
        Err(VdfParseError::Malformed) => VdfRead::Unusable,
    }
}

/// What one [`unusable_manifest`] does to a read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OnUnusable {
    /// The home walk: fail the scan.
    Fail,
    /// The amendment-115 reads: count it in [`ManifestSkips`] and read the ones after it.
    Count,
}

/// What to do with an entry whose `name` or `install_dir` is over [`MAX_FIELD_JSON_BYTES`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum OnLongField {
    /// The home reads: a dropped entry would read as "uninstalled".
    Cut,
    /// The helper's reads: count it in [`ManifestSkips`].
    Drop,
}

/// Collect `appmanifest_*.acf` entries directly from an open directory descriptor
/// via `/proc/self/fd` + `openat(..., O_NOFOLLOW)`, never re-resolving path names.
///
/// Deduplicates by appid. An invalid appid is dropped; symlinks, non-files, other
/// filenames, duplicates and the `max_entries` cap stay quiet. A failed read of the
/// directory, an entry or a manifest is `Err`, and so is passing `deadline`.
#[allow(clippy::too_many_arguments)]
fn collect_manifests_from_fd(
    dir_fd: &std::fs::File,
    dir_label: &Path,
    out: &mut Vec<ManifestEntry>,
    seen_appids: &mut HashSet<String>,
    max_entries: usize,
    max_manifest_bytes: u64,
    on_long: OnLongField,
    on_unusable: OnUnusable,
    deadline: Instant,
) -> Result<ManifestSkips, ScanError> {
    use std::io::Read;
    let mut skips = ManifestSkips::default();
    let rd = match crate::nofollow_dir::read_dir(dir_fd) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(skips),
        Err(e) => return Err(read_failure(dir_label, &e)),
    };
    for entry in rd {
        if out.len() >= max_entries {
            return Ok(skips);
        }
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        let Some(entry) = listed(dir_label, entry)? else {
            continue;
        };
        let fname_os = entry.file_name();
        let Some(fname) = fname_os.to_str() else {
            continue;
        };
        if !(fname.starts_with("appmanifest_") && fname.ends_with(".acf")) {
            continue;
        }
        let file = match crate::nofollow_dir::open_file_at(dir_fd, &fname_os) {
            Ok(Some(f)) => f,
            Ok(None) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP)) => {
                debug!("library-scan: refusing to read symlinked manifest");
                continue;
            }
            Err(e) => return Err(read_failure(&dir_label.join(fname), &e)),
        };
        let meta = match file.metadata() {
            Ok(m) => m,
            Err(e) => return Err(read_failure(&dir_label.join(fname), &e)),
        };
        if !meta.is_file() {
            continue;
        }
        let mut unusable = |class, reason: &str| match on_unusable {
            OnUnusable::Fail => Err(unusable_manifest(&dir_label.join(fname), class, reason)),
            OnUnusable::Count => {
                skips.unusable += 1;
                Ok(())
            }
        };
        let over_cap = |len: u64| format!("is {len} bytes, over the {max_manifest_bytes} byte cap");
        if meta.len() > max_manifest_bytes {
            unusable(CLASS_MANIFEST_OVER_CAP, &over_cap(meta.len()))?;
            continue;
        }
        let mut bytes = Vec::new();
        if let Err(e) = file
            .take(max_manifest_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
        {
            return Err(read_failure(&dir_label.join(fname), &e));
        }
        if bytes.len() as u64 > max_manifest_bytes {
            unusable(CLASS_MANIFEST_OVER_CAP, &over_cap(bytes.len() as u64))?;
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            unusable(CLASS_MANIFEST_NOT_UTF8, "is not valid UTF-8")?;
            continue;
        };
        match parse_acf(text) {
            Ok(parsed) if on_long == OnLongField::Drop && has_long_field(&parsed) => {
                skips.too_long += 1
            }
            Ok(mut parsed) => {
                cut_long_field(&mut parsed.name);
                cut_long_field(&mut parsed.install_dir);
                if seen_appids.insert(parsed.external_id.clone()) {
                    out.push(parsed);
                }
            }
            // Never echo the value. Such an appid can never have been ingested, so
            // omitting it prunes nothing (spec §10).
            Err(AcfParseError::InvalidAppid) => {
                debug!("library-scan: manifest has an appid that fails validation — dropped");
            }
            Err(AcfParseError::Malformed) => unusable(
                CLASS_MANIFEST_UNPARSABLE,
                "failed to parse (malformed or incomplete)",
            )?,
        }
    }
    Ok(skips)
}

fn json_len(s: &str) -> usize {
    serde_json::to_string(s).map_or(usize::MAX, |j| j.len())
}

fn has_long_field(entry: &ManifestEntry) -> bool {
    json_len(&entry.name) > MAX_FIELD_JSON_BYTES
        || json_len(&entry.install_dir) > MAX_FIELD_JSON_BYTES
}

fn cut_long_field(field: &mut String) {
    let mut len = "\"\"".len();
    let cut = field.char_indices().find_map(|(at, c)| {
        len += json_len(c.encode_utf8(&mut [0; 4])) - "\"\"".len();
        (len > MAX_FIELD_JSON_BYTES).then_some(at)
    });
    if let Some(at) = cut {
        // A copy: `truncate` would keep the whole allocation.
        *field = field[..at].to_owned();
    }
}

/// Manifests a descriptor read skipped. `unusable` (over the size cap, not UTF-8,
/// malformed) sets `incomplete`; `too_long` (a field over the cap) does not.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ManifestSkips {
    pub(crate) unusable: usize,
    pub(crate) too_long: usize,
}

fn overlaps_root(root: &Path, path: &Path) -> bool {
    mount_policy::is_under(root, path) || mount_policy::is_under(path, root)
}

/// Resolve symlinks along the existing prefix of `p` for refusal checks.
/// A non-existent host path (not bind-mounted in the agent container) keeps its
/// lexical suffix over the canonical existing prefix, matching `mount_policy.rs`;
/// a broken/unresolvable symlink or metadata error fails closed (`Err`).
fn resolve_for_refusal(p: &Path) -> Result<PathBuf, ()> {
    let mut cur = PathBuf::from("/");
    let mut comps = p.components().peekable();
    while let Some(c) = comps.next() {
        let std::path::Component::Normal(part) = c else {
            continue;
        };
        let next = cur.join(part);
        match std::fs::symlink_metadata(&next) {
            Ok(m) if m.file_type().is_symlink() => {
                cur = next.canonicalize().map_err(|_| ())?;
            }
            Ok(_) => {
                cur = next;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                cur = next;
                for rem in comps {
                    if let std::path::Component::Normal(r) = rem {
                        cur.push(r);
                    }
                }
                return Ok(cur);
            }
            Err(_) => return Err(()),
        }
    }
    Ok(cur)
}

/// Re-check a scan mount source against the homes root, template root and
/// `MountPolicy`, forcing `:ro` even when the allow entry permits `:rw`.
/// Refuses equal, nested or containing relationships on both the written and
/// canonical paths; resolution only ever refuses.
fn check_scan_mount_policy(
    mount_index: usize,
    source: &str,
    home_root: &Path,
    template_root: Option<&Path>,
    policy: &MountPolicy,
) -> Result<(PathBuf, String), ()> {
    if source.contains([':', '\n', '\0']) {
        return Err(());
    }
    let src_comps = parse_container_path(source).ok_or(())?;
    if src_comps.is_empty() {
        return Err(());
    }

    let lexical_src = mount_policy::lexical_normalize(Path::new(source));
    let canonical_src = resolve_for_refusal(&lexical_src)?;

    let lexical_home = mount_policy::lexical_normalize(home_root);
    let canonical_home = mount_policy::resolve_existing_prefix(&lexical_home);
    if overlaps_root(&lexical_home, &lexical_src)
        || overlaps_root(&canonical_home, &canonical_src)
        || overlaps_root(&lexical_home, &canonical_src)
        || overlaps_root(&canonical_home, &lexical_src)
    {
        return Err(());
    }
    if let Some(tr) = template_root {
        let lexical_tr = mount_policy::lexical_normalize(tr);
        let canonical_tr = mount_policy::resolve_existing_prefix(&lexical_tr);
        if overlaps_root(&lexical_tr, &lexical_src)
            || overlaps_root(&canonical_tr, &canonical_src)
            || overlaps_root(&lexical_tr, &canonical_src)
            || overlaps_root(&canonical_tr, &lexical_src)
        {
            return Err(());
        }
    }

    let candidate = format!("{}:/scan/{mount_index}:ro", lexical_src.display());
    let vetted = policy.check(&candidate).map_err(|_| ())?;
    if !vetted.ends_with(":ro") {
        return Err(());
    }
    Ok((lexical_src, vetted))
}

struct QueuedMount {
    mount_index: usize,
    source: PathBuf,
    bind_spec: String,
    relative_paths: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn extend_with_library_folders(
    scan: &ScanTask,
    root_path: &Path,
    root_fd: &std::fs::File,
    configured_root: &Path,
    root_owner: (u32, u32),
    home_comps: &[String],
    env: &ScanHostEnv,
    mount_reader: &dyn MountReader,
    home_walk: &mut HomeWalkResult,
    counts: &mut SkipCounts,
) {
    // Build prefix table: home_container_path + first MAX_SCAN_MOUNTS scan_mounts.
    let mut prefix_entries = vec![PrefixEntry {
        components: home_comps.to_vec(),
        target: PrefixTarget::Home,
    }];
    if scan.scan_mounts.len() > MAX_SCAN_MOUNTS {
        counts.refused_by_policy += scan.scan_mounts.len() - MAX_SCAN_MOUNTS;
    }
    let kept_mounts = &scan.scan_mounts[..scan.scan_mounts.len().min(MAX_SCAN_MOUNTS)];
    for (idx, m) in kept_mounts.iter().enumerate() {
        let Some(dest_comps) = parse_container_path(&m.destination).filter(|c| !c.is_empty())
        else {
            counts.bad_path += 1;
            continue;
        };
        let source_syntax_ok = !m.source.contains([':', '\n', '\0'])
            && parse_container_path(&m.source).is_some_and(|c| !c.is_empty());
        if !source_syntax_ok {
            counts.bad_path += 1;
            if dest_comps != home_comps {
                prefix_entries.push(PrefixEntry {
                    components: dest_comps,
                    target: PrefixTarget::InvalidMount,
                });
            }
            continue;
        }
        if dest_comps == home_comps {
            counts.ambiguous += 1;
            continue;
        }
        prefix_entries.push(PrefixEntry {
            components: dest_comps,
            target: PrefixTarget::Mount(idx),
        });
    }
    let table = PrefixTable {
        entries: prefix_entries,
    };

    // Open vdf parent dirs with O_NOFOLLOW per relative root's Steam root:
    // steamapps/libraryfolders.vdf then config/libraryfolders.vdf, plus .local/share/Steam/config.
    let mut vdf_dir_fds: Vec<std::fs::File> = Vec::new();
    let mut seen_vdf_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut seen_vdf_rels: HashSet<String> = HashSet::new();

    let mut add_vdf_dir = |rel: &str, counts: &mut SkipCounts| {
        if !seen_vdf_rels.insert(rel.to_string()) {
            return;
        }
        match open_rel_dir_nofollow(root_fd, rel) {
            Ok(DirResolveFd::Dir(fd)) => {
                if let Some(ino) = dir_inode(&fd) {
                    if seen_vdf_inodes.insert(ino) {
                        vdf_dir_fds.push(fd);
                    }
                }
            }
            Ok(DirResolveFd::Missing | DirResolveFd::SymlinkOrNotDir) => {}
            Err(_) => counts.vdf_unusable += 1,
        }
    };

    for rel in &scan.relative_roots {
        if let Some(rel_comps) = parse_relative_path(rel) {
            let norm_rel = rel_comps.join("/");
            add_vdf_dir(&norm_rel, counts);
            let cfg_rel = config_rel_for_relative_root(&rel_comps);
            add_vdf_dir(&cfg_rel, counts);
        }
    }
    add_vdf_dir(".local/share/Steam/config", counts);

    // Parse vdf files up to MAX_VDF_FOLDERS distinct entries across all files together.
    let mut vdf_paths: Vec<String> = Vec::new();
    let mut seen_vdf_entries: HashSet<String> = HashSet::new();
    for dir_fd in &vdf_dir_fds {
        if Instant::now() >= env.deadline {
            counts.vdf_unusable += 1;
            return;
        }
        match read_vdf_at(dir_fd, scan.max_manifest_bytes) {
            VdfRead::MissingOrSymlink => {}
            VdfRead::Unusable => counts.vdf_unusable += 1,
            VdfRead::Parsed(paths) => {
                for p in paths {
                    if !seen_vdf_entries.insert(p.clone()) {
                        continue;
                    }
                    if vdf_paths.len() >= MAX_VDF_FOLDERS {
                        counts.unmapped += 1;
                        continue;
                    }
                    vdf_paths.push(p);
                }
            }
        }
    }

    let known_rel_roots: HashSet<String> = scan
        .relative_roots
        .iter()
        .filter_map(|r| parse_relative_path(r).map(|c| c.join("/")))
        .collect();

    let mut in_home_vdf_rels: Vec<String> = Vec::new();
    let mut seen_in_home_rels: HashSet<String> = HashSet::new();
    let mut queued_mounts: Vec<QueuedMount> = Vec::new();
    let mut seen_mount_rels: HashSet<(usize, String)> = HashSet::new();
    let mut policy_cache: Vec<Option<Result<(PathBuf, String), ()>>> =
        vec![None; kept_mounts.len()];

    let mut queue_mount_folder = |mount_idx: usize, rel: String, counts: &mut SkipCounts| {
        if !seen_mount_rels.insert((mount_idx, rel.clone())) {
            return;
        }
        let verdict = policy_cache[mount_idx].get_or_insert_with(|| {
            check_scan_mount_policy(
                mount_idx,
                &kept_mounts[mount_idx].source,
                configured_root,
                env.template_root.as_deref(),
                &env.mount_policy,
            )
        });
        let Ok((source, bind_spec)) = verdict.as_ref() else {
            counts.refused_by_policy += 1;
            return;
        };
        if let Some(existing) = queued_mounts
            .iter_mut()
            .find(|q| q.mount_index == mount_idx)
        {
            existing.relative_paths.push(rel);
        } else {
            queued_mounts.push(QueuedMount {
                mount_index: mount_idx,
                source: source.clone(),
                bind_spec: bind_spec.clone(),
                relative_paths: vec![rel],
            });
        }
    };

    // Implicit entries: each relative root at home_container_path/<rel> (catches mounts
    // overlaying steamapps even when no libraryfolders.vdf is present in the home).
    for rel in &scan.relative_roots {
        let Some(rel_comps) = parse_relative_path(rel) else {
            continue;
        };
        let mut full = Vec::with_capacity(home_comps.len() + rel_comps.len());
        full.extend_from_slice(home_comps);
        full.extend(rel_comps);
        match table.lookup(&full) {
            PrefixMatch::Matched {
                target: PrefixTarget::Home,
                ..
            } => {}
            PrefixMatch::Matched {
                target: PrefixTarget::Mount(idx),
                rel,
            } => queue_mount_folder(idx, rel, counts),
            PrefixMatch::Matched {
                target: PrefixTarget::InvalidMount,
                ..
            } => {}
            PrefixMatch::Ambiguous => counts.ambiguous += 1,
            PrefixMatch::None => {}
        }
    }

    // Explicit vdf entries: map <p>/steamapps by longest whole-component prefix.
    for raw in &vdf_paths {
        let Some(path_comps) = parse_container_path(raw) else {
            counts.bad_path += 1;
            continue;
        };
        let mut steamapps_comps = Vec::with_capacity(path_comps.len() + 1);
        steamapps_comps.extend_from_slice(&path_comps);
        steamapps_comps.push("steamapps".to_string());

        match table.lookup(&steamapps_comps) {
            PrefixMatch::Matched {
                target: PrefixTarget::Home,
                rel,
            } => {
                if known_rel_roots.contains(&rel) {
                    continue;
                }
                if seen_in_home_rels.insert(rel.clone()) {
                    in_home_vdf_rels.push(rel);
                }
            }
            PrefixMatch::Matched {
                target: PrefixTarget::Mount(idx),
                rel,
            } => queue_mount_folder(idx, rel, counts),
            PrefixMatch::Matched {
                target: PrefixTarget::InvalidMount,
                ..
            } => {}
            PrefixMatch::Ambiguous => counts.ambiguous += 1,
            PrefixMatch::None => {
                if is_foreign_main_library(&path_comps) {
                    counts.foreign_prefix += 1;
                } else {
                    counts.unmapped += 1;
                }
            }
        }
    }

    // Walk mapped in-home vdf folders via openat(O_NOFOLLOW) (direct manifests only, no depth search).
    for rel in &in_home_vdf_rels {
        if home_walk.entries.len() >= scan.max_entries {
            break;
        }
        if Instant::now() >= env.deadline {
            counts.mount_unreadable += 1;
            return;
        }
        match open_rel_dir_nofollow(root_fd, rel) {
            Ok(DirResolveFd::Missing) => {}
            Ok(DirResolveFd::SymlinkOrNotDir) => counts.bad_path += 1,
            Err(_) => counts.mount_unreadable += 1,
            Ok(DirResolveFd::Dir(dir_fd)) => {
                let joined = root_path.join(rel);
                if !home_walk.seen_dirs.insert(joined.clone()) {
                    continue;
                }
                if let Some(ino) = dir_inode(&dir_fd) {
                    if !home_walk.seen_inodes.insert(ino) {
                        continue;
                    }
                }
                match collect_manifests_from_fd(
                    &dir_fd,
                    &joined,
                    &mut home_walk.entries,
                    &mut home_walk.seen_appids,
                    scan.max_entries,
                    scan.max_manifest_bytes,
                    OnLongField::Cut,
                    OnUnusable::Count,
                    env.deadline,
                ) {
                    Ok(skips) => counts.manifest_unusable += skips.unusable,
                    Err(e) => {
                        counts.mount_unreadable += 1;
                        if e.class == CLASS_TIMED_OUT {
                            return;
                        }
                    }
                }
            }
        }
    }

    // Sort by scan_mounts order and cap at MAX_BOUND_MOUNTS (8). Never invoke MountReader
    // as root (uid == 0): a root-owned home refuses all mount reads without failing the scan.
    queued_mounts.sort_by_key(|q| q.mount_index);
    if queued_mounts.len() > MAX_BOUND_MOUNTS {
        for dropped in queued_mounts.drain(MAX_BOUND_MOUNTS..) {
            counts.refused_by_policy += dropped.relative_paths.len();
        }
    }
    if root_owner.0 == 0 {
        for qm in queued_mounts {
            counts.root_owned_home += qm.relative_paths.len();
        }
        return;
    }

    // Read vetted mount folders through MountReader, all in one call.
    if queued_mounts.is_empty() || home_walk.entries.len() >= scan.max_entries {
        return;
    }
    if Instant::now() >= env.deadline {
        counts.helper_failed += 1;
        return;
    }
    let remaining = scan.max_entries - home_walk.entries.len();
    let reqs: Vec<MountReadRequest> = queued_mounts
        .into_iter()
        .map(|qm| MountReadRequest {
            mount_index: qm.mount_index,
            source: qm.source,
            bind_spec: qm.bind_spec,
            relative_paths: qm.relative_paths,
            remaining_entries: remaining,
            max_manifest_bytes: scan.max_manifest_bytes,
            deadline: env.deadline,
            uid_gid: root_owner,
        })
        .collect();
    let mut returned = 0;
    for (req, result) in reqs.iter().zip(mount_reader.read_mounts(&reqs)) {
        match result {
            Ok(outcome) => {
                returned += outcome.entries.len();
                for entry in outcome.entries {
                    if home_walk.entries.len() >= scan.max_entries {
                        break;
                    }
                    if is_valid_appid(&entry.external_id)
                        && home_walk.seen_appids.insert(entry.external_id.clone())
                    {
                        home_walk.entries.push(entry);
                    }
                }
                counts.mount_unreadable += outcome.unreadable_folders;
                counts.manifest_unusable += outcome.unusable_manifests;
                counts.entry_too_long += outcome.long_entries;
            }
            Err(MountReadError::ReaderAbsent) => {
                counts.mount_reader_absent += req.relative_paths.len();
            }
            Err(MountReadError::Unreadable) => {
                counts.mount_unreadable += req.relative_paths.len();
            }
            Err(MountReadError::HelperFailed(_)) => {
                counts.helper_failed += 1;
            }
            Err(MountReadError::SourceMissing) => {
                counts.mount_source_missing += req.relative_paths.len();
            }
        }
    }
    // The reader stops at the shared budget. Entries it spent on appids already seen
    // leave the report short of max_entries with folders unread, so the scan is incomplete.
    if returned >= remaining && home_walk.entries.len() < scan.max_entries {
        counts.mount_unreadable += 1;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;

    fn fixture(name: &str) -> String {
        // CARGO_MANIFEST_DIR is node-agent/ (this crate's root).
        let path = format!(
            "{}/tests/fixtures/steam_acf/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading fixture {path}: {e}"))
    }

    // ── Parser: real lab-host manifests ─────────────────────────────────────

    #[test]
    fn parses_the_five_allowlisted_keys() {
        let text = fixture("appmanifest_517710.acf");
        let entry = parse_acf(&text).expect("well-formed fixture must parse");
        assert_eq!(entry.external_id, "517710");
        assert_eq!(entry.name, "Redout: Enhanced Edition");
        assert_eq!(entry.install_dir, "Redout");
        assert_eq!(entry.size_on_disk, 4_895_251_090);
        assert_eq!(entry.state_flags, 4);
    }

    #[test]
    fn handles_comma_and_colon_in_name() {
        let text = fixture("appmanifest_2183900.acf");
        let entry = parse_acf(&text).unwrap();
        assert_eq!(entry.name, "Warhammer 40,000: Space Marine 2");
        assert_eq!(entry.external_id, "2183900");
        assert_eq!(entry.state_flags, 6); // the one 9-manifest outlier
    }

    #[test]
    fn handles_en_dash_in_name() {
        let text = fixture("appmanifest_2536520.acf");
        let entry = parse_acf(&text).unwrap();
        assert_eq!(
            entry.name,
            "Diablo II: Resurrected \u{2013} Infernal Edition"
        );
        assert_eq!(entry.external_id, "2536520");
    }

    #[test]
    fn last_owner_cannot_escape_the_parser() {
        // All 9 fixtures carry LastOwner; belt-and-braces over the type-level
        // guarantee, the serialized JSON must never contain it either.
        const SCRUBBED_STEAMID: &str = "76561190000000000";
        let names = [
            "appmanifest_1493710.acf",
            "appmanifest_1628350.acf",
            "appmanifest_2180100.acf",
            "appmanifest_2183900.acf",
            "appmanifest_228980.acf",
            "appmanifest_2536520.acf",
            "appmanifest_3179810.acf",
            "appmanifest_4183110.acf",
            "appmanifest_517710.acf",
        ];
        for name in names {
            let text = fixture(name);
            assert!(
                text.contains("LastOwner"),
                "fixture {name} must actually contain LastOwner for this test to mean anything"
            );
            let entry = parse_acf(&text).unwrap_or_else(|e| panic!("{name} must parse: {e:?}"));
            let json = serde_json::to_string(&entry).unwrap();
            assert!(
                !json.contains(SCRUBBED_STEAMID),
                "{name}: LastOwner's value leaked into the parsed struct: {json}"
            );
        }
    }

    #[test]
    fn all_nine_fixtures_parse_with_expected_appids() {
        let expected = [
            "1493710", "1628350", "2180100", "2183900", "228980", "2536520", "3179810", "4183110",
            "517710",
        ];
        for appid in expected {
            let text = fixture(&format!("appmanifest_{appid}.acf"));
            let entry = parse_acf(&text).unwrap();
            assert_eq!(entry.external_id, appid);
        }
    }

    // ── Parser: malformed / injection ───────────────────────────────────────

    #[test]
    fn empty_appid_is_dropped() {
        let text = r#""AppState" { "appid" "" "name" "x" }"#;
        assert_eq!(parse_acf(text), Err(AcfParseError::InvalidAppid));
    }

    #[test]
    fn zero_appid_is_dropped() {
        let text = r#""AppState" { "appid" "0" "name" "x" }"#;
        assert_eq!(parse_acf(text), Err(AcfParseError::InvalidAppid));
    }

    #[test]
    fn injection_appid_is_dropped() {
        let text = r#""AppState" { "appid" "1; rm -rf /" "name" "x" }"#;
        assert_eq!(parse_acf(text), Err(AcfParseError::InvalidAppid));
    }

    #[test]
    fn too_long_appid_is_dropped() {
        let text = r#""AppState" { "appid" "99999999999" "name" "x" }"#;
        assert_eq!(parse_acf(text), Err(AcfParseError::InvalidAppid));
    }

    #[test]
    fn ten_digit_appid_is_accepted() {
        let text = r#""AppState" { "appid" "1234567890" "name" "x" }"#;
        assert_eq!(parse_acf(text).unwrap().external_id, "1234567890");
    }

    #[test]
    fn truncated_manifest_is_malformed() {
        let full = fixture("appmanifest_517710.acf");
        let torn = &full[..full.len() / 2];
        assert_eq!(parse_acf(torn), Err(AcfParseError::Malformed));
    }

    #[test]
    fn missing_appstate_wrapper_is_malformed() {
        assert_eq!(
            parse_acf(r#"{ "appid" "1" }"#),
            Err(AcfParseError::Malformed)
        );
    }

    #[test]
    fn missing_appid_key_is_malformed() {
        let text = r#""AppState" { "name" "no appid here" }"#;
        assert_eq!(parse_acf(text), Err(AcfParseError::Malformed));
    }

    #[test]
    fn nested_objects_are_skipped_wholesale() {
        let text = r#""AppState"
        {
            "appid" "42"
            "name" "Nested Test"
            "InstalledDepots"
            {
                "42001" { "manifest" "123" "size" "456" }
            }
            "UserConfig" {}
            "StateFlags" "4"
        }"#;
        let entry = parse_acf(text).unwrap();
        assert_eq!(entry.external_id, "42");
        assert_eq!(entry.name, "Nested Test");
        assert_eq!(entry.state_flags, 4);
    }

    // ── Walk: containment, symlinks, caps ───────────────────────────────────

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn synth_manifest(appid: &str) -> String {
        format!(
            r#""AppState" {{ "appid" "{appid}" "name" "Game {appid}" "installdir" "d{appid}" "SizeOnDisk" "1" "StateFlags" "4" "LastOwner" "76561190000000000" }}"#
        )
    }

    /// Named acceptance test: a root_path outside the agent's configured home
    /// root is refused and reported as an error, and the walk never runs.
    #[test]
    fn root_path_outside_configured_home_root_is_refused() {
        let scan = ScanTask {
            scan_id: "s1".into(),
            root_path: "/definitely/outside/anything".into(),
            relative_roots: vec![".local/share/Steam/steamapps".into()],
            max_entries: 512,
            max_manifest_bytes: 1_048_576,
            home_container_path: None,
            scan_mounts: Vec::new(),
        };
        let configured_root = Some(PathBuf::from("/mnt/user/appdata/quasar/homes"));
        let result = scan_root_path(&scan, configured_root);
        let err = result.expect_err("a root_path outside the configured root must be refused");
        assert!(!err.message.is_empty());
    }

    /// The positive case, proving the refusal above tests containment and not
    /// just "always errors": a contained root_path that doesn't exist yet is
    /// "nothing to scan", not an error.
    #[test]
    fn root_path_under_configured_home_root_is_walked() {
        let scan = ScanTask {
            scan_id: "s1".into(),
            root_path: "/mnt/user/appdata/quasar/homes/some-opaque-id".into(),
            relative_roots: vec![".local/share/Steam/steamapps".into()],
            max_entries: 512,
            max_manifest_bytes: 1_048_576,
            home_container_path: None,
            scan_mounts: Vec::new(),
        };
        let configured_root = Some(PathBuf::from("/mnt/user/appdata/quasar/homes"));
        let entries = scan_root_path(&scan, configured_root)
            .expect("a contained root_path must not be refused");
        assert!(entries.is_empty());
    }

    /// A volume-driver instance (or one that lost its home-root config) has
    /// nothing to walk against — refuse rather than no-op indistinguishably
    /// from "scanned, found nothing".
    #[test]
    fn no_configured_home_root_is_refused() {
        let scan = ScanTask {
            scan_id: "s1".into(),
            root_path: "/mnt/user/appdata/quasar/homes/some-opaque-id".into(),
            relative_roots: vec![],
            max_entries: 512,
            max_manifest_bytes: 1_048_576,
            home_container_path: None,
            scan_mounts: Vec::new(),
        };
        let result = scan_root_path(&scan, None);
        assert!(result.is_err());
    }

    #[test]
    fn traversal_in_root_path_is_refused() {
        assert!(has_traversal(Path::new("/data/homes/../../etc")));
        assert!(!has_traversal(Path::new("/data/homes/u/a")));
    }

    #[test]
    fn a_relative_root_outside_the_home_or_missing_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("u1");
        fs::create_dir_all(&home).unwrap();
        let outside = dir.path().join("steamapps");
        write(
            &outside.join("appmanifest_111111.acf"),
            &synth_manifest("111111"),
        );
        let roots = [
            outside.to_str().unwrap().to_string(),
            "../steamapps".to_string(),
            ".local/share/Steam/steamapps".to_string(),
        ];
        let entries = walk_and_parse(&home, &roots, 512, 1_048_576).unwrap();
        assert!(entries.is_empty(), "{entries:?}");
    }

    /// The home walk's read of one directory.
    fn collect_dir(
        dir: &Path,
        max_entries: usize,
        deadline: Instant,
    ) -> Result<Vec<ManifestEntry>, ScanError> {
        let mut out = Vec::new();
        collect_manifests_from_fd(
            &crate::nofollow_dir::open_dir(dir).unwrap(),
            dir,
            &mut out,
            &mut HashSet::new(),
            max_entries,
            1_048_576,
            OnLongField::Cut,
            OnUnusable::Fail,
            deadline,
        )?;
        Ok(out)
    }

    /// Both home reads: the walk, and a folder `libraryfolders.vdf` names.
    #[test]
    fn a_home_entry_with_an_over_long_name_is_cut_and_still_reported() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let steamapps = user_home.join(".local/share/Steam/steamapps");
        let long = "\u{1}é".repeat(100_000);
        let manifest = |appid: &str| {
            format!(r#""AppState" {{ "appid" "{appid}" "name" "{long}" "installdir" "{long}" }}"#)
        };
        write(&steamapps.join("appmanifest_1.acf"), &manifest("1"));
        write(
            &user_home.join("extra/steamapps/appmanifest_2.acf"),
            &manifest("2"),
        );
        write(
            &steamapps.join("libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/extra"]),
        );
        let task = make_task(&user_home, Some("/home/quasar"), vec![]);
        let outcome = scan_root_path_with(&task, &make_env(&homes, ""), &NoopMountReader).unwrap();
        assert!(!outcome.incomplete);
        assert_eq!(outcome.counts.entry_too_long, 0);
        let mut ids: Vec<_> = outcome.entries.iter().map(|e| &e.external_id).collect();
        ids.sort();
        assert_eq!(ids, ["1", "2"]);
        for field in outcome
            .entries
            .iter()
            .flat_map(|e| [&e.name, &e.install_dir])
        {
            // `\u0001` and `é` take 6 and 2 bytes: 63 pairs and one more `\u0001`.
            assert_eq!(*field, format!("{}\u{1}", "\u{1}é".repeat(63)));
            assert!(field.capacity() <= MAX_FIELD_JSON_BYTES);
        }
    }

    #[test]
    fn symlinked_manifest_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let steamapps = dir.path().join("steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        let real = dir.path().join("real_manifest.acf");
        write(&real, &synth_manifest("111111"));
        let link = steamapps.join("appmanifest_111111.acf");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let out = collect_dir(&steamapps, 512, far_deadline()).unwrap();
        assert!(out.is_empty(), "a symlinked manifest must never be read");
    }

    /// An *intermediate* path component (`.local`, not the final `steamapps`
    /// directory) replaced with a symlink outside `root_path`. A naive
    /// `root.join(rel)` + one `symlink_metadata` call only checks the FINAL
    /// component — the kernel resolves every earlier one transparently — so
    /// it walks straight through and reads manifests outside the configured
    /// home root. A real user can trigger this: their Steam home is
    /// bind-mounted read-write into their own container, so they control
    /// every path component under it, including `.local`.
    #[test]
    fn intermediate_symlink_in_relative_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();

        // Outside root — stands in for "another user's home".
        let outside = dir.path().join("outside-another-users-home");
        let outside_steamapps = outside.join("share/Steam/steamapps");
        fs::create_dir_all(&outside_steamapps).unwrap();
        write(
            &outside_steamapps.join("appmanifest_999999.acf"),
            &synth_manifest("999999"),
        );

        // `root/.local` is a symlink to `outside` — an ancestor of the final
        // `steamapps` component, not that component itself.
        std::os::unix::fs::symlink(&outside, root.join(".local")).unwrap();

        let entries = walk_and_parse(
            &root,
            &[".local/share/Steam/steamapps".to_string()],
            512,
            1_048_576,
        )
        .unwrap();
        assert!(
            entries.is_empty(),
            "the walk must not follow a symlinked intermediate directory out of root_path: got {entries:?}"
        );
    }

    #[test]
    fn max_entries_cap_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let steamapps = dir.path().join("steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        for n in 0..10 {
            let appid = format!("{}", 1000 + n);
            write(
                &steamapps.join(format!("appmanifest_{appid}.acf")),
                &synth_manifest(&appid),
            );
        }
        let out = collect_dir(&steamapps, 3, far_deadline()).unwrap();
        assert_eq!(
            out.len(),
            3,
            "max_entries must cap the number of parsed manifests"
        );
    }

    /// Scan a library holding one good manifest and `bad` named `bad_name`.
    fn scan_with_bad_manifest(
        bad_name: &str,
        bad: &[u8],
        max_manifest_bytes: u64,
    ) -> Result<Vec<ManifestEntry>, ScanError> {
        let dir = tempfile::tempdir().unwrap();
        let steamapps = dir.path().join("steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        write(
            &steamapps.join("appmanifest_333333.acf"),
            &synth_manifest("333333"),
        );
        fs::write(steamapps.join(bad_name), bad).unwrap();
        walk_and_parse(dir.path(), &[], 512, max_manifest_bytes)
    }

    #[test]
    fn oversized_manifest_fails_the_scan() {
        let big_name = "x".repeat(2000);
        let content = format!(
            r#""AppState" {{ "appid" "222222" "name" "{big_name}" "installdir" "d" "SizeOnDisk" "1" "StateFlags" "4" }}"#
        );
        // The good manifest is ~140 bytes; the padded one ~2000+.
        let err = scan_with_bad_manifest("appmanifest_222222.acf", content.as_bytes(), 300)
            .expect_err("an oversized manifest must fail the scan, not shorten it");
        assert!(err.message.contains("appmanifest_222222.acf"), "{err}");
        assert!(err.message.contains("byte cap"), "{err}");
    }

    #[test]
    fn truncated_manifest_fails_the_scan() {
        let full = synth_manifest("222222");
        let err = scan_with_bad_manifest(
            "appmanifest_222222.acf",
            &full.as_bytes()[..full.len() / 2],
            1_048_576,
        )
        .expect_err("a truncated manifest must fail the scan");
        assert!(err.message.contains("appmanifest_222222.acf"), "{err}");
        assert!(err.message.contains("malformed or incomplete"), "{err}");
    }

    #[test]
    fn empty_manifest_fails_the_scan() {
        let err = scan_with_bad_manifest("appmanifest_222222.acf", b"", 1_048_576).unwrap_err();
        assert!(err.message.contains("appmanifest_222222.acf"), "{err}");
    }

    #[test]
    fn non_utf8_manifest_fails_the_scan() {
        let mut bad = synth_manifest("222222").into_bytes();
        bad.extend_from_slice(&[0xff, 0xfe]);
        let err = scan_with_bad_manifest("appmanifest_222222.acf", &bad, 1_048_576).unwrap_err();
        assert!(err.message.contains("appmanifest_222222.acf"), "{err}");
        assert!(err.message.contains("UTF-8"), "{err}");
    }

    #[test]
    fn invalid_appid_manifest_is_dropped_and_the_good_one_is_still_reported() {
        let bad = r#""AppState" { "appid" "1; rm -rf /" "name" "x" }"#;
        let entries =
            scan_with_bad_manifest("appmanifest_222222.acf", bad.as_bytes(), 1_048_576).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].external_id, "333333");
    }

    /// The control plane trims the appid before validating, so a padded one
    /// can have an observation; the agent must report it, normalised.
    #[test]
    fn whitespace_padded_appid_is_reported_trimmed() {
        for padded in [" 222222 ", "222222\n", "\u{a0}222222\t"] {
            let manifest = format!(r#""AppState" {{ "appid" "{padded}" "name" "x" }}"#);
            let entries =
                scan_with_bad_manifest("appmanifest_222222.acf", manifest.as_bytes(), 1_048_576)
                    .unwrap();
            let mut ids: Vec<_> = entries.iter().map(|e| e.external_id.as_str()).collect();
            ids.sort();
            assert_eq!(ids, ["222222", "333333"], "padded {padded:?}");
        }
    }

    #[test]
    fn missing_appid_manifest_fails_the_scan() {
        let bad = r#""AppState" { "name" "no appid" }"#;
        scan_with_bad_manifest("appmanifest_222222.acf", bad.as_bytes(), 1_048_576).unwrap_err();
    }

    #[test]
    fn garbage_in_a_file_that_is_not_a_manifest_is_ignored() {
        for name in [
            "appmanifest_222222.acf.tmp",
            "libraryfolder.vdf",
            "appmanifest_222222.bak",
        ] {
            let entries = scan_with_bad_manifest(name, &[0xff, b'{', b'"'], 1_048_576).unwrap();
            assert_eq!(entries.len(), 1, "{name} must not be read as a manifest");
        }
    }

    /// Well-formed states Steam really writes must stay entries, not failures:
    /// update pending (StateFlags 1026) with nested depot objects, a filename
    /// that disagrees with the appid, and unknown keys.
    #[test]
    fn well_formed_manifests_in_odd_states_still_scan() {
        let dir = tempfile::tempdir().unwrap();
        let steamapps = dir.path().join("steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        write(
            &steamapps.join("appmanifest_111.acf"),
            r#""AppState" { "appid" "222" "name" "Mismatch" "StateFlags" "1026"
               "BytesToDownload" "5" "FutureKey" "x"
               "InstalledDepots" { "223" { "manifest" "9" "size" "1" } }
               "UserConfig" { "language" "english" } }"#,
        );
        for f in ["1493710", "228980", "2183900"] {
            write(
                &steamapps.join(format!("appmanifest_{f}.acf")),
                &fixture(&format!("appmanifest_{f}.acf")),
            );
        }
        let entries = walk_and_parse(dir.path(), &[], 512, 1_048_576).unwrap();
        assert_eq!(entries.len(), 4);
    }

    #[test]
    fn steamapps_found_within_depth_cap_is_scanned() {
        let dir = tempfile::tempdir().unwrap();
        // depth: .local(1)/share(2)/Steam(3)/steamapps(4)
        let steamapps = dir
            .path()
            .join(".local")
            .join("share")
            .join("Steam")
            .join("steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        write(
            &steamapps.join("appmanifest_444444.acf"),
            &synth_manifest("444444"),
        );

        let entries = walk_and_parse(dir.path(), &[], 512, 1_048_576).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].external_id, "444444");
    }

    #[test]
    fn steamapps_beyond_depth_cap_is_not_scanned() {
        let dir = tempfile::tempdir().unwrap();
        // depth 5 — one level deeper than SCAN_STEAMAPPS_MAX_DEPTH (4).
        let steamapps = dir
            .path()
            .join("a")
            .join("b")
            .join("c")
            .join("d")
            .join("steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        write(
            &steamapps.join("appmanifest_555555.acf"),
            &synth_manifest("555555"),
        );

        let entries = walk_and_parse(dir.path(), &[], 512, 1_048_576).unwrap();
        assert!(
            entries.is_empty(),
            "a steamapps dir past the depth cap must not be scanned"
        );
    }

    #[test]
    fn duplicate_dir_from_relative_root_and_walk_is_not_double_counted() {
        let dir = tempfile::tempdir().unwrap();
        let steamapps = dir.path().join("steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        write(
            &steamapps.join("appmanifest_666666.acf"),
            &synth_manifest("666666"),
        );

        // "steamapps" is both an explicit relative_root AND directly
        // discoverable by the depth walk (depth 1) — must be scanned once.
        let entries =
            walk_and_parse(dir.path(), &["steamapps".to_string()], 512, 1_048_576).unwrap();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn absent_steamapps_is_an_empty_success() {
        let dir = tempfile::tempdir().unwrap();
        let entries =
            walk_and_parse(dir.path(), &["steamapps".to_string()], 512, 1_048_576).unwrap();
        assert!(entries.is_empty());
    }

    /// Mode bits do not bite root, so there is nothing to provoke.
    fn running_as_root() -> bool {
        use std::os::unix::fs::MetadataExt;
        fs::metadata("/proc/self")
            .map(|m| m.uid() == 0)
            .unwrap_or(false)
    }

    #[test]
    fn unreadable_steamapps_fails_the_scan() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return crate::test_skip::self_skip("root ignores file modes");
        }
        let dir = tempfile::tempdir().unwrap();
        let steamapps = dir.path().join("steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        write(
            &steamapps.join("appmanifest_777777.acf"),
            &synth_manifest("777777"),
        );
        fs::set_permissions(&steamapps, fs::Permissions::from_mode(0o000)).unwrap();

        let err = walk_and_parse(dir.path(), &["steamapps".to_string()], 512, 1_048_576)
            .expect_err("an unreadable steamapps must not look like an empty library");
        fs::set_permissions(&steamapps, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            err.message.contains("steamapps"),
            "error names the directory: {err}"
        );
        assert!(
            err.message.contains("PermissionDenied"),
            "error names the kind: {err}"
        );
    }

    #[test]
    fn unreadable_ancestor_met_during_discovery_fails_the_scan() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return crate::test_skip::self_skip("root ignores file modes");
        }
        let dir = tempfile::tempdir().unwrap();
        let hidden = dir.path().join("hidden");
        let visible = dir.path().join("visible");
        for d in [&hidden, &visible] {
            let steamapps = d.join("steamapps");
            fs::create_dir_all(&steamapps).unwrap();
            let appid = if d == &hidden { "111111" } else { "222222" };
            write(
                &steamapps.join(format!("appmanifest_{appid}.acf")),
                &synth_manifest(appid),
            );
        }
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();

        // No requested roots: both libraries are found only by discovery.
        let result = walk_and_parse(dir.path(), &[], 512, 1_048_576);
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o755)).unwrap();
        let err = result.expect_err("a hidden library must fail the scan, not shrink the report");
        assert!(
            err.message.contains("hidden"),
            "error names the directory: {err}"
        );
        assert!(err.message.contains("PermissionDenied"), "{err}");
    }

    fn far_deadline() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[test]
    fn expired_deadline_in_manifest_collection_fails() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("appmanifest_444444.acf"),
            &synth_manifest("444444"),
        );
        let err = collect_dir(dir.path(), 512, Instant::now()).unwrap_err();
        assert!(err.message.contains("timed out"), "{err}");
    }

    #[test]
    fn expired_deadline_fails_the_scan_instead_of_shortening_it() {
        let dir = tempfile::tempdir().unwrap();
        let steamapps = dir.path().join("lib/steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        write(
            &steamapps.join("appmanifest_333333.acf"),
            &synth_manifest("333333"),
        );

        // Discovery meets the expired deadline. (The between-directories check in
        // `walk_until` needs the deadline to pass mid-walk, which is not testable
        // without sleeping.)
        let err = walk_until(dir.path(), &[], 512, 1_048_576, Instant::now()).unwrap_err();
        assert!(err.message.contains("timed out"), "{err}");

        // A deadline in the future is an ordinary success.
        let ok = walk_until(
            dir.path(),
            &[],
            512,
            1_048_576,
            Instant::now() + Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(ok.len(), 1);
    }

    #[test]
    fn unreadable_directory_past_the_depth_cap_is_not_a_failure() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return crate::test_skip::self_skip("root ignores file modes");
        }
        let dir = tempfile::tempdir().unwrap();
        let mut deep = dir.path().to_path_buf();
        for i in 0..=SCAN_STEAMAPPS_MAX_DEPTH {
            deep = deep.join(format!("d{i}"));
        }
        fs::create_dir_all(&deep).unwrap();
        fs::set_permissions(&deep, fs::Permissions::from_mode(0o000)).unwrap();

        let result = walk_and_parse(dir.path(), &[], 512, 1_048_576);
        fs::set_permissions(&deep, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn unreadable_manifest_fails_the_scan() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return crate::test_skip::self_skip("root ignores file modes");
        }
        let dir = tempfile::tempdir().unwrap();
        let steamapps = dir.path().join("steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        let manifest = steamapps.join("appmanifest_888888.acf");
        write(&manifest, &synth_manifest("888888"));
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o000)).unwrap();

        let err = walk_and_parse(dir.path(), &[], 512, 1_048_576).unwrap_err();
        assert!(err.message.contains("appmanifest_888888.acf"), "{err}");
    }

    #[test]
    fn unreadable_ancestor_of_a_requested_root_fails_the_scan() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return crate::test_skip::self_skip("root ignores file modes");
        }
        let dir = tempfile::tempdir().unwrap();
        let share = dir.path().join(".local/share");
        fs::create_dir_all(share.join("Steam/steamapps")).unwrap();
        let readable = dir.path().join("games/steamapps");
        fs::create_dir_all(&readable).unwrap();
        write(
            &readable.join("appmanifest_999999.acf"),
            &synth_manifest("999999"),
        );
        fs::set_permissions(&share, fs::Permissions::from_mode(0o000)).unwrap();

        let result = walk_and_parse(
            dir.path(),
            &[
                ".local/share/Steam/steamapps".to_string(),
                "games/steamapps".to_string(),
            ],
            512,
            1_048_576,
        );
        fs::set_permissions(&share, fs::Permissions::from_mode(0o755)).unwrap();
        let err =
            result.expect_err("a library hidden by an unreadable ancestor must fail the scan");
        assert!(err.message.contains("PermissionDenied"), "{err}");
    }

    // ── Failure classes (#534) ──────────────────────────────────────────────

    fn class_fixture() -> serde_json::Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../testdata/library/scan-failure-classes.json");
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    /// The agent's class set is the control plane's, minus the one only it can say.
    #[test]
    fn the_agent_class_set_is_the_shared_fixtures() {
        let fixture = class_fixture();
        let mut want: Vec<&str> = fixture["classes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap())
            .filter(|c| *c != "unclassified; see the scan row")
            .collect();
        let mut have: Vec<&str> = [
            CLASS_NO_HOME_ROOT,
            CLASS_ROOT_OUTSIDE,
            CLASS_ROOT_NOT_DIR,
            CLASS_TIMED_OUT,
            CLASS_UNREADABLE_OTHER,
            CLASS_MANIFEST_OVER_CAP,
            CLASS_MANIFEST_NOT_UTF8,
            CLASS_MANIFEST_UNPARSABLE,
        ]
        .into_iter()
        .chain(UNREADABLE_CLASSES.iter().map(|(_, class)| *class))
        .collect();
        want.sort_unstable();
        have.sort_unstable();
        assert_eq!(have, want);
    }

    /// Every message shape the agent really produces, with the class it gives it, is a
    /// `cases` entry the control plane maps to the same class.
    #[test]
    fn real_failures_match_the_shared_fixture() {
        const HOMES: &str = "/mnt/homes/u1";
        let fixture = class_fixture();
        let cases: Vec<(String, String)> = fixture["cases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["message"].as_str().unwrap().to_string(),
                    c["class"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let mut seen: Vec<ScanError> = Vec::new();

        let task = |root_path: &str| ScanTask {
            scan_id: "s".into(),
            root_path: root_path.into(),
            relative_roots: vec![],
            max_entries: 512,
            max_manifest_bytes: 1_048_576,
            home_container_path: None,
            scan_mounts: Vec::new(),
        };
        seen.push(scan_root_path(&task(root), None).unwrap_err());
        seen.push(scan_root_path(&task("/elsewhere"), Some(dir.path().to_path_buf())).unwrap_err());
        fs::write(dir.path().join("file"), "").unwrap();
        seen.push(
            scan_root_path(
                &task(dir.path().join("file").to_str().unwrap()),
                Some(dir.path().to_path_buf()),
            )
            .unwrap_err(),
        );
        seen.push(walk_until(dir.path(), &[], 512, 1, Instant::now()).unwrap_err());

        for (name, bytes, cap) in [
            ("over", &[b'x'; 20][..], 10),
            ("utf8", &[0xff, 0xfe][..], 1_048_576),
            ("parse", b"\"AppState\" {", 1_048_576),
        ] {
            let steamapps = dir.path().join(name).join("steamapps");
            write(&steamapps.join("appmanifest_730.acf"), "");
            fs::write(steamapps.join("appmanifest_730.acf"), bytes).unwrap();
            seen.push(
                walk_and_parse(&dir.path().join(name), &["steamapps".into()], 512, cap)
                    .unwrap_err(),
            );
        }
        for (kind, class) in UNREADABLE_CLASSES {
            seen.push(read_failure(
                &Path::new(HOMES).join("steamapps"),
                &std::io::Error::from(kind),
            ));
            assert!(class.contains(&format!("{kind:?}")), "{class}");
        }
        seen.push(read_failure(
            &Path::new(HOMES).join("steamapps/appmanifest_730.acf"),
            &std::io::Error::from(std::io::ErrorKind::Unsupported),
        ));

        for err in seen {
            let message = err.message.replace(root, HOMES);
            // The tempdir manifests sit one directory deeper than the fixture's.
            let message = ["over", "utf8", "parse"].iter().fold(message, |m, name| {
                m.replace(&format!("{HOMES}/{name}/"), &format!("{HOMES}/"))
            });
            assert!(
                cases.contains(&(message.clone(), err.class.to_string())),
                "no fixture case for ({message:?}, {:?})",
                err.class
            );
        }
    }

    /// A game directory, a SteamID64 and an appmanifest name the scanner accepts but a
    /// regex would not are all in the path of a failure; none can reach the class.
    #[test]
    fn a_class_carries_nothing_from_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let steamapps = dir
            .path()
            .join("games/BaldursGate3_76561198012345678/steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        fs::write(steamapps.join("appmanifest_730 backup.acf"), [0xff]).unwrap();
        let err = walk_and_parse(dir.path(), &[], 512, 1_048_576).unwrap_err();
        assert!(err.message.contains("BaldursGate3"), "{err}");
        assert_eq!(err.class, CLASS_MANIFEST_NOT_UTF8);
    }

    // ── Amendment 115: libraryfolders.vdf, mapping, confinement, MountReader ──

    type MountReadFn =
        Box<dyn Fn(&MountReadRequest) -> Result<MountReadOutcome, MountReadError> + Send + Sync>;

    struct RecordingMountReader {
        calls: std::sync::Mutex<Vec<MountReadRequest>>,
        response: MountReadFn,
    }

    impl RecordingMountReader {
        fn returning_ok(entries: Vec<ManifestEntry>) -> Self {
            Self::with_fn(move |_| {
                Ok(MountReadOutcome {
                    entries: entries.clone(),
                    unreadable_folders: 0,
                    ..Default::default()
                })
            })
        }

        fn with_fn<F>(f: F) -> Self
        where
            F: Fn(&MountReadRequest) -> Result<MountReadOutcome, MountReadError>
                + Send
                + Sync
                + 'static,
        {
            RecordingMountReader {
                calls: std::sync::Mutex::new(Vec::new()),
                response: Box::new(f),
            }
        }

        fn calls(&self) -> Vec<MountReadRequest> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl MountReader for RecordingMountReader {
        fn read_mount(&self, req: &MountReadRequest) -> Result<MountReadOutcome, MountReadError> {
            self.calls.lock().unwrap().push(req.clone());
            (self.response)(req)
        }
    }

    fn vdf_with_paths(paths: &[&str]) -> String {
        let mut s = String::from("\"libraryfolders\"\n{\n");
        for (i, p) in paths.iter().enumerate() {
            s.push_str(&format!("\t\"{i}\"\n\t{{\n\t\t\"path\"\t\t\"{p}\"\n\t}}\n"));
        }
        s.push_str("}\n");
        s
    }

    fn make_task(
        root_path: &Path,
        home_container_path: Option<&str>,
        scan_mounts: Vec<ScanMount>,
    ) -> ScanTask {
        ScanTask {
            scan_id: "scan-115".into(),
            root_path: root_path.to_string_lossy().into_owned(),
            relative_roots: vec![
                ".local/share/Steam/steamapps".into(),
                ".steam/steam/steamapps".into(),
            ],
            max_entries: 512,
            max_manifest_bytes: 1_048_576,
            home_container_path: home_container_path.map(str::to_string),
            scan_mounts,
        }
    }

    fn make_env(homes_root: &Path, allow_spec: &str) -> ScanHostEnv {
        let home_str = homes_root.to_str().unwrap();
        ScanHostEnv {
            configured_root: Some(homes_root.to_path_buf()),
            template_root: default_template_root(homes_root, None),
            mount_policy: MountPolicy::new(home_str, allow_spec),
            deadline: far_deadline(),
            root_owner_override: Some((1000, 1000)),
            fail_root_open: false,
        }
    }

    fn report_json(scan: &ScanTask, env: &ScanHostEnv, reader: &dyn MountReader) -> String {
        let outcome = scan_root_path_with(scan, env, reader).unwrap();
        let report = ScanReport::ok(scan.scan_id.clone(), outcome.entries, outcome.incomplete);
        serde_json::to_string(&report).unwrap()
    }

    // ── Positive & reversion ────────────────────────────────────────────────

    #[test]
    fn vdf_in_home_library_at_depth_6_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let steamapps = user_home.join(".local/share/Steam/steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        // Depth 6 inside home (a/b/c/d/e/lib/steamapps = depth 7, past depth cap 4).
        let deep = user_home.join("a/b/c/d/e/lib/steamapps");
        write(
            &deep.join("appmanifest_600001.acf"),
            &synth_manifest("600001"),
        );
        // Nested subfolder inside mapped folder must NOT be depth-searched.
        write(
            &deep.join("nested/steamapps/appmanifest_600002.acf"),
            &synth_manifest("600002"),
        );
        write(
            &steamapps.join("libraryfolders.vdf"),
            &vdf_with_paths(&[
                "/home/quasar/.local/share/Steam",
                "/home/quasar/a/b/c/d/e/lib",
            ]),
        );

        let env = make_env(&homes, "");
        let task = make_task(&user_home, Some("/home/quasar"), vec![]);
        let outcome = scan_root_path_with(&task, &env, &NoopMountReader).unwrap();
        let ids: Vec<&str> = outcome
            .entries
            .iter()
            .map(|e| e.external_id.as_str())
            .collect();
        assert_eq!(ids, vec!["600001"]);
        assert!(!outcome.incomplete);
        assert_eq!(outcome.counts, SkipCounts::default());
    }

    #[test]
    fn vdf_in_config_dir_is_read_when_steamapps_vdf_absent() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let deep = user_home.join("a/b/c/d/e/fromcfg/steamapps");
        write(
            &deep.join("appmanifest_600009.acf"),
            &synth_manifest("600009"),
        );
        // No .local/share/Steam/steamapps at all (overlay scenario): config/libraryfolders.vdf still read.
        write(
            &user_home.join(".local/share/Steam/config/libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/a/b/c/d/e/fromcfg"]),
        );

        let env = make_env(&homes, "");
        let task = make_task(&user_home, Some("/home/quasar"), vec![]);
        let outcome = scan_root_path_with(&task, &env, &NoopMountReader).unwrap();
        assert_eq!(outcome.entries.len(), 1);
        assert_eq!(outcome.entries[0].external_id, "600009");
        assert!(!outcome.incomplete);
    }

    // ── Byte-identical & standard layout ────────────────────────────────────

    #[test]
    fn golden_fixtures_report_byte_identical_with_and_without_home_container_path() {
        let names = [
            "appmanifest_1493710.acf",
            "appmanifest_1628350.acf",
            "appmanifest_2180100.acf",
            "appmanifest_2183900.acf",
            "appmanifest_228980.acf",
            "appmanifest_2536520.acf",
            "appmanifest_3179810.acf",
            "appmanifest_4183110.acf",
            "appmanifest_517710.acf",
        ];
        // Verify each golden fixture individually and all nine together.
        for name in names {
            let dir = tempfile::tempdir().unwrap();
            let homes = dir.path().join("homes");
            let user_home = homes.join("u1");
            write(
                &user_home.join(".local/share/Steam/steamapps").join(name),
                &fixture(name),
            );
            let env = make_env(&homes, "");
            let without = report_json(&make_task(&user_home, None, vec![]), &env, &NoopMountReader);
            let with = report_json(
                &make_task(&user_home, Some("/home/quasar"), vec![]),
                &env,
                &NoopMountReader,
            );
            assert_eq!(without, with, "fixture {name} differed");
            assert!(
                !with.contains("incomplete"),
                "must omit incomplete=false: {with}"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        for name in names {
            write(
                &user_home.join(".local/share/Steam/steamapps").join(name),
                &fixture(name),
            );
        }
        let env = make_env(&homes, "");
        let without = report_json(&make_task(&user_home, None, vec![]), &env, &NoopMountReader);
        let with = report_json(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        );
        assert_eq!(without, with);
        assert!(!with.contains("incomplete"));
    }

    #[test]
    fn absent_or_invalid_home_container_path_ignores_vdf_and_mounts() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let games = dir.path().join("games");
        fs::create_dir_all(&games).unwrap();

        let steamapps = user_home.join(".local/share/Steam/steamapps");
        write(
            &steamapps.join("appmanifest_517710.acf"),
            &fixture("appmanifest_517710.acf"),
        );
        write(
            &user_home.join("a/b/c/d/e/deep/steamapps/appmanifest_900001.acf"),
            &synth_manifest("900001"),
        );
        write(
            &steamapps.join("libraryfolders.vdf"),
            &vdf_with_paths(&[
                "/home/quasar/.local/share/Steam",
                "/home/quasar/a/b/c/d/e/deep",
                "/games",
            ]),
        );

        let env = make_env(&homes, games.to_str().unwrap());
        let reader = RecordingMountReader::returning_ok(vec![ManifestEntry {
            external_id: "900002".into(),
            ..Default::default()
        }]);

        // Reference clean tree without vdf/extra folder.
        let clean_dir = tempfile::tempdir().unwrap();
        let clean_homes = clean_dir.path().join("homes");
        let clean_home = clean_homes.join("u1");
        write(
            &clean_home.join(".local/share/Steam/steamapps/appmanifest_517710.acf"),
            &fixture("appmanifest_517710.acf"),
        );
        let baseline_json = report_json(
            &make_task(&clean_home, None, vec![]),
            &make_env(&clean_homes, ""),
            &NoopMountReader,
        );

        let over_cap = format!("/{}", "a".repeat(4097));
        let invalid_hcps: [Option<&str>; 8] = [
            None,
            Some(""),
            Some("/"),
            Some("home/quasar"),
            Some("/home/../quasar"),
            Some("/home/./quasar"),
            Some("/home/quasar\0x"),
            Some(over_cap.as_str()),
        ];
        for hcp in invalid_hcps {
            let task = make_task(
                &user_home,
                hcp,
                vec![ScanMount {
                    source: games.to_string_lossy().into_owned(),
                    destination: "/games".into(),
                }],
            );
            let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
            assert!(!outcome.incomplete, "hcp={hcp:?}");
            assert_eq!(outcome.counts, SkipCounts::default(), "hcp={hcp:?}");
            let got_json = serde_json::to_string(&ScanReport::ok(
                task.scan_id.clone(),
                outcome.entries,
                outcome.incomplete,
            ))
            .unwrap();
            assert_eq!(got_json, baseline_json, "hcp={hcp:?} changed report");
        }
        assert!(
            reader.calls().is_empty(),
            "mount reader must not be invoked when home_container_path is absent/invalid"
        );
    }

    #[test]
    fn standard_steam_symlink_layout_with_normal_vdf_is_complete_and_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let steam_root = user_home.join(".local/share/Steam");
        let steamapps = steam_root.join("steamapps");
        write(
            &steamapps.join("appmanifest_517710.acf"),
            &fixture("appmanifest_517710.acf"),
        );
        write(
            &steamapps.join("libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/.local/share/Steam"]),
        );
        write(
            &steam_root.join("config/libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/.local/share/Steam"]),
        );
        // Standard Linux Steam layout: ~/.steam/steam -> ~/.local/share/Steam.
        fs::create_dir_all(user_home.join(".steam")).unwrap();
        std::os::unix::fs::symlink(&steam_root, user_home.join(".steam/steam")).unwrap();

        let env = make_env(&homes, "");
        let baseline = report_json(&make_task(&user_home, None, vec![]), &env, &NoopMountReader);
        let task = make_task(&user_home, Some("/home/quasar"), vec![]);
        let outcome = scan_root_path_with(&task, &env, &NoopMountReader).unwrap();
        assert!(!outcome.incomplete);
        assert_eq!(outcome.counts, SkipCounts::default());
        let got = serde_json::to_string(&ScanReport::ok(
            task.scan_id.clone(),
            outcome.entries,
            outcome.incomplete,
        ))
        .unwrap();
        assert_eq!(got, baseline);
    }

    // ── Escape tests (one per vector, real manifest at target NOT reported) ─

    #[test]
    fn escape_vdf_path_parent_dir_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let sibling = homes.join("u2");
        write(
            &sibling.join("steamapps/appmanifest_700001.acf"),
            &synth_manifest("700001"),
        );
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/../u2", "/home/quasar/sub/../../u2"]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.bad_path, 2);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_vdf_path_cur_dir_dot() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        write(
            &user_home.join("a/b/c/d/e/dotlib/steamapps/appmanifest_700010.acf"),
            &synth_manifest("700010"),
        );
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/./a/b/c/d/e/dotlib"]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.bad_path, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_vdf_path_relative() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        write(
            &user_home.join("a/b/c/d/e/rellib/steamapps/appmanifest_700002.acf"),
            &synth_manifest("700002"),
        );
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["a/b/c/d/e/rellib"]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.bad_path, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_vdf_path_nul_byte() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        write(
            &user_home.join("a/b/c/d/e/lib/steamapps/appmanifest_700003.acf"),
            &synth_manifest("700003"),
        );
        let raw_vdf =
            "\"libraryfolders\" { \"0\" { \"path\" \"/home/quasar/a/b/c/d/e/lib\0/x\" } }";
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            raw_vdf,
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.bad_path, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_vdf_path_over_4096_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let long_path = format!("/home/quasar/{}", "a".repeat(4090));
        assert!(long_path.len() > 4096);
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&[&long_path]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.bad_path, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_vdf_path_windows_drive() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            "\"libraryfolders\" { \"0\" { \"path\" \"Z:\\\\games\" } }",
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.bad_path, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_vdf_absolute_path_outside_home_unmapped() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let outside = dir.path().join("outside-unmapped");
        write(
            &outside.join("steamapps/appmanifest_700004.acf"),
            &synth_manifest("700004"),
        );
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&[outside.to_str().unwrap()]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.unmapped, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_vdf_sibling_user_home_under_homes_root() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let sibling_home = homes.join("u2");
        write(
            &sibling_home.join("steamapps/appmanifest_700005.acf"),
            &synth_manifest("700005"),
        );
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&[sibling_home.to_str().unwrap()]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.unmapped, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_lookalike_mount_and_home_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let games = dir.path().join("games");
        let games_x = dir.path().join("gamesX");
        write(
            &games.join("lib/steamapps/appmanifest_700006.acf"),
            &synth_manifest("700006"),
        );
        write(
            &games_x.join("lib/steamapps/appmanifest_700007.acf"),
            &synth_manifest("700007"),
        );
        write(
            &user_home.join("lib/steamapps/appmanifest_700008.acf"),
            &synth_manifest("700008"),
        );
        // Use a depth-6 target so the depth walk does not find it if home prefix fails.
        let home_target = user_home.join("a/b/c/d/e/lookalike/steamapps");
        write(
            &home_target.join("appmanifest_700009.acf"),
            &synth_manifest("700009"),
        );
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/gamesX/lib", "/home/quasarX/a/b/c/d/e/lookalike"]),
        );

        let env = make_env(&homes, games.to_str().unwrap());
        let reader = RecordingMountReader::returning_ok(vec![ManifestEntry {
            external_id: "700006".into(),
            ..Default::default()
        }]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![ScanMount {
                source: games.to_string_lossy().into_owned(),
                destination: "/games".into(),
            }],
        );
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        // Only the depth-2 in-home manifest (700008) from the normal walk may appear;
        // neither /gamesX/lib nor /home/quasarX/... may map.
        let ids: Vec<&str> = outcome
            .entries
            .iter()
            .map(|e| e.external_id.as_str())
            .collect();
        assert_eq!(ids, vec!["700008"]);
        assert!(reader.calls().is_empty());
        assert_eq!(outcome.counts.unmapped, 2);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_symlinked_library_folder() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let outside = dir.path().join("outside-lib");
        write(
            &outside.join("steamapps/appmanifest_700011.acf"),
            &synth_manifest("700011"),
        );
        let deep_parent = user_home.join("a/b/c/d/e");
        fs::create_dir_all(&deep_parent).unwrap();
        std::os::unix::fs::symlink(&outside, deep_parent.join("linked_lib")).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/a/b/c/d/e/linked_lib"]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.bad_path, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_symlinked_middle_component() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let outside = dir.path().join("outside-mid");
        write(
            &outside.join("d/e/lib/steamapps/appmanifest_700012.acf"),
            &synth_manifest("700012"),
        );
        fs::create_dir_all(user_home.join("a/b")).unwrap();
        std::os::unix::fs::symlink(&outside, user_home.join("a/b/c")).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/a/b/c/d/e/lib"]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.bad_path, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_symlinked_steamapps_in_vdf_folder() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let outside_steamapps = dir.path().join("outside-steamapps");
        write(
            &outside_steamapps.join("appmanifest_700013.acf"),
            &synth_manifest("700013"),
        );
        let lib = user_home.join("a/b/c/d/e/lib");
        fs::create_dir_all(&lib).unwrap();
        std::os::unix::fs::symlink(&outside_steamapps, lib.join("steamapps")).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/a/b/c/d/e/lib"]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.bad_path, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn escape_symlinked_libraryfolders_vdf() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let steamapps = user_home.join(".local/share/Steam/steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        write(
            &user_home.join("a/b/c/d/e/lib/steamapps/appmanifest_700014.acf"),
            &synth_manifest("700014"),
        );
        let outside_vdf = dir.path().join("outside.vdf");
        write(
            &outside_vdf,
            &vdf_with_paths(&["/home/quasar/a/b/c/d/e/lib"]),
        );
        std::os::unix::fs::symlink(&outside_vdf, steamapps.join("libraryfolders.vdf")).unwrap();

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert!(!outcome.incomplete);
        assert_eq!(outcome.counts, SkipCounts::default());
    }

    #[test]
    fn escape_symlinked_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let steam = user_home.join(".local/share/Steam");
        fs::create_dir_all(steam.join("steamapps")).unwrap();
        write(
            &user_home.join("a/b/c/d/e/lib/steamapps/appmanifest_700015.acf"),
            &synth_manifest("700015"),
        );
        let outside_cfg = dir.path().join("outside-cfg");
        write(
            &outside_cfg.join("libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/a/b/c/d/e/lib"]),
        );
        std::os::unix::fs::symlink(&outside_cfg, steam.join("config")).unwrap();

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert!(!outcome.incomplete);
        assert_eq!(outcome.counts, SkipCounts::default());
    }

    // ── Mapping tests ───────────────────────────────────────────────────────

    #[test]
    fn mapping_duplicate_destinations_are_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let m1 = dir.path().join("m1");
        let m2 = dir.path().join("m2");
        fs::create_dir_all(&m1).unwrap();
        fs::create_dir_all(&m2).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/games"]),
        );

        let allow = format!("{},{}", m1.display(), m2.display());
        let env = make_env(&homes, &allow);
        let reader = RecordingMountReader::returning_ok(vec![ManifestEntry {
            external_id: "800001".into(),
            ..Default::default()
        }]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![
                ScanMount {
                    source: m1.to_string_lossy().into_owned(),
                    destination: "/games".into(),
                },
                ScanMount {
                    source: m2.to_string_lossy().into_owned(),
                    destination: "/games/".into(),
                },
            ],
        );
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        assert!(outcome.entries.is_empty());
        assert!(reader.calls().is_empty());
        assert_eq!(outcome.counts.ambiguous, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn mapping_mount_at_home_container_path_is_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let other = dir.path().join("other");
        fs::create_dir_all(&other).unwrap();
        fs::create_dir_all(user_home.join(".local/share/Steam/steamapps")).unwrap();

        let env = make_env(&homes, other.to_str().unwrap());
        let reader = RecordingMountReader::returning_ok(vec![ManifestEntry {
            external_id: "800002".into(),
            ..Default::default()
        }]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![ScanMount {
                source: other.to_string_lossy().into_owned(),
                destination: "/home/quasar".into(),
            }],
        );
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        assert!(reader.calls().is_empty());
        assert_eq!(outcome.counts.ambiguous, 1);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn mapping_nested_mounts_longest_prefix_wins_and_overlay_without_vdf() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let outer = dir.path().join("outer");
        let inner = dir.path().join("inner");
        let overlay = dir.path().join("overlay");
        fs::create_dir_all(&outer).unwrap();
        fs::create_dir_all(&inner).unwrap();
        fs::create_dir_all(&overlay).unwrap();
        write(
            &user_home.join(".local/share/Steam/config/libraryfolders.vdf"),
            &vdf_with_paths(&["/games/fast/lib", "/games/slow"]),
        );

        let allow = format!(
            "{},{},{}",
            outer.display(),
            inner.display(),
            overlay.display()
        );
        let env = make_env(&homes, &allow);
        let reader = RecordingMountReader::with_fn(|req| {
            let appid = format!("{}", 810000 + req.mount_index);
            Ok(MountReadOutcome {
                entries: vec![ManifestEntry {
                    external_id: appid,
                    ..Default::default()
                }],
                unreadable_folders: 0,
                ..Default::default()
            })
        });
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![
                ScanMount {
                    source: outer.to_string_lossy().into_owned(),
                    destination: "/games".into(),
                },
                ScanMount {
                    source: inner.to_string_lossy().into_owned(),
                    destination: "/games/fast".into(),
                },
                ScanMount {
                    source: overlay.to_string_lossy().into_owned(),
                    destination: "/home/quasar/.local/share/Steam/steamapps".into(),
                },
            ],
        );
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        assert!(!outcome.incomplete);
        let calls = reader.calls();
        assert_eq!(calls.len(), 3);
        // Calls are ordered in scan_mounts order (0, 1, 2).
        // /games/slow/steamapps -> mount 0 with rel = "slow/steamapps"
        assert_eq!(calls[0].mount_index, 0);
        assert_eq!(calls[0].source, outer);
        assert_eq!(calls[0].relative_paths, vec!["slow/steamapps"]);
        // /games/fast/lib/steamapps -> mount 1 (longest prefix) with rel = "lib/steamapps"
        assert_eq!(calls[1].mount_index, 1);
        assert_eq!(calls[1].source, inner);
        assert_eq!(calls[1].relative_paths, vec!["lib/steamapps"]);
        // Overlay (implicit relative root) -> mount 2 with rel = ""
        assert_eq!(calls[2].mount_index, 2);
        assert_eq!(calls[2].source, overlay);
        assert_eq!(calls[2].relative_paths, vec![""]);
        assert_eq!(outcome.entries.len(), 3);
    }

    #[test]
    fn mapping_foreign_prefix_vdf_counted_and_nothing_read() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        // Even if a matching relative tree exists inside u1, a foreign prefix must never
        // be guessed into u1's home.
        write(
            &user_home.join("a/b/c/d/e/extra/steamapps/appmanifest_820001.acf"),
            &synth_manifest("820001"),
        );
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&[
                "/home/otherapp/.local/share/Steam",
                "/home/otherapp/.steam/steam",
                "/home/otherapp/a/b/c/d/e/extra",
            ]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.foreign_prefix, 2);
        assert_eq!(outcome.counts.unmapped, 1);
        assert!(!outcome.incomplete);
    }

    // ── Policy tests ────────────────────────────────────────────────────────

    #[test]
    fn policy_refuses_source_under_equal_to_or_parent_of_homes_root() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let sibling_home = homes.join("u2");
        write(
            &sibling_home.join("steamapps/appmanifest_830001.acf"),
            &synth_manifest("830001"),
        );
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/m-under", "/m-equal", "/m-parent"]),
        );

        // Even if the operator allowlists dir.path(), homes root (under, equal, parent)
        // must all be refused.
        let env = make_env(&homes, dir.path().to_str().unwrap());
        let reader = RecordingMountReader::returning_ok(vec![ManifestEntry {
            external_id: "830001".into(),
            ..Default::default()
        }]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![
                ScanMount {
                    source: sibling_home.to_string_lossy().into_owned(),
                    destination: "/m-under".into(),
                },
                ScanMount {
                    source: homes.to_string_lossy().into_owned(),
                    destination: "/m-equal".into(),
                },
                ScanMount {
                    source: dir.path().to_string_lossy().into_owned(),
                    destination: "/m-parent".into(),
                },
            ],
        );
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        assert!(outcome.entries.is_empty());
        assert!(reader.calls().is_empty());
        assert_eq!(outcome.counts.refused_by_policy, 3);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn policy_refuses_source_under_equal_to_or_parent_of_template_root() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let templates = dir.path().join("templates");
        let tpl_sub = templates.join("steam");
        let user_home = homes.join("u1");
        fs::create_dir_all(&tpl_sub).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/t-under", "/t-equal", "/t-parent"]),
        );

        let env = make_env(
            &homes,
            &format!("{},{}", templates.display(), dir.path().display()),
        );
        let reader = RecordingMountReader::returning_ok(vec![]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![
                ScanMount {
                    source: tpl_sub.to_string_lossy().into_owned(),
                    destination: "/t-under".into(),
                },
                ScanMount {
                    source: templates.to_string_lossy().into_owned(),
                    destination: "/t-equal".into(),
                },
                ScanMount {
                    source: dir.path().to_string_lossy().into_owned(),
                    destination: "/t-parent".into(),
                },
            ],
        );
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        assert!(reader.calls().is_empty());
        assert_eq!(outcome.counts.refused_by_policy, 3);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn policy_refuses_source_outside_allow_list_and_in_denied_roots() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let unlisted = dir.path().join("unlisted");
        fs::create_dir_all(&unlisted).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/unlisted", "/etc-mount", "/docker-mount"]),
        );

        // Test 1: unlisted path with empty QUASAR_APP_MOUNT_ALLOW.
        let env_empty = make_env(&homes, "");
        let reader = RecordingMountReader::returning_ok(vec![]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![
                ScanMount {
                    source: unlisted.to_string_lossy().into_owned(),
                    destination: "/unlisted".into(),
                },
                ScanMount {
                    source: "/etc".into(),
                    destination: "/etc-mount".into(),
                },
                ScanMount {
                    source: "/var/lib/docker".into(),
                    destination: "/docker-mount".into(),
                },
            ],
        );
        let outcome = scan_root_path_with(&task, &env_empty, &reader).unwrap();
        assert!(reader.calls().is_empty());
        assert_eq!(outcome.counts.refused_by_policy, 3);
        assert!(!outcome.incomplete);

        // Test 2: DENIED_ROOTS still refused even when QUASAR_APP_MOUNT_ALLOW="/".
        let env_root = make_env(&homes, "/");
        let task_denied = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![
                ScanMount {
                    source: "/etc".into(),
                    destination: "/etc-mount".into(),
                },
                ScanMount {
                    source: "/var/lib/docker".into(),
                    destination: "/docker-mount".into(),
                },
            ],
        );
        let outcome_denied = scan_root_path_with(&task_denied, &env_root, &reader).unwrap();
        assert!(reader.calls().is_empty());
        assert_eq!(outcome_denied.counts.refused_by_policy, 2);
        assert!(!outcome_denied.incomplete);
    }

    #[test]
    fn policy_rw_allow_entry_still_produces_read_only_request() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let shared = dir.path().join("shared");
        fs::create_dir_all(&shared).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/games/lib"]),
        );

        // Allow entry permits :rw, but scan mount request must be strictly :ro.
        let env = make_env(&homes, &format!("{}:rw", shared.display()));
        let reader = RecordingMountReader::returning_ok(vec![ManifestEntry {
            external_id: "840001".into(),
            name: "Mount Game".into(),
            ..Default::default()
        }]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![ScanMount {
                source: shared.to_string_lossy().into_owned(),
                destination: "/games".into(),
            }],
        );
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        assert!(!outcome.incomplete);
        assert_eq!(outcome.entries.len(), 1);
        assert_eq!(outcome.entries[0].external_id, "840001");
        let calls = reader.calls();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].bind_spec.ends_with(":ro"),
            "bind_spec must force :ro even on :rw allow entry: {}",
            calls[0].bind_spec
        );
        assert!(!calls[0].bind_spec.contains(":rw"));
        assert_eq!(calls[0].relative_paths, vec!["lib/steamapps"]);
        assert_eq!(calls[0].uid_gid, (1000, 1000));
        assert_eq!(calls[0].max_manifest_bytes, 1_048_576);
    }

    #[test]
    fn policy_refuses_symlink_to_parent_of_homes_root_and_dangling_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let allowed = dir.path().join("allowed");
        fs::create_dir_all(&allowed).unwrap();
        // Symlink inside an allowlisted directory pointing at dir.path() (parent of homes).
        let link_to_parent = allowed.join("to_parent");
        std::os::unix::fs::symlink(dir.path(), &link_to_parent).unwrap();
        // Dangling symlink whose target fails to resolve must also be refused.
        let dangling = allowed.join("dangling");
        std::os::unix::fs::symlink(dir.path().join("does-not-exist"), &dangling).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/via-parent-link", "/via-dangling"]),
        );

        let env = make_env(
            &homes,
            &format!("{},{}", allowed.display(), dir.path().display()),
        );
        let reader = RecordingMountReader::returning_ok(vec![]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![
                ScanMount {
                    source: link_to_parent.to_string_lossy().into_owned(),
                    destination: "/via-parent-link".into(),
                },
                ScanMount {
                    source: dangling.to_string_lossy().into_owned(),
                    destination: "/via-dangling".into(),
                },
            ],
        );
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        assert!(reader.calls().is_empty());
        assert_eq!(outcome.counts.refused_by_policy, 2);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn mount_reader_receives_real_root_path_owner_uid_gid() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let games = dir.path().join("games");
        fs::create_dir_all(&games).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/games"]),
        );
        let expected_owner = if running_as_root() {
            std::os::unix::fs::chown(&user_home, Some(1234), Some(5678)).unwrap();
            (1234u32, 5678u32)
        } else {
            let md = fs::symlink_metadata(&user_home).unwrap();
            (md.uid(), md.gid())
        };
        assert_ne!(expected_owner.0, 0);

        let mut env = make_env(&homes, games.to_str().unwrap());
        env.root_owner_override = None;
        let reader = RecordingMountReader::returning_ok(vec![]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![ScanMount {
                source: games.to_string_lossy().into_owned(),
                destination: "/games".into(),
            }],
        );
        scan_root_path_with(&task, &env, &reader).unwrap();
        let calls = reader.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].uid_gid, expected_owner);
    }

    #[test]
    fn root_owned_home_never_reads_mounts() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let games = dir.path().join("games");
        fs::create_dir_all(&games).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/appmanifest_517710.acf"),
            &synth_manifest("517710"),
        );
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/games"]),
        );

        let mut env = make_env(&homes, games.to_str().unwrap());
        // Inside the root devtools container, tempdir is genuinely uid 0; on a non-root
        // host use the test-only override to exercise the exact same uid == 0 guard.
        env.root_owner_override = if running_as_root() {
            None
        } else {
            Some((0, 0))
        };
        let reader = RecordingMountReader::returning_ok(vec![ManifestEntry {
            external_id: "860001".into(),
            ..Default::default()
        }]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![ScanMount {
                source: games.to_string_lossy().into_owned(),
                destination: "/games".into(),
            }],
        );
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        assert!(
            reader.calls().is_empty(),
            "uid=0 home must never read mounts"
        );
        assert_eq!(outcome.counts.root_owned_home, 1);
        assert_eq!(outcome.counts.refused_by_policy, 0);
        assert!(!outcome.incomplete);
        assert_eq!(outcome.entries.len(), 1);
        assert_eq!(outcome.entries[0].external_id, "517710");
    }

    #[test]
    fn mount_bind_cap_keeps_first_8_in_scan_mounts_order_not_vdf_order() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let base = dir.path().join("mounts");
        let mut mounts = Vec::new();
        for idx in 0..12usize {
            let src = base.join(format!("m{idx:02}"));
            fs::create_dir_all(&src).unwrap();
            mounts.push(ScanMount {
                source: src.to_string_lossy().into_owned(),
                destination: format!("/m{idx:02}"),
            });
        }
        // Mount 0 has no mapped folder (must not consume a slot); mounts 1..=11 are listed
        // in reverse order in the vdf so scan_mounts order differs from vdf order.
        let vdf_list: Vec<String> = (1..12).rev().map(|i| format!("/m{i:02}")).collect();
        let vdf_refs: Vec<&str> = vdf_list.iter().map(String::as_str).collect();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&vdf_refs),
        );

        let env = make_env(&homes, base.to_str().unwrap());
        let reader = RecordingMountReader::returning_ok(vec![]);
        let task = make_task(&user_home, Some("/home/quasar"), mounts);
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        let indices: Vec<usize> = reader.calls().iter().map(|c| c.mount_index).collect();
        assert_eq!(indices, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(outcome.counts.refused_by_policy, 3);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn noop_mount_reader_counts_absent_without_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let games = dir.path().join("games");
        fs::create_dir_all(&games).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/games/a", "/games/b"]),
        );

        let env = make_env(&homes, games.to_str().unwrap());
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![ScanMount {
                source: games.to_string_lossy().into_owned(),
                destination: "/games".into(),
            }],
        );
        let outcome = scan_root_path_with(&task, &env, &NoopMountReader).unwrap();
        assert!(outcome.entries.is_empty());
        assert_eq!(outcome.counts.mount_reader_absent, 2);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn helper_failure_and_unreadable_mount_set_incomplete_without_failing_scan() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let games = dir.path().join("games");
        fs::create_dir_all(&games).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/appmanifest_517710.acf"),
            &fixture("appmanifest_517710.acf"),
        );
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/games"]),
        );

        let env = make_env(&homes, games.to_str().unwrap());
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![ScanMount {
                source: games.to_string_lossy().into_owned(),
                destination: "/games".into(),
            }],
        );

        let failing_reader =
            RecordingMountReader::with_fn(|_| Err(MountReadError::HelperFailed("exit 1")));
        let outcome = scan_root_path_with(&task, &env, &failing_reader).unwrap();
        assert!(outcome.incomplete);
        assert_eq!(outcome.counts.helper_failed, 1);
        assert_eq!(outcome.entries.len(), 1);
        assert_eq!(outcome.entries[0].external_id, "517710");

        let partial_reader = RecordingMountReader::with_fn(|_| {
            Ok(MountReadOutcome {
                entries: vec![ManifestEntry {
                    external_id: "850001".into(),
                    ..Default::default()
                }],
                unreadable_folders: 1,
                ..Default::default()
            })
        });
        let outcome2 = scan_root_path_with(&task, &env, &partial_reader).unwrap();
        assert!(outcome2.incomplete);
        assert_eq!(outcome2.counts.mount_unreadable, 1);
        assert_eq!(outcome2.entries.len(), 2);
    }

    /// The #1822 reporter's shape under `root`: a scan mount overlaid onto the home's
    /// `.local/share/Steam/steamapps` (appid 100), and a second library disk listed in the
    /// home's `config/libraryfolders.vdf` (appid 200). Returns the scan outcome as
    /// `(ok, incomplete, appids)`. `root` must be the same path to the engine when
    /// `reader` runs a real helper.
    pub(crate) fn reporter_shape_scan(
        root: &Path,
        reader: &dyn MountReader,
    ) -> (bool, bool, Vec<String>, usize) {
        let homes = root.join("homes");
        let user_home = homes.join("u1");
        let overlay = root.join("overlay-steamapps");
        let disk2 = root.join("disk2");
        fs::create_dir_all(user_home.join(".local/share/Steam/steamapps")).unwrap();
        write(
            &user_home.join(".local/share/Steam/config/libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/.local/share/Steam", "/mnt/disk2/SteamLibrary"]),
        );
        write(&overlay.join("appmanifest_100.acf"), &synth_manifest("100"));
        write(
            &disk2.join("SteamLibrary/steamapps/appmanifest_200.acf"),
            &synth_manifest("200"),
        );
        let env = make_env(
            &homes,
            &format!("{},{}", overlay.display(), disk2.display()),
        );
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![
                ScanMount {
                    source: overlay.to_string_lossy().into_owned(),
                    destination: "/home/quasar/.local/share/Steam/steamapps".into(),
                },
                ScanMount {
                    source: disk2.to_string_lossy().into_owned(),
                    destination: "/mnt/disk2".into(),
                },
            ],
        );
        match scan_root_path_with(&task, &env, reader) {
            Ok(outcome) => (
                true,
                outcome.incomplete,
                outcome.entries.into_iter().map(|e| e.external_id).collect(),
                outcome.counts.mount_source_missing,
            ),
            Err(_) => (false, false, Vec::new(), 0),
        }
    }

    #[test]
    fn reporter_shape_sends_both_mounts_to_one_read() {
        let dir = tempfile::tempdir().unwrap();
        let reader = RecordingMountReader::returning_ok(vec![]);
        let (ok, incomplete, _, _) = reporter_shape_scan(dir.path(), &reader);
        assert!(ok && !incomplete);
        let calls = reader.calls();
        assert_eq!(
            calls
                .iter()
                .map(|c| (c.mount_index, c.relative_paths.clone()))
                .collect::<Vec<_>>(),
            vec![
                (0, vec![String::new()]),
                (1, vec!["SteamLibrary/steamapps".into()])
            ]
        );
    }

    /// End to end on a real engine through the real helper. Run in the dev container
    /// with the engine socket, an agent image built from this tree, and a directory
    /// mounted at the same path in the container and on the engine host.
    #[test]
    #[ignore = "needs QUASAR_TEST_RUNTIME_SOCKET, QUASAR_TEST_LIBRARY_SCAN_IMAGE and a host-backed QUASAR_TEST_LIBRARY_SCAN_DIR"]
    fn real_helper_finds_the_overlay_and_the_second_library_disk() {
        let socket = std::env::var("QUASAR_TEST_RUNTIME_SOCKET").unwrap();
        let image = std::env::var("QUASAR_TEST_LIBRARY_SCAN_IMAGE").unwrap();
        let shared = std::env::var("QUASAR_TEST_LIBRARY_SCAN_DIR").unwrap();
        let root = tempfile::tempdir_in(shared).unwrap();
        // The helper runs as 1000:1000 (`make_env`); it must be able to read the tree.
        std::process::Command::new("chmod")
            .args(["-R", "a+rX"])
            .arg(root.path())
            .status()
            .unwrap();
        let mut config = crate::runtime::RuntimeConfig::unix(socket);
        config.image_state_path = Some(root.path().join("operations"));
        config.diagnostic_owner = Some("library-scan-e2e".into());
        config.deadline = Duration::from_secs(20);
        let reader = helper::HelperMountReader::with_engine(
            crate::runtime::RuntimeClient::new(config).unwrap(),
            image,
        );
        let started = Instant::now();
        let (ok, incomplete, mut appids, _) = reporter_shape_scan(root.path(), &reader);
        eprintln!("real helper scan took {:?}", started.elapsed());
        appids.sort();
        assert!(ok && !incomplete, "incomplete={incomplete}");
        assert_eq!(appids, vec!["100", "200"]);
    }

    // ── Parser tests ────────────────────────────────────────────────────────

    #[test]
    fn vdf_parser_real_shape_with_nested_apps_extracts_only_path() {
        let real_shape = r#"
"libraryfolders"
{
	"contentstatsid"		"1234567890123456789"
	"0"
	{
		"path"		"/home/quasar/.local/share/Steam"
		"label"		"Main"
		"contentid"		"1111111111111111111"
		"totalsize"		"0"
		"update_clean_bytes_tally"		"1048576"
		"time_last_update_verified"		"1700000000"
		"apps"
		{
			"228980"		"123456"
			"517710"		"4895251090"
			"path"		"/must/be/ignored/inside/apps"
		}
	}
	"1"
	{
		"path"		"/games/SteamLibrary"
		"label"		"NVMe"
		"contentid"		"2222222222222222222"
		"totalsize"		"1000204886016"
		"apps"
		{
			"730"		"35000000000"
		}
	}
}
"#;
        let paths = parse_libraryfolders_vdf(real_shape).unwrap();
        assert_eq!(
            paths,
            vec!["/home/quasar/.local/share/Steam", "/games/SteamLibrary"]
        );
    }

    #[test]
    fn vdf_unbalanced_or_oversized_sets_vdf_unusable_and_incomplete_without_failing_scan() {
        let oversized_vdf = format!(
            "\"libraryfolders\" {{ \"0\" {{ \"path\" \"/home/quasar/{}\" }} }}",
            "x".repeat(400)
        );
        for (label, bytes, cap) in [
            (
                "missing-close",
                b"\"libraryfolders\" { \"0\" { \"path\" \"/home/quasar/a\"".as_slice(),
                1_048_576u64,
            ),
            (
                "extra-close",
                b"\"libraryfolders\" { \"0\" { \"path\" \"/home/quasar/a\" } } }".as_slice(),
                1_048_576u64,
            ),
            ("oversized", oversized_vdf.as_bytes(), 300u64),
            ("non-utf8", &[0xff, 0xfe, b'{'][..], 1_048_576u64),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let homes = dir.path().join("homes");
            let user_home = homes.join("u1");
            let steamapps = user_home.join(".local/share/Steam/steamapps");
            write(
                &steamapps.join("appmanifest_517710.acf"),
                &synth_manifest("517710"),
            );
            fs::write(steamapps.join("libraryfolders.vdf"), bytes).unwrap();

            let env = make_env(&homes, "");
            let mut task = make_task(&user_home, Some("/home/quasar"), vec![]);
            task.max_manifest_bytes = cap;

            let outcome = scan_root_path_with(&task, &env, &NoopMountReader)
                .unwrap_or_else(|e| panic!("{label}: vdf problem must not fail scan: {e}"));
            assert!(outcome.incomplete, "{label}: must set incomplete");
            assert_eq!(outcome.counts.vdf_unusable, 1, "{label}");
            assert_eq!(outcome.entries.len(), 1, "{label}");
            assert_eq!(outcome.entries[0].external_id, "517710", "{label}");
            let report = ScanReport::ok(task.scan_id.clone(), outcome.entries, outcome.incomplete);
            assert!(report.ok);
            assert!(report.error.is_empty());
            assert!(report.incomplete);
        }
    }

    #[test]
    fn vdf_unreadable_in_home_folder_sets_incomplete_without_failing_scan() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let steamapps = user_home.join(".local/share/Steam/steamapps");
        write(
            &steamapps.join("appmanifest_517710.acf"),
            &synth_manifest("517710"),
        );
        // Corrupt manifest inside an extra depth-6 vdf folder: non-fatal, sets incomplete.
        write(
            &user_home.join("a/b/c/d/e/broken/steamapps/appmanifest_999.acf"),
            "\"AppState\" {",
        );
        // Every manifest beside it is still read, whatever the listing order.
        for appid in 900_100..900_120 {
            write(
                &user_home.join(format!(
                    "a/b/c/d/e/broken/steamapps/appmanifest_{appid}.acf"
                )),
                &synth_manifest(&appid.to_string()),
            );
        }
        write(
            &steamapps.join("libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/a/b/c/d/e/broken"]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.incomplete);
        assert_eq!(outcome.counts.manifest_unusable, 1);
        assert_eq!(outcome.counts.mount_unreadable, 0);
        assert_eq!(outcome.entries.len(), 21);
        assert_eq!(outcome.entries[0].external_id, "517710");
    }

    /// Runs `f` on a thread whose filesystem uid is unprivileged, so permission bits
    /// apply even when the tests run as root.
    fn as_unprivileged<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        std::thread::scope(|s| {
            s.spawn(|| {
                // SAFETY: setfsuid changes only this thread's filesystem uid.
                unsafe { libc::setfsuid(65534) };
                f()
            })
            .join()
            .unwrap()
        })
    }

    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn eacces_on_an_ancestor_of_root_path_reads_as_an_unprovisioned_home() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("locked/u1");
        write(
            &user_home.join(".local/share/Steam/steamapps/appmanifest_517710.acf"),
            &synth_manifest("517710"),
        );
        chmod(dir.path(), 0o755);
        chmod(&homes, 0o755);
        chmod(&homes.join("locked"), 0o000);
        let env = make_env(&homes, "");
        let task = make_task(&user_home, Some("/home/quasar"), vec![]);
        let outcome = as_unprivileged(|| scan_root_path_with(&task, &env, &NoopMountReader));
        chmod(&homes.join("locked"), 0o755);
        let outcome = outcome.expect("0.6.8 reads an unreachable root_path as missing");
        assert!(outcome.entries.is_empty());
        assert!(!outcome.incomplete);
    }

    #[test]
    fn an_unopenable_home_root_skips_only_the_amendment_115_reads() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let games = dir.path().join("games");
        fs::create_dir_all(&games).unwrap();
        let steamapps = user_home.join(".local/share/Steam/steamapps");
        write(
            &steamapps.join("appmanifest_517710.acf"),
            &synth_manifest("517710"),
        );
        write(
            &steamapps.join("libraryfolders.vdf"),
            &vdf_with_paths(&["/games"]),
        );
        let mut env = make_env(&homes, games.to_str().unwrap());
        let reader = RecordingMountReader::returning_ok(vec![ManifestEntry {
            external_id: "860001".into(),
            ..Default::default()
        }]);
        let mounts = vec![ScanMount {
            source: games.to_string_lossy().into_owned(),
            destination: "/games".into(),
        }];
        let before = scan_root_path_with(&make_task(&user_home, None, vec![]), &env, &reader)
            .unwrap()
            .entries;
        env.fail_root_open = true;
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), mounts),
            &env,
            &reader,
        )
        .expect("the home walk's result stands");
        assert_eq!(outcome.entries, before);
        assert!(reader.calls().is_empty(), "no mount is read");
        assert_eq!(outcome.counts.home_unopenable, 1);
        assert!(outcome.incomplete);
    }

    #[test]
    fn a_libraryfolders_vdf_that_is_not_a_regular_file_is_never_opened() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let steamapps = user_home.join(".local/share/Steam/steamapps");
        write(
            &steamapps.join("appmanifest_517710.acf"),
            &synth_manifest("517710"),
        );
        // Opening a socket fails (ENXIO); the type check before any open skips it.
        let _socket =
            std::os::unix::net::UnixListener::bind(steamapps.join("libraryfolders.vdf")).unwrap();
        let env = make_env(&homes, "");
        let task = make_task(&user_home, Some("/home/quasar"), vec![]);
        let outcome = scan_root_path_with(&task, &env, &NoopMountReader).unwrap();
        assert!(!outcome.incomplete);
        assert_eq!(outcome.counts.vdf_unusable, 0);
        assert_eq!(outcome.entries.len(), 1);
    }

    // ── Limits & read order ─────────────────────────────────────────────────

    #[test]
    fn vdf_over_32_folders_stops_at_32_across_both_files_in_read_order() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let steamapps = user_home.join(".local/share/Steam/steamapps");
        let config = user_home.join(".local/share/Steam/config");
        fs::create_dir_all(&steamapps).unwrap();
        fs::create_dir_all(&config).unwrap();

        // 20 distinct folders in steamapps/libraryfolders.vdf; config/libraryfolders.vdf
        // repeats the first 5 (duplicates must NOT consume the 32-distinct cap) plus 15 new.
        let mut s_paths = Vec::new();
        let mut c_paths = Vec::new();
        for idx in 0..35usize {
            let rel = format!("a/b/c/d/e/lib{idx:02}");
            let appid = format!("{}", 910000 + idx);
            write(
                &user_home
                    .join(&rel)
                    .join("steamapps")
                    .join(format!("appmanifest_{appid}.acf")),
                &synth_manifest(&appid),
            );
            let full = format!("/home/quasar/{rel}");
            if idx < 20 {
                s_paths.push(full.clone());
                if idx < 5 {
                    c_paths.push(full);
                }
            } else {
                c_paths.push(full);
            }
        }
        let s_refs: Vec<&str> = s_paths.iter().map(String::as_str).collect();
        let c_refs: Vec<&str> = c_paths.iter().map(String::as_str).collect();
        write(
            &steamapps.join("libraryfolders.vdf"),
            &vdf_with_paths(&s_refs),
        );
        write(&config.join("libraryfolders.vdf"), &vdf_with_paths(&c_refs));

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        let ids: Vec<&str> = outcome
            .entries
            .iter()
            .map(|e| e.external_id.as_str())
            .collect();
        assert_eq!(ids.len(), 32);
        // First 20 from steamapps/libraryfolders.vdf + first 12 from config/libraryfolders.vdf.
        let expected: Vec<String> = (0..32).map(|i| format!("{}", 910000 + i)).collect();
        let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
        assert_eq!(ids, expected_refs);
        // Remaining 3 over the 32 cap are counted without setting incomplete.
        assert_eq!(outcome.counts.unmapped, 3);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn scan_mounts_over_16_keeps_first_16_and_counts_excess() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let base = dir.path().join("mounts");
        let mut mounts = Vec::new();
        for idx in 0..18usize {
            let src = base.join(format!("m{idx:02}"));
            fs::create_dir_all(&src).unwrap();
            mounts.push(ScanMount {
                source: src.to_string_lossy().into_owned(),
                destination: format!("/m{idx:02}"),
            });
        }
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/m15", "/m16", "/m17"]),
        );

        let env = make_env(&homes, base.to_str().unwrap());
        let reader = RecordingMountReader::returning_ok(vec![]);
        let task = make_task(&user_home, Some("/home/quasar"), mounts);
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        let calls = reader.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].mount_index, 15);
        assert_eq!(outcome.counts.refused_by_policy, 2);
        assert_eq!(outcome.counts.unmapped, 2);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn bad_mount_item_is_skipped_and_counted_without_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        fs::create_dir_all(user_home.join(".local/share/Steam/steamapps")).unwrap();

        let env = make_env(&homes, "");
        let reader = RecordingMountReader::returning_ok(vec![]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![
                ScanMount {
                    source: "/opt/games".into(),
                    destination: "relative/dst".into(),
                },
                ScanMount {
                    source: "relative/src".into(),
                    destination: "/games".into(),
                },
            ],
        );
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        assert!(reader.calls().is_empty());
        assert_eq!(outcome.counts.bad_path, 2);
        assert!(!outcome.incomplete);
    }

    #[test]
    fn vdf_absent_listed_folder_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/home/quasar/does/not/exist/at/all/lib"]),
        );

        let env = make_env(&homes, "");
        let outcome = scan_root_path_with(
            &make_task(&user_home, Some("/home/quasar"), vec![]),
            &env,
            &NoopMountReader,
        )
        .unwrap();
        assert!(outcome.entries.is_empty());
        assert!(!outcome.incomplete);
        assert_eq!(outcome.counts, SkipCounts::default());
    }

    #[test]
    fn vdf_and_mount_keep_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let games = dir.path().join("games");
        fs::create_dir_all(&games).unwrap();
        write(
            &user_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/games"]),
        );

        // 1. Expired deadline during home walk still fails with timed_out (existing rule).
        let mut expired_env = make_env(&homes, games.to_str().unwrap());
        expired_env.deadline = Instant::now();
        let reader = RecordingMountReader::returning_ok(vec![]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![ScanMount {
                source: games.to_string_lossy().into_owned(),
                destination: "/games".into(),
            }],
        );
        let err = scan_root_path_with(&task, &expired_env, &reader).unwrap_err();
        assert_eq!(err.class, CLASS_TIMED_OUT);
        assert!(reader.calls().is_empty());

        // 2. Expired deadline during the new vdf/mount phase sets incomplete, does NOT fail scan.
        let root_fd = crate::nofollow_dir::open_dir(&user_home).unwrap();
        let mut home_walk = walk_home_until(
            &root_fd,
            &user_home,
            &task.relative_roots,
            task.max_entries,
            task.max_manifest_bytes,
            far_deadline(),
        )
        .unwrap();
        let mut counts = SkipCounts::default();
        let home_comps = parse_container_path("/home/quasar").unwrap();
        extend_with_library_folders(
            &task,
            &user_home,
            &root_fd,
            &homes,
            (1000, 1000),
            &home_comps,
            &expired_env,
            &reader,
            &mut home_walk,
            &mut counts,
        );
        assert!(counts.is_incomplete());
        assert!(reader.calls().is_empty());

        // 3. Active deadline is forwarded verbatim to MountReader.
        let live_env = make_env(&homes, games.to_str().unwrap());
        let expected_deadline = live_env.deadline;
        scan_root_path_with(&task, &live_env, &reader).unwrap();
        let calls = reader.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].deadline, expected_deadline);
    }

    // ── Dedupe ──────────────────────────────────────────────────────────────

    #[test]
    fn vdf_dedupes_main_library_depth_walk_and_mount_first_seen_wins() {
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let user_home = homes.join("u1");
        let games = dir.path().join("games");
        fs::create_dir_all(&games).unwrap();

        let main_steamapps = user_home.join(".local/share/Steam/steamapps");
        write(
            &main_steamapps.join("appmanifest_1001.acf"),
            r#""AppState" { "appid" "1001" "name" "From Main" "installdir" "m" "SizeOnDisk" "1" "StateFlags" "4" }"#,
        );
        // Depth 2 inside home (found by depth walk AND listed in vdf).
        write(
            &user_home.join("extra/steamapps/appmanifest_1002.acf"),
            r#""AppState" { "appid" "1002" "name" "From Depth Walk" "installdir" "d" "SizeOnDisk" "1" "StateFlags" "4" }"#,
        );
        // Depth 6 inside home (found only via vdf), carries duplicate 1002 + new 1003.
        let deep = user_home.join("a/b/c/d/e/deep/steamapps");
        write(
            &deep.join("appmanifest_1002.acf"),
            r#""AppState" { "appid" "1002" "name" "Shadowed Vdf" "installdir" "s" "SizeOnDisk" "1" "StateFlags" "4" }"#,
        );
        write(
            &deep.join("appmanifest_1003.acf"),
            r#""AppState" { "appid" "1003" "name" "From Deep Vdf" "installdir" "v" "SizeOnDisk" "1" "StateFlags" "4" }"#,
        );
        write(
            &main_steamapps.join("libraryfolders.vdf"),
            &vdf_with_paths(&[
                "/home/quasar/.local/share/Steam",
                "/home/quasar/extra",
                "/home/quasar/a/b/c/d/e/deep",
                "/games",
            ]),
        );

        let env = make_env(&homes, games.to_str().unwrap());
        let reader = RecordingMountReader::returning_ok(vec![
            ManifestEntry {
                external_id: "1001".into(),
                name: "Shadowed Mount".into(),
                ..Default::default()
            },
            ManifestEntry {
                external_id: "1004".into(),
                name: "From Mount".into(),
                ..Default::default()
            },
        ]);
        let task = make_task(
            &user_home,
            Some("/home/quasar"),
            vec![ScanMount {
                source: games.to_string_lossy().into_owned(),
                destination: "/games".into(),
            }],
        );
        let outcome = scan_root_path_with(&task, &env, &reader).unwrap();
        assert!(!outcome.incomplete);
        let pairs: Vec<(&str, &str)> = outcome
            .entries
            .iter()
            .map(|e| (e.external_id.as_str(), e.name.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("1001", "From Main"),
                ("1002", "From Depth Walk"),
                ("1003", "From Deep Vdf"),
                ("1004", "From Mount"),
            ]
        );
    }

    // ── Wire compatibility (amendment 115) ──────────────────────────────────

    #[test]
    fn compat_old_scan_task_deserializes_v115_and_new_deserializes_old() {
        // Exact pre-amendment-115 ScanTask shape (no deny_unknown_fields).
        #[derive(Debug, Deserialize)]
        struct LegacyScanTask {
            scan_id: String,
            root_path: String,
            relative_roots: Vec<String>,
            max_entries: usize,
            max_manifest_bytes: u64,
        }

        // The shared fixture the Go side writes and checks too (unit B).
        let v115_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../testdata/library/scan-task-v115.json");
        let v115_json = fs::read_to_string(&v115_path).expect("shared v115 scan-task fixture");

        let legacy: LegacyScanTask = serde_json::from_str(&v115_json).unwrap();
        assert!(!legacy.scan_id.is_empty());
        assert!(!legacy.root_path.is_empty());
        assert!(!legacy.relative_roots.is_empty());
        assert!(legacy.max_entries > 0);
        assert!(legacy.max_manifest_bytes > 0);

        let modern: ScanTask = serde_json::from_str(&v115_json).unwrap();
        assert_eq!(modern.scan_id, legacy.scan_id);
        assert_eq!(modern.home_container_path.as_deref(), Some("/home/quasar"));
        assert_eq!(modern.scan_mounts.len(), 2);
        assert_eq!(modern.scan_mounts[0].destination, "/games");

        let old_json = r#"{
            "scan_id": "00000000-0000-0000-0000-000000000001",
            "root_path": "/mnt/user/appdata/quasar/homes/opaque",
            "relative_roots": [".local/share/Steam/steamapps"],
            "max_entries": 512,
            "max_manifest_bytes": 1048576
        }"#;
        let from_old: ScanTask = serde_json::from_str(old_json).unwrap();
        assert_eq!(from_old.scan_id, "00000000-0000-0000-0000-000000000001");
        assert!(from_old.home_container_path.is_none());
        assert!(from_old.scan_mounts.is_empty());
    }

    // ── Helper identity parity with real session code path ──────────────────

    #[test]
    fn helper_uid_gid_matches_real_session_home_owner() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let desktop_home = homes.join("u1/desktop");
        let steam_home = homes.join("u1/steam");
        let games = dir.path().join("games");
        fs::create_dir_all(&desktop_home).unwrap();
        fs::create_dir_all(&games).unwrap();

        // Provision `steam_home` through the REAL session code path:
        // ContainerSpec::app_ids -> home::nested_mount_owner -> home::provision_nested_mounts.
        let mut spec = crate::session::container::ContainerSpec::default();
        spec.env.insert("PUID".into(), "1042".into());
        spec.env.insert("PGID".into(), "1043".into());
        let rootful_docker = || {
            Some(crate::buildinfo::EngineIdentity {
                engine: Some("docker".into()),
                engine_version: None,
                engine_mode: Some("rootful".into()),
            })
        };
        let euid = unsafe { libc::geteuid() };
        let ownership = home::nested_mount_owner(&spec, euid, &rootful_docker);
        let session_mounts = vec![
            format!("{}:/home/quasar:rw", desktop_home.display()),
            format!(
                "{}/.local/share/Steam:/home/quasar/.local/share/Steam:rw",
                steam_home.display()
            ),
        ];
        home::provision_nested_mounts(&session_mounts, homes.to_str().unwrap(), ownership)
            .expect("session provisioning must create and own steam_home");

        let expected_session_ids = match ownership {
            home::NestedOwnership::Owned {
                owner: Some(ids), ..
            } => {
                assert_eq!(ids, spec.app_ids());
                ids
            }
            home::NestedOwnership::Owned { owner: None, .. } => {
                let md = fs::symlink_metadata(&steam_home).unwrap();
                (md.uid(), md.gid())
            }
            other => panic!("unexpected ownership from session path: {other:?}"),
        };
        assert_ne!(expected_session_ids.0, 0);

        write(
            &steam_home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
            &vdf_with_paths(&["/games"]),
        );
        let mut env = make_env(&homes, games.to_str().unwrap());
        env.root_owner_override = None;
        let reader = RecordingMountReader::returning_ok(vec![]);
        let task = make_task(
            &steam_home,
            Some("/home/quasar"),
            vec![ScanMount {
                source: games.to_string_lossy().into_owned(),
                destination: "/games".into(),
            }],
        );
        scan_root_path_with(&task, &env, &reader).unwrap();
        let calls = reader.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].uid_gid, expected_session_ids,
            "helper uid:gid must equal the real session home owner"
        );
    }

    // ── TOCTOU swap: directory replaced with symlink between check and read ─

    #[test]
    fn escape_toctou_swap_dir_for_symlink_between_steps_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let user_home = dir.path().join("u1");
        let outside_mid = dir.path().join("outside-mid");
        let outside_parent = dir.path().join("outside-parent");
        write(
            &outside_mid.join("steamapps/appmanifest_777001.acf"),
            &synth_manifest("777001"),
        );
        write(
            &outside_parent.join("b/steamapps/appmanifest_777002.acf"),
            &synth_manifest("777002"),
        );

        // Case 1: `a/b` starts as a real directory, then is swapped for a symlink to
        // `outside_mid` right after `a` is opened and before `b` is opened.
        fs::create_dir_all(user_home.join("a/b/steamapps")).unwrap();
        let root_fd = crate::nofollow_dir::open_dir(&user_home).unwrap();
        let swapped = open_rel_dir_nofollow_with_hook(&root_fd, "a/b/steamapps", |seg| {
            if seg == "b" {
                let target_b = user_home.join("a/b");
                fs::remove_dir_all(&target_b).unwrap();
                std::os::unix::fs::symlink(&outside_mid, &target_b).unwrap();
            }
        })
        .unwrap();
        assert!(
            matches!(swapped, DirResolveFd::SymlinkOrNotDir),
            "swapping a directory for a symlink before openat must be refused"
        );

        // Case 2: already-opened parent `p` is swapped for a symlink to `outside_parent`
        // AFTER `p` is opened. Because traversal and manifest reads stay on the open fd,
        // the manifest under `outside_parent` is never seen.
        fs::create_dir_all(user_home.join("p/b/steamapps")).unwrap();
        let resolved = open_rel_dir_nofollow_with_hook(&root_fd, "p/b/steamapps", |seg| {
            if seg == "b" {
                let p_path = user_home.join("p");
                fs::rename(&p_path, user_home.join("p_old")).unwrap();
                std::os::unix::fs::symlink(&outside_parent, &p_path).unwrap();
            }
        })
        .unwrap();
        let DirResolveFd::Dir(dir_fd) = resolved else {
            panic!("pinned fd traversal must continue on original inode");
        };
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        collect_manifests_from_fd(
            &dir_fd,
            &user_home.join("p/b/steamapps"),
            &mut out,
            &mut seen,
            512,
            1_048_576,
            OnLongField::Cut,
            OnUnusable::Count,
            far_deadline(),
        )
        .unwrap();
        assert!(
            out.is_empty(),
            "reading through pinned fd must never follow swapped parent symlink: got {out:?}"
        );
        // Confirm the manifest truly exists at the swapped path on disk.
        assert!(user_home
            .join("p/b/steamapps/appmanifest_777002.acf")
            .exists());
    }

    /// `{root}/{user}/{app}` with one manifest, and a directory outside the root holding
    /// the same `{app}` with another.
    fn home_and_outside(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let (homes, outside) = (dir.join("homes"), dir.join("outside"));
        for (user, appid) in [(homes.join("u1"), "111111"), (outside.clone(), "999999")] {
            write(
                &user.join(format!("steam/steamapps/appmanifest_{appid}.acf")),
                &synth_manifest(appid),
            );
        }
        let home = homes.join("u1/steam");
        (homes, home, outside)
    }

    fn scanned_ids(homes: &Path, home: &Path) -> Result<Vec<String>, ScanError> {
        // With and without the amendment-115 reads.
        let [plain, with_folders] = [None, Some("/home/quasar")].map(|container| {
            scan_root_path_with(
                &make_task(home, container, vec![]),
                &make_env(homes, ""),
                &NoopMountReader,
            )
            .map(|o| {
                o.entries
                    .into_iter()
                    .map(|e| e.external_id)
                    .collect::<Vec<_>>()
            })
        });
        assert_eq!(plain, with_folders);
        plain
    }

    #[test]
    fn a_folder_swapped_between_the_home_root_and_the_home_fails_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        let (homes, home, outside) = home_and_outside(dir.path());
        assert_eq!(scanned_ids(&homes, &home).unwrap(), ["111111"]);

        let user = homes.join("u1");
        fs::rename(&user, dir.path().join("moved")).unwrap();
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        // A target without the app folder must fail too, not read as an absent home.
        for target in [&outside, &empty] {
            std::os::unix::fs::symlink(target, &user).unwrap();
            assert_eq!(scanned_ids(&homes, &home), Err(root_not_a_dir()));
            fs::remove_file(&user).unwrap();
        }
        // The swap is real: the path leads to a library outside the root.
        std::os::unix::fs::symlink(&outside, &user).unwrap();
        assert!(home.join("steamapps/appmanifest_999999.acf").exists());
        fs::remove_file(&user).unwrap();

        fs::write(&user, "").unwrap();
        assert_eq!(scanned_ids(&homes, &home), Err(root_not_a_dir()));
        fs::remove_file(&user).unwrap();

        // The app folder itself.
        fs::create_dir(&user).unwrap();
        std::os::unix::fs::symlink(outside.join("steam"), &home).unwrap();
        assert_eq!(scanned_ids(&homes, &home), Err(root_not_a_dir()));
    }

    #[test]
    fn a_configured_home_root_that_is_a_symlink_is_scanned() {
        let dir = tempfile::tempdir().unwrap();
        let (homes, _, _) = home_and_outside(dir.path());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&homes, &link).unwrap();
        assert_eq!(
            scanned_ids(&link, &link.join("u1/steam")).unwrap(),
            ["111111"]
        );
    }

    /// Stepping down needs only search permission on each folder, as a path lookup does.
    #[test]
    fn a_home_root_that_can_be_entered_but_not_listed_is_scanned() {
        let dir = tempfile::tempdir().unwrap();
        let (homes, home, _) = home_and_outside(dir.path());
        chmod(dir.path(), 0o755);
        let entered = [homes.clone(), homes.join("u1")];
        // No read bit for the owner either: a non-root test run stays the owner.
        entered.iter().for_each(|path| chmod(path, 0o311));
        let ids = as_unprivileged(|| scanned_ids(&homes, &home));
        entered.iter().for_each(|path| chmod(path, 0o755));
        assert_eq!(ids.unwrap(), ["111111"]);
    }

    /// Every directory the home walk reads, swapped for a symlink out of the home after
    /// it was opened: the walk still reads the directory it opened.
    #[test]
    fn home_walk_never_follows_a_directory_swapped_for_a_symlink() {
        // (directory swapped, requested roots): a requested root and its parent, then a
        // discovered `steamapps` and a directory the search descends into.
        for (swap, roots) in [
            ("lib/steamapps", vec!["lib/steamapps".to_string()]),
            ("lib", vec!["lib/steamapps".to_string()]),
            ("lib/steamapps", vec![]),
            ("lib", vec![]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("u1");
            let outside = dir.path().join("u2");
            write(
                &home.join("lib/steamapps/appmanifest_111111.acf"),
                &synth_manifest("111111"),
            );
            write(
                &outside.join("lib/steamapps/appmanifest_999999.acf"),
                &synth_manifest("999999"),
            );
            // Swapped when the walk has opened `lib/steamapps` or, for the search, `lib`.
            let trigger = if roots.is_empty() {
                swap
            } else {
                "lib/steamapps"
            };
            let swapped = std::cell::Cell::new(false);
            let walk = walk_home_until_with_hook(
                &crate::nofollow_dir::open_dir(&home).unwrap(),
                &home,
                &roots,
                512,
                1_048_576,
                far_deadline(),
                &|opened| {
                    if opened == home.join(trigger) && !swapped.replace(true) {
                        fs::rename(home.join(swap), dir.path().join("moved")).unwrap();
                        std::os::unix::fs::symlink(outside.join(swap), home.join(swap)).unwrap();
                    }
                },
            )
            .unwrap();
            assert!(swapped.get());
            // The swap is real: the path now leads to the other home's library.
            assert!(home.join("lib/steamapps/appmanifest_999999.acf").exists());
            let ids: Vec<&str> = walk.entries.iter().map(|e| &*e.external_id).collect();
            assert_eq!(ids, ["111111"], "swapped {swap}, requested {roots:?}");
        }
    }
}
