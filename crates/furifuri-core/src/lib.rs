//! Headless core crate for Furifuri multimodal protocol, orthogonal state axes,
//! control-plane events, persistence traits, barge-in transaction closure,
//! session projections, and local content-addressed blobs.
//!
//! This crate is pure Rust with zero async runtime (Tokio) dependencies so all
//! state-machine, projection, and Golden Trace replay logic stays deterministic.

pub mod barge_in;
pub mod blob_store;
pub mod desktop;
pub mod events;
pub mod foreground;
pub mod patch_coalescer;
pub mod protocol;
pub mod state_axes;
pub mod storage;
pub mod voice;

pub use barge_in::{
    ClosedApproval, GoldenReplayReport, GoldenTrace, GoldenTraceHeader, GoldenTraceRecord,
    InFlightTurnState, InterruptedTurnClosure, PendingApproval, PendingToolCall,
    SyntheticToolResult, close_interrupted_turn, close_interrupted_turn_from_items,
    floor_char_boundary, replay_golden_trace,
};
pub use blob_store::{
    BlobGcReport, BlobRecord, BlobStore, BlobStoreError, DEFAULT_MAX_BLOB_BYTES, decode_file_uri,
    decode_file_uri_for_target, infer_mime_from_path,
};
pub use desktop::{
    BlobAttachment, FURIFURI_SYNTH_EVENT_MAGIC, MAX_OVERLAY_COORD_ABS, MAX_OVERLAY_DIMENSION,
    ObservationSource, OverlayHighlightKind, OverlayHighlightState, OverlayRect, ScreenCaptureMeta,
    ScreenObservation, ScreenRect,
};
pub use events::{
    AgentEvent, ApprovalStatus, BlockMeta, BlockRole, ConversationAgentEvent, ToolCallStatus,
    TurnFailureKind, project_agent_event,
};
pub use foreground::{ForegroundContext, ForegroundToken};
pub use patch_coalescer::{
    BlockKind, BlockSnapshot, CoalescerConfig, DEFAULT_COALESCE_WINDOW_MS, DraftSnapshot,
    IngestResult, MAX_COALESCE_WINDOW_MS, MIN_COALESCE_WINDOW_MS, PatchApplyError,
    SessionProjection, StaleReason, StreamEvent, UiPatchBatch, UiPatchCoalescer, UiPatchOp,
    apply_patch_batch,
};
pub use protocol::{
    ActionEgress, ActionPhase, ActionReversibility, ActionRisk, ActionRiskAssessment, ActionScope,
    ApprovalGrantScope, ApprovalPolicy, CancelPolicy, ConcurrencyPolicy, ContentPart,
    ControlAction, DraftTurn, InputProvenance, OutputSafetyMode, SensitivityLevel, TurnInput,
    TurnIntent, compute_approval_binding_hash, extract_app_display_label,
    is_eligible_for_app_for_turn_lease, is_high_risk_sink_app, is_terminal_like_text,
    is_user_utterance_substring, normalize_app_lease_key, resolve_app_lease_key,
};
pub use state_axes::{
    BackgroundTaskSnapshot, BackgroundTaskStatus, CompanionPhase, DEFAULT_MAX_BACKGROUND_TASKS,
    InputAxis, OverlayAxis, RunAxis, SpeechAxis, StateAxesSnapshot, TaskSource, TaskStatus,
    TaskSummary, derive_companion_phase, upsert_background_task,
};
pub use storage::{
    AppSettings, BlobRefRecord, CancelCheck, ConversationItem, ConversationRecord,
    ConversationStore, ConversationSummary, CrashRecoveryReport, DEFAULT_COMPANION_NAME,
    DEFAULT_FIRST_SENTENCE_MIN_CHARS, DEFAULT_FOLLOW_UP_WINDOW_MS, DEFAULT_GEMINI_API_BASE_URL,
    DEFAULT_LITE_MODEL, DEFAULT_LIVE_HANDS_FREE_SILENCE_SECS, DEFAULT_LIVE_IDLE_SLEEP_SECS,
    DEFAULT_LIVE_MODEL, DEFAULT_MEMORY_CATEGORY, DEFAULT_NEAR_FIELD_RMS_RATIO,
    DEFAULT_PLANNER_MODEL, DEFAULT_PRIMARY_MODEL, DEFAULT_QUICK_ASK_SHORTCUT,
    DEFAULT_REQUEST_TIMEOUT_MS, DEFAULT_SPEECH_BUDGET_CHARS, DEFAULT_STT_MODEL, DEFAULT_TTS_MODEL,
    DEFAULT_TTS_VOICE, DesktopApprovalMode, DesktopSettings, InterruptReason, InterruptedTurnInfo,
    ItemContent, ItemKind, ItemRole, MAX_COMPANION_NAME_CHARS, MAX_FOLLOW_UP_WINDOW_MS,
    MAX_LIVE_HANDS_FREE_SILENCE_SECS, MAX_LIVE_IDLE_SLEEP_SECS, MAX_MEMORY_CATEGORY_CHARS,
    MAX_MEMORY_CONTENT_CHARS, MAX_MEMORY_KEY_CHARS, MAX_NEAR_FIELD_RMS_RATIO,
    MAX_PERSONA_PROMPT_CHARS, MAX_USER_NICKNAME_CHARS, MIN_FIRST_SENTENCE_MIN_CHARS,
    MIN_FOLLOW_UP_WINDOW_MS, MIN_LIVE_HANDS_FREE_SILENCE_SECS, MIN_LIVE_IDLE_SLEEP_SECS,
    MIN_NEAR_FIELD_RMS_RATIO, MemoryRecord, MemoryStore, ModelTier, PersonaSettings,
    ProviderConfig, PttKeySetting, SecretKey, SecretSource, SecretStatus, SecretStore,
    SettingsStore, StorageError, TtsBackendKind, TurnRecord, TurnStatus, TurnStatusUpdate,
    UsageStats, VoiceSettings, is_live_delegated_turn_id, mask_secret_hint, normalize_memory_key,
    project_items_to_blocks, sanitize_multiline_text, sanitize_single_line_text,
};
pub use voice::{
    AudioTransport, FollowUpEnvironment, LiveFunctionDeclaration, LiveSessionEvent,
    LiveSessionState, LiveToolBehavior, LiveToolCall, LiveToolCallCancellation, LiveToolResponse,
    LiveToolScheduling, LiveUsageMetadata, MediaActivity, SegmentKind, SpeechCaptionSnapshot,
    SpeechMode, SpeechSegment, VoiceTransportMode,
};

pub const CRATE_NAME: &str = "furifuri-core";

/// Returns `true` when `c` is a Unicode BiDi directional control or BOM formatting
/// character (`Cf`) that could spoof visual ordering in untrusted metadata, URLs,
/// paths, or approval summaries.
pub fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// Returns `true` if `s` contains any Unicode BiDi directional control or BOM character.
pub fn contains_bidi_control(s: &str) -> bool {
    s.chars().any(is_bidi_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_identity_smoke() {
        assert_eq!(CRATE_NAME, "furifuri-core");
    }

    #[test]
    fn bidi_control_detection_covers_rlo_isolates_marks_and_bom() {
        for ch in [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202E}', '\u{2066}', '\u{2069}',
            '\u{FEFF}',
        ] {
            assert!(is_bidi_control(ch), "expected {ch:?} to be BiDi control");
        }
        assert!(!is_bidi_control('A'));
        assert!(!is_bidi_control('中'));
        assert!(contains_bidi_control("safe\u{202E}evil"));
        assert!(!contains_bidi_control("https://example.com/访达"));
    }
}
