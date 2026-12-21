//! Frozen `VoiceBridge` native module and JS DTO contract for NSH TSX.
//!
//! In M2-PR0 this module freezes all `JsVoice*` / `JsSpeechCaptionSnapshot` /
//! `JsAudioTransportInfo` DTOs and registers deterministic stub methods so M2 UI
//! and backend PRs can develop against stable contracts in parallel without touching
//! `lib.rs` or breaking M1 TSX tests.

use furifuri_core::{
    AudioTransport, MediaActivity, SegmentKind, SpeechCaptionSnapshot, SpeechMode, TtsBackendKind,
    VoiceSettings,
};
use furifuri_voice::types::TtsOutputRouting;
use nsh_core::prelude::{JsError, JsObject, Registry, module};

const _DEFAULT_TTS_ROUTING: TtsOutputRouting = TtsOutputRouting::InProcessPcm;

pub(crate) fn register(registry: &mut Registry) {
    registry.module::<VoiceBridge>();
}

/// Voice pipeline configuration exposed inside [`crate::bridge_agent::JsSettingsView`].
#[derive(Debug, Clone, PartialEq, JsObject)]
pub struct JsVoiceSettingsView {
    pub stt_model: String,
    pub tts_model: String,
    pub tts_voice: String,
    /// `"gemini" | "os_native" | "mock"`
    pub tts_backend: String,
    pub input_device_id: Option<String>,
    pub follow_up_enabled: bool,
    pub follow_up_window_ms: u64,
    pub disable_follow_up_on_bluetooth: bool,
    pub near_field_rms_ratio: f64,
    pub ptt_chime_enabled: bool,
    pub first_sentence_min_chars: u32,
    pub speech_budget_chars: u32,
    pub hotwords_enabled: bool,
}

impl Default for JsVoiceSettingsView {
    fn default() -> Self {
        VoiceSettings::default().into()
    }
}

impl From<VoiceSettings> for JsVoiceSettingsView {
    fn from(value: VoiceSettings) -> Self {
        Self {
            stt_model: value.stt_model,
            tts_model: value.tts_model,
            tts_voice: value.tts_voice,
            tts_backend: value.tts_backend.as_str().to_owned(),
            input_device_id: value.input_device_id,
            follow_up_enabled: value.follow_up_enabled,
            follow_up_window_ms: value.follow_up_window_ms,
            disable_follow_up_on_bluetooth: value.disable_follow_up_on_bluetooth,
            near_field_rms_ratio: f64::from(value.near_field_rms_ratio),
            ptt_chime_enabled: value.ptt_chime_enabled,
            first_sentence_min_chars: value.first_sentence_min_chars.min(u32::MAX as usize) as u32,
            speech_budget_chars: value.speech_budget_chars.min(u32::MAX as usize) as u32,
            hotwords_enabled: value.hotwords_enabled,
        }
    }
}

impl TryFrom<JsVoiceSettingsView> for VoiceSettings {
    type Error = JsError;

    fn try_from(value: JsVoiceSettingsView) -> Result<Self, Self::Error> {
        let tts_backend = TtsBackendKind::parse(&value.tts_backend).ok_or_else(|| {
            JsError::Type(format!("unknown ttsBackend `{}`", value.tts_backend))
        })?;
        if !value.near_field_rms_ratio.is_finite() {
            return Err(JsError::Type(
                "nearFieldRmsRatio must be a finite number".to_owned(),
            ));
        }
        let ratio_f32 = value.near_field_rms_ratio as f32;
        if !ratio_f32.is_finite() {
            return Err(JsError::Type(
                "nearFieldRmsRatio overflows finite f32 range".to_owned(),
            ));
        }

        let input_device_id = value.input_device_id.and_then(|id| {
            let trimmed = id.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });

        let parsed = Self {
            stt_model: value.stt_model.trim().to_owned(),
            tts_model: value.tts_model.trim().to_owned(),
            tts_voice: value.tts_voice.trim().to_owned(),
            tts_backend,
            input_device_id,
            follow_up_enabled: value.follow_up_enabled,
            follow_up_window_ms: value.follow_up_window_ms,
            disable_follow_up_on_bluetooth: value.disable_follow_up_on_bluetooth,
            near_field_rms_ratio: ratio_f32,
            ptt_chime_enabled: value.ptt_chime_enabled,
            first_sentence_min_chars: value.first_sentence_min_chars as usize,
            speech_budget_chars: value.speech_budget_chars as usize,
            hotwords_enabled: value.hotwords_enabled,
        };
        parsed.validate().map_err(JsError::Type)?;
        Ok(parsed)
    }
}

/// Low-frequency L1 speech caption snapshot exposed inside [`crate::bridge_ui::JsSessionProjection`].
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsSpeechCaptionSnapshot {
    pub turn_id: String,
    pub segment_id: String,
    pub text: String,
    /// `"verbatim" | "bridge" | "status_hint" | "tail_summary"`
    pub kind: String,
    /// `"silent" | "verbatim" | "progressive" | "tail_summary"`
    pub mode: String,
}

impl From<SpeechCaptionSnapshot> for JsSpeechCaptionSnapshot {
    fn from(value: SpeechCaptionSnapshot) -> Self {
        Self {
            turn_id: value.turn_id,
            segment_id: value.segment_id,
            text: value.text,
            kind: value.kind.as_str().to_owned(),
            mode: value.mode.as_str().to_owned(),
        }
    }
}

impl TryFrom<JsSpeechCaptionSnapshot> for SpeechCaptionSnapshot {
    type Error = JsError;

    fn try_from(value: JsSpeechCaptionSnapshot) -> Result<Self, Self::Error> {
        let kind = SegmentKind::parse(&value.kind)
            .ok_or_else(|| JsError::Type(format!("unknown speech segment kind `{}`", value.kind)))?;
        let mode = SpeechMode::parse(&value.mode)
            .ok_or_else(|| JsError::Type(format!("unknown speech mode `{}`", value.mode)))?;
        Ok(Self {
            turn_id: value.turn_id,
            segment_id: value.segment_id,
            text: value.text,
            kind,
            mode,
        })
    }
}

/// Snapshot of the voice pipeline control-plane state returned by `VoiceBridge.getVoiceStatus()`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsVoiceStatus {
    pub ready: bool,
    pub stt_active: bool,
    pub tts_active: bool,
    pub follow_up_active: bool,
    pub follow_up_expires_at_ms: Option<u64>,
    /// `"silent" | "verbatim" | "progressive" | "tail_summary"`
    pub speech_mode: String,
    /// `"gemini" | "os_native" | "mock"`
    pub tts_backend: String,
    pub active_segment_id: Option<String>,
    pub caption: Option<JsSpeechCaptionSnapshot>,
    /// `"built_in" | "usb" | "bluetooth" | "other" | "unknown"`
    pub input_transport: String,
    /// `"built_in" | "usb" | "bluetooth" | "other" | "unknown"`
    pub output_transport: String,
    /// `"active" | "inactive" | "unknown"`
    pub media_activity: String,
}

impl Default for JsVoiceStatus {
    fn default() -> Self {
        Self {
            ready: false,
            stt_active: false,
            tts_active: false,
            follow_up_active: false,
            follow_up_expires_at_ms: None,
            speech_mode: SpeechMode::Silent.as_str().to_owned(),
            tts_backend: TtsBackendKind::Gemini.as_str().to_owned(),
            active_segment_id: None,
            caption: None,
            input_transport: AudioTransport::Unknown.as_str().to_owned(),
            output_transport: AudioTransport::Unknown.as_str().to_owned(),
            media_activity: MediaActivity::Unknown.as_str().to_owned(),
        }
    }
}

/// Deterministic action acknowledgement returned by `VoiceBridge` control methods.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsVoiceActionResult {
    pub accepted: bool,
    pub reason: Option<String>,
}

/// Host audio endpoint transport classification returned by `VoiceBridge.listAudioTransports()`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsAudioTransportInfo {
    pub device_id: String,
    pub name: String,
    /// `"input" | "output"`
    pub kind: String,
    /// `"built_in" | "usb" | "bluetooth" | "other" | "unknown"`
    pub transport: String,
    pub is_default: bool,
}

/// Native bridge exposing voice control-plane status, manual read-aloud, stop/follow-up control,
/// and host audio transport discovery to TSX.
#[module]
pub(crate) struct VoiceBridge;

#[module]
impl VoiceBridge {
    /// Returns the current deterministic voice runtime status (stubbed until M2-PR5a).
    pub(crate) fn get_voice_status() -> JsVoiceStatus {
        JsVoiceStatus::default()
    }

    /// Requests manual read-aloud of a single message block (stubbed until M2-PR5a).
    pub(crate) fn speak_block(block_id: String, text: String) -> JsVoiceActionResult {
        if block_id.trim().is_empty() || text.trim().is_empty() {
            return JsVoiceActionResult {
                accepted: false,
                reason: Some("empty_block_or_text".to_owned()),
            };
        }
        JsVoiceActionResult {
            accepted: false,
            reason: Some("voice_pipeline_not_initialized".to_owned()),
        }
    }

    /// Immediately stops active speech synthesis and playback (deterministic no-op stub).
    pub(crate) fn stop_speech() -> JsVoiceActionResult {
        JsVoiceActionResult {
            accepted: true,
            reason: None,
        }
    }

    /// Cancels an active post-speech follow-up listening window (deterministic no-op stub).
    pub(crate) fn cancel_follow_up() -> JsVoiceActionResult {
        JsVoiceActionResult {
            accepted: true,
            reason: None,
        }
    }

    /// Lists detected host audio endpoints and their transport types (empty stub until M2-PR1/5a).
    pub(crate) fn list_audio_transports() -> Vec<JsAudioTransportInfo> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_dto_roundtrips_and_stubs_are_deterministic() {
        let settings = VoiceSettings::default();
        let js_view = JsVoiceSettingsView::from(settings.clone());
        let back = VoiceSettings::try_from(js_view).unwrap();
        assert_eq!(back, settings);

        let caption = SpeechCaptionSnapshot {
            turn_id: "t1".into(),
            segment_id: "seg-1".into(),
            text: "你好世界".into(),
            kind: SegmentKind::Verbatim,
            mode: SpeechMode::Progressive,
        };
        let js_caption = JsSpeechCaptionSnapshot::from(caption.clone());
        assert_eq!(SpeechCaptionSnapshot::try_from(js_caption).unwrap(), caption);

        let status = VoiceBridge::get_voice_status();
        assert!(!status.ready);
        assert_eq!(status.speech_mode, "silent");
        assert_eq!(status.tts_backend, "gemini");
        assert_eq!(status.input_transport, "unknown");
        assert_eq!(status.media_activity, "unknown");

        let empty_speak = VoiceBridge::speak_block(String::new(), "hello".into());
        assert!(!empty_speak.accepted);
        assert_eq!(empty_speak.reason.as_deref(), Some("empty_block_or_text"));

        let stub_speak = VoiceBridge::speak_block("b1".into(), "hello".into());
        assert!(!stub_speak.accepted);
        assert_eq!(
            stub_speak.reason.as_deref(),
            Some("voice_pipeline_not_initialized")
        );

        assert!(VoiceBridge::stop_speech().accepted);
        assert!(VoiceBridge::cancel_follow_up().accepted);
        assert!(VoiceBridge::list_audio_transports().is_empty());
    }

    #[test]
    fn js_voice_settings_rejects_f32_overflow_bounds_and_blank_fields() {
        // 1e100 is finite in f64 but overflows to +inf in f32: MUST be rejected as JsError::Type.
        let overflow = JsVoiceSettingsView {
            near_field_rms_ratio: 1e100,
            ..JsVoiceSettingsView::default()
        };
        assert!(matches!(
            VoiceSettings::try_from(overflow),
            Err(JsError::Type(_))
        ));

        let negative = JsVoiceSettingsView {
            near_field_rms_ratio: -0.1,
            ..JsVoiceSettingsView::default()
        };
        assert!(matches!(
            VoiceSettings::try_from(negative),
            Err(JsError::Type(_))
        ));

        let too_large = JsVoiceSettingsView {
            near_field_rms_ratio: 2.5,
            ..JsVoiceSettingsView::default()
        };
        assert!(matches!(
            VoiceSettings::try_from(too_large),
            Err(JsError::Type(_))
        ));

        let low_window = JsVoiceSettingsView {
            follow_up_window_ms: 500,
            ..JsVoiceSettingsView::default()
        };
        assert!(matches!(
            VoiceSettings::try_from(low_window),
            Err(JsError::Type(_))
        ));

        let zero_min = JsVoiceSettingsView {
            first_sentence_min_chars: 0,
            ..JsVoiceSettingsView::default()
        };
        assert!(matches!(
            VoiceSettings::try_from(zero_min),
            Err(JsError::Type(_))
        ));

        let budget_lt_min = JsVoiceSettingsView {
            first_sentence_min_chars: 20,
            speech_budget_chars: 10,
            ..JsVoiceSettingsView::default()
        };
        assert!(matches!(
            VoiceSettings::try_from(budget_lt_min),
            Err(JsError::Type(_))
        ));

        let blank_stt = JsVoiceSettingsView {
            stt_model: "   ".into(),
            ..JsVoiceSettingsView::default()
        };
        assert!(matches!(
            VoiceSettings::try_from(blank_stt),
            Err(JsError::Type(_))
        ));

        // Blank input_device_id normalizes cleanly to None.
        let blank_device = JsVoiceSettingsView {
            input_device_id: Some("   ".into()),
            ..JsVoiceSettingsView::default()
        };
        let parsed = VoiceSettings::try_from(blank_device).unwrap();
        assert_eq!(parsed.input_device_id, None);
    }
}
