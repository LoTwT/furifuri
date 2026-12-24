//! End-to-end pure Rust voice session orchestrator (`VoiceOrchestrator`).
//!
//! Coordinates streaming STT (PTT `Manual` + Follow-up `AutoEndpoint`), bounded pre-buffering,
//! `ProgressiveSpeechRouter` consumption of `ConversationAgentEvent`, lazy streaming TTS with
//! single-turn automatic fallback, L1 low-frequency caption synchronization driven by
//! `PlaybackSink::playback_cursor()`, isolated manual card read-aloud (`speak_block`),
//! barge-in conservative `SpeechInterruptionReport` calculation, clock-driven Follow-up
//! gating, and bounded `<= 50ms` graceful shutdown.
//!
//! Strictly depends only on `furifuri-core`, `furifuri-net`, and sibling modules within
//! `furifuri-voice` (zero dependencies on `furifuri-agent`, `furifuri-audio`,
//! `furifuri-storage`, or `nsh-core`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use furifuri_core::{
    AgentEvent, AudioTransport, BlockKind, BlockRole, ConversationAgentEvent, FollowUpEnvironment,
    InputProvenance, MediaActivity, OutputSafetyMode, ProviderConfig, SegmentKind,
    SpeechCaptionSnapshot, SpeechMode, SpeechSegment, TtsBackendKind, VoiceSettings,
    floor_char_boundary,
};
use furifuri_net::redact_secrets;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::chunker::{ChunkerConfig, ProgressiveChunker};
use crate::error::VoiceError;
use crate::follow_up::{FollowUpAction, FollowUpConfig, FollowUpController, FollowUpState};
use crate::router::{
    ProgressiveSpeechRouter, RouterAction, SpeechLane, SpeechRouterConfig, SpokenProgressSnapshot,
    TurnSpeechContext,
};
use crate::sanitizer::SpeakableSanitizer;
use crate::traits::{
    MediaActivityProbe, PlaybackSink, SttProvider, TailSummarizer, TtsProvider, TtsStreamSession,
    VoiceClock,
};
use crate::types::{
    ActivityMode, DEFAULT_STT_FINALIZE_TIMEOUT_MS, DEFAULT_STT_STARTUP_TIMEOUT_MS,
    DEFAULT_TTS_REQUEST_TIMEOUT_MS, DEFAULT_TTS_SAMPLE_RATE_HZ, HotwordSet, PlaybackCursor,
    STT_SAMPLE_RATE_HZ, SttSessionConfig, TailSummaryRequest, TranscriptEvent, TtsOutputRouting,
    TtsSessionConfig,
};

/// Default Follow-up rolling pre-buffer duration in milliseconds (300–400ms prevents onset clipping).
pub const DEFAULT_FOLLOW_UP_PREBUFFER_MS: u64 = 360;
/// Default bounded PTT pre-buffer duration while awaiting STT session handshake (ms).
pub const DEFAULT_PTT_PREBUFFER_MS: u64 = 10_000;
/// Default cursor polling interval in milliseconds when waiting on external playback drain.
pub const DEFAULT_CURSOR_POLL_INTERVAL_MS: u64 = 30;
/// Default broadcast channel capacity for [`VoiceOrchestratorEvent`].
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 256;

// ============================================================================
// Public Configuration, Dependencies, Status & Event Types
// ============================================================================

/// Default no-op [`TailSummarizer`] returning [`VoiceError::Unsupported`] so
/// [`ProgressiveSpeechRouter`] gracefully falls back to a zero-latency bridge phrase.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopTailSummarizer;

impl TailSummarizer for NoopTailSummarizer {
    fn summarize_tail(
        &self,
        _request: TailSummaryRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<String, VoiceError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                Err(VoiceError::Cancelled)
            } else {
                Err(VoiceError::Unsupported(
                    "tail summarizer not configured".to_owned(),
                ))
            }
        })
    }
}

/// Dependency bundle injected into [`VoiceOrchestrator`].
pub struct VoiceOrchestratorDeps {
    pub stt: Arc<dyn SttProvider>,
    pub primary_tts: Arc<dyn TtsProvider>,
    pub fallback_tts: Option<Arc<dyn TtsProvider>>,
    pub playback: Arc<dyn PlaybackSink>,
    pub tail_summarizer: Arc<dyn TailSummarizer>,
    pub media_probe: Arc<dyn MediaActivityProbe>,
    pub clock: Arc<dyn VoiceClock>,
}

impl fmt::Debug for VoiceOrchestratorDeps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VoiceOrchestratorDeps")
            .field("stt", &self.stt.provider_id())
            .field("primary_tts", &self.primary_tts.provider_id())
            .field(
                "fallback_tts",
                &self.fallback_tts.as_ref().map(|p| p.provider_id()),
            )
            .finish_non_exhaustive()
    }
}

/// Runtime configuration for [`VoiceOrchestrator`].
///
/// Implements a custom [`fmt::Debug`] that always redacts `api_key`.
#[derive(Clone)]
pub struct VoiceOrchestratorConfig {
    pub safety_mode: OutputSafetyMode,
    pub voice_settings: VoiceSettings,
    pub provider: ProviderConfig,
    /// Resolved provider API key (never formatted in `Debug` or surfaced in notices).
    pub api_key: Option<String>,
    pub input_transport: AudioTransport,
    pub output_transport: AudioTransport,
    /// Rolling pre-buffer window in milliseconds retained during Follow-up `Armed`.
    pub follow_up_prebuffer_ms: u64,
    /// Bounded pre-buffer window in milliseconds retained while PTT STT handshakes.
    pub ptt_prebuffer_ms: u64,
    /// Polling cadence on [`VoiceClock`] when awaiting asynchronous playback sink drain.
    pub cursor_poll_interval_ms: u64,
    /// Broadcast channel capacity for [`VoiceOrchestratorEvent`] subscribers.
    pub event_channel_capacity: usize,
    /// Startup handshake timeout for STT sessions.
    pub stt_startup_timeout_ms: u64,
    /// Finalization timeout after `finish_input()` on STT sessions.
    pub stt_finalize_timeout_ms: u64,
    /// Per-segment synthesis timeout for TTS sessions.
    pub tts_request_timeout_ms: u64,
    /// Fallback [`TtsBackendKind`] reported when switching to `fallback_tts` if its
    /// `provider_id()` does not map to a well-known backend kind.
    pub fallback_tts_backend: TtsBackendKind,
}

impl Default for VoiceOrchestratorConfig {
    fn default() -> Self {
        Self {
            safety_mode: OutputSafetyMode::Auto,
            voice_settings: VoiceSettings::default(),
            provider: ProviderConfig::default(),
            api_key: None,
            input_transport: AudioTransport::Unknown,
            output_transport: AudioTransport::Unknown,
            follow_up_prebuffer_ms: DEFAULT_FOLLOW_UP_PREBUFFER_MS,
            ptt_prebuffer_ms: DEFAULT_PTT_PREBUFFER_MS,
            cursor_poll_interval_ms: DEFAULT_CURSOR_POLL_INTERVAL_MS,
            event_channel_capacity: DEFAULT_EVENT_CHANNEL_CAPACITY,
            stt_startup_timeout_ms: DEFAULT_STT_STARTUP_TIMEOUT_MS,
            stt_finalize_timeout_ms: DEFAULT_STT_FINALIZE_TIMEOUT_MS,
            tts_request_timeout_ms: DEFAULT_TTS_REQUEST_TIMEOUT_MS,
            fallback_tts_backend: TtsBackendKind::OsNative,
        }
    }
}

impl fmt::Debug for VoiceOrchestratorConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secrets = collect_config_secrets(self);
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let mut redacted_provider = self.provider.clone();
        if let Some(ref mut proxy_url) = redacted_provider.proxy_url {
            *proxy_url = redact_secrets(proxy_url, &secret_refs);
        }

        f.debug_struct("VoiceOrchestratorConfig")
            .field("safety_mode", &self.safety_mode)
            .field("voice_settings", &self.voice_settings)
            .field("provider", &redacted_provider)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("input_transport", &self.input_transport)
            .field("output_transport", &self.output_transport)
            .field("follow_up_prebuffer_ms", &self.follow_up_prebuffer_ms)
            .field("ptt_prebuffer_ms", &self.ptt_prebuffer_ms)
            .field("cursor_poll_interval_ms", &self.cursor_poll_interval_ms)
            .field("event_channel_capacity", &self.event_channel_capacity)
            .field("stt_startup_timeout_ms", &self.stt_startup_timeout_ms)
            .field("stt_finalize_timeout_ms", &self.stt_finalize_timeout_ms)
            .field("tts_request_timeout_ms", &self.tts_request_timeout_ms)
            .field("fallback_tts_backend", &self.fallback_tts_backend)
            .finish()
    }
}

/// Read-only status snapshot aligned 1:1 with `JsVoiceStatus` in `furifuri-native`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceOrchestratorStatus {
    pub ready: bool,
    pub stt_active: bool,
    pub tts_active: bool,
    pub follow_up_active: bool,
    pub follow_up_expires_at_ms: Option<u64>,
    pub speech_mode: SpeechMode,
    pub tts_backend: TtsBackendKind,
    pub active_segment_id: Option<String>,
    pub caption: Option<SpeechCaptionSnapshot>,
    pub input_transport: AudioTransport,
    pub output_transport: AudioTransport,
    pub media_activity: MediaActivity,
}

/// Origin of a committed or empty speech transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptSource {
    Ptt,
    FollowUp,
}

/// Lightweight local earcon cue requested by the orchestrator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceEarconCue {
    PttStart,
    PttStop,
    Cancel,
    FollowUpOpen,
}

/// Ownership classification of an active TTS playback session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlaybackSource {
    AssistantTurn {
        turn_id: String,
        provenance: InputProvenance,
    },
    ApprovalPrompt {
        turn_id: String,
        request_id: String,
    },
    ManualBlock {
        block_id: String,
    },
}

/// Formats a deterministic spoken approval prompt strictly from the tool's authoritative
/// `summary` string (never LLM-generated).
pub fn format_approval_prompt_text(summary: &str) -> String {
    let cleaned = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        "需要确认。请按住说话说确认，或点击按钮。".to_owned()
    } else {
        format!("需要确认：{cleaned}。请按住说话说确认，或点击按钮。")
    }
}

/// Conservative audible truncation report emitted ONLY when an `AssistantTurn` speech run is
/// interrupted (never emitted for `ManualBlock` read-aloud).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechInterruptionReport {
    pub turn_id: String,
    pub spoken_until: Option<usize>,
    pub spoken_text: Option<String>,
    pub spoken_extras: Vec<String>,
}

/// Deterministic acknowledgement for manual voice control calls (aligned with `JsVoiceActionResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceActionResult {
    pub accepted: bool,
    pub reason: Option<String>,
}

impl VoiceActionResult {
    pub fn accepted() -> Self {
        Self {
            accepted: true,
            reason: None,
        }
    }

    pub fn rejected(reason: impl Into<String>) -> Self {
        Self {
            accepted: false,
            reason: Some(reason.into()),
        }
    }
}

/// Diagnostic severity level for [`VoiceOrchestratorEvent::RuntimeNotice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeNoticeLevel {
    Info,
    Warning,
    Error,
}

/// Control-plane events broadcast by [`VoiceOrchestrator`] for `AgentHost` / UI projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VoiceOrchestratorEvent {
    DraftUpdated {
        source: TranscriptSource,
        stable_text: String,
        provisional_text: String,
    },
    TranscriptCommitted {
        text: String,
        language_code: Option<String>,
        source: TranscriptSource,
    },
    TranscriptEmpty {
        source: TranscriptSource,
    },
    CaptionChanged {
        caption: Option<SpeechCaptionSnapshot>,
    },
    SpeechInterrupted(SpeechInterruptionReport),
    ApprovalPromptFinished {
        turn_id: String,
        request_id: String,
    },
    FollowUpChanged {
        active: bool,
        expires_at_ms: Option<u64>,
    },
    StatusChanged(VoiceOrchestratorStatus),
    EarconRequested(VoiceEarconCue),
    RuntimeNotice {
        level: RuntimeNoticeLevel,
        code: String,
        message: String,
    },
}

// ============================================================================
// Internal Queues & Shared Mutable State
// ============================================================================

struct SttInputQueueInner {
    chunks: VecDeque<Vec<i16>>,
    total_samples: usize,
    max_samples: usize,
    finish_requested: bool,
    closed: bool,
}

struct SttInputQueue {
    inner: Mutex<SttInputQueueInner>,
    notify: Notify,
}

enum SttQueueItem {
    Audio(Vec<i16>),
    Finish,
    Closed,
}

impl SttInputQueue {
    fn new(max_samples: usize, initial_pcm: Option<Vec<i16>>) -> Self {
        let max_samples = max_samples.max(160);
        let mut chunks = VecDeque::new();
        let mut total_samples = 0usize;
        if let Some(pcm) = initial_pcm
            && !pcm.is_empty()
        {
            let slice = if pcm.len() > max_samples {
                pcm[pcm.len() - max_samples..].to_vec()
            } else {
                pcm
            };
            total_samples = slice.len();
            chunks.push_back(slice);
        }
        Self {
            inner: Mutex::new(SttInputQueueInner {
                chunks,
                total_samples,
                max_samples,
                finish_requested: false,
                closed: false,
            }),
            notify: Notify::new(),
        }
    }

    fn push_audio(&self, pcm: &[i16]) {
        if pcm.is_empty() {
            return;
        }
        {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if guard.closed || guard.finish_requested {
                return;
            }
            let chunk = if pcm.len() > guard.max_samples {
                guard.chunks.clear();
                guard.total_samples = 0;
                pcm[pcm.len() - guard.max_samples..].to_vec()
            } else {
                pcm.to_vec()
            };
            guard.total_samples += chunk.len();
            guard.chunks.push_back(chunk);
            while guard.total_samples > guard.max_samples && guard.chunks.len() > 1 {
                if let Some(evicted) = guard.chunks.pop_front() {
                    guard.total_samples = guard.total_samples.saturating_sub(evicted.len());
                }
            }
        }
        self.notify.notify_one();
    }

    fn request_finish(&self) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if guard.closed {
                return;
            }
            guard.finish_requested = true;
        }
        self.notify.notify_one();
    }

    fn close(&self) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard.closed = true;
            guard.chunks.clear();
            guard.total_samples = 0;
        }
        self.notify.notify_waiters();
    }

    async fn next_item(&self, cancel: &CancellationToken) -> SttQueueItem {
        loop {
            let notified = self.notify.notified();
            {
                let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                if guard.closed {
                    return SttQueueItem::Closed;
                }
                if let Some(chunk) = guard.chunks.pop_front() {
                    guard.total_samples = guard.total_samples.saturating_sub(chunk.len());
                    return SttQueueItem::Audio(chunk);
                }
                if guard.finish_requested {
                    guard.closed = true;
                    return SttQueueItem::Finish;
                }
            }
            if cancel.is_cancelled() {
                return SttQueueItem::Closed;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return SttQueueItem::Closed,
                _ = notified => {}
            }
        }
    }
}

enum TtsQueueMsg {
    Segment {
        segment: SpeechSegment,
        mode: SpeechMode,
    },
    Flush,
    Closed,
}

struct TtsSegmentQueueInner {
    segments: VecDeque<(SpeechSegment, SpeechMode)>,
    flush_requested: bool,
    closed: bool,
}

struct TtsSegmentQueue {
    inner: Mutex<TtsSegmentQueueInner>,
    notify: Notify,
}

impl TtsSegmentQueue {
    fn new() -> Self {
        Self {
            inner: Mutex::new(TtsSegmentQueueInner {
                segments: VecDeque::new(),
                flush_requested: false,
                closed: false,
            }),
            notify: Notify::new(),
        }
    }

    fn push_segment(&self, segment: SpeechSegment, mode: SpeechMode) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if guard.closed {
                return;
            }
            guard.segments.push_back((segment, mode));
        }
        self.notify.notify_one();
    }

    fn request_flush(&self) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if guard.closed {
                return;
            }
            guard.flush_requested = true;
        }
        self.notify.notify_one();
    }

    fn close(&self) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard.closed = true;
            guard.segments.clear();
        }
        self.notify.notify_waiters();
    }

    async fn next_msg(&self, cancel: &CancellationToken) -> TtsQueueMsg {
        loop {
            let notified = self.notify.notified();
            {
                let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                if guard.closed {
                    return TtsQueueMsg::Closed;
                }
                if let Some((segment, mode)) = guard.segments.pop_front() {
                    return TtsQueueMsg::Segment { segment, mode };
                }
                if guard.flush_requested {
                    guard.closed = true;
                    return TtsQueueMsg::Flush;
                }
            }
            if cancel.is_cancelled() {
                return TtsQueueMsg::Closed;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return TtsQueueMsg::Closed,
                _ = notified => {}
            }
        }
    }
}

struct ActiveSttHandle {
    generation: u64,
    source: TranscriptSource,
    cancel: CancellationToken,
    input_queue: Arc<SttInputQueue>,
    ptt_rms_ema: Option<f32>,
    finish_sent: bool,
}

#[derive(Clone)]
struct TrackedSegment {
    segment: SpeechSegment,
    mode: SpeechMode,
    estimated_duration_ms: u64,
    pushed_duration_ms: u64,
    synthesis_complete: bool,
}

struct ActiveSpeechHandle {
    generation: u64,
    source: PlaybackSource,
    mode_override: Option<SpeechMode>,
    speech_mode: SpeechMode,
    cancel: CancellationToken,
    turn_cancel: CancellationToken,
    playback_epoch: u64,
    router_origin_ms: u64,
    last_status_hint_at_ms: Option<u64>,
    tts_queue: Option<Arc<TtsSegmentQueue>>,
    tts_worker_spawned: bool,
    tts_active: bool,
    turn_completed: bool,
    allow_follow_up: bool,
    had_speakable_segments: bool,
    using_fallback_tts: bool,
    active_segment_id: Option<String>,
    caption: Option<SpeechCaptionSnapshot>,
    /// Mirror of raw assistant Markdown generated so far for lock-free/sync barge-in fallback.
    generated: String,
    speech_context: Option<TurnSpeechContext>,
    #[allow(dead_code)]
    generated_prefix_bytes: usize,
    prefix_spoken_until: Option<usize>,
    prefix_spoken_text: Option<String>,
    prefix_spoken_extras: Vec<String>,
    emit_approval_finished_on_end: bool,
    active_markdown_blocks: HashSet<String>,
    emitted_segments: Vec<TrackedSegment>,
    segment_index: HashMap<String, usize>,
    completed_segments: Vec<String>,
    completed_set: HashSet<String>,
    estimated_ms_per_char: u64,
}

impl ActiveSpeechHandle {
    #[allow(clippy::too_many_arguments)]
    fn new(
        generation: u64,
        source: PlaybackSource,
        mode_override: Option<SpeechMode>,
        speech_mode: SpeechMode,
        cancel: CancellationToken,
        playback_epoch: u64,
        router_origin_ms: u64,
        allow_follow_up: bool,
        estimated_ms_per_char: u64,
    ) -> Self {
        let turn_cancel = cancel.child_token();
        Self {
            generation,
            source,
            mode_override,
            speech_mode,
            cancel,
            turn_cancel,
            playback_epoch,
            router_origin_ms,
            last_status_hint_at_ms: None,
            tts_queue: None,
            tts_worker_spawned: false,
            tts_active: false,
            turn_completed: false,
            allow_follow_up,
            had_speakable_segments: false,
            using_fallback_tts: false,
            active_segment_id: None,
            caption: None,
            generated: String::new(),
            speech_context: None,
            generated_prefix_bytes: 0,
            prefix_spoken_until: None,
            prefix_spoken_text: None,
            prefix_spoken_extras: Vec::new(),
            emit_approval_finished_on_end: false,
            active_markdown_blocks: HashSet::new(),
            emitted_segments: Vec::new(),
            segment_index: HashMap::new(),
            completed_segments: Vec::new(),
            completed_set: HashSet::new(),
            estimated_ms_per_char: estimated_ms_per_char.max(1),
        }
    }

    fn record_emitted_segment(&mut self, segment: SpeechSegment, mode: SpeechMode, now_ms: u64) {
        if segment.kind == SegmentKind::StatusHint {
            self.last_status_hint_at_ms = Some(now_ms);
        }
        let chars = segment.spoken_text.chars().count().max(1) as u64;
        let est_ms = chars.saturating_mul(self.estimated_ms_per_char);
        let idx = self.emitted_segments.len();
        self.segment_index.insert(segment.segment_id.clone(), idx);
        self.emitted_segments.push(TrackedSegment {
            segment,
            mode,
            estimated_duration_ms: est_ms,
            pushed_duration_ms: 0,
            synthesis_complete: false,
        });
        self.had_speakable_segments = true;
    }

    /// Accumulates pushed PCM duration for `segment_id`.
    ///
    /// While `!is_segment_end`, NEVER lowers `estimated_duration_ms` below the character-rate
    /// estimate (only grows monotonically via `.max(pushed_duration_ms)`). Locks the exact
    /// synthesized duration and sets `synthesis_complete = true` only when `is_segment_end`.
    fn record_pushed_duration_ms(
        &mut self,
        segment_id: &str,
        delta_ms: u64,
        is_segment_end: bool,
    ) -> u64 {
        if let Some(&idx) = self.segment_index.get(segment_id)
            && let Some(rec) = self.emitted_segments.get_mut(idx)
        {
            rec.pushed_duration_ms = rec.pushed_duration_ms.saturating_add(delta_ms);
            if is_segment_end {
                rec.synthesis_complete = true;
                if rec.pushed_duration_ms > 0 {
                    rec.estimated_duration_ms = rec.pushed_duration_ms;
                }
            } else {
                rec.estimated_duration_ms = rec.estimated_duration_ms.max(rec.pushed_duration_ms);
            }
            rec.pushed_duration_ms
        } else {
            0
        }
    }

    fn mark_segment_completed(&mut self, segment_id: &str) {
        if self.segment_index.contains_key(segment_id)
            && self.completed_set.insert(segment_id.to_owned())
        {
            self.completed_segments.push(segment_id.to_owned());
        }
    }

    fn mark_segments_before_completed(&mut self, segment_id: &str) {
        let Some(&target_idx) = self.segment_index.get(segment_id) else {
            return;
        };
        let ids: Vec<String> = self.emitted_segments[..target_idx]
            .iter()
            .map(|r| r.segment.segment_id.clone())
            .collect();
        for id in ids {
            self.mark_segment_completed(&id);
        }
    }

    fn has_verbatim_segment(&self) -> bool {
        self.emitted_segments
            .iter()
            .any(|r| r.segment.kind == SegmentKind::Verbatim)
    }

    fn status_hints_emitted(&self) -> usize {
        self.emitted_segments
            .iter()
            .filter(|r| r.segment.kind == SegmentKind::StatusHint)
            .count()
    }

    fn all_pushed_segments_completed(&self) -> bool {
        self.emitted_segments
            .iter()
            .filter(|r| r.pushed_duration_ms > 0)
            .all(|r| self.completed_set.contains(&r.segment.segment_id))
    }

    fn caption_for_segment(&self, segment_id: &str) -> Option<SpeechCaptionSnapshot> {
        let &idx = self.segment_index.get(segment_id)?;
        let rec = self.emitted_segments.get(idx)?;
        let turn_id = match &self.source {
            PlaybackSource::AssistantTurn { turn_id, .. }
            | PlaybackSource::ApprovalPrompt { turn_id, .. } => turn_id.clone(),
            PlaybackSource::ManualBlock { block_id } => block_id.clone(),
        };
        Some(SpeechCaptionSnapshot {
            turn_id,
            segment_id: rec.segment.segment_id.clone(),
            text: rec.segment.spoken_text.clone(),
            kind: rec.segment.kind,
            mode: self.effective_mode(rec.mode),
        })
    }

    fn effective_mode(&self, router_mode: SpeechMode) -> SpeechMode {
        match self.mode_override {
            Some(SpeechMode::Verbatim) if router_mode == SpeechMode::Progressive => {
                SpeechMode::Verbatim
            }
            Some(SpeechMode::Silent) => SpeechMode::Silent,
            _ => router_mode,
        }
    }

    fn compute_fallback_snapshot(&self, cursor: Option<&PlaybackCursor>) -> SpokenProgressSnapshot {
        let active_seg_id = cursor
            .filter(|c| c.played_ms > 0 || c.is_playing)
            .and_then(|c| c.segment_id.as_deref());
        let active_idx = active_seg_id.and_then(|id| self.segment_index.get(id).copied());

        let mut max_verbatim_offset: Option<usize> = self
            .prefix_spoken_until
            .map(|off| floor_char_boundary(&self.generated, off));
        let mut spoken_text_parts: Vec<String> = Vec::new();
        if let Some(prefix_text) = self
            .prefix_spoken_text
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            spoken_text_parts.push(prefix_text.to_owned());
        }
        let mut spoken_extras: Vec<String> = self.prefix_spoken_extras.clone();
        let mut any_spoken = max_verbatim_offset.is_some()
            || !spoken_text_parts.is_empty()
            || !spoken_extras.is_empty();

        for (idx, rec) in self.emitted_segments.iter().enumerate() {
            let seg = &rec.segment;
            let implicitly_completed = active_idx.is_some_and(|ai| idx < ai);
            if self.completed_set.contains(&seg.segment_id) || implicitly_completed {
                any_spoken = true;
                match seg.kind {
                    SegmentKind::Verbatim => {
                        spoken_text_parts.push(seg.spoken_text.clone());
                        if let Some(end_byte) = seg
                            .anchors
                            .last()
                            .map(|&(_, b)| b)
                            .or_else(|| seg.source.as_ref().map(|r| r.end))
                        {
                            let aligned = floor_char_boundary(&self.generated, end_byte);
                            max_verbatim_offset =
                                Some(max_verbatim_offset.unwrap_or(0).max(aligned));
                        }
                    }
                    SegmentKind::TailSummary => {
                        spoken_text_parts.push(seg.spoken_text.clone());
                    }
                    SegmentKind::StatusHint | SegmentKind::Bridge => {
                        spoken_extras.push(seg.spoken_text.clone());
                    }
                }
            } else if active_seg_id == Some(seg.segment_id.as_str()) {
                let played_ms = cursor.map(|c| c.played_ms).unwrap_or(0);
                any_spoken = true;
                match seg.kind {
                    SegmentKind::Verbatim => {
                        let est_ms = rec.estimated_duration_ms.max(1);
                        let total_chars = seg.spoken_text.chars().count();
                        if total_chars > 0 && played_ms > 0 {
                            let ratio = (played_ms as f64 / est_ms as f64).clamp(0.0, 1.0);
                            let est_chars = ((total_chars as f64) * ratio).floor() as usize;
                            let safe_chars = if est_chars >= total_chars {
                                total_chars
                            } else {
                                floor_chars_to_clause_conservative(&seg.spoken_text, est_chars)
                            };
                            if safe_chars > 0 {
                                spoken_text_parts
                                    .push(seg.spoken_text.chars().take(safe_chars).collect());
                                if let Some(raw_byte) =
                                    lookup_anchor_floor(&seg.anchors, safe_chars as u32)
                                {
                                    let aligned = floor_char_boundary(&self.generated, raw_byte);
                                    max_verbatim_offset =
                                        Some(max_verbatim_offset.unwrap_or(0).max(aligned));
                                }
                            }
                        }
                    }
                    SegmentKind::TailSummary => {
                        let est_ms = rec.estimated_duration_ms.max(1);
                        let total_chars = seg.spoken_text.chars().count();
                        let ratio = (played_ms as f64 / est_ms as f64).clamp(0.0, 1.0);
                        let est_chars = ((total_chars as f64) * ratio).floor() as usize;
                        let safe_chars =
                            floor_chars_to_clause_conservative(&seg.spoken_text, est_chars);
                        if safe_chars > 0 {
                            spoken_text_parts
                                .push(seg.spoken_text.chars().take(safe_chars).collect());
                        }
                    }
                    SegmentKind::StatusHint | SegmentKind::Bridge => {
                        spoken_extras.push(seg.spoken_text.clone());
                    }
                }
            }
        }

        let spoken_until = match max_verbatim_offset {
            Some(offset) => Some(floor_char_boundary(&self.generated, offset)),
            None if any_spoken => Some(0),
            None => None,
        };
        let spoken_text = if spoken_text_parts.is_empty() {
            None
        } else {
            Some(spoken_text_parts.concat())
        };

        SpokenProgressSnapshot {
            spoken_until,
            spoken_text,
            spoken_extras,
            generated: self.generated.clone(),
        }
    }
}

#[derive(Clone)]
struct ResumePrefixInit {
    generated_prefix: String,
    prefix_spoken_until: Option<usize>,
    prefix_spoken_text: Option<String>,
    prefix_spoken_extras: Vec<String>,
}

struct PendingRouterInit {
    generation: u64,
    ctx: TurnSpeechContext,
    mode_override: Option<SpeechMode>,
    voice_settings: VoiceSettings,
    resume_prefix: Option<ResumePrefixInit>,
}

#[derive(Clone)]
struct PausedTurnSpeechState {
    turn_id: String,
    #[allow(dead_code)]
    conversation_id: Option<String>,
    #[allow(dead_code)]
    request_id: String,
    provenance: InputProvenance,
    mode_override: Option<SpeechMode>,
    speech_mode: SpeechMode,
    allow_follow_up: bool,
    speech_context: TurnSpeechContext,
    generated_prefix: String,
    generated_prefix_bytes: usize,
    prefix_spoken_until: Option<usize>,
    prefix_spoken_text: Option<String>,
    prefix_spoken_extras: Vec<String>,
}

struct OrchestratorState {
    ready: bool,
    shut_down: bool,
    config: VoiceOrchestratorConfig,
    tts_backend: TtsBackendKind,
    last_ptt_rms: Option<f32>,
    last_hotwords: HotwordSet,
    last_language_hint: Option<String>,
    last_known_epoch: u64,

    stt_generation: u64,
    active_stt: Option<ActiveSttHandle>,

    speech_generation: u64,
    active_speech: Option<ActiveSpeechHandle>,
    paused_turn_speech: Option<PausedTurnSpeechState>,
    pending_router_init: Option<PendingRouterInit>,

    follow_up_generation: u64,
    follow_up: FollowUpController,
    follow_up_cancel: Option<CancellationToken>,
    follow_up_prebuffer: VecDeque<i16>,
    follow_up_pcm_remainder: usize,

    last_emitted_status: Option<VoiceOrchestratorStatus>,
    last_emitted_caption: Option<SpeechCaptionSnapshot>,
}

struct OrchestratorInner {
    deps: VoiceOrchestratorDeps,
    state: Mutex<OrchestratorState>,
    router: AsyncMutex<ProgressiveSpeechRouter>,
    event_tx: broadcast::Sender<VoiceOrchestratorEvent>,
    root_cancel: CancellationToken,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

/// End-to-end voice session orchestrator coordinating PTT/Follow-up STT, Progressive TTS,
/// automatic single-turn TTS fallback, L1 captions, manual card read-aloud, and barge-in.
#[derive(Clone)]
pub struct VoiceOrchestrator {
    inner: Arc<OrchestratorInner>,
}

impl fmt::Debug for VoiceOrchestrator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let status = self.status();
        f.debug_struct("VoiceOrchestrator")
            .field("deps", &self.inner.deps)
            .field("status", &status)
            .finish()
    }
}

impl VoiceOrchestrator {
    /// Constructs a new [`VoiceOrchestrator`] with injected providers, sink, probe, and clock.
    pub fn new(deps: VoiceOrchestratorDeps, mut config: VoiceOrchestratorConfig) -> Self {
        config.voice_settings = config.voice_settings.normalized();
        let router_cfg =
            SpeechRouterConfig::from_settings(config.safety_mode, &config.voice_settings);
        let router = ProgressiveSpeechRouter::new(
            router_cfg,
            Arc::clone(&deps.clock),
            Some(Arc::clone(&deps.tail_summarizer)),
        );
        let follow_up_cfg = FollowUpConfig::from_voice_settings(&config.voice_settings);
        let follow_up = FollowUpController::new(follow_up_cfg, Arc::clone(&deps.clock));
        let (event_tx, _) = broadcast::channel(config.event_channel_capacity.max(16));
        let initial_epoch = deps.playback.playback_cursor().epoch;
        let initial_backend = config.voice_settings.tts_backend;

        let state = OrchestratorState {
            ready: true,
            shut_down: false,
            config,
            tts_backend: initial_backend,
            last_ptt_rms: None,
            last_hotwords: HotwordSet::empty(),
            last_language_hint: None,
            last_known_epoch: initial_epoch,
            stt_generation: 0,
            active_stt: None,
            speech_generation: 0,
            active_speech: None,
            paused_turn_speech: None,
            pending_router_init: None,
            follow_up_generation: 0,
            follow_up,
            follow_up_cancel: None,
            follow_up_prebuffer: VecDeque::new(),
            follow_up_pcm_remainder: 0,
            last_emitted_status: None,
            last_emitted_caption: None,
        };

        Self {
            inner: Arc::new(OrchestratorInner {
                deps,
                state: Mutex::new(state),
                router: AsyncMutex::new(router),
                event_tx,
                root_cancel: CancellationToken::new(),
                tasks: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Subscribes to [`VoiceOrchestratorEvent`] control-plane notifications.
    pub fn subscribe(&self) -> broadcast::Receiver<VoiceOrchestratorEvent> {
        self.inner.event_tx.subscribe()
    }

    /// Returns a read-only status snapshot aligned 1:1 with `JsVoiceStatus`.
    pub fn status(&self) -> VoiceOrchestratorStatus {
        let media_activity = self.inner.deps.media_probe.probe();
        let guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        build_status(&guard, media_activity)
    }

    /// Returns `true` if an `AssistantTurn` playback handle is currently mounted (excluding
    /// isolated `ApprovalPrompt` and `ManualBlock` channels).
    pub fn has_active_assistant_turn_speech(&self) -> bool {
        let guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.active_speech.as_ref().is_some_and(|s| {
            matches!(s.source, PlaybackSource::AssistantTurn { .. })
                && (s.tts_active || s.had_speakable_segments)
        })
    }

    /// Returns the count of currently live background tasks tracked by this orchestrator.
    pub fn active_task_count(&self) -> usize {
        let mut guard = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.retain(|h| !h.is_finished());
        guard.len()
    }

    // ------------------------------------------------------------------------
    // Runtime Configuration Updates
    // ------------------------------------------------------------------------

    /// Updates non-secret voice settings at runtime.
    pub fn update_settings(&self, settings: VoiceSettings) {
        let normalized = settings.normalized();
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();

        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.config.voice_settings = normalized.clone();
            let live_max_hints = SpeechRouterConfig::from_settings(
                guard.config.safety_mode,
                &normalized,
            )
            .max_status_hints;
            if let Some(pending) = guard.pending_router_init.as_mut() {
                pending.voice_settings = normalized.clone();
            }
            if let Ok(mut router) = self.inner.router.try_lock() {
                router.set_max_status_hints(live_max_hints);
            }
            if guard
                .active_speech
                .as_ref()
                .is_none_or(|s| !s.using_fallback_tts)
            {
                guard.tts_backend = normalized.tts_backend;
            }
            let was_follow_up = is_follow_up_active(guard.follow_up.state());
            if was_follow_up && !normalized.follow_up_enabled {
                cancel_follow_up_locked(&mut guard, &mut events);
            }
            guard
                .follow_up
                .update_config(FollowUpConfig::from_voice_settings(&normalized));
            if was_follow_up
                && normalized.follow_up_enabled
                && !is_follow_up_active(guard.follow_up.state())
            {
                cancel_follow_up_locked(&mut guard, &mut events);
            }
            push_status_if_changed(&mut guard, media_activity, &mut events);
        }

        emit_events(&self.inner.event_tx, events);
    }

    /// Updates the global 3-position speech output safety valve (`Auto` / `Silent` / `VoiceFirst`).
    pub fn update_safety_mode(&self, safety_mode: OutputSafetyMode) {
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();
        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.config.safety_mode = safety_mode;
            if let Ok(mut router) = self.inner.router.try_lock() {
                router.set_safety_mode(safety_mode);
            }
            push_status_if_changed(&mut guard, media_activity, &mut events);
        }
        emit_events(&self.inner.event_tx, events);
    }

    /// Updates provider routing config and API key without logging or exposing credentials.
    pub fn update_provider_credentials(&self, provider: ProviderConfig, api_key: Option<String>) {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.config.provider = provider;
        guard.config.api_key = api_key;
    }

    /// Updates detected host input/output audio transports and enforces Bluetooth HFP gating.
    pub fn update_transports(&self, input: AudioTransport, output: AudioTransport) {
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();
        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.config.input_transport = input;
            guard.config.output_transport = output;
            if input == AudioTransport::Bluetooth
                && guard.config.voice_settings.disable_follow_up_on_bluetooth
                && is_follow_up_active(guard.follow_up.state())
            {
                cancel_follow_up_locked(&mut guard, &mut events);
            }
            push_status_if_changed(&mut guard, media_activity, &mut events);
        }
        emit_events(&self.inner.event_tx, events);
    }

    // ------------------------------------------------------------------------
    // PTT Lifecycle & Audio Frame Capture
    // ------------------------------------------------------------------------

    /// Handles PTT key press:
    /// 1. Atomically stops active TTS and calls `playback.clear_playback()`, computing a
    ///    conservative [`SpeechInterruptionReport`] ONLY if an `AssistantTurn` was playing;
    /// 2. Immediately cancels any active Follow-up window or stale STT session;
    /// 3. Emits `EarconRequested(PttStart)` and asynchronously opens/warms a `Manual` STT
    ///    session with bounded pre-buffering.
    pub fn on_ptt_press(
        &self,
        hotwords: HotwordSet,
        language_hint: Option<String>,
    ) -> Option<SpeechInterruptionReport> {
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();

        let (report, spawn_params) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return None;
            }

            // 1. Hard ordering constraint: stop TTS & clear playback FIRST, computing conservative
            //    barge-in report from the pre-clear playback cursor.
            let report = self.stop_speech_locked(&mut guard, true, &mut events);

            // 2. Cancel active Follow-up and any in-flight STT session.
            cancel_follow_up_locked(&mut guard, &mut events);
            cancel_stt_locked(&mut guard);

            // 3. Emit PTT start earcon and prepare bounded pre-buffer + STT worker.
            if guard.config.voice_settings.ptt_chime_enabled {
                events.push(VoiceOrchestratorEvent::EarconRequested(
                    VoiceEarconCue::PttStart,
                ));
            }

            guard.last_hotwords = hotwords.clone();
            guard.last_language_hint = language_hint.clone();
            guard.stt_generation += 1;
            let stt_gen = guard.stt_generation;
            let stt_cancel = self.inner.root_cancel.child_token();
            let max_samples = ms_to_samples_16k(guard.config.ptt_prebuffer_ms).max(1600);
            let input_queue = Arc::new(SttInputQueue::new(max_samples, None));

            let effective_hotwords = if guard.config.voice_settings.hotwords_enabled {
                hotwords
            } else {
                HotwordSet::empty()
            };
            let stt_config = SttSessionConfig {
                model: guard.config.voice_settings.stt_model.clone(),
                language_hint,
                sample_rate_hz: STT_SAMPLE_RATE_HZ,
                startup_timeout_ms: guard.config.stt_startup_timeout_ms,
                finalize_timeout_ms: guard.config.stt_finalize_timeout_ms,
                activity_mode: ActivityMode::Manual,
                hotwords: effective_hotwords,
                provider: effective_voice_provider(&guard.config),
                api_key: guard.config.api_key.clone(),
            };

            guard.active_stt = Some(ActiveSttHandle {
                generation: stt_gen,
                source: TranscriptSource::Ptt,
                cancel: stt_cancel.clone(),
                input_queue: Arc::clone(&input_queue),
                ptt_rms_ema: None,
                finish_sent: false,
            });
            push_status_if_changed(&mut guard, media_activity, &mut events);

            (
                report,
                (
                    stt_gen,
                    TranscriptSource::Ptt,
                    stt_config,
                    stt_cancel,
                    input_queue,
                ),
            )
        };

        emit_events(&self.inner.event_tx, events);

        let (stt_gen, source, stt_config, stt_cancel, input_queue) = spawn_params;
        self.spawn_stt_worker(stt_gen, source, stt_config, stt_cancel, input_queue);

        report
    }

    /// Pushes a 16kHz mono `i16` capture frame together with local VAD + RMS telemetry.
    ///
    /// # Integration Note (`M2-PR5b`)
    ///
    /// Downstream audio integration MUST feed this method directly from the 100Hz
    /// `CaptureFrameSink` (10ms or batched 16kHz PCM frames), NOT from the 25Hz UI audio
    /// meter stream. Multi-frame PCM batches (e.g. 20ms / 40ms) are sliced internally into
    /// `FollowUpController::config().frame_ms` (default 10ms = 160 samples) steps so onset
    /// accumulation and rolling pre-buffer draining remain exact without clipping or overflow.
    pub fn push_capture_frame(&self, pcm_16k: &[i16], is_speech: bool, rms: f32) {
        let mut events = Vec::new();
        let mut spawn_follow_up_stt = None;
        let mut restart_follow_up_timer = None;
        let media_activity = self.inner.deps.media_probe.probe();

        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return;
            }

            // Case 1: Active PTT recording -> forward PCM to STT queue & update near-field RMS.
            if let Some(stt) = guard.active_stt.as_mut()
                && stt.source == TranscriptSource::Ptt
                && !stt.finish_sent
            {
                stt.input_queue.push_audio(pcm_16k);
                if is_speech && rms.is_finite() && rms > 0.0 {
                    let smoothed = match stt.ptt_rms_ema {
                        Some(prev) => prev * 0.7 + rms * 0.3,
                        None => rms,
                    };
                    stt.ptt_rms_ema = Some(smoothed);
                    guard.last_ptt_rms = Some(smoothed);
                }
                return;
            }

            // Case 2: Follow-up Armed / Capturing -> slice arbitrary PCM batches into exact
            // `frame_ms` (default 10ms = 160 samples) VAD steps so pre-buffering & onset stay exact.
            if !is_follow_up_active(guard.follow_up.state()) {
                return;
            }

            let cap = ms_to_samples_16k(guard.config.follow_up_prebuffer_ms).max(160);
            let frame_samples = ms_to_samples_16k(guard.follow_up.config().frame_ms).max(1);

            // Split the incoming call into `(chunk_slice, should_step_vad)` operations.
            // When `pcm_16k` is empty (e.g. `push_vad_frame`), run a single VAD tick directly.
            let mut offset = 0usize;
            let mut empty_vad_tick_pending = pcm_16k.is_empty();

            while offset < pcm_16k.len() || empty_vad_tick_pending {
                let (chunk, step_vad) = if empty_vad_tick_pending {
                    empty_vad_tick_pending = false;
                    (&[][..], true)
                } else {
                    let needed = frame_samples.saturating_sub(guard.follow_up_pcm_remainder).max(1);
                    let take = needed.min(pcm_16k.len() - offset);
                    let slice = &pcm_16k[offset..offset + take];
                    offset += take;
                    guard.follow_up_pcm_remainder =
                        guard.follow_up_pcm_remainder.saturating_add(take);
                    if guard.follow_up_pcm_remainder >= frame_samples {
                        guard.follow_up_pcm_remainder = 0;
                        (slice, true)
                    } else {
                        (slice, false)
                    }
                };

                match guard.follow_up.state() {
                    FollowUpState::Armed { .. } => {
                        push_ring_samples(&mut guard.follow_up_prebuffer, chunk, cap);
                        if !step_vad {
                            continue;
                        }
                        match guard.follow_up.on_vad_frame(is_speech, rms) {
                            FollowUpAction::StartSttCapture { .. } => {
                                let prebuffered: Vec<i16> =
                                    guard.follow_up_prebuffer.drain(..).collect();
                                let max_samples =
                                    ms_to_samples_16k(guard.config.ptt_prebuffer_ms).max(cap);
                                let input_queue =
                                    Arc::new(SttInputQueue::new(max_samples, Some(prebuffered)));

                                cancel_stt_locked(&mut guard);
                                guard.stt_generation += 1;
                                let stt_gen = guard.stt_generation;
                                let stt_cancel = self.inner.root_cancel.child_token();
                                let effective_hotwords =
                                    if guard.config.voice_settings.hotwords_enabled {
                                        guard.last_hotwords.clone()
                                    } else {
                                        HotwordSet::empty()
                                    };
                                let stt_config = SttSessionConfig {
                                    model: guard.config.voice_settings.stt_model.clone(),
                                    language_hint: guard.last_language_hint.clone(),
                                    sample_rate_hz: STT_SAMPLE_RATE_HZ,
                                    startup_timeout_ms: guard.config.stt_startup_timeout_ms,
                                    finalize_timeout_ms: guard.config.stt_finalize_timeout_ms,
                                    activity_mode: ActivityMode::AutoEndpoint,
                                    hotwords: effective_hotwords,
                                    provider: effective_voice_provider(&guard.config),
                                    api_key: guard.config.api_key.clone(),
                                };

                                guard.active_stt = Some(ActiveSttHandle {
                                    generation: stt_gen,
                                    source: TranscriptSource::FollowUp,
                                    cancel: stt_cancel.clone(),
                                    input_queue: Arc::clone(&input_queue),
                                    ptt_rms_ema: None,
                                    finish_sent: false,
                                });

                                // Switch Follow-up timer from Armed deadline to Capturing hangover/cap.
                                if let Some(old_timer) = guard.follow_up_cancel.take() {
                                    old_timer.cancel();
                                }
                                let timer_cancel = self.inner.root_cancel.child_token();
                                guard.follow_up_cancel = Some(timer_cancel.clone());
                                restart_follow_up_timer =
                                    Some((guard.follow_up_generation, timer_cancel));

                                push_status_if_changed(&mut guard, media_activity, &mut events);
                                spawn_follow_up_stt = Some((
                                    stt_gen,
                                    TranscriptSource::FollowUp,
                                    stt_config,
                                    stt_cancel,
                                    input_queue,
                                ));
                                // Remaining samples in this batch continue directly into `Capturing`
                                // on subsequent iterations of this loop.
                            }
                            FollowUpAction::Expired => {
                                if let Some(cancel) = guard.follow_up_cancel.take() {
                                    cancel.cancel();
                                }
                                guard.follow_up_prebuffer.clear();
                                guard.follow_up_pcm_remainder = 0;
                                events.push(VoiceOrchestratorEvent::FollowUpChanged {
                                    active: false,
                                    expires_at_ms: None,
                                });
                                push_status_if_changed(&mut guard, media_activity, &mut events);
                                break;
                            }
                            _ => {}
                        }
                    }
                    FollowUpState::Capturing { .. } => {
                        if let Some(stt) = guard.active_stt.as_ref()
                            && stt.source == TranscriptSource::FollowUp
                            && !stt.finish_sent
                        {
                            stt.input_queue.push_audio(chunk);
                        }
                        if !step_vad {
                            continue;
                        }
                        if let FollowUpAction::EndOfSpeech { .. } =
                            guard.follow_up.on_vad_frame(is_speech, rms)
                        {
                            if let Some(stt) = guard.active_stt.as_mut()
                                && stt.source == TranscriptSource::FollowUp
                                && !stt.finish_sent
                            {
                                stt.finish_sent = true;
                                stt.input_queue.request_finish();
                            }
                            if let Some(cancel) = guard.follow_up_cancel.take() {
                                cancel.cancel();
                            }
                            guard.follow_up_pcm_remainder = 0;
                            events.push(VoiceOrchestratorEvent::FollowUpChanged {
                                active: false,
                                expires_at_ms: None,
                            });
                            push_status_if_changed(&mut guard, media_activity, &mut events);
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }

        emit_events(&self.inner.event_tx, events);

        if let Some((stt_gen, source, stt_config, stt_cancel, input_queue)) = spawn_follow_up_stt {
            self.spawn_stt_worker(stt_gen, source, stt_config, stt_cancel, input_queue);
        }
        if let Some((fu_gen, timer_cancel)) = restart_follow_up_timer {
            self.spawn_follow_up_timer(fu_gen, timer_cancel);
        }
    }

    /// Convenience adapter pushing 16kHz PCM audio without VAD changes.
    ///
    /// Prefer [`Self::push_capture_frame`] driven directly by the 100Hz `CaptureFrameSink`
    /// in `M2-PR5b` so PCM pre-buffering and 10ms VAD frames remain strictly phase-locked.
    pub fn push_capture_pcm_16k(&self, pcm_16k: &[i16]) {
        if pcm_16k.is_empty() {
            return;
        }
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if guard.shut_down {
            return;
        }
        if let Some(stt) = guard.active_stt.as_ref()
            && !stt.finish_sent
        {
            stt.input_queue.push_audio(pcm_16k);
        } else if matches!(guard.follow_up.state(), FollowUpState::Armed { .. }) {
            let cap = ms_to_samples_16k(guard.config.follow_up_prebuffer_ms).max(160);
            push_ring_samples(&mut guard.follow_up_prebuffer, pcm_16k, cap);
        }
    }

    /// Convenience adapter pushing a single 10ms local VAD + RMS frame without PCM payload.
    ///
    /// # Integration Note (`M2-PR5b`)
    ///
    /// Must only be called at the 100Hz capture frame cadence (10ms per tick), never from
    /// the 25Hz UI audio meter stream; prefer [`Self::push_capture_frame`] from `CaptureFrameSink`.
    pub fn push_vad_frame(&self, is_speech: bool, rms: f32) {
        self.push_capture_frame(&[], is_speech, rms);
    }

    /// Handles PTT key release: emits `EarconRequested(PttStop)` and signals `finish_input()`.
    pub fn on_ptt_release(&self) {
        let mut events = Vec::new();
        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return;
            }
            let Some(stt) = guard.active_stt.as_mut() else {
                return;
            };
            if stt.source != TranscriptSource::Ptt || stt.finish_sent {
                return;
            }
            stt.finish_sent = true;
            stt.input_queue.request_finish();
            if guard.config.voice_settings.ptt_chime_enabled {
                events.push(VoiceOrchestratorEvent::EarconRequested(
                    VoiceEarconCue::PttStop,
                ));
            }
        }
        emit_events(&self.inner.event_tx, events);
    }

    /// Handles PTT cancellation (e.g. Escape): immediately aborts STT, clears draft, emits
    /// `EarconRequested(Cancel)`, and returns cleanly to idle.
    pub fn on_ptt_cancel(&self) {
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();
        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return;
            }
            let was_ptt = guard
                .active_stt
                .as_ref()
                .is_some_and(|s| s.source == TranscriptSource::Ptt);
            if !was_ptt {
                return;
            }
            cancel_stt_locked(&mut guard);
            if guard.config.voice_settings.ptt_chime_enabled {
                events.push(VoiceOrchestratorEvent::EarconRequested(
                    VoiceEarconCue::Cancel,
                ));
            }
            events.push(VoiceOrchestratorEvent::DraftUpdated {
                source: TranscriptSource::Ptt,
                stable_text: String::new(),
                provisional_text: String::new(),
            });
            push_status_if_changed(&mut guard, media_activity, &mut events);
        }
        emit_events(&self.inner.event_tx, events);
    }

    // ------------------------------------------------------------------------
    // Agent Turn Events & Progressive TTS Pipeline
    // ------------------------------------------------------------------------

    /// Begins a voice-originated assistant turn with optional [`SpeechMode`] override.
    pub fn begin_voice_turn(&self, turn_id: String, mode_override: Option<SpeechMode>) {
        let ctx = TurnSpeechContext::new(turn_id, InputProvenance::UserVoice);
        self.begin_turn_with_context(ctx, mode_override);
    }

    /// Begins an assistant turn with full [`TurnSpeechContext`] (provenance, prompt hints,
    /// attachments, heavy tools) and optional [`SpeechMode`] override.
    pub fn begin_turn_with_context(
        &self,
        ctx: TurnSpeechContext,
        mode_override: Option<SpeechMode>,
    ) {
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();
        let mut spawn_status_hint = None;

        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return;
            }

            // Stop any lingering speech or follow-up from a previous turn, and clear any
            // previously paused approval turn state since a brand-new turn is starting.
            guard.paused_turn_speech = None;
            let _ = self.stop_speech_locked(&mut guard, false, &mut events);
            cancel_follow_up_locked(&mut guard, &mut events);

            let effective_safety = resolve_effective_safety(mode_override, guard.config.safety_mode);
            let initial_mode = if effective_safety == OutputSafetyMode::Silent
                || (effective_safety == OutputSafetyMode::Auto
                    && ctx.provenance != InputProvenance::UserVoice)
            {
                SpeechMode::Silent
            } else {
                mode_override.unwrap_or(SpeechMode::Progressive)
            };

            guard.speech_generation += 1;
            let speech_gen = guard.speech_generation;
            let speech_cancel = self.inner.root_cancel.child_token();
            let voice_settings = guard.config.voice_settings.clone();
            guard.tts_backend = voice_settings.tts_backend;

            let now_ms = self.inner.deps.clock.now_ms();
            let epoch = self
                .inner
                .deps
                .playback
                .playback_cursor()
                .epoch
                .max(guard.last_known_epoch);
            let est_ms_per_char = SpeechRouterConfig::default().estimated_ms_per_char;
            let mut handle = ActiveSpeechHandle::new(
                speech_gen,
                PlaybackSource::AssistantTurn {
                    turn_id: ctx.turn_id.clone(),
                    provenance: ctx.provenance,
                },
                mode_override,
                initial_mode,
                speech_cancel,
                epoch,
                now_ms,
                initial_mode != SpeechMode::Silent,
                est_ms_per_char,
            );
            handle.speech_context = Some(ctx.clone());
            let turn_cancel = handle.turn_cancel.clone();
            guard.active_speech = Some(handle);

            let pending = PendingRouterInit {
                generation: speech_gen,
                ctx: ctx.clone(),
                mode_override,
                voice_settings: voice_settings.clone(),
                resume_prefix: None,
            };

            // Initialize router immediately if unlocked; otherwise retain `pending_router_init`
            // tagged with `speech_gen` until the router lock is acquired by the matching generation.
            if let Ok(mut router) = self.inner.router.try_lock() {
                apply_router_init(&mut router, &pending, effective_safety, &self.inner.deps);
                guard.pending_router_init = None;
            } else {
                guard.pending_router_init = Some(pending);
            }

            if initial_mode != SpeechMode::Silent {
                spawn_status_hint = Some((speech_gen, turn_cancel));
            }
            push_status_if_changed(&mut guard, media_activity, &mut events);
        }

        emit_events(&self.inner.event_tx, events);

        if let Some((speech_gen, turn_cancel)) = spawn_status_hint {
            self.spawn_status_hint_task(speech_gen, turn_cancel);
        }
    }

    /// Consumes a conversation-scoped [`ConversationAgentEvent`] and drives Progressive TTS.
    pub async fn on_conversation_event(&self, event: ConversationAgentEvent) {
        self.on_agent_event_inner(event.event, Some(event.conversation_id))
            .await;
    }

    /// Consumes a raw [`AgentEvent`] and drives Progressive TTS / safety interrupts.
    pub async fn on_agent_event(&self, event: AgentEvent) {
        self.on_agent_event_inner(event, None).await;
    }

    async fn on_agent_event_inner(&self, event: AgentEvent, conversation_id: Option<String>) {
        let mut pre_events = Vec::new();
        let mut spawn_approval_tts = None;
        let mut spawn_resumed_status_hint = None;
        let media_activity = self.inner.deps.media_probe.probe();
        let now_ms = self.inner.deps.clock.now_ms();

        // Handle approval pause/resume and terminal interrupts synchronously before router evaluation.
        // IMPORTANT: NEVER `.take()` `pending_router_init` before acquiring `self.inner.router`!
        let (speech_gen, turn_cancel, should_return, notify_router_on_return) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return;
            }

            // 1. ApprovalRequested: pause active AssistantTurn speech, preserve prefix/spoken
            //    progress in `paused_turn_speech`, cancel Follow-up, and speak deterministic
            //    summary on the isolated `PlaybackSource::ApprovalPrompt` channel.
            if let AgentEvent::ApprovalRequested {
                turn_id,
                request_id,
                summary,
                ..
            } = &event
            {
                let matches_active_turn = guard.active_speech.as_ref().is_some_and(|s| {
                    matches!(&s.source, PlaybackSource::AssistantTurn { turn_id: t, .. } if t == turn_id)
                });

                let should_speak_prompt = if matches_active_turn {
                    let paused_snapshot =
                        self.snapshot_active_turn_progress_locked(&mut guard);
                    let active_ref = guard.active_speech.as_ref().unwrap();
                    let prev_gen = active_ref.generation;
                    let provenance = match &active_ref.source {
                        PlaybackSource::AssistantTurn { provenance, .. } => *provenance,
                        _ => InputProvenance::UserVoice,
                    };
                    let speech_context = active_ref
                        .speech_context
                        .clone()
                        .unwrap_or_else(|| TurnSpeechContext::new(turn_id.clone(), provenance));
                    let generated_prefix = active_ref.generated.clone();
                    let generated_prefix_bytes = generated_prefix.len();
                    let mode_override = active_ref.mode_override;
                    let speech_mode = active_ref.speech_mode;
                    let allow_follow_up = active_ref.allow_follow_up;

                    let _ = self.stop_speech_locked(&mut guard, false, &mut pre_events);
                    cancel_follow_up_locked(&mut guard, &mut pre_events);
                    if guard
                        .pending_router_init
                        .as_ref()
                        .is_some_and(|p| p.generation == prev_gen)
                    {
                        guard.pending_router_init = None;
                    }

                    guard.paused_turn_speech = Some(PausedTurnSpeechState {
                        turn_id: turn_id.clone(),
                        conversation_id: conversation_id.clone(),
                        request_id: request_id.clone(),
                        provenance,
                        mode_override,
                        speech_mode,
                        allow_follow_up,
                        speech_context,
                        generated_prefix,
                        generated_prefix_bytes,
                        prefix_spoken_until: paused_snapshot.spoken_until,
                        prefix_spoken_text: paused_snapshot.spoken_text,
                        prefix_spoken_extras: paused_snapshot.spoken_extras,
                    });

                    guard.config.safety_mode != OutputSafetyMode::Silent
                        && speech_mode != SpeechMode::Silent
                } else if let Some(paused) = guard.paused_turn_speech.as_mut()
                    && paused.turn_id == *turn_id
                {
                    paused.request_id = request_id.clone();
                    let paused_silent = paused.speech_mode == SpeechMode::Silent;
                    let _ = self.stop_speech_locked(&mut guard, false, &mut pre_events);
                    cancel_follow_up_locked(&mut guard, &mut pre_events);
                    guard.config.safety_mode != OutputSafetyMode::Silent && !paused_silent
                } else {
                    cancel_follow_up_locked(&mut guard, &mut pre_events);
                    guard.config.safety_mode == OutputSafetyMode::VoiceFirst
                };

                if should_speak_prompt {
                    let prompt_text = format_approval_prompt_text(summary);
                    if let Some(job) = self.start_approval_prompt_locked(
                        &mut guard,
                        turn_id.clone(),
                        request_id.clone(),
                        &prompt_text,
                        true,
                        media_activity,
                        &mut pre_events,
                    ) {
                        spawn_approval_tts = Some(job);
                    } else {
                        pre_events.push(VoiceOrchestratorEvent::ApprovalPromptFinished {
                            turn_id: turn_id.clone(),
                            request_id: request_id.clone(),
                        });
                        push_status_if_changed(&mut guard, media_activity, &mut pre_events);
                    }
                } else {
                    pre_events.push(VoiceOrchestratorEvent::ApprovalPromptFinished {
                        turn_id: turn_id.clone(),
                        request_id: request_id.clone(),
                    });
                    push_status_if_changed(&mut guard, media_activity, &mut pre_events);
                }
                (guard.speech_generation, CancellationToken::new(), true, false)
            } else if let AgentEvent::ApprovalResolved {
                turn_id,
                request_id,
                ..
            } = &event
            {
                // 2. ApprovalResolved: stop any playing ApprovalPrompt for this request/turn,
                //    then resume the paused AssistantTurn speech handle with preserved
                //    `generated_prefix_bytes` and prefix spoken records.
                let is_matching_approval_prompt = guard.active_speech.as_ref().is_some_and(|s| {
                    matches!(
                        &s.source,
                        PlaybackSource::ApprovalPrompt {
                            turn_id: t,
                            request_id: r,
                        } if r == request_id || t == turn_id
                    )
                });
                if is_matching_approval_prompt {
                    let _ = self.stop_speech_locked(&mut guard, false, &mut pre_events);
                }

                let matching_paused = guard
                    .paused_turn_speech
                    .as_ref()
                    .is_some_and(|p| p.turn_id == *turn_id);
                if matching_paused {
                    let paused = guard.paused_turn_speech.take().unwrap();
                    let effective_safety =
                        resolve_effective_safety(paused.mode_override, guard.config.safety_mode);
                    let initial_mode = if effective_safety == OutputSafetyMode::Silent
                        || (effective_safety == OutputSafetyMode::Auto
                            && paused.provenance != InputProvenance::UserVoice)
                    {
                        SpeechMode::Silent
                    } else {
                        paused.mode_override.unwrap_or(SpeechMode::Progressive)
                    };

                    guard.speech_generation += 1;
                    let speech_gen = guard.speech_generation;
                    let speech_cancel = self.inner.root_cancel.child_token();
                    let voice_settings = guard.config.voice_settings.clone();
                    guard.tts_backend = voice_settings.tts_backend;

                    let epoch = self
                        .inner
                        .deps
                        .playback
                        .playback_cursor()
                        .epoch
                        .max(guard.last_known_epoch);
                    let est_ms_per_char = SpeechRouterConfig::default().estimated_ms_per_char;
                    let mut handle = ActiveSpeechHandle::new(
                        speech_gen,
                        PlaybackSource::AssistantTurn {
                            turn_id: paused.turn_id.clone(),
                            provenance: paused.provenance,
                        },
                        paused.mode_override,
                        initial_mode,
                        speech_cancel,
                        epoch,
                        now_ms,
                        paused.allow_follow_up && initial_mode != SpeechMode::Silent,
                        est_ms_per_char,
                    );
                    handle.speech_context = Some(paused.speech_context.clone());
                    handle.generated = paused.generated_prefix.clone();
                    handle.generated_prefix_bytes = paused.generated_prefix_bytes;
                    handle.prefix_spoken_until = paused.prefix_spoken_until;
                    handle.prefix_spoken_text = paused.prefix_spoken_text.clone();
                    handle.prefix_spoken_extras = paused.prefix_spoken_extras.clone();

                    let turn_cancel = handle.turn_cancel.clone();
                    guard.active_speech = Some(handle);

                    let pending = PendingRouterInit {
                        generation: speech_gen,
                        ctx: paused.speech_context,
                        mode_override: paused.mode_override,
                        voice_settings,
                        resume_prefix: Some(ResumePrefixInit {
                            generated_prefix: paused.generated_prefix,
                            prefix_spoken_until: paused.prefix_spoken_until,
                            prefix_spoken_text: paused.prefix_spoken_text,
                            prefix_spoken_extras: paused.prefix_spoken_extras,
                        }),
                    };

                    if let Ok(mut router) = self.inner.router.try_lock() {
                        apply_router_init(&mut router, &pending, effective_safety, &self.inner.deps);
                        guard.pending_router_init = None;
                    } else {
                        guard.pending_router_init = Some(pending);
                    }

                    if initial_mode != SpeechMode::Silent {
                        spawn_resumed_status_hint = Some((speech_gen, turn_cancel));
                    }
                    push_status_if_changed(&mut guard, media_activity, &mut pre_events);
                } else {
                    push_status_if_changed(&mut guard, media_activity, &mut pre_events);
                }
                (guard.speech_generation, CancellationToken::new(), true, false)
            } else {
                // 3. Clean up `paused_turn_speech` and stop any active `ApprovalPrompt` (including
                //    hints or non-paused turns) when the turn reaches a terminal event (F2).
                if matches!(
                    event,
                    AgentEvent::TurnCompleted { .. }
                        | AgentEvent::TurnInterrupted { .. }
                        | AgentEvent::TurnFailed { .. }
                ) {
                    let ev_turn_id = event.turn_id();
                    let cleared_paused = !ev_turn_id.is_empty()
                        && guard
                            .paused_turn_speech
                            .as_ref()
                            .is_some_and(|p| p.turn_id == ev_turn_id);
                    if cleared_paused {
                        guard.paused_turn_speech = None;
                    }
                    let stop_approval_prompt = !ev_turn_id.is_empty()
                        && guard.active_speech.as_ref().is_some_and(|s| {
                            matches!(
                                &s.source,
                                PlaybackSource::ApprovalPrompt { turn_id: t, .. } if t == ev_turn_id
                            )
                        });
                    if stop_approval_prompt {
                        let _ = self.stop_speech_locked(&mut guard, false, &mut pre_events);
                    }
                    if cleared_paused || stop_approval_prompt {
                        cancel_follow_up_locked(&mut guard, &mut pre_events);
                        push_status_if_changed(&mut guard, media_activity, &mut pre_events);
                    }
                }

                // Auto-begin if `TurnStarted` arrives without an explicit `begin_voice_turn`.
                if let AgentEvent::TurnStarted { turn_id, .. } = &event {
                    let matches_active = guard.active_speech.as_ref().is_some_and(|s| {
                        matches!(&s.source, PlaybackSource::AssistantTurn { turn_id: t, .. } if t == turn_id)
                    });
                    if !matches_active {
                        let ctx =
                            TurnSpeechContext::new(turn_id.clone(), InputProvenance::UserTyped);
                        drop(guard);
                        self.begin_turn_with_context(ctx, None);
                        guard = self
                            .inner
                            .state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                    }
                }

                let Some(active) = guard.active_speech.as_mut() else {
                    if !pre_events.is_empty() {
                        drop(guard);
                        emit_events(&self.inner.event_tx, pre_events);
                    }
                    return;
                };
                let active_turn_id = match &active.source {
                    PlaybackSource::AssistantTurn { turn_id, .. } => turn_id.clone(),
                    PlaybackSource::ApprovalPrompt { .. } | PlaybackSource::ManualBlock { .. } => {
                        if !pre_events.is_empty() {
                            drop(guard);
                            emit_events(&self.inner.event_tx, pre_events);
                        }
                        return;
                    }
                };
                if !event.turn_id().is_empty() && event.turn_id() != active_turn_id {
                    if !pre_events.is_empty() {
                        drop(guard);
                        emit_events(&self.inner.event_tx, pre_events);
                    }
                    return;
                }

                let speech_gen = active.generation;

                // Mirror raw assistant markdown so sync barge-in snapshots always stay up to date.
                match &event {
                    AgentEvent::TurnInterrupted { .. } | AgentEvent::TurnFailed { .. } => {
                        active.allow_follow_up = false;
                        if guard
                            .paused_turn_speech
                            .as_ref()
                            .is_some_and(|p| p.turn_id == active_turn_id)
                        {
                            guard.paused_turn_speech = None;
                        }
                        let _ = self.stop_speech_locked(&mut guard, false, &mut pre_events);
                        cancel_follow_up_locked(&mut guard, &mut pre_events);
                        if guard
                            .pending_router_init
                            .as_ref()
                            .is_some_and(|p| p.generation == speech_gen)
                        {
                            guard.pending_router_init = None;
                        }
                        push_status_if_changed(&mut guard, media_activity, &mut pre_events);
                        (speech_gen, CancellationToken::new(), true, true)
                    }
                    _ => {
                        match &event {
                            AgentEvent::TurnStarted { .. } => {
                                if active.router_origin_ms == 0 {
                                    active.router_origin_ms = now_ms;
                                }
                            }
                            AgentEvent::BlockStarted {
                                block_id,
                                role,
                                kind,
                                initial_text,
                                ..
                            } if *role == BlockRole::Assistant && *kind == BlockKind::Markdown => {
                                active.active_markdown_blocks.insert(block_id.clone());
                                if !initial_text.is_empty() {
                                    active.generated.push_str(initial_text);
                                }
                            }
                            AgentEvent::BlockDelta {
                                block_id, delta, ..
                            } if active.active_markdown_blocks.contains(block_id) => {
                                if !delta.is_empty() {
                                    active.generated.push_str(delta);
                                }
                            }
                            AgentEvent::BlockCompleted { block_id, .. } => {
                                active.active_markdown_blocks.remove(block_id);
                            }
                            _ => {}
                        }
                        let tc = active.turn_cancel.clone();
                        (speech_gen, tc, false, false)
                    }
                }
            }
        };

        if !pre_events.is_empty() {
            emit_events(&self.inner.event_tx, pre_events);
        }
        if let Some((approval_gen, tts_config, speech_cancel, queue, epoch)) = spawn_approval_tts {
            self.spawn_tts_worker(approval_gen, tts_config, speech_cancel, queue, epoch);
        }
        if let Some((resumed_gen, tc)) = spawn_resumed_status_hint {
            self.spawn_status_hint_task(resumed_gen, tc);
        }
        if should_return {
            if notify_router_on_return {
                // Only notify router if no newer speech generation superseded this terminated turn.
                let mut router = self.inner.router.lock().await;
                let still_latest = {
                    let guard = self
                        .inner
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    !guard.shut_down && guard.speech_generation == speech_gen
                };
                if still_latest {
                    let _ = router
                        .on_agent_event(&event, CancellationToken::new())
                        .await;
                }
            }
            return;
        }

        let is_turn_completed = matches!(event, AgentEvent::TurnCompleted { .. });

        let actions = {
            let mut router = self.inner.router.lock().await;
            if !self.prepare_router_for_generation(&mut router, speech_gen) {
                return;
            }
            router.on_agent_event(&event, turn_cancel.clone()).await
        };

        self.apply_router_actions(speech_gen, actions, is_turn_completed);
    }

    /// Speaks a short non-fatal approval hint (e.g. when a spoken approval utterance was
    /// classified as `AmbiguousOrNoise`) on the isolated `ApprovalPrompt` channel without
    /// altering `paused_turn_speech`, emitting `SpeechInterrupted`, or resetting the approval
    /// timeout.
    pub fn speak_approval_hint(
        &self,
        turn_id: String,
        request_id: String,
        text: String,
    ) -> VoiceActionResult {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return VoiceActionResult::rejected("empty_hint");
        }
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();
        let spawn_job = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return VoiceActionResult::rejected("orchestrator_shut_down");
            }
            if guard.config.safety_mode == OutputSafetyMode::Silent {
                return VoiceActionResult::rejected("safety_mode_silent");
            }
            self.start_approval_prompt_locked(
                &mut guard,
                turn_id,
                request_id,
                trimmed,
                false,
                media_activity,
                &mut events,
            )
        };
        emit_events(&self.inner.event_tx, events);
        match spawn_job {
            Some((speech_gen, tts_config, speech_cancel, queue, epoch)) => {
                self.spawn_tts_worker(speech_gen, tts_config, speech_cancel, queue, epoch);
                VoiceActionResult::accepted()
            }
            None => VoiceActionResult::rejected("no_speakable_text"),
        }
    }

    /// Clears any paused approval-turn speech state (e.g. on emergency stop).
    pub fn clear_paused_turn_speech(&self) {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.paused_turn_speech = None;
    }

    /// Handles upstream `tokio::broadcast` lag (`RecvError::Lagged`) by immediately silencing
    /// active speech and preventing follow-up activation.
    pub fn on_stream_lagged(&self) {
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();
        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return;
            }
            if let Ok(mut router) = self.inner.router.try_lock() {
                let _ = router.on_stream_lagged();
            }
            if let Some(active) = guard.active_speech.as_mut()
                && matches!(active.source, PlaybackSource::AssistantTurn { .. })
            {
                active.allow_follow_up = false;
                let _ = self.stop_speech_locked(&mut guard, false, &mut events);
            }
            cancel_follow_up_locked(&mut guard, &mut events);
            push_status_if_changed(&mut guard, media_activity, &mut events);
        }
        emit_events(&self.inner.event_tx, events);
    }

    // ------------------------------------------------------------------------
    // Manual Block Read-Aloud (`speak_block`)
    // ------------------------------------------------------------------------

    /// Reads aloud a specific message card (`ManualBlock`) with strict isolation invariants:
    /// - Rejects blank `block_id`/`text` (`empty_block_or_text`) or non-speakable text
    ///   (`no_speakable_text`);
    /// - Interrupting a `ManualBlock` NEVER produces `SpeechInterrupted`;
    /// - Completing a `ManualBlock` NEVER opens a Follow-up window.
    pub fn speak_block(&self, block_id: String, text: String) -> VoiceActionResult {
        let trimmed_id = block_id.trim();
        let trimmed_text = text.trim();
        if trimmed_id.is_empty() || trimmed_text.is_empty() {
            return VoiceActionResult::rejected("empty_block_or_text");
        }

        let sanitizer = SpeakableSanitizer::default();
        let span = sanitizer.sanitize_str(trimmed_text);
        if span.spoken_text.trim().is_empty() {
            return VoiceActionResult::rejected("no_speakable_text");
        }

        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();

        let spawn_job = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return VoiceActionResult::rejected("orchestrator_shut_down");
            }

            let chunker_cfg = ChunkerConfig::from_voice_settings(&guard.config.voice_settings);
            let mut chunker = ProgressiveChunker::new(format!("block-{trimmed_id}"), chunker_cfg);
            let mut segments = chunker.push_sanitized(&span.spoken_text, &span.anchors);
            if let Some(last) = chunker.flush() {
                segments.push(last);
            }
            if segments.is_empty() {
                return VoiceActionResult::rejected("no_speakable_text");
            }

            // Stop any existing speech (reporting interruption ONLY if it was an AssistantTurn)
            // and cancel any active Follow-up window.
            let _ = self.stop_speech_locked(&mut guard, true, &mut events);
            cancel_follow_up_locked(&mut guard, &mut events);

            guard.speech_generation += 1;
            let speech_gen = guard.speech_generation;
            let speech_cancel = self.inner.root_cancel.child_token();
            guard.tts_backend = guard.config.voice_settings.tts_backend;

            let now_ms = self.inner.deps.clock.now_ms();
            let epoch = self
                .inner
                .deps
                .playback
                .playback_cursor()
                .epoch
                .max(guard.last_known_epoch);

            let queue = Arc::new(TtsSegmentQueue::new());
            let mut handle = ActiveSpeechHandle::new(
                speech_gen,
                PlaybackSource::ManualBlock {
                    block_id: trimmed_id.to_owned(),
                },
                Some(SpeechMode::Verbatim),
                SpeechMode::Verbatim,
                speech_cancel.clone(),
                epoch,
                now_ms,
                false,
                SpeechRouterConfig::default().estimated_ms_per_char,
            );
            handle.turn_completed = true;
            handle.tts_active = true;
            handle.tts_worker_spawned = true;
            handle.tts_queue = Some(Arc::clone(&queue));

            for seg in segments {
                handle.record_emitted_segment(seg.clone(), SpeechMode::Verbatim, now_ms);
                queue.push_segment(seg, SpeechMode::Verbatim);
            }
            queue.request_flush();

            let tts_config = build_tts_config(&guard.config, guard.last_language_hint.clone());

            guard.active_speech = Some(handle);
            push_status_if_changed(&mut guard, media_activity, &mut events);

            (speech_gen, tts_config, speech_cancel, queue, epoch)
        };

        emit_events(&self.inner.event_tx, events);

        let (speech_gen, tts_config, speech_cancel, queue, epoch) = spawn_job;
        self.spawn_tts_worker(speech_gen, tts_config, speech_cancel, queue, epoch);

        VoiceActionResult::accepted()
    }

    // ------------------------------------------------------------------------
    // Explicit Controls & Graceful Shutdown
    // ------------------------------------------------------------------------

    /// Immediately stops active speech and Follow-up, clears playback and captions, and returns
    /// a [`SpeechInterruptionReport`] ONLY when an `AssistantTurn` was interrupted.
    pub fn stop_speech(&self) -> Option<SpeechInterruptionReport> {
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();
        let report = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            cancel_follow_up_locked(&mut guard, &mut events);
            let had_active_speech = guard.active_speech.is_some();
            let report = self.stop_speech_locked(&mut guard, true, &mut events);
            if !had_active_speech
                && let Ok(epoch) = self.inner.deps.playback.clear_playback()
            {
                guard.last_known_epoch = epoch;
            }
            push_status_if_changed(&mut guard, media_activity, &mut events);
            report
        };
        emit_events(&self.inner.event_tx, events);
        report
    }

    /// Cancels an active Follow-up window (and any Follow-up STT capture). Returns `true` if a
    /// Follow-up window was active.
    pub fn cancel_follow_up(&self) -> bool {
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();
        let cancelled = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let cancelled = cancel_follow_up_locked(&mut guard, &mut events);
            if cancelled {
                push_status_if_changed(&mut guard, media_activity, &mut events);
            }
            cancelled
        };
        emit_events(&self.inner.event_tx, events);
        cancelled
    }

    /// Gracefully shuts down all internal tasks within `timeout`, cancelling the root token and
    /// clearing playback immediately. Idempotent and leak-free.
    pub async fn shutdown(&self, timeout: Duration) {
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();

        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !guard.shut_down {
                guard.shut_down = true;
                guard.ready = false;
                self.inner.root_cancel.cancel();

                cancel_stt_locked(&mut guard);
                cancel_follow_up_locked(&mut guard, &mut events);
                guard.paused_turn_speech = None;
                let _ = self.stop_speech_locked(&mut guard, false, &mut events);
                if let Ok(epoch) = self.inner.deps.playback.clear_playback() {
                    guard.last_known_epoch = epoch;
                }
                push_status_if_changed(&mut guard, media_activity, &mut events);
            }
        }

        emit_events(&self.inner.event_tx, events);

        let handles: Vec<JoinHandle<()>> = {
            let mut tasks = self
                .inner
                .tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *tasks)
        };

        if handles.is_empty() {
            return;
        }

        let mut remaining = handles;
        let wait_fut = async {
            for handle in &mut remaining {
                let _ = handle.await;
            }
        };

        if tokio::time::timeout(timeout, wait_fut).await.is_err() {
            for handle in &remaining {
                if !handle.is_finished() {
                    handle.abort();
                }
            }
            // Brief yield so aborted tasks unwind cleanly.
            tokio::task::yield_now().await;
        }
    }

    // ------------------------------------------------------------------------
    // Internal Orchestration Helpers
    // ------------------------------------------------------------------------

    fn register_task(&self, handle: JoinHandle<()>) {
        if self.inner.root_cancel.is_cancelled() {
            handle.abort();
            return;
        }
        let mut guard = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.inner.root_cancel.is_cancelled() {
            handle.abort();
            return;
        }
        guard.retain(|h| !h.is_finished());
        guard.push(handle);
    }

    /// Validates that `speech_gen` is still the active speech generation after acquiring the
    /// `router` async lock, and lazily applies any matching `pending_router_init` using the
    /// latest `config.safety_mode`. Returns `false` if this generation is stale or shut down.
    fn prepare_router_for_generation(
        &self,
        router: &mut ProgressiveSpeechRouter,
        speech_gen: u64,
    ) -> bool {
        let mut events = Vec::new();
        let media_activity = self.inner.deps.media_probe.probe();
        let now_ms = self.inner.deps.clock.now_ms();
        let valid = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return false;
            }
            let matches = guard
                .active_speech
                .as_ref()
                .is_some_and(|s| s.generation == speech_gen);
            if !matches {
                return false;
            }
            if guard
                .pending_router_init
                .as_ref()
                .is_some_and(|p| p.generation == speech_gen)
            {
                let pending = guard.pending_router_init.take().unwrap();
                let effective_safety =
                    resolve_effective_safety(pending.mode_override, guard.config.safety_mode);
                apply_router_init(router, &pending, effective_safety, &self.inner.deps);
                if let Some(active) = guard.active_speech.as_mut() {
                    active.router_origin_ms = now_ms;
                    if effective_safety == OutputSafetyMode::Silent {
                        active.speech_mode = SpeechMode::Silent;
                        active.allow_follow_up = false;
                    }
                }
                push_status_if_changed(&mut guard, media_activity, &mut events);
            }
            // [LOW-2] Keep active router's `max_status_hints` synchronized with live settings
            // even if `update_settings`'s `try_lock()` contended with an in-flight event.
            let live_max_hints = SpeechRouterConfig::from_settings(
                guard.config.safety_mode,
                &guard.config.voice_settings,
            )
            .max_status_hints;
            router.set_max_status_hints(live_max_hints);
            true
        };
        if !events.is_empty() {
            emit_events(&self.inner.event_tx, events);
        }
        valid
    }

    fn snapshot_active_turn_progress_locked(
        &self,
        guard: &mut OrchestratorState,
    ) -> SpokenProgressSnapshot {
        let Some(active) = guard.active_speech.as_mut() else {
            return SpokenProgressSnapshot::default();
        };
        let cursor = self.inner.deps.playback.playback_cursor();
        let effective_cursor: Option<PlaybackCursor> = if let Some(cur_id) =
            cursor.segment_id.as_deref()
        {
            if active.segment_index.contains_key(cur_id) {
                active.mark_segments_before_completed(cur_id);
                Some(cursor.clone())
            } else {
                None
            }
        } else if cursor.epoch == active.playback_epoch {
            if let Some(prev_id) = active.active_segment_id.clone() {
                active.mark_segments_before_completed(&prev_id);
                let prev_info = active
                    .segment_index
                    .get(&prev_id)
                    .and_then(|&idx| active.emitted_segments.get(idx))
                    .map(|r| (r.synthesis_complete, r.pushed_duration_ms));
                match prev_info {
                    Some((true, _)) => {
                        active.mark_segment_completed(&prev_id);
                        None
                    }
                    Some((false, pushed_ms)) if pushed_ms > 0 => Some(PlaybackCursor {
                        segment_id: Some(prev_id),
                        epoch: cursor.epoch,
                        played_ms: pushed_ms,
                        is_playing: false,
                    }),
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };

        // F1: If `pending_router_init` has not yet been applied for this active generation
        // (e.g. a second ApprovalRequested arrives right after ApprovalResolved before any
        // BlockDelta acquires the router lock), fall back directly to `active`'s own snapshot
        // so `prefix_spoken_until` / `prefix_spoken_text` are never lost to stale router state.
        let router_stale_for_gen = guard
            .pending_router_init
            .as_ref()
            .is_some_and(|p| p.generation == active.generation);

        if !router_stale_for_gen
            && let Ok(mut router) = self.inner.router.try_lock()
        {
            for rec in &active.emitted_segments {
                if rec.synthesis_complete && rec.pushed_duration_ms > 0 {
                    router.register_segment_duration_ms(
                        &rec.segment.segment_id,
                        rec.pushed_duration_ms,
                    );
                }
            }
            router.compute_spoken_snapshot(effective_cursor.as_ref(), &active.completed_segments)
        } else {
            active.compute_fallback_snapshot(effective_cursor.as_ref())
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_approval_prompt_locked(
        &self,
        guard: &mut OrchestratorState,
        turn_id: String,
        request_id: String,
        prompt_text: &str,
        emit_finished_on_end: bool,
        media_activity: MediaActivity,
        events: &mut Vec<VoiceOrchestratorEvent>,
    ) -> Option<(u64, TtsSessionConfig, CancellationToken, Arc<TtsSegmentQueue>, u64)> {
        let sanitizer = SpeakableSanitizer::default();
        let span = sanitizer.sanitize_str(prompt_text);
        let spoken = span.spoken_text.trim().to_owned();
        if spoken.is_empty() {
            return None;
        }

        let _ = self.stop_speech_locked(guard, false, events);
        cancel_follow_up_locked(guard, events);

        guard.speech_generation += 1;
        let speech_gen = guard.speech_generation;
        let speech_cancel = self.inner.root_cancel.child_token();
        guard.tts_backend = guard.config.voice_settings.tts_backend;

        let now_ms = self.inner.deps.clock.now_ms();
        let epoch = self
            .inner
            .deps
            .playback
            .playback_cursor()
            .epoch
            .max(guard.last_known_epoch);

        let queue = Arc::new(TtsSegmentQueue::new());
        let mut handle = ActiveSpeechHandle::new(
            speech_gen,
            PlaybackSource::ApprovalPrompt {
                turn_id: turn_id.clone(),
                request_id: request_id.clone(),
            },
            Some(SpeechMode::Verbatim),
            SpeechMode::Verbatim,
            speech_cancel.clone(),
            epoch,
            now_ms,
            false,
            SpeechRouterConfig::default().estimated_ms_per_char,
        );
        handle.turn_completed = true;
        handle.tts_active = true;
        handle.tts_worker_spawned = true;
        handle.tts_queue = Some(Arc::clone(&queue));
        handle.emit_approval_finished_on_end = emit_finished_on_end;

        let seg = SpeechSegment {
            segment_id: format!("approval-{request_id}-g{speech_gen}"),
            turn_id,
            spoken_text: spoken,
            kind: SegmentKind::StatusHint,
            source: None,
            anchors: Vec::new(),
        };
        handle.record_emitted_segment(seg.clone(), SpeechMode::Verbatim, now_ms);
        queue.push_segment(seg, SpeechMode::Verbatim);
        queue.request_flush();

        let tts_config = build_tts_config(&guard.config, guard.last_language_hint.clone());
        guard.active_speech = Some(handle);
        push_status_if_changed(guard, media_activity, events);

        Some((speech_gen, tts_config, speech_cancel, queue, epoch))
    }

    fn stop_speech_locked(
        &self,
        guard: &mut OrchestratorState,
        emit_interrupted: bool,
        events: &mut Vec<VoiceOrchestratorEvent>,
    ) -> Option<SpeechInterruptionReport> {
        let mut active = guard.active_speech.take()?;

        // Snapshot playback cursor BEFORE clearing playback.
        let cursor = self.inner.deps.playback.playback_cursor();

        // Cancel synthesis, queues, and turn tickers atomically.
        active.turn_cancel.cancel();
        active.cancel.cancel();
        if let Some(q) = &active.tts_queue {
            q.close();
        }

        // Immediately clear playback sink.
        if let Ok(new_epoch) = self.inner.deps.playback.clear_playback() {
            guard.last_known_epoch = new_epoch;
        }

        if let PlaybackSource::ApprovalPrompt {
            turn_id,
            request_id,
        } = &active.source
            && active.emit_approval_finished_on_end
            && !guard.shut_down
        {
            events.push(VoiceOrchestratorEvent::ApprovalPromptFinished {
                turn_id: turn_id.clone(),
                request_id: request_id.clone(),
            });
        }

        // Compute conservative interruption report ONLY for AssistantTurn when requested and
        // speech was actually active or had emitted segments (never for ApprovalPrompt or ManualBlock).
        let assistant_turn_id = match &active.source {
            PlaybackSource::AssistantTurn { turn_id, .. } => Some(turn_id.clone()),
            PlaybackSource::ApprovalPrompt { .. } | PlaybackSource::ManualBlock { .. } => None,
        };
        let report = if emit_interrupted
            && (active.tts_active || active.had_speakable_segments)
            && let Some(turn_id) = assistant_turn_id
        {
            // Reconcile inter-segment gaps and intra-segment underruns on the same epoch.
            let effective_cursor: Option<PlaybackCursor> = if let Some(cur_id) =
                cursor.segment_id.as_deref()
            {
                if active.segment_index.contains_key(cur_id) {
                    active.mark_segments_before_completed(cur_id);
                    Some(cursor.clone())
                } else {
                    None
                }
            } else if cursor.epoch == active.playback_epoch {
                if let Some(prev_id) = active.active_segment_id.clone() {
                    active.mark_segments_before_completed(&prev_id);
                    let prev_info = active
                        .segment_index
                        .get(&prev_id)
                        .and_then(|&idx| active.emitted_segments.get(idx))
                        .map(|r| (r.synthesis_complete, r.pushed_duration_ms));
                    match prev_info {
                        Some((true, _)) => {
                            active.mark_segment_completed(&prev_id);
                            None
                        }
                        Some((false, pushed_ms)) if pushed_ms > 0 => Some(PlaybackCursor {
                            segment_id: Some(prev_id),
                            epoch: cursor.epoch,
                            played_ms: pushed_ms,
                            is_playing: false,
                        }),
                        _ => None,
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let router_stale_for_gen = guard
                .pending_router_init
                .as_ref()
                .is_some_and(|p| p.generation == active.generation);

            let snapshot = if !router_stale_for_gen
                && let Ok(mut router) = self.inner.router.try_lock()
            {
                // Flush all finalized segment durations to router before computing snapshot.
                for rec in &active.emitted_segments {
                    if rec.synthesis_complete && rec.pushed_duration_ms > 0 {
                        router.register_segment_duration_ms(
                            &rec.segment.segment_id,
                            rec.pushed_duration_ms,
                        );
                    }
                }
                router.compute_spoken_snapshot(
                    effective_cursor.as_ref(),
                    &active.completed_segments,
                )
            } else {
                active.compute_fallback_snapshot(effective_cursor.as_ref())
            };
            let report = SpeechInterruptionReport {
                turn_id: turn_id.clone(),
                spoken_until: snapshot.spoken_until,
                spoken_text: snapshot.spoken_text,
                spoken_extras: snapshot.spoken_extras,
            };
            events.push(VoiceOrchestratorEvent::SpeechInterrupted(report.clone()));
            Some(report)
        } else {
            None
        };

        if guard.last_emitted_caption.is_some() || active.caption.is_some() {
            guard.last_emitted_caption = None;
            events.push(VoiceOrchestratorEvent::CaptionChanged { caption: None });
        }

        guard.tts_backend = guard.config.voice_settings.tts_backend;
        report
    }

    fn apply_router_actions(
        &self,
        speech_gen: u64,
        actions: Vec<RouterAction>,
        is_turn_completed: bool,
    ) {
        let mut events = Vec::new();
        let mut spawn_tts = None;
        let media_activity = self.inner.deps.media_probe.probe();

        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return;
            }
            let state = &mut *guard;
            let Some(active) = state.active_speech.as_mut() else {
                return;
            };
            if active.generation != speech_gen {
                return;
            }

            let mut stop_requested = false;
            for action in actions {
                match action {
                    RouterAction::PlanUpdated { mode, .. } => {
                        let effective = active.effective_mode(mode);
                        active.speech_mode = effective;
                        if effective == SpeechMode::Silent {
                            active.allow_follow_up = false;
                            if active.caption.take().is_some()
                                || state.last_emitted_caption.is_some()
                            {
                                state.last_emitted_caption = None;
                                events
                                    .push(VoiceOrchestratorEvent::CaptionChanged { caption: None });
                            }
                        }
                    }
                    RouterAction::EmitSegment { segment, mode } => {
                        let effective_mode = active.effective_mode(mode);
                        active.speech_mode = effective_mode;
                        let now_ms = self.inner.deps.clock.now_ms();
                        active.record_emitted_segment(segment.clone(), effective_mode, now_ms);

                        let queue = active
                            .tts_queue
                            .get_or_insert_with(|| Arc::new(TtsSegmentQueue::new()))
                            .clone();
                        queue.push_segment(segment, effective_mode);
                        active.tts_active = true;

                        if !active.tts_worker_spawned {
                            active.tts_worker_spawned = true;
                            let tts_config =
                                build_tts_config(&state.config, state.last_language_hint.clone());
                            let epoch = self
                                .inner
                                .deps
                                .playback
                                .playback_cursor()
                                .epoch
                                .max(state.last_known_epoch);
                            active.playback_epoch = epoch;
                            spawn_tts = Some((
                                speech_gen,
                                tts_config,
                                active.cancel.clone(),
                                queue,
                                epoch,
                            ));
                        }
                    }
                    RouterAction::StopSpeech { .. } => {
                        active.allow_follow_up = false;
                        stop_requested = true;
                    }
                }
            }

            if stop_requested {
                let _ = self.stop_speech_locked(state, false, &mut events);
                push_status_if_changed(state, media_activity, &mut events);
            } else {
                if is_turn_completed
                    && let Some(active) = state.active_speech.as_mut()
                    && active.generation == speech_gen
                {
                    active.turn_completed = true;
                    active.turn_cancel.cancel();
                    if let Some(queue) = &active.tts_queue {
                        queue.request_flush();
                    } else {
                        // Turn finished with zero speakable segments -> cleanly clear active turn.
                        state.active_speech = None;
                    }
                }
                push_status_if_changed(state, media_activity, &mut events);
            }
        }

        emit_events(&self.inner.event_tx, events);

        if let Some((speech_gen, tts_config, speech_cancel, queue, epoch)) = spawn_tts {
            self.spawn_tts_worker(speech_gen, tts_config, speech_cancel, queue, epoch);
        }
    }

    // ------------------------------------------------------------------------
    // Background Tasks (STT, Status-Hint Ticker, TTS + Playback Pump, Follow-up Timer)
    // ------------------------------------------------------------------------

    fn spawn_stt_worker(
        &self,
        generation: u64,
        source: TranscriptSource,
        stt_config: SttSessionConfig,
        cancel: CancellationToken,
        input_queue: Arc<SttInputQueue>,
    ) {
        let inner = Arc::clone(&self.inner);
        let handle = tokio::spawn(async move {
            let startup_timeout = Duration::from_millis(stt_config.startup_timeout_ms.max(1));
            let finalize_timeout = Duration::from_millis(stt_config.finalize_timeout_ms.max(1));
            let open_cancel = cancel.child_token();

            // 1. Open STT session bounded by VoiceClock startup timeout.
            let open_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(VoiceError::Cancelled),
                res = inner.deps.stt.open(stt_config, cancel.clone()) => res,
                timed_out = inner.deps.clock.sleep(startup_timeout, open_cancel.clone()) => {
                    if timed_out {
                        Err(VoiceError::StartupTimeout {
                            timeout_ms: startup_timeout.as_millis() as u64,
                        })
                    } else {
                        Err(VoiceError::Cancelled)
                    }
                }
            };
            open_cancel.cancel();

            let mut session = match open_res {
                Ok(s) => s,
                Err(VoiceError::Cancelled) => {
                    finish_stt_state(&inner, generation, source, None, None, None, false);
                    return;
                }
                Err(err) => {
                    let code = match err {
                        VoiceError::StartupTimeout { .. } => "stt_startup_timeout",
                        _ => "stt_open_failed",
                    };
                    let msg = redact_error_with_state(&inner, &err);
                    finish_stt_state(
                        &inner,
                        generation,
                        source,
                        None,
                        None,
                        Some((RuntimeNoticeLevel::Error, code.to_owned(), msg)),
                        false,
                    );
                    return;
                }
            };

            // 2. Drive bidirectional audio push + transcript receive loop.
            let mut stable_text = String::new();
            let mut provisional_text = String::new();
            let mut language_code: Option<String> = None;
            let mut input_finished = false;
            let mut emitted_non_empty_draft = false;
            let finalize_cancel = cancel.child_token();
            let mut finalize_sleep: Option<BoxFuture<'_, bool>> = None;
            let mut terminal_notice: Option<(RuntimeNoticeLevel, String, String)> = None;
            let mut aborted = false;

            loop {
                if cancel.is_cancelled() {
                    let _ = session.cancel().await;
                    aborted = true;
                    break;
                }

                enum Step {
                    Queue(SttQueueItem),
                    Event(Result<Option<TranscriptEvent>, VoiceError>),
                    FinalizeTimeout(bool),
                }

                let step = if !input_finished {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            let _ = session.cancel().await;
                            aborted = true;
                            break;
                        }
                        item = input_queue.next_item(&cancel) => Step::Queue(item),
                        ev = session.next_event() => Step::Event(ev),
                    }
                } else {
                    let sleep_fut = finalize_sleep.get_or_insert_with(|| {
                        inner
                            .deps
                            .clock
                            .sleep(finalize_timeout, finalize_cancel.clone())
                    });
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            let _ = session.cancel().await;
                            aborted = true;
                            break;
                        }
                        ev = session.next_event() => Step::Event(ev),
                        timed_out = sleep_fut => Step::FinalizeTimeout(timed_out),
                    }
                };

                match step {
                    Step::Queue(SttQueueItem::Audio(pcm)) => {
                        if let Err(err) = session.push_audio_16k(&pcm).await {
                            if !matches!(err, VoiceError::Cancelled) && !cancel.is_cancelled() {
                                let msg = redact_error_with_state(&inner, &err);
                                terminal_notice = Some((
                                    RuntimeNoticeLevel::Error,
                                    "stt_push_failed".to_owned(),
                                    msg,
                                ));
                            }
                            aborted = true;
                            break;
                        }
                    }
                    Step::Queue(SttQueueItem::Finish) => {
                        input_finished = true;
                        if let Err(err) = session.finish_input().await {
                            if !matches!(err, VoiceError::Cancelled) && !cancel.is_cancelled() {
                                let msg = redact_error_with_state(&inner, &err);
                                terminal_notice = Some((
                                    RuntimeNoticeLevel::Error,
                                    "stt_finish_failed".to_owned(),
                                    msg,
                                ));
                            }
                            aborted = true;
                            break;
                        }
                    }
                    Step::Queue(SttQueueItem::Closed) => {
                        let _ = session.cancel().await;
                        aborted = true;
                        break;
                    }
                    Step::Event(Ok(Some(TranscriptEvent::Partial { text }))) => {
                        provisional_text = text;
                        if is_stt_gen_current(&inner, generation) && !cancel.is_cancelled() {
                            if !stable_text.is_empty() || !provisional_text.is_empty() {
                                emitted_non_empty_draft = true;
                            }
                            let _ = inner.event_tx.send(VoiceOrchestratorEvent::DraftUpdated {
                                source,
                                stable_text: stable_text.clone(),
                                provisional_text: provisional_text.clone(),
                            });
                        }
                    }
                    Step::Event(Ok(Some(TranscriptEvent::Final {
                        text,
                        language_code: lang,
                    }))) => {
                        append_transcript_piece(&mut stable_text, &text);
                        provisional_text.clear();
                        if lang.is_some() {
                            language_code = lang;
                        }
                        if is_stt_gen_current(&inner, generation) && !cancel.is_cancelled() {
                            if !stable_text.is_empty() {
                                emitted_non_empty_draft = true;
                            }
                            let _ = inner.event_tx.send(VoiceOrchestratorEvent::DraftUpdated {
                                source,
                                stable_text: stable_text.clone(),
                                provisional_text: String::new(),
                            });
                        }
                    }
                    Step::Event(Ok(Some(TranscriptEvent::EndOfTurn))) | Step::Event(Ok(None)) => {
                        break;
                    }
                    Step::Event(Err(VoiceError::Cancelled)) => {
                        aborted = true;
                        break;
                    }
                    Step::Event(Err(err)) => {
                        if !cancel.is_cancelled() {
                            let msg = redact_error_with_state(&inner, &err);
                            terminal_notice = Some((
                                RuntimeNoticeLevel::Error,
                                "stt_stream_error".to_owned(),
                                msg,
                            ));
                        }
                        aborted = true;
                        break;
                    }
                    Step::FinalizeTimeout(timed_out) => {
                        finalize_sleep = None;
                        if timed_out && !cancel.is_cancelled() {
                            let _ = session.cancel().await;
                            if stable_text.trim().is_empty() {
                                terminal_notice = Some((
                                    RuntimeNoticeLevel::Warning,
                                    "stt_finalize_timeout".to_owned(),
                                    format!(
                                        "STT finalization timed out after {}ms",
                                        finalize_timeout.as_millis()
                                    ),
                                ));
                            }
                            break;
                        }
                    }
                }
            }

            finalize_cancel.cancel();

            if aborted || cancel.is_cancelled() {
                finish_stt_state(
                    &inner,
                    generation,
                    source,
                    None,
                    None,
                    terminal_notice,
                    emitted_non_empty_draft,
                );
            } else {
                finish_stt_state(
                    &inner,
                    generation,
                    source,
                    Some(stable_text),
                    language_code,
                    terminal_notice,
                    false,
                );
            }
        });

        self.register_task(handle);
    }

    fn spawn_status_hint_task(&self, speech_gen: u64, turn_cancel: CancellationToken) {
        let (delay_ms, repeat_ms, max_hints, fallback_poll_ms) = {
            let guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let cfg = SpeechRouterConfig::from_settings(
                guard.config.safety_mode,
                &guard.config.voice_settings,
            );
            (
                cfg.status_hint_delay_ms,
                cfg.status_hint_repeat_ms,
                cfg.max_status_hints.min(2),
                guard.config.cursor_poll_interval_ms.max(1),
            )
        };
        if max_hints == 0 {
            return;
        }

        let orchestrator = self.clone();
        let handle = tokio::spawn(async move {
            loop {
                if turn_cancel.is_cancelled() {
                    break;
                }

                // Read current turn timing & permanent-stop conditions under short state lock.
                let schedule = {
                    let guard = orchestrator
                        .inner
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if guard.shut_down || !guard.config.voice_settings.status_hints_enabled {
                        None
                    } else if let Some(active) = guard.active_speech.as_ref()
                        && active.generation == speech_gen
                        && !active.turn_completed
                        && !active.has_verbatim_segment()
                    {
                        let hints = active.status_hints_emitted();
                        if hints >= max_hints {
                            None
                        } else {
                            let target_ms = match active.last_status_hint_at_ms {
                                None => active.router_origin_ms.saturating_add(delay_ms),
                                Some(prev) => prev.saturating_add(repeat_ms),
                            };
                            Some(target_ms)
                        }
                    } else {
                        None
                    }
                };

                let Some(target_ms) = schedule else {
                    break;
                };

                let now_ms = orchestrator.inner.deps.clock.now_ms();
                if now_ms < target_ms {
                    let wait_ms = target_ms.saturating_sub(now_ms);
                    if !orchestrator
                        .inner
                        .deps
                        .clock
                        .sleep(Duration::from_millis(wait_ms), turn_cancel.clone())
                        .await
                    {
                        break;
                    }
                    continue;
                }

                // Acquire router lock, verify generation / apply deferred init, and poll status hint.
                enum PollOutcome {
                    Emit(RouterAction),
                    PermanentlyDone,
                    NotDueYet,
                }

                let outcome = {
                    let mut router = orchestrator.inner.router.lock().await;
                    if !orchestrator.prepare_router_for_generation(&mut router, speech_gen)
                        || router.lane() == SpeechLane::Silent
                        || router.is_silenced_by_lag()
                    {
                        PollOutcome::PermanentlyDone
                    } else if let Some(action) = router.poll_status_hint() {
                        PollOutcome::Emit(action)
                    } else {
                        PollOutcome::NotDueYet
                    }
                };

                match outcome {
                    PollOutcome::Emit(action) => {
                        orchestrator.apply_router_actions(speech_gen, vec![action], false);
                    }
                    PollOutcome::PermanentlyDone => break,
                    PollOutcome::NotDueYet => {
                        // Either `router_origin_ms` shifted (e.g. `TurnStarted` at t > 0 after
                        // `clock == 0` init, or deferred `pending_router_init`), or an inline
                        // hint just fired concurrently: check updated target before sleeping.
                        let next_wait_ms = {
                            let guard = orchestrator
                                .inner
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            let Some(active) = guard.active_speech.as_ref() else {
                                break;
                            };
                            if active.generation != speech_gen
                                || active.turn_completed
                                || active.has_verbatim_segment()
                                || active.status_hints_emitted() >= max_hints
                            {
                                break;
                            }
                            let now = orchestrator.inner.deps.clock.now_ms();
                            let next_target = match active.last_status_hint_at_ms {
                                None => active.router_origin_ms.saturating_add(delay_ms),
                                Some(prev) => prev.saturating_add(repeat_ms),
                            };
                            let diff = next_target.saturating_sub(now);
                            if diff > 0 { diff } else { fallback_poll_ms }
                        };
                        if !orchestrator
                            .inner
                            .deps
                            .clock
                            .sleep(Duration::from_millis(next_wait_ms), turn_cancel.clone())
                            .await
                        {
                            break;
                        }
                    }
                }
            }
        });
        self.register_task(handle);
    }

    fn spawn_tts_worker(
        &self,
        speech_gen: u64,
        tts_config: TtsSessionConfig,
        cancel: CancellationToken,
        queue: Arc<TtsSegmentQueue>,
        playback_epoch: u64,
    ) {
        let orchestrator = self.clone();
        let handle = tokio::spawn(async move {
            let inner = Arc::clone(&orchestrator.inner);
            let mut using_fallback = false;
            let mut pending: VecDeque<(SpeechSegment, SpeechMode)> = VecDeque::new();
            let mut in_flight: VecDeque<(SpeechSegment, SpeechMode)> = VecDeque::new();
            let mut flush_received = false;
            let mut last_pushed_segment: Option<(String, u64)> = None;
            let mut speech_failed = false;

            'provider_loop: loop {
                if cancel.is_cancelled() {
                    return;
                }

                let provider: Arc<dyn TtsProvider> = if using_fallback {
                    match &inner.deps.fallback_tts {
                        Some(fb) => Arc::clone(fb),
                        None => {
                            speech_failed = true;
                            break 'provider_loop;
                        }
                    }
                } else {
                    Arc::clone(&inner.deps.primary_tts)
                };

                let session_cancel = cancel.child_token();
                let open_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    res = provider.open_session(tts_config.clone(), session_cancel.clone()) => res,
                };
                let mut session: Box<dyn TtsStreamSession> = match open_res {
                    Ok(s) => s,
                    Err(err) => {
                        if cancel.is_cancelled() {
                            return;
                        }
                        if matches!(err, VoiceError::Cancelled) {
                            // Never trigger fallback on VoiceError::Cancelled; cleanly clear state.
                            orchestrator.finish_speech_run(speech_gen, false);
                            return;
                        }
                        if try_activate_fallback(
                            &inner,
                            speech_gen,
                            &mut using_fallback,
                            &err,
                        ) {
                            continue 'provider_loop;
                        }
                        emit_tts_terminal_failure(&inner, speech_gen, &err);
                        speech_failed = true;
                        break 'provider_loop;
                    }
                };

                let routing = session.output_routing();
                let mut session_flushed = false;

                // Drain any pending segments (including segments recovered from primary failure).
                let mut enqueue_err: Option<VoiceError> = None;
                while let Some((seg, mode)) = pending.pop_front() {
                    if let Err(err) = session.enqueue_segment(seg.clone()).await {
                        pending.push_front((seg, mode));
                        enqueue_err = Some(err);
                        break;
                    }
                    in_flight.push_back((seg, mode));
                }
                if enqueue_err.is_none() && flush_received && !session_flushed {
                    session_flushed = true;
                    if let Err(err) = session.flush().await {
                        enqueue_err = Some(err);
                    }
                }

                if let Some(err) = enqueue_err {
                    let _ = session.cancel().await;
                    if cancel.is_cancelled() {
                        return;
                    }
                    if matches!(err, VoiceError::Cancelled) {
                        orchestrator.finish_speech_run(speech_gen, false);
                        return;
                    }
                    requeue_in_flight(&mut in_flight, &mut pending);
                    if try_activate_fallback(&inner, speech_gen, &mut using_fallback, &err) {
                        continue 'provider_loop;
                    }
                    emit_tts_terminal_failure(&inner, speech_gen, &err);
                    speech_failed = true;
                    break 'provider_loop;
                }

                let poll_ms = {
                    inner
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .config
                        .cursor_poll_interval_ms
                        .max(1)
                };
                let poll_cancel = cancel.child_token();
                let mut poll_sleep: Option<BoxFuture<'_, bool>> = None;

                // Pump incoming segments into `session` while consuming synthesized chunks into
                // `PlaybackSink`, and polling `playback_cursor()` on `VoiceClock` so L1 captions
                // switch seamlessly across segments even before `TurnCompleted` arrives.
                let session_error: Option<VoiceError> = loop {
                    if cancel.is_cancelled() {
                        let _ = session.cancel().await;
                        poll_cancel.cancel();
                        return;
                    }

                    enum PumpStep {
                        Queue(TtsQueueMsg),
                        Chunk(Result<Option<crate::types::TtsAudioChunk>, VoiceError>),
                        CursorPoll(bool),
                    }

                    let has_unconfirmed_playback = last_pushed_segment.is_some();

                    let step = match (!flush_received, has_unconfirmed_playback) {
                        (true, true) => {
                            let sleep_fut = poll_sleep.get_or_insert_with(|| {
                                inner
                                    .deps
                                    .clock
                                    .sleep(Duration::from_millis(poll_ms), poll_cancel.clone())
                            });
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    let _ = session.cancel().await;
                                    poll_cancel.cancel();
                                    return;
                                }
                                msg = queue.next_msg(&cancel) => PumpStep::Queue(msg),
                                chunk = session.next_chunk() => PumpStep::Chunk(chunk),
                                ticked = sleep_fut => PumpStep::CursorPoll(ticked),
                            }
                        }
                        (true, false) => {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    let _ = session.cancel().await;
                                    poll_cancel.cancel();
                                    return;
                                }
                                msg = queue.next_msg(&cancel) => PumpStep::Queue(msg),
                                chunk = session.next_chunk() => PumpStep::Chunk(chunk),
                            }
                        }
                        (false, true) => {
                            let sleep_fut = poll_sleep.get_or_insert_with(|| {
                                inner
                                    .deps
                                    .clock
                                    .sleep(Duration::from_millis(poll_ms), poll_cancel.clone())
                            });
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    let _ = session.cancel().await;
                                    poll_cancel.cancel();
                                    return;
                                }
                                chunk = session.next_chunk() => PumpStep::Chunk(chunk),
                                ticked = sleep_fut => PumpStep::CursorPoll(ticked),
                            }
                        }
                        (false, false) => {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    let _ = session.cancel().await;
                                    poll_cancel.cancel();
                                    return;
                                }
                                chunk = session.next_chunk() => PumpStep::Chunk(chunk),
                            }
                        }
                    };

                    match step {
                        PumpStep::Queue(TtsQueueMsg::Segment { segment, mode }) => {
                            if let Err(err) = session.enqueue_segment(segment.clone()).await {
                                pending.push_back((segment, mode));
                                break Some(err);
                            }
                            in_flight.push_back((segment, mode));
                        }
                        PumpStep::Queue(TtsQueueMsg::Flush) => {
                            flush_received = true;
                            if !session_flushed {
                                session_flushed = true;
                                if let Err(err) = session.flush().await {
                                    break Some(err);
                                }
                            }
                        }
                        PumpStep::Queue(TtsQueueMsg::Closed) => {
                            let _ = session.cancel().await;
                            poll_cancel.cancel();
                            return;
                        }
                        PumpStep::CursorPoll(ticked) => {
                            poll_sleep = None;
                            if ticked && !cancel.is_cancelled() {
                                let cursor = inner.deps.playback.playback_cursor();
                                sync_caption_from_cursor(
                                    &inner,
                                    speech_gen,
                                    &cursor,
                                    playback_epoch,
                                    routing,
                                );
                            }
                        }
                        PumpStep::Chunk(Ok(Some(chunk))) => {
                            let seg_id = chunk.segment_id.clone();
                            let delta_ms = pcm_duration_ms(
                                chunk.pcm_f32.len(),
                                chunk.sample_rate_hz,
                                chunk.channels,
                            );

                            if routing == TtsOutputRouting::InProcessPcm
                                && !chunk.pcm_f32.is_empty()
                                && let Err(err) = inner
                                    .deps
                                    .playback
                                    .push_segment_pcm(
                                        &seg_id,
                                        playback_epoch,
                                        &chunk.pcm_f32,
                                        chunk.sample_rate_hz,
                                        chunk.channels,
                                        cancel.clone(),
                                    )
                                    .await
                            {
                                let _ = session.cancel().await;
                                poll_cancel.cancel();
                                if cancel.is_cancelled() {
                                    return;
                                }
                                if matches!(err, VoiceError::Cancelled) {
                                    orchestrator.finish_speech_run(speech_gen, false);
                                    return;
                                }
                                break Some(err);
                            }

                            // Accumulate duration without prematurely shrinking character-rate
                            // estimate before `is_segment_end == true`; sync L1 caption from cursor.
                            let total_seg_ms = update_pushed_and_caption(
                                &inner,
                                speech_gen,
                                &seg_id,
                                delta_ms,
                                chunk.is_segment_end,
                                playback_epoch,
                                routing,
                            );
                            if chunk.is_segment_end
                                && total_seg_ms > 0
                                && let Ok(mut router) = inner.router.try_lock()
                            {
                                router.register_segment_duration_ms(&seg_id, total_seg_ms);
                            }
                            last_pushed_segment = Some((seg_id.clone(), total_seg_ms));

                            if chunk.is_segment_end {
                                remove_completed_in_flight(&mut in_flight, &seg_id);
                            }
                        }
                        PumpStep::Chunk(Ok(None)) => {
                            // Session drained cleanly!
                            in_flight.clear();
                            if flush_received {
                                poll_cancel.cancel();
                                break 'provider_loop;
                            }
                            // If provider closed before flush, wait for remaining queue items or flush.
                            match queue.next_msg(&cancel).await {
                                TtsQueueMsg::Segment { segment, mode } => {
                                    pending.push_back((segment, mode));
                                    poll_cancel.cancel();
                                    continue 'provider_loop;
                                }
                                TtsQueueMsg::Flush => {
                                    poll_cancel.cancel();
                                    break 'provider_loop;
                                }
                                TtsQueueMsg::Closed => {
                                    poll_cancel.cancel();
                                    return;
                                }
                            }
                        }
                        PumpStep::Chunk(Err(err)) => {
                            break Some(err);
                        }
                    }
                };
                poll_cancel.cancel();

                if let Some(err) = session_error {
                    let _ = session.cancel().await;
                    if cancel.is_cancelled() {
                        return;
                    }
                    if matches!(err, VoiceError::Cancelled) {
                        // Never trigger fallback on VoiceError::Cancelled; cleanly clear state.
                        orchestrator.finish_speech_run(speech_gen, false);
                        return;
                    }
                    requeue_in_flight(&mut in_flight, &mut pending);
                    if try_activate_fallback(&inner, speech_gen, &mut using_fallback, &err) {
                        continue 'provider_loop;
                    }
                    emit_tts_terminal_failure(&inner, speech_gen, &err);
                    speech_failed = true;
                    break 'provider_loop;
                }
            }

            if cancel.is_cancelled() {
                return;
            }

            // Wait for asynchronous playback drain (if sink is still playing earlier samples),
            // updating L1 captions on segment transitions via `VoiceClock`.
            if !speech_failed {
                let poll_ms = {
                    inner
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .config
                        .cursor_poll_interval_ms
                        .max(1)
                };

                loop {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let cursor = inner.deps.playback.playback_cursor();
                    sync_caption_from_cursor(
                        &inner,
                        speech_gen,
                        &cursor,
                        playback_epoch,
                        TtsOutputRouting::InProcessPcm,
                    );

                    let playback_done = if !cursor.is_playing {
                        true
                    } else if let Some((ref last_seg, last_ms)) = last_pushed_segment {
                        // Supports synchronous mock sinks (like `MockPlaybackSink`) whose
                        // `played_ms` advances immediately upon push without clearing `is_playing`,
                        // while still waiting on asynchronous sinks where `played_ms < last_ms`.
                        cursor.segment_id.as_deref() == Some(last_seg.as_str())
                            && last_ms > 0
                            && cursor.played_ms >= last_ms
                    } else {
                        false
                    };

                    if playback_done {
                        break;
                    }

                    if !inner
                        .deps
                        .clock
                        .sleep(Duration::from_millis(poll_ms), cancel.clone())
                        .await
                    {
                        return;
                    }
                }
            }

            // Playback complete (or cleanly ended after failure): clear captions and attempt
            // Follow-up window auto-entry when eligible.
            orchestrator.finish_speech_run(speech_gen, !speech_failed);
        });

        self.register_task(handle);
    }

    fn finish_speech_run(&self, speech_gen: u64, completed_cleanly: bool) {
        let mut events = Vec::new();
        let mut spawn_follow_up = None;
        let media_activity = self.inner.deps.media_probe.probe();

        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.shut_down {
                return;
            }
            let matches_gen = guard
                .active_speech
                .as_ref()
                .is_some_and(|s| s.generation == speech_gen);
            if !matches_gen {
                return;
            }

            let active = guard.active_speech.take().unwrap();
            active.turn_cancel.cancel();

            if guard.last_emitted_caption.is_some() || active.caption.is_some() {
                guard.last_emitted_caption = None;
                events.push(VoiceOrchestratorEvent::CaptionChanged { caption: None });
            }
            guard.tts_backend = guard.config.voice_settings.tts_backend;

            if let PlaybackSource::ApprovalPrompt {
                turn_id,
                request_id,
            } = &active.source
                && active.emit_approval_finished_on_end
            {
                events.push(VoiceOrchestratorEvent::ApprovalPromptFinished {
                    turn_id: turn_id.clone(),
                    request_id: request_id.clone(),
                });
            }

            // Follow-up auto-entry hard eligibility check:
            // - AssistantTurn ONLY (never ApprovalPrompt or ManualBlock)
            // - Never while an approval is pending (`paused_turn_speech.is_none()`)
            // - TurnCompleted cleanly, spoke at least one segment, never cancelled/failed/aborted
            // - No active STT session
            if completed_cleanly
                && active.turn_completed
                && active.allow_follow_up
                && active.had_speakable_segments
                && !active.cancel.is_cancelled()
                && guard.active_stt.is_none()
                && guard.paused_turn_speech.is_none()
                && let PlaybackSource::AssistantTurn { provenance, .. } = active.source
            {
                let env = FollowUpEnvironment {
                    input_transport: guard.config.input_transport,
                    output_transport: guard.config.output_transport,
                    media_activity,
                    last_ptt_rms: guard.last_ptt_rms,
                };
                let safety_mode = guard.config.safety_mode;
                if let FollowUpAction::Armed { expires_at_ms, .. } =
                    guard.follow_up.on_speech_finished(provenance, safety_mode, &env)
                {
                    guard.follow_up_prebuffer.clear();
                    guard.follow_up_pcm_remainder = 0;
                    guard.follow_up_generation += 1;
                    let fu_gen = guard.follow_up_generation;
                    if let Some(old_cancel) = guard.follow_up_cancel.take() {
                        old_cancel.cancel();
                    }
                    let timer_cancel = self.inner.root_cancel.child_token();
                    guard.follow_up_cancel = Some(timer_cancel.clone());
                    spawn_follow_up = Some((fu_gen, timer_cancel));

                    events.push(VoiceOrchestratorEvent::FollowUpChanged {
                        active: true,
                        expires_at_ms: Some(expires_at_ms),
                    });
                    events.push(VoiceOrchestratorEvent::EarconRequested(
                        VoiceEarconCue::FollowUpOpen,
                    ));
                }
            }

            push_status_if_changed(&mut guard, media_activity, &mut events);
        }

        emit_events(&self.inner.event_tx, events);

        if let Some((fu_gen, timer_cancel)) = spawn_follow_up {
            self.spawn_follow_up_timer(fu_gen, timer_cancel);
        }
    }

    fn spawn_follow_up_timer(&self, fu_gen: u64, cancel: CancellationToken) {
        let inner = Arc::clone(&self.inner);
        let handle = tokio::spawn(async move {
            loop {
                if cancel.is_cancelled() {
                    break;
                }

                let wait_ms = {
                    let guard = inner.state.lock().unwrap_or_else(|p| p.into_inner());
                    if guard.shut_down || guard.follow_up_generation != fu_gen {
                        break;
                    }
                    let now = inner.deps.clock.now_ms();
                    match guard.follow_up.state() {
                        FollowUpState::Armed { expires_at_ms, .. } => {
                            expires_at_ms.saturating_sub(now)
                        }
                        FollowUpState::Capturing {
                            started_at_ms,
                            last_voice_at_ms,
                        } => {
                            let cfg = guard.follow_up.config();
                            let hangover_at = last_voice_at_ms.saturating_add(cfg.hangover_ms);
                            let cap_at = started_at_ms.saturating_add(cfg.max_capture_ms);
                            hangover_at.min(cap_at).saturating_sub(now)
                        }
                        _ => break,
                    }
                };

                if wait_ms > 0
                    && !inner
                        .deps
                        .clock
                        .sleep(Duration::from_millis(wait_ms), cancel.clone())
                        .await
                {
                    break;
                }

                if cancel.is_cancelled() {
                    break;
                }

                let mut events = Vec::new();
                let media_activity = inner.deps.media_probe.probe();
                let should_break = {
                    let mut guard = inner.state.lock().unwrap_or_else(|p| p.into_inner());
                    if guard.shut_down || guard.follow_up_generation != fu_gen {
                        true
                    } else {
                        match guard.follow_up.tick() {
                            FollowUpAction::Expired => {
                                guard.follow_up_cancel = None;
                                guard.follow_up_prebuffer.clear();
                                guard.follow_up_pcm_remainder = 0;
                                events.push(VoiceOrchestratorEvent::FollowUpChanged {
                                    active: false,
                                    expires_at_ms: None,
                                });
                                push_status_if_changed(&mut guard, media_activity, &mut events);
                                true
                            }
                            FollowUpAction::EndOfSpeech { .. } => {
                                guard.follow_up_cancel = None;
                                guard.follow_up_pcm_remainder = 0;
                                if let Some(stt) = guard.active_stt.as_mut()
                                    && stt.source == TranscriptSource::FollowUp
                                    && !stt.finish_sent
                                {
                                    stt.finish_sent = true;
                                    stt.input_queue.request_finish();
                                }
                                events.push(VoiceOrchestratorEvent::FollowUpChanged {
                                    active: false,
                                    expires_at_ms: None,
                                });
                                push_status_if_changed(&mut guard, media_activity, &mut events);
                                true
                            }
                            _ => false,
                        }
                    }
                };

                emit_events(&inner.event_tx, events);
                if should_break {
                    break;
                }
            }
        });

        self.register_task(handle);
    }
}

// ============================================================================
// Pure / Helper Functions
// ============================================================================

fn build_status(
    guard: &OrchestratorState,
    media_activity: MediaActivity,
) -> VoiceOrchestratorStatus {
    let (follow_up_active, follow_up_expires_at_ms) = match guard.follow_up.state() {
        FollowUpState::Armed { expires_at_ms, .. } => (true, Some(expires_at_ms)),
        FollowUpState::Capturing { .. } => (true, None),
        _ => (false, None),
    };

    let (tts_active, speech_mode, active_segment_id, caption) = match &guard.active_speech {
        Some(active) => (
            active.tts_active,
            active.speech_mode,
            active.active_segment_id.clone(),
            active.caption.clone(),
        ),
        None => (false, SpeechMode::Silent, None, None),
    };

    VoiceOrchestratorStatus {
        ready: guard.ready,
        stt_active: guard.active_stt.is_some(),
        tts_active,
        follow_up_active,
        follow_up_expires_at_ms,
        speech_mode,
        tts_backend: guard.tts_backend,
        active_segment_id,
        caption,
        input_transport: guard.config.input_transport,
        output_transport: guard.config.output_transport,
        media_activity,
    }
}

fn push_status_if_changed(
    guard: &mut OrchestratorState,
    media_activity: MediaActivity,
    events: &mut Vec<VoiceOrchestratorEvent>,
) {
    let status = build_status(guard, media_activity);
    if guard.last_emitted_status.as_ref() != Some(&status) {
        guard.last_emitted_status = Some(status.clone());
        events.push(VoiceOrchestratorEvent::StatusChanged(status));
    }
}

fn emit_events(
    tx: &broadcast::Sender<VoiceOrchestratorEvent>,
    events: Vec<VoiceOrchestratorEvent>,
) {
    for ev in events {
        let _ = tx.send(ev);
    }
}

fn is_follow_up_active(state: FollowUpState) -> bool {
    matches!(
        state,
        FollowUpState::Armed { .. } | FollowUpState::Capturing { .. }
    )
}

fn cancel_follow_up_locked(
    guard: &mut OrchestratorState,
    events: &mut Vec<VoiceOrchestratorEvent>,
) -> bool {
    let was_active = is_follow_up_active(guard.follow_up.state());
    if let Some(cancel) = guard.follow_up_cancel.take() {
        cancel.cancel();
    }
    guard.follow_up_prebuffer.clear();
    guard.follow_up_pcm_remainder = 0;
    guard.follow_up.cancel();

    // If a Follow-up STT session was running, cancel it cleanly as well.
    if guard
        .active_stt
        .as_ref()
        .is_some_and(|s| s.source == TranscriptSource::FollowUp)
    {
        cancel_stt_locked(guard);
    }

    if was_active {
        guard.follow_up_generation += 1;
        events.push(VoiceOrchestratorEvent::FollowUpChanged {
            active: false,
            expires_at_ms: None,
        });
    }
    was_active
}

fn cancel_stt_locked(guard: &mut OrchestratorState) {
    if let Some(stt) = guard.active_stt.take() {
        stt.input_queue.close();
        stt.cancel.cancel();
    }
}

fn is_stt_gen_current(inner: &Arc<OrchestratorInner>, generation: u64) -> bool {
    let guard = inner.state.lock().unwrap_or_else(|p| p.into_inner());
    !guard.shut_down
        && guard
            .active_stt
            .as_ref()
            .is_some_and(|s| s.generation == generation)
}

fn finish_stt_state(
    inner: &Arc<OrchestratorInner>,
    generation: u64,
    source: TranscriptSource,
    final_text: Option<String>,
    language_code: Option<String>,
    notice: Option<(RuntimeNoticeLevel, String, String)>,
    clear_draft_on_abort: bool,
) {
    let mut events = Vec::new();
    let media_activity = inner.deps.media_probe.probe();

    {
        let mut guard = inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let is_current = guard
            .active_stt
            .as_ref()
            .is_some_and(|s| s.generation == generation);
        if !is_current {
            return;
        }
        if let Some(stt) = guard.active_stt.take() {
            stt.input_queue.close();
        }

        if let Some((level, code, message)) = notice {
            events.push(VoiceOrchestratorEvent::RuntimeNotice {
                level,
                code,
                message,
            });
        }

        if let Some(text) = final_text {
            let trimmed = text.trim();
            if source == TranscriptSource::FollowUp {
                let was_fu = is_follow_up_active(guard.follow_up.state());
                if let Some(cancel) = guard.follow_up_cancel.take() {
                    cancel.cancel();
                }
                guard.follow_up_pcm_remainder = 0;
                guard.follow_up.finalize_transcript(trimmed);
                if was_fu {
                    events.push(VoiceOrchestratorEvent::FollowUpChanged {
                        active: false,
                        expires_at_ms: None,
                    });
                }
            }
            if trimmed.is_empty() {
                events.push(VoiceOrchestratorEvent::TranscriptEmpty { source });
            } else {
                events.push(VoiceOrchestratorEvent::TranscriptCommitted {
                    text: trimmed.to_owned(),
                    language_code,
                    source,
                });
            }
        } else {
            if clear_draft_on_abort {
                events.push(VoiceOrchestratorEvent::DraftUpdated {
                    source,
                    stable_text: String::new(),
                    provisional_text: String::new(),
                });
            }
            if source == TranscriptSource::FollowUp && is_follow_up_active(guard.follow_up.state())
            {
                if let Some(cancel) = guard.follow_up_cancel.take() {
                    cancel.cancel();
                }
                guard.follow_up_pcm_remainder = 0;
                guard.follow_up.cancel();
                events.push(VoiceOrchestratorEvent::FollowUpChanged {
                    active: false,
                    expires_at_ms: None,
                });
            }
        }

        push_status_if_changed(&mut guard, media_activity, &mut events);
    }

    emit_events(&inner.event_tx, events);
}

fn resolve_effective_safety(
    mode_override: Option<SpeechMode>,
    config_safety: OutputSafetyMode,
) -> OutputSafetyMode {
    match mode_override {
        Some(SpeechMode::Silent) => OutputSafetyMode::Silent,
        Some(SpeechMode::Verbatim | SpeechMode::Progressive | SpeechMode::TailSummary) => {
            OutputSafetyMode::VoiceFirst
        }
        None => config_safety,
    }
}

fn apply_router_init(
    router: &mut ProgressiveSpeechRouter,
    pending: &PendingRouterInit,
    effective_safety_mode: OutputSafetyMode,
    deps: &VoiceOrchestratorDeps,
) {
    let cfg = SpeechRouterConfig::from_settings(effective_safety_mode, &pending.voice_settings);
    *router = ProgressiveSpeechRouter::new(
        cfg,
        Arc::clone(&deps.clock),
        Some(Arc::clone(&deps.tail_summarizer)),
    );
    match &pending.resume_prefix {
        Some(prefix) => {
            let _ = router.resume_after_approval(
                pending.ctx.clone(),
                prefix.generated_prefix.clone(),
                prefix.prefix_spoken_until,
                prefix.prefix_spoken_text.clone(),
                prefix.prefix_spoken_extras.clone(),
            );
        }
        None => {
            let _ = router.begin_turn(pending.ctx.clone());
        }
    }
}

fn effective_voice_provider(config: &VoiceOrchestratorConfig) -> ProviderConfig {
    let mut provider = config.provider.clone();
    provider.api_base_url = config
        .voice_settings
        .effective_api_base_url(&config.provider)
        .to_owned();
    provider
}

fn build_tts_config(
    config: &VoiceOrchestratorConfig,
    language_hint: Option<String>,
) -> TtsSessionConfig {
    TtsSessionConfig {
        model: config.voice_settings.tts_model.clone(),
        voice: config.voice_settings.tts_voice.clone(),
        language_hint,
        sample_rate_hz: DEFAULT_TTS_SAMPLE_RATE_HZ,
        request_timeout_ms: config.tts_request_timeout_ms,
        provider: effective_voice_provider(config),
        api_key: config.api_key.clone(),
    }
}

fn try_activate_fallback(
    inner: &Arc<OrchestratorInner>,
    speech_gen: u64,
    using_fallback: &mut bool,
    err: &VoiceError,
) -> bool {
    if *using_fallback {
        return false;
    }
    let Some(fallback) = inner.deps.fallback_tts.as_ref() else {
        return false;
    };
    *using_fallback = true;

    let mut events = Vec::new();
    let media_activity = inner.deps.media_probe.probe();
    let redacted_msg = redact_error_with_state(inner, err);
    {
        let mut guard = inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let matches = guard
            .active_speech
            .as_ref()
            .is_some_and(|s| s.generation == speech_gen);
        if !matches {
            return false;
        }
        let fallback_backend = infer_fallback_backend(
            fallback.provider_id(),
            guard.config.fallback_tts_backend,
            guard.tts_backend,
        );
        guard.tts_backend = fallback_backend;
        if let Some(active) = guard.active_speech.as_mut() {
            active.using_fallback_tts = true;
        }
        events.push(VoiceOrchestratorEvent::RuntimeNotice {
            level: RuntimeNoticeLevel::Warning,
            code: "tts_fallback_activated".to_owned(),
            message: format!(
                "Primary TTS failed ({redacted_msg}); switched to fallback backend `{}`",
                fallback_backend.as_str()
            ),
        });
        push_status_if_changed(&mut guard, media_activity, &mut events);
    }
    emit_events(&inner.event_tx, events);
    true
}

fn emit_tts_terminal_failure(
    inner: &Arc<OrchestratorInner>,
    speech_gen: u64,
    err: &VoiceError,
) {
    let redacted_msg = redact_error_with_state(inner, err);
    let mut events = Vec::new();
    {
        let guard = inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let matches = guard
            .active_speech
            .as_ref()
            .is_some_and(|s| s.generation == speech_gen);
        if !matches {
            return;
        }
    }
    events.push(VoiceOrchestratorEvent::RuntimeNotice {
        level: RuntimeNoticeLevel::Error,
        code: "tts_failed".to_owned(),
        message: format!("TTS synthesis failed: {redacted_msg}"),
    });
    emit_events(&inner.event_tx, events);
}

fn infer_fallback_backend(
    provider_id: &str,
    configured_fallback: TtsBackendKind,
    current_backend: TtsBackendKind,
) -> TtsBackendKind {
    match provider_id {
        "os-native-tts" | "os_native" => TtsBackendKind::OsNative,
        "gemini-tts" | "gemini" => TtsBackendKind::Gemini,
        _ => {
            if configured_fallback != current_backend {
                configured_fallback
            } else {
                match current_backend {
                    TtsBackendKind::Gemini => TtsBackendKind::OsNative,
                    TtsBackendKind::OsNative => TtsBackendKind::Mock,
                    TtsBackendKind::Mock => TtsBackendKind::OsNative,
                }
            }
        }
    }
}

fn collect_config_secrets(config: &VoiceOrchestratorConfig) -> Vec<String> {
    let mut secrets: Vec<String> = Vec::new();
    let mut push_unique = |val: &str| {
        if !val.is_empty() && !secrets.iter().any(|existing| existing == val) {
            secrets.push(val.to_owned());
        }
    };

    if let Some(key) = config.api_key.as_deref()
        && !key.trim().is_empty()
    {
        push_unique(key);
    }

    let mut proxy_urls: Vec<String> = Vec::new();
    if let Some(proxy_url) = config.provider.proxy_url.as_deref()
        && !proxy_url.trim().is_empty()
    {
        proxy_urls.push(proxy_url.to_owned());
    }
    if !config.provider.force_direct {
        for var in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
            if let Ok(val) = std::env::var(var)
                && !val.trim().is_empty()
            {
                proxy_urls.push(val);
            }
        }
    }

    for raw_url in &proxy_urls {
        extract_proxy_url_secrets(raw_url, &mut push_unique);
    }

    secrets
}

fn extract_proxy_url_secrets(raw_url: &str, push: &mut impl FnMut(&str)) {
    // 1. Structured URL parser extraction (handles percent-encoded userinfo cleanly).
    if let Ok(parsed) = url::Url::parse(raw_url.trim()) {
        let user = parsed.username();
        let pass = parsed.password();
        if !user.is_empty() {
            push(user);
            let decoded = percent_decode_lossy(user);
            push(&decoded);
        }
        if let Some(p) = pass
            && !p.is_empty()
        {
            push(p);
            let decoded = percent_decode_lossy(p);
            push(&decoded);
        }
        if !user.is_empty()
            && let Some(p) = pass
        {
            let combined = format!("{user}:{p}");
            push(&combined);
            let decoded = format!("{}:{}", percent_decode_lossy(user), percent_decode_lossy(p));
            push(&decoded);
        }
    }

    // 2. String fallback for `://userinfo@` (handles malformed or unescaped proxy URLs).
    if let Some(scheme_pos) = raw_url.find("://") {
        let after_scheme = &raw_url[scheme_pos + 3..];
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            let userinfo = &authority[..at_pos];
            if !userinfo.is_empty() {
                push(userinfo);
                let decoded_info = percent_decode_lossy(userinfo);
                push(&decoded_info);
                if let Some((u, p)) = userinfo.split_once(':') {
                    if !u.is_empty() {
                        push(u);
                        push(&percent_decode_lossy(u));
                    }
                    if !p.is_empty() {
                        push(p);
                        push(&percent_decode_lossy(p));
                    }
                }
            }
        }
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

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn redact_error_with_state(inner: &Arc<OrchestratorInner>, err: &VoiceError) -> String {
    let secrets = {
        let guard = inner.state.lock().unwrap_or_else(|p| p.into_inner());
        collect_config_secrets(&guard.config)
    };
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let raw = err.to_string();
    redact_secrets(&raw, &secret_refs)
}

fn requeue_in_flight(
    in_flight: &mut VecDeque<(SpeechSegment, SpeechMode)>,
    pending: &mut VecDeque<(SpeechSegment, SpeechMode)>,
) {
    while let Some(item) = in_flight.pop_back() {
        pending.push_front(item);
    }
}

fn remove_completed_in_flight(
    in_flight: &mut VecDeque<(SpeechSegment, SpeechMode)>,
    segment_id: &str,
) {
    if let Some(pos) = in_flight
        .iter()
        .position(|(seg, _)| seg.segment_id == segment_id)
    {
        in_flight.remove(pos);
    }
}

fn update_pushed_and_caption(
    inner: &Arc<OrchestratorInner>,
    speech_gen: u64,
    segment_id: &str,
    delta_ms: u64,
    is_segment_end: bool,
    playback_epoch: u64,
    routing: TtsOutputRouting,
) -> u64 {
    let cursor = inner.deps.playback.playback_cursor();
    let total_ms = {
        let mut guard = inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(active) = guard.active_speech.as_mut()
            && active.generation == speech_gen
        {
            active.record_pushed_duration_ms(segment_id, delta_ms, is_segment_end)
        } else {
            0
        }
    };

    if routing == TtsOutputRouting::ExternalSystemAudio && cursor.segment_id.is_none() {
        let synthetic = PlaybackCursor {
            segment_id: Some(segment_id.to_owned()),
            epoch: playback_epoch,
            played_ms: delta_ms,
            is_playing: true,
        };
        sync_caption_from_cursor(inner, speech_gen, &synthetic, playback_epoch, routing);
    } else {
        sync_caption_from_cursor(inner, speech_gen, &cursor, playback_epoch, routing);
    }

    total_ms
}

fn sync_caption_from_cursor(
    inner: &Arc<OrchestratorInner>,
    speech_gen: u64,
    cursor: &PlaybackCursor,
    playback_epoch: u64,
    _routing: TtsOutputRouting,
) {
    let mut events = Vec::new();
    let media_activity = inner.deps.media_probe.probe();
    {
        let mut guard = inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = &mut *guard;
        let Some(active) = state.active_speech.as_mut() else {
            return;
        };
        if active.generation != speech_gen {
            return;
        }

        if let Some(cur_seg_id) = cursor.segment_id.as_deref() {
            if !cursor.is_playing || !active.segment_index.contains_key(cur_seg_id) {
                return;
            }
            active.mark_segments_before_completed(cur_seg_id);
            if active.active_segment_id.as_deref() == Some(cur_seg_id) {
                // Same segment still playing: NEVER emit high-frequency played_ms caption spam.
                return;
            }

            if let Some(prev_id) = active.active_segment_id.clone() {
                active.mark_segment_completed(&prev_id);
            }
            if let Some(new_caption) = active.caption_for_segment(cur_seg_id) {
                active.active_segment_id = Some(cur_seg_id.to_owned());
                active.caption = Some(new_caption.clone());
                if state.last_emitted_caption.as_ref() != Some(&new_caption) {
                    state.last_emitted_caption = Some(new_caption.clone());
                    events.push(VoiceOrchestratorEvent::CaptionChanged {
                        caption: Some(new_caption),
                    });
                }
                push_status_if_changed(state, media_activity, &mut events);
            }
        } else if cursor.epoch == playback_epoch
            && let Some(prev_id) = active.active_segment_id.clone()
        {
            // Inter-segment playback drain on the same epoch: mark prior segments completed,
            // and mark `prev_id` completed if its `is_segment_end` was already pushed.
            active.mark_segments_before_completed(&prev_id);
            let prev_complete = active
                .segment_index
                .get(&prev_id)
                .and_then(|&idx| active.emitted_segments.get(idx))
                .is_some_and(|r| r.synthesis_complete);
            if prev_complete {
                active.mark_segment_completed(&prev_id);
                if !cursor.is_playing && active.all_pushed_segments_completed() {
                    active.active_segment_id = None;
                    active.caption = None;
                    if state.last_emitted_caption.take().is_some() {
                        events.push(VoiceOrchestratorEvent::CaptionChanged { caption: None });
                    }
                    push_status_if_changed(state, media_activity, &mut events);
                }
            }
        }
    }
    emit_events(&inner.event_tx, events);
}

fn pcm_duration_ms(samples: usize, sample_rate_hz: u32, channels: u16) -> u64 {
    let denom = u64::from(sample_rate_hz.max(1)) * u64::from(channels.max(1));
    (samples as u64).saturating_mul(1_000) / denom
}

fn ms_to_samples_16k(ms: u64) -> usize {
    ((ms.saturating_mul(u64::from(STT_SAMPLE_RATE_HZ))) / 1_000) as usize
}

fn push_ring_samples(ring: &mut VecDeque<i16>, pcm: &[i16], cap: usize) {
    if pcm.is_empty() || cap == 0 {
        return;
    }
    if pcm.len() >= cap {
        ring.clear();
        ring.extend(&pcm[pcm.len() - cap..]);
        return;
    }
    let overflow = ring.len().saturating_add(pcm.len()).saturating_sub(cap);
    if overflow > 0 {
        ring.drain(..overflow);
    }
    ring.extend(pcm.iter().copied());
}

fn append_transcript_piece(dst: &mut String, piece: &str) {
    let trimmed = piece.trim();
    if trimmed.is_empty() {
        return;
    }
    if !dst.is_empty() {
        let prev_ascii = dst.chars().last().is_some_and(|c| c.is_ascii_alphanumeric());
        let next_ascii = trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric());
        if prev_ascii && next_ascii {
            dst.push(' ');
        }
    }
    dst.push_str(trimmed);
}

fn lookup_anchor_floor(anchors: &[(u32, usize)], target_char: u32) -> Option<usize> {
    let mut best: Option<usize> = None;
    for &(c, b) in anchors {
        if c <= target_char {
            best = Some(b);
        } else {
            break;
        }
    }
    best
}

fn is_clause_boundary_at(chars: &[char], idx: usize) -> bool {
    let ch = chars[idx];
    let prev = idx.checked_sub(1).and_then(|i| chars.get(i)).copied();
    let next = chars.get(idx + 1).copied();
    match ch {
        '，' | '。' | '！' | '？' | '；' | '、' | '：' | '!' | '?' | ';' => true,
        '.' => {
            // Exclude decimals (`3.14`), versions (`v0.10.0`), filenames (`router.rs`),
            // and ellipses (`...`).
            if next.is_some_and(|c| c.is_ascii_alphanumeric()) {
                return false;
            }
            if prev == Some('.') || next == Some('.') {
                return false;
            }
            true
        }
        ',' | ':' => {
            // Exclude thousands separators (`5,000`) and ratios/timestamps (`12:30`).
            !(prev.is_some_and(|c| c.is_ascii_digit()) && next.is_some_and(|c| c.is_ascii_digit()))
        }
        _ => false,
    }
}

fn floor_chars_to_clause_conservative(text: &str, est_chars: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    let est = est_chars.min(total);
    if est == 0 || est >= total {
        return est;
    }
    let has_any_punct = (0..total).any(|i| is_clause_boundary_at(&chars, i));
    if has_any_punct {
        for idx in (0..est).rev() {
            if is_clause_boundary_at(&chars, idx) {
                return idx + 1;
            }
        }
        return 0;
    }
    for idx in (0..est).rev() {
        if chars[idx].is_whitespace() {
            return idx;
        }
    }
    est
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_debug_always_redacts_api_key() {
        let secret = "AIzaSySuperSecretKey987654321";
        let cfg = VoiceOrchestratorConfig {
            api_key: Some(secret.to_owned()),
            ..VoiceOrchestratorConfig::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(secret));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn ring_buffer_preserves_latest_samples_within_capacity() {
        let mut ring = VecDeque::new();
        push_ring_samples(&mut ring, &[1, 2, 3, 4], 5);
        push_ring_samples(&mut ring, &[5, 6, 7], 5);
        assert_eq!(ring.into_iter().collect::<Vec<_>>(), vec![3, 4, 5, 6, 7]);
    }

    #[test]
    fn voice_api_base_url_overrides_provider_base_url_or_falls_back_cleanly() {
        let mut cfg = VoiceOrchestratorConfig::default();
        cfg.provider.api_base_url = "https://primary.example.com".to_owned();
        cfg.voice_settings.api_base_url = None;
        assert_eq!(
            effective_voice_provider(&cfg).api_base_url,
            "https://primary.example.com"
        );

        cfg.voice_settings.api_base_url = Some("   ".to_owned());
        assert_eq!(
            effective_voice_provider(&cfg).api_base_url,
            "https://primary.example.com"
        );

        cfg.voice_settings.api_base_url = Some("https://voice-edge.example.com".to_owned());
        assert_eq!(
            effective_voice_provider(&cfg).api_base_url,
            "https://voice-edge.example.com"
        );
        assert_eq!(
            build_tts_config(&cfg, None).provider.api_base_url,
            "https://voice-edge.example.com"
        );
    }
}
