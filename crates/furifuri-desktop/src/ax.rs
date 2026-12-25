//! Cross-platform Accessibility (AX) semantic tree models, budget/sanitization guards,
//! [`AxReaderExecutor`] trait, and deterministic [`MockAxReaderExecutor`].
//!
//! All `cargo test` and `nsh test` suites inject [`MockAxReaderExecutor`] (or test
//! [`crate::StubAxReaderExecutor`]) so automated tests never invoke real macOS AX IPC
//! or pop TCC permission dialogs.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use furifuri_core::{ScreenRect, is_bidi_control};
use serde::{Deserialize, Serialize};

use crate::error::DesktopError;
use crate::sensitive_app::{ForegroundAppInfo, SensitiveAppPolicy};
use crate::ui_action::MAX_CLICK_FALLBACK_DRIFT_PT;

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

/// Maximum initial / renewed TTL (`60s`) before a cached `read_ui` snapshot is rejected
/// as `stale_snapshot` by mutating UI control tools.
pub const DEFAULT_AX_SNAPSHOT_MAX_AGE_MS: u64 = 60_000;

/// Absolute hard lifetime cap (`180s`) measured from the initial `read_ui` capture timestamp;
/// non-navigation renewals can never extend a snapshot beyond this ceiling.
pub const DEFAULT_AX_SNAPSHOT_HARD_CAP_MS: u64 = 180_000;

/// Maximum number of `(owner_task_id, snapshot_id)` snapshots retained in
/// [`SharedAxSnapshotCache`] before LRU eviction immediately releases oldest handles.
pub const DEFAULT_AX_SNAPSHOT_CACHE_CAPACITY: usize = 16;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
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
    /// Whether this element or any ancestor in its AX tree is an `AXWebArea` (web rendering
    /// container), marking the element as an external-content surface.
    #[serde(default)]
    pub in_web_area: bool,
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

/// Returns `true` when `role` or `subrole` designates an `AXWebArea` web rendering container
/// whose entire subtree should be marked `in_web_area = true`.
pub fn is_web_area_ax_role(role: &str, subrole: Option<&str>) -> bool {
    matches!(role.trim(), "AXWebArea" | "AXWebDialog")
        || subrole.is_some_and(|s| matches!(s.trim(), "AXWebArea" | "AXWebDialog"))
}

fn clean_app_match_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_ws = true;
    for ch in raw.chars() {
        if is_bidi_control(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        for lower in ch.to_lowercase() {
            out.push(lower);
        }
        prev_ws = false;
    }
    out.trim().to_owned()
}

fn matches_external_content_bundle_id(bid: &str) -> bool {
    if bid.is_empty() {
        return false;
    }
    const EXACT_OR_PREFIX_BUNDLES: &[&str] = &[
        // Browsers & WebViews
        "com.apple.safari",
        "com.google.chrome",
        "org.chromium.",
        "company.thebrowser.", // Arc & Dia
        "com.microsoft.edgemac",
        "org.mozilla.firefox",
        "org.mozilla.nightly",
        "org.mozilla.floorp",
        "org.mozilla.librewolf",
        "net.waterfox.",
        "org.torproject.torbrowser",
        "app.zen-browser.",
        "com.brave.browser",
        "com.operasoftware.opera",
        "com.vivaldi.vivaldi",
        "com.kagi.kagimacos", // Orion
        "com.duckduckgo.macos.browser",
        // IM / Social / Collaboration
        "com.tencent.xinwechat",
        "com.tencent.qq",
        "com.tencent.tim",
        "com.tencent.weworkmac",
        "com.tencent.meeting",
        "ru.keepcoder.telegram",
        "org.telegram.desktop",
        "com.tinyspeck.slackmacgap",
        "com.hnc.discord",
        "net.whatsapp.whatsapp",
        "com.electron.lark",
        "com.bytedance.lark",
        "com.alibaba.dingtalkmac",
        "com.microsoft.teams",
        "org.whispersystems.signal-desktop",
        "com.apple.mobilesms", // Messages
        "jp.naver.line.mac",
        "us.zoom.xos",
        "im.riot.app", // Element
        "mattermost.desktop",
        "cisco-systems.spark",
        "com.cisco.webexmeetingsapp",
        "com.skype.skype",
        // Mail clients
        "com.apple.mail",
        "com.microsoft.outlook",
        "org.mozilla.thunderbird",
        "com.readdle.smartemail-macos",
        "com.readdle.sparkdesktop",
        "com.mimestream.mimestream",
        "it.bloop.airmail",
        "io.canarymail.mac",
        "com.superhuman.electron",
        "com.tencent.foxmail",
        "com.netease.macmail",
        "ch.protonmail.desktop",
        "com.postbox-inc.postbox",
        "com.emclient.",
        "com.hey.app",
        // Electron / Web-hosted shells
        "com.electron.",
        "com.todesktop.",
        "notion.id",
        "md.obsidian",
        "com.linear",
        "com.figma.desktop",
        "com.spotify.client",
        "com.anthropic.claudefordesktop",
        "com.openai.chat",
    ];
    EXACT_OR_PREFIX_BUNDLES
        .iter()
        .any(|p| bid == *p || bid.starts_with(p))
        || bid.contains("electron")
        || bid.contains("webview")
        || bid.contains("msedgewebview")
}

fn matches_external_content_app_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let no_exe = name.strip_suffix(".exe").unwrap_or(name).trim();

    const EXACT_NAMES: &[&str] = &[
        // Browsers & WebViews
        "safari",
        "google chrome",
        "chrome",
        "chromium",
        "arc",
        "dia",
        "microsoft edge",
        "edge",
        "msedge",
        "firefox",
        "floorp",
        "librewolf",
        "waterfox",
        "tor browser",
        "brave",
        "brave browser",
        "opera",
        "vivaldi",
        "orion",
        "zen",
        "zen browser",
        "duckduckgo",
        "webview",
        "msedgewebview",
        // IM / Social / Collaboration
        "wechat",
        "微信",
        "wecom",
        "企业微信",
        "qq",
        "tim",
        "腾讯会议",
        "voov",
        "voov meeting",
        "telegram",
        "slack",
        "discord",
        "whatsapp",
        "lark",
        "feishu",
        "飞书",
        "dingtalk",
        "钉钉",
        "microsoft teams",
        "teams",
        "signal",
        "messages",
        "信息",
        "line",
        "zoom",
        "zoom.us",
        "element",
        "mattermost",
        "webex",
        "skype",
        // Mail clients
        "mail",
        "邮件",
        "microsoft outlook",
        "outlook",
        "thunderbird",
        "spark",
        "spark desktop",
        "mimestream",
        "airmail",
        "canary mail",
        "superhuman",
        "foxmail",
        "邮箱大师",
        "网易邮箱大师",
        "proton mail",
        "protonmail",
        "postbox",
        "em client",
        "hey",
        // Electron / web shells
        "notion",
        "obsidian",
        "linear",
        "figma",
        "spotify",
        "claude",
        "chatgpt",
        "electron",
    ];

    if EXACT_NAMES.contains(&name) || EXACT_NAMES.contains(&no_exe) {
        return true;
    }

    // Unambiguous multi-char substrings (never bare short tokens like "mail", "arc", "line", "qq").
    const SAFE_SUBSTRINGS: &[&str] = &[
        "safari",
        "chrome",
        "chromium",
        "microsoft edge",
        "firefox",
        "floorp",
        "librewolf",
        "waterfox",
        "tor browser",
        "vivaldi",
        "webview",
        "msedgewebview",
        "wechat",
        "微信",
        "腾讯会议",
        "voov meeting",
        "telegram",
        "discord",
        "whatsapp",
        "feishu",
        "飞书",
        "dingtalk",
        "钉钉",
        "mattermost",
        "webex",
        "skype",
        "thunderbird",
        "mimestream",
        "outlook",
        "foxmail",
        "邮箱大师",
        "protonmail",
        "proton mail",
        "postbox",
        "em client",
        "electron",
    ];
    if SAFE_SUBSTRINGS.iter().any(|kw| no_exe.contains(kw)) {
        return true;
    }

    // Also inspect embedded parenthesized bundle IDs or app names such as
    // `"Safari (com.apple.Safari)"` or `"Browser (org.mozilla.firefox)"`.
    let mut rest = name;
    while let Some(open_idx) = rest.find('(') {
        let after_open = &rest[open_idx + 1..];
        let Some(close_idx) = after_open.find(')') else {
            break;
        };
        let inside = after_open[..close_idx].trim();
        let inside_no_exe = inside.strip_suffix(".exe").unwrap_or(inside).trim();
        if matches_external_content_bundle_id(inside)
            || EXACT_NAMES.contains(&inside)
            || EXACT_NAMES.contains(&inside_no_exe)
        {
            return true;
        }
        rest = &after_open[close_idx + 1..];
    }

    if let Some((prefix, _)) = name.split_once('(') {
        let prefix = prefix.trim();
        let prefix_no_exe = prefix.strip_suffix(".exe").unwrap_or(prefix).trim();
        if EXACT_NAMES.contains(&prefix) || EXACT_NAMES.contains(&prefix_no_exe) {
            return true;
        }
    }

    false
}

/// Unified external-content source classifier used by `OpenAppTool` and all controlled UI tools
/// (`focus_and_type` / `press_element` / `submit_element` / `run_ui_sequence`):
/// - Returns `true` immediately when `in_web_area == true` (`AXWebArea` subtree);
/// - Fails closed (`true`) whenever `bundle_id` is missing or empty after sanitization so
///   unidentified / custom shells can never slip into the local-native `relaxed` fast path;
/// - Returns `true` for browsers, WebViews, IM/social/collab apps, mail clients, and common
///   Electron/web hosts;
/// - Returns `false` only for identified ordinary local native apps (Calculator, Notes, Finder,
///   Calendar, Clock, Preview, TextEdit, etc.).
pub fn is_external_content_app(
    bundle_id: Option<&str>,
    app_name: Option<&str>,
    in_web_area: bool,
) -> bool {
    if in_web_area {
        return true;
    }
    let Some(raw_bid) = bundle_id else {
        return true;
    };
    let bid = clean_app_match_text(raw_bid);
    if bid.is_empty() {
        return true;
    }
    if matches_external_content_bundle_id(&bid) || matches_external_content_app_name(&bid) {
        return true;
    }
    if let Some(raw_name) = app_name {
        let name = clean_app_match_text(raw_name);
        if matches_external_content_bundle_id(&name) || matches_external_content_app_name(&name) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
struct CachedAxSnapshotEntry {
    owner_task_id: String,
    snapshot: AxWindowSnapshot,
    first_captured_at_ms: u64,
    last_renewed_at_ms: u64,
    #[cfg(target_os = "macos")]
    handles: std::collections::HashMap<String, crate::macos_ax::OwnedAxElement>,
}

/// Thread-safe, owner-isolated LRU cache storing `(owner_task_id, snapshot_id)` Accessibility
/// snapshots produced by `read_ui`, their initial capture & bounded renewal timestamps, and
/// (on macOS) retained `HashMap<String, OwnedAxElement>` handle tables.
///
/// Security & lifecycle invariants:
/// - Snapshots are strictly isolated by `owner_task_id` (`turn_id`): mutating UI control tools
///   can only resolve snapshots owned by the current turn (cross-turn / missing / mismatched
///   IDs fail fast in preflight with zero approval prompts).
/// - Bounded LRU capacity (`capacity = 16` by default): eviction and [`Self::clear`] drop
///   entries immediately, releasing all macOS `OwnedAxElement` CoreFoundation references.
/// - Bounded TTL renewal: initial TTL is `60s`; same-window non-navigation successes with
///   unchanged `pid`/`window_title` and live drift `<= 80pt` can renew `60s`, strictly capped
///   at `180s` from `first_captured_at_ms`.
#[derive(Debug, Clone)]
pub struct SharedAxSnapshotCache {
    inner: Arc<Mutex<VecDeque<CachedAxSnapshotEntry>>>,
    capacity: usize,
}

impl Default for SharedAxSnapshotCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedAxSnapshotCache {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_AX_SNAPSHOT_CACHE_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(capacity.clamp(1, 64)))),
            capacity: capacity.clamp(1, 64),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Stores a snapshot under the unscoped default owner (`""`), primarily for backward-compatible
    /// read-only tests and helpers.
    pub fn store(&self, snapshot: AxWindowSnapshot) {
        self.store_for_owner_with_captured_at("", snapshot, now_unix_ms());
    }

    /// Stores a snapshot with an explicit timestamp under the unscoped default owner (`""`).
    pub fn store_with_captured_at(&self, snapshot: AxWindowSnapshot, captured_at_ms: u64) {
        self.store_for_owner_with_captured_at("", snapshot, captured_at_ms);
    }

    /// Stores a snapshot isolated to `owner_task_id` (`turn_id`) stamped with the current time.
    pub fn store_for_owner(&self, owner_task_id: &str, snapshot: AxWindowSnapshot) {
        self.store_for_owner_with_captured_at(owner_task_id, snapshot, now_unix_ms());
    }

    /// Stores a snapshot isolated to `owner_task_id` (`turn_id`) with an explicit capture time.
    pub fn store_for_owner_with_captured_at(
        &self,
        owner_task_id: &str,
        snapshot: AxWindowSnapshot,
        captured_at_ms: u64,
    ) {
        let owner = owner_task_id.trim().to_owned();
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|e| !(e.owner_task_id == owner && e.snapshot.snapshot_id == snapshot.snapshot_id));
        while guard.len() >= self.capacity {
            // Immediately drops evicted entry and any retained macOS OwnedAxElement handles.
            guard.pop_front();
        }
        guard.push_back(CachedAxSnapshotEntry {
            owner_task_id: owner,
            snapshot,
            first_captured_at_ms: captured_at_ms,
            last_renewed_at_ms: captured_at_ms,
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
        self.store_for_owner_with_handles("", snapshot, handles);
    }

    #[cfg(target_os = "macos")]
    pub fn store_for_owner_with_handles(
        &self,
        owner_task_id: &str,
        snapshot: AxWindowSnapshot,
        handles: std::collections::HashMap<String, crate::macos_ax::OwnedAxElement>,
    ) {
        let owner = owner_task_id.trim().to_owned();
        let now_ms = now_unix_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|e| !(e.owner_task_id == owner && e.snapshot.snapshot_id == snapshot.snapshot_id));
        while guard.len() >= self.capacity {
            guard.pop_front();
        }
        guard.push_back(CachedAxSnapshotEntry {
            owner_task_id: owner,
            snapshot,
            first_captured_at_ms: now_ms,
            last_renewed_at_ms: now_ms,
            handles,
        });
    }

    /// Returns the most recently stored snapshot across all owners.
    pub fn latest(&self) -> Option<AxWindowSnapshot> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .back()
            .map(|entry| entry.snapshot.clone())
    }

    /// Returns the most recently stored snapshot owned by `owner_task_id`.
    pub fn latest_for_owner(&self, owner_task_id: &str) -> Option<AxWindowSnapshot> {
        let owner = owner_task_id.trim();
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .find(|entry| entry.owner_task_id == owner)
            .map(|entry| entry.snapshot.clone())
    }

    pub fn captured_at_ms(&self) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .back()
            .map(|entry| entry.first_captured_at_ms)
    }

    #[cfg(target_os = "macos")]
    pub fn lookup_handle(
        &self,
        snapshot_id: &str,
        element_id: &str,
    ) -> Option<crate::macos_ax::OwnedAxElement> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard
            .iter()
            .rev()
            .find(|e| e.snapshot.snapshot_id == snapshot_id)?;
        entry.handles.get(element_id.trim()).cloned()
    }

    #[cfg(target_os = "macos")]
    pub fn lookup_handle_for_owner(
        &self,
        owner_task_id: &str,
        snapshot_id: &str,
        element_id: &str,
    ) -> Option<crate::macos_ax::OwnedAxElement> {
        let owner = owner_task_id.trim();
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard
            .iter()
            .rev()
            .find(|e| e.owner_task_id == owner && e.snapshot.snapshot_id == snapshot_id)?;
        entry.handles.get(element_id.trim()).cloned()
    }

    /// Immediately clears all cached snapshots and drops all macOS `OwnedAxElement` handles.
    pub fn clear(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    /// Removes all cached snapshots owned by `owner_task_id`, immediately dropping their handles.
    pub fn clear_owner(&self, owner_task_id: &str) {
        let owner = owner_task_id.trim();
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|e| e.owner_task_id != owner);
    }

    /// Read-only element lookup (used by `highlight_element`): searches by `expected_snapshot_id`
    /// if provided, otherwise latest snapshot.
    pub fn lookup_element(
        &self,
        element_id: &str,
        expected_snapshot_id: Option<&str>,
    ) -> Result<(String, AxElementSnapshot), (&'static str, String)> {
        self.lookup_element_for_owner(None, element_id, expected_snapshot_id)
    }

    /// Owner-aware read-only element lookup (used by `highlight_element`).
    pub fn lookup_element_for_owner(
        &self,
        owner_task_id: Option<&str>,
        element_id: &str,
        expected_snapshot_id: Option<&str>,
    ) -> Result<(String, AxElementSnapshot), (&'static str, String)> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_empty() {
            return Err((
                "snapshot_not_found",
                "No cached read_ui snapshot is available. Call read_ui first or supply an explicit rect."
                    .to_owned(),
            ));
        }

        let owner_filter = owner_task_id.map(str::trim).filter(|s| !s.is_empty());
        let snapshot = if let Some(expected) =
            expected_snapshot_id.map(str::trim).filter(|s| !s.is_empty())
        {
            if let Some(owner) = owner_filter {
                guard
                    .iter()
                    .rev()
                    .find(|e| e.owner_task_id == owner && e.snapshot.snapshot_id == expected)
                    .or_else(|| {
                        guard
                            .iter()
                            .rev()
                            .find(|e| e.snapshot.snapshot_id == expected)
                    })
                    .map(|e| e.snapshot.clone())
            } else {
                guard
                    .iter()
                    .rev()
                    .find(|e| e.snapshot.snapshot_id == expected)
                    .map(|e| e.snapshot.clone())
            }
            .ok_or_else(|| {
                let latest_id = guard
                    .back()
                    .map(|e| e.snapshot.snapshot_id.as_str())
                    .unwrap_or("none");
                (
                    "snapshot_mismatch",
                    format!(
                        "Requested snapshot_id `{expected}` does not match any cached snapshot (latest: `{latest_id}`)."
                    ),
                )
            })?
        } else if let Some(owner) = owner_filter {
            guard
                .iter()
                .rev()
                .find(|e| e.owner_task_id == owner)
                .or_else(|| guard.back())
                .map(|e| e.snapshot.clone())
                .ok_or_else(|| {
                    (
                        "snapshot_not_found",
                        "No cached read_ui snapshot is available. Call read_ui first.".to_owned(),
                    )
                })?
        } else {
            guard
                .back()
                .map(|e| e.snapshot.clone())
                .ok_or_else(|| {
                    (
                        "snapshot_not_found",
                        "No cached read_ui snapshot is available. Call read_ui first.".to_owned(),
                    )
                })?
        };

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
                    "Element `{target_id}` was not found in snapshot `{}`.",
                    snapshot.snapshot_id
                ),
            ));
        };
        Ok((snapshot.snapshot_id, elem))
    }

    fn check_entry_freshness(
        entry: &CachedAxSnapshotEntry,
        now_ms: u64,
        initial_ttl_ms: u64,
        hard_cap_ms: u64,
    ) -> Result<(), (&'static str, String)> {
        let total_age_ms = now_ms.saturating_sub(entry.first_captured_at_ms);
        if total_age_ms > hard_cap_ms {
            return Err((
                "stale_snapshot",
                format!(
                    "Cached read_ui snapshot `{}` exceeded absolute lifetime cap ({total_age_ms}ms > {hard_cap_ms}ms). Call read_ui again before acting.",
                    entry.snapshot.snapshot_id
                ),
            ));
        }
        let idle_age_ms = now_ms.saturating_sub(entry.last_renewed_at_ms);
        if idle_age_ms > initial_ttl_ms {
            return Err((
                "stale_snapshot",
                format!(
                    "Cached read_ui snapshot `{}` is stale ({idle_age_ms}ms > {initial_ttl_ms}ms). Call read_ui again before acting.",
                    entry.snapshot.snapshot_id
                ),
            ));
        }
        Ok(())
    }

    /// Strictly resolves `(owner_task_id, snapshot_id)` while enforcing sliding TTL (`initial_ttl_ms`)
    /// and absolute hard cap (`hard_cap_ms`). Rejects missing `snapshot_id`, cross-turn ownership,
    /// and expired snapshots with structured status codes.
    pub fn lookup_fresh_snapshot_for_owner_at_ms(
        &self,
        owner_task_id: &str,
        snapshot_id: &str,
        initial_ttl_ms: u64,
        hard_cap_ms: u64,
        now_ms: u64,
    ) -> Result<AxWindowSnapshot, (&'static str, String)> {
        let expected_id = snapshot_id.trim();
        if expected_id.is_empty() {
            return Err((
                "missing_snapshot_id",
                "Required parameter `snapshot_id` is missing or empty. Pass the snapshot_id returned by read_ui in the current turn."
                    .to_owned(),
            ));
        }
        let owner = owner_task_id.trim();
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());

        if let Some(entry) = guard
            .iter()
            .rev()
            .find(|e| e.owner_task_id == owner && e.snapshot.snapshot_id == expected_id)
        {
            Self::check_entry_freshness(entry, now_ms, initial_ttl_ms, hard_cap_ms)?;
            return Ok(entry.snapshot.clone());
        }

        // Distinguish cross-turn ownership mismatch from unknown/missing snapshot.
        if guard
            .iter()
            .any(|e| e.snapshot.snapshot_id == expected_id && e.owner_task_id != owner)
        {
            return Err((
                "snapshot_owner_mismatch",
                format!(
                    "Snapshot `{expected_id}` does not belong to the current turn (`{owner}`). Call read_ui again in the current turn."
                ),
            ));
        }

        if let Some(latest_own) = guard.iter().rev().find(|e| e.owner_task_id == owner) {
            return Err((
                "snapshot_mismatch",
                format!(
                    "Requested snapshot_id `{expected_id}` was not found in current turn (latest: `{}`).",
                    latest_own.snapshot.snapshot_id
                ),
            ));
        }

        Err((
            "snapshot_not_found",
            "No cached read_ui snapshot is available for the current turn. Call read_ui first."
                .to_owned(),
        ))
    }

    /// Strictly resolves `(owner_task_id, snapshot_id)` against wall-clock time.
    pub fn lookup_fresh_snapshot_for_owner(
        &self,
        owner_task_id: &str,
        snapshot_id: &str,
        initial_ttl_ms: u64,
        hard_cap_ms: u64,
    ) -> Result<AxWindowSnapshot, (&'static str, String)> {
        self.lookup_fresh_snapshot_for_owner_at_ms(
            owner_task_id,
            snapshot_id,
            initial_ttl_ms,
            hard_cap_ms,
            now_unix_ms(),
        )
    }

    /// Strictly resolves `(owner_task_id, snapshot_id, element_id)` with sliding TTL and 180s hard cap.
    pub fn lookup_fresh_element_for_owner_at_ms(
        &self,
        owner_task_id: &str,
        element_id: &str,
        snapshot_id: &str,
        initial_ttl_ms: u64,
        hard_cap_ms: u64,
        now_ms: u64,
    ) -> Result<(AxWindowSnapshot, AxElementSnapshot), (&'static str, String)> {
        let snapshot = self.lookup_fresh_snapshot_for_owner_at_ms(
            owner_task_id,
            snapshot_id,
            initial_ttl_ms,
            hard_cap_ms,
            now_ms,
        )?;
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
                    "Element `{target_id}` was not found in snapshot `{}`.",
                    snapshot.snapshot_id
                ),
            ));
        };
        Ok((snapshot, elem))
    }

    /// Strictly resolves `(owner_task_id, snapshot_id, element_id)` against wall-clock time.
    pub fn lookup_fresh_element_for_owner(
        &self,
        owner_task_id: &str,
        element_id: &str,
        snapshot_id: &str,
        initial_ttl_ms: u64,
        hard_cap_ms: u64,
    ) -> Result<(AxWindowSnapshot, AxElementSnapshot), (&'static str, String)> {
        self.lookup_fresh_element_for_owner_at_ms(
            owner_task_id,
            element_id,
            snapshot_id,
            initial_ttl_ms,
            hard_cap_ms,
            now_unix_ms(),
        )
    }

    /// Renews a cached snapshot's sliding TTL (`initial_ttl_ms`, default `60s`) up to its
    /// absolute hard cap (`hard_cap_ms`, default `180s` from `first_captured_at_ms`).
    ///
    /// Renewal is allowed ONLY when:
    /// - `!is_navigation_commit` (not a page-navigating or submit commit);
    /// - Entry `(owner_task_id, snapshot_id)` exists and is not already expired;
    /// - `observed_pid == snapshot.pid` and `observed_window_title == snapshot.window_title`;
    /// - `drift_pt` (when present) is finite and `<= MAX_CLICK_FALLBACK_DRIFT_PT` (`80pt`).
    #[allow(clippy::too_many_arguments)]
    pub fn renew_for_owner_at_ms(
        &self,
        owner_task_id: &str,
        snapshot_id: &str,
        observed_pid: i32,
        observed_window_title: &str,
        is_navigation_commit: bool,
        drift_pt: Option<f64>,
        initial_ttl_ms: u64,
        hard_cap_ms: u64,
        now_ms: u64,
    ) -> bool {
        if is_navigation_commit {
            return false;
        }
        if let Some(d) = drift_pt
            && (!d.is_finite() || d > MAX_CLICK_FALLBACK_DRIFT_PT)
        {
            return false;
        }
        let owner = owner_task_id.trim();
        let target_snap = snapshot_id.trim();
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(pos) = guard
            .iter()
            .rposition(|e| e.owner_task_id == owner && e.snapshot.snapshot_id == target_snap)
        else {
            return false;
        };

        let Some(entry) = guard.get(pos) else {
            return false;
        };
        if Self::check_entry_freshness(entry, now_ms, initial_ttl_ms, hard_cap_ms).is_err() {
            return false;
        }
        if entry.snapshot.pid != observed_pid || entry.snapshot.window_title != observed_window_title
        {
            return false;
        }

        let mut updated = guard.remove(pos).expect("pos verified by rposition");
        updated.last_renewed_at_ms = now_ms.max(updated.last_renewed_at_ms);
        guard.push_back(updated);
        true
    }

    /// Wall-clock wrapper around [`Self::renew_for_owner_at_ms`].
    #[allow(clippy::too_many_arguments)]
    pub fn renew_for_owner(
        &self,
        owner_task_id: &str,
        snapshot_id: &str,
        observed_pid: i32,
        observed_window_title: &str,
        is_navigation_commit: bool,
        drift_pt: Option<f64>,
        initial_ttl_ms: u64,
        hard_cap_ms: u64,
    ) -> bool {
        self.renew_for_owner_at_ms(
            owner_task_id,
            snapshot_id,
            observed_pid,
            observed_window_title,
            is_navigation_commit,
            drift_pt,
            initial_ttl_ms,
            hard_cap_ms,
            now_unix_ms(),
        )
    }

    /// Legacy unscoped fresh-snapshot lookup helper (retained for compatibility with existing
    /// unit tests targeting `""` owner).
    pub fn lookup_fresh_snapshot(
        &self,
        expected_snapshot_id: Option<&str>,
        max_age_ms: u64,
    ) -> Result<AxWindowSnapshot, (&'static str, String)> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.back() else {
            return Err((
                "snapshot_not_found",
                "No cached read_ui snapshot is available. Call read_ui first.".to_owned(),
            ));
        };
        Self::check_entry_freshness(entry, now_unix_ms(), max_age_ms, DEFAULT_AX_SNAPSHOT_HARD_CAP_MS)?;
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

    /// Legacy unscoped fresh-element lookup helper (retained for compatibility with existing
    /// unit tests targeting `""` owner).
    pub fn lookup_fresh_element(
        &self,
        element_id: &str,
        expected_snapshot_id: Option<&str>,
        max_age_ms: u64,
    ) -> Result<(AxWindowSnapshot, AxElementSnapshot), (&'static str, String)> {
        let snapshot = self.lookup_fresh_snapshot(expected_snapshot_id, max_age_ms)?;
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
        Ok((snapshot, elem))
    }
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
                    in_web_area: false,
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
                    in_web_area: false,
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

    pub fn current_snapshot(&self) -> AxWindowSnapshot {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot
            .clone()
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
