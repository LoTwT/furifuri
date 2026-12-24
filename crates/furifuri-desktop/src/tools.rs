//! Deterministic desktop action tools (`open_app`, `open_url`, `reveal_path`) and
//! on-demand single-frame screen capture tool (`capture_screen`) registered into
//! [`furifuri_agent::ToolRegistry`] without exposing any app-listing tool.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use furifuri_agent::{
    AgentError, AgentTool, ToolAssessmentContext, ToolContext, ToolOutput, ToolRegistry,
};
use furifuri_core::{
    ActionEgress, ActionPhase, ActionReversibility, ActionRisk, ActionRiskAssessment, ActionScope,
    ApprovalPolicy, BlobAttachment, BlobStore, CancelPolicy, DesktopSettings, OverlayHighlightKind,
    OverlayHighlightState, OverlayRect, ScreenRect, compute_approval_binding_hash,
    is_high_risk_sink_app,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use crate::app_index::{AppEntry, AppResolution, resolve_app_query, sanitize_summary_text};
use crate::ax::{
    AxElementSnapshot, AxPermissionStatus, AxReadBudget, AxReaderExecutor, AxWindowSnapshot,
    MAX_AX_BUNDLE_ID_CHARS, sanitize_ax_snapshot, sanitize_ax_text,
};
use crate::error::DesktopError;
use crate::executor::{
    DesktopActionExecutor, QuitAppOutcome, RunningAppEntry, is_protected_query,
    is_protected_running_app,
};
use crate::path_guard::expand_and_validate_reveal_path;
use crate::screen_capture::{
    DEFAULT_SCREEN_CAPTURE_TIMEOUT, ScreenCaptureExecutor, ScreenCaptureNoticeCallback,
    ScreenCapturePermissionStatus, ScreenCapturePrivacyEvent,
};
use crate::sensitive_app::{SensitiveAppMatch, SensitiveAppPolicy};
use crate::url_guard::{
    MAX_APPROVAL_URL_CHARS, format_url_for_approval, validate_and_normalize_url,
};

/// Default total async timeout wrapping blocking AX semantic tree reads (`600ms`).
pub const DEFAULT_READ_UI_TIMEOUT: Duration = Duration::from_millis(600);

/// Maximum `max_depth` parameter accepted by [`ReadUiTool`] (matches JSON schema `1..=16`).
pub const MAX_READ_UI_TOOL_DEPTH: usize = 16;

/// Default display duration for `highlight_element` (`3500ms`).
pub const DEFAULT_HIGHLIGHT_DURATION_MS: u64 = 3500;
/// Minimum allowed TTL for `highlight_element` (`500ms`).
pub const MIN_HIGHLIGHT_DURATION_MS: u64 = 500;
/// Maximum allowed TTL for `highlight_element` (`8000ms`).
pub const MAX_HIGHLIGHT_DURATION_MS: u64 = 8000;
/// Maximum Unicode character length for sanitized highlight overlay labels (`80`).
pub const MAX_HIGHLIGHT_LABEL_CHARS: usize = 80;

/// Maximum age (`60s`) before a cached `read_ui` snapshot is rejected as `stale_snapshot`
/// by mutating UI control tools (`focus_and_type` / `press_element` / `submit_element`).
pub const DEFAULT_AX_SNAPSHOT_MAX_AGE_MS: u64 = 60_000;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

#[derive(Debug, Clone)]
struct CachedAxSnapshotEntry {
    snapshot: AxWindowSnapshot,
    captured_at_ms: u64,
    #[cfg(target_os = "macos")]
    handles: std::collections::HashMap<String, crate::macos_ax::OwnedAxElement>,
}

/// Thread-safe single-slot cache holding the latest sanitized [`AxWindowSnapshot`]
/// produced by `read_ui`, its capture timestamp (`captured_at_ms`), and on macOS its
/// retained `HashMap<String, OwnedAxElement>` handle table.
///
/// Calling [`Self::clear`] (on toggle-off, conversation create/switch/delete) drops the
/// cached snapshot and releases all macOS `OwnedAxElement` CoreFoundation references.
#[derive(Debug, Clone, Default)]
pub struct SharedAxSnapshotCache {
    inner: Arc<Mutex<Option<CachedAxSnapshotEntry>>>,
}

impl SharedAxSnapshotCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn store(&self, snapshot: AxWindowSnapshot) {
        self.store_with_captured_at(snapshot, now_unix_ms());
    }

    pub fn store_with_captured_at(&self, snapshot: AxWindowSnapshot, captured_at_ms: u64) {
        *self.inner.lock().unwrap_or_else(|p| p.into_inner()) = Some(CachedAxSnapshotEntry {
            snapshot,
            captured_at_ms,
            #[cfg(target_os = "macos")]
            handles: std::collections::HashMap::new(),
        });
    }

    #[cfg(target_os = "macos")]
    pub fn store_with_handles(
        &self,
        snapshot: AxWindowSnapshot,
        handles: std::collections::HashMap<String, crate::macos_ax::OwnedAxElement>,
    ) {
        *self.inner.lock().unwrap_or_else(|p| p.into_inner()) = Some(CachedAxSnapshotEntry {
            snapshot,
            captured_at_ms: now_unix_ms(),
            handles,
        });
    }

    pub fn latest(&self) -> Option<AxWindowSnapshot> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|entry| entry.snapshot.clone())
    }

    pub fn captured_at_ms(&self) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|entry| entry.captured_at_ms)
    }

    #[cfg(target_os = "macos")]
    pub fn lookup_handle(
        &self,
        snapshot_id: &str,
        element_id: &str,
    ) -> Option<crate::macos_ax::OwnedAxElement> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.as_ref()?;
        if entry.snapshot.snapshot_id != snapshot_id {
            return None;
        }
        entry.handles.get(element_id.trim()).cloned()
    }

    pub fn clear(&self) {
        *self.inner.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Resolves `element_id` (and optional `snapshot_id` guard) against the cached latest snapshot.
    pub fn lookup_element(
        &self,
        element_id: &str,
        expected_snapshot_id: Option<&str>,
    ) -> Result<(String, AxElementSnapshot), (&'static str, String)> {
        let Some(snapshot) = self.latest() else {
            return Err((
                "snapshot_not_found",
                "No cached read_ui snapshot is available. Call read_ui first or supply an explicit rect."
                    .to_owned(),
            ));
        };
        if let Some(expected) = expected_snapshot_id.map(str::trim).filter(|s| !s.is_empty())
            && snapshot.snapshot_id != expected
        {
            return Err((
                "snapshot_mismatch",
                format!(
                    "Requested snapshot_id `{expected}` does not match latest cached snapshot `{}`.",
                    snapshot.snapshot_id
                ),
            ));
        }
        let target_id = element_id.trim();
        let Some(elem) = snapshot
            .elements
            .iter()
            .find(|e| e.element_id == target_id)
            .cloned()
        else {
            return Err((
                "element_not_found",
                format!(
                    "Element `{target_id}` was not found in latest snapshot `{}`.",
                    snapshot.snapshot_id
                ),
            ));
        };
        Ok((snapshot.snapshot_id, elem))
    }

    /// Returns the latest cached [`AxWindowSnapshot`] while enforcing `max_age_ms` staleness
    /// and optional `expected_snapshot_id` guard (used by targetless `submit_element`).
    pub fn lookup_fresh_snapshot(
        &self,
        expected_snapshot_id: Option<&str>,
        max_age_ms: u64,
    ) -> Result<AxWindowSnapshot, (&'static str, String)> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.as_ref() else {
            return Err((
                "snapshot_not_found",
                "No cached read_ui snapshot is available. Call read_ui first.".to_owned(),
            ));
        };
        let age_ms = now_unix_ms().saturating_sub(entry.captured_at_ms);
        if age_ms > max_age_ms {
            return Err((
                "stale_snapshot",
                format!(
                    "Cached read_ui snapshot `{}` is stale ({age_ms}ms > {max_age_ms}ms). Call read_ui again before acting.",
                    entry.snapshot.snapshot_id
                ),
            ));
        }
        if let Some(expected) = expected_snapshot_id.map(str::trim).filter(|s| !s.is_empty())
            && entry.snapshot.snapshot_id != expected
        {
            return Err((
                "snapshot_mismatch",
                format!(
                    "Requested snapshot_id `{expected}` does not match latest cached snapshot `{}`.",
                    entry.snapshot.snapshot_id
                ),
            ));
        }
        Ok(entry.snapshot.clone())
    }

    /// Resolves `element_id` against the latest cached snapshot while enforcing a maximum
    /// snapshot age (`max_age_ms`, default `60_000ms`), returning `stale_snapshot` if expired.
    pub fn lookup_fresh_element(
        &self,
        element_id: &str,
        expected_snapshot_id: Option<&str>,
        max_age_ms: u64,
    ) -> Result<(AxWindowSnapshot, AxElementSnapshot), (&'static str, String)> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.as_ref() else {
            return Err((
                "snapshot_not_found",
                "No cached read_ui snapshot is available. Call read_ui first.".to_owned(),
            ));
        };
        let age_ms = now_unix_ms().saturating_sub(entry.captured_at_ms);
        if age_ms > max_age_ms {
            return Err((
                "stale_snapshot",
                format!(
                    "Cached read_ui snapshot `{}` is stale ({age_ms}ms > {max_age_ms}ms). Call read_ui again before acting.",
                    entry.snapshot.snapshot_id
                ),
            ));
        }
        if let Some(expected) = expected_snapshot_id.map(str::trim).filter(|s| !s.is_empty())
            && entry.snapshot.snapshot_id != expected
        {
            return Err((
                "snapshot_mismatch",
                format!(
                    "Requested snapshot_id `{expected}` does not match latest cached snapshot `{}`.",
                    entry.snapshot.snapshot_id
                ),
            ));
        }
        let target_id = element_id.trim();
        let Some(elem) = entry
            .snapshot
            .elements
            .iter()
            .find(|e| e.element_id == target_id)
            .cloned()
        else {
            return Err((
                "element_not_found",
                format!(
                    "Element `{target_id}` was not found in latest snapshot `{}`.",
                    entry.snapshot.snapshot_id
                ),
            ));
        };
        Ok((entry.snapshot.clone(), elem))
    }
}

/// Callback invoked by [`HighlightElementTool`] to display a click-through overlay highlight
/// managed by the host (`OverlayHighlightManager`). Returns `None` when the host is already
/// shutting down so no highlight state is materialized after teardown begins.
pub type OverlayHighlightShowCallback = Arc<
    dyn Fn(
            OverlayHighlightKind,
            OverlayRect,
            Option<String>,
            Option<String>,
            Option<String>,
            Duration,
        ) -> Option<OverlayHighlightState>
        + Send
        + Sync,
>;

fn sensitive_app_blocked_output(matched: &SensitiveAppMatch) -> ToolOutput {
    ToolOutput::ok(json!({
        "status": "sensitive_app_blocked",
        "rule": matched.rule,
        "app_name": matched.app_name,
        "bundle_id": matched.bundle_id,
        "window_title": matched.window_title,
        "message": matched.reason,
    }))
}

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

fn find_matching_running_apps<'a>(
    running_apps: &'a [RunningAppEntry],
    matched: &AppEntry,
) -> Vec<&'a RunningAppEntry> {
    if !matched.bundle_id.trim().is_empty() {
        let by_bid: Vec<&RunningAppEntry> = running_apps
            .iter()
            .filter(|r| r.entry.bundle_id.eq_ignore_ascii_case(matched.bundle_id.trim()))
            .collect();
        if !by_bid.is_empty() {
            return by_bid;
        }
    }
    if !matched.app_path.as_os_str().is_empty() {
        let by_path: Vec<&RunningAppEntry> = running_apps
            .iter()
            .filter(|r| r.entry.app_path == matched.app_path)
            .collect();
        if !by_path.is_empty() {
            return by_path;
        }
    }
    running_apps
        .iter()
        .filter(|r| {
            r.entry
                .display_name
                .eq_ignore_ascii_case(&matched.display_name)
        })
        .collect()
}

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

    fn assess_call(&self, args: &Value, _ctx: &ToolAssessmentContext) -> ActionRiskAssessment {
        let (target_app_id, target_app, high_risk_sink, summary) =
            match args.get("app_query").and_then(Value::as_str) {
                Some(query) => match run_sync_io(|| self.executor.list_indexed_apps()) {
                    Ok(apps) => match resolve_app_query(&apps, query) {
                        AppResolution::Matched(entry) => {
                            let name = sanitize_summary_text(&entry.display_name, 64);
                            let bundle = sanitize_ax_text(&entry.bundle_id, MAX_AX_BUNDLE_ID_CHARS);
                            let target_app_id = (!bundle.is_empty()).then_some(bundle.clone());
                            let target_app = if !bundle.is_empty() && !name.is_empty() {
                                Some(format!("{name} ({bundle})"))
                            } else if !bundle.is_empty() {
                                Some(bundle.clone())
                            } else if !name.is_empty() {
                                Some(name.clone())
                            } else {
                                None
                            };
                            let high_risk = is_high_risk_sink_app(
                                target_app_id.as_deref(),
                                (!name.is_empty()).then_some(name.as_str()),
                            );
                            let summary = if bundle.is_empty() {
                                format!("打开应用 {name}")
                            } else {
                                format!("打开应用 {name}（{bundle}）")
                            };
                            (target_app_id, target_app, high_risk, summary)
                        }
                        AppResolution::Ambiguous(candidates) => {
                            let names = candidates
                                .iter()
                                .take(3)
                                .map(|c| sanitize_summary_text(&c.display_name, 32))
                                .collect::<Vec<_>>()
                                .join(" / ");
                            (
                                None,
                                None,
                                false,
                                format!(
                                    "解析应用名称（存在 {} 个候选项：{}，不会直接启动）",
                                    candidates.len(),
                                    names
                                ),
                            )
                        }
                        AppResolution::NotFound => (
                            None,
                            None,
                            false,
                            "解析应用名称（未在本地应用索引中找到匹配项，不会启动程序）"
                                .to_owned(),
                        ),
                    },
                    Err(_) => (
                        None,
                        None,
                        false,
                        "解析应用名称（本机应用索引暂时不可用，不会启动未知程序）".to_owned(),
                    ),
                },
                None => (
                    None,
                    None,
                    false,
                    "解析应用名称（缺少 app_query 参数，不会启动程序）".to_owned(),
                ),
            };

        let binding_hash = compute_approval_binding_hash(
            self.name(),
            target_app.as_deref(),
            Some(summary.as_str()),
            None,
        );
        ActionRiskAssessment {
            risk: self.action_risk(),
            phase: ActionPhase::Commit,
            target_app_id,
            target_app,
            target_summary: Some(summary),
            text_payload: None,
            high_risk_sink,
            approval_binding_hash: Some(binding_hash),
            target_rect: None,
        }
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
    sensitive_policy: Arc<SensitiveAppPolicy>,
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
            sensitive_policy: Arc::new(SensitiveAppPolicy::default()),
            timeout: DEFAULT_SCREEN_CAPTURE_TIMEOUT,
            on_captured: None,
        }
    }

    /// Overrides the shared [`SensitiveAppPolicy`] enforced before capturing a frame.
    pub fn with_sensitive_app_policy(mut self, policy: Arc<SensitiveAppPolicy>) -> Self {
        self.sensitive_policy = policy;
        self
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
                let os_perm = self.executor.permission_status();
                let message = match os_perm {
                    ScreenCapturePermissionStatus::Granted => {
                        "macOS 系统屏幕录制权限已授权，仅 Furifuri 应用设置中的「允许按需看屏」开关处于关闭状态，请引导用户在 Furifuri 设置 → Desktop Actions Security 中打开该开关（切勿告知用户缺少系统录屏权限）。"
                    }
                    ScreenCapturePermissionStatus::Denied => {
                        "Furifuri 应用设置中的「允许按需看屏」开关处于关闭状态，且系统屏幕录制权限尚未授权。请引导用户在 Furifuri 设置 → Desktop Actions Security 中先请求屏幕录制权限并开启「允许按需看屏」开关。"
                    }
                    ScreenCapturePermissionStatus::Unsupported => {
                        "Furifuri 应用设置中的「允许按需看屏」开关处于关闭状态，且当前系统暂不支持原生按需截屏。"
                    }
                };
                return Ok(ToolOutput::ok(json!({
                    "status": "disabled_in_app_settings",
                    "os_permission": os_perm.as_str(),
                    "message": message,
                })));
            }

            match self.executor.permission_status() {
                ScreenCapturePermissionStatus::Denied => {
                    return Ok(ToolOutput::ok(json!({
                        "status": "os_permission_required",
                        "os_permission": "denied",
                        "message": "Screen Recording permission has not been granted. Ask the user to grant permission in Settings -> Desktop Actions Security."
                    })));
                }
                ScreenCapturePermissionStatus::Unsupported => {
                    return Ok(ToolOutput::ok(json!({
                        "status": "unsupported",
                        "os_permission": "unsupported",
                        "message": "On-demand screen capture is not supported on this OS or platform."
                    })));
                }
                ScreenCapturePermissionStatus::Granted => {}
            }

            let executor = Arc::clone(&self.executor);
            let blobs = Arc::clone(&self.blobs);
            let sensitive_policy = Arc::clone(&self.sensitive_policy);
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

                // Required-1: Run frontmost window/app inspection inside `spawn_blocking`
                // so any WindowServer/AX IPC is governed by `cancel_token` & `timeout` and
                // never blocks Tokio's async worker threads.
                if let Some(fg) = executor.frontmost_app_info()
                    && let Some(blocked) = sensitive_policy.check(&fg)
                {
                    return Err(DesktopError::SensitiveAppBlocked(blocked));
                }

                if cancel_for_worker.is_cancelled() {
                    return Err(DesktopError::TimedOut(
                        "screen capture cancelled after sensitive-app check".to_owned(),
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
                        "ok": false,
                        "status": "os_permission_required",
                        "os_permission": "denied",
                        "message": msg,
                    })));
                }
                Ok(Ok(Err(
                    DesktopError::UnsupportedOs(msg) | DesktopError::UnsupportedPlatform(msg),
                ))) => {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "unsupported",
                        "os_permission": "unsupported",
                        "message": msg,
                    })));
                }
                Ok(Ok(Err(DesktopError::SensitiveAppBlocked(matched)))) => {
                    return Ok(sensitive_app_blocked_output(&matched));
                }
                Ok(Ok(Err(DesktopError::DisabledByUser(msg)))) => {
                    let os_perm = self.executor.permission_status();
                    return Ok(ToolOutput::ok(json!({
                        "status": "disabled_in_app_settings",
                        "os_permission": os_perm.as_str(),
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

/// Deterministic desktop tool #4: gently requests a currently running application to quit.
///
/// - `CancelPolicy::Abortable`, `taints_context() == false`;
/// - Default `ApprovalPolicy::Always` (switchable to `Tainted` via [`SharedDesktopPolicy`],
///   never `Never`);
/// - Hardcoded unbypassable protection blacklist (self PID/bundle, ancestor process chain,
///   macOS core system bundles & `/System/Library/CoreServices/`);
/// - Calls only gentle `NSRunningApplication::terminate()` (never `forceTerminate()`) and
///   polls `isTerminated()` up to 400ms (`50ms x 8`) to distinguish `terminated` vs
///   `quit_requested_pending_app`.
pub struct QuitAppTool {
    executor: Arc<dyn DesktopActionExecutor>,
    policy: SharedDesktopPolicy,
}

impl QuitAppTool {
    pub fn new(executor: Arc<dyn DesktopActionExecutor>, policy: SharedDesktopPolicy) -> Self {
        Self { executor, policy }
    }
}

impl AgentTool for QuitAppTool {
    fn name(&self) -> &str {
        "quit_app"
    }

    fn description(&self) -> &str {
        "Gently asks a currently running desktop application to quit by name or bundle identifier (never force-quits). Refuses protected system apps, Furifuri itself, and host terminal ancestors; reports when an app is still waiting on a save confirmation dialog."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "app_query": {
                    "type": "string",
                    "description": "Running application display name or bundle identifier to gently quit (e.g. 'Safari', 'Mole', 'WeChat', 'com.apple.Safari')."
                }
            },
            "required": ["app_query"]
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::Abortable
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        self.policy.snapshot().quit_app_approval
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            reversibility: ActionReversibility::Irreversible,
            egress: ActionEgress::None,
            scope: ActionScope::App,
        }
    }

    fn taints_context(&self) -> bool {
        false
    }

    fn approval_summary(&self, args: &Value) -> String {
        let Some(query) = args.get("app_query").and_then(Value::as_str) else {
            return "解析运行中的应用（缺少 app_query 参数，不会关闭任何程序）".to_owned();
        };

        let (running_res, protected_ctx) = run_sync_io(|| {
            (
                self.executor.list_running_apps(),
                self.executor.protected_process_context(),
            )
        });
        let Ok(running_apps) = running_res else {
            return "解析运行中的应用（运行应用列表暂时不可用，不会关闭未知程序）".to_owned();
        };

        let entries: Vec<AppEntry> = running_apps.iter().map(|r| r.entry.clone()).collect();
        match resolve_app_query(&entries, query) {
            AppResolution::Matched(entry) => {
                let name = sanitize_summary_text(&entry.display_name, 64);
                let bundle = sanitize_summary_text(&entry.bundle_id, 96);
                let matches = find_matching_running_apps(&running_apps, &entry);
                let is_protected = matches
                    .iter()
                    .any(|r| is_protected_running_app(r, &protected_ctx).is_some());
                if is_protected {
                    if bundle.is_empty() {
                        format!("拒绝退出受保护的系统或宿主应用 {name}（已拦截，不会关闭）")
                    } else {
                        format!("拒绝退出受保护的系统或宿主应用 {name}（{bundle}）（已拦截，不会关闭）")
                    }
                } else if bundle.is_empty() {
                    format!("温和退出应用 {name}")
                } else {
                    format!("温和退出应用 {name}（{bundle}）")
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
                    "解析运行中的应用（存在 {} 个候选项：{}，不会直接关闭）",
                    candidates.len(),
                    names
                )
            }
            AppResolution::NotFound => {
                if is_protected_query(query, &protected_ctx).is_some() {
                    "拒绝退出受保护的系统或宿主应用（已拦截，不会关闭）".to_owned()
                } else {
                    "解析运行中的应用（目标应用当前未运行或无效，不会关闭任何程序）".to_owned()
                }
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
            let list_handle = tokio::task::spawn_blocking(move || {
                let running = executor.list_running_apps()?;
                let protected_ctx = executor.protected_process_context();
                Ok::<_, DesktopError>((running, protected_ctx))
            });
            let (running_apps, protected_ctx) = tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => return Err(AgentError::Cancelled),
                res = list_handle => match res {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(err)) => return Ok(ToolOutput::err(err.to_string())),
                    Err(join_err) => {
                        return Ok(ToolOutput::err(format!(
                            "desktop running apps task failed: {join_err}"
                        )));
                    }
                },
            };

            if ctx.cancel_token.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            let entries: Vec<AppEntry> = running_apps.iter().map(|r| r.entry.clone()).collect();
            match resolve_app_query(&entries, &query) {
                AppResolution::Matched(matched_entry) => {
                    let matched_running = find_matching_running_apps(&running_apps, &matched_entry);
                    let Some(&primary_target) = matched_running.first() else {
                        return Ok(ToolOutput::ok(json!({
                            "status": "already_not_running",
                            "query": query,
                            "display_name": matched_entry.display_name,
                            "bundle_id": matched_entry.bundle_id,
                        })));
                    };

                    for candidate in &matched_running {
                        if let Some(reason) = is_protected_running_app(candidate, &protected_ctx) {
                            return Ok(ToolOutput::ok(json!({
                                "status": "protected_app",
                                "display_name": candidate.entry.display_name,
                                "bundle_id": candidate.entry.bundle_id,
                                "reason": reason,
                                "message": "该应用属于受保护的系统核心进程、Furifuri 自身或当前宿主祖先进程，禁止通过 quit_app 关闭。",
                            })));
                        }
                    }

                    let target = primary_target.clone();
                    let executor = Arc::clone(&self.executor);
                    let dropped_flag = Arc::new(AtomicBool::new(false));
                    let mut drop_guard = CancelOnDrop::new(Arc::clone(&dropped_flag));
                    let cancel_token = ctx.cancel_token.clone();
                    let dropped_for_worker = Arc::clone(&dropped_flag);
                    let target_for_worker = target.clone();
                    let quit_handle = tokio::task::spawn_blocking(move || {
                        let cancel_check = move || {
                            cancel_token.is_cancelled()
                                || dropped_for_worker.load(Ordering::Acquire)
                        };
                        executor.quit_app(&target_for_worker, &cancel_check)
                    });

                    let quit_res = tokio::select! {
                        biased;
                        _ = ctx.cancel_token.cancelled() => {
                            dropped_flag.store(true, Ordering::Release);
                            return Err(AgentError::Cancelled);
                        }
                        res = quit_handle => {
                            drop_guard.disarm();
                            res
                        }
                    };

                    // [M4-PR0 F2] Re-check cancellation immediately after `spawn_blocking` returns
                    // so a race between worker completion and cancellation never surfaces a stale result.
                    if ctx.cancel_token.is_cancelled() {
                        return Err(AgentError::Cancelled);
                    }

                    match quit_res {
                        Ok(Ok(QuitAppOutcome::Terminated)) => Ok(ToolOutput::ok(json!({
                            "status": "terminated",
                            "display_name": target.entry.display_name,
                            "bundle_id": target.entry.bundle_id,
                        }))),
                        Ok(Ok(QuitAppOutcome::PendingAppConfirmation)) => Ok(ToolOutput::ok(json!({
                            "status": "quit_requested_pending_app",
                            "display_name": target.entry.display_name,
                            "bundle_id": target.entry.bundle_id,
                            "message": "已发送温和退出请求，但应用尚未退出，可能正在显示保存确认弹窗等待用户处理。",
                        }))),
                        Ok(Ok(QuitAppOutcome::AlreadyNotRunning)) => Ok(ToolOutput::ok(json!({
                            "status": "already_not_running",
                            "display_name": target.entry.display_name,
                            "bundle_id": target.entry.bundle_id,
                        }))),
                        Ok(Err(DesktopError::SecurityBlocked(msg))) => Ok(ToolOutput::ok(json!({
                            "status": "protected_app",
                            "display_name": target.entry.display_name,
                            "bundle_id": target.entry.bundle_id,
                            "message": msg,
                        }))),
                        Ok(Err(DesktopError::UnsupportedPlatform(msg))) => Ok(ToolOutput::ok(json!({
                            "status": "unsupported",
                            "display_name": target.entry.display_name,
                            "bundle_id": target.entry.bundle_id,
                            "message": msg,
                        }))),
                        Ok(Err(err)) => Ok(ToolOutput::err(err.to_string())),
                        Err(join_err) => Ok(ToolOutput::err(format!(
                            "desktop quit_app task failed: {join_err}"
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
                AppResolution::NotFound => {
                    if let Some(reason) = is_protected_query(&query, &protected_ctx) {
                        Ok(ToolOutput::ok(json!({
                            "status": "protected_app",
                            "query": query,
                            "reason": reason,
                            "message": "该应用属于受保护的系统核心进程、Furifuri 自身或当前宿主祖先进程，禁止通过 quit_app 关闭。",
                        })))
                    } else {
                        Ok(ToolOutput::ok(json!({
                            "status": "already_not_running",
                            "query": query,
                            "message": "目标应用当前未运行，无需退出。",
                        })))
                    }
                }
            }
        })
    }
}

/// Read-only Accessibility semantic UI tree inspection tool (`read_ui`).
///
/// - `CancelPolicy::Abortable`, `ApprovalPolicy::Never`, **`taints_context() == true`**
///   (external desktop UI text is untrusted input that taints downstream tool approvals);
/// - Offloads blocking macOS AX Mach IPC to `tokio::task::spawn_blocking` with `CancelOnDrop`
///   and `tokio::select! { biased; ... }` under a strict `600ms` total timeout (configurable);
/// - Enforces zero-prompt `AXIsProcessTrusted()` preflight, shared [`SensitiveAppPolicy`]
///   blocking, `AXSecureTextField` `[REDACTED]` redaction, and BiDi/length sanitization.
pub struct ReadUiTool {
    executor: Arc<dyn AxReaderExecutor>,
    sensitive_policy: Arc<SensitiveAppPolicy>,
    desktop_policy: Option<SharedDesktopPolicy>,
    snapshot_cache: Option<SharedAxSnapshotCache>,
    budget: AxReadBudget,
    timeout: Duration,
}

impl ReadUiTool {
    pub fn new(
        executor: Arc<dyn AxReaderExecutor>,
        sensitive_policy: Arc<SensitiveAppPolicy>,
    ) -> Self {
        Self {
            executor,
            sensitive_policy,
            desktop_policy: None,
            snapshot_cache: None,
            budget: AxReadBudget::default(),
            timeout: DEFAULT_READ_UI_TIMEOUT,
        }
    }

    /// Attaches the live [`SharedDesktopPolicy`] so `DesktopSettings::ax_read_enabled`
    /// gates Accessibility reads without popping OS permission dialogs when disabled.
    pub fn with_desktop_policy(mut self, policy: SharedDesktopPolicy) -> Self {
        self.desktop_policy = Some(policy);
        self
    }

    /// Attaches a shared [`SharedAxSnapshotCache`] populated on every successful `read_ui` call.
    pub fn with_snapshot_cache(mut self, cache: SharedAxSnapshotCache) -> Self {
        self.snapshot_cache = Some(cache);
        self
    }

    /// Overrides the default [`AxReadBudget`].
    pub fn with_budget(mut self, budget: AxReadBudget) -> Self {
        self.budget = budget.normalized();
        self
    }

    /// Overrides the total async timeout (defaults to `600ms`).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }
}

impl AgentTool for ReadUiTool {
    fn name(&self) -> &str {
        "read_ui"
    }

    fn description(&self) -> &str {
        "Reads a pruned, read-only semantic Accessibility (AX) element tree of the currently focused desktop window (roles, labels, frames in logical Points, and safe values with password fields always redacted). Does not perform any clicks or edits."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "max_nodes": {
                    "type": "integer",
                    "description": "Optional upper bound on returned semantic UI elements (default 250, clamped to 1..=250)."
                },
                "max_depth": {
                    "type": "integer",
                    "description": "Optional maximum AX tree traversal depth (default 10, clamped to 1..=16)."
                },
                "reason": {
                    "type": "string",
                    "description": "Brief explanation of why inspecting the frontmost window UI structure helps answer the user's request."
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
        "只读读取当前前台窗口的无障碍语义树（密码输入框强制脱敏，不执行任何点击或输入）".to_owned()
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

            // Guardrail #0: Respect opt-in `DesktopSettings::ax_read_enabled` when wired,
            // returning unified three-state structured JSON with zero OS permission prompts.
            if let Some(ref policy) = self.desktop_policy
                && !policy.snapshot().ax_read_enabled
            {
                let os_perm = self.executor.permission_status();
                let message = match os_perm {
                    AxPermissionStatus::Granted => {
                        "系统辅助功能权限已授权，仅 Furifuri 应用设置中的「界面读取（辅助功能 / Accessibility）」开关处于关闭状态，请引导用户在 Furifuri 设置 → Desktop Actions Security 中打开该开关（切勿告知用户缺少系统辅助功能权限）。"
                    }
                    AxPermissionStatus::Denied => {
                        "Furifuri 应用设置中的「界面读取（辅助功能 / Accessibility）」开关处于关闭状态，且系统辅助功能权限尚未授权。请引导用户在 Furifuri 设置 → Desktop Actions Security 中先请求辅助功能权限并开启界面读取开关。"
                    }
                    AxPermissionStatus::Unsupported => {
                        "Furifuri 应用设置中的「界面读取（辅助功能 / Accessibility）」开关处于关闭状态，且当前平台暂不支持原生界面语义树读取。"
                    }
                };
                return Ok(ToolOutput::ok(json!({
                    "ok": false,
                    "status": "disabled_in_app_settings",
                    "os_permission": os_perm.as_str(),
                    "message": message,
                })));
            }

            // Guardrail #1: Zero-prompt read-only permission preflight before spawning IPC.
            match self.executor.permission_status() {
                AxPermissionStatus::Denied => {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "os_permission_required",
                        "os_permission": "denied",
                        "message": "macOS Accessibility permission has not been granted. Ask the user to grant Accessibility permission in Settings -> Desktop Actions Security."
                    })));
                }
                AxPermissionStatus::Unsupported => {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "unsupported",
                        "os_permission": "unsupported",
                        "message": "Accessibility semantic tree reading is not supported on this platform."
                    })));
                }
                AxPermissionStatus::Granted => {}
            }

            let mut effective_budget = self.budget.normalized();
            if let Some(req_nodes) = args.get("max_nodes").and_then(Value::as_u64) {
                let capped = (req_nodes as usize).clamp(1, effective_budget.max_nodes);
                effective_budget.max_nodes = capped;
            }
            if let Some(req_depth) = args.get("max_depth").and_then(Value::as_u64) {
                let capped = (req_depth as usize).clamp(1, MAX_READ_UI_TOOL_DEPTH);
                effective_budget.max_depth = capped;
            }

            let executor = Arc::clone(&self.executor);
            let timeout = self.timeout;
            let dropped_flag = Arc::new(AtomicBool::new(false));
            let mut drop_guard = CancelOnDrop::new(Arc::clone(&dropped_flag));
            let worker_cancel = ctx.cancel_token.child_token();
            let cancel_for_worker = worker_cancel.clone();
            let dropped_for_worker = Arc::clone(&dropped_flag);

            let read_handle = tokio::task::spawn_blocking(move || {
                let cancel_check = move || {
                    cancel_for_worker.is_cancelled()
                        || dropped_for_worker.load(Ordering::Acquire)
                };
                if cancel_check() {
                    return Err(DesktopError::TimedOut(
                        "read_ui cancelled before execution".to_owned(),
                    ));
                }
                executor.read_frontmost_window_tree(&effective_budget, Some(&cancel_check))
            });

            let timed_result = tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => {
                    worker_cancel.cancel();
                    dropped_flag.store(true, Ordering::Release);
                    return Err(AgentError::Cancelled);
                }
                res = tokio::time::timeout(timeout, read_handle) => {
                    drop_guard.disarm();
                    res
                }
            };

            let raw_snapshot = match timed_result {
                Ok(Ok(Ok(snapshot))) => snapshot,
                Ok(Ok(Err(DesktopError::PermissionRequired(msg)))) => {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "os_permission_required",
                        "os_permission": "denied",
                        "message": msg,
                    })));
                }
                Ok(Ok(Err(
                    DesktopError::UnsupportedOs(msg) | DesktopError::UnsupportedPlatform(msg),
                ))) => {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "unsupported",
                        "os_permission": "unsupported",
                        "message": msg,
                    })));
                }
                Ok(Ok(Err(DesktopError::SensitiveAppBlocked(matched)))) => {
                    return Ok(sensitive_app_blocked_output(&matched));
                }
                Ok(Ok(Err(err))) => {
                    return Ok(ToolOutput::err(err.to_string()));
                }
                Ok(Err(join_err)) => {
                    return Ok(ToolOutput::err(format!(
                        "read_ui worker task failed: {join_err}"
                    )));
                }
                Err(_elapsed) => {
                    worker_cancel.cancel();
                    dropped_flag.store(true, Ordering::Release);
                    return Ok(ToolOutput::err(format!(
                        "read_ui timed out after {}ms",
                        timeout.as_millis()
                    )));
                }
            };

            if ctx.cancel_token.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            // Defense-in-depth #1: verify shared SensitiveAppPolicy on returned metadata.
            if let Some(blocked) = self.sensitive_policy.check_fields(
                raw_snapshot.bundle_id.as_deref(),
                Some(&raw_snapshot.app_name),
                Some(&raw_snapshot.window_title),
            ) {
                return Ok(sensitive_app_blocked_output(&blocked));
            }

            // Defense-in-depth #2: guarantee AXSecureTextField redaction, BiDi stripping,
            // per-field char caps, and max_nodes truncation even for custom/mock executors.
            let snapshot = sanitize_ax_snapshot(raw_snapshot, effective_budget.max_nodes);
            if let Some(ref cache) = self.snapshot_cache {
                #[cfg(target_os = "macos")]
                {
                    if let Some(handles) = self.executor.take_snapshot_handles(&snapshot.snapshot_id)
                    {
                        cache.store_with_handles(snapshot.clone(), handles);
                    } else {
                        cache.store(snapshot.clone());
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    cache.store(snapshot.clone());
                }
            }
            let element_count = snapshot.elements.len();

            Ok(ToolOutput::ok(json!({
                "ok": true,
                "status": "ok",
                "snapshot_id": snapshot.snapshot_id,
                "pid": snapshot.pid,
                "app_name": snapshot.app_name,
                "bundle_id": snapshot.bundle_id,
                "window_title": snapshot.window_title,
                "window_frame": snapshot.window_frame,
                "truncated": snapshot.truncated,
                "elapsed_ms": snapshot.elapsed_ms,
                "element_count": element_count,
                "elements": snapshot.elements,
            })))
        })
    }
}

/// Read-only visual pointer tool (`highlight_element`) that draws a non-interactive,
/// click-through highlight box over a cached `read_ui` element or explicit screen rectangle
/// for a bounded TTL (`500ms..=8000ms`, default `3500ms`).
///
/// - `ActionRisk { ReadOnly, None, Session }`, `ActionPhase::ReadOnly`,
///   `ApprovalPolicy::Never`, `CancelPolicy::Abortable`, `taints_context() == false`;
/// - Zero clicks, zero keystrokes, zero focus stealing.
pub struct HighlightElementTool {
    snapshot_cache: SharedAxSnapshotCache,
    desktop_policy: Option<SharedDesktopPolicy>,
    on_show: OverlayHighlightShowCallback,
}

impl HighlightElementTool {
    pub fn new(
        snapshot_cache: SharedAxSnapshotCache,
        on_show: OverlayHighlightShowCallback,
    ) -> Self {
        Self {
            snapshot_cache,
            desktop_policy: None,
            on_show,
        }
    }

    /// Attaches the live [`SharedDesktopPolicy`] so `element_id` lookups surface a clear
    /// message when `ax_read_enabled` is disabled while explicit `rect` highlighting remains
    /// available as a pure read-only visual pointer.
    pub fn with_desktop_policy(mut self, policy: SharedDesktopPolicy) -> Self {
        self.desktop_policy = Some(policy);
        self
    }
}

fn clamp_highlight_duration_ms(args: &Value) -> u64 {
    let Some(raw) = args.get("duration_ms") else {
        return DEFAULT_HIGHLIGHT_DURATION_MS;
    };
    if let Some(u) = raw.as_u64() {
        return u.clamp(MIN_HIGHLIGHT_DURATION_MS, MAX_HIGHLIGHT_DURATION_MS);
    }
    if let Some(i) = raw.as_i64() {
        return if i <= 0 {
            MIN_HIGHLIGHT_DURATION_MS
        } else {
            (i as u64).clamp(MIN_HIGHLIGHT_DURATION_MS, MAX_HIGHLIGHT_DURATION_MS)
        };
    }
    if let Some(f) = raw.as_f64()
        && f.is_finite()
    {
        return if f <= 0.0 {
            MIN_HIGHLIGHT_DURATION_MS
        } else {
            (f.round() as u64).clamp(MIN_HIGHLIGHT_DURATION_MS, MAX_HIGHLIGHT_DURATION_MS)
        };
    }
    DEFAULT_HIGHLIGHT_DURATION_MS
}

fn parse_explicit_overlay_rect(val: &Value) -> Option<OverlayRect> {
    let obj = val.as_object()?;
    let x = obj.get("x")?.as_f64()?;
    let y = obj.get("y")?.as_f64()?;
    let width = obj.get("width")?.as_f64()?;
    let height = obj.get("height")?.as_f64()?;
    OverlayRect::from_screen_rect(&ScreenRect::new(x, y, width, height))
}

impl AgentTool for HighlightElementTool {
    fn name(&self) -> &str {
        "highlight_element"
    }

    fn description(&self) -> &str {
        "Draws a temporary, non-interactive click-through highlight box on screen to point out a UI element (by element_id from the latest read_ui snapshot or by explicit logical Point rect). Read-only visual guidance; never clicks or steals focus."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "element_id": {
                    "type": "string",
                    "description": "Optional element_id returned by the latest read_ui snapshot (e.g. '#1')."
                },
                "snapshot_id": {
                    "type": "string",
                    "description": "Optional snapshot_id to verify against the cached read_ui snapshot."
                },
                "rect": {
                    "type": "object",
                    "description": "Optional explicit screen rectangle in global logical Points when element_id is omitted.",
                    "properties": {
                        "x": { "type": "number" },
                        "y": { "type": "number" },
                        "width": { "type": "number" },
                        "height": { "type": "number" }
                    },
                    "required": ["x", "y", "width", "height"]
                },
                "label": {
                    "type": "string",
                    "description": "Optional short caption shown beside the highlight frame (sanitized, max 80 chars)."
                },
                "duration_ms": {
                    "type": "integer",
                    "description": "Optional highlight lifetime in milliseconds (clamped to 500..=8000, default 3500)."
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
            egress: ActionEgress::None,
            scope: ActionScope::Session,
        }
    }

    fn assess_call(&self, args: &Value, _ctx: &ToolAssessmentContext) -> ActionRiskAssessment {
        let target_summary = Some(self.approval_summary(args));
        let binding_hash = compute_approval_binding_hash(
            self.name(),
            None,
            target_summary.as_deref(),
            None,
        );
        ActionRiskAssessment {
            risk: self.action_risk(),
            phase: ActionPhase::ReadOnly,
            target_app_id: None,
            target_app: None,
            target_summary,
            text_payload: None,
            high_risk_sink: false,
            approval_binding_hash: Some(binding_hash),
            target_rect: None,
        }
    }

    fn taints_context(&self) -> bool {
        false
    }

    fn approval_summary(&self, _args: &Value) -> String {
        "在屏幕上高亮指认目标区域（只读穿透提示，不点击也不抢占焦点）".to_owned()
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

            let element_id = args
                .get("element_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let snapshot_id_arg = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let explicit_label = args
                .get("label")
                .and_then(Value::as_str)
                .map(|raw| sanitize_ax_text(raw, MAX_HIGHLIGHT_LABEL_CHARS))
                .filter(|s| !s.is_empty());
            let duration_ms = clamp_highlight_duration_ms(&args);

            let (rect, resolved_label, resolved_element_id, resolved_snapshot_id) =
                if let Some(elem_id) = element_id {
                    if let Some(ref policy) = self.desktop_policy
                        && !policy.snapshot().ax_read_enabled
                    {
                        return Ok(ToolOutput::ok(json!({
                            "ok": false,
                            "status": "disabled_in_app_settings",
                            "message": "Furifuri 应用设置中的「界面读取（辅助功能 / Accessibility）」开关处于关闭状态，无法按 element_id 查询界面元素（可在设置中开启或直接提供显式 rect）。"
                        })));
                    }

                    let (snap_id, elem) = match self
                        .snapshot_cache
                        .lookup_element(elem_id, snapshot_id_arg)
                    {
                        Ok(found) => found,
                        Err((status, message)) => {
                            return Ok(ToolOutput::ok(json!({
                                "ok": false,
                                "status": status,
                                "element_id": elem_id,
                                "message": message,
                            })));
                        }
                    };

                    let Some(frame) = elem.frame else {
                        return Ok(ToolOutput::ok(json!({
                            "ok": false,
                            "status": "invalid_element_frame",
                            "element_id": elem.element_id,
                            "snapshot_id": snap_id,
                            "message": format!("Element `{}` does not have screen frame coordinates.", elem.element_id),
                        })));
                    };

                    let Some(overlay_rect) = OverlayRect::from_screen_rect(&frame) else {
                        return Ok(ToolOutput::ok(json!({
                            "ok": false,
                            "status": "invalid_element_frame",
                            "element_id": elem.element_id,
                            "snapshot_id": snap_id,
                            "message": format!("Element `{}` has an invalid or out-of-bounds frame.", elem.element_id),
                        })));
                    };

                    let fallback_label = elem
                        .label
                        .as_deref()
                        .or(elem.placeholder.as_deref())
                        .or(Some(elem.role.as_str()))
                        .map(|s| sanitize_ax_text(s, MAX_HIGHLIGHT_LABEL_CHARS))
                        .filter(|s| !s.is_empty());

                    (
                        overlay_rect,
                        explicit_label.or(fallback_label),
                        Some(elem.element_id),
                        Some(snap_id),
                    )
                } else if let Some(raw_rect) = args.get("rect") {
                    let Some(overlay_rect) = parse_explicit_overlay_rect(raw_rect) else {
                        return Ok(ToolOutput::ok(json!({
                            "ok": false,
                            "status": "invalid_rect",
                            "message": "Provided `rect` must have finite numeric x, y, width > 0, and height > 0 within valid screen bounds."
                        })));
                    };
                    (overlay_rect, explicit_label, None, None)
                } else {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "missing_target",
                        "message": "Provide either `element_id` (from read_ui) or an explicit `rect` { x, y, width, height }."
                    })));
                };

            // Re-check cancellation immediately before lighting up the screen so an aborted
            // turn never flashes a stale overlay highlight.
            if ctx.cancel_token.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            let conv_id = (!ctx.conversation_id.trim().is_empty()).then_some(ctx.conversation_id);
            let Some(state) = (self.on_show)(
                OverlayHighlightKind::Pointer,
                rect,
                resolved_label,
                None,
                conv_id,
                Duration::from_millis(duration_ms),
            ) else {
                return Err(AgentError::Cancelled);
            };

            Ok(ToolOutput::ok(json!({
                "ok": true,
                "status": "highlighted",
                "token": state.token,
                "kind": state.kind.as_str(),
                "rect": state.rect,
                "label": state.label,
                "duration_ms": duration_ms,
                "expires_at_ms": state.expires_at_ms,
                "element_id": resolved_element_id,
                "snapshot_id": resolved_snapshot_id,
            })))
        })
    }
}

/// Registers the read-only Accessibility semantic UI tree tool (`read_ui`) into `registry`.
pub fn register_read_ui_tool(
    registry: &mut ToolRegistry,
    executor: Arc<dyn AxReaderExecutor>,
    sensitive_policy: Arc<SensitiveAppPolicy>,
) {
    registry.register(Arc::new(ReadUiTool::new(executor, sensitive_policy)));
}

/// Registers [`ReadUiTool`] wired with live [`SharedDesktopPolicy`] and [`SharedAxSnapshotCache`].
pub fn register_read_ui_tool_with_policy_and_cache(
    registry: &mut ToolRegistry,
    executor: Arc<dyn AxReaderExecutor>,
    sensitive_policy: Arc<SensitiveAppPolicy>,
    policy: SharedDesktopPolicy,
    snapshot_cache: SharedAxSnapshotCache,
) {
    registry.register(Arc::new(
        ReadUiTool::new(executor, sensitive_policy)
            .with_desktop_policy(policy)
            .with_snapshot_cache(snapshot_cache),
    ));
}

/// Registers the read-only visual pointer tool (`highlight_element`) into `registry`.
pub fn register_highlight_element_tool(
    registry: &mut ToolRegistry,
    snapshot_cache: SharedAxSnapshotCache,
    policy: SharedDesktopPolicy,
    on_show: OverlayHighlightShowCallback,
) {
    registry.register(Arc::new(
        HighlightElementTool::new(snapshot_cache, on_show).with_desktop_policy(policy),
    ));
}

/// Registers the 4 deterministic desktop action tools (`open_app`, `open_url`, `quit_app`,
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
    registry.register(Arc::new(OpenUrlTool::new(
        Arc::clone(&executor),
        policy.clone(),
    )));
    registry.register(Arc::new(QuitAppTool::new(
        Arc::clone(&executor),
        policy,
    )));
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

/// Registers all 5 desktop tools (`open_app`, `open_url`, `quit_app`, `reveal_path`,
/// `capture_screen`) into `registry`. Intentionally never exposes any `list_installed_apps` tool.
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
