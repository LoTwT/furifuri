//! Three deterministic desktop action tools (`open_app`, `open_url`, `reveal_path`)
//! registered into [`furifuri_agent::ToolRegistry`] without exposing any app-listing tool.

use std::sync::{Arc, RwLock};

use furifuri_agent::{AgentError, AgentTool, ToolContext, ToolOutput, ToolRegistry};
use furifuri_core::{
    ActionEgress, ActionReversibility, ActionRisk, ActionScope, ApprovalPolicy, CancelPolicy,
    DesktopSettings,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use crate::app_index::{AppResolution, resolve_app_query, sanitize_summary_text};
use crate::executor::DesktopActionExecutor;
use crate::path_guard::expand_and_validate_reveal_path;
use crate::url_guard::{
    MAX_APPROVAL_URL_CHARS, format_url_for_approval, validate_and_normalize_url,
};

/// Isolates synchronous filesystem / OS metadata reads inside `approval_summary` from
/// starving a multi-threaded Tokio worker pool while remaining safe on current-thread
/// or non-Tokio callers.
fn run_sync_io<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

/// Thread-safe dynamic policy holder shared between [`AgentHost`] settings persistence
/// and desktop action tools so toggling `Tainted` / `Always` takes effect immediately
/// without restarting the app.
#[derive(Debug, Clone)]
pub struct SharedDesktopPolicy {
    inner: Arc<RwLock<DesktopSettings>>,
}

impl Default for SharedDesktopPolicy {
    fn default() -> Self {
        Self::new(DesktopSettings::default())
    }
}

impl SharedDesktopPolicy {
    pub fn new(initial: DesktopSettings) -> Self {
        Self {
            inner: Arc::new(RwLock::new(initial.normalized())),
        }
    }

    /// Reads the current normalized [`DesktopSettings`] snapshot.
    pub fn snapshot(&self) -> DesktopSettings {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .normalized()
    }

    /// Updates the live [`DesktopSettings`] immediately (upgrades `Never` to `Tainted`).
    pub fn update(&self, settings: DesktopSettings) {
        let mut guard = self.inner.write().unwrap_or_else(|p| p.into_inner());
        *guard = settings.normalized();
    }
}

/// Deterministic desktop tool #1: launches a locally indexed application by name or bundle ID.
///
/// - `CancelPolicy::Abortable`, `taints_context() == false`;
/// - Default `ApprovalPolicy::Tainted` (dynamically switchable to `Always` via [`SharedDesktopPolicy`]);
/// - Authoritative `approval_summary` derived strictly from the local application index;
/// - Never accepts arbitrary executable paths or command-line arguments.
pub struct OpenAppTool {
    executor: Arc<dyn DesktopActionExecutor>,
    policy: SharedDesktopPolicy,
}

impl OpenAppTool {
    pub fn new(executor: Arc<dyn DesktopActionExecutor>, policy: SharedDesktopPolicy) -> Self {
        Self { executor, policy }
    }
}

impl AgentTool for OpenAppTool {
    fn name(&self) -> &str {
        "open_app"
    }

    fn description(&self) -> &str {
        "Opens a locally installed desktop application by name or bundle identifier. If multiple applications match closely, returns candidate choices for clarification instead of guessing."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "app_query": {
                    "type": "string",
                    "description": "Application display name or bundle identifier to open (e.g. 'Finder', 'Safari', 'WeChat', 'com.apple.Safari')."
                }
            },
            "required": ["app_query"]
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::Abortable
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        self.policy.snapshot().open_app_approval
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            reversibility: ActionReversibility::Reversible,
            egress: ActionEgress::Local,
            scope: ActionScope::App,
        }
    }

    fn taints_context(&self) -> bool {
        false
    }

    fn approval_summary(&self, args: &Value) -> String {
        let Some(query) = args.get("app_query").and_then(Value::as_str) else {
            return "解析应用名称（缺少 app_query 参数，不会启动程序）".to_owned();
        };

        let Ok(apps) = run_sync_io(|| self.executor.list_indexed_apps()) else {
            return "解析应用名称（本机应用索引暂时不可用，不会启动未知程序）".to_owned();
        };

        match resolve_app_query(&apps, query) {
            AppResolution::Matched(entry) => {
                let name = sanitize_summary_text(&entry.display_name, 64);
                let bundle = sanitize_summary_text(&entry.bundle_id, 96);
                if bundle.is_empty() {
                    format!("打开应用 {name}")
                } else {
                    format!("打开应用 {name}（{bundle}）")
                }
            }
            AppResolution::Ambiguous(candidates) => {
                let names = candidates
                    .iter()
                    .take(3)
                    .map(|c| sanitize_summary_text(&c.display_name, 32))
                    .collect::<Vec<_>>()
                    .join(" / ");
                format!(
                    "解析应用名称（存在 {} 个候选项：{}，不会直接启动）",
                    candidates.len(),
                    names
                )
            }
            AppResolution::NotFound => {
                "解析应用名称（未在本地应用索引中找到匹配项，不会启动程序）".to_owned()
            }
        }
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

            let Some(query) = args
                .get("app_query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
            else {
                return Ok(ToolOutput::err(
                    "missing required string parameter `app_query`",
                ));
            };

            let executor = Arc::clone(&self.executor);
            let list_handle = tokio::task::spawn_blocking(move || executor.list_indexed_apps());
            let apps = tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => return Err(AgentError::Cancelled),
                res = list_handle => match res {
                    Ok(Ok(apps)) => apps,
                    Ok(Err(err)) => return Ok(ToolOutput::err(err.to_string())),
                    Err(join_err) => {
                        return Ok(ToolOutput::err(format!(
                            "desktop app index task failed: {join_err}"
                        )));
                    }
                },
            };

            if ctx.cancel_token.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            match resolve_app_query(&apps, &query) {
                AppResolution::Matched(entry) => {
                    let executor = Arc::clone(&self.executor);
                    let launch_entry = entry.clone();
                    let launch_handle =
                        tokio::task::spawn_blocking(move || executor.launch_app(&launch_entry));
                    let launch_res = tokio::select! {
                        biased;
                        _ = ctx.cancel_token.cancelled() => return Err(AgentError::Cancelled),
                        res = launch_handle => res,
                    };
                    match launch_res {
                        Ok(Ok(())) => Ok(ToolOutput::ok(json!({
                            "status": "launched",
                            "display_name": entry.display_name,
                            "bundle_id": entry.bundle_id,
                            "app_path": entry.app_path.to_string_lossy(),
                        }))),
                        Ok(Err(err)) => Ok(ToolOutput::err(err.to_string())),
                        Err(join_err) => Ok(ToolOutput::err(format!(
                            "desktop launch task failed: {join_err}"
                        ))),
                    }
                }
                AppResolution::Ambiguous(candidates) => {
                    let candidate_list: Vec<Value> = candidates
                        .into_iter()
                        .map(|c| {
                            json!({
                                "display_name": c.display_name,
                                "bundle_id": c.bundle_id,
                            })
                        })
                        .collect();
                    Ok(ToolOutput::ok(json!({
                        "status": "ambiguous",
                        "query": query,
                        "candidates": candidate_list,
                    })))
                }
                AppResolution::NotFound => Ok(ToolOutput::ok(json!({
                    "status": "not_found",
                    "query": query,
                    "candidates": [],
                }))),
            }
        })
    }
}

/// Deterministic desktop tool #2: opens a strict `http://` or `https://` URL in the browser.
///
/// - `CancelPolicy::Abortable`, `taints_context() == false`;
/// - Default `ApprovalPolicy::Tainted` (core exfiltration defense; dynamically switchable to `Always`);
/// - Authoritative `approval_summary` displays the normalized URL including `host`, path, and full `query`.
pub struct OpenUrlTool {
    executor: Arc<dyn DesktopActionExecutor>,
    policy: SharedDesktopPolicy,
}

impl OpenUrlTool {
    pub fn new(executor: Arc<dyn DesktopActionExecutor>, policy: SharedDesktopPolicy) -> Self {
        Self { executor, policy }
    }
}

impl AgentTool for OpenUrlTool {
    fn name(&self) -> &str {
        "open_url"
    }

    fn description(&self) -> &str {
        "Opens a standard http:// or https:// web URL in the user's default browser."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "Standard http:// or https:// URL to open."
                }
            },
            "required": ["url"]
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::Abortable
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        self.policy.snapshot().open_url_approval
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            reversibility: ActionReversibility::Reversible,
            egress: ActionEgress::External,
            scope: ActionScope::System,
        }
    }

    fn taints_context(&self) -> bool {
        false
    }

    fn approval_summary(&self, args: &Value) -> String {
        let Some(raw_url) = args.get("url").and_then(Value::as_str) else {
            return "拒绝打开无效链接（缺少 url 参数，已拦截）".to_owned();
        };

        match validate_and_normalize_url(raw_url) {
            Ok(validated) => {
                let display_url = format_url_for_approval(&validated, MAX_APPROVAL_URL_CHARS);
                format!("打开网页 {display_url}")
            }
            Err(_) => "拒绝打开无效或不受支持的链接（仅允许 http/https，已拦截）".to_owned(),
        }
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

            let Some(raw_url) = args.get("url").and_then(Value::as_str) else {
                return Ok(ToolOutput::err("missing required string parameter `url`"));
            };

            let validated = match validate_and_normalize_url(raw_url) {
                Ok(v) => v,
                Err(err) => return Ok(ToolOutput::err(err.to_string())),
            };

            let executor = Arc::clone(&self.executor);
            let url_to_open = validated.normalized.clone();
            let open_handle =
                tokio::task::spawn_blocking(move || executor.open_url(&url_to_open));
            let open_res = tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => return Err(AgentError::Cancelled),
                res = open_handle => res,
            };

            match open_res {
                Ok(Ok(())) => Ok(ToolOutput::ok(json!({
                    "status": "opened",
                    "url": validated.normalized,
                    "host": validated.host,
                }))),
                Ok(Err(err)) => Ok(ToolOutput::err(err.to_string())),
                Err(join_err) => Ok(ToolOutput::err(format!(
                    "desktop open_url task failed: {join_err}"
                ))),
            }
        })
    }
}

/// Deterministic desktop tool #3: reveals an existing local file or folder in Finder without
/// executing it.
///
/// - `CancelPolicy::Abortable`, `ApprovalPolicy::Never`, `taints_context() == false`.
pub struct RevealPathTool {
    executor: Arc<dyn DesktopActionExecutor>,
}

impl RevealPathTool {
    pub fn new(executor: Arc<dyn DesktopActionExecutor>) -> Self {
        Self { executor }
    }
}

impl AgentTool for RevealPathTool {
    fn name(&self) -> &str {
        "reveal_path"
    }

    fn description(&self) -> &str {
        "Highlights an existing local file or folder in Finder without opening or executing it."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Local file or directory path to reveal in Finder (supports leading ~)."
                }
            },
            "required": ["path"]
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
            scope: ActionScope::App,
        }
    }

    fn taints_context(&self) -> bool {
        false
    }

    fn approval_summary(&self, args: &Value) -> String {
        match args
            .get("path")
            .and_then(Value::as_str)
            .and_then(|raw| run_sync_io(|| expand_and_validate_reveal_path(raw).ok()))
        {
            Some(path) => format!(
                "在访达中定位 {}",
                sanitize_summary_text(&path.to_string_lossy(), 160)
            ),
            None => "在访达中定位本地路径（路径无效或不存在）".to_owned(),
        }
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

            let Some(raw_path) = args
                .get("path")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
            else {
                return Ok(ToolOutput::err("missing required string parameter `path`"));
            };

            let resolve_handle =
                tokio::task::spawn_blocking(move || expand_and_validate_reveal_path(&raw_path));
            let resolved = tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => return Err(AgentError::Cancelled),
                res = resolve_handle => match res {
                    Ok(Ok(path)) => path,
                    Ok(Err(err)) => return Ok(ToolOutput::err(err.to_string())),
                    Err(join_err) => {
                        return Ok(ToolOutput::err(format!(
                            "desktop reveal_path resolve task failed: {join_err}"
                        )));
                    }
                },
            };

            if ctx.cancel_token.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            let executor = Arc::clone(&self.executor);
            let path_to_reveal = resolved.clone();
            let reveal_handle =
                tokio::task::spawn_blocking(move || executor.reveal_path(&path_to_reveal));
            let reveal_res = tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => return Err(AgentError::Cancelled),
                res = reveal_handle => res,
            };

            match reveal_res {
                Ok(Ok(())) => Ok(ToolOutput::ok(json!({
                    "status": "revealed",
                    "path": resolved.to_string_lossy(),
                }))),
                Ok(Err(err)) => Ok(ToolOutput::err(err.to_string())),
                Err(join_err) => Ok(ToolOutput::err(format!(
                    "desktop reveal_path task failed: {join_err}"
                ))),
            }
        })
    }
}

/// Registers only the 3 deterministic M3-PR2a desktop action tools (`open_app`, `open_url`,
/// `reveal_path`) into `registry`. Intentionally never exposes any `list_installed_apps` tool.
pub fn register_desktop_tools(
    registry: &mut ToolRegistry,
    executor: Arc<dyn DesktopActionExecutor>,
    policy: SharedDesktopPolicy,
) {
    registry.register(Arc::new(OpenAppTool::new(
        Arc::clone(&executor),
        policy.clone(),
    )));
    registry.register(Arc::new(OpenUrlTool::new(Arc::clone(&executor), policy)));
    registry.register(Arc::new(RevealPathTool::new(executor)));
}
