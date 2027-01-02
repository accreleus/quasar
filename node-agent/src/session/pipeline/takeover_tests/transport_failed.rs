//! Amendment 111 (`protocol/signaling-transport-failed.md`) against real `webrtcbin`
//! transports: the O rows (`offer_seq`), the G rows the restart gate keeps, and the H rows
//! (binding and report). Each test names its rows.

use super::*;

/// A client that declares `transport_failed`, attached over a 0.6.9 control plane.
fn declaring(host: &mut Host, attachment: &str) {
    host.attachment = Some(attachment.into());
    host.accepts = Some(vec![TRANSPORT_FAILED.into()]);
}

fn restart_video(host: &mut Host) {
    host.inbound(SignalMsg::RestartIce {
        pc: Some(PcId::Video),
    });
}

/// The host's next video offer as it leaves the runner's outbound pump, delivered to
/// nobody: its SDP and `offer_seq`. `None` when none comes within a second.
fn next_video_offer(host: &mut Host) -> Option<(String, Option<u64>)> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        while let Ok(msg) = host.sig_rx.try_recv() {
            if matches!(msg, SignalMsg::Error { .. }) {
                host.errors.push(msg);
                continue;
            }
            if !host.transports.offer_leaves(&msg) {
                continue;
            }
            if let SignalMsg::Offer {
                sdp,
                pc: Some(PcId::Video),
                offer_seq,
            } = msg
            {
                return Some((sdp, offer_seq));
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Wait until the host has made video offer `seq`, pumping nothing.
fn made(host: &Host, seq: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.transports.ownership.lock().answerable(PcId::Video) != Some(seq) {
        assert!(Instant::now() < deadline, "offer {seq} was never made");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn bound(host: &Host, pc: PcId) -> Option<String> {
    host.transports.ownership.lock().bound(pc)
}

/// O1, O4: every offer on a PC carries the next `offer_seq`, through an in-place restart
/// and onto a takeover's new transport (whose `o=` version starts again), and a client
/// that echoes the number is answered as one that sends none.
#[test]
fn o1_every_offer_carries_the_next_offer_seq_across_a_restart_and_a_takeover() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("offerseq");
    declaring(&mut host, "att-1");
    let mut a = first_attach(&mut host);
    assert_eq!(host.offer_seqs, [vec![1], vec![1]], "the first offers");

    request_offers(&mut host);
    let before = rtp(&a.video);
    pump(&mut host, &mut a, Duration::from_secs(2), |_, _| false);
    assert_eq!(host.offer_seqs, [vec![1, 2], vec![1, 2]], "G1's offers");
    assert_eq!(
        host.replaced,
        [],
        "O4: the echoed answer is the same peer's"
    );
    assert!(rtp(&a.video) > before + 20, "media stopped across O4");

    let b = attach_as(&mut host, Peer::another_browser());
    assert!(host.replaced.contains(&PcId::Video), "{:?}", host.replaced);
    // The old transport's restart offer, then the new transport's first: never reset.
    assert_eq!(host.offer_seqs[PcId::Video as usize], [1, 2, 3, 4]);
    assert_eq!(host.offer_seqs[PcId::Audio as usize], [1, 2, 3, 4]);
    assert!(streaming(&b));
}

/// G4, G5: a `restart_ice` while the restart offer waits for its answer is sent that
/// offer again, byte for byte and under the number it first left with.
#[test]
fn g5_a_resent_restart_offer_keeps_its_offer_seq_byte_for_byte() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("resend");
    let _a = first_attach(&mut host);
    restart_video(&mut host);
    let cached = next_video_offer(&mut host).expect("G1's offer");
    assert_eq!(cached.1, Some(2));
    let cached_sdp = cached.0.clone();
    restart_video(&mut host);
    assert_eq!(next_video_offer(&mut host), Some(cached.clone()), "G5");
    restart_video(&mut host);
    assert_eq!(next_video_offer(&mut host), Some(cached), "G5 again");
    assert_eq!(next_video_offer(&mut host), None, "one offer per request");

    // G7: the lapse lets go of the cached offer and leaves `ans` alone.
    let lapsed = Instant::now() + crate::session::runner::RESTART_ANSWER_BOUND;
    host.transports
        .expire_restarts(lapsed, &host.sig_tx, None, None);
    let ans = |host: &Host| host.transports.ownership.lock().answerable(PcId::Video);
    assert_eq!(ans(&host), Some(2), "G7");
    restart_video(&mut host);
    let next = next_video_offer(&mut host).expect("G1 after the lapse");
    assert_eq!(next.1, Some(3));
    assert_ne!(next.0, cached_sdp, "a new offer, not the cached one");
}

/// O1 at the host's outbound queue: `ans` moves when an offer is made, so an offer a
/// newer one replaced before it left does not leave. Its answer would be refused (O3).
#[test]
fn o1_an_offer_replaced_before_it_left_does_not_leave() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("superseded");
    let _a = first_attach(&mut host);
    restart_video(&mut host);
    made(&host, 2);
    // As an adoption: the next request makes its own offer.
    host.transports.forget_restarts();
    restart_video(&mut host);
    made(&host, 3);
    let left = next_video_offer(&mut host).expect("the newer offer");
    assert_eq!(left.1, Some(3), "O1: the replaced offer left");
    assert_eq!(next_video_offer(&mut host), None);
}

/// O2 at the host's outbound queue: an offer its transport made that is still queued when
/// the transport is retired does not leave; the successor's first offer is the next.
#[test]
fn o2_an_offer_queued_when_its_transport_is_retired_does_not_leave() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("retiredoffer");
    let _a = first_attach(&mut host);
    // A second browser answers offer 2, and the answer is held.
    restart_video(&mut host);
    let mut b = Peer::another_browser();
    let takeover = capture_video_answer(&mut host, &mut b);
    // Offer 3 is made on the same transport and stays queued.
    host.transports.forget_restarts();
    restart_video(&mut host);
    made(&host, 3);
    host.inbound(SignalMsg::answer(takeover, Some(PcId::Video)));
    assert!(host.replaced.contains(&PcId::Video), "{:?}", host.replaced);
    made(&host, 4);
    let left = next_video_offer(&mut host).expect("the successor's first offer");
    assert_eq!(left.1, Some(4), "O2: the retired transport's offer left");
}

/// G2: a `restart_ice` that arrives after the transport made its first offer and before
/// that offer left is absorbed. On the wire the offer comes first and its ICE candidates
/// after it; a second offer made then would leave behind them.
#[test]
fn g2_a_restart_before_the_first_offer_left_is_absorbed() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("earlyrestart");
    made(&host, 1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !crate::session::pipeline::has_offered(&host.transports.video.webrtc) {
        assert!(Instant::now() < deadline, "the first offer was never set");
        std::thread::sleep(Duration::from_millis(5));
    }
    restart_video(&mut host);

    let mut wire = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        while let Ok(msg) = host.sig_rx.try_recv() {
            if !host.transports.offer_leaves(&msg) {
                continue;
            }
            match msg {
                SignalMsg::Offer { pc, offer_seq, .. } if pc.unwrap_or_default() == PcId::Video => {
                    wire.push(format!("offer {offer_seq:?}"))
                }
                SignalMsg::Ice { pc, .. } if pc.unwrap_or_default() == PcId::Video => {
                    wire.push("ice".to_string())
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        wire.first().map(String::as_str),
        Some("offer Some(1)"),
        "{wire:?}"
    );
    assert!(wire.len() > 1, "no ICE candidate followed the offer");
    assert!(
        wire[1..].iter().all(|m| m == "ice"),
        "G2: an offer left after the first one's candidates: {wire:?}"
    );
}

/// G2: a `restart_ice` that arrives after the first offer left and before `webrtcbin`
/// holds it as its local description is absorbed and leaves the gate idle, so the next
/// request gets its offer at once (G1) and does not wait out the 15 s of G7. A
/// `webrtcbin` that has offered nothing stands in for the transport in that window.
#[test]
fn g2_a_restart_before_webrtcbin_holds_the_first_offer_leaves_the_gate_idle() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("heldlate");
    assert_eq!(next_video_offer(&mut host).map(|o| o.1), Some(Some(1)));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !crate::session::pipeline::has_offered(&host.transports.video.webrtc) {
        assert!(Instant::now() < deadline, "the first offer was never set");
        std::thread::sleep(Duration::from_millis(5));
    }
    let blank = gst::ElementFactory::make("webrtcbin")
        .build()
        .expect("webrtcbin");
    let transport = std::mem::replace(&mut host.transports.video.webrtc, blank);
    restart_video(&mut host);
    host.transports.video.webrtc = transport;

    restart_video(&mut host);
    assert_eq!(
        next_video_offer(&mut host).map(|o| o.1),
        Some(Some(2)),
        "G2: the absorbed request left the gate waiting on an offer nobody made"
    );
}

/// #523: a `restart_ice` for an audio PC the session does not have is dropped aloud by
/// `server`, never absorbed in silence by the restart gate.
#[test]
fn a_restart_for_an_absent_audio_pc_is_dropped_aloud() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("noaudio");
    let audio = host.transports.audio_webrtc.take();
    let lines = crate::test_log::logged(|| {
        host.inbound(SignalMsg::RestartIce {
            pc: Some(PcId::Audio),
        })
    });
    host.transports.audio_webrtc = audio;

    assert!(
        lines
            .iter()
            .any(|l| l.contains("audio-pc-absent-restart-dropped")),
        "{lines:?}"
    );
}

/// O3 (#1837 "restart-gate reset timing"): an answer whose `offer_seq` names a
/// superseded offer is dropped before it is read as a peer, spends none of amendment
/// 27's bound and does not end the restart exchange waiting on the newer offer (G6).
#[test]
fn o3_an_answer_to_a_superseded_offer_is_dropped_and_never_reaches_the_restart_gate() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("staleanswer");
    declaring(&mut host, "att-1");
    let _a = first_attach(&mut host);
    // Anything read as a new peer from here on is refused aloud.
    host.transports.set_replacement_limit(0);
    restart_video(&mut host);
    let waiting = next_video_offer(&mut host).expect("G1's offer");
    assert_eq!(waiting.1, Some(2));

    // The streaming peer's answer to offer 1 over again, then another browser's.
    let late = last_answer(&host, PcId::Video);
    for sdp in [
        late.clone(),
        with_another_certificate(with_other_ice(&late)),
    ] {
        host.inbound(SignalMsg::Answer {
            sdp,
            pc: Some(PcId::Video),
            offer_seq: Some(1),
            accepts: vec![TRANSPORT_FAILED.into()],
        });
    }
    assert_eq!(host.replaced, [], "O3: not a new peer");

    // Still `asked` with offer 2 cached: G5 resends it. A gate the dropped answer had
    // reset would make offer 3 here (G1).
    restart_video(&mut host);
    assert_eq!(next_video_offer(&mut host), Some(waiting));
    assert_eq!(codes(&host.errors), [], "O3: none of amendment 27's bound");
}

/// G6, the refusal half (#1812): a new peer's answer refused under amendment 27's bound
/// ends the restart exchange, so the next `restart_ice` makes an offer (G1).
#[test]
fn g6_a_refused_new_peer_answer_puts_the_restart_gate_back_to_idle() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("g6refused");
    let _a = first_attach(&mut host);
    host.transports.set_replacement_limit(0);
    restart_video(&mut host);
    let cached = next_video_offer(&mut host).expect("G1's offer");

    let other = with_another_certificate(with_other_ice(&last_answer(&host, PcId::Video)));
    host.inbound(SignalMsg::answer(other, Some(PcId::Video)));
    assert_eq!(host.replaced, []);

    restart_video(&mut host);
    let next = next_video_offer(&mut host).expect("G1 after G6");
    assert_eq!(
        codes(&host.errors),
        [(TAKEOVER_RATE_LIMITED.to_string(), PcId::Video)],
        "the answer was refused under the bound"
    );
    assert_ne!(
        next.0, cached.0,
        "the cached offer was sent again: still `asked`"
    );
    assert_eq!(next.1, Some(3));
}

/// G9 (#1812): when the input association ends, a restart request that joined the
/// waiting offer is served with exactly one new offer and the cached one is dropped; with
/// no request joined the gate just goes idle.
#[test]
fn g9_the_input_association_ending_serves_a_joined_restart_with_one_new_offer() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("g9");
    let _a = first_attach(&mut host);
    restart_video(&mut host);
    // G3: the offer has not left, so this one joins it.
    restart_video(&mut host);
    let cached = next_video_offer(&mut host).expect("G1's offer");
    assert_eq!(
        next_video_offer(&mut host),
        None,
        "the joined request made an offer"
    );

    host.transports.release_restarts(&host.sig_tx, None, None);
    let served = next_video_offer(&mut host).expect("G9: the joined request's offer");
    assert_ne!(served.0, cached.0);
    assert_eq!(served.1, Some(3));
    assert_eq!(next_video_offer(&mut host), None, "G9: exactly one");
    // `asked` again, on the new offer.
    restart_video(&mut host);
    assert_eq!(next_video_offer(&mut host), Some(served));

    // Nothing joined this time: no offer, and idle.
    host.transports.release_restarts(&host.sig_tx, None, None);
    assert_eq!(next_video_offer(&mut host), None);
    restart_video(&mut host);
    assert_eq!(next_video_offer(&mut host).and_then(|o| o.1), Some(4), "G1");
}

/// G9 through the runner: the page's input association ends while a restart offer waits for
/// its answer and a second request has joined it. The runner makes the joined request's one
/// offer then, well before G7 would.
#[test]
fn g9_the_runner_offers_once_for_a_joined_restart_when_the_page_goes_away() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let video = PcId::Video as usize;
    // The second request joins only while offer 2 is on its way out, so a runner paused between
    // the two answers it with offer 2 again: that try says nothing about G9.
    let (mut session, mut a, asked) = (0..3)
        .find_map(|n| {
            let mut session = Session::start(&format!("g9runner{n}"), Duration::from_secs(600));
            let mut a = Peer::new();
            let up = session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p));
            assert!(up, "the peer never streamed: {}", describe(&a));
            assert_eq!(session.offer_seqs[video], [Some(1)]);

            // The restart offer is never answered.
            session.mute = true;
            let asked = Instant::now();
            for _ in 0..2 {
                session.send_signal(SignalMsg::RestartIce {
                    pc: Some(PcId::Video),
                });
            }
            session.pump(&mut a, Duration::from_secs(5), |s, _| s.offers[video] == 2);
            session.pump(&mut a, Duration::from_millis(500), |_, _| false);
            if session.offer_seqs[video] == [Some(1), Some(2)] {
                return Some((session, a, asked));
            }
            // Dropping a session does not wait for its runner.
            session.stop.store(true, Ordering::SeqCst);
            let ended = session.ends_within(Duration::from_secs(20));
            assert!(ended.is_some(), "the runner never ended");
            None
        })
        .expect("G3: the second request never joined");

    close_as_a_browser(&mut session, &mut a);
    let mut nobody = Peer::new();
    let served = session.pump(&mut nobody, Duration::from_secs(6), |s, _| {
        s.offers[video] > 2
    });
    assert!(served, "G9: the joined request got no offer");
    assert!(
        asked.elapsed() < crate::session::runner::RESTART_ANSWER_BOUND,
        "too late to tell G9 from G7"
    );
    session.pump(&mut nobody, Duration::from_secs(1), |_, _| false);
    assert_eq!(
        session.offer_seqs[video],
        [Some(1), Some(2), Some(3)],
        "G9: exactly one new offer"
    );
}

/// G10 (#1812), O1: an adoption drops the cached restart offer, so the adopter's
/// `restart_ice` makes an offer of its own, under the next number.
#[test]
fn g10_an_adoption_drops_the_cached_restart_offer() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("g10");
    let _a = first_attach(&mut host);
    restart_video(&mut host);
    let cached = next_video_offer(&mut host).expect("G1's offer");

    host.transports.forget_restarts();
    restart_video(&mut host);
    let fresh = next_video_offer(&mut host).expect("G1 after G10");
    assert_ne!(
        fresh.0, cached.0,
        "the previous viewer's offer was sent again"
    );
    assert_eq!(fresh.1, Some(3), "O1: an adoption does not reset offer_seq");
}

/// H1, H2, H3, H8 through `webrtcbin`'s own apply: a transport is bound only by an
/// applied answer that lists `transport_failed` in `accepts` on a stamped envelope. An
/// unknown `accepts` value is ignored, and neither binds nor costs the answer.
#[test]
fn h1_only_an_applied_declaring_stamped_answer_binds_its_transport() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("binding");
    declaring(&mut host, "att-1");
    let mut a = first_attach(&mut host);
    let both = |host: &Host| [PcId::Video, PcId::Audio].map(|pc| bound(host, pc));
    let att = |id: &str| [Some(id.to_string()), Some(id.to_string())];
    let reanswer = |host: &mut Host, a: &mut Peer, want: [Option<String>; 2]| {
        request_offers(host);
        let got = pump(host, a, Duration::from_secs(5), |h, _| both(h) == want);
        assert!(got, "bound to {:?}, expected {want:?}", both(host));
        assert_eq!(host.replaced, [], "the answer was not applied in place");
    };
    assert_eq!(both(&host), att("att-1"), "H1");

    // An unknown value alone declares nothing: H2.
    host.accepts = Some(vec!["some_later_capability".into()]);
    reanswer(&mut host, &mut a, [None, None]);
    // Beside the known one it is ignored: H1, from the next attachment.
    host.attachment = Some("att-2".into());
    host.accepts = Some(vec![
        "some_later_capability".into(),
        TRANSPORT_FAILED.into(),
    ]);
    reanswer(&mut host, &mut a, att("att-2"));
    // An old control plane stamps nothing (B2): H2.
    host.attachment = None;
    reanswer(&mut host, &mut a, [None, None]);
    host.attachment = Some("att-3".into());
    reanswer(&mut host, &mut a, att("att-3"));

    // H3: an answer that is not applied binds nothing, whatever it declares.
    host.attachment = Some("att-4".into());
    let offer_seq = host.offer_seqs[PcId::Video as usize].last().copied();
    host.inbound(SignalMsg::Answer {
        sdp: "not sdp".into(),
        pc: Some(PcId::Video),
        offer_seq,
        accepts: vec![TRANSPORT_FAILED.into()],
    });
    pump(&mut host, &mut a, Duration::from_millis(300), |_, _| false);
    assert_eq!(both(&host), att("att-3"));

    // H8: a client from before the amendment takes over. The successors start unbound
    // and its answers leave them so (H2).
    host.accepts = None;
    let b = attach_as(&mut host, Peer::another_browser());
    assert!(streaming(&b));
    assert_eq!(both(&host), [None, None]);
}

/// A client from before amendment 111, which sends neither `accepts` nor `offer_seq`,
/// over a 0.6.9 control plane that stamps its answers (B3, O5, H2): it attaches, restarts
/// in place and is taken over exactly as on 0.6.8, and no transport is ever bound to it.
#[test]
fn an_old_client_without_accepts_or_offer_seq_is_served_as_before_amendment_111() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut host = Host::start("oldclient");
    host.attachment = Some("att-old".into());
    let mut a = first_attach(&mut host);
    let transport = host.transports.video.webrtc.clone();

    request_offers(&mut host);
    let before = rtp(&a.video);
    pump(&mut host, &mut a, Duration::from_secs(2), |_, _| false);
    assert_eq!(
        host.replaced,
        [],
        "O5: an answer with no offer_seq is applied"
    );
    assert_eq!(host.transports.video.webrtc, transport);
    assert!(
        rtp(&a.video) > before + 20,
        "media stopped across the re-offer"
    );
    assert!(input_reaches_host(&mut host, &mut a));
    assert_eq!(
        [PcId::Video, PcId::Audio].map(|pc| bound(&host, pc)),
        [None, None]
    );

    let mut b = attach_as(&mut host, Peer::another_browser());
    assert!(host.replaced.contains(&PcId::Video));
    assert!(input_reaches_host(&mut host, &mut b));
    assert_eq!(
        [PcId::Video, PcId::Audio].map(|pc| bound(&host, pc)),
        [None, None]
    );
    assert_eq!(codes(&host.errors), []);
    // The offers it ignores the number on are numbered all the same.
    assert_eq!(host.offer_seqs[PcId::Video as usize], [1, 2, 3, 4]);
}

/// H4, H5, H7 and §3 through the runner, in the order a 0.6.9 control plane relays a
/// 0.6.9 client: the numbered offer, the stamped answer echoing it and declaring, media,
/// then the peer gone. The failed video transport is reported once to its attachment,
/// and the host does nothing else about it: no new offer, no rebuild, no stop.
#[test]
fn h5_a_failed_transport_is_reported_once_and_the_host_leaves_it_standing() {
    if !live_webrtc_available() {
        return;
    }
    let _serial = serial();
    let mut session = Session::start("report", Duration::from_secs(600));
    session.attachment = Some("att-1".into());
    session.declares = true;
    let mut a = Peer::new();
    let up = session.pump(&mut a, Duration::from_secs(20), |_, p| streaming(p));
    assert!(up, "the declaring peer never streamed: {}", describe(&a));
    assert_eq!(session.offer_seqs, [vec![Some(1)], vec![Some(1)]], "O1");
    let reports = |s: &Session, pc: PcId| {
        s.log
            .iter()
            .filter_map(|e| match e {
                SessionEvent::TransportFailed { pc: on, to } if *on == pc => Some(to.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(
        reports(&session, PcId::Video).is_empty(),
        "H6: DTLS completing reports nothing"
    );

    a.stop();
    session.mute = true;
    let mut nobody = Peer::new();
    let told = session.pump(&mut nobody, Duration::from_secs(45), |s, _| {
        !reports(s, PcId::Video).is_empty()
    });
    assert!(told, "H5: the failed video transport was never reported");
    // Long enough for a second report, a re-offer or a rebuild to show.
    session.pump(&mut nobody, Duration::from_secs(3), |_, _| false);

    let video = reports(&session, PcId::Video);
    assert_eq!(video.len(), 1, "H5: once per attachment");
    assert_eq!(video[0].attachment_id, "att-1");
    let on = Arc::downgrade(&session.control_plane);
    assert!(
        video[0].writable(&on),
        "on the connection the answer came over"
    );
    assert!(reports(&session, PcId::Audio).len() <= 1);
    assert_eq!(
        session.offers,
        [1, 1],
        "§3: the host offered again by itself"
    );
    // H7: the client's `restart_ice` on the failed transport gets rows G, never a report.
    session.send_signal(SignalMsg::RestartIce {
        pc: Some(PcId::Video),
    });
    let offered = session.pump(&mut nobody, Duration::from_secs(5), |s, _| {
        s.offers[PcId::Video as usize] == 2
    });
    assert!(offered, "G1: restart_ice made no offer");
    session.pump(&mut nobody, Duration::from_secs(2), |_, _| false);
    assert_eq!(reports(&session, PcId::Video).len(), 1, "H7");
    assert!(
        session.ended.is_none(),
        "§3: the host ended the session by itself: {:?}",
        session.ended
    );
    assert!(
        !session
            .log
            .iter()
            .any(|e| matches!(e, SessionEvent::StoppingFor(_) | SessionEvent::Stopping)),
        "§3: the host began to stop"
    );
    // H11: the report dies with the connection it was for.
    session.control_plane = Arc::new(());
    assert!(!video[0].writable(&on));
    assert!(!video[0].writable(&Arc::downgrade(&session.control_plane)));
}
