//! Live `VoiceBridge` native module and frozen M2 JS DTO contract for NSH TSX.
//!
//! Preserves 100% backward compatibility with all frozen M2-PR0 `JsVoice*` /
//! `JsSpeechCaptionSnapshot` / `JsAudioTransportInfo` DTOs and method signatures while
//! wiring them to the unified [`crate::agent_host::AgentHost`] (`VoiceOrchestrator`,
//! `AudioEngine`, `PttRuntime`, `AgentRuntime`, and shared 30Hz `UiPatchCoalescer`).

use furifuri_core::{
    AudioTransport, DEFAULT_LIVE_HANDS_FREE_SILENCE_SECS, DEFAULT_LIVE_IDLE_SLEEP_SECS,
    DEFAULT_LIVE_MODEL, LiveSessionState, MediaActivity, SegmentKind, SpeechCaptionSnapshot,
    SpeechMode, TtsBackendKind, VoiceSettings, VoiceTransportMode,
};
use furifuri_voice::orchestrator::{VoiceActionResult, VoiceOrchestratorStatus};
use nsh_core::prelude::{JsError, JsObject, Registry, module};

use crate::agent_host::{self, HostAudioTransportInfo};

pub(crate) fn register(registry: &mut Registry) {
    registry.module::<VoiceBridge>();
}

/// Voice pipeline configuration exposed inside [`crate::bridge_agent::JsSettingsView`].
#[derive(Debug, Clone, PartialEq, JsObject)]
pub struct JsVoiceSettingsView {
    pub api_base_url: Option<String>,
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
    /// Enables lightweight spoken status hint when model response takes >= 3.5s (default `true`).
    pub status_hints_enabled: Option<bool>,
    /// Selected voice dialogue transport (`"cascade"` default | `"live"` experimental).
    pub voice_transport_mode: Option<String>,
    /// Gemini Live model identifier (default `"gemini-live-1"`).
    pub live_model: Option<String>,
    /// Live idle standby sleep timeout in seconds (`10..=300`, default `45`).
    pub live_idle_sleep_secs: Option<u64>,
    /// Live hands-free continuous silence exit timeout in seconds (`5..=60`, default `18`).
    pub live_hands_free_silence_secs: Option<u64>,
}

impl Default for JsVoiceSettingsView {
    fn default() -> Self {
        VoiceSettings::default().into()
    }
}

impl From<VoiceSettings> for JsVoiceSettingsView {
    fn from(value: VoiceSettings) -> Self {
        Self {
            api_base_url: value.api_base_url,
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
            status_hints_enabled: Some(value.status_hints_enabled),
            voice_transport_mode: Some(value.voice_transport_mode.as_str().to_owned()),
            live_model: Some(value.live_model),
            live_idle_sleep_secs: Some(value.live_idle_sleep_secs),
            live_hands_free_silence_secs: Some(value.live_hands_free_silence_secs),
        }
    }
}

impl TryFrom<JsVoiceSettingsView> for VoiceSettings {
    type Error = JsError;

    fn try_from(value: JsVoiceSettingsView) -> Result<Self, Self::Error> {
        let tts_backend = TtsBackendKind::parse(&value.tts_backend).ok_or_else(|| {
            JsError::Type(format!("unknown ttsBackend `{}`", value.tts_backend))
        })?;
        let voice_transport_mode = match value.voice_transport_mode.as_deref() {
            Some(raw) => VoiceTransportMode::parse(raw).ok_or_else(|| {
                JsError::Type(format!(
                    "unknown voiceTransportMode `{raw}`; expected `cascade` or `live`"
                ))
            })?,
            None => VoiceTransportMode::Cascade,
        };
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

        let api_base_url = value.api_base_url.and_then(|url| {
            let trimmed = url.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });

        let input_device_id = value.input_device_id.and_then(|id| {
            let trimmed = id.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });

        let live_model = value
            .live_model
            .map(|m| m.trim().to_owned())
            .unwrap_or_else(|| DEFAULT_LIVE_MODEL.to_owned());
        let live_idle_sleep_secs = value
            .live_idle_sleep_secs
            .unwrap_or(DEFAULT_LIVE_IDLE_SLEEP_SECS);
        let live_hands_free_silence_secs = value
            .live_hands_free_silence_secs
            .unwrap_or(DEFAULT_LIVE_HANDS_FREE_SILENCE_SECS);

        let parsed = Self {
            api_base_url,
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
            status_hints_enabled: value.status_hints_enabled.unwrap_or(true),
            voice_transport_mode,
            live_model,
            live_idle_sleep_secs,
            live_hands_free_silence_secs,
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
    /// Read-only Gemini Live session state (`"disconnected" | "connecting" | "ready" | "listening" | "speaking" | "sleeping" | "reconnecting" | "fallback"`).
    pub live_session_state: Option<String>,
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
            live_session_state: Some(LiveSessionState::Disconnected.as_str().to_owned()),
        }
    }
}

impl From<VoiceOrchestratorStatus> for JsVoiceStatus {
    fn from(value: VoiceOrchestratorStatus) -> Self {
        Self {
            ready: value.ready,
            stt_active: value.stt_active,
            tts_active: value.tts_active,
            follow_up_active: value.follow_up_active,
            follow_up_expires_at_ms: value.follow_up_expires_at_ms,
            speech_mode: value.speech_mode.as_str().to_owned(),
            tts_backend: value.tts_backend.as_str().to_owned(),
            active_segment_id: value.active_segment_id,
            caption: value.caption.map(Into::into),
            input_transport: value.input_transport.as_str().to_owned(),
            output_transport: value.output_transport.as_str().to_owned(),
            media_activity: value.media_activity.as_str().to_owned(),
            live_session_state: Some(LiveSessionState::Disconnected.as_str().to_owned()),
        }
    }
}

/// Deterministic action acknowledgement returned by `VoiceBridge` control methods.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsVoiceActionResult {
    pub accepted: bool,
    pub reason: Option<String>,
}

impl From<VoiceActionResult> for JsVoiceActionResult {
    fn from(value: VoiceActionResult) -> Self {
        Self {
            accepted: value.accepted,
            reason: value.reason,
        }
    }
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

impl From<HostAudioTransportInfo> for JsAudioTransportInfo {
    fn from(value: HostAudioTransportInfo) -> Self {
        Self {
            device_id: value.device_id,
            name: value.name,
            kind: value.kind,
            transport: value.transport.as_str().to_owned(),
            is_default: value.is_default,
        }
    }
}

/// Debug-only configuration accepted by `VoiceBridge.configureTestVoiceRuntime(...)`.
///
/// Always exported for stable JS `.d.ts` signatures; in release builds the hook rejects calls
/// cleanly without altering runtime state.
#[derive(Debug, Clone, Default, PartialEq, Eq, JsObject)]
pub struct JsTestVoiceRuntimeConfig {
    /// Optional explicit test `data_dir` (remapped safely on Windows if POSIX `/tmp/...`).
    pub data_dir: Option<String>,
    /// Scripted partial STT transcript strings emitted prior to `finish_input()`.
    pub stt_partials: Option<Vec<String>>,
    /// Scripted final STT transcript emitted after `finish_input()`.
    pub stt_final: Option<String>,
    /// Optional multi-session FIFO final STT transcripts (e.g. PTT turn + Follow-up turn).
    pub stt_finals: Option<Vec<String>>,
    /// Optional BCP-47 language code reported on STT `Final` events (e.g. `"zh-CN"`).
    pub stt_language_code: Option<String>,
    /// Synthesized PCM duration per TTS segment in milliseconds (default `200`).
    pub tts_chunk_duration_ms: Option<u32>,
    /// Optional primary TTS error injection (`"retryable"`, `"auth"`, `"network"`, `"no_voice"`).
    pub primary_tts_error: Option<String>,
    /// Mock input transport (`"built_in" | "usb" | "bluetooth" | "other" | "unknown"`).
    pub input_transport: Option<String>,
    /// Mock output transport (`"built_in" | "usb" | "bluetooth" | "other" | "unknown"`).
    pub output_transport: Option<String>,
    /// Mock external media activity (`"active" | "inactive" | "unknown"`).
    pub media_activity: Option<String>,
    /// Whether mock `PlaybackSink` automatically completes pushed segments (default `true`).
    /// Set to `false` to hold playback active for mid-speech barge-in or explicit completion via
    /// `VoiceBridge.finishTestVoicePlayback()`.
    pub auto_finish_playback: Option<bool>,
}

/// Native bridge exposing voice control-plane status, manual read-aloud, stop/follow-up control,
/// host audio transport discovery, and debug-only headless test hooks to TSX.
#[module]
pub(crate) struct VoiceBridge;

#[module]
impl VoiceBridge {
    /// Returns the live voice orchestrator control-plane status snapshot.
    pub(crate) fn get_voice_status() -> JsVoiceStatus {
        match agent_host::ensure_host() {
            Ok(host) => {
                let mut status: JsVoiceStatus = host.voice_status().into();
                status.live_session_state =
                    Some(host.live_session_state().as_str().to_owned());
                status
            }
            Err(_) => JsVoiceStatus::default(),
        }
    }

    /// Returns the read-only Gemini Live session state (`"disconnected" | "connecting" | ...`).
    pub(crate) fn get_live_session_state() -> String {
        match agent_host::ensure_host() {
            Ok(host) => host.live_session_state().as_str().to_owned(),
            Err(_) => LiveSessionState::Disconnected.as_str().to_owned(),
        }
    }

    /// Requests manual read-aloud of a single message block (`ManualBlock` isolated lane).
    pub(crate) fn speak_block(block_id: String, text: String) -> JsVoiceActionResult {
        if block_id.trim().is_empty() || text.trim().is_empty() {
            return JsVoiceActionResult {
                accepted: false,
                reason: Some("empty_block_or_text".to_owned()),
            };
        }
        match agent_host::ensure_host() {
            Ok(host) => host.speak_block(block_id, text).into(),
            Err(err) => JsVoiceActionResult {
                accepted: false,
                reason: Some(err),
            },
        }
    }

    /// Immediately stops active speech synthesis and playback, recording any `AssistantTurn`
    /// barge-in truncation into `AgentRuntime` (never polluting `InterruptedTurnInfo` for
    /// `ManualBlock` read-aloud).
    pub(crate) fn stop_speech() -> JsVoiceActionResult {
        match agent_host::ensure_host() {
            Ok(host) => host.stop_speech().into(),
            Err(_) => JsVoiceActionResult {
                accepted: true,
                reason: None,
            },
        }
    }

    /// Cancels an active post-speech follow-up listening window and releases microphone capture.
    pub(crate) fn cancel_follow_up() -> JsVoiceActionResult {
        match agent_host::ensure_host() {
            Ok(host) => host.cancel_follow_up().into(),
            Err(_) => JsVoiceActionResult {
                accepted: true,
                reason: None,
            },
        }
    }

    /// Lists detected host audio endpoints and their transport types (or mock transports in test mode).
    pub(crate) fn list_audio_transports() -> Vec<JsAudioTransportInfo> {
        match agent_host::ensure_host() {
            Ok(host) => host
                .list_audio_transports()
                .into_iter()
                .map(Into::into)
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Debug-only hook installing a scripted offline voice pipeline (mock STT, primary/fallback TTS,
    /// controllable playback sink, static media probe, and mock transports) onto the active host.
    ///
    /// Always returns `{ accepted: false, reason: "test_hooks_disabled_in_release" }` in release builds.
    pub(crate) fn configure_test_voice_runtime(
        config: JsTestVoiceRuntimeConfig,
    ) -> JsVoiceActionResult {
        #[cfg(debug_assertions)]
        {
            let input_transport = match config
                .input_transport
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => match AudioTransport::parse(raw) {
                    Some(parsed) => Some(parsed),
                    None => {
                        return JsVoiceActionResult {
                            accepted: false,
                            reason: Some(format!("unknown_input_transport:{raw}")),
                        };
                    }
                },
                None => None,
            };
            let output_transport = match config
                .output_transport
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => match AudioTransport::parse(raw) {
                    Some(parsed) => Some(parsed),
                    None => {
                        return JsVoiceActionResult {
                            accepted: false,
                            reason: Some(format!("unknown_output_transport:{raw}")),
                        };
                    }
                },
                None => None,
            };
            let media_activity = match config
                .media_activity
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => match MediaActivity::parse(raw) {
                    Some(parsed) => Some(parsed),
                    None => {
                        return JsVoiceActionResult {
                            accepted: false,
                            reason: Some(format!("unknown_media_activity:{raw}")),
                        };
                    }
                },
                None => None,
            };

            let options = agent_host::TestVoiceRuntimeOptions {
                data_dir: config.data_dir,
                stt_partials: config.stt_partials.unwrap_or_default(),
                stt_final: config.stt_final,
                stt_finals: config.stt_finals.unwrap_or_default(),
                stt_language_code: config.stt_language_code,
                tts_chunk_duration_ms: config.tts_chunk_duration_ms,
                primary_tts_error: config.primary_tts_error,
                input_transport,
                output_transport,
                media_activity,
                auto_finish_playback: config.auto_finish_playback,
            };
            match agent_host::configure_test_voice_runtime(options) {
                Ok(res) => {
                    crate::bridge_ptt::sync_engine_listeners_with_current_runtime();
                    res.into()
                }
                Err(err) => JsVoiceActionResult {
                    accepted: false,
                    reason: Some(err),
                },
            }
        }
        #[cfg(not(debug_assertions))]
        {
            let _ = config;
            JsVoiceActionResult {
                accepted: false,
                reason: Some("test_hooks_disabled_in_release".to_owned()),
            }
        }
    }

    /// Debug-only hook injecting a deterministic 16kHz synthetic capture frame into
    /// `VoiceOrchestrator::push_capture_frame` for headless PTT & Follow-up E2E tests.
    ///
    /// Always rejected in release builds.
    pub(crate) fn simulate_voice_capture_frame(
        rms: f64,
        vad_active: bool,
        duration_ms: u32,
    ) -> JsVoiceActionResult {
        #[cfg(debug_assertions)]
        {
            match agent_host::simulate_voice_capture_frame(rms, vad_active, duration_ms) {
                Ok(res) => res.into(),
                Err(err) => JsVoiceActionResult {
                    accepted: false,
                    reason: Some(err),
                },
            }
        }
        #[cfg(not(debug_assertions))]
        {
            let _ = (rms, vad_active, duration_ms);
            JsVoiceActionResult {
                accepted: false,
                reason: Some("test_hooks_disabled_in_release".to_owned()),
            }
        }
    }

    /// Debug-only hook explicitly advancing the mock `PlaybackSink` to completion when
    /// `autoFinishPlayback` was set to `false`.
    ///
    /// Always rejected in release builds.
    pub(crate) fn finish_test_voice_playback() -> JsVoiceActionResult {
        #[cfg(debug_assertions)]
        {
            match agent_host::finish_test_voice_playback() {
                Ok(res) => res.into(),
                Err(err) => JsVoiceActionResult {
                    accepted: false,
                    reason: Some(err),
                },
            }
        }
        #[cfg(not(debug_assertions))]
        {
            JsVoiceActionResult {
                accepted: false,
                reason: Some("test_hooks_disabled_in_release".to_owned()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_dto_roundtrips_and_live_host_status_ready() {
        let _lock = agent_host::test_bridge_lock();
        let nonce = std::process::id();
        let dir = std::env::temp_dir().join(format!("furifuri-test-voice-dto-{nonce}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _host = agent_host::install_test_host(
            dir.clone(),
            std::sync::Arc::new(furifuri_storage::InMemorySecretStore::new()),
            std::sync::Arc::new(furifuri_agent::MockLlmProvider::new()),
            furifuri_agent::ToolRegistry::with_builtin_tools(),
            None,
            None,
            agent_host::BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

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
        assert!(status.ready);
        assert!(!status.stt_active);
        assert!(!status.tts_active);
        assert!(!status.follow_up_active);
        assert_eq!(status.speech_mode, "silent");
        assert_eq!(status.tts_backend, "gemini");

        let empty_speak = VoiceBridge::speak_block(String::new(), "hello".into());
        assert!(!empty_speak.accepted);
        assert_eq!(empty_speak.reason.as_deref(), Some("empty_block_or_text"));

        assert!(VoiceBridge::stop_speech().accepted);
        assert!(VoiceBridge::cancel_follow_up().accepted);
        assert!(VoiceBridge::list_audio_transports().is_empty());

        assert!(crate::bridge_agent::AgentBridge::reset_test_runtime());
        let _ = std::fs::remove_dir_all(&dir);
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

        let invalid_transport = JsVoiceSettingsView {
            voice_transport_mode: Some("websocket_magic".to_owned()),
            ..JsVoiceSettingsView::default()
        };
        assert!(matches!(
            VoiceSettings::try_from(invalid_transport),
            Err(JsError::Type(_))
        ));

        let bad_sleep = JsVoiceSettingsView {
            live_idle_sleep_secs: Some(3),
            ..JsVoiceSettingsView::default()
        };
        assert!(matches!(
            VoiceSettings::try_from(bad_sleep),
            Err(JsError::Type(_))
        ));

        let bad_silence = JsVoiceSettingsView {
            live_hands_free_silence_secs: Some(90),
            ..JsVoiceSettingsView::default()
        };
        assert!(matches!(
            VoiceSettings::try_from(bad_silence),
            Err(JsError::Type(_))
        ));

        let valid_live = JsVoiceSettingsView {
            voice_transport_mode: Some("live".to_owned()),
            live_model: Some("gemini-live-1".to_owned()),
            live_idle_sleep_secs: Some(60),
            live_hands_free_silence_secs: Some(20),
            ..JsVoiceSettingsView::default()
        };
        let parsed_live = VoiceSettings::try_from(valid_live).unwrap();
        assert_eq!(parsed_live.voice_transport_mode, VoiceTransportMode::Live);
        assert_eq!(parsed_live.live_model, "gemini-live-1");
        assert_eq!(parsed_live.live_idle_sleep_secs, 60);
        assert_eq!(parsed_live.live_hands_free_silence_secs, 20);
        let roundtrip_view = JsVoiceSettingsView::from(parsed_live);
        assert_eq!(roundtrip_view.voice_transport_mode.as_deref(), Some("live"));
        assert_eq!(roundtrip_view.live_idle_sleep_secs, Some(60));
        assert_eq!(roundtrip_view.live_hands_free_silence_secs, Some(20));

        let status_default = JsVoiceStatus::default();
        assert_eq!(
            status_default.live_session_state.as_deref(),
            Some("disconnected")
        );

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

    // -------------------------------------------------------------------------
    // M2-PR5b Headless End-to-End Voice Integration Tests (100% offline)
    // -------------------------------------------------------------------------

    #[cfg(debug_assertions)]
    mod e2e {
        use std::fs;
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{Duration, Instant};

        use furifuri_agent::{MockLlmProvider, MockStep, MockStreamChunk, ToolRegistry};
        use furifuri_core::{
            ConversationStore, InterruptReason, ItemContent, TurnStatus,
        };
        use furifuri_storage::InMemorySecretStore;
        use serde_json::json;

        use super::*;
        use crate::agent_host::{
            BLOB_GC_STAGING_GRACE, install_test_host, install_test_host_with_approval_timeouts,
            test_bridge_lock,
        };
        use crate::bridge_agent::{
            AgentBridge, JsApprovalDecisionInput, JsSendTurnInput,
        };
        use crate::bridge_ptt::Ptt;
        use crate::bridge_ui::UiBridge;

        static VOICE_E2E_NONCE: AtomicU64 = AtomicU64::new(1);

        struct TempVoiceDir {
            path: PathBuf,
        }

        impl TempVoiceDir {
            fn new(label: &str) -> Self {
                let nonce = VOICE_E2E_NONCE.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "furifuri-test-voice-{label}-{}-{nonce}",
                    std::process::id()
                ));
                let _ = fs::remove_dir_all(&path);
                fs::create_dir_all(&path).expect("create voice test data dir");
                Self { path }
            }
        }

        impl Drop for TempVoiceDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.path);
            }
        }

        fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
            let start = Instant::now();
            while start.elapsed() < timeout {
                if pred() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            pred()
        }

        /// Helper: press PTT -> hold >= 260ms so release ends Hold session cleanly instead of
        /// tapping into Tap-to-Latch -> inject capture speech -> release PTT.
        fn ptt_hold_and_release(
            rms: f64,
            duration_ms: u32,
            on_listening: impl FnOnce(),
        ) {
            let down = Ptt::simulate_key_down();
            assert_eq!(down.state, "pressing");
            assert!(
                VoiceBridge::simulate_voice_capture_frame(rms, true, duration_ms).accepted
            );
            on_listening();
            // Sleep past the 250ms Tap-to-Latch threshold so `simulate_key_up` emits `PttEvent::Ended`.
            std::thread::sleep(Duration::from_millis(265));
            let up = Ptt::simulate_key_up();
            assert_eq!(up.state, "idle");
        }

        /// 1. Full end-to-end voice loop:
        ///    PTT -> Mock STT (draft projection) -> AgentRuntime -> Progressive TTS ->
        ///    L1 caption projection -> Follow-up auto-entry -> 300ms onset + 700ms hangover ->
        ///    Second voice turn & SQLite persistence.
        #[test]
        fn voice_e2e_1_ptt_to_stt_agent_tts_caption_followup_second_turn() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("full-loop");
            let mock_llm = Arc::new(MockLlmProvider::new());
            mock_llm.push_text_reply("今天天气晴朗，微风二十四度。");
            mock_llm.push_text_reply("晚上会降到十八度，记得带件薄外套。");

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            // Configure scripted offline voice runtime with 2 FIFO finals & manual playback control
            // so we deterministically observe L1 caption before advancing into Follow-up.
            let cfg_res = VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                stt_partials: Some(vec!["今天".to_owned(), "今天天气".to_owned()]),
                stt_finals: Some(vec![
                    "今天天气怎么样？".to_owned(),
                    "那晚上会降温吗？".to_owned(),
                ]),
                stt_language_code: Some("zh-CN".to_owned()),
                tts_chunk_duration_ms: Some(240),
                input_transport: Some("built_in".to_owned()),
                output_transport: Some("built_in".to_owned()),
                media_activity: Some("inactive".to_owned()),
                auto_finish_playback: Some(false),
                ..JsTestVoiceRuntimeConfig::default()
            });
            assert!(cfg_res.accepted);

            let transports = VoiceBridge::list_audio_transports();
            assert_eq!(transports.len(), 2);
            assert!(transports.iter().any(|t| t.kind == "input" && t.transport == "built_in"));

            // Step 1: PTT hold -> observe draft projection & input_state == "ptt_listening".
            ptt_hold_and_release(0.35, 160, || {
                assert!(
                    wait_until(Duration::from_secs(2), || {
                        let snap = UiBridge::get_snapshot();
                        let has_draft = snap
                            .draft
                            .as_ref()
                            .is_some_and(|d| d.provisional_text.contains("今天"));
                        let listening = snap
                            .axes
                            .as_ref()
                            .is_some_and(|a| a.input_state == "ptt_listening");
                        has_draft && listening
                    }),
                    "expected live voice draft and ptt_listening axis during PTT hold"
                );
            });

            // Step 2: Turn 1 runs, Progressive TTS projects L1 caption & Speaking axis.
            assert!(
                wait_until(Duration::from_secs(3), || {
                    let snap = UiBridge::get_snapshot();
                    let status = VoiceBridge::get_voice_status();
                    let caption_ok = snap
                        .speech_caption
                        .as_ref()
                        .is_some_and(|c| c.text.contains("今天天气晴朗"));
                    let speaking_axis = snap
                        .axes
                        .as_ref()
                        .is_some_and(|a| a.speech_state == "speaking" && a.speaking_segment_id.is_some());
                    caption_ok && speaking_axis && status.tts_active
                }),
                "expected L1 caption and speaking state axis for Turn 1"
            );

            // Step 3: Explicitly finish Turn 1 playback -> caption clears & Follow-up opens!
            assert!(VoiceBridge::finish_test_voice_playback().accepted);

            assert!(
                wait_until(Duration::from_secs(3), || {
                    let status = VoiceBridge::get_voice_status();
                    let snap = UiBridge::get_snapshot();
                    let fu_axis = snap.axes.as_ref().is_some_and(|a| {
                        a.input_state == "follow_up" && a.follow_up_expires_at_ms.is_some()
                    });
                    status.follow_up_active
                        && !status.tts_active
                        && snap.speech_caption.is_none()
                        && fu_axis
                }),
                "expected Follow-up window to open automatically after Turn 1 speech finished"
            );

            // Step 4: Inject 300ms near-field speech onset + 700ms silence hangover (100% synthetic).
            assert!(VoiceBridge::simulate_voice_capture_frame(0.30, true, 320).accepted);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    VoiceBridge::get_voice_status().stt_active
                }),
                "expected Follow-up onset >= 300ms to open Follow-up STT"
            );
            assert!(VoiceBridge::simulate_voice_capture_frame(0.0, false, 720).accepted);

            // Step 5: Second turn commits from Follow-up, persists to SQLite, and plays caption!
            assert!(
                wait_until(Duration::from_secs(3), || {
                    let snap = UiBridge::get_snapshot();
                    snap.blocks
                        .iter()
                        .any(|b| b.content.contains("晚上会降到十八度") && b.completed)
                        && snap
                            .speech_caption
                            .as_ref()
                            .is_some_and(|c| c.text.contains("晚上会降到十八度"))
                }),
                "expected Follow-up second turn reply and caption projection"
            );

            // Verify both voice turns persisted cleanly in SQLite.
            let conv_id = UiBridge::get_snapshot().conversation_id.unwrap();
            let turns = host.store().list_turns(&conv_id).unwrap();
            assert_eq!(turns.len(), 2);
            assert!(turns.iter().all(|t| t.status == TurnStatus::Completed));

            assert!(VoiceBridge::finish_test_voice_playback().accepted);
            assert!(AgentBridge::reset_test_runtime());
        }

        /// 2. Mid-speech barge-in via BOTH `Ptt.simulateKeyDown()` and `VoiceBridge.stopSpeech()`:
        ///    - Verifies `AgentRuntime::record_speech_interruption` executes BEFORE `interrupt_turn`
        ///      and persists conservative `spoken_until` / `spoken_text`;
        ///    - Verifies the next LLM turn receives `[语音播报听觉截断说明]` in its reconstructed
        ///      conversation history!
        #[test]
        fn voice_e2e_2_mid_speech_barge_in_records_spoken_until_and_injects_history_note() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("barge-in");
            let mock_llm = Arc::new(MockLlmProvider::new());

            // Turn 1: streams a first sentence with a clause boundary + second longer sentence,
            // then pauses so the LLM turn stays active during mid-speech PTT barge-in.
            mock_llm.push_step(MockStep::new(vec![
                MockStreamChunk::Text("第一段已经完整播报出来的内容，请听清楚前半句。".to_owned()),
                MockStreamChunk::Text(
                    "第二段是尚未播完就被用户打断的剩余细节，这里包含更多补充说明和展开分析，用来确保分段路由触发第二段。"
                        .to_owned(),
                ),
                MockStreamChunk::Delay(Duration::from_secs(5)),
            ]));
            // Turn 2 (after PTT barge-in): completes normally so we inspect its recorded history.
            mock_llm.push_text_reply("好的，我直接跳到你要的重点。");
            // Turn 3 (for stop_speech() barge-in after LLM completion): completes quickly while TTS holds.
            mock_llm.push_text_reply(
                "第三轮第一句已经播完，这部分用户听到了。第三轮第二句还没播完就被静音打断，后面还有很多未读细节。",
            );
            // Turn 4 (after stop_speech()): inspect history carries Turn 3's truncation note too.
            mock_llm.push_text_reply("收到，继续下一项。");

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            // Enable VoiceFirst or submit Turn 1 as user_voice with auto_finish_playback = false.
            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_final: Some("停一下，直接说重点".to_owned()),
                    tts_chunk_duration_ms: Some(300),
                    auto_finish_playback: Some(false),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            let ack1 = AgentBridge::send_turn(JsSendTurnInput {
                text: "请详细介绍两个阶段".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();

            // Wait until TTS has pushed segments and caption is actively playing while Turn 1 is still Running.
            assert!(
                wait_until(Duration::from_secs(3), || {
                    let status = VoiceBridge::get_voice_status();
                    status.tts_active && status.caption.is_some()
                }),
                "expected Turn 1 TTS playback to become active before PTT barge-in"
            );
            // Allow 2nd segment to enqueue as well so segment 0 is completed in ControllablePlaybackSink.
            std::thread::sleep(Duration::from_millis(60));

            // Barge-in #1: PTT keyDown interrupts active TTS + active LLM turn in strict F1 order!
            ptt_hold_and_release(0.32, 120, || {
                assert!(
                    wait_until(Duration::from_secs(2), || {
                        let status = VoiceBridge::get_voice_status();
                        let turn1 = host.store().get_turn(&ack1.turn_id).ok().flatten();
                        !status.tts_active
                            && turn1
                                .as_ref()
                                .is_some_and(|t| t.status == TurnStatus::Interrupted)
                    }),
                    "expected PTT keyDown to stop TTS and persist Turn 1 as Interrupted"
                );
            });

            // Verify Turn 1 persisted non-empty conservative `spoken_until` / `spoken_text`.
            let turn1 = host.store().get_turn(&ack1.turn_id).unwrap().unwrap();
            assert_eq!(turn1.status, TurnStatus::Interrupted);
            let info1 = turn1
                .interrupted
                .expect("Turn 1 must persist InterruptedTurnInfo");
            assert_eq!(info1.reason, InterruptReason::UserBargeIn);
            assert!(
                info1.spoken_until.is_some() && info1.spoken_until.unwrap() > 0,
                "expected conservative spoken_until > 0, got {:?}",
                info1
            );
            assert!(
                info1
                    .spoken_text
                    .as_deref()
                    .is_some_and(|s| s.contains("第一段已经完整播报出来的内容")),
                "expected spoken_text to record audible first segment, got {:?}",
                info1.spoken_text
            );

            // Wait for Turn 2 (triggered by PTT release) to complete and inspect its LLM request history.
            assert!(
                wait_until(Duration::from_secs(3), || {
                    UiBridge::get_snapshot()
                        .blocks
                        .iter()
                        .any(|b| b.content.contains("直接跳到你要的重点") && b.completed)
                }),
                "expected Turn 2 to complete after PTT barge-in"
            );
            let reqs_after_t2 = mock_llm.recorded_requests();
            assert!(reqs_after_t2.len() >= 2);
            let t2_has_truncation_note = reqs_after_t2[1].items.iter().any(|item| {
                matches!(
                    item.decode_content(),
                    Ok(ItemContent::Text { ref markdown, .. })
                    if markdown.contains("[语音播报听觉截断说明]")
                        && markdown.contains("第一段已经完整播报出来的内容")
                )
            });
            assert!(
                t2_has_truncation_note,
                "Turn 2 LLM request history must contain audible truncation annotation from Turn 1"
            );

            // Finish Turn 2 playback and cancel Follow-up before testing Barge-in #2 via stop_speech().
            assert!(VoiceBridge::finish_test_voice_playback().accepted);
            assert!(wait_until(Duration::from_secs(2), || {
                !VoiceBridge::get_voice_status().tts_active
            }));
            assert!(VoiceBridge::cancel_follow_up().accepted);

            // Barge-in #2: Turn 3 completes LLM generation while TTS playback is still held,
            // then `VoiceBridge::stop_speech()` transitions Completed -> Interrupted with spoken_until!
            let ack3 = AgentBridge::send_turn(JsSendTurnInput {
                text: "再讲两句".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();
            assert!(
                wait_until(Duration::from_secs(3), || {
                    let t3_done = host
                        .store()
                        .get_turn(&ack3.turn_id)
                        .ok()
                        .flatten()
                        .is_some_and(|t| t.status == TurnStatus::Completed);
                    let status = VoiceBridge::get_voice_status();
                    t3_done && status.tts_active && status.caption.is_some()
                }),
                "expected Turn 3 LLM completed while TTS playback still active"
            );
            std::thread::sleep(Duration::from_millis(50));

            assert!(VoiceBridge::stop_speech().accepted);

            let turn3 = host.store().get_turn(&ack3.turn_id).unwrap().unwrap();
            assert_eq!(
                turn3.status,
                TurnStatus::Interrupted,
                "stop_speech() must transition post-completion speaking turn to Interrupted"
            );
            let info3 = turn3.interrupted.expect("Turn 3 InterruptedTurnInfo");
            assert!(
                info3.spoken_until.is_some()
                    && info3
                        .spoken_text
                        .as_deref()
                        .is_some_and(|s| s.contains("第三轮第一句已经播完")),
                "expected Turn 3 spoken truncation recorded by stop_speech(), got {:?}",
                info3
            );

            // Submit Turn 4 and verify its LLM request history includes Turn 3's truncation note.
            let ack4 = AgentBridge::send_turn(JsSendTurnInput {
                text: "继续".to_owned(),
                provenance: Some("user_typed".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();
            assert!(wait_until(Duration::from_secs(3), || {
                host.store()
                    .get_turn(&ack4.turn_id)
                    .ok()
                    .flatten()
                    .is_some_and(|t| t.status == TurnStatus::Completed)
            }));
            let all_reqs = mock_llm.recorded_requests();
            let last_req = all_reqs.last().unwrap();
            let t4_has_t3_note = last_req.items.iter().any(|item| {
                matches!(
                    item.decode_content(),
                    Ok(ItemContent::Text { ref markdown, .. })
                    if markdown.contains("[语音播报听觉截断说明]")
                        && markdown.contains("第三轮第一句已经播完")
                )
            });
            assert!(
                t4_has_t3_note,
                "Turn 4 LLM request history must include Turn 3's stop_speech() truncation note"
            );

            assert!(AgentBridge::reset_test_runtime());
        }

        /// 3. Primary TTS failure automatically degrades to fallback TTS (`os_native`), AND
        ///    Bluetooth mic / active external media suppress Follow-up auto-entry.
        #[test]
        fn voice_e2e_3_primary_tts_fallback_and_bluetooth_or_media_suppress_followup() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("fallback-and-gates");
            let mock_llm = Arc::new(MockLlmProvider::new());
            mock_llm.push_text_reply("主语音失败后已自动降级到备用引擎播报。");
            mock_llm.push_text_reply("外部音乐正在播放，因此不会开启追问窗口。");

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            // Case A: Primary TTS fails with retryable 429 + Bluetooth input mic ->
            // fallback TTS speaks cleanly (`tts_backend == "os_native"`), and Follow-up is suppressed!
            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    primary_tts_error: Some("retryable".to_owned()),
                    tts_chunk_duration_ms: Some(150),
                    input_transport: Some("bluetooth".to_owned()),
                    output_transport: Some("bluetooth".to_owned()),
                    media_activity: Some("inactive".to_owned()),
                    auto_finish_playback: Some(false),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            let _ack_bt = AgentBridge::send_turn(JsSendTurnInput {
                text: "测试降级与蓝牙抑制".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();

            // Observe fallback activation (`tts_backend == "os_native"` & caption active).
            assert!(
                wait_until(Duration::from_secs(3), || {
                    let status = VoiceBridge::get_voice_status();
                    status.tts_active
                        && status.tts_backend == "os_native"
                        && status.caption.is_some()
                }),
                "expected primary TTS error to auto-fallback to os_native and show caption"
            );

            // Verify a structured redacted fallback notice was recorded.
            assert!(
                host.recent_voice_notices()
                    .iter()
                    .any(|n| n.code == "tts_fallback_activated"),
                "expected tts_fallback_activated runtime notice"
            );

            // Finish playback -> Bluetooth input MUST suppress Follow-up.
            assert!(VoiceBridge::finish_test_voice_playback().accepted);
            assert!(wait_until(Duration::from_secs(2), || {
                !VoiceBridge::get_voice_status().tts_active
            }));
            std::thread::sleep(Duration::from_millis(60));
            let after_bt = VoiceBridge::get_voice_status();
            assert!(!after_bt.follow_up_active, "Bluetooth mic must suppress Follow-up");
            assert_eq!(after_bt.input_transport, "bluetooth");

            // Case B: Built-in mic + active external media -> Follow-up MUST also be suppressed!
            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    tts_chunk_duration_ms: Some(100),
                    input_transport: Some("built_in".to_owned()),
                    output_transport: Some("built_in".to_owned()),
                    media_activity: Some("active".to_owned()),
                    auto_finish_playback: Some(true),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            let ack_media = AgentBridge::send_turn(JsSendTurnInput {
                text: "测试外部媒体抑制".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();

            assert!(wait_until(Duration::from_secs(3), || {
                host.store()
                    .get_turn(&ack_media.turn_id)
                    .ok()
                    .flatten()
                    .is_some_and(|t| t.status == TurnStatus::Completed)
            }));
            std::thread::sleep(Duration::from_millis(80));
            let after_media = VoiceBridge::get_voice_status();
            assert!(!after_media.tts_active);
            assert!(
                !after_media.follow_up_active,
                "active external media must suppress Follow-up"
            );
            assert_eq!(after_media.media_activity, "active");

            assert!(AgentBridge::reset_test_runtime());
        }

        /// 4. Manual card read-aloud (`VoiceBridge::speak_block`) + mid-speech `stop_speech()`:
        ///    - Verifies L1 caption displays normally;
        ///    - Verifies interrupting `speak_block` NEVER pollutes any turn's `InterruptedTurnInfo`;
        ///    - Verifies completing `speak_block` NEVER opens a Follow-up window.
        #[test]
        fn voice_e2e_4_manual_speak_block_isolated_from_interrupted_info_and_followup() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("manual-block");
            let mock_llm = Arc::new(MockLlmProvider::new());
            mock_llm.push_text_reply("这是一条已完成的历史卡片回答，保持干净状态。");

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    tts_chunk_duration_ms: Some(200),
                    input_transport: Some("built_in".to_owned()),
                    output_transport: Some("built_in".to_owned()),
                    media_activity: Some("inactive".to_owned()),
                    auto_finish_playback: Some(false),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            // Create a normal completed text turn first so we can prove its TurnRecord stays untouched.
            let ack = AgentBridge::send_turn(JsSendTurnInput {
                text: "生成卡片".to_owned(),
                provenance: Some("user_typed".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();
            assert!(wait_until(Duration::from_secs(2), || {
                host.store()
                    .get_turn(&ack.turn_id)
                    .ok()
                    .flatten()
                    .is_some_and(|t| t.status == TurnStatus::Completed)
            }));

            // Part A: Start manual `speak_block`, verify L1 caption, then interrupt with `stop_speech()`.
            let speak_res = VoiceBridge::speak_block(
                "card-manual-1".to_owned(),
                "这是手动朗读的卡片正文，用来测试隔离打断。".to_owned(),
            );
            assert!(speak_res.accepted);

            assert!(
                wait_until(Duration::from_secs(2), || {
                    let snap = UiBridge::get_snapshot();
                    let status = VoiceBridge::get_voice_status();
                    status.tts_active
                        && snap.speech_caption.as_ref().is_some_and(|c| {
                            c.turn_id == "card-manual-1"
                                && (c.text.contains("手动朗读的卡片正文")
                                    || c.text.contains("用来测试隔离打断"))
                        })
                }),
                "expected ManualBlock caption to appear in SessionProjection; status={:?}, snap_caption={:?}",
                VoiceBridge::get_voice_status(),
                UiBridge::get_snapshot().speech_caption
            );

            assert!(VoiceBridge::stop_speech().accepted);
            assert!(wait_until(Duration::from_secs(2), || {
                let snap = UiBridge::get_snapshot();
                !VoiceBridge::get_voice_status().tts_active && snap.speech_caption.is_none()
            }));

            // Prior completed turn MUST NOT be touched or polluted with InterruptedTurnInfo!
            let turn_after_manual_stop = host.store().get_turn(&ack.turn_id).unwrap().unwrap();
            assert_eq!(turn_after_manual_stop.status, TurnStatus::Completed);
            assert!(turn_after_manual_stop.interrupted.is_none());

            // Part B: Let a manual `speak_block` finish cleanly -> MUST NOT open Follow-up!
            let speak_res2 = VoiceBridge::speak_block(
                "card-manual-2".to_owned(),
                "手动朗读完成后绝不应该开启追问窗口。".to_owned(),
            );
            assert!(speak_res2.accepted);
            assert!(wait_until(Duration::from_secs(2), || {
                let s = VoiceBridge::get_voice_status();
                s.tts_active && s.caption.is_some()
            }));
            assert!(VoiceBridge::finish_test_voice_playback().accepted);
            assert!(wait_until(Duration::from_secs(2), || {
                !VoiceBridge::get_voice_status().tts_active
            }));
            std::thread::sleep(Duration::from_millis(60));
            assert!(
                !VoiceBridge::get_voice_status().follow_up_active,
                "completing ManualBlock speak_block must NEVER open Follow-up"
            );

            assert!(AgentBridge::reset_test_runtime());
        }

        /// 5. Calling `shutdown()` while BOTH an LLM turn and VoiceOrchestrator (STT/TTS) are
        ///    actively running finishes strictly `< 150ms` with zero leaked tasks.
        #[test]
        fn voice_e2e_5_active_voice_session_shutdown_within_150ms_budget() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("shutdown-budget");
            let mock_llm = Arc::new(MockLlmProvider::new());
            mock_llm.push_step(MockStep::new(vec![
                MockStreamChunk::Text("正在播报一段很长的语音内容。".to_owned()),
                MockStreamChunk::Delay(Duration::from_secs(5)),
                MockStreamChunk::Text("关闭后不应再输出。".to_owned()),
            ]));

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_partials: Some(vec!["活跃语音".to_owned()]),
                    tts_chunk_duration_ms: Some(400),
                    auto_finish_playback: Some(false),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            let ack = AgentBridge::send_turn(JsSendTurnInput {
                text: "开始活跃语音播报".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();

            assert!(
                wait_until(Duration::from_secs(3), || {
                    let status = VoiceBridge::get_voice_status();
                    status.tts_active && status.caption.is_some()
                }),
                "expected active TTS playback before shutdown"
            );

            let voice_ref = host.voice();
            assert!(voice_ref.active_task_count() > 0);

            let start = Instant::now();
            assert!(AgentBridge::shutdown());
            let elapsed = start.elapsed();
            let timings = agent_host::last_shutdown_timings().unwrap_or_default();
            assert!(
                elapsed < Duration::from_millis(150),
                "active voice shutdown() exceeded 150ms budget: elapsed={:?} (turn_ms={:.2}, pump_ms={:.2}, store_ms={:.2}, tokio_ms={:.2}, total_ms={:.2})",
                elapsed,
                timings.turn_ms,
                timings.pump_ms,
                timings.store_ms,
                timings.tokio_ms,
                timings.total_ms
            );

            // Verify zero leaked VoiceOrchestrator background tasks after shutdown.
            assert_eq!(
                voice_ref.active_task_count(),
                0,
                "VoiceOrchestrator must have 0 live tasks after shutdown()"
            );
            assert!(!voice_ref.status().ready);

            // Verify second shutdown is idempotent & near-instant.
            let second_start = Instant::now();
            assert!(AgentBridge::shutdown());
            assert!(second_start.elapsed() < Duration::from_millis(10));

            // Suppress unused warning on ack in release-test builds.
            let _ = ack;
            assert!(AgentBridge::reset_test_runtime());
        }

        /// Smoke test verifying `configure_test_mock_runtime` + `configure_test_voice_runtime`
        /// compose cleanly on the exact same `AgentHost` (as used by `M2-PR5c` TSX E2E tests).
        #[test]
        fn voice_e2e_6_composes_with_agent_configure_test_mock_runtime() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("compose-json");
            let agent_cfg = json!({
                "data_dir": dir.path.to_string_lossy(),
                "steps": [
                    { "chunks": [{ "type": "text", "text": "联调链路完全正常。" }] }
                ]
            });
            assert!(AgentBridge::configure_test_mock_runtime(agent_cfg.to_string()).unwrap());

            // Calling configure_test_voice_runtime without data_dir preserves MockLlmProvider!
            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_final: Some("测试联调".to_owned()),
                    auto_finish_playback: Some(true),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            ptt_hold_and_release(0.3, 120, || {});

            assert!(wait_until(Duration::from_secs(3), || {
                UiBridge::get_snapshot()
                    .blocks
                    .iter()
                    .any(|b| b.content.contains("联调链路完全正常") && b.completed)
            }));

            assert!(AgentBridge::reset_test_runtime());
        }

        /// [R1] Regression: Hotword cache stays synchronized in memory across conversation
        /// CRUD, settings updates, and secret changes so `PttEvent::Started` performs zero
        /// disk/SQLite/Keychain I/O.
        #[test]
        fn r1_hotword_cache_updates_on_mutations_and_ptt_press_is_in_memory() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("r1-hotword-cache");
            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::new(MockLlmProvider::new()),
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_final: Some("测试热词缓存".to_owned()),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            let c1 = AgentBridge::create_conversation(Some("Rust Audio Engine".to_owned()));
            let hw1 = host.cached_hotwords_snapshot();
            assert!(hw1.terms().iter().any(|t| t == "Rust"));
            assert!(hw1.terms().iter().any(|t| t == "Audio"));
            assert!(hw1.terms().iter().any(|t| t == "Engine"));

            AgentBridge::rename_conversation(c1.id.clone(), "CoreAudio DSP".to_owned()).unwrap();
            let hw2 = host.cached_hotwords_snapshot();
            assert!(hw2.terms().iter().any(|t| t == "CoreAudio"));
            assert!(hw2.terms().iter().any(|t| t == "DSP"));
            assert!(!hw2.terms().iter().any(|t| t == "Rust"));

            // Disabling hotwords clears the cached set immediately.
            let mut settings = AgentBridge::get_settings();
            if let Some(ref mut v) = settings.voice {
                v.hotwords_enabled = false;
            }
            AgentBridge::save_settings(settings.clone()).unwrap();
            assert!(host.cached_hotwords_snapshot().is_empty());

            // Re-enabling hotwords + setting API key updates cache without leaking secrets.
            if let Some(ref mut v) = settings.voice {
                v.hotwords_enabled = true;
            }
            AgentBridge::save_settings(settings).unwrap();
            AgentBridge::set_api_key("AIzaSyD-CachedSecret8888".to_owned()).unwrap();
            let hw3 = host.cached_hotwords_snapshot();
            assert!(hw3.terms().iter().any(|t| t == "CoreAudio"));
            assert!(!hw3.terms().iter().any(|t| t.contains("AIza")));

            // PTT press uses the in-memory hotword snapshot with O(1) latency.
            let t0 = Instant::now();
            let down = Ptt::simulate_key_down();
            let press_elapsed = t0.elapsed();
            assert_eq!(down.state, "pressing");
            assert!(
                press_elapsed < Duration::from_millis(20),
                "PTT keyDown callback should be fast O(1) in-memory, took {:?}",
                press_elapsed
            );
            let _ = Ptt::cancel();

            assert!(AgentBridge::reset_test_runtime());
        }

        /// [R2] Regression:
        /// (a) `interrupt_turn(Some(turn_id), UserCancel)` returns `interrupted: true` and
        ///     persists `InterruptReason::UserCancel` without async `SpeechInterrupted` race;
        /// (b) `interrupt_turn(Some(turn_id))` on a completed turn with lingering tail TTS
        ///     stops speech and records `spoken_until`, while mismatched IDs are untouched;
        /// (c) `create_conversation` stops old conversation speech cleanly before hydrating.
        #[test]
        fn r2_interrupt_turn_dedup_tail_tts_and_create_conversation_stop_speech() {
            use crate::bridge_agent::JsInterruptTurnInput;

            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("r2-interrupt-dedup");
            let mock_llm = Arc::new(MockLlmProvider::new());

            // Turn 1: active streaming + speaking when `interrupt_turn(UserCancel)` arrives.
            mock_llm.push_step(MockStep::new(vec![
                MockStreamChunk::Text("第一轮前半句已经播报完成，这是可见可听内容。".to_owned()),
                MockStreamChunk::Text(
                    "第一轮第二段补充分析足够长，用于触发分段播报并在中途等待打断验证。"
                        .to_owned(),
                ),
                MockStreamChunk::Delay(Duration::from_secs(5)),
            ]));
            // Turn 2: completes LLM quickly while tail TTS holds (`auto_finish_playback: false`).
            mock_llm.push_text_reply(
                "第二轮前半句已经播完，用户听到了这里。第二轮后半句还在排队等待播报。",
            );
            // Turn 3: speaks while `create_conversation` is invoked.
            mock_llm.push_text_reply(
                "第三轮前半句正在播报，准备测试新建会话时自动停播并隔离字幕。",
            );

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    tts_chunk_duration_ms: Some(300),
                    auto_finish_playback: Some(false),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            // (a) Active turn + speaking interrupted with explicit `UserCancel`.
            let ack1 = AgentBridge::send_turn(JsSendTurnInput {
                text: "开始第一轮".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();
            assert!(wait_until(Duration::from_secs(3), || {
                let s = VoiceBridge::get_voice_status();
                s.tts_active && s.caption.is_some()
            }));
            std::thread::sleep(Duration::from_millis(50));

            let res1 = AgentBridge::interrupt_turn(Some(JsInterruptTurnInput {
                conversation_id: Some(ack1.conversation_id.clone()),
                turn_id: Some(ack1.turn_id.clone()),
                reason: Some("user_cancel".to_owned()),
            }));
            assert!(
                res1.interrupted,
                "interrupt_turn(UserCancel) must return interrupted=true without voice actor race"
            );
            assert_eq!(res1.turn_id.as_deref(), Some(ack1.turn_id.as_str()));

            // Let async voice actor drain any buffered events and confirm `UserCancel` was preserved.
            std::thread::sleep(Duration::from_millis(60));
            let t1 = host.store().get_turn(&ack1.turn_id).unwrap().unwrap();
            assert_eq!(t1.status, TurnStatus::Interrupted);
            let info1 = t1.interrupted.expect("Turn 1 InterruptedTurnInfo");
            assert_eq!(
                info1.reason,
                InterruptReason::UserCancel,
                "sync interrupt reason must not be overwritten to UserBargeIn"
            );
            assert!(info1.spoken_until.is_some());

            // (b) Completed turn with lingering tail TTS interrupted by explicit `Some(turn_id)`.
            let ack2 = AgentBridge::send_turn(JsSendTurnInput {
                text: "开始第二轮".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();
            assert!(wait_until(Duration::from_secs(3), || {
                let done = host
                    .store()
                    .get_turn(&ack2.turn_id)
                    .ok()
                    .flatten()
                    .is_some_and(|t| t.status == TurnStatus::Completed);
                let s = VoiceBridge::get_voice_status();
                done && s.tts_active && s.caption.is_some()
            }));
            std::thread::sleep(Duration::from_millis(50));

            // Mismatched turn_id must be a strict no-op.
            let wrong = AgentBridge::interrupt_turn(Some(JsInterruptTurnInput {
                conversation_id: Some(ack2.conversation_id.clone()),
                turn_id: Some("unrelated-turn-id".to_owned()),
                reason: Some("user_cancel".to_owned()),
            }));
            assert!(!wrong.interrupted);
            assert!(VoiceBridge::get_voice_status().tts_active);

            // Matching turn_id stops tail TTS and persists Interrupted with spoken_until.
            let res2 = AgentBridge::interrupt_turn(Some(JsInterruptTurnInput {
                conversation_id: Some(ack2.conversation_id.clone()),
                turn_id: Some(ack2.turn_id.clone()),
                reason: Some("user_cancel".to_owned()),
            }));
            assert!(res2.interrupted);
            assert_eq!(res2.turn_id.as_deref(), Some(ack2.turn_id.as_str()));
            assert!(!VoiceBridge::get_voice_status().tts_active);

            let t2 = host.store().get_turn(&ack2.turn_id).unwrap().unwrap();
            assert_eq!(t2.status, TurnStatus::Interrupted);
            let info2 = t2.interrupted.expect("Turn 2 tail TTS InterruptedTurnInfo");
            assert_eq!(info2.reason, InterruptReason::UserCancel);
            assert!(info2.spoken_until.is_some());

            // (c) `create_conversation` stops old conversation speech cleanly.
            let ack3 = AgentBridge::send_turn(JsSendTurnInput {
                text: "开始第三轮".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();
            assert!(wait_until(Duration::from_secs(3), || {
                let s = VoiceBridge::get_voice_status();
                s.tts_active && s.caption.is_some()
            }));

            let new_conv = AgentBridge::create_conversation(Some("Fresh Blank Thread".to_owned()));
            assert!(!VoiceBridge::get_voice_status().tts_active);
            let snap_new = UiBridge::get_snapshot();
            assert_eq!(snap_new.conversation_id.as_deref(), Some(new_conv.id.as_str()));
            assert!(snap_new.speech_caption.is_none());

            let t3 = host.store().get_turn(&ack3.turn_id).unwrap().unwrap();
            assert_eq!(t3.status, TurnStatus::Interrupted);
            assert_eq!(
                t3.interrupted.as_ref().map(|i| i.reason),
                Some(InterruptReason::UserCancel)
            );

            assert!(AgentBridge::reset_test_runtime());
        }

        /// [R3] Regression: connectivity errors and voice RuntimeNotices redact proxy URL
        /// credentials (including percent-decoded variants) alongside the API key.
        #[test]
        fn r3_connectivity_and_voice_notice_redact_proxy_credentials() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("r3-proxy-redact");
            let mock_llm = Arc::new(MockLlmProvider::new());
            mock_llm.push_text_reply("测试代理脱敏降级播报。");
            mock_llm.set_connectivity_report(furifuri_agent::ConnectivityReport {
                ok: true,
                provider_id: "mock".to_owned(),
                model: "gemini-2.5-flash".to_owned(),
                latency_ms: 1,
                endpoint: "https://mock.local".to_owned(),
                used_proxy: true,
                error_kind: None,
                message: "ok".to_owned(),
            });

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            AgentBridge::set_api_key("AIzaSyD-ConnSecret7777".to_owned()).unwrap();
            let mut settings = AgentBridge::get_settings();
            settings.provider.proxy_url = Some("http://bob:p%40ss99@127.0.0.1:7897".to_owned());
            AgentBridge::save_settings(settings).unwrap();

            // Inject a primary TTS failure string containing the proxy password & API key.
            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    primary_tts_error: Some(
                        "proxy http://bob:p%40ss99@127.0.0.1:7897 rejected p@ss99 AIzaSyD-ConnSecret7777"
                            .to_owned(),
                    ),
                    auto_finish_playback: Some(true),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            let _ack = AgentBridge::send_turn(JsSendTurnInput {
                text: "触发降级日志".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();

            assert!(wait_until(Duration::from_secs(3), || {
                host.recent_voice_notices()
                    .iter()
                    .any(|n| n.code == "tts_fallback_activated")
            }));

            for notice in host.recent_voice_notices() {
                for secret in ["bob", "p%40ss99", "p@ss99", "AIzaSyD-ConnSecret7777"] {
                    assert!(
                        !notice.message.contains(secret),
                        "RuntimeNotice leaked secret `{secret}`: {}",
                        notice.message
                    );
                }
            }

            assert!(AgentBridge::reset_test_runtime());
        }

        /// [F2/F3] Regression: silent text turn (`Auto` + `user_typed`) does not disturb active
        /// manual `speak_block`, and `TranscriptCommitted` auto-creates + hydrates a fresh
        /// conversation when none is active.
        #[test]
        fn f3_silent_text_turn_preserves_speak_block_and_voice_auto_creates_conversation() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("f3-hydration");
            let mock_llm = Arc::new(MockLlmProvider::new());
            mock_llm.push_text_reply("静默文字轮次完成，不应打断手动朗读。");
            mock_llm.push_text_reply("自动新建会话后的语音回答。");

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_final: Some("帮我建个新对话".to_owned()),
                    tts_chunk_duration_ms: Some(200),
                    auto_finish_playback: Some(false),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            // Start manual `speak_block`, then send a silent text turn in `Auto` mode ->
            // `speak_block` must remain active and undisturbed!
            assert!(
                VoiceBridge::speak_block(
                    "card-keep-alive".to_owned(),
                    "这是正在进行的手动卡片朗读，不应被静默文字轮次打断。".to_owned(),
                )
                .accepted
            );
            assert!(wait_until(Duration::from_secs(2), || {
                let s = VoiceBridge::get_voice_status();
                s.tts_active && s.caption.is_some()
            }));

            let text_ack = AgentBridge::send_turn(JsSendTurnInput {
                text: "后台查一下文字".to_owned(),
                provenance: Some("user_typed".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();
            assert!(wait_until(Duration::from_secs(2), || {
                host.store()
                    .get_turn(&text_ack.turn_id)
                    .ok()
                    .flatten()
                    .is_some_and(|t| t.status == TurnStatus::Completed)
            }));
            assert!(
                VoiceBridge::get_voice_status().tts_active,
                "silent text turn must not stop active ManualBlock speak_block"
            );
            assert!(VoiceBridge::stop_speech().accepted);

            // Delete all conversations so `active_conversation_id` becomes empty, then speak via PTT ->
            // `TranscriptCommitted` must auto-create, hydrate coalescer, persist active_conversation_id,
            // and deliver the reply cleanly into UiBridge!
            for conv in AgentBridge::list_conversations(Some(true)) {
                assert!(AgentBridge::delete_conversation(conv.id));
            }
            assert_eq!(UiBridge::get_snapshot().conversation_id.as_deref(), Some(""));

            ptt_hold_and_release(0.35, 120, || {});

            assert!(
                wait_until(Duration::from_secs(3), || {
                    let snap = UiBridge::get_snapshot();
                    snap.conversation_id
                        .as_deref()
                        .is_some_and(|id| !id.is_empty())
                        && snap
                            .blocks
                            .iter()
                            .any(|b| b.content.contains("自动新建会话后的语音回答") && b.completed)
                }),
                "TranscriptCommitted must auto-create & hydrate conversation in UiPatchCoalescer"
            );
            let active_id = UiBridge::get_snapshot().conversation_id.unwrap();
            assert_eq!(
                AgentBridge::get_settings().active_conversation_id.as_deref(),
                Some(active_id.as_str())
            );

            assert!(VoiceBridge::finish_test_voice_playback().accepted);
            assert!(AgentBridge::reset_test_runtime());
        }

        /// [M3-PR1 Native E2E 1] PTT `keyDown` during `AwaitingApproval` stops only the
        /// `ApprovalPrompt` TTS and NEVER kills the awaiting turn; speaking `"确认"` over
        /// `PhysicalPtt` approves the exact request and resumes post-approval streaming speech.
        #[test]
        fn m3_voice_approval_1_ptt_does_not_kill_awaiting_turn_and_confirm_resumes_speech() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("m3-apr-confirm");
            let mock_llm = Arc::new(MockLlmProvider::new());
            // Step 1: brief pre-approval prose + NeedsUserConfirm tool call.
            mock_llm.push_step(MockStep::new(vec![
                MockStreamChunk::Text("我先帮你准备读取环境信息。".into()),
                MockStreamChunk::function_call(
                    "call-env-1",
                    "read_environment_summary",
                    json!({ "scope": "host" }),
                    None,
                ),
            ]));
            // Step 2: post-approval confirmation after tool result returns.
            mock_llm.push_text_reply("环境信息已经读取完成了，当前系统运行正常。");

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_finals: Some(vec![
                        "帮我看一下当前环境".to_owned(),
                        "确认".to_owned(),
                    ]),
                    stt_language_code: Some("zh-CN".to_owned()),
                    tts_chunk_duration_ms: Some(200),
                    auto_finish_playback: Some(false),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            // 1. User speaks initial voice turn.
            ptt_hold_and_release(0.35, 120, || {});

            // Wait for AwaitingApproval + isolated ApprovalPrompt caption.
            assert!(
                wait_until(Duration::from_secs(3), || {
                    let snap = UiBridge::get_snapshot();
                    let awaiting = snap
                        .axes
                        .as_ref()
                        .is_some_and(|a| a.run_state == "awaiting_approval" && a.awaiting_approval_id.is_some());
                    let prompt_caption = snap
                        .speech_caption
                        .as_ref()
                        .is_some_and(|c| c.text.contains("需要确认"));
                    awaiting && prompt_caption
                }),
                "expected awaiting_approval axis and spoken ApprovalPrompt caption"
            );
            let turn_id = UiBridge::get_snapshot().active_turn_id.unwrap();

            // 2. Press PTT while ApprovalPrompt is still speaking -> MUST NOT kill awaiting turn!
            ptt_hold_and_release(0.35, 120, || {
                assert!(
                    wait_until(Duration::from_secs(2), || {
                        let snap = UiBridge::get_snapshot();
                        snap.axes.as_ref().is_some_and(|a| {
                            a.input_state == "ptt_listening"
                                && a.run_state == "awaiting_approval"
                        })
                    }),
                    "PTT keyDown must NOT interrupt AwaitingApproval turn"
                );
            });

            // 3. Spoken "确认" resolves approval as Approved and resumes post-approval speech.
            assert!(
                wait_until(Duration::from_secs(3), || {
                    let snap = UiBridge::get_snapshot();
                    let approved_block = snap.blocks.iter().any(|b| {
                        b.meta.as_ref().is_some_and(|m| {
                            m.meta_type == "approval"
                                && m.status.as_deref() == Some("approved")
                                && m.reason.as_deref() == Some("voice_ptt_confirmed")
                        })
                    });
                    let resumed_caption = snap.speech_caption.as_ref().is_some_and(|c| {
                        c.text.contains("环境信息已经读取完成了")
                            || c.text.contains("当前系统运行正常")
                    });
                    approved_block && resumed_caption
                }),
                "expected voice_ptt_confirmed approval and resumed post-approval caption"
            );

            // Turn completes cleanly (NOT Interrupted).
            assert!(wait_until(Duration::from_secs(2), || {
                host.store()
                    .get_turn(&turn_id)
                    .ok()
                    .flatten()
                    .is_some_and(|t| t.status == TurnStatus::Completed)
            }));

            assert!(VoiceBridge::finish_test_voice_playback().accepted);
            assert!(AgentBridge::reset_test_runtime());
        }

        /// [M3-PR1 Native E2E 2] Ambiguous pivot keeps approval pending without killing the turn,
        /// explicit denial cleanly denies & resumes, and long new instruction supersedes.
        #[test]
        fn m3_voice_approval_2_ambiguous_keeps_pending_then_deny_and_supersede_flows() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("m3-apr-branches");
            let mock_llm = Arc::new(MockLlmProvider::new());
            // Turn 1: asks approval -> ambiguous keeps pending -> "算了" denies -> model acknowledges.
            mock_llm.push_step(MockStep::new(vec![MockStreamChunk::function_call(
                "call-env-a",
                "read_environment_summary",
                json!({ "scope": "host" }),
                None,
            )]));
            mock_llm.push_text_reply("好的，我已经取消读取环境信息了。");
            // Turn 2: asks approval -> long supersede instruction denies & cancels old turn cleanly
            // without consuming a wasted Step 2 LLM call, then runs Turn 3!
            mock_llm.push_step(MockStep::new(vec![MockStreamChunk::function_call(
                "call-env-b",
                "read_environment_summary",
                json!({ "scope": "host" }),
                None,
            )]));
            // Turn 3 (superseded fresh voice turn):
            mock_llm.push_text_reply("明白，已切换到新指令帮你打开 Safari。");

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_finals: Some(vec![
                        "查一下环境".to_owned(),
                        "好的，不过换成 Safari".to_owned(),
                        "算了".to_owned(),
                        "再查一下环境".to_owned(),
                        "不对，我是让你打开 Safari 不是 Mole".to_owned(),
                    ]),
                    stt_language_code: Some("zh-CN".to_owned()),
                    tts_chunk_duration_ms: Some(120),
                    auto_finish_playback: Some(true),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            // Turn 1 triggers approval.
            ptt_hold_and_release(0.35, 120, || {});
            assert!(wait_until(Duration::from_secs(3), || {
                UiBridge::get_snapshot()
                    .axes
                    .as_ref()
                    .is_some_and(|a| a.run_state == "awaiting_approval")
            }));
            let req1_id = UiBridge::get_snapshot()
                .axes
                .unwrap()
                .awaiting_approval_id
                .unwrap();

            // Ambiguous pivot "好的，不过换成 Safari" keeps req1 pending and emits non-fatal notice.
            ptt_hold_and_release(0.35, 120, || {});
            assert!(
                wait_until(Duration::from_secs(3), || {
                    host.recent_voice_notices()
                        .iter()
                        .any(|n| n.code == "voice_approval_ambiguous")
                }),
                "expected voice_approval_ambiguous notice"
            );
            assert_eq!(
                UiBridge::get_snapshot()
                    .axes
                    .as_ref()
                    .and_then(|a| a.awaiting_approval_id.as_deref()),
                Some(req1_id.as_str()),
                "ambiguous utterance must keep exact approval card pending"
            );

            // Explicit denial "算了" denies req1 and lets model finish with denial reply.
            ptt_hold_and_release(0.35, 120, || {});
            assert!(
                wait_until(Duration::from_secs(3), || {
                    let snap = UiBridge::get_snapshot();
                    let denied = snap.blocks.iter().any(|b| {
                        b.meta.as_ref().is_some_and(|m| {
                            m.request_id.as_deref() == Some(req1_id.as_str())
                                && m.status.as_deref() == Some("denied")
                                && m.reason.as_deref() == Some("voice_denied")
                        })
                    });
                    let done = snap.blocks.iter().any(|b| {
                        b.content.contains("我已经取消读取环境信息了") && b.completed
                    });
                    denied && done
                }),
                "expected voice_denied approval and denial acknowledgement"
            );

            // Turn 2 triggers a second approval, then long new instruction supersedes it.
            ptt_hold_and_release(0.35, 120, || {});
            assert!(wait_until(Duration::from_secs(3), || {
                UiBridge::get_snapshot()
                    .axes
                    .as_ref()
                    .is_some_and(|a| a.run_state == "awaiting_approval")
            }));
            let req2_id = UiBridge::get_snapshot()
                .axes
                .unwrap()
                .awaiting_approval_id
                .unwrap();

            ptt_hold_and_release(0.35, 120, || {});
            assert!(
                wait_until(Duration::from_secs(3), || {
                    let snap = UiBridge::get_snapshot();
                    let superseded_denied = snap.blocks.iter().any(|b| {
                        b.meta.as_ref().is_some_and(|m| {
                            m.request_id.as_deref() == Some(req2_id.as_str())
                                && m.status.as_deref() == Some("denied")
                                && m.reason.as_deref()
                                    == Some("superseded_by_new_voice_instruction")
                        })
                    });
                    let new_turn_reply = snap.blocks.iter().any(|b| {
                        b.content.contains("已切换到新指令帮你打开 Safari") && b.completed
                    });
                    superseded_denied && new_turn_reply
                }),
                "expected SupersedeNewTurn to deny original approval and run fresh voice turn"
            );

            assert!(AgentBridge::reset_test_runtime());
        }

        /// [M3-PR1 Native E2E 3] PTT `keyDown` locks the exact `request_id`; if that request is
        /// resolved and replaced by a SECOND approval BEFORE transcript commits `"确认"`, the
        /// stale confirmation is safely ignored and NEVER cross-approves the second request.
        #[test]
        fn m3_voice_approval_3_keydown_binding_prevents_swapped_request_approval() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("m3-apr-swap-guard");
            let mock_llm = Arc::new(MockLlmProvider::new());
            // Single step with two sequential NeedsUserConfirm calls so denying #1 immediately
            // surfaces #2 while PTT is still held down!
            mock_llm.push_step(MockStep::new(vec![
                MockStreamChunk::function_call(
                    "call-swap-1",
                    "read_environment_summary",
                    json!({ "scope": "first" }),
                    None,
                ),
                MockStreamChunk::function_call(
                    "call-swap-2",
                    "read_environment_summary",
                    json!({ "scope": "second" }),
                    None,
                ),
            ]));
            mock_llm.push_text_reply("全部处理完毕。");

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_finals: Some(vec!["确认".to_owned()]),
                    stt_language_code: Some("zh-CN".to_owned()),
                    tts_chunk_duration_ms: Some(120),
                    auto_finish_playback: Some(true),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            let _ack = AgentBridge::send_turn(JsSendTurnInput {
                text: "执行两个需要审批的操作".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();

            assert!(wait_until(Duration::from_secs(3), || {
                UiBridge::get_snapshot()
                    .axes
                    .as_ref()
                    .is_some_and(|a| a.run_state == "awaiting_approval")
            }));
            let req1_id = UiBridge::get_snapshot()
                .axes
                .unwrap()
                .awaiting_approval_id
                .unwrap();

            // Press PTT keyDown -> binds strictly to `req1_id`!
            let down = Ptt::simulate_key_down();
            assert_eq!(down.state, "pressing");
            assert!(VoiceBridge::simulate_voice_capture_frame(0.35, true, 120).accepted);

            // While PTT is still held, deny `req1_id` via UI -> `req2_id` becomes pending!
            let ui_deny = AgentBridge::resolve_approval(JsApprovalDecisionInput {
                request_id: req1_id.clone(),
                approved: false,
                reason: Some("ui_denied_before_ptt_commit".to_owned()),
                scope: None,
            })
            .unwrap();
            assert!(ui_deny.applied);

            assert!(
                wait_until(Duration::from_secs(3), || {
                    UiBridge::get_snapshot()
                        .axes
                        .as_ref()
                        .and_then(|a| a.awaiting_approval_id.as_deref())
                        .is_some_and(|id| id != req1_id)
                }),
                "expected second approval request to replace req1 while PTT is held"
            );
            let req2_id = UiBridge::get_snapshot()
                .axes
                .unwrap()
                .awaiting_approval_id
                .unwrap();
            assert_ne!(req2_id, req1_id);

            // Now release PTT -> STT commits "确认", which was bound to `req1_id` (now gone)!
            std::thread::sleep(Duration::from_millis(265));
            let up = Ptt::simulate_key_up();
            assert_eq!(up.state, "idle");

            assert!(
                wait_until(Duration::from_secs(3), || {
                    host.recent_voice_notices()
                        .iter()
                        .any(|n| n.code == "approval_target_expired_or_resolved")
                }),
                "expected stale keyDown approval target to be safely ignored"
            );
            // CRITICAL: `req2_id` MUST STILL BE PENDING (never cross-approved!).
            assert_eq!(
                UiBridge::get_snapshot()
                    .axes
                    .as_ref()
                    .and_then(|a| a.awaiting_approval_id.as_deref()),
                Some(req2_id.as_str()),
                "swapped approval req2 MUST stay pending and never be approved by req1's PTT press"
            );

            // Cleanly deny req2 so test ends cleanly.
            let _ = AgentBridge::resolve_approval(JsApprovalDecisionInput {
                request_id: req2_id,
                approved: false,
                reason: Some("cleanup".to_owned()),
                scope: None,
            });
            assert!(AgentBridge::reset_test_runtime());
        }

        /// [M3-PR1 Native E2E 4] `FollowUpVad` transcript `"好的"` is strictly intercepted and
        /// NEVER approves a pending approval (Sunna P0-1 + Phoenix P0-2).
        #[test]
        fn m3_voice_approval_4_follow_up_vad_blocked_from_approving_pending_approval() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("m3-apr-vad-block");
            let mock_llm = Arc::new(MockLlmProvider::new());
            // Turn 1: quick voice reply that opens Follow-up window.
            mock_llm.push_text_reply("第一轮语音回答已经完成了，随时可以追问。");
            // Background task: requests approval while Follow-up VAD is capturing!
            mock_llm.push_step(MockStep::new(vec![MockStreamChunk::function_call(
                "call-bg-vad",
                "read_environment_summary",
                json!({ "scope": "bg" }),
                None,
            )]));
            mock_llm.push_text_reply("后台任务完成。");

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_finals: Some(vec!["你好".to_owned(), "好的".to_owned()]),
                    stt_language_code: Some("zh-CN".to_owned()),
                    tts_chunk_duration_ms: Some(120),
                    input_transport: Some("built_in".to_owned()),
                    output_transport: Some("built_in".to_owned()),
                    media_activity: Some("inactive".to_owned()),
                    auto_finish_playback: Some(true),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            // Turn 1 -> finishes speaking -> enters Follow-up window.
            ptt_hold_and_release(0.35, 120, || {});
            assert!(
                wait_until(Duration::from_secs(3), || {
                    VoiceBridge::get_voice_status().follow_up_active
                }),
                "expected Follow-up window to arm after Turn 1"
            );

            // Start a background task that suspends on NeedsUserConfirm approval.
            let _bg_ack = AgentBridge::send_turn(JsSendTurnInput {
                text: "后台检查环境".to_owned(),
                provenance: Some("user_typed".to_owned()),
                concurrency_policy: Some("background".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();
            assert!(
                wait_until(Duration::from_secs(3), || {
                    UiBridge::get_snapshot()
                        .axes
                        .as_ref()
                        .is_some_and(|a| {
                            a.background_tasks
                                .iter()
                                .any(|t| t.pending_approval_id.is_some())
                        })
                }),
                "expected background task pending approval"
            );
            let bg_req_id = UiBridge::get_snapshot()
                .axes
                .unwrap()
                .background_tasks
                .into_iter()
                .find_map(|t| t.pending_approval_id)
                .unwrap();

            // Drive Follow-up VAD onset (300ms) + hangover (700ms) -> commits "好的" via FollowUpVad!
            for _ in 0..30 {
                assert!(VoiceBridge::simulate_voice_capture_frame(0.35, true, 10).accepted);
            }
            for _ in 0..75 {
                assert!(VoiceBridge::simulate_voice_capture_frame(0.0, false, 10).accepted);
            }

            // FollowUpVad "好的" MUST be classified as AmbiguousOrNoise -> NEVER approves `bg_req_id`!
            assert!(
                wait_until(Duration::from_secs(3), || {
                    host.recent_voice_notices()
                        .iter()
                        .any(|n| n.code == "voice_approval_ambiguous")
                }),
                "FollowUpVad '好的' must be intercepted as voice_approval_ambiguous"
            );
            assert!(
                UiBridge::get_snapshot()
                    .axes
                    .as_ref()
                    .is_some_and(|a| {
                        a.background_tasks
                            .iter()
                            .any(|t| t.pending_approval_id.as_deref() == Some(bg_req_id.as_str()))
                    }),
                "background approval must remain pending after FollowUpVad '好的'"
            );

            let _ = AgentBridge::resolve_approval(JsApprovalDecisionInput {
                request_id: bg_req_id,
                approved: false,
                reason: Some("cleanup".to_owned()),
                scope: None,
            });
            assert!(AgentBridge::reset_test_runtime());
        }

        /// [M3-PR1 Native E2E 5] Approval timeout starts strictly AFTER `ApprovalPromptFinished`
        /// (never expires while `ApprovalPrompt` is still playing, then expires cleanly once the
        /// post-prompt timeout elapses).
        #[test]
        fn m3_voice_approval_5_timeout_starts_strictly_after_approval_prompt_finishes() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("m3-apr-timeout");
            let mock_llm = Arc::new(MockLlmProvider::new());
            mock_llm.push_step(MockStep::new(vec![MockStreamChunk::function_call(
                "call-timeout-1",
                "read_environment_summary",
                json!({ "scope": "host" }),
                None,
            )]));
            mock_llm.push_text_reply("审批已超时，本次操作未执行。");

            let _host = install_test_host_with_approval_timeouts(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                Some(Duration::from_millis(180)),
                Some(Duration::from_millis(2_500)),
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    tts_chunk_duration_ms: Some(200),
                    auto_finish_playback: Some(false),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            let _ack = AgentBridge::send_turn(JsSendTurnInput {
                text: "帮我检查环境".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();

            // Wait until ApprovalPrompt is actively speaking.
            assert!(
                wait_until(Duration::from_secs(3), || {
                    let snap = UiBridge::get_snapshot();
                    snap.axes
                        .as_ref()
                        .is_some_and(|a| a.run_state == "awaiting_approval")
                        && snap
                            .speech_caption
                            .as_ref()
                            .is_some_and(|c| c.text.contains("需要确认"))
                }),
                "expected active ApprovalPrompt playback"
            );

            // Hold ApprovalPrompt playback for 280ms (> 180ms post-prompt timeout):
            // approval MUST STILL BE PENDING because timeout hasn't started yet!
            std::thread::sleep(Duration::from_millis(280));
            assert_eq!(
                UiBridge::get_snapshot()
                    .axes
                    .as_ref()
                    .map(|a| a.run_state.as_str()),
                Some("awaiting_approval"),
                "approval must NOT expire while ApprovalPrompt is still playing"
            );

            // Now finish ApprovalPrompt playback -> ApprovalPromptFinished arms the 180ms timeout!
            assert!(VoiceBridge::finish_test_voice_playback().accepted);

            assert!(
                wait_until(Duration::from_secs(2), || {
                    UiBridge::get_snapshot().blocks.iter().any(|b| {
                        b.meta.as_ref().is_some_and(|m| {
                            m.meta_type == "approval"
                                && m.status.as_deref() == Some("expired")
                                && m.reason.as_deref() == Some("approval_timeout")
                        })
                    })
                }),
                "approval must expire cleanly after ApprovalPromptFinished + 180ms"
            );

            // Finish post-expiry reply playback cleanly.
            let _ = VoiceBridge::finish_test_voice_playback();
            assert!(AgentBridge::reset_test_runtime());
        }

        /// [M3-PR1 R2-A] When a background task is queued awaiting approval AND a foreground
        /// voice turn is actively streaming/speaking, pressing PTT MUST prioritize foreground
        /// barge-in (recording `spoken_until` and interrupting the foreground turn) without
        /// swallowing `SpeechInterruptionReport` or cross-binding/killing the background approval.
        #[test]
        fn m3_r2_bg_approval_coexists_with_active_fg_speech_ptt_barges_in_and_preserves_spoken_until() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("m3-r2-fg-bargein");
            let mock_llm = Arc::new(MockLlmProvider::new());
            // Step 1 (background task): suspends on NeedsUserConfirm approval.
            mock_llm.push_step(MockStep::new(vec![MockStreamChunk::function_call(
                "call-bg-r2a",
                "read_environment_summary",
                json!({ "scope": "bg" }),
                None,
            )]));
            // Step 2 (foreground voice turn): emits audible prefix then stalls mid-stream.
            mock_llm.push_step(MockStep::new(vec![
                MockStreamChunk::Text("这是正在播报的前台第一段内容，请先听完。".into()),
                MockStreamChunk::Delay(Duration::from_secs(5)),
                MockStreamChunk::Text("这段未播出的后半段内容不应该被听见。".into()),
            ]));
            // Step 3 (new foreground voice turn after barge-in):
            mock_llm.push_text_reply("收到插话，已切到新的前台问题。");
            // Step 4 (background task final reply after cleanup deny):
            mock_llm.push_text_reply("后台任务清理完成。");

            let host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_finals: Some(vec!["换个话题说说".to_owned()]),
                    stt_language_code: Some("zh-CN".to_owned()),
                    tts_chunk_duration_ms: Some(240),
                    auto_finish_playback: Some(false),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            // 1. Start background task -> enters AwaitingApproval.
            let _bg_ack = AgentBridge::send_turn(JsSendTurnInput {
                text: "后台检查环境".to_owned(),
                provenance: Some("user_typed".to_owned()),
                concurrency_policy: Some("background".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();
            assert!(wait_until(Duration::from_secs(3), || {
                UiBridge::get_snapshot()
                    .axes
                    .as_ref()
                    .is_some_and(|a| {
                        a.background_tasks
                            .iter()
                            .any(|t| t.pending_approval_id.is_some())
                    })
            }));
            let bg_req_id = UiBridge::get_snapshot()
                .axes
                .unwrap()
                .background_tasks
                .into_iter()
                .find_map(|t| t.pending_approval_id)
                .unwrap();

            // 2. Start foreground voice turn -> wait until foreground TTS is actively playing.
            let fg_ack = AgentBridge::send_turn(JsSendTurnInput {
                text: "讲一段长回复".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();
            let fg_turn_id = fg_ack.turn_id.clone();

            assert!(wait_until(Duration::from_secs(3), || {
                let snap = UiBridge::get_snapshot();
                snap.speech_caption
                    .as_ref()
                    .is_some_and(|c| c.text.contains("前台第一段内容"))
                    && VoiceBridge::get_voice_status().tts_active
            }));

            // 3. Press PTT while BOTH foreground speech/streaming AND background approval exist.
            ptt_hold_and_release(0.35, 120, || {});

            // Foreground turn MUST be interrupted WITH persisted `spoken_until` (never swallowed!),
            // and the new foreground turn must complete!
            assert!(
                wait_until(Duration::from_secs(3), || {
                    host.store()
                        .get_turn(&fg_turn_id)
                        .ok()
                        .flatten()
                        .is_some_and(|t| {
                            t.status == TurnStatus::Interrupted
                                && t.interrupted
                                    .as_ref()
                                    .is_some_and(|info| info.spoken_until.is_some())
                        })
                }),
                "foreground turn must be interrupted with persisted spoken_until even when bg approval exists"
            );
            assert!(
                wait_until(Duration::from_secs(3), || {
                    UiBridge::get_snapshot()
                        .blocks
                        .iter()
                        .any(|b| b.content.contains("收到插话，已切到新的前台问题") && b.completed)
                }),
                "new foreground turn after barge-in must complete"
            );

            // Background approval MUST still be pending untouched!
            assert!(
                UiBridge::get_snapshot().axes.as_ref().is_some_and(|a| {
                    a.background_tasks
                        .iter()
                        .any(|t| t.pending_approval_id.as_deref() == Some(bg_req_id.as_str()))
                }),
                "background queued approval must stay pending during foreground PTT barge-in"
            );

            let _ = AgentBridge::resolve_approval(JsApprovalDecisionInput {
                request_id: bg_req_id,
                approved: false,
                reason: Some("cleanup".to_owned()),
                scope: None,
            });
            let _ = VoiceBridge::finish_test_voice_playback();
            assert!(AgentBridge::reset_test_runtime());
        }

        /// [M3-PR1 R2-B] When foreground is idle and a background task is queued awaiting
        /// approval, pressing PTT and speaking a long (`> 12` chars) new foreground instruction
        /// MUST NOT cancel the background approval; it keeps the background approval pending
        /// and submits the utterance as a new foreground turn.
        #[test]
        fn m3_r2_bg_approval_with_idle_fg_long_utterance_does_not_cancel_bg_task() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("m3-r2-bg-keep");
            let mock_llm = Arc::new(MockLlmProvider::new());
            // Step 1 (background task): suspends on NeedsUserConfirm approval.
            mock_llm.push_step(MockStep::new(vec![MockStreamChunk::function_call(
                "call-bg-r2b",
                "read_environment_summary",
                json!({ "scope": "bg" }),
                None,
            )]));
            // Step 2 (new foreground chat turn):
            mock_llm.push_text_reply("好的，这是前台新闲聊回复，后台审批保持排队中。");
            // Step 3 (background task final reply after cleanup deny):
            mock_llm.push_text_reply("后台任务清理完成。");

            let _host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_finals: Some(vec!["帮我讲一个关于太空探索的简短故事吧".to_owned()]),
                    stt_language_code: Some("zh-CN".to_owned()),
                    tts_chunk_duration_ms: Some(120),
                    auto_finish_playback: Some(true),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            // Start background task -> enters AwaitingApproval while foreground stays Idle.
            let _bg_ack = AgentBridge::send_turn(JsSendTurnInput {
                text: "后台检查环境".to_owned(),
                provenance: Some("user_typed".to_owned()),
                concurrency_policy: Some("background".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();
            assert!(wait_until(Duration::from_secs(3), || {
                UiBridge::get_snapshot()
                    .axes
                    .as_ref()
                    .is_some_and(|a| {
                        a.run_state == "idle"
                            && a.background_tasks
                                .iter()
                                .any(|t| t.pending_approval_id.is_some())
                    })
            }));
            let bg_req_id = UiBridge::get_snapshot()
                .axes
                .unwrap()
                .background_tasks
                .into_iter()
                .find_map(|t| t.pending_approval_id)
                .unwrap();

            // Press PTT and speak >12-char new foreground instruction.
            ptt_hold_and_release(0.35, 120, || {});

            // New foreground turn MUST complete cleanly.
            assert!(
                wait_until(Duration::from_secs(3), || {
                    UiBridge::get_snapshot().blocks.iter().any(|b| {
                        b.content
                            .contains("这是前台新闲聊回复，后台审批保持排队中")
                            && b.completed
                    })
                }),
                "foreground voice turn must complete while background approval stays queued"
            );

            // Background approval MUST still be pending (NEVER cancelled by SupersedeNewTurn!).
            assert!(
                UiBridge::get_snapshot().axes.as_ref().is_some_and(|a| {
                    a.background_tasks
                        .iter()
                        .any(|t| t.pending_approval_id.as_deref() == Some(bg_req_id.as_str()))
                }),
                "long foreground PTT utterance must NOT supersede/cancel queued background approval"
            );

            let _ = AgentBridge::resolve_approval(JsApprovalDecisionInput {
                request_id: bg_req_id,
                approved: false,
                reason: Some("cleanup".to_owned()),
                scope: None,
            });
            assert!(AgentBridge::reset_test_runtime());
        }

        /// [M4-Polish 3] Spoken batch confirmation (`"全部确认"` / `"计算器中的操作我都确认"`)
        /// via Physical PTT safely downgrades to `Once` when the pending tool is ineligible
        /// (`allow_app_for_turn == false`), recording `voice_ptt_confirmed_once_downgraded`.
        #[test]
        fn m4_polish_3_voice_batch_approve_safely_downgrades_when_pending_approval_ineligible() {
            let _lock = test_bridge_lock();
            let dir = TempVoiceDir::new("m4-polish-voice-downgrade");
            let mock_llm = Arc::new(MockLlmProvider::new());
            // Step 1: read_environment_summary (NeedsUserConfirm, no target_app -> allow_app_for_turn = false)
            mock_llm.push_step(MockStep::new(vec![MockStreamChunk::function_call(
                "call-ineligible-1",
                "read_environment_summary",
                json!({ "section": "platform" }),
                None,
            )]));
            // Step 2: second call to read_environment_summary -> MUST STILL prompt (not leased!)
            mock_llm.push_step(MockStep::new(vec![MockStreamChunk::function_call(
                "call-ineligible-2",
                "read_environment_summary",
                json!({ "section": "runtime" }),
                None,
            )]));
            mock_llm.push_text_reply("两次环境检查完成。");

            let _host = install_test_host(
                dir.path.clone(),
                Arc::new(InMemorySecretStore::new()),
                Arc::clone(&mock_llm) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                ToolRegistry::with_builtin_tools(),
                None,
                Some(20),
                BLOB_GC_STAGING_GRACE,
            )
            .unwrap();

            assert!(
                VoiceBridge::configure_test_voice_runtime(JsTestVoiceRuntimeConfig {
                    stt_finals: Some(vec!["后续操作都确认".to_owned()]),
                    stt_language_code: Some("zh-CN".to_owned()),
                    tts_chunk_duration_ms: Some(60),
                    auto_finish_playback: Some(true),
                    ..JsTestVoiceRuntimeConfig::default()
                })
                .accepted
            );

            let _ack = AgentBridge::send_turn(JsSendTurnInput {
                text: "帮我检查一下环境".to_owned(),
                provenance: Some("user_voice".to_owned()),
                ..JsSendTurnInput::default()
            })
            .unwrap();

            assert!(
                wait_until(Duration::from_secs(3), || {
                    UiBridge::get_snapshot()
                        .axes
                        .as_ref()
                        .is_some_and(|a| a.awaiting_approval_id.is_some())
                }),
                "expected first ineligible approval to pause"
            );
            let req1 = UiBridge::get_snapshot()
                .axes
                .unwrap()
                .awaiting_approval_id
                .unwrap();

            // Speak batch confirmation via Physical PTT -> downgrades safely to Once!
            ptt_hold_and_release(0.35, 120, || {});

            // Second call MUST still prompt (proving no lease was granted for ineligible tool).
            assert!(
                wait_until(Duration::from_secs(3), || {
                    UiBridge::get_snapshot()
                        .axes
                        .as_ref()
                        .and_then(|a| a.awaiting_approval_id.as_deref())
                        .is_some_and(|id| id != req1)
                }),
                "second ineligible call must still require approval after downgraded batch voice confirm"
            );

            let snap = UiBridge::get_snapshot();
            assert!(
                snap.blocks.iter().any(|b| {
                    b.meta.as_ref().is_some_and(|m| {
                        m.request_id.as_deref() == Some(req1.as_str())
                            && m.status.as_deref() == Some("approved")
                            && m.reason.as_deref() == Some("voice_ptt_confirmed_once_downgraded")
                    })
                }),
                "expected downgraded approval reason on first ineligible approval"
            );

            let req2 = snap.axes.unwrap().awaiting_approval_id.unwrap();
            let _ = AgentBridge::resolve_approval(JsApprovalDecisionInput {
                request_id: req2,
                approved: true,
                reason: Some("confirm_second".to_owned()),
                scope: None,
            });

            assert!(
                wait_until(Duration::from_secs(3), || {
                    UiBridge::get_snapshot()
                        .blocks
                        .iter()
                        .any(|b| b.content.contains("两次环境检查完成") && b.completed)
                }),
                "turn should complete cleanly after resolving second approval"
            );
            assert!(AgentBridge::reset_test_runtime());
        }
    }
}
