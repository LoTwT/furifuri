//! Async headless `AgentRuntime` orchestrating multi-step LLM streaming, parallel tool
//! execution, approval gating, 3 `CancelPolicy` behaviors, `Steer` injection at tool step
//! boundaries, monotonic `AgentEvent` sequencing, orthogonal state axes, background task
//! execution, and atomic barge-in / exit interruption closure.
//!
//! Strictly collaborates with persistence via `furifuri-core` traits (`ConversationStore`,
//! `SettingsStore`, `SecretStore`, `BlobStore`) — zero dependency on `furifuri-storage`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use furifuri_core::{
    AgentEvent, ApprovalStatus, BlobRefRecord, BlobStore, BlockKind, BlockMeta, BlockRole,
    CancelPolicy, ConcurrencyPolicy, ContentPart, ControlAction, ConversationItem,
    ConversationStore, InFlightTurnState, InputAxis, InterruptReason, InterruptedTurnClosure,
    ItemContent, ItemRole, OverlayAxis, PendingApproval, PendingToolCall, RunAxis, SecretKey,
    SecretStore, SettingsStore, SpeechAxis, StateAxesSnapshot, StorageError, TaskSummary,
    TurnFailureKind, TurnInput, TurnIntent, TurnRecord, TurnStatus, TurnStatusUpdate, UsageStats,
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
    /// Grace window applied to in-flight `MustComplete` tools *only after* turn cancellation.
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

#[derive(Clone)]
struct ActiveTurnControl {
    turn_id: String,
    cancel_token: CancellationToken,
    interrupt_reason: Arc<Mutex<Option<InterruptReason>>>,
    steer_queue: Arc<Mutex<VecDeque<TurnInput>>>,
    closed_rx: watch::Receiver<Option<InterruptSummary>>,
}

struct QueuedTurnEntry {
    control: ActiveTurnControl,
    start_tx: oneshot::Sender<()>,
}

/// Single lock owning foreground turn activity, per-conversation FIFO queues, and reserved IDs
/// so transitions between turns are atomic and free of thundering-herd races.
#[derive(Default)]
struct ForegroundScheduler {
    active: HashMap<String, ActiveTurnControl>,
    queues: HashMap<String, VecDeque<QueuedTurnEntry>>,
    reserved_turn_ids: HashSet<String>,
}

struct BackgroundTaskControl {
    conversation_id: String,
    summary: TaskSummary,
    cancel_token: CancellationToken,
    interrupt_reason: Arc<Mutex<Option<InterruptReason>>>,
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
    scheduler: Mutex<ForegroundScheduler>,
    background_tasks: Mutex<HashMap<String, BackgroundTaskControl>>,
    background_order: Mutex<Vec<String>>,
    pending_approvals: Mutex<HashMap<String, PendingApprovalChannel>>,
    turn_alloc_lock: Mutex<()>,
    next_id_nonce: AtomicU64,
}

impl RuntimeInner {
    fn next_nonce(&self) -> u64 {
        self.next_id_nonce.fetch_add(1, Ordering::Relaxed)
    }

    /// Returns the next strictly monotonic sequence number for `conversation_id`.
    ///
    /// On the first access to an unregistered conversation (not explicitly reset via
    /// [`AgentRuntime::reset_conversation_epoch`]), seeds the baseline from persisted item
    /// history so emitted `seq` stays strictly greater than any hydrated `BlockSnapshot::last_seq`
    /// (`item.ord + 1`) across restarts.
    fn next_seq(&self, conversation_id: &str) -> u64 {
        {
            let mut map = self
                .conversation_seqs
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = map.get_mut(conversation_id) {
                *entry += 1;
                return *entry;
            }
        }

        let baseline = self
            .store
            .list_items(conversation_id)
            .ok()
            .map(|items| {
                let max_block_seq = items
                    .iter()
                    .map(|i| i.ord.saturating_add(1))
                    .max()
                    .unwrap_or(0);
                max_block_seq.max(items.len() as u64)
            })
            .unwrap_or(0);

        let mut map = self
            .conversation_seqs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let entry = map.entry(conversation_id.to_owned()).or_insert(baseline);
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

    /// Atomically allocates `turn_ord = max(existing.ord) + 1`, verifies `turn_id` does not
    /// already exist, and inserts `TurnRecord { status: Running, .. }`.
    fn allocate_and_start_turn(
        &self,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<TurnRecord, AgentError> {
        let _guard = self
            .turn_alloc_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        if self.store.get_turn(turn_id)?.is_some() {
            return Err(AgentError::Storage(StorageError::Conflict(format!(
                "turn `{turn_id}` already exists"
            ))));
        }

        let existing_turns = self.store.list_turns(conversation_id)?;
        let turn_ord = existing_turns
            .iter()
            .map(|t| t.ord)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let now_ms = now_unix_ms();

        let record = TurnRecord {
            id: turn_id.to_owned(),
            conversation_id: conversation_id.to_owned(),
            ord: turn_ord,
            status: TurnStatus::Running,
            started_at_ms: now_ms,
            finished_at_ms: None,
            interrupted: None,
            usage: None,
            failure_kind: None,
            failure_message: None,
        };
        self.store.start_turn(&record)?;
        Ok(record)
    }

    fn sync_background_overlay(&self, conversation_id: &str, turn_id: &str) {
        let tasks: Vec<TaskSummary> = {
            let order = self
                .background_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let map = self
                .background_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            order
                .iter()
                .filter_map(|id| map.get(id).map(|c| c.summary.clone()))
                .collect()
        };

        let snapshot = {
            let mut axes = self.axes.lock().unwrap_or_else(|p| p.into_inner());
            if tasks.is_empty() {
                if matches!(axes.overlay, OverlayAxis::BackgroundTasks { .. }) {
                    axes.overlay = OverlayAxis::None;
                }
            } else {
                axes.overlay = OverlayAxis::BackgroundTasks { tasks };
            }
            axes.clone()
        };

        let seq = self.next_seq(conversation_id);
        self.emit(AgentEvent::StateAxesChanged {
            turn_id: turn_id.to_owned(),
            seq,
            axes: snapshot,
        });
    }

    fn update_background_progress(
        &self,
        task_id: &str,
        conversation_id: &str,
        progress: Option<u8>,
    ) {
        let updated = {
            let mut map = self
                .background_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Some(ctrl) = map.get_mut(task_id) else {
                return;
            };
            ctrl.summary.progress = progress;
            ctrl.summary.clone()
        };
        let seq = self.next_seq(conversation_id);
        self.emit(AgentEvent::TaskUpdated {
            turn_id: task_id.to_owned(),
            seq,
            task: updated,
            completed: false,
        });
        self.sync_background_overlay(conversation_id, task_id);
    }

    fn finish_background_registration(&self, task_id: &str) -> Option<(String, TaskSummary)> {
        let removed = {
            let mut map = self
                .background_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            map.remove(task_id)
        };
        {
            let mut order = self
                .background_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            order.retain(|id| id != task_id);
        }
        {
            let mut sched = self.scheduler.lock().unwrap_or_else(|p| p.into_inner());
            sched.reserved_turn_ids.remove(task_id);
        }
        removed.map(|ctrl| (ctrl.conversation_id, ctrl.summary))
    }
}

/// Headless async Agent runtime coordinating LLM streaming, tools, approvals, steering,
/// orthogonal state axes, background tasks, and atomic barge-in closure.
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
                scheduler: Mutex::new(ForegroundScheduler::default()),
                background_tasks: Mutex::new(HashMap::new()),
                background_order: Mutex::new(Vec::new()),
                pending_approvals: Mutex::new(HashMap::new()),
                turn_alloc_lock: Mutex::new(()),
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
    /// a fresh conversation epoch in `UiPatchCoalescer`).
    pub fn reset_conversation_epoch(&self, conversation_id: &str) {
        self.inner.reset_seq(conversation_id);
    }

    /// Returns the currently active foreground `turn_id` for `conversation_id`, if any.
    pub fn active_turn_id(&self, conversation_id: &str) -> Option<String> {
        self.inner
            .scheduler
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active
            .get(conversation_id)
            .map(|c| c.turn_id.clone())
    }

    /// Returns all currently active background task/turn IDs.
    pub fn active_background_task_ids(&self) -> Vec<String> {
        self.inner
            .background_order
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Submits a normalized [`TurnInput`] to `conversation_id`.
    ///
    /// - `ConcurrencyPolicy::Interrupt`: atomically supersedes any active foreground turn first.
    /// - `ConcurrencyPolicy::Queue`: enqueues in a strict per-conversation FIFO queue.
    /// - `ConcurrencyPolicy::Background`: runs concurrently without clobbering foreground
    ///   `active_turns`, `RunAxis`, or foreground tool-call history adjacency, while maintaining
    ///   `OverlayAxis::BackgroundTasks` and `AgentEvent::TaskUpdated`.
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

        let now_ms = now_unix_ms();
        let turn_id = input
            .client_turn_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("turn-{}-{}", now_ms, self.inner.next_nonce()));

        // Guard against duplicate turn_id in persisted store or active/queued in-flight slots.
        if self.inner.store.get_turn(&turn_id)?.is_some() {
            return Err(AgentError::Storage(StorageError::Conflict(format!(
                "turn `{turn_id}` already exists"
            ))));
        }

        if input.concurrency_policy == ConcurrencyPolicy::Background {
            return self.spawn_background_turn(conversation_id, turn_id, input);
        }

        let cancel_token = CancellationToken::new();
        let interrupt_reason = Arc::new(Mutex::new(None));
        let steer_queue = Arc::new(Mutex::new(VecDeque::new()));
        let (closed_tx, closed_rx) = watch::channel(None);

        let control = ActiveTurnControl {
            turn_id: turn_id.clone(),
            cancel_token: cancel_token.clone(),
            interrupt_reason: interrupt_reason.clone(),
            steer_queue: steer_queue.clone(),
            closed_rx,
        };

        // Atomically claim foreground execution or register in strict FIFO queue.
        let (wait_start_rx, interrupt_target) = {
            let mut sched = self
                .inner
                .scheduler
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !sched.reserved_turn_ids.insert(turn_id.clone()) {
                return Err(AgentError::Storage(StorageError::Conflict(format!(
                    "turn `{turn_id}` is already active or queued"
                ))));
            }

            let has_active = sched.active.contains_key(&conversation_id);
            if !has_active {
                sched
                    .active
                    .insert(conversation_id.clone(), control.clone());
                (None, None)
            } else {
                let (start_tx, start_rx) = oneshot::channel();
                let entry = QueuedTurnEntry {
                    control: control.clone(),
                    start_tx,
                };
                match input.concurrency_policy {
                    ConcurrencyPolicy::Queue => {
                        sched
                            .queues
                            .entry(conversation_id.clone())
                            .or_default()
                            .push_back(entry);
                        (Some(start_rx), None)
                    }
                    ConcurrencyPolicy::Interrupt => {
                        // Place superseding turn at the front of the queue BEFORE signalling
                        // cancellation so the active turn hands foreground directly to us with
                        // zero window for another queued turn to sneak in.
                        sched
                            .queues
                            .entry(conversation_id.clone())
                            .or_default()
                            .push_front(entry);
                        let target = sched.active.get(&conversation_id).map(|c| {
                            (
                                c.cancel_token.clone(),
                                c.interrupt_reason.clone(),
                                c.closed_rx.clone(),
                            )
                        });
                        (Some(start_rx), target)
                    }
                    ConcurrencyPolicy::Background => unreachable!(),
                }
            }
        };

        // If superseding an active turn, cancel it and await its atomic closure before returning.
        if let Some((old_cancel, old_reason, mut old_closed_rx)) = interrupt_target {
            {
                let mut slot = old_reason.lock().unwrap_or_else(|p| p.into_inner());
                if slot.is_none() {
                    *slot = Some(InterruptReason::Superseded);
                }
            }
            old_cancel.cancel();
            while old_closed_rx.borrow().is_none() {
                if old_closed_rx.changed().await.is_err() {
                    break;
                }
            }
        }

        // If we already hold foreground immediately (not waiting in queue), allocate and start the
        // TurnRecord synchronously before returning TurnHandle so callers see the Running record.
        let prestarted_record = if wait_start_rx.is_none() {
            match self
                .inner
                .allocate_and_start_turn(&conversation_id, &turn_id)
            {
                Ok(rec) => Some(rec),
                Err(err) => {
                    release_foreground_slot(
                        &self.inner,
                        &conversation_id,
                        &turn_id,
                        &closed_tx,
                        None,
                    );
                    return Err(err);
                }
            }
        } else {
            None
        };

        let inner = self.inner.clone();
        let conv_id_task = conversation_id.clone();
        let turn_id_task = turn_id.clone();

        let join_handle = tokio::spawn(async move {
            // If queued, wait strictly in FIFO order for our start signal (or cancellation).
            if let Some(start_rx) = wait_start_rx {
                let cancelled_while_queued = tokio::select! {
                    _ = cancel_token.cancelled() => true,
                    res = start_rx => res.is_err(),
                };
                if cancelled_while_queued || cancel_token.is_cancelled() {
                    let reason = interrupt_reason
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .unwrap_or(InterruptReason::UserCancel);
                    let closure = close_interrupted_turn(InFlightTurnState {
                        turn_id: turn_id_task.clone(),
                        generated: String::new(),
                        spoken_until: None,
                        reason,
                        tool_calls: Vec::new(),
                        approvals: Vec::new(),
                        next_item_ord: 0,
                        now_ms: now_unix_ms(),
                    });
                    let summary = InterruptSummary {
                        interrupted: true,
                        turn_id: Some(turn_id_task.clone()),
                        synthetic_tool_results: 0,
                        closed_approvals: 0,
                        closure: Some(closure.clone()),
                    };
                    release_foreground_slot(
                        &inner,
                        &conv_id_task,
                        &turn_id_task,
                        &closed_tx,
                        Some(summary),
                    );
                    return Ok(TurnOutcome::Interrupted {
                        turn_id: turn_id_task,
                        closure,
                    });
                }
            }

            let turn_record = match prestarted_record {
                Some(rec) => rec,
                None => match inner.allocate_and_start_turn(&conv_id_task, &turn_id_task) {
                    Ok(rec) => rec,
                    Err(err) => {
                        release_foreground_slot(&inner, &conv_id_task, &turn_id_task, &closed_tx, None);
                        return Err(err);
                    }
                },
            };

            let result = execute_foreground_turn(
                inner.clone(),
                conv_id_task.clone(),
                turn_record,
                input,
                cancel_token,
                interrupt_reason,
                steer_queue,
            )
            .await;

            // Build summary from outcome, remove from `active_turns` + hand off next FIFO waiter
            // FIRST, and ONLY THEN notify `closed_tx` (R2 ordering invariant).
            let summary = match &result {
                Ok(TurnOutcome::Interrupted { turn_id, closure }) => Some(InterruptSummary {
                    interrupted: true,
                    turn_id: Some(turn_id.clone()),
                    synthetic_tool_results: closure.synthetic_tool_results.len(),
                    closed_approvals: closure.closed_approvals.len(),
                    closure: Some(closure.clone()),
                }),
                _ => None,
            };
            release_foreground_slot(
                &inner,
                &conv_id_task,
                &turn_id_task,
                &closed_tx,
                summary,
            );

            result
        });

        Ok(TurnHandle {
            conversation_id,
            turn_id,
            join_handle,
        })
    }

    fn spawn_background_turn(
        &self,
        conversation_id: String,
        turn_id: String,
        input: TurnInput,
    ) -> Result<TurnHandle, AgentError> {
        {
            let mut sched = self
                .inner
                .scheduler
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !sched.reserved_turn_ids.insert(turn_id.clone()) {
                return Err(AgentError::Storage(StorageError::Conflict(format!(
                    "turn `{turn_id}` is already active or queued"
                ))));
            }
        }

        let turn_record = match self
            .inner
            .allocate_and_start_turn(&conversation_id, &turn_id)
        {
            Ok(rec) => rec,
            Err(err) => {
                self.inner
                    .scheduler
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .reserved_turn_ids
                    .remove(&turn_id);
                return Err(err);
            }
        };

        let label = {
            let text = input.primary_text();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                format!("Background task ({turn_id})")
            } else {
                trimmed.chars().take(48).collect()
            }
        };
        let initial_summary = TaskSummary {
            task_id: turn_id.clone(),
            label,
            progress: Some(0),
        };

        let cancel_token = CancellationToken::new();
        let interrupt_reason = Arc::new(Mutex::new(None));
        let (closed_tx, closed_rx) = watch::channel(None);

        {
            let mut map = self
                .inner
                .background_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            map.insert(
                turn_id.clone(),
                BackgroundTaskControl {
                    conversation_id: conversation_id.clone(),
                    summary: initial_summary.clone(),
                    cancel_token: cancel_token.clone(),
                    interrupt_reason: interrupt_reason.clone(),
                    closed_rx,
                },
            );
        }
        {
            let mut order = self
                .inner
                .background_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            order.push(turn_id.clone());
        }

        let seq = self.inner.next_seq(&conversation_id);
        self.inner.emit(AgentEvent::TaskUpdated {
            turn_id: turn_id.clone(),
            seq,
            task: initial_summary,
            completed: false,
        });
        self.inner.sync_background_overlay(&conversation_id, &turn_id);

        let inner = self.inner.clone();
        let conv_id_task = conversation_id.clone();
        let turn_id_task = turn_id.clone();

        let join_handle = tokio::spawn(async move {
            let result = execute_background_turn(
                inner.clone(),
                conv_id_task.clone(),
                turn_record,
                input,
                cancel_token,
                interrupt_reason,
            )
            .await;

            // Remove background task registration & update OverlayAxis BEFORE sending `closed_tx`.
            if let Some((conv_id, mut summary)) = inner.finish_background_registration(&turn_id_task)
            {
                if matches!(result, Ok(TurnOutcome::Completed { .. })) {
                    summary.progress = Some(100);
                }
                let seq = inner.next_seq(&conv_id);
                inner.emit(AgentEvent::TaskUpdated {
                    turn_id: turn_id_task.clone(),
                    seq,
                    task: summary,
                    completed: true,
                });
                inner.sync_background_overlay(&conv_id, &turn_id_task);
            }

            let close_summary = match &result {
                Ok(TurnOutcome::Interrupted { turn_id, closure }) => InterruptSummary {
                    interrupted: true,
                    turn_id: Some(turn_id.clone()),
                    synthetic_tool_results: closure.synthetic_tool_results.len(),
                    closed_approvals: closure.closed_approvals.len(),
                    closure: Some(closure.clone()),
                },
                _ => InterruptSummary {
                    interrupted: false,
                    turn_id: Some(turn_id_task),
                    synthetic_tool_results: 0,
                    closed_approvals: 0,
                    closure: None,
                },
            };
            let _ = closed_tx.send(Some(close_summary));

            result
        });

        Ok(TurnHandle {
            conversation_id,
            turn_id,
            join_handle,
        })
    }

    /// Queues a `Steer` input on an active foreground turn so it takes effect at the next tool
    /// step boundary before the following LLM step.
    pub fn steer_turn(
        &self,
        conversation_id: &str,
        turn_id: &str,
        input: TurnInput,
    ) -> Result<(), AgentError> {
        let queue = {
            let sched = self
                .inner
                .scheduler
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let ctrl = sched
                .active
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

    /// Interrupts the active foreground turn in `conversation_id` (barge-in, user cancel, app
    /// quit, or superseding turn) and awaits full atomic transactional closure.
    pub async fn interrupt_turn(
        &self,
        conversation_id: &str,
        reason: InterruptReason,
    ) -> Result<InterruptSummary, AgentError> {
        let maybe_ctrl = {
            let sched = self
                .inner
                .scheduler
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            sched.active.get(conversation_id).map(|c| {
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

    /// Cancels a single active background task by `task_id` (`turn_id`) and awaits its closure.
    pub async fn cancel_background_task(
        &self,
        task_id: &str,
        reason: InterruptReason,
    ) -> Result<InterruptSummary, AgentError> {
        let maybe_ctrl = {
            let map = self
                .inner
                .background_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            map.get(task_id).map(|c| {
                (
                    c.cancel_token.clone(),
                    c.interrupt_reason.clone(),
                    c.closed_rx.clone(),
                )
            })
        };

        let Some((cancel_token, reason_slot, mut closed_rx)) = maybe_ctrl else {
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
                    turn_id: Some(task_id.to_owned()),
                    synthetic_tool_results: 0,
                    closed_approvals: 0,
                    closure: None,
                });
            }
        }
    }

    /// Atomically closes all queued foreground turns, active foreground turns, and active
    /// background tasks across all conversations with [`InterruptReason::AppQuit`].
    pub async fn shutdown(&self) -> Result<Vec<InterruptSummary>, AgentError> {
        // 1. Drain and cancel any queued foreground turns first so closing active turns won't
        //    promote queued turns during shutdown.
        let mut queued_waiters = Vec::new();
        {
            let mut sched = self
                .inner
                .scheduler
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for (_conv_id, mut q) in sched.queues.drain() {
                while let Some(entry) = q.pop_front() {
                    {
                        let mut slot = entry
                            .control
                            .interrupt_reason
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        if slot.is_none() {
                            *slot = Some(InterruptReason::AppQuit);
                        }
                    }
                    entry.control.cancel_token.cancel();
                    queued_waiters.push(entry.control.closed_rx);
                }
            }
        }

        // 2. Interrupt all active foreground turns.
        let fg_conv_ids: Vec<String> = {
            let sched = self
                .inner
                .scheduler
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            sched.active.keys().cloned().collect()
        };
        let mut summaries = Vec::new();
        for conv_id in fg_conv_ids {
            summaries.push(
                self.interrupt_turn(&conv_id, InterruptReason::AppQuit)
                    .await?,
            );
        }

        // 3. Cancel and await all active background tasks.
        let bg_task_ids: Vec<String> = {
            let order = self
                .inner
                .background_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            order.clone()
        };
        for task_id in bg_task_ids {
            let summary = self
                .cancel_background_task(&task_id, InterruptReason::AppQuit)
                .await?;
            if summary.turn_id.is_some() {
                summaries.push(summary);
            }
        }

        // 4. Wait for any cancelled queued turns to finish cleanup.
        for mut rx in queued_waiters {
            while rx.borrow().is_none() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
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

/// Releases foreground ownership for `(conversation_id, turn_id)`, promotes the next non-cancelled
/// FIFO waiter (if any), and ONLY THEN broadcasts `closed_tx` so waiting callers never observe
/// stale `active_turns` entries.
fn release_foreground_slot(
    inner: &RuntimeInner,
    conversation_id: &str,
    turn_id: &str,
    closed_tx: &watch::Sender<Option<InterruptSummary>>,
    summary: Option<InterruptSummary>,
) {
    let next_start_tx = {
        let mut sched = inner.scheduler.lock().unwrap_or_else(|p| p.into_inner());
        sched.reserved_turn_ids.remove(turn_id);
        let was_active = sched
            .active
            .get(conversation_id)
            .is_some_and(|c| c.turn_id == turn_id);
        if was_active {
            sched.active.remove(conversation_id);
        }

        if was_active || !sched.active.contains_key(conversation_id) {
            let mut promoted = None;
            if let Some(queue) = sched.queues.get_mut(conversation_id) {
                while let Some(entry) = queue.pop_front() {
                    if !entry.control.cancel_token.is_cancelled() {
                        promoted = Some(entry);
                        break;
                    }
                    // Cancelled queued entry already exiting on its own.
                }
                if queue.is_empty() {
                    sched.queues.remove(conversation_id);
                }
            }
            if let Some(entry) = promoted {
                sched
                    .active
                    .insert(conversation_id.to_owned(), entry.control);
                Some(entry.start_tx)
            } else {
                None
            }
        } else {
            None
        }
    };

    let final_summary = summary.unwrap_or_else(|| InterruptSummary {
        interrupted: false,
        turn_id: Some(turn_id.to_owned()),
        synthetic_tool_results: 0,
        closed_approvals: 0,
        closure: None,
    });
    let _ = closed_tx.send(Some(final_summary));

    if let Some(tx) = next_start_tx {
        let _ = tx.send(());
    }
}

/// Loads conversation history for `turn_record` in strict `(turn.ord ASC, item.ord ASC)` order,
/// including only prior non-running turns (`t.ord < turn_record.ord && t.status != Running`)
/// followed by `turn_record`'s own items.
///
/// This guarantees concurrent `ConcurrencyPolicy::Background` tasks and foreground turns NEVER
/// interleave items or break `model(functionCall) -> user(functionResponse)` adjacency regardless
/// of `ConversationStore` implementation ordering.
fn load_isolated_turn_history(
    store: &dyn ConversationStore,
    conversation_id: &str,
    turn_record: &TurnRecord,
) -> Result<Vec<ConversationItem>, AgentError> {
    let mut turns = store.list_turns(conversation_id)?;
    turns.sort_by_key(|t| t.ord);

    let all_items = store.list_items(conversation_id)?;
    let mut by_turn: HashMap<String, Vec<ConversationItem>> = HashMap::new();
    for item in all_items {
        by_turn.entry(item.turn_id.clone()).or_default().push(item);
    }
    for list in by_turn.values_mut() {
        list.sort_by_key(|i| i.ord);
    }

    let mut ordered = Vec::new();
    for t in &turns {
        if t.id == turn_record.id {
            continue;
        }
        if t.ord < turn_record.ord && t.status != TurnStatus::Running
            && let Some(items) = by_turn.remove(&t.id)
        {
            ordered.extend(items);
        }
    }
    if let Some(own_items) = by_turn.remove(&turn_record.id) {
        ordered.extend(own_items);
    }
    Ok(ordered)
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
    is_background: bool,
    next_item_ord: u64,
    generated_text: String,
    accumulated_usage: Option<UsageStats>,
    tracked_calls: Vec<TrackedToolCall>,
    tracked_approvals: Vec<TrackedApproval>,
}

impl TurnExecutionTracker {
    fn new(conversation_id: String, turn_id: String, is_background: bool) -> Self {
        Self {
            conversation_id,
            turn_id,
            is_background,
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

async fn execute_foreground_turn(
    inner: Arc<RuntimeInner>,
    conversation_id: String,
    turn_record: TurnRecord,
    initial_input: TurnInput,
    cancel_token: CancellationToken,
    interrupt_reason: Arc<Mutex<Option<InterruptReason>>>,
    steer_queue: Arc<Mutex<VecDeque<TurnInput>>>,
) -> Result<TurnOutcome, AgentError> {
    let mut tracker = TurnExecutionTracker::new(conversation_id.clone(), turn_record.id.clone(), false);

    let seq = inner.next_seq(&conversation_id);
    inner.emit(AgentEvent::TurnStarted {
        turn_id: turn_record.id.clone(),
        seq,
    });

    match run_turn_body(
        &inner,
        &mut tracker,
        &turn_record,
        &initial_input,
        &cancel_token,
        &interrupt_reason,
        Some(&steer_queue),
    )
    .await
    {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            if cancel_token.is_cancelled() || err.failure_kind() == TurnFailureKind::Cancelled {
                Ok(finalize_interrupted_best_effort(
                    &inner,
                    &mut tracker,
                    &interrupt_reason,
                ))
            } else {
                Ok(finalize_failed_best_effort(&inner, &mut tracker, err))
            }
        }
    }
}

async fn execute_background_turn(
    inner: Arc<RuntimeInner>,
    conversation_id: String,
    turn_record: TurnRecord,
    initial_input: TurnInput,
    cancel_token: CancellationToken,
    interrupt_reason: Arc<Mutex<Option<InterruptReason>>>,
) -> Result<TurnOutcome, AgentError> {
    let mut tracker = TurnExecutionTracker::new(conversation_id, turn_record.id.clone(), true);

    match run_turn_body(
        &inner,
        &mut tracker,
        &turn_record,
        &initial_input,
        &cancel_token,
        &interrupt_reason,
        None,
    )
    .await
    {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            if cancel_token.is_cancelled() || err.failure_kind() == TurnFailureKind::Cancelled {
                Ok(finalize_interrupted_best_effort(
                    &inner,
                    &mut tracker,
                    &interrupt_reason,
                ))
            } else {
                Ok(finalize_failed_best_effort(&inner, &mut tracker, err))
            }
        }
    }
}

enum SlotToolResult {
    Immediate(ToolOutput),
    PendingRun,
    Aborted,
}

#[allow(clippy::too_many_arguments)]
async fn run_turn_body(
    inner: &RuntimeInner,
    tracker: &mut TurnExecutionTracker,
    turn_record: &TurnRecord,
    initial_input: &TurnInput,
    cancel_token: &CancellationToken,
    interrupt_reason: &Arc<Mutex<Option<InterruptReason>>>,
    steer_queue: Option<&Arc<Mutex<VecDeque<TurnInput>>>>,
) -> Result<TurnOutcome, AgentError> {
    let conversation_id = tracker.conversation_id.clone();
    let turn_id = tracker.turn_id.clone();

    persist_and_emit_user_input(inner, tracker, initial_input)?;
    if !tracker.is_background {
        inner.update_run_axis(&conversation_id, &turn_id, RunAxis::Thinking);
    }

    let max_steps = inner.config.max_tool_steps.max(1);
    for step in 0..max_steps {
        if cancel_token.is_cancelled() {
            return Ok(finalize_interrupted_best_effort(
                inner,
                tracker,
                interrupt_reason,
            ));
        }

        if tracker.is_background {
            let pct = ((step * 80) / max_steps).min(80) as u8;
            inner.update_background_progress(&turn_id, &conversation_id, Some(pct.max(10)));
        }

        let settings = inner.settings.load_settings()?;
        let api_key = inner.secrets.get_secret(SecretKey::GeminiApiKey)?;
        let history_items =
            load_isolated_turn_history(inner.store.as_ref(), &conversation_id, turn_record)?;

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

        let mut stream = inner
            .provider
            .stream_turn(request, cancel_token.clone())
            .await?;

        let mut active_block: Option<StreamingBlockState> = None;
        let mut step_calls: Vec<(ProviderFunctionCall, String, CancelPolicy)> = Vec::new();
        let mut step_usage: Option<UsageStats> = None;

        loop {
            let next_ev = tokio::select! {
                _ = cancel_token.cancelled() => {
                    let _ = close_and_persist_streaming_block(inner, tracker, active_block.take());
                    return Ok(finalize_interrupted_best_effort(
                        inner,
                        tracker,
                        interrupt_reason,
                    ));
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
                        close_and_persist_streaming_block(inner, tracker, active_block.take())?;
                    }
                    match active_block.as_mut() {
                        None => {
                            let block_id = format!("{}-thought-{}", turn_id, inner.next_nonce());
                            if !tracker.is_background {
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
                            }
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
                                if !tracker.is_background {
                                    let seq = inner.next_seq(&conversation_id);
                                    inner.emit(AgentEvent::BlockDelta {
                                        turn_id: turn_id.clone(),
                                        seq,
                                        block_id: block.block_id.clone(),
                                        delta: text,
                                    });
                                }
                            }
                            if let Some(raw) = provider_raw_json {
                                block.raw_parts.push(raw);
                            }
                            if let Some(sig) = thought_signature {
                                block.thought_signature = Some(sig.clone());
                                if !tracker.is_background {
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
                }
                Ok(ProviderStreamEvent::TextDelta {
                    text,
                    provider_raw_json,
                    thought_signature,
                }) => {
                    if active_block.as_ref().is_some_and(|b| b.is_thought) {
                        close_and_persist_streaming_block(inner, tracker, active_block.take())?;
                    }
                    if !tracker.is_background {
                        let is_streaming = matches!(
                            inner.axes.lock().unwrap_or_else(|p| p.into_inner()).run,
                            RunAxis::Streaming
                        );
                        if !is_streaming {
                            inner.update_run_axis(&conversation_id, &turn_id, RunAxis::Streaming);
                        }
                    }
                    tracker.generated_text.push_str(&text);

                    match active_block.as_mut() {
                        None => {
                            let block_id = format!("{}-text-{}", turn_id, inner.next_nonce());
                            if !tracker.is_background {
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
                            }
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
                                if !tracker.is_background {
                                    let seq = inner.next_seq(&conversation_id);
                                    inner.emit(AgentEvent::BlockDelta {
                                        turn_id: turn_id.clone(),
                                        seq,
                                        block_id: block.block_id.clone(),
                                        delta: text,
                                    });
                                }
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
                    close_and_persist_streaming_block(inner, tracker, active_block.take())?;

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

                    if !tracker.is_background {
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
                    }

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
                    close_and_persist_streaming_block(inner, tracker, active_block.take())?;
                }
                Err(err) => {
                    let _ = close_and_persist_streaming_block(inner, tracker, active_block.take());
                    return Err(err);
                }
            }
        }

        close_and_persist_streaming_block(inner, tracker, active_block.take())?;
        if let Some(u) = step_usage {
            tracker.add_usage(u);
        }

        if cancel_token.is_cancelled() {
            return Ok(finalize_interrupted_best_effort(
                inner,
                tracker,
                interrupt_reason,
            ));
        }

        if step_calls.is_empty() {
            if let Some(q) = steer_queue {
                let pending_steers = drain_steer_queue(q);
                if !pending_steers.is_empty() {
                    for steer_input in pending_steers {
                        persist_and_emit_user_input(inner, tracker, &steer_input)?;
                    }
                    if !tracker.is_background {
                        inner.update_run_axis(&conversation_id, &turn_id, RunAxis::Thinking);
                    }
                    continue;
                }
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

            if !tracker.is_background {
                let seq = inner.next_seq(&conversation_id);
                inner.emit(AgentEvent::TurnCompleted {
                    turn_id: turn_id.clone(),
                    seq,
                    usage: tracker.accumulated_usage.clone(),
                });
                inner.update_run_axis(&conversation_id, &turn_id, RunAxis::Idle);
            }
            return Ok(TurnOutcome::Completed {
                turn_id,
                usage: tracker.accumulated_usage.clone(),
            });
        }

        // [R1] Collect unknown tools, approval decisions, and parallel tool execution outcomes
        // into index-aligned slots matching `step_calls` declaration order, then persist and emit
        // all `FunctionResponse` items in strict original order.
        let mut slot_results: Vec<Option<SlotToolResult>> =
            (0..step_calls.len()).map(|_| None).collect();
        let mut ready_to_run: Vec<(usize, Arc<dyn AgentTool>)> = Vec::new();

        for (idx, (fc, _block_id, cancel_policy)) in step_calls.iter().enumerate() {
            let Some(tool) = inner.tools.get(&fc.name) else {
                slot_results[idx] = Some(SlotToolResult::Immediate(ToolOutput::err(format!(
                    "unknown tool `{}`",
                    fc.name
                ))));
                continue;
            };

            if *cancel_policy == CancelPolicy::NeedsUserConfirm {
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

                if !tracker.is_background {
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
                }

                let decision = tokio::select! {
                    _ = cancel_token.cancelled() => {
                        inner
                            .pending_approvals
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&request_id);
                        return Ok(finalize_interrupted_best_effort(
                            inner,
                            tracker,
                            interrupt_reason,
                        ));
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

                        if !tracker.is_background {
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
                        }
                        slot_results[idx] = Some(SlotToolResult::PendingRun);
                        ready_to_run.push((idx, tool));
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

                        if !tracker.is_background {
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
                        }

                        let denied_out = ToolOutput {
                            response: json!({
                                "denied": true,
                                "error": "Tool execution denied by user",
                                "reason": reason,
                            }),
                            is_error: true,
                        };
                        slot_results[idx] = Some(SlotToolResult::Immediate(denied_out));
                    }
                    Err(_) => {
                        return Ok(finalize_interrupted_best_effort(
                            inner,
                            tracker,
                            interrupt_reason,
                        ));
                    }
                }
            } else {
                slot_results[idx] = Some(SlotToolResult::PendingRun);
                ready_to_run.push((idx, tool));
            }
        }

        if !ready_to_run.is_empty() {
            if !tracker.is_background {
                let tool_ids: Vec<String> = ready_to_run
                    .iter()
                    .map(|(idx, _)| step_calls[*idx].0.call_id.clone())
                    .collect();
                inner.update_run_axis(
                    &conversation_id,
                    &turn_id,
                    RunAxis::ToolRunning { tool_ids },
                );
            }

            let grace = inner.config.must_complete_grace;
            let futs = ready_to_run.iter().map(|(idx, tool)| {
                let idx = *idx;
                let fc = &step_calls[idx].0;
                let policy = tool.cancel_policy();
                let args = fc.args.clone();
                let conv_id = conversation_id.clone();
                let t_id = turn_id.clone();
                let c_id = fc.call_id.clone();
                let turn_cancel = cancel_token.clone();
                let tool = tool.clone();

                async move {
                    let outcome = if policy == CancelPolicy::MustComplete {
                        // [R3] Normal execution has NO grace timeout; `must_complete_grace` is
                        // applied ONLY after `turn_cancel.cancelled()` fires.
                        let ctx = ToolContext {
                            conversation_id: conv_id,
                            turn_id: t_id,
                            call_id: c_id,
                            cancel_token: CancellationToken::new(),
                        };
                        let mut tool_fut = tool.execute(args, ctx);
                        tokio::select! {
                            res = &mut tool_fut => match res {
                                Ok(output) => SlotToolResult::Immediate(output),
                                Err(err) => SlotToolResult::Immediate(ToolOutput::err(err.to_string())),
                            },
                            _ = turn_cancel.cancelled() => {
                                match tokio::time::timeout(grace, tool_fut).await {
                                    Ok(Ok(output)) => SlotToolResult::Immediate(output),
                                    Ok(Err(err)) => SlotToolResult::Immediate(ToolOutput::err(err.to_string())),
                                    Err(_) => SlotToolResult::Aborted,
                                }
                            }
                        }
                    } else {
                        let ctx = ToolContext {
                            conversation_id: conv_id,
                            turn_id: t_id,
                            call_id: c_id,
                            cancel_token: turn_cancel.child_token(),
                        };
                        tokio::select! {
                            _ = turn_cancel.cancelled() => SlotToolResult::Aborted,
                            res = tool.execute(args, ctx) => match res {
                                Ok(output) => SlotToolResult::Immediate(output),
                                // [R3] Only treat `AgentError::Cancelled` as aborted when the turn
                                // itself is actually cancelled; otherwise close with an error result.
                                Err(AgentError::Cancelled) if turn_cancel.is_cancelled() => SlotToolResult::Aborted,
                                Err(err) => SlotToolResult::Immediate(ToolOutput::err(err.to_string())),
                            }
                        }
                    };
                    (idx, outcome)
                }
            });

            for (idx, outcome) in join_all(futs).await {
                slot_results[idx] = Some(outcome);
            }
        }

        // [R1 + R3] Persist and broadcast all tool results strictly in `step_calls` order.
        let turn_cancelled = cancel_token.is_cancelled();
        for ((fc, block_id, cancel_policy), slot) in step_calls.into_iter().zip(slot_results) {
            match slot {
                Some(SlotToolResult::Immediate(output)) => {
                    persist_and_emit_tool_result(
                        inner,
                        tracker,
                        &fc,
                        &block_id,
                        cancel_policy,
                        output,
                        false,
                    )?;
                }
                Some(SlotToolResult::Aborted) | Some(SlotToolResult::PendingRun) | None => {
                    if !turn_cancelled {
                        persist_and_emit_tool_result(
                            inner,
                            tracker,
                            &fc,
                            &block_id,
                            cancel_policy,
                            ToolOutput::err("tool execution did not produce a result"),
                            false,
                        )?;
                    }
                    // When `turn_cancelled`, leave unresponded so `finalize_interrupted_best_effort`
                    // synthesizes its cancelled FunctionResponse atomically.
                }
            }
        }

        if cancel_token.is_cancelled() {
            return Ok(finalize_interrupted_best_effort(
                inner,
                tracker,
                interrupt_reason,
            ));
        }

        // Apply any queued Steer inputs at the tool step boundary before the next LLM call.
        if let Some(q) = steer_queue {
            for steer_input in drain_steer_queue(q) {
                persist_and_emit_user_input(inner, tracker, &steer_input)?;
            }
        }

        if !tracker.is_background {
            inner.update_run_axis(&conversation_id, &turn_id, RunAxis::Thinking);
        }
    }

    Err(AgentError::Internal(format!(
        "turn `{turn_id}` exceeded maximum tool loop steps ({max_steps})"
    )))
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
                if !tracker.is_background {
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
                if !tracker.is_background {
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
                if !tracker.is_background {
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
                if !tracker.is_background {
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
                if !tracker.is_background {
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

    if !tracker.is_background {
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
    }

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
        None,
        None,
        now,
    )?;
    inner.store.append_item(&item)?;
    tracker.mark_call_responded(&fc.call_id);

    if !tracker.is_background {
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
    }
    Ok(())
}

/// Best-effort atomic interruption closure: persists synthetic items + `TurnStatus::Interrupted`
/// via `store.complete_interrupted_turn`, and unconditionally converges foreground events and
/// `RunAxis::Idle`.
fn finalize_interrupted_best_effort(
    inner: &RuntimeInner,
    tracker: &mut TurnExecutionTracker,
    interrupt_reason: &Arc<Mutex<Option<InterruptReason>>>,
) -> TurnOutcome {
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

    let _ = inner.store.complete_interrupted_turn(
        &tracker.turn_id,
        &closure.synthetic_items,
        &update,
    );

    if !tracker.is_background {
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
    }

    TurnOutcome::Interrupted {
        turn_id: tracker.turn_id.clone(),
        closure,
    }
}

/// [R4] Best-effort failure convergence: persists `ErrorNotice` + `TurnStatus::Failed` when
/// storage is available, and UNCONDITIONALLY emits `AgentEvent::TurnFailed` + `RunAxis::Error`
/// for foreground turns so memory axes and event streams can never stay hung in `Thinking`.
fn finalize_failed_best_effort(
    inner: &RuntimeInner,
    tracker: &mut TurnExecutionTracker,
    err: AgentError,
) -> TurnOutcome {
    let kind = err.failure_kind();
    let message = err.to_string();
    let now = now_unix_ms();

    let ord = tracker.alloc_ord();
    if let Ok(err_item) = ConversationItem::from_content(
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
    ) {
        let _ = inner.store.append_item(&err_item);
    }

    let update = TurnStatusUpdate {
        status: TurnStatus::Failed,
        finished_at_ms: Some(now),
        interrupted: None,
        usage: tracker.accumulated_usage.clone(),
        failure_kind: Some(kind.clone()),
        failure_message: Some(message.clone()),
    };
    let _ = inner.store.update_turn_status(&tracker.turn_id, &update);

    if !tracker.is_background {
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
    }

    TurnOutcome::Failed {
        turn_id: tracker.turn_id.clone(),
        kind,
        message,
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}
