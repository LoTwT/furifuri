//! Barge-in / crash-recovery transaction closure (`close_interrupted_turn`) and
//! deterministic JSONL `GoldenTrace` replay verification framework.
//!
//! Both live user barge-in (`UserBargeIn` / `UserCancel` / `AppQuit`) and startup crash
//! recovery (`InterruptReason::Crash`) share [`close_interrupted_turn`] so every unpaired
//! `functionCall` receives a synthetic cancelled JSON-Object `ToolResult` (preventing
//! LLM API HTTP 400 deadlocks) and every pending approval is deterministically closed.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::events::{AgentEvent, ApprovalStatus, project_agent_event};
use crate::patch_coalescer::{
    CoalescerConfig, SessionProjection, UiPatchCoalescer, apply_patch_batch,
};
use crate::protocol::CancelPolicy;
use crate::state_axes::{CompanionPhase, StateAxesSnapshot, derive_companion_phase};
use crate::storage::{
    ConversationItem, InterruptReason, InterruptedTurnInfo, ItemContent, ItemRole,
};

/// Descriptor of an in-flight tool call present when a turn is interrupted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingToolCall {
    pub call_id: String,
    pub name: String,
    pub cancel_policy: CancelPolicy,
    pub thought_signature: Option<String>,
    pub already_responded: bool,
}

/// Descriptor of an in-flight approval request present when a turn is interrupted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub request_id: String,
    pub tool_name: String,
    pub block_id: Option<String>,
    pub resolved: bool,
}

/// Snapshot of an in-flight turn passed into [`close_interrupted_turn`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightTurnState {
    pub turn_id: String,
    pub generated: String,
    /// `None` in M1 text-only interrupts; `Some(offset)` in M2 voice barge-in.
    pub spoken_until: Option<usize>,
    pub reason: InterruptReason,
    pub tool_calls: Vec<PendingToolCall>,
    pub approvals: Vec<PendingApproval>,
    pub next_item_ord: u64,
    pub now_ms: u64,
}

/// Synthesized cancelled `ToolResult` pairing an interrupted `functionCall`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyntheticToolResult {
    pub call_id: String,
    pub name: String,
    pub cancel_policy: CancelPolicy,
    /// Guaranteed to be a JSON Object (`Value::Object`), e.g. `{"cancelled":true,"reason":"..."}`.
    pub response: Value,
    pub item: ConversationItem,
}

/// Deterministically closed pending approval entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClosedApproval {
    pub request_id: String,
    pub tool_name: String,
    pub block_id: Option<String>,
    pub status: ApprovalStatus,
    pub item: ConversationItem,
}

/// Complete atomic closure artifact produced by [`close_interrupted_turn`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterruptedTurnClosure {
    pub turn_id: String,
    pub interrupted_info: InterruptedTurnInfo,
    pub synthetic_tool_results: Vec<SyntheticToolResult>,
    pub closed_approvals: Vec<ClosedApproval>,
    /// Call IDs that declared `MustComplete` or `NeedsUserConfirm` when interrupted.
    pub non_abortable_call_ids: Vec<String>,
    /// All synthetic `ConversationItem`s in ascending `ord` order, ready for persistence.
    pub synthetic_items: Vec<ConversationItem>,
}

/// Aligns `max_bytes` downward to the nearest valid UTF-8 character boundary within `text`.
///
/// Always returns an index `<= text.len()` where `text.is_char_boundary(idx)` is `true`,
/// so slicing `&text[..floor_char_boundary(text, n)]` can never panic on multi-byte CJK/emoji text.
pub fn floor_char_boundary(text: &str, max_bytes: usize) -> usize {
    let mut idx = max_bytes.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Pure transactional closure for an interrupted or crashed turn.
///
/// Guarantees:
/// 1. Every unpaired `functionCall` receives exactly one synthetic cancelled `ToolResult`
///    preserving `call_id` and `name`, whose `response` is always a JSON Object.
/// 2. Every unresolved approval request is closed to `Expired` (on `Crash` / `AppQuit`) or
///    `Cancelled` (on `UserBargeIn` / `UserCancel` / `Superseded`).
/// 3. Produces `InterruptedTurnInfo { generated, spoken_until, reason, spoken_text, spoken_extras }`
///    (clamping `spoken_until` to `generated.len()` and aligning downward to a valid UTF-8
///    character boundary via [`floor_char_boundary`] when `Some`, preserving `None` for M1
///    text-only interrupts).
pub fn close_interrupted_turn(state: InFlightTurnState) -> InterruptedTurnClosure {
    let spoken_until = state
        .spoken_until
        .map(|offset| floor_char_boundary(&state.generated, offset));
    let interrupted_info = InterruptedTurnInfo {
        generated: state.generated,
        spoken_until,
        reason: state.reason,
        spoken_text: None,
        spoken_extras: Vec::new(),
    };

    let approval_terminal_status = match state.reason {
        InterruptReason::Crash | InterruptReason::AppQuit => ApprovalStatus::Expired,
        InterruptReason::UserBargeIn
        | InterruptReason::UserCancel
        | InterruptReason::Superseded => ApprovalStatus::Cancelled,
    };

    let mut ord = state.next_item_ord;
    let mut synthetic_tool_results = Vec::new();
    let mut closed_approvals = Vec::new();
    let mut non_abortable_call_ids = Vec::new();
    let mut synthetic_items = Vec::new();

    for call in state.tool_calls {
        if call.already_responded {
            continue;
        }
        if call.cancel_policy != CancelPolicy::Abortable {
            non_abortable_call_ids.push(call.call_id.clone());
        }
        let reason_str = state.reason.as_str();
        let message = match state.reason {
            InterruptReason::Crash => "[Cancelled during startup crash recovery]",
            InterruptReason::AppQuit => "[Cancelled on application exit]",
            InterruptReason::UserBargeIn => "[Cancelled by user barge-in]",
            InterruptReason::UserCancel => "[Cancelled by user]",
            InterruptReason::Superseded => "[Cancelled: superseded by newer turn]",
        };
        let response = json!({
            "cancelled": true,
            "is_error": true,
            "reason": reason_str,
            "cancel_policy": call.cancel_policy.as_str(),
            "message": message,
        });
        debug_assert!(response.is_object(), "synthetic ToolResult response must be a JSON object");

        let provider_raw_json = json!({
            "functionResponse": {
                "id": call.call_id,
                "name": call.name,
                "response": response,
            }
        })
        .to_string();

        let content = ItemContent::FunctionResponse {
            call_id: call.call_id.clone(),
            name: call.name.clone(),
            response: response.clone(),
            is_error: true,
            cancelled: true,
            attachments: Vec::new(),
            tainted_context: false,
        };
        let item = ConversationItem::from_content(
            format!("{}-synth-tool-{}", state.turn_id, call.call_id),
            state.turn_id.clone(),
            ord,
            ItemRole::Tool,
            &content,
            Some(provider_raw_json),
            call.thought_signature.clone(),
            state.now_ms,
        )
        .expect("ItemContent::FunctionResponse serialization cannot fail");
        ord += 1;

        synthetic_items.push(item.clone());
        synthetic_tool_results.push(SyntheticToolResult {
            call_id: call.call_id,
            name: call.name,
            cancel_policy: call.cancel_policy,
            response,
            item,
        });
    }

    for approval in state.approvals {
        if approval.resolved {
            continue;
        }
        let content = ItemContent::ApprovalDecision {
            request_id: approval.request_id.clone(),
            tool_name: approval.tool_name.clone(),
            status: approval_terminal_status,
            reason: Some(state.reason.as_str().to_owned()),
        };
        let item = ConversationItem::from_content(
            format!("{}-synth-approval-{}", state.turn_id, approval.request_id),
            state.turn_id.clone(),
            ord,
            ItemRole::System,
            &content,
            None,
            None,
            state.now_ms,
        )
        .expect("ItemContent::ApprovalDecision serialization cannot fail");
        ord += 1;

        synthetic_items.push(item.clone());
        closed_approvals.push(ClosedApproval {
            request_id: approval.request_id,
            tool_name: approval.tool_name,
            block_id: approval.block_id,
            status: approval_terminal_status,
            item,
        });
    }

    InterruptedTurnClosure {
        turn_id: state.turn_id,
        interrupted_info,
        synthetic_tool_results,
        closed_approvals,
        non_abortable_call_ids,
        synthetic_items,
    }
}

/// Reconstructs [`InFlightTurnState`] directly from persisted [`ConversationItem`]s of a
/// `Running` turn and executes [`close_interrupted_turn`].
///
/// Intended for [`crate::ConversationStore::recover_in_flight_turns`] so startup crash recovery
/// and live barge-in share one exact closure implementation.
pub fn close_interrupted_turn_from_items(
    turn_id: impl Into<String>,
    existing_items: &[ConversationItem],
    spoken_until: Option<usize>,
    reason: InterruptReason,
    now_ms: u64,
) -> InterruptedTurnClosure {
    let turn_id = turn_id.into();
    let mut responded_calls = HashSet::new();
    let mut resolved_approvals = HashSet::new();
    let mut generated = String::new();
    let mut max_ord: u64 = 0;

    for item in existing_items {
        max_ord = max_ord.max(item.ord + 1);
        let Ok(content) = item.decode_content() else {
            continue;
        };
        match content {
            ItemContent::Text { markdown, .. } if item.role == ItemRole::Model => {
                generated.push_str(&markdown);
            }
            ItemContent::FunctionResponse { call_id, .. } => {
                responded_calls.insert(call_id);
            }
            ItemContent::ApprovalDecision { request_id, .. } => {
                resolved_approvals.insert(request_id);
            }
            _ => {}
        }
    }

    let mut tool_calls = Vec::new();
    let mut approvals = Vec::new();

    for item in existing_items {
        let Ok(content) = item.decode_content() else {
            continue;
        };
        match content {
            ItemContent::FunctionCall {
                call_id,
                name,
                cancel_policy,
                ..
            } => {
                let already_responded = responded_calls.contains(&call_id);
                tool_calls.push(PendingToolCall {
                    call_id,
                    name,
                    cancel_policy,
                    thought_signature: item.thought_signature.clone(),
                    already_responded,
                });
            }
            ItemContent::ApprovalRequest {
                request_id,
                tool_name,
                block_id,
                ..
            } => {
                let resolved = resolved_approvals.contains(&request_id);
                approvals.push(PendingApproval {
                    request_id,
                    tool_name,
                    block_id,
                    resolved,
                });
            }
            _ => {}
        }
    }

    close_interrupted_turn(InFlightTurnState {
        turn_id,
        generated,
        spoken_until,
        reason,
        tool_calls,
        approvals,
        next_item_ord: max_ord,
        now_ms,
    })
}

/// Header line of a JSONL [`GoldenTrace`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldenTraceHeader {
    pub name: String,
    pub description: String,
    pub conversation_id: String,
    pub epoch: u64,
}

/// One JSONL record inside a [`GoldenTrace`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "record_type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum GoldenTraceRecord {
    Header(GoldenTraceHeader),
    Event {
        at_ms: u64,
        event: AgentEvent,
    },
    AssertPhase {
        expected: CompanionPhase,
    },
}

/// Deterministic JSONL-serializable trace for offline regression testing of state axes,
/// patch projection parity, tool calls, approvals, and barge-in/crash closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoldenTrace {
    pub records: Vec<GoldenTraceRecord>,
}

impl GoldenTrace {
    pub fn new(records: Vec<GoldenTraceRecord>) -> Self {
        Self { records }
    }

    /// Serializes all trace records as newline-delimited JSON (JSONL).
    pub fn to_jsonl(&self) -> Result<String, serde_json::Error> {
        let mut lines = Vec::with_capacity(self.records.len());
        for rec in &self.records {
            lines.push(serde_json::to_string(rec)?);
        }
        Ok(lines.join("\n"))
    }

    /// Deserializes a JSONL trace, skipping blank lines.
    pub fn from_jsonl(input: &str) -> Result<Self, serde_json::Error> {
        let mut records = Vec::new();
        for line in input.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            records.push(serde_json::from_str(trimmed)?);
        }
        Ok(Self { records })
    }
}

/// Result produced by replaying a [`GoldenTrace`] through [`project_agent_event`] and
/// [`UiPatchCoalescer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoldenReplayReport {
    pub authoritative: SessionProjection,
    pub client: SessionProjection,
    pub batches_applied: usize,
    pub phase_assertions_checked: usize,
}

/// Replays a [`GoldenTrace`] end-to-end, verifying that every projected event is accepted,
/// client patches remain bit-for-bit identical to the authoritative [`SessionProjection`],
/// and all `AssertPhase` records match [`derive_companion_phase`].
pub fn replay_golden_trace(trace: &GoldenTrace) -> Result<GoldenReplayReport, String> {
    let mut coalescer = UiPatchCoalescer::new(CoalescerConfig::clamped(33));
    let mut seq_cursor: u64 = 0;

    let conv_id = trace
        .records
        .iter()
        .find_map(|r| match r {
            GoldenTraceRecord::Header(h) => Some(h.conversation_id.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "golden-conv".to_owned());

    let mut client = coalescer.hydrate_conversation(conv_id, Vec::new(), StateAxesSnapshot::default());
    let mut batches_applied = 0usize;
    let mut phase_assertions_checked = 0usize;
    let mut last_ms: u64 = 0;

    for record in &trace.records {
        match record {
            GoldenTraceRecord::Header(_) => {}
            GoldenTraceRecord::Event { at_ms, event } => {
                last_ms = *at_ms;
                let stream_events = project_agent_event(event, &mut seq_cursor);
                for stream_ev in stream_events {
                    let res = coalescer.ingest(stream_ev, *at_ms);
                    if !matches!(res, crate::patch_coalescer::IngestResult::Accepted { .. }) {
                        return Err(format!("stream event unexpectedly dropped: {res:?} for {event:?}"));
                    }
                }
                if let Some(batch) = coalescer.flush_if_due(*at_ms) {
                    apply_patch_batch(&mut client, &batch)
                        .map_err(|e| format!("apply_patch_batch failed: {e}"))?;
                    batches_applied += 1;
                }
            }
            GoldenTraceRecord::AssertPhase { expected } => {
                if let Some(batch) = coalescer.flush(last_ms) {
                    apply_patch_batch(&mut client, &batch)
                        .map_err(|e| format!("apply_patch_batch failed before phase assert: {e}"))?;
                    batches_applied += 1;
                }
                let snap = coalescer.get_snapshot();
                let derived = derive_companion_phase(&snap.axes);
                if derived != *expected || snap.companion_phase != *expected || client.companion_phase != *expected {
                    return Err(format!(
                        "phase mismatch: expected {expected:?}, derived={derived:?}, snap={:?}, client={:?}",
                        snap.companion_phase, client.companion_phase
                    ));
                }
                phase_assertions_checked += 1;
            }
        }
    }

    if let Some(batch) = coalescer.flush(last_ms + 33) {
        apply_patch_batch(&mut client, &batch)
            .map_err(|e| format!("final apply_patch_batch failed: {e}"))?;
        batches_applied += 1;
    }

    let authoritative = coalescer.get_snapshot();
    if client != authoritative {
        return Err(format!(
            "client/authoritative projection diverged:\nclient={client:?}\nauthoritative={authoritative:?}"
        ));
    }

    Ok(GoldenReplayReport {
        authoritative,
        client,
        batches_applied,
        phase_assertions_checked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{BlockMeta, BlockRole, ToolCallStatus};
    use crate::patch_coalescer::BlockKind;
    use crate::state_axes::{InputAxis, OverlayAxis, RunAxis, SpeechAxis};
    use crate::storage::{ItemKind, UsageStats};

    fn roundtrip_and_replay(trace: &GoldenTrace) -> GoldenReplayReport {
        let jsonl = trace.to_jsonl().expect("trace should serialize to JSONL");
        let parsed = GoldenTrace::from_jsonl(&jsonl).expect("trace should deserialize from JSONL");
        assert_eq!(parsed, *trace);
        replay_golden_trace(&parsed).expect("golden trace replay must succeed")
    }

    #[test]
    fn golden_1_normal_text_and_reasoning_completion() {
        let trace = GoldenTrace::new(vec![
            GoldenTraceRecord::Header(GoldenTraceHeader {
                name: "normal_text_and_reasoning".into(),
                description: "Reasoning block + streaming markdown answer completes cleanly".into(),
                conversation_id: "conv-g1".into(),
                epoch: 1,
            }),
            GoldenTraceRecord::Event {
                at_ms: 10,
                event: AgentEvent::TurnStarted {
                    turn_id: "t1".into(),
                    seq: 1,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 12,
                event: AgentEvent::StateAxesChanged {
                    turn_id: "t1".into(),
                    seq: 2,
                    axes: StateAxesSnapshot {
                        run: RunAxis::Thinking,
                        ..StateAxesSnapshot::default()
                    },
                },
            },
            GoldenTraceRecord::AssertPhase {
                expected: CompanionPhase::Thinking,
            },
            GoldenTraceRecord::Event {
                at_ms: 20,
                event: AgentEvent::BlockStarted {
                    turn_id: "t1".into(),
                    seq: 3,
                    block_id: "b-reason".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Reasoning,
                    initial_text: "Checking docs...".into(),
                    meta: Some(BlockMeta::Reasoning {
                        collapsed: true,
                        thought_signature: Some("thought-sig-001".into()),
                        duration_ms: None,
                    }),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 30,
                event: AgentEvent::BlockCompleted {
                    turn_id: "t1".into(),
                    seq: 4,
                    block_id: "b-reason".into(),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 35,
                event: AgentEvent::StateAxesChanged {
                    turn_id: "t1".into(),
                    seq: 5,
                    axes: StateAxesSnapshot {
                        run: RunAxis::Streaming,
                        ..StateAxesSnapshot::default()
                    },
                },
            },
            GoldenTraceRecord::AssertPhase {
                expected: CompanionPhase::Streaming,
            },
            GoldenTraceRecord::Event {
                at_ms: 40,
                event: AgentEvent::BlockStarted {
                    turn_id: "t1".into(),
                    seq: 6,
                    block_id: "b-ans".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Markdown,
                    initial_text: "Here is ".into(),
                    meta: None,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 50,
                event: AgentEvent::BlockDelta {
                    turn_id: "t1".into(),
                    seq: 7,
                    block_id: "b-ans".into(),
                    delta: "the answer.".into(),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 60,
                event: AgentEvent::BlockCompleted {
                    turn_id: "t1".into(),
                    seq: 8,
                    block_id: "b-ans".into(),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 70,
                event: AgentEvent::TurnCompleted {
                    turn_id: "t1".into(),
                    seq: 9,
                    usage: Some(UsageStats {
                        input_tokens: 120,
                        output_tokens: 45,
                        cached_input_tokens: 80,
                        reasoning_tokens: 15,
                        total_tokens: 165,
                    }),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 75,
                event: AgentEvent::StateAxesChanged {
                    turn_id: "t1".into(),
                    seq: 10,
                    axes: StateAxesSnapshot::default(),
                },
            },
            GoldenTraceRecord::AssertPhase {
                expected: CompanionPhase::Idle,
            },
        ]);

        let report = roundtrip_and_replay(&trace);
        assert_eq!(report.phase_assertions_checked, 3);
        assert_eq!(report.authoritative.blocks.len(), 2);
        assert_eq!(report.authoritative.blocks[0].kind, BlockKind::Reasoning);
        assert_eq!(report.authoritative.blocks[1].content, "Here is the answer.");
        assert!(report.authoritative.blocks.iter().all(|b| b.completed));
    }

    #[test]
    fn golden_2_parallel_tool_calls_with_thought_signature_and_cancel_policies() {
        let trace = GoldenTrace::new(vec![
            GoldenTraceRecord::Header(GoldenTraceHeader {
                name: "parallel_tool_calls_all_cancel_policies".into(),
                description: "Three parallel tool calls preserving thought_signature and 3 CancelPolicy values".into(),
                conversation_id: "conv-g2".into(),
                epoch: 1,
            }),
            GoldenTraceRecord::Event {
                at_ms: 10,
                event: AgentEvent::TurnStarted {
                    turn_id: "t1".into(),
                    seq: 1,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 15,
                event: AgentEvent::ToolCallRequested {
                    turn_id: "t1".into(),
                    seq: 2,
                    block_id: "tc-1".into(),
                    call_id: "call-read".into(),
                    name: "search_docs".into(),
                    args_json: r#"{"q":"barge-in"}"#.into(),
                    cancel_policy: CancelPolicy::Abortable,
                    thought_signature: Some("sig-gemini-p1".into()),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 16,
                event: AgentEvent::ToolCallRequested {
                    turn_id: "t1".into(),
                    seq: 3,
                    block_id: "tc-2".into(),
                    call_id: "call-write".into(),
                    name: "save_note".into(),
                    args_json: r#"{"id":"n1"}"#.into(),
                    cancel_policy: CancelPolicy::MustComplete,
                    thought_signature: Some("sig-gemini-p2".into()),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 17,
                event: AgentEvent::ToolCallRequested {
                    turn_id: "t1".into(),
                    seq: 4,
                    block_id: "tc-3".into(),
                    call_id: "call-confirm".into(),
                    name: "delete_file".into(),
                    args_json: r#"{"path":"tmp.txt"}"#.into(),
                    cancel_policy: CancelPolicy::NeedsUserConfirm,
                    thought_signature: Some("sig-gemini-p3".into()),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 20,
                event: AgentEvent::StateAxesChanged {
                    turn_id: "t1".into(),
                    seq: 5,
                    axes: StateAxesSnapshot {
                        run: RunAxis::ToolRunning {
                            tool_ids: vec![
                                "call-read".into(),
                                "call-write".into(),
                                "call-confirm".into(),
                            ],
                        },
                        ..StateAxesSnapshot::default()
                    },
                },
            },
            GoldenTraceRecord::AssertPhase {
                expected: CompanionPhase::ToolRunning,
            },
            GoldenTraceRecord::Event {
                at_ms: 60,
                event: AgentEvent::ToolCallCompleted {
                    turn_id: "t1".into(),
                    seq: 6,
                    block_id: "tc-1".into(),
                    call_id: "call-read".into(),
                    name: "search_docs".into(),
                    args_json: r#"{"q":"barge-in"}"#.into(),
                    result_json: r#"{"hits":3}"#.into(),
                    cancel_policy: CancelPolicy::Abortable,
                    is_error: false,
                    cancelled: false,
                    thought_signature: Some("sig-gemini-p1".into()),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 70,
                event: AgentEvent::ToolCallCompleted {
                    turn_id: "t1".into(),
                    seq: 7,
                    block_id: "tc-2".into(),
                    call_id: "call-write".into(),
                    name: "save_note".into(),
                    args_json: r#"{"id":"n1"}"#.into(),
                    result_json: r#"{"saved":true}"#.into(),
                    cancel_policy: CancelPolicy::MustComplete,
                    is_error: false,
                    cancelled: false,
                    thought_signature: Some("sig-gemini-p2".into()),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 80,
                event: AgentEvent::ToolCallCompleted {
                    turn_id: "t1".into(),
                    seq: 8,
                    block_id: "tc-3".into(),
                    call_id: "call-confirm".into(),
                    name: "delete_file".into(),
                    args_json: r#"{"path":"tmp.txt"}"#.into(),
                    result_json: r#"{"deleted":true}"#.into(),
                    cancel_policy: CancelPolicy::NeedsUserConfirm,
                    is_error: false,
                    cancelled: false,
                    thought_signature: Some("sig-gemini-p3".into()),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 90,
                event: AgentEvent::TurnCompleted {
                    turn_id: "t1".into(),
                    seq: 9,
                    usage: None,
                },
            },
        ]);

        let report = roundtrip_and_replay(&trace);
        assert_eq!(report.authoritative.blocks.len(), 3);
        let policies: Vec<CancelPolicy> = report
            .authoritative
            .blocks
            .iter()
            .map(|b| match &b.meta {
                Some(BlockMeta::ToolCall {
                    cancel_policy,
                    status,
                    thought_signature,
                    ..
                }) => {
                    assert_eq!(*status, ToolCallStatus::Succeeded);
                    assert!(thought_signature.as_deref().unwrap().starts_with("sig-gemini-p"));
                    *cancel_policy
                }
                other => panic!("expected ToolCall meta, got {other:?}"),
            })
            .collect();
        assert_eq!(
            policies,
            vec![
                CancelPolicy::Abortable,
                CancelPolicy::MustComplete,
                CancelPolicy::NeedsUserConfirm,
            ]
        );
    }

    #[test]
    fn golden_3_text_and_voice_barge_in_truncation() {
        // M1 text-only barge-in: spoken_until MUST be None.
        let m1_closure = close_interrupted_turn(InFlightTurnState {
            turn_id: "t-text".into(),
            generated: "This is a long streamed text answer".into(),
            spoken_until: None,
            reason: InterruptReason::UserCancel,
            tool_calls: Vec::new(),
            approvals: Vec::new(),
            next_item_ord: 2,
            now_ms: 100,
        });
        assert_eq!(m1_closure.interrupted_info.spoken_until, None);
        assert_eq!(m1_closure.interrupted_info.reason, InterruptReason::UserCancel);
        assert!(m1_closure.synthetic_items.is_empty());

        // M2 voice barge-in: spoken_until carries Some(offset) clamped to generated length.
        let m2_closure = close_interrupted_turn(InFlightTurnState {
            turn_id: "t-voice".into(),
            generated: "First sentence. Second sentence.".into(),
            spoken_until: Some(15),
            reason: InterruptReason::UserBargeIn,
            tool_calls: Vec::new(),
            approvals: Vec::new(),
            next_item_ord: 3,
            now_ms: 200,
        });
        assert_eq!(m2_closure.interrupted_info.spoken_until, Some(15));
        assert_eq!(m2_closure.interrupted_info.reason, InterruptReason::UserBargeIn);

        let trace = GoldenTrace::new(vec![
            GoldenTraceRecord::Header(GoldenTraceHeader {
                name: "text_and_voice_barge_in".into(),
                description: "Verifies text-only spoken_until=None and voice spoken_until=Some(15)".into(),
                conversation_id: "conv-g3".into(),
                epoch: 1,
            }),
            GoldenTraceRecord::Event {
                at_ms: 10,
                event: AgentEvent::TurnStarted {
                    turn_id: "t-text".into(),
                    seq: 1,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 15,
                event: AgentEvent::BlockStarted {
                    turn_id: "t-text".into(),
                    seq: 2,
                    block_id: "b1".into(),
                    role: BlockRole::Assistant,
                    kind: BlockKind::Markdown,
                    initial_text: "Partial text".into(),
                    meta: None,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 25,
                event: AgentEvent::TurnInterrupted {
                    turn_id: "t-text".into(),
                    seq: 3,
                    info: m1_closure.interrupted_info.clone(),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 40,
                event: AgentEvent::TurnStarted {
                    turn_id: "t-voice".into(),
                    seq: 4,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 45,
                event: AgentEvent::StateAxesChanged {
                    turn_id: "t-voice".into(),
                    seq: 5,
                    axes: StateAxesSnapshot {
                        input: InputAxis::Off,
                        run: RunAxis::Streaming,
                        speech: SpeechAxis::Speaking {
                            segment_id: "seg-1".into(),
                            played_ms: 600,
                        },
                        overlay: OverlayAxis::CapsuleVisible,
                    },
                },
            },
            GoldenTraceRecord::AssertPhase {
                expected: CompanionPhase::Speaking,
            },
            GoldenTraceRecord::Event {
                at_ms: 55,
                event: AgentEvent::StateAxesChanged {
                    turn_id: "t-voice".into(),
                    seq: 6,
                    axes: StateAxesSnapshot {
                        input: InputAxis::PttListening,
                        run: RunAxis::Streaming,
                        speech: SpeechAxis::Silent,
                        overlay: OverlayAxis::CapsuleVisible,
                    },
                },
            },
            GoldenTraceRecord::AssertPhase {
                expected: CompanionPhase::Listening,
            },
            GoldenTraceRecord::Event {
                at_ms: 60,
                event: AgentEvent::TurnInterrupted {
                    turn_id: "t-voice".into(),
                    seq: 7,
                    info: m2_closure.interrupted_info.clone(),
                },
            },
        ]);

        let report = roundtrip_and_replay(&trace);
        assert_eq!(report.phase_assertions_checked, 2);
        assert!(report.authoritative.active_turn_id.is_none());
        assert!(report.authoritative.blocks[0].completed);
    }

    #[test]
    fn golden_4_mid_tool_barge_in_and_crash_recovery_synthetic_tool_results() {
        // Simulate persisted items from a turn that crashed mid-tool-execution:
        // call-1 already succeeded, call-2 (Abortable) and call-3 (MustComplete) are unpaired,
        // and req-open is an unresolved approval request.
        let mut persisted_items = vec![
            ConversationItem::from_content(
                "i1",
                "t-crash",
                0,
                ItemRole::Model,
                &ItemContent::Text {
                    markdown: "Let me check three things.".into(),
                    tainted_context: false,
                },
                None,
                None,
                100,
            )
            .unwrap(),
            ConversationItem::from_content(
                "i2",
                "t-crash",
                1,
                ItemRole::Model,
                &ItemContent::FunctionCall {
                    call_id: "call-1".into(),
                    name: "fast_lookup".into(),
                    args_json: "{}".into(),
                    cancel_policy: CancelPolicy::Abortable,
                },
                None,
                Some("sig-1".into()),
                101,
            )
            .unwrap(),
            ConversationItem::from_content(
                "i3",
                "t-crash",
                2,
                ItemRole::Tool,
                &ItemContent::FunctionResponse {
                    call_id: "call-1".into(),
                    name: "fast_lookup".into(),
                    response: json!({"ok": true}),
                    is_error: false,
                    cancelled: false,
                    attachments: Vec::new(),
                    tainted_context: false,
                },
                None,
                None,
                102,
            )
            .unwrap(),
            ConversationItem::from_content(
                "i4",
                "t-crash",
                3,
                ItemRole::Model,
                &ItemContent::FunctionCall {
                    call_id: "call-2".into(),
                    name: "slow_search".into(),
                    args_json: "{}".into(),
                    cancel_policy: CancelPolicy::Abortable,
                },
                None,
                Some("sig-2".into()),
                103,
            )
            .unwrap(),
            ConversationItem::from_content(
                "i5",
                "t-crash",
                4,
                ItemRole::Model,
                &ItemContent::FunctionCall {
                    call_id: "call-3".into(),
                    name: "commit_write".into(),
                    args_json: "{}".into(),
                    cancel_policy: CancelPolicy::MustComplete,
                },
                None,
                Some("sig-3".into()),
                104,
            )
            .unwrap(),
            ConversationItem::from_content(
                "i6",
                "t-crash",
                5,
                ItemRole::System,
                &ItemContent::ApprovalRequest {
                    request_id: "req-open".into(),
                    tool_name: "commit_write".into(),
                    summary: "Commit write".into(),
                    args_json: "{}".into(),
                    block_id: Some("ap-open".into()),
                    risk_reason: None,
                    tainted_triggered: false,
                    approval_binding_hash: None,
                    target_rect: None,
                    allow_app_for_turn: false,
                    target_app_label: None,
                },
                None,
                None,
                105,
            )
            .unwrap(),
        ];

        let closure = close_interrupted_turn_from_items(
            "t-crash",
            &persisted_items,
            None,
            InterruptReason::Crash,
            500,
        );
        assert_eq!(closure.interrupted_info.generated, "Let me check three things.");
        assert_eq!(closure.interrupted_info.spoken_until, None);
        assert_eq!(closure.interrupted_info.reason, InterruptReason::Crash);
        assert_eq!(closure.synthetic_tool_results.len(), 2);
        assert_eq!(closure.closed_approvals.len(), 1);
        assert_eq!(closure.closed_approvals[0].status, ApprovalStatus::Expired);
        assert_eq!(closure.non_abortable_call_ids, vec!["call-3"]);

        // Every synthetic tool result MUST have a JSON Object response, decode cleanly via
        // `ItemContent`, and preserve call_id/name.
        for synth in &closure.synthetic_tool_results {
            assert!(synth.response.is_object());
            assert_eq!(synth.response["cancelled"], json!(true));
            assert_eq!(synth.response["reason"], json!("crash"));
            assert_eq!(synth.item.role, ItemRole::Tool);
            assert_eq!(synth.item.kind, ItemKind::FunctionResponse);
            assert!(matches!(
                synth.item.decode_content().unwrap(),
                ItemContent::FunctionResponse {
                    cancelled: true,
                    is_error: true,
                    ..
                }
            ));
        }
        assert_eq!(closure.synthetic_tool_results[0].call_id, "call-2");
        assert_eq!(closure.synthetic_tool_results[0].name, "slow_search");
        assert_eq!(closure.synthetic_tool_results[0].item.ord, 6);
        assert_eq!(closure.synthetic_tool_results[1].call_id, "call-3");
        assert_eq!(closure.synthetic_tool_results[1].name, "commit_write");
        assert_eq!(closure.synthetic_tool_results[1].item.ord, 7);
        assert_eq!(closure.closed_approvals[0].item.ord, 8);

        // Idempotency: re-running crash recovery after persisting `synthetic_items`
        // must produce zero duplicate synthetic tool results or approvals.
        persisted_items.extend(closure.synthetic_items.clone());
        let second_pass = close_interrupted_turn_from_items(
            "t-crash",
            &persisted_items,
            None,
            InterruptReason::Crash,
            600,
        );
        assert!(second_pass.synthetic_tool_results.is_empty());
        assert!(second_pass.closed_approvals.is_empty());
        assert!(second_pass.synthetic_items.is_empty());

        // Replay the matching barge-in event sequence through GoldenTrace.
        let trace = GoldenTrace::new(vec![
            GoldenTraceRecord::Header(GoldenTraceHeader {
                name: "mid_tool_barge_in_synthetic_results".into(),
                description: "Unpaired tool calls receive synthetic cancelled ToolResult before TurnInterrupted".into(),
                conversation_id: "conv-g4".into(),
                epoch: 1,
            }),
            GoldenTraceRecord::Event {
                at_ms: 10,
                event: AgentEvent::TurnStarted {
                    turn_id: "t-barge".into(),
                    seq: 1,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 15,
                event: AgentEvent::ToolCallRequested {
                    turn_id: "t-barge".into(),
                    seq: 2,
                    block_id: "tc-2".into(),
                    call_id: "call-2".into(),
                    name: "slow_search".into(),
                    args_json: r#"{}"#.into(),
                    cancel_policy: CancelPolicy::Abortable,
                    thought_signature: Some("sig-2".into()),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 25,
                event: AgentEvent::ToolCallCompleted {
                    turn_id: "t-barge".into(),
                    seq: 3,
                    block_id: "tc-2".into(),
                    call_id: "call-2".into(),
                    name: "slow_search".into(),
                    args_json: r#"{}"#.into(),
                    result_json: closure.synthetic_tool_results[0].response.to_string(),
                    cancel_policy: CancelPolicy::Abortable,
                    is_error: true,
                    cancelled: true,
                    thought_signature: Some("sig-2".into()),
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 30,
                event: AgentEvent::TurnInterrupted {
                    turn_id: "t-barge".into(),
                    seq: 4,
                    info: closure.interrupted_info.clone(),
                },
            },
        ]);

        let report = roundtrip_and_replay(&trace);
        assert_eq!(report.authoritative.blocks.len(), 1);
        match &report.authoritative.blocks[0].meta {
            Some(BlockMeta::ToolCall {
                status, is_error, ..
            }) => {
                assert_eq!(*status, ToolCallStatus::Cancelled);
                assert!(*is_error);
            }
            other => panic!("expected cancelled ToolCall meta, got {other:?}"),
        }
    }

    #[test]
    fn golden_5_approval_approved_denied_and_quit_expired() {
        // AppQuit closure expires unresolved approvals while leaving already-resolved ones untouched.
        let quit_closure = close_interrupted_turn(InFlightTurnState {
            turn_id: "t-quit".into(),
            generated: String::new(),
            spoken_until: None,
            reason: InterruptReason::AppQuit,
            tool_calls: Vec::new(),
            approvals: vec![
                PendingApproval {
                    request_id: "req-done".into(),
                    tool_name: "run_cmd".into(),
                    block_id: Some("ap-1".into()),
                    resolved: true,
                },
                PendingApproval {
                    request_id: "req-pending".into(),
                    tool_name: "write_file".into(),
                    block_id: Some("ap-2".into()),
                    resolved: false,
                },
            ],
            next_item_ord: 4,
            now_ms: 900,
        });
        assert_eq!(quit_closure.closed_approvals.len(), 1);
        assert_eq!(quit_closure.closed_approvals[0].request_id, "req-pending");
        assert_eq!(quit_closure.closed_approvals[0].status, ApprovalStatus::Expired);

        let trace = GoldenTrace::new(vec![
            GoldenTraceRecord::Header(GoldenTraceHeader {
                name: "approval_approved_denied_and_expired".into(),
                description: "Verifies approved, denied, and app-quit expired approval flows".into(),
                conversation_id: "conv-g5".into(),
                epoch: 1,
            }),
            GoldenTraceRecord::Event {
                at_ms: 10,
                event: AgentEvent::TurnStarted {
                    turn_id: "t1".into(),
                    seq: 1,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 12,
                event: AgentEvent::ApprovalRequested {
                    turn_id: "t1".into(),
                    seq: 2,
                    block_id: "ap-approve".into(),
                    request_id: "req-1".into(),
                    tool_name: "read_file".into(),
                    summary: "Read Cargo.toml".into(),
                    args_json: r#"{"path":"Cargo.toml"}"#.into(),
                    risk_reason: None,
                    tainted_triggered: false,
                    approval_binding_hash: None,
                    target_rect: None,
                    allow_app_for_turn: false,
                    target_app_label: None,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 14,
                event: AgentEvent::StateAxesChanged {
                    turn_id: "t1".into(),
                    seq: 3,
                    axes: StateAxesSnapshot {
                        run: RunAxis::AwaitingApproval {
                            request_id: "req-1".into(),
                        },
                        ..StateAxesSnapshot::default()
                    },
                },
            },
            GoldenTraceRecord::AssertPhase {
                expected: CompanionPhase::AwaitingApproval,
            },
            GoldenTraceRecord::Event {
                at_ms: 20,
                event: AgentEvent::ApprovalResolved {
                    turn_id: "t1".into(),
                    seq: 4,
                    block_id: "ap-approve".into(),
                    request_id: "req-1".into(),
                    tool_name: "read_file".into(),
                    summary: "Read Cargo.toml".into(),
                    args_json: r#"{"path":"Cargo.toml"}"#.into(),
                    status: ApprovalStatus::Approved,
                    reason: Some("user approved".into()),
                    risk_reason: None,
                    tainted_triggered: false,
                    approval_binding_hash: None,
                    target_rect: None,
                    allow_app_for_turn: false,
                    target_app_label: None,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 30,
                event: AgentEvent::ApprovalRequested {
                    turn_id: "t1".into(),
                    seq: 5,
                    block_id: "ap-deny".into(),
                    request_id: "req-2".into(),
                    tool_name: "rm_file".into(),
                    summary: "Delete notes.md".into(),
                    args_json: r#"{"path":"notes.md"}"#.into(),
                    risk_reason: None,
                    tainted_triggered: false,
                    approval_binding_hash: None,
                    target_rect: None,
                    allow_app_for_turn: false,
                    target_app_label: None,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 40,
                event: AgentEvent::ApprovalResolved {
                    turn_id: "t1".into(),
                    seq: 6,
                    block_id: "ap-deny".into(),
                    request_id: "req-2".into(),
                    tool_name: "rm_file".into(),
                    summary: "Delete notes.md".into(),
                    args_json: r#"{"path":"notes.md"}"#.into(),
                    status: ApprovalStatus::Denied,
                    reason: Some("user denied".into()),
                    risk_reason: None,
                    tainted_triggered: false,
                    approval_binding_hash: None,
                    target_rect: None,
                    allow_app_for_turn: false,
                    target_app_label: None,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 50,
                event: AgentEvent::ApprovalRequested {
                    turn_id: "t1".into(),
                    seq: 7,
                    block_id: "ap-expire".into(),
                    request_id: "req-3".into(),
                    tool_name: "write_file".into(),
                    summary: "Write output.txt".into(),
                    args_json: r#"{"path":"output.txt"}"#.into(),
                    risk_reason: None,
                    tainted_triggered: false,
                    approval_binding_hash: None,
                    target_rect: None,
                    allow_app_for_turn: false,
                    target_app_label: None,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 60,
                event: AgentEvent::ApprovalResolved {
                    turn_id: "t1".into(),
                    seq: 8,
                    block_id: "ap-expire".into(),
                    request_id: "req-3".into(),
                    tool_name: "write_file".into(),
                    summary: "Write output.txt".into(),
                    args_json: r#"{"path":"output.txt"}"#.into(),
                    status: ApprovalStatus::Expired,
                    reason: Some("app_quit".into()),
                    risk_reason: None,
                    tainted_triggered: false,
                    approval_binding_hash: None,
                    target_rect: None,
                    allow_app_for_turn: false,
                    target_app_label: None,
                },
            },
            GoldenTraceRecord::Event {
                at_ms: 70,
                event: AgentEvent::TurnInterrupted {
                    turn_id: "t1".into(),
                    seq: 9,
                    info: quit_closure.interrupted_info,
                },
            },
        ]);

        let report = roundtrip_and_replay(&trace);
        assert_eq!(report.authoritative.blocks.len(), 3);
        let statuses: Vec<ApprovalStatus> = report
            .authoritative
            .blocks
            .iter()
            .map(|b| match &b.meta {
                Some(BlockMeta::Approval { status, .. }) => *status,
                other => panic!("expected Approval meta, got {other:?}"),
            })
            .collect();
        assert_eq!(
            statuses,
            vec![
                ApprovalStatus::Approved,
                ApprovalStatus::Denied,
                ApprovalStatus::Expired,
            ]
        );
    }

    #[test]
    fn floor_char_boundary_and_close_interrupted_turn_handle_cjk_and_emoji_safely() {
        let text = "你好，世界🚀!";
        // Byte lengths: 你(3) 好(3) ，(3) 世(3) 界(3) 🚀(4) !(1) => total 20
        assert_eq!(floor_char_boundary(text, 0), 0);
        assert_eq!(floor_char_boundary(text, 1), 0);
        assert_eq!(floor_char_boundary(text, 2), 0);
        assert_eq!(floor_char_boundary(text, 3), 3);
        assert_eq!(floor_char_boundary(text, 4), 3);
        assert_eq!(floor_char_boundary(text, 5), 3);
        assert_eq!(floor_char_boundary(text, 6), 6);
        assert_eq!(floor_char_boundary(text, 17), 15); // mid-emoji snaps back to end of "界"
        assert_eq!(floor_char_boundary(text, 19), 19);
        assert_eq!(floor_char_boundary(text, 999), text.len());
        assert_eq!(floor_char_boundary("", 10), 0);

        for raw_offset in 0..=(text.len() + 5) {
            let closure = close_interrupted_turn(InFlightTurnState {
                turn_id: "t-cjk".into(),
                generated: text.into(),
                spoken_until: Some(raw_offset),
                reason: InterruptReason::UserBargeIn,
                tool_calls: Vec::new(),
                approvals: Vec::new(),
                next_item_ord: 1,
                now_ms: 50,
            });
            let aligned = closure.interrupted_info.spoken_until.unwrap();
            assert!(closure.interrupted_info.generated.is_char_boundary(aligned));
            assert!(aligned <= raw_offset.min(text.len()));
            // Must never panic when slicing the UTF-8 string.
            let _prefix = &closure.interrupted_info.generated[..aligned];
        }

        // Mid-character CJK offset specifically aligns downward to "你好".
        let mid_cjk = close_interrupted_turn(InFlightTurnState {
            turn_id: "t-cjk-mid".into(),
            generated: "你好世界".into(),
            spoken_until: Some(7),
            reason: InterruptReason::UserBargeIn,
            tool_calls: Vec::new(),
            approvals: Vec::new(),
            next_item_ord: 1,
            now_ms: 60,
        });
        assert_eq!(mid_cjk.interrupted_info.spoken_until, Some(6));
        assert_eq!(
            &mid_cjk.interrupted_info.generated[..mid_cjk.interrupted_info.spoken_until.unwrap()],
            "你好"
        );
    }
}
