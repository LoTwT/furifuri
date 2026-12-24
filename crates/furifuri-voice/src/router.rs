//! Progressive Speech Router (Plan B + A-lite unified pipeline), Tail Handoff,
//! 3.5s+ rate-limited status cues (max 1 by default, 0 disables), broadcast lag
//! protection, and conservative barge-in `spoken_until` snapshot computation.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use furifuri_core::{
    AgentEvent, BlockKind, BlockRole, DEFAULT_SPEECH_BUDGET_CHARS, InputProvenance,
    OutputSafetyMode, SegmentKind, SpeechMode, SpeechSegment, VoiceSettings, floor_char_boundary,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::chunker::{ChunkerConfig, ProgressiveChunker};
use crate::error::VoiceError;
use crate::sanitizer::{SanitizedSpan, SanitizerConfig, SpeakableSanitizer};
use crate::traits::{TailSummarizer, VoiceClock};
use crate::types::{PlaybackCursor, TailSummaryRequest};

/// Default lookahead character count buffered in `Guarded` mode before releasing `Verbatim`.
pub const DEFAULT_GUARDED_LOOKAHEAD_CHARS: usize = 60;
/// Default delay before emitting the first lightweight status hint (ms).
pub const DEFAULT_STATUS_HINT_DELAY_MS: u64 = 3_500;
/// Default interval before emitting a second status hint (ms).
pub const DEFAULT_STATUS_HINT_REPEAT_MS: u64 = 3_000;
/// Default maximum number of status hints permitted per turn.
pub const DEFAULT_MAX_STATUS_HINTS: usize = 1;
/// Default spoken character budget passed to [`TailSummarizer`].
pub const DEFAULT_TAIL_SUMMARY_BUDGET_CHARS: usize = 60;
/// Default fallback speaking duration estimate per spoken character (ms).
pub const DEFAULT_ESTIMATED_MS_PER_CHAR: u64 = 180;

/// Default zero-latency bridge phrase when a fenced code block interrupts verbatim speech.
pub const DEFAULT_CODE_BRIDGE_PHRASE: &str = "具体代码我放面板里了";
/// Default zero-latency bridge phrase when a GFM table interrupts verbatim speech.
pub const DEFAULT_TABLE_BRIDGE_PHRASE: &str = "具体表格我放面板里了";
/// Default fallback bridge phrase when `TailSummarizer` is unavailable or fails.
pub const DEFAULT_TAIL_FALLBACK_BRIDGE_PHRASE: &str = "详细内容我放面板里了";

/// Pre-classified speech routing lane selected at turn start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechLane {
    Silent,
    FastTrack,
    Guarded,
}

/// Configuration for [`ProgressiveSpeechRouter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechRouterConfig {
    pub safety_mode: OutputSafetyMode,
    pub chunker: ChunkerConfig,
    pub sanitizer: SanitizerConfig,
    /// Per-turn soft spoken character budget before switching to Tail Handoff.
    pub speech_budget_chars: usize,
    /// Lookahead characters buffered in `Guarded` mode (40–80 recommended).
    pub guarded_lookahead_chars: usize,
    /// Elapsed milliseconds before the first lightweight status hint fires.
    pub status_hint_delay_ms: u64,
    /// Elapsed milliseconds after the first hint before an optional second hint fires.
    pub status_hint_repeat_ms: u64,
    /// Hard upper bound on status hints per turn (`0..=2`; `0` disables status hints).
    pub max_status_hints: usize,
    /// Soft spoken character budget forwarded to [`TailSummarizer`].
    pub tail_summary_budget_chars: usize,
    /// Fallback milliseconds-per-character estimate used for barge-in cursor interpolation.
    pub estimated_ms_per_char: u64,
}

impl Default for SpeechRouterConfig {
    fn default() -> Self {
        Self {
            safety_mode: OutputSafetyMode::Auto,
            chunker: ChunkerConfig::default(),
            sanitizer: SanitizerConfig::default(),
            speech_budget_chars: DEFAULT_SPEECH_BUDGET_CHARS,
            guarded_lookahead_chars: DEFAULT_GUARDED_LOOKAHEAD_CHARS,
            status_hint_delay_ms: DEFAULT_STATUS_HINT_DELAY_MS,
            status_hint_repeat_ms: DEFAULT_STATUS_HINT_REPEAT_MS,
            max_status_hints: DEFAULT_MAX_STATUS_HINTS,
            tail_summary_budget_chars: DEFAULT_TAIL_SUMMARY_BUDGET_CHARS,
            estimated_ms_per_char: DEFAULT_ESTIMATED_MS_PER_CHAR,
        }
    }
}

impl SpeechRouterConfig {
    /// Builds a router configuration from global safety mode and [`VoiceSettings`].
    pub fn from_settings(safety_mode: OutputSafetyMode, voice: &VoiceSettings) -> Self {
        let normalized = voice.clone().normalized();
        Self {
            safety_mode,
            chunker: ChunkerConfig::from_voice_settings(&normalized),
            speech_budget_chars: normalized.speech_budget_chars,
            max_status_hints: if normalized.status_hints_enabled {
                DEFAULT_MAX_STATUS_HINTS
            } else {
                0
            },
            ..Self::default()
        }
    }
}

/// Input context provided at turn start for safety-valve gating and `FastTrack` vs `Guarded`
/// lane pre-classification.
///
/// Invariant (Sunna P0-3): `has_heavy_tools` MUST be `true` ONLY when the current turn itself
/// carries image/screenshot/file attachments (or explicitly heavy turn-scoped media), NEVER set
/// globally merely because desktop tools are registered in `ToolRegistry`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TurnSpeechContext {
    pub turn_id: String,
    pub provenance: InputProvenance,
    pub user_prompt_text: String,
    pub has_attachments: bool,
    pub has_heavy_tools: bool,
}

impl TurnSpeechContext {
    pub fn new(turn_id: impl Into<String>, provenance: InputProvenance) -> Self {
        Self {
            turn_id: turn_id.into(),
            provenance,
            user_prompt_text: String::new(),
            has_attachments: false,
            has_heavy_tools: false,
        }
    }
}

/// Control-plane actions emitted by [`ProgressiveSpeechRouter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouterAction {
    PlanUpdated {
        turn_id: String,
        mode: SpeechMode,
        reason: Option<String>,
    },
    EmitSegment {
        segment: SpeechSegment,
        mode: SpeechMode,
    },
    StopSpeech {
        turn_id: String,
        reason: String,
    },
}

/// Barge-in progress snapshot aligning spoken audio back to raw `generated` UTF-8 bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SpokenProgressSnapshot {
    /// Conservative UTF-8-aligned byte offset in `generated` actually heard by the user.
    /// `Some(0)` if interrupted during a 600ms status hint or bridge prior to verbatim speech;
    /// `None` if nothing was spoken in this turn.
    pub spoken_until: Option<usize>,
    /// Concatenated spoken primary text (`Verbatim` + `TailSummary`) heard by the user.
    pub spoken_text: Option<String>,
    /// Auxiliary spoken phrases (`StatusHint` / `Bridge`) heard by the user.
    pub spoken_extras: Vec<String>,
    /// Full raw assistant Markdown generated so far (isomorphic to `AgentRuntime::generated_text`).
    pub generated: String,
}

#[derive(Debug, Clone)]
struct EmittedSegmentRecord {
    segment: SpeechSegment,
    estimated_duration_ms: u64,
}

/// Unified Progressive speech router consuming raw [`AgentEvent`] streams from `AgentRuntime`.
pub struct ProgressiveSpeechRouter {
    config: SpeechRouterConfig,
    clock: Arc<dyn VoiceClock>,
    summarizer: Option<Arc<dyn TailSummarizer>>,
    sanitizer: SpeakableSanitizer,
    chunker: ProgressiveChunker,

    turn_id: String,
    lane: SpeechLane,
    mode: SpeechMode,
    started_at_ms: u64,
    turn_finished: bool,
    silenced_by_lag: bool,

    /// Raw assistant Markdown accumulated strictly from `Assistant` + `BlockKind::Markdown`.
    generated: String,
    active_markdown_blocks: HashSet<String>,
    processed_raw_offset: usize,

    guarded_committed: bool,
    guarded_spans: Vec<SanitizedSpan>,
    guarded_buffered_chars: usize,

    in_reasoning: bool,
    saw_tool_call: bool,
    active_tool_calls: usize,
    status_hints_emitted: usize,
    last_status_hint_ms: Option<u64>,
    last_raw_ended_with_ws: bool,
    last_ws_end_byte: usize,

    has_emitted_verbatim: bool,
    verbatim_spoken_chars: usize,
    last_verbatim_raw_end: usize,
    budget_exceeded: bool,
    deferred_tail_raw_start: Option<usize>,
    tail_handoff_triggered: bool,

    emitted_segments: Vec<EmittedSegmentRecord>,
    segment_durations_override_ms: HashMap<String, u64>,
    extra_seg_seq: u64,
    resume_seq: u64,
    prefix_spoken_until: Option<usize>,
    prefix_spoken_text: Option<String>,
    prefix_spoken_extras: Vec<String>,
}

impl ProgressiveSpeechRouter {
    pub fn new(
        config: SpeechRouterConfig,
        clock: Arc<dyn VoiceClock>,
        summarizer: Option<Arc<dyn TailSummarizer>>,
    ) -> Self {
        let sanitizer = SpeakableSanitizer::new(config.sanitizer.clone());
        let chunker = ProgressiveChunker::new("", config.chunker);
        Self {
            config,
            clock,
            summarizer,
            sanitizer,
            chunker,
            turn_id: String::new(),
            lane: SpeechLane::Silent,
            mode: SpeechMode::Silent,
            started_at_ms: 0,
            turn_finished: false,
            silenced_by_lag: false,
            generated: String::new(),
            active_markdown_blocks: HashSet::new(),
            processed_raw_offset: 0,
            guarded_committed: false,
            guarded_spans: Vec::new(),
            guarded_buffered_chars: 0,
            in_reasoning: false,
            saw_tool_call: false,
            active_tool_calls: 0,
            status_hints_emitted: 0,
            last_status_hint_ms: None,
            last_raw_ended_with_ws: false,
            last_ws_end_byte: 0,
            has_emitted_verbatim: false,
            verbatim_spoken_chars: 0,
            last_verbatim_raw_end: 0,
            budget_exceeded: false,
            deferred_tail_raw_start: None,
            tail_handoff_triggered: false,
            emitted_segments: Vec::new(),
            segment_durations_override_ms: HashMap::new(),
            extra_seg_seq: 1,
            resume_seq: 0,
            prefix_spoken_until: None,
            prefix_spoken_text: None,
            prefix_spoken_extras: Vec::new(),
        }
    }

    pub fn config(&self) -> &SpeechRouterConfig {
        &self.config
    }

    pub fn set_safety_mode(&mut self, safety_mode: OutputSafetyMode) {
        self.config.safety_mode = safety_mode;
    }

    /// Updates `max_status_hints` live on an active router (`0..=2`; `0` immediately suppresses
    /// further status hints for the current turn).
    pub fn set_max_status_hints(&mut self, max_status_hints: usize) {
        self.config.max_status_hints = max_status_hints.min(2);
    }

    pub fn lane(&self) -> SpeechLane {
        self.lane
    }

    pub fn mode(&self) -> SpeechMode {
        self.mode
    }

    pub fn generated_text(&self) -> &str {
        &self.generated
    }

    pub fn is_silenced_by_lag(&self) -> bool {
        self.silenced_by_lag
    }

    /// Registers an exact synthesized audio duration (in ms) for a previously emitted segment,
    /// overriding the character-rate estimate used by [`Self::compute_spoken_snapshot`].
    pub fn register_segment_duration_ms(&mut self, segment_id: impl Into<String>, duration_ms: u64) {
        let segment_id = segment_id.into();
        let duration_ms = duration_ms.max(1);
        self.segment_durations_override_ms
            .insert(segment_id.clone(), duration_ms);
        if let Some(rec) = self
            .emitted_segments
            .iter_mut()
            .find(|r| r.segment.segment_id == segment_id)
        {
            rec.estimated_duration_ms = duration_ms;
        }
    }

    /// Initializes per-turn state and selects the routing lane (`Silent`, `FastTrack`, `Guarded`).
    pub fn begin_turn(&mut self, ctx: TurnSpeechContext) -> Vec<RouterAction> {
        let lane = classify_lane(self.config.safety_mode, &ctx);
        let mode = if lane == SpeechLane::Silent {
            SpeechMode::Silent
        } else {
            SpeechMode::Progressive
        };

        self.turn_id = ctx.turn_id.clone();
        self.lane = lane;
        self.mode = mode;
        self.started_at_ms = self.clock.now_ms();
        self.turn_finished = false;
        self.silenced_by_lag = false;

        self.generated.clear();
        self.active_markdown_blocks.clear();
        self.processed_raw_offset = 0;
        self.chunker.reset(&ctx.turn_id);

        self.guarded_committed = lane == SpeechLane::FastTrack;
        self.guarded_spans.clear();
        self.guarded_buffered_chars = 0;

        self.in_reasoning = false;
        self.saw_tool_call = false;
        self.active_tool_calls = 0;
        self.status_hints_emitted = 0;
        self.last_status_hint_ms = None;
        self.last_raw_ended_with_ws = false;
        self.last_ws_end_byte = 0;

        self.has_emitted_verbatim = false;
        self.verbatim_spoken_chars = 0;
        self.last_verbatim_raw_end = 0;
        self.budget_exceeded = false;
        self.deferred_tail_raw_start = None;
        self.tail_handoff_triggered = false;

        self.emitted_segments.clear();
        self.segment_durations_override_ms.clear();
        self.extra_seg_seq = 1;
        self.prefix_spoken_until = None;
        self.prefix_spoken_text = None;
        self.prefix_spoken_extras.clear();

        let reason = match lane {
            SpeechLane::Silent => Some(match self.config.safety_mode {
                OutputSafetyMode::Silent => "safety_mode_silent".to_owned(),
                OutputSafetyMode::Auto => "auto_non_voice_input".to_owned(),
                OutputSafetyMode::VoiceFirst => "silent".to_owned(),
            }),
            SpeechLane::FastTrack => Some("fast_track".to_owned()),
            SpeechLane::Guarded => Some("guarded_lookahead".to_owned()),
        };

        vec![RouterAction::PlanUpdated {
            turn_id: ctx.turn_id,
            mode,
            reason,
        }]
    }

    /// Resumes speech routing for an in-flight turn after an approval pause, preserving the
    /// pre-approval raw Markdown prefix (`generated_prefix`) and previously heard progress so:
    /// - subsequent `BlockStarted` / `BlockDelta` events append at byte offset
    ///   `generated_prefix.len()` and never re-speak the prefix;
    /// - all emitted segment anchors and post-approval barge-in `spoken_until` offsets remain
    ///   strictly aligned with the full turn's `AgentRuntime::generated_text`.
    pub fn resume_after_approval(
        &mut self,
        ctx: TurnSpeechContext,
        generated_prefix: String,
        prefix_spoken_until: Option<usize>,
        prefix_spoken_text: Option<String>,
        prefix_spoken_extras: Vec<String>,
    ) -> Vec<RouterAction> {
        let actions = self.begin_turn(ctx);
        self.resume_seq = self.resume_seq.saturating_add(1);
        self.chunker
            .reset(format!("{}-r{}", self.turn_id, self.resume_seq));
        self.extra_seg_seq = self
            .extra_seg_seq
            .saturating_add(self.resume_seq.saturating_mul(100));

        let prefix_bytes = generated_prefix.len();
        self.generated = generated_prefix;
        self.processed_raw_offset = prefix_bytes;
        self.last_ws_end_byte = prefix_bytes;
        self.last_verbatim_raw_end = prefix_bytes;
        self.prefix_spoken_until =
            prefix_spoken_until.map(|off| floor_char_boundary(&self.generated, off));
        self.prefix_spoken_text = prefix_spoken_text;
        self.prefix_spoken_extras = prefix_spoken_extras;
        actions
    }

    /// Immediately stops speech and switches to `Silent` when upstream `tokio::broadcast`
    /// drops events (`RecvError::Lagged`), preventing byte-offset drift.
    pub fn on_stream_lagged(&mut self) -> Vec<RouterAction> {
        self.silenced_by_lag = true;
        self.mode = SpeechMode::Silent;
        self.lane = SpeechLane::Silent;
        self.chunker.clear_pending();
        self.guarded_spans.clear();
        self.guarded_buffered_chars = 0;

        vec![
            RouterAction::StopSpeech {
                turn_id: self.turn_id.clone(),
                reason: "stream_lagged".to_owned(),
            },
            RouterAction::PlanUpdated {
                turn_id: self.turn_id.clone(),
                mode: SpeechMode::Silent,
                reason: Some("stream_lagged".to_owned()),
            },
        ]
    }

    /// Checks the injected [`VoiceClock`] and emits a rate-limited (default >=3.5s, max 1 per
    /// turn; configurable up to 2 or 0 to disable) lightweight [`SegmentKind::StatusHint`] if no
    /// primary verbatim speech has started yet.
    pub fn poll_status_hint(&mut self) -> Option<RouterAction> {
        if self.lane == SpeechLane::Silent
            || self.silenced_by_lag
            || self.turn_finished
            || self.tail_handoff_triggered
            || self.has_emitted_verbatim
        {
            return None;
        }

        let max_hints = self.config.max_status_hints.min(2);
        if self.status_hints_emitted >= max_hints {
            return None;
        }

        let now = self.clock.now_ms();
        let due = match self.last_status_hint_ms {
            None => now.saturating_sub(self.started_at_ms) >= self.config.status_hint_delay_ms,
            Some(prev) => now.saturating_sub(prev) >= self.config.status_hint_repeat_ms,
        };
        if !due {
            return None;
        }

        let phrase = if self.status_hints_emitted == 0 {
            if self.saw_tool_call {
                "我查一下…"
            } else if self.in_reasoning {
                "我想一下…"
            } else {
                "我查一下…"
            }
        } else {
            "马上就好，再等我一下…"
        };

        self.status_hints_emitted += 1;
        self.last_status_hint_ms = Some(now);

        let segment = self.make_aux_segment(SegmentKind::StatusHint, phrase);
        self.record_segment(&segment);
        Some(RouterAction::EmitSegment {
            segment,
            mode: self.mode,
        })
    }

    /// Consumes a raw [`AgentEvent`] emitted by `AgentRuntime` and returns resulting router actions.
    pub async fn on_agent_event(
        &mut self,
        event: &AgentEvent,
        cancel: CancellationToken,
    ) -> Vec<RouterAction> {
        // Ignore events belonging to another turn.
        if !self.turn_id.is_empty()
            && !event.turn_id().is_empty()
            && event.turn_id() != self.turn_id
        {
            return Vec::new();
        }

        if self.silenced_by_lag {
            return Vec::new();
        }

        let mut actions = Vec::new();

        match event {
            AgentEvent::TurnStarted { .. } => {
                // Keep started_at_ms from begin_turn unless begin_turn wasn't invoked.
                if self.started_at_ms == 0 {
                    self.started_at_ms = self.clock.now_ms();
                }
            }
            AgentEvent::BlockStarted {
                block_id,
                role,
                kind,
                initial_text,
                ..
            } => {
                if *role == BlockRole::Assistant && *kind == BlockKind::Reasoning {
                    self.in_reasoning = true;
                    if let Some(hint) = self.poll_status_hint() {
                        actions.push(hint);
                    }
                } else if *role == BlockRole::Assistant && *kind == BlockKind::Markdown {
                    self.in_reasoning = false;
                    self.active_markdown_blocks.insert(block_id.clone());
                    if !initial_text.is_empty() {
                        self.generated.push_str(initial_text);
                        self.process_streaming_generated(&mut actions);
                    }
                }
            }
            AgentEvent::BlockDelta {
                block_id, delta, ..
            } => {
                if self.active_markdown_blocks.contains(block_id) {
                    if !delta.is_empty() {
                        self.generated.push_str(delta);
                        self.process_streaming_generated(&mut actions);
                    }
                } else if self.in_reasoning
                    && let Some(hint) = self.poll_status_hint()
                {
                    actions.push(hint);
                }
            }
            AgentEvent::BlockCompleted { block_id, .. } => {
                self.active_markdown_blocks.remove(block_id);
            }
            AgentEvent::ToolCallRequested { .. } => {
                self.saw_tool_call = true;
                self.active_tool_calls += 1;
                if let Some(hint) = self.poll_status_hint() {
                    actions.push(hint);
                }
            }
            AgentEvent::ToolCallCompleted { .. } => {
                self.active_tool_calls = self.active_tool_calls.saturating_sub(1);
            }
            AgentEvent::TurnCompleted { .. } => {
                self.turn_finished = true;
                self.finish_turn(cancel, &mut actions).await;
            }
            AgentEvent::TurnInterrupted { .. } | AgentEvent::TurnFailed { .. } => {
                self.turn_finished = true;
                self.chunker.clear_pending();
                self.guarded_spans.clear();
                self.guarded_buffered_chars = 0;
                if self.lane != SpeechLane::Silent {
                    actions.push(RouterAction::StopSpeech {
                        turn_id: self.turn_id.clone(),
                        reason: match event {
                            AgentEvent::TurnInterrupted { .. } => "turn_interrupted".to_owned(),
                            _ => "turn_failed".to_owned(),
                        },
                    });
                }
            }
            _ => {}
        }

        actions
    }

    /// Computes the exact conservative barge-in snapshot from the playback cursor and completed
    /// segment IDs.
    ///
    /// Guarantees:
    /// - Completed `Verbatim` segments advance `spoken_until` to their exact last anchor byte.
    /// - In-progress `Verbatim` segments interpolate `played_ms / estimated_duration_ms` and
    ///   **floor downward** to the nearest punctuation/clause anchor (never over-reporting).
    /// - Every returned `spoken_until` offset is aligned with [`floor_char_boundary`] so multi-byte
    ///   CJK/emoji text is never sliced mid-character.
    /// - Interruption during a 600ms `StatusHint` (or `Bridge`) before any `Verbatim` content was
    ///   heard yields `spoken_until = Some(0)` with the hint captured in `spoken_extras`.
    pub fn compute_spoken_snapshot(
        &self,
        cursor: Option<&PlaybackCursor>,
        completed_segments: &[String],
    ) -> SpokenProgressSnapshot {
        let completed: HashSet<&str> = completed_segments.iter().map(String::as_str).collect();
        let active_seg_id = cursor
            .filter(|c| c.played_ms > 0 || c.is_playing)
            .and_then(|c| c.segment_id.as_deref());
        let active_idx = active_seg_id.and_then(|id| {
            self.emitted_segments
                .iter()
                .position(|r| r.segment.segment_id == id)
        });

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
            if completed.contains(seg.segment_id.as_str()) || implicitly_completed {
                any_spoken = true;
                match seg.kind {
                    SegmentKind::Verbatim => {
                        spoken_text_parts.push(seg.spoken_text.clone());
                        if let Some(end_byte) = segment_end_byte(seg) {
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
                        let est_ms = self
                            .segment_durations_override_ms
                            .get(&seg.segment_id)
                            .copied()
                            .unwrap_or(rec.estimated_duration_ms)
                            .max(1);
                        let (safe_chars, offset_opt) =
                            estimate_conservative_verbatim_offset(seg, played_ms, est_ms);
                        if safe_chars > 0 {
                            let partial: String =
                                seg.spoken_text.chars().take(safe_chars).collect();
                            if !partial.is_empty() {
                                spoken_text_parts.push(partial);
                            }
                            if let Some(raw_byte) = offset_opt {
                                let aligned = floor_char_boundary(&self.generated, raw_byte);
                                max_verbatim_offset =
                                    Some(max_verbatim_offset.unwrap_or(0).max(aligned));
                            }
                        }
                        // When `safe_chars == 0`, deliberately keep `max_verbatim_offset`
                        // unchanged (previous completed segment end, or `None` -> `Some(0)`),
                        // never advancing across stripped leading Markdown markers.
                    }
                    SegmentKind::TailSummary => {
                        let est_ms = self
                            .segment_durations_override_ms
                            .get(&seg.segment_id)
                            .copied()
                            .unwrap_or(rec.estimated_duration_ms)
                            .max(1);
                        let total_chars = seg.spoken_text.chars().count();
                        let ratio = (played_ms as f64 / est_ms as f64).clamp(0.0, 1.0);
                        let est_chars = ((total_chars as f64) * ratio).floor() as usize;
                        let safe_chars = floor_chars_to_clause(&seg.spoken_text, est_chars);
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

    fn raw_context_at(&self, offset: usize) -> (bool, Option<char>) {
        if offset == 0 {
            (true, None)
        } else {
            let prev = self.generated[..offset].chars().next_back();
            let at_line_start = prev == Some('\n');
            (at_line_start, prev)
        }
    }

    fn process_streaming_generated(&mut self, actions: &mut Vec<RouterAction>) {
        if self.lane == SpeechLane::Silent || self.tail_handoff_triggered || self.budget_exceeded {
            return;
        }

        let (at_line_start, prev_char) = self.raw_context_at(self.processed_raw_offset);
        let unprocessed = &self.generated[self.processed_raw_offset..];
        if unprocessed.is_empty() {
            return;
        }

        // Eagerly check whether the unprocessed tail already contains a code fence or GFM table.
        let (pre_span, block_rel_offset) = self
            .sanitizer
            .sanitize_until_non_speakable_with_context(
                unprocessed,
                self.processed_raw_offset,
                at_line_start,
                prev_char,
            );

        if let Some(rel_end) = block_rel_offset {
            self.processed_raw_offset += rel_end;
            self.handle_non_speakable_hit(pre_span, actions);
            return;
        }

        // Otherwise only process up to a safe streaming boundary so incomplete links/URLs/paths
        // wait for the next delta.
        let safe_len = self
            .sanitizer
            .safe_streaming_prefix_len_with_context(unprocessed, at_line_start, prev_char);
        if safe_len == 0 {
            return;
        }

        let safe_slice = &unprocessed[..safe_len];
        let starts_with_ws = safe_slice.starts_with(char::is_whitespace);
        let ends_with_ws = safe_slice.ends_with(char::is_whitespace);
        let slice_start = self.processed_raw_offset;
        let span = self.sanitizer.sanitize_with_context(
            safe_slice,
            slice_start,
            at_line_start,
            prev_char,
        );
        self.processed_raw_offset += safe_len;

        if span.hit_code_fence || span.hit_table {
            self.last_raw_ended_with_ws = false;
            self.handle_non_speakable_hit(span, actions);
            return;
        }

        let needs_sep = self.last_raw_ended_with_ws || starts_with_ws;
        let sep_byte = if starts_with_ws {
            let lead_ws_len = safe_slice.len() - safe_slice.trim_start().len();
            slice_start + lead_ws_len
        } else {
            self.last_ws_end_byte.max(slice_start)
        };
        if !span.spoken_text.is_empty() {
            self.ingest_clean_span(span, needs_sep, sep_byte, actions);
            self.last_raw_ended_with_ws = ends_with_ws;
            self.last_ws_end_byte = self.processed_raw_offset;
        } else if ends_with_ws {
            self.last_raw_ended_with_ws = true;
            self.last_ws_end_byte = self.processed_raw_offset;
        }
    }

    fn handle_non_speakable_hit(
        &mut self,
        pre_span: SanitizedSpan,
        actions: &mut Vec<RouterAction>,
    ) {
        let is_code = pre_span.hit_code_fence;

        // If we already committed verbatim speech, emit any concise clean prose that preceded
        // the fence/table without repeating anything, then immediately hand off with a Bridge.
        if self.has_emitted_verbatim {
            if !pre_span.spoken_text.is_empty() {
                let segs = self
                    .chunker
                    .push_sanitized(&pre_span.spoken_text, &pre_span.anchors);
                for seg in segs {
                    self.emit_verbatim_segment(seg, actions);
                }
            }
            if let Some(tail_intro) = self.chunker.flush() {
                // Only speak the tiny pre-fence lead-in if it fits within budget.
                if self.verbatim_spoken_chars + tail_intro.spoken_text.chars().count()
                    <= self.config.speech_budget_chars
                {
                    self.emit_verbatim_segment(tail_intro, actions);
                }
            }
        } else {
            // Even in Guarded mode or FastTrack before first sentence: include pending chunker
            // lead-in chars and flush the concise pre-fence intro if it fits within budget.
            let combined_chars = self.guarded_buffered_chars
                + self.chunker.pending_char_count()
                + pre_span.spoken_text.chars().count();
            if combined_chars > 0 && combined_chars <= self.config.speech_budget_chars {
                let buffered = std::mem::take(&mut self.guarded_spans);
                self.guarded_buffered_chars = 0;
                for sp in buffered {
                    let segs = self.chunker.push_sanitized(&sp.spoken_text, &sp.anchors);
                    for seg in segs {
                        self.emit_verbatim_segment(seg, actions);
                    }
                }
                if !pre_span.spoken_text.is_empty() {
                    let segs = self
                        .chunker
                        .push_sanitized(&pre_span.spoken_text, &pre_span.anchors);
                    for seg in segs {
                        self.emit_verbatim_segment(seg, actions);
                    }
                }
                if let Some(seg) = self.chunker.flush() {
                    self.emit_verbatim_segment(seg, actions);
                }
            } else {
                self.guarded_spans.clear();
                self.guarded_buffered_chars = 0;
                self.chunker.clear_pending();
            }
        }

        // Zero-latency Bridge handoff (never re-reads previous verbatim text).
        self.tail_handoff_triggered = true;
        self.mode = SpeechMode::TailSummary;
        let (reason, phrase) = if is_code {
            ("code_fence_handoff", DEFAULT_CODE_BRIDGE_PHRASE)
        } else {
            ("table_handoff", DEFAULT_TABLE_BRIDGE_PHRASE)
        };
        actions.push(RouterAction::PlanUpdated {
            turn_id: self.turn_id.clone(),
            mode: SpeechMode::TailSummary,
            reason: Some(reason.to_owned()),
        });
        let bridge = self.make_aux_segment(SegmentKind::Bridge, phrase);
        self.record_segment(&bridge);
        actions.push(RouterAction::EmitSegment {
            segment: bridge,
            mode: SpeechMode::TailSummary,
        });
    }

    fn ingest_clean_span(
        &mut self,
        span: SanitizedSpan,
        needs_sep: bool,
        sep_byte: usize,
        actions: &mut Vec<RouterAction>,
    ) {
        if span.spoken_text.is_empty() {
            return;
        }

        if !self.guarded_committed {
            if needs_sep
                && let Some(prev) = self.guarded_spans.last()
            {
                let prev_char = prev.spoken_text.chars().last().unwrap_or(' ');
                if !matches!(prev_char, '，' | '。' | '！' | '？' | '；' | '、' | '：') {
                    self.guarded_buffered_chars += 1;
                    self.guarded_spans.push(SanitizedSpan {
                        spoken_text: " ".to_owned(),
                        anchors: vec![(1, floor_char_boundary(&self.generated, sep_byte))],
                        hit_code_fence: false,
                        hit_table: false,
                    });
                }
            }
            self.guarded_buffered_chars += span.spoken_text.chars().count();
            self.guarded_spans.push(span);

            // Release Guarded lookahead gate once enough clean prose arrives with no active tools.
            if self.active_tool_calls == 0
                && self.guarded_buffered_chars >= self.config.guarded_lookahead_chars
            {
                self.guarded_committed = true;
                let buffered = std::mem::take(&mut self.guarded_spans);
                self.guarded_buffered_chars = 0;
                for sp in buffered {
                    self.push_to_chunker_with_budget(sp, false, 0, actions);
                    if self.budget_exceeded {
                        break;
                    }
                }
            }
            return;
        }

        self.push_to_chunker_with_budget(span, needs_sep, sep_byte, actions);
    }

    fn push_to_chunker_with_budget(
        &mut self,
        span: SanitizedSpan,
        needs_sep: bool,
        sep_byte: usize,
        actions: &mut Vec<RouterAction>,
    ) {
        if self.budget_exceeded {
            return;
        }
        let mut segments = Vec::new();
        if needs_sep && !self.chunker.pending_text().is_empty() {
            let prev_char = self.chunker.pending_text().chars().last().unwrap_or(' ');
            if !prev_char.is_whitespace()
                && !matches!(prev_char, '，' | '。' | '！' | '？' | '；' | '、' | '：')
            {
                let aligned_sep = floor_char_boundary(&self.generated, sep_byte);
                segments.extend(self.chunker.push_sanitized(" ", &[(1, aligned_sep)]));
            }
        }
        segments.extend(
            self.chunker
                .push_sanitized(&span.spoken_text, &span.anchors),
        );
        for seg in segments {
            let seg_chars = seg.spoken_text.chars().count();
            if self.has_emitted_verbatim
                && self.verbatim_spoken_chars + seg_chars > self.config.speech_budget_chars
            {
                self.enter_budget_handoff(actions);
                return;
            }
            self.emit_verbatim_segment(seg, actions);
            if self.verbatim_spoken_chars >= self.config.speech_budget_chars {
                self.enter_budget_handoff(actions);
                return;
            }
        }
    }

    fn enter_budget_handoff(&mut self, actions: &mut Vec<RouterAction>) {
        if self.budget_exceeded {
            return;
        }
        self.budget_exceeded = true;
        self.mode = SpeechMode::TailSummary;
        self.deferred_tail_raw_start = Some(self.last_verbatim_raw_end);
        self.chunker.clear_pending();
        actions.push(RouterAction::PlanUpdated {
            turn_id: self.turn_id.clone(),
            mode: SpeechMode::TailSummary,
            reason: Some("speech_budget_reached".to_owned()),
        });
    }

    fn emit_verbatim_segment(&mut self, segment: SpeechSegment, actions: &mut Vec<RouterAction>) {
        self.has_emitted_verbatim = true;
        self.verbatim_spoken_chars += segment.spoken_text.chars().count();
        if let Some(end_byte) = segment_end_byte(&segment) {
            self.last_verbatim_raw_end = self.last_verbatim_raw_end.max(end_byte);
        }
        self.record_segment(&segment);
        actions.push(RouterAction::EmitSegment {
            segment,
            mode: self.mode,
        });
    }

    async fn finish_turn(&mut self, cancel: CancellationToken, actions: &mut Vec<RouterAction>) {
        if self.lane == SpeechLane::Silent || self.silenced_by_lag || self.tail_handoff_triggered {
            return;
        }

        // Process any remaining unprocessed raw bytes now that the turn is complete.
        if !self.budget_exceeded && self.processed_raw_offset < self.generated.len() {
            let (at_line_start, prev_char) = self.raw_context_at(self.processed_raw_offset);
            let tail = &self.generated[self.processed_raw_offset..];
            let starts_with_ws = tail.starts_with(char::is_whitespace);
            let slice_start = self.processed_raw_offset;
            let (pre_span, block_rel_offset) = self
                .sanitizer
                .sanitize_until_non_speakable_with_context(
                    tail,
                    slice_start,
                    at_line_start,
                    prev_char,
                );
            if let Some(rel_end) = block_rel_offset {
                self.processed_raw_offset += rel_end;
                self.handle_non_speakable_hit(pre_span, actions);
                return;
            }
            let span = self.sanitizer.sanitize_with_context(
                tail,
                slice_start,
                at_line_start,
                prev_char,
            );
            self.processed_raw_offset = self.generated.len();
            if span.hit_code_fence || span.hit_table {
                self.handle_non_speakable_hit(span, actions);
                return;
            }
            if !span.spoken_text.is_empty() {
                let needs_sep = self.last_raw_ended_with_ws || starts_with_ws;
                let sep_byte = if starts_with_ws {
                    let lead_ws_len = tail.len() - tail.trim_start().len();
                    slice_start + lead_ws_len
                } else {
                    self.last_ws_end_byte.max(slice_start)
                };
                if !self.guarded_committed {
                    if needs_sep && !self.guarded_spans.is_empty() {
                        self.guarded_buffered_chars += 1;
                        self.guarded_spans.push(SanitizedSpan {
                            spoken_text: " ".to_owned(),
                            anchors: vec![(1, floor_char_boundary(&self.generated, sep_byte))],
                            hit_code_fence: false,
                            hit_table: false,
                        });
                    }
                    self.guarded_buffered_chars += span.spoken_text.chars().count();
                    self.guarded_spans.push(span);
                } else {
                    self.push_to_chunker_with_budget(span, needs_sep, sep_byte, actions);
                }
            }
        }

        // Release any short Guarded prose on clean completion.
        if !self.budget_exceeded && !self.guarded_committed {
            self.guarded_committed = true;
            let buffered = std::mem::take(&mut self.guarded_spans);
            self.guarded_buffered_chars = 0;
            for sp in buffered {
                self.push_to_chunker_with_budget(sp, false, 0, actions);
                if self.budget_exceeded {
                    break;
                }
            }
        }

        // Flush remaining chunker text if still under budget.
        if !self.budget_exceeded {
            if let Some(final_seg) = self.chunker.flush() {
                let seg_chars = final_seg.spoken_text.chars().count();
                if self.has_emitted_verbatim
                    && self.verbatim_spoken_chars + seg_chars > self.config.speech_budget_chars
                {
                    self.enter_budget_handoff(actions);
                } else {
                    self.emit_verbatim_segment(final_seg, actions);
                    return;
                }
            } else {
                return;
            }
        }

        // Budget exceeded -> run Tail Handoff via injected TailSummarizer (never repeating
        // `already_spoken_text`), falling back to a lightweight Bridge on non-cancelled failure.
        if self.budget_exceeded && !self.tail_handoff_triggered {
            self.tail_handoff_triggered = true;
            if cancel.is_cancelled() {
                return;
            }
            let tail_start = floor_char_boundary(
                &self.generated,
                self.deferred_tail_raw_start
                    .unwrap_or(self.last_verbatim_raw_end),
            );
            let raw_remaining = &self.generated[tail_start..];
            let remaining_span = self.sanitizer.sanitize_str(raw_remaining);
            if remaining_span.spoken_text.trim().is_empty()
                && !remaining_span.hit_code_fence
                && !remaining_span.hit_table
            {
                return;
            }

            if remaining_span.spoken_text.trim().is_empty()
                && (remaining_span.hit_code_fence || remaining_span.hit_table)
            {
                let phrase = if remaining_span.hit_code_fence {
                    DEFAULT_CODE_BRIDGE_PHRASE
                } else {
                    DEFAULT_TABLE_BRIDGE_PHRASE
                };
                let bridge = self.make_aux_segment(SegmentKind::Bridge, phrase);
                self.record_segment(&bridge);
                actions.push(RouterAction::EmitSegment {
                    segment: bridge,
                    mode: SpeechMode::TailSummary,
                });
                return;
            }

            let remaining_text = raw_remaining.trim().to_owned();
            let already_spoken_text: String = self
                .emitted_segments
                .iter()
                .filter(|r| r.segment.kind == SegmentKind::Verbatim)
                .map(|r| r.segment.spoken_text.as_str())
                .collect();

            if let Some(ref summarizer) = self.summarizer {
                let req = TailSummaryRequest {
                    turn_id: self.turn_id.clone(),
                    already_spoken_text,
                    remaining_text,
                    budget_chars: self.config.tail_summary_budget_chars,
                };
                match summarizer.summarize_tail(req, cancel.clone()).await {
                    Ok(raw_summary) => {
                        if cancel.is_cancelled() {
                            return;
                        }
                        let clean = self.sanitizer.sanitize_str(&raw_summary).spoken_text;
                        if !clean.trim().is_empty() {
                            let seg =
                                self.make_aux_segment(SegmentKind::TailSummary, clean.trim());
                            self.record_segment(&seg);
                            actions.push(RouterAction::EmitSegment {
                                segment: seg,
                                mode: SpeechMode::TailSummary,
                            });
                            return;
                        }
                    }
                    Err(VoiceError::Cancelled) => {
                        return;
                    }
                    Err(_) => {
                        if cancel.is_cancelled() {
                            return;
                        }
                    }
                }
            }

            if cancel.is_cancelled() {
                return;
            }

            // Fallback lightweight Bridge when summarizer is missing, returns empty, or errors.
            let bridge = self.make_aux_segment(
                SegmentKind::Bridge,
                DEFAULT_TAIL_FALLBACK_BRIDGE_PHRASE,
            );
            self.record_segment(&bridge);
            actions.push(RouterAction::EmitSegment {
                segment: bridge,
                mode: SpeechMode::TailSummary,
            });
        }
    }

    fn make_aux_segment(&mut self, kind: SegmentKind, spoken_text: &str) -> SpeechSegment {
        let seq = self.extra_seg_seq;
        self.extra_seg_seq += 1;
        let tag = kind.as_str();
        SpeechSegment {
            segment_id: format!("{}-{tag}-{seq}", self.turn_id),
            turn_id: self.turn_id.clone(),
            kind,
            source: None,
            spoken_text: spoken_text.to_owned(),
            anchors: Vec::new(),
        }
    }

    fn record_segment(&mut self, segment: &SpeechSegment) {
        let est_ms = self
            .segment_durations_override_ms
            .get(&segment.segment_id)
            .copied()
            .unwrap_or_else(|| {
                let chars = segment.spoken_text.chars().count().max(1) as u64;
                chars.saturating_mul(self.config.estimated_ms_per_char.max(1))
            });
        self.emitted_segments.push(EmittedSegmentRecord {
            segment: segment.clone(),
            estimated_duration_ms: est_ms,
        });
    }
}

/// Classifies a turn into `Silent`, `FastTrack`, or `Guarded` based on safety valve and input cues.
pub fn classify_lane(safety_mode: OutputSafetyMode, ctx: &TurnSpeechContext) -> SpeechLane {
    match safety_mode {
        OutputSafetyMode::Silent => return SpeechLane::Silent,
        OutputSafetyMode::Auto if ctx.provenance != InputProvenance::UserVoice => {
            return SpeechLane::Silent;
        }
        OutputSafetyMode::Auto | OutputSafetyMode::VoiceFirst => {}
    }

    if ctx.has_attachments || ctx.has_heavy_tools {
        return SpeechLane::Guarded;
    }

    let prompt = ctx.user_prompt_text.trim();
    if prompt.chars().count() > 120 || prompt.contains('`') || prompt.contains("```") {
        return SpeechLane::Guarded;
    }

    let lower = prompt.to_ascii_lowercase();
    const GUARDED_KEYWORDS: &[&str] = &[
        "代码",
        "报错",
        "错误",
        "异常",
        "堆栈",
        "日志",
        "函数",
        "脚本",
        "表格",
        "对比表",
        "重构",
        "编译",
        "error",
        "panic",
        "exception",
        "traceback",
        "stack trace",
        "debug",
        "compile",
        "refactor",
        "sql",
        "json",
        "regex",
        "diff",
    ];
    if GUARDED_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
        return SpeechLane::Guarded;
    }

    SpeechLane::FastTrack
}

fn segment_end_byte(segment: &SpeechSegment) -> Option<usize> {
    segment
        .anchors
        .last()
        .map(|&(_, b)| b)
        .or_else(|| segment.source.as_ref().map(|r| r.end))
}

fn segment_start_byte(segment: &SpeechSegment) -> Option<usize> {
    segment
        .anchors
        .first()
        .map(|&(_, b)| b)
        .or_else(|| segment.source.as_ref().map(|r| r.start))
}

/// Conservatively maps `played_ms / estimated_duration_ms` inside an active `Verbatim` segment
/// to `(safe_spoken_chars, Option<raw_byte_offset>)`, flooring downward to the nearest clause or
/// punctuation anchor so barge-in truncation never over-reports unheard text.
fn estimate_conservative_verbatim_offset(
    segment: &SpeechSegment,
    played_ms: u64,
    estimated_duration_ms: u64,
) -> (usize, Option<usize>) {
    let total_chars = segment.spoken_text.chars().count();
    if total_chars == 0 || played_ms == 0 {
        return (0, segment_start_byte(segment));
    }

    let ratio = (played_ms as f64 / estimated_duration_ms.max(1) as f64).clamp(0.0, 1.0);
    let est_chars = ((total_chars as f64) * ratio).floor() as usize;

    let safe_chars = if est_chars >= total_chars {
        total_chars
    } else {
        floor_chars_to_clause(&segment.spoken_text, est_chars)
    };

    let raw_byte = lookup_anchor_floor(&segment.anchors, safe_chars as u32)
        .or_else(|| segment_start_byte(segment));
    (safe_chars, raw_byte)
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

/// Floors `est_chars` downward to the nearest completed punctuation/clause boundary `<= est_chars`.
/// If the segment contains punctuation, never over-reports into an unfinished clause (returns `0`
/// when `est_chars` has not yet crossed the first punctuation). If the segment contains no
/// punctuation at all, floors to the latest whitespace boundary `<= est_chars` or `est_chars`.
fn floor_chars_to_clause(text: &str, est_chars: usize) -> usize {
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
