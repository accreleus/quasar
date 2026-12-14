//! The session's accepted media owner (#1781, `protocol/signaling.md` amendment 111), and
//! everything the idle reap and amendment 92's peer-rejoin grace decide from it, under one
//! lock: the owner, the grace, the failure-held deadline and the idle clock.
//!
//! Only a confirmed fact sets the owner: an answer webrtcbin applied (its promise, past the
//! duplicate-answer gate) or an accepted WebTransport `hello`. Each changes the owner, the
//! grace and the deadline in one step under the lock, and the runner's expiry checks take
//! the same lock and close it: a `hello` after a decided expiry is refused, one before it
//! is seen. Lock order: this lock, then `webtransport::Media`'s.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use gstreamer_webrtc::WebRTCICEConnectionState;

use super::signaling::PcId;

/// Amendment 92 (#1005): how long a session whose peer's data channel association ended
/// waits for a rejoin.
pub(crate) const PEER_REJOIN_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Owner {
    /// Nobody yet in this session (its start, or an adoption).
    #[default]
    None,
    /// The peer of video transport `.0`: webrtcbin applied its answer.
    WebRtc(u64),
    /// WebTransport client `client`, accepted; `left` once it went.
    Wt { client: u64, left: bool },
}

/// One PC's ICE failure-edge state for the current transport (#1781).
#[derive(Debug, Clone, Copy, Default)]
struct IceFailureState {
    /// True from the first `Failed` edge until the transport is routed again (or replaced /
    /// adopted): suppresses duplicate logs and preserves the first failure's instant.
    failed: bool,
    /// Unread failure edge recorded by the ICE notify handler, carrying its exact instant.
    /// Drained by the runner so a failure that clears during a blocking swap still logs.
    pending_log: Option<Instant>,
}

#[derive(Debug, Default)]
pub(crate) struct Owned {
    pub(crate) owner: Owner,
    /// Adoptions so far: an answer applied for an earlier one is the previous viewer's.
    epoch: u64,
    /// The current video transport id, so late promises or notify callbacks from retired
    /// transports cannot take ownership or record failures.
    current_video: Option<u64>,
    /// The current audio transport id, for ownership-checked audio ICE failure recording.
    current_audio: Option<u64>,
    /// The `(transport, epoch)` that already confirmed its first answer: a later in-place
    /// answer on the same transport in the same epoch cannot reclaim ownership from WT, while
    /// a rejected or cancelled first SDP leaves this unset so a valid second SDP succeeds.
    confirmed_webrtc: Option<(u64, u64)>,
    /// Monotonic WebTransport client id shared across encoder rebuilds so a retired tap's
    /// late detach can never collide with a new client on the rebuilt tap.
    next_wt_client: u64,
    /// Amendment 92's grace, since the owner's association ended.
    pub(crate) grace: Option<Instant>,
    /// A held idle deadline: started when the owner's video ICE failed or a WebTransport
    /// client departed, surviving handoffs until video is routed again, a WebTransport
    /// client is accepted, or an adoption resets the session.
    pub(crate) deadline: Option<Instant>,
    /// The idle clock: the owner ever connected, and since when it has been gone.
    pub(crate) ever_connected: bool,
    pub(crate) lost_since: Option<Instant>,
    video_ice: IceFailureState,
    audio_ice: IceFailureState,
    closed: bool,
}

impl Owned {
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Allocate the next WebTransport client id for this session, shared across rebuilds.
    pub(crate) fn next_wt_client(&mut self) -> u64 {
        self.next_wt_client += 1;
        self.next_wt_client
    }

    /// Record the current video transport id (launch, replacement, restream or rebuild).
    pub(crate) fn set_video_transport(&mut self, transport: u64) {
        self.current_video = Some(transport);
        self.video_ice.failed = false;
    }

    /// Clear `transport` as the current video transport before retiring it, so an in-flight
    /// promise or ICE callback during teardown cannot claim ownership or record a failure.
    pub(crate) fn retire_video_transport(&mut self, transport: u64) {
        if self.current_video == Some(transport) {
            self.current_video = None;
            self.video_ice.failed = false;
        }
    }

    /// Record the current audio transport id (or `None` when audio is absent or retiring).
    pub(crate) fn set_audio_transport(&mut self, transport: Option<u64>) {
        self.current_audio = transport;
        self.audio_ice.failed = false;
    }

    /// Arm (or preserve an earlier) held idle deadline at `at`, carrying the original
    /// departure/failure time across handoffs until video is routed again.
    pub(crate) fn arm_deadline(&mut self, at: Instant) {
        let origin = self.lost_since.map_or(at, |s| s.min(at));
        let d = self.deadline.get_or_insert(origin);
        if origin < *d {
            *d = origin;
        }
        self.lost_since = Some(*d);
    }

    /// The held idle deadline ends; the idle clock starts clean.
    pub(crate) fn end_deadline(&mut self) {
        if self.deadline.take().is_some() {
            self.lost_since = None;
        }
    }

    /// An expiry was decided: the session is ending, and nothing takes it any more.
    pub(crate) fn closed(&self) -> bool {
        self.closed
    }

    /// WebTransport client `client` was accepted (the caller refused one once [`Self::closed`]).
    pub(crate) fn wt_accepted(&mut self, client: u64) {
        self.owner = Owner::Wt {
            client,
            left: false,
        };
        self.grace = None;
        self.end_deadline();
        self.ever_connected = true;
        self.lost_since = None;
        self.video_ice.failed = false;
        self.audio_ice.failed = false;
    }

    /// WebTransport client `client` is gone: if it owns the session, the loss runs from now
    /// and survives a fallback handoff until video is routed again.
    pub(crate) fn wt_left(&mut self, client: u64, now: Instant) {
        if self.owner
            == (Owner::Wt {
                client,
                left: false,
            })
        {
            self.owner = Owner::Wt { client, left: true };
            self.arm_deadline(now);
        }
    }

    /// webrtcbin applied an answer naming a peer on video transport `transport`, given in
    /// adoption `epoch`. True when that peer takes the session: the first confirmed answer
    /// for `transport` in `epoch` while `transport` is still the current video transport.
    pub(crate) fn webrtc_applied(&mut self, transport: u64, epoch: u64) -> bool {
        if self.closed
            || epoch != self.epoch
            || self.current_video != Some(transport)
            || self.confirmed_webrtc == Some((transport, epoch))
        {
            return false;
        }
        self.confirmed_webrtc = Some((transport, epoch));
        self.owner = Owner::WebRtc(transport);
        self.grace = None;
        true
    }

    /// A new session adopted the runtime (amendment 39): the previous viewer owns nothing,
    /// and nothing it applied later counts.
    pub(crate) fn adopted(&mut self) {
        self.epoch += 1;
        self.owner = Owner::None;
        self.grace = None;
        self.deadline = None;
        self.ever_connected = false;
        self.lost_since = None;
        self.video_ice = IceFailureState::default();
        self.audio_ice = IceFailureState::default();
    }

    /// A new peer's answer replaced the video transport: its clock starts afresh, unless a
    /// held idle deadline (from video ICE failure or WebTransport departure) is already
    /// running.
    pub(crate) fn new_transport(&mut self) {
        self.grace = None;
        if self.deadline.is_none() {
            self.ever_connected = false;
            self.lost_since = None;
        }
    }

    /// Arm amendment 92's peer-rejoin grace iff `transport`'s peer still holds the session
    /// (outside a grace and not closed). Checked and armed under one lock acquisition after
    /// the stop-race wait so a WebTransport `hello` accepted during the wait is never reaped.
    pub(crate) fn arm_grace_if_owner(&mut self, transport: u64, now: Instant) -> bool {
        if self.closed || self.owner != Owner::WebRtc(transport) || self.grace.is_some() {
            return false;
        }
        self.grace = Some(now);
        true
    }

    /// The grace's deadline passed: true, and the session closes.
    pub(crate) fn grace_ends(&mut self, now: Instant) -> bool {
        let ends = self
            .grace
            .is_some_and(|since| now.saturating_duration_since(since) >= PEER_REJOIN_GRACE);
        self.closed |= ends;
        ends
    }

    /// The idle reap decided to end the session.
    pub(crate) fn close(&mut self) {
        self.closed = true;
    }

    fn pc_owned(&self, pc: PcId, transport: u64) -> bool {
        match pc {
            PcId::Video => {
                self.current_video == Some(transport) && self.owner == Owner::WebRtc(transport)
            }
            PcId::Audio => {
                self.current_audio == Some(transport)
                    && self
                        .current_video
                        .is_some_and(|v| self.owner == Owner::WebRtc(v))
            }
        }
    }

    /// Record an ICE `Failed` edge from `pc`'s `transport` at `now` inside the ICE notify
    /// handler (#1781). Keyed to `transport` and ownership: ignored for retired transports,
    /// WebTransport-owned sessions, or a previous viewer's transport after adoption. The
    /// runner reads this record on its next poll ([`Self::observe_ice_poll`]).
    pub(crate) fn record_ice_failed(&mut self, pc: PcId, transport: u64, now: Instant) -> bool {
        if self.closed || !self.pc_owned(pc, transport) {
            return false;
        }
        let slot = match pc {
            PcId::Video => &mut self.video_ice,
            PcId::Audio => &mut self.audio_ice,
        };
        if slot.failed {
            return false;
        }
        slot.failed = true;
        slot.pending_log = Some(now);
        true
    }

    /// Reconcile the runner's polled `(ice, routed)` reading for `pc` against any failure
    /// edge recorded by [`Self::record_ice_failed`]. Returns `true` when `transport-ice-failed`
    /// should be logged now (including a failure that occurred and cleared while the runner
    /// was blocked in a swap), and arms the video deadline at the recorded edge instant.
    pub(crate) fn observe_ice_poll(
        &mut self,
        pc: PcId,
        transport: u64,
        ice: WebRTCICEConnectionState,
        routed: bool,
        now: Instant,
    ) -> bool {
        let pending_at = match pc {
            PcId::Video => self.video_ice.pending_log.take(),
            PcId::Audio => self.audio_ice.pending_log.take(),
        };
        let mut should_log = pending_at.is_some();
        if !self.pc_owned(pc, transport) {
            return should_log;
        }
        let slot = match pc {
            PcId::Video => &mut self.video_ice,
            PcId::Audio => &mut self.audio_ice,
        };
        if routed {
            slot.failed = false;
            if pc == PcId::Video {
                self.end_deadline();
            }
            return should_log;
        }
        if let Some(edge_at) = pending_at {
            if pc == PcId::Video {
                self.arm_deadline(edge_at);
            }
        } else if ice == WebRTCICEConnectionState::Failed && !slot.failed {
            slot.failed = true;
            should_log = true;
            if pc == PcId::Video {
                self.arm_deadline(now);
            }
        }
        should_log
    }

    /// The client's link this tick: `Some(true)` connected, `Some(false)` gone, `None` still
    /// connecting. A WebRTC owner's comes from `webrtc` (its transport's reading) only while
    /// its transport is `video`, the current one.
    pub(crate) fn link(&self, video: u64, webrtc: Option<bool>) -> Option<bool> {
        match self.owner {
            Owner::Wt { left, .. } => Some(!left),
            _ if self.deadline.is_some() => Some(false),
            Owner::WebRtc(t) if t == video => webrtc,
            _ => None,
        }
    }

    /// Fold one tick's [`Self::link`]: a held deadline runs from its original failure or
    /// departure instant and is never cleared by a `None` (`Checking`) tick.
    pub(crate) fn fold(&mut self, link: Option<bool>, now: Instant) {
        match link {
            Some(true) => {
                self.ever_connected = true;
                self.lost_since = None;
            }
            Some(false) => {
                self.lost_since.get_or_insert(self.deadline.unwrap_or(now));
            }
            None => {
                if self.deadline.is_none() {
                    self.lost_since = None;
                }
            }
        }
    }
}

/// [`Owned`] behind the session's media lock, shared by the runner, the WebTransport tap
/// and the WebRTC transports' description promises.
#[derive(Debug, Default)]
pub struct Ownership(Mutex<Owned>);

impl Ownership {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Owned> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hello_after_a_decided_expiry_is_refused_and_one_before_it_clears_the_grace() {
        let t0 = Instant::now();
        let past = t0 + PEER_REJOIN_GRACE;
        let mut own = Owned {
            grace: Some(t0),
            ..Owned::default()
        };
        own.set_video_transport(3);
        own.wt_accepted(1);
        assert!(!own.grace_ends(past), "the hello came first");
        own.grace = Some(t0);
        assert!(own.grace_ends(past));
        assert!(own.closed(), "a hello is refused now");
        assert!(!own.webrtc_applied(3, 0));
    }

    #[test]
    fn an_answer_from_before_an_adoption_takes_nothing() {
        let mut own = Owned::default();
        own.set_video_transport(1);
        let epoch = own.epoch();
        own.adopted();
        assert!(!own.webrtc_applied(1, epoch));
        assert!(own.webrtc_applied(1, own.epoch()), "the adopter's");
        assert!(!own.webrtc_applied(1, own.epoch()), "taken already");
    }

    #[test]
    fn a_client_that_left_is_gone_from_its_leaving() {
        let (t0, mut own) = (Instant::now(), Owned::default());
        own.wt_accepted(1);
        own.wt_left(2, t0);
        assert_eq!(own.link(9, None), Some(true), "another client left");
        own.wt_left(1, t0);
        own.fold(own.link(9, None), t0 + Duration::from_secs(5));
        assert!(own.ever_connected);
        assert_eq!(own.lost_since, Some(t0));
    }

    #[test]
    fn arm_grace_if_owner_refuses_when_ownership_moved_during_wait() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));
        // WT hello accepted while the runner slept in the 1 s SCTP stop-race wait.
        own.wt_accepted(1);
        assert!(
            !own.arm_grace_if_owner(1, t0),
            "stale WebRTC transport must not arm grace over WT owner"
        );
        assert_eq!(own.grace, None);
        assert!(!own.grace_ends(t0 + PEER_REJOIN_GRACE));
    }

    #[test]
    fn wt_departure_deadline_survives_replacement_and_checking_until_routed() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        own.wt_accepted(1);
        own.wt_left(1, t0);
        assert_eq!(own.deadline, Some(t0));
        assert_eq!(own.lost_since, Some(t0));

        // Unanswered replacement preserves the departure deadline.
        own.new_transport();
        assert!(own.ever_connected);
        assert_eq!(own.deadline, Some(t0));
        assert_eq!(own.lost_since, Some(t0));

        // In-place fallback at ICE Checking preserves the departure deadline.
        assert!(own.webrtc_applied(1, 0));
        let link = own.link(1, None);
        assert_eq!(link, Some(false));
        own.fold(link, t0 + Duration::from_secs(15));
        assert_eq!(own.lost_since, Some(t0));

        // Routed video clears the deadline.
        assert!(!own.observe_ice_poll(
            PcId::Video,
            1,
            WebRTCICEConnectionState::Connected,
            true,
            t0 + Duration::from_secs(20),
        ));
        assert_eq!(own.deadline, None);
        assert_eq!(own.lost_since, None);
    }

    #[test]
    fn rejected_first_answer_leaves_ownership_open_and_retired_transport_cannot_claim() {
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));
        assert_eq!(own.owner, Owner::WebRtc(1));

        // Replace 1 with 2; transport 1 is retired.
        own.retire_video_transport(1);
        own.set_video_transport(2);
        // A late promise from retired transport 1 cannot claim ownership.
        assert!(!own.webrtc_applied(1, 0));
        // A first valid confirmation on 2 claims ownership (any prior rejected SDP never
        // called webrtc_applied).
        assert!(own.webrtc_applied(2, 0));
        assert_eq!(own.owner, Owner::WebRtc(2));
        // A second confirmation on the same transport in the same epoch does not reclaim.
        own.wt_accepted(1);
        assert!(!own.webrtc_applied(2, 0));
        assert_eq!(
            own.owner,
            Owner::Wt {
                client: 1,
                left: false
            }
        );
    }

    #[test]
    fn ice_failure_edge_keeps_edge_timestamp_and_logs_even_if_routed_before_poll() {
        let t_fail = Instant::now();
        let t_poll = t_fail + Duration::from_secs(25);
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        // ICE notify handler records the failure edge at t_fail during a blocking swap.
        assert!(own.record_ice_failed(PcId::Video, 1, t_fail));
        assert_eq!(own.deadline, None, "runner reads the record on its poll");

        // Polling later while ICE moved off Failed to Checking keeps t_fail (not t_poll)
        // and logs once.
        assert!(own.observe_ice_poll(
            PcId::Video,
            1,
            WebRTCICEConnectionState::Checking,
            false,
            t_poll,
        ));
        assert_eq!(own.deadline, Some(t_fail));
        assert_eq!(own.lost_since, Some(t_fail));
        assert!(!own.observe_ice_poll(
            PcId::Video,
            1,
            WebRTCICEConnectionState::Failed,
            false,
            t_poll,
        ));

        // Video routes, clearing the failure; then fails and clears BEFORE the next poll.
        assert!(!own.observe_ice_poll(
            PcId::Video,
            1,
            WebRTCICEConnectionState::Connected,
            true,
            t_poll,
        ));
        assert_eq!(own.deadline, None);
        let t_fail2 = t_poll + Duration::from_secs(5);
        assert!(own.record_ice_failed(PcId::Video, 1, t_fail2));
        // Cleared to routed before poll: still logs the failure once and clears deadline.
        assert!(own.observe_ice_poll(
            PcId::Video,
            1,
            WebRTCICEConnectionState::Connected,
            true,
            t_fail2 + Duration::from_secs(20),
        ));
        assert_eq!(own.deadline, None);
    }

    #[test]
    fn wt_client_ids_are_monotonic_across_shared_ownership() {
        let mut own = Owned::default();
        assert_eq!(own.next_wt_client(), 1);
        own.adopted();
        assert_eq!(own.next_wt_client(), 2);
        own.new_transport();
        assert_eq!(own.next_wt_client(), 3);
    }
}
