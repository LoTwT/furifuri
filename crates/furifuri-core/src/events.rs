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

use crate::patch_coalescer::{BlockKind, StreamEvent};
use crate::protocol::{CancelPolicy, InputProvenance};
use crate::state_axes::{StateAxesSnapshot, TaskSummary};
use crate::storage::{InterruptedTurnInfo, UsageStats};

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
    },
    StateAxesChanged {
        turn_id: String,
        seq: u64,
        axes: StateAxesSnapshot,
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
            | Self::SpeechPlayback { turn_id, .. }
            | Self::SpeechStopped { turn_id, .. }
            | Self::TaskUpdated { turn_id, .. } => turn_id,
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
            | Self::SpeechPlayback { seq, .. }
            | Self::SpeechStopped { seq, .. }
            | Self::TaskUpdated { seq, .. } => *seq,
        }
    }
}

/// Allocates the next strictly increasing `StreamEvent` sequence number.
///
/// Always advances above both the previous projected sequence (`*seq_cursor`) and the
/// source event's `seq` so multi-event projections (e.g. `ToolCallCompleted`, `TurnFailed`)
/// never collide or get dropped as `OutOfOrderSeq` by [`crate::UiPatchCoalescer`].
fn next_projected_seq(seq_cursor: &mut u64, source_seq: u64) -> u64 {
    let next = (*seq_cursor + 1).max(source_seq.max(1));
    *seq_cursor = next;
    next
}

/// Pure, canonical mapping from a single control-plane [`AgentEvent`] into zero or more
/// [`StreamEvent`]s ready for [`crate::UiPatchCoalescer::ingest`].
///
/// Pass a conversation-epoch `seq_cursor` (initialized to `0` on each epoch/hydration)
/// so multi-step expansions receive strictly monotonic sequence numbers.
pub fn project_agent_event(event: &AgentEvent, seq_cursor: &mut u64) -> Vec<StreamEvent> {
    match event {
        AgentEvent::DraftStarted { turn_id, seq, .. } => vec![StreamEvent::DraftUpdated {
            turn_id: turn_id.clone(),
            seq: next_projected_seq(seq_cursor, *seq),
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
            seq: next_projected_seq(seq_cursor, *seq),
            stable_text: stable_text.clone(),
            provisional_text: provisional_text.clone(),
        }],
        AgentEvent::DraftCommitted { turn_id, seq }
        | AgentEvent::DraftCancelled { turn_id, seq } => vec![StreamEvent::DraftCleared {
            turn_id: turn_id.clone(),
            seq: next_projected_seq(seq_cursor, *seq),
        }],
        AgentEvent::TurnStarted { turn_id, seq } => vec![StreamEvent::TurnStarted {
            turn_id: turn_id.clone(),
            seq: next_projected_seq(seq_cursor, *seq),
        }],
        AgentEvent::TurnCompleted { turn_id, seq, .. } => vec![StreamEvent::TurnCompleted {
            turn_id: turn_id.clone(),
            seq: next_projected_seq(seq_cursor, *seq),
        }],
        AgentEvent::TurnInterrupted { turn_id, seq, .. } => vec![StreamEvent::TurnInterrupted {
            turn_id: turn_id.clone(),
            seq: next_projected_seq(seq_cursor, *seq),
        }],
        AgentEvent::TurnFailed {
            turn_id,
            seq,
            kind,
            message,
        } => {
            let err_block_id = format!("{turn_id}-error-{}", next_projected_seq(seq_cursor, *seq));
            let s1 = *seq_cursor;
            let s2 = next_projected_seq(seq_cursor, s1 + 1);
            let s3 = next_projected_seq(seq_cursor, s2 + 1);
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
            seq: next_projected_seq(seq_cursor, *seq),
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
            seq: next_projected_seq(seq_cursor, *seq),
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
            seq: next_projected_seq(seq_cursor, *seq),
            block_id: block_id.clone(),
            meta: meta.clone(),
        }],
        AgentEvent::BlockCompleted {
            turn_id,
            seq,
            block_id,
        } => vec![StreamEvent::BlockCompleted {
            turn_id: turn_id.clone(),
            seq: next_projected_seq(seq_cursor, *seq),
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
            seq: next_projected_seq(seq_cursor, *seq),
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
            let s1 = next_projected_seq(seq_cursor, *seq);
            let s2 = next_projected_seq(seq_cursor, s1 + 1);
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
        } => vec![StreamEvent::RichBlockStarted {
            turn_id: turn_id.clone(),
            seq: next_projected_seq(seq_cursor, *seq),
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
        } => {
            let s1 = next_projected_seq(seq_cursor, *seq);
            let s2 = next_projected_seq(seq_cursor, s1 + 1);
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
            seq: next_projected_seq(seq_cursor, *seq),
            axes: axes.clone(),
        }],
        // Speech playback progress and background task summaries update state axes
        // via `StateAxesChanged` rather than mutating display blocks directly.
        AgentEvent::SpeechPlayback { .. }
        | AgentEvent::SpeechStopped { .. }
        | AgentEvent::TaskUpdated { .. } => Vec::new(),
    }
}
