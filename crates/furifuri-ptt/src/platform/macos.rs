//! macOS PTT backend:
//! - Single modifier (default: Right Option): `NSEvent` global + local `.flagsChanged` monitors.
//! - Combo hotkey: Carbon `RegisterEventHotKey` (`kEventHotKeyPressed` + `kEventHotKeyReleased`).
//! - Physical key-state watchdog probe: `CGEventSourceKeyState` (+ `CGEventSourceFlagsState`).
//! - TCC & Secure Input diagnostics: `AXIsProcessTrusted`, `CGPreflightListenEventAccess`,
//!   `IsSecureEventInputEnabled`.

use std::ffi::c_void;
use std::os::raw::c_int;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSEvent, NSEventMask};

use crate::binding::{ComboModifiers, KeyCode, PttBinding, SingleModifier};
use crate::error::PttError;
use crate::platform::{BackendHandle, PlatformDiagnostics, RawBackendEvent, RawEventCallback};
use crate::probe::KeyStateProbe;
use crate::state_machine::CancelReason;

/// Read physical hardware HID state only (`kCGEventSourceStateHIDSystemState = 1`)
/// so synthetic `CGEvent`s posted via private event sources never disturb PTT watchdog probes.
const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
/// CoreGraphics `kCGEventSourceUserData = 42` field stamped on Furifuri synthetic `CGEvent`s.
const K_CG_EVENT_SOURCE_USER_DATA_FIELD: u32 = 42;
const K_VK_ESCAPE: u16 = 0x35;

// Carbon HIToolbox constants (`Carbon/HIToolbox/CarbonEvents.h`)
const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
const K_EVENT_HOT_KEY_RELEASED: u32 = 6;
const K_EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const TYPE_EVENT_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
const K_EVENT_HOT_KEY_EXCLUSIVE: u32 = 1 << 0;
const FURIFURI_HOTKEY_SIGNATURE: u32 = u32::from_be_bytes(*b"FURI");

const NO_ERR: i32 = 0;
const EVENT_NOT_HANDLED_ERR: i32 = -9874;
const EVENT_HOT_KEY_EXISTS_ERR: i32 = -9878;
const EVENT_HOT_KEY_INVALID_ERR: i32 = -9879;

type OSStatus = i32;
type EventTargetRef = *mut c_void;
type EventHandlerRef = *mut c_void;
type EventHandlerCallRef = *mut c_void;
type EventRef = *mut c_void;
type EventHotKeyRef = *mut c_void;
type EventHandlerProcPtr =
    unsafe extern "C" fn(EventHandlerCallRef, EventRef, *mut c_void) -> OSStatus;

#[repr(C)]
#[derive(Clone, Copy)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

#[repr(C)]
struct RawCGEvent {
    _private: [u8; 0],
}

// SAFETY: Matches macOS CoreGraphics `CGEventRef` (`const struct __CGEvent *`),
// whose Objective-C runtime return encoding on `-[NSEvent CGEvent]` is `^{__CGEvent=}`.
unsafe impl objc2::encode::RefEncode for RawCGEvent {
    const ENCODING_REF: objc2::encode::Encoding =
        objc2::encode::Encoding::Pointer(&objc2::encode::Encoding::Struct("__CGEvent", &[]));
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
    fn CGEventGetIntegerValueField(event: *const c_void, field: u32) -> i64;
    fn CGPreflightListenEventAccess() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
    fn GetApplicationEventTarget() -> EventTargetRef;
    fn InstallEventHandler(
        in_target: EventTargetRef,
        in_handler: EventHandlerProcPtr,
        in_num_types: usize,
        in_list: *const EventTypeSpec,
        in_user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> OSStatus;
    fn RemoveEventHandler(in_handler_ref: EventHandlerRef) -> OSStatus;
    fn RegisterEventHotKey(
        in_hot_key_code: u32,
        in_hot_key_modifiers: u32,
        in_hot_key_id: EventHotKeyID,
        in_target: EventTargetRef,
        in_options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> OSStatus;
    fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> OSStatus;
    fn GetEventKind(in_event: EventRef) -> u32;
    fn GetEventParameter(
        in_event: EventRef,
        in_name: u32,
        in_desired_type: u32,
        out_actual_type: *mut u32,
        in_buffer_size: usize,
        out_actual_size: *mut usize,
        out_data: *mut c_void,
    ) -> OSStatus;
}

#[link(name = "System", kind = "dylib")]
unsafe extern "C" {
    fn pthread_main_np() -> c_int;
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
}

pub(crate) fn is_main_thread() -> bool {
    unsafe { pthread_main_np() != 0 }
}

pub(crate) fn accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

pub(crate) fn input_monitoring_granted() -> bool {
    unsafe { CGPreflightListenEventAccess() }
}

pub(crate) fn secure_input_enabled() -> bool {
    unsafe { IsSecureEventInputEnabled() != 0 }
}

/// Physical key-state probe backed by CoreGraphics `CGEventSourceKeyState`.
pub(crate) struct MacOsKeyStateProbe;

impl KeyStateProbe for MacOsKeyStateProbe {
    fn is_binding_pressed(&self, binding: &PttBinding) -> Option<bool> {
        match binding {
            PttBinding::SingleModifier(modifier) => {
                let vk = modifier.macos_key_code();
                let key_down =
                    unsafe { CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE, vk) };
                if key_down {
                    return Some(true);
                }
                // Cross-check device-specific modifier bit for edge cases where virtual keycode lags.
                let flags =
                    unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE) };
                Some((flags & modifier.macos_device_flag_mask()) != 0)
            }
            PttBinding::Combo { key, .. } => {
                let key_down = unsafe {
                    CGEventSourceKeyState(
                        K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE,
                        key.macos_key_code(),
                    )
                };
                Some(key_down)
            }
        }
    }
}

pub(crate) fn diagnostics(
    binding: &PttBinding,
    alt_menu_suppression_count: u64,
) -> PlatformDiagnostics {
    let ax = accessibility_trusted();
    let input_mon = input_monitoring_granted();
    let secure = secure_input_enabled();
    let backend = match binding {
        PttBinding::SingleModifier(_) => "macos-nsevent-flags-changed",
        PttBinding::Combo { .. } => "macos-carbon-register-event-hotkey",
    };
    let mut notes = Vec::new();
    match binding {
        PttBinding::SingleModifier(_) => {
            if !ax && !input_mon {
                notes.push(
                    "macOS Accessibility/Input Monitoring not granted: NSEvent global flagsChanged monitor may not receive events from background apps until TCC is verified/granted; local monitor and CGEventSourceKeyState probe remain active."
                        .to_owned(),
                );
            }
        }
        PttBinding::Combo { .. } => {
            notes.push(
                "Carbon RegisterEventHotKey delivers Pressed+Released via the macOS main HIToolbox/AppKit run loop."
                    .to_owned(),
            );
        }
    }
    if secure {
        notes.push(
            "macOS Secure Event Input is currently active (e.g. password field or Terminal Secure Keyboard Entry); background global monitors may miss keyUp, relying on 50ms watchdog + 60s timeout."
                .to_owned(),
        );
    }

    PlatformDiagnostics {
        platform: "macos",
        backend,
        accessibility_trusted: Some(ax),
        input_monitoring_granted: Some(input_mon),
        secure_input_enabled: Some(secure),
        altgr_layout_detected: None,
        alt_menu_suppression_count,
        notes,
    }
}

pub(crate) fn start(
    binding: &PttBinding,
    on_event: RawEventCallback,
) -> Result<Box<dyn BackendHandle>, PttError> {
    if !is_main_thread() {
        return Err(PttError::MainThreadRequired {
            detail: "macOS NSEvent/Carbon PTT registration must execute on the main AppKit thread"
                .to_owned(),
        });
    }

    match binding {
        PttBinding::SingleModifier(modifier) => {
            let handle = start_single_modifier(*modifier, on_event)?;
            Ok(Box::new(handle))
        }
        PttBinding::Combo { modifiers, key } => {
            let handle = start_carbon_combo(*modifiers, *key, binding.label(), on_event)?;
            Ok(Box::new(handle))
        }
    }
}

// ---------------------------------------------------------------------------
// Single modifier backend: NSEvent global + local `.flagsChanged` monitors
// ---------------------------------------------------------------------------

struct MacOsModifierHandle {
    global_monitor: Option<Retained<AnyObject>>,
    local_monitor: Option<Retained<AnyObject>>,
    local_escape_monitor: Option<Retained<AnyObject>>,
    _global_block: RcBlock<dyn Fn(NonNull<NSEvent>)>,
    _local_block: RcBlock<dyn Fn(NonNull<NSEvent>) -> *mut NSEvent>,
    _local_escape_block: RcBlock<dyn Fn(NonNull<NSEvent>) -> *mut NSEvent>,
    stopped: bool,
}

// Safety: AppKit monitor removal is always dispatched onto the main thread if dropped off-thread.
unsafe impl Send for MacOsModifierHandle {}

struct MainThreadMonitorCleanup {
    monitors: Vec<Retained<AnyObject>>,
}

unsafe extern "C" fn remove_monitors_on_main(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    let cleanup = unsafe { Box::from_raw(ctx as *mut MainThreadMonitorCleanup) };
    for monitor in cleanup.monitors {
        unsafe {
            NSEvent::removeMonitor(&monitor);
        }
    }
}

impl MacOsModifierHandle {
    fn teardown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;

        let mut monitors = Vec::new();
        if let Some(m) = self.global_monitor.take() {
            monitors.push(m);
        }
        if let Some(m) = self.local_monitor.take() {
            monitors.push(m);
        }
        if let Some(m) = self.local_escape_monitor.take() {
            monitors.push(m);
        }
        if monitors.is_empty() {
            return;
        }

        if is_main_thread() {
            for monitor in monitors {
                unsafe {
                    NSEvent::removeMonitor(&monitor);
                }
            }
        } else {
            let boxed = Box::new(MainThreadMonitorCleanup { monitors });
            unsafe {
                dispatch_async_f(
                    ptr::addr_of!(_dispatch_main_q),
                    Box::into_raw(boxed) as *mut c_void,
                    remove_monitors_on_main,
                );
            }
        }
    }
}

impl Drop for MacOsModifierHandle {
    fn drop(&mut self) {
        self.teardown();
    }
}

impl BackendHandle for MacOsModifierHandle {
    fn backend_name(&self) -> &'static str {
        "macos-nsevent-flags-changed"
    }

    fn stop(mut self: Box<Self>) {
        self.teardown();
    }
}

fn modifier_is_pressed_in_flags(modifier: SingleModifier, raw_flags: u64) -> bool {
    // Require the device-independent modifier bit first.
    if (raw_flags & modifier.macos_independent_flag_mask()) == 0 {
        return false;
    }
    // Check only this modifier family's left/right device bits (never `0xFFFF`, which includes
    // unrelated flags like `NX_NONCOALSESCEDMASK = 0x0100`). When present, disambiguate left
    // vs right; when absent (e.g. synthetic `CGEvent`), fall back to the independent bit above.
    let family_device_mask = modifier.macos_family_device_flag_mask();
    if (raw_flags & family_device_mask) != 0 {
        (raw_flags & modifier.macos_device_flag_mask()) != 0
    } else {
        true
    }
}

fn run_ffi_callback<F: FnOnce()>(callback_name: &str, f: F) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        #[cfg(debug_assertions)]
        {
            let detail = if let Some(msg) = payload.downcast_ref::<&str>() {
                *msg
            } else if let Some(msg) = payload.downcast_ref::<String>() {
                msg.as_str()
            } else {
                "non-string panic payload"
            };
            eprintln!("[furifuri-ptt] panic in macOS monitor callback ({callback_name}): {detail}");
        }
        #[cfg(not(debug_assertions))]
        let _ = (callback_name, payload);
    }
}

fn handle_flags_changed_event(
    event: &NSEvent,
    modifier: SingleModifier,
    was_pressed: &AtomicBool,
    on_event: &RawEventCallback,
) {
    // Defense layer 2: immediately drop any synthetic `.flagsChanged` event carrying
    // Furifuri's `FURIFURI_SYNTH_EVENT_MAGIC` user-data tag so UI automation never self-triggers PTT.
    let cg_event: *const RawCGEvent = unsafe { objc2::msg_send![event, CGEvent] };
    if !cg_event.is_null() {
        let user_data = unsafe {
            CGEventGetIntegerValueField(
                cg_event.cast::<c_void>(),
                K_CG_EVENT_SOURCE_USER_DATA_FIELD,
            )
        };
        if crate::should_ignore_synthetic_flags_event(user_data) {
            return;
        }
    }

    let key_code = event.keyCode();
    if key_code != modifier.macos_key_code() {
        return;
    }
    let raw_flags = event.modifierFlags().0 as u64;
    let is_pressed = modifier_is_pressed_in_flags(modifier, raw_flags);
    let prev = was_pressed.swap(is_pressed, Ordering::AcqRel);
    if is_pressed && !prev {
        on_event(RawBackendEvent::KeyDown);
    } else if !is_pressed && prev {
        on_event(RawBackendEvent::KeyUp);
    }
}

fn start_single_modifier(
    modifier: SingleModifier,
    on_event: RawEventCallback,
) -> Result<MacOsModifierHandle, PttError> {
    let was_pressed = Arc::new(AtomicBool::new(false));

    let global_cb = on_event.clone();
    let global_pressed = was_pressed.clone();
    let global_block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| {
        run_ffi_callback("global_flags_changed", || {
            let event = unsafe { event_ptr.as_ref() };
            handle_flags_changed_event(event, modifier, &global_pressed, &global_cb);
        });
    });

    let local_cb = on_event.clone();
    let local_pressed = was_pressed.clone();
    let local_block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
        run_ffi_callback("local_flags_changed", || {
            let event = unsafe { event_ptr.as_ref() };
            handle_flags_changed_event(event, modifier, &local_pressed, &local_cb);
        });
        event_ptr.as_ptr()
    });

    let escape_cb = on_event.clone();
    let local_escape_block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
        run_ffi_callback("local_escape", || {
            let event = unsafe { event_ptr.as_ref() };
            if event.keyCode() == K_VK_ESCAPE {
                escape_cb(RawBackendEvent::Cancel(CancelReason::UserEscape));
            }
        });
        event_ptr.as_ptr()
    });

    let global_monitor = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(
        NSEventMask::FlagsChanged,
        &global_block,
    );
    let local_monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(
            NSEventMask::FlagsChanged,
            &local_block,
        )
    };
    let local_escape_monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(
            NSEventMask::KeyDown,
            &local_escape_block,
        )
    };

    if global_monitor.is_none() && local_monitor.is_none() {
        return Err(PttError::PlatformError {
            code: -1,
            detail: "NSEvent failed to install both global and local flagsChanged monitors"
                .to_owned(),
        });
    }

    if global_monitor.is_none() {
        on_event(RawBackendEvent::Warning {
            code: "MACOS_GLOBAL_MONITOR_UNAVAILABLE".to_owned(),
            message: "NSEvent global flagsChanged monitor returned nil; only local in-app modifier events will be observed."
                .to_owned(),
        });
    } else if !accessibility_trusted() && !input_monitoring_granted() {
        on_event(RawBackendEvent::Warning {
            code: "MACOS_TCC_UNVERIFIED".to_owned(),
            message: "Accessibility and Input Monitoring permissions are currently false; verify background key delivery on macOS."
                .to_owned(),
        });
    }

    Ok(MacOsModifierHandle {
        global_monitor,
        local_monitor,
        local_escape_monitor,
        _global_block: global_block,
        _local_block: local_block,
        _local_escape_block: local_escape_block,
        stopped: false,
    })
}

// ---------------------------------------------------------------------------
// Combo hotkey backend: Carbon `RegisterEventHotKey` (Pressed + Released)
// ---------------------------------------------------------------------------

static NEXT_CARBON_HOTKEY_ID: AtomicU32 = AtomicU32::new(1);

struct CarbonHandlerContext {
    hotkey_id: u32,
    on_event: RawEventCallback,
}

unsafe extern "C" fn carbon_hotkey_handler(
    _next_handler: EventHandlerCallRef,
    event: EventRef,
    user_data: *mut c_void,
) -> OSStatus {
    if event.is_null() || user_data.is_null() {
        return EVENT_NOT_HANDLED_ERR;
    }

    let ctx = unsafe { &*(user_data as *const CarbonHandlerContext) };
    let mut received_id = EventHotKeyID {
        signature: 0,
        id: 0,
    };
    let status = unsafe {
        GetEventParameter(
            event,
            K_EVENT_PARAM_DIRECT_OBJECT,
            TYPE_EVENT_HOT_KEY_ID,
            ptr::null_mut(),
            std::mem::size_of::<EventHotKeyID>(),
            ptr::null_mut(),
            ptr::addr_of_mut!(received_id) as *mut c_void,
        )
    };
    if status != NO_ERR
        || received_id.signature != FURIFURI_HOTKEY_SIGNATURE
        || received_id.id != ctx.hotkey_id
    {
        return EVENT_NOT_HANDLED_ERR;
    }

    let kind = unsafe { GetEventKind(event) };
    match kind {
        K_EVENT_HOT_KEY_PRESSED => {
            run_ffi_callback("carbon_hotkey_pressed", || {
                (ctx.on_event)(RawBackendEvent::KeyDown);
            });
            NO_ERR
        }
        K_EVENT_HOT_KEY_RELEASED => {
            run_ffi_callback("carbon_hotkey_released", || {
                (ctx.on_event)(RawBackendEvent::KeyUp);
            });
            NO_ERR
        }
        _ => EVENT_NOT_HANDLED_ERR,
    }
}

struct MacOsCarbonHandle {
    hotkey_ref: EventHotKeyRef,
    handler_ref: EventHandlerRef,
    ctx_ptr: *mut CarbonHandlerContext,
    local_escape_monitor: Option<Retained<AnyObject>>,
    _local_escape_block: RcBlock<dyn Fn(NonNull<NSEvent>) -> *mut NSEvent>,
    stopped: bool,
}

// Safety: Carbon handles and cleanup are strictly torn down on the main thread.
unsafe impl Send for MacOsCarbonHandle {}

struct MainThreadCarbonCleanup {
    hotkey_ref: EventHotKeyRef,
    handler_ref: EventHandlerRef,
    ctx_ptr: *mut CarbonHandlerContext,
    local_escape_monitor: Option<Retained<AnyObject>>,
}

unsafe extern "C" fn cleanup_carbon_on_main(raw: *mut c_void) {
    if raw.is_null() {
        return;
    }
    let cleanup = unsafe { Box::from_raw(raw as *mut MainThreadCarbonCleanup) };
    unsafe {
        if !cleanup.hotkey_ref.is_null() {
            let _ = UnregisterEventHotKey(cleanup.hotkey_ref);
        }
        if !cleanup.handler_ref.is_null() {
            let _ = RemoveEventHandler(cleanup.handler_ref);
        }
        if !cleanup.ctx_ptr.is_null() {
            drop(Box::from_raw(cleanup.ctx_ptr));
        }
        if let Some(monitor) = cleanup.local_escape_monitor {
            NSEvent::removeMonitor(&monitor);
        }
    }
}

impl MacOsCarbonHandle {
    fn teardown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;

        let hotkey_ref = std::mem::replace(&mut self.hotkey_ref, ptr::null_mut());
        let handler_ref = std::mem::replace(&mut self.handler_ref, ptr::null_mut());
        let ctx_ptr = std::mem::replace(&mut self.ctx_ptr, ptr::null_mut());
        let local_escape_monitor = self.local_escape_monitor.take();

        if is_main_thread() {
            unsafe {
                if !hotkey_ref.is_null() {
                    let _ = UnregisterEventHotKey(hotkey_ref);
                }
                if !handler_ref.is_null() {
                    let _ = RemoveEventHandler(handler_ref);
                }
                if !ctx_ptr.is_null() {
                    drop(Box::from_raw(ctx_ptr));
                }
                if let Some(monitor) = local_escape_monitor {
                    NSEvent::removeMonitor(&monitor);
                }
            }
        } else {
            let boxed = Box::new(MainThreadCarbonCleanup {
                hotkey_ref,
                handler_ref,
                ctx_ptr,
                local_escape_monitor,
            });
            unsafe {
                dispatch_async_f(
                    ptr::addr_of!(_dispatch_main_q),
                    Box::into_raw(boxed) as *mut c_void,
                    cleanup_carbon_on_main,
                );
            }
        }
    }
}

impl Drop for MacOsCarbonHandle {
    fn drop(&mut self) {
        self.teardown();
    }
}

impl BackendHandle for MacOsCarbonHandle {
    fn backend_name(&self) -> &'static str {
        "macos-carbon-register-event-hotkey"
    }

    fn stop(mut self: Box<Self>) {
        self.teardown();
    }
}

fn start_carbon_combo(
    modifiers: ComboModifiers,
    key: KeyCode,
    binding_label: String,
    on_event: RawEventCallback,
) -> Result<MacOsCarbonHandle, PttError> {
    let carbon_vk = u32::from(key.macos_key_code());
    let carbon_mods = modifiers.macos_carbon_mask();

    let hotkey_id_num = NEXT_CARBON_HOTKEY_ID.fetch_add(1, Ordering::AcqRel);
    let ctx_ptr = Box::into_raw(Box::new(CarbonHandlerContext {
        hotkey_id: hotkey_id_num,
        on_event: on_event.clone(),
    }));

    let specs = [
        EventTypeSpec {
            event_class: K_EVENT_CLASS_KEYBOARD,
            event_kind: K_EVENT_HOT_KEY_PRESSED,
        },
        EventTypeSpec {
            event_class: K_EVENT_CLASS_KEYBOARD,
            event_kind: K_EVENT_HOT_KEY_RELEASED,
        },
    ];

    let target = unsafe { GetApplicationEventTarget() };
    let mut handler_ref: EventHandlerRef = ptr::null_mut();
    let install_status = unsafe {
        InstallEventHandler(
            target,
            carbon_hotkey_handler,
            specs.len(),
            specs.as_ptr(),
            ctx_ptr as *mut c_void,
            &mut handler_ref,
        )
    };
    if install_status != NO_ERR {
        unsafe { drop(Box::from_raw(ctx_ptr)) };
        return Err(PttError::PlatformError {
            code: install_status,
            detail: format!("Carbon InstallEventHandler failed with OSStatus {install_status}"),
        });
    }

    let hot_key_id = EventHotKeyID {
        signature: FURIFURI_HOTKEY_SIGNATURE,
        id: hotkey_id_num,
    };
    let mut hotkey_ref: EventHotKeyRef = ptr::null_mut();
    let reg_status = unsafe {
        RegisterEventHotKey(
            carbon_vk,
            carbon_mods,
            hot_key_id,
            target,
            K_EVENT_HOT_KEY_EXCLUSIVE,
            &mut hotkey_ref,
        )
    };
    if reg_status != NO_ERR {
        unsafe {
            let _ = RemoveEventHandler(handler_ref);
            drop(Box::from_raw(ctx_ptr));
        }
        return match reg_status {
            EVENT_HOT_KEY_EXISTS_ERR => Err(PttError::HotkeyConflict {
                binding: binding_label,
                detail: format!(
                    "Carbon RegisterEventHotKey rejected duplicate/exclusive hotkey (OSStatus {reg_status})"
                ),
            }),
            EVENT_HOT_KEY_INVALID_ERR => Err(PttError::InvalidBinding {
                detail: format!(
                    "Carbon RegisterEventHotKey rejected invalid binding `{binding_label}` (OSStatus {reg_status})"
                ),
            }),
            code => Err(PttError::PlatformError {
                code,
                detail: format!(
                    "Carbon RegisterEventHotKey failed for `{binding_label}` (OSStatus {code})"
                ),
            }),
        };
    }

    let escape_cb = on_event;
    let local_escape_block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
        run_ffi_callback("carbon_local_escape", || {
            let event = unsafe { event_ptr.as_ref() };
            if event.keyCode() == K_VK_ESCAPE {
                escape_cb(RawBackendEvent::Cancel(CancelReason::UserEscape));
            }
        });
        event_ptr.as_ptr()
    });
    let local_escape_monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(
            NSEventMask::KeyDown,
            &local_escape_block,
        )
    };

    Ok(MacOsCarbonHandle {
        hotkey_ref,
        handler_ref,
        ctx_ptr,
        local_escape_monitor,
        _local_escape_block: local_escape_block,
        stopped: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NX_NONCOALSESCEDMASK: u64 = 0x0100;

    #[test]
    fn modifier_flags_disambiguate_sides_and_handle_synthetic_noncoalesced_events() {
        let opt_ind = SingleModifier::RightAltOption.macos_independent_flag_mask();
        let r_opt_dev = SingleModifier::RightAltOption.macos_device_flag_mask();
        let l_opt_dev = SingleModifier::LeftAltOption.macos_device_flag_mask();
        let l_shift_dev = SingleModifier::LeftShift.macos_device_flag_mask();
        let shift_ind = SingleModifier::LeftShift.macos_independent_flag_mask();

        // Hardware Right Option down with NX_NONCOALSESCEDMASK.
        assert!(modifier_is_pressed_in_flags(
            SingleModifier::RightAltOption,
            opt_ind | NX_NONCOALSESCEDMASK | r_opt_dev
        ));
        assert!(!modifier_is_pressed_in_flags(
            SingleModifier::LeftAltOption,
            opt_ind | NX_NONCOALSESCEDMASK | r_opt_dev
        ));

        // Hardware Left Option only (or Right Option released while Left Option stays held).
        assert!(!modifier_is_pressed_in_flags(
            SingleModifier::RightAltOption,
            opt_ind | NX_NONCOALSESCEDMASK | l_opt_dev
        ));
        assert!(modifier_is_pressed_in_flags(
            SingleModifier::LeftAltOption,
            opt_ind | NX_NONCOALSESCEDMASK | l_opt_dev
        ));

        // Synthetic CGEvent with device-independent bit + NX_NONCOALSESCEDMASK and no Option
        // device bits must still fall back to pressed.
        assert!(modifier_is_pressed_in_flags(
            SingleModifier::RightAltOption,
            opt_ind | NX_NONCOALSESCEDMASK
        ));
        // Unrelated family device bits (e.g. Left Shift) must not suppress the Option fallback.
        assert!(modifier_is_pressed_in_flags(
            SingleModifier::RightAltOption,
            opt_ind | shift_ind | NX_NONCOALSESCEDMASK | l_shift_dev
        ));

        // Released (independent bit cleared) is always false even if lower bits are set.
        assert!(!modifier_is_pressed_in_flags(
            SingleModifier::RightAltOption,
            NX_NONCOALSESCEDMASK
        ));
        assert!(!modifier_is_pressed_in_flags(
            SingleModifier::RightAltOption,
            0
        ));
    }

    #[test]
    fn macos_synthetic_flags_filter_ignores_only_magic_tag() {
        assert!(crate::should_ignore_synthetic_flags_event(
            crate::FURIFURI_SYNTH_EVENT_MAGIC
        ));
        assert!(!crate::should_ignore_synthetic_flags_event(0));
        assert!(!crate::should_ignore_synthetic_flags_event(0x4655_5249));
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreateKeyboardEvent(
            source: *const c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        fn CGEventSetType(event: *mut c_void, event_type: u32);
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    struct OwnedCgEvent(*mut c_void);

    impl Drop for OwnedCgEvent {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0.cast_const()) };
            }
        }
    }

    fn make_real_flags_changed_nsevent(
        key_code: u16,
        flags: u64,
        user_data: i64,
    ) -> Retained<NSEvent> {
        use objc2::ClassType;

        const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
        let raw = unsafe { CGEventCreateKeyboardEvent(ptr::null(), key_code, true) };
        assert!(!raw.is_null(), "CGEventCreateKeyboardEvent returned null");
        let _guard = OwnedCgEvent(raw);
        unsafe {
            CGEventSetType(raw, K_CG_EVENT_FLAGS_CHANGED);
            CGEventSetFlags(raw, flags);
            CGEventSetIntegerValueField(raw, K_CG_EVENT_SOURCE_USER_DATA_FIELD, user_data);
        }
        let cg_ptr: *const RawCGEvent = raw.cast();
        let ns_event: Option<Retained<NSEvent>> =
            unsafe { objc2::msg_send![NSEvent::class(), eventWithCGEvent: cg_ptr] };
        ns_event.expect("NSEvent::eventWithCGEvent returned nil")
    }

    #[test]
    fn macos_real_nsevent_physical_right_option_triggers_key_down_and_up_without_panic() {
        use std::sync::Mutex;

        let modifier = SingleModifier::RightAltOption;
        let was_pressed = AtomicBool::new(false);
        let received = Arc::new(Mutex::new(Vec::<RawBackendEvent>::new()));
        let received_cb = received.clone();
        let on_event: RawEventCallback = Arc::new(move |ev| {
            received_cb.lock().unwrap().push(ev);
        });

        let down_flags = modifier.macos_independent_flag_mask()
            | modifier.macos_device_flag_mask()
            | NX_NONCOALSESCEDMASK;
        let down_event = make_real_flags_changed_nsevent(modifier.macos_key_code(), down_flags, 0);
        handle_flags_changed_event(&down_event, modifier, &was_pressed, &on_event);

        let up_event =
            make_real_flags_changed_nsevent(modifier.macos_key_code(), NX_NONCOALSESCEDMASK, 0);
        handle_flags_changed_event(&up_event, modifier, &was_pressed, &on_event);

        let events = received.lock().unwrap();
        assert_eq!(
            events.as_slice(),
            &[RawBackendEvent::KeyDown, RawBackendEvent::KeyUp]
        );
        assert!(!was_pressed.load(Ordering::Acquire));
    }

    #[test]
    fn macos_real_nsevent_synthetic_magic_right_option_is_dropped_without_panic() {
        use std::sync::Mutex;

        let modifier = SingleModifier::RightAltOption;
        let was_pressed = AtomicBool::new(false);
        let received = Arc::new(Mutex::new(Vec::<RawBackendEvent>::new()));
        let received_cb = received.clone();
        let on_event: RawEventCallback = Arc::new(move |ev| {
            received_cb.lock().unwrap().push(ev);
        });

        let down_flags = modifier.macos_independent_flag_mask()
            | modifier.macos_device_flag_mask()
            | NX_NONCOALSESCEDMASK;
        let synth_event = make_real_flags_changed_nsevent(
            modifier.macos_key_code(),
            down_flags,
            crate::FURIFURI_SYNTH_EVENT_MAGIC,
        );
        handle_flags_changed_event(&synth_event, modifier, &was_pressed, &on_event);

        let events = received.lock().unwrap();
        assert!(
            events.is_empty(),
            "synthetic Furifuri flagsChanged event must be ignored, got: {:?}",
            *events
        );
        assert!(!was_pressed.load(Ordering::Acquire));
    }
}
