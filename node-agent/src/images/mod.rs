//! Agent-side image ensure/build/remove: pull, build or rmi catalog images in this
//! host's docker daemon, reporting progress via `image_state`. Wire contract:
//! agent-api.md image-management. Pull/removal use the Quasar runtime API;
//! builds also use the runtime API; disk metadata retains its CLI path until #238.
//!
//! One operation per `image_id` at a time. Every op for an image serializes through
//! a per-image slot: one running, plus the single latest pending (a newer request
//! replaces an older pending one), promoted atomically when the running op finishes.
//! So no two workers ever mutate one `ImageRecord`, and a superseded worker must not
//! commit stale state — each carries the slot generation it started under and
//! re-checks it in [`ImageManager::commit`].

pub(crate) mod build;
mod cleanup_journal;
pub(crate) mod disk;
mod errors;
mod progress;
mod semaphore;
mod state;
mod version_inventory;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::messages::{AgentMsg, ImageIdentity, ImageVersionEntry, RegisterImageEntry};
use crate::session::container::ContainerRuntime;

pub use state::ImageState;

use cleanup_journal::{Attempt, Begin, CleanupJournal};
use progress::ProgressThrottle;
use semaphore::CountingSemaphore;
use state::{ImageRecord, StagedTarget};
use version_inventory::VersionInventory;

struct CleanupState {
    journal: CleanupJournal,
    inventory: VersionInventory,
    revision: AtomicU64,
    snapshot_lock: Mutex<()>,
    connection_epoch: AtomicU64,
    reconcile_lock: Mutex<()>,
    reconcile_request_sequence: AtomicU64,
    scan_sequence: AtomicU64,
    applied_scan_sequence: AtomicU64,
    reconcile_overflow_sequence: AtomicU64,
    applied_reconcile_sequence: AtomicU64,
    reply_lane: Mutex<Arc<ReplyLane>>,
    reconcile_slot: Mutex<ReconcileSlot>,
    scanner: Arc<InventoryScanner>,
    #[cfg(test)]
    reply_hook: Option<Arc<dyn Fn(u64) + Send + Sync>>,
}

#[derive(Default)]
struct ReplyLane {
    serial: Mutex<()>,
    ordinary_snapshot_pending: AtomicBool,
    ordinary_snapshot_requested: AtomicU64,
}

const MAX_PENDING_RECONCILE_IDS: usize = 32;
const MAX_RECONCILE_IDENTITIES: usize = 4096;

#[derive(Default)]
struct ReconcileSlot {
    running: bool,
    active_ids: usize,
    pending: Option<ReconcileBatch>,
}

struct ReconcileBatch {
    ids: Vec<String>,
    identities: Vec<ImageIdentity>,
    epoch: u64,
    sender: Option<mpsc::Sender<AgentMsg>>,
    reply_lane: Arc<ReplyLane>,
    sequence: u64,
}

type InventoryScanner =
    dyn Fn() -> Result<(Vec<crate::runtime::DaemonImage>, Vec<String>), String> + Send + Sync;

fn retire_orphaned_pull_intents() {
    let result =
        crate::runtime::configured().and_then(|runtime| runtime.retire_orphaned_pull_intents());
    match result {
        Ok(retired) => {
            for image in retired {
                info!(
                    token = "image-pull-intent-swept",
                    "{image}: retired a pull intent left by a previous agent at startup"
                );
            }
        }
        Err(e) => warn!(
            token = "image-intent-sweep-failed",
            "startup sweep of image pull intents failed ({e}); each pull reconciles its own"
        ),
    }
}

fn scan_inventory() -> Result<(Vec<crate::runtime::DaemonImage>, Vec<String>), String> {
    crate::runtime::configured()
        .map_err(|e| e.to_string())
        .and_then(|runtime| {
            runtime
                .image_inventory_snapshot()
                .wait()
                .map_err(|e| e.to_string())
        })
}

pub fn cleanup_attempt(
    attempt_id: String,
    image_id: String,
    version: String,
    image_ref: String,
    runtime_image_id: String,
    generation: String,
) -> Attempt {
    Attempt {
        attempt_id,
        image_id,
        version,
        image_ref,
        runtime_image_id,
        generation,
        state: "removing".into(),
        reason: None,
    }
}

/// Cap on simultaneous pulls, so an ensure storm never starves a live session's IO
/// (agent-api.md).
const MAX_CONCURRENT_PULLS: usize = 2;

/// How long a background `ready` check keeps retrying a `Busy` engine client: one inspection
/// budget, enough for a healthy burst to drain (an inspect is milliseconds). On a hung
/// engine every inspect times out and nothing demotes, so a longer retry would only keep
/// all four runtime permits taken from launches and readiness. Past it the record is kept
/// and the next ensure tries again.
const READY_CHECK_DEADLINE: Duration = crate::runtime::ENGINE_INSPECTION_BUDGET;

/// Wall-clock bound after a catalog pull acquires its shared pull/build permit.
/// Assignment preparation uses a shorter ten-minute budget.
const PULL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Field bounds. The control plane is trusted, but these strings become map keys,
/// log lines, persisted JSON and argv, and an unbounded one is unbounded memory.
/// Generous versus any real value; a violation is a loud `ack{ok:false}`.
const MAX_IMAGE_ID_LEN: usize = 128;
const MAX_VERSION_LEN: usize = 128;
const MAX_REGISTRY_REF_LEN: usize = 512;

/// Cap on distinct images with an in-flight op, which also bounds the threads this
/// module creates (one per slot; pull concurrency is capped separately). Only a NEW
/// `image_id` is refused when full, so re-acks and pending replacement keep working.
const MAX_CONCURRENT_OPS: usize = 128;

/// `image_build` field bounds; same rationale as the ensure bounds above.
const MAX_LOCAL_TAG_LEN: usize = 512;
const MAX_CONTEXT_URL_LEN: usize = 2048;
const MAX_CONTEXT_SUBDIR_LEN: usize = 512;
const MAX_DOCKERFILE_LEN: usize = 512;
const MAX_BUILD_ARGS: usize = 128;
const MAX_BUILD_ARG_LEN: usize = 4096;

/// Whole-job budget across download, extraction, packaging and the classic API build.
const BUILD_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Build-context staging dir under the state file's parent. Each build gets a unique
/// child, removed on completion either way.
const BUILD_SCRATCH_DIR: &str = "image-build-scratch";

/// One managed-image operation: at most one running per `image_id`, at most one
/// pending behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ImageOp {
    Ensure {
        version: String,
        registry_ref: String,
    },
    /// Template build. `local_tag` lands in the same record field as `Ensure`'s
    /// `registry_ref`, so `image_remove` and `register.images[]` work unchanged.
    Build {
        version: String,
        local_tag: String,
        context_url: String,
        context_subdir: String,
        dockerfile: String,
        build_args: BTreeMap<String, String>,
    },
    Remove,
}

/// Frees an image id's slot in `ready_checks` when its background check ends, even by panic.
struct ReadyCheck(Arc<ImageManager>, String);
impl Drop for ReadyCheck {
    fn drop(&mut self) {
        if let Ok(mut checks) = self.0.ready_checks.lock() {
            checks.remove(&self.1);
        }
    }
}

/// What is running now (generation stamped on its worker) and the one queued follow-up.
#[derive(Debug)]
struct OpSlot {
    running: ImageOp,
    generation: u64,
    pending: Option<ImageOp>,
}

/// What a command should do given the current record and op slot. Pure (no locks,
/// no I/O), so the serialization state machine is testable without threads or docker.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OpDecision {
    /// The latest intent already equals the request: ack, re-emit, do nothing else.
    ReAck,
    Start(ImageOp),
    /// Becomes the latest pending op, replacing any older one.
    Queue(ImageOp),
    /// `image_remove` for an unrecorded `image_id` with nothing running: ack +
    /// synthetic `absent`, no record, no docker call (agent-api.md `image_remove`).
    AbsentUnknown,
}

fn decide_ensure(
    existing: Option<&ImageRecord>,
    running: Option<&ImageOp>,
    pending: Option<&ImageOp>,
    requested_version: &str,
    registry_ref: &str,
) -> OpDecision {
    let want = ImageOp::Ensure {
        version: requested_version.to_string(),
        registry_ref: registry_ref.to_string(),
    };
    match running {
        // Only an already-ready record at this version is idempotent: a prior failure
        // at the same version must retry, not no-op.
        None => match existing {
            Some(rec) if rec.state == ImageState::Ready && rec.version == requested_version => {
                OpDecision::ReAck
            }
            _ => OpDecision::Start(want),
        },
        // Compare against the LATEST intent: pending if there is one, else running.
        Some(run) => {
            let latest = pending.unwrap_or(run);
            if *latest == want {
                OpDecision::ReAck
            } else {
                OpDecision::Queue(want)
            }
        }
    }
}

/// Build analogue of [`decide_ensure`], same state machine.
#[allow(clippy::too_many_arguments)]
fn decide_build(
    existing: Option<&ImageRecord>,
    running: Option<&ImageOp>,
    pending: Option<&ImageOp>,
    want: ImageOp,
    requested_version: &str,
) -> OpDecision {
    match running {
        None => match existing {
            Some(rec) if rec.state == ImageState::Ready && rec.version == requested_version => {
                OpDecision::ReAck
            }
            _ => OpDecision::Start(want),
        },
        Some(run) => {
            let latest = pending.unwrap_or(run);
            if *latest == want {
                OpDecision::ReAck
            } else {
                OpDecision::Queue(want)
            }
        }
    }
}

fn decide_remove(
    existing: Option<&ImageRecord>,
    running: Option<&ImageOp>,
    pending: Option<&ImageOp>,
) -> OpDecision {
    match running {
        None => match existing {
            None => OpDecision::AbsentUnknown,
            Some(_) => OpDecision::Start(ImageOp::Remove),
        },
        Some(run) => {
            let latest = pending.unwrap_or(run);
            if *latest == ImageOp::Remove {
                OpDecision::ReAck
            } else {
                OpDecision::Queue(ImageOp::Remove)
            }
        }
    }
}

/// A worker may commit only while it still owns its image's op slot at the generation
/// it started under. Anything else means it was superseded and its result is stale;
/// it must not overwrite the newer state.
fn should_commit(slot_generation: Option<u64>, worker_generation: u64) -> bool {
    slot_generation == Some(worker_generation)
}

/// agent-api.md requires a concrete immutable `registry_ref`, never a floating tag,
/// so exactly two shapes are accepted (malformed ⇒ `ack{ok:false}`):
///
/// * `<name>@sha256:<64 hex>`
/// * `<name>:sha-<7..=64 hex>`
///
/// `<name>` must be non-empty, contain a `/`, hold no whitespace or control chars,
/// and not start with `-`, which the docker CLI would read as a flag.
fn looks_like_a_concrete_ref(registry_ref: &str) -> bool {
    let r = registry_ref;
    if r.is_empty() || r.starts_with('-') {
        return false;
    }
    if r.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    if let Some((name, digest)) = r.split_once('@') {
        return valid_name(name) && is_sha256_digest(digest);
    }
    match r.rfind(':') {
        Some(idx) => {
            let (name, tag) = (&r[..idx], &r[idx + 1..]);
            valid_name(name) && is_sha_tag(tag)
        }
        None => false,
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.contains('/')
        && !name.starts_with('-')
        && !name.contains('@')
        // "/x", "x/", "a//b" are not refs.
        && name.split('/').all(|seg| !seg.is_empty())
}

fn is_sha256_digest(digest: &str) -> bool {
    match digest.strip_prefix("sha256:") {
        Some(hex) => hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        None => false,
    }
}

fn is_sha_tag(tag: &str) -> bool {
    match tag.strip_prefix("sha-") {
        Some(hex) => (7..=64).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        None => false,
    }
}

/// Guards `image_build.local_tag` only against values that would corrupt argv or the
/// record: empty, leading `-` (a docker CLI flag), or whitespace/control chars. The
/// `quasar-local/` prefix is a control-plane convention, not a wire invariant, so it
/// is not required here.
fn looks_like_a_local_tag(tag: &str) -> bool {
    !tag.is_empty()
        && !tag.starts_with('-')
        && !tag.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn ack(id: String, ok: bool, error: Option<String>) -> AgentMsg {
    AgentMsg::Ack { id, ok, error }
}

/// #488: observer of this host's image lifecycle. A local observer, so the
/// golden-home warm-up needs no downstream message and no `agent-api.md` amendment.
///
/// Implementations must not block: called on an image worker thread between the
/// docker operation and its `image_state` emission.
pub trait ImageLifecycleObserver: Send + Sync {
    fn image_ready(&self, image_id: &str, registry_ref: &str, version: &str);
    fn image_removed(&self, image_id: &str);
}

/// The `register.images` list read straight off the persisted state file: no engine call,
/// no write, no [`ImageManager`]. The twin of [`ImageManager::register_images`]; a change
/// to one belongs in the other. For a register this process must send before it may touch
/// the container runtime (diagnostic mode).
pub fn register_images_from_state(state_path: &str) -> Vec<RegisterImageEntry> {
    state::load(state_path)
        .iter()
        .map(|(image_id, rec)| RegisterImageEntry {
            image_id: image_id.clone(),
            version: rec.wire_version().to_string(),
            state: rec.state.as_wire_str().to_string(),
        })
        .collect()
}

/// Owns the managed-image record map, the per-image op serialization, and the pull
/// concurrency cap.
///
/// One instance per process, constructed OUTSIDE the WS reconnect loop
/// (`agent.rs::run`): pull threads outlive a disconnect, so a per-connection manager
/// would duplicate pulls across connection generations. The upstream `image_state`
/// sender is therefore attachable per connection.
///
/// `image_state` delivery:
/// * Progress emits are lossy (`try_send`, never blocking) — the next tick re-emits.
/// * Terminal emits (`ready`/`failed`/`absent`) must not be lost: nothing follows
///   them, so a dropped one strands the control plane at `pulling`. Workers send
///   them blocking; an undeliverable one is only logged.
/// * On attach, every record with no active op is re-emitted unconditionally. That
///   is the recovery path for a lost terminal, so no per-record failure bookkeeping
///   exists. Records with an active op are skipped; their worker emits their terminal.
pub struct ImageManager {
    runtime: ContainerRuntime,
    state_path: String,
    records: Mutex<BTreeMap<String, ImageRecord>>,
    /// The serialization guard, and the idempotency guard: a matching running or
    /// pending op re-acks instead of starting.
    ops: Mutex<HashMap<String, OpSlot>>,
    generations: AtomicU64,
    semaphore: Arc<CountingSemaphore>,
    upstream: RwLock<Option<mpsc::Sender<AgentMsg>>>,
    /// At most one undelivered terminal per existing image record.
    terminal_pending: Mutex<HashSet<String>>,
    /// The golden-home warm-up scheduler, attached per connection alongside
    /// `upstream`; `None` on a host with the feature off.
    lifecycle: RwLock<Option<Arc<dyn ImageLifecycleObserver>>>,
    cleanup: Option<Arc<CleanupState>>,
    image_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Orders new local image intent against exact cleanup across image IDs.
    admission: RwLock<()>,
    inventory_refresh_busy: AtomicBool,
    inventory_last_refresh: Mutex<Instant>,
    warmup_controls: Mutex<Vec<Weak<crate::session::warmup::WarmupControl>>>,
    /// Image ids with a background `ready` check running (#675): one per image.
    ready_checks: Mutex<HashSet<String>>,
}

/// Detaches the upstream sender on every connection-end path, `?` included, so pull
/// threads outliving the connection emit into nothing rather than a dead channel.
pub struct UpstreamGuard {
    mgr: Arc<ImageManager>,
}

impl Drop for UpstreamGuard {
    fn drop(&mut self) {
        *self.mgr.upstream.write().unwrap() = None;
    }
}

impl ImageManager {
    /// A host configuration restart cannot interrupt an image preparation or
    /// removal that still owns an operation slot.
    pub fn has_in_flight_operations(&self) -> bool {
        !self.ops.lock().unwrap().is_empty()
    }

    /// Load persisted state, then verify each record against the live docker daemon
    /// (agent-api.md). Blocking, N docker round-trips: call it ONCE at process start,
    /// off the async connect path, so a reconnect storm never pays it repeatedly.
    pub fn new(runtime: ContainerRuntime, state_path: String) -> Arc<Self> {
        let cleanup = if state_path.is_empty() {
            None
        } else {
            let journal = CleanupJournal::open(PathBuf::from(format!("{state_path}.cleanup.json")));
            let inventory =
                VersionInventory::open(PathBuf::from(format!("{state_path}.versions.json")));
            match (journal, inventory) {
                (Ok(journal), Ok(inventory)) => Some(Arc::new(CleanupState {
                    journal,
                    inventory,
                    revision: AtomicU64::new(0),
                    snapshot_lock: Mutex::new(()),
                    connection_epoch: AtomicU64::new(0),
                    reconcile_lock: Mutex::new(()),
                    reconcile_request_sequence: AtomicU64::new(0),
                    scan_sequence: AtomicU64::new(0),
                    applied_scan_sequence: AtomicU64::new(0),
                    reconcile_overflow_sequence: AtomicU64::new(0),
                    applied_reconcile_sequence: AtomicU64::new(0),
                    reply_lane: Mutex::new(Arc::new(ReplyLane::default())),
                    reconcile_slot: Mutex::new(ReconcileSlot::default()),
                    scanner: Arc::new(scan_inventory),
                    #[cfg(test)]
                    reply_hook: None,
                })),
                (journal, inventory) => {
                    tracing::error!(
                        token = "image-cleanup-state-unavailable",
                        "cleanup state unavailable: journal={:?} inventory={:?}",
                        journal.err(),
                        inventory.err()
                    );
                    None
                }
            }
        };
        if !state_path.is_empty() {
            retire_orphaned_pull_intents();
        }
        let mut loaded = state::load(&state_path);
        for (image_id, rec) in loaded.iter_mut() {
            // A staged (in-flight) ensure did not survive the restart.
            rec.staged = None;
            if rec.registry_ref.is_empty() {
                rec.state = ImageState::Absent;
                continue;
            }
            let was = rec.state;
            match runtime.image_present(&rec.registry_ref) {
                Ok(true) => rec.state = ImageState::Ready,
                Ok(false) => rec.state = ImageState::Absent,
                Err(e) => {
                    // A daemon hiccup is not "the image is gone": never demote (and
                    // persist that demotion) on a transient inspect error.
                    warn!(
                        token = "image-startup-inspect-failed","image {image_id}: startup inspect failed ({e}); keeping recorded state {was:?}");
                    continue;
                }
            }
            if was != rec.state {
                info!(
                    "image {image_id}: reconciled {was:?} -> {:?} against docker daemon at startup",
                    rec.state
                );
            }
        }
        state::save(&state_path, &loaded);
        let manager = Arc::new(ImageManager {
            runtime,
            state_path,
            records: Mutex::new(loaded),
            ops: Mutex::new(HashMap::new()),
            generations: AtomicU64::new(0),
            semaphore: CountingSemaphore::new(MAX_CONCURRENT_PULLS),
            upstream: RwLock::new(None),
            terminal_pending: Mutex::new(HashSet::new()),
            lifecycle: RwLock::new(None),
            cleanup,
            image_locks: Mutex::new(HashMap::new()),
            admission: RwLock::new(()),
            inventory_refresh_busy: AtomicBool::new(false),
            inventory_last_refresh: Mutex::new(Instant::now()),
            warmup_controls: Mutex::new(Vec::new()),
            ready_checks: Mutex::new(HashSet::new()),
        });
        manager.recover_cleanup();
        manager
    }

    fn recover_cleanup(&self) {
        let Some(cleanup) = &self.cleanup else {
            return;
        };
        let pending = cleanup.journal.unfinished();
        if pending.is_empty() {
            return;
        }
        let Ok(runtime) = crate::runtime::configured() else {
            return;
        };
        let scanned = runtime.image_inventory_snapshot().wait();
        for attempt in pending {
            let state = match &scanned {
                Ok((images, ids))
                    if !images
                        .iter()
                        .any(|image| image.refs.contains(&attempt.image_ref))
                        && !ids.contains(&attempt.runtime_image_id) =>
                {
                    "removed"
                }
                _ => "unknown",
            };
            if let Err(error) = cleanup.journal.finish(&attempt.attempt_id, state, None) {
                warn!(token = "image-cleanup-recovery-write-failed", "{error}");
            }
        }
    }

    /// Attach the warm-up scheduler, replacing any previous one so reconnects
    /// re-point rather than accumulate observers.
    pub fn set_lifecycle_observer(&self, observer: Option<Arc<dyn ImageLifecycleObserver>>) {
        *self.lifecycle.write().unwrap() = observer;
    }

    pub fn track_warmup_control(&self, control: &Arc<crate::session::warmup::WarmupControl>) {
        let mut controls = self.warmup_controls.lock().unwrap();
        controls.retain(|control| control.strong_count() > 0);
        controls.push(Arc::downgrade(control));
    }

    fn warmup_active(&self) -> bool {
        self.warmup_controls
            .lock()
            .unwrap()
            .iter()
            .any(|control| control.upgrade().is_some_and(|control| control.active()))
    }

    /// The lock is released before the callback: a slow observer must never wedge a
    /// reconnect, which takes the write lock.
    fn notify_ready(&self, image_id: &str, registry_ref: &str, version: &str) {
        let observer = self.lifecycle.read().unwrap().clone();
        if let Some(o) = observer {
            o.image_ready(image_id, registry_ref, version);
        }
    }

    fn notify_removed(&self, image_id: &str) {
        let observer = self.lifecycle.read().unwrap().clone();
        if let Some(o) = observer {
            o.image_removed(image_id);
        }
    }

    /// Attach this connection's `image_state` channel and flush every op-free record
    /// onto it. The returned guard detaches on drop.
    pub fn attach_upstream(self: &Arc<Self>, tx: mpsc::Sender<AgentMsg>) -> UpstreamGuard {
        let sender = tx.clone();
        if let Some(cleanup) = &self.cleanup {
            let reply_lane = cleanup.reply_lane.lock().unwrap().clone();
            let _reply_guard = reply_lane.serial.lock().unwrap();
            let _snapshot_guard = cleanup.snapshot_lock.lock().unwrap();
            // The sender becomes visible only after the new lane has exclusive
            // reply ownership. No other emitter can use the old revision on it.
            *self.upstream.write().unwrap() = Some(tx);
            cleanup.revision.store(0, Ordering::SeqCst);
            Self::emit_version_snapshot_locked(cleanup, Some(&sender));
            for attempt in cleanup.journal.terminal() {
                self.send_upstream(attempt.report());
            }
        } else {
            *self.upstream.write().unwrap() = Some(tx);
        }
        self.flush_op_free_states();
        UpstreamGuard { mgr: self.clone() }
    }

    pub fn cleanup_capable(&self) -> bool {
        self.cleanup.is_some()
    }

    pub fn begin_connection(&self) {
        if let Some(cleanup) = &self.cleanup {
            let _guard = cleanup.reconcile_lock.lock().unwrap();
            cleanup.connection_epoch.fetch_add(1, Ordering::SeqCst);
            cleanup.inventory.begin_connection();
            *cleanup.reply_lane.lock().unwrap() = Arc::new(ReplyLane::default());
            let mut slot = cleanup.reconcile_slot.lock().unwrap();
            slot.pending = None;
            slot.active_ids = 0;
        }
    }

    pub fn version_snapshot(&self) -> (bool, Vec<ImageVersionEntry>) {
        self.cleanup
            .as_ref()
            .map(|c| c.inventory.snapshot())
            .unwrap_or((false, Vec::new()))
    }

    fn emit_version_snapshot(&self) {
        let Some(cleanup) = &self.cleanup else {
            return;
        };
        let (epoch, lane, sender) = {
            let _guard = cleanup.reconcile_lock.lock().unwrap();
            let lane = cleanup.reply_lane.lock().unwrap().clone();
            lane.ordinary_snapshot_requested
                .fetch_add(1, Ordering::SeqCst);
            (
                cleanup.connection_epoch.load(Ordering::SeqCst),
                lane,
                self.upstream.read().unwrap().clone(),
            )
        };
        if lane.ordinary_snapshot_pending.load(Ordering::SeqCst) {
            return;
        }
        let busy = match lane.serial.try_lock() {
            Ok(_reply_guard) => {
                if cleanup.connection_epoch.load(Ordering::SeqCst) == epoch {
                    sender.as_ref().is_some_and(|sender| {
                        matches!(
                            Self::try_emit_reserved_version_snapshot(cleanup, sender),
                            Err(mpsc::error::TrySendError::Full(_))
                        )
                    })
                } else {
                    false
                }
            }
            Err(_) => true,
        };
        if !busy {
            return;
        }
        let Some(sender) = sender else {
            return;
        };
        if !lane.ordinary_snapshot_pending.swap(true, Ordering::SeqCst) {
            // Image command dispatch uses this path. A full reconcile reply
            // channel must not block that async task; coalesce its ordinary
            // snapshots into one later send on the same connection lane.
            let cleanup = cleanup.clone();
            std::thread::spawn(move || {
                const RETRY_WAIT: Duration = Duration::from_millis(10);
                // try_lock also lets this waiter retire when an old socket's
                // reconcile worker remains stuck on its full reply channel.
                while cleanup.connection_epoch.load(Ordering::SeqCst) == epoch {
                    if let Ok(_reply_guard) = lane.serial.try_lock() {
                        while cleanup.connection_epoch.load(Ordering::SeqCst) == epoch {
                            let delivered = lane.ordinary_snapshot_requested.load(Ordering::SeqCst);
                            match Self::try_emit_reserved_version_snapshot(&cleanup, &sender) {
                                Ok(()) => {
                                    lane.ordinary_snapshot_pending
                                        .store(false, Ordering::SeqCst);
                                    if lane.ordinary_snapshot_requested.load(Ordering::SeqCst)
                                        != delivered
                                        && lane
                                            .ordinary_snapshot_pending
                                            .compare_exchange(
                                                false,
                                                true,
                                                Ordering::SeqCst,
                                                Ordering::SeqCst,
                                            )
                                            .is_ok()
                                    {
                                        continue;
                                    }
                                    return;
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    lane.ordinary_snapshot_pending
                                        .store(false, Ordering::SeqCst);
                                    return;
                                }
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    std::thread::sleep(RETRY_WAIT);
                                }
                            }
                        }
                        break;
                    }
                    std::thread::sleep(RETRY_WAIT);
                }
                lane.ordinary_snapshot_pending
                    .store(false, Ordering::SeqCst);
            });
        }
    }

    fn try_emit_reserved_version_snapshot(
        cleanup: &CleanupState,
        sender: &mpsc::Sender<AgentMsg>,
    ) -> Result<(), mpsc::error::TrySendError<()>> {
        // Capacity is reserved before allocating a revision. Full queues do
        // not consume a revision or leave the control plane on stale state.
        let permit = sender.try_reserve()?;
        let _snapshot_guard = cleanup.snapshot_lock.lock().unwrap();
        let (image_versions_complete, image_versions) = cleanup.inventory.snapshot();
        let revision = cleanup.revision.fetch_add(1, Ordering::SeqCst) + 1;
        permit.send(AgentMsg::ImageVersionsState {
            inventory_revision: revision.to_string(),
            image_versions_complete,
            image_versions,
        });
        Ok(())
    }

    fn emit_version_snapshot_locked(
        cleanup: &CleanupState,
        sender: Option<&mpsc::Sender<AgentMsg>>,
    ) {
        let (image_versions_complete, image_versions) = cleanup.inventory.snapshot();
        let revision = cleanup.revision.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(sender) = sender {
            let _ = sender.try_send(AgentMsg::ImageVersionsState {
                inventory_revision: revision.to_string(),
                image_versions_complete,
                image_versions,
            });
        }
    }

    fn image_lock(&self, image_id: &str) -> Arc<Mutex<()>> {
        self.image_locks
            .lock()
            .unwrap()
            .entry(image_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// The delivery half of the terminal-state guarantee, and a resync for a
    /// reconnecting control plane. On the async connect path, so it must use the
    /// non-blocking emit; undelivered states also retry on later heartbeats.
    fn flush_op_free_states(&self) {
        let ids: Vec<String> = {
            let ops = self.ops.lock().unwrap();
            let records = self.records.lock().unwrap();
            records
                .keys()
                .filter(|id| !ops.contains_key(*id))
                .cloned()
                .collect()
        };
        for id in ids {
            self.emit_terminal(&id);
        }
    }

    /// `register.images[]` (agent-api.md). Always sent, even when empty: omission is
    /// reserved for pre-amendment agents, and the control plane only demotes stale
    /// `ready` rows when the field is present. An agent that lost its state file must
    /// report `[]`, or the host stays falsely `ready`.
    pub fn register_images(&self) -> Vec<RegisterImageEntry> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .map(|(image_id, rec)| RegisterImageEntry {
                image_id: image_id.clone(),
                version: rec.wire_version().to_string(),
                state: rec.state.as_wire_str().to_string(),
            })
            .collect()
    }

    /// Reverse-lookup the `image_id` that ensured `registry_ref`. A launched container
    /// carries only the resolved ref (`AppSpec.image` has no `image_id`, and adding
    /// one is a frozen-interface change), but the golden-home template store is keyed
    /// by `image_id`, so this is the seeding hook's only way back.
    ///
    /// `None` (untracked launch, or a ref never ensured here) skips the template
    /// lookup; it is never a launch failure.
    pub fn is_exact_ready(&self, image_id: &str, registry_ref: &str, version: &str) -> bool {
        self.records
            .lock()
            .unwrap()
            .get(image_id)
            .is_some_and(|rec| {
                rec.registry_ref == registry_ref
                    && rec.wire_version() == version
                    && rec.state.as_wire_str() == "ready"
            })
    }

    pub fn image_id_for_ref(&self, registry_ref: &str) -> Option<String> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .find(|(_, rec)| rec.registry_ref == registry_ref)
            .map(|(image_id, _)| image_id.clone())
    }

    /// [`Self::register_images`] after reconciling every op-free record against the
    /// daemon — the "on reconnect verify" half of agent-api.md. Without it an image
    /// `docker rmi`'d out from under a long-lived agent stays `ready` forever and the
    /// control plane keeps scheduling onto a host that lacks it.
    ///
    /// Blocking, N docker round-trips: call from `spawn_blocking`, never an async
    /// worker thread.
    ///
    /// Records with an active op are never touched (a pull in flight owns its record).
    /// The update is re-checked under the locks after the inspect, so an op that
    /// started during the round-trip cannot be clobbered.
    pub fn refresh_register_images(&self) -> Vec<RegisterImageEntry> {
        let snapshot: Vec<(String, String, ImageState)> = {
            let ops = self.ops.lock().unwrap();
            let records = self.records.lock().unwrap();
            records
                .iter()
                .filter(|(id, _)| !ops.contains_key(*id))
                .map(|(id, rec)| (id.clone(), rec.registry_ref.clone(), rec.state))
                .collect()
        };
        let mut changed = false;
        for (image_id, registry_ref, was) in snapshot {
            let now = if registry_ref.is_empty() {
                ImageState::Absent
            } else {
                match self.runtime.image_present(&registry_ref) {
                    Ok(true) => ImageState::Ready,
                    Ok(false) => ImageState::Absent,
                    Err(e) => {
                        // A daemon hiccup must not demote every managed image to
                        // absent; leave the record for the next reconcile.
                        warn!(
                            token = "image-reconcile-inspect-failed","image {image_id}: reconcile inspect failed ({e}); keeping recorded state {was:?}");
                        continue;
                    }
                }
            };
            if now == was {
                continue;
            }
            {
                let ops = self.ops.lock().unwrap();
                if ops.contains_key(&image_id) {
                    continue; // an op started during the inspect — it owns the record
                }
                let mut records = self.records.lock().unwrap();
                let Some(rec) = records.get_mut(&image_id) else {
                    continue;
                };
                if rec.registry_ref != registry_ref || rec.state != was {
                    continue; // the record moved under us
                }
                if now == ImageState::Ready {
                    rec.state = ImageState::Ready;
                } else {
                    rec.mark_absent();
                }
            }
            changed = true;
            info!("image {image_id}: reconciled {was:?} -> {now:?} against docker daemon");
        }
        if changed {
            self.persist();
        }
        self.register_images()
    }

    fn persist(&self) {
        let records = self.records.lock().unwrap();
        state::save(&self.state_path, &records);
    }

    fn next_generation(&self) -> u64 {
        self.generations.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Never blocks the caller, so it is safe from the async connection task.
    /// `false` means the message was dropped.
    fn send_upstream(&self, msg: AgentMsg) -> bool {
        let upstream = self.upstream.read().unwrap();
        let Some(tx) = upstream.as_ref() else {
            debug!("image_state emit dropped: no upstream connection attached");
            return false;
        };
        if let Err(e) = tx.try_send(msg) {
            debug!("image_state emit dropped: {e}");
            return false;
        }
        true
    }

    fn send_worker(&self, msg: AgentMsg) {
        let upstream = self.upstream.read().unwrap().clone();
        if let Some(tx) = upstream {
            let _ = tx.blocking_send(msg);
        }
    }

    /// The lossy emit path: progress ticks and recoverable re-emits. A worker's
    /// terminal state uses [`Self::emit_terminal`] instead.
    fn emit(&self, image_id: &str) -> bool {
        let Some(msg) = self.state_msg(image_id) else {
            return false;
        };
        self.send_upstream(msg)
    }

    /// Never retain an operation slot or pull permit for control-plane backpressure.
    /// The record is already persisted; coalesce undelivered states by image ID.
    fn emit_terminal(&self, image_id: &str) {
        let mut pending = self.terminal_pending.lock().unwrap();
        if self.emit(image_id) {
            pending.remove(image_id);
        } else {
            pending.insert(image_id.to_string());
        }
    }

    /// Retry on heartbeat, independently of image workers. Reconnect also resyncs
    /// every op-free record, including terminal results from before process restart.
    pub fn flush_terminal_states(&self) {
        let mut pending = self.terminal_pending.lock().unwrap();
        let ops = self.ops.lock().unwrap();
        pending.retain(|id| ops.contains_key(id) || !self.emit(id));
    }

    fn state_msg(&self, image_id: &str) -> Option<AgentMsg> {
        let records = self.records.lock().unwrap();
        let rec = records.get(image_id)?;
        Some(AgentMsg::ImageState {
            image_id: image_id.to_string(),
            version: rec.wire_version().to_string(),
            state: rec.state.as_wire_str().to_string(),
            progress_pct: rec.progress_pct,
            bytes: rec.bytes,
            error: rec.error.clone(),
        })
    }

    /// `image_ensure` (agent-api.md). Acks immediately; the pull runs on its own
    /// thread.
    pub fn handle_ensure(
        self: &Arc<Self>,
        id: String,
        image_id: String,
        registry_ref: String,
        version: String,
    ) -> AgentMsg {
        let _admission = self.admission.read().unwrap();
        if image_id.trim().is_empty()
            || image_id.len() > MAX_IMAGE_ID_LEN
            || version.len() > MAX_VERSION_LEN
            || registry_ref.len() > MAX_REGISTRY_REF_LEN
            || !looks_like_a_concrete_ref(&registry_ref)
        {
            return ack(
                id,
                false,
                Some("malformed image_ensure: image_id/registry_ref/version".to_string()),
            );
        }
        if !self.has_op_capacity(&image_id) {
            warn!(
                token = "image-ensure-refused-busy","image_ensure for {image_id} refused: {MAX_CONCURRENT_OPS} image operations already in flight");
            return ack(id, false, Some("image operation queue full".to_string()));
        }
        if let Some(cleanup) = &self.cleanup {
            let identity = ImageIdentity {
                image_id: image_id.clone(),
                version: version.clone(),
                image_ref: registry_ref.clone(),
            };
            let remembered = {
                let _reconcile_guard = cleanup.reconcile_lock.lock().unwrap();
                cleanup.inventory.remember(&identity)
            };
            if remembered.is_err() {
                return ack(
                    id,
                    false,
                    Some("image inventory persistence unavailable".into()),
                );
            }
            self.emit_version_snapshot();
        }
        if self.plan_ensure(&image_id, &registry_ref, &version) {
            self.spawn_worker(image_id);
        } else if let Some(recorded) = self.ready_ref(&image_id, &version) {
            // #675: the ack must not wait on the engine, so the check runs off this task,
            // one at a time per image.
            if self.ready_checks.lock().unwrap().insert(image_id.clone()) {
                let check = ReadyCheck(self.clone(), image_id.clone());
                let mgr = self.clone();
                std::thread::spawn(move || {
                    let _check = check;
                    if mgr.demote_ready_if_gone(&image_id, &recorded, &registry_ref, &version) {
                        mgr.spawn_worker(image_id);
                    }
                });
            }
        }
        ack(id, true, None)
    }

    /// Decision + bookkeeping half of [`Self::handle_ensure`] (no thread, no docker);
    /// `true` when a fresh worker must be started.
    fn plan_ensure(self: &Arc<Self>, image_id: &str, registry_ref: &str, version: &str) -> bool {
        self.plan_ensure_demoting(image_id, registry_ref, version, None)
    }

    /// [`Self::plan_ensure`], optionally first demoting an idle `ready` record to absent
    /// (`demote_from`: the recorded ref the engine no longer has). The re-check, the
    /// demotion and the op start share one lock hold, so a newer ensure or a remove
    /// cannot slip in between. A demotion with no room for another op still lands:
    /// the record goes absent and says so, and the next ensure pulls.
    fn plan_ensure_demoting(
        self: &Arc<Self>,
        image_id: &str,
        registry_ref: &str,
        version: &str,
        demote_from: Option<&str>,
    ) -> bool {
        let mut demoted = false;
        let started = {
            let mut ops = self.ops.lock().unwrap();
            let mut records = self.records.lock().unwrap();
            if let Some(recorded) = demote_from {
                match records.get_mut(image_id) {
                    Some(rec)
                        if !ops.contains_key(image_id)
                            && rec.state == ImageState::Ready
                            && rec.registry_ref == recorded
                            && rec.version == version =>
                    {
                        rec.mark_absent();
                        demoted = true;
                        info!(
                            "image {image_id}: ready -> Absent, {recorded} is gone from the engine"
                        );
                    }
                    _ => return false,
                }
            }
            let slot = ops.get(image_id);
            let decision = decide_ensure(
                records.get(image_id),
                slot.map(|s| &s.running),
                slot.and_then(|s| s.pending.as_ref()),
                version,
                registry_ref,
            );
            match decision {
                OpDecision::Start(_) if demoted && ops.len() >= MAX_CONCURRENT_OPS => false,
                OpDecision::ReAck | OpDecision::AbsentUnknown => false,
                OpDecision::Queue(op) => {
                    if let Some(slot) = ops.get_mut(image_id) {
                        slot.pending = Some(op);
                    }
                    false
                }
                OpDecision::Start(op) => {
                    let generation = self.next_generation();
                    ops.insert(
                        image_id.to_string(),
                        OpSlot {
                            running: op,
                            generation,
                            pending: None,
                        },
                    );
                    // Stage synchronously, before the worker exists, so a duplicate
                    // ensure in the gap always has a record to re-emit. Only staged:
                    // committed on pull success, so a failed version bump keeps
                    // naming the ref the daemon has and orphans no multi-GB image.
                    stage_pulling(&mut records, image_id, registry_ref, version);
                    true
                }
            }
        };
        if started || demoted {
            self.persist();
        }
        // A demotion's `absent` must reach the control plane, which still holds `ready`.
        if demoted {
            self.emit_terminal(image_id);
        } else {
            self.emit(image_id);
        }
        started
    }

    /// The recorded ref of an idle `ready` record at `version`, i.e. what
    /// [`decide_ensure`] would re-ack.
    fn ready_ref(&self, image_id: &str, version: &str) -> Option<String> {
        let ops = self.ops.lock().unwrap();
        let records = self.records.lock().unwrap();
        let rec = records.get(image_id)?;
        (!ops.contains_key(image_id) && rec.state == ImageState::Ready && rec.version == version)
            .then(|| rec.registry_ref.clone())
    }

    /// #675: a `ready` record the engine no longer has (removed behind the agent's back)
    /// would be re-acked as ready until a restart. Blocking, so never on the connection
    /// task: one inspect of the recorded tag, bounded by `ENGINE_INSPECTION_BUDGET`. If
    /// the engine definitively says it is gone the record goes absent and the ensure is
    /// planned again (`true`: the caller starts the worker), the same path an ensure of
    /// an absent image takes. An engine error or timeout keeps the record, as at startup.
    /// A `Busy` client (its few slots are all in flight, as in a reconcile burst) is
    /// retried until `READY_CHECK_DEADLINE` rather than skipped.
    /// Tests that run an ensure on a `ready` record reach `configured()`'s engine.
    fn demote_ready_if_gone(
        self: &Arc<Self>,
        image_id: &str,
        recorded_ref: &str,
        registry_ref: &str,
        version: &str,
    ) -> bool {
        let give_up = Instant::now() + READY_CHECK_DEADLINE;
        let present = loop {
            let result = crate::runtime::configured().and_then(|runtime| {
                runtime
                    .image_present_within(recorded_ref, crate::runtime::ENGINE_INSPECTION_BUDGET)
                    .wait()
            });
            match result {
                Err(e) if e.kind == crate::runtime::ErrorKind::Busy => {
                    std::thread::sleep(Duration::from_millis(100));
                    // Past the deadline no more submits: a hung wave would refill the permits.
                    if Instant::now() >= give_up {
                        break Err(e);
                    }
                }
                other => break other,
            }
        };
        if !matches!(present, Ok(false)) {
            return false;
        }
        let _admission = self.admission.read().unwrap();
        self.plan_ensure_demoting(image_id, registry_ref, version, Some(recorded_ref))
    }

    /// `image_build` (agent-api.md). Acks immediately; download + `docker build` run
    /// on a worker in the same per-image op slot as ensure/remove. A disallowed
    /// `context_url` or malformed field is `ack{ok:false}` and touches no state.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_build(
        self: &Arc<Self>,
        id: String,
        image_id: String,
        context_url: String,
        context_subdir: String,
        dockerfile: String,
        build_args: BTreeMap<String, String>,
        local_tag: String,
        version: String,
    ) -> AgentMsg {
        let _admission = self.admission.read().unwrap();
        // SSRF/allowlist guard must come first, before any state is touched.
        let allowed = build::allowed_source_hosts();
        if let Err(reason) = build::validate_context_url(&context_url, &allowed) {
            warn!(
                token = "image-build-rejected",
                "image_build for {image_id} rejected: {reason}"
            );
            return ack(id, false, Some("disallowed build source".to_string()));
        }
        if !build_fields_ok(
            &image_id,
            &context_url,
            &context_subdir,
            &dockerfile,
            &local_tag,
            &version,
            &build_args,
        ) {
            return ack(
                id,
                false,
                Some("malformed image_build: image_id/local_tag/context".to_string()),
            );
        }
        if !self.has_op_capacity(&image_id) {
            warn!(
                token = "image-build-refused-busy","image_build for {image_id} refused: {MAX_CONCURRENT_OPS} image operations already in flight");
            return ack(id, false, Some("image operation queue full".to_string()));
        }
        let want = ImageOp::Build {
            version: version.clone(),
            local_tag: local_tag.clone(),
            context_url,
            context_subdir,
            dockerfile,
            build_args,
        };
        if let Some(cleanup) = &self.cleanup {
            let identity = ImageIdentity {
                image_id: image_id.clone(),
                version: version.clone(),
                image_ref: local_tag.clone(),
            };
            let remembered = {
                let _reconcile_guard = cleanup.reconcile_lock.lock().unwrap();
                cleanup.inventory.remember(&identity)
            };
            if remembered.is_err() {
                return ack(
                    id,
                    false,
                    Some("image inventory persistence unavailable".into()),
                );
            }
            self.emit_version_snapshot();
        }
        if self.plan_build(&image_id, want, &local_tag, &version) {
            self.spawn_worker(image_id);
        }
        ack(id, true, None)
    }

    /// Mirrors [`Self::plan_ensure`], staging a `building` record synchronously.
    fn plan_build(
        self: &Arc<Self>,
        image_id: &str,
        want: ImageOp,
        local_tag: &str,
        version: &str,
    ) -> bool {
        let started = {
            let mut ops = self.ops.lock().unwrap();
            let mut records = self.records.lock().unwrap();
            let slot = ops.get(image_id);
            let decision = decide_build(
                records.get(image_id),
                slot.map(|s| &s.running),
                slot.and_then(|s| s.pending.as_ref()),
                want,
                version,
            );
            match decision {
                OpDecision::ReAck | OpDecision::AbsentUnknown => false,
                OpDecision::Queue(op) => {
                    if let Some(slot) = ops.get_mut(image_id) {
                        slot.pending = Some(op);
                    }
                    false
                }
                OpDecision::Start(op) => {
                    let generation = self.next_generation();
                    ops.insert(
                        image_id.to_string(),
                        OpSlot {
                            running: op,
                            generation,
                            pending: None,
                        },
                    );
                    // Same staging discipline as an ensure: committed only on success.
                    stage_building(&mut records, image_id, local_tag, version);
                    true
                }
            }
        };
        if started {
            self.persist();
        }
        self.emit(image_id);
        started
    }

    /// `image_remove` (agent-api.md). Acks immediately; the best-effort `rmi` runs on
    /// its own thread, serialized behind any in-flight op for the same image. An
    /// unrecorded `image_id` acks `ok:true` + `absent`, with no docker call.
    pub fn handle_remove(self: &Arc<Self>, id: String, image_id: String) -> AgentMsg {
        let _admission = self.admission.read().unwrap();
        if image_id.trim().is_empty() || image_id.len() > MAX_IMAGE_ID_LEN {
            return ack(
                id,
                false,
                Some("malformed image_remove: image_id".to_string()),
            );
        }
        if !self.has_op_capacity(&image_id) {
            warn!(
                token = "image-remove-refused-busy","image_remove for {image_id} refused: {MAX_CONCURRENT_OPS} image operations already in flight");
            return ack(id, false, Some("image operation queue full".to_string()));
        }
        if self.plan_remove(&image_id) {
            self.spawn_worker(image_id);
        }
        ack(id, true, None)
    }

    pub fn handle_inventory_reconcile(
        self: &Arc<Self>,
        id: String,
        identities: Vec<ImageIdentity>,
    ) -> Option<AgentMsg> {
        let Some(cleanup) = &self.cleanup else {
            return Some(ack(id, false, Some("unsupported".into())));
        };
        let mut first = None;
        let refused = {
            let _reconcile_guard = cleanup.reconcile_lock.lock().unwrap();
            let sequence = cleanup
                .reconcile_request_sequence
                .fetch_add(1, Ordering::SeqCst)
                + 1;
            let epoch = cleanup.connection_epoch.load(Ordering::SeqCst);
            let mut slot = cleanup.reconcile_slot.lock().unwrap();
            let pending_ids = slot.pending.as_ref().map_or(0, |batch| batch.ids.len());
            let oversized = id.len() > MAX_IMAGE_ID_LEN
                || identities.len() > MAX_RECONCILE_IDENTITIES
                || identities.iter().any(|identity| {
                    identity.image_id.len() > MAX_IMAGE_ID_LEN
                        || identity.version.len() > MAX_VERSION_LEN
                        || identity.image_ref.len() > MAX_REGISTRY_REF_LEN
                });
            if oversized || slot.active_ids + pending_ids >= MAX_PENDING_RECONCILE_IDS {
                cleanup
                    .reconcile_overflow_sequence
                    .store(sequence, Ordering::SeqCst);
                cleanup.inventory.revoke();
                true
            } else {
                let batch = ReconcileBatch {
                    ids: vec![id.clone()],
                    identities,
                    epoch,
                    sender: self.upstream.read().unwrap().clone(),
                    reply_lane: cleanup.reply_lane.lock().unwrap().clone(),
                    sequence,
                };
                if slot.running {
                    match &mut slot.pending {
                        Some(pending) if pending.epoch == epoch => {
                            pending.ids.push(id.clone());
                            pending.identities = batch.identities;
                            pending.sender = batch.sender;
                            pending.reply_lane = batch.reply_lane;
                            pending.sequence = sequence;
                        }
                        _ => slot.pending = Some(batch),
                    }
                } else {
                    slot.running = true;
                    slot.active_ids = 1;
                    first = Some(batch);
                }
                false
            }
        };
        if refused {
            // A capacity refusal did not perform a daemon scan. It must leave
            // inventory unknown until a later accepted reconcile completes.
            // The WebSocket inbound branch sends this returned ack before its
            // select can service the queued image snapshot.
            self.emit_version_snapshot();
            return Some(ack(id, false, Some("operation_busy".into())));
        }
        if let Some(batch) = first {
            let manager = self.clone();
            std::thread::spawn(move || manager.run_reconcile_worker(batch));
        }
        None
    }

    fn next_reconcile_batch(
        slot: &mut ReconcileSlot,
        mut active: ReconcileBatch,
        current_epoch: u64,
        merge_active: bool,
    ) -> Option<ReconcileBatch> {
        if let Some(mut pending) = slot.pending.take() {
            if merge_active && active.epoch == current_epoch && pending.epoch == current_epoch {
                active.ids.append(&mut pending.ids);
                active.identities = pending.identities;
                active.sender = pending.sender;
                active.reply_lane = pending.reply_lane;
                active.sequence = pending.sequence;
                slot.active_ids = active.ids.len();
                Some(active)
            } else {
                slot.active_ids = pending.ids.len();
                Some(pending)
            }
        } else {
            slot.running = false;
            slot.active_ids = 0;
            None
        }
    }

    fn run_reconcile_worker(self: Arc<Self>, mut batch: ReconcileBatch) {
        let Some(cleanup) = &self.cleanup else {
            return;
        };
        const RETRY_WAIT: Duration = Duration::from_millis(10);
        let mut stale_retries = 0;
        loop {
            let scan_sequence = cleanup.scan_sequence.fetch_add(1, Ordering::SeqCst) + 1;
            let scanned = (cleanup.scanner)();
            // A reply lane can be held by a full old socket. Never let that
            // prevent the sole worker from moving to a newer connection epoch.
            let reply_guard = loop {
                if cleanup.connection_epoch.load(Ordering::SeqCst) != batch.epoch {
                    break None;
                }
                if let Ok(guard) = batch.reply_lane.serial.try_lock() {
                    break Some(guard);
                }
                std::thread::sleep(RETRY_WAIT);
            };
            let mut needs_followup = false;
            let mut retry_scan = false;
            let mut applied = false;
            {
                let _reconcile_guard = cleanup.reconcile_lock.lock().unwrap();
                let epoch = cleanup.connection_epoch.load(Ordering::SeqCst);
                let slot = cleanup.reconcile_slot.lock().unwrap();
                if epoch != batch.epoch || slot.pending.is_some() {
                    needs_followup = true;
                } else if scan_sequence < cleanup.applied_scan_sequence.load(Ordering::SeqCst) {
                    if stale_retries == 0 {
                        retry_scan = true;
                    } else {
                        // Repeated newer observations can otherwise starve an
                        // accepted command forever. Reply with an unknown
                        // snapshot and let a later reconcile regain authority.
                        cleanup.inventory.revoke_authority();
                        applied = true;
                    }
                } else {
                    cleanup.inventory.mark_authority_received();
                    if batch.sequence < cleanup.reconcile_overflow_sequence.load(Ordering::SeqCst) {
                        cleanup.inventory.revoke();
                    } else {
                        let result = scanned.and_then(|(daemon, containers)| {
                            cleanup
                                .inventory
                                .reconcile(&batch.identities, &daemon, &containers)
                                .map_err(|error| error.to_string())
                        });
                        if let Err(error) = result {
                            warn!(token = "image-inventory-reconcile-failed", "{error}");
                            cleanup.inventory.revoke();
                        }
                    }
                    cleanup
                        .applied_scan_sequence
                        .store(scan_sequence, Ordering::SeqCst);
                    cleanup
                        .applied_reconcile_sequence
                        .store(batch.sequence, Ordering::SeqCst);
                    applied = true;
                }
            }
            if needs_followup {
                drop(reply_guard);
                let followup = {
                    let _reconcile_guard = cleanup.reconcile_lock.lock().unwrap();
                    let epoch = cleanup.connection_epoch.load(Ordering::SeqCst);
                    let mut slot = cleanup.reconcile_slot.lock().unwrap();
                    Self::next_reconcile_batch(&mut slot, batch, epoch, true)
                };
                let Some(followup) = followup else {
                    return;
                };
                batch = followup;
                stale_retries = 0;
                continue;
            }
            if retry_scan {
                drop(reply_guard);
                stale_retries += 1;
                continue;
            }
            if !applied {
                drop(reply_guard);
                return;
            }
            #[cfg(test)]
            if let Some(hook) = &cleanup.reply_hook {
                hook(cleanup.revision.load(Ordering::SeqCst) + 1);
            }
            for id in &batch.ids {
                if !Self::send_reconcile_pair(cleanup, &batch, id) {
                    break;
                }
            }
            drop(reply_guard);
            let followup = {
                let _reconcile_guard = cleanup.reconcile_lock.lock().unwrap();
                let epoch = cleanup.connection_epoch.load(Ordering::SeqCst);
                let mut slot = cleanup.reconcile_slot.lock().unwrap();
                Self::next_reconcile_batch(&mut slot, batch, epoch, false)
            };
            let Some(next_batch) = followup else {
                return;
            };
            batch = next_batch;
            stale_retries = 0;
        }
    }

    fn send_reconcile_pair(cleanup: &CleanupState, batch: &ReconcileBatch, id: &str) -> bool {
        let Some(sender) = &batch.sender else {
            return false;
        };
        let Some(ack_permit) = Self::reserve_reconcile_reply(cleanup, batch, sender) else {
            return false;
        };
        ack_permit.send(ack(id.to_string(), true, None));
        let Some(snapshot_permit) = Self::reserve_reconcile_reply(cleanup, batch, sender) else {
            return false;
        };
        let _reconcile_guard = cleanup.reconcile_lock.lock().unwrap();
        if cleanup.connection_epoch.load(Ordering::SeqCst) != batch.epoch {
            return false;
        }
        let _snapshot_guard = cleanup.snapshot_lock.lock().unwrap();
        let revision = cleanup.revision.fetch_add(1, Ordering::SeqCst) + 1;
        let overflowed =
            batch.sequence < cleanup.reconcile_overflow_sequence.load(Ordering::SeqCst);
        let (complete, mut image_versions) = cleanup.inventory.snapshot();
        if overflowed {
            for version in &mut image_versions {
                version.state = "unknown".into();
                version.container_referenced = None;
            }
        }
        snapshot_permit.send(AgentMsg::ImageVersionsState {
            inventory_revision: revision.to_string(),
            image_versions_complete: complete && !overflowed,
            image_versions,
        });
        true
    }

    fn reserve_reconcile_reply<'a>(
        cleanup: &CleanupState,
        batch: &ReconcileBatch,
        sender: &'a mpsc::Sender<AgentMsg>,
    ) -> Option<mpsc::Permit<'a, AgentMsg>> {
        const RETRY_WAIT: Duration = Duration::from_millis(10);
        loop {
            if cleanup.connection_epoch.load(Ordering::SeqCst) != batch.epoch {
                return None;
            }
            match sender.try_reserve() {
                Ok(permit) => return Some(permit),
                Err(mpsc::error::TrySendError::Closed(_)) => return None,
                Err(mpsc::error::TrySendError::Full(_)) => std::thread::sleep(RETRY_WAIT),
            }
        }
    }

    pub fn handle_cleanup(self: &Arc<Self>, id: String, attempt: Attempt) -> Option<AgentMsg> {
        let Some(cleanup) = &self.cleanup else {
            return Some(ack(id, false, Some("unsupported".into())));
        };
        let begun = match cleanup.journal.begin(attempt.clone()) {
            Ok(begun) => begun,
            Err(error) => {
                warn!(token = "image-cleanup-accept-write-failed", "{error}");
                return None; // no definite refusal when acceptance durability is unknown
            }
        };
        match begun {
            Begin::Retired => Some(ack(id, false, Some("retired_attempt".into()))),
            Begin::Mismatch => Some(ack(id, false, Some("identity_mismatch".into()))),
            Begin::Duplicate(existing) => {
                self.send_upstream(existing.report());
                let refusal = existing.reason.as_deref().filter(|reason| {
                    matches!(
                        *reason,
                        "identity_mismatch"
                            | "inventory_unknown"
                            | "reference_in_use"
                            | "operation_busy"
                            | "unsupported"
                    )
                });
                Some(ack(id, refusal.is_none(), refusal.map(str::to_string)))
            }
            Begin::Fresh => {
                let mgr = self.clone();
                std::thread::spawn(move || mgr.run_cleanup(id, attempt));
                None
            }
        }
    }

    fn run_cleanup(&self, id: String, attempt: Attempt) {
        let Some(cleanup) = &self.cleanup else {
            return;
        };
        let _admission = self.admission.write().unwrap();
        let lock = self.image_lock(&attempt.image_id);
        let _guard = lock.lock().unwrap();
        let identity = ImageIdentity {
            image_id: attempt.image_id.clone(),
            version: attempt.version.clone(),
            image_ref: attempt.image_ref.clone(),
        };
        let refusal = if attempt.image_id.is_empty()
            || attempt.version.is_empty()
            || attempt.image_ref.is_empty()
            || attempt.runtime_image_id.is_empty()
            || attempt.generation.parse::<u64>().is_err()
        {
            Some("unsupported")
        } else if !self.ops.lock().unwrap().is_empty()
            || crate::session::container::has_pending_application_operations().unwrap_or(true)
            || self.warmup_active()
        {
            Some("operation_busy")
        } else if !cleanup.inventory.is_complete() {
            Some("inventory_unknown")
        } else if !cleanup
            .inventory
            .matches(&identity, &attempt.runtime_image_id)
        {
            Some("identity_mismatch")
        } else {
            None
        };
        if let Some(reason) = refusal {
            self.finish_refusal(&id, &attempt, reason);
            return;
        }
        let runtime = match crate::runtime::configured() {
            Ok(runtime) => runtime,
            Err(_) => {
                self.finish_refusal(&id, &attempt, "inventory_unknown");
                return;
            }
        };
        use crate::runtime::ExactRemoval;
        let result = runtime
            .remove_exact_image(
                &attempt.image_ref,
                &attempt.runtime_image_id,
                Duration::from_secs(60),
            )
            .wait();
        match result {
            Ok(ExactRemoval::Referenced) => self.finish_refusal(&id, &attempt, "reference_in_use"),
            Ok(ExactRemoval::IdentityMismatch) => {
                self.finish_refusal(&id, &attempt, "identity_mismatch")
            }
            Ok(ExactRemoval::Removed | ExactRemoval::Absent) => {
                if let Ok(Some(done)) = cleanup.journal.finish(&attempt.attempt_id, "removed", None)
                {
                    self.send_worker(ack(id, true, None));
                    self.send_worker(done.report());
                    self.refresh_version_inventory();
                }
            }
            Ok(ExactRemoval::StillPresent) => {
                if let Ok(Some(done)) =
                    cleanup
                        .journal
                        .finish(&attempt.attempt_id, "failed", Some("image_ref_remains"))
                {
                    self.send_worker(ack(id, true, None));
                    self.send_worker(done.report());
                }
            }
            Err(error) => {
                warn!(token = "image-cleanup-runtime-unknown", "{error}");
                if let Ok(Some(done)) = cleanup.journal.finish(
                    &attempt.attempt_id,
                    "unknown",
                    Some("runtime_unavailable"),
                ) {
                    self.send_worker(ack(id, true, None));
                    self.send_worker(done.report());
                }
            }
        }
    }

    fn finish_refusal(&self, id: &str, attempt: &Attempt, reason: &str) {
        let Some(cleanup) = &self.cleanup else {
            return;
        };
        if let Ok(Some(done)) = cleanup
            .journal
            .finish(&attempt.attempt_id, "failed", Some(reason))
        {
            self.send_worker(ack(id.to_string(), false, Some(reason.to_string())));
            self.send_worker(done.report());
        }
    }

    pub fn handle_cleanup_journal_request(&self, id: String, ids: Vec<String>) -> AgentMsg {
        let Some(cleanup) = &self.cleanup else {
            return ack(id, false, Some("unsupported".into()));
        };
        match cleanup.journal.snapshot(id.clone(), &ids) {
            Ok(snapshot) => {
                self.send_upstream(snapshot);
                ack(id, true, None)
            }
            Err(error) => {
                warn!(token = "image-cleanup-snapshot-write-failed", "{error}");
                ack(id, false, Some("operation_busy".into()))
            }
        }
    }

    pub fn handle_cleanup_state_ack(
        &self,
        id: String,
        attempt_id: String,
        generation: String,
    ) -> AgentMsg {
        let Some(cleanup) = &self.cleanup else {
            return ack(id, false, Some("unsupported".into()));
        };
        match cleanup.journal.retire_terminal(&attempt_id, &generation) {
            Ok(true) => ack(id, true, None),
            Ok(false) => ack(id, false, Some("identity_mismatch".into())),
            Err(error) => {
                warn!(token = "image-cleanup-retire-write-failed", "{error}");
                ack(id, false, Some("operation_busy".into()))
            }
        }
    }

    fn refresh_version_inventory(&self) {
        let Some(cleanup) = &self.cleanup else {
            return;
        };
        let epoch = cleanup.connection_epoch.load(Ordering::SeqCst);
        let scan_sequence = cleanup.scan_sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let scanned = (cleanup.scanner)();
        {
            let _reconcile_guard = cleanup.reconcile_lock.lock().unwrap();
            if cleanup.connection_epoch.load(Ordering::SeqCst) != epoch
                || scan_sequence < cleanup.applied_scan_sequence.load(Ordering::SeqCst)
            {
                return;
            }
            if cleanup.reconcile_slot.lock().unwrap().running {
                // A refresh may outrun a reconcile scan, but it has no right
                // to publish complete authority while that command is open.
                cleanup.inventory.revoke();
                cleanup
                    .applied_scan_sequence
                    .store(scan_sequence, Ordering::SeqCst);
            } else {
                // An overflow has already revoked authority. No scan may briefly
                // restore complete inventory until an accepted reconcile clears it.
                if cleanup.applied_reconcile_sequence.load(Ordering::SeqCst)
                    < cleanup.reconcile_overflow_sequence.load(Ordering::SeqCst)
                {
                    cleanup.inventory.revoke();
                } else {
                    let result = scanned.and_then(|(daemon, containers)| {
                        cleanup
                            .inventory
                            .reconcile(&[], &daemon, &containers)
                            .map_err(|error| error.to_string())
                    });
                    if let Err(error) = result {
                        warn!(token = "image-inventory-refresh-failed", "{error}");
                        cleanup.inventory.revoke();
                    }
                }
                cleanup
                    .applied_scan_sequence
                    .store(scan_sequence, Ordering::SeqCst);
            }
        }
        self.emit_version_snapshot();
    }

    /// Observe daemon changes without delaying a heartbeat or running parallel
    /// full scans when the engine is slow.
    pub fn maybe_refresh_version_inventory(self: &Arc<Self>) {
        if self.cleanup.is_none() {
            return;
        }
        let mut last = self.inventory_last_refresh.lock().unwrap();
        if last.elapsed() < Duration::from_secs(30)
            || self.inventory_refresh_busy.swap(true, Ordering::AcqRel)
        {
            return;
        }
        *last = Instant::now();
        drop(last);
        let manager = self.clone();
        std::thread::spawn(move || {
            manager.refresh_version_inventory();
            manager
                .inventory_refresh_busy
                .store(false, Ordering::Release);
        });
    }

    /// Decision + bookkeeping half of [`Self::handle_remove`].
    fn plan_remove(self: &Arc<Self>, image_id: &str) -> bool {
        let decision = {
            let mut ops = self.ops.lock().unwrap();
            let records = self.records.lock().unwrap();
            let slot = ops.get(image_id);
            let decision = decide_remove(
                records.get(image_id),
                slot.map(|s| &s.running),
                slot.and_then(|s| s.pending.as_ref()),
            );
            match &decision {
                OpDecision::Queue(op) => {
                    if let Some(slot) = ops.get_mut(image_id) {
                        slot.pending = Some(op.clone());
                    }
                }
                OpDecision::Start(op) => {
                    let generation = self.next_generation();
                    ops.insert(
                        image_id.to_string(),
                        OpSlot {
                            running: op.clone(),
                            generation,
                            pending: None,
                        },
                    );
                }
                _ => {}
            }
            decision
        };
        match decision {
            OpDecision::AbsentUnknown => {
                self.send_upstream(AgentMsg::ImageState {
                    image_id: image_id.to_string(),
                    version: String::new(),
                    state: ImageState::Absent.as_wire_str().to_string(),
                    progress_pct: 0,
                    bytes: 0,
                    error: String::new(),
                });
                false
            }
            OpDecision::Start(_) => true,
            _ => {
                self.emit(image_id);
                false
            }
        }
    }

    /// An id already holding a slot always may (it only re-acks or replaces pending);
    /// a new id only under [`MAX_CONCURRENT_OPS`]. Checked before planning because a
    /// refusal is an `ack{ok:false}`, not a state transition. Advisory, not atomic with
    /// the insert: the connection task and the diagnostic socket each dispatch sequentially
    /// but not against each other, and a background `ready` check also starts ops
    /// (re-checking the cap itself, under the lock), so the cap can be overshot by two at
    /// most.
    fn has_op_capacity(&self, image_id: &str) -> bool {
        let ops = self.ops.lock().unwrap();
        ops.contains_key(image_id) || ops.len() < MAX_CONCURRENT_OPS
    }

    fn spawn_worker(self: &Arc<Self>, image_id: String) {
        let mgr = self.clone();
        std::thread::spawn(move || mgr.run_worker(image_id));
    }

    /// Drains this image's op slot: run, then promote the pending op or clear the
    /// slot. Promotion happens under the same lock acquisition that would clear the
    /// slot, so a request racing completion either lands in `pending` and is picked up
    /// here, or finds an empty slot and starts its own worker. Never both.
    fn run_worker(self: Arc<Self>, image_id: String) {
        loop {
            let current = {
                let ops = self.ops.lock().unwrap();
                ops.get(&image_id)
                    .map(|s| (s.running.clone(), s.generation))
            };
            let Some((op, generation)) = current else {
                return;
            };
            let image_lock = self.image_lock(&image_id);
            let _image_guard = image_lock.lock().unwrap();
            match &op {
                ImageOp::Ensure {
                    version,
                    registry_ref,
                } => {
                    // Re-stage on promotion: a queued ensure becomes the record's
                    // target only when it starts.
                    {
                        let mut records = self.records.lock().unwrap();
                        stage_pulling(&mut records, &image_id, registry_ref, version);
                    }
                    self.persist();
                    self.emit(&image_id);
                    self.run_pull(&image_id, generation, version, registry_ref);
                }
                ImageOp::Build {
                    version,
                    local_tag,
                    context_url,
                    context_subdir,
                    dockerfile,
                    build_args,
                } => {
                    {
                        let mut records = self.records.lock().unwrap();
                        stage_building(&mut records, &image_id, local_tag, version);
                    }
                    self.persist();
                    self.emit(&image_id);
                    self.run_build(
                        &image_id,
                        generation,
                        version,
                        local_tag,
                        context_url,
                        context_subdir,
                        dockerfile,
                        build_args,
                    );
                }
                ImageOp::Remove => self.run_remove(&image_id, generation),
            }
            self.refresh_version_inventory();

            let promoted = {
                let mut ops = self.ops.lock().unwrap();
                match ops.get_mut(&image_id) {
                    Some(slot) => match slot.pending.take() {
                        Some(next) => {
                            slot.running = next;
                            slot.generation = self.next_generation();
                            true
                        }
                        None => {
                            ops.remove(&image_id);
                            false
                        }
                    },
                    None => false,
                }
            };
            if !promoted {
                return;
            }
        }
    }

    fn run_remove(&self, image_id: &str, generation: u64) {
        let registry_ref = {
            let records = self.records.lock().unwrap();
            records
                .get(image_id)
                .map(|r| r.registry_ref.clone())
                .unwrap_or_default()
        };
        if registry_ref.is_empty() {
            // Nothing was ever pulled for this id, so it is already gone.
            self.commit(image_id, generation, |rec| rec.mark_absent());
            self.persist();
            self.emit_terminal(image_id);
            return;
        }
        let timeout = Duration::from_secs(60);
        let result =
            match self.submit_until_admitted(image_id, generation, Instant::now() + timeout, || {
                crate::runtime::configured()
                    .and_then(|runtime| runtime.remove_image(&registry_ref, timeout).wait())
            }) {
                // Superseded while waiting for a slot: nothing was removed and nothing failed.
                Ok(None) => return,
                Ok(Some(())) => Ok(()),
                Err(error) => Err(error),
            };
        match result {
            Ok(()) => {
                self.commit(image_id, generation, |rec| rec.mark_absent());
                info!("image {image_id} ({registry_ref}) removed");
                self.notify_removed(image_id);
            }
            Err(error) => {
                let message = errors::map_runtime_error(error);
                self.commit(image_id, generation, |rec| rec.mark_failed(&message));
                tracing::error!(token = "image-remove-failed", "image {image_id}: {message}");
            }
        }
        self.persist();
        self.emit_terminal(image_id);
    }

    fn run_pull(&self, image_id: &str, generation: u64, version: &str, registry_ref: &str) {
        let _permit = self.semaphore.acquire();

        // Disk guard before pulling: a doomed pull fails fast here rather than
        // mid-transfer with an obscure daemon error.
        if let Err(err) = disk::check(&self.runtime, None) {
            self.commit(image_id, generation, |rec| rec.mark_failed(&err));
            self.persist();
            self.emit_terminal(image_id);
            warn!(token = "image-op-error", "image {image_id}: {err}");
            return;
        }

        self.set_pulling(image_id, generation, 0, 0);
        self.persist();
        self.emit(image_id);

        match self.pull_with_progress(image_id, generation, registry_ref) {
            // Superseded while waiting for a slot: nothing was pulled and nothing failed.
            // Leave the record as staged; the worker promotes the queued op.
            Ok(None) => return,
            Ok(Some(bytes)) => {
                self.commit(image_id, generation, |rec| rec.mark_ready(bytes));
                info!("image {image_id} ({registry_ref}) pulled: ready ({bytes} bytes), version {version}");
                // The one choke-point where an image becomes usable on this host, so
                // where a golden-home warm-up is scheduled.
                self.notify_ready(image_id, registry_ref, version);
            }
            Err(err) => {
                self.commit(image_id, generation, |rec| rec.mark_failed(&err));
                tracing::error!(
                    token = "image-pull-failed",
                    "image {image_id} ({registry_ref}) pull failed: {err}"
                );
            }
        }
        self.persist();
        self.emit_terminal(image_id);
    }

    /// `generation`'s op still owns the slot and nothing newer is queued behind it.
    fn is_latest_intent(&self, image_id: &str, generation: u64) -> bool {
        let ops = self.ops.lock().unwrap();
        ops.get(image_id)
            .is_some_and(|slot| slot.generation == generation && slot.pending.is_none())
    }

    /// Observe coalesced API progress; engine work outlives control-plane reconnects.
    /// `Ok(None)`: a queued op replaced this pull while it waited out `Busy`.
    fn pull_with_progress(
        &self,
        image_id: &str,
        generation: u64,
        registry_ref: &str,
    ) -> Result<Option<u64>, String> {
        let runtime = crate::runtime::configured().map_err(errors::map_runtime_error)?;
        let mut throttle = ProgressThrottle::new();
        self.submit_until_admitted(image_id, generation, Instant::now() + PULL_TIMEOUT, || {
            runtime
                .ensure_image(registry_ref, PULL_TIMEOUT)
                .wait(|sample| {
                    if throttle.should_emit(Instant::now(), sample.percent) {
                        self.set_pulling(image_id, generation, sample.percent, sample.bytes);
                        self.emit(image_id);
                    }
                })
        })
        .map(|info| info.map(|info| info.bytes))
        .map_err(errors::map_runtime_error)
    }

    /// Submit a runtime call until the client admits it, this op is superseded, or `deadline`
    /// passes. An admission `Busy` reached no engine and wrote nothing, so it must never end an
    /// op `failed` (the control plane counts that as one of its attempts): every image op goes
    /// through here, and the client frees every slot within `permit_hold`.
    /// `Ok(None)`: a queued op replaced this one while it waited.
    fn submit_until_admitted<T>(
        &self,
        image_id: &str,
        generation: u64,
        deadline: Instant,
        mut call: impl FnMut() -> Result<T, crate::runtime::RuntimeError>,
    ) -> Result<Option<T>, crate::runtime::RuntimeError> {
        loop {
            match call() {
                Err(e) if e.kind == crate::runtime::ErrorKind::Busy => {
                    std::thread::sleep(crate::session::teardown::STOP_PAUSE);
                    // A resubmitted pull is detached and ignores cancellation, so ask only
                    // while this op is still the latest intent. Checked before the deadline
                    // so a queued op is never reported as a busy failure.
                    if !self.is_latest_intent(image_id, generation) {
                        return Ok(None);
                    }
                    if Instant::now() >= deadline {
                        return Err(e);
                    }
                }
                other => return other.map(Some),
            }
        }
    }

    /// Run a template build: take a shared pull/build permit, disk-guard, download +
    /// extract the context, then `docker build`. Mirrors [`Self::run_pull`].
    #[allow(clippy::too_many_arguments)]
    fn run_build(
        &self,
        image_id: &str,
        generation: u64,
        version: &str,
        local_tag: &str,
        context_url: &str,
        context_subdir: &str,
        dockerfile: &str,
        build_args: &BTreeMap<String, String>,
    ) {
        // A build takes one slot in the same 2-permit budget as a pull (agent-api.md).
        let _permit = self.semaphore.acquire();

        // One whole-op deadline over download + extract + build. The HTTP timeout is
        // per-read, so without this a slow-drip source could hold a shared permit far
        // longer than BUILD_TIMEOUT by staying just under it on every read.
        let deadline = Instant::now() + BUILD_TIMEOUT;

        if let Err(err) = disk::check_build(&self.runtime) {
            self.commit(image_id, generation, |rec| rec.mark_failed(&err));
            self.persist();
            self.emit_terminal(image_id);
            warn!(token = "image-op-error", "image {image_id}: {err}");
            return;
        }

        self.set_building(image_id, generation, None);
        self.persist();
        self.emit(image_id);

        match self.build_image(
            image_id,
            generation,
            local_tag,
            context_url,
            context_subdir,
            dockerfile,
            build_args,
            deadline,
        ) {
            // Superseded while waiting for a slot: nothing was built and nothing failed.
            Ok(None) => return,
            Ok(Some(bytes)) => {
                self.commit(image_id, generation, |rec| rec.mark_ready(bytes));
                info!("image {image_id} ({local_tag}) built: ready ({bytes} bytes), version {version}");
                self.notify_ready(image_id, local_tag, version);
            }
            Err(err) => {
                self.commit(image_id, generation, |rec| rec.mark_failed(&err));
                tracing::error!(
                    token = "image-build-failed",
                    "image {image_id} ({local_tag}) build failed: {err}"
                );
            }
        }
        self.persist();
        self.emit_terminal(image_id);
    }

    /// Download + extract the context into a scratch dir, then build. The scratch dir
    /// is always removed via [`ScratchGuard`]. Errors are short and bounded.
    #[allow(clippy::too_many_arguments)]
    fn build_image(
        &self,
        image_id: &str,
        generation: u64,
        local_tag: &str,
        context_url: &str,
        context_subdir: &str,
        dockerfile: &str,
        build_args: &BTreeMap<String, String>,
        deadline: Instant,
    ) -> Result<Option<u64>, String> {
        let scratch = self.build_scratch_dir(image_id, generation);
        // Clear any stale dir from a crashed prior build.
        let _ = std::fs::remove_dir_all(&scratch);
        let _cleanup = ScratchGuard(scratch.clone());
        std::fs::create_dir_all(&scratch)
            .map_err(|e| format!("could not create build scratch dir: {e}"))?;

        let tarball = scratch.join("context.tar.gz");
        build::download_context(context_url, &tarball, deadline)?;

        let ctx = scratch.join("ctx");
        std::fs::create_dir_all(&ctx)
            .map_err(|e| format!("could not create build context dir: {e}"))?;
        build::extract_context(&tarball, context_subdir, &ctx, deadline)?;

        let df_rel =
            build::sanitize_relative(Path::new(dockerfile)).ok_or("invalid dockerfile path")?;
        let df_path = ctx.join(&df_rel);
        // symlink_metadata does not follow the link: a followed symlink would escape
        // the is_file() check onto an arbitrary host path.
        let df_meta = std::fs::symlink_metadata(&df_path)
            .map_err(|_| "dockerfile not found in build context")?;
        if df_meta.file_type().is_symlink() {
            return Err("dockerfile must not be a symlink".to_string());
        }
        if !df_meta.is_file() {
            return Err("dockerfile not found in build context".to_string());
        }
        self.build_with_progress(
            image_id,
            generation,
            crate::runtime::BuildRequest {
                tag: local_tag.into(),
                context_dir: ctx,
                dockerfile: df_rel,
                build_args: build_args.clone(),
            },
            deadline,
        )
    }

    /// `<state-file-parent>/image-build-scratch/<sanitized-image_id>-<generation>`,
    /// or the OS temp dir when there is no state path.
    fn build_scratch_dir(&self, image_id: &str, generation: u64) -> PathBuf {
        let base = if self.state_path.is_empty() {
            std::env::temp_dir()
        } else {
            Path::new(&self.state_path)
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        };
        let safe_id: String = image_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        base.join(BUILD_SCRATCH_DIR)
            .join(format!("{safe_id}-{generation}"))
    }

    /// The runtime owns the classic build stream and final image verification.
    /// Reporting is coalesced, so a disconnected control plane cannot stall it.
    fn build_with_progress(
        &self,
        image_id: &str,
        generation: u64,
        request: crate::runtime::BuildRequest,
        deadline: Instant,
    ) -> Result<Option<u64>, String> {
        let runtime = crate::runtime::configured().map_err(errors::map_runtime_error)?;
        let mut throttle = ProgressThrottle::new();
        self.submit_until_admitted(image_id, generation, deadline, || {
            runtime
                .build_image(
                    request.clone(),
                    deadline.saturating_duration_since(Instant::now()),
                )
                .wait(|sample| {
                    if throttle.should_emit(Instant::now(), sample.percent) {
                        self.set_building(image_id, generation, Some(sample.percent));
                        self.emit(image_id);
                    }
                })
        })
        .map(|image| image.map(|image| image.bytes))
        .map_err(errors::map_runtime_error)
    }

    /// Apply a transition only if this worker still owns the slot at its generation.
    fn commit<F: FnOnce(&mut ImageRecord)>(&self, image_id: &str, generation: u64, f: F) {
        let slot_generation = {
            let ops = self.ops.lock().unwrap();
            ops.get(image_id).map(|s| s.generation)
        };
        if !should_commit(slot_generation, generation) {
            debug!(
                "image {image_id}: superseded worker (generation {generation}) dropped its result"
            );
            return;
        }
        if let Some(rec) = self.records.lock().unwrap().get_mut(image_id) {
            f(rec);
        }
    }

    fn set_pulling(&self, image_id: &str, generation: u64, pct: u8, bytes: u64) {
        self.commit(image_id, generation, |rec| {
            rec.state = ImageState::Pulling;
            rec.progress_pct = pct;
            rec.bytes = bytes;
        });
    }

    /// Wire `progress_pct` is a non-optional `u8`, so an unparseable step reports 0;
    /// agent-api.md's "omit progress_pct otherwise" is met by not advancing it.
    fn set_building(&self, image_id: &str, generation: u64, pct: Option<u8>) {
        self.commit(image_id, generation, |rec| {
            rec.state = ImageState::Building;
            rec.progress_pct = pct.unwrap_or(0);
            rec.bytes = 0;
        });
    }
}

/// Removes a build's scratch dir on drop, so agent-api.md's always-clean guarantee
/// holds on every early return, `?`, or panic in [`ImageManager::build_image`].
struct ScratchGuard(PathBuf);

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            if e.kind() != std::io::ErrorKind::NotFound {
                debug!(
                    "image build: could not remove scratch dir {}: {e}",
                    self.0.display()
                );
            }
        }
    }
}

/// The non-URL `image_build` fields; the `context_url` guard runs separately, first.
/// Bounds are inclusive and generous, and a violation is a loud `ack{ok:false}`.
fn build_fields_ok(
    image_id: &str,
    context_url: &str,
    context_subdir: &str,
    dockerfile: &str,
    local_tag: &str,
    version: &str,
    build_args: &BTreeMap<String, String>,
) -> bool {
    if image_id.trim().is_empty() || image_id.len() > MAX_IMAGE_ID_LEN {
        return false;
    }
    if context_url.len() > MAX_CONTEXT_URL_LEN || version.len() > MAX_VERSION_LEN {
        return false;
    }
    if local_tag.len() > MAX_LOCAL_TAG_LEN || !looks_like_a_local_tag(local_tag) {
        return false;
    }
    // context_subdir + dockerfile go through the extractor's zip-slip guard.
    if context_subdir.is_empty()
        || context_subdir.len() > MAX_CONTEXT_SUBDIR_LEN
        || build::sanitize_relative(Path::new(context_subdir)).is_none()
    {
        return false;
    }
    if dockerfile.is_empty()
        || dockerfile.len() > MAX_DOCKERFILE_LEN
        || build::sanitize_relative(Path::new(dockerfile)).is_none()
    {
        return false;
    }
    if build_args.len() > MAX_BUILD_ARGS {
        return false;
    }
    for (k, v) in build_args {
        if k.is_empty()
            || k.len() > MAX_BUILD_ARG_LEN
            || v.len() > MAX_BUILD_ARG_LEN
            || k.chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '=')
        {
            return false;
        }
    }
    true
}

/// Stage an ensure's `(version, registry_ref)` and mark it `pulling`. The committed
/// fields stay untouched until the pull succeeds ([`ImageRecord::mark_ready`]).
fn stage_pulling(
    records: &mut BTreeMap<String, ImageRecord>,
    image_id: &str,
    registry_ref: &str,
    version: &str,
) {
    let rec = records
        .entry(image_id.to_string())
        .or_insert_with(ImageRecord::empty);
    rec.staged = Some(StagedTarget {
        registry_ref: registry_ref.to_string(),
        version: version.to_string(),
    });
    rec.state = ImageState::Pulling;
    rec.progress_pct = 0;
    rec.bytes = 0;
    rec.error.clear();
}

/// Stage a build's `(version, local_tag)` and mark it `building`. `local_tag` uses the
/// same staged slot as an ensure's ref, so a successful build commits it identically
/// and `image_remove` rmi's it unchanged.
fn stage_building(
    records: &mut BTreeMap<String, ImageRecord>,
    image_id: &str,
    local_tag: &str,
    version: &str,
) {
    let rec = records
        .entry(image_id.to_string())
        .or_insert_with(ImageRecord::empty);
    rec.staged = Some(StagedTarget {
        registry_ref: local_tag.to_string(),
        version: version.to_string(),
    });
    rec.state = ImageState::Building;
    rec.progress_pct = 0;
    rec.bytes = 0;
    rec.error.clear();
}

#[cfg(test)]
impl ImageManager {
    /// A manager with no state file and no daemon reconciliation, for tests that only
    /// need a synthetic `is_exact_ready` answer. `ImageManager::new` reconciles every
    /// loaded record against whichever engine socket [`crate::runtime::configured`]
    /// finds on the machine running the test — on a CI runner with a real Docker
    /// daemon that silently flips a synthetic "ready" record to absent, unlike the
    /// sandboxed dev container, which has none.
    pub(crate) fn empty_for_test() -> Arc<Self> {
        Arc::new(ImageManager {
            runtime: ContainerRuntime::new(false),
            state_path: String::new(),
            records: Mutex::new(BTreeMap::new()),
            ops: Mutex::new(HashMap::new()),
            generations: AtomicU64::new(0),
            semaphore: CountingSemaphore::new(MAX_CONCURRENT_PULLS),
            upstream: RwLock::new(None),
            terminal_pending: Mutex::new(HashSet::new()),
            lifecycle: RwLock::new(None),
            cleanup: None,
            image_locks: Mutex::new(HashMap::new()),
            admission: RwLock::new(()),
            inventory_refresh_busy: AtomicBool::new(false),
            inventory_last_refresh: Mutex::new(Instant::now()),
            warmup_controls: Mutex::new(Vec::new()),
            ready_checks: Mutex::new(HashSet::new()),
        })
    }

    /// Directly mark `image_id` ready, bypassing both the on-disk state file and the
    /// daemon reconciliation `ImageManager::new` performs — see [`Self::empty_for_test`].
    pub(crate) fn set_ready_for_test(&self, image_id: &str, registry_ref: &str, version: &str) {
        self.records.lock().unwrap().insert(
            image_id.to_string(),
            ImageRecord {
                registry_ref: registry_ref.to_string(),
                version: version.to_string(),
                state: ImageState::Ready,
                ..ImageRecord::empty()
            },
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn mgr() -> Arc<ImageManager> {
        // An empty state_path means no file touched and no docker call.
        Arc::new(ImageManager {
            runtime: ContainerRuntime::from_env(),
            state_path: String::new(),
            records: Mutex::new(BTreeMap::new()),
            ops: Mutex::new(HashMap::new()),
            generations: AtomicU64::new(0),
            semaphore: CountingSemaphore::new(MAX_CONCURRENT_PULLS),
            upstream: RwLock::new(None),
            terminal_pending: Mutex::new(HashSet::new()),
            lifecycle: RwLock::new(None),
            cleanup: None,
            image_locks: Mutex::new(HashMap::new()),
            admission: RwLock::new(()),
            inventory_refresh_busy: AtomicBool::new(false),
            inventory_last_refresh: Mutex::new(Instant::now()),
            warmup_controls: Mutex::new(Vec::new()),
            ready_checks: Mutex::new(HashSet::new()),
        })
    }

    fn mgr_with(records: BTreeMap<String, ImageRecord>) -> Arc<ImageManager> {
        let m = mgr();
        *m.records.lock().unwrap() = records;
        m
    }

    fn cleanup_mgr(
        dir: &Path,
        scanner: Arc<InventoryScanner>,
        reply_hook: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    ) -> Arc<ImageManager> {
        let mut manager = mgr();
        Arc::get_mut(&mut manager).unwrap().cleanup = Some(Arc::new(CleanupState {
            journal: CleanupJournal::open(dir.join("cleanup.json")).unwrap(),
            inventory: VersionInventory::open(dir.join("versions.json")).unwrap(),
            revision: AtomicU64::new(0),
            snapshot_lock: Mutex::new(()),
            connection_epoch: AtomicU64::new(0),
            reconcile_lock: Mutex::new(()),
            reconcile_request_sequence: AtomicU64::new(0),
            scan_sequence: AtomicU64::new(0),
            applied_scan_sequence: AtomicU64::new(0),
            reconcile_overflow_sequence: AtomicU64::new(0),
            applied_reconcile_sequence: AtomicU64::new(0),
            reply_lane: Mutex::new(Arc::new(ReplyLane::default())),
            reconcile_slot: Mutex::new(ReconcileSlot::default()),
            scanner,
            reply_hook,
        }));
        manager
    }

    #[test]
    fn inventory_reports_exact_container_references_and_revokes_failed_scans() {
        let dir = tempfile::tempdir().unwrap();
        let image_ref = "ghcr.io/x/steam:sha-1234567";
        let image_id = "sha256:managed";
        let scans = Arc::new(Mutex::new(std::collections::VecDeque::from([
            Ok((
                vec![crate::runtime::DaemonImage {
                    id: image_id.into(),
                    refs: vec![image_ref.into()],
                }],
                vec!["sha256:unrelated".into(), image_id.into()],
            )),
            Ok((
                vec![crate::runtime::DaemonImage {
                    id: image_id.into(),
                    refs: vec![image_ref.into()],
                }],
                vec!["sha256:unrelated".into()],
            )),
            Err("container scan incomplete".into()),
        ])));
        let manager = cleanup_mgr(
            dir.path(),
            Arc::new(move || scans.lock().unwrap().pop_front().unwrap()),
            None,
        );
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = manager.attach_upstream(tx);
        rx.try_recv().unwrap();
        let identity = ImageIdentity {
            image_id: "steam".into(),
            version: "v1".into(),
            image_ref: image_ref.into(),
        };
        manager.handle_inventory_reconcile("scan".into(), vec![identity]);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut first = None;
        while first.is_none() && Instant::now() < deadline {
            if let Ok(message) = rx.try_recv() {
                let value = serde_json::to_value(message).unwrap();
                if value["type"] == "image_versions_state" {
                    first = Some(value);
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let first = first.expect("complete inventory snapshot");
        assert_eq!(first["image_versions_complete"], true);
        assert_eq!(first["image_versions"][0]["container_referenced"], true);
        assert!(!first.to_string().contains("sha256:unrelated"));

        *manager.inventory_last_refresh.lock().unwrap() = Instant::now() - Duration::from_secs(31);
        manager.maybe_refresh_version_inventory();
        let deadline = Instant::now() + Duration::from_secs(2);
        let second = loop {
            if let Ok(message) = rx.try_recv() {
                break serde_json::to_value(message).unwrap();
            }
            assert!(Instant::now() < deadline, "bounded inventory refresh");
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(second["image_versions_complete"], true);
        assert_eq!(second["image_versions"][0]["container_referenced"], false);

        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.inventory_refresh_busy.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "inventory refresh finished");
            std::thread::sleep(Duration::from_millis(2));
        }

        manager.refresh_version_inventory();
        let third = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert_eq!(third["image_versions_complete"], false);
        assert_eq!(third["image_versions"][0]["state"], "unknown");
        assert!(third["image_versions"][0]
            .get("container_referenced")
            .is_none());
    }

    #[test]
    fn stalled_inventory_scan_does_not_block_other_connection_commands() {
        let dir = tempfile::tempdir().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let scanner = move || {
            entered_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
            Ok((Vec::new(), Vec::new()))
        };
        let manager = cleanup_mgr(dir.path(), Arc::new(scanner), None);
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = manager.attach_upstream(tx);
        assert_eq!(
            serde_json::to_value(rx.try_recv().unwrap()).unwrap()["type"],
            "image_versions_state"
        );

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let command_manager = manager.clone();
        let dispatch = std::thread::spawn(move || {
            done_tx
                .send(
                    command_manager
                        .handle_inventory_reconcile("scan".into(), Vec::new())
                        .is_none(),
                )
                .unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        // A blocking dispatch regresses here. Release first on failure so the
        // test cannot leave an engine-like stalled thread behind.
        let returned = done_rx.recv_timeout(Duration::from_secs(5));
        let other = manager.handle_remove("other".into(), "never-recorded".into());
        release_tx.send(()).unwrap();
        assert!(returned.unwrap());
        dispatch.join().unwrap();
        assert_eq!(serde_json::to_value(other).unwrap()["ok"], true);

        // Both replies are produced on the captured connection. The scan ack
        // precedes its fresh snapshot on that channel.
        let until = Instant::now() + Duration::from_secs(1);
        let mut messages = Vec::new();
        while messages.len() < 3 && Instant::now() < until {
            if let Ok(message) = rx.try_recv() {
                messages.push(serde_json::to_value(message).unwrap());
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(messages.len(), 3);
        let scan_ack = messages
            .iter()
            .position(|msg| msg["type"] == "ack" && msg["id"] == "scan")
            .unwrap();
        let snapshot = messages
            .iter()
            .position(|msg| msg["type"] == "image_versions_state")
            .unwrap();
        assert!(scan_ack < snapshot);
    }

    #[test]
    fn duplicate_live_cleanup_re_reports_removing_without_a_second_removal() {
        let dir = tempfile::tempdir().unwrap();
        let journal = CleanupJournal::open(dir.path().join("cleanup.json")).unwrap();
        let attempt = cleanup_attempt(
            "attempt".into(),
            "image".into(),
            "version".into(),
            "ghcr.io/x/steam:sha-1234567".into(),
            "sha256:managed".into(),
            "generation".into(),
        );
        assert!(matches!(
            journal.begin(attempt.clone()).unwrap(),
            Begin::Fresh
        ));
        let mut manager = mgr();
        Arc::get_mut(&mut manager).unwrap().cleanup = Some(Arc::new(CleanupState {
            journal,
            inventory: VersionInventory::open(dir.path().join("versions.json")).unwrap(),
            revision: AtomicU64::new(0),
            snapshot_lock: Mutex::new(()),
            connection_epoch: AtomicU64::new(0),
            reconcile_lock: Mutex::new(()),
            reconcile_request_sequence: AtomicU64::new(0),
            scan_sequence: AtomicU64::new(0),
            applied_scan_sequence: AtomicU64::new(0),
            reconcile_overflow_sequence: AtomicU64::new(0),
            applied_reconcile_sequence: AtomicU64::new(0),
            reply_lane: Mutex::new(Arc::new(ReplyLane::default())),
            reconcile_slot: Mutex::new(ReconcileSlot::default()),
            scanner: Arc::new(|| Ok((Vec::new(), Vec::new()))),
            reply_hook: None,
        }));
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = manager.attach_upstream(tx);
        let _initial = rx.try_recv().unwrap();

        let ack = manager.handle_cleanup("duplicate".into(), attempt).unwrap();
        let ack = serde_json::to_value(ack).unwrap();
        assert_eq!(ack["type"], "ack");
        assert_eq!(ack["ok"], true);
        let report = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert_eq!(report["type"], "image_cleanup_state");
        assert_eq!(report["attempt_id"], "attempt");
        assert_eq!(report["state"], "removing");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn reconnect_is_not_held_by_a_full_old_inventory_reply_channel() {
        let dir = tempfile::tempdir().unwrap();
        let manager = cleanup_mgr(dir.path(), Arc::new(|| Ok((Vec::new(), Vec::new()))), None);
        let (tx, rx) = mpsc::channel(1);
        let _guard = manager.attach_upstream(tx); // initial snapshot fills channel
        assert!(manager
            .handle_inventory_reconcile("scan".into(), Vec::new())
            .is_none());
        let cleanup = manager.cleanup.as_ref().unwrap();
        let old_lane = cleanup.reply_lane.lock().unwrap().clone();
        let deadline = Instant::now() + Duration::from_secs(1);
        while old_lane.serial.try_lock().is_ok() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(old_lane.serial.try_lock().is_err());
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reconnect_manager = manager.clone();
        let reconnect = std::thread::spawn(move || {
            reconnect_manager.begin_connection();
            done_tx.send(()).unwrap();
        });
        let returned = done_rx.recv_timeout(Duration::from_secs(5));
        let (new_tx, mut new_rx) = mpsc::channel(2);
        let (attached_tx, attached_rx) = std::sync::mpsc::channel();
        let attach_manager = manager.clone();
        let attach = std::thread::spawn(move || {
            let _new_guard = attach_manager.attach_upstream(new_tx);
            attached_tx.send(()).unwrap();
        });
        let attached = attached_rx.recv_timeout(Duration::from_secs(5));
        drop(rx); // release any blocked sender before failing the assertion
        assert!(returned.is_ok());
        assert!(attached.is_ok(), "new connection waited on old reply lane");
        let initial = serde_json::to_value(new_rx.try_recv().unwrap()).unwrap();
        assert_eq!(initial["type"], "image_versions_state");
        assert_eq!(initial["inventory_revision"], "1");
        reconnect.join().unwrap();
        attach.join().unwrap();
    }

    #[test]
    fn ordinary_inventory_snapshot_retries_a_full_channel_without_blocking_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let manager = cleanup_mgr(dir.path(), Arc::new(|| Ok((Vec::new(), Vec::new()))), None);
        let (tx, mut rx) = mpsc::channel(1);
        let _guard = manager.attach_upstream(tx); // initial snapshot fills queue
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let emit_manager = manager.clone();
        let emit = std::thread::spawn(move || {
            emit_manager.emit_version_snapshot();
            emit_manager.emit_version_snapshot(); // coalesced while full
            done_tx.send(()).unwrap();
        });
        // 2 s is a hang detector, not a timing claim: a non-blocking call under CPU
        // contention must not read as a hang (#463). Same for the bounds below.
        let returned = done_rx.recv_timeout(Duration::from_secs(2));
        let identity = ImageIdentity {
            image_id: "steam".into(),
            version: "v1".into(),
            image_ref: "ghcr.io/x/steam:sha-1234567".into(),
        };
        manager
            .cleanup
            .as_ref()
            .unwrap()
            .inventory
            .remember(&identity)
            .unwrap();
        let initial = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert_eq!(initial["inventory_revision"], "1");
        assert!(returned.is_ok(), "full queue blocked ordinary dispatch");
        emit.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let retry = loop {
            if let Ok(msg) = rx.try_recv() {
                break serde_json::to_value(msg).unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "full queue lost inventory update"
            );
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(retry["inventory_revision"], "2");
        assert_eq!(retry["image_versions_complete"], false);
        assert_eq!(retry["image_versions"][0]["image_ref"], identity.image_ref);
        assert!(
            rx.try_recv().is_err(),
            "duplicate ordinary emits were not coalesced"
        );
    }

    #[test]
    fn stalled_reconcile_coalesces_many_commands_into_one_latest_followup_scan() {
        let dir = tempfile::tempdir().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let scanner = {
            let active = active.clone();
            let max_active = max_active.clone();
            let calls = calls.clone();
            move || {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                let call = calls.fetch_add(1, Ordering::SeqCst);
                let result = if call == 0 {
                    entered_tx.send(()).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                    (Vec::new(), Vec::new())
                } else {
                    (
                        vec![crate::runtime::DaemonImage {
                            id: "sha256:latest".into(),
                            refs: vec!["ghcr.io/x/steam:sha-0000020".into()],
                        }],
                        Vec::new(),
                    )
                };
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(result)
            }
        };
        let manager = cleanup_mgr(dir.path(), Arc::new(scanner), None);
        let (tx, mut rx) = mpsc::channel(64);
        let _guard = manager.attach_upstream(tx);
        let _initial = rx.try_recv().unwrap();
        let started = Instant::now();
        for i in 0..=20 {
            let identity = ImageIdentity {
                image_id: "steam".into(),
                version: format!("v{i}"),
                image_ref: format!("ghcr.io/x/steam:sha-{i:07}"),
            };
            assert!(manager
                .handle_inventory_reconcile(format!("request-{i}"), vec![identity])
                .is_none());
            if i == 0 {
                entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            }
        }
        // `scans_while_stalled` below is the real proof that the later calls coalesced;
        // this only catches a hang.
        let responsive = started.elapsed() < Duration::from_secs(2);
        let scans_while_stalled = calls.load(Ordering::SeqCst);
        release_tx.send(()).unwrap();
        assert!(responsive, "reconcile handler blocked on daemon scan");
        assert_eq!(scans_while_stalled, 1);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut replies = Vec::new();
        while replies.len() < 42 && Instant::now() < deadline {
            if let Ok(msg) = rx.try_recv() {
                replies.push(serde_json::to_value(msg).unwrap());
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(replies.len(), 42);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        for i in 0..=20 {
            assert_eq!(replies[2 * i]["type"], "ack");
            assert_eq!(replies[2 * i]["id"], format!("request-{i}"));
            assert_eq!(replies[2 * i]["ok"], true);
            assert_eq!(replies[2 * i + 1]["type"], "image_versions_state");
            assert_eq!(replies[2 * i + 1]["image_versions"][0]["version"], "v20");
            assert_eq!(replies[2 * i + 1]["image_versions"][0]["state"], "present");
        }
    }

    #[test]
    fn reconcile_pending_id_cap_refuses_excess_then_recovers_after_drain() {
        let dir = tempfile::tempdir().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let scanner = {
            let calls = calls.clone();
            move || {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    entered_tx.send(()).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                    Ok((Vec::new(), Vec::new()))
                } else {
                    Ok((
                        vec![crate::runtime::DaemonImage {
                            id: "sha256:managed".into(),
                            refs: vec!["ghcr.io/x/steam:sha-1234567".into()],
                        }],
                        Vec::new(),
                    ))
                }
            }
        };
        let manager = cleanup_mgr(dir.path(), Arc::new(scanner), None);
        let (tx, mut rx) = mpsc::channel(128);
        let _guard = manager.attach_upstream(tx);
        let _initial = rx.try_recv().unwrap();
        let identity = ImageIdentity {
            image_id: "steam".into(),
            version: "v1".into(),
            image_ref: "ghcr.io/x/steam:sha-1234567".into(),
        };
        assert!(manager
            .handle_inventory_reconcile("first".into(), vec![identity.clone()])
            .is_none());
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        for i in 1..MAX_PENDING_RECONCILE_IDS {
            assert!(manager
                .handle_inventory_reconcile(format!("queued-{i}"), vec![identity.clone()])
                .is_none());
        }
        let refusal = manager
            .handle_inventory_reconcile("overflow".into(), vec![identity.clone()])
            .unwrap();
        let refusal = serde_json::to_value(refusal).unwrap();
        assert_eq!(refusal["type"], "ack");
        assert_eq!(refusal["id"], "overflow");
        assert_eq!(refusal["ok"], false);
        assert_eq!(refusal["error"], "operation_busy");
        let incomplete = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert_eq!(incomplete["type"], "image_versions_state");
        assert_eq!(incomplete["image_versions_complete"], false);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut replies = Vec::new();
        while replies.len() < 2 * MAX_PENDING_RECONCILE_IDS && Instant::now() < deadline {
            if let Ok(msg) = rx.try_recv() {
                replies.push(serde_json::to_value(msg).unwrap());
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(replies.len(), 2 * MAX_PENDING_RECONCILE_IDS);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(replies
            .iter()
            .filter(|msg| msg["type"] == "ack")
            .all(|ack| ack["ok"] == true));
        assert!(replies
            .iter()
            .filter(|msg| msg["type"] == "image_versions_state")
            .all(|snapshot| snapshot["image_versions_complete"] == false));
        assert!(manager
            .handle_inventory_reconcile("recovery".into(), vec![identity])
            .is_none());
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut recovery = Vec::new();
        while recovery.len() < 2 && Instant::now() < deadline {
            if let Ok(msg) = rx.try_recv() {
                recovery.push(serde_json::to_value(msg).unwrap());
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(recovery.len(), 2);
        assert_eq!(recovery[0]["id"], "recovery");
        assert_eq!(recovery[1]["image_versions_complete"], true);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn reconnect_churn_drops_old_pending_batches_without_starting_extra_scans() {
        let dir = tempfile::tempdir().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let scanner = {
            let calls = calls.clone();
            move || {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    entered_tx.send(()).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                }
                Ok((Vec::new(), Vec::new()))
            }
        };
        let manager = cleanup_mgr(dir.path(), Arc::new(scanner), None);
        let (tx, mut old_rx) = mpsc::channel(8);
        let old_guard = manager.attach_upstream(tx);
        let _initial = old_rx.try_recv().unwrap();
        assert!(manager
            .handle_inventory_reconcile("old-active".into(), Vec::new())
            .is_none());
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(manager
            .handle_inventory_reconcile("old-pending".into(), Vec::new())
            .is_none());
        let mut guards = vec![old_guard];
        let mut old_receivers = vec![old_rx];
        let mut current_rx = None;
        for epoch in 0..4 {
            manager.begin_connection();
            let (tx, mut rx) = mpsc::channel(8);
            let guard = manager.attach_upstream(tx);
            let _initial = rx.try_recv().unwrap();
            assert!(manager
                .handle_inventory_reconcile(format!("current-{epoch}"), Vec::new())
                .is_none());
            guards.push(guard);
            if let Some(old) = current_rx.replace(rx) {
                old_receivers.push(old);
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        release_tx.send(()).unwrap();
        let mut current_rx = current_rx.unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut replies = Vec::new();
        while replies.len() < 2 && Instant::now() < deadline {
            if let Ok(msg) = current_rx.try_recv() {
                replies.push(serde_json::to_value(msg).unwrap());
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["id"], "current-3");
        assert_eq!(replies[1]["type"], "image_versions_state");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        for receiver in &mut old_receivers {
            assert!(receiver.try_recv().is_err(), "old epoch received a reply");
        }
        drop(guards);
    }

    #[test]
    fn overflow_during_completed_scan_cannot_publish_complete_replies() {
        let dir = tempfile::tempdir().unwrap();
        let (scan_entered_tx, scan_entered_rx) = std::sync::mpsc::channel();
        let (release_scan_tx, release_scan_rx) = std::sync::mpsc::channel();
        let release_scan_rx = Mutex::new(release_scan_rx);
        let (reply_entered_tx, reply_entered_rx) = std::sync::mpsc::channel();
        let (release_reply_tx, release_reply_rx) = std::sync::mpsc::channel();
        let release_reply_rx = Mutex::new(release_reply_rx);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let scanner = move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                scan_entered_tx.send(()).unwrap();
                release_scan_rx.lock().unwrap().recv().unwrap();
                Ok((Vec::new(), Vec::new()))
            } else {
                Ok((
                    vec![crate::runtime::DaemonImage {
                        id: "sha256:managed".into(),
                        refs: vec!["ghcr.io/x/steam:sha-1234567".into()],
                    }],
                    Vec::new(),
                ))
            }
        };
        let mut manager = mgr();
        Arc::get_mut(&mut manager).unwrap().cleanup = Some(Arc::new(CleanupState {
            journal: CleanupJournal::open(dir.path().join("cleanup.json")).unwrap(),
            inventory: VersionInventory::open(dir.path().join("versions.json")).unwrap(),
            revision: AtomicU64::new(0),
            snapshot_lock: Mutex::new(()),
            connection_epoch: AtomicU64::new(0),
            reconcile_lock: Mutex::new(()),
            reconcile_request_sequence: AtomicU64::new(0),
            scan_sequence: AtomicU64::new(0),
            applied_scan_sequence: AtomicU64::new(0),
            reconcile_overflow_sequence: AtomicU64::new(0),
            applied_reconcile_sequence: AtomicU64::new(0),
            reply_lane: Mutex::new(Arc::new(ReplyLane::default())),
            reconcile_slot: Mutex::new(ReconcileSlot::default()),
            scanner: Arc::new(scanner),
            reply_hook: Some(Arc::new(move |_| {
                reply_entered_tx.send(()).unwrap();
                release_reply_rx.lock().unwrap().recv().unwrap();
            })),
        }));
        let (tx, mut rx) = mpsc::channel(128);
        let _guard = manager.attach_upstream(tx);
        let _initial = rx.try_recv().unwrap();
        let identity = ImageIdentity {
            image_id: "steam".into(),
            version: "v1".into(),
            image_ref: "ghcr.io/x/steam:sha-1234567".into(),
        };
        assert!(manager
            .handle_inventory_reconcile("first".into(), vec![identity.clone()])
            .is_none());
        scan_entered_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        for i in 1..MAX_PENDING_RECONCILE_IDS {
            assert!(manager
                .handle_inventory_reconcile(format!("queued-{i}"), vec![identity.clone()])
                .is_none());
        }
        release_scan_tx.send(()).unwrap();
        reply_entered_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        let refusal = manager
            .handle_inventory_reconcile("overflow".into(), vec![identity])
            .unwrap();
        assert_eq!(serde_json::to_value(refusal).unwrap()["ok"], false);
        release_reply_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut snapshots = Vec::new();
        while snapshots.len() < MAX_PENDING_RECONCILE_IDS && Instant::now() < deadline {
            if let Ok(msg) = rx.try_recv() {
                let value = serde_json::to_value(msg).unwrap();
                if value["type"] == "image_versions_state" {
                    snapshots.push(value);
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(snapshots.len(), MAX_PENDING_RECONCILE_IDS);
        assert!(snapshots.iter().all(|snapshot| {
            snapshot["image_versions_complete"] == false
                && snapshot["image_versions"][0]["state"] == "unknown"
        }));
    }

    #[test]
    fn repeated_reconnects_cancel_old_full_socket_snapshot_waiters() {
        let dir = tempfile::tempdir().unwrap();
        let manager = cleanup_mgr(dir.path(), Arc::new(|| Ok((Vec::new(), Vec::new()))), None);
        let mut receivers = Vec::new();
        let mut guards = Vec::new();
        let mut cancelled = Vec::new();
        for round in 0..3 {
            let (tx, rx) = mpsc::channel(1);
            guards.push(manager.attach_upstream(tx));
            receivers.push(rx); // each initial snapshot fills its queue
            assert!(manager
                .handle_inventory_reconcile(format!("scan-{round}"), Vec::new())
                .is_none());
            let cleanup = manager.cleanup.as_ref().unwrap();
            let old_lane = cleanup.reply_lane.lock().unwrap().clone();
            let deadline = Instant::now() + Duration::from_secs(1);
            while old_lane.serial.try_lock().is_ok() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(old_lane.serial.try_lock().is_err());
            manager.emit_version_snapshot();
            manager.begin_connection();
            let deadline = Instant::now() + Duration::from_millis(100);
            while old_lane.ordinary_snapshot_pending.load(Ordering::SeqCst)
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(2));
            }
            cancelled.push(!old_lane.ordinary_snapshot_pending.load(Ordering::SeqCst));
        }
        drop(receivers); // release blocked reconcile senders before assertion
        drop(guards);
        assert!(cancelled.iter().all(|cancelled| *cancelled));
    }

    #[test]
    fn overlapping_reconcile_replies_follow_inventory_revision_order() {
        let dir = tempfile::tempdir().unwrap();
        let (reply_entered_tx, reply_entered_rx) = std::sync::mpsc::channel();
        let (release_reply_tx, release_reply_rx) = std::sync::mpsc::channel();
        let release_reply_rx = Mutex::new(release_reply_rx);
        let scans = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_scans = scans.clone();
        let mut manager = mgr();
        Arc::get_mut(&mut manager).unwrap().cleanup = Some(Arc::new(CleanupState {
            journal: CleanupJournal::open(dir.path().join("cleanup.json")).unwrap(),
            inventory: VersionInventory::open(dir.path().join("versions.json")).unwrap(),
            revision: AtomicU64::new(0),
            snapshot_lock: Mutex::new(()),
            connection_epoch: AtomicU64::new(0),
            reconcile_lock: Mutex::new(()),
            reconcile_request_sequence: AtomicU64::new(0),
            scan_sequence: AtomicU64::new(0),
            applied_scan_sequence: AtomicU64::new(0),
            reconcile_overflow_sequence: AtomicU64::new(0),
            applied_reconcile_sequence: AtomicU64::new(0),
            reply_lane: Mutex::new(Arc::new(ReplyLane::default())),
            reconcile_slot: Mutex::new(ReconcileSlot::default()),
            scanner: Arc::new(move || {
                observed_scans.fetch_add(1, Ordering::SeqCst);
                Ok((Vec::new(), Vec::new()))
            }),
            reply_hook: Some(Arc::new(move |revision| {
                if revision == 2 {
                    reply_entered_tx.send(()).unwrap();
                    release_reply_rx.lock().unwrap().recv().unwrap();
                }
            })),
        }));
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = manager.attach_upstream(tx);
        let _initial = rx.try_recv().unwrap();
        assert!(manager
            .handle_inventory_reconcile("first".into(), Vec::new())
            .is_none());
        reply_entered_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert!(manager
            .handle_inventory_reconcile("second".into(), Vec::new())
            .is_none());
        assert_eq!(scans.load(Ordering::SeqCst), 1);
        let (emit_done_tx, emit_done_rx) = std::sync::mpsc::channel();
        let emit_manager = manager.clone();
        let emit = std::thread::spawn(move || {
            emit_manager.emit_version_snapshot();
            emit_done_tx.send(()).unwrap();
        });
        let emit_returned = emit_done_rx.recv_timeout(Duration::from_secs(2));
        let mut premature = Vec::new();
        let probe_deadline = Instant::now() + Duration::from_millis(100);
        while Instant::now() < probe_deadline {
            if let Ok(msg) = rx.try_recv() {
                premature.push(serde_json::to_value(msg).unwrap());
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        release_reply_tx.send(()).unwrap();
        assert!(
            emit_returned.is_ok(),
            "ordinary emit blocked connection dispatch"
        );
        emit.join().unwrap();
        assert!(
            premature.is_empty(),
            "later revision overtook blocked reply"
        );
        let mut messages = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        while messages.len() < 5 && Instant::now() < deadline {
            if let Ok(msg) = rx.try_recv() {
                messages.push(serde_json::to_value(msg).unwrap());
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(messages.len(), 5);
        assert_eq!(scans.load(Ordering::SeqCst), 2);
        assert_eq!(messages[0]["id"], "first");
        assert_eq!(messages[1]["inventory_revision"], "2");
        let revisions: Vec<_> = messages
            .iter()
            .filter(|msg| msg["type"] == "image_versions_state")
            .map(|msg| msg["inventory_revision"].as_str().unwrap())
            .collect();
        assert_eq!(revisions, ["2", "3", "4"]);
        let second_ack = messages
            .iter()
            .position(|msg| msg["type"] == "ack" && msg["id"] == "second")
            .unwrap();
        assert_eq!(messages[second_ack + 1]["type"], "image_versions_state");
    }

    #[test]
    fn older_overlapping_scan_cannot_replace_newer_verified_inventory() {
        let dir = tempfile::tempdir().unwrap();
        let image_ref = "ghcr.io/x/steam:sha-1234567";
        let identity = ImageIdentity {
            image_id: "steam".into(),
            version: "v1".into(),
            image_ref: image_ref.into(),
        };
        let (first_entered_tx, first_entered_rx) = std::sync::mpsc::channel();
        let (release_first_tx, release_first_rx) = std::sync::mpsc::channel();
        let release_first_rx = Mutex::new(release_first_rx);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let scanner = move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                first_entered_tx.send(()).unwrap();
                release_first_rx.lock().unwrap().recv().unwrap();
                Ok((Vec::new(), Vec::new()))
            } else {
                Ok((
                    vec![crate::runtime::DaemonImage {
                        id: "sha256:newer".into(),
                        refs: vec![image_ref.into()],
                    }],
                    Vec::new(),
                ))
            }
        };
        let manager = cleanup_mgr(dir.path(), Arc::new(scanner), None);
        let (tx, mut rx) = mpsc::channel(8);
        let guard = manager.attach_upstream(tx);
        let _initial = rx.try_recv().unwrap();
        assert!(manager
            .handle_inventory_reconcile("first".into(), vec![identity.clone()])
            .is_none());
        first_entered_rx.recv().unwrap();
        assert!(manager
            .handle_inventory_reconcile("second".into(), vec![identity])
            .is_none());
        // Both queued batches own clones of `tx`, so dropping the upstream guard makes channel
        // close an exact completion barrier when the reconcile worker exits.
        drop(guard);
        release_first_tx.send(()).unwrap();
        let mut messages = Vec::new();
        while let Some(msg) = rx.blocking_recv() {
            messages.push(serde_json::to_value(msg).unwrap());
        }
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["id"], "first");
        assert_eq!(messages[0]["ok"], true);
        assert_eq!(messages[1]["image_versions"][0]["state"], "present");
        assert_eq!(messages[2]["id"], "second");
        assert_eq!(messages[2]["ok"], true);
        assert_eq!(messages[3]["image_versions"][0]["state"], "present");
        assert_eq!(messages[1]["inventory_revision"], "2");
        assert_eq!(messages[3]["inventory_revision"], "3");
        let (complete, entries) = manager.version_snapshot();
        assert!(complete);
        assert_eq!(entries[0].state, "present");
    }

    #[test]
    fn old_refresh_cannot_restore_authority_after_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let scanner = move || {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            if call == 1 {
                entered_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
            Ok((
                if call == 1 {
                    Vec::new()
                } else {
                    vec![crate::runtime::DaemonImage {
                        id: "sha256:managed".into(),
                        refs: vec!["ghcr.io/x/steam:sha-1234567".into()],
                    }]
                },
                Vec::new(),
            ))
        };
        let manager = cleanup_mgr(dir.path(), Arc::new(scanner), None);
        let (old_tx, mut old_rx) = mpsc::channel(8);
        let old_guard = manager.attach_upstream(old_tx);
        old_rx.try_recv().unwrap();
        let identity = ImageIdentity {
            image_id: "steam".into(),
            version: "v1".into(),
            image_ref: "ghcr.io/x/steam:sha-1234567".into(),
        };
        manager.handle_inventory_reconcile("first".into(), vec![identity.clone()]);
        let first_ack = serde_json::to_value(old_rx.blocking_recv().unwrap()).unwrap();
        assert_eq!(first_ack["type"], "ack");
        assert_eq!(first_ack["id"], "first");
        let first_state = serde_json::to_value(old_rx.blocking_recv().unwrap()).unwrap();
        assert_eq!(first_state["type"], "image_versions_state");
        assert_eq!(first_state["image_versions_complete"], true);
        assert!(manager.version_snapshot().0);
        let refresh_manager = manager.clone();
        let refresh = std::thread::spawn(move || refresh_manager.refresh_version_inventory());
        entered_rx.recv().unwrap();
        manager.begin_connection();
        let (new_tx, mut new_rx) = mpsc::channel(8);
        let new_guard = manager.attach_upstream(new_tx);
        let first = serde_json::to_value(new_rx.blocking_recv().unwrap()).unwrap();
        assert_eq!(first["image_versions_complete"], false);
        assert!(!manager.version_snapshot().0);
        manager.handle_inventory_reconcile("new-epoch".into(), vec![identity]);
        let new_ack = serde_json::to_value(new_rx.blocking_recv().unwrap()).unwrap();
        assert_eq!(new_ack["type"], "ack");
        assert_eq!(new_ack["id"], "new-epoch");
        let new_state = serde_json::to_value(new_rx.blocking_recv().unwrap()).unwrap();
        assert_eq!(new_state["type"], "image_versions_state");
        assert_eq!(new_state["image_versions_complete"], true);
        assert!(manager.version_snapshot().0);
        release_tx.send(()).unwrap();
        refresh.join().unwrap();
        let (complete, versions) = manager.version_snapshot();
        assert!(complete);
        assert_eq!(versions[0].state, "present");
        assert!(
            new_rx.try_recv().is_err(),
            "stale refresh emitted a snapshot on the new connection"
        );
        drop(new_guard);
        drop(old_guard);
    }

    #[test]
    fn older_refresh_cannot_replace_newer_scan_on_same_connection() {
        let dir = tempfile::tempdir().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let scanner = move || {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                entered_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
            Ok((
                if call == 0 {
                    Vec::new()
                } else {
                    vec![crate::runtime::DaemonImage {
                        id: "sha256:managed".into(),
                        refs: vec!["ghcr.io/x/steam:sha-1234567".into()],
                    }]
                },
                Vec::new(),
            ))
        };
        let manager = cleanup_mgr(dir.path(), Arc::new(scanner), None);
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = manager.attach_upstream(tx);
        rx.try_recv().unwrap();
        let refresh_manager = manager.clone();
        let refresh = std::thread::spawn(move || refresh_manager.refresh_version_inventory());
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        manager.handle_inventory_reconcile(
            "current".into(),
            vec![ImageIdentity {
                image_id: "steam".into(),
                version: "v1".into(),
                image_ref: "ghcr.io/x/steam:sha-1234567".into(),
            }],
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        while !manager.version_snapshot().0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(manager.version_snapshot().0);
        release_tx.send(()).unwrap();
        refresh.join().unwrap();
        let (complete, versions) = manager.version_snapshot();
        assert!(complete);
        assert_eq!(versions[0].state, "present");
    }

    #[test]
    fn repeated_refreshes_cannot_starve_accepted_reconcile_reply() {
        let dir = tempfile::tempdir().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let scanner = move || {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            if call.is_multiple_of(2) {
                entered_tx.send(call).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
            Ok((Vec::new(), Vec::new()))
        };
        let manager = cleanup_mgr(dir.path(), Arc::new(scanner), None);
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = manager.attach_upstream(tx);
        rx.try_recv().unwrap();
        // Model a connection that previously received authoritative identities.
        manager
            .cleanup
            .as_ref()
            .unwrap()
            .inventory
            .mark_authority_received();
        assert!(manager
            .handle_inventory_reconcile("accepted".into(), Vec::new())
            .is_none());
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(1)).unwrap(), 0);
        manager.refresh_version_inventory();
        rx.try_recv().unwrap();
        release_tx.send(()).unwrap();
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(1)).unwrap(), 2);
        manager.refresh_version_inventory();
        rx.try_recv().unwrap();
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_millis(200);
        let mut replies = Vec::new();
        while replies.len() < 2 && Instant::now() < deadline {
            if let Ok(message) = rx.try_recv() {
                let value = serde_json::to_value(message).unwrap();
                if value["type"] == "ack" || value["type"] == "image_versions_state" {
                    replies.push(value);
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        // An old implementation starts a third scan and waits indefinitely.
        // Unblock it before asserting, so a red test does not strand a worker.
        release_tx.send(()).unwrap();
        assert_eq!(replies.len(), 2, "accepted reconcile never replied");
        assert_eq!(replies[0]["id"], "accepted");
        assert_eq!(replies[1]["image_versions_complete"], false);
        let deadline = Instant::now() + Duration::from_secs(1);
        while manager
            .cleanup
            .as_ref()
            .unwrap()
            .reconcile_slot
            .lock()
            .unwrap()
            .running
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            !manager
                .cleanup
                .as_ref()
                .unwrap()
                .reconcile_slot
                .lock()
                .unwrap()
                .running
        );
        manager.refresh_version_inventory();
        assert!(!manager.version_snapshot().0);
    }

    #[test]
    fn reconcile_reply_uses_latest_revoked_inventory() {
        let dir = tempfile::tempdir().unwrap();
        let owner: Arc<Mutex<Weak<ImageManager>>> = Arc::new(Mutex::new(Weak::new()));
        let hook_owner = owner.clone();
        let manager = cleanup_mgr(
            dir.path(),
            Arc::new(|| Ok((Vec::new(), Vec::new()))),
            Some(Arc::new(move |_| {
                if let Some(manager) = hook_owner.lock().unwrap().upgrade() {
                    manager.cleanup.as_ref().unwrap().inventory.revoke();
                }
            })),
        );
        *owner.lock().unwrap() = Arc::downgrade(&manager);
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = manager.attach_upstream(tx);
        rx.try_recv().unwrap();
        // State changes after scanning but before its ack/snapshot pair is sent.
        manager.handle_inventory_reconcile("scan".into(), Vec::new());
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut messages = Vec::new();
        while messages.len() < 2 && Instant::now() < deadline {
            if let Ok(message) = rx.try_recv() {
                messages.push(serde_json::to_value(message).unwrap());
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["type"], "ack");
        assert_eq!(messages[1]["image_versions_complete"], false);
    }

    #[test]
    fn attaching_sender_waits_for_revision_lane_before_publication() {
        let dir = tempfile::tempdir().unwrap();
        let manager = cleanup_mgr(dir.path(), Arc::new(|| Ok((Vec::new(), Vec::new()))), None);
        let cleanup = manager.cleanup.as_ref().unwrap();
        let lane = cleanup.reply_lane.lock().unwrap().clone();
        let held = lane.serial.lock().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let attaching = manager.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            attaching.attach_upstream(tx)
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        // While reply serialization is occupied, a new connection must not
        // observe any old-epoch revision. The sender remains unpublished.
        std::thread::sleep(Duration::from_millis(20));
        assert!(manager.upstream.read().unwrap().is_none());
        drop(held);
        let guard = thread.join().unwrap();
        let first = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert_eq!(first["inventory_revision"], "1");
        drop(guard);
    }

    fn ensure(version: &str, registry_ref: &str) -> ImageOp {
        ImageOp::Ensure {
            version: version.to_string(),
            registry_ref: registry_ref.to_string(),
        }
    }

    const REF1: &str = "ghcr.io/x/steam:sha-abc1234";
    const REF2: &str = "ghcr.io/x/steam:sha-def5678";

    fn ready(version: &str) -> ImageRecord {
        ImageRecord {
            registry_ref: REF1.to_string(),
            version: version.to_string(),
            state: ImageState::Ready,
            progress_pct: 100,
            bytes: 123,
            error: String::new(),
            staged: None,
        }
    }

    fn failed(version: &str) -> ImageRecord {
        ImageRecord {
            state: ImageState::Failed,
            error: "insufficient disk".to_string(),
            ..ready(version)
        }
    }

    // pure decision logic: ensure

    #[test]
    fn no_record_nothing_running_starts_a_pull() {
        assert_eq!(
            decide_ensure(None, None, None, "v1", REF1),
            OpDecision::Start(ensure("v1", REF1))
        );
    }

    #[test]
    fn ready_at_the_requested_version_is_idempotent() {
        let rec = ready("v1");
        assert_eq!(
            decide_ensure(Some(&rec), None, None, "v1", REF1),
            OpDecision::ReAck
        );
    }

    #[test]
    fn ready_at_a_different_version_starts_a_new_pull() {
        let rec = ready("v1");
        assert_eq!(
            decide_ensure(Some(&rec), None, None, "v2", REF2),
            OpDecision::Start(ensure("v2", REF2))
        );
    }

    #[test]
    fn the_same_ensure_already_running_is_idempotent() {
        let running = ensure("v1", REF1);
        assert_eq!(
            decide_ensure(None, Some(&running), None, "v1", REF1),
            OpDecision::ReAck
        );
    }

    #[test]
    fn a_different_version_behind_a_running_pull_queues_instead_of_starting_a_second_pull() {
        let running = ensure("v1", REF1);
        assert_eq!(
            decide_ensure(None, Some(&running), None, "v2", REF2),
            OpDecision::Queue(ensure("v2", REF2))
        );
    }

    #[test]
    fn a_newer_pending_ensure_replaces_an_older_one() {
        let running = ensure("v1", REF1);
        let pending = ensure("v2", REF2);
        assert_eq!(
            decide_ensure(None, Some(&running), Some(&pending), "v3", REF1),
            OpDecision::Queue(ensure("v3", REF1))
        );
        assert_eq!(
            decide_ensure(None, Some(&running), Some(&pending), "v2", REF2),
            OpDecision::ReAck
        );
    }

    #[test]
    fn an_ensure_behind_a_running_remove_queues() {
        assert_eq!(
            decide_ensure(None, Some(&ImageOp::Remove), None, "v1", REF1),
            OpDecision::Queue(ensure("v1", REF1))
        );
    }

    #[test]
    fn a_prior_failure_at_the_same_version_is_retried_not_deduped() {
        let rec = failed("v1");
        assert_eq!(
            decide_ensure(Some(&rec), None, None, "v1", REF1),
            OpDecision::Start(ensure("v1", REF1))
        );
    }

    // pure decision logic: remove

    #[test]
    fn remove_of_an_unknown_id_is_absent_with_no_record() {
        assert_eq!(decide_remove(None, None, None), OpDecision::AbsentUnknown);
    }

    #[test]
    fn remove_of_a_known_idle_image_starts() {
        let rec = ready("v1");
        assert_eq!(
            decide_remove(Some(&rec), None, None),
            OpDecision::Start(ImageOp::Remove)
        );
    }

    #[test]
    fn remove_behind_an_in_flight_ensure_queues_rather_than_racing_it() {
        let rec = ready("v1");
        let running = ensure("v2", REF2);
        assert_eq!(
            decide_remove(Some(&rec), Some(&running), None),
            OpDecision::Queue(ImageOp::Remove)
        );
    }

    #[test]
    fn a_second_remove_behind_a_running_remove_is_idempotent() {
        let rec = ready("v1");
        assert_eq!(
            decide_remove(Some(&rec), Some(&ImageOp::Remove), None),
            OpDecision::ReAck
        );
        let running = ensure("v2", REF2);
        assert_eq!(
            decide_remove(Some(&rec), Some(&running), Some(&ImageOp::Remove)),
            OpDecision::ReAck
        );
    }

    // obsolete-worker guard

    #[test]
    fn only_the_worker_owning_the_current_generation_may_commit() {
        assert!(should_commit(Some(7), 7));
        assert!(!should_commit(Some(8), 7)); // slot promoted to a newer op
        assert!(!should_commit(None, 7)); // slot cleared
    }

    #[test]
    fn a_superseded_worker_cannot_overwrite_newer_record_state() {
        let mut records = BTreeMap::new();
        records.insert("steam".to_string(), ready("v2"));
        let m = mgr_with(records);
        m.ops.lock().unwrap().insert(
            "steam".to_string(),
            OpSlot {
                running: ensure("v2", REF2),
                generation: 9,
                pending: None,
            },
        );
        // A superseded worker (generation 3) tries to fail the record.
        m.commit("steam", 3, |rec| rec.mark_failed("stale failure"));
        let records = m.records.lock().unwrap();
        assert_eq!(records["steam"].state, ImageState::Ready);
        assert!(records["steam"].error.is_empty());
    }

    // serialization bookkeeping (no threads, no docker)

    /// #675. `configured()` is process-wide, so the engine is faked in a child process
    /// (running `test`, `mode` in `QUASAR_IMAGES_ENGINE_CHILD`) pointed at a socket this
    /// process serves: `/version`, then `image` (after `delay`) for every other request:
    /// 404, 500, or never answered. Returns how many such requests the child made.
    pub(crate) fn run_against_fake_engine(
        test: &str,
        mode: &str,
        image: Option<(u16, &str)>,
        delay: Duration,
    ) -> usize {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let no_context = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env("QUASAR_IMAGES_ENGINE_CHILD", mode)
            .env("DOCKER_HOST", format!("unix://{}", socket.display()))
            .env("DOCKER_CONFIG", no_context.path())
            .env_remove("CONTAINER_HOST")
            .env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_TLS")
            .env_remove("DOCKER_TLS_VERIFY")
            .env_remove("DOCKER_API_VERSION")
            .spawn()
            .unwrap();
        let (give_up, mut inspects, mut held) = (Instant::now(), 0, Vec::new());
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if give_up.elapsed() > Duration::from_secs(60) {
                let _ = child.kill();
                panic!("child did not finish");
            }
            let Ok((mut conn, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            conn.set_nonblocking(false).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                conn.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let request = String::from_utf8_lossy(&request);
            let (code, body) = if request.contains("/version") {
                (
                    200,
                    r#"{"Platform":{"Name":"Docker Engine - Community"},"Version":"28.0.0","ApiVersion":"1.48","MinAPIVersion":"1.24"}"#,
                )
            } else {
                inspects += 1;
                match image {
                    // A ref containing "hang" is accepted and never answered, whatever `image` says.
                    Some(reply) if !request.contains("hang") => reply,
                    _ => {
                        held.push(conn);
                        continue;
                    }
                }
            };
            // Answered on its own thread, so a delay holds the client's slot without
            // serialising the other requests.
            let body = body.to_owned();
            std::thread::spawn(move || {
                std::thread::sleep(if code == 200 { Duration::ZERO } else { delay });
                let _ = write!(conn, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            });
        };
        assert!(status.success());
        inspects
    }

    pub(crate) fn engine_child_mode() -> Option<String> {
        std::env::var("QUASAR_IMAGES_ENGINE_CHILD").ok()
    }

    fn ready_manager() -> Arc<ImageManager> {
        let m = ImageManager::empty_for_test();
        m.set_ready_for_test("steam", REF1, "v1");
        m
    }

    #[test]
    fn ensure_of_a_ready_image_the_engine_lost_takes_the_pull_path() {
        const THIS: &str =
            "images::tests::ensure_of_a_ready_image_the_engine_lost_takes_the_pull_path";
        if engine_child_mode().is_some() {
            let m = ready_manager();
            assert!(
                m.demote_ready_if_gone("steam", REF1, REF1, "v1"),
                "a lost tag must start a pull"
            );
            assert_eq!(
                m.records.lock().unwrap()["steam"].state,
                ImageState::Pulling
            );
            return;
        }
        let reply = Some((404, r#"{"message":"No such image"}"#));
        assert_eq!(
            run_against_fake_engine(THIS, "lost", reply, Duration::ZERO),
            1
        );
    }

    /// End to end through `handle_ensure`: acked as ready, then the background check
    /// finds the tag gone and a worker runs the normal pull op to its end (the fake
    /// engine fails it): the record leaves `ready`, the op slot empties, and the engine
    /// saw the inspect and then the pull.
    #[test]
    fn a_lost_tag_found_after_the_ack_starts_a_pull() {
        const THIS: &str = "images::tests::a_lost_tag_found_after_the_ack_starts_a_pull";
        if engine_child_mode().is_some() {
            let m = ready_manager();
            match m.handle_ensure("e".into(), "steam".into(), REF1.into(), "v1".into()) {
                AgentMsg::Ack { ok, .. } => assert!(ok),
                other => panic!("expected Ack, got {other:?}"),
            }
            let give_up = Instant::now();
            while m.records.lock().unwrap()["steam"].state == ImageState::Ready {
                assert!(give_up.elapsed() < Duration::from_secs(10), "still ready");
                std::thread::sleep(Duration::from_millis(20));
            }
            while m.ops.lock().unwrap().contains_key("steam") {
                assert!(
                    give_up.elapsed() < Duration::from_secs(10),
                    "no worker ran the op"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            return;
        }
        let reply = Some((404, r#"{"message":"No such image"}"#));
        let served = run_against_fake_engine(THIS, "e2e", reply, Duration::ZERO);
        assert!(served >= 2, "inspect, then a pull: {served}");
    }

    /// More ready images (8) than the engine client has slots (4), against an engine that
    /// answers 404 after a short delay: the surplus gets `Busy` and must retry, not give
    /// up, and each re-pull a 404 starts must reach the engine rather than fail `Busy`
    /// against the sibling checks still retrying. A pull that reached the engine ends in
    /// the engine's own error (the fake 404s the pull too), never "runtime busy".
    #[test]
    fn a_burst_of_more_ready_images_than_engine_slots_is_all_repulled() {
        const THIS: &str =
            "images::tests::a_burst_of_more_ready_images_than_engine_slots_is_all_repulled";
        const IDS: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];
        if engine_child_mode().is_some() {
            let m = ImageManager::empty_for_test();
            for id in IDS {
                m.set_ready_for_test(id, REF1, "v1");
            }
            for id in IDS {
                m.handle_ensure("e".into(), id.into(), REF1.into(), "v1".into());
            }
            let give_up = Instant::now();
            while IDS.iter().any(|id| {
                m.records.lock().unwrap()[*id].state != ImageState::Failed
                    || m.ops.lock().unwrap().contains_key(*id)
            }) {
                assert!(
                    give_up.elapsed() < Duration::from_secs(60),
                    "an image was not inspected and pulled"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            for id in IDS {
                let error = m.records.lock().unwrap()[id].error.clone();
                assert_ne!(
                    error,
                    errors::map_runtime_error(crate::runtime::ErrorKind::Busy.into()),
                    "{id}"
                );
            }
            return;
        }
        let reply = Some((404, r#"{"message":"No such image"}"#));
        let served = run_against_fake_engine(THIS, "slots", reply, Duration::from_millis(300));
        assert!(served >= 2 * IDS.len(), "{served}");
    }

    /// A pull refused an engine slot (`Busy`) waits for one rather than ending `failed`:
    /// with all four slots held by unanswered inspects (released after 1 s) the pull still
    /// reaches the engine.
    #[test]
    fn a_pull_refused_a_slot_waits_for_one_instead_of_failing_busy() {
        const THIS: &str =
            "images::tests::a_pull_refused_a_slot_waits_for_one_instead_of_failing_busy";
        if engine_child_mode().is_some() {
            let runtime = crate::runtime::configured().unwrap();
            let _held: Vec<_> = (0..4)
                .map(|i| {
                    runtime
                        .image_present_within(format!("ghcr.io/x/hang:{i}"), Duration::from_secs(1))
                })
                .collect();
            let m = ImageManager::empty_for_test();
            m.ops.lock().unwrap().insert(
                "steam".into(),
                OpSlot {
                    running: ensure("v1", REF1),
                    generation: 1,
                    pending: None,
                },
            );
            let error = m.pull_with_progress("steam", 1, REF1).unwrap_err();
            assert_ne!(
                error,
                errors::map_runtime_error(crate::runtime::ErrorKind::Busy.into())
            );
            return;
        }
        let reply = Some((404, r#"{"message":"No such image"}"#));
        let served = run_against_fake_engine(THIS, "pull-busy", reply, Duration::ZERO);
        assert!(served >= 6, "four held inspects, then the pull: {served}");
    }

    /// #691: all four slots held by inspects that never get an answer (5 s budget each): the
    /// client frees them after its hold, and a pull reaches the engine instead of ending
    /// `failed` "runtime busy", which the control plane counts as an attempt.
    #[test]
    fn a_pull_behind_a_hung_inspect_wave_reaches_the_engine() {
        const THIS: &str = "images::tests::a_pull_behind_a_hung_inspect_wave_reaches_the_engine";
        if engine_child_mode().is_some() {
            let runtime = crate::runtime::configured().unwrap();
            let _held: Vec<_> = (0..4)
                .map(|i| {
                    runtime.image_present_within(
                        format!("ghcr.io/x/hang:{i}"),
                        crate::runtime::ENGINE_INSPECTION_BUDGET,
                    )
                })
                .collect();
            let m = ImageManager::empty_for_test();
            m.ops.lock().unwrap().insert(
                "steam".into(),
                OpSlot {
                    running: ensure("v1", REF1),
                    generation: 1,
                    pending: None,
                },
            );
            let error = m.pull_with_progress("steam", 1, REF1).unwrap_err();
            assert_ne!(
                error,
                errors::map_runtime_error(crate::runtime::ErrorKind::Busy.into())
            );
            return;
        }
        let reply = Some((404, r#"{"message":"No such image"}"#));
        let served = run_against_fake_engine(THIS, "pull-wave", reply, Duration::ZERO);
        assert!(served >= 6, "four held inspects, then the pull: {served}");
    }

    /// #691: a remove refused a slot asks again instead of leaving the image on the daemon.
    #[test]
    fn a_remove_refused_a_slot_waits_for_one() {
        const THIS: &str = "images::tests::a_remove_refused_a_slot_waits_for_one";
        if engine_child_mode().is_some() {
            let runtime = crate::runtime::configured().unwrap();
            let _held: Vec<_> = (0..4)
                .map(|i| {
                    runtime
                        .image_present_within(format!("ghcr.io/x/hang:{i}"), Duration::from_secs(1))
                })
                .collect();
            let m = ready_manager();
            m.ops.lock().unwrap().insert(
                "steam".into(),
                OpSlot {
                    running: ImageOp::Remove,
                    generation: 1,
                    pending: None,
                },
            );
            m.run_remove("steam", 1);
            assert_eq!(m.records.lock().unwrap()["steam"].state, ImageState::Absent);
            return;
        }
        let reply = Some((404, r#"{"message":"No such image"}"#));
        let served = run_against_fake_engine(THIS, "remove-busy", reply, Duration::ZERO);
        assert!(served >= 5, "four held inspects, then the remove: {served}");
    }

    /// #691: a build refused a slot asks again instead of ending `failed` "runtime busy", which
    /// the control plane counts as an attempt although no engine was reached.
    #[test]
    fn a_build_refused_a_slot_waits_for_one() {
        const THIS: &str = "images::tests::a_build_refused_a_slot_waits_for_one";
        if engine_child_mode().is_some() {
            let runtime = crate::runtime::configured().unwrap();
            let _held: Vec<_> = (0..4)
                .map(|i| {
                    runtime
                        .image_present_within(format!("ghcr.io/x/hang:{i}"), Duration::from_secs(1))
                })
                .collect();
            let context = tempfile::tempdir().unwrap();
            std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").unwrap();
            let m = ImageManager::empty_for_test();
            m.ops.lock().unwrap().insert(
                "steam".into(),
                OpSlot {
                    running: ImageOp::Build {
                        version: "v1".into(),
                        local_tag: "quasar/steam:test".into(),
                        context_url: String::new(),
                        context_subdir: String::new(),
                        dockerfile: "Dockerfile".into(),
                        build_args: BTreeMap::new(),
                    },
                    generation: 1,
                    pending: None,
                },
            );
            let request = crate::runtime::BuildRequest {
                tag: "quasar/steam:test".into(),
                context_dir: context.path().to_path_buf(),
                dockerfile: "Dockerfile".into(),
                build_args: BTreeMap::new(),
            };
            let outcome = m.build_with_progress(
                "steam",
                1,
                request,
                Instant::now() + Duration::from_secs(30),
            );
            assert_ne!(
                outcome,
                Err(errors::map_runtime_error(
                    crate::runtime::ErrorKind::Busy.into()
                ))
            );
            return;
        }
        let reply = Some((404, r#"{"message":"No such image"}"#));
        let served = run_against_fake_engine(THIS, "build-busy", reply, Duration::ZERO);
        assert!(served >= 4, "four held inspects, then the build: {served}");
    }

    /// #691: the `absent` of a demotion with the op map full is retried on the heartbeat
    /// when the first send is dropped, so the control plane does not keep `ready`.
    #[test]
    fn a_dropped_absent_from_a_demotion_is_delivered_later() {
        let m = ready_manager();
        let (tx, mut rx) = mpsc::channel(1);
        let _guard = m.attach_upstream(tx.clone());
        while rx.try_recv().is_ok() {}
        tx.try_send(ack("filler".into(), true, None)).unwrap();
        for i in 0..MAX_CONCURRENT_OPS {
            m.ops.lock().unwrap().insert(
                format!("other{i}"),
                OpSlot {
                    running: ensure("v1", REF2),
                    generation: 1,
                    pending: None,
                },
            );
        }
        assert!(!m.plan_ensure_demoting("steam", REF1, "v1", Some(REF1)));
        while rx.try_recv().is_ok() {}
        m.flush_terminal_states();
        match rx.try_recv() {
            Ok(AgentMsg::ImageState { state, .. }) => assert_eq!(state, "absent"),
            other => panic!("expected the absent state, got {other:?}"),
        }
    }

    /// A first pull (no `registry_ref` yet) waiting out `Busy` with all four engine slots held
    /// is replaced by a remove queued meanwhile. Driven through the worker: no
    /// `ensure_image` reaches the engine, no `failed` state is emitted or committed, and
    /// the record ends `absent`.
    #[test]
    fn a_queued_remove_supersedes_a_pull_waiting_out_busy_without_a_failed_state() {
        const THIS: &str =
            "images::tests::a_queued_remove_supersedes_a_pull_waiting_out_busy_without_a_failed_state";
        if engine_child_mode().is_some() {
            let runtime = crate::runtime::configured().unwrap();
            let _held: Vec<_> = (0..4)
                .map(|i| {
                    runtime.image_present_within(
                        format!("ghcr.io/x/hang:{i}"),
                        crate::runtime::ENGINE_INSPECTION_BUDGET,
                    )
                })
                .collect();
            let m = ImageManager::empty_for_test();
            let (tx, mut rx) = mpsc::channel(64);
            let _guard = m.attach_upstream(tx);
            match m.handle_ensure("e".into(), "steam".into(), REF1.into(), "v1".into()) {
                AgentMsg::Ack { ok, .. } => assert!(ok),
                other => panic!("expected Ack, got {other:?}"),
            }
            std::thread::sleep(Duration::from_millis(300));
            m.handle_remove("r".into(), "steam".into());
            let give_up = Instant::now();
            while m.ops.lock().unwrap().contains_key("steam") {
                assert!(
                    give_up.elapsed() < Duration::from_secs(10),
                    "worker never finished"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(m.records.lock().unwrap()["steam"].state, ImageState::Absent);
            let mut states = Vec::new();
            while let Ok(msg) = rx.try_recv() {
                if let AgentMsg::ImageState { state, .. } = msg {
                    states.push(state);
                }
            }
            assert!(!states.iter().any(|s| s == "failed"), "{states:?}");
            assert_eq!(
                states.last().map(String::as_str),
                Some("absent"),
                "{states:?}"
            );
            return;
        }
        let reply = Some((404, r#"{"message":"No such image"}"#));
        let served = run_against_fake_engine(THIS, "superseded", reply, Duration::ZERO);
        assert_eq!(served, 4, "only the held inspects reach the engine");
    }

    /// A repeated ensure for an image whose check is already running spawns no second
    /// inspect.
    #[test]
    fn a_repeated_ready_ensure_runs_one_check() {
        const THIS: &str = "images::tests::a_repeated_ready_ensure_runs_one_check";
        if engine_child_mode().is_some() {
            let m = ready_manager();
            for _ in 0..3 {
                m.handle_ensure("e".into(), "steam".into(), REF1.into(), "v1".into());
            }
            std::thread::sleep(Duration::from_millis(500));
            return;
        }
        assert_eq!(
            run_against_fake_engine(THIS, "once", None, Duration::ZERO),
            1
        );
    }

    /// The demotion re-checks under the same lock hold as the op start: a record that
    /// moved to another version (or has an op) since the check began is left alone.
    #[test]
    fn a_demotion_for_a_stale_version_or_a_busy_image_is_dropped() {
        let m = ready_manager();
        assert!(!m.plan_ensure_demoting("steam", REF1, "v0", Some(REF1)));
        assert_eq!(m.records.lock().unwrap()["steam"].state, ImageState::Ready);
        assert!(!m.plan_ensure_demoting("steam", REF1, "v1", Some(REF2)));
        assert_eq!(m.records.lock().unwrap()["steam"].state, ImageState::Ready);
        m.ops.lock().unwrap().insert(
            "steam".into(),
            OpSlot {
                running: ensure("v2", REF2),
                generation: 1,
                pending: None,
            },
        );
        assert!(!m.plan_ensure_demoting("steam", REF1, "v1", Some(REF1)));
        assert_eq!(m.records.lock().unwrap()["steam"].state, ImageState::Ready);
    }

    /// A definitive miss demotes even with the op map full: the record goes absent and
    /// says so, and no op starts.
    #[test]
    fn a_demotion_with_a_full_op_map_still_reports_absent() {
        let m = ready_manager();
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = m.attach_upstream(tx);
        for i in 0..MAX_CONCURRENT_OPS {
            m.ops.lock().unwrap().insert(
                format!("other{i}"),
                OpSlot {
                    running: ensure("v1", REF2),
                    generation: 1,
                    pending: None,
                },
            );
        }
        assert!(!m.plan_ensure_demoting("steam", REF1, "v1", Some(REF1)));
        assert_eq!(m.records.lock().unwrap()["steam"].state, ImageState::Absent);
        assert!(!m.ops.lock().unwrap().contains_key("steam"));
        let mut last = None;
        while let Ok(AgentMsg::ImageState { state, .. }) = rx.try_recv() {
            last = Some(state);
        }
        assert_eq!(last.as_deref(), Some("absent"));
    }

    #[test]
    fn an_engine_error_on_the_inspect_keeps_the_ready_record() {
        const THIS: &str = "images::tests::an_engine_error_on_the_inspect_keeps_the_ready_record";
        if engine_child_mode().is_some() {
            let m = ready_manager();
            assert!(!m.demote_ready_if_gone("steam", REF1, REF1, "v1"));
            assert_eq!(m.records.lock().unwrap()["steam"].state, ImageState::Ready);
            return;
        }
        let reply = Some((500, r#"{"message":"boom"}"#));
        assert_eq!(
            run_against_fake_engine(THIS, "error", reply, Duration::ZERO),
            1
        );
    }

    /// A hung engine is bounded by `ENGINE_INSPECTION_BUDGET` and keeps the record.
    #[test]
    fn a_hung_engine_inspect_is_bounded_and_keeps_the_ready_record() {
        const THIS: &str =
            "images::tests::a_hung_engine_inspect_is_bounded_and_keeps_the_ready_record";
        if engine_child_mode().is_some() {
            let m = ready_manager();
            let started = Instant::now();
            assert!(!m.demote_ready_if_gone("steam", REF1, REF1, "v1"));
            assert!(
                started.elapsed()
                    < crate::runtime::ENGINE_INSPECTION_BUDGET + Duration::from_secs(3),
                "blocked {:?}",
                started.elapsed()
            );
            assert_eq!(m.records.lock().unwrap()["steam"].state, ImageState::Ready);
            return;
        }
        assert_eq!(
            run_against_fake_engine(THIS, "hung", None, Duration::ZERO),
            1
        );
    }

    /// The ack never waits on the engine: a burst of ready ensures against an engine
    /// that never answers is acked at once (the control plane's ack timeout is 15 s).
    #[test]
    fn a_burst_of_ready_ensures_is_acked_without_waiting_for_a_hung_engine() {
        const THIS: &str =
            "images::tests::a_burst_of_ready_ensures_is_acked_without_waiting_for_a_hung_engine";
        if engine_child_mode().is_some() {
            let m = ImageManager::empty_for_test();
            for id in ["a", "b", "c"] {
                m.set_ready_for_test(id, REF1, "v1");
            }
            let started = Instant::now();
            for id in ["a", "b", "c"] {
                match m.handle_ensure("e".into(), id.into(), REF1.into(), "v1".into()) {
                    AgentMsg::Ack { ok, .. } => assert!(ok),
                    other => panic!("expected Ack, got {other:?}"),
                }
            }
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "{:?}",
                started.elapsed()
            );
            for id in ["a", "b", "c"] {
                assert_eq!(m.records.lock().unwrap()[id].state, ImageState::Ready);
            }
            return;
        }
        run_against_fake_engine(THIS, "burst", None, Duration::ZERO);
    }

    #[test]
    fn plan_ensure_stages_a_pulling_record_synchronously_so_reack_can_emit() {
        let m = mgr();
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = m.attach_upstream(tx);

        assert!(m.plan_ensure("steam", REF1, "v1"), "first ensure starts");
        // The record exists before any worker runs, with the ref only staged.
        {
            let records = m.records.lock().unwrap();
            let rec = &records["steam"];
            assert_eq!(rec.state, ImageState::Pulling);
            assert_eq!(rec.wire_version(), "v1");
            assert!(rec.registry_ref.is_empty());
        }
        match rx.try_recv().expect("start emits current state") {
            AgentMsg::ImageState { state, version, .. } => {
                assert_eq!(state, "pulling");
                assert_eq!(version, "v1");
            }
            other => panic!("expected ImageState, got {other:?}"),
        }

        // A duplicate ensure in the gap re-acks, never starting a second worker.
        assert!(!m.plan_ensure("steam", REF1, "v1"));
        match rx.try_recv().expect("re-ack re-emits current state") {
            AgentMsg::ImageState { state, .. } => assert_eq!(state, "pulling"),
            other => panic!("expected ImageState, got {other:?}"),
        }
    }

    #[test]
    fn a_second_version_never_starts_a_second_worker_it_becomes_pending() {
        let m = mgr();
        assert!(m.plan_ensure("steam", REF1, "v1"));
        assert!(!m.plan_ensure("steam", REF2, "v2"));
        let ops = m.ops.lock().unwrap();
        let slot = &ops["steam"];
        assert_eq!(slot.running, ensure("v1", REF1));
        assert_eq!(slot.pending, Some(ensure("v2", REF2)));
    }

    #[test]
    fn remove_behind_an_in_flight_ensure_becomes_pending_not_a_second_worker() {
        let m = mgr();
        assert!(m.plan_ensure("steam", REF1, "v1"));
        assert!(!m.plan_remove("steam"));
        let ops = m.ops.lock().unwrap();
        assert_eq!(ops["steam"].pending, Some(ImageOp::Remove));
    }

    #[test]
    fn a_failed_pull_keeps_the_previously_committed_ref_recorded() {
        let mut records = BTreeMap::new();
        records.insert("steam".to_string(), ready("v1"));
        let m = mgr_with(records);
        assert!(m.plan_ensure("steam", REF2, "v2"));
        let generation = m.ops.lock().unwrap()["steam"].generation;
        m.commit("steam", generation, |rec| rec.mark_failed("network error"));

        let records = m.records.lock().unwrap();
        let rec = &records["steam"];
        assert_eq!(rec.state, ImageState::Failed);
        assert_eq!(rec.error, "network error");
        // v2 was never committed, so a later remove rmi's the ref the daemon has.
        assert_eq!(rec.registry_ref, REF1);
        assert_eq!(rec.version, "v1");
        assert!(rec.staged.is_none());
    }

    #[test]
    fn a_successful_pull_commits_the_staged_ref_and_version() {
        let mut records = BTreeMap::new();
        records.insert("steam".to_string(), ready("v1"));
        let m = mgr_with(records);
        assert!(m.plan_ensure("steam", REF2, "v2"));
        let generation = m.ops.lock().unwrap()["steam"].generation;
        m.commit("steam", generation, |rec| rec.mark_ready(999));

        let records = m.records.lock().unwrap();
        let rec = &records["steam"];
        assert_eq!(rec.state, ImageState::Ready);
        assert_eq!(rec.registry_ref, REF2);
        assert_eq!(rec.version, "v2");
        assert_eq!(rec.bytes, 999);
        assert!(rec.staged.is_none());
    }

    // ref validation

    #[test]
    fn ref_validation_accepts_the_contract_immutable_forms() {
        for r in [
            "ghcr.io/accreleus/quasar-steam:sha-969cc14ea168",
            "ghcr.io/x/y:sha-abc1234",
            &format!("ghcr.io/x/y@sha256:{}", "a".repeat(64)),
            "registry.local:5000/x/y:sha-0123456789abcdef",
        ] {
            assert!(looks_like_a_concrete_ref(r), "should accept {r}");
        }
    }

    #[test]
    fn ref_validation_rejects_everything_else() {
        for r in [
            "",
            "steam",                                     // bare name
            "ghcr.io/x/steam",                           // no tag or digest
            "ghcr.io/x/steam:latest",                    // floating tag
            "ghcr.io/x/steam:v1.2.3",                    // floating tag
            "steam:sha-abc1234",                         // no '/' in the name
            "-ghcr.io/x/steam:sha-abc1234",              // leading '-' (argv flag)
            "ghcr.io/x/steam:sha-abc",                   // digest too short
            "ghcr.io/x/steam:sha-zzzzzzz",               // not hex
            "ghcr.io/x/steam@sha256:deadbeef",           // digest not 64 hex
            "ghcr.io/x/steam@sha1:0123456789abcdef0123", // wrong algorithm
            "ghcr.io/x/steam :sha-abc1234",              // whitespace
            "ghcr.io/x/steam:sha-abc1234\n",             // control char
            "/x:sha-abc1234",                            // empty-ish name is still nameless
            ":sha-abc1234",
        ] {
            assert!(!looks_like_a_concrete_ref(r), "should reject {r:?}");
        }
        // A 65-hex tag is over the bound.
        assert!(!looks_like_a_concrete_ref(&format!(
            "ghcr.io/x/y:sha-{}",
            "a".repeat(65)
        )));
    }

    // register.images[]

    #[test]
    fn register_images_is_always_present_even_when_empty() {
        // Empty or lost state must serialize as `[]`, never omitted.
        let m = mgr();
        assert!(m.register_images().is_empty());
        let msg = AgentMsg::Register {
            source_policy_versions: None,
            config_policy_versions: None,
            config_policy_groups: None,
            terminal_home_cleanup_v1: None,
            parked_sessions_v1: None,
            adopt_restream_v1: None,
            adopt_restream_transport_v1: None,
            compat_tools_v1: None,
            node_name: "n".to_string(),
            agent_version: "v".to_string(),
            auth: crate::messages::Auth::Enrollment {
                enrollment_token: "tok".to_string(),
            },
            images: m.register_images(),
            image_cleanup_v1: true,
            image_versions_complete: false,
            image_versions: Vec::new(),
            source_commit: None,
            built_at: None,
            install_mode: None,
            updater_present: None,
            recovery_actor_version: None,
            recovery_actor_source_commit: None,
            seed_version: None,
            engine: None,
            engine_version: None,
            engine_mode: None,
            session_lifecycle_v1: None,
            idle_reap_stopping_v1: None,
            media_client_v1: None,
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["images"], serde_json::json!([]));
    }

    #[test]
    fn register_images_reports_recorded_state() {
        let mut records = BTreeMap::new();
        records.insert("steam".to_string(), ready("2026.08.07"));
        let m = mgr_with(records);
        let entries = m.register_images();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].image_id, "steam");
        assert_eq!(entries[0].version, "2026.08.07");
        assert_eq!(entries[0].state, "ready");
    }

    // command handling

    // An unknown id must create no record: `register.images[]` stays empty for an id
    // the agent was never told about (agent-api.md).
    #[test]
    fn handle_remove_unknown_id_is_idempotent_absent_with_no_record() {
        let m = mgr();
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = m.attach_upstream(tx);
        let reply = m.handle_remove("cmd-1".to_string(), "ghost".to_string());
        match reply {
            AgentMsg::Ack { id, ok, error } => {
                assert_eq!(id, "cmd-1");
                assert!(ok);
                assert!(error.is_none());
            }
            other => panic!("expected Ack, got {other:?}"),
        }
        let emitted = rx.try_recv().expect("expected an image_state emission");
        match emitted {
            AgentMsg::ImageState {
                image_id, state, ..
            } => {
                assert_eq!(image_id, "ghost");
                assert_eq!(state, "absent");
            }
            other => panic!("expected ImageState, got {other:?}"),
        }
        assert!(m.register_images().is_empty());
    }

    #[test]
    fn handle_ensure_rejects_malformed_ref_without_touching_state() {
        let m = mgr();
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = m.attach_upstream(tx);
        let reply = m.handle_ensure(
            "cmd-1".to_string(),
            "steam".to_string(),
            "ghcr.io/x/steam:latest".to_string(),
            "v1".to_string(),
        );
        match reply {
            AgentMsg::Ack { ok, error, .. } => {
                assert!(!ok);
                assert!(error.is_some());
            }
            other => panic!("expected Ack, got {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "no image_state should be emitted for a rejected ensure"
        );
        assert!(m.register_images().is_empty());
        assert!(m.ops.lock().unwrap().is_empty());
    }

    // terminal-state delivery

    /// The cleared slot `run_worker` leaves behind.
    fn finish_op(m: &Arc<ImageManager>, image_id: &str) {
        m.ops.lock().unwrap().remove(image_id);
    }

    #[test]
    fn terminal_delivery_does_not_hold_a_worker_when_the_connection_is_full() {
        let m = mgr();
        let (tx, rx) = mpsc::channel(1);
        let guard = m.attach_upstream(tx);
        assert!(m.plan_ensure("steam", REF1, "v1")); // fills the channel
        let generation = m.ops.lock().unwrap()["steam"].generation;
        m.commit("steam", generation, |rec| rec.mark_ready(4242));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker_mgr = m.clone();
        let worker = std::thread::spawn(move || {
            worker_mgr.emit_terminal("steam");
            finish_op(&worker_mgr, "steam");
            let _ = done_tx.send(());
        });
        let completed = done_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        drop(rx); // also releases a regressed blocking worker before asserting
        worker.join().unwrap();
        drop(guard);
        assert!(completed, "control-plane backpressure retained the worker");
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = m.attach_upstream(tx);
        assert!(
            matches!(rx.try_recv().unwrap(), AgentMsg::ImageState { state, bytes:4242, .. } if state == "ready")
        );
    }

    #[test]
    fn a_full_connection_replays_terminal_state_after_capacity_returns() {
        let m = mgr();
        let (tx, mut rx) = mpsc::channel(1);
        let _guard = m.attach_upstream(tx);
        assert!(m.plan_ensure("steam", REF1, "v1"));
        let generation = m.ops.lock().unwrap()["steam"].generation;
        m.commit("steam", generation, |rec| rec.mark_ready(4242));
        m.emit_terminal("steam");
        finish_op(&m, "steam");
        let _progress = rx.try_recv().unwrap();
        m.flush_terminal_states();
        assert!(
            matches!(rx.try_recv().unwrap(),AgentMsg::ImageState { state, bytes:4242, .. } if state == "ready")
        );
        m.flush_terminal_states();
        assert!(
            rx.try_recv().is_err(),
            "delivered terminal was replayed again"
        );
    }

    #[test]
    fn a_terminal_state_reached_while_disconnected_is_flushed_on_the_next_attach() {
        let m = mgr();
        // A pull completing with no connection attached: `ready` has nothing behind
        // it, so it must not vanish. emit_terminal cannot deliver and must not panic
        // or track it; attach re-syncs every op-free record regardless.
        assert!(m.plan_ensure("steam", REF1, "v1"));
        let generation = m.ops.lock().unwrap()["steam"].generation;
        m.commit("steam", generation, |rec| rec.mark_ready(4242));
        m.emit_terminal("steam");
        finish_op(&m, "steam");

        let (tx, mut rx) = mpsc::channel(8);
        let _guard = m.attach_upstream(tx);
        match rx.try_recv().expect("attach re-emits the pending terminal") {
            AgentMsg::ImageState {
                image_id,
                state,
                bytes,
                ..
            } => {
                assert_eq!(image_id, "steam");
                assert_eq!(state, "ready");
                assert_eq!(bytes, 4242);
            }
            other => panic!("expected ImageState, got {other:?}"),
        }
    }

    #[test]
    fn attach_re_emits_every_op_free_record_but_never_one_with_an_op_in_flight() {
        let mut records = BTreeMap::new();
        records.insert("steam".to_string(), ready("v1"));
        records.insert("retro".to_string(), ready("v9"));
        let m = mgr_with(records);
        // "retro" has a worker in flight; re-emitting a stale `ready` would race it.
        assert!(m.plan_ensure("retro", REF2, "v10"));

        let (tx, mut rx) = mpsc::channel(8);
        let _guard = m.attach_upstream(tx);
        let mut seen = Vec::new();
        while let Ok(AgentMsg::ImageState {
            image_id, state, ..
        }) = rx.try_recv()
        {
            seen.push((image_id, state));
        }
        assert_eq!(seen, vec![("steam".to_string(), "ready".to_string())]);
    }

    #[test]
    fn a_terminal_state_is_delivered_when_an_upstream_is_attached() {
        let m = mgr();
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = m.attach_upstream(tx);
        assert!(m.plan_ensure("steam", REF1, "v1"));
        let generation = m.ops.lock().unwrap()["steam"].generation;
        let _pulling = rx.try_recv().expect("the staged pulling emit");
        m.commit("steam", generation, |rec| rec.mark_failed("network error"));
        m.emit_terminal("steam");
        match rx.try_recv().expect("terminal delivered") {
            AgentMsg::ImageState { state, error, .. } => {
                assert_eq!(state, "failed");
                assert_eq!(error, "network error");
            }
            other => panic!("expected ImageState, got {other:?}"),
        }
    }

    // reconnect reconciliation

    #[test]
    fn refresh_demotes_a_record_whose_image_the_daemon_no_longer_has() {
        // An empty committed ref exercises the reconcile path with no docker call.
        let mut records = BTreeMap::new();
        let mut rec = ready("v1");
        rec.registry_ref = String::new();
        records.insert("steam".to_string(), rec);
        let m = mgr_with(records);

        let entries = m.refresh_register_images();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].state, "absent");
        assert_eq!(
            m.records.lock().unwrap()["steam"].state,
            ImageState::Absent,
            "the record itself is updated, not just the report"
        );
    }

    #[test]
    fn refresh_never_touches_a_record_with_an_op_in_flight() {
        let m = mgr();
        assert!(m.plan_ensure("steam", REF1, "v1"));
        let entries = m.refresh_register_images();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].state, "pulling", "the in-flight pull is intact");
        assert_eq!(
            m.records.lock().unwrap()["steam"].state,
            ImageState::Pulling
        );
    }

    // command bounds

    fn ack_error(msg: &AgentMsg) -> Option<String> {
        match msg {
            AgentMsg::Ack {
                ok: false, error, ..
            } => error.clone(),
            other => panic!("expected a rejecting Ack, got {other:?}"),
        }
    }

    #[test]
    fn oversized_or_empty_command_fields_are_rejected() {
        let long_id = "a".repeat(MAX_IMAGE_ID_LEN + 1);
        let long_version = "v".repeat(MAX_VERSION_LEN + 1);
        // Structurally valid but too long, so length rejects it, not the shape check.
        let long_ref = format!("ghcr.io/x/{}:sha-abc1234", "y".repeat(MAX_REGISTRY_REF_LEN));
        assert!(looks_like_a_concrete_ref(&long_ref));

        for (image_id, registry_ref, version) in [
            ("", REF1, "v1"),
            ("   ", REF1, "v1"),
            (long_id.as_str(), REF1, "v1"),
            ("steam", long_ref.as_str(), "v1"),
            ("steam", REF1, long_version.as_str()),
        ] {
            let m = mgr();
            let reply = m.handle_ensure(
                "cmd".to_string(),
                image_id.to_string(),
                registry_ref.to_string(),
                version.to_string(),
            );
            assert_eq!(
                ack_error(&reply).as_deref(),
                Some("malformed image_ensure: image_id/registry_ref/version"),
                "should reject ensure({image_id:?}, len(ref)={}, len(version)={})",
                registry_ref.len(),
                version.len()
            );
            assert!(m.ops.lock().unwrap().is_empty());
            assert!(m.register_images().is_empty());
        }

        for image_id in ["", "   ", long_id.as_str()] {
            let m = mgr();
            let reply = m.handle_remove("cmd".to_string(), image_id.to_string());
            assert_eq!(
                ack_error(&reply).as_deref(),
                Some("malformed image_remove: image_id"),
                "should reject remove({image_id:?})"
            );
            assert!(m.ops.lock().unwrap().is_empty());
        }

        // Bounds are inclusive: at-the-limit values are accepted.
        let m = mgr();
        let at_limit = "a".repeat(MAX_IMAGE_ID_LEN);
        m.ops.lock().unwrap().insert(
            at_limit.clone(),
            OpSlot {
                running: ensure("v1", REF1),
                generation: 1,
                pending: None,
            },
        );
        match m.handle_ensure(
            "cmd".to_string(),
            at_limit,
            REF1.to_string(),
            "v".repeat(MAX_VERSION_LEN),
        ) {
            AgentMsg::Ack { ok, .. } => assert!(ok),
            other => panic!("expected Ack, got {other:?}"),
        }
    }

    #[test]
    fn a_new_image_id_is_refused_once_the_op_slots_are_full() {
        let m = mgr();
        {
            let mut ops = m.ops.lock().unwrap();
            for i in 0..MAX_CONCURRENT_OPS {
                ops.insert(
                    format!("img-{i}"),
                    OpSlot {
                        running: ensure("v1", REF1),
                        generation: i as u64,
                        pending: None,
                    },
                );
            }
        }
        let reply = m.handle_ensure(
            "cmd-1".to_string(),
            "steam".to_string(),
            REF1.to_string(),
            "v1".to_string(),
        );
        assert_eq!(
            ack_error(&reply).as_deref(),
            Some("image operation queue full")
        );
        let reply = m.handle_remove("cmd-2".to_string(), "steam".to_string());
        assert_eq!(
            ack_error(&reply).as_deref(),
            Some("image operation queue full")
        );
        assert!(m.register_images().is_empty(), "no record was created");

        // An id already holding a slot is unaffected by the cap.
        match m.handle_ensure(
            "cmd-3".to_string(),
            "img-7".to_string(),
            REF1.to_string(),
            "v1".to_string(),
        ) {
            AgentMsg::Ack { ok, error, .. } => {
                assert!(ok, "existing ids stay accepted under the cap");
                assert!(error.is_none());
            }
            other => panic!("expected Ack, got {other:?}"),
        }
        match m.handle_remove("cmd-4".to_string(), "img-7".to_string()) {
            AgentMsg::Ack { ok, .. } => assert!(ok),
            other => panic!("expected Ack, got {other:?}"),
        }
        assert_eq!(
            m.ops.lock().unwrap()["img-7"].pending,
            Some(ImageOp::Remove)
        );
        assert_eq!(m.ops.lock().unwrap().len(), MAX_CONCURRENT_OPS);
    }

    #[test]
    fn emissions_without_an_attached_upstream_are_dropped_not_fatal() {
        let m = mgr();
        m.plan_ensure("steam", REF1, "v1");
        assert_eq!(
            m.records.lock().unwrap()["steam"].state,
            ImageState::Pulling
        );
    }

    #[test]
    fn detaching_the_upstream_stops_emissions_to_the_old_connection() {
        let m = mgr();
        let (tx, mut rx) = mpsc::channel(8);
        {
            let _guard = m.attach_upstream(tx);
            m.plan_ensure("steam", REF1, "v1");
            assert!(rx.try_recv().is_ok());
        }
        m.plan_ensure("steam", REF2, "v2");
        assert!(
            rx.try_recv().is_err(),
            "a detached connection must receive nothing"
        );
    }

    // image-management P4: template build

    const TAG1: &str = "quasar-local/x:v1";
    const TAG2: &str = "quasar-local/x:v2";
    const CTX_URL: &str = "https://codeload.github.com/accreleus/quasar-images/tar.gz/deadbeef";

    fn build_op(version: &str, local_tag: &str) -> ImageOp {
        ImageOp::Build {
            version: version.to_string(),
            local_tag: local_tag.to_string(),
            context_url: CTX_URL.to_string(),
            context_subdir: "x".to_string(),
            dockerfile: "Dockerfile".to_string(),
            build_args: BTreeMap::new(),
        }
    }

    // pure decision logic: build (mirrors the ensure state machine)

    #[test]
    fn build_no_record_nothing_running_starts() {
        assert_eq!(
            decide_build(None, None, None, build_op("v1", TAG1), "v1"),
            OpDecision::Start(build_op("v1", TAG1))
        );
    }

    #[test]
    fn build_ready_at_requested_version_is_idempotent() {
        let mut rec = ready("v1");
        rec.registry_ref = TAG1.to_string();
        assert_eq!(
            decide_build(Some(&rec), None, None, build_op("v1", TAG1), "v1"),
            OpDecision::ReAck
        );
    }

    #[test]
    fn build_same_op_running_is_idempotent_and_newer_version_queues() {
        let running = build_op("v1", TAG1);
        assert_eq!(
            decide_build(None, Some(&running), None, build_op("v1", TAG1), "v1"),
            OpDecision::ReAck
        );
        assert_eq!(
            decide_build(None, Some(&running), None, build_op("v2", TAG2), "v2"),
            OpDecision::Queue(build_op("v2", TAG2))
        );
    }

    #[test]
    fn build_newer_pending_replaces_and_prior_failure_retries() {
        let running = build_op("v1", TAG1);
        let pending = build_op("v2", TAG2);
        assert_eq!(
            decide_build(
                None,
                Some(&running),
                Some(&pending),
                build_op("v3", TAG1),
                "v3"
            ),
            OpDecision::Queue(build_op("v3", TAG1))
        );
        // A prior failure at the same version retries rather than dedupes.
        let mut rec = failed("v1");
        rec.registry_ref = TAG1.to_string();
        assert_eq!(
            decide_build(Some(&rec), None, None, build_op("v1", TAG1), "v1"),
            OpDecision::Start(build_op("v1", TAG1))
        );
    }

    // serialization bookkeeping (no threads, no docker)

    #[test]
    fn completed_builds_replay_ready_or_fixed_failure_after_control_plane_disconnect() {
        for failure in [
            None,
            Some(crate::runtime::ErrorKind::BuildFailed),
            Some(crate::runtime::ErrorKind::InvalidBuildContext),
        ] {
            let m = mgr();
            let (tx, rx) = mpsc::channel(1);
            let guard = m.attach_upstream(tx);
            assert!(m.plan_build("tmpl", build_op("v1", TAG1), TAG1, "v1"));
            drop(guard);
            drop(rx);
            let generation = m.ops.lock().unwrap()["tmpl"].generation;
            m.commit("tmpl", generation, |rec| match failure {
                Some(kind) => rec.mark_failed(&errors::map_runtime_error(kind.into())),
                None => rec.mark_ready(42),
            });
            m.emit_terminal("tmpl");
            finish_op(&m, "tmpl");
            let (tx, mut rx) = mpsc::channel(8);
            let _guard = m.attach_upstream(tx);
            match rx.try_recv().unwrap() {
                AgentMsg::ImageState {
                    state,
                    bytes,
                    error,
                    ..
                } => match failure {
                    None => {
                        assert_eq!(state, "ready");
                        assert_eq!(bytes, 42);
                    }
                    Some(kind) => {
                        assert_eq!(state, "failed");
                        assert_eq!(error, errors::map_runtime_error(kind.into()));
                    }
                },
                other => panic!("expected build result, got {other:?}"),
            }
        }
    }

    #[test]
    fn plan_build_stages_a_building_record_synchronously() {
        let m = mgr();
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = m.attach_upstream(tx);

        assert!(m.plan_build("tmpl", build_op("v1", TAG1), TAG1, "v1"));
        {
            let records = m.records.lock().unwrap();
            let rec = &records["tmpl"];
            assert_eq!(rec.state, ImageState::Building);
            assert_eq!(rec.wire_version(), "v1");
            // local_tag is staged, not committed.
            assert!(rec.registry_ref.is_empty());
        }
        match rx.try_recv().expect("start emits current state") {
            AgentMsg::ImageState { state, version, .. } => {
                assert_eq!(state, "building");
                assert_eq!(version, "v1");
            }
            other => panic!("expected ImageState, got {other:?}"),
        }
        // A duplicate build in the gap re-acks (no second worker).
        assert!(!m.plan_build("tmpl", build_op("v1", TAG1), TAG1, "v1"));
    }

    #[test]
    fn a_successful_build_commits_the_staged_local_tag() {
        let m = mgr();
        assert!(m.plan_build("tmpl", build_op("v2", TAG2), TAG2, "v2"));
        let generation = m.ops.lock().unwrap()["tmpl"].generation;
        m.commit("tmpl", generation, |rec| rec.mark_ready(777));

        let records = m.records.lock().unwrap();
        let rec = &records["tmpl"];
        assert_eq!(rec.state, ImageState::Ready);
        // local_tag lands in the same field a pulled registry_ref would.
        assert_eq!(rec.registry_ref, TAG2);
        assert_eq!(rec.version, "v2");
        assert_eq!(rec.bytes, 777);
        assert!(rec.staged.is_none());
    }

    #[test]
    fn build_shares_the_op_slot_with_ensure_and_remove() {
        let m = mgr();
        assert!(m.plan_build("tmpl", build_op("v1", TAG1), TAG1, "v1"));
        assert!(!m.plan_remove("tmpl"));
        assert_eq!(m.ops.lock().unwrap()["tmpl"].pending, Some(ImageOp::Remove));
    }

    // handle_build: host allowlist + field validation

    #[test]
    fn handle_build_rejects_a_disallowed_or_non_https_source() {
        for url in [
            "http://codeload.github.com/x/y/tar.gz/abc",  // not HTTPS
            "https://evil.example/x/y/tar.gz/abc",        // not allowlisted
            "https://codeload.github.com@evil.example/x", // userinfo bypass
        ] {
            let m = mgr();
            let (tx, mut rx) = mpsc::channel(8);
            let _guard = m.attach_upstream(tx);
            let reply = m.handle_build(
                "cmd".to_string(),
                "tmpl".to_string(),
                url.to_string(),
                "x".to_string(),
                "Dockerfile".to_string(),
                BTreeMap::new(),
                TAG1.to_string(),
                "v1".to_string(),
            );
            assert_eq!(
                ack_error(&reply).as_deref(),
                Some("disallowed build source"),
                "should reject {url}"
            );
            assert!(rx.try_recv().is_err(), "no state emitted for {url}");
            assert!(m.ops.lock().unwrap().is_empty());
            assert!(m.register_images().is_empty());
        }
    }

    #[test]
    fn handle_build_rejects_malformed_fields_without_touching_state() {
        // (context_subdir, dockerfile, local_tag) triples that must be rejected.
        let cases = [
            ("../escape", "Dockerfile", TAG1), // subdir traversal
            ("x", "../../etc/pwn", TAG1),      // dockerfile traversal
            ("/abs", "Dockerfile", TAG1),      // absolute subdir
            ("", "Dockerfile", TAG1),          // empty subdir
            ("x", "Dockerfile", "-badtag"),    // local_tag looks like a flag
            ("x", "Dockerfile", "bad tag"),    // whitespace in local_tag
            ("x", "Dockerfile", ""),           // empty local_tag
        ];
        for (subdir, dockerfile, tag) in cases {
            let m = mgr();
            let reply = m.handle_build(
                "cmd".to_string(),
                "tmpl".to_string(),
                CTX_URL.to_string(),
                subdir.to_string(),
                dockerfile.to_string(),
                BTreeMap::new(),
                tag.to_string(),
                "v1".to_string(),
            );
            assert_eq!(
                ack_error(&reply).as_deref(),
                Some("malformed image_build: image_id/local_tag/context"),
                "should reject (subdir={subdir:?}, dockerfile={dockerfile:?}, tag={tag:?})"
            );
            assert!(m.ops.lock().unwrap().is_empty());
            assert!(m.register_images().is_empty());
        }
    }

    #[test]
    fn build_fields_ok_accepts_a_well_formed_command() {
        let mut args = BTreeMap::new();
        args.insert("BASE".to_string(), "alpine:3".to_string());
        assert!(build_fields_ok(
            "xfce-desktop",
            CTX_URL,
            "xfce-desktop",
            "Dockerfile",
            "quasar-local/xfce-desktop:2026.08.08",
            "2026.08.08",
            &args
        ));
        // A build-arg key with '=' or whitespace is rejected (argv safety).
        let mut bad = BTreeMap::new();
        bad.insert("A=B".to_string(), "v".to_string());
        assert!(!build_fields_ok(
            "x",
            CTX_URL,
            "x",
            "Dockerfile",
            TAG1,
            "v1",
            &bad
        ));
    }

    #[test]
    fn handle_build_accepts_a_well_formed_command_and_queues_behind_a_running_op() {
        let m = mgr();
        let (tx, mut rx) = mpsc::channel(8);
        let _guard = m.attach_upstream(tx);
        // Pre-occupy the slot so plan_build queues and spawns no worker: the accept
        // path is exercised without invoking docker.
        m.ops.lock().unwrap().insert(
            "tmpl".to_string(),
            OpSlot {
                running: build_op("v0", TAG1),
                generation: 1,
                pending: None,
            },
        );
        let reply = m.handle_build(
            "cmd".to_string(),
            "tmpl".to_string(),
            CTX_URL.to_string(),
            "x".to_string(),
            "Dockerfile".to_string(),
            BTreeMap::new(),
            TAG2.to_string(),
            "v2".to_string(),
        );
        match reply {
            AgentMsg::Ack { ok, error, .. } => {
                assert!(ok);
                assert!(error.is_none());
            }
            other => panic!("expected Ack, got {other:?}"),
        }
        assert_eq!(
            m.ops.lock().unwrap()["tmpl"].pending,
            Some(build_op("v2", TAG2))
        );
        while rx.try_recv().is_ok() {}
    }
}
