//! Async agent runtime, Gemini 3/4 streaming multimodal provider, tool registry, and
//! scriptable `MockLlmProvider` for Furifuri.
//!
//! Strictly depends only on `furifuri-core` (never on `furifuri-storage`), collaborating
//! with persistence via `ConversationStore`, `SettingsStore`, `SecretStore`, and `BlobStore`.

pub mod error;
pub mod gemini;
pub mod gui_lease;
pub mod memory_tools;
pub mod mock;
pub mod provider;
pub mod runtime;
pub mod sse;
pub mod tools;

pub use error::{AgentError, redact_secrets};
pub use gemini::{
    COMPACTED_READ_UI_NOTE, CONNECTIVITY_READ_TIMEOUT_SECS, DEFAULT_ACTIVE_TURN_FULL_READ_UI_KEEP,
    DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_MAX_INLINE_HISTORY_IMAGES, GeminiProvider,
    GeminiSseParser, InlineImageSlot, MAX_ACTIVE_WINDOW_APP_CHARS,
    MAX_ACTIVE_WINDOW_BUNDLE_ID_CHARS, MAX_INLINE_IMAGE_BYTES, MIN_STREAM_READ_TIMEOUT_MS,
    ProxyDecision, ProxySource, build_gemini_request_body, build_model_metadata_url,
    build_stream_url, classify_http_error, compact_read_ui_response, ensure_json_object_response,
    format_active_window_tag, is_gemini_3_flash_model, normalize_proxy_url, parse_retry_after_ms,
    resolve_proxy_decision, resolve_proxy_decision_with_env, resolve_thinking_level,
    select_full_read_ui_item_indices, select_inline_history_image_slots,
};
pub use gui_lease::{ConversationTaintState, GuiLeaseGuard, SharedGuiLease};
pub use memory_tools::{ForgetFactTool, RememberFactTool, register_memory_tools};
pub use mock::{MockLlmProvider, MockStep, MockStreamChunk, RecordedLlmRequest};
pub use provider::{
    AgentLlmProvider, ConnectivityReport, ConnectivityRequest, LlmTurnRequest, ProviderEventStream,
    ProviderFunctionCall, ProviderStreamEvent, ToolDeclaration,
};
pub use runtime::{
    AgentRuntime, AgentRuntimeConfig, ApprovalEvaluation, ApprovalGateCallback, ApprovalResolution,
    BackgroundTaskSummaryPersistRequest, DEFAULT_CONSECUTIVE_IDENTICAL_CALL_LIMIT,
    DEFAULT_MAX_TOOL_STEPS, DEFAULT_MAX_UI_ACTIONS_PER_TURN, DEFAULT_PERSONA_STYLE_GUIDE,
    ForegroundProvider, ImmediateStopWaiters, InterruptSummary, LIVE_APP_FOR_TURN_MAX_TTL,
    LiveAppForTurnLease, LiveDelegatedTurnRequest, LiveTurnPersistRequest, LiveTurnPersistResult,
    MAX_PROMPT_MEMORIES, MAX_PROMPT_MEMORIES_CHARS, PendingApprovalInfo, RuntimeClock, TurnHandle,
    TurnOutcome, VOICE_ALITE_SOFT_PROMPT, build_effective_system_instruction,
    build_effective_system_instruction_with_foreground,
    build_effective_system_instruction_with_persona_and_memories, canonicalize_json_value,
    evaluate_tool_approval_requirement, evaluate_tool_approval_requirement_with_mode,
    format_audible_interruption_note, format_foreground_context, format_persona_instruction,
    format_user_memories_block, is_history_context_tainted, is_turn_input_tainted,
    should_inject_voice_soft_prompt,
};
pub use sse::{SseDecodeError, SseEvent, SseFrameDecoder};
pub use tools::{
    AgentTool, DEFAULT_MAX_TOOL_OUTPUT_BYTES, GetCurrentTimeTool, ReadEnvironmentSummaryTool,
    RecordTurnCheckpointTool, ToolAssessmentContext, ToolContext, ToolOutput, ToolRegistry,
    TurnCheckpoint, format_unix_secs_iso8601_utc, truncate_tool_output_json,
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
