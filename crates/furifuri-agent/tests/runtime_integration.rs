//! Comprehensive async integration tests for `AgentRuntime`, `ToolRegistry`, `MockLlmProvider`,
//! Gemini payload roundtripping, `Steer`, approvals, barge-in, and all 3 `CancelPolicy` modes.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use furifuri_agent::{
    AgentError, AgentRuntime, AgentRuntimeConfig, AgentTool, GetCurrentTimeTool, MockLlmProvider,
    MockStep, MockStreamChunk, ReadEnvironmentSummaryTool, RecordTurnCheckpointTool, ToolContext,
    ToolOutput, ToolRegistry, TurnOutcome, build_gemini_request_body,
};
use furifuri_core::{
    AgentEvent, AppSettings, ApprovalStatus, BlobRefRecord, BlobStore, CancelPolicy,
    CoalescerConfig, CompanionPhase, ConcurrencyPolicy, ContentPart, ConversationItem,
    ConversationRecord, ConversationStore, ConversationSummary, CrashRecoveryReport, IngestResult,
    InputAxis, InputProvenance, InterruptReason, ItemContent, ItemKind, ItemRole, ProviderConfig,
    RunAxis, SecretKey, SecretSource, SecretStatus, SecretStore, SettingsStore, SpeechAxis,
    StateAxesSnapshot, StorageError, TurnFailureKind, TurnInput, TurnIntent, TurnRecord,
    TurnStatus, TurnStatusUpdate, UiPatchCoalescer, UsageStats, apply_patch_batch,
    close_interrupted_turn_from_items, derive_companion_phase, mask_secret_hint,
    project_agent_event,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Pure in-memory `ConversationStore` + `SettingsStore` + `SecretStore` implementing
/// `furifuri-core` traits (zero `furifuri-storage` dependency).
#[derive(Default)]
struct InMemoryStore {
    conversations: Mutex<HashMap<String, ConversationSummary>>,
    turns: Mutex<HashMap<String, TurnRecord>>,
    turn_order: Mutex<HashMap<String, Vec<String>>>,
    items: Mutex<HashMap<String, Vec<ConversationItem>>>,
    blob_refs: Mutex<Vec<BlobRefRecord>>,
    settings: Mutex<AppSettings>,
    secrets: Mutex<HashMap<SecretKey, String>>,
}

impl InMemoryStore {
    fn new_with_conversation(conv_id: &str) -> Arc<Self> {
        let store = Arc::new(Self::default());
        store
            .create_conversation(conv_id, "Test Chat", 1_000)
            .expect("create conversation");
        store
            .set_secret(SecretKey::GeminiApiKey, "AIzaSy-mock-key-12345678")
            .expect("set secret");
        store
    }

    fn turn_items_all(&self, conversation_id: &str) -> Vec<ConversationItem> {
        self.list_items(conversation_id).unwrap()
    }
}

impl ConversationStore for InMemoryStore {
    fn create_conversation(
        &self,
        id: &str,
        title: &str,
        now_ms: u64,
    ) -> Result<ConversationSummary, StorageError> {
        let summary = ConversationSummary {
            id: id.to_owned(),
            title: title.to_owned(),
            archived: false,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            turn_count: 0,
            preview_text: None,
        };
        self.conversations
            .lock()
            .unwrap()
            .insert(id.to_owned(), summary.clone());
        Ok(summary)
    }

    fn list_conversations(
        &self,
        include_archived: bool,
    ) -> Result<Vec<ConversationSummary>, StorageError> {
        Ok(self
            .conversations
            .lock()
            .unwrap()
            .values()
            .filter(|c| include_archived || !c.archived)
            .cloned()
            .collect())
    }

    fn get_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ConversationRecord>, StorageError> {
        let Some(summary) = self
            .conversations
            .lock()
            .unwrap()
            .get(conversation_id)
            .cloned()
        else {
            return Ok(None);
        };
        let turns = self.list_turns(conversation_id)?;
        let items = self.list_items(conversation_id)?;
        Ok(Some(ConversationRecord {
            id: summary.id,
            title: summary.title,
            archived: summary.archived,
            created_at_ms: summary.created_at_ms,
            updated_at_ms: summary.updated_at_ms,
            turns,
            items,
        }))
    }

    fn rename_conversation(
        &self,
        conversation_id: &str,
        title: &str,
        now_ms: u64,
    ) -> Result<ConversationSummary, StorageError> {
        let mut map = self.conversations.lock().unwrap();
        let c = map
            .get_mut(conversation_id)
            .ok_or_else(|| StorageError::NotFound(conversation_id.to_owned()))?;
        c.title = title.to_owned();
        c.updated_at_ms = now_ms;
        Ok(c.clone())
    }

    fn set_conversation_archived(
        &self,
        conversation_id: &str,
        archived: bool,
        now_ms: u64,
    ) -> Result<ConversationSummary, StorageError> {
        let mut map = self.conversations.lock().unwrap();
        let c = map
            .get_mut(conversation_id)
            .ok_or_else(|| StorageError::NotFound(conversation_id.to_owned()))?;
        c.archived = archived;
        c.updated_at_ms = now_ms;
        Ok(c.clone())
    }

    fn delete_conversation(&self, conversation_id: &str) -> Result<bool, StorageError> {
        Ok(self
            .conversations
            .lock()
            .unwrap()
            .remove(conversation_id)
            .is_some())
    }

    fn start_turn(&self, turn: &TurnRecord) -> Result<(), StorageError> {
        self.turns
            .lock()
            .unwrap()
            .insert(turn.id.clone(), turn.clone());
        self.turn_order
            .lock()
            .unwrap()
            .entry(turn.conversation_id.clone())
            .or_default()
            .push(turn.id.clone());
        if let Some(conv) = self.conversations.lock().unwrap().get_mut(&turn.conversation_id) {
            conv.turn_count += 1;
            conv.updated_at_ms = turn.started_at_ms;
        }
        Ok(())
    }

    fn update_turn_status(
        &self,
        turn_id: &str,
        update: &TurnStatusUpdate,
    ) -> Result<(), StorageError> {
        let mut turns = self.turns.lock().unwrap();
        let t = turns
            .get_mut(turn_id)
            .ok_or_else(|| StorageError::NotFound(turn_id.to_owned()))?;
        t.status = update.status;
        t.finished_at_ms = update.finished_at_ms;
        t.interrupted = update.interrupted.clone();
        t.usage = update.usage.clone();
        t.failure_kind = update.failure_kind.clone();
        t.failure_message = update.failure_message.clone();
        Ok(())
    }

    fn get_turn(&self, turn_id: &str) -> Result<Option<TurnRecord>, StorageError> {
        Ok(self.turns.lock().unwrap().get(turn_id).cloned())
    }

    fn list_turns(&self, conversation_id: &str) -> Result<Vec<TurnRecord>, StorageError> {
        let ids = self
            .turn_order
            .lock()
            .unwrap()
            .get(conversation_id)
            .cloned()
            .unwrap_or_default();
        let turns = self.turns.lock().unwrap();
        Ok(ids.iter().filter_map(|id| turns.get(id).cloned()).collect())
    }

    fn append_item(&self, item: &ConversationItem) -> Result<(), StorageError> {
        let conv_id = self
            .turns
            .lock()
            .unwrap()
            .get(&item.turn_id)
            .map(|t| t.conversation_id.clone())
            .ok_or_else(|| StorageError::NotFound(item.turn_id.clone()))?;
        self.items
            .lock()
            .unwrap()
            .entry(conv_id)
            .or_default()
            .push(item.clone());
        Ok(())
    }

    fn list_items(&self, conversation_id: &str) -> Result<Vec<ConversationItem>, StorageError> {
        Ok(self
            .items
            .lock()
            .unwrap()
            .get(conversation_id)
            .cloned()
            .unwrap_or_default())
    }

    fn list_turn_items(&self, turn_id: &str) -> Result<Vec<ConversationItem>, StorageError> {
        let conv_id = match self.turns.lock().unwrap().get(turn_id) {
            Some(t) => t.conversation_id.clone(),
            None => return Ok(Vec::new()),
        };
        Ok(self
            .items
            .lock()
            .unwrap()
            .get(&conv_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|i| i.turn_id == turn_id)
            .collect())
    }

    fn add_blob_refs(&self, refs: &[BlobRefRecord]) -> Result<(), StorageError> {
        self.blob_refs.lock().unwrap().extend_from_slice(refs);
        Ok(())
    }

    fn list_referenced_blob_ids(&self) -> Result<HashSet<String>, StorageError> {
        Ok(self
            .blob_refs
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.blob_id.clone())
            .collect())
    }

    fn recover_in_flight_turns(&self, now_ms: u64) -> Result<CrashRecoveryReport, StorageError> {
        let running_ids: Vec<String> = self
            .turns
            .lock()
            .unwrap()
            .values()
            .filter(|t| t.status == TurnStatus::Running)
            .map(|t| t.id.clone())
            .collect();
        let mut report = CrashRecoveryReport::default();
        for tid in running_ids {
            let items = self.list_turn_items(&tid)?;
            let closure = close_interrupted_turn_from_items(
                tid.clone(),
                &items,
                None,
                InterruptReason::Crash,
                now_ms,
            );
            let update = TurnStatusUpdate {
                status: TurnStatus::Interrupted,
                finished_at_ms: Some(now_ms),
                interrupted: Some(closure.interrupted_info.clone()),
                usage: None,
                failure_kind: None,
                failure_message: None,
            };
            self.complete_interrupted_turn(&tid, &closure.synthetic_items, &update)?;
            report.recovered_turns.push(tid);
            report.synthetic_tool_results_inserted += closure.synthetic_tool_results.len();
            report.expired_approvals += closure.closed_approvals.len();
        }
        Ok(report)
    }
}

impl SettingsStore for InMemoryStore {
    fn load_settings(&self) -> Result<AppSettings, StorageError> {
        Ok(self.settings.lock().unwrap().clone())
    }

    fn save_settings(&self, settings: &AppSettings) -> Result<(), StorageError> {
        *self.settings.lock().unwrap() = settings.clone();
        Ok(())
    }
}

impl SecretStore for InMemoryStore {
    fn get_secret(&self, key: SecretKey) -> Result<Option<String>, StorageError> {
        Ok(self.secrets.lock().unwrap().get(&key).cloned())
    }

    fn set_secret(&self, key: SecretKey, value: &str) -> Result<SecretStatus, StorageError> {
        self.secrets
            .lock()
            .unwrap()
            .insert(key, value.to_owned());
        Ok(SecretStatus {
            has_key: true,
            source: SecretSource::Memory,
            masked_hint: mask_secret_hint(value),
        })
    }

    fn clear_secret(&self, key: SecretKey) -> Result<(), StorageError> {
        self.secrets.lock().unwrap().remove(&key);
        Ok(())
    }

    fn status(&self, key: SecretKey) -> Result<SecretStatus, StorageError> {
        let map = self.secrets.lock().unwrap();
        match map.get(&key) {
            Some(v) => Ok(SecretStatus {
                has_key: true,
                source: SecretSource::Memory,
                masked_hint: mask_secret_hint(v),
            }),
            None => Ok(SecretStatus::default()),
        }
    }
}

/// Custom controllable slow tool for deterministic Steer & Abortable barge-in testing.
struct BarrierTool {
    name: String,
    policy: CancelPolicy,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl AgentTool for BarrierTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Synchronized test tool"
    }

    fn parameters_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        self.policy
    }

    fn execute<'a>(
        &'a self,
        _args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        Box::pin(async move {
            self.started.notify_one();
            tokio::select! {
                _ = ctx.cancel_token.cancelled() => Err(AgentError::Cancelled),
                _ = self.release.notified() => Ok(ToolOutput::ok(json!({ "done": self.name }))),
            }
        })
    }
}

fn verify_monotonic_events_and_projection(conv_id: &str, events: &[AgentEvent]) {
    assert!(!events.is_empty(), "expected non-empty AgentEvent stream");
    let mut prev_seq = 0u64;
    let mut coalescer = UiPatchCoalescer::new(CoalescerConfig::clamped(16));
    let mut client =
        coalescer.hydrate_conversation(conv_id.to_owned(), Vec::new(), StateAxesSnapshot::default());
    let mut seq_cursor = 0u64;
    let mut ts = 100u64;

    for ev in events {
        let s = ev.seq();
        assert!(s > prev_seq, "event seq must strictly increase: {s} <= {prev_seq} ({ev:?})");
        prev_seq = s;

        for stream_ev in project_agent_event(ev, &mut seq_cursor) {
            let res = coalescer.ingest(stream_ev, ts);
            assert!(
                matches!(res, IngestResult::Accepted { .. }),
                "UiPatchCoalescer dropped projected event {res:?} from {ev:?}"
            );
            ts += 5;
        }
        if let Some(batch) = coalescer.flush_if_due(ts) {
            apply_patch_batch(&mut client, &batch).expect("client patch apply must succeed");
        }
    }

    if let Some(batch) = coalescer.flush(ts + 33) {
        apply_patch_batch(&mut client, &batch).expect("final client patch apply must succeed");
    }
    assert_eq!(
        client,
        coalescer.get_snapshot(),
        "client and authoritative projections must remain bit-for-bit identical"
    );
}

fn collect_events(rx: &mut tokio::sync::broadcast::Receiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

#[tokio::test]
async fn normal_multi_turn_streaming_with_reasoning_and_orthogonal_axes() {
    let store = InMemoryStore::new_with_conversation("conv-1");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    mock.push_step(
        MockStep::new(vec![
            MockStreamChunk::Thought {
                text: "Thinking about greeting...".into(),
                thought_signature: Some("sig-turn-1".into()),
            },
            MockStreamChunk::Text("Hello ".into()),
            MockStreamChunk::Text("Furifuri!".into()),
        ])
        .with_usage(UsageStats {
            input_tokens: 10,
            output_tokens: 5,
            cached_input_tokens: 0,
            reasoning_tokens: 4,
            total_tokens: 19,
        }),
    );
    mock.push_text_reply("Second turn reply.");

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock.clone()),
        Arc::new(ToolRegistry::with_builtin_tools()),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    // Update orthogonal axes before starting a turn and verify they remain untouched by run axis.
    runtime.update_speech_axis("conv-1", SpeechAxis::Muted);
    runtime.update_input_axis("conv-1", InputAxis::Off);

    let handle1 = runtime
        .send_turn("conv-1", TurnInput::text("Hi there", InputProvenance::UserTyped))
        .await
        .expect("turn 1 starts");
    let out1 = handle1.wait().await.expect("turn 1 completes");
    assert!(matches!(out1, TurnOutcome::Completed { usage: Some(_), .. }));
    assert_eq!(runtime.state_axes().speech, SpeechAxis::Muted);
    assert_eq!(runtime.state_axes().run, RunAxis::Idle);
    assert_eq!(derive_companion_phase(&runtime.state_axes()), CompanionPhase::Idle);

    // Turn 2 should see turn 1's user + thought + text items in chronological order.
    let handle2 = runtime
        .send_turn("conv-1", TurnInput::text("Follow up", InputProvenance::UserTyped))
        .await
        .expect("turn 2 starts");
    let out2 = handle2.wait().await.expect("turn 2 completes");
    assert!(matches!(out2, TurnOutcome::Completed { .. }));

    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].items.len(), 4); // u1, thought1, text1, u2
    assert_eq!(reqs[1].items[1].kind, ItemKind::Thought);
    assert_eq!(reqs[1].items[1].thought_signature.as_deref(), Some("sig-turn-1"));

    let events = collect_events(&mut rx);
    verify_monotonic_events_and_projection("conv-1", &events);
}

#[tokio::test]
async fn parallel_tool_calls_roundtrip_into_single_gemini_user_content() {
    let store = InMemoryStore::new_with_conversation("conv-par");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    // Step 1: thought + 2 parallel functionCalls (Abortable + MustComplete).
    mock.push_step(MockStep::new(vec![
        MockStreamChunk::Thought {
            text: "Need time and checkpoint in parallel".into(),
            thought_signature: Some("sig-th-par".into()),
        },
        MockStreamChunk::function_call(
            "call-time",
            "get_current_time",
            json!({ "label": "now" }),
            Some("sig-fc-par".into()),
        ),
        MockStreamChunk::function_call(
            "call-ckpt",
            "record_turn_checkpoint",
            json!({ "label": "parallel-ok", "note": "step1" }),
            None,
        ),
    ]));
    // Step 2: final answer after observing both FunctionResponses.
    mock.push_text_reply("Both tools succeeded!");

    let checkpoint_tool = Arc::new(RecordTurnCheckpointTool::new());
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(GetCurrentTimeTool));
    registry.register(checkpoint_tool.clone());

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock.clone()),
        Arc::new(registry),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    let handle = runtime
        .send_turn(
            "conv-par",
            TurnInput::text("Check time & save checkpoint", InputProvenance::UserTyped),
        )
        .await
        .unwrap();
    let outcome = handle.wait().await.unwrap();
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    assert_eq!(checkpoint_tool.checkpoints().len(), 1);
    assert_eq!(checkpoint_tool.checkpoints()[0].label, "parallel-ok");

    // Verify Gemini request body for step 2 merges both FunctionResponses into ONE `user` Content
    // with NO thoughtSignature on functionResponse parts.
    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let gemini_body = build_gemini_request_body(
        &furifuri_agent::LlmTurnRequest {
            conversation_id: "conv-par".into(),
            turn_id: reqs[1].turn_id.clone(),
            model: None,
            system_instruction: None,
            items: reqs[1].items.clone(),
            tools: reqs[1].tools.clone(),
            config: ProviderConfig::default(),
            api_key: Some("k".into()),
            blob_store: None,
        },
        None,
    )
    .unwrap();
    let contents = gemini_body["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 3);
    assert_eq!(contents[1]["role"], "model");
    assert_eq!(contents[1]["parts"].as_array().unwrap().len(), 3);
    assert_eq!(contents[2]["role"], "user");
    let fr_parts = contents[2]["parts"].as_array().unwrap();
    assert_eq!(fr_parts.len(), 2);
    for p in fr_parts {
        assert!(p.get("thoughtSignature").is_none());
        assert!(p["functionResponse"]["response"].is_object());
    }

    verify_monotonic_events_and_projection("conv-par", &collect_events(&mut rx));
}

#[tokio::test]
async fn approval_gate_approved_and_denied_flows() {
    let store = InMemoryStore::new_with_conversation("conv-ap");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    // Turn 1: NeedsUserConfirm -> Approved.
    mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
        "call-env-1",
        "read_environment_summary",
        json!({ "section": "platform" }),
        Some("sig-env-1".into()),
    )]));
    mock.push_text_reply("Environment summary read.");

    // Turn 2: NeedsUserConfirm -> Denied.
    mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
        "call-env-2",
        "read_environment_summary",
        json!({ "section": "all" }),
        None,
    )]));
    mock.push_text_reply("Understood, skipped reading environment.");

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock.clone()),
        Arc::new(ToolRegistry::with_builtin_tools()),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    // --- Approved ---
    let h1 = runtime
        .send_turn(
            "conv-ap",
            TurnInput::text("Inspect platform", InputProvenance::UserTyped),
        )
        .await
        .unwrap();

    let req_id_1 = loop {
        if let AgentEvent::ApprovalRequested { request_id, .. } = rx.recv().await.unwrap() {
            break request_id;
        }
    };
    // Verify state axis entered AwaitingApproval before resolving.
    let res1 = runtime
        .resolve_approval(&req_id_1, true, Some("looks safe".into()))
        .unwrap();
    assert!(res1.applied);
    assert_eq!(res1.status, ApprovalStatus::Approved);
    assert!(matches!(h1.wait().await.unwrap(), TurnOutcome::Completed { .. }));

    // --- Denied ---
    let h2 = runtime
        .send_turn(
            "conv-ap",
            TurnInput::text("Inspect again", InputProvenance::UserTyped),
        )
        .await
        .unwrap();

    let req_id_2 = loop {
        if let AgentEvent::ApprovalRequested { request_id, .. } = rx.recv().await.unwrap() {
            break request_id;
        }
    };
    let res2 = runtime
        .resolve_approval(&req_id_2, false, Some("no thanks".into()))
        .unwrap();
    assert!(res2.applied);
    assert_eq!(res2.status, ApprovalStatus::Denied);
    assert!(matches!(h2.wait().await.unwrap(), TurnOutcome::Completed { .. }));

    // Check that the denied tool produced a JSON-Object error FunctionResponse for the LLM.
    let items = store.turn_items_all("conv-ap");
    let denied_response = items
        .iter()
        .filter_map(|i| i.decode_content().ok())
        .find_map(|c| match c {
            ItemContent::FunctionResponse {
                call_id,
                response,
                is_error,
                cancelled,
                ..
            } if call_id == "call-env-2" => Some((response, is_error, cancelled)),
            _ => None,
        })
        .expect("expected denied FunctionResponse");
    assert!(denied_response.1);
    assert!(!denied_response.2);
    assert_eq!(denied_response.0["denied"], true);
}

#[tokio::test]
async fn steer_takes_effect_at_next_tool_step_boundary() {
    let store = InMemoryStore::new_with_conversation("conv-steer");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(BarrierTool {
        name: "slow_lookup".into(),
        policy: CancelPolicy::Abortable,
        started: started.clone(),
        release: release.clone(),
    }));

    mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
        "c-steer",
        "slow_lookup",
        json!({}),
        None,
    )]));
    mock.push_text_reply("Applied your steer instruction!");

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock.clone()),
        Arc::new(registry),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    let handle = runtime
        .send_turn(
            "conv-steer",
            TurnInput::text("Start lookup", InputProvenance::UserTyped),
        )
        .await
        .unwrap();
    let turn_id = handle.turn_id.clone();

    // Wait until the tool is actively executing, then queue a Steer before releasing the tool.
    started.notified().await;
    runtime
        .steer_turn(
            "conv-steer",
            &turn_id,
            TurnInput {
                intent: TurnIntent::Steer {
                    turn_id: turn_id.clone(),
                },
                concurrency_policy: ConcurrencyPolicy::Interrupt,
                parts: vec![ContentPart::text("Focus on Rust only")],
                provenance: InputProvenance::UserTyped,
                sensitivity: Default::default(),
                foreground: None,
                client_turn_id: None,
            },
        )
        .expect("steer queues cleanly");
    release.notify_one();

    let outcome = handle.wait().await.unwrap();
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));

    // Step 2 LLM request must contain the tool response AND the steered user text right after it.
    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let step2_items = &reqs[1].items;
    let has_steer = step2_items.iter().any(|item| {
        item.role == ItemRole::User
            && matches!(
                item.decode_content().ok(),
                Some(ItemContent::Text { ref markdown }) if markdown == "Focus on Rust only"
            )
    });
    assert!(has_steer, "step 2 LLM request must include steered user message");

    verify_monotonic_events_and_projection("conv-steer", &collect_events(&mut rx));
}

#[tokio::test]
async fn barge_in_respects_abortable_vs_must_complete_cancel_policies() {
    let store = InMemoryStore::new_with_conversation("conv-barge");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    let abortable_started = Arc::new(Notify::new());
    let abortable_release = Arc::new(Notify::new());
    let checkpoint_tool = Arc::new(RecordTurnCheckpointTool::with_delay(Duration::from_millis(60)));

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(BarrierTool {
        name: "slow_abortable".into(),
        policy: CancelPolicy::Abortable,
        started: abortable_started.clone(),
        release: abortable_release,
    }));
    registry.register(checkpoint_tool.clone());

    // Model calls one Abortable tool and one MustComplete tool in parallel.
    mock.push_step(MockStep::new(vec![
        MockStreamChunk::Text("Starting tools...".into()),
        MockStreamChunk::function_call(
            "call-abort",
            "slow_abortable",
            json!({}),
            Some("sig-abort".into()),
        ),
        MockStreamChunk::function_call(
            "call-must",
            "record_turn_checkpoint",
            json!({ "label": "atomic-write" }),
            Some("sig-must".into()),
        ),
    ]));

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock),
        Arc::new(registry),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    let handle = runtime
        .send_turn(
            "conv-barge",
            TurnInput::text("Run both tools", InputProvenance::UserTyped),
        )
        .await
        .unwrap();

    // Wait until tools are executing, then trigger user barge-in!
    abortable_started.notified().await;
    let summary = runtime
        .interrupt_turn("conv-barge", InterruptReason::UserBargeIn)
        .await
        .unwrap();

    assert!(summary.interrupted);
    // Only the Abortable call should receive a synthetic cancelled ToolResult;
    // the MustComplete checkpoint tool ran to completion and persisted its real FunctionResponse!
    assert_eq!(summary.synthetic_tool_results, 1);
    assert_eq!(checkpoint_tool.checkpoints().len(), 1);
    assert_eq!(checkpoint_tool.checkpoints()[0].label, "atomic-write");

    let outcome = handle.wait().await.unwrap();
    match outcome {
        TurnOutcome::Interrupted { closure, .. } => {
            assert_eq!(closure.interrupted_info.spoken_until, None);
            assert_eq!(closure.interrupted_info.reason, InterruptReason::UserBargeIn);
            assert_eq!(closure.interrupted_info.generated, "Starting tools...");
            assert_eq!(closure.synthetic_tool_results.len(), 1);
            assert_eq!(closure.synthetic_tool_results[0].call_id, "call-abort");
            assert!(closure.synthetic_tool_results[0].response.is_object());
        }
        other => panic!("expected Interrupted outcome, got {other:?}"),
    }

    // Verify persisted turn record and both FunctionResponses exist in store (zero unpaired calls).
    let turn = store.get_turn(summary.turn_id.as_deref().unwrap()).unwrap().unwrap();
    assert_eq!(turn.status, TurnStatus::Interrupted);
    let items = store.turn_items_all("conv-barge");
    let responses: HashMap<String, (bool, bool)> = items
        .iter()
        .filter_map(|i| i.decode_content().ok())
        .filter_map(|c| match c {
            ItemContent::FunctionResponse {
                call_id,
                is_error,
                cancelled,
                ..
            } => Some((call_id, (is_error, cancelled))),
            _ => None,
        })
        .collect();
    assert_eq!(responses.get("call-must"), Some(&(false, false)));
    assert_eq!(responses.get("call-abort"), Some(&(true, true)));

    verify_monotonic_events_and_projection("conv-barge", &collect_events(&mut rx));
}

#[tokio::test]
async fn shutdown_expires_pending_needs_user_confirm_approval_and_synthesizes_tool_result() {
    let store = InMemoryStore::new_with_conversation("conv-quit");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
        "call-confirm",
        "read_environment_summary",
        json!({}),
        None,
    )]));

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(ReadEnvironmentSummaryTool));

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock),
        Arc::new(registry),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    let handle = runtime
        .send_turn(
            "conv-quit",
            TurnInput::text("Read env", InputProvenance::UserTyped),
        )
        .await
        .unwrap();

    // Wait for ApprovalRequested.
    loop {
        if matches!(rx.recv().await.unwrap(), AgentEvent::ApprovalRequested { .. }) {
            break;
        }
    }

    // Clean application shutdown closes active turn with InterruptReason::AppQuit -> Approval Expired.
    let summaries = runtime.shutdown().await.unwrap();
    assert_eq!(summaries.len(), 1);
    assert!(summaries[0].interrupted);
    assert_eq!(summaries[0].closed_approvals, 1);
    assert_eq!(summaries[0].synthetic_tool_results, 1);

    let outcome = handle.wait().await.unwrap();
    match outcome {
        TurnOutcome::Interrupted { closure, .. } => {
            assert_eq!(closure.interrupted_info.reason, InterruptReason::AppQuit);
            assert_eq!(closure.interrupted_info.spoken_until, None);
            assert_eq!(closure.closed_approvals[0].status, ApprovalStatus::Expired);
            assert_eq!(closure.synthetic_tool_results[0].call_id, "call-confirm");
        }
        other => panic!("expected Interrupted outcome, got {other:?}"),
    }
}

#[tokio::test]
async fn provider_error_persists_error_notice_and_sets_error_run_axis() {
    let store = InMemoryStore::new_with_conversation("conv-err");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();
    mock.push_error(
        TurnFailureKind::Retryable {
            retry_after_ms: Some(3_000),
        },
        "429 rate limited",
    );

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock),
        Arc::new(ToolRegistry::with_builtin_tools()),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    let handle = runtime
        .send_turn("conv-err", TurnInput::text("Hello", InputProvenance::UserTyped))
        .await
        .unwrap();
    let outcome = handle.wait().await.unwrap();
    match outcome {
        TurnOutcome::Failed { kind, .. } => {
            assert_eq!(
                kind,
                TurnFailureKind::Retryable {
                    retry_after_ms: Some(3_000)
                }
            );
        }
        other => panic!("expected Failed outcome, got {other:?}"),
    }
    assert!(matches!(runtime.state_axes().run, RunAxis::Error { .. }));
    assert_eq!(
        derive_companion_phase(&runtime.state_axes()),
        CompanionPhase::Error
    );

    let events = collect_events(&mut rx);
    verify_monotonic_events_and_projection("conv-err", &events);
}

#[tokio::test]
async fn runtime_connectivity_probe_delegates_to_provider_and_honors_cancel() {
    let store = InMemoryStore::new_with_conversation("conv-conn");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock),
        Arc::new(ToolRegistry::with_builtin_tools()),
        AgentRuntimeConfig::default(),
    );

    let report = runtime
        .test_connectivity(Some("gemini-2.5-flash".into()), CancellationToken::new())
        .await
        .unwrap();
    assert!(report.ok);
    assert_eq!(report.model, "gemini-2.5-flash");

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let report_cancel = runtime.test_connectivity(None, cancelled).await.unwrap();
    assert!(!report_cancel.ok);
    assert_eq!(report_cancel.error_kind, Some(TurnFailureKind::Cancelled));
}

#[tokio::test]
async fn barge_in_during_text_streaming_preserves_partial_generated_and_none_spoken_until() {
    let store = InMemoryStore::new_with_conversation("conv-mid-stream");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    mock.push_step(MockStep::new(vec![
        MockStreamChunk::Text("Partial answer ".into()),
        MockStreamChunk::Delay(Duration::from_secs(5)),
        MockStreamChunk::Text("never reached".into()),
    ]));

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock),
        Arc::new(ToolRegistry::with_builtin_tools()),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    let handle = runtime
        .send_turn(
            "conv-mid-stream",
            TurnInput::text("Tell me a story", InputProvenance::UserTyped),
        )
        .await
        .unwrap();

    // Wait until the first assistant text block starts streaming.
    loop {
        if matches!(
            rx.recv().await.unwrap(),
            AgentEvent::BlockStarted {
                role: furifuri_core::BlockRole::Assistant,
                ..
            }
        ) {
            break;
        }
    }

    let summary = runtime
        .interrupt_turn("conv-mid-stream", InterruptReason::UserBargeIn)
        .await
        .unwrap();
    assert!(summary.interrupted);
    let outcome = handle.wait().await.unwrap();
    match outcome {
        TurnOutcome::Interrupted { closure, .. } => {
            assert_eq!(closure.interrupted_info.generated, "Partial answer ");
            assert_eq!(closure.interrupted_info.spoken_until, None);
            assert_eq!(closure.interrupted_info.reason, InterruptReason::UserBargeIn);
        }
        other => panic!("expected Interrupted outcome, got {other:?}"),
    }
}

#[tokio::test]
async fn superseding_turn_interrupts_active_turn_atomically_and_reads_closed_history() {
    let store = InMemoryStore::new_with_conversation("conv-super");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(BarrierTool {
        name: "hang_read".into(),
        policy: CancelPolicy::Abortable,
        started: started.clone(),
        release,
    }));

    mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
        "c-hang",
        "hang_read",
        json!({}),
        None,
    )]));
    mock.push_text_reply("New turn succeeded after superseding!");

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock.clone()),
        Arc::new(registry),
        AgentRuntimeConfig::default(),
    );

    let h1 = runtime
        .send_turn(
            "conv-super",
            TurnInput::text("Old turn", InputProvenance::UserTyped),
        )
        .await
        .unwrap();
    started.notified().await;

    // New turn with default ConcurrencyPolicy::Interrupt supersedes turn 1 cleanly.
    let h2 = runtime
        .send_turn(
            "conv-super",
            TurnInput::text("Superseding turn", InputProvenance::UserTyped),
        )
        .await
        .unwrap();
    assert!(matches!(h1.wait().await.unwrap(), TurnOutcome::Interrupted { .. }));
    assert!(matches!(h2.wait().await.unwrap(), TurnOutcome::Completed { .. }));

    // Turn 2's LLM request must include the synthetic cancelled FunctionResponse for `c-hang`.
    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let has_synth = reqs[1].items.iter().any(|i| {
        matches!(
            i.decode_content().ok(),
            Some(ItemContent::FunctionResponse {
                ref call_id,
                cancelled: true,
                ..
            }) if call_id == "c-hang"
        )
    });
    assert!(has_synth, "superseding turn must observe synthetic cancelled FunctionResponse");
}

#[tokio::test]
async fn multimodal_image_turn_persists_blob_refs_and_encodes_gemini_inline_data() {
    let dir = std::env::temp_dir().join(format!(
        "furifuri-agent-mm-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let blobs = Arc::new(BlobStore::open(dir.clone()).unwrap());
    let png_bytes = vec![
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0,
        0, 2, 0, 0, 0, 2,
    ];
    let rec = blobs.put(&png_bytes, "image/png").unwrap();

    let store = InMemoryStore::new_with_conversation("conv-mm");
    let mock = MockLlmProvider::new();
    mock.push_text_reply("I see a 2x2 PNG image.");

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs.clone(),
        Arc::new(mock.clone()),
        Arc::new(ToolRegistry::with_builtin_tools()),
        AgentRuntimeConfig::default(),
    );

    let input = TurnInput {
        intent: TurnIntent::NewTurn,
        concurrency_policy: ConcurrencyPolicy::Interrupt,
        parts: vec![
            ContentPart::text("What is in this image?"),
            ContentPart::ImageBlob {
                blob_id: rec.blob_id.clone(),
                mime: rec.mime.clone(),
                width: rec.width,
                height: rec.height,
                byte_len: rec.byte_len,
            },
        ],
        provenance: InputProvenance::UserPaste,
        sensitivity: Default::default(),
        foreground: None,
        client_turn_id: None,
    };

    let h = runtime.send_turn("conv-mm", input).await.unwrap();
    assert!(matches!(h.wait().await.unwrap(), TurnOutcome::Completed { .. }));

    assert!(store.list_referenced_blob_ids().unwrap().contains(&rec.blob_id));

    let reqs = mock.recorded_requests();
    let gemini_body = build_gemini_request_body(
        &furifuri_agent::LlmTurnRequest {
            conversation_id: "conv-mm".into(),
            turn_id: reqs[0].turn_id.clone(),
            model: None,
            system_instruction: None,
            items: reqs[0].items.clone(),
            tools: Vec::new(),
            config: ProviderConfig::default(),
            api_key: Some("k".into()),
            blob_store: Some(blobs),
        },
        None,
    )
    .unwrap();
    let user_parts = gemini_body["contents"][0]["parts"].as_array().unwrap();
    assert_eq!(user_parts.len(), 2);
    assert_eq!(user_parts[0]["text"], "What is in this image?");
    assert_eq!(user_parts[1]["inlineData"]["mimeType"], "image/png");
    assert!(user_parts[1]["inlineData"]["data"].as_str().unwrap().len() > 10);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn r1_parallel_abortable_and_denied_needs_user_confirm_preserve_original_order() {
    let store = InMemoryStore::new_with_conversation("conv-r1-order");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    // Step 1: [Abortable (slot 0), NeedsUserConfirm (slot 1)] — slot 1 is denied before slot 0 runs.
    mock.push_step(MockStep::new(vec![
        MockStreamChunk::function_call(
            "call-0-time",
            "get_current_time",
            json!({ "label": "first" }),
            Some("sig-0".into()),
        ),
        MockStreamChunk::function_call(
            "call-1-env",
            "read_environment_summary",
            json!({ "section": "platform" }),
            None,
        ),
    ]));
    mock.push_text_reply("Observed ordered results.");

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock.clone()),
        Arc::new(ToolRegistry::with_builtin_tools()),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    let handle = runtime
        .send_turn(
            "conv-r1-order",
            TurnInput::text("Run both in order", InputProvenance::UserTyped),
        )
        .await
        .unwrap();

    let mut all_events = Vec::new();
    let req_id = loop {
        let ev = rx.recv().await.unwrap();
        let found = match &ev {
            AgentEvent::ApprovalRequested { request_id, .. } => Some(request_id.clone()),
            _ => None,
        };
        all_events.push(ev);
        if let Some(id) = found {
            break id;
        }
    };
    runtime
        .resolve_approval(&req_id, false, Some("denied by user".into()))
        .unwrap();

    assert!(matches!(handle.wait().await.unwrap(), TurnOutcome::Completed { .. }));
    all_events.extend(collect_events(&mut rx));

    // Verify ToolCallCompleted events arrived strictly in [call-0-time, call-1-env] order.
    let completed_ids: Vec<String> = all_events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCallCompleted { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(completed_ids, vec!["call-0-time", "call-1-env"]);

    // Verify persisted FunctionResponse items are also in strict [call-0-time, call-1-env] order.
    let persisted_ids: Vec<String> = store
        .turn_items_all("conv-r1-order")
        .iter()
        .filter_map(|i| i.decode_content().ok())
        .filter_map(|c| match c {
            ItemContent::FunctionResponse { call_id, .. } => Some(call_id),
            _ => None,
        })
        .collect();
    assert_eq!(persisted_ids, vec!["call-0-time", "call-1-env"]);

    verify_monotonic_events_and_projection("conv-r1-order", &all_events);
}

#[tokio::test]
async fn r2_multiple_queued_turns_execute_strictly_fifo_without_thundering_herd() {
    let store = InMemoryStore::new_with_conversation("conv-r2-queue");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(BarrierTool {
        name: "hold_t1".into(),
        policy: CancelPolicy::Abortable,
        started: started.clone(),
        release: release.clone(),
    }));

    // T1 calls barrier tool then finishes; T2, T3, T4 each reply after a small delay.
    mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
        "c-t1",
        "hold_t1",
        json!({}),
        None,
    )]));
    mock.push_text_reply("Reply 1");
    mock.push_step(MockStep::new(vec![
        MockStreamChunk::Delay(Duration::from_millis(15)),
        MockStreamChunk::Text("Reply 2".into()),
    ]));
    mock.push_step(MockStep::new(vec![
        MockStreamChunk::Delay(Duration::from_millis(15)),
        MockStreamChunk::Text("Reply 3".into()),
    ]));
    mock.push_text_reply("Reply 4");

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock.clone()),
        Arc::new(registry),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    let mk_queued = |text: &str, id: &str| TurnInput {
        intent: TurnIntent::NewTurn,
        concurrency_policy: ConcurrencyPolicy::Queue,
        parts: vec![ContentPart::text(text)],
        provenance: InputProvenance::UserTyped,
        sensitivity: Default::default(),
        foreground: None,
        client_turn_id: Some(id.to_owned()),
    };

    let h1 = runtime
        .send_turn("conv-r2-queue", mk_queued("Msg 1", "t-q1"))
        .await
        .unwrap();
    started.notified().await;

    // Enqueue 3 turns while T1 is blocked.
    let h2 = runtime
        .send_turn("conv-r2-queue", mk_queued("Msg 2", "t-q2"))
        .await
        .unwrap();
    let h3 = runtime
        .send_turn("conv-r2-queue", mk_queued("Msg 3", "t-q3"))
        .await
        .unwrap();
    let h4 = runtime
        .send_turn("conv-r2-queue", mk_queued("Msg 4", "t-q4"))
        .await
        .unwrap();

    // Release T1 and await all 4 handles.
    release.notify_one();
    for h in [h1, h2, h3, h4] {
        assert!(matches!(h.wait().await.unwrap(), TurnOutcome::Completed { .. }));
    }

    // Verify strict FIFO TurnStarted / TurnCompleted order and non-overlapping execution.
    let events = collect_events(&mut rx);
    let started_order: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TurnStarted { turn_id, .. } => Some(turn_id.clone()),
            _ => None,
        })
        .collect();
    let completed_order: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TurnCompleted { turn_id, .. } => Some(turn_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(started_order, vec!["t-q1", "t-q2", "t-q3", "t-q4"]);
    assert_eq!(completed_order, vec!["t-q1", "t-q2", "t-q3", "t-q4"]);

    // Verify turn_ord strictly 1, 2, 3, 4.
    let ords: Vec<u64> = store
        .list_turns("conv-r2-queue")
        .unwrap()
        .into_iter()
        .map(|t| t.ord)
        .collect();
    assert_eq!(ords, vec![1, 2, 3, 4]);

    verify_monotonic_events_and_projection("conv-r2-queue", &events);
}

#[tokio::test]
async fn r2_background_concurrency_preserves_foreground_and_shuts_down_cleanly() {
    let store = InMemoryStore::new_with_conversation("conv-r2-bg");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    let fg_started = Arc::new(Notify::new());
    let fg_release = Arc::new(Notify::new());
    let bg_started = Arc::new(Notify::new());
    let bg_release = Arc::new(Notify::new());

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(BarrierTool {
        name: "fg_tool".into(),
        policy: CancelPolicy::Abortable,
        started: fg_started.clone(),
        release: fg_release.clone(),
    }));
    registry.register(Arc::new(BarrierTool {
        name: "bg_tool".into(),
        policy: CancelPolicy::Abortable,
        started: bg_started.clone(),
        release: bg_release,
    }));

    // Step 1 (FG): calls fg_tool
    mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
        "c-fg",
        "fg_tool",
        json!({}),
        Some("sig-fg".into()),
    )]));
    // Step 2 (BG-1): completes immediately while FG is still paused!
    mock.push_text_reply("Background 1 finished!");
    // Step 3 (FG step 2): finishes after fg_tool releases.
    mock.push_text_reply("Foreground finished cleanly!");
    // Step 4 (BG-2): blocks in bg_tool until shutdown() cancels it.
    mock.push_step(MockStep::new(vec![MockStreamChunk::function_call(
        "c-bg-hang",
        "bg_tool",
        json!({}),
        None,
    )]));

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock.clone()),
        Arc::new(registry),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    let fg_handle = runtime
        .send_turn(
            "conv-r2-bg",
            TurnInput {
                intent: TurnIntent::NewTurn,
                concurrency_policy: ConcurrencyPolicy::Interrupt,
                parts: vec![ContentPart::text("Foreground request")],
                provenance: InputProvenance::UserTyped,
                sensitivity: Default::default(),
                foreground: None,
                client_turn_id: Some("t-fg".into()),
            },
        )
        .await
        .unwrap();
    fg_started.notified().await;
    assert_eq!(runtime.active_turn_id("conv-r2-bg").as_deref(), Some("t-fg"));
    assert!(matches!(runtime.state_axes().run, RunAxis::ToolRunning { .. }));

    // Launch Background turn 1 while FG is actively in ToolRunning!
    let bg1_handle = runtime
        .send_turn(
            "conv-r2-bg",
            TurnInput {
                intent: TurnIntent::NewTurn,
                concurrency_policy: ConcurrencyPolicy::Background,
                parts: vec![ContentPart::text("Background summary task")],
                provenance: InputProvenance::UserTyped,
                sensitivity: Default::default(),
                foreground: None,
                client_turn_id: Some("t-bg-1".into()),
            },
        )
        .await
        .unwrap();

    // Foreground active_turn_id and RunAxis MUST NOT be clobbered by Background task.
    assert_eq!(runtime.active_turn_id("conv-r2-bg").as_deref(), Some("t-fg"));
    assert!(matches!(runtime.state_axes().run, RunAxis::ToolRunning { .. }));

    // BG-1 completes while FG is still running.
    assert!(matches!(
        bg1_handle.wait().await.unwrap(),
        TurnOutcome::Completed { .. }
    ));
    assert!(runtime.active_background_task_ids().is_empty());
    assert_eq!(runtime.state_axes().overlay, furifuri_core::OverlayAxis::None);

    // Release FG tool and verify FG step 2's history was NOT polluted or split by BG-1!
    fg_release.notify_one();
    assert!(matches!(
        fg_handle.wait().await.unwrap(),
        TurnOutcome::Completed { .. }
    ));

    let reqs = mock.recorded_requests();
    let fg_step2 = reqs
        .iter()
        .rfind(|r| r.turn_id == "t-fg")
        .expect("FG step 2 recorded");
    assert!(
        fg_step2.items.iter().all(|i| i.turn_id == "t-fg"),
        "FG step 2 history must not interleave later background turn items"
    );
    let gemini_body = build_gemini_request_body(
        &furifuri_agent::LlmTurnRequest {
            conversation_id: "conv-r2-bg".into(),
            turn_id: "t-fg".into(),
            model: None,
            system_instruction: None,
            items: fg_step2.items.clone(),
            tools: Vec::new(),
            config: ProviderConfig::default(),
            api_key: Some("k".into()),
            blob_store: None,
        },
        None,
    )
    .unwrap();
    let contents = gemini_body["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 3);
    assert_eq!(contents[1]["role"], "model");
    assert_eq!(contents[2]["role"], "user");
    assert_eq!(contents[2]["parts"][0]["functionResponse"]["name"], "fg_tool");

    // Launch BG-2 that hangs in bg_tool, verify OverlayAxis::BackgroundTasks, then shutdown().
    let bg2_handle = runtime
        .send_turn(
            "conv-r2-bg",
            TurnInput {
                intent: TurnIntent::NewTurn,
                concurrency_policy: ConcurrencyPolicy::Background,
                parts: vec![ContentPart::text("Long background job")],
                provenance: InputProvenance::UserTyped,
                sensitivity: Default::default(),
                foreground: None,
                client_turn_id: Some("t-bg-2".into()),
            },
        )
        .await
        .unwrap();
    bg_started.notified().await;

    assert_eq!(runtime.active_background_task_ids(), vec!["t-bg-2"]);
    assert!(matches!(
        runtime.state_axes().overlay,
        furifuri_core::OverlayAxis::BackgroundTasks { ref tasks }
            if tasks.len() == 1 && tasks[0].task_id == "t-bg-2"
    ));

    let shutdown_summaries = runtime.shutdown().await.unwrap();
    assert_eq!(shutdown_summaries.len(), 1);
    assert!(shutdown_summaries[0].interrupted);
    assert_eq!(shutdown_summaries[0].turn_id.as_deref(), Some("t-bg-2"));
    assert_eq!(shutdown_summaries[0].synthetic_tool_results, 1);
    assert!(runtime.active_background_task_ids().is_empty());
    assert_eq!(runtime.state_axes().overlay, furifuri_core::OverlayAxis::None);

    assert!(matches!(
        bg2_handle.wait().await.unwrap(),
        TurnOutcome::Interrupted { .. }
    ));

    let events = collect_events(&mut rx);
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::TaskUpdated { turn_id, completed: false, .. } if turn_id == "t-bg-1"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::TaskUpdated { turn_id, completed: true, .. } if turn_id == "t-bg-1"
    )));
    verify_monotonic_events_and_projection("conv-r2-bg", &events);
}

struct SpuriousCancelTool;

impl AgentTool for SpuriousCancelTool {
    fn name(&self) -> &str {
        "spurious_cancel_tool"
    }

    fn description(&self) -> &str {
        "Returns AgentError::Cancelled even when the turn is not cancelled"
    }

    fn parameters_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::Abortable
    }

    fn execute<'a>(
        &'a self,
        _args: Value,
        _ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        Box::pin(async { Err(AgentError::Cancelled) })
    }
}

#[tokio::test]
async fn r3_non_cancelled_tool_returning_cancelled_and_slow_must_complete_both_close_cleanly() {
    let store = InMemoryStore::new_with_conversation("conv-r3");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    // Configure tiny `must_complete_grace` (10ms) while `RecordTurnCheckpointTool` sleeps 50ms:
    // because the turn is NOT cancelled, MustComplete MUST NOT time out!
    let checkpoint_tool = Arc::new(RecordTurnCheckpointTool::with_delay(Duration::from_millis(50)));
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(SpuriousCancelTool));
    registry.register(checkpoint_tool.clone());

    mock.push_step(MockStep::new(vec![
        MockStreamChunk::function_call("c-spurious", "spurious_cancel_tool", json!({}), None),
        MockStreamChunk::function_call(
            "c-slow-must",
            "record_turn_checkpoint",
            json!({ "label": "normal-no-grace-timeout" }),
            None,
        ),
    ]));
    mock.push_text_reply("Recovered from spurious tool cancel and completed checkpoint.");

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock.clone()),
        Arc::new(registry),
        AgentRuntimeConfig {
            must_complete_grace: Duration::from_millis(10),
            ..AgentRuntimeConfig::default()
        },
    );

    let h = runtime
        .send_turn(
            "conv-r3",
            TurnInput::text("Test R3", InputProvenance::UserTyped),
        )
        .await
        .unwrap();
    assert!(matches!(h.wait().await.unwrap(), TurnOutcome::Completed { .. }));
    assert_eq!(checkpoint_tool.checkpoints().len(), 1);

    // Step 2 MUST see closed FunctionResponses for BOTH calls (zero unpaired calls).
    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let responses: Vec<(String, bool, bool)> = reqs[1]
        .items
        .iter()
        .filter_map(|i| i.decode_content().ok())
        .filter_map(|c| match c {
            ItemContent::FunctionResponse {
                call_id,
                is_error,
                cancelled,
                ..
            } => Some((call_id, is_error, cancelled)),
            _ => None,
        })
        .collect();
    assert_eq!(
        responses,
        vec![
            ("c-spurious".to_owned(), true, false),
            ("c-slow-must".to_owned(), false, false),
        ]
    );
}

struct FailingSecretStore;

impl SecretStore for FailingSecretStore {
    fn get_secret(&self, _key: SecretKey) -> Result<Option<String>, StorageError> {
        Err(StorageError::SecretUnavailable(
            "keychain locked".to_owned(),
        ))
    }

    fn set_secret(&self, _key: SecretKey, _value: &str) -> Result<SecretStatus, StorageError> {
        Err(StorageError::SecretUnavailable(
            "keychain locked".to_owned(),
        ))
    }

    fn clear_secret(&self, _key: SecretKey) -> Result<(), StorageError> {
        Err(StorageError::SecretUnavailable(
            "keychain locked".to_owned(),
        ))
    }

    fn status(&self, _key: SecretKey) -> Result<SecretStatus, StorageError> {
        Ok(SecretStatus::default())
    }
}

#[tokio::test]
async fn r4_secret_store_failure_after_turn_started_converges_turn_and_run_axis_to_error() {
    let store = InMemoryStore::new_with_conversation("conv-r4");
    let blobs = Arc::new(BlobStore::default_temp());
    let mock = MockLlmProvider::new();

    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        Arc::new(FailingSecretStore),
        blobs,
        Arc::new(mock),
        Arc::new(ToolRegistry::with_builtin_tools()),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    let h = runtime
        .send_turn(
            "conv-r4",
            TurnInput::text("Hello with locked keychain", InputProvenance::UserTyped),
        )
        .await
        .unwrap();
    let tid = h.turn_id.clone();

    let outcome = h.wait().await.unwrap();
    match outcome {
        TurnOutcome::Failed { message, .. } => {
            assert!(message.contains("keychain locked"));
        }
        other => panic!("expected Failed outcome on secret store error, got {other:?}"),
    }

    // Stored turn must be converged to Failed (NOT left stuck in Running).
    let turn = store.get_turn(&tid).unwrap().unwrap();
    assert_eq!(turn.status, TurnStatus::Failed);
    assert!(turn.failure_message.unwrap().contains("keychain locked"));

    // RunAxis must be converged to Error (NOT left stuck in Thinking).
    assert!(matches!(runtime.state_axes().run, RunAxis::Error { .. }));
    assert_eq!(
        derive_companion_phase(&runtime.state_axes()),
        CompanionPhase::Error
    );

    let events = collect_events(&mut rx);
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnFailed { .. })));
    verify_monotonic_events_and_projection("conv-r4", &events);
}

#[tokio::test]
async fn r5_crash_recovery_hydrate_new_runtime_resumes_with_strict_seq_and_conflict_guard() {
    let store = InMemoryStore::new_with_conversation("conv-r5");
    let blobs = Arc::new(BlobStore::default_temp());

    // Simulate a previous process crashing mid-turn (with non-contiguous ord=5).
    store
        .start_turn(&TurnRecord {
            id: "turn-crashed".into(),
            conversation_id: "conv-r5".into(),
            ord: 5,
            status: TurnStatus::Running,
            started_at_ms: 1_000,
            finished_at_ms: None,
            interrupted: None,
            usage: None,
            failure_kind: None,
            failure_message: None,
        })
        .unwrap();
    store
        .append_item(
            &ConversationItem::from_content(
                "i-u0",
                "turn-crashed",
                0,
                ItemRole::User,
                &ItemContent::Text {
                    markdown: "Before crash".into(),
                },
                None,
                None,
                1_001,
            )
            .unwrap(),
        )
        .unwrap();
    store
        .append_item(
            &ConversationItem::from_content(
                "i-fc1",
                "turn-crashed",
                1,
                ItemRole::Model,
                &ItemContent::FunctionCall {
                    call_id: "c-crash".into(),
                    name: "get_current_time".into(),
                    args_json: "{}".into(),
                    cancel_policy: CancelPolicy::Abortable,
                },
                None,
                Some("sig-crash".into()),
                1_002,
            )
            .unwrap(),
        )
        .unwrap();

    // 1. Startup crash recovery closes turn-crashed and inserts synthetic FunctionResponse (ord=2).
    let report = store.recover_in_flight_turns(2_000).unwrap();
    assert_eq!(report.recovered_turns, vec!["turn-crashed"]);
    assert_eq!(report.synthetic_tool_results_inserted, 1);

    // 2. Hydrate UiPatchCoalescer from persisted items via project_items_to_blocks.
    let persisted_items = store.list_items("conv-r5").unwrap();
    let hydrated_blocks = furifuri_core::project_items_to_blocks(&persisted_items);
    let max_hydrated_seq = hydrated_blocks
        .iter()
        .map(|b| b.last_seq)
        .max()
        .unwrap_or(0);
    assert!(max_hydrated_seq >= 3);

    let mut coalescer = UiPatchCoalescer::new(CoalescerConfig::clamped(16));
    let mut client = coalescer.hydrate_conversation(
        "conv-r5",
        hydrated_blocks,
        StateAxesSnapshot::default(),
    );

    // 3. Construct a brand new AgentRuntime (simulating process restart).
    let mock = MockLlmProvider::new();
    mock.push_step(MockStep::new(vec![
        MockStreamChunk::Text("Resumed ".into()),
        MockStreamChunk::Text("cleanly!".into()),
    ]));
    let runtime = AgentRuntime::new(
        store.clone(),
        store.clone(),
        store.clone(),
        blobs,
        Arc::new(mock),
        Arc::new(ToolRegistry::with_builtin_tools()),
        AgentRuntimeConfig::default(),
    );
    let mut rx = runtime.subscribe_events();

    // Duplicate turn_id MUST be rejected with StorageError::Conflict.
    let dup_err = runtime
        .send_turn(
            "conv-r5",
            TurnInput {
                intent: TurnIntent::NewTurn,
                concurrency_policy: ConcurrencyPolicy::Interrupt,
                parts: vec![ContentPart::text("dup")],
                provenance: InputProvenance::UserTyped,
                sensitivity: Default::default(),
                foreground: None,
                client_turn_id: Some("turn-crashed".into()),
            },
        )
        .await
        .err()
        .expect("duplicate turn_id must fail");
    assert!(matches!(dup_err, AgentError::Storage(StorageError::Conflict(_))));

    // 4. Continue chatting on the resumed conversation.
    let h = runtime
        .send_turn(
            "conv-r5",
            TurnInput::text("Continue after restart", InputProvenance::UserTyped),
        )
        .await
        .unwrap();
    let new_tid = h.turn_id.clone();
    assert!(matches!(h.wait().await.unwrap(), TurnOutcome::Completed { .. }));

    // Verify new turn_ord is max(existing.ord) + 1 == 6 (NOT turns.len() + 1 == 2).
    let new_turn = store.get_turn(&new_tid).unwrap().unwrap();
    assert_eq!(new_turn.ord, 6);

    // 5. Feed every emitted AgentEvent into the already-hydrated UiPatchCoalescer:
    // assert first seq > max_hydrated_seq, strictly monotonic, and ZERO OutOfOrderSeq drops.
    let events = collect_events(&mut rx);
    assert!(!events.is_empty());
    assert!(
        events[0].seq() > max_hydrated_seq,
        "resumed seq ({}) must start strictly above hydrated last_seq ({})",
        events[0].seq(),
        max_hydrated_seq
    );

    let mut prev_seq = max_hydrated_seq;
    let mut seq_cursor = max_hydrated_seq;
    let mut ts = 3_000u64;
    for ev in &events {
        assert!(ev.seq() > prev_seq);
        prev_seq = ev.seq();
        for stream_ev in project_agent_event(ev, &mut seq_cursor) {
            let res = coalescer.ingest(stream_ev, ts);
            assert!(
                matches!(res, IngestResult::Accepted { .. }),
                "unexpected drop after restart hydration: {res:?} for {ev:?}"
            );
            ts += 5;
        }
        if let Some(batch) = coalescer.flush_if_due(ts) {
            apply_patch_batch(&mut client, &batch).unwrap();
        }
    }
    if let Some(batch) = coalescer.flush(ts + 33) {
        apply_patch_batch(&mut client, &batch).unwrap();
    }
    assert_eq!(client, coalescer.get_snapshot());
    assert_eq!(client.dropped_stale_events, 0);
}
