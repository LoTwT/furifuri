//! Atomic JSON implementation of [`furifuri_core::SettingsStore`].
//!
//! Writes to a same-directory temporary file (`.settings.<pid>.<nonce>.tmp`), calls
//! `sync_all()`, closes the handle, and atomically replaces the target file via `fs::rename`
//! with short backoff retries on transient lock errors (`PermissionDenied`, plus Windows
//! `ERROR_SHARING_VIOLATION` / `ERROR_LOCK_VIOLATION` from antivirus or search indexers).
//! Missing files return [`AppSettings::default()`], omitted fields default cleanly for
//! backward compatibility, and secrets are never stored here.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use furifuri_core::{
    AppSettings, ApprovalPolicy, DesktopApprovalMode, DesktopSettings, OutputSafetyMode,
    PersonaSettings, ProviderConfig, PttKeySetting, SettingsStore, StorageError, TtsBackendKind,
    VoiceSettings, VoiceTransportMode,
};
use serde::Deserialize;

/// Backoff delays (in milliseconds) for retrying `fs::rename` on transient lock errors.
pub const RENAME_RETRY_DELAYS_MS: [u64; 3] = [5, 15, 30];

const WINDOWS_ERROR_SHARING_VIOLATION: i32 = 32;
const WINDOWS_ERROR_LOCK_VIOLATION: i32 = 33;

static TEMP_FILE_NONCE: AtomicU64 = AtomicU64::new(1);

/// Atomic JSON settings store implementing [`furifuri_core::SettingsStore`].
#[derive(Debug)]
pub struct JsonSettingsStore {
    path: PathBuf,
    write_lock: Mutex<()>,
}

impl JsonSettingsStore {
    /// Creates a settings store targeting `path` (e.g. `${dataDir}/settings.json`).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            write_lock: Mutex::new(()),
        }
    }

    /// Returns the target JSON settings file path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl SettingsStore for JsonSettingsStore {
    fn load_settings(&self) -> Result<AppSettings, StorageError> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(AppSettings::default());
            }
            Err(err) => {
                return Err(StorageError::Backend(format!(
                    "failed to read settings file `{}`: {err}",
                    self.path.display()
                )));
            }
        };

        let parsed: BackwardCompatibleAppSettings = serde_json::from_str(&raw).map_err(|err| {
            StorageError::Serialization(format!(
                "corrupted or invalid settings JSON at `{}`: {err}",
                self.path.display()
            ))
        })?;

        Ok(parsed.into_app_settings())
    }

    fn save_settings(&self, settings: &AppSettings) -> Result<(), StorageError> {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| StorageError::Backend("settings store mutex poisoned".to_owned()))?;

        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|err| {
            StorageError::Backend(format!(
                "failed to create settings parent directory `{}`: {err}",
                parent.display()
            ))
        })?;

        let mut payload = serde_json::to_vec_pretty(settings)
            .map_err(|err| StorageError::Serialization(err.to_string()))?;
        payload.push(b'\n');

        let tmp_path = next_temp_path(parent);
        let write_result = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            file.write_all(&payload)?;
            file.sync_all()?;
            // File handle is dropped here before rename (required on Windows).
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(StorageError::Backend(format!(
                "failed to write temporary settings file `{}`: {err}",
                tmp_path.display()
            )));
        }

        if let Err(err) = rename_with_retry(&tmp_path, &self.path, &RENAME_RETRY_DELAYS_MS) {
            let _ = fs::remove_file(&tmp_path);
            return Err(StorageError::Backend(format!(
                "failed to atomically replace settings file `{}`: {err}",
                self.path.display()
            )));
        }

        Ok(())
    }
}

fn next_temp_path(parent: &Path) -> PathBuf {
    let pid = std::process::id();
    let nonce = TEMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".settings.{pid}.{nonce}.tmp"))
}

fn is_transient_rename_error(
    kind: io::ErrorKind,
    raw_os_error: Option<i32>,
    is_windows: bool,
) -> bool {
    if kind == io::ErrorKind::PermissionDenied {
        return true;
    }
    if is_windows {
        matches!(
            raw_os_error,
            Some(WINDOWS_ERROR_SHARING_VIOLATION | WINDOWS_ERROR_LOCK_VIOLATION)
        )
    } else {
        false
    }
}

fn rename_with_retry(src: &Path, dst: &Path, delays_ms: &[u64]) -> io::Result<()> {
    retry_transient_rename(|| fs::rename(src, dst), delays_ms, cfg!(target_os = "windows"))
}

fn retry_transient_rename<F>(mut op: F, delays_ms: &[u64], is_windows: bool) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
{
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(err)
                if is_transient_rename_error(err.kind(), err.raw_os_error(), is_windows)
                    && attempt < delays_ms.len() =>
            {
                thread::sleep(Duration::from_millis(delays_ms[attempt]));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Backward-tolerant mirror of [`ProviderConfig`] supplying defaults for omitted fields.
#[derive(Debug, Deserialize)]
#[serde(default)]
struct BackwardCompatibleProviderConfig {
    provider_id: String,
    api_base_url: String,
    primary_model: String,
    lite_model: String,
    proxy_url: Option<String>,
    force_direct: bool,
    request_timeout_ms: u64,
    planner_model: Option<String>,
    vision_model: Option<String>,
    summarizer_model: Option<String>,
}

impl Default for BackwardCompatibleProviderConfig {
    fn default() -> Self {
        let d = ProviderConfig::default();
        Self {
            provider_id: d.provider_id,
            api_base_url: d.api_base_url,
            primary_model: d.primary_model,
            lite_model: d.lite_model,
            proxy_url: d.proxy_url,
            force_direct: d.force_direct,
            request_timeout_ms: d.request_timeout_ms,
            planner_model: d.planner_model,
            vision_model: d.vision_model,
            summarizer_model: d.summarizer_model,
        }
    }
}

impl BackwardCompatibleProviderConfig {
    fn into_provider_config(self) -> ProviderConfig {
        ProviderConfig {
            provider_id: self.provider_id,
            api_base_url: self.api_base_url,
            primary_model: self.primary_model,
            lite_model: self.lite_model,
            proxy_url: self.proxy_url,
            force_direct: self.force_direct,
            request_timeout_ms: self.request_timeout_ms,
            planner_model: self.planner_model,
            vision_model: self.vision_model,
            summarizer_model: self.summarizer_model,
        }
    }
}

/// Backward-tolerant mirror of [`PttKeySetting`] supplying defaults for omitted fields.
#[derive(Debug, Deserialize)]
#[serde(default)]
struct BackwardCompatiblePttKeySetting {
    kind: String,
    modifier: Option<String>,
    modifiers: Vec<String>,
    key: Option<String>,
}

impl Default for BackwardCompatiblePttKeySetting {
    fn default() -> Self {
        let d = PttKeySetting::default();
        Self {
            kind: d.kind,
            modifier: d.modifier,
            modifiers: d.modifiers,
            key: d.key,
        }
    }
}

impl BackwardCompatiblePttKeySetting {
    fn into_ptt_key_setting(self) -> PttKeySetting {
        PttKeySetting {
            kind: self.kind,
            modifier: self.modifier,
            modifiers: self.modifiers,
            key: self.key,
        }
    }
}

/// Backward-tolerant mirror of [`VoiceSettings`] supplying defaults for omitted fields.
///
/// Uses `f64` for `near_field_rms_ratio` during JSON deserialization so hand-edited out-of-range
/// values (such as `1e100`) normalize cleanly back to defaults rather than failing to load.
#[derive(Debug, Deserialize)]
#[serde(default)]
struct BackwardCompatibleVoiceSettings {
    api_base_url: Option<String>,
    stt_model: String,
    tts_model: String,
    tts_voice: String,
    tts_backend: TtsBackendKind,
    input_device_id: Option<String>,
    follow_up_enabled: bool,
    follow_up_window_ms: u64,
    disable_follow_up_on_bluetooth: bool,
    near_field_rms_ratio: f64,
    ptt_chime_enabled: bool,
    first_sentence_min_chars: usize,
    speech_budget_chars: usize,
    hotwords_enabled: bool,
    status_hints_enabled: bool,
    voice_transport_mode: VoiceTransportMode,
    live_model: String,
    live_idle_sleep_secs: u64,
    live_hands_free_silence_secs: u64,
}

impl Default for BackwardCompatibleVoiceSettings {
    fn default() -> Self {
        let d = VoiceSettings::default();
        Self {
            api_base_url: d.api_base_url,
            stt_model: d.stt_model,
            tts_model: d.tts_model,
            tts_voice: d.tts_voice,
            tts_backend: d.tts_backend,
            input_device_id: d.input_device_id,
            follow_up_enabled: d.follow_up_enabled,
            follow_up_window_ms: d.follow_up_window_ms,
            disable_follow_up_on_bluetooth: d.disable_follow_up_on_bluetooth,
            near_field_rms_ratio: f64::from(d.near_field_rms_ratio),
            ptt_chime_enabled: d.ptt_chime_enabled,
            first_sentence_min_chars: d.first_sentence_min_chars,
            speech_budget_chars: d.speech_budget_chars,
            hotwords_enabled: d.hotwords_enabled,
            status_hints_enabled: d.status_hints_enabled,
            voice_transport_mode: d.voice_transport_mode,
            live_model: d.live_model,
            live_idle_sleep_secs: d.live_idle_sleep_secs,
            live_hands_free_silence_secs: d.live_hands_free_silence_secs,
        }
    }
}

impl BackwardCompatibleVoiceSettings {
    fn into_voice_settings(self) -> VoiceSettings {
        let ratio_f32 = if self.near_field_rms_ratio.is_finite() {
            self.near_field_rms_ratio as f32
        } else {
            f32::NAN
        };
        VoiceSettings {
            api_base_url: self.api_base_url,
            stt_model: self.stt_model,
            tts_model: self.tts_model,
            tts_voice: self.tts_voice,
            tts_backend: self.tts_backend,
            input_device_id: self.input_device_id,
            follow_up_enabled: self.follow_up_enabled,
            follow_up_window_ms: self.follow_up_window_ms,
            disable_follow_up_on_bluetooth: self.disable_follow_up_on_bluetooth,
            near_field_rms_ratio: ratio_f32,
            ptt_chime_enabled: self.ptt_chime_enabled,
            first_sentence_min_chars: self.first_sentence_min_chars,
            speech_budget_chars: self.speech_budget_chars,
            hotwords_enabled: self.hotwords_enabled,
            status_hints_enabled: self.status_hints_enabled,
            voice_transport_mode: self.voice_transport_mode,
            live_model: self.live_model,
            live_idle_sleep_secs: self.live_idle_sleep_secs,
            live_hands_free_silence_secs: self.live_hands_free_silence_secs,
        }
        .normalized()
    }
}

fn default_quit_app_approval() -> ApprovalPolicy {
    ApprovalPolicy::Always
}

/// Backward-tolerant mirror of [`DesktopSettings`] supplying fail-safe defaults for omitted
/// fields and upgrading hand-edited `"never"` back to `Tainted` (`open_app`/`open_url`) or
/// `Always` (`quit_app`).
#[derive(Debug, Deserialize)]
#[serde(default)]
struct BackwardCompatibleDesktopSettings {
    #[serde(default)]
    approval_mode: DesktopApprovalMode,
    open_app_approval: ApprovalPolicy,
    open_url_approval: ApprovalPolicy,
    #[serde(default = "default_quit_app_approval")]
    quit_app_approval: ApprovalPolicy,
    #[serde(default)]
    screen_capture_enabled: bool,
    #[serde(default)]
    ax_read_enabled: bool,
    #[serde(default)]
    ui_control_enabled: bool,
}

impl Default for BackwardCompatibleDesktopSettings {
    fn default() -> Self {
        let d = DesktopSettings::default();
        Self {
            approval_mode: d.approval_mode,
            open_app_approval: d.open_app_approval,
            open_url_approval: d.open_url_approval,
            quit_app_approval: d.quit_app_approval,
            screen_capture_enabled: d.screen_capture_enabled,
            ax_read_enabled: d.ax_read_enabled,
            ui_control_enabled: d.ui_control_enabled,
        }
    }
}

impl BackwardCompatibleDesktopSettings {
    fn into_desktop_settings(self) -> DesktopSettings {
        DesktopSettings {
            approval_mode: self.approval_mode,
            open_app_approval: self.open_app_approval,
            open_url_approval: self.open_url_approval,
            quit_app_approval: self.quit_app_approval,
            screen_capture_enabled: self.screen_capture_enabled,
            ax_read_enabled: self.ax_read_enabled,
            ui_control_enabled: self.ui_control_enabled,
        }
        .normalized()
    }
}

/// Backward-tolerant mirror of [`PersonaSettings`] supplying defaults for omitted fields
/// and normalizing control/BiDi characters and field lengths.
#[derive(Debug, Deserialize)]
#[serde(default)]
struct BackwardCompatiblePersonaSettings {
    companion_name: String,
    user_nickname: String,
    persona_prompt: String,
    memory_enabled: bool,
}

impl Default for BackwardCompatiblePersonaSettings {
    fn default() -> Self {
        let d = PersonaSettings::default();
        Self {
            companion_name: d.companion_name,
            user_nickname: d.user_nickname,
            persona_prompt: d.persona_prompt,
            memory_enabled: d.memory_enabled,
        }
    }
}

impl BackwardCompatiblePersonaSettings {
    fn into_persona_settings(self) -> PersonaSettings {
        PersonaSettings {
            companion_name: self.companion_name,
            user_nickname: self.user_nickname,
            persona_prompt: self.persona_prompt,
            memory_enabled: self.memory_enabled,
        }
        .normalized()
    }
}

/// Backward-tolerant mirror of [`AppSettings`] supplying defaults for any missing fields
/// while silently ignoring unknown future fields (and never deserializing/storing secrets).
#[derive(Debug, Deserialize)]
#[serde(default)]
struct BackwardCompatibleAppSettings {
    provider: BackwardCompatibleProviderConfig,
    output_safety_mode: OutputSafetyMode,
    ptt_binding: BackwardCompatiblePttKeySetting,
    show_l0_badge: bool,
    quick_ask_shortcut: String,
    active_conversation_id: Option<String>,
    voice: BackwardCompatibleVoiceSettings,
    desktop: BackwardCompatibleDesktopSettings,
    persona: BackwardCompatiblePersonaSettings,
}

impl Default for BackwardCompatibleAppSettings {
    fn default() -> Self {
        let d = AppSettings::default();
        Self {
            provider: BackwardCompatibleProviderConfig::default(),
            output_safety_mode: d.output_safety_mode,
            ptt_binding: BackwardCompatiblePttKeySetting::default(),
            show_l0_badge: d.show_l0_badge,
            quick_ask_shortcut: d.quick_ask_shortcut,
            active_conversation_id: d.active_conversation_id,
            voice: BackwardCompatibleVoiceSettings::default(),
            desktop: BackwardCompatibleDesktopSettings::default(),
            persona: BackwardCompatiblePersonaSettings::default(),
        }
    }
}

impl BackwardCompatibleAppSettings {
    fn into_app_settings(self) -> AppSettings {
        AppSettings {
            provider: self.provider.into_provider_config(),
            output_safety_mode: self.output_safety_mode,
            ptt_binding: self.ptt_binding.into_ptt_key_setting(),
            show_l0_badge: self.show_l0_badge,
            quick_ask_shortcut: self.quick_ask_shortcut,
            active_conversation_id: self.active_conversation_id,
            voice: self.voice.into_voice_settings(),
            desktop: self.desktop.into_desktop_settings(),
            persona: self.persona.into_persona_settings(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    static SETTINGS_TEST_NONCE: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let nonce = SETTINGS_TEST_NONCE.fetch_add(1, Ordering::Relaxed);
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "furifuri-settings-{label}-{}-{nonce}-{ts}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn missing_file_returns_defaults_and_atomic_save_roundtrips_without_leftover_tmp() {
        let dir = TempDir::new("roundtrip");
        let path = dir.path.join("nested").join("settings.json");
        let store = JsonSettingsStore::new(&path);

        assert_eq!(store.load_settings().unwrap(), AppSettings::default());

        let mut custom = AppSettings {
            show_l0_badge: true,
            output_safety_mode: OutputSafetyMode::VoiceFirst,
            provider: ProviderConfig {
                primary_model: "gemini-2.5-pro".to_owned(),
                proxy_url: Some("http://127.0.0.1:7890".to_owned()),
                force_direct: true,
                ..ProviderConfig::default()
            },
            active_conversation_id: Some("conv-99".to_owned()),
            ..AppSettings::default()
        };

        store.save_settings(&custom).expect("save settings");
        assert_eq!(store.load_settings().unwrap(), custom);

        // Overwrite again atomically and verify no leftover `.settings.*.tmp` files exist.
        custom.show_l0_badge = false;
        store.save_settings(&custom).expect("overwrite settings");
        assert_eq!(store.load_settings().unwrap(), custom);

        let entries: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["settings.json".to_owned()]);
    }

    #[test]
    fn partial_and_forward_compat_json_defaults_missing_fields_and_ignores_unknown_keys() {
        let dir = TempDir::new("partial");
        let path = dir.path.join("settings.json");

        // Partial JSON with omitted nested fields and extra unknown key.
        fs::write(
            &path,
            r#"{
                "provider": { "primary_model": "gemini-4-pro" },
                "show_l0_badge": true,
                "future_experimental_flag": 42,
                "api_key": "must-be-ignored"
            }"#,
        )
        .unwrap();

        let store = JsonSettingsStore::new(&path);
        let loaded = store.load_settings().expect("load partial settings");
        let defaults = AppSettings::default();
        assert_eq!(loaded.provider.primary_model, "gemini-4-pro");
        assert_eq!(loaded.provider.lite_model, defaults.provider.lite_model);
        assert_eq!(loaded.provider.api_base_url, defaults.provider.api_base_url);
        assert!(loaded.show_l0_badge);
        assert_eq!(loaded.output_safety_mode, defaults.output_safety_mode);
        assert_eq!(loaded.quick_ask_shortcut, defaults.quick_ask_shortcut);
        assert_eq!(loaded.ptt_binding, defaults.ptt_binding);
        assert_eq!(loaded.voice, defaults.voice);
        assert_eq!(loaded.desktop, defaults.desktop);
        assert_eq!(loaded.persona, defaults.persona);

        // Partial `persona` object with BiDi/control chars normalizes cleanly and fills defaults.
        fs::write(
            &path,
            r#"{
                "persona": {
                    "companion_name": "  Mochi\u202E  ",
                    "user_nickname": "Lo",
                    "memory_enabled": false,
                    "future_persona_flag": true
                }
            }"#,
        )
        .unwrap();
        let persona_loaded = store.load_settings().expect("load partial persona settings");
        assert_eq!(persona_loaded.persona.companion_name, "Mochi");
        assert_eq!(persona_loaded.persona.user_nickname, "Lo");
        assert_eq!(persona_loaded.persona.persona_prompt, "");
        assert!(!persona_loaded.persona.memory_enabled);

        // Partial `desktop` object and hand-edited `"never"` fail-safe upgrade (`open_url` -> `Tainted`,
        // omitted `quit_app_approval` -> `Always`, hand-edited `"never"` `quit_app_approval` -> `Always`).
        fs::write(
            &path,
            r#"{
                "desktop": {
                    "open_app_approval": "always",
                    "open_url_approval": "never",
                    "unknown_desktop_field": 123
                }
            }"#,
        )
        .unwrap();
        let desktop_loaded = store.load_settings().expect("load desktop settings");
        assert_eq!(
            desktop_loaded.desktop.approval_mode,
            DesktopApprovalMode::Strict
        );
        assert_eq!(
            desktop_loaded.desktop.open_app_approval,
            ApprovalPolicy::Always
        );
        assert_eq!(
            desktop_loaded.desktop.open_url_approval,
            ApprovalPolicy::Tainted
        );
        assert_eq!(
            desktop_loaded.desktop.quit_app_approval,
            ApprovalPolicy::Always
        );

        fs::write(
            &path,
            r#"{
                "desktop": {
                    "approval_mode": "relaxed",
                    "open_url_approval": "always"
                }
            }"#,
        )
        .unwrap();
        let relaxed_loaded = store
            .load_settings()
            .expect("approval_mode=relaxed should deserialize cleanly");
        assert_eq!(
            relaxed_loaded.desktop.approval_mode,
            DesktopApprovalMode::Relaxed
        );
        assert_eq!(
            relaxed_loaded.desktop.open_url_approval,
            ApprovalPolicy::Always
        );

        fs::write(
            &path,
            r#"{
                "desktop": {
                    "quit_app_approval": "never"
                }
            }"#,
        )
        .unwrap();
        let quit_never_loaded = store
            .load_settings()
            .expect("hand-edited quit_app_approval=never should upgrade to Always");
        assert_eq!(
            quit_never_loaded.desktop.quit_app_approval,
            ApprovalPolicy::Always
        );

        // Partial `voice` object from an upgraded M1/M2 settings.json fills omitted voice fields.
        fs::write(
            &path,
            r#"{
                "voice": {
                    "tts_backend": "os_native",
                    "follow_up_window_ms": 8000,
                    "input_device_id": "BuiltInMic",
                    "unknown_voice_field": true
                }
            }"#,
        )
        .unwrap();
        let partial_voice = store.load_settings().expect("load partial voice settings");
        assert_eq!(partial_voice.voice.tts_backend, TtsBackendKind::OsNative);
        assert_eq!(partial_voice.voice.follow_up_window_ms, 8_000);
        assert_eq!(
            partial_voice.voice.input_device_id.as_deref(),
            Some("BuiltInMic")
        );
        assert_eq!(partial_voice.voice.stt_model, defaults.voice.stt_model);
        assert_eq!(partial_voice.voice.tts_model, defaults.voice.tts_model);
        assert_eq!(partial_voice.voice.tts_voice, defaults.voice.tts_voice);
        assert_eq!(
            partial_voice.voice.first_sentence_min_chars,
            defaults.voice.first_sentence_min_chars
        );
        assert_eq!(
            partial_voice.voice.speech_budget_chars,
            defaults.voice.speech_budget_chars
        );

        // Hand-edited out-of-range / overflow (`1e100`) / blank voice fields normalize safely.
        fs::write(
            &path,
            r#"{
                "voice": {
                    "stt_model": "   ",
                    "tts_model": "",
                    "tts_voice": "  ",
                    "input_device_id": "   ",
                    "follow_up_window_ms": 999999,
                    "near_field_rms_ratio": 1e100,
                    "first_sentence_min_chars": 24,
                    "speech_budget_chars": 8
                }
            }"#,
        )
        .unwrap();
        let normalized = store
            .load_settings()
            .expect("hand-edited out-of-range voice JSON should normalize cleanly");
        assert!(normalized.voice.validate().is_ok());
        assert_eq!(normalized.voice.stt_model, defaults.voice.stt_model);
        assert_eq!(normalized.voice.tts_model, defaults.voice.tts_model);
        assert_eq!(normalized.voice.tts_voice, defaults.voice.tts_voice);
        assert_eq!(normalized.voice.input_device_id, None);
        assert_eq!(
            normalized.voice.follow_up_window_ms,
            furifuri_core::MAX_FOLLOW_UP_WINDOW_MS
        );
        assert!(
            (normalized.voice.near_field_rms_ratio - defaults.voice.near_field_rms_ratio).abs()
                < f32::EPSILON
        );
        assert_eq!(normalized.voice.first_sentence_min_chars, 24);
        assert_eq!(normalized.voice.speech_budget_chars, 24);
        assert_eq!(
            normalized.voice.voice_transport_mode,
            VoiceTransportMode::Cascade
        );
        assert_eq!(normalized.voice.live_model, defaults.voice.live_model);
        assert_eq!(
            normalized.voice.live_idle_sleep_secs,
            defaults.voice.live_idle_sleep_secs
        );
        assert_eq!(
            normalized.voice.live_hands_free_silence_secs,
            defaults.voice.live_hands_free_silence_secs
        );

        // Live voice settings clamp out-of-range sleep / silence timeouts and replace blank model.
        fs::write(
            &path,
            r#"{
                "voice": {
                    "voice_transport_mode": "live",
                    "live_model": "   ",
                    "live_idle_sleep_secs": 9999,
                    "live_hands_free_silence_secs": 1
                }
            }"#,
        )
        .unwrap();
        let live_clamped = store.load_settings().expect("load clamped live voice settings");
        assert!(live_clamped.voice.validate().is_ok());
        assert_eq!(
            live_clamped.voice.voice_transport_mode,
            VoiceTransportMode::Live
        );
        assert_eq!(live_clamped.voice.live_model, furifuri_core::DEFAULT_LIVE_MODEL);
        assert_eq!(
            live_clamped.voice.live_idle_sleep_secs,
            furifuri_core::MAX_LIVE_IDLE_SLEEP_SECS
        );
        assert_eq!(
            live_clamped.voice.live_hands_free_silence_secs,
            furifuri_core::MIN_LIVE_HANDS_FREE_SILENCE_SECS
        );

        // Empty JSON object `{}` resolves cleanly to full defaults.
        fs::write(&path, "{}").unwrap();
        assert_eq!(store.load_settings().unwrap(), defaults);
    }

    #[test]
    fn corrupted_or_wrong_type_json_returns_serialization_error() {
        let dir = TempDir::new("corrupted");
        let path = dir.path.join("settings.json");
        let store = JsonSettingsStore::new(&path);

        fs::write(&path, "{ not valid json").unwrap();
        assert!(matches!(
            store.load_settings(),
            Err(StorageError::Serialization(_))
        ));

        fs::write(&path, "").unwrap();
        assert!(matches!(
            store.load_settings(),
            Err(StorageError::Serialization(_))
        ));

        fs::write(&path, r#"{"show_l0_badge": "not-a-boolean"}"#).unwrap();
        assert!(matches!(
            store.load_settings(),
            Err(StorageError::Serialization(_))
        ));
    }

    #[test]
    fn is_transient_rename_error_covers_permission_denied_and_windows_sharing_lock_codes() {
        // PermissionDenied is always transient on every platform.
        assert!(is_transient_rename_error(
            io::ErrorKind::PermissionDenied,
            None,
            false
        ));
        assert!(is_transient_rename_error(
            io::ErrorKind::PermissionDenied,
            Some(5),
            true
        ));

        // Windows ERROR_SHARING_VIOLATION (32) & ERROR_LOCK_VIOLATION (33) are transient on Windows.
        assert!(is_transient_rename_error(
            io::ErrorKind::Other,
            Some(WINDOWS_ERROR_SHARING_VIOLATION),
            true
        ));
        assert!(is_transient_rename_error(
            io::ErrorKind::Other,
            Some(WINDOWS_ERROR_LOCK_VIOLATION),
            true
        ));

        // POSIX does not treat raw OS errors 32/33 as Windows sharing/lock violations.
        assert!(!is_transient_rename_error(
            io::ErrorKind::BrokenPipe,
            Some(WINDOWS_ERROR_SHARING_VIOLATION),
            false
        ));
        assert!(!is_transient_rename_error(
            io::ErrorKind::Other,
            Some(WINDOWS_ERROR_LOCK_VIOLATION),
            false
        ));

        // Unrelated errors are never transient on any platform.
        assert!(!is_transient_rename_error(
            io::ErrorKind::NotFound,
            Some(2),
            true
        ));
        assert!(!is_transient_rename_error(
            io::ErrorKind::AlreadyExists,
            Some(183),
            true
        ));
        assert!(!is_transient_rename_error(
            io::ErrorKind::Other,
            Some(34),
            true
        ));
    }

    #[test]
    fn retry_transient_rename_retries_permission_denied_and_windows_32_33_and_stops_on_other_errors()
    {
        // Succeeds on the 4th attempt (initial + 3 retries) for PermissionDenied.
        let mut attempts = 0usize;
        retry_transient_rename(
            || {
                attempts += 1;
                if attempts <= 3 {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "av lock"))
                } else {
                    Ok(())
                }
            },
            &[0, 0, 0],
            false,
        )
        .expect("should succeed on 3rd retry");
        assert_eq!(attempts, 4);

        // Windows ERROR_SHARING_VIOLATION (32) & ERROR_LOCK_VIOLATION (33) retry up to 3 times.
        let mut win_attempts = 0usize;
        retry_transient_rename(
            || {
                win_attempts += 1;
                match win_attempts {
                    1 => Err(io::Error::from_raw_os_error(WINDOWS_ERROR_SHARING_VIOLATION)),
                    2 => Err(io::Error::from_raw_os_error(WINDOWS_ERROR_LOCK_VIOLATION)),
                    3 => Err(io::Error::from_raw_os_error(WINDOWS_ERROR_SHARING_VIOLATION)),
                    _ => Ok(()),
                }
            },
            &[0, 0, 0],
            true,
        )
        .expect("should succeed after Windows sharing/lock retries");
        assert_eq!(win_attempts, 4);

        // On non-Windows, raw error 32/33 does NOT retry.
        let mut posix_32_attempts = 0usize;
        let err = retry_transient_rename(
            || {
                posix_32_attempts += 1;
                Err(io::Error::from_raw_os_error(WINDOWS_ERROR_SHARING_VIOLATION))
            },
            &[0, 0, 0],
            false,
        )
        .expect_err("non-Windows must not retry raw errno 32");
        assert_eq!(err.raw_os_error(), Some(WINDOWS_ERROR_SHARING_VIOLATION));
        assert_eq!(posix_32_attempts, 1);

        // Fails after exhausting all 3 retries.
        let mut attempts_fail = 0usize;
        let err = retry_transient_rename(
            || {
                attempts_fail += 1;
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "locked"))
            },
            &[0, 0, 0],
            true,
        )
        .expect_err("should fail after 3 retries");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(attempts_fail, 4);

        // Non-transient error does not retry.
        let mut attempts_other = 0usize;
        let err = retry_transient_rename(
            || {
                attempts_other += 1;
                Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
            },
            &[0, 0, 0],
            true,
        )
        .expect_err("should fail immediately on NotFound");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(attempts_other, 1);
    }

    #[test]
    fn m4_polish_4_legacy_settings_without_status_hints_enabled_defaults_true_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!(
            "furifuri-settings-status-hints-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");

        // Legacy JSON missing `voice.status_hints_enabled`.
        let legacy_json = r#"{
            "voice": {
                "stt_model": "gemini-transcribe-live-1",
                "tts_model": "gemini-3.8-flash-lite-tts",
                "tts_voice": "Kore",
                "tts_backend": "gemini",
                "hotwords_enabled": true
            }
        }"#;
        std::fs::write(&path, legacy_json).unwrap();

        let store = JsonSettingsStore::new(path);
        let loaded = store.load_settings().unwrap();
        assert!(
            loaded.voice.status_hints_enabled,
            "legacy settings.json omitting status_hints_enabled must default to true"
        );

        let mut updated = loaded;
        updated.voice.status_hints_enabled = false;
        store.save_settings(&updated).unwrap();
        let reloaded = store.load_settings().unwrap();
        assert!(!reloaded.voice.status_hints_enabled);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
