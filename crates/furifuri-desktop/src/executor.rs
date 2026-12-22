//! Testable [`DesktopActionExecutor`] abstraction and in-memory [`MockDesktopExecutor`].
//!
//! All unit tests, integration tests, and headless E2E suites inject [`MockDesktopExecutor`]
//! so `cargo test` and `nsh test` never launch real desktop applications, browsers, or Finder.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::app_index::AppEntry;
use crate::error::DesktopActionError;

/// Platform-neutral executor for deterministic desktop actions.
pub trait DesktopActionExecutor: Send + Sync {
    /// Lists locally indexed desktop applications for internal `open_app` resolution.
    fn list_indexed_apps(&self) -> Result<Vec<AppEntry>, DesktopActionError>;

    /// Launches a verified [`AppEntry`] resolved from the local application index.
    fn launch_app(&self, entry: &AppEntry) -> Result<(), DesktopActionError>;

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
    OpenUrl(String),
    RevealPath(PathBuf),
}

#[derive(Debug, Default)]
struct MockDesktopState {
    apps: Vec<AppEntry>,
    recorded: Vec<RecordedDesktopAction>,
    fail_launch: Option<String>,
    fail_open_url: Option<String>,
    fail_reveal_path: Option<String>,
    simulated_delay: Duration,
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
    /// (`Finder`, `Safari`, `WeChat`, `Visual Studio Code`, `Mole`, `Terminal`).
    pub fn with_sample_apps() -> Self {
        Self::new(vec![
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
        ])
    }

    /// Replaces the indexed application list.
    pub fn set_apps(&self, apps: Vec<AppEntry>) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).apps = apps;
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
}

impl DesktopActionExecutor for MockDesktopExecutor {
    fn list_indexed_apps(&self) -> Result<Vec<AppEntry>, DesktopActionError> {
        let (delay, apps) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (guard.simulated_delay, guard.apps.clone())
        };
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        Ok(apps)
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
