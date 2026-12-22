//! Multimodal input lifecycle (`DraftTurn` -> `TurnInput`), content parts,
//! tool cancel policies, and speech output safety valve settings.

use serde::{Deserialize, Serialize};

use crate::foreground::ForegroundContext;

/// Origin of a user/system input entering the core substrate (`docs/architecture.md` §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputProvenance {
    #[default]
    UserTyped,
    UserVoice,
    UserPaste,
    UserFileDrop,
    QuickAsk,
    ScreenCapture,
    SystemEvent,
    ToolOutput,
}

impl InputProvenance {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserTyped => "user_typed",
            Self::UserVoice => "user_voice",
            Self::UserPaste => "user_paste",
            Self::UserFileDrop => "user_file_drop",
            Self::QuickAsk => "quick_ask",
            Self::ScreenCapture => "screen_capture",
            Self::SystemEvent => "system_event",
            Self::ToolOutput => "tool_output",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user_typed" => Some(Self::UserTyped),
            "user_voice" => Some(Self::UserVoice),
            "user_paste" => Some(Self::UserPaste),
            "user_file_drop" => Some(Self::UserFileDrop),
            "quick_ask" => Some(Self::QuickAsk),
            "screen_capture" => Some(Self::ScreenCapture),
            "system_event" => Some(Self::SystemEvent),
            "tool_output" => Some(Self::ToolOutput),
            _ => None,
        }
    }
}

/// Sensitivity classification attached to inputs and parts (`docs/architecture.md` §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensitivityLevel {
    Public,
    #[default]
    Normal,
    Sensitive,
    Secret,
}

impl SensitivityLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Normal => "normal",
            Self::Sensitive => "sensitive",
            Self::Secret => "secret",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "public" => Some(Self::Public),
            "normal" => Some(Self::Normal),
            "sensitive" => Some(Self::Sensitive),
            "secret" => Some(Self::Secret),
            _ => None,
        }
    }
}

/// Control actions submitted as `TurnIntent::Control`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlAction {
    Mute,
    Unmute,
    StopSpeech,
    CancelTurn,
    /// Immediately halts active foreground turns, all background tasks, and speech/TTS output.
    EmergencyStop,
    OpenMain,
    ToggleCapsule,
    Custom { name: String },
}

/// Semantic intent of a normalized [`TurnInput`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnIntent {
    #[default]
    NewTurn,
    Steer {
        turn_id: String,
    },
    Reply {
        request_id: String,
    },
    Control {
        action: ControlAction,
    },
}

/// Concurrency behavior when an incoming turn arrives while another run is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyPolicy {
    #[default]
    Interrupt,
    Queue,
    Background,
}

impl ConcurrencyPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interrupt => "interrupt",
            Self::Queue => "queue",
            Self::Background => "background",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "interrupt" => Some(Self::Interrupt),
            "queue" => Some(Self::Queue),
            "background" => Some(Self::Background),
            _ => None,
        }
    }
}

/// Tool cancellation policy governing how in-flight tool calls respond to barge-in or cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelPolicy {
    /// Read-only / idempotent tool that can be aborted immediately.
    #[default]
    Abortable,
    /// Atomic side-effecting operation that should run to completion before cleanup.
    MustComplete,
    /// Requires explicit user confirmation before aborting or continuing.
    NeedsUserConfirm,
}

impl CancelPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Abortable => "abortable",
            Self::MustComplete => "must_complete",
            Self::NeedsUserConfirm => "needs_user_confirm",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "abortable" => Some(Self::Abortable),
            "must_complete" => Some(Self::MustComplete),
            "needs_user_confirm" => Some(Self::NeedsUserConfirm),
            _ => None,
        }
    }
}

/// Tool approval policy controlling when explicit user confirmation is required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    /// Execute without prompting for user confirmation.
    #[default]
    Never,
    /// Execute automatically in clean context; require user confirmation when the
    /// effective LLM context is tainted by untrusted media/files or tainting tools.
    Tainted,
    /// Always require explicit user confirmation regardless of context taint.
    Always,
}

impl ApprovalPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::Tainted => "tainted",
            Self::Always => "always",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "never" => Some(Self::Never),
            "tainted" => Some(Self::Tainted),
            "always" => Some(Self::Always),
            _ => None,
        }
    }
}

/// Reversibility classification for M4 action-risk policy evolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionReversibility {
    #[default]
    ReadOnly,
    Reversible,
    Irreversible,
}

/// Data egress classification for M4 action-risk policy evolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionEgress {
    #[default]
    None,
    Local,
    External,
}

/// Blast-radius scope classification for M4 action-risk policy evolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionScope {
    #[default]
    Session,
    App,
    Workspace,
    System,
}

/// Lightweight structured risk descriptor attached to tools for M4 policy evolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionRisk {
    pub reversibility: ActionReversibility,
    pub egress: ActionEgress,
    pub scope: ActionScope,
}

/// Global three-position speech output safety valve (`docs/architecture.md` §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputSafetyMode {
    /// Follow input modality (voice speaks, text stays silent).
    #[default]
    Auto,
    /// Never emit TTS audio.
    Silent,
    /// Speak responses even for typed prompts.
    VoiceFirst,
}

impl OutputSafetyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Silent => "silent",
            Self::VoiceFirst => "voice_first",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "silent" => Some(Self::Silent),
            "voice_first" => Some(Self::VoiceFirst),
            _ => None,
        }
    }
}

/// Extensible multimodal content part carried inside [`DraftTurn`] and [`TurnInput`].
///
/// Binary images and files are referenced strictly by content-addressed `blob_id`
/// (never inline Base64 across QuickJS).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ContentPart {
    Text {
        markdown: String,
    },
    ImageBlob {
        blob_id: String,
        mime: String,
        width: Option<u32>,
        height: Option<u32>,
        byte_len: u64,
    },
    AudioTranscript {
        blob_id: Option<String>,
        transcript: String,
        duration_ms: u64,
    },
    ContextRef {
        kind: String,
        target_id: String,
        label: String,
        span: Option<String>,
    },
    FileBlob {
        blob_id: String,
        file_name: String,
        mime: String,
        byte_len: u64,
    },
}

impl ContentPart {
    pub fn text(markdown: impl Into<String>) -> Self {
        Self::Text {
            markdown: markdown.into(),
        }
    }

    pub fn blob_id(&self) -> Option<&str> {
        match self {
            Self::ImageBlob { blob_id, .. } | Self::FileBlob { blob_id, .. } => {
                Some(blob_id.as_str())
            }
            Self::AudioTranscript { blob_id, .. } => blob_id.as_deref(),
            Self::Text { .. } | Self::ContextRef { .. } => None,
        }
    }
}

/// Streaming pre-commit draft state (voice provisional captions or composer staging).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftTurn {
    pub draft_id: String,
    pub conversation_id: String,
    pub stable_text: String,
    pub provisional_text: String,
    pub parts: Vec<ContentPart>,
    pub provenance: InputProvenance,
    pub sensitivity: SensitivityLevel,
    pub foreground: Option<ForegroundContext>,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
}

impl DraftTurn {
    pub fn new(
        draft_id: impl Into<String>,
        conversation_id: impl Into<String>,
        provenance: InputProvenance,
        now_ms: u64,
    ) -> Self {
        Self {
            draft_id: draft_id.into(),
            conversation_id: conversation_id.into(),
            stable_text: String::new(),
            provisional_text: String::new(),
            parts: Vec::new(),
            provenance,
            sensitivity: SensitivityLevel::Normal,
            foreground: None,
            started_at_ms: now_ms,
            updated_at_ms: now_ms,
        }
    }

    /// Returns `true` when the draft has neither non-whitespace text nor any content parts.
    pub fn is_empty(&self) -> bool {
        self.stable_text.trim().is_empty()
            && self.provisional_text.trim().is_empty()
            && self.parts.is_empty()
    }

    /// Promotes this draft into a normalized [`TurnInput`], folding any stable/provisional text
    /// into a leading `ContentPart::Text` when non-empty.
    pub fn commit(
        self,
        intent: TurnIntent,
        concurrency_policy: ConcurrencyPolicy,
    ) -> TurnInput {
        let mut parts = Vec::with_capacity(self.parts.len() + 1);
        let combined = format!("{}{}", self.stable_text, self.provisional_text);
        let trimmed = combined.trim();
        if !trimmed.is_empty() {
            parts.push(ContentPart::Text {
                markdown: trimmed.to_owned(),
            });
        }
        parts.extend(self.parts);
        TurnInput {
            intent,
            concurrency_policy,
            parts,
            provenance: self.provenance,
            sensitivity: self.sensitivity,
            foreground: self.foreground,
            client_turn_id: Some(self.draft_id),
        }
    }
}

/// Normalized multimodal input entering the Rust headless core.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnInput {
    pub intent: TurnIntent,
    pub concurrency_policy: ConcurrencyPolicy,
    pub parts: Vec<ContentPart>,
    pub provenance: InputProvenance,
    pub sensitivity: SensitivityLevel,
    pub foreground: Option<ForegroundContext>,
    pub client_turn_id: Option<String>,
}

impl TurnInput {
    /// Creates a standard `NewTurn` text input with `Interrupt` concurrency policy.
    pub fn text(markdown: impl Into<String>, provenance: InputProvenance) -> Self {
        Self {
            intent: TurnIntent::NewTurn,
            concurrency_policy: ConcurrencyPolicy::Interrupt,
            parts: vec![ContentPart::text(markdown)],
            provenance,
            sensitivity: SensitivityLevel::Normal,
            foreground: None,
            client_turn_id: None,
        }
    }

    /// Collects all content-addressed `blob_id`s referenced by this turn's parts.
    pub fn referenced_blob_ids(&self) -> Vec<String> {
        self.parts
            .iter()
            .filter_map(|p| p.blob_id().map(ToOwned::to_owned))
            .collect()
    }

    /// Extracts concatenated primary text/transcript content for display previews.
    pub fn primary_text(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                ContentPart::Text { markdown } => {
                    if !out.is_empty() && !markdown.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(markdown);
                }
                ContentPart::AudioTranscript { transcript, .. } => {
                    if !out.is_empty() && !transcript.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(transcript);
                }
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_turn_commits_multimodal_parts_and_extracts_blob_ids() {
        let mut draft = DraftTurn::new("draft-1", "conv-1", InputProvenance::QuickAsk, 100);
        assert!(draft.is_empty());

        draft.stable_text = "Look at this ".into();
        draft.provisional_text = "screenshot".into();
        draft.parts.push(ContentPart::ImageBlob {
            blob_id: "a".repeat(64),
            mime: "image/png".into(),
            width: Some(1280),
            height: Some(720),
            byte_len: 4096,
        });
        draft.foreground = Some(ForegroundContext::new("Code", "lib.rs", "macos:pid:99"));
        assert!(!draft.is_empty());

        let turn = draft.commit(TurnIntent::NewTurn, ConcurrencyPolicy::Queue);
        assert_eq!(turn.intent, TurnIntent::NewTurn);
        assert_eq!(turn.concurrency_policy, ConcurrencyPolicy::Queue);
        assert_eq!(turn.provenance, InputProvenance::QuickAsk);
        assert_eq!(turn.primary_text(), "Look at this screenshot");
        assert_eq!(turn.referenced_blob_ids(), vec!["a".repeat(64)]);
        assert_eq!(turn.parts.len(), 2);

        let json = serde_json::to_string(&turn).expect("TurnInput should serialize");
        let parsed: TurnInput = serde_json::from_str(&json).expect("TurnInput should deserialize");
        assert_eq!(parsed, turn);
    }

    #[test]
    fn enums_roundtrip_string_codecs() {
        for mode in [
            OutputSafetyMode::Auto,
            OutputSafetyMode::Silent,
            OutputSafetyMode::VoiceFirst,
        ] {
            assert_eq!(OutputSafetyMode::parse(mode.as_str()), Some(mode));
        }
        for policy in [
            CancelPolicy::Abortable,
            CancelPolicy::MustComplete,
            CancelPolicy::NeedsUserConfirm,
        ] {
            assert_eq!(CancelPolicy::parse(policy.as_str()), Some(policy));
        }
        for conc in [
            ConcurrencyPolicy::Interrupt,
            ConcurrencyPolicy::Queue,
            ConcurrencyPolicy::Background,
        ] {
            assert_eq!(ConcurrencyPolicy::parse(conc.as_str()), Some(conc));
        }
        for ap in [
            ApprovalPolicy::Never,
            ApprovalPolicy::Tainted,
            ApprovalPolicy::Always,
        ] {
            assert_eq!(ApprovalPolicy::parse(ap.as_str()), Some(ap));
        }

        let risk_default: ActionRisk = serde_json::from_str("{}").unwrap();
        assert_eq!(risk_default, ActionRisk::default());
        assert_eq!(risk_default.reversibility, ActionReversibility::ReadOnly);
        assert_eq!(risk_default.egress, ActionEgress::None);
        assert_eq!(risk_default.scope, ActionScope::Session);

        let stop_json = serde_json::to_string(&ControlAction::EmergencyStop).unwrap();
        assert_eq!(stop_json, r#"{"kind":"emergency_stop"}"#);
        let parsed_stop: ControlAction = serde_json::from_str(&stop_json).unwrap();
        assert_eq!(parsed_stop, ControlAction::EmergencyStop);
    }
}
