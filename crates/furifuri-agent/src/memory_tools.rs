//! Explicit long-term memory tools (`remember_fact` and `forget_fact`) backed purely by
//! `furifuri_core::{MemoryStore, SettingsStore}` (zero dependency on `furifuri-storage` or
//! `furifuri-desktop`).
//!
//! Security & runtime invariants:
//! - Both tools declare `CancelPolicy::Abortable` and `ApprovalPolicy::Tainted`:
//!   - In clean turns, `remember_fact` / `forget_fact` execute without an approval dialog and
//!     persist `tainted: false`.
//!   - In tainted turns (screenshots, `UserPaste`, rolling-window images, or parallel tainting
//!     tools), `AgentRuntime` enforces explicit user approval with a deterministically sanitized
//!     summary, and approved writes are tagged `tainted: true`.
//! - Both tools honor `settings.persona.memory_enabled` dynamically (returning
//!   `{ "status": "disabled_by_user" }` without touching the database when disabled).
//! - Blocking `MemoryStore` / `SettingsStore` I/O is always offloaded via `spawn_blocking` and
//!   raced with `tokio::select! { biased; _ = ctx.cancel_token.cancelled() => ..., ... }` so
//!   the 2-thread Tokio runtime is never blocked and cancellation resolves in milliseconds.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use furifuri_core::{
    ActionEgress, ActionReversibility, ActionRisk, ActionScope, ApprovalPolicy, CancelPolicy,
    DEFAULT_MEMORY_CATEGORY, MemoryStore, SettingsStore, sanitize_single_line_text,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use crate::error::AgentError;
use crate::tools::{AgentTool, ToolContext, ToolOutput, ToolRegistry};

const APPROVAL_SUMMARY_KEY_MAX_CHARS: usize = 64;
const APPROVAL_SUMMARY_CONTENT_MAX_CHARS: usize = 160;
const APPROVAL_SUMMARY_TARGET_MAX_CHARS: usize = 80;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

fn format_bounded_summary_piece(raw: &str, max_chars: usize) -> String {
    let probe = sanitize_single_line_text(raw, max_chars.saturating_add(1));
    if probe.chars().count() > max_chars {
        let truncated: String = probe.chars().take(max_chars).collect();
        format!("{}…", truncated.trim_end())
    } else {
        probe
    }
}

/// Registers `remember_fact` and `forget_fact` on `registry`.
pub fn register_memory_tools(
    registry: &mut ToolRegistry,
    memory_store: Arc<dyn MemoryStore>,
    settings: Arc<dyn SettingsStore>,
) {
    registry.register(Arc::new(RememberFactTool::new(
        Arc::clone(&memory_store),
        Arc::clone(&settings),
    )));
    registry.register(Arc::new(ForgetFactTool::new(memory_store, settings)));
}

/// Explicit long-term memory write tool (`remember_fact`).
pub struct RememberFactTool {
    memory_store: Arc<dyn MemoryStore>,
    settings: Arc<dyn SettingsStore>,
}

impl RememberFactTool {
    pub fn new(memory_store: Arc<dyn MemoryStore>, settings: Arc<dyn SettingsStore>) -> Self {
        Self {
            memory_store,
            settings,
        }
    }
}

impl AgentTool for RememberFactTool {
    fn name(&self) -> &str {
        "remember_fact"
    }

    fn description(&self) -> &str {
        "Saves or updates a concise long-term memory fact about the user (preferences, profile, workflow, or notes). Use only when the user explicitly asks to remember something or shares a durable preference."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "key": {
                    "type": "string",
                    "description": "Short topic key (<= 128 chars), case-insensitively deduplicated on update."
                },
                "content": {
                    "type": "string",
                    "description": "Concise factual content to remember (<= 512 chars)."
                },
                "category": {
                    "type": "string",
                    "description": "Optional category such as 'preference', 'profile', 'workflow', or 'note' (default: 'note')."
                }
            },
            "required": ["key", "content"]
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::Abortable
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        ApprovalPolicy::Tainted
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            scope: ActionScope::App,
            reversibility: ActionReversibility::Reversible,
            egress: ActionEgress::None,
        }
    }

    fn approval_summary(&self, args: &Value) -> String {
        let raw_key = args.get("key").and_then(Value::as_str).unwrap_or("");
        let raw_content = args.get("content").and_then(Value::as_str).unwrap_or("");
        let safe_key = format_bounded_summary_piece(raw_key, APPROVAL_SUMMARY_KEY_MAX_CHARS);
        let safe_content =
            format_bounded_summary_piece(raw_content, APPROVAL_SUMMARY_CONTENT_MAX_CHARS);
        let display_key = if safe_key.is_empty() {
            "未命名记忆"
        } else {
            safe_key.as_str()
        };
        format!("记住一条长期记忆：[{display_key}] {safe_content}")
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        let memory_store = Arc::clone(&self.memory_store);
        let settings_store = Arc::clone(&self.settings);
        Box::pin(async move {
            if ctx.cancel_token.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            let key = args
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let category = args
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_MEMORY_CATEGORY)
                .to_owned();
            let is_tainted = ctx.is_context_tainted;
            let cancel_for_worker = ctx.cancel_token.clone();

            let work = tokio::task::spawn_blocking(move || -> Result<ToolOutput, AgentError> {
                if cancel_for_worker.is_cancelled() {
                    return Err(AgentError::Cancelled);
                }
                let settings = settings_store.load_settings()?;
                if !settings.persona.memory_enabled {
                    return Ok(ToolOutput::ok(json!({
                        "status": "disabled_by_user",
                        "saved": false,
                    })));
                }
                if cancel_for_worker.is_cancelled() {
                    return Err(AgentError::Cancelled);
                }
                let record = memory_store.upsert_memory(
                    &key,
                    &content,
                    &category,
                    is_tainted,
                    now_unix_ms(),
                )?;
                Ok(ToolOutput::ok(json!({
                    "status": "saved",
                    "saved": true,
                    "memory": record,
                })))
            });

            tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => Err(AgentError::Cancelled),
                res = work => match res {
                    Ok(inner) => inner,
                    Err(join_err) => Err(AgentError::Internal(format!(
                        "remember_fact worker failed: {join_err}"
                    ))),
                },
            }
        })
    }
}

/// Explicit long-term memory delete tool (`forget_fact`).
pub struct ForgetFactTool {
    memory_store: Arc<dyn MemoryStore>,
    settings: Arc<dyn SettingsStore>,
}

impl ForgetFactTool {
    pub fn new(memory_store: Arc<dyn MemoryStore>, settings: Arc<dyn SettingsStore>) -> Self {
        Self {
            memory_store,
            settings,
        }
    }
}

impl AgentTool for ForgetFactTool {
    fn name(&self) -> &str {
        "forget_fact"
    }

    fn description(&self) -> &str {
        "Deletes an existing long-term memory fact by its id or key when the user asks to forget it."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "key_or_id": {
                    "type": "string",
                    "description": "The memory id or topic key to delete."
                }
            },
            "required": ["key_or_id"]
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::Abortable
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        ApprovalPolicy::Tainted
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            scope: ActionScope::App,
            reversibility: ActionReversibility::Reversible,
            egress: ActionEgress::None,
        }
    }

    fn approval_summary(&self, args: &Value) -> String {
        let raw_target = args
            .get("key_or_id")
            .or_else(|| args.get("key"))
            .or_else(|| args.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let safe_target = format_bounded_summary_piece(raw_target, APPROVAL_SUMMARY_TARGET_MAX_CHARS);
        let display = if safe_target.is_empty() {
            "未指定记忆"
        } else {
            safe_target.as_str()
        };
        format!("忘记一条长期记忆：[{display}]")
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        let memory_store = Arc::clone(&self.memory_store);
        let settings_store = Arc::clone(&self.settings);
        Box::pin(async move {
            if ctx.cancel_token.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            let target = args
                .get("key_or_id")
                .or_else(|| args.get("key"))
                .or_else(|| args.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let cancel_for_worker = ctx.cancel_token.clone();

            let work = tokio::task::spawn_blocking(move || -> Result<ToolOutput, AgentError> {
                if cancel_for_worker.is_cancelled() {
                    return Err(AgentError::Cancelled);
                }
                let settings = settings_store.load_settings()?;
                if !settings.persona.memory_enabled {
                    return Ok(ToolOutput::ok(json!({
                        "status": "disabled_by_user",
                        "deleted": false,
                    })));
                }
                if target.is_empty() {
                    return Ok(ToolOutput::err("key_or_id must not be empty"));
                }
                if cancel_for_worker.is_cancelled() {
                    return Err(AgentError::Cancelled);
                }
                let deleted = memory_store.delete_memory(&target)?;
                Ok(ToolOutput::ok(json!({
                    "status": if deleted { "deleted" } else { "not_found" },
                    "deleted": deleted,
                    "key_or_id": target,
                })))
            });

            tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => Err(AgentError::Cancelled),
                res = work => match res {
                    Ok(inner) => inner,
                    Err(join_err) => Err(AgentError::Internal(format!(
                        "forget_fact worker failed: {join_err}"
                    ))),
                },
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use furifuri_core::{AppSettings, MemoryRecord, StorageError, normalize_memory_key};
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    struct DummyMemoryStore {
        rows: Mutex<Vec<MemoryRecord>>,
        delay: Duration,
    }

    impl DummyMemoryStore {
        fn new() -> Self {
            Self {
                rows: Mutex::new(Vec::new()),
                delay: Duration::ZERO,
            }
        }
    }

    impl MemoryStore for DummyMemoryStore {
        fn list_memories(&self) -> Result<Vec<MemoryRecord>, StorageError> {
            Ok(self.rows.lock().unwrap().clone())
        }
        fn get_memory(&self, id_or_key: &str) -> Result<Option<MemoryRecord>, StorageError> {
            let norm = normalize_memory_key(id_or_key);
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|r| r.id == id_or_key || normalize_memory_key(&r.key) == norm)
                .cloned())
        }
        fn upsert_memory(
            &self,
            key: &str,
            content: &str,
            category: &str,
            tainted: bool,
            now_ms: u64,
        ) -> Result<MemoryRecord, StorageError> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            let mut rows = self.rows.lock().unwrap();
            let norm = normalize_memory_key(key);
            if let Some(existing) = rows.iter_mut().find(|r| normalize_memory_key(&r.key) == norm) {
                existing.key = key.to_owned();
                existing.content = content.to_owned();
                existing.category = category.to_owned();
                existing.tainted = tainted;
                existing.updated_at_ms = now_ms;
                return Ok(existing.clone());
            }
            let rec = MemoryRecord {
                id: format!("m-{}", rows.len() + 1),
                key: key.to_owned(),
                content: content.to_owned(),
                category: category.to_owned(),
                tainted,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            };
            rows.push(rec.clone());
            Ok(rec)
        }
        fn update_memory(
            &self,
            id: &str,
            key: &str,
            content: &str,
            category: &str,
            tainted: bool,
            now_ms: u64,
        ) -> Result<MemoryRecord, StorageError> {
            let mut rows = self.rows.lock().unwrap();
            let Some(existing) = rows.iter_mut().find(|r| r.id == id) else {
                return Err(StorageError::NotFound(id.to_owned()));
            };
            existing.key = key.to_owned();
            existing.content = content.to_owned();
            existing.category = category.to_owned();
            existing.tainted = tainted;
            existing.updated_at_ms = now_ms;
            Ok(existing.clone())
        }
        fn delete_memory(&self, id_or_key: &str) -> Result<bool, StorageError> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            let mut rows = self.rows.lock().unwrap();
            let norm = normalize_memory_key(id_or_key);
            let before = rows.len();
            rows.retain(|r| r.id != id_or_key && normalize_memory_key(&r.key) != norm);
            Ok(rows.len() != before)
        }
        fn clear_memories(&self) -> Result<u64, StorageError> {
            let mut rows = self.rows.lock().unwrap();
            let n = rows.len() as u64;
            rows.clear();
            Ok(n)
        }
    }

    struct DummySettingsStore(Mutex<AppSettings>);

    impl SettingsStore for DummySettingsStore {
        fn load_settings(&self) -> Result<AppSettings, StorageError> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn save_settings(&self, settings: &AppSettings) -> Result<(), StorageError> {
            *self.0.lock().unwrap() = settings.clone();
            Ok(())
        }
    }

    #[test]
    fn memory_tools_policies_and_sanitized_approval_summaries() {
        let mem = Arc::new(DummyMemoryStore::new());
        let settings = Arc::new(DummySettingsStore(Mutex::new(AppSettings::default())));
        let remember = RememberFactTool::new(mem.clone(), settings.clone());
        let forget = ForgetFactTool::new(mem, settings);

        assert_eq!(remember.cancel_policy(), CancelPolicy::Abortable);
        assert_eq!(remember.approval_policy(), ApprovalPolicy::Tainted);
        assert_eq!(forget.cancel_policy(), CancelPolicy::Abortable);
        assert_eq!(forget.approval_policy(), ApprovalPolicy::Tainted);

        let summary = remember.approval_summary(&json!({
            "key": "coffee\u{202E}\norder",
            "content": "oat\u{0007}\u{202E} latte\nno sugar"
        }));
        assert_eq!(summary, "记住一条长期记忆：[coffee order] oat latte no sugar");
        assert!(!furifuri_core::contains_bidi_control(&summary));

        let forget_summary = forget.approval_summary(&json!({
            "key_or_id": "coffee\u{202E}_order"
        }));
        assert_eq!(forget_summary, "忘记一条长期记忆：[coffee_order]");
        assert!(!furifuri_core::contains_bidi_control(&forget_summary));
    }

    #[tokio::test]
    async fn memory_tools_honor_disabled_toggle_and_fast_abortable_cancel() {
        let mem = Arc::new(DummyMemoryStore {
            rows: Mutex::new(Vec::new()),
            delay: Duration::from_millis(300),
        });
        let settings = Arc::new(DummySettingsStore(Mutex::new(AppSettings::default())));
        let remember = RememberFactTool::new(mem.clone(), settings.clone());
        let forget = ForgetFactTool::new(mem.clone(), settings.clone());

        // Disabled toggle returns disabled_by_user immediately without touching DB.
        {
            let mut s = settings.load_settings().unwrap();
            s.persona.memory_enabled = false;
            settings.save_settings(&s).unwrap();
        }
        let ctx_disabled = ToolContext {
            conversation_id: "c1".into(),
            turn_id: "t1".into(),
            call_id: "call-1".into(),
            cancel_token: CancellationToken::new(),
            is_context_tainted: false,
        };
        let out = remember
            .execute(json!({"key": "k", "content": "v"}), ctx_disabled.clone())
            .await
            .unwrap();
        assert_eq!(out.response["status"], json!("disabled_by_user"));
        assert!(mem.list_memories().unwrap().is_empty());

        let out_forget = forget
            .execute(json!({"key_or_id": "k"}), ctx_disabled)
            .await
            .unwrap();
        assert_eq!(out_forget.response["status"], json!("disabled_by_user"));

        // Re-enable and verify Abortable cancellation completes in < 120ms despite 300ms blocking op.
        {
            let mut s = settings.load_settings().unwrap();
            s.persona.memory_enabled = true;
            settings.save_settings(&s).unwrap();
        }
        let cancel_token = CancellationToken::new();
        let trigger = cancel_token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            trigger.cancel();
        });
        let ctx_cancel = ToolContext {
            conversation_id: "c1".into(),
            turn_id: "t2".into(),
            call_id: "call-2".into(),
            cancel_token,
            is_context_tainted: true,
        };
        let started = std::time::Instant::now();
        let err = remember
            .execute(json!({"key": "slow", "content": "value"}), ctx_cancel)
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::Cancelled));
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "Abortable remember_fact cancel should resolve promptly, took {:?}",
            started.elapsed()
        );
    }
}
