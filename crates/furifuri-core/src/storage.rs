//! Normalized persistence models, `ConversationStore` / `SecretStore` traits,
//! and shared application / provider configuration.
//!
//! All trait methods are intentionally synchronous (`Send + Sync`) so `furifuri-core`
//! remains free of async runtime (Tokio) dependencies. `furifuri-storage` implements
//! them via a dedicated SQLite writer thread + WAL mode, and `furifuri-agent` consumes
//! them through trait objects without depending on `furifuri-storage`.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::events::TurnFailureKind;
use crate::protocol::OutputSafetyMode;

/// Default Gemini API base URL.
pub const DEFAULT_GEMINI_API_BASE_URL: &str = "https://generativelanguage.googleapis.com";
/// Default primary reasoning / multimodal model identifier.
pub const DEFAULT_PRIMARY_MODEL: &str = "gemini-2.5-flash";
/// Default lightweight fast model identifier (summarization / tail handoff / quick replies).
pub const DEFAULT_LITE_MODEL: &str = "gemini-2.5-flash-lite";
/// Default HTTP request timeout in milliseconds.
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 60_000;
/// Default QuickAsk global shortcut (never hijacks Alt+Space).
pub const DEFAULT_QUICK_ASK_SHORTCUT: &str = "mod+shift+k";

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
/// holds the exact offset the user actually heard so subsequent turns inform the LLM
/// accurately without assuming the user heard the entire generated output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptedTurnInfo {
    pub generated: String,
    pub spoken_until: Option<usize>,
    pub reason: InterruptReason,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// Normalized, lossless persisted item belonging to a [`TurnRecord`].
///
/// Preserves exact `ord` ordering plus optional `provider_raw_json` and `thought_signature`
/// so Gemini 3/4 multi-turn `functionCall` and `thought: true` parts roundtrip without losing
/// required signatures or part ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

    /// Startup crash recovery hook: closes any turns left in `TurnStatus::Running` by
    /// synthesizing cancelled `FunctionResponse` items and expiring pending approvals.
    fn recover_in_flight_turns(&self, now_ms: u64) -> Result<CrashRecoveryReport, StorageError>;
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

/// Non-secret user settings shared across `furifuri-storage`, `furifuri-agent`, and `furifuri-native`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    pub provider: ProviderConfig,
    pub output_safety_mode: OutputSafetyMode,
    pub ptt_binding: PttKeySetting,
    /// Whether the L0 desktop companion micro-badge is visible (defaults to `false`, tray-only).
    pub show_l0_badge: bool,
    pub quick_ask_shortcut: String,
    pub active_conversation_id: Option<String>,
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

        let item = ConversationItem {
            id: "item-1".into(),
            turn_id: "turn-1".into(),
            ord: 1,
            role: ItemRole::Model,
            kind: ItemKind::FunctionCall,
            content_json: r#"{"call_id":"c1","name":"search","args":{"q":"rust"}}"#.into(),
            provider_raw_json: Some(
                r#"{"functionCall":{"name":"search","args":{"q":"rust"}},"thoughtSignature":"sig-xyz"}"#.into(),
            ),
            thought_signature: Some("sig-xyz".into()),
            created_at_ms: 1234,
        };
        let item_json = serde_json::to_string(&item).unwrap();
        let parsed_item: ConversationItem = serde_json::from_str(&item_json).unwrap();
        assert_eq!(parsed_item, item);
        assert_eq!(parsed_item.thought_signature.as_deref(), Some("sig-xyz"));
    }
}
