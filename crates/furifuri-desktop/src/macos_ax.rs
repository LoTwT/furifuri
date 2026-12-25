//! Zero-extra-crate macOS Accessibility (`AXUIElement` / `AXValue`) FFI bindings
//! and read-only semantic tree reader ([`MacOsAxReaderExecutor`]).
//!
//! Safety & performance invariants:
//! 1. Direct C-ABI linkage against `ApplicationServices.framework` (verified against
//!    macOS SDK `HIServices/{AXUIElement,AXValue,AXError}.h`), with zero extra crates.
//! 2. Every `Copy*`/`Create*` non-null `CFTypeRef` is immediately wrapped in [`OwnedCfRef`]
//!    which calls `CFRelease` on `Drop` (zero leaks, zero double-free); ObjC calls run inside
//!    `objc2::rc::autoreleasepool`.
//! 3. Zero-prompt `AXIsProcessTrusted()` preflight before ANY AX IPC; `AXIsProcessTrustedWithOptions`
//!    with `kAXTrustedCheckOptionPrompt = kCFBooleanTrue` is called ONLY in `request_permission()`.
//! 4. Batch IPC reads via `AXUIElementCopyMultipleAttributeValues` (omitting `AXValue` from the
//!    initial batch so `AXSecureTextField` plaintext passwords are NEVER even queried over IPC).
//! 5. Per-PID on-demand `AXManualAccessibility = kCFBooleanTrue` wake-up + bounded backoff retry
//!    (`50ms -> 100ms -> 150ms`) strictly constrained by `budget.max_duration` and `cancel_check`.
//! 6. Shared [`SensitiveAppPolicy`] enforced before traversal and again once `window_title` is read.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::hash::{Hash, Hasher};
use std::ptr::{NonNull, null};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use furifuri_core::ScreenRect;
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSWorkspace;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFEqual, CFHash, CFIndex, CFNumber, CFString, CFType,
    CFTypeID, CGPoint, CGSize, ConcreteType, kCFBooleanTrue,
};

use crate::ax::{
    AX_MANUAL_WAKEUP_RETRY_DELAYS_MS, AX_SPARSE_INTERACTIVE_THRESHOLD, AxElementSnapshot,
    AxPermissionStatus, AxReadBudget, AxReaderExecutor, AxWindowSnapshot, CancelCheck,
    MAX_AX_ACTION_CHARS, MAX_AX_ACTIONS_PER_ELEMENT, MAX_AX_APP_NAME_CHARS,
    MAX_AX_BUNDLE_ID_CHARS, MAX_AX_LABEL_CHARS, MAX_AX_PLACEHOLDER_CHARS, MAX_AX_ROLE_CHARS,
    MAX_AX_VALUE_CHARS, MAX_AX_WINDOW_TITLE_CHARS, REDACTED_SECURE_VALUE,
    count_interactive_elements, is_chromium_or_electron_app, is_secure_ax_role,
    is_web_area_ax_role, next_ax_snapshot_id, role_may_be_editable, role_supports_semantic_value,
    sanitize_ax_text, sanitize_optional_ax_text, should_retain_ax_node,
    should_retry_manual_accessibility,
};
use crate::error::DesktopError;
use crate::sensitive_app::{ForegroundAppInfo, SensitiveAppPolicy};

/// macOS `AXError` (`typedef CF_ENUM(SInt32, AXError)` in `HIServices/AXError.h`).
pub type AXError = i32;

/// macOS `AXValueType` (`typedef CF_ENUM(UInt32, AXValueType)` in `HIServices/AXValue.h`).
pub type AXValueType = u32;

/// macOS `AXCopyMultipleAttributeOptions` (`UInt32` in `HIServices/AXUIElement.h`).
pub type AXCopyMultipleAttributeOptions = u32;

/// CoreFoundation `Boolean` (`unsigned char`).
pub type CFBooleanByte = u8;

/// Raw CoreFoundation opaque pointer alias (`CFTypeRef`).
pub type RawCFTypeRef = *const c_void;

pub const K_AX_ERROR_SUCCESS: AXError = 0;
pub const K_AX_ERROR_API_DISABLED: AXError = -25211;

pub const K_AX_VALUE_TYPE_CGPOINT: AXValueType = 1;
pub const K_AX_VALUE_TYPE_CGSIZE: AXValueType = 2;

/// Maximum retained snapshots kept in the in-process handle cache (bounded memory).
const MAX_CACHED_SNAPSHOTS: usize = 4;

/// Maximum `(pid, bundle_id)` entries retained in the on-demand `AXManualAccessibility`
/// wake-up cache (bounded LRU preventing unbounded growth and PID-reuse collisions).
const MAX_AWAKENED_PIDS: usize = 256;

/// Maximum children enqueued from any single container node (prevents giant tables
/// from exhausting traversal budget or memory).
const MAX_CHILDREN_PER_NODE: usize = 128;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(cf: RawCFTypeRef) -> RawCFTypeRef;
    fn CFRelease(cf: RawCFTypeRef);
    fn CFGetTypeID(cf: RawCFTypeRef) -> CFTypeID;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: RawCFTypeRef;

    fn AXIsProcessTrusted() -> CFBooleanByte;
    fn AXIsProcessTrustedWithOptions(options: RawCFTypeRef) -> CFBooleanByte;

    fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXUIElementCreateApplication(pid: i32) -> RawCFTypeRef;
    fn AXUIElementSetMessagingTimeout(element: RawCFTypeRef, timeout_in_seconds: f32) -> AXError;
    fn AXUIElementCopyMultipleAttributeValues(
        element: RawCFTypeRef,
        attributes: RawCFTypeRef,
        options: AXCopyMultipleAttributeOptions,
        values: *mut RawCFTypeRef,
    ) -> AXError;
    fn AXUIElementCopyAttributeValue(
        element: RawCFTypeRef,
        attribute: RawCFTypeRef,
        value: *mut RawCFTypeRef,
    ) -> AXError;
    fn AXUIElementSetAttributeValue(
        element: RawCFTypeRef,
        attribute: RawCFTypeRef,
        value: RawCFTypeRef,
    ) -> AXError;
    fn AXUIElementIsAttributeSettable(
        element: RawCFTypeRef,
        attribute: RawCFTypeRef,
        settable: *mut CFBooleanByte,
    ) -> AXError;
    fn AXUIElementPerformAction(element: RawCFTypeRef, action: RawCFTypeRef) -> AXError;
    fn AXUIElementCopyActionNames(element: RawCFTypeRef, names: *mut RawCFTypeRef) -> AXError;
    fn AXUIElementCopyElementAtPosition(
        application: RawCFTypeRef,
        x: f32,
        y: f32,
        element: *mut RawCFTypeRef,
    ) -> AXError;

    fn AXValueGetTypeID() -> CFTypeID;
    fn AXValueGetType(value: RawCFTypeRef) -> AXValueType;
    fn AXValueGetValue(
        value: RawCFTypeRef,
        the_type: AXValueType,
        value_ptr: *mut c_void,
    ) -> CFBooleanByte;
}

/// RAII handle owning a `+1`-retained CoreFoundation object (`CFRelease` on `Drop`).
#[derive(Debug)]
pub struct OwnedCfRef {
    ptr: NonNull<c_void>,
}

impl OwnedCfRef {
    /// Takes ownership of a pointer already carrying a `+1` retain count (from a CoreFoundation
    /// or HIServices `Create*` / `Copy*` function). Returns `None` if `ptr` is null.
    ///
    /// # Safety
    /// Caller must ensure `ptr` is either null or a valid CFTypeRef with an owned `+1` retain.
    pub unsafe fn from_create_rule(ptr: RawCFTypeRef) -> Option<Self> {
        NonNull::new(ptr.cast_mut()).map(|nn| Self { ptr: nn })
    }

    /// Retains a borrowed CFTypeRef (`Get` rule, e.g. from `CFArrayGetValueAtIndex`).
    ///
    /// # Safety
    /// Caller must ensure `ptr` is either null or a valid live CFTypeRef.
    pub unsafe fn from_get_rule(ptr: RawCFTypeRef) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is verified non-null and valid by caller contract.
        let retained = unsafe { CFRetain(ptr) };
        NonNull::new(retained.cast_mut()).map(|nn| Self { ptr: nn })
    }

    #[inline]
    pub fn as_raw(&self) -> RawCFTypeRef {
        self.ptr.as_ptr().cast_const()
    }

    #[inline]
    pub fn as_cf_type(&self) -> &CFType {
        // SAFETY: `OwnedCfRef` holds a valid non-null CFTypeRef alive for `&self`.
        unsafe { &*self.ptr.as_ptr().cast::<CFType>() }
    }

    #[inline]
    pub fn type_id(&self) -> CFTypeID {
        // SAFETY: `self.ptr` is a valid retained CFTypeRef.
        unsafe { CFGetTypeID(self.as_raw()) }
    }
}

impl Clone for OwnedCfRef {
    fn clone(&self) -> Self {
        // SAFETY: `self.ptr` is a valid live CFTypeRef; `CFRetain` returns the same non-null ref.
        let retained = unsafe { CFRetain(self.as_raw()) };
        Self {
            ptr: NonNull::new(retained.cast_mut())
                .expect("CFRetain returned null for live CFTypeRef"),
        }
    }
}

impl Drop for OwnedCfRef {
    fn drop(&mut self) {
        // SAFETY: `OwnedCfRef` exclusively owns one `+1` retain count on `self.ptr`.
        unsafe { CFRelease(self.as_raw()) };
    }
}

/// RAII wrapper specifically around a retained macOS `AXUIElementRef`.
///
/// macOS HIServices `AXUIElementRef` is an immutable IPC handle backed by a process Mach port
/// and is safe to store, clone (`CFRetain`), message, and release (`CFRelease`) across threads.
#[derive(Debug, Clone)]
pub struct OwnedAxElement(OwnedCfRef);

// SAFETY: `AXUIElementRef` is an immutable Mach-port-backed CF handle safe across threads.
unsafe impl Send for OwnedAxElement {}
// SAFETY: `AXUIElementRef` has no unsynchronized interior mutability; HIServices serializes IPC.
unsafe impl Sync for OwnedAxElement {}

impl PartialEq for OwnedAxElement {
    fn eq(&self, other: &Self) -> bool {
        CFEqual(Some(self.0.as_cf_type()), Some(other.0.as_cf_type()))
    }
}

impl Eq for OwnedAxElement {}

impl Hash for OwnedAxElement {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let h = CFHash(Some(self.0.as_cf_type()));
        h.hash(state);
    }
}

impl OwnedAxElement {
    /// Creates the top-level `AXUIElementRef` for `pid`.
    pub fn application(pid: i32) -> Option<Self> {
        if pid <= 0 {
            return None;
        }
        // SAFETY: `AXUIElementCreateApplication` follows the CoreFoundation Create Rule.
        let raw = unsafe { AXUIElementCreateApplication(pid) };
        let owned = unsafe { OwnedCfRef::from_create_rule(raw) }?;
        Some(Self(owned))
    }

    /// Wraps an [`OwnedCfRef`] only if its CoreFoundation type ID matches `AXUIElementGetTypeID()`.
    pub fn from_cf(cf: OwnedCfRef) -> Option<Self> {
        // SAFETY: `AXUIElementGetTypeID` has no preconditions.
        if cf.type_id() == unsafe { AXUIElementGetTypeID() } {
            Some(Self(cf))
        } else {
            None
        }
    }

    #[inline]
    pub fn as_raw(&self) -> RawCFTypeRef {
        self.0.as_raw()
    }

    /// Sets the per-element Mach IPC timeout via `AXUIElementSetMessagingTimeout`.
    pub fn set_messaging_timeout(&self, timeout_secs: f32) -> Result<(), AXError> {
        // SAFETY: `self.as_raw()` is a valid retained `AXUIElementRef`.
        let err = unsafe { AXUIElementSetMessagingTimeout(self.as_raw(), timeout_secs) };
        if err == K_AX_ERROR_SUCCESS {
            Ok(())
        } else {
            Err(err)
        }
    }

    /// Copies a single attribute value via `AXUIElementCopyAttributeValue`.
    pub fn copy_attribute(&self, attr: &CFString) -> Result<OwnedCfRef, AXError> {
        let mut out: RawCFTypeRef = null();
        let attr_raw: RawCFTypeRef = (attr as *const CFString).cast();
        // SAFETY: `self.as_raw()` and `attr_raw` are valid CF refs; `out` receives `+1` retained value.
        let err = unsafe { AXUIElementCopyAttributeValue(self.as_raw(), attr_raw, &mut out) };
        if err != K_AX_ERROR_SUCCESS {
            return Err(err);
        }
        // SAFETY: On `kAXErrorSuccess`, `out` follows the Copy Rule (`+1` retain).
        unsafe { OwnedCfRef::from_create_rule(out) }.ok_or(err)
    }

    /// Batch-copies multiple attributes in a single Mach IPC round-trip using
    /// `AXUIElementCopyMultipleAttributeValues(..., options = 0, ...)`.
    pub fn copy_multiple_attributes(&self, attrs: &CFArray<CFString>) -> Result<OwnedCfRef, AXError> {
        let mut out: RawCFTypeRef = null();
        let attrs_raw: RawCFTypeRef = (attrs as *const CFArray<CFString>).cast();
        // SAFETY: `self.as_raw()` and `attrs_raw` are valid CF refs; `options = 0` lets individual
        // missing attributes appear as error/null entries without aborting the batch.
        let err = unsafe {
            AXUIElementCopyMultipleAttributeValues(self.as_raw(), attrs_raw, 0, &mut out)
        };
        if err != K_AX_ERROR_SUCCESS {
            return Err(err);
        }
        // SAFETY: On `kAXErrorSuccess`, `out` is a `+1`-retained `CFArrayRef`.
        unsafe { OwnedCfRef::from_create_rule(out) }.ok_or(err)
    }

    /// Writes an attribute value via `AXUIElementSetAttributeValue`.
    pub fn set_attribute_bool(&self, attr: &CFString, value: bool) -> Result<(), AXError> {
        let cf_bool = if value {
            // SAFETY: `kCFBooleanTrue` is a static CoreFoundation singleton.
            unsafe { kCFBooleanTrue }
        } else {
            // SAFETY: `kCFBooleanFalse` is a static CoreFoundation singleton.
            unsafe { objc2_core_foundation::kCFBooleanFalse }
        };
        let Some(cf_bool) = cf_bool else {
            return Err(-25200);
        };
        let attr_raw: RawCFTypeRef = (attr as *const CFString).cast();
        let val_raw: RawCFTypeRef = (cf_bool as *const CFBoolean).cast();
        // SAFETY: All three pointers are valid CoreFoundation references.
        let err = unsafe { AXUIElementSetAttributeValue(self.as_raw(), attr_raw, val_raw) };
        if err == K_AX_ERROR_SUCCESS {
            Ok(())
        } else {
            Err(err)
        }
    }

    /// Queries whether `attr` is settable via `AXUIElementIsAttributeSettable`.
    pub fn is_attribute_settable(&self, attr: &CFString) -> Result<bool, AXError> {
        let mut settable: CFBooleanByte = 0;
        let attr_raw: RawCFTypeRef = (attr as *const CFString).cast();
        // SAFETY: `self.as_raw()` and `attr_raw` are valid CF refs; `settable` is writable.
        let err = unsafe { AXUIElementIsAttributeSettable(self.as_raw(), attr_raw, &mut settable) };
        if err == K_AX_ERROR_SUCCESS {
            Ok(settable != 0)
        } else {
            Err(err)
        }
    }

    /// Lists supported action names via `AXUIElementCopyActionNames`.
    pub fn copy_action_names(&self) -> Vec<String> {
        let mut out: RawCFTypeRef = null();
        // SAFETY: `self.as_raw()` is a valid `AXUIElementRef`; `out` follows Copy Rule.
        let err = unsafe { AXUIElementCopyActionNames(self.as_raw(), &mut out) };
        if err != K_AX_ERROR_SUCCESS {
            return Vec::new();
        }
        let Some(owned) = (unsafe { OwnedCfRef::from_create_rule(out) }) else {
            return Vec::new();
        };
        extract_cf_string_array(owned.as_raw(), MAX_AX_ACTIONS_PER_ELEMENT, MAX_AX_ACTION_CHARS)
    }

    /// Performs an Accessibility action (e.g. `"AXPress"`) via `AXUIElementPerformAction`.
    pub fn perform_action(&self, action: &str) -> Result<(), AXError> {
        let cf_action = CFString::from_str(action);
        let action_raw: RawCFTypeRef = (&*cf_action as *const CFString).cast();
        // SAFETY: `self.as_raw()` and `action_raw` are valid CF refs.
        let err = unsafe { AXUIElementPerformAction(self.as_raw(), action_raw) };
        if err == K_AX_ERROR_SUCCESS {
            Ok(())
        } else {
            Err(err)
        }
    }

    /// Hit-tests the Accessibility element at global CoreGraphics logical Point `(x, y)`
    /// via `AXUIElementCopyElementAtPosition`.
    pub fn element_at_position(&self, x: f32, y: f32) -> Result<OwnedAxElement, AXError> {
        let mut out: RawCFTypeRef = null();
        // SAFETY: `self.as_raw()` is a valid application or system-wide `AXUIElementRef`.
        let err = unsafe { AXUIElementCopyElementAtPosition(self.as_raw(), x, y, &mut out) };
        if err != K_AX_ERROR_SUCCESS {
            return Err(err);
        }
        let owned = unsafe { OwnedCfRef::from_create_rule(out) }.ok_or(-25212)?;
        OwnedAxElement::from_cf(owned).ok_or(-25202)
    }
}

/// Zero-prompt read-only check of macOS Accessibility permission (`AXIsProcessTrusted()`).
pub fn is_accessibility_trusted() -> bool {
    // SAFETY: `AXIsProcessTrusted` takes no arguments and never prompts.
    unsafe { AXIsProcessTrusted() != 0 }
}

/// Explicitly requests macOS Accessibility permission via
/// `AXIsProcessTrustedWithOptions({ kAXTrustedCheckOptionPrompt: kCFBooleanTrue })`.
pub fn request_accessibility_permission() -> bool {
    autoreleasepool(|_| unsafe {
        let key_raw = kAXTrustedCheckOptionPrompt;
        let Some(cf_true) = kCFBooleanTrue else {
            return AXIsProcessTrusted() != 0;
        };
        if key_raw.is_null() {
            return AXIsProcessTrusted() != 0;
        }
        let key_ref: &CFString = &*key_raw.cast::<CFString>();
        let dict = CFDictionary::<CFString, CFBoolean>::from_slices(&[key_ref], &[cf_true]);
        let dict_raw: RawCFTypeRef = (&*dict as *const CFDictionary<CFString, CFBoolean>).cast();
        AXIsProcessTrustedWithOptions(dict_raw) != 0
    })
}

/// Lightweight helper reading only the focused window title when Accessibility is ALREADY
/// granted (never prompts, bounded by a 100ms Mach IPC timeout).
///
/// Distinguishes:
/// - `Some("")`: successfully inspected a live frontmost window whose `AXTitle` is empty/unset;
/// - `Some(title)`: successfully read a non-empty sanitized window title;
/// - `None`: untrusted Accessibility, invalid PID, or unable to resolve a frontmost window.
pub(crate) fn read_frontmost_window_title_if_trusted(pid: i32) -> Option<String> {
    if pid <= 0 || !is_accessibility_trusted() {
        return None;
    }
    let app_elem = OwnedAxElement::application(pid)?;
    let _ = app_elem.set_messaging_timeout(0.1);
    let win_elem = resolve_frontmost_window_element(&app_elem)?;
    // `<HIServices/AXUIElement.h>`: per-element messaging timeouts are NOT inherited by children.
    let _ = win_elem.set_messaging_timeout(0.1);
    let attr_title = CFString::from_static_str("AXTitle");
    match win_elem.copy_attribute(&attr_title) {
        Ok(raw_title) => {
            let title = cf_to_string(raw_title.as_raw())?;
            Some(sanitize_ax_text(&title, MAX_AX_WINDOW_TITLE_CHARS))
        }
        Err(_) => Some(String::new()),
    }
}

/// Reads the live `(AXPosition, AXSize)` screen frame in global logical Points for `elem`
/// using a single batch Mach IPC call. Returns `None` if the element handle is stale/invalid
/// or has non-positive dimensions.
pub(crate) fn read_element_frame(elem: &OwnedAxElement) -> Option<ScreenRect> {
    let _ = elem.set_messaging_timeout(0.2);
    let a_pos = CFString::from_static_str("AXPosition");
    let a_size = CFString::from_static_str("AXSize");
    let attrs = CFArray::<CFString>::from_objects(&[&*a_pos, &*a_size]);
    let values_cf = elem.copy_multiple_attributes(&attrs).ok()?;
    let arr = values_cf.as_cf_type().downcast_ref::<CFArray>()?;
    if arr.len() < 2 {
        return None;
    }
    // SAFETY: `arr.len() >= 2` verified above.
    let pos = extract_ax_cgpoint(unsafe { arr.value_at_index(0) })?;
    let size = extract_ax_cgsize(unsafe { arr.value_at_index(1) })?;
    if size.width > 0.0 && size.height > 0.0 {
        Some(ScreenRect::new(pos.x, pos.y, size.width, size.height))
    } else {
        None
    }
}

#[derive(Debug)]
struct StoredAxSnapshot {
    snapshot_id: String,
    pid: i32,
    handles: HashMap<String, OwnedAxElement>,
}

/// Production macOS Accessibility semantic tree reader.
///
/// Maintains:
/// - `awakened_pids`: bounded LRU cache (`<= 256` entries) of `(pid, bundle_id)` pairs for
///   which `AXManualAccessibility = true` has been enabled on demand;
/// - `snapshots`: bounded in-process cache mapping `(snapshot_id, element_id)` to retained
///   [`OwnedAxElement`] handles for downstream M4-PR3 action execution;
/// - `sensitive_policy`: shared [`SensitiveAppPolicy`] enforced before traversal and after
///   reading `window_title`.
pub struct MacOsAxReaderExecutor {
    sensitive_policy: Arc<SensitiveAppPolicy>,
    awakened_pids: Mutex<VecDeque<(i32, Option<String>)>>,
    snapshots: Mutex<VecDeque<StoredAxSnapshot>>,
}

impl Default for MacOsAxReaderExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsAxReaderExecutor {
    pub fn new() -> Self {
        Self::with_sensitive_policy(Arc::new(SensitiveAppPolicy::default()))
    }

    pub fn with_sensitive_policy(sensitive_policy: Arc<SensitiveAppPolicy>) -> Self {
        Self {
            sensitive_policy,
            awakened_pids: Mutex::new(VecDeque::with_capacity(MAX_AWAKENED_PIDS.min(32))),
            snapshots: Mutex::new(VecDeque::with_capacity(MAX_CACHED_SNAPSHOTS)),
        }
    }

    /// Looks up a previously captured [`OwnedAxElement`] handle by `(snapshot_id, element_id)`.
    pub fn resolve_element_handle(
        &self,
        snapshot_id: &str,
        element_id: &str,
    ) -> Option<(i32, OwnedAxElement)> {
        let guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .iter()
            .rev()
            .find(|s| s.snapshot_id == snapshot_id)
            .and_then(|s| s.handles.get(element_id).cloned().map(|h| (s.pid, h)))
    }

    fn store_snapshot_handles(
        &self,
        snapshot_id: String,
        pid: i32,
        handles: HashMap<String, OwnedAxElement>,
    ) {
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        while guard.len() >= MAX_CACHED_SNAPSHOTS {
            guard.pop_front();
        }
        guard.push_back(StoredAxSnapshot {
            snapshot_id,
            pid,
            handles,
        });
    }

    /// Records `(pid, bundle_id)` in the bounded LRU cache. Returns `true` if this identity
    /// was newly inserted (i.e. first time awakened or PID was reused by a different bundle).
    fn mark_pid_awakened(&self, pid: i32, bundle_id: Option<&str>) -> bool {
        let key = (pid, bundle_id.map(ToOwned::to_owned));
        let mut guard = self.awakened_pids.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = guard.iter().position(|entry| entry == &key) {
            let existing = guard.remove(pos).expect("index verified by position()");
            guard.push_back(existing);
            return false;
        }
        // Evict any stale entry carrying the same PID under a different bundle ID.
        guard.retain(|(p, _)| *p != pid);
        while guard.len() >= MAX_AWAKENED_PIDS {
            guard.pop_front();
        }
        guard.push_back(key);
        true
    }

    fn is_pid_awakened(&self, pid: i32, bundle_id: Option<&str>) -> bool {
        let guard = self.awakened_pids.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .iter()
            .any(|(p, bid)| *p == pid && bid.as_deref() == bundle_id)
    }
}

impl AxReaderExecutor for MacOsAxReaderExecutor {
    fn permission_status(&self) -> AxPermissionStatus {
        if is_accessibility_trusted() {
            AxPermissionStatus::Granted
        } else {
            AxPermissionStatus::Denied
        }
    }

    fn request_permission(&self) -> bool {
        request_accessibility_permission()
    }

    fn read_frontmost_window_tree(
        &self,
        budget: &AxReadBudget,
        cancel_check: Option<&CancelCheck>,
    ) -> Result<AxWindowSnapshot, DesktopError> {
        let budget = budget.normalized();
        let started = Instant::now();

        // Guardrail #1: Mandatory zero-prompt preflight before ANY AX IPC.
        if !is_accessibility_trusted() {
            return Err(DesktopError::PermissionRequired(
                "macOS Accessibility permission is not granted. Enable it in System Settings -> Privacy & Security -> Accessibility."
                    .to_owned(),
            ));
        }

        if cancel_check.is_some_and(|c| c()) {
            return Err(DesktopError::TimedOut(
                "AX tree read cancelled before start".to_owned(),
            ));
        }

        let (pid, raw_app_name, raw_bundle_id) = autoreleasepool(|_| {
            let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
            let pid = app.processIdentifier();
            let app_name = app
                .localizedName()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let bundle_id = app
                .bundleIdentifier()
                .map(|s| s.to_string())
                .filter(|s| !s.trim().is_empty());
            Some((pid, app_name, bundle_id))
        })
        .ok_or_else(|| {
            DesktopError::NotFound("no frontmost macOS application available".to_owned())
        })?;

        // Guardrail #5 (early pre-IPC check): block password managers immediately.
        let pre_fg = ForegroundAppInfo {
            pid: Some(pid),
            app_name: Some(raw_app_name.clone()),
            bundle_id: raw_bundle_id.clone(),
            window_title: None,
        };
        if let Some(blocked) = self.sensitive_policy.check(&pre_fg) {
            return Err(DesktopError::SensitiveAppBlocked(blocked));
        }

        let app_elem = OwnedAxElement::application(pid).ok_or_else(|| {
            DesktopError::ExecutionFailed(format!(
                "AXUIElementCreateApplication returned null for pid {pid}"
            ))
        })?;

        // Guardrail #2: Per-app Mach IPC messaging timeout.
        let _ = app_elem.set_messaging_timeout(budget.messaging_timeout_secs);

        // Guardrail #3: On-demand per-PID AXManualAccessibility for Chromium / Electron apps.
        let mut newly_awakened = false;
        let is_web_app =
            is_chromium_or_electron_app(raw_bundle_id.as_deref(), Some(raw_app_name.as_str()));
        if is_web_app && !self.is_pid_awakened(pid, raw_bundle_id.as_deref()) {
            let manual_attr = CFString::from_static_str("AXManualAccessibility");
            let _ = app_elem.set_attribute_bool(&manual_attr, true);
            newly_awakened = self.mark_pid_awakened(pid, raw_bundle_id.as_deref());
        }

        let win_elem = resolve_frontmost_window_element(&app_elem).ok_or_else(|| {
            DesktopError::NotFound(format!(
                "frontmost application `{}` (pid {pid}) has no accessible window",
                sanitize_ax_text(&raw_app_name, MAX_AX_APP_NAME_CHARS)
            ))
        })?;
        let _ = win_elem.set_messaging_timeout(budget.messaging_timeout_secs);

        let (raw_window_title, window_frame) = read_window_metadata(&win_elem);

        // Guardrail #5 (post-window-title check): catches System Settings privacy panels!
        let full_fg = ForegroundAppInfo {
            pid: Some(pid),
            app_name: Some(raw_app_name.clone()),
            bundle_id: raw_bundle_id.clone(),
            window_title: Some(raw_window_title.clone()),
        };
        if let Some(blocked) = self.sensitive_policy.check(&full_fg) {
            return Err(DesktopError::SensitiveAppBlocked(blocked));
        }

        let mut best_scan = traverse_window_tree(&win_elem, &budget, started, cancel_check)?;

        // Guardrail #3 (fallback wake-up + bounded backoff retry if interactive tree is sparse
        // after excluding traffic-light buttons, or if a newly awakened Chromium/Electron window
        // has not exposed an AXWebArea / AXDocument yet):
        let mut interactive_count = count_interactive_elements(&best_scan.elements);
        if should_retry_manual_accessibility(
            is_web_app,
            newly_awakened,
            interactive_count,
            best_scan.saw_web_area,
        ) && !best_scan.cancelled
            && started.elapsed() < budget.max_duration
        {
            let mut should_backoff = newly_awakened;
            if interactive_count < AX_SPARSE_INTERACTIVE_THRESHOLD {
                // Idempotently (re-)send AXManualAccessibility when tree is still sparse
                // (e.g. Electron window created after initial wake-up or previously unrecognized app).
                let manual_attr = CFString::from_static_str("AXManualAccessibility");
                let _ = app_elem.set_attribute_bool(&manual_attr, true);
                let inserted = self.mark_pid_awakened(pid, raw_bundle_id.as_deref());
                should_backoff = should_backoff || inserted || is_web_app;
            }

            if should_backoff {
                for &delay_ms in AX_MANUAL_WAKEUP_RETRY_DELAYS_MS {
                    let Some(remaining) = budget.max_duration.checked_sub(started.elapsed()) else {
                        break;
                    };
                    // Leave at least 25ms for a final scan pass within the budget.
                    if remaining < Duration::from_millis(30) {
                        break;
                    }
                    let sleep_for = Duration::from_millis(delay_ms)
                        .min(remaining.saturating_sub(Duration::from_millis(25)));
                    if sleep_cancellable(sleep_for, cancel_check) {
                        return Err(DesktopError::TimedOut(
                            "AX tree read cancelled during manual accessibility backoff".to_owned(),
                        ));
                    }
                    if started.elapsed() >= budget.max_duration {
                        break;
                    }
                    let retry_win = resolve_frontmost_window_element(&app_elem)
                        .unwrap_or_else(|| win_elem.clone());
                    let _ = retry_win.set_messaging_timeout(budget.messaging_timeout_secs);
                    let retry_scan =
                        traverse_window_tree(&retry_win, &budget, started, cancel_check)?;
                    let retry_interactive = count_interactive_elements(&retry_scan.elements);
                    let better_web = retry_scan.saw_web_area && !best_scan.saw_web_area;
                    if better_web
                        || retry_interactive > interactive_count
                        || (retry_interactive == interactive_count
                            && retry_scan.elements.len() > best_scan.elements.len())
                    {
                        best_scan = retry_scan;
                        interactive_count = retry_interactive;
                    }
                    if !should_retry_manual_accessibility(
                        is_web_app,
                        newly_awakened,
                        interactive_count,
                        best_scan.saw_web_area,
                    ) {
                        break;
                    }
                }
            }
        }

        let snapshot_id = next_ax_snapshot_id();
        self.store_snapshot_handles(snapshot_id.clone(), pid, best_scan.handles);

        Ok(AxWindowSnapshot {
            snapshot_id,
            pid,
            app_name: sanitize_ax_text(&raw_app_name, MAX_AX_APP_NAME_CHARS),
            bundle_id: sanitize_optional_ax_text(raw_bundle_id.as_deref(), MAX_AX_BUNDLE_ID_CHARS),
            window_title: sanitize_ax_text(&raw_window_title, MAX_AX_WINDOW_TITLE_CHARS),
            window_frame,
            truncated: best_scan.truncated,
            elapsed_ms: started.elapsed().as_millis() as u64,
            elements: best_scan.elements,
        })
    }

    fn take_snapshot_handles(
        &self,
        snapshot_id: &str,
    ) -> Option<HashMap<String, OwnedAxElement>> {
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        let pos = guard.iter().rposition(|s| s.snapshot_id == snapshot_id)?;
        guard.remove(pos).map(|s| s.handles)
    }
}

struct TraversalResult {
    elements: Vec<AxElementSnapshot>,
    handles: HashMap<String, OwnedAxElement>,
    truncated: bool,
    cancelled: bool,
    saw_web_area: bool,
}

/// Sleeps for `duration` in `10ms` slices; returns `true` if `cancel_check` triggered.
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

fn resolve_frontmost_window_element(app_elem: &OwnedAxElement) -> Option<OwnedAxElement> {
    let focused_attr = CFString::from_static_str("AXFocusedWindow");
    if let Ok(cf) = app_elem.copy_attribute(&focused_attr)
        && let Some(win) = OwnedAxElement::from_cf(cf)
    {
        return Some(win);
    }

    let main_attr = CFString::from_static_str("AXMainWindow");
    if let Ok(cf) = app_elem.copy_attribute(&main_attr)
        && let Some(win) = OwnedAxElement::from_cf(cf)
    {
        return Some(win);
    }

    let windows_attr = CFString::from_static_str("AXWindows");
    if let Ok(cf) = app_elem.copy_attribute(&windows_attr) {
        let list = extract_ax_children(cf.as_raw(), 1).0;
        if let Some(first) = list.into_iter().next() {
            return Some(first);
        }
    }

    None
}

fn read_window_metadata(win_elem: &OwnedAxElement) -> (String, Option<ScreenRect>) {
    let a_title = CFString::from_static_str("AXTitle");
    let a_pos = CFString::from_static_str("AXPosition");
    let a_size = CFString::from_static_str("AXSize");
    let attrs = CFArray::<CFString>::from_objects(&[&*a_title, &*a_pos, &*a_size]);

    let Ok(values_cf) = win_elem.copy_multiple_attributes(&attrs) else {
        return (String::new(), None);
    };
    let Some(arr) = values_cf.as_cf_type().downcast_ref::<CFArray>() else {
        return (String::new(), None);
    };
    let len = arr.len();
    let title = if len > 0 {
        // SAFETY: `0 < len`.
        let ptr = unsafe { arr.value_at_index(0) };
        cf_to_string(ptr).unwrap_or_default()
    } else {
        String::new()
    };
    let pos = if len > 1 {
        // SAFETY: `1 < len`.
        extract_ax_cgpoint(unsafe { arr.value_at_index(1) })
    } else {
        None
    };
    let size = if len > 2 {
        // SAFETY: `2 < len`.
        extract_ax_cgsize(unsafe { arr.value_at_index(2) })
    } else {
        None
    };
    let frame = match (pos, size) {
        (Some(p), Some(s)) if s.width >= 0.0 && s.height >= 0.0 => {
            Some(ScreenRect::new(p.x, p.y, s.width, s.height))
        }
        _ => None,
    };
    (title, frame)
}

fn traverse_window_tree(
    win_elem: &OwnedAxElement,
    budget: &AxReadBudget,
    started: Instant,
    cancel_check: Option<&CancelCheck>,
) -> Result<TraversalResult, DesktopError> {
    // Batch attribute names queried in ONE single Mach IPC round-trip per visited node.
    // SECURITY: `AXValue` is intentionally OMITTED from this batch so `AXSecureTextField`
    // plaintext passwords are NEVER even requested over Mach IPC!
    let a_role = CFString::from_static_str("AXRole");
    let a_subrole = CFString::from_static_str("AXSubrole");
    let a_title = CFString::from_static_str("AXTitle");
    let a_desc = CFString::from_static_str("AXDescription");
    let a_help = CFString::from_static_str("AXHelp");
    let a_placeholder = CFString::from_static_str("AXPlaceholderValue");
    let a_enabled = CFString::from_static_str("AXEnabled");
    let a_focused = CFString::from_static_str("AXFocused");
    let a_position = CFString::from_static_str("AXPosition");
    let a_size = CFString::from_static_str("AXSize");
    let a_children = CFString::from_static_str("AXChildren");
    let a_value = CFString::from_static_str("AXValue");

    let batch_attrs = CFArray::<CFString>::from_objects(&[
        &*a_role,        // 0
        &*a_subrole,     // 1
        &*a_title,       // 2
        &*a_desc,        // 3
        &*a_help,        // 4
        &*a_placeholder, // 5
        &*a_enabled,     // 6
        &*a_focused,     // 7
        &*a_position,    // 8
        &*a_size,        // 9
        &*a_children,    // 10
    ]);

    let max_visited_raw = budget.max_nodes.saturating_mul(8).max(1500);
    let mut visited_raw: usize = 0;
    let mut truncated = false;
    let mut saw_web_area = false;
    let mut elements: Vec<AxElementSnapshot> = Vec::new();
    let mut handles: HashMap<String, OwnedAxElement> = HashMap::new();
    let mut visited: HashSet<OwnedAxElement> = HashSet::new();
    visited.insert(win_elem.clone());

    let mut queue: VecDeque<(OwnedAxElement, usize, bool)> = VecDeque::new();
    // Seed BFS from the window's direct children (depth 1, ancestor_in_web_area = false).
    if let Ok(children_cf) = win_elem.copy_attribute(&a_children) {
        let (children, clipped) = extract_ax_children(children_cf.as_raw(), MAX_CHILDREN_PER_NODE);
        if clipped {
            truncated = true;
        }
        for child in children {
            if visited.insert(child.clone()) {
                queue.push_back((child, 1, false));
            }
        }
    }

    while let Some((elem, depth, ancestor_in_web_area)) = queue.pop_front() {
        if cancel_check.is_some_and(|c| c()) {
            return Err(DesktopError::TimedOut(
                "AX tree traversal cancelled".to_owned(),
            ));
        }
        if started.elapsed() >= budget.max_duration {
            truncated = true;
            break;
        }
        if elements.len() >= budget.max_nodes {
            truncated = true;
            break;
        }
        if visited_raw >= max_visited_raw {
            truncated = true;
            break;
        }
        visited_raw += 1;

        // `<HIServices/AXUIElement.h>`: messaging timeouts apply strictly to the individual
        // AXUIElementRef (not inherited by children). Pure in-process field write, zero IPC.
        let _ = elem.set_messaging_timeout(budget.messaging_timeout_secs);

        let values_cf = match elem.copy_multiple_attributes(&batch_attrs) {
            Ok(cf) => cf,
            Err(K_AX_ERROR_API_DISABLED) => {
                return Err(DesktopError::PermissionRequired(
                    "macOS Accessibility API is disabled or permission was revoked.".to_owned(),
                ));
            }
            Err(_) => continue,
        };

        let Some(arr) = values_cf.as_cf_type().downcast_ref::<CFArray>() else {
            continue;
        };
        if arr.len() < 11 {
            continue;
        }

        // SAFETY: `arr.len() >= 11` verified above.
        let p_role = unsafe { arr.value_at_index(0) };
        let p_subrole = unsafe { arr.value_at_index(1) };
        let p_title = unsafe { arr.value_at_index(2) };
        let p_desc = unsafe { arr.value_at_index(3) };
        let p_help = unsafe { arr.value_at_index(4) };
        let p_placeholder = unsafe { arr.value_at_index(5) };
        let p_enabled = unsafe { arr.value_at_index(6) };
        let p_focused = unsafe { arr.value_at_index(7) };
        let p_pos = unsafe { arr.value_at_index(8) };
        let p_size = unsafe { arr.value_at_index(9) };
        let p_children = unsafe { arr.value_at_index(10) };

        let role = cf_to_string(p_role)
            .map(|s| sanitize_ax_text(&s, MAX_AX_ROLE_CHARS))
            .unwrap_or_default();
        let subrole = cf_to_string(p_subrole)
            .map(|s| sanitize_ax_text(&s, MAX_AX_ROLE_CHARS))
            .filter(|s| !s.is_empty());

        if matches!(role.as_str(), "AXWebArea" | "AXDocument") {
            saw_web_area = true;
        }
        let node_in_web_area =
            ancestor_in_web_area || is_web_area_ax_role(&role, subrole.as_deref());

        // Guardrail #4 & Follow-up-3: determine secure role BEFORE enqueuing children so we
        // never traverse inside an AXSecureTextField's internal sub-elements or query AXValue.
        let is_secure = is_secure_ax_role(&role, subrole.as_deref());

        // Enqueue children (deduplicated via CFHash/CFEqual) if non-secure and within depth budget.
        if !is_secure {
            if depth < budget.max_depth && !p_children.is_null() {
                let (children, clipped) =
                    extract_ax_children(p_children, MAX_CHILDREN_PER_NODE);
                if clipped {
                    truncated = true;
                }
                for child in children {
                    if visited.insert(child.clone()) {
                        queue.push_back((child, depth + 1, node_in_web_area));
                    }
                }
            } else if depth >= budget.max_depth
                && !p_children.is_null()
                && cf_array_len(p_children) > 0
            {
                truncated = true;
            }
        }

        if role.is_empty() {
            continue;
        }

        let label = cf_to_string(p_title)
            .or_else(|| cf_to_string(p_desc))
            .or_else(|| cf_to_string(p_help))
            .map(|s| sanitize_ax_text(&s, MAX_AX_LABEL_CHARS))
            .filter(|s| !s.is_empty());

        let placeholder = cf_to_string(p_placeholder)
            .map(|s| sanitize_ax_text(&s, MAX_AX_PLACEHOLDER_CHARS))
            .filter(|s| !s.is_empty());

        let enabled = cf_to_bool(p_enabled).unwrap_or(true);
        let focused = cf_to_bool(p_focused).unwrap_or(false);
        let frame = match (extract_ax_cgpoint(p_pos), extract_ax_cgsize(p_size)) {
            (Some(p), Some(s)) if s.width >= 0.0 && s.height >= 0.0 => {
                Some(ScreenRect::new(p.x, p.y, s.width, s.height))
            }
            _ => None,
        };

        let is_editable = if role_may_be_editable(&role) {
            elem.is_attribute_settable(&a_value).unwrap_or(enabled)
        } else {
            false
        };

        let value = if is_secure {
            Some(REDACTED_SECURE_VALUE.to_owned())
        } else if role_supports_semantic_value(&role) || is_editable {
            elem.copy_attribute(&a_value)
                .ok()
                .and_then(|v| cf_value_to_string(v.as_raw()))
                .map(|s| sanitize_ax_text(&s, MAX_AX_VALUE_CHARS))
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        // Only query actions if node is a candidate for retention or labeled container.
        let maybe_labeled_container = label.is_some()
            && matches!(role.as_str(), "AXGroup" | "AXGenericElement" | "AXCell" | "AXRow");
        let prelim_keep = should_retain_ax_node(
            &role,
            subrole.as_deref(),
            label.as_deref(),
            value.as_deref(),
            placeholder.as_deref(),
            is_editable,
            is_secure,
            false,
        );

        let actions = if prelim_keep || maybe_labeled_container {
            elem.copy_action_names()
        } else {
            Vec::new()
        };

        let has_meaningful_actions = actions.iter().any(|a| {
            matches!(
                a.as_str(),
                "AXPress" | "AXConfirm" | "AXShowMenu" | "AXPick" | "AXOpen" | "AXCancel"
            )
        });

        if !should_retain_ax_node(
            &role,
            subrole.as_deref(),
            label.as_deref(),
            value.as_deref(),
            placeholder.as_deref(),
            is_editable,
            is_secure,
            has_meaningful_actions,
        ) {
            continue;
        }

        let element_id = format!("#{}", elements.len() + 1);
        handles.insert(element_id.clone(), elem);
        elements.push(AxElementSnapshot {
            element_id,
            role,
            subrole,
            label,
            value,
            placeholder,
            frame,
            enabled,
            focused,
            is_secure,
            is_editable,
            in_web_area: node_in_web_area,
            actions,
        });
    }

    Ok(TraversalResult {
        elements,
        handles,
        truncated,
        cancelled: false,
        saw_web_area,
    })
}

fn cf_to_string(raw: RawCFTypeRef) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: Caller passes a live borrowed CFTypeRef from a retained container.
    let cf_type: &CFType = unsafe { &*raw.cast::<CFType>() };
    let cf_str = cf_type.downcast_ref::<CFString>()?;
    let s = cf_str.to_string();
    (!s.trim().is_empty()).then_some(s)
}

fn cf_to_bool(raw: RawCFTypeRef) -> Option<bool> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: Caller passes a live borrowed CFTypeRef.
    let cf_type: &CFType = unsafe { &*raw.cast::<CFType>() };
    if let Some(b) = cf_type.downcast_ref::<CFBoolean>() {
        return Some(b.value());
    }
    if let Some(n) = cf_type.downcast_ref::<CFNumber>() {
        return n.as_i64().map(|v| v != 0);
    }
    None
}

fn cf_value_to_string(raw: RawCFTypeRef) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: Caller passes a live CFTypeRef.
    let cf_type: &CFType = unsafe { &*raw.cast::<CFType>() };
    if let Some(s) = cf_type.downcast_ref::<CFString>() {
        let out = s.to_string();
        return (!out.trim().is_empty()).then_some(out);
    }
    if let Some(b) = cf_type.downcast_ref::<CFBoolean>() {
        return Some(if b.value() { "true" } else { "false" }.to_owned());
    }
    if let Some(n) = cf_type.downcast_ref::<CFNumber>() {
        if let Some(i) = n.as_i64() {
            return Some(i.to_string());
        }
        if let Some(f) = n.as_f64() {
            return Some(format!("{f:.2}"));
        }
    }
    None
}

fn extract_ax_cgpoint(raw: RawCFTypeRef) -> Option<CGPoint> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a live CFTypeRef; verify type ID and AXValueType before decoding.
    unsafe {
        if CFGetTypeID(raw) != AXValueGetTypeID() {
            return None;
        }
        if AXValueGetType(raw) != K_AX_VALUE_TYPE_CGPOINT {
            return None;
        }
        let mut pt = CGPoint::new(0.0, 0.0);
        let ok = AXValueGetValue(
            raw,
            K_AX_VALUE_TYPE_CGPOINT,
            (&mut pt as *mut CGPoint).cast::<c_void>(),
        );
        if ok != 0 && pt.x.is_finite() && pt.y.is_finite() {
            Some(pt)
        } else {
            None
        }
    }
}

fn extract_ax_cgsize(raw: RawCFTypeRef) -> Option<CGSize> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a live CFTypeRef; verify type ID and AXValueType before decoding.
    unsafe {
        if CFGetTypeID(raw) != AXValueGetTypeID() {
            return None;
        }
        if AXValueGetType(raw) != K_AX_VALUE_TYPE_CGSIZE {
            return None;
        }
        let mut sz = CGSize::new(0.0, 0.0);
        let ok = AXValueGetValue(
            raw,
            K_AX_VALUE_TYPE_CGSIZE,
            (&mut sz as *mut CGSize).cast::<c_void>(),
        );
        if ok != 0 && sz.width.is_finite() && sz.height.is_finite() {
            Some(sz)
        } else {
            None
        }
    }
}

fn cf_array_len(raw: RawCFTypeRef) -> usize {
    if raw.is_null() {
        return 0;
    }
    // SAFETY: `raw` is a live borrowed CFTypeRef.
    let cf_type: &CFType = unsafe { &*raw.cast::<CFType>() };
    cf_type
        .downcast_ref::<CFArray>()
        .map(|a| a.len())
        .unwrap_or(0)
}

fn extract_ax_children(raw: RawCFTypeRef, max_take: usize) -> (Vec<OwnedAxElement>, bool) {
    if raw.is_null() {
        return (Vec::new(), false);
    }
    // SAFETY: `raw` is a live borrowed CFTypeRef.
    let cf_type: &CFType = unsafe { &*raw.cast::<CFType>() };
    let Some(arr) = cf_type.downcast_ref::<CFArray>() else {
        return (Vec::new(), false);
    };
    let total = arr.len();
    let take = total.min(max_take);
    let clipped = total > max_take;
    let ax_type_id = unsafe { AXUIElementGetTypeID() };
    let mut out = Vec::with_capacity(take);
    for idx in 0..take {
        // SAFETY: `idx < total`; `value_at_index` returns a borrowed pointer (Get Rule).
        let item_raw = unsafe { arr.value_at_index(idx as CFIndex) };
        if item_raw.is_null() {
            continue;
        }
        // SAFETY: `item_raw` is non-null and live for the array's borrow duration.
        if unsafe { CFGetTypeID(item_raw) } != ax_type_id {
            continue;
        }
        if let Some(retained) = unsafe { OwnedCfRef::from_get_rule(item_raw) } {
            out.push(OwnedAxElement(retained));
        }
    }
    (out, clipped)
}

fn extract_cf_string_array(raw: RawCFTypeRef, max_take: usize, max_chars: usize) -> Vec<String> {
    if raw.is_null() {
        return Vec::new();
    }
    // SAFETY: `raw` is a live CFTypeRef.
    let cf_type: &CFType = unsafe { &*raw.cast::<CFType>() };
    let Some(arr) = cf_type.downcast_ref::<CFArray>() else {
        return Vec::new();
    };
    let take = arr.len().min(max_take);
    let str_type_id = CFString::type_id();
    let mut out = Vec::with_capacity(take);
    for idx in 0..take {
        // SAFETY: `idx < arr.len()`.
        let item_raw = unsafe { arr.value_at_index(idx as CFIndex) };
        if item_raw.is_null() {
            continue;
        }
        if unsafe { CFGetTypeID(item_raw) } != str_type_id {
            continue;
        }
        if let Some(s) = cf_to_string(item_raw) {
            let cleaned = sanitize_ax_text(&s, max_chars);
            if !cleaned.is_empty() {
                out.push(cleaned);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn followup_1_awakened_pid_cache_is_bounded_lru_and_handles_pid_reuse() {
        let exec = MacOsAxReaderExecutor::new();

        // First mark inserts; repeat with same (pid, bundle_id) refreshes LRU and returns false.
        assert!(exec.mark_pid_awakened(100, Some("com.google.Chrome")));
        assert!(exec.is_pid_awakened(100, Some("com.google.Chrome")));
        assert!(!exec.mark_pid_awakened(100, Some("com.google.Chrome")));

        // PID reuse by a different bundle_id is detected as NOT awakened and replaces the stale entry.
        assert!(!exec.is_pid_awakened(100, Some("com.microsoft.VSCode")));
        assert!(exec.mark_pid_awakened(100, Some("com.microsoft.VSCode")));
        assert!(!exec.is_pid_awakened(100, Some("com.google.Chrome")));
        assert!(exec.is_pid_awakened(100, Some("com.microsoft.VSCode")));

        // Bounded LRU eviction caps size at MAX_AWAKENED_PIDS (256).
        for pid in 1000..(1000 + MAX_AWAKENED_PIDS as i32 + 20) {
            assert!(exec.mark_pid_awakened(pid, Some("com.example.app")));
        }
        let len = exec.awakened_pids.lock().unwrap().len();
        assert_eq!(len, MAX_AWAKENED_PIDS);
        assert!(!exec.is_pid_awakened(100, Some("com.microsoft.VSCode")));
        assert!(exec.is_pid_awakened(
            1000 + MAX_AWAKENED_PIDS as i32 + 19,
            Some("com.example.app")
        ));
    }
}
