//! Provider abstraction (`AgentLlmProvider`) and streaming response event model.

use std::fmt;
use std::sync::Arc;

use furifuri_core::{
    BlobStore, ConversationItem, ForegroundContext, ProviderConfig, TurnFailureKind, UsageStats,
};
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::AgentError;

/// Tool declaration sent to an LLM provider (mapped to Gemini `functionDeclarations`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDeclaration {
    pub name: String,
    pub description: String,
    /// JSON Schema object describing accepted tool parameters.
    pub parameters_schema: Value,
}

/// Request payload passed into [`AgentLlmProvider::stream_turn`].
///
/// Implements a custom [`fmt::Debug`] that always redacts `api_key`.
#[derive(Clone)]
pub struct LlmTurnRequest {
    pub conversation_id: String,
    pub turn_id: String,
    /// Optional model override; defaults to `config.primary_model` when `None`.
    pub model: Option<String>,
    pub system_instruction: Option<String>,
    /// Ordered conversation history including the current user turn and prior tool steps.
    pub items: Vec<ConversationItem>,
    pub tools: Vec<ToolDeclaration>,
    pub config: ProviderConfig,
    /// Resolved provider API key (never logged or formatted in `Debug`).
    pub api_key: Option<String>,
    /// Optional content-addressed blob store used to read `ImageRef` bytes for multimodal turns.
    pub blob_store: Option<Arc<BlobStore>>,
    /// Maximum number of recent historical images (`ImageRef` + `FunctionResponse.attachments`)
    /// Base64-inlined into a single LLM request body; older images degrade in memory only.
    pub max_inline_history_images: usize,
    /// Optional active foreground application metadata projected ONLY onto the current turn's
    /// wire payload (`<active_window>{"app":...,"bundle_id":...}</active_window>`); never written
    /// into `systemInstruction` or persisted to SQLite, and `window_title` is never serialized.
    pub active_foreground: Option<ForegroundContext>,
    /// Optional Gemini 3.x thinking level override (e.g. `Some("LOW")` for `ModelTier::Fast`
    /// on Gemini 3.x Flash models).
    pub thinking_level: Option<String>,
}

impl LlmTurnRequest {
    /// Returns the effective model identifier for this request.
    pub fn effective_model(&self) -> &str {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(self.config.primary_model.as_str())
    }
}

impl fmt::Debug for LlmTurnRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmTurnRequest")
            .field("conversation_id", &self.conversation_id)
            .field("turn_id", &self.turn_id)
            .field("model", &self.model)
            .field("system_instruction_len", &self.system_instruction.as_ref().map(String::len))
            .field("items_len", &self.items.len())
            .field("tools_len", &self.tools.len())
            .field("config", &self.config)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("has_blob_store", &self.blob_store.is_some())
            .field("max_inline_history_images", &self.max_inline_history_images)
            .field("has_active_foreground", &self.active_foreground.is_some())
            .field("thinking_level", &self.thinking_level)
            .finish()
    }
}

/// Parameters passed to [`AgentLlmProvider::test_connectivity`].
///
/// Implements a custom [`fmt::Debug`] that always redacts `api_key`.
#[derive(Clone)]
pub struct ConnectivityRequest {
    pub config: ProviderConfig,
    /// Optional model override; defaults to `config.primary_model` when `None`.
    pub model: Option<String>,
    pub api_key: Option<String>,
}

impl ConnectivityRequest {
    pub fn effective_model(&self) -> &str {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(self.config.primary_model.as_str())
    }
}

impl fmt::Debug for ConnectivityRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectivityRequest")
            .field("config", &self.config)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Diagnostic result returned by [`AgentLlmProvider::test_connectivity`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectivityReport {
    pub ok: bool,
    pub provider_id: String,
    pub model: String,
    pub latency_ms: u64,
    pub endpoint: String,
    pub used_proxy: bool,
    pub error_kind: Option<TurnFailureKind>,
    pub message: String,
}

/// Model-emitted function call preserving exact raw provider JSON and Gemini `thoughtSignature`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderFunctionCall {
    pub call_id: String,
    pub name: String,
    pub args: Value,
    /// Verbatim provider part JSON (e.g. `{"functionCall":{...},"thoughtSignature":"..."}`)
    /// so subsequent turns replay the exact `model` part structure.
    pub provider_raw_json: String,
    pub thought_signature: Option<String>,
}

/// Streaming events emitted by an [`AgentLlmProvider`] during a single LLM step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderStreamEvent {
    /// Assistant answer text delta.
    TextDelta {
        text: String,
        provider_raw_json: Option<String>,
        thought_signature: Option<String>,
    },
    /// Model reasoning/thought delta (`thought: true`).
    ThoughtDelta {
        text: String,
        provider_raw_json: Option<String>,
        thought_signature: Option<String>,
    },
    /// Model tool invocation request.
    FunctionCall(ProviderFunctionCall),
    /// Token usage telemetry update.
    Usage(UsageStats),
    /// Clean end-of-step terminal marker.
    Completed {
        finish_reason: Option<String>,
        usage: Option<UsageStats>,
    },
}

/// Boxed async stream returned by [`AgentLlmProvider::stream_turn`].
pub type ProviderEventStream = BoxStream<'static, Result<ProviderStreamEvent, AgentError>>;

/// Object-safe async multimodal LLM provider abstraction.
///
/// Implemented by [`crate::GeminiProvider`] and [`crate::MockLlmProvider`], and consumed by
/// [`crate::AgentRuntime`] through `Arc<dyn AgentLlmProvider>`.
pub trait AgentLlmProvider: Send + Sync {
    /// Stable provider identifier (e.g. `"gemini"`, `"mock"`).
    fn provider_id(&self) -> &str;

    /// Initiates a streaming multimodal turn call using `request` and `cancel_token`.
    fn stream_turn(
        &self,
        request: LlmTurnRequest,
        cancel_token: CancellationToken,
    ) -> BoxFuture<'_, Result<ProviderEventStream, AgentError>>;

    /// Performs a lightweight connectivity & credential probe (never leaking secrets).
    fn test_connectivity(
        &self,
        request: ConnectivityRequest,
        cancel_token: CancellationToken,
    ) -> BoxFuture<'_, Result<ConnectivityReport, AgentError>>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini::DEFAULT_MAX_INLINE_HISTORY_IMAGES;

    #[test]
    fn request_debug_redacts_api_key() {
        let secret = "AIzaSy-super-secret-value-9999";
        let req = LlmTurnRequest {
            conversation_id: "c1".into(),
            turn_id: "t1".into(),
            model: None,
            system_instruction: None,
            items: Vec::new(),
            tools: Vec::new(),
            config: ProviderConfig::default(),
            api_key: Some(secret.into()),
            blob_store: None,
            max_inline_history_images: DEFAULT_MAX_INLINE_HISTORY_IMAGES,
            active_foreground: None,
            thinking_level: None,
        };
        let debug_str = format!("{req:?}");
        assert!(!debug_str.contains(secret));
        assert!(debug_str.contains("[REDACTED]"));

        let conn_req = ConnectivityRequest {
            config: ProviderConfig::default(),
            model: Some("gemini-2.5-pro".into()),
            api_key: Some(secret.into()),
        };
        let conn_debug = format!("{conn_req:?}");
        assert!(!conn_debug.contains(secret));
        assert!(conn_debug.contains("[REDACTED]"));
        assert_eq!(conn_req.effective_model(), "gemini-2.5-pro");
    }
}
