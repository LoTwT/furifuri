//! Testable [`DesktopActionExecutor`] abstraction and in-memory [`MockDesktopExecutor`].
//!
//! All unit tests, integration tests, and headless E2E suites inject [`MockDesktopExecutor`]
//! so `cargo test` and `nsh test` never launch real desktop applications, browsers, or Finder.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::app_index::AppEntry;
use crate::error::DesktopActionError;

/// Polling interval for `isTerminated()` confirmation after a gentle `terminate()` request.
pub const QUIT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Maximum number of `50ms` polling steps (`400ms` total) before reporting
/// `quit_requested_pending_app`.
pub const QUIT_POLL_MAX_STEPS: usize = 8;

/// Furifuri's own application bundle identifier (hardcoded self-protection).
pub const FURIFURI_BUNDLE_ID: &str = "dev.eruoo.furifuri";

/// Unbypassable macOS core system bundle identifiers that `quit_app` must never terminate.
pub const PROTECTED_CORE_BUNDLE_IDS: &[&str] = &[
    "com.apple.finder",
    "com.apple.dock",
    "com.apple.loginwindow",
    "com.apple.WindowServer",
    "com.apple.SystemUIServer",
    "com.apple.ControlCenter",
    "com.apple.NotificationCenter",
];

/// Metadata for a currently running desktop application eligible for `quit_app` resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningAppEntry {
    pub pid: i32,
    pub entry: AppEntry,
    #[serde(default)]
    pub is_accessory: bool,
}

impl RunningAppEntry {
    pub fn new(pid: i32, entry: AppEntry) -> Self {
        Self {
            pid,
            entry,
            is_accessory: false,
        }
    }

    pub fn accessory(pid: i32, entry: AppEntry) -> Self {
        Self {
            pid,
            entry,
            is_accessory: true,
        }
    }
}

/// Process-identity snapshot used to enforce the unbypassable `quit_app` blacklist
/// (self process, self bundle ID, and full ancestor PID chain up to PID 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedProcessContext {
    pub self_pid: i32,
    pub self_bundle_id: Option<String>,
    pub ancestor_pids: HashSet<i32>,
}

impl Default for ProtectedProcessContext {
    fn default() -> Self {
        Self {
            self_pid: std::process::id() as i32,
            self_bundle_id: None,
            ancestor_pids: HashSet::new(),
        }
    }
}

/// Outcome of a gentle `quit_app` request (`NSRunningApplication::terminate` + `400ms` poll).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitAppOutcome {
    /// Target process confirmed terminated within the polling window.
    Terminated,
    /// Gentle termination request was accepted, but the app is still alive after 400ms
    /// (for example displaying a save-confirmation modal dialog).
    PendingAppConfirmation,
    /// Target process had already exited before termination was requested.
    AlreadyNotRunning,
}

/// Returns `true` when `bundle_id` matches one of the hardcoded macOS core system bundles.
pub fn is_protected_core_bundle_id(bundle_id: &str) -> bool {
    let trimmed = bundle_id.trim();
    !trimmed.is_empty()
        && PROTECTED_CORE_BUNDLE_IDS
            .iter()
            .any(|id| trimmed.eq_ignore_ascii_case(id))
}

/// Returns `true` when `path` resides under `/System/Library/CoreServices/`.
pub fn is_core_services_path(path: &Path) -> bool {
    let core_root = Path::new("/System/Library/CoreServices");
    if path.starts_with(core_root) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        if canon.starts_with(core_root) {
            return true;
        }
        if let Ok(canon_root) = std::fs::canonicalize(core_root)
            && canon.starts_with(canon_root)
        {
            return true;
        }
    }
    false
}

/// Returns `true` when `app_path` is a top-level user `.app` bundle under `/Applications/`
/// or `~/Applications/` (and not a nested helper inside another `.app/Contents/...` or a
/// CoreServices system bundle). Used on macOS to include legitimate menu-bar/utility
/// `NSApplicationActivationPolicy::Accessory` apps (such as Mole) in `list_running_apps`.
pub fn is_user_applications_accessory_bundle(app_path: &Path, home: Option<&Path>) -> bool {
    let is_app = app_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
    if !is_app || is_core_services_path(app_path) {
        return false;
    }

    // Reject helper `.app` bundles nested inside another `.app/Contents/...` directory.
    if let Some(parent) = app_path.parent() {
        for ancestor in parent.ancestors() {
            if ancestor
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            {
                return false;
            }
        }
    }

    let mut allowed_roots = vec![PathBuf::from("/Applications")];
    if let Some(home_dir) = home.filter(|p| !p.as_os_str().is_empty()) {
        allowed_roots.push(home_dir.join("Applications"));
    }

    let canon_path = std::fs::canonicalize(app_path).ok();
    for root in &allowed_roots {
        if app_path.starts_with(root) {
            return true;
        }
        if let Some(ref cp) = canon_path {
            if cp.starts_with(root) {
                return true;
            }
            if let Ok(canon_root) = std::fs::canonicalize(root)
                && cp.starts_with(canon_root)
            {
                return true;
            }
        }
    }
    false
}

/// Checks whether a running application hits the unbypassable `quit_app` protection blacklist.
///
/// Returns `Some(reason_code)` when termination MUST be refused:
/// 1. Furifuri itself (`pid == self_pid` or matching self/Furifuri bundle ID);
/// 2. Any ancestor process PID (protects the host terminal / IDE / launcher running `nsh dev`);
/// 3. macOS core system bundle IDs or any bundle under `/System/Library/CoreServices/`.
pub fn is_protected_running_app(
    target: &RunningAppEntry,
    ctx: &ProtectedProcessContext,
) -> Option<&'static str> {
    if target.pid == ctx.self_pid {
        return Some("self_process");
    }
    let bundle_id = target.entry.bundle_id.trim();
    if !bundle_id.is_empty() {
        if bundle_id.eq_ignore_ascii_case(FURIFURI_BUNDLE_ID) {
            return Some("self_bundle");
        }
        if let Some(self_bid) = ctx
            .self_bundle_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && bundle_id.eq_ignore_ascii_case(self_bid)
        {
            return Some("self_bundle");
        }
    }
    if ctx.ancestor_pids.contains(&target.pid) {
        return Some("ancestor_process");
    }
    if is_protected_core_bundle_id(bundle_id) {
        return Some("macos_core_system_bundle");
    }
    if is_core_services_path(&target.entry.app_path) {
        return Some("macos_core_services_path");
    }
    None
}

/// Fallback check when `app_query` directly references a protected core macOS system process
/// or Furifuri itself (even if that daemon runs with `Prohibited` activation policy and is
/// omitted from regular running app listings).
pub fn is_protected_query(query: &str, ctx: &ProtectedProcessContext) -> Option<&'static str> {
    let normalized = query.trim().to_lowercase();
    if normalized.is_empty() {
        return None;
    }
    if normalized == "furifuri" || normalized == FURIFURI_BUNDLE_ID {
        return Some("self_bundle");
    }
    if let Some(self_bid) = ctx
        .self_bundle_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && normalized == self_bid.to_lowercase()
    {
        return Some("self_bundle");
    }
    if is_protected_core_bundle_id(&normalized)
        || matches!(
            normalized.as_str(),
            "finder"
                | "访达"
                | "dock"
                | "程序坞"
                | "loginwindow"
                | "windowserver"
                | "systemuiserver"
                | "controlcenter"
                | "control center"
                | "控制中心"
                | "notificationcenter"
                | "notification center"
                | "通知中心"
        )
    {
        return Some("macos_core_system_bundle");
    }
    None
}

/// Platform-neutral executor for deterministic desktop actions.
pub trait DesktopActionExecutor: Send + Sync {
    /// Lists locally indexed desktop applications for internal `open_app` resolution.
    fn list_indexed_apps(&self) -> Result<Vec<AppEntry>, DesktopActionError>;

    /// Lists currently running desktop applications eligible for `quit_app` resolution.
    fn list_running_apps(&self) -> Result<Vec<RunningAppEntry>, DesktopActionError>;

    /// Returns the process identity & ancestor chain protected from `quit_app`.
    fn protected_process_context(&self) -> ProtectedProcessContext {
        ProtectedProcessContext::default()
    }

    /// Launches a verified [`AppEntry`] resolved from the local application index.
    fn launch_app(&self, entry: &AppEntry) -> Result<(), DesktopActionError>;

    /// Gently requests a running application to quit (never force-terminates) and polls for
    /// exit up to `400ms` while checking `cancel_check` on each step.
    fn quit_app(
        &self,
        target: &RunningAppEntry,
        cancel_check: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<QuitAppOutcome, DesktopActionError>;

    /// Opens a pre-validated `http://` or `https://` URL in the user's default browser.
    fn open_url(&self, normalized_url: &str) -> Result<(), DesktopActionError>;

    /// Highlights an existing local path in the OS file viewer (Finder on macOS) without
    /// executing the file.
    fn reveal_path(&self, path: &Path) -> Result<(), DesktopActionError>;
}

/// Returns the default platform [`DesktopActionExecutor`] (`MacOsDesktopExecutor` on macOS,
/// clean compile-time stub on other targets).
pub fn default_desktop_executor() -> Arc<dyn DesktopActionExecutor> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(crate::macos::MacOsDesktopExecutor::new())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(crate::stub::StubDesktopExecutor)
    }
}

/// Recorded invocation captured by [`MockDesktopExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedDesktopAction {
    LaunchApp(AppEntry),
    QuitApp(RunningAppEntry),
    OpenUrl(String),
    RevealPath(PathBuf),
}

#[derive(Debug)]
struct MockDesktopState {
    apps: Vec<AppEntry>,
    running_apps: Vec<RunningAppEntry>,
    protected_ctx: ProtectedProcessContext,
    recorded: Vec<RecordedDesktopAction>,
    fail_launch: Option<String>,
    fail_quit: Option<String>,
    quit_outcome: QuitAppOutcome,
    fail_open_url: Option<String>,
    fail_reveal_path: Option<String>,
    simulated_delay: Duration,
    list_indexed_calls: usize,
}

impl Default for MockDesktopState {
    fn default() -> Self {
        Self {
            apps: Vec::new(),
            running_apps: Vec::new(),
            protected_ctx: ProtectedProcessContext::default(),
            recorded: Vec::new(),
            fail_launch: None,
            fail_quit: None,
            quit_outcome: QuitAppOutcome::Terminated,
            fail_open_url: None,
            fail_reveal_path: None,
            simulated_delay: Duration::ZERO,
            list_indexed_calls: 0,
        }
    }
}

/// Thread-safe, deterministic in-memory [`DesktopActionExecutor`] for tests and headless E2E.
#[derive(Debug, Default)]
pub struct MockDesktopExecutor {
    state: Mutex<MockDesktopState>,
}

impl MockDesktopExecutor {
    /// Creates a mock executor seeded with the provided local application index entries.
    pub fn new(apps: Vec<AppEntry>) -> Self {
        Self {
            state: Mutex::new(MockDesktopState {
                apps,
                ..MockDesktopState::default()
            }),
        }
    }

    /// Creates a mock executor pre-populated with representative macOS sample apps
    /// (`Finder`, `Safari`, `WeChat`, `Visual Studio Code`, `Mole`, `Terminal`) and a matching
    /// synthetic running-app list (including `Mole` as an `Accessory` app).
    pub fn with_sample_apps() -> Self {
        let apps = vec![
            AppEntry::new(
                "Finder",
                "com.apple.finder",
                "/System/Library/CoreServices/Finder.app",
            ),
            AppEntry::new("Safari", "com.apple.Safari", "/System/Applications/Safari.app"),
            AppEntry::new("WeChat", "com.tencent.xinWeChat", "/Applications/WeChat.app"),
            AppEntry::new(
                "Visual Studio Code",
                "com.microsoft.VSCode",
                "/Applications/Visual Studio Code.app",
            ),
            AppEntry::new("Mole", "com.example.mole", "/Applications/Mole.app"),
            AppEntry::new(
                "Terminal",
                "com.apple.Terminal",
                "/System/Applications/Utilities/Terminal.app",
            ),
        ];
        let running_apps = vec![
            RunningAppEntry::new(100_001, apps[0].clone()),
            RunningAppEntry::new(100_002, apps[1].clone()),
            RunningAppEntry::new(100_003, apps[2].clone()),
            RunningAppEntry::new(100_004, apps[3].clone()),
            RunningAppEntry::accessory(100_005, apps[4].clone()),
            RunningAppEntry::new(100_006, apps[5].clone()),
        ];
        Self {
            state: Mutex::new(MockDesktopState {
                apps,
                running_apps,
                ..MockDesktopState::default()
            }),
        }
    }

    /// Replaces the indexed application list.
    pub fn set_apps(&self, apps: Vec<AppEntry>) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).apps = apps;
    }

    /// Replaces the running application list used by `quit_app`.
    pub fn set_running_apps(&self, running_apps: Vec<RunningAppEntry>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .running_apps = running_apps;
    }

    /// Overrides the protected process context (self PID, self bundle ID, ancestor PIDs).
    pub fn set_protected_context(&self, ctx: ProtectedProcessContext) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .protected_ctx = ctx;
    }

    /// Configures the simulated [`QuitAppOutcome`] returned by `quit_app`.
    pub fn set_quit_outcome(&self, outcome: QuitAppOutcome) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .quit_outcome = outcome;
    }

    /// Injects a deterministic failure message for `quit_app` calls.
    pub fn set_quit_failure(&self, message: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .fail_quit = message;
    }

    /// Returns a snapshot of all recorded desktop actions in invocation order.
    pub fn recorded_actions(&self) -> Vec<RecordedDesktopAction> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recorded
            .clone()
    }

    /// Clears all recorded actions.
    pub fn clear_recorded(&self) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recorded
            .clear();
    }

    /// Injects a deterministic failure message for `launch_app` calls.
    pub fn set_launch_failure(&self, message: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .fail_launch = message;
    }

    /// Injects a deterministic failure message for `open_url` calls.
    pub fn set_open_url_failure(&self, message: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .fail_open_url = message;
    }

    /// Injects a deterministic failure message for `reveal_path` calls.
    pub fn set_reveal_path_failure(&self, message: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .fail_reveal_path = message;
    }

    /// Injects a blocking delay into executor operations (for concurrency and cancellation tests).
    pub fn set_simulated_delay(&self, delay: Duration) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .simulated_delay = delay;
    }

    /// Returns the number of times `list_indexed_apps()` was actually invoked on this mock.
    pub fn list_indexed_call_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .list_indexed_calls
    }
}

impl DesktopActionExecutor for MockDesktopExecutor {
    fn list_indexed_apps(&self) -> Result<Vec<AppEntry>, DesktopActionError> {
        let (delay, apps) = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.list_indexed_calls += 1;
            (guard.simulated_delay, guard.apps.clone())
        };
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        Ok(apps)
    }

    fn list_running_apps(&self) -> Result<Vec<RunningAppEntry>, DesktopActionError> {
        let (delay, running) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (guard.simulated_delay, guard.running_apps.clone())
        };
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        Ok(running)
    }

    fn protected_process_context(&self) -> ProtectedProcessContext {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .protected_ctx
            .clone()
    }

    fn launch_app(&self, entry: &AppEntry) -> Result<(), DesktopActionError> {
        let delay = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .simulated_delay;
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(err) = guard.fail_launch.clone() {
            return Err(DesktopActionError::ExecutionFailed(err));
        }
        guard
            .recorded
            .push(RecordedDesktopAction::LaunchApp(entry.clone()));
        Ok(())
    }

    fn quit_app(
        &self,
        target: &RunningAppEntry,
        cancel_check: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<QuitAppOutcome, DesktopActionError> {
        let (delay, protected_ctx) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (guard.simulated_delay, guard.protected_ctx.clone())
        };
        if let Some(reason) = is_protected_running_app(target, &protected_ctx) {
            return Err(DesktopActionError::SecurityBlocked(format!(
                "refused to quit protected app `{}` ({reason})",
                target.entry.display_name
            )));
        }
        if !delay.is_zero() {
            let step = Duration::from_millis(10);
            let mut remaining = delay;
            while !remaining.is_zero() {
                if cancel_check() {
                    return Err(DesktopActionError::TimedOut(
                        "quit_app cancelled during polling".to_owned(),
                    ));
                }
                let slice = remaining.min(step);
                std::thread::sleep(slice);
                remaining = remaining.saturating_sub(slice);
            }
        }
        if cancel_check() {
            return Err(DesktopActionError::TimedOut(
                "quit_app cancelled before completion".to_owned(),
            ));
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(err) = guard.fail_quit.clone() {
            return Err(DesktopActionError::ExecutionFailed(err));
        }
        guard
            .recorded
            .push(RecordedDesktopAction::QuitApp(target.clone()));
        let outcome = guard.quit_outcome;
        if outcome == QuitAppOutcome::Terminated {
            guard.running_apps.retain(|r| r.pid != target.pid);
        }
        Ok(outcome)
    }

    fn open_url(&self, normalized_url: &str) -> Result<(), DesktopActionError> {
        let delay = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .simulated_delay;
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(err) = guard.fail_open_url.clone() {
            return Err(DesktopActionError::ExecutionFailed(err));
        }
        guard
            .recorded
            .push(RecordedDesktopAction::OpenUrl(normalized_url.to_owned()));
        Ok(())
    }

    fn reveal_path(&self, path: &Path) -> Result<(), DesktopActionError> {
        let delay = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .simulated_delay;
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(err) = guard.fail_reveal_path.clone() {
            return Err(DesktopActionError::ExecutionFailed(err));
        }
        guard
            .recorded
            .push(RecordedDesktopAction::RevealPath(path.to_path_buf()));
        Ok(())
    }
}
