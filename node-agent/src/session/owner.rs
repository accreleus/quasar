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

use super::media_evidence::SelectedPair;
use super::signaling::PcId;

/// Amendment 92 (#1005): how long a session whose peer's data channel association ended
/// waits for a rejoin.
pub(crate) const PEER_REJOIN_GRACE: Duration = Duration::from_secs(10);

/// Default RFC 3550 §6.2 minimum regular RTCP interval when `rtpsession`'s
/// `rtcp-min-interval` property cannot be read.
pub(crate) const DEFAULT_RTCP_INTERVAL: Duration = Duration::from_secs(5);

/// Minimum RTCP receiver-report evidence window (#1781): two RFC 3550 default 5 s RTCP
/// intervals so a peer reporting every 5 s (up to 7.5 s with RFC 3550 randomization)
/// stays routed even when the host's own RTCP interval is configured shorter.
pub(crate) const VIDEO_RR_EVIDENCE_FLOOR: Duration = Duration::from_secs(10);

/// Evidence window for peer RTCP receiver reports on the current video transport:
/// `max(floor, 2 × max(last_observed_rr_interval, configured_rtcp_interval))`.
pub(crate) fn rr_evidence_window(
    last_observed_rr_interval: Option<Duration>,
    configured_rtcp_interval: Duration,
) -> Duration {
    let observed = last_observed_rr_interval.unwrap_or(Duration::ZERO);
    let interval = observed.max(configured_rtcp_interval);
    VIDEO_RR_EVIDENCE_FLOOR.max(interval.saturating_mul(2))
}

/// Whether an ICE connection state counts as transport-established.
pub(crate) fn ice_is_connected(state: WebRTCICEConnectionState) -> bool {
    matches!(
        state,
        WebRTCICEConnectionState::Connected | WebRTCICEConnectionState::Completed
    )
}

/// The video transport's peer gets the stream (#1781): ICE connected, aggregate PC state
/// `connected`, its answer kept the video m-line, the host sends to it, AND the peer's
/// RTCP receiver reports on the current transport prove it is receiving video (`rr_fresh`).
pub(crate) fn video_routed(
    ice: WebRTCICEConnectionState,
    connected: bool,
    video_kept: bool,
    sending: bool,
    rr_fresh: bool,
) -> bool {
    ice_is_connected(ice) && connected && video_kept && sending && rr_fresh
}

/// Peer RTCP receiver-report progress extracted from a video `webrtcbin`'s `get-stats`
/// `remote-inbound-rtp` entry for the current video SSRC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VideoRrSample {
    /// Outbound video SSRC that the `remote-inbound-rtp` entry reports on.
    pub(crate) video_ssrc: u32,
    /// Remote peer's RTCP sender SSRC (`gst-rtpsource-stats.ssrc`), or `video_ssrc` when
    /// not separately reported.
    pub(crate) remote_ssrc: u32,
    /// Cumulative packets received by the peer (`packets-received`), when present.
    pub(crate) packets_received: Option<u64>,
    /// RFC 3550 extended highest RTP sequence number received by the peer
    /// (`gst-rtpsource-stats.rb-exthighestseq`), when present.
    pub(crate) ext_highest_seq: Option<u32>,
    /// Peer RR timestamp (`rb-lsr` non-zero middle-32 NTP bits or `rr-timestamp` /
    /// `remote-timestamp`), when present. Never the local `get-stats` query clock.
    pub(crate) rr_timestamp: Option<u64>,
}

impl VideoRrSample {
    /// True when the first RR sample observed on a newly-current video transport carries
    /// actual peer-receipt evidence (non-zero received packets, an extended highest
    /// sequence number from an RR block, or a non-zero RR timestamp).
    pub(crate) fn has_initial_evidence(&self) -> bool {
        self.packets_received.is_some_and(|p| p > 0)
            || self.ext_highest_seq.is_some()
            || self.rr_timestamp.is_some_and(|ts| ts > 0)
    }

    /// True when `self` proves a newer RTCP receiver report arrived than `prev` for the
    /// same `(video_ssrc, remote_ssrc)` pair.
    pub(crate) fn advanced_from(&self, prev: &Self) -> bool {
        if self.video_ssrc != prev.video_ssrc || self.remote_ssrc != prev.remote_ssrc {
            return false;
        }
        let packets_advanced = match (self.packets_received, prev.packets_received) {
            (Some(cur), Some(old)) => cur > old,
            (Some(cur), None) => cur > 0,
            _ => false,
        };
        let seq_advanced = match (self.ext_highest_seq, prev.ext_highest_seq) {
            (Some(cur), Some(old)) => (cur.wrapping_sub(old) as i32) > 0,
            (Some(_), None) => true,
            _ => false,
        };
        let ts_advanced = match (self.rr_timestamp, prev.rr_timestamp) {
            (Some(cur), Some(old)) if cur > 0 => {
                if cur <= u64::from(u32::MAX) && old <= u64::from(u32::MAX) {
                    ((cur as u32).wrapping_sub(old as u32) as i32) > 0
                } else {
                    cur > old
                }
            }
            (Some(cur), None) => cur > 0,
            _ => false,
        };
        packets_advanced || seq_advanced || ts_advanced
    }
}

/// Snapshot read from the video `webrtcbin`'s `get-stats` outside the `Ownership` lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VideoStatsReading {
    /// Video `remote-inbound-rtp` sample for the current video SSRC, if any RR exists yet.
    pub(crate) rr: Option<VideoRrSample>,
    /// Selected ICE candidate pair (`local` and `remote` `address:port`), from the same
    /// `get-stats` read.
    pub(crate) selected_pair: Option<SelectedPair>,
    /// Configured minimum regular RTCP interval for this transport.
    pub(crate) configured_rtcp_interval: Duration,
}

impl Default for VideoStatsReading {
    fn default() -> Self {
        Self {
            rr: None,
            selected_pair: None,
            configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
        }
    }
}

/// One tick's read of the video transport, gathered outside the `Ownership` lock
/// (lock order: `webrtcbin` → `Ownership`).
#[derive(Debug, Clone)]
pub(crate) struct VideoReading {
    pub(crate) ice: WebRTCICEConnectionState,
    pub(crate) connected: bool,
    pub(crate) video_kept: bool,
    pub(crate) sending: bool,
    /// `None` when `get-stats` could not be read (no element, promise error / expired).
    pub(crate) stats: Option<VideoStatsReading>,
}

/// Cause recorded on `token = "idle-deadline-started"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeadlineStartCause {
    IceFailed,
    WtLeft,
    MediaEvidenceLost,
}

impl DeadlineStartCause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::IceFailed => "ice_failed",
            Self::WtLeft => "wt_left",
            Self::MediaEvidenceLost => "media_evidence_lost",
        }
    }
}

/// Cause recorded on `token = "idle-deadline-cleared"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeadlineClearCause {
    VideoReceived,
    WtAccepted,
    Adopted,
}

impl DeadlineClearCause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::VideoReceived => "video_received",
            Self::WtAccepted => "wt_accepted",
            Self::Adopted => "adopted",
        }
    }
}

/// Warnings the caller should emit for one video poll reconciliation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VideoPollOutcome {
    /// Emit `token = "transport-ice-failed"` for the video PC.
    pub(crate) log_ice_failed: bool,
    /// Emit `token = "transport-video-evidence-lost"` for the video PC (M2).
    pub(crate) log_media_evidence_lost: bool,
}

fn pair_endpoints(pair: Option<&SelectedPair>) -> (&str, &str) {
    match pair {
        Some(p) => (p.local.as_str(), p.remote.as_str()),
        None => ("none", "none"),
    }
}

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

/// Peer RTCP receiver-report evidence state for the current video transport (#1781).
#[derive(Debug, Default)]
struct VideoRrState {
    /// Latest RR sample observed on the current video transport.
    last_rr: Option<VideoRrSample>,
    /// Monotonic instant when the latest RR advance was observed on the current transport.
    last_evidence_at: Option<Instant>,
    /// Interval between the two most recent healthy consecutive RR advances.
    last_rr_interval: Option<Duration>,
    /// True once video was routed (including fresh RR evidence) on this transport while
    /// the deadline was clear; enables re-arming when RR stops while ICE stays connected.
    was_routed: bool,
    /// True once a deadline is armed (or an ICE failure occurred) on this transport:
    /// requires a new RR advance after the failure before this transport can count as
    /// routed again, so stale pre-failure RR within the window cannot clear the deadline.
    need_fresh_rr: bool,
    /// Suppresses duplicate `transport-video-evidence-lost` warnings until video routes
    /// again or the transport changes.
    evidence_lost_logged: bool,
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
    /// A held idle deadline: started when the owner's video ICE failed, video RR evidence
    /// stopped while ICE stayed connected, or a WebTransport client departed; survives
    /// handoffs until video is proven received again, a WebTransport client is accepted,
    /// or an adoption resets the session.
    pub(crate) deadline: Option<Instant>,
    /// Logged `idle-deadline-kept` once for the current armed deadline episode.
    deadline_kept_logged: bool,
    /// The idle clock: the owner ever connected, and since when it has been gone.
    pub(crate) ever_connected: bool,
    pub(crate) lost_since: Option<Instant>,
    video_ice: IceFailureState,
    audio_ice: IceFailureState,
    video_rr: VideoRrState,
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
        let changed = self.current_video != Some(transport);
        self.current_video = Some(transport);
        self.video_ice.failed = false;
        if changed {
            self.video_rr = VideoRrState {
                need_fresh_rr: self.deadline.is_some(),
                ..VideoRrState::default()
            };
        }
    }

    /// Clear `transport` as the current video transport before retiring it, so an in-flight
    /// promise or ICE callback during teardown cannot claim ownership or record a failure.
    pub(crate) fn retire_video_transport(&mut self, transport: u64) {
        if self.current_video == Some(transport) {
            self.current_video = None;
            self.video_ice.failed = false;
            self.video_rr = VideoRrState::default();
        }
    }

    /// Record the current audio transport id (or `None` when audio is absent or retiring).
    pub(crate) fn set_audio_transport(&mut self, transport: Option<u64>) {
        self.current_audio = transport;
        self.audio_ice.failed = false;
    }

    /// Arm (or preserve an earlier) held idle deadline at `at`, carrying the original
    /// departure/failure time across handoffs until video is received again. Logs
    /// `idle-deadline-started` once when the deadline transitions from clear to armed.
    pub(crate) fn arm_deadline(
        &mut self,
        at: Instant,
        cause: DeadlineStartCause,
        pair: Option<&SelectedPair>,
    ) {
        let origin = self.lost_since.map_or(at, |s| s.min(at));
        let was_armed = self.deadline.is_some();
        let d = self.deadline.get_or_insert(origin);
        if origin < *d {
            *d = origin;
        }
        let armed_at = *d;
        self.lost_since = Some(armed_at);
        self.video_rr.need_fresh_rr = true;
        if !was_armed {
            self.deadline_kept_logged = false;
            let (local, remote) = pair_endpoints(pair);
            tracing::info!(
                token = "idle-deadline-started",
                cause = cause.as_str(),
                at = ?armed_at,
                local = local,
                remote = remote,
                "idle deadline started (cause={}, local={local}, remote={remote})",
                cause.as_str()
            );
        }
    }

    /// The held idle deadline ends; the idle clock starts clean. Logs
    /// `idle-deadline-cleared` once when an armed deadline clears.
    pub(crate) fn end_deadline(&mut self, cause: DeadlineClearCause, pair: Option<&SelectedPair>) {
        if self.deadline.take().is_some() {
            self.lost_since = None;
            self.deadline_kept_logged = false;
            let (local, remote) = pair_endpoints(pair);
            tracing::info!(
                token = "idle-deadline-cleared",
                cause = cause.as_str(),
                local = local,
                remote = remote,
                "idle deadline cleared (cause={}, local={local}, remote={remote})",
                cause.as_str()
            );
        }
    }

    /// Log `idle-deadline-kept` once per armed deadline episode when a handoff or rebuild
    /// preserves the running deadline.
    fn log_deadline_kept_once(&mut self, reason: &'static str) {
        if self.deadline.is_some() && !self.deadline_kept_logged {
            self.deadline_kept_logged = true;
            tracing::info!(
                token = "idle-deadline-kept",
                reason = reason,
                "idle deadline kept across {reason}"
            );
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
        self.end_deadline(DeadlineClearCause::WtAccepted, None);
        self.ever_connected = true;
        self.lost_since = None;
        self.video_ice.failed = false;
        self.audio_ice.failed = false;
        // Keep `video_rr.last_rr` so a stale pre-takeover RR on the same video transport
        // cannot look like a fresh initial RR if the session later falls back in place.
        self.video_rr.was_routed = false;
        self.video_rr.last_evidence_at = None;
        self.video_rr.last_rr_interval = None;
        self.video_rr.need_fresh_rr = false;
        self.video_rr.evidence_lost_logged = false;
    }

    /// WebTransport client `client` is gone: if it owns the session, the loss runs from now
    /// and survives a fallback handoff until video is proven received again.
    pub(crate) fn wt_left(&mut self, client: u64, now: Instant) {
        if self.owner
            == (Owner::Wt {
                client,
                left: false,
            })
        {
            self.owner = Owner::Wt { client, left: true };
            self.arm_deadline(now, DeadlineStartCause::WtLeft, None);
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
        self.log_deadline_kept_once("webrtc_handoff");
        true
    }

    /// A new session adopted the runtime (amendment 39): the previous viewer owns nothing,
    /// and nothing it applied later counts.
    pub(crate) fn adopted(&mut self) {
        self.epoch += 1;
        self.owner = Owner::None;
        self.grace = None;
        self.end_deadline(DeadlineClearCause::Adopted, None);
        self.ever_connected = false;
        self.lost_since = None;
        self.video_ice = IceFailureState::default();
        self.audio_ice = IceFailureState::default();
        // Keep `video_rr.last_rr` on the underlying transport when adoption keeps it without
        // a restream, so the previous viewer's stale RR cannot look like a fresh initial RR.
        self.video_rr.was_routed = false;
        self.video_rr.last_evidence_at = None;
        self.video_rr.last_rr_interval = None;
        self.video_rr.need_fresh_rr = false;
        self.video_rr.evidence_lost_logged = false;
    }

    /// A new peer's answer replaced the video transport: its clock starts afresh, unless a
    /// held idle deadline (from video ICE failure, lost video RR evidence, or WebTransport
    /// departure) is already running.
    pub(crate) fn new_transport(&mut self) {
        self.grace = None;
        if self.deadline.is_none() {
            self.ever_connected = false;
            self.lost_since = None;
        } else {
            self.log_deadline_kept_once("transport_replaced");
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

    /// The idle reap decided to end the session: close ownership and log
    /// `idle-deadline-fired` once.
    pub(crate) fn fire_idle_reap(
        &mut self,
        age: Duration,
        end_reason: &'static str,
        reason: &'static str,
    ) {
        self.closed = true;
        tracing::info!(
            token = "idle-deadline-fired",
            age_s = age.as_secs(),
            age_ms = age.as_millis() as u64,
            end_reason = end_reason,
            reason = reason,
            "idle deadline fired after {}s (end_reason={end_reason}, reason={reason})",
            age.as_secs()
        );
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
    /// runner reads this record on its next poll ([`Self::observe_video_poll`] /
    /// [`Self::observe_audio_poll`]).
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

    /// Reconcile the runner's polled video transport reading (gathered outside the
    /// `Ownership` lock) against any failure edge recorded by [`Self::record_ice_failed`]
    /// and against RTCP receiver-report peer-receipt evidence (#1781).
    pub(crate) fn observe_video_poll(
        &mut self,
        transport: u64,
        reading: &VideoReading,
        now: Instant,
    ) -> VideoPollOutcome {
        let pending_at = self.video_ice.pending_log.take();
        let mut outcome = VideoPollOutcome {
            log_ice_failed: pending_at.is_some(),
            log_media_evidence_lost: false,
        };
        if !self.pc_owned(PcId::Video, transport) {
            return outcome;
        }

        let stats = reading.stats.as_ref();
        let selected_pair = stats.and_then(|s| s.selected_pair.as_ref());
        let configured_rtcp = stats.map_or(DEFAULT_RTCP_INTERVAL, |s| s.configured_rtcp_interval);
        let prev_window = rr_evidence_window(self.video_rr.last_rr_interval, configured_rtcp);

        // Unreadable stats (`None`) or absent `remote-inbound-rtp` (`rr: None`) never count
        // as routed.
        let (rr_advanced, rr_present) = match stats.and_then(|s| s.rr.as_ref()) {
            None => (false, false),
            Some(sample) => {
                let advanced = match self.video_rr.last_rr.as_ref() {
                    None => {
                        if sample.has_initial_evidence() {
                            self.video_rr.last_rr = Some(sample.clone());
                            true
                        } else {
                            false
                        }
                    }
                    Some(prev)
                        if prev.video_ssrc != sample.video_ssrc
                            || prev.remote_ssrc != sample.remote_ssrc =>
                    {
                        // Different SSRC on the same transport: reset baseline without
                        // counting the switch itself as an advance.
                        self.video_rr.last_rr = Some(sample.clone());
                        false
                    }
                    Some(prev) => {
                        if sample.advanced_from(prev) {
                            self.video_rr.last_rr = Some(sample.clone());
                            true
                        } else {
                            false
                        }
                    }
                };
                (advanced, true)
            }
        };

        if rr_advanced {
            if let Some(prev_at) = self.video_rr.last_evidence_at {
                let gap = now.saturating_duration_since(prev_at);
                // Measure steady-state RR cadence only while healthy and unarmed so an
                // outage gap cannot inflate the evidence window.
                if self.deadline.is_none() && gap <= prev_window {
                    self.video_rr.last_rr_interval = Some(gap);
                }
            }
            self.video_rr.last_evidence_at = Some(now);
            self.video_rr.need_fresh_rr = false;
        } else if pending_at.is_some() {
            // An ICE failure edge happened since the last poll and no new RR arrived after
            // it: pre-failure RR within the window must not clear the failure if ICE flapped
            // back to Connected/Completed on a dead path.
            self.video_rr.need_fresh_rr = true;
        }

        let window = rr_evidence_window(self.video_rr.last_rr_interval, configured_rtcp);
        let rr_within_window = self
            .video_rr
            .last_evidence_at
            .is_some_and(|at| now.saturating_duration_since(at) <= window);
        let rr_fresh = rr_present && rr_within_window && !self.video_rr.need_fresh_rr;
        let routed = video_routed(
            reading.ice,
            reading.connected,
            reading.video_kept,
            reading.sending,
            rr_fresh,
        );

        if routed {
            self.video_ice.failed = false;
            self.video_rr.was_routed = true;
            self.video_rr.evidence_lost_logged = false;
            self.end_deadline(DeadlineClearCause::VideoReceived, selected_pair);
            return outcome;
        }

        if let Some(edge_at) = pending_at {
            self.arm_deadline(edge_at, DeadlineStartCause::IceFailed, selected_pair);
        } else if reading.ice == WebRTCICEConnectionState::Failed && !self.video_ice.failed {
            self.video_ice.failed = true;
            outcome.log_ice_failed = true;
            self.arm_deadline(now, DeadlineStartCause::IceFailed, selected_pair);
        } else if self.deadline.is_none()
            && self.video_rr.was_routed
            && ice_is_connected(reading.ice)
            && !rr_within_window
        {
            // M2: video was routed, ICE still reads Connected/Completed, and peer RR
            // evidence stopped for longer than the evidence window: re-arm from the last
            // evidence time and log once.
            if let Some(last_at) = self.video_rr.last_evidence_at {
                if !self.video_rr.evidence_lost_logged {
                    self.video_rr.evidence_lost_logged = true;
                    outcome.log_media_evidence_lost = true;
                }
                self.arm_deadline(
                    last_at,
                    DeadlineStartCause::MediaEvidenceLost,
                    selected_pair,
                );
            }
        }
        outcome
    }

    /// Reconcile the runner's polled audio `(ice, routed)` reading against any failure
    /// edge recorded by [`Self::record_ice_failed`]. Audio stays as it is: ICE/DTLS only,
    /// never starts or clears the video idle deadline.
    pub(crate) fn observe_audio_poll(
        &mut self,
        transport: u64,
        ice: WebRTCICEConnectionState,
        routed: bool,
    ) -> bool {
        let pending_at = self.audio_ice.pending_log.take();
        let mut should_log = pending_at.is_some();
        if !self.pc_owned(PcId::Audio, transport) {
            return should_log;
        }
        if routed {
            self.audio_ice.failed = false;
            return should_log;
        }
        if pending_at.is_none() && ice == WebRTCICEConnectionState::Failed && !self.audio_ice.failed
        {
            self.audio_ice.failed = true;
            should_log = true;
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

    fn sample_pair() -> SelectedPair {
        SelectedPair {
            local: "192.0.2.10:50000".into(),
            remote: "198.51.100.7:41234".into(),
        }
    }

    fn video_reading(
        ice: WebRTCICEConnectionState,
        routed_local: bool,
        packets_received: Option<u64>,
    ) -> VideoReading {
        VideoReading {
            ice,
            connected: routed_local,
            video_kept: routed_local,
            sending: routed_local,
            stats: Some(VideoStatsReading {
                rr: packets_received.map(|p| VideoRrSample {
                    video_ssrc: 0x1111_2222,
                    remote_ssrc: 0x3333_4444,
                    packets_received: Some(p),
                    ext_highest_seq: None,
                    rr_timestamp: None,
                }),
                selected_pair: Some(sample_pair()),
                configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
            }),
        }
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

        // Routed video with peer RR evidence clears the deadline.
        assert!(
            !own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Connected, true, Some(50)),
                t0 + Duration::from_secs(20),
            )
            .log_ice_failed
        );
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
        assert!(
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Checking, false, None),
                t_poll,
            )
            .log_ice_failed
        );
        assert_eq!(own.deadline, Some(t_fail));
        assert_eq!(own.lost_since, Some(t_fail));
        assert!(
            !own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Failed, false, None),
                t_poll,
            )
            .log_ice_failed
        );

        // Video routes with RR evidence, clearing the failure; then fails and clears with
        // newer RR BEFORE the next poll.
        assert!(
            !own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Connected, true, Some(100)),
                t_poll,
            )
            .log_ice_failed
        );
        assert_eq!(own.deadline, None);
        let t_fail2 = t_poll + Duration::from_secs(5);
        assert!(own.record_ice_failed(PcId::Video, 1, t_fail2));
        // Cleared to routed with fresh RR advance before poll: still logs the failure once
        // and leaves deadline clear.
        assert!(
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Connected, true, Some(200)),
                t_fail2 + Duration::from_secs(20),
            )
            .log_ice_failed
        );
        assert_eq!(own.deadline, None);
    }

    #[test]
    fn rr_evidence_window_respects_floor_and_scales_with_intervals() {
        // Default 5 s RTCP interval: 2 × 5 s = 10 s (matches floor, covers 5 s peer).
        assert_eq!(
            rr_evidence_window(None, DEFAULT_RTCP_INTERVAL),
            Duration::from_secs(10)
        );
        assert_eq!(
            rr_evidence_window(Some(Duration::from_secs(5)), DEFAULT_RTCP_INTERVAL),
            Duration::from_secs(10)
        );
        // Short configured + short observed interval still holds the floor.
        assert_eq!(
            rr_evidence_window(Some(Duration::from_secs(1)), Duration::from_secs(1)),
            VIDEO_RR_EVIDENCE_FLOOR
        );
        // Larger observed RR interval scales 2× above the floor.
        assert_eq!(
            rr_evidence_window(Some(Duration::from_secs(8)), DEFAULT_RTCP_INTERVAL),
            Duration::from_secs(16)
        );
        // Larger configured RTCP interval scales 2× above the floor.
        assert_eq!(
            rr_evidence_window(Some(Duration::from_secs(2)), Duration::from_secs(9)),
            Duration::from_secs(18)
        );
    }

    #[test]
    fn retired_transport_and_different_remote_ssrc_never_clear_the_deadline() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        // Routed on transport 1 with remote SSRC 0x3333_4444.
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Connected, true, Some(100)),
            t0,
        );
        // ICE fails at t0 + 10 s -> arms deadline.
        let t_fail = t0 + Duration::from_secs(10);
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Failed, false, Some(100)),
            t_fail,
        );
        assert_eq!(own.deadline, Some(t_fail));

        // A report from a DIFFERENT remote SSRC does not count as advancing the current
        // remote SSRC's counter on its first sight.
        let other_ssrc = VideoReading {
            ice: WebRTCICEConnectionState::Completed,
            connected: true,
            video_kept: true,
            sending: true,
            stats: Some(VideoStatsReading {
                rr: Some(VideoRrSample {
                    video_ssrc: 0x1111_2222,
                    remote_ssrc: 0x9999_8888,
                    packets_received: Some(9999),
                    ext_highest_seq: None,
                    rr_timestamp: None,
                }),
                selected_pair: Some(sample_pair()),
                configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
            }),
        };
        own.observe_video_poll(1, &other_ssrc, t_fail + Duration::from_secs(1));
        assert_eq!(
            own.deadline,
            Some(t_fail),
            "switching remote SSRC without advancing must not clear the deadline"
        );

        // Replace transport 1 with transport 2; late advancing RR on retired transport 1
        // must never clear the deadline.
        own.retire_video_transport(1);
        own.set_video_transport(2);
        own.new_transport();
        assert!(own.webrtc_applied(2, 0));
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Completed, true, Some(500)),
            t_fail + Duration::from_secs(2),
        );
        assert_eq!(
            own.deadline,
            Some(t_fail),
            "retired transport's late RR must never clear the deadline"
        );
    }

    #[test]
    fn deadline_log_tokens_emit_once_per_edge_with_candidate_pair() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        let lines = crate::test_log::logged(|| {
            // Start deadline on ICE failure -> logs idle-deadline-started once.
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Failed, false, None),
                t0,
            );
            // Subsequent failed polls must NOT re-log started.
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Failed, false, None),
                t0 + Duration::from_secs(1),
            );
            // Rebuild + handoff preserves deadline -> logs idle-deadline-kept ONCE for episode.
            own.retire_video_transport(1);
            own.set_video_transport(2);
            own.new_transport();
            assert!(own.webrtc_applied(2, 0));
            // Additional polls without RR must NOT re-log kept.
            own.observe_video_poll(
                2,
                &video_reading(WebRTCICEConnectionState::Completed, true, None),
                t0 + Duration::from_secs(2),
            );
            // RR arrives on transport 2 -> logs idle-deadline-cleared once with candidate pair.
            own.observe_video_poll(
                2,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(10)),
                t0 + Duration::from_secs(3),
            );
            // Further routed polls must NOT re-log cleared.
            own.observe_video_poll(
                2,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(20)),
                t0 + Duration::from_secs(8),
            );
            // WT departure -> cleared on wt_accepted; then WT departure -> cleared on adopted.
            own.wt_accepted(1);
            own.wt_left(1, t0 + Duration::from_secs(10));
            own.wt_accepted(2);
            own.wt_left(2, t0 + Duration::from_secs(15));
            own.adopted();
            // Fire logs idle-deadline-fired once with age and end_reason.
            own.fire_idle_reap(
                Duration::from_secs(120),
                "idle_timeout",
                "idle: transport lost",
            );
        });

        let started: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("idle-deadline-started"))
            .collect();
        let kept: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("idle-deadline-kept"))
            .collect();
        let cleared: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("idle-deadline-cleared"))
            .collect();
        let fired: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("idle-deadline-fired"))
            .collect();

        assert_eq!(started.len(), 3, "started lines: {started:?}");
        assert!(
            started[0].contains("cause=ice_failed") || started[0].contains("cause=\"ice_failed\"")
        );
        assert!(started[0].contains("192.0.2.10:50000"));
        assert!(started[0].contains("198.51.100.7:41234"));
        assert!(started[1].contains("wt_left"));
        assert!(started[2].contains("wt_left"));

        assert_eq!(kept.len(), 1, "kept must log once per episode: {kept:?}");

        assert_eq!(cleared.len(), 3, "cleared lines: {cleared:?}");
        assert!(cleared[0].contains("video_received"));
        assert!(cleared[0].contains("192.0.2.10:50000"));
        assert!(cleared[0].contains("198.51.100.7:41234"));
        assert!(cleared[1].contains("wt_accepted"));
        assert!(cleared[2].contains("adopted"));

        assert_eq!(fired.len(), 1, "fired lines: {fired:?}");
        assert!(fired[0].contains("idle_timeout"));
        assert!(fired[0].contains("120"));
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
