//! Signaling wire types — a faithful, 1:1 encoding of `protocol/signaling.md`.
//! Frozen interface: the JSON shapes here must match the protocol doc byte-for-byte.
//!
//!   Host -> client:   {"type":"offer","sdp":"..."}
//!                     {"type":"ice","candidate":{"candidate":"...","sdpMid":"0","sdpMLineIndex":0}}
//!   Client -> host:   {"type":"answer","sdp":"..."}
//!                     {"type":"ice","candidate":{...}}
//!   Either direction: {"type":"error","message":"..."}
//!                     (host -> client may add "code" and "pc", amendment 42)
//!                     {"type":"bye"}
//!
//! The control plane relays this exact inner `msg` over the agent-API WebSocket
//! (agent-api.md §Signaling relay) — the shapes don't change, only the transport.
//!
//! #304 amendment: `offer`/`answer`/`ice` carry an optional `pc` field
//! (`"video"` or `"audio"`) identifying which PeerConnection the message belongs
//! to. Absent → `"video"` (backwards-compatible). The host creates two
//! webrtcbin instances when audio is enabled; the video PC carries video + the
//! `"input"` DataChannel, the audio PC carries only audio.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Which PeerConnection a signaling message belongs to (#304). The video PC
/// carries video + the `"input"` DataChannel; the audio PC carries only audio.
/// Serialised as `"video"` / `"audio"` (lowercase, matching the protocol doc).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PcId {
    #[default]
    Video,
    Audio,
}

impl fmt::Display for PcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PcId::Video => f.write_str("video"),
            PcId::Audio => f.write_str("audio"),
        }
    }
}

/// One ICE candidate, in the browser `RTCIceCandidateInit` shape the protocol
/// mandates. `sdp_mid` / `sdp_m_line_index` serialize to the camelCase wire
/// names `sdpMid` / `sdpMLineIndex`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IceCandidate {
    pub candidate: String,
    #[serde(rename = "sdpMid")]
    pub sdp_mid: Option<String>,
    #[serde(rename = "sdpMLineIndex")]
    pub sdp_m_line_index: Option<u32>,
}

/// A signaling message. `#[serde(tag = "type")]` produces/consumes the
/// `"type"`-discriminated objects the protocol defines, variant names lowercased
/// to match (`offer`, `answer`, `ice`, `error`, `bye`).
///
/// The `pc` field on `Offer`/`Answer`/`Ice` is **optional** (#304): it serialises
/// only when `Some` (`skip_serializing_if`), so a pre-#304 peer sees the same
/// shapes it always did; an absent `pc` deserialises to `PcId::Video`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SignalMsg {
    /// Host -> client. SDP offer (host is the offerer). `offer_seq`: amendment 111.
    Offer {
        sdp: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pc: Option<PcId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offer_seq: Option<u64>,
    },
    /// Client -> host. SDP answer; `offer_seq` echoes the offer's (amendment 111), and
    /// `accepts` names the optional host messages this peer reads ([`TRANSPORT_FAILED`]).
    Answer {
        sdp: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pc: Option<PcId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offer_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accepts: Option<Vec<String>>,
    },
    /// Either direction. Trickled ICE candidate.
    Ice {
        candidate: IceCandidate,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pc: Option<PcId>,
    },
    /// Client -> host. Ask the offerer to generate an ICE-restart offer.
    #[serde(rename = "restart_ice")]
    RestartIce {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pc: Option<PcId>,
    },
    /// Host -> client. The ICE agent of `pc`'s transport failed (amendment 111).
    #[serde(rename = "transport_failed")]
    TransportFailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pc: Option<PcId>,
        reason: String,
    },
    /// Either direction (diagnostics). From the host, `code` says why a taking client gets
    /// no media (signaling.md, amendment 42); `pc` absent means video.
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pc: Option<PcId>,
    },
    /// Either direction (diagnostics).
    Bye,
}

/// Amendment 42 `code`s.
pub const TAKEOVER_ABANDONED: &str = "takeover_abandoned";
pub const TAKEOVER_RATE_LIMITED: &str = "takeover_rate_limited";
/// The `accepts` entry a peer declares to be sent `transport_failed` (amendment 111): a
/// client that does not know a message type may fail on it.
pub const TRANSPORT_FAILED: &str = "transport_failed";
/// A WebTransport client took the session (amendment 54); the control plane closes `4410`.
pub const TAKEN_OVER: &str = "taken_over";

impl SignalMsg {
    /// The `error` that tells the client holding signaling why it gets no media on `pc`.
    pub fn takeover_error(code: &str, pc: PcId, message: &str) -> Self {
        SignalMsg::Error {
            message: message.to_string(),
            code: Some(code.to_string()),
            pc: Some(pc),
        }
    }

    /// Amendment 111's report that `pc`'s ICE failed.
    pub fn ice_failed(pc: PcId) -> Self {
        SignalMsg::TransportFailed {
            pc: Some(pc),
            reason: "ice_failed".to_string(),
        }
    }

    /// The `error` that tells the client holding signaling a WebTransport client took the
    /// session; the control plane relays it and closes that socket `4410`.
    pub fn taken_over() -> Self {
        SignalMsg::Error {
            message: "the session was taken over by another client".to_string(),
            code: Some(TAKEN_OVER.to_string()),
            pc: None,
        }
    }

    /// Serialize to a compact JSON string for one WebSocket text frame.
    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }

    /// Parse one WebSocket text frame.
    pub fn from_json(s: &str) -> serde_json::Result<Self> {
        serde_json::from_str(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frame the control plane's relay closes `4410` on: its test
    /// (`signal.TestAgentTakenOverErrorClosesWith4410`) is fed this same file.
    #[test]
    fn taken_over_is_the_frame_the_control_plane_is_tested_with() {
        let fixture = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../testdata/signaling/taken_over.json"
        ))
        .unwrap();
        assert_eq!(
            SignalMsg::taken_over().to_json().unwrap(),
            fixture.trim_end()
        );
    }

    #[test]
    fn offer_roundtrips_to_protocol_shape() {
        let m = SignalMsg::Offer {
            sdp: "v=0\r\n".to_string(),
            pc: None,
            offer_seq: None,
        };
        let json = m.to_json().unwrap();
        assert_eq!(json, r#"{"type":"offer","sdp":"v=0\r\n"}"#);
    }

    #[test]
    fn offer_with_pc_serializes_pc_field() {
        let m = SignalMsg::Offer {
            sdp: "v=0\r\n".to_string(),
            pc: Some(PcId::Audio),
            offer_seq: None,
        };
        let json = m.to_json().unwrap();
        assert_eq!(json, r#"{"type":"offer","sdp":"v=0\r\n","pc":"audio"}"#);
    }

    #[test]
    fn answer_with_pc_parses_back() {
        let json = r#"{"type":"answer","pc":"video","sdp":"v=0\r\n"}"#;
        match SignalMsg::from_json(json).unwrap() {
            SignalMsg::Answer { sdp, pc, .. } => {
                assert_eq!(sdp, "v=0\r\n");
                assert_eq!(pc, Some(PcId::Video));
            }
            other => panic!("expected answer, got {other:?}"),
        }
    }

    #[test]
    fn answer_parses_from_protocol_shape() {
        // Pre-#304 shape: no pc field → defaults to None (treated as Video).
        let json = r#"{"type":"answer","sdp":"v=0\r\n"}"#;
        match SignalMsg::from_json(json).unwrap() {
            SignalMsg::Answer { sdp, pc, .. } => {
                assert_eq!(sdp, "v=0\r\n");
                assert_eq!(pc, None);
            }
            other => panic!("expected answer, got {other:?}"),
        }
    }

    #[test]
    fn ice_uses_camelcase_wire_names() {
        let m = SignalMsg::Ice {
            candidate: IceCandidate {
                candidate: "candidate:1 1 UDP 2122252543 10.0.0.1 54321 typ host".to_string(),
                sdp_mid: Some("0".to_string()),
                sdp_m_line_index: Some(0),
            },
            pc: None,
        };
        let json = m.to_json().unwrap();
        assert!(json.contains(r#""sdpMid":"0""#), "got {json}");
        assert!(json.contains(r#""sdpMLineIndex":0"#), "got {json}");
        // And it parses back.
        let back = SignalMsg::from_json(&json).unwrap();
        matches!(back, SignalMsg::Ice { .. });
    }

    #[test]
    fn ice_with_pc_serializes_and_parses() {
        let m = SignalMsg::Ice {
            candidate: IceCandidate {
                candidate: "candidate:1 1 UDP 2122252543 10.0.0.1 54321 typ host".to_string(),
                sdp_mid: Some("0".to_string()),
                sdp_m_line_index: Some(0),
            },
            pc: Some(PcId::Audio),
        };
        let json = m.to_json().unwrap();
        assert!(json.contains(r#""pc":"audio""#), "got {json}");
        match SignalMsg::from_json(&json).unwrap() {
            SignalMsg::Ice { pc, .. } => assert_eq!(pc, Some(PcId::Audio)),
            other => panic!("expected ice, got {other:?}"),
        }
    }

    #[test]
    fn restart_ice_matches_protocol_shape() {
        let m = SignalMsg::RestartIce {
            pc: Some(PcId::Video),
        };
        assert_eq!(
            m.to_json().unwrap(),
            r#"{"type":"restart_ice","pc":"video"}"#
        );
    }

    #[test]
    fn a_takeover_error_matches_amendment_42_and_a_plain_one_is_unchanged() {
        let m = SignalMsg::takeover_error(TAKEOVER_RATE_LIMITED, PcId::Video, "busy");
        assert_eq!(
            m.to_json().unwrap(),
            r#"{"type":"error","message":"busy","code":"takeover_rate_limited","pc":"video"}"#
        );
        let plain = r#"{"type":"error","message":"x"}"#;
        let parsed = SignalMsg::from_json(plain).unwrap();
        assert!(matches!(
            &parsed,
            SignalMsg::Error {
                code: None,
                pc: None,
                ..
            }
        ));
        assert_eq!(parsed.to_json().unwrap(), plain);
    }

    #[test]
    fn amendment_111_shapes() {
        assert_eq!(
            SignalMsg::ice_failed(PcId::Video).to_json().unwrap(),
            r#"{"type":"transport_failed","pc":"video","reason":"ice_failed"}"#
        );
        let offer = SignalMsg::Offer {
            sdp: "v=0".into(),
            pc: Some(PcId::Video),
            offer_seq: Some(7),
        };
        assert_eq!(
            offer.to_json().unwrap(),
            r#"{"type":"offer","sdp":"v=0","pc":"video","offer_seq":7}"#
        );
        let json = r#"{"type":"answer","pc":"video","offer_seq":7,"accepts":["transport_failed"],"sdp":"v=0"}"#;
        match SignalMsg::from_json(json).unwrap() {
            SignalMsg::Answer {
                offer_seq, accepts, ..
            } => {
                assert_eq!(offer_seq, Some(7));
                assert_eq!(accepts, Some(vec![TRANSPORT_FAILED.to_string()]));
            }
            other => panic!("expected answer, got {other:?}"),
        }
    }

    #[test]
    fn bye_has_only_type() {
        assert_eq!(SignalMsg::Bye.to_json().unwrap(), r#"{"type":"bye"}"#);
    }
}
