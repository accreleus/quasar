//! The `session_lifecycle` snapshot (amendment 108, `agent-api.md` §`session_lifecycle`): the
//! lifecycle facts this agent owns for one session, sent whole on every change to a control
//! plane that echoed `session_lifecycle_v1`.
//!
//! Stamp rule: the snapshot carries the last `swap_id` received. A committed swap
//! (`SwapDone`) keeps it; a rollback or an `ack{ok:false}` reverts it to the last committed
//! one. The control plane drops a snapshot whose stamp is not its committed `swap_id`.

use std::time::Duration;

use serde::Serialize;

use super::launch_helper::{LaunchState, NeedsUser};
use super::runner::{SessionEvent, GAME_EXITED_DETAIL};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct NeedsUserFact {
    pub reason: &'static str,
}

/// The snapshot body, flattened into the message. Always serialized whole: `null` means
/// "not set", never "unchanged".
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Facts {
    /// The current generation's app is shown (`app presented`).
    pub revealed: bool,
    pub reveal_reason: Option<&'static str>,
    pub needs_user: Option<NeedsUserFact>,
    pub app_launch_state: Option<&'static str>,
    pub app_boot_timeout_s: Option<u64>,
    pub reveal_cap_s: Option<u64>,
}

/// One session's snapshot state and what was last handed out for sending.
#[derive(Debug, Clone)]
pub struct Tracker {
    facts: Facts,
    /// An app container is booting in this generation; `Running` then reveals nothing.
    booting: bool,
    committed: Option<String>,
    /// A swap received and not yet resolved.
    pending: Option<String>,
    /// Why the next `AppPresented` reveals (`SessionEvent::Revealed`); `reveal_reason` is set
    /// only together with `revealed`.
    reveal_why: Option<&'static str>,
    /// The facts the pending swap started from, restored on rollback.
    before_swap: Option<(Facts, bool)>,
    sent: Option<(Option<String>, Facts)>,
    /// The last swap resolution's `session_state.detail` and `swap_id`, replayed on a new
    /// registration: the agent applied it locally, and the send may have been lost.
    resolution: Option<(String, String)>,
}

impl Tracker {
    pub fn new(app_boot: Option<Duration>) -> Self {
        Self {
            facts: Facts {
                revealed: false,
                reveal_reason: None,
                needs_user: None,
                app_launch_state: None,
                app_boot_timeout_s: secs(app_boot),
                reveal_cap_s: None,
            },
            booting: false,
            reveal_why: None,
            committed: None,
            pending: None,
            before_swap: None,
            sent: None,
            resolution: None,
        }
    }

    /// The `swap_id` the snapshot is stamped with.
    pub fn stamp(&self) -> Option<&String> {
        self.pending.as_ref().or(self.committed.as_ref())
    }

    /// The in-flight swap's id, echoed on the reports it causes.
    pub fn pending_swap(&self) -> Option<&String> {
        self.pending.as_ref()
    }

    /// A swap the agent accepted. A control plane that sent no `swap_id` leaves the stamp.
    /// The facts reset here, not at `Swapping`: the first snapshot under the new stamp must
    /// not carry the outgoing app's reveal.
    pub fn swap_received(&mut self, swap_id: Option<String>) {
        if swap_id.is_some() {
            self.begin_swap();
            self.pending = swap_id;
        }
    }

    fn begin_swap(&mut self) {
        if self.before_swap.is_some() {
            return;
        }
        let f = &mut self.facts;
        self.before_swap = Some((f.clone(), self.booting));
        f.revealed = false;
        f.reveal_reason = None;
        f.needs_user = None;
        f.app_launch_state = None;
    }

    /// A swap's `session_state` resolution as sent, for [`Self::last_resolution`].
    pub fn resolved(&mut self, detail: String, swap_id: String) {
        self.resolution = Some((detail, swap_id));
    }

    pub fn last_resolution(&self) -> Option<&(String, String)> {
        self.resolution.as_ref()
    }

    /// A swap the agent refused. It never took the stamp, so the stamp is still the last
    /// committed one (or a swap already in flight); the snapshot is resent.
    pub fn swap_rejected(&mut self) {
        self.sent = None;
    }

    /// Forget what was sent, so the next [`Self::take`] resends (a new registration).
    pub fn resend(&mut self) {
        self.sent = None;
    }

    pub fn observe(&mut self, event: &SessionEvent) {
        let f = &mut self.facts;
        match event {
            SessionEvent::AppBooting => {
                self.booting = true;
                f.revealed = false;
                f.reveal_reason = None;
            }
            // A session with no app to boot is shown as soon as it runs.
            SessionEvent::Running | SessionEvent::Displaying(_) if !self.booting => {
                if !f.revealed {
                    f.revealed = true;
                    f.reveal_reason = Some("other");
                }
            }
            SessionEvent::Revealed(why) => self.reveal_why = Some(reveal_reason(why)),
            SessionEvent::AppPresented => {
                if !f.revealed {
                    f.revealed = true;
                    f.reveal_reason = Some(self.reveal_why.take().unwrap_or("other"));
                }
            }
            SessionEvent::NeedsUser(n) => f.needs_user = n.map(needs_user_fact),
            SessionEvent::LaunchState(s) => f.app_launch_state = s.map(LaunchState::as_str),
            SessionEvent::Budgets {
                app_boot,
                reveal_cap,
            } => {
                f.app_boot_timeout_s = secs(*app_boot);
                f.reveal_cap_s = secs(*reveal_cap);
            }
            SessionEvent::Swapping => self.begin_swap(),
            SessionEvent::SwapDone => {
                if self.pending.is_some() {
                    self.committed = self.pending.take();
                }
                self.before_swap = None;
                self.sent = None;
            }
            SessionEvent::SwapRolledBack(_) => {
                if let Some((before, booting)) = self.before_swap.take() {
                    self.facts = before;
                    self.booting = booting;
                }
                self.pending = None;
                self.sent = None;
            }
            _ => {}
        }
    }

    /// The snapshot to send, when it differs from the last one handed out.
    pub fn take(&mut self) -> Option<(Option<String>, Facts)> {
        let now = (self.stamp().cloned(), self.facts.clone());
        if self.sent.as_ref() == Some(&now) {
            return None;
        }
        self.sent = Some(now.clone());
        Some(now)
    }
}

fn secs(d: Option<Duration>) -> Option<u64> {
    d.map(|d| d.as_secs())
}

fn needs_user_fact(n: NeedsUser) -> NeedsUserFact {
    NeedsUserFact { reason: n.as_str() }
}

/// The wire `reveal_reason` for the runner's reveal (`AppBootStep::Present`, `swap_reveal`).
fn reveal_reason(why: &str) -> &'static str {
    match why {
        "first frame" | "game window on screen" => "app_drawn",
        "Steam needs the user" => "needs_user",
        "reveal cap reached" => "reveal_cap",
        "no launch helper" => "no_launch_helper",
        "swap budget reached" => "swap_budget",
        _ => "other",
    }
}

/// The `session_state.end_reason` this agent can vouch for (amendment 108's agent subset): on
/// the first `stopping` it sends by itself, else on a terminal it sends with no `stopping`
/// before it. `None` where the control plane holds the reason (its own `session_stop`).
pub fn end_reason(event: &SessionEvent) -> Option<&'static str> {
    match event {
        SessionEvent::StoppingFor(reason) => Some(reason),
        SessionEvent::StoppingUnconnected => Some("idle_timeout"),
        SessionEvent::StoppingWith(d) if *d == GAME_EXITED_DETAIL => Some("game_exited"),
        SessionEvent::Held => Some("game_exited"),
        SessionEvent::AppFailed { reason_code, .. }
            if *reason_code == super::runner::REASON_APP_EXITED_EARLY =>
        {
            Some("app_exited")
        }
        // Its `stopping` goes out only with `idle_reap_stopping_v1`, so the terminal repeats it.
        SessionEvent::AppFailed { reason_code, .. }
            if *reason_code == super::runner::REASON_CLIENT_NEVER_CONNECTED =>
        {
            Some("idle_timeout")
        }
        SessionEvent::AppFailed { .. } => Some("launch_failed"),
        SessionEvent::Failed(why) if super::runner::is_app_exit_failure(why) => Some("app_exited"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker() -> Tracker {
        Tracker::new(Some(Duration::from_secs(300)))
    }

    fn launched() -> Tracker {
        let mut t = tracker();
        for e in [
            SessionEvent::Starting,
            SessionEvent::AppBooting,
            SessionEvent::Revealed("first frame"),
            SessionEvent::AppPresented,
        ] {
            t.observe(&e);
        }
        t.take();
        t
    }

    #[test]
    fn the_snapshot_carries_the_launch_facts_and_budgets() {
        let mut t = tracker();
        t.observe(&SessionEvent::Starting);
        let (stamp, f) = t.take().unwrap();
        assert_eq!(stamp, None, "no swap yet: null stamp");
        assert_eq!((f.revealed, f.app_boot_timeout_s), (false, Some(300)));
        t.observe(&SessionEvent::AppBooting);
        t.observe(&SessionEvent::Budgets {
            app_boot: Some(Duration::from_secs(120)),
            reveal_cap: Some(Duration::from_secs(90)),
        });
        t.observe(&SessionEvent::LaunchState(Some(LaunchState::ClientOnly)));
        t.observe(&SessionEvent::NeedsUser(Some(NeedsUser::SteamGuard)));
        let (_, f) = t.take().unwrap();
        assert!(!f.revealed);
        assert_eq!(
            (f.app_boot_timeout_s, f.reveal_cap_s),
            (Some(120), Some(90))
        );
        assert_eq!(f.app_launch_state, Some("client_only"));
        t.observe(&SessionEvent::Revealed("Steam needs the user"));
        assert!(t.take().is_none(), "no reason before the reveal");
        t.observe(&SessionEvent::AppPresented);
        let (_, f) = t.take().unwrap();
        assert_eq!((f.revealed, f.reveal_reason), (true, Some("needs_user")));
        let wire = serde_json::to_value(&f).unwrap();
        assert_eq!(wire["needs_user"]["reason"], "steam_guard");
        assert_eq!(wire["reveal_cap_s"], 90);
    }

    #[test]
    fn a_session_with_no_app_is_revealed_when_it_runs() {
        let mut t = tracker();
        t.observe(&SessionEvent::Running);
        assert!(t.take().unwrap().1.revealed);
        let mut t = tracker();
        t.observe(&SessionEvent::AppBooting);
        t.observe(&SessionEvent::Running);
        assert!(!t.take().unwrap().1.revealed);
    }

    #[test]
    fn an_unchanged_snapshot_is_not_resent() {
        let mut t = launched();
        t.observe(&SessionEvent::AppPresented);
        assert!(t.take().is_none());
        t.resend();
        assert!(t.take().is_some(), "a new registration gets it again");
    }

    #[test]
    fn a_container_swap_commits_its_stamp_revealed() {
        let mut t = launched();
        t.swap_received(Some("s1".into()));
        let (stamp, f) = t.take().unwrap();
        assert_eq!(stamp.as_deref(), Some("s1"));
        assert!(
            !f.revealed && f.reveal_reason.is_none(),
            "the first snapshot under s1 carries nothing of the outgoing app"
        );
        t.observe(&SessionEvent::Swapping);
        assert!(t.take().is_none());
        t.observe(&SessionEvent::AppBooting);
        t.observe(&SessionEvent::Revealed("swap budget reached"));
        t.observe(&SessionEvent::AppPresented);
        t.take();
        t.observe(&SessionEvent::SwapDone);
        let (stamp, f) = t.take().expect("resent after SwapDone");
        assert_eq!(stamp.as_deref(), Some("s1"));
        assert_eq!((f.revealed, f.reveal_reason), (true, Some("swap_budget")));
    }

    #[test]
    fn an_in_place_swap_commits_unrevealed_then_reveals() {
        let mut t = launched();
        t.swap_received(Some("s1".into()));
        t.observe(&SessionEvent::Swapping);
        t.take();
        t.observe(&SessionEvent::SwapDone);
        let (stamp, f) = t.take().unwrap();
        assert_eq!(stamp.as_deref(), Some("s1"));
        assert!(!f.revealed);
        t.observe(&SessionEvent::AppBooting);
        assert!(t.take().is_none());
        t.observe(&SessionEvent::AppPresented);
        assert!(t.take().unwrap().1.revealed);
    }

    #[test]
    fn a_rollback_reverts_the_stamp_and_the_facts() {
        let mut t = launched();
        t.swap_received(Some("s1".into()));
        t.observe(&SessionEvent::Swapping);
        t.observe(&SessionEvent::Revealed("first frame"));
        t.observe(&SessionEvent::AppPresented);
        t.observe(&SessionEvent::SwapDone);
        t.take();
        t.swap_received(Some("s2".into()));
        t.observe(&SessionEvent::Swapping);
        t.observe(&SessionEvent::AppBooting);
        t.observe(&SessionEvent::AppPresented);
        assert_eq!(t.take().unwrap().0.as_deref(), Some("s2"));
        t.observe(&SessionEvent::SwapRolledBack("x".into()));
        let (stamp, f) = t.take().expect("resent after rollback");
        assert_eq!(
            stamp.as_deref(),
            Some("s1"),
            "back to the last committed swap"
        );
        assert_eq!((f.revealed, f.reveal_reason), (true, Some("app_drawn")));
        // A rollback then a new swap stamps the new one.
        t.swap_received(Some("s3".into()));
        t.observe(&SessionEvent::Swapping);
        assert_eq!(t.take().unwrap().0.as_deref(), Some("s3"));
    }

    #[test]
    fn a_rejection_keeps_the_committed_stamp_and_resends() {
        let mut t = launched();
        t.swap_rejected();
        let (stamp, f) = t.take().expect("resent after a rejection");
        assert_eq!(stamp, None);
        assert!(f.revealed);
        // Refused as busy: the swap in flight keeps its stamp.
        t.swap_received(Some("s1".into()));
        t.observe(&SessionEvent::Swapping);
        t.take();
        t.swap_rejected();
        assert_eq!(t.take().unwrap().0.as_deref(), Some("s1"));
    }

    /// #1795: the never-connected reap's terminal names the reason, and so does its
    /// `stopping` (#1862).
    #[test]
    fn the_never_connected_reap_ends_as_idle_timeout() {
        assert_eq!(
            end_reason(&SessionEvent::StoppingUnconnected),
            Some("idle_timeout")
        );
        assert_eq!(
            end_reason(&SessionEvent::AppFailed {
                reason: "idle: transport never established".into(),
                reason_code: crate::session::runner::REASON_CLIENT_NEVER_CONNECTED,
                app_log_tail: Vec::new(),
            }),
            Some("idle_timeout")
        );
    }

    #[test]
    fn end_reasons_the_agent_knows() {
        assert_eq!(
            end_reason(&SessionEvent::StoppingWith(GAME_EXITED_DETAIL)),
            Some("game_exited")
        );
        assert_eq!(
            end_reason(&SessionEvent::StoppingFor("client_disconnected")),
            Some("client_disconnected")
        );
        assert_eq!(
            end_reason(&SessionEvent::Failed("idle: transport lost".into())),
            None,
            "its stopping carried it"
        );
        // #1770: an app that exits after presenting is app_exited, as an early exit is.
        for why in [
            "app exited with code 124",
            "app exited (0)",
            "app exited (status unavailable)",
            "app container OOM-killed",
        ] {
            assert_eq!(
                end_reason(&SessionEvent::Failed(why.into())),
                Some("app_exited"),
                "{why}"
            );
        }
        assert_eq!(end_reason(&SessionEvent::Stopping), None);
        assert_eq!(
            end_reason(&SessionEvent::Stopped {
                bytes_used: None,
                detail: None
            }),
            None
        );
    }
}
