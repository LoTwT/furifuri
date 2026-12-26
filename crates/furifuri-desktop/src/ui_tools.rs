//! Controlled semantic UI action tools (`focus_and_type`, `press_element`,
//! `submit_element`, `run_ui_sequence`) wired into the two-tier dynamic per-call
//! risk matrix, SHA-256 approval binding hash, `kind="overlay"` amber preview,
//! owner-isolated AX snapshot cache with bounded 60s/180s TTL renewal, 6 unbypassable
//! runtime safety gates, and weighted per-turn UI action circuit breaker.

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
    AxElementSnapshot, AxPermissionStatus, AxReadBudget, AxReaderExecutor, AxWindowSnapshot,
    DEFAULT_AX_SNAPSHOT_HARD_CAP_MS, DEFAULT_AX_SNAPSHOT_MAX_AGE_MS, MAX_AX_BUNDLE_ID_CHARS,
    REDACTED_SECURE_VALUE, SharedAxSnapshotCache, is_external_content_app, is_secure_ax_role,
    sanitize_ax_text,
};
use crate::sensitive_app::{ForegroundAppInfo, SensitiveAppMatch, SensitiveAppPolicy};
use crate::tools::SharedDesktopPolicy;
use crate::ui_action::{
    ClickFallbackTarget, LiveTargetObservation, MAX_CLICK_FALLBACK_DRIFT_PT,
    MAX_UI_TYPE_TEXT_CHARS, SubmitTarget, UiActionAbort, UiActionExecutor, UiActionTarget,
    UiStepExecOptions, evaluate_click_fallback_coordinate, is_commit_or_destructive_element,
};

/// Default async timeout wrapping blocking UI action execution (`5s`, covering bounded
/// `<= 1500ms` modifier wait + typing/readback/transient paste fallback).
pub const DEFAULT_UI_ACTION_TIMEOUT: Duration = Duration::from_secs(5);

/// Minimum number of steps permitted in a single `run_ui_sequence` call (`1`).
pub const MIN_UI_SEQUENCE_STEPS: usize = 1;

/// Maximum number of steps permitted in a single `run_ui_sequence` call (`8`).
pub const MAX_UI_SEQUENCE_STEPS: usize = 8;

/// Compact wall-clock budget for optional post-action display readback after `run_ui_sequence`.
pub const POST_ACTION_READBACK_MAX_DURATION: Duration = Duration::from_millis(80);

/// Per-call Mach IPC messaging timeout for optional post-action display readback (`0.1s`).
pub const POST_ACTION_READBACK_MESSAGING_TIMEOUT_SECS: f32 = 0.1;

/// Maximum AX traversal depth for optional post-action display readback (`8`).
pub const POST_ACTION_READBACK_MAX_DEPTH: usize = 8;

/// Maximum AX nodes visited during optional post-action display readback (`60`).
pub const POST_ACTION_READBACK_MAX_NODES: usize = 60;

/// Async wall-clock ceiling wrapping blocking post-action display readback (`120ms`).
pub const POST_ACTION_READBACK_ASYNC_TIMEOUT: Duration = Duration::from_millis(120);

/// Maximum number of deduplicated non-empty display strings returned in `post_action_display`.
pub const MAX_POST_ACTION_DISPLAY_VALUES: usize = 6;

/// Maximum character length for each sanitized `post_action_display` entry.
pub const MAX_POST_ACTION_DISPLAY_CHARS: usize = 160;

/// Extracts up to [`MAX_POST_ACTION_DISPLAY_VALUES`] (`6`) deduplicated, sanitized non-button
/// display/text values from an [`AxWindowSnapshot`], strictly skipping any secure password field
/// (`is_secure == true`, `AXSecureTextField`, or `[REDACTED]`).
pub fn extract_post_action_display_values(snapshot: &AxWindowSnapshot) -> Vec<String> {
    let mut values: Vec<String> = Vec::with_capacity(MAX_POST_ACTION_DISPLAY_VALUES);
    for elem in &snapshot.elements {
        if values.len() >= MAX_POST_ACTION_DISPLAY_VALUES {
            break;
        }
        if elem.is_secure || is_secure_ax_role(&elem.role, elem.subrole.as_deref()) {
            continue;
        }
        let raw_candidate = match elem.role.trim() {
            "AXStaticText" | "AXHeading" => elem
                .value
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| elem.label.as_deref().filter(|s| !s.trim().is_empty())),
            "AXTextField" | "AXTextArea" | "AXSearchField" | "AXComboBox" | "AXValueIndicator" => {
                elem.value.as_deref().filter(|s| !s.trim().is_empty())
            }
            _ => None,
        };
        let Some(raw) = raw_candidate else {
            continue;
        };
        let sanitized = sanitize_ax_text(raw, MAX_POST_ACTION_DISPLAY_CHARS);
        if sanitized.is_empty() || sanitized == REDACTED_SECURE_VALUE {
            continue;
        }
        if !values.iter().any(|existing| existing == &sanitized) {
            values.push(sanitized);
        }
    }
    values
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

fn abort_status_and_message(abort: &UiActionAbort) -> (&'static str, String) {
    match abort {
        UiActionAbort::Cancelled => ("cancelled", "UI action cancelled.".to_owned()),
        UiActionAbort::PhysicalModifiersHeld { waited_ms } => (
            "physical_modifiers_held",
            format!(
                "Physical modifier keys remained held for {waited_ms}ms; aborted UI input to avoid corrupting shortcuts or keystrokes."
            ),
        ),
        UiActionAbort::YieldedToUserActivity {
            idle_ms,
            threshold_ms,
        } => (
            "yielded_to_user_activity",
            format!(
                "Detected recent human keyboard/mouse activity ({idle_ms}ms < {threshold_ms}ms); yielded control to the user without injecting input."
            ),
        ),
        UiActionAbort::SensitiveAppBlocked(matched) => {
            ("sensitive_app_blocked", matched.reason.clone())
        }
        UiActionAbort::SecureFieldBlocked(msg) => ("secure_field_blocked", msg.clone()),
        UiActionAbort::SelfProcessBlocked(msg) => ("self_process_blocked", msg.clone()),
        UiActionAbort::TargetProcessExited(msg) => ("target_process_exited", msg.clone()),
        UiActionAbort::ActivationFailed(msg) => ("activation_failed", msg.clone()),
        UiActionAbort::TargetDrifted(msg) => ("target_drifted", msg.clone()),
        UiActionAbort::PermissionRequired(msg) => ("os_permission_required", msg.clone()),
        UiActionAbort::UnsupportedPlatform(msg) => ("unsupported", msg.clone()),
        UiActionAbort::ExecutionFailed(msg) => ("execution_failed", msg.clone()),
    }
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

fn is_external_content_snapshot_or_element(
    snapshot: &AxWindowSnapshot,
    elem: Option<&AxElementSnapshot>,
) -> bool {
    let in_web_area = match elem {
        Some(e) => e.in_web_area,
        None => snapshot.elements.iter().any(|e| e.focused && e.in_web_area),
    };
    is_external_content_app(
        snapshot.bundle_id.as_deref(),
        Some(&snapshot.app_name),
        in_web_area,
    )
}

fn has_control_or_newline(text: &str) -> bool {
    text.chars().any(|c| {
        c == '\n'
            || c == '\r'
            || c == '\u{2028}'
            || c == '\u{2029}'
            || c.is_control()
            || furifuri_core::is_bidi_control(c)
    })
}

fn is_navigation_press_element(elem: &AxElementSnapshot, explicit_commit: bool) -> bool {
    explicit_commit
        || is_commit_or_destructive_element(elem)
        || matches!(elem.role.trim(), "AXLink" | "AXTab" | "AXTabButton")
}

fn build_ui_action_target(
    cache: &SharedAxSnapshotCache,
    owner_task_id: &str,
    snapshot: AxWindowSnapshot,
    elem: AxElementSnapshot,
) -> UiActionTarget {
    #[cfg(target_os = "macos")]
    let handle = cache.lookup_handle_for_owner(owner_task_id, &snapshot.snapshot_id, &elem.element_id);
    #[cfg(not(target_os = "macos"))]
    let _ = (cache, owner_task_id);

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

fn extract_required_snapshot_id(args: &Value) -> Result<String, ToolOutput> {
    args.get("snapshot_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            ToolOutput::ok(json!({
                "ok": false,
                "status": "missing_snapshot_id",
                "message": "Required parameter `snapshot_id` is missing or empty. Call read_ui first and pass its snapshot_id."
            }))
        })
}

fn compute_live_drift_pt(
    snapshot_frame: Option<furifuri_core::ScreenRect>,
    obs: &LiveTargetObservation,
) -> Result<Option<f64>, UiActionAbort> {
    let Some(live_frame) = obs.live_element_frame else {
        return Ok(None);
    };
    let Some(snap_frame) = snapshot_frame else {
        return Ok(None);
    };
    match evaluate_click_fallback_coordinate(
        Some(snap_frame),
        Some(live_frame),
        MAX_CLICK_FALLBACK_DRIFT_PT,
    ) {
        ClickFallbackTarget::UseLiveCenter { drift_pt, .. } => Ok(Some(drift_pt)),
        ClickFallbackTarget::HandleInvalid => Err(UiActionAbort::TargetDrifted(
            "Target element frame became invalid; aborting sequence step.".to_owned(),
        )),
        ClickFallbackTarget::Drifted {
            drift_pt,
            max_drift_pt,
        } => Err(UiActionAbort::TargetDrifted(format!(
            "Target element moved {:.1}pt (> {:.0}pt limit) since read_ui snapshot; aborting without retry.",
            drift_pt, max_drift_pt
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
fn maybe_renew_snapshot_after_action(
    cache: &SharedAxSnapshotCache,
    owner_task_id: &str,
    snapshot: &AxWindowSnapshot,
    obs: Option<&LiveTargetObservation>,
    is_navigation_commit: bool,
    expected_elem_frame: Option<furifuri_core::ScreenRect>,
    drift_pt: Option<f64>,
    max_age_ms: u64,
    hard_cap_ms: u64,
) -> bool {
    if is_navigation_commit {
        return false;
    }
    let Some(obs) = obs else {
        return false;
    };
    let Some(observed_pid) = obs.frontmost_pid else {
        return false;
    };
    let Some(observed_title) = obs.window_title.as_deref() else {
        return false;
    };
    if observed_pid != snapshot.pid || observed_title != snapshot.window_title.as_str() {
        return false;
    }
    if expected_elem_frame.is_some() {
        match drift_pt {
            Some(d) if d.is_finite() && d <= MAX_CLICK_FALLBACK_DRIFT_PT => {}
            _ => return false,
        }
    }
    cache.renew_for_owner(
        owner_task_id,
        &snapshot.snapshot_id,
        observed_pid,
        observed_title,
        false,
        drift_pt,
        max_age_ms,
        hard_cap_ms,
    )
}

/// Controlled UI tool #1: focuses an Accessibility element from the current turn's `read_ui`
/// snapshot, types Unicode text (primary zero-clipboard UTF-16 `CGEvent` path with
/// transient protected `NSPasteboard` fallback), and optionally submits with `Return`.
pub struct FocusAndTypeTool {
    executor: Arc<dyn UiActionExecutor>,
    snapshot_cache: SharedAxSnapshotCache,
    desktop_policy: SharedDesktopPolicy,
    sensitive_policy: Arc<SensitiveAppPolicy>,
    snapshot_max_age_ms: u64,
    snapshot_hard_cap_ms: u64,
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
            snapshot_hard_cap_ms: DEFAULT_AX_SNAPSHOT_HARD_CAP_MS,
            timeout: DEFAULT_UI_ACTION_TIMEOUT,
        }
    }

    pub fn with_snapshot_max_age_ms(mut self, max_age_ms: u64) -> Self {
        self.snapshot_max_age_ms = max_age_ms;
        self
    }

    pub fn with_snapshot_hard_cap_ms(mut self, hard_cap_ms: u64) -> Self {
        self.snapshot_hard_cap_ms = hard_cap_ms;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }

    #[allow(clippy::type_complexity)]
    fn resolve_for_assessment(
        &self,
        args: &Value,
        ctx: &ToolAssessmentContext,
    ) -> (
        Option<String>,
        Option<String>,
        Option<OverlayRect>,
        bool,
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

        if let (Some(elem_id), Some(snap_id)) = (element_id, snapshot_id)
            && let Ok((snapshot, elem)) = self.snapshot_cache.lookup_fresh_element_for_owner(
                &ctx.turn_id,
                elem_id,
                snap_id,
                self.snapshot_max_age_ms,
                self.snapshot_hard_cap_ms,
            )
        {
            let target_app_id = extract_target_app_id(&snapshot);
            let target_app = format_target_app(&snapshot);
            let elem_label = format_element_label(&elem);
            let target_rect = elem.frame.as_ref().and_then(OverlayRect::from_screen_rect);
            let high_risk = is_high_risk_snapshot_or_element(&snapshot, Some(&elem));
            let external_app = is_external_content_snapshot_or_element(&snapshot, Some(&elem));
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
                external_app,
                summary,
                raw_text,
            );
        }

        // Fail-safe: missing/stale/cross-turn snapshot never falls back to ctx.foreground.
        let verb = if effective_submit {
            "输入并提交"
        } else {
            "输入文本"
        };
        let id_str = element_id.unwrap_or("?");
        let summary = format!("对目标元素 {id_str} {verb}：「{text_preview}」");
        (None, None, None, true, true, summary, raw_text)
    }
}

impl AgentTool for FocusAndTypeTool {
    fn name(&self) -> &str {
        "focus_and_type"
    }

    fn requires_gui_lease(&self) -> bool {
        true
    }

    fn description(&self) -> &str {
        "Focuses a UI input element from the current turn's read_ui snapshot and types Unicode text (optionally clearing first or pressing Return when submit=true). Requires snapshot_id from read_ui and enforces dynamic two-tier approval, password-field blocking, modifier-release waiting, and 400ms human-activity yield."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "element_id": {
                    "type": "string",
                    "description": "Target element_id returned by the current turn's read_ui snapshot (e.g. '#1')."
                },
                "snapshot_id": {
                    "type": "string",
                    "description": "Required snapshot_id returned by read_ui in the current turn."
                },
                "text": {
                    "type": "string",
                    "description": "Non-empty Unicode text to type into the target element (max 4000 chars, no NUL bytes)."
                },
                "clear_first": {
                    "type": "boolean",
                    "description": "Optional: if true, clears existing input text before typing."
                },
                "submit": {
                    "type": "boolean",
                    "description": "If true, presses Return after typing (always requires explicit confirmation)."
                }
            },
            "required": ["snapshot_id", "element_id", "text"]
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
        let (
            target_app_id,
            target_app,
            target_rect,
            high_risk_sink,
            external_content_app,
            summary,
            text_payload,
        ) = self.resolve_for_assessment(args, ctx);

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
            external_content_app,
            approval_binding_hash: Some(binding_hash),
            target_rect,
        }
    }

    fn preflight_before_approval(&self, args: &Value) -> Option<ToolOutput> {
        self.preflight_before_approval_with_ctx(args, &ToolAssessmentContext::default())
    }

    fn preflight_before_approval_with_ctx(
        &self,
        args: &Value,
        ctx: &ToolAssessmentContext,
    ) -> Option<ToolOutput> {
        let snapshot_id = match extract_required_snapshot_id(args) {
            Ok(id) => id,
            Err(out) => return Some(out),
        };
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

        let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element_for_owner(
            &ctx.turn_id,
            element_id,
            &snapshot_id,
            self.snapshot_max_age_ms,
            self.snapshot_hard_cap_ms,
        ) {
            Ok(found) => found,
            Err((status, message)) => {
                return Some(ToolOutput::ok(json!({
                    "ok": false,
                    "status": status,
                    "element_id": element_id,
                    "snapshot_id": snapshot_id,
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
        self.approval_summary_with_ctx(args, &ToolAssessmentContext::default())
    }

    fn approval_summary_with_ctx(&self, args: &Value, ctx: &ToolAssessmentContext) -> String {
        let (_, _, _, _, _, summary, _) = self.resolve_for_assessment(args, ctx);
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

            let snapshot_id = match extract_required_snapshot_id(&args) {
                Ok(id) => id,
                Err(out) => return Ok(out),
            };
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
            let Some(text) = args.get("text").and_then(Value::as_str).map(ToOwned::to_owned)
            else {
                return Ok(ToolOutput::err("missing required string parameter `text`"));
            };
            if let Err(err) = validate_type_text(&text) {
                return Ok(ToolOutput::err(err));
            }
            let clear_first = args
                .get("clear_first")
                .and_then(Value::as_bool)
                .unwrap_or(false);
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

            // Owner-isolated fresh snapshot lookup (60s sliding TTL / 180s hard cap).
            let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element_for_owner(
                &ctx.turn_id,
                &element_id,
                &snapshot_id,
                self.snapshot_max_age_ms,
                self.snapshot_hard_cap_ms,
            ) {
                Ok(found) => found,
                Err((status, message)) => {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": status,
                        "element_id": element_id,
                        "snapshot_id": snapshot_id,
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

            let snap_for_renew = snapshot.clone();
            let elem_frame = elem.frame;
            let is_nav_commit = submit || has_control_or_newline(&text);
            let target = build_ui_action_target(&self.snapshot_cache, &ctx.turn_id, snapshot, elem);
            let executor = Arc::clone(&self.executor);
            let sensitive_policy = Arc::clone(&self.sensitive_policy);
            let timeout = self.timeout;
            let dropped_flag = Arc::new(AtomicBool::new(false));
            let mut drop_guard = CancelOnDrop::new(Arc::clone(&dropped_flag));
            let worker_cancel = ctx.cancel_token.child_token();
            let cancel_for_worker = worker_cancel.clone();
            let dropped_for_worker = Arc::clone(&dropped_flag);
            let opts = UiStepExecOptions {
                force_zero_grace_yield: false,
                clear_first,
            };

            let handle = tokio::task::spawn_blocking(move || {
                let cancel_check = move || {
                    cancel_for_worker.is_cancelled()
                        || dropped_for_worker.load(Ordering::Acquire)
                };
                let outcome = executor.focus_and_type_with_options(
                    &target,
                    &text,
                    submit,
                    opts,
                    &sensitive_policy,
                    Some(&cancel_check),
                )?;
                let obs = if !is_nav_commit {
                    executor.inspect_live_target(&target).ok()
                } else {
                    None
                };
                Ok::<_, UiActionAbort>((outcome, obs))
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
                Ok(Ok(Ok((outcome, obs)))) => {
                    let drift_pt = obs
                        .as_ref()
                        .and_then(|o| compute_live_drift_pt(elem_frame, o).ok().flatten());
                    maybe_renew_snapshot_after_action(
                        &self.snapshot_cache,
                        &ctx.turn_id,
                        &snap_for_renew,
                        obs.as_ref(),
                        is_nav_commit,
                        elem_frame,
                        drift_pt,
                        self.snapshot_max_age_ms,
                        self.snapshot_hard_cap_ms,
                    );
                    Ok(ToolOutput::ok(json!({
                        "ok": true,
                        "method": outcome.method.as_str(),
                        "verified_readback": outcome.verified_readback,
                        "submitted": outcome.submitted,
                        "element_id": outcome.element_id,
                        "app_name": outcome.app_name,
                    })))
                }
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
/// on an element from the current turn's `read_ui` snapshot.
pub struct PressElementTool {
    executor: Arc<dyn UiActionExecutor>,
    snapshot_cache: SharedAxSnapshotCache,
    desktop_policy: SharedDesktopPolicy,
    sensitive_policy: Arc<SensitiveAppPolicy>,
    snapshot_max_age_ms: u64,
    snapshot_hard_cap_ms: u64,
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
            snapshot_hard_cap_ms: DEFAULT_AX_SNAPSHOT_HARD_CAP_MS,
            timeout: DEFAULT_UI_ACTION_TIMEOUT,
        }
    }

    pub fn with_snapshot_max_age_ms(mut self, max_age_ms: u64) -> Self {
        self.snapshot_max_age_ms = max_age_ms;
        self
    }

    pub fn with_snapshot_hard_cap_ms(mut self, hard_cap_ms: u64) -> Self {
        self.snapshot_hard_cap_ms = hard_cap_ms;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }

    #[allow(clippy::type_complexity)]
    fn resolve_for_assessment(
        &self,
        args: &Value,
        ctx: &ToolAssessmentContext,
    ) -> (
        Option<String>,
        Option<String>,
        Option<OverlayRect>,
        bool,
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

        if let (Some(elem_id), Some(snap_id)) = (element_id, snapshot_id)
            && let Ok((snapshot, elem)) = self.snapshot_cache.lookup_fresh_element_for_owner(
                &ctx.turn_id,
                elem_id,
                snap_id,
                self.snapshot_max_age_ms,
                self.snapshot_hard_cap_ms,
            )
        {
            let target_app_id = extract_target_app_id(&snapshot);
            let target_app = format_target_app(&snapshot);
            let elem_label = format_element_label(&elem);
            let target_rect = elem.frame.as_ref().and_then(OverlayRect::from_screen_rect);
            let high_risk = is_high_risk_snapshot_or_element(&snapshot, Some(&elem));
            let external_app = is_external_content_snapshot_or_element(&snapshot, Some(&elem));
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
                external_app,
                is_commit_like,
                summary,
            );
        }

        // Fail-safe: unresolvable target never falls back to ctx.foreground.
        let id_str = element_id.unwrap_or("?");
        let summary = format!("点击目标元素 {id_str}");
        (None, None, None, true, true, true, summary)
    }
}

impl AgentTool for PressElementTool {
    fn name(&self) -> &str {
        "press_element"
    }

    fn requires_gui_lease(&self) -> bool {
        true
    }

    fn description(&self) -> &str {
        "Clicks or presses a UI control from the current turn's read_ui snapshot via semantic AXPress (with safe tagged center-click fallback). Requires snapshot_id from read_ui; commit/destructive buttons always require confirmation."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "element_id": {
                    "type": "string",
                    "description": "Target element_id returned by the current turn's read_ui snapshot (e.g. '#2')."
                },
                "snapshot_id": {
                    "type": "string",
                    "description": "Required snapshot_id returned by read_ui in the current turn."
                },
                "is_commit": {
                    "type": "boolean",
                    "description": "Set true when clicking this control submits, sends, saves, pays, deletes, or commits an external/irreversible action."
                }
            },
            "required": ["snapshot_id", "element_id"]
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
        let (
            target_app_id,
            target_app,
            target_rect,
            high_risk_sink,
            external_content_app,
            is_commit_like,
            summary,
        ) = self.resolve_for_assessment(args, ctx);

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
            external_content_app,
            approval_binding_hash: Some(binding_hash),
            target_rect,
        }
    }

    fn preflight_before_approval(&self, args: &Value) -> Option<ToolOutput> {
        self.preflight_before_approval_with_ctx(args, &ToolAssessmentContext::default())
    }

    fn preflight_before_approval_with_ctx(
        &self,
        args: &Value,
        ctx: &ToolAssessmentContext,
    ) -> Option<ToolOutput> {
        let snapshot_id = match extract_required_snapshot_id(args) {
            Ok(id) => id,
            Err(out) => return Some(out),
        };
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

        if !self.desktop_policy.snapshot().ui_control_enabled {
            return Some(disabled_in_app_settings_output(
                self.executor.permission_status(),
            ));
        }
        if let Some(out) = permission_gate_output(self.executor.permission_status()) {
            return Some(out);
        }

        let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element_for_owner(
            &ctx.turn_id,
            element_id,
            &snapshot_id,
            self.snapshot_max_age_ms,
            self.snapshot_hard_cap_ms,
        ) {
            Ok(found) => found,
            Err((status, message)) => {
                return Some(ToolOutput::ok(json!({
                    "ok": false,
                    "status": status,
                    "element_id": element_id,
                    "snapshot_id": snapshot_id,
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
        self.approval_summary_with_ctx(args, &ToolAssessmentContext::default())
    }

    fn approval_summary_with_ctx(&self, args: &Value, ctx: &ToolAssessmentContext) -> String {
        let (_, _, _, _, _, _, summary) = self.resolve_for_assessment(args, ctx);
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

            let snapshot_id = match extract_required_snapshot_id(&args) {
                Ok(id) => id,
                Err(out) => return Ok(out),
            };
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
            let explicit_commit = args
                .get("is_commit")
                .and_then(Value::as_bool)
                .unwrap_or(false);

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

            let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element_for_owner(
                &ctx.turn_id,
                &element_id,
                &snapshot_id,
                self.snapshot_max_age_ms,
                self.snapshot_hard_cap_ms,
            ) {
                Ok(found) => found,
                Err((status, message)) => {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": status,
                        "element_id": element_id,
                        "snapshot_id": snapshot_id,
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

            let snap_for_renew = snapshot.clone();
            let elem_frame = elem.frame;
            let is_nav_commit = is_navigation_press_element(&elem, explicit_commit);
            let target = build_ui_action_target(&self.snapshot_cache, &ctx.turn_id, snapshot, elem);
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
                let outcome = executor.press_element(
                    &target,
                    &sensitive_policy,
                    Some(&cancel_check),
                )?;
                let obs = if !is_nav_commit {
                    executor.inspect_live_target(&target).ok()
                } else {
                    None
                };
                Ok::<_, UiActionAbort>((outcome, obs))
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
                Ok(Ok(Ok((outcome, obs)))) => {
                    let drift_pt = obs
                        .as_ref()
                        .and_then(|o| compute_live_drift_pt(elem_frame, o).ok().flatten());
                    maybe_renew_snapshot_after_action(
                        &self.snapshot_cache,
                        &ctx.turn_id,
                        &snap_for_renew,
                        obs.as_ref(),
                        is_nav_commit,
                        elem_frame,
                        drift_pt,
                        self.snapshot_max_age_ms,
                        self.snapshot_hard_cap_ms,
                    );
                    Ok(ToolOutput::ok(json!({
                        "ok": true,
                        "method": outcome.method.as_str(),
                        "element_id": outcome.element_id,
                        "app_name": outcome.app_name,
                    })))
                }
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
/// `element_id` is supplied, never leasable, and never renewing snapshot TTL).
pub struct SubmitElementTool {
    executor: Arc<dyn UiActionExecutor>,
    snapshot_cache: SharedAxSnapshotCache,
    desktop_policy: SharedDesktopPolicy,
    sensitive_policy: Arc<SensitiveAppPolicy>,
    snapshot_max_age_ms: u64,
    snapshot_hard_cap_ms: u64,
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
            snapshot_hard_cap_ms: DEFAULT_AX_SNAPSHOT_HARD_CAP_MS,
            timeout: DEFAULT_UI_ACTION_TIMEOUT,
        }
    }

    pub fn with_snapshot_max_age_ms(mut self, max_age_ms: u64) -> Self {
        self.snapshot_max_age_ms = max_age_ms;
        self
    }

    pub fn with_snapshot_hard_cap_ms(mut self, hard_cap_ms: u64) -> Self {
        self.snapshot_hard_cap_ms = hard_cap_ms;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }

    #[allow(clippy::type_complexity)]
    fn resolve_for_assessment(
        &self,
        args: &Value,
        ctx: &ToolAssessmentContext,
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

        if let (Some(elem_id), Some(snap_id)) = (element_id, snapshot_id)
            && let Ok((snapshot, elem)) = self.snapshot_cache.lookup_fresh_element_for_owner(
                &ctx.turn_id,
                elem_id,
                snap_id,
                self.snapshot_max_age_ms,
                self.snapshot_hard_cap_ms,
            )
        {
            let target_app_id = extract_target_app_id(&snapshot);
            let target_app = format_target_app(&snapshot);
            let elem_label = format_element_label(&elem);
            let target_rect = elem.frame.as_ref().and_then(OverlayRect::from_screen_rect);
            let high_risk = is_high_risk_snapshot_or_element(&snapshot, Some(&elem));
            let external_app = is_external_content_snapshot_or_element(&snapshot, Some(&elem));
            let summary = format!(
                "在 {}「{}」的「{}」（pid {} / {} / {}）发送回车提交",
                sanitize_ax_text(&snapshot.app_name, 48),
                sanitize_ax_text(&snapshot.window_title, 48),
                elem_label,
                snapshot.pid,
                elem.element_id,
                snapshot.snapshot_id
            );
            return (
                target_app_id,
                Some(target_app),
                target_rect,
                high_risk,
                external_app,
                summary,
            );
        }

        if element_id.is_none()
            && let Some(snap_id) = snapshot_id
            && let Ok(snapshot) = self.snapshot_cache.lookup_fresh_snapshot_for_owner(
                &ctx.turn_id,
                snap_id,
                self.snapshot_max_age_ms,
                self.snapshot_hard_cap_ms,
            )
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
            let external_app = is_external_content_snapshot_or_element(&snapshot, None);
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
            return (
                target_app_id,
                Some(target_app),
                target_rect,
                high_risk,
                external_app,
                summary,
            );
        }

        // Fail-safe: missing/stale/cross-turn snapshot marks high_risk_sink=true.
        let summary = match element_id {
            Some(id) => format!("无有效前台窗口快照，无法定位目标元素 {id}（需先调用 read_ui）"),
            None => "无有效前台窗口快照（需先调用 read_ui，不会盲发回车）".to_owned(),
        };
        (None, None, None, true, true, summary)
    }
}

impl AgentTool for SubmitElementTool {
    fn name(&self) -> &str {
        "submit_element"
    }

    fn requires_gui_lease(&self) -> bool {
        true
    }

    fn description(&self) -> &str {
        "Explicitly submits the target UI element (or currently focused non-secure control) by sending a Return keystroke. Requires snapshot_id from the current turn's read_ui and always requires explicit user confirmation."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "element_id": {
                    "type": "string",
                    "description": "Optional element_id from the current turn's read_ui snapshot to focus before pressing Return."
                },
                "snapshot_id": {
                    "type": "string",
                    "description": "Required snapshot_id returned by read_ui in the current turn."
                }
            },
            "required": ["snapshot_id"]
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
        let (target_app_id, target_app, target_rect, high_risk_sink, external_content_app, summary) =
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
            external_content_app,
            approval_binding_hash: Some(binding_hash),
            target_rect,
        }
    }

    fn preflight_before_approval(&self, args: &Value) -> Option<ToolOutput> {
        self.preflight_before_approval_with_ctx(args, &ToolAssessmentContext::default())
    }

    fn preflight_before_approval_with_ctx(
        &self,
        args: &Value,
        ctx: &ToolAssessmentContext,
    ) -> Option<ToolOutput> {
        let snapshot_id = match extract_required_snapshot_id(args) {
            Ok(id) => id,
            Err(out) => return Some(out),
        };
        let element_id = args
            .get("element_id")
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
            let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element_for_owner(
                &ctx.turn_id,
                elem_id,
                &snapshot_id,
                self.snapshot_max_age_ms,
                self.snapshot_hard_cap_ms,
            ) {
                Ok(found) => found,
                Err((status, message)) => {
                    return Some(ToolOutput::ok(json!({
                        "ok": false,
                        "status": status,
                        "element_id": elem_id,
                        "snapshot_id": snapshot_id,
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
            let snapshot = match self.snapshot_cache.lookup_fresh_snapshot_for_owner(
                &ctx.turn_id,
                &snapshot_id,
                self.snapshot_max_age_ms,
                self.snapshot_hard_cap_ms,
            ) {
                Ok(snap) => snap,
                Err((status, message)) => {
                    return Some(ToolOutput::ok(json!({
                        "ok": false,
                        "status": status,
                        "snapshot_id": snapshot_id,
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
        self.approval_summary_with_ctx(args, &ToolAssessmentContext::default())
    }

    fn approval_summary_with_ctx(&self, args: &Value, ctx: &ToolAssessmentContext) -> String {
        let (_, _, _, _, _, summary) = self.resolve_for_assessment(args, ctx);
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

            let snapshot_id = match extract_required_snapshot_id(&args) {
                Ok(id) => id,
                Err(out) => return Ok(out),
            };
            let element_id = args
                .get("element_id")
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
                let (snapshot, elem) = match self.snapshot_cache.lookup_fresh_element_for_owner(
                    &ctx.turn_id,
                    elem_id,
                    &snapshot_id,
                    self.snapshot_max_age_ms,
                    self.snapshot_hard_cap_ms,
                ) {
                    Ok(found) => found,
                    Err((status, message)) => {
                        return Ok(ToolOutput::ok(json!({
                            "ok": false,
                            "status": status,
                            "element_id": elem_id,
                            "snapshot_id": snapshot_id,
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
                    &ctx.turn_id,
                    snapshot,
                    elem,
                )))
            } else {
                let snapshot = match self.snapshot_cache.lookup_fresh_snapshot_for_owner(
                    &ctx.turn_id,
                    &snapshot_id,
                    self.snapshot_max_age_ms,
                    self.snapshot_hard_cap_ms,
                ) {
                    Ok(snap) => snap,
                    Err((status, message)) => {
                        return Ok(ToolOutput::ok(json!({
                            "ok": false,
                            "status": status,
                            "snapshot_id": snapshot_id,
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

#[derive(Debug, Clone)]
enum ParsedUiSequenceStep {
    PressElement {
        element_id: String,
        is_commit: bool,
    },
    FocusAndType {
        element_id: String,
        text: String,
        clear_first: bool,
        submit: bool,
    },
    SubmitElement {
        element_id: Option<String>,
    },
}

impl ParsedUiSequenceStep {
    fn action_name(&self) -> &'static str {
        match self {
            Self::PressElement { .. } => "press_element",
            Self::FocusAndType { .. } => "focus_and_type",
            Self::SubmitElement { .. } => "submit_element",
        }
    }

    fn element_id(&self) -> Option<&str> {
        match self {
            Self::PressElement { element_id, .. } | Self::FocusAndType { element_id, .. } => {
                Some(element_id.as_str())
            }
            Self::SubmitElement { element_id } => element_id.as_deref(),
        }
    }

    fn is_l2(&self, elem: Option<&AxElementSnapshot>) -> bool {
        match self {
            Self::SubmitElement { .. } => true,
            Self::FocusAndType { submit, text, .. } => *submit || has_control_or_newline(text),
            Self::PressElement { is_commit, .. } => {
                *is_commit || elem.is_none_or(is_commit_or_destructive_element)
            }
        }
    }

    fn is_navigation_or_l2(&self, elem: Option<&AxElementSnapshot>) -> bool {
        match self {
            Self::SubmitElement { .. } => true,
            Self::FocusAndType { submit, text, .. } => *submit || has_control_or_newline(text),
            Self::PressElement { is_commit, .. } => {
                elem.is_none_or(|e| is_navigation_press_element(e, *is_commit))
            }
        }
    }

    fn short_step_label(&self, elem: Option<&AxElementSnapshot>) -> String {
        match self {
            Self::PressElement { element_id, .. } => {
                let lbl = elem
                    .map(format_element_label)
                    .unwrap_or_else(|| element_id.clone());
                format!("点击「{lbl}」")
            }
            Self::FocusAndType {
                element_id,
                text,
                submit,
                ..
            } => {
                let lbl = elem
                    .map(format_element_label)
                    .unwrap_or_else(|| element_id.clone());
                let preview = sanitize_ax_text(text, 24);
                let verb = if *submit || has_control_or_newline(text) {
                    "输入并提交"
                } else {
                    "输入"
                };
                format!("{verb}「{preview}」→「{lbl}」")
            }
            Self::SubmitElement { element_id } => match (element_id, elem) {
                (_, Some(e)) => format!("提交「{}」", format_element_label(e)),
                (Some(id), None) => format!("提交 {id}"),
                (None, None) => "回车提交".to_owned(),
            },
        }
    }

    fn canonical_binding_value(&self, elem: Option<&AxElementSnapshot>) -> Value {
        let elem_meta = elem.map(|e| {
            json!({
                "element_id": e.element_id,
                "role": e.role,
                "label": e.label,
                "in_web_area": e.in_web_area,
                "frame": e.frame,
            })
        });
        match self {
            Self::PressElement {
                element_id,
                is_commit,
            } => json!({
                "action": "press_element",
                "element_id": element_id,
                "is_commit": is_commit,
                "element": elem_meta,
            }),
            Self::FocusAndType {
                element_id,
                text,
                clear_first,
                submit,
            } => json!({
                "action": "focus_and_type",
                "element_id": element_id,
                "text": text,
                "clear_first": clear_first,
                "submit": submit,
                "element": elem_meta,
            }),
            Self::SubmitElement { element_id } => json!({
                "action": "submit_element",
                "element_id": element_id,
                "element": elem_meta,
            }),
        }
    }
}

fn parse_ui_sequence_args(args: &Value) -> Result<(String, Vec<ParsedUiSequenceStep>), ToolOutput> {
    let snapshot_id = extract_required_snapshot_id(args)?;
    let Some(raw_steps) = args.get("steps").and_then(Value::as_array) else {
        return Err(ToolOutput::ok(json!({
            "ok": false,
            "status": "invalid_steps",
            "message": "Required parameter `steps` must be a non-empty array of 1..=8 UI steps."
        })));
    };
    if raw_steps.len() < MIN_UI_SEQUENCE_STEPS || raw_steps.len() > MAX_UI_SEQUENCE_STEPS {
        return Err(ToolOutput::ok(json!({
            "ok": false,
            "status": "invalid_steps",
            "step_count": raw_steps.len(),
            "min_steps": MIN_UI_SEQUENCE_STEPS,
            "max_steps": MAX_UI_SEQUENCE_STEPS,
            "message": format!(
                "`steps` length ({}) must be within {MIN_UI_SEQUENCE_STEPS}..={MAX_UI_SEQUENCE_STEPS}.",
                raw_steps.len()
            )
        })));
    }

    let mut steps = Vec::with_capacity(raw_steps.len());
    for (idx, item) in raw_steps.iter().enumerate() {
        let Some(action) = item.get("action").and_then(Value::as_str).map(str::trim) else {
            return Err(ToolOutput::ok(json!({
                "ok": false,
                "status": "invalid_step",
                "step_index": idx,
                "message": format!("Step {idx} is missing required string field `action`.")
            })));
        };
        match action {
            "press_element" => {
                let Some(element_id) = item
                    .get("element_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                else {
                    return Err(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "invalid_step",
                        "step_index": idx,
                        "message": format!("Step {idx} (`press_element`) requires non-empty `element_id`.")
                    })));
                };
                let is_commit = item
                    .get("is_commit")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                steps.push(ParsedUiSequenceStep::PressElement {
                    element_id,
                    is_commit,
                });
            }
            "focus_and_type" => {
                let Some(element_id) = item
                    .get("element_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                else {
                    return Err(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "invalid_step",
                        "step_index": idx,
                        "message": format!("Step {idx} (`focus_and_type`) requires non-empty `element_id`.")
                    })));
                };
                let Some(text) = item.get("text").and_then(Value::as_str).map(ToOwned::to_owned)
                else {
                    return Err(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "invalid_step",
                        "step_index": idx,
                        "message": format!("Step {idx} (`focus_and_type`) requires string `text`.")
                    })));
                };
                if let Err(err) = validate_type_text(&text) {
                    return Err(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "invalid_step",
                        "step_index": idx,
                        "message": format!("Step {idx} invalid `text`: {err}")
                    })));
                }
                let clear_first = item
                    .get("clear_first")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let submit = item.get("submit").and_then(Value::as_bool).unwrap_or(false);
                steps.push(ParsedUiSequenceStep::FocusAndType {
                    element_id,
                    text,
                    clear_first,
                    submit,
                });
            }
            "submit_element" => {
                let element_id = item
                    .get("element_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                steps.push(ParsedUiSequenceStep::SubmitElement { element_id });
            }
            other => {
                return Err(ToolOutput::ok(json!({
                    "ok": false,
                    "status": "invalid_step",
                    "step_index": idx,
                    "message": format!(
                        "Step {idx} has unsupported action `{other}`; expected `press_element`, `focus_and_type`, or `submit_element`."
                    )
                })));
            }
        }
    }

    Ok((snapshot_id, steps))
}

/// Controlled UI tool #4: safe multi-step UI sequence expander (`run_ui_sequence`) that
/// executes `1..=8` ordered steps on a single owner-isolated `read_ui` snapshot in one LLM hop.
///
/// Security invariants:
/// - Consumes `ui_action_weight = steps.len()` against `DEFAULT_MAX_UI_ACTIONS_PER_TURN` (`16`);
/// - At most 1 L2/submit/destructive/newline step per sequence, strictly required to be the LAST step;
/// - Lossless SHA-256 `approval_binding_hash` covers `snapshot_id` and all `1..=N` normalized steps;
/// - Single-box `target_rect` highlights the highest-risk step (or step 1 on tie);
/// - Step 1 inherits bounded post-approval quiet-settle; steps `2..=N` enforce strict zero-grace
///   `400ms` physical HID human-activity yield + per-step `pid`/`window_title`/`<= 80pt` drift
///   re-verification, aborting immediately without blind retries on any human touch or drift.
pub struct RunUiSequenceTool {
    executor: Arc<dyn UiActionExecutor>,
    ax_reader: Option<Arc<dyn AxReaderExecutor>>,
    snapshot_cache: SharedAxSnapshotCache,
    desktop_policy: SharedDesktopPolicy,
    sensitive_policy: Arc<SensitiveAppPolicy>,
    snapshot_max_age_ms: u64,
    snapshot_hard_cap_ms: u64,
    step_timeout: Duration,
    post_action_readback_timeout: Duration,
}

impl RunUiSequenceTool {
    pub fn new(
        executor: Arc<dyn UiActionExecutor>,
        snapshot_cache: SharedAxSnapshotCache,
        desktop_policy: SharedDesktopPolicy,
        sensitive_policy: Arc<SensitiveAppPolicy>,
    ) -> Self {
        Self {
            executor,
            ax_reader: None,
            snapshot_cache,
            desktop_policy,
            sensitive_policy,
            snapshot_max_age_ms: DEFAULT_AX_SNAPSHOT_MAX_AGE_MS,
            snapshot_hard_cap_ms: DEFAULT_AX_SNAPSHOT_HARD_CAP_MS,
            step_timeout: DEFAULT_UI_ACTION_TIMEOUT,
            post_action_readback_timeout: POST_ACTION_READBACK_ASYNC_TIMEOUT,
        }
    }

    /// Attaches an optional read-only [`AxReaderExecutor`] used for bounded post-action display
    /// readback (`post_action_display`) once a sequence completes cleanly.
    pub fn with_ax_reader(mut self, ax_reader: Arc<dyn AxReaderExecutor>) -> Self {
        self.ax_reader = Some(ax_reader);
        self
    }

    pub fn with_snapshot_max_age_ms(mut self, max_age_ms: u64) -> Self {
        self.snapshot_max_age_ms = max_age_ms;
        self
    }

    pub fn with_snapshot_hard_cap_ms(mut self, hard_cap_ms: u64) -> Self {
        self.snapshot_hard_cap_ms = hard_cap_ms;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.step_timeout = timeout.max(Duration::from_millis(1));
        self
    }

    pub fn with_post_action_readback_timeout(mut self, timeout: Duration) -> Self {
        self.post_action_readback_timeout = timeout.max(Duration::from_millis(1));
        self
    }

    /// Best-effort, bounded, read-only display readback executed ONLY after all steps in
    /// `run_ui_sequence` have already succeeded. Any error, timeout, cancellation, PID drift,
    /// missing permission, disabled `ax_read_enabled`, or sensitive-app match silently returns
    /// `None` so the already-completed sequence still reports `ok: true`.
    async fn try_post_action_display_readback(
        &self,
        expected_snapshot: &AxWindowSnapshot,
        ctx: &ToolContext,
    ) -> Option<Vec<String>> {
        let cancel_token = &ctx.cancel_token;
        let ax_reader = self.ax_reader.as_ref()?.clone();
        if cancel_token.is_cancelled() {
            return None;
        }
        if !self.desktop_policy.snapshot().ax_read_enabled {
            return None;
        }
        if ax_reader.permission_status() != AxPermissionStatus::Granted {
            return None;
        }
        if expected_snapshot.pid <= 0 || expected_snapshot.pid == std::process::id() as i32 {
            return None;
        }
        let expected_fg = ForegroundAppInfo {
            pid: Some(expected_snapshot.pid),
            app_name: Some(expected_snapshot.app_name.clone()),
            bundle_id: expected_snapshot.bundle_id.clone(),
            window_title: Some(expected_snapshot.window_title.clone()),
        };
        if self.sensitive_policy.check(&expected_fg).is_some() {
            return None;
        }

        let expected_pid = expected_snapshot.pid;
        let sensitive_policy = Arc::clone(&self.sensitive_policy);
        let readback_timeout = self.post_action_readback_timeout;
        let dropped_flag = Arc::new(AtomicBool::new(false));
        let mut drop_guard = CancelOnDrop::new(Arc::clone(&dropped_flag));
        let worker_cancel = cancel_token.child_token();
        let cancel_for_worker = worker_cancel.clone();
        let dropped_for_worker = Arc::clone(&dropped_flag);

        let handle = tokio::task::spawn_blocking(move || {
            let cancel_check = move || {
                cancel_for_worker.is_cancelled() || dropped_for_worker.load(Ordering::Acquire)
            };
            if cancel_check() {
                return None;
            }
            let budget = AxReadBudget {
                max_duration: POST_ACTION_READBACK_MAX_DURATION,
                messaging_timeout_secs: POST_ACTION_READBACK_MESSAGING_TIMEOUT_SECS,
                max_depth: POST_ACTION_READBACK_MAX_DEPTH,
                max_nodes: POST_ACTION_READBACK_MAX_NODES,
            };
            let live_snap = ax_reader
                .read_frontmost_window_tree(&budget, Some(&cancel_check))
                .ok()?;

            // Immediately release any temporary macOS CF handles retained for this readback so
            // it never accumulates or disturbs the turn's active snapshot cache.
            #[cfg(target_os = "macos")]
            let _ = ax_reader.take_snapshot_handles(&live_snap.snapshot_id);

            if cancel_check() {
                return None;
            }
            // Guardrail: ignore readback if focus drifted to a different process/window.
            if live_snap.pid != expected_pid
                || live_snap.pid <= 0
                || live_snap.pid == std::process::id() as i32
            {
                return None;
            }
            let live_fg = ForegroundAppInfo {
                pid: Some(live_snap.pid),
                app_name: Some(live_snap.app_name.clone()),
                bundle_id: live_snap.bundle_id.clone(),
                window_title: Some(live_snap.window_title.clone()),
            };
            if sensitive_policy.check(&live_fg).is_some() {
                return None;
            }

            let values = extract_post_action_display_values(&live_snap);
            (!values.is_empty()).then_some(values)
        });

        let outcome = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {
                worker_cancel.cancel();
                dropped_flag.store(true, Ordering::Release);
                return None;
            }
            res = tokio::time::timeout(readback_timeout, handle) => {
                drop_guard.disarm();
                res
            }
        };

        match outcome {
            Ok(Ok(values)) => values,
            Ok(Err(_)) => None,
            Err(_) => {
                worker_cancel.cancel();
                dropped_flag.store(true, Ordering::Release);
                None
            }
        }
    }

    fn resolve_steps_for_snapshot(
        &self,
        owner_task_id: &str,
        snapshot_id: &str,
        steps: &[ParsedUiSequenceStep],
    ) -> Result<(AxWindowSnapshot, Vec<Option<AxElementSnapshot>>), ToolOutput> {
        let snapshot = match self.snapshot_cache.lookup_fresh_snapshot_for_owner(
            owner_task_id,
            snapshot_id,
            self.snapshot_max_age_ms,
            self.snapshot_hard_cap_ms,
        ) {
            Ok(snap) => snap,
            Err((status, message)) => {
                return Err(ToolOutput::ok(json!({
                    "ok": false,
                    "status": status,
                    "snapshot_id": snapshot_id,
                    "message": message,
                })));
            }
        };

        if snapshot.pid <= 0 || snapshot.pid == std::process::id() as i32 {
            return Err(ToolOutput::ok(json!({
                "ok": false,
                "status": "self_process_blocked",
                "snapshot_id": snapshot.snapshot_id,
                "message": "Refusing run_ui_sequence targeting Furifuri's own process.",
            })));
        }

        let snap_fg = ForegroundAppInfo {
            pid: Some(snapshot.pid),
            app_name: Some(snapshot.app_name.clone()),
            bundle_id: snapshot.bundle_id.clone(),
            window_title: Some(snapshot.window_title.clone()),
        };
        if let Some(blocked) = self.sensitive_policy.check(&snap_fg) {
            return Err(sensitive_app_blocked_json(&blocked));
        }

        let mut resolved_elems = Vec::with_capacity(steps.len());
        let last_idx = steps.len().saturating_sub(1);
        for (idx, step) in steps.iter().enumerate() {
            let elem = if let Some(elem_id) = step.element_id() {
                let Some(found) = snapshot
                    .elements
                    .iter()
                    .find(|e| e.element_id == elem_id)
                    .cloned()
                else {
                    return Err(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "element_not_found",
                        "step_index": idx,
                        "element_id": elem_id,
                        "snapshot_id": snapshot.snapshot_id,
                        "message": format!(
                            "Step {idx} element `{elem_id}` was not found in snapshot `{}`.",
                            snapshot.snapshot_id
                        ),
                    })));
                };
                if found.is_secure || is_secure_ax_role(&found.role, found.subrole.as_deref()) {
                    return Err(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "secure_field_blocked",
                        "step_index": idx,
                        "element_id": found.element_id,
                        "message": format!(
                            "Refusing run_ui_sequence step {idx} on password/secure field (AXSecureTextField)."
                        ),
                    })));
                }
                Some(found)
            } else {
                None
            };

            // Hard guardrail: at most 1 L2/submit/destructive/newline step, strictly at steps.last().
            if idx < last_idx && step.is_l2(elem.as_ref()) {
                return Err(ToolOutput::ok(json!({
                    "ok": false,
                    "status": "l2_step_must_be_last",
                    "step_index": idx,
                    "action": step.action_name(),
                    "message": format!(
                        "步骤 {}（{}）属于提交/破坏性或含换行控制符的高风险动作，只能作为序列的最后一步（且单次序列最多包含 1 个高风险步骤）；请拆分序列后重试。",
                        idx + 1,
                        step.short_step_label(elem.as_ref())
                    ),
                })));
            }

            resolved_elems.push(elem);
        }

        Ok((snapshot, resolved_elems))
    }

    fn build_assessment(&self, args: &Value, ctx: &ToolAssessmentContext) -> ActionRiskAssessment {
        let Ok((snapshot_id, steps)) = parse_ui_sequence_args(args) else {
            let summary = "执行多步界面操作（参数无效，不会执行）".to_owned();
            return ActionRiskAssessment {
                risk: ActionRisk {
                    reversibility: ActionReversibility::Irreversible,
                    egress: ActionEgress::External,
                    scope: ActionScope::App,
                },
                phase: ActionPhase::Commit,
                target_app_id: None,
                target_app: None,
                target_summary: Some(summary.clone()),
                text_payload: None,
                high_risk_sink: true,
                external_content_app: true,
                approval_binding_hash: Some(compute_approval_binding_hash(
                    self.name(),
                    None,
                    Some(&summary),
                    None,
                )),
                target_rect: None,
            };
        };

        let Ok((snapshot, resolved_elems)) =
            self.resolve_steps_for_snapshot(&ctx.turn_id, &snapshot_id, &steps)
        else {
            let summary = format!("执行共 {} 步界面操作（快照不可用，需先调用 read_ui）", steps.len());
            return ActionRiskAssessment {
                risk: ActionRisk {
                    reversibility: ActionReversibility::Irreversible,
                    egress: ActionEgress::External,
                    scope: ActionScope::App,
                },
                phase: ActionPhase::Commit,
                target_app_id: None,
                target_app: None,
                target_summary: Some(summary.clone()),
                text_payload: None,
                high_risk_sink: true,
                external_content_app: true,
                approval_binding_hash: Some(compute_approval_binding_hash(
                    self.name(),
                    None,
                    Some(&summary),
                    None,
                )),
                target_rect: None,
            };
        };

        let target_app_id = extract_target_app_id(&snapshot);
        let target_app = format_target_app(&snapshot);

        let mut any_high_risk_sink = is_high_risk_snapshot_or_element(&snapshot, None);
        let mut any_external_content_app = is_external_content_snapshot_or_element(&snapshot, None);
        let mut has_l2 = false;
        let mut all_stage_type = true;
        let mut typed_texts: Vec<&str> = Vec::new();

        // Track highest-risk step for single-box Overlay highlight (tie -> step 0).
        let mut best_rect_priority: u8 = 0;
        let mut best_rect: Option<OverlayRect> = None;

        let mut step_labels: Vec<String> = Vec::with_capacity(steps.len());
        let mut binding_steps: Vec<Value> = Vec::with_capacity(steps.len());

        for (step, elem) in steps.iter().zip(resolved_elems.iter()) {
            let step_high_risk = is_high_risk_snapshot_or_element(&snapshot, elem.as_ref());
            let step_external = is_external_content_snapshot_or_element(&snapshot, elem.as_ref());
            let step_l2 = step.is_l2(elem.as_ref());

            any_high_risk_sink |= step_high_risk;
            any_external_content_app |= step_external;
            has_l2 |= step_l2;

            match step {
                ParsedUiSequenceStep::FocusAndType { text, .. } => {
                    typed_texts.push(text.as_str());
                    if step_l2 {
                        all_stage_type = false;
                    }
                }
                ParsedUiSequenceStep::PressElement { .. }
                | ParsedUiSequenceStep::SubmitElement { .. } => {
                    all_stage_type = false;
                }
            }

            let step_rect = elem
                .as_ref()
                .and_then(|e| e.frame.as_ref())
                .and_then(OverlayRect::from_screen_rect);
            let priority = if step_l2 {
                3
            } else if step_high_risk {
                2
            } else {
                1
            };
            if let Some(rect) = step_rect
                && priority > best_rect_priority
            {
                best_rect_priority = priority;
                best_rect = Some(rect);
            }

            step_labels.push(step.short_step_label(elem.as_ref()));
            binding_steps.push(step.canonical_binding_value(elem.as_ref()));
        }

        if best_rect.is_none() {
            best_rect = snapshot
                .window_frame
                .as_ref()
                .and_then(OverlayRect::from_screen_rect);
        }

        let phase = if all_stage_type && !has_l2 {
            ActionPhase::Stage
        } else {
            ActionPhase::Commit
        };
        let risk = if has_l2 {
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

        let text_payload = match typed_texts.len() {
            0 => None,
            1 => Some(typed_texts[0].to_owned()),
            _ => Some(typed_texts.join(" | ")),
        };

        let chain_preview = if step_labels.len() <= 4 {
            step_labels.join(" → ")
        } else {
            format!(
                "{} → {} → … → {}",
                step_labels[0],
                step_labels[1],
                step_labels[step_labels.len() - 1]
            )
        };
        let summary = format!(
            "共 {} 步 · {}：{}",
            steps.len(),
            sanitize_ax_text(&snapshot.app_name, 40),
            sanitize_ax_text(&chain_preview, 120)
        );

        // Lossless SHA-256 binding payload covering snapshot_id + window identity + ALL 1..=N steps.
        let binding_payload = json!({
            "snapshot_id": snapshot.snapshot_id,
            "pid": snapshot.pid,
            "window_title": snapshot.window_title,
            "target_app": target_app,
            "steps": binding_steps,
        })
        .to_string();
        let binding_hash = compute_approval_binding_hash(
            self.name(),
            Some(target_app.as_str()),
            Some(binding_payload.as_str()),
            text_payload.as_deref(),
        );

        ActionRiskAssessment {
            risk,
            phase,
            target_app_id,
            target_app: Some(target_app),
            target_summary: Some(summary),
            text_payload,
            high_risk_sink: any_high_risk_sink,
            external_content_app: any_external_content_app,
            approval_binding_hash: Some(binding_hash),
            target_rect: best_rect,
        }
    }
}

impl AgentTool for RunUiSequenceTool {
    fn name(&self) -> &str {
        "run_ui_sequence"
    }

    fn requires_gui_lease(&self) -> bool {
        true
    }

    fn description(&self) -> &str {
        "Executes an ordered sequence of 1..=8 UI steps (press_element, focus_and_type, submit_element) on a single current-turn read_ui snapshot in one round-trip. At most one submit/destructive L2 step is allowed and MUST be the last step. Enforces per-step drift, focus, sensitive-app, and zero-grace 400ms human-activity yield on steps 2..=N."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "snapshot_id": {
                    "type": "string",
                    "description": "Required snapshot_id returned by read_ui in the current turn."
                },
                "steps": {
                    "type": "array",
                    "minItems": MIN_UI_SEQUENCE_STEPS,
                    "maxItems": MAX_UI_SEQUENCE_STEPS,
                    "description": "Ordered list of 1..=8 UI steps on the same window snapshot. Any L2 submit/destructive step MUST be the last step.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "action": {
                                "type": "string",
                                "enum": ["press_element", "focus_and_type", "submit_element"]
                            },
                            "element_id": {
                                "type": "string",
                                "description": "Target element_id from snapshot (required for press_element and focus_and_type; optional for submit_element)."
                            },
                            "text": {
                                "type": "string",
                                "description": "Non-empty Unicode text for focus_and_type."
                            },
                            "clear_first": {
                                "type": "boolean",
                                "description": "Optional: clear existing field content before typing in focus_and_type."
                            },
                            "submit": {
                                "type": "boolean",
                                "description": "Optional: press Return after typing in focus_and_type (L2; last step only)."
                            },
                            "is_commit": {
                                "type": "boolean",
                                "description": "Optional: mark press_element as commit/destructive (L2; last step only)."
                            }
                        },
                        "required": ["action"]
                    }
                }
            },
            "required": ["snapshot_id", "steps"]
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

    fn ui_action_weight(&self, args: &Value) -> usize {
        args.get("steps")
            .and_then(Value::as_array)
            .map(|a| a.len().clamp(MIN_UI_SEQUENCE_STEPS, MAX_UI_SEQUENCE_STEPS))
            .unwrap_or(1)
    }

    fn staged_text_write_count(
        &self,
        args: &Value,
        _assessment: &ActionRiskAssessment,
        _user_utterance: &str,
    ) -> usize {
        let Ok((_, steps)) = parse_ui_sequence_args(args) else {
            return 0;
        };
        steps
            .iter()
            .filter(|step| {
                matches!(
                    step,
                    ParsedUiSequenceStep::FocusAndType { text, .. } if !text.is_empty()
                )
            })
            .count()
    }

    fn assess_call(&self, args: &Value, ctx: &ToolAssessmentContext) -> ActionRiskAssessment {
        self.build_assessment(args, ctx)
    }

    fn preflight_before_approval(&self, args: &Value) -> Option<ToolOutput> {
        self.preflight_before_approval_with_ctx(args, &ToolAssessmentContext::default())
    }

    fn preflight_before_approval_with_ctx(
        &self,
        args: &Value,
        ctx: &ToolAssessmentContext,
    ) -> Option<ToolOutput> {
        let (snapshot_id, steps) = match parse_ui_sequence_args(args) {
            Ok(parsed) => parsed,
            Err(out) => return Some(out),
        };

        if !self.desktop_policy.snapshot().ui_control_enabled {
            return Some(disabled_in_app_settings_output(
                self.executor.permission_status(),
            ));
        }
        if let Some(out) = permission_gate_output(self.executor.permission_status()) {
            return Some(out);
        }

        if let Err(out) = self.resolve_steps_for_snapshot(&ctx.turn_id, &snapshot_id, &steps) {
            return Some(out);
        }

        None
    }

    fn approval_summary(&self, args: &Value) -> String {
        self.approval_summary_with_ctx(args, &ToolAssessmentContext::default())
    }

    fn approval_summary_with_ctx(&self, args: &Value, ctx: &ToolAssessmentContext) -> String {
        self.build_assessment(args, ctx)
            .target_summary
            .unwrap_or_else(|| "执行多步界面操作序列".to_owned())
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

            let (snapshot_id, steps) = match parse_ui_sequence_args(&args) {
                Ok(parsed) => parsed,
                Err(out) => return Ok(out),
            };

            let total_steps = steps.len();
            let mut completed_steps: Vec<Value> = Vec::with_capacity(total_steps);
            let mut last_app_name = String::new();
            let mut last_snapshot: Option<AxWindowSnapshot> = None;

            for (step_idx, step) in steps.iter().enumerate() {
                if ctx.cancel_token.is_cancelled() {
                    return Err(AgentError::Cancelled);
                }

                // Re-run Gate 1 (settings) & Gate 2 (permission) before every step.
                if !self.desktop_policy.snapshot().ui_control_enabled {
                    let out = disabled_in_app_settings_output(self.executor.permission_status());
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": "disabled_in_app_settings",
                        "snapshot_id": snapshot_id,
                        "total_steps": total_steps,
                        "completed_steps": completed_steps,
                        "failed_step_index": step_idx,
                        "error": out.response["message"],
                    })));
                }
                if let Some(perm_out) = permission_gate_output(self.executor.permission_status()) {
                    return Ok(ToolOutput::ok(json!({
                        "ok": false,
                        "status": perm_out.response["status"],
                        "snapshot_id": snapshot_id,
                        "total_steps": total_steps,
                        "completed_steps": completed_steps,
                        "failed_step_index": step_idx,
                        "error": perm_out.response["message"],
                    })));
                }

                // Re-run owner-isolated snapshot resolution, freshness/180s hard cap,
                // self PID, SensitiveAppPolicy, AXSecureTextField, and L2-last guardrails.
                let (snapshot, resolved_elems) = match self.resolve_steps_for_snapshot(
                    &ctx.turn_id,
                    &snapshot_id,
                    &steps,
                ) {
                    Ok(pair) => pair,
                    Err(err_out) => {
                        return Ok(ToolOutput::ok(json!({
                            "ok": false,
                            "status": err_out.response.get("status").cloned().unwrap_or_else(|| json!("preflight_failed")),
                            "snapshot_id": snapshot_id,
                            "total_steps": total_steps,
                            "completed_steps": completed_steps,
                            "failed_step_index": step_idx,
                            "error": err_out.response.get("message").cloned().unwrap_or_else(|| json!("Preflight re-check failed before step execution.")),
                        })));
                    }
                };
                last_app_name = snapshot.app_name.clone();
                last_snapshot = Some(snapshot.clone());
                let elem = resolved_elems[step_idx].clone();
                let is_nav_or_l2 = step.is_navigation_or_l2(elem.as_ref());
                let elem_frame = elem.as_ref().and_then(|e| e.frame);
                let snap_for_renew = snapshot.clone();
                let snap_pid = snapshot.pid;
                let snap_title = snapshot.window_title.clone();

                // Step 0 inherits bounded post-approval quiet-settle; steps 1..N force strict
                // zero-grace 400ms physical HID human-activity yield!
                let force_zero_grace_yield = step_idx > 0;
                let step_cloned = step.clone();
                let target_for_worker = elem.map(|e| {
                    build_ui_action_target(&self.snapshot_cache, &ctx.turn_id, snapshot.clone(), e)
                });
                let executor = Arc::clone(&self.executor);
                let sensitive_policy = Arc::clone(&self.sensitive_policy);
                let timeout = self.step_timeout;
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
                    if cancel_check() {
                        return Err(UiActionAbort::Cancelled);
                    }

                    // Pre-step live window & coordinate drift verification (`<= 80pt`).
                    let live_obs = match target_for_worker.as_ref() {
                        Some(t) => executor.inspect_live_target(t)?,
                        None => executor.inspect_live_window(snap_pid)?,
                    };
                    // On step 2..=N, if the user or OS switched focus away from target pid, abort!
                    if step_idx > 0
                        && let Some(front_pid) = live_obs.frontmost_pid
                        && front_pid != snap_pid
                    {
                        return Err(UiActionAbort::TargetDrifted(format!(
                            "Window focus moved from pid {snap_pid} to pid {front_pid} before step {}; aborting sequence without retry.",
                            step_idx + 1
                        )));
                    }
                    match live_obs.window_title.as_deref() {
                        Some(live_title) if live_title != snap_title.as_str() => {
                            return Err(UiActionAbort::TargetDrifted(format!(
                                "Target window title changed from `{snap_title}` to `{live_title}` before step {}; aborting sequence without retry.",
                                step_idx + 1
                            )));
                        }
                        None if !snap_title.is_empty() => {
                            return Err(UiActionAbort::TargetDrifted(format!(
                                "Target window title became unreadable (expected `{snap_title}`) before step {}; aborting sequence without retry.",
                                step_idx + 1
                            )));
                        }
                        _ => {}
                    }
                    let drift_pt = compute_live_drift_pt(elem_frame, &live_obs)?;

                    let step_result = match step_cloned {
                        ParsedUiSequenceStep::PressElement { .. } => {
                            let target = target_for_worker.as_ref().ok_or_else(|| {
                                UiActionAbort::ExecutionFailed("missing press target".to_owned())
                            })?;
                            let opts = UiStepExecOptions {
                                force_zero_grace_yield,
                                clear_first: false,
                            };
                            let out = executor.press_element_with_options(
                                target,
                                opts,
                                &sensitive_policy,
                                Some(&cancel_check),
                            )?;
                            json!({
                                "step_index": step_idx,
                                "action": "press_element",
                                "element_id": out.element_id,
                                "method": out.method.as_str(),
                            })
                        }
                        ParsedUiSequenceStep::FocusAndType {
                            text,
                            clear_first,
                            submit,
                            ..
                        } => {
                            let target = target_for_worker.as_ref().ok_or_else(|| {
                                UiActionAbort::ExecutionFailed("missing type target".to_owned())
                            })?;
                            let opts = UiStepExecOptions {
                                force_zero_grace_yield,
                                clear_first,
                            };
                            let out = executor.focus_and_type_with_options(
                                target,
                                &text,
                                submit,
                                opts,
                                &sensitive_policy,
                                Some(&cancel_check),
                            )?;
                            json!({
                                "step_index": step_idx,
                                "action": "focus_and_type",
                                "element_id": out.element_id,
                                "method": out.method.as_str(),
                                "verified_readback": out.verified_readback,
                                "submitted": out.submitted,
                            })
                        }
                        ParsedUiSequenceStep::SubmitElement { .. } => {
                            let submit_target = match target_for_worker {
                                Some(t) => SubmitTarget::Element(Box::new(t)),
                                None => SubmitTarget::Window {
                                    snapshot_id: snapshot.snapshot_id.clone(),
                                    pid: snapshot.pid,
                                    app_name: snapshot.app_name.clone(),
                                    bundle_id: snapshot.bundle_id.clone(),
                                    window_title: snapshot.window_title.clone(),
                                },
                            };
                            let opts = UiStepExecOptions {
                                force_zero_grace_yield,
                                clear_first: false,
                            };
                            let out = executor.submit_element_with_options(
                                &submit_target,
                                opts,
                                &sensitive_policy,
                                Some(&cancel_check),
                            )?;
                            json!({
                                "step_index": step_idx,
                                "action": "submit_element",
                                "element_id": out.element_id,
                                "method": out.method,
                                "submitted": out.submitted,
                            })
                        }
                    };

                    Ok::<_, UiActionAbort>((step_result, live_obs, drift_pt))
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
                    Ok(Ok(Ok((step_json, live_obs, drift_pt)))) => {
                        completed_steps.push(step_json);
                        maybe_renew_snapshot_after_action(
                            &self.snapshot_cache,
                            &ctx.turn_id,
                            &snap_for_renew,
                            Some(&live_obs),
                            is_nav_or_l2,
                            elem_frame,
                            drift_pt,
                            self.snapshot_max_age_ms,
                            self.snapshot_hard_cap_ms,
                        );
                    }
                    Ok(Ok(Err(UiActionAbort::Cancelled))) => {
                        return Err(AgentError::Cancelled);
                    }
                    Ok(Ok(Err(abort))) => {
                        let (status, error_msg) = abort_status_and_message(&abort);
                        return Ok(ToolOutput::ok(json!({
                            "ok": false,
                            "status": status,
                            "snapshot_id": snapshot_id,
                            "total_steps": total_steps,
                            "completed_steps": completed_steps,
                            "failed_step_index": step_idx,
                            "error": error_msg,
                        })));
                    }
                    Ok(Err(join_err)) => {
                        return Ok(ToolOutput::ok(json!({
                            "ok": false,
                            "status": "execution_failed",
                            "snapshot_id": snapshot_id,
                            "total_steps": total_steps,
                            "completed_steps": completed_steps,
                            "failed_step_index": step_idx,
                            "error": format!("run_ui_sequence worker task failed: {join_err}"),
                        })));
                    }
                    Err(_) => {
                        worker_cancel.cancel();
                        dropped_flag.store(true, Ordering::Release);
                        return Ok(ToolOutput::ok(json!({
                            "ok": false,
                            "status": "timed_out",
                            "snapshot_id": snapshot_id,
                            "total_steps": total_steps,
                            "completed_steps": completed_steps,
                            "failed_step_index": step_idx,
                            "error": format!(
                                "run_ui_sequence step {} timed out after {}ms",
                                step_idx + 1,
                                timeout.as_millis()
                            ),
                        })));
                    }
                }
            }

            let mut payload = json!({
                "ok": true,
                "status": "completed",
                "snapshot_id": snapshot_id,
                "app_name": last_app_name,
                "total_steps": total_steps,
                "completed_steps": completed_steps,
            });
            if let Some(ref expected_snap) = last_snapshot
                && let Some(display_values) = self
                    .try_post_action_display_readback(expected_snap, &ctx)
                    .await
                && let Some(obj) = payload.as_object_mut()
            {
                obj.insert("post_action_display".to_owned(), json!(display_values));
            }
            Ok(ToolOutput::ok(payload))
        })
    }
}

/// Registers all 4 controlled semantic UI action tools (`focus_and_type`, `press_element`,
/// `submit_element`, `run_ui_sequence`) into `registry`.
pub fn register_ui_control_tools(
    registry: &mut ToolRegistry,
    executor: Arc<dyn UiActionExecutor>,
    snapshot_cache: SharedAxSnapshotCache,
    desktop_policy: SharedDesktopPolicy,
    sensitive_policy: Arc<SensitiveAppPolicy>,
) {
    register_ui_control_tools_inner(
        registry,
        executor,
        None,
        snapshot_cache,
        desktop_policy,
        sensitive_policy,
    );
}

/// Registers all 4 controlled semantic UI action tools into `registry`, wiring `ax_reader`
/// into [`RunUiSequenceTool`] for bounded post-action `post_action_display` readback.
pub fn register_ui_control_tools_with_ax_reader(
    registry: &mut ToolRegistry,
    executor: Arc<dyn UiActionExecutor>,
    ax_reader: Arc<dyn AxReaderExecutor>,
    snapshot_cache: SharedAxSnapshotCache,
    desktop_policy: SharedDesktopPolicy,
    sensitive_policy: Arc<SensitiveAppPolicy>,
) {
    register_ui_control_tools_inner(
        registry,
        executor,
        Some(ax_reader),
        snapshot_cache,
        desktop_policy,
        sensitive_policy,
    );
}

fn register_ui_control_tools_inner(
    registry: &mut ToolRegistry,
    executor: Arc<dyn UiActionExecutor>,
    ax_reader: Option<Arc<dyn AxReaderExecutor>>,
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
        Arc::clone(&executor),
        snapshot_cache.clone(),
        desktop_policy.clone(),
        Arc::clone(&sensitive_policy),
    )));
    let mut seq_tool =
        RunUiSequenceTool::new(executor, snapshot_cache, desktop_policy, sensitive_policy);
    if let Some(reader) = ax_reader {
        seq_tool = seq_tool.with_ax_reader(reader);
    }
    registry.register(Arc::new(seq_tool));
}
