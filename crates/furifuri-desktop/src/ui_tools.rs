//! Controlled semantic UI action tools (`focus_and_type`, `press_element`,
//! `submit_element`) wired into M4's dynamic per-call risk matrix, SHA-256
//! approval binding hash, `kind="overlay"` amber preview, 6 unbypassable
//! runtime safety gates, and per-turn 8-action circuit breaker.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use furifuri_agent::{
    AgentError, AgentTool, ToolAssessmentContext, ToolContext, ToolOutput, ToolRegistry,
};
use furifuri_core::{
    ActionEgress, ActionPhase, ActionReversibility, ActionRisk, ActionRiskAssessment, ActionScope,
    ApprovalPolicy, CancelPolicy, OverlayRect, compute_approval_binding_hash,
    is_high_risk_sink_app, is_terminal_like_text,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use crate::ax::{
    AxElementSnapshot, AxPermissionStatus, AxWindowSnapshot, MAX_AX_BUNDLE_ID_CHARS,
    is_secure_ax_role, sanitize_ax_text,
};
use crate::sensitive_app::{ForegroundAppInfo, SensitiveAppMatch, SensitiveAppPolicy};
use crate::tools::{
    DEFAULT_AX_SNAPSHOT_MAX_AGE_MS, SharedAxSnapshotCache, SharedDesktopPolicy,
};
use crate::ui_action::{
    MAX_UI_TYPE_TEXT_CHARS, SubmitTarget, UiActionAbort, UiActionExecutor, UiActionTarget,
    is_commit_or_destructive_element,
};

/// Default async timeout wrapping blocking UI action execution (`5s`, covering bounded
/// `<= 1500ms` modifier wait + typing/readback/transient paste fallback).
pub const DEFAULT_UI_ACTION_TIMEOUT: Duration = Duration::from_secs(5);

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

fn disabled_in_app_settings_output(os_perm: AxPermissionStatus) -> ToolOutput {
    let message = match os_perm {
        AxPermissionStatus::Granted => {
            "系统辅助功能权限已授权，仅 Furifuri 应用设置中的「桌面操控（输入 / 点击 / 提交）」开关处于关闭状态。请引导用户在 Furifuri 设置 → Desktop Actions Security 中打开该开关。"
        }
        AxPermissionStatus::Denied => {
            "Furifuri 应用设置中的「桌面操控（输入 / 点击 / 提交）」开关处于关闭状态，且系统辅助功能权限尚未授权。请先引导用户请求辅助功能权限并开启桌面操控开关。"
        }
        AxPermissionStatus::Unsupported => {
            "Furifuri 应用设置中的「桌面操控（输入 / 点击 / 提交）」开关处于关闭状态，且当前平台暂不支持受控桌面操控。"
        }
    };
    ToolOutput::ok(json!({
        "ok": false,
        "status": "disabled_in_app_settings",
        "os_permission": os_perm.as_str(),
        "message": message,
    }))
}

fn permission_gate_output(os_perm: AxPermissionStatus) -> Option<ToolOutput> {
    match os_perm {
        AxPermissionStatus::Granted => None,
        AxPermissionStatus::Denied => Some(ToolOutput::ok(json!({
            "ok": false,
            "status": "os_permission_required",
            "os_permission": "denied",
            "message": "macOS Accessibility permission has not been granted. Ask the user to grant Accessibility permission in Settings -> Desktop Actions Security."
        }))),
        AxPermissionStatus::Unsupported => Some(ToolOutput::ok(json!({
            "ok": false,
            "status": "unsupported",
            "os_permission": "unsupported",
            "message": "Controlled UI automation is not supported on this platform."
        }))),
    }
}

fn sensitive_app_blocked_json(matched: &SensitiveAppMatch) -> ToolOutput {
    ToolOutput::ok(json!({
        "ok": false,
        "status": "sensitive_app_blocked",
        "rule": matched.rule,
        "app_name": matched.app_name,
        "bundle_id": matched.bundle_id,
        "window_title": matched.window_title,
        "message": matched.reason,
    }))
}

fn map_ui_action_abort(abort: UiActionAbort) -> Result<ToolOutput, AgentError> {
    match abort {
        UiActionAbort::Cancelled => Err(AgentError::Cancelled),
        UiActionAbort::PhysicalModifiersHeld { waited_ms } => Ok(ToolOutput::ok(json!({
            "ok": false,
            "status": "physical_modifiers_held",
            "waited_ms": waited_ms,
            "message": format!(
                "Physical modifier keys remained held for {waited_ms}ms; aborted UI input to avoid corrupting shortcuts or keystrokes."
            ),
        }))),
        UiActionAbort::YieldedToUserActivity {
            idle_ms,
            threshold_ms,
        } => Ok(ToolOutput::ok(json!({
            "ok": false,
            "status": "yielded_to_user_activity",
            "idle_ms": idle_ms,
            "threshold_ms": threshold_ms,
            "message": format!(
                "Detected recent human keyboard/mouse activity ({idle_ms}ms < {threshold_ms}ms); yielded control to the user without injecting input."
            ),
        }))),
        UiActionAbort::SensitiveAppBlocked(matched) => Ok(sensitive_app_blocked_json(&matched)),
        UiActionAbort::SecureFieldBlocked(msg) => Ok(ToolOutput::ok(json!({
            "ok": false,
            "status": "secure_field_blocked",
            "message": msg,
        }))),
        UiActionAbort::SelfProcessBlocked(msg) => Ok(ToolOutput::ok(json!({
            "ok": false,
            "status": "self_process_blocked",
            "message": msg,
        }))),
        UiActionAbort::TargetProcessExited(msg) => Ok(ToolOutput::ok(json!({
            "ok": false,
            "status": "target_process_exited",
            "message": msg,
        }))),
        UiActionAbort::ActivationFailed(msg) => Ok(ToolOutput::ok(json!({
            "ok": false,
            "status": "activation_failed",
            "message": msg,
        }))),
        UiActionAbort::TargetDrifted(msg) => Ok(ToolOutput::ok(json!({
            "ok": false,
            "status": "target_drifted",
            "message": msg,
        }))),
        UiActionAbort::PermissionRequired(msg) => Ok(ToolOutput::ok(json!({
            "ok": false,
            "status": "os_permission_required",
            "os_permission": "denied",
            "message": msg,
        }))),
        UiActionAbort::UnsupportedPlatform(msg) => Ok(ToolOutput::ok(json!({
            "ok": false,
            "status": "unsupported",
            "os_permission": "unsupported",
            "message": msg,
        }))),
        UiActionAbort::ExecutionFailed(msg) => Ok(ToolOutput::err(msg)),
    }
}

fn format_element_label(elem: &AxElementSnapshot) -> String {
    elem.label
        .as_deref()
        .or(elem.placeholder.as_deref())
        .or(Some(elem.role.as_str()))
        .map(|s| sanitize_ax_text(s, 64))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| elem.element_id.clone())
}

fn extract_target_app_id(snapshot: &AxWindowSnapshot) -> Option<String> {
    snapshot
        .bundle_id
        .as_deref()
        .map(|b| sanitize_ax_text(b, MAX_AX_BUNDLE_ID_CHARS))
        .filter(|b| !b.is_empty())
}

fn format_target_app(snapshot: &AxWindowSnapshot) -> String {
    let app = sanitize_ax_text(&snapshot.app_name, 64);
    match extract_target_app_id(snapshot) {
        Some(bid) if !app.is_empty() => format!("{app} ({bid})"),
        Some(bid) => bid,
        None => app,
    }
}

/// Returns `true` when the target snapshot or element represents a high-risk sink:
/// terminals, IDEs with integrated terminals, password managers, system settings, OR any
/// window title / element role / label / placeholder exhibiting terminal/shell indicators.
fn is_high_risk_snapshot_or_element(
    snapshot: &AxWindowSnapshot,
    elem: Option<&AxElementSnapshot>,
) -> bool {
    if is_high_risk_sink_app(snapshot.bundle_id.as_deref(), Some(&snapshot.app_name)) {
        return true;
    }
    if is_terminal_like_text(&snapshot.window_title) {
        return true;
    }
    if let Some(e) = elem
        && (is_terminal_like_text(&e.role)
            || e.subrole.as_deref().is_some_and(is_terminal_like_text)
            || e.label.as_deref().is_some_and(is_terminal_like_text)
            || e.placeholder.as_deref().is_some_and(is_terminal_like_text))
    {
        return true;
    }
    false
}

fn has_control_or_newline(text: &str) -> bool {
    text.chars()
        .any(|c| c == '\n' || c == '\r' || c.is_control())
}

fn build_ui_action_target(
    cache: &SharedAxSnapshotCache,
    snapshot: AxWindowSnapshot,
    elem: AxElementSnapshot,
) -> UiActionTarget {
    #[cfg(target_os = "macos")]
    let handle = cache.lookup_handle(&snapshot.snapshot_id, &elem.element_id);
    #[cfg(not(target_os = "macos"))]
    let _ = cache;

    UiActionTarget {
        snapshot_id: snapshot.snapshot_id,
        pid: snapshot.pid,
        app_name: snapshot.app_name,
        bundle_id: snapshot.bundle_id,
        window_title: snapshot.window_title,
        element: elem,
        #[cfg(target_os = "macos")]
        handle,
    }
}

fn validate_type_text(raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Err("parameter `text` must be a non-empty string".to_owned());
    }
    if raw.contains('\0') {
        return Err("parameter `text` must not contain NUL bytes (`\\0`)".to_owned());
    }
    let char_count = raw.chars().count();
    if char_count > MAX_UI_TYPE_TEXT_CHARS {
        return Err(format!(
            "parameter `text` length ({char_count} chars) exceeds maximum {MAX_UI_TYPE_TEXT_CHARS} chars"
        ));
    }
    Ok(())
}

/// Controlled UI tool #1: focuses an Accessibility element from the latest `read_ui`
/// snapshot, types Unicode text (primary zero-clipboard UTF-16 `CGEvent` path with
/// transient protected `NSPasteboard` fallback), and optionally submits with `Return`.
pub struct FocusAndTypeTool {
    executor: Arc<dyn UiActionExecutor>,
    snapshot_cache: SharedAxSnapshotCache,
    desktop_policy: SharedDesktopPolicy,
    sensitive_policy: Arc<SensitiveAppPolicy>,
    snapshot_max_age_ms: u64,
    timeout: Duration,
}

impl FocusAndTypeTool {
    pub fn new(
        executor: Arc<dyn UiActionExecutor>,
        snapshot_cache: SharedAxSnapshotCache,
        desktop_policy: SharedDesktopPolicy,
        sensitive_policy: Arc<SensitiveAppPolicy>,
    ) -> Self {
        Self {
            executor,
            snapshot_cache,
            desktop_policy,
            sensitive_policy,
            snapshot_max_age_ms: DEFAULT_AX_SNAPSHOT_MAX_AGE_MS,
            timeout: DEFAULT_UI_ACTION_TIMEOUT,
        }
    }

    pub fn with_snapshot_max_age_ms(mut self, max_age_ms: u64) -> Self {
        self.snapshot_max_age_ms = max_age_ms;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }

    fn resolve_for_assessment(
        &self,
        args: &Value,
        _ctx: &ToolAssessmentContext,
    ) -> (
        Option<String>,
        Option<String>,
        Option<OverlayRect>,
        bool,
        String,
        Option<String>,
    ) {
        let element_id = args
            .get("element_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let snapshot_id = args
            .get("snapshot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let submit = args.get("submit").and_then(Value::as_bool).unwrap_or(false);
        let raw_text = args
            .get("text")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let effective_submit =
            submit || raw_text.as_deref().is_some_and(has_control_or_newline);
        let text_preview = raw_text
            .as_deref()
            .map(|t| sanitize_ax_text(t, 60))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(空)".to_owned());

        if let Some(elem_id) = element_id
            && let Ok((snapshot, elem)) = self.snapshot_cache.lookup_fresh_element(
                elem_id,
                snapshot_id,
                self.snapshot_max_age_ms,
            )
        {
            let target_app_id = extract_target_app_id(&snapshot);
            let target_app = format_target_app(&snapshot);
            let elem_label = format_element_label(&elem);
            let target_rect = elem.frame.as_ref().and_then(OverlayRect::from_screen_rect);
            let high_risk = is_high_risk_snapshot_or_element(&snapshot, Some(&elem));
            let verb = if effective_submit {
                "输入并提交"
            } else {
                "输入文本"
            };
            let summary = format!(
                "在 {} 的「{}」（{} / {}）中{}：「{}」",
                sanitize_ax_text(&snapshot.app_name, 48),
                elem_label,
                elem.element_id,
                snapshot.snapshot_id,
                verb,
                text_preview
            );
            return (
                target_app_id,
                Some(target_app),
                target_rect,
                high_risk,
                summary,
                raw_text,
            );
        }

        // [MEDIUM-1] Fail-safe: when snapshot is missing/stale/unresolvable, NEVER fall back to
        // turn-initial `ctx.foreground` (prevents stale target binding or false AppForTurn leases).
        let verb = if effective_submit {
            "输入并提交"
        } else {
            "输入文本"
        };
        let id_str = element_id.unwrap_or("?");
        let summary = format!("对目标元素 {id_str} {verb}：「{text_preview}」");
        (None, None, None, true, summary, raw_text)
    }
}

impl AgentTool for FocusAndTypeTool {
    fn name(&self) -> &str {
        "focus_and_type"
    }

    fn description(&self) -> &str {
        "Focuses a UI input element from the latest read_ui snapshot and types Unicode text (optionally pressing Return when submit=true). Requires desktop UI control enabled in Settings and enforces dynamic risk approval, password-field blocking, modifier-release waiting, and 400ms human-activity yield."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "element_id": {
                    "type": "string",
                    "description": "Target element_id returned by the latest read_ui snapshot (e.g. '#1')."
                },
                "snapshot_id": {
                    "type": "string",
                    "description": "Optional snapshot_id to verify against the latest read_ui snapshot."
                },
                "text": {
                    "type": "string",
                    "description": "Non-empty Unicode text to type into the target element (max 4000 chars, no NUL bytes)."
                },
                "submit": {
                    "type": "boolean",
                    "description": "If true, presses Return after typing (always requires explicit confirmation)."
                }
            },
            "required": ["element_id", "text"]
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::MustComplete
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        ApprovalPolicy::Tainted
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            reversibility: ActionReversibility::Reversible,
            egress: ActionEgress::Local,
            scope: ActionScope::App,
        }
    }

    fn counts_as_ui_action(&self) -> bool {
        true
    }

    fn assess_call(&self, args: &Value, ctx: &ToolAssessmentContext) -> ActionRiskAssessment {
        let submit = args.get("submit").and_then(Value::as_bool).unwrap_or(false);
        let (target_app_id, target_app, target_rect, high_risk_sink, summary, text_payload) =
            self.resolve_for_assessment(args, ctx);

        // [HIGH-2] Any `\n`, `\r`, or control character inside `text` can submit a message or
        // execute a command when typed via CGEvent/paste, so ALWAYS escalate equivalently to
        // `submit = true` (`Commit + Irreversible + External`), forbidding AppForTurn lease use.
        let effective_submit =
            submit || text_payload.as_deref().is_some_and(has_control_or_newline);

        let (phase, risk) = if effective_submit {
            (
                ActionPhase::Commit,
                ActionRisk {
                    reversibility: ActionReversibility::Irreversible,
                    egress: ActionEgress::External,
                    scope: ActionScope::App,
                },
            )
        } else {
            (
                ActionPhase::Stage,
                ActionRisk {
                    reversibility: ActionReversibility::Reversible,
                    egress: ActionEgress::Local,
                    scope: ActionScope::App,
                },
            )
        };

        let binding_hash = compute_approval_binding_hash(
            self.name(),
            target_app.as_deref(),
            Some(summary.as_str()),
            text_payload.as_deref(),
        );

        ActionRiskAssessment {
            risk,
            phase,
            target_app_id,
            target_app,
            target_summary: Some(summary),
            text_payload,
            high_risk_sink,
            approval_binding_hash: Some(binding_hash),
            target_rect,
        }
    }

    fn preflight_before_approval(&self, args: &Value) -> Option<ToolOutput> {
        let Some(element_id) = args
            .get("element_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Some(ToolOutput::err(
                "missing required string parameter `element_id`",
            ));
        };
        let snapshot_id = args
            .get("snapshot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(text) = args.get("text").and_then(Value::as_str) else {
            return Some(ToolOutput::err("missing required string parameter `text`"));
        };
        if let Err(err) = validate_type_text(text) {
            return Some(ToolOutput::err(err));
        }

        if !self.desktop_policy.snapshot().ui_control_enabled {
            return Some(disabled_in_app_settings_output(
                self.executor.permission_status(),
            ));
        }
        if let Some(out) = permission_gate_output(self.executor.permission_status()) {
            return Some(out);
        }

        let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element(
            element_id,
            snapshot_id,
            self.snapshot_max_age_ms,
        ) {
            Ok(found) => found,
            Err((status, message)) => {
                return Some(ToolOutput::ok(json!({
                    "ok": false,
                    "status": status,
                    "element_id": element_id,
                    "message": message,
                })));
            }
        };

        if snapshot.pid <= 0 || snapshot.pid == std::process::id() as i32 {
            return Some(ToolOutput::ok(json!({
                "ok": false,
                "status": "self_process_blocked",
                "element_id": elem.element_id,
                "message": "Refusing focus_and_type targeting Furifuri's own process.",
            })));
        }
        if elem.is_secure || is_secure_ax_role(&elem.role, elem.subrole.as_deref()) {
            return Some(ToolOutput::ok(json!({
                "ok": false,
                "status": "secure_field_blocked",
                "element_id": elem.element_id,
                "message": "Refusing focus_and_type on password/secure input field (AXSecureTextField).",
            })));
        }
        let snap_fg = ForegroundAppInfo {
            pid: Some(snapshot.pid),
            app_name: Some(snapshot.app_name.clone()),
            bundle_id: snapshot.bundle_id.clone(),
            window_title: Some(snapshot.window_title.clone()),
        };
        if let Some(blocked) = self.sensitive_policy.check(&snap_fg) {
            return Some(sensitive_app_blocked_json(&blocked));
        }

        None
    }

    fn approval_summary(&self, args: &Value) -> String {
        let (_, _, _, _, summary, _) =
            self.resolve_for_assessment(args, &ToolAssessmentContext::default());
        summary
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

            let Some(element_id) = args
                .get("element_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
            else {
                return Ok(ToolOutput::err(
                    "missing required string parameter `element_id`",
                ));
            };
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let Some(text) = args.get("text").and_then(Value::as_str).map(ToOwned::to_owned)
            else {
                return Ok(ToolOutput::err("missing required string parameter `text`"));
            };
            if let Err(err) = validate_type_text(&text) {
                return Ok(ToolOutput::err(err));
            }
            let submit = args.get("submit").and_then(Value::as_bool).unwrap_or(false);

            // Gate 1: Privacy master toggle (`ui_control_enabled`, default false).
            if !self.desktop_policy.snapshot().ui_control_enabled {
                return Ok(disabled_in_app_settings_output(
                    self.executor.permission_status(),
                ));
            }

            // Gate 2: Zero-prompt Accessibility permission check.
            if let Some(out) = permission_gate_output(self.executor.permission_status()) {
                return Ok(out);
            }

            // Fresh snapshot lookup (60s staleness guard).
            let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element(
                &element_id,
                snapshot_id.as_deref(),
                self.snapshot_max_age_ms,
            ) {
                Ok(found) => found,
                Err((status, message)) => {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": status,
                        "element_id": element_id,
                        "message": message,
                    })));
                }
            };

            // Gate 3 (pre-exec): Hard block self PID, sensitive apps & AXSecureTextField.
            if snapshot.pid <= 0 || snapshot.pid == std::process::id() as i32 {
                return Ok(ToolOutput::ok(json!({
                    "ok": false,
                    "status": "self_process_blocked",
                    "element_id": elem.element_id,
                    "message": "Refusing focus_and_type targeting Furifuri's own process.",
                })));
            }
            if elem.is_secure || is_secure_ax_role(&elem.role, elem.subrole.as_deref()) {
                return Ok(ToolOutput::ok(json!({
                    "ok": false,
                    "status": "secure_field_blocked",
                    "element_id": elem.element_id,
                    "message": "Refusing focus_and_type on password/secure input field (AXSecureTextField).",
                })));
            }
            let snap_fg = ForegroundAppInfo {
                pid: Some(snapshot.pid),
                app_name: Some(snapshot.app_name.clone()),
                bundle_id: snapshot.bundle_id.clone(),
                window_title: Some(snapshot.window_title.clone()),
            };
            if let Some(blocked) = self.sensitive_policy.check(&snap_fg) {
                return Ok(sensitive_app_blocked_json(&blocked));
            }

            let target = build_ui_action_target(&self.snapshot_cache, snapshot, elem);
            let executor = Arc::clone(&self.executor);
            let sensitive_policy = Arc::clone(&self.sensitive_policy);
            let timeout = self.timeout;
            let dropped_flag = Arc::new(AtomicBool::new(false));
            let mut drop_guard = CancelOnDrop::new(Arc::clone(&dropped_flag));
            let worker_cancel = ctx.cancel_token.child_token();
            let cancel_for_worker = worker_cancel.clone();
            let dropped_for_worker = Arc::clone(&dropped_flag);

            let handle = tokio::task::spawn_blocking(move || {
                let cancel_check = move || {
                    cancel_for_worker.is_cancelled()
                        || dropped_for_worker.load(Ordering::Acquire)
                };
                executor.focus_and_type(
                    &target,
                    &text,
                    submit,
                    &sensitive_policy,
                    Some(&cancel_check),
                )
            });

            let res = tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => {
                    worker_cancel.cancel();
                    dropped_flag.store(true, Ordering::Release);
                    return Err(AgentError::Cancelled);
                }
                r = tokio::time::timeout(timeout, handle) => {
                    drop_guard.disarm();
                    r
                }
            };

            match res {
                Ok(Ok(Ok(outcome))) => Ok(ToolOutput::ok(json!({
                    "ok": true,
                    "method": outcome.method.as_str(),
                    "verified_readback": outcome.verified_readback,
                    "submitted": outcome.submitted,
                    "element_id": outcome.element_id,
                    "app_name": outcome.app_name,
                }))),
                Ok(Ok(Err(abort))) => map_ui_action_abort(abort),
                Ok(Err(join_err)) => Ok(ToolOutput::err(format!(
                    "focus_and_type worker task failed: {join_err}"
                ))),
                Err(_) => {
                    worker_cancel.cancel();
                    dropped_flag.store(true, Ordering::Release);
                    Ok(ToolOutput::err(format!(
                        "focus_and_type timed out after {}ms",
                        timeout.as_millis()
                    )))
                }
            }
        })
    }
}

/// Controlled UI tool #2: invokes semantic `AXPress` (with tagged center-click fallback)
/// on an element from the latest `read_ui` snapshot.
///
/// Risk matrix:
/// - Commit/destructive/external/unlabeled buttons or `is_commit=true` -> `ActionPhase::Commit` +
///   `ActionRisk { Irreversible, External, App }` (100% forced approval + Overlay preview);
/// - Ordinary navigation/expand controls -> `ActionPhase::Commit` +
///   `ActionRisk { Reversible, Local, App }` + `ApprovalPolicy::Tainted` (auto in clean non-high-risk
///   turns; 100% forced approval + Overlay preview in tainted turns or high-risk apps).
pub struct PressElementTool {
    executor: Arc<dyn UiActionExecutor>,
    snapshot_cache: SharedAxSnapshotCache,
    desktop_policy: SharedDesktopPolicy,
    sensitive_policy: Arc<SensitiveAppPolicy>,
    snapshot_max_age_ms: u64,
    timeout: Duration,
}

impl PressElementTool {
    pub fn new(
        executor: Arc<dyn UiActionExecutor>,
        snapshot_cache: SharedAxSnapshotCache,
        desktop_policy: SharedDesktopPolicy,
        sensitive_policy: Arc<SensitiveAppPolicy>,
    ) -> Self {
        Self {
            executor,
            snapshot_cache,
            desktop_policy,
            sensitive_policy,
            snapshot_max_age_ms: DEFAULT_AX_SNAPSHOT_MAX_AGE_MS,
            timeout: DEFAULT_UI_ACTION_TIMEOUT,
        }
    }

    pub fn with_snapshot_max_age_ms(mut self, max_age_ms: u64) -> Self {
        self.snapshot_max_age_ms = max_age_ms;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }

    fn resolve_for_assessment(
        &self,
        args: &Value,
        _ctx: &ToolAssessmentContext,
    ) -> (
        Option<String>,
        Option<String>,
        Option<OverlayRect>,
        bool,
        bool,
        String,
    ) {
        let element_id = args
            .get("element_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let snapshot_id = args
            .get("snapshot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let explicit_commit = args
            .get("is_commit")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if let Some(elem_id) = element_id
            && let Ok((snapshot, elem)) = self.snapshot_cache.lookup_fresh_element(
                elem_id,
                snapshot_id,
                self.snapshot_max_age_ms,
            )
        {
            let target_app_id = extract_target_app_id(&snapshot);
            let target_app = format_target_app(&snapshot);
            let elem_label = format_element_label(&elem);
            let target_rect = elem.frame.as_ref().and_then(OverlayRect::from_screen_rect);
            let high_risk = is_high_risk_snapshot_or_element(&snapshot, Some(&elem));
            let is_commit_like = explicit_commit || is_commit_or_destructive_element(&elem);
            let summary = format!(
                "点击 {} 中的「{}」（{} / {}）",
                sanitize_ax_text(&snapshot.app_name, 48),
                elem_label,
                elem.element_id,
                snapshot.snapshot_id
            );
            return (
                target_app_id,
                Some(target_app),
                target_rect,
                high_risk,
                is_commit_like,
                summary,
            );
        }

        // [MEDIUM-1] Fail-safe: unknown/unresolvable target never falls back to turn-initial
        // `ctx.foreground`, marks high_risk_sink=true, and escalates as commit-like.
        let id_str = element_id.unwrap_or("?");
        let summary = format!("点击目标元素 {id_str}");
        (None, None, None, true, true, summary)
    }
}

impl AgentTool for PressElementTool {
    fn name(&self) -> &str {
        "press_element"
    }

    fn description(&self) -> &str {
        "Clicks or presses a UI control from the latest read_ui snapshot via semantic AXPress (with safe tagged center-click fallback). Commit/destructive buttons always require confirmation; tainted contexts always require confirmation."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "element_id": {
                    "type": "string",
                    "description": "Target element_id returned by the latest read_ui snapshot (e.g. '#2')."
                },
                "snapshot_id": {
                    "type": "string",
                    "description": "Optional snapshot_id to verify against the latest read_ui snapshot."
                },
                "is_commit": {
                    "type": "boolean",
                    "description": "Set true when clicking this control submits, sends, saves, pays, deletes, or commits an external/irreversible action."
                }
            },
            "required": ["element_id"]
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::MustComplete
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        ApprovalPolicy::Tainted
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            reversibility: ActionReversibility::Reversible,
            egress: ActionEgress::Local,
            scope: ActionScope::App,
        }
    }

    fn counts_as_ui_action(&self) -> bool {
        true
    }

    fn assess_call(&self, args: &Value, ctx: &ToolAssessmentContext) -> ActionRiskAssessment {
        let (target_app_id, target_app, target_rect, high_risk_sink, is_commit_like, summary) =
            self.resolve_for_assessment(args, ctx);

        let risk = if is_commit_like {
            ActionRisk {
                reversibility: ActionReversibility::Irreversible,
                egress: ActionEgress::External,
                scope: ActionScope::App,
            }
        } else {
            ActionRisk {
                reversibility: ActionReversibility::Reversible,
                egress: ActionEgress::Local,
                scope: ActionScope::App,
            }
        };

        let binding_hash = compute_approval_binding_hash(
            self.name(),
            target_app.as_deref(),
            Some(summary.as_str()),
            None,
        );

        ActionRiskAssessment {
            risk,
            phase: ActionPhase::Commit,
            target_app_id,
            target_app,
            target_summary: Some(summary),
            text_payload: None,
            high_risk_sink,
            approval_binding_hash: Some(binding_hash),
            target_rect,
        }
    }

    fn preflight_before_approval(&self, args: &Value) -> Option<ToolOutput> {
        let Some(element_id) = args
            .get("element_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Some(ToolOutput::err(
                "missing required string parameter `element_id`",
            ));
        };
        let snapshot_id = args
            .get("snapshot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if !self.desktop_policy.snapshot().ui_control_enabled {
            return Some(disabled_in_app_settings_output(
                self.executor.permission_status(),
            ));
        }
        if let Some(out) = permission_gate_output(self.executor.permission_status()) {
            return Some(out);
        }

        let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element(
            element_id,
            snapshot_id,
            self.snapshot_max_age_ms,
        ) {
            Ok(found) => found,
            Err((status, message)) => {
                return Some(ToolOutput::ok(json!({
                    "ok": false,
                    "status": status,
                    "element_id": element_id,
                    "message": message,
                })));
            }
        };

        if snapshot.pid <= 0 || snapshot.pid == std::process::id() as i32 {
            return Some(ToolOutput::ok(json!({
                "ok": false,
                "status": "self_process_blocked",
                "element_id": elem.element_id,
                "message": "Refusing press_element targeting Furifuri's own process.",
            })));
        }
        if elem.is_secure || is_secure_ax_role(&elem.role, elem.subrole.as_deref()) {
            return Some(ToolOutput::ok(json!({
                "ok": false,
                "status": "secure_field_blocked",
                "element_id": elem.element_id,
                "message": "Refusing press_element on password/secure input field (AXSecureTextField).",
            })));
        }
        let snap_fg = ForegroundAppInfo {
            pid: Some(snapshot.pid),
            app_name: Some(snapshot.app_name.clone()),
            bundle_id: snapshot.bundle_id.clone(),
            window_title: Some(snapshot.window_title.clone()),
        };
        if let Some(blocked) = self.sensitive_policy.check(&snap_fg) {
            return Some(sensitive_app_blocked_json(&blocked));
        }

        None
    }

    fn approval_summary(&self, args: &Value) -> String {
        let (_, _, _, _, _, summary) =
            self.resolve_for_assessment(args, &ToolAssessmentContext::default());
        summary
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

            let Some(element_id) = args
                .get("element_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
            else {
                return Ok(ToolOutput::err(
                    "missing required string parameter `element_id`",
                ));
            };
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);

            // Gate 1: Privacy master toggle.
            if !self.desktop_policy.snapshot().ui_control_enabled {
                return Ok(disabled_in_app_settings_output(
                    self.executor.permission_status(),
                ));
            }

            // Gate 2: Zero-prompt Accessibility permission check.
            if let Some(out) = permission_gate_output(self.executor.permission_status()) {
                return Ok(out);
            }

            let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element(
                &element_id,
                snapshot_id.as_deref(),
                self.snapshot_max_age_ms,
            ) {
                Ok(found) => found,
                Err((status, message)) => {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": status,
                        "element_id": element_id,
                        "message": message,
                    })));
                }
            };

            // Gate 3 (pre-exec): Hard block self PID, sensitive apps & AXSecureTextField.
            if snapshot.pid <= 0 || snapshot.pid == std::process::id() as i32 {
                return Ok(ToolOutput::ok(json!({
                    "ok": false,
                    "status": "self_process_blocked",
                    "element_id": elem.element_id,
                    "message": "Refusing press_element targeting Furifuri's own process.",
                })));
            }
            if elem.is_secure || is_secure_ax_role(&elem.role, elem.subrole.as_deref()) {
                return Ok(ToolOutput::ok(json!({
                    "ok": false,
                    "status": "secure_field_blocked",
                    "element_id": elem.element_id,
                    "message": "Refusing press_element on password/secure input field (AXSecureTextField).",
                })));
            }
            let snap_fg = ForegroundAppInfo {
                pid: Some(snapshot.pid),
                app_name: Some(snapshot.app_name.clone()),
                bundle_id: snapshot.bundle_id.clone(),
                window_title: Some(snapshot.window_title.clone()),
            };
            if let Some(blocked) = self.sensitive_policy.check(&snap_fg) {
                return Ok(sensitive_app_blocked_json(&blocked));
            }

            let target = build_ui_action_target(&self.snapshot_cache, snapshot, elem);
            let executor = Arc::clone(&self.executor);
            let sensitive_policy = Arc::clone(&self.sensitive_policy);
            let timeout = self.timeout;
            let dropped_flag = Arc::new(AtomicBool::new(false));
            let mut drop_guard = CancelOnDrop::new(Arc::clone(&dropped_flag));
            let worker_cancel = ctx.cancel_token.child_token();
            let cancel_for_worker = worker_cancel.clone();
            let dropped_for_worker = Arc::clone(&dropped_flag);

            let handle = tokio::task::spawn_blocking(move || {
                let cancel_check = move || {
                    cancel_for_worker.is_cancelled()
                        || dropped_for_worker.load(Ordering::Acquire)
                };
                executor.press_element(&target, &sensitive_policy, Some(&cancel_check))
            });

            let res = tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => {
                    worker_cancel.cancel();
                    dropped_flag.store(true, Ordering::Release);
                    return Err(AgentError::Cancelled);
                }
                r = tokio::time::timeout(timeout, handle) => {
                    drop_guard.disarm();
                    r
                }
            };

            match res {
                Ok(Ok(Ok(outcome))) => Ok(ToolOutput::ok(json!({
                    "ok": true,
                    "method": outcome.method.as_str(),
                    "element_id": outcome.element_id,
                    "app_name": outcome.app_name,
                }))),
                Ok(Ok(Err(abort))) => map_ui_action_abort(abort),
                Ok(Err(join_err)) => Ok(ToolOutput::err(format!(
                    "press_element worker task failed: {join_err}"
                ))),
                Err(_) => {
                    worker_cancel.cancel();
                    dropped_flag.store(true, Ordering::Release);
                    Ok(ToolOutput::err(format!(
                        "press_element timed out after {}ms",
                        timeout.as_millis()
                    )))
                }
            }
        })
    }
}

/// Controlled UI tool #3: explicit semantic Return / submit action.
///
/// Always classified as `ActionPhase::Commit`, `ActionRisk { Irreversible, External, App }`,
/// and `ApprovalPolicy::Always` (100% forced confirmation, attaching `target_rect` when
/// `element_id` is supplied).
pub struct SubmitElementTool {
    executor: Arc<dyn UiActionExecutor>,
    snapshot_cache: SharedAxSnapshotCache,
    desktop_policy: SharedDesktopPolicy,
    sensitive_policy: Arc<SensitiveAppPolicy>,
    snapshot_max_age_ms: u64,
    timeout: Duration,
}

impl SubmitElementTool {
    pub fn new(
        executor: Arc<dyn UiActionExecutor>,
        snapshot_cache: SharedAxSnapshotCache,
        desktop_policy: SharedDesktopPolicy,
        sensitive_policy: Arc<SensitiveAppPolicy>,
    ) -> Self {
        Self {
            executor,
            snapshot_cache,
            desktop_policy,
            sensitive_policy,
            snapshot_max_age_ms: DEFAULT_AX_SNAPSHOT_MAX_AGE_MS,
            timeout: DEFAULT_UI_ACTION_TIMEOUT,
        }
    }

    pub fn with_snapshot_max_age_ms(mut self, max_age_ms: u64) -> Self {
        self.snapshot_max_age_ms = max_age_ms;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }

    fn resolve_for_assessment(
        &self,
        args: &Value,
        _ctx: &ToolAssessmentContext,
    ) -> (Option<String>, Option<String>, Option<OverlayRect>, bool, String) {
        let element_id = args
            .get("element_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let snapshot_id = args
            .get("snapshot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(elem_id) = element_id
            && let Ok((snapshot, elem)) = self.snapshot_cache.lookup_fresh_element(
                elem_id,
                snapshot_id,
                self.snapshot_max_age_ms,
            )
        {
            let target_app_id = extract_target_app_id(&snapshot);
            let target_app = format_target_app(&snapshot);
            let elem_label = format_element_label(&elem);
            let target_rect = elem.frame.as_ref().and_then(OverlayRect::from_screen_rect);
            let high_risk = is_high_risk_snapshot_or_element(&snapshot, Some(&elem));
            let summary = format!(
                "在 {}「{}」的「{}」（pid {} / {} / {}）发送回车提交",
                sanitize_ax_text(&snapshot.app_name, 48),
                sanitize_ax_text(&snapshot.window_title, 48),
                elem_label,
                snapshot.pid,
                elem.element_id,
                snapshot.snapshot_id
            );
            return (target_app_id, Some(target_app), target_rect, high_risk, summary);
        }

        // HIGH-3: Even when `element_id` is omitted, bind strictly to the fresh AX snapshot
        // `(snapshot_id, pid, app_name, bundle_id, window_title)` and live frontmost PID so
        // window switching or snapshot expiry between approval and execution triggers SHA-256
        // `approval_binding_hash` drift detection.
        if element_id.is_none()
            && let Ok(snapshot) = self
                .snapshot_cache
                .lookup_fresh_snapshot(snapshot_id, self.snapshot_max_age_ms)
        {
            let target_app_id = extract_target_app_id(&snapshot);
            let target_app = format_target_app(&snapshot);
            let target_rect = snapshot
                .window_frame
                .as_ref()
                .and_then(OverlayRect::from_screen_rect);
            let live_front_pid = self.executor.frontmost_app_pid();
            let pid_drifted = live_front_pid.is_some_and(|p| p != snapshot.pid);
            let is_self_pid = snapshot.pid <= 0 || snapshot.pid == std::process::id() as i32;
            let high_risk = is_self_pid
                || pid_drifted
                || is_high_risk_snapshot_or_element(&snapshot, None);
            let drift_note = match live_front_pid {
                Some(p) if p != snapshot.pid => format!(" [前台已切换至 pid {p}]"),
                _ => String::new(),
            };
            let summary = format!(
                "在 {}「{}」（pid {} / {}）当前焦点控件发送回车提交{drift_note}",
                sanitize_ax_text(&snapshot.app_name, 48),
                sanitize_ax_text(&snapshot.window_title, 48),
                snapshot.pid,
                snapshot.snapshot_id
            );
            return (target_app_id, Some(target_app), target_rect, high_risk, summary);
        }

        // Fail-safe: missing/stale snapshot marks high_risk_sink=true and cannot blind-submit.
        let summary = match element_id {
            Some(id) => format!("无有效前沿窗口快照，无法定位目标元素 {id}（需先调用 read_ui）"),
            None => "无有效前台窗口快照（需先调用 read_ui，不会盲发回车）".to_owned(),
        };
        (None, None, None, true, summary)
    }
}

impl AgentTool for SubmitElementTool {
    fn name(&self) -> &str {
        "submit_element"
    }

    fn description(&self) -> &str {
        "Explicitly submits the target UI element (or currently focused non-secure control) by sending a Return keystroke. Always requires explicit user confirmation."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "element_id": {
                    "type": "string",
                    "description": "Optional element_id from the latest read_ui snapshot to focus before pressing Return."
                },
                "snapshot_id": {
                    "type": "string",
                    "description": "Optional snapshot_id to verify against the latest read_ui snapshot."
                }
            }
        })
    }

    fn cancel_policy(&self) -> CancelPolicy {
        CancelPolicy::MustComplete
    }

    fn approval_policy(&self) -> ApprovalPolicy {
        ApprovalPolicy::Always
    }

    fn action_risk(&self) -> ActionRisk {
        ActionRisk {
            reversibility: ActionReversibility::Irreversible,
            egress: ActionEgress::External,
            scope: ActionScope::App,
        }
    }

    fn counts_as_ui_action(&self) -> bool {
        true
    }

    fn assess_call(&self, args: &Value, ctx: &ToolAssessmentContext) -> ActionRiskAssessment {
        let (target_app_id, target_app, target_rect, high_risk_sink, summary) =
            self.resolve_for_assessment(args, ctx);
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
            target_rect,
        }
    }

    fn preflight_before_approval(&self, args: &Value) -> Option<ToolOutput> {
        let element_id = args
            .get("element_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let snapshot_id = args
            .get("snapshot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if !self.desktop_policy.snapshot().ui_control_enabled {
            return Some(disabled_in_app_settings_output(
                self.executor.permission_status(),
            ));
        }
        if let Some(out) = permission_gate_output(self.executor.permission_status()) {
            return Some(out);
        }

        if let Some(elem_id) = element_id {
            let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element(
                elem_id,
                snapshot_id,
                self.snapshot_max_age_ms,
            ) {
                Ok(found) => found,
                Err((status, message)) => {
                    return Some(ToolOutput::ok(json!({
                        "ok": false,
                        "status": status,
                        "element_id": elem_id,
                        "message": message,
                    })));
                }
            };
            if snapshot.pid <= 0 || snapshot.pid == std::process::id() as i32 {
                return Some(ToolOutput::ok(json!({
                    "ok": false,
                    "status": "self_process_blocked",
                    "element_id": elem.element_id,
                    "message": "Refusing submit_element targeting Furifuri's own process.",
                })));
            }
            if elem.is_secure || is_secure_ax_role(&elem.role, elem.subrole.as_deref()) {
                return Some(ToolOutput::ok(json!({
                    "ok": false,
                    "status": "secure_field_blocked",
                    "element_id": elem.element_id,
                    "message": "Refusing submit_element on password/secure input field (AXSecureTextField).",
                })));
            }
            let snap_fg = ForegroundAppInfo {
                pid: Some(snapshot.pid),
                app_name: Some(snapshot.app_name.clone()),
                bundle_id: snapshot.bundle_id.clone(),
                window_title: Some(snapshot.window_title.clone()),
            };
            if let Some(blocked) = self.sensitive_policy.check(&snap_fg) {
                return Some(sensitive_app_blocked_json(&blocked));
            }
        } else {
            let snapshot = match self
                .snapshot_cache
                .lookup_fresh_snapshot(snapshot_id, self.snapshot_max_age_ms)
            {
                Ok(snap) => snap,
                Err((status, message)) => {
                    return Some(ToolOutput::ok(json!({
                        "ok": false,
                        "status": status,
                        "message": message,
                    })));
                }
            };
            if snapshot.pid <= 0 || snapshot.pid == std::process::id() as i32 {
                return Some(ToolOutput::ok(json!({
                    "ok": false,
                    "status": "self_process_blocked",
                    "message": "Refusing submit_element targeting Furifuri's own process.",
                })));
            }
            let snap_fg = ForegroundAppInfo {
                pid: Some(snapshot.pid),
                app_name: Some(snapshot.app_name.clone()),
                bundle_id: snapshot.bundle_id.clone(),
                window_title: Some(snapshot.window_title.clone()),
            };
            if let Some(blocked) = self.sensitive_policy.check(&snap_fg) {
                return Some(sensitive_app_blocked_json(&blocked));
            }
        }

        None
    }

    fn approval_summary(&self, args: &Value) -> String {
        let (_, _, _, _, summary) =
            self.resolve_for_assessment(args, &ToolAssessmentContext::default());
        summary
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
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);

            // Gate 1: Privacy master toggle.
            if !self.desktop_policy.snapshot().ui_control_enabled {
                return Ok(disabled_in_app_settings_output(
                    self.executor.permission_status(),
                ));
            }

            // Gate 2: Zero-prompt Accessibility permission check.
            if let Some(out) = permission_gate_output(self.executor.permission_status()) {
                return Ok(out);
            }

            let target = if let Some(ref elem_id) = element_id {
                let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element(
                    elem_id,
                    snapshot_id.as_deref(),
                    self.snapshot_max_age_ms,
                ) {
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
                if snapshot.pid <= 0 || snapshot.pid == std::process::id() as i32 {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "self_process_blocked",
                        "element_id": elem.element_id,
                        "message": "Refusing submit_element targeting Furifuri's own process.",
                    })));
                }
                if elem.is_secure || is_secure_ax_role(&elem.role, elem.subrole.as_deref()) {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "secure_field_blocked",
                        "element_id": elem.element_id,
                        "message": "Refusing submit_element on password/secure input field (AXSecureTextField).",
                    })));
                }
                let snap_fg = ForegroundAppInfo {
                    pid: Some(snapshot.pid),
                    app_name: Some(snapshot.app_name.clone()),
                    bundle_id: snapshot.bundle_id.clone(),
                    window_title: Some(snapshot.window_title.clone()),
                };
                if let Some(blocked) = self.sensitive_policy.check(&snap_fg) {
                    return Ok(sensitive_app_blocked_json(&blocked));
                }
                SubmitTarget::Element(Box::new(build_ui_action_target(
                    &self.snapshot_cache,
                    snapshot,
                    elem,
                )))
            } else {
                // HIGH-3: Targetless submit_element MUST bind to a fresh AX snapshot (<= 60s),
                // refuse Furifuri's own PID, and enforce SensitiveAppPolicy before sending Return.
                let snapshot = match self
                    .snapshot_cache
                    .lookup_fresh_snapshot(snapshot_id.as_deref(), self.snapshot_max_age_ms)
                {
                    Ok(snap) => snap,
                    Err((status, message)) => {
                        return Ok(ToolOutput::ok(json!({
                            "ok": false,
                            "status": status,
                            "message": message,
                        })));
                    }
                };
                if snapshot.pid <= 0 || snapshot.pid == std::process::id() as i32 {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "self_process_blocked",
                        "message": "Refusing submit_element targeting Furifuri's own process.",
                    })));
                }
                let snap_fg = ForegroundAppInfo {
                    pid: Some(snapshot.pid),
                    app_name: Some(snapshot.app_name.clone()),
                    bundle_id: snapshot.bundle_id.clone(),
                    window_title: Some(snapshot.window_title.clone()),
                };
                if let Some(blocked) = self.sensitive_policy.check(&snap_fg) {
                    return Ok(sensitive_app_blocked_json(&blocked));
                }
                SubmitTarget::Window {
                    snapshot_id: snapshot.snapshot_id,
                    pid: snapshot.pid,
                    app_name: snapshot.app_name,
                    bundle_id: snapshot.bundle_id,
                    window_title: snapshot.window_title,
                }
            };

            let executor = Arc::clone(&self.executor);
            let sensitive_policy = Arc::clone(&self.sensitive_policy);
            let timeout = self.timeout;
            let dropped_flag = Arc::new(AtomicBool::new(false));
            let mut drop_guard = CancelOnDrop::new(Arc::clone(&dropped_flag));
            let worker_cancel = ctx.cancel_token.child_token();
            let cancel_for_worker = worker_cancel.clone();
            let dropped_for_worker = Arc::clone(&dropped_flag);

            let handle = tokio::task::spawn_blocking(move || {
                let cancel_check = move || {
                    cancel_for_worker.is_cancelled()
                        || dropped_for_worker.load(Ordering::Acquire)
                };
                executor.submit_element(&target, &sensitive_policy, Some(&cancel_check))
            });

            let res = tokio::select! {
                biased;
                _ = ctx.cancel_token.cancelled() => {
                    worker_cancel.cancel();
                    dropped_flag.store(true, Ordering::Release);
                    return Err(AgentError::Cancelled);
                }
                r = tokio::time::timeout(timeout, handle) => {
                    drop_guard.disarm();
                    r
                }
            };

            match res {
                Ok(Ok(Ok(outcome))) => Ok(ToolOutput::ok(json!({
                    "ok": true,
                    "method": outcome.method,
                    "submitted": outcome.submitted,
                    "element_id": outcome.element_id,
                    "app_name": outcome.app_name,
                }))),
                Ok(Ok(Err(abort))) => map_ui_action_abort(abort),
                Ok(Err(join_err)) => Ok(ToolOutput::err(format!(
                    "submit_element worker task failed: {join_err}"
                ))),
                Err(_) => {
                    worker_cancel.cancel();
                    dropped_flag.store(true, Ordering::Release);
                    Ok(ToolOutput::err(format!(
                        "submit_element timed out after {}ms",
                        timeout.as_millis()
                    )))
                }
            }
        })
    }
}

/// Registers all 3 controlled semantic UI action tools (`focus_and_type`, `press_element`,
/// `submit_element`) into `registry`.
pub fn register_ui_control_tools(
    registry: &mut ToolRegistry,
    executor: Arc<dyn UiActionExecutor>,
    snapshot_cache: SharedAxSnapshotCache,
    desktop_policy: SharedDesktopPolicy,
    sensitive_policy: Arc<SensitiveAppPolicy>,
) {
    registry.register(Arc::new(FocusAndTypeTool::new(
        Arc::clone(&executor),
        snapshot_cache.clone(),
        desktop_policy.clone(),
        Arc::clone(&sensitive_policy),
    )));
    registry.register(Arc::new(PressElementTool::new(
        Arc::clone(&executor),
        snapshot_cache.clone(),
        desktop_policy.clone(),
        Arc::clone(&sensitive_policy),
    )));
    registry.register(Arc::new(SubmitElementTool::new(
        executor,
        snapshot_cache,
        desktop_policy,
        sensitive_policy,
    )));
}
