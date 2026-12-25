//! Four orthogonal state axes and pure deterministic visual phase derivation.
//!
//! Instead of a single mutually-exclusive `phase` enum (which easily drifts into
//! contradictions like "idle while still speaking or running a tool"), Furifuri tracks
//! four independent axes and derives [`CompanionPhase`] via [`derive_companion_phase`].

use serde::{Deserialize, Serialize};

/// Voice/input capture axis (`docs/architecture.md` §2.2).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum InputAxis {
    #[default]
    Off,
    PttListening,
    VadListening,
    Finalizing,
    FollowUp {
        expires_at_ms: u64,
    },
}

impl InputAxis {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::PttListening => "ptt_listening",
            Self::VadListening => "vad_listening",
            Self::Finalizing => "finalizing",
            Self::FollowUp { .. } => "follow_up",
        }
    }
}

/// Agent run lifecycle axis (`docs/architecture.md` §2.2).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RunAxis {
    #[default]
    Idle,
    Thinking,
    Streaming,
    ToolRunning {
        tool_ids: Vec<String>,
    },
    AwaitingApproval {
        request_id: String,
    },
    Error {
        message: String,
    },
}

impl RunAxis {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Thinking => "thinking",
            Self::Streaming => "streaming",
            Self::ToolRunning { .. } => "tool_running",
            Self::AwaitingApproval { .. } => "awaiting_approval",
            Self::Error { .. } => "error",
        }
    }
}

/// Speech synthesis and playback axis (`docs/architecture.md` §2.2).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SpeechAxis {
    #[default]
    Silent,
    Synthesizing,
    Speaking {
        segment_id: String,
        played_ms: u64,
    },
    Muted,
}

impl SpeechAxis {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Silent => "silent",
            Self::Synthesizing => "synthesizing",
            Self::Speaking { .. } => "speaking",
            Self::Muted => "muted",
        }
    }
}

/// Origin of a background task tracked on the overlay axis.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskSource {
    #[default]
    Internal,
    External {
        agent: String,
    },
}

/// Lifecycle status of a background task surfaced in [`TaskSummary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Running,
    AwaitingApproval,
    Completed,
    Interrupted,
    Failed,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "running" => Some(Self::Running),
            "awaiting_approval" => Some(Self::AwaitingApproval),
            "completed" => Some(Self::Completed),
            "interrupted" => Some(Self::Interrupted),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Default bounded number of Live/async background task entries retained in [`crate::SessionProjection`].
pub const DEFAULT_MAX_BACKGROUND_TASKS: usize = 20;

/// Lifecycle status of a Live-delegated async background task projected into [`crate::SessionProjection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskStatus {
    #[default]
    Queued,
    Running,
    AwaitingApproval,
    Completed,
    Failed,
    Cancelled,
}

impl BackgroundTaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "awaiting_approval" => Some(Self::AwaitingApproval),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Low-frequency projection snapshot of an asynchronous background task (emitted only on state transitions).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BackgroundTaskSnapshot {
    pub task_id: String,
    pub call_id: String,
    #[serde(default)]
    pub conversation_id: String,
    pub label: String,
    pub goal: String,
    #[serde(default)]
    pub requires_gui: bool,
    #[serde(default)]
    pub status: BackgroundTaskStatus,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub started_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
}

/// Upserts `task` into `tasks` by `task_id` and enforces a bounded retention ceiling `max_entries`,
/// evicting the oldest terminal entries first so active tasks are preserved whenever possible.
pub fn upsert_background_task(
    tasks: &mut Vec<BackgroundTaskSnapshot>,
    task: BackgroundTaskSnapshot,
    max_entries: usize,
) {
    let cap = max_entries.max(1);
    if let Some(existing) = tasks.iter_mut().find(|t| t.task_id == task.task_id) {
        *existing = task;
    } else {
        tasks.push(task);
    }

    while tasks.len() > cap {
        if let Some(idx) = tasks.iter().position(|t| t.status.is_terminal()) {
            tasks.remove(idx);
        } else {
            tasks.remove(0);
        }
    }
}

/// Compact descriptor for an active background task surfaced on the overlay axis.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TaskSummary {
    pub task_id: String,
    #[serde(default)]
    pub conversation_id: String,
    pub label: String,
    pub progress: Option<u8>,
    #[serde(default)]
    pub status: TaskStatus,
    #[serde(default)]
    pub pending_approval_id: Option<String>,
    #[serde(default)]
    pub tainted: bool,
    #[serde(default)]
    pub source: TaskSource,
}

/// Overlay / window presentation and background task axis (`docs/architecture.md` §2.2).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OverlayAxis {
    #[default]
    None,
    CapsuleVisible,
    QuickAskOpen,
    BackgroundTasks {
        tasks: Vec<TaskSummary>,
    },
    Attention {
        reason: String,
    },
}

impl OverlayAxis {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::CapsuleVisible => "capsule_visible",
            Self::QuickAskOpen => "quick_ask_open",
            Self::BackgroundTasks { .. } => "background_tasks",
            Self::Attention { .. } => "attention",
        }
    }
}

/// Complete snapshot of all four orthogonal state axes.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StateAxesSnapshot {
    pub input: InputAxis,
    pub run: RunAxis,
    pub speech: SpeechAxis,
    pub overlay: OverlayAxis,
}

/// Derived visual companion phase rendered by L0 badge / L1 capsule / L2 status header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionPhase {
    #[default]
    Idle,
    Listening,
    Finalizing,
    FollowUp,
    Thinking,
    Streaming,
    ToolRunning,
    AwaitingApproval,
    Speaking,
    Error,
}

impl CompanionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Listening => "listening",
            Self::Finalizing => "finalizing",
            Self::FollowUp => "follow_up",
            Self::Thinking => "thinking",
            Self::Streaming => "streaming",
            Self::ToolRunning => "tool_running",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Speaking => "speaking",
            Self::Error => "error",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "idle" => Some(Self::Idle),
            "listening" => Some(Self::Listening),
            "finalizing" => Some(Self::Finalizing),
            "follow_up" => Some(Self::FollowUp),
            "thinking" => Some(Self::Thinking),
            "streaming" => Some(Self::Streaming),
            "tool_running" => Some(Self::ToolRunning),
            "awaiting_approval" => Some(Self::AwaitingApproval),
            "speaking" => Some(Self::Speaking),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// Pure, deterministic visual phase derivation from the four orthogonal state axes.
///
/// Priority invariants (guaranteed never to show `Idle` while capturing, speaking,
/// running tools, streaming, thinking, or awaiting approval):
/// 1. Active user voice capture (`PttListening` / `VadListening` -> `Listening`, `Finalizing` -> `Finalizing`)
/// 2. Blocking user approval (`RunAxis::AwaitingApproval` -> `AwaitingApproval`)
/// 3. Active audio output (`SpeechAxis::Speaking` -> `Speaking`)
/// 4. Active agent execution (`ToolRunning` > `Streaming` > `Thinking`)
/// 5. Speech synthesis tail (`SpeechAxis::Synthesizing` -> `Speaking`)
/// 6. Post-speech follow-up listening window (`InputAxis::FollowUp` -> `FollowUp`)
/// 7. Terminal run error (`RunAxis::Error` -> `Error`)
/// 8. Otherwise `Idle` (even if `SpeechAxis::Muted` or background `OverlayAxis` is active).
pub fn derive_companion_phase(axes: &StateAxesSnapshot) -> CompanionPhase {
    match &axes.input {
        InputAxis::PttListening | InputAxis::VadListening => return CompanionPhase::Listening,
        InputAxis::Finalizing => return CompanionPhase::Finalizing,
        InputAxis::Off | InputAxis::FollowUp { .. } => {}
    }

    if matches!(axes.run, RunAxis::AwaitingApproval { .. }) {
        return CompanionPhase::AwaitingApproval;
    }

    if matches!(axes.speech, SpeechAxis::Speaking { .. }) {
        return CompanionPhase::Speaking;
    }

    match &axes.run {
        RunAxis::ToolRunning { .. } => return CompanionPhase::ToolRunning,
        RunAxis::Streaming => return CompanionPhase::Streaming,
        RunAxis::Thinking => return CompanionPhase::Thinking,
        RunAxis::Idle | RunAxis::Error { .. } | RunAxis::AwaitingApproval { .. } => {}
    }

    if matches!(axes.speech, SpeechAxis::Synthesizing) {
        return CompanionPhase::Speaking;
    }

    if matches!(axes.input, InputAxis::FollowUp { .. }) {
        return CompanionPhase::FollowUp;
    }

    if matches!(axes.run, RunAxis::Error { .. }) {
        return CompanionPhase::Error;
    }

    CompanionPhase::Idle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_axes_derive_idle() {
        let axes = StateAxesSnapshot::default();
        assert_eq!(derive_companion_phase(&axes), CompanionPhase::Idle);
    }

    #[test]
    fn active_capture_overrides_speaking_and_running() {
        let ptt_barge_in = StateAxesSnapshot {
            input: InputAxis::PttListening,
            run: RunAxis::Streaming,
            speech: SpeechAxis::Speaking {
                segment_id: "seg-1".into(),
                played_ms: 420,
            },
            overlay: OverlayAxis::CapsuleVisible,
        };
        assert_eq!(derive_companion_phase(&ptt_barge_in), CompanionPhase::Listening);

        let vad_barge_in = StateAxesSnapshot {
            input: InputAxis::VadListening,
            run: RunAxis::ToolRunning {
                tool_ids: vec!["tool-1".into()],
            },
            speech: SpeechAxis::Silent,
            overlay: OverlayAxis::None,
        };
        assert_eq!(derive_companion_phase(&vad_barge_in), CompanionPhase::Listening);

        let finalizing = StateAxesSnapshot {
            input: InputAxis::Finalizing,
            run: RunAxis::Thinking,
            speech: SpeechAxis::Synthesizing,
            overlay: OverlayAxis::CapsuleVisible,
        };
        assert_eq!(derive_companion_phase(&finalizing), CompanionPhase::Finalizing);
    }

    #[test]
    fn approval_and_speaking_never_collapse_to_idle() {
        let awaiting = StateAxesSnapshot {
            input: InputAxis::Off,
            run: RunAxis::AwaitingApproval {
                request_id: "req-1".into(),
            },
            speech: SpeechAxis::Speaking {
                segment_id: "seg-ask".into(),
                played_ms: 100,
            },
            overlay: OverlayAxis::Attention {
                reason: "approval".into(),
            },
        };
        assert_eq!(
            derive_companion_phase(&awaiting),
            CompanionPhase::AwaitingApproval
        );

        let speaking_after_run_idle = StateAxesSnapshot {
            input: InputAxis::Off,
            run: RunAxis::Idle,
            speech: SpeechAxis::Speaking {
                segment_id: "seg-2".into(),
                played_ms: 900,
            },
            overlay: OverlayAxis::CapsuleVisible,
        };
        assert_eq!(
            derive_companion_phase(&speaking_after_run_idle),
            CompanionPhase::Speaking
        );

        let synthesizing_tail = StateAxesSnapshot {
            input: InputAxis::Off,
            run: RunAxis::Idle,
            speech: SpeechAxis::Synthesizing,
            overlay: OverlayAxis::None,
        };
        assert_eq!(
            derive_companion_phase(&synthesizing_tail),
            CompanionPhase::Speaking
        );
    }

    #[test]
    fn run_states_follow_up_error_and_muted_matrix() {
        let tool_running = StateAxesSnapshot {
            run: RunAxis::ToolRunning {
                tool_ids: vec!["call-1".into()],
            },
            speech: SpeechAxis::Muted,
            ..StateAxesSnapshot::default()
        };
        assert_eq!(derive_companion_phase(&tool_running), CompanionPhase::ToolRunning);

        let streaming = StateAxesSnapshot {
            run: RunAxis::Streaming,
            ..StateAxesSnapshot::default()
        };
        assert_eq!(derive_companion_phase(&streaming), CompanionPhase::Streaming);

        let thinking = StateAxesSnapshot {
            run: RunAxis::Thinking,
            ..StateAxesSnapshot::default()
        };
        assert_eq!(derive_companion_phase(&thinking), CompanionPhase::Thinking);

        let follow_up = StateAxesSnapshot {
            input: InputAxis::FollowUp {
                expires_at_ms: 10_000,
            },
            run: RunAxis::Idle,
            speech: SpeechAxis::Silent,
            overlay: OverlayAxis::CapsuleVisible,
        };
        assert_eq!(derive_companion_phase(&follow_up), CompanionPhase::FollowUp);

        let error = StateAxesSnapshot {
            run: RunAxis::Error {
                message: "auth failed".into(),
            },
            ..StateAxesSnapshot::default()
        };
        assert_eq!(derive_companion_phase(&error), CompanionPhase::Error);

        let muted_with_tasks = StateAxesSnapshot {
            input: InputAxis::Off,
            run: RunAxis::Idle,
            speech: SpeechAxis::Muted,
            overlay: OverlayAxis::BackgroundTasks {
                tasks: vec![TaskSummary {
                    task_id: "t1".into(),
                    label: "Indexing".into(),
                    progress: Some(50),
                    ..TaskSummary::default()
                }],
            },
        };
        assert_eq!(derive_companion_phase(&muted_with_tasks), CompanionPhase::Idle);

        // Legacy TaskSummary JSON without M3/M4 seam fields must deserialize cleanly.
        let legacy_task: TaskSummary =
            serde_json::from_str(r#"{"task_id":"bg-1","label":"Work","progress":40}"#).unwrap();
        assert_eq!(legacy_task.status, TaskStatus::Running);
        assert_eq!(legacy_task.pending_approval_id, None);
        assert!(!legacy_task.tainted);
        assert_eq!(legacy_task.source, TaskSource::Internal);
    }
}
