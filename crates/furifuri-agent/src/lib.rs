//! Async agent runtime, Gemini 3/4 streaming multimodal provider, tool registry, and
//! scriptable `MockLlmProvider` for Furifuri.
//!
//! Strictly depends only on `furifuri-core` (never on `furifuri-storage`), collaborating
//! with persistence via `ConversationStore`, `SettingsStore`, `SecretStore`, and `BlobStore`.

pub mod error;
pub mod gemini;
pub mod mock;
pub mod provider;
pub mod runtime;
pub mod sse;
pub mod tools;

pub use error::{AgentError, redact_secrets};
pub use gemini::{
    CONNECTIVITY_READ_TIMEOUT_SECS, DEFAULT_CONNECT_TIMEOUT_SECS, GeminiProvider, GeminiSseParser,
    MAX_INLINE_IMAGE_BYTES, MIN_STREAM_READ_TIMEOUT_MS, ProxyDecision, ProxySource,
    build_gemini_request_body, build_model_metadata_url, build_stream_url, classify_http_error,
    ensure_json_object_response, normalize_proxy_url, parse_retry_after_ms,
    resolve_proxy_decision, resolve_proxy_decision_with_env,
};
pub use mock::{MockLlmProvider, MockStep, MockStreamChunk, RecordedLlmRequest};
pub use provider::{
    AgentLlmProvider, ConnectivityReport, ConnectivityRequest, LlmTurnRequest, ProviderEventStream,
    ProviderFunctionCall, ProviderStreamEvent, ToolDeclaration,
};
pub use runtime::{
    AgentRuntime, AgentRuntimeConfig, ApprovalResolution, InterruptSummary, TurnHandle, TurnOutcome,
    VOICE_ALITE_SOFT_PROMPT, build_effective_system_instruction, format_audible_interruption_note,
    format_foreground_context, should_inject_voice_soft_prompt,
};
pub use sse::{SseDecodeError, SseEvent, SseFrameDecoder};
pub use tools::{
    AgentTool, GetCurrentTimeTool, ReadEnvironmentSummaryTool, RecordTurnCheckpointTool,
    ToolContext, ToolOutput, ToolRegistry, TurnCheckpoint, format_unix_secs_iso8601_utc,
};

pub const CRATE_NAME: &str = "furifuri-agent";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_identity_smoke() {
        assert_eq!(CRATE_NAME, "furifuri-agent");
    }
}
