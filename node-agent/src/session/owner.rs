//! The session's accepted media owner (#1781, `protocol/signaling.md` amendment 111), and
//! everything the idle reap and amendment 92's peer-rejoin grace decide from it, under one
//! lock: the owner, the grace, the failure-held deadline and the idle clock.
//!
//! Only a confirmed fact sets the owner: an answer webrtcbin applied (its promise, past the
//! duplicate-answer gate) or an accepted WebTransport `hello`. Each changes the owner, the
//! grace and the deadline in one step under the lock, and the runner's expiry checks take
//! the same lock and close it: a `hello` after a decided expiry is refused, one before it
//! is seen. Lock order: this lock, then `webtransport::Media`'s.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use gstreamer_webrtc::WebRTCICEConnectionState;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use super::media_evidence::SelectedPair;
use super::signaling::PcId;

/// Amendment 92 (#1005): how long a session whose peer's data channel association ended
/// waits for a rejoin.
pub(crate) const PEER_REJOIN_GRACE: Duration = Duration::from_secs(10);

/// Default RFC 3550 §6.2 minimum regular RTCP interval when `rtpsession`'s
/// `rtcp-min-interval` property cannot be read.
pub(crate) const DEFAULT_RTCP_INTERVAL: Duration = Duration::from_secs(5);

/// Minimum RTCP receiver-report evidence window (#1781): 30 s.
///
/// Lab evidence on a clean Photon session: the first RR gap after connect was 11.35 s
/// (which falsely started the idle deadline under the earlier 10 s floor), and
/// steady-state spacing was 5.0 s median / 7.4 s p95 (RFC 3550 randomisation).
///
/// Cost: because the evidence-loss deadline starts at detection (no backdating), a dead
/// session whose ICE stays connected is held up to one evidence window longer before
/// reaping. The coordinator accepts that trade-off to eliminate false starts on clean
/// sessions.
///
/// Note (Seat A F6): GStreamer's `rtpsession` ignores `rtcp-min-interval` under (S)AVPF
/// (which `webrtcbin` always uses), so the `configured_rtcp_interval` term is effectively
/// always the 5 s RFC 3550 default (2 × 5 s = 10 s), well below this 30 s floor.
pub(crate) const VIDEO_RR_EVIDENCE_FLOOR: Duration = Duration::from_secs(30);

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
    /// same outbound `video_ssrc`. Keyed on `video_ssrc` only (Seat A F5): GStreamer 1.28
    /// can report either the local or peer SSRC as `remote_ssrc`, and a flip must not cost
    /// an advance.
    pub(crate) fn advanced_from(&self, prev: &Self) -> bool {
        if self.video_ssrc != prev.video_ssrc {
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
    /// Monotonic instant when the `get-stats` read that produced this snapshot began, so a
    /// cached or in-flight read started before a failure edge cannot satisfy `need_fresh_rr`.
    /// `None` in synthetic tests defaults to the poll's `now`.
    pub(crate) read_started_at: Option<Instant>,
}

impl Default for VideoStatsReading {
    fn default() -> Self {
        Self {
            rr: None,
            selected_pair: None,
            configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
            read_started_at: None,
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

fn format_wall_rfc3339(wall_now: SystemTime, now: Instant, target: Instant) -> String {
    let wall = if target <= now {
        wall_now
            .checked_sub(now.saturating_duration_since(target))
            .unwrap_or(wall_now)
    } else {
        wall_now
            .checked_add(target.saturating_duration_since(now))
            .unwrap_or(wall_now)
    };
    OffsetDateTime::from(wall)
        .format(&Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Which routing-evidence rule applies to a video transport (#1781 Item 10 / R6 Item 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvidenceRule {
    /// Class (a): at least two video receiver reports (a first advance on an earlier report)
    /// have been seen on this transport.
    Rr,
    /// Class (b): zero or one receiver report has been seen on this transport (legacy check).
    Legacy,
}

impl EvidenceRule {
    fn as_str(self) -> &'static str {
        match self {
            Self::Rr => "rr",
            Self::Legacy => "legacy",
        }
    }
}

/// Once-per-episode log suppression for deadline and evidence-loss tokens (#1781 S1).
///
/// An episode begins when a deadline arms and ends only when evidence has been steady
/// again for a full evidence window (or on an ownership change: `wt_accepted` / `adopted`).
#[derive(Debug, Default)]
struct DeadlineEpisode {
    started_logged: bool,
    kept_logged: bool,
    cleared_logged: bool,
    evidence_lost_logged: bool,
    /// Monotonic instant when the episode's deadline cleared via `VideoReceived` and
    /// steady routed ticks began; `None` while armed or outside an episode.
    steady_since: Option<Instant>,
}

impl DeadlineEpisode {
    fn reset(&mut self) {
        *self = Self::default();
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

/// A control-plane connection (amendment 111 `C`): up while the agent loop holds the strong
/// side, and every new connection is a different one.
pub type Connection = std::sync::Weak<()>;

/// Who a transport's `transport_failed` goes to (`protocol/signaling-transport-failed.md`
/// §2.1 `bind`): the attachment and connection of the last answer applied to it.
#[derive(Debug, Clone)]
pub struct Binding {
    pub attachment_id: String,
    pub connection: Connection,
    /// False once the binding ended (H1, H2, H8–H10): a report still queued for it must
    /// never be written.
    standing: Arc<AtomicBool>,
}

impl Binding {
    pub(crate) fn new(attachment_id: String, connection: Connection) -> Self {
        Self {
            attachment_id,
            connection,
            standing: Arc::new(AtomicBool::new(true)),
        }
    }

    fn same(&self, other: &Self) -> bool {
        self.attachment_id == other.attachment_id && self.connection.ptr_eq(&other.connection)
    }

    fn up(&self) -> bool {
        self.connection.strong_count() > 0
    }

    /// May a report for this binding be written on connection `on` now (H5, H11)?
    pub fn writable(&self, on: &Connection) -> bool {
        self.standing.load(Ordering::SeqCst) && self.up() && self.connection.ptr_eq(on)
    }
}

/// One PC's state for its current transport: the ICE failure edge (#1781) and amendment
/// 111's report record (§2.1 `bind`, `told`, `failed`, `dtls`, `dtls_before_failed`).
#[derive(Debug, Default)]
struct IceFailureState {
    /// True from the first `Failed` edge until cleared by class (a) receipt evidence (or
    /// replacement / WT takeover / adoption; a class (b) non-reporting transport never
    /// leaves `failed` in place): suppresses duplicate logs and preserves the first
    /// failure's instant.
    failed: bool,
    /// Unread failure edge recorded by the ICE notify handler, carrying its exact instant.
    /// Drained by the runner so a failure that clears during a blocking swap still logs.
    pending_log: Option<Instant>,
    /// The host observed this transport's DTLS handshake complete (H6).
    dtls: bool,
    /// `dtls` as it read when `failed` was set (H4); cleared only with `failed` (H12).
    dtls_before_failed: bool,
    bind: Option<Binding>,
    /// The attachments a report for this transport went to.
    told: Vec<String>,
}

impl IceFailureState {
    /// H4: the ICE failure is observed.
    fn fail(&mut self) {
        self.failed = true;
        self.dtls_before_failed = self.dtls;
    }

    fn clear_failed(&mut self) {
        self.failed = false;
        self.dtls_before_failed = false;
    }

    /// `bind := none`, and a report queued for the binding is never written.
    fn unbind(&mut self) {
        if let Some(gone) = self.bind.take() {
            gone.standing.store(false, Ordering::SeqCst);
        }
    }

    /// H8: the transport is retired, or its successor starts, and nothing of it is left. An
    /// unread failure edge must never reach the successor, where it would start a deadline
    /// from a failure that was not its own (#1803). A takeover reads the video transport's
    /// last reading first (`SessionTransports::retire_video`); an edge nobody read is dropped.
    fn retire(&mut self) {
        self.unbind();
        let pending_log = self.pending_log;
        *self = Self {
            pending_log,
            ..Self::default()
        };
    }

    /// H10: the binding goes and the previous viewer's failure with it, and `told`, whose
    /// entries name the ended session's attachments; `dtls` stays the transport's.
    fn adopted(&mut self) {
        self.unbind();
        self.clear_failed();
        self.pending_log = None;
        self.told.clear();
    }
}

/// One PC's offer numbers (`protocol/signaling-transport-failed.md` O1, O2), kept under the
/// ownership lock so the thread that makes an offer and the runner that reads an answer
/// agree on the answerable one.
#[derive(Debug, Default)]
struct Offers {
    /// `offer_seq` of the newest offer on this PC. Never reset for the runtime's life.
    seq: u64,
    /// `offer_seq` of the answerable offer.
    ans: Option<u64>,
    /// Transport ids rise for the process's life: a transport below this one is retired.
    floor: u64,
}

impl Offers {
    /// O2: every transport below `floor` is retired, and nothing is answerable until a
    /// later one's first offer.
    fn retire_below(&mut self, floor: u64) {
        if floor > self.floor {
            self.floor = floor;
            self.ans = None;
        }
    }
}

/// Peer RTCP receiver-report evidence state for the current video transport (#1781).
#[derive(Debug, Default)]
struct VideoRrState {
    /// Latest RR sample observed on the current video transport.
    last_rr: Option<VideoRrSample>,
    /// Monotonic instant when the latest RR advance was observed on the current transport.
    last_evidence_at: Option<Instant>,
    /// Interval between the two most recent consecutive RR advances (learned even when
    /// longer than the previous window so a slow reporter's window widens to 2×).
    last_rr_interval: Option<Duration>,
    /// True once at least two receiver reports (the first report advancing on an earlier one
    /// for the sent video SSRC) have been seen on this transport (class (a): reporting
    /// transport). A transport with zero or one report stays class (b). One-way switch per
    /// transport (#1781 R6 Item 9).
    ever_reported: bool,
    /// Evidence rule last logged for this transport via `token = "idle-evidence-rule"`.
    logged_rule: Option<EvidenceRule>,
    /// True once a deadline is armed (or an ICE failure occurred) on this transport:
    /// requires a new RR advance after the detection before a reporting transport can count
    /// as routed again, so stale pre-failure RR within the window cannot clear the deadline.
    need_fresh_rr: bool,
    /// When `Some(detected_at)`, the first readable stats snapshot carrying a video receiver
    /// report whose read began strictly after `detected_at` becomes a fresh post-detection RR
    /// baseline without counting as an advance; only an advance past that baseline routes
    /// class (a) again (#1781 R6 S1 / A2, R7 A6).
    rebaseline_after: Option<Instant>,
}

impl VideoRrState {
    fn apply_rebaseline(&mut self, sample: Option<&VideoRrSample>, now: Instant) {
        let Some(sample) = sample.filter(|s| s.has_initial_evidence()) else {
            return;
        };
        let promoted = self
            .last_rr
            .as_ref()
            .is_some_and(|prev| sample.advanced_from(prev));
        if promoted {
            self.ever_reported = true;
        } else if self.last_rr.is_none()
            || self
                .last_rr
                .as_ref()
                .is_some_and(|prev| prev.video_ssrc != sample.video_ssrc)
        {
            self.last_evidence_at = Some(now);
        }
        self.last_rr = Some(sample.clone());
        self.rebaseline_after = None;
    }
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
    /// A held idle deadline: started at detection when the owner's video ICE failed, video
    /// RR evidence stopped while ICE stayed connected, or a WebTransport client departed;
    /// survives handoffs until a connection the host counts as routed, a WebTransport client
    /// is accepted, or an adoption resets the session.
    pub(crate) deadline: Option<Instant>,
    /// Cause that first armed the currently held deadline, if any.
    deadline_cause: Option<DeadlineStartCause>,
    /// Once-per-episode log suppression for `started`, `kept`, `cleared`, and `evidence-lost`.
    episode: DeadlineEpisode,
    /// The idle clock: the owner ever connected, and since when it has been gone.
    pub(crate) ever_connected: bool,
    pub(crate) lost_since: Option<Instant>,
    video_ice: IceFailureState,
    audio_ice: IceFailureState,
    offers: [Offers; 2],
    video_rr: VideoRrState,
    /// True when the session's idle window is 0 (D8): no idle deadline is armed and neither
    /// `idle-deadline-started` nor `transport-video-evidence-lost` is logged.
    idle_disabled: bool,
    closed: bool,
}

impl Owned {
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Configure whether idle deadlines are enabled (`!idle_timeout.is_zero()`, D8).
    pub(crate) fn set_idle_enabled(&mut self, enabled: bool) {
        self.idle_disabled = !enabled;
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
        self.offers[PcId::Video as usize].retire_below(transport);
        self.video_ice.clear_failed();
        if changed {
            self.video_ice.retire();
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
            self.offers[PcId::Video as usize].retire_below(transport + 1);
            self.video_ice.retire();
            self.video_rr = VideoRrState::default();
        }
    }

    /// Record the current audio transport id (or `None` when audio is absent or retiring).
    pub(crate) fn set_audio_transport(&mut self, transport: Option<u64>) {
        if self.current_audio != transport {
            self.audio_ice.retire();
            let offers = &mut self.offers[PcId::Audio as usize];
            offers.retire_below(self.current_audio.map_or(0, |old| old + 1));
            offers.retire_below(transport.unwrap_or(0));
        }
        self.current_audio = transport;
        self.audio_ice.clear_failed();
    }

    /// Arm a held idle deadline at `at` — the detection instant (the ICE failure, the
    /// evidence loss, or the WebTransport departure) with no backdating on any branch
    /// (whichever indication comes first sets the deadline; a later indication never moves
    /// it). A `Disconnected` runs the pre-0.6.8 idle clock, not this deadline. No-op when
    /// the idle window is 0 (D8).
    ///
    /// Logs `idle-deadline-started` at most once per episode, carrying both `detected_at`
    /// and `last_evidence_at` as RFC 3339 UTC wall-clock timestamps.
    pub(crate) fn arm_deadline(
        &mut self,
        at: Instant,
        now: Instant,
        cause: DeadlineStartCause,
        pair: Option<&SelectedPair>,
    ) {
        if self.idle_disabled {
            return;
        }
        let was_armed = self.deadline.is_some();
        let armed_at = *self.deadline.get_or_insert(at);
        self.lost_since = Some(armed_at);
        self.video_rr.need_fresh_rr = true;
        self.episode.steady_since = None;
        if !was_armed {
            self.deadline_cause = Some(cause);
            if !self.episode.started_logged {
                self.episode.started_logged = true;
                let wall_now = SystemTime::now();
                let detected_at = format_wall_rfc3339(wall_now, now, armed_at);
                let last_evidence_at = self.video_rr.last_evidence_at.map_or_else(
                    || "none".to_string(),
                    |ev| format_wall_rfc3339(wall_now, now, ev),
                );
                let (local, remote) = pair_endpoints(pair);
                tracing::info!(
                    token = "idle-deadline-started",
                    cause = cause.as_str(),
                    at = ?armed_at,
                    detected_at = %detected_at,
                    last_evidence_at = %last_evidence_at,
                    local = local,
                    remote = remote,
                    "idle deadline started (cause={}, detected_at={detected_at}, last_evidence_at={last_evidence_at}, local={local}, remote={remote})",
                    cause.as_str()
                );
            }
        }
    }

    /// The held idle deadline ends; the idle clock starts clean. Logs
    /// `idle-deadline-cleared` at most once per episode.
    pub(crate) fn end_deadline(
        &mut self,
        cause: DeadlineClearCause,
        now: Instant,
        pair: Option<&SelectedPair>,
    ) {
        if self.deadline.take().is_some() {
            self.lost_since = None;
            self.deadline_cause = None;
            if !self.episode.cleared_logged {
                self.episode.cleared_logged = true;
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
            match cause {
                DeadlineClearCause::VideoReceived => {
                    self.episode.steady_since = Some(now);
                }
                DeadlineClearCause::WtAccepted | DeadlineClearCause::Adopted => {
                    self.episode.reset();
                }
            }
        }
    }

    /// Log `idle-deadline-kept` once per episode when a handoff or rebuild preserves the
    /// running deadline.
    fn log_deadline_kept_once(&mut self, reason: &'static str) {
        if self.deadline.is_some() && !self.episode.kept_logged {
            self.episode.kept_logged = true;
            tracing::info!(
                token = "idle-deadline-kept",
                reason = reason,
                "idle deadline kept across {reason}"
            );
        }
    }

    /// Log `idle-evidence-rule` once per transport (one-way: `legacy` → `rr` when a second
    /// receiver report — the first advancing on an earlier one — promotes a transport to
    /// class (a)).
    fn log_evidence_rule(&mut self, transport: u64, rule: EvidenceRule) {
        if self.video_rr.logged_rule == Some(rule)
            || self.video_rr.logged_rule == Some(EvidenceRule::Rr)
        {
            return;
        }
        self.video_rr.logged_rule = Some(rule);
        tracing::info!(
            token = "idle-evidence-rule",
            transport = transport,
            rule = rule.as_str(),
            "video transport {transport} idle evidence rule: {}",
            rule.as_str()
        );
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
        self.end_deadline(DeadlineClearCause::WtAccepted, Instant::now(), None);
        self.episode.reset();
        self.ever_connected = true;
        self.lost_since = None;
        for ice in [&mut self.video_ice, &mut self.audio_ice] {
            // H9: `bind := none` on every WebRTC transport of the session.
            ice.unbind();
            ice.clear_failed();
        }
        // Keep `video_rr.last_rr` and `ever_reported` so a stale pre-takeover RR on the
        // same video transport cannot look like a fresh initial RR or downgrade a reporting
        // transport if the session later falls back in place.
        self.video_rr.last_evidence_at = None;
        self.video_rr.last_rr_interval = None;
        self.video_rr.need_fresh_rr = false;
        self.video_rr.rebaseline_after = None;
    }

    /// WebTransport client `client` is gone: if it owns the session, the loss runs from now
    /// and survives a fallback handoff until a connection the host counts as routed.
    pub(crate) fn wt_left(&mut self, client: u64, now: Instant) {
        if self.owner
            == (Owner::Wt {
                client,
                left: false,
            })
        {
            self.owner = Owner::Wt { client, left: true };
            self.arm_deadline(now, now, DeadlineStartCause::WtLeft, None);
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
        self.end_deadline(DeadlineClearCause::Adopted, Instant::now(), None);
        self.episode.reset();
        self.ever_connected = false;
        self.lost_since = None;
        self.video_ice.adopted();
        self.audio_ice.adopted();
        // Keep `video_rr.last_rr` on the underlying transport when adoption keeps it without
        // a restream, so the previous viewer's stale RR cannot look like a fresh initial RR,
        // while resetting the transport class for the new viewer.
        self.video_rr.ever_reported = false;
        self.video_rr.logged_rule = None;
        self.video_rr.last_evidence_at = None;
        self.video_rr.last_rr_interval = None;
        self.video_rr.need_fresh_rr = false;
        self.video_rr.rebaseline_after = None;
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
        slot.fail();
        slot.pending_log = Some(now);
        true
    }

    /// O1: `pc`'s `transport` made an offer (the thread `webrtcbin` answers `create-offer`
    /// on). Its `offer_seq`, the answerable one from now; `None` for a retired transport,
    /// whose offer must not leave (O2). A transport may offer before the runner records it
    /// as current, so only a later transport's existence retires it here.
    pub(crate) fn offer_created(&mut self, pc: PcId, transport: u64) -> Option<u64> {
        let offers = &mut self.offers[pc as usize];
        if transport < offers.floor {
            return None;
        }
        offers.floor = transport;
        offers.seq += 1;
        offers.ans = Some(offers.seq);
        offers.ans
    }

    /// `offer_seq` of `pc`'s answerable offer (O3).
    pub(crate) fn answerable(&self, pc: PcId) -> Option<u64> {
        self.offers[pc as usize].ans
    }

    /// H6: `pc`'s `transport` reported its DTLS handshake complete (the connection-state
    /// notify handler). Never a report, and nothing for a retired transport (H8).
    pub(crate) fn record_dtls(&mut self, pc: PcId, transport: u64) {
        let (current, slot) = match pc {
            PcId::Video => (self.current_video, &mut self.video_ice),
            PcId::Audio => (self.current_audio, &mut self.audio_ice),
        };
        if current == Some(transport) {
            slot.dtls = true;
        }
    }

    /// H1–H3: webrtcbin applied an answer on `pc`'s `transport`, given in adoption `epoch`
    /// and carried by `connection`; `declared` is its envelope's `attachment_id` when its
    /// `accepts` lists `transport_failed`. Nothing changes unless the transport is still
    /// current, the adoption the same and the connection up (§0 "Applied answer").
    pub(crate) fn answer_applied(
        &mut self,
        pc: PcId,
        transport: u64,
        epoch: u64,
        connection: &Connection,
        declared: Option<String>,
    ) {
        let (current, slot) = match pc {
            PcId::Video => (self.current_video, &mut self.video_ice),
            PcId::Audio => (self.current_audio, &mut self.audio_ice),
        };
        if epoch != self.epoch || current != Some(transport) || connection.strong_count() == 0 {
            return;
        }
        let bind = declared.map(|attachment_id| Binding::new(attachment_id, connection.clone()));
        // An unchanged binding keeps a report already queued for it (H1).
        let unchanged = matches!((&slot.bind, &bind), (Some(old), Some(new)) if old.same(new));
        if !unchanged {
            slot.unbind();
            slot.bind = bind;
        }
    }

    /// H5: the binding `pc`'s `transport_failed` is due to now, recorded in `told` as it is
    /// returned. Checked every runner tick, which covers "after H1 and H4": nothing else
    /// makes the condition true.
    pub(crate) fn due_report(&mut self, pc: PcId) -> Option<Binding> {
        let transport = match pc {
            PcId::Video => self.current_video,
            PcId::Audio => self.current_audio,
        }?;
        if self.closed || !self.pc_owned(pc, transport) {
            return None;
        }
        let slot = match pc {
            PcId::Video => &mut self.video_ice,
            PcId::Audio => &mut self.audio_ice,
        };
        // `dtls_before_failed`, never `failed` and `dtls`: a DTLS completion seen after the
        // failure sends nothing for it (H6).
        let bind = slot
            .bind
            .as_ref()
            .filter(|b| slot.failed && slot.dtls_before_failed && b.up())
            .filter(|b| !slot.told.contains(&b.attachment_id))?
            .clone();
        slot.told.push(bind.attachment_id.clone());
        Some(bind)
    }

    /// The attachment `pc`'s current transport is bound to.
    #[cfg(test)]
    pub(crate) fn bound(&self, pc: PcId) -> Option<String> {
        let slot = match pc {
            PcId::Video => &self.video_ice,
            PcId::Audio => &self.audio_ice,
        };
        slot.bind.as_ref().map(|b| b.attachment_id.clone())
    }

    /// [`Self::due_report`] for both PCs.
    pub(crate) fn due_reports(&mut self) -> Vec<(PcId, Binding)> {
        [PcId::Video, PcId::Audio]
            .into_iter()
            .filter_map(|pc| Some((pc, self.due_report(pc)?)))
            .collect()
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

        // Refinement (a) at the edge (#1781 R6 S1 / A2, R7 A6): a report read in the same poll
        // as a failure edge, or in a read that began at or before the detection instant, must
        // not satisfy `need_fresh_rr`. After a detection, the first readable stats snapshot
        // carrying a video receiver report whose read began strictly after detection becomes a
        // new baseline without counting as an advance; only a subsequent advance past that
        // baseline routes class (a) again.
        let polled_ice_failed = pending_at.is_none()
            && reading.ice == WebRTCICEConnectionState::Failed
            && !self.video_ice.failed;
        let failure_edge_at = pending_at.or_else(|| polled_ice_failed.then_some(now));
        if let Some(edge_at) = failure_edge_at {
            self.video_rr.need_fresh_rr = true;
            self.video_rr.rebaseline_after = Some(match self.video_rr.rebaseline_after {
                Some(prev) => prev.max(edge_at),
                None => edge_at,
            });
        }

        // Unreadable stats (`None`) never count as routed and cannot establish a post-detection
        // baseline.
        let read_at = stats.map(|s| s.read_started_at.unwrap_or(now));
        let (rr_advanced, rr_present) = if failure_edge_at.is_some() {
            if let (Some(stats), Some(started_at), Some(after)) =
                (stats, read_at, self.video_rr.rebaseline_after)
            {
                if started_at > after {
                    self.video_rr.apply_rebaseline(stats.rr.as_ref(), now);
                }
            }
            (false, stats.and_then(|s| s.rr.as_ref()).is_some())
        } else if let Some(after) = self.video_rr.rebaseline_after {
            if let (Some(stats), Some(started_at)) = (stats, read_at) {
                if started_at > after {
                    self.video_rr.apply_rebaseline(stats.rr.as_ref(), now);
                }
            }
            (false, stats.and_then(|s| s.rr.as_ref()).is_some())
        } else {
            match stats.and_then(|s| s.rr.as_ref()) {
                None => (false, false),
                Some(sample) => {
                    let advanced = match self.video_rr.last_rr.as_ref() {
                        None => {
                            // First receiver report on this transport: record it as the
                            // baseline and timestamp, but stay class (b) until a second
                            // report advances on it (#1781 R6 Item 9).
                            if sample.has_initial_evidence() {
                                self.video_rr.last_rr = Some(sample.clone());
                                self.video_rr.last_evidence_at = Some(now);
                            }
                            false
                        }
                        Some(prev) if prev.video_ssrc != sample.video_ssrc => {
                            // Different outbound video SSRC on the same transport: reset
                            // baseline without counting the switch itself as an advance.
                            // Keyed on `video_ssrc` only (Seat A F5).
                            self.video_rr.last_rr = Some(sample.clone());
                            if !self.video_rr.ever_reported && sample.has_initial_evidence() {
                                self.video_rr.last_evidence_at = Some(now);
                            }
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
            }
        };

        if rr_advanced {
            // One-way switch (Item 10 / R6 Item 9): the second receiver report (first report
            // advancing on an earlier one for the sent video SSRC) moves this transport to
            // class (a) (reporting) for good.
            self.video_rr.ever_reported = true;
            if let Some(prev_at) = self.video_rr.last_evidence_at {
                let gap = now.saturating_duration_since(prev_at);
                // Learn the peer's RR cadence even when `gap` exceeded the previous window
                // (S1: slow reporter), excluding ICE-failure outage gaps so a network drop
                // does not inflate the evidence window.
                if self.deadline_cause != Some(DeadlineStartCause::IceFailed)
                    && !self.video_ice.failed
                {
                    self.video_rr.last_rr_interval = Some(gap);
                }
            }
            self.video_rr.last_evidence_at = Some(now);
            self.video_rr.need_fresh_rr = false;
        }

        let window = rr_evidence_window(self.video_rr.last_rr_interval, configured_rtcp);
        let rr_within_window = self
            .video_rr
            .last_evidence_at
            .is_some_and(|at| now.saturating_duration_since(at) <= window);

        let routed = if self.video_rr.ever_reported {
            // Class (a) — reporting transport: full RTCP RR evidence rule. `failed` and
            // the deadline clear ONLY on receipt evidence.
            //
            // Known limit (3): a class (a) peer that stops reporting while still receiving
            // video is ended one detection window plus one idle window after its last report.
            self.log_evidence_rule(transport, EvidenceRule::Rr);
            let rr_fresh = rr_present && rr_within_window && !self.video_rr.need_fresh_rr;
            video_routed(
                reading.ice,
                reading.connected,
                reading.video_kept,
                reading.sending,
                rr_fresh,
            )
        } else {
            // Class (b) — non-reporting transport (zero, one, or only non-advancing receiver
            // reports seen so far): pre-r4 ICE/DTLS/video_kept/sending test, requiring readable
            // stats (`stats.is_some()`), ONLY while this transport's ICE has never failed
            // (`!self.video_ice.failed && pending_at.is_none()`). Once its ICE has failed,
            // it never leaves `failed` under class (b) — only a successor transport, a
            // WebTransport takeover (H9), adoption (H10), or a second receiver report
            // advancing on an earlier one (promoting it to class (a)) clears the deadline.
            //
            // Unreadable stats (`stats.is_none()`) mean not routed in either class, and this
            // alone starts and clears no deadline (111 r19 D3, normative). On a class (a)
            // transport a detection window that passes that way is an evidence loss (D1).
            //
            // The host cannot tell a rebuild's new transport from another viewer's takeover,
            // so a never-reporting successor transport that becomes the selected owner's
            // current transport clears the deadline under the pre-r4 test (known limit: a
            // rebuilt transport that reads connected, carries no video and never reports
            // keeps the pre-0.6.8 behaviour).
            //
            // Known limit (Item 13): a peer that never sends reports and whose ICE truly
            // recovers in place is ended one idle window later (acceptable: amendment 110
            // measured that a failed transport does not carry video again in place, so this
            // fails safe and clients rebuild onto a successor transport anyway).
            let legacy_routed = stats.is_some()
                && !self.video_ice.failed
                && pending_at.is_none()
                && ice_is_connected(reading.ice)
                && reading.connected
                && reading.video_kept
                && reading.sending;
            if legacy_routed
                || pending_at.is_some()
                || reading.ice == WebRTCICEConnectionState::Failed
            {
                self.log_evidence_rule(transport, EvidenceRule::Legacy);
            }
            legacy_routed
        };

        if routed {
            if self.video_rr.ever_reported {
                // Only class (a) receipt evidence clears `failed` on a transport — even when
                // no deadline is running (refinement (b); reachable under idle window 0 / D8,
                // while with a positive idle window Item 2 ensures every failure edge arms a
                // deadline before `routed` can be true).
                self.video_ice.clear_failed();
            }
            if self.deadline.is_some() {
                self.end_deadline(DeadlineClearCause::VideoReceived, now, selected_pair);
            } else if let Some(since) = self.episode.steady_since {
                let steady_confirmed = if self.video_rr.ever_reported {
                    self.video_rr.last_evidence_at.is_some_and(|at| at > since)
                } else {
                    true
                };
                if now.saturating_duration_since(since) >= window && steady_confirmed {
                    self.episode.reset();
                }
            }
            return outcome;
        }

        if let Some(edge_at) = pending_at {
            self.arm_deadline(edge_at, now, DeadlineStartCause::IceFailed, selected_pair);
        } else if reading.ice == WebRTCICEConnectionState::Failed && !self.video_ice.failed {
            self.video_ice.fail();
            outcome.log_ice_failed = true;
            self.arm_deadline(now, now, DeadlineStartCause::IceFailed, selected_pair);
        } else if !self.idle_disabled
            && self.deadline.is_none()
            && self.video_rr.ever_reported
            && ice_is_connected(reading.ice)
            && reading.sending
            && reading.video_kept
            && !rr_within_window
        {
            // M2 (class (a) reporting transport only, only while the host is sending video —
            // Seat A F3 — and only when the idle window is non-zero — D8): ICE still reads
            // Connected/Completed and peer RR evidence stopped for longer than the evidence
            // window. Arm at detection time (Item 11, no backdating) and log once per
            // episode (S1).
            if !self.episode.evidence_lost_logged {
                self.episode.evidence_lost_logged = true;
                outcome.log_media_evidence_lost = true;
            }
            self.video_rr.rebaseline_after = Some(now);
            self.arm_deadline(
                now,
                now,
                DeadlineStartCause::MediaEvidenceLost,
                selected_pair,
            );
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
            self.audio_ice.clear_failed();
            return should_log;
        }
        if pending_at.is_none() && ice == WebRTCICEConnectionState::Failed && !self.audio_ice.failed
        {
            self.audio_ice.fail();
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

    /// A client connected to the session: the idle clock's `ever_connected`, or the owner's
    /// video ICE is connected now, which a held deadline keeps out of [`Self::link`].
    pub(crate) fn has_connected(&self, video: u64, ice_connected: bool) -> bool {
        self.ever_connected || (ice_connected && self.owner == Owner::WebRtc(video))
    }

    /// Fold one tick's [`Self::link`]: a held deadline runs from its detection instant (ICE
    /// failure, evidence loss, or WT departure) and is never cleared by a `None` (`Checking`)
    /// tick.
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

    /// A WebRTC peer owns the session on video transport 1 and audio transport 2, both
    /// with DTLS up; `control_plane` is the connection its answers arrive on.
    fn streaming_peer() -> (Owned, Arc<()>, Connection) {
        let mut own = Owned::default();
        own.set_video_transport(1);
        own.set_audio_transport(Some(2));
        assert!(own.webrtc_applied(1, 0));
        own.record_dtls(PcId::Video, 1);
        own.record_dtls(PcId::Audio, 2);
        let control_plane = Arc::new(());
        let connection = Arc::downgrade(&control_plane);
        (own, control_plane, connection)
    }

    fn declare(own: &mut Owned, pc: PcId, transport: u64, on: &Connection, attachment: &str) {
        let epoch = own.epoch();
        own.answer_applied(pc, transport, epoch, on, Some(attachment.to_string()));
    }

    fn fail(own: &mut Owned, pc: PcId, transport: u64) -> bool {
        own.record_ice_failed(pc, transport, Instant::now())
    }

    /// Amendment 111 H1, H4, H5: a transport bound by a declaring, stamped answer reports
    /// its ICE failure to that attachment, and to no attachment twice.
    #[test]
    fn h5_an_ice_failure_after_dtls_is_reported_once_per_attachment() {
        let (mut own, _up, on) = streaming_peer();
        declare(&mut own, PcId::Video, 1, &on, "A");
        assert!(own.due_report(PcId::Video).is_none(), "nothing failed");
        assert!(fail(&mut own, PcId::Video, 1));
        let to = own.due_report(PcId::Video).expect("H5");
        assert_eq!(to.attachment_id, "A");
        assert!(to.writable(&on));
        assert!(own.due_report(PcId::Video).is_none(), "A is in told");
        // H1 again with the same (A, C): the queued report stays the binding's.
        declare(&mut own, PcId::Video, 1, &on, "A");
        assert!(to.writable(&on));
        // H12 clears the failure; the next one is H4 again, and A was told.
        own.video_ice.clear_failed();
        assert!(fail(&mut own, PcId::Video, 1));
        assert!(own.due_report(PcId::Video).is_none(), "once per attachment");
        // H1's re-check: another attachment binds the failed transport and is told.
        declare(&mut own, PcId::Video, 1, &on, "B");
        assert!(
            !to.writable(&on),
            "H1 replaced the binding A's report was tied to"
        );
        assert_eq!(own.due_report(PcId::Video).unwrap().attachment_id, "B");
        assert_eq!(own.due_reports().len(), 0);
    }

    /// Amendment 111 H2: an applied answer that does not declare, or whose envelope is
    /// not stamped, leaves the transport unbound and discards a report not yet written.
    #[test]
    fn h2_an_applied_answer_that_does_not_declare_unbinds() {
        let (mut own, _up, on) = streaming_peer();
        declare(&mut own, PcId::Video, 1, &on, "A");
        assert!(fail(&mut own, PcId::Video, 1));
        let to = own.due_report(PcId::Video).unwrap();
        let epoch = own.epoch();
        own.answer_applied(PcId::Video, 1, epoch, &on, None);
        assert!(
            !to.writable(&on),
            "the unwritten report goes with the binding"
        );
        own.video_ice.told.clear();
        assert!(own.due_report(PcId::Video).is_none(), "bind is none");
    }

    /// Amendment 111 H3 and §0 "Applied answer": an answer whose apply completes after an
    /// adoption, on a transport no longer current, or after its connection ended, binds
    /// nothing.
    #[test]
    fn h3_an_answer_that_is_not_applied_records_nothing() {
        let (mut own, up, on) = streaming_peer();
        let epoch = own.epoch();
        own.answer_applied(PcId::Video, 9, epoch, &on, Some("A".into()));
        own.answer_applied(PcId::Video, 1, epoch + 1, &on, Some("A".into()));
        drop(up);
        own.answer_applied(PcId::Video, 1, epoch, &on, Some("A".into()));
        assert!(own.video_ice.bind.is_none());
        assert!(own.video_ice.told.is_empty());
    }

    /// Amendment 111 H4, H6, H12 (C.5): the report needs DTLS complete before the ICE
    /// failure. A completion seen after it sends nothing, whatever binds later, until the
    /// failure clears and ICE fails again.
    #[test]
    fn h6_dtls_completing_after_the_failure_reports_nothing() {
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));
        let up = Arc::new(());
        let on = Arc::downgrade(&up);
        declare(&mut own, PcId::Video, 1, &on, "A");
        assert!(fail(&mut own, PcId::Video, 1));
        own.record_dtls(PcId::Video, 1);
        assert!(own.due_report(PcId::Video).is_none(), "H6: never a report");
        declare(&mut own, PcId::Video, 1, &on, "B");
        assert!(
            own.due_report(PcId::Video).is_none(),
            "H1 re-checks dtls_before_failed, not failed and dtls"
        );
        assert!(
            !fail(&mut own, PcId::Video, 1),
            "H12: no second H4 while failed"
        );
        assert!(own.due_report(PcId::Video).is_none());
        own.video_ice.clear_failed();
        assert!(fail(&mut own, PcId::Video, 1), "H4 afresh");
        assert_eq!(own.due_report(PcId::Video).unwrap().attachment_id, "B");
    }

    /// Amendment 111 H5's first condition: only a current transport of the selected
    /// owner reports, the audio one included, and only while the session is open.
    #[test]
    fn h5_only_the_selected_owners_transports_report() {
        let (mut own, _up, on) = streaming_peer();
        declare(&mut own, PcId::Audio, 2, &on, "A");
        assert!(fail(&mut own, PcId::Audio, 2));
        let reports = own.due_reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].0, PcId::Audio);

        // Nobody selected: the answer applied and bound, and nothing is reported.
        let mut own = Owned::default();
        own.set_video_transport(1);
        own.record_dtls(PcId::Video, 1);
        declare(&mut own, PcId::Video, 1, &on, "A");
        own.video_ice.fail();
        assert!(own.due_report(PcId::Video).is_none());
        assert!(own.video_ice.told.is_empty());
    }

    /// Amendment 111 H8: retiring a transport ends its binding and its unwritten report,
    /// and the successor starts with nothing: no binding, no `told`, no DTLS.
    #[test]
    fn h8_a_retired_transport_takes_its_binding_and_the_successor_starts_fresh() {
        let (mut own, _up, on) = streaming_peer();
        declare(&mut own, PcId::Video, 1, &on, "A");
        assert!(fail(&mut own, PcId::Video, 1));
        let to = own.due_report(PcId::Video).unwrap();
        own.retire_video_transport(1);
        assert!(!to.writable(&on), "H8 discards the unwritten report");
        own.set_video_transport(2);
        assert!(own.webrtc_applied(2, 0));
        assert!(fail(&mut own, PcId::Video, 2));
        assert!(
            own.due_report(PcId::Video).is_none(),
            "no binding carried over"
        );
        declare(&mut own, PcId::Video, 2, &on, "A");
        assert!(own.due_report(PcId::Video).is_none(), "nor DTLS");
        own.video_ice.clear_failed();
        own.record_dtls(PcId::Video, 2);
        assert!(fail(&mut own, PcId::Video, 2));
        assert_eq!(
            own.due_report(PcId::Video).unwrap().attachment_id,
            "A",
            "told is per transport"
        );
        // The audio transport's successor, the same.
        declare(&mut own, PcId::Audio, 2, &on, "A");
        own.set_audio_transport(Some(3));
        assert!(own.audio_ice.bind.is_none());
        assert!(!own.audio_ice.dtls);
    }

    /// #1803, amendment 111 H8: a failure edge nobody read before its transport was retired
    /// goes with it.
    #[test]
    fn h8_an_unread_failure_edge_goes_with_its_retired_transport() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));
        assert!(own.record_ice_failed(PcId::Video, 1, t0));

        own.retire_video_transport(1);
        own.set_video_transport(2);
        own.new_transport();
        assert!(own.webrtc_applied(2, 0));
        let out = own.observe_video_poll(
            2,
            &video_reading(WebRTCICEConnectionState::Connected, true, None),
            t0 + Duration::from_secs(1),
        );

        assert!(
            !out.log_ice_failed,
            "the successor logged its predecessor's failure"
        );
        assert_eq!(
            own.deadline, None,
            "the successor's deadline started from a failure that was not its own"
        );
    }

    /// Amendment 111 H9: a WebTransport client taking the media unbinds every WebRTC
    /// transport and discards their unwritten reports.
    #[test]
    fn h9_a_webtransport_takeover_unbinds_the_webrtc_transports() {
        let (mut own, _up, on) = streaming_peer();
        declare(&mut own, PcId::Video, 1, &on, "A");
        declare(&mut own, PcId::Audio, 2, &on, "A");
        assert!(fail(&mut own, PcId::Video, 1));
        let to = own.due_report(PcId::Video).unwrap();
        own.wt_accepted(7);
        assert!(!to.writable(&on));
        assert!(own.video_ice.bind.is_none() && own.audio_ice.bind.is_none());
        assert!(own.due_reports().is_empty());
    }

    /// Amendment 111 H10: an adoption unbinds the runtime's transports and discards
    /// their unwritten reports; the adopter's own answer binds them again.
    #[test]
    fn h10_an_adoption_unbinds_the_transports_it_keeps() {
        let (mut own, _up, on) = streaming_peer();
        declare(&mut own, PcId::Video, 1, &on, "A");
        declare(&mut own, PcId::Audio, 2, &on, "A");
        assert!(fail(&mut own, PcId::Video, 1));
        let to = own.due_report(PcId::Video).unwrap();
        own.adopted();
        assert!(!to.writable(&on));
        assert!(own.video_ice.bind.is_none() && own.audio_ice.bind.is_none());
        assert!(
            !own.video_ice.failed,
            "the previous viewer's failure went with it"
        );
        assert!(
            own.video_ice.told.is_empty(),
            "told named the ended session's attachments"
        );
        assert!(own.webrtc_applied(1, own.epoch()));
        declare(&mut own, PcId::Video, 1, &on, "B");
        assert!(fail(&mut own, PcId::Video, 1));
        assert_eq!(own.due_report(PcId::Video).unwrap().attachment_id, "B");
    }

    /// Amendment 111 H12 on an audio transport, which has no class: once it reads
    /// routed again its failure is cleared, so the next ICE failure is H4 again; `told`
    /// is kept.
    #[test]
    fn h12_an_audio_transport_that_connects_again_can_fail_again() {
        use WebRTCICEConnectionState::{Connected, Failed};
        let (mut own, _up, on) = streaming_peer();
        declare(&mut own, PcId::Audio, 2, &on, "A");
        assert!(own.observe_audio_poll(2, Failed, false));
        assert_eq!(own.due_report(PcId::Audio).unwrap().attachment_id, "A");

        own.observe_audio_poll(2, Connected, true);
        assert!(!own.audio_ice.failed && !own.audio_ice.dtls_before_failed);
        assert!(own.observe_audio_poll(2, Failed, false), "H4 again");
        assert!(own.due_report(PcId::Audio).is_none(), "A was told");
        declare(&mut own, PcId::Audio, 2, &on, "B");
        assert_eq!(own.due_report(PcId::Audio).unwrap().attachment_id, "B");
    }

    /// Amendment 111 O1, O2: every offer on a PC takes the next number as it is made,
    /// for the runtime's life; a retirement leaves nothing answerable until the successor's
    /// first offer, and a retired transport's offer gets no number.
    #[test]
    fn o1_offer_seq_counts_every_offer_and_is_never_reset() {
        let mut own = Owned::default();
        own.set_video_transport(4);
        own.set_audio_transport(Some(5));
        assert_eq!(own.offer_created(PcId::Video, 4), Some(1));
        assert_eq!(own.offer_created(PcId::Video, 4), Some(2));
        assert_eq!(own.answerable(PcId::Video), Some(2), "O1: at creation");
        assert_eq!(own.offer_created(PcId::Audio, 5), Some(1), "per PC");

        own.retire_video_transport(4);
        assert_eq!(own.answerable(PcId::Video), None, "O2");
        assert_eq!(own.offer_created(PcId::Video, 4), None, "O2: it is retired");
        assert_eq!(own.answerable(PcId::Video), None);

        // The successor offers before the runner records it, as a rebuild's does.
        assert_eq!(
            own.offer_created(PcId::Video, 7),
            Some(3),
            "O1: never reset"
        );
        own.set_video_transport(7);
        assert_eq!(own.answerable(PcId::Video), Some(3));

        // A transport replaced before its first offer left: that offer gets no number.
        own.set_video_transport(9);
        assert_eq!(
            own.answerable(PcId::Video),
            None,
            "O2: the successor starts"
        );
        assert_eq!(own.offer_created(PcId::Video, 7), None);
        assert_eq!(own.offer_created(PcId::Video, 9), Some(4));

        own.set_audio_transport(None);
        assert_eq!(own.answerable(PcId::Audio), None, "O2");
        assert_eq!(own.offer_created(PcId::Audio, 5), None);
        own.set_audio_transport(Some(11));
        assert_eq!(own.offer_created(PcId::Audio, 11), Some(2));
    }

    /// Amendment 111 H11: when the control-plane connection ends, a binding that names
    /// it counts as none, and a report not yet written to it is never written, on the
    /// next connection either.
    #[test]
    fn h11_a_connection_that_ended_takes_its_bindings_and_unwritten_reports() {
        let (mut own, up, on) = streaming_peer();
        declare(&mut own, PcId::Video, 1, &on, "A");
        declare(&mut own, PcId::Audio, 2, &on, "A");
        assert!(fail(&mut own, PcId::Audio, 2));
        let queued = own.due_report(PcId::Audio).unwrap();
        drop(up);
        let next = Arc::new(());
        assert!(!queued.writable(&on));
        assert!(!queued.writable(&Arc::downgrade(&next)));
        assert!(fail(&mut own, PcId::Video, 1));
        assert!(own.due_report(PcId::Video).is_none(), "C is down");
        assert!(
            own.video_ice.told.is_empty(),
            "nothing was sent, so nobody was told"
        );
        // The client attaches again over the next connection and answers: H1, then H5.
        declare(&mut own, PcId::Video, 1, &Arc::downgrade(&next), "A2");
        let to = own.due_report(PcId::Video).unwrap();
        assert!(to.writable(&Arc::downgrade(&next)));
    }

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
    fn a_transport_that_connects_after_its_ice_failed_has_connected_without_a_report() {
        use WebRTCICEConnectionState as S;
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));
        own.observe_video_poll(1, &video_reading(S::Failed, false, None), t0);
        let t1 = t0 + Duration::from_secs(1);
        own.observe_video_poll(1, &video_reading(S::Connected, true, None), t1);
        let link = own.link(1, Some(true));
        own.fold(link, t1);
        assert_eq!(
            link,
            Some(false),
            "the held deadline reads the link as gone"
        );
        assert!(!own.ever_connected);
        assert!(own.has_connected(1, true));
        assert!(!own.has_connected(1, false));
        assert!(!own.has_connected(2, true), "another transport's ICE");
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
                read_started_at: None,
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

        // Video routes with RR evidence (second advancing report promotes to class (a),
        // clearing the failure); then fails and a same-poll advance lands on the failure-edge
        // poll: must still log once AND arm at `t_fail2` (Item 2 / S1 / A2: a same-poll report
        // cannot satisfy `need_fresh_rr`), clearing only after a post-edge baseline and a
        // subsequent advance past it.
        assert!(
            !own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Connected, true, Some(100)),
                t_poll + Duration::from_secs(1),
            )
            .log_ice_failed
        );
        assert_eq!(
            own.deadline,
            Some(t_fail),
            "first RR alone stays class (b) and does not clear a failed transport"
        );
        assert!(
            !own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Connected, true, Some(150)),
                t_poll + Duration::from_secs(2),
            )
            .log_ice_failed
        );
        assert_eq!(own.deadline, None);
        let t_fail2 = t_poll + Duration::from_secs(5);
        assert!(own.record_ice_failed(PcId::Video, 1, t_fail2));
        assert!(
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Connected, true, Some(200)),
                t_fail2,
            )
            .log_ice_failed
        );
        assert_eq!(own.deadline, Some(t_fail2));
        // First reading taken after `t_fail2` establishes the new baseline without clearing.
        assert!(
            !own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Connected, true, Some(250)),
                t_fail2 + Duration::from_secs(1),
            )
            .log_ice_failed
        );
        assert_eq!(own.deadline, Some(t_fail2));
        // An advance strictly past that post-failure baseline clears the deadline.
        assert!(
            !own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Connected, true, Some(300)),
                t_fail2 + Duration::from_secs(2),
            )
            .log_ice_failed
        );
        assert_eq!(own.deadline, None);
    }

    #[test]
    fn rr_evidence_window_respects_floor_and_scales_with_intervals() {
        // Default 5 s RTCP interval and short observed intervals hold the 30 s floor.
        assert_eq!(
            rr_evidence_window(None, DEFAULT_RTCP_INTERVAL),
            VIDEO_RR_EVIDENCE_FLOOR
        );
        assert_eq!(
            rr_evidence_window(Some(Duration::from_secs(5)), DEFAULT_RTCP_INTERVAL),
            VIDEO_RR_EVIDENCE_FLOOR
        );
        assert_eq!(
            rr_evidence_window(Some(Duration::from_secs(12)), DEFAULT_RTCP_INTERVAL),
            VIDEO_RR_EVIDENCE_FLOOR
        );
        // Short configured + short observed interval still holds the 30 s floor.
        assert_eq!(
            rr_evidence_window(Some(Duration::from_secs(1)), Duration::from_secs(1)),
            VIDEO_RR_EVIDENCE_FLOOR
        );
        // Larger observed RR interval scales 2× above the 30 s floor.
        assert_eq!(
            rr_evidence_window(Some(Duration::from_secs(20)), DEFAULT_RTCP_INTERVAL),
            Duration::from_secs(40)
        );
        // Larger configured RTCP interval scales 2× above the 30 s floor.
        assert_eq!(
            rr_evidence_window(Some(Duration::from_secs(2)), Duration::from_secs(20)),
            Duration::from_secs(40)
        );
    }

    #[test]
    fn retired_transport_and_different_video_ssrc_never_clear_the_deadline() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        // Routed on transport 1 with outbound video SSRC 0x1111_2222.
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

        // A report for a DIFFERENT outbound video SSRC resets the baseline without
        // counting as an advance on first sight.
        let other_video_ssrc = VideoReading {
            ice: WebRTCICEConnectionState::Completed,
            connected: true,
            video_kept: true,
            sending: true,
            stats: Some(VideoStatsReading {
                rr: Some(VideoRrSample {
                    video_ssrc: 0x5555_6666,
                    remote_ssrc: 0x3333_4444,
                    packets_received: Some(9999),
                    ext_highest_seq: None,
                    rr_timestamp: None,
                }),
                selected_pair: Some(sample_pair()),
                configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                read_started_at: None,
            }),
        };
        own.observe_video_poll(1, &other_video_ssrc, t_fail + Duration::from_secs(1));
        assert_eq!(
            own.deadline,
            Some(t_fail),
            "switching outbound video SSRC without advancing must not clear the deadline"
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

    /// #1781 R5 Seat A F5: RR baseline is keyed on `video_ssrc` only, so a `remote_ssrc`
    /// flip in GStreamer 1.28 does not cost an advance or block clearing the deadline.
    #[test]
    fn remote_ssrc_flip_on_same_video_ssrc_counts_as_advance() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Connected, true, Some(100)),
            t0,
        );
        let t_fail = t0 + Duration::from_secs(5);
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Failed, false, Some(100)),
            t_fail,
        );
        assert_eq!(own.deadline, Some(t_fail));

        // First reading after failure establishes the post-failure baseline (Item 2 / S1).
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Completed, true, Some(100)),
            t_fail + Duration::from_secs(1),
        );
        assert_eq!(own.deadline, Some(t_fail));

        // Same outbound video_ssrc, flipped remote_ssrc, advancing counter -> counts as
        // an advance and clears the deadline.
        let flipped_remote = VideoReading {
            ice: WebRTCICEConnectionState::Completed,
            connected: true,
            video_kept: true,
            sending: true,
            stats: Some(VideoStatsReading {
                rr: Some(VideoRrSample {
                    video_ssrc: 0x1111_2222,
                    remote_ssrc: 0x9999_8888,
                    packets_received: Some(200),
                    ext_highest_seq: None,
                    rr_timestamp: None,
                }),
                selected_pair: Some(sample_pair()),
                configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                read_started_at: None,
            }),
        };
        own.observe_video_poll(1, &flipped_remote, t_fail + Duration::from_secs(2));
        assert_eq!(
            own.deadline, None,
            "remote_ssrc flip with advancing counter on same video_ssrc must clear the deadline"
        );
    }

    /// #1781 R5 Seat A F3: M2 re-arms only when the host is sending video and video_kept is
    /// true. When `sending=false` or `video_kept=false` with frozen RR, no deadline arms.
    #[test]
    fn m2_does_not_arm_when_host_is_not_sending_or_video_not_kept() {
        for (sending, video_kept) in [(false, true), (true, false)] {
            let t0 = Instant::now();
            let mut own = Owned::default();
            own.set_video_transport(1);
            assert!(own.webrtc_applied(1, 0));

            // Establish class (a) reporting transport with two advancing RRs (Item 9).
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(50)),
                t0,
            );
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(100)),
                t0 + Duration::from_secs(1),
            );
            assert_eq!(own.deadline, None);

            // Frozen RR well past the 30 s floor while not sending (or video not kept).
            let paused = VideoReading {
                ice: WebRTCICEConnectionState::Completed,
                connected: true,
                video_kept,
                sending,
                stats: Some(VideoStatsReading {
                    rr: Some(VideoRrSample {
                        video_ssrc: 0x1111_2222,
                        remote_ssrc: 0x3333_4444,
                        packets_received: Some(100),
                        ext_highest_seq: None,
                        rr_timestamp: None,
                    }),
                    selected_pair: Some(sample_pair()),
                    configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                    read_started_at: None,
                }),
            };
            let out = own.observe_video_poll(1, &paused, t0 + Duration::from_secs(60));
            assert!(
                !out.log_media_evidence_lost,
                "sending={sending} video_kept={video_kept}: must not log evidence lost"
            );
            assert_eq!(
                own.deadline, None,
                "sending={sending} video_kept={video_kept}: M2 must not arm when not sending video"
            );
        }
    }

    /// #1781 R5 S3a: a second ICE failure while the deadline is already armed logs no
    /// second `idle-deadline-started` and does not move the deadline.
    #[test]
    fn second_ice_failure_while_armed_logs_no_second_started_and_keeps_deadline() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        let lines = crate::test_log::logged(|| {
            // First ICE failure on transport 1 arms deadline at t0.
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Failed, false, None),
                t0,
            );
            assert_eq!(own.deadline, Some(t0));

            // Rebuild onto transport 2 (resets video_ice.failed = false); transport 2 then
            // hits a second ICE failure edge while the deadline is still armed.
            own.retire_video_transport(1);
            own.set_video_transport(2);
            own.new_transport();
            assert!(own.webrtc_applied(2, 0));
            let t_fail2 = t0 + Duration::from_secs(15);
            assert!(own.record_ice_failed(PcId::Video, 2, t_fail2));
            let out = own.observe_video_poll(
                2,
                &video_reading(WebRTCICEConnectionState::Failed, false, None),
                t_fail2,
            );
            assert!(out.log_ice_failed);
            assert_eq!(
                own.deadline,
                Some(t0),
                "second ICE failure must not move the running deadline"
            );
        });

        let started: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("idle-deadline-started"))
            .collect();
        assert_eq!(
            started.len(),
            1,
            "second ICE failure while armed must not log a second idle-deadline-started: {started:?}"
        );
    }

    /// #1781 R5 Item 10 / R6 Item 9: `idle-evidence-rule` logs once per transport
    /// (`rule=legacy` on a transport with zero or one report, promoting one-way to `rule=rr`
    /// only when a second receiver report advances on an earlier one).
    #[test]
    fn evidence_rule_logs_once_per_transport_and_promotes_one_way() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        let lines = crate::test_log::logged(|| {
            // Transport 1: first RR stays class (b) (`rule=legacy`), second RR promotes to
            // class (a) (`rule=rr` once).
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(100)),
                t0,
            );
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(120)),
                t0 + Duration::from_secs(5),
            );
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(140)),
                t0 + Duration::from_secs(10),
            );

            // Switch to transport 2 (no RR yet) -> class (b), logs rule=legacy once.
            own.retire_video_transport(1);
            own.set_video_transport(2);
            own.new_transport();
            assert!(own.webrtc_applied(2, 0));
            own.observe_video_poll(
                2,
                &video_reading(WebRTCICEConnectionState::Completed, true, None),
                t0 + Duration::from_secs(11),
            );
            own.observe_video_poll(
                2,
                &video_reading(WebRTCICEConnectionState::Completed, true, None),
                t0 + Duration::from_secs(12),
            );
            // First RR on transport 2 keeps it in class (b) (does NOT promote yet).
            own.observe_video_poll(
                2,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(50)),
                t0 + Duration::from_secs(14),
            );
            // Second advancing RR on transport 2 promotes it one-way to class (a) (rule=rr once).
            own.observe_video_poll(
                2,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(60)),
                t0 + Duration::from_secs(16),
            );
            // Subsequent poll without RR never downgrades back to legacy.
            own.observe_video_poll(
                2,
                &video_reading(WebRTCICEConnectionState::Completed, true, None),
                t0 + Duration::from_secs(18),
            );
        });

        let rule_lines: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("idle-evidence-rule"))
            .collect();
        let has_rule = |l: &&String, rule: &str| {
            l.contains(&format!("rule={rule}")) || l.contains(&format!("rule=\"{rule}\""))
        };
        let t1_rr = rule_lines
            .iter()
            .filter(|l| l.contains("transport=1") && has_rule(l, "rr"))
            .count();
        let t2_legacy = rule_lines
            .iter()
            .filter(|l| l.contains("transport=2") && has_rule(l, "legacy"))
            .count();
        let t2_rr = rule_lines
            .iter()
            .filter(|l| l.contains("transport=2") && has_rule(l, "rr"))
            .count();
        assert_eq!(t1_rr, 1, "transport 1 logs rule=rr once: {rule_lines:?}");
        assert_eq!(
            t2_legacy, 1,
            "transport 2 logs rule=legacy once before first RR: {rule_lines:?}"
        );
        assert_eq!(
            t2_rr, 1,
            "transport 2 logs rule=rr once on promotion: {rule_lines:?}"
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
        assert!(
            started[0].contains("detected_at="),
            "started line must carry RFC 3339 UTC detected_at: {}",
            started[0]
        );
        assert!(
            started[0].contains("last_evidence_at=none"),
            "started line without prior evidence must carry last_evidence_at=none: {}",
            started[0]
        );
        // Extract and parse the RFC 3339 UTC timestamp from `detected_at=...`.
        let det_tok = started[0]
            .split("detected_at=")
            .nth(1)
            .and_then(|s| {
                s.split(|c: char| c.is_whitespace() || c == ',' || c == ')')
                    .next()
            })
            .expect("detected_at token");
        assert!(
            det_tok.ends_with('Z') && OffsetDateTime::parse(det_tok, &Rfc3339).is_ok(),
            "detected_at must be RFC 3339 UTC, got {det_tok:?} in {}",
            started[0]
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

    /// #1781 R6 Item 1 (B M1 / A A1): ICE failure after `Disconnected` arms the deadline at
    /// the failure instant (no backdating to `Disconnected`), `lost_since` follows the
    /// deadline, and `idle-deadline-started`'s `detected_at` reflects the failure instant.
    #[test]
    fn r6_item1_ice_failure_after_disconnected_arms_at_failure_not_disconnect() {
        let t0 = Instant::now();
        let t_disc = t0 + Duration::from_secs(10);
        let t_fail = t_disc + Duration::from_secs(20);
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        // Routed at t0 (class b).
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Completed, true, None),
            t0,
        );
        own.fold(own.link(1, Some(true)), t0);
        assert_eq!(own.deadline, None);
        assert_eq!(own.lost_since, None);

        // ICE goes Disconnected at t_disc: idle clock starts at t_disc, no failure deadline.
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Disconnected, false, None),
            t_disc,
        );
        own.fold(own.link(1, Some(false)), t_disc);
        assert_eq!(own.deadline, None);
        assert_eq!(own.lost_since, Some(t_disc));

        // ICE fails 20 s later at t_fail: deadline origin MUST be t_fail, not t_disc.
        let lines = crate::test_log::logged(|| {
            assert!(own.record_ice_failed(PcId::Video, 1, t_fail));
            let out = own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Failed, false, None),
                t_fail,
            );
            assert!(out.log_ice_failed);
            own.fold(own.link(1, Some(false)), t_fail);
        });
        assert_eq!(
            own.deadline,
            Some(t_fail),
            "ICE failure must not backdate deadline to Disconnected"
        );
        assert_eq!(
            own.lost_since,
            Some(t_fail),
            "lost_since must follow the failure-origin deadline"
        );

        let started = lines
            .iter()
            .find(|l| l.contains("idle-deadline-started"))
            .expect("expected idle-deadline-started log");
        let det_tok = started
            .split("detected_at=")
            .nth(1)
            .and_then(|s| {
                s.split(|c: char| c.is_whitespace() || c == ',' || c == ')')
                    .next()
            })
            .expect("detected_at token");
        let parsed = OffsetDateTime::parse(det_tok, &Rfc3339).expect("RFC 3339 UTC detected_at");
        let wall_now = OffsetDateTime::from(SystemTime::now());
        let diff = (wall_now - parsed).abs();
        assert!(
            diff < time::Duration::seconds(5),
            "detected_at must reflect t_fail (near now), not backdated -20s: detected_at={det_tok}, diff={diff:?}"
        );
    }

    /// #1781 R6 Item 2 (B S1 probe): a report read in the same poll as a failure edge must
    /// not satisfy `need_fresh_rr`; a deadline arms at the edge on that poll, the first
    /// reading after detection establishes a new baseline without clearing, and only an
    /// advance past that baseline clears the deadline.
    #[test]
    fn r6_item2_same_poll_edge_and_preexisting_rr_arms_at_edge() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        // Class (a) established via two advancing RRs at +0 s and +1 s.
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Connected, true, Some(50)),
            t0,
        );
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Connected, true, Some(100)),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(own.deadline, None);

        // Edge at +2 s with a same-poll RR advance and ICE still reading Connected.
        let t_edge = t0 + Duration::from_secs(2);
        assert!(own.record_ice_failed(PcId::Video, 1, t_edge));
        let out = own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Connected, true, Some(200)),
            t_edge,
        );
        assert!(out.log_ice_failed);
        assert_eq!(
            own.deadline,
            Some(t_edge),
            "same-poll pre-failure RR must not clear need_fresh_rr; deadline must arm at the edge"
        );

        // First reading taken after detection (+3 s): establishes new baseline, does NOT clear.
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Completed, true, Some(250)),
            t0 + Duration::from_secs(3),
        );
        assert_eq!(
            own.deadline,
            Some(t_edge),
            "first reading after detection is a new baseline and must not clear the deadline"
        );

        // Frozen at the new baseline (+4 s): still armed.
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Completed, true, Some(250)),
            t0 + Duration::from_secs(4),
        );
        assert_eq!(own.deadline, Some(t_edge));

        // Advance strictly past the post-detection baseline (+5 s): clears.
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Completed, true, Some(300)),
            t0 + Duration::from_secs(5),
        );
        assert_eq!(own.deadline, None);
    }

    /// #1781 R6 Item 2 (A A2 probe): a stats read that began before the failure edge (and
    /// its cached replay on the next tick) cannot clear the failure or establish the
    /// post-edge baseline; the first fresh read started after the edge becomes the new
    /// baseline without counting as an advance, and only an advance past it clears.
    #[test]
    fn r6_item2_pre_edge_read_and_first_post_edge_baseline_do_not_clear() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        let reading_with_start =
            |ice: WebRTCICEConnectionState, packets: u64, started_at: Instant| VideoReading {
                ice,
                connected: true,
                video_kept: true,
                sending: true,
                stats: Some(VideoStatsReading {
                    rr: Some(VideoRrSample {
                        video_ssrc: 0x1111_2222,
                        remote_ssrc: 0x3333_4444,
                        packets_received: Some(packets),
                        ext_highest_seq: None,
                        rr_timestamp: None,
                    }),
                    selected_pair: Some(sample_pair()),
                    configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                    read_started_at: Some(started_at),
                }),
            };

        // Advancing RR polls up to t=9 s.
        own.observe_video_poll(
            1,
            &reading_with_start(WebRTCICEConnectionState::Connected, 60, t0),
            t0,
        );
        own.observe_video_poll(
            1,
            &reading_with_start(
                WebRTCICEConnectionState::Connected,
                120,
                t0 + Duration::from_secs(9),
            ),
            t0 + Duration::from_secs(9),
        );
        assert_eq!(own.deadline, None);

        // Read began at 10.00 s (with an advancing RR 180), notify handler records ICE failure
        // at 10.05 s, runner observes at 10.10 s.
        let t_read_before = t0 + Duration::from_millis(10_000);
        let t_edge = t0 + Duration::from_millis(10_050);
        let t_poll = t0 + Duration::from_millis(10_100);
        assert!(own.record_ice_failed(PcId::Video, 1, t_edge));
        let pre_edge = reading_with_start(WebRTCICEConnectionState::Connected, 180, t_read_before);
        let out = own.observe_video_poll(1, &pre_edge, t_poll);
        assert!(out.log_ice_failed);
        assert_eq!(
            own.deadline,
            Some(t_edge),
            "pre-edge read in same poll must arm at t_edge"
        );

        // Next tick at 10.20 s with cached pre-edge read and false Completed: still armed,
        // and pre-edge read must NOT even consume the post-edge baseline slot.
        let cached_false_completed =
            reading_with_start(WebRTCICEConnectionState::Completed, 180, t_read_before);
        own.observe_video_poll(
            1,
            &cached_false_completed,
            t0 + Duration::from_millis(10_200),
        );
        assert_eq!(own.deadline, Some(t_edge));

        // First fresh read started after the edge (11.10 s) carrying a report (240) that
        // could have arrived at 10.02 s before the failure: consumed as new baseline only.
        let t_post1 = t0 + Duration::from_millis(11_100);
        own.observe_video_poll(
            1,
            &reading_with_start(WebRTCICEConnectionState::Completed, 240, t_post1),
            t_post1,
        );
        assert_eq!(
            own.deadline,
            Some(t_edge),
            "first post-edge read must establish baseline without clearing"
        );

        // Second fresh read (12.10 s) with frozen counter (240): dead path stays armed.
        let t_post2 = t0 + Duration::from_millis(12_100);
        own.observe_video_poll(
            1,
            &reading_with_start(WebRTCICEConnectionState::Completed, 240, t_post2),
            t_post2,
        );
        assert_eq!(own.deadline, Some(t_edge));

        // Third fresh read (13.10 s) strictly advancing past the post-edge baseline (300):
        // proves a report arrived strictly after 11.10 s > 10.05 s -> clears.
        let t_post3 = t0 + Duration::from_millis(13_100);
        own.observe_video_poll(
            1,
            &reading_with_start(WebRTCICEConnectionState::Completed, 300, t_post3),
            t_post3,
        );
        assert_eq!(own.deadline, None);
    }

    /// #1781 R6 Item 3 (B S4 / A A3, D8): with an idle window of 0 (`set_idle_enabled(false)`),
    /// neither the ICE-failure branch, nor the M2 evidence-loss branch, nor WT departure arms
    /// a deadline or logs `idle-deadline-started` / `transport-video-evidence-lost`.
    #[test]
    fn r6_item3_d8_zero_idle_window_arms_no_deadline_and_logs_neither_token() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_idle_enabled(false);
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        let lines = crate::test_log::logged(|| {
            // Establish class (a) reporting transport via two advancing RRs (Item 9).
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(50)),
                t0,
            );
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(100)),
                t0 + Duration::from_secs(1),
            );
            assert_eq!(own.deadline, None);

            // (1) M2 evidence-loss branch: frozen RR well past the 30 s floor while ICE stays
            // Completed and host is sending -> no deadline, no evidence-lost token.
            let m2 = own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Completed, true, Some(100)),
                t0 + Duration::from_secs(60),
            );
            assert!(
                !m2.log_media_evidence_lost,
                "D8: zero idle window must not emit transport-video-evidence-lost"
            );
            assert_eq!(
                own.deadline, None,
                "D8: zero idle window must not arm deadline on evidence loss"
            );

            // (2) ICE-failure branch: ICE fails -> transport-ice-failed still logs, but no
            // deadline arms and no idle-deadline-started logs.
            let ice = own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Failed, false, Some(100)),
                t0 + Duration::from_secs(70),
            );
            assert!(ice.log_ice_failed);
            assert_eq!(
                own.deadline, None,
                "D8: zero idle window must not arm deadline on ICE failure"
            );

            // (3) WT departure branch: no deadline arms.
            own.wt_accepted(1);
            own.wt_left(1, t0 + Duration::from_secs(80));
            assert_eq!(
                own.deadline, None,
                "D8: zero idle window must not arm deadline on WT departure"
            );
        });

        assert!(
            !lines.iter().any(|l| l.contains("idle-deadline-started")),
            "D8: zero idle window must log zero idle-deadline-started lines: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("transport-video-evidence-lost")),
            "D8: zero idle window must log zero transport-video-evidence-lost lines: {lines:?}"
        );
    }

    /// #1781 R6 Item 7 (B S7, refinement (b)): on a class (a) transport in `failed &&
    /// deadline.is_none()` (reachable under idle window 0 / D8), returning receipt evidence
    /// clears `failed` even with no deadline running, so a later ICE failure on that transport
    /// records and logs `transport-ice-failed` again.
    #[test]
    fn r6_item7_refinement_b_class_a_evidence_clears_failed_with_no_deadline() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_idle_enabled(false);
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        // Establish class (a) reporting transport via two advancing RRs (Item 9).
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Completed, true, Some(50)),
            t0,
        );
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Completed, true, Some(100)),
            t0 + Duration::from_secs(1),
        );

        // First ICE failure: sets `failed = true`, leaves `deadline = None` (D8).
        let t_fail1 = t0 + Duration::from_secs(5);
        assert!(own.record_ice_failed(PcId::Video, 1, t_fail1));
        let out1 = own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Failed, false, Some(100)),
            t_fail1,
        );
        assert!(out1.log_ice_failed);
        assert_eq!(own.deadline, None, "precondition: deadline is None");
        assert!(own.video_ice.failed, "precondition: failed is true");

        // Post-failure baseline reading (+6 s), then fresh advancing RR (+7 s): receipt
        // evidence routes class (a) with `deadline.is_none()` and MUST clear `failed`.
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Completed, true, Some(100)),
            t0 + Duration::from_secs(6),
        );
        assert!(
            own.video_ice.failed,
            "baseline reading must not clear failed yet"
        );
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Completed, true, Some(200)),
            t0 + Duration::from_secs(7),
        );
        assert!(
            !own.video_ice.failed,
            "refinement (b): class (a) receipt evidence must clear failed even with no deadline"
        );
        assert_eq!(own.deadline, None);

        // Proof via observable behaviour: a second ICE failure on the same transport records
        // and logs `transport-ice-failed` again.
        let t_fail2 = t0 + Duration::from_secs(10);
        assert!(
            own.record_ice_failed(PcId::Video, 1, t_fail2),
            "second ICE failure must record once failed was cleared"
        );
        let out2 = own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Failed, false, Some(200)),
            t_fail2,
        );
        assert!(out2.log_ice_failed);
    }

    /// #1781 R7 A6: after detection, a readable stats snapshot carrying no
    /// `remote-inbound-rtp` video entry (`rr == None`) must leave `rebaseline_after` set,
    /// so a later read showing a report received before detection becomes the post-detection
    /// baseline without routing class (a) or clearing `failed` / the deadline. A later report
    /// received after detection (advancing past that baseline) then routes class (a) and
    /// clears both.
    #[test]
    fn r7_a6_rr_less_read_after_detection_keeps_rebaseline_so_pre_detection_rr_cannot_route() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        let reading_at = |ice: WebRTCICEConnectionState,
                          routed_local: bool,
                          packets: Option<u64>,
                          started_at: Instant| VideoReading {
            ice,
            connected: routed_local,
            video_kept: routed_local,
            sending: routed_local,
            stats: Some(VideoStatsReading {
                rr: packets.map(|p| VideoRrSample {
                    video_ssrc: 0x1111_2222,
                    remote_ssrc: 0x3333_4444,
                    packets_received: Some(p),
                    ext_highest_seq: None,
                    rr_timestamp: None,
                }),
                selected_pair: Some(sample_pair()),
                configured_rtcp_interval: DEFAULT_RTCP_INTERVAL,
                read_started_at: Some(started_at),
            }),
        };

        // Reports every 1 s up to t=9 s (last read: 600 packets).
        for secs in 0..=9u64 {
            let now = t0 + Duration::from_secs(secs);
            own.observe_video_poll(
                1,
                &reading_at(
                    WebRTCICEConnectionState::Completed,
                    true,
                    Some((secs + 1) * 60),
                    now,
                ),
                now,
            );
        }
        assert!(own.video_rr.ever_reported, "precondition: class (a)");
        assert_eq!(own.deadline, None);

        // Detection at 10.0 s (a report of 660 packets arrived at 9.6 s before detection,
        // not yet read). Cached pre-edge read lands at 10.1 s.
        let t_edge = t0 + Duration::from_secs(10);
        let t_poll = t0 + Duration::from_millis(10_100);
        assert!(own.record_ice_failed(PcId::Video, 1, t_edge));
        let out = own.observe_video_poll(
            1,
            &reading_at(
                WebRTCICEConnectionState::Failed,
                false,
                Some(600),
                t0 + Duration::from_secs(9),
            ),
            t_poll,
        );
        assert!(out.log_ice_failed);
        assert_eq!(own.deadline, Some(t_edge));
        assert!(own.video_ice.failed);

        // First read after detection (11.0 s) has no `remote-inbound-rtp` video entry:
        // must leave `rebaseline_after` set.
        let t_no_rr = t0 + Duration::from_secs(11);
        own.observe_video_poll(
            1,
            &reading_at(WebRTCICEConnectionState::Completed, true, None, t_no_rr),
            t_no_rr,
        );
        assert_eq!(own.deadline, Some(t_edge));
        assert!(own.video_ice.failed);

        // Next read (12.0 s) shows the report received before detection (660): must become
        // the post-detection baseline without routing class (a) or clearing `failed`/deadline.
        let t_pre_det_rr = t0 + Duration::from_secs(12);
        own.observe_video_poll(
            1,
            &reading_at(
                WebRTCICEConnectionState::Completed,
                true,
                Some(660),
                t_pre_det_rr,
            ),
            t_pre_det_rr,
        );
        assert_eq!(
            own.deadline,
            Some(t_edge),
            "pre-detection report after an rr-less read must not clear the deadline"
        );
        assert!(
            own.video_ice.failed,
            "pre-detection report after an rr-less read must not clear failed"
        );

        // Later report received after detection (13.0 s, 720 > 660) advances past the
        // post-detection baseline -> routes class (a) and clears both `failed` and deadline.
        let t_post_det_rr = t0 + Duration::from_secs(13);
        own.observe_video_poll(
            1,
            &reading_at(
                WebRTCICEConnectionState::Completed,
                true,
                Some(720),
                t_post_det_rr,
            ),
            t_post_det_rr,
        );
        assert_eq!(
            own.deadline, None,
            "post-detection advancing report must clear the deadline"
        );
        assert!(
            !own.video_ice.failed,
            "post-detection advancing report must clear failed"
        );
    }

    /// #1781 R7 A7: a transport promoted to class (a) on a tick where ICE is not connected
    /// (`Disconnected`), staying `Disconnected` (never `Failed`) for longer than the
    /// detection window, then returning to `Connected` with a silent peer while the host
    /// sends video, must arm D1's `media_evidence_lost` deadline on reconnect (measured
    /// from detection, per D1).
    #[test]
    fn r7_a7_promoted_while_disconnected_arms_m2_on_reconnect_after_window() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        // Report #1 at t=0 s with ICE Connected (stays class (b); baseline 60).
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Connected, true, Some(60)),
            t0,
        );
        assert!(!own.video_rr.ever_reported);
        assert_eq!(own.deadline, None);

        // Report #2 (promoting report) at t=1 s while ICE is Disconnected (not routed).
        let t_promote = t0 + Duration::from_secs(1);
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Disconnected, false, Some(120)),
            t_promote,
        );
        assert!(
            own.video_rr.ever_reported,
            "second advancing report must promote to class (a) even while Disconnected"
        );
        assert_eq!(own.deadline, None);

        // ICE stays Disconnected (never Failed) for longer than the 30 s detection window
        // (up to t=44 s) with a silent peer -> no deadline arms while Disconnected.
        for secs in 2..=44u64 {
            let now = t0 + Duration::from_secs(secs);
            let out = own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Disconnected, false, Some(120)),
                now,
            );
            assert!(!out.log_ice_failed);
            assert!(!out.log_media_evidence_lost);
            assert_eq!(
                own.deadline, None,
                "Disconnected alone must not arm deadline at +{secs}s"
            );
        }

        // At t=45 s ICE returns to Connected with a silent peer while the host sends video:
        // the detection window (30 s from t=1 s) has passed, so D1's evidence-loss branch
        // arms at detection (t=45 s).
        let t_reconnect = t0 + Duration::from_secs(45);
        let out = own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Connected, true, Some(120)),
            t_reconnect,
        );
        assert!(
            out.log_media_evidence_lost,
            "reconnect after expired evidence window must log transport-video-evidence-lost"
        );
        assert_eq!(
            own.deadline,
            Some(t_reconnect),
            "D1 evidence-loss deadline must arm at detection (t_reconnect)"
        );
        assert_eq!(
            own.deadline_cause,
            Some(DeadlineStartCause::MediaEvidenceLost)
        );
        assert_eq!(own.lost_since, Some(t_reconnect));
    }

    /// #1781 R7 Item 4(i) (111 r19 D1/D3 normative): a routed class (a) transport whose
    /// stats become unreadable (`stats == None`) for longer than the detection window while
    /// ICE stays connected and the host sends video arms a `media_evidence_lost` deadline
    /// when the window passes, measured from the last evidence.
    #[test]
    fn r7_d1_class_a_unreadable_stats_arms_media_evidence_lost_after_window() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        assert!(own.webrtc_applied(1, 0));

        // Establish routed class (a) transport via two advancing RRs (last evidence at t0+1s).
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Connected, true, Some(60)),
            t0,
        );
        let t_last_evidence = t0 + Duration::from_secs(1);
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Connected, true, Some(120)),
            t_last_evidence,
        );
        assert!(own.video_rr.ever_reported);
        assert_eq!(own.deadline, None);

        let unreadable = VideoReading {
            ice: WebRTCICEConnectionState::Connected,
            connected: true,
            video_kept: true,
            sending: true,
            stats: None,
        };

        let floor_secs = VIDEO_RR_EVIDENCE_FLOOR.as_secs();
        // Up to and including `t_last_evidence + floor`, the window has not yet passed.
        for delta in 1..=floor_secs {
            let now = t_last_evidence + Duration::from_secs(delta);
            let out = own.observe_video_poll(1, &unreadable, now);
            assert!(!out.log_media_evidence_lost);
            assert_eq!(
                own.deadline, None,
                "window measured from last evidence has not passed at +{delta}s"
            );
        }

        // First tick strictly past `t_last_evidence + floor`: arms `media_evidence_lost`
        // at detection (`t_detect`).
        let t_detect = t_last_evidence + Duration::from_secs(floor_secs + 1);
        let lines = crate::test_log::logged(|| {
            let out = own.observe_video_poll(1, &unreadable, t_detect);
            assert!(
                out.log_media_evidence_lost,
                "unreadable stats past detection window must emit transport-video-evidence-lost"
            );
        });
        assert_eq!(
            own.deadline,
            Some(t_detect),
            "media_evidence_lost deadline must arm at detection when the window passes"
        );
        assert_eq!(
            own.deadline_cause,
            Some(DeadlineStartCause::MediaEvidenceLost)
        );
        assert_eq!(own.lost_since, Some(t_detect));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("idle-deadline-started") && l.contains("media_evidence_lost")),
            "expected idle-deadline-started with cause=media_evidence_lost: {lines:?}"
        );
    }

    /// #1781 R7 Item 4(ii) (111 r19 D3 normative): a class (b) transport (never promoted)
    /// with unreadable stats (`stats == None`) for 10 simulated minutes while ICE is
    /// connected and the host sends video arms no deadline, and clears no running deadline.
    #[test]
    fn r7_d3_class_b_unreadable_stats_10_min_arms_no_deadline_and_clears_none() {
        let unreadable = VideoReading {
            ice: WebRTCICEConnectionState::Connected,
            connected: true,
            video_kept: true,
            sending: true,
            stats: None,
        };

        // Part 1: no deadline running -> 10 simulated minutes of unreadable stats arms none.
        let t0 = Instant::now();
        let mut own_fresh = Owned::default();
        own_fresh.set_video_transport(1);
        assert!(own_fresh.webrtc_applied(1, 0));
        let lines_fresh = crate::test_log::logged(|| {
            for secs in 0..=600u64 {
                let now = t0 + Duration::from_secs(secs);
                let out = own_fresh.observe_video_poll(1, &unreadable, now);
                assert!(!out.log_ice_failed);
                assert!(!out.log_media_evidence_lost);
                assert_eq!(
                    own_fresh.deadline, None,
                    "class (b) with unreadable stats must never arm a deadline (at +{secs}s)"
                );
            }
        });
        assert!(!own_fresh.video_rr.ever_reported);
        assert!(
            !lines_fresh
                .iter()
                .any(|l| l.contains("idle-deadline-started")),
            "zero idle-deadline-started expected: {lines_fresh:?}"
        );

        // Part 2: a deadline is already running (inherited by a never-promoted class (b)
        // successor transport whose own ICE never failed) -> 10 simulated minutes of
        // unreadable stats clears no deadline (nor moves it).
        let t_fail = Instant::now();
        let mut own_armed = Owned::default();
        own_armed.set_video_transport(1);
        assert!(own_armed.webrtc_applied(1, 0));
        own_armed.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Failed, false, None),
            t_fail,
        );
        assert_eq!(own_armed.deadline, Some(t_fail));

        // Rebuild onto fresh class (b) successor transport 2 (its own ICE never failed).
        own_armed.retire_video_transport(1);
        own_armed.set_video_transport(2);
        own_armed.new_transport();
        assert!(own_armed.webrtc_applied(2, 0));

        let lines_armed = crate::test_log::logged(|| {
            for secs in 1..=600u64 {
                let now = t_fail + Duration::from_secs(secs);
                let out = own_armed.observe_video_poll(2, &unreadable, now);
                assert!(!out.log_ice_failed);
                assert!(!out.log_media_evidence_lost);
                assert_eq!(
                    own_armed.deadline,
                    Some(t_fail),
                    "class (b) with unreadable stats must not clear or move a running deadline (at +{secs}s)"
                );
            }
        });
        assert!(!own_armed.video_rr.ever_reported);
        assert!(
            !lines_armed
                .iter()
                .any(|l| l.contains("idle-deadline-cleared")),
            "zero idle-deadline-cleared expected: {lines_armed:?}"
        );
    }

    /// #1781 (amendment 111 D7): when only the selected owner's AUDIO transport fails
    /// (ICE failed on audio while video stays healthy), no idle deadline starts — neither
    /// via the ICE notify edge nor via `observe_audio_poll`.
    #[test]
    fn d7_audio_only_ice_failure_arms_no_idle_deadline() {
        let t0 = Instant::now();
        let mut own = Owned::default();
        own.set_video_transport(1);
        own.set_audio_transport(Some(2));
        assert!(own.webrtc_applied(1, 0));

        // Establish a healthy, routed video transport.
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Connected, true, Some(60)),
            t0,
        );
        own.observe_video_poll(
            1,
            &video_reading(WebRTCICEConnectionState::Connected, true, Some(120)),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(own.deadline, None);

        // Path 1: audio ICE failure via notify edge + poll while video remains healthy.
        let t_fail1 = t0 + Duration::from_secs(2);
        let lines_edge = crate::test_log::logged(|| {
            assert!(
                own.record_ice_failed(PcId::Audio, 2, t_fail1),
                "owned audio transport failure edge must be recorded"
            );
            assert!(
                own.observe_audio_poll(2, WebRTCICEConnectionState::Failed, false),
                "audio failure must still report should_log"
            );
            assert_eq!(
                own.deadline, None,
                "D7: audio-only ICE failure (notify edge) must not start an idle deadline"
            );
            assert_eq!(own.deadline_cause, None);
            assert_eq!(own.lost_since, None);
            assert_eq!(own.link(1, Some(true)), Some(true));
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Connected, true, Some(180)),
                t_fail1 + Duration::from_secs(1),
            );
        });
        assert_eq!(own.deadline, None);
        assert!(
            !lines_edge
                .iter()
                .any(|l| l.contains("idle-deadline-started")),
            "D7: zero idle-deadline-started expected on audio notify edge: {lines_edge:?}"
        );

        // Audio recovers, then fails again on the poll-only branch (no prior notify edge).
        assert!(!own.observe_audio_poll(2, WebRTCICEConnectionState::Connected, true));
        let t_fail2 = t0 + Duration::from_secs(5);
        let lines_poll = crate::test_log::logged(|| {
            assert!(
                own.observe_audio_poll(2, WebRTCICEConnectionState::Failed, false),
                "poll-only audio failure must still report should_log"
            );
            assert_eq!(
                own.deadline, None,
                "D7: audio-only ICE failure (poll-only) must not start an idle deadline"
            );
            assert_eq!(own.deadline_cause, None);
            assert_eq!(own.lost_since, None);
            assert_eq!(own.link(1, Some(true)), Some(true));
            own.observe_video_poll(
                1,
                &video_reading(WebRTCICEConnectionState::Connected, true, Some(240)),
                t_fail2,
            );
        });
        assert_eq!(own.deadline, None);
        assert!(
            !lines_poll
                .iter()
                .any(|l| l.contains("idle-deadline-started")),
            "D7: zero idle-deadline-started expected on poll-only audio failure: {lines_poll:?}"
        );
    }
}
