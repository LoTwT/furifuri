//! `AgentBridge` native module and complete M1 `Js*` DTO contract for NSH TSX.
//!
//! M1-PR0 freezes the full DTO shapes and deterministic stub behaviors so M1-PR3 (TSX UI)
//! can `import type` directly from `"furifuri-native"` with zero churn, while M1-PR4a wires
//! these methods to the live SQLite `ConversationStore`, OS keychain `SecretStore`, and
//! async `furifuri-agent` runtime.

use std::cell::RefCell;
use std::sync::{Mutex, OnceLock};

use furifuri_core::{
    AppSettings, ApprovalStatus, BlockMeta, CancelPolicy, CompanionPhase, ConversationSummary,
    InputAxis, OutputSafetyMode, OverlayAxis, ProviderConfig, PttKeySetting, RunAxis,
    SecretSource, SecretStatus, SessionProjection, SpeechAxis, StateAxesSnapshot, TaskSummary,
    ToolCallStatus, TurnFailureKind, derive_companion_phase, mask_secret_hint,
};
use nsh_core::prelude::{CallCx, Callback, JsError, JsObject, Registry, Stop, module};

use crate::bridge_ui::{JsForegroundContext, JsSessionProjection, JsUiPatchBatch};

pub(crate) fn register(registry: &mut Registry) {
    registry.module::<AgentBridge>();
}

/// Background task summary exposed inside [`JsStateAxesSnapshot`].
#[derive(Debug, Clone, Default, PartialEq, Eq, JsObject)]
pub struct JsTaskSummary {
    pub task_id: String,
    pub label: String,
    pub progress: Option<u32>,
}

impl From<TaskSummary> for JsTaskSummary {
    fn from(value: TaskSummary) -> Self {
        Self {
            task_id: value.task_id,
            label: value.label,
            progress: value.progress.map(u32::from),
        }
    }
}

impl From<JsTaskSummary> for TaskSummary {
    fn from(value: JsTaskSummary) -> Self {
        Self {
            task_id: value.task_id,
            label: value.label,
            progress: value.progress.map(|p| p.min(100) as u8),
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
            } => Self {
                meta_type: "approval".to_owned(),
                request_id: Some(request_id),
                tool_name: Some(tool_name),
                summary: Some(summary),
                args_json: Some(args_json),
                status: Some(status.as_str().to_owned()),
                reason,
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

impl From<JsPttKeySetting> for PttKeySetting {
    fn from(value: JsPttKeySetting) -> Self {
        Self {
            kind: value.kind,
            modifier: value.modifier,
            modifiers: value.modifiers,
            key: value.key,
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
        }
    }
}

impl From<JsProviderConfigView> for ProviderConfig {
    fn from(value: JsProviderConfigView) -> Self {
        Self {
            provider_id: value.provider_id,
            api_base_url: value.api_base_url,
            primary_model: value.primary_model,
            lite_model: value.lite_model,
            proxy_url: value.proxy_url,
            force_direct: value.force_direct,
            request_timeout_ms: value.request_timeout_ms,
        }
    }
}

/// Non-secret user settings view exchanged with TSX (`AgentBridge.getSettings` / `saveSettings`).
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsSettingsView {
    pub provider: JsProviderConfigView,
    /// `"auto" | "silent" | "voice_first"`
    pub output_safety_mode: String,
    pub ptt_binding: JsPttKeySetting,
    pub show_l0_badge: bool,
    pub quick_ask_shortcut: String,
    pub active_conversation_id: Option<String>,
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
        Ok(Self {
            provider: value.provider.into(),
            output_safety_mode,
            ptt_binding: value.ptt_binding.into(),
            show_l0_badge: value.show_l0_badge,
            quick_ask_shortcut: value.quick_ask_shortcut,
            active_conversation_id: value.active_conversation_id,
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

/// User decision submitted to `AgentBridge.resolveApproval(...)`.
#[derive(Debug, Clone, PartialEq, Eq, JsObject)]
pub struct JsApprovalDecisionInput {
    pub request_id: String,
    pub approved: bool,
    pub reason: Option<String>,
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

struct StubAgentState {
    settings: AppSettings,
    secret_status: SecretStatus,
    conversations: Vec<ConversationSummary>,
    active_conversation_id: String,
    active_turn_id: Option<String>,
    epoch: u64,
    next_conv_seq: u64,
    next_turn_seq: u64,
}

impl Default for StubAgentState {
    fn default() -> Self {
        let initial_id = "conv-default".to_owned();
        let settings = AppSettings {
            active_conversation_id: Some(initial_id.clone()),
            ..AppSettings::default()
        };
        Self {
            settings,
            secret_status: SecretStatus {
                has_key: false,
                source: SecretSource::None,
                masked_hint: None,
            },
            conversations: vec![ConversationSummary {
                id: initial_id.clone(),
                title: "New Chat".to_owned(),
                archived: false,
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_000_000,
                turn_count: 0,
                preview_text: None,
            }],
            active_conversation_id: initial_id,
            active_turn_id: None,
            epoch: 1,
            next_conv_seq: 1,
            next_turn_seq: 1,
        }
    }
}

static STUB_STATE: OnceLock<Mutex<StubAgentState>> = OnceLock::new();

fn stub_state() -> &'static Mutex<StubAgentState> {
    STUB_STATE.get_or_init(|| Mutex::new(StubAgentState::default()))
}

#[derive(Default)]
struct PatchSubscribers {
    next_id: u64,
    listeners: Vec<(u64, Callback<JsUiPatchBatch>)>,
}

thread_local! {
    static PATCH_SUBSCRIBERS: RefCell<PatchSubscribers> = RefCell::new(PatchSubscribers::default());
}

fn test_connectivity_sync(model: Option<String>) -> JsConnectivityResult {
    let state = stub_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let chosen_model = model
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| state.settings.provider.primary_model.clone());
    let used_proxy =
        !state.settings.provider.force_direct && state.settings.provider.proxy_url.is_some();

    if !state.secret_status.has_key {
        return JsConnectivityResult {
            ok: false,
            provider_id: state.settings.provider.provider_id.clone(),
            model: chosen_model,
            latency_ms: 0,
            endpoint: state.settings.provider.api_base_url.clone(),
            used_proxy,
            error_kind: Some(TurnFailureKind::AuthError.as_str().to_owned()),
            message: "API key is not configured".to_owned(),
        };
    }

    JsConnectivityResult {
        ok: true,
        provider_id: state.settings.provider.provider_id.clone(),
        model: chosen_model,
        latency_ms: 1,
        endpoint: state.settings.provider.api_base_url.clone(),
        used_proxy,
        error_kind: None,
        message: format!(
            "Stub connectivity probe succeeded (linked: {}, {})",
            furifuri_storage::CRATE_NAME,
            furifuri_agent::CRATE_NAME
        ),
    }
}

/// Native bridge exposing Furifuri's M1 Agent, conversation, settings, and secret APIs to TSX.
///
/// In M1-PR0 this module provides deterministic in-memory stub behavior conforming strictly
/// to the finalized M1 DTO contract; M1-PR4a replaces the stub backing with live storage and
/// `furifuri-agent` runtime orchestration.
#[module]
pub(crate) struct AgentBridge;

#[module]
impl AgentBridge {
    /// Returns the current non-secret application and provider settings.
    pub(crate) fn get_settings() -> JsSettingsView {
        let state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.settings.clone().into()
    }

    /// Validates and persists updated non-secret settings.
    pub(crate) fn save_settings(settings: JsSettingsView) -> Result<JsSettingsView, JsError> {
        let parsed = AppSettings::try_from(settings)?;
        let mut state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.settings = parsed.clone();
        Ok(parsed.into())
    }

    /// Stores the provider API key (never returned in plaintext) and returns its masked status.
    pub(crate) fn set_api_key(api_key: String) -> Result<JsSecretStatusView, JsError> {
        let trimmed = api_key.trim();
        if trimmed.is_empty() {
            return Err(JsError::Type("apiKey must not be empty".to_owned()));
        }
        let status = SecretStatus {
            has_key: true,
            source: SecretSource::Memory,
            masked_hint: mask_secret_hint(trimmed),
        };
        let mut state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.secret_status = status.clone();
        Ok(status.into())
    }

    /// Clears the stored provider API key and returns the updated masked status.
    pub(crate) fn clear_api_key() -> JsSecretStatusView {
        let status = SecretStatus {
            has_key: false,
            source: SecretSource::None,
            masked_hint: None,
        };
        let mut state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.secret_status = status.clone();
        status.into()
    }

    /// Returns masked status (`hasKey`, `source`, `maskedHint`) without ever exposing plaintext.
    pub(crate) fn get_secret_status() -> JsSecretStatusView {
        let state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.secret_status.clone().into()
    }

    /// Deterministic connectivity check stub validating settings + secret readiness.
    ///
    /// Exposed as `async fn` (`Promise<JsConnectivityResult>` in TypeScript) so M1-PR4a
    /// can perform real network probes off the QuickJS/UI thread without breaking M1-PR3.
    pub(crate) async fn test_connectivity(model: Option<String>) -> JsConnectivityResult {
        test_connectivity_sync(model)
    }

    /// Lists conversations sorted by most recently updated first.
    pub(crate) fn list_conversations(
        include_archived: Option<bool>,
    ) -> Vec<JsConversationSummary> {
        let include = include_archived.unwrap_or(false);
        let state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .conversations
            .iter()
            .filter(|c| include || !c.archived)
            .cloned()
            .map(Into::into)
            .collect()
    }

    /// Creates a new conversation and returns its summary.
    pub(crate) fn create_conversation(title: Option<String>) -> JsConversationSummary {
        let mut state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.next_conv_seq += 1;
        let seq = state.next_conv_seq;
        let id = format!("conv-{seq}");
        let resolved_title = title
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "New Chat".to_owned());
        let ts = 1_700_000_000_000 + seq * 1_000;
        let summary = ConversationSummary {
            id: id.clone(),
            title: resolved_title,
            archived: false,
            created_at_ms: ts,
            updated_at_ms: ts,
            turn_count: 0,
            preview_text: None,
        };
        state.conversations.insert(0, summary.clone());
        state.active_conversation_id = id.clone();
        state.settings.active_conversation_id = Some(id);
        summary.into()
    }

    /// Switches active conversation, increments epoch, and returns the hydrated projection.
    pub(crate) fn switch_conversation(
        conversation_id: String,
    ) -> Result<JsSessionProjection, JsError> {
        let mut state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.conversations.iter().any(|c| c.id == conversation_id) {
            return Err(JsError::Error(format!(
                "conversation not found: {conversation_id}"
            )));
        }
        state.active_conversation_id = conversation_id.clone();
        state.active_turn_id = None;
        state.settings.active_conversation_id = Some(conversation_id.clone());
        state.epoch += 1;
        let projection = SessionProjection {
            conversation_id,
            epoch: state.epoch,
            companion_phase: CompanionPhase::Idle,
            ..SessionProjection::default()
        };
        Ok(projection.into())
    }

    /// Deletes a conversation by ID, returning `true` when it existed.
    pub(crate) fn delete_conversation(conversation_id: String) -> bool {
        let mut state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = state.conversations.len();
        state.conversations.retain(|c| c.id != conversation_id);
        let removed = state.conversations.len() < before;
        if removed && state.active_conversation_id == conversation_id {
            if let Some(first_id) = state.conversations.first().map(|c| c.id.clone()) {
                state.active_conversation_id = first_id.clone();
                state.settings.active_conversation_id = Some(first_id);
            } else {
                state.active_conversation_id.clear();
                state.settings.active_conversation_id = None;
            }
        }
        removed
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
        let mut state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(conv) = state
            .conversations
            .iter_mut()
            .find(|c| c.id == conversation_id)
        else {
            return Err(JsError::Error(format!(
                "conversation not found: {conversation_id}"
            )));
        };
        conv.title = trimmed.to_owned();
        conv.updated_at_ms += 1;
        Ok(conv.clone().into())
    }

    /// Accepts a multimodal user turn and returns its deterministic turn acknowledgement.
    pub(crate) fn send_turn(input: JsSendTurnInput) -> Result<JsSendTurnAck, JsError> {
        let has_attachments = input
            .attachments
            .as_ref()
            .is_some_and(|list| !list.is_empty());
        if input.text.trim().is_empty() && !has_attachments {
            return Err(JsError::Type(
                "turn input requires non-empty text or at least one attachment".to_owned(),
            ));
        }

        let mut state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let conv_id = input
            .conversation_id
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| state.active_conversation_id.clone());
        let turn_seq = state.next_turn_seq;
        state.next_turn_seq += 1;
        let turn_id = format!("turn-{turn_seq}");
        state.active_turn_id = Some(turn_id.clone());

        if let Some(conv) = state.conversations.iter_mut().find(|c| c.id == conv_id) {
            conv.turn_count += 1;
            conv.updated_at_ms += 1;
            if !input.text.trim().is_empty() {
                conv.preview_text = Some(input.text.trim().to_owned());
            }
        }

        Ok(JsSendTurnAck {
            conversation_id: conv_id,
            turn_id,
            epoch: state.epoch,
            accepted: true,
        })
    }

    /// Interrupts the active (or specified) turn and reports transactional closure counters.
    pub(crate) fn interrupt_turn(input: Option<JsInterruptTurnInput>) -> JsInterruptTurnResult {
        let mut state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let requested = input.and_then(|i| i.turn_id);
        let active = state.active_turn_id.take();
        let interrupted_id = match (requested, active) {
            (Some(req), Some(act)) if req == act => Some(act),
            (Some(req), Some(act)) => {
                // Keep active if caller targeted a different turn ID.
                state.active_turn_id = Some(act);
                let _ = req;
                None
            }
            (None, Some(act)) => Some(act),
            _ => None,
        };

        JsInterruptTurnResult {
            interrupted: interrupted_id.is_some(),
            turn_id: interrupted_id,
            synthetic_tool_results: 0,
            closed_approvals: 0,
        }
    }

    /// Resolves a pending approval request (`approved` or `denied`).
    pub(crate) fn resolve_approval(
        input: JsApprovalDecisionInput,
    ) -> Result<JsApprovalDecisionResult, JsError> {
        if input.request_id.trim().is_empty() {
            return Err(JsError::Type("requestId must not be empty".to_owned()));
        }
        let status = if input.approved {
            ApprovalStatus::Approved
        } else {
            ApprovalStatus::Denied
        };
        Ok(JsApprovalDecisionResult {
            request_id: input.request_id,
            status: status.as_str().to_owned(),
            applied: true,
        })
    }

    /// Subscribes to 16–33ms coalesced [`JsUiPatchBatch`] notifications on the NSH engine thread.
    ///
    /// Returns a [`Stop`] cleanup handle that unregisters the listener cleanly without holding
    /// pending async ops open during headless tests.
    pub(crate) fn subscribe_patches(
        #[args(batch)] listener: Callback<JsUiPatchBatch>,
        _cx: CallCx<'_>,
    ) -> Stop {
        let id = PATCH_SUBSCRIBERS.with(|cell| {
            let mut subs = cell.borrow_mut();
            let id = subs.next_id;
            subs.next_id += 1;
            subs.listeners.push((id, listener));
            id
        });

        Stop::new(move || {
            PATCH_SUBSCRIBERS.with(|cell| {
                cell.borrow_mut()
                    .listeners
                    .retain(|(existing, _)| *existing != id);
            });
        })
    }

    /// Gracefully shuts down active agent tasks and clears engine-thread patch subscribers.
    pub(crate) fn shutdown() -> bool {
        PATCH_SUBSCRIBERS.with(|cell| {
            cell.borrow_mut().listeners.clear();
        });
        let mut state = stub_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active_turn_id = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_bridge_stub_lifecycle_and_secret_masking() {
        // Secret status never exposes plaintext.
        let status = AgentBridge::set_api_key("AIzaSyD-unit-test-key-9xQp".to_owned()).unwrap();
        assert!(status.has_key);
        assert_eq!(status.masked_hint.as_deref(), Some("AIza...9xQp"));
        assert_eq!(AgentBridge::get_secret_status(), status);

        let conn = test_connectivity_sync(None);
        assert!(conn.ok);

        let cleared = AgentBridge::clear_api_key();
        assert!(!cleared.has_key);
        assert_eq!(cleared.masked_hint, None);
        let conn_missing = test_connectivity_sync(None);
        assert!(!conn_missing.ok);
        assert_eq!(conn_missing.error_kind.as_deref(), Some("auth_error"));

        // Settings save/get roundtrip.
        let mut settings = AgentBridge::get_settings();
        settings.show_l0_badge = true;
        settings.output_safety_mode = "silent".to_owned();
        let saved = AgentBridge::save_settings(settings.clone()).unwrap();
        assert_eq!(saved, settings);

        // Conversation CRUD & turn ack/interrupt.
        let created = AgentBridge::create_conversation(Some("M1 Check".to_owned()));
        assert_eq!(created.title, "M1 Check");
        let renamed = AgentBridge::rename_conversation(created.id.clone(), "M1 Renamed".to_owned())
            .unwrap();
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

        let interrupted = AgentBridge::interrupt_turn(None);
        assert!(interrupted.interrupted);
        assert_eq!(interrupted.turn_id, Some(ack.turn_id));

        let approval = AgentBridge::resolve_approval(JsApprovalDecisionInput {
            request_id: "req-1".to_owned(),
            approved: true,
            reason: None,
        })
        .unwrap();
        assert_eq!(approval.status, "approved");

        assert!(AgentBridge::delete_conversation(created.id));
        assert!(AgentBridge::shutdown());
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
    }
}
