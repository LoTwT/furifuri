//! Pure, deterministic dual-mode PTT state machine + 50ms stuck-mic watchdog + 60s hard timeout.

use std::sync::Arc;
use std::time::Duration;

use crate::binding::PttConfig;
use crate::clock::Clock;
use crate::probe::KeyStateProbe;

/// Observable state of the PTT state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PttState {
    /// Not listening.
    Idle,
    /// Key pressed, elapsed `< latch_threshold` (250ms); releasing enters `Latched`.
    Pressing,
    /// Key held `>= latch_threshold` (250ms); releasing ends immediately as Hold.
    Holding,
    /// Short tap released (`< 250ms`); listening remains active until second press+release, cancel, or 60s timeout.
    Latched,
    /// Second press occurred while `Latched`; releasing ends the latched session.
    LatchReleasing,
}

impl PttState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Pressing => "pressing",
            Self::Holding => "holding",
            Self::Latched => "latched",
            Self::LatchReleasing => "latch_releasing",
        }
    }

    /// Whether a PTT listening session is currently active.
    pub fn is_listening(self) -> bool {
        !matches!(self, Self::Idle)
    }

    /// Whether the physical key is expected to remain depressed in this state.
    pub fn expects_physical_key_down(self) -> bool {
        matches!(self, Self::Pressing | Self::Holding | Self::LatchReleasing)
    }
}

/// High-level interaction mode for the active or finished PTT session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PttSessionMode {
    /// Initial `< 250ms` window before Hold vs Tap-to-Latch is decided.
    Pending,
    /// Hold-to-talk (`>= 250ms`).
    Hold,
    /// Tap-to-Latch (`< 250ms` short tap).
    TapToLatch,
}

impl PttSessionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Hold => "hold",
            Self::TapToLatch => "tap_to_latch",
        }
    }
}

/// Why an active PTT session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// User held `>= 250ms` and released the key.
    HoldReleased,
    /// User tapped `< 250ms` to latch, then pressed & released again to finish.
    LatchReleased,
    /// Physical key-state watchdog detected key release after a dropped OS `keyUp`.
    WatchdogSyntheticKeyUp,
    /// Absolute 60s hard timeout expired.
    HardTimeout,
    /// Listener was explicitly stopped while active.
    Stopped,
}

impl EndReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HoldReleased => "hold_released",
            Self::LatchReleased => "latch_released",
            Self::WatchdogSyntheticKeyUp => "watchdog_synthetic_key_up",
            Self::HardTimeout => "hard_timeout",
            Self::Stopped => "stopped",
        }
    }
}

/// Why an active PTT session was cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// User pressed Escape to discard the current session.
    UserEscape,
    /// Caller invoked explicit `cancel()`.
    ExplicitCancel,
}

impl CancelReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserEscape => "user_escape",
            Self::ExplicitCancel => "explicit_cancel",
        }
    }
}

/// Structured event emitted by the PTT state machine and runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PttEvent {
    Started {
        seq: u64,
        session_id: u64,
        timestamp_ms: u64,
        binding_label: String,
    },
    HoldEngaged {
        seq: u64,
        session_id: u64,
        timestamp_ms: u64,
        elapsed_ms: u64,
    },
    Latched {
        seq: u64,
        session_id: u64,
        timestamp_ms: u64,
        tap_duration_ms: u64,
    },
    LatchReleaseArmed {
        seq: u64,
        session_id: u64,
        timestamp_ms: u64,
    },
    WatchdogSyntheticKeyUp {
        seq: u64,
        session_id: u64,
        timestamp_ms: u64,
        missing_polls: u32,
        detected_after_ms: u64,
    },
    Ended {
        seq: u64,
        session_id: u64,
        timestamp_ms: u64,
        mode: PttSessionMode,
        reason: EndReason,
        duration_ms: u64,
    },
    Cancelled {
        seq: u64,
        session_id: u64,
        timestamp_ms: u64,
        reason: CancelReason,
        duration_ms: u64,
    },
    Warning {
        seq: u64,
        timestamp_ms: u64,
        state: PttState,
        mode: Option<PttSessionMode>,
        code: String,
        message: String,
    },
    Error {
        seq: u64,
        timestamp_ms: u64,
        state: PttState,
        mode: Option<PttSessionMode>,
        code: String,
        message: String,
    },
}

impl PttEvent {
    pub fn seq(&self) -> u64 {
        match self {
            Self::Started { seq, .. }
            | Self::HoldEngaged { seq, .. }
            | Self::Latched { seq, .. }
            | Self::LatchReleaseArmed { seq, .. }
            | Self::WatchdogSyntheticKeyUp { seq, .. }
            | Self::Ended { seq, .. }
            | Self::Cancelled { seq, .. }
            | Self::Warning { seq, .. }
            | Self::Error { seq, .. } => *seq,
        }
    }

    /// Returns the lightweight `(state, mode)` snapshot associated with this event so
    /// downstream subscribers (e.g. `bridge_ptt`) do not need to re-lock `PttRuntime::snapshot()`.
    pub fn state_and_mode(&self) -> (PttState, Option<PttSessionMode>) {
        match self {
            Self::Started { .. } => (PttState::Pressing, Some(PttSessionMode::Pending)),
            Self::HoldEngaged { .. } => (PttState::Holding, Some(PttSessionMode::Hold)),
            Self::Latched { .. } => (PttState::Latched, Some(PttSessionMode::TapToLatch)),
            Self::LatchReleaseArmed { .. } => {
                (PttState::LatchReleasing, Some(PttSessionMode::TapToLatch))
            }
            Self::WatchdogSyntheticKeyUp { .. } => (PttState::Idle, None),
            Self::Ended { mode, .. } => (PttState::Idle, Some(*mode)),
            Self::Cancelled { .. } => (PttState::Idle, None),
            Self::Warning { state, mode, .. } | Self::Error { state, mode, .. } => (*state, *mode),
        }
    }
}

#[derive(Debug, Clone)]
struct ActiveSession {
    id: u64,
    started_at: Duration,
    mode: PttSessionMode,
    /// Timestamp when the watchdog first observed the physical key released while expecting down.
    first_missing_up_at: Option<Duration>,
    /// Number of consecutive watchdog polls that observed physical key released.
    missing_up_polls: u32,
}

/// Pure dual-mode PTT state machine driven by injected `Clock` and `KeyStateProbe`.
pub struct PttStateMachine {
    config: PttConfig,
    clock: Arc<dyn Clock>,
    probe: Arc<dyn KeyStateProbe>,
    state: PttState,
    active: Option<ActiveSession>,
    next_seq: u64,
    next_session_id: u64,
    /// Suppresses repeated `keyDown` auto-repeats after a session ended/cancelled while key stayed held.
    awaiting_physical_release: bool,
}

impl PttStateMachine {
    pub fn new(
        config: PttConfig,
        clock: Arc<dyn Clock>,
        probe: Arc<dyn KeyStateProbe>,
    ) -> Self {
        Self {
            config,
            clock,
            probe,
            state: PttState::Idle,
            active: None,
            next_seq: 1,
            next_session_id: 1,
            awaiting_physical_release: false,
        }
    }

    pub fn config(&self) -> &PttConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: PttConfig) {
        self.config = config;
    }

    pub fn state(&self) -> PttState {
        self.state
    }

    pub fn active_session_id(&self) -> Option<u64> {
        self.active.as_ref().map(|s| s.id)
    }

    pub fn active_mode(&self) -> Option<PttSessionMode> {
        self.active.as_ref().map(|s| s.mode)
    }

    pub fn active_elapsed(&self) -> Option<Duration> {
        let active = self.active.as_ref()?;
        Some(self.clock.now().saturating_sub(active.started_at))
    }

    pub fn next_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        seq
    }

    pub fn now_ms(&self) -> u64 {
        duration_ms(self.clock.now())
    }

    /// Emit a runtime warning event using the state machine's monotonic sequence numbers.
    pub fn emit_warning(&mut self, code: impl Into<String>, message: impl Into<String>) -> PttEvent {
        let seq = self.next_seq();
        let timestamp_ms = self.now_ms();
        PttEvent::Warning {
            seq,
            timestamp_ms,
            state: self.state,
            mode: self.active_mode(),
            code: code.into(),
            message: message.into(),
        }
    }

    /// Emit a runtime error event using the state machine's monotonic sequence numbers.
    pub fn emit_error(&mut self, code: impl Into<String>, message: impl Into<String>) -> PttEvent {
        let seq = self.next_seq();
        let timestamp_ms = self.now_ms();
        PttEvent::Error {
            seq,
            timestamp_ms,
            state: self.state,
            mode: self.active_mode(),
            code: code.into(),
            message: message.into(),
        }
    }

    /// Handle a raw `keyDown` event from the platform hook/hotkey backend.
    pub fn on_key_down(&mut self) -> Vec<PttEvent> {
        if self.awaiting_physical_release {
            // Still receiving OS key-repeat after cancel/hard-timeout while key stayed held.
            return Vec::new();
        }

        let now = self.clock.now();
        match self.state {
            PttState::Idle => {
                let session_id = self.next_session_id;
                self.next_session_id = self.next_session_id.wrapping_add(1);
                self.active = Some(ActiveSession {
                    id: session_id,
                    started_at: now,
                    mode: PttSessionMode::Pending,
                    first_missing_up_at: None,
                    missing_up_polls: 0,
                });
                self.state = PttState::Pressing;
                let seq = self.next_seq();
                vec![PttEvent::Started {
                    seq,
                    session_id,
                    timestamp_ms: duration_ms(now),
                    binding_label: self.config.binding.label(),
                }]
            }
            // Debounce duplicate keyDown (OS key auto-repeat or duplicate global+local monitor delivery).
            PttState::Pressing | PttState::Holding | PttState::LatchReleasing => Vec::new(),
            PttState::Latched => {
                let Some(active) = self.active.as_mut() else {
                    self.state = PttState::Idle;
                    return Vec::new();
                };
                active.first_missing_up_at = None;
                active.missing_up_polls = 0;
                let session_id = active.id;
                self.state = PttState::LatchReleasing;
                let seq = self.next_seq();
                vec![PttEvent::LatchReleaseArmed {
                    seq,
                    session_id,
                    timestamp_ms: duration_ms(now),
                }]
            }
        }
    }

    /// Handle a raw `keyUp` event from the platform hook/hotkey backend.
    pub fn on_key_up(&mut self) -> Vec<PttEvent> {
        if self.awaiting_physical_release {
            self.awaiting_physical_release = false;
            return Vec::new();
        }

        let now = self.clock.now();
        match self.state {
            PttState::Idle | PttState::Latched => Vec::new(),
            PttState::Pressing => {
                let Some(active) = self.active.as_mut() else {
                    self.state = PttState::Idle;
                    return Vec::new();
                };
                let elapsed = now.saturating_sub(active.started_at);
                if elapsed < self.config.latch_threshold {
                    // Strictly < 250ms: enter Tap-to-Latch mode and keep listening.
                    active.mode = PttSessionMode::TapToLatch;
                    active.first_missing_up_at = None;
                    active.missing_up_polls = 0;
                    let session_id = active.id;
                    self.state = PttState::Latched;
                    let seq = self.next_seq();
                    vec![PttEvent::Latched {
                        seq,
                        session_id,
                        timestamp_ms: duration_ms(now),
                        tap_duration_ms: duration_ms(elapsed),
                    }]
                } else {
                    // >= 250ms (even if no tick fired between 250ms and keyUp): end as Hold.
                    let active = self.active.take().expect("active session present");
                    self.state = PttState::Idle;
                    let seq = self.next_seq();
                    vec![PttEvent::Ended {
                        seq,
                        session_id: active.id,
                        timestamp_ms: duration_ms(now),
                        mode: PttSessionMode::Hold,
                        reason: EndReason::HoldReleased,
                        duration_ms: duration_ms(elapsed),
                    }]
                }
            }
            PttState::Holding => {
                let Some(active) = self.active.take() else {
                    self.state = PttState::Idle;
                    return Vec::new();
                };
                let elapsed = now.saturating_sub(active.started_at);
                self.state = PttState::Idle;
                let seq = self.next_seq();
                vec![PttEvent::Ended {
                    seq,
                    session_id: active.id,
                    timestamp_ms: duration_ms(now),
                    mode: PttSessionMode::Hold,
                    reason: EndReason::HoldReleased,
                    duration_ms: duration_ms(elapsed),
                }]
            }
            PttState::LatchReleasing => {
                let Some(active) = self.active.take() else {
                    self.state = PttState::Idle;
                    return Vec::new();
                };
                let elapsed = now.saturating_sub(active.started_at);
                self.state = PttState::Idle;
                let seq = self.next_seq();
                vec![PttEvent::Ended {
                    seq,
                    session_id: active.id,
                    timestamp_ms: duration_ms(now),
                    mode: PttSessionMode::TapToLatch,
                    reason: EndReason::LatchReleased,
                    duration_ms: duration_ms(elapsed),
                }]
            }
        }
    }

    /// Silently transitions from `PttState::Idle` into `PttState::Latched` without emitting
    /// any `PttEvent` (used to resynchronize `PttRuntime` when Live hands-free resumes after
    /// an approval pause).
    ///
    /// Returns `false` without mutating state whenever the machine is not `Idle`, is still
    /// waiting for physical key release after a cancel/hard-timeout, or the physical key probe
    /// reports the binding is currently depressed.
    pub fn restore_latch_silent(&mut self) -> bool {
        if self.state != PttState::Idle || self.awaiting_physical_release {
            return false;
        }
        if self.probe.is_binding_pressed(&self.config.binding) == Some(true) {
            return false;
        }
        let now = self.clock.now();
        let session_id = self.next_session_id;
        self.next_session_id = self.next_session_id.wrapping_add(1);
        self.active = Some(ActiveSession {
            id: session_id,
            started_at: now,
            mode: PttSessionMode::TapToLatch,
            first_missing_up_at: None,
            missing_up_polls: 0,
        });
        self.state = PttState::Latched;
        true
    }

    /// Silently refreshes the `hard_timeout` anchor (`started_at = clock.now()`) while in
    /// `PttState::Latched` without emitting any `PttEvent`.
    ///
    /// Returns `false` with zero side effects in every other state (`Idle`, `Pressing`,
    /// `Holding`, `LatchReleasing`), preserving the 60s stuck-mic hard ceiling for Cascade
    /// and all physical key-down states while allowing active Live hands-free sessions
    /// (ongoing speech, playback, or active background tasks) to exceed 60s safely.
    pub fn refresh_latch_keepalive_silent(&mut self) -> bool {
        if self.state != PttState::Latched {
            return false;
        }
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        active.started_at = self.clock.now();
        true
    }

    /// Explicitly cancel an active session (e.g. `Esc` or programmatic cancel).
    pub fn cancel(&mut self, reason: CancelReason) -> Vec<PttEvent> {
        let Some(active) = self.active.take() else {
            self.state = PttState::Idle;
            return Vec::new();
        };
        let was_holding_key = self.state.expects_physical_key_down();
        let now = self.clock.now();
        let elapsed = now.saturating_sub(active.started_at);
        self.state = PttState::Idle;
        if was_holding_key {
            self.awaiting_physical_release = true;
        }
        let seq = self.next_seq();
        vec![PttEvent::Cancelled {
            seq,
            session_id: active.id,
            timestamp_ms: duration_ms(now),
            reason,
            duration_ms: duration_ms(elapsed),
        }]
    }

    /// Stop an active session safely (used when shutting down the PTT backend).
    pub fn stop(&mut self) -> Vec<PttEvent> {
        self.awaiting_physical_release = false;
        let Some(active) = self.active.take() else {
            self.state = PttState::Idle;
            return Vec::new();
        };
        let now = self.clock.now();
        let elapsed = now.saturating_sub(active.started_at);
        self.state = PttState::Idle;
        let seq = self.next_seq();
        vec![PttEvent::Ended {
            seq,
            session_id: active.id,
            timestamp_ms: duration_ms(now),
            mode: active.mode,
            reason: EndReason::Stopped,
            duration_ms: duration_ms(elapsed),
        }]
    }

    /// Periodic 50ms watchdog tick:
    /// 1. Clears `awaiting_physical_release` if physical key is now up.
    /// 2. Enforces 60s hard timeout across ALL active listening states.
    /// 3. Promotes `Pressing` -> `Holding` once `elapsed >= 250ms`.
    /// 4. Probes physical key state when expecting key-down; synthesizes lost `keyUp`
    ///    after `watchdog_confirm_polls` consecutive released readings (default 2 * 50ms = 100ms <= 180ms).
    pub fn tick(&mut self) -> Vec<PttEvent> {
        let now = self.clock.now();

        if self.awaiting_physical_release
            && self.probe.is_binding_pressed(&self.config.binding) == Some(false)
        {
            self.awaiting_physical_release = false;
        }

        if !self.state.is_listening() {
            return Vec::new();
        }

        let mut events = Vec::new();

        // 1. Absolute 60s hard timeout check (prevents stuck-mic in every state, including Latched).
        let (session_id, elapsed, mode) = match self.active.as_ref() {
            Some(active) => (
                active.id,
                now.saturating_sub(active.started_at),
                active.mode,
            ),
            None => {
                self.state = PttState::Idle;
                return events;
            }
        };

        if elapsed >= self.config.hard_timeout {
            let was_holding_key = self.state.expects_physical_key_down();
            self.active = None;
            self.state = PttState::Idle;
            if was_holding_key {
                self.awaiting_physical_release = true;
            }
            let seq = self.next_seq();
            events.push(PttEvent::Ended {
                seq,
                session_id,
                timestamp_ms: duration_ms(now),
                mode,
                reason: EndReason::HardTimeout,
                duration_ms: duration_ms(elapsed),
            });
            return events;
        }

        // 2. Transition Pressing -> Holding at unified 250ms boundary.
        if self.state == PttState::Pressing && elapsed >= self.config.latch_threshold {
            if let Some(active) = self.active.as_mut() {
                active.mode = PttSessionMode::Hold;
            }
            self.state = PttState::Holding;
            let seq = self.next_seq();
            events.push(PttEvent::HoldEngaged {
                seq,
                session_id,
                timestamp_ms: duration_ms(now),
                elapsed_ms: duration_ms(elapsed),
            });
        }

        // 3. 50ms physical key-state watchdog (only while physical key is expected to be down).
        if self.state.expects_physical_key_down() {
            match self.probe.is_binding_pressed(&self.config.binding) {
                Some(false) => {
                    let confirm_polls = self.config.watchdog_confirm_polls.max(1);
                    let trigger = if let Some(active) = self.active.as_mut() {
                        if active.first_missing_up_at.is_none() {
                            active.first_missing_up_at = Some(now);
                        }
                        active.missing_up_polls = active.missing_up_polls.saturating_add(1);
                        if active.missing_up_polls >= confirm_polls {
                            let detected_after = now
                                .saturating_sub(active.first_missing_up_at.unwrap_or(now))
                                .saturating_add(self.config.watchdog_interval);
                            Some((active.missing_up_polls, detected_after))
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    if let Some((missing_polls, detected_after)) = trigger {
                        // A lost keyUp (e.g. Secure Input / UIPI) must always end safely rather than
                        // entering Latched, preventing an unintended open microphone.
                        let active = self.active.take().expect("active session present");
                        let final_mode = match active.mode {
                            PttSessionMode::Pending => PttSessionMode::Hold,
                            other => other,
                        };
                        self.state = PttState::Idle;
                        let seq1 = self.next_seq();
                        events.push(PttEvent::WatchdogSyntheticKeyUp {
                            seq: seq1,
                            session_id: active.id,
                            timestamp_ms: duration_ms(now),
                            missing_polls,
                            detected_after_ms: duration_ms(detected_after),
                        });
                        let seq2 = self.next_seq();
                        events.push(PttEvent::Ended {
                            seq: seq2,
                            session_id: active.id,
                            timestamp_ms: duration_ms(now),
                            mode: final_mode,
                            reason: EndReason::WatchdogSyntheticKeyUp,
                            duration_ms: duration_ms(elapsed),
                        });
                    }
                }
                Some(true) => {
                    if let Some(active) = self.active.as_mut() {
                        active.first_missing_up_at = None;
                        active.missing_up_polls = 0;
                    }
                }
                None => {
                    // Probe unavailable: keep listening and rely on native keyUp + 60s hard timeout.
                }
            }
        }

        events
    }
}

fn duration_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}
