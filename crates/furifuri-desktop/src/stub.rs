//! Clean compile-time stub for non-macOS targets (Windows / Linux).

use std::path::Path;

use crate::app_index::AppEntry;
use crate::error::DesktopActionError;
use crate::executor::DesktopActionExecutor;

/// Non-macOS placeholder [`DesktopActionExecutor`] returning explicit `UnsupportedPlatform`
/// errors without introducing warnings or platform-specific dependencies.
#[derive(Debug, Default, Clone, Copy)]
pub struct StubDesktopExecutor;

impl DesktopActionExecutor for StubDesktopExecutor {
    fn list_indexed_apps(&self) -> Result<Vec<AppEntry>, DesktopActionError> {
        Ok(Vec::new())
    }

    fn launch_app(&self, entry: &AppEntry) -> Result<(), DesktopActionError> {
        Err(DesktopActionError::UnsupportedPlatform(format!(
            "launching `{}` is not yet implemented on `{}`",
            entry.display_name,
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
