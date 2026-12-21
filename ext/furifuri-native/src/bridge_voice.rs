//! Live `VoiceBridge` native module and frozen M2 JS DTO contract for NSH TSX.
//!
//! Preserves 100% backward compatibility with all frozen M2-PR0 `JsVoice*` /
//! `JsSpeechCaptionSnapshot` / `JsAudioTransportInfo` DTOs and method signatures while
//! wiring them to the unified [`crate::agent_host::AgentHost`] (`VoiceOrchestrator`,
//! `AudioEngine`, `PttRuntime`, `AgentRuntime`, and shared 30Hz `UiPatchCoalescer`).

use furifuri_core::{
    AudioTransport, MediaActivity, SegmentKind, SpeechCaptionSnapshot, SpeechMode, TtsBackendKind,
    VoiceSettings,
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
            Ok(host) => host.voice_status().into(),
            Err(_) => JsVoiceStatus::default(),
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
                Ok(res) => res.into(),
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
        assert!(crate::bridge_agent::AgentBridge::reset_test_runtime());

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
        assert!(TtsBackendKind::parse(&status.tts_backend).is_some());

        let empty_speak = VoiceBridge::speak_block(String::new(), "hello".into());
        assert!(!empty_speak.accepted);
        assert_eq!(empty_speak.reason.as_deref(), Some("empty_block_or_text"));

        assert!(VoiceBridge::stop_speech().accepted);
        assert!(VoiceBridge::cancel_follow_up().accepted);
        assert!(VoiceBridge::list_audio_transports().is_empty());

        assert!(crate::bridge_agent::AgentBridge::reset_test_runtime());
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
        use crate::agent_host::{BLOB_GC_STAGING_GRACE, install_test_host, test_bridge_lock};
        use crate::bridge_agent::{AgentBridge, JsSendTurnInput};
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
                    Ok(ItemContent::Text { ref markdown })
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
                    Ok(ItemContent::Text { ref markdown })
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
    }
}
