//! High-level runtime wiring the native OS PTT backend, `PttStateMachine`, 50ms watchdog thread,
//! and thread-safe event fan-out.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::binding::{PttBinding, PttConfig};
use crate::clock::{Clock, SystemClock};
use crate::error::PttError;
use crate::platform::{self, BackendHandle, PlatformDiagnostics, RawBackendEvent, RawEventCallback};
use crate::probe::KeyStateProbe;
use crate::state_machine::{CancelReason, PttEvent, PttSessionMode, PttState, PttStateMachine};

/// Event listener callback registered with [`PttRuntime`].
pub type EventListener = Arc<dyn Fn(PttEvent) + Send + Sync>;

/// Factory closure used to construct a native or mock backend handle (injectable for tests).
pub type BackendFactory =
    Arc<dyn Fn(&PttBinding, RawEventCallback) -> Result<Box<dyn BackendHandle>, PttError> + Send + Sync>;

/// Snapshot of the current PTT runtime state, configuration, and platform diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PttSnapshot {
    pub running: bool,
    pub state: PttState,
    pub mode: Option<PttSessionMode>,
    pub active_session_id: Option<u64>,
    pub binding: PttBinding,
    pub binding_label: String,
    pub latch_threshold_ms: u64,
    pub watchdog_interval_ms: u64,
    pub hard_timeout_ms: u64,
    pub conflict_error: Option<String>,
    pub last_error: Option<String>,
    pub diagnostics: PlatformDiagnostics,
}

struct RunningSession {
    backend: Box<dyn BackendHandle>,
    watchdog_stop: Arc<(Mutex<bool>, Condvar)>,
    watchdog_thread: Option<JoinHandle<()>>,
}

impl RunningSession {
    fn stop(mut self) {
        {
            let (lock, cvar) = &*self.watchdog_stop;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.watchdog_thread.take() {
            let _ = handle.join();
        }
        self.backend.stop();
    }
}

/// Thread-safe PTT runtime controller usable from both native Rust binaries and NSH `bridge_ptt`.
pub struct PttRuntime {
    machine: Arc<Mutex<PttStateMachine>>,
    listeners: Arc<Mutex<Vec<(u64, EventListener)>>>,
    next_listener_id: AtomicU64,
    backend_factory: BackendFactory,
    running: Mutex<Option<RunningSession>>,
    last_error: Mutex<Option<PttError>>,
    running_flag: AtomicBool,
    starting: AtomicBool,
}

struct StartingGuard<'a>(&'a AtomicBool);

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl PttRuntime {
    /// Creates a runtime wired to the native OS clock, physical key probe, and platform backend.
    pub fn new(config: PttConfig) -> Self {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
        let probe: Arc<dyn KeyStateProbe> = platform::system_key_state_probe();
        let factory: BackendFactory = Arc::new(platform::start_backend);
        Self::with_dependencies(config, clock, probe, factory)
    }

    /// Creates a runtime with injected `Clock`, `KeyStateProbe`, and `BackendFactory` (for tests).
    pub fn with_dependencies(
        config: PttConfig,
        clock: Arc<dyn Clock>,
        probe: Arc<dyn KeyStateProbe>,
        backend_factory: BackendFactory,
    ) -> Self {
        Self {
            machine: Arc::new(Mutex::new(PttStateMachine::new(config, clock, probe))),
            listeners: Arc::new(Mutex::new(Vec::new())),
            next_listener_id: AtomicU64::new(1),
            backend_factory,
            running: Mutex::new(None),
            last_error: Mutex::new(None),
            running_flag: AtomicBool::new(false),
            starting: AtomicBool::new(false),
        }
    }

    /// Subscribe to all PTT state-machine and diagnostic events. Returns a listener ID.
    pub fn subscribe(&self, listener: EventListener) -> u64 {
        let id = self.next_listener_id.fetch_add(1, Ordering::AcqRel);
        let mut listeners = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        listeners.push((id, listener));
        id
    }

    /// Unsubscribe a previously registered listener ID.
    pub fn unsubscribe(&self, id: u64) {
        let mut listeners = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        listeners.retain(|(existing, _)| *existing != id);
    }

    /// Returns whether the native OS PTT listener is currently active.
    pub fn is_running(&self) -> bool {
        self.running_flag.load(Ordering::Acquire)
    }

    /// Captures a consistent snapshot of the runtime state and platform diagnostics.
    pub fn snapshot(&self) -> PttSnapshot {
        let (state, mode, active_session_id, config) = {
            let machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
            (
                machine.state(),
                machine.active_mode(),
                machine.active_session_id(),
                machine.config().clone(),
            )
        };
        let (running, suppression_count) = {
            let guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some(session) => (true, session.backend.alt_menu_suppression_count()),
                None => (false, 0),
            }
        };
        let (conflict_error, last_error) = {
            let guard = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some(err) if err.is_conflict() => (Some(err.to_string()), Some(err.to_string())),
                Some(err) => (None, Some(err.to_string())),
                None => (None, None),
            }
        };

        let diagnostics = platform::diagnostics(&config.binding, suppression_count);
        let binding_label = config.binding.label();

        PttSnapshot {
            running,
            state,
            mode,
            active_session_id,
            binding: config.binding,
            binding_label,
            latch_threshold_ms: u64::try_from(config.latch_threshold.as_millis()).unwrap_or(250),
            watchdog_interval_ms: u64::try_from(config.watchdog_interval.as_millis()).unwrap_or(50),
            hard_timeout_ms: u64::try_from(config.hard_timeout.as_millis()).unwrap_or(60_000),
            conflict_error,
            last_error,
            diagnostics,
        }
    }

    /// Updates the configured PTT binding. If currently running, restarts the backend with the
    /// new binding; on registration error (e.g. hotkey conflict), records the error and emits an
    /// `Error` event.
    pub fn configure_binding(&self, binding: PttBinding) -> Result<PttSnapshot, PttError> {
        binding.validate()?;
        let was_running = self.is_running();
        if was_running {
            self.stop();
        }
        {
            let mut machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
            let mut cfg = machine.config().clone();
            cfg.binding = binding;
            machine.set_config(cfg);
        }
        {
            let mut err_slot = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
            *err_slot = None;
        }
        if was_running {
            self.start()?;
        }
        Ok(self.snapshot())
    }

    /// Starts the native OS PTT backend and its 50ms watchdog loop.
    ///
    /// Invariant: no internal `Mutex` (`running`, `machine`, `last_error`, `listeners`) is held
    /// while invoking `backend_factory` or dispatching any event (including synchronous startup
    /// warnings or registration errors), so listeners may safely inspect `snapshot()`.
    pub fn start(&self) -> Result<PttSnapshot, PttError> {
        {
            let running_guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
            if running_guard.is_some() {
                drop(running_guard);
                return Ok(self.snapshot());
            }
        }

        if self
            .starting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(PttError::AlreadyRunning);
        }
        let _starting_guard = StartingGuard(&self.starting);

        let (binding, watchdog_interval) = {
            let machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
            (
                machine.config().binding.clone(),
                machine.config().watchdog_interval,
            )
        };

        let machine_for_cb = self.machine.clone();
        let listeners_for_cb = self.listeners.clone();
        let on_raw: RawEventCallback = Arc::new(move |raw_event| {
            let events = {
                let mut machine = machine_for_cb.lock().unwrap_or_else(|e| e.into_inner());
                match raw_event {
                    RawBackendEvent::KeyDown => machine.on_key_down(),
                    RawBackendEvent::KeyUp => machine.on_key_up(),
                    RawBackendEvent::Cancel(reason) => machine.cancel(reason),
                    RawBackendEvent::Warning { code, message } => {
                        vec![machine.emit_warning(code, message)]
                    }
                }
            };
            dispatch_events(&listeners_for_cb, events);
        });

        let backend = match (self.backend_factory)(&binding, on_raw) {
            Ok(handle) => handle,
            Err(err) => {
                {
                    let mut err_slot = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
                    *err_slot = Some(err.clone());
                }
                let error_event = {
                    let mut machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
                    machine.emit_error(err.code(), err.to_string())
                };
                // No locks are held here: listeners can safely call `runtime.snapshot()`.
                dispatch_events(&self.listeners, vec![error_event]);
                return Err(err);
            }
        };

        {
            let mut err_slot = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
            *err_slot = None;
        }

        let watchdog_stop = Arc::new((Mutex::new(false), Condvar::new()));
        let wd_stop_clone = watchdog_stop.clone();
        let wd_machine = self.machine.clone();
        let wd_listeners = self.listeners.clone();
        let interval = watchdog_interval.max(Duration::from_millis(10));

        let watchdog_thread = match thread::Builder::new()
            .name("furifuri-ptt-watchdog".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*wd_stop_clone;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    let (guard, _) = cvar
                        .wait_timeout(stopped, interval)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = guard;
                    if *stopped {
                        break;
                    }
                    drop(stopped);

                    let events = {
                        let mut machine = wd_machine.lock().unwrap_or_else(|e| e.into_inner());
                        machine.tick()
                    };
                    dispatch_events(&wd_listeners, events);

                    stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                }
            }) {
            Ok(handle) => Some(handle),
            Err(e) => {
                backend.stop();
                let err = PttError::PlatformError {
                    code: -1,
                    detail: format!("failed to spawn PTT watchdog thread: {e}"),
                };
                {
                    let mut err_slot = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
                    *err_slot = Some(err.clone());
                }
                let error_event = {
                    let mut machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
                    machine.emit_error(err.code(), err.to_string())
                };
                dispatch_events(&self.listeners, vec![error_event]);
                return Err(err);
            }
        };

        let new_session = RunningSession {
            backend,
            watchdog_stop,
            watchdog_thread,
        };
        let redundant = {
            let mut running_guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
            if running_guard.is_some() {
                Some(new_session)
            } else {
                *running_guard = Some(new_session);
                self.running_flag.store(true, Ordering::Release);
                None
            }
        };
        if let Some(extra) = redundant {
            extra.stop();
        }
        Ok(self.snapshot())
    }

    /// Stops the native OS backend and watchdog thread, safely ending any active session.
    pub fn stop(&self) -> PttSnapshot {
        let session = {
            let mut running_guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
            self.running_flag.store(false, Ordering::Release);
            running_guard.take()
        };
        if let Some(session) = session {
            session.stop();
        }
        let events = {
            let mut machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
            machine.stop()
        };
        dispatch_events(&self.listeners, events);
        self.snapshot()
    }

    /// Silently transitions the state machine from `PttState::Idle` into `PttState::Latched`
    /// without emitting any [`PttEvent`] to subscribers. Returns `false` if the runtime is
    /// not idle or the physical key is currently held down.
    pub fn restore_latch_silent(&self) -> bool {
        let mut machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
        machine.restore_latch_silent()
    }

    /// Silently refreshes the `hard_timeout` anchor while `PttState::Latched` without emitting
    /// any [`PttEvent`]. Returns `false` with zero side effects in every other state.
    pub fn refresh_latch_keepalive_silent(&self) -> bool {
        let mut machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
        machine.refresh_latch_keepalive_silent()
    }

    /// Explicitly cancels an active PTT session (e.g. UI Cancel button or Escape key).
    pub fn cancel(&self, reason: CancelReason) -> PttSnapshot {
        let events = {
            let mut machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
            machine.cancel(reason)
        };
        dispatch_events(&self.listeners, events);
        self.snapshot()
    }

    /// Injects a synthetic keyDown into the state machine (for diagnostics/tests).
    pub fn simulate_key_down(&self) -> Vec<PttEvent> {
        let events = {
            let mut machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
            machine.on_key_down()
        };
        dispatch_events(&self.listeners, events.clone());
        events
    }

    /// Injects a synthetic keyUp into the state machine (for diagnostics/tests).
    pub fn simulate_key_up(&self) -> Vec<PttEvent> {
        let events = {
            let mut machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
            machine.on_key_up()
        };
        dispatch_events(&self.listeners, events.clone());
        events
    }
}

impl Drop for PttRuntime {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn dispatch_events(listeners: &Arc<Mutex<Vec<(u64, EventListener)>>>, events: Vec<PttEvent>) {
    if events.is_empty() {
        return;
    }
    let snapshot: Vec<EventListener> = {
        let guard = listeners.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().map(|(_, cb)| cb.clone()).collect()
    };
    for event in events {
        for cb in &snapshot {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cb(event.clone());
            }));
        }
    }
}
