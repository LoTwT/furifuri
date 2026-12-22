//! Read-only real-machine screen capture probe for Furifuri M3-PR2b.
//!
//! Prints OS version and read-only `CGPreflightScreenCaptureAccess()` status without
//! prompting the user. Only calls `request_permission()` when `--request-permission` is
//! explicitly passed on the CLI. When permission is not granted, prints `PERMISSION_REQUIRED`
//! and exits cleanly with code 0. When granted, captures a single frame via macOS 14+
//! `ScreenCaptureKit` (`SCScreenshotManager`), verifies JPEG magic (`0xFF 0xD8 0xFF`),
//! and prints dimensions, byte length, display geometry, scale factor, and latency.
//!
//! Usage:
//!   cargo run -p furifuri-desktop --example screen_capture_probe
//!   cargo run -p furifuri-desktop --example screen_capture_probe -- --request-permission

use std::time::Instant;

use furifuri_desktop::{
    DEFAULT_SCREEN_CAPTURE_TIMEOUT, ScreenCapturePermissionStatus, default_screen_capture_executor,
    is_valid_jpeg_magic,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let request_perm = args.iter().any(|a| a == "--request-permission");

    #[cfg(target_os = "macos")]
    {
        let (major, minor, patch) = furifuri_desktop::macos_os_version();
        println!(
            "OS: macOS {major}.{minor}.{patch} (ScreenCaptureKit 14+ supported: {})",
            furifuri_desktop::is_macos_14_or_newer()
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        println!("OS: {} (screen capture stub)", std::env::consts::OS);
    }

    let executor = default_screen_capture_executor();
    let mut status = executor.permission_status();
    println!("Screen capture permission status (preflight): {}", status.as_str());

    if request_perm && status == ScreenCapturePermissionStatus::Denied {
        println!("--request-permission passed: requesting Screen Recording permission...");
        let granted = executor.request_permission();
        status = executor.permission_status();
        println!(
            "Request returned {granted}; updated permission status: {}",
            status.as_str()
        );
    }

    match status {
        ScreenCapturePermissionStatus::Denied => {
            println!("PERMISSION_REQUIRED");
            println!(
                "Hint: Grant Screen Recording permission in System Settings -> Privacy & Security -> Screen & System Audio Recording, or re-run with --request-permission."
            );
            return;
        }
        ScreenCapturePermissionStatus::Unsupported => {
            println!("UNSUPPORTED_OS");
            return;
        }
        ScreenCapturePermissionStatus::Granted => {}
    }

    let started = Instant::now();
    match executor.capture_single_frame(DEFAULT_SCREEN_CAPTURE_TIMEOUT) {
        Ok(frame) => {
            let elapsed_ms = started.elapsed().as_millis();
            let valid_magic = is_valid_jpeg_magic(&frame.jpeg_bytes);
            println!("CAPTURE_OK");
            println!("  jpeg_magic_valid: {valid_magic}");
            println!(
                "  dimensions_px: {}x{}",
                frame.meta.image_width_px, frame.meta.image_height_px
            );
            println!("  byte_len: {}", frame.jpeg_bytes.len());
            println!("  display_id: {}", frame.meta.display_id);
            println!(
                "  capture_rect: x={}, y={}, width={}, height={}",
                frame.meta.capture_rect.x,
                frame.meta.capture_rect.y,
                frame.meta.capture_rect.width,
                frame.meta.capture_rect.height
            );
            println!("  scale_factor: {}", frame.meta.scale_factor);
            println!("  target_window_id: {:?}", frame.meta.target_window_id);
            println!("  captured_at_ms: {}", frame.meta.captured_at_ms);
            println!("  elapsed_ms: {elapsed_ms}");
            if !valid_magic {
                eprintln!("error: captured buffer did not begin with JPEG magic 0xFF 0xD8 0xFF");
                std::process::exit(1);
            }
        }
        Err(err) => {
            eprintln!("CAPTURE_FAILED: {err}");
            std::process::exit(1);
        }
    }
}
