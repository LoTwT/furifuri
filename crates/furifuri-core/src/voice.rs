//! Pure synchronous voice control-plane, speech segment, caption snapshot, and
//! follow-up environment models shared across `furifuri-core`, `furifuri-voice`,
//! `furifuri-audio`, and `furifuri-native`.

use std::ops::Range;

use serde::{Deserialize, Serialize};

/// Speech output policy mode selected for a turn or active segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechMode {
    #[default]
    Silent,
    Verbatim,
    Progressive,
    TailSummary,
}

impl SpeechMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Silent => "silent",
            Self::Verbatim => "verbatim",
            Self::Progressive => "progressive",
            Self::TailSummary => "tail_summary",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "silent" => Some(Self::Silent),
            "verbatim" => Some(Self::Verbatim),
            "progressive" => Some(Self::Progressive),
            "tail_summary" => Some(Self::TailSummary),
            _ => None,
        }
    }
}

/// Semantic kind of an emitted [`SpeechSegment`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentKind {
    #[default]
    Verbatim,
    Bridge,
    StatusHint,
    TailSummary,
}

impl SegmentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verbatim => "verbatim",
            Self::Bridge => "bridge",
            Self::StatusHint => "status_hint",
            Self::TailSummary => "tail_summary",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "verbatim" => Some(Self::Verbatim),
            "bridge" => Some(Self::Bridge),
            "status_hint" => Some(Self::StatusHint),
            "tail_summary" => Some(Self::TailSummary),
            _ => None,
        }
    }
}

/// A sanitized, chunked unit of speech queued for synthesis and playback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechSegment {
    pub segment_id: String,
    pub turn_id: String,
    pub kind: SegmentKind,
    /// Optional byte range inside the raw generated text corresponding to this segment.
    #[serde(default)]
    pub source: Option<Range<usize>>,
    /// Sanitized speakable text sent to TTS and shown as L1 caption.
    pub spoken_text: String,
    /// Ordered `(spoken_char_idx, source_byte_offset_in_generated)` anchors mapping UTF-8
    /// character indices in `spoken_text` to **absolute UTF-8 byte offsets** in the turn's
    /// raw generated text (never relative to `source.start`), aligned to valid UTF-8 character
    /// boundaries for accurate barge-in truncation.
    #[serde(default)]
    pub anchors: Vec<(u32, usize)>,
}

/// Low-frequency L1 caption snapshot projected into [`crate::SessionProjection`].
///
/// Intentionally excludes high-frequency playback telemetry (`played_ms`, audio meters).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechCaptionSnapshot {
    pub turn_id: String,
    pub segment_id: String,
    pub text: String,
    pub kind: SegmentKind,
    pub mode: SpeechMode,
}

/// Physical transport type of a host audio input or output endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioTransport {
    BuiltIn,
    Usb,
    Bluetooth,
    Other,
    #[default]
    Unknown,
}

impl AudioTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BuiltIn => "built_in",
            Self::Usb => "usb",
            Self::Bluetooth => "bluetooth",
            Self::Other => "other",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "built_in" => Some(Self::BuiltIn),
            "usb" => Some(Self::Usb),
            "bluetooth" => Some(Self::Bluetooth),
            "other" => Some(Self::Other),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// Observed system media playback state used to gate post-speech follow-up listening.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaActivity {
    Active,
    Inactive,
    #[default]
    Unknown,
}

impl MediaActivity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Inactive => "inactive",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "inactive" => Some(Self::Inactive),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// Environment snapshot consulted when deciding whether to open or sustain a follow-up window.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct FollowUpEnvironment {
    #[serde(default)]
    pub input_transport: AudioTransport,
    #[serde(default)]
    pub output_transport: AudioTransport,
    #[serde(default)]
    pub media_activity: MediaActivity,
    #[serde(default)]
    pub last_ptt_rms: Option<f32>,
}

/// Selected voice conversation transport engine (`cascade` default vs experimental `live`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceTransportMode {
    #[default]
    Cascade,
    Live,
}

impl VoiceTransportMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cascade => "cascade",
            Self::Live => "live",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "cascade" => Some(Self::Cascade),
            "live" => Some(Self::Live),
            _ => None,
        }
    }
}

/// Lifecycle state of the full-duplex Gemini Live session coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveSessionState {
    #[default]
    Disconnected,
    Connecting,
    Ready,
    Listening,
    Speaking,
    Sleeping,
    Reconnecting,
    Fallback,
}

impl LiveSessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Connecting => "connecting",
            Self::Ready => "ready",
            Self::Listening => "listening",
            Self::Speaking => "speaking",
            Self::Sleeping => "sleeping",
            Self::Reconnecting => "reconnecting",
            Self::Fallback => "fallback",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "disconnected" => Some(Self::Disconnected),
            "connecting" => Some(Self::Connecting),
            "ready" => Some(Self::Ready),
            "listening" => Some(Self::Listening),
            "speaking" => Some(Self::Speaking),
            "sleeping" => Some(Self::Sleeping),
            "reconnecting" => Some(Self::Reconnecting),
            "fallback" => Some(Self::Fallback),
            _ => None,
        }
    }
}

/// Execution behavior declared for a Gemini Live function declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LiveToolBehavior {
    #[default]
    Blocking,
    NonBlocking,
}

impl LiveToolBehavior {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocking => "BLOCKING",
            Self::NonBlocking => "NON_BLOCKING",
        }
    }
}

/// Delivery scheduling hint attached to a Gemini Live `toolResponse` function response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LiveToolScheduling {
    #[default]
    Interrupt,
    WhenIdle,
    Silent,
}

impl LiveToolScheduling {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interrupt => "INTERRUPT",
            Self::WhenIdle => "WHEN_IDLE",
            Self::Silent => "SILENT",
        }
    }
}

/// Wire DTO for a Gemini Live `setup.tools[].functionDeclarations[]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveFunctionDeclaration {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior: Option<LiveToolBehavior>,
}

/// Wire DTO for an incoming `toolCall.functionCalls[]` request from Gemini Live.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveToolCall {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub args: serde_json::Value,
}

/// Wire DTO for an incoming `toolCallCancellation` frame from Gemini Live.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveToolCallCancellation {
    #[serde(default)]
    pub ids: Vec<String>,
}

/// Wire DTO for an outgoing `toolResponse.functionResponses[]` payload sent to Gemini Live.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveToolResponse {
    pub id: String,
    pub name: String,
    pub response: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduling: Option<LiveToolScheduling>,
}

/// Wire DTO for Gemini Live `usageMetadata` token accounting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveUsageMetadata {
    #[serde(default)]
    pub prompt_token_count: u64,
    #[serde(default)]
    pub response_token_count: u64,
    #[serde(default)]
    pub total_token_count: u64,
    #[serde(default)]
    pub cached_content_token_count: u64,
}

/// Unified typed event emitted by `GeminiLiveClient` over its bounded event channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum LiveSessionEvent {
    SetupComplete,
    AudioChunk {
        pcm_i16: Vec<i16>,
        sample_rate_hz: u32,
    },
    InputTranscription {
        text: String,
        finished: bool,
    },
    OutputTranscription {
        text: String,
        finished: bool,
    },
    TurnComplete,
    Interrupted,
    ToolCall(Vec<LiveToolCall>),
    ToolCallCancellation(LiveToolCallCancellation),
    SessionResumptionUpdate {
        new_handle: Option<String>,
        resumable: bool,
    },
    GoAway {
        time_left_ms: Option<u64>,
    },
    UsageMetadata(LiveUsageMetadata),
    Disconnected {
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_enums_and_models_roundtrip() {
        for mode in [
            SpeechMode::Silent,
            SpeechMode::Verbatim,
            SpeechMode::Progressive,
            SpeechMode::TailSummary,
        ] {
            assert_eq!(SpeechMode::parse(mode.as_str()), Some(mode));
        }

        for kind in [
            SegmentKind::Verbatim,
            SegmentKind::Bridge,
            SegmentKind::StatusHint,
            SegmentKind::TailSummary,
        ] {
            assert_eq!(SegmentKind::parse(kind.as_str()), Some(kind));
        }

        for transport in [
            AudioTransport::BuiltIn,
            AudioTransport::Usb,
            AudioTransport::Bluetooth,
            AudioTransport::Other,
            AudioTransport::Unknown,
        ] {
            assert_eq!(AudioTransport::parse(transport.as_str()), Some(transport));
        }

        for activity in [
            MediaActivity::Active,
            MediaActivity::Inactive,
            MediaActivity::Unknown,
        ] {
            assert_eq!(MediaActivity::parse(activity.as_str()), Some(activity));
        }

        let seg = SpeechSegment {
            segment_id: "seg-1".into(),
            turn_id: "t-1".into(),
            kind: SegmentKind::Verbatim,
            source: Some(0..12),
            spoken_text: "你好，世界".into(),
            anchors: vec![(0, 0), (350, 6)],
        };
        let seg_json = serde_json::to_string(&seg).unwrap();
        let parsed_seg: SpeechSegment = serde_json::from_str(&seg_json).unwrap();
        assert_eq!(parsed_seg, seg);

        let env = FollowUpEnvironment {
            input_transport: AudioTransport::BuiltIn,
            output_transport: AudioTransport::Bluetooth,
            media_activity: MediaActivity::Inactive,
            last_ptt_rms: Some(0.25),
        };
        let env_json = serde_json::to_string(&env).unwrap();
        let parsed_env: FollowUpEnvironment = serde_json::from_str(&env_json).unwrap();
        assert_eq!(parsed_env, env);
    }

    #[test]
    fn live_voice_enums_and_wire_dtos_roundtrip() {
        assert_eq!(VoiceTransportMode::default(), VoiceTransportMode::Cascade);
        for mode in [VoiceTransportMode::Cascade, VoiceTransportMode::Live] {
            assert_eq!(VoiceTransportMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(VoiceTransportMode::parse("invalid"), None);

        for state in [
            LiveSessionState::Disconnected,
            LiveSessionState::Connecting,
            LiveSessionState::Ready,
            LiveSessionState::Listening,
            LiveSessionState::Speaking,
            LiveSessionState::Sleeping,
            LiveSessionState::Reconnecting,
            LiveSessionState::Fallback,
        ] {
            assert_eq!(LiveSessionState::parse(state.as_str()), Some(state));
        }

        assert_eq!(
            serde_json::to_string(&LiveToolBehavior::Blocking).unwrap(),
            "\"BLOCKING\""
        );
        assert_eq!(
            serde_json::to_string(&LiveToolBehavior::NonBlocking).unwrap(),
            "\"NON_BLOCKING\""
        );
        assert_eq!(
            serde_json::to_string(&LiveToolScheduling::Interrupt).unwrap(),
            "\"INTERRUPT\""
        );
        assert_eq!(
            serde_json::to_string(&LiveToolScheduling::WhenIdle).unwrap(),
            "\"WHEN_IDLE\""
        );
        assert_eq!(
            serde_json::to_string(&LiveToolScheduling::Silent).unwrap(),
            "\"SILENT\""
        );

        let decl = LiveFunctionDeclaration {
            name: "delegate_task".into(),
            description: "Run background agent task".into(),
            parameters: Some(serde_json::json!({"type": "OBJECT"})),
            behavior: Some(LiveToolBehavior::NonBlocking),
        };
        let decl_json = serde_json::to_string(&decl).unwrap();
        assert!(decl_json.contains("\"NON_BLOCKING\""));
        assert_eq!(
            serde_json::from_str::<LiveFunctionDeclaration>(&decl_json).unwrap(),
            decl
        );

        let resp = LiveToolResponse {
            id: "call-1".into(),
            name: "delegate_task".into(),
            response: serde_json::json!({"ok": true}),
            scheduling: Some(LiveToolScheduling::WhenIdle),
        };
        let resp_json = serde_json::to_string(&resp).unwrap();
        assert!(resp_json.contains("\"WHEN_IDLE\""));
        assert_eq!(
            serde_json::from_str::<LiveToolResponse>(&resp_json).unwrap(),
            resp
        );

        let events = vec![
            LiveSessionEvent::SetupComplete,
            LiveSessionEvent::AudioChunk {
                pcm_i16: vec![1, -2, 300],
                sample_rate_hz: 24_000,
            },
            LiveSessionEvent::InputTranscription {
                text: "你好".into(),
                finished: true,
            },
            LiveSessionEvent::OutputTranscription {
                text: "在的".into(),
                finished: false,
            },
            LiveSessionEvent::TurnComplete,
            LiveSessionEvent::Interrupted,
            LiveSessionEvent::ToolCall(vec![LiveToolCall {
                id: "tc-1".into(),
                name: "open_app".into(),
                args: serde_json::json!({"app": "Safari"}),
            }]),
            LiveSessionEvent::ToolCallCancellation(LiveToolCallCancellation {
                ids: vec!["tc-1".into()],
            }),
            LiveSessionEvent::SessionResumptionUpdate {
                new_handle: Some("h-123".into()),
                resumable: true,
            },
            LiveSessionEvent::GoAway {
                time_left_ms: Some(15_000),
            },
            LiveSessionEvent::UsageMetadata(LiveUsageMetadata {
                prompt_token_count: 10,
                response_token_count: 20,
                total_token_count: 30,
                cached_content_token_count: 4,
            }),
            LiveSessionEvent::Disconnected {
                reason: "closed".into(),
            },
        ];
        for ev in events {
            let encoded = serde_json::to_string(&ev).unwrap();
            let decoded: LiveSessionEvent = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, ev);
        }
    }
}
