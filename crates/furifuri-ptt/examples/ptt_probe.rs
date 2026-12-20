//! Standalone PTT verification probe (`ptt_probe`).
//!
//! Usage:
//! - `cargo run -p furifuri-ptt --example ptt_probe -- --smoke`
//!   Runs non-interactive diagnostics + native backend attach/detach + conflict check + state-machine check.
//! - `cargo run -p furifuri-ptt --example ptt_probe -- --send-input-probe` (Windows only)
//!   Uses Win32 `SendInput` in an interactive desktop session (e.g. Session 1) to verify
//!   WH_KEYBOARD_LL short tap -> latch -> release, long hold -> release, VK 0xE8 menu suppression,
//!   and RegisterHotKey conflict detection.
//! - `cargo run -p furifuri-ptt --example ptt_probe -- --interactive [--binding single|combo]`
//!   Runs an interactive live listener printing every state transition & watchdog event.

use std::env;
#[cfg(target_os = "windows")]
use std::sync::Mutex;
#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[cfg(target_os = "windows")]
use furifuri_ptt::PttSessionMode;
use furifuri_ptt::{
    ComboModifiers, EndReason, KeyCode, MockClock, MockKeyStateProbe, PttBinding, PttConfig,
    PttEvent, PttRuntime, PttState, PttStateMachine, SingleModifier, platform,
    system_key_state_probe,
};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return;
    }

    let binding = parse_binding_arg(&args);

    if args.iter().any(|a| a == "--smoke") {
        if let Err(err) = run_smoke(&binding) {
            eprintln!("[ptt_probe] SMOKE FAILED: {err}");
            std::process::exit(1);
        }
        println!("[ptt_probe] SMOKE PASSED");
        return;
    }

    if args.iter().any(|a| a == "--send-input-probe") {
        #[cfg(target_os = "windows")]
        {
            if let Err(err) = run_windows_send_input_probe() {
                eprintln!("[ptt_probe] WINDOWS SEND_INPUT PROBE FAILED: {err}");
                std::process::exit(1);
            }
            println!("[ptt_probe] WINDOWS SEND_INPUT PROBE PASSED");
            return;
        }
        #[cfg(not(target_os = "windows"))]
        {
            eprintln!("[ptt_probe] --send-input-probe is only supported on Windows.");
            std::process::exit(2);
        }
    }

    if args.iter().any(|a| a == "--interactive") {
        let duration_secs = parse_u64_arg(&args, "--duration-secs").unwrap_or(15);
        if let Err(err) = run_interactive(binding, duration_secs) {
            eprintln!("[ptt_probe] INTERACTIVE FAILED: {err}");
            std::process::exit(1);
        }
        return;
    }

    print_usage();
}

fn print_usage() {
    println!("furifuri-ptt probe utility");
    println!("  --smoke [--binding single|combo]                Run platform diagnostics, attach/detach & conflict smoke");
    println!("  --send-input-probe                              (Windows) Semi-auto SendInput E2E verification");
    println!("  --interactive [--binding single|combo] [--duration-secs N]");
    println!("                                                  Listen for live key presses for N seconds (default 15)");
}

fn parse_binding_arg(args: &[String]) -> PttBinding {
    if let Some(idx) = args.iter().position(|a| a == "--binding") {
        if let Some(val) = args.get(idx + 1) {
            return match val.as_str() {
                "combo" => PttBinding::default_combo(),
                "rctrl" => PttBinding::SingleModifier(SingleModifier::RightControl),
                _ => PttBinding::default_single_modifier(),
            };
        }
    }
    PttBinding::default_single_modifier()
}

fn parse_u64_arg(args: &[String], flag: &str) -> Option<u64> {
    let idx = args.iter().position(|a| a == flag)?;
    args.get(idx + 1)?.parse::<u64>().ok()
}

fn run_smoke(binding: &PttBinding) -> Result<(), String> {
    println!("[ptt_probe] Platform: {}", std::env::consts::OS);
    println!(
        "[ptt_probe] On main thread: {}",
        platform::is_on_main_thread()
    );

    // 1. Live platform diagnostics for both SingleModifier and Combo
    for candidate in [
        PttBinding::default_single_modifier(),
        PttBinding::default_combo(),
    ] {
        let diag = platform::diagnostics(&candidate, 0);
        println!(
            "[ptt_probe] Diagnostics ({} / {}): ax={:?} input_monitoring={:?} secure_input={:?} altgr={:?}",
            candidate.label(),
            diag.backend,
            diag.accessibility_trusted,
            diag.input_monitoring_granted,
            diag.secure_input_enabled,
            diag.altgr_layout_detected
        );
        for note in &diag.notes {
            println!("  note: {note}");
        }
    }

    // 2. Live physical key-state probe check
    let probe = system_key_state_probe();
    let probe_val = probe.is_binding_pressed(binding);
    println!(
        "[ptt_probe] Live KeyStateProbe({}): {:?}",
        binding.label(),
        probe_val
    );
    if probe_val.is_none() {
        return Err("system KeyStateProbe returned None on supported OS".to_owned());
    }

    // 3. Deterministic state machine + watchdog sanity check
    run_deterministic_self_check()?;

    // 4. Native single-modifier backend attach & clean detach
    let single_runtime = PttRuntime::new(PttConfig::with_binding(PttBinding::default_single_modifier()));
    let snap = single_runtime
        .start()
        .map_err(|e| format!("single-modifier start failed: {e}"))?;
    println!(
        "[ptt_probe] Single-modifier backend started: {} (running={})",
        snap.diagnostics.backend, snap.running
    );
    thread::sleep(Duration::from_millis(80));
    let stopped = single_runtime.stop();
    if stopped.running {
        return Err("single-modifier runtime did not stop cleanly".to_owned());
    }
    println!("[ptt_probe] Single-modifier backend stopped cleanly.");

    // 5. Native combo backend attach + duplicate conflict detection + clean detach
    let combo = PttBinding::Combo {
        modifiers: ComboModifiers {
            ctrl: true,
            alt: true,
            shift: true,
            meta: false,
        },
        key: KeyCode::F11,
    };
    let combo_a = PttRuntime::new(PttConfig::with_binding(combo.clone()));
    let snap_a = combo_a
        .start()
        .map_err(|e| format!("combo primary start failed: {e}"))?;
    println!(
        "[ptt_probe] Combo backend started: {} ({})",
        snap_a.diagnostics.backend, snap_a.binding_label
    );

    let combo_b = PttRuntime::new(PttConfig::with_binding(combo));
    match combo_b.start() {
        Err(err) if err.is_conflict() => {
            println!("[ptt_probe] Combo conflict detection verified: {err}");
        }
        Err(err) => {
            let _ = combo_a.stop();
            return Err(format!("expected HotkeyConflict error, got: {err}"));
        }
        Ok(_) => {
            let _ = combo_b.stop();
            let _ = combo_a.stop();
            return Err("duplicate combo registration unexpectedly succeeded".to_owned());
        }
    }

    let _ = combo_a.stop();
    println!("[ptt_probe] Combo backend stopped cleanly.");
    Ok(())
}

fn run_deterministic_self_check() -> Result<(), String> {
    let clock = Arc::new(MockClock::new());
    let probe = Arc::new(MockKeyStateProbe::new(true));
    let mut sm = PttStateMachine::new(PttConfig::default(), clock.clone(), probe.clone());

    let _ = sm.on_key_down();
    clock.advance(Duration::from_millis(300));
    let _ = sm.tick();
    probe.set_pressed(false);
    clock.advance(Duration::from_millis(50));
    let _ = sm.tick();
    clock.advance(Duration::from_millis(50));
    let ev = sm.tick();
    if sm.state() != PttState::Idle {
        return Err("watchdog self-check did not return to Idle".to_owned());
    }
    let saw_watchdog = ev.iter().any(|e| {
        matches!(
            e,
            PttEvent::Ended {
                reason: EndReason::WatchdogSyntheticKeyUp,
                ..
            }
        )
    });
    if !saw_watchdog {
        return Err("watchdog self-check did not emit WatchdogSyntheticKeyUp".to_owned());
    }
    println!("[ptt_probe] Deterministic state machine + 50ms watchdog self-check OK.");
    Ok(())
}

fn run_interactive(binding: PttBinding, duration_secs: u64) -> Result<(), String> {
    let runtime = PttRuntime::new(PttConfig::with_binding(binding.clone()));
    let _sub = runtime.subscribe(Arc::new(|ev| {
        println!("[event] {ev:?}");
    }));

    let snap = runtime.start().map_err(|e| format!("start failed: {e}"))?;
    println!(
        "[ptt_probe] Interactive listening on {} ({}) for {duration_secs}s...",
        snap.binding_label, snap.diagnostics.backend
    );
    println!(
        "[ptt_probe] Diagnostics: ax={:?} input_mon={:?} secure_input={:?} altgr={:?}",
        snap.diagnostics.accessibility_trusted,
        snap.diagnostics.input_monitoring_granted,
        snap.diagnostics.secure_input_enabled,
        snap.diagnostics.altgr_layout_detected
    );

    #[cfg(target_os = "macos")]
    {
        pump_macos_runloop(Duration::from_secs(duration_secs));
    }
    #[cfg(not(target_os = "macos"))]
    {
        thread::sleep(Duration::from_secs(duration_secs));
    }

    let final_snap = runtime.stop();
    println!(
        "[ptt_probe] Stopped. alt_menu_suppression_count={}",
        final_snap.diagnostics.alt_menu_suppression_count
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn pump_macos_runloop(duration: Duration) {
    // Pump CoreFoundation main run loop so NSEvent monitors & Carbon hotkeys receive events.
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRunLoopRunInMode(
            mode: *const std::ffi::c_void,
            seconds: f64,
            return_after_source_handled: u8,
        ) -> i32;
        static kCFRunLoopDefaultMode: *const std::ffi::c_void;
    }

    let deadline = std::time::Instant::now() + duration;
    while std::time::Instant::now() < deadline {
        unsafe {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, 0);
        }
    }
}

#[cfg(target_os = "windows")]
fn run_windows_send_input_probe() -> Result<(), String> {
    let binding = PttBinding::default_single_modifier();
    let vk = SingleModifier::RightAltOption.windows_vk() as u16;
    let runtime = PttRuntime::new(PttConfig::with_binding(binding));

    let events: Arc<Mutex<Vec<PttEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_cb = events.clone();
    let saw_end = Arc::new(AtomicBool::new(false));
    let saw_end_cb = saw_end.clone();

    let _sub = runtime.subscribe(Arc::new(move |ev| {
        println!("[win-probe event] {ev:?}");
        if matches!(ev, PttEvent::Ended { .. }) {
            saw_end_cb.store(true, Ordering::Release);
        }
        events_cb.lock().unwrap().push(ev);
    }));

    let start_snap = runtime
        .start()
        .map_err(|e| format!("Windows WH_KEYBOARD_LL start failed: {e}"))?;
    println!(
        "[ptt_probe] Windows backend started: {} (altgr={:?})",
        start_snap.diagnostics.backend, start_snap.diagnostics.altgr_layout_detected
    );
    thread::sleep(Duration::from_millis(100));

    // 1. Short tap (~100ms < 250ms) => Latched, then second tap => LatchReleased
    println!("[ptt_probe] Synthesizing short tap (100ms) via SendInput...");
    platform::send_input_vk(vk, false).map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_millis(100));
    platform::send_input_vk(vk, true).map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_millis(150));

    let latched_state = runtime.snapshot().state;
    if latched_state != PttState::Latched {
        let _ = runtime.stop();
        return Err(format!(
            "expected Latched after 100ms short tap, got {latched_state:?}"
        ));
    }

    println!("[ptt_probe] Synthesizing second tap to release latch...");
    platform::send_input_vk(vk, false).map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_millis(60));
    platform::send_input_vk(vk, true).map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_millis(150));

    // 2. Long hold (~380ms >= 250ms) => HoldReleased
    println!("[ptt_probe] Synthesizing long hold (380ms) via SendInput...");
    saw_end.store(false, Ordering::Release);
    platform::send_input_vk(vk, false).map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_millis(380));
    platform::send_input_vk(vk, true).map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_millis(150));

    let snap_before_stop = runtime.snapshot();
    let suppression_count = snap_before_stop.diagnostics.alt_menu_suppression_count;
    let _ = runtime.stop();

    let captured = events.lock().unwrap();
    let saw_latch_end = captured.iter().any(|e| {
        matches!(
            e,
            PttEvent::Ended {
                mode: PttSessionMode::TapToLatch,
                reason: EndReason::LatchReleased,
                ..
            }
        )
    });
    let saw_hold_end = captured.iter().any(|e| {
        matches!(
            e,
            PttEvent::Ended {
                mode: PttSessionMode::Hold,
                reason: EndReason::HoldReleased,
                ..
            }
        )
    });

    println!(
        "[ptt_probe] Summary: saw_latch_end={saw_latch_end}, saw_hold_end={saw_hold_end}, alt_menu_suppression_count={suppression_count}"
    );
    if !saw_latch_end {
        return Err("did not observe TapToLatch -> LatchReleased via SendInput".to_owned());
    }
    if !saw_hold_end {
        return Err("did not observe Hold -> HoldReleased via SendInput".to_owned());
    }
    if suppression_count < 3 {
        return Err(format!(
            "expected at least 3 VK 0xE8 Alt menu suppressions, got {suppression_count}"
        ));
    }

    // 3. Also run smoke combo conflict verification
    run_smoke(&PttBinding::default_combo())?;
    Ok(())
}
