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

#[derive(Debug, Default)]
pub(crate) struct Owned {
    pub(crate) owner: Owner,
    /// Adoptions so far: an answer applied for an earlier one is the previous viewer's.
    epoch: u64,
    /// Amendment 92's grace, since the owner's association ended.
    pub(crate) grace: Option<Instant>,
    /// The failure-held idle deadline: the owner's video ICE failed then and it has not been
    /// routed since.
    pub(crate) failure: Option<Instant>,
    /// The idle clock: the owner ever connected, and since when it has been gone.
    pub(crate) ever_connected: bool,
    pub(crate) lost_since: Option<Instant>,
    closed: bool,
}

impl Owned {
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The failure-held deadline ends; the idle clock starts clean.
    pub(crate) fn end_failure(&mut self) {
        if self.failure.take().is_some() {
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
        self.end_failure();
        self.ever_connected = true;
        self.lost_since = None;
    }

    /// WebTransport client `client` is gone: if it owns the session, the loss runs from now.
    pub(crate) fn wt_left(&mut self, client: u64, now: Instant) {
        if self.owner
            == (Owner::Wt {
                client,
                left: false,
            })
        {
            self.owner = Owner::Wt { client, left: true };
            self.lost_since = Some(now);
        }
    }

    /// webrtcbin applied an answer naming a peer on video transport `transport`, given in
    /// adoption `epoch`, the transport's `first`. True when that peer takes the session:
    /// a transport's first answer does, and after an adoption the adopting viewer's first
    /// (which may land in place on the transport it found).
    pub(crate) fn webrtc_applied(&mut self, transport: u64, epoch: u64, first: bool) -> bool {
        if self.closed || epoch != self.epoch || !(first || self.owner == Owner::None) {
            return false;
        }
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
        self.failure = None;
        self.ever_connected = false;
        self.lost_since = None;
    }

    /// A new peer's answer replaced the video transport: its clock starts afresh, unless a
    /// failure-held deadline runs.
    pub(crate) fn new_transport(&mut self) {
        self.grace = None;
        if self.failure.is_none() {
            self.ever_connected = false;
            self.lost_since = None;
        }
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

    /// The client's link this tick: `Some(true)` connected, `Some(false)` gone, `None` still
    /// connecting. A WebRTC owner's comes from `webrtc` (its transport's reading) only while
    /// its transport is `video`, the current one.
    pub(crate) fn link(&self, video: u64, webrtc: Option<bool>) -> Option<bool> {
        match self.owner {
            Owner::Wt { left, .. } => Some(!left),
            _ if self.failure.is_some() => Some(false),
            Owner::WebRtc(t) if t == video => webrtc,
            _ => None,
        }
    }

    /// Fold one tick's [`Self::link`]: a failure-held deadline runs from the failure, or from
    /// a loss already running then.
    pub(crate) fn fold(&mut self, link: Option<bool>, now: Instant) {
        match link {
            Some(true) => {
                self.ever_connected = true;
                self.lost_since = None;
            }
            Some(false) => {
                self.lost_since.get_or_insert(self.failure.unwrap_or(now));
            }
            None => self.lost_since = None,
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
        own.wt_accepted(1);
        assert!(!own.grace_ends(past), "the hello came first");
        own.grace = Some(t0);
        assert!(own.grace_ends(past));
        assert!(own.closed(), "a hello is refused now");
        assert!(!own.webrtc_applied(3, 0, true));
    }

    #[test]
    fn an_answer_from_before_an_adoption_takes_nothing() {
        let mut own = Owned::default();
        let epoch = own.epoch();
        own.adopted();
        assert!(!own.webrtc_applied(1, epoch, true));
        assert!(own.webrtc_applied(1, own.epoch(), false), "the adopter's");
        assert!(!own.webrtc_applied(1, own.epoch(), false), "taken already");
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
}
