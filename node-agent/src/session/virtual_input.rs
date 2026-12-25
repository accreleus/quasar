//! Virtual input devices (uinput) — the real evdev input path for a session.
//!
//! Creates real Linux virtual input devices via `uinput` (a keyboard, a mouse and
//! `QUASAR_VIRTUAL_PADS` gamepads) as real evdev nodes (`/dev/input/eventN`), so:
//!   - the per-session compositor opens mouse + keyboard via libinput (node paths
//!     handed to `waylanddisplaysrc`'s `mouse`/`keyboard` properties), and
//!   - the container gets every node bind-mounted (`--device`), so an
//!     evdev-reading game — and the gamepad, which has no Wayland protocol — sees
//!     real devices.
//!
//! The DataChannel `handle()` path (see [`super::input`]) writes here instead of
//! emitting `CustomUpstream`, so one input pipeline feeds both Wayland-native and
//! evdev-native apps.
//!
//! ## "fake-udev"
//! `waylanddisplaysrc` opens input nodes via libinput's path backend (plain
//! `open()`, no udev/seat). A container's `/dev` is a fresh tmpfs, so a
//! freshly-created uinput device has no node there until something makes one.
//! The agent sees the host's `/dev/input` through a bind, so the node the kernel creates is
//! already there; [`VirtualDevices::create`] waits for it and never `mknod`s. The engine's
//! `--device` then passes the same host node into the session container.
//!
//! Requires `/dev/uinput` (root). Wire format: `protocol/input.md`.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use anyhow::{anyhow, Context, Result};
use input_linux::sys as isys;
use input_linux::{
    AbsoluteAxis, AbsoluteInfo, AbsoluteInfoSetup, EventKind, InputId, Key, RelativeAxis,
    UInputHandle,
};

/// A zeroed event timestamp — uinput stamps events itself on `write`.
const ZERO_TIME: isys::timeval = isys::timeval {
    tv_sec: 0,
    tv_usec: 0,
};

/// Analog stick range (signed 16-bit, the XInput/`xpad` convention). W3C axes
/// (-1.0..=1.0) scale onto this.
const STICK_MIN: i32 = -32768;
const STICK_MAX: i32 = 32767;
/// Trigger range (unsigned 8-bit, the `xpad` convention). W3C trigger buttons
/// (0.0..=1.0) scale onto this.
const TRIGGER_MIN: i32 = 0;
const TRIGGER_MAX: i32 = 255;

/// Default relative-mouse batching window in ms (Moonlight-derived): accumulates
/// integer relative motion for up to this long, then writes one uinput event +
/// SYN_REPORT for the whole burst, decoupled from the browser render clock.
/// `QUASAR_INPUT_BATCH_MS=0` disables batching (per-arrival writes, fractional
/// accumulation still active). See `.claude/rules/gstreamer-gotchas.md`.
const DEFAULT_INPUT_BATCH_MS: u64 = 1;

/// Pending relative mouse motion awaiting a batched uinput flush, plus the
/// dedicated flush thread's coordination state.
struct RelFlushState {
    /// Accumulated integer motion waiting for the next flush.
    pending: Mutex<(i32, i32)>,
    /// Notifies the flush thread when new motion arrives or a drain is requested.
    cv: Condvar,
    /// Ends the flush thread (graceful shutdown on drop/release_all).
    stop: AtomicBool,
    /// Drains `pending` immediately and wakes the thread, used by non-mm events
    /// so motion always precedes them.
    flush_now: AtomicBool,
    /// Batching window in ms; 0 = disabled (per-arrival write, no thread).
    batch_ms: u64,
}

impl RelFlushState {
    fn new(batch_ms: u64) -> Self {
        Self {
            pending: Mutex::new((0, 0)),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            flush_now: AtomicBool::new(false),
            batch_ms,
        }
    }
}

/// Read `QUASAR_INPUT_BATCH_MS` once at process start (default 1, 0 = disabled).
fn input_batch_ms() -> u64 {
    static ONCE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *ONCE.get_or_init(|| {
        std::env::var("QUASAR_INPUT_BATCH_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_INPUT_BATCH_MS)
    })
}

/// One synthetic input event.
fn ev(type_: u16, code: u16, value: i32) -> isys::input_event {
    isys::input_event {
        time: ZERO_TIME,
        type_,
        code,
        value,
    }
}

/// `EV_SYN`/`SYN_REPORT` — flush a batch of events as one atomic frame.
fn syn() -> isys::input_event {
    ev(isys::EV_SYN as u16, isys::SYN_REPORT as u16, 0)
}

/// Write one relative-motion frame (REL_X, REL_Y, SYN_REPORT) to the mouse
/// handle. A no-op when both deltas are zero (avoids an empty SYN that some
/// compositors treat as a frame boundary with no motion).
fn write_rel_frame(mouse: &UInputHandle<File>, dx: i32, dy: i32) -> Result<()> {
    if dx == 0 && dy == 0 {
        return Ok(());
    }
    let evs = [
        ev(isys::EV_REL as u16, isys::REL_X as u16, dx),
        ev(isys::EV_REL as u16, isys::REL_Y as u16, dy),
        syn(),
    ];
    mouse.write(&evs).context("write mouse motion")?;
    Ok(())
}

/// Spawn the dedicated relative-mouse flush thread (Moonlight-style batching).
///
/// Loops: wait on the condvar (notified by `mouse_move_rel` on the first sample
/// of a burst), sleep up to `batch_ms` to coalesce further arrivals, then drain
/// `pending` under the lock and write one uinput frame. `flush_now` short-circuits
/// the sleep for non-`mm` events; `stop` drains and exits.
///
/// Must NOT snapshot-and-clear before sleeping — sleep first, then drain under
/// the lock right before writing, so motion arriving during the sleep is written
/// in order and `flush_pending_rel` always lands before a subsequent thread write.
fn spawn_rel_flush_thread(
    state: Arc<RelFlushState>,
    mouse: Arc<UInputHandle<File>>,
    batch_ms: u64,
) -> std::thread::JoinHandle<()> {
    let log_span = tracing::Span::current();
    std::thread::Builder::new()
        .name("quasar-relflush".into())
        .spawn(move || {
            // Re-enter the session span so this thread's lines carry session=<id>.
            let _log_span = log_span.enter();
            let window = std::time::Duration::from_millis(batch_ms);
            loop {
                // Wait for the first sample of a new burst, or flush_now/stop.
                let mut pending = state.pending.lock().unwrap();
                while (pending.0 == 0 && pending.1 == 0)
                    && !state.stop.load(Ordering::Acquire)
                    && !state.flush_now.load(Ordering::Acquire)
                {
                    pending = state.cv.wait(pending).unwrap();
                }
                if state.stop.load(Ordering::Acquire) {
                    // Final drain on shutdown so no motion is lost.
                    let (dx, dy) = *pending;
                    *pending = (0, 0);
                    drop(pending);
                    let _ = write_rel_frame(&mouse, dx, dy);
                    return;
                }
                // flush_now: a non-mm event already drained + wrote synchronously;
                // clear the flag and re-wait, no thread write needed.
                if state.flush_now.swap(false, Ordering::AcqRel) {
                    drop(pending);
                    continue;
                }
                drop(pending);
                std::thread::sleep(window);
                // flush_pending_rel may have drained concurrently, in which case
                // pending is 0 here and nothing is written.
                let (dx, dy) = {
                    let mut pending = state.pending.lock().unwrap();
                    let d = *pending;
                    *pending = (0, 0);
                    d
                };
                let _ = write_rel_frame(&mouse, dx, dy);
            }
        })
        .expect("spawn rel-flush thread")
}

/// Accumulate fractional relative motion and split off the integer part.
///
/// uinput `REL_X`/`REL_Y` are integers; rounding each `mm` message in isolation
/// quantizes sub-pixel motion (0.4+0.4+0.4 -> 0+0+0). `accum` carries the
/// fractional remainder across calls; emits the integer part via `trunc()`
/// (toward zero, so a negative remainder stays negative) and leaves the rest.
fn split_integer(accum: &mut (f64, f64), dx: f64, dy: f64) -> (i32, i32) {
    accum.0 += dx;
    accum.1 += dy;
    let ix = accum.0.trunc() as i32;
    let iy = accum.1.trunc() as i32;
    accum.0 -= ix as f64;
    accum.1 -= iy as f64;
    (ix, iy)
}

/// Open `/dev/uinput` for device creation.
fn open_uinput() -> Result<UInputHandle<File>> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
        .context(
            "open /dev/uinput — needs root and the uinput kernel module (and \
             the node mounted into the agent container: --device /dev/uinput)",
        )?;
    Ok(UInputHandle::new(f))
}

/// Per-session uinput device name: `tag` lets a host running several sessions
/// tell devices apart in logs and `/proc/bus/input/devices`. The evdev node
/// paths are kernel-allocated and always distinct; this is for observability.
fn device_name(kind: &str, tag: &str) -> String {
    format!("Quasar Virtual {kind} [{tag}]")
}

/// The gamepad's device name. Deliberately NOT session-tagged (the tag goes in
/// `phys`, see `gamepad_phys`): SDL 2.26+ folds a CRC of the name into the
/// controller GUID, so a per-session name would key any layout a user saves in
/// Steam to that one session. It must keep the "Quasar Virtual" prefix, by which the
/// console input check (`readiness::console`) tells a session's own virtual devices from
/// the host's physical ones.
const GAMEPAD_NAME: &str = "Quasar Virtual Gamepad";

/// `phys` for gamepad `num`, carrying the tag `device_name` carries for the
/// keyboard and mouse (visible in `/proc/bus/input/devices`).
fn gamepad_phys(tag: &str, num: usize) -> String {
    format!("quasar/{tag}/input{num}")
}

/// `protocol/input.md` §Gamepad index numbers controllers `0` to `3`.
const MAX_PADS: usize = 4;

/// `QUASAR_VIRTUAL_PADS` (#1466, ADR 0015, `docs/configuration.md`): `1` to `4`; unset or
/// empty is `1`, and anything else warns and is `1`.
fn parse_virtual_pads(raw: Option<&str>) -> usize {
    let raw = raw.map_or("", str::trim);
    match raw.parse() {
        Ok(n @ 1..=MAX_PADS) => n,
        _ => {
            if !raw.is_empty() {
                tracing::warn!(
                    token = "virtual-pads-invalid",
                    "QUASAR_VIRTUAL_PADS={raw:?} is not a number from 1 to {MAX_PADS}; \
                     sessions get one virtual gamepad"
                );
            }
            1
        }
    }
}

/// How many gamepads a session created now gets. Read per creation, never kept: a runtime
/// that already exists answers with its own [`VirtualDevices::pads`].
fn virtual_pads() -> usize {
    #[cfg(test)]
    if let n @ 1.. = TEST_VIRTUAL_PADS.load(Ordering::Relaxed) {
        return n;
    }
    parse_virtual_pads(std::env::var("QUASAR_VIRTUAL_PADS").ok().as_deref())
}

/// Stands in for the host's `QUASAR_VIRTUAL_PADS` when nonzero, and gives a test-source
/// session file-backed devices ([`VirtualDevices::for_test_source`]).
#[cfg(test)]
pub(crate) static TEST_VIRTUAL_PADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The gamepad presents as a wired Xbox 360 controller (`xpad`, 045e:028e) on
/// `BUS_USB`, not a synthetic `ab1e` ID. SDL, Steam and games that read evdev
/// directly all know this device and apply the xpad layout to it; for an
/// unknown ID SDL invents a mapping from button-code order, which reads the
/// positional `BTN_WEST`/`BTN_NORTH` the wrong way round (issue #348). The
/// capabilities in `create_gamepad` must therefore match what xpad exposes for
/// this device exactly, or SDL's known mapping points at the wrong indices.
fn gamepad_input_id() -> InputId {
    InputId {
        bustype: isys::BUS_USB,
        vendor: 0x045e,
        product: 0x028e,
        version: 0x0114,
    }
}

/// `UI_SET_PHYS` as the kernel defines it: `_IOW('U', 108, char *)`, so the
/// size field is a POINTER's size. `input_linux`'s `set_phys` declares the
/// argument as `c_char` (size 1), producing a request number the kernel does
/// not recognise (EINVAL), which failed every session launch on the first
/// #348 edge build. Direction/size/type/nr use the generic `_IOC` layout
/// (x86-64, arm64).
const UI_SET_PHYS: u64 = (1 << 30)
    | ((std::mem::size_of::<*const libc::c_char>() as u64) << 16)
    | ((b'U' as u64) << 8)
    | 108;

/// Set a uinput device's `phys` string (before `create`).
fn set_phys(h: &UInputHandle<File>, phys: &str) -> Result<()> {
    use std::os::fd::{AsFd, AsRawFd};
    let phys = std::ffi::CString::new(phys).context("phys contains a NUL byte")?;
    // SAFETY: valid open uinput fd; the kernel copies the NUL-terminated
    // string (strndup_user) before returning, so `phys` outlives the call.
    let rc = unsafe {
        libc::ioctl(
            h.as_fd().as_raw_fd(),
            UI_SET_PHYS as libc::Ioctl,
            phys.as_ptr(),
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error()).context("UI_SET_PHYS");
    }
    Ok(())
}

/// Stable-ish synthetic IDs so the devices are recognizable in logs / udev.
fn input_id(product: u16) -> InputId {
    InputId {
        bustype: isys::BUS_VIRTUAL,
        vendor: 0xab1e, // "able" — Quasar
        product,
        version: 1,
    }
}

/// Resolve the `/dev/input/eventN` path for a freshly-created uinput device,
/// ensure the node exists, and write a fake-udev record (`udev_props` are the
/// `ID_INPUT*` class) so libinput accepts it. Returns the path plus
/// `(major, minor)` for `export_udev_data` to republish for the app container.
fn resolve_and_ensure_node(
    handle: &UInputHandle<File>,
    udev_props: &[&str],
) -> Result<(PathBuf, (u32, u32))> {
    let path = handle
        .evdev_path()
        .context("uinput device created but its evdev node path could not be resolved")?;
    let (maj, min) = dev_major_minor(&path)?;
    ensure_dev_node(&path, maj, min)?;
    write_fake_udev_db(maj, min, udev_props);
    Ok((path, (maj, min)))
}

/// Host-shared directory holding this session's exported fake-udev records
/// (`{runtime_dir}/udev-{session_id}`), bind-mounted by the app container at
/// `/run/udev/data` so SDL/Steam (libudev discovery, not evdev scanning) see the
/// `--device`-passed gamepad node. Thin re-export of [`super::udev_export::export_dir`];
/// see that module for the ownership-marker lifecycle around this path.
pub fn udev_export_dir(runtime_dir: &str, session_id: &str) -> PathBuf {
    super::udev_export::export_dir(runtime_dir, session_id)
}

/// Read the `major:minor` of an input device's node from sysfs.
fn dev_major_minor(path: &Path) -> Result<(u32, u32)> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("evdev path {path:?} has no file name"))?;
    let dev = std::fs::read_to_string(format!("/sys/class/input/{name}/dev"))
        .with_context(|| format!("read /sys/class/input/{name}/dev for major:minor"))?;
    let dev = dev.trim();
    dev.split_once(':')
        .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
        .ok_or_else(|| anyhow!("unexpected sysfs dev format '{dev}' for {name}"))
}

/// How long the host's devtmpfs may take to show a node the kernel just created.
const NODE_APPEAR: std::time::Duration = std::time::Duration::from_secs(2);

/// Wait for the host's node for a device this agent just created, through its `/dev/input`
/// bind (RH-07 #401, D9: no `mknod`, no removal: the directory is the host's), then prove
/// this agent can open it. On a rootless engine the agent is the Quasar user, and only the
/// input rule host preparation writes gives it that access.
fn ensure_dev_node(path: &Path, maj: u32, min: u32) -> Result<()> {
    wait_for_host_node(path, maj, min, NODE_APPEAR)
}

fn wait_for_host_node(path: &Path, maj: u32, min: u32, within: std::time::Duration) -> Result<()> {
    let expected = libc::makedev(maj, min);
    let deadline = std::time::Instant::now() + within;
    loop {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_char_device() && meta.rdev() == expected => break,
            Ok(_) => {
                return Err(anyhow!(
                    "{path:?} is not the host's input node {maj}:{min}; /dev/input must be the \
                     host's directory, bind-mounted into the agent"
                ))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("stat {path:?}")),
        }
        if std::time::Instant::now() >= deadline {
            return Err(anyhow!(
                "the host's node {path:?} ({maj}:{min}) did not appear within {within:?}; \
                 /dev/input must be the host's directory, bind-mounted into the agent"
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // The node appears before udev has applied host preparation's rule (the ACL and label
    // land milliseconds later), so a refusal is retried until the same deadline.
    loop {
        match File::open(path) {
            Ok(_) => return Ok(()),
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(anyhow!(
                    "this agent cannot open its own input device {path:?}: install \
                     Quasar's device rules (docs: Install, Device rules), which give the \
                     Quasar user Quasar's own input devices"
                ))
            }
            Err(e) => return Err(e).with_context(|| format!("open {path:?}")),
        }
    }
}

/// Write a minimal **fake-udev** database record at `/run/udev/data/c<maj>:<min>`.
///
/// libinput's path backend still asks udev whether a device is "initialized" and
/// how it's classified by reading this file; with no `udevd` in the container a
/// fresh uinput device has no record and libinput rejects it. The `I:` line marks
/// it initialized, the `E:` lines carry the `ID_INPUT*` class. Best-effort: only
/// compositor-seat injection depends on it, not direct evdev/gamepad access.
fn write_fake_udev_db(maj: u32, min: u32, props: &[&str]) {
    let dir = "/run/udev/data";
    if let Err(e) = std::fs::create_dir_all(dir) {
        tracing::warn!(
            token = "fake-udev-mkdir-failed",
            "fake-udev: cannot create {dir}: {e} — compositor input may not bind"
        );
        return;
    }
    let path = format!("{dir}/c{maj}:{min}");
    // If a record already exists, a real udevd processed the device — leave its
    // (richer) record alone. We only synthesize one when udev is absent.
    if Path::new(&path).exists() {
        tracing::debug!("fake-udev: {path} already present (udevd active) — leaving it");
        return;
    }
    match std::fs::write(&path, udev_record_body(props)) {
        Ok(()) => tracing::debug!("fake-udev: wrote {path} ({})", props.join(",")),
        Err(e) => tracing::warn!(
            token = "fake-udev-write-failed",
            "fake-udev: cannot write {path}: {e}"
        ),
    }
}

/// Serialize a minimal udev database record.
/// `I:<usec>` = initialization timestamp (presence ⇒ is_initialized==true).
fn udev_record_body(props: &[&str]) -> String {
    let mut body = String::from("I:1\n");
    for p in props {
        body.push_str("E:");
        body.push_str(p);
        body.push('\n');
    }
    body.push_str("G:seat\n");
    body
}

/// Tracks which keys and mouse buttons are currently held. Pure (no I/O), so
/// unit-testable without uinput.
#[derive(Default)]
struct HeldInputs {
    keys: std::collections::BTreeSet<u16>,
    mouse_buttons: std::collections::BTreeSet<u16>,
}

/// [`HeldInputs`] for one gamepad: its held buttons, and whether any of its
/// analogs was last emitted nonzero.
#[derive(Clone, Default)]
struct HeldPad {
    buttons: std::collections::BTreeSet<u16>,
    /// True when any trigger, stick or d-pad hat was last written nonzero, so
    /// `drain_releases` knows to zero them.
    analog_active: bool,
}

/// Events that bring all held keys and mouse buttons to released (zero).
/// Returned by [`HeldInputs::drain_releases`].
pub struct ReleaseEvents {
    pub keyboard: Vec<isys::input_event>,
    pub mouse: Vec<isys::input_event>,
}

impl HeldInputs {
    fn note_key(&mut self, code: u16, pressed: bool) {
        if pressed {
            self.keys.insert(code);
        } else {
            self.keys.remove(&code);
        }
    }

    fn note_mouse_button(&mut self, code: u16, pressed: bool) {
        if pressed {
            self.mouse_buttons.insert(code);
        } else {
            self.mouse_buttons.remove(&code);
        }
    }

    /// Events needed to release all currently-held inputs; clears state.
    fn drain_releases(&mut self) -> ReleaseEvents {
        let keyboard: Vec<_> = self
            .keys
            .iter()
            .map(|&code| ev(isys::EV_KEY as u16, code, 0))
            .collect();
        self.keys.clear();

        let mouse: Vec<_> = self
            .mouse_buttons
            .iter()
            .map(|&code| ev(isys::EV_KEY as u16, code, 0))
            .collect();
        self.mouse_buttons.clear();

        ReleaseEvents { keyboard, mouse }
    }
}

impl HeldPad {
    fn note_button(&mut self, code: u16, pressed: bool) {
        if pressed {
            self.buttons.insert(code);
        } else {
            self.buttons.remove(&code);
        }
    }

    fn note_analog(&mut self, active: bool) {
        self.analog_active = active;
    }

    /// Events needed to bring this pad to rest; clears state.
    fn drain_releases(&mut self) -> Vec<isys::input_event> {
        let mut gamepad: Vec<_> = self
            .buttons
            .iter()
            .map(|&code| ev(isys::EV_KEY as u16, code, 0))
            .collect();
        self.buttons.clear();

        if self.analog_active {
            // Zero all sticks and triggers.
            for &(_, abs_code) in PAD_AXES {
                gamepad.push(ev(isys::EV_ABS as u16, abs_code, 0));
            }
            for &(_, abs_code) in PAD_TRIGGERS {
                gamepad.push(ev(isys::EV_ABS as u16, abs_code, 0));
            }
            for &(_, _, abs_code) in PAD_HATS {
                gamepad.push(ev(isys::EV_ABS as u16, abs_code, 0));
            }
            self.analog_active = false;
        }
        gamepad
    }
}

/// One virtual gamepad with its own last state: two controller numbers never share
/// one (`protocol/input.md` §Gamepad index).
pub struct VirtualPad {
    handle: UInputHandle<File>,
    pub path: PathBuf,
    /// Last snapshot, for state-on-change diffing (`gp` arrives at frame rate; only
    /// transitions are emitted).
    last: Mutex<PadSnapshot>,
    held: Mutex<HeldPad>,
}

/// The virtual input devices backing one session. `Send + Sync` (only
/// `File` handles + `Mutex` state) so it can live in an `Arc` captured by the
/// DataChannel signal closure.
pub struct VirtualDevices {
    keyboard: UInputHandle<File>,
    /// Shared with the relative-mouse flush thread (writes are `&self`).
    mouse: Arc<UInputHandle<File>>,
    /// evdev node paths, for the compositor properties + container `--device`.
    pub keyboard_path: PathBuf,
    pub mouse_path: PathBuf,
    /// Indexed by controller number. Fixed at creation, because the app container's device
    /// set is: a session that adopts the runtime has these, whatever the host's setting is now.
    pub pads: Vec<VirtualPad>,
    /// The devices' fake-udev records (`(major, minor)` + serialized body),
    /// exported for the app container via `export_udev_data`.
    udev_records: Vec<((u32, u32), String)>,
    /// `(runtime_dir, session_id)` once `export_udev_data` has published the
    /// records — enough to find both the directory and its ownership marker
    /// (see [`super::udev_export`]). `None` until published, or when publish was
    /// skipped (foreign/unreadable marker). Retired explicitly by
    /// [`Self::retire_udev_export`]; `Drop` is only the backstop.
    udev_export_ids: Mutex<Option<(String, String)>>,
    /// Last absolute pointer position (output pixels) so `ma` can emit a delta on
    /// the relative virtual mouse. `None` until the first `ma` seeds it.
    last_abs: Mutex<Option<(f64, f64)>>,
    /// Fractional remainder of relative mouse motion (device pixels): uinput
    /// `REL_X`/`REL_Y` are integers, so per-message rounding quantizes sub-pixel
    /// motion inconsistently (0.4+0.4+0.4 -> 0+0+0). Accumulated across `mm`
    /// messages; only the integer part is emitted. Lock covers only the
    /// accumulate+split arithmetic, not the uinput write.
    rel_accum: Mutex<(f64, f64)>,
    /// Wheel remainders (vertical, horizontal); see `WheelAxis`.
    wheel: Mutex<(WheelAxis, WheelAxis)>,
    /// Moonlight-style relative-mouse batching state. `None` when
    /// `QUASAR_INPUT_BATCH_MS=0` (per-arrival writes, no flush thread).
    rel_flush: Option<Arc<RelFlushState>>,
    /// The dedicated relative-mouse flush thread handle, joined on drop.
    flush_thread: Option<std::thread::JoinHandle<()>>,
    /// Held-key / held-button tracking for Wolf #302: release all on disconnect
    /// or launcher↔game swap so stuck keys don't bleed across sessions or apps.
    held: Mutex<HeldInputs>,
}

#[derive(Default)]
struct PadSnapshot {
    buttons: Vec<bool>,
}

impl VirtualDevices {
    /// Create the keyboard, mouse, and the host's current number of gamepads as uinput
    /// devices and resolve their `/dev/input/eventN` nodes. `tag` disambiguates devices
    /// across sessions.
    pub fn create(tag: &str) -> Result<Self> {
        Self::create_with(tag, virtual_pads())
    }

    fn create_with(tag: &str, pads: usize) -> Result<Self> {
        let keyboard = Self::create_keyboard(tag).context("create virtual keyboard")?;
        let mouse = Self::create_mouse(tag).context("create virtual mouse")?;
        let gamepads = (0..pads)
            .map(|num| Self::create_gamepad(tag, num).context("create virtual gamepad"))
            .collect::<Result<Vec<_>>>()?;

        // Per-class udev properties so libinput classifies + binds each device.
        const KB_PROPS: &[&str] = &["ID_INPUT=1", "ID_INPUT_KEYBOARD=1"];
        const MOUSE_PROPS: &[&str] = &["ID_INPUT=1", "ID_INPUT_MOUSE=1"];
        const PAD_PROPS: &[&str] = &["ID_INPUT=1", "ID_INPUT_JOYSTICK=1"];
        let (keyboard_path, kb_dev) = resolve_and_ensure_node(&keyboard, KB_PROPS)?;
        let (mouse_path, mouse_dev) = resolve_and_ensure_node(&mouse, MOUSE_PROPS)?;
        // libinput ignores joysticks (gamepad reaches the app via the container's
        // device node, not the compositor seat), but SDL/Steam discover devices
        // via libudev, so `export_udev_data` must still publish this record.
        let mut udev_records: Vec<((u32, u32), String)> = vec![
            (kb_dev, udev_record_body(KB_PROPS)),
            (mouse_dev, udev_record_body(MOUSE_PROPS)),
        ];
        let mut pads = Vec::with_capacity(gamepads.len());
        for gamepad in gamepads {
            let (path, pad_dev) = resolve_and_ensure_node(&gamepad, PAD_PROPS)?;
            udev_records.push((pad_dev, udev_record_body(PAD_PROPS)));
            pads.push((gamepad, path));
        }

        tracing::info!(
            "virtual input devices ready: keyboard={}, mouse={}, gamepad={}",
            keyboard_path.display(),
            mouse_path.display(),
            pads.iter()
                .map(|(_, path)| path.display().to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        Ok(Self::assemble(
            (keyboard, keyboard_path),
            (mouse, mouse_path),
            pads,
            udev_records,
        ))
    }

    fn assemble(
        (keyboard, keyboard_path): (UInputHandle<File>, PathBuf),
        (mouse, mouse_path): (UInputHandle<File>, PathBuf),
        pads: Vec<(UInputHandle<File>, PathBuf)>,
        udev_records: Vec<((u32, u32), String)>,
    ) -> Self {
        // Arc so the dedicated flush thread can share the mouse handle
        // (UInputHandle::write is &self) without racing other writers on the fd.
        let mouse = Arc::new(mouse);
        let batch_ms = input_batch_ms();
        let (rel_flush, flush_thread) = if batch_ms > 0 {
            let state = Arc::new(RelFlushState::new(batch_ms));
            let thread = spawn_rel_flush_thread(state.clone(), mouse.clone(), batch_ms);
            (Some(state), Some(thread))
        } else {
            (None, None)
        };
        if let Some(s) = rel_flush.as_ref() {
            tracing::info!(
                "relative-mouse batching enabled ({} ms window, dedicated flush thread)",
                s.batch_ms
            );
        } else {
            tracing::info!("relative-mouse batching disabled (QUASAR_INPUT_BATCH_MS=0)");
        }

        VirtualDevices {
            keyboard,
            mouse,
            keyboard_path,
            mouse_path,
            pads: pads
                .into_iter()
                .map(|(handle, path)| VirtualPad {
                    handle,
                    path,
                    last: Mutex::default(),
                    held: Mutex::default(),
                })
                .collect(),
            udev_records,
            udev_export_ids: Mutex::new(None),
            last_abs: Mutex::new(None),
            rel_accum: Mutex::new((0.0, 0.0)),
            wheel: Mutex::new((WheelAxis::default(), WheelAxis::default())),
            rel_flush,
            flush_thread,
            held: Mutex::new(HeldInputs::default()),
        }
    }

    /// Every node the app container is given as a `--device`: keyboard, mouse, then the
    /// gamepads in number order.
    pub fn device_nodes(&self) -> Vec<PathBuf> {
        [&self.keyboard_path, &self.mouse_path]
            .into_iter()
            .chain(self.pads.iter().map(|pad| &pad.path))
            .cloned()
            .collect()
    }

    /// Publish this session's fake-udev records under `runtime_dir` (see
    /// [`udev_export_dir`]) so the app container can bind-mount them at
    /// `/run/udev/data`: SDL/Steam enumerate devices via libudev, not by scanning
    /// `/dev/input`, so without this the `--device`-passed gamepad is silently
    /// absent in games. World-readable (0755/0644): app containers run as
    /// arbitrary non-root UIDs.
    ///
    /// Ownership-marked: records the export's `(runtime_dir, session_id)` only
    /// once `publish` returns `Ok(Some(_))`. A publish that fails after its
    /// marker/directory already exist on disk leaves both in place with no
    /// in-process record to reclaim them — the boot sweep
    /// ([`super::udev_export::retire_all_owned`]) is what cleans those up, not
    /// [`Self::retire_udev_export`] / `Drop`.
    pub fn export_udev_data(&self, runtime_dir: &str, session_id: &str) -> Result<()> {
        let owner = crate::container_ownership::token().map_err(|e| anyhow!("owner token: {e}"))?;
        let published =
            super::udev_export::publish(runtime_dir, session_id, &owner, &self.udev_records)?;
        if published.is_some() {
            *self
                .udev_export_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some((runtime_dir.to_string(), session_id.to_string()));
        }
        Ok(())
    }

    /// Idempotent explicit retirement of this session's udev export, called from
    /// session teardown once the app container's bind mount is confirmed gone —
    /// see `session::host::SessionHost::teardown`. `Drop` calls the same path as
    /// a backstop only: `VirtualDevices` is Arc-cloned into GStreamer signal
    /// closures, so its `Drop` timing is not teardown timing.
    pub fn retire_udev_export(&self) {
        let ids = self
            .udev_export_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some((runtime_dir, session_id)) = ids {
            if let Err(e) = super::udev_export::retire(&runtime_dir, &session_id) {
                tracing::warn!(
                    token = "udev-export-retire-failed",
                    session = %session_id,
                    "retire udev export dir failed: {e:#}"
                );
            }
        }
    }

    /// Disarm the in-process retire when the app container's stop went unconfirmed: the
    /// dir and its marker are then left for the boot sweep, and the `Drop` backstop must
    /// not remove them early.
    pub fn abandon_udev_export(&self) {
        self.udev_export_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    fn create_keyboard(tag: &str) -> Result<UInputHandle<File>> {
        let h = open_uinput()?;
        h.set_evbit(EventKind::Key)?;
        h.set_evbit(EventKind::Synchronize)?;
        // Every key, but NOT buttons (exposing BTN_GAMEPAD/BTN_MOUSE would
        // misclassify this device in libinput), and never a key the HOST acts on.
        for key in keyboard_keys() {
            let _ = h.set_keybit(key);
        }
        let name = device_name("Keyboard", tag);
        h.create(&input_id(0x0001), name.as_bytes(), 0, &[])?;
        Ok(h)
    }

    fn create_mouse(tag: &str) -> Result<UInputHandle<File>> {
        let h = open_uinput()?;
        h.set_evbit(EventKind::Key)?;
        h.set_evbit(EventKind::Relative)?;
        h.set_evbit(EventKind::Synchronize)?;
        for b in [
            Key::ButtonLeft,
            Key::ButtonRight,
            Key::ButtonMiddle,
            Key::ButtonSide,
            Key::ButtonExtra,
        ] {
            h.set_keybit(b)?;
        }
        // REL-only (no ABS) so libinput reliably classifies this as a mouse;
        // absolute motion is tracked as deltas (see `mouse_move_abs`).
        for a in [
            RelativeAxis::X,
            RelativeAxis::Y,
            RelativeAxis::Wheel,
            RelativeAxis::HorizontalWheel,
            RelativeAxis::WheelHiRes,
            RelativeAxis::HorizontalWheelHiRes,
        ] {
            h.set_relbit(a)?;
        }
        let name = device_name("Mouse", tag);
        h.create(&input_id(0x0002), name.as_bytes(), 0, &[])?;
        Ok(h)
    }

    fn create_gamepad(tag: &str, num: usize) -> Result<UInputHandle<File>> {
        let h = open_uinput()?;
        h.set_evbit(EventKind::Key)?;
        h.set_evbit(EventKind::Absolute)?;
        h.set_evbit(EventKind::Synchronize)?;
        // Exactly xpad's key set: no BTN_TL2/TR2 and no BTN_DPAD_*. SDL numbers
        // buttons by key-code order, so any extra bit shifts the indices its
        // Xbox 360 mapping expects (back/start/guide would land one off).
        for &(_, code) in PAD_BUTTONS.iter() {
            // set_keybit wants a typed Key; the codes are all valid BTN_* values.
            if let Some(key) = key_from_code(code) {
                h.set_keybit(key)?;
            }
        }

        let stick = AbsoluteInfo {
            value: 0,
            minimum: STICK_MIN,
            maximum: STICK_MAX,
            fuzz: 16,
            flat: 128,
            resolution: 0,
        };
        let trigger = AbsoluteInfo {
            value: 0,
            minimum: TRIGGER_MIN,
            maximum: TRIGGER_MAX,
            fuzz: 0,
            flat: 0,
            resolution: 0,
        };
        let hat = AbsoluteInfo {
            value: 0,
            minimum: -1,
            maximum: 1,
            fuzz: 0,
            flat: 0,
            resolution: 0,
        };
        let abs = [
            AbsoluteInfoSetup {
                axis: AbsoluteAxis::X,
                info: stick,
            },
            AbsoluteInfoSetup {
                axis: AbsoluteAxis::Y,
                info: stick,
            },
            AbsoluteInfoSetup {
                axis: AbsoluteAxis::RX,
                info: stick,
            },
            AbsoluteInfoSetup {
                axis: AbsoluteAxis::RY,
                info: stick,
            },
            AbsoluteInfoSetup {
                axis: AbsoluteAxis::Z,
                info: trigger,
            },
            AbsoluteInfoSetup {
                axis: AbsoluteAxis::RZ,
                info: trigger,
            },
            // D-pad as a hat, as xpad reports it (SDL's mapping reads `h0.*`).
            AbsoluteInfoSetup {
                axis: AbsoluteAxis::Hat0X,
                info: hat,
            },
            AbsoluteInfoSetup {
                axis: AbsoluteAxis::Hat0Y,
                info: hat,
            },
        ];
        for s in &abs {
            h.set_absbit(s.axis)?;
        }
        // Best-effort: `phys` is only a label, and must never cost the session
        // its input devices (`VirtualDevices::create` failing ends the launch).
        if let Err(e) = set_phys(&h, &gamepad_phys(tag, num)) {
            tracing::warn!(
                token = "vinput-set-phys-failed",
                "gamepad phys not set (device still created): {e:#}"
            );
        }
        h.create(&gamepad_input_id(), GAMEPAD_NAME.as_bytes(), 0, &abs)?;
        Ok(h)
    }

    // ── injection ─────────────────────────────────────────────────────────────

    /// Keyboard key by raw evdev code (the browser already maps `KeyboardEvent`
    /// → evdev, see `protocol/input.md`).
    pub fn key(&self, code: u32, pressed: bool) -> Result<()> {
        let evs = [ev(isys::EV_KEY as u16, code as u16, pressed as i32), syn()];
        self.keyboard.write(&evs).context("write keyboard event")?;
        self.held.lock().unwrap().note_key(code as u16, pressed);
        Ok(())
    }

    /// Relative mouse motion (device pixels at the streamed resolution).
    /// Accumulates the fractional remainder under `rel_accum` and emits only the
    /// integer part (see `split_integer`), so long-run motion converges to the
    /// true sum instead of rounding to zero.
    pub fn mouse_move_rel(&self, dx: f64, dy: f64) -> Result<()> {
        let (ix, iy) = {
            let mut acc = self.rel_accum.lock().unwrap();
            split_integer(&mut acc, dx, dy)
        };
        if ix == 0 && iy == 0 {
            return Ok(());
        }
        match &self.rel_flush {
            // Notify the flush thread only on the first sample of a burst — a
            // non-zero pending means the thread is already sleeping and will pick
            // this up.
            Some(state) => {
                let mut pending = state.pending.lock().unwrap();
                let was_empty = pending.0 == 0 && pending.1 == 0;
                pending.0 += ix;
                pending.1 += iy;
                if was_empty {
                    state.cv.notify_one();
                }
                Ok(())
            }
            None => write_rel_frame(&self.mouse, ix, iy),
        }
    }

    /// Drain any pending relative-mouse motion immediately and write it. Called
    /// before button/key/scroll/abs events so a click lands at the cursor
    /// position the user saw. No-op with batching disabled.
    ///
    /// Writes synchronously from the caller's thread so the following non-`mm`
    /// event is guaranteed to land after the motion; the mutex ensures the delta
    /// is claimed by whichever path drains first (no double-write).
    pub fn flush_pending_rel(&self) {
        if let Some(state) = &self.rel_flush {
            let (dx, dy) = {
                let mut pending = state.pending.lock().unwrap();
                let d = *pending;
                *pending = (0, 0);
                d
            };
            if dx == 0 && dy == 0 {
                return;
            }
            // Wake the thread so it re-waits instead of staying in a stale sleep.
            state.flush_now.store(true, Ordering::Release);
            state.cv.notify_one();
            if let Err(e) = write_rel_frame(&self.mouse, dx, dy) {
                tracing::warn!(
                    token = "vinput-rel-flush-failed",
                    "flush_pending_rel write failed: {e:#}"
                );
            }
        }
    }

    /// One-shot net-zero pointer jiggle (`REL_X +1, SYN` then `REL_X -1, SYN`) as
    /// two SEPARATE uinput frames, to heal Steam Big Picture controller-focus on
    /// the first gamepad event of a controller-only session (see
    /// `docs/design/plans/2026-07-20-bpm-controller-focus-spec.md` and
    /// `super::input::InputState`). Two frames guarantee two real `REL_X` events
    /// reach the compositor, where a single coalesced `+1-1=0` frame would emit
    /// nothing; net displacement is zero and imperceptible.
    ///
    /// Bypasses `mouse_move_rel` (writes straight to the mouse handle) so it never
    /// touches `rel_accum` or the pending-batch buffer.
    pub fn pointer_nudge(&self) -> Result<()> {
        write_rel_frame(&self.mouse, 1, 0)?;
        write_rel_frame(&self.mouse, -1, 0)?;
        Ok(())
    }

    /// Absolute mouse motion in output pixels (already denormalized). The
    /// relative virtual mouse can't teleport, so this emits the delta from the
    /// last absolute position; the first sample only seeds the anchor.
    pub fn mouse_move_abs(&self, x_px: f64, y_px: f64) -> Result<()> {
        let (dx, dy) = {
            let mut last = self.last_abs.lock().unwrap();
            let delta = match *last {
                Some((lx, ly)) => (x_px - lx, y_px - ly),
                None => (0.0, 0.0),
            };
            *last = Some((x_px, y_px));
            delta
        };
        if dx != 0.0 || dy != 0.0 {
            self.mouse_move_rel(dx, dy)?;
        }
        Ok(())
    }

    /// Mouse button (Linux button code, e.g. 0x110 BTN_LEFT).
    pub fn mouse_button(&self, button: u32, pressed: bool) -> Result<()> {
        let evs = [
            ev(isys::EV_KEY as u16, button as u16, pressed as i32),
            syn(),
        ];
        self.mouse.write(&evs).context("write mouse button")?;
        self.held
            .lock()
            .unwrap()
            .note_mouse_button(button as u16, pressed);
        Ok(())
    }

    /// Scroll (hi-res wheel units, 120 per detent). `dy` is vertical, `dx`
    /// horizontal, both in the browser's `WheelEvent` sense (`protocol/input.md`):
    /// positive `dy` scrolls the content down. evdev's `REL_WHEEL` is the
    /// opposite (positive = wheel rolled away from the user = scroll up), so
    /// the vertical axis is negated here; forwarding it as-is inverted scrolling
    /// in every app (issue #350). Horizontal already agrees (positive = right).
    pub fn scroll(&self, dx: f64, dy: f64) -> Result<()> {
        let evs = {
            let mut wheel = self.wheel.lock().unwrap();
            let (v, h) = &mut *wheel;
            scroll_events(v, h, dx, dy)
        };
        if evs.is_empty() {
            return Ok(());
        }
        self.mouse.write(&evs).context("write scroll")?;
        Ok(())
    }

    /// State-on-change for gamepad `num`. `buttons`/`axes` follow the W3C Standard
    /// Gamepad layout (browser Gamepad API, `protocol/input.md`); we diff against that
    /// pad's last snapshot and emit only transitions, then one `SYN_REPORT`.
    pub fn gamepad(&self, num: usize, buttons: &[f64], axes: &[f64]) -> Result<()> {
        let pad = self
            .pads
            .get(num)
            .with_context(|| format!("no virtual gamepad {num}"))?;
        let mut last = pad.last.lock().unwrap();
        let mut evs: Vec<isys::input_event> = Vec::new();

        for &(idx, code) in PAD_BUTTONS.iter() {
            let pressed = buttons.get(idx).map(|v| *v >= 0.5).unwrap_or(false);
            let was = last.buttons.get(idx).copied().unwrap_or(false);
            if pressed != was {
                evs.push(ev(isys::EV_KEY as u16, code, pressed as i32));
            }
        }
        // Triggers (W3C buttons 6/7) -> ABS_Z/ABS_RZ (analog only, as xpad).
        for &(idx, abs_code) in PAD_TRIGGERS.iter() {
            let v = buttons.get(idx).copied().unwrap_or(0.0).clamp(0.0, 1.0);
            evs.push(ev(
                isys::EV_ABS as u16,
                abs_code,
                (v * TRIGGER_MAX as f64).round() as i32,
            ));
        }
        // D-pad (W3C buttons 12-15) -> ABS_HAT0X/HAT0Y.
        for &(neg, pos, abs_code) in PAD_HATS.iter() {
            evs.push(ev(
                isys::EV_ABS as u16,
                abs_code,
                hat_value(buttons, neg, pos),
            ));
        }
        // Sticks (W3C axes 0..=3) -> ABS_X/Y/RX/RY, scaled to signed 16-bit.
        for &(idx, abs_code) in PAD_AXES.iter() {
            let v = axes.get(idx).copied().unwrap_or(0.0).clamp(-1.0, 1.0);
            evs.push(ev(isys::EV_ABS as u16, abs_code, scale_stick(v)));
        }

        if evs.is_empty() {
            return Ok(());
        }
        evs.push(syn());
        pad.handle.write(&evs).context("write gamepad state")?;

        {
            let mut held = pad.held.lock().unwrap();
            for &(idx, code) in PAD_BUTTONS.iter() {
                let pressed = buttons.get(idx).map(|v| *v >= 0.5).unwrap_or(false);
                let was = last.buttons.get(idx).copied().unwrap_or(false);
                if pressed != was {
                    held.note_button(code, pressed);
                }
            }
            let any_trigger = PAD_TRIGGERS
                .iter()
                .any(|&(idx, _)| buttons.get(idx).copied().unwrap_or(0.0) != 0.0);
            let any_stick = PAD_AXES
                .iter()
                .any(|&(idx, _)| axes.get(idx).copied().unwrap_or(0.0) != 0.0);
            let any_hat = PAD_HATS
                .iter()
                .any(|&(neg, pos, _)| hat_value(buttons, neg, pos) != 0);
            held.note_analog(any_trigger || any_stick || any_hat);
        }

        last.buttons = (0..buttons.len()).map(|i| buttons[i] >= 0.5).collect();
        Ok(())
    }

    /// Release all currently-held keys, mouse buttons, and gamepad buttons/analogs.
    /// Called before a launcher<->game swap so a key held in one app doesn't bleed into the
    /// next.
    ///
    /// Every device is tried: one failed write is logged and the first is returned at the
    /// end, so it cannot leave the other players' pads held.
    ///
    /// The same viewer goes on: a button they still hold is not a new press for the app
    /// swapped in. For a viewer that left, use [`Self::release_viewer`].
    pub fn release_all(&self) -> Result<()> {
        self.release(false)
    }

    /// [`Self::release_all`] for a viewer that left (a disconnect, a take-over): each pad also
    /// forgets its last state, so a button the next viewer already holds is a press.
    pub fn release_viewer(&self) -> Result<()> {
        self.release(true)
    }

    fn release(&self, viewer_left: bool) -> Result<()> {
        let mut result = Ok(());
        let mut failed = |error: anyhow::Error| {
            tracing::warn!(token = "vinput-release-failed", "{error:#}");
            if result.is_ok() {
                result = Err(error);
            }
        };
        let releases = self.held.lock().unwrap().drain_releases();
        if !releases.keyboard.is_empty() {
            let mut evs = releases.keyboard;
            evs.push(syn());
            if let Err(e) = self.keyboard.write(&evs) {
                failed(anyhow::Error::new(e).context("release_all: write keyboard releases"));
            }
        }
        if !releases.mouse.is_empty() {
            let mut evs = releases.mouse;
            evs.push(syn());
            if let Err(e) = self.mouse.write(&evs) {
                failed(anyhow::Error::new(e).context("release_all: write mouse releases"));
            }
        }
        for (num, pad) in self.pads.iter().enumerate() {
            // `last` before `held`, as in `gamepad`.
            let mut last = pad.last.lock().unwrap();
            let mut held = pad.held.lock().unwrap();
            let before = held.clone();
            let mut evs = held.drain_releases();
            if !evs.is_empty() {
                evs.push(syn());
                if let Err(e) = pad.handle.write(&evs) {
                    // Still down on the device: both states stay, so the next `gp` or release
                    // can lift it.
                    *held = before;
                    failed(
                        anyhow::Error::new(e)
                            .context(format!("release_all: write gamepad {num} releases")),
                    );
                    continue;
                }
            }
            if viewer_left {
                *last = PadSnapshot::default();
            }
        }
        // Drop the fractional remainder so it doesn't bias motion in the next
        // app/session, then flush any pending batched motion so it isn't lost.
        *self.rel_accum.lock().unwrap() = (0.0, 0.0);
        *self.wheel.lock().unwrap() = (WheelAxis::default(), WheelAxis::default());
        self.flush_pending_rel();
        if result.is_ok() {
            tracing::debug!("release_all: all held inputs released");
        }
        result
    }
}

/// Exclusive hold (`EVIOCGRAB`) on one of this process's own evdev nodes
/// (one of `VirtualDevices::device_nodes`). While held, the kernel
/// delivers that device's events only to this fd — not to the host's VT
/// keyboard handler or any other reader — which matters for callers that write
/// real events outside a session (the vinput self-test / input probe run at
/// agent start, with nothing else holding these nodes). Not used on the
/// in-session path: there the compositor's own libinput open is the intended
/// exclusive reader, and this would race it.
///
/// Grab is per-open-fd; dropping (closing the fd) releases it, so there is no
/// explicit ungrab.
// Held only for Drop's close(); never read directly (RAII holder, like
// `session::console_hotplug::ConsoleHotplugWatcher`).
#[allow(dead_code)]
pub struct ExclusiveGrab(input_linux::EvdevHandle<File>);

impl ExclusiveGrab {
    /// Open `path` and take an exclusive `EVIOCGRAB`. Fails if the node can't
    /// be opened or is already grabbed — callers must not write to the device
    /// on error (see `write_if_grabbed` in `main.rs`).
    pub fn take(path: &Path) -> Result<Self> {
        let f = OpenOptions::new()
            .read(true)
            .open(path)
            .with_context(|| format!("open {} for exclusive grab", path.display()))?;
        let handle = input_linux::EvdevHandle::new(f);
        handle
            .grab(true)
            .with_context(|| format!("EVIOCGRAB {}", path.display()))?;
        Ok(Self(handle))
    }
}

impl super::teardown::UdevExport for VirtualDevices {
    fn retire(&self) {
        self.retire_udev_export();
    }

    fn abandon(&self) {
        self.abandon_udev_export();
    }
}

impl Drop for VirtualDevices {
    fn drop(&mut self) {
        // Stop the flush thread so it doesn't outlive the devices; it drains any
        // remaining pending motion on shutdown (the `stop` branch).
        if let Some(state) = &self.rel_flush {
            state.stop.store(true, Ordering::Release);
            state.cv.notify_all();
        }
        if let Some(thread) = self.flush_thread.take() {
            let _ = thread.join();
        }
        // Reading a poisoned lock here is safer than aborting during unwinding.
        self.retire_udev_export();
    }
}

#[cfg(test)]
impl VirtualDevices {
    /// Devices whose "nodes" are plain files under `dir`, so what each one was sent can be
    /// read back ([`written`]) with no uinput: `keyboard`, `mouse`, `pad0`, ...
    pub(crate) fn over_files(dir: &Path, pads: usize) -> Self {
        let device = |name: String| {
            let path = dir.join(name);
            let file = File::create(&path).unwrap();
            (UInputHandle::new(file), path)
        };
        Self::assemble(
            device("keyboard".into()),
            device("mouse".into()),
            (0..pads).map(|num| device(format!("pad{num}"))).collect(),
            Vec::new(),
        )
    }

    /// What a test-source session gets: no devices, or file-backed ones under `dir` in the
    /// number the host's setting says ([`TEST_VIRTUAL_PADS`]) when a test asks for them.
    pub(crate) fn for_test_source(dir: &str) -> Option<Arc<Self>> {
        (TEST_VIRTUAL_PADS.load(Ordering::Relaxed) > 0)
            .then(|| Arc::new(Self::over_files(Path::new(dir), virtual_pads())))
    }
}

/// Every event an [`VirtualDevices::over_files`] device was sent, as `(type, code, value)`.
#[cfg(test)]
pub(crate) fn written(path: &Path) -> Vec<(u16, u16, i32)> {
    const SIZE: usize = std::mem::size_of::<isys::input_event>();
    let bytes = std::fs::read(path).unwrap();
    let (events, torn) = bytes.as_chunks::<SIZE>();
    assert!(torn.is_empty(), "a torn event in {path:?}");
    events
        .iter()
        .map(|event| {
            let at = std::mem::offset_of!(isys::input_event, type_);
            let half = |i: usize| u16::from_ne_bytes([event[i], event[i + 1]]);
            let value = event[at + 4..at + 8].try_into().unwrap();
            (half(at), half(at + 2), i32::from_ne_bytes(value))
        })
        .collect()
}

/// The buttons and axes a device is left holding (code -> nonzero value) after `events`.
#[cfg(test)]
pub(crate) fn held_after(
    events: &[(u16, u16, i32)],
) -> std::collections::BTreeMap<(u16, u16), i32> {
    let mut state: std::collections::BTreeMap<_, _> = events
        .iter()
        .filter(|(kind, _, _)| *kind != isys::EV_SYN as u16)
        .map(|&(kind, code, value)| ((kind, code), value))
        .collect();
    state.retain(|_, value| *value != 0);
    state
}

/// Hi-res wheel units per detent (the kernel's `REL_WHEEL_HI_RES` convention).
const WHEEL_DETENT: i32 = 120;

/// One wheel axis's carried state. uinput wheel values are integers, and a
/// browser sends fractions of a detent (Firefox pixel mode is ~40-60 units a
/// notch; touch scroll is fractional). `frac` carries the sub-unit remainder of
/// the hi-res value; `partial` carries hi-res units not yet worth a whole
/// `REL_WHEEL` detent, so the coarse axis always agrees with the hi-res sum
/// (as the kernel expects) instead of rounding each message to 0 on its own.
#[derive(Default)]
struct WheelAxis {
    frac: f64,
    partial: i32,
}

impl WheelAxis {
    /// Add `delta` (hi-res units, evdev sign) and return the `(hi_res,
    /// detents)` to emit now. A direction change drops the partial detent, as
    /// hid-input does, so a reversal never has to cancel the old direction first.
    fn step(&mut self, delta: f64) -> (i32, i32) {
        let total = self.frac + delta;
        let hi = total.trunc() as i32;
        self.frac = total - hi as f64;
        if hi == 0 {
            return (0, 0);
        }
        if self.partial != 0 && (self.partial > 0) != (hi > 0) {
            self.partial = 0;
        }
        self.partial += hi;
        let detents = self.partial / WHEEL_DETENT;
        self.partial -= detents * WHEEL_DETENT;
        (hi, detents)
    }
}

/// The evdev frame for one `ms` message (wire sign → evdev sign, see
/// [`VirtualDevices::scroll`]), `SYN_REPORT`-terminated; empty when the
/// message adds up to less than one hi-res unit on both axes. Pure, so the
/// sign and accumulation are unit-testable without uinput.
fn scroll_events(
    vertical: &mut WheelAxis,
    horizontal: &mut WheelAxis,
    dx: f64,
    dy: f64,
) -> Vec<isys::input_event> {
    let mut evs = Vec::with_capacity(5);
    let axes = [
        (vertical.step(-dy), isys::REL_WHEEL_HI_RES, isys::REL_WHEEL),
        (
            horizontal.step(dx),
            isys::REL_HWHEEL_HI_RES,
            isys::REL_HWHEEL,
        ),
    ];
    for ((hi, detents), hi_code, code) in axes {
        if hi != 0 {
            evs.push(ev(isys::EV_REL as u16, hi_code as u16, hi));
        }
        if detents != 0 {
            evs.push(ev(isys::EV_REL as u16, code as u16, detents));
        }
    }
    if !evs.is_empty() {
        evs.push(syn());
    }
    evs
}

/// Scale a W3C axis value (-1.0..=1.0) onto signed 16-bit stick range.
fn scale_stick(v: f64) -> i32 {
    if v >= 0.0 {
        (v * STICK_MAX as f64).round() as i32
    } else {
        (-v * STICK_MIN as f64).round() as i32
    }
}

/// W3C Standard Gamepad button index → evdev BTN_* code (digital buttons),
/// in the `xpad` convention the Xbox 360 identity promises (`gamepad_input_id`).
/// xpad emits `BTN_X`/`BTN_Y` for the Xbox X/Y buttons, and those alias
/// `BTN_NORTH`/`BTN_WEST`: the *positional* reading of the names
/// (`Documentation/input/gamepad.rst`) is the opposite, and following it is
/// what swapped X and Y in Steam (issue #348). Do not "correct" these two.
const PAD_BUTTONS: &[(usize, u16)] = &[
    (0, isys::BTN_SOUTH as u16),   // A     (BTN_A)
    (1, isys::BTN_EAST as u16),    // B     (BTN_B)
    (2, isys::BTN_NORTH as u16),   // X     (BTN_X, as xpad)
    (3, isys::BTN_WEST as u16),    // Y     (BTN_Y, as xpad)
    (4, isys::BTN_TL as u16),      // LB
    (5, isys::BTN_TR as u16),      // RB
    (8, isys::BTN_SELECT as u16),  // Back/View
    (9, isys::BTN_START as u16),   // Start/Menu
    (10, isys::BTN_THUMBL as u16), // L3
    (11, isys::BTN_THUMBR as u16), // R3
    (16, isys::BTN_MODE as u16),   // Guide
];

/// W3C trigger button index → ABS axis code. Analog only: xpad has no digital
/// trigger buttons, and adding BTN_TL2/TR2 would shift SDL's button indices.
const PAD_TRIGGERS: &[(usize, u16)] = &[
    (6, isys::ABS_Z as u16),  // LT
    (7, isys::ABS_RZ as u16), // RT
];

/// D-pad: (W3C negative-direction button, positive-direction button, hat
/// axis). xpad reports the d-pad as `ABS_HAT0X`/`HAT0Y` (-1/0/1), up and left
/// negative.
const PAD_HATS: &[(usize, usize, u16)] = &[
    (14, 15, isys::ABS_HAT0X as u16), // left / right
    (12, 13, isys::ABS_HAT0Y as u16), // up / down
];

/// Hat axis value from a pair of opposing W3C d-pad buttons. Both held (a
/// worn pad, or a remapped keyboard) cancel to centred rather than favouring
/// one side.
fn hat_value(buttons: &[f64], neg: usize, pos: usize) -> i32 {
    let held = |i: usize| buttons.get(i).is_some_and(|v| *v >= 0.5);
    held(pos) as i32 - held(neg) as i32
}

/// W3C axis index → evdev ABS axis code (sticks).
const PAD_AXES: &[(usize, u16)] = &[
    (0, isys::ABS_X as u16),  // left stick X
    (1, isys::ABS_Y as u16),  // left stick Y
    (2, isys::ABS_RX as u16), // right stick X
    (3, isys::ABS_RY as u16), // right stick Y
];

/// Keys the virtual keyboard never declares, because the HOST acts on them. This
/// device is a real keyboard to the host kernel: its console handlers (`kbd`,
/// `sysrq`) and logind attach to every keyboard, so a declared SysRq would give a
/// session the host's Magic SysRq (reboot, crash), and a power, sleep or radio key
/// would reach logind and rfkill. The input core drops events for undeclared keys, so
/// leaving them out closes that path whatever the client sends. No game needs them.
const HOST_ONLY_KEYS: &[Key] = &[
    Key::Sysrq,
    Key::Power,
    Key::Power2,
    Key::Sleep,
    Key::Suspend,
    Key::Wakeup,
    Key::Rfkill,
    Key::WLAN,
    Key::Bluetooth,
    Key::WWAN,
    Key::UWB,
];

/// The keys the virtual keyboard declares: every key, no buttons, no host-only key.
fn keyboard_keys() -> impl Iterator<Item = Key> {
    <Key as input_linux::enum_iterator::IterableEnum>::iter()
        .filter(|k| k.is_key() && !HOST_ONLY_KEYS.contains(k))
}

/// Map a raw BTN_* code to the typed `Key` needed for `set_keybit`.
fn key_from_code(code: u16) -> Option<Key> {
    <Key as input_linux::enum_iterator::IterableEnum>::iter().find(|k| *k as u16 == code)
}

/// Real-kernel uinput tests, `#[ignore]`d (`make test-uinput`).
#[cfg(test)]
mod uinput_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Security: a session's keyboard never declares a key the host acts on (Magic
    /// SysRq, power, sleep, radio), so the host kernel and logind never see one.
    #[test]
    fn the_virtual_keyboard_declares_no_key_the_host_acts_on() {
        let declared: Vec<Key> = keyboard_keys().collect();
        for key in HOST_ONLY_KEYS {
            assert!(!declared.contains(key), "{key:?} is declared");
        }
        assert!(!declared.iter().any(|k| *k as u16 == 99), "KEY_SYSRQ");
        assert!(declared.contains(&Key::A) && declared.contains(&Key::LeftAlt));
        assert!(!declared.iter().any(|k| !k.is_key()), "no buttons");
    }

    /// #401: the host's node is waited for, never made or removed.
    #[test]
    fn a_host_node_is_waited_for_and_never_made_or_removed() {
        let short = std::time::Duration::from_millis(60);
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("event42");
        let err = wait_for_host_node(&missing, 13, 106, short).unwrap_err();
        assert!(err.to_string().contains("did not appear"), "{err}");
        assert!(!missing.exists(), "nothing is created");

        let artifact = dir.path().join("event43");
        std::fs::write(&artifact, b"x").unwrap();
        let err = wait_for_host_node(&artifact, 13, 107, short).unwrap_err();
        assert!(
            err.to_string().contains("not the host's input node"),
            "{err}"
        );
        assert!(artifact.exists(), "nothing on the host's side is removed");

        // A real character device with the right numbers: /dev/null stands in.
        let null = Path::new("/dev/null");
        let rdev = std::fs::metadata(null).unwrap().rdev();
        let (maj, min) = (libc::major(rdev), libc::minor(rdev));
        wait_for_host_node(null, maj, min, short).unwrap();
        assert!(wait_for_host_node(null, maj, min + 1, short).is_err());
    }

    #[test]
    fn device_names_are_session_tagged_and_unique() {
        let a = "sess-a";
        let b = "sess-b";
        for kind in ["Keyboard", "Mouse"] {
            assert!(device_name(kind, a).contains(a));
            assert!(device_name(kind, a).contains(kind));
            assert_ne!(device_name(kind, a), device_name(kind, b));
        }
        // The gamepad carries its tag in `phys` instead of the name.
        assert_eq!(gamepad_phys(a, 0), "quasar/sess-a/input0");
        assert_ne!(gamepad_phys(a, 0), gamepad_phys(b, 0));
        assert_ne!(gamepad_phys(a, 0), gamepad_phys(a, 1));
    }

    #[test]
    fn the_pad_setting_is_one_to_four_and_anything_else_warns_and_is_one() {
        for (raw, want) in [
            (None, 1),
            (Some(""), 1),
            (Some("1"), 1),
            (Some("2"), 2),
            (Some(" 4 "), 4),
        ] {
            let lines = crate::test_log::logged(|| assert_eq!(parse_virtual_pads(raw), want));
            assert!(lines.is_empty(), "{raw:?}: {lines:?}");
        }
        for raw in ["0", "5", "-1", "2.0", "two", "99999999999999999999999"] {
            let lines = crate::test_log::logged(|| assert_eq!(parse_virtual_pads(Some(raw)), 1));
            assert_eq!(lines.len(), 1, "{raw:?}: {lines:?}");
            assert!(lines[0].contains("WARN") && lines[0].contains("virtual-pads-invalid"));
        }
    }

    /// `n = 1` is what sessions had before the setting: these three nodes in this order, and
    /// these exact events for a press, an unchanged state and a release-all.
    #[test]
    fn one_pad_is_the_device_list_and_the_events_from_before_the_setting() {
        let dir = tempfile::tempdir().unwrap();
        let devs = VirtualDevices::over_files(dir.path(), 1);
        let node = |name: &str| dir.path().join(name);
        assert_eq!(
            devs.device_nodes(),
            [node("keyboard"), node("mouse"), node("pad0")]
        );

        let mut buttons = [0.0; 17];
        buttons[0] = 1.0;
        let axes = [0.0, 1.0, 0.0, 0.0];
        devs.gamepad(0, &buttons, &axes).unwrap();
        devs.gamepad(0, &buttons, &axes).unwrap();
        devs.release_all().unwrap();
        let key = |value| (isys::EV_KEY as u16, isys::BTN_SOUTH as u16, value);
        let abs = |code: i32, value| (isys::EV_ABS as u16, code as u16, value);
        let analog = [
            abs(isys::ABS_Z, 0),
            abs(isys::ABS_RZ, 0),
            abs(isys::ABS_HAT0X, 0),
            abs(isys::ABS_HAT0Y, 0),
            abs(isys::ABS_X, 0),
            abs(isys::ABS_Y, 32767),
            abs(isys::ABS_RX, 0),
            abs(isys::ABS_RY, 0),
        ];
        let syn = (isys::EV_SYN as u16, isys::SYN_REPORT as u16, 0);
        let mut want = vec![key(1)];
        want.extend(analog);
        want.push(syn);
        want.extend(analog);
        want.push(syn);
        want.push(key(0));
        want.extend(
            [
                isys::ABS_X,
                isys::ABS_Y,
                isys::ABS_RX,
                isys::ABS_RY,
                isys::ABS_Z,
                isys::ABS_RZ,
                isys::ABS_HAT0X,
                isys::ABS_HAT0Y,
            ]
            .map(|code| abs(code, 0)),
        );
        want.push(syn);
        assert_eq!(written(&devs.pads[0].path), want);
    }

    /// Each pad diffs against its own last state, and `release_all` (a peer leaving, a
    /// take-over, a swap) rests every pad and takes none away.
    #[test]
    fn pads_keep_their_own_state_and_all_rest_together() {
        let dir = tempfile::tempdir().unwrap();
        let devs = VirtualDevices::over_files(dir.path(), 4);
        assert_eq!(devs.device_nodes().len(), 6);
        for num in 0..4 {
            let mut buttons = [0.0; 17];
            buttons[num] = 1.0;
            devs.gamepad(num, &buttons, &[0.5]).unwrap();
        }
        for (num, pad) in devs.pads.iter().enumerate() {
            let held = held_after(&written(&pad.path));
            let button = (isys::EV_KEY as u16, PAD_BUTTONS[num].1);
            let stick = (isys::EV_ABS as u16, isys::ABS_X as u16);
            assert_eq!(
                held.keys().copied().collect::<Vec<_>>(),
                [button, stick],
                "pad {num}"
            );
        }
        devs.release_all().unwrap();
        assert_eq!(devs.pads.len(), 4);
        for pad in &devs.pads {
            assert!(held_after(&written(&pad.path)).is_empty());
        }
        assert!(devs.gamepad(4, &[1.0], &[]).is_err());
    }

    /// A button down when a viewer leaves is a new press if the next viewer holds it, also
    /// when an app swap had already brought the pad to rest.
    #[test]
    fn a_button_held_across_a_take_over_is_pressed_again() {
        for swapped_before in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let devs = VirtualDevices::over_files(dir.path(), 2);
            for num in 0..2 {
                devs.gamepad(num, &[1.0], &[]).unwrap();
            }
            if swapped_before {
                devs.release_all().unwrap();
            }
            devs.release_viewer().unwrap();
            for (num, pad) in devs.pads.iter().enumerate() {
                assert!(held_after(&written(&pad.path)).is_empty());
                devs.gamepad(num, &[1.0], &[]).unwrap();
                assert_eq!(held_after(&written(&pad.path)).len(), 1, "pad {num}");
            }
        }
    }

    /// The app swapped in does not see a button the player pressed in the previous one,
    /// until they let go and press it again.
    #[test]
    fn a_button_held_across_an_app_swap_is_not_pressed_again() {
        let dir = tempfile::tempdir().unwrap();
        let devs = VirtualDevices::over_files(dir.path(), 2);
        for num in 0..2 {
            devs.gamepad(num, &[1.0], &[]).unwrap();
        }
        devs.release_all().unwrap();
        for (num, pad) in devs.pads.iter().enumerate() {
            devs.gamepad(num, &[1.0], &[]).unwrap();
            assert!(held_after(&written(&pad.path)).is_empty(), "pad {num}");
            devs.gamepad(num, &[0.0], &[]).unwrap();
            devs.gamepad(num, &[1.0], &[]).unwrap();
            assert_eq!(held_after(&written(&pad.path)).len(), 1, "pad {num}");
        }
    }

    /// A button whose release could not be written is still down on the device, whoever asked:
    /// the next state without it lifts it.
    #[test]
    fn a_failed_release_leaves_the_button_for_the_next_state_to_lift() {
        for release in [VirtualDevices::release_all, VirtualDevices::release_viewer] {
            let dir = tempfile::tempdir().unwrap();
            let mut devs = VirtualDevices::over_files(dir.path(), 1);
            devs.gamepad(0, &[1.0], &[]).unwrap();
            let read_only = File::open(&devs.pads[0].path).unwrap();
            let working = std::mem::replace(&mut devs.pads[0].handle, UInputHandle::new(read_only));
            release(&devs).unwrap_err();
            devs.pads[0].handle = working;
            assert_eq!(held_after(&written(&devs.pads[0].path)).len(), 1);
            devs.gamepad(0, &[0.0], &[]).unwrap();
            assert!(held_after(&written(&devs.pads[0].path)).is_empty());
        }
    }

    /// Pads that refuse the write are each logged, the first is the error, and the others
    /// are still brought to rest.
    #[test]
    fn a_pad_that_cannot_be_released_does_not_keep_the_others_held() {
        let dir = tempfile::tempdir().unwrap();
        let mut devs = VirtualDevices::over_files(dir.path(), 4);
        for num in 0..4 {
            devs.gamepad(num, &[1.0], &[]).unwrap();
        }
        for num in [0, 2] {
            let read_only = File::open(&devs.pads[num].path).unwrap();
            devs.pads[num].handle = UInputHandle::new(read_only);
        }
        let mut result = Ok(());
        let lines = crate::test_log::logged(|| result = devs.release_all());
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("gamepad 0"), "{error}");
        let failures: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("vinput-release-failed"))
            .collect();
        assert_eq!(failures.len(), 2, "{lines:?}");
        assert!(failures[1].contains("gamepad 2"), "{lines:?}");
        for num in [1, 3] {
            assert!(
                held_after(&written(&devs.pads[num].path)).is_empty(),
                "pad {num}"
            );
        }
    }

    /// uinput rejects a name of `UINPUT_MAX_NAME_SIZE` (80, NUL included) or
    /// more, and the tag is a session UUID.
    #[test]
    fn session_tagged_device_names_fit_uinput() {
        let tag = "00000000-0000-0000-0000-000000000000";
        for kind in ["Keyboard", "Mouse"] {
            assert!(device_name(kind, tag).len() < 80);
        }
        assert!(GAMEPAD_NAME.len() < 80);
    }

    /// The request number must be the kernel's `UI_SET_PHYS`
    /// (`_IOW('U', 108, char *)`), not input_linux's 1-byte variant.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn ui_set_phys_matches_the_kernel_request_number() {
        assert_eq!(UI_SET_PHYS, 0x4008_556c);
        // input_linux's `ui_set_phys` sizes the argument as one byte.
        assert_ne!(UI_SET_PHYS, 0x4001_556c);
    }

    /// The gamepad name is stable across sessions (SDL folds it into the
    /// controller GUID) and keeps the prefix the console input check excludes by.
    #[test]
    fn gamepad_name_is_stable_and_keeps_the_virtual_prefix() {
        assert!(GAMEPAD_NAME.contains("Quasar Virtual"));
        assert!(!GAMEPAD_NAME.contains('['), "no session tag in the name");
    }

    /// Issue #348: each W3C button lands on the evdev code xpad emits for it.
    /// X/Y in particular are BTN_NORTH/BTN_WEST (== BTN_X/BTN_Y), not the
    /// positional reading, or SDL/Steam swap them.
    #[test]
    fn pad_buttons_follow_xpad_codes() {
        let expect: &[(usize, u16)] = &[
            (0, isys::BTN_A as u16),
            (1, isys::BTN_B as u16),
            (2, isys::BTN_X as u16),
            (3, isys::BTN_Y as u16),
            (4, isys::BTN_TL as u16),
            (5, isys::BTN_TR as u16),
            (8, isys::BTN_SELECT as u16),
            (9, isys::BTN_START as u16),
            (10, isys::BTN_THUMBL as u16),
            (11, isys::BTN_THUMBR as u16),
            (16, isys::BTN_MODE as u16),
        ];
        assert_eq!(PAD_BUTTONS, expect);
        assert_eq!(isys::BTN_X, isys::BTN_NORTH);
        assert_eq!(isys::BTN_Y, isys::BTN_WEST);
        assert_eq!(
            PAD_TRIGGERS,
            &[(6, isys::ABS_Z as u16), (7, isys::ABS_RZ as u16)]
        );
        assert_eq!(
            PAD_AXES,
            &[
                (0, isys::ABS_X as u16),
                (1, isys::ABS_Y as u16),
                (2, isys::ABS_RX as u16),
                (3, isys::ABS_RY as u16),
            ]
        );
    }

    /// SDL numbers a Linux joystick's buttons in key-code order and its Xbox 360
    /// mapping reads `a:b0,b:b1,x:b2,y:b3,leftshoulder:b4,rightshoulder:b5,
    /// back:b6,start:b7,guide:b8,leftstick:b9,rightstick:b10`. The key set the
    /// device exposes must reproduce exactly that order.
    #[test]
    fn pad_key_order_matches_sdl_xbox360_mapping() {
        let mut codes: Vec<(u16, usize)> = PAD_BUTTONS.iter().map(|&(i, c)| (c, i)).collect();
        codes.sort();
        let w3c_by_sdl_index: Vec<usize> = codes.into_iter().map(|(_, i)| i).collect();
        // A, B, X, Y, LB, RB, Back, Start, Guide, L3, R3
        assert_eq!(w3c_by_sdl_index, vec![0, 1, 2, 3, 4, 5, 8, 9, 16, 10, 11]);
    }

    /// D-pad buttons fold onto the hat: up/left negative, opposing presses
    /// cancel, missing indices read as released.
    #[test]
    fn dpad_buttons_map_to_hat() {
        let mut b = vec![0.0; 17];
        assert_eq!(hat_value(&b, 12, 13), 0);
        b[12] = 1.0;
        assert_eq!(hat_value(&b, 12, 13), -1, "up");
        b[13] = 1.0;
        assert_eq!(hat_value(&b, 12, 13), 0, "up+down cancel");
        b[12] = 0.0;
        assert_eq!(hat_value(&b, 12, 13), 1, "down");
        assert_eq!(hat_value(&[], 14, 15), 0, "short button array");
        assert_eq!(
            PAD_HATS,
            &[
                (14, 15, isys::ABS_HAT0X as u16),
                (12, 13, isys::ABS_HAT0Y as u16),
            ]
        );
    }

    /// Press-then-release leaves nothing held; a second drain is empty.
    #[test]
    fn press_then_release_leaves_nothing_held() {
        let mut h = HeldInputs::default();
        h.note_key(30, true);
        h.note_key(30, false);
        let r = h.drain_releases();
        assert!(
            r.keyboard.is_empty(),
            "key released before drain → nothing to emit"
        );
        assert!(r.mouse.is_empty());
    }

    /// Keys held at drain time appear in the keyboard release list; a second
    /// drain returns empty (state cleared).
    #[test]
    fn held_keys_appear_in_drain_and_state_is_cleared() {
        let mut h = HeldInputs::default();
        h.note_key(30, true);
        h.note_key(42, true);
        h.note_key(42, false);
        let r = h.drain_releases();
        assert_eq!(r.keyboard.len(), 1);
        assert_eq!(r.keyboard[0].code, 30);
        assert_eq!(r.keyboard[0].value, 0, "release event has value=0");

        let r2 = h.drain_releases();
        assert!(r2.keyboard.is_empty());
    }

    /// Mouse buttons follow the same rule as keyboard keys.
    #[test]
    fn held_mouse_buttons_appear_in_drain() {
        let mut h = HeldInputs::default();
        h.note_mouse_button(0x110, true);
        h.note_mouse_button(0x111, true);
        h.note_mouse_button(0x111, false);
        let r = h.drain_releases();
        assert_eq!(r.mouse.len(), 1);
        assert_eq!(r.mouse[0].code, 0x110);
        assert_eq!(r.mouse[0].value, 0);
        assert!(r.keyboard.is_empty());
    }

    /// Held pad buttons and active analog both appear; analog zeros come after
    /// the button releases in the gamepad list.
    #[test]
    fn pad_buttons_and_analog_appear_in_drain() {
        let mut h = HeldPad::default();
        h.note_button(isys::BTN_SOUTH as u16, true);
        h.note_analog(true);
        let r = h.drain_releases();

        let btn_releases: Vec<_> = r
            .iter()
            .filter(|e| e.type_ == isys::EV_KEY as u16)
            .collect();
        assert_eq!(btn_releases.len(), 1);
        assert_eq!(btn_releases[0].code, isys::BTN_SOUTH as u16);
        assert_eq!(btn_releases[0].value, 0);

        let abs_zeros: Vec<_> = r
            .iter()
            .filter(|e| e.type_ == isys::EV_ABS as u16)
            .collect();
        assert_eq!(
            abs_zeros.len(),
            PAD_AXES.len() + PAD_TRIGGERS.len() + PAD_HATS.len()
        );
        assert!(abs_zeros.iter().all(|e| e.value == 0));

        let r2 = h.drain_releases();
        assert!(r2.is_empty());
    }

    /// When analog_active is false, no ABS zeroes are emitted.
    #[test]
    fn no_analog_events_when_analog_was_not_active() {
        let mut h = HeldPad::default();
        h.note_button(isys::BTN_EAST as u16, true);
        h.note_analog(false);
        let r = h.drain_releases();
        let abs_events: Vec<_> = r
            .iter()
            .filter(|e| e.type_ == isys::EV_ABS as u16)
            .collect();
        assert!(
            abs_events.is_empty(),
            "no ABS zeroes when analog was never active"
        );
    }

    /// Collapse a scroll frame to `(code, value)` pairs, SYN excluded.
    fn rel(evs: &[isys::input_event]) -> Vec<(i32, i32)> {
        evs.iter()
            .filter(|e| e.type_ == isys::EV_REL as u16)
            .map(|e| (e.code as i32, e.value))
            .collect()
    }

    /// Issue #350: a browser scroll-down (positive deltaY) must reach evdev as
    /// a negative wheel value; horizontal keeps its sign.
    #[test]
    fn scroll_down_is_negative_wheel_and_horizontal_keeps_sign() {
        let (mut v, mut h) = (WheelAxis::default(), WheelAxis::default());
        let evs = scroll_events(&mut v, &mut h, 0.0, 120.0);
        assert_eq!(
            rel(&evs),
            vec![(isys::REL_WHEEL_HI_RES, -120), (isys::REL_WHEEL, -1)]
        );
        assert_eq!(evs.last().unwrap().type_, isys::EV_SYN as u16);

        let evs = scroll_events(&mut v, &mut h, 0.0, -120.0);
        assert_eq!(
            rel(&evs),
            vec![(isys::REL_WHEEL_HI_RES, 120), (isys::REL_WHEEL, 1)],
            "scroll up = wheel away from the user = positive"
        );

        let evs = scroll_events(&mut v, &mut h, 120.0, 0.0);
        assert_eq!(
            rel(&evs),
            vec![(isys::REL_HWHEEL_HI_RES, 120), (isys::REL_HWHEEL, 1)]
        );
    }

    /// Small deltas (Firefox pixel mode, ~48 a notch) accumulate into whole
    /// detents instead of each rounding to 0, and REL_WHEEL always matches the
    /// hi-res sum.
    #[test]
    fn small_scroll_deltas_accumulate_into_detents() {
        let (mut v, mut h) = (WheelAxis::default(), WheelAxis::default());
        let mut hi_sum = 0;
        let mut detents = 0;
        for _ in 0..5 {
            for (code, value) in rel(&scroll_events(&mut v, &mut h, 0.0, 48.0)) {
                if code == isys::REL_WHEEL_HI_RES {
                    hi_sum += value;
                } else if code == isys::REL_WHEEL {
                    detents += value;
                }
            }
        }
        assert_eq!(hi_sum, -240);
        assert_eq!(detents, -2, "240 hi-res units = 2 detents, none dropped");
    }

    /// Fractional deltas carry their remainder; reversing direction drops the
    /// partial detent so the first notch the other way is not swallowed.
    #[test]
    fn scroll_carries_fractions_and_resets_on_reversal() {
        let (mut v, mut h) = (WheelAxis::default(), WheelAxis::default());
        assert!(scroll_events(&mut v, &mut h, 0.0, 0.4).is_empty());
        assert!(scroll_events(&mut v, &mut h, 0.0, 0.4).is_empty());
        assert_eq!(
            rel(&scroll_events(&mut v, &mut h, 0.0, 0.4)),
            vec![(isys::REL_WHEEL_HI_RES, -1)],
            "0.4 x 3 reaches one hi-res unit"
        );

        let (mut v, mut h) = (WheelAxis::default(), WheelAxis::default());
        scroll_events(&mut v, &mut h, 0.0, 100.0); // 100 down, no detent yet
        assert_eq!(
            rel(&scroll_events(&mut v, &mut h, 0.0, -120.0)),
            vec![(isys::REL_WHEEL_HI_RES, 120), (isys::REL_WHEEL, 1)],
            "a full notch up after a partial down is a full detent up"
        );
    }

    /// Sub-pixel samples sum across messages instead of being rounded to zero.
    /// 0.4+0.4+0.4 must reach 1, not 0 (the per-message `round()` failure mode).
    #[test]
    fn split_integer_accumulates_subpixel_motion() {
        let mut acc = (0.0_f64, 0.0_f64);
        let mut total = (0, 0);
        for _ in 0..3 {
            let (ix, iy) = split_integer(&mut acc, 0.4, 0.4);
            total.0 += ix;
            total.1 += iy;
        }
        assert_eq!(total, (1, 1), "three 0.4 samples accumulate to 1, not 0");
        assert!(
            (acc.0 - 0.2).abs() < 1e-9,
            "remainder carried: ax={}",
            acc.0
        );
        assert!(
            (acc.1 - 0.2).abs() < 1e-9,
            "remainder carried: ay={}",
            acc.1
        );
    }

    /// Negative sub-pixel motion accumulates the same way; `trunc()` toward zero
    /// keeps the remainder negative so a follow-up same-direction sample reaches
    /// the next integer (not zero-biased).
    #[test]
    fn split_integer_handles_negative_motion() {
        let mut acc = (0.0_f64, 0.0_f64);
        let mut total = (0, 0);
        for _ in 0..3 {
            let (ix, iy) = split_integer(&mut acc, -0.4, -0.4);
            total.0 += ix;
            total.1 += iy;
        }
        assert_eq!(total, (-1, -1), "three -0.4 samples reach -1");
        assert!(
            (acc.0 + 0.2).abs() < 1e-9,
            "negative remainder carried: ax={}",
            acc.0
        );
    }

    /// Integer motion passes through unchanged and leaves no remainder.
    #[test]
    fn split_integer_passes_integer_motion_through() {
        let mut acc = (0.0_f64, 0.0_f64);
        let (ix, iy) = split_integer(&mut acc, 5.0, -3.0);
        assert_eq!((ix, iy), (5, -3));
        assert!(
            acc.0.abs() < 1e-9 && acc.1.abs() < 1e-9,
            "no remainder for integers"
        );
    }

    /// A long run of small same-direction samples converges to the true sum with
    /// at most ~1 unit of error (the carried remainder), never drifting.
    #[test]
    fn split_integer_converges_over_many_samples() {
        let mut acc = (0.0_f64, 0.0_f64);
        let mut total = (0_i32, 0_i32);
        for _ in 0..1000 {
            let (ix, iy) = split_integer(&mut acc, 0.1, 0.1);
            total.0 += ix;
            total.1 += iy;
        }
        assert!(
            (total.0 - 100).abs() <= 1 && (total.1 - 100).abs() <= 1,
            "converges to ~100, got {total:?}"
        );
    }
}
