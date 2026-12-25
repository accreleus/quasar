//! Signaling transport for a session.
//!
//! [`serve_direct`] is the **direct** WebSocket signaling server: the agent binds
//! a socket, and a browser (or the loopback answerer) connects straight to it —
//! the demo / dev path that exercises a node-agent session end-to-end without a
//! control plane. In production the control plane owns signaling and relays each
//! message over the agent-API connection (agent-api.md §Signaling relay), pumping
//! the same [`pipeline::OutTx`] channel / calling the same [`handle_inbound`] —
//! the media + negotiation core in `pipeline.rs` is unaffected.
//!
//! [`run_answerer`] is a deterministic, in-container loopback peer used by
//! acceptance to prove negotiation reaches ICE-connected at a given resolution
//! without a browser. A test affordance, not a real client.

use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use gstreamer as gst;
use gstreamer::prelude::*;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use super::host::SessionHost;
use super::pipeline::{self, AnswerFrom, OutTx, SrdFailTx, SrdOkTx};
use super::signaling::{PcId, SignalMsg};
use super::SessionConfig;

/// Which side of the handshake we are. Drives inbound message dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Agent: creates the offer, expects an answer back.
    Offerer,
    /// Loopback test peer: expects an offer, produces an answer.
    Answerer,
}

// ─────────────────────────────────────────────────────────────────────────────
// Direct WebSocket signaling server (P1-5 demo / dev path)
// ─────────────────────────────────────────────────────────────────────────────

/// Run the direct signaling server. Binds the WebSocket, then serves one peer at
/// a time (single-session — a new peer rebuilds the pipeline). This is the
/// browser's entry point for the P1-5 demo.
pub async fn serve_direct(addr: &str, cfg: SessionConfig) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind signaling socket on {addr}"))?;
    tracing::info!("session signaling server listening on ws://{addr} (agent is the offerer)");

    loop {
        let (stream, peer) = listener.accept().await.context("accept failed")?;
        tracing::info!("client connected from {peer}");
        if let Err(e) = handle_peer(stream, &cfg).await {
            tracing::error!(
                token = "session-server-ended-with-error",
                "session ended with error: {e:#}"
            );
        } else {
            tracing::info!("session ended cleanly");
        }
        tracing::info!("waiting for next connection (one session at a time)");
    }
}

async fn handle_peer(stream: tokio::net::TcpStream, cfg: &SessionConfig) -> Result<()> {
    let ws = tokio_tungstenite::accept_async(stream)
        .await
        .context("websocket handshake failed")?;
    let (mut ws_sink, mut ws_stream) = ws.split();

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<SignalMsg>();

    // Virtual input devices + PulseAudio sidecar for the demo session. The host
    // launches the app container when the compositor's socket appears on the bus,
    // and tears everything down on return.
    let (mut host, pulse_server) =
        SessionHost::prepare("demo", cfg).context("prepare session host")?;

    // Build an effective cfg with the pulse socket threaded in (same pattern as
    // runner.rs). We don't mutate the caller's cfg; clone for the pipeline call.
    let mut cfg_eff = cfg.clone();
    cfg_eff.pulse_server = pulse_server;
    if cfg_eff.pulse_server.is_none() && !cfg_eff.use_test_audio {
        // Same policy as runner.rs: record WHY and honour QUASAR_AUDIO_REQUIRED
        // rather than silently streaming silence. No diagnostic lane here, so the
        // reason lands on cfg + the log only.
        let reason = host
            .audio_degraded_reason()
            .unwrap_or("audio sidecar unavailable")
            .to_string();
        if cfg_eff.audio_required {
            anyhow::bail!("audio required but unavailable: {reason}");
        }
        tracing::warn!(
            token = "audio-fallback-silent",
            "{reason} — switching to silent audio fallback"
        );
        cfg_eff.audio_degraded_reason = Some(reason);
        cfg_eff.use_test_audio = true;
    }

    let (pipeline, webrtc, _data_channel, audio_webrtc) =
        pipeline::build_session_pipeline(&cfg_eff, out_tx.clone(), host.devices.clone())
            .context("failed to build session pipeline")?;

    // Going to PLAYING triggers on-negotiation-needed, which creates the offer
    // (with the video + audio m-lines and the "input" DataChannel present).
    pipeline
        .set_state(gst::State::Playing)
        .context("session pipeline failed to reach PLAYING")?;

    // VK-05: same post-PLAYING rearm as runner.rs — gst 1.28.4 drops a
    // pre-PLAYING rate-control set on vulkanh264enc (CQP fallback otherwise).
    if cfg_eff.encoder == crate::session::EncoderChoice::Vulkan {
        if let Some(enc) = pipeline.by_name(pipeline::VULKAN_ENCODER_NAME) {
            pipeline::rearm_vulkan_rc(&enc, cfg_eff.stream.bitrate_kbps);
        } else {
            tracing::warn!(
                token = "vulkan-encoder-rearm-not-found",
                "VK-05: Vulkan encoder ({}) not found in demo pipeline for rearm — \
                 encoder may be stuck at CQP",
                pipeline::VULKAN_ENCODER_NAME
            );
        }
    }

    let bus = pipeline.bus().context("pipeline has no bus")?;
    let mut bus_stream = bus.stream();

    let result = signaling_loop(
        &mut ws_sink,
        &mut ws_stream,
        &mut out_rx,
        &mut bus_stream,
        &webrtc,
        audio_webrtc.as_ref(),
        Role::Offerer,
        &out_tx,
        Some(&mut host),
    )
    .await;

    host.teardown();
    pipeline.set_state(gst::State::Null).ok();
    result
}

// ─────────────────────────────────────────────────────────────────────────────
// Loopback answerer (in-container negotiation proof for the P1-5 acceptance)
// ─────────────────────────────────────────────────────────────────────────────

/// Connect to a running session's signaling WebSocket as the answerer and reach
/// ICE "connected" over loopback. Used by the acceptance test to prove the
/// graduated negotiation works at a given resolution without a browser.
pub async fn run_answerer(url: &str) -> Result<()> {
    tracing::info!("answerer connecting to {url}");
    let (ws, _resp) = tokio_tungstenite::connect_async(url)
        .await
        .with_context(|| format!("failed to connect to {url}"))?;
    let (mut ws_sink, mut ws_stream) = ws.split();

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<SignalMsg>();
    let (pipeline, webrtc) = pipeline::build_answerer_pipeline(out_tx.clone())
        .context("failed to build answerer pipeline")?;

    pipeline
        .set_state(gst::State::Playing)
        .context("answerer pipeline failed to reach PLAYING")?;

    let bus = pipeline.bus().context("pipeline has no bus")?;
    let mut bus_stream = bus.stream();

    let result = signaling_loop(
        &mut ws_sink,
        &mut ws_stream,
        &mut out_rx,
        &mut bus_stream,
        &webrtc,
        None,
        Role::Answerer,
        &out_tx,
        None,
    )
    .await;

    pipeline.set_state(gst::State::Null).ok();
    result
}

// ─────────────────────────────────────────────────────────────────────────────
// Shared signaling loop + inbound dispatch
// ─────────────────────────────────────────────────────────────────────────────

/// Dispatch one inbound signaling message to the correct `webrtcbin` based on
/// the `pc` field (#304). P1-6's relay transport can reuse this verbatim once it
/// lands (it is transport-agnostic). `audio_webrtc` is `None` when audio is
/// disabled or the demo path didn't create one; `pc: "audio"` messages are then
/// logged + dropped (the browser shouldn't send them if no audio offer went out).
#[allow(clippy::too_many_arguments)]
fn handle_inbound(
    msg: SignalMsg,
    webrtc: &gst::Element,
    audio_webrtc: Option<&gst::Element>,
    role: Role,
    out_tx: &OutTx,
    srd_fail_tx: Option<&SrdFailTx>,
    srd_ok_tx: Option<&SrdOkTx>,
    on_confirmed: Option<pipeline::OnConfirmed>,
    numbering: pipeline::OfferNumbering,
) -> Result<()> {
    match msg {
        SignalMsg::Answer { sdp, pc, .. } => {
            if role != Role::Offerer {
                tracing::warn!(
                    token = "signaling-unexpected-answer",
                    "answerer received an unexpected answer — ignoring"
                );
                return Ok(());
            }
            let Some(target) = webrtc_for_pc(pc, webrtc, audio_webrtc) else {
                tracing::warn!(
                    token = "audio-pc-absent-answer-dropped",
                    "dropping answer addressed to the audio PC — no audio webrtcbin exists on this session (audio disabled); NOT retargeting video"
                );
                return Ok(());
            };
            tracing::info!("received answer ({} bytes, pc={})", sdp.len(), pc_name(pc));
            pipeline::apply_remote_description(
                target,
                &sdp,
                gstreamer_webrtc::WebRTCSDPType::Answer,
                None,
                pc.unwrap_or_default(),
                srd_fail_tx.cloned(),
                srd_ok_tx.cloned(),
                on_confirmed,
            )?;
        }
        SignalMsg::Offer { sdp, pc, .. } => {
            if role != Role::Answerer {
                tracing::warn!(
                    token = "signaling-unexpected-offer",
                    "offerer received an unexpected offer — ignoring"
                );
                return Ok(());
            }
            let Some(target) = webrtc_for_pc(pc, webrtc, audio_webrtc) else {
                tracing::warn!(
                    token = "audio-pc-absent-offer-dropped",
                    "dropping offer addressed to the audio PC — no audio webrtcbin exists on this session (audio disabled); NOT retargeting video"
                );
                return Ok(());
            };
            tracing::info!("received offer ({} bytes, pc={})", sdp.len(), pc_name(pc));
            pipeline::apply_remote_description(
                target,
                &sdp,
                gstreamer_webrtc::WebRTCSDPType::Offer,
                Some(out_tx.clone()),
                pc.unwrap_or_default(),
                srd_fail_tx.cloned(),
                // An inbound OFFER never carries an answer's m-line disposition — the
                // agent is the offerer in production, and the demo answerer's own answer
                // is created below, not received.
                None,
                None,
            )?;
        }
        SignalMsg::Ice { candidate, pc } => {
            let Some(target) = webrtc_for_pc(pc, webrtc, audio_webrtc) else {
                tracing::warn!(
                    token = "audio-pc-absent-ice-dropped",
                    "dropping ICE candidate addressed to the audio PC — no audio webrtcbin exists on this session (audio disabled); NOT retargeting video"
                );
                return Ok(());
            };
            let mline = candidate.sdp_m_line_index.unwrap_or(0);
            tracing::info!(
                "adding remote ICE candidate (pc={}, mline={mline}): {}",
                pc_name(pc),
                candidate.candidate
            );
            super::media_evidence::note_offered(target, &candidate.candidate);
            target.emit_by_name::<()>("add-ice-candidate", &[&mline, &candidate.candidate]);
        }
        SignalMsg::RestartIce { pc } => {
            if role != Role::Offerer {
                tracing::warn!(
                    token = "signaling-ice-restart-ignored",
                    "answerer received an ICE restart request — ignoring"
                );
                return Ok(());
            }
            let Some(target) = webrtc_for_pc(pc, webrtc, audio_webrtc) else {
                // #523: a relayed pc:audio restart_ice on an audio-disabled
                // session must be a no-op, never a silent retarget onto the
                // video webrtcbin (that ICE-restarts video and regenerates a
                // second video offer, partially re-opening the #505
                // double-offer shape).
                tracing::warn!(
                    token = "audio-pc-absent-restart-dropped",
                    "dropping ICE restart addressed to the audio PC — no audio webrtcbin exists on this session (audio disabled); NOT retargeting video"
                );
                return Ok(());
            };
            let pc = pc.unwrap_or_default();
            // A transport that has not made its first offer is about to: webrtcbin
            // waits for its sink pad's caps. An offer forced before that carries no
            // stream, and webrtcbin then never makes the real one (#535: a request
            // that lands right after a transport is replaced, or right at launch).
            if !pipeline::has_offered(target) {
                tracing::info!(
                    "ICE restart requested ({pc} PC) before the transport's first offer — \
                     that offer answers it"
                );
                return Ok(());
            }
            tracing::info!("ICE restart requested ({pc} PC) — creating fresh offer");
            // This demo/relay-shared transport never threads a session id through
            // to here; a rare ICE-restart offer's "offer created" line stays
            // untagged (session="").
            pipeline::restart_ice(target, out_tx.clone(), pc, String::new(), numbering);
        }
        SignalMsg::Error { message, .. } => tracing::warn!(
            token = "signaling-peer-error",
            "peer signaled error: {message}"
        ),
        SignalMsg::Bye => tracing::info!("peer signaled bye"),
        // Host -> client only.
        SignalMsg::TransportFailed { .. } => {}
    }
    Ok(())
}

/// Pure routing decision for a `pc`-addressed signaling message (#523): which
/// physical webrtcbin (if any) it targets. Video is always available. Audio is
/// only a target when `audio_present` — an audio-disabled session
/// (`QUASAR_AUDIO_DISABLED=1`) has no audio webrtcbin, and `pc: "audio"` must
/// resolve to `AudioAbsent` rather than silently falling back to video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PcTarget {
    Video,
    Audio,
    /// `pc: "audio"` was requested but this session has no audio webrtcbin.
    AudioAbsent,
}

fn resolve_pc_target(pc: Option<PcId>, audio_present: bool) -> PcTarget {
    match pc {
        Some(PcId::Audio) if audio_present => PcTarget::Audio,
        Some(PcId::Audio) => PcTarget::AudioAbsent,
        _ => PcTarget::Video,
    }
}

/// Resolve a `pc` field to the corresponding webrtcbin element. Defaults to the
/// video webrtcbin when `pc` is absent (backwards-compatible) or `Video`.
/// Returns `None` when `pc: "audio"` was requested but no audio webrtcbin
/// exists for this session — callers must treat that as a drop, never a
/// retarget onto video (#523).
fn webrtc_for_pc<'a>(
    pc: Option<PcId>,
    video: &'a gst::Element,
    audio: Option<&'a gst::Element>,
) -> Option<&'a gst::Element> {
    match resolve_pc_target(pc, audio.is_some()) {
        PcTarget::Video => Some(video),
        PcTarget::Audio => audio,
        PcTarget::AudioAbsent => None,
    }
}

/// Human-readable name for logging.
fn pc_name(pc: Option<PcId>) -> &'static str {
    match pc {
        Some(PcId::Audio) => "audio",
        Some(PcId::Video) => "video",
        None => "video(default)",
    }
}

/// What the offerer does with one inbound message (#535).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Inbound {
    Apply,
    /// An answer from a peer this PC's transport has not negotiated with.
    NewPeer(PcId),
    /// An answer from the negotiated peer that this PC's transport cannot take until it
    /// has offered again.
    Reoffer(PcId),
    /// From a negotiation that is over: an answer from a peer whose transport was
    /// retired, or a candidate sent before the answer to a replaced transport's offer.
    Stale,
    /// An answer that names no peer, on a transport that has one (#591): refused, not
    /// applied.
    Refused,
}

/// Classify `msg` for one PC.
///
/// `displaced`: the ICE ufrags of peers whose transport on this PC was retired. The
/// relay can still deliver one frame a displaced socket had sent, and an answer from
/// that peer must neither bind the new transport nor pass for a newer peer. Its ufrag
/// is fixed: a transport never changes its own ICE credentials, so its peer never
/// changes theirs.
///
/// `unanswered`: this PC's transport was just replaced and nobody has answered its
/// offer; candidates before that answer belong to the old negotiation. `from` reads an
/// answer against what the transport negotiated (nothing, for a fresh transport).
///
/// A client that answered two offers from the old transport has its second answer
/// applied to the new one. Its answer to the new transport's own offer then reads
/// [`AnswerFrom::ThisPeerCorrecting`], and the transport offers once more.
pub(crate) fn classify_inbound(
    msg: &SignalMsg,
    unanswered: &mut bool,
    displaced: &[String],
    from: impl FnOnce(&str) -> AnswerFrom,
) -> Inbound {
    match msg {
        SignalMsg::Answer { sdp, pc, .. } => {
            let from_displaced = pipeline::ice_ufrag(sdp)
                .is_some_and(|ufrag| displaced.iter().any(|gone| gone == ufrag));
            if from_displaced {
                return Inbound::Stale;
            }
            match from(sdp) {
                AnswerFrom::NewPeer => Inbound::NewPeer(pc.unwrap_or_default()),
                AnswerFrom::ThisPeerCorrecting => Inbound::Reoffer(pc.unwrap_or_default()),
                AnswerFrom::NoPeer => Inbound::Refused,
                AnswerFrom::ThisPeer => {
                    *unanswered = false;
                    Inbound::Apply
                }
            }
        }
        SignalMsg::Ice { .. } if *unanswered => Inbound::Stale,
        _ => Inbound::Apply,
    }
}

/// Apply one inbound signaling message to the correct `webrtcbin` as the
/// offerer: accept an answer, add an ICE candidate, or log diagnostics. Used by
/// the P1-7 relay path (runner.rs drains inbound relay messages and calls this).
/// Only the offerer applies answers; offers are ignored (we created the offer).
/// `audio_webrtc` routes `pc: "audio"` messages to the audio webrtcbin (#304).
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_inbound_as_offerer(
    msg: SignalMsg,
    webrtc: &gst::Element,
    audio_webrtc: Option<&gst::Element>,
    out_tx: &OutTx,
    srd_fail_tx: Option<&SrdFailTx>,
    srd_ok_tx: Option<&SrdOkTx>,
    on_confirmed: Option<pipeline::OnConfirmed>,
    numbering: pipeline::OfferNumbering,
) -> anyhow::Result<()> {
    handle_inbound(
        msg,
        webrtc,
        audio_webrtc,
        Role::Offerer,
        out_tx,
        srd_fail_tx,
        srd_ok_tx,
        on_confirmed,
        numbering,
    )
}

/// The core select loop shared by both roles: pump outbound signaling to the
/// WebSocket, dispatch inbound signaling to `webrtcbin`, surface pipeline bus
/// errors, and (#503) end the session when webrtcbin refuses a remote
/// description.
///
/// The #503 arm matters to both roles: a refused description means that
/// PeerConnection never carries media. For the answerer it is doubly
/// load-bearing — `apply_remote_description` skips `create_answer` on a rejected
/// offer, so without this arm `run_answerer` would loop forever having sent none.
#[allow(clippy::too_many_arguments)]
async fn signaling_loop<S, R>(
    ws_sink: &mut S,
    ws_stream: &mut R,
    out_rx: &mut mpsc::UnboundedReceiver<SignalMsg>,
    bus_stream: &mut gst::bus::BusStream,
    webrtc: &gst::Element,
    audio_webrtc: Option<&gst::Element>,
    role: Role,
    out_tx: &OutTx,
    mut host: Option<&mut SessionHost>,
) -> Result<()>
where
    S: SinkExt<Message> + Unpin,
    <S as futures_util::Sink<Message>>::Error: std::error::Error + Send + Sync + 'static,
    R: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let (srd_fail_tx, mut srd_fail_rx) = tokio::sync::mpsc::unbounded_channel();
    loop {
        tokio::select! {
            outbound = out_rx.recv() => {
                match outbound {
                    Some(msg) => {
                        let json = msg.to_json().context("failed to serialize signaling message")?;
                        ws_sink.send(Message::Text(json.into())).await
                            .map_err(|e| anyhow!("websocket send failed: {e}"))?;
                    }
                    None => break, // all senders dropped (pipeline torn down)
                }
            }
            inbound = ws_stream.next() => {
                match inbound {
                    Some(Ok(Message::Text(txt))) => {
                        match SignalMsg::from_json(txt.as_str()) {
                            Ok(msg) => handle_inbound(
                                msg, webrtc, audio_webrtc, role, out_tx, Some(&srd_fail_tx),
                                // The P1-5 demo/loopback path emits no trace events (it
                                // has no session id and no control plane to send to).
                                None,
                                None,
                                None,
                            )?,
                            Err(e) => tracing::warn!(
                                token = "signaling-frame-malformed","ignoring malformed signaling frame: {e}"),
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        tracing::info!("signaling websocket closed");
                        break;
                    }
                    Some(Ok(_)) => {} // ignore binary / ping / pong
                    Some(Err(e)) => {
                        tracing::warn!(
                            token = "signaling-websocket-error","websocket error: {e}");
                        break;
                    }
                }
            }
            failure = srd_fail_rx.recv() => {
                match failure {
                    // A duplicate answer settles nothing and breaks nothing (same
                    // disposition as the runner's srd_fail_rx lane) — never end
                    // the demo/loopback session over it.
                    Some(f) if f.kind.is_benign() => {
                        tracing::warn!(
                            token = "webrtc-duplicate-answer",
                            "ignoring a duplicate remote answer on the {} PC: {}",
                            f.pc, f.reason,
                        );
                    }
                    Some(f) => {
                        let reason =
                            pipeline::remote_description_failure_reason(f.pc, &f.reason);
                        tracing::error!(
                            token = "session-server-fatal","{reason}");
                        return Err(anyhow!("{reason}"));
                    }
                    // srd_fail_tx outlives this loop, so recv() cannot return None
                    // while it runs — break anyway, or a stuck None spins the
                    // select at 100% CPU.
                    None => break,
                }
            }
            bus_msg = bus_stream.next() => {
                if let Some(bus_msg) = bus_msg {
                    // Launch the app container once the compositor announces its
                    // Wayland socket (demo path mirrors the agent runner).
                    if let Some(h) = host.as_deref_mut() {
                        h.on_bus_message(&bus_msg);
                    }
                    match bus_msg.view() {
                        gst::MessageView::Error(err) => {
                            return Err(anyhow!(
                                "pipeline error: {} ({:?})",
                                err.error(),
                                err.debug()
                            ));
                        }
                        gst::MessageView::Eos(_) => {
                            tracing::info!("pipeline reached EOS");
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod inbound_tests {
    //! #535: when an answer means "new peer", and what is stale after a replacement.

    use super::{classify_inbound, AnswerFrom, Inbound};
    use crate::session::signaling::{IceCandidate, PcId, SignalMsg};

    fn answer(pc: PcId, ufrag: &str) -> SignalMsg {
        SignalMsg::answer(format!("v=0\r\na=ice-ufrag:{ufrag}\r\n"), Some(pc))
    }

    fn ice() -> SignalMsg {
        SignalMsg::Ice {
            candidate: IceCandidate {
                candidate: "candidate:1 1 UDP 1 192.0.2.1 1 typ host".into(),
                sdp_mid: None,
                sdp_m_line_index: Some(0),
            },
            pc: None,
        }
    }

    #[test]
    fn an_answer_from_the_negotiated_peer_applies() {
        let mut unanswered = false;
        assert_eq!(
            classify_inbound(&answer(PcId::Video, "aaaa"), &mut unanswered, &[], |_| {
                AnswerFrom::ThisPeer
            }),
            Inbound::Apply
        );
    }

    #[test]
    fn an_answer_from_another_peer_asks_for_a_new_transport_on_its_pc() {
        let mut unanswered = false;
        assert_eq!(
            classify_inbound(&answer(PcId::Audio, "bbbb"), &mut unanswered, &[], |_| {
                AnswerFrom::NewPeer
            }),
            Inbound::NewPeer(PcId::Audio)
        );
    }

    /// Nothing is applied, so the transport is not answered yet either.
    #[test]
    fn an_answer_the_transport_cannot_take_yet_asks_for_another_offer() {
        let mut unanswered = true;
        assert_eq!(
            classify_inbound(&answer(PcId::Video, "bbbb"), &mut unanswered, &[], |_| {
                AnswerFrom::ThisPeerCorrecting
            }),
            Inbound::Reoffer(PcId::Video)
        );
        assert!(unanswered);
    }

    /// The first answer to a replaced transport's offer ends the stale window. A fresh
    /// transport has negotiated with nobody, so `new_peer` is false for it.
    #[test]
    fn the_answer_to_a_fresh_transport_applies_and_reopens_candidates() {
        let mut unanswered = true;
        assert_eq!(
            classify_inbound(&ice(), &mut unanswered, &[], |_| unreachable!()),
            Inbound::Stale
        );
        assert_eq!(
            classify_inbound(&answer(PcId::Video, "bbbb"), &mut unanswered, &[], |_| {
                AnswerFrom::ThisPeer
            }),
            Inbound::Apply
        );
        assert!(!unanswered);
        assert_eq!(
            classify_inbound(&ice(), &mut unanswered, &[], |_| unreachable!()),
            Inbound::Apply
        );
    }

    /// An answer the displaced page sent before its socket closed can still arrive. It
    /// must not bind the transport built for the page that displaced it, and once that
    /// page has answered it must not pass for a newer peer either.
    #[test]
    fn an_answer_from_a_displaced_peer_is_dropped_whenever_it_arrives() {
        let displaced = ["aaaa".to_string()];
        let mut unanswered = true;
        assert_eq!(
            classify_inbound(
                &answer(PcId::Video, "aaaa"),
                &mut unanswered,
                &displaced,
                |_| { unreachable!() }
            ),
            Inbound::Stale
        );
        assert!(
            unanswered,
            "the new transport is still waiting for its own answer"
        );
        unanswered = false;
        assert_eq!(
            classify_inbound(
                &answer(PcId::Video, "aaaa"),
                &mut unanswered,
                &displaced,
                |_| { unreachable!() }
            ),
            Inbound::Stale
        );
    }

    /// A third page that attaches before the second one answered gets the transport
    /// that was built: it is unused, and the second page's socket is already closed.
    #[test]
    fn a_newer_peer_takes_a_transport_nobody_answered() {
        let displaced = ["aaaa".to_string()];
        let mut unanswered = true;
        assert_eq!(
            classify_inbound(
                &answer(PcId::Video, "cccc"),
                &mut unanswered,
                &displaced,
                |_| { AnswerFrom::ThisPeer }
            ),
            Inbound::Apply
        );
    }

    /// `restart_ice` is never a reason to replace: the same peer asks for it in recovery.
    #[test]
    fn a_restart_request_always_applies() {
        let mut unanswered = false;
        let restart = SignalMsg::RestartIce {
            pc: Some(PcId::Video),
        };
        assert_eq!(
            classify_inbound(&restart, &mut unanswered, &[], |_| unreachable!()),
            Inbound::Apply
        );
    }
}

#[cfg(test)]
mod pc_routing_tests {
    //! #523: the routing decision for pc-addressed signaling messages, in
    //! isolation from `gst::Element` construction (no GStreamer init needed).

    use super::{resolve_pc_target, PcTarget};
    use crate::session::signaling::PcId;

    #[test]
    fn video_target_when_pc_absent() {
        assert_eq!(resolve_pc_target(None, true), PcTarget::Video);
        assert_eq!(resolve_pc_target(None, false), PcTarget::Video);
    }

    #[test]
    fn video_target_when_pc_is_video() {
        assert_eq!(resolve_pc_target(Some(PcId::Video), true), PcTarget::Video);
        assert_eq!(resolve_pc_target(Some(PcId::Video), false), PcTarget::Video);
    }

    #[test]
    fn audio_target_when_pc_is_audio_and_present() {
        assert_eq!(resolve_pc_target(Some(PcId::Audio), true), PcTarget::Audio);
    }

    #[test]
    fn audio_absent_never_falls_back_to_video() {
        // The #523 regression: pc:audio on an audio-disabled session (no
        // audio webrtcbin) must resolve to AudioAbsent, never Video.
        assert_eq!(
            resolve_pc_target(Some(PcId::Audio), false),
            PcTarget::AudioAbsent
        );
    }
}
