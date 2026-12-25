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
//!   `{ "status": "disabled_in_app_settings" }` without touching the database when disabled).
//! - Blocking `MemoryStore` / `SettingsStore` I/O is always offloaded via `spawn_blocking` and
//!   raced with `tokio::select! { biased; _ = ctx.cancel_token.cancelled() => ..., ... }` so
//!   the 2-thread Tokio runtime is never blocked and cancellation resolves in milliseconds.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use furifuri_core::{
    ActionEgress, ActionReversibility, ActionRisk, ActionScope, ApprovalPolicy, CancelCheck,
    CancelPolicy, DEFAULT_MEMORY_CATEGORY, MemoryStore, SettingsStore, StorageError,
    sanitize_single_line_text,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::error::AgentError;
use crate::tools::{AgentTool, ToolContext, ToolOutput, ToolRegistry};

const APPROVAL_SUMMARY_KEY_MAX_CHARS: usize = 64;
const APPROVAL_SUMMARY_CONTENT_MAX_CHARS: usize = 160;
const APPROVAL_SUMMARY_TARGET_MAX_CHARS: usize = 80;

/// Lightweight RAII guard marking `dropped` as `true` whenever a tool execution future is
/// dropped early (e.g. by an outer `tokio::select!` or timeout) before its blocking worker
/// completes and disarms the guard.
struct CancelOnDrop {
    dropped: Arc<AtomicBool>,
    armed: bool,
}

impl CancelOnDrop {
    fn new(dropped: Arc<AtomicBool>) -> Self {
        Self {
            dropped,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.dropped.store(true, Ordering::Release);
        }
    }
}

fn make_live_cancel_check(
    cancel_token: CancellationToken,
    dropped_flag: Arc<AtomicBool>,
) -> CancelCheck {
    Arc::new(move || cancel_token.is_cancelled() || dropped_flag.load(Ordering::Acquire))
}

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
            let dropped_flag = Arc::new(AtomicBool::new(false));
            let mut drop_guard = CancelOnDrop::new(Arc::clone(&dropped_flag));
            let cancel_check =
                make_live_cancel_check(ctx.cancel_token.clone(), Arc::clone(&dropped_flag));
            let check_for_worker = Arc::clone(&cancel_check);

            let work = tokio::task::spawn_blocking(move || -> Result<ToolOutput, AgentError> {
                if check_for_worker() {
                    return Err(AgentError::Cancelled);
                }
                let settings = settings_store.load_settings()?;
                if !settings.persona.memory_enabled {
                    return Ok(ToolOutput::ok(json!({
                        "status": "disabled_in_app_settings",
                        "saved": false,
                    })));
                }
                if check_for_worker() {
                    return Err(AgentError::Cancelled);
                }
                let record = memory_store
                    .upsert_memory_cancellable(
                        &key,
                        &content,
                        &category,
                        is_tainted,
                        now_unix_ms(),
                        Arc::clone(&check_for_worker),
                    )
                    .map_err(|err| match err {
                        StorageError::Cancelled => AgentError::Cancelled,
                        other => AgentError::Storage(other),
                    })?;
                Ok(ToolOutput::ok(json!({
                    "status": "saved",
                    "saved": true,
                    "memory": record,
                })))
            });

            tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => {
                    dropped_flag.store(true, Ordering::Release);
                    Err(AgentError::Cancelled)
                }
                res = work => {
                    drop_guard.disarm();
                    match res {
                        Ok(inner) => inner,
                        Err(join_err) => Err(AgentError::Internal(format!(
                            "remember_fact worker failed: {join_err}"
                        ))),
                    }
                }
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
            let dropped_flag = Arc::new(AtomicBool::new(false));
            let mut drop_guard = CancelOnDrop::new(Arc::clone(&dropped_flag));
            let cancel_check =
                make_live_cancel_check(ctx.cancel_token.clone(), Arc::clone(&dropped_flag));
            let check_for_worker = Arc::clone(&cancel_check);

            let work = tokio::task::spawn_blocking(move || -> Result<ToolOutput, AgentError> {
                if check_for_worker() {
                    return Err(AgentError::Cancelled);
                }
                let settings = settings_store.load_settings()?;
                if !settings.persona.memory_enabled {
                    return Ok(ToolOutput::ok(json!({
                        "status": "disabled_in_app_settings",
                        "deleted": false,
                    })));
                }
                if target.is_empty() {
                    return Ok(ToolOutput::err("key_or_id must not be empty"));
                }
                if check_for_worker() {
                    return Err(AgentError::Cancelled);
                }
                let deleted = memory_store
                    .delete_memory_cancellable(&target, Arc::clone(&check_for_worker))
                    .map_err(|err| match err {
                        StorageError::Cancelled => AgentError::Cancelled,
                        other => AgentError::Storage(other),
                    })?;
                Ok(ToolOutput::ok(json!({
                    "status": if deleted { "deleted" } else { "not_found" },
                    "deleted": deleted,
                    "key_or_id": target,
                })))
            });

            tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => {
                    dropped_flag.store(true, Ordering::Release);
                    Err(AgentError::Cancelled)
                }
                res = work => {
                    drop_guard.disarm();
                    match res {
                        Ok(inner) => inner,
                        Err(join_err) => Err(AgentError::Internal(format!(
                            "forget_fact worker failed: {join_err}"
                        ))),
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use furifuri_core::{AppSettings, MemoryRecord, StorageError, normalize_memory_key};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use tokio_util::sync::CancellationToken;

    struct DummyMemoryStore {
        rows: Mutex<Vec<MemoryRecord>>,
        delay: Duration,
        completed_ops: AtomicUsize,
    }

    impl DummyMemoryStore {
        fn new() -> Self {
            Self {
                rows: Mutex::new(Vec::new()),
                delay: Duration::ZERO,
                completed_ops: AtomicUsize::new(0),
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
            self.upsert_memory_cancellable(
                key,
                content,
                category,
                tainted,
                now_ms,
                Arc::new(|| false),
            )
        }
        fn upsert_memory_cancellable(
            &self,
            key: &str,
            content: &str,
            category: &str,
            tainted: bool,
            now_ms: u64,
            is_cancelled: CancelCheck,
        ) -> Result<MemoryRecord, StorageError> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if is_cancelled() {
                self.completed_ops.fetch_add(1, Ordering::Release);
                return Err(StorageError::Cancelled);
            }
            let mut rows = self.rows.lock().unwrap();
            let norm = normalize_memory_key(key);
            if let Some(existing) = rows.iter_mut().find(|r| normalize_memory_key(&r.key) == norm) {
                existing.key = key.to_owned();
                existing.content = content.to_owned();
                existing.category = category.to_owned();
                existing.tainted = tainted;
                existing.updated_at_ms = now_ms;
                self.completed_ops.fetch_add(1, Ordering::Release);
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
            self.completed_ops.fetch_add(1, Ordering::Release);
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
            self.delete_memory_cancellable(id_or_key, Arc::new(|| false))
        }
        fn delete_memory_cancellable(
            &self,
            id_or_key: &str,
            is_cancelled: CancelCheck,
        ) -> Result<bool, StorageError> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if is_cancelled() {
                self.completed_ops.fetch_add(1, Ordering::Release);
                return Err(StorageError::Cancelled);
            }
            let mut rows = self.rows.lock().unwrap();
            let norm = normalize_memory_key(id_or_key);
            let before = rows.len();
            rows.retain(|r| r.id != id_or_key && normalize_memory_key(&r.key) != norm);
            self.completed_ops.fetch_add(1, Ordering::Release);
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
            rows: Mutex::new(vec![MemoryRecord {
                id: "m-existing".into(),
                key: "existing".into(),
                content: "original fact".into(),
                category: "note".into(),
                tainted: false,
                created_at_ms: 100,
                updated_at_ms: 100,
            }]),
            delay: Duration::from_millis(120),
            completed_ops: AtomicUsize::new(0),
        });
        let settings = Arc::new(DummySettingsStore(Mutex::new(AppSettings::default())));
        let remember = RememberFactTool::new(mem.clone(), settings.clone());
        let forget = ForgetFactTool::new(mem.clone(), settings.clone());

        // Disabled toggle returns disabled_in_app_settings immediately without touching DB.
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
            gui_lease_held: false,
        };
        let out = remember
            .execute(json!({"key": "k", "content": "v"}), ctx_disabled.clone())
            .await
            .unwrap();
        assert_eq!(out.response["status"], json!("disabled_in_app_settings"));
        assert_eq!(mem.list_memories().unwrap().len(), 1);

        let out_forget = forget
            .execute(json!({"key_or_id": "existing"}), ctx_disabled)
            .await
            .unwrap();
        assert_eq!(out_forget.response["status"], json!("disabled_in_app_settings"));
        assert_eq!(mem.list_memories().unwrap().len(), 1);

        // Re-enable and verify Abortable cancellation completes in < 100ms despite 120ms
        // blocking op, AND detached workers never insert, overwrite, or delete persisted state!
        {
            let mut s = settings.load_settings().unwrap();
            s.persona.memory_enabled = true;
            settings.save_settings(&s).unwrap();
        }

        // 1. Cancelled remember_fact (insert) must NOT insert.
        let cancel_insert = CancellationToken::new();
        let trigger_insert = cancel_insert.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger_insert.cancel();
        });
        let started_insert = std::time::Instant::now();
        let err = remember
            .execute(
                json!({"key": "slow_insert", "content": "must not save"}),
                ToolContext {
                    conversation_id: "c1".into(),
                    turn_id: "t2".into(),
                    call_id: "call-2".into(),
                    cancel_token: cancel_insert,
                    is_context_tainted: true,
                    gui_lease_held: false,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::Cancelled));
        assert!(started_insert.elapsed() < Duration::from_millis(100));

        // 2. Cancelled remember_fact (overwrite existing) must NOT overwrite.
        let cancel_overwrite = CancellationToken::new();
        let trigger_overwrite = cancel_overwrite.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger_overwrite.cancel();
        });
        let err_ov = remember
            .execute(
                json!({"key": "existing", "content": "must not overwrite"}),
                ToolContext {
                    conversation_id: "c1".into(),
                    turn_id: "t3".into(),
                    call_id: "call-3".into(),
                    cancel_token: cancel_overwrite,
                    is_context_tainted: true,
                    gui_lease_held: false,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err_ov, AgentError::Cancelled));

        // 3. Cancelled forget_fact must NOT delete existing memory.
        let cancel_forget = CancellationToken::new();
        let trigger_forget = cancel_forget.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger_forget.cancel();
        });
        let started_forget = std::time::Instant::now();
        let err_del = forget
            .execute(
                json!({"key_or_id": "existing"}),
                ToolContext {
                    conversation_id: "c1".into(),
                    turn_id: "t4".into(),
                    call_id: "call-4".into(),
                    cancel_token: cancel_forget,
                    is_context_tainted: false,
                    gui_lease_held: false,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err_del, AgentError::Cancelled));
        assert!(started_forget.elapsed() < Duration::from_millis(100));

        // Explicitly wait for all 3 detached `spawn_blocking` workers to finish!
        let wait_start = std::time::Instant::now();
        while mem.completed_ops.load(Ordering::Acquire) < 3 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(2),
                "detached workers did not finish within 2s"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Assert zero mutation after all detached workers exited!
        let rows = mem.list_memories().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, "existing");
        assert_eq!(rows[0].content, "original fact");
        assert!(!rows[0].tainted);
    }

    /// M3-PR3 Required-1a: Simulates `AgentRuntime`'s outer `tokio::select! { biased; }`
    /// dropping `RememberFactTool::execute` and `ForgetFactTool::execute` futures directly
    /// (both via `turn_cancel.cancelled()` AND via an independent outer timeout drop where
    /// `ctx.cancel_token` is never even cancelled). Verifies RAII `CancelOnDrop` + live
    /// `CancelCheck` prevent any detached insert, overwrite, or delete.
    #[tokio::test]
    async fn required_1a_outer_select_drop_prevents_detached_memory_insert_overwrite_and_delete() {
        let mem = Arc::new(DummyMemoryStore {
            rows: Mutex::new(vec![MemoryRecord {
                id: "m-keep".into(),
                key: "keep_key".into(),
                content: "immutable content".into(),
                category: "preference".into(),
                tainted: false,
                created_at_ms: 100,
                updated_at_ms: 100,
            }]),
            delay: Duration::from_millis(120),
            completed_ops: AtomicUsize::new(0),
        });
        let settings = Arc::new(DummySettingsStore(Mutex::new(AppSettings::default())));
        let remember = RememberFactTool::new(mem.clone(), settings.clone());
        let forget = ForgetFactTool::new(mem.clone(), settings.clone());

        // Case 1: Outer `tokio::select! { biased; }` drops remember_fact (insert) on turn_cancel.
        let turn_cancel_1 = CancellationToken::new();
        let trigger_1 = turn_cancel_1.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger_1.cancel();
        });
        let ctx1 = ToolContext {
            conversation_id: "c1".into(),
            turn_id: "t1".into(),
            call_id: "call-drop-1".into(),
            cancel_token: turn_cancel_1.child_token(),
            is_context_tainted: false,
            gui_lease_held: false,
        };
        let dropped_1 = tokio::select! {
            biased;
            _ = turn_cancel_1.cancelled() => true,
            _res = remember.execute(json!({"key": "dropped_insert", "content": "nope"}), ctx1) => false,
        };
        assert!(dropped_1, "outer select must abort and drop remember_fact insert future");

        // Case 2: Outer `tokio::time::timeout` drops remember_fact (overwrite) WITHOUT cancelling token!
        // Proves RAII `CancelOnDrop` sets `dropped_flag` immediately on drop.
        let ctx2 = ToolContext {
            conversation_id: "c1".into(),
            turn_id: "t2".into(),
            call_id: "call-drop-2".into(),
            cancel_token: CancellationToken::new(),
            is_context_tainted: true,
            gui_lease_held: false,
        };
        let timed_out_2 = tokio::time::timeout(
            Duration::from_millis(20),
            remember.execute(json!({"key": "keep_key", "content": "corrupted"}), ctx2),
        )
        .await
        .is_err();
        assert!(timed_out_2, "outer timeout must drop remember_fact overwrite future");

        // Case 3: Outer `tokio::select! { biased; }` drops forget_fact on turn_cancel.
        let turn_cancel_3 = CancellationToken::new();
        let trigger_3 = turn_cancel_3.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger_3.cancel();
        });
        let ctx3 = ToolContext {
            conversation_id: "c1".into(),
            turn_id: "t3".into(),
            call_id: "call-drop-3".into(),
            cancel_token: turn_cancel_3.child_token(),
            is_context_tainted: false,
            gui_lease_held: false,
        };
        let dropped_3 = tokio::select! {
            biased;
            _ = turn_cancel_3.cancelled() => true,
            _res = forget.execute(json!({"key_or_id": "keep_key"}), ctx3) => false,
        };
        assert!(dropped_3, "outer select must abort and drop forget_fact future");

        // Explicitly wait for all 3 detached `spawn_blocking` workers to exit.
        let wait_start = std::time::Instant::now();
        while mem.completed_ops.load(Ordering::Acquire) < 3 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(2),
                "detached workers did not finish within 2s"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Assert zero insert, zero overwrite, zero delete!
        let rows = mem.list_memories().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "m-keep");
        assert_eq!(rows[0].key, "keep_key");
        assert_eq!(rows[0].content, "immutable content");
        assert!(!rows[0].tainted);
    }
}
