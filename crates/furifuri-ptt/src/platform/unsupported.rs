//! Fallback stub for non-macOS / non-Windows platforms.

use crate::binding::PttBinding;
use crate::error::PttError;
use crate::platform::{BackendHandle, PlatformDiagnostics, RawEventCallback};
use crate::probe::KeyStateProbe;

pub(crate) struct UnsupportedKeyStateProbe;

impl KeyStateProbe for UnsupportedKeyStateProbe {
    fn is_binding_pressed(&self, _binding: &PttBinding) -> Option<bool> {
        None
    }
}

pub(crate) fn diagnostics(
    _binding: &PttBinding,
    alt_menu_suppression_count: u64,
) -> PlatformDiagnostics {
    PlatformDiagnostics {
        platform: std::env::consts::OS,
        backend: "unsupported",
        accessibility_trusted: None,
        input_monitoring_granted: None,
        secure_input_enabled: None,
        altgr_layout_detected: None,
        alt_menu_suppression_count,
        notes: vec!["Native global PTT hooks are implemented only for macOS and Windows.".to_owned()],
    }
}

pub(crate) fn start(
    _binding: &PttBinding,
    _on_event: RawEventCallback,
) -> Result<Box<dyn BackendHandle>, PttError> {
    Err(PttError::UnsupportedPlatform)
}
