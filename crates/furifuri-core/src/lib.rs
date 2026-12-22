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
    BlobAttachment, ObservationSource, ScreenCaptureMeta, ScreenObservation, ScreenRect,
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
    ActionEgress, ActionReversibility, ActionRisk, ActionScope, ApprovalPolicy, CancelPolicy,
    ConcurrencyPolicy, ContentPart, ControlAction, DraftTurn, InputProvenance, OutputSafetyMode,
    SensitivityLevel, TurnInput, TurnIntent,
};
pub use state_axes::{
    CompanionPhase, InputAxis, OverlayAxis, RunAxis, SpeechAxis, StateAxesSnapshot, TaskSource,
    TaskStatus, TaskSummary, derive_companion_phase,
};
pub use storage::{
    AppSettings, BlobRefRecord, ConversationItem, ConversationRecord, ConversationStore,
    ConversationSummary, CrashRecoveryReport, DEFAULT_FIRST_SENTENCE_MIN_CHARS,
    DEFAULT_FOLLOW_UP_WINDOW_MS, DEFAULT_GEMINI_API_BASE_URL, DEFAULT_LITE_MODEL,
    DEFAULT_NEAR_FIELD_RMS_RATIO, DEFAULT_PRIMARY_MODEL, DEFAULT_QUICK_ASK_SHORTCUT,
    DEFAULT_REQUEST_TIMEOUT_MS, DEFAULT_SPEECH_BUDGET_CHARS, DEFAULT_STT_MODEL, DEFAULT_TTS_MODEL,
    DEFAULT_TTS_VOICE, DesktopSettings, InterruptReason, InterruptedTurnInfo, ItemContent,
    ItemKind, ItemRole, MAX_FOLLOW_UP_WINDOW_MS, MAX_NEAR_FIELD_RMS_RATIO,
    MIN_FIRST_SENTENCE_MIN_CHARS, MIN_FOLLOW_UP_WINDOW_MS, MIN_NEAR_FIELD_RMS_RATIO,
    ProviderConfig, PttKeySetting, SecretKey, SecretSource, SecretStatus, SecretStore,
    SettingsStore, StorageError, TtsBackendKind, TurnRecord, TurnStatus, TurnStatusUpdate,
    UsageStats, VoiceSettings, mask_secret_hint, project_items_to_blocks,
};
pub use voice::{
    AudioTransport, FollowUpEnvironment, MediaActivity, SegmentKind, SpeechCaptionSnapshot,
    SpeechMode, SpeechSegment,
};

pub const CRATE_NAME: &str = "furifuri-core";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_identity_smoke() {
        assert_eq!(CRATE_NAME, "furifuri-core");
    }
}
