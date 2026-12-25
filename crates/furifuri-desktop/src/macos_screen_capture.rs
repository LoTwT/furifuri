//! macOS 14+ native `ScreenCaptureKit` + `ImageIO` single-frame screen capture executor.
//!
//! Enforces all 5 macOS safety invariants:
//! 1. Runtime macOS 14+ check via `NSProcessInfo::operatingSystemVersion().majorVersion >= 14`.
//! 2. Mandatory `CGPreflightScreenCaptureAccess()` preflight before ANY `SCShareableContent` or
//!    `SCScreenshotManager` invocation (zero surprise TCC prompts during turns).
//!    `CGRequestScreenCaptureAccess()` is invoked ONLY via explicit [`ScreenCaptureExecutor::request_permission`].
//! 3. Excludes all windows belonging to the current process (`processID == std::process::id() as i32`)
//!    via `SCContentFilter::initWithDisplay_excludingWindows` so Furifuri's own Capsule / QuickAsk /
//!    Main windows never occlude the desktop screenshot.
//! 4. Selects target display by frontmost non-self window -> cursor location (`CGEvent`) -> primary
//!    display, preserving exact CoreGraphics global logical Point coordinates (including negative
//!    secondary display coordinates) in [`ScreenCaptureMeta`].
//! 5. GPU hardware scaling (`<= 1568px` long edge) via `SCStreamConfiguration` + immediate in-place
//!    JPEG encoding inside the `SCScreenshotManager` completion handler stack frame (wrapped in
//!    `autoreleasepool`, NEVER sending a raw `*mut CGImage` across threads).

use std::ffi::c_void;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use block2::RcBlock;
use furifuri_core::{ScreenCaptureMeta, ScreenRect};
use objc2::AnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::NSWorkspace;
use objc2_core_foundation::{
    CFDictionary, CFIndex, CFMutableData, CFNumber, CFString, CFType,
};
use objc2_core_graphics::{
    CGDisplayBounds, CGDisplayPixelsWide, CGEvent, CGImage, CGMainDisplayID,
    CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess, CGWindowListCopyWindowInfo,
    CGWindowListOption, kCGNullWindowID, kCGWindowLayer, kCGWindowName, kCGWindowOwnerPID,
};
use objc2_foundation::{NSArray, NSError, NSProcessInfo};
use objc2_image_io::{CGImageDestination, kCGImageDestinationLossyCompressionQuality};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    SCWindow,
};

use crate::ax::{MAX_AX_WINDOW_TITLE_CHARS, sanitize_ax_text};
use crate::error::DesktopError;
use crate::screen_capture::{
    CapturedFrame, DEFAULT_JPEG_QUALITY, DisplayCandidate, MAX_CAPTURE_LONG_EDGE_PX,
    ScreenCaptureExecutor, ScreenCapturePermissionStatus, WindowCandidate,
    compute_scaled_dimensions, is_valid_jpeg_magic, now_unix_ms, select_target_display_and_window,
    should_exclude_capture_window,
};
use crate::sensitive_app::ForegroundAppInfo;

/// Reads the frontmost normal-layer (`kCGWindowLayer == 0`) window title owned by `pid`
/// via zero-prompt `CGWindowListCopyWindowInfo`.
///
/// Works whenever Screen Recording permission is granted even if Accessibility permission
/// has NOT been granted, so System Settings privacy/security panels are reliably detected
/// before capturing a frame.
fn read_cg_window_title_for_pid(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let options =
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let list = CGWindowListCopyWindowInfo(options, kCGNullWindowID)?;
    let count = list.len();
    let owner_key: *const c_void = unsafe { (kCGWindowOwnerPID as *const CFString).cast() };
    let layer_key: *const c_void = unsafe { (kCGWindowLayer as *const CFString).cast() };
    let name_key: *const c_void = unsafe { (kCGWindowName as *const CFString).cast() };

    for idx in 0..count {
        // SAFETY: `idx < count` and `list` is retained for the loop duration.
        let item_raw = unsafe { list.value_at_index(idx as CFIndex) };
        if item_raw.is_null() {
            continue;
        }
        // SAFETY: `item_raw` is a live borrowed CFTypeRef inside `list`.
        let item_cf: &CFType = unsafe { &*item_raw.cast::<CFType>() };
        let Some(dict) = item_cf.downcast_ref::<CFDictionary>() else {
            continue;
        };

        let owner_raw = unsafe { dict.value(owner_key) };
        if owner_raw.is_null() {
            continue;
        }
        let owner_pid = unsafe { &*owner_raw.cast::<CFType>() }
            .downcast_ref::<CFNumber>()
            .and_then(|n| n.as_i32());
        if owner_pid != Some(pid) {
            continue;
        }

        let layer_raw = unsafe { dict.value(layer_key) };
        if layer_raw.is_null() {
            continue;
        }
        let layer = unsafe { &*layer_raw.cast::<CFType>() }
            .downcast_ref::<CFNumber>()
            .and_then(|n| n.as_i32());
        if layer != Some(0) {
            continue;
        }

        let name_raw = unsafe { dict.value(name_key) };
        if name_raw.is_null() {
            continue;
        }
        if let Some(title_str) = unsafe { &*name_raw.cast::<CFType>() }
            .downcast_ref::<CFString>()
            .map(|s| sanitize_ax_text(&s.to_string(), MAX_AX_WINDOW_TITLE_CHARS))
            .filter(|s| !s.is_empty())
        {
            return Some(title_str);
        }
    }
    None
}

/// Returns the host macOS `(major, minor, patch)` version via `NSProcessInfo`.
pub fn macos_os_version() -> (isize, isize, isize) {
    autoreleasepool(|_| {
        let info = NSProcessInfo::processInfo();
        let ver = info.operatingSystemVersion();
        (ver.majorVersion, ver.minorVersion, ver.patchVersion)
    })
}

/// Returns `true` when running on macOS 14.0+ (required for `SCScreenshotManager`).
pub fn is_macos_14_or_newer() -> bool {
    macos_os_version().0 >= 14
}

/// Production macOS 14+ single-frame screen capture executor backed by `ScreenCaptureKit`
/// (`SCScreenshotManager`) and `ImageIO` (`CGImageDestination`, `"public.jpeg"`).
#[derive(Debug, Default, Clone, Copy)]
pub struct MacOsScreenCaptureExecutor;

impl MacOsScreenCaptureExecutor {
    pub fn new() -> Self {
        Self
    }
}

impl ScreenCaptureExecutor for MacOsScreenCaptureExecutor {
    fn permission_status(&self) -> ScreenCapturePermissionStatus {
        if !is_macos_14_or_newer() {
            return ScreenCapturePermissionStatus::Unsupported;
        }
        if CGPreflightScreenCaptureAccess() {
            ScreenCapturePermissionStatus::Granted
        } else {
            ScreenCapturePermissionStatus::Denied
        }
    }

    fn request_permission(&self) -> bool {
        if !is_macos_14_or_newer() {
            return false;
        }
        CGRequestScreenCaptureAccess()
    }

    fn frontmost_app_info(&self) -> Option<ForegroundAppInfo> {
        autoreleasepool(|_| {
            let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
            let pid = app.processIdentifier();
            let app_name = app
                .localizedName()
                .map(|s| s.to_string().trim().to_owned())
                .filter(|s| !s.is_empty());
            let bundle_id = app
                .bundleIdentifier()
                .map(|s| s.to_string().trim().to_owned())
                .filter(|s| !s.is_empty());
            let window_title = read_cg_window_title_for_pid(pid).or_else(|| {
                crate::macos_ax::read_frontmost_window_title_if_trusted(pid)
                    .filter(|t| !t.is_empty())
            });
            Some(ForegroundAppInfo {
                pid: Some(pid),
                app_name,
                bundle_id,
                window_title,
            })
        })
    }

    fn capture_single_frame(&self, timeout: Duration) -> Result<CapturedFrame, DesktopError> {
        let (major, minor, patch) = macos_os_version();
        if major < 14 {
            return Err(DesktopError::UnsupportedOs(format!(
                "ScreenCaptureKit single-frame capture requires macOS 14.0+, detected {major}.{minor}.{patch}"
            )));
        }

        // Hard safety invariant #2: ALWAYS preflight before touching SCShareableContent or
        // SCScreenshotManager so SCK never pops a surprise TCC permission prompt mid-turn.
        if !CGPreflightScreenCaptureAccess() {
            return Err(DesktopError::PermissionRequired(
                "macOS Screen Recording permission is not granted. Enable it in Settings first."
                    .to_owned(),
            ));
        }

        let self_pid = std::process::id() as i32;
        let frontmost_pid = autoreleasepool(|_| {
            NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .map(|app| app.processIdentifier())
        });
        let cursor_point = CGEvent::new(None).map(|ev| {
            let pt = CGEvent::location(Some(&ev));
            (pt.x, pt.y)
        });
        let main_display_id = CGMainDisplayID();

        let (tx, rx) = mpsc::sync_channel::<Result<CapturedFrame, DesktopError>>(1);
        let tx_slot = Arc::new(Mutex::new(Some(tx)));
        let tx_for_content = Arc::clone(&tx_slot);

        autoreleasepool(|_| {
            let content_block = RcBlock::new(
                move |content_ptr: *mut SCShareableContent, err_ptr: *mut NSError| {
                    autoreleasepool(|_| {
                        if !err_ptr.is_null() {
                            // SAFETY: `err_ptr` is non-null and valid for the callback duration.
                            let msg = unsafe { &*err_ptr }.localizedDescription().to_string();
                            send_once(
                                &tx_for_content,
                                Err(DesktopError::ExecutionFailed(format!(
                                    "SCShareableContent failed: {msg}"
                                ))),
                            );
                            return;
                        }
                        if content_ptr.is_null() {
                            send_once(
                                &tx_for_content,
                                Err(DesktopError::ExecutionFailed(
                                    "SCShareableContent returned null content".to_owned(),
                                )),
                            );
                            return;
                        }

                        // SAFETY: `content_ptr` is non-null and valid for this callback stack frame.
                        let content: &SCShareableContent = unsafe { &*content_ptr };
                        let sc_displays = unsafe { content.displays() };
                        let sc_windows = unsafe { content.windows() };

                        let display_count = sc_displays.count();
                        if display_count == 0 {
                            send_once(
                                &tx_for_content,
                                Err(DesktopError::ExecutionFailed(
                                    "no shareable displays available".to_owned(),
                                )),
                            );
                            return;
                        }

                        let mut display_candidates = Vec::with_capacity(display_count);
                        let mut display_objs: Vec<Retained<SCDisplay>> =
                            Vec::with_capacity(display_count);
                        for idx in 0..display_count {
                            let disp = sc_displays.objectAtIndex(idx);
                            let disp_id = unsafe { disp.displayID() };
                            let cg_bounds = CGDisplayBounds(disp_id);
                            let bounds = ScreenRect::new(
                                cg_bounds.origin.x,
                                cg_bounds.origin.y,
                                cg_bounds.size.width,
                                cg_bounds.size.height,
                            );
                            display_candidates.push(DisplayCandidate {
                                display_id: disp_id,
                                bounds,
                                is_primary: disp_id == main_display_id,
                            });
                            display_objs.push(disp);
                        }

                        let window_count = sc_windows.count();
                        let mut window_candidates = Vec::with_capacity(window_count);
                        let mut excluded_windows: Vec<Retained<SCWindow>> = Vec::new();
                        for idx in 0..window_count {
                            let win = sc_windows.objectAtIndex(idx);
                            let owner_pid = unsafe { win.owningApplication() }
                                .map(|app| unsafe { app.processID() })
                                .unwrap_or(-1);
                            if should_exclude_capture_window(owner_pid, self_pid) {
                                // Hard safety invariant #3: exclude ALL windows owned by Furifuri
                                // (including newly mounted or hidden-then-shown Overlay windows).
                                excluded_windows.push(win);
                                continue;
                            }
                            let frame = unsafe { win.frame() };
                            let layer = unsafe { win.windowLayer() };
                            let on_screen = unsafe { win.isOnScreen() };
                            let window_id = unsafe { win.windowID() };
                            window_candidates.push(WindowCandidate {
                                window_id,
                                owner_pid,
                                frame: ScreenRect::new(
                                    frame.origin.x,
                                    frame.origin.y,
                                    frame.size.width,
                                    frame.size.height,
                                ),
                                is_on_screen: on_screen,
                                is_normal_layer: layer == 0,
                            });
                        }

                        let Some((selected_candidate, target_window_id)) =
                            select_target_display_and_window(
                                &display_candidates,
                                &window_candidates,
                                frontmost_pid,
                                self_pid,
                                cursor_point,
                            )
                        else {
                            send_once(
                                &tx_for_content,
                                Err(DesktopError::ExecutionFailed(
                                    "failed to select target display".to_owned(),
                                )),
                            );
                            return;
                        };

                        let Some(target_display) = display_objs
                            .iter()
                            .find(|d| unsafe { d.displayID() } == selected_candidate.display_id)
                        else {
                            send_once(
                                &tx_for_content,
                                Err(DesktopError::ExecutionFailed(
                                    "selected display disappeared from SCShareableContent"
                                        .to_owned(),
                                )),
                            );
                            return;
                        };

                        let excluded_array = NSArray::from_retained_slice(&excluded_windows);
                        // SAFETY: `target_display` and `excluded_array` are valid ObjC objects.
                        let filter = unsafe {
                            SCContentFilter::initWithDisplay_excludingWindows(
                                SCContentFilter::alloc(),
                                target_display,
                                &excluded_array,
                            )
                        };

                        // Determine display HiDPI scale factor from SCShareableContentInfo (fallback CGDisplayPixelsWide).
                        let info = unsafe { SCShareableContent::infoForFilter(&filter) };
                        let info_scale = f64::from(unsafe { info.pointPixelScale() });
                        let scale_factor = if info_scale.is_finite() && info_scale > 0.0 {
                            info_scale
                        } else if selected_candidate.bounds.width > 0.0 {
                            let phys_w = CGDisplayPixelsWide(selected_candidate.display_id) as f64;
                            let ratio = phys_w / selected_candidate.bounds.width;
                            if ratio.is_finite() && ratio > 0.0 {
                                ratio
                            } else {
                                1.0
                            }
                        } else {
                            1.0
                        };

                        let phys_w = (selected_candidate.bounds.width * scale_factor)
                            .round()
                            .max(1.0) as u32;
                        let phys_h = (selected_candidate.bounds.height * scale_factor)
                            .round()
                            .max(1.0) as u32;
                        let (target_w, target_h) = compute_scaled_dimensions(
                            phys_w,
                            phys_h,
                            MAX_CAPTURE_LONG_EDGE_PX,
                        );

                        // Configure GPU hardware scaling in SCStreamConfiguration.
                        let config = unsafe { SCStreamConfiguration::new() };
                        unsafe {
                            config.setWidth(target_w as usize);
                            config.setHeight(target_h as usize);
                            config.setScalesToFit(true);
                            config.setPreservesAspectRatio(true);
                            config.setShowsCursor(true);
                        }

                        let display_id = selected_candidate.display_id;
                        let capture_rect = selected_candidate.bounds;
                        let tx_for_shot = Arc::clone(&tx_for_content);

                        let shot_block = RcBlock::new(
                            move |cg_image_ptr: *mut CGImage, shot_err_ptr: *mut NSError| {
                                // Hard safety invariant #5: encode JPEG IN-PLACE inside this
                                // callback stack frame wrapped in `autoreleasepool`, NEVER
                                // sending `*mut CGImage` across threads!
                                let outcome = autoreleasepool(|_| {
                                    if !shot_err_ptr.is_null() {
                                        let msg = unsafe { &*shot_err_ptr }
                                            .localizedDescription()
                                            .to_string();
                                        return Err(DesktopError::ExecutionFailed(format!(
                                            "SCScreenshotManager failed: {msg}"
                                        )));
                                    }
                                    if cg_image_ptr.is_null() {
                                        return Err(DesktopError::ExecutionFailed(
                                            "SCScreenshotManager returned null CGImage".to_owned(),
                                        ));
                                    }

                                    // SAFETY: `cg_image_ptr` is non-null and valid for the
                                    // duration of this completion handler stack frame.
                                    let image: &CGImage = unsafe { &*cg_image_ptr };
                                    let image_width_px = CGImage::width(Some(image)) as u32;
                                    let image_height_px = CGImage::height(Some(image)) as u32;
                                    if image_width_px == 0 || image_height_px == 0 {
                                        return Err(DesktopError::ExecutionFailed(
                                            "captured CGImage has zero dimensions".to_owned(),
                                        ));
                                    }

                                    let jpeg_bytes =
                                        encode_cgimage_to_jpeg(image, DEFAULT_JPEG_QUALITY)?;
                                    if !is_valid_jpeg_magic(&jpeg_bytes) {
                                        return Err(DesktopError::ExecutionFailed(
                                            "ImageIO produced invalid JPEG bytes".to_owned(),
                                        ));
                                    }

                                    Ok(CapturedFrame {
                                        jpeg_bytes,
                                        meta: ScreenCaptureMeta {
                                            display_id,
                                            capture_rect,
                                            image_width_px,
                                            image_height_px,
                                            scale_factor,
                                            target_window_id,
                                            captured_at_ms: now_unix_ms(),
                                        },
                                    })
                                });
                                send_once(&tx_for_shot, outcome);
                            },
                        );

                        unsafe {
                            SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                                &filter,
                                &config,
                                Some(&shot_block),
                            );
                        }
                    });
                },
            );

            unsafe {
                // `onScreenWindowsOnly = false` guarantees freshly mounted or recently hidden
                // self-owned `Overlay` windows (`self_pid`) still appear in `sc_windows` and are
                // passed to `excluded_windows` so screenshots can never self-contaminate.
                SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                    false,
                    false,
                    &content_block,
                );
            }
        });

        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(DesktopError::TimedOut(format!(
                "ScreenCaptureKit capture timed out after {}ms",
                timeout.as_millis()
            ))),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(DesktopError::ExecutionFailed(
                "ScreenCaptureKit completion channel disconnected".to_owned(),
            )),
        }
    }
}

fn send_once(
    slot: &Mutex<Option<mpsc::SyncSender<Result<CapturedFrame, DesktopError>>>>,
    value: Result<CapturedFrame, DesktopError>,
) {
    if let Some(sender) = slot.lock().unwrap_or_else(|p| p.into_inner()).take() {
        let _ = sender.send(value);
    }
}

/// Encodes `image` in-place to an owned JPEG `Vec<u8>` via macOS ImageIO (`CGImageDestination`).
fn encode_cgimage_to_jpeg(image: &CGImage, quality: f64) -> Result<Vec<u8>, DesktopError> {
    let mutable_data = CFMutableData::new(None, 0).ok_or_else(|| {
        DesktopError::ExecutionFailed("failed to allocate CFMutableData for JPEG encoding".into())
    })?;
    let uti = CFString::from_static_str("public.jpeg");
    let dest = unsafe { CGImageDestination::with_data(&mutable_data, &uti, 1, None) }.ok_or_else(
        || DesktopError::ExecutionFailed("CGImageDestinationCreateWithData returned null".into()),
    )?;

    let quality_num = CFNumber::new_f64(quality.clamp(0.1, 1.0));
    let quality_key = unsafe { kCGImageDestinationLossyCompressionQuality };
    let props = CFDictionary::<CFString, CFNumber>::from_slices(&[quality_key], &[&*quality_num]);

    unsafe {
        dest.add_image(image, Some(props.as_opaque()));
    }
    if !unsafe { CGImageDestination::finalize(&dest) } {
        return Err(DesktopError::ExecutionFailed(
            "CGImageDestinationFinalize failed while encoding JPEG".into(),
        ));
    }

    let bytes = mutable_data.to_vec();
    if bytes.is_empty() {
        return Err(DesktopError::ExecutionFailed(
            "ImageIO JPEG encoding produced empty buffer".into(),
        ));
    }
    Ok(bytes)
}
