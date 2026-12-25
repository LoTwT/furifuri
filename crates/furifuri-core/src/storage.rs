//! Normalized persistence models, `ConversationStore` / `SecretStore` traits,
//! and shared application / provider configuration.
//!
//! All trait methods are intentionally synchronous (`Send + Sync`) so `furifuri-core`
//! remains free of async runtime (Tokio) dependencies. `furifuri-storage` implements
//! them via a dedicated SQLite writer thread + WAL mode, and `furifuri-agent` consumes
//! them through trait objects without depending on `furifuri-storage`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::desktop::{BlobAttachment, OverlayRect};
use crate::events::{ApprovalStatus, BlockMeta, BlockRole, ToolCallStatus, TurnFailureKind};
use crate::patch_coalescer::{BlockKind, BlockSnapshot};
use crate::protocol::{ApprovalPolicy, CancelPolicy, OutputSafetyMode};
use crate::voice::VoiceTransportMode;

/// Default Gemini API base URL.
pub const DEFAULT_GEMINI_API_BASE_URL: &str = "https://generativelanguage.googleapis.com";
/// Default primary reasoning / multimodal model identifier.
pub const DEFAULT_PRIMARY_MODEL: &str = "gemini-3.8-flash";
/// Default lightweight fast model identifier (summarization / tail handoff / quick replies).
pub const DEFAULT_LITE_MODEL: &str = "gemini-3.5-flash-lite";
/// Default Pro / planner reasoning model identifier when `ProviderConfig::planner_model` is unset.
pub const DEFAULT_PLANNER_MODEL: &str = "gemini-3.1-pro-preview";
/// Default HTTP request timeout in milliseconds.
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 60_000;
/// Default QuickAsk global shortcut (never hijacks Alt+Space).
pub const DEFAULT_QUICK_ASK_SHORTCUT: &str = "mod+shift+k";
/// Default streaming speech-to-text model identifier.
pub const DEFAULT_STT_MODEL: &str = "gemini-transcribe-live-1";
/// Default streaming text-to-speech model identifier.
pub const DEFAULT_TTS_MODEL: &str = "gemini-3.8-flash-lite-tts";
/// Default Gemini TTS voice name.
pub const DEFAULT_TTS_VOICE: &str = "Kore";
/// Default post-speech follow-up listening window in milliseconds.
pub const DEFAULT_FOLLOW_UP_WINDOW_MS: u64 = 6_000;
/// Minimum allowed post-speech follow-up listening window in milliseconds.
pub const MIN_FOLLOW_UP_WINDOW_MS: u64 = 1_000;
/// Maximum allowed post-speech follow-up listening window in milliseconds.
pub const MAX_FOLLOW_UP_WINDOW_MS: u64 = 30_000;
/// Default near-field RMS energy ratio threshold (~ -6 dB) relative to the prior PTT turn.
pub const DEFAULT_NEAR_FIELD_RMS_RATIO: f32 = 0.5;
/// Minimum allowed near-field RMS energy ratio.
pub const MIN_NEAR_FIELD_RMS_RATIO: f32 = 0.0;
/// Maximum allowed near-field RMS energy ratio.
pub const MAX_NEAR_FIELD_RMS_RATIO: f32 = 2.0;
/// Default aggressive first-sentence minimum character threshold for low TTFA.
pub const DEFAULT_FIRST_SENTENCE_MIN_CHARS: usize = 12;
/// Minimum allowed first-sentence character threshold.
pub const MIN_FIRST_SENTENCE_MIN_CHARS: usize = 1;
/// Default per-turn soft spoken character budget before switching to Tail Handoff.
pub const DEFAULT_SPEECH_BUDGET_CHARS: usize = 120;
/// Default Gemini Live full-duplex model identifier.
pub const DEFAULT_LIVE_MODEL: &str = "gemini-live-1";
/// Default Live idle sleep timeout in seconds before closing the warm WS and audio keepalive.
pub const DEFAULT_LIVE_IDLE_SLEEP_SECS: u64 = 45;
/// Minimum allowed Live idle sleep timeout in seconds.
pub const MIN_LIVE_IDLE_SLEEP_SECS: u64 = 10;
/// Maximum allowed Live idle sleep timeout in seconds.
pub const MAX_LIVE_IDLE_SLEEP_SECS: u64 = 300;
/// Default Live hands-free continuous silence timeout in seconds before exiting latch mode.
pub const DEFAULT_LIVE_HANDS_FREE_SILENCE_SECS: u64 = 18;
/// Minimum allowed Live hands-free silence timeout in seconds.
pub const MIN_LIVE_HANDS_FREE_SILENCE_SECS: u64 = 5;
/// Maximum allowed Live hands-free silence timeout in seconds.
pub const MAX_LIVE_HANDS_FREE_SILENCE_SECS: u64 = 60;
/// Default AI companion display name persisted inside [`PersonaSettings`].
pub const DEFAULT_COMPANION_NAME: &str = "Furifuri";
/// Maximum Unicode scalar values allowed in [`PersonaSettings::companion_name`].
pub const MAX_COMPANION_NAME_CHARS: usize = 64;
/// Maximum Unicode scalar values allowed in [`PersonaSettings::user_nickname`].
pub const MAX_USER_NICKNAME_CHARS: usize = 64;
/// Maximum Unicode scalar values allowed in [`PersonaSettings::persona_prompt`].
pub const MAX_PERSONA_PROMPT_CHARS: usize = 2_000;
/// Default category assigned to [`MemoryRecord`] entries when unspecified.
pub const DEFAULT_MEMORY_CATEGORY: &str = "note";
/// Maximum Unicode scalar values allowed in [`MemoryRecord::key`].
pub const MAX_MEMORY_KEY_CHARS: usize = 128;
/// Maximum Unicode scalar values allowed in [`MemoryRecord::content`].
pub const MAX_MEMORY_CONTENT_CHARS: usize = 512;
/// Maximum Unicode scalar values allowed in [`MemoryRecord::category`].
pub const MAX_MEMORY_CATEGORY_CHARS: usize = 32;

/// Cleans a single-line string by stripping Unicode BiDi directional controls and
/// all control characters, collapsing whitespace runs to single ASCII spaces,
/// trimming ends, and bounding length to `max_chars` Unicode scalar values.
pub fn sanitize_single_line_text(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut prev_ws = true;
    let mut count = 0usize;
    for ch in raw.chars() {
        if crate::is_bidi_control(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_ws && count < max_chars {
                out.push(' ');
                count += 1;
                prev_ws = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
        prev_ws = false;
    }
    out.trim().to_owned()
}

/// Cleans a potentially multi-line string by normalizing CRLF/CR to `\n`, replacing
/// tabs with spaces, stripping Unicode BiDi controls and all control characters other
/// than `\n`, trimming leading/trailing whitespace, and bounding length to `max_chars`
/// Unicode scalar values.
pub fn sanitize_multiline_text(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let normalized_newlines = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut cleaned = String::with_capacity(normalized_newlines.len().min(max_chars * 4));
    for ch in normalized_newlines.chars() {
        if crate::is_bidi_control(ch) {
            continue;
        }
        if ch == '\t' {
            cleaned.push(' ');
            continue;
        }
        if ch.is_control() && ch != '\n' {
            continue;
        }
        cleaned.push(ch);
    }
    cleaned.trim().chars().take(max_chars).collect()
}

/// Returns the canonical case-insensitive lookup key (`mem_key_norm`) for a memory key.
pub fn normalize_memory_key(key: &str) -> String {
    sanitize_single_line_text(key, MAX_MEMORY_KEY_CHARS).to_lowercase()
}

/// Errors returned by [`ConversationStore`] and [`SecretStore`] implementations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StorageError {
    #[error("record not found: {0}")]
    NotFound(String),
    #[error("storage conflict: {0}")]
    Conflict(String),
    #[error("invalid storage input: {0}")]
    InvalidInput(String),
    #[error("serialization error: {0}")]
    Serialization(String),
    #[error("storage backend error: {0}")]
    Backend(String),
    #[error("secret backend unavailable: {0}")]
    SecretUnavailable(String),
    #[error("storage operation cancelled")]
    Cancelled,
}

/// Lifecycle status of a persisted conversation turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    #[default]
    Running,
    Completed,
    Interrupted,
    Failed,
}

impl TurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "interrupted" => Some(Self::Interrupted),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Reason an in-flight turn was interrupted and closed prematurely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptReason {
    /// User initiated voice/text barge-in while the model or tools were active.
    UserBargeIn,
    /// User clicked stop / pressed Escape to cancel the current turn.
    UserCancel,
    /// Application exited cleanly while a turn was still running.
    AppQuit,
    /// Previous process terminated abnormally and was reconciled during startup recovery.
    Crash,
    /// Superseded by a newer turn under `ConcurrencyPolicy::Interrupt`.
    Superseded,
}

impl InterruptReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserBargeIn => "user_barge_in",
            Self::UserCancel => "user_cancel",
            Self::AppQuit => "app_quit",
            Self::Crash => "crash",
            Self::Superseded => "superseded",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user_barge_in" => Some(Self::UserBargeIn),
            "user_cancel" => Some(Self::UserCancel),
            "app_quit" => Some(Self::AppQuit),
            "crash" => Some(Self::Crash),
            "superseded" => Some(Self::Superseded),
            _ => None,
        }
    }
}

/// Audible / visible truncation metadata recorded when a turn is interrupted.
///
/// In M1 (text-only), `spoken_until` is always `None`. In M2 voice barge-in, `spoken_until`
/// holds the exact UTF-8-aligned byte offset the user actually heard so subsequent turns
/// inform the LLM accurately without assuming the user heard the entire generated output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptedTurnInfo {
    pub generated: String,
    pub spoken_until: Option<usize>,
    pub reason: InterruptReason,
    /// Actual sanitized / Tail Handoff spoken text heard by the user prior to interruption.
    #[serde(default)]
    pub spoken_text: Option<String>,
    /// Extra spoken utterances (e.g. 600ms status hints or code bridge phrases) heard in this turn.
    #[serde(default)]
    pub spoken_extras: Vec<String>,
}

/// Token usage telemetry recorded per turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageStats {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
}

/// Lightweight conversation metadata used for sidebar lists and headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSummary {
    pub id: String,
    pub title: String,
    pub archived: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub turn_count: u64,
    pub preview_text: Option<String>,
}

/// Full hydrated conversation including ordered turns and conversation items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationRecord {
    pub id: String,
    pub title: String,
    pub archived: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub turns: Vec<TurnRecord>,
    pub items: Vec<ConversationItem>,
}

/// Persisted metadata for a single conversation turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRecord {
    pub id: String,
    pub conversation_id: String,
    pub ord: u64,
    pub status: TurnStatus,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub interrupted: Option<InterruptedTurnInfo>,
    pub usage: Option<UsageStats>,
    pub failure_kind: Option<TurnFailureKind>,
    pub failure_message: Option<String>,
}

/// Author role of a persisted [`ConversationItem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemRole {
    User,
    Model,
    Tool,
    System,
}

impl ItemRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Model => "model",
            Self::Tool => "tool",
            Self::System => "system",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "model" => Some(Self::Model),
            "tool" => Some(Self::Tool),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

/// Semantic kind of a persisted [`ConversationItem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Text,
    Thought,
    ImageRef,
    AudioTranscript,
    FunctionCall,
    FunctionResponse,
    ApprovalRequest,
    ApprovalDecision,
    ErrorNotice,
    SystemNotice,
}

impl ItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Thought => "thought",
            Self::ImageRef => "image_ref",
            Self::AudioTranscript => "audio_transcript",
            Self::FunctionCall => "function_call",
            Self::FunctionResponse => "function_response",
            Self::ApprovalRequest => "approval_request",
            Self::ApprovalDecision => "approval_decision",
            Self::ErrorNotice => "error_notice",
            Self::SystemNotice => "system_notice",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "text" => Some(Self::Text),
            "thought" => Some(Self::Thought),
            "image_ref" => Some(Self::ImageRef),
            "audio_transcript" => Some(Self::AudioTranscript),
            "function_call" => Some(Self::FunctionCall),
            "function_response" => Some(Self::FunctionResponse),
            "approval_request" => Some(Self::ApprovalRequest),
            "approval_decision" => Some(Self::ApprovalDecision),
            "error_notice" => Some(Self::ErrorNotice),
            "system_notice" => Some(Self::SystemNotice),
            _ => None,
        }
    }
}

/// Strongly-typed serialized payload stored inside [`ConversationItem::content_json`].
///
/// Covers all [`ItemKind`] variants so `furifuri-storage`, `furifuri-agent`, `barge_in`,
/// and `furifuri-native` share a single lossless schema without ad-hoc JSON key lookups.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemContent {
    Text {
        markdown: String,
        /// Whether this persisted user text originates from an untrusted external source
        /// (e.g., `UserPaste`, `UserFileDrop`, `FileBlob`, `SystemEvent`, `ToolOutput`,
        /// or `ScreenCapture`) and therefore taints the LLM context across turns.
        #[serde(default)]
        tainted_context: bool,
    },
    Thought {
        text: String,
        #[serde(default = "default_collapsed_true")]
        collapsed: bool,
        #[serde(default)]
        duration_ms: Option<u64>,
        /// Whether this persisted reasoning block was generated under a tainted LLM context.
        #[serde(default)]
        tainted_context: bool,
    },
    ImageRef {
        blob_id: String,
        mime: String,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
        byte_len: u64,
        #[serde(default)]
        caption: Option<String>,
    },
    AudioTranscript {
        #[serde(default)]
        blob_id: Option<String>,
        transcript: String,
        duration_ms: u64,
        /// Whether this persisted transcript originates from an untrusted provenance.
        #[serde(default)]
        tainted_context: bool,
    },
    FunctionCall {
        call_id: String,
        name: String,
        args_json: String,
        #[serde(default)]
        cancel_policy: CancelPolicy,
    },
    FunctionResponse {
        call_id: String,
        name: String,
        response: Value,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        cancelled: bool,
        #[serde(default)]
        attachments: Vec<BlobAttachment>,
        /// Whether the tool that produced this response declared `taints_context() == true`.
        #[serde(default)]
        tainted_context: bool,
    },
    ApprovalRequest {
        request_id: String,
        tool_name: String,
        summary: String,
        args_json: String,
        #[serde(default)]
        block_id: Option<String>,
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
    ApprovalDecision {
        request_id: String,
        tool_name: String,
        status: ApprovalStatus,
        #[serde(default)]
        reason: Option<String>,
    },
    ErrorNotice {
        failure_kind: TurnFailureKind,
        message: String,
        #[serde(default)]
        retryable: bool,
    },
    SystemNotice {
        text: String,
    },
}

fn default_collapsed_true() -> bool {
    true
}

impl ItemContent {
    /// Returns the matching [`ItemKind`] discriminator for this strongly-typed payload.
    pub fn kind(&self) -> ItemKind {
        match self {
            Self::Text { .. } => ItemKind::Text,
            Self::Thought { .. } => ItemKind::Thought,
            Self::ImageRef { .. } => ItemKind::ImageRef,
            Self::AudioTranscript { .. } => ItemKind::AudioTranscript,
            Self::FunctionCall { .. } => ItemKind::FunctionCall,
            Self::FunctionResponse { .. } => ItemKind::FunctionResponse,
            Self::ApprovalRequest { .. } => ItemKind::ApprovalRequest,
            Self::ApprovalDecision { .. } => ItemKind::ApprovalDecision,
            Self::ErrorNotice { .. } => ItemKind::ErrorNotice,
            Self::SystemNotice { .. } => ItemKind::SystemNotice,
        }
    }
}

/// Normalized, lossless persisted item belonging to a [`TurnRecord`].
///
/// Preserves exact `ord` ordering plus optional `provider_raw_json` and `thought_signature`
/// so Gemini 3/4 multi-turn `functionCall` and `thought: true` parts roundtrip without losing
/// required signatures or part ordering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationItem {
    pub id: String,
    pub turn_id: String,
    pub ord: u64,
    pub role: ItemRole,
    pub kind: ItemKind,
    pub content_json: String,
    pub provider_raw_json: Option<String>,
    pub thought_signature: Option<String>,
    pub created_at_ms: u64,
}

impl ConversationItem {
    /// Constructs a [`ConversationItem`] from a strongly-typed [`ItemContent`], ensuring
    /// `kind` and `content_json` always stay in sync.
    #[allow(clippy::too_many_arguments)]
    pub fn from_content(
        id: impl Into<String>,
        turn_id: impl Into<String>,
        ord: u64,
        role: ItemRole,
        content: &ItemContent,
        provider_raw_json: Option<String>,
        thought_signature: Option<String>,
        created_at_ms: u64,
    ) -> Result<Self, StorageError> {
        let content_json = serde_json::to_string(content)
            .map_err(|err| StorageError::Serialization(err.to_string()))?;
        Ok(Self {
            id: id.into(),
            turn_id: turn_id.into(),
            ord,
            role,
            kind: content.kind(),
            content_json,
            provider_raw_json,
            thought_signature,
            created_at_ms,
        })
    }

    /// Decodes [`Self::content_json`] into a strongly-typed [`ItemContent`] and validates
    /// that its variant matches [`Self::kind`].
    pub fn decode_content(&self) -> Result<ItemContent, StorageError> {
        let decoded: ItemContent = serde_json::from_str(&self.content_json)
            .map_err(|err| StorageError::Serialization(err.to_string()))?;
        if decoded.kind() != self.kind {
            return Err(StorageError::Serialization(format!(
                "conversation item `{}` kind mismatch: declared {:?}, payload {:?}",
                self.id,
                self.kind,
                decoded.kind()
            )));
        }
        Ok(decoded)
    }
}

/// Projects persisted [`ConversationItem`]s into ordered [`BlockSnapshot`]s suitable for
/// [`crate::UiPatchCoalescer::hydrate_conversation`] when switching or restoring a conversation.
///
/// Returns `true` when `turn_id` identifies an internal Live-delegated background execution
/// turn whose internal prompt (`delegate_task.goal`), reasoning, and raw assistant reply must
/// NOT be hydrated into the main conversation stream as forged user/assistant bubbles
/// (approval audit cards and standalone `bg-summary-*` cards remain visible).
pub fn is_live_delegated_turn_id(turn_id: &str) -> bool {
    turn_id.starts_with("live-task-") || turn_id.starts_with("live-bg-")
}

/// Pairs `FunctionCall` + `FunctionResponse` (by `(turn_id, call_id)`) and
/// `ApprovalRequest` + `ApprovalDecision` (by `(turn_id, request_id)`) into unified
/// card blocks while preserving chronological order and `thought_signature` metadata.
pub fn project_items_to_blocks(items: &[ConversationItem]) -> Vec<BlockSnapshot> {
    let mut blocks: Vec<BlockSnapshot> = Vec::new();
    let mut tool_index: HashMap<(String, String), usize> = HashMap::new();
    let mut approval_index: HashMap<(String, String), usize> = HashMap::new();

    for item in items {
        let Ok(content) = item.decode_content() else {
            continue;
        };
        if is_live_delegated_turn_id(&item.turn_id)
            && !matches!(
                content,
                ItemContent::ApprovalRequest { .. } | ItemContent::ApprovalDecision { .. }
            )
        {
            continue;
        }
        let role = match item.role {
            ItemRole::User => BlockRole::User,
            ItemRole::Model => BlockRole::Assistant,
            ItemRole::Tool => BlockRole::Tool,
            ItemRole::System => BlockRole::System,
        };
        let seq = item.ord.saturating_add(1);

        match content {
            ItemContent::Text { markdown, .. } => {
                blocks.push(BlockSnapshot {
                    block_id: item.id.clone(),
                    turn_id: item.turn_id.clone(),
                    role,
                    kind: BlockKind::Markdown,
                    content: markdown,
                    meta: None,
                    completed: true,
                    last_seq: seq,
                });
            }
            ItemContent::Thought {
                text,
                collapsed,
                duration_ms,
                ..
            } => {
                blocks.push(BlockSnapshot {
                    block_id: item.id.clone(),
                    turn_id: item.turn_id.clone(),
                    role,
                    kind: BlockKind::Reasoning,
                    content: text,
                    meta: Some(BlockMeta::Reasoning {
                        collapsed,
                        thought_signature: item.thought_signature.clone(),
                        duration_ms,
                    }),
                    completed: true,
                    last_seq: seq,
                });
            }
            ItemContent::ImageRef {
                blob_id,
                mime,
                width,
                height,
                byte_len,
                caption,
            } => {
                blocks.push(BlockSnapshot {
                    block_id: item.id.clone(),
                    turn_id: item.turn_id.clone(),
                    role,
                    kind: BlockKind::Image,
                    content: caption.clone().unwrap_or_default(),
                    meta: Some(BlockMeta::Image {
                        blob_id,
                        mime,
                        width,
                        height,
                        byte_len,
                        caption,
                    }),
                    completed: true,
                    last_seq: seq,
                });
            }
            ItemContent::AudioTranscript { transcript, .. } => {
                blocks.push(BlockSnapshot {
                    block_id: item.id.clone(),
                    turn_id: item.turn_id.clone(),
                    role,
                    kind: BlockKind::Markdown,
                    content: transcript,
                    meta: None,
                    completed: true,
                    last_seq: seq,
                });
            }
            ItemContent::FunctionCall {
                call_id,
                name,
                args_json,
                cancel_policy,
            } => {
                let idx = blocks.len();
                tool_index.insert((item.turn_id.clone(), call_id.clone()), idx);
                blocks.push(BlockSnapshot {
                    block_id: item.id.clone(),
                    turn_id: item.turn_id.clone(),
                    role: BlockRole::Tool,
                    kind: BlockKind::ToolCall,
                    content: format!("Calling `{name}`"),
                    meta: Some(BlockMeta::ToolCall {
                        call_id,
                        name,
                        args_json,
                        result_json: None,
                        status: ToolCallStatus::Running,
                        cancel_policy,
                        is_error: false,
                        thought_signature: item.thought_signature.clone(),
                    }),
                    completed: false,
                    last_seq: seq,
                });
            }
            ItemContent::FunctionResponse {
                call_id,
                name,
                response,
                is_error,
                cancelled,
                ..
            } => {
                let status = if cancelled {
                    ToolCallStatus::Cancelled
                } else if is_error {
                    ToolCallStatus::Failed
                } else {
                    ToolCallStatus::Succeeded
                };
                let result_str = response.to_string();
                if let Some(&idx) = tool_index.get(&(item.turn_id.clone(), call_id.clone())) {
                    if let Some(block) = blocks.get_mut(idx) {
                        if let Some(BlockMeta::ToolCall {
                            result_json,
                            status: existing_status,
                            is_error: existing_err,
                            ..
                        }) = block.meta.as_mut()
                        {
                            *result_json = Some(result_str);
                            *existing_status = status;
                            *existing_err = is_error || cancelled;
                        }
                        block.completed = true;
                        block.last_seq = block.last_seq.max(seq);
                    }
                } else {
                    blocks.push(BlockSnapshot {
                        block_id: item.id.clone(),
                        turn_id: item.turn_id.clone(),
                        role: BlockRole::Tool,
                        kind: BlockKind::ToolCall,
                        content: format!("Result from `{name}`"),
                        meta: Some(BlockMeta::ToolCall {
                            call_id,
                            name,
                            args_json: "{}".to_owned(),
                            result_json: Some(result_str),
                            status,
                            cancel_policy: CancelPolicy::Abortable,
                            is_error: is_error || cancelled,
                            thought_signature: item.thought_signature.clone(),
                        }),
                        completed: true,
                        last_seq: seq,
                    });
                }
            }
            ItemContent::ApprovalRequest {
                request_id,
                tool_name,
                summary,
                args_json,
                block_id,
                risk_reason,
                tainted_triggered,
                approval_binding_hash,
                target_rect,
                allow_app_for_turn,
                target_app_label,
            } => {
                let idx = blocks.len();
                approval_index.insert((item.turn_id.clone(), request_id.clone()), idx);
                blocks.push(BlockSnapshot {
                    block_id: block_id.unwrap_or_else(|| item.id.clone()),
                    turn_id: item.turn_id.clone(),
                    role: BlockRole::System,
                    kind: BlockKind::ArtifactCard,
                    content: summary.clone(),
                    meta: Some(BlockMeta::Approval {
                        request_id,
                        tool_name,
                        summary,
                        args_json,
                        status: ApprovalStatus::Pending,
                        reason: None,
                        risk_reason,
                        tainted_triggered,
                        approval_binding_hash,
                        target_rect,
                        allow_app_for_turn,
                        target_app_label,
                    }),
                    completed: false,
                    last_seq: seq,
                });
            }
            ItemContent::ApprovalDecision {
                request_id,
                tool_name,
                status,
                reason,
            } => {
                if let Some(&idx) = approval_index.get(&(item.turn_id.clone(), request_id.clone()))
                {
                    if let Some(block) = blocks.get_mut(idx) {
                        if let Some(BlockMeta::Approval {
                            status: existing_status,
                            reason: existing_reason,
                            ..
                        }) = block.meta.as_mut()
                        {
                            *existing_status = status;
                            *existing_reason = reason;
                        }
                        block.completed = true;
                        block.last_seq = block.last_seq.max(seq);
                    }
                } else {
                    blocks.push(BlockSnapshot {
                        block_id: item.id.clone(),
                        turn_id: item.turn_id.clone(),
                        role: BlockRole::System,
                        kind: BlockKind::ArtifactCard,
                        content: format!("Approval `{tool_name}`: {}", status.as_str()),
                        meta: Some(BlockMeta::Approval {
                            request_id,
                            tool_name,
                            summary: String::new(),
                            args_json: "{}".to_owned(),
                            status,
                            reason,
                            risk_reason: None,
                            tainted_triggered: false,
                            approval_binding_hash: None,
                            target_rect: None,
                            allow_app_for_turn: false,
                            target_app_label: None,
                        }),
                        completed: true,
                        last_seq: seq,
                    });
                }
            }
            ItemContent::ErrorNotice {
                failure_kind,
                message,
                retryable,
            } => {
                blocks.push(BlockSnapshot {
                    block_id: item.id.clone(),
                    turn_id: item.turn_id.clone(),
                    role: BlockRole::System,
                    kind: BlockKind::ErrorNotice,
                    content: message.clone(),
                    meta: Some(BlockMeta::Error {
                        failure_kind,
                        retryable,
                        detail: Some(message),
                    }),
                    completed: true,
                    last_seq: seq,
                });
            }
            ItemContent::SystemNotice { text } => {
                blocks.push(BlockSnapshot {
                    block_id: item.id.clone(),
                    turn_id: item.turn_id.clone(),
                    role: BlockRole::System,
                    kind: BlockKind::Markdown,
                    content: text,
                    meta: None,
                    completed: true,
                    last_seq: seq,
                });
            }
        }
    }

    blocks
}

/// Reference linking a stored content-addressed `blob_id` to a conversation turn/item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRefRecord {
    pub blob_id: String,
    pub conversation_id: String,
    pub turn_id: String,
    pub item_id: Option<String>,
    pub created_at_ms: u64,
}

/// Summary returned by [`ConversationStore::recover_in_flight_turns`] on startup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrashRecoveryReport {
    pub recovered_turns: Vec<String>,
    pub synthetic_tool_results_inserted: usize,
    pub expired_approvals: usize,
}

/// Parameters for updating a turn's terminal or intermediate persisted status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnStatusUpdate {
    pub status: TurnStatus,
    pub finished_at_ms: Option<u64>,
    pub interrupted: Option<InterruptedTurnInfo>,
    pub usage: Option<UsageStats>,
    pub failure_kind: Option<TurnFailureKind>,
    pub failure_message: Option<String>,
}

/// Synchronous, thread-safe conversation persistence abstraction defined in `furifuri-core`.
///
/// Implemented by `furifuri-storage` (SQLite + WAL) and consumed by `furifuri-agent` without
/// coupling the agent crate to storage dependencies.
pub trait ConversationStore: Send + Sync {
    fn create_conversation(
        &self,
        id: &str,
        title: &str,
        now_ms: u64,
    ) -> Result<ConversationSummary, StorageError>;

    fn list_conversations(
        &self,
        include_archived: bool,
    ) -> Result<Vec<ConversationSummary>, StorageError>;

    fn get_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ConversationRecord>, StorageError>;

    fn rename_conversation(
        &self,
        conversation_id: &str,
        title: &str,
        now_ms: u64,
    ) -> Result<ConversationSummary, StorageError>;

    fn set_conversation_archived(
        &self,
        conversation_id: &str,
        archived: bool,
        now_ms: u64,
    ) -> Result<ConversationSummary, StorageError>;

    fn delete_conversation(&self, conversation_id: &str) -> Result<bool, StorageError>;

    fn start_turn(&self, turn: &TurnRecord) -> Result<(), StorageError>;

    fn update_turn_status(
        &self,
        turn_id: &str,
        update: &TurnStatusUpdate,
    ) -> Result<(), StorageError>;

    fn get_turn(&self, turn_id: &str) -> Result<Option<TurnRecord>, StorageError>;

    fn list_turns(&self, conversation_id: &str) -> Result<Vec<TurnRecord>, StorageError>;

    fn append_item(&self, item: &ConversationItem) -> Result<(), StorageError>;

    fn append_items(&self, items: &[ConversationItem]) -> Result<(), StorageError> {
        for item in items {
            self.append_item(item)?;
        }
        Ok(())
    }

    fn list_items(&self, conversation_id: &str) -> Result<Vec<ConversationItem>, StorageError>;

    fn list_turn_items(&self, turn_id: &str) -> Result<Vec<ConversationItem>, StorageError>;

    fn add_blob_refs(&self, refs: &[BlobRefRecord]) -> Result<(), StorageError>;

    fn list_referenced_blob_ids(&self) -> Result<HashSet<String>, StorageError>;

    /// Atomically persists synthetic interruption/recovery items and updates the turn's
    /// terminal status.
    ///
    /// Default implementation appends `synthetic_items` then calls `update_turn_status`;
    /// SQLite implementations (`furifuri-storage`) should override this with a single transaction.
    fn complete_interrupted_turn(
        &self,
        turn_id: &str,
        synthetic_items: &[ConversationItem],
        update: &TurnStatusUpdate,
    ) -> Result<(), StorageError> {
        self.append_items(synthetic_items)?;
        self.update_turn_status(turn_id, update)
    }

    /// Startup crash recovery hook: closes any turns left in `TurnStatus::Running` by
    /// synthesizing cancelled `FunctionResponse` items and expiring pending approvals.
    fn recover_in_flight_turns(&self, now_ms: u64) -> Result<CrashRecoveryReport, StorageError>;
}

/// Synchronous non-secret application settings store implemented by `furifuri-storage`
/// and consumed by `furifuri-agent` / `furifuri-native` without depending on storage crates.
pub trait SettingsStore: Send + Sync {
    fn load_settings(&self) -> Result<AppSettings, StorageError>;

    fn save_settings(&self, settings: &AppSettings) -> Result<(), StorageError>;
}

/// Explicit, user-inspectable long-term memory fact persisted in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: String,
    pub key: String,
    pub content: String,
    pub category: String,
    /// Whether this memory originated from a tainted LLM context (e.g. screenshot or pasted
    /// untrusted input). Manually creating or editing a memory in Settings resets this to `false`.
    #[serde(default)]
    pub tainted: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Pure-stdlib cooperative cancellation predicate passed into cancellable [`MemoryStore`]
/// methods (keeps `furifuri-core` free of Tokio while allowing callers to combine live
/// `CancellationToken::is_cancelled()` checks with RAII `Drop` flags).
pub type CancelCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// Synchronous, thread-safe long-term memory persistence abstraction defined in `furifuri-core`.
///
/// Implemented by `furifuri-storage` (SQLite + WAL writer thread) and consumed by
/// `furifuri-agent` without coupling the agent crate to storage dependencies.
pub trait MemoryStore: Send + Sync {
    fn list_memories(&self) -> Result<Vec<MemoryRecord>, StorageError>;

    fn get_memory(&self, id_or_key: &str) -> Result<Option<MemoryRecord>, StorageError>;

    fn upsert_memory(
        &self,
        key: &str,
        content: &str,
        category: &str,
        tainted: bool,
        now_ms: u64,
    ) -> Result<MemoryRecord, StorageError>;

    /// Cooperative cancellable variant of [`Self::upsert_memory`] using a pure-stdlib
    /// [`CancelCheck`] predicate (keeping `furifuri-core` free of Tokio). Implementations with
    /// queued writers (such as SQLite) must evaluate `is_cancelled` before beginning and
    /// committing the write transaction so a cancelled or dropped `Abortable` tool never
    /// mutates persisted state.
    fn upsert_memory_cancellable(
        &self,
        key: &str,
        content: &str,
        category: &str,
        tainted: bool,
        now_ms: u64,
        is_cancelled: CancelCheck,
    ) -> Result<MemoryRecord, StorageError> {
        if is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        self.upsert_memory(key, content, category, tainted, now_ms)
    }

    fn update_memory(
        &self,
        id: &str,
        key: &str,
        content: &str,
        category: &str,
        tainted: bool,
        now_ms: u64,
    ) -> Result<MemoryRecord, StorageError>;

    fn delete_memory(&self, id_or_key: &str) -> Result<bool, StorageError>;

    /// Cooperative cancellable variant of [`Self::delete_memory`] using a pure-stdlib
    /// [`CancelCheck`] predicate so a cancelled or dropped `Abortable` tool never deletes
    /// persisted rows.
    fn delete_memory_cancellable(
        &self,
        id_or_key: &str,
        is_cancelled: CancelCheck,
    ) -> Result<bool, StorageError> {
        if is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        self.delete_memory(id_or_key)
    }

    fn clear_memories(&self) -> Result<u64, StorageError>;
}

/// Logical secret slot stored in the OS keychain / secret backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKey {
    GeminiApiKey,
}

impl SecretKey {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GeminiApiKey => "gemini_api_key",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "gemini_api_key" => Some(Self::GeminiApiKey),
            _ => None,
        }
    }
}

/// Origin from which a secret was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretSource {
    #[default]
    None,
    Keychain,
    EnvVar,
    Memory,
}

impl SecretSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Keychain => "keychain",
            Self::EnvVar => "env_var",
            Self::Memory => "memory",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "keychain" => Some(Self::Keychain),
            "env_var" => Some(Self::EnvVar),
            "memory" => Some(Self::Memory),
            _ => None,
        }
    }
}

/// Masked secret status safe to expose to UI / QuickJS (never contains plaintext secrets).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SecretStatus {
    pub has_key: bool,
    pub source: SecretSource,
    pub masked_hint: Option<String>,
}

/// Builds a safe masked hint from a secret string (e.g. `"AIza...9xQp"`), never exposing
/// the full secret.
pub fn mask_secret_hint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() < 10 {
        return Some("****".to_owned());
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    Some(format!("{prefix}...{suffix}"))
}

/// Synchronous secret store abstraction implemented by OS keychain adapters in `furifuri-storage`.
pub trait SecretStore: Send + Sync {
    fn get_secret(&self, key: SecretKey) -> Result<Option<String>, StorageError>;

    fn set_secret(&self, key: SecretKey, value: &str) -> Result<SecretStatus, StorageError>;

    fn clear_secret(&self, key: SecretKey) -> Result<(), StorageError>;

    fn status(&self, key: SecretKey) -> Result<SecretStatus, StorageError>;
}

/// Session / host-level runtime model tier switch (`Fast` -> `primary_model`,
/// `Pro` -> `effective_planner_model()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    #[default]
    Fast,
    Pro,
}

impl ModelTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Pro => "pro",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "fast" | "flash" => Some(Self::Fast),
            "pro" | "planner" => Some(Self::Pro),
            _ => None,
        }
    }
}

/// LLM provider network and model selection settings (never holds plaintext API keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub provider_id: String,
    pub api_base_url: String,
    pub primary_model: String,
    pub lite_model: String,
    pub proxy_url: Option<String>,
    /// When `true`, bypasses system/configured proxies and connects directly.
    pub force_direct: bool,
    pub request_timeout_ms: u64,
    /// Optional M4 role model override for Pro / planning tier (falls back to `DEFAULT_PLANNER_MODEL`).
    #[serde(default)]
    pub planner_model: Option<String>,
    /// Optional M4 role model override for vision / screen grounding (falls back to `primary_model`).
    #[serde(default)]
    pub vision_model: Option<String>,
    /// Optional M4 role model override for summarization / tail handoff (falls back to `lite_model`).
    #[serde(default)]
    pub summarizer_model: Option<String>,
}

impl ProviderConfig {
    pub fn effective_planner_model(&self) -> &str {
        self.planner_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(DEFAULT_PLANNER_MODEL)
    }

    pub fn effective_model_for_tier(&self, tier: ModelTier) -> &str {
        match tier {
            ModelTier::Fast => self.primary_model.as_str(),
            ModelTier::Pro => self.effective_planner_model(),
        }
    }

    pub fn effective_vision_model(&self) -> &str {
        self.vision_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(self.primary_model.as_str())
    }

    pub fn effective_summarizer_model(&self) -> &str {
        self.summarizer_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(self.lite_model.as_str())
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            provider_id: "gemini".to_owned(),
            api_base_url: DEFAULT_GEMINI_API_BASE_URL.to_owned(),
            primary_model: DEFAULT_PRIMARY_MODEL.to_owned(),
            lite_model: DEFAULT_LITE_MODEL.to_owned(),
            proxy_url: None,
            force_direct: false,
            request_timeout_ms: DEFAULT_REQUEST_TIMEOUT_MS,
            planner_model: None,
            vision_model: None,
            summarizer_model: None,
        }
    }
}

/// Serializable push-to-talk key binding persisted inside [`AppSettings`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PttKeySetting {
    /// `"single_modifier"` or `"combo"`.
    pub kind: String,
    /// Modifier identifier for `"single_modifier"`, e.g. `"right_alt_option"`.
    pub modifier: Option<String>,
    /// Modifier list for `"combo"`, e.g. `["ctrl", "shift"]`.
    pub modifiers: Vec<String>,
    /// Primary key name for `"combo"`, e.g. `"Space"`.
    pub key: Option<String>,
}

impl Default for PttKeySetting {
    fn default() -> Self {
        Self {
            kind: "single_modifier".to_owned(),
            modifier: Some("right_alt_option".to_owned()),
            modifiers: Vec::new(),
            key: None,
        }
    }
}

/// Selected TTS synthesis backend persisted inside [`VoiceSettings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsBackendKind {
    #[default]
    Gemini,
    OsNative,
    Mock,
}

impl TtsBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gemini => "gemini",
            Self::OsNative => "os_native",
            Self::Mock => "mock",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "gemini" => Some(Self::Gemini),
            "os_native" => Some(Self::OsNative),
            "mock" => Some(Self::Mock),
            _ => None,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_live_model() -> String {
    DEFAULT_LIVE_MODEL.to_owned()
}

fn default_live_idle_sleep_secs() -> u64 {
    DEFAULT_LIVE_IDLE_SLEEP_SECS
}

fn default_live_hands_free_silence_secs() -> u64 {
    DEFAULT_LIVE_HANDS_FREE_SILENCE_SECS
}

/// Non-secret voice pipeline configuration persisted inside [`AppSettings`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceSettings {
    /// Optional dedicated API base URL for STT/TTS (falls back to `ProviderConfig.api_base_url`
    /// when `None` or blank, decoupling voice endpoints from the primary LLM endpoint).
    #[serde(default)]
    pub api_base_url: Option<String>,
    pub stt_model: String,
    pub tts_model: String,
    pub tts_voice: String,
    pub tts_backend: TtsBackendKind,
    pub input_device_id: Option<String>,
    pub follow_up_enabled: bool,
    pub follow_up_window_ms: u64,
    pub disable_follow_up_on_bluetooth: bool,
    pub near_field_rms_ratio: f32,
    pub ptt_chime_enabled: bool,
    pub first_sentence_min_chars: usize,
    pub speech_budget_chars: usize,
    pub hotwords_enabled: bool,
    /// Enables a lightweight spoken status hint when model response takes >= 3.5s (max 1 per turn).
    #[serde(default = "default_true")]
    pub status_hints_enabled: bool,
    /// Selected voice dialogue transport (`cascade` default vs experimental `live`).
    #[serde(default)]
    pub voice_transport_mode: VoiceTransportMode,
    /// Model identifier used when `voice_transport_mode == VoiceTransportMode::Live`.
    #[serde(default = "default_live_model")]
    pub live_model: String,
    /// Idle warm-standby timeout in seconds before Live closes its WebSocket and audio keepalive.
    #[serde(default = "default_live_idle_sleep_secs")]
    pub live_idle_sleep_secs: u64,
    /// Continuous silence timeout in seconds before Live Tap-to-Latch hands-free exits to warm standby.
    #[serde(default = "default_live_hands_free_silence_secs")]
    pub live_hands_free_silence_secs: u64,
}

impl VoiceSettings {
    /// Resolves the effective API base URL for voice endpoints, falling back to
    /// `provider.api_base_url` when `self.api_base_url` is unset or blank.
    pub fn effective_api_base_url<'a>(&'a self, provider: &'a ProviderConfig) -> &'a str {
        self.api_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(provider.api_base_url.as_str())
    }

    /// Strictly validates all persisted/DTO voice settings bounds and required strings.
    pub fn validate(&self) -> Result<(), String> {
        if self.stt_model.trim().is_empty() {
            return Err("sttModel must not be empty".to_owned());
        }
        if self.tts_model.trim().is_empty() {
            return Err("ttsModel must not be empty".to_owned());
        }
        if self.tts_voice.trim().is_empty() {
            return Err("ttsVoice must not be empty".to_owned());
        }
        if !self.near_field_rms_ratio.is_finite()
            || !(MIN_NEAR_FIELD_RMS_RATIO..=MAX_NEAR_FIELD_RMS_RATIO)
                .contains(&self.near_field_rms_ratio)
        {
            return Err(format!(
                "nearFieldRmsRatio must be finite and within {MIN_NEAR_FIELD_RMS_RATIO}..={MAX_NEAR_FIELD_RMS_RATIO}"
            ));
        }
        if !(MIN_FOLLOW_UP_WINDOW_MS..=MAX_FOLLOW_UP_WINDOW_MS).contains(&self.follow_up_window_ms)
        {
            return Err(format!(
                "followUpWindowMs must be within {MIN_FOLLOW_UP_WINDOW_MS}..={MAX_FOLLOW_UP_WINDOW_MS}"
            ));
        }
        if self.first_sentence_min_chars < MIN_FIRST_SENTENCE_MIN_CHARS {
            return Err(format!(
                "firstSentenceMinChars must be at least {MIN_FIRST_SENTENCE_MIN_CHARS}"
            ));
        }
        if self.speech_budget_chars < self.first_sentence_min_chars {
            return Err(
                "speechBudgetChars must be greater than or equal to firstSentenceMinChars"
                    .to_owned(),
            );
        }
        if self.live_model.trim().is_empty() {
            return Err("liveModel must not be empty".to_owned());
        }
        if !(MIN_LIVE_IDLE_SLEEP_SECS..=MAX_LIVE_IDLE_SLEEP_SECS)
            .contains(&self.live_idle_sleep_secs)
        {
            return Err(format!(
                "liveIdleSleepSecs must be within {MIN_LIVE_IDLE_SLEEP_SECS}..={MAX_LIVE_IDLE_SLEEP_SECS}"
            ));
        }
        if !(MIN_LIVE_HANDS_FREE_SILENCE_SECS..=MAX_LIVE_HANDS_FREE_SILENCE_SECS)
            .contains(&self.live_hands_free_silence_secs)
        {
            return Err(format!(
                "liveHandsFreeSilenceSecs must be within {MIN_LIVE_HANDS_FREE_SILENCE_SECS}..={MAX_LIVE_HANDS_FREE_SILENCE_SECS}"
            ));
        }
        Ok(())
    }

    /// Normalizes hand-edited or legacy deserialized voice settings into valid bounds,
    /// replacing blank required strings or non-finite floats with defaults and clamping ranges.
    pub fn normalized(mut self) -> Self {
        self.api_base_url = self.api_base_url.and_then(|url| {
            let trimmed = url.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });

        let stt = self.stt_model.trim();
        self.stt_model = if stt.is_empty() {
            DEFAULT_STT_MODEL.to_owned()
        } else {
            stt.to_owned()
        };

        let tts = self.tts_model.trim();
        self.tts_model = if tts.is_empty() {
            DEFAULT_TTS_MODEL.to_owned()
        } else {
            tts.to_owned()
        };

        let voice = self.tts_voice.trim();
        self.tts_voice = if voice.is_empty() {
            DEFAULT_TTS_VOICE.to_owned()
        } else {
            voice.to_owned()
        };

        self.input_device_id = self
            .input_device_id
            .and_then(|id| {
                let trimmed = id.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            });

        self.near_field_rms_ratio = if self.near_field_rms_ratio.is_finite() {
            self.near_field_rms_ratio
                .clamp(MIN_NEAR_FIELD_RMS_RATIO, MAX_NEAR_FIELD_RMS_RATIO)
        } else {
            DEFAULT_NEAR_FIELD_RMS_RATIO
        };

        self.follow_up_window_ms = self
            .follow_up_window_ms
            .clamp(MIN_FOLLOW_UP_WINDOW_MS, MAX_FOLLOW_UP_WINDOW_MS);
        self.first_sentence_min_chars = self
            .first_sentence_min_chars
            .max(MIN_FIRST_SENTENCE_MIN_CHARS);
        self.speech_budget_chars = self
            .speech_budget_chars
            .max(self.first_sentence_min_chars);
        let live_model = self.live_model.trim();
        self.live_model = if live_model.is_empty() {
            DEFAULT_LIVE_MODEL.to_owned()
        } else {
            live_model.to_owned()
        };
        self.live_idle_sleep_secs = self
            .live_idle_sleep_secs
            .clamp(MIN_LIVE_IDLE_SLEEP_SECS, MAX_LIVE_IDLE_SLEEP_SECS);
        self.live_hands_free_silence_secs = self.live_hands_free_silence_secs.clamp(
            MIN_LIVE_HANDS_FREE_SILENCE_SECS,
            MAX_LIVE_HANDS_FREE_SILENCE_SECS,
        );
        self
    }
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            api_base_url: None,
            stt_model: DEFAULT_STT_MODEL.to_owned(),
            tts_model: DEFAULT_TTS_MODEL.to_owned(),
            tts_voice: DEFAULT_TTS_VOICE.to_owned(),
            tts_backend: TtsBackendKind::Gemini,
            input_device_id: None,
            follow_up_enabled: true,
            follow_up_window_ms: DEFAULT_FOLLOW_UP_WINDOW_MS,
            disable_follow_up_on_bluetooth: true,
            near_field_rms_ratio: DEFAULT_NEAR_FIELD_RMS_RATIO,
            ptt_chime_enabled: true,
            first_sentence_min_chars: DEFAULT_FIRST_SENTENCE_MIN_CHARS,
            speech_budget_chars: DEFAULT_SPEECH_BUDGET_CHARS,
            hotwords_enabled: true,
            status_hints_enabled: true,
            voice_transport_mode: VoiceTransportMode::Cascade,
            live_model: DEFAULT_LIVE_MODEL.to_owned(),
            live_idle_sleep_secs: DEFAULT_LIVE_IDLE_SLEEP_SECS,
            live_hands_free_silence_secs: DEFAULT_LIVE_HANDS_FREE_SILENCE_SECS,
        }
    }
}

fn default_quit_app_approval() -> ApprovalPolicy {
    ApprovalPolicy::Always
}

/// Global two-tier desktop approval mode persisted inside [`DesktopSettings`].
///
/// - [`Self::Strict`] (default): requires confirmation for reversible local commits and
///   non-user-utterance staged text writes in tainted turns (supports `AppForTurn` lease).
/// - [`Self::Relaxed`]: auto-allows `open_app`, focus, non-destructive reversible local
///   `press_element`, and newline/control-free draft `focus_and_type` on local native apps
///   (`!external_content_app`), while keeping the per-turn anti-stitching ceiling (`>= 2` text
///   writes forced confirm), external-content app confirmation, L2 confirmation, and L3 red lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopApprovalMode {
    #[default]
    Strict,
    Relaxed,
}

impl DesktopApprovalMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Relaxed => "relaxed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "strict" => Some(Self::Strict),
            "relaxed" => Some(Self::Relaxed),
            _ => None,
        }
    }

    /// Returns the stricter of two modes (`Strict` dominates `Relaxed`), used for turn-internal
    /// TOCTOU enforcement (`stricter(turn_start_mode, live_mode)`).
    pub fn stricter(self, other: Self) -> Self {
        match (self, other) {
            (Self::Relaxed, Self::Relaxed) => Self::Relaxed,
            _ => Self::Strict,
        }
    }
}

/// Non-secret desktop action approval policy & privacy settings persisted inside [`AppSettings`].
///
/// Controls the global two-tier desktop confirmation mode (`approval_mode`: `Strict` / `Relaxed`),
/// legacy per-tool approval policies (`open_app_approval` / `open_url_approval` / `quit_app_approval`,
/// retained for backward compatibility with `max(tier_policy, legacy_setting)`), as well as the
/// opt-in privacy master toggles (`screen_capture_enabled`, `ax_read_enabled`, `ui_control_enabled`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopSettings {
    /// Global two-tier confirmation mode (`strict` default, or `relaxed`).
    #[serde(default)]
    pub approval_mode: DesktopApprovalMode,
    pub open_app_approval: ApprovalPolicy,
    pub open_url_approval: ApprovalPolicy,
    #[serde(default = "default_quit_app_approval")]
    pub quit_app_approval: ApprovalPolicy,
    /// Opt-in privacy master toggle for on-demand single-frame screen capture (default: `false`).
    #[serde(default)]
    pub screen_capture_enabled: bool,
    /// Opt-in privacy master toggle for read-only Accessibility (`read_ui`) tree reading (default: `false`).
    #[serde(default)]
    pub ax_read_enabled: bool,
    /// Opt-in privacy master toggle for controlled UI automation (`focus_and_type` / `press_element` / `submit_element` / `run_ui_sequence`, default: `false`).
    #[serde(default)]
    pub ui_control_enabled: bool,
}

impl DesktopSettings {
    /// Validates that all desktop action approval policies are `Tainted` or `Always`.
    pub fn validate(&self) -> Result<(), String> {
        if self.open_app_approval == ApprovalPolicy::Never {
            return Err("openAppApproval must be `tainted` or `always`".to_owned());
        }
        if self.open_url_approval == ApprovalPolicy::Never {
            return Err("openUrlApproval must be `tainted` or `always`".to_owned());
        }
        if self.quit_app_approval == ApprovalPolicy::Never {
            return Err("quitAppApproval must be `tainted` or `always`".to_owned());
        }
        Ok(())
    }

    /// Normalizes hand-edited or legacy deserialized settings into fail-safe bounds
    /// (`Never` is upgraded to `Tainted` for `open_app`/`open_url` and to `Always` for `quit_app`).
    pub fn normalized(mut self) -> Self {
        if self.open_app_approval == ApprovalPolicy::Never {
            self.open_app_approval = ApprovalPolicy::Tainted;
        }
        if self.open_url_approval == ApprovalPolicy::Never {
            self.open_url_approval = ApprovalPolicy::Tainted;
        }
        if self.quit_app_approval == ApprovalPolicy::Never {
            self.quit_app_approval = ApprovalPolicy::Always;
        }
        self
    }
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            approval_mode: DesktopApprovalMode::Strict,
            open_app_approval: ApprovalPolicy::Tainted,
            open_url_approval: ApprovalPolicy::Tainted,
            quit_app_approval: ApprovalPolicy::Always,
            screen_capture_enabled: false,
            ax_read_enabled: false,
            ui_control_enabled: false,
        }
    }
}

/// Lightweight companion persona & explicit long-term memory preferences persisted inside
/// [`AppSettings`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersonaSettings {
    /// Companion display name (default `"Furifuri"`, normalized `<= 64` chars, control/BiDi stripped).
    pub companion_name: String,
    /// Optional user nickname (default `""`, normalized `<= 64` chars, control/BiDi stripped).
    pub user_nickname: String,
    /// Optional custom persona/style prompt (default `""` uses built-in warm concise style,
    /// normalized `<= 2000` chars, control/BiDi stripped).
    pub persona_prompt: String,
    /// Master toggle controlling both `<user_memories>` prompt injection and memory tool writes.
    pub memory_enabled: bool,
}

impl Default for PersonaSettings {
    fn default() -> Self {
        Self {
            companion_name: DEFAULT_COMPANION_NAME.to_owned(),
            user_nickname: String::new(),
            persona_prompt: String::new(),
            memory_enabled: true,
        }
    }
}

impl PersonaSettings {
    /// Sanitizes control & BiDi characters, enforces length caps, and defaults blank
    /// `companion_name` back to [`DEFAULT_COMPANION_NAME`].
    pub fn normalized(mut self) -> Self {
        let name = sanitize_single_line_text(&self.companion_name, MAX_COMPANION_NAME_CHARS);
        self.companion_name = if name.is_empty() {
            DEFAULT_COMPANION_NAME.to_owned()
        } else {
            name
        };
        self.user_nickname = sanitize_single_line_text(&self.user_nickname, MAX_USER_NICKNAME_CHARS);
        self.persona_prompt = sanitize_multiline_text(&self.persona_prompt, MAX_PERSONA_PROMPT_CHARS);
        self
    }

    /// Validates length bounds and rejects embedded BiDi/control characters.
    pub fn validate(&self) -> Result<(), String> {
        let check_no_forbidden = |field: &str, value: &str, allow_newline: bool| -> Result<(), String> {
            for ch in value.chars() {
                if crate::is_bidi_control(ch) {
                    return Err(format!("{field} must not contain BiDi control characters"));
                }
                if ch.is_control() && (!allow_newline || ch != '\n') {
                    return Err(format!("{field} must not contain control characters"));
                }
            }
            Ok(())
        };

        check_no_forbidden("companionName", &self.companion_name, false)?;
        check_no_forbidden("userNickname", &self.user_nickname, false)?;
        check_no_forbidden("personaPrompt", &self.persona_prompt, true)?;

        let name_len = self.companion_name.trim().chars().count();
        if name_len == 0 || name_len > MAX_COMPANION_NAME_CHARS {
            return Err(format!(
                "companionName must be between 1 and {MAX_COMPANION_NAME_CHARS} characters"
            ));
        }
        if self.user_nickname.trim().chars().count() > MAX_USER_NICKNAME_CHARS {
            return Err(format!(
                "userNickname must be at most {MAX_USER_NICKNAME_CHARS} characters"
            ));
        }
        if self.persona_prompt.trim().chars().count() > MAX_PERSONA_PROMPT_CHARS {
            return Err(format!(
                "personaPrompt must be at most {MAX_PERSONA_PROMPT_CHARS} characters"
            ));
        }
        Ok(())
    }
}

/// Non-secret user settings shared across `furifuri-storage`, `furifuri-agent`, and `furifuri-native`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
    pub provider: ProviderConfig,
    pub output_safety_mode: OutputSafetyMode,
    pub ptt_binding: PttKeySetting,
    /// Whether the L0 desktop companion micro-badge is visible (defaults to `false`, tray-only).
    pub show_l0_badge: bool,
    pub quick_ask_shortcut: String,
    pub active_conversation_id: Option<String>,
    #[serde(default)]
    pub voice: VoiceSettings,
    #[serde(default)]
    pub desktop: DesktopSettings,
    #[serde(default)]
    pub persona: PersonaSettings,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            provider: ProviderConfig::default(),
            output_safety_mode: OutputSafetyMode::Auto,
            ptt_binding: PttKeySetting::default(),
            show_l0_badge: false,
            quick_ask_shortcut: DEFAULT_QUICK_ASK_SHORTCUT.to_owned(),
            active_conversation_id: None,
            voice: VoiceSettings::default(),
            desktop: DesktopSettings::default(),
            persona: PersonaSettings::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_secret_hint_never_exposes_plaintext() {
        assert_eq!(mask_secret_hint(""), None);
        assert_eq!(mask_secret_hint("   "), None);
        assert_eq!(mask_secret_hint("short"), Some("****".into()));
        assert_eq!(mask_secret_hint("123456789"), Some("****".into()));
        assert_eq!(
            mask_secret_hint("AIzaSyD-example-secret-9xQp"),
            Some("AIza...9xQp".into())
        );
    }

    #[test]
    fn app_settings_and_conversation_item_roundtrip_json() {
        let settings = AppSettings::default();
        assert!(!settings.show_l0_badge);
        assert_eq!(settings.output_safety_mode, OutputSafetyMode::Auto);
        assert_eq!(settings.quick_ask_shortcut, "mod+shift+k");

        let json = serde_json::to_string(&settings).unwrap();
        let parsed: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, settings);

        let item = ConversationItem::from_content(
            "item-1",
            "turn-1",
            1,
            ItemRole::Model,
            &ItemContent::FunctionCall {
                call_id: "c1".into(),
                name: "search".into(),
                args_json: r#"{"q":"rust"}"#.into(),
                cancel_policy: CancelPolicy::Abortable,
            },
            Some(
                r#"{"functionCall":{"name":"search","args":{"q":"rust"}},"thoughtSignature":"sig-xyz"}"#
                    .into(),
            ),
            Some("sig-xyz".into()),
            1234,
        )
        .unwrap();
        let item_json = serde_json::to_string(&item).unwrap();
        let parsed_item: ConversationItem = serde_json::from_str(&item_json).unwrap();
        assert_eq!(parsed_item, item);
        assert_eq!(parsed_item.thought_signature.as_deref(), Some("sig-xyz"));
        assert!(matches!(
            parsed_item.decode_content().unwrap(),
            ItemContent::FunctionCall { ref call_id, .. } if call_id == "c1"
        ));
    }

    #[test]
    fn item_content_roundtrips_all_kinds_and_rejects_kind_mismatch() {
        let samples = vec![
            (
                ItemRole::User,
                ItemContent::Text {
                    markdown: "hello".into(),
                    tainted_context: false,
                },
            ),
            (
                ItemRole::Model,
                ItemContent::Thought {
                    text: "thinking...".into(),
                    collapsed: true,
                    duration_ms: Some(120),
                    tainted_context: false,
                },
            ),
            (
                ItemRole::User,
                ItemContent::ImageRef {
                    blob_id: "a".repeat(64),
                    mime: "image/png".into(),
                    width: Some(640),
                    height: Some(480),
                    byte_len: 1024,
                    caption: Some("shot".into()),
                },
            ),
            (
                ItemRole::User,
                ItemContent::AudioTranscript {
                    blob_id: None,
                    transcript: "spoken".into(),
                    duration_ms: 850,
                    tainted_context: false,
                },
            ),
            (
                ItemRole::Model,
                ItemContent::FunctionCall {
                    call_id: "call-1".into(),
                    name: "lookup".into(),
                    args_json: r#"{"k":"v"}"#.into(),
                    cancel_policy: CancelPolicy::MustComplete,
                },
            ),
            (
                ItemRole::Tool,
                ItemContent::FunctionResponse {
                    call_id: "call-1".into(),
                    name: "lookup".into(),
                    response: serde_json::json!({"ok": true}),
                    is_error: false,
                    cancelled: false,
                    attachments: Vec::new(),
                    tainted_context: false,
                },
            ),
            (
                ItemRole::System,
                ItemContent::ApprovalRequest {
                    request_id: "req-1".into(),
                    tool_name: "write_file".into(),
                    summary: "Write notes.md".into(),
                    args_json: r#"{"path":"notes.md"}"#.into(),
                    block_id: Some("ap-1".into()),
                    risk_reason: None,
                    tainted_triggered: false,
                    approval_binding_hash: None,
                    target_rect: None,
                    allow_app_for_turn: false,
                    target_app_label: None,
                },
            ),
            (
                ItemRole::System,
                ItemContent::ApprovalDecision {
                    request_id: "req-1".into(),
                    tool_name: "write_file".into(),
                    status: ApprovalStatus::Approved,
                    reason: Some("ok".into()),
                },
            ),
            (
                ItemRole::System,
                ItemContent::ErrorNotice {
                    failure_kind: TurnFailureKind::Retryable {
                        retry_after_ms: Some(1000),
                    },
                    message: "rate limited".into(),
                    retryable: true,
                },
            ),
            (
                ItemRole::System,
                ItemContent::SystemNotice {
                    text: "session resumed".into(),
                },
            ),
        ];

        for (idx, (role, content)) in samples.into_iter().enumerate() {
            let item = ConversationItem::from_content(
                format!("i-{idx}"),
                "t1",
                idx as u64,
                role,
                &content,
                None,
                None,
                100 + idx as u64,
            )
            .unwrap();
            assert_eq!(item.kind, content.kind());
            assert_eq!(item.decode_content().unwrap(), content);
        }

        // Backward compatibility: legacy Text & AudioTranscript JSON without `tainted_context`
        // must deserialize cleanly with `tainted_context: false`.
        let legacy_text: ItemContent =
            serde_json::from_str(r#"{"type":"text","markdown":"legacy"}"#).unwrap();
        assert_eq!(
            legacy_text,
            ItemContent::Text {
                markdown: "legacy".into(),
                tainted_context: false,
            }
        );
        let legacy_audio: ItemContent = serde_json::from_str(
            r#"{"type":"audio_transcript","transcript":"hi","duration_ms":300}"#,
        )
        .unwrap();
        assert_eq!(
            legacy_audio,
            ItemContent::AudioTranscript {
                blob_id: None,
                transcript: "hi".into(),
                duration_ms: 300,
                tainted_context: false,
            }
        );

        // Declared kind mismatch must fail decode_content cleanly.
        let mut mismatched = ConversationItem::from_content(
            "bad",
            "t1",
            0,
            ItemRole::Model,
            &ItemContent::Text {
                markdown: "hi".into(),
                tainted_context: false,
            },
            None,
            None,
            100,
        )
        .unwrap();
        mismatched.kind = ItemKind::Thought;
        assert!(matches!(
            mismatched.decode_content(),
            Err(StorageError::Serialization(_))
        ));
    }

    #[test]
    fn project_items_to_blocks_pairs_tool_calls_and_approvals_for_hydration() {
        let items = vec![
            ConversationItem::from_content(
                "u1",
                "t1",
                0,
                ItemRole::User,
                &ItemContent::Text {
                    markdown: "Check status".into(),
                    tainted_context: false,
                },
                None,
                None,
                10,
            )
            .unwrap(),
            ConversationItem::from_content(
                "th1",
                "t1",
                1,
                ItemRole::Model,
                &ItemContent::Thought {
                    text: "Need tool".into(),
                    collapsed: true,
                    duration_ms: Some(50),
                    tainted_context: false,
                },
                None,
                Some("sig-th".into()),
                11,
            )
            .unwrap(),
            ConversationItem::from_content(
                "fc1",
                "t1",
                2,
                ItemRole::Model,
                &ItemContent::FunctionCall {
                    call_id: "c1".into(),
                    name: "status".into(),
                    args_json: "{}".into(),
                    cancel_policy: CancelPolicy::Abortable,
                },
                None,
                Some("sig-fc".into()),
                12,
            )
            .unwrap(),
            ConversationItem::from_content(
                "fr1",
                "t1",
                3,
                ItemRole::Tool,
                &ItemContent::FunctionResponse {
                    call_id: "c1".into(),
                    name: "status".into(),
                    response: serde_json::json!({"healthy": true}),
                    is_error: false,
                    cancelled: false,
                    attachments: Vec::new(),
                    tainted_context: false,
                },
                None,
                None,
                13,
            )
            .unwrap(),
            ConversationItem::from_content(
                "ap1",
                "t1",
                4,
                ItemRole::System,
                &ItemContent::ApprovalRequest {
                    request_id: "req-1".into(),
                    tool_name: "restart".into(),
                    summary: "Restart service".into(),
                    args_json: "{}".into(),
                    block_id: Some("ap-card-1".into()),
                    risk_reason: Some("高危操作确认".into()),
                    tainted_triggered: false,
                    approval_binding_hash: Some("hash-1".into()),
                    target_rect: OverlayRect::new(-120, 40, 200, 30),
                    allow_app_for_turn: false,
                    target_app_label: None,
                },
                None,
                None,
                14,
            )
            .unwrap(),
            ConversationItem::from_content(
                "ad1",
                "t1",
                5,
                ItemRole::System,
                &ItemContent::ApprovalDecision {
                    request_id: "req-1".into(),
                    tool_name: "restart".into(),
                    status: ApprovalStatus::Denied,
                    reason: Some("user_denied".into()),
                },
                None,
                None,
                15,
            )
            .unwrap(),
        ];

        let blocks = project_items_to_blocks(&items);
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].role, BlockRole::User);
        assert_eq!(blocks[0].content, "Check status");
        assert_eq!(blocks[1].kind, BlockKind::Reasoning);
        assert_eq!(blocks[2].kind, BlockKind::ToolCall);
        assert!(blocks[2].completed);
        assert!(matches!(
            blocks[2].meta,
            Some(BlockMeta::ToolCall {
                status: ToolCallStatus::Succeeded,
                result_json: Some(_),
                thought_signature: Some(_),
                ..
            })
        ));
        assert_eq!(blocks[3].block_id, "ap-card-1");
        assert!(blocks[3].completed);
        assert!(matches!(
            blocks[3].meta,
            Some(BlockMeta::Approval {
                status: ApprovalStatus::Denied,
                ..
            })
        ));
    }

    #[test]
    fn settings_store_and_complete_interrupted_turn_default_contract() {
        use std::sync::Mutex;

        struct MockStore {
            settings: Mutex<AppSettings>,
            items: Mutex<Vec<ConversationItem>>,
            last_update: Mutex<Option<(String, TurnStatusUpdate)>>,
        }

        impl SettingsStore for MockStore {
            fn load_settings(&self) -> Result<AppSettings, StorageError> {
                Ok(self.settings.lock().unwrap().clone())
            }
            fn save_settings(&self, settings: &AppSettings) -> Result<(), StorageError> {
                *self.settings.lock().unwrap() = settings.clone();
                Ok(())
            }
        }

        impl ConversationStore for MockStore {
            fn create_conversation(&self, id: &str, title: &str, now_ms: u64) -> Result<ConversationSummary, StorageError> {
                Ok(ConversationSummary {
                    id: id.into(),
                    title: title.into(),
                    archived: false,
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    turn_count: 0,
                    preview_text: None,
                })
            }
            fn list_conversations(&self, _include_archived: bool) -> Result<Vec<ConversationSummary>, StorageError> { Ok(Vec::new()) }
            fn get_conversation(&self, _conversation_id: &str) -> Result<Option<ConversationRecord>, StorageError> { Ok(None) }
            fn rename_conversation(&self, _conversation_id: &str, _title: &str, _now_ms: u64) -> Result<ConversationSummary, StorageError> { Err(StorageError::NotFound(String::new())) }
            fn set_conversation_archived(&self, _conversation_id: &str, _archived: bool, _now_ms: u64) -> Result<ConversationSummary, StorageError> { Err(StorageError::NotFound(String::new())) }
            fn delete_conversation(&self, _conversation_id: &str) -> Result<bool, StorageError> { Ok(false) }
            fn start_turn(&self, _turn: &TurnRecord) -> Result<(), StorageError> { Ok(()) }
            fn update_turn_status(&self, turn_id: &str, update: &TurnStatusUpdate) -> Result<(), StorageError> {
                *self.last_update.lock().unwrap() = Some((turn_id.to_owned(), update.clone()));
                Ok(())
            }
            fn get_turn(&self, _turn_id: &str) -> Result<Option<TurnRecord>, StorageError> { Ok(None) }
            fn list_turns(&self, _conversation_id: &str) -> Result<Vec<TurnRecord>, StorageError> { Ok(Vec::new()) }
            fn append_item(&self, item: &ConversationItem) -> Result<(), StorageError> {
                self.items.lock().unwrap().push(item.clone());
                Ok(())
            }
            fn list_items(&self, _conversation_id: &str) -> Result<Vec<ConversationItem>, StorageError> { Ok(self.items.lock().unwrap().clone()) }
            fn list_turn_items(&self, _turn_id: &str) -> Result<Vec<ConversationItem>, StorageError> { Ok(self.items.lock().unwrap().clone()) }
            fn add_blob_refs(&self, _refs: &[BlobRefRecord]) -> Result<(), StorageError> { Ok(()) }
            fn list_referenced_blob_ids(&self) -> Result<HashSet<String>, StorageError> { Ok(HashSet::new()) }
            fn recover_in_flight_turns(&self, _now_ms: u64) -> Result<CrashRecoveryReport, StorageError> { Ok(CrashRecoveryReport::default()) }
        }

        let store = MockStore {
            settings: Mutex::new(AppSettings::default()),
            items: Mutex::new(Vec::new()),
            last_update: Mutex::new(None),
        };

        let mut updated_settings = store.load_settings().unwrap();
        updated_settings.show_l0_badge = true;
        store.save_settings(&updated_settings).unwrap();
        assert!(store.load_settings().unwrap().show_l0_badge);

        let synth = ConversationItem::from_content(
            "synth-1",
            "t1",
            2,
            ItemRole::Tool,
            &ItemContent::FunctionResponse {
                call_id: "c1".into(),
                name: "lookup".into(),
                response: serde_json::json!({"cancelled": true}),
                is_error: true,
                cancelled: true,
                attachments: Vec::new(),
                tainted_context: false,
            },
            None,
            None,
            500,
        )
        .unwrap();
        let update = TurnStatusUpdate {
            status: TurnStatus::Interrupted,
            finished_at_ms: Some(500),
            interrupted: Some(InterruptedTurnInfo {
                generated: String::new(),
                spoken_until: None,
                reason: InterruptReason::UserBargeIn,
                spoken_text: None,
                spoken_extras: Vec::new(),
            }),
            usage: None,
            failure_kind: None,
            failure_message: None,
        };
        store
            .complete_interrupted_turn("t1", &[synth], &update)
            .unwrap();
        assert_eq!(store.items.lock().unwrap().len(), 1);
        assert_eq!(
            store.last_update.lock().unwrap().as_ref().unwrap().1.status,
            TurnStatus::Interrupted
        );
    }

    #[test]
    fn interrupted_turn_info_and_voice_settings_are_backward_compatible() {
        // Legacy M1 SQLite `interrupted_json` without `spoken_text` or `spoken_extras`.
        let legacy_json = r#"{"generated":"partial answer","spoken_until":7,"reason":"user_barge_in"}"#;
        let parsed: InterruptedTurnInfo = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.generated, "partial answer");
        assert_eq!(parsed.spoken_until, Some(7));
        assert_eq!(parsed.reason, InterruptReason::UserBargeIn);
        assert_eq!(parsed.spoken_text, None);
        assert!(parsed.spoken_extras.is_empty());

        // Extended M2 JSON roundtrip.
        let extended = InterruptedTurnInfo {
            generated: "完整回复".into(),
            spoken_until: Some(6),
            reason: InterruptReason::UserBargeIn,
            spoken_text: Some("完整".into()),
            spoken_extras: vec!["我查一下…".into()],
        };
        let encoded = serde_json::to_string(&extended).unwrap();
        let decoded: InterruptedTurnInfo = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, extended);

        // Legacy M1 AppSettings JSON without `voice` object defaults cleanly.
        let legacy_settings_json = serde_json::json!({
            "provider": ProviderConfig::default(),
            "output_safety_mode": "auto",
            "ptt_binding": PttKeySetting::default(),
            "show_l0_badge": false,
            "quick_ask_shortcut": "mod+shift+k",
            "active_conversation_id": null
        });
        let settings: AppSettings = serde_json::from_value(legacy_settings_json).unwrap();
        assert_eq!(settings.voice, VoiceSettings::default());
        assert_eq!(settings.voice.stt_model, "gemini-transcribe-live-1");
        assert_eq!(settings.voice.tts_model, "gemini-3.8-flash-lite-tts");
        assert_eq!(settings.voice.tts_voice, "Kore");
        assert_eq!(settings.voice.tts_backend, TtsBackendKind::Gemini);
        assert_eq!(settings.voice.follow_up_window_ms, 6_000);
        assert_eq!(settings.voice.first_sentence_min_chars, 12);
        assert_eq!(settings.voice.speech_budget_chars, 120);
        assert!(settings.voice.follow_up_enabled);
        assert!(settings.voice.disable_follow_up_on_bluetooth);
        assert!(settings.voice.ptt_chime_enabled);
        assert!(settings.voice.hotwords_enabled);
        assert!((settings.voice.near_field_rms_ratio - 0.5).abs() < f32::EPSILON);

        for kind in [TtsBackendKind::Gemini, TtsBackendKind::OsNative, TtsBackendKind::Mock] {
            assert_eq!(TtsBackendKind::parse(kind.as_str()), Some(kind));
        }

        // Default settings validate cleanly; out-of-range / non-finite / blank inputs fail
        // strict validation and normalize safely back into valid bounds.
        assert!(VoiceSettings::default().validate().is_ok());

        let broken = VoiceSettings {
            stt_model: "   ".into(),
            tts_model: "".into(),
            tts_voice: "\t".into(),
            input_device_id: Some("   ".into()),
            near_field_rms_ratio: f32::INFINITY,
            follow_up_window_ms: 0,
            first_sentence_min_chars: 0,
            speech_budget_chars: 0,
            ..VoiceSettings::default()
        };
        assert!(broken.validate().is_err());
        let fixed = broken.normalized();
        assert!(fixed.validate().is_ok());
        assert_eq!(fixed.stt_model, DEFAULT_STT_MODEL);
        assert_eq!(fixed.tts_model, DEFAULT_TTS_MODEL);
        assert_eq!(fixed.tts_voice, DEFAULT_TTS_VOICE);
        assert_eq!(fixed.input_device_id, None);
        assert!((fixed.near_field_rms_ratio - DEFAULT_NEAR_FIELD_RMS_RATIO).abs() < f32::EPSILON);
        assert_eq!(fixed.follow_up_window_ms, MIN_FOLLOW_UP_WINDOW_MS);
        assert_eq!(fixed.first_sentence_min_chars, MIN_FIRST_SENTENCE_MIN_CHARS);
        assert_eq!(fixed.speech_budget_chars, MIN_FIRST_SENTENCE_MIN_CHARS);
    }

    #[test]
    fn default_models_use_gemini_3_and_preserve_legacy_settings_compatibility() {
        let defaults = ProviderConfig::default();
        assert_eq!(defaults.primary_model, "gemini-3.8-flash");
        assert_eq!(defaults.lite_model, "gemini-3.5-flash-lite");

        // Legacy settings.json persisting custom or older model identifiers must deserialize untouched.
        let legacy_json = serde_json::json!({
            "provider": {
                "provider_id": "gemini",
                "api_base_url": DEFAULT_GEMINI_API_BASE_URL,
                "primary_model": "gemini-2.5-flash",
                "lite_model": "gemini-2.5-flash-lite",
                "proxy_url": null,
                "force_direct": false,
                "request_timeout_ms": DEFAULT_REQUEST_TIMEOUT_MS
            },
            "output_safety_mode": "auto",
            "ptt_binding": PttKeySetting::default(),
            "show_l0_badge": false,
            "quick_ask_shortcut": DEFAULT_QUICK_ASK_SHORTCUT,
            "active_conversation_id": null
        });
        let legacy: AppSettings = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(legacy.provider.primary_model, "gemini-2.5-flash");
        assert_eq!(legacy.provider.lite_model, "gemini-2.5-flash-lite");
        assert_eq!(legacy.provider.planner_model, None);
        assert_eq!(legacy.provider.vision_model, None);
        assert_eq!(legacy.provider.summarizer_model, None);
        assert_eq!(
            legacy.provider.effective_planner_model(),
            DEFAULT_PLANNER_MODEL
        );
        assert_eq!(
            legacy.provider.effective_model_for_tier(ModelTier::Fast),
            "gemini-2.5-flash"
        );
        assert_eq!(
            legacy.provider.effective_model_for_tier(ModelTier::Pro),
            "gemini-3.1-pro-preview"
        );
        assert_eq!(legacy.provider.effective_vision_model(), "gemini-2.5-flash");
        assert_eq!(legacy.provider.effective_summarizer_model(), "gemini-2.5-flash-lite");
        assert_eq!(legacy.voice.api_base_url, None);
        assert_eq!(legacy.desktop, DesktopSettings::default());
        assert_eq!(legacy.desktop.approval_mode, DesktopApprovalMode::Strict);
        assert_eq!(legacy.desktop.open_app_approval, ApprovalPolicy::Tainted);
        assert_eq!(legacy.desktop.open_url_approval, ApprovalPolicy::Tainted);
        assert_eq!(legacy.desktop.quit_app_approval, ApprovalPolicy::Always);
        assert!(!legacy.desktop.screen_capture_enabled);
        assert!(!legacy.desktop.ax_read_enabled);
        assert!(!legacy.desktop.ui_control_enabled);
        assert_eq!(
            DesktopApprovalMode::Strict.stricter(DesktopApprovalMode::Relaxed),
            DesktopApprovalMode::Strict
        );
        assert_eq!(
            DesktopApprovalMode::Relaxed.stricter(DesktopApprovalMode::Strict),
            DesktopApprovalMode::Strict
        );
        assert_eq!(
            DesktopApprovalMode::Relaxed.stricter(DesktopApprovalMode::Relaxed),
            DesktopApprovalMode::Relaxed
        );
        assert_eq!(
            DesktopApprovalMode::parse("strict"),
            Some(DesktopApprovalMode::Strict)
        );
        assert_eq!(
            DesktopApprovalMode::parse("RELAXED"),
            Some(DesktopApprovalMode::Relaxed)
        );
        assert_eq!(DesktopApprovalMode::parse("autonomous"), None);
        assert_eq!(
            DesktopSettings {
                approval_mode: DesktopApprovalMode::Strict,
                open_app_approval: ApprovalPolicy::Never,
                open_url_approval: ApprovalPolicy::Never,
                quit_app_approval: ApprovalPolicy::Never,
                screen_capture_enabled: false,
                ax_read_enabled: false,
                ui_control_enabled: false,
            }
            .normalized(),
            DesktopSettings::default()
        );
        assert!(DesktopSettings {
            approval_mode: DesktopApprovalMode::Strict,
            open_app_approval: ApprovalPolicy::Never,
            open_url_approval: ApprovalPolicy::Tainted,
            quit_app_approval: ApprovalPolicy::Always,
            screen_capture_enabled: false,
            ax_read_enabled: false,
            ui_control_enabled: false,
        }
        .validate()
        .is_err());
        assert!(DesktopSettings {
            approval_mode: DesktopApprovalMode::Strict,
            open_app_approval: ApprovalPolicy::Tainted,
            open_url_approval: ApprovalPolicy::Tainted,
            quit_app_approval: ApprovalPolicy::Never,
            screen_capture_enabled: false,
            ax_read_enabled: false,
            ui_control_enabled: false,
        }
        .validate()
        .is_err());
        assert!(DesktopSettings {
            approval_mode: DesktopApprovalMode::Relaxed,
            open_app_approval: ApprovalPolicy::Tainted,
            open_url_approval: ApprovalPolicy::Always,
            quit_app_approval: ApprovalPolicy::Tainted,
            screen_capture_enabled: true,
            ax_read_enabled: true,
            ui_control_enabled: true,
        }
        .validate()
        .is_ok());
        assert_eq!(
            legacy.voice.effective_api_base_url(&legacy.provider),
            DEFAULT_GEMINI_API_BASE_URL
        );

        let mut custom_provider = legacy.provider.clone();
        custom_provider.planner_model = Some("gemini-3.8-pro".into());
        custom_provider.vision_model = Some("gemini-3.8-vision".into());
        custom_provider.summarizer_model = Some("gemini-3.5-flash-lite".into());
        assert_eq!(custom_provider.effective_planner_model(), "gemini-3.8-pro");
        assert_eq!(custom_provider.effective_vision_model(), "gemini-3.8-vision");
        assert_eq!(
            custom_provider.effective_summarizer_model(),
            "gemini-3.5-flash-lite"
        );

        let custom_voice = VoiceSettings {
            api_base_url: Some("  https://voice.example.com  ".into()),
            ..VoiceSettings::default()
        };
        assert_eq!(
            custom_voice.effective_api_base_url(&custom_provider),
            "https://voice.example.com"
        );
        let normalized_voice = custom_voice.normalized();
        assert_eq!(
            normalized_voice.api_base_url.as_deref(),
            Some("https://voice.example.com")
        );

        // Legacy SQLite FunctionResponse JSON without `attachments` / `tainted_context` must deserialize cleanly.
        let legacy_fr_json = r#"{"type":"function_response","call_id":"c1","name":"time","response":{"ok":true},"is_error":false,"cancelled":false}"#;
        let legacy_fr: ItemContent = serde_json::from_str(legacy_fr_json).unwrap();
        assert!(matches!(
            legacy_fr,
            ItemContent::FunctionResponse { ref attachments, tainted_context: false, .. } if attachments.is_empty()
        ));
    }

    #[test]
    fn persona_settings_and_memory_record_normalization_and_backward_compat() {
        // Legacy settings.json without `persona` must default cleanly.
        let legacy_json = serde_json::json!({
            "provider": ProviderConfig::default(),
            "output_safety_mode": "auto",
            "ptt_binding": PttKeySetting::default(),
            "show_l0_badge": false,
            "quick_ask_shortcut": DEFAULT_QUICK_ASK_SHORTCUT,
            "active_conversation_id": null
        });
        let loaded: AppSettings = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(loaded.persona, PersonaSettings::default());
        assert_eq!(loaded.persona.companion_name, "Furifuri");
        assert_eq!(loaded.persona.user_nickname, "");
        assert_eq!(loaded.persona.persona_prompt, "");
        assert!(loaded.persona.memory_enabled);
        assert!(loaded.persona.validate().is_ok());

        // Control chars, BiDi spoofing, and excessive lengths normalize cleanly.
        let dirty = PersonaSettings {
            companion_name: "  \u{202E}\u{0007}   ".into(),
            user_nickname: format!("Lo\u{202E}\u{0000} {}", "a".repeat(80)),
            persona_prompt: format!("Line1\r\nLine2\u{202E}\u{001B}\n{}", "b".repeat(2100)),
            memory_enabled: false,
        };
        assert!(dirty.validate().is_err());
        let clean = dirty.normalized();
        assert!(clean.validate().is_ok());
        assert_eq!(clean.companion_name, DEFAULT_COMPANION_NAME);
        assert_eq!(clean.user_nickname.chars().count(), MAX_USER_NICKNAME_CHARS);
        assert!(!crate::contains_bidi_control(&clean.user_nickname));
        assert_eq!(clean.persona_prompt.chars().count(), MAX_PERSONA_PROMPT_CHARS);
        assert!(clean.persona_prompt.starts_with("Line1\nLine2\n"));
        assert!(!crate::contains_bidi_control(&clean.persona_prompt));
        assert!(!clean.memory_enabled);

        // MemoryRecord backward compatibility: missing `tainted` defaults to false.
        let legacy_mem: MemoryRecord = serde_json::from_str(
            r#"{"id":"m1","key":"editor","content":"Neovim","category":"preference","created_at_ms":1,"updated_at_ms":2}"#,
        )
        .unwrap();
        assert!(!legacy_mem.tainted);
        assert_eq!(normalize_memory_key("  Preferred\u{202E}  Editor "), "preferred editor");
    }
}
