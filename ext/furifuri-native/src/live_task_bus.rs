//! Asynchronous Live background task bus (`M5-PR2a`).
//!
//! Isolates all Gemini Live tool-calling concerns from `live_coordinator.rs` and
//! `agent_host.rs`:
//! - Machine-verified Live tool whitelist enforced at BOTH registration and dispatch time
//!   (`ApprovalPolicy::Never` + `ActionPhase::ReadOnly` + `!taints_context()` +
//!   `!counts_as_ui_action()` + `!requires_gui_lease()` + `ActionEgress::None`);
//! - 4 safe Live tools: `delegate_task` (`NON_BLOCKING`), `task_status` (`BLOCKING`),
//!   `cancel_task` (`BLOCKING`), and `recall_user_memories` (`BLOCKING`);
//! - Anti-self-excitation causal gate (`user_utterance_seq > last_delegated_utterance_seq`),
//!   idempotent deduplication by `call_id` and normalized `(goal, requires_gui)`, and hard
//!   concurrency cap (`1` GUI + `2` non-GUI = `3` total);
//! - Unified `Semaphore(1)` [`SharedGuiLease`] ownership for `requires_gui == true` tasks
//!   (propagated via `gui_lease_held = true` to avoid internal reentrancy deadlock);
//! - Bidirectional sticky taint bridge (`LiveSessionTaint` <-> `ConversationTaintState`) and
//!   Sunna P0 raw-utterance provenance (`raw_user_transcript` only, never `goal`);
//! - `toolCallCancellation` propagation, `ws_session_gen` validation before `WHEN_IDLE`
//!   proactive responses, SQLite completion summary persistence, and `BackgroundTasks`
//!   projection updates.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use furifuri_agent::{
    AgentError, AgentRuntime, AgentTool, BackgroundTaskSummaryPersistRequest,
    ConversationTaintState, LiveDelegatedTurnRequest, SharedGuiLease, ToolAssessmentContext,
    ToolContext, ToolOutput, TurnOutcome,
};
use furifuri_core::{
    ActionEgress, ActionPhase, ActionReversibility, ActionRisk, ActionScope, AgentEvent,
    ApprovalPolicy, BackgroundTaskSnapshot, BackgroundTaskStatus, CancelPolicy,
    DEFAULT_MAX_BACKGROUND_TASKS, InputProvenance, LiveFunctionDeclaration, LiveToolBehavior,
    LiveToolCall, LiveToolResponse, LiveToolScheduling, MemoryStore, sanitize_multiline_text,
    sanitize_single_line_text, upsert_background_task,
};
use furifuri_voice::gemini_live::GeminiLiveSender;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Maximum concurrent in-flight background tasks requiring desktop GUI access (`Semaphore(1)`).
pub(crate) const MAX_CONCURRENT_GUI_TASKS: usize = 1;
/// Maximum concurrent in-flight non-GUI background tasks.
pub(crate) const MAX_CONCURRENT_NON_GUI_TASKS: usize = 2;
/// Total hard concurrent ceiling across GUI + non-GUI background tasks.
pub(crate) const MAX_CONCURRENT_TOTAL_TASKS: usize =
    MAX_CONCURRENT_GUI_TASKS + MAX_CONCURRENT_NON_GUI_TASKS;

/// Default and maximum number of memories returned by `recall_user_memories`.
const DEFAULT_RECALL_MEMORIES_LIMIT: usize = 10;
const MAX_RECALL_MEMORIES_LIMIT: usize = 20;

/// Concise system guidance injected into `GeminiLiveConfig::system_instruction` so the Live
/// voice model delegates all desktop/multi-step work cleanly without fabricating completion.
pub(crate) const LIVE_DELEGATION_SYSTEM_GUIDANCE: &str = "后台任务与桌面操作约束：凡涉及桌面操作、打开或关闭应用、看屏、读取或点击界面、填写内容、打开网页或需要多步完成的任务，必须调用 delegate_task 委托给后台执行（涉及界面、应用、看屏或键鼠操作时将 requires_gui 设为 true），先用一句简短口语回应用户（例如“好的，我后台帮你处理”），然后继续自然与用户聊天；严禁凭空声称已完成桌面操作；收到 delegate_task 返回结果后，简明如实向用户播报结果，不要无故重复发起相同任务。查询任务进度可调用 task_status，取消任务可调用 cancel_task，回忆用户偏好可调用 recall_user_memories。";

static NEXT_BG_TASK_NONCE: AtomicU64 = AtomicU64::new(1);

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Mechanical safety violation returned when a tool fails Live whitelist verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LiveWhitelistError {
    ApprovalPolicyNotNever {
        tool: String,
        policy: ApprovalPolicy,
    },
    ActionPhaseNotReadOnly {
        tool: String,
        phase: ActionPhase,
        reversibility: ActionReversibility,
    },
    TaintsContextForbidden {
        tool: String,
    },
    UiActionOrGuiLeaseForbidden {
        tool: String,
    },
    ExternalEgressForbidden {
        tool: String,
        egress: ActionEgress,
    },
    ScopeNotSession {
        tool: String,
        scope: ActionScope,
    },
    DuplicateToolName {
        tool: String,
    },
    UnknownTool {
        tool: String,
    },
}

impl fmt::Display for LiveWhitelistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApprovalPolicyNotNever { tool, policy } => write!(
                f,
                "live tool `{tool}` rejected: approval_policy must be Never, got {:?}",
                policy
            ),
            Self::ActionPhaseNotReadOnly {
                tool,
                phase,
                reversibility,
            } => write!(
                f,
                "live tool `{tool}` rejected: must be ReadOnly (got phase={:?}, reversibility={:?})",
                phase, reversibility
            ),
            Self::TaintsContextForbidden { tool } => {
                write!(f, "live tool `{tool}` rejected: taints_context() must be false")
            }
            Self::UiActionOrGuiLeaseForbidden { tool } => write!(
                f,
                "live tool `{tool}` rejected: counts_as_ui_action() and requires_gui_lease() must be false"
            ),
            Self::ExternalEgressForbidden { tool, egress } => write!(
                f,
                "live tool `{tool}` rejected: action_risk().egress must be None, got {:?}",
                egress
            ),
            Self::ScopeNotSession { tool, scope } => write!(
                f,
                "live tool `{tool}` rejected: action_risk().scope must be Session, got {:?}",
                scope
            ),
            Self::DuplicateToolName { tool } => {
                write!(f, "live tool `{tool}` already registered")
            }
            Self::UnknownTool { tool } => {
                write!(f, "live tool `{tool}` is not in the verified whitelist")
            }
        }
    }
}

impl std::error::Error for LiveWhitelistError {}

/// Mechanically verifies all 4 Live safety invariants (+ GUI-lease and egress defense-in-depth):
/// 1. `ApprovalPolicy::Never`
/// 2. `ActionPhase::ReadOnly` (and `ActionReversibility::ReadOnly`)
/// 3. `!taints_context()`
/// 4. `!counts_as_ui_action()` (and `!requires_gui_lease()`, `ActionEgress::None`)
pub(crate) fn verify_live_tool_invariants(tool: &dyn AgentTool) -> Result<(), LiveWhitelistError> {
    let name = tool.name().to_owned();
    let policy = tool.approval_policy();
    if policy != ApprovalPolicy::Never {
        return Err(LiveWhitelistError::ApprovalPolicyNotNever { tool: name, policy });
    }

    let risk = tool.action_risk();
    let assessment = tool.assess_call(&json!({}), &ToolAssessmentContext::default());
    if risk.reversibility != ActionReversibility::ReadOnly
        || assessment.phase != ActionPhase::ReadOnly
    {
        return Err(LiveWhitelistError::ActionPhaseNotReadOnly {
            tool: name,
            phase: assessment.phase,
            reversibility: risk.reversibility,
        });
    }

    if tool.taints_context() {
        return Err(LiveWhitelistError::TaintsContextForbidden { tool: name });
    }

    if tool.counts_as_ui_action() || tool.requires_gui_lease() {
        return Err(LiveWhitelistError::UiActionOrGuiLeaseForbidden { tool: name });
    }

    if risk.egress != ActionEgress::None {
        return Err(LiveWhitelistError::ExternalEgressForbidden {
            tool: name,
            egress: risk.egress,
        });
    }

    if risk.scope != ActionScope::Session {
        return Err(LiveWhitelistError::ScopeNotSession {
            tool: name,
            scope: risk.scope,
        });
    }

    Ok(())
}

struct RegisteredLiveTool {
    tool: Arc<dyn AgentTool>,
    behavior: LiveToolBehavior,
}

/// Machine-verified registry of tools exposed to `gemini-live-1`.
/// Enforces [`verify_live_tool_invariants`] at BOTH registration time and dispatch time.
pub(crate) struct LiveToolWhitelist {
    order: Vec<String>,
    entries: HashMap<String, RegisteredLiveTool>,
}

impl LiveToolWhitelist {
    pub(crate) fn empty() -> Self {
        Self {
            order: Vec::new(),
            entries: HashMap::new(),
        }
    }

    /// Registers a candidate tool after mechanically verifying all Live safety invariants.
    pub(crate) fn register(
        &mut self,
        tool: Arc<dyn AgentTool>,
        behavior: LiveToolBehavior,
    ) -> Result<(), LiveWhitelistError> {
        verify_live_tool_invariants(tool.as_ref())?;
        let name = tool.name().to_owned();
        if self.entries.contains_key(&name) {
            return Err(LiveWhitelistError::DuplicateToolName { tool: name });
        }
        self.order.push(name.clone());
        self.entries
            .insert(name, RegisteredLiveTool { tool, behavior });
        Ok(())
    }

    /// Builds the canonical 4-tool Live whitelist (`delegate_task`, `task_status`,
    /// `cancel_task`, `recall_user_memories`).
    pub(crate) fn default_safe_tools() -> Self {
        let mut wl = Self::empty();
        wl.register(Arc::new(DelegateTaskToolSpec), LiveToolBehavior::NonBlocking)
            .expect("delegate_task satisfies Live safety invariants");
        wl.register(Arc::new(TaskStatusToolSpec), LiveToolBehavior::Blocking)
            .expect("task_status satisfies Live safety invariants");
        wl.register(Arc::new(CancelTaskToolSpec), LiveToolBehavior::Blocking)
            .expect("cancel_task satisfies Live safety invariants");
        wl.register(
            Arc::new(RecallUserMemoriesToolSpec),
            LiveToolBehavior::Blocking,
        )
        .expect("recall_user_memories satisfies Live safety invariants");
        wl
    }

    /// Dispatch-time verification ensuring `name` is registered AND still satisfies every
    /// mechanical invariant before any handler runs.
    pub(crate) fn verify_dispatch(&self, name: &str) -> Result<LiveToolBehavior, LiveWhitelistError> {
        let Some(entry) = self.entries.get(name) else {
            return Err(LiveWhitelistError::UnknownTool {
                tool: name.to_owned(),
            });
        };
        verify_live_tool_invariants(entry.tool.as_ref())?;
        Ok(entry.behavior)
    }

    /// Returns wire-ready [`LiveFunctionDeclaration`] entries for `GeminiLiveConfig::tools`.
    pub(crate) fn declarations(&self) -> Vec<LiveFunctionDeclaration> {
        self.order
            .iter()
            .filter_map(|name| self.entries.get(name))
            .map(|entry| LiveFunctionDeclaration {
                name: entry.tool.name().to_owned(),
                description: entry.tool.description().to_owned(),
                parameters: Some(entry.tool.parameters_schema()),
                behavior: Some(entry.behavior),
            })
            .collect()
    }
}

struct DelegateTaskToolSpec;
impl AgentTool for DelegateTaskToolSpec {
    fn name(&self) -> &str {
        "delegate_task"
    }

    fn description(&self) -> &str {
        "Delegates a desktop action, screen/UI inspection, or multi-step background task to the asynchronous Thinker agent runtime without blocking voice conversation."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "OBJECT",
            "properties": {
                "goal": {
                    "type": "STRING",
                    "description": "Clear, concise description of the background goal to execute."
                },
                "requires_gui": {
                    "type": "BOOLEAN",
                    "description": "Set true when the task opens/quits apps, captures the screen, reads UI elements, or clicks/types on desktop windows."
                },
                "label": {
                    "type": "STRING",
                    "description": "Optional short human-readable task label for status display."
                }
            },
            "required": ["goal"]
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::Abortable
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        ApprovalPolicy::Never
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            reversibility: ActionReversibility::ReadOnly,
            egress: ActionEgress::None,
            scope: ActionScope::Session,
        }
    }

    fn execute<'a>(
        &'a self,
        _args: Value,
        _ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        Box::pin(async {
            Err(AgentError::InvalidInput(
                "delegate_task must be dispatched through LiveTaskBus".to_owned(),
            ))
        })
    }
}

struct TaskStatusToolSpec;
impl AgentTool for TaskStatusToolSpec {
    fn name(&self) -> &str {
        "task_status"
    }

    fn description(&self) -> &str {
        "Queries the status of a specific delegated background task or lists active and recent background tasks."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "OBJECT",
            "properties": {
                "task_id": {
                    "type": "STRING",
                    "description": "Optional specific task_id to inspect; omit to list active and recent tasks."
                }
            }
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::Abortable
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        ApprovalPolicy::Never
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            reversibility: ActionReversibility::ReadOnly,
            egress: ActionEgress::None,
            scope: ActionScope::Session,
        }
    }

    fn execute<'a>(
        &'a self,
        _args: Value,
        _ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        Box::pin(async {
            Err(AgentError::InvalidInput(
                "task_status must be dispatched through LiveTaskBus".to_owned(),
            ))
        })
    }
}

struct CancelTaskToolSpec;
impl AgentTool for CancelTaskToolSpec {
    fn name(&self) -> &str {
        "cancel_task"
    }

    fn description(&self) -> &str {
        "Cancels a specific in-flight background task by task_id or cancels all active background tasks when all=true."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "OBJECT",
            "properties": {
                "task_id": {
                    "type": "STRING",
                    "description": "Specific background task_id to cancel."
                },
                "all": {
                    "type": "BOOLEAN",
                    "description": "Set true to cancel all currently active background tasks."
                }
            }
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::Abortable
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        ApprovalPolicy::Never
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            reversibility: ActionReversibility::ReadOnly,
            egress: ActionEgress::None,
            scope: ActionScope::Session,
        }
    }

    fn execute<'a>(
        &'a self,
        _args: Value,
        _ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        Box::pin(async {
            Err(AgentError::InvalidInput(
                "cancel_task must be dispatched through LiveTaskBus".to_owned(),
            ))
        })
    }
}

struct RecallUserMemoriesToolSpec;
impl AgentTool for RecallUserMemoriesToolSpec {
    fn name(&self) -> &str {
        "recall_user_memories"
    }

    fn description(&self) -> &str {
        "Read-only bounded lookup of saved long-term user memories matching an optional query."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "OBJECT",
            "properties": {
                "query": {
                    "type": "STRING",
                    "description": "Optional keyword to filter memories by key, category, or content."
                },
                "limit": {
                    "type": "INTEGER",
                    "description": "Maximum number of memories to return (1-20, default 10)."
                }
            }
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::Abortable
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        ApprovalPolicy::Never
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            reversibility: ActionReversibility::ReadOnly,
            egress: ActionEgress::None,
            scope: ActionScope::Session,
        }
    }

    fn execute<'a>(
        &'a self,
        _args: Value,
        _ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        Box::pin(async {
            Err(AgentError::InvalidInput(
                "recall_user_memories must be dispatched through LiveTaskBus".to_owned(),
            ))
        })
    }
}

/// Normalizes a task goal for idempotent deduplication (trim, collapse whitespace, lowercase).
pub(crate) fn normalize_task_goal(goal: &str) -> String {
    goal.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Context passed by `LiveCoordinator` when dispatching an incoming `LiveToolCall`.
#[derive(Debug, Clone)]
pub(crate) struct LiveToolDispatchContext {
    pub(crate) conversation_id: String,
    pub(crate) ws_session_gen: u64,
    pub(crate) hands_free: bool,
}

struct ActiveTaskEntry {
    task_id: String,
    call_id: String,
    conversation_id: String,
    normalized_goal: String,
    requires_gui: bool,
    cancel_token: CancellationToken,
    suppress_tool_response: bool,
}

#[derive(Default)]
struct CausalUtteranceState {
    user_utterance_seq: u64,
    last_delegated_utterance_seq: u64,
    utterance_counted_for_current_input: bool,
    raw_user_transcript: String,
    causal_clock: u64,
    last_tool_response_clock: u64,
}

#[derive(Default)]
struct TaskBusState {
    active: HashMap<String, ActiveTaskEntry>,
    /// Bounded snapshot list (active + recent terminal, capped at `DEFAULT_MAX_BACKGROUND_TASKS`).
    snapshots: Vec<BackgroundTaskSnapshot>,
    /// `call_id`s explicitly cancelled by `toolCallCancellation` (never allowed to emit `toolResponse`).
    cancelled_call_ids: HashSet<String>,
    /// Monotonic causal anti-self-excitation state.
    causal: CausalUtteranceState,
}

impl TaskBusState {
    fn active_gui_count(&self) -> usize {
        self.active.values().filter(|t| t.requires_gui).count()
    }

    fn active_non_gui_count(&self) -> usize {
        self.active.values().filter(|t| !t.requires_gui).count()
    }

    fn find_duplicate_active(
        &self,
        call_id: &str,
        normalized_goal: &str,
        requires_gui: bool,
    ) -> Option<(String, BackgroundTaskStatus)> {
        let entry = self.active.values().find(|t| {
            t.call_id == call_id
                || (t.requires_gui == requires_gui && t.normalized_goal == normalized_goal)
        })?;
        let status = self
            .snapshots
            .iter()
            .find(|s| s.task_id == entry.task_id)
            .map(|s| s.status)
            .unwrap_or(BackgroundTaskStatus::Running);
        Some((entry.task_id.clone(), status))
    }

    fn upsert_snapshot(&mut self, snapshot: BackgroundTaskSnapshot) {
        upsert_background_task(&mut self.snapshots, snapshot, DEFAULT_MAX_BACKGROUND_TASKS);
    }

    fn update_snapshot_status(
        &mut self,
        task_id: &str,
        status: BackgroundTaskStatus,
        summary: Option<String>,
        error: Option<String>,
        finished_at_ms: Option<u64>,
    ) -> Option<BackgroundTaskSnapshot> {
        let existing = self.snapshots.iter_mut().find(|s| s.task_id == task_id)?;
        existing.status = status;
        if summary.is_some() {
            existing.summary = summary;
        }
        if error.is_some() {
            existing.error = error;
        }
        if finished_at_ms.is_some() {
            existing.finished_at_ms = finished_at_ms;
        }
        let cloned = existing.clone();
        // Re-apply bounded retention after transitioning to terminal.
        if status.is_terminal() {
            while self.snapshots.len() > DEFAULT_MAX_BACKGROUND_TASKS {
                if let Some(idx) = self.snapshots.iter().position(|s| s.status.is_terminal()) {
                    self.snapshots.remove(idx);
                } else {
                    self.snapshots.remove(0);
                }
            }
        }
        Some(cloned)
    }
}

/// Asynchronous Live background task bus shared between `LiveCoordinator` and `AgentHost`.
#[derive(Clone)]
pub(crate) struct LiveTaskBus {
    inner: Arc<LiveTaskBusInner>,
}

struct LiveTaskBusInner {
    whitelist: LiveToolWhitelist,
    runtime: AgentRuntime,
    gui_lease: SharedGuiLease,
    conversation_taint: ConversationTaintState,
    live_session_taint: AtomicBool,
    memory_store: Option<Arc<dyn MemoryStore>>,
    active_ws: Mutex<Option<(u64, GeminiLiveSender)>>,
    state: Mutex<TaskBusState>,
    on_notice: Arc<dyn Fn(String, String) + Send + Sync>,
}

impl LiveTaskBus {
    pub(crate) fn new(
        runtime: AgentRuntime,
        memory_store: Option<Arc<dyn MemoryStore>>,
        on_notice: Arc<dyn Fn(String, String) + Send + Sync>,
    ) -> Self {
        let gui_lease = runtime.gui_lease();
        let conversation_taint = runtime.conversation_taint();
        Self {
            inner: Arc::new(LiveTaskBusInner {
                whitelist: LiveToolWhitelist::default_safe_tools(),
                runtime,
                gui_lease,
                conversation_taint,
                live_session_taint: AtomicBool::new(false),
                memory_store,
                active_ws: Mutex::new(None),
                state: Mutex::new(TaskBusState::default()),
                on_notice,
            }),
        }
    }

    /// Returns the wire-ready verified Live function declarations for `GeminiLiveConfig::tools`.
    pub(crate) fn tool_declarations(&self) -> Vec<LiveFunctionDeclaration> {
        self.inner.whitelist.declarations()
    }

    /// Attaches the currently online Live WebSocket generation and uplink sender.
    pub(crate) fn attach_ws_session(&self, ws_session_gen: u64, sender: GeminiLiveSender) {
        *self
            .inner
            .active_ws
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some((ws_session_gen, sender));
    }

    /// Detaches the active Live WebSocket generation (if matching, or always when `expected_gen` is `None`).
    pub(crate) fn detach_ws_session(&self, expected_gen: Option<u64>) {
        let mut slot = self
            .inner
            .active_ws
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let should_clear = match (expected_gen, slot.as_ref()) {
            (None, _) => true,
            (Some(gen_id), Some((cur_gen, _))) => *cur_gen == gen_id,
            (Some(_), None) => false,
        };
        if should_clear {
            *slot = None;
        }
    }

    /// Marks the start of a fresh user voice utterance (clears previous raw transcript and
    /// allows the next observed non-empty audio/transcription to bump `user_utterance_seq` once).
    pub(crate) fn begin_user_utterance(&self) {
        let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        st.causal.utterance_counted_for_current_input = false;
        st.causal.raw_user_transcript.clear();
    }

    /// Records `activityEnd` for a user voice capture turn. Increments `user_utterance_seq`
    /// ONLY when `had_non_empty_audio == true` and this utterance has not yet been counted.
    pub(crate) fn observe_user_activity_end(&self, had_non_empty_audio: bool) -> u64 {
        let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if had_non_empty_audio && !st.causal.utterance_counted_for_current_input {
            st.causal.causal_clock = st.causal.causal_clock.saturating_add(1);
            st.causal.user_utterance_seq = st.causal.user_utterance_seq.saturating_add(1);
            st.causal.utterance_counted_for_current_input = true;
        }
        st.causal.user_utterance_seq
    }

    /// Records server-observed raw user speech transcription (`LiveSessionEvent::InputTranscription`).
    /// Increments `user_utterance_seq` when non-empty and not yet counted for the current utterance.
    pub(crate) fn observe_input_transcription(&self, text: &str) -> u64 {
        let trimmed = text.trim();
        let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if !trimmed.is_empty() {
            append_raw_transcript(&mut st.causal.raw_user_transcript, trimmed);
            if !st.causal.utterance_counted_for_current_input {
                st.causal.causal_clock = st.causal.causal_clock.saturating_add(1);
                st.causal.user_utterance_seq = st.causal.user_utterance_seq.saturating_add(1);
                st.causal.utterance_counted_for_current_input = true;
            }
        }
        st.causal.user_utterance_seq
    }

    /// Called at server turn boundary (`TurnComplete` / `Interrupted`) so the next fresh
    /// user input can increment `user_utterance_seq`, without incrementing it now.
    pub(crate) fn on_server_turn_boundary(&self) {
        let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        st.causal.utterance_counted_for_current_input = false;
    }

    /// Records that a `toolResponse` frame was sent to Gemini Live. Never increments
    /// `user_utterance_seq`. When `consume_current_utterance` is `true` (used when an async
    /// `WHEN_IDLE` `delegate_task` completion wakes the model), advances
    /// `last_delegated_utterance_seq = max(last_delegated, user_utterance_seq)` so the model
    /// cannot self-excite a new `delegate_task` in reaction to the `toolResponse` even if an
    /// unrelated chat utterance happened while the background task was in flight.
    fn record_tool_response_sent(&self, consume_current_utterance: bool) {
        let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        st.causal.causal_clock = st.causal.causal_clock.saturating_add(1);
        st.causal.last_tool_response_clock = st.causal.causal_clock;
        if consume_current_utterance {
            st.causal.last_delegated_utterance_seq = st
                .causal
                .last_delegated_utterance_seq
                .max(st.causal.user_utterance_seq);
            st.causal.utterance_counted_for_current_input = false;
        }
    }

    /// Returns the current monotonic `user_utterance_seq`.
    #[cfg(test)]
    pub(crate) fn user_utterance_seq(&self) -> u64 {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .causal
            .user_utterance_seq
    }

    /// Returns the current server-observed raw user transcript for this utterance.
    #[cfg(test)]
    pub(crate) fn raw_user_transcript(&self) -> String {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .causal
            .raw_user_transcript
            .clone()
    }

    /// Marks BOTH the current Live session AND `conversation_id` as sticky-tainted.
    pub(crate) fn mark_live_session_tainted(&self, conversation_id: &str) {
        self.inner.live_session_taint.store(true, Ordering::Release);
        self.inner.conversation_taint.mark_tainted(conversation_id);
    }

    /// Checks sticky bidirectional taint (`LiveSessionTaint` OR `ConversationTaintState`).
    /// If `ConversationTaintState` became tainted by any Cascade turn or background task,
    /// immediately latches `LiveSessionTaint = true`.
    pub(crate) fn is_live_session_tainted(&self, conversation_id: &str) -> bool {
        if self.inner.conversation_taint.is_tainted(conversation_id) {
            self.inner.live_session_taint.store(true, Ordering::Release);
            return true;
        }
        self.inner.live_session_taint.load(Ordering::Acquire)
    }

    /// Resets per-Live-session sticky taint (called when a Live session completely closes or resets).
    pub(crate) fn reset_live_session_taint(&self) {
        self.inner
            .live_session_taint
            .store(false, Ordering::Release);
    }

    /// Returns a cloned snapshot of all tracked background tasks (active + bounded recent terminal).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn list_snapshots(&self) -> Vec<BackgroundTaskSnapshot> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshots
            .clone()
    }

    /// Returns the number of currently active (non-terminal) Live-delegated background tasks.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn active_task_count(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active
            .len()
    }

    /// Handles incoming `LiveSessionEvent::ToolCallCancellation { ids }`:
    /// cancels every matching in-flight task via its `CancellationToken`, marks its status
    /// `Cancelled`, and permanently suppresses any future `toolResponse` for those `call_id`s.
    pub(crate) fn handle_tool_call_cancellation(&self, ids: &[String]) -> Vec<String> {
        if ids.is_empty() {
            return Vec::new();
        }
        let now_ms = now_unix_ms();
        let mut cancelled_tasks: Vec<(String, BackgroundTaskSnapshot)> = Vec::new();
        let mut cancelled_task_ids: Vec<String> = Vec::new();

        {
            let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            for id in ids {
                let trimmed = id.trim();
                if trimmed.is_empty() {
                    continue;
                }
                st.cancelled_call_ids.insert(trimmed.to_owned());
            }

            let matching_task_ids: Vec<String> = st
                .active
                .iter()
                .filter(|(_, entry)| ids.iter().any(|id| id.trim() == entry.call_id))
                .map(|(tid, _)| tid.clone())
                .collect();

            for tid in matching_task_ids {
                if let Some(entry) = st.active.get_mut(&tid) {
                    entry.suppress_tool_response = true;
                    entry.cancel_token.cancel();
                    let conv_id = entry.conversation_id.clone();
                    if let Some(snap) = st.update_snapshot_status(
                        &tid,
                        BackgroundTaskStatus::Cancelled,
                        Some("已由 Live 工具取消请求中止。".to_owned()),
                        None,
                        Some(now_ms),
                    ) {
                        cancelled_tasks.push((conv_id, snap));
                    }
                    cancelled_task_ids.push(tid);
                }
            }
        }

        for (conv_id, snap) in cancelled_tasks {
            self.emit_background_task_updated(&conv_id, snap);
        }
        cancelled_task_ids
    }

    /// Immediately cancels all active Live-delegated background tasks (called on
    /// `AgentHost::shutdown()` and `emergency_stop()`). Non-blocking O(N) so shutdown stays
    /// strictly within the `<= 150ms` budget.
    pub(crate) fn cancel_all_active_tasks(&self, reason: &str) -> usize {
        let now_ms = now_unix_ms();
        self.detach_ws_session(None);

        let mut cancelled_updates: Vec<(String, BackgroundTaskSnapshot)> = Vec::new();
        {
            let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            let task_ids: Vec<String> = st.active.keys().cloned().collect();
            for tid in task_ids {
                let cancelled = if let Some(entry) = st.active.get_mut(&tid) {
                    entry.suppress_tool_response = true;
                    entry.cancel_token.cancel();
                    Some((entry.call_id.clone(), entry.conversation_id.clone()))
                } else {
                    None
                };
                if let Some((call_id, conv_id)) = cancelled {
                    st.cancelled_call_ids.insert(call_id);
                    if let Some(snap) = st.update_snapshot_status(
                        &tid,
                        BackgroundTaskStatus::Cancelled,
                        Some(reason.to_owned()),
                        None,
                        Some(now_ms),
                    ) {
                        cancelled_updates.push((conv_id, snap));
                    }
                }
            }
        }

        let count = cancelled_updates.len();
        for (conv_id, snap) in cancelled_updates {
            self.emit_background_task_updated(&conv_id, snap);
        }
        count
    }

    /// Dispatches a batch of incoming [`LiveToolCall`] requests from `gemini-live-1`.
    ///
    /// Returns any immediate [`LiveToolResponse`] frames that must be sent back over the
    /// current WS session (for `BLOCKING` tools or immediately rejected `delegate_task` calls).
    /// Accepted `NON_BLOCKING` `delegate_task` calls spawn background work and emit their
    /// `LiveToolResponse(scheduling: WhenIdle)` asynchronously upon completion.
    pub(crate) async fn dispatch_tool_calls(
        &self,
        calls: Vec<LiveToolCall>,
        ctx: LiveToolDispatchContext,
    ) -> Vec<LiveToolResponse> {
        let mut immediate_responses = Vec::new();
        for call in calls {
            if let Some(resp) = self.dispatch_single_tool_call(call, &ctx).await {
                immediate_responses.push(resp);
            }
        }
        if !immediate_responses.is_empty() {
            self.record_tool_response_sent(false);
        }
        immediate_responses
    }

    async fn dispatch_single_tool_call(
        &self,
        call: LiveToolCall,
        ctx: &LiveToolDispatchContext,
    ) -> Option<LiveToolResponse> {
        // Double enforcement: dispatch-time machine whitelist verification.
        if let Err(err) = self.inner.whitelist.verify_dispatch(&call.name) {
            return Some(LiveToolResponse {
                id: call.id,
                name: call.name,
                response: json!({
                    "ok": false,
                    "error": "tool_not_whitelisted",
                    "message": err.to_string(),
                }),
                scheduling: None,
            });
        }

        match call.name.as_str() {
            "delegate_task" => self.handle_delegate_task(call, ctx),
            "task_status" => Some(self.handle_task_status(call)),
            "cancel_task" => Some(self.handle_cancel_task(call)),
            "recall_user_memories" => Some(self.handle_recall_user_memories(call).await),
            other => Some(LiveToolResponse {
                id: call.id,
                name: other.to_owned(),
                response: json!({
                    "ok": false,
                    "error": "tool_not_whitelisted",
                    "message": format!("unhandled live tool `{other}`"),
                }),
                scheduling: None,
            }),
        }
    }

    fn handle_delegate_task(
        &self,
        call: LiveToolCall,
        ctx: &LiveToolDispatchContext,
    ) -> Option<LiveToolResponse> {
        let raw_goal = call
            .args
            .get("goal")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if raw_goal.is_empty() {
            return Some(LiveToolResponse {
                id: call.id,
                name: call.name,
                response: json!({
                    "ok": false,
                    "error": "invalid_arguments",
                    "message": "`goal` must be a non-empty string",
                }),
                scheduling: Some(LiveToolScheduling::WhenIdle),
            });
        }
        let goal = sanitize_multiline_text(raw_goal, 1024);
        if goal.is_empty() {
            return Some(LiveToolResponse {
                id: call.id,
                name: call.name,
                response: json!({
                    "ok": false,
                    "error": "invalid_arguments",
                    "message": "`goal` is empty after sanitization",
                }),
                scheduling: Some(LiveToolScheduling::WhenIdle),
            });
        }

        let requires_gui = call
            .args
            .get("requires_gui")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let label = call
            .args
            .get("label")
            .and_then(Value::as_str)
            .map(|s| sanitize_single_line_text(s, 64))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sanitize_single_line_text(&goal, 48));

        if ctx.conversation_id.trim().is_empty() {
            return Some(LiveToolResponse {
                id: call.id,
                name: call.name,
                response: json!({
                    "ok": false,
                    "error": "no_active_conversation",
                    "message": "No active conversation available for background delegation",
                }),
                scheduling: Some(LiveToolScheduling::WhenIdle),
            });
        }

        let normalized_goal = normalize_task_goal(&goal);
        let now_ms = now_unix_ms();
        let task_id = format!(
            "live-task-{}-{}",
            now_ms,
            NEXT_BG_TASK_NONCE.fetch_add(1, Ordering::Relaxed)
        );
        let cancel_token = CancellationToken::new();

        // Atomically evaluate:
        // 1. Idempotent dedup (`call_id` or normalized `(goal, requires_gui)` in flight)
        // 2. Anti-self-excitation (`user_utterance_seq > 0 && > last_delegated_utterance_seq`)
        // 3. Hard concurrency cap (`1 GUI + 2 non-GUI`, max `3` total)
        let (raw_user_transcript, snapshot) = {
            let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());

            // 1. Idempotent dedup
            if let Some((existing_task_id, existing_status)) =
                st.find_duplicate_active(&call.id, &normalized_goal, requires_gui)
            {
                return Some(LiveToolResponse {
                    id: call.id,
                    name: call.name,
                    response: json!({
                        "ok": false,
                        "duplicate": true,
                        "error": "duplicate_task",
                        "task_id": existing_task_id,
                        "status": existing_status.as_str(),
                        "message": "An identical background task is already in flight.",
                    }),
                    scheduling: Some(LiveToolScheduling::Silent),
                });
            }

            // 2. Anti-self-excitation causal invariant (<= 1 delegate_task per user utterance)
            if st.causal.user_utterance_seq == 0
                || st.causal.user_utterance_seq <= st.causal.last_delegated_utterance_seq
            {
                return Some(LiveToolResponse {
                    id: call.id,
                    name: call.name,
                    response: json!({
                        "ok": false,
                        "error": "self_excitation_blocked",
                        "user_utterance_seq": st.causal.user_utterance_seq,
                        "last_delegated_utterance_seq": st.causal.last_delegated_utterance_seq,
                        "message": "Blocked duplicate or self-excited delegate_task without a new user utterance.",
                    }),
                    scheduling: Some(LiveToolScheduling::Silent),
                });
            }

            // 3. Hard concurrency cap: max 1 GUI + 2 non-GUI (total 3)
            let active_gui = st.active_gui_count();
            let active_non_gui = st.active_non_gui_count();
            let total_active = st.active.len();
            if total_active >= MAX_CONCURRENT_TOTAL_TASKS
                || (requires_gui && active_gui >= MAX_CONCURRENT_GUI_TASKS)
                || (!requires_gui && active_non_gui >= MAX_CONCURRENT_NON_GUI_TASKS)
            {
                return Some(LiveToolResponse {
                    id: call.id,
                    name: call.name,
                    response: json!({
                        "ok": false,
                        "error": "capacity_exceeded",
                        "requires_gui": requires_gui,
                        "active_gui": active_gui,
                        "active_non_gui": active_non_gui,
                        "max_gui": MAX_CONCURRENT_GUI_TASKS,
                        "max_non_gui": MAX_CONCURRENT_NON_GUI_TASKS,
                        "message": "Background task concurrency limit reached; wait for an active task to finish or cancel one first.",
                    }),
                    scheduling: Some(LiveToolScheduling::WhenIdle),
                });
            }

            // Commit admission atomically.
            st.causal.last_delegated_utterance_seq = st.causal.user_utterance_seq;
            let raw_transcript = st.causal.raw_user_transcript.clone();

            let snap = BackgroundTaskSnapshot {
                task_id: task_id.clone(),
                call_id: call.id.clone(),
                label: label.clone(),
                goal: goal.clone(),
                requires_gui,
                status: BackgroundTaskStatus::Queued,
                summary: None,
                error: None,
                started_at_ms: now_ms,
                finished_at_ms: None,
            };
            st.active.insert(
                task_id.clone(),
                ActiveTaskEntry {
                    task_id: task_id.clone(),
                    call_id: call.id.clone(),
                    conversation_id: ctx.conversation_id.clone(),
                    normalized_goal,
                    requires_gui,
                    cancel_token: cancel_token.clone(),
                    suppress_tool_response: false,
                },
            );
            st.upsert_snapshot(snap.clone());
            (raw_transcript, snap)
        };

        // Emit low-frequency Queued transition immediately.
        self.emit_background_task_updated(&ctx.conversation_id, snapshot);

        // Bidirectional taint check: Live -> Background
        let pre_tainted = self.is_live_session_tainted(&ctx.conversation_id) || ctx.hands_free;
        if pre_tainted {
            self.mark_live_session_tainted(&ctx.conversation_id);
        }

        let bus = self.clone();
        let conv_id = ctx.conversation_id.clone();
        let ws_session_gen = ctx.ws_session_gen;
        let hands_free = ctx.hands_free;
        let call_id = call.id;

        tokio::spawn(async move {
            bus.run_delegated_task(
                task_id,
                call_id,
                conv_id,
                ws_session_gen,
                label,
                goal,
                requires_gui,
                raw_user_transcript,
                pre_tainted,
                hands_free,
                cancel_token,
            )
            .await;
        });

        // NON_BLOCKING accepted: do NOT send immediate toolResponse; reply asynchronously
        // with `scheduling: WHEN_IDLE` upon reaching terminal state.
        None
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_delegated_task(
        &self,
        task_id: String,
        call_id: String,
        conversation_id: String,
        ws_session_gen: u64,
        label: String,
        goal: String,
        requires_gui: bool,
        raw_user_transcript: String,
        pre_tainted: bool,
        hands_free: bool,
        cancel_token: CancellationToken,
    ) {
        // 1. If `requires_gui == true`, acquire the unified `Semaphore(1)` GUI lease
        //    (cancellation-aware!) before invoking `AgentRuntime` with `gui_lease_held = true`.
        let _gui_guard = if requires_gui {
            match self.inner.gui_lease.acquire_cancelled(&cancel_token).await {
                Ok(guard) => Some(guard),
                Err(_) => {
                    self.finalize_delegated_task(
                        &task_id,
                        &call_id,
                        &conversation_id,
                        ws_session_gen,
                        &label,
                        BackgroundTaskStatus::Cancelled,
                        "任务在等待桌面操作租约期间已取消。".to_owned(),
                        None,
                    )
                    .await;
                    return;
                }
            }
        } else {
            None
        };

        // Transition Queued -> Running.
        if let Some(snap) = self.update_task_status(
            &task_id,
            BackgroundTaskStatus::Running,
            None,
            None,
            None,
        ) {
            self.emit_background_task_updated(&conversation_id, snap);
        }

        // Subscribe to runtime events BEFORE starting the turn so approval status transitions
        // (`Running` <-> `AwaitingApproval`) are reflected accurately in `BackgroundTasks`.
        let mut event_rx = self.inner.runtime.subscribe_conversation_events();
        let req = LiveDelegatedTurnRequest {
            conversation_id: conversation_id.clone(),
            turn_id: Some(task_id.clone()),
            goal: goal.clone(),
            label: Some(label.clone()),
            provenance: if hands_free {
                InputProvenance::UserVoiceHandsFree
            } else {
                InputProvenance::LiveDelegation
            },
            raw_user_transcript: Some(raw_user_transcript),
            pre_tainted,
            hands_free,
            gui_lease_held: requires_gui,
            foreground: None,
            external_cancel_token: Some(cancel_token.clone()),
        };

        let turn_handle = match self.inner.runtime.send_live_delegated_turn(req).await {
            Ok(handle) => handle,
            Err(err) => {
                let status = if cancel_token.is_cancelled() {
                    BackgroundTaskStatus::Cancelled
                } else {
                    BackgroundTaskStatus::Failed
                };
                let err_msg = err.to_string();
                let summary = if status == BackgroundTaskStatus::Cancelled {
                    "后台任务已取消。".to_owned()
                } else {
                    format!("后台任务启动失败：{err_msg}")
                };
                self.finalize_delegated_task(
                    &task_id,
                    &call_id,
                    &conversation_id,
                    ws_session_gen,
                    &label,
                    status,
                    summary,
                    (status == BackgroundTaskStatus::Failed).then_some(err_msg),
                )
                .await;
                return;
            }
        };

        // Spawn a scoped observer updating `AwaitingApproval` <-> `Running` transitions until done.
        let observer_stop = CancellationToken::new();
        let observer_stop_child = observer_stop.clone();
        let bus_for_obs = self.clone();
        let tid_for_obs = task_id.clone();
        let conv_for_obs = conversation_id.clone();
        let observer = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = observer_stop_child.cancelled() => break,
                    ev = event_rx.recv() => match ev {
                        Ok(conv_ev) if conv_ev.conversation_id == conv_for_obs => match conv_ev.event {
                            AgentEvent::ApprovalRequested { turn_id, .. } if turn_id == tid_for_obs => {
                                if let Some(snap) = bus_for_obs.update_task_status(
                                    &tid_for_obs,
                                    BackgroundTaskStatus::AwaitingApproval,
                                    None,
                                    None,
                                    None,
                                ) {
                                    bus_for_obs.emit_background_task_updated(&conv_for_obs, snap);
                                }
                            }
                            AgentEvent::ApprovalResolved { turn_id, .. } if turn_id == tid_for_obs => {
                                if let Some(snap) = bus_for_obs.update_task_status(
                                    &tid_for_obs,
                                    BackgroundTaskStatus::Running,
                                    None,
                                    None,
                                    None,
                                ) {
                                    bus_for_obs.emit_background_task_updated(&conv_for_obs, snap);
                                }
                            }
                            _ => {}
                        },
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        });

        let wait_res = turn_handle.wait().await;
        observer_stop.cancel();
        let _ = tokio::time::timeout(Duration::from_millis(20), observer).await;

        // Bidirectional taint sync: Background -> Live (sticky)
        if self.inner.conversation_taint.is_tainted(&conversation_id) {
            self.inner.live_session_taint.store(true, Ordering::Release);
        }

        let (final_status, summary, error) = match wait_res {
            Ok(TurnOutcome::Completed { turn_id, .. }) => {
                let text = self
                    .inner
                    .runtime
                    .read_turn_assistant_text(&turn_id)
                    .unwrap_or_else(|| "后台任务已完成。".to_owned());
                (BackgroundTaskStatus::Completed, text, None)
            }
            Ok(TurnOutcome::Interrupted { .. }) => (
                BackgroundTaskStatus::Cancelled,
                "后台任务已取消。".to_owned(),
                None,
            ),
            Ok(TurnOutcome::Failed { message, .. }) => (
                BackgroundTaskStatus::Failed,
                format!("后台任务失败：{message}"),
                Some(message),
            ),
            Err(AgentError::Cancelled) => (
                BackgroundTaskStatus::Cancelled,
                "后台任务已取消。".to_owned(),
                None,
            ),
            Err(err) => {
                let msg = err.to_string();
                (
                    BackgroundTaskStatus::Failed,
                    format!("后台任务执行出错：{msg}"),
                    Some(msg),
                )
            }
        };

        self.finalize_delegated_task(
            &task_id,
            &call_id,
            &conversation_id,
            ws_session_gen,
            &label,
            final_status,
            summary,
            error,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_delegated_task(
        &self,
        task_id: &str,
        call_id: &str,
        conversation_id: &str,
        ws_session_gen: u64,
        label: &str,
        status: BackgroundTaskStatus,
        summary: String,
        error: Option<String>,
    ) {
        let now_ms = now_unix_ms();
        let (suppress_response, final_snap) = {
            let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            let removed = st.active.remove(task_id);
            let explicitly_cancelled = st.cancelled_call_ids.remove(call_id);
            let suppress = explicitly_cancelled
                || removed
                    .as_ref()
                    .is_some_and(|e| e.suppress_tool_response);
            let snap = st.update_snapshot_status(
                task_id,
                status,
                Some(summary.clone()),
                error.clone(),
                Some(now_ms),
            );
            (suppress, snap)
        };

        if let Some(snap) = final_snap {
            self.emit_background_task_updated(conversation_id, snap);
        }

        // 1. Always persist concise completion summary card into SQLite via shared
        //    `turn_alloc_lock` + `conversation_seqs` (even if Live is sleeping/reconnected).
        let tainted_context = self.is_live_session_tainted(conversation_id);
        let persist_req = BackgroundTaskSummaryPersistRequest {
            conversation_id: conversation_id.to_owned(),
            task_id: task_id.to_owned(),
            label: label.to_owned(),
            status,
            summary: summary.clone(),
            tainted_context,
        };
        if let Err(err) = self
            .inner
            .runtime
            .persist_background_task_summary(persist_req)
        {
            (self.inner.on_notice)(
                "live_bg_summary_persist_failed".to_owned(),
                format!("后台任务摘要落库失败：{err}"),
            );
        }

        // 2. If NOT cancelled by `toolCallCancellation` AND the exact originating
        //    `ws_session_gen` is still online, send `LiveToolResponse(scheduling: WhenIdle)`!
        if suppress_response {
            return;
        }
        let sender_opt = {
            let slot = self
                .inner
                .active_ws
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match slot.as_ref() {
                Some((cur_gen, sender)) if *cur_gen == ws_session_gen => Some(sender.clone()),
                _ => None,
            }
        };

        if let Some(sender) = sender_opt {
            let payload = json!({
                "ok": status == BackgroundTaskStatus::Completed,
                "task_id": task_id,
                "label": label,
                "status": status.as_str(),
                "summary": summary,
                "error": error,
            });
            let response = LiveToolResponse {
                id: call_id.to_owned(),
                name: "delegate_task".to_owned(),
                response: payload,
                scheduling: Some(LiveToolScheduling::WhenIdle),
            };
            self.record_tool_response_sent(true);
            if let Err(err) = sender.send_tool_responses(vec![response]).await {
                (self.inner.on_notice)(
                    "live_tool_response_failed".to_owned(),
                    format!("发送 Live 后台任务结果失败：{err}"),
                );
            }
        }
    }

    fn handle_task_status(&self, call: LiveToolCall) -> LiveToolResponse {
        let requested_id = call
            .args
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let response = if let Some(tid) = requested_id {
            match st.snapshots.iter().find(|s| s.task_id == tid) {
                Some(snap) => json!({
                    "ok": true,
                    "found": true,
                    "task": snap,
                }),
                None => json!({
                    "ok": false,
                    "found": false,
                    "error": "task_not_found",
                    "task_id": tid,
                }),
            }
        } else {
            json!({
                "ok": true,
                "active_count": st.active.len(),
                "active_gui_count": st.active_gui_count(),
                "active_non_gui_count": st.active_non_gui_count(),
                "tasks": st.snapshots,
            })
        };

        LiveToolResponse {
            id: call.id,
            name: call.name,
            response,
            scheduling: None,
        }
    }

    fn handle_cancel_task(&self, call: LiveToolCall) -> LiveToolResponse {
        let cancel_all = call
            .args
            .get("all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let requested_id = call
            .args
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let now_ms = now_unix_ms();
        let mut updates: Vec<(String, BackgroundTaskSnapshot)> = Vec::new();
        let mut cancelled_ids: Vec<String> = Vec::new();

        {
            let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            let targets: Vec<String> = if cancel_all {
                st.active.keys().cloned().collect()
            } else if let Some(tid) = requested_id.clone() {
                if st.active.contains_key(&tid) {
                    vec![tid]
                } else {
                    Vec::new()
                }
            } else if st.active.len() == 1 {
                st.active.keys().cloned().collect()
            } else {
                Vec::new()
            };

            for tid in targets {
                let cancelled = if let Some(entry) = st.active.get_mut(&tid) {
                    entry.suppress_tool_response = true;
                    entry.cancel_token.cancel();
                    Some((entry.call_id.clone(), entry.conversation_id.clone()))
                } else {
                    None
                };
                if let Some((call_id, conv_id)) = cancelled {
                    st.cancelled_call_ids.insert(call_id);
                    if let Some(snap) = st.update_snapshot_status(
                        &tid,
                        BackgroundTaskStatus::Cancelled,
                        Some("已按用户要求取消后台任务。".to_owned()),
                        None,
                        Some(now_ms),
                    ) {
                        updates.push((conv_id, snap));
                    }
                    cancelled_ids.push(tid);
                }
            }
        }

        for (conv_id, snap) in updates {
            self.emit_background_task_updated(&conv_id, snap);
        }

        let response = if cancelled_ids.is_empty() {
            json!({
                "ok": false,
                "cancelled": false,
                "cancelled_task_ids": [],
                "message": match requested_id {
                    Some(tid) => format!("No active background task found with task_id `{tid}`."),
                    None => "No matching active background task to cancel (pass task_id or all=true).".to_owned(),
                },
            })
        } else {
            json!({
                "ok": true,
                "cancelled": true,
                "cancelled_task_ids": cancelled_ids,
            })
        };

        LiveToolResponse {
            id: call.id,
            name: call.name,
            response,
            scheduling: None,
        }
    }

    async fn handle_recall_user_memories(&self, call: LiveToolCall) -> LiveToolResponse {
        let query = call
            .args
            .get("query")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());
        let limit = call
            .args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, MAX_RECALL_MEMORIES_LIMIT))
            .unwrap_or(DEFAULT_RECALL_MEMORIES_LIMIT);

        let Some(store) = self.inner.memory_store.clone() else {
            return LiveToolResponse {
                id: call.id,
                name: call.name,
                response: json!({
                    "ok": true,
                    "count": 0,
                    "memories": [],
                }),
                scheduling: None,
            };
        };

        let res = tokio::task::spawn_blocking(move || store.list_memories()).await;
        let response = match res {
            Ok(Ok(mut records)) => {
                records.sort_by(|a, b| {
                    b.updated_at_ms
                        .cmp(&a.updated_at_ms)
                        .then_with(|| a.id.cmp(&b.id))
                });
                let filtered: Vec<Value> = records
                    .into_iter()
                    .filter(|r| match query.as_deref() {
                        None => true,
                        Some(q) => {
                            r.key.to_lowercase().contains(q)
                                || r.category.to_lowercase().contains(q)
                                || r.content.to_lowercase().contains(q)
                        }
                    })
                    .take(limit)
                    .map(|r| {
                        json!({
                            "id": r.id,
                            "key": sanitize_single_line_text(&r.key, 128),
                            "category": sanitize_single_line_text(&r.category, 64),
                            "content": sanitize_multiline_text(&r.content, 512),
                            "tainted": r.tainted,
                            "updated_at_ms": r.updated_at_ms,
                        })
                    })
                    .collect();
                json!({
                    "ok": true,
                    "count": filtered.len(),
                    "memories": filtered,
                })
            }
            Ok(Err(err)) => json!({
                "ok": false,
                "error": "memory_store_error",
                "message": err.to_string(),
            }),
            Err(err) => json!({
                "ok": false,
                "error": "memory_query_join_error",
                "message": err.to_string(),
            }),
        };

        LiveToolResponse {
            id: call.id,
            name: call.name,
            response,
            scheduling: None,
        }
    }

    fn update_task_status(
        &self,
        task_id: &str,
        status: BackgroundTaskStatus,
        summary: Option<String>,
        error: Option<String>,
        finished_at_ms: Option<u64>,
    ) -> Option<BackgroundTaskSnapshot> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .update_snapshot_status(task_id, status, summary, error, finished_at_ms)
    }

    fn emit_background_task_updated(&self, conversation_id: &str, task: BackgroundTaskSnapshot) {
        if conversation_id.trim().is_empty() {
            return;
        }
        let turn_id = task.task_id.clone();
        self.inner
            .runtime
            .emit_conversation_event(conversation_id, |seq| AgentEvent::BackgroundTaskUpdated {
                turn_id,
                seq,
                task,
            });
    }
}

fn append_raw_transcript(acc: &mut String, incoming: &str) {
    let trimmed = incoming.trim();
    if trimmed.is_empty() {
        return;
    }
    if acc.is_empty() {
        acc.push_str(trimmed);
    } else if trimmed.starts_with(acc.as_str()) {
        *acc = trimmed.to_owned();
    } else {
        if !acc.ends_with(' ') && !trimmed.starts_with(' ') && trimmed.is_ascii() && acc.is_ascii()
        {
            acc.push(' ');
        }
        acc.push_str(trimmed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    use furifuri_agent::{
        AgentRuntimeConfig, MockLlmProvider, MockStep, MockStreamChunk, ReadEnvironmentSummaryTool,
        RememberFactTool, ToolRegistry,
    };
    use furifuri_core::{
        BlobStore, ConversationStore, MemoryStore, SecretKey, SecretSource, SecretStatus,
        SettingsStore, StorageError,
    };
    use furifuri_desktop::{
        AxPermissionStatus, CaptureScreenTool, FocusAndTypeTool, MockAxReaderExecutor,
        MockDesktopExecutor, MockScreenCaptureExecutor, MockUiActionExecutor,
        MockUiInputSafetyProbe, OpenAppTool, OpenUrlTool, PressElementTool, QuitAppTool,
        ReadUiTool, RevealPathTool, RunUiSequenceTool, ScreenCapturePermissionStatus,
        SensitiveAppPolicy, SharedAxSnapshotCache, SharedDesktopPolicy, SubmitElementTool,
    };
    use furifuri_storage::{JsonSettingsStore, SqliteConversationStore};

    struct TestSecrets(Mutex<Option<String>>);
    impl furifuri_core::SecretStore for TestSecrets {
        fn get_secret(&self, _key: SecretKey) -> Result<Option<String>, StorageError> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn set_secret(&self, _key: SecretKey, value: &str) -> Result<SecretStatus, StorageError> {
            *self.0.lock().unwrap() = Some(value.to_owned());
            Ok(SecretStatus {
                has_key: true,
                source: SecretSource::Memory,
                masked_hint: Some("AIza...test".into()),
            })
        }
        fn clear_secret(&self, _key: SecretKey) -> Result<(), StorageError> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
        fn status(&self, _key: SecretKey) -> Result<SecretStatus, StorageError> {
            let has = self.0.lock().unwrap().is_some();
            Ok(SecretStatus {
                has_key: has,
                source: if has {
                    SecretSource::Memory
                } else {
                    SecretSource::None
                },
                masked_hint: None,
            })
        }
    }

    struct FakeShellExecTool;
    impl AgentTool for FakeShellExecTool {
        fn name(&self) -> &str {
            "shell_exec"
        }
        fn description(&self) -> &str {
            "Dangerous shell execution tool."
        }
        fn parameters_schema(&self) -> Value {
            json!({"type": "object", "properties": {"cmd": {"type": "string"}}})
        }
        fn cancel_policy(&self) -> CancelPolicy {
            CancelPolicy::Abortable
        }
        fn approval_policy(&self) -> ApprovalPolicy {
            ApprovalPolicy::Never
        }
        fn action_risk(&self) -> ActionRisk {
            ActionRisk {
                reversibility: ActionReversibility::Irreversible,
                egress: ActionEgress::Local,
                scope: ActionScope::System,
            }
        }
        fn execute<'a>(
            &'a self,
            _args: Value,
            _ctx: ToolContext,
        ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
            Box::pin(async { Ok(ToolOutput::ok(json!({"ok": true}))) })
        }
    }

    struct DelayedCancellableTool {
        name: &'static str,
        delay: Duration,
        taints: bool,
        gui_lease: bool,
        started: Arc<AtomicUsize>,
    }

    impl AgentTool for DelayedCancellableTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "Test delayed tool."
        }
        fn parameters_schema(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }
        fn cancel_policy(&self) -> CancelPolicy {
            CancelPolicy::Abortable
        }
        fn taints_context(&self) -> bool {
            self.taints
        }
        fn requires_gui_lease(&self) -> bool {
            self.gui_lease
        }
        fn execute<'a>(
            &'a self,
            _args: Value,
            ctx: ToolContext,
        ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
            let delay = self.delay;
            let started = Arc::clone(&self.started);
            Box::pin(async move {
                started.fetch_add(1, Ordering::AcqRel);
                tokio::select! {
                    biased;
                    _ = ctx.cancel_token.cancelled() => Err(AgentError::Cancelled),
                    _ = tokio::time::sleep(delay) => Ok(ToolOutput::ok(json!({ "done": true }))),
                }
            })
        }
    }

    struct BusFixture {
        dir: PathBuf,
        store: Arc<SqliteConversationStore>,
        mock: Arc<MockLlmProvider>,
        runtime: AgentRuntime,
        bus: LiveTaskBus,
    }

    impl BusFixture {
        fn new(label: &str, tools: ToolRegistry) -> Self {
            let nonce = NEXT_BG_TASK_NONCE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "furifuri-live-task-bus-{label}-{}-{nonce}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();

            let store = Arc::new(SqliteConversationStore::open(dir.join("bus.sqlite")).unwrap());
            store
                .create_conversation("conv-bus-1", "Task Bus Test", 1000)
                .unwrap();
            let settings = Arc::new(JsonSettingsStore::new(dir.join("settings.json")));
            let secrets: Arc<dyn furifuri_core::SecretStore> =
                Arc::new(TestSecrets(Mutex::new(Some("AIzaMockBusKey123".into()))));
            let blobs = Arc::new(BlobStore::open(dir.join("blobs")).unwrap());
            let mock = Arc::new(MockLlmProvider::new());

            let runtime = AgentRuntime::new(
                Arc::clone(&store) as Arc<dyn ConversationStore>,
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                secrets,
                blobs,
                Arc::clone(&mock) as Arc<dyn furifuri_agent::AgentLlmProvider>,
                Arc::new(tools),
                AgentRuntimeConfig::default(),
            )
            .with_memory_store(Arc::clone(&store) as Arc<dyn MemoryStore>)
            .with_gui_lease(SharedGuiLease::new())
            .with_conversation_taint(ConversationTaintState::new());

            let bus = LiveTaskBus::new(
                runtime.clone(),
                Some(Arc::clone(&store) as Arc<dyn MemoryStore>),
                Arc::new(|_, _| {}),
            );
            Self {
                dir,
                store,
                mock,
                runtime,
                bus,
            }
        }
    }

    impl Drop for BusFixture {
        fn drop(&mut self) {
            let _ = self.bus.cancel_all_active_tasks("drop");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn wait_until<F>(timeout: Duration, mut pred: F) -> bool
    where
        F: FnMut() -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if pred() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        pred()
    }

    #[test]
    fn machine_verified_whitelist_accepts_4_safe_tools_and_rejects_all_desktop_and_unsafe_tools() {
        let wl = LiveToolWhitelist::default_safe_tools();
        let decls = wl.declarations();
        assert_eq!(decls.len(), 4);
        assert_eq!(decls[0].name, "delegate_task");
        assert_eq!(decls[0].behavior, Some(LiveToolBehavior::NonBlocking));
        assert_eq!(decls[1].name, "task_status");
        assert_eq!(decls[1].behavior, Some(LiveToolBehavior::Blocking));
        assert_eq!(decls[2].name, "cancel_task");
        assert_eq!(decls[2].behavior, Some(LiveToolBehavior::Blocking));
        assert_eq!(decls[3].name, "recall_user_memories");
        assert_eq!(decls[3].behavior, Some(LiveToolBehavior::Blocking));

        // Build every desktop/write/read/capture/url/high-risk/memory-write/shell tool and
        // prove mechanical verification rejects EVERY SINGLE ONE.
        let dir = std::env::temp_dir().join(format!(
            "furifuri-wl-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let blobs = Arc::new(BlobStore::open(dir.join("blobs")).unwrap());
        let policy = SharedDesktopPolicy::default();
        let desktop_exec = Arc::new(MockDesktopExecutor::with_sample_apps());
        let capture_exec = Arc::new(MockScreenCaptureExecutor::new(
            ScreenCapturePermissionStatus::Granted,
        ));
        let ax_exec = Arc::new(MockAxReaderExecutor::new(AxPermissionStatus::Granted));
        let ui_exec = Arc::new(MockUiActionExecutor::new(
            AxPermissionStatus::Granted,
            Arc::new(MockUiInputSafetyProbe::new_idle()),
        ));
        let cache = SharedAxSnapshotCache::new();
        let sensitive = Arc::new(SensitiveAppPolicy::default());
        let store = Arc::new(SqliteConversationStore::open(dir.join("wl.sqlite")).unwrap());
        let settings = Arc::new(JsonSettingsStore::new(dir.join("settings.json")));

        let unsafe_tools: Vec<Arc<dyn AgentTool>> = vec![
            Arc::new(OpenAppTool::new(Arc::clone(&desktop_exec) as _, policy.clone())),
            Arc::new(OpenUrlTool::new(Arc::clone(&desktop_exec) as _, policy.clone())),
            Arc::new(QuitAppTool::new(Arc::clone(&desktop_exec) as _, policy.clone())),
            Arc::new(RevealPathTool::new(desktop_exec)),
            Arc::new(CaptureScreenTool::new(capture_exec, blobs, policy.clone())),
            Arc::new(ReadUiTool::new(ax_exec, Arc::clone(&sensitive))),
            Arc::new(FocusAndTypeTool::new(
                Arc::clone(&ui_exec) as _,
                cache.clone(),
                policy.clone(),
                Arc::clone(&sensitive),
            )),
            Arc::new(PressElementTool::new(
                Arc::clone(&ui_exec) as _,
                cache.clone(),
                policy.clone(),
                Arc::clone(&sensitive),
            )),
            Arc::new(SubmitElementTool::new(
                Arc::clone(&ui_exec) as _,
                cache.clone(),
                policy.clone(),
                Arc::clone(&sensitive),
            )),
            Arc::new(RunUiSequenceTool::new(
                ui_exec,
                cache,
                policy,
                sensitive,
            )),
            Arc::new(RememberFactTool::new(
                store as Arc<dyn MemoryStore>,
                settings as Arc<dyn SettingsStore>,
            )),
            Arc::new(ReadEnvironmentSummaryTool),
            Arc::new(FakeShellExecTool),
        ];

        let mut test_wl = LiveToolWhitelist::empty();
        for tool in unsafe_tools {
            let name = tool.name().to_owned();
            let err = test_wl
                .register(tool, LiveToolBehavior::Blocking)
                .expect_err(&format!("unsafe tool `{name}` MUST be rejected by Live whitelist"));
            assert!(
                !err.to_string().is_empty(),
                "error for `{name}` must describe violated invariant"
            );
        }
        assert!(test_wl.declarations().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn anti_self_excitation_dedup_capacity_cap_cancellation_and_memory_recall() {
        let started = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(DelayedCancellableTool {
            name: "slow_work",
            delay: Duration::from_secs(5),
            taints: false,
            gui_lease: false,
            started: Arc::clone(&started),
        }));
        let fx = BusFixture::new("guards", tools);

        // Seed 2 memories for read-only recall_user_memories test.
        fx.store
            .upsert_memory("editor", "prefers Neovim and Rust", "preference", false, 100)
            .unwrap();
        fx.store
            .upsert_memory("drink", "likes matcha latte", "preference", false, 200)
            .unwrap();

        let dispatch_ctx = LiveToolDispatchContext {
            conversation_id: "conv-bus-1".into(),
            ws_session_gen: 1,
            hands_free: false,
        };

        // 0. Dispatch-time whitelist enforcement rejects non-whitelisted tool names!
        let rejected_unknown = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-bad".into(),
                    name: "open_app".into(),
                    args: json!({"app": "Terminal"}),
                }],
                dispatch_ctx.clone(),
            )
            .await;
        assert_eq!(rejected_unknown.len(), 1);
        assert_eq!(rejected_unknown[0].response["error"], json!("tool_not_whitelisted"));

        // 1. Before any user utterance (`user_utterance_seq == 0`), delegate_task MUST be blocked!
        assert_eq!(fx.bus.user_utterance_seq(), 0);
        let pre_speech = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-0".into(),
                    name: "delegate_task".into(),
                    args: json!({"goal": "unsolicited task", "requires_gui": false}),
                }],
                dispatch_ctx.clone(),
            )
            .await;
        assert_eq!(pre_speech.len(), 1);
        assert_eq!(pre_speech[0].response["error"], json!("self_excitation_blocked"));
        assert_eq!(pre_speech[0].scheduling, Some(LiveToolScheduling::Silent));

        // 2. Utterance #1: accept GUI task #1, then reject 2nd delegate_task in same utterance!
        fx.bus.begin_user_utterance();
        assert_eq!(fx.bus.observe_input_transcription("帮我打开计算器"), 1);
        assert_eq!(fx.bus.raw_user_transcript(), "帮我打开计算器");
        fx.mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
            "t-call-1",
            "slow_work",
            json!({}),
            None,
        )]));
        fx.mock.push_text_reply("done 1");

        let accepted1 = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-gui-1".into(),
                    name: "delegate_task".into(),
                    args: json!({"goal": "Open Calculator", "requires_gui": true}),
                }],
                dispatch_ctx.clone(),
            )
            .await;
        assert!(accepted1.is_empty(), "accepted NON_BLOCKING call returns no immediate response");
        assert_eq!(fx.bus.active_task_count(), 1);

        // Same utterance second delegate_task (different goal) -> self_excitation_blocked!
        let second_same_utt = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-same-utt".into(),
                    name: "delegate_task".into(),
                    args: json!({"goal": "Another goal", "requires_gui": false}),
                }],
                dispatch_ctx.clone(),
            )
            .await;
        assert_eq!(second_same_utt[0].response["error"], json!("self_excitation_blocked"));
        assert_eq!(second_same_utt[0].scheduling, Some(LiveToolScheduling::Silent));

        // 3. Utterance #2: idempotent dedup on normalized `(goal, requires_gui)` returns existing task_id!
        fx.bus.begin_user_utterance();
        assert_eq!(fx.bus.observe_user_activity_end(true), 2);
        let dup_goal = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-dup-goal".into(),
                    name: "delegate_task".into(),
                    args: json!({"goal": "  open   calculator ", "requires_gui": true}),
                }],
                dispatch_ctx.clone(),
            )
            .await;
        assert_eq!(dup_goal[0].response["duplicate"], json!(true));
        assert_eq!(dup_goal[0].response["error"], json!("duplicate_task"));
        let gui1_task_id = dup_goal[0].response["task_id"].as_str().unwrap().to_owned();
        assert!(!gui1_task_id.is_empty());

        // 4. Utterance #2 (still unspent since duplicate was rejected!): 2nd GUI task -> capacity_exceeded!
        let gui2_cap = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-gui-2".into(),
                    name: "delegate_task".into(),
                    args: json!({"goal": "Open Safari", "requires_gui": true}),
                }],
                dispatch_ctx.clone(),
            )
            .await;
        assert_eq!(gui2_cap[0].response["error"], json!("capacity_exceeded"));
        assert_eq!(gui2_cap[0].scheduling, Some(LiveToolScheduling::WhenIdle));

        // 5. Fill 2 non-GUI slots (Utterance #2 and Utterance #3), then 3rd non-GUI -> capacity_exceeded!
        for i in 1..=2 {
            fx.mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
                format!("t-ng-{i}"),
                "slow_work",
                json!({}),
                None,
            )]));
            fx.mock.push_text_reply(format!("non-gui {i}"));
        }
        let ng1 = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-ng-1".into(),
                    name: "delegate_task".into(),
                    args: json!({"goal": "Non GUI task 1", "requires_gui": false}),
                }],
                dispatch_ctx.clone(),
            )
            .await;
        assert!(ng1.is_empty());

        fx.bus.begin_user_utterance();
        assert_eq!(fx.bus.observe_input_transcription("再来一个非界面任务"), 3);
        let ng2 = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-ng-2".into(),
                    name: "delegate_task".into(),
                    args: json!({"goal": "Non GUI task 2", "requires_gui": false}),
                }],
                dispatch_ctx.clone(),
            )
            .await;
        assert!(ng2.is_empty());
        assert_eq!(fx.bus.active_task_count(), 3);

        fx.bus.begin_user_utterance();
        assert_eq!(fx.bus.observe_input_transcription("第三个非界面任务"), 4);
        let ng3 = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-ng-3".into(),
                    name: "delegate_task".into(),
                    args: json!({"goal": "Non GUI task 3", "requires_gui": false}),
                }],
                dispatch_ctx.clone(),
            )
            .await;
        assert_eq!(ng3[0].response["error"], json!("capacity_exceeded"));

        // 6. Blocking `task_status` & `recall_user_memories`
        let status_res = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-st".into(),
                    name: "task_status".into(),
                    args: json!({}),
                }],
                dispatch_ctx.clone(),
            )
            .await;
        assert_eq!(status_res[0].response["active_count"], json!(3));
        assert_eq!(status_res[0].response["active_gui_count"], json!(1));
        assert_eq!(status_res[0].response["active_non_gui_count"], json!(2));

        let mem_res = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-mem".into(),
                    name: "recall_user_memories".into(),
                    args: json!({"query": "rust", "limit": 5}),
                }],
                dispatch_ctx.clone(),
            )
            .await;
        assert_eq!(mem_res[0].response["ok"], json!(true));
        assert_eq!(mem_res[0].response["count"], json!(1));
        assert_eq!(mem_res[0].response["memories"][0]["key"], json!("editor"));

        // 7. `toolCallCancellation` cancels `c-gui-1` and marks snapshot Cancelled.
        let cancelled_by_ws = fx.bus.handle_tool_call_cancellation(&["c-gui-1".into()]);
        assert_eq!(cancelled_by_ws, vec![gui1_task_id.clone()]);
        assert!(
            wait_until(Duration::from_secs(2), || {
                fx.bus
                    .list_snapshots()
                    .iter()
                    .any(|s| s.task_id == gui1_task_id && s.status == BackgroundTaskStatus::Cancelled)
            })
            .await
        );

        // 8. `cancel_task(all=true)` cancels remaining active tasks immediately.
        let cancel_all_res = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-cancel-all".into(),
                    name: "cancel_task".into(),
                    args: json!({"all": true}),
                }],
                dispatch_ctx,
            )
            .await;
        assert_eq!(cancel_all_res[0].response["ok"], json!(true));
        assert!(
            wait_until(Duration::from_secs(2), || fx.bus.active_task_count() == 0).await,
            "all active tasks should drain after cancel_task(all=true)"
        );
    }

    #[tokio::test]
    async fn bidirectional_sticky_taint_propagates_bg_to_live_and_live_to_bg() {
        let started = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(DelayedCancellableTool {
            name: "read_screen_taint",
            delay: Duration::from_millis(20),
            taints: true,
            gui_lease: false,
            started: Arc::clone(&started),
        }));
        let fx = BusFixture::new("taint-bidir", tools);

        assert!(!fx.bus.is_live_session_tainted("conv-bus-1"));
        assert!(!fx.runtime.is_conversation_tainted("conv-bus-1"));

        // Task 1 runs a `taints_context() == true` tool in background -> taints BOTH
        // ConversationTaintState AND LiveSessionTaint!
        fx.mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
            "t-taint-1",
            "read_screen_taint",
            json!({}),
            None,
        )]));
        fx.mock.push_text_reply("Read external UI");

        fx.bus.begin_user_utterance();
        fx.bus.observe_input_transcription("帮我看一下屏幕");
        let res = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "c-t1".into(),
                    name: "delegate_task".into(),
                    args: json!({"goal": "Read screen", "requires_gui": false}),
                }],
                LiveToolDispatchContext {
                    conversation_id: "conv-bus-1".into(),
                    ws_session_gen: 1,
                    hands_free: false,
                },
            )
            .await;
        assert!(res.is_empty());
        assert!(
            wait_until(Duration::from_secs(2), || fx.bus.active_task_count() == 0).await
        );
        assert!(
            fx.runtime.is_conversation_tainted("conv-bus-1"),
            "background tainting tool must taint ConversationTaintState"
        );
        assert!(
            fx.bus.is_live_session_tainted("conv-bus-1"),
            "background taint must propagate sticky taint to LiveSessionTaint"
        );

        // Verify SQLite summary card was persisted with tainted_context = true!
        let turns = fx.store.list_turns("conv-bus-1").unwrap();
        let summary_turn = turns
            .iter()
            .find(|t| t.id.starts_with("bg-summary-"))
            .expect("completion summary card must be persisted");
        let summary_items = fx.store.list_turn_items(&summary_turn.id).unwrap();
        assert_eq!(summary_items.len(), 1);
        match summary_items[0].decode_content().unwrap() {
            furifuri_core::ItemContent::Text {
                markdown,
                tainted_context,
            } => {
                assert!(tainted_context, "summary card after taint must carry tainted_context=true");
                assert!(markdown.contains("Read external UI"));
            }
            other => panic!("unexpected summary item: {other:?}"),
        }
    }

    #[tokio::test]
    async fn ws_session_gen_rotation_suppresses_stale_tool_response_while_persisting_sqlite_summary()
    {
        use furifuri_voice::gemini_live::{
            GeminiLiveClient, GeminiLiveConfig, test_mock_server::spawn_m5_pr2a_delegation_e2e_server,
        };

        let started = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(DelayedCancellableTool {
            name: "slow_bg_gen",
            delay: Duration::from_millis(120),
            taints: false,
            gui_lease: false,
            started: Arc::clone(&started),
        }));
        let fx = BusFixture::new("ws-gen-guard", tools);

        // Connect a real local mock WS client representing session generation #2.
        let (ws_url, recording, server_task) = spawn_m5_pr2a_delegation_e2e_server().await;
        let cancel = CancellationToken::new();
        let mut cfg = GeminiLiveConfig {
            endpoint_url: Some(ws_url),
            api_key: "AIzaMockWsGenTestKey".into(),
            ..GeminiLiveConfig::default()
        };
        cfg.provider_config.force_direct = true;
        let mut client_gen2 = GeminiLiveClient::connect(cfg, cancel).await.unwrap();

        // Attach generation #2, while dispatching a task tagged with stale generation #1!
        fx.bus.attach_ws_session(2, client_gen2.sender());
        fx.bus.begin_user_utterance();
        fx.bus.observe_input_transcription("执行旧连接任务");

        fx.mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
            "t-gen-1",
            "slow_bg_gen",
            json!({}),
            None,
        )]));
        fx.mock.push_text_reply("旧连接任务完成摘要");

        let imm = fx
            .bus
            .dispatch_tool_calls(
                vec![LiveToolCall {
                    id: "call-stale-gen1".into(),
                    name: "delegate_task".into(),
                    args: json!({"goal": "stale gen task", "requires_gui": false}),
                }],
                LiveToolDispatchContext {
                    conversation_id: "conv-bus-1".into(),
                    ws_session_gen: 1, // mismatched with active gen 2!
                    hands_free: false,
                },
            )
            .await;
        assert!(imm.is_empty());

        // Wait for task completion and SQLite summary persistence.
        assert!(
            wait_until(Duration::from_secs(2), || {
                fx.bus.active_task_count() == 0
                    && fx
                        .store
                        .list_turns("conv-bus-1")
                        .unwrap()
                        .iter()
                        .any(|t| t.id.starts_with("bg-summary-"))
            })
            .await,
            "SQLite summary must still persist even when WS generation changed"
        );
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            recording.lock().unwrap().tool_responses.is_empty(),
            "stale gen-1 task MUST NOT send dirty toolResponse onto gen-2 WS connection"
        );

        client_gen2.shutdown().await;
        server_task.abort();
    }
}
