//! Cross-platform push-to-talk (PTT) hook, dual-mode state machine, and stuck-mic watchdog crate.
//!
//! M0 scope: emits deterministic PTT state transitions and events only (no microphone coupling).

pub mod binding;
pub mod clock;
pub mod error;
pub mod platform;
pub mod probe;
pub mod runtime;
pub mod state_machine;

pub const CRATE_NAME: &str = "furifuri-ptt";

/// Magic `kCGEventSourceUserData` tag (ASCII `"FURISYNT"`) matching
/// `furifuri_core::FURIFURI_SYNTH_EVENT_MAGIC` (verified at compile time in
/// `furifuri-native` so `furifuri-ptt` stays dependency-free).
pub const FURIFURI_SYNTH_EVENT_MAGIC: i64 = 0x4655_5249_5359_4E54;

/// Returns `true` when an incoming macOS `.flagsChanged` event carries Furifuri's
/// synthetic `kCGEventSourceUserData` magic tag and must be ignored by PTT monitors.
#[inline]
pub const fn should_ignore_synthetic_flags_event(user_data: i64) -> bool {
    user_data == FURIFURI_SYNTH_EVENT_MAGIC
}

pub use binding::{
    ComboModifiers, DEFAULT_HARD_TIMEOUT_MS, DEFAULT_LATCH_THRESHOLD_MS,
    DEFAULT_WATCHDOG_CONFIRM_POLLS, DEFAULT_WATCHDOG_INTERVAL_MS, KeyCode, PttBinding, PttConfig,
    SingleModifier,
};
pub use clock::{Clock, MockClock, SystemClock};
pub use error::PttError;
pub use platform::{BackendHandle, PlatformDiagnostics, RawBackendEvent, RawEventCallback};
pub use probe::{KeyStateProbe, MockKeyStateProbe, system_key_state_probe};
pub use runtime::{BackendFactory, EventListener, PttRuntime, PttSnapshot};
pub use state_machine::{
    CancelReason, EndReason, PttEvent, PttSessionMode, PttState, PttStateMachine,
};

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;

    fn make_machine() -> (PttStateMachine, Arc<MockClock>, Arc<MockKeyStateProbe>) {
        let clock = Arc::new(MockClock::new());
        let probe = Arc::new(MockKeyStateProbe::new(false));
        let machine = PttStateMachine::new(PttConfig::default(), clock.clone(), probe.clone());
        (machine, clock, probe)
    }

    #[test]
    fn crate_identity_smoke() {
        assert_eq!(CRATE_NAME, "furifuri-ptt");
    }

    #[test]
    fn synthetic_flags_event_filter_matches_only_furifuri_magic() {
        assert!(should_ignore_synthetic_flags_event(
            FURIFURI_SYNTH_EVENT_MAGIC
        ));
        assert_eq!(FURIFURI_SYNTH_EVENT_MAGIC.to_be_bytes(), *b"FURISYNT");
        assert!(!should_ignore_synthetic_flags_event(0));
        assert!(!should_ignore_synthetic_flags_event(1));
        assert!(!should_ignore_synthetic_flags_event(-1));
        assert!(!should_ignore_synthetic_flags_event(
            FURIFURI_SYNTH_EVENT_MAGIC.wrapping_add(1)
        ));
    }

    #[test]
    fn short_tap_under_250ms_latches_and_second_press_release_ends() {
        let (mut sm, clock, probe) = make_machine();

        // First press at t=0ms
        probe.set_pressed(true);
        let ev1 = sm.on_key_down();
        assert_eq!(sm.state(), PttState::Pressing);
        assert!(matches!(
            ev1.as_slice(),
            [PttEvent::Started { session_id: 1, .. }]
        ));

        // Release at t=120ms (< 250ms) => enters Latched, stays listening
        clock.advance(Duration::from_millis(120));
        probe.set_pressed(false);
        let ev2 = sm.on_key_up();
        assert_eq!(sm.state(), PttState::Latched);
        assert_eq!(sm.active_mode(), Some(PttSessionMode::TapToLatch));
        assert!(matches!(
            ev2.as_slice(),
            [PttEvent::Latched {
                session_id: 1,
                tap_duration_ms: 120,
                ..
            }]
        ));

        // Watchdog ticks while latched & key physically up MUST NOT end the latched session.
        for _ in 0..10 {
            clock.advance(Duration::from_millis(50));
            assert!(sm.tick().is_empty());
            assert_eq!(sm.state(), PttState::Latched);
        }

        // Second press at t=620ms arms release
        probe.set_pressed(true);
        let ev3 = sm.on_key_down();
        assert_eq!(sm.state(), PttState::LatchReleasing);
        assert!(matches!(
            ev3.as_slice(),
            [PttEvent::LatchReleaseArmed { session_id: 1, .. }]
        ));

        // Second release at t=700ms ends the session cleanly
        clock.advance(Duration::from_millis(80));
        probe.set_pressed(false);
        let ev4 = sm.on_key_up();
        assert_eq!(sm.state(), PttState::Idle);
        assert!(matches!(
            ev4.as_slice(),
            [PttEvent::Ended {
                session_id: 1,
                mode: PttSessionMode::TapToLatch,
                reason: EndReason::LatchReleased,
                duration_ms: 700,
                ..
            }]
        ));
    }

    #[test]
    fn long_hold_ends_immediately_on_release() {
        let (mut sm, clock, probe) = make_machine();

        probe.set_pressed(true);
        let _ = sm.on_key_down();
        assert_eq!(sm.state(), PttState::Pressing);

        // Advance past 250ms in 50ms ticks while physically held
        for _ in 0..5 {
            clock.advance(Duration::from_millis(50));
            let _ = sm.tick();
        }
        assert_eq!(sm.state(), PttState::Holding);
        assert_eq!(sm.active_mode(), Some(PttSessionMode::Hold));

        // Hold up to 600ms and release
        clock.advance(Duration::from_millis(350));
        probe.set_pressed(false);
        let ev = sm.on_key_up();
        assert_eq!(sm.state(), PttState::Idle);
        assert!(matches!(
            ev.as_slice(),
            [PttEvent::Ended {
                session_id: 1,
                mode: PttSessionMode::Hold,
                reason: EndReason::HoldReleased,
                duration_ms: 600,
                ..
            }]
        ));
    }

    #[test]
    fn unified_250ms_boundary_has_zero_threshold_gap() {
        // 249ms => strictly < 250ms => Tap-to-Latch
        {
            let (mut sm, clock, probe) = make_machine();
            probe.set_pressed(true);
            let _ = sm.on_key_down();
            clock.advance(Duration::from_millis(249));
            probe.set_pressed(false);
            let ev = sm.on_key_up();
            assert_eq!(sm.state(), PttState::Latched);
            assert!(matches!(
                ev.as_slice(),
                [PttEvent::Latched {
                    tap_duration_ms: 249,
                    ..
                }]
            ));
        }

        // Exact 250ms (even without an intermediate tick) => >= 250ms => Hold release
        {
            let (mut sm, clock, probe) = make_machine();
            probe.set_pressed(true);
            let _ = sm.on_key_down();
            clock.advance(Duration::from_millis(250));
            probe.set_pressed(false);
            let ev = sm.on_key_up();
            assert_eq!(sm.state(), PttState::Idle);
            assert!(matches!(
                ev.as_slice(),
                [PttEvent::Ended {
                    mode: PttSessionMode::Hold,
                    reason: EndReason::HoldReleased,
                    duration_ms: 250,
                    ..
                }]
            ));
        }

        // 251ms => Hold release
        {
            let (mut sm, clock, probe) = make_machine();
            probe.set_pressed(true);
            let _ = sm.on_key_down();
            clock.advance(Duration::from_millis(251));
            probe.set_pressed(false);
            let ev = sm.on_key_up();
            assert_eq!(sm.state(), PttState::Idle);
            assert!(matches!(
                ev.as_slice(),
                [PttEvent::Ended {
                    mode: PttSessionMode::Hold,
                    reason: EndReason::HoldReleased,
                    duration_ms: 251,
                    ..
                }]
            ));
        }
    }

    #[test]
    fn lost_key_up_triggers_watchdog_synthetic_key_up_within_180ms() {
        let (mut sm, clock, probe) = make_machine();

        probe.set_pressed(true);
        let _ = sm.on_key_down();

        // Hold for 400ms (8 ticks of 50ms)
        for _ in 0..8 {
            clock.advance(Duration::from_millis(50));
            let _ = sm.tick();
        }
        assert_eq!(sm.state(), PttState::Holding);

        // User physically releases key at t=400ms, but OS drops keyUp (e.g. Secure Input / UIPI).
        let release_time = clock.now();
        probe.set_pressed(false);

        // Poll 1 at +50ms: observes release once, waits for confirmation tick
        clock.advance(Duration::from_millis(50));
        assert!(sm.tick().is_empty());
        assert_eq!(sm.state(), PttState::Holding);

        // Poll 2 at +100ms (<= 180ms): synthesizes keyUp and ends cleanly!
        clock.advance(Duration::from_millis(50));
        let events = sm.tick();
        let recovery_latency = clock.now() - release_time;
        assert!(
            recovery_latency <= Duration::from_millis(180),
            "expected synthetic keyUp within 180ms, got {recovery_latency:?}"
        );
        assert_eq!(sm.state(), PttState::Idle);
        assert!(matches!(
            events.as_slice(),
            [
                PttEvent::WatchdogSyntheticKeyUp {
                    session_id: 1,
                    missing_polls: 2,
                    detected_after_ms: 100,
                    ..
                },
                PttEvent::Ended {
                    session_id: 1,
                    mode: PttSessionMode::Hold,
                    reason: EndReason::WatchdogSyntheticKeyUp,
                    duration_ms: 500,
                    ..
                }
            ]
        ));
    }

    #[test]
    fn transient_single_poll_glitch_does_not_falsely_end_hold() {
        let (mut sm, clock, probe) = make_machine();

        probe.set_pressed(true);
        let _ = sm.on_key_down();
        clock.advance(Duration::from_millis(300));
        let _ = sm.tick();
        assert_eq!(sm.state(), PttState::Holding);

        // Single false reading then back to pressed
        probe.set_pressed(false);
        clock.advance(Duration::from_millis(50));
        assert!(sm.tick().is_empty());
        assert_eq!(sm.state(), PttState::Holding);

        probe.set_pressed(true);
        clock.advance(Duration::from_millis(50));
        assert!(sm.tick().is_empty());
        assert_eq!(sm.state(), PttState::Holding);
    }

    #[test]
    fn lost_key_up_during_latch_releasing_also_recovers_within_180ms() {
        let (mut sm, clock, probe) = make_machine();

        // Enter Latched
        probe.set_pressed(true);
        let _ = sm.on_key_down();
        clock.advance(Duration::from_millis(100));
        probe.set_pressed(false);
        let _ = sm.on_key_up();
        assert_eq!(sm.state(), PttState::Latched);

        // Press second time, then physically release without OS keyUp
        clock.advance(Duration::from_millis(500));
        probe.set_pressed(true);
        let _ = sm.on_key_down();
        assert_eq!(sm.state(), PttState::LatchReleasing);

        let release_time = clock.now();
        probe.set_pressed(false);
        clock.advance(Duration::from_millis(50));
        assert!(sm.tick().is_empty());
        clock.advance(Duration::from_millis(50));
        let ev = sm.tick();
        assert!(clock.now() - release_time <= Duration::from_millis(180));
        assert_eq!(sm.state(), PttState::Idle);
        assert!(matches!(
            ev.as_slice(),
            [
                PttEvent::WatchdogSyntheticKeyUp { .. },
                PttEvent::Ended {
                    mode: PttSessionMode::TapToLatch,
                    reason: EndReason::WatchdogSyntheticKeyUp,
                    ..
                }
            ]
        ));
    }

    #[test]
    fn hard_timeout_60s_safely_terminates_latched_and_held_sessions() {
        // Case 1: Latched session left open for 60s
        {
            let (mut sm, clock, probe) = make_machine();
            probe.set_pressed(true);
            let _ = sm.on_key_down();
            clock.advance(Duration::from_millis(100));
            probe.set_pressed(false);
            let _ = sm.on_key_up();
            assert_eq!(sm.state(), PttState::Latched);

            // At 59_950ms total elapsed: still latched
            clock.set(Duration::from_millis(59_950));
            assert!(sm.tick().is_empty());
            assert_eq!(sm.state(), PttState::Latched);

            // At 60_000ms: hard timeout ends safely
            clock.set(Duration::from_millis(60_000));
            let ev = sm.tick();
            assert_eq!(sm.state(), PttState::Idle);
            assert!(matches!(
                ev.as_slice(),
                [PttEvent::Ended {
                    session_id: 1,
                    mode: PttSessionMode::TapToLatch,
                    reason: EndReason::HardTimeout,
                    duration_ms: 60_000,
                    ..
                }]
            ));
        }

        // Case 2: Stuck physical key held for 60s; auto-repeat keyDown after timeout is suppressed
        {
            let (mut sm, clock, probe) = make_machine();
            probe.set_pressed(true);
            let _ = sm.on_key_down();
            clock.set(Duration::from_millis(60_000));
            let ev = sm.tick();
            assert_eq!(sm.state(), PttState::Idle);
            assert!(matches!(
                ev.as_slice(),
                [PttEvent::Ended {
                    reason: EndReason::HardTimeout,
                    ..
                }]
            ));

            // Subsequent auto-repeat keyDown while key never released MUST NOT start a new session
            assert!(sm.on_key_down().is_empty());
            assert_eq!(sm.state(), PttState::Idle);

            // Once released, a fresh press starts session #2
            probe.set_pressed(false);
            assert!(sm.on_key_up().is_empty());
            probe.set_pressed(true);
            let ev2 = sm.on_key_down();
            assert!(matches!(
                ev2.as_slice(),
                [PttEvent::Started { session_id: 2, .. }]
            ));
        }
    }

    #[test]
    fn duplicate_key_down_is_debounced_without_resetting_session_or_timer() {
        let (mut sm, clock, probe) = make_machine();

        probe.set_pressed(true);
        let ev1 = sm.on_key_down();
        assert_eq!(ev1.len(), 1);
        assert_eq!(sm.active_session_id(), Some(1));

        // OS key auto-repeat fires multiple keyDown events during pressing & holding
        clock.advance(Duration::from_millis(100));
        assert!(sm.on_key_down().is_empty());
        clock.advance(Duration::from_millis(150));
        assert!(sm.on_key_down().is_empty());

        // Total elapsed is 250ms (was NOT reset by duplicate keyDown) => Hold release!
        probe.set_pressed(false);
        let ev2 = sm.on_key_up();
        assert_eq!(sm.state(), PttState::Idle);
        assert!(matches!(
            ev2.as_slice(),
            [PttEvent::Ended {
                session_id: 1,
                mode: PttSessionMode::Hold,
                reason: EndReason::HoldReleased,
                duration_ms: 250,
                ..
            }]
        ));
    }

    #[test]
    fn explicit_cancel_aborts_active_session_and_ignores_auto_repeat_until_release() {
        let (mut sm, clock, probe) = make_machine();

        // Cancel while Idle is a no-op
        assert!(sm.cancel(CancelReason::UserEscape).is_empty());

        // Cancel while Pressing/Holding
        probe.set_pressed(true);
        let _ = sm.on_key_down();
        clock.advance(Duration::from_millis(180));
        let ev = sm.cancel(CancelReason::UserEscape);
        assert_eq!(sm.state(), PttState::Idle);
        assert!(matches!(
            ev.as_slice(),
            [PttEvent::Cancelled {
                session_id: 1,
                reason: CancelReason::UserEscape,
                duration_ms: 180,
                ..
            }]
        ));

        // Held key auto-repeat is suppressed until keyUp
        assert!(sm.on_key_down().is_empty());
        probe.set_pressed(false);
        assert!(sm.on_key_up().is_empty());

        // Cancel while Latched
        probe.set_pressed(true);
        let _ = sm.on_key_down();
        clock.advance(Duration::from_millis(80));
        probe.set_pressed(false);
        let _ = sm.on_key_up();
        assert_eq!(sm.state(), PttState::Latched);

        clock.advance(Duration::from_millis(1000));
        let ev2 = sm.cancel(CancelReason::ExplicitCancel);
        assert_eq!(sm.state(), PttState::Idle);
        assert!(matches!(
            ev2.as_slice(),
            [PttEvent::Cancelled {
                session_id: 2,
                reason: CancelReason::ExplicitCancel,
                duration_ms: 1080,
                ..
            }]
        ));
    }

    #[test]
    fn combo_hotkey_conflict_returns_structured_error_and_records_status() {
        let clock = Arc::new(MockClock::new());
        let probe = Arc::new(MockKeyStateProbe::new(false));
        let conflict_binding = PttBinding::default_combo();

        let factory: BackendFactory = Arc::new(|binding, _cb| match binding {
            PttBinding::Combo { .. } => Err(PttError::HotkeyConflict {
                binding: binding.label(),
                detail: "simulated OS conflict (already registered)".to_owned(),
            }),
            PttBinding::SingleModifier(_) => {
                struct DummyHandle;
                impl BackendHandle for DummyHandle {
                    fn backend_name(&self) -> &'static str {
                        "mock-single"
                    }
                    fn stop(self: Box<Self>) {}
                }
                Ok(Box::new(DummyHandle))
            }
        });

        let runtime = PttRuntime::with_dependencies(
            PttConfig::with_binding(conflict_binding.clone()),
            clock,
            probe,
            factory,
        );

        let received: Arc<Mutex<Vec<PttEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let received_cb = received.clone();
        let _sub = runtime.subscribe(Arc::new(move |ev| {
            received_cb.lock().unwrap().push(ev);
        }));

        let err = runtime.start().expect_err("combo conflict must fail");
        assert!(err.is_conflict());
        assert_eq!(err.code(), "PTT_HOTKEY_CONFLICT");
        assert!(!runtime.is_running());

        let snap = runtime.snapshot();
        assert!(!snap.running);
        assert!(snap.conflict_error.is_some());
        assert!(
            snap.conflict_error
                .as_deref()
                .unwrap()
                .contains(&conflict_binding.label())
        );

        let events = received.lock().unwrap();
        assert!(matches!(
            events.as_slice(),
            [PttEvent::Error { code, .. }] if code == "PTT_HOTKEY_CONFLICT"
        ));
    }

    #[test]
    fn combo_without_modifiers_is_rejected_as_invalid_binding() {
        let invalid = PttBinding::Combo {
            modifiers: ComboModifiers::default(),
            key: KeyCode::Space,
        };
        let err = invalid.validate().expect_err("modifierless combo invalid");
        assert_eq!(err.code(), "PTT_INVALID_BINDING");
    }

    #[test]
    fn listener_calling_snapshot_during_startup_warning_and_conflict_does_not_deadlock() {
        struct DummyHandle;
        impl BackendHandle for DummyHandle {
            fn backend_name(&self) -> &'static str {
                "mock-warning"
            }
            fn stop(self: Box<Self>) {}
        }

        // Case 1: synchronous startup Warning emitted inside backend_factory while listener calls snapshot().
        {
            let clock = Arc::new(MockClock::new());
            let probe = Arc::new(MockKeyStateProbe::new(false));
            let factory: BackendFactory = Arc::new(|_binding, on_raw| {
                on_raw(RawBackendEvent::Warning {
                    code: "MOCK_STARTUP_WARN".to_owned(),
                    message: "synchronous startup warning".to_owned(),
                });
                Ok(Box::new(DummyHandle))
            });
            let runtime = Arc::new(PttRuntime::with_dependencies(
                PttConfig::default(),
                clock,
                probe,
                factory,
            ));

            let observed: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
            let rt_weak = Arc::downgrade(&runtime);
            let obs_cb = observed.clone();
            let _sub = runtime.subscribe(Arc::new(move |ev| {
                let rt = rt_weak.upgrade().expect("runtime alive");
                let snap = rt.snapshot();
                if let PttEvent::Warning { code, .. } = ev {
                    obs_cb.lock().unwrap().push((code, snap.running));
                }
            }));

            let snap = runtime.start().expect("startup warning still succeeds");
            assert!(snap.running);
            let _ = runtime.stop();

            let list = observed.lock().unwrap();
            assert_eq!(list.as_slice(), &[("MOCK_STARTUP_WARN".to_owned(), false)]);
        }

        // Case 2: synchronous HotkeyConflict Err returned by backend_factory while listener calls snapshot().
        {
            let clock = Arc::new(MockClock::new());
            let probe = Arc::new(MockKeyStateProbe::new(false));
            let factory: BackendFactory = Arc::new(|binding, _on_raw| {
                Err(PttError::HotkeyConflict {
                    binding: binding.label(),
                    detail: "simulated conflict".to_owned(),
                })
            });
            let runtime = Arc::new(PttRuntime::with_dependencies(
                PttConfig::with_binding(PttBinding::default_combo()),
                clock,
                probe,
                factory,
            ));

            let observed: Arc<Mutex<Vec<(String, bool, bool)>>> = Arc::new(Mutex::new(Vec::new()));
            let rt_weak = Arc::downgrade(&runtime);
            let obs_cb = observed.clone();
            let _sub = runtime.subscribe(Arc::new(move |ev| {
                let rt = rt_weak.upgrade().expect("runtime alive");
                let snap = rt.snapshot();
                if let PttEvent::Error { code, .. } = ev {
                    obs_cb
                        .lock()
                        .unwrap()
                        .push((code, snap.running, snap.conflict_error.is_some()));
                }
            }));

            let err = runtime.start().expect_err("conflict must fail");
            assert!(err.is_conflict());

            let list = observed.lock().unwrap();
            assert_eq!(
                list.as_slice(),
                &[("PTT_HOTKEY_CONFLICT".to_owned(), false, true)]
            );
        }
    }

    #[test]
    fn panicking_listener_is_contained_without_unwinding_past_dispatch() {
        let clock = Arc::new(MockClock::new());
        let probe = Arc::new(MockKeyStateProbe::new(false));
        let factory: BackendFactory = Arc::new(|_, _| Err(PttError::UnsupportedPlatform));
        let runtime = PttRuntime::with_dependencies(PttConfig::default(), clock, probe, factory);

        let _bad = runtime.subscribe(Arc::new(|_| {
            panic!("intentional test panic inside listener");
        }));
        let received = Arc::new(Mutex::new(0usize));
        let received_cb = received.clone();
        let _good = runtime.subscribe(Arc::new(move |_| {
            *received_cb.lock().unwrap() += 1;
        }));

        let events = runtime.simulate_key_down();
        assert_eq!(events.len(), 1);
        assert_eq!(*received.lock().unwrap(), 1);
    }

    #[test]
    fn windows_ll_hook_classifier_preserves_left_control_and_detects_altgr_on_right_alt() {
        use crate::platform::win_logic::{
            LLKHF_EXTENDED_BIT, LlHookAction, LlHookClassifier, VK_LCONTROL_CODE, VK_RMENU_CODE,
        };

        // Binding LeftControl must NOT be swallowed by AltGr VK_LCONTROL tracking.
        let lctrl = LlHookClassifier::new(SingleModifier::LeftControl.windows_vk());
        assert_eq!(
            lctrl.classify(VK_LCONTROL_CODE, 0, 1000, true, false),
            LlHookAction::TargetDown {
                altgr_warning: false
            }
        );
        assert_eq!(
            lctrl.classify(VK_LCONTROL_CODE, 0, 1120, false, true),
            LlHookAction::TargetUp
        );

        // Binding RightAltOption tracks synthetic non-extended VK_LCONTROL followed by VK_RMENU <= 5ms.
        let ralt = LlHookClassifier::new(SingleModifier::RightAltOption.windows_vk());
        assert_eq!(
            ralt.classify(VK_LCONTROL_CODE, 0, 2000, true, false),
            LlHookAction::Ignore
        );
        assert_eq!(
            ralt.classify(VK_RMENU_CODE, LLKHF_EXTENDED_BIT, 2002, true, false),
            LlHookAction::TargetDown {
                altgr_warning: true
            }
        );
        assert_eq!(
            ralt.classify(VK_RMENU_CODE, LLKHF_EXTENDED_BIT, 2100, false, true),
            LlHookAction::TargetUp
        );
    }

    #[test]
    fn windows_combo_press_tracker_serializes_down_and_recovers_fast_repress() {
        use crate::platform::win_logic::ComboPressTracker;

        let tracker = ComboPressTracker::new();
        let (mut sm, clock, _probe) = make_machine();
        let sm_cell = Mutex::new(&mut sm);

        let emit = |raw: RawBackendEvent| {
            let mut guard = sm_cell.lock().unwrap();
            match raw {
                RawBackendEvent::KeyDown => {
                    let _ = guard.on_key_down();
                }
                RawBackendEvent::KeyUp => {
                    let _ = guard.on_key_up();
                }
                RawBackendEvent::Cancel(r) => {
                    let _ = guard.cancel(r);
                }
                RawBackendEvent::Warning { .. } => {}
            }
        };

        let probe_calls = std::sync::atomic::AtomicUsize::new(0);

        // Idle polls must never invoke the physical key-state probe closure.
        tracker.on_poll(
            || {
                probe_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                false
            },
            &emit,
        );
        assert_eq!(probe_calls.load(std::sync::atomic::Ordering::Relaxed), 0);

        // First WM_HOTKEY enters Pressing cleanly; poll while still physically down is a no-op.
        tracker.on_wm_hotkey(&emit);
        assert_eq!(sm_cell.lock().unwrap().state(), PttState::Pressing);
        tracker.on_poll(
            || {
                probe_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            },
            &emit,
        );
        assert_eq!(probe_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(sm_cell.lock().unwrap().state(), PttState::Pressing);

        // User releases and re-presses within 20ms sleep window (100ms total < 250ms):
        // Second WM_HOTKEY synthesizes the missed KeyUp (Pressing -> Latched) then KeyDown (Latched -> LatchReleasing).
        clock.advance(Duration::from_millis(100));
        tracker.on_wm_hotkey(&emit);
        assert_eq!(sm_cell.lock().unwrap().state(), PttState::LatchReleasing);

        // Subsequent poll observes physical release => KeyUp finishes the latched session cleanly.
        clock.advance(Duration::from_millis(60));
        tracker.on_poll(
            || {
                probe_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                false
            },
            &emit,
        );
        assert_eq!(probe_calls.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(sm_cell.lock().unwrap().state(), PttState::Idle);

        // Once back to idle, polling again skips invoking the probe closure.
        tracker.on_poll(
            || {
                probe_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                false
            },
            &emit,
        );
        assert_eq!(probe_calls.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn restore_latch_silent_requires_idle_released_emits_no_events_and_allows_clean_single_tap_exit()
    {
        let clock = Arc::new(MockClock::new());
        let probe = Arc::new(MockKeyStateProbe::new(false));
        let factory: BackendFactory = Arc::new(|_, _| Err(PttError::UnsupportedPlatform));
        let runtime = PttRuntime::with_dependencies(
            PttConfig::default(),
            clock.clone(),
            probe.clone(),
            factory,
        );

        let received: Arc<Mutex<Vec<PttEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let received_cb = received.clone();
        let _sub = runtime.subscribe(Arc::new(move |ev| {
            received_cb.lock().unwrap().push(ev);
        }));

        // 1. Refuses to restore if physical key probe says key is currently held down.
        probe.set_pressed(true);
        assert!(!runtime.restore_latch_silent());
        assert_eq!(runtime.snapshot().state, PttState::Idle);
        assert!(received.lock().unwrap().is_empty());

        // 2. Refuses to restore while actively Pressing / Holding.
        let _ = runtime.simulate_key_down();
        assert_eq!(runtime.snapshot().state, PttState::Pressing);
        assert!(!runtime.restore_latch_silent());
        assert_eq!(runtime.snapshot().state, PttState::Pressing);

        // 3. Cancel while key held -> awaiting_physical_release == true -> refuses restore until keyUp!
        let _ = runtime.cancel(CancelReason::ExplicitCancel);
        assert_eq!(runtime.snapshot().state, PttState::Idle);
        probe.set_pressed(false);
        assert!(!runtime.restore_latch_silent());
        let _ = runtime.simulate_key_up(); // clears awaiting_physical_release
        received.lock().unwrap().clear();

        // 4. Now Idle + released -> restore_latch_silent() succeeds silently with 0 emitted events!
        assert!(runtime.restore_latch_silent());
        let snap = runtime.snapshot();
        assert_eq!(snap.state, PttState::Latched);
        assert_eq!(snap.mode, Some(PttSessionMode::TapToLatch));
        assert!(snap.active_session_id.is_some());
        assert!(
            received.lock().unwrap().is_empty(),
            "restore_latch_silent must NEVER emit Started or Latched events"
        );

        // 5. Already Latched -> returns false (idempotent guard).
        assert!(!runtime.restore_latch_silent());

        // 6. Single physical tap cleanly exits Latched -> LatchReleasing -> Idle!
        probe.set_pressed(true);
        let ev_down = runtime.simulate_key_down();
        assert_eq!(runtime.snapshot().state, PttState::LatchReleasing);
        assert!(matches!(
            ev_down.as_slice(),
            [PttEvent::LatchReleaseArmed { .. }]
        ));
        clock.advance(Duration::from_millis(60));
        probe.set_pressed(false);
        let ev_up = runtime.simulate_key_up();
        assert_eq!(runtime.snapshot().state, PttState::Idle);
        assert!(matches!(
            ev_up.as_slice(),
            [PttEvent::Ended {
                mode: PttSessionMode::TapToLatch,
                reason: EndReason::LatchReleased,
                ..
            }]
        ));
    }

    #[test]
    fn refresh_latch_keepalive_silent_extends_latched_past_60s_without_events_and_ignores_other_states()
    {
        let clock = Arc::new(MockClock::new());
        let probe = Arc::new(MockKeyStateProbe::new(false));
        let factory: BackendFactory = Arc::new(|_, _| Err(PttError::UnsupportedPlatform));
        let runtime = PttRuntime::with_dependencies(
            PttConfig::default(),
            clock.clone(),
            probe.clone(),
            factory,
        );

        let received: Arc<Mutex<Vec<PttEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let received_cb = received.clone();
        let _sub = runtime.subscribe(Arc::new(move |ev| {
            received_cb.lock().unwrap().push(ev);
        }));

        // 1. Idle -> returns false, no events.
        assert!(!runtime.refresh_latch_keepalive_silent());
        assert!(received.lock().unwrap().is_empty());

        // 2. Pressing & Holding -> returns false and MUST NOT extend the 60s hard timeout!
        let (mut sm, sm_clock, sm_probe) = make_machine();
        sm_probe.set_pressed(true);
        let _ = sm.on_key_down();
        assert_eq!(sm.state(), PttState::Pressing);
        assert!(!sm.refresh_latch_keepalive_silent());

        sm_clock.advance(Duration::from_millis(300));
        let _ = sm.tick();
        assert_eq!(sm.state(), PttState::Holding);
        sm_clock.advance(Duration::from_secs(50));
        assert!(!sm.refresh_latch_keepalive_silent());
        sm_clock.advance(Duration::from_secs(10));
        let ev_hold_timeout = sm.tick();
        assert_eq!(sm.state(), PttState::Idle);
        assert!(matches!(
            ev_hold_timeout.as_slice(),
            [PttEvent::Ended {
                mode: PttSessionMode::Hold,
                reason: EndReason::HardTimeout,
                ..
            }]
        ));
        sm_probe.set_pressed(false);
        let _ = sm.on_key_up();

        // 3. Latched -> silent keepalive refreshes `started_at`, survives > 60s (100s total) with
        //    zero emitted events, and still triggers HardTimeout after 60s of inactivity.
        sm_probe.set_pressed(true);
        let _ = sm.on_key_down();
        sm_clock.advance(Duration::from_millis(100));
        sm_probe.set_pressed(false);
        let _ = sm.on_key_up();
        assert_eq!(sm.state(), PttState::Latched);

        sm_clock.advance(Duration::from_secs(50));
        assert!(sm.refresh_latch_keepalive_silent());
        assert!(sm.tick().is_empty());
        assert_eq!(sm.state(), PttState::Latched);

        sm_clock.advance(Duration::from_secs(50));
        assert!(
            sm.tick().is_empty(),
            "refreshed Latched session must survive past 60s (100s total elapsed)"
        );
        assert_eq!(sm.state(), PttState::Latched);

        // Also check runtime wrapper emits 0 events on Latched refresh.
        assert!(runtime.restore_latch_silent());
        received.lock().unwrap().clear();
        assert!(runtime.refresh_latch_keepalive_silent());
        assert!(received.lock().unwrap().is_empty());

        // Stop refreshing -> after 60s from last refresh, HardTimeout still protects against stuck mic.
        sm_clock.advance(Duration::from_secs(10));
        let ev_latch_timeout = sm.tick();
        assert_eq!(sm.state(), PttState::Idle);
        assert!(matches!(
            ev_latch_timeout.as_slice(),
            [PttEvent::Ended {
                mode: PttSessionMode::TapToLatch,
                reason: EndReason::HardTimeout,
                ..
            }]
        ));
    }
}
