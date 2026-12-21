//! Voice pipeline adapters bridging `furifuri-voice` traits to `furifuri-audio` and
//! `furifuri-agent`, sensitivity-filtered hotword construction, and debug/test mock sinks.

use std::future::Future;
use std::pin::Pin;
#[cfg(debug_assertions)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use furifuri_agent::{AgentError, AgentRuntime};
use furifuri_audio::{AudioEngine, AudioError};
#[cfg(debug_assertions)]
use furifuri_core::AudioTransport;
use furifuri_core::{
    AppSettings, ForegroundContext, MediaActivity, SecretKey, SecretStore, SensitivityLevel,
    TtsBackendKind, TurnFailureKind,
};
use furifuri_voice::error::VoiceError;
use furifuri_voice::gemini_tts::GeminiTtsProvider;
use furifuri_voice::mock::MockTtsProvider;
use furifuri_voice::os_tts::OsNativeTtsProvider;
use furifuri_voice::traits::{
    MediaActivityProbe, PlaybackSink, TailSummarizer, TtsProvider, TtsStreamSession,
};
use furifuri_voice::types::{
    HotwordSet, PlaybackCursor, TailSummaryRequest, TtsOutputRouting, TtsSessionConfig,
};
use tokio_util::sync::CancellationToken;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Default TTL for [`CachedAudioMediaProbe`] to avoid per-frame CoreAudio/WASAPI IPC enumeration.
pub(crate) const MEDIA_PROBE_CACHE_TTL: Duration = Duration::from_millis(300);

/// Maximum hotword count included in a single [`HotwordSet`].
const MAX_HOTWORD_TERMS: usize = 64;

// ============================================================================
// Production Adapters
// ============================================================================

/// [`PlaybackSink`] backed by [`AudioEngine`]'s lock-free ring buffer and consumer cursor.
pub(crate) struct AudioPlaybackSink {
    audio: Arc<AudioEngine>,
}

impl AudioPlaybackSink {
    pub(crate) fn new(audio: Arc<AudioEngine>) -> Self {
        Self { audio }
    }
}

fn map_audio_error_to_voice(err: AudioError) -> VoiceError {
    match err {
        AudioError::PlaybackCancelled => VoiceError::Cancelled,
        AudioError::NoOutputDevice | AudioError::DeviceNotFound(_) => {
            VoiceError::NoVoice(err.to_string())
        }
        AudioError::InvalidConfig(msg) => VoiceError::InvalidConfig(msg),
        other => VoiceError::Internal(other.to_string()),
    }
}

impl PlaybackSink for AudioPlaybackSink {
    fn push_segment_pcm<'a>(
        &'a self,
        segment_id: &'a str,
        epoch: u64,
        samples: &'a [f32],
        sample_rate_hz: u32,
        channels: u16,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), VoiceError>> {
        let audio = Arc::clone(&self.audio);
        let seg_id = segment_id.to_owned();
        let samples_owned = samples.to_vec();

        Box::pin(async move {
            if samples_owned.is_empty() {
                return Ok(());
            }
            if cancel.is_cancelled() || audio.playback_epoch() != epoch {
                return Err(VoiceError::Cancelled);
            }

            let cancel_flag = Arc::new(AtomicBool::new(false));
            let cancel_flag_worker = Arc::clone(&cancel_flag);

            let mut handle = tokio::task::spawn_blocking(move || {
                audio.push_segment_pcm_blocking(
                    seg_id,
                    epoch,
                    &samples_owned,
                    sample_rate_hz,
                    channels,
                    &cancel_flag_worker,
                )
            });

            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    cancel_flag.store(true, Ordering::Release);
                    Err(VoiceError::Cancelled)
                }
                join_res = &mut handle => {
                    match join_res {
                        Ok(Ok(_written)) => Ok(()),
                        Ok(Err(err)) => Err(map_audio_error_to_voice(err)),
                        Err(err) => Err(VoiceError::Internal(format!(
                            "audio playback worker failed: {err}"
                        ))),
                    }
                }
            }
        })
    }

    fn clear_playback(&self) -> Result<u64, VoiceError> {
        let _ = self.audio.clear_playback();
        Ok(self.audio.playback_epoch())
    }

    fn playback_cursor(&self) -> PlaybackCursor {
        let cursor = self.audio.playback_cursor();
        PlaybackCursor {
            segment_id: cursor.segment_id,
            epoch: cursor.epoch,
            played_ms: cursor.played_ms,
            is_playing: cursor.is_playing,
        }
    }
}

/// [`MediaActivityProbe`] caching `AudioEngine::probe_external_media()` for `300ms` so 100Hz
/// capture frames and 33Hz cursor sync never trigger per-frame OS audio session IPC enumeration.
pub(crate) struct CachedAudioMediaProbe {
    audio: Arc<AudioEngine>,
    ttl: Duration,
    cache: Mutex<Option<(Instant, MediaActivity)>>,
}

impl CachedAudioMediaProbe {
    pub(crate) fn new(audio: Arc<AudioEngine>) -> Self {
        Self::with_ttl(audio, MEDIA_PROBE_CACHE_TTL)
    }

    pub(crate) fn with_ttl(audio: Arc<AudioEngine>, ttl: Duration) -> Self {
        Self {
            audio,
            ttl,
            cache: Mutex::new(None),
        }
    }
}

impl MediaActivityProbe for CachedAudioMediaProbe {
    fn probe(&self) -> MediaActivity {
        let now = Instant::now();
        {
            let guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((cached_at, activity)) = *guard
                && now.saturating_duration_since(cached_at) < self.ttl
            {
                return activity;
            }
        }

        // Probe outside the cache lock so concurrent readers never stall on OS IPC.
        let fresh = self.audio.probe_external_media();
        let mut guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        *guard = Some((Instant::now(), fresh));
        fresh
    }
}

/// [`TailSummarizer`] delegating Progressive Tail Handoff to `AgentRuntime::summarize_tail`
/// (which automatically uses `settings.provider.lite_model`, API key, and proxy configuration).
pub(crate) struct AgentTailSummarizer {
    runtime: AgentRuntime,
}

impl AgentTailSummarizer {
    pub(crate) fn new(runtime: AgentRuntime) -> Self {
        Self { runtime }
    }
}

fn map_agent_error_to_voice(err: AgentError) -> VoiceError {
    match err {
        AgentError::Cancelled => VoiceError::Cancelled,
        AgentError::InvalidProxy(msg) => VoiceError::InvalidConfig(msg),
        AgentError::Provider { kind, message } => match kind {
            TurnFailureKind::AuthError => VoiceError::AuthError(message),
            TurnFailureKind::NetworkError => VoiceError::NetworkError(message),
            TurnFailureKind::Retryable { retry_after_ms } => VoiceError::Retryable {
                message,
                retry_after_ms,
            },
            TurnFailureKind::Cancelled => VoiceError::Cancelled,
            _ => VoiceError::Internal(message),
        },
        other => VoiceError::Internal(other.to_string()),
    }
}

impl TailSummarizer for AgentTailSummarizer {
    fn summarize_tail(
        &self,
        request: TailSummaryRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<String, VoiceError>> {
        let runtime = self.runtime.clone();
        Box::pin(async move {
            runtime
                .summarize_tail(
                    &request.already_spoken_text,
                    &request.remaining_text,
                    request.budget_chars,
                    cancel,
                )
                .await
                .map_err(map_agent_error_to_voice)
        })
    }
}

#[inline]
fn encode_tts_backend(backend: TtsBackendKind) -> u8 {
    match backend {
        TtsBackendKind::Gemini => 0,
        TtsBackendKind::OsNative => 1,
        TtsBackendKind::Mock => 2,
    }
}

#[inline]
fn decode_tts_backend(raw: u8) -> TtsBackendKind {
    match raw {
        1 => TtsBackendKind::OsNative,
        2 => TtsBackendKind::Mock,
        _ => TtsBackendKind::Gemini,
    }
}

/// Runtime-switchable primary [`TtsProvider`] following `VoiceSettings.tts_backend` without
/// needing to rebuild [`furifuri_voice::orchestrator::VoiceOrchestrator`].
pub(crate) struct DynamicTtsProvider {
    backend: AtomicU8,
    gemini: GeminiTtsProvider,
    os_native: OsNativeTtsProvider,
    mock: MockTtsProvider,
}

impl DynamicTtsProvider {
    pub(crate) fn new(initial: TtsBackendKind) -> Self {
        Self {
            backend: AtomicU8::new(encode_tts_backend(initial)),
            gemini: GeminiTtsProvider::new(),
            os_native: OsNativeTtsProvider::new(),
            mock: MockTtsProvider::new(),
        }
    }

    pub(crate) fn set_backend(&self, backend: TtsBackendKind) {
        self.backend
            .store(encode_tts_backend(backend), Ordering::Release);
    }

    pub(crate) fn current_backend(&self) -> TtsBackendKind {
        decode_tts_backend(self.backend.load(Ordering::Acquire))
    }
}

impl TtsProvider for DynamicTtsProvider {
    fn provider_id(&self) -> &str {
        match self.current_backend() {
            TtsBackendKind::Gemini => self.gemini.provider_id(),
            TtsBackendKind::OsNative => self.os_native.provider_id(),
            TtsBackendKind::Mock => self.mock.provider_id(),
        }
    }

    fn output_routing(&self) -> TtsOutputRouting {
        match self.current_backend() {
            TtsBackendKind::Gemini => self.gemini.output_routing(),
            TtsBackendKind::OsNative => self.os_native.output_routing(),
            TtsBackendKind::Mock => self.mock.output_routing(),
        }
    }

    fn open_session(
        &self,
        config: TtsSessionConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn TtsStreamSession>, VoiceError>> {
        match self.current_backend() {
            TtsBackendKind::Gemini => self.gemini.open_session(config, cancel),
            TtsBackendKind::OsNative => self.os_native.open_session(config, cancel),
            TtsBackendKind::Mock => self.mock.open_session(config, cancel),
        }
    }
}

// ============================================================================
// Secret Extraction (API Key + Proxy URL / Env Credentials)
// ============================================================================

const PROXY_ENV_VARS: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn push_unique_secret(out: &mut Vec<String>, candidate: &str) {
    let trimmed = candidate.trim();
    if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
        out.push(trimmed.to_owned());
    }
}

/// Extracts credential substrings (`user`, `pass`, `user:pass`, percent-decoded variants,
/// and the credential-bearing URL itself) from a proxy URL.
///
/// Credential-less proxy URLs (e.g. `http://127.0.0.1:7897`) contribute zero entries so they
/// never pollute secret redaction or hotword filtering.
pub(crate) fn extract_proxy_url_credentials(raw_url: &str, out: &mut Vec<String>) {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return;
    }
    let after_scheme = match trimmed.find("://") {
        Some(idx) => &trimmed[idx + 3..],
        None => trimmed,
    };
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let Some(at_pos) = authority.rfind('@') else {
        return;
    };
    let userinfo = &authority[..at_pos];
    if userinfo.is_empty() {
        return;
    }

    push_unique_secret(out, trimmed);
    push_unique_secret(out, userinfo);
    let decoded_info = percent_decode_lossy(userinfo);
    push_unique_secret(out, &decoded_info);

    if let Some((user, pass)) = userinfo.split_once(':') {
        if !user.is_empty() {
            push_unique_secret(out, user);
            push_unique_secret(out, &percent_decode_lossy(user));
        }
        if !pass.is_empty() {
            push_unique_secret(out, pass);
            push_unique_secret(out, &percent_decode_lossy(pass));
        }
    }
}

/// Collects all active host secrets (provider API key + proxy credentials from settings and,
/// unless `force_direct` is enabled, standard proxy environment variables).
pub(crate) fn collect_host_secrets_with_env(
    settings: &AppSettings,
    secrets: &dyn SecretStore,
    mut env_lookup: impl FnMut(&str) -> Option<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(Some(key)) = secrets.get_secret(SecretKey::GeminiApiKey) {
        push_unique_secret(&mut out, &key);
    }
    if let Some(proxy_url) = settings.provider.proxy_url.as_deref() {
        extract_proxy_url_credentials(proxy_url, &mut out);
    }
    if !settings.provider.force_direct {
        for var in PROXY_ENV_VARS {
            if let Some(val) = env_lookup(var) {
                extract_proxy_url_credentials(&val, &mut out);
            }
        }
    }
    out
}

/// Collects all active host secrets using the process environment for proxy variables.
pub(crate) fn collect_host_secrets(settings: &AppSettings, secrets: &dyn SecretStore) -> Vec<String> {
    collect_host_secrets_with_env(settings, secrets, |var| std::env::var(var).ok())
}

// ============================================================================
// Sensitivity-Filtered HotwordSet Builder
// ============================================================================

const SENSITIVE_CONTEXT_KEYWORDS: &[&str] = &[
    "1password",
    "bitwarden",
    "keepass",
    "lastpass",
    "keychain",
    "password",
    "passcode",
    "secret",
    "token",
    "apikey",
    "api_key",
    "api-key",
    "bearer",
    "private key",
    "incognito",
    "inprivate",
    "wallet",
    "otp",
    "2fa",
    "bank",
    "credential",
    "密码",
    "钥匙串",
    "无痕",
    "银行",
    "验证码",
    "密钥",
];

const SECRET_PREFIXES: &[&str] = &[
    "aiza",
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "xoxb-",
    "xoxp-",
    "akia",
    "asia",
    "eyj",
];

fn contains_sensitive_keyword(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    SENSITIVE_CONTEXT_KEYWORDS
        .iter()
        .any(|kw| lower.contains(kw))
}

fn has_long_digit_run(text: &str) -> bool {
    let mut run = 0usize;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            run += 1;
            if run >= 6 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

fn looks_like_high_entropy_secret(token: &str) -> bool {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if SECRET_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    if trimmed.contains("://") || trimmed.contains('@') {
        return true;
    }
    if has_long_digit_run(trimmed) {
        return true;
    }
    // Reject long opaque ASCII tokens with mixed digits/letters/symbols (API keys, hashes, JWTs).
    if trimmed.len() >= 18 && trimmed.is_ascii() && !trimmed.contains(char::is_whitespace) {
        let has_upper = trimmed.bytes().any(|b| b.is_ascii_uppercase());
        let has_lower = trimmed.bytes().any(|b| b.is_ascii_lowercase());
        let has_digit = trimmed.bytes().any(|b| b.is_ascii_digit());
        let has_punct = trimmed.bytes().any(|b| matches!(b, b'-' | b'_' | b'.' | b'/' | b'+' | b'='));
        let classes = usize::from(has_upper)
            + usize::from(has_lower)
            + usize::from(has_digit)
            + usize::from(has_punct);
        if classes >= 3 {
            return true;
        }
    }
    false
}

fn is_safe_hotword_term(term: &str, active_secrets: &[&str]) -> bool {
    let trimmed = term.trim();
    let char_len = trimmed.chars().count();
    if !(2..=48).contains(&char_len) {
        return false;
    }
    let trimmed_lower = trimmed.to_ascii_lowercase();
    for secret in active_secrets {
        let s = secret.trim();
        if s.is_empty() {
            continue;
        }
        let secret_lower = s.to_ascii_lowercase();
        if trimmed_lower.contains(&secret_lower) {
            return false;
        }
        // Only apply reverse-substring matching for >= 6-char candidates so short legitimate
        // technical terms ("AI", "UI", "Go") are never falsely rejected by an API key prefix.
        if char_len >= 6 && secret_lower.contains(&trimmed_lower) {
            return false;
        }
    }
    if contains_sensitive_keyword(trimmed) {
        return false;
    }
    if looks_like_high_entropy_secret(trimmed) {
        return false;
    }
    true
}

/// Builds an immutable, sensitivity-filtered [`HotwordSet`] safe for cloud ASR bias.
///
/// Never leaks API keys, proxy credentials, high-entropy tokens, OTP/account numbers, or
/// terms extracted from sensitive windows (password managers, keychains, private browsing).
pub(crate) fn build_filtered_hotword_set(
    enabled: bool,
    conversation_title: Option<&str>,
    foreground: Option<&ForegroundContext>,
    extra_terms: &[String],
    active_secrets: &[&str],
) -> HotwordSet {
    if !enabled {
        return HotwordSet::new(Vec::new(), SensitivityLevel::Normal, true);
    }

    let mut terms: Vec<String> = Vec::new();
    let mut push_if_safe = |candidate: &str| {
        if terms.len() >= MAX_HOTWORD_TERMS {
            return;
        }
        let cleaned = candidate
            .trim()
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_' && c != ' ');
        if is_safe_hotword_term(cleaned, active_secrets)
            && !terms.iter().any(|existing| existing.eq_ignore_ascii_case(cleaned))
        {
            terms.push(cleaned.to_owned());
        }
    };

    // Baseline product identity hotword.
    push_if_safe("Furifuri");

    if let Some(title) = conversation_title {
        let trimmed = title.trim();
        if !trimmed.is_empty()
            && !trimmed.eq_ignore_ascii_case("New Chat")
            && !contains_sensitive_keyword(trimmed)
        {
            for token in trimmed.split(|c: char| c.is_whitespace() || matches!(c, '|' | '/' | ':' | '—' | '·')) {
                push_if_safe(token);
            }
        }
    }

    if let Some(fg) = foreground {
        let app_sensitive = contains_sensitive_keyword(&fg.app_name);
        let title_sensitive = contains_sensitive_keyword(&fg.window_title);
        if !app_sensitive && !title_sensitive {
            push_if_safe(&fg.app_name);
            for token in fg
                .window_title
                .split(|c: char| c.is_whitespace() || matches!(c, '|' | '/' | ':' | '—' | '·'))
            {
                push_if_safe(token);
            }
        }
    }

    for extra in extra_terms {
        push_if_safe(extra);
    }

    HotwordSet::new(terms, SensitivityLevel::Normal, true)
}

// ============================================================================
// Debug / Test Voice Runtime Adapters
// ============================================================================

/// Mock audio endpoint transport record used by `VoiceBridge::list_audio_transports()` in test mode.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MockAudioTransportEntry {
    pub device_id: String,
    pub name: String,
    pub kind: String,
    pub transport: AudioTransport,
    pub is_default: bool,
}

/// Controllable offline [`PlaybackSink`] for headless E2E voice testing.
///
/// - When `auto_finish == true`: behaves like an immediately-draining sink so TTS completes
///   promptly and opens Follow-up deterministically.
/// - When `auto_finish == false`: holds playback in `is_playing == true` with conservative
///   in-progress `played_ms` until either `clear_playback()` (barge-in / `stop_speech()`) or
///   [`Self::finish_playback`] (`VoiceBridge.finishTestVoicePlayback()`) is called.
#[cfg(debug_assertions)]
pub(crate) struct ControllablePlaybackSink {
    epoch: AtomicU64,
    auto_finish: AtomicBool,
    state: Mutex<ControllablePlaybackState>,
}

#[cfg(debug_assertions)]
#[derive(Default)]
struct ControllablePlaybackState {
    cursor: PlaybackCursor,
    segment_durations_ms: Vec<(String, u64)>,
    total_pushed_samples: usize,
}

#[cfg(debug_assertions)]
impl ControllablePlaybackSink {
    pub(crate) fn new(auto_finish: bool) -> Self {
        Self {
            epoch: AtomicU64::new(0),
            auto_finish: AtomicBool::new(auto_finish),
            state: Mutex::new(ControllablePlaybackState::default()),
        }
    }

    pub(crate) fn finish_playback(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((last_seg, last_ms)) = guard.segment_durations_ms.last().cloned() {
            guard.cursor.segment_id = Some(last_seg);
            guard.cursor.played_ms = last_ms;
        }
        guard.cursor.is_playing = false;
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn total_pushed_samples(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .total_pushed_samples
    }
}

#[cfg(debug_assertions)]
impl PlaybackSink for ControllablePlaybackSink {
    fn push_segment_pcm<'a>(
        &'a self,
        segment_id: &'a str,
        epoch: u64,
        samples: &'a [f32],
        sample_rate_hz: u32,
        channels: u16,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), VoiceError>> {
        let seg_id = segment_id.to_owned();
        let sample_count = samples.len();

        Box::pin(async move {
            if sample_count == 0 {
                return Ok(());
            }
            if cancel.is_cancelled() || self.epoch.load(Ordering::Acquire) != epoch {
                return Err(VoiceError::Cancelled);
            }

            let denom = u64::from(sample_rate_hz.max(1)) * u64::from(channels.max(1));
            let delta_ms = ((sample_count as u64).saturating_mul(1_000) / denom).max(1);

            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if cancel.is_cancelled() || self.epoch.load(Ordering::Acquire) != epoch {
                return Err(VoiceError::Cancelled);
            }

            guard.total_pushed_samples = guard.total_pushed_samples.saturating_add(sample_count);
            if let Some(existing) = guard
                .segment_durations_ms
                .iter_mut()
                .find(|(id, _)| id == &seg_id)
            {
                existing.1 = existing.1.saturating_add(delta_ms);
            } else {
                guard.segment_durations_ms.push((seg_id.clone(), delta_ms));
            }

            let auto_finish = self.auto_finish.load(Ordering::Acquire);
            guard.cursor.epoch = epoch;
            guard.cursor.is_playing = true;

            if auto_finish {
                let seg_total = guard
                    .segment_durations_ms
                    .iter()
                    .find(|(id, _)| id == &seg_id)
                    .map(|(_, ms)| *ms)
                    .unwrap_or(delta_ms);
                guard.cursor.segment_id = Some(seg_id);
                guard.cursor.played_ms = seg_total;
            } else {
                // Keep playback active and visibly in-progress so captions stay shown and
                // mid-speech barge-in computes a non-empty conservative truncation offset.
                let count = guard.segment_durations_ms.len();
                if count == 1 {
                    let (first_id, first_ms) = guard.segment_durations_ms[0].clone();
                    guard.cursor.segment_id = Some(first_id);
                    guard.cursor.played_ms = (first_ms * 3 / 4).max(1).min(first_ms.saturating_sub(1).max(1));
                } else {
                    // Advance onto the 2nd segment at 1ms so segment 0 is reliably completed
                    // while remaining segments remain unplayed until `finish_playback()`.
                    let (second_id, _) = guard.segment_durations_ms[1].clone();
                    guard.cursor.segment_id = Some(second_id);
                    guard.cursor.played_ms = 1;
                }
            }

            Ok(())
        })
    }

    fn clear_playback(&self) -> Result<u64, VoiceError> {
        let new_epoch = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.segment_durations_ms.clear();
        guard.cursor = PlaybackCursor {
            segment_id: None,
            epoch: new_epoch,
            played_ms: 0,
            is_playing: false,
        };
        Ok(new_epoch)
    }

    fn playback_cursor(&self) -> PlaybackCursor {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cursor
            .clone()
    }
}

/// Deterministic offline [`TailSummarizer`] for mock/test voice sessions (never consumes
/// `MockLlmProvider` turn scripts).
#[cfg(debug_assertions)]
#[derive(Debug, Clone)]
pub(crate) struct MockTailSummarizer {
    summary: String,
}

#[cfg(debug_assertions)]
impl Default for MockTailSummarizer {
    fn default() -> Self {
        Self {
            summary: "其余完整细节已在文字面板中展示。".to_owned(),
        }
    }
}

#[cfg(debug_assertions)]
impl TailSummarizer for MockTailSummarizer {
    fn summarize_tail(
        &self,
        request: TailSummaryRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<String, VoiceError>> {
        let summary = self.summary.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            if request.budget_chars == 0 {
                return Ok(String::new());
            }
            Ok(summary.chars().take(request.budget_chars).collect())
        })
    }
}

/// Static deterministic [`MediaActivityProbe`] for headless tests.
#[cfg(debug_assertions)]
pub(crate) struct StaticMediaProbe {
    activity: Mutex<MediaActivity>,
}

#[cfg(debug_assertions)]
impl StaticMediaProbe {
    pub(crate) fn new(activity: MediaActivity) -> Self {
        Self {
            activity: Mutex::new(activity),
        }
    }
}

#[cfg(debug_assertions)]
impl MediaActivityProbe for StaticMediaProbe {
    fn probe(&self) -> MediaActivity {
        *self.activity.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Wrapper around [`MockTtsProvider`] reporting a custom `provider_id` (e.g. `"os-native-tts"`)
/// so automatic fallback tests verify `tts_backend == "os_native"` deterministically offline.
#[cfg(debug_assertions)]
pub(crate) struct NamedMockTtsProvider {
    provider_id: &'static str,
    inner: MockTtsProvider,
}

#[cfg(debug_assertions)]
impl NamedMockTtsProvider {
    pub(crate) fn new(provider_id: &'static str, inner: MockTtsProvider) -> Self {
        Self { provider_id, inner }
    }
}

#[cfg(debug_assertions)]
impl TtsProvider for NamedMockTtsProvider {
    fn provider_id(&self) -> &str {
        self.provider_id
    }

    fn output_routing(&self) -> TtsOutputRouting {
        self.inner.output_routing()
    }

    fn open_session(
        &self,
        config: TtsSessionConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn TtsStreamSession>, VoiceError>> {
        self.inner.open_session(config, cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_audio_media_probe_caches_within_ttl_and_refreshes_after_expiry() {
        let engine = Arc::new(AudioEngine::with_no_devices_for_test());
        engine.set_mock_media_activity(Some(MediaActivity::Inactive));

        let probe = CachedAudioMediaProbe::with_ttl(Arc::clone(&engine), Duration::from_millis(40));
        assert_eq!(probe.probe(), MediaActivity::Inactive);

        // Mutating underlying engine within TTL still serves cached value (no IPC hit).
        engine.set_mock_media_activity(Some(MediaActivity::Active));
        assert_eq!(probe.probe(), MediaActivity::Inactive);

        // After TTL expires, probe refreshes cleanly.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(probe.probe(), MediaActivity::Active);
    }

    #[test]
    fn hotword_builder_filters_secrets_high_entropy_tokens_and_sensitive_windows() {
        let disabled = build_filtered_hotword_set(
            false,
            Some("Rust Architecture"),
            None,
            &["Cargo".into()],
            &[],
        );
        assert!(disabled.is_empty());
        assert!(disabled.sensitivity_filtered);

        let api_key = "AIzaSyD-987654321AbCdEfGhIjKLMN";
        let sensitive_fg = ForegroundContext {
            app_name: "1Password".to_owned(),
            window_title: "Vault - Bank Passwords".to_owned(),
            handle_token: "tok-1".to_owned(),
        };
        let hw = build_filtered_hotword_set(
            true,
            Some("Debug AIzaSyD-987654321AbCdEfGhIjKLMN Rust"),
            Some(&sensitive_fg),
            &[
                "sonora".to_owned(),
                "sk-live-secret-999999999".to_owned(),
                "123456".to_owned(),
                "user@example.com".to_owned(),
                "https://user:pass@proxy.local:8080".to_owned(),
                "AbCdEfGhIj1234567890_XyZ".to_owned(),
                "my_password_field".to_owned(),
                "CoreAudio".to_owned(),
            ],
            &[api_key],
        );

        assert!(hw.sensitivity_filtered);
        assert_eq!(hw.max_sensitivity, SensitivityLevel::Normal);
        assert!(hw.terms().iter().any(|t| t == "Furifuri"));
        assert!(hw.terms().iter().any(|t| t == "sonora"));
        assert!(hw.terms().iter().any(|t| t == "CoreAudio"));
        assert!(hw.terms().iter().any(|t| t == "Rust"));

        // Verify zero leakage of secrets, OTPs, emails, URLs, or 1Password terms.
        for forbidden in [
            "AIza",
            "987654321",
            "sk-live",
            "123456",
            "1Password",
            "Vault",
            "Bank",
            "password",
            "example.com",
            "proxy.local",
            "AbCdEfGhIj",
        ] {
            assert!(
                !hw.terms()
                    .iter()
                    .any(|t| t.to_ascii_lowercase().contains(&forbidden.to_ascii_lowercase())),
                "forbidden sensitive token `{forbidden}` leaked into hotwords: {:?}",
                hw.terms()
            );
        }
    }

    #[test]
    fn audio_playback_sink_handles_empty_samples_and_stale_epoch_cancellation() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let engine = Arc::new(AudioEngine::with_no_devices_for_test());
            let sink = AudioPlaybackSink::new(Arc::clone(&engine));

            let initial_epoch = sink.playback_cursor().epoch;
            // Empty samples must succeed immediately without touching output devices.
            sink.push_segment_pcm("seg-1", initial_epoch, &[], 24_000, 1, CancellationToken::new())
                .await
                .unwrap();

            // Advance epoch via clear_playback -> stale epoch maps to VoiceError::Cancelled.
            let next_epoch = sink.clear_playback().unwrap();
            assert!(next_epoch > initial_epoch);
            let err = sink
                .push_segment_pcm(
                    "seg-1",
                    initial_epoch,
                    &[0.1, 0.2],
                    24_000,
                    1,
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert_eq!(err, VoiceError::Cancelled);

            // Pre-cancelled token maps directly to VoiceError::Cancelled.
            let cancel = CancellationToken::new();
            cancel.cancel();
            let err2 = sink
                .push_segment_pcm("seg-2", next_epoch, &[0.1, 0.2], 24_000, 1, cancel)
                .await
                .unwrap_err();
            assert_eq!(err2, VoiceError::Cancelled);
        });
    }

    #[test]
    fn r3_proxy_secret_extraction_and_short_hotword_preservation() {
        use furifuri_agent::redact_secrets;
        use furifuri_storage::InMemorySecretStore;

        let secrets = InMemorySecretStore::new();
        secrets
            .set_secret(SecretKey::GeminiApiKey, "AIzaSyD-RealApiKey9999")
            .unwrap();

        // 1. Credential-less proxy URL contributes zero entries.
        let mut plain_settings = AppSettings::default();
        plain_settings.provider.proxy_url = Some("http://127.0.0.1:7897".to_owned());
        plain_settings.provider.force_direct = true;
        let plain_secrets = collect_host_secrets_with_env(&plain_settings, &secrets, |_| None);
        assert_eq!(plain_secrets, vec!["AIzaSyD-RealApiKey9999".to_owned()]);

        // 2. Credential-bearing proxy URL + env proxy (when !force_direct) extract user/pass/decoded variants.
        let mut cred_settings = AppSettings::default();
        cred_settings.provider.proxy_url =
            Some("http://proxyUser:s%40cretPass@proxy.corp:8080".to_owned());
        cred_settings.provider.force_direct = false;
        let env_secrets = collect_host_secrets_with_env(&cred_settings, &secrets, |var| {
            if var == "HTTPS_PROXY" {
                Some("socks5h://envUser:envPass123@10.0.0.1:1080".to_owned())
            } else {
                None
            }
        });
        let secret_refs: Vec<&str> = env_secrets.iter().map(String::as_str).collect();
        assert!(secret_refs.contains(&"AIzaSyD-RealApiKey9999"));
        assert!(secret_refs.contains(&"proxyUser"));
        assert!(secret_refs.contains(&"s%40cretPass"));
        assert!(secret_refs.contains(&"s@cretPass"));
        assert!(secret_refs.contains(&"envUser"));
        assert!(secret_refs.contains(&"envPass123"));

        let raw_err = "proxy http://proxyUser:s%40cretPass@proxy.corp:8080 failed (decoded s@cretPass, env envPass123, key AIzaSyD-RealApiKey9999)";
        let redacted = redact_secrets(raw_err, &secret_refs);
        for leak in [
            "proxyUser",
            "s%40cretPass",
            "s@cretPass",
            "envPass123",
            "AIzaSyD-RealApiKey9999",
        ] {
            assert!(
                !redacted.contains(leak),
                "secret `{leak}` leaked in redacted output: {redacted}"
            );
        }

        // 3. When force_direct == true, env proxy vars are ignored.
        cred_settings.provider.force_direct = true;
        let direct_secrets = collect_host_secrets_with_env(&cred_settings, &secrets, |var| {
            if var == "HTTPS_PROXY" {
                Some("socks5h://envUser:envPass123@10.0.0.1:1080".to_owned())
            } else {
                None
            }
        });
        assert!(!direct_secrets.iter().any(|s| s == "envPass123"));

        // 4. Short legitimate acronyms ("AI", "UI", "Go") survive even with AIza* key & plain proxy,
        //    while case-insensitive secret matches and >= 6-char secret substrings are still blocked.
        let hw = build_filtered_hotword_set(
            true,
            Some("AI UI Go Architecture"),
            None,
            &[
                "aizasy".to_owned(),
                "S@CRETPASS".to_owned(),
                "proxyuser".to_owned(),
                "realapikey".to_owned(),
            ],
            &secret_refs,
        );
        assert!(hw.terms().iter().any(|t| t == "AI"), "AI must not be over-filtered: {:?}", hw.terms());
        assert!(hw.terms().iter().any(|t| t == "UI"), "UI must not be over-filtered: {:?}", hw.terms());
        assert!(hw.terms().iter().any(|t| t == "Go"), "Go must not be over-filtered: {:?}", hw.terms());
        for blocked in ["aizasy", "s@cretpass", "proxyuser", "realapikey"] {
            assert!(
                !hw.terms()
                    .iter()
                    .any(|t| t.to_ascii_lowercase().contains(blocked)),
                "secret variant `{blocked}` leaked into hotwords: {:?}",
                hw.terms()
            );
        }
    }
}
