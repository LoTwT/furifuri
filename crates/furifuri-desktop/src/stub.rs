//! Clean compile-time stubs for non-macOS targets (Windows / Linux).

use std::path::Path;
use std::time::Duration;

use crate::app_index::AppEntry;
use crate::error::{DesktopActionError, DesktopError};
use crate::executor::{DesktopActionExecutor, QuitAppOutcome, RunningAppEntry};
use crate::screen_capture::{CapturedFrame, ScreenCaptureExecutor, ScreenCapturePermissionStatus};

/// Non-macOS placeholder [`DesktopActionExecutor`] returning explicit `UnsupportedPlatform`
/// errors without introducing warnings or platform-specific dependencies.
#[derive(Debug, Default, Clone, Copy)]
pub struct StubDesktopExecutor;

impl DesktopActionExecutor for StubDesktopExecutor {
    fn list_indexed_apps(&self) -> Result<Vec<AppEntry>, DesktopActionError> {
        Ok(Vec::new())
    }

    fn list_running_apps(&self) -> Result<Vec<RunningAppEntry>, DesktopActionError> {
        Ok(Vec::new())
    }

    fn launch_app(&self, entry: &AppEntry) -> Result<(), DesktopActionError> {
        Err(DesktopActionError::UnsupportedPlatform(format!(
            "launching `{}` is not yet implemented on `{}`",
            entry.display_name,
            std::env::consts::OS
        )))
    }

    fn quit_app(
        &self,
        target: &RunningAppEntry,
        _cancel_check: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<QuitAppOutcome, DesktopActionError> {
        Err(DesktopActionError::UnsupportedPlatform(format!(
            "quitting `{}` is not yet implemented on `{}`",
            target.entry.display_name,
            std::env::consts::OS
        )))
    }

    fn open_url(&self, normalized_url: &str) -> Result<(), DesktopActionError> {
        Err(DesktopActionError::UnsupportedPlatform(format!(
            "opening `{normalized_url}` is not yet implemented on `{}`",
            std::env::consts::OS
        )))
    }

    fn reveal_path(&self, path: &Path) -> Result<(), DesktopActionError> {
        Err(DesktopActionError::UnsupportedPlatform(format!(
            "revealing `{}` is not yet implemented on `{}`",
            path.display(),
            std::env::consts::OS
        )))
    }
}

/// Non-macOS placeholder [`ScreenCaptureExecutor`] reporting `Unsupported` permission status
/// and returning structured `UnsupportedPlatform` errors with zero warnings.
#[derive(Debug, Default, Clone, Copy)]
pub struct StubScreenCaptureExecutor;

impl ScreenCaptureExecutor for StubScreenCaptureExecutor {
    fn permission_status(&self) -> ScreenCapturePermissionStatus {
        ScreenCapturePermissionStatus::Unsupported
    }

    fn request_permission(&self) -> bool {
        false
    }

    fn capture_single_frame(&self, _timeout: Duration) -> Result<CapturedFrame, DesktopError> {
        Err(DesktopError::UnsupportedPlatform(format!(
            "on-demand screen capture is not yet implemented on `{}`",
            std::env::consts::OS
        )))
    }
}
