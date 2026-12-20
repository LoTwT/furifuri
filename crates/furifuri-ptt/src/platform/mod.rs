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

/// Pure, OS-independent helpers implementing Windows hook classification and combo
/// press/release serialization so they are unit-tested on both macOS and Windows.
#[cfg(any(target_os = "windows", test))]
pub(crate) mod win_logic {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use crate::platform::RawBackendEvent;

    pub(crate) const VK_ESCAPE_CODE: u32 = 0x1B;
    pub(crate) const VK_LCONTROL_CODE: u32 = 0xA2;
    pub(crate) const VK_RMENU_CODE: u32 = 0xA5;
    pub(crate) const LLKHF_EXTENDED_BIT: u32 = 0x01;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum LlHookAction {
        Ignore,
        EscapeCancel,
        TargetDown { altgr_warning: bool },
        TargetUp,
    }

    pub(crate) struct LlHookClassifier {
        target_vk: u32,
        last_lctrl_down_ms: AtomicU32,
        altgr_runtime_warned: AtomicBool,
    }

    impl LlHookClassifier {
        pub(crate) fn new(target_vk: u32) -> Self {
            Self {
                target_vk,
                last_lctrl_down_ms: AtomicU32::new(0),
                altgr_runtime_warned: AtomicBool::new(false),
            }
        }

        pub(crate) fn classify(
            &self,
            vk_code: u32,
            flags: u32,
            time_ms: u32,
            is_down: bool,
            is_up: bool,
        ) -> LlHookAction {
            // Only track synthetic non-extended VK_LCONTROL timestamps when targeting Right Alt
            // (VK_RMENU) so SingleModifier::LeftControl is never swallowed.
            if is_down
                && self.target_vk == VK_RMENU_CODE
                && vk_code == VK_LCONTROL_CODE
                && (flags & LLKHF_EXTENDED_BIT) == 0
            {
                self.last_lctrl_down_ms.store(time_ms, Ordering::Release);
                return LlHookAction::Ignore;
            }

            if is_down && vk_code == VK_ESCAPE_CODE {
                return LlHookAction::EscapeCancel;
            }

            if vk_code == self.target_vk {
                if is_down {
                    let mut altgr_warning = false;
                    if self.target_vk == VK_RMENU_CODE {
                        let lctrl_ts = self.last_lctrl_down_ms.load(Ordering::Acquire);
                        if lctrl_ts != 0
                            && time_ms.wrapping_sub(lctrl_ts) <= 5
                            && !self.altgr_runtime_warned.swap(true, Ordering::AcqRel)
                        {
                            altgr_warning = true;
                        }
                    }
                    return LlHookAction::TargetDown { altgr_warning };
                } else if is_up {
                    return LlHookAction::TargetUp;
                }
            }

            LlHookAction::Ignore
        }
    }

    /// Serializes Win32 `RegisterHotKey(MOD_NOREPEAT)` `WM_HOTKEY` press events with the 20ms
    /// `GetAsyncKeyState` release poller so:
    /// 1. `KeyDown` always enters the state machine before the poller can observe `pressed == true`.
    /// 2. A fast release+re-press inside the 20ms poll sleep window emits the missed `KeyUp`
    ///    followed by `KeyDown` instead of dropping the second `WM_HOTKEY`.
    pub(crate) struct ComboPressTracker {
        pressed: Mutex<bool>,
    }

    impl ComboPressTracker {
        pub(crate) fn new() -> Self {
            Self {
                pressed: Mutex::new(false),
            }
        }

        pub(crate) fn on_wm_hotkey(&self, emit: &dyn Fn(RawBackendEvent)) {
            let mut pressed = self.pressed.lock().unwrap_or_else(|e| e.into_inner());
            if *pressed {
                emit(RawBackendEvent::KeyUp);
            }
            emit(RawBackendEvent::KeyDown);
            *pressed = true;
        }

        pub(crate) fn on_poll(
            &self,
            is_physically_down: impl FnOnce() -> bool,
            emit: &dyn Fn(RawBackendEvent),
        ) {
            let mut pressed = self.pressed.lock().unwrap_or_else(|e| e.into_inner());
            if *pressed && !is_physically_down() {
                emit(RawBackendEvent::KeyUp);
                *pressed = false;
            }
        }
    }
}
