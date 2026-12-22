//! Native push-to-talk (PTT) exports registered into `furifuri-native`.
//!
//! Threading invariants:
//! - Background OS hook / watchdog threads (`furifuri-ptt`) NEVER touch `!Send` NSH `Callback`s.
//!   They only push `Send` `PttEventPayload` items into a lock-light `NotifyQueue` and wake the
//!   NSH engine task via `std::task::Waker`.
//! - All JS `Callback::post` calls happen strictly on the NSH engine thread inside a `spawn`ed
//!   delivery task.
//! - Starting, stopping, and reconfiguring native OS hooks execute through `run_on_main_thread`
//!   so macOS `NSEvent` monitors and Carbon `RegisterEventHotKey` always attach/detach on the
//!   AppKit/HIToolbox main run loop.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use furifuri_ptt::{
    CancelReason, ComboModifiers, KeyCode, PttBinding, PttError, PttEvent, PttRuntime,
    PttSnapshot, SingleModifier,
};
use nsh_core::prelude::{
    CallCx, Callback, JsError, JsObject, Registry, Spawned, Stop, module, run_on_main_thread,
    spawn,
};

use crate::agent_host;

pub(crate) fn register(registry: &mut Registry) {
    registry.module::<Ptt>();
}

fn shared_runtime() -> Arc<PttRuntime> {
    agent_host::shared_ptt()
}

/// Thread-safe async queue bridging `Send` events from OS hook/watchdog threads onto the
/// single-threaded NSH engine executor via `Waker`.
struct NotifyQueue<T> {
    inner: Mutex<QueueState<T>>,
}

struct QueueState<T> {
    items: VecDeque<T>,
    waker: Option<Waker>,
    closed: bool,
}

impl<T> NotifyQueue<T> {
    fn new() -> Self {
        Self {
            inner: Mutex::new(QueueState {
                items: VecDeque::new(),
                waker: None,
                closed: false,
            }),
        }
    }

    fn push(&self, item: T) {
        let waker = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return;
            }
            // Bound queue memory if UI is paused/hidden while events fire rapidly.
            if state.items.len() >= 256 {
                state.items.pop_front();
            }
            state.items.push_back(item);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn close(&self) {
        let waker = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn recv(self: &Arc<Self>) -> RecvFuture<T> {
        RecvFuture {
            queue: self.clone(),
        }
    }
}

struct RecvFuture<T> {
    queue: Arc<NotifyQueue<T>>,
}

impl<T> Future for RecvFuture<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(item) = state.items.pop_front() {
            return Poll::Ready(Some(item));
        }
        if state.closed {
            return Poll::Ready(None);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[derive(Default)]
struct EngineListeners {
    next_id: u64,
    callbacks: Vec<(u64, Callback<PttEventPayload>)>,
    queue: Option<Arc<NotifyQueue<PttEventPayload>>>,
    runtime: Option<Arc<PttRuntime>>,
    runtime_sub_id: Option<u64>,
    pump_task: Option<Spawned<()>>,
}

thread_local! {
    static ENGINE_LISTENERS: RefCell<EngineListeners> = RefCell::new(EngineListeners::default());
}

fn ensure_engine_pump_started(cx: CallCx<'_>) {
    let current_rt = shared_runtime();
    let (stale, queue_to_pump) = ENGINE_LISTENERS.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.queue.is_some()
            && state
                .runtime
                .as_ref()
                .is_some_and(|existing| Arc::ptr_eq(existing, &current_rt))
        {
            return (None, None);
        }

        let stale = (
            state.runtime.take(),
            state.runtime_sub_id.take(),
            state.queue.take(),
            state.pump_task.take(),
        );

        let queue = Arc::new(NotifyQueue::<PttEventPayload>::new());
        let queue_for_rt = queue.clone();
        let sub_id = current_rt.subscribe(Arc::new(move |event| {
            queue_for_rt.push(event_to_payload(&event));
        }));
        state.queue = Some(queue.clone());
        state.runtime = Some(Arc::clone(&current_rt));
        state.runtime_sub_id = Some(sub_id);
        (Some(stale), Some(queue))
    });

    if let Some((old_rt, old_sub_id, old_queue, old_task)) = stale {
        if let (Some(rt), Some(sub_id)) = (old_rt, old_sub_id) {
            rt.unsubscribe(sub_id);
        }
        if let Some(q) = old_queue {
            q.close();
        }
        if let Some(t) = old_task {
            t.cancel();
        }
    }

    if let Some(queue) = queue_to_pump {
        // `cx.start` finishes immediately after handing the long-lived listener loop to `spawn`,
        // keeping `Core::async_calls_pending()` false so headless `nsh test` stays idle.
        cx.start(async move {
            let queue_for_loop = queue.clone();
            let task = spawn(async move {
                while let Some(payload) = queue_for_loop.recv().await {
                    ENGINE_LISTENERS.with(|cell| {
                        let callbacks: Vec<Callback<PttEventPayload>> = cell
                            .borrow()
                            .callbacks
                            .iter()
                            .map(|(_, cb)| cb.clone())
                            .collect();
                        for cb in callbacks {
                            cb.post(payload.clone());
                        }
                    });
                }
            });
            ENGINE_LISTENERS.with(|cell| {
                let mut state = cell.borrow_mut();
                if state.callbacks.is_empty()
                    || !state.queue.as_ref().is_some_and(|q| Arc::ptr_eq(q, &queue))
                {
                    task.cancel();
                } else {
                    state.pump_task = Some(task);
                }
            });
        });
    }
}

fn remove_engine_listener(id: u64) {
    let cleanup = ENGINE_LISTENERS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.callbacks.retain(|(existing, _)| *existing != id);
        if state.callbacks.is_empty() {
            let rt = state.runtime.take();
            let sub_id = state.runtime_sub_id.take();
            let queue = state.queue.take();
            let task = state.pump_task.take();
            Some((rt, sub_id, queue, task))
        } else {
            None
        }
    });

    if let Some((rt, sub_id, queue, task)) = cleanup {
        if let (Some(rt), Some(sub_id)) = (rt, sub_id) {
            rt.unsubscribe(sub_id);
        }
        if let Some(queue) = queue {
            queue.close();
        }
        if let Some(task) = task {
            task.cancel();
        }
    }
}

/// Synchronizes thread-local PTT JS listeners with the currently active `PttRuntime`.
///
/// When `AgentHost` is replaced (e.g. via `configure_test_mock_runtime` or
/// `configure_test_voice_runtime`), immediately unsubscribes from the superseded
/// `PttRuntime` so the old runtime cannot leak, and—when active JS listeners exist—
/// re-subscribes the live `NotifyQueue` onto the new `PttRuntime` without needing a new `CallCx`.
#[cfg(debug_assertions)]
pub(crate) fn sync_engine_listeners_with_current_runtime() {
    let current_rt = shared_runtime();
    let old_sub = ENGINE_LISTENERS.with(|cell| {
        let mut state = cell.borrow_mut();
        let same_runtime = state
            .runtime
            .as_ref()
            .is_some_and(|existing| Arc::ptr_eq(existing, &current_rt));
        if same_runtime {
            return None;
        }
        let stale = (state.runtime.take(), state.runtime_sub_id.take());
        let has_live_listeners = !state.callbacks.is_empty() || state.queue.is_some();
        if has_live_listeners && let Some(queue) = state.queue.clone() {
            let queue_for_rt = Arc::clone(&queue);
            let new_sub_id = current_rt.subscribe(Arc::new(move |event| {
                queue_for_rt.push(event_to_payload(&event));
            }));
            state.runtime = Some(Arc::clone(&current_rt));
            state.runtime_sub_id = Some(new_sub_id);
        }
        Some(stale)
    });

    if let Some((Some(old_rt), Some(old_sub_id))) = old_sub {
        old_rt.unsubscribe(old_sub_id);
    }
}

/// Tears down any thread-local PTT JS event listeners during host shutdown or test reset.
pub(crate) fn teardown_engine_listeners() {
    let (rt, sub_id, queue, task) = ENGINE_LISTENERS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.callbacks.clear();
        (
            state.runtime.take(),
            state.runtime_sub_id.take(),
            state.queue.take(),
            state.pump_task.take(),
        )
    });
    if let (Some(rt), Some(sub_id)) = (rt, sub_id) {
        rt.unsubscribe(sub_id);
    }
    if let Some(queue) = queue {
        queue.close();
    }
    if let Some(task) = task {
        task.cancel();
    }
}

/// Binding configuration passed from TSX to `Ptt.configure(...)`.
#[derive(Debug, Clone, Default, JsObject)]
pub struct PttBindingInput {
    /// `"single_modifier"` or `"combo"`.
    pub kind: String,
    /// Modifier identifier for `"single_modifier"`, e.g. `"right_alt_option"`, `"right_control"`.
    pub modifier: Option<String>,
    /// Modifier list for `"combo"`, e.g. `["ctrl", "shift"]`.
    pub modifiers: Option<Vec<String>>,
    /// Primary key name for `"combo"`, e.g. `"Space"`, `"KeyV"`, `"F9"`.
    pub key: Option<String>,
}

/// Current PTT runtime status and platform diagnostics exposed to TSX.
#[derive(Debug, Clone, Default, JsObject)]
pub struct PttStatusSnapshot {
    pub running: bool,
    pub state: String,
    pub mode: String,
    pub binding_kind: String,
    pub binding_label: String,
    pub backend: String,
    pub platform: String,
    pub latch_threshold_ms: u32,
    pub watchdog_interval_ms: u32,
    pub hard_timeout_ms: u32,
    pub active_session_id: Option<u32>,
    pub conflict_error: Option<String>,
    pub last_error: Option<String>,
    pub accessibility_trusted: Option<bool>,
    pub input_monitoring_granted: Option<bool>,
    pub secure_input_enabled: Option<bool>,
    pub altgr_layout_detected: Option<bool>,
    pub alt_menu_suppression_count: u32,
    pub notes: Vec<String>,
}

/// Structured PTT event pushed to TSX subscribers on the NSH engine thread.
#[derive(Debug, Clone, Default, JsObject)]
pub struct PttEventPayload {
    pub seq: u32,
    pub kind: String,
    pub session_id: Option<u32>,
    pub state: String,
    pub mode: String,
    pub reason: Option<String>,
    pub code: Option<String>,
    pub message: Option<String>,
    pub duration_ms: Option<u32>,
    pub timestamp_ms: u32,
}

/// Cross-platform Push-to-Talk (PTT) native module.
#[module]
pub struct Ptt;

#[module]
impl Ptt {
    /// Returns the current PTT runtime status, binding, and platform diagnostics.
    pub fn get_status() -> PttStatusSnapshot {
        snapshot_to_js(&shared_runtime().snapshot())
    }

    /// Configures the active PTT key binding (`single_modifier` or `combo`).
    /// If the listener is currently running, restarts it on the platform main thread.
    pub async fn configure(binding: PttBindingInput) -> Result<PttStatusSnapshot, JsError> {
        let parsed = parse_binding(binding).map_err(ptt_err_to_js)?;
        let result = run_on_main_thread(move || shared_runtime().configure_binding(parsed))
            .await
            .map_err(|e| JsError::Error(format!("PTT main-thread dispatch failed: {e}")))?;
        result.map(|s| snapshot_to_js(&s)).map_err(ptt_err_to_js)
    }

    /// Synchronizes the persisted PTT binding into the runtime and, in real desktop hosts
    /// (`nsh dev` / `nsh run` / packaged builds), ensures global listening is started (or
    /// hot-reloaded on binding changes) on the platform main thread.
    ///
    /// When `auto_start` is `true` (default) and the persisted binding is invalid/corrupted,
    /// falls back to the default `RightAltOption` binding so desktop startup still enters a
    /// running state while surfacing the parse error via `last_error` in the returned snapshot.
    ///
    /// In headless test hosts (`cargo test`, `nsh test`, or mock runtimes), updates the
    /// configured binding without installing OS keyboard hooks so tests never hang or trigger
    /// OS permission prompts. Idempotent when already running with the same binding.
    pub async fn configure_and_start_desktop(
        binding: PttBindingInput,
        auto_start: Option<bool>,
    ) -> Result<PttStatusSnapshot, JsError> {
        let is_desktop = agent_host::is_desktop_host();
        let should_start = auto_start.unwrap_or(true);
        let runtime = shared_runtime();
        if is_desktop {
            let result = run_on_main_thread(move || {
                apply_binding_input_for_host(&runtime, binding, true, should_start)
            })
            .await
            .map_err(|e| JsError::Error(format!("PTT main-thread dispatch failed: {e}")))?;
            result.map(|s| snapshot_to_js(&s)).map_err(ptt_err_to_js)
        } else {
            apply_binding_input_for_host(&runtime, binding, false, should_start)
                .map(|s| snapshot_to_js(&s))
                .map_err(ptt_err_to_js)
        }
    }

    /// Starts global PTT listening and the 50ms stuck-mic watchdog.
    pub async fn start() -> Result<PttStatusSnapshot, JsError> {
        let result = run_on_main_thread(move || shared_runtime().start())
            .await
            .map_err(|e| JsError::Error(format!("PTT main-thread dispatch failed: {e}")))?;
        result.map(|s| snapshot_to_js(&s)).map_err(ptt_err_to_js)
    }

    /// Stops global PTT listening and safely terminates any active session.
    pub async fn stop() -> Result<PttStatusSnapshot, JsError> {
        let snapshot = run_on_main_thread(move || shared_runtime().stop())
            .await
            .map_err(|e| JsError::Error(format!("PTT main-thread dispatch failed: {e}")))?;
        Ok(snapshot_to_js(&snapshot))
    }

    /// Explicitly cancels an active PTT listening session (e.g. Escape / Cancel button).
    pub fn cancel() -> PttStatusSnapshot {
        snapshot_to_js(&shared_runtime().cancel(CancelReason::ExplicitCancel))
    }

    /// Injects a synthetic `keyDown` into the state machine (for dev diagnostics without hardware).
    pub fn simulate_key_down() -> PttStatusSnapshot {
        let _ = shared_runtime().simulate_key_down();
        snapshot_to_js(&shared_runtime().snapshot())
    }

    /// Injects a synthetic `keyUp` into the state machine (for dev diagnostics without hardware).
    pub fn simulate_key_up() -> PttStatusSnapshot {
        let _ = shared_runtime().simulate_key_up();
        snapshot_to_js(&shared_runtime().snapshot())
    }

    /// Subscribes to PTT state-machine and diagnostic events. Returns an unsubscribe function.
    pub fn on_event(
        #[args(event)] listener: Callback<PttEventPayload>,
        cx: CallCx<'_>,
    ) -> Stop {
        let id = ENGINE_LISTENERS.with(|cell| {
            let mut state = cell.borrow_mut();
            let id = state.next_id;
            state.next_id = id.wrapping_add(1);
            state.callbacks.push((id, listener));
            id
        });
        ensure_engine_pump_started(cx);
        Stop::new(move || remove_engine_listener(id))
    }
}

pub(crate) fn parse_ptt_key_setting(
    setting: &furifuri_core::PttKeySetting,
) -> Result<PttBinding, PttError> {
    parse_binding(PttBindingInput {
        kind: setting.kind.clone(),
        modifier: setting.modifier.clone(),
        modifiers: Some(setting.modifiers.clone()),
        key: setting.key.clone(),
    })
}

pub(crate) fn apply_binding_for_host(
    runtime: &PttRuntime,
    parsed: PttBinding,
    is_desktop_host: bool,
    auto_start: bool,
) -> Result<PttSnapshot, PttError> {
    parsed.validate()?;
    let current = runtime.snapshot();
    let binding_changed = current.binding != parsed;

    if !is_desktop_host {
        if binding_changed {
            return runtime.configure_binding(parsed);
        }
        return Ok(current);
    }

    if binding_changed {
        runtime.configure_binding(parsed)?;
    }
    if auto_start && !runtime.is_running() {
        return runtime.start();
    }
    Ok(runtime.snapshot())
}

pub(crate) fn apply_binding_input_for_host(
    runtime: &PttRuntime,
    input: PttBindingInput,
    is_desktop_host: bool,
    auto_start: bool,
) -> Result<PttSnapshot, PttError> {
    match parse_binding(input) {
        Ok(parsed) => apply_binding_for_host(runtime, parsed, is_desktop_host, auto_start),
        Err(parse_err) if auto_start => {
            let fallback = PttBinding::default_single_modifier();
            let mut snap = apply_binding_for_host(runtime, fallback, is_desktop_host, true)?;
            if snap.last_error.is_none() {
                snap.last_error = Some(parse_err.to_string());
            }
            Ok(snap)
        }
        Err(parse_err) => Err(parse_err),
    }
}

fn parse_binding(input: PttBindingInput) -> Result<PttBinding, PttError> {
    match input.kind.trim().to_ascii_lowercase().as_str() {
        "single_modifier" | "single" | "modifier" => {
            let modifier = match input.modifier.as_deref() {
                Some(id) if !id.trim().is_empty() => {
                    SingleModifier::from_id(id).ok_or_else(|| PttError::InvalidBinding {
                        detail: format!("unknown single modifier `{id}`"),
                    })?
                }
                _ => SingleModifier::RightAltOption,
            };
            Ok(PttBinding::SingleModifier(modifier))
        }
        "combo" | "hotkey" => {
            let mod_list = input.modifiers.unwrap_or_default();
            let modifiers = ComboModifiers::from_strings(&mod_list)?;
            let key_str = match input.key.as_deref().map(str::trim) {
                Some(k) if !k.is_empty() => k,
                _ => "Space",
            };
            let key = KeyCode::parse(key_str).ok_or_else(|| PttError::InvalidBinding {
                detail: format!("unsupported combo key `{key_str}`"),
            })?;
            let binding = PttBinding::Combo { modifiers, key };
            binding.validate()?;
            Ok(binding)
        }
        other => Err(PttError::InvalidBinding {
            detail: format!("unknown binding kind `{other}` (expected `single_modifier` or `combo`)"),
        }),
    }
}

fn ptt_err_to_js(err: PttError) -> JsError {
    JsError::Error(err.to_string()).with_code(err.code())
}

fn snapshot_to_js(snap: &PttSnapshot) -> PttStatusSnapshot {
    PttStatusSnapshot {
        running: snap.running,
        state: snap.state.as_str().to_owned(),
        mode: snap
            .mode
            .map(|m| m.as_str().to_owned())
            .unwrap_or_else(|| "none".to_owned()),
        binding_kind: snap.binding.kind_str().to_owned(),
        binding_label: snap.binding_label.clone(),
        backend: snap.diagnostics.backend.to_owned(),
        platform: snap.diagnostics.platform.to_owned(),
        latch_threshold_ms: clamp_u32(snap.latch_threshold_ms),
        watchdog_interval_ms: clamp_u32(snap.watchdog_interval_ms),
        hard_timeout_ms: clamp_u32(snap.hard_timeout_ms),
        active_session_id: snap.active_session_id.map(clamp_u32),
        conflict_error: snap.conflict_error.clone(),
        last_error: snap.last_error.clone(),
        accessibility_trusted: snap.diagnostics.accessibility_trusted,
        input_monitoring_granted: snap.diagnostics.input_monitoring_granted,
        secure_input_enabled: snap.diagnostics.secure_input_enabled,
        altgr_layout_detected: snap.diagnostics.altgr_layout_detected,
        alt_menu_suppression_count: clamp_u32(snap.diagnostics.alt_menu_suppression_count),
        notes: snap.diagnostics.notes.clone(),
    }
}

fn event_to_payload(event: &PttEvent) -> PttEventPayload {
    let (ev_state, ev_mode) = event.state_and_mode();
    let state = ev_state.as_str().to_owned();
    let mode = ev_mode
        .map(|m| m.as_str().to_owned())
        .unwrap_or_else(|| "none".to_owned());

    match event {
        PttEvent::Started {
            seq,
            session_id,
            timestamp_ms,
            binding_label,
        } => PttEventPayload {
            seq: clamp_u32(*seq),
            kind: "started".to_owned(),
            session_id: Some(clamp_u32(*session_id)),
            state,
            mode,
            reason: None,
            code: None,
            message: Some(format!("Pressed {binding_label}")),
            duration_ms: None,
            timestamp_ms: clamp_u32(*timestamp_ms),
        },
        PttEvent::HoldEngaged {
            seq,
            session_id,
            timestamp_ms,
            elapsed_ms,
        } => PttEventPayload {
            seq: clamp_u32(*seq),
            kind: "hold_engaged".to_owned(),
            session_id: Some(clamp_u32(*session_id)),
            state,
            mode: "hold".to_owned(),
            reason: None,
            code: None,
            message: Some(format!("Hold threshold reached ({elapsed_ms}ms >= 250ms)")),
            duration_ms: Some(clamp_u32(*elapsed_ms)),
            timestamp_ms: clamp_u32(*timestamp_ms),
        },
        PttEvent::Latched {
            seq,
            session_id,
            timestamp_ms,
            tap_duration_ms,
        } => PttEventPayload {
            seq: clamp_u32(*seq),
            kind: "latched".to_owned(),
            session_id: Some(clamp_u32(*session_id)),
            state,
            mode: "tap_to_latch".to_owned(),
            reason: None,
            code: None,
            message: Some(format!("Tap-to-Latch engaged ({tap_duration_ms}ms < 250ms)")),
            duration_ms: Some(clamp_u32(*tap_duration_ms)),
            timestamp_ms: clamp_u32(*timestamp_ms),
        },
        PttEvent::LatchReleaseArmed {
            seq,
            session_id,
            timestamp_ms,
        } => PttEventPayload {
            seq: clamp_u32(*seq),
            kind: "latch_release_armed".to_owned(),
            session_id: Some(clamp_u32(*session_id)),
            state,
            mode: "tap_to_latch".to_owned(),
            reason: None,
            code: None,
            message: Some("Second press detected; release to finish".to_owned()),
            duration_ms: None,
            timestamp_ms: clamp_u32(*timestamp_ms),
        },
        PttEvent::WatchdogSyntheticKeyUp {
            seq,
            session_id,
            timestamp_ms,
            missing_polls,
            detected_after_ms,
        } => PttEventPayload {
            seq: clamp_u32(*seq),
            kind: "watchdog_synthetic_key_up".to_owned(),
            session_id: Some(clamp_u32(*session_id)),
            state,
            mode,
            reason: Some("watchdog_synthetic_key_up".to_owned()),
            code: None,
            message: Some(format!(
                "Watchdog synthesized lost keyUp after {missing_polls} polls ({detected_after_ms}ms)"
            )),
            duration_ms: Some(clamp_u32(*detected_after_ms)),
            timestamp_ms: clamp_u32(*timestamp_ms),
        },
        PttEvent::Ended {
            seq,
            session_id,
            timestamp_ms,
            mode,
            reason,
            duration_ms,
        } => PttEventPayload {
            seq: clamp_u32(*seq),
            kind: "ended".to_owned(),
            session_id: Some(clamp_u32(*session_id)),
            state,
            mode: mode.as_str().to_owned(),
            reason: Some(reason.as_str().to_owned()),
            code: None,
            message: Some(format!(
                "Ended ({}, {}ms)",
                reason.as_str(),
                duration_ms
            )),
            duration_ms: Some(clamp_u32(*duration_ms)),
            timestamp_ms: clamp_u32(*timestamp_ms),
        },
        PttEvent::Cancelled {
            seq,
            session_id,
            timestamp_ms,
            reason,
            duration_ms,
        } => PttEventPayload {
            seq: clamp_u32(*seq),
            kind: "cancelled".to_owned(),
            session_id: Some(clamp_u32(*session_id)),
            state,
            mode,
            reason: Some(reason.as_str().to_owned()),
            code: None,
            message: Some(format!(
                "Cancelled ({}, {}ms)",
                reason.as_str(),
                duration_ms
            )),
            duration_ms: Some(clamp_u32(*duration_ms)),
            timestamp_ms: clamp_u32(*timestamp_ms),
        },
        PttEvent::Warning {
            seq,
            timestamp_ms,
            code,
            message,
            ..
        } => PttEventPayload {
            seq: clamp_u32(*seq),
            kind: "warning".to_owned(),
            session_id: None,
            state,
            mode,
            reason: None,
            code: Some(code.clone()),
            message: Some(message.clone()),
            duration_ms: None,
            timestamp_ms: clamp_u32(*timestamp_ms),
        },
        PttEvent::Error {
            seq,
            timestamp_ms,
            code,
            message,
            ..
        } => PttEventPayload {
            seq: clamp_u32(*seq),
            kind: "error".to_owned(),
            session_id: None,
            state,
            mode,
            reason: None,
            code: Some(code.clone()),
            message: Some(message.clone()),
            duration_ms: None,
            timestamp_ms: clamp_u32(*timestamp_ms),
        },
    }
}

fn clamp_u32(v: u64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Wake, Waker};

    use super::*;

    struct CountWaker(AtomicUsize);
    impl Wake for CountWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn parse_binding_accepts_single_and_combo_and_rejects_invalid() {
        let single = parse_binding(PttBindingInput {
            kind: "single_modifier".to_owned(),
            modifier: Some("right_alt_option".to_owned()),
            ..Default::default()
        })
        .expect("single modifier parses");
        assert_eq!(single, PttBinding::SingleModifier(SingleModifier::RightAltOption));

        let combo = parse_binding(PttBindingInput {
            kind: "combo".to_owned(),
            modifiers: Some(vec!["ctrl".to_owned(), "shift".to_owned()]),
            key: Some("Space".to_owned()),
            ..Default::default()
        })
        .expect("combo parses");
        assert_eq!(combo, PttBinding::default_combo());

        let err = parse_binding(PttBindingInput {
            kind: "combo".to_owned(),
            modifiers: Some(vec![]),
            key: Some("Space".to_owned()),
            ..Default::default()
        })
        .expect_err("modifierless combo must fail");
        assert_eq!(err.code(), "PTT_INVALID_BINDING");
    }

    #[test]
    fn notify_queue_wakes_registered_waker_from_background_thread() {
        let queue = Arc::new(NotifyQueue::<u32>::new());
        let counter = Arc::new(CountWaker(AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);

        let mut fut = queue.recv();
        assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
        assert_eq!(counter.0.load(Ordering::Acquire), 0);

        let q_bg = queue.clone();
        std::thread::spawn(move || {
            q_bg.push(42);
        })
        .join()
        .unwrap();

        assert_eq!(counter.0.load(Ordering::Acquire), 1);
        assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Ready(Some(42))));

        queue.close();
        let mut fut2 = queue.recv();
        assert!(matches!(Pin::new(&mut fut2).poll(&mut cx), Poll::Ready(None)));
    }

    #[test]
    fn event_to_payload_uses_event_lightweight_state_without_runtime_snapshot() {
        let ev = PttEvent::Error {
            seq: 7,
            timestamp_ms: 123,
            state: furifuri_ptt::PttState::Idle,
            mode: None,
            code: "PTT_HOTKEY_CONFLICT".to_owned(),
            message: "conflict".to_owned(),
        };
        let payload = event_to_payload(&ev);
        assert_eq!(payload.seq, 7);
        assert_eq!(payload.kind, "error");
        assert_eq!(payload.state, "idle");
        assert_eq!(payload.mode, "none");
        assert_eq!(payload.code.as_deref(), Some("PTT_HOTKEY_CONFLICT"));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn r4_sync_engine_listeners_rebinds_across_host_swap_without_leaking_old_runtime() {
        let _lock = agent_host::test_bridge_lock();
        let pid = std::process::id();
        let dir1 = std::env::temp_dir().join(format!("furifuri-test-ptt-sync-a-{pid}"));
        let dir2 = std::env::temp_dir().join(format!("furifuri-test-ptt-sync-b-{pid}"));

        let cfg1 = serde_json::json!({
            "data_dir": dir1.to_string_lossy(),
            "steps": []
        });
        assert!(
            crate::bridge_agent::AgentBridge::configure_test_mock_runtime(cfg1.to_string())
                .unwrap()
        );

        let old_rt = shared_runtime();
        let queue = Arc::new(NotifyQueue::<PttEventPayload>::new());
        let queue_for_rt = Arc::clone(&queue);
        let old_sub_id = old_rt.subscribe(Arc::new(move |ev| {
            queue_for_rt.push(event_to_payload(&ev));
        }));
        ENGINE_LISTENERS.with(|cell| {
            let mut state = cell.borrow_mut();
            state.queue = Some(Arc::clone(&queue));
            state.runtime = Some(Arc::clone(&old_rt));
            state.runtime_sub_id = Some(old_sub_id);
        });

        // Swap the host cleanly via configure_test_mock_runtime -> must sync ENGINE_LISTENERS!
        let cfg2 = serde_json::json!({
            "data_dir": dir2.to_string_lossy(),
            "steps": []
        });
        assert!(
            crate::bridge_agent::AgentBridge::configure_test_mock_runtime(cfg2.to_string())
                .unwrap()
        );

        let new_rt = shared_runtime();
        assert!(
            !Arc::ptr_eq(&old_rt, &new_rt),
            "host replacement must install a fresh PttRuntime"
        );

        // Old PttRuntime must have been unsubscribed cleanly.
        let _ = old_rt.simulate_key_down();
        {
            let state = queue.inner.lock().unwrap();
            assert!(
                state.items.is_empty(),
                "superseded PttRuntime must not push events into synced listener queue"
            );
        }

        // New PttRuntime must deliver events directly into the existing NotifyQueue!
        let _ = Ptt::simulate_key_down();
        {
            let mut state = queue.inner.lock().unwrap();
            let first = state
                .items
                .pop_front()
                .expect("new PttRuntime must emit into synced listener queue");
            assert_eq!(first.kind, "started");
        }

        assert!(crate::bridge_agent::AgentBridge::reset_test_runtime());
        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn apply_binding_for_host_skips_os_hooks_in_headless_and_hot_reloads_in_desktop() {
        use std::sync::atomic::AtomicBool;
        use furifuri_ptt::{BackendFactory, BackendHandle, Clock, KeyStateProbe, PttConfig};

        struct StubClock;
        impl Clock for StubClock {
            fn now(&self) -> std::time::Duration {
                std::time::Duration::from_secs(1)
            }
        }

        struct StubProbe;
        impl KeyStateProbe for StubProbe {
            fn is_binding_pressed(&self, _binding: &PttBinding) -> Option<bool> {
                Some(false)
            }
        }

        struct CountingHandle {
            stops: Arc<AtomicUsize>,
        }
        impl BackendHandle for CountingHandle {
            fn backend_name(&self) -> &'static str {
                "test_counting_backend"
            }

            fn stop(self: Box<Self>) {
                self.stops.fetch_add(1, Ordering::AcqRel);
            }
        }

        let starts = Arc::new(AtomicUsize::new(0));
        let stops = Arc::new(AtomicUsize::new(0));
        let fail_next = Arc::new(AtomicBool::new(false));
        let starts_for_factory = Arc::clone(&starts);
        let stops_for_factory = Arc::clone(&stops);
        let fail_for_factory = Arc::clone(&fail_next);

        let factory: BackendFactory = Arc::new(move |binding, _cb| {
            starts_for_factory.fetch_add(1, Ordering::AcqRel);
            if fail_for_factory.swap(false, Ordering::AcqRel) {
                return Err(PttError::HotkeyConflict {
                    binding: binding.label(),
                    detail: "simulated hotkey conflict".to_owned(),
                });
            }
            Ok(Box::new(CountingHandle {
                stops: Arc::clone(&stops_for_factory),
            }))
        });

        let runtime = PttRuntime::with_dependencies(
            PttConfig::default(),
            Arc::new(StubClock),
            Arc::new(StubProbe),
            factory,
        );

        // 1. Headless mode: updates binding without starting backend or hanging.
        let rctrl = PttBinding::SingleModifier(SingleModifier::RightControl);
        let headless_snap = apply_binding_for_host(&runtime, rctrl.clone(), false, true).unwrap();
        assert!(!headless_snap.running);
        assert_eq!(headless_snap.binding, rctrl);
        assert_eq!(starts.load(Ordering::Acquire), 0);

        // 2. Desktop mode auto_start=true: starts backend once.
        let desktop_start = apply_binding_for_host(&runtime, rctrl.clone(), true, true).unwrap();
        assert!(desktop_start.running);
        assert_eq!(desktop_start.binding, rctrl);
        assert_eq!(starts.load(Ordering::Acquire), 1);
        assert_eq!(stops.load(Ordering::Acquire), 0);

        // 3. Desktop mode idempotent: identical binding while running does NOT restart backend.
        let idempotent = apply_binding_for_host(&runtime, rctrl.clone(), true, true).unwrap();
        assert!(idempotent.running);
        assert_eq!(starts.load(Ordering::Acquire), 1);
        assert_eq!(stops.load(Ordering::Acquire), 0);

        // 4. Desktop mode binding change: hot-reloads running backend cleanly.
        let combo = PttBinding::default_combo();
        let reloaded = apply_binding_for_host(&runtime, combo.clone(), true, true).unwrap();
        assert!(reloaded.running);
        assert_eq!(reloaded.binding, combo);
        assert_eq!(stops.load(Ordering::Acquire), 1);
        assert_eq!(starts.load(Ordering::Acquire), 2);

        // 5. Desktop mode conflict error surfaces cleanly and populates snapshot.conflict_error.
        let _ = runtime.stop();
        assert_eq!(stops.load(Ordering::Acquire), 2);
        fail_next.store(true, Ordering::Release);
        let err = apply_binding_for_host(&runtime, combo, true, true)
            .expect_err("simulated conflict must propagate");
        assert_eq!(err.code(), "PTT_HOTKEY_CONFLICT");
        let after_err = runtime.snapshot();
        assert!(!after_err.running);
        assert!(
            after_err
                .conflict_error
                .as_deref()
                .is_some_and(|s| s.contains("simulated hotkey conflict"))
        );

        // 6. [R1] Blank combo key normalizes to Space in parse_binding.
        for blank in [Some(String::new()), Some("   ".to_owned()), None] {
            let normalized = parse_binding(PttBindingInput {
                kind: "combo".to_owned(),
                modifiers: Some(vec!["ctrl".to_owned(), "shift".to_owned()]),
                key: blank,
                ..Default::default()
            })
            .expect("blank combo key must normalize to Space");
            assert_eq!(normalized, PttBinding::default_combo());
        }

        // 7. [R1] Corrupted persisted binding with auto_start=true falls back to RightAltOption,
        // starts the desktop listener cleanly, and surfaces the parse error in snapshot.last_error.
        let corrupted = PttBindingInput {
            kind: "combo".to_owned(),
            modifiers: Some(vec!["ctrl".to_owned()]),
            key: Some("Enter".to_owned()),
            ..Default::default()
        };
        let fallback_snap =
            apply_binding_input_for_host(&runtime, corrupted.clone(), true, true).unwrap();
        assert!(fallback_snap.running);
        assert_eq!(
            fallback_snap.binding,
            PttBinding::SingleModifier(SingleModifier::RightAltOption)
        );
        assert!(
            fallback_snap
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("unsupported combo key `Enter`"))
        );

        // When auto_start=false, corrupted binding still returns an error without silent fallback.
        let non_auto_err = apply_binding_input_for_host(&runtime, corrupted, true, false)
            .expect_err("auto_start=false must reject invalid binding");
        assert_eq!(non_auto_err.code(), "PTT_INVALID_BINDING");
    }

    #[cfg(debug_assertions)]
    #[test]
    fn agent_host_headless_ptt_binding_sync_updates_runtime_without_starting_os_hook() {
        let _lock = agent_host::test_bridge_lock();
        let dir = std::env::temp_dir().join(format!("furifuri-test-ptt-sync-cfg-{}", std::process::id()));

        let cfg = serde_json::json!({
            "data_dir": dir.to_string_lossy(),
            "steps": []
        });
        assert!(
            crate::bridge_agent::AgentBridge::configure_test_mock_runtime(cfg.to_string())
                .unwrap()
        );
        assert!(!agent_host::is_desktop_host());

        let rt = shared_runtime();
        let snap1 = apply_binding_for_host(
            &rt,
            PttBinding::SingleModifier(SingleModifier::RightControl),
            agent_host::is_desktop_host(),
            true,
        )
        .unwrap();
        assert!(!snap1.running);
        assert_eq!(
            snap1.binding,
            PttBinding::SingleModifier(SingleModifier::RightControl)
        );

        let snap2 = apply_binding_for_host(
            &rt,
            PttBinding::default_combo(),
            agent_host::is_desktop_host(),
            true,
        )
        .unwrap();
        assert!(!snap2.running);
        assert_eq!(snap2.binding, PttBinding::default_combo());

        assert!(crate::bridge_agent::AgentBridge::reset_test_runtime());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
