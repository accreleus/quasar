//! The real runner with the test playing the in-container launch helper on its socket: a
//! parked session, a held runtime and its adoption, and the in-place swap (amendment 39).
//! The source is a test pattern, so no app container ever starts.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;

use super::{
    close_as_a_browser, live_webrtc_available, rtp, serial, streaming, PcId, Peer, Session,
};
use crate::messages::SessionKind;
use crate::session::container::{launched_devices, ContainerSpec};
use crate::session::runner::{AdoptRequest, SessionEvent, SwapRequest};
use crate::session::signaling::SignalMsg;
use crate::session::virtual_input::{held_after, written, VirtualDevices, TEST_VIRTUAL_PADS};

fn app(flags: &str) -> ContainerSpec {
    ContainerSpec {
        image: "steam".into(),
        env: BTreeMap::from([("STEAM_STARTUP_FLAGS".to_string(), flags.to_string())]),
        ..Default::default()
    }
}

/// A Steam session whose runtime dir has the helper installed.
fn steam_session(
    tag: &str,
    kind: SessionKind,
    flags: &str,
    idle_timeout: Duration,
) -> (tempfile::TempDir, Session) {
    let runtime = tempfile::tempdir().unwrap();
    std::fs::write(runtime.path().join("quasar-launch-helper"), b"").unwrap();
    let dir = runtime.path().to_str().unwrap().to_string();
    let flags = flags.to_string();
    let session = Session::start_with(tag, idle_timeout, move |cfg| {
        cfg.runtime_dir = dir;
        cfg.kind = Some(kind);
        cfg.container = Some(app(&flags));
    });
    (runtime, session)
}

/// The in-container helper: its connection kept alive as the real one keeps it.
struct FakeHelper {
    writer: Arc<Mutex<UnixStream>>,
    reader: BufReader<UnixStream>,
    stop: Arc<AtomicBool>,
}

impl FakeHelper {
    fn connect(runtime: &Path, session_id: &str) -> Self {
        let path =
            crate::session::launch_helper::socket_path(runtime.to_str().unwrap(), session_id);
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match UnixStream::connect(&path) {
                Ok(stream) => break stream,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("the runner never opened its helper socket: {e}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        let writer = Arc::new(Mutex::new(stream));
        let stop = Arc::new(AtomicBool::new(false));
        let (keep, quit) = (writer.clone(), stop.clone());
        std::thread::spawn(move || {
            while !quit.load(Ordering::Relaxed) {
                let _ = keep.lock().unwrap().write_all(b"\n");
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        FakeHelper {
            writer,
            reader,
            stop,
        }
    }

    /// Every command the runner has sent so far, without waiting for one.
    fn sent(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(n) if n > 0 => lines.push(line.trim_end().to_string()),
                _ => return lines,
            }
        }
    }

    fn say(&self, line: &str) {
        self.writer
            .lock()
            .unwrap()
            .write_all(format!("{line}\n").as_bytes())
            .unwrap();
    }

    fn launch_state(&self, state: &str) {
        self.say(&format!(
            r#"{{"type":"launch_state","v":1,"state":"{state}"}}"#
        ));
    }

    /// Non-blocking check for a command already sent to the helper.
    fn try_command(&mut self) -> Option<String> {
        let mut line = String::new();
        matches!(self.reader.read_line(&mut line), Ok(n) if n > 0)
            .then(|| line.trim_end().to_string())
    }

    /// The next command the runner sent, while `session` and `peer` keep talking.
    fn command(&mut self, session: &mut Session, peer: &mut Peer) -> String {
        self.command_within(session, peer, Duration::from_secs(10))
    }

    /// [`FakeHelper::command`] with its own deadline: an end that waits out the peer-rejoin
    /// grace (amendment 92) can arrive more than ten seconds after the association died.
    fn command_within(
        &mut self,
        session: &mut Session,
        peer: &mut Peer,
        within: Duration,
    ) -> String {
        let deadline = Instant::now() + within;
        loop {
            let mut line = String::new();
            if matches!(self.reader.read_line(&mut line), Ok(n) if n > 0) {
                return line.trim_end().to_string();
            }
            assert!(
                Instant::now() < deadline,
                "no command reached the helper within {}s",
                within.as_secs()
            );
            session.pump(peer, Duration::from_millis(30), |_, _| false);
        }
    }
}

impl Drop for FakeHelper {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Where in the log `what` first holds after `from`.
/// A runner test pause for one test, cleared however the test ends.
struct Pause(&'static std::sync::atomic::AtomicU64);

impl Pause {
    fn set(pause: &'static std::sync::atomic::AtomicU64, ms: u64) -> Self {
        pause.store(ms, Ordering::Relaxed);
        Self(pause)
    }
}

impl Drop for Pause {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Relaxed);
    }
}

fn after(log: &[SessionEvent], from: usize, what: impl Fn(&SessionEvent) -> bool) -> Option<usize> {
    log.iter()
        .enumerate()
        .skip(from)
        .find(|(_, e)| what(e))
        .map(|(i, _)| i)
}

fn byes(log: &[SessionEvent]) -> usize {
    log.iter()
        .filter(|e| matches!(e, SessionEvent::Signaling(SignalMsg::Bye)))
        .count()
}

fn end(mut session: Session, peer: &mut Peer) {
    session.stop.store(true, Ordering::SeqCst);
    let ended = session.pump(peer, Duration::from_secs(20), |s, _| s.ended.is_some());
    assert!(ended, "the runner never ended");
    session.thread.take().unwrap().join().unwrap();
}

#[test]
fn a_parked_session_is_never_reaped_or_revealed_and_a_claim_streams_on_it() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (runtime, mut session) = steam_session(
        "parked",
        SessionKind::Parked,
        "-silent",
        Duration::from_secs(1),
    );
    session.mute = true;
    let mut nobody = Peer::new();
    session.pump(&mut nobody, Duration::from_secs(4), |s, _| {
        s.ended.is_some()
    });
    assert!(
        session.ended.is_none(),
        "a parked session outlived its 1 s idle window: {:?}",
        session.ended
    );
    assert!(session
        .log
        .iter()
        .any(|e| matches!(e, SessionEvent::Running)));
    assert!(!session
        .log
        .iter()
        .any(|e| matches!(e, SessionEvent::AppBooting | SessionEvent::AppPresented)));

    // The library claim: the parked transport offered and was never answered; the claim's
    // viewer is the first peer it ever has.
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    session.mute = false;
    let adopted_at = adopt(&mut session, "-applaunch 730");
    let mut b = Peer::new();
    assert_eq!(helper.command(&mut session, &mut b), "launch 730");
    let up = session.pump(&mut b, Duration::from_secs(20), |_, p| streaming(p));
    assert!(
        up,
        "the claim's viewer never streamed on the parked runtime"
    );
    assert_one_session_start(&session.log, adopted_at);
    helper.say(r#"{"type":"game_window","v":1,"on_screen":true}"#);
    let shown = session.pump(&mut b, Duration::from_secs(5), |s, _| {
        s.log
            .iter()
            .skip(adopted_at)
            .any(|e| matches!(e, SessionEvent::AppPresented))
    });
    assert!(shown, "the game on screen did not reveal it");
    end(session, &mut b);
}

/// #1800: a parked runtime the agent declined ends with no size, as nobody reads it; one that
/// ends by itself reports its home's.
#[test]
fn a_declined_parked_session_ends_without_measuring_its_home() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    for (tag, declined, size) in [("kept", false, Some(128)), ("declined", true, None)] {
        let runtime = tempfile::tempdir().unwrap();
        std::fs::write(runtime.path().join("quasar-launch-helper"), b"").unwrap();
        let homes = tempfile::tempdir().unwrap();
        let home = homes.path().join("u1");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("save"), [0u8; 128]).unwrap();
        let mut session = Session::start_with(tag, Duration::from_secs(60), |cfg| {
            cfg.runtime_dir = runtime.path().to_str().unwrap().into();
            cfg.kind = Some(SessionKind::Parked);
            cfg.home_root = homes.path().to_str().unwrap().into();
            cfg.container = Some(ContainerSpec {
                mounts: vec![format!("{}:/home/quasar:rw", home.display())],
                ..app("-silent")
            });
        });
        session.mute = true;
        let mut nobody = Peer::new();
        let offered = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
            s.offers == [1, 1]
        });
        assert!(offered, "{tag}: offers per PC: {:?}", session.offers);

        if declined {
            // As `RunningHandle::release` does: the channel closes before the stop.
            session.adopt = std::sync::mpsc::channel().0;
        }
        session.stop.store(true, Ordering::SeqCst);
        match session.ends_within(Duration::from_secs(20)) {
            Some(SessionEvent::Stopped { bytes_used, .. }) => assert_eq!(bytes_used, size, "{tag}"),
            other => panic!("{tag}: ended with {other:?}"),
        }
    }
}

/// Amendment 111 G10 through the runner: a restart offer the parked session's client never
/// answered is not what the adopting session is sent. It gets an offer of its own.
#[test]
fn an_adoption_sends_a_new_offer_not_the_previous_clients_waiting_one() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (runtime, mut session) = steam_session(
        "g10runner",
        SessionKind::Parked,
        "-silent",
        Duration::from_secs(60),
    );
    session.mute = true;
    let video = PcId::Video as usize;
    let mut nobody = Peer::new();
    let offered = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.offers == [1, 1]
    });
    assert!(offered, "offers per PC: {:?}", session.offers);
    // Past G2: a candidate leaves only once `webrtcbin` holds its first offer, so the request
    // makes the next one.
    let holds_its_offer = session.pump(&mut nobody, Duration::from_secs(10), |s, _| {
        s.log.iter().any(|e| {
            matches!(
                e,
                SessionEvent::Signaling(SignalMsg::Ice {
                    pc: Some(PcId::Video),
                    ..
                })
            )
        })
    });
    assert!(holds_its_offer, "the video transport sent no candidate");
    session.send_signal(SignalMsg::RestartIce {
        pc: Some(PcId::Video),
    });
    let waiting = session.pump(&mut nobody, Duration::from_secs(5), |s, _| {
        s.offers[video] == 2
    });
    assert!(waiting, "restart_ice made no offer");

    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    adopt(&mut session, "-applaunch 730");
    assert_eq!(helper.command(&mut session, &mut nobody), "launch 730");
    let sent = session.pump(&mut nobody, Duration::from_secs(5), |s, _| {
        s.offers[video] > 2
    });
    assert!(sent, "the adopting session was sent no offer");
    assert_eq!(
        session.offer_seqs[video],
        [Some(1), Some(2), Some(3)],
        "G10: offer 2 again is the previous client's"
    );
    end(session, &mut nobody);
}

/// The host's `QUASAR_VIRTUAL_PADS` for one test, unset however the test ends.
struct HostPads;

impl HostPads {
    fn set(&self, pads: usize) {
        TEST_VIRTUAL_PADS.store(pads, Ordering::Relaxed);
    }
}

impl Drop for HostPads {
    fn drop(&mut self) {
        self.set(0);
    }
}

/// `protocol/input.md` §Gamepad index (#1466): a runtime parked with two pads is adopted after
/// the host's setting went back to one, and the adopting session has the runtime's two, through
/// a take-over by another browser as well. A session built fresh has the host's one. A client
/// whose `gp` is dropped is told nothing.
#[test]
fn an_adopted_runtime_keeps_its_pads_and_a_fresh_one_has_the_hosts() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let host = HostPads;
    host.set(2);
    let (runtime, mut session) = steam_session(
        "pads",
        SessionKind::Parked,
        "-silent",
        Duration::from_secs(60),
    );
    session.mute = true;
    let mut nobody = Peer::new();
    assert!(session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Running))
    }));
    host.set(1);

    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    session.mute = false;
    adopt(&mut session, "-applaunch 730");
    let pad = |num: usize| held_after(&written(&runtime.path().join(format!("pad{num}"))));
    let press = |num: usize, buttons: &str| {
        format!(r#"{{"t":"gp","i":{num},"buttons":{buttons},"axes":[0,0]}}"#)
    };
    let mut b = Peer::new();
    assert_eq!(helper.command(&mut session, &mut b), "launch 730");
    assert!(session.pump(&mut b, Duration::from_secs(20), |_, p| streaming(p)));
    b.video.input(&press(1, "[1]"));
    assert!(
        session.pump(&mut b, Duration::from_secs(5), |_, _| !pad(1).is_empty()),
        "the adopting session lost the runtime's second pad"
    );

    let mut c = Peer::another_browser();
    for pc in [PcId::Video, PcId::Audio] {
        session.send_signal(SignalMsg::RestartIce { pc: Some(pc) });
    }
    assert!(session.pump(&mut c, Duration::from_secs(20), |_, p| streaming(p)));
    assert!(pad(1).is_empty(), "the previous viewer's press stayed held");
    // The button the previous viewer held. The channel is ordered: the pong says the drop is
    // behind us.
    c.video.input(&press(2, "[0,1]"));
    c.video.input(&press(1, "[1]"));
    c.video.ping();
    assert!(session.pump(&mut c, Duration::from_secs(5), |_, p| {
        p.video.pongs.load(Ordering::Relaxed) > 0
    }));
    assert_eq!(
        pad(1).len(),
        1,
        "the take-over lost the second pad or the new viewer's press"
    );
    assert!(pad(0).is_empty(), "a dropped number reached pad 0");
    assert!(!runtime.path().join("pad2").exists());
    assert!(
        c.video.told.lock().unwrap().is_empty() && session.errors.is_empty(),
        "the client was told of the drop"
    );
    end(session, &mut c);

    let (runtime, mut session) = steam_session(
        "pads-fresh",
        SessionKind::Parked,
        "-silent",
        Duration::from_secs(60),
    );
    session.mute = true;
    assert!(session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Running))
    }));
    assert!(runtime.path().join("pad0").exists());
    assert!(!runtime.path().join("pad1").exists(), "not the host's one");
    end(session, &mut nobody);
}

/// Hand the runtime to a play session for `flags`; where its reports start in the log.
fn adopt(session: &mut Session, flags: &str) -> usize {
    adopt_as(session, flags, Some(SessionKind::Play))
}

fn adopt_as(session: &mut Session, flags: &str, kind: Option<SessionKind>) -> usize {
    let at = session.log.len();
    session.active_id = format!("{}-adopted-{at}", session.id);
    session
        .adopt
        .send(AdoptRequest {
            session_id: session.active_id.clone(),
            kind,
            container: Some(app(flags)),
            idle_timeout: Duration::from_secs(60),
            app_boot_timeout: Some(Duration::from_secs(300)),
            restream: None,
            retransport: false,
            webtransport: None,
            commit: None,
        })
        .unwrap();
    at
}

/// One `app booting` (the adopting session's `running`: a `running` report without it would
/// let a client reveal a stream the game has not drawn on, #749) and one `effective_media`
/// for the adopting session, the restart offers notwithstanding.
///
/// The window starts at the adopting session's `Starting`, not at the log's length taken
/// before the adopt: the parked session's `running` and `effective_media` are two separate
/// reports, and a pump that stops on the first leaves the second in the event channel.
/// Drained later, it lands behind that length and reads as a second report for the adopter
/// (#1549). The channel's order puts every event the parked session emitted before the
/// adoption, so the adopting session's own `Starting` is the deterministic boundary.
fn assert_one_session_start(log: &[SessionEvent], from: usize) {
    let from = log[from..]
        .iter()
        .position(|e| matches!(e, SessionEvent::Starting))
        .map_or(from, |i| from + i);
    let count = |what: fn(&SessionEvent) -> bool| log.iter().skip(from).filter(|e| what(e)).count();
    assert_eq!(
        count(|e| matches!(e, SessionEvent::Starting)),
        1,
        "starting"
    );
    assert_eq!(count(|e| matches!(e, SessionEvent::Running)), 0, "running");
    assert_eq!(
        count(|e| matches!(e, SessionEvent::AppBooting)),
        1,
        "app booting"
    );
    assert_eq!(
        count(|e| matches!(e, SessionEvent::EffectiveMedia(_))),
        1,
        "effective media"
    );
}

#[test]
fn a_game_exit_holds_the_runtime_and_an_adoption_launches_the_next_game_for_a_new_viewer() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (runtime, mut session) = steam_session(
        "held",
        SessionKind::Play,
        "-applaunch 620",
        Duration::from_secs(60),
    );
    let mut a = Peer::new();
    let up = session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p));
    assert!(up, "the first viewer never streamed");
    // #749: a fresh launch that boots an app reports `running` AS `app booting`, before its
    // first `effective_media`; a plain `Running` would let a client reveal an undrawn stream.
    assert!(
        !session
            .log
            .iter()
            .any(|e| matches!(e, SessionEvent::Running)),
        "a fresh app launch reported a plain running: {:?}",
        session.log
    );
    let booting = after(&session.log, 0, |e| matches!(e, SessionEvent::AppBooting))
        .expect("the fresh launch's app booting");
    assert!(
        after(&session.log, 0, |e| matches!(
            e,
            SessionEvent::EffectiveMedia(_)
        ))
        .is_some_and(|media| media > booting),
        "effective media before app booting: {:?}",
        session.log
    );
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    helper.launch_state("game_running");
    helper.launch_state("game_exited");
    let held = session.pump(&mut a, Duration::from_secs(5), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Held))
    });
    assert!(held, "the game exit did not hold the runtime");
    // The control plane parks only a session still `running`: bye, then the held stop, and
    // no `stopping` of any kind before it.
    let bye = after(&session.log, 0, |e| {
        matches!(e, SessionEvent::Signaling(SignalMsg::Bye))
    })
    .expect("bye");
    assert!(
        matches!(session.log.get(bye + 1), Some(SessionEvent::Held)),
        "the held stop right after the bye: {:?}",
        &session.log[bye..]
    );
    assert!(!session.log.iter().any(|e| matches!(
        e,
        SessionEvent::Stopping | SessionEvent::StoppingFor(_) | SessionEvent::StoppingWith(_)
    )));
    assert_eq!(byes(&session.log), 1, "one bye for the ended session");

    // The old viewer goes; nothing ends while the runtime waits.
    drop(a);
    let mut quiet = Peer::new();
    session.mute = true;
    session.pump(&mut quiet, Duration::from_secs(2), |s, _| s.ended.is_some());
    assert!(session.ended.is_none(), "{:?}", session.ended);
    session.mute = false;

    // A swap that reaches the runner after the game exit goes nowhere.
    let before_swap = session.log.len();
    session
        .swap
        .send(SwapRequest {
            container: Some(app("-applaunch 440")),
            in_place: true,
        })
        .unwrap();
    session.pump(&mut quiet, Duration::from_secs(1), |_, _| false);
    assert!(
        !session
            .log
            .iter()
            .skip(before_swap)
            .any(|e| matches!(e, SessionEvent::Swapping)),
        "a held runtime takes no swap"
    );

    let offers = session.offers;
    let adopted_at = adopt(&mut session, "-applaunch 730");
    let mut b = Peer::new();
    assert_eq!(helper.command(&mut session, &mut b), "launch 730");
    let up = session.pump(&mut b, Duration::from_secs(20), |_, p| streaming(p));
    assert!(up, "the adopting session's viewer never streamed");
    assert!(
        session.offers[0] > offers[0] && session.offers[1] > offers[1],
        "a fresh offer per PC: {:?} -> {:?}",
        offers,
        session.offers
    );
    assert_one_session_start(&session.log, adopted_at);
    let starting = after(&session.log, adopted_at, |e| {
        matches!(e, SessionEvent::Starting)
    })
    .expect("starting");
    let booting = after(&session.log, starting, |e| {
        matches!(e, SessionEvent::AppBooting)
    })
    .expect("app booting");
    assert!(
        after(&session.log, booting, |e| matches!(
            e,
            SessionEvent::AppPresented
        ))
        .is_none(),
        "held until the game shows"
    );

    // Steam's shader figure while it boots, then the game on screen.
    helper.say(r#"{"type":"shader_progress","v":1,"percent":40}"#);
    let progress = session.pump(&mut b, Duration::from_secs(5), |s, _| {
        s.log
            .iter()
            .skip(booting)
            .any(|e| matches!(e, SessionEvent::LaunchProgress(40)))
    });
    assert!(progress, "no launch progress while booting");
    helper.say(r#"{"type":"game_window","v":1,"on_screen":true}"#);
    let shown = session.pump(&mut b, Duration::from_secs(5), |s, _| {
        s.log
            .iter()
            .skip(booting)
            .any(|e| matches!(e, SessionEvent::AppPresented))
    });
    assert!(shown, "the game on screen did not reveal it");
    assert_eq!(byes(&session.log), 1, "the adoption says no bye");
    end(session, &mut b);
}

#[test]
fn a_held_runtime_stopped_before_anyone_adopts_it_ends_with_its_runner() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (runtime, mut session) = steam_session(
        "released",
        SessionKind::Play,
        "-applaunch 620",
        Duration::from_secs(60),
    );
    let mut a = Peer::new();
    assert!(session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)));
    let helper = FakeHelper::connect(runtime.path(), &session.id);
    helper.launch_state("game_running");
    helper.launch_state("game_exited");
    assert!(session.pump(&mut a, Duration::from_secs(5), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Held))
    }));
    assert!(session.ended.is_none());
    end(session, &mut a);
}

/// #1795: "never connected" is counted per session id. The first session streamed; the one
/// that adopts its held runtime gets no viewer and ends as a failed launch.
/// #1862: `StoppingUnconnected` goes out before the teardown, here held open by the game's
/// quit, and a stop that arrives during it does not change the end.
#[test]
fn an_adopting_session_nobody_connects_to_is_reaped_as_a_failed_launch() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (runtime, mut session) = steam_session(
        "adopt-unseen",
        SessionKind::Play,
        "-applaunch 620",
        Duration::from_secs(600),
    );
    let mut a = Peer::new();
    assert!(session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)));
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    helper.launch_state("game_running");
    helper.launch_state("game_exited");
    assert!(session.pump(&mut a, Duration::from_secs(5), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Held))
    }));
    session.mute = true;
    let mut nobody = Peer::new();

    let adopted_at = session.log.len();
    session.active_id = format!("{}-adopted-{adopted_at}", session.id);
    session
        .adopt
        .send(AdoptRequest {
            session_id: session.active_id.clone(),
            kind: Some(SessionKind::Play),
            container: Some(app("-applaunch 730")),
            idle_timeout: Duration::from_secs(3),
            app_boot_timeout: Some(Duration::from_secs(300)),
            restream: None,
            retransport: false,
            webtransport: None,
            commit: None,
        })
        .unwrap();
    assert_eq!(helper.command(&mut session, &mut nobody), "launch 730");
    helper.launch_state("game_running");
    // The idle window runs from the game's first frame, as at a launch.
    helper.say(r#"{"type":"game_window","v":1,"on_screen":true}"#);
    assert_eq!(
        helper.command_within(&mut session, &mut nobody, Duration::from_secs(30)),
        "quit 730"
    );
    session.pump(&mut nobody, Duration::from_millis(100), |_, _| false);
    assert!(
        after(&session.log, adopted_at, |e| matches!(
            e,
            SessionEvent::StoppingUnconnected
        ))
        .is_some(),
        "the teardown began before the report: {:?}",
        &session.log[adopted_at..]
    );
    assert!(session.ended.is_none(), "{:?}", session.ended);
    session.stop.store(true, Ordering::SeqCst);
    helper.launch_state("game_exited");
    helper.say(
        r#"{"type":"command_done","v":1,"command":"quit","appid":730,"ok":true,"cloud_synced":true}"#,
    );
    let ended = session.ends_within(Duration::from_secs(30));
    assert!(
        matches!(
            &ended,
            Some(SessionEvent::AppFailed { reason_code, .. })
                if *reason_code == crate::session::runner::REASON_CLIENT_NEVER_CONNECTED
        ),
        "{ended:?}"
    );
    assert!(
        !session
            .log
            .iter()
            .skip(adopted_at)
            .any(|e| matches!(e, SessionEvent::Stopping | SessionEvent::StoppingFor(_))),
        "the adopting session ended as one that had streamed, or as a plain stop: {:?}",
        &session.log[adopted_at..]
    );
}

/// #1781 Must 4: the previous viewer's ICE failure starts its deadline, the game exits and
/// the runtime is held past that deadline, and a session adopts it with no restream: the old
/// deadline and the old transport, which the adopting session keeps, never reap it.
#[test]
fn an_adoption_without_a_restream_is_not_reaped_by_the_previous_viewers_failure() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let window = Duration::from_secs(10);
    let (runtime, mut session) =
        steam_session("adopt-failed", SessionKind::Play, "-applaunch 620", window);
    let mut a = Peer::new();
    assert!(session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)));
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    let said = || {
        crate::test_log::warnings()
            .iter()
            .filter(|l| l.contains("transport-ice-failed") && l.contains("video PC"))
            .count()
    };
    let before = said();
    a.stop();
    session.mute = true;
    let mut nobody = Peer::new();
    let failed = session.pump(&mut nobody, Duration::from_secs(45), |_, _| said() > before);
    assert!(failed, "the runner never logged the failure");
    let failed_at = Instant::now();
    helper.launch_state("game_running");
    helper.launch_state("game_exited");
    assert!(session.pump(&mut nobody, Duration::from_secs(5), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Held))
    }));
    // Held past the failure's deadline.
    let expired = failed_at + window + Duration::from_secs(2);
    let left = expired.saturating_duration_since(Instant::now());
    session.pump(&mut nobody, left, |s, _| s.ended.is_some());
    assert!(session.ended.is_none(), "{:?}", session.ended);

    let adopted_at = session.log.len();
    session.active_id = format!("{}-adopted-{adopted_at}", session.id);
    session
        .adopt
        .send(AdoptRequest {
            session_id: session.active_id.clone(),
            kind: Some(SessionKind::Play),
            container: Some(app("-applaunch 730")),
            idle_timeout: window,
            app_boot_timeout: Some(Duration::from_secs(300)),
            restream: None,
            retransport: false,
            webtransport: None,
            commit: None,
        })
        .unwrap();
    assert_eq!(helper.command(&mut session, &mut nobody), "launch 730");
    session.pump(&mut nobody, window * 2, |s, _| s.ended.is_some());
    assert!(
        !session
            .log
            .iter()
            .skip(adopted_at)
            .any(|e| matches!(e, SessionEvent::StoppingFor(_))),
        "the adopting session was reaped: {:?}",
        &session.log[adopted_at..]
    );
    assert!(session.ended.is_none(), "{:?}", session.ended);
    end(session, &mut nobody);
}

/// #1781 finding 3: after an adoption without a restream the idle clock follows the session's
/// owner, nobody until the adopter answers, never the previous viewer's transport. That
/// viewer, connected when the runtime was adopted, leaves and its ICE fails while the game
/// boots: the adopting session is not reaped for it.
#[test]
fn the_previous_viewers_transport_failing_after_an_adoption_reaps_nothing() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let window = Duration::from_secs(10);
    let (runtime, mut session) = steam_session(
        "adopt-then-fail",
        SessionKind::Play,
        "-applaunch 620",
        window,
    );
    let mut a = Peer::new();
    assert!(session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)));
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    helper.launch_state("game_running");
    helper.launch_state("game_exited");
    assert!(session.pump(&mut a, Duration::from_secs(5), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Held))
    }));

    // A is the previous viewer: nothing it says reaches the adopting session.
    session.mute = true;
    let adopted_at = session.log.len();
    session.active_id = format!("{}-adopted-{adopted_at}", session.id);
    session
        .adopt
        .send(AdoptRequest {
            session_id: session.active_id.clone(),
            kind: Some(SessionKind::Play),
            container: Some(app("-applaunch 730")),
            idle_timeout: window,
            app_boot_timeout: Some(Duration::from_secs(300)),
            restream: None,
            retransport: false,
            webtransport: None,
            commit: None,
        })
        .unwrap();
    assert_eq!(helper.command(&mut session, &mut a), "launch 730");
    // Still connected to the runtime's transport for a while after the adoption.
    session.pump(&mut a, Duration::from_secs(2), |_, _| false);
    a.stop();
    let mut nobody = Peer::new();
    // Its ICE fails about 30 s after it stopped; then a window and some.
    session.pump(
        &mut nobody,
        Duration::from_secs(30) + window + Duration::from_secs(8),
        |s, _| s.ended.is_some(),
    );
    assert!(
        !session
            .log
            .iter()
            .skip(adopted_at)
            .any(|e| matches!(e, SessionEvent::StoppingFor(_))),
        "the adopting session was reaped: {:?}",
        &session.log[adopted_at..]
    );
    assert!(session.ended.is_none(), "{:?}", session.ended);
    end(session, &mut nobody);
}

/// #1781 Must 4: queued signaling carries the relay's session id. An older session's answer
/// already queued before an adoption and drained after it must be dropped rather than
/// applied into the adopting session's new epoch.
#[test]
fn queued_signaling_from_a_previous_session_is_dropped_after_adoption() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (runtime, mut session) = steam_session(
        "stale-sig-adopt",
        SessionKind::Parked,
        "-silent",
        Duration::from_secs(60),
    );
    // Capture a valid answer to S1's launch offer without delivering it yet.
    session.mute = true;
    let mut old_viewer = Peer::new();
    let got_answer = session.pump(&mut old_viewer, Duration::from_secs(20), |s, _| {
        s.answers[crate::session::signaling::PcId::Video as usize].is_some()
    });
    assert!(got_answer, "old viewer never answered S1's offer");
    let stale_sid = session.id.clone();
    let stale_answer = session.answers[crate::session::signaling::PcId::Video as usize]
        .clone()
        .unwrap();

    let mut helper = FakeHelper::connect(runtime.path(), &session.id);

    // Queue S1's answer AND S2's adoption together: on the runner's next tick `adopt_rx`
    // advances the active session id to S2 before `sig_in_rx` drains S1's queued answer.
    session.send_signal_for(
        &stale_sid,
        SignalMsg::answer(stale_answer, Some(crate::session::signaling::PcId::Video)),
    );
    let adopted_at = adopt(&mut session, "-applaunch 730");

    let mut nobody = Peer::new();
    assert_eq!(helper.command(&mut session, &mut nobody), "launch 730");
    session.pump(&mut nobody, Duration::from_secs(2), |_, _| false);

    let applied_stale = session.log.iter().skip(adopted_at).any(|e| {
        matches!(
            e,
            SessionEvent::Trace {
                event: "sdp.answer_applied",
                ..
            }
        )
    });
    assert!(
        !applied_stale,
        "queued answer from previous session {stale_sid} was applied after adoption: {:?}",
        &session.log[adopted_at..]
    );

    // Now the adopting session's own viewer connects and streams normally.
    session.mute = false;
    let mut new_viewer = Peer::new();
    for pc in [
        crate::session::signaling::PcId::Video,
        crate::session::signaling::PcId::Audio,
    ] {
        session.send_signal(SignalMsg::RestartIce { pc: Some(pc) });
    }
    assert!(
        session.pump(&mut new_viewer, Duration::from_secs(20), |_, p| streaming(
            p
        )),
        "adopting session's own viewer never streamed"
    );
    end(session, &mut new_viewer);
}

/// A session on game 620 with its helper connected and the game running.
fn running_620(tag: &str) -> (tempfile::TempDir, Session, Peer, FakeHelper) {
    let (runtime, mut session) = steam_session(
        tag,
        SessionKind::Play,
        "-applaunch 620",
        Duration::from_secs(60),
    );
    let mut a = Peer::new();
    assert!(session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)));
    let helper = FakeHelper::connect(runtime.path(), &session.id);
    helper.launch_state("game_running");
    session.pump(&mut a, Duration::from_millis(300), |_, _| false);
    (runtime, session, a, helper)
}

/// [`running_620`] with an in-place swap to 730 sent.
fn on_620(tag: &str) -> (tempfile::TempDir, Session, Peer, FakeHelper) {
    let (runtime, session, a, helper) = running_620(tag);
    session
        .swap
        .send(SwapRequest {
            container: Some(app("-applaunch 730")),
            in_place: true,
        })
        .unwrap();
    (runtime, session, a, helper)
}

/// The helper's answer once the game closed and Steam's exit sync ended; the session then
/// ends as `detail` says.
fn synced_then_ended(
    mut session: Session,
    peer: &mut Peer,
    helper: &FakeHelper,
    detail: Option<&str>,
) {
    helper.launch_state("game_exited");
    helper.say(
        r#"{"type":"command_done","v":1,"command":"quit","appid":620,"ok":true,"cloud_synced":true}"#,
    );
    let ended = session.pump(peer, Duration::from_secs(20), |s, _| s.ended.is_some());
    assert!(ended, "the runner never ended after the sync");
    assert!(
        matches!(session.ended, Some(SessionEvent::Stopped { detail: d, .. }) if d == detail),
        "want stopped with {detail:?}: {:?}",
        session.ended
    );
    session.thread.take().unwrap().join().unwrap();
}

/// #742: a stop with the game running (a revoke reaches the runner this way, the peer still
/// connected) ends the client's media and input first, then quits the game and waits for
/// Steam's exit sync with the source still feeding the encoder, so the game can close.
#[test]
fn a_stop_with_the_game_running_ends_media_first_and_waits_for_the_cloud_sync() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut a, mut helper) = running_620("end-quit");
    session.stop.store(true, Ordering::SeqCst);
    assert_eq!(helper.command(&mut session, &mut a), "quit 620");
    // What was in flight when the transports went lands now.
    session.pump(&mut a, Duration::from_millis(200), |_, _| false);
    let (video, audio) = (rtp(&a.video), rtp(&a.audio));
    let pongs = a.video.pongs.load(Ordering::Relaxed);
    a.video.ping();
    for _ in 0..2 {
        session.pump(&mut a, Duration::from_millis(500), |s, _| s.ended.is_some());
        let (into_encoder, _) = session.metrics.encode_flow(Instant::now());
        assert!(
            into_encoder.is_some_and(|quiet| quiet < Duration::from_millis(250)),
            "the source stopped feeding the encoder during the wait: {into_encoder:?}"
        );
    }
    assert!(
        session.ended.is_none(),
        "ended before the sync: {:?}",
        session.ended
    );
    assert_eq!(
        (rtp(&a.video), rtp(&a.audio)),
        (video, audio),
        "media still reached the client during the wait"
    );
    assert_eq!(
        a.video.pongs.load(Ordering::Relaxed),
        pongs,
        "input still reached the host during the wait"
    );
    assert!(session
        .log
        .iter()
        .any(|e| matches!(e, SessionEvent::Stopping)));
    synced_then_ended(session, &mut a, &helper, None);
}

/// The web client's Stop: `bye` and its peer connections closed, then the HTTP stop, which
/// reaches the runner inside `SCTP_STOP_RACE_GRACE` after the association died.
#[test]
fn a_browser_stop_closes_its_peer_first_and_the_game_still_quits() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut a, mut helper) = running_620("end-quit-browser");
    session.send_signal(SignalMsg::Bye);
    close_as_a_browser(&mut session, &mut a);
    session.pump(&mut a, Duration::from_millis(300), |_, _| false);
    session.stop.store(true, Ordering::SeqCst);
    assert_eq!(helper.command(&mut session, &mut a), "quit 620");
    synced_then_ended(session, &mut a, &helper, None);
}

/// The peer goes and no stop follows (a closed tab): the session holds for the peer-rejoin
/// grace (amendment 92) and only then ends, quitting the game for it like any other end.
#[test]
fn a_peer_that_leaves_with_no_stop_still_has_its_game_quit() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut a, mut helper) = running_620("end-quit-gone");
    close_as_a_browser(&mut session, &mut a);
    assert!(
        !session.pump(&mut a, Duration::from_secs(3), |s, _| s.ended.is_some()),
        "the session ended without the peer-rejoin grace: {:?}",
        session.ended
    );
    assert_eq!(
        helper.command_within(&mut session, &mut a, Duration::from_secs(20)),
        "quit 620"
    );
    synced_then_ended(
        session,
        &mut a,
        &helper,
        Some("peer disconnected: WebRTC data channel closed"),
    );
}

#[test]
fn an_in_place_swap_quits_the_game_waits_for_its_sync_and_launches_the_next() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut a, mut helper) = on_620("in-place");
    assert_eq!(helper.command(&mut session, &mut a), "quit 620");
    // A going away is the swap, not the player quitting.
    helper.launch_state("game_exited");
    helper.say(
        r#"{"type":"command_done","v":1,"command":"quit","appid":620,"ok":true,"cloud_synced":true}"#,
    );
    assert_eq!(helper.command(&mut session, &mut a), "launch 730");
    helper.say(r#"{"type":"command_done","v":1,"command":"launch","appid":730,"ok":true}"#);
    let swapped = session.pump(&mut a, Duration::from_secs(5), |s, _| s.swapped);
    assert!(swapped, "no swap complete");
    let swapping = after(&session.log, 0, |e| matches!(e, SessionEvent::Swapping)).unwrap();
    let done = after(&session.log, swapping, |e| {
        matches!(e, SessionEvent::SwapDone)
    })
    .unwrap();
    let booting = after(&session.log, done, |e| {
        matches!(e, SessionEvent::AppBooting)
    })
    .expect("app booting after swap complete");
    assert!(session.ended.is_none());
    assert!(!session
        .log
        .iter()
        .any(|e| matches!(e, SessionEvent::StoppingWith(_) | SessionEvent::Held)));
    helper.say(r#"{"type":"game_window","v":1,"on_screen":true}"#);
    assert!(session.pump(&mut a, Duration::from_secs(5), |s, _| {
        s.log
            .iter()
            .skip(booting)
            .any(|e| matches!(e, SessionEvent::AppPresented))
    }));
    end(session, &mut a);
}

/// #809: a swap to an app in another container (not the in-place quick switch) quits the
/// running game and waits for Steam's exit sync before the outgoing container is stopped; the
/// exit the quit makes the helper report is not read as the player quitting.
#[test]
fn a_container_swap_quits_the_running_game_and_waits_for_its_sync_before_stopping_it() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut a, mut helper) = running_620("swap-quit");
    // No container for the incoming generation: the test source has no Wayland socket for an
    // app container's compositor to announce, so a swap to one would only roll back at the
    // compositor wait, before the stop under test.
    session
        .swap
        .send(SwapRequest {
            container: None,
            in_place: false,
        })
        .unwrap();
    assert_eq!(helper.command(&mut session, &mut a), "quit 620");
    let resolved = |s: &Session| {
        s.swapped
            || s.log
                .iter()
                .any(|e| matches!(e, SessionEvent::SwapRolledBack(_)))
    };
    // The sync runs: the swap must not get past the container stop.
    assert!(!session.pump(&mut a, Duration::from_millis(1500), |s, _| resolved(s)));
    helper.launch_state("game_exited");
    helper.say(
        r#"{"type":"command_done","v":1,"command":"quit","appid":620,"ok":true,"cloud_synced":true}"#,
    );
    assert!(
        session.pump(&mut a, Duration::from_secs(30), |s, _| resolved(s)),
        "the swap never resolved after the sync"
    );
    session.pump(&mut a, Duration::from_millis(500), |_, _| false);
    assert!(session.ended.is_none(), "ended: {:?}", session.ended);
    assert!(!session
        .log
        .iter()
        .any(|e| matches!(e, SessionEvent::StoppingWith(_) | SessionEvent::Held)));
    end(session, &mut a);
}

/// #809: nothing is quit before the replacement's compositor is up, so a swap that rolls back
/// there (this harness's test source never announces an app container's Wayland socket, so
/// the wait times out) costs the running game nothing.
#[test]
fn a_container_swap_that_rolls_back_at_the_compositor_wait_quits_nothing() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut a, mut helper) = running_620("swap-rollback");
    session
        .swap
        .send(SwapRequest {
            container: Some(app("-applaunch 730")),
            in_place: false,
        })
        .unwrap();
    let no_command = |helper: &mut FakeHelper| {
        let mut line = String::new();
        !matches!(helper.reader.read_line(&mut line), Ok(n) if n > 0)
    };
    // The compositor wait is under way; a quit sent now would reach the helper at once.
    session.pump(&mut a, Duration::from_secs(2), |_, _| false);
    assert!(
        no_command(&mut helper),
        "a command reached the helper before the new compositor was up"
    );
    let rolled_back = session.pump(&mut a, Duration::from_secs(40), |s, _| {
        s.log
            .iter()
            .any(|e| matches!(e, SessionEvent::SwapRolledBack(_)))
    });
    assert!(rolled_back, "the swap never rolled back");
    assert!(
        no_command(&mut helper),
        "a command reached the helper in the rolled-back swap"
    );
    assert!(!session.swapped);
    let video = rtp(&a.video);
    session.pump(&mut a, Duration::from_secs(1), |_, _| false);
    assert!(
        rtp(&a.video) > video,
        "the stream stopped after the rollback"
    );
    assert!(session.ended.is_none(), "ended: {:?}", session.ended);
    // The game still runs, so the session's own end is the first thing to quit it.
    session.stop.store(true, Ordering::SeqCst);
    assert_eq!(helper.command(&mut session, &mut a), "quit 620");
    synced_then_ended(session, &mut a, &helper, None);
}

#[test]
fn an_in_place_swap_whose_next_game_cannot_launch_ends_the_session() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut a, mut helper) = on_620("in-place-fails");
    assert_eq!(helper.command(&mut session, &mut a), "quit 620");
    helper.say(
        r#"{"type":"command_done","v":1,"command":"quit","appid":620,"ok":true,"cloud_synced":false}"#,
    );
    assert_eq!(helper.command(&mut session, &mut a), "launch 730");
    helper.say(r#"{"type":"command_done","v":1,"command":"launch","appid":730,"ok":false}"#);
    let ended = session.pump(&mut a, Duration::from_secs(20), |s, _| s.ended.is_some());
    assert!(ended);
    assert!(matches!(
        session.ended,
        Some(SessionEvent::Stopped {
            detail: Some("game exited"),
            ..
        })
    ));
    assert!(!session.swapped);
    assert!(!session
        .log
        .iter()
        .any(|e| matches!(e, SessionEvent::SwapRolledBack(_))));
    assert_eq!(byes(&session.log), 1);
    session.thread.take().unwrap().join().unwrap();
}

#[test]
fn an_in_place_swap_without_a_connected_helper_swaps_the_container() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session) = steam_session(
        "in-place-no-helper",
        SessionKind::Play,
        "-applaunch 620",
        Duration::from_secs(60),
    );
    let mut a = Peer::new();
    assert!(session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)));
    session
        .swap
        .send(SwapRequest {
            container: Some(app("-applaunch 730")),
            in_place: true,
        })
        .unwrap();
    let resolved = session.pump(&mut a, Duration::from_secs(30), |s, _| {
        s.swapped
            || s.log
                .iter()
                .any(|e| matches!(e, SessionEvent::SwapRolledBack(_)))
    });
    assert!(resolved, "the container swap never resolved");
    assert!(session.ended.is_none());
    end(session, &mut a);
}

/// A claim with no `kind` (the switch off) on game 730, the game running.
fn kindless_730(tag: &str) -> (tempfile::TempDir, Session, Peer, FakeHelper, usize) {
    let (runtime, mut session) =
        steam_session(tag, SessionKind::Parked, "-silent", Duration::from_secs(60));
    session.mute = true;
    let mut nobody = Peer::new();
    session.pump(&mut nobody, Duration::from_secs(2), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Running))
    });
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    session.mute = false;
    let adopted_at = adopt_as(&mut session, "-applaunch 730", None);
    let mut b = Peer::new();
    assert_eq!(helper.command(&mut session, &mut b), "launch 730");
    assert!(session.pump(&mut b, Duration::from_secs(20), |_, p| streaming(p)));
    helper.launch_state("game_running");
    (runtime, session, b, helper, adopted_at)
}

/// The switch off: the control plane claims the parked runtime with no `kind`. That session's
/// game exit ends it as before #759 (#758's stopping, bye, stopped), and nothing is held.
/// #810: the stop waits for the game's exit cloud sync first. The player already quit, so the
/// helper is asked to `quit` only to wait on the sync it has been tailing; the container goes
/// after its answer, not before.
#[test]
fn a_claim_without_kind_ends_on_its_game_exit_after_the_cloud_sync() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut b, mut helper, adopted_at) = kindless_730("kindless");
    helper.launch_state("game_exited");
    assert_eq!(helper.command(&mut session, &mut b), "quit 730");
    // The helper is still waiting on Steam's upload: the source has not been stopped.
    assert!(
        !session.pump(&mut b, Duration::from_secs(2), |s, _| s.ended.is_some()),
        "ended before the cloud sync: {:?}",
        session.ended
    );
    let stopping = after(&session.log, adopted_at, |e| {
        matches!(e, SessionEvent::StoppingWith("game exited"))
    })
    .expect("stopping / game exited");
    assert!(
        matches!(
            session.log.get(stopping + 1),
            Some(SessionEvent::Signaling(SignalMsg::Bye))
        ),
        "bye right after the stopping, before the wait: {:?}",
        &session.log[stopping..]
    );
    helper.say(
        r#"{"type":"command_done","v":1,"command":"quit","appid":730,"ok":true,"cloud_synced":true}"#,
    );
    let ended = session.pump(&mut b, Duration::from_secs(20), |s, _| s.ended.is_some());
    assert!(ended, "the game exit did not end the session");
    assert!(
        matches!(
            session.ended,
            Some(SessionEvent::Stopped {
                detail: Some("game exited"),
                ..
            })
        ),
        "{:?}",
        session.ended
    );
    assert!(!session.log.iter().any(|e| matches!(e, SessionEvent::Held)));
    assert_eq!(byes(&session.log), 1);
    session.thread.take().unwrap().join().unwrap();
}

/// #810: a title with Steam Cloud off writes no exit sync; the helper says so, and the end
/// does not wait for the bound.
#[test]
fn a_game_exit_with_no_cloud_sync_ends_as_soon_as_the_helper_says_so() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut b, mut helper, _) = kindless_730("kindless-nocloud");
    helper.launch_state("game_exited");
    assert_eq!(helper.command(&mut session, &mut b), "quit 730");
    helper.say(
        r#"{"type":"command_done","v":1,"command":"quit","appid":730,"ok":true,"cloud_synced":false,"cloud_sync_started":false}"#,
    );
    let started = Instant::now();
    assert!(session.pump(&mut b, Duration::from_secs(20), |s, _| s.ended.is_some()));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "waited for the bound: {:?}",
        started.elapsed()
    );
    assert!(matches!(
        session.ended,
        Some(SessionEvent::Stopped {
            detail: Some("game exited"),
            ..
        })
    ));
    session.thread.take().unwrap().join().unwrap();
}

struct NoSound;

impl crate::session::teardown::Sidecar for NoSound {
    fn server_uri(&self) -> String {
        "unix:/nonexistent/native".into()
    }
    fn socket_dir(&self) -> std::path::PathBuf {
        "/nonexistent".into()
    }
    fn adopt_budget(&mut self, _: crate::session::teardown::RetryBudget) {}
    fn stop(&mut self) {}
}

/// A swap's replacement that shares a Steam home, at the point the swap launches it. The
/// spec's network is one the launch refuses before it asks the engine for anything, so an
/// error that names it came from past the mount check.
struct SharingSource {
    source: crate::session::source::AppSource,
    _res: crate::session::source::SessionResources,
    shared: std::path::PathBuf,
    outside: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

impl SharingSource {
    fn new(tag: &str) -> Self {
        Self::with_session_root(tag, None)
    }

    /// `session_root`: a root other than the one the mounts are under.
    fn with_session_root(tag: &str, session_root: Option<&str>) -> Self {
        use crate::session::source::{AppSource, SessionResources};
        crate::session::home::ENGINE_FOR_TEST.set(Some(crate::buildinfo::EngineIdentity {
            engine: Some("podman".into()),
            engine_version: None,
            engine_mode: Some("rootless".into()),
        }));
        let dir = tempfile::tempdir().unwrap();
        let homes = dir.path().join("homes");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let shared = homes.join("u/steam/.local/share/Steam");
        std::fs::create_dir_all(&shared).unwrap();
        let mut cfg = super::host_cfg(false);
        cfg.home_root = session_root.unwrap_or(homes.to_str().unwrap()).to_string();
        let spec = ContainerSpec {
            image: "desktop".into(),
            network: Some("refused-by-the-test".into()),
            mounts: vec![
                format!("{}:/home/quasar:rw", homes.join("u/kde").display()),
                format!("{}:/home/quasar/.local/share/Steam:rw", shared.display()),
            ],
            ..Default::default()
        };
        let res = SessionResources::with_sidecar(tag, Box::new(NoSound));
        let sink = format!("{tag}-{}", std::process::id());
        let mut source =
            AppSource::new(&cfg, tag, &sink, &sink, &res, Some(spec)).expect("app source");
        source.defer_app_launch();
        source.on_bus_message(&gstreamer::message::Application::new(
            gstreamer::Structure::builder("wayland.src")
                .field("WAYLAND_DISPLAY", "wayland-test")
                .build(),
        ));
        assert!(source.compositor_socket_ready());
        SharingSource {
            source,
            _res: res,
            shared,
            outside,
            _dir: dir,
        }
    }

    fn make_shared_mount_invalid(&self) {
        std::fs::remove_dir(&self.shared).unwrap();
        std::os::unix::fs::symlink(&self.outside, &self.shared).unwrap();
    }

    fn launch(&mut self) -> String {
        self.source.launch_deferred_app();
        self.source.take_launch_error().expect("a launch error")
    }
}

const NOT_USABLE: &str = "the shared library folder .local/share/Steam is not usable";

/// Both texts come only from `ContainerRuntime::run`.
fn reached_the_runtime(error: &str) -> bool {
    error.contains("refused-by-the-test") || error.contains("unverified host mounts")
}

#[test]
fn nested_mount_is_validated_at_launch() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut sharing = SharingSource::new("nested-swap");
    sharing.make_shared_mount_invalid();
    let error = sharing.launch();
    assert!(error.contains(NOT_USABLE), "{error}");
}

#[test]
fn nested_mount_is_validated_at_relaunch() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut sharing = SharingSource::new("nested-relaunch");
    let first = sharing.launch();
    assert!(reached_the_runtime(&first), "{first}");
    sharing.make_shared_mount_invalid();
    let error = sharing.source.relaunch_app().unwrap_err();
    assert!(error.contains(NOT_USABLE), "{error}");
}

#[test]
fn valid_nested_mount_launches_and_relaunches() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut sharing = SharingSource::new("nested-plain");
    let first = sharing.launch();
    assert!(reached_the_runtime(&first), "{first}");
    let again = sharing.source.relaunch_app().unwrap_err();
    assert!(reached_the_runtime(&again), "{again}");
}

/// The session's own root is another one, and the root comes with the spec the container
/// was given last.
#[test]
fn nested_mount_is_validated_under_the_root_of_the_spec_set_last() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut sharing = SharingSource::with_session_root("nested-root", Some("/nonexistent"));
    let homes = sharing._dir.path().join("homes");
    let first = sharing.launch();
    assert!(reached_the_runtime(&first), "{first}");
    let mut spec = sharing.source.launch_spec().unwrap();
    spec.home_root = Some(homes.to_str().unwrap().into());
    sharing.source.set_app_spec(spec);
    sharing.make_shared_mount_invalid();
    let error = sharing.source.relaunch_app().unwrap_err();
    assert!(error.contains(NOT_USABLE), "{error}");
}

/// The swap is refused with the running game untouched: no command reaches its helper.
#[test]
fn nested_mount_is_validated_before_a_swap_quits_the_game() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut a, mut helper) = running_620("nested-before-quit");
    let dir = tempfile::tempdir().unwrap();
    let homes = dir.path().join("homes");
    let steam = homes.join("u/steam/.local/share");
    std::fs::create_dir_all(&steam).unwrap();
    std::os::unix::fs::symlink(dir.path(), steam.join("Steam")).unwrap();
    session
        .swap
        .send(SwapRequest {
            container: Some(ContainerSpec {
                image: "desktop".into(),
                home_root: Some(homes.to_str().unwrap().into()),
                mounts: vec![
                    format!("{}:/home/quasar:rw", homes.join("u/kde").display()),
                    format!(
                        "{}:/home/quasar/.local/share/Steam:rw",
                        steam.join("Steam").display()
                    ),
                ],
                ..Default::default()
            }),
            in_place: false,
        })
        .unwrap();
    let refused = |s: &Session| {
        s.log.iter().find_map(|e| match e {
            SessionEvent::SwapRolledBack(reason) => Some(reason.clone()),
            _ => None,
        })
    };
    assert!(session.pump(&mut a, Duration::from_secs(40), |s, _| refused(s).is_some()));
    // The runner's thread has no engine to name, so a root test process is refused for that.
    let reason = refused(&session).unwrap();
    assert!(
        reason.contains(NOT_USABLE) || reason.contains("engine could not be identified"),
        "{reason}"
    );
    assert_eq!(helper.sent(), Vec::<String>::new());
    assert!(session.ended.is_none(), "ended: {:?}", session.ended);
    session.stop.store(true, Ordering::SeqCst);
    assert_eq!(helper.command(&mut session, &mut a), "quit 620");
    synced_then_ended(session, &mut a, &helper, None);
}

/// After an adoption or an in-place swap the container runs another app; a rollback's
/// relaunch must hand the engine that app, not the one the container was built for.
#[test]
fn a_relaunch_after_set_app_spec_launches_the_app_the_container_now_runs() {
    use crate::session::source::{AppSource, SessionResources};
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let cfg = super::host_cfg(false);
    let res = SessionResources::with_sidecar("set-app-spec", Box::new(NoSound));
    let sink = format!("set-app-spec-{}", std::process::id());
    let mut source = AppSource::new(
        &cfg,
        "set-app-spec",
        &sink,
        &sink,
        &res,
        Some(app("-silent")),
    )
    .expect("app source");
    let flags = |source: &AppSource| {
        source
            .launch_spec()
            .map(|spec| spec.env["STEAM_STARTUP_FLAGS"].clone())
    };
    assert_eq!(flags(&source).as_deref(), Some("-silent"));
    source.set_app_spec(app("-applaunch 730"));
    assert_eq!(flags(&source).as_deref(), Some("-applaunch 730"));

    // A source with no app stays one.
    let mut bare = AppSource::new(&cfg, "set-app-spec", &sink, &sink, &res, None).expect("bare");
    bare.set_app_spec(app("-applaunch 730"));
    assert!(bare.launch_spec().is_none());
}

/// A launch asks the engine for every virtual input node of a session with two pads (#1466).
#[test]
fn a_launch_asks_for_every_pad_of_the_session() {
    use crate::session::source::{AppSource, SessionResources};
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let devices = Arc::new(VirtualDevices::over_files(dir.path(), 2));
    let announced = gst::message::Application::new(
        gst::Structure::builder("wayland.src")
            .field("WAYLAND_DISPLAY", "wayland-9")
            .build(),
    );

    let mut cfg = super::host_cfg(false);
    cfg.container = Some(app("-silent"));
    let mut res = SessionResources::with_sidecar("launch-pads", Box::new(NoSound));
    res.devices = Some(devices);
    let sink = format!("launch-pads-{}", std::process::id());
    let name = "quasar-sess-launch-pads";
    let mut source = AppSource::new(
        &cfg,
        "launch-pads",
        &sink,
        name,
        &res,
        cfg.container.clone(),
    )
    .expect("app source");
    let input_nodes: Vec<_> = launched_devices(|| source.on_bus_message(&announced))
        .iter()
        .filter_map(|node| node.strip_prefix(dir.path()).ok())
        .map(|name| name.display().to_string())
        .collect();
    assert_eq!(input_nodes, ["keyboard", "mouse", "pad0", "pad1"]);
}

// Amendment 59: a restream whose session the agent gave up on while it ran (its deadline,
// a stop) launches no game into the home being torn down.
#[test]
fn a_restream_whose_session_stops_meanwhile_launches_no_game() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (runtime, mut session) = steam_session(
        "restream-stopped",
        SessionKind::Parked,
        "-silent",
        Duration::from_secs(60),
    );
    session.mute = true;
    let mut nobody = Peer::new();
    assert!(session.pump(&mut nobody, Duration::from_secs(10), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Running))
    }));
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    session.mute = false;
    let _pause = Pause::set(&crate::session::runner::RESTREAM_PAUSE_MS, 400);
    let mut stream = super::host_cfg(false).stream;
    stream.bitrate_kbps /= 2;
    let at = adopt_restreamed(&mut session, stream);
    session.pump(&mut nobody, Duration::from_millis(150), |_, _| false);
    session.stop.store(true, Ordering::SeqCst);
    let ended = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.ended.is_some()
    });
    assert!(ended, "the runner never ended");
    session.thread.take().unwrap().join().unwrap();
    assert!(
        session
            .log
            .iter()
            .skip(at)
            .any(|e| matches!(e, SessionEvent::Restreamed(Ok(_)))),
        "the restream finished: {:?}",
        &session.log[at..]
    );
    assert!(
        !session
            .log
            .iter()
            .skip(at)
            .any(|e| matches!(e, SessionEvent::Starting)),
        "the adoption went on after the stop"
    );
    let sent = helper.sent();
    assert!(
        !sent.iter().any(|c| c.starts_with("launch")),
        "a game was launched: {sent:?}"
    );
}

// A held runtime's transport served a viewer who left. A restream gives the adopting
// session a new one, so when that viewer leaves the session ends (its game quits), rather
// than being read as the old viewer's association dying.
#[test]
fn a_restreamed_adoptions_viewer_leaving_ends_the_session() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut a, mut helper) = running_620("restream-leave");
    helper.launch_state("game_exited");
    assert!(session.pump(&mut a, Duration::from_secs(5), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Held))
    }));
    drop(a);
    let mut stream = super::host_cfg(false).stream;
    stream.bitrate_kbps /= 2;
    adopt_restreamed(&mut session, stream);
    let mut b = Peer::new();
    assert_eq!(helper.command(&mut session, &mut b), "launch 730");
    assert!(session.pump(&mut b, Duration::from_secs(20), |_, p| streaming(p)));
    helper.launch_state("game_running");
    close_as_a_browser(&mut session, &mut b);
    assert_eq!(
        helper.command_within(&mut session, &mut b, Duration::from_secs(20)),
        "quit 730",
        "the viewer leaving was read as the old viewer's transport closing"
    );
    helper.launch_state("game_exited");
    helper.say(
        r#"{"type":"command_done","v":1,"command":"quit","appid":730,"ok":true,"cloud_synced":true}"#,
    );
    let ended = session.pump(&mut b, Duration::from_secs(20), |s, _| s.ended.is_some());
    assert!(ended, "the session never ended after its viewer left");
    session.thread.take().unwrap().join().unwrap();
}

/// Hand the runtime to a play session whose stream differs from it (amendment 59).
fn adopt_restreamed(session: &mut Session, stream: crate::session::StreamParams) -> usize {
    let at = session.log.len();
    session.active_id = format!("{}-adopted-{at}", session.id);
    session
        .adopt
        .send(AdoptRequest {
            session_id: session.active_id.clone(),
            kind: Some(SessionKind::Play),
            container: Some(app("-applaunch 730")),
            idle_timeout: Duration::from_secs(60),
            app_boot_timeout: Some(Duration::from_secs(300)),
            restream: Some(stream),
            retransport: false,
            webtransport: None,
            commit: None,
        })
        .unwrap();
    at
}

/// The test session's stream with another H.264 profile: an encoder rebuild, (c). The
/// software encoder emits constrained-baseline either way, so every peer decodes it.
fn other_profile(n: usize) -> crate::session::StreamParams {
    let mut stream = super::host_cfg(false).stream;
    if n.is_multiple_of(2) {
        stream.h264_profile = "main".into();
    }
    stream.bitrate_kbps = 1500 + 100 * n as u32;
    stream
}

/// The runner's answer to a restream, once it reached the log: the helper's `launch`
/// can arrive before the event does.
fn await_restreamed(session: &mut Session, peer: &mut Peer, from: usize) -> Option<Duration> {
    session.pump(peer, Duration::from_secs(5), |s, _| {
        s.log
            .iter()
            .skip(from)
            .any(|e| matches!(e, SessionEvent::Restreamed(_)))
    });
    restreamed_ok(&session.log, from)
}

fn restreamed_ok(log: &[SessionEvent], from: usize) -> Option<Duration> {
    log.iter().skip(from).find_map(|e| match e {
        SessionEvent::Restreamed(Ok(took)) => Some(*took),
        _ => None,
    })
}

// Amendment 59 (c): the parked runtime's encode pipeline is replaced under the warm
// source, and the claim's viewer streams on the new tail.
#[test]
fn a_claim_with_another_h264_profile_rebuilds_the_encoder_and_streams_on_it() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (runtime, mut session) = steam_session(
        "rebuild",
        SessionKind::Parked,
        "-silent",
        Duration::from_secs(60),
    );
    session.mute = true;
    let mut nobody = Peer::new();
    assert!(session.pump(&mut nobody, Duration::from_secs(10), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Running))
    }));
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    session.mute = false;
    let adopted_at = adopt_restreamed(&mut session, other_profile(0));
    let mut b = Peer::new();
    assert_eq!(helper.command(&mut session, &mut b), "launch 730");
    let took = await_restreamed(&mut session, &mut b, adopted_at).expect("the rebuild answered Ok");
    eprintln!("encoder rebuild took {} ms", took.as_millis());
    assert!(
        session.pump(&mut b, Duration::from_secs(20), |_, p| streaming(p)),
        "the claim's viewer never streamed on the rebuilt encoder"
    );
    assert_one_session_start(&session.log, adopted_at);
    end(session, &mut b);
}

// Ten rebuilds on one runtime, each adopted by a new viewer after a game exit: every one
// streams, and none leaves the runtime unable to take the next.
#[test]
fn ten_encoder_rebuilds_on_one_runtime_each_stream() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    // In its own process: the suite's other threads allocate while it runs, and their memory
    // is in this process's RSS (#1184).
    if std::env::var_os("QUASAR_REBUILD_RSS_CHILD").is_none() {
        // This process may already hold the container-ownership lease; the child needs its own.
        let state = tempfile::tempdir().unwrap();
        let name = "session::pipeline::takeover_tests::warm_steam::ten_encoder_rebuilds_on_one_runtime_each_stream";
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("QUASAR_REBUILD_RSS_CHILD", "1")
            .env("NODE_SECRET_PATH", state.path().join("secret"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        eprint!("{stdout}{}", String::from_utf8_lossy(&out.stderr));
        assert!(
            out.status.success(),
            "the rebuild series failed: {}",
            out.status
        );
        // `--exact` on a stale name runs nothing and exits 0.
        assert!(
            stdout.contains(&format!("test {name} ... "))
                && stdout.contains("test result: ok. 1 passed;"),
            "the child did not run {name}"
        );
        return;
    }
    let (runtime, mut session) = steam_session(
        "rebuild10",
        SessionKind::Play,
        "-applaunch 620",
        Duration::from_secs(60),
    );
    let mut viewer = Peer::new();
    assert!(session.pump(&mut viewer, Duration::from_secs(20), |_, p| streaming(p)));
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    let mut took = Vec::new();
    // A leaked encode pipeline keeps its streaming threads, its fds and its memory.
    let threads = || std::fs::read_dir("/proc/self/task").map_or(0, |d| d.count());
    let fds = || std::fs::read_dir("/proc/self/fd").map_or(0, |d| d.count());
    // glibc keeps freed memory in its arenas: untrimmed, RSS climbed 0.6-2.7 MiB per rebuild
    // through 30 rebuilds while live heap grew ~70 KiB per rebuild (#1184). Trimmed, it
    // counts only pages still in use.
    let rss_mib = || {
        crate::memstat::trim();
        crate::memstat::rss_kib().unwrap_or(0) / 1024
    };
    let mut counts = Vec::new();
    let mut open = Vec::new();
    let mut rss = Vec::new();
    for n in 0..10 {
        helper.launch_state("game_running");
        helper.launch_state("game_exited");
        let held_from = session.log.len();
        assert!(
            session.pump(&mut viewer, Duration::from_secs(5), |s, _| {
                s.log
                    .iter()
                    .skip(held_from)
                    .any(|e| matches!(e, SessionEvent::Held))
            }),
            "flip {n}: the game exit did not hold the runtime"
        );
        drop(viewer);
        let adopted_at = adopt_restreamed(&mut session, other_profile(n));
        viewer = Peer::new();
        assert_eq!(helper.command(&mut session, &mut viewer), "launch 730");
        took.push(
            await_restreamed(&mut session, &mut viewer, adopted_at)
                .unwrap_or_else(|| panic!("flip {n}: {:?}", &session.log[adopted_at..])),
        );
        assert!(
            session.pump(&mut viewer, Duration::from_secs(20), |_, p| streaming(p)),
            "flip {n}: the new viewer never streamed"
        );
        counts.push(threads());
        open.push(fds());
        rss.push(rss_mib());
    }
    let ms: Vec<u128> = took.iter().map(Duration::as_millis).collect();
    eprintln!(
        "encoder rebuild times (ms): {ms:?}; after each: threads {counts:?}, fds {open:?}, \
         trimmed RSS MiB {rss:?}"
    );
    // The first flips settle thread pools; past that the count must not climb per flip.
    let (early, late) = (counts[2], counts[9]);
    assert!(
        late <= early + 4,
        "threads climb across rebuilds (a pipeline leaks): {counts:?}"
    );
    assert!(
        open[9] <= open[2] + 8,
        "fds climb across rebuilds: {open:?}"
    );
    // Measured 2-6 MiB from rebuild 2 to 9 over 20 runs, idle and under stress-ng; a leak at
    // 3.5 MiB per rebuild or more crosses 24.
    assert!(rss[9] <= rss[2] + 24, "RSS climbs across rebuilds: {rss:?}");
    end(session, &mut viewer);
}

/// A parked runtime, its helper connected, nobody watching yet.
fn parked_runtime(tag: &str) -> (tempfile::TempDir, Session, FakeHelper) {
    let (runtime, mut session) =
        steam_session(tag, SessionKind::Parked, "-silent", Duration::from_secs(60));
    session.mute = true;
    let mut nobody = Peer::new();
    assert!(session.pump(&mut nobody, Duration::from_secs(10), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Running))
    }));
    let helper = FakeHelper::connect(runtime.path(), &session.id);
    session.mute = false;
    (runtime, session, helper)
}

fn terminals(log: &[SessionEvent], from: usize) -> usize {
    log.iter()
        .skip(from)
        .filter(|e| matches!(e, SessionEvent::Stopped { .. } | SessionEvent::Failed(_)))
        .count()
}

// A codec change with a smaller size: the new encoder is built at the size the compositor
// was built with (its caps are fixed), and the claim still streams.
#[test]
fn a_rebuild_with_a_smaller_size_builds_at_the_built_size_and_streams() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut helper) = parked_runtime("rebuild-smaller");
    let mut to = other_profile(0);
    (to.width, to.height) = (160, 120);
    let at = adopt_restreamed(&mut session, to);
    let mut b = Peer::new();
    assert_eq!(helper.command(&mut session, &mut b), "launch 730");
    assert!(
        restreamed_ok(&session.log, at).is_some(),
        "{:?}",
        &session.log[at..]
    );
    assert!(
        session.pump(&mut b, Duration::from_secs(20), |_, p| streaming(p)),
        "the smaller claim never streamed on the rebuilt encoder"
    );
    end(session, &mut b);
}

// A caps failure on the new encoder answers `encoder`, one terminal report, and nothing of
// the adoption after it. It arrives as a `not-negotiated` flow, which a Vulkan encoder's
// failed device-memory allocation also produces, so it is not remembered (amendment 59).
#[test]
fn a_rebuild_whose_caps_fail_answers_an_encoder_failure_that_is_not_remembered() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut helper) = parked_runtime("rebuild-caps");
    crate::session::runner::REBUILD_BREAK_CAPS.store(true, Ordering::Relaxed);
    let at = adopt_restreamed(&mut session, other_profile(0));
    let mut nobody = Peer::new();
    let ended = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.ended.is_some()
    });
    crate::session::runner::REBUILD_BREAK_CAPS.store(false, Ordering::Relaxed);
    assert!(ended, "the runner never ended: {:?}", &session.log[at..]);
    let failure = session.log.iter().skip(at).find_map(|e| match e {
        SessionEvent::Restreamed(Err(f)) => Some(f.clone()),
        _ => None,
    });
    let failure = failure.expect("the rebuild answered");
    assert_eq!(
        (failure.step, failure.deterministic),
        ("encoder", false),
        "{failure:?}"
    );
    assert_eq!(terminals(&session.log, at), 1, "{:?}", &session.log[at..]);
    assert!(!session
        .log
        .iter()
        .skip(at)
        .any(|e| matches!(e, SessionEvent::Starting)));
    assert!(!helper.sent().iter().any(|c| c.starts_with("launch")));
    session.thread.take().unwrap().join().unwrap();
}

// The agent's deadline (a stop) landing mid-rebuild, with the old encoder gone and the new
// one not built: `deadline`, one terminal report, no game launched.
#[test]
fn a_deadline_mid_rebuild_ends_the_runtime_once_and_launches_nothing() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut helper) = parked_runtime("rebuild-deadline");
    let _pause = Pause::set(&crate::session::runner::REBUILD_PAUSE_MS, 400);
    let at = adopt_restreamed(&mut session, other_profile(0));
    let mut nobody = Peer::new();
    session.pump(&mut nobody, Duration::from_millis(150), |_, _| false);
    session.stop.store(true, Ordering::SeqCst);
    let ended = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.ended.is_some()
    });
    assert!(ended, "the runner never ended");
    assert!(
        session.log.iter().skip(at).any(|e| matches!(
            e,
            SessionEvent::Restreamed(Err(f)) if f.step == "deadline" && !f.deterministic
        )),
        "{:?}",
        &session.log[at..]
    );
    assert_eq!(terminals(&session.log, at), 1, "{:?}", &session.log[at..]);
    assert!(!helper.sent().iter().any(|c| c.starts_with("launch")));
    session.thread.take().unwrap().join().unwrap();
}

// A stop before the rebuild starts: nothing of the adoption runs.
#[test]
fn a_stop_before_a_rebuild_starts_launches_nothing() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (_runtime, mut session, mut helper) = parked_runtime("rebuild-stopped");
    let _pause = Pause::set(&crate::session::runner::RESTREAM_PAUSE_MS, 400);
    let at = adopt_restreamed(&mut session, other_profile(0));
    let mut nobody = Peer::new();
    session.pump(&mut nobody, Duration::from_millis(150), |_, _| false);
    session.stop.store(true, Ordering::SeqCst);
    let ended = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.ended.is_some()
    });
    assert!(ended, "the runner never ended");
    assert_eq!(terminals(&session.log, at), 1, "{:?}", &session.log[at..]);
    assert!(!session
        .log
        .iter()
        .skip(at)
        .any(|e| matches!(e, SessionEvent::Starting)));
    assert!(!helper.sent().iter().any(|c| c.starts_with("launch")));
    session.thread.take().unwrap().join().unwrap();
}

// The old viewer's late answer after a rebuild is stale: the new transports inherited its
// displaced ufrag, so it costs no replacement and the new viewer keeps streaming.
#[test]
fn the_old_viewers_late_answer_after_a_rebuild_is_stale() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (runtime, mut session) = steam_session(
        "rebuild-stale",
        SessionKind::Play,
        "-applaunch 620",
        Duration::from_secs(60),
    );
    let mut a = Peer::new();
    assert!(session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)));
    let old_answer = session.answers[0]
        .clone()
        .expect("the first viewer answered");
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    helper.launch_state("game_running");
    helper.launch_state("game_exited");
    assert!(session.pump(&mut a, Duration::from_secs(5), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Held))
    }));
    drop(a);
    let at = adopt_restreamed(&mut session, other_profile(0));
    let mut b = Peer::new();
    assert_eq!(helper.command(&mut session, &mut b), "launch 730");
    assert!(await_restreamed(&mut session, &mut b, at).is_some());
    assert!(session.pump(&mut b, Duration::from_secs(20), |_, p| streaming(p)));
    let offers = session.offers;
    session.send_signal(SignalMsg::answer(
        old_answer,
        Some(crate::session::signaling::PcId::Video),
    ));
    session.pump(&mut b, Duration::from_secs(2), |_, _| false);
    assert_eq!(session.offers, offers, "the stale answer cost a transport");
    assert!(
        session.pump(&mut b, Duration::from_secs(5), |_, p| streaming(p)),
        "the new viewer stopped streaming"
    );
    end(session, &mut b);
}

// ── amendment 106 (d): an adoption moves the runtime to the play session's transport ──

const PLAY: &str = "takeover-play-1214";

/// The test registry, with the play session assigned WebTransport as `session_assign` does it.
fn play_assigned_webtransport() -> (Arc<crate::webtransport::Registry>, super::WtRegistry) {
    let registry = Arc::new(crate::webtransport::Registry::default());
    registry.assign(
        PLAY,
        "00",
        std::time::SystemTime::now() + Duration::from_secs(60),
    );
    *crate::webtransport::TEST_REGISTRY.lock().unwrap() = Some(registry.clone());
    // As the agent's `begin_restream` does before it sends the adoption.
    assert!(registry.begin_adoption(PLAY));
    (registry, super::WtRegistry)
}

fn adopt_onto(
    session: &mut Session,
    restream: Option<crate::session::StreamParams>,
    pyrowave: Option<crate::webtransport::PyroWaveGrant>,
) -> usize {
    let at = session.log.len();
    session
        .adopt
        .send(AdoptRequest {
            session_id: session.active_id.clone(),
            kind: Some(SessionKind::Play),
            container: Some(app("-applaunch 730")),
            idle_timeout: Duration::from_secs(60),
            app_boot_timeout: Some(Duration::from_secs(300)),
            restream,
            retransport: true,
            webtransport: Some(crate::session::runner::WtAdopt {
                session_id: PLAY.to_string(),
                pyrowave,
            }),
            commit: None,
        })
        .unwrap();
    at
}

/// The sender the play session's client reaches, once the restream answered `Ok`.
fn play_sender(
    session: &mut Session,
    registry: &crate::webtransport::Registry,
    at: usize,
) -> Arc<crate::webtransport::Media> {
    let mut nobody = Peer::new();
    assert!(
        await_restreamed(session, &mut nobody, at).is_some(),
        "the adoption did not answer Ok: {:?}",
        &session.log[at..]
    );
    assert!(
        registry.media_of(PLAY).is_none(),
        "the sender was served before the agent committed the adoption"
    );
    registry.commit_adoption(PLAY);
    let media = registry
        .media_of(PLAY)
        .expect("no WebTransport sender under the play session's id");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !media.ready() {
        assert!(
            Instant::now() < deadline,
            "the sender never got the live caps"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    media
}

// Amendment 106 (d) on a WebRTC park: the play session's sender is attached on the live encode
// chain under the play id, and its client attaches.
#[test]
fn a_webtransport_claim_attaches_a_sender_to_a_webrtc_park_under_the_play_id() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (registry, _wt) = play_assigned_webtransport();
    let (_runtime, mut session, _helper) = parked_runtime("retransport");
    let at = adopt_onto(&mut session, None, None);
    let media = play_sender(&mut session, &registry, at);
    assert!(registry.media_of(&session.id).is_none());
    let _client = media
        .attach(false, Duration::ZERO)
        .expect("the play session's client attaches");
    end(session, &mut Peer::new());
}

// #1197: when the adoption also rebuilds the encoder, (c), the new tail's sender is registered
// under the play id the client presents and its tokens sit under, never the runtime's own id.
#[test]
fn a_rebuild_adoption_registers_the_sender_under_the_play_id() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (registry, _wt) = play_assigned_webtransport();
    let (_runtime, mut session, _helper) = parked_runtime("retransport-rebuild");
    let at = adopt_onto(&mut session, Some(other_profile(0)), None);
    let media = play_sender(&mut session, &registry, at);
    assert!(
        registry.media_of(&session.id).is_none(),
        "the sender was registered under the runtime's id"
    );
    let _client = media
        .attach(false, Duration::ZERO)
        .expect("the play session's client attaches to the rebuilt tail");
    end(session, &mut Peer::new());
}

// A PyroWave adoption onto a runtime whose compositor was not built for a grant: the failure
// branch at step `transport`, without trying (d).
#[test]
fn a_pyrowave_adoption_of_a_runtime_built_without_a_grant_fails_at_transport() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (registry, _wt) = play_assigned_webtransport();
    let (_runtime, mut session, mut helper) = parked_runtime("retransport-pyrowave");
    let grant = crate::webtransport::PyroWaveGrant {
        wanted: true,
        target_kbps: 200_000,
        floor_kbps: 100_000,
        max_rtt_ms: 10,
    };
    let at = adopt_onto(&mut session, None, Some(grant));
    let mut nobody = Peer::new();
    session.pump(&mut nobody, Duration::from_secs(5), |s, _| {
        s.log
            .iter()
            .skip(at)
            .any(|e| matches!(e, SessionEvent::Restreamed(_)))
    });
    assert!(
        session.log.iter().skip(at).any(|e| matches!(
            e,
            SessionEvent::Restreamed(Err(f)) if f.step == "transport" && !f.deterministic
        )),
        "{:?}",
        &session.log[at..]
    );
    assert!(registry.media_of(PLAY).is_none());
    assert!(!helper.sent().iter().any(|c| c.starts_with("launch")));
    let ended = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.ended.is_some()
    });
    assert!(ended, "the declined runtime never ended");
    session.thread.take().unwrap().join().unwrap();
}

// #1214 council round 2, G-1: a committed adoption's runtime ending on its own (here its stop)
// ends the play session's client as `session_ended`, and its registration, before the agent
// has heard anything: not a lost link the client would reconnect over.
#[test]
fn a_committed_adoptions_runner_ending_ends_the_play_sessions_client() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (registry, _wt) = play_assigned_webtransport();
    let (_runtime, mut session, _helper) = parked_runtime("retransport-committed-end");
    let at = adopt_onto(&mut session, None, None);
    let media = play_sender(&mut session, &registry, at);
    let client = media.attach(false, Duration::ZERO).expect("attaches");
    let expires = std::time::SystemTime::now() + Duration::from_secs(60);
    assert!(registry.add_token(PLAY, "01", expires), "live before");
    end(session, &mut Peer::new());
    assert_eq!(
        client.gone.get(),
        Some(&crate::webtransport::Gone::SessionEnded)
    );
    assert!(
        !registry.add_token(PLAY, "02", expires),
        "the play's registration outlived its runtime"
    );
}

// #1214 council round 2, G-2: a stop before (d) fails the adoption instead of answering `Ok`
// with no sender for the agent to commit.
#[test]
fn a_stop_before_the_transport_move_fails_the_adoption() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (registry, _wt) = play_assigned_webtransport();
    let (_runtime, mut session, mut helper) = parked_runtime("retransport-stopped");
    let _pause = Pause::set(&crate::session::runner::RESTREAM_PAUSE_MS, 400);
    let at = adopt_onto(&mut session, None, None);
    let mut nobody = Peer::new();
    session.pump(&mut nobody, Duration::from_millis(150), |_, _| false);
    session.stop.store(true, Ordering::SeqCst);
    let ended = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.ended.is_some()
    });
    assert!(ended, "the runner never ended");
    assert!(
        session.log.iter().skip(at).any(|e| matches!(
            e,
            SessionEvent::Restreamed(Err(f)) if f.step == "deadline"
        )),
        "{:?}",
        &session.log[at..]
    );
    assert_eq!(registry.adoption_of(PLAY), (true, false), "nothing staged");
    assert!(!helper.sent().iter().any(|c| c.starts_with("launch")));
    session.thread.take().unwrap().join().unwrap();
}

// #1214 council round 2, G-2: a listener that holds the play session but takes no sender (its
// adoption was given up) fails (d) at `transport`; the adoption never commits with nothing.
#[test]
fn a_sender_the_listener_refuses_fails_the_adoption_at_transport() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (registry, _wt) = play_assigned_webtransport();
    registry.abandon_adoption(PLAY);
    let (_runtime, mut session, _helper) = parked_runtime("retransport-refused");
    let at = adopt_onto(&mut session, None, None);
    let mut nobody = Peer::new();
    session.pump(&mut nobody, Duration::from_secs(5), |s, _| {
        s.log
            .iter()
            .skip(at)
            .any(|e| matches!(e, SessionEvent::Restreamed(_)))
    });
    assert!(
        session.log.iter().skip(at).any(|e| matches!(
            e,
            SessionEvent::Restreamed(Err(f)) if f.step == "transport"
        )),
        "{:?}",
        &session.log[at..]
    );
    let ended = session.pump(&mut nobody, Duration::from_secs(20), |s, _| {
        s.ended.is_some()
    });
    assert!(ended, "the declined runtime never ended");
    session.thread.take().unwrap().join().unwrap();
}

// #1214 council round 2, G-7: a PyroWave grant with `wanted: false` needs no branch, so it
// adopts a runtime built without a grant: the sender attaches and the grant is kept.
#[test]
fn an_unwanted_pyrowave_grant_adopts_a_runtime_built_without_one() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let (registry, _wt) = play_assigned_webtransport();
    let (_runtime, mut session, _helper) = parked_runtime("retransport-unwanted-pyrowave");
    let unwanted = crate::webtransport::PyroWaveGrant {
        wanted: false,
        ..grant()
    };
    let at = adopt_onto(&mut session, None, Some(unwanted));
    let media = play_sender(&mut session, &registry, at);
    media
        .attach(false, Duration::ZERO)
        .expect("the play session's client attaches on the standard codec");
    assert!(media.pyrowave_size().is_some(), "the grant was dropped");
    end(session, &mut Peer::new());
}

fn grant() -> crate::webtransport::PyroWaveGrant {
    crate::webtransport::PyroWaveGrant {
        wanted: true,
        target_kbps: 200_000,
        floor_kbps: 100_000,
        max_rtt_ms: 10,
    }
}

/// Assign `play` WebTransport and start its adoption, as `session_assign` and the agent's
/// `begin_restream` do.
fn assign_play(registry: &crate::webtransport::Registry, play: &str) {
    registry.assign(
        play,
        "00",
        std::time::SystemTime::now() + Duration::from_secs(60),
    );
    assert!(registry.begin_adoption(play));
}

// #1214 council S-4: a runtime whose compositor was built for a PyroWave grant keeps its raw
// PyroWave feed through a rebuild for a standard-codec WebTransport play, so a later PyroWave
// adoption of it still has a feed (before: the rebuild dropped it and that hello read
// `encoder_error`; now a missing feed would take step `transport`).
#[test]
fn a_grant_built_runtime_keeps_its_pyrowave_feed_through_a_standard_codec_rebuild() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    // The CI toolchain image ships no pyrowaveenc; register the in-tree plugin like the webtransport tests do.
    let _ = gstpyrowave::plugin_register_static();
    let (registry, _wt) = play_assigned_webtransport();
    let runtime = tempfile::tempdir().unwrap();
    std::fs::write(runtime.path().join("quasar-launch-helper"), b"").unwrap();
    let dir = runtime.path().to_str().unwrap().to_string();
    let mut session = Session::start_with("grant-built", Duration::from_secs(60), move |cfg| {
        cfg.runtime_dir = dir;
        cfg.kind = Some(SessionKind::Parked);
        cfg.container = Some(app("-silent"));
        cfg.webtransport = true;
        cfg.pyrowave = Some(grant());
    });
    session.mute = true;
    let mut nobody = Peer::new();
    assert!(session.pump(&mut nobody, Duration::from_secs(10), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Running))
    }));
    let _helper = FakeHelper::connect(runtime.path(), &session.id);
    session.mute = false;

    // A standard-codec WebTransport play claims it with an encoder rebuild, (c).
    let at = adopt_onto(&mut session, Some(other_profile(0)), None);
    play_sender(&mut session, &registry, at);

    // A PyroWave play claims it next.
    const PYRO: &str = "takeover-play-1214-pyrowave";
    assign_play(&registry, PYRO);
    let at = session.log.len();
    session
        .adopt
        .send(AdoptRequest {
            session_id: session.active_id.clone(),
            kind: Some(SessionKind::Play),
            container: Some(app("-applaunch 730")),
            idle_timeout: Duration::from_secs(60),
            app_boot_timeout: Some(Duration::from_secs(300)),
            restream: None,
            retransport: true,
            webtransport: Some(crate::session::runner::WtAdopt {
                session_id: PYRO.to_string(),
                pyrowave: Some(grant()),
            }),
            commit: None,
        })
        .unwrap();
    assert!(
        await_restreamed(&mut session, &mut nobody, at).is_some(),
        "the PyroWave adoption after the rebuild did not answer Ok: {:?}",
        &session.log[at..]
    );
    registry.commit_adoption(PYRO);
    assert!(registry.media_of(PYRO).is_some());
    end(session, &mut nobody);
}

// #1214 round 2 (must 1): the runner must not emit adopting events or launch the helper
// after queueing `Restreamed(Ok(_))` until the manager authorizes the commit decision.
#[test]
fn runner_waits_for_manager_authorization_before_launching_helper() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    for authorize in [false, true] {
        let (_runtime, mut session, mut helper) = parked_runtime("adopt-commit-gate");
        let decision =
            crate::session::runner::AdoptDecision::new(Instant::now() + Duration::from_secs(60));
        let at = session.log.len();
        let mut next = super::host_cfg(false).stream;
        next.bitrate_kbps += 500;
        session
            .adopt
            .send(AdoptRequest {
                session_id: session.active_id.clone(),
                kind: Some(SessionKind::Play),
                container: Some(app("-applaunch 730")),
                idle_timeout: Duration::from_secs(60),
                app_boot_timeout: Some(Duration::from_secs(300)),
                restream: Some(next),
                retransport: false,
                webtransport: None,
                commit: Some(decision.clone()),
            })
            .unwrap();
        let mut peer = Peer::new();
        assert!(
            await_restreamed(&mut session, &mut peer, at).is_some(),
            "restream did not answer Ok"
        );
        // Before the manager decides: no helper launch command and no adopting Starting event.
        session.pump(&mut peer, Duration::from_millis(120), |_, _| false);
        assert!(
            helper.try_command().is_none(),
            "helper launched before manager authorized (authorize={authorize})"
        );
        assert!(
            !session.log[at..]
                .iter()
                .any(|e| matches!(e, SessionEvent::Starting)),
            "Starting emitted before manager authorized (authorize={authorize}): {:?}",
            &session.log[at..]
        );

        if authorize {
            assert!(decision.claim(Instant::now()));
            decision.authorize();
            assert_eq!(
                helper.command(&mut session, &mut peer),
                "launch 730",
                "helper did not launch after manager authorized"
            );
            end(session, &mut peer);
        } else {
            decision.reject();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !session.log[at..]
                .iter()
                .any(|e| matches!(e, SessionEvent::Stopped { .. }))
            {
                assert!(Instant::now() < deadline, "rejected runner never stopped");
                session.pump(&mut peer, Duration::from_millis(20), |_, _| false);
            }
            assert!(
                helper.try_command().is_none(),
                "rejected adoption launched the helper"
            );
            assert!(
                !session.log[at..]
                    .iter()
                    .any(|e| matches!(e, SessionEvent::Starting)),
                "rejected adoption emitted Starting: {:?}",
                &session.log[at..]
            );
            session.thread.take().unwrap().join().unwrap();
        }
    }
}

fn adopt_committed(
    session: &mut Session,
    restream: Option<crate::session::StreamParams>,
    decision: &crate::session::runner::AdoptDecision,
    idle_timeout: Duration,
) -> usize {
    let at = session.log.len();
    session.active_id = format!("{}-adopted-{at}", session.id);
    session
        .adopt
        .send(AdoptRequest {
            session_id: session.active_id.clone(),
            kind: Some(SessionKind::Play),
            container: Some(app("-applaunch 730")),
            idle_timeout,
            app_boot_timeout: Some(Duration::from_secs(300)),
            restream,
            retransport: true,
            webtransport: Some(crate::session::runner::WtAdopt {
                session_id: PLAY.to_string(),
                pyrowave: None,
            }),
            commit: Some(decision.clone()),
        })
        .unwrap();
    at
}

/// A WebTransport client served right after the manager publishes the adopting session's
/// sender — before the runner finishes its post-authorization bookkeeping — must keep the
/// session across retransport, restream+retransport, and encoder rebuild+retransport.
#[test]
fn a_webtransport_client_served_between_publish_and_the_runners_reset_keeps_the_session() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut half_bitrate = super::host_cfg(false).stream;
    half_bitrate.bitrate_kbps /= 2;
    let cases = [
        ("retransport", None),
        ("restream-retransport", Some(half_bitrate)),
        ("rebuild-retransport", Some(other_profile(0))),
    ];
    for (label, restream) in cases {
        let (registry, _wt) = play_assigned_webtransport();
        let (_runtime, mut session, mut helper) = parked_runtime(label);
        session.mute = true;
        let decision =
            crate::session::runner::AdoptDecision::new(Instant::now() + Duration::from_secs(60));
        let at = adopt_committed(&mut session, restream, &decision, Duration::from_secs(60));
        let mut nobody = Peer::new();
        assert!(
            await_restreamed(&mut session, &mut nobody, at).is_some(),
            "{label}: adoption did not answer Ok"
        );
        let staged = registry.staged_of(PLAY).expect("a staged sender");
        let ownership = staged.ownership();
        assert!(ownership.lock().epoch() <= 1, "{label}");
        let client;
        {
            let mut own = ownership.lock();
            assert!(decision.claim(Instant::now()));
            // As agent.rs commit_and_authorize: publish, then authorize, under the registry lock.
            assert!(registry.commit_adoption_if(PLAY, || decision.authorize()));
            assert!(registry.media_of(PLAY).is_some(), "{label}: not published");
            // What Media::attach does under this lock for a hello served now.
            client = own.next_wt_client();
            own.wt_accepted(client);
        }
        assert_eq!(helper.command(&mut session, &mut nobody), "launch 730");
        {
            let own = ownership.lock();
            assert_eq!(
                own.epoch(),
                1,
                "{label}: one adoption reset must reach the tap's Ownership once"
            );
            assert_eq!(
                own.owner,
                crate::session::owner::Owner::Wt {
                    client,
                    left: false
                },
                "{label}: the runner's adoption reset dropped the client served after publish"
            );
            assert!(own.ever_connected, "{label}");
        }
        end(session, &mut nobody);
    }
}

/// An adopted tap's `Ownership` is the runner's (so the adoption reset reaches it), and a
/// WebTransport client attaching after adoption owns the session — for both a retransport
/// and an encoder rebuild.
#[test]
fn an_adopted_taps_ownership_is_the_runners() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    for restream in [None, Some(other_profile(0))] {
        let rebuild = restream.is_some();
        let (registry, _wt) = play_assigned_webtransport();
        let (_runtime, mut session, mut helper) = parked_runtime("adopted-tap-ownership");
        session.mute = true;
        let decision =
            crate::session::runner::AdoptDecision::new(Instant::now() + Duration::from_secs(60));
        let at = adopt_committed(&mut session, restream, &decision, Duration::from_secs(60));
        let mut nobody = Peer::new();
        assert!(await_restreamed(&mut session, &mut nobody, at).is_some());
        let ownership = registry
            .staged_of(PLAY)
            .expect("a staged sender")
            .ownership();
        assert!(ownership.lock().epoch() <= 1);
        assert!(decision.claim(Instant::now()));
        assert!(registry.commit_adoption_if(PLAY, || decision.authorize()));
        assert_eq!(helper.command(&mut session, &mut nobody), "launch 730");
        assert_eq!(
            ownership.lock().epoch(),
            1,
            "rebuild={rebuild}: the runner's reset did not reach the tap's Ownership"
        );
        let media = registry.media_of(PLAY).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !media.ready() {
            assert!(Instant::now() < deadline, "no caps");
            session.pump(&mut nobody, Duration::from_millis(20), |_, _| false);
        }
        let _client = media.attach(false, Duration::ZERO).expect("attaches");
        assert!(
            matches!(
                ownership.lock().owner,
                crate::session::owner::Owner::Wt { left: false, .. }
            ),
            "rebuild={rebuild}: {:?}",
            ownership.lock().owner
        );
        end(session, &mut nobody);
    }
}

/// A restreamed, committed adoption of a held runtime whose previous viewer's ICE failure
/// deadline is running clears that deadline, and the adopting session is not reaped.
#[test]
fn a_restreamed_adoption_ends_the_previous_viewers_failure() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let window = Duration::from_secs(10);
    let (runtime, mut session) = steam_session(
        "restream-clears-failure",
        SessionKind::Play,
        "-applaunch 620",
        window,
    );
    let mut a = Peer::new();
    assert!(session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)));
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    let said = || {
        crate::test_log::warnings()
            .iter()
            .filter(|l| l.contains("transport-ice-failed") && l.contains("video PC"))
            .count()
    };
    let before = said();
    a.stop();
    session.mute = true;
    let mut nobody = Peer::new();
    assert!(
        session.pump(&mut nobody, Duration::from_secs(45), |_, _| said() > before),
        "the runner never logged the failure"
    );
    let failed_at = Instant::now();
    helper.launch_state("game_running");
    helper.launch_state("game_exited");
    assert!(session.pump(&mut nobody, Duration::from_secs(5), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Held))
    }));
    let expired = failed_at + window + Duration::from_secs(2);
    session.pump(
        &mut nobody,
        expired.saturating_duration_since(Instant::now()),
        |s, _| s.ended.is_some(),
    );
    assert!(session.ended.is_none(), "{:?}", session.ended);

    let adopted_at = session.log.len();
    session.active_id = format!("{}-adopted-{adopted_at}", session.id);
    let decision =
        crate::session::runner::AdoptDecision::new(Instant::now() + Duration::from_secs(60));
    let mut stream = super::host_cfg(false).stream;
    stream.bitrate_kbps /= 2;
    session
        .adopt
        .send(AdoptRequest {
            session_id: session.active_id.clone(),
            kind: Some(SessionKind::Play),
            container: Some(app("-applaunch 730")),
            idle_timeout: window,
            app_boot_timeout: Some(Duration::from_secs(300)),
            restream: Some(stream),
            retransport: false,
            webtransport: None,
            commit: Some(decision.clone()),
        })
        .unwrap();
    assert!(await_restreamed(&mut session, &mut nobody, adopted_at).is_some());
    assert!(decision.claim(Instant::now()));
    assert!(decision.authorize());
    assert_eq!(helper.command(&mut session, &mut nobody), "launch 730");
    session.pump(&mut nobody, window * 2, |s, _| s.ended.is_some());
    assert!(
        !session
            .log
            .iter()
            .skip(adopted_at)
            .any(|e| matches!(e, SessionEvent::StoppingFor(_))),
        "the adopting session was reaped: {:?}",
        &session.log[adopted_at..]
    );
    assert!(session.ended.is_none(), "{:?}", session.ended);
    end(session, &mut nobody);
}

/// Live end-to-end proof of the adoption reset race: a WebTransport `hello` accepted after
/// `commit_adoption_if` authorizes the adoption, while the runner is paused before its
/// post-authorization bookkeeping, must stay owner (not reaped over `idle_timeout + 5 s`
/// after the app presents), and its departure must arm the idle deadline (`cause=wt_left`)
/// and end the session one idle window later.
#[test]
fn a_webtransport_adopter_accepted_after_publish_streams_and_arms_idle_on_leave() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let window = Duration::from_secs(5);
    let (runtime, mut session) = steam_session(
        "wt-adopt-live-race",
        SessionKind::Play,
        "-applaunch 620",
        window,
    );
    let mut a = Peer::new();
    assert!(session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p)));
    let mut helper = FakeHelper::connect(runtime.path(), &session.id);
    helper.launch_state("game_running");
    helper.launch_state("game_exited");
    assert!(session.pump(&mut a, Duration::from_secs(5), |s, _| {
        s.log.iter().any(|e| matches!(e, SessionEvent::Held))
    }));
    a.stop();
    session.mute = true;
    let mut nobody = Peer::new();

    let (registry, _wt) = play_assigned_webtransport();
    let _pause = Pause::set(&crate::session::runner::ADOPT_POST_AUTH_PAUSE_MS, 1000);
    let decision =
        crate::session::runner::AdoptDecision::new(Instant::now() + Duration::from_secs(60));
    let adopted_at = adopt_committed(&mut session, None, &decision, window);
    assert!(await_restreamed(&mut session, &mut nobody, adopted_at).is_some());

    let staged = registry.staged_of(PLAY).expect("a staged sender");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !staged.ready() {
        assert!(Instant::now() < deadline, "staged sender never got caps");
        session.pump(&mut nobody, Duration::from_millis(20), |_, _| false);
    }

    assert!(decision.claim(Instant::now()));
    assert!(registry.commit_adoption_if(PLAY, || decision.authorize()));
    let media = registry.media_of(PLAY).expect("published sender");
    let mut client = media
        .attach(false, Duration::ZERO)
        .expect("adopting viewer's hello attaches during post-auth gap");

    assert_eq!(helper.command(&mut session, &mut nobody), "launch 730");
    helper.say(r#"{"type":"game_window","v":1,"on_screen":true}"#);
    let shown = session.pump(&mut nobody, Duration::from_secs(5), |s, _| {
        while client.rx.try_recv().is_ok() {}
        while client.audio.try_recv().is_ok() {}
        s.log
            .iter()
            .skip(adopted_at)
            .any(|e| matches!(e, SessionEvent::AppPresented))
    });
    assert!(shown, "the game on screen did not reveal it");

    // 1. Over idle_timeout + 5 s after the app presents, the streaming adopter is never reaped.
    session.pump(&mut nobody, window + Duration::from_secs(5), |s, _| {
        while client.rx.try_recv().is_ok() {}
        while client.audio.try_recv().is_ok() {}
        s.ended.is_some()
    });
    assert!(
        !session
            .log
            .iter()
            .skip(adopted_at)
            .any(|e| matches!(e, SessionEvent::StoppingFor("idle_timeout"))),
        "adopting WebTransport viewer was reaped as idle while streaming: {:?}",
        &session.log[adopted_at..]
    );
    assert!(
        session.ended.is_none(),
        "session ended while adopting WebTransport viewer was streaming: {:?}",
        session.ended
    );

    // 2. When the adopter leaves, wt_left arms the idle deadline and the session ends one
    //    idle window later.
    let left_at = Instant::now();
    let left_logs = crate::test_log::logged(|| {
        media.detach(client.id);
    });
    drop(client);
    assert!(
        left_logs
            .iter()
            .any(|l| l.contains("idle-deadline-started") && l.contains("cause=wt_left")),
        "wt_left did not arm the idle deadline: {left_logs:?}"
    );
    let ended = session.pump(&mut nobody, window + Duration::from_secs(10), |s, _| {
        s.ended.is_some()
    });
    assert!(
        ended,
        "session did not end after the adopting WebTransport viewer left: {:?}",
        &session.log[adopted_at..]
    );
    assert!(
        left_at.elapsed() >= window.saturating_sub(Duration::from_millis(500)),
        "session ended before one idle window elapsed after wt_left ({:?} < {:?})",
        left_at.elapsed(),
        window
    );
    assert!(
        session
            .log
            .iter()
            .skip(adopted_at)
            .any(|e| matches!(e, SessionEvent::StoppingFor("idle_timeout"))),
        "session did not end with idle_timeout after wt_left: {:?}",
        &session.log[adopted_at..]
    );
    session.thread.take().unwrap().join().unwrap();
}
