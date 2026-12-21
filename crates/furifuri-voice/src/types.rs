//! Frozen value types for STT/TTS session configuration, streaming transcription events,
//! hotword sets, decoded TTS PCM chunks, playback cursors, and Tail Handoff requests.

use std::fmt;

use furifuri_core::{
    DEFAULT_STT_MODEL, DEFAULT_TTS_MODEL, DEFAULT_TTS_VOICE, ProviderConfig, SensitivityLevel,
};
use serde::{Deserialize, Serialize};

/// Default STT handshake/startup timeout in milliseconds.
pub const DEFAULT_STT_STARTUP_TIMEOUT_MS: u64 = 5_000;
/// Default STT post-`finish_input` finalization timeout in milliseconds.
pub const DEFAULT_STT_FINALIZE_TIMEOUT_MS: u64 = 3_000;
/// Standard mono capture sample rate pushed into [`crate::traits::SttSession::push_audio_16k`].
pub const STT_SAMPLE_RATE_HZ: u32 = 16_000;
/// Default PCM output sample rate for streaming TTS synthesis.
pub const DEFAULT_TTS_SAMPLE_RATE_HZ: u32 = 24_000;
/// Default per-segment TTS request timeout in milliseconds.
pub const DEFAULT_TTS_REQUEST_TIMEOUT_MS: u64 = 30_000;

/// Speech activity / endpointing mode used by an STT session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityMode {
    /// Explicit start/end markers driven by PTT (`keyDown` / `keyUp`).
    #[default]
    Manual,
    /// Server/VAD automatic end-of-utterance detection (e.g. Follow-up window).
    AutoEndpoint,
}

impl ActivityMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::AutoEndpoint => "auto_endpoint",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "manual" => Some(Self::Manual),
            "auto_endpoint" => Some(Self::AutoEndpoint),
            _ => None,
        }
    }
}

/// Immutable hotword bias set supplied at `SttProvider::open()` time.
///
/// Tracks whether sensitivity filtering has been applied so sensitive/secret window titles
/// or tokens are never leaked to an upstream cloud ASR endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HotwordSet {
    pub terms: Vec<String>,
    /// Maximum [`SensitivityLevel`] allowed among the terms in this set.
    #[serde(default)]
    pub max_sensitivity: SensitivityLevel,
    /// Indicates that sensitivity filtering was enforced before constructing this set.
    #[serde(default)]
    pub sensitivity_filtered: bool,
}

impl HotwordSet {
    pub fn new(
        terms: Vec<String>,
        max_sensitivity: SensitivityLevel,
        sensitivity_filtered: bool,
    ) -> Self {
        Self {
            terms,
            max_sensitivity,
            sensitivity_filtered,
        }
    }

    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn terms(&self) -> &[String] {
        &self.terms
    }
}

/// Incremental transcription events emitted by [`crate::traits::SttSession::next_event`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptEvent {
    Partial {
        text: String,
    },
    Final {
        text: String,
        /// Optional BCP-47 language code reported by the ASR provider (e.g.
        /// `gemini-transcribe-live-1`'s `inputTranscription.languageCode`).
        #[serde(default)]
        language_code: Option<String>,
    },
    EndOfTurn,
}

/// Configuration passed into [`crate::traits::SttProvider::open`].
///
/// Implements a custom [`fmt::Debug`] that always redacts `api_key`.
#[derive(Clone)]
pub struct SttSessionConfig {
    pub model: String,
    pub language_hint: Option<String>,
    pub sample_rate_hz: u32,
    pub startup_timeout_ms: u64,
    pub finalize_timeout_ms: u64,
    pub activity_mode: ActivityMode,
    /// Immutable hotword bias terms frozen for the lifetime of this STT session.
    pub hotwords: HotwordSet,
    pub provider: ProviderConfig,
    /// Resolved provider API key (never formatted in `Debug` or logs).
    pub api_key: Option<String>,
}

impl Default for SttSessionConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_STT_MODEL.to_owned(),
            language_hint: None,
            sample_rate_hz: STT_SAMPLE_RATE_HZ,
            startup_timeout_ms: DEFAULT_STT_STARTUP_TIMEOUT_MS,
            finalize_timeout_ms: DEFAULT_STT_FINALIZE_TIMEOUT_MS,
            activity_mode: ActivityMode::Manual,
            hotwords: HotwordSet::default(),
            provider: ProviderConfig::default(),
            api_key: None,
        }
    }
}

impl fmt::Debug for SttSessionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SttSessionConfig")
            .field("model", &self.model)
            .field("language_hint", &self.language_hint)
            .field("sample_rate_hz", &self.sample_rate_hz)
            .field("startup_timeout_ms", &self.startup_timeout_ms)
            .field("finalize_timeout_ms", &self.finalize_timeout_ms)
            .field("activity_mode", &self.activity_mode)
            .field("hotwords_len", &self.hotwords.terms.len())
            .field("hotwords_filtered", &self.hotwords.sensitivity_filtered)
            .field("provider", &self.provider)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Describes how a TTS backend delivers synthesized audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsOutputRouting {
    /// Delivers decoded `f32` PCM chunks through [`crate::traits::TtsStreamSession::next_chunk`]
    /// into [`crate::traits::PlaybackSink`] (enabling in-process AEC3 reference & exact barge-in).
    #[default]
    InProcessPcm,
    /// Plays directly through OS system audio (fallback when PCM capture is unavailable).
    ExternalSystemAudio,
}

impl TtsOutputRouting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProcessPcm => "in_process_pcm",
            Self::ExternalSystemAudio => "external_system_audio",
        }
    }
}

/// Decoded floating-point PCM audio chunk emitted by a [`crate::traits::TtsStreamSession`].
#[derive(Debug, Clone, PartialEq)]
pub struct TtsAudioChunk {
    pub segment_id: String,
    pub pcm_f32: Vec<f32>,
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub is_segment_end: bool,
}

/// Configuration passed into [`crate::traits::TtsProvider::open_session`].
///
/// Implements a custom [`fmt::Debug`] that always redacts `api_key`.
#[derive(Clone)]
pub struct TtsSessionConfig {
    pub model: String,
    pub voice: String,
    pub language_hint: Option<String>,
    pub sample_rate_hz: u32,
    pub request_timeout_ms: u64,
    pub provider: ProviderConfig,
    /// Resolved provider API key (never formatted in `Debug` or logs).
    pub api_key: Option<String>,
}

impl Default for TtsSessionConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_TTS_MODEL.to_owned(),
            voice: DEFAULT_TTS_VOICE.to_owned(),
            language_hint: None,
            sample_rate_hz: DEFAULT_TTS_SAMPLE_RATE_HZ,
            request_timeout_ms: DEFAULT_TTS_REQUEST_TIMEOUT_MS,
            provider: ProviderConfig::default(),
            api_key: None,
        }
    }
}

impl fmt::Debug for TtsSessionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TtsSessionConfig")
            .field("model", &self.model)
            .field("voice", &self.voice)
            .field("language_hint", &self.language_hint)
            .field("sample_rate_hz", &self.sample_rate_hz)
            .field("request_timeout_ms", &self.request_timeout_ms)
            .field("provider", &self.provider)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Current playback cursor reported by [`crate::traits::PlaybackSink::playback_cursor`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PlaybackCursor {
    pub segment_id: Option<String>,
    pub epoch: u64,
    /// Relative milliseconds played **within the current `segment_id`** (resets to `0`
    /// whenever playback transitions to a new segment).
    pub played_ms: u64,
    pub is_playing: bool,
}

/// Input to [`crate::traits::TailSummarizer::summarize_tail`] for Progressive Tail Handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailSummaryRequest {
    pub turn_id: String,
    /// Text already spoken verbatim so the summarizer continues naturally without repeating.
    pub already_spoken_text: String,
    /// Unspoken remainder of the turn's response.
    pub remaining_text: String,
    /// Soft character budget for the spoken handoff summary.
    pub budget_chars: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_configs_redact_api_key_in_debug() {
        let secret = "AIzaSy-very-secret-token-4242";
        let stt = SttSessionConfig {
            api_key: Some(secret.into()),
            ..SttSessionConfig::default()
        };
        let stt_dbg = format!("{stt:?}");
        assert!(!stt_dbg.contains(secret));
        assert!(stt_dbg.contains("[REDACTED]"));

        let tts = TtsSessionConfig {
            api_key: Some(secret.into()),
            ..TtsSessionConfig::default()
        };
        let tts_dbg = format!("{tts:?}");
        assert!(!tts_dbg.contains(secret));
        assert!(tts_dbg.contains("[REDACTED]"));
    }

    #[test]
    fn activity_mode_hotword_set_and_transcript_event_roundtrip() {
        for mode in [ActivityMode::Manual, ActivityMode::AutoEndpoint] {
            assert_eq!(ActivityMode::parse(mode.as_str()), Some(mode));
        }

        let hw = HotwordSet::new(
            vec!["Furifuri".into(), "sonora".into()],
            SensitivityLevel::Normal,
            true,
        );
        assert!(!hw.is_empty());
        assert_eq!(hw.terms().len(), 2);
        assert!(hw.sensitivity_filtered);

        let ev = TranscriptEvent::Final {
            text: "你好世界".into(),
            language_code: Some("zh-CN".into()),
        };
        let json = serde_json::to_string(&ev).unwrap();
        let parsed: TranscriptEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, ev);

        // Backward-compatible deserialization when `language_code` is omitted.
        let legacy: TranscriptEvent =
            serde_json::from_str(r#"{"type":"final","text":"hello"}"#).unwrap();
        assert_eq!(
            legacy,
            TranscriptEvent::Final {
                text: "hello".into(),
                language_code: None,
            }
        );
    }
}
