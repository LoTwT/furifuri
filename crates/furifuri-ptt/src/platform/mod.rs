//! Platform-specific native PTT backends (macOS AppKit/Carbon & Windows Win32).

use std::sync::Arc;

use crate::binding::PttBinding;
use crate::error::PttError;
use crate::probe::KeyStateProbe;
use crate::state_machine::CancelReason;

#[cfg(target_os = "macos")]
pub(crate) mod macos;

#[cfg(target_os = "windows")]
pub(crate) mod windows;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(crate) mod unsupported;

/// Low-level event emitted by the OS hook/hotkey backend into the PTT runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawBackendEvent {
    KeyDown,
    KeyUp,
    Cancel(CancelReason),
    Warning { code: String, message: String },
}

/// Callback invoked by native backends whenever a low-level trigger or warning occurs.
pub type RawEventCallback = Arc<dyn Fn(RawBackendEvent) + Send + Sync>;

/// Diagnostic metadata reported by the active OS platform backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformDiagnostics {
    pub platform: &'static str,
    pub backend: &'static str,
    pub accessibility_trusted: Option<bool>,
    pub input_monitoring_granted: Option<bool>,
    pub secure_input_enabled: Option<bool>,
    pub altgr_layout_detected: Option<bool>,
    pub alt_menu_suppression_count: u64,
    pub notes: Vec<String>,
}

/// Active native backend registration handle; dropping or calling `stop` tears down OS hooks.
pub trait BackendHandle: Send {
    fn backend_name(&self) -> &'static str;
    fn alt_menu_suppression_count(&self) -> u64 {
        0
    }
    fn stop(self: Box<Self>);
}

/// Starts the native OS listener for `binding`.
pub fn start_backend(
    binding: &PttBinding,
    on_event: RawEventCallback,
) -> Result<Box<dyn BackendHandle>, PttError> {
    binding.validate()?;

    #[cfg(target_os = "macos")]
    {
        macos::start(binding, on_event)
    }
    #[cfg(target_os = "windows")]
    {
        windows::start(binding, on_event)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        unsupported::start(binding, on_event)
    }
}

/// Collects live platform permission/layout diagnostics without modifying OS state.
pub fn diagnostics(binding: &PttBinding, alt_menu_suppression_count: u64) -> PlatformDiagnostics {
    #[cfg(target_os = "macos")]
    {
        macos::diagnostics(binding, alt_menu_suppression_count)
    }
    #[cfg(target_os = "windows")]
    {
        windows::diagnostics(binding, alt_menu_suppression_count)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        unsupported::diagnostics(binding, alt_menu_suppression_count)
    }
}

/// Returns the native OS physical key-state probe for the current platform.
pub fn system_key_state_probe() -> Arc<dyn KeyStateProbe> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos::MacOsKeyStateProbe)
    }
    #[cfg(target_os = "windows")]
    {
        Arc::new(windows::WindowsKeyStateProbe)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Arc::new(unsupported::UnsupportedKeyStateProbe)
    }
}

/// Probes whether registering a combo hotkey would conflict (used by smoke tests and probes).
#[cfg(target_os = "macos")]
pub fn is_on_main_thread() -> bool {
    macos::is_main_thread()
}

#[cfg(not(target_os = "macos"))]
pub fn is_on_main_thread() -> bool {
    true
}

/// Windows-only helper to inject a synthetic key press/release via `SendInput` for `ptt_probe`.
#[cfg(target_os = "windows")]
pub fn send_input_vk(vk: u16, key_up: bool) -> Result<(), PttError> {
    windows::send_input_vk(vk, key_up)
}
