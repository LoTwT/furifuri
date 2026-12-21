//! Tool trait, deterministic `ToolRegistry`, and 3 built-in safe M1 tools covering all
//! three [`furifuri_core::CancelPolicy`] variants (`Abortable`, `NeedsUserConfirm`,
//! `MustComplete`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use furifuri_core::CancelPolicy;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::error::AgentError;
use crate::gemini::ensure_json_object_response;
use crate::provider::ToolDeclaration;

/// Execution context passed into [`AgentTool::execute`].
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub conversation_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub cancel_token: CancellationToken,
}

/// Structured output returned by a tool execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// Payload returned to the LLM (normalized to a JSON Object before persistence/wire replay).
    pub response: Value,
    pub is_error: bool,
}

impl ToolOutput {
    /// Creates a successful JSON-Object tool result.
    pub fn ok(response: Value) -> Self {
        Self {
            response: ensure_json_object_response(response, false),
            is_error: false,
        }
    }

    /// Creates an error JSON-Object tool result.
    pub fn err(message: impl Into<String>) -> Self {
        Self {
            response: json!({ "error": message.into() }),
            is_error: true,
        }
    }
}

/// Async tool interface registered in [`ToolRegistry`] and invoked by [`crate::AgentRuntime`].
pub trait AgentTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> Value;
    fn cancel_policy(&self) -> CancelPolicy;

    /// Human-readable approval card summary used when `cancel_policy() == CancelPolicy::NeedsUserConfirm`.
    fn approval_summary(&self, _args: &Value) -> String {
        format!("Allow tool `{}` to run", self.name())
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

    /// Creates a registry pre-populated with Furifuri's 3 built-in safe M1 tools covering all
    /// three `CancelPolicy` modes:
    /// 1. `get_current_time` (`Abortable`)
    /// 2. `read_environment_summary` (`NeedsUserConfirm`)
    /// 3. `record_turn_checkpoint` (`MustComplete`)
    pub fn with_builtin_tools() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(GetCurrentTimeTool));
        registry.register(Arc::new(ReadEnvironmentSummaryTool));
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
}
