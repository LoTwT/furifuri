//! Cross-platform Accessibility (AX) semantic tree models, budget/sanitization guards,
//! [`AxReaderExecutor`] trait, and deterministic [`MockAxReaderExecutor`].
//!
//! All `cargo test` and `nsh test` suites inject [`MockAxReaderExecutor`] (or test
//! [`crate::StubAxReaderExecutor`]) so automated tests never invoke real macOS AX IPC
//! or pop TCC permission dialogs.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use furifuri_core::{ScreenRect, is_bidi_control};
use serde::{Deserialize, Serialize};

use crate::error::DesktopError;
use crate::sensitive_app::{ForegroundAppInfo, SensitiveAppPolicy};

/// Mandatory replacement value for any `AXSecureTextField` node.
pub const REDACTED_SECURE_VALUE: &str = "[REDACTED]";

/// Default end-to-end wall-clock budget for reading a frontmost window AX tree (`300ms`).
pub const DEFAULT_AX_MAX_DURATION: Duration = Duration::from_millis(300);

/// Default per-call Mach IPC messaging timeout passed to `AXUIElementSetMessagingTimeout` (`0.5s`).
pub const DEFAULT_AX_MESSAGING_TIMEOUT_SECS: f32 = 0.5;

/// Default maximum AX tree traversal depth (`10`).
pub const DEFAULT_AX_MAX_DEPTH: usize = 10;

/// Default maximum number of retained semantic UI elements per snapshot (`250`).
pub const DEFAULT_AX_MAX_NODES: usize = 250;

/// Bounded adaptive retry backoff intervals (ms) after enabling `AXManualAccessibility`
/// on an Electron/Chromium process for the first time.
pub const AX_MANUAL_WAKEUP_RETRY_DELAYS_MS: &[u64] = &[50, 100, 150];

/// Minimum interactive-element threshold below which on-demand `AXManualAccessibility`
/// wake-up and bounded retry are attempted.
pub const AX_SPARSE_INTERACTIVE_THRESHOLD: usize = 3;

/// Per-field character limits applied to every extracted AX string to prevent
/// prompt-bloating or maliciously oversized payloads.
pub const MAX_AX_APP_NAME_CHARS: usize = 128;
pub const MAX_AX_BUNDLE_ID_CHARS: usize = 160;
pub const MAX_AX_WINDOW_TITLE_CHARS: usize = 200;
pub const MAX_AX_ROLE_CHARS: usize = 64;
pub const MAX_AX_LABEL_CHARS: usize = 200;
pub const MAX_AX_VALUE_CHARS: usize = 400;
pub const MAX_AX_PLACEHOLDER_CHARS: usize = 160;
pub const MAX_AX_ACTION_CHARS: usize = 64;
pub const MAX_AX_ACTIONS_PER_ELEMENT: usize = 8;

/// Cooperative cancellation predicate checked throughout blocking AX traversal.
pub type CancelCheck = dyn Fn() -> bool + Send + Sync;

/// Read-only Accessibility permission status mirroring [`crate::ScreenCapturePermissionStatus`]
/// three-state semantics (`granted` / `denied` / `unsupported`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxPermissionStatus {
    Granted,
    Denied,
    Unsupported,
}

impl AxPermissionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Granted => "granted",
            Self::Denied => "denied",
            Self::Unsupported => "unsupported",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "granted" => Some(Self::Granted),
            "denied" => Some(Self::Denied),
            "unsupported" => Some(Self::Unsupported),
            _ => None,
        }
    }
}

/// Traversal & IPC latency budget guarding against unresponsive apps or huge DOM trees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AxReadBudget {
    pub max_duration: Duration,
    pub messaging_timeout_secs: f32,
    pub max_depth: usize,
    pub max_nodes: usize,
}

impl Default for AxReadBudget {
    fn default() -> Self {
        Self {
            max_duration: DEFAULT_AX_MAX_DURATION,
            messaging_timeout_secs: DEFAULT_AX_MESSAGING_TIMEOUT_SECS,
            max_depth: DEFAULT_AX_MAX_DEPTH,
            max_nodes: DEFAULT_AX_MAX_NODES,
        }
    }
}

impl AxReadBudget {
    /// Clamps budget parameters into safe, non-zero operational bounds.
    pub fn normalized(self) -> Self {
        let max_duration = self
            .max_duration
            .clamp(Duration::from_millis(10), Duration::from_secs(5));
        let messaging_timeout_secs = if self.messaging_timeout_secs.is_finite() {
            self.messaging_timeout_secs.clamp(0.05, 5.0)
        } else {
            DEFAULT_AX_MESSAGING_TIMEOUT_SECS
        };
        let max_depth = self.max_depth.clamp(1, 32);
        let max_nodes = self.max_nodes.clamp(1, 1000);
        Self {
            max_duration,
            messaging_timeout_secs,
            max_depth,
            max_nodes,
        }
    }
}

/// Semantic snapshot of a single pruned Accessibility element inside a window.
///
/// `frame` strictly uses macOS CoreGraphics / NSH global logical Point coordinates
/// (primary display top-left `(0, 0)`, `+y` downward, negative coords allowed on
/// left/top secondary displays), 100% isomorphic to [`furifuri_core::ScreenCaptureMeta`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxElementSnapshot {
    pub element_id: String,
    pub role: String,
    #[serde(default)]
    pub subrole: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub placeholder: Option<String>,
    #[serde(default)]
    pub frame: Option<ScreenRect>,
    pub enabled: bool,
    pub focused: bool,
    pub is_secure: bool,
    pub is_editable: bool,
    #[serde(default)]
    pub actions: Vec<String>,
}

/// Semantic snapshot of the frontmost application window's Accessibility tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxWindowSnapshot {
    pub snapshot_id: String,
    pub pid: i32,
    pub app_name: String,
    #[serde(default)]
    pub bundle_id: Option<String>,
    pub window_title: String,
    #[serde(default)]
    pub window_frame: Option<ScreenRect>,
    pub truncated: bool,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub elements: Vec<AxElementSnapshot>,
}

/// Platform-neutral read-only Accessibility semantic tree executor.
pub trait AxReaderExecutor: Send + Sync {
    /// Zero-prompt read-only check of OS Accessibility permission (`AXIsProcessTrusted()`).
    fn permission_status(&self) -> AxPermissionStatus;

    /// Explicitly requests OS Accessibility permission (`AXIsProcessTrustedWithOptions({prompt: true})`).
    /// MUST only be invoked from an explicit user action or CLI `--request-permission`.
    fn request_permission(&self) -> bool;

    /// Reads the current frontmost window's pruned semantic AX tree within `budget`.
    fn read_frontmost_window_tree(
        &self,
        budget: &AxReadBudget,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<AxWindowSnapshot, DesktopError>;

    /// Transfers retained macOS `OwnedAxElement` handles captured during `read_frontmost_window_tree`
    /// into [`crate::SharedAxSnapshotCache`] so clearing the cache immediately releases all CF handles.
    #[cfg(target_os = "macos")]
    fn take_snapshot_handles(
        &self,
        _snapshot_id: &str,
    ) -> Option<std::collections::HashMap<String, crate::macos_ax::OwnedAxElement>> {
        None
    }
}

/// Returns the default platform [`AxReaderExecutor`] (`MacOsAxReaderExecutor` on macOS,
/// clean zero-warning [`crate::StubAxReaderExecutor`] on non-macOS targets).
pub fn default_ax_reader_executor() -> Arc<dyn AxReaderExecutor> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(crate::macos_ax::MacOsAxReaderExecutor::new())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(crate::stub_ax::StubAxReaderExecutor)
    }
}

/// Strips Unicode BiDi direction controls (`furifuri_core::is_bidi_control`), replaces
/// ASCII/Unicode control characters with spaces, collapses whitespace, and caps output
/// strictly to `<= max_chars` Unicode scalar values.
pub fn sanitize_ax_text(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let cleaned: String = raw
        .chars()
        .filter(|&c| !is_bidi_control(c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let compact = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = compact.chars().count();
    if count <= max_chars {
        return compact;
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out = String::new();
    for ch in compact.chars().take(max_chars - 1) {
        out.push(ch);
    }
    out.push('…');
    out
}

pub(crate) fn sanitize_optional_ax_text(raw: Option<&str>, max_chars: usize) -> Option<String> {
    raw.map(|s| sanitize_ax_text(s, max_chars))
        .filter(|s| !s.is_empty())
}

/// Returns `true` when `role` or `subrole` designates a macOS secure password field.
pub fn is_secure_ax_role(role: &str, subrole: Option<&str>) -> bool {
    role.trim() == "AXSecureTextField"
        || subrole.is_some_and(|s| s.trim() == "AXSecureTextField")
}

/// Returns `true` when `subrole` identifies a standard macOS window traffic-light /
/// chrome frame button (`AXCloseButton`, `AXMinimizeButton`, `AXZoomButton`,
/// `AXFullScreenButton`), which should not count as application content interactive nodes.
pub fn is_window_traffic_light_subrole(subrole: Option<&str>) -> bool {
    matches!(
        subrole.map(str::trim),
        Some("AXCloseButton" | "AXMinimizeButton" | "AXZoomButton" | "AXFullScreenButton")
    )
}

/// Counts interactive, editable, or secure semantic elements in a snapshot while excluding
/// standard macOS window frame traffic-light buttons so sparse Electron/Chromium shells
/// properly trigger `AXManualAccessibility` wake-up and backoff resampling.
pub fn count_interactive_elements(elements: &[AxElementSnapshot]) -> usize {
    elements
        .iter()
        .filter(|e| {
            !is_window_traffic_light_subrole(e.subrole.as_deref())
                && (is_interactive_ax_role(&e.role) || e.is_editable || e.is_secure)
        })
        .count()
}

/// Decides whether an AX scan should enter bounded `AXManualAccessibility` backoff retry:
/// - Always when non-chrome interactive count is below [`AX_SPARSE_INTERACTIVE_THRESHOLD`];
/// - Also for newly awakened Chromium/Electron windows that have not yet exposed an
///   `AXWebArea` / `AXDocument` node even if native toolbar buttons are already present.
pub fn should_retry_manual_accessibility(
    is_web_app: bool,
    newly_awakened: bool,
    interactive_count: usize,
    saw_web_area: bool,
) -> bool {
    interactive_count < AX_SPARSE_INTERACTIVE_THRESHOLD
        || (is_web_app && newly_awakened && !saw_web_area)
}

/// Returns `true` for interactive Accessibility roles that should be retained in the
/// pruned semantic tree.
pub fn is_interactive_ax_role(role: &str) -> bool {
    matches!(
        role.trim(),
        "AXButton"
            | "AXLink"
            | "AXTextField"
            | "AXTextArea"
            | "AXSecureTextField"
            | "AXSearchField"
            | "AXComboBox"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXPopUpButton"
            | "AXMenuButton"
            | "AXMenuItem"
            | "AXTab"
            | "AXTabButton"
            | "AXSlider"
            | "AXIncrementor"
            | "AXSwitch"
            | "AXDisclosureTriangle"
            | "AXSegmentedControl"
            | "AXColorWell"
    )
}

/// Returns `true` for roles whose `AXValue` carries meaningful textual or control state
/// (and which are safe to read when NOT secure).
pub fn role_supports_semantic_value(role: &str) -> bool {
    matches!(
        role.trim(),
        "AXTextField"
            | "AXTextArea"
            | "AXSearchField"
            | "AXComboBox"
            | "AXStaticText"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXPopUpButton"
            | "AXSlider"
            | "AXIncrementor"
            | "AXSwitch"
            | "AXProgressIndicator"
            | "AXValueIndicator"
            | "AXTab"
            | "AXTabButton"
    )
}

/// Returns `true` for roles where checking `AXUIElementIsAttributeSettable("AXValue")`
/// is meaningful to determine `is_editable`.
pub fn role_may_be_editable(role: &str) -> bool {
    matches!(
        role.trim(),
        "AXTextField" | "AXTextArea" | "AXSearchField" | "AXComboBox" | "AXSecureTextField"
    )
}

/// Decides whether an AX node carries semantic or interactive value and should be kept
/// in the pruned tree (filtering out empty structural layout containers).
#[allow(clippy::too_many_arguments)]
pub fn should_retain_ax_node(
    role: &str,
    subrole: Option<&str>,
    label: Option<&str>,
    value: Option<&str>,
    placeholder: Option<&str>,
    is_editable: bool,
    is_secure: bool,
    has_meaningful_actions: bool,
) -> bool {
    let role = role.trim();
    if role.is_empty() || matches!(role, "AXApplication" | "AXWindow") {
        return false;
    }

    if is_secure || is_secure_ax_role(role, subrole) || is_editable {
        return true;
    }

    let has_text = label.is_some_and(|s| !s.is_empty())
        || value.is_some_and(|s| !s.is_empty())
        || placeholder.is_some_and(|s| !s.is_empty());

    if is_interactive_ax_role(role) {
        return true;
    }

    // Pure layout/structural wrappers are pruned unless they explicitly act as a labeled
    // clickable element (common in Electron / Chromium / web DOMs).
    let is_structural_container = matches!(
        role,
        "AXGroup"
            | "AXScrollArea"
            | "AXSplitGroup"
            | "AXSplitter"
            | "AXLayoutArea"
            | "AXLayoutItem"
            | "AXGenericElement"
            | "AXUnknown"
            | "AXList"
            | "AXTable"
            | "AXOutline"
            | "AXColumn"
            | "AXWebArea"
            | "AXToolbar"
            | "AXTabGroup"
            | "AXSheet"
            | "AXDrawer"
            | "AXGrowArea"
            | "AXRuler"
            | "AXScrollBar"
    );

    if is_structural_container {
        return label.is_some_and(|s| !s.is_empty()) && has_meaningful_actions;
    }

    // Semantic display / row / cell / heading / image nodes are kept only when non-empty.
    has_text
}

/// Heuristic identifying Chromium / Electron / WebView applications where macOS requires
/// setting `AXManualAccessibility = true` on the app element to populate web DOM AX trees.
pub fn is_chromium_or_electron_app(bundle_id: Option<&str>, app_name: Option<&str>) -> bool {
    if let Some(bid) = bundle_id.map(|s| s.trim().to_ascii_lowercase()) {
        const PREFIXES: &[&str] = &[
            "com.google.chrome",
            "org.chromium.",
            "com.microsoft.edgemac",
            "com.brave.browser",
            "com.vivaldi.vivaldi",
            "company.thebrowser.browser",
            "com.microsoft.vscode",
            "com.todesktop.",
            "com.electron.",
            "com.tinyspeck.slackmacgap",
            "com.hnc.discord",
            "notion.id",
            "md.obsidian",
            "com.linear",
            "com.figma.desktop",
            "com.spotify.client",
            "com.cursor.",
            "com.anthropic.claudefordesktop",
            "com.openai.chat",
        ];
        if PREFIXES.iter().any(|p| bid.starts_with(p)) || bid.contains("electron") {
            return true;
        }
    }

    if let Some(name) = app_name.map(|s| s.trim().to_lowercase()) {
        const KEYWORDS: &[&str] = &[
            "chrome",
            "chromium",
            "microsoft edge",
            "brave",
            "arc",
            "visual studio code",
            "vs code",
            "cursor",
            "slack",
            "discord",
            "notion",
            "obsidian",
            "figma",
            "linear",
            "electron",
            "spotify",
            "feishu",
            "lark",
            "飞书",
            "dingtalk",
            "钉钉",
        ];
        if KEYWORDS.iter().any(|kw| name.contains(kw)) {
            return true;
        }
    }

    false
}

/// Enforces mandatory `AXSecureTextField` redaction (`"[REDACTED]"`) and strips BiDi/control
/// characters plus enforces safe length caps on every text field of `elem`.
pub fn sanitize_ax_element(mut elem: AxElementSnapshot) -> AxElementSnapshot {
    elem.role = sanitize_ax_text(&elem.role, MAX_AX_ROLE_CHARS);
    elem.subrole = sanitize_optional_ax_text(elem.subrole.as_deref(), MAX_AX_ROLE_CHARS);
    elem.label = sanitize_optional_ax_text(elem.label.as_deref(), MAX_AX_LABEL_CHARS);
    elem.placeholder =
        sanitize_optional_ax_text(elem.placeholder.as_deref(), MAX_AX_PLACEHOLDER_CHARS);

    let secure = elem.is_secure || is_secure_ax_role(&elem.role, elem.subrole.as_deref());
    elem.is_secure = secure;
    if secure {
        elem.value = Some(REDACTED_SECURE_VALUE.to_owned());
    } else {
        elem.value = sanitize_optional_ax_text(elem.value.as_deref(), MAX_AX_VALUE_CHARS);
    }

    elem.actions = elem
        .actions
        .into_iter()
        .map(|a| sanitize_ax_text(&a, MAX_AX_ACTION_CHARS))
        .filter(|a| !a.is_empty())
        .take(MAX_AX_ACTIONS_PER_ELEMENT)
        .collect();

    elem
}

/// Sanitizes an entire [`AxWindowSnapshot`] (including `AXSecureTextField` masking, BiDi &
/// control-char stripping, per-field caps, and `max_nodes` truncation).
pub fn sanitize_ax_snapshot(mut snapshot: AxWindowSnapshot, max_nodes: usize) -> AxWindowSnapshot {
    snapshot.app_name = sanitize_ax_text(&snapshot.app_name, MAX_AX_APP_NAME_CHARS);
    snapshot.bundle_id =
        sanitize_optional_ax_text(snapshot.bundle_id.as_deref(), MAX_AX_BUNDLE_ID_CHARS);
    snapshot.window_title = sanitize_ax_text(&snapshot.window_title, MAX_AX_WINDOW_TITLE_CHARS);

    if snapshot.elements.len() > max_nodes {
        snapshot.elements.truncate(max_nodes);
        snapshot.truncated = true;
    }

    for (idx, elem) in snapshot.elements.iter_mut().enumerate() {
        let mut cleaned = sanitize_ax_element(elem.clone());
        if cleaned.element_id.trim().is_empty() {
            cleaned.element_id = format!("#{}", idx + 1);
        } else {
            cleaned.element_id = sanitize_ax_text(&cleaned.element_id, 32);
        }
        *elem = cleaned;
    }

    snapshot
}

/// Generates a process-unique monotonic snapshot ID (e.g. `"ax-1"`).
pub fn next_ax_snapshot_id() -> String {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("ax-{seq}")
}

#[derive(Debug)]
struct MockAxState {
    permission: AxPermissionStatus,
    grant_on_request: bool,
    snapshot: AxWindowSnapshot,
    simulated_delay: Duration,
    failure: Option<DesktopError>,
    sensitive_policy: SensitiveAppPolicy,
    last_budget: Option<AxReadBudget>,
}

/// Thread-safe, deterministic in-memory [`AxReaderExecutor`] for unit and integration tests.
#[derive(Debug)]
pub struct MockAxReaderExecutor {
    state: Mutex<MockAxState>,
    read_calls: AtomicUsize,
    completed_read_calls: AtomicUsize,
    request_calls: AtomicUsize,
}

impl Default for MockAxReaderExecutor {
    fn default() -> Self {
        Self::new(AxPermissionStatus::Granted)
    }
}

impl MockAxReaderExecutor {
    /// Creates a mock AX reader seeded with a representative non-sensitive application window.
    pub fn new(permission: AxPermissionStatus) -> Self {
        let snapshot = AxWindowSnapshot {
            snapshot_id: "ax-mock-1".to_owned(),
            pid: 4242,
            app_name: "Safari".to_owned(),
            bundle_id: Some("com.apple.Safari".to_owned()),
            window_title: "Furifuri Docs".to_owned(),
            window_frame: Some(ScreenRect::new(100.0, 60.0, 1200.0, 800.0)),
            truncated: false,
            elapsed_ms: 12,
            elements: vec![
                AxElementSnapshot {
                    element_id: "#1".to_owned(),
                    role: "AXTextField".to_owned(),
                    subrole: None,
                    label: Some("Address and Search".to_owned()),
                    value: Some("https://example.com".to_owned()),
                    placeholder: Some("Search or enter website name".to_owned()),
                    frame: Some(ScreenRect::new(260.0, 96.0, 680.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: true,
                    actions: vec!["AXConfirm".to_owned()],
                },
                AxElementSnapshot {
                    element_id: "#2".to_owned(),
                    role: "AXButton".to_owned(),
                    subrole: None,
                    label: Some("Reload".to_owned()),
                    value: None,
                    placeholder: None,
                    frame: Some(ScreenRect::new(950.0, 96.0, 28.0, 28.0)),
                    enabled: true,
                    focused: false,
                    is_secure: false,
                    is_editable: false,
                    actions: vec!["AXPress".to_owned()],
                },
            ],
        };
        Self {
            state: Mutex::new(MockAxState {
                permission,
                grant_on_request: true,
                snapshot,
                simulated_delay: Duration::ZERO,
                failure: None,
                sensitive_policy: SensitiveAppPolicy::default(),
                last_budget: None,
            }),
            read_calls: AtomicUsize::new(0),
            completed_read_calls: AtomicUsize::new(0),
            request_calls: AtomicUsize::new(0),
        }
    }

    pub fn set_permission(&self, status: AxPermissionStatus) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .permission = status;
    }

    pub fn set_grant_on_request(&self, grant: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .grant_on_request = grant;
    }

    pub fn set_snapshot(&self, snapshot: AxWindowSnapshot) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot = snapshot;
    }

    pub fn set_simulated_delay(&self, delay: Duration) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .simulated_delay = delay;
    }

    pub fn set_failure(&self, failure: Option<DesktopError>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .failure = failure;
    }

    pub fn set_sensitive_policy(&self, policy: SensitiveAppPolicy) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sensitive_policy = policy;
    }

    pub fn read_call_count(&self) -> usize {
        self.read_calls.load(Ordering::SeqCst)
    }

    pub fn completed_read_call_count(&self) -> usize {
        self.completed_read_calls.load(Ordering::SeqCst)
    }

    pub fn request_permission_call_count(&self) -> usize {
        self.request_calls.load(Ordering::SeqCst)
    }

    pub fn last_budget(&self) -> Option<AxReadBudget> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last_budget
    }
}

impl AxReaderExecutor for MockAxReaderExecutor {
    fn permission_status(&self) -> AxPermissionStatus {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .permission
    }

    fn request_permission(&self) -> bool {
        self.request_calls.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match guard.permission {
            AxPermissionStatus::Granted => true,
            AxPermissionStatus::Unsupported => false,
            AxPermissionStatus::Denied => {
                if guard.grant_on_request {
                    guard.permission = AxPermissionStatus::Granted;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn read_frontmost_window_tree(
        &self,
        budget: &AxReadBudget,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<AxWindowSnapshot, DesktopError> {
        struct CompletionGuard<'a>(&'a AtomicUsize);
        impl Drop for CompletionGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let _done = CompletionGuard(&self.completed_read_calls);
        self.read_calls.fetch_add(1, Ordering::SeqCst);

        let budget = budget.normalized();
        let (permission, delay, failure, snapshot, sensitive_policy) = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.last_budget = Some(budget);
            (
                guard.permission,
                guard.simulated_delay,
                guard.failure.clone(),
                guard.snapshot.clone(),
                guard.sensitive_policy.clone(),
            )
        };

        if !delay.is_zero() {
            let step = Duration::from_millis(10);
            let mut waited = Duration::ZERO;
            while waited < delay {
                if cancel_check.is_some_and(|check| check()) {
                    return Err(DesktopError::TimedOut(
                        "mock AX tree read cancelled".to_owned(),
                    ));
                }
                let slice = (delay - waited).min(step);
                std::thread::sleep(slice);
                waited += slice;
                if waited >= budget.max_duration {
                    break;
                }
            }
            if cancel_check.is_some_and(|check| check()) {
                return Err(DesktopError::TimedOut(
                    "mock AX tree read cancelled".to_owned(),
                ));
            }
        }

        if let Some(err) = failure {
            return Err(err);
        }

        match permission {
            AxPermissionStatus::Denied => {
                return Err(DesktopError::PermissionRequired(
                    "macOS Accessibility permission is not granted.".to_owned(),
                ));
            }
            AxPermissionStatus::Unsupported => {
                return Err(DesktopError::UnsupportedPlatform(
                    "Accessibility tree reading is unsupported on this platform.".to_owned(),
                ));
            }
            AxPermissionStatus::Granted => {}
        }

        let fg = ForegroundAppInfo {
            pid: Some(snapshot.pid),
            app_name: Some(snapshot.app_name.clone()),
            bundle_id: snapshot.bundle_id.clone(),
            window_title: Some(snapshot.window_title.clone()),
        };
        if let Some(blocked) = sensitive_policy.check(&fg) {
            return Err(DesktopError::SensitiveAppBlocked(blocked));
        }

        let mut cleaned = sanitize_ax_snapshot(snapshot, budget.max_nodes);
        if !delay.is_zero() && delay >= budget.max_duration {
            cleaned.truncated = true;
        }
        Ok(cleaned)
    }
}
