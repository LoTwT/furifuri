//! Tool trait, deterministic `ToolRegistry`, and 3 built-in safe M1 tools covering all
//! three [`furifuri_core::CancelPolicy`] variants (`Abortable`, `NeedsUserConfirm`,
//! `MustComplete`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use furifuri_core::{
    ActionEgress, ActionPhase, ActionReversibility, ActionRisk, ActionRiskAssessment,
    ApprovalPolicy, BlobAttachment, CancelPolicy, ForegroundContext, compute_approval_binding_hash,
    floor_char_boundary,
};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::error::AgentError;
use crate::gemini::ensure_json_object_response;
use crate::provider::ToolDeclaration;

/// Default maximum serialized UTF-8 byte budget for a single persisted / model-bound tool
/// output JSON object (64 KiB). Oversized tool payloads are safely head+tail truncated.
pub const DEFAULT_MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;

/// Execution context passed into [`AgentTool::execute`].
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub conversation_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub cancel_token: CancellationToken,
    /// Whether the active LLM context for this tool step is tainted (e.g. screenshot,
    /// `UserPaste`, rolling-window historical image, or parallel tainting tool).
    pub is_context_tainted: bool,
    /// Whether the enclosing turn/task already holds the shared process-wide GUI lease
    /// (`SharedGuiLease`), allowing internal GUI/AX tools to re-enter without deadlocking.
    pub gui_lease_held: bool,
}

/// Read-only context supplied to [`AgentTool::assess_call`] for dynamic per-call M4 risk
/// assessment without adding breaking required fields to [`ToolContext`].
#[derive(Debug, Clone, Default)]
pub struct ToolAssessmentContext {
    pub conversation_id: String,
    pub turn_id: String,
    pub is_context_tainted: bool,
    pub user_utterance: String,
    pub foreground: Option<ForegroundContext>,
}

/// Structured output returned by a tool execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// Payload returned to the LLM (normalized to a JSON Object before persistence/wire replay).
    pub response: Value,
    pub is_error: bool,
    /// Optional content-addressed binary attachments (e.g. screenshots) stored in `BlobStore`.
    #[serde(default)]
    pub attachments: Vec<BlobAttachment>,
}

impl ToolOutput {
    /// Creates a successful JSON-Object tool result.
    pub fn ok(response: Value) -> Self {
        Self {
            response: ensure_json_object_response(response, false),
            is_error: false,
            attachments: Vec::new(),
        }
    }

    /// Creates a successful JSON-Object tool result carrying content-addressed [`BlobAttachment`]s.
    pub fn ok_with_attachments(response: Value, attachments: Vec<BlobAttachment>) -> Self {
        Self {
            response: ensure_json_object_response(response, false),
            is_error: false,
            attachments,
        }
    }

    /// Builder helper attaching content-addressed [`BlobAttachment`]s to a [`ToolOutput`].
    pub fn with_attachments(mut self, attachments: Vec<BlobAttachment>) -> Self {
        self.attachments = attachments;
        self
    }

    /// Creates an error JSON-Object tool result.
    pub fn err(message: impl Into<String>) -> Self {
        Self {
            response: json!({ "error": message.into() }),
            is_error: true,
            attachments: Vec::new(),
        }
    }
}

fn ceil_char_boundary(text: &str, min_bytes: usize) -> usize {
    let mut idx = min_bytes.min(text.len());
    while idx < text.len() && !text.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Normalizes a tool output to a JSON Object and enforces a UTF-8-safe head+tail byte ceiling
/// (`max_bytes`), always returning a valid JSON Object without splitting multi-byte UTF-8
/// characters.
pub fn truncate_tool_output_json(response: Value, is_error: bool, max_bytes: usize) -> Value {
    let obj = ensure_json_object_response(response, is_error);
    let Ok(serialized) = serde_json::to_string(&obj) else {
        return obj;
    };
    if serialized.len() <= max_bytes {
        return obj;
    }

    let original_bytes = serialized.len();
    let build_wrapper = |head: &str, tail: &str| -> Value {
        let mut map = Map::new();
        map.insert("_truncated".to_owned(), Value::Bool(true));
        map.insert(
            "_original_bytes".to_owned(),
            Value::Number(serde_json::Number::from(original_bytes)),
        );
        if is_error {
            map.insert("is_error".to_owned(), Value::Bool(true));
        }
        map.insert("_head".to_owned(), Value::String(head.to_owned()));
        map.insert("_tail".to_owned(), Value::String(tail.to_owned()));
        Value::Object(map)
    };

    let empty_wrapper = build_wrapper("", "");
    let empty_len = serde_json::to_string(&empty_wrapper)
        .map(|s| s.len())
        .unwrap_or(usize::MAX);
    if max_bytes <= empty_len {
        let mut minimal = Map::new();
        minimal.insert("_truncated".to_owned(), Value::Bool(true));
        minimal.insert(
            "_original_bytes".to_owned(),
            Value::Number(serde_json::Number::from(original_bytes)),
        );
        if is_error {
            minimal.insert("is_error".to_owned(), Value::Bool(true));
        }
        return Value::Object(minimal);
    }

    let mut content_budget = max_bytes - empty_len;
    loop {
        let head_budget = (content_budget * 3) / 5;
        let tail_budget = content_budget - head_budget;

        let head_end = floor_char_boundary(&serialized, head_budget);
        let tail_start = ceil_char_boundary(
            &serialized,
            serialized.len().saturating_sub(tail_budget).max(head_end),
        );

        let head = &serialized[..head_end];
        let tail = &serialized[tail_start..];
        let candidate = build_wrapper(head, tail);
        let candidate_len = serde_json::to_string(&candidate)
            .map(|s| s.len())
            .unwrap_or(usize::MAX);

        if candidate_len <= max_bytes || content_budget == 0 {
            return candidate;
        }

        // JSON string escaping (e.g. `"` -> `\"`) can expand bytes; shrink budget proportionally.
        let overshoot = candidate_len - max_bytes;
        content_budget = content_budget.saturating_sub(overshoot.max(content_budget / 4).max(1));
    }
}

/// Async tool interface registered in [`ToolRegistry`] and invoked by [`crate::AgentRuntime`].
pub trait AgentTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> Value;
    fn cancel_policy(&self) -> CancelPolicy;

    /// Determines when explicit user approval is required before executing this tool.
    ///
    /// Defaults to [`ApprovalPolicy::Always`] when `cancel_policy() == CancelPolicy::NeedsUserConfirm`,
    /// and [`ApprovalPolicy::Never`] otherwise.
    fn approval_policy(&self) -> ApprovalPolicy {
        if self.cancel_policy() == CancelPolicy::NeedsUserConfirm {
            ApprovalPolicy::Always
        } else {
            ApprovalPolicy::Never
        }
    }

    /// Lightweight structured risk descriptor for M4 policy evolution (defaults to read-only).
    fn action_risk(&self) -> ActionRisk {
        ActionRisk::default()
    }

    /// Dynamic per-call risk assessment evaluated by `AgentRuntime`'s M4 risk matrix before
    /// approval and re-verified immediately before `execute` to detect target/text drift.
    ///
    /// Defaults to deriving from [`Self::action_risk`] and [`Self::approval_summary`],
    /// preserving 100% source and behavioral compatibility for all existing tools.
    fn assess_call(&self, args: &Value, _ctx: &ToolAssessmentContext) -> ActionRiskAssessment {
        let risk = self.action_risk();
        let phase = match risk.reversibility {
            ActionReversibility::ReadOnly => ActionPhase::ReadOnly,
            ActionReversibility::Reversible
                if risk.egress == ActionEgress::External
                    && self.approval_policy() == ApprovalPolicy::Tainted =>
            {
                // Preserve full `ApprovalPolicy::Tainted` compatibility for existing
                // `Reversible + External + Tainted` tools (such as `OpenUrlTool`) relying on the
                // default implementation: clean turns auto-execute while tainted turns always
                // require approval. Tools explicitly overriding `assess_call` with
                // `ActionPhase::Commit + ActionEgress::External` still force approval even clean.
                ActionPhase::Stage
            }
            ActionReversibility::Reversible | ActionReversibility::Irreversible => {
                ActionPhase::Commit
            }
        };
        let target_summary = Some(self.approval_summary(args));
        let binding_hash = compute_approval_binding_hash(
            self.name(),
            None,
            target_summary.as_deref(),
            None,
        );
        ActionRiskAssessment {
            risk,
            phase,
            target_app_id: None,
            target_app: None,
            target_summary,
            text_payload: None,
            high_risk_sink: false,
            external_content_app: false,
            approval_binding_hash: Some(binding_hash),
            target_rect: None,
        }
    }

    /// Returns `true` when this tool injects untrusted external observations (e.g. screen capture
    /// or external page content) that taint the active LLM context.
    fn taints_context(&self) -> bool {
        false
    }

    /// Returns `true` when this tool performs a mutating desktop UI control action
    /// (`focus_and_type`, `press_element`, `submit_element`, `run_ui_sequence`) counted toward
    /// the per-turn UI action circuit breaker (`DEFAULT_MAX_UI_ACTIONS_PER_TURN`).
    fn counts_as_ui_action(&self) -> bool {
        false
    }

    /// Returns `true` when this tool interacts with desktop GUI / Accessibility / screen
    /// state and must be serialized through [`crate::SharedGuiLease`] (`Semaphore(1)`).
    fn requires_gui_lease(&self) -> bool {
        false
    }

    /// Returns the per-call quota weight consumed against `DEFAULT_MAX_UI_ACTIONS_PER_TURN`.
    ///
    /// Defaults to `1` when [`Self::counts_as_ui_action`] is `true` and `0` otherwise.
    /// Multi-step tools such as `run_ui_sequence` override this to return `steps.len()`,
    /// closing multi-step quota bypasses.
    fn ui_action_weight(&self, _args: &Value) -> usize {
        usize::from(self.counts_as_ui_action())
    }

    /// Returns the number of draft text-writing steps in this call counted toward the per-turn
    /// tainted anti-stitching ceiling (`>= 2` auto-admitted text writes trigger confirmation).
    fn staged_text_write_count(
        &self,
        _args: &Value,
        assessment: &ActionRiskAssessment,
        _user_utterance: &str,
    ) -> usize {
        usize::from(
            assessment.phase == ActionPhase::Stage
                && assessment
                    .text_payload
                    .as_deref()
                    .is_some_and(|s| !s.is_empty()),
        )
    }

    /// Optional fast preflight check run BEFORE UI action quota accounting and approval gating.
    ///
    /// Returning `Some(output)` short-circuits immediately and returns `output` as the tool's
    /// `FunctionResponse` without emitting `ApprovalRequested`, surfacing an approval card, or
    /// consuming the per-turn UI action circuit-breaker quota.
    fn preflight_before_approval(&self, _args: &Value) -> Option<ToolOutput> {
        None
    }

    /// Context-aware fast preflight check run BEFORE UI action quota accounting and approval
    /// gating, giving tools access to `ctx.turn_id` for owner-isolated snapshot validation.
    ///
    /// Defaults to delegating to [`Self::preflight_before_approval`].
    fn preflight_before_approval_with_ctx(
        &self,
        args: &Value,
        _ctx: &ToolAssessmentContext,
    ) -> Option<ToolOutput> {
        self.preflight_before_approval(args)
    }

    /// Human-readable approval card summary used when approval is required.
    fn approval_summary(&self, _args: &Value) -> String {
        format!("Allow tool `{}` to run", self.name())
    }

    /// Context-aware human-readable approval card summary used when approval is required,
    /// giving tools access to `ctx.turn_id` for owner-isolated snapshot lookup.
    ///
    /// Defaults to delegating to [`Self::approval_summary`].
    fn approval_summary_with_ctx(&self, args: &Value, _ctx: &ToolAssessmentContext) -> String {
        self.approval_summary(args)
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>>;
}

/// Thread-safe tool registry maintaining deterministic declaration ordering.
#[derive(Default)]
pub struct ToolRegistry {
    order: Vec<String>,
    tools: HashMap<String, Arc<dyn AgentTool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a registry pre-populated with Furifuri's production built-in tools:
    /// 1. `get_current_time` (`Abortable`)
    /// 2. `read_environment_summary` (`NeedsUserConfirm`)
    ///
    /// Intentionally excludes the test-only `record_turn_checkpoint` (`MustComplete`) placeholder
    /// so production LLMs never invoke it unnecessarily.
    pub fn with_production_builtin_tools() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(GetCurrentTimeTool));
        registry.register(Arc::new(ReadEnvironmentSummaryTool));
        registry
    }

    /// Creates a registry pre-populated with Furifuri's 3 built-in safe M1 tools covering all
    /// three `CancelPolicy` modes:
    /// 1. `get_current_time` (`Abortable`)
    /// 2. `read_environment_summary` (`NeedsUserConfirm`)
    /// 3. `record_turn_checkpoint` (`MustComplete`)
    pub fn with_builtin_tools() -> Self {
        let mut registry = Self::with_production_builtin_tools();
        registry.register(Arc::new(RecordTurnCheckpointTool::new()));
        registry
    }

    /// Registers or replaces a tool by its [`AgentTool::name`].
    pub fn register(&mut self, tool: Arc<dyn AgentTool>) {
        let name = tool.name().to_owned();
        if !self.tools.contains_key(&name) {
            self.order.push(name.clone());
        }
        self.tools.insert(name, tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn AgentTool>> {
        self.tools.get(name).cloned()
    }

    pub fn list_names(&self) -> Vec<String> {
        self.order.clone()
    }

    pub fn declarations(&self) -> Vec<ToolDeclaration> {
        self.order
            .iter()
            .filter_map(|name| self.tools.get(name))
            .map(|tool| ToolDeclaration {
                name: tool.name().to_owned(),
                description: tool.description().to_owned(),
                parameters_schema: tool.parameters_schema(),
            })
            .collect()
    }
}

/// Built-in safe tool #1 (`Abortable`): returns the current UTC timestamp.
#[derive(Debug, Default)]
pub struct GetCurrentTimeTool;

impl AgentTool for GetCurrentTimeTool {
    fn name(&self) -> &str {
        "get_current_time"
    }

    fn description(&self) -> &str {
        "Returns the current UTC timestamp (unix_ms, unix_secs, and ISO-8601 string)."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "label": {
                    "type": "string",
                    "description": "Optional caller label echoed back in the response."
                }
            }
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::Abortable
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        Box::pin(async move {
            if ctx.cancel_token.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::ZERO);
            let unix_ms = now.as_millis() as u64;
            let unix_secs = now.as_secs();
            let iso8601_utc = format_unix_secs_iso8601_utc(unix_secs);
            let label = args.get("label").and_then(Value::as_str);
            Ok(ToolOutput::ok(json!({
                "unix_ms": unix_ms,
                "unix_secs": unix_secs,
                "iso8601_utc": iso8601_utc,
                "label": label,
            })))
        })
    }
}

/// Built-in safe tool #2 (`NeedsUserConfirm`): returns a non-secret summary of host runtime
/// platform details after explicit user approval.
#[derive(Debug, Default)]
pub struct ReadEnvironmentSummaryTool;

impl AgentTool for ReadEnvironmentSummaryTool {
    fn name(&self) -> &str {
        "read_environment_summary"
    }

    fn description(&self) -> &str {
        "Reads a safe, non-secret host platform summary (OS, family, architecture, runtime version)."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "section": {
                    "type": "string",
                    "description": "Optional filter: 'all', 'platform', or 'runtime'."
                }
            }
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::NeedsUserConfirm
    }

    fn approval_summary(&self, args: &Value) -> String {
        let section = args
            .get("section")
            .and_then(Value::as_str)
            .unwrap_or("all");
        format!("Read non-secret host environment summary (section: `{section}`)")
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        Box::pin(async move {
            if ctx.cancel_token.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            let section = args
                .get("section")
                .and_then(Value::as_str)
                .unwrap_or("all");
            Ok(ToolOutput::ok(json!({
                "section": section,
                "os": std::env::consts::OS,
                "family": std::env::consts::FAMILY,
                "arch": std::env::consts::ARCH,
                "agent_crate": crate::CRATE_NAME,
                "agent_version": env!("CARGO_PKG_VERSION"),
            })))
        })
    }
}

/// Recorded entry persisted in memory by [`RecordTurnCheckpointTool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCheckpoint {
    pub checkpoint_id: String,
    pub conversation_id: String,
    pub turn_id: String,
    pub label: String,
    pub note: Option<String>,
    pub recorded_at_ms: u64,
}

/// Built-in safe tool #3 (`MustComplete`): atomically records a structured turn checkpoint.
///
/// Even when the user initiates barge-in or cancel while this tool is executing, the runtime
/// lets it finish and persist its real `FunctionResponse` before closing the interrupted turn.
#[derive(Debug)]
pub struct RecordTurnCheckpointTool {
    next_id: AtomicU64,
    checkpoints: Arc<Mutex<Vec<TurnCheckpoint>>>,
    simulated_delay: Duration,
}

impl Default for RecordTurnCheckpointTool {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordTurnCheckpointTool {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            checkpoints: Arc::new(Mutex::new(Vec::new())),
            simulated_delay: Duration::ZERO,
        }
    }

    /// Creates a checkpoint tool with a simulated write delay (useful for testing `MustComplete`
    /// semantics during concurrent barge-in / cancellation).
    pub fn with_delay(delay: Duration) -> Self {
        Self {
            next_id: AtomicU64::new(1),
            checkpoints: Arc::new(Mutex::new(Vec::new())),
            simulated_delay: delay,
        }
    }

    /// Returns a snapshot of all recorded checkpoints.
    pub fn checkpoints(&self) -> Vec<TurnCheckpoint> {
        self.checkpoints
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl AgentTool for RecordTurnCheckpointTool {
    fn name(&self) -> &str {
        "record_turn_checkpoint"
    }

    fn description(&self) -> &str {
        "Records an atomic turn checkpoint that completes cleanly before interruption closure."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "label": {
                    "type": "string",
                    "description": "Short checkpoint label."
                },
                "note": {
                    "type": "string",
                    "description": "Optional checkpoint detail."
                }
            },
            "required": ["label"]
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::MustComplete
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        Box::pin(async move {
            if !self.simulated_delay.is_zero() {
                tokio::time::sleep(self.simulated_delay).await;
            }
            let label = args
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("checkpoint")
                .to_owned();
            let note = args
                .get("note")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
            let checkpoint_id = format!("ckpt-{seq}");
            let recorded_at_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::ZERO)
                .as_millis() as u64;

            let entry = TurnCheckpoint {
                checkpoint_id: checkpoint_id.clone(),
                conversation_id: ctx.conversation_id,
                turn_id: ctx.turn_id.clone(),
                label: label.clone(),
                note: note.clone(),
                recorded_at_ms,
            };
            self.checkpoints
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(entry);

            Ok(ToolOutput::ok(json!({
                "recorded": true,
                "checkpoint_id": checkpoint_id,
                "turn_id": ctx.turn_id,
                "label": label,
                "note": note,
                "recorded_at_ms": recorded_at_ms,
            })))
        })
    }
}

/// Converts Unix epoch seconds into an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`)
/// using Howard Hinnant's civil-from-days algorithm (zero external crate dependencies).
pub fn format_unix_secs_iso8601_utc(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_registry_covers_all_three_cancel_policies() {
        let reg = ToolRegistry::with_builtin_tools();
        assert_eq!(
            reg.list_names(),
            vec![
                "get_current_time",
                "read_environment_summary",
                "record_turn_checkpoint",
            ]
        );
        assert_eq!(
            reg.get("get_current_time").unwrap().cancel_policy(),
            CancelPolicy::Abortable
        );
        assert_eq!(
            reg.get("read_environment_summary").unwrap().cancel_policy(),
            CancelPolicy::NeedsUserConfirm
        );
        assert_eq!(
            reg.get("record_turn_checkpoint").unwrap().cancel_policy(),
            CancelPolicy::MustComplete
        );
        assert_eq!(reg.declarations().len(), 3);
    }

    #[test]
    fn production_builtin_registry_excludes_record_turn_checkpoint() {
        let reg = ToolRegistry::with_production_builtin_tools();
        assert_eq!(
            reg.list_names(),
            vec!["get_current_time", "read_environment_summary"]
        );
        assert!(reg.get("get_current_time").is_some());
        assert!(reg.get("read_environment_summary").is_some());
        assert!(reg.get("record_turn_checkpoint").is_none());
        assert_eq!(reg.declarations().len(), 2);
    }

    #[test]
    fn iso8601_utc_conversion_matches_known_dates() {
        assert_eq!(format_unix_secs_iso8601_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_unix_secs_iso8601_utc(1_700_000_000),
            "2023-11-14T22:13:20Z"
        );
        assert_eq!(
            format_unix_secs_iso8601_utc(1_709_164_800),
            "2024-02-29T00:00:00Z"
        );
    }

    #[test]
    fn default_approval_policy_action_risk_and_taints_context_match_builtin_tools() {
        let reg = ToolRegistry::with_builtin_tools();
        let time = reg.get("get_current_time").unwrap();
        let env = reg.get("read_environment_summary").unwrap();
        let ckpt = reg.get("record_turn_checkpoint").unwrap();

        assert_eq!(time.approval_policy(), ApprovalPolicy::Never);
        assert_eq!(env.approval_policy(), ApprovalPolicy::Always);
        assert_eq!(ckpt.approval_policy(), ApprovalPolicy::Never);
        assert_eq!(time.action_risk(), ActionRisk::default());
        assert!(!time.taints_context());
        assert!(!env.taints_context());
    }

    #[test]
    fn truncate_tool_output_json_preserves_small_and_truncates_utf8_safely_with_head_and_tail() {
        let small = json!({ "ok": true, "text": "hello 世界" });
        assert_eq!(
            truncate_tool_output_json(small.clone(), false, DEFAULT_MAX_TOOL_OUTPUT_BYTES),
            small
        );

        // Oversized mixed Chinese + English + emoji + quotes payload must never panic on UTF-8
        // boundaries, must stay <= max_bytes, remain a valid JSON Object, and preserve head & tail.
        let head_marker = "HEAD_开头_🎉_";
        let tail_marker = "_结尾_🚀_TAIL";
        let middle = "中文内容与\"引号\"测试✨".repeat(800);
        let oversized = json!({
            "content": format!("{head_marker}{middle}{tail_marker}")
        });
        let max_bytes = 512;
        let truncated = truncate_tool_output_json(oversized, false, max_bytes);

        assert!(truncated.is_object());
        assert_eq!(truncated["_truncated"], json!(true));
        assert!(truncated["_original_bytes"].as_u64().unwrap() > max_bytes as u64);
        let serialized = serde_json::to_string(&truncated).unwrap();
        assert!(
            serialized.len() <= max_bytes,
            "truncated JSON ({} bytes) exceeded max_bytes ({max_bytes})",
            serialized.len()
        );
        let head = truncated["_head"].as_str().unwrap();
        let tail = truncated["_tail"].as_str().unwrap();
        assert!(head.contains("HEAD_开头_🎉"), "expected head marker in `{head}`");
        assert!(tail.contains("_结尾_🚀_TAIL"), "expected tail marker in `{tail}`");
    }
}
