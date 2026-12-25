//! Production macOS controlled UI automation backend ([`MacOsUiActionExecutor`])
//! and physical HID safety probe ([`MacOsUiInputSafetyProbe`]).
//!
//! Safety & anti-self-trigger invariants:
//! 1. **Private CGEvent source**: every synthetic mouse/keyboard `CGEvent` is constructed from
//!    `CGEventSourceCreate(kCGEventSourceStatePrivate /* -1 */)` so `HIDSystemState` is never
//!    polluted.
//! 2. **Magic user-data tag**: every synthetic `CGEvent` is stamped with
//!    `CGEventSetIntegerValueField(ev, 42 /* kCGEventSourceUserData */, FURIFURI_SYNTH_EVENT_MAGIC)`
//!    before `CGEventPost(kCGHIDEventTap, ev)` so `furifuri-ptt` ignores our events.
//! 3. **HID-only safety probe + post-approval quiet-settle (`HIGH-1`)**: queries
//!    `kCGEventSourceStateHIDSystemState` (`1`) exclusively for physical modifiers, physical mouse
//!    buttons (`CGEventSourceButtonState`), and `400ms` human activity yield. Right after an
//!    explicit user approval (`<= 1000ms`), allows a bounded `<= 650ms` monotonic quiet-settle
//!    wait so GUI clicks on "Allow" do not self-abort while any new physical input immediately
//!    yields; all non-approval and mid-action re-checks remain strict zero-wait `400ms` checks.
//! 4. **Zero-clipboard primary typing + main-thread `NSPasteboard` fallback (`HIGH-2`)**:
//!    chunks UTF-16 `<= 20` code units via `CGEventKeyboardSetUnicodeString`; only falls back to
//!    transient protected `NSPasteboard` when `AXValue` readback proves typing did not land,
//!    dispatching `NSPasteboard::generalPasteboard()` mutations to the macOS main thread via
//!    bounded cancellable `dispatch_async_f` (never blocking `dispatch_sync_f`), checking
//!    `setString_forType` return status, and NEVER reading the user's pre-existing clipboard.
//! 5. **Confirmed activation, live coordinate drift guard & post-focus secure recheck (`HIGH-3` &
//!    `MEDIUM-4`)**: refuses targeting Furifuri's own PID, polls up to `250ms` to confirm target
//!    PID is frontmost before acting, re-reads live `(AXPosition, AXSize)` before any click
//!    fallback (rejecting stale handles or `> 80pt` drift), and re-checks
//!    `is_focused_element_secure_for_pid` AFTER focus and BEFORE any keyboard injection.

use std::ffi::c_void;
use std::os::raw::c_int;
use std::ptr::{addr_of, null};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use furifuri_core::FURIFURI_SYNTH_EVENT_MAGIC;
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSApplicationActivationOptions, NSPasteboard, NSRunningApplication, NSWorkspace};
use objc2_core_foundation::{CFBoolean, CFString, CGPoint};
use objc2_foundation::{NSData, NSString};

use crate::ax::{AxPermissionStatus, CancelCheck, is_secure_ax_role};
use crate::macos_ax::{
    OwnedAxElement, OwnedCfRef, RawCFTypeRef, is_accessibility_trusted, read_element_frame,
    read_frontmost_window_title_if_trusted,
};
use crate::sensitive_app::{ForegroundAppInfo, SensitiveAppPolicy};
use crate::ui_action::{
    ClickFallbackTarget, DEFAULT_HUMAN_ACTIVITY_YIELD_MS, DEFAULT_MODIFIER_POLL_INTERVAL,
    DEFAULT_MODIFIER_RELEASE_WAIT, DEFAULT_POST_APPROVAL_POLL_INTERVAL,
    DEFAULT_POST_APPROVAL_SETTLE_WAIT, FocusAndTypeOutcome, LiveTargetObservation,
    MAX_CLICK_FALLBACK_DRIFT_PT, MAX_UTF16_CHUNK_UNITS, PressDeliveryMethod, PressElementOutcome,
    SharedApprovalTimestamp, SubmitElementOutcome, SubmitTarget, TypeDeliveryMethod, UiActionAbort,
    UiActionExecutor, UiActionTarget, UiInputSafetyProbe, UiStepExecOptions,
    check_human_activity_yield, check_human_activity_yield_with_post_approval,
    evaluate_click_fallback_coordinate, split_utf16_chunks, wait_for_physical_modifiers_release,
};

const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
const K_CG_ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;
const K_CG_EVENT_SOURCE_USER_DATA_FIELD: u32 = 42;
const K_CG_HID_EVENT_TAP: u32 = 0;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;
const PHYSICAL_MODIFIER_MASK: u64 = K_CG_EVENT_FLAG_MASK_SHIFT
    | K_CG_EVENT_FLAG_MASK_CONTROL
    | K_CG_EVENT_FLAG_MASK_ALTERNATE
    | K_CG_EVENT_FLAG_MASK_COMMAND;

const K_VK_ANSI_A: u16 = 0x00;
const K_VK_ANSI_V: u16 = 0x09;
const K_VK_RETURN: u16 = 0x24;
const K_VK_DELETE: u16 = 0x33;

const ACTIVATION_CONFIRM_TIMEOUT_MS: u64 = 250;
const ACTIVATION_CONFIRM_POLL_MS: u64 = 15;
const FOCUS_CLICK_SETTLE_MS: u64 = 40;
const READBACK_SETTLE_MS: u64 = 50;
const PASTE_CLEANUP_DELAY_MS: u64 = 120;
const MAIN_THREAD_PASTEBOARD_TIMEOUT_MS: u64 = 300;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> RawCFTypeRef;
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
    fn CGEventSourceButtonState(state_id: i32, button: u32) -> bool;
    fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
    fn CGEventCreateMouseEvent(
        source: RawCFTypeRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> RawCFTypeRef;
    fn CGEventCreateKeyboardEvent(
        source: RawCFTypeRef,
        virtual_key: u16,
        key_down: bool,
    ) -> RawCFTypeRef;
    fn CGEventKeyboardSetUnicodeString(
        event: RawCFTypeRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    fn CGEventSetFlags(event: RawCFTypeRef, flags: u64);
    fn CGEventSetIntegerValueField(event: RawCFTypeRef, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: RawCFTypeRef);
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

/// Dispatches a short UI/AppKit closure onto the macOS main thread with a bounded timeout
/// and cooperative cancellation (NEVER uses blocking `dispatch_sync_f`, avoiding deadlocks
/// with main-thread `shutdown()` / `emergency_stop()`).
fn run_on_main_thread_bounded<T, F>(
    timeout: Duration,
    cancel_check: Option<&CancelCheck>,
    work: F,
) -> Result<T, UiActionAbort>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if cancel_check.is_some_and(|c| c()) {
        return Err(UiActionAbort::Cancelled);
    }

    // SAFETY: `pthread_main_np()` is safe to call from any thread.
    if unsafe { pthread_main_np() != 0 } {
        return Ok(autoreleasepool(|_| work()));
    }

    struct MainThreadJob<T> {
        work: Option<Box<dyn FnOnce() -> T + Send>>,
        tx: mpsc::SyncSender<T>,
        cancelled: Arc<AtomicBool>,
    }

    unsafe extern "C" fn run_job<T: Send + 'static>(ctx: *mut c_void) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: `ctx` was allocated via `Box::into_raw(Box<MainThreadJob<T>>)`.
        let mut job = unsafe { Box::from_raw(ctx.cast::<MainThreadJob<T>>()) };
        if job.cancelled.load(Ordering::Acquire) {
            return;
        }
        if let Some(work) = job.work.take() {
            let result = autoreleasepool(|_| work());
            let _ = job.tx.send(result);
        }
    }

    let (tx, rx) = mpsc::sync_channel::<T>(1);
    let cancelled = Arc::new(AtomicBool::new(false));
    let boxed = Box::new(MainThreadJob {
        work: Some(Box::new(work)),
        tx,
        cancelled: Arc::clone(&cancelled),
    });

    // SAFETY: `_dispatch_main_q` is libdispatch's static main queue; `run_job` takes ownership
    // of `boxed` and always drops it exactly once on the main thread.
    unsafe {
        dispatch_async_f(
            addr_of!(_dispatch_main_q),
            Box::into_raw(boxed).cast::<c_void>(),
            run_job::<T>,
        );
    }

    let started = Instant::now();
    let step = Duration::from_millis(10);
    loop {
        if cancel_check.is_some_and(|c| c()) {
            cancelled.store(true, Ordering::Release);
            return Err(UiActionAbort::Cancelled);
        }
        let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
            cancelled.store(true, Ordering::Release);
            return Err(UiActionAbort::ExecutionFailed(format!(
                "timed out after {}ms waiting for macOS main thread dispatch",
                timeout.as_millis()
            )));
        };
        if remaining.is_zero() {
            cancelled.store(true, Ordering::Release);
            return Err(UiActionAbort::ExecutionFailed(format!(
                "timed out after {}ms waiting for macOS main thread dispatch",
                timeout.as_millis()
            )));
        }
        match rx.recv_timeout(remaining.min(step)) {
            Ok(val) => return Ok(val),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(UiActionAbort::ExecutionFailed(
                    "macOS main-thread dispatch channel closed unexpectedly".to_owned(),
                ));
            }
        }
    }
}

/// Production macOS physical HID safety probe backed strictly by
/// `kCGEventSourceStateHIDSystemState` (`1`).
#[derive(Debug, Default)]
pub struct MacOsUiInputSafetyProbe;

impl UiInputSafetyProbe for MacOsUiInputSafetyProbe {
    fn physical_modifiers_held(&self) -> bool {
        // SAFETY: `CGEventSourceFlagsState` reads HID modifier bitmask with no preconditions.
        let flags = unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE) };
        (flags & PHYSICAL_MODIFIER_MASK) != 0
    }

    fn physical_mouse_button_held(&self) -> bool {
        // SAFETY: `CGEventSourceButtonState` queries hardware HID mouse button state.
        unsafe {
            CGEventSourceButtonState(
                K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE,
                K_CG_MOUSE_BUTTON_LEFT,
            ) || CGEventSourceButtonState(
                K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE,
                K_CG_MOUSE_BUTTON_RIGHT,
            ) || CGEventSourceButtonState(
                K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE,
                K_CG_MOUSE_BUTTON_CENTER,
            )
        }
    }

    fn seconds_since_last_human_input(&self) -> Option<f64> {
        // SAFETY: `CGEventSourceSecondsSinceLastEventType` queries HID system idle time.
        let secs = unsafe {
            CGEventSourceSecondsSinceLastEventType(
                K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE,
                K_CG_ANY_INPUT_EVENT_TYPE,
            )
        };
        secs.is_finite().then_some(secs)
    }
}

/// Production macOS controlled UI action executor.
pub struct MacOsUiActionExecutor {
    probe: Arc<dyn UiInputSafetyProbe>,
    approval_ts: SharedApprovalTimestamp,
}

impl Default for MacOsUiActionExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsUiActionExecutor {
    pub fn new() -> Self {
        Self::with_probe(Arc::new(MacOsUiInputSafetyProbe))
    }

    pub fn with_probe(probe: Arc<dyn UiInputSafetyProbe>) -> Self {
        Self {
            probe,
            approval_ts: SharedApprovalTimestamp::new(),
        }
    }

    pub fn with_approval_timestamp(mut self, approval_ts: SharedApprovalTimestamp) -> Self {
        self.approval_ts = approval_ts;
        self
    }

    #[allow(clippy::too_many_arguments)]
    fn check_pre_action_gates(
        &self,
        target_pid: i32,
        target_app_name: &str,
        target_bundle_id: Option<&str>,
        target_window_title: &str,
        target_element: Option<&UiActionTarget>,
        force_zero_grace_yield: bool,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<ForegroundAppInfo, UiActionAbort> {
        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }

        // HIGH-3 defense-in-depth: never automate Furifuri's own process.
        if target_pid <= 0 || target_pid == std::process::id() as i32 {
            return Err(UiActionAbort::SelfProcessBlocked(
                "Refusing UI automation targeting Furifuri's own process.".to_owned(),
            ));
        }

        if !is_accessibility_trusted() {
            return Err(UiActionAbort::PermissionRequired(
                "macOS Accessibility permission is not granted. Enable it in System Settings -> Privacy & Security -> Accessibility."
                    .to_owned(),
            ));
        }

        // Gate 3a: check snapshot target metadata + target PID liveness + live app info.
        if let Some(t) = target_element {
            if t.element.is_secure
                || is_secure_ax_role(&t.element.role, t.element.subrole.as_deref())
            {
                return Err(UiActionAbort::SecureFieldBlocked(
                    "Refusing UI automation on password/secure input field (AXSecureTextField)."
                        .to_owned(),
                ));
            }
            if let Some(ref handle) = t.handle
                && is_live_ax_element_secure(handle)
            {
                return Err(UiActionAbort::SecureFieldBlocked(
                    "Live Accessibility re-check detected AXSecureTextField; refusing automation."
                        .to_owned(),
                ));
            }
        }

        let snap_fg = ForegroundAppInfo {
            pid: Some(target_pid),
            app_name: Some(target_app_name.to_owned()),
            bundle_id: target_bundle_id.map(ToOwned::to_owned),
            window_title: Some(target_window_title.to_owned()),
        };
        if let Some(blocked) = sensitive_policy.check(&snap_fg) {
            return Err(UiActionAbort::SensitiveAppBlocked(blocked));
        }

        let target_live_fg = inspect_running_app_info(target_pid).ok_or_else(|| {
            UiActionAbort::TargetProcessExited(format!(
                "target process `{target_app_name}` (pid {target_pid}) is no longer running"
            ))
        })?;
        if let Some(blocked) = sensitive_policy.check(&target_live_fg) {
            return Err(UiActionAbort::SensitiveAppBlocked(blocked));
        }

        // Gate 3b: re-check current frontmost application against SensitiveAppPolicy.
        let front_fg = inspect_frontmost_app_info();
        if let Some(blocked) = sensitive_policy.check(&front_fg) {
            return Err(UiActionAbort::SensitiveAppBlocked(blocked));
        }

        // Gate 4: wait up to 1500ms for physical PTT / modifier keys release.
        wait_for_physical_modifiers_release(
            self.probe.as_ref(),
            DEFAULT_MODIFIER_RELEASE_WAIT,
            DEFAULT_MODIFIER_POLL_INTERVAL,
            cancel_check,
        )?;

        // Gate 5 (HIGH-1 / M5-PR0): 400ms human activity yield guard. When freshly approved
        // (<= 1000ms) AND NOT forced to zero-grace (step 2..=N of run_ui_sequence), allows a
        // bounded <= 650ms monotonic quiet-settle wait so GUI clicks on "Allow" settle cleanly
        // without self-aborting while any new physical input immediately yields.
        let post_approval_recent =
            !force_zero_grace_yield && self.approval_ts.is_recently_approved();
        check_human_activity_yield_with_post_approval(
            self.probe.as_ref(),
            DEFAULT_HUMAN_ACTIVITY_YIELD_MS,
            post_approval_recent,
            DEFAULT_POST_APPROVAL_SETTLE_WAIT,
            DEFAULT_POST_APPROVAL_POLL_INTERVAL,
            cancel_check,
        )?;

        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }

        Ok(front_fg)
    }

    fn resolve_verified_live_click_center(
        &self,
        target: &UiActionTarget,
    ) -> Result<(f64, f64), UiActionAbort> {
        let live_frame = target.handle.as_ref().and_then(read_element_frame);
        match evaluate_click_fallback_coordinate(
            target.element.frame,
            live_frame,
            MAX_CLICK_FALLBACK_DRIFT_PT,
        ) {
            ClickFallbackTarget::UseLiveCenter { x, y, .. } => Ok((x, y)),
            ClickFallbackTarget::HandleInvalid => Err(UiActionAbort::TargetDrifted(format!(
                "Live Accessibility handle for `{}` is stale or has no valid screen frame; refusing blind coordinate click.",
                target.element.element_id
            ))),
            ClickFallbackTarget::Drifted {
                drift_pt,
                max_drift_pt,
            } => Err(UiActionAbort::TargetDrifted(format!(
                "Target `{}` moved {:.1}pt (> {:.0}pt limit) since read_ui snapshot; refusing stale coordinate click.",
                target.element.element_id, drift_pt, max_drift_pt
            ))),
        }
    }

    fn focus_target_element(
        &self,
        target: &UiActionTarget,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<(), UiActionAbort> {
        // MEDIUM-4: activate target app and confirm it actually became frontmost (<= 250ms).
        activate_app_by_pid_and_confirm(target.pid, &target.app_name, cancel_check)?;

        let mut focused = false;
        if let Some(ref handle) = target.handle {
            let _ = handle.set_messaging_timeout(0.5);
            let focused_attr = CFString::from_static_str("AXFocused");
            let _ = handle.set_attribute_bool(&focused_attr, true);
            focused = read_ax_bool(handle, &focused_attr).unwrap_or(false);
        }

        if !focused {
            // MEDIUM-4: re-read live AXPosition+AXSize and verify coordinate drift <= 80pt.
            let (cx, cy) = self.resolve_verified_live_click_center(target)?;
            // Strict zero-wait instantaneous 400ms check before click fallback.
            check_human_activity_yield(self.probe.as_ref(), DEFAULT_HUMAN_ACTIVITY_YIELD_MS)?;
            if cancel_check.is_some_and(|c| c()) {
                return Err(UiActionAbort::Cancelled);
            }
            post_tagged_left_click(cx, cy)?;
            if sleep_cancellable(Duration::from_millis(FOCUS_CLICK_SETTLE_MS), cancel_check) {
                return Err(UiActionAbort::Cancelled);
            }
        }

        Ok(())
    }
}

impl UiActionExecutor for MacOsUiActionExecutor {
    fn permission_status(&self) -> AxPermissionStatus {
        if is_accessibility_trusted() {
            AxPermissionStatus::Granted
        } else {
            AxPermissionStatus::Denied
        }
    }

    fn frontmost_app_pid(&self) -> Option<i32> {
        autoreleasepool(|_| {
            NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .map(|app| app.processIdentifier())
        })
    }

    fn inspect_live_target(
        &self,
        target: &UiActionTarget,
    ) -> Result<LiveTargetObservation, UiActionAbort> {
        let frontmost_pid = self.frontmost_app_pid();
        let window_title = read_frontmost_window_title_if_trusted(target.pid);
        let live_element_frame = target.handle.as_ref().and_then(read_element_frame);
        Ok(LiveTargetObservation {
            frontmost_pid,
            window_title,
            live_element_frame,
        })
    }

    fn inspect_live_window(&self, pid: i32) -> Result<LiveTargetObservation, UiActionAbort> {
        let frontmost_pid = self.frontmost_app_pid();
        let window_title = read_frontmost_window_title_if_trusted(pid);
        Ok(LiveTargetObservation {
            frontmost_pid,
            window_title,
            live_element_frame: None,
        })
    }

    fn focus_and_type(
        &self,
        target: &UiActionTarget,
        text: &str,
        submit: bool,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<FocusAndTypeOutcome, UiActionAbort> {
        self.focus_and_type_with_options(
            target,
            text,
            submit,
            UiStepExecOptions::default(),
            sensitive_policy,
            cancel_check,
        )
    }

    fn focus_and_type_with_options(
        &self,
        target: &UiActionTarget,
        text: &str,
        submit: bool,
        opts: UiStepExecOptions,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<FocusAndTypeOutcome, UiActionAbort> {
        self.check_pre_action_gates(
            target.pid,
            &target.app_name,
            target.bundle_id.as_deref(),
            &target.window_title,
            Some(target),
            opts.force_zero_grace_yield,
            sensitive_policy,
            cancel_check,
        )?;
        self.focus_target_element(target, cancel_check)?;

        // MEDIUM-4: Mandatory secondary AXSecureTextField check AFTER focus (and any click
        // fallback) and BEFORE any keyboard injection (clear / unicode_cgevent / paste / Return)!
        if is_focused_element_secure_for_pid(target.pid) {
            return Err(UiActionAbort::SecureFieldBlocked(
                "Post-focus Accessibility check detected AXSecureTextField; refusing text injection."
                    .to_owned(),
            ));
        }

        if opts.clear_first {
            check_human_activity_yield(self.probe.as_ref(), DEFAULT_HUMAN_ACTIVITY_YIELD_MS)?;
            if cancel_check.is_some_and(|c| c()) {
                return Err(UiActionAbort::Cancelled);
            }
            post_tagged_key_combo(K_VK_ANSI_A, K_CG_EVENT_FLAG_MASK_COMMAND)?;
            post_tagged_key_combo(K_VK_DELETE, 0)?;
            if sleep_cancellable(Duration::from_millis(20), cancel_check) {
                return Err(UiActionAbort::Cancelled);
            }
        }

        let pre_value = target.handle.as_ref().and_then(read_ax_string_value);

        // Primary path: UTF-16 chunked CGEventKeyboardSetUnicodeString (<= 20 code units,
        // zero NSPasteboard access, zero macOS 15.4+ paste consent prompts).
        let chunks = split_utf16_chunks(text, MAX_UTF16_CHUNK_UNITS);
        for chunk in &chunks {
            if cancel_check.is_some_and(|c| c()) {
                return Err(UiActionAbort::Cancelled);
            }
            post_tagged_unicode_chunk(chunk)?;
        }

        if sleep_cancellable(Duration::from_millis(READBACK_SETTLE_MS), cancel_check) {
            return Err(UiActionAbort::Cancelled);
        }

        let mut method = TypeDeliveryMethod::UnicodeCgEvent;
        let mut verified_readback = false;

        if let Some(ref handle) = target.handle {
            let post_value = read_ax_string_value(handle);
            let clearly_did_not_land = match (&pre_value, &post_value) {
                (Some(before), Some(after)) => after == before || after.is_empty(),
                (None, Some(after)) => after.is_empty(),
                (_, None) => false,
            };

            if clearly_did_not_land {
                // Rare fallback (HIGH-2): main-thread transient protected NSPasteboard paste.
                if cancel_check.is_some_and(|c| c()) {
                    return Err(UiActionAbort::Cancelled);
                }
                check_human_activity_yield(self.probe.as_ref(), DEFAULT_HUMAN_ACTIVITY_YIELD_MS)?;
                if is_focused_element_secure_for_pid(target.pid) {
                    return Err(UiActionAbort::SecureFieldBlocked(
                        "Focused element became AXSecureTextField before paste fallback; aborting."
                            .to_owned(),
                    ));
                }
                perform_transient_protected_paste(text, cancel_check)?;
                method = TypeDeliveryMethod::TransientPaste;
                let after_paste = read_ax_string_value(handle);
                verified_readback = after_paste
                    .as_deref()
                    .is_some_and(|v| !v.is_empty() && pre_value.as_deref() != Some(v));
            } else if let Some(after) = post_value {
                verified_readback =
                    !after.is_empty() && pre_value.as_deref() != Some(after.as_str());
            }
        }

        if submit {
            check_human_activity_yield(self.probe.as_ref(), DEFAULT_HUMAN_ACTIVITY_YIELD_MS)?;
            if cancel_check.is_some_and(|c| c()) {
                return Err(UiActionAbort::Cancelled);
            }
            if is_focused_element_secure_for_pid(target.pid) {
                return Err(UiActionAbort::SecureFieldBlocked(
                    "Focused element is AXSecureTextField before Return submit; aborting."
                        .to_owned(),
                ));
            }
            post_tagged_key_combo(K_VK_RETURN, 0)?;
        }

        Ok(FocusAndTypeOutcome {
            method,
            verified_readback,
            submitted: submit,
            element_id: target.element.element_id.clone(),
            app_name: target.app_name.clone(),
        })
    }

    fn press_element(
        &self,
        target: &UiActionTarget,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<PressElementOutcome, UiActionAbort> {
        self.press_element_with_options(
            target,
            UiStepExecOptions::default(),
            sensitive_policy,
            cancel_check,
        )
    }

    fn press_element_with_options(
        &self,
        target: &UiActionTarget,
        opts: UiStepExecOptions,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<PressElementOutcome, UiActionAbort> {
        self.check_pre_action_gates(
            target.pid,
            &target.app_name,
            target.bundle_id.as_deref(),
            &target.window_title,
            Some(target),
            opts.force_zero_grace_yield,
            sensitive_policy,
            cancel_check,
        )?;
        activate_app_by_pid_and_confirm(target.pid, &target.app_name, cancel_check)?;

        if let Some(ref handle) = target.handle {
            let _ = handle.set_messaging_timeout(0.5);
            if handle.perform_action("AXPress").is_ok() {
                return Ok(PressElementOutcome {
                    method: PressDeliveryMethod::AxPress,
                    element_id: target.element.element_id.clone(),
                    app_name: target.app_name.clone(),
                });
            }
        }

        // MEDIUM-4: Fallback verifies live AXPosition+AXSize and center drift <= 80pt.
        let (cx, cy) = self.resolve_verified_live_click_center(target)?;
        check_human_activity_yield(self.probe.as_ref(), DEFAULT_HUMAN_ACTIVITY_YIELD_MS)?;
        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }

        post_tagged_left_click(cx, cy)?;

        Ok(PressElementOutcome {
            method: PressDeliveryMethod::CenterClickFallback,
            element_id: target.element.element_id.clone(),
            app_name: target.app_name.clone(),
        })
    }

    fn submit_element(
        &self,
        target: &SubmitTarget,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<SubmitElementOutcome, UiActionAbort> {
        self.submit_element_with_options(
            target,
            UiStepExecOptions::default(),
            sensitive_policy,
            cancel_check,
        )
    }

    fn submit_element_with_options(
        &self,
        target: &SubmitTarget,
        opts: UiStepExecOptions,
        sensitive_policy: &SensitiveAppPolicy,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<SubmitElementOutcome, UiActionAbort> {
        let target_pid = target.pid();
        let target_app_name = target.app_name();
        self.check_pre_action_gates(
            target_pid,
            target_app_name,
            target.bundle_id(),
            target.window_title(),
            target.as_element_target(),
            opts.force_zero_grace_yield,
            sensitive_policy,
            cancel_check,
        )?;

        match target {
            SubmitTarget::Element(elem_target) => {
                self.focus_target_element(elem_target, cancel_check)?;
            }
            SubmitTarget::Window { .. } => {
                // HIGH-3: Activate and confirm target PID is frontmost (never blind-submit to
                // Furifuri itself or an unintended background switch).
                activate_app_by_pid_and_confirm(target_pid, target_app_name, cancel_check)?;
            }
        }

        // HIGH-3 & MEDIUM-4: Verify currently focused AX element in target_pid is NOT secure!
        if is_focused_element_secure_for_pid(target_pid) {
            return Err(UiActionAbort::SecureFieldBlocked(
                "Currently focused element is an AXSecureTextField; refusing submit_element."
                    .to_owned(),
            ));
        }

        check_human_activity_yield(self.probe.as_ref(), DEFAULT_HUMAN_ACTIVITY_YIELD_MS)?;
        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }

        post_tagged_key_combo(K_VK_RETURN, 0)?;

        Ok(SubmitElementOutcome {
            method: "return_key".to_owned(),
            submitted: true,
            element_id: target.element_id().map(ToOwned::to_owned),
            app_name: target_app_name.to_owned(),
        })
    }
}

fn sleep_cancellable(duration: Duration, cancel_check: Option<&CancelCheck>) -> bool {
    let step = Duration::from_millis(10);
    let mut waited = Duration::ZERO;
    while waited < duration {
        if cancel_check.is_some_and(|c| c()) {
            return true;
        }
        let slice = (duration - waited).min(step);
        std::thread::sleep(slice);
        waited += slice;
    }
    cancel_check.is_some_and(|c| c())
}

fn create_private_event_source() -> Result<OwnedCfRef, UiActionAbort> {
    // SAFETY: `CGEventSourceCreate` follows the Create Rule (+1 retain).
    let raw = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE) };
    unsafe { OwnedCfRef::from_create_rule(raw) }.ok_or_else(|| {
        UiActionAbort::ExecutionFailed("CGEventSourceCreate(Private) returned null".to_owned())
    })
}

fn tag_and_post_event(ev: &OwnedCfRef) {
    // SAFETY: `ev` holds a valid retained `CGEventRef`; stamping field 42 (`kCGEventSourceUserData`)
    // marks it with `FURIFURI_SYNTH_EVENT_MAGIC` before posting.
    unsafe {
        CGEventSetIntegerValueField(
            ev.as_raw(),
            K_CG_EVENT_SOURCE_USER_DATA_FIELD,
            FURIFURI_SYNTH_EVENT_MAGIC,
        );
        CGEventPost(K_CG_HID_EVENT_TAP, ev.as_raw());
    }
}

fn post_tagged_left_click(x: f64, y: f64) -> Result<(), UiActionAbort> {
    let source = create_private_event_source()?;
    let pt = CGPoint::new(x, y);

    let down_raw = unsafe {
        CGEventCreateMouseEvent(
            source.as_raw(),
            K_CG_EVENT_LEFT_MOUSE_DOWN,
            pt,
            K_CG_MOUSE_BUTTON_LEFT,
        )
    };
    let down = unsafe { OwnedCfRef::from_create_rule(down_raw) }.ok_or_else(|| {
        UiActionAbort::ExecutionFailed("CGEventCreateMouseEvent(down) returned null".to_owned())
    })?;

    let up_raw = unsafe {
        CGEventCreateMouseEvent(
            source.as_raw(),
            K_CG_EVENT_LEFT_MOUSE_UP,
            pt,
            K_CG_MOUSE_BUTTON_LEFT,
        )
    };
    let up = unsafe { OwnedCfRef::from_create_rule(up_raw) }.ok_or_else(|| {
        UiActionAbort::ExecutionFailed("CGEventCreateMouseEvent(up) returned null".to_owned())
    })?;

    tag_and_post_event(&down);
    tag_and_post_event(&up);
    Ok(())
}

fn post_tagged_unicode_chunk(utf16_units: &[u16]) -> Result<(), UiActionAbort> {
    if utf16_units.is_empty() {
        return Ok(());
    }
    let source = create_private_event_source()?;

    let down_raw = unsafe { CGEventCreateKeyboardEvent(source.as_raw(), 0, true) };
    let down = unsafe { OwnedCfRef::from_create_rule(down_raw) }.ok_or_else(|| {
        UiActionAbort::ExecutionFailed("CGEventCreateKeyboardEvent(down) returned null".to_owned())
    })?;
    unsafe {
        CGEventKeyboardSetUnicodeString(down.as_raw(), utf16_units.len(), utf16_units.as_ptr());
    }

    let up_raw = unsafe { CGEventCreateKeyboardEvent(source.as_raw(), 0, false) };
    let up = unsafe { OwnedCfRef::from_create_rule(up_raw) }.ok_or_else(|| {
        UiActionAbort::ExecutionFailed("CGEventCreateKeyboardEvent(up) returned null".to_owned())
    })?;
    unsafe {
        CGEventKeyboardSetUnicodeString(up.as_raw(), utf16_units.len(), utf16_units.as_ptr());
    }

    tag_and_post_event(&down);
    tag_and_post_event(&up);
    Ok(())
}

fn post_tagged_key_combo(virtual_key: u16, flags: u64) -> Result<(), UiActionAbort> {
    let source = create_private_event_source()?;

    let down_raw = unsafe { CGEventCreateKeyboardEvent(source.as_raw(), virtual_key, true) };
    let down = unsafe { OwnedCfRef::from_create_rule(down_raw) }.ok_or_else(|| {
        UiActionAbort::ExecutionFailed("CGEventCreateKeyboardEvent(down) returned null".to_owned())
    })?;
    unsafe {
        CGEventSetFlags(down.as_raw(), flags);
    }

    let up_raw = unsafe { CGEventCreateKeyboardEvent(source.as_raw(), virtual_key, false) };
    let up = unsafe { OwnedCfRef::from_create_rule(up_raw) }.ok_or_else(|| {
        UiActionAbort::ExecutionFailed("CGEventCreateKeyboardEvent(up) returned null".to_owned())
    })?;
    unsafe {
        CGEventSetFlags(up.as_raw(), flags);
    }

    tag_and_post_event(&down);
    tag_and_post_event(&up);
    Ok(())
}

/// Transient protected `NSPasteboard` paste fallback (`HIGH-2`):
/// - Dispatches `NSPasteboard::generalPasteboard()` writes and cleanup strictly onto the macOS
///   main thread via bounded cancellable `dispatch_async_f` (never blocks with `dispatch_sync_f`);
/// - Verifies `setString_forType` returned `true` (aborts without sending `Cmd+V` on failure);
/// - Writes `public.utf8-plain-text` alongside `org.nspasteboard.TransientType` and
///   `org.nspasteboard.AutoGeneratedType` markers; NEVER reads the user's pre-existing clipboard;
/// - Posts tagged `Cmd+V` and sleeps `120ms` off the main thread, then dispatches a short
///   main-thread cleanup clearing our transient content if `changeCount` still matches.
fn perform_transient_protected_paste(
    text: &str,
    cancel_check: Option<&CancelCheck>,
) -> Result<(), UiActionAbort> {
    let owned_text = text.to_owned();
    let main_timeout = Duration::from_millis(MAIN_THREAD_PASTEBOARD_TIMEOUT_MS);

    let write_res: Result<isize, String> =
        run_on_main_thread_bounded(main_timeout, cancel_check, move || {
            let pb = NSPasteboard::generalPasteboard();
            pb.clearContents();
            let ns_text = NSString::from_str(&owned_text);
            let string_type = NSString::from_str("public.utf8-plain-text");
            let transient_type = NSString::from_str("org.nspasteboard.TransientType");
            let autogen_type = NSString::from_str("org.nspasteboard.AutoGeneratedType");
            let empty_data = NSData::new();

            if !pb.setString_forType(&ns_text, &string_type) {
                return Err("NSPasteboard::setString_forType returned false".to_owned());
            }
            let _ = pb.setData_forType(Some(&empty_data), &transient_type);
            let _ = pb.setData_forType(Some(&empty_data), &autogen_type);
            Ok(pb.changeCount())
        })?;

    let written_change_count = write_res.map_err(UiActionAbort::ExecutionFailed)?;

    post_tagged_key_combo(K_VK_ANSI_V, K_CG_EVENT_FLAG_MASK_COMMAND)?;
    std::thread::sleep(Duration::from_millis(PASTE_CLEANUP_DELAY_MS));

    let _ = run_on_main_thread_bounded(main_timeout, None, move || {
        let pb = NSPasteboard::generalPasteboard();
        if pb.changeCount() == written_change_count {
            pb.clearContents();
        }
    });

    Ok(())
}

/// Activates `pid` and polls up to `250ms` (`15ms` steps, cancellable) confirming that `pid`
/// actually became `NSWorkspace::sharedWorkspace().frontmostApplication()`. Refuses to proceed
/// if the window remains occluded (`MEDIUM-4`).
fn activate_app_by_pid_and_confirm(
    pid: i32,
    app_name: &str,
    cancel_check: Option<&CancelCheck>,
) -> Result<(), UiActionAbort> {
    if pid <= 0 || pid == std::process::id() as i32 {
        return Err(UiActionAbort::SelfProcessBlocked(
            "Refusing to activate Furifuri's own process.".to_owned(),
        ));
    }
    let alive = autoreleasepool(|_| {
        let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) else {
            return false;
        };
        if app.isTerminated() {
            return false;
        }
        #[allow(deprecated)]
        let _ = app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
        true
    });
    if !alive {
        return Err(UiActionAbort::TargetProcessExited(format!(
            "target application `{app_name}` (pid {pid}) is no longer running"
        )));
    }

    let deadline = Instant::now() + Duration::from_millis(ACTIVATION_CONFIRM_TIMEOUT_MS);
    let step = Duration::from_millis(ACTIVATION_CONFIRM_POLL_MS);
    loop {
        if cancel_check.is_some_and(|c| c()) {
            return Err(UiActionAbort::Cancelled);
        }
        let front_pid = autoreleasepool(|_| {
            NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .map(|a| a.processIdentifier())
        });
        if front_pid == Some(pid) {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(UiActionAbort::ActivationFailed(format!(
                "target application `{app_name}` (pid {pid}) did not become frontmost within {ACTIVATION_CONFIRM_TIMEOUT_MS}ms (frontmost pid: {front_pid:?}); aborting to avoid interacting with an occluded window."
            )));
        }
        std::thread::sleep((deadline - now).min(step));
    }
}

fn inspect_running_app_info(pid: i32) -> Option<ForegroundAppInfo> {
    if pid <= 0 {
        return None;
    }
    let (app_name, bundle_id) = autoreleasepool(|_| {
        let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
        if app.isTerminated() {
            return None;
        }
        let app_name = app
            .localizedName()
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty());
        let bundle_id = app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty());
        Some((app_name, bundle_id))
    })?;
    let window_title =
        read_frontmost_window_title_if_trusted(pid).filter(|t| !t.is_empty());
    Some(ForegroundAppInfo {
        pid: Some(pid),
        app_name,
        bundle_id,
        window_title,
    })
}

fn inspect_frontmost_app_info() -> ForegroundAppInfo {
    let (pid, app_name, bundle_id) = autoreleasepool(|_| {
        let Some(app) = NSWorkspace::sharedWorkspace().frontmostApplication() else {
            return (None, None, None);
        };
        let pid = app.processIdentifier();
        let app_name = app
            .localizedName()
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty());
        let bundle_id = app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty());
        (Some(pid), app_name, bundle_id)
    });
    let window_title = pid
        .and_then(read_frontmost_window_title_if_trusted)
        .filter(|t| !t.is_empty());
    ForegroundAppInfo {
        pid,
        app_name,
        bundle_id,
        window_title,
    }
}

fn read_ax_bool(elem: &OwnedAxElement, attr: &CFString) -> Option<bool> {
    let cf = elem.copy_attribute(attr).ok()?;
    cf.as_cf_type()
        .downcast_ref::<CFBoolean>()
        .map(CFBoolean::value)
}

fn read_ax_string_value(elem: &OwnedAxElement) -> Option<String> {
    if is_live_ax_element_secure(elem) {
        return None;
    }
    let attr = CFString::from_static_str("AXValue");
    let cf = elem.copy_attribute(&attr).ok()?;
    cf.as_cf_type()
        .downcast_ref::<CFString>()
        .map(ToString::to_string)
}

fn is_live_ax_element_secure(elem: &OwnedAxElement) -> bool {
    let _ = elem.set_messaging_timeout(0.2);
    let a_role = CFString::from_static_str("AXRole");
    let a_subrole = CFString::from_static_str("AXSubrole");
    let role = elem
        .copy_attribute(&a_role)
        .ok()
        .and_then(|cf| cf.as_cf_type().downcast_ref::<CFString>().map(ToString::to_string))
        .unwrap_or_default();
    let subrole = elem
        .copy_attribute(&a_subrole)
        .ok()
        .and_then(|cf| cf.as_cf_type().downcast_ref::<CFString>().map(ToString::to_string));
    is_secure_ax_role(&role, subrole.as_deref())
}

fn is_focused_element_secure_for_pid(pid: i32) -> bool {
    let Some(app_elem) = OwnedAxElement::application(pid) else {
        return false;
    };
    let _ = app_elem.set_messaging_timeout(0.2);
    let attr = CFString::from_static_str("AXFocusedUIElement");
    let Ok(cf) = app_elem.copy_attribute(&attr) else {
        return false;
    };
    let Some(focused_elem) = OwnedAxElement::from_cf(cf) else {
        return false;
    };
    is_live_ax_element_secure(&focused_elem)
}

// Keep unused import suppression clean in case future helpers use `null`/`c_void`.
const _: (*const c_void, fn() -> *const c_void) = (null(), null);
