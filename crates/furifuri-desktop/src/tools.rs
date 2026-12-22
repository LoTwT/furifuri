//! Deterministic desktop action tools (`open_app`, `open_url`, `reveal_path`) and
//! on-demand single-frame screen capture tool (`capture_screen`) registered into
//! [`furifuri_agent::ToolRegistry`] without exposing any app-listing tool.

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use furifuri_agent::{AgentError, AgentTool, ToolContext, ToolOutput, ToolRegistry};
use furifuri_core::{
    ActionEgress, ActionReversibility, ActionRisk, ActionScope, ApprovalPolicy, BlobAttachment,
    BlobStore, CancelPolicy, DesktopSettings,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use crate::app_index::{AppResolution, resolve_app_query, sanitize_summary_text};
use crate::error::DesktopError;
use crate::executor::DesktopActionExecutor;
use crate::path_guard::expand_and_validate_reveal_path;
use crate::screen_capture::{
    DEFAULT_SCREEN_CAPTURE_TIMEOUT, ScreenCaptureExecutor, ScreenCaptureNoticeCallback,
    ScreenCapturePermissionStatus, ScreenCapturePrivacyEvent,
};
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

/// On-demand single-frame screen observation tool (`capture_screen`).
///
/// - `CancelPolicy::Abortable`, `ApprovalPolicy::Never` (guarded by the opt-in
///   `DesktopSettings::screen_capture_enabled` privacy master toggle, macOS TCC preflight,
///   and visible host Capsule privacy indicator), **`taints_context() == true`**;
/// - Writes captured JPEG bytes directly into [`BlobStore`] and returns a content-addressed
///   [`BlobAttachment`] (never `$ref` and never Base64 in JSON text);
/// - Enforces a strict `3s` timeout (configurable for tests) + millisecond `Abortable` cancel.
pub struct CaptureScreenTool {
    executor: Arc<dyn ScreenCaptureExecutor>,
    blobs: Arc<BlobStore>,
    policy: SharedDesktopPolicy,
    timeout: Duration,
    on_captured: Option<ScreenCaptureNoticeCallback>,
}

impl CaptureScreenTool {
    pub fn new(
        executor: Arc<dyn ScreenCaptureExecutor>,
        blobs: Arc<BlobStore>,
        policy: SharedDesktopPolicy,
    ) -> Self {
        Self {
            executor,
            blobs,
            policy,
            timeout: DEFAULT_SCREEN_CAPTURE_TIMEOUT,
            on_captured: None,
        }
    }

    /// Overrides the single-frame capture timeout (defaults to `3s`).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }

    /// Installs a host privacy notification callback invoked immediately on every successful capture.
    pub fn with_privacy_callback(mut self, callback: ScreenCaptureNoticeCallback) -> Self {
        self.on_captured = Some(callback);
        self
    }
}

impl AgentTool for CaptureScreenTool {
    fn name(&self) -> &str {
        "capture_screen"
    }

    fn description(&self) -> &str {
        "Captures a single on-demand screenshot of the active desktop display (excluding Furifuri's own windows) to visually inspect what is currently on screen. Only works when the user has enabled screen capture in Settings and granted Screen Recording permission."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "reason": {
                    "type": "string",
                    "description": "Brief explanation of why inspecting the current screen helps answer the user's request."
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
            egress: ActionEgress::Local,
            scope: ActionScope::System,
        }
    }

    fn taints_context(&self) -> bool {
        true
    }

    fn approval_summary(&self, _args: &Value) -> String {
        "按需截取当前屏幕单帧图像（不包含 Furifuri 自身窗口）".to_owned()
    }

    fn execute<'a>(
        &'a self,
        _args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, AgentError>> {
        Box::pin(async move {
            if ctx.cancel_token.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            if !self.policy.snapshot().screen_capture_enabled {
                return Ok(ToolOutput::ok(json!({
                    "status": "disabled_by_user",
                    "message": "Screen capture is disabled in Settings. Ask the user to enable 'Allow on-demand screen capture' in Settings -> Desktop Actions Security."
                })));
            }

            match self.executor.permission_status() {
                ScreenCapturePermissionStatus::Denied => {
                    return Ok(ToolOutput::ok(json!({
                        "status": "permission_required",
                        "message": "Screen Recording permission has not been granted. Ask the user to grant permission in Settings -> Desktop Actions Security."
                    })));
                }
                ScreenCapturePermissionStatus::Unsupported => {
                    return Ok(ToolOutput::ok(json!({
                        "status": "unsupported",
                        "message": "On-demand screen capture is not supported on this OS or platform."
                    })));
                }
                ScreenCapturePermissionStatus::Granted => {}
            }

            let executor = Arc::clone(&self.executor);
            let blobs = Arc::clone(&self.blobs);
            let timeout = self.timeout;
            let started = Instant::now();
            let worker_cancel = ctx.cancel_token.child_token();
            let cancel_for_worker = worker_cancel.clone();
            let capture_handle = tokio::task::spawn_blocking(move || {
                if cancel_for_worker.is_cancelled() {
                    return Err(DesktopError::TimedOut(
                        "screen capture cancelled before execution".to_owned(),
                    ));
                }
                let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
                    return Err(DesktopError::TimedOut(format!(
                        "screen capture timed out after {}ms",
                        timeout.as_millis()
                    )));
                };
                if remaining.is_zero() {
                    return Err(DesktopError::TimedOut(format!(
                        "screen capture timed out after {}ms",
                        timeout.as_millis()
                    )));
                }

                let frame = executor.capture_single_frame(remaining)?;

                // Re-check cancellation and timeout BEFORE writing to BlobStore so a detached
                // blocking worker never silently persists bytes after cancel/timeout.
                if cancel_for_worker.is_cancelled() || started.elapsed() >= timeout {
                    return Err(DesktopError::TimedOut(format!(
                        "screen capture cancelled or timed out after {}ms before persistence",
                        started.elapsed().as_millis()
                    )));
                }

                let record = blobs.put(&frame.jpeg_bytes, frame.mime()).map_err(|err| {
                    DesktopError::ExecutionFailed(format!(
                        "failed to store captured screenshot in BlobStore: {err}"
                    ))
                })?;

                // Roll back newly created blob if cancel/timeout raced with disk write.
                if cancel_for_worker.is_cancelled() || started.elapsed() >= timeout {
                    if !record.deduplicated {
                        let _ = blobs.remove(&record.blob_id);
                    }
                    return Err(DesktopError::TimedOut(format!(
                        "screen capture cancelled or timed out during persistence after {}ms",
                        started.elapsed().as_millis()
                    )));
                }

                Ok::<_, DesktopError>((frame, record))
            });

            let timed_result = tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => {
                    worker_cancel.cancel();
                    return Err(AgentError::Cancelled);
                }
                res = tokio::time::timeout(timeout, capture_handle) => res,
            };

            let (frame, record) = match timed_result {
                Ok(Ok(Ok(pair))) => pair,
                Ok(Ok(Err(DesktopError::PermissionRequired(msg)))) => {
                    return Ok(ToolOutput::ok(json!({
                        "status": "permission_required",
                        "message": msg,
                    })));
                }
                Ok(Ok(Err(
                    DesktopError::UnsupportedOs(msg) | DesktopError::UnsupportedPlatform(msg),
                ))) => {
                    return Ok(ToolOutput::ok(json!({
                        "status": "unsupported",
                        "message": msg,
                    })));
                }
                Ok(Ok(Err(DesktopError::DisabledByUser(msg)))) => {
                    return Ok(ToolOutput::ok(json!({
                        "status": "disabled_by_user",
                        "message": msg,
                    })));
                }
                Ok(Ok(Err(err))) => {
                    return Ok(ToolOutput::err(err.to_string()));
                }
                Ok(Err(join_err)) => {
                    return Ok(ToolOutput::err(format!(
                        "screen capture worker task failed: {join_err}"
                    )));
                }
                Err(_elapsed) => {
                    worker_cancel.cancel();
                    return Ok(ToolOutput::err(format!(
                        "screen capture timed out after {}ms",
                        timeout.as_millis()
                    )));
                }
            };

            if ctx.cancel_token.is_cancelled() {
                if !record.deduplicated {
                    let _ = self.blobs.remove(&record.blob_id);
                }
                return Err(AgentError::Cancelled);
            }

            if let Some(cb) = self.on_captured.as_ref() {
                cb(ScreenCapturePrivacyEvent {
                    display_id: frame.meta.display_id,
                    width_px: frame.meta.image_width_px,
                    height_px: frame.meta.image_height_px,
                    byte_len: record.byte_len,
                    captured_at_ms: frame.meta.captured_at_ms,
                    source: "capture_screen_tool".to_owned(),
                });
            }

            let attachment = BlobAttachment {
                blob_id: record.blob_id,
                mime: record.mime,
                width: Some(frame.meta.image_width_px),
                height: Some(frame.meta.image_height_px),
                byte_len: record.byte_len,
                screen_capture: Some(frame.meta.clone()),
            };

            Ok(ToolOutput::ok_with_attachments(
                json!({
                    "status": "ok",
                    "display_id": frame.meta.display_id,
                    "width_px": frame.meta.image_width_px,
                    "height_px": frame.meta.image_height_px,
                    "byte_len": record.byte_len,
                    "scale_factor": frame.meta.scale_factor,
                    "capture_rect": frame.meta.capture_rect,
                    "captured_at_ms": frame.meta.captured_at_ms,
                }),
                vec![attachment],
            ))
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

/// Registers the on-demand single-frame `capture_screen` tool into `registry`.
pub fn register_screen_capture_tool(
    registry: &mut ToolRegistry,
    executor: Arc<dyn ScreenCaptureExecutor>,
    blobs: Arc<BlobStore>,
    policy: SharedDesktopPolicy,
    on_captured: Option<ScreenCaptureNoticeCallback>,
) {
    let mut tool = CaptureScreenTool::new(executor, blobs, policy);
    if let Some(cb) = on_captured {
        tool = tool.with_privacy_callback(cb);
    }
    registry.register(Arc::new(tool));
}

/// Registers all 4 M3 desktop tools (`open_app`, `open_url`, `reveal_path`, `capture_screen`)
/// into `registry`. Intentionally never exposes any `list_installed_apps` tool.
pub fn register_all_desktop_tools(
    registry: &mut ToolRegistry,
    action_executor: Arc<dyn DesktopActionExecutor>,
    capture_executor: Arc<dyn ScreenCaptureExecutor>,
    blobs: Arc<BlobStore>,
    policy: SharedDesktopPolicy,
    on_captured: Option<ScreenCaptureNoticeCallback>,
) {
    register_desktop_tools(registry, action_executor, policy.clone());
    register_screen_capture_tool(registry, capture_executor, blobs, policy, on_captured);
}
