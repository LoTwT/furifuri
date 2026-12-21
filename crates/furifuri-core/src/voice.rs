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
}
