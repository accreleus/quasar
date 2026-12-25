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
//!
//! Amendment 111 (`protocol/signaling-transport-failed.md` §4): `offer` may carry
//! `offer_seq`, `answer` may echo it and carry `accepts`, and the host may send
//! `transport_failed`. A peer that knows none of them sees the shapes it always did.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Host -> client. SDP offer (host is the offerer).
    Offer {
        sdp: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pc: Option<PcId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offer_seq: Option<u64>,
    },
    /// Client -> host. SDP answer.
    Answer {
        sdp: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pc: Option<PcId>,
        /// The `offer_seq` of the offer it answers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offer_seq: Option<u64>,
        /// The host -> client types this client handles.
        #[serde(
            default,
            deserialize_with = "accepts_list",
            skip_serializing_if = "Vec::is_empty"
        )]
        accepts: Vec<String>,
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
    /// Host -> client, only to an attachment whose applied answer listed it in `accepts`.
    #[serde(rename = "transport_failed")]
    TransportFailed { pc: Option<PcId>, reason: String },
}

/// The `accepts` value, and message type, of [`SignalMsg::TransportFailed`].
pub const TRANSPORT_FAILED: &str = "transport_failed";

/// `accepts`, read so that a value this host does not know never costs the answer: anything
/// that is not a string is skipped, and anything that is not a list is no list.
fn accepts_list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Array(values) => values
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    })
}

/// Amendment 42 `code`s.
pub const TAKEOVER_ABANDONED: &str = "takeover_abandoned";
pub const TAKEOVER_RATE_LIMITED: &str = "takeover_rate_limited";
/// A WebTransport client took the session (amendment 54); the control plane closes `4410`.
pub const TAKEN_OVER: &str = "taken_over";

impl SignalMsg {
    /// An offer as `webrtcbin` made it; `offer_seq` is `None` outside a session runtime.
    pub fn offer(sdp: String, pc: PcId, offer_seq: Option<u64>) -> Self {
        SignalMsg::Offer {
            sdp,
            pc: Some(pc),
            offer_seq,
        }
    }

    /// An answer with no amendment 111 field, as every client before it sends.
    pub fn answer(sdp: String, pc: Option<PcId>) -> Self {
        SignalMsg::Answer {
            sdp,
            pc,
            offer_seq: None,
            accepts: Vec::new(),
        }
    }

    /// The report that `pc`'s transport failed (`reason` has one value so far).
    pub fn transport_failed(pc: PcId) -> Self {
        SignalMsg::TransportFailed {
            pc: Some(pc),
            reason: "ice_failed".to_string(),
        }
    }

    /// The `error` that tells the client holding signaling why it gets no media on `pc`.
    pub fn takeover_error(code: &str, pc: PcId, message: &str) -> Self {
        SignalMsg::Error {
            message: message.to_string(),
            code: Some(code.to_string()),
            pc: Some(pc),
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
        let m = SignalMsg::offer("v=0\r\n".to_string(), PcId::Audio, None);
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
            SignalMsg::Answer {
                sdp,
                pc,
                offer_seq,
                accepts,
            } => {
                assert_eq!(sdp, "v=0\r\n");
                assert_eq!(pc, None);
                assert_eq!((offer_seq, accepts), (None, Vec::new()));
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

    /// Amendment 111 §4, the three shapes as the contract prints them.
    #[test]
    fn amendment_111_shapes_match_the_contract() {
        let offer = SignalMsg::Offer {
            sdp: "v=0".to_string(),
            pc: Some(PcId::Video),
            offer_seq: Some(7),
        };
        assert_eq!(
            serde_json::to_value(&offer).unwrap(),
            serde_json::json!({ "type": "offer", "pc": "video", "offer_seq": 7, "sdp": "v=0" })
        );
        let answer = r#"{ "type": "answer", "pc": "video", "offer_seq": 7, "accepts": ["transport_failed"], "sdp": "v=0" }"#;
        match SignalMsg::from_json(answer).unwrap() {
            SignalMsg::Answer {
                offer_seq, accepts, ..
            } => assert_eq!(
                (offer_seq, accepts),
                (Some(7), vec![TRANSPORT_FAILED.to_string()])
            ),
            other => panic!("expected answer, got {other:?}"),
        }
        assert_eq!(
            SignalMsg::transport_failed(PcId::Video).to_json().unwrap(),
            r#"{"type":"transport_failed","pc":"video","reason":"ice_failed"}"#
        );
    }

    /// §3 "Unknown values": an `accepts` value this host does not know is ignored, whatever
    /// its JSON type, and the answer still parses.
    #[test]
    fn an_unknown_accepts_value_is_ignored_and_never_costs_the_answer() {
        for (accepts, want) in [
            (
                r#"["future_type","transport_failed"]"#,
                vec!["future_type", "transport_failed"],
            ),
            (
                r#"[7, null, {"a":1}, "transport_failed"]"#,
                vec!["transport_failed"],
            ),
            (r#""transport_failed""#, vec![]),
            ("null", vec![]),
            ("{}", vec![]),
        ] {
            let json = format!(r#"{{"type":"answer","sdp":"v=0","accepts":{accepts}}}"#);
            match SignalMsg::from_json(&json).unwrap() {
                SignalMsg::Answer { accepts, .. } => assert_eq!(accepts, want, "{json}"),
                other => panic!("expected answer, got {other:?}"),
            }
        }
    }

    /// §4 (B3, B4): a field this build does not know is ignored on every message.
    #[test]
    fn an_unknown_field_is_ignored() {
        for json in [
            r#"{"type":"answer","sdp":"v=0","some_later_field":{"x":1}}"#,
            r#"{"type":"restart_ice","pc":"video","some_later_field":1}"#,
            r#"{"type":"ice","candidate":{"candidate":"c","sdpMid":"0","sdpMLineIndex":0},"some_later_field":1}"#,
        ] {
            SignalMsg::from_json(json).unwrap_or_else(|e| panic!("{json}: {e}"));
        }
    }

    #[test]
    fn bye_has_only_type() {
        assert_eq!(SignalMsg::Bye.to_json().unwrap(), r#"{"type":"bye"}"#);
    }
}
