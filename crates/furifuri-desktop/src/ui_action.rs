//! Cross-platform controlled UI automation abstractions (`focus_and_type`,
//! `press_element`, `submit_element`), safety probes (physical modifier release
//! wait + 400ms human activity yield + post-approval quiet-settle window),
//! UTF-16 surrogate-safe chunking, coordinate drift guard, and deterministic
//! test/stub executors.
//!
//! Automated tests (`cargo test` / `nsh test` / mock runtime) strictly inject
//! [`MockUiActionExecutor`] (or [`StubUiActionExecutor`]) so tests NEVER focus real
//! windows, synthesize OS input events, or touch the system clipboard.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use furifuri_core::ScreenRect;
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

/// Window (`1000ms`) following an explicit user approval resolution during which the initial
/// entry gate allows a bounded quiet-settle wait so GUI mouse clicks on "Allow" do not
/// self-conflict with the `400ms` HID yield threshold.
pub const DEFAULT_POST_APPROVAL_WINDOW_MS: u64 = 1_000;

/// Maximum bounded quiet-settle wait (`650ms`) after a recent user approval click.
pub const DEFAULT_POST_APPROVAL_SETTLE_WAIT: Duration = Duration::from_millis(650);

/// Polling interval (`15ms`) during the post-approval quiet-settle wait.
pub const DEFAULT_POST_APPROVAL_POLL_INTERVAL: Duration = Duration::from_millis(15);

/// Monotonicity regression epsilon (`20ms`): if `current_idle + 0.02 < prev_idle` during
/// post-approval settling, a brand-new physical HID event occurred after approval and we
/// immediately yield to the user.
pub const POST_APPROVAL_IDLE_REGRESSION_EPS_SECS: f64 = 0.02;

/// Maximum allowed Euclidean center-point drift (in logical Points) between the cached
/// snapshot frame and the live `AXPosition`/`AXSize` frame before refusing click fallback.
pub const MAX_CLICK_FALLBACK_DRIFT_PT: f64 = 80.0;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

/// Thread-safe timestamp recording the most recent user approval acceptance (`approved == true`),
/// shared between `AgentHost::resolve_approval` (GUI click / voice approval) and
/// [`UiActionExecutor`] so initial post-approval entry can settle quietly without relaxing
/// non-approval or mid-action `400ms` human-activity yield guarantees.
#[derive(Debug, Clone, Default)]
pub struct SharedApprovalTimestamp {
    last_approved_at_ms: Arc<AtomicU64>,
}

impl SharedApprovalTimestamp {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stamps the current wall-clock Unix millisecond timestamp.
    pub fn record_now(&self) {
        self.last_approved_at_ms
            .store(now_unix_ms(), Ordering::Release);
    }

    /// Explicitly records a Unix millisecond timestamp (useful for deterministic tests).
    pub fn record_ms(&self, unix_ms: u64) {
        self.last_approved_at_ms.store(unix_ms, Ordering::Release);
    }

    /// Clears the recorded timestamp (`0`).
    pub fn clear(&self) {
        self.last_approved_at_ms.store(0, Ordering::Release);
    }

    /// Returns the recorded timestamp in Unix milliseconds (`0` if never set).
    pub fn last_ms(&self) -> u64 {
        self.last_approved_at_ms.load(Ordering::Acquire)
    }

    /// Returns `true` when an explicit user approval occurred within `window_ms` of `now_ms`.
    pub fn is_within_ms(&self, now_ms: u64, window_ms: u64) -> bool {
        let last = self.last_ms();
        last > 0 && now_ms >= last && now_ms.saturating_sub(last) <= window_ms
    }

    /// Returns `true` when an explicit user approval occurred within
    /// [`DEFAULT_POST_APPROVAL_WINDOW_MS`] of now.
    pub fn is_recently_approved(&self) -> bool {
        self.is_within_ms(now_unix_ms(), DEFAULT_POST_APPROVAL_WINDOW_MS)
    }
}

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

/// Result of comparing a live AX element frame against the cached snapshot frame prior to
/// coordinate-based click fallback (`MEDIUM-4`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ClickFallbackTarget {
    /// Live frame is valid and its center is within `max_drift_pt` of the cached snapshot center.
    UseLiveCenter { x: f64, y: f64, drift_pt: f64 },
    /// Handle is stale / unreadable, or either frame lacks valid positive dimensions.
    HandleInvalid,
    /// Live element center moved farther than `max_drift_pt` from the cached snapshot center.
    Drifted { drift_pt: f64, max_drift_pt: f64 },
}

fn valid_rect_center(rect: Option<ScreenRect>) -> Option<(f64, f64)> {
    let r = rect?;
    if !r.x.is_finite()
        || !r.y.is_finite()
        || !r.width.is_finite()
        || !r.height.is_finite()
        || r.width <= 0.0
        || r.height <= 0.0
    {
        return None;
    }
    Some((r.x + r.width * 0.5, r.y + r.height * 0.5))
}

/// Evaluates whether a live AX frame is safe for center-point click fallback relative to the
/// cached snapshot frame (rejects stale/unreadable handles and coordinates drifted `> max_drift_pt`).
pub fn evaluate_click_fallback_coordinate(
    snapshot_frame: Option<ScreenRect>,
    live_frame: Option<ScreenRect>,
    max_drift_pt: f64,
) -> ClickFallbackTarget {
    let Some((sx, sy)) = valid_rect_center(snapshot_frame) else {
        return ClickFallbackTarget::HandleInvalid;
    };
    let Some((lx, ly)) = valid_rect_center(live_frame) else {
        return ClickFallbackTarget::HandleInvalid;
    };
    let drift_pt = ((lx - sx).powi(2) + (ly - sy).powi(2)).sqrt();
    let max_drift = if max_drift_pt.is_finite() && max_drift_pt >= 0.0 {
        max_drift_pt
    } else {
        MAX_CLICK_FALLBACK_DRIFT_PT
    };
    if !drift_pt.is_finite() || drift_pt > max_drift {
        return ClickFallbackTarget::Drifted {
            drift_pt,
            max_drift_pt: max_drift,
        };
    }
    ClickFallbackTarget::UseLiveCenter {
        x: lx,
        y: ly,
        drift_pt,
    }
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
/// Furifuri's own private synthetic events never pollute modifier, button, or idle telemetry.
pub trait UiInputSafetyProbe: Send + Sync {
    /// Returns `true` if any physical modifier key (Command, Option, Control, Shift)
    /// is currently held down on hardware HID input devices.
    fn physical_modifiers_held(&self) -> bool;

    /// Returns `true` if any physical mouse button (Left, Right, Center) is currently pressed
    /// on hardware HID input devices.
    fn physical_mouse_button_held(&self) -> bool {
        false
    }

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
    mouse_buttons_held_for_polls: usize,
    mouse_buttons_held_forever: bool,
    seconds_since_last_input: Option<f64>,
    idle_sequence: VecDeque<Option<f64>>,
}

impl Default for MockUiInputSafetyProbe {
    fn default() -> Self {
        Self::new_idle()
    }
}

impl MockUiInputSafetyProbe {
    /// Creates a probe representing an idle user (no modifiers/mouse held, 10s since last HID input).
    pub fn new_idle() -> Self {
        Self {
            state: Mutex::new(MockSafetyProbeState {
                modifiers_held_for_polls: 0,
                modifiers_held_forever: false,
                mouse_buttons_held_for_polls: 0,
                mouse_buttons_held_forever: false,
                seconds_since_last_input: Some(10.0),
                idle_sequence: VecDeque::new(),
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

    /// Configures physical mouse buttons to report held for the next `polls` calls, then release.
    pub fn set_mouse_buttons_held_for_polls(&self, polls: usize) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.mouse_buttons_held_forever = false;
        guard.mouse_buttons_held_for_polls = polls;
    }

    /// Configures physical mouse buttons to report held permanently.
    pub fn set_mouse_buttons_held_forever(&self, held: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .mouse_buttons_held_forever = held;
    }

    /// Configures elapsed seconds since last physical human input (e.g. `Some(0.15)` for 150ms).
    pub fn set_seconds_since_last_input(&self, secs: Option<f64>) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.idle_sequence.clear();
        guard.seconds_since_last_input = secs;
    }

    /// Configures a deterministic sequence of `seconds_since_last_human_input()` readings;
    /// once exhausted, subsequent calls return the last value in the sequence (or the steady
    /// `seconds_since_last_input`).
    pub fn set_idle_sequence(&self, samples: impl IntoIterator<Item = Option<f64>>) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.idle_sequence = samples.into_iter().collect();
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

    fn physical_mouse_button_held(&self) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.mouse_buttons_held_forever {
            return true;
        }
        if guard.mouse_buttons_held_for_polls > 0 {
            guard.mouse_buttons_held_for_polls -= 1;
            return true;
        }
        false
    }

    fn seconds_since_last_human_input(&self) -> Option<f64> {
        self.idle_polls.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(next) = guard.idle_sequence.pop_front() {
            guard.seconds_since_last_input = next;
            return next;
        }
        guard.seconds_since_last_input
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
    SelfProcessBlocked(String),
    TargetProcessExited(String),
    ActivationFailed(String),
    TargetDrifted(String),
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

/// Instantaneous zero-wait `400ms` physical HID human-activity yield guard (used for all
/// non-approval executions and every mid-action secondary re-check).
pub fn check_human_activity_yield(
    probe: &dyn UiInputSafetyProbe,
    threshold_ms: u64,
) -> Result<(), UiActionAbort> {
    check_human_activity_yield_with_post_approval(
        probe,
        threshold_ms,
        false,
        Duration::ZERO,
        DEFAULT_POST_APPROVAL_POLL_INTERVAL,
        None,
    )
}

/// Enforces the `400ms` physical HID human-activity yield guard with an optional bounded
/// post-approval quiet-settle window (`HIGH-1`):
/// - When `post_approval_recent == false`: zero-wait instantaneous check (`idle < threshold_ms`
///   or mouse button held immediately yields).
/// - When `post_approval_recent == true` (ONLY on initial entry within `<= 1000ms` after user
///   clicked "Allow" / voice-approved): polls up to `max_settle_wait` (`<= 650ms`) waiting for
///   mouse button release and `idle >= threshold_ms`, while strictly verifying monotonic idle
///   growth (`current_idle + 0.02 >= prev_idle`). Any new physical input event after approval
///   (idle regression) or timeout immediately yields with `YieldedToUserActivity`.
pub fn check_human_activity_yield_with_post_approval(
    probe: &dyn UiInputSafetyProbe,
    threshold_ms: u64,
    post_approval_recent: bool,
    max_settle_wait: Duration,
    poll_interval: Duration,
    cancel_check: Option<&CancelCheck>,
) -> Result<(), UiActionAbort> {
    let parse_idle = |raw: Option<f64>| -> Option<(f64, u64)> {
        let secs = raw?;
        if secs.is_finite() && secs >= 0.0 {
            Some((secs, (secs * 1000.0).floor() as u64))
        } else {
            None
        }
    };

    if !post_approval_recent {
        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }
        let mouse_held = probe.physical_mouse_button_held();
        let idle = parse_idle(probe.seconds_since_last_human_input());
        if let Some((_, idle_ms)) = idle
            && idle_ms < threshold_ms
        {
            return Err(UiActionAbort::YieldedToUserActivity {
                idle_ms,
                threshold_ms,
            });
        }
        if mouse_held {
            return Err(UiActionAbort::YieldedToUserActivity {
                idle_ms: idle.map(|(_, ms)| ms).unwrap_or(0),
                threshold_ms,
            });
        }
        return Ok(());
    }

    let started = Instant::now();
    let step = poll_interval.max(Duration::from_millis(1));
    let mut prev_idle_secs: Option<f64> = None;

    loop {
        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }

        let mouse_held = probe.physical_mouse_button_held();
        let idle = parse_idle(probe.seconds_since_last_human_input());

        // Critical anti-hijack invariant: if idle time regresses by > 20ms, a brand-new
        // physical keyboard/mouse event happened AFTER the approval click -> immediately yield!
        if let (Some(prev), Some((cur, cur_ms))) = (prev_idle_secs, idle)
            && cur + POST_APPROVAL_IDLE_REGRESSION_EPS_SECS < prev
        {
            return Err(UiActionAbort::YieldedToUserActivity {
                idle_ms: cur_ms,
                threshold_ms,
            });
        }

        if let Some((cur, _)) = idle {
            prev_idle_secs = Some(cur);
        }

        let idle_ready = idle.is_none_or(|(_, ms)| ms >= threshold_ms);
        if !mouse_held && idle_ready {
            return Ok(());
        }

        let elapsed = started.elapsed();
        if elapsed >= max_settle_wait {
            return Err(UiActionAbort::YieldedToUserActivity {
                idle_ms: idle.map(|(_, ms)| ms).unwrap_or(0),
                threshold_ms,
            });
        }

        let sleep_for = (max_settle_wait - elapsed).min(step);
        std::thread::sleep(sleep_for);
    }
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

/// Validated target for `submit_element`, always bound to a fresh `read_ui` snapshot
/// (either a specific element or a verified target window, never blind/unbound).
#[derive(Debug, Clone)]
pub enum SubmitTarget {
    Element(Box<UiActionTarget>),
    Window {
        snapshot_id: String,
        pid: i32,
        app_name: String,
        bundle_id: Option<String>,
        window_title: String,
    },
}

impl SubmitTarget {
    pub fn pid(&self) -> i32 {
        match self {
            Self::Element(t) => t.pid,
            Self::Window { pid, .. } => *pid,
        }
    }

    pub fn app_name(&self) -> &str {
        match self {
            Self::Element(t) => &t.app_name,
            Self::Window { app_name, .. } => app_name,
        }
    }

    pub fn bundle_id(&self) -> Option<&str> {
        match self {
            Self::Element(t) => t.bundle_id.as_deref(),
            Self::Window { bundle_id, .. } => bundle_id.as_deref(),
        }
    }

    pub fn window_title(&self) -> &str {
        match self {
            Self::Element(t) => &t.window_title,
            Self::Window { window_title, .. } => window_title,
        }
    }

    pub fn element_id(&self) -> Option<&str> {
        match self {
            Self::Element(t) => Some(&t.element.element_id),
            Self::Window { .. } => None,
        }
    }

    pub fn as_element_target(&self) -> Option<&UiActionTarget> {
        match self {
            Self::Element(t) => Some(t),
            Self::Window { .. } => None,
        }
    }
}

/// Execution options for a single controlled UI action step.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UiStepExecOptions {
    /// When `true`, skips the post-approval quiet-settle grace window and enforces strict
    /// zero-grace instantaneous `400ms` physical HID human-activity yield (mandatory for
    /// steps `2..=N` of `run_ui_sequence`).
    pub force_zero_grace_yield: bool,
    /// When `true` on `focus_and_type`, clears existing field content (`Cmd+A` + `Delete`)
    /// before typing.
    pub clear_first: bool,
}

/// Live OS window and element geometry observation used for step-level drift checks and
/// bounded AX snapshot TTL renewal.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveTargetObservation {
    pub frontmost_pid: Option<i32>,
    pub window_title: Option<String>,
    pub live_element_frame: Option<ScreenRect>,
}

/// Platform-neutral controlled UI automation executor.
pub trait UiActionExecutor: Send + Sync {
    /// Zero-prompt read-only check of OS Accessibility permission (`AXIsProcessTrusted()`).
    fn permission_status(&self) -> AxPermissionStatus;

    /// Zero-prompt read-only check of the currently frontmost application's PID (used by
    /// `assess_call` to detect window-switch drift between approval and execution).
    fn frontmost_app_pid(&self) -> Option<i32> {
        None
    }

    /// Inspects live frontmost PID, window title, and (when available) live element frame
    /// for drift checks (`<= 80pt`) and bounded snapshot TTL renewal.
    fn inspect_live_target(
        &self,
        _target: &UiActionTarget,
    ) -> Result<LiveTargetObservation, UiActionAbort> {
        Ok(LiveTargetObservation {
            frontmost_pid: self.frontmost_app_pid(),
            window_title: None,
            live_element_frame: None,
        })
    }

    /// Inspects live frontmost PID and window title for `pid`.
    fn inspect_live_window(&self, _pid: i32) -> Result<LiveTargetObservation, UiActionAbort> {
        Ok(LiveTargetObservation {
            frontmost_pid: self.frontmost_app_pid(),
            window_title: None,
            live_element_frame: None,
        })
    }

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

    /// Focuses `target`, optionally clears existing text (`opts.clear_first`), types `text`,
    /// and optionally submits while honoring `opts.force_zero_grace_yield`.
    fn focus_and_type_with_options(
        &self,
        target: &UiActionTarget,
        text: &str,
        submit: bool,
        _opts: UiStepExecOptions,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<FocusAndTypeOutcome, UiActionAbort> {
        self.focus_and_type(target, text, submit, sensitive_policy, cancel_check)
    }

    /// Invokes semantic `AXPress` (with verified live-coordinate center-click fallback) on `target`.
    fn press_element(
        &self,
        target: &UiActionTarget,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<PressElementOutcome, UiActionAbort>;

    /// Invokes `press_element` while honoring `opts.force_zero_grace_yield`.
    fn press_element_with_options(
        &self,
        target: &UiActionTarget,
        _opts: UiStepExecOptions,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<PressElementOutcome, UiActionAbort> {
        self.press_element(target, sensitive_policy, cancel_check)
    }

    /// Submits the bound `target` (either a specific element or a fresh-snapshot window)
    /// via tagged `Return` after confirming frontmost activation and non-secure focus.
    fn submit_element(
        &self,
        target: &SubmitTarget,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<SubmitElementOutcome, UiActionAbort>;

    /// Submits `target` while honoring `opts.force_zero_grace_yield`.
    fn submit_element_with_options(
        &self,
        target: &SubmitTarget,
        _opts: UiStepExecOptions,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<SubmitElementOutcome, UiActionAbort> {
        self.submit_element(target, sensitive_policy, cancel_check)
    }
}

/// Returns the default production [`UiActionExecutor`] (`MacOsUiActionExecutor` on macOS,
/// clean zero-warning [`StubUiActionExecutor`] on non-macOS targets).
pub fn default_ui_action_executor() -> Arc<dyn UiActionExecutor> {
    default_ui_action_executor_with_approval(SharedApprovalTimestamp::new())
}

/// Returns the default production [`UiActionExecutor`] wired with a shared
/// [`SharedApprovalTimestamp`] for post-approval quiet-settle coordination (`HIGH-1`).
pub fn default_ui_action_executor_with_approval(
    approval_ts: SharedApprovalTimestamp,
) -> Arc<dyn UiActionExecutor> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(crate::macos_ui_action::MacOsUiActionExecutor::new().with_approval_timestamp(approval_ts))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = approval_ts;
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
        _target: &SubmitTarget,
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

struct MockUiActionState {
    permission: AxPermissionStatus,
    live_foreground: ForegroundAppInfo,
    live_element_frames: HashMap<String, Option<ScreenRect>>,
    live_focused_is_secure: bool,
    post_focus_becomes_secure: bool,
    target_pid_alive: bool,
    activation_succeeds: bool,
    modifier_wait_budget: Duration,
    modifier_poll_interval: Duration,
    yield_threshold_ms: u64,
    post_approval_settle_wait: Duration,
    post_approval_poll_interval: Duration,
    type_method: TypeDeliveryMethod,
    verified_readback: bool,
    press_method: PressDeliveryMethod,
    clear_first_count: usize,
    zero_grace_step_count: usize,
    recorded: Vec<RecordedUiAction>,
    after_action_hook: Option<Arc<dyn Fn(usize) + Send + Sync>>,
}

impl std::fmt::Debug for MockUiActionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockUiActionState")
            .field("permission", &self.permission)
            .field("live_foreground", &self.live_foreground)
            .field("recorded_len", &self.recorded.len())
            .finish_non_exhaustive()
    }
}

/// Deterministic in-memory [`UiActionExecutor`] injected in all `cargo test`, `nsh test`,
/// and mock runtime sessions. Never invokes macOS CGEvent, AppKit focus, or NSPasteboard.
pub struct MockUiActionExecutor {
    probe: Arc<dyn UiInputSafetyProbe>,
    approval_ts: SharedApprovalTimestamp,
    state: Mutex<MockUiActionState>,
}

impl std::fmt::Debug for MockUiActionExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockUiActionExecutor")
            .field("approval_ts", &self.approval_ts)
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
            approval_ts: SharedApprovalTimestamp::new(),
            state: Mutex::new(MockUiActionState {
                permission,
                live_foreground: ForegroundAppInfo {
                    pid: Some(4242),
                    app_name: Some("Safari".to_owned()),
                    bundle_id: Some("com.apple.Safari".to_owned()),
                    window_title: Some("Furifuri Docs".to_owned()),
                },
                live_element_frames: HashMap::new(),
                live_focused_is_secure: false,
                post_focus_becomes_secure: false,
                target_pid_alive: true,
                activation_succeeds: true,
                modifier_wait_budget: Duration::from_millis(80),
                modifier_poll_interval: Duration::from_millis(5),
                yield_threshold_ms: DEFAULT_HUMAN_ACTIVITY_YIELD_MS,
                post_approval_settle_wait: Duration::from_millis(250),
                post_approval_poll_interval: Duration::from_millis(5),
                type_method: TypeDeliveryMethod::UnicodeCgEvent,
                verified_readback: true,
                press_method: PressDeliveryMethod::AxPress,
                clear_first_count: 0,
                zero_grace_step_count: 0,
                recorded: Vec::new(),
                after_action_hook: None,
            }),
        }
    }

    pub fn with_approval_timestamp(mut self, ts: SharedApprovalTimestamp) -> Self {
        self.approval_ts = ts;
        self
    }

    pub fn approval_timestamp(&self) -> SharedApprovalTimestamp {
        self.approval_ts.clone()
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

    /// Overrides the live element frame reported by `inspect_live_target` for `element_id`
    /// (e.g., to simulate `> 80pt` element drift mid-sequence in unit tests).
    pub fn set_live_element_frame(&self, element_id: impl Into<String>, frame: Option<ScreenRect>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .live_element_frames
            .insert(element_id.into(), frame);
    }

    /// Installs a hook invoked immediately after each successful recorded action with the
    /// 1-based completed action count (enables deterministic mid-sequence HID/drift tests).
    pub fn set_after_action_hook(&self, hook: Option<Arc<dyn Fn(usize) + Send + Sync>>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .after_action_hook = hook;
    }

    pub fn clear_first_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear_first_count
    }

    pub fn zero_grace_step_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .zero_grace_step_count
    }

    pub fn set_live_focused_is_secure(&self, is_secure: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .live_focused_is_secure = is_secure;
    }

    /// Simulates focus landing on an `AXSecureTextField` AFTER `focus_target_element` runs
    /// (verifies `MEDIUM-4` post-focus password-field recheck blocks any keystroke injection).
    pub fn set_post_focus_becomes_secure(&self, becomes_secure: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .post_focus_becomes_secure = becomes_secure;
    }

    pub fn set_target_pid_alive(&self, alive: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .target_pid_alive = alive;
    }

    pub fn set_activation_succeeds(&self, succeeds: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .activation_succeeds = succeeds;
    }

    pub fn set_modifier_wait_budget(&self, budget: Duration, poll_interval: Duration) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.modifier_wait_budget = budget;
        guard.modifier_poll_interval = poll_interval;
    }

    pub fn set_post_approval_settle_budget(&self, budget: Duration, poll_interval: Duration) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.post_approval_settle_wait = budget;
        guard.post_approval_poll_interval = poll_interval;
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

    pub fn clear_recorded_actions(&self) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recorded
            .clear();
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn run_common_gates(
        &self,
        pid: i32,
        app_name: &str,
        bundle_id: Option<&str>,
        window_title: &str,
        element: Option<&AxElementSnapshot>,
        opts: UiStepExecOptions,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<
        (
            ForegroundAppInfo,
            TypeDeliveryMethod,
            bool,
            PressDeliveryMethod,
            bool,
        ),
        UiActionAbort,
    > {
        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }

        if pid <= 0 || pid == std::process::id() as i32 {
            return Err(UiActionAbort::SelfProcessBlocked(
                "Refusing UI automation targeting Furifuri's own process.".to_owned(),
            ));
        }

        let (
            permission,
            live_fg,
            live_secure,
            post_focus_secure,
            pid_alive,
            activation_ok,
            mod_budget,
            mod_poll,
            yield_ms,
            post_wait,
            post_poll,
            type_method,
            verified_readback,
            press_method,
        ) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard.permission,
                guard.live_foreground.clone(),
                guard.live_focused_is_secure,
                guard.post_focus_becomes_secure,
                guard.target_pid_alive,
                guard.activation_succeeds,
                guard.modifier_wait_budget,
                guard.modifier_poll_interval,
                guard.yield_threshold_ms,
                guard.post_approval_settle_wait,
                guard.post_approval_poll_interval,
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

        if !pid_alive {
            return Err(UiActionAbort::TargetProcessExited(format!(
                "target process `{app_name}` (pid {pid}) is no longer running"
            )));
        }

        if let Some(elem) = element
            && (elem.is_secure || is_secure_ax_role(&elem.role, elem.subrole.as_deref()))
        {
            return Err(UiActionAbort::SecureFieldBlocked(
                "Refusing UI automation on password/secure input field (AXSecureTextField)."
                    .to_owned(),
            ));
        }

        let snap_fg = ForegroundAppInfo {
            pid: Some(pid),
            app_name: Some(app_name.to_owned()),
            bundle_id: bundle_id.map(ToOwned::to_owned),
            window_title: Some(window_title.to_owned()),
        };
        if let Some(blocked) = sensitive_policy.check(&snap_fg) {
            return Err(UiActionAbort::SensitiveAppBlocked(blocked));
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
        let post_approval_recent =
            !opts.force_zero_grace_yield && self.approval_ts.is_recently_approved();
        check_human_activity_yield_with_post_approval(
            self.probe.as_ref(),
            yield_ms,
            post_approval_recent,
            post_wait,
            post_poll,
            cancel_check,
        )?;

        if !activation_ok {
            return Err(UiActionAbort::ActivationFailed(format!(
                "target application `{app_name}` (pid {pid}) failed to become frontmost"
            )));
        }

        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }

        Ok((
            live_fg,
            type_method,
            verified_readback,
            press_method,
            post_focus_secure,
        ))
    }
}

impl UiActionExecutor for MockUiActionExecutor {
    fn permission_status(&self) -> AxPermissionStatus {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .permission
    }

    fn frontmost_app_pid(&self) -> Option<i32> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .live_foreground
            .pid
    }

    fn inspect_live_target(
        &self,
        target: &UiActionTarget,
    ) -> Result<LiveTargetObservation, UiActionAbort> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let live_element_frame = guard
            .live_element_frames
            .get(&target.element.element_id)
            .copied()
            .unwrap_or(target.element.frame);
        Ok(LiveTargetObservation {
            frontmost_pid: guard.live_foreground.pid,
            window_title: guard.live_foreground.window_title.clone(),
            live_element_frame,
        })
    }

    fn inspect_live_window(&self, _pid: i32) -> Result<LiveTargetObservation, UiActionAbort> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        Ok(LiveTargetObservation {
            frontmost_pid: guard.live_foreground.pid,
            window_title: guard.live_foreground.window_title.clone(),
            live_element_frame: None,
        })
    }

    fn focus_and_type(
        &self,
        target: &UiActionTarget,
        text: &str,
        submit: bool,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<FocusAndTypeOutcome, UiActionAbort> {
        self.focus_and_type_with_options(
            target,
            text,
            submit,
            UiStepExecOptions::default(),
            sensitive_policy,
            cancel_check,
        )
    }

    fn focus_and_type_with_options(
        &self,
        target: &UiActionTarget,
        text: &str,
        submit: bool,
        opts: UiStepExecOptions,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<FocusAndTypeOutcome, UiActionAbort> {
        let (_live_fg, type_method, verified_readback, _, post_focus_secure) = self
            .run_common_gates(
                target.pid,
                &target.app_name,
                target.bundle_id.as_deref(),
                &target.window_title,
                Some(&target.element),
                opts,
                sensitive_policy,
                cancel_check,
            )?;

        // MEDIUM-4: Mandatory post-focus AXSecureTextField recheck BEFORE any keystrokes!
        if post_focus_secure {
            return Err(UiActionAbort::SecureFieldBlocked(
                "Post-focus Accessibility check detected AXSecureTextField; refusing text injection."
                    .to_owned(),
            ));
        }

        let (count, hook) = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if opts.clear_first {
                guard.clear_first_count += 1;
            }
            if opts.force_zero_grace_yield {
                guard.zero_grace_step_count += 1;
            }
            guard.recorded.push(RecordedUiAction::FocusAndType {
                element_id: target.element.element_id.clone(),
                text: text.to_owned(),
                submit,
            });
            (guard.recorded.len(), guard.after_action_hook.clone())
        };
        if let Some(cb) = hook {
            cb(count);
        }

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
        self.press_element_with_options(
            target,
            UiStepExecOptions::default(),
            sensitive_policy,
            cancel_check,
        )
    }

    fn press_element_with_options(
        &self,
        target: &UiActionTarget,
        opts: UiStepExecOptions,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<PressElementOutcome, UiActionAbort> {
        let (_live_fg, _, _, press_method, _) = self.run_common_gates(
            target.pid,
            &target.app_name,
            target.bundle_id.as_deref(),
            &target.window_title,
            Some(&target.element),
            opts,
            sensitive_policy,
            cancel_check,
        )?;

        let (count, hook) = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if opts.force_zero_grace_yield {
                guard.zero_grace_step_count += 1;
            }
            guard.recorded.push(RecordedUiAction::PressElement {
                element_id: target.element.element_id.clone(),
            });
            (guard.recorded.len(), guard.after_action_hook.clone())
        };
        if let Some(cb) = hook {
            cb(count);
        }

        Ok(PressElementOutcome {
            method: press_method,
            element_id: target.element.element_id.clone(),
            app_name: target.app_name.clone(),
        })
    }

    fn submit_element(
        &self,
        target: &SubmitTarget,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<SubmitElementOutcome, UiActionAbort> {
        self.submit_element_with_options(
            target,
            UiStepExecOptions::default(),
            sensitive_policy,
            cancel_check,
        )
    }

    fn submit_element_with_options(
        &self,
        target: &SubmitTarget,
        opts: UiStepExecOptions,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<SubmitElementOutcome, UiActionAbort> {
        let (_live_fg, _, _, _, post_focus_secure) = self.run_common_gates(
            target.pid(),
            target.app_name(),
            target.bundle_id(),
            target.window_title(),
            target.as_element_target().map(|t| &t.element),
            opts,
            sensitive_policy,
            cancel_check,
        )?;

        if post_focus_secure {
            return Err(UiActionAbort::SecureFieldBlocked(
                "Post-focus Accessibility check detected AXSecureTextField; refusing submit_element."
                    .to_owned(),
            ));
        }

        let element_id = target.element_id().map(ToOwned::to_owned);
        let app_name = target.app_name().to_owned();

        let (count, hook) = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if opts.force_zero_grace_yield {
                guard.zero_grace_step_count += 1;
            }
            guard.recorded.push(RecordedUiAction::SubmitElement {
                element_id: element_id.clone(),
            });
            (guard.recorded.len(), guard.after_action_hook.clone())
        };
        if let Some(cb) = hook {
            cb(count);
        }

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
            in_web_area: false,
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

    #[test]
    fn high_1_post_approval_quiet_settle_allows_monotonic_growth_and_yields_on_regression_or_non_approval()
    {
        // Case 1: GUI click on "Allow" resets idle to 5ms, then grows monotonically to 410ms -> PASS!
        let probe1 = MockUiInputSafetyProbe::new_idle();
        probe1.set_mouse_buttons_held_for_polls(1);
        probe1.set_idle_sequence([Some(0.005), Some(0.150), Some(0.320), Some(0.410)]);
        let res1 = check_human_activity_yield_with_post_approval(
            &probe1,
            DEFAULT_HUMAN_ACTIVITY_YIELD_MS,
            true,
            Duration::from_millis(300),
            Duration::from_millis(1),
            None,
        );
        assert_eq!(res1, Ok(()));
        assert_eq!(probe1.idle_poll_count(), 4);

        // Case 2: GUI click on "Allow" -> 5ms -> 120ms -> 10ms (new physical event after approval!)
        // MUST immediately abort with YieldedToUserActivity without waiting for timeout!
        let probe2 = MockUiInputSafetyProbe::new_idle();
        probe2.set_idle_sequence([Some(0.005), Some(0.120), Some(0.010), Some(0.500)]);
        let res2 = check_human_activity_yield_with_post_approval(
            &probe2,
            DEFAULT_HUMAN_ACTIVITY_YIELD_MS,
            true,
            Duration::from_millis(300),
            Duration::from_millis(1),
            None,
        );
        assert_eq!(
            res2,
            Err(UiActionAbort::YieldedToUserActivity {
                idle_ms: 10,
                threshold_ms: 400,
            })
        );
        assert_eq!(probe2.idle_poll_count(), 3);

        // Case 3: Non-approval mode with idle_ms = 100ms MUST yield instantaneously in 1 poll (zero wait).
        let probe3 = MockUiInputSafetyProbe::new_idle();
        probe3.set_seconds_since_last_input(Some(0.100));
        let res3 = check_human_activity_yield_with_post_approval(
            &probe3,
            DEFAULT_HUMAN_ACTIVITY_YIELD_MS,
            false,
            Duration::from_millis(300),
            Duration::from_millis(1),
            None,
        );
        assert_eq!(
            res3,
            Err(UiActionAbort::YieldedToUserActivity {
                idle_ms: 100,
                threshold_ms: 400,
            })
        );
        assert_eq!(probe3.idle_poll_count(), 1);
    }

    #[test]
    fn medium_4_click_fallback_coordinate_drift_and_invalid_handle_detection() {
        let snap = Some(ScreenRect::new(200.0, 100.0, 100.0, 40.0)); // center (250, 120)

        // Small shift (10pt right, 6pt down -> ~11.66pt <= 80pt): uses live center (260, 126).
        let slight = Some(ScreenRect::new(210.0, 106.0, 100.0, 40.0));
        match evaluate_click_fallback_coordinate(snap, slight, MAX_CLICK_FALLBACK_DRIFT_PT) {
            ClickFallbackTarget::UseLiveCenter { x, y, drift_pt } => {
                assert!((x - 260.0).abs() < 1e-6);
                assert!((y - 126.0).abs() < 1e-6);
                assert!(drift_pt < 12.0);
            }
            other => panic!("expected UseLiveCenter, got {other:?}"),
        }

        // Exact boundary 80.0pt shift -> allowed.
        let boundary = Some(ScreenRect::new(280.0, 100.0, 100.0, 40.0)); // center (330, 120)
        assert!(matches!(
            evaluate_click_fallback_coordinate(snap, boundary, MAX_CLICK_FALLBACK_DRIFT_PT),
            ClickFallbackTarget::UseLiveCenter { .. }
        ));

        // Large drift (100pt > 80pt) -> rejected as Drifted!
        let far = Some(ScreenRect::new(300.0, 100.0, 100.0, 40.0)); // center (350, 120)
        assert!(matches!(
            evaluate_click_fallback_coordinate(snap, far, MAX_CLICK_FALLBACK_DRIFT_PT),
            ClickFallbackTarget::Drifted { drift_pt, max_drift_pt } if drift_pt > 99.0 && max_drift_pt == 80.0
        ));

        // Stale handle (live_frame = None) or zero-sized rect -> HandleInvalid!
        assert_eq!(
            evaluate_click_fallback_coordinate(snap, None, MAX_CLICK_FALLBACK_DRIFT_PT),
            ClickFallbackTarget::HandleInvalid
        );
        assert_eq!(
            evaluate_click_fallback_coordinate(
                snap,
                Some(ScreenRect::new(200.0, 100.0, 0.0, 40.0)),
                MAX_CLICK_FALLBACK_DRIFT_PT
            ),
            ClickFallbackTarget::HandleInvalid
        );
        assert_eq!(
            evaluate_click_fallback_coordinate(None, slight, MAX_CLICK_FALLBACK_DRIFT_PT),
            ClickFallbackTarget::HandleInvalid
        );
    }
}
