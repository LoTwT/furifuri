//! Authoritative `SessionProjection` and 16–33ms `UiPatchCoalescer` for Rust -> QuickJS sync.
//!
//! All control-plane stream events enter the coalescer with `(turn_id, seq)`. Stale turns
//! and out-of-order sequences are discarded before mutating the projection, while accepted
//! deltas within the configured frame window are merged into a compact `UiPatchBatch`.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::events::{BlockMeta, BlockRole};
use crate::state_axes::{
    BackgroundTaskSnapshot, CompanionPhase, DEFAULT_MAX_BACKGROUND_TASKS, StateAxesSnapshot,
    derive_companion_phase, upsert_background_task,
};
use crate::voice::{LiveSessionState, SpeechCaptionSnapshot};

/// Minimum supported coalescing window (~60Hz).
pub const MIN_COALESCE_WINDOW_MS: u64 = 16;
/// Maximum supported coalescing window (~30Hz).
pub const MAX_COALESCE_WINDOW_MS: u64 = 33;
/// Default coalescing window (30Hz).
pub const DEFAULT_COALESCE_WINDOW_MS: u64 = 33;
/// Default cap on retained blocks inside a single session projection.
pub const DEFAULT_MAX_BLOCKS: usize = 2048;

/// Display block kinds defined in `docs/architecture.md` §2.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    Reasoning,
    Markdown,
    Code,
    ToolCall,
    Image,
    ArtifactCard,
    ErrorNotice,
}

impl BlockKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reasoning => "reasoning",
            Self::Markdown => "markdown",
            Self::Code => "code",
            Self::ToolCall => "tool_call",
            Self::Image => "image",
            Self::ArtifactCard => "artifact_card",
            Self::ErrorNotice => "error_notice",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "reasoning" => Some(Self::Reasoning),
            "markdown" => Some(Self::Markdown),
            "code" => Some(Self::Code),
            "tool_call" => Some(Self::ToolCall),
            "image" => Some(Self::Image),
            "artifact_card" => Some(Self::ArtifactCard),
            "error_notice" => Some(Self::ErrorNotice),
            _ => None,
        }
    }
}

/// Snapshot of a single display block inside [`SessionProjection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockSnapshot {
    pub block_id: String,
    pub turn_id: String,
    pub role: BlockRole,
    pub kind: BlockKind,
    pub content: String,
    pub meta: Option<BlockMeta>,
    pub completed: bool,
    pub last_seq: u64,
}

/// Snapshot of an in-progress draft transcript/input before commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftSnapshot {
    pub turn_id: String,
    pub stable_text: String,
    pub provisional_text: String,
}

/// Authoritative session projection returned by `get_snapshot()` for cold start
/// and window reopen / hot-reload recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProjection {
    pub conversation_id: String,
    pub epoch: u64,
    pub revision: u64,
    pub active_turn_id: Option<String>,
    pub axes: StateAxesSnapshot,
    pub companion_phase: CompanionPhase,
    pub blocks: Vec<BlockSnapshot>,
    pub draft: Option<DraftSnapshot>,
    #[serde(default)]
    pub speech_caption: Option<SpeechCaptionSnapshot>,
    #[serde(default)]
    pub background_tasks: Vec<BackgroundTaskSnapshot>,
    #[serde(default)]
    pub live_session_state: LiveSessionState,
    pub max_blocks: usize,
    pub total_accepted_events: u64,
    pub dropped_stale_events: u64,
}

impl Default for SessionProjection {
    fn default() -> Self {
        Self {
            conversation_id: String::new(),
            epoch: 0,
            revision: 0,
            active_turn_id: None,
            axes: StateAxesSnapshot::default(),
            companion_phase: CompanionPhase::Idle,
            blocks: Vec::new(),
            draft: None,
            speech_caption: None,
            background_tasks: Vec::new(),
            live_session_state: LiveSessionState::Disconnected,
            max_blocks: DEFAULT_MAX_BLOCKS,
            total_accepted_events: 0,
            dropped_stale_events: 0,
        }
    }
}

/// Control-plane events entering [`UiPatchCoalescer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum StreamEvent {
    TurnStarted {
        turn_id: String,
        seq: u64,
    },
    TurnCompleted {
        turn_id: String,
        seq: u64,
    },
    TurnInterrupted {
        turn_id: String,
        seq: u64,
    },
    BlockStarted {
        turn_id: String,
        seq: u64,
        block_id: String,
        kind: BlockKind,
        initial_text: String,
    },
    RichBlockStarted {
        turn_id: String,
        seq: u64,
        block_id: String,
        role: BlockRole,
        kind: BlockKind,
        initial_text: String,
        meta: Option<BlockMeta>,
    },
    BlockDelta {
        turn_id: String,
        seq: u64,
        block_id: String,
        delta: String,
    },
    BlockMetaUpdated {
        turn_id: String,
        seq: u64,
        block_id: String,
        meta: BlockMeta,
    },
    BlockCompleted {
        turn_id: String,
        seq: u64,
        block_id: String,
    },
    DraftUpdated {
        turn_id: String,
        seq: u64,
        stable_text: String,
        provisional_text: String,
    },
    DraftCleared {
        turn_id: String,
        seq: u64,
    },
    StateAxesUpdated {
        turn_id: String,
        seq: u64,
        axes: StateAxesSnapshot,
    },
    SpeechCaptionUpdated {
        turn_id: String,
        seq: u64,
        caption: SpeechCaptionSnapshot,
    },
    SpeechCaptionCleared {
        turn_id: String,
        seq: u64,
    },
    BackgroundTaskUpdated {
        turn_id: String,
        seq: u64,
        task: BackgroundTaskSnapshot,
    },
    LiveSessionStateUpdated {
        turn_id: String,
        seq: u64,
        state: LiveSessionState,
    },
}

impl StreamEvent {
    pub fn turn_id(&self) -> &str {
        match self {
            Self::TurnStarted { turn_id, .. }
            | Self::TurnCompleted { turn_id, .. }
            | Self::TurnInterrupted { turn_id, .. }
            | Self::BlockStarted { turn_id, .. }
            | Self::RichBlockStarted { turn_id, .. }
            | Self::BlockDelta { turn_id, .. }
            | Self::BlockMetaUpdated { turn_id, .. }
            | Self::BlockCompleted { turn_id, .. }
            | Self::DraftUpdated { turn_id, .. }
            | Self::DraftCleared { turn_id, .. }
            | Self::StateAxesUpdated { turn_id, .. }
            | Self::SpeechCaptionUpdated { turn_id, .. }
            | Self::SpeechCaptionCleared { turn_id, .. }
            | Self::BackgroundTaskUpdated { turn_id, .. }
            | Self::LiveSessionStateUpdated { turn_id, .. } => turn_id,
        }
    }

    pub fn seq(&self) -> u64 {
        match self {
            Self::TurnStarted { seq, .. }
            | Self::TurnCompleted { seq, .. }
            | Self::TurnInterrupted { seq, .. }
            | Self::BlockStarted { seq, .. }
            | Self::RichBlockStarted { seq, .. }
            | Self::BlockDelta { seq, .. }
            | Self::BlockMetaUpdated { seq, .. }
            | Self::BlockCompleted { seq, .. }
            | Self::DraftUpdated { seq, .. }
            | Self::DraftCleared { seq, .. }
            | Self::StateAxesUpdated { seq, .. }
            | Self::SpeechCaptionUpdated { seq, .. }
            | Self::SpeechCaptionCleared { seq, .. }
            | Self::BackgroundTaskUpdated { seq, .. }
            | Self::LiveSessionStateUpdated { seq, .. } => *seq,
        }
    }
}

/// Reason a stream event was dropped by [`UiPatchCoalescer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleReason {
    InvalidSeq,
    OutOfOrderSeq,
    TurnInactive,
    DuplicateBlockId,
    BlockNotFound,
    BlockAlreadyCompleted,
}

impl StaleReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidSeq => "invalid_seq",
            Self::OutOfOrderSeq => "out_of_order_seq",
            Self::TurnInactive => "turn_inactive",
            Self::DuplicateBlockId => "duplicate_block_id",
            Self::BlockNotFound => "block_not_found",
            Self::BlockAlreadyCompleted => "block_already_completed",
        }
    }
}

/// Outcome of ingesting a single [`StreamEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestResult {
    Accepted { revision: u64 },
    DroppedStale { reason: StaleReason },
}

/// Coalesced patch operations shipped across the Rust -> QuickJS boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UiPatchOp {
    TurnStarted {
        turn_id: String,
    },
    TurnCompleted {
        turn_id: String,
        last_seq: u64,
    },
    TurnInterrupted {
        turn_id: String,
        last_seq: u64,
    },
    BlockStarted {
        turn_id: String,
        block_id: String,
        role: BlockRole,
        kind: BlockKind,
        initial_text: String,
        meta: Option<BlockMeta>,
        last_seq: u64,
    },
    BlockDelta {
        turn_id: String,
        block_id: String,
        delta: String,
        last_seq: u64,
    },
    BlockMetaUpdated {
        turn_id: String,
        block_id: String,
        meta: BlockMeta,
        last_seq: u64,
    },
    BlockCompleted {
        turn_id: String,
        block_id: String,
        last_seq: u64,
    },
    DraftUpdated {
        turn_id: String,
        stable_text: String,
        provisional_text: String,
    },
    DraftCleared {
        turn_id: String,
    },
    StateAxesUpdated {
        axes: StateAxesSnapshot,
        companion_phase: CompanionPhase,
        last_seq: u64,
    },
    SpeechCaptionUpdated {
        caption: SpeechCaptionSnapshot,
        last_seq: u64,
    },
    SpeechCaptionCleared {
        turn_id: String,
        last_seq: u64,
    },
    BackgroundTaskUpdated {
        task: BackgroundTaskSnapshot,
        last_seq: u64,
    },
    LiveSessionStateUpdated {
        state: LiveSessionState,
        last_seq: u64,
    },
}

/// A single coalesced batch spanning `(base_revision, target_revision]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiPatchBatch {
    pub conversation_id: String,
    pub epoch: u64,
    pub base_revision: u64,
    pub target_revision: u64,
    pub window_ms: u64,
    pub max_blocks: usize,
    pub emitted_at_ms: u64,
    pub coalesced_delta_count: u64,
    pub dropped_stale_count: u64,
    pub total_dropped_stale_events: u64,
    pub ops: Vec<UiPatchOp>,
}

/// Error returned when a client attempts to apply an out-of-sync [`UiPatchBatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchApplyError {
    RevisionMismatch { expected: u64, got: u64 },
    EpochMismatch { expected: u64, got: u64 },
}

impl fmt::Display for PatchApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RevisionMismatch { expected, got } => {
                write!(
                    f,
                    "patch base revision mismatch: client at {expected}, batch expects {got}; call get_snapshot()"
                )
            }
            Self::EpochMismatch { expected, got } => {
                write!(
                    f,
                    "patch epoch mismatch: client at {expected}, batch expects {got}; call get_snapshot()"
                )
            }
        }
    }
}

impl std::error::Error for PatchApplyError {}

/// Configuration for [`UiPatchCoalescer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoalescerConfig {
    pub window_ms: u64,
    pub max_blocks: usize,
}

impl Default for CoalescerConfig {
    fn default() -> Self {
        Self {
            window_ms: DEFAULT_COALESCE_WINDOW_MS,
            max_blocks: DEFAULT_MAX_BLOCKS,
        }
    }
}

impl CoalescerConfig {
    /// Creates a config with `window_ms` clamped to the architecture's 16–33ms range.
    pub fn clamped(window_ms: u64) -> Self {
        Self {
            window_ms: window_ms.clamp(MIN_COALESCE_WINDOW_MS, MAX_COALESCE_WINDOW_MS),
            max_blocks: DEFAULT_MAX_BLOCKS,
        }
    }
}

/// Stateful Rust-side projection + 16–33ms delta coalescer.
pub struct UiPatchCoalescer {
    config: CoalescerConfig,
    projection: SessionProjection,
    last_seq_by_turn: HashMap<String, u64>,
    last_axes_seq: u64,
    last_caption_seq: u64,
    last_background_task_seq: u64,
    last_live_state_seq: u64,
    closed_turns: HashSet<String>,
    interrupted_turns: HashSet<String>,
    seen_blocks: HashSet<(String, String)>,
    pending_ops: Vec<UiPatchOp>,
    batch_started_at_ms: Option<u64>,
    batch_base_revision: u64,
    batch_coalesced_deltas: u64,
    batch_dropped_stale: u64,
}

impl Default for UiPatchCoalescer {
    fn default() -> Self {
        Self::new(CoalescerConfig::default())
    }
}

impl UiPatchCoalescer {
    pub fn new(config: CoalescerConfig) -> Self {
        let clamped = CoalescerConfig {
            window_ms: config
                .window_ms
                .clamp(MIN_COALESCE_WINDOW_MS, MAX_COALESCE_WINDOW_MS),
            max_blocks: config.max_blocks.max(1),
        };
        let projection = SessionProjection {
            max_blocks: clamped.max_blocks,
            ..SessionProjection::default()
        };
        Self {
            config: clamped,
            projection,
            last_seq_by_turn: HashMap::new(),
            last_axes_seq: 0,
            last_caption_seq: 0,
            last_background_task_seq: 0,
            last_live_state_seq: 0,
            closed_turns: HashSet::new(),
            interrupted_turns: HashSet::new(),
            seen_blocks: HashSet::new(),
            pending_ops: Vec::new(),
            batch_started_at_ms: None,
            batch_base_revision: 0,
            batch_coalesced_deltas: 0,
            batch_dropped_stale: 0,
        }
    }

    pub fn config(&self) -> CoalescerConfig {
        self.config
    }

    /// Updates the coalescing window (clamped to 16–33ms) and returns the effective value.
    pub fn set_window_ms(&mut self, window_ms: u64) -> u64 {
        self.config.window_ms = window_ms.clamp(MIN_COALESCE_WINDOW_MS, MAX_COALESCE_WINDOW_MS);
        self.config.window_ms
    }

    /// Clears all session state and pending ops, resetting revision to `0`.
    pub fn reset(&mut self) {
        self.projection = SessionProjection {
            max_blocks: self.config.max_blocks,
            ..SessionProjection::default()
        };
        self.last_seq_by_turn.clear();
        self.last_axes_seq = 0;
        self.last_caption_seq = 0;
        self.last_background_task_seq = 0;
        self.last_live_state_seq = 0;
        self.closed_turns.clear();
        self.interrupted_turns.clear();
        self.seen_blocks.clear();
        self.pending_ops.clear();
        self.batch_started_at_ms = None;
        self.batch_base_revision = 0;
        self.batch_coalesced_deltas = 0;
        self.batch_dropped_stale = 0;
    }

    /// Hydrates the projection for a conversation switch or initial load.
    ///
    /// Increments `epoch`, resets `revision` to `0`, clears prior conversation tracking sets
    /// (`closed_turns`, `seen_blocks`, `last_seq_by_turn`, `last_axes_seq`) to bound memory,
    /// installs the loaded blocks and orthogonal state axes, and returns the fresh snapshot.
    pub fn hydrate_conversation(
        &mut self,
        conversation_id: impl Into<String>,
        blocks: Vec<BlockSnapshot>,
        axes: StateAxesSnapshot,
    ) -> SessionProjection {
        self.hydrate_conversation_with_tasks(conversation_id, blocks, axes, Vec::new())
    }

    /// Hydrates the projection for a conversation switch or initial load while restoring any
    /// active/recent `background_tasks` scoped to that conversation.
    pub fn hydrate_conversation_with_tasks(
        &mut self,
        conversation_id: impl Into<String>,
        mut blocks: Vec<BlockSnapshot>,
        axes: StateAxesSnapshot,
        background_tasks: Vec<BackgroundTaskSnapshot>,
    ) -> SessionProjection {
        let next_epoch = self.projection.epoch + 1;
        let preserved_live_state = self.projection.live_session_state;
        if blocks.len() > self.config.max_blocks {
            let overflow = blocks.len() - self.config.max_blocks;
            blocks.drain(0..overflow);
        }

        self.last_seq_by_turn.clear();
        self.last_axes_seq = 0;
        self.last_caption_seq = 0;
        self.last_background_task_seq = 0;
        self.last_live_state_seq = 0;
        self.closed_turns.clear();
        self.interrupted_turns.clear();
        self.seen_blocks.clear();
        self.pending_ops.clear();
        self.batch_started_at_ms = None;
        self.batch_base_revision = 0;
        self.batch_coalesced_deltas = 0;
        self.batch_dropped_stale = 0;

        for block in &blocks {
            self.seen_blocks
                .insert((block.turn_id.clone(), block.block_id.clone()));
            let entry = self
                .last_seq_by_turn
                .entry(block.turn_id.clone())
                .or_insert(0);
            if block.last_seq > *entry {
                *entry = block.last_seq;
            }
        }

        let mut bounded_tasks = Vec::new();
        for task in background_tasks {
            upsert_background_task(&mut bounded_tasks, task, DEFAULT_MAX_BACKGROUND_TASKS);
        }

        let companion_phase = derive_companion_phase(&axes);
        self.projection = SessionProjection {
            conversation_id: conversation_id.into(),
            epoch: next_epoch,
            revision: 0,
            active_turn_id: None,
            axes,
            companion_phase,
            blocks,
            draft: None,
            speech_caption: None,
            background_tasks: bounded_tasks,
            live_session_state: preserved_live_state,
            max_blocks: self.config.max_blocks,
            total_accepted_events: 0,
            dropped_stale_events: 0,
        };

        self.projection.clone()
    }

    /// Updates the session-wide `live_session_state` on the authoritative projection
    /// snapshot (used during conversation hydration so cold-start / switch always mirrors
    /// the real `LiveCoordinator` state).
    pub fn set_live_session_state(&mut self, state: LiveSessionState) {
        self.projection.live_session_state = state;
    }

    /// Returns a full authoritative snapshot for initial mount or window reopen recovery.
    pub fn get_snapshot(&self) -> SessionProjection {
        self.projection.clone()
    }

    /// Returns the number of queued (post-coalescing) operations waiting to flush.
    pub fn pending_op_count(&self) -> usize {
        self.pending_ops.len()
    }

    /// Ingests a control-plane stream event at monotonic timestamp `now_ms`.
    pub fn ingest(&mut self, event: StreamEvent, now_ms: u64) -> IngestResult {
        let turn_id = event.turn_id().to_owned();
        let seq = event.seq();

        if seq == 0 {
            return self.record_drop(StaleReason::InvalidSeq);
        }

        // Session-level orthogonal state-axis updates remain valid between turns and
        // immediately after turn completion, gated by their own monotonic epoch sequence.
        if let StreamEvent::StateAxesUpdated { axes, .. } = event {
            if seq <= self.last_axes_seq {
                return self.record_drop(StaleReason::OutOfOrderSeq);
            }
            if self.batch_started_at_ms.is_none() {
                self.batch_started_at_ms = Some(now_ms);
                self.batch_base_revision = self.projection.revision;
            }
            self.last_axes_seq = seq;
            self.projection.revision += 1;
            self.projection.total_accepted_events += 1;
            let revision = self.projection.revision;
            let companion_phase = derive_companion_phase(&axes);
            self.projection.axes = axes.clone();
            self.projection.companion_phase = companion_phase;
            self.enqueue_coalesced(UiPatchOp::StateAxesUpdated {
                axes,
                companion_phase,
                last_seq: seq,
            });
            return IngestResult::Accepted { revision };
        }

        // Speech captions may trail after `TurnCompleted` while TTS tail audio finishes,
        // or be cleared with an empty `turn_id` on manual stop; late updates for an
        // explicitly interrupted turn are still rejected as `TurnInactive`.
        match event {
            StreamEvent::SpeechCaptionUpdated {
                turn_id,
                seq,
                caption,
            } => {
                if (!turn_id.is_empty() && self.interrupted_turns.contains(&turn_id))
                    || (!caption.turn_id.is_empty()
                        && self.interrupted_turns.contains(&caption.turn_id))
                {
                    return self.record_drop(StaleReason::TurnInactive);
                }
                if seq <= self.last_caption_seq {
                    return self.record_drop(StaleReason::OutOfOrderSeq);
                }
                if self.batch_started_at_ms.is_none() {
                    self.batch_started_at_ms = Some(now_ms);
                    self.batch_base_revision = self.projection.revision;
                }
                self.last_caption_seq = seq;
                self.projection.revision += 1;
                self.projection.total_accepted_events += 1;
                let revision = self.projection.revision;
                self.projection.speech_caption = Some(caption.clone());
                self.enqueue_coalesced(UiPatchOp::SpeechCaptionUpdated {
                    caption,
                    last_seq: seq,
                });
                return IngestResult::Accepted { revision };
            }
            StreamEvent::SpeechCaptionCleared { turn_id, seq } => {
                if seq <= self.last_caption_seq {
                    return self.record_drop(StaleReason::OutOfOrderSeq);
                }
                if self.batch_started_at_ms.is_none() {
                    self.batch_started_at_ms = Some(now_ms);
                    self.batch_base_revision = self.projection.revision;
                }
                self.last_caption_seq = seq;
                self.projection.revision += 1;
                self.projection.total_accepted_events += 1;
                let revision = self.projection.revision;
                if turn_id.is_empty()
                    || self
                        .projection
                        .speech_caption
                        .as_ref()
                        .is_some_and(|c| c.turn_id == turn_id)
                {
                    self.projection.speech_caption = None;
                }
                self.enqueue_coalesced(UiPatchOp::SpeechCaptionCleared {
                    turn_id,
                    last_seq: seq,
                });
                return IngestResult::Accepted { revision };
            }
            StreamEvent::BackgroundTaskUpdated { task, seq, .. } => {
                if seq <= self.last_background_task_seq {
                    return self.record_drop(StaleReason::OutOfOrderSeq);
                }
                if self.batch_started_at_ms.is_none() {
                    self.batch_started_at_ms = Some(now_ms);
                    self.batch_base_revision = self.projection.revision;
                }
                self.last_background_task_seq = seq;
                self.projection.revision += 1;
                self.projection.total_accepted_events += 1;
                let revision = self.projection.revision;
                upsert_background_task(
                    &mut self.projection.background_tasks,
                    task.clone(),
                    DEFAULT_MAX_BACKGROUND_TASKS,
                );
                self.enqueue_coalesced(UiPatchOp::BackgroundTaskUpdated {
                    task,
                    last_seq: seq,
                });
                return IngestResult::Accepted { revision };
            }
            StreamEvent::LiveSessionStateUpdated { state, seq, .. } => {
                if seq <= self.last_live_state_seq {
                    return self.record_drop(StaleReason::OutOfOrderSeq);
                }
                if self.batch_started_at_ms.is_none() {
                    self.batch_started_at_ms = Some(now_ms);
                    self.batch_base_revision = self.projection.revision;
                }
                self.last_live_state_seq = seq;
                self.projection.revision += 1;
                self.projection.total_accepted_events += 1;
                let revision = self.projection.revision;
                self.projection.live_session_state = state;
                self.enqueue_coalesced(UiPatchOp::LiveSessionStateUpdated {
                    state,
                    last_seq: seq,
                });
                return IngestResult::Accepted { revision };
            }
            _ => {}
        }

        if self.closed_turns.contains(&turn_id) {
            return self.record_drop(StaleReason::TurnInactive);
        }

        if let Some(&last_seq) = self.last_seq_by_turn.get(&turn_id)
            && seq <= last_seq
        {
            return self.record_drop(StaleReason::OutOfOrderSeq);
        }

        // Validate block-specific preconditions before advancing revision or seq.
        match &event {
            StreamEvent::BlockStarted { block_id, .. }
            | StreamEvent::RichBlockStarted { block_id, .. } => {
                if self.seen_blocks.contains(&(turn_id.clone(), block_id.clone())) {
                    return self.record_drop(StaleReason::DuplicateBlockId);
                }
            }
            StreamEvent::BlockDelta { block_id, .. }
            | StreamEvent::BlockMetaUpdated { block_id, .. }
            | StreamEvent::BlockCompleted { block_id, .. } => {
                let Some(existing) = self
                    .projection
                    .blocks
                    .iter()
                    .find(|b| b.turn_id == turn_id && b.block_id == *block_id)
                else {
                    return self.record_drop(StaleReason::BlockNotFound);
                };
                if existing.completed {
                    return self.record_drop(StaleReason::BlockAlreadyCompleted);
                }
            }
            _ => {}
        }

        if self.batch_started_at_ms.is_none() {
            self.batch_started_at_ms = Some(now_ms);
            self.batch_base_revision = self.projection.revision;
        }

        self.last_seq_by_turn.insert(turn_id.clone(), seq);
        self.projection.revision += 1;
        self.projection.total_accepted_events += 1;
        let revision = self.projection.revision;

        let op = match event {
            StreamEvent::TurnStarted { turn_id, .. } => {
                self.projection.active_turn_id = Some(turn_id.clone());
                UiPatchOp::TurnStarted { turn_id }
            }
            StreamEvent::TurnCompleted { turn_id, seq } => {
                self.closed_turns.insert(turn_id.clone());
                if self.projection.active_turn_id.as_deref() == Some(turn_id.as_str()) {
                    self.projection.active_turn_id = None;
                }
                if self
                    .projection
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.turn_id == turn_id)
                {
                    self.projection.draft = None;
                }
                for block in &mut self.projection.blocks {
                    if block.turn_id == turn_id && !block.completed {
                        block.completed = true;
                        block.last_seq = seq;
                    }
                }
                UiPatchOp::TurnCompleted {
                    turn_id,
                    last_seq: seq,
                }
            }
            StreamEvent::TurnInterrupted { turn_id, seq } => {
                self.closed_turns.insert(turn_id.clone());
                self.interrupted_turns.insert(turn_id.clone());
                if self.projection.active_turn_id.as_deref() == Some(turn_id.as_str()) {
                    self.projection.active_turn_id = None;
                }
                if self
                    .projection
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.turn_id == turn_id)
                {
                    self.projection.draft = None;
                }
                if self
                    .projection
                    .speech_caption
                    .as_ref()
                    .is_some_and(|c| c.turn_id == turn_id)
                {
                    self.projection.speech_caption = None;
                }
                for block in &mut self.projection.blocks {
                    if block.turn_id == turn_id && !block.completed {
                        block.completed = true;
                        block.last_seq = seq;
                    }
                }
                UiPatchOp::TurnInterrupted {
                    turn_id,
                    last_seq: seq,
                }
            }
            StreamEvent::BlockStarted {
                turn_id,
                seq,
                block_id,
                kind,
                initial_text,
            } => {
                self.seen_blocks.insert((turn_id.clone(), block_id.clone()));
                if self.projection.blocks.len() >= self.config.max_blocks {
                    let overflow = self.projection.blocks.len() + 1 - self.config.max_blocks;
                    self.projection.blocks.drain(0..overflow);
                }
                self.projection.blocks.push(BlockSnapshot {
                    block_id: block_id.clone(),
                    turn_id: turn_id.clone(),
                    role: BlockRole::Assistant,
                    kind,
                    content: initial_text.clone(),
                    meta: None,
                    completed: false,
                    last_seq: seq,
                });
                UiPatchOp::BlockStarted {
                    turn_id,
                    block_id,
                    role: BlockRole::Assistant,
                    kind,
                    initial_text,
                    meta: None,
                    last_seq: seq,
                }
            }
            StreamEvent::RichBlockStarted {
                turn_id,
                seq,
                block_id,
                role,
                kind,
                initial_text,
                meta,
            } => {
                self.seen_blocks.insert((turn_id.clone(), block_id.clone()));
                if self.projection.blocks.len() >= self.config.max_blocks {
                    let overflow = self.projection.blocks.len() + 1 - self.config.max_blocks;
                    self.projection.blocks.drain(0..overflow);
                }
                self.projection.blocks.push(BlockSnapshot {
                    block_id: block_id.clone(),
                    turn_id: turn_id.clone(),
                    role,
                    kind,
                    content: initial_text.clone(),
                    meta: meta.clone(),
                    completed: false,
                    last_seq: seq,
                });
                UiPatchOp::BlockStarted {
                    turn_id,
                    block_id,
                    role,
                    kind,
                    initial_text,
                    meta,
                    last_seq: seq,
                }
            }
            StreamEvent::BlockDelta {
                turn_id,
                seq,
                block_id,
                delta,
            } => {
                if let Some(block) = self
                    .projection
                    .blocks
                    .iter_mut()
                    .find(|b| b.turn_id == turn_id && b.block_id == block_id)
                {
                    block.content.push_str(&delta);
                    block.last_seq = seq;
                }
                UiPatchOp::BlockDelta {
                    turn_id,
                    block_id,
                    delta,
                    last_seq: seq,
                }
            }
            StreamEvent::BlockMetaUpdated {
                turn_id,
                seq,
                block_id,
                meta,
            } => {
                if let Some(block) = self
                    .projection
                    .blocks
                    .iter_mut()
                    .find(|b| b.turn_id == turn_id && b.block_id == block_id)
                {
                    block.meta = Some(meta.clone());
                    block.last_seq = seq;
                }
                UiPatchOp::BlockMetaUpdated {
                    turn_id,
                    block_id,
                    meta,
                    last_seq: seq,
                }
            }
            StreamEvent::BlockCompleted {
                turn_id,
                seq,
                block_id,
            } => {
                if let Some(block) = self
                    .projection
                    .blocks
                    .iter_mut()
                    .find(|b| b.turn_id == turn_id && b.block_id == block_id)
                {
                    block.completed = true;
                    block.last_seq = seq;
                }
                UiPatchOp::BlockCompleted {
                    turn_id,
                    block_id,
                    last_seq: seq,
                }
            }
            StreamEvent::DraftUpdated {
                turn_id,
                stable_text,
                provisional_text,
                ..
            } => {
                self.projection.draft = Some(DraftSnapshot {
                    turn_id: turn_id.clone(),
                    stable_text: stable_text.clone(),
                    provisional_text: provisional_text.clone(),
                });
                UiPatchOp::DraftUpdated {
                    turn_id,
                    stable_text,
                    provisional_text,
                }
            }
            StreamEvent::DraftCleared { turn_id, .. } => {
                if self
                    .projection
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.turn_id == turn_id)
                {
                    self.projection.draft = None;
                }
                UiPatchOp::DraftCleared { turn_id }
            }
            StreamEvent::StateAxesUpdated { .. }
            | StreamEvent::SpeechCaptionUpdated { .. }
            | StreamEvent::SpeechCaptionCleared { .. }
            | StreamEvent::BackgroundTaskUpdated { .. }
            | StreamEvent::LiveSessionStateUpdated { .. } => unreachable!("handled above"),
        };

        self.enqueue_coalesced(op);
        IngestResult::Accepted { revision }
    }

    /// Flushes the pending patch batch if `now_ms` has reached or passed the coalescing window.
    pub fn flush_if_due(&mut self, now_ms: u64) -> Option<UiPatchBatch> {
        let started_at = self.batch_started_at_ms?;
        if now_ms.saturating_sub(started_at) < self.config.window_ms {
            return None;
        }
        self.flush(now_ms)
    }

    /// Immediately flushes all pending ops into a [`UiPatchBatch`], if any exist.
    pub fn flush(&mut self, now_ms: u64) -> Option<UiPatchBatch> {
        if self.pending_ops.is_empty() {
            self.batch_started_at_ms = None;
            return None;
        }
        let ops = std::mem::take(&mut self.pending_ops);
        let batch = UiPatchBatch {
            conversation_id: self.projection.conversation_id.clone(),
            epoch: self.projection.epoch,
            base_revision: self.batch_base_revision,
            target_revision: self.projection.revision,
            window_ms: self.config.window_ms,
            max_blocks: self.config.max_blocks,
            emitted_at_ms: now_ms,
            coalesced_delta_count: self.batch_coalesced_deltas,
            dropped_stale_count: self.batch_dropped_stale,
            total_dropped_stale_events: self.projection.dropped_stale_events,
            ops,
        };
        self.batch_started_at_ms = None;
        self.batch_base_revision = self.projection.revision;
        self.batch_coalesced_deltas = 0;
        self.batch_dropped_stale = 0;
        Some(batch)
    }

    fn record_drop(&mut self, reason: StaleReason) -> IngestResult {
        self.projection.dropped_stale_events += 1;
        self.batch_dropped_stale += 1;
        IngestResult::DroppedStale { reason }
    }

    fn enqueue_coalesced(&mut self, op: UiPatchOp) {
        match op {
            UiPatchOp::BlockDelta {
                turn_id,
                block_id,
                delta,
                last_seq,
            } => {
                // Coalesce into the most recent pending BlockDelta or BlockStarted for the same
                // block unless a BlockCompleted for that block sits after it.
                for pending in self.pending_ops.iter_mut().rev() {
                    match pending {
                        UiPatchOp::BlockDelta {
                            turn_id: p_turn,
                            block_id: p_block,
                            delta: p_delta,
                            last_seq: p_seq,
                        } if *p_turn == turn_id && *p_block == block_id => {
                            p_delta.push_str(&delta);
                            *p_seq = last_seq;
                            self.batch_coalesced_deltas += 1;
                            return;
                        }
                        UiPatchOp::BlockStarted {
                            turn_id: p_turn,
                            block_id: p_block,
                            initial_text,
                            last_seq: p_seq,
                            ..
                        } if *p_turn == turn_id && *p_block == block_id => {
                            initial_text.push_str(&delta);
                            *p_seq = last_seq;
                            self.batch_coalesced_deltas += 1;
                            return;
                        }
                        UiPatchOp::BlockCompleted {
                            turn_id: p_turn,
                            block_id: p_block,
                            ..
                        }
                        | UiPatchOp::BlockMetaUpdated {
                            turn_id: p_turn,
                            block_id: p_block,
                            ..
                        } if *p_turn == turn_id && *p_block == block_id => {
                            break;
                        }
                        _ => {}
                    }
                }
                self.pending_ops.push(UiPatchOp::BlockDelta {
                    turn_id,
                    block_id,
                    delta,
                    last_seq,
                });
            }
            UiPatchOp::DraftUpdated {
                turn_id,
                stable_text,
                provisional_text,
            } => {
                if let Some(UiPatchOp::DraftUpdated {
                    turn_id: p_turn,
                    stable_text: p_stable,
                    provisional_text: p_prov,
                }) = self.pending_ops.last_mut()
                    && *p_turn == turn_id
                {
                    *p_stable = stable_text;
                    *p_prov = provisional_text;
                    self.batch_coalesced_deltas += 1;
                    return;
                }
                self.pending_ops.push(UiPatchOp::DraftUpdated {
                    turn_id,
                    stable_text,
                    provisional_text,
                });
            }
            UiPatchOp::BlockMetaUpdated {
                turn_id,
                block_id,
                meta,
                last_seq,
            } => {
                for pending in self.pending_ops.iter_mut().rev() {
                    match pending {
                        UiPatchOp::BlockMetaUpdated {
                            turn_id: p_turn,
                            block_id: p_block,
                            meta: p_meta,
                            last_seq: p_seq,
                        } if *p_turn == turn_id && *p_block == block_id => {
                            *p_meta = meta;
                            *p_seq = last_seq;
                            self.batch_coalesced_deltas += 1;
                            return;
                        }
                        UiPatchOp::BlockStarted {
                            turn_id: p_turn,
                            block_id: p_block,
                            meta: p_meta,
                            last_seq: p_seq,
                            ..
                        } if *p_turn == turn_id && *p_block == block_id => {
                            *p_meta = Some(meta);
                            *p_seq = last_seq;
                            self.batch_coalesced_deltas += 1;
                            return;
                        }
                        UiPatchOp::BlockCompleted {
                            turn_id: p_turn,
                            block_id: p_block,
                            ..
                        }
                        | UiPatchOp::BlockDelta {
                            turn_id: p_turn,
                            block_id: p_block,
                            ..
                        } if *p_turn == turn_id && *p_block == block_id => {
                            break;
                        }
                        _ => {}
                    }
                }
                self.pending_ops.push(UiPatchOp::BlockMetaUpdated {
                    turn_id,
                    block_id,
                    meta,
                    last_seq,
                });
            }
            UiPatchOp::StateAxesUpdated {
                axes,
                companion_phase,
                last_seq,
            } => {
                if let Some(UiPatchOp::StateAxesUpdated {
                    axes: p_axes,
                    companion_phase: p_phase,
                    last_seq: p_seq,
                }) = self.pending_ops.last_mut()
                {
                    *p_axes = axes;
                    *p_phase = companion_phase;
                    *p_seq = last_seq;
                    self.batch_coalesced_deltas += 1;
                    return;
                }
                self.pending_ops.push(UiPatchOp::StateAxesUpdated {
                    axes,
                    companion_phase,
                    last_seq,
                });
            }
            UiPatchOp::SpeechCaptionUpdated { caption, last_seq } => {
                if let Some(UiPatchOp::SpeechCaptionUpdated {
                    caption: p_caption,
                    last_seq: p_seq,
                }) = self.pending_ops.last_mut()
                {
                    *p_caption = caption;
                    *p_seq = last_seq;
                    self.batch_coalesced_deltas += 1;
                    return;
                }
                self.pending_ops
                    .push(UiPatchOp::SpeechCaptionUpdated { caption, last_seq });
            }
            UiPatchOp::BackgroundTaskUpdated { task, last_seq } => {
                for pending in self.pending_ops.iter_mut().rev() {
                    if let UiPatchOp::BackgroundTaskUpdated {
                        task: p_task,
                        last_seq: p_seq,
                    } = pending
                        && p_task.task_id == task.task_id
                    {
                        *p_task = task;
                        *p_seq = last_seq;
                        self.batch_coalesced_deltas += 1;
                        return;
                    }
                }
                self.pending_ops
                    .push(UiPatchOp::BackgroundTaskUpdated { task, last_seq });
            }
            UiPatchOp::LiveSessionStateUpdated { state, last_seq } => {
                if let Some(UiPatchOp::LiveSessionStateUpdated {
                    state: p_state,
                    last_seq: p_seq,
                }) = self.pending_ops.last_mut()
                {
                    *p_state = state;
                    *p_seq = last_seq;
                    self.batch_coalesced_deltas += 1;
                    return;
                }
                self.pending_ops
                    .push(UiPatchOp::LiveSessionStateUpdated { state, last_seq });
            }
            other => self.pending_ops.push(other),
        }
    }
}

/// Applies a [`UiPatchBatch`] to a client-side [`SessionProjection`].
pub fn apply_patch_batch(
    projection: &mut SessionProjection,
    batch: &UiPatchBatch,
) -> Result<(), PatchApplyError> {
    if projection.epoch != batch.epoch {
        return Err(PatchApplyError::EpochMismatch {
            expected: projection.epoch,
            got: batch.epoch,
        });
    }
    if projection.revision != batch.base_revision {
        return Err(PatchApplyError::RevisionMismatch {
            expected: projection.revision,
            got: batch.base_revision,
        });
    }

    let max_blocks = batch.max_blocks.max(1);
    projection.max_blocks = max_blocks;

    for op in &batch.ops {
        match op {
            UiPatchOp::TurnStarted { turn_id } => {
                projection.active_turn_id = Some(turn_id.clone());
            }
            UiPatchOp::TurnCompleted { turn_id, last_seq } => {
                if projection.active_turn_id.as_deref() == Some(turn_id.as_str()) {
                    projection.active_turn_id = None;
                }
                if projection
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.turn_id == *turn_id)
                {
                    projection.draft = None;
                }
                for block in &mut projection.blocks {
                    if block.turn_id == *turn_id && !block.completed {
                        block.completed = true;
                        block.last_seq = block.last_seq.max(*last_seq);
                    }
                }
            }
            UiPatchOp::TurnInterrupted { turn_id, last_seq } => {
                if projection.active_turn_id.as_deref() == Some(turn_id.as_str()) {
                    projection.active_turn_id = None;
                }
                if projection
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.turn_id == *turn_id)
                {
                    projection.draft = None;
                }
                if projection
                    .speech_caption
                    .as_ref()
                    .is_some_and(|c| c.turn_id == *turn_id)
                {
                    projection.speech_caption = None;
                }
                for block in &mut projection.blocks {
                    if block.turn_id == *turn_id && !block.completed {
                        block.completed = true;
                        block.last_seq = block.last_seq.max(*last_seq);
                    }
                }
            }
            UiPatchOp::BlockStarted {
                turn_id,
                block_id,
                role,
                kind,
                initial_text,
                meta,
                last_seq,
            } => {
                if projection.blocks.len() >= max_blocks {
                    let overflow = projection.blocks.len() + 1 - max_blocks;
                    projection.blocks.drain(0..overflow);
                }
                projection.blocks.push(BlockSnapshot {
                    block_id: block_id.clone(),
                    turn_id: turn_id.clone(),
                    role: *role,
                    kind: *kind,
                    content: initial_text.clone(),
                    meta: meta.clone(),
                    completed: false,
                    last_seq: *last_seq,
                });
            }
            UiPatchOp::BlockDelta {
                turn_id,
                block_id,
                delta,
                last_seq,
            } => {
                if let Some(block) = projection
                    .blocks
                    .iter_mut()
                    .find(|b| b.turn_id == *turn_id && b.block_id == *block_id)
                {
                    block.content.push_str(delta);
                    block.last_seq = block.last_seq.max(*last_seq);
                }
            }
            UiPatchOp::BlockMetaUpdated {
                turn_id,
                block_id,
                meta,
                last_seq,
            } => {
                if let Some(block) = projection
                    .blocks
                    .iter_mut()
                    .find(|b| b.turn_id == *turn_id && b.block_id == *block_id)
                {
                    block.meta = Some(meta.clone());
                    block.last_seq = block.last_seq.max(*last_seq);
                }
            }
            UiPatchOp::BlockCompleted {
                turn_id,
                block_id,
                last_seq,
            } => {
                if let Some(block) = projection
                    .blocks
                    .iter_mut()
                    .find(|b| b.turn_id == *turn_id && b.block_id == *block_id)
                {
                    block.completed = true;
                    block.last_seq = block.last_seq.max(*last_seq);
                }
            }
            UiPatchOp::DraftUpdated {
                turn_id,
                stable_text,
                provisional_text,
            } => {
                projection.draft = Some(DraftSnapshot {
                    turn_id: turn_id.clone(),
                    stable_text: stable_text.clone(),
                    provisional_text: provisional_text.clone(),
                });
            }
            UiPatchOp::DraftCleared { turn_id } => {
                if projection
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.turn_id == *turn_id)
                {
                    projection.draft = None;
                }
            }
            UiPatchOp::StateAxesUpdated {
                axes,
                companion_phase,
                ..
            } => {
                projection.axes = axes.clone();
                projection.companion_phase = *companion_phase;
            }
            UiPatchOp::SpeechCaptionUpdated { caption, .. } => {
                projection.speech_caption = Some(caption.clone());
            }
            UiPatchOp::SpeechCaptionCleared { turn_id, .. } => {
                if turn_id.is_empty()
                    || projection
                        .speech_caption
                        .as_ref()
                        .is_some_and(|c| c.turn_id == *turn_id)
                {
                    projection.speech_caption = None;
                }
            }
            UiPatchOp::BackgroundTaskUpdated { task, .. } => {
                upsert_background_task(
                    &mut projection.background_tasks,
                    task.clone(),
                    DEFAULT_MAX_BACKGROUND_TASKS,
                );
            }
            UiPatchOp::LiveSessionStateUpdated { state, .. } => {
                projection.live_session_state = *state;
            }
        }
    }

    projection.revision = batch.target_revision;
    projection.total_accepted_events += batch.target_revision.saturating_sub(batch.base_revision);
    projection.dropped_stale_events = batch.total_dropped_stale_events;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_streaming_deltas_within_33ms_window() {
        let mut coalescer = UiPatchCoalescer::new(CoalescerConfig::clamped(33));

        assert_eq!(
            coalescer.ingest(
                StreamEvent::TurnStarted {
                    turn_id: "t1".into(),
                    seq: 1,
                },
                1000
            ),
            IngestResult::Accepted { revision: 1 }
        );
        assert_eq!(
            coalescer.ingest(
                StreamEvent::BlockStarted {
                    turn_id: "t1".into(),
                    seq: 2,
                    block_id: "b1".into(),
                    kind: BlockKind::Markdown,
                    initial_text: "Hello".into(),
                },
                1005
            ),
            IngestResult::Accepted { revision: 2 }
        );
        for (idx, chunk) in [", ", "world", "!", " Streaming"].iter().enumerate() {
            assert_eq!(
                coalescer.ingest(
                    StreamEvent::BlockDelta {
                        turn_id: "t1".into(),
                        seq: 3 + idx as u64,
                        block_id: "b1".into(),
                        delta: (*chunk).into(),
                    },
                    1010 + idx as u64 * 4
                ),
                IngestResult::Accepted {
                    revision: 3 + idx as u64
                }
            );
        }

        // Before 33ms elapses from 1000ms, flush_if_due returns None.
        assert!(coalescer.flush_if_due(1032).is_none());

        // At 1033ms, the window expires and returns one coalesced batch.
        let batch = coalescer
            .flush_if_due(1033)
            .expect("batch should flush at 33ms boundary");
        assert_eq!(batch.base_revision, 0);
        assert_eq!(batch.target_revision, 6);
        assert_eq!(batch.coalesced_delta_count, 4);
        assert_eq!(batch.ops.len(), 2);
        assert_eq!(
            batch.ops[1],
            UiPatchOp::BlockStarted {
                turn_id: "t1".into(),
                block_id: "b1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: "Hello, world! Streaming".into(),
                meta: None,
                last_seq: 6,
            }
        );

        // Subsequent deltas on an already-started block merge into a single BlockDelta op.
        coalescer.ingest(
            StreamEvent::BlockDelta {
                turn_id: "t1".into(),
                seq: 7,
                block_id: "b1".into(),
                delta: " fast".into(),
            },
            1040,
        );
        coalescer.ingest(
            StreamEvent::BlockDelta {
                turn_id: "t1".into(),
                seq: 8,
                block_id: "b1".into(),
                delta: "!".into(),
            },
            1050,
        );
        let batch2 = coalescer.flush_if_due(1073).expect("second batch due");
        assert_eq!(batch2.base_revision, 6);
        assert_eq!(batch2.target_revision, 8);
        assert_eq!(batch2.coalesced_delta_count, 1);
        assert_eq!(
            batch2.ops,
            vec![UiPatchOp::BlockDelta {
                turn_id: "t1".into(),
                block_id: "b1".into(),
                delta: " fast!".into(),
                last_seq: 8,
            }]
        );
    }

    #[test]
    fn clamps_window_to_16_33ms_bounds() {
        let mut coalescer = UiPatchCoalescer::new(CoalescerConfig::clamped(5));
        assert_eq!(coalescer.config().window_ms, 16);
        assert_eq!(coalescer.set_window_ms(120), 33);
        assert_eq!(coalescer.set_window_ms(20), 20);
    }

    #[test]
    fn drops_out_of_order_duplicate_and_interrupted_turn_events() {
        let mut coalescer = UiPatchCoalescer::default();

        assert_eq!(
            coalescer.ingest(
                StreamEvent::TurnStarted {
                    turn_id: "t1".into(),
                    seq: 0,
                },
                10
            ),
            IngestResult::DroppedStale {
                reason: StaleReason::InvalidSeq
            }
        );

        coalescer.ingest(
            StreamEvent::TurnStarted {
                turn_id: "t1".into(),
                seq: 1,
            },
            10,
        );
        coalescer.ingest(
            StreamEvent::BlockStarted {
                turn_id: "t1".into(),
                seq: 5,
                block_id: "b1".into(),
                kind: BlockKind::Markdown,
                initial_text: "ok".into(),
            },
            12,
        );

        // Out-of-order (seq < 5) and duplicate (seq == 5) must be dropped.
        assert_eq!(
            coalescer.ingest(
                StreamEvent::BlockDelta {
                    turn_id: "t1".into(),
                    seq: 4,
                    block_id: "b1".into(),
                    delta: "late".into(),
                },
                14
            ),
            IngestResult::DroppedStale {
                reason: StaleReason::OutOfOrderSeq
            }
        );
        assert_eq!(
            coalescer.ingest(
                StreamEvent::BlockDelta {
                    turn_id: "t1".into(),
                    seq: 5,
                    block_id: "b1".into(),
                    delta: "dup".into(),
                },
                15
            ),
            IngestResult::DroppedStale {
                reason: StaleReason::OutOfOrderSeq
            }
        );

        // Interrupt turn, then verify late deltas for t1 are discarded.
        coalescer.ingest(
            StreamEvent::TurnInterrupted {
                turn_id: "t1".into(),
                seq: 6,
            },
            16,
        );
        assert_eq!(
            coalescer.ingest(
                StreamEvent::BlockDelta {
                    turn_id: "t1".into(),
                    seq: 7,
                    block_id: "b1".into(),
                    delta: "zombie".into(),
                },
                18
            ),
            IngestResult::DroppedStale {
                reason: StaleReason::TurnInactive
            }
        );

        let snap = coalescer.get_snapshot();
        assert_eq!(snap.revision, 3);
        assert_eq!(snap.dropped_stale_events, 4);
        assert_eq!(snap.blocks[0].content, "ok");
        assert!(snap.active_turn_id.is_none());
    }

    #[test]
    fn supports_snapshot_recovery_and_incremental_patch_application() {
        let mut coalescer = UiPatchCoalescer::default();

        coalescer.ingest(
            StreamEvent::TurnStarted {
                turn_id: "t1".into(),
                seq: 1,
            },
            100,
        );
        coalescer.ingest(
            StreamEvent::BlockStarted {
                turn_id: "t1".into(),
                seq: 2,
                block_id: "b1".into(),
                kind: BlockKind::Markdown,
                initial_text: "Part 1".into(),
            },
            102,
        );
        // Flush batch 1 before UI opens (missed by closed window).
        let _missed = coalescer.flush(135).unwrap();

        // Window opens/reloads: pulls authoritative snapshot.
        let mut client = coalescer.get_snapshot();
        assert_eq!(client.revision, 2);
        assert_eq!(client.blocks.len(), 1);
        assert_eq!(client.blocks[0].content, "Part 1");

        // Subsequent events arrive in two batches.
        coalescer.ingest(
            StreamEvent::BlockDelta {
                turn_id: "t1".into(),
                seq: 3,
                block_id: "b1".into(),
                delta: " + Part 2".into(),
            },
            140,
        );
        coalescer.ingest(
            StreamEvent::BlockCompleted {
                turn_id: "t1".into(),
                seq: 4,
                block_id: "b1".into(),
            },
            145,
        );
        coalescer.ingest(
            StreamEvent::BlockStarted {
                turn_id: "t1".into(),
                seq: 5,
                block_id: "b2".into(),
                kind: BlockKind::Code,
                initial_text: "fn main() {}".into(),
            },
            150,
        );

        let batch = coalescer.flush_if_due(175).unwrap();
        apply_patch_batch(&mut client, &batch).unwrap();

        let authoritative = coalescer.get_snapshot();
        assert_eq!(client.revision, authoritative.revision);
        assert_eq!(client.active_turn_id, authoritative.active_turn_id);
        assert_eq!(client.blocks, authoritative.blocks);
        assert!(client.blocks[0].completed);
        assert!(!client.blocks[1].completed);

        // Applying the same batch again fails with RevisionMismatch (signals snapshot re-sync).
        assert_eq!(
            apply_patch_batch(&mut client, &batch),
            Err(PatchApplyError::RevisionMismatch {
                expected: 5,
                got: 2
            })
        );
    }

    #[test]
    fn preserves_block_completed_and_rejects_delta_after_completion() {
        let mut coalescer = UiPatchCoalescer::default();
        coalescer.ingest(
            StreamEvent::TurnStarted {
                turn_id: "t1".into(),
                seq: 1,
            },
            0,
        );
        coalescer.ingest(
            StreamEvent::BlockStarted {
                turn_id: "t1".into(),
                seq: 2,
                block_id: "b1".into(),
                kind: BlockKind::Markdown,
                initial_text: "done".into(),
            },
            1,
        );
        coalescer.ingest(
            StreamEvent::BlockCompleted {
                turn_id: "t1".into(),
                seq: 3,
                block_id: "b1".into(),
            },
            2,
        );

        assert_eq!(
            coalescer.ingest(
                StreamEvent::BlockDelta {
                    turn_id: "t1".into(),
                    seq: 4,
                    block_id: "b1".into(),
                    delta: "extra".into(),
                },
                3
            ),
            IngestResult::DroppedStale {
                reason: StaleReason::BlockAlreadyCompleted
            }
        );
    }

    #[test]
    fn turn_interrupted_and_completed_finalize_open_blocks_in_snapshot_and_patch() {
        let mut coalescer = UiPatchCoalescer::default();
        let mut client = coalescer.get_snapshot();

        coalescer.ingest(
            StreamEvent::TurnStarted {
                turn_id: "t1".into(),
                seq: 1,
            },
            10,
        );
        coalescer.ingest(
            StreamEvent::BlockStarted {
                turn_id: "t1".into(),
                seq: 2,
                block_id: "b1".into(),
                kind: BlockKind::Markdown,
                initial_text: "partial".into(),
            },
            12,
        );
        coalescer.ingest(
            StreamEvent::TurnInterrupted {
                turn_id: "t1".into(),
                seq: 3,
            },
            15,
        );

        let batch1 = coalescer.flush(50).unwrap();
        apply_patch_batch(&mut client, &batch1).unwrap();
        assert_eq!(client, coalescer.get_snapshot());
        assert!(client.blocks[0].completed);
        assert_eq!(client.blocks[0].last_seq, 3);

        // Second turn ends with TurnCompleted while its block was never explicitly BlockCompleted.
        coalescer.ingest(
            StreamEvent::TurnStarted {
                turn_id: "t2".into(),
                seq: 1,
            },
            60,
        );
        coalescer.ingest(
            StreamEvent::BlockStarted {
                turn_id: "t2".into(),
                seq: 2,
                block_id: "b1".into(),
                kind: BlockKind::Markdown,
                initial_text: "reused block id across turns".into(),
            },
            62,
        );
        coalescer.ingest(
            StreamEvent::TurnCompleted {
                turn_id: "t2".into(),
                seq: 3,
            },
            65,
        );

        let batch2 = coalescer.flush(100).unwrap();
        apply_patch_batch(&mut client, &batch2).unwrap();
        assert_eq!(client, coalescer.get_snapshot());
        assert_eq!(client.blocks.len(), 2);
        assert!(client.blocks[1].completed);
        assert_eq!(client.blocks[1].last_seq, 3);
    }

    #[test]
    fn rejects_duplicate_block_started_and_keeps_client_parity_with_max_blocks_and_drops() {
        let mut coalescer = UiPatchCoalescer::new(CoalescerConfig {
            window_ms: 33,
            max_blocks: 2,
        });

        coalescer.ingest(
            StreamEvent::TurnStarted {
                turn_id: "t1".into(),
                seq: 1,
            },
            10,
        );
        coalescer.ingest(
            StreamEvent::BlockStarted {
                turn_id: "t1".into(),
                seq: 2,
                block_id: "b1".into(),
                kind: BlockKind::Markdown,
                initial_text: "first".into(),
            },
            11,
        );
        // Duplicate (t1, b1) must be rejected without mutating revision or blocks.
        assert_eq!(
            coalescer.ingest(
                StreamEvent::BlockStarted {
                    turn_id: "t1".into(),
                    seq: 3,
                    block_id: "b1".into(),
                    kind: BlockKind::Markdown,
                    initial_text: "duplicate".into(),
                },
                12
            ),
            IngestResult::DroppedStale {
                reason: StaleReason::DuplicateBlockId
            }
        );
        let _ = coalescer.flush(50).unwrap();

        // Drop a stale event BEFORE client takes get_snapshot(); ensure no double-counting on next batch.
        assert_eq!(
            coalescer.ingest(
                StreamEvent::BlockDelta {
                    turn_id: "t1".into(),
                    seq: 1,
                    block_id: "b1".into(),
                    delta: "late".into(),
                },
                55
            ),
            IngestResult::DroppedStale {
                reason: StaleReason::OutOfOrderSeq
            }
        );
        let mut client = coalescer.get_snapshot();
        assert_eq!(client.dropped_stale_events, 2);
        assert_eq!(client.total_accepted_events, 2);

        // Push 2 more blocks (exceeding max_blocks = 2) plus multiple coalesced deltas.
        coalescer.ingest(
            StreamEvent::BlockStarted {
                turn_id: "t1".into(),
                seq: 4,
                block_id: "b2".into(),
                kind: BlockKind::Markdown,
                initial_text: "second".into(),
            },
            60,
        );
        coalescer.ingest(
            StreamEvent::BlockDelta {
                turn_id: "t1".into(),
                seq: 5,
                block_id: "b2".into(),
                delta: " + delta".into(),
            },
            65,
        );
        coalescer.ingest(
            StreamEvent::BlockStarted {
                turn_id: "t1".into(),
                seq: 6,
                block_id: "b3".into(),
                kind: BlockKind::Markdown,
                initial_text: "third".into(),
            },
            70,
        );

        let batch = coalescer.flush(110).unwrap();
        apply_patch_batch(&mut client, &batch).unwrap();

        let authoritative = coalescer.get_snapshot();
        assert_eq!(client, authoritative);
        assert_eq!(client.blocks.len(), 2);
        assert_eq!(client.blocks[0].block_id, "b2");
        assert_eq!(client.blocks[0].content, "second + delta");
        assert_eq!(client.blocks[1].block_id, "b3");
        assert_eq!(client.total_accepted_events, 5);
        assert_eq!(client.dropped_stale_events, 2);
    }

    #[test]
    fn hydrate_conversation_increments_epoch_clears_tracking_and_applies_axes_and_meta() {
        use crate::events::ToolCallStatus;
        use crate::protocol::CancelPolicy;
        use crate::state_axes::RunAxis;

        let mut coalescer = UiPatchCoalescer::default();
        coalescer.ingest(
            StreamEvent::TurnStarted {
                turn_id: "t1".into(),
                seq: 1,
            },
            10,
        );
        coalescer.ingest(
            StreamEvent::TurnCompleted {
                turn_id: "t1".into(),
                seq: 2,
            },
            20,
        );
        let stale_batch = coalescer.flush(60).unwrap();
        assert_eq!(stale_batch.epoch, 0);

        // Switching conversations increments epoch and clears `closed_turns`, so `t1` can be reused.
        let initial_block = BlockSnapshot {
            block_id: "hist-1".into(),
            turn_id: "hist-t0".into(),
            role: BlockRole::User,
            kind: BlockKind::Markdown,
            content: "Prior message".into(),
            meta: None,
            completed: true,
            last_seq: 1,
        };
        let mut client = coalescer.hydrate_conversation(
            "conv-42",
            vec![initial_block],
            StateAxesSnapshot {
                run: RunAxis::Thinking,
                ..StateAxesSnapshot::default()
            },
        );
        assert_eq!(client.conversation_id, "conv-42");
        assert_eq!(client.epoch, 1);
        assert_eq!(client.revision, 0);
        assert_eq!(client.companion_phase, CompanionPhase::Thinking);

        // Old-epoch patch batch is rejected with EpochMismatch.
        assert_eq!(
            apply_patch_batch(&mut client, &stale_batch),
            Err(PatchApplyError::EpochMismatch {
                expected: 1,
                got: 0
            })
        );

        // New epoch accepts `t1` again plus BlockMetaUpdated and StateAxesUpdated.
        assert!(matches!(
            coalescer.ingest(
                StreamEvent::TurnStarted {
                    turn_id: "t1".into(),
                    seq: 1,
                },
                100
            ),
            IngestResult::Accepted { .. }
        ));
        assert!(matches!(
            coalescer.ingest(
                StreamEvent::RichBlockStarted {
                    turn_id: "t1".into(),
                    seq: 2,
                    block_id: "tool-1".into(),
                    role: BlockRole::Tool,
                    kind: BlockKind::ToolCall,
                    initial_text: "Running tool".into(),
                    meta: Some(BlockMeta::ToolCall {
                        call_id: "c1".into(),
                        name: "lookup".into(),
                        args_json: "{}".into(),
                        result_json: None,
                        status: ToolCallStatus::Running,
                        cancel_policy: CancelPolicy::Abortable,
                        is_error: false,
                        thought_signature: Some("sig-a".into()),
                    }),
                },
                105
            ),
            IngestResult::Accepted { .. }
        ));
        let b1 = coalescer.flush(150).unwrap();
        apply_patch_batch(&mut client, &b1).unwrap();

        assert!(matches!(
            coalescer.ingest(
                StreamEvent::BlockMetaUpdated {
                    turn_id: "t1".into(),
                    seq: 3,
                    block_id: "tool-1".into(),
                    meta: BlockMeta::ToolCall {
                        call_id: "c1".into(),
                        name: "lookup".into(),
                        args_json: "{}".into(),
                        result_json: Some(r#"{"ok":true}"#.into()),
                        status: ToolCallStatus::Succeeded,
                        cancel_policy: CancelPolicy::Abortable,
                        is_error: false,
                        thought_signature: Some("sig-a".into()),
                    },
                },
                160
            ),
            IngestResult::Accepted { .. }
        ));
        assert!(matches!(
            coalescer.ingest(
                StreamEvent::StateAxesUpdated {
                    turn_id: "t1".into(),
                    seq: 4,
                    axes: StateAxesSnapshot::default(),
                },
                165
            ),
            IngestResult::Accepted { .. }
        ));
        let b2 = coalescer.flush(210).unwrap();
        apply_patch_batch(&mut client, &b2).unwrap();

        assert_eq!(client, coalescer.get_snapshot());
        assert_eq!(client.companion_phase, CompanionPhase::Idle);
        assert_eq!(client.blocks.len(), 2);
        assert!(matches!(
            client.blocks[1].meta,
            Some(BlockMeta::ToolCall {
                status: ToolCallStatus::Succeeded,
                ..
            })
        ));
    }

    #[test]
    fn interleaved_block_delta_and_meta_updates_preserve_client_parity_and_monotonic_last_seq() {
        let mut coalescer = UiPatchCoalescer::new(CoalescerConfig::clamped(33));
        let mut client = coalescer.get_snapshot();

        coalescer.ingest(
            StreamEvent::TurnStarted {
                turn_id: "t1".into(),
                seq: 1,
            },
            100,
        );
        coalescer.ingest(
            StreamEvent::RichBlockStarted {
                turn_id: "t1".into(),
                seq: 2,
                block_id: "reason-1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Reasoning,
                initial_text: "Step 1".into(),
                meta: Some(BlockMeta::Reasoning {
                    collapsed: true,
                    thought_signature: Some("sig-1".into()),
                    duration_ms: Some(10),
                }),
            },
            102,
        );
        coalescer.ingest(
            StreamEvent::BlockDelta {
                turn_id: "t1".into(),
                seq: 3,
                block_id: "reason-1".into(),
                delta: " -> Step 2".into(),
            },
            104,
        );
        coalescer.ingest(
            StreamEvent::BlockMetaUpdated {
                turn_id: "t1".into(),
                seq: 4,
                block_id: "reason-1".into(),
                meta: BlockMeta::Reasoning {
                    collapsed: false,
                    thought_signature: Some("sig-2".into()),
                    duration_ms: Some(25),
                },
            },
            106,
        );
        coalescer.ingest(
            StreamEvent::BlockDelta {
                turn_id: "t1".into(),
                seq: 5,
                block_id: "reason-1".into(),
                delta: " -> Step 3".into(),
            },
            108,
        );
        coalescer.ingest(
            StreamEvent::BlockMetaUpdated {
                turn_id: "t1".into(),
                seq: 6,
                block_id: "reason-1".into(),
                meta: BlockMeta::Reasoning {
                    collapsed: false,
                    thought_signature: Some("sig-3".into()),
                    duration_ms: Some(40),
                },
            },
            110,
        );
        coalescer.ingest(
            StreamEvent::BlockDelta {
                turn_id: "t1".into(),
                seq: 7,
                block_id: "reason-1".into(),
                delta: " -> Done".into(),
            },
            112,
        );

        // Flush all interleaved operations in a single 33ms batch.
        let batch = coalescer.flush(135).expect("interleaved batch should flush");
        apply_patch_batch(&mut client, &batch).unwrap();

        let authoritative = coalescer.get_snapshot();
        assert_eq!(client, authoritative);
        assert_eq!(client.blocks.len(), 1);
        assert_eq!(client.blocks[0].content, "Step 1 -> Step 2 -> Step 3 -> Done");
        assert_eq!(client.blocks[0].last_seq, 7);
        assert_eq!(
            client.blocks[0].meta,
            Some(BlockMeta::Reasoning {
                collapsed: false,
                thought_signature: Some("sig-3".into()),
                duration_ms: Some(40),
            })
        );
    }

    #[test]
    fn speech_caption_coalesces_survives_turn_completed_and_clears_on_interrupt() {
        use crate::voice::{SegmentKind, SpeechMode};

        let mut coalescer = UiPatchCoalescer::default();
        let mut client = coalescer.get_snapshot();

        coalescer.ingest(
            StreamEvent::TurnStarted {
                turn_id: "t1".into(),
                seq: 1,
            },
            10,
        );
        // Two rapid caption updates coalesce into one op.
        coalescer.ingest(
            StreamEvent::SpeechCaptionUpdated {
                turn_id: "t1".into(),
                seq: 2,
                caption: SpeechCaptionSnapshot {
                    turn_id: "t1".into(),
                    segment_id: "s1".into(),
                    text: "第一句".into(),
                    kind: SegmentKind::Verbatim,
                    mode: SpeechMode::Progressive,
                },
            },
            12,
        );
        coalescer.ingest(
            StreamEvent::SpeechCaptionUpdated {
                turn_id: "t1".into(),
                seq: 3,
                caption: SpeechCaptionSnapshot {
                    turn_id: "t1".into(),
                    segment_id: "s2".into(),
                    text: "具体代码我放面板里了".into(),
                    kind: SegmentKind::Bridge,
                    mode: SpeechMode::TailSummary,
                },
            },
            15,
        );
        // Text generation finishes while TTS tail is still speaking.
        coalescer.ingest(
            StreamEvent::TurnCompleted {
                turn_id: "t1".into(),
                seq: 4,
            },
            18,
        );

        let batch1 = coalescer.flush(55).unwrap();
        assert_eq!(batch1.coalesced_delta_count, 1);
        apply_patch_batch(&mut client, &batch1).unwrap();
        assert_eq!(client, coalescer.get_snapshot());
        assert_eq!(
            client.speech_caption.as_ref().unwrap().segment_id,
            "s2"
        );

        // Trailing SpeechCaptionCleared after TurnCompleted is accepted and clears caption.
        assert!(matches!(
            coalescer.ingest(
                StreamEvent::SpeechCaptionCleared {
                    turn_id: "t1".into(),
                    seq: 5,
                },
                60
            ),
            IngestResult::Accepted { .. }
        ));
        let batch2 = coalescer.flush(95).unwrap();
        apply_patch_batch(&mut client, &batch2).unwrap();
        assert_eq!(client, coalescer.get_snapshot());
        assert!(client.speech_caption.is_none());

        // TurnInterrupted immediately clears caption and drops late caption for that turn.
        coalescer.ingest(
            StreamEvent::TurnStarted {
                turn_id: "t2".into(),
                seq: 1,
            },
            100,
        );
        coalescer.ingest(
            StreamEvent::SpeechCaptionUpdated {
                turn_id: "t2".into(),
                seq: 6,
                caption: SpeechCaptionSnapshot {
                    turn_id: "t2".into(),
                    segment_id: "s3".into(),
                    text: "正在说…".into(),
                    kind: SegmentKind::Verbatim,
                    mode: SpeechMode::Verbatim,
                },
            },
            105,
        );
        coalescer.ingest(
            StreamEvent::TurnInterrupted {
                turn_id: "t2".into(),
                seq: 7,
            },
            110,
        );
        assert_eq!(
            coalescer.ingest(
                StreamEvent::SpeechCaptionUpdated {
                    turn_id: "t2".into(),
                    seq: 8,
                    caption: SpeechCaptionSnapshot {
                        turn_id: "t2".into(),
                        segment_id: "s4".into(),
                        text: "late".into(),
                        kind: SegmentKind::Verbatim,
                        mode: SpeechMode::Verbatim,
                    },
                },
                115
            ),
            IngestResult::DroppedStale {
                reason: StaleReason::TurnInactive
            }
        );

        let batch3 = coalescer.flush(150).unwrap();
        apply_patch_batch(&mut client, &batch3).unwrap();
        assert_eq!(client, coalescer.get_snapshot());
        assert!(client.speech_caption.is_none());
    }

    #[test]
    fn background_tasks_projection_coalesces_by_task_id_and_evicts_oldest_terminal_at_20() {
        use crate::state_axes::{BackgroundTaskSnapshot, BackgroundTaskStatus};

        let mut coalescer = UiPatchCoalescer::default();
        let mut client = coalescer.get_snapshot();

        // Same-task rapid transitions inside one batch coalesce to the latest state.
        let mk_task = |id: &str, status: BackgroundTaskStatus, summary: Option<&str>| {
            BackgroundTaskSnapshot {
                task_id: id.to_owned(),
                call_id: format!("call-{id}"),
                conversation_id: "conv-bg".to_owned(),
                label: format!("Task {id}"),
                goal: format!("Goal {id}"),
                requires_gui: false,
                status,
                summary: summary.map(ToOwned::to_owned),
                error: None,
                started_at_ms: 100,
                finished_at_ms: status.is_terminal().then_some(200),
            }
        };

        assert!(matches!(
            coalescer.ingest(
                StreamEvent::BackgroundTaskUpdated {
                    turn_id: "bg-1".into(),
                    seq: 1,
                    task: mk_task("bg-1", BackgroundTaskStatus::Queued, None),
                },
                10,
            ),
            IngestResult::Accepted { .. }
        ));
        assert!(matches!(
            coalescer.ingest(
                StreamEvent::BackgroundTaskUpdated {
                    turn_id: "bg-1".into(),
                    seq: 2,
                    task: mk_task("bg-1", BackgroundTaskStatus::Running, None),
                },
                12,
            ),
            IngestResult::Accepted { .. }
        ));
        assert!(matches!(
            coalescer.ingest(
                StreamEvent::BackgroundTaskUpdated {
                    turn_id: "bg-2".into(),
                    seq: 3,
                    task: mk_task("bg-2", BackgroundTaskStatus::AwaitingApproval, None),
                },
                14,
            ),
            IngestResult::Accepted { .. }
        ));
        // Duplicate/regressed seq is rejected cleanly.
        assert_eq!(
            coalescer.ingest(
                StreamEvent::BackgroundTaskUpdated {
                    turn_id: "bg-2".into(),
                    seq: 3,
                    task: mk_task("bg-2", BackgroundTaskStatus::Running, None),
                },
                15,
            ),
            IngestResult::DroppedStale {
                reason: StaleReason::OutOfOrderSeq
            }
        );

        let batch1 = coalescer.flush(50).expect("batch1");
        // bg-1's two updates coalesced into 1 op; bg-2 stayed separate -> 2 ops total.
        assert_eq!(batch1.ops.len(), 2);
        apply_patch_batch(&mut client, &batch1).unwrap();
        assert_eq!(client, coalescer.get_snapshot());
        assert_eq!(client.background_tasks.len(), 2);
        assert_eq!(client.background_tasks[0].status, BackgroundTaskStatus::Running);
        assert_eq!(
            client.background_tasks[1].status,
            BackgroundTaskStatus::AwaitingApproval
        );

        // Push 22 completed tasks -> bounded at DEFAULT_MAX_BACKGROUND_TASKS (20), while active
        // tasks (`bg-1`, `bg-2`) are preserved and oldest terminal tasks are evicted first.
        let mut seq = 10u64;
        for i in 0..22 {
            seq += 1;
            let id = format!("done-{i}");
            assert!(matches!(
                coalescer.ingest(
                    StreamEvent::BackgroundTaskUpdated {
                        turn_id: id.clone(),
                        seq,
                        task: mk_task(&id, BackgroundTaskStatus::Completed, Some("ok")),
                    },
                    100 + seq,
                ),
                IngestResult::Accepted { .. }
            ));
        }
        let batch2 = coalescer.flush(300).expect("batch2");
        apply_patch_batch(&mut client, &batch2).unwrap();
        assert_eq!(client, coalescer.get_snapshot());
        assert_eq!(client.background_tasks.len(), DEFAULT_MAX_BACKGROUND_TASKS);
        assert!(
            client.background_tasks.iter().any(|t| t.task_id == "bg-1"),
            "active bg-1 must be preserved over oldest terminal entries"
        );
        assert!(
            client.background_tasks.iter().any(|t| t.task_id == "bg-2"),
            "active bg-2 must be preserved over oldest terminal entries"
        );
        assert!(
            !client.background_tasks.iter().any(|t| t.task_id == "done-0"),
            "oldest terminal entry done-0 must be evicted"
        );
        assert!(
            client.background_tasks.iter().any(|t| t.task_id == "done-21"),
            "newest terminal entry done-21 must be retained"
        );
    }

    #[test]
    fn live_session_state_updates_coalesce_and_sync_across_patch_batches() {
        use crate::events::{AgentEvent, project_agent_event};

        let mut coalescer = UiPatchCoalescer::new(CoalescerConfig::clamped(33));
        let mut client = coalescer.hydrate_conversation(
            "conv-live-sync",
            Vec::new(),
            StateAxesSnapshot::default(),
        );
        assert_eq!(client.live_session_state, LiveSessionState::Disconnected);

        let mut seq_cursor = 0u64;
        for (idx, state) in [
            LiveSessionState::Connecting,
            LiveSessionState::Ready,
            LiveSessionState::Listening,
            LiveSessionState::Speaking,
        ]
        .into_iter()
        .enumerate()
        {
            let ev = AgentEvent::LiveSessionStateChanged {
                turn_id: String::new(),
                seq: (idx + 1) as u64,
                state,
            };
            let streams = project_agent_event(&ev, &mut seq_cursor);
            assert_eq!(streams.len(), 1);
            assert!(matches!(
                coalescer.ingest(streams.into_iter().next().unwrap(), 100 + idx as u64),
                IngestResult::Accepted { .. }
            ));
        }

        // Duplicate/regressed seq is rejected cleanly.
        assert_eq!(
            coalescer.ingest(
                StreamEvent::LiveSessionStateUpdated {
                    turn_id: String::new(),
                    seq: 2,
                    state: LiveSessionState::Fallback,
                },
                110,
            ),
            IngestResult::DroppedStale {
                reason: StaleReason::OutOfOrderSeq
            }
        );

        let batch = coalescer.flush(150).expect("batch");
        // 4 consecutive live state transitions coalesce into 1 op carrying the latest state.
        assert_eq!(batch.ops.len(), 1);
        assert_eq!(
            batch.ops[0],
            UiPatchOp::LiveSessionStateUpdated {
                state: LiveSessionState::Speaking,
                last_seq: 13,
            }
        );
        apply_patch_batch(&mut client, &batch).unwrap();
        assert_eq!(client, coalescer.get_snapshot());
        assert_eq!(client.live_session_state, LiveSessionState::Speaking);

        // Conversation switch hydration preserves session-wide live_session_state.
        let hydrated = coalescer.hydrate_conversation(
            "conv-other",
            Vec::new(),
            StateAxesSnapshot::default(),
        );
        assert_eq!(hydrated.live_session_state, LiveSessionState::Speaking);
    }
}
