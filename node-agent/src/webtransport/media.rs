//! A session's video as the WebTransport client gets it: access units taken off the
//! encoded-frame boundary, and their packetizing into `0x01` datagrams
//! (`protocol/transport-webtransport.md` §Video).

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use bytes::{BufMut, Bytes, BytesMut};
use gstreamer as gst;
use gstreamer::prelude::*;
use tokio::sync::mpsc;

use super::audio::{self, Audio};
use crate::session::pipeline::ref_recovery::{self, RefFrame};

pub(crate) const HEADER: usize = 25;
/// The most a datagram may carry at the 1200-byte UDP budget (§Channels, "Datagram size").
pub(crate) const MAX_DATAGRAM: usize = 1148;
const CHANNEL_VIDEO: u8 = 0x01;
const FLAG_KEYFRAME: u8 = 1;
const FLAG_DISCARDABLE: u8 = 2;
/// Codes only from a frame the client reported in `decoded` (§Loss recovery 6, #1348).
const FLAG_RECOVERY: u8 = 8;
/// The held anchors span about this much: the newest one a client decoded before a loss is
/// still held when that loss turns late (two NACK round trips and their slack on a 100 ms
/// path, about 220 ms), and a recovery frame predicts from at most about this far back.
const ANCHOR_SPAN: Duration = Duration::from_millis(400);
/// Units queued for a client before it is resynced with a keyframe.
const CLIENT_QUEUE: usize = 32;
/// Forced keyframes closer together than this are coalesced into the last one.
const KEYFRAME_SPACING: Duration = Duration::from_millis(150);
/// Keyframes in a row that `wire_unit` refuses before the session gives up on this transport:
/// about 2 s of forced keyframes at `KEYFRAME_SPACING`.
const UNUSABLE_KEYFRAMES: u32 = 13;

/// The decoder configuration a `hello_ack` names.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VideoConfig {
    pub(crate) config_id: u8,
    pub(crate) codec: &'static str,
    /// `avcC`, `hvcC` or `av1C` (empty for AV1 when the parser gave none), or PyroWave's
    /// `PWV1Header`.
    pub(crate) description: Vec<u8>,
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) fps: i32,
    /// PyroWave only: the `color_space.full_range` its `hello_ack` must state.
    pub(crate) full_range: bool,
}

/// `session_assign.pyrowave` (agent-api.md, amendment 55): the grant to send this session's
/// WebTransport client PyroWave.
#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize)]
pub struct PyroWaveGrant {
    pub wanted: bool,
    pub target_kbps: u32,
    pub floor_kbps: u32,
    pub max_rtt_ms: u32,
}

/// The session's PyroWave state (codec-pyrowave.md §Switching codec).
struct Pyro {
    grant: PyroWaveGrant,
    /// The per-session wanted flag: cleared by a switch off that is not `webrtc`.
    wanted: bool,
    /// The encode branch is up and has not failed.
    usable: bool,
    /// A client was sent PyroWave this session: the next switch on is a `reconnect`.
    launched: bool,
    width: i32,
    height: i32,
    fps: i32,
    /// `pyrowaveenc`, once its branch is built: its `bitrate` is the §Rate budget.
    encoder: Option<gst::glib::WeakRef<gst::Element>>,
}

#[derive(Debug, Clone)]
pub(crate) struct Unit {
    pub(crate) data: Bytes,
    pub(crate) keyframe: bool,
    pub(crate) config_id: u8,
    /// Taken by the sender once the unit is to be sent ([`Media::number`], the one place a
    /// number is taken).
    pub(crate) frame_seq: u16,
    pub(crate) ts_90khz: u32,
    pub(crate) capture_us: u64,
    /// Nothing later is coded from it (every slice has `nal_ref_idc` 0), so the sender may drop
    /// it late without a keyframe.
    pub(crate) discardable: bool,
    /// A PyroWave frame: its payload is packed by `pyrowave::pack`, never cut into ranges.
    pub(crate) pyrowave: bool,
    /// Coded only from an anchor this client reported decoded (`FLAG_RECOVERY`).
    pub(crate) recovery: bool,
    /// The encoder reported this unit as an anchor, at this pts: [`Media::number`] gives the
    /// anchor the number the client is sent.
    pub(crate) anchor: Option<gst::ClockTime>,
    /// The anchor's `frame_seq` this unit recovers from, or answers with a key frame (logged
    /// with the unit's own number).
    pub(crate) from: Option<u16>,
}

/// What the tap sends a connected client, in pad order: a configuration always precedes
/// the first unit encoded under it.
#[derive(Debug)]
pub(crate) enum Out {
    /// With the `codec_switch_reason` its `hello_ack` carries.
    Config(Arc<VideoConfig>, Option<&'static str>),
    Unit(Unit),
}

/// Why a client's queue ended.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Gone {
    TakenOver,
    SessionEnded,
    /// The encoder never produced a keyframe this transport can carry.
    Unusable,
    /// A rebuild replaced the session's encoder (`Media::hand_over`): closed as a lost
    /// connection, so the client reconnects (§Reconnect) onto the new one.
    Rebuilt,
}

struct Client {
    id: u64,
    tx: mpsc::Sender<Out>,
    gone: Arc<OnceLock<Gone>>,
    /// Its queue was full at a configuration change: the configuration goes ahead of
    /// the next keyframe instead, with `resync_reason`, the switch's `codec_switch_reason`.
    resync: bool,
    resync_reason: Option<&'static str>,
    /// It is being sent PyroWave, and none of the standard codec's units.
    pyrowave: Option<Arc<VideoConfig>>,
}

#[derive(Default)]
struct State {
    /// The standard codec's configuration.
    config: Option<Arc<VideoConfig>>,
    /// Every configuration takes the next id, whichever codec it is for: one sequence, so a
    /// client never sees two configurations under one `config_id` across a codec switch.
    next_id: u8,
    pyro: Option<Pyro>,
    /// `codec.switched` payloads the runner has yet to report.
    switches: Vec<serde_json::Value>,
    /// The last switch reported was on to PyroWave.
    on_pyrowave: bool,
    /// Weak handle to the session's metrics so PyroWave activation suppresses
    /// `encoder_forced_keyframes` (`agent-api.md §session_metrics`, amendment 113).
    metrics: Option<std::sync::Weak<crate::session::metrics::SessionMetrics>>,
    client: Option<Client>,
    /// Skip delta units until a keyframe: a client joined, its queue overflowed, or the
    /// configuration changed.
    want_key: bool,
    frame_seq: u16,
    /// The encoder was told to emit non-reference P frames (`non-ref-p`, `nonref-p` on NVENC).
    non_ref: bool,
    /// Tests only: number each unit as the tap queues it, as a stream loop with no wait would.
    #[cfg(test)]
    eager: bool,
    last_ts: u32,
    warned_format: bool,
    warned_keyframe: bool,
    /// Keyframes the parser flagged that `wire_unit` refused, since the last one sent.
    refused_keyframes: u32,
    session_id: String,
    /// Set by `end`: no client attaches after it.
    ended: bool,
    /// Set by `hand_over`: an encode chain's caps callback still in flight must not
    /// re-populate `config`, or a `hello` in that instant would attach to the dead chain.
    handed_over: bool,
    last_forced: Option<Instant>,
    /// A request was coalesced into the last: the next unit past the spacing sends it.
    pending_key: bool,
    refs: Refs,
}

/// Reference recovery (#1348): the encoder's anchors as this client was sent them, mirrored
/// from the encoder's reports (`gstrefrecovery.h`), and what the client says it decoded.
#[derive(Default)]
struct Refs {
    /// The encoder's `num-anchors`; 0 = no recovery.
    k: usize,
    /// Units between anchor requests ([`ANCHOR_SPAN`] over `k`).
    every: u32,
    since: u32,
    /// Reports waiting for their buffer, matched by pts.
    reports: VecDeque<RefFrame>,
    /// `(frame_seq, report pts)` of each anchor the client was sent, oldest first.
    /// `None` until the sender numbers the unit ([`Media::number`]); such an anchor is not yet
    /// the client's.
    anchors: VecDeque<(Option<u16>, gst::ClockTime)>,
    /// The client has sent a `decoded` (§Feedback): anchors are asked for from then on.
    opted: bool,
    /// A recovery was asked for and no recovery frame or key frame has come since.
    asked: Option<u16>,
}

impl Refs {
    fn forget(&mut self) {
        self.anchors.clear();
        self.reports.clear();
        self.asked = None;
        self.since = 0;
    }

    /// The unit the encoder reported as `report` was queued for the client; the sender gives
    /// it its number ([`Media::number`]).
    fn record(&mut self, report: Option<RefFrame>) {
        if let Some(r) = report.filter(|r| r.anchor) {
            self.anchors.push_back((None, r.pts));
            while self.anchors.len() > self.k {
                self.anchors.pop_front();
            }
        }
    }

    /// The anchor reported at `pts` is the client's `frame_seq`.
    fn number_anchor(&mut self, pts: gst::ClockTime, frame_seq: u16) {
        if let Some(entry) = self.anchors.iter_mut().find(|(_, p)| *p == pts) {
            entry.0 = Some(frame_seq);
        }
    }

    /// The report for the buffer at `pts`; older unmatched reports go with it.
    fn take(&mut self, pts: Option<gst::ClockTime>) -> Option<RefFrame> {
        let pts = pts?;
        while self.reports.front().is_some_and(|r| r.pts < pts) {
            self.reports.pop_front();
        }
        self.reports
            .front()
            .is_some_and(|r| r.pts == pts)
            .then(|| self.reports.pop_front())
            .flatten()
    }
}

/// `a` is `b` or before it, in u16 serial arithmetic (§Channels, "Wrap-around").
fn seq_at_or_before(a: u16, b: u16) -> bool {
    b.wrapping_sub(a) < 0x8000
}

/// The Gamepad API exposes at most four slots; a `gp` for a higher `i` is dropped, so a client
/// cannot grow the per-pad table.
const MAX_PADS: u64 = 4;

/// The session's one media client across both transports (`transport-webtransport.md`
/// §Takeover): a WebTransport client by its id, or the WebRTC peer of one video transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Holder {
    #[default]
    None,
    Wt(u64),
    WebRtc(u64),
}

/// Why a WebTransport client did not take the session.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Refused {
    Ended,
    NotReady,
    /// §Takeover's bound.
    RateLimited,
}

/// §Takeover's bound: at most this many takeovers of a session in any [`TAKEOVER_WINDOW`],
/// counted across both transports.
const TAKEOVER_LIMIT: usize = 6;
const TAKEOVER_WINDOW: Duration = Duration::from_secs(60);

/// Everything a handover decides, under one lock: who holds the session, what its input
/// holds, the takeover window, and the transport whose displaced peer the runner has yet
/// to stop.
#[derive(Default)]
struct Hold {
    holder: Holder,
    /// The buttons of the holder's last reliable `gp` per pad: a datagram `gp` carries axes only.
    pads: std::collections::HashMap<u64, serde_json::Value>,
    /// When each recent takeover happened, on either transport.
    takeovers: std::collections::VecDeque<Instant>,
    /// The video transport whose peer a WebTransport client displaced.
    to_mute: Option<u64>,
    /// A refusal was logged since the window last had room.
    refusing: bool,
}

impl Hold {
    fn full(&mut self, now: Instant) -> bool {
        while self
            .takeovers
            .front()
            .is_some_and(|at| now.duration_since(*at) >= TAKEOVER_WINDOW)
        {
            self.takeovers.pop_front();
        }
        self.takeovers.len() >= TAKEOVER_LIMIT
    }

    /// Displacing the holder now would pass the bound. Logged once per refusal window.
    fn refused(&mut self) -> bool {
        if self.holder == Holder::None || !self.full(Instant::now()) {
            return false;
        }
        if !std::mem::replace(&mut self.refusing, true) {
            tracing::warn!(
                token = "takeover-rate-limited",
                "{TAKEOVER_LIMIT} takeovers of this session in {} s across both transports: \
                 a new client is refused until the window clears, and the current one keeps \
                 the stream",
                TAKEOVER_WINDOW.as_secs()
            );
        }
        true
    }

    /// A takeover of the holder, if there is one, enters the window.
    fn count(&mut self) {
        if self.holder == Holder::None {
            return;
        }
        let now = Instant::now();
        if !self.full(now) {
            self.refusing = false;
        }
        self.takeovers.push_back(now);
    }
}

/// The tap's side of a session: fed by the GStreamer streaming thread, read by the
/// connection task of the one client attached.
pub(crate) struct Media {
    state: Mutex<State>,
    audio: Arc<Audio>,
    input: super::Input,
    /// Taken before `state` when both are. Held across an injection, so a client that stopped
    /// being the holder cannot slip an event in behind the release that ended it.
    hold: Mutex<Hold>,
    encoder: glib::WeakRef<gst::Element>,
    rate: Option<super::Rate>,
    /// The session's media owner: taken before `hold` when both are.
    ownership: Arc<crate::session::owner::Ownership>,
}

/// The client half `Media::attach` hands back.
pub(crate) struct Attached {
    pub(crate) id: u64,
    pub(crate) config: Arc<VideoConfig>,
    /// The first `hello_ack`'s `codec_switch_reason`.
    pub(crate) reason: Option<&'static str>,
    pub(crate) rx: mpsc::Receiver<Out>,
    pub(crate) audio: mpsc::Receiver<audio::Packet>,
    pub(crate) gone: Arc<OnceLock<Gone>>,
}

/// The session's current WebTransport media client, if any: one cell shared by the slot and
/// every WebRTC transport's callbacks, so an adoption that attaches or releases a sender
/// (amendment 106 (d)) moves the gate of transports built before it too.
pub(crate) type MediaCell = Arc<Mutex<Option<Arc<Media>>>>;

/// What one WebRTC transport's callbacks reach the session's media client through.
/// `transport` is the video transport's id; `None` for the audio PC.
#[derive(Clone)]
pub(crate) struct WebRtcSide {
    pub(crate) cell: MediaCell,
    pub(crate) transport: Option<u64>,
}

impl WebRtcSide {
    /// Read at each event, never kept: the owner can change under a live transport.
    fn media(&self) -> Option<Arc<Media>> {
        self.cell.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// One input event from this transport's peer. With a media client it is `inject`ed only
    /// while this peer holds the session; with none, always.
    pub(crate) fn input(&self, inject: impl FnOnce()) {
        let Some(media) = self.media() else {
            return inject();
        };
        let hold = media.hold();
        if self
            .transport
            .is_some_and(|t| hold.holder == Holder::WebRtc(t))
        {
            inject();
        }
    }

    /// The peer's PC disconnected: what it held is lifted if it holds the session. `gone`
    /// (failed or closed, not a transient disconnect) also ends its hold. The audio PC only
    /// releases, for whichever WebRTC peer holds. False when the session has no media
    /// client: the caller releases the devices itself.
    pub(crate) fn disconnected(&self, gone: bool) -> bool {
        let Some(media) = self.media() else {
            return false;
        };
        let mut hold = media.hold();
        let Holder::WebRtc(holder) = hold.holder else {
            return true;
        };
        match self.transport {
            Some(t) if t != holder => {}
            Some(_) => {
                media.release(&mut hold);
                if gone {
                    hold.holder = Holder::None;
                }
            }
            None => media.release(&mut hold),
        }
        true
    }
}

impl State {
    fn take_id(&mut self) -> u8 {
        let id = self.next_id;
        self.next_id = id.wrapping_add(1);
        id
    }
}

impl Media {
    pub(crate) fn new(
        encoder: &gst::Element,
        input: super::Input,
        audio: Arc<Audio>,
        rate: Option<super::Rate>,
        ownership: Arc<crate::session::owner::Ownership>,
    ) -> Arc<Self> {
        // Written before READY: the encoder reads it at stream start. A running encoder (an
        // adoption's live attach, amendment 106 (d)) holds what it started with, so that is read.
        let k = match encoder.find_property(ref_recovery::NUM_ANCHORS) {
            None => 0,
            Some(_) if encoder.current_state() > gst::State::Null => {
                encoder.property::<u32>(ref_recovery::NUM_ANCHORS)
            }
            Some(_) => encoder.factory().map_or(0, |f| {
                ref_recovery::anchors_for(&f.name(), crate::session::settings::wt_ref_recovery())
            }),
        };
        if k > 0 && encoder.current_state() == gst::State::Null {
            encoder.set_property(ref_recovery::NUM_ANCHORS, k);
        }
        let non_ref = crate::session::pipeline::non_ref_p_property(encoder)
            .is_some_and(|name| encoder.property::<bool>(name));
        let state = State {
            non_ref,
            refs: Refs {
                k: k as usize,
                ..Refs::default()
            },
            ..State::default()
        };
        Arc::new(Self {
            state: Mutex::new(state),
            audio,
            input,
            hold: Mutex::default(),
            encoder: encoder.downgrade(),
            rate,
            ownership,
        })
    }

    /// Where this session's clients' rate estimates go; `None` when its ABR is not armed.
    pub(crate) fn rate(&self) -> Option<&super::Rate> {
        self.rate.as_ref()
    }

    fn hold(&self) -> std::sync::MutexGuard<'_, Hold> {
        self.hold.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One `input.md` event from `client` to the devices; dropped unless it holds the session.
    /// A datagram can arrive after a reliable event that followed it, so a datagram `gp` takes
    /// its buttons from the last reliable one and never changes them; one for a pad with none
    /// is dropped. Everything else passes through as sent.
    pub(crate) fn input_event(&self, client: u64, json: &str, datagram: bool) {
        let mut hold = self.hold();
        if hold.holder != Holder::Wt(client) {
            return;
        }
        if !json.contains("\"gp\"") {
            return (self.input.event)(json);
        }
        let Ok(mut event) = serde_json::from_str::<serde_json::Value>(json) else {
            return (self.input.event)(json);
        };
        if event.get("t").and_then(|t| t.as_str()) == Some("gp") {
            let pad = event.get("i").and_then(|i| i.as_u64()).unwrap_or(0);
            if pad >= MAX_PADS {
                return;
            }
            if datagram {
                let Some(buttons) = hold.pads.get(&pad) else {
                    return;
                };
                event["buttons"] = buttons.clone();
            } else {
                hold.pads
                    .insert(pad, event.get("buttons").cloned().unwrap_or_default());
            }
        }
        (self.input.event)(&event.to_string());
    }

    #[cfg(test)]
    pub(crate) fn remembered_pads(&self) -> usize {
        self.hold().pads.len()
    }

    /// The size a PyroWave `hello_ack` announces.
    #[cfg(test)]
    pub(crate) fn pyrowave_size(&self) -> Option<(i32, i32, i32)> {
        self.lock()
            .pyro
            .as_ref()
            .map(|p| (p.width, p.height, p.fps))
    }

    #[cfg(test)]
    pub(crate) fn holder(&self) -> Holder {
        self.hold().holder
    }

    /// Lift everything the devices hold and forget the pads. Called with `hold` locked.
    fn release(&self, hold: &mut Hold) {
        hold.pads.clear();
        (self.input.release_all)();
    }

    /// The session may send PyroWave: `grant`, at `width`x`height`@`fps`, the size its
    /// encode branch runs at. `usable` false: the branch could not be built.
    pub(crate) fn grant_pyrowave(
        &self,
        grant: PyroWaveGrant,
        (width, height, fps): (i32, i32, i32),
        usable: bool,
    ) {
        self.lock().pyro = Some(Pyro {
            grant,
            wanted: grant.wanted,
            usable,
            launched: false,
            width,
            height,
            fps,
            encoder: None,
        });
    }

    /// The encoder the §Rate budget is written to.
    pub(crate) fn pyrowave_encoder(&self, encoder: gst::glib::WeakRef<gst::Element>) {
        if let Some(pyro) = self.lock().pyro.as_mut() {
            pyro.encoder = Some(encoder);
        }
    }

    pub(crate) fn pyrowave_grant(&self) -> Option<PyroWaveGrant> {
        self.lock().pyro.as_ref().map(|p| p.grant)
    }

    /// codec-pyrowave.md §Rate: the encoder budgets each frame at `kbps` over the fps.
    /// `pyrowaveenc` reads `bitrate` per frame, so this needs no restart.
    pub(crate) fn pyrowave_budget(&self, kbps: u32) {
        let encoder = self
            .lock()
            .pyro
            .as_ref()
            .and_then(|p| p.encoder.as_ref())
            .and_then(|e| e.upgrade());
        if let Some(encoder) = encoder {
            encoder.set_property("bitrate", kbps.max(1));
        }
    }

    /// `codec.switched` (agent-api.md, amendment 55), queued for [`Self::take_switched`].
    /// Takes the held guard: a switch is queued under the same lock as the state change it
    /// reports, so two paths cannot report their switches in the opposite order to the
    /// changes they made.
    fn switched(
        st: &mut State,
        from: Option<&str>,
        to: &str,
        reason: &str,
        config_id: Option<u8>,
        kbps: Option<u32>,
    ) {
        tracing::info!(
            token = "webtransport-codec-switched",
            "codec {} -> {to} (reason {reason}, config {config_id:?})",
            from.unwrap_or("none")
        );
        st.on_pyrowave = to == "pyrowave";
        if let Some(m) = st.metrics.as_ref().and_then(std::sync::Weak::upgrade) {
            m.set_pyrowave_active(st.on_pyrowave);
        }
        st.switches.push(serde_json::json!({
            "from": from, "to": to, "reason": reason,
            "config_id": config_id, "target_kbps": kbps,
        }));
    }

    /// The switches since the last call, for the runner's reliable lane, in order. None
    /// before the session reported `running`: the control plane drops a trace event for a
    /// session that is not (agent-api.md §session_trace_event), and a `hello` can come first.
    pub(crate) fn take_switched(&self, running: bool) -> Vec<serde_json::Value> {
        if !running {
            return Vec::new();
        }
        std::mem::take(&mut self.lock().switches)
    }

    /// Bind the session's metrics so PyroWave codec transitions toggle
    /// `SessionMetrics::set_pyrowave_active` (amendment 113). Syncs immediately under the
    /// state lock so a client that attached ahead of this call is never missed.
    pub(crate) fn set_metrics(
        &self,
        metrics: std::sync::Weak<crate::session::metrics::SessionMetrics>,
    ) {
        let mut st = self.lock();
        if let Some(m) = metrics.upgrade() {
            m.set_pyrowave_active(st.on_pyrowave);
        }
        st.metrics = Some(metrics);
    }

    /// `pong.frames` (transport-webtransport.md §Ping and pong, amendment 122); `None`
    /// before the session's metrics are bound or once they are gone.
    pub(crate) fn pong_frames(&self) -> Option<serde_json::Value> {
        let metrics = self.lock().metrics.as_ref()?.upgrade()?;
        Some(metrics.pong_frames())
    }

    /// This tap serves no client any more. If its last one was on PyroWave, the session's
    /// metrics go back to the standard encoder (amendments 113, 122): whatever serves the
    /// session next, a WebRTC peer or another tap, must not inherit the flag.
    fn leave_pyrowave(st: &mut State) {
        if !std::mem::take(&mut st.on_pyrowave) {
            return;
        }
        if let Some(m) = st.metrics.as_ref().and_then(std::sync::Weak::upgrade) {
            m.set_pyrowave_active(false);
        }
    }

    /// A PyroWave client is attached: the encode branch has work.
    pub(crate) fn pyrowave_active(&self) -> bool {
        self.lock()
            .client
            .as_ref()
            .is_some_and(|c| c.pyrowave.is_some())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn audio(&self) -> &Arc<Audio> {
        &self.audio
    }

    /// A configuration exists, so a `hello_ack` can be sent.
    #[cfg(test)]
    pub(crate) fn ready(&self) -> bool {
        self.lock().config.is_some()
    }

    /// Amendment 85: publish this connection's FEC attach only while it is still the session's
    /// attached client. The check and the publish run under the same state lock `attach`
    /// replaces its client under, so a successor's takeover cannot land between them: a
    /// displaced connection's late attach is refused instead of publishing after the
    /// successor's and overwriting its telemetry (#1569).
    pub(crate) fn fec_attach(&self, client: u64, fec: bool) {
        let st = self.lock();
        if st.client.as_ref().is_some_and(|c| c.id == client) {
            if let Some(rate) = self.rate.as_ref() {
                (rate.fec)(super::FecEvent::Attached { client, fec });
            }
        }
    }

    /// A WebTransport client takes the session, displacing its holder unless that is past
    /// §Takeover's bound. What the holder held is lifted now, before the new client can send;
    /// a displaced WebRTC peer's transport is left for the runner to stop
    /// (`take_to_mute`). The new client starts at a keyframe, in PyroWave when the session
    /// wants it, the client `offer`ed it (`hello.pyrowave`) and the connection's round trip
    /// `rtt` passes the grant's gate (codec-pyrowave.md §Who gets PyroWave, §Link).
    pub(crate) fn attach(&self, offer: bool, rtt: Duration) -> Result<Attached, Refused> {
        let (tx, rx) = mpsc::channel(CLIENT_QUEUE);
        let gone = Arc::new(OnceLock::new());
        // Under the owner lock: a hello the runner's expiry already ended the session for is
        // refused, and one before it is the session's owner before that expiry is checked.
        let mut own = self.ownership.lock();
        let mut hold = self.hold();
        let mut st = self.lock();
        if st.ended || own.closed() {
            return Err(Refused::Ended);
        }
        let standard = st.config.clone().ok_or(Refused::NotReady)?;
        // Before the PyroWave decision: a refused hello changes nothing of the session's.
        if hold.refused() {
            return Err(Refused::RateLimited);
        }
        hold.count();
        let mut decided = None;
        if let Some(pyro) = st.pyro.as_mut().filter(|p| p.wanted) {
            let reason = if !offer {
                Err("client_no_decoder")
            } else if !pyro.usable {
                Err("encoder_error")
            } else if rtt > Duration::from_millis(u64::from(pyro.grant.max_rtt_ms)) {
                Err("rtt_too_high")
            } else if pyro.launched {
                Ok("reconnect")
            } else {
                Ok("launch")
            };
            // client_no_decoder is this connection's lack, not the session's: it keeps wanting.
            if matches!(reason, Err("rtt_too_high" | "encoder_error")) {
                pyro.wanted = false;
            }
            pyro.launched |= reason.is_ok();
            decided = Some(reason);
        }
        let (config, pyrowave, reason) = match decided {
            Some(Ok(reason)) => {
                let pyro = st.pyro.as_ref().expect("decided from it");
                let (w, h, fps) = (pyro.width, pyro.height, pyro.fps);
                let config = Arc::new(VideoConfig {
                    config_id: st.take_id(),
                    codec: "pyrowave",
                    description: super::pyrowave::pwv1_header(
                        w as u32, h as u32, fps as u32, false,
                    )
                    .to_vec(),
                    width: w,
                    height: h,
                    fps,
                    full_range: false,
                });
                (config.clone(), Some(config), Some(reason))
            }
            Some(Err(reason)) => (standard, None, Some(reason)),
            None => (standard, None, None),
        };
        let id = own.next_wt_client();
        let displaced = st.client.replace(Client {
            id,
            tx,
            gone: gone.clone(),
            resync: false,
            resync_reason: None,
            pyrowave,
        });
        if let Some(old) = displaced {
            let _ = old.gone.set(Gone::TakenOver);
        }
        st.want_key = true;
        st.refused_keyframes = 0;
        st.refs = Refs {
            k: st.refs.k,
            every: st.refs.every,
            ..Refs::default()
        };
        let kbps = st.pyro.as_ref().map(|p| p.grant.target_kbps);
        if let Some(reason) = reason {
            let kbps = (config.codec == "pyrowave").then_some(kbps).flatten();
            Self::switched(
                &mut st,
                None,
                config.codec,
                reason,
                Some(config.config_id),
                kbps,
            );
        }
        drop(st);
        let audio = self.audio.attach(id);
        match hold.holder {
            Holder::None => {}
            Holder::Wt(_) => self.release(&mut hold),
            Holder::WebRtc(t) => {
                self.release(&mut hold);
                hold.to_mute = Some(t);
            }
        }
        hold.holder = Holder::Wt(id);
        own.wt_accepted(id);
        drop(hold);
        drop(own);
        if config.codec != "pyrowave" {
            self.keyframe();
        }
        Ok(Attached {
            id,
            config,
            reason,
            rx,
            audio,
            gone,
        })
    }

    #[cfg(test)]
    pub(crate) fn ownership(&self) -> Arc<crate::session::owner::Ownership> {
        self.ownership.clone()
    }

    #[cfg(test)]
    pub(crate) fn attached(&self) -> bool {
        self.lock().client.is_some()
    }

    /// A client has just taken the session (§Takeover): displace the ABR loop that still owns
    /// the encoder, if any, at the takeover itself (#1294). Ownership, not the holder, is
    /// what says a loop is still driving: a WebRTC peer whose PC failed leaves its hold
    /// (`Holder::None`) and its loop owning the encoder, and a client that never sends
    /// feedback would otherwise keep that dead link's rate for the session's life.
    ///
    /// Runs before this client can have fed anything and before its `hello_ack`, and OUTSIDE
    /// the registry lock: `reset_to_launch` writes the encoder, and a rung restore restarts
    /// its session on the Vulkan path.
    pub(crate) fn displace_stale_abr(&self) {
        if let Some(rate) = self.rate.as_ref().filter(|rate| (rate.owns)()) {
            (rate.displaced)();
        }
    }

    /// The peer of video `transport` had its first answer applied: it takes the session
    /// (§Takeover), counted and never refused (erratum 28: it displaces a WebTransport client
    /// or nobody, a fallback among them). A WebTransport client is closed at once and what it
    /// held lifted, so its later detach, its 10 s silence included, lifts nothing (#1193).
    /// True when a WebTransport client was displaced.
    pub(crate) fn webrtc_attached(&self, transport: u64) -> bool {
        let mut hold = self.hold();
        let displaced = {
            let mut st = self.lock();
            // Whether or not its WebTransport client is still attached (a fallback's has left).
            let standard = st
                .config
                .as_ref()
                .filter(|_| st.on_pyrowave)
                .map(|c| c.codec);
            let displaced = st.client.take();
            if let Some(standard) = standard {
                Self::switched(&mut st, Some("pyrowave"), standard, "webrtc", None, None);
            }
            displaced
        };
        if let Some(old) = &displaced {
            let _ = old.gone.set(Gone::TakenOver);
        }
        hold.count();
        if hold.holder != Holder::None {
            self.release(&mut hold);
        }
        hold.holder = Holder::WebRtc(transport);
        displaced.is_some()
    }

    /// A new WebRTC peer answered on video `transport` (amendment 27): may it be given a
    /// transport of its own? When `transport`'s peer holds the session that is a takeover,
    /// refused past §Takeover's bound, and otherwise counted, its holder's input lifted and
    /// the hold ended. `admit_pc` is the PC's own amendment-27 budget, asked only if this
    /// passes.
    pub(crate) fn webrtc_replace(&self, transport: u64, admit_pc: impl FnOnce() -> bool) -> bool {
        let mut hold = self.hold();
        let live = hold.holder == Holder::WebRtc(transport);
        if live && hold.refused() {
            return false;
        }
        if !admit_pc() {
            return false;
        }
        if live {
            hold.count();
            self.release(&mut hold);
            hold.holder = Holder::None;
        }
        true
    }

    /// The audio PC's half of [`Self::webrtc_replace`]: refused when the video PC's would be.
    pub(crate) fn webrtc_refuses(&self, transport: u64) -> bool {
        let mut hold = self.hold();
        hold.holder == Holder::WebRtc(transport) && hold.refused()
    }

    /// Video `transport` was retired with no peer taking it over (a restream): its hold ends.
    pub(crate) fn webrtc_retired(&self, transport: u64) {
        let mut hold = self.hold();
        if hold.holder == Holder::WebRtc(transport) {
            self.release(&mut hold);
            hold.holder = Holder::None;
        }
    }

    /// The video transport whose peer a WebTransport client displaced since the last call.
    pub(crate) fn take_to_mute(&self) -> Option<u64> {
        self.hold().to_mute.take()
    }

    /// Move client `id` off PyroWave onto the standard codec (codec-pyrowave.md §Switching
    /// codec): `client_decode_error` from its `codec_fallback`, or `encoder_error`. Either
    /// clears the session's wanted flag. With no PyroWave client, an `encoder_error` only
    /// marks the branch unusable for the next `hello`.
    pub(crate) fn switch_off(&self, id: Option<u64>, reason: &'static str) {
        let mut st = self.lock();
        if let Some(pyro) = st.pyro.as_mut().filter(|_| reason == "encoder_error") {
            // The next hello reads `encoder_error` and clears the wanted flag then.
            pyro.usable = false;
        }
        let Some(standard) = st.config.clone() else {
            return;
        };
        if !st
            .client
            .as_ref()
            .is_some_and(|c| c.pyrowave.is_some() && id.is_none_or(|id| id == c.id))
        {
            return;
        }
        if let Some(pyro) = st.pyro.as_mut() {
            pyro.wanted = false;
        }
        let config = Arc::new(VideoConfig {
            config_id: st.take_id(),
            ..(*standard).clone()
        });
        st.config = Some(config.clone());
        st.want_key = true;
        let client = st.client.as_mut().expect("checked above");
        client.pyrowave = None;
        match client
            .tx
            .try_send(Out::Config(config.clone(), Some(reason)))
        {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                client.resync = true;
                client.resync_reason = Some(reason);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => st.client = None,
        }
        Self::switched(
            &mut st,
            Some("pyrowave"),
            config.codec,
            reason,
            Some(config.config_id),
            None,
        );
        drop(st);
        self.keyframe();
    }

    /// The client is gone. If it still holds the session, what it held is lifted and the hold
    /// ends; a displaced client's was lifted when its successor took over, and the successor's
    /// keys are not its to release.
    pub(crate) fn detach(&self, id: u64) {
        let mut own = self.ownership.lock();
        own.wt_left(id, Instant::now());
        let mut hold = self.hold();
        {
            let mut st = self.lock();
            if st.client.as_ref().is_some_and(|c| c.id == id) {
                st.client = None;
            }
        }
        if hold.holder == Holder::Wt(id) {
            self.release(&mut hold);
            hold.holder = Holder::None;
        }
        self.audio.detach(id);
    }

    /// A rebuild's new encoder takes the session (amendment 59 (c), #1197). The old encode
    /// chain is at `NULL`: a `hello` reads `session_not_ready` (token kept) until the new
    /// tap registers, and the client goes with [`Gone::Rebuilt`] — this transport never
    /// renegotiates the codec, so it reconnects onto the new one.
    pub(crate) fn hand_over(&self) {
        let mut hold = self.hold();
        {
            let mut st = self.lock();
            st.handed_over = true;
            st.config = None;
            if let Some(old) = st.client.take() {
                let _ = old.gone.set(Gone::Rebuilt);
            }
            Self::leave_pyrowave(&mut st);
        }
        self.revoke(&mut hold);
    }

    pub(crate) fn end(&self) {
        let mut hold = self.hold();
        {
            let mut st = self.lock();
            st.ended = true;
            if let Some(old) = st.client.take() {
                let _ = old.gone.set(Gone::SessionEnded);
            }
            Self::leave_pyrowave(&mut st);
        }
        self.revoke(&mut hold);
        drop(hold);
        self.audio.end();
    }

    /// The removed client's hold ends now, not at its socket task's detach: an event that
    /// task still has queued must not reach the devices, and its late release must not lift
    /// what the successor holds. Whoever holds: a WebRTC fallback's key left down would stay
    /// pressed in the game the runtime parks with.
    fn revoke(&self, hold: &mut Hold) {
        if !matches!(hold.holder, Holder::None) {
            self.release(hold);
            hold.holder = Holder::None;
        }
    }

    /// The keyframe request: the force-key-unit event PLI sends. A client drives this,
    /// so a request inside `KEYFRAME_SPACING` of the last waits for the next unit past
    /// it (`on_unit`), and it logs at debug.
    pub(crate) fn keyframe(&self) {
        {
            let mut st = self.lock();
            let now = Instant::now();
            if st
                .last_forced
                .is_some_and(|at| now.duration_since(at) < KEYFRAME_SPACING)
            {
                st.pending_key = true;
                return;
            }
            st.last_forced = Some(now);
            st.pending_key = false;
        }
        let Some(pad) = self.encoder.upgrade().and_then(|e| e.static_pad("src")) else {
            return;
        };
        let accepted = pad.send_event(crate::session::pipeline::force_key_unit_event());
        tracing::debug!(
            accepted,
            "WebTransport keyframe request sent to the encoder"
        );
    }

    /// When a keyframe was last forced ([`Self::keyframe`]).
    pub(crate) fn last_forced(&self) -> Option<Instant> {
        self.lock().last_forced
    }

    pub(super) fn on_caps(&self, caps: &gst::CapsRef, session_id: &str) {
        let mut st = self.lock();
        // A `hand_over`'d chain is at NULL and this media is on its way out (a rebuild's old
        // tap): a caps event still in flight must not make it servable again (#1197 review).
        if st.handed_over {
            return;
        }
        if st.session_id.is_empty() {
            st.session_id = session_id.to_string();
        }
        let Some(mut config) = video_config(caps) else {
            if !st.warned_format {
                st.warned_format = true;
                tracing::warn!(
                    token = "webtransport-video-format-unsupported",
                    session_id = %session_id,
                    "WebTransport carries no video for these caps: {caps}"
                );
            }
            return;
        };
        if let Some(old) = &st.config {
            if (VideoConfig {
                config_id: old.config_id,
                ..config.clone()
            }) == **old
            {
                return;
            }
        }
        config.config_id = st.take_id();
        // A new configuration is a new encoder sequence, which holds no anchor.
        st.refs.forget();
        let fps = if config.fps > 0 {
            config.fps as u32
        } else {
            60
        };
        st.refs.every =
            (fps * ANCHOR_SPAN.as_millis() as u32 / 1000 / st.refs.k.max(1) as u32).max(1);
        let config = Arc::new(config);
        st.config = Some(config.clone());
        // Never send a delta across a change. The encoder normally restarts on a keyframe,
        // and the rung step forces one; `on_unit` asks only if a delta comes first.
        st.want_key = true;
        // A PyroWave client hears of the standard codec only when it is switched back to it.
        let sent = st
            .client
            .as_ref()
            .filter(|c| c.pyrowave.is_none())
            .map(|c| c.tx.try_send(Out::Config(config, None)));
        match (sent, st.client.as_mut()) {
            (Some(Err(mpsc::error::TrySendError::Full(_))), Some(client)) => client.resync = true,
            (Some(Err(mpsc::error::TrySendError::Closed(_))), _) => st.client = None,
            _ => {}
        }
    }

    /// A keyframe the parser flagged that cannot go out. True once there have been
    /// `UNUSABLE_KEYFRAMES` in a row: the client is let go with `Gone::Unusable`.
    fn refuse_keyframe(&self, st: &mut State) -> bool {
        st.refused_keyframes += 1;
        let codec = st.config.as_ref().map_or("", |c| c.codec);
        if !st.warned_keyframe {
            st.warned_keyframe = true;
            tracing::warn!(
                token = "webtransport-keyframe-refused",
                session_id = %st.session_id,
                codec,
                "a keyframe the encoder flagged is not one WebTransport can carry (H.265: no IRAP slice; AV1: no sequence header, or a malformed OBU)"
            );
        }
        if st.refused_keyframes < UNUSABLE_KEYFRAMES {
            return false;
        }
        tracing::error!(
            token = "webtransport-keyframe-unusable",
            session_id = %st.session_id,
            codec,
            refused = st.refused_keyframes,
            "no usable keyframe from the encoder; ending the WebTransport session so the client falls back"
        );
        if let Some(client) = st.client.take() {
            let _ = client.gone.set(Gone::Unusable);
        }
        true
    }

    fn on_unit(&self, buffer: &gst::BufferRef) {
        let flagged = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
        let mut st = self.lock();
        // The encoder mirror runs for every unit, sent or not: a key frame drops every anchor,
        // a recovery frame every anchor newer than its own (`gstrefrecovery.h`).
        let report = st.refs.take(buffer.pts());
        let answered = st.refs.asked.filter(|_| flagged);
        if flagged {
            st.refs.forget();
        }
        let recover_from = report.and_then(|r| r.recover_from).filter(|_| !flagged);
        let from_seq = recover_from.and_then(|from| {
            let anchors = &st.refs.anchors;
            anchors
                .iter()
                .find(|(_, p)| *p == from)
                .and_then(|(seq, _)| *seq)
        });
        if let Some(from) = recover_from {
            st.refs.anchors.retain(|(_, p)| *p <= from);
        }
        // openh264's second unit carries no PTS: it keeps the one before.
        let ts_90khz = buffer.pts().map_or(st.last_ts, |pts| {
            (pts.nseconds() as u128 * 90_000 / 1_000_000_000) as u32
        });
        st.last_ts = ts_90khz;
        // With a client attached a keyframe is the unit as it would be sent: flagged and, for
        // H.265 and AV1, holding a random access point. With none, the parser's flag is all
        // there is.
        // A PyroWave client is sent no standard unit, so its standard keyframes are not judged.
        let attached = st
            .config
            .clone()
            .filter(|_| st.client.as_ref().is_some_and(|c| c.pyrowave.is_none()));
        let map = attached.as_ref().and_then(|_| buffer.map_readable().ok());
        let wire = attached
            .as_ref()
            .zip(map.as_ref())
            .and_then(|(c, m)| wire_unit(c.codec, m, flagged));
        let keyframe = if attached.is_some() {
            wire.as_ref().is_some_and(|(_, key)| *key)
        } else {
            flagged
        };
        if keyframe {
            st.pending_key = false;
            st.refused_keyframes = 0;
        } else if flagged && attached.is_some() && self.refuse_keyframe(&mut st) {
            return;
        }
        let due = st.pending_key
            && st
                .last_forced
                .is_none_or(|at| at.elapsed() >= KEYFRAME_SPACING);
        if due {
            drop(st);
            self.keyframe();
            st = self.lock();
        }
        let (Some(config), Some(client)) = (st.config.clone(), st.client.as_ref()) else {
            return;
        };
        if client.pyrowave.is_some() {
            return;
        }
        let Some((data, _)) = wire else {
            // The client never gets this unit: the next one it is sent must not need it.
            st.want_key = true;
            return;
        };
        if st.want_key && !keyframe {
            // Only an attached client waiting on a keyframe asks for one, so the WebRTC
            // stream gets no IDR of ours at a caps change nobody here needs.
            drop(st);
            self.keyframe();
            return;
        }
        if st.client.as_ref().is_some_and(|c| c.resync) {
            let sent = st
                .client
                .as_ref()
                .map(|c| c.tx.try_send(Out::Config(config.clone(), c.resync_reason)));
            match sent {
                Some(Ok(())) => {
                    if let Some(client) = st.client.as_mut() {
                        client.resync = false;
                        client.resync_reason = None;
                    }
                }
                Some(Err(mpsc::error::TrySendError::Full(_))) => {
                    st.want_key = true;
                    drop(st);
                    self.keyframe();
                    return;
                }
                _ => {
                    st.client = None;
                    return;
                }
            }
        }
        if recover_from.is_some() && from_seq.is_none() {
            // Its anchor was never sent to this client, which may not hold it.
            st.want_key = true;
            drop(st);
            self.keyframe();
            return;
        }
        st.want_key = false;
        let discardable = st.non_ref
            && !keyframe
            && from_seq.is_none()
            && config.codec == "h264"
            && h264_discardable(&data);
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut unit = Unit {
            data: unit_bytes(data),
            keyframe,
            config_id: config.config_id,
            frame_seq: 0,
            ts_90khz,
            capture_us: now_us(),
            discardable,
            pyrowave: false,
            recovery: from_seq.is_some(),
            anchor: report.filter(|r| r.anchor).map(|r| r.pts),
            from: from_seq.or(answered),
        };
        #[cfg(test)]
        let eager = st.eager.then(|| {
            Self::number_locked(&mut st, &mut unit);
            (unit.frame_seq, unit.anchor)
        });
        let sent = st.client.as_ref().map(|c| c.tx.try_send(Out::Unit(unit)));
        match sent {
            Some(Ok(())) => {}
            Some(Err(mpsc::error::TrySendError::Full(_))) => {
                st.want_key = true;
                drop(st);
                self.keyframe();
                return;
            }
            Some(Err(mpsc::error::TrySendError::Closed(_))) => {
                st.client = None;
                return;
            }
            None => return,
        }
        st.refs.record(report);
        #[cfg(test)]
        if let Some((seq, Some(pts))) = eager {
            st.refs.number_anchor(pts, seq);
        }
        if from_seq.is_some() {
            st.refs.asked = None;
        }
        let refs = &mut st.refs;
        refs.since = if flagged { 0 } else { refs.since + 1 };
        let anchor = refs.k > 0 && refs.opted && refs.since >= refs.every;
        if anchor {
            refs.since = 0;
        }
        drop(st);
        if anchor {
            if let Some(pad) = self.encoder.upgrade().and_then(|e| e.static_pad("src")) {
                pad.send_event(ref_recovery::anchor_event());
            }
        }
    }

    /// An encoder report (`quasar-ref-frame`), serialized before its frame's buffer.
    fn on_ref_frame(&self, report: RefFrame) {
        let mut st = self.lock();
        // A parser holding a frame keeps at most one report waiting; this bounds a stray stream.
        if st.refs.reports.len() >= 16 {
            st.refs.reports.pop_front();
        }
        st.refs.reports.push_back(report);
    }

    /// The `decoded` of `client`'s latest `feedback` or `keyframe_request` (§Feedback); `None`
    /// when that message carried none.
    pub(crate) fn decoded(&self, client: u64, decoded: Option<u16>) {
        let mut st = self.lock();
        if st.client.as_ref().is_some_and(|c| c.id == client) {
            st.refs.opted |= decoded.is_some();
        }
    }

    /// `client`'s `keyframe_request {reason: "late"}` carrying `decoded`: the next frame codes
    /// from the newest anchor at or before it, or is a key frame when none is (§Loss recovery
    /// 6). A client no longer attached is ignored.
    pub(crate) fn repair(&self, client: u64, decoded: Option<u16>) {
        let (pick, log, session_id) = {
            let mut st = self.lock();
            if st.client.as_ref().is_none_or(|c| c.id != client) {
                return;
            }
            let refs = &mut st.refs;
            refs.opted |= decoded.is_some();
            let pick = decoded.and_then(|d| {
                let mut held = refs.anchors.iter().rev();
                held.find_map(|&(seq, pts)| {
                    seq.filter(|s| seq_at_or_before(*s, d)).map(|s| (s, pts))
                })
            });
            refs.asked = pick.map(|(seq, _)| seq);
            (pick, refs.k > 0 && refs.opted, st.session_id.clone())
        };
        let asked = pick.is_some_and(|(_, pts)| {
            let pad = self.encoder.upgrade().and_then(|e| e.static_pad("src"));
            pad.is_some_and(|p| p.send_event(ref_recovery::recover_event(pts)))
        });
        if asked {
            tracing::debug!(
                anchor = pick.map(|(seq, _)| seq),
                decoded,
                "WebTransport recovery asked of the encoder"
            );
            return;
        }
        if log {
            tracing::info!(
                token = "webtransport-ref-recovery",
                session_id = %session_id,
                outcome = "keyframe",
                decoded,
                held = ?pick,
                "WebTransport repair is a key frame: no held anchor at or before the client's \
                 decoded frame"
            );
        }
        self.keyframe();
    }
}

/// The encoder-output wall clock, Unix µs: `capture_us` (erratum quasar-protocol#29 item 13).
pub(super) fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

impl Media {
    #[cfg(test)]
    pub(crate) fn assume_non_ref(&self) {
        self.lock().non_ref = true;
    }

    /// The next `frame_seq`, for a unit the sender is about to send. Only a unit the client is
    /// sent takes a number: a skipped one would read as a loss to NACK (§Loss recovery), and a
    /// client never given any fragment of a numbered frame asks for a keyframe.
    /// False, and no number taken, when `client` no longer holds the session: a taken-over
    /// client's queued units would number a gap into its successor's.
    pub(crate) fn number(&self, unit: &mut Unit, client: u64) -> bool {
        let mut st = self.lock();
        if st.client.as_ref().is_none_or(|c| c.id != client) {
            return false;
        }
        Self::number_locked(&mut st, unit);
        true
    }

    fn number_locked(st: &mut State, unit: &mut Unit) {
        let frame_seq = st.frame_seq;
        st.frame_seq = frame_seq.wrapping_add(1);
        unit.frame_seq = frame_seq;
        if let Some(pts) = unit.anchor {
            st.refs.number_anchor(pts, frame_seq);
        }
        let bytes = unit.data.len();
        match (unit.from, unit.recovery) {
            (Some(anchor), true) => tracing::info!(
                token = "webtransport-ref-recovery",
                session_id = %st.session_id,
                outcome = "recover",
                frame_seq,
                anchor,
                bytes,
                "WebTransport recovery frame {frame_seq} from frame {anchor}, {bytes} bytes"
            ),
            (Some(anchor), false) => tracing::info!(
                token = "webtransport-ref-recovery",
                session_id = %st.session_id,
                outcome = "keyframe",
                frame_seq,
                anchor,
                bytes,
                "WebTransport recovery from frame {anchor} answered with key frame {frame_seq} \
                 (the encoder no longer held it)"
            ),
            (None, _) => {}
        }
    }

    /// One PyroWave frame off `pyrowaveenc`. A frame the client's queue has no room for is
    /// dropped: the next one repairs everything, so it needs no keyframe.
    pub(crate) fn on_pyrowave_frame(&self, buffer: &gst::BufferRef) {
        let mut st = self.lock();
        let Some(config) = st.client.as_ref().and_then(|c| c.pyrowave.clone()) else {
            return;
        };
        // If this is the last reference, its hooks are already cleared, so nothing heavy
        // drops under this lock.
        if let Some(m) = st.metrics.as_ref().and_then(std::sync::Weak::upgrade) {
            m.record_pyrowave_out();
        }
        let ts_90khz = buffer.pts().map_or(st.last_ts, |pts| {
            (pts.nseconds() as u128 * 90_000 / 1_000_000_000) as u32
        });
        let Ok(map) = buffer.map_readable() else {
            return;
        };
        let unit = Unit {
            data: Bytes::copy_from_slice(&map),
            keyframe: true,
            config_id: config.config_id,
            frame_seq: 0,
            ts_90khz,
            capture_us: now_us(),
            discardable: false,
            pyrowave: true,
            recovery: false,
            anchor: None,
            from: None,
        };
        let sent = st.client.as_ref().map(|c| c.tx.try_send(Out::Unit(unit)));
        if let Some(Err(mpsc::error::TrySendError::Closed(_))) = sent {
            st.client = None;
        }
    }
}

/// Read every access unit and configuration off `video` (the parser's src pad) into
/// `media`. A probe, so the graph is the WebRTC one, unchanged.
pub(crate) fn tap(video: &gst::Pad, media: &Arc<Media>, session_id: &str) {
    // Weak: an adoption's sender released on a live encode chain (amendment 106 (d)) takes
    // its probe with it once nothing holds its media.
    let (media, session_id) = (Arc::downgrade(media), session_id.to_string());
    video.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            let Some(media) = media.upgrade() else {
                return gst::PadProbeReturn::Remove;
            };
            match &info.data {
                Some(gst::PadProbeData::Buffer(buffer)) => media.on_unit(buffer),
                Some(gst::PadProbeData::Event(event)) => {
                    if let gst::EventView::Caps(caps) = event.view() {
                        media.on_caps(caps.caps(), &session_id);
                    } else if let Some(report) = ref_recovery::ref_frame(event) {
                        media.on_ref_frame(report);
                    }
                }
                _ => {}
            }
            gst::PadProbeReturn::Ok
        },
    );
}

/// The caps whose units are already the payload `EncodedVideoChunk` takes: H.264 `avc` and
/// H.265 `hvc1`/`hev1` with 4-byte lengths, and AV1 `obu-stream` temporal units.
fn video_config(caps: &gst::CapsRef) -> Option<VideoConfig> {
    let s = caps.structure(0)?;
    let codec_data = || {
        let buffer = s.get::<gst::Buffer>("codec_data").ok()?;
        let map = buffer.map_readable().ok()?;
        Some(map.to_vec())
    };
    let (codec, description) = match (s.name().as_str(), s.get::<&str>("stream-format").ok()?) {
        ("video/x-h264", "avc") => {
            let d = codec_data()?;
            // lengthSizeMinusOne in the avcC's fifth byte.
            (d.get(4).map(|b| b & 0x03) == Some(3)).then_some(("h264", d))?
        }
        ("video/x-h265", "hvc1" | "hev1") => {
            let d = codec_data()?;
            // lengthSizeMinusOne in the hvcC's 22nd byte.
            (d.get(21).map(|b| b & 0x03) == Some(3)).then_some(("h265", d))?
        }
        ("video/x-av1", "obu-stream") if s.get::<&str>("alignment").ok() == Some("tu") => {
            ("av1", codec_data().unwrap_or_default())
        }
        _ => return None,
    };
    let fps = s
        .get::<gst::Fraction>("framerate")
        .ok()
        .filter(|f| f.denom() > 0)
        .map_or(0, |f| (f.numer() + f.denom() / 2) / f.denom());
    Some(VideoConfig {
        config_id: 0,
        codec,
        description,
        width: s.get("width").ok()?,
        height: s.get("height").ok()?,
        fps,
        full_range: false,
    })
}

/// Maximum byte footprint of one shared datagram slab (`media::packetize`). Caps worst-case
/// retained memory if a single datagram outlives its frame, while collapsing ~185 per-datagram
/// allocations at 100 Mbps into 4 slab allocations.
pub(super) const SLAB_MAX_BYTES: usize = 64 * 1024;

/// Convert `wire_unit`'s payload into `Bytes` for `Unit`, moving owned buffers (AV1) without a
/// second full-frame copy.
pub(super) fn unit_bytes(data: Cow<'_, [u8]>) -> Bytes {
    match data {
        Cow::Owned(v) => Bytes::from(v),
        Cow::Borrowed(s) => Bytes::copy_from_slice(s),
    }
}

/// The `0x01` payload for one parser buffer and whether it is a keyframe. A unit is a
/// keyframe only if the parser said so and the bitstream agrees: a decoder started on
/// anything else fails ("a key frame is required"). H.264 trusts the parser. `None`: not a
/// unit the contract can carry.
pub(super) fn wire_unit<'a>(
    codec: &str,
    data: &'a [u8],
    flagged: bool,
) -> Option<(Cow<'a, [u8]>, bool)> {
    match codec {
        // IRAP NAL types, BLA_W_LP through RSV_IRAP_VCL23.
        "h265" => Some((
            data.into(),
            flagged && hevc_nal_types(data).any(|t| (16..=23).contains(&t)),
        )),
        "av1" => {
            let (payload, sequence_header) = av1_unit(data)?;
            Some((payload.into(), flagged && sequence_header))
        }
        _ => Some((data.into(), flagged)),
    }
}

/// Each NAL of a 4-byte length-prefixed access unit, up to the first that does not fit.
fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> + '_ {
    let mut rest = data;
    std::iter::from_fn(move || {
        let len = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let nal = rest
            .get(4..4usize.checked_add(len)?)
            .filter(|n| !n.is_empty())?;
        rest = &rest[4 + len..];
        Some(nal)
    })
}

/// The type of each NAL in a 4-byte length-prefixed H.265 access unit.
fn hevc_nal_types(data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    nal_units(data).map(|nal| (nal[0] >> 1) & 0x3f)
}

/// An H.264 access unit nothing is coded from: it has a slice (types 1 to 5) and every slice
/// has `nal_ref_idc` 0.
fn h264_discardable(data: &[u8]) -> bool {
    let mut slices = nal_units(data).filter(|nal| (1..=5).contains(&(nal[0] & 0x1f)));
    let first = slices.next();
    first.is_some_and(|nal| nal[0] & 0x60 == 0) && slices.all(|nal| nal[0] & 0x60 == 0)
}

/// A temporal unit without its temporal delimiters (the contract carries none), and whether
/// it holds a sequence header. `None` for an OBU without a size field or one past the end.
fn av1_unit(data: &[u8]) -> Option<(Vec<u8>, bool)> {
    let (mut out, mut sequence_header, mut at) = (Vec::with_capacity(data.len()), false, 0);
    while at < data.len() {
        let start = at;
        let header = data[at];
        if header & 0x02 == 0 {
            return None;
        }
        at += 1 + usize::from(header & 0x04 != 0);
        let mut size = 0usize;
        for i in 0..8 {
            let byte = *data.get(at)?;
            at += 1;
            size |= usize::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                break;
            }
            if i == 7 {
                return None;
            }
        }
        at = at.checked_add(size).filter(|&end| end <= data.len())?;
        match (header >> 3) & 0x0f {
            2 => {}
            kind => {
                sequence_header |= kind == 1;
                out.extend_from_slice(&data[start..at]);
            }
        }
    }
    (!out.is_empty()).then_some((out, sequence_header))
}

/// Split `unit` into `0x01` datagrams of at most `max` bytes, numbered from `*pkt_seq`.
/// Datagrams are backed by bounded slabs (`<= SLAB_MAX_BYTES` each, exact-sized with zero tail
/// slack) instead of allocating one `BytesMut` per datagram. A PyroWave frame is packed directly
/// into slabs by `pyrowave::pack_datagrams` for `config`'s size; returns `None` (leaving
/// `*pkt_seq` unchanged) when the frame cannot be sent (over 65 535 datagrams, or a frame the
/// packing refuses).
pub(crate) fn packetize(
    unit: &Unit,
    config: &VideoConfig,
    max: usize,
    pkt_seq: &mut u32,
) -> Option<Vec<Bytes>> {
    let room = max.saturating_sub(HEADER).max(1);
    if unit.pyrowave {
        let n = super::pyrowave::block_count(config.width as u32, config.height as u32);
        let flags = FLAG_KEYFRAME | FLAG_DISCARDABLE;
        return super::pyrowave::pack_datagrams(
            &unit.data,
            n,
            room,
            HEADER,
            SLAB_MAX_BYTES,
            |buf, index, count| {
                write_video_header(buf, unit, flags, *pkt_seq, index, count);
                *pkt_seq = pkt_seq.wrapping_add(1);
            },
        )
        .ok();
    }

    let flags = match (unit.keyframe, unit.recovery, unit.discardable) {
        (true, _, _) => FLAG_KEYFRAME,
        (false, true, _) => FLAG_RECOVERY,
        (false, false, true) => FLAG_DISCARDABLE,
        (false, false, false) => 0,
    };
    let total_frags = if unit.data.is_empty() {
        1
    } else {
        unit.data.len().div_ceil(room)
    };
    let count = u16::try_from(total_frags).ok()?;

    let full_dgram = HEADER + room;
    let per_slab = (SLAB_MAX_BYTES / full_dgram).max(1);
    let mut out = Vec::with_capacity(total_frags);
    if unit.data.is_empty() {
        let mut slab = BytesMut::with_capacity(HEADER);
        write_video_header(&mut slab, unit, flags, *pkt_seq, 0, 1);
        *pkt_seq = pkt_seq.wrapping_add(1);
        out.push(slab.freeze());
        return Some(out);
    }

    let mut frag_index = 0usize;
    let mut byte_offset = 0usize;
    while frag_index < total_frags {
        let batch_frags = (total_frags - frag_index).min(per_slab);
        let remaining = unit.data.len() - byte_offset;
        let batch_payload = remaining.min(batch_frags * room);
        let mut slab = BytesMut::with_capacity(batch_frags * HEADER + batch_payload);
        for _ in 0..batch_frags {
            let chunk_len = (unit.data.len() - byte_offset).min(room);
            write_video_header(&mut slab, unit, flags, *pkt_seq, frag_index as u16, count);
            slab.put_slice(&unit.data[byte_offset..byte_offset + chunk_len]);
            *pkt_seq = pkt_seq.wrapping_add(1);
            out.push(slab.split_to(HEADER + chunk_len).freeze());
            byte_offset += chunk_len;
            frag_index += 1;
        }
        debug_assert_eq!(slab.capacity(), 0);
    }
    Some(out)
}

#[inline]
fn write_video_header(
    d: &mut BytesMut,
    unit: &Unit,
    flags: u8,
    pkt_seq: u32,
    frag_index: u16,
    frag_count: u16,
) {
    d.put_u8(CHANNEL_VIDEO);
    d.put_u32_le(pkt_seq);
    d.put_u8(flags);
    d.put_u8(unit.config_id);
    d.put_u16_le(unit.frame_seq);
    d.put_u16_le(frag_index);
    d.put_u16_le(frag_count);
    d.put_u32_le(unit.ts_90khz);
    d.put_u64_le(unit.capture_us);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(len: usize) -> Unit {
        Unit {
            data: Bytes::from((0..len).map(|i| i as u8).collect::<Vec<_>>()),
            keyframe: true,
            config_id: 7,
            frame_seq: 0xfffe,
            ts_90khz: 0x0102_0304,
            capture_us: 0x1122_3344_5566_7788,
            discardable: false,
            pyrowave: false,
            recovery: false,
            anchor: None,
            from: None,
        }
    }

    fn cfg_for(u: &Unit) -> VideoConfig {
        VideoConfig {
            config_id: u.config_id,
            codec: "h264",
            description: Vec::new(),
            width: 320,
            height: 192,
            fps: 60,
            full_range: false,
        }
    }

    #[test]
    fn a_unit_splits_into_25_byte_headers_and_in_order_byte_ranges() {
        let u = unit(3000);
        let mut pkt_seq = u32::MAX;
        let dgrams = packetize(&u, &cfg_for(&u), MAX_DATAGRAM, &mut pkt_seq).unwrap();
        assert_eq!(dgrams.len(), 3, "1123 + 1123 + 754");
        assert_eq!(pkt_seq, 2, "one pkt_seq per datagram, wrapping");
        let mut joined = Vec::new();
        for (i, d) in dgrams.iter().enumerate() {
            assert!(d.len() <= MAX_DATAGRAM);
            assert_eq!(d[0], 0x01);
            assert_eq!(
                u32::from_le_bytes(d[1..5].try_into().unwrap()),
                u32::MAX.wrapping_add(i as u32)
            );
            assert_eq!(d[5], FLAG_KEYFRAME);
            assert_eq!(d[6], 7);
            assert_eq!(&d[7..9], &0xfffe_u16.to_le_bytes());
            assert_eq!(u16::from_le_bytes([d[9], d[10]]), i as u16);
            assert_eq!(u16::from_le_bytes([d[11], d[12]]), 3);
            assert_eq!(&d[13..17], &0x0102_0304_u32.to_le_bytes());
            assert_eq!(&d[17..25], &0x1122_3344_5566_7788_u64.to_le_bytes());
            joined.extend_from_slice(&d[HEADER..]);
        }
        assert_eq!(dgrams[0].len(), MAX_DATAGRAM);
        assert_eq!(joined, u.data);
    }

    #[test]
    fn a_unit_that_fits_is_one_fragment_and_a_delta_has_no_keyframe_flag() {
        let mut u = unit(MAX_DATAGRAM - HEADER);
        u.keyframe = false;
        let mut pkt_seq = 0;
        let dgrams = packetize(&u, &cfg_for(&u), 1400, &mut pkt_seq).unwrap();
        assert_eq!(dgrams.len(), 1);
        assert_eq!(dgrams[0][5], 0);
        assert_eq!(u16::from_le_bytes([dgrams[0][11], dgrams[0][12]]), 1);
    }

    #[test]
    fn caps_give_the_avcc_and_a_new_configuration_takes_the_next_id() {
        gst::init().unwrap();
        let caps = |w: i32, cd: &[u8]| {
            gst::Caps::builder("video/x-h264")
                .field("stream-format", "avc")
                .field("alignment", "au")
                .field("width", w)
                .field("height", 720)
                .field("framerate", gst::Fraction::new(60, 1))
                .field("codec_data", gst::Buffer::from_slice(cd.to_vec()))
                .build()
        };
        let avcc = [1u8, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0, 0];
        let media = Arc::new(Media {
            state: Mutex::default(),
            audio: Audio::new(audio::Plan::default()),
            input: crate::webtransport::tests::no_input(),
            hold: Mutex::default(),
            ownership: Arc::default(),
            encoder: glib::WeakRef::new(),
            rate: None,
        });
        media.on_caps(&caps(1280, &avcc), "s");
        let mut client = media
            .attach(false, Duration::ZERO)
            .expect("ready after caps");
        assert_eq!(client.config.config_id, 0);
        assert_eq!(client.config.description, avcc);
        assert_eq!((client.config.width, client.config.fps), (1280, 60));

        media.on_caps(&caps(1280, &avcc), "s");
        assert!(
            client.rx.try_recv().is_err(),
            "the same caps are no new config"
        );
        media.on_caps(&caps(960, &avcc), "s");
        let Ok(Out::Config(next, None)) = client.rx.try_recv() else {
            panic!("a resize is a new configuration");
        };
        assert_eq!((next.config_id, next.width), (1, 960));

        let byte_stream = gst::Caps::builder("video/x-h264")
            .field("stream-format", "byte-stream")
            .build();
        assert!(video_config(&byte_stream).is_none());
    }

    fn caps(width: i32) -> gst::Caps {
        gst::Caps::builder("video/x-h264")
            .field("stream-format", "avc")
            .field("width", width)
            .field("height", 720)
            .field("framerate", gst::Fraction::new(60, 1))
            .field(
                "codec_data",
                gst::Buffer::from_slice(vec![1u8, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0, 0]),
            )
            .build()
    }

    fn buffer(keyframe: bool) -> gst::Buffer {
        let mut b = gst::Buffer::from_slice(vec![0u8, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }]);
        if !keyframe {
            b.get_mut().unwrap().set_flags(gst::BufferFlags::DELTA_UNIT);
        }
        b
    }

    /// Media over a stand-in encoder whose src pad counts the keyframe requests it gets.
    fn counted() -> (
        Arc<Media>,
        gst::Element,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        gst::init().unwrap();
        let encoder = gst::ElementFactory::make("identity").build().unwrap();
        let forced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = forced.clone();
        encoder.static_pad("src").unwrap().add_probe(
            gst::PadProbeType::EVENT_UPSTREAM,
            move |_, _| {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                gst::PadProbeReturn::Ok
            },
        );
        // An element in NULL has inactive pads, which refuse every event.
        encoder.set_state(gst::State::Paused).unwrap();
        (
            Media::new(
                &encoder,
                crate::webtransport::tests::no_input(),
                Audio::new(audio::Plan::default()),
                None,
                Arc::default(),
            ),
            encoder,
            forced,
        )
    }

    fn units(rx: &mut mpsc::Receiver<Out>) -> Vec<(bool, u8)> {
        let mut out = Vec::new();
        while let Ok(o) = rx.try_recv() {
            out.push(match o {
                Out::Unit(u) => (u.keyframe, u.config_id),
                Out::Config(c, _) => (false, 100 + c.config_id),
            });
        }
        out
    }

    #[test]
    fn a_new_configuration_forces_a_keyframe_and_no_delta_crosses_it() {
        let (media, _encoder, forced) = counted();
        media.on_caps(&caps(1280), "s");
        let mut client = media.attach(false, Duration::ZERO).unwrap();
        media.on_unit(&buffer(true));
        media.on_unit(&buffer(false));
        assert_eq!(units(&mut client.rx), [(true, 0), (false, 0)]);

        std::thread::sleep(KEYFRAME_SPACING);
        let before = forced.load(std::sync::atomic::Ordering::SeqCst);
        media.on_caps(&caps(960), "s");
        media.on_unit(&buffer(false));
        assert_eq!(
            forced.load(std::sync::atomic::Ordering::SeqCst),
            before + 1,
            "a delta under the new configuration asks for the keyframe"
        );
        media.on_unit(&buffer(true));
        media.on_unit(&buffer(false));
        assert_eq!(
            units(&mut client.rx),
            [(false, 101), (true, 1), (false, 1)],
            "the hello_ack, then the keyframe; the delta in between is skipped"
        );
    }

    #[test]
    fn a_full_queue_at_a_configuration_change_resyncs_instead_of_dropping_the_client() {
        let (media, _encoder, _) = counted();
        media.on_caps(&caps(1280), "s");
        let mut client = media.attach(false, Duration::ZERO).unwrap();
        media.on_unit(&buffer(true));
        for _ in 1..CLIENT_QUEUE {
            media.on_unit(&buffer(false));
        }
        media.on_caps(&caps(960), "s");
        assert_eq!(
            units(&mut client.rx).len(),
            CLIENT_QUEUE,
            "the configuration did not fit"
        );
        media.on_unit(&buffer(false));
        media.on_unit(&buffer(true));
        assert_eq!(
            units(&mut client.rx),
            [(false, 101), (true, 1)],
            "the configuration goes ahead of the next keyframe"
        );
        assert!(client.gone.get().is_none(), "the client is still attached");
    }

    #[test]
    fn the_tap_takes_no_frame_seq_the_sender_numbers_the_units_it_sends() {
        let (media, _encoder, _) = counted();
        media.on_caps(&caps(1280), "s");
        let mut client = media.attach(false, Duration::ZERO).unwrap();
        media.on_unit(&buffer(false)); // before the first keyframe: skipped
        media.on_unit(&buffer(true));
        media.on_unit(&buffer(false));
        let mut units = Vec::new();
        while let Ok(Out::Unit(u)) = client.rx.try_recv() {
            units.push(u);
        }
        assert_eq!(
            units.iter().map(|u| u.frame_seq).collect::<Vec<_>>(),
            [0, 0],
            "the tap numbers nothing, so a unit the sender drops leaves no gap"
        );
        // The first is dropped late: the sender numbers only the second.
        assert!(media.number(&mut units[1], client.id));
        assert_eq!(
            units[1].frame_seq, 0,
            "no number was spent on the dropped unit"
        );
        assert!(media.number(&mut units[0], client.id));
        assert_eq!(units[0].frame_seq, 1);
    }

    /// Item 2 (#1656 r2): a taken-over client's loop drains what was queued for it, and takes no
    /// number from the counter its successor is numbered by.
    #[test]
    fn a_taken_over_clients_queued_units_take_no_number() {
        let (media, _encoder, _) = counted();
        media.on_caps(&caps(1280), "s");
        let mut a = media.attach(false, Duration::ZERO).unwrap();
        media.on_unit(&buffer(true));
        media.on_unit(&buffer(false));
        let mut b = media.attach(false, Duration::ZERO).unwrap();
        media.on_unit(&buffer(true));
        let mut queued = Vec::new();
        while let Ok(Out::Unit(u)) = a.rx.try_recv() {
            queued.push(u);
        }
        assert_eq!(queued.len(), 2);
        for u in &mut queued {
            assert!(!media.number(u, a.id), "the old client's unit is not sent");
        }
        let Ok(Out::Unit(mut first)) = b.rx.try_recv() else {
            panic!("the successor got its keyframe");
        };
        assert!(media.number(&mut first, b.id));
        assert_eq!(
            first.frame_seq, 0,
            "the successor's numbers start where they would"
        );
    }

    /// #1657 records an anchor in one place: under the number the client was sent, not the tap's.
    #[test]
    fn an_anchor_is_recorded_under_the_number_the_client_got_when_a_unit_was_dropped_before_it() {
        let (media, _encoder, events, mut client) = recovering(2);
        media.lock().eager = false;
        media.lock().non_ref = true;
        media.on_unit(&frame(0, true));
        report(&media, 1, true, None);
        media.on_unit(&frame(1, false));
        // A non-reference unit the sender drops late, between the anchor and the next.
        let mut dropped = gst::Buffer::from_slice(au(&[0x01]));
        {
            let b = dropped.get_mut().unwrap();
            b.set_flags(gst::BufferFlags::DELTA_UNIT);
            b.set_pts(pts(2));
        }
        media.on_unit(&dropped);
        media.on_unit(&frame(3, false));
        media.decoded(client.id, Some(0));
        let mut units = Vec::new();
        while let Ok(Out::Unit(u)) = client.rx.try_recv() {
            units.push(u);
        }
        assert_eq!(units.len(), 4);
        assert!(units[2].discardable && !units[1].discardable);
        // The sender numbers all but the dropped one: 0, 1, then the unit after it gets 2.
        for (i, u) in units.iter_mut().enumerate() {
            if i != 2 {
                assert!(media.number(u, client.id));
            }
        }
        assert_eq!(
            units.iter().map(|u| u.frame_seq).collect::<Vec<_>>(),
            [0, 1, 0, 2]
        );
        // Not yet in the client's decoded: nothing to recover from; at 2 the anchor (1) is.
        media.repair(client.id, Some(2));
        assert_eq!(
            taken(&events).last().map(String::as_str),
            Some("recover 1"),
            "the anchor sits at the number the client got"
        );
    }

    /// An access unit of length-prefixed NALs: SEI, then one slice whose header byte is `slice`.
    fn au(slices: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0, 0, 2, 0x06, 0x80];
        for s in slices {
            out.extend_from_slice(&[0, 0, 0, 2, *s, 0x88]);
        }
        out
    }

    #[test]
    fn an_h264_unit_is_discardable_only_when_every_slice_is_non_reference() {
        assert!(
            h264_discardable(&au(&[0x01])),
            "non-IDR slice, nal_ref_idc 0"
        );
        assert!(h264_discardable(&au(&[0x01, 0x01])), "two slices");
        assert!(!h264_discardable(&au(&[0x41])), "nal_ref_idc 2");
        assert!(!h264_discardable(&au(&[0x01, 0x41])), "one reference slice");
        assert!(!h264_discardable(&au(&[0x65])), "an IDR is a reference");
        assert!(!h264_discardable(&au(&[])), "no slice");
        assert!(!h264_discardable(&[0, 0, 0, 9, 1]), "a NAL past the end");
        assert!(!h264_discardable(&[]));
    }

    #[test]
    fn only_a_delta_unit_of_an_encoder_told_non_ref_p_is_flagged_discardable() {
        let non_ref = || {
            let mut b = gst::Buffer::from_slice(au(&[0x01]));
            b.get_mut().unwrap().set_flags(gst::BufferFlags::DELTA_UNIT);
            b
        };
        let flags = |on: bool| {
            let (media, _encoder, _) = counted();
            if on {
                media.assume_non_ref();
            }
            media.on_caps(&caps(1280), "s");
            let mut client = media.attach(false, Duration::ZERO).unwrap();
            media.on_unit(&buffer(true));
            media.on_unit(&non_ref());
            let mut got = Vec::new();
            while let Ok(Out::Unit(u)) = client.rx.try_recv() {
                got.push((u.keyframe, u.discardable));
            }
            got
        };
        assert_eq!(flags(true), [(true, false), (false, true)]);
        assert_eq!(
            flags(false),
            [(true, false), (false, false)],
            "knob off: output as before"
        );
    }

    /// A recovery frame is never discardable, whatever the encoder's `nal_ref_idc` says: the
    /// frames after it are coded from it.
    #[test]
    fn a_recovery_frame_is_never_discardable() {
        let (media, _encoder, _events, mut client) = recovering(2);
        media.lock().non_ref = true;
        media.on_unit(&frame(0, true));
        report(&media, 1, true, None);
        media.on_unit(&frame(1, false));
        media.decoded(client.id, Some(1));
        media.repair(client.id, Some(1));
        report(&media, 2, false, Some(1));
        let mut recovery = gst::Buffer::from_slice(au(&[0x01]));
        {
            let b = recovery.get_mut().unwrap();
            b.set_flags(gst::BufferFlags::DELTA_UNIT);
            b.set_pts(pts(2));
        }
        media.on_unit(&recovery);
        let mut last = None;
        while let Ok(Out::Unit(u)) = client.rx.try_recv() {
            last = Some(u);
        }
        let u = last.expect("the recovery frame was queued");
        assert!(u.recovery && !u.discardable);
    }

    /// PyroWave takes its number in the stream loop like every other unit: a unit tapped
    /// before a switch is numbered before a PyroWave frame tapped after it.
    #[test]
    fn a_pyrowave_frame_takes_no_number_at_the_tap() {
        let (media, _encoder, _) = granted();
        let mut client = media.attach(true, LAN).unwrap();
        media.on_pyrowave_frame(&pyro_frame());
        media.on_pyrowave_frame(&pyro_frame());
        let mut units = Vec::new();
        while let Ok(Out::Unit(u)) = client.rx.try_recv() {
            units.push(u);
        }
        assert_eq!(units.len(), 2);
        assert!(units.iter().all(|u| u.pyrowave && u.frame_seq == 0));
        assert_eq!(media.lock().frame_seq, 0, "the tap spent no number");
        for (i, u) in units.iter_mut().enumerate() {
            assert!(media.number(u, client.id));
            assert_eq!(usize::from(u.frame_seq), i);
        }
    }

    #[test]
    fn flags_take_keyframe_then_recovery_then_discardable() {
        let flags = |key, recovery, discardable| {
            let mut u = unit(10);
            (u.keyframe, u.recovery, u.discardable) = (key, recovery, discardable);
            let mut pkt_seq = 0;
            packetize(&u, &cfg_for(&u), MAX_DATAGRAM, &mut pkt_seq).unwrap()[0][5]
        };
        assert_eq!(flags(true, true, true), FLAG_KEYFRAME);
        assert_eq!(flags(false, true, true), FLAG_RECOVERY);
        assert_eq!(flags(false, false, true), FLAG_DISCARDABLE);
        assert_eq!(flags(false, false, false), 0);
    }

    #[test]
    fn a_discardable_unit_is_sent_flagged_and_not_keyframe() {
        let mut u = unit(100);
        u.keyframe = false;
        u.discardable = true;
        let mut pkt_seq = 0;
        let d = packetize(&u, &cfg_for(&u), MAX_DATAGRAM, &mut pkt_seq).unwrap();
        assert_eq!(d[0][5], FLAG_DISCARDABLE);
    }

    /// The encoder's pts of input frame `n` at 60 fps, past the 1000 h min-pts the H.264 and HEVC
    /// encoders add (`gstrefrecovery.h`): units are matched by what the reports carry.
    fn pts(n: u64) -> gst::ClockTime {
        gst::ClockTime::from_seconds(3_600_000) + gst::ClockTime::from_nseconds(n * 16_666_667)
    }

    fn frame(n: u64, keyframe: bool) -> gst::Buffer {
        let mut b = buffer(keyframe);
        b.get_mut().unwrap().set_pts(pts(n));
        b
    }

    /// A `quasar-ref-frame` report for frame `n`, as the encoder sends it before that frame.
    fn report(media: &Media, n: u64, anchor: bool, from: Option<u64>) {
        media.on_ref_frame(RefFrame {
            pts: pts(n),
            anchor,
            recover_from: from.map(pts),
        });
    }

    /// Media over a stand-in encoder that takes every recovery event, holding `k` anchors (one
    /// requested every `24 / k` units at 60 fps), with a client attached. `events` names each
    /// upstream event: `anchor`, `recover <n>` (the frame its pts names), `key`.
    #[allow(clippy::type_complexity)]
    fn recovering(k: usize) -> (Arc<Media>, Stop, Arc<Mutex<Vec<String>>>, Attached) {
        gst::init().unwrap();
        let encoder = gst::ElementFactory::make("identity").build().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        encoder.static_pad("src").unwrap().add_probe(
            gst::PadProbeType::EVENT_UPSTREAM,
            move |_, info| {
                let Some(gst::PadProbeData::Event(e)) = &info.data else {
                    return gst::PadProbeReturn::Ok;
                };
                let s = e.structure().unwrap();
                let name = match s.name().as_str() {
                    "quasar-ref-anchor" => "anchor".to_string(),
                    "quasar-ref-recover" => {
                        let at = s.get::<u64>("pts").unwrap() - pts(0).nseconds();
                        format!("recover {}", (at + 1) / 16_666_667)
                    }
                    "GstForceKeyUnit" => "key".to_string(),
                    other => other.to_string(),
                };
                seen.lock().unwrap().push(name);
                // As the patched encoder does: the event is its own (gst_ref_recovery_merge).
                gst::PadProbeReturn::Handled
            },
        );
        encoder.set_state(gst::State::Paused).unwrap();
        let media = Media::new(
            &encoder,
            crate::webtransport::tests::no_input(),
            Audio::new(audio::Plan::default()),
            None,
            Arc::default(),
        );
        media.lock().refs.k = k;
        media.lock().eager = true;
        media.on_caps(&caps(1280), "s");
        let client = media.attach(false, Duration::ZERO).unwrap();
        media.lock().last_forced = None;
        events.lock().unwrap().clear();
        (media, Stop(encoder), events, client)
    }

    /// The stand-in encoder, taken to NULL when the test ends.
    struct Stop(gst::Element);

    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = self.0.set_state(gst::State::Null);
        }
    }

    fn taken(events: &Mutex<Vec<String>>) -> Vec<String> {
        std::mem::take(&mut *events.lock().unwrap())
    }

    /// `(frame_seq, keyframe, recovery)` of each unit the client was sent.
    fn sent_units(rx: &mut mpsc::Receiver<Out>) -> Vec<(u16, bool, bool)> {
        let mut out = Vec::new();
        while let Ok(o) = rx.try_recv() {
            if let Out::Unit(u) = o {
                out.push((u.frame_seq, u.keyframe, u.recovery));
            }
        }
        out
    }

    /// Frames `from..to` through the tap, deltas, frame `n` taking frame_seq `n`.
    fn deltas(media: &Media, from: u64, to: u64) {
        for n in from..to {
            media.on_unit(&frame(n, false));
        }
    }

    // Rule 13, both sides' real order: the encoder's report precedes its buffer at the parser's
    // src pad; the client's `decoded` arrives in feedback after the frames it names, then the
    // late frame's keyframe_request carries it too; the encoder's answer is a report then a buffer.
    #[test]
    fn a_late_frame_is_repaired_from_the_newest_anchor_the_client_decoded() {
        let (media, _encoder, events, mut client) = recovering(2);
        media.on_unit(&frame(0, true));
        deltas(&media, 1, 13);
        assert!(
            taken(&events).is_empty(),
            "no anchor before the client sends decoded"
        );
        media.decoded(client.id, Some(12));
        deltas(&media, 13, 25);
        assert_eq!(
            taken(&events),
            ["anchor"],
            "one per 12 units at k=2, 60 fps"
        );
        report(&media, 25, true, None);
        media.on_unit(&frame(25, false));
        deltas(&media, 26, 30);
        media.decoded(client.id, Some(26)); // feedback
                                            // Frame 28 turned late at the client: its keyframe_request says it decoded 27.
        media.repair(client.id, Some(27));
        assert_eq!(
            taken(&events),
            ["anchor", "recover 25"],
            "an anchor asked at 25, 12 on"
        );
        report(&media, 30, false, Some(25));
        media.on_unit(&frame(30, false));
        let got = sent_units(&mut client.rx);
        assert_eq!(got.last(), Some(&(30, false, true)));
        assert_eq!(
            got.iter().filter(|u| u.2).count(),
            1,
            "only the recovery frame is flagged"
        );
    }

    #[test]
    fn a_recovery_frame_carries_flag_bit_3_and_a_keyframe_never_does() {
        let mut u = unit(10);
        u.keyframe = false;
        u.recovery = true;
        let mut pkt_seq = 0;
        let d = packetize(&u, &cfg_for(&u), MAX_DATAGRAM, &mut pkt_seq).unwrap();
        assert_eq!(d[0][5], FLAG_RECOVERY);
        u.keyframe = true;
        let d = packetize(&u, &cfg_for(&u), MAX_DATAGRAM, &mut pkt_seq).unwrap();
        assert_eq!(d[0][5], FLAG_KEYFRAME);
    }

    #[test]
    fn an_anchor_past_the_clients_decoded_is_not_used_and_a_recovery_forgets_newer_ones() {
        let (media, _encoder, events, client) = recovering(2);
        let id = client.id;
        media.on_unit(&frame(0, true));
        media.decoded(id, Some(0));
        for (from, a) in [(1, 10), (11, 20)] {
            deltas(&media, from, a);
            report(&media, a, true, None);
            media.on_unit(&frame(a, false));
        }
        deltas(&media, 21, 24);
        media.repair(id, Some(15));
        assert_eq!(
            taken(&events).last().map(String::as_str),
            Some("recover 10")
        );
        report(&media, 24, false, Some(10));
        media.on_unit(&frame(24, false));
        // The encoder forgot 20 at 24: a client that decoded past 20 still recovers from 10.
        deltas(&media, 25, 30);
        media.repair(id, Some(29));
        assert_eq!(
            taken(&events).last().map(String::as_str),
            Some("recover 10")
        );
    }

    #[test]
    fn a_repair_is_a_key_frame_with_no_decoded_no_anchor_before_it_or_after_a_key_frame() {
        let (media, _encoder, events, client) = recovering(2);
        let key = |decoded| {
            std::thread::sleep(KEYFRAME_SPACING);
            media.repair(client.id, decoded);
            taken(&events)
        };
        media.on_unit(&frame(0, true));
        report(&media, 1, true, None);
        media.on_unit(&frame(1, false));
        assert_eq!(key(None), ["key"], "an old client sends no decoded");
        assert_eq!(key(Some(1)), ["recover 1"]);
        assert_eq!(
            key(Some(0)),
            ["key"],
            "the anchor is past what the client decoded"
        );
        media.on_unit(&frame(2, true));
        assert_eq!(key(Some(2)), ["key"], "a key frame dropped every anchor");
    }

    #[test]
    fn the_encoder_answering_with_a_key_frame_or_a_fourth_anchor_drops_what_it_no_longer_holds() {
        let (media, _encoder, events, mut client) = recovering(2);
        media.on_unit(&frame(0, true));
        media.decoded(client.id, Some(0));
        for a in [1, 2, 3] {
            report(&media, a, true, None);
            media.on_unit(&frame(a, false));
        }
        media.repair(client.id, Some(1));
        assert_eq!(taken(&events), ["key"], "anchor 1 was evicted by 3 at k=2");
        media.repair(client.id, Some(3));
        assert_eq!(taken(&events), ["recover 3"]);
        // It held none (as NVENC H.264 may drop one early): a key frame, and nothing is left.
        media.on_unit(&frame(4, true));
        std::thread::sleep(KEYFRAME_SPACING);
        media.repair(client.id, Some(4));
        assert_eq!(taken(&events), ["key"]);
        assert_eq!(sent_units(&mut client.rx).last(), Some(&(4, true, false)));
    }

    #[test]
    fn a_recovery_from_an_anchor_this_client_was_never_sent_is_not_sent_and_asks_a_key_frame() {
        let (media, _encoder, events, mut client) = recovering(2);
        media.on_unit(&frame(0, true));
        media.decoded(client.id, Some(0));
        report(&media, 1, false, Some(0));
        media.on_unit(&frame(1, false));
        media.on_unit(&frame(2, false));
        assert_eq!(taken(&events), ["key"]);
        assert_eq!(sent_units(&mut client.rx), [(0, true, false)]);
    }

    #[test]
    fn decoded_from_a_displaced_client_or_out_of_range_is_ignored() {
        let (media, _encoder, events, client) = recovering(2);
        media.on_unit(&frame(0, true));
        report(&media, 1, true, None);
        media.on_unit(&frame(1, false));
        media.repair(client.id + 1, Some(1));
        assert!(
            taken(&events).is_empty(),
            "a displaced client's request asks nothing"
        );
        media.repair(client.id, Some(1));
        assert_eq!(taken(&events), ["recover 1"]);
        assert_eq!(
            crate::webtransport::decoded_of(&serde_json::json!({"decoded": 70_000})),
            None
        );
        assert_eq!(
            crate::webtransport::decoded_of(&serde_json::json!({"decoded": 65_535})),
            Some(65_535)
        );
    }

    #[test]
    fn with_the_switch_off_no_anchor_is_held_or_asked_and_every_repair_is_a_key_frame() {
        let (media, _encoder, events, mut client) = recovering(0);
        media.on_unit(&frame(0, true));
        media.decoded(client.id, Some(0));
        deltas(&media, 1, 40);
        report(&media, 40, true, None);
        media.on_unit(&frame(40, false));
        media.repair(client.id, Some(40));
        assert_eq!(taken(&events), ["key"]);
        report(&media, 41, false, Some(40));
        media.on_unit(&frame(41, false));
        assert!(sent_units(&mut client.rx).iter().all(|u| !u.2));
    }

    #[test]
    fn a_key_frame_forgets_held_reports_and_an_asked_recovery() {
        let mut refs = Refs {
            k: 2,
            asked: Some(3),
            ..Refs::default()
        };
        refs.reports.push_back(RefFrame {
            pts: pts(9),
            anchor: true,
            recover_from: None,
        });
        refs.record(Some(RefFrame {
            pts: pts(3),
            anchor: true,
            recover_from: None,
        }));
        refs.forget();
        assert!(refs.reports.is_empty() && refs.anchors.is_empty() && refs.asked.is_none());
    }

    #[test]
    fn an_anchor_at_or_before_decoded_is_found_across_the_frame_seq_wrap() {
        assert!(seq_at_or_before(65_534, 1));
        assert!(seq_at_or_before(1, 1));
        assert!(!seq_at_or_before(1, 65_534));
        let (media, _encoder, events, client) = recovering(2);
        media.lock().frame_seq = 65_534;
        media.on_unit(&frame(0, true)); // frame_seq 65534
        report(&media, 1, true, None);
        media.on_unit(&frame(1, false)); // the anchor, 65535
        deltas(&media, 2, 4); // 0, 1
        media.repair(client.id, Some(1));
        assert_eq!(taken(&events), ["recover 1"]);
    }

    #[test]
    fn keyframe_requests_closer_than_the_spacing_are_one() {
        let (media, _encoder, forced) = counted();
        for _ in 0..10 {
            media.keyframe();
        }
        assert_eq!(forced.load(std::sync::atomic::Ordering::SeqCst), 1);
        std::thread::sleep(KEYFRAME_SPACING);
        media.keyframe();
        assert_eq!(forced.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn no_client_attaches_after_the_session_ended() {
        let (media, _encoder, _) = counted();
        media.on_caps(&caps(1280), "s");
        let first = media.attach(false, Duration::ZERO).unwrap();
        media.end();
        assert_eq!(first.gone.get(), Some(&Gone::SessionEnded));
        assert!(
            media.attach(false, Duration::ZERO).is_err(),
            "a hello racing the end gets nothing"
        );
    }

    /// #1569: the FEC attach publish refuses a client the session no longer has, under the
    /// same lock `attach` replaces it under. Client A's check passes while it is current;
    /// the successor's takeover, `hello_ack` and attach publish then all land before A's
    /// attach publish, and A's late publish must not overwrite the successor's telemetry.
    #[test]
    fn a_displaced_clients_fec_attach_publish_is_refused_after_the_successors() {
        gst::init().unwrap();
        let published = Arc::new(Mutex::new(Vec::new()));
        let log = published.clone();
        let rate = crate::webtransport::Rate {
            measured: Box::new(|_| false),
            ceiling_kbps: 8000.0,
            floor_kbps: Box::new(|| 4000.0),
            setpoint_kbps: Box::new(|| 0.0),
            capacity: crate::session::settings::WtCapacity::V2,
            audio_pacing: true,
            keyed: false,
            retargets: true,
            start: Box::new(|| {}),
            owns: Box::new(|| false),
            displaced: Box::new(|| {}),
            observe: Box::new(|_, _, _| false),
            held: Box::new(|_| false),
            fec: Box::new(move |event| {
                if let crate::webtransport::FecEvent::Attached { client, fec } = event {
                    log.lock().unwrap().push((client, fec));
                }
            }),
        };
        let encoder = gst::ElementFactory::make("identity").build().unwrap();
        let media = Media::new(
            &encoder,
            crate::webtransport::tests::no_input(),
            Audio::new(audio::Plan::default()),
            Some(rate),
            Arc::default(),
        );
        media.on_caps(&caps(1280), "s");
        let a = media.attach(false, Duration::ZERO).unwrap();
        // A's check passes while it is still the session's client: its attach publishes.
        media.fec_attach(a.id, true);
        // The successor's takeover (a new attach), its `hello_ack` (the new client is current)
        // and its attach publish land, then A's attach publish reaches us late.
        let b = media.attach(false, Duration::ZERO).unwrap();
        assert_eq!(a.gone.get(), Some(&Gone::TakenOver));
        media.fec_attach(b.id, true);
        media.fec_attach(a.id, true);
        assert_eq!(
            *published.lock().unwrap(),
            [(a.id, true), (b.id, true)],
            "A's stale attach published after B's and overwrote the successor's telemetry"
        );
    }

    #[test]
    fn a_keyframe_request_coalesced_into_a_pli_is_sent_once_the_spacing_passes() {
        let (media, _encoder, forced) = counted();
        media.on_caps(&caps(1280), "s");
        let _client = media.attach(false, Duration::ZERO).unwrap();
        let count = || forced.load(std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(KEYFRAME_SPACING);
        media.keyframe(); // the PLI
        let after_pli = count();
        std::thread::sleep(Duration::from_millis(50));
        let changed = Instant::now();
        media.on_caps(&caps(960), "s");
        assert_eq!(count(), after_pli, "coalesced into the PLI's keyframe");
        while count() == after_pli {
            assert!(
                changed.elapsed() < Duration::from_millis(400),
                "the coalesced request was never sent: the stream would stall on want_key"
            );
            std::thread::sleep(Duration::from_millis(16));
            media.on_unit(&buffer(false));
        }
        assert!(changed.elapsed() < KEYFRAME_SPACING + Duration::from_millis(60));
    }

    #[test]
    fn a_caps_change_with_no_client_forces_no_keyframe_and_a_keyframe_clears_a_pending_one() {
        let (media, _encoder, forced) = counted();
        let count = || forced.load(std::sync::atomic::Ordering::SeqCst);
        media.on_caps(&caps(1280), "s");
        media.on_caps(&caps(960), "s");
        media.on_unit(&buffer(false));
        media.on_unit(&buffer(false));
        assert_eq!(count(), 0, "nothing of ours reaches the WebRTC stream");

        let _client = media.attach(false, Duration::ZERO).unwrap();
        assert_eq!(count(), 1, "the attach asks once");
        media.keyframe();
        assert!(media.lock().pending_key, "coalesced");
        media.on_unit(&buffer(true));
        assert!(
            !media.lock().pending_key,
            "the keyframe that went by satisfies it"
        );
        std::thread::sleep(KEYFRAME_SPACING);
        media.on_unit(&buffer(false));
        assert_eq!(count(), 1, "no stale request after the keyframe");
    }
    use crate::webtransport::tests::streams;

    #[test]
    fn h265_and_av1_caps_give_their_description_and_other_formats_are_refused() {
        gst::init().unwrap();
        let hevc = video_config(&streams::hevc_caps(640)).expect("hvc1 with an hvcC");
        assert_eq!(
            (hevc.codec, hevc.description.len(), hevc.fps),
            ("h265", 23, 30)
        );
        let av1 = video_config(&streams::av1_caps(640)).expect("obu-stream temporal units");
        assert_eq!(
            (av1.codec, av1.description.as_slice()),
            ("av1", &[0x81, 0x08, 0x0c, 0][..])
        );

        let with = |name: &str, field: &str, value: &str| {
            let mut c = if name == "video/x-h265" {
                streams::hevc_caps(640)
            } else {
                streams::av1_caps(640)
            };
            c.make_mut().structure_mut(0).unwrap().set(field, value);
            c
        };
        assert!(video_config(&with("video/x-h265", "stream-format", "byte-stream")).is_none());
        assert!(video_config(&with("video/x-av1", "stream-format", "annexb")).is_none());
        assert!(video_config(&with("video/x-av1", "alignment", "obu")).is_none());
        let mut short = streams::hevc_caps(640);
        short.make_mut().structure_mut(0).unwrap().set(
            "codec_data",
            gst::Buffer::from_slice(vec![
                1u8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 93, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01,
            ]),
        );
        assert!(
            video_config(&short).is_none(),
            "2-byte NAL lengths cannot be sent as is"
        );
        let mut no_description = streams::av1_caps(640);
        no_description
            .make_mut()
            .structure_mut(0)
            .unwrap()
            .remove_field("codec_data");
        assert!(
            video_config(&no_description).is_some_and(|c| c.description.is_empty()),
            "av1C is optional for AV1"
        );
    }

    #[test]
    fn an_h265_unit_is_a_keyframe_only_with_an_irap_slice_the_parser_flagged() {
        for (irap, name) in [
            (16, "BLA_W_LP"),
            (19, "IDR_W_RADL"),
            (20, "IDR_N_LP"),
            (21, "CRA"),
            (23, "RSV_IRAP_VCL23"),
        ] {
            let au = streams::hevc_au(Some(irap), 50);
            let (data, key) = wire_unit("h265", &au, true).unwrap();
            assert!(key, "{name} starts a decoder");
            assert_eq!(&*data, &au[..], "the payload goes out as it is");
            assert!(
                !wire_unit("h265", &au, false).unwrap().1,
                "{name} the parser called a delta"
            );
        }
        let trail = streams::hevc_au(None, 50);
        assert!(
            !wire_unit("h265", &trail, true).unwrap().1,
            "TRAIL_R flagged as a keyframe is a delta"
        );
        // Parameter sets alone are not a random access point.
        let mut ps = streams::hevc_au(Some(19), 50);
        ps.truncate(ps.len() - 52 - 4);
        assert!(
            !wire_unit("h265", &ps, true).unwrap().1,
            "VPS, SPS and PPS without a slice"
        );
        // A length past the end ends the scan instead of reading on.
        let mut cut = streams::hevc_au(Some(19), 50);
        cut.truncate(cut.len() - 1);
        assert!(!wire_unit("h265", &cut, true).unwrap().1);
    }

    #[test]
    fn an_av1_unit_loses_its_temporal_delimiter_and_is_a_keyframe_with_a_sequence_header() {
        let key = streams::av1_tu(true, 50);
        let (data, is_key) = wire_unit("av1", &key, true).unwrap();
        assert!(is_key);
        assert_eq!(streams::obu_types(&data), [1, 6], "the delimiter is gone");
        assert!(
            !wire_unit("av1", &key, false).unwrap().1,
            "the parser called it a delta"
        );

        let delta = streams::av1_tu(false, 50);
        let (data, is_key) = wire_unit("av1", &delta, true).unwrap();
        assert!(
            !is_key,
            "a frame without a sequence header cannot start a decoder"
        );
        assert_eq!(streams::obu_types(&data), [6]);

        assert!(
            wire_unit("av1", &[0x10, 0x00], true).is_none(),
            "no size field"
        );
        assert!(
            wire_unit("av1", &[0x32, 0x09, 0x55], true).is_none(),
            "an OBU past the end"
        );
        assert!(
            wire_unit("av1", &[0x12, 0x00], true).is_none(),
            "a delimiter alone is no unit"
        );
        let extended = [0x12u8, 0x00, 0x0e, 0x00, 0x01, 0x55];
        assert_eq!(
            av1_unit(&extended),
            Some((vec![0x0e, 0x00, 0x01, 0x55], true)),
            "an extension byte moves the size field"
        );
    }

    #[test]
    fn h265_units_reach_a_client_under_the_configuration_with_their_flags() {
        gst::init().unwrap();
        let media = Arc::new(Media {
            state: Mutex::default(),
            audio: Audio::new(audio::Plan::default()),
            input: crate::webtransport::tests::no_input(),
            hold: Mutex::default(),
            ownership: Arc::default(),
            encoder: glib::WeakRef::new(),
            rate: None,
        });
        media.on_caps(&streams::hevc_caps(640), "s");
        let mut client = media.attach(false, Duration::ZERO).unwrap();
        let unit = |au: Vec<u8>, key: bool| {
            let mut b = gst::Buffer::from_slice(au);
            if !key {
                b.get_mut().unwrap().set_flags(gst::BufferFlags::DELTA_UNIT);
            }
            b
        };
        media.on_unit(&unit(streams::hevc_au(None, 20), false));
        media.on_unit(&unit(streams::hevc_au(Some(19), 20), true));
        media.on_unit(&unit(streams::hevc_au(None, 20), false));
        assert_eq!(
            units(&mut client.rx),
            [(true, 0), (false, 0)],
            "the delta before the first keyframe is skipped"
        );
    }
    /// Starts `description` (an appsrc named `src` into a parser named `parse`, behind the
    /// payloader the session's pipeline has) with a tap on the parser's src pad, and pushes
    /// `first` until the parser has put out caps. `None` where the image lacks an element.
    fn through_real_parser(
        description: &str,
        first: &[u8],
    ) -> Option<(Attached, gstreamer_app::AppSrc, gst::Pipeline, Arc<Media>)> {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(description)
            .map_err(|e| crate::session::pipeline::live_skip(&e.to_string()))
            .ok()?
            .downcast::<gst::Pipeline>()
            .unwrap();
        let parse = pipeline.by_name("parse").unwrap();
        let media = Media::new(
            &parse,
            crate::webtransport::tests::no_input(),
            Audio::new(audio::Plan::default()),
            None,
            Arc::default(),
        );
        tap(&parse.static_pad("src").unwrap(), &media, "s");
        pipeline.set_state(gst::State::Playing).unwrap();
        let src = pipeline
            .by_name("src")
            .unwrap()
            .downcast::<gstreamer_app::AppSrc>()
            .unwrap();
        push(&src, first, 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !media.ready() {
            assert!(Instant::now() < deadline, "no caps came out of the parser");
            std::thread::sleep(Duration::from_millis(20));
        }
        // The media lives as long as the caller holds it: the tap's probe holds it weakly.
        Some((
            media.attach(false, Duration::ZERO).unwrap(),
            src,
            pipeline,
            media,
        ))
    }

    /// No flags: the parser decides which units are deltas.
    fn push(src: &gstreamer_app::AppSrc, au: &[u8], n: u64) {
        let mut b = gst::Buffer::from_slice(au.to_vec());
        b.get_mut()
            .unwrap()
            .set_pts(gst::ClockTime::from_mseconds(33 * n));
        src.push_buffer(b).unwrap();
    }

    #[test]
    fn a_real_h265parse_hands_the_tap_hvc1_with_four_byte_lengths_and_irap_keyframes() {
        let key = streams::hevc_byte_stream(true, 0);
        let Some((mut client, src, pipeline, _media)) = through_real_parser(
            "appsrc name=src format=time caps=video/x-h265,stream-format=byte-stream,alignment=au \
             ! h265parse name=parse ! rtph265pay pt=96 ! fakesink sync=false",
            &key,
        ) else {
            return;
        };
        // The client attached after the first unit: it waits for the next keyframe.
        push(&src, &streams::hevc_byte_stream(false, 1), 1);
        push(&src, &key, 2);
        push(&src, &streams::hevc_byte_stream(false, 3), 3);
        let config = client.config.clone();
        assert_eq!(
            (config.codec, config.width, config.height),
            ("h265", 64, 64)
        );
        assert_eq!(config.description[0], 1, "an hvcC record");
        assert_eq!(config.description[21] & 3, 3, "4-byte NAL lengths");
        assert_eq!(config.description[12], 93, "the SPS level reaches the hvcC");

        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while seen.len() < 2 && Instant::now() < deadline {
            match client.rx.try_recv() {
                Ok(Out::Unit(u)) => seen.push(u),
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        pipeline.set_state(gst::State::Null).unwrap();
        assert_eq!(
            seen.len(),
            2,
            "the keyframe and the trail unit that followed it"
        );
        assert!(seen[0].keyframe && !seen[1].keyframe);
        let types = streams::hevc_types(&seen[0].data);
        assert!(types.contains(&19), "the IDR slice: {types:?}");
        assert!(
            streams::hevc_types(&seen[1].data).contains(&1),
            "the trail slice"
        );
    }
    #[test]
    fn a_real_av1parse_hands_the_tap_obu_temporal_units_and_sequence_header_keyframes() {
        let key = streams::av1_key_tu();
        let Some((mut client, src, pipeline, _media)) = through_real_parser(
            "appsrc name=src format=time caps=video/x-av1,stream-format=obu-stream,alignment=tu,parsed=true \
             ! av1parse name=parse ! video/x-av1,parsed=true,stream-format=obu-stream,alignment=tu \
             ! fakesink sync=false",
            &key,
        ) else {
            return;
        };
        let config = client.config.clone();
        assert_eq!((config.codec, config.width, config.height), ("av1", 64, 64));
        assert!(
            config.description.is_empty() || config.description[0] == 0x81,
            "av1parse gives no av1C or a real one: {:02x?}",
            config.description
        );
        push(&src, &key, 1);
        let mut unit = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while unit.is_none() && Instant::now() < deadline {
            match client.rx.try_recv() {
                Ok(Out::Unit(u)) => unit = Some(u),
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        pipeline.set_state(gst::State::Null).unwrap();
        let unit = unit.expect("a unit after the client attached");
        assert!(unit.keyframe);
        let types = streams::obu_types(&unit.data);
        assert!(types.contains(&1) && !types.contains(&2), "{types:?}");
    }
    fn av1_unit_buffer(sequence_header: bool, flagged_key: bool) -> gst::Buffer {
        let mut b = gst::Buffer::from_slice(streams::av1_tu(sequence_header, 20));
        if !flagged_key {
            b.get_mut().unwrap().set_flags(gst::BufferFlags::DELTA_UNIT);
        }
        b
    }

    fn bare_media() -> Arc<Media> {
        gst::init().unwrap();
        Arc::new(Media {
            state: Mutex::default(),
            audio: Audio::new(audio::Plan::default()),
            input: crate::webtransport::tests::no_input(),
            hold: Mutex::default(),
            ownership: Arc::default(),
            encoder: glib::WeakRef::new(),
            rate: None,
        })
    }

    #[test]
    fn keyframes_the_transport_cannot_carry_end_the_client_after_about_two_seconds() {
        let media = bare_media();
        media.on_caps(&streams::av1_caps(640), "s");
        let mut client = media.attach(false, Duration::ZERO).unwrap();
        // Flagged as keyframes by the parser, with no sequence header in them.
        let refused = |n| {
            for _ in 0..n {
                media.on_unit(&av1_unit_buffer(false, true));
            }
        };
        refused(UNUSABLE_KEYFRAMES - 1);
        assert!(
            media.attached() && client.gone.get().is_none(),
            "one short of the limit"
        );

        media.on_unit(&av1_unit_buffer(true, true));
        assert_eq!(
            units(&mut client.rx),
            [(true, 0)],
            "a usable keyframe goes out"
        );
        refused(UNUSABLE_KEYFRAMES - 1);
        assert!(media.attached(), "a keyframe that went out reset the count");

        refused(1);
        assert_eq!(client.gone.get(), Some(&Gone::Unusable));
        assert!(!media.attached(), "the client is let go, not left black");
        // What was queued before (the refused ones went out as deltas) drains, then the queue ends.
        while let Ok(out) = client.rx.try_recv() {
            assert!(matches!(out, Out::Unit(ref u) if !u.keyframe));
        }
        assert!(matches!(
            client.rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn a_coalesced_keyframe_request_stays_until_a_keyframe_actually_goes_out() {
        let (media, _encoder, _forced) = counted();
        media.on_caps(&streams::av1_caps(640), "s");
        let _client = media.attach(false, Duration::ZERO).unwrap();
        // Past the attach's wait for a keyframe, so a refused unit asks for nothing itself.
        media.on_unit(&av1_unit_buffer(true, true));
        assert!(!media.lock().want_key);
        media.keyframe();
        assert!(media.lock().pending_key, "coalesced into the attach's");
        media.on_unit(&av1_unit_buffer(false, true));
        assert!(
            media.lock().pending_key,
            "a unit refused as a keyframe satisfies nothing"
        );
        media.on_unit(&av1_unit_buffer(true, true));
        assert!(!media.lock().pending_key);
    }

    const GRANT: PyroWaveGrant = PyroWaveGrant {
        wanted: true,
        target_kbps: 200_000,
        floor_kbps: 100_000,
        max_rtt_ms: 5,
    };
    const LAN: Duration = Duration::from_millis(1);

    /// Counted media with a standard configuration and a PyroWave grant at 320x192@60.
    fn granted() -> (
        Arc<Media>,
        gst::Element,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (media, encoder, forced) = counted();
        media.on_caps(&caps(1280), "s");
        media.grant_pyrowave(GRANT, (320, 192, 60), true);
        (media, encoder, forced)
    }

    fn pyro_frame() -> gst::Buffer {
        gst::Buffer::from_slice(super::super::pyrowave::tests::frame(320, 192, &[(0, 4)]))
    }

    fn sent(rx: &mut mpsc::Receiver<Out>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(o) = rx.try_recv() {
            out.push(match o {
                Out::Unit(u) => format!(
                    "unit {} {}{}",
                    u.config_id,
                    if u.pyrowave { "pyrowave" } else { "std" },
                    if u.keyframe { " key" } else { "" }
                ),
                Out::Config(c, r) => {
                    format!("config {} {} {}", c.config_id, c.codec, r.unwrap_or("-"))
                }
            });
        }
        out
    }

    #[test]
    fn a_wanted_session_starts_its_offering_client_in_pyrowave() {
        let (media, _encoder, forced) = granted();
        let mut client = media.attach(true, LAN).unwrap();
        assert_eq!(client.config.codec, "pyrowave");
        assert_eq!(
            client.config.config_id, 1,
            "the standard configuration took 0"
        );
        assert_eq!(client.reason, Some("launch"));
        assert_eq!(
            client.config.description,
            super::super::pyrowave::pwv1_header(320, 192, 60, false)
        );
        assert!(media.pyrowave_active());
        assert_eq!(
            forced.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "every PyroWave frame is a keyframe"
        );

        media.on_unit(&buffer(true));
        media.on_pyrowave_frame(&pyro_frame());
        media.on_caps(&caps(960), "s");
        assert_eq!(
            sent(&mut client.rx),
            ["unit 1 pyrowave key"],
            "no standard unit or configuration reaches a PyroWave client"
        );
    }

    /// #1299: the client's `hello` comes while the session is `starting` (it retries from
    /// the launch on), ahead of the runner's `running` report.
    #[test]
    fn a_switch_at_a_hello_before_running_is_reported_once_the_session_runs() {
        let (media, _encoder, _) = granted();
        let _client = media.attach(true, LAN).unwrap();
        assert!(media.take_switched(false).is_empty(), "not before running");
        let switched = media.take_switched(true);
        assert_eq!(
            switched,
            [serde_json::json!({
                "from": null, "to": "pyrowave", "reason": "launch",
                "config_id": 1, "target_kbps": GRANT.target_kbps,
            })]
        );
        assert!(media.take_switched(true).is_empty(), "reported once");
    }

    /// #1299: a switch is queued, and `on_pyrowave` set, under the guard of the change it
    /// reports. `attach` (a hello) and `switch_off` (a fallback or an encoder error) race on
    /// different threads; a switch queued after the guard was released could report the
    /// opposite order to the changes. An observer takes the guard between the two and sees a
    /// PyroWave client that `on_pyrowave` denies.
    #[test]
    fn a_pyrowave_client_is_never_visible_before_its_switch_is_recorded() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (media, _encoder, _) = granted();
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..20_000 {
                    media.grant_pyrowave(GRANT, (320, 192, 60), true);
                    if let Ok(a) = media.attach(true, LAN) {
                        media.detach(a.id);
                    }
                }
                done.store(true, Ordering::SeqCst);
            });
            s.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    media.switch_off(None, "client_decode_error");
                }
            });
            s.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    let st = media.lock();
                    assert!(
                        st.client.as_ref().is_none_or(|c| c.pyrowave.is_none()) || st.on_pyrowave,
                        "a PyroWave client is attached and no switch on to PyroWave is recorded"
                    );
                }
            });
        });
        // Whichever way the race went, what was queued ends where the session ended.
        let switches = media.take_switched(true);
        let st = media.lock();
        let last_on = switches.last().is_some_and(|v| v["to"] == "pyrowave");
        assert_eq!(last_on, st.on_pyrowave);
    }

    /// #1215: a takeover displaces the PyroWave client; a fallback's client has already left.
    #[test]
    fn a_webrtc_peer_taking_a_pyrowave_session_is_a_switch_off_that_keeps_it_wanting() {
        for fallback in [false, true] {
            let (media, _encoder, _) = granted();
            let client = media.attach(true, LAN).unwrap();
            if fallback {
                media.detach(client.id);
            }
            media.take_switched(true);
            media.webrtc_attached(7);
            assert_eq!(
                media.take_switched(true),
                [serde_json::json!({
                    "from": "pyrowave", "to": "h264", "reason": "webrtc",
                    "config_id": null, "target_kbps": null,
                })],
                "fallback: {fallback}"
            );
            media.webrtc_attached(8);
            assert!(media.take_switched(true).is_empty(), "said once");
            let back = media.attach(true, LAN).unwrap();
            assert_eq!(back.reason, Some("reconnect"), "fallback: {fallback}");
        }
    }

    #[test]
    fn a_client_that_does_not_offer_keeps_the_session_wanting_and_the_next_one_launches() {
        let (media, _encoder, _) = granted();
        let first = media.attach(false, LAN).unwrap();
        assert_eq!(
            (first.config.codec, first.reason),
            ("h264", Some("client_no_decoder"))
        );
        assert!(!media.pyrowave_active());
        media.on_pyrowave_frame(&pyro_frame());
        let second = media.attach(true, LAN).unwrap();
        assert_eq!(
            (second.config.codec, second.reason),
            ("pyrowave", Some("launch"))
        );
        let third = media.attach(true, LAN).unwrap();
        assert_eq!(third.reason, Some("reconnect"));
    }

    #[test]
    fn a_round_trip_over_the_gate_clears_wanted_for_the_session() {
        let (media, _encoder, _) = granted();
        let slow = media.attach(true, Duration::from_millis(6)).unwrap();
        assert_eq!(
            (slow.config.codec, slow.reason),
            ("h264", Some("rtt_too_high"))
        );
        let later = media.attach(true, LAN).unwrap();
        assert_eq!(
            (later.config.codec, later.reason),
            ("h264", None),
            "no flap back on"
        );
    }

    #[test]
    fn an_unwanted_or_ungranted_session_never_gets_pyrowave_and_says_nothing() {
        let (media, _encoder, _) = counted();
        media.on_caps(&caps(1280), "s");
        assert_eq!(media.attach(true, LAN).unwrap().reason, None);
        media.grant_pyrowave(
            PyroWaveGrant {
                wanted: false,
                ..GRANT
            },
            (320, 192, 60),
            true,
        );
        let c = media.attach(true, LAN).unwrap();
        assert_eq!((c.config.codec, c.reason), ("h264", None));
    }

    #[test]
    fn codec_fallback_switches_to_the_standard_codec_at_a_new_configuration_and_a_keyframe() {
        let (media, _encoder, forced) = granted();
        let mut client = media.attach(true, LAN).unwrap();
        std::thread::sleep(KEYFRAME_SPACING);
        let before = forced.load(std::sync::atomic::Ordering::SeqCst);
        media.switch_off(Some(client.id + 1), "client_decode_error");
        assert!(
            media.pyrowave_active(),
            "another client's fallback moves nothing"
        );
        media.switch_off(Some(client.id), "client_decode_error");
        assert!(!media.pyrowave_active());
        assert_eq!(forced.load(std::sync::atomic::Ordering::SeqCst), before + 1);
        media.on_pyrowave_frame(&pyro_frame());
        media.on_unit(&buffer(false));
        media.on_unit(&buffer(true));
        assert_eq!(
            sent(&mut client.rx),
            ["config 2 h264 client_decode_error", "unit 2 std key"],
            "the hello_ack first; the delta before the keyframe is skipped"
        );
        let next = media.attach(true, LAN).unwrap();
        assert_eq!(
            (next.config.codec, next.reason),
            ("h264", None),
            "wanted was cleared"
        );
    }

    #[test]
    fn an_encoder_failure_before_any_client_is_the_first_hellos_reason() {
        let (media, _encoder, _) = granted();
        media.switch_off(None, "encoder_error");
        let c = media.attach(true, LAN).unwrap();
        assert_eq!((c.config.codec, c.reason), ("h264", Some("encoder_error")));
        assert_eq!(media.attach(true, LAN).unwrap().reason, None);
    }

    #[test]
    fn a_pyrowave_unit_is_flagged_keyframe_and_discardable_and_packed() {
        let mut u = unit(0);
        u.data = Bytes::from(super::super::pyrowave::tests::frame(
            320,
            192,
            &[(0, 400), (7, 10)],
        ));
        u.pyrowave = true;
        let mut pkt_seq = 0;
        let d = packetize(&u, &cfg_for(&u), MAX_DATAGRAM, &mut pkt_seq).unwrap();
        // 8 + 1600 > 1111: the SOF alone, the oversized block 0 in two parts, then block 7.
        assert_eq!(d.len(), 4);
        for (i, d) in d.iter().enumerate() {
            assert!(d.len() <= MAX_DATAGRAM);
            assert_eq!(d[5], FLAG_KEYFRAME | FLAG_DISCARDABLE);
            assert_eq!(u16::from_le_bytes([d[9], d[10]]), i as u16);
            assert_eq!(u16::from_le_bytes([d[11], d[12]]), 4);
        }
        assert_eq!(&d[1][HEADER..HEADER + 3], &[1, 0, 2], "kind 1, part 0 of 2");
    }

    #[test]
    fn a_switch_whose_hello_ack_found_the_queue_full_resends_it_with_its_reason() {
        let (media, _encoder, _) = granted();
        let mut client = media.attach(true, LAN).unwrap();
        for _ in 0..CLIENT_QUEUE {
            media.on_pyrowave_frame(&pyro_frame());
        }
        media.switch_off(Some(client.id), "client_decode_error");
        assert_eq!(
            sent(&mut client.rx).len(),
            CLIENT_QUEUE,
            "the hello_ack did not fit"
        );
        media.on_unit(&buffer(true));
        assert_eq!(
            sent(&mut client.rx),
            ["config 2 h264 client_decode_error", "unit 2 std key"],
            "the resync carries codec_switch_reason"
        );
    }

    #[test]
    fn standard_keyframes_the_transport_cannot_carry_do_not_end_a_pyrowave_client() {
        let (media, _encoder, _) = counted();
        media.on_caps(&streams::av1_caps(640), "s");
        media.grant_pyrowave(GRANT, (320, 192, 60), true);
        let client = media.attach(true, LAN).unwrap();
        assert_eq!(client.config.codec, "pyrowave");
        for _ in 0..UNUSABLE_KEYFRAMES * 2 {
            media.on_unit(&av1_unit_buffer(false, true));
        }
        assert!(
            media.attached() && client.gone.get().is_none(),
            "the standard stream is not this client's"
        );
    }

    #[test]
    fn pyrowave_session_suppresses_encoder_forced_keyframes_in_metrics() {
        let (media, _encoder, _) = granted();
        let metrics = Arc::new(crate::session::metrics::SessionMetrics::new("off", 60));
        metrics.set_forced_keyframes_measured(true);
        media.set_metrics(Arc::downgrade(&metrics));

        // Before PyroWave attaches, standard encoder forced keyframes are reported.
        assert_eq!(
            metrics
                .drain_window(Instant::now())
                .encoder_forced_keyframes,
            Some(0)
        );

        // Client attaches in PyroWave: encoder_forced_keyframes becomes absent.
        let client = media.attach(true, LAN).unwrap();
        assert_eq!(client.config.codec, "pyrowave");
        metrics.record_forced_keyframe();
        assert_eq!(
            metrics
                .drain_window(Instant::now())
                .encoder_forced_keyframes,
            None
        );

        // Switching off PyroWave back to the standard codec restores reporting.
        media.switch_off(Some(client.id), "client_decode_error");
        metrics.record_forced_keyframe();
        assert_eq!(
            metrics
                .drain_window(Instant::now())
                .encoder_forced_keyframes,
            Some(1)
        );
    }

    /// Amendment 122: a PyroWave frame counts as encoded for `pong.frames`, the standard
    /// encoder's do not while the client is on PyroWave, and the count goes on after the
    /// switch back.
    #[test]
    fn pong_frames_count_pyrowave_frames_while_the_client_is_on_pyrowave() {
        let (media, _encoder, _) = granted();
        assert_eq!(media.pong_frames(), None, "no metrics bound yet");
        let metrics = Arc::new(crate::session::metrics::SessionMetrics::new("off", 60));
        media.set_metrics(Arc::downgrade(&metrics));
        let encoded = || media.pong_frames().unwrap()["encoded"].as_u64().unwrap();

        metrics.record_encode_out(Instant::now(), 100);
        assert_eq!(encoded(), 1, "standard, before any PyroWave client");

        let client = media.attach(true, LAN).unwrap();
        assert_eq!(client.config.codec, "pyrowave");
        metrics.record_encode_out(Instant::now(), 100);
        assert_eq!(encoded(), 1, "the standard stream is not this client's");
        media.on_pyrowave_frame(&pyro_frame());
        media.on_pyrowave_frame(&pyro_frame());
        assert_eq!(encoded(), 3);

        media.switch_off(Some(client.id), "client_decode_error");
        media.on_pyrowave_frame(&pyro_frame());
        assert_eq!(encoded(), 3, "a late PyroWave frame has no client");
        metrics.record_encode_out(Instant::now(), 100);
        assert_eq!(encoded(), 4);

        drop(metrics);
        assert_eq!(media.pong_frames(), None, "the session's metrics are gone");
    }

    /// #1868 R1: a tap that goes while its client is on PyroWave (the session ended it, or
    /// a rebuild handed it over) gives the session's metrics back to the standard encoder,
    /// for `pong.frames.encoded` and for amendment 113's forced keyframes.
    #[test]
    fn a_tap_that_goes_on_pyrowave_leaves_the_metrics_on_the_standard_encoder() {
        for go in [Media::end, Media::hand_over] {
            let (media, _encoder, _) = granted();
            let metrics = Arc::new(crate::session::metrics::SessionMetrics::new("off", 60));
            metrics.set_forced_keyframes_measured(true);
            media.set_metrics(Arc::downgrade(&metrics));
            let client = media.attach(true, LAN).unwrap();
            assert_eq!(client.config.codec, "pyrowave");
            let encoded = || metrics.pong_frames()["encoded"].as_u64().unwrap();
            metrics.record_encode_out(Instant::now(), 100);
            assert_eq!(encoded(), 0, "on PyroWave: standard frames not counted");

            go(&media);
            metrics.record_encode_out(Instant::now(), 100);
            assert_eq!(encoded(), 1, "the next viewer's frames were not counted");
            metrics.record_forced_keyframe();
            let window = metrics.drain_window(Instant::now());
            assert_eq!(window.encoder_forced_keyframes, Some(1));
        }
    }

    /// The same tap going a second time (its `Drop`, after a rebuild's hand-over) must not
    /// clear the flag a newer tap's PyroWave client has set since.
    #[test]
    fn a_tap_already_gone_does_not_clear_a_newer_taps_pyrowave_flag() {
        let (old, _encoder, _) = granted();
        let (new, _encoder2, _) = granted();
        let metrics = Arc::new(crate::session::metrics::SessionMetrics::new("off", 60));
        old.set_metrics(Arc::downgrade(&metrics));
        let _gone = old.attach(true, LAN).unwrap();
        old.hand_over();
        new.set_metrics(Arc::downgrade(&metrics));
        let _client = new.attach(true, LAN).unwrap();

        old.hand_over();
        metrics.record_encode_out(Instant::now(), 100);
        let encoded = metrics.pong_frames()["encoded"].as_u64();
        assert_eq!(encoded, Some(0), "the newer tap is still on PyroWave");
    }

    /// #1781 Should 6: WebTransport client ids come from the shared Ownership so a rebuilt
    /// tap never reuses an old tap's client id and a late detach from the old tap cannot
    /// mark the new client as gone.
    #[test]
    fn a_late_detach_from_a_rebuilt_tap_cannot_mark_the_new_client_gone() {
        gst::init().unwrap();
        let ownership = Arc::new(crate::session::owner::Ownership::default());
        let mk_tap = || {
            let encoder = gst::ElementFactory::make("identity").build().unwrap();
            encoder.set_state(gst::State::Paused).unwrap();
            let media = Media::new(
                &encoder,
                crate::webtransport::tests::no_input(),
                Audio::new(audio::Plan::default()),
                None,
                ownership.clone(),
            );
            media.on_caps(&streams::av1_caps(640), "s");
            (media, encoder)
        };
        let (tap1, _enc1) = mk_tap();
        let c1 = tap1.attach(false, LAN).unwrap();
        tap1.hand_over();

        let (tap2, _enc2) = mk_tap();
        let c2 = tap2.attach(false, LAN).unwrap();
        assert_ne!(
            c1.id, c2.id,
            "rebuilt tap must not restart client ids at {}",
            c1.id
        );

        // Late detach from the retired tap must not touch c2's ownership or idle clock.
        tap1.detach(c1.id);
        let own = ownership.lock();
        assert_eq!(
            own.owner,
            crate::session::owner::Owner::Wt {
                client: c2.id,
                left: false,
            }
        );
        assert_eq!(own.lost_since, None);
        assert_eq!(own.deadline, None);
    }

    /// Reference pre-Area-#4 per-datagram packetizer for byte-identical equivalence proof.
    fn legacy_packetize(
        unit: &Unit,
        config: &VideoConfig,
        max: usize,
        pkt_seq: &mut u32,
    ) -> Option<Vec<Bytes>> {
        let room = max.saturating_sub(HEADER).max(1);
        let (flags, owned_frags): (u8, Vec<Vec<u8>>) = if unit.pyrowave {
            let n = super::super::pyrowave::block_count(config.width as u32, config.height as u32);
            let payloads = super::super::pyrowave::pack(&unit.data, n, room).ok()?;
            (FLAG_KEYFRAME | FLAG_DISCARDABLE, payloads)
        } else {
            let flags = match (unit.keyframe, unit.recovery, unit.discardable) {
                (true, _, _) => FLAG_KEYFRAME,
                (false, true, _) => FLAG_RECOVERY,
                (false, false, true) => FLAG_DISCARDABLE,
                (false, false, false) => 0,
            };
            let chunks = if unit.data.is_empty() {
                vec![Vec::new()]
            } else {
                unit.data.chunks(room).map(|c| c.to_vec()).collect()
            };
            (flags, chunks)
        };
        let count = u16::try_from(owned_frags.len()).ok()?;
        Some(
            owned_frags
                .iter()
                .enumerate()
                .map(|(index, frag)| {
                    let mut d = BytesMut::with_capacity(HEADER + frag.len());
                    write_video_header(&mut d, unit, flags, *pkt_seq, index as u16, count);
                    d.put_slice(frag);
                    *pkt_seq = pkt_seq.wrapping_add(1);
                    d.freeze()
                })
                .collect(),
        )
    }

    #[test]
    fn slab_packetize_is_byte_identical_to_legacy_and_bounds_slab_size() {
        let cfg = VideoConfig {
            config_id: 7,
            codec: "h264",
            description: Vec::new(),
            width: 1920,
            height: 1080,
            fps: 60,
            full_range: false,
        };
        let room = MAX_DATAGRAM - HEADER;

        // Standard H.264/H.265/AV1 sizes: empty, tiny, exact chunk & slab boundaries
        // (57 * 1123 = 64,011 is the exact 64 KiB slab payload boundary at MAX_DATAGRAM), 208 KB, 512 KB.
        let exact_slab_payload = (SLAB_MAX_BYTES / MAX_DATAGRAM) * room;
        for &(len, keyframe, recovery, discardable) in &[
            (0usize, false, false, false),
            (1, true, false, false),
            (room - 1, false, true, false),
            (room, false, false, true),
            (room + 1, false, false, false),
            (exact_slab_payload - 1, true, false, false),
            (exact_slab_payload, true, false, false),
            (exact_slab_payload + 1, true, false, false),
            (208_000, true, false, false),
            (512_000, true, false, false),
        ] {
            let mut u = unit(len);
            u.keyframe = keyframe;
            u.recovery = recovery;
            u.discardable = discardable;
            let mut seq_new = u32::MAX - 3;
            let mut seq_old = u32::MAX - 3;
            let got = packetize(&u, &cfg, MAX_DATAGRAM, &mut seq_new).unwrap();
            let want = legacy_packetize(&u, &cfg, MAX_DATAGRAM, &mut seq_old).unwrap();
            assert_eq!(seq_new, seq_old, "pkt_seq mismatch for len={len}");
            assert_eq!(got, want, "byte mismatch for len={len}");

            // Prove bounded slab retention: contiguous address runs are each <= SLAB_MAX_BYTES,
            // and a 208 KB frame (186 datagrams) collapses into <= 4 distinct slabs.
            let mut slabs = 0usize;
            let mut run_bytes = 0usize;
            let mut prev_end: Option<usize> = None;
            for d in &got {
                let start = d.as_ptr() as usize;
                if prev_end == Some(start) {
                    run_bytes += d.len();
                } else {
                    if slabs > 0 {
                        assert!(
                            run_bytes <= SLAB_MAX_BYTES,
                            "slab {slabs} exceeded SLAB_MAX_BYTES: {run_bytes}"
                        );
                    }
                    slabs += 1;
                    run_bytes = d.len();
                }
                prev_end = Some(start + d.len());
            }
            assert!(
                run_bytes <= SLAB_MAX_BYTES,
                "final slab exceeded SLAB_MAX_BYTES: {run_bytes}"
            );
            if len == 208_000 {
                assert!(
                    slabs <= 4,
                    "208 KB frame should collapse 186 datagrams into <=4 slabs, got {slabs}"
                );
            }
        }

        // Owned AV1 buffer moves into Bytes without an extra copy.
        let av1 = super::super::bench_api::build_av1_frame(208_000);
        let (cow, key) = wire_unit("av1", &av1, true).unwrap();
        assert!(key);
        let ptr_before = cow.as_ptr();
        let moved = unit_bytes(cow);
        assert_eq!(
            moved.as_ptr(),
            ptr_before,
            "owned AV1 Vec must move into Bytes without copying"
        );

        // PyroWave: byte-identical to legacy on a 120 KB frame and bounded to <= 3 slabs.
        let pw_cfg = VideoConfig {
            codec: "pyrowave",
            ..cfg.clone()
        };
        let pw_bytes = super::super::bench_api::build_pyrowave_frame(1920, 1080, 500, 60);
        let mut pw_unit = unit(0);
        pw_unit.data = Bytes::from(pw_bytes);
        pw_unit.pyrowave = true;
        let mut pw_seq_new = 100u32;
        let mut pw_seq_old = 100u32;
        let pw_got = packetize(&pw_unit, &pw_cfg, MAX_DATAGRAM, &mut pw_seq_new).unwrap();
        let pw_want = legacy_packetize(&pw_unit, &pw_cfg, MAX_DATAGRAM, &mut pw_seq_old).unwrap();
        assert_eq!(pw_seq_new, pw_seq_old);
        assert_eq!(pw_got, pw_want);
        let mut pw_slabs = 0usize;
        let mut pw_run = 0usize;
        let mut prev_end = None;
        for d in &pw_got {
            let start = d.as_ptr() as usize;
            if prev_end == Some(start) {
                pw_run += d.len();
            } else {
                if pw_slabs > 0 {
                    assert!(
                        pw_run <= SLAB_MAX_BYTES,
                        "PyroWave slab exceeded cap: {pw_run}"
                    );
                }
                pw_slabs += 1;
                pw_run = d.len();
            }
            prev_end = Some(start + d.len());
        }
        assert!(
            pw_run <= SLAB_MAX_BYTES,
            "final PyroWave slab exceeded cap: {pw_run}"
        );
        assert!(
            pw_slabs <= 3,
            "120 KB PyroWave frame should use <=3 slabs, got {pw_slabs}"
        );

        // Edge limits: max <= HEADER, 65,535 fragments (succeeds), 65,536 fragments (None,
        // leaving pkt_seq unchanged).
        let u_small = unit(5);
        let (mut s1, mut s2) = (77u32, 77u32);
        assert_eq!(
            packetize(&u_small, &cfg, HEADER, &mut s1),
            legacy_packetize(&u_small, &cfg, HEADER, &mut s2)
        );
        assert_eq!(s1, s2);

        let u_max = unit(u16::MAX as usize);
        let mut s_max = 10u32;
        let got_max = packetize(&u_max, &cfg, HEADER + 1, &mut s_max).unwrap();
        assert_eq!(got_max.len(), u16::MAX as usize);
        assert_eq!(s_max, 10 + u16::MAX as u32);

        let u_over = unit(u16::MAX as usize + 1);
        let mut s_over = 999u32;
        assert!(packetize(&u_over, &cfg, HEADER + 1, &mut s_over).is_none());
        assert_eq!(s_over, 999, "pkt_seq must stay unchanged on None");
    }
}
