//! Zero-warning cross-platform stub [`AxReaderExecutor`] for non-macOS targets
//! (and directly unit-testable on macOS as well).

use crate::ax::{AxPermissionStatus, AxReadBudget, AxReaderExecutor, AxWindowSnapshot, CancelCheck};
use crate::error::DesktopError;

/// Non-macOS placeholder [`AxReaderExecutor`] reporting [`AxPermissionStatus::Unsupported`]
/// and returning structured [`DesktopError::UnsupportedPlatform`] errors with zero warnings.
#[derive(Debug, Default, Clone, Copy)]
pub struct StubAxReaderExecutor;

impl AxReaderExecutor for StubAxReaderExecutor {
    fn permission_status(&self) -> AxPermissionStatus {
        AxPermissionStatus::Unsupported
    }

    fn request_permission(&self) -> bool {
        false
    }

    fn read_frontmost_window_tree(
        &self,
        _budget: &AxReadBudget,
        _cancel_check: Option<&CancelCheck>,
    ) -> Result<AxWindowSnapshot, DesktopError> {
        Err(DesktopError::UnsupportedPlatform(format!(
            "Accessibility semantic tree reading is not yet implemented on `{}`",
            std::env::consts::OS
        )))
    }
}
