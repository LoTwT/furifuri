//! Cross-platform controlled UI automation abstractions (`focus_and_type`,
//! `press_element`, `submit_element`), safety probes (physical modifier release
//! wait + 400ms human activity yield), UTF-16 surrogate-safe chunking, and
//! deterministic test/stub executors.
//!
//! Automated tests (`cargo test` / `nsh test` / mock runtime) strictly inject
//! [`MockUiActionExecutor`] (or [`StubUiActionExecutor`]) so tests NEVER focus real
//! windows, synthesize OS input events, or touch the system clipboard.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::ax::{AxElementSnapshot, AxPermissionStatus, CancelCheck, is_secure_ax_role};
use crate::sensitive_app::{ForegroundAppInfo, SensitiveAppMatch, SensitiveAppPolicy};

/// Maximum UTF-16 code units sent in a single `CGEventKeyboardSetUnicodeString` event (`<= 20`).
pub const MAX_UTF16_CHUNK_UNITS: usize = 20;

/// Maximum Unicode scalar values accepted by `focus_and_type` (`<= 4000` chars).
pub const MAX_UI_TYPE_TEXT_CHARS: usize = 4_000;

/// Maximum bounded wait for physical modifier keys (Command / Option / Control / Shift)
/// to be released before synthesizing UI input (`1500ms`).
pub const DEFAULT_MODIFIER_RELEASE_WAIT: Duration = Duration::from_millis(1_500);

/// Polling interval while waiting for physical modifier keys to be released (`20ms`).
pub const DEFAULT_MODIFIER_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Minimum elapsed physical HID idle time (`400ms`) required before injecting synthetic UI input.
pub const DEFAULT_HUMAN_ACTIVITY_YIELD_MS: u64 = 400;

/// Splits `text` into UTF-16 code-unit chunks each strictly `<= max_units` (clamped to `>= 2`)
/// without ever splitting a UTF-16 surrogate pair (e.g. 4-byte emoji) across chunk boundaries.
pub fn split_utf16_chunks(text: &str, max_units: usize) -> Vec<Vec<u16>> {
    let limit = max_units.max(2);
    let mut chunks: Vec<Vec<u16>> = Vec::new();
    let mut current: Vec<u16> = Vec::new();
    let mut buf = [0u16; 2];

    for ch in text.chars() {
        let encoded = ch.encode_utf16(&mut buf);
        if !current.is_empty() && current.len() + encoded.len() > limit {
            chunks.push(std::mem::take(&mut current));
        }
        current.extend_from_slice(encoded);
    }

    if !current.is_empty() {
        chunks.push(current);
    }

    chunks
}

/// Returns `true` when `elem` represents a commit, external-send, destructive, or unlabeled
/// control that must ALWAYS require explicit confirmation (both clean and tainted turns).
pub fn is_commit_or_destructive_element(elem: &AxElementSnapshot) -> bool {
    let primary_label = elem
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let fallback_text = elem
        .placeholder
        .as_deref()
        .or(elem.value.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Fail-safe: unlabeled clickable controls cannot be verified as harmless navigation.
    let Some(readable) = primary_label.or(fallback_text) else {
        return true;
    };

    let lower = readable.to_lowercase();

    // Unambiguous CJK commit / external / destructive / authorization verbs.
    const CJK_KEYWORDS: &[&str] = &[
        "发送", "提交", "确认", "删除", "移除", "清空", "清除", "支付", "付款", "购买", "下单",
        "退出", "关闭", "发布", "发表", "同意", "允许", "授权", "确定", "保存", "应用", "注销",
        "销毁",
    ];
    if CJK_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
        return true;
    }

    // ASCII word-boundary matching prevents false positives (e.g. "book" != "ok",
    // "repayment" or "display" != "pay", "buyer guide" vs "buy").
    const ASCII_TOKENS: &[&str] = &[
        "send",
        "submit",
        "confirm",
        "delete",
        "remove",
        "clear",
        "pay",
        "buy",
        "purchase",
        "quit",
        "post",
        "publish",
        "allow",
        "authorize",
        "approve",
        "ok",
        "save",
        "apply",
        "erase",
        "reset",
        "destroy",
    ];

    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .any(|tok| ASCII_TOKENS.contains(&tok))
}

/// Physical HID safety probe used before any UI automation event is synthesized.
///
/// Production macOS queries `kCGEventSourceStateHIDSystemState` (`1`) exclusively so
/// Furifuri's own private synthetic events never pollute modifier or idle telemetry.
pub trait UiInputSafetyProbe: Send + Sync {
    /// Returns `true` if any physical modifier key (Command, Option, Control, Shift)
    /// is currently held down on hardware HID input devices.
    fn physical_modifiers_held(&self) -> bool;

    /// Returns elapsed seconds since the last physical HID input event (mouse, keyboard,
    /// trackpad, tablet), or `None` if unavailable on the platform.
    fn seconds_since_last_human_input(&self) -> Option<f64>;
}

/// Deterministic in-memory [`UiInputSafetyProbe`] for unit and integration tests.
#[derive(Debug)]
pub struct MockUiInputSafetyProbe {
    state: Mutex<MockSafetyProbeState>,
    modifier_polls: AtomicUsize,
    idle_polls: AtomicUsize,
}

#[derive(Debug)]
struct MockSafetyProbeState {
    modifiers_held_for_polls: usize,
    modifiers_held_forever: bool,
    seconds_since_last_input: Option<f64>,
}

impl Default for MockUiInputSafetyProbe {
    fn default() -> Self {
        Self::new_idle()
    }
}

impl MockUiInputSafetyProbe {
    /// Creates a probe representing an idle user (no modifiers held, 10s since last HID input).
    pub fn new_idle() -> Self {
        Self {
            state: Mutex::new(MockSafetyProbeState {
                modifiers_held_for_polls: 0,
                modifiers_held_forever: false,
                seconds_since_last_input: Some(10.0),
            }),
            modifier_polls: AtomicUsize::new(0),
            idle_polls: AtomicUsize::new(0),
        }
    }

    /// Configures physical modifiers to report held permanently (triggers timeout).
    pub fn set_modifiers_held_forever(&self, held: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .modifiers_held_forever = held;
    }

    /// Configures physical modifiers to report held for the next `polls` calls, then release.
    pub fn set_modifiers_held_for_polls(&self, polls: usize) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.modifiers_held_forever = false;
        guard.modifiers_held_for_polls = polls;
    }

    /// Configures elapsed seconds since last physical human input (e.g. `Some(0.15)` for 150ms).
    pub fn set_seconds_since_last_input(&self, secs: Option<f64>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .seconds_since_last_input = secs;
    }

    pub fn modifier_poll_count(&self) -> usize {
        self.modifier_polls.load(Ordering::SeqCst)
    }

    pub fn idle_poll_count(&self) -> usize {
        self.idle_polls.load(Ordering::SeqCst)
    }
}

impl UiInputSafetyProbe for MockUiInputSafetyProbe {
    fn physical_modifiers_held(&self) -> bool {
        self.modifier_polls.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.modifiers_held_forever {
            return true;
        }
        if guard.modifiers_held_for_polls > 0 {
            guard.modifiers_held_for_polls -= 1;
            return true;
        }
        false
    }

    fn seconds_since_last_human_input(&self) -> Option<f64> {
        self.idle_polls.fetch_add(1, Ordering::SeqCst);
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .seconds_since_last_input
    }
}

/// Structured safety-gate or execution abort returned by [`UiActionExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiActionAbort {
    Cancelled,
    PhysicalModifiersHeld { waited_ms: u64 },
    YieldedToUserActivity { idle_ms: u64, threshold_ms: u64 },
    SensitiveAppBlocked(SensitiveAppMatch),
    SecureFieldBlocked(String),
    TargetProcessExited(String),
    PermissionRequired(String),
    UnsupportedPlatform(String),
    ExecutionFailed(String),
}

/// Waits up to `max_wait` (polling every `poll_interval`, cooperatively checking `cancel_check`)
/// for physical modifier keys to be released.
pub fn wait_for_physical_modifiers_release(
    probe: &dyn UiInputSafetyProbe,
    max_wait: Duration,
    poll_interval: Duration,
    cancel_check: Option<&CancelCheck>,
) -> Result<(), UiActionAbort> {
    let started = Instant::now();
    let step = poll_interval.max(Duration::from_millis(1));
    loop {
        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }
        if !probe.physical_modifiers_held() {
            return Ok(());
        }
        let elapsed = started.elapsed();
        if elapsed >= max_wait {
            return Err(UiActionAbort::PhysicalModifiersHeld {
                waited_ms: elapsed.as_millis() as u64,
            });
        }
        let sleep_for = (max_wait - elapsed).min(step);
        std::thread::sleep(sleep_for);
    }
}

/// Enforces the `400ms` physical HID human-activity yield guard.
pub fn check_human_activity_yield(
    probe: &dyn UiInputSafetyProbe,
    threshold_ms: u64,
) -> Result<(), UiActionAbort> {
    if let Some(secs) = probe.seconds_since_last_human_input()
        && secs.is_finite()
        && secs >= 0.0
    {
        let idle_ms = (secs * 1000.0).floor() as u64;
        if idle_ms < threshold_ms {
            return Err(UiActionAbort::YieldedToUserActivity {
                idle_ms,
                threshold_ms,
            });
        }
    }
    Ok(())
}

/// Delivery path used by `focus_and_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeDeliveryMethod {
    UnicodeCgEvent,
    TransientPaste,
}

impl TypeDeliveryMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnicodeCgEvent => "unicode_cgevent",
            Self::TransientPaste => "transient_paste",
        }
    }
}

/// Delivery path used by `press_element`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressDeliveryMethod {
    AxPress,
    CenterClickFallback,
}

impl PressDeliveryMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AxPress => "ax_press",
            Self::CenterClickFallback => "center_click_fallback",
        }
    }
}

/// Structured result of `focus_and_type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusAndTypeOutcome {
    pub method: TypeDeliveryMethod,
    pub verified_readback: bool,
    pub submitted: bool,
    pub element_id: String,
    pub app_name: String,
}

/// Structured result of `press_element`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PressElementOutcome {
    pub method: PressDeliveryMethod,
    pub element_id: String,
    pub app_name: String,
}

/// Structured result of `submit_element`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitElementOutcome {
    pub method: String,
    pub submitted: bool,
    pub element_id: Option<String>,
    pub app_name: String,
}

/// Target element and window context resolved from [`crate::SharedAxSnapshotCache`].
#[derive(Debug, Clone)]
pub struct UiActionTarget {
    pub snapshot_id: String,
    pub pid: i32,
    pub app_name: String,
    pub bundle_id: Option<String>,
    pub window_title: String,
    pub element: AxElementSnapshot,
    #[cfg(target_os = "macos")]
    pub handle: Option<crate::macos_ax::OwnedAxElement>,
}

/// Platform-neutral controlled UI automation executor.
pub trait UiActionExecutor: Send + Sync {
    /// Zero-prompt read-only check of OS Accessibility permission (`AXIsProcessTrusted()`).
    fn permission_status(&self) -> AxPermissionStatus;

    /// Focuses `target`, types `text`, optionally presses Return (`submit`), enforcing all
    /// live security & HID yield guardrails.
    fn focus_and_type(
        &self,
        target: &UiActionTarget,
        text: &str,
        submit: bool,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<FocusAndTypeOutcome, UiActionAbort>;

    /// Invokes semantic `AXPress` (with tagged center-click fallback) on `target`.
    fn press_element(
        &self,
        target: &UiActionTarget,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<PressElementOutcome, UiActionAbort>;

    /// Submits the specified `target` (if provided) or currently focused non-secure element
    /// via tagged `Return`.
    fn submit_element(
        &self,
        target: Option<&UiActionTarget>,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<SubmitElementOutcome, UiActionAbort>;
}

/// Returns the default production [`UiActionExecutor`] (`MacOsUiActionExecutor` on macOS,
/// clean zero-warning [`StubUiActionExecutor`] on non-macOS targets).
pub fn default_ui_action_executor() -> Arc<dyn UiActionExecutor> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(crate::macos_ui_action::MacOsUiActionExecutor::new())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(StubUiActionExecutor)
    }
}

/// Zero-warning non-macOS stub [`UiActionExecutor`].
#[derive(Debug, Default)]
pub struct StubUiActionExecutor;

impl UiActionExecutor for StubUiActionExecutor {
    fn permission_status(&self) -> AxPermissionStatus {
        AxPermissionStatus::Unsupported
    }

    fn focus_and_type(
        &self,
        _target: &UiActionTarget,
        _text: &str,
        _submit: bool,
        _sensitive_policy: &SensitiveAppPolicy,
        _cancel_check: Option<&CancelCheck>,
    ) -> Result<FocusAndTypeOutcome, UiActionAbort> {
        Err(UiActionAbort::UnsupportedPlatform(
            "Controlled UI automation is not supported on this platform yet.".to_owned(),
        ))
    }

    fn press_element(
        &self,
        _target: &UiActionTarget,
        _sensitive_policy: &SensitiveAppPolicy,
        _cancel_check: Option<&CancelCheck>,
    ) -> Result<PressElementOutcome, UiActionAbort> {
        Err(UiActionAbort::UnsupportedPlatform(
            "Controlled UI automation is not supported on this platform yet.".to_owned(),
        ))
    }

    fn submit_element(
        &self,
        _target: Option<&UiActionTarget>,
        _sensitive_policy: &SensitiveAppPolicy,
        _cancel_check: Option<&CancelCheck>,
    ) -> Result<SubmitElementOutcome, UiActionAbort> {
        Err(UiActionAbort::UnsupportedPlatform(
            "Controlled UI automation is not supported on this platform yet.".to_owned(),
        ))
    }
}

/// Recorded synthetic UI action captured by [`MockUiActionExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedUiAction {
    FocusAndType {
        element_id: String,
        text: String,
        submit: bool,
    },
    PressElement {
        element_id: String,
    },
    SubmitElement {
        element_id: Option<String>,
    },
}

#[derive(Debug)]
struct MockUiActionState {
    permission: AxPermissionStatus,
    live_foreground: ForegroundAppInfo,
    live_focused_is_secure: bool,
    target_pid_alive: bool,
    modifier_wait_budget: Duration,
    modifier_poll_interval: Duration,
    yield_threshold_ms: u64,
    type_method: TypeDeliveryMethod,
    verified_readback: bool,
    press_method: PressDeliveryMethod,
    recorded: Vec<RecordedUiAction>,
}

/// Deterministic in-memory [`UiActionExecutor`] injected in all `cargo test`, `nsh test`,
/// and mock runtime sessions. Never invokes macOS CGEvent, AppKit focus, or NSPasteboard.
pub struct MockUiActionExecutor {
    probe: Arc<dyn UiInputSafetyProbe>,
    state: Mutex<MockUiActionState>,
}

impl std::fmt::Debug for MockUiActionExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockUiActionExecutor")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Default for MockUiActionExecutor {
    fn default() -> Self {
        Self::new(
            AxPermissionStatus::Granted,
            Arc::new(MockUiInputSafetyProbe::new_idle()),
        )
    }
}

impl MockUiActionExecutor {
    pub fn new(permission: AxPermissionStatus, probe: Arc<dyn UiInputSafetyProbe>) -> Self {
        Self {
            probe,
            state: Mutex::new(MockUiActionState {
                permission,
                live_foreground: ForegroundAppInfo {
                    pid: Some(4242),
                    app_name: Some("Safari".to_owned()),
                    bundle_id: Some("com.apple.Safari".to_owned()),
                    window_title: Some("Furifuri Docs".to_owned()),
                },
                live_focused_is_secure: false,
                target_pid_alive: true,
                modifier_wait_budget: Duration::from_millis(80),
                modifier_poll_interval: Duration::from_millis(5),
                yield_threshold_ms: DEFAULT_HUMAN_ACTIVITY_YIELD_MS,
                type_method: TypeDeliveryMethod::UnicodeCgEvent,
                verified_readback: true,
                press_method: PressDeliveryMethod::AxPress,
                recorded: Vec::new(),
            }),
        }
    }

    pub fn set_permission(&self, status: AxPermissionStatus) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .permission = status;
    }

    pub fn set_live_foreground(&self, fg: ForegroundAppInfo) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .live_foreground = fg;
    }

    pub fn set_live_focused_is_secure(&self, is_secure: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .live_focused_is_secure = is_secure;
    }

    pub fn set_target_pid_alive(&self, alive: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .target_pid_alive = alive;
    }

    pub fn set_modifier_wait_budget(&self, budget: Duration, poll_interval: Duration) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.modifier_wait_budget = budget;
        guard.modifier_poll_interval = poll_interval;
    }

    pub fn set_type_delivery(&self, method: TypeDeliveryMethod, verified_readback: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.type_method = method;
        guard.verified_readback = verified_readback;
    }

    pub fn set_press_delivery(&self, method: PressDeliveryMethod) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .press_method = method;
    }

    pub fn recorded_actions(&self) -> Vec<RecordedUiAction> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recorded
            .clone()
    }

    fn run_common_gates(
        &self,
        target: Option<&UiActionTarget>,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<(ForegroundAppInfo, TypeDeliveryMethod, bool, PressDeliveryMethod), UiActionAbort>
    {
        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }

        let (
            permission,
            live_fg,
            live_secure,
            pid_alive,
            mod_budget,
            mod_poll,
            yield_ms,
            type_method,
            verified_readback,
            press_method,
        ) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard.permission,
                guard.live_foreground.clone(),
                guard.live_focused_is_secure,
                guard.target_pid_alive,
                guard.modifier_wait_budget,
                guard.modifier_poll_interval,
                guard.yield_threshold_ms,
                guard.type_method,
                guard.verified_readback,
                guard.press_method,
            )
        };

        match permission {
            AxPermissionStatus::Denied => {
                return Err(UiActionAbort::PermissionRequired(
                    "macOS Accessibility permission is not granted.".to_owned(),
                ));
            }
            AxPermissionStatus::Unsupported => {
                return Err(UiActionAbort::UnsupportedPlatform(
                    "Controlled UI automation is unsupported on this platform.".to_owned(),
                ));
            }
            AxPermissionStatus::Granted => {}
        }

        if let Some(t) = target {
            if !pid_alive {
                return Err(UiActionAbort::TargetProcessExited(format!(
                    "target process `{}` (pid {}) is no longer running",
                    t.app_name, t.pid
                )));
            }
            if t.element.is_secure
                || is_secure_ax_role(&t.element.role, t.element.subrole.as_deref())
            {
                return Err(UiActionAbort::SecureFieldBlocked(
                    "Refusing UI automation on password/secure input field (AXSecureTextField)."
                        .to_owned(),
                ));
            }
            let snap_fg = ForegroundAppInfo {
                pid: Some(t.pid),
                app_name: Some(t.app_name.clone()),
                bundle_id: t.bundle_id.clone(),
                window_title: Some(t.window_title.clone()),
            };
            if let Some(blocked) = sensitive_policy.check(&snap_fg) {
                return Err(UiActionAbort::SensitiveAppBlocked(blocked));
            }
        }

        if let Some(blocked) = sensitive_policy.check(&live_fg) {
            return Err(UiActionAbort::SensitiveAppBlocked(blocked));
        }

        if live_secure {
            return Err(UiActionAbort::SecureFieldBlocked(
                "Refusing UI automation while a secure password field is focused.".to_owned(),
            ));
        }

        wait_for_physical_modifiers_release(self.probe.as_ref(), mod_budget, mod_poll, cancel_check)?;
        check_human_activity_yield(self.probe.as_ref(), yield_ms)?;

        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }

        Ok((live_fg, type_method, verified_readback, press_method))
    }
}

impl UiActionExecutor for MockUiActionExecutor {
    fn permission_status(&self) -> AxPermissionStatus {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .permission
    }

    fn focus_and_type(
        &self,
        target: &UiActionTarget,
        text: &str,
        submit: bool,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<FocusAndTypeOutcome, UiActionAbort> {
        let (_live_fg, type_method, verified_readback, _) =
            self.run_common_gates(Some(target), sensitive_policy, cancel_check)?;

        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recorded
            .push(RecordedUiAction::FocusAndType {
                element_id: target.element.element_id.clone(),
                text: text.to_owned(),
                submit,
            });

        Ok(FocusAndTypeOutcome {
            method: type_method,
            verified_readback,
            submitted: submit,
            element_id: target.element.element_id.clone(),
            app_name: target.app_name.clone(),
        })
    }

    fn press_element(
        &self,
        target: &UiActionTarget,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<PressElementOutcome, UiActionAbort> {
        let (_live_fg, _, _, press_method) =
            self.run_common_gates(Some(target), sensitive_policy, cancel_check)?;

        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recorded
            .push(RecordedUiAction::PressElement {
                element_id: target.element.element_id.clone(),
            });

        Ok(PressElementOutcome {
            method: press_method,
            element_id: target.element.element_id.clone(),
            app_name: target.app_name.clone(),
        })
    }

    fn submit_element(
        &self,
        target: Option<&UiActionTarget>,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<SubmitElementOutcome, UiActionAbort> {
        let (live_fg, _, _, _) = self.run_common_gates(target, sensitive_policy, cancel_check)?;

        let element_id = target.map(|t| t.element.element_id.clone());
        let app_name = target
            .map(|t| t.app_name.clone())
            .or(live_fg.app_name)
            .unwrap_or_else(|| "Unknown".to_owned());

        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recorded
            .push(RecordedUiAction::SubmitElement {
                element_id: element_id.clone(),
            });

        Ok(SubmitElementOutcome {
            method: "return_key".to_owned(),
            submitted: true,
            element_id,
            app_name,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_chunking_handles_mixed_cjk_ascii_and_emoji_surrogate_pairs_without_splitting() {
        let long_ascii = "a".repeat(65);
        let samples = [
            "你好🚀世界😀",
            "Hello, 世界! 🚀😀🎉✨🧪🔥💻📱🎵🌟🌈⚡",
            "aaaaaaaaaaaaaaaaaaa🚀bbbb", // 19 ASCII + 2-unit emoji => must push emoji to next chunk!
            "🚀",
            long_ascii.as_str(),
            "",
        ];

        for sample in samples {
            let chunks = split_utf16_chunks(sample, MAX_UTF16_CHUNK_UNITS);
            if sample.is_empty() {
                assert!(chunks.is_empty());
                continue;
            }
            let mut reconstructed = String::new();
            for chunk in &chunks {
                assert!(
                    !chunk.is_empty() && chunk.len() <= MAX_UTF16_CHUNK_UNITS,
                    "chunk len {} out of bounds for sample `{sample}`",
                    chunk.len()
                );
                // Every individual chunk MUST decode cleanly with zero unpaired UTF-16 surrogates.
                let decoded = String::from_utf16(chunk).expect("surrogate pair was split!");
                reconstructed.push_str(&decoded);
            }
            assert_eq!(reconstructed, sample);
        }

        // Exact boundary check: 19 BMP units + 2-unit emoji (🚀) MUST split into [19 units, 2 units + tail].
        let boundary = "1234567890123456789🚀ok";
        let chunks = split_utf16_chunks(boundary, 20);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 19);
        assert_eq!(chunks[1].len(), 4); // 2 (🚀) + 2 ("ok")
        assert_eq!(String::from_utf16(&chunks[0]).unwrap(), "1234567890123456789");
        assert_eq!(String::from_utf16(&chunks[1]).unwrap(), "🚀ok");
    }

    #[test]
    fn commit_or_destructive_classifier_catches_verbs_and_unlabeled_controls_while_allowing_nav() {
        let make_btn = |label: Option<&str>| AxElementSnapshot {
            element_id: "#1".to_owned(),
            role: "AXButton".to_owned(),
            subrole: None,
            label: label.map(ToOwned::to_owned),
            value: None,
            placeholder: None,
            frame: None,
            enabled: true,
            focused: false,
            is_secure: false,
            is_editable: false,
            actions: vec!["AXPress".to_owned()],
        };

        for risky in [
            None,
            Some(""),
            Some("Send"),
            Some("发送"),
            Some("Submit Form"),
            Some("确认删除"),
            Some("Delete item"),
            Some("Pay $19.99"),
            Some("立即支付"),
            Some("OK"),
            Some("Save Changes"),
            Some("Authorize"),
            Some("Quit App"),
            Some("Publish Post"),
        ] {
            assert!(
                is_commit_or_destructive_element(&make_btn(risky)),
                "expected risky/commit classification for {risky:?}"
            );
        }

        for benign in [
            Some("Bookmarks"),
            Some("Expand Sidebar"),
            Some("Next Page"),
            Some("Reload"),
            Some("展开详情"),
            Some("查看目录"),
        ] {
            assert!(
                !is_commit_or_destructive_element(&make_btn(benign)),
                "expected non-commit classification for {benign:?}"
            );
        }
    }
}
