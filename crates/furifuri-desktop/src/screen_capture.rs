//! Testable single-frame screen capture abstractions, geometry helpers,
//! [`MockScreenCaptureExecutor`], and [`furifuri_core::ObservationSource`] bridge.
//!
//! All `cargo test` and `nsh test` suites inject [`MockScreenCaptureExecutor`] so
//! automated tests never invoke macOS ScreenCaptureKit or trigger TCC prompts.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use furifuri_core::{
    BlobAttachment, BlobStore, ObservationSource, ScreenCaptureMeta, ScreenObservation, ScreenRect,
};
use serde::{Deserialize, Serialize};

use crate::ax::{MAX_AX_WINDOW_TITLE_CHARS, sanitize_ax_text};
use crate::error::DesktopError;
use crate::sensitive_app::{ForegroundAppInfo, SensitiveAppPolicy};
use crate::tools::SharedDesktopPolicy;

/// Maximum pixel dimension along the longest edge after GPU hardware scaling (Anthropic /
/// Gemini vision sweet spot; never upscales smaller displays).
pub const MAX_CAPTURE_LONG_EDGE_PX: u32 = 1568;

/// Default single-frame capture timeout protecting against hung TCC/SCK callbacks.
pub const DEFAULT_SCREEN_CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);

/// Default ImageIO JPEG compression quality (`~0.82`).
pub const DEFAULT_JPEG_QUALITY: f64 = 0.82;

/// Screen capture MIME type emitted by the native JPEG encoder.
pub const CAPTURED_FRAME_MIME: &str = "image/jpeg";

/// Read-only screen recording permission status reported without triggering OS prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenCapturePermissionStatus {
    Granted,
    Denied,
    Unsupported,
}

impl ScreenCapturePermissionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Granted => "granted",
            Self::Denied => "denied",
            Self::Unsupported => "unsupported",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "granted" => Some(Self::Granted),
            "denied" => Some(Self::Denied),
            "unsupported" => Some(Self::Unsupported),
            _ => None,
        }
    }
}

/// Owned, memory-safe single-frame capture output encoded to JPEG in memory.
#[derive(Debug, Clone, PartialEq)]
pub struct CapturedFrame {
    pub jpeg_bytes: Vec<u8>,
    pub meta: ScreenCaptureMeta,
}

impl CapturedFrame {
    pub fn mime(&self) -> &'static str {
        CAPTURED_FRAME_MIME
    }
}

/// Privacy telemetry event emitted whenever a screen frame is actually captured,
/// driving visible host UI indicators (e.g. Capsule `"已看屏"` / `"Screen captured"` badge).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenCapturePrivacyEvent {
    pub display_id: u32,
    pub width_px: u32,
    pub height_px: u32,
    pub byte_len: u64,
    pub captured_at_ms: u64,
    /// Origin such as `"capture_screen_tool"` or `"composer"`.
    pub source: String,
}

/// Callback invoked whenever a frame is captured so the host surfaces a visible privacy indicator.
pub type ScreenCaptureNoticeCallback = Arc<dyn Fn(ScreenCapturePrivacyEvent) + Send + Sync>;

/// Platform-neutral single-frame screen capture executor.
pub trait ScreenCaptureExecutor: Send + Sync {
    /// Non-prompting read-only check of OS screen capture permission and OS version support.
    fn permission_status(&self) -> ScreenCapturePermissionStatus;

    /// Explicitly requests OS screen recording permission (MUST only be invoked from an
    /// explicit user click in Settings or CLI probe `--request-permission`).
    fn request_permission(&self) -> bool;

    /// Non-prompting metadata about the currently focused foreground application, used to
    /// enforce [`SensitiveAppPolicy`] before capturing a screen frame.
    fn frontmost_app_info(&self) -> Option<ForegroundAppInfo> {
        None
    }

    /// Captures a single frame from the active display (excluding all windows owned by the
    /// current process), GPU-scaled to `<= 1568px` long edge and encoded as JPEG within `timeout`.
    fn capture_single_frame(&self, timeout: Duration) -> Result<CapturedFrame, DesktopError>;
}

/// Returns the default platform [`ScreenCaptureExecutor`] (`MacOsScreenCaptureExecutor` on macOS,
/// clean compile-time [`crate::StubScreenCaptureExecutor`] on other targets).
pub fn default_screen_capture_executor() -> Arc<dyn ScreenCaptureExecutor> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(crate::macos_screen_capture::MacOsScreenCaptureExecutor::new())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(crate::stub::StubScreenCaptureExecutor)
    }
}

/// Computes target GPU output dimensions `(width, height)` capping the longest edge to
/// `max_long_edge` while preserving aspect ratio and never upscaling smaller frames.
pub fn compute_scaled_dimensions(
    pixel_width: u32,
    pixel_height: u32,
    max_long_edge: u32,
) -> (u32, u32) {
    let w = pixel_width.max(1);
    let h = pixel_height.max(1);
    let cap = max_long_edge.max(1);
    let long_edge = w.max(h);
    if long_edge <= cap {
        return (w, h);
    }
    let scale = (cap as f64) / (long_edge as f64);
    let scaled_w = ((w as f64) * scale).round().clamp(1.0, cap as f64) as u32;
    let scaled_h = ((h as f64) * scale).round().clamp(1.0, cap as f64) as u32;
    (scaled_w, scaled_h)
}

/// Pure display geometry candidate used by [`select_target_display_and_window`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayCandidate {
    pub display_id: u32,
    pub bounds: ScreenRect,
    pub is_primary: bool,
}

/// Pure z-ordered window metadata candidate for [`select_frontmost_window_title_for_pid`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowTitleCandidate {
    pub owner_pid: i32,
    pub layer: i32,
    pub title: Option<String>,
}

/// Picks the first non-empty normal-layer (`layer == 0`) window title owned by `target_pid`
/// in front-to-back WindowServer z-order, sanitizing BiDi/control chars and capping length.
pub fn select_frontmost_window_title_for_pid(
    windows: &[WindowTitleCandidate],
    target_pid: i32,
) -> Option<String> {
    if target_pid <= 0 {
        return None;
    }
    for win in windows {
        if win.owner_pid != target_pid || win.layer != 0 {
            continue;
        }
        if let Some(raw) = win.title.as_deref() {
            let cleaned = sanitize_ax_text(raw, MAX_AX_WINDOW_TITLE_CHARS);
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

/// Pure window geometry candidate used by [`select_target_display_and_window`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowCandidate {
    pub window_id: u32,
    pub owner_pid: i32,
    pub frame: ScreenRect,
    pub is_on_screen: bool,
    pub is_normal_layer: bool,
}

fn rect_contains_point(rect: ScreenRect, x: f64, y: f64) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn rect_intersection_area(a: ScreenRect, b: ScreenRect) -> f64 {
    let x1 = a.x.max(b.x);
    let y1 = a.y.max(b.y);
    let x2 = (a.x + a.width).min(b.x + b.width);
    let y2 = (a.y + a.height).min(b.y + b.height);
    if x2 > x1 && y2 > y1 {
        (x2 - x1) * (y2 - y1)
    } else {
        0.0
    }
}

/// Returns `true` when an `SCWindow` belongs to the current Furifuri process and MUST be
/// excluded from `SCContentFilter` regardless of whether macOS currently reports it on-screen.
pub const fn should_exclude_capture_window(owner_pid: i32, self_pid: i32) -> bool {
    owner_pid == self_pid
}

/// Deterministically selects the target display and optional `target_window_id`:
/// 1. If a non-self frontmost application has an on-screen normal-layer window, pick the
///    display containing that window's center (or largest overlap) and return its `window_id`.
/// 2. Otherwise, if a cursor point `(x, y)` in global CG coordinates falls inside a display,
///    pick that display.
/// 3. Otherwise, fall back to the primary display (or first available display).
pub fn select_target_display_and_window(
    displays: &[DisplayCandidate],
    windows: &[WindowCandidate],
    frontmost_pid: Option<i32>,
    self_pid: i32,
    cursor_point: Option<(f64, f64)>,
) -> Option<(DisplayCandidate, Option<u32>)> {
    if displays.is_empty() {
        return None;
    }

    if let Some(fg_pid) = frontmost_pid
        && fg_pid != self_pid
        && let Some(win) = windows
            .iter()
            .find(|w| {
                w.owner_pid == fg_pid
                    && w.is_on_screen
                    && w.is_normal_layer
                    && w.frame.width > 1.0
                    && w.frame.height > 1.0
            })
            .or_else(|| {
                windows
                    .iter()
                    .find(|w| w.owner_pid == fg_pid && w.is_on_screen)
            })
    {
        let cx = win.frame.x + win.frame.width * 0.5;
        let cy = win.frame.y + win.frame.height * 0.5;
        if let Some(disp) = displays
            .iter()
            .copied()
            .find(|d| rect_contains_point(d.bounds, cx, cy))
        {
            return Some((disp, Some(win.window_id)));
        }
        if let Some((disp, area)) = displays
            .iter()
            .copied()
            .map(|d| (d, rect_intersection_area(d.bounds, win.frame)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            && area > 0.0
        {
            return Some((disp, Some(win.window_id)));
        }
    }

    if let Some((cx, cy)) = cursor_point
        && let Some(disp) = displays
            .iter()
            .copied()
            .find(|d| rect_contains_point(d.bounds, cx, cy))
    {
        return Some((disp, None));
    }

    let primary = displays
        .iter()
        .copied()
        .find(|d| d.is_primary)
        .unwrap_or(displays[0]);
    Some((primary, None))
}

/// Returns `true` when `bytes` begins with the JPEG SOI + marker magic (`0xFF 0xD8 0xFF`).
pub fn is_valid_jpeg_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF
}

/// Builds a minimal synthetic JPEG byte buffer carrying valid `0xFF 0xD8 0xFF` magic and a
/// SOF0 segment matching `(width, height)` so `BlobStore::put` probes exact image dimensions.
pub fn make_synthetic_jpeg_bytes(width: u16, height: u16) -> Vec<u8> {
    let w = width.max(1);
    let h = height.max(1);
    let mut out = Vec::with_capacity(32);
    // SOI
    out.extend_from_slice(&[0xFF, 0xD8]);
    // APP0 JFIF header
    out.extend_from_slice(&[
        0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00,
        0x01, 0x00, 0x00,
    ]);
    // SOF0 baseline DCT: length=11 (0x000B), precision=8, height(2), width(2), components=1, id=1, hv=0x11, q=0
    out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
    out.extend_from_slice(&h.to_be_bytes());
    out.extend_from_slice(&w.to_be_bytes());
    out.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
    // EOI
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug)]
struct MockScreenCaptureState {
    permission: ScreenCapturePermissionStatus,
    grant_on_request: bool,
    frame: CapturedFrame,
    frontmost_app: Option<ForegroundAppInfo>,
    frontmost_delay: Duration,
    simulated_delay: Duration,
    failure: Option<DesktopError>,
}

/// Thread-safe, deterministic in-memory [`ScreenCaptureExecutor`] for unit tests,
/// integration tests, and headless `nsh test` E2E suites.
#[derive(Debug)]
pub struct MockScreenCaptureExecutor {
    state: Mutex<MockScreenCaptureState>,
    capture_calls: AtomicUsize,
    completed_capture_calls: AtomicUsize,
    request_calls: AtomicUsize,
}

impl Default for MockScreenCaptureExecutor {
    fn default() -> Self {
        Self::new(ScreenCapturePermissionStatus::Granted)
    }
}

impl MockScreenCaptureExecutor {
    /// Creates a mock screen capture executor with the given initial permission status
    /// and a representative 1440x900@2x Retina frame scaled to 1568x980 JPEG.
    pub fn new(permission: ScreenCapturePermissionStatus) -> Self {
        let jpeg_bytes = make_synthetic_jpeg_bytes(1568, 980);
        let meta = ScreenCaptureMeta {
            display_id: 1,
            capture_rect: ScreenRect::new(0.0, 0.0, 1440.0, 900.0),
            image_width_px: 1568,
            image_height_px: 980,
            scale_factor: 2.0,
            target_window_id: Some(4242),
            captured_at_ms: 1_700_000_000_000,
        };
        Self {
            state: Mutex::new(MockScreenCaptureState {
                permission,
                grant_on_request: true,
                frame: CapturedFrame { jpeg_bytes, meta },
                frontmost_app: None,
                frontmost_delay: Duration::ZERO,
                simulated_delay: Duration::ZERO,
                failure: None,
            }),
            capture_calls: AtomicUsize::new(0),
            completed_capture_calls: AtomicUsize::new(0),
            request_calls: AtomicUsize::new(0),
        }
    }

    pub fn set_permission(&self, status: ScreenCapturePermissionStatus) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .permission = status;
    }

    pub fn set_grant_on_request(&self, grant: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .grant_on_request = grant;
    }

    pub fn set_frame(&self, frame: CapturedFrame) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).frame = frame;
    }

    pub fn set_frontmost_app(&self, app: Option<ForegroundAppInfo>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .frontmost_app = app;
    }

    pub fn set_frontmost_delay(&self, delay: Duration) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .frontmost_delay = delay;
    }

    pub fn set_simulated_delay(&self, delay: Duration) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .simulated_delay = delay;
    }

    pub fn set_failure(&self, failure: Option<DesktopError>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .failure = failure;
    }

    pub fn capture_call_count(&self) -> usize {
        self.capture_calls.load(Ordering::SeqCst)
    }

    pub fn completed_capture_call_count(&self) -> usize {
        self.completed_capture_calls.load(Ordering::SeqCst)
    }

    pub fn request_permission_call_count(&self) -> usize {
        self.request_calls.load(Ordering::SeqCst)
    }
}

impl ScreenCaptureExecutor for MockScreenCaptureExecutor {
    fn permission_status(&self) -> ScreenCapturePermissionStatus {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .permission
    }

    fn request_permission(&self) -> bool {
        self.request_calls.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match guard.permission {
            ScreenCapturePermissionStatus::Granted => true,
            ScreenCapturePermissionStatus::Unsupported => false,
            ScreenCapturePermissionStatus::Denied => {
                if guard.grant_on_request {
                    guard.permission = ScreenCapturePermissionStatus::Granted;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn frontmost_app_info(&self) -> Option<ForegroundAppInfo> {
        let (delay, app) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (guard.frontmost_delay, guard.frontmost_app.clone())
        };
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        app
    }

    fn capture_single_frame(&self, timeout: Duration) -> Result<CapturedFrame, DesktopError> {
        struct CompletionGuard<'a>(&'a AtomicUsize);
        impl Drop for CompletionGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let _done = CompletionGuard(&self.completed_capture_calls);
        self.capture_calls.fetch_add(1, Ordering::SeqCst);
        let (permission, delay, failure, mut frame) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard.permission,
                guard.simulated_delay,
                guard.failure.clone(),
                guard.frame.clone(),
            )
        };

        if !delay.is_zero() {
            let wait = delay.min(timeout.saturating_add(Duration::from_millis(50)));
            std::thread::sleep(wait);
            if delay > timeout {
                return Err(DesktopError::TimedOut(format!(
                    "mock screen capture exceeded timeout of {}ms",
                    timeout.as_millis()
                )));
            }
        }

        if let Some(err) = failure {
            return Err(err);
        }

        match permission {
            ScreenCapturePermissionStatus::Denied => {
                return Err(DesktopError::PermissionRequired(
                    "Screen Recording permission is not granted.".to_owned(),
                ));
            }
            ScreenCapturePermissionStatus::Unsupported => {
                return Err(DesktopError::UnsupportedPlatform(
                    "Screen capture is unsupported on this platform.".to_owned(),
                ));
            }
            ScreenCapturePermissionStatus::Granted => {}
        }

        if frame.meta.captured_at_ms == 0 {
            frame.meta.captured_at_ms = now_unix_ms();
        }
        Ok(frame)
    }
}

/// Bridges a [`ScreenCaptureExecutor`] + [`BlobStore`] into [`furifuri_core::ObservationSource`]
/// for unified M3/M4 single-frame observation with enforced [`SharedDesktopPolicy`] toggle,
/// shared [`SensitiveAppPolicy`] blocking, and [`ScreenCaptureNoticeCallback`] privacy telemetry.
pub struct ScreenCaptureObservationSource {
    source_id: String,
    notice_source: String,
    executor: Arc<dyn ScreenCaptureExecutor>,
    blobs: Arc<BlobStore>,
    desktop_policy: SharedDesktopPolicy,
    sensitive_policy: Arc<SensitiveAppPolicy>,
    on_captured: Option<ScreenCaptureNoticeCallback>,
    timeout: Duration,
}

impl ScreenCaptureObservationSource {
    pub fn new(executor: Arc<dyn ScreenCaptureExecutor>, blobs: Arc<BlobStore>) -> Self {
        Self {
            source_id: "desktop.screen_capture".to_owned(),
            notice_source: "observation_source".to_owned(),
            executor,
            blobs,
            desktop_policy: SharedDesktopPolicy::default(),
            sensitive_policy: Arc::new(SensitiveAppPolicy::default()),
            on_captured: None,
            timeout: DEFAULT_SCREEN_CAPTURE_TIMEOUT,
        }
    }

    pub fn with_desktop_policy(mut self, policy: SharedDesktopPolicy) -> Self {
        self.desktop_policy = policy;
        self
    }

    pub fn with_sensitive_app_policy(mut self, policy: Arc<SensitiveAppPolicy>) -> Self {
        self.sensitive_policy = policy;
        self
    }

    pub fn with_privacy_callback(mut self, callback: ScreenCaptureNoticeCallback) -> Self {
        self.on_captured = Some(callback);
        self
    }

    pub fn with_notice_source(mut self, source: impl Into<String>) -> Self {
        self.notice_source = source.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }

    /// Captures a single screen observation enforcing the app privacy toggle, shared
    /// [`SensitiveAppPolicy`], OS permission preflight, BlobStore persistence, and host
    /// privacy notice callback.
    pub fn capture_observation(&self) -> Result<ScreenObservation, DesktopError> {
        if !self.desktop_policy.snapshot().screen_capture_enabled {
            return Err(DesktopError::DisabledByUser(
                "screen capture is disabled in Furifuri desktop settings".to_owned(),
            ));
        }

        let foreground_info = self.executor.frontmost_app_info();
        if let Some(ref fg) = foreground_info
            && let Some(blocked) = self.sensitive_policy.check(fg)
        {
            return Err(DesktopError::SensitiveAppBlocked(blocked));
        }

        match self.executor.permission_status() {
            ScreenCapturePermissionStatus::Denied => {
                return Err(DesktopError::PermissionRequired(
                    "Screen Recording permission is not granted.".to_owned(),
                ));
            }
            ScreenCapturePermissionStatus::Unsupported => {
                return Err(DesktopError::UnsupportedPlatform(
                    "Screen capture is unsupported on this platform.".to_owned(),
                ));
            }
            ScreenCapturePermissionStatus::Granted => {}
        }

        let frame = self.executor.capture_single_frame(self.timeout)?;
        let record = self
            .blobs
            .put(&frame.jpeg_bytes, frame.mime())
            .map_err(|err| {
                DesktopError::ExecutionFailed(format!(
                    "failed to persist captured frame to BlobStore: {err}"
                ))
            })?;

        if let Some(cb) = self.on_captured.as_ref() {
            cb(ScreenCapturePrivacyEvent {
                display_id: frame.meta.display_id,
                width_px: frame.meta.image_width_px,
                height_px: frame.meta.image_height_px,
                byte_len: record.byte_len,
                captured_at_ms: frame.meta.captured_at_ms,
                source: self.notice_source.clone(),
            });
        }

        let attachment = BlobAttachment {
            blob_id: record.blob_id,
            mime: record.mime,
            width: Some(frame.meta.image_width_px),
            height: Some(frame.meta.image_height_px),
            byte_len: record.byte_len,
            screen_capture: Some(frame.meta),
        };
        Ok(ScreenObservation {
            attachment,
            foreground: foreground_info.and_then(|fg| fg.to_foreground_context()),
        })
    }
}

impl ObservationSource for ScreenCaptureObservationSource {
    fn source_id(&self) -> &str {
        &self.source_id
    }

    fn capture_frame(&self) -> Result<ScreenObservation, String> {
        self.capture_observation().map_err(|err| err.to_string())
    }
}
