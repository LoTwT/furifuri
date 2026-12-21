//! Async headless `AgentRuntime` orchestrating multi-step LLM streaming, parallel tool
//! execution, approval gating, 3 `CancelPolicy` behaviors, `Steer` injection at tool step
//! boundaries, monotonic `AgentEvent` sequencing, orthogonal state axes, and atomic
//! barge-in / exit interruption closure.
//!
//! Strictly collaborates with persistence via `furifuri-core` traits (`ConversationStore`,
//! `SettingsStore`, `SecretStore`, `BlobStore`) — zero dependency on `furifuri-storage`.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use furifuri_core::{
    AgentEvent, ApprovalStatus, BlobRefRecord, BlobStore, BlockKind, BlockMeta, BlockRole,
    CancelPolicy, ConcurrencyPolicy, ContentPart, ControlAction, ConversationItem,
    ConversationStore, InFlightTurnState, InputAxis, InterruptReason, InterruptedTurnClosure,
    ItemContent, ItemRole, OverlayAxis, PendingApproval, PendingToolCall, RunAxis, SecretKey,
    SecretStore, SettingsStore, SpeechAxis, StateAxesSnapshot, StorageError, TurnFailureKind,
    TurnInput, TurnIntent, TurnRecord, TurnStatus, TurnStatusUpdate, UsageStats,
    close_interrupted_turn,
};
use futures_util::StreamExt;
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::AgentError;
use crate::gemini::ensure_json_object_response;
use crate::provider::{
    AgentLlmProvider, ConnectivityReport, ConnectivityRequest, LlmTurnRequest,
    ProviderFunctionCall, ProviderStreamEvent,
};
use crate::tools::{AgentTool, ToolContext, ToolOutput, ToolRegistry};

/// Configuration knobs for [`AgentRuntime`].
#[derive(Debug, Clone)]
pub struct AgentRuntimeConfig {
    /// Maximum model->tool->model iterations per turn before failing safely.
    pub max_tool_steps: usize,
    /// Broadcast ring buffer capacity for emitted [`AgentEvent`]s.
    pub event_channel_capacity: usize,
    /// Optional default system instruction injected into every LLM request.
    pub system_instruction: Option<String>,
    /// Grace window allowing in-flight `MustComplete` tools to finish during interruption.
    pub must_complete_grace: Duration,
}

impl Default for AgentRuntimeConfig {
    fn default() -> Self {
        Self {
            max_tool_steps: 12,
            event_channel_capacity: 512,
            system_instruction: None,
            must_complete_grace: Duration::from_secs(30),
        }
    }
}

/// Terminal outcome of an executed agent turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed {
        turn_id: String,
        usage: Option<UsageStats>,
    },
    Interrupted {
        turn_id: String,
        closure: InterruptedTurnClosure,
    },
    Failed {
        turn_id: String,
        kind: TurnFailureKind,
        message: String,
    },
}

/// Handle returned immediately by [`AgentRuntime::send_turn`].
pub struct TurnHandle {
    pub conversation_id: String,
    pub turn_id: String,
    join_handle: JoinHandle<Result<TurnOutcome, AgentError>>,
}

impl TurnHandle {
    /// Awaits completion (or interruption/failure) of the spawned turn.
    pub async fn wait(self) -> Result<TurnOutcome, AgentError> {
        self.join_handle
            .await
            .map_err(|err| AgentError::Internal(format!("turn task panicked: {err}")))?
    }
}

/// Summary returned by [`AgentRuntime::interrupt_turn`] and [`AgentRuntime::shutdown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptSummary {
    pub interrupted: bool,
    pub turn_id: Option<String>,
    pub synthetic_tool_results: usize,
    pub closed_approvals: usize,
    pub closure: Option<InterruptedTurnClosure>,
}

/// Result returned by [`AgentRuntime::resolve_approval`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalResolution {
    pub request_id: String,
    pub status: ApprovalStatus,
    pub applied: bool,
}

struct ApprovalDecisionPayload {
    approved: bool,
    reason: Option<String>,
}

struct PendingApprovalChannel {
    sender: oneshot::Sender<ApprovalDecisionPayload>,
}

struct ActiveTurnControl {
    turn_id: String,
    cancel_token: CancellationToken,
    interrupt_reason: Arc<Mutex<Option<InterruptReason>>>,
    steer_queue: Arc<Mutex<VecDeque<TurnInput>>>,
    closed_rx: watch::Receiver<Option<InterruptSummary>>,
}

struct RuntimeInner {
    store: Arc<dyn ConversationStore>,
    settings: Arc<dyn SettingsStore>,
    secrets: Arc<dyn SecretStore>,
    blobs: Arc<BlobStore>,
    provider: Arc<dyn AgentLlmProvider>,
    tools: Arc<ToolRegistry>,
    config: AgentRuntimeConfig,
    event_tx: broadcast::Sender<AgentEvent>,
    axes: Mutex<StateAxesSnapshot>,
    conversation_seqs: Mutex<HashMap<String, u64>>,
    active_turns: Mutex<HashMap<String, ActiveTurnControl>>,
    pending_approvals: Mutex<HashMap<String, PendingApprovalChannel>>,
    next_id_nonce: AtomicU64,
}

impl RuntimeInner {
    fn next_nonce(&self) -> u64 {
        self.next_id_nonce.fetch_add(1, Ordering::Relaxed)
    }

    fn next_seq(&self, conversation_id: &str) -> u64 {
        let mut map = self
            .conversation_seqs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let entry = map.entry(conversation_id.to_owned()).or_insert(0);
        *entry += 1;
        *entry
    }

    fn reset_seq(&self, conversation_id: &str) {
        let mut map = self
            .conversation_seqs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        map.insert(conversation_id.to_owned(), 0);
    }

    fn emit(&self, event: AgentEvent) {
        let _ = self.event_tx.send(event);
    }

    fn update_run_axis(&self, conversation_id: &str, turn_id: &str, run: RunAxis) {
        let snapshot = {
            let mut axes = self.axes.lock().unwrap_or_else(|p| p.into_inner());
            axes.run = run;
            axes.clone()
        };
        let seq = self.next_seq(conversation_id);
        self.emit(AgentEvent::StateAxesChanged {
            turn_id: turn_id.to_owned(),
            seq,
            axes: snapshot,
        });
    }
}

/// Headless async Agent runtime coordinating LLM streaming, tools, approvals, steering,
/// orthogonal state axes, and atomic barge-in closure.
#[derive(Clone)]
pub struct AgentRuntime {
    inner: Arc<RuntimeInner>,
}

impl AgentRuntime {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<dyn ConversationStore>,
        settings: Arc<dyn SettingsStore>,
        secrets: Arc<dyn SecretStore>,
        blobs: Arc<BlobStore>,
        provider: Arc<dyn AgentLlmProvider>,
        tools: Arc<ToolRegistry>,
        config: AgentRuntimeConfig,
    ) -> Self {
        let (event_tx, _) = broadcast::channel(config.event_channel_capacity.max(16));
        Self {
            inner: Arc::new(RuntimeInner {
                store,
                settings,
                secrets,
                blobs,
                provider,
                tools,
                config,
                event_tx,
                axes: Mutex::new(StateAxesSnapshot::default()),
                conversation_seqs: Mutex::new(HashMap::new()),
                active_turns: Mutex::new(HashMap::new()),
                pending_approvals: Mutex::new(HashMap::new()),
                next_id_nonce: AtomicU64::new(1),
            }),
        }
    }

    /// Subscribes to the unified control-plane [`AgentEvent`] broadcast stream.
    pub fn subscribe_events(&self) -> broadcast::Receiver<AgentEvent> {
        self.inner.event_tx.subscribe()
    }

    /// Returns a snapshot of the four orthogonal state axes.
    pub fn state_axes(&self) -> StateAxesSnapshot {
        self.inner
            .axes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Updates the `input` orthogonal axis without disturbing `run`, `speech`, or `overlay`.
    pub fn update_input_axis(&self, conversation_id: &str, input: InputAxis) {
        let snapshot = {
            let mut axes = self.inner.axes.lock().unwrap_or_else(|p| p.into_inner());
            axes.input = input;
            axes.clone()
        };
        let seq = self.inner.next_seq(conversation_id);
        self.inner.emit(AgentEvent::StateAxesChanged {
            turn_id: String::new(),
            seq,
            axes: snapshot,
        });
    }

    /// Updates the `speech` orthogonal axis without disturbing `input`, `run`, or `overlay`.
    pub fn update_speech_axis(&self, conversation_id: &str, speech: SpeechAxis) {
        let snapshot = {
            let mut axes = self.inner.axes.lock().unwrap_or_else(|p| p.into_inner());
            axes.speech = speech;
            axes.clone()
        };
        let seq = self.inner.next_seq(conversation_id);
        self.inner.emit(AgentEvent::StateAxesChanged {
            turn_id: String::new(),
            seq,
            axes: snapshot,
        });
    }

    /// Updates the `overlay` orthogonal axis without disturbing `input`, `run`, or `speech`.
    pub fn update_overlay_axis(&self, conversation_id: &str, overlay: OverlayAxis) {
        let snapshot = {
            let mut axes = self.inner.axes.lock().unwrap_or_else(|p| p.into_inner());
            axes.overlay = overlay;
            axes.clone()
        };
        let seq = self.inner.next_seq(conversation_id);
        self.inner.emit(AgentEvent::StateAxesChanged {
            turn_id: String::new(),
            seq,
            axes: snapshot,
        });
    }

    /// Resets the monotonic `seq` counter for a conversation (called when switching or hydrating
    /// a conversation epoch in `UiPatchCoalescer`).
    pub fn reset_conversation_epoch(&self, conversation_id: &str) {
        self.inner.reset_seq(conversation_id);
    }

    /// Returns the currently active `turn_id` for `conversation_id`, if any.
    pub fn active_turn_id(&self, conversation_id: &str) -> Option<String> {
        self.inner
            .active_turns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(conversation_id)
            .map(|c| c.turn_id.clone())
    }

    /// Submits a normalized [`TurnInput`] to `conversation_id`.
    ///
    /// - `TurnIntent::Steer { turn_id }` queues steering input for the next tool step boundary
    ///   (use [`Self::steer_turn`] when you don't need a new [`TurnHandle`]).
    /// - `TurnIntent::NewTurn` starts a new turn; if another turn is active in the same
    ///   conversation and `concurrency_policy == ConcurrencyPolicy::Interrupt`, the active turn
    ///   is atomically interrupted with `InterruptReason::Superseded` first.
    pub async fn send_turn(
        &self,
        conversation_id: impl Into<String>,
        input: TurnInput,
    ) -> Result<TurnHandle, AgentError> {
        let conversation_id = conversation_id.into();
        if self.inner.store.get_conversation(&conversation_id)?.is_none() {
            return Err(AgentError::Storage(StorageError::NotFound(format!(
                "conversation `{conversation_id}`"
            ))));
        }

        match &input.intent {
            TurnIntent::Control {
                action: ControlAction::CancelTurn,
            } => {
                let _ = self
                    .interrupt_turn(&conversation_id, InterruptReason::UserCancel)
                    .await?;
                return Err(AgentError::Cancelled);
            }
            TurnIntent::Steer { turn_id } => {
                let target = turn_id.clone();
                self.steer_turn(&conversation_id, &target, input)?;
                return Err(AgentError::InvalidInput(
                    "TurnIntent::Steer queued on active turn; use steer_turn() directly".to_owned(),
                ));
            }
            TurnIntent::Reply { .. } => {
                return Err(AgentError::InvalidInput(
                    "Use resolve_approval() for approval replies".to_owned(),
                ));
            }
            TurnIntent::Control { .. } => {
                return Err(AgentError::InvalidInput(
                    "Control actions do not spawn a new LLM turn".to_owned(),
                ));
            }
            TurnIntent::NewTurn => {}
        }

        if input.parts.is_empty() {
            return Err(AgentError::InvalidInput(
                "TurnInput must contain at least one ContentPart".to_owned(),
            ));
        }

        // Handle an already-running turn in this conversation.
        let existing_rx = {
            let map = self
                .inner
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            map.get(&conversation_id).map(|ctrl| ctrl.closed_rx.clone())
        };
        if let Some(mut rx) = existing_rx {
            match input.concurrency_policy {
                ConcurrencyPolicy::Interrupt => {
                    let _ = self
                        .interrupt_turn(&conversation_id, InterruptReason::Superseded)
                        .await?;
                }
                ConcurrencyPolicy::Queue => {
                    while rx.borrow().is_none() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                }
                ConcurrencyPolicy::Background => {
                    // Reject starting a conflicting foreground turn on the same conversation.
                    return Err(AgentError::InvalidInput(format!(
                        "conversation `{conversation_id}` already has an active turn"
                    )));
                }
            }
        }

        let now_ms = now_unix_ms();
        let existing_turns = self.inner.store.list_turns(&conversation_id)?;
        let turn_ord = existing_turns.len() as u64 + 1;
        let turn_id = input
            .client_turn_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("turn-{}-{}", now_ms, self.inner.next_nonce()));

        let turn_record = TurnRecord {
            id: turn_id.clone(),
            conversation_id: conversation_id.clone(),
            ord: turn_ord,
            status: TurnStatus::Running,
            started_at_ms: now_ms,
            finished_at_ms: None,
            interrupted: None,
            usage: None,
            failure_kind: None,
            failure_message: None,
        };
        self.inner.store.start_turn(&turn_record)?;

        let cancel_token = CancellationToken::new();
        let interrupt_reason = Arc::new(Mutex::new(None));
        let steer_queue = Arc::new(Mutex::new(VecDeque::new()));
        let (closed_tx, closed_rx) = watch::channel(None);

        {
            let mut active = self
                .inner
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            active.insert(
                conversation_id.clone(),
                ActiveTurnControl {
                    turn_id: turn_id.clone(),
                    cancel_token: cancel_token.clone(),
                    interrupt_reason: interrupt_reason.clone(),
                    steer_queue: steer_queue.clone(),
                    closed_rx,
                },
            );
        }

        let inner = self.inner.clone();
        let conv_id_task = conversation_id.clone();
        let turn_id_task = turn_id.clone();

        let join_handle = tokio::spawn(async move {
            let result = execute_turn_loop(
                inner.clone(),
                conv_id_task.clone(),
                turn_id_task.clone(),
                input,
                cancel_token,
                interrupt_reason,
                steer_queue,
                closed_tx.clone(),
            )
            .await;

            // Ensure active turn entry is always cleaned up and any waiting interrupters wake.
            {
                let mut active = inner
                    .active_turns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if active
                    .get(&conv_id_task)
                    .is_some_and(|c| c.turn_id == turn_id_task)
                {
                    active.remove(&conv_id_task);
                }
            }
            if closed_tx.borrow().is_none() {
                let _ = closed_tx.send(Some(InterruptSummary {
                    interrupted: false,
                    turn_id: Some(turn_id_task),
                    synthetic_tool_results: 0,
                    closed_approvals: 0,
                    closure: None,
                }));
            }

            result
        });

        Ok(TurnHandle {
            conversation_id,
            turn_id,
            join_handle,
        })
    }

    /// Queues a `Steer` input on an active turn so it takes effect at the next tool step
    /// boundary before the following LLM step.
    pub fn steer_turn(
        &self,
        conversation_id: &str,
        turn_id: &str,
        input: TurnInput,
    ) -> Result<(), AgentError> {
        let queue = {
            let active = self
                .inner
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let ctrl = active
                .get(conversation_id)
                .filter(|c| c.turn_id == turn_id)
                .ok_or_else(|| AgentError::TurnNotActive(turn_id.to_owned()))?;
            ctrl.steer_queue.clone()
        };
        queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_back(input);
        Ok(())
    }

    /// Resolves a suspended `NeedsUserConfirm` approval request.
    pub fn resolve_approval(
        &self,
        request_id: &str,
        approved: bool,
        reason: Option<String>,
    ) -> Result<ApprovalResolution, AgentError> {
        let status = if approved {
            ApprovalStatus::Approved
        } else {
            ApprovalStatus::Denied
        };
        let channel = {
            let mut pending = self
                .inner
                .pending_approvals
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            pending.remove(request_id)
        };
        let applied = match channel {
            Some(ch) => ch
                .sender
                .send(ApprovalDecisionPayload { approved, reason })
                .is_ok(),
            None => false,
        };
        Ok(ApprovalResolution {
            request_id: request_id.to_owned(),
            status,
            applied,
        })
    }

    /// Interrupts the active turn in `conversation_id` (barge-in, user cancel, app quit, or
    /// superseding turn) and awaits full atomic transactional closure (`close_interrupted_turn`
    /// + `store.complete_interrupted_turn`).
    pub async fn interrupt_turn(
        &self,
        conversation_id: &str,
        reason: InterruptReason,
    ) -> Result<InterruptSummary, AgentError> {
        let maybe_ctrl = {
            let active = self
                .inner
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            active.get(conversation_id).map(|c| {
                (
                    c.turn_id.clone(),
                    c.cancel_token.clone(),
                    c.interrupt_reason.clone(),
                    c.closed_rx.clone(),
                )
            })
        };

        let Some((turn_id, cancel_token, reason_slot, mut closed_rx)) = maybe_ctrl else {
            return Ok(InterruptSummary {
                interrupted: false,
                turn_id: None,
                synthetic_tool_results: 0,
                closed_approvals: 0,
                closure: None,
            });
        };

        {
            let mut slot = reason_slot.lock().unwrap_or_else(|p| p.into_inner());
            if slot.is_none() {
                *slot = Some(reason);
            }
        }
        cancel_token.cancel();

        loop {
            if let Some(summary) = closed_rx.borrow().clone() {
                return Ok(summary);
            }
            if closed_rx.changed().await.is_err() {
                return Ok(InterruptSummary {
                    interrupted: false,
                    turn_id: Some(turn_id),
                    synthetic_tool_results: 0,
                    closed_approvals: 0,
                    closure: None,
                });
            }
        }
    }

    /// Atomically closes all in-flight turns across all conversations with
    /// [`InterruptReason::AppQuit`].
    pub async fn shutdown(&self) -> Result<Vec<InterruptSummary>, AgentError> {
        let conv_ids: Vec<String> = {
            let active = self
                .inner
                .active_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            active.keys().cloned().collect()
        };
        let mut summaries = Vec::with_capacity(conv_ids.len());
        for conv_id in conv_ids {
            summaries.push(
                self.interrupt_turn(&conv_id, InterruptReason::AppQuit)
                    .await?,
            );
        }
        Ok(summaries)
    }

    /// Executes a lightweight connectivity probe against the configured provider using the
    /// current `SettingsStore` and `SecretStore`.
    pub async fn test_connectivity(
        &self,
        model: Option<String>,
        cancel_token: CancellationToken,
    ) -> Result<ConnectivityReport, AgentError> {
        let settings = self.inner.settings.load_settings()?;
        let api_key = self.inner.secrets.get_secret(SecretKey::GeminiApiKey)?;
        self.inner
            .provider
            .test_connectivity(
                ConnectivityRequest {
                    config: settings.provider,
                    model,
                    api_key,
                },
                cancel_token,
            )
            .await
    }
}

struct StreamingBlockState {
    block_id: String,
    is_thought: bool,
    text: String,
    thought_signature: Option<String>,
    raw_parts: Vec<String>,
    started_at_ms: u64,
}

impl StreamingBlockState {
    fn build_provider_raw_json(&self) -> Option<String> {
        if self.raw_parts.len() == 1 {
            return Some(self.raw_parts[0].clone());
        }
        let mut merged = Map::new();
        for raw in &self.raw_parts {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
                for (k, v) in map {
                    if k != "text" {
                        merged.insert(k, v);
                    }
                }
            }
        }
        if self.is_thought {
            merged.insert("thought".to_owned(), Value::Bool(true));
        }
        merged.insert("text".to_owned(), Value::String(self.text.clone()));
        if let Some(sig) = &self.thought_signature {
            merged.insert("thoughtSignature".to_owned(), Value::String(sig.clone()));
        }
        serde_json::to_string(&Value::Object(merged)).ok()
    }
}

struct TrackedToolCall {
    block_id: String,
    call_id: String,
    name: String,
    args_json: String,
    cancel_policy: CancelPolicy,
    thought_signature: Option<String>,
    already_responded: bool,
}

struct TrackedApproval {
    block_id: String,
    request_id: String,
    tool_name: String,
    summary: String,
    args_json: String,
    resolved: bool,
}

struct TurnExecutionTracker {
    conversation_id: String,
    turn_id: String,
    next_item_ord: u64,
    generated_text: String,
    accumulated_usage: Option<UsageStats>,
    tracked_calls: Vec<TrackedToolCall>,
    tracked_approvals: Vec<TrackedApproval>,
}

impl TurnExecutionTracker {
    fn new(conversation_id: String, turn_id: String) -> Self {
        Self {
            conversation_id,
            turn_id,
            next_item_ord: 0,
            generated_text: String::new(),
            accumulated_usage: None,
            tracked_calls: Vec::new(),
            tracked_approvals: Vec::new(),
        }
    }

    fn alloc_ord(&mut self) -> u64 {
        let ord = self.next_item_ord;
        self.next_item_ord += 1;
        ord
    }

    fn add_usage(&mut self, usage: UsageStats) {
        match self.accumulated_usage.as_mut() {
            Some(acc) => {
                acc.input_tokens = acc.input_tokens.saturating_add(usage.input_tokens);
                acc.output_tokens = acc.output_tokens.saturating_add(usage.output_tokens);
                acc.cached_input_tokens = acc
                    .cached_input_tokens
                    .saturating_add(usage.cached_input_tokens);
                acc.reasoning_tokens = acc.reasoning_tokens.saturating_add(usage.reasoning_tokens);
                acc.total_tokens = acc.total_tokens.saturating_add(usage.total_tokens);
            }
            None => self.accumulated_usage = Some(usage),
        }
    }

    fn mark_call_responded(&mut self, call_id: &str) {
        if let Some(call) = self
            .tracked_calls
            .iter_mut()
            .rev()
            .find(|c| c.call_id == call_id)
        {
            call.already_responded = true;
        }
    }

    fn mark_approval_resolved(&mut self, request_id: &str) {
        if let Some(ap) = self
            .tracked_approvals
            .iter_mut()
            .rev()
            .find(|a| a.request_id == request_id)
        {
            ap.resolved = true;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_turn_loop(
    inner: Arc<RuntimeInner>,
    conversation_id: String,
    turn_id: String,
    initial_input: TurnInput,
    cancel_token: CancellationToken,
    interrupt_reason: Arc<Mutex<Option<InterruptReason>>>,
    steer_queue: Arc<Mutex<VecDeque<TurnInput>>>,
    closed_tx: watch::Sender<Option<InterruptSummary>>,
) -> Result<TurnOutcome, AgentError> {
    let mut tracker = TurnExecutionTracker::new(conversation_id.clone(), turn_id.clone());

    let seq = inner.next_seq(&conversation_id);
    inner.emit(AgentEvent::TurnStarted {
        turn_id: turn_id.clone(),
        seq,
    });

    persist_and_emit_user_input(&inner, &mut tracker, &initial_input)?;
    inner.update_run_axis(&conversation_id, &turn_id, RunAxis::Thinking);

    let max_steps = inner.config.max_tool_steps.max(1);
    for _step in 0..max_steps {
        if cancel_token.is_cancelled() {
            return finalize_interrupted(
                &inner,
                &mut tracker,
                &interrupt_reason,
                &closed_tx,
            );
        }

        let settings = inner.settings.load_settings()?;
        let api_key = inner.secrets.get_secret(SecretKey::GeminiApiKey)?;
        let history_items = inner.store.list_items(&conversation_id)?;

        let request = LlmTurnRequest {
            conversation_id: conversation_id.clone(),
            turn_id: turn_id.clone(),
            model: None,
            system_instruction: inner.config.system_instruction.clone(),
            items: history_items,
            tools: inner.tools.declarations(),
            config: settings.provider,
            api_key,
            blob_store: Some(inner.blobs.clone()),
        };

        let stream_res = inner
            .provider
            .stream_turn(request, cancel_token.clone())
            .await;

        let mut stream = match stream_res {
            Ok(s) => s,
            Err(err) => {
                if cancel_token.is_cancelled() || err.failure_kind() == TurnFailureKind::Cancelled {
                    return finalize_interrupted(
                        &inner,
                        &mut tracker,
                        &interrupt_reason,
                        &closed_tx,
                    );
                }
                return finalize_failed(&inner, &mut tracker, err);
            }
        };

        let mut active_block: Option<StreamingBlockState> = None;
        let mut step_calls: Vec<(ProviderFunctionCall, String, CancelPolicy)> = Vec::new();
        let mut step_usage: Option<UsageStats> = None;

        loop {
            let next_ev = tokio::select! {
                _ = cancel_token.cancelled() => {
                    close_and_persist_streaming_block(&inner, &mut tracker, active_block.take())?;
                    return finalize_interrupted(
                        &inner,
                        &mut tracker,
                        &interrupt_reason,
                        &closed_tx,
                    );
                }
                ev = stream.next() => ev,
            };

            let Some(item_res) = next_ev else {
                break;
            };

            match item_res {
                Ok(ProviderStreamEvent::ThoughtDelta {
                    text,
                    provider_raw_json,
                    thought_signature,
                }) => {
                    if active_block.as_ref().is_some_and(|b| !b.is_thought) {
                        close_and_persist_streaming_block(
                            &inner,
                            &mut tracker,
                            active_block.take(),
                        )?;
                    }
                    match active_block.as_mut() {
                        None => {
                            let block_id = format!("{}-thought-{}", turn_id, inner.next_nonce());
                            let seq = inner.next_seq(&conversation_id);
                            inner.emit(AgentEvent::BlockStarted {
                                turn_id: turn_id.clone(),
                                seq,
                                block_id: block_id.clone(),
                                role: BlockRole::Assistant,
                                kind: BlockKind::Reasoning,
                                initial_text: text.clone(),
                                meta: Some(BlockMeta::Reasoning {
                                    collapsed: true,
                                    thought_signature: thought_signature.clone(),
                                    duration_ms: None,
                                }),
                            });
                            let mut raw_parts = Vec::new();
                            if let Some(raw) = provider_raw_json {
                                raw_parts.push(raw);
                            }
                            active_block = Some(StreamingBlockState {
                                block_id,
                                is_thought: true,
                                text,
                                thought_signature,
                                raw_parts,
                                started_at_ms: now_unix_ms(),
                            });
                        }
                        Some(block) => {
                            if !text.is_empty() {
                                block.text.push_str(&text);
                                let seq = inner.next_seq(&conversation_id);
                                inner.emit(AgentEvent::BlockDelta {
                                    turn_id: turn_id.clone(),
                                    seq,
                                    block_id: block.block_id.clone(),
                                    delta: text,
                                });
                            }
                            if let Some(raw) = provider_raw_json {
                                block.raw_parts.push(raw);
                            }
                            if let Some(sig) = thought_signature {
                                block.thought_signature = Some(sig.clone());
                                let seq = inner.next_seq(&conversation_id);
                                inner.emit(AgentEvent::BlockMetaUpdated {
                                    turn_id: turn_id.clone(),
                                    seq,
                                    block_id: block.block_id.clone(),
                                    meta: BlockMeta::Reasoning {
                                        collapsed: true,
                                        thought_signature: Some(sig),
                                        duration_ms: None,
                                    },
                                });
                            }
                        }
                    }
                }
                Ok(ProviderStreamEvent::TextDelta {
                    text,
                    provider_raw_json,
                    thought_signature,
                }) => {
                    if active_block.as_ref().is_some_and(|b| b.is_thought) {
                        close_and_persist_streaming_block(
                            &inner,
                            &mut tracker,
                            active_block.take(),
                        )?;
                    }
                    let is_streaming = matches!(
                        inner.axes.lock().unwrap_or_else(|p| p.into_inner()).run,
                        RunAxis::Streaming
                    );
                    if !is_streaming {
                        inner.update_run_axis(&conversation_id, &turn_id, RunAxis::Streaming);
                    }
                    tracker.generated_text.push_str(&text);

                    match active_block.as_mut() {
                        None => {
                            let block_id = format!("{}-text-{}", turn_id, inner.next_nonce());
                            let seq = inner.next_seq(&conversation_id);
                            inner.emit(AgentEvent::BlockStarted {
                                turn_id: turn_id.clone(),
                                seq,
                                block_id: block_id.clone(),
                                role: BlockRole::Assistant,
                                kind: BlockKind::Markdown,
                                initial_text: text.clone(),
                                meta: None,
                            });
                            let mut raw_parts = Vec::new();
                            if let Some(raw) = provider_raw_json {
                                raw_parts.push(raw);
                            }
                            active_block = Some(StreamingBlockState {
                                block_id,
                                is_thought: false,
                                text,
                                thought_signature,
                                raw_parts,
                                started_at_ms: now_unix_ms(),
                            });
                        }
                        Some(block) => {
                            if !text.is_empty() {
                                block.text.push_str(&text);
                                let seq = inner.next_seq(&conversation_id);
                                inner.emit(AgentEvent::BlockDelta {
                                    turn_id: turn_id.clone(),
                                    seq,
                                    block_id: block.block_id.clone(),
                                    delta: text,
                                });
                            }
                            if let Some(raw) = provider_raw_json {
                                block.raw_parts.push(raw);
                            }
                            if let Some(sig) = thought_signature {
                                block.thought_signature = Some(sig);
                            }
                        }
                    }
                }
                Ok(ProviderStreamEvent::FunctionCall(fc)) => {
                    // Close any open thought/text block first so persisted model parts preserve
                    // exact Gemini 3/4 wire order (`thought` -> `text` -> `functionCall`s).
                    close_and_persist_streaming_block(&inner, &mut tracker, active_block.take())?;

                    let cancel_policy = inner
                        .tools
                        .get(&fc.name)
                        .map(|t| t.cancel_policy())
                        .unwrap_or(CancelPolicy::Abortable);
                    let args_json = fc.args.to_string();
                    let block_id = format!("{}-tool-{}", turn_id, inner.next_nonce());
                    let ord = tracker.alloc_ord();

                    let item = ConversationItem::from_content(
                        block_id.clone(),
                        turn_id.clone(),
                        ord,
                        ItemRole::Model,
                        &ItemContent::FunctionCall {
                            call_id: fc.call_id.clone(),
                            name: fc.name.clone(),
                            args_json: args_json.clone(),
                            cancel_policy,
                        },
                        Some(fc.provider_raw_json.clone()),
                        fc.thought_signature.clone(),
                        now_unix_ms(),
                    )?;
                    inner.store.append_item(&item)?;

                    let seq = inner.next_seq(&conversation_id);
                    inner.emit(AgentEvent::ToolCallRequested {
                        turn_id: turn_id.clone(),
                        seq,
                        block_id: block_id.clone(),
                        call_id: fc.call_id.clone(),
                        name: fc.name.clone(),
                        args_json: args_json.clone(),
                        cancel_policy,
                        thought_signature: fc.thought_signature.clone(),
                    });

                    tracker.tracked_calls.push(TrackedToolCall {
                        block_id: block_id.clone(),
                        call_id: fc.call_id.clone(),
                        name: fc.name.clone(),
                        args_json,
                        cancel_policy,
                        thought_signature: fc.thought_signature.clone(),
                        already_responded: false,
                    });
                    step_calls.push((fc, block_id, cancel_policy));
                }
                Ok(ProviderStreamEvent::Usage(u)) => {
                    step_usage = Some(u);
                }
                Ok(ProviderStreamEvent::Completed { usage, .. }) => {
                    if let Some(u) = usage {
                        step_usage = Some(u);
                    }
                    close_and_persist_streaming_block(&inner, &mut tracker, active_block.take())?;
                }
                Err(err) => {
                    close_and_persist_streaming_block(&inner, &mut tracker, active_block.take())?;
                    if cancel_token.is_cancelled()
                        || err.failure_kind() == TurnFailureKind::Cancelled
                    {
                        return finalize_interrupted(
                            &inner,
                            &mut tracker,
                            &interrupt_reason,
                            &closed_tx,
                        );
                    }
                    return finalize_failed(&inner, &mut tracker, err);
                }
            }
        }

        close_and_persist_streaming_block(&inner, &mut tracker, active_block.take())?;
        if let Some(u) = step_usage {
            tracker.add_usage(u);
        }

        if cancel_token.is_cancelled() {
            return finalize_interrupted(&inner, &mut tracker, &interrupt_reason, &closed_tx);
        }

        // If the model emitted no tool calls, check whether a Steer arrived while streaming;
        // otherwise finish the turn cleanly.
        if step_calls.is_empty() {
            let pending_steers = drain_steer_queue(&steer_queue);
            if !pending_steers.is_empty() {
                for steer_input in pending_steers {
                    persist_and_emit_user_input(&inner, &mut tracker, &steer_input)?;
                }
                inner.update_run_axis(&conversation_id, &turn_id, RunAxis::Thinking);
                continue;
            }

            let now = now_unix_ms();
            let update = TurnStatusUpdate {
                status: TurnStatus::Completed,
                finished_at_ms: Some(now),
                interrupted: None,
                usage: tracker.accumulated_usage.clone(),
                failure_kind: None,
                failure_message: None,
            };
            inner.store.update_turn_status(&turn_id, &update)?;

            let seq = inner.next_seq(&conversation_id);
            inner.emit(AgentEvent::TurnCompleted {
                turn_id: turn_id.clone(),
                seq,
                usage: tracker.accumulated_usage.clone(),
            });
            inner.update_run_axis(&conversation_id, &turn_id, RunAxis::Idle);
            return Ok(TurnOutcome::Completed {
                turn_id,
                usage: tracker.accumulated_usage,
            });
        }

        // Execute all tool calls emitted in this step (approvals first for NeedsUserConfirm,
        // then parallel execution honoring Abortable vs MustComplete cancel policies).
        let mut ready_to_run: Vec<(ProviderFunctionCall, String, Arc<dyn AgentTool>)> = Vec::new();

        for (fc, block_id, cancel_policy) in step_calls {
            let Some(tool) = inner.tools.get(&fc.name) else {
                let err_out = ToolOutput::err(format!("unknown tool `{}`", fc.name));
                persist_and_emit_tool_result(
                    &inner,
                    &mut tracker,
                    &fc,
                    &block_id,
                    cancel_policy,
                    err_out,
                    false,
                )?;
                continue;
            };

            if cancel_policy == CancelPolicy::NeedsUserConfirm {
                let request_id = format!("{}-apr-{}", turn_id, inner.next_nonce());
                let approval_block_id = format!("{}-apr-card-{}", turn_id, inner.next_nonce());
                let summary = tool.approval_summary(&fc.args);
                let args_json = fc.args.to_string();
                let ord = tracker.alloc_ord();

                let ap_req_item = ConversationItem::from_content(
                    format!("{approval_block_id}-req"),
                    turn_id.clone(),
                    ord,
                    ItemRole::System,
                    &ItemContent::ApprovalRequest {
                        request_id: request_id.clone(),
                        tool_name: fc.name.clone(),
                        summary: summary.clone(),
                        args_json: args_json.clone(),
                        block_id: Some(approval_block_id.clone()),
                    },
                    None,
                    None,
                    now_unix_ms(),
                )?;
                inner.store.append_item(&ap_req_item)?;

                tracker.tracked_approvals.push(TrackedApproval {
                    block_id: approval_block_id.clone(),
                    request_id: request_id.clone(),
                    tool_name: fc.name.clone(),
                    summary: summary.clone(),
                    args_json: args_json.clone(),
                    resolved: false,
                });

                let (tx, rx) = oneshot::channel();
                {
                    let mut map = inner
                        .pending_approvals
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    map.insert(request_id.clone(), PendingApprovalChannel { sender: tx });
                }

                let seq = inner.next_seq(&conversation_id);
                inner.emit(AgentEvent::ApprovalRequested {
                    turn_id: turn_id.clone(),
                    seq,
                    block_id: approval_block_id.clone(),
                    request_id: request_id.clone(),
                    tool_name: fc.name.clone(),
                    summary: summary.clone(),
                    args_json: args_json.clone(),
                });
                inner.update_run_axis(
                    &conversation_id,
                    &turn_id,
                    RunAxis::AwaitingApproval {
                        request_id: request_id.clone(),
                    },
                );

                let decision = tokio::select! {
                    _ = cancel_token.cancelled() => {
                        inner
                            .pending_approvals
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&request_id);
                        return finalize_interrupted(
                            &inner,
                            &mut tracker,
                            &interrupt_reason,
                            &closed_tx,
                        );
                    }
                    res = rx => res,
                };

                match decision {
                    Ok(ApprovalDecisionPayload {
                        approved: true,
                        reason,
                    }) => {
                        tracker.mark_approval_resolved(&request_id);
                        let dec_ord = tracker.alloc_ord();
                        let dec_item = ConversationItem::from_content(
                            format!("{approval_block_id}-dec"),
                            turn_id.clone(),
                            dec_ord,
                            ItemRole::System,
                            &ItemContent::ApprovalDecision {
                                request_id: request_id.clone(),
                                tool_name: fc.name.clone(),
                                status: ApprovalStatus::Approved,
                                reason: reason.clone(),
                            },
                            None,
                            None,
                            now_unix_ms(),
                        )?;
                        inner.store.append_item(&dec_item)?;

                        let seq = inner.next_seq(&conversation_id);
                        inner.emit(AgentEvent::ApprovalResolved {
                            turn_id: turn_id.clone(),
                            seq,
                            block_id: approval_block_id,
                            request_id,
                            tool_name: fc.name.clone(),
                            summary,
                            args_json,
                            status: ApprovalStatus::Approved,
                            reason,
                        });
                        ready_to_run.push((fc, block_id, tool));
                    }
                    Ok(ApprovalDecisionPayload {
                        approved: false,
                        reason,
                    }) => {
                        tracker.mark_approval_resolved(&request_id);
                        let dec_ord = tracker.alloc_ord();
                        let dec_item = ConversationItem::from_content(
                            format!("{approval_block_id}-dec"),
                            turn_id.clone(),
                            dec_ord,
                            ItemRole::System,
                            &ItemContent::ApprovalDecision {
                                request_id: request_id.clone(),
                                tool_name: fc.name.clone(),
                                status: ApprovalStatus::Denied,
                                reason: reason.clone(),
                            },
                            None,
                            None,
                            now_unix_ms(),
                        )?;
                        inner.store.append_item(&dec_item)?;

                        let seq = inner.next_seq(&conversation_id);
                        inner.emit(AgentEvent::ApprovalResolved {
                            turn_id: turn_id.clone(),
                            seq,
                            block_id: approval_block_id,
                            request_id,
                            tool_name: fc.name.clone(),
                            summary,
                            args_json,
                            status: ApprovalStatus::Denied,
                            reason: reason.clone(),
                        });

                        let denied_out = ToolOutput {
                            response: json!({
                                "denied": true,
                                "error": "Tool execution denied by user",
                                "reason": reason,
                            }),
                            is_error: true,
                        };
                        persist_and_emit_tool_result(
                            &inner,
                            &mut tracker,
                            &fc,
                            &block_id,
                            cancel_policy,
                            denied_out,
                            false,
                        )?;
                    }
                    Err(_) => {
                        // Channel dropped unexpectedly — treat as interrupted closure.
                        return finalize_interrupted(
                            &inner,
                            &mut tracker,
                            &interrupt_reason,
                            &closed_tx,
                        );
                    }
                }
            } else {
                ready_to_run.push((fc, block_id, tool));
            }
        }

        if !ready_to_run.is_empty() {
            let tool_ids: Vec<String> = ready_to_run
                .iter()
                .map(|(fc, _, _)| fc.call_id.clone())
                .collect();
            inner.update_run_axis(
                &conversation_id,
                &turn_id,
                RunAxis::ToolRunning { tool_ids },
            );

            enum ExecOutcome {
                Completed(ToolOutput),
                Aborted,
            }

            let grace = inner.config.must_complete_grace;
            let futs = ready_to_run.iter().map(|(fc, _block_id, tool)| {
                let policy = tool.cancel_policy();
                let args = fc.args.clone();
                let conv_id = conversation_id.clone();
                let t_id = turn_id.clone();
                let c_id = fc.call_id.clone();
                let turn_cancel = cancel_token.clone();
                let tool = tool.clone();

                async move {
                    if policy == CancelPolicy::MustComplete {
                        // MustComplete tools run to completion even if the turn is cancelled,
                        // persisting their real FunctionResponse before interruption closure.
                        let ctx = ToolContext {
                            conversation_id: conv_id,
                            turn_id: t_id,
                            call_id: c_id,
                            cancel_token: CancellationToken::new(),
                        };
                        match tokio::time::timeout(grace, tool.execute(args, ctx)).await {
                            Ok(Ok(output)) => ExecOutcome::Completed(output),
                            Ok(Err(err)) => ExecOutcome::Completed(ToolOutput::err(err.to_string())),
                            Err(_) => ExecOutcome::Aborted,
                        }
                    } else {
                        let ctx = ToolContext {
                            conversation_id: conv_id,
                            turn_id: t_id,
                            call_id: c_id,
                            cancel_token: turn_cancel.child_token(),
                        };
                        tokio::select! {
                            _ = turn_cancel.cancelled() => ExecOutcome::Aborted,
                            res = tool.execute(args, ctx) => match res {
                                Ok(output) => ExecOutcome::Completed(output),
                                Err(AgentError::Cancelled) => ExecOutcome::Aborted,
                                Err(err) => ExecOutcome::Completed(ToolOutput::err(err.to_string())),
                            }
                        }
                    }
                }
            });

            let outcomes = join_all(futs).await;

            // Persist all completed tool outputs (including MustComplete tools that finished
            // during cancellation) in deterministic call order before checking cancellation.
            for ((fc, block_id, tool), outcome) in ready_to_run.into_iter().zip(outcomes) {
                match outcome {
                    ExecOutcome::Completed(output) => {
                        persist_and_emit_tool_result(
                            &inner,
                            &mut tracker,
                            &fc,
                            &block_id,
                            tool.cancel_policy(),
                            output,
                            false,
                        )?;
                    }
                    ExecOutcome::Aborted => {
                        // Left unresponded so `close_interrupted_turn` synthesizes its cancelled
                        // FunctionResponse atomically.
                    }
                }
            }
        }

        if cancel_token.is_cancelled() {
            return finalize_interrupted(&inner, &mut tracker, &interrupt_reason, &closed_tx);
        }

        // Apply any queued Steer inputs at the tool step boundary before the next LLM call.
        let pending_steers = drain_steer_queue(&steer_queue);
        for steer_input in pending_steers {
            persist_and_emit_user_input(&inner, &mut tracker, &steer_input)?;
        }

        inner.update_run_axis(&conversation_id, &turn_id, RunAxis::Thinking);
    }

    let err = AgentError::Internal(format!(
        "turn `{}` exceeded maximum tool loop steps ({max_steps})",
        tracker.turn_id
    ));
    finalize_failed(&inner, &mut tracker, err)
}

fn drain_steer_queue(queue: &Arc<Mutex<VecDeque<TurnInput>>>) -> Vec<TurnInput> {
    let mut guard = queue.lock().unwrap_or_else(|p| p.into_inner());
    guard.drain(..).collect()
}

fn persist_and_emit_user_input(
    inner: &RuntimeInner,
    tracker: &mut TurnExecutionTracker,
    input: &TurnInput,
) -> Result<(), AgentError> {
    let now = now_unix_ms();
    let mut blob_refs = Vec::new();

    for part in &input.parts {
        let ord = tracker.alloc_ord();
        let item_id = format!("{}-u-{}", tracker.turn_id, inner.next_nonce());

        match part {
            ContentPart::Text { markdown } => {
                let item = ConversationItem::from_content(
                    item_id.clone(),
                    tracker.turn_id.clone(),
                    ord,
                    ItemRole::User,
                    &ItemContent::Text {
                        markdown: markdown.clone(),
                    },
                    None,
                    None,
                    now,
                )?;
                inner.store.append_item(&item)?;
                emit_completed_block(
                    inner,
                    &tracker.conversation_id,
                    &tracker.turn_id,
                    item_id,
                    BlockRole::User,
                    BlockKind::Markdown,
                    markdown.clone(),
                    None,
                );
            }
            ContentPart::ImageBlob {
                blob_id,
                mime,
                width,
                height,
                byte_len,
            } => {
                let item = ConversationItem::from_content(
                    item_id.clone(),
                    tracker.turn_id.clone(),
                    ord,
                    ItemRole::User,
                    &ItemContent::ImageRef {
                        blob_id: blob_id.clone(),
                        mime: mime.clone(),
                        width: *width,
                        height: *height,
                        byte_len: *byte_len,
                        caption: None,
                    },
                    None,
                    None,
                    now,
                )?;
                inner.store.append_item(&item)?;
                blob_refs.push(BlobRefRecord {
                    blob_id: blob_id.clone(),
                    conversation_id: tracker.conversation_id.clone(),
                    turn_id: tracker.turn_id.clone(),
                    item_id: Some(item_id.clone()),
                    created_at_ms: now,
                });
                emit_completed_block(
                    inner,
                    &tracker.conversation_id,
                    &tracker.turn_id,
                    item_id,
                    BlockRole::User,
                    BlockKind::Image,
                    String::new(),
                    Some(BlockMeta::Image {
                        blob_id: blob_id.clone(),
                        mime: mime.clone(),
                        width: *width,
                        height: *height,
                        byte_len: *byte_len,
                        caption: None,
                    }),
                );
            }
            ContentPart::AudioTranscript {
                blob_id,
                transcript,
                duration_ms,
            } => {
                let item = ConversationItem::from_content(
                    item_id.clone(),
                    tracker.turn_id.clone(),
                    ord,
                    ItemRole::User,
                    &ItemContent::AudioTranscript {
                        blob_id: blob_id.clone(),
                        transcript: transcript.clone(),
                        duration_ms: *duration_ms,
                    },
                    None,
                    None,
                    now,
                )?;
                inner.store.append_item(&item)?;
                if let Some(bid) = blob_id {
                    blob_refs.push(BlobRefRecord {
                        blob_id: bid.clone(),
                        conversation_id: tracker.conversation_id.clone(),
                        turn_id: tracker.turn_id.clone(),
                        item_id: Some(item_id.clone()),
                        created_at_ms: now,
                    });
                }
                emit_completed_block(
                    inner,
                    &tracker.conversation_id,
                    &tracker.turn_id,
                    item_id,
                    BlockRole::User,
                    BlockKind::Markdown,
                    transcript.clone(),
                    None,
                );
            }
            ContentPart::ContextRef {
                kind,
                target_id,
                label,
                span,
            } => {
                let text = match span {
                    Some(s) => format!("[{kind}: {label} ({target_id}, {s})]"),
                    None => format!("[{kind}: {label} ({target_id})]"),
                };
                let item = ConversationItem::from_content(
                    item_id.clone(),
                    tracker.turn_id.clone(),
                    ord,
                    ItemRole::User,
                    &ItemContent::Text {
                        markdown: text.clone(),
                    },
                    None,
                    None,
                    now,
                )?;
                inner.store.append_item(&item)?;
                emit_completed_block(
                    inner,
                    &tracker.conversation_id,
                    &tracker.turn_id,
                    item_id,
                    BlockRole::User,
                    BlockKind::Markdown,
                    text,
                    None,
                );
            }
            ContentPart::FileBlob {
                blob_id,
                file_name,
                mime,
                byte_len,
            } => {
                let text = format!("[Attachment: {file_name} ({mime}, {byte_len} bytes)]");
                let item = ConversationItem::from_content(
                    item_id.clone(),
                    tracker.turn_id.clone(),
                    ord,
                    ItemRole::User,
                    &ItemContent::Text {
                        markdown: text.clone(),
                    },
                    None,
                    None,
                    now,
                )?;
                inner.store.append_item(&item)?;
                blob_refs.push(BlobRefRecord {
                    blob_id: blob_id.clone(),
                    conversation_id: tracker.conversation_id.clone(),
                    turn_id: tracker.turn_id.clone(),
                    item_id: Some(item_id.clone()),
                    created_at_ms: now,
                });
                emit_completed_block(
                    inner,
                    &tracker.conversation_id,
                    &tracker.turn_id,
                    item_id,
                    BlockRole::User,
                    BlockKind::Markdown,
                    text,
                    None,
                );
            }
            _ => {}
        }
    }

    if !blob_refs.is_empty() {
        inner.store.add_blob_refs(&blob_refs)?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_completed_block(
    inner: &RuntimeInner,
    conversation_id: &str,
    turn_id: &str,
    block_id: String,
    role: BlockRole,
    kind: BlockKind,
    initial_text: String,
    meta: Option<BlockMeta>,
) {
    let seq1 = inner.next_seq(conversation_id);
    inner.emit(AgentEvent::BlockStarted {
        turn_id: turn_id.to_owned(),
        seq: seq1,
        block_id: block_id.clone(),
        role,
        kind,
        initial_text,
        meta,
    });
    let seq2 = inner.next_seq(conversation_id);
    inner.emit(AgentEvent::BlockCompleted {
        turn_id: turn_id.to_owned(),
        seq: seq2,
        block_id,
    });
}

fn close_and_persist_streaming_block(
    inner: &RuntimeInner,
    tracker: &mut TurnExecutionTracker,
    block: Option<StreamingBlockState>,
) -> Result<(), AgentError> {
    let Some(block) = block else {
        return Ok(());
    };
    let now = now_unix_ms();
    let duration_ms = now.saturating_sub(block.started_at_ms);

    if block.is_thought {
        let seq_meta = inner.next_seq(&tracker.conversation_id);
        inner.emit(AgentEvent::BlockMetaUpdated {
            turn_id: tracker.turn_id.clone(),
            seq: seq_meta,
            block_id: block.block_id.clone(),
            meta: BlockMeta::Reasoning {
                collapsed: true,
                thought_signature: block.thought_signature.clone(),
                duration_ms: Some(duration_ms),
            },
        });
    }

    let seq_done = inner.next_seq(&tracker.conversation_id);
    inner.emit(AgentEvent::BlockCompleted {
        turn_id: tracker.turn_id.clone(),
        seq: seq_done,
        block_id: block.block_id.clone(),
    });

    let ord = tracker.alloc_ord();
    let content = if block.is_thought {
        ItemContent::Thought {
            text: block.text.clone(),
            collapsed: true,
            duration_ms: Some(duration_ms),
        }
    } else {
        ItemContent::Text {
            markdown: block.text.clone(),
        }
    };
    let provider_raw_json = block.build_provider_raw_json();
    let item = ConversationItem::from_content(
        block.block_id,
        tracker.turn_id.clone(),
        ord,
        ItemRole::Model,
        &content,
        provider_raw_json,
        block.thought_signature,
        now,
    )?;
    inner.store.append_item(&item)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn persist_and_emit_tool_result(
    inner: &RuntimeInner,
    tracker: &mut TurnExecutionTracker,
    fc: &ProviderFunctionCall,
    block_id: &str,
    cancel_policy: CancelPolicy,
    output: ToolOutput,
    cancelled: bool,
) -> Result<(), AgentError> {
    let response_obj = ensure_json_object_response(output.response, output.is_error);
    let result_json = response_obj.to_string();
    let ord = tracker.alloc_ord();
    let now = now_unix_ms();

    // M1-PR0 F1 invariant: NEVER attach thoughtSignature to functionResponse items.
    let provider_raw_json = json!({
        "functionResponse": {
            "id": fc.call_id,
            "name": fc.name,
            "response": response_obj,
        }
    })
    .to_string();

    let item = ConversationItem::from_content(
        format!("{}-res-{}", tracker.turn_id, inner.next_nonce()),
        tracker.turn_id.clone(),
        ord,
        ItemRole::Tool,
        &ItemContent::FunctionResponse {
            call_id: fc.call_id.clone(),
            name: fc.name.clone(),
            response: response_obj,
            is_error: output.is_error,
            cancelled,
        },
        Some(provider_raw_json),
        None,
        now,
    )?;
    inner.store.append_item(&item)?;
    tracker.mark_call_responded(&fc.call_id);

    let seq = inner.next_seq(&tracker.conversation_id);
    inner.emit(AgentEvent::ToolCallCompleted {
        turn_id: tracker.turn_id.clone(),
        seq,
        block_id: block_id.to_owned(),
        call_id: fc.call_id.clone(),
        name: fc.name.clone(),
        args_json: fc.args.to_string(),
        result_json,
        cancel_policy,
        is_error: output.is_error,
        cancelled,
        thought_signature: fc.thought_signature.clone(),
    });
    Ok(())
}

fn finalize_interrupted(
    inner: &RuntimeInner,
    tracker: &mut TurnExecutionTracker,
    interrupt_reason: &Arc<Mutex<Option<InterruptReason>>>,
    closed_tx: &watch::Sender<Option<InterruptSummary>>,
) -> Result<TurnOutcome, AgentError> {
    let reason = interrupt_reason
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unwrap_or(InterruptReason::UserCancel);
    let now = now_unix_ms();

    let pending_calls: Vec<PendingToolCall> = tracker
        .tracked_calls
        .iter()
        .map(|c| PendingToolCall {
            call_id: c.call_id.clone(),
            name: c.name.clone(),
            cancel_policy: c.cancel_policy,
            thought_signature: c.thought_signature.clone(),
            already_responded: c.already_responded,
        })
        .collect();
    let pending_approvals: Vec<PendingApproval> = tracker
        .tracked_approvals
        .iter()
        .map(|a| PendingApproval {
            request_id: a.request_id.clone(),
            tool_name: a.tool_name.clone(),
            block_id: Some(a.block_id.clone()),
            resolved: a.resolved,
        })
        .collect();

    // M1 text-only barge-in/cancel strictly keeps `spoken_until: None`.
    let closure = close_interrupted_turn(InFlightTurnState {
        turn_id: tracker.turn_id.clone(),
        generated: tracker.generated_text.clone(),
        spoken_until: None,
        reason,
        tool_calls: pending_calls,
        approvals: pending_approvals,
        next_item_ord: tracker.next_item_ord,
        now_ms: now,
    });

    let update = TurnStatusUpdate {
        status: TurnStatus::Interrupted,
        finished_at_ms: Some(now),
        interrupted: Some(closure.interrupted_info.clone()),
        usage: tracker.accumulated_usage.clone(),
        failure_kind: None,
        failure_message: None,
    };

    inner.store.complete_interrupted_turn(
        &tracker.turn_id,
        &closure.synthetic_items,
        &update,
    )?;

    // Emit matching control-plane events for every closed approval and synthesized tool result.
    for closed_ap in &closure.closed_approvals {
        if let Some(tracked) = tracker
            .tracked_approvals
            .iter()
            .find(|a| a.request_id == closed_ap.request_id)
        {
            let seq = inner.next_seq(&tracker.conversation_id);
            inner.emit(AgentEvent::ApprovalResolved {
                turn_id: tracker.turn_id.clone(),
                seq,
                block_id: tracked.block_id.clone(),
                request_id: closed_ap.request_id.clone(),
                tool_name: closed_ap.tool_name.clone(),
                summary: tracked.summary.clone(),
                args_json: tracked.args_json.clone(),
                status: closed_ap.status,
                reason: Some(reason.as_str().to_owned()),
            });
        }
    }

    for synth in &closure.synthetic_tool_results {
        if let Some(tracked) = tracker
            .tracked_calls
            .iter()
            .find(|c| c.call_id == synth.call_id)
        {
            let seq = inner.next_seq(&tracker.conversation_id);
            inner.emit(AgentEvent::ToolCallCompleted {
                turn_id: tracker.turn_id.clone(),
                seq,
                block_id: tracked.block_id.clone(),
                call_id: synth.call_id.clone(),
                name: synth.name.clone(),
                args_json: tracked.args_json.clone(),
                result_json: synth.response.to_string(),
                cancel_policy: synth.cancel_policy,
                is_error: true,
                cancelled: true,
                thought_signature: tracked.thought_signature.clone(),
            });
        }
    }

    let seq = inner.next_seq(&tracker.conversation_id);
    inner.emit(AgentEvent::TurnInterrupted {
        turn_id: tracker.turn_id.clone(),
        seq,
        info: closure.interrupted_info.clone(),
    });
    inner.update_run_axis(&tracker.conversation_id, &tracker.turn_id, RunAxis::Idle);

    let summary = InterruptSummary {
        interrupted: true,
        turn_id: Some(tracker.turn_id.clone()),
        synthetic_tool_results: closure.synthetic_tool_results.len(),
        closed_approvals: closure.closed_approvals.len(),
        closure: Some(closure.clone()),
    };
    let _ = closed_tx.send(Some(summary));

    Ok(TurnOutcome::Interrupted {
        turn_id: tracker.turn_id.clone(),
        closure,
    })
}

fn finalize_failed(
    inner: &RuntimeInner,
    tracker: &mut TurnExecutionTracker,
    err: AgentError,
) -> Result<TurnOutcome, AgentError> {
    let kind = err.failure_kind();
    let message = err.to_string();
    let now = now_unix_ms();

    let ord = tracker.alloc_ord();
    let err_item = ConversationItem::from_content(
        format!("{}-err-{}", tracker.turn_id, inner.next_nonce()),
        tracker.turn_id.clone(),
        ord,
        ItemRole::System,
        &ItemContent::ErrorNotice {
            failure_kind: kind.clone(),
            message: message.clone(),
            retryable: kind.is_retryable(),
        },
        None,
        None,
        now,
    )?;
    inner.store.append_item(&err_item)?;

    let update = TurnStatusUpdate {
        status: TurnStatus::Failed,
        finished_at_ms: Some(now),
        interrupted: None,
        usage: tracker.accumulated_usage.clone(),
        failure_kind: Some(kind.clone()),
        failure_message: Some(message.clone()),
    };
    inner.store.update_turn_status(&tracker.turn_id, &update)?;

    let seq = inner.next_seq(&tracker.conversation_id);
    inner.emit(AgentEvent::TurnFailed {
        turn_id: tracker.turn_id.clone(),
        seq,
        kind: kind.clone(),
        message: message.clone(),
    });
    inner.update_run_axis(
        &tracker.conversation_id,
        &tracker.turn_id,
        RunAxis::Error {
            message: message.clone(),
        },
    );

    Ok(TurnOutcome::Failed {
        turn_id: tracker.turn_id.clone(),
        kind,
        message,
    })
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}
