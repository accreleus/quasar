//! How a session end releases the app container, the PulseAudio sidecar and the
//! fake-udev export. One decision for every terminal path (intentional stop,
//! idle reap, peer disconnect, app exit, encode failure, and a live agent's
//! grace-window stop — the same path a `host_lost` row takes when this process
//! is still up).
//!
//! A killed agent never reaches this code. That case is the boot sweep
//! (`udev_export::retire_all_owned` and `retire_audio_sidecars`), which runs
//! only where "ours" implies "dead".
//!
//! # Two different `Busy`s
//!
//! The runtime client is single-flight-bounded (`max_in_flight`). Its
//! *admission* `Busy` (`RuntimeClient::submit_owned`, a refused
//! `try_acquire_owned`) is returned synchronously and never asked the engine,
//! so it costs nothing and writes nothing.
//!
//! `docker::application::cleanup` and `docker::helpers::cleanup` also return
//! `Busy`, and that one is NOT free: the journal already holds `Stopping`, a
//! `docker stop` has already been waited out (`QUASAR_APP_STOP_TIMEOUT_SECS`,
//! default 10 s) and the container was still `Running` on the inspect that
//! followed. Retrying it is still correct — stop is idempotent and this exact
//! durable identity is what must be re-driven — but a retry of *that* costs a
//! full stop timeout plus two inspects.
//!
//! Both must be retried and neither may be recorded as an unconfirmed stop:
//! that latch abandons the udev export and, on the sidecar, suppresses the only
//! retry (routine audio recovery will not stop a sidecar whose journal is still
//! `Running`). Because the second kind is expensive, the retry loop is bounded
//! by wall clock — [`RetryBudget`] — and not by an attempt count alone.
//!
//! # What one session end may spend
//!
//! [`STOP_RETRY_BUDGET`] is the whole allowance for *retrying*, shared by every
//! release call in one session end: `AppSource::teardown`, `AppSource::drop`,
//! `SessionResources::drop` and the sidecar's own `Drop`. Once it is spent every
//! later call makes exactly one attempt and returns. So the worst case for a
//! session whose runtime client is persistently busy is [`STOP_RETRY_BUDGET`] of
//! waiting in total, plus at most one in-flight engine call per release call
//! (each bounded by the runtime client's own `RuntimeConfig::deadline`) — not a
//! fresh budget per call.
//!
//! The budget is armed at the first pause, so the first attempt of the session
//! end is always made in full, and so a session that never has to retry never
//! starts its clock.
//!
//! A swap is not a session end: `AppSource::stop_app_container` takes its own
//! [`STOP_RETRY_BUDGET`] per swap, because a swap an hour before the session
//! ends must not spend the allowance the session end needs.
//!
//! # The teardown bound
//!
//! One deadline covers a whole session end, [`TEARDOWN_BOUND`] from the stop
//! request: `agent-api.md` (amendment 124). The agent starts it on `session_stop`,
//! the runner when it ends the session itself, and whichever comes second reads
//! the first one's ([`deadline`]). The wait for a game's exit cloud sync is the
//! one long step that can be shortened, so it takes what the deadline leaves
//! ([`step_allowance`], less [`after_quit_reserve`]). An engine call and a pipeline
//! NULL cannot be interrupted from their own thread: past the deadline the agent's
//! sweep stops the runtime's containers itself ([`kill_due`]), again every
//! [`KILL_RETRY`] while the runner has not finished (it can still start one), and
//! reports nothing until it has, so nothing is reported free that is not.
//!
//! # Audio ordering
//!
//! The sidecar is stopped from inside the release, which is before the runner's
//! `audio_pipeline.finish()`: `pulsesrc` is still PLAYING when its server dies.
//! That order is what keeps `finish()` from waiting on the server. On its way to
//! NULL `pulsesrc` flushes its stream and waits for the reply: a dead server
//! fails the context and ends the wait, a server that is alive but frozen holds
//! it for libpulse's reply timeout. Measured with the session's PipeWire config,
//! that NULL takes under 1 ms against a dead server, 1–3 ms against a live one
//! and 30 s against a frozen one, 90 s with the mic's `pulsesink`. So a session
//! end never finishes the audio pipeline ahead of the release. A takeover has to
//! take the old one to NULL under a live server, so it does that and builds the
//! new one off the runner thread, waiting a bounded time (`runner::replace_audio`, #613).
//!
//! The price is one error: `pulsesrc` posts `Disconnected: Connection terminated`
//! when its server goes. `runner::stop_source` stops reporting from the audio bus
//! before the release (#588); the same error on a live session is the dead sound
//! server signal and is still logged (`audio_health::watch_bus`). Guarded by
//! `takeover_tests::a_session_end_does_not_report_its_sound_server_stopping`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::runtime::ErrorKind;

/// The whole of one session end, from the stop request to the terminal report
/// (`agent-api.md`, amendment 124). The control plane's `agentTeardownBound`
/// (`control-plane/internal/session/teardown_timeout.go`) is the same number.
pub const TEARDOWN_BOUND: Duration = Duration::from_secs(90);

/// Kept back from the game-quit wait for what follows it: a container stop of
/// `stop_timeout` (`QUASAR_APP_STOP_TIMEOUT_SECS`), [`STOP_RETRY_BUDGET`] and one
/// more stop. 32 s at the default. At 39 s it equals the bound and the quit wait
/// gets nothing; above that the forced stop at the deadline can cut the grace short.
pub fn after_quit_reserve(stop_timeout: Duration) -> Duration {
    stop_timeout * 2 + STOP_RETRY_BUDGET
}

/// How long after a forced container stop ends the sweep may start another.
const KILL_RETRY: Duration = Duration::from_secs(30);

struct Clock {
    deadline: Instant,
    /// When the sweep may next force the containers; `None` while one runs.
    next_kill: Option<Instant>,
    /// Forced stops started so far.
    kills: u32,
}

#[cfg(not(test))]
static CLOCKS: Mutex<BTreeMap<String, Clock>> = Mutex::new(BTreeMap::new());

#[cfg(test)]
thread_local! {
    /// Each test thread keeps its own clocks, so two tests that reuse a session
    /// id never read each other's.
    static TEST_CLOCKS: std::cell::RefCell<BTreeMap<String, Clock>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

fn with_clocks<R>(f: impl FnOnce(&mut BTreeMap<String, Clock>) -> R) -> R {
    #[cfg(test)]
    {
        TEST_CLOCKS.with(|clocks| f(&mut clocks.borrow_mut()))
    }
    #[cfg(not(test))]
    {
        f(&mut CLOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}

/// The deadline of `runtime`'s teardown. The first call starts it; a later one
/// never moves it.
pub fn deadline(runtime: &str) -> Instant {
    with_clocks(|clocks| {
        clocks
            .entry(runtime.to_string())
            .or_insert_with(|| {
                let deadline = Instant::now() + TEARDOWN_BOUND;
                Clock {
                    deadline,
                    next_kill: Some(deadline),
                    kills: 0,
                }
            })
            .deadline
    })
}

/// Whether the sweep should force `runtime`'s containers now: its teardown is
/// past the deadline and no forced stop is running. `Some` claims the attempt and
/// numbers it from 1; [`kill_done`] gives it back.
pub fn kill_due(runtime: &str, now: Instant) -> Option<u32> {
    with_clocks(|clocks| {
        let clock = clocks.get_mut(runtime)?;
        if !clock.next_kill.is_some_and(|at| now >= at) {
            return None;
        }
        clock.next_kill = None;
        clock.kills += 1;
        Some(clock.kills)
    })
}

/// A forced stop ended; the sweep forces again after [`KILL_RETRY`]. Also when it
/// found no container: a runner stuck before its launch can still start one.
pub fn kill_done(runtime: &str) {
    with_clocks(|clocks| {
        if let Some(clock) = clocks.get_mut(runtime) {
            clock.next_kill = Some(Instant::now() + KILL_RETRY);
        }
    })
}

/// One forced stop in flight. Dropping it reports back ([`kill_done`]), on a
/// panic too: an attempt that never did would be the last.
pub struct KillAttempt {
    pub runtime: String,
}

impl Drop for KillAttempt {
    fn drop(&mut self) {
        kill_done(&self.runtime);
    }
}

/// The runtime is gone: its id may be told nothing more.
pub fn forget(runtime: &str) {
    with_clocks(|clocks| {
        clocks.remove(runtime);
    })
}

/// What a step may spend: its own bound, or what `deadline` leaves once
/// `reserve` is kept for the steps after it.
pub fn step_allowance(
    own: Duration,
    deadline: Instant,
    reserve: Duration,
    now: Instant,
) -> Duration {
    own.min(
        deadline
            .saturating_duration_since(now)
            .saturating_sub(reserve),
    )
}

/// Wall-clock allowance one session end may spend *retrying* a stop the runtime
/// refused, shared across every release call (see the module doc). Sized so a
/// single in-flight `docker stop` at the default `QUASAR_APP_STOP_TIMEOUT_SECS`
/// (10 s) can finish and free the admission slot, with a little slack.
pub const STOP_RETRY_BUDGET: Duration = Duration::from_secs(12);

/// The demo host (`session::host::SessionHost`) drops inside `handle_peer`, on a
/// Tokio worker, so its release gets a much smaller allowance. It already blocks
/// that worker on a full `stop_application` + `cleanup_application`, so this adds
/// seconds, not an order of magnitude, and it is the whole session end's
/// allowance rather than a per-call one.
pub const DEMO_STOP_RETRY_BUDGET: Duration = Duration::from_secs(2);

/// Upper bound on iterations of one retry loop. Belt-and-braces next to
/// [`RetryBudget`]: an admission `Busy` returns synchronously, so without this
/// the loop would spin at [`STOP_PAUSE`] resolution for the whole budget.
/// 40 × [`STOP_PAUSE`] is 10 s, inside [`STOP_RETRY_BUDGET`].
pub const STOP_ATTEMPTS: u32 = 40;

pub const STOP_PAUSE: Duration = Duration::from_millis(250);

/// The shared wall-clock allowance described in the module doc. Cloning shares
/// it; `AppSource`, `SessionResources` and the session's [`Sidecar`] all hold
/// clones of one budget, so their retries draw down the same pool.
///
/// The clock is injectable so budget behaviour is testable without sleeping.
#[derive(Clone)]
pub struct RetryBudget {
    inner: Arc<Mutex<BudgetInner>>,
}

struct BudgetInner {
    total: Duration,
    tick: Tick,
    /// The clock reading when the budget was armed (its first [`RetryBudget::live`]
    /// call, i.e. after the session end's first attempt). `None` until then.
    armed: Option<Duration>,
}

enum Tick {
    Real(Instant),
    #[cfg(test)]
    Fake(Arc<Mutex<Duration>>),
}

impl BudgetInner {
    fn read(&self) -> Duration {
        match &self.tick {
            Tick::Real(origin) => origin.elapsed(),
            #[cfg(test)]
            Tick::Fake(now) => *now
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        }
    }
}

impl RetryBudget {
    pub fn new(total: Duration) -> Self {
        Self::with_tick(total, Tick::Real(Instant::now()))
    }

    fn with_tick(total: Duration, tick: Tick) -> Self {
        Self {
            inner: Arc::new(Mutex::new(BudgetInner {
                total,
                tick,
                armed: None,
            })),
        }
    }

    /// A budget with nothing left: every loop makes exactly one attempt and
    /// returns. Used by call sites that must not wait at all.
    pub fn spent() -> Self {
        Self::new(Duration::ZERO)
    }

    /// Whether there is time left to pause before another attempt. Arms the
    /// budget on its first call, so the session end's first attempt is never
    /// charged to it.
    pub fn live(&self) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = inner.read();
        let armed = *inner.armed.get_or_insert(now);
        now.saturating_sub(armed) < inner.total
    }

    #[cfg(test)]
    pub fn fake(total: Duration, now: Arc<Mutex<Duration>>) -> Self {
        Self::with_tick(total, Tick::Fake(now))
    }
}

/// Ask `call` again while the runtime client refuses it a slot, for up to `LAUNCH_BUSY_BUDGET`
/// from the first refusal, as the launch's image preparation does instead of failing the
/// session. Each call gets its own allowance: a shared one is armed by the first refusal of any
/// step and would already be spent when a later step is refused. A `Busy` is retried for every
/// step, including `abandon_application`, whose engine-side `Busy` ("still running after stop")
/// is safe to ask again because abandon is pinned to its durable operation.
pub fn retry_busy<T>(
    pause: Duration,
    mut call: impl FnMut() -> Result<T, crate::runtime::RuntimeError>,
) -> Result<T, crate::runtime::RuntimeError> {
    let budget = launch_budget();
    loop {
        match call() {
            Err(error) if error.kind == ErrorKind::Busy && budget.live() => {
                tracing::warn!(
                    token = "launch-container-busy",
                    "a container step was refused (no runtime slot, or the engine reports the container still running); asking again"
                );
                std::thread::sleep(pause);
            }
            result => return result,
        }
    }
}

fn launch_budget() -> RetryBudget {
    #[cfg(test)]
    if let Some(now) = FAKE_NOW.with(|now| now.borrow().clone()) {
        return RetryBudget::fake(crate::runtime::LAUNCH_BUSY_BUDGET, now);
    }
    RetryBudget::new(crate::runtime::LAUNCH_BUSY_BUDGET)
}

#[cfg(test)]
thread_local! {
    /// The clock `retry_busy`'s budgets read on this thread, when a test sets one.
    static FAKE_NOW: std::cell::RefCell<Option<Arc<Mutex<Duration>>>> =
        const { std::cell::RefCell::new(None) };
}

/// Outcome of one attempt to stop the app container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopAttempt {
    /// No container was running.
    Absent,
    /// Removal was proven.
    Confirmed,
    /// The engine was asked and removal was not proven. The bind mount may
    /// still be live.
    Unconfirmed,
    /// The call was refused, or the engine was asked and answered "still
    /// running". Either way removal was not attempted to completion and the
    /// same durable identity may be re-driven.
    Retryable,
}

/// What to do with `udev-<sid>` and `udev-<sid>.owner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdevAction {
    /// Remove the directory, then the marker.
    Retire,
    /// Disarm the in-process retire. The boot sweep owns the pair.
    Abandon,
    /// Leave the export armed for a later confirmed stop.
    Keep,
}

/// The session's fake-udev export, as the release path sees it. A trait so the
/// release is testable without uinput: the only implementation is
/// [`crate::session::virtual_input::VirtualDevices`].
pub trait UdevExport {
    fn retire(&self);
    fn abandon(&self);
}

/// The session's audio sidecar, as the release path sees it. A trait for the
/// same reason as [`UdevExport`]: the only implementation is
/// [`crate::session::audio::PulseSidecar`], which needs a live runtime client.
pub trait Sidecar: Send {
    /// The `unix:…` URI `PULSE_SERVER` clients and `pulsesrc` connect to.
    fn server_uri(&self) -> String;
    /// The socket directory bind-mounted into the app container.
    fn socket_dir(&self) -> std::path::PathBuf;
    /// Join the session end's shared allowance. Called once, when the session
    /// takes ownership of the sidecar.
    fn adopt_budget(&mut self, budget: RetryBudget);
    /// Release it (idempotent). Draws on the adopted [`RetryBudget`].
    fn stop(&mut self);
}

/// The two sticky bits a session end carries between release calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseState {
    /// A previous stop was unconfirmed, so the export is not safe to retire.
    pub blocked: bool,
    /// An app container was launched and has not been proven gone.
    pub mount_live: bool,
}

impl ReleaseState {
    pub const IDLE: Self = Self {
        blocked: false,
        mount_live: false,
    };
}

/// Classify a runtime error from an app-container or sidecar stop.
///
/// [`ErrorKind::Cancelled`] is unreachable on these paths — every stop rides a
/// `detached` operation, which ignores the cancel watch, and none of these call
/// sites calls `Operation::cancel`. It is matched defensively: a cancelled call
/// did not settle anything either, and classifying it as unconfirmed is exactly
/// the #314 bug.
pub fn classify_stop(kind: Option<ErrorKind>) -> StopAttempt {
    match kind {
        Some(ErrorKind::Busy | ErrorKind::Cancelled) => StopAttempt::Retryable,
        _ => StopAttempt::Unconfirmed,
    }
}

/// The runtime kind has to survive `anyhow::Error::from`. A display-only wrap
/// looks like an unconfirmed stop, and that is what latches the sidecar and
/// abandons the udev export.
pub fn error_kind(error: &anyhow::Error) -> Option<ErrorKind> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<crate::runtime::RuntimeError>()
            .map(|rt| rt.kind)
    })
}

/// Whether this pulse-stop error recorded durable intent. A busy or cancelled
/// call did not, so `Drop` and the retry loop must be allowed to try again.
pub fn pulse_stop_latches(kind: ErrorKind) -> bool {
    !matches!(kind, ErrorKind::Busy | ErrorKind::Cancelled)
}

/// Udev disposition for one settled stop attempt.
///
/// `already_blocked` is the sticky "a previous stop was unconfirmed" flag.
/// `mount_live` means an app container was launched and has not been proven
/// gone. A confirmed stop retires even if both are set: removal was proven,
/// so the bind mount is gone. A refused stop changes nothing.
pub fn udev_action(report: StopAttempt, already_blocked: bool, mount_live: bool) -> UdevAction {
    match report {
        StopAttempt::Confirmed => UdevAction::Retire,
        StopAttempt::Absent => {
            if already_blocked || mount_live {
                UdevAction::Abandon
            } else {
                UdevAction::Retire
            }
        }
        StopAttempt::Unconfirmed => UdevAction::Abandon,
        StopAttempt::Retryable => {
            if already_blocked {
                UdevAction::Abandon
            } else {
                UdevAction::Keep
            }
        }
    }
}

/// The blocked flag after `report`. A confirmed stop clears it. A refused stop
/// leaves it alone. Only an unconfirmed stop sets it.
///
/// Clearing a flag an EARLIER generation set is safe only because a swap cannot
/// outlive an unproven stop: `runner::perform_swap` step 2 treats an unconfirmed
/// stop of the outgoing generation as fatal, so a live later generation implies
/// every earlier generation's container was proven gone. Without that rule this
/// would clear a block belonging to a container this process never reaped.
pub fn blocked_after(report: StopAttempt, already_blocked: bool) -> bool {
    match report {
        StopAttempt::Confirmed => false,
        StopAttempt::Unconfirmed => true,
        StopAttempt::Absent | StopAttempt::Retryable => already_blocked,
    }
}

/// An unconfirmed stop's abandon waits for the last chance, so a later
/// confirmed stop can still retire the export.
///
/// A refused stop (`Keep`) is not an unconfirmed stop. On the last chance, if
/// the mount may still be live, `Keep` becomes an abandon: the virtual-devices
/// `Drop` would otherwise retire the export under a container this process
/// never proved gone. That abandon is the boot sweep's, not a claim the engine
/// was asked.
pub fn action_this_chance(action: UdevAction, final_chance: bool, mount_live: bool) -> UdevAction {
    match (action, final_chance, mount_live) {
        (UdevAction::Abandon, false, _) => UdevAction::Keep,
        (UdevAction::Keep, true, true) => UdevAction::Abandon,
        _ => action,
    }
}

/// Apply one settled stop outcome to the session's udev export and return the
/// state to store back. The whole udev half of a release lives here, so the
/// production session (`source::SharedSessionRuntime::apply`) and the demo host
/// (`host::SessionHost::release`) cannot drift: they differ only in how they
/// hold `state` (atomics behind an `Arc` vs. plain fields), which is why this
/// takes and returns it by value instead of owning it.
pub fn settle_udev(
    session: &str,
    report: StopAttempt,
    state: ReleaseState,
    final_chance: bool,
    udev: Option<&dyn UdevExport>,
) -> ReleaseState {
    let action = action_this_chance(
        udev_action(report, state.blocked, state.mount_live),
        final_chance,
        state.mount_live,
    );
    match action {
        UdevAction::Retire => {
            if let Some(export) = udev {
                export.retire();
            }
        }
        UdevAction::Abandon => {
            tracing::warn!(
                token = "udev-export-retire-skipped",
                session = %session,
                "an app container stop was not proven — leaving the udev export \
                 dir for the boot sweep"
            );
            if let Some(export) = udev {
                export.abandon();
            }
        }
        UdevAction::Keep => {}
    }
    ReleaseState {
        blocked: blocked_after(report, state.blocked),
        mount_live: state.mount_live && !matches!(report, StopAttempt::Confirmed),
    }
}

/// Retry while the attempt is [`StopAttempt::Retryable`]. A confirmed, absent
/// or unconfirmed result returns immediately: an unconfirmed stop already spent
/// an engine call and must not be spun.
///
/// Two bounds, both needed (see the module doc): `limit` caps iterations when
/// attempts are free (admission `Busy`), and `budget_live` caps wall clock when
/// they are not (a post-journal `Busy` that already waited out a stop timeout).
/// `budget_live` is consulted only between attempts, so one attempt is always
/// made.
pub fn retry_retryable(
    mut attempt: impl FnMut() -> StopAttempt,
    mut pause: impl FnMut(),
    limit: u32,
    mut budget_live: impl FnMut() -> bool,
) -> StopAttempt {
    let limit = limit.max(1);
    let mut last = StopAttempt::Absent;
    for i in 0..limit {
        last = attempt();
        if !matches!(last, StopAttempt::Retryable) {
            return last;
        }
        if i + 1 == limit || !budget_live() {
            return last;
        }
        pause();
    }
    last
}

/// [`retry_retryable`] wired to the session's shared allowance and the real
/// clock. Every production retry goes through here.
pub fn retry_with_budget(
    attempt: impl FnMut() -> StopAttempt,
    budget: &RetryBudget,
) -> StopAttempt {
    retry_retryable(
        attempt,
        || std::thread::sleep(STOP_PAUSE),
        STOP_ATTEMPTS,
        || budget.live(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{ErrorKind, RuntimeError};
    use std::cell::RefCell;

    /// Records what the release did to the export, so a decision test asserts on
    /// the effect rather than restating the match arm it is testing.
    #[derive(Default)]
    struct RecordingExport {
        log: RefCell<Vec<&'static str>>,
    }
    impl UdevExport for RecordingExport {
        fn retire(&self) {
            self.log.borrow_mut().push("retire");
        }
        fn abandon(&self) {
            self.log.borrow_mut().push("abandon");
        }
    }
    impl RecordingExport {
        fn log(&self) -> Vec<&'static str> {
            self.log.borrow().clone()
        }
    }

    fn settle(
        report: StopAttempt,
        state: ReleaseState,
        final_chance: bool,
    ) -> (ReleaseState, Vec<&'static str>) {
        let export = RecordingExport::default();
        let next = settle_udev("s1", report, state, final_chance, Some(&export));
        (next, export.log())
    }

    const LAUNCHED: ReleaseState = ReleaseState {
        blocked: false,
        mount_live: true,
    };

    #[test]
    fn a_busy_stop_keeps_udev_armed_and_does_not_latch_pulse() {
        let error = anyhow::Error::from(RuntimeError::from(ErrorKind::Busy));
        let report = classify_stop(error_kind(&error));
        assert_eq!(report, StopAttempt::Retryable);
        let (next, log) = settle(report, LAUNCHED, false);
        assert_eq!(log, Vec::<&str>::new(), "a refused stop touches nothing");
        assert_eq!(next, LAUNCHED, "and leaves both sticky bits alone");
        assert!(!pulse_stop_latches(ErrorKind::Busy));
        assert!(!pulse_stop_latches(ErrorKind::Cancelled));
    }

    #[test]
    fn an_unknown_stop_outcome_latches_pulse_and_disarms_udev() {
        let error = anyhow::Error::from(RuntimeError::from(ErrorKind::UnknownOutcome));
        let report = classify_stop(error_kind(&error));
        assert_eq!(report, StopAttempt::Unconfirmed);
        let (next, log) = settle(report, LAUNCHED, true);
        assert_eq!(log, vec!["abandon"]);
        assert!(next.blocked);
        assert!(pulse_stop_latches(ErrorKind::UnknownOutcome));
    }

    #[test]
    fn a_later_confirmed_stop_retires_udev_and_clears_an_earlier_block() {
        // The bug: the first busy (or unconfirmed) attempt set the sticky flag,
        // a later stop proved the container gone, and the export was abandoned
        // anyway. A confirmed stop retires even when the flag and the mount
        // bit are still set from that earlier attempt.
        let blocked = ReleaseState {
            blocked: true,
            mount_live: true,
        };
        let (next, log) = settle(StopAttempt::Confirmed, blocked, false);
        assert_eq!(log, vec!["retire"]);
        assert_eq!(
            next,
            ReleaseState::IDLE,
            "the block and the mount both clear"
        );
    }

    #[test]
    fn an_absent_container_with_no_live_mount_retires_the_export() {
        // The session never launched an app (an early failure, or an appless
        // generation): nothing can hold the bind, so the export is ours to remove
        // on the spot rather than leaving litter for the boot sweep.
        let (next, log) = settle(StopAttempt::Absent, ReleaseState::IDLE, false);
        assert_eq!(log, vec!["retire"]);
        assert_eq!(next, ReleaseState::IDLE);
        // But an absent handle over a mount whose container was never proven gone
        // is not evidence of anything, and must not retire.
        let (_, log) = settle(StopAttempt::Absent, LAUNCHED, true);
        assert_eq!(log, vec!["abandon"]);
    }

    #[test]
    fn a_nonfinal_unconfirmed_stop_keeps_the_export_for_a_later_confirm() {
        let (next, log) = settle(StopAttempt::Unconfirmed, LAUNCHED, false);
        assert_eq!(log, Vec::<&str>::new(), "abandon waits for the last chance");
        assert!(next.blocked);
        let (_, log) = settle(StopAttempt::Confirmed, next, false);
        assert_eq!(log, vec!["retire"], "and a later confirm still retires");
    }

    #[test]
    fn a_final_busy_stop_abandons_a_live_mount_without_recording_unconfirmed() {
        // The engine was never asked, so the blocked flag stays clear. Retiring
        // is still unsafe: the container may hold the bind. The last chance
        // disarms Drop and leaves the pair for the boot sweep.
        let (next, log) = settle(StopAttempt::Retryable, LAUNCHED, true);
        assert_eq!(log, vec!["abandon"]);
        assert!(
            !next.blocked,
            "abandoning is not a claim the engine answered"
        );
    }

    #[test]
    fn a_session_with_no_devices_still_settles_its_state() {
        // `use_test_src` sessions have no uinput devices and therefore no export.
        let next = settle_udev("s1", StopAttempt::Confirmed, LAUNCHED, false, None);
        assert_eq!(next, ReleaseState::IDLE);
    }

    #[test]
    fn retry_keeps_going_through_a_busy_client_until_the_stop_is_confirmed() {
        let script = [
            StopAttempt::Retryable,
            StopAttempt::Retryable,
            StopAttempt::Confirmed,
        ];
        let mut pauses = 0;
        let mut n = 0;
        let got = retry_retryable(
            || {
                let report = script[n];
                n += 1;
                report
            },
            || pauses += 1,
            5,
            || true,
        );
        assert_eq!(got, StopAttempt::Confirmed);
        assert_eq!(pauses, 2);
        assert_eq!(n, 3);
    }

    #[test]
    fn an_unconfirmed_stop_is_not_retried_as_if_the_client_were_busy() {
        let mut pauses = 0;
        let mut calls = 0;
        let got = retry_retryable(
            || {
                calls += 1;
                StopAttempt::Unconfirmed
            },
            || pauses += 1,
            40,
            || true,
        );
        assert_eq!(got, StopAttempt::Unconfirmed);
        assert_eq!(calls, 1);
        assert_eq!(pauses, 0);
    }

    #[test]
    fn a_spent_budget_still_makes_one_attempt_and_never_pauses() {
        let budget = RetryBudget::spent();
        let mut calls = 0;
        let mut pauses = 0;
        let got = retry_retryable(
            || {
                calls += 1;
                StopAttempt::Retryable
            },
            || pauses += 1,
            STOP_ATTEMPTS,
            || budget.live(),
        );
        assert_eq!(got, StopAttempt::Retryable);
        assert_eq!(calls, 1, "the engine is still asked once");
        assert_eq!(pauses, 0, "but nothing waits on a spent budget");
    }

    #[test]
    fn a_teardown_has_one_deadline_whoever_asks_second() {
        let first = deadline("bound-a");
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(deadline("bound-a"), first, "a second asker restarted it");
        assert!(first <= Instant::now() + TEARDOWN_BOUND);
        forget("bound-a");
        assert!(deadline("bound-a") > first, "a forgotten id starts afresh");
    }

    #[test]
    fn the_quit_wait_takes_what_the_deadline_leaves() {
        let now = Instant::now();
        let own = Duration::from_secs(30);
        let reserve = after_quit_reserve(Duration::from_secs(10));
        assert_eq!(reserve, Duration::from_secs(32));
        let allowed =
            |left: u64| step_allowance(own, now + Duration::from_secs(left), reserve, now);
        assert_eq!(allowed(90), own, "a prompt runner keeps the whole wait");
        assert_eq!(allowed(62), own);
        assert_eq!(allowed(42), Duration::from_secs(10));
        assert_eq!(allowed(32), Duration::ZERO);
        assert_eq!(
            allowed(0),
            Duration::ZERO,
            "a late runner waits for nothing"
        );
        let passed = step_allowance(own, now, reserve, now + Duration::from_secs(5));
        assert_eq!(passed, Duration::ZERO);
        // A longer configured stop keeps more back; past the bound nothing is left.
        let long = after_quit_reserve(Duration::from_secs(45));
        assert!(long > TEARDOWN_BOUND);
        assert_eq!(
            step_allowance(own, now + TEARDOWN_BOUND, long, now),
            Duration::ZERO
        );
    }

    #[test]
    fn the_sweep_forces_an_overdue_teardown_once_at_a_time() {
        let now = Instant::now();
        let far = now + TEARDOWN_BOUND * 2;
        assert_eq!(kill_due("bound-b", far), None, "no stop was asked");
        let at = deadline("bound-b");
        assert_eq!(kill_due("bound-b", now), None, "inside the bound");
        assert_eq!(kill_due("bound-b", at), Some(1));
        assert_eq!(kill_due("bound-b", far), None, "one is running");
        kill_done("bound-b");
        assert_eq!(kill_due("bound-b", Instant::now()), None, "the retry waits");
        assert_eq!(kill_due("bound-b", Instant::now() + KILL_RETRY), Some(2));
        forget("bound-b");
        assert_eq!(kill_due("bound-b", far), None);
    }

    #[test]
    fn a_container_that_appears_after_an_empty_forced_stop_is_forced_later() {
        let at = deadline("bound-c");
        assert_eq!(kill_due("bound-c", at), Some(1));
        // The stop found no container; the runner is still stuck and may start one.
        kill_done("bound-c");
        assert_eq!(kill_due("bound-c", Instant::now()), None, "the retry waits");
        assert_eq!(kill_due("bound-c", Instant::now() + KILL_RETRY), Some(2));
        forget("bound-c");
    }

    #[test]
    fn a_forced_stop_that_never_reported_back_is_tried_again() {
        let far = Instant::now() + TEARDOWN_BOUND * 4;
        let at = deadline("bound-d");
        assert_eq!(kill_due("bound-d", at), Some(1));
        // As the kill thread's unwind drops it.
        drop(KillAttempt {
            runtime: "bound-d".into(),
        });
        assert_eq!(kill_due("bound-d", far), Some(2));
        forget("bound-d");
    }

    fn fake_clock() -> Arc<Mutex<Duration>> {
        let now = Arc::new(Mutex::new(Duration::ZERO));
        FAKE_NOW.with(|slot| *slot.borrow_mut() = Some(now.clone()));
        now
    }

    #[test]
    fn a_launch_step_refused_a_slot_waits_for_one() {
        fake_clock();
        let mut refusals = 2;
        let got = retry_busy(Duration::ZERO, || {
            if refusals > 0 {
                refusals -= 1;
                return Err(ErrorKind::Busy.into());
            }
            Ok(7)
        });
        assert_eq!(got.unwrap(), 7);
    }

    #[test]
    fn a_launch_step_never_admitted_fails_with_the_refusal_after_its_budget() {
        let now = fake_clock();
        let mut calls = 0;
        let got: Result<(), _> = retry_busy(Duration::ZERO, || {
            calls += 1;
            *now.lock().unwrap() += Duration::from_secs(1);
            Err(ErrorKind::Busy.into())
        });
        assert_eq!(got.unwrap_err().kind, ErrorKind::Busy);
        assert_eq!(calls, 6, "the budget armed at the first refusal, then 5 s");
    }

    #[test]
    fn a_later_step_has_its_own_wait_after_an_early_refusal_and_a_long_step() {
        let now = fake_clock();
        let mut early = 1;
        retry_busy(Duration::ZERO, || {
            if early > 0 {
                early -= 1;
                return Err(ErrorKind::Busy.into());
            }
            Ok(())
        })
        .unwrap();
        // The image pull between the two steps: longer than the allowance, no refusal.
        *now.lock().unwrap() += crate::runtime::LAUNCH_BUSY_BUDGET * 2;
        let mut late = 1;
        let got = retry_busy(Duration::ZERO, || {
            if late > 0 {
                late -= 1;
                return Err(ErrorKind::Busy.into());
            }
            Ok(9)
        });
        assert_eq!(got.unwrap(), 9, "the later refusal still waits for a slot");
    }

    #[test]
    fn a_launch_step_does_not_retry_an_error_that_is_not_busy() {
        let mut calls = 0;
        let got: Result<(), _> = retry_busy(Duration::ZERO, || {
            calls += 1;
            Err(ErrorKind::Unavailable.into())
        });
        assert_eq!(got.unwrap_err().kind, ErrorKind::Unavailable);
        assert_eq!(calls, 1);
    }

    #[test]
    fn an_expensive_busy_is_bounded_by_wall_clock_not_by_the_attempt_count() {
        // `application::cleanup` answers Busy only AFTER waiting out a whole
        // `docker stop`, so 40 attempts would be minutes, not the 10 s the
        // attempt count suggests. The clock is what has to stop it.
        let now = Arc::new(Mutex::new(Duration::ZERO));
        let budget = RetryBudget::fake(STOP_RETRY_BUDGET, now.clone());
        let stop_timeout = Duration::from_secs(10);
        let mut calls = 0;
        let got = retry_retryable(
            || {
                calls += 1;
                *now.lock().unwrap() += stop_timeout;
                StopAttempt::Retryable
            },
            || *now.lock().unwrap() += STOP_PAUSE,
            STOP_ATTEMPTS,
            || budget.live(),
        );
        assert_eq!(got, StopAttempt::Retryable);
        assert!(
            calls < STOP_ATTEMPTS,
            "the attempt cap must not be what ends this: {calls}"
        );
        let spent = *now.lock().unwrap();
        assert!(
            spent <= stop_timeout + STOP_RETRY_BUDGET + stop_timeout,
            "one session end spent {spent:?}"
        );
    }

    #[test]
    fn one_budget_is_drawn_down_by_every_release_call_that_shares_it() {
        // teardown, then AppSource::drop, then SessionResources::drop. Each gets
        // its own loop but they must not each get their own 12 s.
        let now = Arc::new(Mutex::new(Duration::ZERO));
        let budget = RetryBudget::fake(STOP_RETRY_BUDGET, now.clone());
        let mut total = 0;
        for _ in 0..3 {
            let handle = budget.clone();
            retry_retryable(
                || {
                    total += 1;
                    StopAttempt::Retryable
                },
                || *now.lock().unwrap() += STOP_PAUSE,
                STOP_ATTEMPTS,
                || handle.live(),
            );
        }
        let spent = *now.lock().unwrap();
        assert!(
            spent < STOP_RETRY_BUDGET + STOP_PAUSE,
            "three release calls waited {spent:?}"
        );
        assert!(
            total > STOP_ATTEMPTS,
            "an admission Busy is free, so the attempt cap should bind first: {total}"
        );
        assert!(
            total < 3 * STOP_ATTEMPTS,
            "but the third call must find the budget spent: {total}"
        );
    }
}
