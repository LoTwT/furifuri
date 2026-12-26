//! `AgentBridge` native module and complete M1 `Js*` DTO contract for NSH TSX.
//!
//! Wires `AgentBridge` to the live [`crate::agent_host::AgentHost`] (`SqliteConversationStore`,
//! `JsonSettingsStore`, `OsKeyringSecretStore`, unified `BlobStore`, shared 30Hz
//! `UiPatchCoalescer`, and `furifuri-agent` `AgentRuntime`), while preserving 100%
//! backward compatibility with all frozen M1 DTO shapes and method signatures.

use std::cell::RefCell;
use std::sync::Arc;

use furifuri_agent::ConnectivityReport;
use furifuri_core::{
    AppSettings, ApprovalGrantScope, ApprovalPolicy, ApprovalStatus, BackgroundTaskSnapshot,
    BackgroundTaskStatus, BlockMeta, CancelPolicy, ConcurrencyPolicy, ContentPart,
    ConversationSummary, DEFAULT_MEMORY_CATEGORY, DesktopApprovalMode, DesktopSettings,
    ForegroundContext, InputAxis, InputProvenance, InterruptReason, MemoryRecord, ModelTier,
    OutputSafetyMode, OverlayAxis, OverlayHighlightState, OverlayRect, PersonaSettings,
    ProviderConfig, PttKeySetting, RunAxis, SecretStatus, SensitivityLevel, SpeechAxis,
    StateAxesSnapshot, TaskSource, TaskStatus, TaskSummary, ToolCallStatus, TurnFailureKind,
    TurnInput, TurnIntent, VoiceSettings, derive_companion_phase,
};
#[cfg(any(debug_assertions, test))]
use furifuri_core::OverlayHighlightKind;
use nsh_core::prelude::{CallCx, Callback, JsError, JsObject, Registry, Spawned, Stop, module, spawn};

use crate::agent_host::{self, DirtySignal};
use crate::bridge_ui::{JsForegroundContext, JsSessionProjection, JsStreamEvent, JsUiPatchBatch};
use crate::bridge_voice::JsVoiceSettingsView;

pub(crate) fn register(registry: &mut Registry) {
    registry.module::<AgentBridge>();
}

/// Live/async background task snapshot projected inside [`JsSessionProjection`].
#[derive(Debug, Clone, Default, PartialEq, Eq, JsObject)]
pub struct JsBackgroundTaskSnapshot {
    pub task_id: String,
    pub call_id: String,
    pub conversation_id: Option<String>,
    pub label: String,
    pub goal: String,
    pub requires_gui: bool,
    /// `"queued" | "running" | "awaiting_approval" | "completed" | "failed" | "cancelled"`
    pub status: String,
    pub summary: Option<String>,
    pub error: Option<String>,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
}

impl From<BackgroundTaskSnapshot> for JsBackgroundTaskSnapshot {
    fn from(value: BackgroundTaskSnapshot) -> Self {
        Self {
            task_id: value.task_id,
            call_id: value.call_id,
            conversation_id: (!value.conversation_id.is_empty()).then_some(value.conversation_id),
            label: value.label,
            goal: value.goal,
            requires_gui: value.requires_gui,
            status: value.status.as_str().to_owned(),
            summary: value.summary,
            error: value.error,
            started_at_ms: value.started_at_ms,
            finished_at_ms: value.finished_at_ms,
        }
    }
}

impl TryFrom<JsBackgroundTaskSnapshot> for BackgroundTaskSnapshot {
    type Error = JsError;

    fn try_from(value: JsBackgroundTaskSnapshot) -> Result<Self, Self::Error> {
        let status = BackgroundTaskStatus::parse(&value.status).ok_or_else(|| {
            JsError::Type(format!(
                "unknown backgroundTask status `{}`",
                value.status
            ))
        })?;
        Ok(Self {
            task_id: value.task_id,
            call_id: value.call_id,
            conversation_id: value.conversation_id.unwrap_or_default(),
            label: value.label,
            goal: value.goal,
            requires_gui: value.requires_gui,
            status,
            summary: value.summary,
            error: value.error,
            started_at_ms: value.started_at_ms,
            finished_at_ms: value.finished_at_ms,
        })
    }
}

/// Background task summary exposed inside [`JsStateAxesSnapshot`].
#[derive(Debug, Clone, Default, PartialEq, Eq, JsObject)]
pub struct JsTaskSummary {
    pub task_id: String,
    pub conversation_id: Option<String>,
    pub label: String,
    pub progress: Option<u32>,
    /// `"running" | "awaiting_approval" | "completed" | "interrupted" | "failed"`
    pub status: Option<String>,
    pub pending_approval_id: Option<String>,
    pub tainted: Option<bool>,
    /// `"internal" | "external"`
    pub source_kind: Option<String>,
    pub source_agent: Option<String>,
}

impl From<TaskSummary> for JsTaskSummary {
    fn from(value: TaskSummary) -> Self {
        let (source_kind, source_agent) = match value.source {
            TaskSource::Internal => (Some("internal".to_owned()), None),
            TaskSource::External { agent } => (Some("external".to_owned()), Some(agent)),
        };
        let conversation_id = (!value.conversation_id.trim().is_empty())
            .then_some(value.conversation_id);
        Self {
            task_id: value.task_id,
            conversation_id,
            label: value.label,
            progress: value.progress.map(u32::from),
            status: Some(value.status.as_str().to_owned()),
            pending_approval_id: value.pending_approval_id,
            tainted: Some(value.tainted),
            source_kind,
            source_agent,
        }
    }
}

impl From<JsTaskSummary> for TaskSummary {
    fn from(value: JsTaskSummary) -> Self {
        let status = value
            .status
            .as_deref()
            .and_then(TaskStatus::parse)
            .unwrap_or_default();
        let source = match value.source_kind.as_deref() {
            Some("external") => TaskSource::External {
                agent: value.source_agent.unwrap_or_default(),
            },
            _ => TaskSource::Internal,
        };
        Self {
            task_id: value.task_id,
            conversation_id: value.conversation_id.unwrap_or_default(),
            label: value.label,
            progress: value.progress.map(|p| p.min(100) as u8),
            status,
            pending_approval_id: value.pending_approval_id,
            tainted: value.tainted.unwrap_or(false),
            source,
        }
    }
}

/// Flattened, JSON/QuickJS-friendly view of the four orthogonal state axes plus derived phase.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsStateAxesSnapshot {
    /// `"off" | "ptt_listening" | "vad_listening" | "finalizing" | "follow_up"`
    pub input_state: String,
    pub follow_up_expires_at_ms: Option<u64>,
    /// `"idle" | "thinking" | "streaming" | "tool_running" | "awaiting_approval" | "error"`
    pub run_state: String,
    pub running_tool_ids: Vec<String>,
    pub awaiting_approval_id: Option<String>,
    pub error_message: Option<String>,
    /// `"silent" | "synthesizing" | "speaking" | "muted"`
    pub speech_state: String,
    pub speaking_segment_id: Option<String>,
    pub speaking_played_ms: Option<u64>,
    /// `"none" | "capsule_visible" | "quick_ask_open" | "background_tasks" | "attention"`
    pub overlay_state: String,
    pub background_tasks: Vec<JsTaskSummary>,
    pub attention_reason: Option<String>,
    /// Derived [`CompanionPhase`] string (`"idle"`, `"listening"`, `"thinking"`, etc.).
    pub companion_phase: String,
}

impl Default for JsStateAxesSnapshot {
    fn default() -> Self {
        StateAxesSnapshot::default().into()
    }
}

impl From<StateAxesSnapshot> for JsStateAxesSnapshot {
    fn from(axes: StateAxesSnapshot) -> Self {
        let companion_phase = derive_companion_phase(&axes).as_str().to_owned();
        let (input_state, follow_up_expires_at_ms) = match axes.input {
            InputAxis::Off => ("off".to_owned(), None),
            InputAxis::PttListening => ("ptt_listening".to_owned(), None),
            InputAxis::VadListening => ("vad_listening".to_owned(), None),
            InputAxis::Finalizing => ("finalizing".to_owned(), None),
            InputAxis::FollowUp { expires_at_ms } => ("follow_up".to_owned(), Some(expires_at_ms)),
        };
        let (run_state, running_tool_ids, awaiting_approval_id, error_message) = match axes.run {
            RunAxis::Idle => ("idle".to_owned(), Vec::new(), None, None),
            RunAxis::Thinking => ("thinking".to_owned(), Vec::new(), None, None),
            RunAxis::Streaming => ("streaming".to_owned(), Vec::new(), None, None),
            RunAxis::ToolRunning { tool_ids } => ("tool_running".to_owned(), tool_ids, None, None),
            RunAxis::AwaitingApproval { request_id } => {
                ("awaiting_approval".to_owned(), Vec::new(), Some(request_id), None)
            }
            RunAxis::Error { message } => ("error".to_owned(), Vec::new(), None, Some(message)),
        };
        let (speech_state, speaking_segment_id, speaking_played_ms) = match axes.speech {
            SpeechAxis::Silent => ("silent".to_owned(), None, None),
            SpeechAxis::Synthesizing => ("synthesizing".to_owned(), None, None),
            SpeechAxis::Speaking {
                segment_id,
                played_ms,
            } => ("speaking".to_owned(), Some(segment_id), Some(played_ms)),
            SpeechAxis::Muted => ("muted".to_owned(), None, None),
        };
        let (overlay_state, background_tasks, attention_reason) = match axes.overlay {
            OverlayAxis::None => ("none".to_owned(), Vec::new(), None),
            OverlayAxis::CapsuleVisible => ("capsule_visible".to_owned(), Vec::new(), None),
            OverlayAxis::QuickAskOpen => ("quick_ask_open".to_owned(), Vec::new(), None),
            OverlayAxis::BackgroundTasks { tasks } => (
                "background_tasks".to_owned(),
                tasks.into_iter().map(Into::into).collect(),
                None,
            ),
            OverlayAxis::Attention { reason } => ("attention".to_owned(), Vec::new(), Some(reason)),
        };

        Self {
            input_state,
            follow_up_expires_at_ms,
            run_state,
            running_tool_ids,
            awaiting_approval_id,
            error_message,
            speech_state,
            speaking_segment_id,
            speaking_played_ms,
            overlay_state,
            background_tasks,
            attention_reason,
            companion_phase,
        }
    }
}

impl JsStateAxesSnapshot {
    pub(crate) fn into_core(self) -> Result<StateAxesSnapshot, JsError> {
        let input = match self.input_state.as_str() {
            "off" => InputAxis::Off,
            "ptt_listening" => InputAxis::PttListening,
            "vad_listening" => InputAxis::VadListening,
            "finalizing" => InputAxis::Finalizing,
            "follow_up" => InputAxis::FollowUp {
                expires_at_ms: self.follow_up_expires_at_ms.unwrap_or(0),
            },
            other => return Err(JsError::Type(format!("unknown inputState `{other}`"))),
        };
        let run = match self.run_state.as_str() {
            "idle" => RunAxis::Idle,
            "thinking" => RunAxis::Thinking,
            "streaming" => RunAxis::Streaming,
            "tool_running" => RunAxis::ToolRunning {
                tool_ids: self.running_tool_ids,
            },
            "awaiting_approval" => RunAxis::AwaitingApproval {
                request_id: self.awaiting_approval_id.unwrap_or_default(),
            },
            "error" => RunAxis::Error {
                message: self.error_message.unwrap_or_default(),
            },
            other => return Err(JsError::Type(format!("unknown runState `{other}`"))),
        };
        let speech = match self.speech_state.as_str() {
            "silent" => SpeechAxis::Silent,
            "synthesizing" => SpeechAxis::Synthesizing,
            "speaking" => SpeechAxis::Speaking {
                segment_id: self.speaking_segment_id.unwrap_or_default(),
                played_ms: self.speaking_played_ms.unwrap_or(0),
            },
            "muted" => SpeechAxis::Muted,
            other => return Err(JsError::Type(format!("unknown speechState `{other}`"))),
        };
        let overlay = match self.overlay_state.as_str() {
            "none" => OverlayAxis::None,
            "capsule_visible" => OverlayAxis::CapsuleVisible,
            "quick_ask_open" => OverlayAxis::QuickAskOpen,
            "background_tasks" => OverlayAxis::BackgroundTasks {
                tasks: self.background_tasks.into_iter().map(Into::into).collect(),
            },
            "attention" => OverlayAxis::Attention {
                reason: self.attention_reason.unwrap_or_default(),
            },
            other => return Err(JsError::Type(format!("unknown overlayState `{other}`"))),
        };
        Ok(StateAxesSnapshot {
            input,
            run,
            speech,
            overlay,
        })
    }
}

/// Integer screen rectangle in macOS/NSH global logical Point coordinates exposed to TSX.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, JsObject)]
pub struct JsOverlayRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl From<OverlayRect> for JsOverlayRect {
    fn from(value: OverlayRect) -> Self {
        Self {
            x: value.x,
            y: value.y,
            width: value.width,
            height: value.height,
        }
    }
}

impl TryFrom<JsOverlayRect> for OverlayRect {
    type Error = JsError;

    fn try_from(value: JsOverlayRect) -> Result<Self, Self::Error> {
        OverlayRect::new(value.x, value.y, value.width, value.height).ok_or_else(|| {
            JsError::Type(format!(
                "invalid OverlayRect: ({}, {}, {}x{})",
                value.x, value.y, value.width, value.height
            ))
        })
    }
}

/// Active click-through overlay highlight state exposed to TSX (`OverlayWindow`).
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsOverlayHighlight {
    pub token: u64,
    /// `"approval_preview" | "pointer"`
    pub kind: String,
    pub rect: JsOverlayRect,
    pub label: Option<String>,
    pub request_id: Option<String>,
    pub expires_at_ms: Option<u64>,
}

impl From<OverlayHighlightState> for JsOverlayHighlight {
    fn from(value: OverlayHighlightState) -> Self {
        Self {
            token: value.token,
            kind: value.kind.as_str().to_owned(),
            rect: value.rect.into(),
            label: value.label,
            request_id: value.request_id,
            expires_at_ms: value.expires_at_ms,
        }
    }
}

/// Read-only Accessibility (`read_ui`) toggle & three-state OS permission view returned by
/// `AgentBridge.getAccessibilityStatus()` and `AgentBridge.requestAccessibilityPermission()`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsAccessibilityStatusView {
    pub enabled: bool,
    /// `"granted" | "denied" | "unsupported"`
    pub os_permission: String,
    /// `"ready" | "disabled_in_app_settings" | "os_permission_required" | "unsupported"`
    pub status: String,
    pub message: Option<String>,
}

impl From<agent_host::AccessibilityStatusSnapshot> for JsAccessibilityStatusView {
    fn from(value: agent_host::AccessibilityStatusSnapshot) -> Self {
        Self {
            enabled: value.enabled,
            os_permission: value.os_permission.as_str().to_owned(),
            status: value.status,
            message: value.message,
        }
    }
}

/// Structured card metadata attached to a [`crate::bridge_ui::JsBlockSnapshot`].
///
/// Covers `"tool_call"`, `"approval"`, `"image"`, `"reasoning"`, and `"error"` cards.
#[derive(Debug, Clone, Default, PartialEq, Eq, JsObject)]
pub struct JsBlockMeta {
    /// One of `"tool_call"`, `"approval"`, `"image"`, `"reasoning"`, `"error"`.
    pub meta_type: String,
    pub call_id: Option<String>,
    pub request_id: Option<String>,
    pub tool_name: Option<String>,
    pub summary: Option<String>,
    pub args_json: Option<String>,
    pub result_json: Option<String>,
    pub status: Option<String>,
    pub cancel_policy: Option<String>,
    pub is_error: Option<bool>,
    pub thought_signature: Option<String>,
    pub reason: Option<String>,
    pub risk_reason: Option<String>,
    pub tainted_triggered: Option<bool>,
    pub approval_binding_hash: Option<String>,
    pub target_rect: Option<JsOverlayRect>,
    pub allow_app_for_turn: Option<bool>,
    pub target_app_label: Option<String>,
    pub blob_id: Option<String>,
    pub mime: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub byte_len: Option<u64>,
    pub caption: Option<String>,
    pub collapsed: Option<bool>,
    pub duration_ms: Option<u64>,
    pub failure_kind: Option<String>,
    pub retry_after_ms: Option<u64>,
    pub finish_reason: Option<String>,
    pub retryable: Option<bool>,
    pub detail: Option<String>,
}

impl From<BlockMeta> for JsBlockMeta {
    fn from(value: BlockMeta) -> Self {
        match value {
            BlockMeta::ToolCall {
                call_id,
                name,
                args_json,
                result_json,
                status,
                cancel_policy,
                is_error,
                thought_signature,
            } => Self {
                meta_type: "tool_call".to_owned(),
                call_id: Some(call_id),
                tool_name: Some(name),
                args_json: Some(args_json),
                result_json,
                status: Some(status.as_str().to_owned()),
                cancel_policy: Some(cancel_policy.as_str().to_owned()),
                is_error: Some(is_error),
                thought_signature,
                ..Self::default()
            },
            BlockMeta::Approval {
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
            } => Self {
                meta_type: "approval".to_owned(),
                request_id: Some(request_id),
                tool_name: Some(tool_name),
                summary: Some(summary),
                args_json: Some(args_json),
                status: Some(status.as_str().to_owned()),
                reason,
                risk_reason,
                tainted_triggered: Some(tainted_triggered),
                approval_binding_hash,
                target_rect: target_rect.map(Into::into),
                allow_app_for_turn: Some(allow_app_for_turn),
                target_app_label,
                ..Self::default()
            },
            BlockMeta::Image {
                blob_id,
                mime,
                width,
                height,
                byte_len,
                caption,
            } => Self {
                meta_type: "image".to_owned(),
                blob_id: Some(blob_id),
                mime: Some(mime),
                width,
                height,
                byte_len: Some(byte_len),
                caption,
                ..Self::default()
            },
            BlockMeta::Reasoning {
                collapsed,
                thought_signature,
                duration_ms,
            } => Self {
                meta_type: "reasoning".to_owned(),
                collapsed: Some(collapsed),
                thought_signature,
                duration_ms,
                ..Self::default()
            },
            BlockMeta::Error {
                failure_kind,
                retryable,
                detail,
            } => {
                let (retry_after_ms, finish_reason) = match &failure_kind {
                    TurnFailureKind::Retryable { retry_after_ms } => (*retry_after_ms, None),
                    TurnFailureKind::SafetyBlocked { finish_reason } => {
                        (None, Some(finish_reason.clone()))
                    }
                    _ => (None, None),
                };
                Self {
                    meta_type: "error".to_owned(),
                    failure_kind: Some(failure_kind.as_str().to_owned()),
                    retry_after_ms,
                    finish_reason,
                    retryable: Some(retryable),
                    detail,
                    ..Self::default()
                }
            }
        }
    }
}

impl JsBlockMeta {
    pub(crate) fn into_core(self) -> Result<BlockMeta, JsError> {
        match self.meta_type.as_str() {
            "tool_call" => Ok(BlockMeta::ToolCall {
                call_id: self.call_id.unwrap_or_default(),
                name: self.tool_name.unwrap_or_default(),
                args_json: self.args_json.unwrap_or_else(|| "{}".to_owned()),
                result_json: self.result_json,
                status: self
                    .status
                    .as_deref()
                    .and_then(ToolCallStatus::parse)
                    .unwrap_or(ToolCallStatus::Pending),
                cancel_policy: self
                    .cancel_policy
                    .as_deref()
                    .and_then(CancelPolicy::parse)
                    .unwrap_or(CancelPolicy::Abortable),
                is_error: self.is_error.unwrap_or(false),
                thought_signature: self.thought_signature,
            }),
            "approval" => Ok(BlockMeta::Approval {
                request_id: self.request_id.unwrap_or_default(),
                tool_name: self.tool_name.unwrap_or_default(),
                summary: self.summary.unwrap_or_default(),
                args_json: self.args_json.unwrap_or_else(|| "{}".to_owned()),
                status: self
                    .status
                    .as_deref()
                    .and_then(ApprovalStatus::parse)
                    .unwrap_or(ApprovalStatus::Pending),
                reason: self.reason,
                risk_reason: self.risk_reason,
                tainted_triggered: self.tainted_triggered.unwrap_or(false),
                approval_binding_hash: self.approval_binding_hash,
                target_rect: self
                    .target_rect
                    .map(OverlayRect::try_from)
                    .transpose()?,
                allow_app_for_turn: self.allow_app_for_turn.unwrap_or(false),
                target_app_label: self.target_app_label,
            }),
            "image" => Ok(BlockMeta::Image {
                blob_id: self.blob_id.unwrap_or_default(),
                mime: self
                    .mime
                    .unwrap_or_else(|| "application/octet-stream".to_owned()),
                width: self.width,
                height: self.height,
                byte_len: self.byte_len.unwrap_or(0),
                caption: self.caption,
            }),
            "reasoning" => Ok(BlockMeta::Reasoning {
                collapsed: self.collapsed.unwrap_or(true),
                thought_signature: self.thought_signature,
                duration_ms: self.duration_ms,
            }),
            "error" => {
                let failure_kind = match self.failure_kind.as_deref() {
                    Some("retryable") => TurnFailureKind::Retryable {
                        retry_after_ms: self.retry_after_ms,
                    },
                    Some("safety_blocked") => TurnFailureKind::SafetyBlocked {
                        finish_reason: self.finish_reason.unwrap_or_else(|| "SAFETY".to_owned()),
                    },
                    Some("malformed_function_call") => TurnFailureKind::MalformedFunctionCall,
                    Some("empty_candidate") => TurnFailureKind::EmptyCandidate,
                    Some("auth_error") => TurnFailureKind::AuthError,
                    Some("network_error") => TurnFailureKind::NetworkError,
                    Some("cancelled") => TurnFailureKind::Cancelled,
                    _ => TurnFailureKind::Internal,
                };
                Ok(BlockMeta::Error {
                    retryable: self.retryable.unwrap_or_else(|| failure_kind.is_retryable()),
                    failure_kind,
                    detail: self.detail,
                })
            }
            other => Err(JsError::Type(format!("unknown block metaType `{other}`"))),
        }
    }
}

/// Conversation list entry exposed to TSX.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsConversationSummary {
    pub id: String,
    pub title: String,
    pub archived: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub turn_count: u64,
    pub preview_text: Option<String>,
}

impl From<ConversationSummary> for JsConversationSummary {
    fn from(value: ConversationSummary) -> Self {
        Self {
            id: value.id,
            title: value.title,
            archived: value.archived,
            created_at_ms: value.created_at_ms,
            updated_at_ms: value.updated_at_ms,
            turn_count: value.turn_count,
            preview_text: value.preview_text,
        }
    }
}

/// Serializable PTT key binding exposed inside [`JsSettingsView`].
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsPttKeySetting {
    pub kind: String,
    pub modifier: Option<String>,
    pub modifiers: Vec<String>,
    pub key: Option<String>,
}

impl From<PttKeySetting> for JsPttKeySetting {
    fn from(value: PttKeySetting) -> Self {
        Self {
            kind: value.kind,
            modifier: value.modifier,
            modifiers: value.modifiers,
            key: value.key,
        }
    }
}

impl TryFrom<JsPttKeySetting> for PttKeySetting {
    type Error = JsError;

    fn try_from(value: JsPttKeySetting) -> Result<Self, Self::Error> {
        let raw = Self {
            kind: value.kind.trim().to_owned(),
            modifier: value
                .modifier
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty()),
            modifiers: value
                .modifiers
                .into_iter()
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty())
                .collect(),
            key: value
                .key
                .map(|k| k.trim().to_owned())
                .filter(|k| !k.is_empty()),
        };
        let parsed = crate::bridge_ptt::parse_ptt_key_setting(&raw)
            .map_err(|err| JsError::Type(err.to_string()))?;
        match parsed {
            furifuri_ptt::PttBinding::SingleModifier(m) => Ok(Self {
                kind: "single_modifier".to_owned(),
                modifier: Some(m.as_id().to_owned()),
                modifiers: Vec::new(),
                key: None,
            }),
            furifuri_ptt::PttBinding::Combo { modifiers, key } => Ok(Self {
                kind: "combo".to_owned(),
                modifier: None,
                modifiers: modifiers
                    .to_strings()
                    .into_iter()
                    .map(ToOwned::to_owned)
                    .collect(),
                key: Some(key.display_label().to_owned()),
            }),
        }
    }
}

/// Provider network and model configuration exposed inside [`JsSettingsView`].
/// Never contains plaintext API keys.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsProviderConfigView {
    pub provider_id: String,
    pub api_base_url: String,
    pub primary_model: String,
    pub lite_model: String,
    pub proxy_url: Option<String>,
    pub force_direct: bool,
    pub request_timeout_ms: u64,
    pub planner_model: Option<String>,
    pub vision_model: Option<String>,
    pub summarizer_model: Option<String>,
}

impl From<ProviderConfig> for JsProviderConfigView {
    fn from(value: ProviderConfig) -> Self {
        Self {
            provider_id: value.provider_id,
            api_base_url: value.api_base_url,
            primary_model: value.primary_model,
            lite_model: value.lite_model,
            proxy_url: value.proxy_url,
            force_direct: value.force_direct,
            request_timeout_ms: value.request_timeout_ms,
            planner_model: value.planner_model,
            vision_model: value.vision_model,
            summarizer_model: value.summarizer_model,
        }
    }
}

impl From<JsProviderConfigView> for ProviderConfig {
    fn from(value: JsProviderConfigView) -> Self {
        let trim_opt = |opt: Option<String>| {
            opt.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            })
        };
        Self {
            provider_id: value.provider_id,
            api_base_url: value.api_base_url,
            primary_model: value.primary_model,
            lite_model: value.lite_model,
            proxy_url: value.proxy_url,
            force_direct: value.force_direct,
            request_timeout_ms: value.request_timeout_ms,
            planner_model: trim_opt(value.planner_model),
            vision_model: trim_opt(value.vision_model),
            summarizer_model: trim_opt(value.summarizer_model),
        }
    }
}

/// Desktop action approval policy & screen capture / Accessibility privacy settings exposed inside [`JsSettingsView`].
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsDesktopSettingsView {
    /// Global desktop confirmation tier (`"strict" | "relaxed"`, defaults to `"strict"`).
    pub approval_mode: Option<String>,
    /// `"tainted" | "always"` (legacy field retained for JSON/DTO backward compatibility).
    pub open_app_approval: String,
    /// `"tainted" | "always"` (`"always"` enforces explicit confirmation for all external URLs).
    pub open_url_approval: String,
    /// `"always" | "tainted"` (legacy field retained for JSON compatibility; ignored at runtime).
    pub quit_app_approval: Option<String>,
    /// Opt-in on-demand screen capture master toggle (defaults to `false`).
    pub screen_capture_enabled: Option<bool>,
    /// Opt-in read-only Accessibility (`read_ui`) master toggle (defaults to `false`).
    pub ax_read_enabled: Option<bool>,
    /// Opt-in controlled UI automation (`focus_and_type` / `press_element` / `submit_element` / `run_ui_sequence`) master toggle (defaults to `false`).
    pub ui_control_enabled: Option<bool>,
}

impl From<DesktopSettings> for JsDesktopSettingsView {
    fn from(value: DesktopSettings) -> Self {
        let normalized = value.normalized();
        Self {
            approval_mode: Some(normalized.approval_mode.as_str().to_owned()),
            open_app_approval: normalized.open_app_approval.as_str().to_owned(),
            open_url_approval: normalized.open_url_approval.as_str().to_owned(),
            quit_app_approval: Some(normalized.quit_app_approval.as_str().to_owned()),
            screen_capture_enabled: Some(normalized.screen_capture_enabled),
            ax_read_enabled: Some(normalized.ax_read_enabled),
            ui_control_enabled: Some(normalized.ui_control_enabled),
        }
    }
}

impl TryFrom<JsDesktopSettingsView> for DesktopSettings {
    type Error = JsError;

    fn try_from(value: JsDesktopSettingsView) -> Result<Self, Self::Error> {
        let parse_desktop_policy = |field: &str, raw: &str| -> Result<ApprovalPolicy, JsError> {
            match ApprovalPolicy::parse(raw.trim()) {
                Some(ApprovalPolicy::Tainted) => Ok(ApprovalPolicy::Tainted),
                Some(ApprovalPolicy::Always) => Ok(ApprovalPolicy::Always),
                Some(ApprovalPolicy::Never) => Err(JsError::Type(format!(
                    "{field} cannot be `never`; use `tainted` or `always`"
                ))),
                None => Err(JsError::Type(format!("unknown {field} `{raw}`"))),
            }
        };
        let approval_mode = match value.approval_mode.as_deref() {
            Some(raw) => DesktopApprovalMode::parse(raw.trim()).ok_or_else(|| {
                JsError::Type(format!(
                    "unknown approvalMode `{raw}`; use `strict` or `relaxed`"
                ))
            })?,
            None => DesktopApprovalMode::Strict,
        };
        let quit_app_approval = match value.quit_app_approval.as_deref() {
            Some(raw) => parse_desktop_policy("quitAppApproval", raw)?,
            None => ApprovalPolicy::Always,
        };
        let settings = Self {
            approval_mode,
            open_app_approval: parse_desktop_policy("openAppApproval", &value.open_app_approval)?,
            open_url_approval: parse_desktop_policy("openUrlApproval", &value.open_url_approval)?,
            quit_app_approval,
            screen_capture_enabled: value.screen_capture_enabled.unwrap_or(false),
            ax_read_enabled: value.ax_read_enabled.unwrap_or(false),
            ui_control_enabled: value.ui_control_enabled.unwrap_or(false),
        };
        settings.validate().map_err(JsError::Type)?;
        Ok(settings)
    }
}

/// Lightweight persona & long-term memory preferences exposed inside [`JsSettingsView`].
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsPersonaSettingsView {
    pub companion_name: String,
    pub user_nickname: String,
    pub persona_prompt: String,
    pub memory_enabled: bool,
}

impl From<PersonaSettings> for JsPersonaSettingsView {
    fn from(value: PersonaSettings) -> Self {
        let normalized = value.normalized();
        Self {
            companion_name: normalized.companion_name,
            user_nickname: normalized.user_nickname,
            persona_prompt: normalized.persona_prompt,
            memory_enabled: normalized.memory_enabled,
        }
    }
}

impl From<JsPersonaSettingsView> for PersonaSettings {
    fn from(value: JsPersonaSettingsView) -> Self {
        Self {
            companion_name: value.companion_name,
            user_nickname: value.user_nickname,
            persona_prompt: value.persona_prompt,
            memory_enabled: value.memory_enabled,
        }
        .normalized()
    }
}

/// Persisted long-term memory record exposed to TSX (`AgentBridge.listMemories` / `upsertMemory` / `updateMemory`).
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsMemoryRecord {
    pub id: String,
    pub key: String,
    pub content: String,
    pub category: String,
    pub tainted: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl From<MemoryRecord> for JsMemoryRecord {
    fn from(value: MemoryRecord) -> Self {
        Self {
            id: value.id,
            key: value.key,
            content: value.content,
            category: value.category,
            tainted: value.tainted,
            created_at_ms: value.created_at_ms,
            updated_at_ms: value.updated_at_ms,
        }
    }
}

/// Input payload for `AgentBridge.upsertMemory(...)`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsUpsertMemoryInput {
    pub key: String,
    pub content: String,
    pub category: Option<String>,
    pub tainted: Option<bool>,
}

/// Input payload for `AgentBridge.updateMemory(...)`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsUpdateMemoryInput {
    pub id: String,
    pub key: String,
    pub content: String,
    pub category: Option<String>,
    pub tainted: Option<bool>,
}

/// Non-secret user settings view exchanged with TSX (`AgentBridge.getSettings` / `saveSettings`).
///
/// `voice`, `desktop`, and `persona` are `Option` so existing TSX callers omitting them remain
/// 100% compatible and preserve persisted settings cleanly.
#[derive(Debug, Clone, PartialEq, JsObject)]
pub struct JsSettingsView {
    pub provider: JsProviderConfigView,
    /// `"auto" | "silent" | "voice_first"`
    pub output_safety_mode: String,
    pub ptt_binding: JsPttKeySetting,
    pub show_l0_badge: bool,
    pub quick_ask_shortcut: String,
    pub active_conversation_id: Option<String>,
    pub voice: Option<JsVoiceSettingsView>,
    pub desktop: Option<JsDesktopSettingsView>,
    pub persona: Option<JsPersonaSettingsView>,
}

impl From<AppSettings> for JsSettingsView {
    fn from(value: AppSettings) -> Self {
        Self {
            provider: value.provider.into(),
            output_safety_mode: value.output_safety_mode.as_str().to_owned(),
            ptt_binding: value.ptt_binding.into(),
            show_l0_badge: value.show_l0_badge,
            quick_ask_shortcut: value.quick_ask_shortcut,
            active_conversation_id: value.active_conversation_id,
            voice: Some(value.voice.into()),
            desktop: Some(value.desktop.into()),
            persona: Some(value.persona.into()),
        }
    }
}

impl TryFrom<JsSettingsView> for AppSettings {
    type Error = JsError;

    fn try_from(value: JsSettingsView) -> Result<Self, Self::Error> {
        let output_safety_mode = OutputSafetyMode::parse(&value.output_safety_mode).ok_or_else(
            || {
                JsError::Type(format!(
                    "unknown outputSafetyMode `{}`",
                    value.output_safety_mode
                ))
            },
        )?;
        let ptt_binding = PttKeySetting::try_from(value.ptt_binding)?;
        let voice = match value.voice {
            Some(v) => VoiceSettings::try_from(v)?,
            None => VoiceSettings::default(),
        };
        let desktop = match value.desktop {
            Some(d) => DesktopSettings::try_from(d)?,
            None => DesktopSettings::default(),
        };
        let persona = match value.persona {
            Some(p) => PersonaSettings::from(p),
            None => PersonaSettings::default(),
        };
        Ok(Self {
            provider: value.provider.into(),
            output_safety_mode,
            ptt_binding,
            show_l0_badge: value.show_l0_badge,
            quick_ask_shortcut: value.quick_ask_shortcut,
            active_conversation_id: value.active_conversation_id,
            voice,
            desktop,
            persona,
        })
    }
}

/// Masked secret status exposed to TSX. Intentionally contains NO plaintext secret field.
#[derive(Debug, Clone, Default, PartialEq, Eq, JsObject)]
pub struct JsSecretStatusView {
    pub has_key: bool,
    /// `"none" | "keychain" | "env_var" | "memory"`
    pub source: String,
    /// Safe masked hint such as `"AIza...9xQp"`, never plaintext.
    pub masked_hint: Option<String>,
}

impl From<SecretStatus> for JsSecretStatusView {
    fn from(value: SecretStatus) -> Self {
        Self {
            has_key: value.has_key,
            source: value.source.as_str().to_owned(),
            masked_hint: value.masked_hint,
        }
    }
}

/// Multimodal attachment part passed inside [`JsSendTurnInput`].
#[derive(Debug, Clone, Default, PartialEq, Eq, JsObject)]
pub struct JsAttachmentPartInput {
    /// `"image_blob" | "file_blob" | "audio_transcript" | "context_ref"`
    pub kind: String,
    pub blob_id: Option<String>,
    pub mime: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub byte_len: Option<u64>,
    pub file_name: Option<String>,
    pub transcript: Option<String>,
    pub duration_ms: Option<u64>,
    pub label: Option<String>,
}

/// Input payload for `AgentBridge.sendTurn(...)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, JsObject)]
pub struct JsSendTurnInput {
    pub conversation_id: Option<String>,
    pub text: String,
    pub attachments: Option<Vec<JsAttachmentPartInput>>,
    /// `"user_typed" | "user_voice" | "user_paste" | "user_file_drop" | "quick_ask"`
    pub provenance: Option<String>,
    /// `"interrupt" | "queue" | "background"`
    pub concurrency_policy: Option<String>,
    pub foreground: Option<JsForegroundContext>,
}

/// Immediate acknowledgement returned by `AgentBridge.sendTurn(...)`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsSendTurnAck {
    pub conversation_id: String,
    pub turn_id: String,
    pub epoch: u64,
    pub accepted: bool,
}

/// Optional parameters for `AgentBridge.interruptTurn(...)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, JsObject)]
pub struct JsInterruptTurnInput {
    pub conversation_id: Option<String>,
    pub turn_id: Option<String>,
    /// `"user_barge_in" | "user_cancel" | "app_quit" | "superseded"`
    pub reason: Option<String>,
}

/// Transactional closure summary returned by `AgentBridge.interruptTurn(...)`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsInterruptTurnResult {
    pub interrupted: bool,
    pub turn_id: Option<String>,
    pub synthetic_tool_results: u32,
    pub closed_approvals: u32,
}

/// Summary returned by `AgentBridge.emergencyStop()`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsEmergencyStopResult {
    pub stopped_turns: u32,
    pub stopped_background_tasks: u32,
    pub stopped_speech: bool,
}

/// User decision submitted to `AgentBridge.resolveApproval(...)`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsApprovalDecisionInput {
    pub request_id: String,
    pub approved: bool,
    pub reason: Option<String>,
    /// Optional grant scope: `"once"` (default) or `"app_for_turn"`.
    pub scope: Option<String>,
}

/// Result returned by `AgentBridge.resolveApproval(...)`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsApprovalDecisionResult {
    pub request_id: String,
    /// `"approved" | "denied"`
    pub status: String,
    pub applied: bool,
}

/// Diagnostic probe result returned by `AgentBridge.testConnectivity(...)`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsConnectivityResult {
    pub ok: bool,
    pub provider_id: String,
    pub model: String,
    pub latency_ms: u64,
    pub endpoint: String,
    pub used_proxy: bool,
    pub error_kind: Option<String>,
    pub message: String,
}

impl From<ConnectivityReport> for JsConnectivityResult {
    fn from(value: ConnectivityReport) -> Self {
        Self {
            ok: value.ok,
            provider_id: value.provider_id,
            model: value.model,
            latency_ms: value.latency_ms,
            endpoint: value.endpoint,
            used_proxy: value.used_proxy,
            error_kind: value.error_kind.map(|k| k.as_str().to_owned()),
            message: value.message,
        }
    }
}

/// Read-only screen capture permission and privacy master-toggle status returned by
/// `AgentBridge.getScreenCaptureStatus()` and `AgentBridge.requestScreenCapturePermission()`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsScreenCaptureStatusView {
    /// `"granted" | "denied" | "unsupported"`
    pub permission_status: String,
    pub enabled: bool,
    pub supported: bool,
    pub last_captured_at_ms: Option<u64>,
    pub last_capture_summary: Option<String>,
}

impl From<agent_host::ScreenCaptureStatusSnapshot> for JsScreenCaptureStatusView {
    fn from(value: agent_host::ScreenCaptureStatusSnapshot) -> Self {
        Self {
            permission_status: value.permission.as_str().to_owned(),
            enabled: value.enabled,
            supported: value.supported,
            last_captured_at_ms: value.last_captured_at_ms,
            last_capture_summary: value.last_capture_summary,
        }
    }
}

/// Lightweight content-addressed screenshot result returned by
/// `AgentBridge.captureScreenForComposer()`. Intentionally contains NO Base64 payload.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsComposerScreenCaptureResult {
    pub ok: bool,
    /// `"ok" | "os_permission_required" | "unsupported" | "error"`
    pub status: String,
    pub message: Option<String>,
    pub blob_id: Option<String>,
    pub mime: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub byte_len: Option<u64>,
    pub file_url: Option<String>,
    pub display_id: Option<u32>,
    pub captured_at_ms: Option<u64>,
}

impl From<agent_host::ComposerScreenCaptureOutcome> for JsComposerScreenCaptureResult {
    fn from(value: agent_host::ComposerScreenCaptureOutcome) -> Self {
        Self {
            ok: value.ok,
            status: value.status,
            message: value.message,
            blob_id: value.blob_id,
            mime: value.mime,
            width: value.width,
            height: value.height,
            byte_len: value.byte_len,
            file_url: value.file_url,
            display_id: value.display_id,
            captured_at_ms: value.captured_at_ms,
        }
    }
}

#[derive(Default)]
struct PatchSubscribers {
    next_id: u64,
    listeners: Vec<(u64, Callback<JsUiPatchBatch>)>,
    signal: Option<Arc<DirtySignal>>,
    pump_task: Option<Spawned<()>>,
}

#[derive(Default)]
struct OverlaySubscribers {
    next_id: u64,
    listeners: Vec<(u64, Callback<Option<JsOverlayHighlight>>)>,
    signal: Option<Arc<DirtySignal>>,
    pump_task: Option<Spawned<()>>,
}

thread_local! {
    static PATCH_SUBSCRIBERS: RefCell<PatchSubscribers> = RefCell::new(PatchSubscribers::default());
    static OVERLAY_SUBSCRIBERS: RefCell<OverlaySubscribers> = RefCell::new(OverlaySubscribers::default());
}

fn prepare_overlay_signal_if_needed(state: &mut OverlaySubscribers) -> Option<Arc<DirtySignal>> {
    if state.signal.as_ref().is_some_and(|s| !s.is_closed()) {
        return None;
    }
    if let Some(stale_task) = state.pump_task.take() {
        stale_task.cancel();
    }
    let signal = Arc::new(DirtySignal::new());
    agent_host::install_overlay_signal(Arc::clone(&signal));
    if agent_host::current_global_overlay_highlight().is_some() {
        signal.notify();
    }
    state.signal = Some(Arc::clone(&signal));
    Some(signal)
}

fn ensure_overlay_pump_started(cx: CallCx<'_>) {
    let signal_to_pump = OVERLAY_SUBSCRIBERS.with(|cell| {
        let mut state = cell.borrow_mut();
        prepare_overlay_signal_if_needed(&mut state)
    });

    if let Some(signal) = signal_to_pump {
        cx.start(async move {
            let sig_for_loop = Arc::clone(&signal);
            let task = spawn(async move {
                while sig_for_loop.wait().await {
                    let current = agent_host::current_global_overlay_highlight()
                        .map(JsOverlayHighlight::from);
                    OVERLAY_SUBSCRIBERS.with(|cell| {
                        let callbacks: Vec<Callback<Option<JsOverlayHighlight>>> = cell
                            .borrow()
                            .listeners
                            .iter()
                            .map(|(_, cb)| cb.clone())
                            .collect();
                        for cb in callbacks {
                            cb.post(current.clone());
                        }
                    });
                }
                OVERLAY_SUBSCRIBERS.with(|cell| {
                    let mut state = cell.borrow_mut();
                    if state
                        .signal
                        .as_ref()
                        .is_some_and(|s| Arc::ptr_eq(s, &sig_for_loop))
                    {
                        state.signal = None;
                        state.pump_task = None;
                    }
                });
            });

            OVERLAY_SUBSCRIBERS.with(|cell| {
                let mut state = cell.borrow_mut();
                if state.listeners.is_empty()
                    || !state.signal.as_ref().is_some_and(|s| Arc::ptr_eq(s, &signal))
                {
                    signal.close();
                    task.cancel();
                } else {
                    state.pump_task = Some(task);
                }
            });
        });
    }
}

fn remove_overlay_subscriber(id: u64) {
    let cleanup = OVERLAY_SUBSCRIBERS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.listeners.retain(|(existing, _)| *existing != id);
        if state.listeners.is_empty() {
            let signal = state.signal.take();
            let task = state.pump_task.take();
            Some((signal, task))
        } else {
            None
        }
    });

    if let Some((signal, task)) = cleanup {
        if let Some(sig) = signal {
            agent_host::clear_overlay_signal_if_matches(&sig);
            sig.close();
        }
        if let Some(task) = task {
            task.cancel();
        }
    }
}

fn teardown_overlay_subscribers() {
    let (signal, task) = OVERLAY_SUBSCRIBERS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.listeners.clear();
        (state.signal.take(), state.pump_task.take())
    });
    if let Some(sig) = signal {
        agent_host::clear_overlay_signal_if_matches(&sig);
        sig.close();
    }
    if let Some(task) = task {
        task.cancel();
    }
}

fn prepare_patch_signal_if_needed(state: &mut PatchSubscribers) -> Option<Arc<DirtySignal>> {
    if state.signal.as_ref().is_some_and(|s| !s.is_closed()) {
        return None;
    }
    if let Some(stale_task) = state.pump_task.take() {
        stale_task.cancel();
    }
    let signal = Arc::new(DirtySignal::new());
    agent_host::install_patch_signal(Arc::clone(&signal));
    if agent_host::shared_coalescer()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .pending_op_count()
        > 0
    {
        signal.notify();
    }
    state.signal = Some(Arc::clone(&signal));
    Some(signal)
}

fn ensure_patch_pump_started(cx: CallCx<'_>) {
    let signal_to_pump = PATCH_SUBSCRIBERS.with(|cell| {
        let mut state = cell.borrow_mut();
        prepare_patch_signal_if_needed(&mut state)
    });

    if let Some(signal) = signal_to_pump {
        // `cx.start` completes immediately after spawning the engine-thread delivery task so
        // `Core::async_calls_pending()` stays false and headless `nsh test` remains idle.
        cx.start(async move {
            let sig_for_loop = Arc::clone(&signal);
            let task = spawn(async move {
                while sig_for_loop.wait().await {
                    let batch = {
                        let coalescer = agent_host::shared_coalescer();
                        let mut guard = coalescer.lock().unwrap_or_else(|p| p.into_inner());
                        guard
                            .flush(agent_host::now_unix_ms())
                            .map(JsUiPatchBatch::from)
                    };
                    if let Some(batch) = batch {
                        PATCH_SUBSCRIBERS.with(|cell| {
                            let callbacks: Vec<Callback<JsUiPatchBatch>> = cell
                                .borrow()
                                .listeners
                                .iter()
                                .map(|(_, cb)| cb.clone())
                                .collect();
                            for cb in callbacks {
                                cb.post(batch.clone());
                            }
                        });
                    }
                }
                // Clear thread-local pump state if this task exited after a cross-thread close
                // (e.g. `shutdown()` or `resetTestRuntime()` invoked from another thread).
                PATCH_SUBSCRIBERS.with(|cell| {
                    let mut state = cell.borrow_mut();
                    if state
                        .signal
                        .as_ref()
                        .is_some_and(|s| Arc::ptr_eq(s, &sig_for_loop))
                    {
                        state.signal = None;
                        state.pump_task = None;
                    }
                });
            });

            PATCH_SUBSCRIBERS.with(|cell| {
                let mut state = cell.borrow_mut();
                if state.listeners.is_empty()
                    || !state.signal.as_ref().is_some_and(|s| Arc::ptr_eq(s, &signal))
                {
                    signal.close();
                    task.cancel();
                } else {
                    state.pump_task = Some(task);
                }
            });
        });
    }
}

fn remove_patch_subscriber(id: u64) {
    let cleanup = PATCH_SUBSCRIBERS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.listeners.retain(|(existing, _)| *existing != id);
        if state.listeners.is_empty() {
            let signal = state.signal.take();
            let task = state.pump_task.take();
            Some((signal, task))
        } else {
            None
        }
    });

    if let Some((signal, task)) = cleanup {
        if let Some(sig) = signal {
            agent_host::clear_patch_signal_if_matches(&sig);
            sig.close();
        }
        if let Some(task) = task {
            task.cancel();
        }
    }
}

fn teardown_patch_subscribers() {
    let (signal, task) = PATCH_SUBSCRIBERS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.listeners.clear();
        (state.signal.take(), state.pump_task.take())
    });
    if let Some(sig) = signal {
        agent_host::clear_patch_signal_if_matches(&sig);
        sig.close();
    }
    if let Some(task) = task {
        task.cancel();
    }
}

fn build_turn_input(
    input: JsSendTurnInput,
    blobs: &furifuri_core::BlobStore,
) -> Result<(Option<String>, TurnInput), JsError> {
    let has_attachments = input
        .attachments
        .as_ref()
        .is_some_and(|list| !list.is_empty());
    if input.text.trim().is_empty() && !has_attachments {
        return Err(JsError::Type(
            "turn input requires non-empty text or at least one attachment".to_owned(),
        ));
    }

    let provenance = match input.provenance.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => InputProvenance::parse(raw)
            .ok_or_else(|| JsError::Type(format!("unknown provenance `{raw}`")))?,
        None => InputProvenance::UserTyped,
    };

    let concurrency_policy = match input
        .concurrency_policy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => ConcurrencyPolicy::parse(raw)
            .ok_or_else(|| JsError::Type(format!("unknown concurrencyPolicy `{raw}`")))?,
        None => ConcurrencyPolicy::Interrupt,
    };

    let mut parts = Vec::new();
    if !input.text.trim().is_empty() {
        parts.push(ContentPart::Text {
            markdown: input.text,
        });
    }

    for att in input.attachments.unwrap_or_default() {
        match att.kind.as_str() {
            "image_blob" => {
                let blob_id = att
                    .blob_id
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| JsError::Type("image_blob attachment requires blobId".into()))?;
                let record = blobs
                    .get(&blob_id)
                    .ok_or_else(|| JsError::Error(format!("image blob not found: {blob_id}")))?;
                let mime = att
                    .mime
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(record.mime);
                let byte_len = att
                    .byte_len
                    .filter(|&n| n > 0)
                    .unwrap_or(record.byte_len);
                parts.push(ContentPart::ImageBlob {
                    blob_id,
                    mime,
                    width: att.width.or(record.width),
                    height: att.height.or(record.height),
                    byte_len,
                });
            }
            "file_blob" => {
                let blob_id = att
                    .blob_id
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| JsError::Type("file_blob attachment requires blobId".into()))?;
                let record = blobs
                    .get(&blob_id)
                    .ok_or_else(|| JsError::Error(format!("file blob not found: {blob_id}")))?;
                let file_name = att
                    .file_name
                    .or(att.label)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        record
                            .path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .map(ToOwned::to_owned)
                    })
                    .unwrap_or_else(|| blob_id.clone());
                let mime = att
                    .mime
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(record.mime);
                let byte_len = att
                    .byte_len
                    .filter(|&n| n > 0)
                    .unwrap_or(record.byte_len);
                parts.push(ContentPart::FileBlob {
                    blob_id,
                    file_name,
                    mime,
                    byte_len,
                });
            }
            "audio_transcript" => {
                let transcript = att
                    .transcript
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        JsError::Type("audio_transcript attachment requires transcript".into())
                    })?;
                parts.push(ContentPart::AudioTranscript {
                    blob_id: att.blob_id.filter(|s| !s.trim().is_empty()),
                    transcript,
                    duration_ms: att.duration_ms.unwrap_or(0),
                });
            }
            "context_ref" => {
                let label = att
                    .label
                    .or(att.file_name)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "context".to_owned());
                parts.push(ContentPart::ContextRef {
                    kind: "context".to_owned(),
                    target_id: att.blob_id.unwrap_or_default(),
                    label,
                    span: None,
                });
            }
            other => {
                return Err(JsError::Type(format!(
                    "unknown attachment kind `{other}`"
                )));
            }
        }
    }

    let foreground = input.foreground.and_then(|fg| {
        let bundle_id = fg.bundle_id.and_then(|b| {
            let trimmed = b.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        if fg.app_name.is_empty()
            && fg.window_title.is_empty()
            && fg.handle_token.is_empty()
            && bundle_id.is_none()
        {
            None
        } else {
            Some(ForegroundContext {
                app_name: fg.app_name,
                window_title: fg.window_title,
                handle_token: fg.handle_token,
                bundle_id,
                window_id: fg.window_id,
                window_frame: None,
            })
        }
    });

    let turn_input = TurnInput {
        intent: TurnIntent::NewTurn,
        concurrency_policy,
        parts,
        provenance,
        sensitivity: SensitivityLevel::Normal,
        foreground,
        client_turn_id: None,
    };

    Ok((input.conversation_id, turn_input))
}

/// Native bridge exposing Furifuri's M1 Agent, conversation, settings, and secret APIs to TSX.
#[module]
pub(crate) struct AgentBridge;

#[module]
impl AgentBridge {
    /// Returns the current non-secret application and provider settings.
    pub(crate) fn get_settings() -> JsSettingsView {
        match agent_host::ensure_host() {
            Ok(host) => host.get_settings().into(),
            Err(_) => AppSettings::default().into(),
        }
    }

    /// Returns the active runtime model tier (`"fast"` or `"pro"`).
    pub(crate) fn get_model_tier() -> String {
        match agent_host::ensure_host() {
            Ok(host) => host.get_model_tier().as_str().to_owned(),
            Err(_) => ModelTier::Fast.as_str().to_owned(),
        }
    }

    /// Switches the active runtime model tier immediately (`"fast"` -> `primary_model`,
    /// `"pro"` -> `effective_planner_model()`).
    pub(crate) fn set_model_tier(tier: String) -> Result<String, JsError> {
        let parsed = ModelTier::parse(&tier).ok_or_else(|| {
            JsError::Type(format!(
                "unknown modelTier `{tier}`; expected `fast` or `pro`"
            ))
        })?;
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        Ok(host.set_model_tier(parsed).as_str().to_owned())
    }

    /// Validates and persists updated non-secret settings.
    ///
    /// When `settings.voice`, `settings.desktop`, or `settings.persona` is `None` (legacy TSX
    /// callers omitting newer nested sections), preserves the currently persisted values instead
    /// of overwriting with defaults.
    pub(crate) fn save_settings(settings: JsSettingsView) -> Result<JsSettingsView, JsError> {
        let voice_omitted = settings.voice.is_none();
        let status_hints_omitted = settings
            .voice
            .as_ref()
            .is_some_and(|v| v.status_hints_enabled.is_none());
        let voice_transport_mode_omitted = settings
            .voice
            .as_ref()
            .is_some_and(|v| v.voice_transport_mode.is_none());
        let live_model_omitted = settings
            .voice
            .as_ref()
            .is_some_and(|v| v.live_model.is_none());
        let live_idle_sleep_omitted = settings
            .voice
            .as_ref()
            .is_some_and(|v| v.live_idle_sleep_secs.is_none());
        let live_hands_free_silence_omitted = settings
            .voice
            .as_ref()
            .is_some_and(|v| v.live_hands_free_silence_secs.is_none());
        let desktop_omitted = settings.desktop.is_none();
        let persona_omitted = settings.persona.is_none();
        let approval_mode_omitted = settings
            .desktop
            .as_ref()
            .is_some_and(|d| d.approval_mode.is_none());
        let screen_capture_omitted = settings
            .desktop
            .as_ref()
            .is_some_and(|d| d.screen_capture_enabled.is_none());
        let ax_read_omitted = settings
            .desktop
            .as_ref()
            .is_some_and(|d| d.ax_read_enabled.is_none());
        let ui_control_omitted = settings
            .desktop
            .as_ref()
            .is_some_and(|d| d.ui_control_enabled.is_none());
        let quit_app_omitted = settings
            .desktop
            .as_ref()
            .is_some_and(|d| d.quit_app_approval.is_none());
        let mut parsed = AppSettings::try_from(settings)?;
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        if voice_omitted
            || status_hints_omitted
            || voice_transport_mode_omitted
            || live_model_omitted
            || live_idle_sleep_omitted
            || live_hands_free_silence_omitted
            || desktop_omitted
            || approval_mode_omitted
            || screen_capture_omitted
            || ax_read_omitted
            || ui_control_omitted
            || quit_app_omitted
            || persona_omitted
        {
            let current = host.get_settings();
            if voice_omitted {
                parsed.voice = current.voice;
            } else {
                if status_hints_omitted {
                    parsed.voice.status_hints_enabled = current.voice.status_hints_enabled;
                }
                if voice_transport_mode_omitted {
                    parsed.voice.voice_transport_mode = current.voice.voice_transport_mode;
                }
                if live_model_omitted {
                    parsed.voice.live_model = current.voice.live_model;
                }
                if live_idle_sleep_omitted {
                    parsed.voice.live_idle_sleep_secs = current.voice.live_idle_sleep_secs;
                }
                if live_hands_free_silence_omitted {
                    parsed.voice.live_hands_free_silence_secs =
                        current.voice.live_hands_free_silence_secs;
                }
            }
            if desktop_omitted {
                parsed.desktop = current.desktop;
            } else {
                if approval_mode_omitted {
                    parsed.desktop.approval_mode = current.desktop.approval_mode;
                }
                if screen_capture_omitted {
                    parsed.desktop.screen_capture_enabled = current.desktop.screen_capture_enabled;
                }
                if ax_read_omitted {
                    parsed.desktop.ax_read_enabled = current.desktop.ax_read_enabled;
                }
                if ui_control_omitted {
                    parsed.desktop.ui_control_enabled = current.desktop.ui_control_enabled;
                }
                if quit_app_omitted {
                    parsed.desktop.quit_app_approval = current.desktop.quit_app_approval;
                }
            }
            if persona_omitted {
                parsed.persona = current.persona;
            }
        }
        let saved = host.save_settings(parsed).map_err(JsError::Error)?;
        Ok(saved.into())
    }

    /// Lists all persisted long-term memories sorted by `updated_at_ms DESC` off the engine thread.
    pub(crate) async fn list_memories() -> Result<Vec<JsMemoryRecord>, JsError> {
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        let records = host.list_memories_async().await.map_err(JsError::Error)?;
        Ok(records.into_iter().map(Into::into).collect())
    }

    /// Inserts or updates a long-term memory by case-insensitive key off the engine thread.
    /// Manual UI inserts default `tainted` to `false`.
    pub(crate) async fn upsert_memory(
        input: JsUpsertMemoryInput,
    ) -> Result<JsMemoryRecord, JsError> {
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        let category = input
            .category
            .unwrap_or_else(|| DEFAULT_MEMORY_CATEGORY.to_owned());
        let tainted = input.tainted.unwrap_or(false);
        let record = host
            .upsert_memory_async(input.key, input.content, category, tainted)
            .await
            .map_err(JsError::Error)?;
        Ok(record.into())
    }

    /// Updates an existing long-term memory by `id` off the engine thread.
    /// Manual UI edits default `tainted` to `false`, clearing tainted badges on user review.
    pub(crate) async fn update_memory(
        input: JsUpdateMemoryInput,
    ) -> Result<JsMemoryRecord, JsError> {
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        let category = input
            .category
            .unwrap_or_else(|| DEFAULT_MEMORY_CATEGORY.to_owned());
        let tainted = input.tainted.unwrap_or(false);
        let record = host
            .update_memory_async(input.id, input.key, input.content, category, tainted)
            .await
            .map_err(JsError::Error)?;
        Ok(record.into())
    }

    /// Deletes a long-term memory by `id` or `key` off the engine thread.
    pub(crate) async fn delete_memory(id_or_key: String) -> Result<bool, JsError> {
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        host.delete_memory_async(id_or_key)
            .await
            .map_err(JsError::Error)
    }

    /// Clears all persisted long-term memories off the engine thread and returns the deleted count.
    pub(crate) async fn clear_memories() -> Result<u64, JsError> {
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        host.clear_memories_async().await.map_err(JsError::Error)
    }

    /// Read-only screen capture permission & master toggle status (never triggers OS TCC prompts).
    pub(crate) fn get_screen_capture_status() -> JsScreenCaptureStatusView {
        match agent_host::ensure_host() {
            Ok(host) => host.get_screen_capture_status().into(),
            Err(_) => JsScreenCaptureStatusView {
                permission_status: "unsupported".to_owned(),
                enabled: false,
                supported: false,
                last_captured_at_ms: None,
                last_capture_summary: None,
            },
        }
    }

    /// Explicitly requests OS Screen Recording permission (called only from Settings button)
    /// and returns the refreshed status view.
    pub(crate) fn request_screen_capture_permission() -> JsScreenCaptureStatusView {
        match agent_host::ensure_host() {
            Ok(host) => host.request_screen_capture_permission().into(),
            Err(_) => JsScreenCaptureStatusView {
                permission_status: "unsupported".to_owned(),
                enabled: false,
                supported: false,
                last_captured_at_ms: None,
                last_capture_summary: None,
            },
        }
    }

    /// Read-only Accessibility (`read_ui`) toggle & three-state OS permission status (zero OS prompts).
    pub(crate) fn get_accessibility_status() -> JsAccessibilityStatusView {
        match agent_host::ensure_host() {
            Ok(host) => host.get_accessibility_status().into(),
            Err(_) => JsAccessibilityStatusView {
                enabled: false,
                os_permission: "unsupported".to_owned(),
                status: "disabled_in_app_settings".to_owned(),
                message: Some("Accessibility host is unavailable.".to_owned()),
            },
        }
    }

    /// Explicitly requests OS Accessibility permission (called only from Settings button)
    /// and returns the refreshed three-state status view.
    pub(crate) fn request_accessibility_permission() -> JsAccessibilityStatusView {
        match agent_host::ensure_host() {
            Ok(host) => host.request_accessibility_permission().into(),
            Err(_) => JsAccessibilityStatusView {
                enabled: false,
                os_permission: "unsupported".to_owned(),
                status: "disabled_in_app_settings".to_owned(),
                message: Some("Accessibility host is unavailable.".to_owned()),
            },
        }
    }

    /// Returns the currently active click-through overlay highlight (or `null` when idle).
    pub(crate) fn get_overlay_highlight() -> Option<JsOverlayHighlight> {
        agent_host::current_global_overlay_highlight().map(Into::into)
    }

    /// Immediately clears any active overlay highlight and invalidates in-flight TTL timers.
    pub(crate) fn clear_overlay_highlight() -> bool {
        match agent_host::ensure_host() {
            Ok(host) => host.clear_overlay_highlight(),
            Err(_) => false,
        }
    }

    /// Subscribes to event-driven overlay highlight updates on the NSH engine thread
    /// (zero idle polling; returns a [`Stop`] cleanup handle).
    pub(crate) fn subscribe_overlay_highlight(
        #[args(highlight)] listener: Callback<Option<JsOverlayHighlight>>,
        cx: CallCx<'_>,
    ) -> Stop {
        let id = OVERLAY_SUBSCRIBERS.with(|cell| {
            let mut subs = cell.borrow_mut();
            let id = subs.next_id;
            subs.next_id = id.wrapping_add(1);
            subs.listeners.push((id, listener));
            id
        });

        ensure_overlay_pump_started(cx);
        Stop::new(move || remove_overlay_subscriber(id))
    }

    /// Captures a single desktop frame (excluding Furifuri's own windows) for the Main / QuickAsk
    /// composer "Attach Screen" button, persists JPEG bytes to `BlobStore`, and returns a
    /// lightweight content-addressed `BlobAttachment` DTO (strictly zero Base64 over QuickJS).
    pub(crate) async fn capture_screen_for_composer() -> JsComposerScreenCaptureResult {
        match agent_host::ensure_host() {
            Ok(host) => host.capture_screen_for_composer_async().await.into(),
            Err(err) => JsComposerScreenCaptureResult {
                ok: false,
                status: "error".to_owned(),
                message: Some(err),
                blob_id: None,
                mime: None,
                width: None,
                height: None,
                byte_len: None,
                file_url: None,
                display_id: None,
                captured_at_ms: None,
            },
        }
    }

    /// Stores the provider API key (never returned in plaintext) and returns its masked status.
    pub(crate) fn set_api_key(api_key: String) -> Result<JsSecretStatusView, JsError> {
        let trimmed = api_key.trim();
        if trimmed.is_empty() {
            return Err(JsError::Type("apiKey must not be empty".to_owned()));
        }
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        let status = host.set_api_key(trimmed).map_err(JsError::Error)?;
        Ok(status.into())
    }

    /// Clears the stored provider API key and returns the updated masked status.
    pub(crate) fn clear_api_key() -> JsSecretStatusView {
        match agent_host::ensure_host() {
            Ok(host) => host.clear_api_key().into(),
            Err(_) => SecretStatus::default().into(),
        }
    }

    /// Returns masked status (`hasKey`, `source`, `maskedHint`) without ever exposing plaintext.
    pub(crate) fn get_secret_status() -> JsSecretStatusView {
        match agent_host::ensure_host() {
            Ok(host) => host.get_secret_status().into(),
            Err(_) => SecretStatus::default().into(),
        }
    }

    /// Executes an asynchronous provider connectivity probe off the QuickJS/UI thread.
    pub(crate) async fn test_connectivity(model: Option<String>) -> JsConnectivityResult {
        match agent_host::ensure_host() {
            Ok(host) => host.test_connectivity_async(model).await.into(),
            Err(err) => {
                let defaults = AppSettings::default().provider;
                JsConnectivityResult {
                    ok: false,
                    provider_id: defaults.provider_id,
                    model: model
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or(defaults.primary_model),
                    latency_ms: 0,
                    endpoint: defaults.api_base_url,
                    used_proxy: false,
                    error_kind: Some(TurnFailureKind::Internal.as_str().to_owned()),
                    message: err,
                }
            }
        }
    }

    /// Lists conversations sorted by most recently updated first.
    pub(crate) fn list_conversations(
        include_archived: Option<bool>,
    ) -> Vec<JsConversationSummary> {
        match agent_host::ensure_host() {
            Ok(host) => host
                .list_conversations(include_archived.unwrap_or(false))
                .into_iter()
                .map(Into::into)
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Creates a new conversation, activates it, and returns its summary.
    pub(crate) fn create_conversation(title: Option<String>) -> JsConversationSummary {
        match agent_host::ensure_host().and_then(|host| host.create_conversation(title)) {
            Ok(summary) => summary.into(),
            Err(_) => {
                let ts = agent_host::now_unix_ms();
                ConversationSummary {
                    id: format!("conv-fallback-{ts}"),
                    title: "New Chat".to_owned(),
                    archived: false,
                    created_at_ms: ts,
                    updated_at_ms: ts,
                    turn_count: 0,
                    preview_text: None,
                }
                .into()
            }
        }
    }

    /// Switches active conversation, increments epoch, hydrates shared projection, and returns it.
    pub(crate) fn switch_conversation(
        conversation_id: String,
    ) -> Result<JsSessionProjection, JsError> {
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        let projection = host
            .switch_conversation(&conversation_id)
            .map_err(JsError::Error)?;
        Ok(projection.into())
    }

    /// Deletes a conversation by ID, returning `true` when it existed.
    pub(crate) fn delete_conversation(conversation_id: String) -> bool {
        match agent_host::ensure_host() {
            Ok(host) => host.delete_conversation(&conversation_id),
            Err(_) => false,
        }
    }

    /// Renames a conversation and returns the updated summary.
    pub(crate) fn rename_conversation(
        conversation_id: String,
        title: String,
    ) -> Result<JsConversationSummary, JsError> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(JsError::Type("conversation title must not be empty".to_owned()));
        }
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        let updated = host
            .rename_conversation(&conversation_id, trimmed)
            .map_err(JsError::Error)?;
        Ok(updated.into())
    }

    /// Accepts a multimodal user turn and submits it to the live `AgentRuntime`.
    pub(crate) fn send_turn(input: JsSendTurnInput) -> Result<JsSendTurnAck, JsError> {
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        let (requested_conv_id, turn_input) = build_turn_input(input, host.blobs())?;
        let (conversation_id, turn_id, epoch) = host
            .send_turn(requested_conv_id, turn_input)
            .map_err(JsError::Error)?;
        Ok(JsSendTurnAck {
            conversation_id,
            turn_id,
            epoch,
            accepted: true,
        })
    }

    /// Interrupts the active (or specified) turn and reports transactional closure counters.
    pub(crate) fn interrupt_turn(input: Option<JsInterruptTurnInput>) -> JsInterruptTurnResult {
        let Ok(host) = agent_host::ensure_host() else {
            return JsInterruptTurnResult {
                interrupted: false,
                turn_id: None,
                synthetic_tool_results: 0,
                closed_approvals: 0,
            };
        };
        let (conversation_id, turn_id, reason) = match input {
            Some(i) => {
                let reason = i
                    .reason
                    .as_deref()
                    .and_then(InterruptReason::parse)
                    .unwrap_or(InterruptReason::UserBargeIn);
                (i.conversation_id, i.turn_id, reason)
            }
            None => (None, None, InterruptReason::UserBargeIn),
        };
        let summary = host.interrupt_turn(conversation_id, turn_id, reason);
        JsInterruptTurnResult {
            interrupted: summary.interrupted,
            turn_id: summary.turn_id,
            synthetic_tool_results: u32::try_from(summary.synthetic_tool_results)
                .unwrap_or(u32::MAX),
            closed_approvals: u32::try_from(summary.closed_approvals).unwrap_or(u32::MAX),
        }
    }

    /// Unified emergency stop (`ControlAction::EmergencyStop`): immediately halts active
    /// foreground turns, all running background tasks, and speech/TTS output.
    pub(crate) fn emergency_stop() -> JsEmergencyStopResult {
        let Ok(host) = agent_host::ensure_host() else {
            return JsEmergencyStopResult {
                stopped_turns: 0,
                stopped_background_tasks: 0,
                stopped_speech: false,
            };
        };
        let report = host.emergency_stop();
        JsEmergencyStopResult {
            stopped_turns: u32::try_from(report.stopped_turns).unwrap_or(u32::MAX),
            stopped_background_tasks: u32::try_from(report.stopped_background_tasks)
                .unwrap_or(u32::MAX),
            stopped_speech: report.stopped_speech,
        }
    }

    /// Resolves a pending approval request (`approved` or `denied`), with optional grant scope
    /// (`"once"` | `"app_for_turn"`).
    pub(crate) fn resolve_approval(
        input: JsApprovalDecisionInput,
    ) -> Result<JsApprovalDecisionResult, JsError> {
        if input.request_id.trim().is_empty() {
            return Err(JsError::Type("requestId must not be empty".to_owned()));
        }
        let scope = match input
            .scope
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => ApprovalGrantScope::Once,
            Some(raw) => ApprovalGrantScope::parse(raw).ok_or_else(|| {
                JsError::Type(format!(
                    "unknown approval scope `{raw}` (expected `once` or `app_for_turn`)"
                ))
            })?,
        };
        let host = agent_host::ensure_host().map_err(JsError::Error)?;
        let resolution = host
            .resolve_approval_with_scope(&input.request_id, input.approved, input.reason, scope)
            .map_err(|err| JsError::Error(err.to_string()))?;
        Ok(JsApprovalDecisionResult {
            request_id: resolution.request_id,
            status: resolution.status.as_str().to_owned(),
            applied: resolution.applied,
        })
    }

    /// Subscribes to 16–33ms coalesced [`JsUiPatchBatch`] notifications on the NSH engine thread.
    ///
    /// Driven by a capacity-1 coalescing [`DirtySignal`] (`Waker + spawn`) with zero polling
    /// timers while idle. Releasing all returned [`Stop`] handles (or calling [`Self::shutdown`])
    /// immediately closes and cancels the engine delivery task so headless `nsh test` never hangs.
    pub(crate) fn subscribe_patches(
        #[args(batch)] listener: Callback<JsUiPatchBatch>,
        cx: CallCx<'_>,
    ) -> Stop {
        let id = PATCH_SUBSCRIBERS.with(|cell| {
            let mut subs = cell.borrow_mut();
            let id = subs.next_id;
            subs.next_id = id.wrapping_add(1);
            subs.listeners.push((id, listener));
            id
        });

        ensure_patch_pump_started(cx);
        Stop::new(move || remove_patch_subscriber(id))
    }

    /// Gracefully shuts down active agent tasks, SQLite writer, Tokio runtime, and engine-thread
    /// patch/overlay subscribers within the `<= 150ms` exit budget. Idempotent and panic-free.
    pub(crate) fn shutdown() -> bool {
        teardown_patch_subscribers();
        teardown_overlay_subscribers();
        crate::bridge_ptt::teardown_engine_listeners();
        agent_host::shutdown_global_host()
    }

    /// Debug-only test hook allowing headless `nsh test` suites to deterministically set mock
    /// Accessibility permission (`granted` / `denied` / `unsupported`) and optional `AxWindowSnapshot`
    /// without ever touching real macOS AX IPC.
    pub(crate) fn set_test_accessibility_state(
        permission: String,
        grant_on_request: Option<bool>,
        snapshot_json: Option<String>,
    ) -> Result<JsAccessibilityStatusView, JsError> {
        #[cfg(debug_assertions)]
        {
            let parsed_perm = furifuri_desktop::AxPermissionStatus::parse(&permission).ok_or_else(
                || JsError::Type(format!("unknown accessibility permission `{permission}`")),
            )?;
            let snapshot = match snapshot_json.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => Some(
                    serde_json::from_str::<furifuri_desktop::AxWindowSnapshot>(raw)
                        .map_err(|err| JsError::Type(format!("invalid AxWindowSnapshot JSON: {err}")))?,
                ),
                None => None,
            };
            let host = agent_host::ensure_host().map_err(JsError::Error)?;
            host.set_test_accessibility_state(parsed_perm, grant_on_request, snapshot)
                .map(Into::into)
                .map_err(JsError::Error)
        }
        #[cfg(not(debug_assertions))]
        {
            let _ = (permission, grant_on_request, snapshot_json);
            Err(JsError::Error(
                "test accessibility hook is disabled in release builds".to_owned(),
            ))
        }
    }

    /// Debug-only test hook allowing headless `nsh test` suites to trigger an overlay highlight
    /// (with optional custom TTL) directly on `OverlayHighlightManager`.
    pub(crate) fn trigger_test_overlay_highlight(
        kind: String,
        rect: JsOverlayRect,
        label: Option<String>,
        request_id: Option<String>,
        duration_ms: Option<u64>,
    ) -> Result<JsOverlayHighlight, JsError> {
        #[cfg(debug_assertions)]
        {
            let parsed_kind = OverlayHighlightKind::parse(&kind)
                .ok_or_else(|| JsError::Type(format!("unknown overlay highlight kind `{kind}`")))?;
            let core_rect = OverlayRect::try_from(rect)?;
            let ttl = duration_ms.map(|ms| std::time::Duration::from_millis(ms.max(10)));
            let host = agent_host::ensure_host().map_err(JsError::Error)?;
            host.show_overlay_highlight(parsed_kind, core_rect, label, request_id, ttl)
                .map(Into::into)
                .ok_or_else(|| JsError::Error("overlay manager is shut down".to_owned()))
        }
        #[cfg(not(debug_assertions))]
        {
            let _ = (kind, rect, label, request_id, duration_ms);
            Err(JsError::Error(
                "test overlay hook is disabled in release builds".to_owned(),
            ))
        }
    }

    /// Debug-only hook allowing headless `nsh test` suites to install an isolated `data_dir`,
    /// `InMemorySecretStore`, and scripted `MockLlmProvider` without touching the real user
    /// data directory, OS Keychain, or network.
    ///
    /// Always returns an error in release builds (`#[cfg(not(debug_assertions))]`).
    pub(crate) fn configure_test_mock_runtime(config_json: String) -> Result<bool, JsError> {
        #[cfg(debug_assertions)]
        {
            let res = agent_host::configure_test_mock_runtime_from_json(&config_json)
                .map_err(JsError::Error)?;
            crate::bridge_ptt::sync_engine_listeners_with_current_runtime();
            Ok(res)
        }
        #[cfg(not(debug_assertions))]
        {
            let _ = config_json;
            Err(JsError::Error(
                "test mock runtime is disabled in release builds".to_owned(),
            ))
        }
    }

    /// Debug-only hook resetting any active test mock runtime and shared stores.
    ///
    /// Returns `false` in release builds (`#[cfg(not(debug_assertions))]`).
    pub(crate) fn reset_test_runtime() -> bool {
        #[cfg(debug_assertions)]
        {
            teardown_patch_subscribers();
            teardown_overlay_subscribers();
            crate::bridge_ptt::teardown_engine_listeners();
            agent_host::reset_test_runtime_state()
        }
        #[cfg(not(debug_assertions))]
        {
            false
        }
    }

    /// Debug-only hook that ingests a `JsStreamEvent` into the shared `UiPatchCoalescer` and
    /// immediately wakes active `subscribePatches` subscribers via `DirtySignal` (zero polling).
    ///
    /// Always returns an error in release builds (`#[cfg(not(any(debug_assertions, test)))]`).
    pub(crate) fn emit_test_stream_event(event: JsStreamEvent) -> Result<bool, JsError> {
        #[cfg(any(debug_assertions, test))]
        {
            let core_event = event.into_core()?;
            let c = agent_host::shared_coalescer();
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let accepted = {
                let mut guard = c.lock().unwrap_or_else(|p| p.into_inner());
                matches!(
                    guard.ingest(core_event, now_ms),
                    furifuri_core::IngestResult::Accepted { .. }
                )
            };
            if accepted {
                agent_host::notify_patch_signal();
            }
            Ok(accepted)
        }
        #[cfg(not(any(debug_assertions, test)))]
        {
            let _ = event;
            Err(JsError::Error(
                "emit_test_stream_event is disabled in release builds".into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use furifuri_agent::{
        LlmTurnRequest, MockLlmProvider, MockStep, MockStreamChunk, ToolRegistry,
        build_gemini_request_body,
    };
    use furifuri_core::{
        ApprovalStatus, ConversationItem, ConversationStore, InterruptReason, ItemContent,
        ItemRole, SessionProjection, TurnRecord, TurnStatus, apply_patch_batch,
    };
    use furifuri_storage::{InMemorySecretStore, SqliteConversationStore};
    use serde_json::json;

    use super::*;
    use crate::agent_host::{BLOB_GC_STAGING_GRACE, install_test_host, test_bridge_lock};
    use crate::bridge_ui::UiBridge;

    static TEST_DIR_NONCE: AtomicU64 = AtomicU64::new(1);

    struct TempDataDir {
        path: PathBuf,
    }

    impl TempDataDir {
        fn new(label: &str) -> Self {
            let nonce = TEST_DIR_NONCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "furifuri-native-e2e-{label}-{}-{nonce}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test data dir");
            Self { path }
        }
    }

    impl Drop for TempDataDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn tiny_png_bytes() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x72, 0xb6, 0x0d, 0x24,
        ]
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

    #[test]
    fn agent_bridge_lifecycle_settings_secrets_and_mock_config_json() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("lifecycle");

        let cfg = json!({
            "data_dir": dir.path.to_string_lossy(),
            "steps": [
                {
                    "chunks": [
                        { "type": "text", "text": "Hello from JSON mock!" }
                    ]
                }
            ],
            "connectivity": {
                "ok": true,
                "provider_id": "mock",
                "model": "gemini-2.5-flash",
                "latency_ms": 7,
                "endpoint": "https://mock.local",
                "used_proxy": false,
                "message": "Mock JSON connectivity ok"
            }
        });
        assert!(AgentBridge::configure_test_mock_runtime(cfg.to_string()).unwrap());

        // Secret status never exposes plaintext.
        let status = AgentBridge::set_api_key("AIzaSyD-unit-test-key-9xQp".to_owned()).unwrap();
        assert!(status.has_key);
        assert_eq!(status.source, "memory");
        assert_eq!(status.masked_hint.as_deref(), Some("AIza...9xQp"));
        assert_eq!(AgentBridge::get_secret_status(), status);

        let cleared = AgentBridge::clear_api_key();
        assert!(!cleared.has_key);
        assert_eq!(cleared.source, "none");
        assert_eq!(cleared.masked_hint, None);

        // Settings save/get persistence via JsonSettingsStore.
        let mut settings = AgentBridge::get_settings();
        settings.show_l0_badge = true;
        settings.output_safety_mode = "silent".to_owned();
        let saved = AgentBridge::save_settings(settings.clone()).unwrap();
        assert_eq!(saved, settings);
        assert_eq!(AgentBridge::get_settings(), settings);

        // Conversation CRUD & turn completion.
        let created = AgentBridge::create_conversation(Some("M1 Check".to_owned()));
        assert_eq!(created.title, "M1 Check");
        let renamed =
            AgentBridge::rename_conversation(created.id.clone(), "M1 Renamed".to_owned()).unwrap();
        assert_eq!(renamed.title, "M1 Renamed");

        let hydrated = AgentBridge::switch_conversation(created.id.clone()).unwrap();
        assert_eq!(hydrated.conversation_id.as_deref(), Some(created.id.as_str()));
        assert_eq!(hydrated.companion_phase.as_deref(), Some("idle"));

        let ack = AgentBridge::send_turn(JsSendTurnInput {
            conversation_id: Some(created.id.clone()),
            text: "Hello agent".to_owned(),
            ..JsSendTurnInput::default()
        })
        .unwrap();
        assert!(ack.accepted);

        assert!(wait_until(Duration::from_secs(2), || {
            let snap = UiBridge::get_snapshot();
            snap.blocks
                .iter()
                .any(|b| b.content.contains("Hello from JSON mock!") && b.completed)
        }));

        // Async connectivity check executes cleanly on background Tokio runtime.
        let host = agent_host::ensure_host().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let conn: JsConnectivityResult = rt
            .block_on(host.test_connectivity_async(None))
            .into();
        assert!(conn.ok);
        assert_eq!(conn.latency_ms, 7);
        assert_eq!(conn.message, "Mock JSON connectivity ok");

        assert!(AgentBridge::delete_conversation(created.id));
        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn js_state_axes_and_block_meta_roundtrip_core_types() {
        let core_axes = StateAxesSnapshot {
            input: InputAxis::FollowUp {
                expires_at_ms: 9999,
            },
            run: RunAxis::ToolRunning {
                tool_ids: vec!["call-1".into()],
            },
            speech: SpeechAxis::Speaking {
                segment_id: "seg-9".into(),
                played_ms: 250,
            },
            overlay: OverlayAxis::BackgroundTasks {
                tasks: vec![TaskSummary {
                    task_id: "bg-1".into(),
                    label: "Index".into(),
                    progress: Some(75),
                    ..TaskSummary::default()
                }],
            },
        };
        let js_axes: JsStateAxesSnapshot = core_axes.clone().into();
        assert_eq!(js_axes.companion_phase, "speaking");
        assert_eq!(js_axes.into_core().unwrap(), core_axes);

        let core_meta = BlockMeta::ToolCall {
            call_id: "c1".into(),
            name: "search".into(),
            args_json: r#"{"q":"hi"}"#.into(),
            result_json: Some(r#"{"ok":true}"#.into()),
            status: ToolCallStatus::Succeeded,
            cancel_policy: CancelPolicy::MustComplete,
            is_error: false,
            thought_signature: Some("sig-1".into()),
        };
        let js_meta: JsBlockMeta = core_meta.clone().into();
        assert_eq!(js_meta.meta_type, "tool_call");
        assert_eq!(js_meta.into_core().unwrap(), core_meta);

        let approval_meta = BlockMeta::Approval {
            request_id: "req-m4".into(),
            tool_name: "gui_action".into(),
            summary: "Send message".into(),
            args_json: r#"{"text":"hi"}"#.into(),
            status: ApprovalStatus::Pending,
            reason: None,
            risk_reason: Some("受外部内容影响 · 文本非用户原话".into()),
            tainted_triggered: true,
            approval_binding_hash: Some("a".repeat(64)),
            target_rect: OverlayRect::new(-200, 120, 180, 36),
            allow_app_for_turn: true,
            target_app_label: Some("Calculator".into()),
        };
        let js_apr: JsBlockMeta = approval_meta.clone().into();
        assert_eq!(js_apr.meta_type, "approval");
        assert_eq!(
            js_apr.risk_reason.as_deref(),
            Some("受外部内容影响 · 文本非用户原话")
        );
        assert_eq!(js_apr.tainted_triggered, Some(true));
        assert_eq!(js_apr.approval_binding_hash.as_deref(), Some("a".repeat(64).as_str()));
        assert_eq!(
            js_apr.target_rect,
            Some(JsOverlayRect {
                x: -200,
                y: 120,
                width: 180,
                height: 36,
            })
        );
        assert_eq!(js_apr.into_core().unwrap(), approval_meta);
    }

    #[test]
    fn m4_pr1_model_tier_bridge_switching_and_voice_fast_track_guardrail() {
        use furifuri_voice::router::{SpeechLane, classify_lane};

        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("m4-model-tier");
        let cfg = json!({
            "data_dir": dir.path.to_string_lossy(),
            "steps": []
        });
        assert!(AgentBridge::configure_test_mock_runtime(cfg.to_string()).unwrap());

        assert_eq!(AgentBridge::get_model_tier(), "fast");
        assert_eq!(AgentBridge::set_model_tier("pro".to_owned()).unwrap(), "pro");
        assert_eq!(AgentBridge::get_model_tier(), "pro");
        assert!(AgentBridge::set_model_tier("invalid-tier".to_owned()).is_err());

        // Switching to Pro tier must NOT mark plain voice turns as heavy tools.
        let voice_turn = TurnInput::text("今天天气怎么样", InputProvenance::UserVoice);
        let speech_ctx = agent_host::build_turn_speech_context("turn-pro-voice".into(), &voice_turn);
        assert!(!speech_ctx.has_heavy_tools);
        assert_eq!(
            classify_lane(OutputSafetyMode::Auto, &speech_ctx),
            SpeechLane::FastTrack
        );

        assert_eq!(AgentBridge::set_model_tier("fast".to_owned()).unwrap(), "fast");
        assert_eq!(AgentBridge::get_model_tier(), "fast");
        assert!(AgentBridge::reset_test_runtime());
    }

    // -------------------------------------------------------------------------
    // Native Rust Headless E2E Integration Tests (100% offline, zero Keychain)
    // -------------------------------------------------------------------------

    /// 1. UiBridge stores PNG -> AgentBridge::send_turn shares the exact same BlobStore ->
    ///    MockLlmProvider receives ImageRef (inlineData readable from BlobStore) & SQLite
    ///    persists `blob_refs`.
    #[test]
    fn e2e_1_shared_blob_store_between_ui_bridge_agent_runtime_and_sqlite_refs() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("shared-blob");
        let mock = Arc::new(MockLlmProvider::new());
        mock.push_text_reply("I see your 2x2 PNG image!");

        let host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::clone(&mock) as Arc<dyn furifuri_agent::AgentLlmProvider>,
            ToolRegistry::with_builtin_tools(),
            None,
            Some(33),
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        let stored = UiBridge::store_blob(tiny_png_bytes(), "image/png".to_owned()).unwrap();
        assert_eq!(stored.width, Some(2));
        assert_eq!(stored.height, Some(2));
        assert!(
            PathBuf::from(&stored.path).starts_with(dir.path.join("blobs")),
            "UiBridge blob must live inside `${{dataDir}}/blobs`, got {}",
            stored.path
        );

        let ack = AgentBridge::send_turn(JsSendTurnInput {
            conversation_id: None,
            text: "Describe this image".to_owned(),
            attachments: Some(vec![JsAttachmentPartInput {
                kind: "image_blob".to_owned(),
                blob_id: Some(stored.blob_id.clone()),
                ..JsAttachmentPartInput::default()
            }]),
            provenance: Some("user_paste".to_owned()),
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

        // Verify MockLlmProvider observed the ImageRef item and Gemini request encoding can read
        // the exact bytes from the shared BlobStore.
        let reqs = mock.recorded_requests();
        assert_eq!(reqs.len(), 1);
        let has_image = reqs[0].items.iter().any(|item| {
            matches!(
                item.decode_content(),
                Ok(ItemContent::ImageRef { ref blob_id, ref mime, width: Some(2), height: Some(2), .. })
                if blob_id == &stored.blob_id && mime == "image/png"
            )
        });
        assert!(has_image, "MockLlmProvider must receive ImageRef item");

        let body = build_gemini_request_body(
            &LlmTurnRequest {
                conversation_id: ack.conversation_id.clone(),
                turn_id: ack.turn_id.clone(),
                model: None,
                system_instruction: None,
                items: reqs[0].items.clone(),
                tools: Vec::new(),
                config: ProviderConfig::default(),
                api_key: None,
                blob_store: Some(Arc::clone(host.blobs())),
                max_inline_history_images: furifuri_agent::DEFAULT_MAX_INLINE_HISTORY_IMAGES,
                active_foreground: None,
                thinking_level: None,
            },
            None,
        )
        .expect("shared BlobStore must encode inlineData cleanly");
        assert!(body.to_string().contains("\"inlineData\""));
        assert!(body.to_string().contains("\"image/png\""));

        // Verify SQLite persisted `blob_refs`.
        let refs = host.store().list_referenced_blob_ids().unwrap();
        assert!(refs.contains(&stored.blob_id));

        assert!(AgentBridge::reset_test_runtime());
    }

    /// 2. Streaming text + reasoning + built-in tools (`get_current_time` + `NeedsUserConfirm`
    ///    approval approve & deny) through shared `UiPatchCoalescer` producing valid 30Hz
    ///    `UiPatchBatch` and authoritative snapshot.
    #[test]
    fn e2e_2_streaming_thought_tools_approvals_and_coalesced_patch_projection() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("stream-tools-approval");
        let mock = Arc::new(MockLlmProvider::new());

        // Turn 1: Thought + get_current_time -> read_environment_summary (NeedsUserConfirm) -> streamed text
        mock.push_step(MockStep::new(vec![
            MockStreamChunk::Thought {
                text: "Let me check current time first.".to_owned(),
                thought_signature: Some("sig-thought-1".to_owned()),
            },
            MockStreamChunk::function_call(
                "call-time-1",
                "get_current_time",
                json!({ "label": "e2e" }),
                Some("sig-call-1".to_owned()),
            ),
        ]));
        mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
            "call-env-1",
            "read_environment_summary",
            json!({ "section": "platform" }),
            None,
        )]));
        mock.push_step(MockStep::text(["Approved ", "summary ", "complete."]));

        // Turn 2: read_environment_summary denied by user -> model responds acknowledging denial.
        mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
            "call-env-2",
            "read_environment_summary",
            json!({ "section": "runtime" }),
            None,
        )]));
        mock.push_step(MockStep::text(["Understood, skipping environment check."]));

        let host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::clone(&mock) as Arc<dyn furifuri_agent::AgentLlmProvider>,
            ToolRegistry::with_builtin_tools(),
            None,
            Some(33),
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        // Capture initial baseline snapshot for client-side patch replay verification.
        let mut client_proj: SessionProjection = agent_host::shared_coalescer()
            .lock()
            .unwrap()
            .get_snapshot();
        let mut collected_batches = Vec::new();

        let ack1 = AgentBridge::send_turn(JsSendTurnInput {
            text: "Check time and host info".to_owned(),
            ..JsSendTurnInput::default()
        })
        .unwrap();

        // Wait for NeedsUserConfirm approval card to arrive in shared projection.
        let mut pending_req_id = None;
        assert!(wait_until(Duration::from_secs(2), || {
            if let Some(batch) = agent_host::shared_coalescer()
                .lock()
                .unwrap()
                .flush(agent_host::now_unix_ms())
            {
                apply_patch_batch(&mut client_proj, &batch).expect("client patch replay");
                collected_batches.push(batch);
            }
            for block in &client_proj.blocks {
                if let Some(BlockMeta::Approval {
                    request_id,
                    status: ApprovalStatus::Pending,
                    ..
                }) = &block.meta
                {
                    pending_req_id = Some(request_id.clone());
                    return true;
                }
            }
            false
        }));

        // Approve the request.
        let req_id = pending_req_id.expect("pending approval request id");
        let resolved = AgentBridge::resolve_approval(JsApprovalDecisionInput {
            request_id: req_id,
            approved: true,
            reason: Some("looks safe".to_owned()),
            scope: None,
        })
        .unwrap();
        assert!(resolved.applied);
        assert_eq!(resolved.status, "approved");

        assert!(wait_until(Duration::from_secs(2), || {
            if let Some(batch) = agent_host::shared_coalescer()
                .lock()
                .unwrap()
                .flush(agent_host::now_unix_ms())
            {
                apply_patch_batch(&mut client_proj, &batch).expect("client patch replay");
                collected_batches.push(batch);
            }
            host.store()
                .get_turn(&ack1.turn_id)
                .ok()
                .flatten()
                .is_some_and(|t| t.status == TurnStatus::Completed)
                && client_proj
                    .blocks
                    .iter()
                    .any(|b| b.content == "Approved summary complete." && b.completed)
        }));

        // Drain any remaining patch batch and verify client replay matches authoritative snapshot.
        if let Some(batch) = agent_host::shared_coalescer()
            .lock()
            .unwrap()
            .flush(agent_host::now_unix_ms())
        {
            apply_patch_batch(&mut client_proj, &batch).expect("final client patch replay");
            collected_batches.push(batch);
        }
        assert!(!collected_batches.is_empty());

        let auth_snap = agent_host::shared_coalescer().lock().unwrap().get_snapshot();
        assert_eq!(client_proj, auth_snap);
        assert!(auth_snap.blocks.iter().any(|b| {
            matches!(
                &b.meta,
                Some(BlockMeta::Reasoning { thought_signature: Some(sig), .. })
                if sig == "sig-thought-1"
            )
        }));
        assert!(auth_snap.blocks.iter().any(|b| {
            matches!(
                &b.meta,
                Some(BlockMeta::ToolCall { name, status: ToolCallStatus::Succeeded, .. })
                if name == "get_current_time"
            )
        }));
        assert!(auth_snap.blocks.iter().any(|b| {
            matches!(
                &b.meta,
                Some(BlockMeta::Approval { tool_name, status: ApprovalStatus::Approved, .. })
                if tool_name == "read_environment_summary"
            )
        }));

        // Turn 2: Deny approval and verify clean completion.
        let ack2 = AgentBridge::send_turn(JsSendTurnInput {
            text: "Check runtime section".to_owned(),
            ..JsSendTurnInput::default()
        })
        .unwrap();

        let mut deny_req_id = None;
        assert!(wait_until(Duration::from_secs(2), || {
            let snap = UiBridge::get_snapshot();
            for b in &snap.blocks {
                if b.turn_id == ack2.turn_id
                    && let Some(meta) = &b.meta
                    && meta.meta_type == "approval"
                    && meta.status.as_deref() == Some("pending")
                {
                    deny_req_id = meta.request_id.clone();
                    return true;
                }
            }
            false
        }));

        let denied = AgentBridge::resolve_approval(JsApprovalDecisionInput {
            request_id: deny_req_id.unwrap(),
            approved: false,
            reason: Some("no thanks".to_owned()),
            scope: None,
        })
        .unwrap();
        assert!(denied.applied);
        assert_eq!(denied.status, "denied");

        assert!(wait_until(Duration::from_secs(2), || {
            let snap = UiBridge::get_snapshot();
            snap.blocks.iter().any(|b| {
                b.turn_id == ack2.turn_id
                    && b.content == "Understood, skipping environment check."
                    && b.completed
            })
        }));

        let final_snap = UiBridge::get_snapshot();
        assert!(final_snap.blocks.iter().any(|b| {
            b.turn_id == ack2.turn_id
                && b.meta
                    .as_ref()
                    .is_some_and(|m| m.meta_type == "approval" && m.status.as_deref() == Some("denied"))
        }));

        assert!(AgentBridge::reset_test_runtime());
    }

    /// 3. Barge-in `interrupt_turn` respects `turn_id`, returns real `synthetic_tool_results`
    ///    and `closed_approvals` counts, and immediately allows a follow-up turn without deadlock.
    #[test]
    fn e2e_3_barge_in_interrupt_respects_turn_id_and_allows_immediate_followup() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("barge-in");
        let mock = Arc::new(MockLlmProvider::new());

        // Turn 1 suspends on NeedsUserConfirm approval (1 unresponded tool call + 1 pending approval).
        mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
            "call-approve-interrupt",
            "read_environment_summary",
            json!({ "section": "all" }),
            None,
        )]));
        // Turn 2 succeeds cleanly right after barge-in.
        mock.push_text_reply("Follow-up turn succeeded after barge-in!");

        let host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::clone(&mock) as Arc<dyn furifuri_agent::AgentLlmProvider>,
            ToolRegistry::with_builtin_tools(),
            None,
            Some(33),
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        let ack1 = AgentBridge::send_turn(JsSendTurnInput {
            text: "Run guarded tool".to_owned(),
            ..JsSendTurnInput::default()
        })
        .unwrap();

        // Wait until Turn 1 is suspended on approval.
        assert!(wait_until(Duration::from_secs(2), || {
            let snap = UiBridge::get_snapshot();
            snap.blocks.iter().any(|b| {
                b.turn_id == ack1.turn_id
                    && b.meta
                        .as_ref()
                        .is_some_and(|m| m.meta_type == "approval" && m.status.as_deref() == Some("pending"))
            })
        }));

        // Mismatched turn_id MUST NOT interrupt the active turn.
        let wrong = AgentBridge::interrupt_turn(Some(JsInterruptTurnInput {
            conversation_id: Some(ack1.conversation_id.clone()),
            turn_id: Some("unrelated-turn-id".to_owned()),
            reason: Some("user_barge_in".to_owned()),
        }));
        assert!(!wrong.interrupted);
        assert_eq!(wrong.turn_id, None);
        assert_eq!(wrong.synthetic_tool_results, 0);
        assert_eq!(wrong.closed_approvals, 0);
        assert_eq!(
            host.store().get_turn(&ack1.turn_id).unwrap().unwrap().status,
            TurnStatus::Running
        );

        // Matching turn_id interrupts atomically and reports closure counts.
        let closed = AgentBridge::interrupt_turn(Some(JsInterruptTurnInput {
            conversation_id: Some(ack1.conversation_id.clone()),
            turn_id: Some(ack1.turn_id.clone()),
            reason: Some("user_barge_in".to_owned()),
        }));
        assert!(closed.interrupted);
        assert_eq!(closed.turn_id.as_deref(), Some(ack1.turn_id.as_str()));
        assert_eq!(closed.synthetic_tool_results, 1);
        assert_eq!(closed.closed_approvals, 1);
        assert_eq!(
            host.store().get_turn(&ack1.turn_id).unwrap().unwrap().status,
            TurnStatus::Interrupted
        );

        // Immediately submit Turn 2 and confirm clean completion.
        let ack2 = AgentBridge::send_turn(JsSendTurnInput {
            conversation_id: Some(ack1.conversation_id.clone()),
            text: "Actually just say hello".to_owned(),
            ..JsSendTurnInput::default()
        })
        .unwrap();

        assert!(wait_until(Duration::from_secs(2), || {
            let snap = UiBridge::get_snapshot();
            snap.blocks.iter().any(|b| {
                b.turn_id == ack2.turn_id
                    && b.content == "Follow-up turn succeeded after barge-in!"
                    && b.completed
            })
        }));

        assert!(AgentBridge::reset_test_runtime());
    }

    /// 4. Crash recovery & cross-instance restart persistence in the same `data_dir`.
    #[test]
    fn e2e_4_crash_recovery_and_restart_hydration_in_same_data_dir() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("restart-recovery");
        let mock1 = Arc::new(MockLlmProvider::new());
        mock1.push_text_reply("Persisted reply before crash.");

        let host1 = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::clone(&mock1) as Arc<dyn furifuri_agent::AgentLlmProvider>,
            ToolRegistry::with_builtin_tools(),
            None,
            Some(33),
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        let conv = AgentBridge::create_conversation(Some("Persistent Thread".to_owned()));
        let blob = UiBridge::store_blob(tiny_png_bytes(), "image/png".to_owned()).unwrap();

        let ack1 = AgentBridge::send_turn(JsSendTurnInput {
            conversation_id: Some(conv.id.clone()),
            text: "Remember this image".to_owned(),
            attachments: Some(vec![JsAttachmentPartInput {
                kind: "image_blob".to_owned(),
                blob_id: Some(blob.blob_id.clone()),
                ..JsAttachmentPartInput::default()
            }]),
            ..JsSendTurnInput::default()
        })
        .unwrap();

        assert!(wait_until(Duration::from_secs(2), || {
            host1
                .store()
                .get_turn(&ack1.turn_id)
                .ok()
                .flatten()
                .is_some_and(|t| t.status == TurnStatus::Completed)
        }));

        // Simulate a hard crash: insert an in-flight Running turn with an unclosed tool call
        // and pending approval directly into SQLite before shutting down instance 1.
        let crashed_turn_id = "turn-crashed-in-flight".to_owned();
        let now_ms = agent_host::now_unix_ms();
        host1
            .store()
            .start_turn(&TurnRecord {
                id: crashed_turn_id.clone(),
                conversation_id: conv.id.clone(),
                ord: 99,
                status: TurnStatus::Running,
                started_at_ms: now_ms,
                finished_at_ms: None,
                interrupted: None,
                usage: None,
                failure_kind: None,
                failure_message: None,
            })
            .unwrap();
        let fc_item = ConversationItem::from_content(
            "crashed-fc-1",
            &crashed_turn_id,
            1,
            ItemRole::Model,
            &ItemContent::FunctionCall {
                call_id: "crashed-call-1".to_owned(),
                name: "read_environment_summary".to_owned(),
                args_json: "{}".to_owned(),
                cancel_policy: CancelPolicy::NeedsUserConfirm,
            },
            None,
            None,
            now_ms,
        )
        .unwrap();
        let apr_item = ConversationItem::from_content(
            "crashed-apr-1",
            &crashed_turn_id,
            2,
            ItemRole::System,
            &ItemContent::ApprovalRequest {
                request_id: "crashed-req-1".to_owned(),
                tool_name: "read_environment_summary".to_owned(),
                summary: "Crashed pending approval".to_owned(),
                args_json: "{}".to_owned(),
                block_id: Some("crashed-apr-block".to_owned()),
                risk_reason: None,
                tainted_triggered: false,
                approval_binding_hash: None,
                target_rect: None,
                allow_app_for_turn: false,
                target_app_label: None,
            },
            None,
            None,
            now_ms,
        )
        .unwrap();
        host1.store().append_items(&[fc_item, apr_item]).unwrap();

        // Shut down instance 1 cleanly.
        assert!(AgentBridge::shutdown());

        // Reconstruct instance 2 in the EXACT SAME `data_dir` (zero grace for GC to prove
        // referenced blobs are retained while unreferenced orphans would be collected).
        let mock2 = Arc::new(MockLlmProvider::new());
        let host2 = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::clone(&mock2) as Arc<dyn furifuri_agent::AgentLlmProvider>,
            ToolRegistry::with_builtin_tools(),
            None,
            Some(33),
            Duration::ZERO,
        )
        .unwrap();

        // Startup crash recovery must have closed the crashed Running turn atomically.
        let recovered_turn = host2
            .store()
            .get_turn(&crashed_turn_id)
            .unwrap()
            .expect("crashed turn record exists");
        assert_eq!(recovered_turn.status, TurnStatus::Interrupted);
        assert_eq!(
            recovered_turn.interrupted.as_ref().map(|i| i.reason),
            Some(InterruptReason::Crash)
        );
        let recovered_items = host2.store().list_turn_items(&crashed_turn_id).unwrap();
        assert!(recovered_items.iter().any(|i| matches!(
            i.decode_content(),
            Ok(ItemContent::FunctionResponse { ref call_id, cancelled: true, .. })
            if call_id == "crashed-call-1"
        )));
        assert!(recovered_items.iter().any(|i| matches!(
            i.decode_content(),
            Ok(ItemContent::ApprovalDecision { ref request_id, status: ApprovalStatus::Expired, .. })
            if request_id == "crashed-req-1"
        )));

        // Referenced blob must survive restart + GC and be recoverable via UiBridge cold-start lookup.
        let restored_blob = UiBridge::get_blob_meta(blob.blob_id.clone())
            .expect("persisted blob must recover across cold start");
        assert_eq!(restored_blob.path, blob.path);
        assert_eq!(restored_blob.width, Some(2));
        assert_eq!(restored_blob.height, Some(2));
        assert!(PathBuf::from(&restored_blob.path).exists());

        // switch_conversation must hydrate full persisted history into the shared coalescer.
        let hydrated = AgentBridge::switch_conversation(conv.id.clone()).unwrap();
        assert_eq!(hydrated.conversation_id.as_deref(), Some(conv.id.as_str()));
        assert!(hydrated.blocks.iter().any(|b| b.content == "Remember this image"));
        assert!(hydrated.blocks.iter().any(|b| b.content == "Persisted reply before crash."));
        assert!(hydrated.blocks.iter().any(|b| {
            b.meta
                .as_ref()
                .is_some_and(|m| m.meta_type == "image" && m.blob_id.as_deref() == Some(blob.blob_id.as_str()))
        }));
        assert!(hydrated.blocks.iter().any(|b| {
            b.meta
                .as_ref()
                .is_some_and(|m| m.meta_type == "approval" && m.status.as_deref() == Some("expired"))
        }));

        assert!(AgentBridge::reset_test_runtime());
    }

    /// 5. Multi-session switch isolates late async events from the previous conversation.
    #[test]
    fn e2e_5_multi_session_switch_isolates_old_conversation_events() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("multi-session");
        let mock = Arc::new(MockLlmProvider::new());
        mock.push_step(MockStep::new(vec![
            MockStreamChunk::Delay(Duration::from_millis(60)),
            MockStreamChunk::Text("Late delta from Conversation A".to_owned()),
        ]));

        let host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::clone(&mock) as Arc<dyn furifuri_agent::AgentLlmProvider>,
            ToolRegistry::with_builtin_tools(),
            None,
            Some(33),
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        let conv_a = AgentBridge::create_conversation(Some("Conv A".to_owned()));
        let conv_b = AgentBridge::create_conversation(Some("Conv B".to_owned()));

        AgentBridge::switch_conversation(conv_a.id.clone()).unwrap();
        let ack_a = AgentBridge::send_turn(JsSendTurnInput {
            conversation_id: Some(conv_a.id.clone()),
            text: "Start slow reply in A".to_owned(),
            ..JsSendTurnInput::default()
        })
        .unwrap();

        // Immediately switch active conversation to B while A is still streaming.
        let snap_b = AgentBridge::switch_conversation(conv_b.id.clone()).unwrap();
        assert_eq!(snap_b.conversation_id.as_deref(), Some(conv_b.id.as_str()));
        assert!(snap_b.blocks.is_empty());

        // Wait until A's background turn finishes persisting to SQLite.
        assert!(wait_until(Duration::from_secs(2), || {
            host.store()
                .get_turn(&ack_a.turn_id)
                .ok()
                .flatten()
                .is_some_and(|t| t.status == TurnStatus::Completed)
        }));
        // Give the event pump a brief moment to process and filter out A's late events.
        std::thread::sleep(Duration::from_millis(30));

        // Conversation B projection MUST remain completely unpolluted.
        let current_b = UiBridge::get_snapshot();
        assert_eq!(current_b.conversation_id.as_deref(), Some(conv_b.id.as_str()));
        assert!(
            current_b.blocks.is_empty(),
            "Conversation B must have zero blocks from A, got {:?}",
            current_b.blocks
        );
        assert!(UiBridge::flush_patches(None).is_none());

        // Switching back to A hydrates A's completed turn cleanly from SQLite.
        let restored_a = AgentBridge::switch_conversation(conv_a.id.clone()).unwrap();
        assert_eq!(restored_a.conversation_id.as_deref(), Some(conv_a.id.as_str()));
        assert!(restored_a
            .blocks
            .iter()
            .any(|b| b.content == "Late delta from Conversation A"));

        assert!(AgentBridge::reset_test_runtime());
    }

    /// 6. Calling `shutdown()` mid-stream finishes strictly `< 150ms` and persists `Interrupted`.
    #[test]
    fn e2e_6_shutdown_mid_stream_completes_under_150ms_and_persists_interrupted() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("shutdown-budget");
        let mock = Arc::new(MockLlmProvider::new());
        mock.push_step(MockStep::new(vec![
            MockStreamChunk::Text("Partial streaming output".to_owned()),
            MockStreamChunk::Delay(Duration::from_secs(5)),
            MockStreamChunk::Text("Should never arrive".to_owned()),
        ]));

        let _host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::clone(&mock) as Arc<dyn furifuri_agent::AgentLlmProvider>,
            ToolRegistry::with_builtin_tools(),
            None,
            Some(33),
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        let ack = AgentBridge::send_turn(JsSendTurnInput {
            text: "Start long stream".to_owned(),
            ..JsSendTurnInput::default()
        })
        .unwrap();

        // Wait until streaming has visibly started before shutting down.
        assert!(wait_until(Duration::from_secs(2), || {
            let snap = UiBridge::get_snapshot();
            snap.blocks
                .iter()
                .any(|b| b.turn_id == ack.turn_id && b.content.contains("Partial streaming output"))
        }));

        let start = Instant::now();
        assert!(AgentBridge::shutdown());
        let elapsed = start.elapsed();
        let timings = agent_host::last_shutdown_timings().unwrap_or_default();
        assert!(
            elapsed < Duration::from_millis(150),
            "shutdown() exceeded 150ms budget: elapsed={:?} (turn_ms={:.2}, pump_ms={:.2}, store_ms={:.2}, tokio_ms={:.2}, host_total_ms={:.2})",
            elapsed,
            timings.turn_ms,
            timings.pump_ms,
            timings.store_ms,
            timings.tokio_ms,
            timings.total_ms
        );

        // Second shutdown call must be near-instant (< 10ms), idempotent, and panic-free.
        let second_start = Instant::now();
        assert!(AgentBridge::shutdown());
        let second_elapsed = second_start.elapsed();
        assert!(
            second_elapsed < Duration::from_millis(10),
            "second idempotent shutdown() exceeded 10ms budget: took {:?}",
            second_elapsed
        );

        // Reopen SQLite directly to verify the turn was atomically persisted as Interrupted.
        let store = SqliteConversationStore::open(dir.path.join("furifuri.sqlite")).unwrap();
        let persisted = store
            .get_turn(&ack.turn_id)
            .unwrap()
            .expect("interrupted turn persisted");
        assert_eq!(persisted.status, TurnStatus::Interrupted);
        assert_eq!(
            persisted.interrupted.as_ref().map(|i| i.reason),
            Some(InterruptReason::AppQuit)
        );
        store.shutdown().unwrap();

        assert!(AgentBridge::reset_test_runtime());
    }

    /// 7. Background event pump throttles bursts (~30ms) and wakes the capacity-1 `DirtySignal`
    ///    so engine-thread consumers flush coalesced `UiPatchBatch`es cleanly.
    #[test]
    fn e2e_7_event_pump_wakes_dirty_signal_and_flushes_coalesced_batches() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("dirty-signal-pump");
        let mock = Arc::new(MockLlmProvider::new());
        mock.push_step(MockStep::new(vec![
            MockStreamChunk::Text("chunk-1 ".to_owned()),
            MockStreamChunk::Text("chunk-2 ".to_owned()),
            MockStreamChunk::Text("chunk-3".to_owned()),
        ]));

        let _host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::clone(&mock) as Arc<dyn furifuri_agent::AgentLlmProvider>,
            ToolRegistry::with_builtin_tools(),
            None,
            Some(30),
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        let signal = Arc::new(DirtySignal::new());
        agent_host::install_patch_signal(Arc::clone(&signal));

        let ack = AgentBridge::send_turn(JsSendTurnInput {
            text: "Stream coalesced chunks".to_owned(),
            ..JsSendTurnInput::default()
        })
        .unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut batches = Vec::new();
        rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                assert!(!remaining.is_zero(), "timed out waiting for dirty signal wake");
                let woke = tokio::time::timeout(remaining, signal.wait())
                    .await
                    .expect("dirty signal must wake");
                assert!(woke);

                if let Some(batch) = UiBridge::flush_patches(None) {
                    let completed = batch
                        .ops
                        .iter()
                        .any(|op| op.op == "turn_completed" && op.turn_id == ack.turn_id);
                    batches.push(batch);
                    if completed {
                        break;
                    }
                }
            }
        });

        assert!(!batches.is_empty());
        let snap = UiBridge::get_snapshot();
        assert!(snap
            .blocks
            .iter()
            .any(|b| b.content == "chunk-1 chunk-2 chunk-3" && b.completed));

        agent_host::clear_patch_signal_if_matches(&signal);
        signal.close();
        assert!(AgentBridge::reset_test_runtime());
    }

    /// 8. Cross-thread `shutdown()` closes the active `DirtySignal`; subsequent subscription
    ///    detects `is_closed()` and automatically installs a fresh live signal.
    #[test]
    fn e2e_8_patch_subscribers_self_heal_after_cross_thread_signal_close() {
        let _lock = test_bridge_lock();
        let mut subs = PatchSubscribers::default();

        let first = prepare_patch_signal_if_needed(&mut subs)
            .expect("first subscribe must allocate a live DirtySignal");
        assert!(!first.is_closed());
        // While open, subsequent calls short-circuit.
        assert!(prepare_patch_signal_if_needed(&mut subs).is_none());

        // Simulate cross-thread shutdown/reset closing the global signal from another thread.
        std::thread::spawn(|| {
            if let Some(sig) = agent_host::take_active_patch_signal() {
                sig.close();
            }
        })
        .join()
        .unwrap();
        assert!(first.is_closed());

        // Even before the old loop finishes clearing `subs.signal`, preparing again detects
        // `is_closed()` and installs a fresh live DirtySignal.
        let second = prepare_patch_signal_if_needed(&mut subs)
            .expect("closed signal must be replaced automatically");
        assert!(!second.is_closed());
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(prepare_patch_signal_if_needed(&mut subs).is_none());

        agent_host::clear_patch_signal_if_matches(&second);
        second.close();
    }

    #[test]
    fn js_settings_view_omitting_voice_falls_back_to_default_voice_settings() {
        let mut view = JsSettingsView::from(AppSettings::default());
        assert!(view.voice.is_some());
        view.voice = None;
        let parsed = AppSettings::try_from(view).expect("omitted voice must default cleanly");
        assert_eq!(parsed.voice, VoiceSettings::default());
    }

    #[test]
    fn save_settings_with_omitted_voice_preserves_persisted_non_default_voice_settings() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("save-settings-voice");
        let _host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::new(MockLlmProvider::new()),
            ToolRegistry::with_builtin_tools(),
            None,
            None,
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        // First persist a non-default VoiceSettings (including Live transport fields).
        let mut initial = AgentBridge::get_settings();
        let custom_voice = crate::bridge_voice::JsVoiceSettingsView {
            tts_backend: "os_native".into(),
            tts_voice: "Aoede".into(),
            follow_up_window_ms: 9_000,
            voice_transport_mode: Some("live".into()),
            live_model: Some("gemini-live-1".into()),
            live_idle_sleep_secs: Some(90),
            live_hands_free_silence_secs: Some(25),
            input_device_id: Some("BuiltInMic".into()),
            ..crate::bridge_voice::JsVoiceSettingsView::default()
        };
        initial.voice = Some(custom_voice.clone());
        let saved_initial = AgentBridge::save_settings(initial).expect("save custom voice");
        assert_eq!(saved_initial.voice.as_ref(), Some(&custom_voice));

        // Now simulate a legacy M1 caller updating another field with `voice: None`.
        let mut legacy_update = AgentBridge::get_settings();
        legacy_update.show_l0_badge = true;
        legacy_update.voice = None;
        let saved_legacy = AgentBridge::save_settings(legacy_update)
            .expect("legacy save without voice should succeed");
        assert!(saved_legacy.show_l0_badge);
        assert_eq!(saved_legacy.voice.as_ref(), Some(&custom_voice));

        // Reloading confirms the non-default voice settings survived intact.
        let reloaded = AgentBridge::get_settings();
        assert!(reloaded.show_l0_badge);
        assert_eq!(reloaded.voice.as_ref(), Some(&custom_voice));

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn save_settings_validates_ptt_binding_and_normalizes_blank_combo_key() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("save-settings-ptt-validation");
        let _host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::new(MockLlmProvider::new()),
            ToolRegistry::with_builtin_tools(),
            None,
            None,
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        // 1. Blank combo key ("   ") normalizes cleanly to "Space" on save.
        let mut blank_combo = AgentBridge::get_settings();
        blank_combo.ptt_binding = JsPttKeySetting {
            kind: "combo".into(),
            modifier: None,
            modifiers: vec!["ctrl".into(), "shift".into()],
            key: Some("   ".into()),
        };
        let saved_combo =
            AgentBridge::save_settings(blank_combo).expect("blank combo key should normalize");
        assert_eq!(saved_combo.ptt_binding.kind, "combo");
        assert_eq!(saved_combo.ptt_binding.key.as_deref(), Some("Space"));
        assert_eq!(
            saved_combo.ptt_binding.modifiers,
            vec!["ctrl".to_owned(), "shift".to_owned()]
        );

        // 2. Invalid combo key ("Enter") must be rejected without mutating persisted settings.
        let mut invalid_key = saved_combo.clone();
        invalid_key.ptt_binding.key = Some("Enter".into());
        assert!(
            AgentBridge::save_settings(invalid_key).is_err(),
            "unsupported combo key must be rejected"
        );

        // 3. Combo without modifiers must be rejected.
        let mut empty_mods = saved_combo.clone();
        empty_mods.ptt_binding.modifiers = Vec::new();
        assert!(
            AgentBridge::save_settings(empty_mods).is_err(),
            "modifierless combo must be rejected"
        );

        // 4. Invalid single modifier must be rejected.
        let mut invalid_mod = saved_combo.clone();
        invalid_mod.ptt_binding = JsPttKeySetting {
            kind: "single_modifier".into(),
            modifier: Some("caps_lock".into()),
            modifiers: Vec::new(),
            key: None,
        };
        assert!(
            AgentBridge::save_settings(invalid_mod).is_err(),
            "unknown single modifier must be rejected"
        );

        // Persisted settings must remain untouched at the last valid combo binding.
        let persisted = AgentBridge::get_settings();
        assert_eq!(persisted.ptt_binding, saved_combo.ptt_binding);

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn m3_pr0_emergency_stop_bridge_halts_foreground_background_and_speech() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("estop-bridge");
        let mock = Arc::new(MockLlmProvider::new());
        mock.push_step(MockStep::new(vec![
            MockStreamChunk::Text("Slow foreground ".into()),
            MockStreamChunk::Delay(Duration::from_millis(500)),
            MockStreamChunk::Text("tail".into()),
        ]));
        mock.push_step(MockStep::new(vec![
            MockStreamChunk::Text("Slow background ".into()),
            MockStreamChunk::Delay(Duration::from_millis(500)),
            MockStreamChunk::Text("tail".into()),
        ]));

        let host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::clone(&mock) as Arc<dyn furifuri_agent::AgentLlmProvider>,
            ToolRegistry::with_builtin_tools(),
            None,
            None,
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        let fg_ack = AgentBridge::send_turn(JsSendTurnInput {
            text: "Start foreground".into(),
            ..JsSendTurnInput::default()
        })
        .unwrap();
        let bg_ack = AgentBridge::send_turn(JsSendTurnInput {
            conversation_id: Some(fg_ack.conversation_id.clone()),
            text: "Start background".into(),
            concurrency_policy: Some("background".into()),
            ..JsSendTurnInput::default()
        })
        .unwrap();

        std::thread::sleep(Duration::from_millis(40));

        let stopped = AgentBridge::emergency_stop();
        assert!(stopped.stopped_turns >= 2);
        assert_eq!(stopped.stopped_background_tasks, 1);

        assert!(wait_until(Duration::from_secs(2), || {
            let fg_done = host
                .store()
                .get_turn(&fg_ack.turn_id)
                .ok()
                .flatten()
                .is_some_and(|t| t.status == TurnStatus::Interrupted);
            let bg_done = host
                .store()
                .get_turn(&bg_ack.turn_id)
                .ok()
                .flatten()
                .is_some_and(|t| t.status == TurnStatus::Interrupted);
            fg_done && bg_done
        }));

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn m3_pr0_settings_bridge_roundtrips_m4_role_overrides_and_voice_api_base_url() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("m4-settings-bridge");
        let _host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::new(MockLlmProvider::new()),
            ToolRegistry::with_builtin_tools(),
            None,
            None,
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        let mut settings = AgentBridge::get_settings();
        settings.provider.planner_model = Some("gemini-3.8-pro".into());
        settings.provider.vision_model = Some("gemini-3.8-flash".into());
        settings.provider.summarizer_model = Some("gemini-3.5-flash-lite".into());
        if let Some(voice) = settings.voice.as_mut() {
            voice.api_base_url = Some("https://voice-custom.example.com".into());
        }

        let saved = AgentBridge::save_settings(settings.clone()).unwrap();
        assert_eq!(saved.provider.planner_model.as_deref(), Some("gemini-3.8-pro"));
        assert_eq!(saved.provider.vision_model.as_deref(), Some("gemini-3.8-flash"));
        assert_eq!(
            saved.provider.summarizer_model.as_deref(),
            Some("gemini-3.5-flash-lite")
        );
        assert_eq!(
            saved
                .voice
                .as_ref()
                .and_then(|v| v.api_base_url.as_deref()),
            Some("https://voice-custom.example.com")
        );

        let reloaded = AgentBridge::get_settings();
        assert_eq!(reloaded, saved);

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn m3_pr0_r3_f4_emergency_stop_bridge_bounds_slow_must_complete_and_cancels_ptt() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("estop-r3-f4");
        let mock = Arc::new(MockLlmProvider::new());
        mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
            "c-slow-mc-bridge",
            "record_turn_checkpoint",
            json!({ "label": "slow-bridge-write" }),
            None,
        )]));

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(
            furifuri_agent::RecordTurnCheckpointTool::with_delay(Duration::from_secs(5)),
        ));

        let host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::clone(&mock) as Arc<dyn furifuri_agent::AgentLlmProvider>,
            registry,
            None,
            None,
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        // Install offline mock voice runtime and start an active PTT STT session (F4).
        let voice_res = crate::bridge_voice::VoiceBridge::configure_test_voice_runtime(
            crate::bridge_voice::JsTestVoiceRuntimeConfig {
                stt_partials: Some(vec!["正在说话".into()]),
                stt_final: Some("完整语音".into()),
                ..crate::bridge_voice::JsTestVoiceRuntimeConfig::default()
            },
        );
        assert!(voice_res.accepted);

        // Start a turn running a 5s MustComplete tool AND hold PTT active simultaneously.
        let ack = AgentBridge::send_turn(JsSendTurnInput {
            text: "Run slow checkpoint".into(),
            ..JsSendTurnInput::default()
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(40));
        let _ = crate::bridge_ptt::Ptt::simulate_key_down();
        assert!(wait_until(Duration::from_secs(1), || {
            crate::bridge_voice::VoiceBridge::get_voice_status().stt_active
        }));

        let started = Instant::now();
        let res = AgentBridge::emergency_stop();
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(250),
            "AgentBridge::emergency_stop must not freeze engine thread on slow MustComplete tool, took {elapsed:?}"
        );
        assert!(
            !crate::bridge_voice::VoiceBridge::get_voice_status().stt_active,
            "F4: emergency_stop must cancel active PTT recording/STT session"
        );
        assert_eq!(
            crate::bridge_ptt::Ptt::get_status().state,
            "idle",
            "R2-2: emergency_stop must reset PttRuntime state machine to idle"
        );
        assert!(wait_until(Duration::from_secs(2), || {
            host.store()
                .get_turn(&ack.turn_id)
                .ok()
                .flatten()
                .is_some_and(|t| t.status == TurnStatus::Interrupted)
        }));
        let snap = UiBridge::get_snapshot();
        assert_eq!(
            snap.axes.as_ref().map(|a| a.input_state.as_str()),
            Some("off"),
            "F4: InputAxis must reset to off after emergency_stop"
        );
        // Releasing the simulated held key and pressing again must cleanly start a new STT session.
        let _ = crate::bridge_ptt::Ptt::simulate_key_up();
        let _ = crate::bridge_ptt::Ptt::simulate_key_down();
        assert!(
            wait_until(Duration::from_secs(1), || {
                crate::bridge_voice::VoiceBridge::get_voice_status().stt_active
            }),
            "R2-2: next PTT press after emergency_stop must start a fresh STT session"
        );
        let _ = crate::bridge_ptt::Ptt::cancel();
        let _ = crate::bridge_ptt::Ptt::simulate_key_up();
        let _ = res;

        assert!(AgentBridge::reset_test_runtime());
    }

    /// M3-PR0 Required-R2-2: Emergency stop during `TapToLatch` (`latched` state) resets
    /// `PttRuntime` cleanly to `idle` so the very next PTT press immediately starts a new STT
    /// session instead of being swallowed by a stale `Latched` state.
    #[test]
    fn m3_pr0_r2_2_emergency_stop_resets_tap_to_latch_ptt_and_allows_immediate_repress() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("estop-r2-2-latch");
        let mock = Arc::new(MockLlmProvider::new());

        let _host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::clone(&mock) as Arc<dyn furifuri_agent::AgentLlmProvider>,
            ToolRegistry::new(),
            None,
            None,
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        let voice_res = crate::bridge_voice::VoiceBridge::configure_test_voice_runtime(
            crate::bridge_voice::JsTestVoiceRuntimeConfig {
                stt_partials: Some(vec!["短按锁定中".into()]),
                stt_final: Some("完成".into()),
                ..crate::bridge_voice::JsTestVoiceRuntimeConfig::default()
            },
        );
        assert!(voice_res.accepted);

        // Short tap (< 250ms) transitions PttRuntime into `latched` (TapToLatch).
        let _ = crate::bridge_ptt::Ptt::simulate_key_down();
        let _ = crate::bridge_ptt::Ptt::simulate_key_up();
        assert_eq!(
            crate::bridge_ptt::Ptt::get_status().state,
            "latched",
            "short tap must enter latched TapToLatch state"
        );
        assert!(wait_until(Duration::from_secs(1), || {
            crate::bridge_voice::VoiceBridge::get_voice_status().stt_active
        }));

        // Emergency stop must reset PttRuntime back to `idle` and stop STT.
        let _ = AgentBridge::emergency_stop();
        assert_eq!(
            crate::bridge_ptt::Ptt::get_status().state,
            "idle",
            "emergency_stop must reset TapToLatch PttRuntime to idle"
        );
        assert!(
            !crate::bridge_voice::VoiceBridge::get_voice_status().stt_active,
            "emergency_stop must cancel latched STT session"
        );

        // Next single PTT press must NOT be swallowed as a latch-release; it must start a fresh
        // PTT/STT session immediately.
        let next_status = crate::bridge_ptt::Ptt::simulate_key_down();
        assert_ne!(
            next_status.state, "idle",
            "next PTT press after emergency_stop must start a new active PTT state"
        );
        assert!(
            wait_until(Duration::from_secs(1), || {
                crate::bridge_voice::VoiceBridge::get_voice_status().stt_active
            }),
            "next PTT press after emergency_stop must start a new STT session"
        );
        let _ = crate::bridge_ptt::Ptt::cancel();
        let _ = crate::bridge_ptt::Ptt::simulate_key_up();

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn m3_pr2a_js_desktop_settings_dto_roundtrip_preserves_on_omit_and_rejects_never() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("desktop-settings-dto");
        let _host = install_test_host(
            dir.path.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::new(MockLlmProvider::new()),
            ToolRegistry::with_builtin_tools(),
            None,
            None,
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();

        // Default desktop settings roundtrip via AgentBridge::get_settings.
        let initial = AgentBridge::get_settings();
        assert_eq!(
            initial.desktop,
            Some(JsDesktopSettingsView {
                approval_mode: Some("strict".to_owned()),
                open_app_approval: "tainted".to_owned(),
                open_url_approval: "tainted".to_owned(),
                quit_app_approval: Some("always".to_owned()),
                screen_capture_enabled: Some(false),
                ax_read_enabled: Some(false),
                ui_control_enabled: Some(false),
            })
        );

        // Save `relaxed` approval_mode, `always` for open_app, `tainted` for open_url & quit_app, `screen_capture_enabled: true`, `ax_read_enabled: true`, `ui_control_enabled: true`.
        let mut next = initial.clone();
        next.desktop = Some(JsDesktopSettingsView {
            approval_mode: Some("relaxed".to_owned()),
            open_app_approval: "always".to_owned(),
            open_url_approval: "tainted".to_owned(),
            quit_app_approval: Some("tainted".to_owned()),
            screen_capture_enabled: Some(true),
            ax_read_enabled: Some(true),
            ui_control_enabled: Some(true),
        });
        let saved = AgentBridge::save_settings(next).unwrap();
        assert_eq!(
            saved.desktop,
            Some(JsDesktopSettingsView {
                approval_mode: Some("relaxed".to_owned()),
                open_app_approval: "always".to_owned(),
                open_url_approval: "tainted".to_owned(),
                quit_app_approval: Some("tainted".to_owned()),
                screen_capture_enabled: Some(true),
                ax_read_enabled: Some(true),
                ui_control_enabled: Some(true),
            })
        );

        // Legacy caller omitting `desktop: None` preserves previously persisted values.
        let mut legacy = saved.clone();
        legacy.desktop = None;
        let preserved = AgentBridge::save_settings(legacy).unwrap();
        assert_eq!(
            preserved.desktop,
            Some(JsDesktopSettingsView {
                approval_mode: Some("relaxed".to_owned()),
                open_app_approval: "always".to_owned(),
                open_url_approval: "tainted".to_owned(),
                quit_app_approval: Some("tainted".to_owned()),
                screen_capture_enabled: Some(true),
                ax_read_enabled: Some(true),
                ui_control_enabled: Some(true),
            })
        );

        // Legacy caller omitting `approval_mode: None`, `quit_app_approval: None`, `screen_capture_enabled: None`, `ax_read_enabled: None`, `ui_control_enabled: None` preserves persisted values.
        let mut partial_desktop = preserved.clone();
        partial_desktop.desktop = Some(JsDesktopSettingsView {
            approval_mode: None,
            open_app_approval: "always".to_owned(),
            open_url_approval: "tainted".to_owned(),
            quit_app_approval: None,
            screen_capture_enabled: None,
            ax_read_enabled: None,
            ui_control_enabled: None,
        });
        let preserved_partial = AgentBridge::save_settings(partial_desktop).unwrap();
        assert_eq!(
            preserved_partial.desktop,
            Some(JsDesktopSettingsView {
                approval_mode: Some("relaxed".to_owned()),
                open_app_approval: "always".to_owned(),
                open_url_approval: "tainted".to_owned(),
                quit_app_approval: Some("tainted".to_owned()),
                screen_capture_enabled: Some(true),
                ax_read_enabled: Some(true),
                ui_control_enabled: Some(true),
            })
        );

        // Attempting to weaken policy to `never` or set disallowed `autonomous` mode is rejected.
        let mut invalid = preserved_partial.clone();
        invalid.desktop = Some(JsDesktopSettingsView {
            approval_mode: Some("strict".to_owned()),
            open_app_approval: "never".to_owned(),
            open_url_approval: "tainted".to_owned(),
            quit_app_approval: Some("always".to_owned()),
            screen_capture_enabled: Some(false),
            ax_read_enabled: Some(false),
            ui_control_enabled: Some(false),
        });
        assert!(AgentBridge::save_settings(invalid).is_err());

        let mut invalid_quit = preserved_partial.clone();
        invalid_quit.desktop = Some(JsDesktopSettingsView {
            approval_mode: Some("strict".to_owned()),
            open_app_approval: "tainted".to_owned(),
            open_url_approval: "tainted".to_owned(),
            quit_app_approval: Some("never".to_owned()),
            screen_capture_enabled: Some(false),
            ax_read_enabled: Some(false),
            ui_control_enabled: Some(false),
        });
        assert!(AgentBridge::save_settings(invalid_quit).is_err());

        let mut invalid_mode = preserved_partial;
        invalid_mode.desktop = Some(JsDesktopSettingsView {
            approval_mode: Some("autonomous".to_owned()),
            open_app_approval: "tainted".to_owned(),
            open_url_approval: "tainted".to_owned(),
            quit_app_approval: Some("always".to_owned()),
            screen_capture_enabled: Some(false),
            ax_read_enabled: Some(false),
            ui_control_enabled: Some(false),
        });
        assert!(AgentBridge::save_settings(invalid_mode).is_err());

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn m3_pr2b_screen_capture_bridge_status_request_and_composer_blob_dto() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("screen-capture-bridge");

        // Configure test runtime with initially denied permission.
        let cfg = json!({
            "data_dir": dir.path.to_string_lossy(),
            "screen_capture_permission": "denied",
            "screen_capture_grant_on_request": true,
            "steps": []
        });
        assert!(AgentBridge::configure_test_mock_runtime(cfg.to_string()).unwrap());

        // 1. Read-only status reports denied + disabled by default (zero TCC prompt).
        let status = AgentBridge::get_screen_capture_status();
        assert_eq!(status.permission_status, "denied");
        assert!(!status.enabled);
        assert!(status.supported);
        assert_eq!(status.last_captured_at_ms, None);

        // 2. Composer capture while denied returns structured os_permission_required without blob.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let denied_res = rt.block_on(AgentBridge::capture_screen_for_composer());
        assert!(!denied_res.ok);
        assert_eq!(denied_res.status, "os_permission_required");
        assert!(denied_res.blob_id.is_none());
        assert!(denied_res.message.as_deref().is_some_and(|m| !m.is_empty()));

        // 3. Explicit permission request grants mock permission.
        let requested = AgentBridge::request_screen_capture_permission();
        assert_eq!(requested.permission_status, "granted");
        assert!(requested.supported);

        // 4. Composer capture succeeds, stores JPEG in BlobStore, and returns lightweight DTO (no Base64).
        let ok_res = rt.block_on(AgentBridge::capture_screen_for_composer());
        assert!(ok_res.ok);
        assert_eq!(ok_res.status, "ok");
        let blob_id = ok_res.blob_id.expect("composer capture must return blob_id");
        assert_eq!(ok_res.mime.as_deref(), Some("image/jpeg"));
        assert_eq!(ok_res.width, Some(1568));
        assert_eq!(ok_res.height, Some(980));
        assert!(ok_res.byte_len.unwrap_or(0) > 0);
        assert!(ok_res.file_url.as_deref().is_some_and(|u| u.starts_with("file://")));

        let host = agent_host::ensure_host().unwrap();
        let bytes = host.blobs().read_bytes(&blob_id).unwrap();
        assert!(furifuri_desktop::is_valid_jpeg_magic(&bytes));

        let refreshed = AgentBridge::get_screen_capture_status();
        assert!(refreshed.last_captured_at_ms.is_some());
        assert!(
            refreshed
                .last_capture_summary
                .as_deref()
                .is_some_and(|s| s.contains("已看屏"))
        );

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn m3_pr3_persona_settings_preserve_omitted_and_memory_bridge_crud() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("persona-memory-bridge");
        let cfg = json!({
            "data_dir": dir.path.to_string_lossy(),
            "steps": []
        });
        assert!(AgentBridge::configure_test_mock_runtime(cfg.to_string()).unwrap());

        // 1. Default persona settings roundtrip cleanly.
        let initial = AgentBridge::get_settings();
        assert_eq!(
            initial.persona,
            Some(JsPersonaSettingsView {
                companion_name: "Furifuri".to_owned(),
                user_nickname: String::new(),
                persona_prompt: String::new(),
                memory_enabled: true,
            })
        );

        // 2. Save custom persona settings.
        let mut custom = initial;
        custom.persona = Some(JsPersonaSettingsView {
            companion_name: "  Mochi\u{202E}  ".to_owned(),
            user_nickname: "Lo".to_owned(),
            persona_prompt: "Warm & concise.".to_owned(),
            memory_enabled: false,
        });
        let saved = AgentBridge::save_settings(custom).unwrap();
        assert_eq!(
            saved.persona,
            Some(JsPersonaSettingsView {
                companion_name: "Mochi".to_owned(),
                user_nickname: "Lo".to_owned(),
                persona_prompt: "Warm & concise.".to_owned(),
                memory_enabled: false,
            })
        );

        // 3. Legacy caller omitting `persona: None` MUST preserve persisted persona!
        let mut legacy = saved.clone();
        legacy.persona = None;
        let preserved = AgentBridge::save_settings(legacy).unwrap();
        assert_eq!(preserved.persona, saved.persona);

        // 4. Async memory CRUD bridge methods work end-to-end and clear tainted on manual edit.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            assert!(AgentBridge::list_memories().await.unwrap().is_empty());

            let tainted_mem = AgentBridge::upsert_memory(JsUpsertMemoryInput {
                key: "screen_note".to_owned(),
                content: "Extracted from screenshot".to_owned(),
                category: Some("note".to_owned()),
                tainted: Some(true),
            })
            .await
            .unwrap();
            assert!(tainted_mem.tainted);

            // Manual edit with `tainted: None` defaults to `false` (clears tainted badge).
            let cleaned = AgentBridge::update_memory(JsUpdateMemoryInput {
                id: tainted_mem.id.clone(),
                key: "screen_note".to_owned(),
                content: "Verified by user".to_owned(),
                category: Some("workflow".to_owned()),
                tainted: None,
            })
            .await
            .unwrap();
            assert!(!cleaned.tainted);
            assert_eq!(cleaned.category, "workflow");

            let all = AgentBridge::list_memories().await.unwrap();
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].content, "Verified by user");

            assert!(AgentBridge::delete_memory(cleaned.id).await.unwrap());
            assert!(AgentBridge::list_memories().await.unwrap().is_empty());

            AgentBridge::upsert_memory(JsUpsertMemoryInput {
                key: "k1".to_owned(),
                content: "v1".to_owned(),
                category: None,
                tainted: None,
            })
            .await
            .unwrap();
            assert_eq!(AgentBridge::clear_memories().await.unwrap(), 1);
            assert!(AgentBridge::list_memories().await.unwrap().is_empty());
        });

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn m4_pr3_overlay_manager_ttl_token_guard_approval_preview_and_ax_read_wiring() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("m4-pr3-overlay-ax");

        let cfg = json!({
            "data_dir": dir.path.to_string_lossy(),
            "ax_permission": "denied",
            "ax_grant_on_request": true,
            "ax_read_enabled": false,
            "approval_preview_tool_rect": { "x": 320, "y": 140, "width": 180, "height": 42 },
            "steps": [
                {
                    "chunks": [
                        {
                            "type": "function_call",
                            "call_id": "call-read-ui-1",
                            "name": "read_ui",
                            "args": {}
                        }
                    ]
                },
                {
                    "chunks": [
                        {
                            "type": "function_call",
                            "call_id": "call-hl-1",
                            "name": "highlight_element",
                            "args": { "element_id": "#1", "label": "地址栏", "duration_ms": 2000 }
                        }
                    ]
                },
                {
                    "chunks": [{ "type": "text", "text": "已高亮目标地址栏。" }]
                },
                {
                    "chunks": [
                        {
                            "type": "function_call",
                            "call_id": "call-apr-prev-1",
                            "name": "mock_approval_preview_action",
                            "args": { "label": "发送消息按钮" }
                        }
                    ]
                },
                {
                    "chunks": [{ "type": "text", "text": "操作已完成。" }]
                }
            ]
        });
        assert!(AgentBridge::configure_test_mock_runtime(cfg.to_string()).unwrap());

        // 1. Accessibility three-state status: disabled + denied -> request -> disabled + granted -> enable -> ready.
        let s0 = AgentBridge::get_accessibility_status();
        assert!(!s0.enabled);
        assert_eq!(s0.os_permission, "denied");
        assert_eq!(s0.status, "disabled_in_app_settings");

        let s1 = AgentBridge::request_accessibility_permission();
        assert!(!s1.enabled);
        assert_eq!(s1.os_permission, "granted");
        assert_eq!(s1.status, "disabled_in_app_settings");

        let mut settings = AgentBridge::get_settings();
        settings.desktop.as_mut().unwrap().ax_read_enabled = Some(true);
        AgentBridge::save_settings(settings).unwrap();
        let s2 = AgentBridge::get_accessibility_status();
        assert!(s2.enabled);
        assert_eq!(s2.os_permission, "granted");
        assert_eq!(s2.status, "ready");

        // 2. Rapid consecutive overlay highlights: old short TTL must NEVER clear newer token!
        let host = agent_host::ensure_host().unwrap();
        let seen_events = Arc::new(std::sync::Mutex::new(Vec::<Option<OverlayHighlightState>>::new()));
        let seen_cb = Arc::clone(&seen_events);
        let sub_id = host.overlay_manager().subscribe(Arc::new(move |ev| {
            seen_cb.lock().unwrap().push(ev);
        }));

        let first = AgentBridge::trigger_test_overlay_highlight(
            "pointer".to_owned(),
            JsOverlayRect {
                x: 10,
                y: 20,
                width: 100,
                height: 30,
            },
            Some("Old".to_owned()),
            None,
            Some(50),
        )
        .unwrap();
        let second = AgentBridge::trigger_test_overlay_highlight(
            "pointer".to_owned(),
            JsOverlayRect {
                x: 200,
                y: 300,
                width: 120,
                height: 40,
            },
            Some("New".to_owned()),
            None,
            Some(120),
        )
        .unwrap();
        assert!(second.token > first.token);

        std::thread::sleep(Duration::from_millis(75));
        let mid = AgentBridge::get_overlay_highlight()
            .expect("old 50ms timer MUST NOT clear newer token");
        assert_eq!(mid.token, second.token);
        assert_eq!(mid.label.as_deref(), Some("New"));

        // After second TTL elapses, overlay clears automatically.
        assert!(wait_until(Duration::from_millis(400), || {
            AgentBridge::get_overlay_highlight().is_none()
        }));
        host.overlay_manager().unsubscribe(sub_id);
        assert!(seen_events.lock().unwrap().len() >= 3);

        // 3. Real turn: read_ui caches mock Safari snapshot -> highlight_element resolves `#1` -> sets overlay!
        let ack1 = AgentBridge::send_turn(JsSendTurnInput {
            text: "帮我高亮地址栏".to_owned(),
            ..JsSendTurnInput::default()
        })
        .unwrap();
        assert!(ack1.accepted);
        assert!(wait_until(Duration::from_secs(2), || {
            UiBridge::get_snapshot()
                .blocks
                .iter()
                .any(|b| b.content.contains("已高亮目标地址栏") && b.completed)
        }));
        let hl = AgentBridge::get_overlay_highlight()
            .expect("highlight_element must populate active overlay highlight");
        assert_eq!(hl.kind, "pointer");
        assert_eq!(
            hl.rect,
            JsOverlayRect {
                x: 260,
                y: 96,
                width: 680,
                height: 28,
            }
        );
        assert_eq!(hl.label.as_deref(), Some("地址栏"));

        // Manual clearOverlayHighlight clears immediately.
        assert!(AgentBridge::clear_overlay_highlight());
        assert!(AgentBridge::get_overlay_highlight().is_none());

        // 4. ApprovalRequested with target_rect automatically shows ApprovalPreview overlay,
        //    and ApprovalResolved immediately clears it!
        let ack2 = AgentBridge::send_turn(JsSendTurnInput {
            text: "帮我点击发送按钮".to_owned(),
            ..JsSendTurnInput::default()
        })
        .unwrap();
        assert!(ack2.accepted);

        let mut req_id = None;
        assert!(wait_until(Duration::from_secs(2), || {
            let Some(ov) = AgentBridge::get_overlay_highlight() else {
                return false;
            };
            if ov.kind == "approval_preview" && ov.request_id.is_some() {
                req_id = ov.request_id.clone();
                return true;
            }
            false
        }));
        let active_apr_ov = AgentBridge::get_overlay_highlight().unwrap();
        assert_eq!(
            active_apr_ov.rect,
            JsOverlayRect {
                x: 320,
                y: 140,
                width: 180,
                height: 42,
            }
        );
        assert_eq!(active_apr_ov.label.as_deref(), Some("发送消息按钮"));

        // Verify JsBlockMeta also carries target_rect.
        assert!(UiBridge::get_snapshot().blocks.iter().any(|b| {
            b.meta.as_ref().is_some_and(|m| {
                m.meta_type == "approval"
                    && m.target_rect
                        == Some(JsOverlayRect {
                            x: 320,
                            y: 140,
                            width: 180,
                            height: 42,
                        })
            })
        }));

        // Approving immediately clears ApprovalPreview overlay.
        let resolved = AgentBridge::resolve_approval(JsApprovalDecisionInput {
            request_id: req_id.unwrap(),
            approved: true,
            reason: None,
            scope: None,
        })
        .unwrap();
        assert!(resolved.applied);
        assert!(wait_until(Duration::from_secs(2), || {
            AgentBridge::get_overlay_highlight().is_none()
        }));

        // 5. EmergencyStop clears any active overlay immediately.
        AgentBridge::trigger_test_overlay_highlight(
            "pointer".to_owned(),
            JsOverlayRect {
                x: 50,
                y: 50,
                width: 80,
                height: 30,
            },
            Some("Before E-Stop".to_owned()),
            None,
            Some(5000),
        )
        .unwrap();
        assert!(AgentBridge::get_overlay_highlight().is_some());
        let _ = AgentBridge::emergency_stop();
        assert!(AgentBridge::get_overlay_highlight().is_none());

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn m4_pr3_overlay_priority_bg_fallback_and_non_stealing() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let mgr = agent_host::OverlayHighlightManager::new(shutdown, Some("conv-a".to_owned()));

        let rect_fg = OverlayRect::new(10, 10, 100, 30).unwrap();
        let rect_bg1 = OverlayRect::new(200, 20, 120, 32).unwrap();
        let rect_bg2 = OverlayRect::new(400, 30, 140, 34).unwrap();
        let rect_ptr = OverlayRect::new(600, 40, 90, 24).unwrap();

        // Pointer shown first; foreground approval supersedes it immediately.
        mgr.show_pointer(&handle, Some("conv-a".to_owned()), rect_ptr, Some("Ptr".to_owned()), None);
        assert_eq!(mgr.current().unwrap().kind, OverlayHighlightKind::Pointer);

        mgr.register_approval_preview(
            &handle,
            "conv-a".to_owned(),
            "turn-fg".to_owned(),
            "req-fg".to_owned(),
            false,
            Some(rect_fg),
            Some("FG Action".to_owned()),
            None,
        );
        assert_eq!(mgr.current().unwrap().request_id.as_deref(), Some("req-fg"));
        assert_eq!(mgr.current().unwrap().rect, rect_fg);

        // Concurrent background approvals arrive while req-fg is pending: MUST NOT steal highlight!
        mgr.register_approval_preview(
            &handle,
            "conv-a".to_owned(),
            "turn-bg1".to_owned(),
            "req-bg1".to_owned(),
            true,
            Some(rect_bg1),
            Some("BG 1".to_owned()),
            None,
        );
        mgr.register_approval_preview(
            &handle,
            "conv-a".to_owned(),
            "turn-bg2".to_owned(),
            "req-bg2".to_owned(),
            true,
            Some(rect_bg2),
            Some("BG 2".to_owned()),
            None,
        );
        assert_eq!(
            mgr.current().unwrap().request_id.as_deref(),
            Some("req-fg"),
            "background approvals must not preempt foreground approval"
        );

        // Resolving foreground req-fg automatically falls back to FIFO first background req-bg1.
        assert!(mgr.resolve_approval("req-fg"));
        let cur = mgr.current().expect("must fall back to req-bg1");
        assert_eq!(cur.request_id.as_deref(), Some("req-bg1"));
        assert_eq!(cur.rect, rect_bg1);

        // Resolving later req-bg2 MUST NOT extinguish req-bg1!
        assert!(mgr.resolve_approval("req-bg2"));
        let still_bg1 = mgr.current().expect("resolving req-bg2 must keep req-bg1 lit");
        assert_eq!(still_bg1.request_id.as_deref(), Some("req-bg1"));

        // A foreground approval with target_rect=None hides req-bg1 while pending (no mis-pointing),
        // then restoring req-bg1 once resolved.
        mgr.register_approval_preview(
            &handle,
            "conv-a".to_owned(),
            "turn-fg2".to_owned(),
            "req-fg-norect".to_owned(),
            false,
            None,
            Some("Quit App".to_owned()),
            None,
        );
        assert!(
            mgr.current().is_none(),
            "foreground approval without rect must suppress lower-priority bg rect"
        );
        assert!(mgr.resolve_approval("req-fg-norect"));
        assert_eq!(mgr.current().unwrap().request_id.as_deref(), Some("req-bg1"));

        // Resolving final approval falls back cleanly to unexpired Pointer.
        assert!(mgr.resolve_approval("req-bg1"));
        let ptr = mgr.current().expect("should fall back to unexpired pointer");
        assert_eq!(ptr.kind, OverlayHighlightKind::Pointer);
        assert_eq!(ptr.rect, rect_ptr);
    }

    #[test]
    fn m4_pr3_foreground_interrupt_preserves_bg_approval_while_emergency_stop_clears_all() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("m4-pr3-fg-interrupt-vs-bg");

        let cfg = json!({
            "data_dir": dir.path.to_string_lossy(),
            "approval_preview_tool_rect": { "x": 150, "y": 220, "width": 160, "height": 36 },
            "steps": [
                {
                    "chunks": [
                        {
                            "type": "function_call",
                            "call_id": "call-bg-apr",
                            "name": "mock_approval_preview_action",
                            "args": { "label": "后台发送" }
                        }
                    ]
                },
                {
                    "chunks": [
                        { "type": "delay", "ms": 2000 },
                        { "type": "text", "text": "slow foreground" }
                    ]
                }
            ]
        });
        assert!(AgentBridge::configure_test_mock_runtime(cfg.to_string()).unwrap());

        let conv = AgentBridge::create_conversation(Some("Interrupt Isolation".to_owned()));
        let _ = AgentBridge::switch_conversation(conv.id.clone()).unwrap();

        // 1. Start background task that blocks awaiting approval with target_rect.
        let bg_ack = AgentBridge::send_turn(JsSendTurnInput {
            conversation_id: Some(conv.id.clone()),
            text: "后台执行操作".to_owned(),
            concurrency_policy: Some("background".to_owned()),
            ..JsSendTurnInput::default()
        })
        .unwrap();
        assert!(bg_ack.accepted);

        let mut bg_req_id = None;
        assert!(wait_until(Duration::from_secs(2), || {
            let Some(ov) = AgentBridge::get_overlay_highlight() else {
                return false;
            };
            if ov.kind == "approval_preview" && ov.label.as_deref() == Some("后台发送") {
                bg_req_id = ov.request_id.clone();
                return true;
            }
            false
        }));
        let bg_req_id = bg_req_id.expect("background approval request_id");

        // 2. Also set a conversation Pointer (hidden beneath pending bg approval) and start a slow
        //    foreground turn, then interrupt ONLY the foreground turn.
        let _ = AgentBridge::trigger_test_overlay_highlight(
            "pointer".to_owned(),
            JsOverlayRect {
                x: 20,
                y: 20,
                width: 40,
                height: 20,
            },
            Some("FG Ptr".to_owned()),
            None,
            Some(5000),
        )
        .unwrap();
        let fg_ack = AgentBridge::send_turn(JsSendTurnInput {
            conversation_id: Some(conv.id.clone()),
            text: "前台慢任务".to_owned(),
            concurrency_policy: Some("interrupt".to_owned()),
            ..JsSendTurnInput::default()
        })
        .unwrap();
        assert!(fg_ack.accepted);

        // Interrupt foreground turn: MUST NOT extinguish the pending background ApprovalPreview!
        let interrupt_res = AgentBridge::interrupt_turn(Some(JsInterruptTurnInput {
            conversation_id: Some(conv.id.clone()),
            turn_id: Some(fg_ack.turn_id.clone()),
            reason: Some("user_cancel".to_owned()),
        }));
        assert!(interrupt_res.interrupted);

        // Give event pump time to process TurnInterrupted for the foreground turn.
        std::thread::sleep(Duration::from_millis(80));
        let still_bg = AgentBridge::get_overlay_highlight()
            .expect("foreground interrupt MUST preserve pending background ApprovalPreview");
        assert_eq!(still_bg.kind, "approval_preview");
        assert_eq!(still_bg.request_id.as_deref(), Some(bg_req_id.as_str()));

        // 3. EmergencyStop globally clears everything (including background ApprovalPreview).
        let _ = AgentBridge::emergency_stop();
        assert!(AgentBridge::get_overlay_highlight().is_none());

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn m4_pr3_inactive_conversation_isolation_switch_recompute_and_delete_cleanup() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("m4-pr3-conv-isolation");

        let cfg = json!({
            "data_dir": dir.path.to_string_lossy(),
            "steps": []
        });
        assert!(AgentBridge::configure_test_mock_runtime(cfg.to_string()).unwrap());

        let conv_a = AgentBridge::create_conversation(Some("Conv A".to_owned()));
        let conv_b = AgentBridge::create_conversation(Some("Conv B".to_owned()));
        // Activate Conv A.
        let _ = AgentBridge::switch_conversation(conv_a.id.clone()).unwrap();

        let host = agent_host::ensure_host().unwrap();
        let rect_a_ptr = OverlayRect::new(30, 30, 80, 24).unwrap();
        let rect_b_apr = OverlayRect::new(420, 180, 200, 44).unwrap();

        // Pointer active in Conv A.
        host.overlay_manager().show_pointer(
            host.rt_handle(),
            Some(conv_a.id.clone()),
            rect_a_ptr,
            Some("Conv A Ptr".to_owned()),
            None,
        );
        assert_eq!(
            AgentBridge::get_overlay_highlight().unwrap().label.as_deref(),
            Some("Conv A Ptr")
        );

        // Non-active Conv B receives an ApprovalRequested: MUST NOT hijack Conv A's desktop!
        host.overlay_manager().register_approval_preview(
            host.rt_handle(),
            conv_b.id.clone(),
            "turn-b".to_owned(),
            "req-b".to_owned(),
            false,
            Some(rect_b_apr),
            Some("Conv B Action".to_owned()),
            None,
        );
        let cur_on_a = AgentBridge::get_overlay_highlight().unwrap();
        assert_eq!(cur_on_a.kind, "pointer");
        assert_eq!(cur_on_a.label.as_deref(), Some("Conv A Ptr"));

        // Switching to Conv B clears Conv A's Pointer and immediately surfaces Conv B's ApprovalPreview!
        let _ = AgentBridge::switch_conversation(conv_b.id.clone()).unwrap();
        let cur_on_b = AgentBridge::get_overlay_highlight()
            .expect("switching to Conv B must restore its pending ApprovalPreview");
        assert_eq!(cur_on_b.kind, "approval_preview");
        assert_eq!(cur_on_b.request_id.as_deref(), Some("req-b"));
        assert_eq!(cur_on_b.label.as_deref(), Some("Conv B Action"));

        // Switching back to Conv A hides Conv B's approval and does NOT resurrect cleared Pointer.
        let _ = AgentBridge::switch_conversation(conv_a.id.clone()).unwrap();
        assert!(AgentBridge::get_overlay_highlight().is_none());

        // Switching back to Conv B restores req-b, then deleting Conv B purges its pending approvals.
        let _ = AgentBridge::switch_conversation(conv_b.id.clone()).unwrap();
        assert_eq!(
            AgentBridge::get_overlay_highlight()
                .unwrap()
                .request_id
                .as_deref(),
            Some("req-b")
        );
        assert!(AgentBridge::delete_conversation(conv_b.id));
        assert!(AgentBridge::get_overlay_highlight().is_none());

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn m4_pr3_overlay_shutdown_guard_drops_concurrent_show() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let mgr = agent_host::OverlayHighlightManager::new(
            shutdown.clone(),
            Some("conv-shut".to_owned()),
        );
        let rect = OverlayRect::new(100, 100, 120, 40).unwrap();

        assert!(
            mgr.show_pointer(&handle, Some("conv-shut".to_owned()), rect, Some("Before".to_owned()), None)
                .is_some()
        );
        assert!(mgr.current().is_some());

        // Simulate AgentHost::shutdown(): cancel token FIRST, then clear_all().
        shutdown.cancel();
        assert!(mgr.clear_all());
        assert!(mgr.current().is_none());

        // Any post-shutdown show_pointer / register_approval_preview MUST be dropped cleanly.
        assert!(
            mgr.show_pointer(
                &handle,
                Some("conv-shut".to_owned()),
                rect,
                Some("After Ptr".to_owned()),
                Some(Duration::from_secs(5)),
            )
            .is_none()
        );
        assert!(
            mgr.register_approval_preview(
                &handle,
                "conv-shut".to_owned(),
                "turn-1".to_owned(),
                "req-after".to_owned(),
                false,
                Some(rect),
                Some("After Apr".to_owned()),
                Some(Duration::from_secs(5)),
            )
            .is_none()
        );
        assert!(
            mgr.current().is_none(),
            "overlay current state must stay None after shutdown"
        );
    }

    #[test]
    fn m4_pr3_ax_snapshot_cache_clears_on_disable_and_conversation_transitions() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("m4-pr3-ax-cache-clear");

        let cfg = json!({
            "data_dir": dir.path.to_string_lossy(),
            "ax_permission": "granted",
            "ax_read_enabled": true,
            "steps": []
        });
        assert!(AgentBridge::configure_test_mock_runtime(cfg.to_string()).unwrap());

        let host = agent_host::ensure_host().unwrap();
        let sample_snap = furifuri_desktop::AxWindowSnapshot {
            snapshot_id: "ax-cache-test-1".to_owned(),
            pid: 4242,
            app_name: "Safari".to_owned(),
            bundle_id: Some("com.apple.Safari".to_owned()),
            window_title: "Cache Check".to_owned(),
            window_frame: None,
            truncated: false,
            elapsed_ms: 5,
            elements: Vec::new(),
        };

        // 1. Disabling ax_read_enabled via save_settings clears cached AX snapshot.
        host.ax_snapshot_cache().store(sample_snap.clone());
        assert!(host.ax_snapshot_cache().latest().is_some());
        let mut settings = AgentBridge::get_settings();
        settings.desktop.as_mut().unwrap().ax_read_enabled = Some(false);
        AgentBridge::save_settings(settings).unwrap();
        assert!(
            host.ax_snapshot_cache().latest().is_none(),
            "disabling ax_read_enabled must clear SharedAxSnapshotCache"
        );

        // Re-enable ax_read_enabled and verify conversation create / switch / delete each clear cache.
        let mut settings = AgentBridge::get_settings();
        settings.desktop.as_mut().unwrap().ax_read_enabled = Some(true);
        AgentBridge::save_settings(settings).unwrap();

        host.ax_snapshot_cache().store(sample_snap.clone());
        assert!(host.ax_snapshot_cache().latest().is_some());
        let c1 = AgentBridge::create_conversation(Some("Cache C1".to_owned()));
        assert!(
            host.ax_snapshot_cache().latest().is_none(),
            "create_conversation must clear SharedAxSnapshotCache"
        );

        host.ax_snapshot_cache().store(sample_snap.clone());
        let c2 = AgentBridge::create_conversation(Some("Cache C2".to_owned()));
        assert!(host.ax_snapshot_cache().latest().is_none());

        host.ax_snapshot_cache().store(sample_snap.clone());
        let _ = AgentBridge::switch_conversation(c1.id.clone()).unwrap();
        assert!(
            host.ax_snapshot_cache().latest().is_none(),
            "switch_conversation must clear SharedAxSnapshotCache"
        );

        host.ax_snapshot_cache().store(sample_snap);
        assert!(AgentBridge::delete_conversation(c2.id));
        assert!(
            host.ax_snapshot_cache().latest().is_none(),
            "delete_conversation must clear SharedAxSnapshotCache"
        );

        assert!(AgentBridge::reset_test_runtime());
    }

    #[test]
    fn m4_polish_r2_low1_save_settings_preserves_status_hints_enabled_when_omitted() {
        let _lock = test_bridge_lock();
        let dir = TempDataDir::new("m4-polish-r2-low1-hints-preserve");

        let cfg = json!({
            "data_dir": dir.path.to_string_lossy(),
            "steps": []
        });
        assert!(AgentBridge::configure_test_mock_runtime(cfg.to_string()).unwrap());

        // 1. Explicitly disable status_hints_enabled and verify persistence.
        let mut settings = AgentBridge::get_settings();
        assert_eq!(
            settings.voice.as_ref().and_then(|v| v.status_hints_enabled),
            Some(true)
        );
        settings.voice.as_mut().unwrap().status_hints_enabled = Some(false);
        let saved = AgentBridge::save_settings(settings).unwrap();
        assert_eq!(
            saved.voice.as_ref().and_then(|v| v.status_hints_enabled),
            Some(false)
        );

        // 2. Save a partial voice DTO where status_hints_enabled is omitted (None) -> MUST preserve false!
        let mut partial = AgentBridge::get_settings();
        partial.voice.as_mut().unwrap().status_hints_enabled = None;
        partial.voice.as_mut().unwrap().follow_up_window_ms = 6000;
        let saved_partial = AgentBridge::save_settings(partial).unwrap();
        assert_eq!(
            saved_partial.voice.as_ref().and_then(|v| v.status_hints_enabled),
            Some(false),
            "omitting status_hints_enabled in partial save_settings must preserve persisted false"
        );
        assert_eq!(
            saved_partial.voice.as_ref().map(|v| v.follow_up_window_ms),
            Some(6000)
        );
        assert_eq!(
            AgentBridge::get_settings()
                .voice
                .as_ref()
                .and_then(|v| v.status_hints_enabled),
            Some(false)
        );

        assert!(AgentBridge::reset_test_runtime());
    }

    /// `[M4-Polish R2 HIGH-2 & MEDIUM-2]` Full `AgentRuntime` + real `FocusAndTypeTool` /
    /// `PressElementTool` / `SubmitElementTool` end-to-end adversarial check:
    /// 1. `AXSecureTextField` (`#sec`) on ordinary `Safari` login page short-circuits in
    ///    `preflight_before_approval` for all 3 UI tools with `secure_field_blocked`, 0 approval
    ///    cards, 0 UI quota consumed, and NO `Safari` lease minted;
    /// 2. After granting `AppForTurn` on `Safari` (`#2`), `focus_and_type` with `\n` or `\r`
    ///    (`submit: false`) MUST still force approval with `allow_app_for_turn == false`!
    #[test]
    fn m4_polish_r2_high2_medium2_real_ui_tools_in_runtime_secure_preflight_and_newline_lease_bypass()
    {
        use furifuri_agent::{AgentRuntime, AgentRuntimeConfig, TurnOutcome};
        use furifuri_core::{
            AgentEvent, ApprovalGrantScope, BlobStore, DesktopSettings, InputProvenance,
            ScreenRect, TurnInput,
        };
        use furifuri_desktop::{
            AxElementSnapshot, AxWindowSnapshot, FocusAndTypeTool, MockUiActionExecutor,
            PressElementTool, SensitiveAppPolicy, SharedAxSnapshotCache, SharedDesktopPolicy,
            SubmitElementTool, UiActionExecutor,
        };
        use furifuri_storage::JsonSettingsStore;

        let dir = TempDataDir::new("m4-polish-r2-high2-med2");
        let blobs = Arc::new(BlobStore::open(dir.path.join("blobs")).unwrap());
        let conv_store =
            Arc::new(SqliteConversationStore::open(dir.path.join("conv.sqlite")).unwrap());
        let conv = conv_store
            .create_conversation("conv-r2-adv", "R2 Adversarial", 1_000)
            .unwrap();
        // Pre-seed a prior tainted assistant item so the turn starts tainted and
        // `focus_and_type("hello safe", submit=false)` prompts with `allow_app_for_turn = true`.
        conv_store
            .start_turn(&TurnRecord {
                id: "turn-prior-taint".into(),
                conversation_id: conv.id.clone(),
                ord: 1,
                status: TurnStatus::Completed,
                started_at_ms: 1_000,
                finished_at_ms: Some(1_100),
                interrupted: None,
                usage: None,
                failure_kind: None,
                failure_message: None,
            })
            .unwrap();
        conv_store
            .append_item(
                &ConversationItem::from_content(
                    "item-prior-taint",
                    "turn-prior-taint",
                    1,
                    ItemRole::Model,
                    &ItemContent::Text {
                        markdown: "Observed screen content".into(),
                        tainted_context: true,
                    },
                    None,
                    None,
                    1_050,
                )
                .unwrap(),
            )
            .unwrap();
        let settings_store = Arc::new(JsonSettingsStore::new(dir.path.join("settings.json")));
        let secrets = Arc::new(InMemorySecretStore::new());

        let ui_exec = Arc::new(MockUiActionExecutor::default());
        let ax_exec = Arc::new(furifuri_desktop::MockAxReaderExecutor::new(
            furifuri_desktop::AxPermissionStatus::Granted,
        ));
        ax_exec.set_snapshot(AxWindowSnapshot {
            snapshot_id: "ax-safari-r2".to_owned(),
            pid: 4242,
            app_name: "Safari".to_owned(),
            bundle_id: Some("com.apple.Safari".to_owned()),
            window_title: "Sign In".to_owned(),
            window_frame: Some(ScreenRect::new(100.0, 60.0, 1200.0, 800.0)),
            truncated: false,
            elapsed_ms: 4,
            elements: vec![
                AxElementSnapshot {
                    element_id: "#1".to_owned(),
                    role: "AXTextField".to_owned(),
                    subrole: None,
                    label: Some("Message".to_owned()),
                    value: Some(String::new()),
                    placeholder: None,
                    frame: Some(ScreenRect::new(260.0, 96.0, 480.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: true,
                    in_web_area: false,
                    actions: vec!["AXConfirm".to_owned()],
                },
                AxElementSnapshot {
                    element_id: "#2".to_owned(),
                    role: "AXButton".to_owned(),
                    subrole: None,
                    label: Some("Reload".to_owned()),
                    value: None,
                    placeholder: None,
                    frame: Some(ScreenRect::new(760.0, 96.0, 48.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: false,
                    in_web_area: false,
                    actions: vec!["AXPress".to_owned()],
                },
                AxElementSnapshot {
                    element_id: "#sec".to_owned(),
                    role: "AXSecureTextField".to_owned(),
                    subrole: None,
                    label: Some("Password".to_owned()),
                    value: Some("[REDACTED]".to_owned()),
                    placeholder: None,
                    frame: Some(ScreenRect::new(260.0, 140.0, 320.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: true,
                    is_editable: true,
                    in_web_area: false,
                    actions: Vec::new(),
                },
            ],
        });
        let cache = SharedAxSnapshotCache::new();
        let policy = SharedDesktopPolicy::new(DesktopSettings {
            ax_read_enabled: true,
            ui_control_enabled: true,
            ..DesktopSettings::default()
        });
        let sensitive = Arc::new(SensitiveAppPolicy::default());

        let mut reg = ToolRegistry::new();
        furifuri_desktop::register_read_ui_tool_with_policy_and_cache(
            &mut reg,
            ax_exec,
            Arc::clone(&sensitive),
            policy.clone(),
            cache.clone(),
        );
        reg.register(Arc::new(FocusAndTypeTool::new(
            Arc::clone(&ui_exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        )));
        reg.register(Arc::new(PressElementTool::new(
            Arc::clone(&ui_exec) as Arc<dyn UiActionExecutor>,
            cache.clone(),
            policy.clone(),
            Arc::clone(&sensitive),
        )));
        reg.register(Arc::new(SubmitElementTool::new(
            Arc::clone(&ui_exec) as Arc<dyn UiActionExecutor>,
            cache,
            policy,
            sensitive,
        )));

        let mock = MockLlmProvider::new();
        // Step 0: Acquire turn-owned snapshot via read_ui so all subsequent UI calls bind to this turn's snapshot_id.
        mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
            "c-read-ui",
            "read_ui",
            json!({}),
            None,
        )]));
        // Step 1: 3 calls targeting AXSecureTextField (#sec) -> all 3 MUST preflight-fail with
        //         secure_field_blocked, 0 approvals, 0 UI quota!
        mock.push_step(MockStep::new(vec![
            MockStreamChunk::function_call(
                "c-sec-type",
                "focus_and_type",
                json!({ "snapshot_id": "ax-safari-r2", "element_id": "#sec", "text": "pw", "submit": false }),
                None,
            ),
            MockStreamChunk::function_call(
                "c-sec-press",
                "press_element",
                json!({ "snapshot_id": "ax-safari-r2", "element_id": "#sec" }),
                None,
            ),
            MockStreamChunk::function_call(
                "c-sec-submit",
                "submit_element",
                json!({ "snapshot_id": "ax-safari-r2", "element_id": "#sec" }),
                None,
            ),
        ]));
        // Step 2: focus_and_type with non-user-utterance text on Safari prompts with allow_app_for_turn=true!
        mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
            "c-safari-lease",
            "focus_and_type",
            json!({ "snapshot_id": "ax-safari-r2", "element_id": "#1", "text": "hello safe", "submit": false }),
            None,
        )]));
        // Step 3: Even AFTER Safari has an active AppForTurn lease, focus_and_type with \n and \r
        //         (submit: false) MUST force approval with allow_app_for_turn == false!
        mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
            "c-safari-nl",
            "focus_and_type",
            json!({ "snapshot_id": "ax-safari-r2", "element_id": "#1", "text": "hello\n", "submit": false }),
            None,
        )]));
        mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
            "c-safari-cr",
            "focus_and_type",
            json!({ "snapshot_id": "ax-safari-r2", "element_id": "#1", "text": "hello\r", "submit": false }),
            None,
        )]));
        mock.push_text_reply("Finished.");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // max_ui_actions_per_turn = 2 proves the 3 secure_field_blocked calls consumed 0 quota!
            let runtime = AgentRuntime::new(
                Arc::clone(&conv_store) as Arc<dyn ConversationStore>,
                settings_store as Arc<dyn furifuri_core::SettingsStore>,
                secrets as Arc<dyn furifuri_core::SecretStore>,
                blobs,
                Arc::new(mock),
                Arc::new(reg),
                AgentRuntimeConfig {
                    max_ui_actions_per_turn: 2,
                    ..AgentRuntimeConfig::default()
                },
            );
            let mut rx = runtime.subscribe_events();

            let handle = runtime
                .send_turn(
                    &conv.id,
                    TurnInput::text("请帮我操作 Safari", InputProvenance::UserTyped),
                )
                .await
                .unwrap();

            // 1. All 3 #sec calls MUST complete with secure_field_blocked and ZERO ApprovalRequested!
            let mut sec_done = 0usize;
            tokio::time::timeout(Duration::from_secs(2), async {
                while sec_done < 3 {
                    match rx.recv().await.unwrap() {
                        AgentEvent::ApprovalRequested { summary, .. } => {
                            panic!("AXSecureTextField preflight must NEVER emit ApprovalRequested: {summary}");
                        }
                        AgentEvent::ToolCallCompleted {
                            call_id,
                            result_json,
                            ..
                        } if call_id.starts_with("c-sec-") => {
                            assert!(
                                result_json.contains("secure_field_blocked"),
                                "expected secure_field_blocked for {call_id}, got {result_json}"
                            );
                            sec_done += 1;
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("expected 3 secure_field_blocked completions");

            // 2. Next approval MUST be c-safari-lease with allow_app_for_turn=true AND real context-aware summary!
            let req_lease = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(AgentEvent::ApprovalRequested {
                        request_id,
                        summary,
                        allow_app_for_turn,
                        target_app_label,
                        ..
                    }) = rx.recv().await
                    {
                        assert!(allow_app_for_turn);
                        assert_eq!(target_app_label.as_deref(), Some("Safari"));
                        assert!(
                            summary.contains("Safari") && summary.contains("Message"),
                            "expected real Safari/Message approval summary, got: {summary}"
                        );
                        assert!(
                            !summary.contains("快照不可用"),
                            "approval summary must never degrade to 快照不可用: {summary}"
                        );
                        return request_id;
                    }
                }
            })
            .await
            .expect("expected Safari lease approval");
            runtime
                .resolve_approval_with_scope(&req_lease, true, None, ApprovalGrantScope::AppForTurn)
                .unwrap();

            // 3. Even with active Safari AppForTurn lease, "hello\n" MUST prompt with allow_app_for_turn=false!
            let req_nl = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(AgentEvent::ApprovalRequested {
                        request_id,
                        allow_app_for_turn,
                        ..
                    }) = rx.recv().await
                    {
                        assert!(
                            !allow_app_for_turn,
                            "newline in focus_and_type(submit=false) must NOT allow AppForTurn"
                        );
                        return request_id;
                    }
                }
            })
            .await
            .expect("expected approval for hello\\n even under Safari AppForTurn lease");
            runtime.resolve_approval(&req_nl, false, None).unwrap();

            // 4. "hello\r" MUST ALSO prompt with allow_app_for_turn=false!
            let req_cr = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(AgentEvent::ApprovalRequested {
                        request_id,
                        allow_app_for_turn,
                        ..
                    }) = rx.recv().await
                    {
                        assert!(
                            !allow_app_for_turn,
                            "carriage return in focus_and_type(submit=false) must NOT allow AppForTurn"
                        );
                        return request_id;
                    }
                }
            })
            .await
            .expect("expected approval for hello\\r even under Safari AppForTurn lease");
            runtime.resolve_approval(&req_cr, false, None).unwrap();

            let outcome = handle.wait().await.unwrap();
            assert!(matches!(outcome, TurnOutcome::Completed { .. }));
            // Only the 1 safe "hello safe" executed; 0 #sec and 0 newline/CR payloads executed!
            assert_eq!(ui_exec.recorded_actions().len(), 1);
        });
    }
}
