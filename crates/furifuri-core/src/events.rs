//! Unified control-plane `AgentEvent` stream, failure taxonomy, structured block metadata,
//! and pure projection mapping `project_agent_event(...) -> Vec<StreamEvent>`.
//!
//! ## Sequence (`seq`) Scope Invariant
//!
//! `AgentEvent::seq()` is strictly monotonically increasing (starting at `1`) within a single
//! conversation **epoch**. When a conversation is switched or hydrated via
//! [`crate::UiPatchCoalescer::hydrate_conversation`], `epoch` increments and `seq` starts fresh
//! for the new epoch. Because every event in an epoch receives a strictly greater `seq`, all
//! events belonging to any `turn_id` within that epoch also satisfy `UiPatchCoalescer`'s
//! per-turn monotonic sequence check without cross-turn collisions.

use serde::{Deserialize, Serialize};

use crate::desktop::OverlayRect;
use crate::patch_coalescer::{BlockKind, StreamEvent};
use crate::protocol::{CancelPolicy, InputProvenance};
use crate::state_axes::{BackgroundTaskSnapshot, StateAxesSnapshot, TaskSummary};
use crate::storage::{InterruptedTurnInfo, UsageStats};
use crate::voice::{LiveSessionState, SpeechCaptionSnapshot, SpeechMode, SpeechSegment};

/// Structured failure taxonomy for agent turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnFailureKind {
    Retryable { retry_after_ms: Option<u64> },
    SafetyBlocked { finish_reason: String },
    MalformedFunctionCall,
    EmptyCandidate,
    AuthError,
    NetworkError,
    Cancelled,
    Internal,
}

impl TurnFailureKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Retryable { .. } => "retryable",
            Self::SafetyBlocked { .. } => "safety_blocked",
            Self::MalformedFunctionCall => "malformed_function_call",
            Self::EmptyCandidate => "empty_candidate",
            Self::AuthError => "auth_error",
            Self::NetworkError => "network_error",
            Self::Cancelled => "cancelled",
            Self::Internal => "internal",
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Retryable { .. } | Self::NetworkError)
    }
}

/// Author role of a projected display block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockRole {
    User,
    #[default]
    Assistant,
    Tool,
    System,
}

impl BlockRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
            Self::System => "system",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "tool" => Some(Self::Tool),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

/// Execution lifecycle status of a tool call block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    #[default]
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl ToolCallStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "running" => Some(Self::Running),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// Lifecycle status of an approval request block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    #[default]
    Pending,
    Approved,
    Denied,
    Expired,
    Cancelled,
}

impl ApprovalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "denied" => Some(Self::Denied),
            "expired" => Some(Self::Expired),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// Structured card metadata attached to a [`crate::BlockSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BlockMeta {
    ToolCall {
        call_id: String,
        name: String,
        args_json: String,
        result_json: Option<String>,
        status: ToolCallStatus,
        cancel_policy: CancelPolicy,
        is_error: bool,
        thought_signature: Option<String>,
    },
    Approval {
        request_id: String,
        tool_name: String,
        summary: String,
        args_json: String,
        status: ApprovalStatus,
        reason: Option<String>,
        #[serde(default)]
        risk_reason: Option<String>,
        #[serde(default)]
        tainted_triggered: bool,
        #[serde(default)]
        approval_binding_hash: Option<String>,
        #[serde(default)]
        target_rect: Option<OverlayRect>,
        #[serde(default)]
        allow_app_for_turn: bool,
        #[serde(default)]
        target_app_label: Option<String>,
    },
    Image {
        blob_id: String,
        mime: String,
        width: Option<u32>,
        height: Option<u32>,
        byte_len: u64,
        caption: Option<String>,
    },
    Reasoning {
        collapsed: bool,
        thought_signature: Option<String>,
        duration_ms: Option<u64>,
    },
    Error {
        failure_kind: TurnFailureKind,
        retryable: bool,
        detail: Option<String>,
    },
}

impl BlockMeta {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::ToolCall { .. } => "tool_call",
            Self::Approval { .. } => "approval",
            Self::Image { .. } => "image",
            Self::Reasoning { .. } => "reasoning",
            Self::Error { .. } => "error",
        }
    }
}

/// Unified control-plane event emitted by the headless agent runtime.
///
/// Every event carries a `turn_id` (may be empty for session-level state updates between turns)
/// and an epoch-scoped monotonically increasing `seq` (starting at `1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AgentEvent {
    DraftStarted {
        turn_id: String,
        seq: u64,
        provenance: InputProvenance,
    },
    DraftTranscriptUpdated {
        turn_id: String,
        seq: u64,
        stable_text: String,
        provisional_text: String,
    },
    DraftCommitted {
        turn_id: String,
        seq: u64,
    },
    DraftCancelled {
        turn_id: String,
        seq: u64,
    },
    TurnStarted {
        turn_id: String,
        seq: u64,
    },
    TurnCompleted {
        turn_id: String,
        seq: u64,
        usage: Option<UsageStats>,
    },
    TurnInterrupted {
        turn_id: String,
        seq: u64,
        info: InterruptedTurnInfo,
    },
    TurnFailed {
        turn_id: String,
        seq: u64,
        kind: TurnFailureKind,
        message: String,
    },
    BlockStarted {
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
    ToolCallRequested {
        turn_id: String,
        seq: u64,
        block_id: String,
        call_id: String,
        name: String,
        args_json: String,
        cancel_policy: CancelPolicy,
        thought_signature: Option<String>,
    },
    ToolCallCompleted {
        turn_id: String,
        seq: u64,
        block_id: String,
        call_id: String,
        name: String,
        args_json: String,
        result_json: String,
        cancel_policy: CancelPolicy,
        is_error: bool,
        cancelled: bool,
        thought_signature: Option<String>,
    },
    ApprovalRequested {
        turn_id: String,
        seq: u64,
        block_id: String,
        request_id: String,
        tool_name: String,
        summary: String,
        args_json: String,
        #[serde(default)]
        risk_reason: Option<String>,
        #[serde(default)]
        tainted_triggered: bool,
        #[serde(default)]
        approval_binding_hash: Option<String>,
        #[serde(default)]
        target_rect: Option<OverlayRect>,
        #[serde(default)]
        allow_app_for_turn: bool,
        #[serde(default)]
        target_app_label: Option<String>,
    },
    ApprovalResolved {
        turn_id: String,
        seq: u64,
        block_id: String,
        request_id: String,
        tool_name: String,
        summary: String,
        args_json: String,
        status: ApprovalStatus,
        reason: Option<String>,
        #[serde(default)]
        risk_reason: Option<String>,
        #[serde(default)]
        tainted_triggered: bool,
        #[serde(default)]
        approval_binding_hash: Option<String>,
        #[serde(default)]
        target_rect: Option<OverlayRect>,
        #[serde(default)]
        allow_app_for_turn: bool,
        #[serde(default)]
        target_app_label: Option<String>,
    },
    StateAxesChanged {
        turn_id: String,
        seq: u64,
        axes: StateAxesSnapshot,
    },
    SpeechPlanUpdated {
        turn_id: String,
        seq: u64,
        mode: SpeechMode,
        reason: Option<String>,
    },
    SpeechSegmentReady {
        turn_id: String,
        seq: u64,
        segment: SpeechSegment,
        mode: SpeechMode,
    },
    SpeechPlayback {
        turn_id: String,
        seq: u64,
        segment_id: String,
        played_ms: u64,
        spoken_offset: Option<usize>,
    },
    SpeechStopped {
        turn_id: String,
        seq: u64,
    },
    TaskUpdated {
        turn_id: String,
        seq: u64,
        task: TaskSummary,
        completed: bool,
    },
    BackgroundTaskUpdated {
        turn_id: String,
        seq: u64,
        task: BackgroundTaskSnapshot,
    },
    LiveSessionStateChanged {
        turn_id: String,
        seq: u64,
        state: LiveSessionState,
    },
}

/// Conversation-scoped envelope carrying a control-plane [`AgentEvent`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationAgentEvent {
    pub conversation_id: String,
    pub event: AgentEvent,
}

impl AgentEvent {
    pub fn turn_id(&self) -> &str {
        match self {
            Self::DraftStarted { turn_id, .. }
            | Self::DraftTranscriptUpdated { turn_id, .. }
            | Self::DraftCommitted { turn_id, .. }
            | Self::DraftCancelled { turn_id, .. }
            | Self::TurnStarted { turn_id, .. }
            | Self::TurnCompleted { turn_id, .. }
            | Self::TurnInterrupted { turn_id, .. }
            | Self::TurnFailed { turn_id, .. }
            | Self::BlockStarted { turn_id, .. }
            | Self::BlockDelta { turn_id, .. }
            | Self::BlockMetaUpdated { turn_id, .. }
            | Self::BlockCompleted { turn_id, .. }
            | Self::ToolCallRequested { turn_id, .. }
            | Self::ToolCallCompleted { turn_id, .. }
            | Self::ApprovalRequested { turn_id, .. }
            | Self::ApprovalResolved { turn_id, .. }
            | Self::StateAxesChanged { turn_id, .. }
            | Self::SpeechPlanUpdated { turn_id, .. }
            | Self::SpeechSegmentReady { turn_id, .. }
            | Self::SpeechPlayback { turn_id, .. }
            | Self::SpeechStopped { turn_id, .. }
            | Self::TaskUpdated { turn_id, .. }
            | Self::BackgroundTaskUpdated { turn_id, .. }
            | Self::LiveSessionStateChanged { turn_id, .. } => turn_id,
        }
    }

    pub fn seq(&self) -> u64 {
        match self {
            Self::DraftStarted { seq, .. }
            | Self::DraftTranscriptUpdated { seq, .. }
            | Self::DraftCommitted { seq, .. }
            | Self::DraftCancelled { seq, .. }
            | Self::TurnStarted { seq, .. }
            | Self::TurnCompleted { seq, .. }
            | Self::TurnInterrupted { seq, .. }
            | Self::TurnFailed { seq, .. }
            | Self::BlockStarted { seq, .. }
            | Self::BlockDelta { seq, .. }
            | Self::BlockMetaUpdated { seq, .. }
            | Self::BlockCompleted { seq, .. }
            | Self::ToolCallRequested { seq, .. }
            | Self::ToolCallCompleted { seq, .. }
            | Self::ApprovalRequested { seq, .. }
            | Self::ApprovalResolved { seq, .. }
            | Self::StateAxesChanged { seq, .. }
            | Self::SpeechPlanUpdated { seq, .. }
            | Self::SpeechSegmentReady { seq, .. }
            | Self::SpeechPlayback { seq, .. }
            | Self::SpeechStopped { seq, .. }
            | Self::TaskUpdated { seq, .. }
            | Self::BackgroundTaskUpdated { seq, .. }
            | Self::LiveSessionStateChanged { seq, .. } => *seq,
        }
    }
}

/// Fixed sequence stride reserved per source `AgentEvent`.
///
/// Each `AgentEvent` expands into at most 3 `StreamEvent`s (`TurnFailed` emits 3;
/// `ToolCallCompleted` and `ApprovalResolved` emit 2; all other events emit 1).
/// Using a fixed deterministic stride `4` guarantees:
/// - `source_seq == 0` stays `0` so `UiPatchCoalescer` rejects it as `InvalidSeq`;
/// - duplicate or regressed `source_seq` produces a `<=` sequence so `UiPatchCoalescer`
///   rejects it as `OutOfOrderSeq`;
/// - multi-step expansions for `source_seq` (`base`, `base + 1`, `base + 2`) never collide
///   with `source_seq + 1` (`base + 4`).
const PROJECTED_SEQ_STRIDE: u64 = 4;

fn projected_seq_base(seq_cursor: &mut u64, source_seq: u64) -> u64 {
    if source_seq == 0 {
        return 0;
    }
    if source_seq > *seq_cursor {
        *seq_cursor = source_seq;
    }
    (source_seq - 1)
        .saturating_mul(PROJECTED_SEQ_STRIDE)
        .saturating_add(1)
}

fn projected_seq_step(base: u64, offset: u64) -> u64 {
    if base == 0 {
        0
    } else {
        base.saturating_add(offset)
    }
}

/// Pure, canonical mapping from a single control-plane [`AgentEvent`] into zero or more
/// [`StreamEvent`]s ready for [`crate::UiPatchCoalescer::ingest`].
///
/// Pass a conversation-epoch `seq_cursor` (initialized to `0` on each epoch/hydration)
/// to track the highest source sequence seen; invalid (`0`), duplicate, or regressed
/// source sequences are preserved without lifting so [`crate::UiPatchCoalescer`] enforces
/// `InvalidSeq` and `OutOfOrderSeq`.
pub fn project_agent_event(event: &AgentEvent, seq_cursor: &mut u64) -> Vec<StreamEvent> {
    match event {
        AgentEvent::DraftStarted { turn_id, seq, .. } => vec![StreamEvent::DraftUpdated {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
            stable_text: String::new(),
            provisional_text: String::new(),
        }],
        AgentEvent::DraftTranscriptUpdated {
            turn_id,
            seq,
            stable_text,
            provisional_text,
        } => vec![StreamEvent::DraftUpdated {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
            stable_text: stable_text.clone(),
            provisional_text: provisional_text.clone(),
        }],
        AgentEvent::DraftCommitted { turn_id, seq }
        | AgentEvent::DraftCancelled { turn_id, seq } => vec![StreamEvent::DraftCleared {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
        }],
        AgentEvent::TurnStarted { turn_id, seq } => vec![StreamEvent::TurnStarted {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
        }],
        AgentEvent::TurnCompleted { turn_id, seq, .. } => vec![StreamEvent::TurnCompleted {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
        }],
        AgentEvent::TurnInterrupted { turn_id, seq, .. } => vec![StreamEvent::TurnInterrupted {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
        }],
        AgentEvent::TurnFailed {
            turn_id,
            seq,
            kind,
            message,
        } => {
            let base = projected_seq_base(seq_cursor, *seq);
            let s1 = projected_seq_step(base, 0);
            let s2 = projected_seq_step(base, 1);
            let s3 = projected_seq_step(base, 2);
            let err_block_id = format!("{turn_id}-error-{s1}");
            vec![
                StreamEvent::RichBlockStarted {
                    turn_id: turn_id.clone(),
                    seq: s1,
                    block_id: err_block_id.clone(),
                    role: BlockRole::System,
                    kind: BlockKind::ErrorNotice,
                    initial_text: message.clone(),
                    meta: Some(BlockMeta::Error {
                        failure_kind: kind.clone(),
                        retryable: kind.is_retryable(),
                        detail: Some(message.clone()),
                    }),
                },
                StreamEvent::BlockCompleted {
                    turn_id: turn_id.clone(),
                    seq: s2,
                    block_id: err_block_id,
                },
                StreamEvent::TurnInterrupted {
                    turn_id: turn_id.clone(),
                    seq: s3,
                },
            ]
        }
        AgentEvent::BlockStarted {
            turn_id,
            seq,
            block_id,
            role,
            kind,
            initial_text,
            meta,
        } => vec![StreamEvent::RichBlockStarted {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
            block_id: block_id.clone(),
            role: *role,
            kind: *kind,
            initial_text: initial_text.clone(),
            meta: meta.clone(),
        }],
        AgentEvent::BlockDelta {
            turn_id,
            seq,
            block_id,
            delta,
        } => vec![StreamEvent::BlockDelta {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
            block_id: block_id.clone(),
            delta: delta.clone(),
        }],
        AgentEvent::BlockMetaUpdated {
            turn_id,
            seq,
            block_id,
            meta,
        } => vec![StreamEvent::BlockMetaUpdated {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
            block_id: block_id.clone(),
            meta: meta.clone(),
        }],
        AgentEvent::BlockCompleted {
            turn_id,
            seq,
            block_id,
        } => vec![StreamEvent::BlockCompleted {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
            block_id: block_id.clone(),
        }],
        AgentEvent::ToolCallRequested {
            turn_id,
            seq,
            block_id,
            call_id,
            name,
            args_json,
            cancel_policy,
            thought_signature,
        } => vec![StreamEvent::RichBlockStarted {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
            block_id: block_id.clone(),
            role: BlockRole::Tool,
            kind: BlockKind::ToolCall,
            initial_text: format!("Calling `{name}`"),
            meta: Some(BlockMeta::ToolCall {
                call_id: call_id.clone(),
                name: name.clone(),
                args_json: args_json.clone(),
                result_json: None,
                status: ToolCallStatus::Running,
                cancel_policy: *cancel_policy,
                is_error: false,
                thought_signature: thought_signature.clone(),
            }),
        }],
        AgentEvent::ToolCallCompleted {
            turn_id,
            seq,
            block_id,
            call_id,
            name,
            args_json,
            result_json,
            cancel_policy,
            is_error,
            cancelled,
            thought_signature,
        } => {
            let status = if *cancelled {
                ToolCallStatus::Cancelled
            } else if *is_error {
                ToolCallStatus::Failed
            } else {
                ToolCallStatus::Succeeded
            };
            let base = projected_seq_base(seq_cursor, *seq);
            let s1 = projected_seq_step(base, 0);
            let s2 = projected_seq_step(base, 1);
            vec![
                StreamEvent::BlockMetaUpdated {
                    turn_id: turn_id.clone(),
                    seq: s1,
                    block_id: block_id.clone(),
                    meta: BlockMeta::ToolCall {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        args_json: args_json.clone(),
                        result_json: Some(result_json.clone()),
                        status,
                        cancel_policy: *cancel_policy,
                        is_error: *is_error || *cancelled,
                        thought_signature: thought_signature.clone(),
                    },
                },
                StreamEvent::BlockCompleted {
                    turn_id: turn_id.clone(),
                    seq: s2,
                    block_id: block_id.clone(),
                },
            ]
        }
        AgentEvent::ApprovalRequested {
            turn_id,
            seq,
            block_id,
            request_id,
            tool_name,
            summary,
            args_json,
            risk_reason,
            tainted_triggered,
            approval_binding_hash,
            target_rect,
            allow_app_for_turn,
            target_app_label,
        } => vec![StreamEvent::RichBlockStarted {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
            block_id: block_id.clone(),
            role: BlockRole::System,
            kind: BlockKind::ArtifactCard,
            initial_text: summary.clone(),
            meta: Some(BlockMeta::Approval {
                request_id: request_id.clone(),
                tool_name: tool_name.clone(),
                summary: summary.clone(),
                args_json: args_json.clone(),
                status: ApprovalStatus::Pending,
                reason: None,
                risk_reason: risk_reason.clone(),
                tainted_triggered: *tainted_triggered,
                approval_binding_hash: approval_binding_hash.clone(),
                target_rect: *target_rect,
                allow_app_for_turn: *allow_app_for_turn,
                target_app_label: target_app_label.clone(),
            }),
        }],
        AgentEvent::ApprovalResolved {
            turn_id,
            seq,
            block_id,
            request_id,
            tool_name,
            summary,
            args_json,
            status,
            reason,
            risk_reason,
            tainted_triggered,
            approval_binding_hash,
            target_rect,
            allow_app_for_turn,
            target_app_label,
        } => {
            let base = projected_seq_base(seq_cursor, *seq);
            let s1 = projected_seq_step(base, 0);
            let s2 = projected_seq_step(base, 1);
            vec![
                StreamEvent::BlockMetaUpdated {
                    turn_id: turn_id.clone(),
                    seq: s1,
                    block_id: block_id.clone(),
                    meta: BlockMeta::Approval {
                        request_id: request_id.clone(),
                        tool_name: tool_name.clone(),
                        summary: summary.clone(),
                        args_json: args_json.clone(),
                        status: *status,
                        reason: reason.clone(),
                        risk_reason: risk_reason.clone(),
                        tainted_triggered: *tainted_triggered,
                        approval_binding_hash: approval_binding_hash.clone(),
                        target_rect: *target_rect,
                        allow_app_for_turn: *allow_app_for_turn,
                        target_app_label: target_app_label.clone(),
                    },
                },
                StreamEvent::BlockCompleted {
                    turn_id: turn_id.clone(),
                    seq: s2,
                    block_id: block_id.clone(),
                },
            ]
        }
        AgentEvent::StateAxesChanged { turn_id, seq, axes } => vec![StreamEvent::StateAxesUpdated {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
            axes: axes.clone(),
        }],
        AgentEvent::SpeechPlanUpdated {
            turn_id, seq, mode, ..
        } => {
            if *mode == SpeechMode::Silent {
                vec![StreamEvent::SpeechCaptionCleared {
                    turn_id: turn_id.clone(),
                    seq: projected_seq_base(seq_cursor, *seq),
                }]
            } else {
                Vec::new()
            }
        }
        AgentEvent::SpeechSegmentReady {
            turn_id,
            seq,
            segment,
            mode,
        } => {
            let caption_turn_id = if segment.turn_id.is_empty() {
                turn_id.clone()
            } else {
                segment.turn_id.clone()
            };
            vec![StreamEvent::SpeechCaptionUpdated {
                turn_id: turn_id.clone(),
                seq: projected_seq_base(seq_cursor, *seq),
                caption: SpeechCaptionSnapshot {
                    turn_id: caption_turn_id,
                    segment_id: segment.segment_id.clone(),
                    text: segment.spoken_text.clone(),
                    kind: segment.kind,
                    mode: *mode,
                },
            }]
        }
        AgentEvent::SpeechStopped { turn_id, seq } => vec![StreamEvent::SpeechCaptionCleared {
            turn_id: turn_id.clone(),
            seq: projected_seq_base(seq_cursor, *seq),
        }],
        AgentEvent::BackgroundTaskUpdated { turn_id, seq, task } => {
            vec![StreamEvent::BackgroundTaskUpdated {
                turn_id: turn_id.clone(),
                seq: projected_seq_base(seq_cursor, *seq),
                task: task.clone(),
            }]
        }
        AgentEvent::LiveSessionStateChanged {
            turn_id,
            seq,
            state,
        } => {
            vec![StreamEvent::LiveSessionStateUpdated {
                turn_id: turn_id.clone(),
                seq: projected_seq_base(seq_cursor, *seq),
                state: *state,
            }]
        }
        // High-frequency speech playback progress (`played_ms`) and overlay task summaries
        // are intentionally excluded from `SessionProjection` / `UiPatchCoalescer`.
        AgentEvent::SpeechPlayback { .. } | AgentEvent::TaskUpdated { .. } => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch_coalescer::{IngestResult, StaleReason, UiPatchCoalescer};
    use crate::state_axes::RunAxis;

    #[test]
    fn project_agent_event_preserves_invalid_and_out_of_order_seq_for_coalescer() {
        let mut coalescer = UiPatchCoalescer::default();
        let mut cursor = 0u64;

        // seq == 0 must stay 0 and be rejected as InvalidSeq.
        let zero_events = project_agent_event(
            &AgentEvent::TurnStarted {
                turn_id: "t1".into(),
                seq: 0,
            },
            &mut cursor,
        );
        assert_eq!(zero_events.len(), 1);
        assert_eq!(zero_events[0].seq(), 0);
        assert_eq!(
            coalescer.ingest(zero_events.into_iter().next().unwrap(), 10),
            IngestResult::DroppedStale {
                reason: StaleReason::InvalidSeq
            }
        );

        // Normal progression: seq 1 -> base 1, seq 2 -> base 5.
        for ev in project_agent_event(
            &AgentEvent::TurnStarted {
                turn_id: "t1".into(),
                seq: 1,
            },
            &mut cursor,
        ) {
            assert!(matches!(coalescer.ingest(ev, 11), IngestResult::Accepted { .. }));
        }
        for ev in project_agent_event(
            &AgentEvent::BlockStarted {
                turn_id: "t1".into(),
                seq: 2,
                block_id: "b1".into(),
                role: BlockRole::Assistant,
                kind: BlockKind::Markdown,
                initial_text: "hi".into(),
                meta: None,
            },
            &mut cursor,
        ) {
            assert!(matches!(coalescer.ingest(ev, 12), IngestResult::Accepted { .. }));
        }

        // Duplicate seq == 2 must NOT be lifted; coalescer rejects as OutOfOrderSeq.
        let dup = project_agent_event(
            &AgentEvent::BlockDelta {
                turn_id: "t1".into(),
                seq: 2,
                block_id: "b1".into(),
                delta: " dup".into(),
            },
            &mut cursor,
        );
        assert_eq!(dup[0].seq(), 5);
        assert_eq!(
            coalescer.ingest(dup.into_iter().next().unwrap(), 13),
            IngestResult::DroppedStale {
                reason: StaleReason::OutOfOrderSeq
            }
        );

        // Regressed seq == 1 must NOT be lifted; coalescer rejects as OutOfOrderSeq.
        let regressed = project_agent_event(
            &AgentEvent::BlockDelta {
                turn_id: "t1".into(),
                seq: 1,
                block_id: "b1".into(),
                delta: " old".into(),
            },
            &mut cursor,
        );
        assert_eq!(regressed[0].seq(), 1);
        assert_eq!(
            coalescer.ingest(regressed.into_iter().next().unwrap(), 14),
            IngestResult::DroppedStale {
                reason: StaleReason::OutOfOrderSeq
            }
        );
    }

    #[test]
    fn multi_step_expansions_do_not_collide_with_following_source_seq_plus_one() {
        let mut coalescer = UiPatchCoalescer::default();
        let mut cursor = 0u64;

        let sequence = vec![
            AgentEvent::TurnStarted {
                turn_id: "t1".into(),
                seq: 1,
            },
            AgentEvent::ToolCallRequested {
                turn_id: "t1".into(),
                seq: 2,
                block_id: "tc-1".into(),
                call_id: "c1".into(),
                name: "search".into(),
                args_json: "{}".into(),
                cancel_policy: CancelPolicy::Abortable,
                thought_signature: None,
            },
            // Multi-step (2 events): seq 3 -> 9, 10
            AgentEvent::ToolCallCompleted {
                turn_id: "t1".into(),
                seq: 3,
                block_id: "tc-1".into(),
                call_id: "c1".into(),
                name: "search".into(),
                args_json: "{}".into(),
                result_json: r#"{"ok":true}"#.into(),
                cancel_policy: CancelPolicy::Abortable,
                is_error: false,
                cancelled: false,
                thought_signature: None,
            },
            // Immediate source_seq + 1 (4 -> 13) must be accepted cleanly.
            AgentEvent::ApprovalRequested {
                turn_id: "t1".into(),
                seq: 4,
                block_id: "ap-1".into(),
                request_id: "req-1".into(),
                tool_name: "write_file".into(),
                summary: "Write file".into(),
                args_json: "{}".into(),
                risk_reason: Some("高危操作确认".into()),
                tainted_triggered: false,
                approval_binding_hash: Some("hash-1".into()),
                target_rect: OverlayRect::new(120, 80, 240, 32),
                allow_app_for_turn: false,
                target_app_label: None,
            },
            // Multi-step (2 events): seq 5 -> 17, 18
            AgentEvent::ApprovalResolved {
                turn_id: "t1".into(),
                seq: 5,
                block_id: "ap-1".into(),
                request_id: "req-1".into(),
                tool_name: "write_file".into(),
                summary: "Write file".into(),
                args_json: "{}".into(),
                status: ApprovalStatus::Approved,
                reason: None,
                risk_reason: Some("高危操作确认".into()),
                tainted_triggered: false,
                approval_binding_hash: Some("hash-1".into()),
                target_rect: OverlayRect::new(120, 80, 240, 32),
                allow_app_for_turn: false,
                target_app_label: None,
            },
            // Multi-step (3 events): seq 6 -> 21, 22, 23
            AgentEvent::TurnFailed {
                turn_id: "t1".into(),
                seq: 6,
                kind: TurnFailureKind::NetworkError,
                message: "connection reset".into(),
            },
            // Immediate source_seq + 1 (7 -> 25) for StateAxesChanged must be accepted cleanly.
            AgentEvent::StateAxesChanged {
                turn_id: "t1".into(),
                seq: 7,
                axes: StateAxesSnapshot {
                    run: RunAxis::Error {
                        message: "connection reset".into(),
                    },
                    ..StateAxesSnapshot::default()
                },
            },
        ];

        let mut ts = 100u64;
        for ev in &sequence {
            for stream_ev in project_agent_event(ev, &mut cursor) {
                assert!(
                    matches!(coalescer.ingest(stream_ev, ts), IngestResult::Accepted { .. }),
                    "event seq={} should not be falsely dropped",
                    ev.seq()
                );
                ts += 1;
            }
        }

        let snap = coalescer.get_snapshot();
        assert_eq!(snap.dropped_stale_events, 0);
        assert_eq!(snap.blocks.len(), 3);
        assert!(snap.blocks.iter().all(|b| b.completed));
    }

    #[test]
    fn project_agent_event_handles_speech_captions_without_high_freq_playback() {
        use crate::patch_coalescer::apply_patch_batch;
        use crate::voice::{SegmentKind, SpeechMode, SpeechSegment};

        let mut coalescer = UiPatchCoalescer::default();
        let mut client = coalescer.get_snapshot();
        let mut cursor = 0u64;

        // Progressive plan does not emit a caption yet; segment ready does; playback is ignored.
        let plan_events = project_agent_event(
            &AgentEvent::SpeechPlanUpdated {
                turn_id: "t1".into(),
                seq: 1,
                mode: SpeechMode::Progressive,
                reason: Some("voice_input".into()),
            },
            &mut cursor,
        );
        assert!(plan_events.is_empty());

        let seg_events = project_agent_event(
            &AgentEvent::SpeechSegmentReady {
                turn_id: "t1".into(),
                seq: 2,
                segment: SpeechSegment {
                    segment_id: "seg-1".into(),
                    turn_id: "t1".into(),
                    kind: SegmentKind::Verbatim,
                    source: Some(0..12),
                    spoken_text: "先说结论。".into(),
                    anchors: vec![(0, 0), (400, 12)],
                },
                mode: SpeechMode::Progressive,
            },
            &mut cursor,
        );
        assert_eq!(seg_events.len(), 1);
        assert_eq!(seg_events[0].seq(), 5);
        assert!(matches!(
            coalescer.ingest(seg_events.into_iter().next().unwrap(), 10),
            IngestResult::Accepted { .. }
        ));

        // High-frequency SpeechPlayback MUST NOT enter SessionProjection / UiPatchCoalescer.
        let playback_events = project_agent_event(
            &AgentEvent::SpeechPlayback {
                turn_id: "t1".into(),
                seq: 3,
                segment_id: "seg-1".into(),
                played_ms: 250,
                spoken_offset: Some(6),
            },
            &mut cursor,
        );
        assert!(playback_events.is_empty());

        let batch1 = coalescer.flush(50).expect("caption update batch");
        apply_patch_batch(&mut client, &batch1).unwrap();
        assert_eq!(client, coalescer.get_snapshot());
        let cap = client.speech_caption.as_ref().expect("caption must be present");
        assert_eq!(cap.segment_id, "seg-1");
        assert_eq!(cap.text, "先说结论。");
        assert_eq!(cap.kind, SegmentKind::Verbatim);
        assert_eq!(cap.mode, SpeechMode::Progressive);

        // SpeechStopped clears the caption while preserving PROJECTED_SEQ_STRIDE = 4.
        let stop_events = project_agent_event(
            &AgentEvent::SpeechStopped {
                turn_id: "t1".into(),
                seq: 4,
            },
            &mut cursor,
        );
        assert_eq!(stop_events.len(), 1);
        assert_eq!(stop_events[0].seq(), 13);
        assert!(matches!(
            coalescer.ingest(stop_events.into_iter().next().unwrap(), 60),
            IngestResult::Accepted { .. }
        ));
        let batch2 = coalescer.flush(100).expect("caption cleared batch");
        apply_patch_batch(&mut client, &batch2).unwrap();
        assert_eq!(client, coalescer.get_snapshot());
        assert!(client.speech_caption.is_none());

        // ConversationAgentEvent roundtrip.
        let envelope = ConversationAgentEvent {
            conversation_id: "conv-1".into(),
            event: AgentEvent::SpeechStopped {
                turn_id: "t1".into(),
                seq: 5,
            },
        };
        let encoded = serde_json::to_string(&envelope).unwrap();
        let decoded: ConversationAgentEvent = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, envelope);
    }
}
