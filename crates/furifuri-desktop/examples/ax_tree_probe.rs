//! Read-only real-machine macOS Accessibility (`AXUIElement`) semantic tree probe
//! for Furifuri M4-PR2.
//!
//! Default behavior is strictly read-only: checks `AXIsProcessTrusted()` without
//! popping any macOS system permission dialog. Only triggers
//! `AXIsProcessTrustedWithOptions({ kAXTrustedCheckOptionPrompt: true })` when
//! `--request-permission` is explicitly passed.
//!
//! Usage:
//!   cargo run -p furifuri-desktop --example ax_tree_probe --locked
//!   cargo run -p furifuri-desktop --example ax_tree_probe --locked -- --request-permission

use furifuri_desktop::{
    AxPermissionStatus, AxReadBudget, DesktopError, default_ax_reader_executor,
};

const MAX_PRINTED_ELEMENTS: usize = 25;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let request_perm = args.iter().any(|a| a == "--request-permission");

    #[cfg(target_os = "macos")]
    {
        let (major, minor, patch) = furifuri_desktop::macos_os_version();
        println!("OS: macOS {major}.{minor}.{patch} (AXUIElement native reader)");
    }
    #[cfg(not(target_os = "macos"))]
    {
        println!("OS: {} (AX reader stub)", std::env::consts::OS);
    }

    let executor = default_ax_reader_executor();
    let mut status = executor.permission_status();
    println!(
        "Accessibility permission status (preflight): {}",
        status.as_str()
    );

    if request_perm && status == AxPermissionStatus::Denied {
        println!("--request-permission passed: requesting Accessibility permission...");
        let granted = executor.request_permission();
        status = executor.permission_status();
        println!(
            "Request returned {granted}; updated permission status: {}",
            status.as_str()
        );
    }

    match status {
        AxPermissionStatus::Denied => {
            println!("OS_PERMISSION_REQUIRED");
            println!(
                "Hint: Grant Accessibility permission in System Settings -> Privacy & Security -> Accessibility, or re-run with --request-permission."
            );
            return;
        }
        AxPermissionStatus::Unsupported => {
            println!("UNSUPPORTED_OS");
            return;
        }
        AxPermissionStatus::Granted => {}
    }

    let budget = AxReadBudget::default();
    match executor.read_frontmost_window_tree(&budget, None) {
        Ok(snapshot) => {
            println!("AX_TREE_OK");
            println!("  snapshot_id: {}", snapshot.snapshot_id);
            println!("  pid: {}", snapshot.pid);
            println!("  app_name: {}", snapshot.app_name);
            println!(
                "  bundle_id: {}",
                snapshot.bundle_id.as_deref().unwrap_or("<none>")
            );
            println!("  window_title: {}", snapshot.window_title);
            if let Some(frame) = snapshot.window_frame {
                println!(
                    "  window_frame: x={:.1}, y={:.1}, width={:.1}, height={:.1}",
                    frame.x, frame.y, frame.width, frame.height
                );
            } else {
                println!("  window_frame: <none>");
            }
            println!("  elapsed_ms: {}", snapshot.elapsed_ms);
            println!("  truncated: {}", snapshot.truncated);
            println!("  total_elements: {}", snapshot.elements.len());

            let shown = snapshot.elements.len().min(MAX_PRINTED_ELEMENTS);
            println!("  elements (showing first {shown}):");
            for elem in snapshot.elements.iter().take(MAX_PRINTED_ELEMENTS) {
                let role_display = match elem.subrole.as_deref() {
                    Some(sub) => format!("{} ({sub})", elem.role),
                    None => elem.role.clone(),
                };
                let frame_display = match elem.frame {
                    Some(r) => format!("({:.0},{:.0} {:.0}x{:.0})", r.x, r.y, r.width, r.height),
                    None => "<no-frame>".to_owned(),
                };
                let mut flags = Vec::new();
                if !elem.enabled {
                    flags.push("disabled");
                }
                if elem.focused {
                    flags.push("focused");
                }
                if elem.is_editable {
                    flags.push("editable");
                }
                if elem.is_secure {
                    flags.push("secure");
                }
                let flags_str = if flags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", flags.join(","))
                };
                println!(
                    "    {} {} label={:?} value={:?} placeholder={:?} frame={}{} actions={:?}",
                    elem.element_id,
                    role_display,
                    elem.label.as_deref().unwrap_or(""),
                    elem.value.as_deref().unwrap_or(""),
                    elem.placeholder.as_deref().unwrap_or(""),
                    frame_display,
                    flags_str,
                    elem.actions
                );
            }
        }
        Err(DesktopError::PermissionRequired(msg)) => {
            println!("OS_PERMISSION_REQUIRED: {msg}");
        }
        Err(DesktopError::SensitiveAppBlocked(matched)) => {
            println!(
                "SENSITIVE_APP_BLOCKED: {} (rule={})",
                matched.reason, matched.rule
            );
        }
        Err(DesktopError::UnsupportedOs(msg) | DesktopError::UnsupportedPlatform(msg)) => {
            println!("UNSUPPORTED_OS: {msg}");
        }
        Err(err) => {
            eprintln!("AX_TREE_FAILED: {err}");
            std::process::exit(1);
        }
    }
}
