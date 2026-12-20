//! Windows PTT backend:
//! - Single modifier (default: Right Alt / `VK_RMENU`): dedicated non-blocking native Win32
//!   message-pump thread installing `WH_KEYBOARD_LL`, injecting unassigned `VK 0xE8` to suppress
//!   solo Alt menu-bar/Ribbon activation, and detecting AltGr keyboard layouts.
//! - Combo hotkey: dedicated Win32 message-pump thread calling `RegisterHotKey(MOD_NOREPEAT)`
//!   with conflict detection (`ERROR_HOTKEY_ALREADY_REGISTERED`) and `GetAsyncKeyState` release polling.
//! - Physical key-state watchdog probe: `GetAsyncKeyState`.

use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_HOTKEY_ALREADY_REGISTERED, GetLastError, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYEVENTF_KEYUP, MOD_NOREPEAT, RegisterHotKey, SendInput, UnregisterHotKey, VK_ESCAPE,
    VK_LCONTROL, VK_RMENU, VkKeyScanExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG, PM_NOREMOVE,
    PeekMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WM_APP, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::binding::{ComboModifiers, KeyCode, PttBinding, SingleModifier};
use crate::error::PttError;
use crate::platform::{BackendHandle, PlatformDiagnostics, RawBackendEvent, RawEventCallback};
use crate::probe::KeyStateProbe;
use crate::state_machine::CancelReason;

/// Unassigned virtual key code used to mask solo Alt releases so Windows does not activate
/// the foreground window's menu bar or Ribbon.
const VK_MENU_MASK: u16 = 0xE8;
/// Custom `dwExtraInfo` tag identifying our own synthetic `VK 0xE8` masking events.
const FURIFURI_MASK_EXTRA_INFO: usize = 0x4655_5249; // "FURI"
/// Thread message asking the Win32 hook thread to inject the Alt menu mask outside the hook proc.
const WM_APP_INJECT_ALT_MASK: u32 = WM_APP + 1;
const HOTKEY_ID: i32 = 0x4655;

/// Physical key-state probe backed by Win32 `GetAsyncKeyState`.
pub(crate) struct WindowsKeyStateProbe;

#[inline]
fn is_vk_physically_down(vk: u32) -> bool {
    let state = unsafe { GetAsyncKeyState(vk as i32) };
    (state as u16 & 0x8000) != 0
}

impl KeyStateProbe for WindowsKeyStateProbe {
    fn is_binding_pressed(&self, binding: &PttBinding) -> Option<bool> {
        match binding {
            PttBinding::SingleModifier(modifier) => Some(is_vk_physically_down(modifier.windows_vk())),
            PttBinding::Combo { key, .. } => Some(is_vk_physically_down(key.windows_vk())),
        }
    }
}

/// Detects whether the current Windows keyboard layout uses Right Alt as AltGr
/// (`Ctrl+Alt` combined modifier bits `0x0600` in `VkKeyScanExW`).
pub(crate) fn detect_altgr_layout() -> bool {
    let hkl = unsafe { GetKeyboardLayout(0) };
    // Probe common symbols mapped onto AltGr on European / international layouts.
    const PROBE_CHARS: &[char] = &['@', '€', '[', ']', '{', '}', '\\', '~', '|', 'µ', 'ß'];
    for &ch in PROBE_CHARS {
        let result = unsafe { VkKeyScanExW(ch as u16, hkl) };
        if result == -1 {
            continue;
        }
        let shift_state = ((result as u16) >> 8) & 0xFF;
        // Bit 1 (0x02) = CTRL, Bit 2 (0x04) = ALT -> 0x06 indicates AltGr mapping.
        if (shift_state & 0x06) == 0x06 {
            return true;
        }
    }
    false
}

pub(crate) fn diagnostics(
    binding: &PttBinding,
    alt_menu_suppression_count: u64,
) -> PlatformDiagnostics {
    let altgr = detect_altgr_layout();
    let backend = match binding {
        PttBinding::SingleModifier(_) => "windows-wh-keyboard-ll",
        PttBinding::Combo { .. } => "windows-register-hotkey",
    };
    let mut notes = Vec::new();
    if altgr && matches!(binding, PttBinding::SingleModifier(SingleModifier::RightAltOption)) {
        notes.push(
            "AltGr keyboard layout detected: Right Alt synthesizes Left Ctrl + Right Alt on this layout. Consider switching PTT binding to Right Ctrl or a Combo hotkey."
                .to_owned(),
        );
    }
    notes.push(
        "UIPI note: elevated (Administrator) foreground windows may block low-level hook delivery when Furifuri runs non-elevated; 50ms GetAsyncKeyState watchdog + 60s timeout guard against stuck-mic."
            .to_owned(),
    );

    PlatformDiagnostics {
        platform: "windows",
        backend,
        accessibility_trusted: None,
        input_monitoring_granted: None,
        secure_input_enabled: None,
        altgr_layout_detected: Some(altgr),
        alt_menu_suppression_count,
        notes,
    }
}

/// Injects a single synthetic `INPUT_KEYBOARD` event via Win32 `SendInput` (used by `ptt_probe`).
pub(crate) fn send_input_vk(vk: u16, key_up: bool) -> Result<(), PttError> {
    let mut flags = 0u32;
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let sent = unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
    if sent != 1 {
        let code = unsafe { GetLastError() } as i32;
        return Err(PttError::PlatformError {
            code,
            detail: format!("Win32 SendInput failed for VK 0x{vk:02X} (GetLastError={code})"),
        });
    }
    Ok(())
}

/// Injects an unassigned `VK 0xE8` keydown+keyup pair to prevent solo Alt release from focusing
/// the foreground window's menu bar or Ribbon.
fn inject_alt_menu_mask() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_MENU_MASK,
                    wScan: 0,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: FURIFURI_MASK_EXTRA_INFO,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_MENU_MASK,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: FURIFURI_MASK_EXTRA_INFO,
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        );
    }
}

pub(crate) fn start(
    binding: &PttBinding,
    on_event: RawEventCallback,
) -> Result<Box<dyn BackendHandle>, PttError> {
    match binding {
        PttBinding::SingleModifier(modifier) => start_single_modifier_hook(*modifier, on_event),
        PttBinding::Combo { modifiers, key } => {
            start_combo_hotkey(*modifiers, *key, binding.label(), on_event)
        }
    }
}

// ---------------------------------------------------------------------------
// Single modifier backend: WH_KEYBOARD_LL on dedicated non-blocking pump thread
// ---------------------------------------------------------------------------

struct ActiveHookState {
    target_vk: u32,
    is_alt: bool,
    pump_thread_id: u32,
    tx: mpsc::Sender<RawBackendEvent>,
    target_pressed: AtomicBool,
    mask_sent_for_press: AtomicBool,
    suppression_count: Arc<AtomicU64>,
    last_lctrl_down_ms: AtomicU32,
    altgr_runtime_warned: AtomicBool,
}

fn global_hook_slot() -> &'static Mutex<Option<Arc<ActiveHookState>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<ActiveHookState>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

unsafe extern "system" fn low_level_keyboard_proc(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if n_code >= 0 && l_param != 0 {
        let kb = unsafe { &*(l_param as *const KBDLLHOOKSTRUCT) };

        // Immediately pass through our own synthetic VK 0xE8 menu mask events.
        if kb.dwExtraInfo == FURIFURI_MASK_EXTRA_INFO {
            return unsafe { CallNextHookEx(ptr::null_mut(), n_code, w_param, l_param) };
        }

        // Fast, non-blocking lock acquisition: never block the Windows low-level hook chain.
        let maybe_state = global_hook_slot()
            .try_lock()
            .ok()
            .and_then(|guard| guard.clone());

        if let Some(state) = maybe_state {
            let msg = w_param as u32;
            let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

            if is_down && kb.vkCode == VK_ESCAPE as u32 {
                let _ = state.tx.send(RawBackendEvent::Cancel(CancelReason::UserEscape));
            } else if is_down
                && kb.vkCode == VK_LCONTROL as u32
                && (kb.flags & LLKHF_EXTENDED) == 0
            {
                // Track synthetic non-extended Left Control timestamp for runtime AltGr detection.
                state.last_lctrl_down_ms.store(kb.time, Ordering::Release);
            } else if kb.vkCode == state.target_vk {
                if is_down {
                    // Runtime AltGr detection: Windows synthesizes VK_LCONTROL right before VK_RMENU.
                    if state.target_vk == VK_RMENU as u32 {
                        let lctrl_ts = state.last_lctrl_down_ms.load(Ordering::Acquire);
                        if lctrl_ts != 0 && kb.time.wrapping_sub(lctrl_ts) <= 5 {
                            if !state.altgr_runtime_warned.swap(true, Ordering::AcqRel) {
                                let _ = state.tx.send(RawBackendEvent::Warning {
                                    code: "WINDOWS_ALTGR_DETECTED".to_owned(),
                                    message: "Detected AltGr synthetic Left Ctrl + Right Alt sequence; recommend switching binding to Right Ctrl or Combo."
                                        .to_owned(),
                                });
                            }
                        }
                    }

                    let was_down = state.target_pressed.swap(true, Ordering::AcqRel);
                    if !was_down {
                        state.mask_sent_for_press.store(false, Ordering::Release);
                        let _ = state.tx.send(RawBackendEvent::KeyDown);
                        if state.is_alt {
                            // Post asynchronously to our pump thread so we never call SendInput
                            // synchronously inside WH_KEYBOARD_LL on keyDown.
                            unsafe {
                                let _ = PostThreadMessageW(
                                    state.pump_thread_id,
                                    WM_APP_INJECT_ALT_MASK,
                                    0,
                                    0,
                                );
                            }
                        }
                    }
                } else if is_up {
                    let was_down = state.target_pressed.swap(false, Ordering::AcqRel);
                    if was_down {
                        // Ultra-fast tap fallback: if the async mask has not fired yet before Alt Up,
                        // inject VK 0xE8 immediately before CallNextHookEx passes Alt Up to the OS.
                        if state.is_alt && !state.mask_sent_for_press.swap(true, Ordering::AcqRel) {
                            inject_alt_menu_mask();
                            state.suppression_count.fetch_add(1, Ordering::AcqRel);
                        }
                        let _ = state.tx.send(RawBackendEvent::KeyUp);
                    }
                }
            }
        }
    }

    unsafe { CallNextHookEx(ptr::null_mut(), n_code, w_param, l_param) }
}

struct Win32HookHandle {
    pump_thread_id: u32,
    pump_thread: Option<JoinHandle<()>>,
    dispatcher_thread: Option<JoinHandle<()>>,
    suppression_count: Arc<AtomicU64>,
    stopped: bool,
}

impl Win32HookHandle {
    fn teardown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if let Ok(mut slot) = global_hook_slot().lock() {
            *slot = None;
        }
        unsafe {
            let _ = PostThreadMessageW(self.pump_thread_id, WM_QUIT, 0, 0);
        }
        if let Some(handle) = self.pump_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.dispatcher_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Win32HookHandle {
    fn drop(&mut self) {
        self.teardown();
    }
}

impl BackendHandle for Win32HookHandle {
    fn backend_name(&self) -> &'static str {
        "windows-wh-keyboard-ll"
    }

    fn alt_menu_suppression_count(&self) -> u64 {
        self.suppression_count.load(Ordering::Acquire)
    }

    fn stop(mut self: Box<Self>) {
        self.teardown();
    }
}

fn start_single_modifier_hook(
    modifier: SingleModifier,
    on_event: RawEventCallback,
) -> Result<Box<dyn BackendHandle>, PttError> {
    if modifier == SingleModifier::RightAltOption && detect_altgr_layout() {
        on_event(RawBackendEvent::Warning {
            code: "WINDOWS_ALTGR_LAYOUT".to_owned(),
            message: "Active Windows keyboard layout uses Right Alt as AltGr (Ctrl+Alt). Right Alt PTT remains active in degraded mode; switch to Right Ctrl or Combo to avoid AltGr conflicts."
                .to_owned(),
        });
    }

    let (raw_tx, raw_rx) = mpsc::channel::<RawBackendEvent>();
    let dispatcher_cb = on_event;
    let dispatcher_thread = thread::Builder::new()
        .name("furifuri-ptt-win32-dispatch".to_owned())
        .spawn(move || {
            while let Ok(ev) = raw_rx.recv() {
                dispatcher_cb(ev);
            }
        })
        .map_err(|e| PttError::PlatformError {
            code: -1,
            detail: format!("failed to spawn Win32 PTT dispatcher thread: {e}"),
        })?;

    let suppression_count = Arc::new(AtomicU64::new(0));
    let pump_suppression = suppression_count.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, PttError>>();

    let pump_thread = thread::Builder::new()
        .name("furifuri-ptt-win32-hook".to_owned())
        .spawn(move || {
            let tid = unsafe { GetCurrentThreadId() };
            // Ensure this thread has a Win32 message queue before announcing readiness.
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            unsafe {
                let _ = PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_NOREMOVE);
            }

            let state = Arc::new(ActiveHookState {
                target_vk: modifier.windows_vk(),
                is_alt: modifier.is_alt(),
                pump_thread_id: tid,
                tx: raw_tx,
                target_pressed: AtomicBool::new(false),
                mask_sent_for_press: AtomicBool::new(false),
                suppression_count: pump_suppression,
                last_lctrl_down_ms: AtomicU32::new(0),
                altgr_runtime_warned: AtomicBool::new(false),
            });

            {
                let mut slot = global_hook_slot().lock().unwrap_or_else(|e| e.into_inner());
                *slot = Some(state.clone());
            }

            let hook: HHOOK = unsafe {
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), ptr::null_mut(), 0)
            };
            if hook.is_null() {
                let code = unsafe { GetLastError() } as i32;
                if let Ok(mut slot) = global_hook_slot().lock() {
                    *slot = None;
                }
                let _ = ready_tx.send(Err(PttError::PlatformError {
                    code,
                    detail: format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed (GetLastError={code})"),
                }));
                return;
            }

            let _ = ready_tx.send(Ok(tid));

            loop {
                let res = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
                if res <= 0 {
                    break;
                }
                if msg.message == WM_APP_INJECT_ALT_MASK
                    && !state.mask_sent_for_press.swap(true, Ordering::AcqRel)
                {
                    inject_alt_menu_mask();
                    state.suppression_count.fetch_add(1, Ordering::AcqRel);
                }
            }

            unsafe {
                let _ = UnhookWindowsHookEx(hook);
            }
            if let Ok(mut slot) = global_hook_slot().lock() {
                *slot = None;
            }
        })
        .map_err(|e| PttError::PlatformError {
            code: -1,
            detail: format!("failed to spawn Win32 WH_KEYBOARD_LL pump thread: {e}"),
        })?;

    match ready_rx.recv() {
        Ok(Ok(tid)) => Ok(Box::new(Win32HookHandle {
            pump_thread_id: tid,
            pump_thread: Some(pump_thread),
            dispatcher_thread: Some(dispatcher_thread),
            suppression_count,
            stopped: false,
        })),
        Ok(Err(err)) => {
            let _ = pump_thread.join();
            let _ = dispatcher_thread.join();
            Err(err)
        }
        Err(_) => {
            let _ = pump_thread.join();
            let _ = dispatcher_thread.join();
            Err(PttError::PlatformError {
                code: -1,
                detail: "Win32 WH_KEYBOARD_LL pump thread exited before startup completed".to_owned(),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Combo hotkey backend: RegisterHotKey(MOD_NOREPEAT) + GetAsyncKeyState release polling
// ---------------------------------------------------------------------------

struct Win32ComboHandle {
    pump_thread_id: u32,
    stop_flag: Arc<AtomicBool>,
    pump_thread: Option<JoinHandle<()>>,
    release_poller: Option<JoinHandle<()>>,
    stopped: bool,
}

impl Win32ComboHandle {
    fn teardown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.stop_flag.store(true, Ordering::Release);
        unsafe {
            let _ = PostThreadMessageW(self.pump_thread_id, WM_QUIT, 0, 0);
        }
        if let Some(handle) = self.pump_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.release_poller.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Win32ComboHandle {
    fn drop(&mut self) {
        self.teardown();
    }
}

impl BackendHandle for Win32ComboHandle {
    fn backend_name(&self) -> &'static str {
        "windows-register-hotkey"
    }

    fn stop(mut self: Box<Self>) {
        self.teardown();
    }
}

fn start_combo_hotkey(
    modifiers: ComboModifiers,
    key: KeyCode,
    binding_label: String,
    on_event: RawEventCallback,
) -> Result<Box<dyn BackendHandle>, PttError> {
    let win_mods = modifiers.windows_mod_mask() | MOD_NOREPEAT;
    let win_vk = key.windows_vk();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let combo_pressed = Arc::new(AtomicBool::new(false));

    let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, PttError>>();
    let pump_cb = on_event.clone();
    let pump_pressed = combo_pressed.clone();
    let pump_label = binding_label.clone();

    let pump_thread = thread::Builder::new()
        .name("furifuri-ptt-win32-hotkey".to_owned())
        .spawn(move || {
            let tid = unsafe { GetCurrentThreadId() };
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            unsafe {
                let _ = PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_NOREMOVE);
            }

            let ok = unsafe { RegisterHotKey(ptr::null_mut(), HOTKEY_ID, win_mods, win_vk) };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                let err = if code == ERROR_HOTKEY_ALREADY_REGISTERED {
                    PttError::HotkeyConflict {
                        binding: pump_label,
                        detail: format!(
                            "Win32 RegisterHotKey failed: ERROR_HOTKEY_ALREADY_REGISTERED ({code})"
                        ),
                    }
                } else {
                    PttError::PlatformError {
                        code: code as i32,
                        detail: format!(
                            "Win32 RegisterHotKey failed for `{pump_label}` (GetLastError={code})"
                        ),
                    }
                };
                let _ = ready_tx.send(Err(err));
                return;
            }

            let _ = ready_tx.send(Ok(tid));

            loop {
                let res = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
                if res <= 0 {
                    break;
                }
                if msg.message == WM_HOTKEY && msg.wParam as i32 == HOTKEY_ID {
                    if !pump_pressed.swap(true, Ordering::AcqRel) {
                        pump_cb(RawBackendEvent::KeyDown);
                    }
                }
            }

            unsafe {
                let _ = UnregisterHotKey(ptr::null_mut(), HOTKEY_ID);
            }
        })
        .map_err(|e| PttError::PlatformError {
            code: -1,
            detail: format!("failed to spawn Win32 RegisterHotKey pump thread: {e}"),
        })?;

    let tid = match ready_rx.recv() {
        Ok(Ok(tid)) => tid,
        Ok(Err(err)) => {
            let _ = pump_thread.join();
            return Err(err);
        }
        Err(_) => {
            let _ = pump_thread.join();
            return Err(PttError::PlatformError {
                code: -1,
                detail: "Win32 RegisterHotKey pump thread exited before registration completed"
                    .to_owned(),
            });
        }
    };

    // Win32 RegisterHotKey delivers only WM_HOTKEY on press, never key-up.
    // Poll GetAsyncKeyState at 20ms cadence while pressed to synthesize timely KeyUp.
    let poller_stop = stop_flag.clone();
    let poller_pressed = combo_pressed;
    let poller_cb = on_event;
    let release_poller = match thread::Builder::new()
        .name("furifuri-ptt-win32-release-poll".to_owned())
        .spawn(move || {
            while !poller_stop.load(Ordering::Acquire) {
                if poller_pressed.load(Ordering::Acquire) && !is_vk_physically_down(win_vk) {
                    if poller_pressed.swap(false, Ordering::AcqRel) {
                        poller_cb(RawBackendEvent::KeyUp);
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
        }) {
        Ok(handle) => handle,
        Err(e) => {
            stop_flag.store(true, Ordering::Release);
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
            let _ = pump_thread.join();
            return Err(PttError::PlatformError {
                code: -1,
                detail: format!("failed to spawn Win32 combo release poller: {e}"),
            });
        }
    };

    Ok(Box::new(Win32ComboHandle {
        pump_thread_id: tid,
        stop_flag,
        pump_thread: Some(pump_thread),
        release_poller: Some(release_poller),
        stopped: false,
    }))
}
