//! Inbound signaling for a session's offerer: classifies each message the control plane
//! relays (agent-api.md §Signaling relay) and applies it to the `webrtcbin` it names.

use anyhow::Result;
use gstreamer as gst;
use gstreamer::prelude::*;

use super::pipeline::{self, AnswerFrom, OutTx, SrdFailTx, SrdOkTx};
use super::signaling::{PcId, SignalMsg};

/// Apply one inbound signaling message to the `webrtcbin` its `pc` field names (#304), as
/// the offerer: accept an answer, add an ICE candidate, restart ICE. `audio_webrtc` is
/// `None` when audio is disabled; `pc: "audio"` messages are then logged and dropped.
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
) -> Result<()> {
    match msg {
        SignalMsg::Answer { sdp, pc, .. } => {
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
        SignalMsg::Offer { .. } => tracing::warn!(
            token = "signaling-unexpected-offer",
            "offerer received an unexpected offer — ignoring"
        ),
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
            // No session id reaches here, so this offer's "offer created" line is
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
