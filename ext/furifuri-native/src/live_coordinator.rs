//! Independent full-duplex Gemini Live coordinator (`M5-PR1`).
//!
//! Keeps all Live session orchestration, Hold / Tap-to-Latch hands-free state transitions,
//! non-blocking WebSocket handshake with 5s audio pre-buffering, barge-in turn-boundary
//! synchronization, local Rust VAD framing, AEC3 keepalive & 70ms jitter buffer scoping,
//! idle sleep (`45s`), `GoAway` / `SessionResumption` reconnects with backoff, lossless
//! race-free Cascade fallback, and per-turn SQLite persistence strictly isolated from
//! `agent_host.rs`.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use furifuri_agent::{
    AgentError, AgentRuntime, LiveTurnPersistRequest,
    build_effective_system_instruction_with_persona_and_memories,
};
use furifuri_audio::{AudioEngine, CaptureConfig, DEFAULT_PLAYOUT_JITTER_MS, PlaybackTag};
use furifuri_core::{
    AgentEvent, AppSettings, InputAxis, InputProvenance, InterruptReason, LiveSessionEvent,
    LiveSessionState, LiveUsageMetadata, MemoryStore, OutputSafetyMode, SecretKey, SecretStore,
    SegmentKind, SettingsStore, SpeechAxis, SpeechMode, SpeechSegment, StorageError, UsageStats,
    VoiceTransportMode,
};
use furifuri_voice::gemini_live::{
    GeminiLiveClient, GeminiLiveConfig, LIVE_BARGE_IN_DRAIN_FAILSAFE, LIVE_SHUTDOWN_HARD_BUDGET,
};
use tokio::sync::{mpsc as tokio_mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::live_task_bus::{
    LIVE_DELEGATION_SYSTEM_GUIDANCE, LiveTaskBus, LiveToolDispatchContext,
};
use crate::voice_adapters::collect_host_secrets;

/// Batch target for 16 kHz uplink frames (~40ms = 640 samples) before sending a WS audio frame.
const LIVE_UPLINK_BATCH_SAMPLES: usize = 640;

/// Maximum pre-buffered 16 kHz samples retained while awaiting Live `connect()` (5s @ 16kHz).
const LIVE_MAX_PREBUFFER_SAMPLES: usize = 16_000 * 5;

/// Default local VAD silence hangover in Hands-Free mode before emitting `activityEnd`.
const DEFAULT_HANDS_FREE_VAD_HANGOVER: Duration = Duration::from_millis(800);

/// Default cleaned-frame RMS threshold for Hands-Free speech onset & local barge-in.
const DEFAULT_HANDS_FREE_RMS_THRESHOLD: f32 = 0.035;

/// Minimum RMS threshold (with non-zero PCM) for a Hold frame to count as real speech
/// rather than pure digital silence (`rms == 0.0` / all-zero PCM).
const LIVE_HOLD_MIN_SPEECH_RMS: f32 = 0.005;

/// Minimum effective speech duration in Hands-Free mode (`30ms @ 16kHz = 480 samples`,
/// equivalent to `>= 3` consecutive 10ms frames) to filter single-frame transient clicks.
const LIVE_HANDS_FREE_MIN_SPEECH_SAMPLES: usize = 480;

/// Bounded reconnect backoff delays on `GoAway` / transient disconnect before Cascade fallback.
const LIVE_RECONNECT_BACKOFFS_MS: [u64; 2] = [150, 400];

/// Bounded failsafe ceiling for waiting on the speaker playback ring to drain after
/// `TurnComplete` so a hung audio driver can never strand L1 in `Speaking` forever.
const DEFAULT_PLAYBACK_DRAIN_FAILSAFE: Duration = Duration::from_secs(30);

/// Bounded timeout for waiting on physical PTT release before giving up deferred
/// hands-free restoration after an approval clears.
const HANDS_FREE_RESUME_PTT_RELEASE_TIMEOUT: Duration = Duration::from_secs(2);

/// Periodic silent keepalive interval for refreshing `PttRuntime::Latched` while Live
/// hands-free is actively conversing, playing back, or tracking an active background task
/// so sessions lasting `> 60s` are not prematurely dropped by the stuck-mic watchdog.
const HANDS_FREE_PTT_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);

const MODE_IDLE: u8 = 0;
const MODE_HOLD: u8 = 1;
const MODE_HANDS_FREE: u8 = 2;

static LIVE_SEG_NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
struct LiveAudioFrame {
    pcm_i16: Vec<i16>,
    vad_active: bool,
    rms: f32,
}

#[derive(Debug)]
enum LiveCommand {
    PttStarted,
    PttHoldEngaged,
    PttLatched,
    PttEnded { was_latch: bool },
    PttCancelled,
    ApprovalPause,
    ApprovalResume,
    TryResumeHandsFreeAfterApproval,
    StopSpeech,
    InterruptTurn,
    EmergencyStop { seq: u64 },
    ResetForConversationSwitch { seq: u64, discard_active_turn: bool },
    SettingsUpdated(Box<AppSettings>),
}

/// Lossless handoff payload passed to `AgentHost` when Live falls back to Cascade so
/// pre-buffered speech is never dropped and capture ownership transfers without races.
#[derive(Debug, Clone)]
pub(crate) struct LiveFallbackHandoff {
    #[allow(dead_code)]
    pub(crate) reason: String,
    /// Pre-buffered 16 kHz mono PCM captured before/during the failed Live handshake.
    pub(crate) buffered_pcm_16k: Vec<i16>,
    /// `true` when the user already released a Hold utterance before handshake failed.
    pub(crate) utterance_ended: bool,
    /// `true` when the user is still holding PTT and the mic remains open for Cascade.
    pub(crate) still_capturing: bool,
}

/// Callback dependencies injected by `AgentHost` (or offline test harnesses) into [`LiveCoordinator`].
pub(crate) struct LiveCoordinatorDeps {
    pub(crate) runtime: AgentRuntime,
    pub(crate) task_bus: LiveTaskBus,
    pub(crate) audio: Arc<AudioEngine>,
    /// Shared lifecycle mutex serializing `AudioEngine::start_capture` / `stop_capture`
    /// transitions inside `spawn_blocking` between `LiveCoordinator` and Cascade `VoiceActor`
    /// so post-approval hands-free restoration can never TOCTOU-race into a dead mic.
    pub(crate) capture_lifecycle_lock: Arc<Mutex<()>>,
    pub(crate) settings: Arc<dyn SettingsStore>,
    pub(crate) secrets: Arc<dyn SecretStore>,
    pub(crate) memory_store: Option<Arc<dyn MemoryStore>>,
    pub(crate) voice_mock_mode: Arc<AtomicBool>,
    /// Resolves the active conversation ID for persisting Live turns and projecting UI events.
    pub(crate) active_conversation_id: Arc<dyn Fn() -> String + Send + Sync>,
    /// Resets `PttRuntime` out of `Latched`/`Active` whenever Live exits hands-free without a
    /// physical second key press (18s silence, Esc/StopSpeech, interruptTurn, fallback, mode switch).
    pub(crate) on_reset_ptt: Arc<dyn Fn() + Send + Sync>,
    /// Silently restores `PttRuntime` from `Idle` -> `Latched` (emitting zero `PttEvent`s) when
    /// seamlessly resuming hands-free after an approval pause. Returns `false` if the physical
    /// PTT key is still depressed or `PttRuntime` is not `Idle`.
    pub(crate) on_restore_ptt_latch: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Silently refreshes `PttRuntime`'s `60s` hard-timeout anchor while `PttState::Latched`
    /// during active hands-free speech, playback, or active background tasks.
    pub(crate) on_refresh_ptt_latch_keepalive: Arc<dyn Fn() + Send + Sync>,
    /// Invoked when Live encounters a non-recoverable error and hands off cleanly to Cascade.
    pub(crate) on_fallback: Arc<dyn Fn(LiveFallbackHandoff) + Send + Sync>,
    /// Emits a concise diagnostic/user notice (level code, message).
    pub(crate) on_notice: Arc<dyn Fn(String, String) + Send + Sync>,
}

/// Thread-safe handle driving the independent Gemini Live full-duplex actor task.
pub(crate) struct LiveCoordinator {
    state: Arc<Mutex<LiveSessionState>>,
    fallback_active: Arc<AtomicBool>,
    capturing_live: Arc<AtomicBool>,
    approval_paused: Arc<AtomicBool>,
    /// Monotonic sequence incremented synchronously on `on_emergency_stop()` so no stale
    /// queued `ApprovalPause`/`ApprovalResume`/`LiveSessionEvent` can flip `Disconnected`
    /// back to `Ready` before `LiveCommand::EmergencyStop` drains the actor.
    emergency_stop_seq: Arc<AtomicU64>,
    /// Lock-free atomic gate shared with `CaptureFrameSink`: while `true`, zero 16kHz PCM
    /// frames may be forwarded to `LiveCoordinator` or `GeminiLiveClient`.
    live_uplink_blocked_for_approval: Arc<AtomicBool>,
    active_mode: Arc<AtomicU8>,
    task_bus: LiveTaskBus,
    runtime: AgentRuntime,
    active_conversation_id: Arc<dyn Fn() -> String + Send + Sync>,
    on_reset_ptt: Arc<dyn Fn() + Send + Sync>,
    resumption_handle: Arc<Mutex<Option<String>>>,
    #[cfg(test)]
    endpoint_override: Arc<Mutex<Option<String>>>,
    #[cfg(test)]
    idle_sleep_override: Arc<Mutex<Option<Duration>>>,
    #[cfg(test)]
    hands_free_silence_override: Arc<Mutex<Option<Duration>>>,
    #[cfg(test)]
    vad_hangover_override: Arc<Mutex<Option<Duration>>>,
    #[cfg(test)]
    playback_drain_failsafe_override: Arc<Mutex<Option<Duration>>>,
    #[cfg(test)]
    hands_free_resume_timeout_override: Arc<Mutex<Option<Duration>>>,
    audio: Arc<AudioEngine>,
    cmd_tx: tokio_mpsc::UnboundedSender<LiveCommand>,
    audio_tx: tokio_mpsc::Sender<LiveAudioFrame>,
    shutdown_token: CancellationToken,
    actor_handle: Mutex<Option<JoinHandle<()>>>,
}

impl LiveCoordinator {
    /// Spawns the independent Live coordinator actor on `rt_handle`.
    /// Does NOT open any WebSocket, microphone, or audio output stream on startup.
    pub(crate) fn spawn(
        rt_handle: &tokio::runtime::Handle,
        deps: LiveCoordinatorDeps,
        parent_shutdown: CancellationToken,
    ) -> Self {
        let state = Arc::new(Mutex::new(LiveSessionState::Disconnected));
        let fallback_active = Arc::new(AtomicBool::new(false));
        let capturing_live = Arc::new(AtomicBool::new(false));
        let approval_paused = Arc::new(AtomicBool::new(false));
        let emergency_stop_seq = Arc::new(AtomicU64::new(0));
        let live_uplink_blocked_for_approval = Arc::new(AtomicBool::new(false));
        let active_mode = Arc::new(AtomicU8::new(MODE_IDLE));
        let resumption_handle = Arc::new(Mutex::new(None));
        let endpoint_override = Arc::new(Mutex::new(None));
        let idle_sleep_override = Arc::new(Mutex::new(None));
        let hands_free_silence_override = Arc::new(Mutex::new(None));
        let vad_hangover_override = Arc::new(Mutex::new(None));
        let playback_drain_failsafe_override = Arc::new(Mutex::new(None));
        let hands_free_resume_timeout_override = Arc::new(Mutex::new(None));
        let shutdown_token = parent_shutdown.child_token();

        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
        let (audio_tx, audio_rx) = tokio_mpsc::channel(256);

        let audio = Arc::clone(&deps.audio);
        let task_bus = deps.task_bus.clone();
        let runtime = deps.runtime.clone();
        let active_conversation_id = Arc::clone(&deps.active_conversation_id);
        let on_reset_ptt = Arc::clone(&deps.on_reset_ptt);
        let actor_ctx = LiveActorCtx {
            deps,
            state: Arc::clone(&state),
            fallback_active: Arc::clone(&fallback_active),
            capturing_live: Arc::clone(&capturing_live),
            approval_paused: Arc::clone(&approval_paused),
            emergency_stop_seq: Arc::clone(&emergency_stop_seq),
            live_uplink_blocked_for_approval: Arc::clone(&live_uplink_blocked_for_approval),
            active_mode: Arc::clone(&active_mode),
            resumption_handle: Arc::clone(&resumption_handle),
            endpoint_override: Arc::clone(&endpoint_override),
            idle_sleep_override: Arc::clone(&idle_sleep_override),
            hands_free_silence_override: Arc::clone(&hands_free_silence_override),
            vad_hangover_override: Arc::clone(&vad_hangover_override),
            playback_drain_failsafe_override: Arc::clone(&playback_drain_failsafe_override),
            hands_free_resume_timeout_override: Arc::clone(&hands_free_resume_timeout_override),
            shutdown: shutdown_token.clone(),
        };

        let handle = rt_handle.spawn(run_live_actor(actor_ctx, cmd_rx, audio_rx));

        Self {
            state,
            fallback_active,
            capturing_live,
            approval_paused,
            emergency_stop_seq,
            live_uplink_blocked_for_approval,
            active_mode,
            task_bus,
            runtime,
            active_conversation_id,
            on_reset_ptt,
            resumption_handle,
            #[cfg(test)]
            endpoint_override,
            #[cfg(test)]
            idle_sleep_override,
            #[cfg(test)]
            hands_free_silence_override,
            #[cfg(test)]
            vad_hangover_override,
            #[cfg(test)]
            playback_drain_failsafe_override,
            #[cfg(test)]
            hands_free_resume_timeout_override,
            audio,
            cmd_tx,
            audio_tx,
            shutdown_token,
            actor_handle: Mutex::new(Some(handle)),
        }
    }

    /// Returns the current [`LiveSessionState`] snapshot.
    pub(crate) fn state(&self) -> LiveSessionState {
        *self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Returns `true` when Live is actively capturing audio for uplink streaming.
    pub(crate) fn is_capturing_live(&self) -> bool {
        self.capturing_live.load(Ordering::Acquire)
    }

    /// Returns the shared lock-free `AtomicBool` checked inside `CaptureFrameSink` to
    /// physically block 16 kHz Live uplink while any approval is active.
    pub(crate) fn uplink_blocked_for_approval_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.live_uplink_blocked_for_approval)
    }

    /// Returns `true` while the full-duplex approval ironwall has paused Live I/O.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_approval_paused(&self) -> bool {
        self.approval_paused.load(Ordering::Acquire)
    }

    /// Returns `true` when Live is currently speaking or has active playback audio queued.
    pub(crate) fn is_speaking_or_playing(&self) -> bool {
        self.state() == LiveSessionState::Speaking || self.audio.is_playing()
    }

    /// Immediately engages the full-duplex approval ironwall:
    /// 1. Atomically blocks `CaptureFrameSink` 16 kHz uplink (`live_uplink_blocked_for_approval`);
    /// 2. Immediately clears speaker playback & advances `playback_epoch`;
    /// 3. Marks `approval_paused = true` on both `LiveCoordinator` and `LiveTaskBus`;
    /// 4. Notifies the Live actor to drop downlink/uplink, stop mic, and exit Tap-to-Latch.
    pub(crate) fn enter_approval_pause(&self) {
        self.live_uplink_blocked_for_approval
            .store(true, Ordering::Release);
        self.approval_paused.store(true, Ordering::Release);
        self.capturing_live.store(false, Ordering::Release);
        self.task_bus.set_approval_paused(true);
        let _ = self.audio.clear_playback();
        let _ = self.cmd_tx.send(LiveCommand::ApprovalPause);
    }

    /// Releases the approval ironwall once ALL pending/queued approvals are resolved/cancelled,
    /// seamlessly restoring hands-free full-duplex when approval interrupted an active hands-free
    /// session (otherwise returning to warm `Ready` standby) and flushing any deferred `WHEN_IDLE`
    /// background task completion reports.
    pub(crate) fn exit_approval_pause(&self) {
        self.approval_paused.store(false, Ordering::Release);
        self.live_uplink_blocked_for_approval
            .store(false, Ordering::Release);
        self.task_bus.set_approval_paused(false);
        let _ = self.cmd_tx.send(LiveCommand::ApprovalResume);
    }

    /// Notifies the Live actor after a Cascade-routed physical PTT press finishes releasing so
    /// any deferred post-approval hands-free restoration runs immediately without waiting for the
    /// 25ms timer tick.
    pub(crate) fn try_resume_hands_free_after_approval(&self) {
        let _ = self
            .cmd_tx
            .send(LiveCommand::TryResumeHandsFreeAfterApproval);
    }

    /// Returns `true` when Live has fallen back to Cascade due to a connection/auth failure.
    pub(crate) fn is_in_fallback(&self) -> bool {
        self.fallback_active.load(Ordering::Acquire)
    }

    /// Returns `true` when Live is currently in Hold or Hands-Free input mode or speaking.
    pub(crate) fn is_active_session(&self) -> bool {
        self.active_mode.load(Ordering::Acquire) != MODE_IDLE
            || matches!(
                self.state(),
                LiveSessionState::Connecting
                    | LiveSessionState::Listening
                    | LiveSessionState::Speaking
                    | LiveSessionState::Reconnecting
            )
    }

    /// Returns the currently stored `sessionResumption` handle, if any.
    #[cfg(test)]
    pub(crate) fn resumption_handle(&self) -> Option<String> {
        self.resumption_handle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Returns a handle to the coordinator's [`LiveTaskBus`] (used by tests).
    #[cfg(test)]
    pub(crate) fn task_bus(&self) -> LiveTaskBus {
        self.task_bus.clone()
    }

    /// Overrides the WebSocket endpoint URL (used by offline Mock Live WS tests).
    #[cfg(test)]
    pub(crate) fn set_endpoint_override(&self, url: Option<String>) {
        *self
            .endpoint_override
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = url;
    }

    /// Overrides idle sleep, hands-free silence, and VAD hangover durations for fast unit tests.
    #[cfg(test)]
    pub(crate) fn set_timing_overrides(
        &self,
        idle_sleep: Option<Duration>,
        hands_free_silence: Option<Duration>,
        vad_hangover: Option<Duration>,
    ) {
        *self
            .idle_sleep_override
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = idle_sleep;
        *self
            .hands_free_silence_override
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = hands_free_silence;
        *self
            .vad_hangover_override
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = vad_hangover;
    }

    /// Overrides the bounded playback-drain failsafe timeout for fast deterministic tests.
    #[cfg(test)]
    pub(crate) fn set_playback_drain_failsafe_override(&self, timeout: Option<Duration>) {
        *self
            .playback_drain_failsafe_override
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = timeout;
    }

    /// Overrides the deferred hands-free post-approval PTT-release timeout for fast tests.
    #[cfg(test)]
    pub(crate) fn set_hands_free_resume_timeout_override(&self, timeout: Option<Duration>) {
        *self
            .hands_free_resume_timeout_override
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = timeout;
    }

    /// Non-blocking 100Hz capture frame ingestion from `AudioEngine::set_capture_frame_sink`.
    pub(crate) fn push_capture_frame(&self, pcm_i16: &[i16], vad_active: bool, rms: f32) {
        if self
            .live_uplink_blocked_for_approval
            .load(Ordering::Acquire)
            || self.approval_paused.load(Ordering::Acquire)
            || !self.capturing_live.load(Ordering::Acquire)
        {
            return;
        }
        let _ = self.audio_tx.try_send(LiveAudioFrame {
            pcm_i16: pcm_i16.to_vec(),
            vad_active,
            rms,
        });
    }

    pub(crate) fn on_ptt_started(&self) {
        if !self.approval_paused.load(Ordering::Acquire)
            && !self.live_uplink_blocked_for_approval.load(Ordering::Acquire)
        {
            self.active_mode.store(MODE_HOLD, Ordering::Release);
        }
        let _ = self.cmd_tx.send(LiveCommand::PttStarted);
    }

    pub(crate) fn on_ptt_hold_engaged(&self) {
        let _ = self.cmd_tx.send(LiveCommand::PttHoldEngaged);
    }

    pub(crate) fn on_ptt_latched(&self) {
        let _ = self.cmd_tx.send(LiveCommand::PttLatched);
    }

    pub(crate) fn on_ptt_ended(&self, was_latch: bool) {
        let _ = self.cmd_tx.send(LiveCommand::PttEnded { was_latch });
    }

    pub(crate) fn on_ptt_cancelled(&self) {
        let _ = self.cmd_tx.send(LiveCommand::PttCancelled);
    }

    pub(crate) fn on_stop_speech(&self) {
        let _ = self.cmd_tx.send(LiveCommand::StopSpeech);
    }

    pub(crate) fn on_interrupt_turn(&self) {
        let _ = self.cmd_tx.send(LiveCommand::InterruptTurn);
    }

    pub(crate) fn on_emergency_stop(&self) {
        // Required-2: resolve active conversation_id BEFORE locking `self.state` (preserving
        // lock order `routing -> state -> conversation_seqs`), then atomically bump
        // `emergency_stop_seq`, write `Disconnected`, and emit `LiveSessionStateChanged` while
        // holding `self.state` so no concurrent `set_state` can emit a higher seq with stale state.
        let conv_id = (self.active_conversation_id)();
        let seq = transition_live_state_force_disconnect(
            &self.state,
            &self.emergency_stop_seq,
            &self.runtime,
            &conv_id,
        );
        self.capturing_live.store(false, Ordering::Release);
        self.active_mode.store(MODE_IDLE, Ordering::Release);
        self.approval_paused.store(false, Ordering::Release);
        self.live_uplink_blocked_for_approval
            .store(false, Ordering::Release);
        self.task_bus.set_approval_paused(false);
        self.audio.set_playout_jitter_ms(0);
        self.audio.set_playback_keepalive(false);
        let _ = self.audio.clear_playback();
        let _ = self.cmd_tx.send(LiveCommand::EmergencyStop { seq });
    }

    /// Synchronously isolates and tears down any active/warm Live session before switching,
    /// creating, or deleting the active conversation so zero old-conversation audio, captions,
    /// `resumption_handle`, or SQLite turn writes can leak into the new conversation.
    ///
    /// Preserves global `approval_paused` / `live_uplink_blocked_for_approval` flags owned by
    /// `AgentRuntime`'s approval gate so a foreign conversation's active pending approval never
    /// loses its full-duplex ironwall on conversation switch.
    pub(crate) fn on_conversation_reset(&self, discard_active_turn: bool) {
        let prev_conv_id = (self.active_conversation_id)();
        let (seq, was_connected) = transition_live_state_force_disconnect_checked(
            &self.state,
            &self.emergency_stop_seq,
            &self.runtime,
            &prev_conv_id,
        );
        let had_resumption = self
            .resumption_handle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .is_some();
        let was_capturing = self.capturing_live.swap(false, Ordering::AcqRel);
        let was_active_mode = self.active_mode.swap(MODE_IDLE, Ordering::AcqRel) != MODE_IDLE;
        self.task_bus.reset_live_session_taint();

        let live_was_active =
            was_connected || was_capturing || was_active_mode || had_resumption;
        if live_was_active {
            self.audio.set_playout_jitter_ms(0);
            self.audio.set_playback_keepalive(false);
            let _ = self.audio.clear_playback();
            if was_active_mode {
                (self.on_reset_ptt)();
            }
            if !prev_conv_id.is_empty() {
                self.runtime.update_input_axis(&prev_conv_id, InputAxis::Off);
                self.runtime
                    .update_speech_axis(&prev_conv_id, SpeechAxis::Silent);
                self.runtime
                    .emit_conversation_event(&prev_conv_id, |ev_seq| AgentEvent::SpeechStopped {
                        turn_id: String::new(),
                        seq: ev_seq,
                    });
            }
        }
        let _ = self.cmd_tx.send(LiveCommand::ResetForConversationSwitch {
            seq,
            discard_active_turn,
        });
    }

    pub(crate) fn on_settings_updated(&self, settings: AppSettings) {
        if settings.voice.voice_transport_mode == VoiceTransportMode::Live {
            self.fallback_active.store(false, Ordering::Release);
        }
        let _ = self
            .cmd_tx
            .send(LiveCommand::SettingsUpdated(Box::new(settings)));
    }

    /// Gracefully shuts down the Live session within `budget` (strictly capped at `<= 25ms`),
    /// releasing `set_playout_jitter_ms(0)` / `set_playback_keepalive(false)` and closing the WS.
    pub(crate) async fn shutdown(&self, budget: Duration) {
        let capped = budget.min(LIVE_SHUTDOWN_HARD_BUDGET);
        self.capturing_live.store(false, Ordering::Release);
        self.active_mode.store(MODE_IDLE, Ordering::Release);
        self.audio.set_playout_jitter_ms(0);
        self.audio.set_playback_keepalive(false);
        let _ = self.audio.clear_playback();
        self.shutdown_token.cancel();

        let handle = self
            .actor_handle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(mut handle) = handle
            && tokio::time::timeout(capped, &mut handle).await.is_err()
        {
            handle.abort();
        }
        let conv_id = (self.active_conversation_id)();
        let _ = transition_live_state_force_disconnect(
            &self.state,
            &self.emergency_stop_seq,
            &self.runtime,
            &conv_id,
        );
    }
}

/// Atomically bumps `emergency_stop_seq`, sets `LiveSessionState::Disconnected`, and emits
/// `AgentEvent::LiveSessionStateChanged` while holding `state` (with `conv_id` resolved
/// beforehand so lock order strictly stays `routing -> state -> conversation_seqs`).
fn transition_live_state_force_disconnect(
    state: &Mutex<LiveSessionState>,
    emergency_stop_seq: &AtomicU64,
    runtime: &AgentRuntime,
    conv_id: &str,
) -> u64 {
    transition_live_state_force_disconnect_checked(state, emergency_stop_seq, runtime, conv_id).0
}

fn transition_live_state_force_disconnect_checked(
    state: &Mutex<LiveSessionState>,
    emergency_stop_seq: &AtomicU64,
    runtime: &AgentRuntime,
    conv_id: &str,
) -> (u64, bool) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    let next_seq = emergency_stop_seq
        .fetch_add(1, Ordering::AcqRel)
        .saturating_add(1);
    let changed = *guard != LiveSessionState::Disconnected;
    *guard = LiveSessionState::Disconnected;
    if changed && !conv_id.is_empty() {
        runtime.emit_conversation_event(conv_id, |ev_seq| AgentEvent::LiveSessionStateChanged {
            turn_id: String::new(),
            seq: ev_seq,
            state: LiveSessionState::Disconnected,
        });
    }
    (next_seq, changed)
}

/// Atomically updates `state` and emits `AgentEvent::LiveSessionStateChanged` under the same
/// `state` mutex so event `seq` allocation order strictly matches state mutation order.
fn transition_live_state_guarded(
    state: &Mutex<LiveSessionState>,
    emergency_stop_seq: &AtomicU64,
    processed_estop_seq: u64,
    next: LiveSessionState,
    runtime: &AgentRuntime,
    conv_id: &str,
) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    if next != LiveSessionState::Disconnected
        && processed_estop_seq < emergency_stop_seq.load(Ordering::Acquire)
    {
        return;
    }
    if *guard == next {
        return;
    }
    *guard = next;
    if !conv_id.is_empty() {
        runtime.emit_conversation_event(conv_id, |ev_seq| AgentEvent::LiveSessionStateChanged {
            turn_id: String::new(),
            seq: ev_seq,
            state: next,
        });
    }
}

struct LiveActorCtx {
    deps: LiveCoordinatorDeps,
    state: Arc<Mutex<LiveSessionState>>,
    fallback_active: Arc<AtomicBool>,
    capturing_live: Arc<AtomicBool>,
    approval_paused: Arc<AtomicBool>,
    emergency_stop_seq: Arc<AtomicU64>,
    live_uplink_blocked_for_approval: Arc<AtomicBool>,
    active_mode: Arc<AtomicU8>,
    resumption_handle: Arc<Mutex<Option<String>>>,
    endpoint_override: Arc<Mutex<Option<String>>>,
    idle_sleep_override: Arc<Mutex<Option<Duration>>>,
    hands_free_silence_override: Arc<Mutex<Option<Duration>>>,
    vad_hangover_override: Arc<Mutex<Option<Duration>>>,
    playback_drain_failsafe_override: Arc<Mutex<Option<Duration>>>,
    hands_free_resume_timeout_override: Arc<Mutex<Option<Duration>>>,
    shutdown: CancellationToken,
}

impl LiveActorCtx {
    fn set_state(&self, processed_estop_seq: u64, next: LiveSessionState) {
        let conv_id = self.active_conv_id();
        transition_live_state_guarded(
            &self.state,
            &self.emergency_stop_seq,
            processed_estop_seq,
            next,
            &self.deps.runtime,
            &conv_id,
        );
    }

    fn confirm_disconnected_state(&self) {
        self.set_state(
            self.emergency_stop_seq.load(Ordering::Acquire),
            LiveSessionState::Disconnected,
        );
    }

    fn get_state(&self) -> LiveSessionState {
        *self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn load_settings(&self) -> AppSettings {
        self.deps.settings.load_settings().unwrap_or_default()
    }

    fn idle_sleep_duration(&self, settings: &AppSettings) -> Duration {
        if let Some(d) = *self
            .idle_sleep_override
            .lock()
            .unwrap_or_else(|p| p.into_inner())
        {
            return d;
        }
        Duration::from_secs(settings.voice.live_idle_sleep_secs)
    }

    fn hands_free_silence_duration(&self, settings: &AppSettings) -> Duration {
        if let Some(d) = *self
            .hands_free_silence_override
            .lock()
            .unwrap_or_else(|p| p.into_inner())
        {
            return d;
        }
        Duration::from_secs(settings.voice.live_hands_free_silence_secs)
    }

    fn vad_hangover_duration(&self) -> Duration {
        self.vad_hangover_override
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unwrap_or(DEFAULT_HANDS_FREE_VAD_HANGOVER)
    }

    fn playback_drain_failsafe_duration(&self) -> Duration {
        self.playback_drain_failsafe_override
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unwrap_or(DEFAULT_PLAYBACK_DRAIN_FAILSAFE)
    }

    fn hands_free_resume_timeout_duration(&self) -> Duration {
        self.hands_free_resume_timeout_override
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unwrap_or(HANDS_FREE_RESUME_PTT_RELEASE_TIMEOUT)
    }

    fn active_conv_id(&self) -> String {
        (self.deps.active_conversation_id)()
    }

    fn start_mic_if_live(&self, settings: &AppSettings) {
        if self.deps.voice_mock_mode.load(Ordering::Acquire) {
            return;
        }
        let cfg = CaptureConfig {
            device_id: settings.voice.input_device_id.clone(),
            ..CaptureConfig::default()
        };
        let audio = Arc::clone(&self.deps.audio);
        let lock = Arc::clone(&self.deps.capture_lifecycle_lock);
        let capturing_live = Arc::clone(&self.capturing_live);
        tokio::task::spawn_blocking(move || {
            let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            if capturing_live.load(Ordering::Acquire) && !audio.is_capturing() {
                let _ = audio.start_capture(cfg);
            }
        });
    }

    /// Awaits microphone capture startup under the shared capture lifecycle mutex so callers
    /// (such as post-approval hands-free restoration) serialize strictly against Cascade
    /// `stop_capture()` (zero TOCTOU dead-mic) and can gracefully roll back `PttRuntime` on
    /// hardware open failure.
    async fn ensure_mic_started(&self, settings: &AppSettings) -> Result<(), String> {
        if self.deps.voice_mock_mode.load(Ordering::Acquire) {
            return Ok(());
        }
        let cfg = CaptureConfig {
            device_id: settings.voice.input_device_id.clone(),
            ..CaptureConfig::default()
        };
        let audio = Arc::clone(&self.deps.audio);
        let lock = Arc::clone(&self.deps.capture_lifecycle_lock);
        let capturing_live = Arc::clone(&self.capturing_live);
        match tokio::task::spawn_blocking(move || {
            let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            if !capturing_live.load(Ordering::Acquire) {
                return Err("Live 采集已被取消".to_owned());
            }
            if audio.is_capturing() {
                return Ok(());
            }
            audio
                .start_capture(cfg)
                .map(|_| ())
                .map_err(|err| format!("麦克风启动失败：{err}"))
        })
        .await
        {
            Ok(res) => res,
            Err(err) => Err(format!("麦克风启动任务异常：{err}")),
        }
    }

    /// Stops microphone capture under the shared capture lifecycle mutex and awaits completion
    /// so subsequent Cascade fallback or post-approval restore never races against a detached
    /// `stop_capture()`.
    async fn stop_mic_awaited(&self) {
        self.capturing_live.store(false, Ordering::Release);
        if self.deps.voice_mock_mode.load(Ordering::Acquire) {
            return;
        }
        let audio = Arc::clone(&self.deps.audio);
        let lock = Arc::clone(&self.deps.capture_lifecycle_lock);
        let capturing_live = Arc::clone(&self.capturing_live);
        let _ = tokio::task::spawn_blocking(move || {
            let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            if !capturing_live.load(Ordering::Acquire) && audio.is_capturing() {
                let _ = audio.stop_capture();
            }
        })
        .await;
    }

    fn build_live_config(&self, settings: &AppSettings) -> Result<GeminiLiveConfig, String> {
        let api_key = self
            .deps
            .secrets
            .get_secret(SecretKey::GeminiApiKey)
            .ok()
            .flatten()
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| "Gemini API Key 未配置，已自动回退标准级联语音模式".to_owned())?;

        let extra_secrets_to_redact = collect_host_secrets(settings, self.deps.secrets.as_ref());

        let endpoint_override = self
            .endpoint_override
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let resumption_handle = self
            .resumption_handle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        let memories = if settings.persona.memory_enabled {
            self.deps
                .memory_store
                .as_ref()
                .and_then(|ms| ms.list_memories().ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let base_live_instruction = format!(
            "请使用简洁、自然的口语回答，适合全双工实时语音交流。\n\n{LIVE_DELEGATION_SYSTEM_GUIDANCE}"
        );
        let system_instruction = build_effective_system_instruction_with_persona_and_memories(
            Some(&base_live_instruction),
            &settings.persona,
            &memories,
            OutputSafetyMode::VoiceFirst,
            InputProvenance::UserVoice,
            None,
        );

        Ok(GeminiLiveConfig {
            api_base_url: settings
                .voice
                .effective_api_base_url(&settings.provider)
                .to_owned(),
            endpoint_url: endpoint_override,
            api_key,
            extra_secrets_to_redact,
            model: settings.voice.live_model.clone(),
            voice_name: Some(settings.voice.tts_voice.clone()),
            system_instruction,
            resumption_handle,
            tools: self.deps.task_bus.tool_declarations(),
            provider_config: settings.provider.clone(),
            connect_timeout: Duration::from_secs(8),
            setup_timeout: Duration::from_secs(8),
        })
    }
}

struct LiveTurnAccumulator {
    turn_id: String,
    conversation_id: String,
    provenance: InputProvenance,
    user_transcript: String,
    assistant_transcript: String,
    usage: Option<UsageStats>,
    segment_id: String,
}

impl LiveTurnAccumulator {
    fn new(conversation_id: String, provenance: InputProvenance) -> Self {
        let nonce = LIVE_SEG_NONCE.fetch_add(1, Ordering::Relaxed);
        Self {
            turn_id: format!("live-turn-{nonce}"),
            conversation_id,
            provenance,
            user_transcript: String::new(),
            assistant_transcript: String::new(),
            usage: None,
            segment_id: format!("live-seg-{nonce}"),
        }
    }

    fn has_content(&self) -> bool {
        !self.user_transcript.trim().is_empty() || !self.assistant_transcript.trim().is_empty()
    }
}

fn convert_live_usage(meta: LiveUsageMetadata) -> UsageStats {
    UsageStats {
        input_tokens: meta.prompt_token_count,
        output_tokens: meta.response_token_count,
        cached_input_tokens: meta.cached_content_token_count,
        reasoning_tokens: 0,
        total_tokens: meta.total_token_count,
    }
}

struct PendingConnect {
    rx: oneshot::Receiver<Result<GeminiLiveClient, String>>,
    cancel: CancellationToken,
}

struct ActorState {
    client: Option<GeminiLiveClient>,
    ws_session_gen: u64,
    pending_connect: Option<PendingConnect>,
    input_mode: u8,
    /// `true` once `PttHoldEngaged` (`>= 250ms`) confirms Hold mode (prevents blind
    /// `activityStart` during `< 250ms` silent Tap-to-Latch presses).
    hold_confirmed: bool,
    /// `true` when a Hold utterance finished (`PttEnded`) before an async `connect()` completed.
    pending_hold_ended: bool,
    /// `true` once real speech (VAD / RMS) has been observed in the current Hands-Free turn.
    hands_free_voice_detected: bool,
    /// Total effective speech samples (non-zero PCM above energy/VAD gate) observed in the
    /// current activity window (`M5-PR2a Required-1`).
    effective_speech_samples_in_activity: usize,
    /// Whether the current activity window was captured in Hands-Free mode.
    activity_is_hands_free: bool,
    activity_open: bool,
    /// `true` while the server is actively emitting model output (`AudioChunk` / `OutputTranscription`)
    /// for a response turn that has not yet ended with `turnComplete` or `interrupted`.
    server_turn_in_flight: bool,
    /// `true` after a local barge-in interrupted an in-flight server turn and we are waiting
    /// for the old turn's `interrupted: true` / `turnComplete: true` boundary to arrive.
    awaiting_old_turn_end: bool,
    /// `true` once new-turn uplink frames (`audio` / `activityEnd`) have been sent after local barge-in.
    new_turn_uplink_sent_after_barge_in: bool,
    /// Bounded failsafe deadline (`280ms` after `activityEnd`) to clear `awaiting_old_turn_end`
    /// even if the server skips both `interrupted: true` and `inputTranscription`.
    old_turn_drain_deadline: Option<Instant>,
    /// `true` while any pending approval has engaged the approval ironwall (all Live downlink
    /// `AudioChunk` / `OutputTranscription` / `InputTranscription` and uplink PCM are blocked).
    approval_paused: bool,
    /// `true` when `ApprovalPause` interrupted an active `MODE_HANDS_FREE` session, recording
    /// intent to seamlessly restore hands-free full-duplex once the approval ironwall clears.
    resume_hands_free_after_approval: bool,
    /// `true` when `ApprovalResume` deferred hands-free restoration because `on_restore_ptt_latch`
    /// returned `false` (physical PTT key still held down).
    pending_hands_free_resume_after_ptt_release: bool,
    /// Bounded failsafe deadline for `pending_hands_free_resume_after_ptt_release` (default `2s`).
    pending_hands_free_resume_deadline: Option<Instant>,
    processed_emergency_stop_seq: u64,
    turn_epoch: u64,
    uplink_pcm_buf: Vec<i16>,
    active_turn: Option<LiveTurnAccumulator>,
    idle_sleep_deadline: Option<Instant>,
    hands_free_silence_deadline: Option<Instant>,
    hands_free_last_voice_at: Option<Instant>,
    /// Last timestamp `on_refresh_ptt_latch_keepalive` was invoked in `MODE_HANDS_FREE`.
    last_ptt_keepalive_at: Option<Instant>,
    /// `true` after `TurnComplete` while the speaker playback ring still has queued samples.
    awaiting_playback_drain: bool,
    /// Bounded failsafe deadline ensuring L1 never hangs in `Speaking` if an output driver stalls.
    playback_drain_deadline: Option<Instant>,
}

impl ActorState {
    fn new(initial_epoch: u64) -> Self {
        Self {
            client: None,
            ws_session_gen: 0,
            pending_connect: None,
            input_mode: MODE_IDLE,
            hold_confirmed: false,
            pending_hold_ended: false,
            hands_free_voice_detected: false,
            effective_speech_samples_in_activity: 0,
            activity_is_hands_free: false,
            activity_open: false,
            server_turn_in_flight: false,
            awaiting_old_turn_end: false,
            new_turn_uplink_sent_after_barge_in: false,
            old_turn_drain_deadline: None,
            approval_paused: false,
            resume_hands_free_after_approval: false,
            pending_hands_free_resume_after_ptt_release: false,
            pending_hands_free_resume_deadline: None,
            processed_emergency_stop_seq: 0,
            turn_epoch: initial_epoch,
            uplink_pcm_buf: Vec::with_capacity(LIVE_UPLINK_BATCH_SAMPLES * 2),
            active_turn: None,
            idle_sleep_deadline: None,
            hands_free_silence_deadline: None,
            hands_free_last_voice_at: None,
            last_ptt_keepalive_at: None,
            awaiting_playback_drain: false,
            playback_drain_deadline: None,
        }
    }

    fn clear_playback_drain_wait(&mut self) {
        self.awaiting_playback_drain = false;
        self.playback_drain_deadline = None;
    }

    fn clear_hands_free_resume_intent(&mut self) {
        self.resume_hands_free_after_approval = false;
        self.pending_hands_free_resume_after_ptt_release = false;
        self.pending_hands_free_resume_deadline = None;
    }

    fn cancel_pending_connect(&mut self) {
        if let Some(pending) = self.pending_connect.take() {
            pending.cancel.cancel();
        }
    }

    fn has_pending_emergency_stop(&self, ctx: &LiveActorCtx) -> bool {
        self.processed_emergency_stop_seq < ctx.emergency_stop_seq.load(Ordering::Acquire)
    }
}

async fn run_live_actor(
    ctx: LiveActorCtx,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<LiveCommand>,
    mut audio_rx: tokio_mpsc::Receiver<LiveAudioFrame>,
) {
    let mut st = ActorState::new(ctx.deps.audio.playback_epoch());
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = ctx.shutdown.cancelled() => {
                st.clear_hands_free_resume_intent();
                st.cancel_pending_connect();
                ctx.deps.task_bus.detach_ws_session(Some(st.ws_session_gen));
                ctx.deps.task_bus.cancel_all_active_tasks("Live 会话关闭，后台任务已取消。");
                ctx.deps.task_bus.reset_live_session_taint();
                if let Some(mut client) = st.client.take() {
                    client.shutdown().await;
                }
                ctx.stop_mic_awaited().await;
                ctx.deps.audio.set_playout_jitter_ms(0);
                ctx.deps.audio.set_playback_keepalive(false);
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Disconnected);
                break;
            }
            Some(cmd) = cmd_rx.recv() => {
                // Drain any already-queued capture frames BEFORE handling release/latch commands
                // so speech captured right before key-up is never dropped by select ordering.
                if matches!(
                    cmd,
                    LiveCommand::PttEnded { .. } | LiveCommand::PttLatched
                ) {
                    drain_queued_audio_frames(&ctx, &mut st, &mut audio_rx).await;
                }
                handle_command(&ctx, &mut st, cmd).await;
            }
            Some(frame) = audio_rx.recv() => {
                handle_audio_frame(&ctx, &mut st, frame).await;
            }
            connect_res = poll_pending_connect(&mut st.pending_connect) => {
                handle_connect_result(&ctx, &mut st, connect_res).await;
            }
            Some(ev) = next_live_event(&mut st.client) => {
                handle_live_event(&ctx, &mut st, ev).await;
            }
            _ = tick.tick() => {
                handle_timers(&ctx, &mut st).await;
            }
        }
    }
}

async fn drain_queued_audio_frames(
    ctx: &LiveActorCtx,
    st: &mut ActorState,
    audio_rx: &mut tokio_mpsc::Receiver<LiveAudioFrame>,
) {
    while let Ok(frame) = audio_rx.try_recv() {
        handle_audio_frame(ctx, st, frame).await;
    }
}

async fn poll_pending_connect(
    slot: &mut Option<PendingConnect>,
) -> Result<GeminiLiveClient, String> {
    match slot.as_mut() {
        Some(pending) => {
            let res = (&mut pending.rx).await;
            *slot = None;
            match res {
                Ok(inner) => inner,
                Err(_) => Err("Live 连接任务被取消".to_owned()),
            }
        }
        None => std::future::pending().await,
    }
}

async fn next_live_event(client: &mut Option<GeminiLiveClient>) -> Option<LiveSessionEvent> {
    match client.as_mut() {
        Some(c) => c.next_event().await,
        None => std::future::pending().await,
    }
}

fn spawn_nonblocking_connect(
    ctx: &LiveActorCtx,
    st: &mut ActorState,
    settings: &AppSettings,
) -> Result<(), String> {
    if st.client.is_some() || st.pending_connect.is_some() {
        return Ok(());
    }
    let live_cfg = ctx.build_live_config(settings)?;
    ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Connecting);
    let cancel = ctx.shutdown.child_token();
    let connect_cancel = cancel.clone();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let res = GeminiLiveClient::connect(live_cfg, connect_cancel)
            .await
            .map_err(|err| format!("Live 通道连接失败（已自动回退标准级联）：{err}"));
        let _ = tx.send(res);
    });
    st.pending_connect = Some(PendingConnect { rx, cancel });
    Ok(())
}

async fn handle_connect_result(
    ctx: &LiveActorCtx,
    st: &mut ActorState,
    result: Result<GeminiLiveClient, String>,
) {
    if st.has_pending_emergency_stop(ctx) {
        if let Ok(mut client) = result {
            client.shutdown().await;
        }
        return;
    }
    match result {
        Ok(client) => {
            st.ws_session_gen = st.ws_session_gen.saturating_add(1);
            ctx.deps
                .task_bus
                .attach_ws_session(st.ws_session_gen, client.sender());
            st.client = Some(client);
            let settings = ctx.load_settings();

            if st.pending_hold_ended {
                // User spoke and released Hold while handshake was in progress: replay buffered
                // audio verbatim (activityStart -> PCM chunks -> activityEnd) with zero loss!
                st.pending_hold_ended = false;
                if !st.uplink_pcm_buf.is_empty() {
                    if let Some(c) = st.client.as_ref() {
                        if let Err(err) = c.send_activity_start().await {
                            trigger_fallback(ctx, st, format!("Live 发送开始语音失败：{err}"))
                                .await;
                            return;
                        }
                        st.activity_open = true;
                    }
                    flush_uplink_pcm(ctx, st).await;
                    send_activity_end_if_open(ctx, st).await;
                }
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
                st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(&settings));
            } else if st.input_mode == MODE_HOLD {
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Listening);
                if (st.hold_confirmed || st.hands_free_voice_detected) && !st.activity_open {
                    if let Some(c) = st.client.as_ref() {
                        if let Err(err) = c.send_activity_start().await {
                            trigger_fallback(ctx, st, format!("Live 发送开始语音失败：{err}"))
                                .await;
                            return;
                        }
                        st.activity_open = true;
                    }
                    flush_uplink_pcm(ctx, st).await;
                }
            } else if st.input_mode == MODE_HANDS_FREE {
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Listening);
                // Only send `activityStart` if real speech was detected during handshake!
                if st.hands_free_voice_detected && !st.activity_open {
                    if let Some(c) = st.client.as_ref() {
                        if let Err(err) = c.send_activity_start().await {
                            trigger_fallback(ctx, st, format!("Live 发送开始语音失败：{err}"))
                                .await;
                            return;
                        }
                        st.activity_open = true;
                    }
                    flush_uplink_pcm(ctx, st).await;
                }
            } else {
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
                st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(&settings));
            }
        }
        Err(reason) => {
            trigger_fallback(ctx, st, reason).await;
        }
    }
}

fn release_old_turn_barge_in_gate(st: &mut ActorState) {
    st.awaiting_old_turn_end = false;
    st.new_turn_uplink_sent_after_barge_in = false;
    st.old_turn_drain_deadline = None;
    if let Some(client) = st.client.as_ref() {
        client.clear_local_barge_in_gate();
    }
}

async fn send_activity_end_if_open(ctx: &LiveActorCtx, st: &mut ActorState) {
    if st.activity_open
        && let Some(client) = st.client.as_ref()
    {
        let _ = client.send_activity_end().await;
        st.activity_open = false;
        let speech_samples = st.effective_speech_samples_in_activity;
        let is_hf = st.activity_is_hands_free;
        st.effective_speech_samples_in_activity = 0;
        st.activity_is_hands_free = false;
        let had_effective_speech = if is_hf {
            speech_samples >= LIVE_HANDS_FREE_MIN_SPEECH_SAMPLES
        } else {
            speech_samples > 0
        };
        ctx.deps
            .task_bus
            .observe_user_activity_end(had_effective_speech);
        // NEVER blindly mark `server_turn_in_flight = true` before the server actually starts
        // emitting model output; a silent Hold release must not trigger false barge-in later.
        if st.awaiting_old_turn_end {
            st.new_turn_uplink_sent_after_barge_in = true;
            st.old_turn_drain_deadline = Some(Instant::now() + LIVE_BARGE_IN_DRAIN_FAILSAFE);
        }
    }
}

async fn handle_command(ctx: &LiveActorCtx, st: &mut ActorState, cmd: LiveCommand) {
    // If an emergency stop is pending in the queue ahead of older commands, skip stale
    // ApprovalPause/ApprovalResume/PTT commands so they cannot overwrite Disconnected state.
    if st.has_pending_emergency_stop(ctx)
        && !matches!(
            cmd,
            LiveCommand::EmergencyStop { .. }
                | LiveCommand::ResetForConversationSwitch { .. }
                | LiveCommand::SettingsUpdated(_)
        )
    {
        return;
    }
    match cmd {
        LiveCommand::ApprovalPause => {
            // Required-2 & M5-PR3 Required-3: symmetric idempotency guard against stale queued
            // ApprovalPause arriving after a rapid approval resolution already cleared
            // `approval_paused` — STILL clear any stale `awaiting_playback_drain` so a later
            // 25ms tick cannot mis-clear the next turn's speech!
            if !ctx.approval_paused.load(Ordering::Acquire) {
                if st.input_mode == MODE_HANDS_FREE {
                    // Rapid enter -> exit cleared `capturing_live` synchronously; normalize
                    // state + PttRuntime now so the queued `ApprovalResume` restores cleanly.
                    st.resume_hands_free_after_approval = true;
                    st.input_mode = MODE_IDLE;
                    ctx.active_mode.store(MODE_IDLE, Ordering::Release);
                    ctx.stop_mic_awaited().await;
                    if st.has_pending_emergency_stop(ctx) {
                        st.clear_hands_free_resume_intent();
                        return;
                    }
                    (ctx.deps.on_reset_ptt)();
                }
                if st.awaiting_playback_drain {
                    st.clear_playback_drain_wait();
                    if !st.server_turn_in_flight && !ctx.deps.audio.playback_cursor().is_playing {
                        let conv_id = ctx.active_conv_id();
                        if !conv_id.is_empty() {
                            ctx.deps
                                .runtime
                                .update_speech_axis(&conv_id, SpeechAxis::Silent);
                            ctx.deps.runtime.emit_conversation_event(&conv_id, |seq| {
                                AgentEvent::SpeechStopped {
                                    turn_id: String::new(),
                                    seq,
                                }
                            });
                        }
                        if st.client.is_some() && st.input_mode == MODE_IDLE {
                            let settings = ctx.load_settings();
                            ctx.set_state(
                                st.processed_emergency_stop_seq,
                                LiveSessionState::Ready,
                            );
                            st.idle_sleep_deadline =
                                Some(Instant::now() + ctx.idle_sleep_duration(&settings));
                        }
                    }
                }
                return;
            }
            st.approval_paused = true;
            st.clear_playback_drain_wait();
            st.uplink_pcm_buf.clear();
            st.pending_hold_ended = false;
            st.hands_free_voice_detected = false;
            st.effective_speech_samples_in_activity = 0;
            st.activity_is_hands_free = false;
            let was_activity_open = st.activity_open;
            st.activity_open = false;
            st.hands_free_silence_deadline = None;
            st.hands_free_last_voice_at = None;
            st.idle_sleep_deadline = None;
            let was_hands_free = st.input_mode == MODE_HANDS_FREE;
            let was_active_mode = st.input_mode != MODE_IDLE;
            if was_hands_free {
                st.resume_hands_free_after_approval = true;
            }
            st.pending_hands_free_resume_after_ptt_release = false;
            st.pending_hands_free_resume_deadline = None;
            st.input_mode = MODE_IDLE;
            ctx.active_mode.store(MODE_IDLE, Ordering::Release);
            ctx.stop_mic_awaited().await;
            if st.has_pending_emergency_stop(ctx) {
                st.clear_hands_free_resume_intent();
                return;
            }
            if was_active_mode {
                (ctx.deps.on_reset_ptt)();
            }
            // Required-4: If the user was mid-utterance (`activity_open == true`) when an
            // approval popped, close the server's manual activity frame cleanly WITHOUT
            // flushing buffered PCM and WITHOUT bumping `user_utterance_seq`.
            if was_activity_open
                && let Some(client) = st.client.as_ref()
            {
                let _ = client.send_activity_end().await;
                if st.has_pending_emergency_stop(ctx) {
                    return;
                }
            }
            // Required-4: Do NOT call `clear_playback()` a second time after `stop_mic_awaited().await`!
            // `enter_approval_pause()` already cleared Live playback synchronously before
            // `EarconKind::ApprovalPrompt` was enqueued, so a delayed second clear would wipe
            // out the deterministic approval chime.
            st.turn_epoch = ctx.deps.audio.playback_epoch();
            if st.server_turn_in_flight || ctx.get_state() == LiveSessionState::Speaking {
                if let Some(client) = st.client.as_ref() {
                    client.mark_local_barge_in();
                }
                st.server_turn_in_flight = false;
                st.awaiting_old_turn_end = true;
                st.new_turn_uplink_sent_after_barge_in = false;
                st.old_turn_drain_deadline = None;
            }
            persist_active_turn(ctx, st, true, Some(InterruptReason::UserCancel));
            let conv_id = ctx.active_conv_id();
            if !conv_id.is_empty() {
                if was_active_mode {
                    ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
                }
                ctx.deps
                    .runtime
                    .update_speech_axis(&conv_id, SpeechAxis::Silent);
                ctx.deps.runtime.emit_conversation_event(&conv_id, |seq| {
                    AgentEvent::SpeechStopped {
                        turn_id: String::new(),
                        seq,
                    }
                });
            }
            if st.client.is_some() {
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
            }
        }
        LiveCommand::ApprovalResume => {
            if ctx.approval_paused.load(Ordering::Acquire) {
                return;
            }
            st.approval_paused = false;
            let was_awaiting_drain = st.awaiting_playback_drain;
            st.clear_playback_drain_wait();
            release_old_turn_barge_in_gate(st);
            st.turn_epoch = ctx.deps.audio.playback_epoch();
            st.input_mode = MODE_IDLE;
            ctx.active_mode.store(MODE_IDLE, Ordering::Release);
            ctx.capturing_live.store(false, Ordering::Release);
            if was_awaiting_drain
                && !st.server_turn_in_flight
                && !ctx.deps.audio.playback_cursor().is_playing
            {
                let conv_id = ctx.active_conv_id();
                if !conv_id.is_empty() {
                    ctx.deps
                        .runtime
                        .update_speech_axis(&conv_id, SpeechAxis::Silent);
                    ctx.deps.runtime.emit_conversation_event(&conv_id, |seq| {
                        AgentEvent::SpeechStopped {
                            turn_id: String::new(),
                            seq,
                        }
                    });
                }
            }
            let resumed_hands_free = if st.resume_hands_free_after_approval {
                attempt_resume_hands_free_after_approval(ctx, st).await
            } else {
                false
            };
            if !resumed_hands_free
                && st.client.is_some()
                && !st.has_pending_emergency_stop(ctx)
                && !ctx.approval_paused.load(Ordering::Acquire)
            {
                let settings = ctx.load_settings();
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
                st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(&settings));
            }
            ctx.deps.task_bus.flush_deferred_tool_responses().await;
        }
        LiveCommand::TryResumeHandsFreeAfterApproval => {
            if st.pending_hands_free_resume_after_ptt_release {
                let expired = st
                    .pending_hands_free_resume_deadline
                    .is_some_and(|deadline| Instant::now() >= deadline);
                if expired {
                    st.clear_hands_free_resume_intent();
                } else {
                    let _ = attempt_resume_hands_free_after_approval(ctx, st).await;
                }
            }
        }
        LiveCommand::PttStarted => {
            if st.approval_paused || ctx.live_uplink_blocked_for_approval.load(Ordering::Acquire) {
                return;
            }
            st.clear_hands_free_resume_intent();
            let settings = ctx.load_settings();
            ctx.fallback_active.store(false, Ordering::Release);
            st.idle_sleep_deadline = None;
            st.hands_free_silence_deadline = None;
            st.hands_free_last_voice_at = None;
            st.hold_confirmed = false;
            st.pending_hold_ended = false;
            st.hands_free_voice_detected = false;
            st.effective_speech_samples_in_activity = 0;
            st.activity_is_hands_free = false;
            st.uplink_pcm_buf.clear();
            st.input_mode = MODE_HOLD;
            ctx.active_mode.store(MODE_HOLD, Ordering::Release);
            ctx.deps.task_bus.begin_user_utterance();

            // Local barge-in if model is currently speaking or a server turn is in flight.
            if ctx.get_state() == LiveSessionState::Speaking
                || ctx.deps.audio.is_playing()
                || st.server_turn_in_flight
                || st.awaiting_playback_drain
            {
                perform_local_barge_in(ctx, st, InterruptReason::UserBargeIn);
            }

            // Enable AEC3 keepalive + 70ms streaming playout jitter ONLY for active Live sessions.
            ctx.deps.audio.set_playback_keepalive(true);
            ctx.deps
                .audio
                .set_playout_jitter_ms(DEFAULT_PLAYOUT_JITTER_MS);
            ctx.capturing_live.store(true, Ordering::Release);
            ctx.start_mic_if_live(&settings);

            let conv_id = ctx.active_conv_id();
            if !conv_id.is_empty() {
                ctx.deps
                    .runtime
                    .update_input_axis(&conv_id, InputAxis::PttListening);
            }

            st.active_turn = Some(LiveTurnAccumulator::new(
                conv_id,
                InputProvenance::UserVoice,
            ));
            st.turn_epoch = ctx.deps.audio.playback_epoch();

            if st.client.is_none() {
                if let Err(reason) = spawn_nonblocking_connect(ctx, st, &settings) {
                    trigger_fallback(ctx, st, reason).await;
                }
                return;
            }

            ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Listening);
        }
        LiveCommand::PttHoldEngaged => {
            if st.approval_paused || ctx.live_uplink_blocked_for_approval.load(Ordering::Acquire) {
                return;
            }
            if st.input_mode == MODE_HOLD {
                st.hold_confirmed = true;
                if let Some(turn) = st.active_turn.as_mut() {
                    turn.provenance = InputProvenance::UserVoice;
                }
                if !st.activity_open
                    && let Some(client) = st.client.as_ref()
                {
                    if let Err(err) = client.send_activity_start().await {
                        trigger_fallback(ctx, st, format!("Live 发送开始语音失败：{err}")).await;
                        return;
                    }
                    st.activity_open = true;
                    flush_uplink_pcm(ctx, st).await;
                }
            }
        }
        LiveCommand::PttLatched => {
            if st.approval_paused || ctx.live_uplink_blocked_for_approval.load(Ordering::Acquire) {
                return;
            }
            if st.input_mode == MODE_IDLE {
                return;
            }
            let settings = ctx.load_settings();
            st.input_mode = MODE_HANDS_FREE;
            st.activity_is_hands_free = true;
            ctx.active_mode.store(MODE_HANDS_FREE, Ordering::Release);
            let conv_id = ctx.active_conv_id();
            if let Some(turn) = st.active_turn.as_mut() {
                turn.provenance = InputProvenance::UserVoiceHandsFree;
            } else {
                st.active_turn = Some(LiveTurnAccumulator::new(
                    conv_id.clone(),
                    InputProvenance::UserVoiceHandsFree,
                ));
            }
            // If zero speech occurred during the <250ms tap window, drop any silence pre-buffer
            // and keep `activity_open = false` so we never trigger a blind silent turn!
            if !st.hands_free_voice_detected && !st.activity_open {
                st.uplink_pcm_buf.clear();
            }
            let now = Instant::now();
            st.hands_free_silence_deadline = Some(now + ctx.hands_free_silence_duration(&settings));
            if !conv_id.is_empty() {
                ctx.deps.task_bus.mark_live_session_tainted(&conv_id);
                ctx.deps
                    .runtime
                    .update_input_axis(&conv_id, InputAxis::VadListening);
            }
        }
        LiveCommand::PttEnded { was_latch } => {
            let settings = ctx.load_settings();
            if st.input_mode == MODE_HOLD && !was_latch {
                // Immediately release microphone after Hold release; WS stays warm for 45s.
                ctx.stop_mic_awaited().await;
                st.input_mode = MODE_IDLE;
                ctx.active_mode.store(MODE_IDLE, Ordering::Release);
                let conv_id = ctx.active_conv_id();
                if !conv_id.is_empty() {
                    ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
                }

                if st.pending_connect.is_some() {
                    // Handshake still in progress: preserve buffered PCM & active turn so
                    // `handle_connect_result` replays them cleanly on setupComplete!
                    st.pending_hold_ended = true;
                    return;
                }

                if !st.activity_open && !st.uplink_pcm_buf.is_empty()
                    && let Some(client) = st.client.as_ref()
                    && client.send_activity_start().await.is_ok()
                {
                    st.activity_open = true;
                }
                flush_uplink_pcm(ctx, st).await;
                send_activity_end_if_open(ctx, st).await;
                if st.has_pending_emergency_stop(ctx) {
                    return;
                }

                if ctx.get_state() == LiveSessionState::Listening {
                    ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
                }
                st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(&settings));
            } else if st.input_mode == MODE_HANDS_FREE || was_latch {
                // Physical second tap ended latch -> PttRuntime is already Idle (reset_ptt = false).
                exit_hands_free_to_warm_standby(ctx, st, &settings, false).await;
            }
        }
        LiveCommand::PttCancelled => {
            let settings = ctx.load_settings();
            st.clear_hands_free_resume_intent();
            st.uplink_pcm_buf.clear();
            st.pending_hold_ended = false;
            st.hands_free_voice_detected = false;
            if st.activity_open
                && let Some(client) = st.client.as_ref()
            {
                let _ = client.send_activity_end().await;
                st.activity_open = false;
            }
            ctx.stop_mic_awaited().await;
            if st.has_pending_emergency_stop(ctx) {
                return;
            }
            st.input_mode = MODE_IDLE;
            ctx.active_mode.store(MODE_IDLE, Ordering::Release);
            st.hands_free_silence_deadline = None;
            st.hands_free_last_voice_at = None;
            perform_local_barge_in(ctx, st, InterruptReason::UserCancel);
            let conv_id = ctx.active_conv_id();
            if !conv_id.is_empty() {
                ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
            }
            if st.client.is_some() {
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
                st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(&settings));
            }
        }
        LiveCommand::StopSpeech | LiveCommand::InterruptTurn => {
            let settings = ctx.load_settings();
            st.clear_hands_free_resume_intent();
            let was_capturing = st.input_mode != MODE_IDLE;
            if was_capturing {
                st.uplink_pcm_buf.clear();
                st.pending_hold_ended = false;
                st.hands_free_voice_detected = false;
                if st.activity_open
                    && let Some(client) = st.client.as_ref()
                {
                    let _ = client.send_activity_end().await;
                    st.activity_open = false;
                }
                ctx.stop_mic_awaited().await;
                if st.has_pending_emergency_stop(ctx) {
                    return;
                }
                st.input_mode = MODE_IDLE;
                ctx.active_mode.store(MODE_IDLE, Ordering::Release);
                st.hands_free_silence_deadline = None;
                st.hands_free_last_voice_at = None;
                // Sync PttRuntime back to Idle so no latched session lingers.
                (ctx.deps.on_reset_ptt)();
                let conv_id = ctx.active_conv_id();
                if !conv_id.is_empty() {
                    ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
                }
            }
            perform_local_barge_in(ctx, st, InterruptReason::UserCancel);
            if st.client.is_some() {
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
                st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(&settings));
            }
        }
        LiveCommand::EmergencyStop { seq } => {
            st.processed_emergency_stop_seq = st.processed_emergency_stop_seq.max(seq);
            st.clear_hands_free_resume_intent();
            st.clear_playback_drain_wait();
            st.cancel_pending_connect();
            st.uplink_pcm_buf.clear();
            // Preserve active global approval ironwall state (e.g. pending approval in another
            // conversation) rather than clearing it on conversation switch.
            st.approval_paused = ctx.approval_paused.load(Ordering::Acquire);
            st.pending_hold_ended = false;
            st.hands_free_voice_detected = false;
            st.activity_open = false;
            st.server_turn_in_flight = false;
            st.awaiting_old_turn_end = false;
            st.new_turn_uplink_sent_after_barge_in = false;
            st.old_turn_drain_deadline = None;
            st.input_mode = MODE_IDLE;
            ctx.active_mode.store(MODE_IDLE, Ordering::Release);
            st.hands_free_silence_deadline = None;
            st.hands_free_last_voice_at = None;
            st.idle_sleep_deadline = None;
            ctx.stop_mic_awaited().await;
            (ctx.deps.on_reset_ptt)();
            ctx.deps.task_bus.detach_ws_session(Some(st.ws_session_gen));
            ctx.deps
                .task_bus
                .cancel_all_active_tasks("已由紧急停止取消后台任务。");
            ctx.deps.task_bus.reset_live_session_taint();
            perform_local_barge_in(ctx, st, InterruptReason::UserCancel);
            if let Some(mut client) = st.client.take() {
                client.shutdown().await;
            }
            ctx.deps.audio.set_playout_jitter_ms(0);
            ctx.deps.audio.set_playback_keepalive(false);
            let conv_id = ctx.active_conv_id();
            if !conv_id.is_empty() {
                ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
            }
            ctx.confirm_disconnected_state();
        }
        LiveCommand::ResetForConversationSwitch {
            seq,
            discard_active_turn,
        } => {
            st.processed_emergency_stop_seq = st.processed_emergency_stop_seq.max(seq);
            st.clear_hands_free_resume_intent();
            st.clear_playback_drain_wait();
            st.cancel_pending_connect();
            st.uplink_pcm_buf.clear();
            // Preserve active global approval ironwall state (e.g. pending approval in another
            // conversation) rather than clearing it on conversation switch.
            st.approval_paused = ctx.approval_paused.load(Ordering::Acquire);
            st.pending_hold_ended = false;
            st.hands_free_voice_detected = false;
            st.effective_speech_samples_in_activity = 0;
            st.activity_is_hands_free = false;
            st.activity_open = false;
            st.server_turn_in_flight = false;
            st.awaiting_old_turn_end = false;
            st.new_turn_uplink_sent_after_barge_in = false;
            st.old_turn_drain_deadline = None;
            let was_active_mode = st.input_mode != MODE_IDLE;
            st.input_mode = MODE_IDLE;
            ctx.active_mode.store(MODE_IDLE, Ordering::Release);
            st.hands_free_silence_deadline = None;
            st.hands_free_last_voice_at = None;
            st.idle_sleep_deadline = None;
            *ctx.resumption_handle
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
            ctx.stop_mic_awaited().await;
            if was_active_mode {
                (ctx.deps.on_reset_ptt)();
            }
            let _ = ctx.deps.audio.clear_playback();
            st.turn_epoch = ctx.deps.audio.playback_epoch();
            ctx.deps.task_bus.detach_ws_session(Some(st.ws_session_gen));
            ctx.deps.task_bus.reset_live_session_taint();
            if discard_active_turn {
                if let Some(turn) = st.active_turn.take()
                    && !turn.conversation_id.is_empty()
                {
                    ctx.deps
                        .runtime
                        .emit_conversation_event(&turn.conversation_id, |s| {
                            AgentEvent::DraftCancelled {
                                turn_id: turn.turn_id,
                                seq: s,
                            }
                        });
                }
            } else {
                // Strictly persists interrupted turn into its bound `turn.conversation_id`
                // (old conversation A), NEVER into the newly active conversation B.
                persist_active_turn(ctx, st, true, Some(InterruptReason::UserCancel));
            }
            if let Some(mut client) = st.client.take() {
                client.shutdown().await;
            }
            ctx.deps.audio.set_playout_jitter_ms(0);
            ctx.deps.audio.set_playback_keepalive(false);
            ctx.confirm_disconnected_state();
        }
        LiveCommand::SettingsUpdated(settings) => {
            if settings.voice.voice_transport_mode != VoiceTransportMode::Live {
                // Immediately tear down Live, clear playback/jitter/keepalive, reset PttRuntime,
                // cancel any active draft/caption, and restore clean Cascade axes.
                st.clear_hands_free_resume_intent();
                st.clear_playback_drain_wait();
                st.cancel_pending_connect();
                st.uplink_pcm_buf.clear();
                st.pending_hold_ended = false;
                st.hands_free_voice_detected = false;
                st.activity_open = false;
                st.server_turn_in_flight = false;
                st.awaiting_old_turn_end = false;
                st.new_turn_uplink_sent_after_barge_in = false;
                st.old_turn_drain_deadline = None;
                let was_active_mode = st.input_mode != MODE_IDLE;
                st.input_mode = MODE_IDLE;
                ctx.active_mode.store(MODE_IDLE, Ordering::Release);
                st.hands_free_silence_deadline = None;
                st.hands_free_last_voice_at = None;
                st.idle_sleep_deadline = None;
                ctx.stop_mic_awaited().await;
                if was_active_mode {
                    (ctx.deps.on_reset_ptt)();
                }
                let _ = ctx.deps.audio.clear_playback();
                st.turn_epoch = ctx.deps.audio.playback_epoch();
                ctx.deps.audio.set_playout_jitter_ms(0);
                ctx.deps.audio.set_playback_keepalive(false);

                let stale_turn = st.active_turn.take();
                if let Some(turn) = stale_turn
                    && !turn.conversation_id.is_empty()
                {
                    ctx.deps
                        .runtime
                        .emit_conversation_event(&turn.conversation_id, |seq| {
                            AgentEvent::DraftCancelled {
                                turn_id: turn.turn_id,
                                seq,
                            }
                        });
                }
                let conv_id = ctx.active_conv_id();
                if !conv_id.is_empty() {
                    ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
                    ctx.deps
                        .runtime
                        .update_speech_axis(&conv_id, SpeechAxis::Silent);
                    ctx.deps.runtime.emit_conversation_event(&conv_id, |seq| {
                        AgentEvent::SpeechStopped {
                            turn_id: String::new(),
                            seq,
                        }
                    });
                }

                ctx.deps.task_bus.detach_ws_session(Some(st.ws_session_gen));
                ctx.deps.task_bus.reset_live_session_taint();
                if let Some(mut client) = st.client.take() {
                    client.shutdown().await;
                }
                ctx.set_state(
                    st.processed_emergency_stop_seq,
                    LiveSessionState::Disconnected,
                );
            }
        }
    }
}

async fn handle_audio_frame(ctx: &LiveActorCtx, st: &mut ActorState, frame: LiveAudioFrame) {
    if st.approval_paused
        || ctx.live_uplink_blocked_for_approval.load(Ordering::Acquire)
        || st.input_mode == MODE_IDLE
    {
        return;
    }
    let has_nonzero_pcm = frame.pcm_i16.iter().any(|&s| s != 0);
    let speech_detected =
        has_nonzero_pcm && (frame.vad_active || frame.rms >= DEFAULT_HANDS_FREE_RMS_THRESHOLD);
    let hold_speech_detected =
        has_nonzero_pcm && (frame.vad_active || frame.rms >= LIVE_HOLD_MIN_SPEECH_RMS);

    match st.input_mode {
        MODE_HOLD => {
            if speech_detected {
                st.hands_free_voice_detected = true;
            }
            if hold_speech_detected {
                st.effective_speech_samples_in_activity = st
                    .effective_speech_samples_in_activity
                    .saturating_add(frame.pcm_i16.len());
            }
            st.uplink_pcm_buf.extend_from_slice(&frame.pcm_i16);
            if st.uplink_pcm_buf.len() > LIVE_MAX_PREBUFFER_SAMPLES {
                let excess = st.uplink_pcm_buf.len() - LIVE_MAX_PREBUFFER_SAMPLES;
                st.uplink_pcm_buf.drain(..excess);
            }
            if st.client.is_some()
                && !st.activity_open
                && (st.hold_confirmed || speech_detected)
                && let Some(client) = st.client.as_ref()
                && client.send_activity_start().await.is_ok()
            {
                st.activity_open = true;
                st.activity_is_hands_free = false;
            }
            if st.activity_open && st.uplink_pcm_buf.len() >= LIVE_UPLINK_BATCH_SAMPLES {
                flush_uplink_pcm(ctx, st).await;
            }
        }
        MODE_HANDS_FREE => {
            let settings = ctx.load_settings();
            let now = Instant::now();

            if speech_detected {
                st.hands_free_voice_detected = true;
                st.hands_free_last_voice_at = Some(now);
                st.hands_free_silence_deadline =
                    Some(now + ctx.hands_free_silence_duration(&settings));

                // Local immediate barge-in on AEC3-cleaned speech while model is speaking.
                if ctx.get_state() == LiveSessionState::Speaking
                    || ctx.deps.audio.is_playing()
                    || st.awaiting_playback_drain
                {
                    perform_local_barge_in(ctx, st, InterruptReason::UserBargeIn);
                }

                if st.active_turn.is_none() {
                    st.active_turn = Some(LiveTurnAccumulator::new(
                        ctx.active_conv_id(),
                        InputProvenance::UserVoiceHandsFree,
                    ));
                }

                if st.client.is_some() && !st.activity_open {
                    st.turn_epoch = ctx.deps.audio.playback_epoch();
                    ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Listening);
                    ctx.deps.task_bus.begin_user_utterance();
                    st.effective_speech_samples_in_activity = 0;
                    st.activity_is_hands_free = true;
                    if let Some(client) = st.client.as_ref()
                        && client.send_activity_start().await.is_ok()
                    {
                        st.activity_open = true;
                    }
                }
                st.effective_speech_samples_in_activity = st
                    .effective_speech_samples_in_activity
                    .saturating_add(frame.pcm_i16.len());
            }

            if st.activity_open || (st.pending_connect.is_some() && st.hands_free_voice_detected) {
                st.uplink_pcm_buf.extend_from_slice(&frame.pcm_i16);
                if st.uplink_pcm_buf.len() > LIVE_MAX_PREBUFFER_SAMPLES {
                    let excess = st.uplink_pcm_buf.len() - LIVE_MAX_PREBUFFER_SAMPLES;
                    st.uplink_pcm_buf.drain(..excess);
                }
                if st.activity_open && st.uplink_pcm_buf.len() >= LIVE_UPLINK_BATCH_SAMPLES {
                    flush_uplink_pcm(ctx, st).await;
                }
            }
        }
        _ => {}
    }
}

async fn handle_live_event(ctx: &LiveActorCtx, st: &mut ActorState, ev: LiveSessionEvent) {
    if st.processed_emergency_stop_seq < ctx.emergency_stop_seq.load(Ordering::Acquire) {
        return;
    }
    if st.awaiting_old_turn_end
        && let Some(deadline) = st.old_turn_drain_deadline
        && Instant::now() >= deadline
    {
        release_old_turn_barge_in_gate(st);
    }
    let settings = ctx.load_settings();
    match ev {
        LiveSessionEvent::SetupComplete => {
            if ctx.get_state() == LiveSessionState::Connecting
                || ctx.get_state() == LiveSessionState::Reconnecting
            {
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
            }
        }
        LiveSessionEvent::AudioChunk {
            pcm_i16,
            sample_rate_hz,
        } => {
            if st.approval_paused || ctx.approval_paused.load(Ordering::Acquire) {
                return;
            }
            if pcm_i16.is_empty() || st.awaiting_old_turn_end {
                return;
            }
            st.clear_playback_drain_wait();
            st.server_turn_in_flight = true;
            st.idle_sleep_deadline = None;
            if st.input_mode == MODE_HANDS_FREE {
                st.hands_free_silence_deadline =
                    Some(Instant::now() + ctx.hands_free_silence_duration(&settings));
            }
            let seg_id = st
                .active_turn
                .as_ref()
                .map(|t| t.segment_id.clone())
                .unwrap_or_else(|| "live-seg".to_owned());
            let mut f32_samples = Vec::with_capacity(pcm_i16.len());
            for s in pcm_i16 {
                f32_samples.push(f32::from(s) / 32768.0);
            }
            // Strictly tag with locked `turn_epoch` so stale audio after barge-in is rejected.
            let _ = ctx.deps.audio.push_playback_pcm_tagged(
                &f32_samples,
                sample_rate_hz,
                1,
                st.turn_epoch,
                PlaybackTag::Speech {
                    segment_id: seg_id.clone(),
                },
            );
            if ctx.get_state() != LiveSessionState::Speaking {
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Speaking);
                let conv_id = st
                    .active_turn
                    .as_ref()
                    .map(|t| t.conversation_id.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| ctx.active_conv_id());
                if !conv_id.is_empty() {
                    ctx.deps.runtime.update_speech_axis(
                        &conv_id,
                        SpeechAxis::Speaking {
                            segment_id: seg_id,
                            played_ms: 0,
                        },
                    );
                }
            }
        }
        LiveSessionEvent::InputTranscription { text, finished } => {
            if st.approval_paused || ctx.approval_paused.load(Ordering::Acquire) {
                // Hard ironwall invariant: in-flight Live ASR must NEVER be processed or
                // used for approval decisions while an approval is active.
                return;
            }
            // Required-1: drop stale old-turn transcription arriving during local barge-in before
            // new-turn uplink was sent, and ignore late unsolicited transcription with no active turn.
            if (st.awaiting_old_turn_end && !st.new_turn_uplink_sent_after_barge_in)
                || st.active_turn.is_none()
            {
                return;
            }
            if st.awaiting_old_turn_end
                && st.new_turn_uplink_sent_after_barge_in
                && !text.trim().is_empty()
            {
                // Ordered WS stream proved the server moved on to the new turn (even if it
                // skipped `interrupted: true`): release the barge-in gate immediately.
                release_old_turn_barge_in_gate(st);
            }
            ctx.deps.task_bus.observe_input_transcription(&text);
            if let Some(turn) = st.active_turn.as_mut() {
                append_transcript(&mut turn.user_transcript, &text);
                let conv_id = turn.conversation_id.clone();
                if !conv_id.is_empty() {
                    let stable = if finished {
                        turn.user_transcript.clone()
                    } else {
                        String::new()
                    };
                    let provisional = if finished {
                        String::new()
                    } else {
                        turn.user_transcript.clone()
                    };
                    let tid = turn.turn_id.clone();
                    ctx.deps.runtime.emit_conversation_event(&conv_id, |seq| {
                        AgentEvent::DraftTranscriptUpdated {
                            turn_id: tid,
                            seq,
                            stable_text: stable,
                            provisional_text: provisional,
                        }
                    });
                }
            }
        }
        LiveSessionEvent::OutputTranscription { text, .. } => {
            if st.approval_paused || ctx.approval_paused.load(Ordering::Acquire) {
                return;
            }
            if st.awaiting_old_turn_end {
                // Drop stale Turn 1 output transcription so it never pollutes Turn 2!
                return;
            }
            st.server_turn_in_flight = true;
            let turn = st.active_turn.get_or_insert_with(|| {
                let prov = if st.input_mode == MODE_HANDS_FREE {
                    InputProvenance::UserVoiceHandsFree
                } else {
                    InputProvenance::UserVoice
                };
                LiveTurnAccumulator::new(ctx.active_conv_id(), prov)
            });
            append_transcript(&mut turn.assistant_transcript, &text);
            let conv_id = turn.conversation_id.clone();
            if !conv_id.is_empty() {
                let segment = SpeechSegment {
                    segment_id: turn.segment_id.clone(),
                    turn_id: turn.turn_id.clone(),
                    kind: SegmentKind::Verbatim,
                    source: None,
                    spoken_text: turn.assistant_transcript.clone(),
                    anchors: Vec::new(),
                };
                let tid = turn.turn_id.clone();
                ctx.deps.runtime.emit_conversation_event(&conv_id, |seq| {
                    AgentEvent::SpeechSegmentReady {
                        turn_id: tid,
                        seq,
                        segment,
                        mode: SpeechMode::Verbatim,
                    }
                });
            }
        }
        LiveSessionEvent::UsageMetadata(meta) => {
            if st.awaiting_old_turn_end {
                return;
            }
            if let Some(turn) = st.active_turn.as_mut() {
                turn.usage = Some(convert_live_usage(meta));
            }
        }
        LiveSessionEvent::TurnComplete => {
            if st.approval_paused || ctx.approval_paused.load(Ordering::Acquire) {
                st.clear_playback_drain_wait();
                st.server_turn_in_flight = false;
                release_old_turn_barge_in_gate(st);
                if st.client.is_some() {
                    ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
                }
                return;
            }
            if st.awaiting_old_turn_end {
                // Old turn completed right as we barged in: consume its boundary cleanly
                // without touching Turn 2's active_turn/playback or poisoning `server_turn_in_flight`.
                release_old_turn_barge_in_gate(st);
                return;
            }
            st.server_turn_in_flight = false;
            ctx.deps.task_bus.on_server_turn_boundary();
            // Release any sub-70ms playout jitter tail immediately.
            ctx.deps.audio.flush_playback();
            persist_active_turn(ctx, st, false, None);
            if ctx.deps.audio.playback_cursor().is_playing {
                // Keep L1 `SpeechAxis::Speaking` & `LiveSessionState::Speaking` aligned with
                // actual speaker playback until the ring drains naturally (or barge-in / failsafe).
                st.awaiting_playback_drain = true;
                st.playback_drain_deadline =
                    Some(Instant::now() + ctx.playback_drain_failsafe_duration());
                if ctx.get_state() != LiveSessionState::Speaking {
                    ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Speaking);
                }
            } else {
                finish_turn_playback_drain(ctx, st, &settings);
            }
        }
        LiveSessionEvent::Interrupted => {
            if st.approval_paused || ctx.approval_paused.load(Ordering::Acquire) {
                st.clear_playback_drain_wait();
                st.server_turn_in_flight = false;
                release_old_turn_barge_in_gate(st);
                if st.client.is_some() {
                    ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
                }
                return;
            }
            if st.awaiting_old_turn_end {
                // Delayed ack for our local barge-in: consume old turn boundary cleanly without
                // destroying Turn 2's active_turn, clearing Turn 2 playback, or poisoning
                // `server_turn_in_flight`.
                release_old_turn_barge_in_gate(st);
                return;
            }
            st.clear_playback_drain_wait();
            st.server_turn_in_flight = false;
            ctx.deps.task_bus.on_server_turn_boundary();
            let _ = ctx.deps.audio.clear_playback();
            st.turn_epoch = ctx.deps.audio.playback_epoch();
            persist_active_turn(ctx, st, true, Some(InterruptReason::UserBargeIn));
            let conv_id = ctx.active_conv_id();
            if !conv_id.is_empty() {
                ctx.deps
                    .runtime
                    .update_speech_axis(&conv_id, SpeechAxis::Silent);
                ctx.deps.runtime.emit_conversation_event(&conv_id, |seq| {
                    AgentEvent::SpeechStopped {
                        turn_id: String::new(),
                        seq,
                    }
                });
            }
        }
        LiveSessionEvent::SessionResumptionUpdate {
            new_handle,
            resumable,
        } => {
            if resumable && new_handle.is_some() {
                *ctx.resumption_handle
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = new_handle;
            }
        }
        LiveSessionEvent::GoAway { .. } => {
            attempt_reconnect_or_fallback(ctx, st, "Gemini Live 收到 GoAway 通知").await;
        }
        LiveSessionEvent::Disconnected { reason } => {
            if st.client.is_some()
                && !matches!(
                    ctx.get_state(),
                    LiveSessionState::Sleeping | LiveSessionState::Disconnected
                )
            {
                attempt_reconnect_or_fallback(ctx, st, &format!("Live 连接断开：{reason}")).await;
            }
        }
        LiveSessionEvent::ToolCall(calls) => {
            if st.approval_paused || ctx.approval_paused.load(Ordering::Acquire) {
                return;
            }
            if st.awaiting_old_turn_end
                && st.new_turn_uplink_sent_after_barge_in
                && !calls.is_empty()
            {
                release_old_turn_barge_in_gate(st);
            }
            if calls.is_empty() {
                return;
            }
            let dispatch_ctx = LiveToolDispatchContext {
                conversation_id: ctx.active_conv_id(),
                ws_session_gen: st.ws_session_gen,
                hands_free: st.input_mode == MODE_HANDS_FREE,
            };
            let responses = ctx
                .deps
                .task_bus
                .dispatch_tool_calls(calls, dispatch_ctx)
                .await;
            if !responses.is_empty()
                && let Some(client) = st.client.as_ref()
                && let Err(err) = client.send_tool_responses(responses).await
            {
                (ctx.deps.on_notice)(
                    "live_tool_response_failed".to_owned(),
                    format!("发送 Live 工具响应失败：{err}"),
                );
            }
        }
        LiveSessionEvent::ToolCallCancellation(cancellation) => {
            let _ = ctx
                .deps
                .task_bus
                .handle_tool_call_cancellation(&cancellation.ids);
        }
    }
}

async fn handle_timers(ctx: &LiveActorCtx, st: &mut ActorState) {
    if st.has_pending_emergency_stop(ctx)
        || st.approval_paused
        || ctx.approval_paused.load(Ordering::Acquire)
    {
        return;
    }
    let now = Instant::now();
    let settings = ctx.load_settings();

    // 0. Bounded failsafe drain window for local barge-in when server skips `interrupted: true`.
    if st.awaiting_old_turn_end
        && let Some(deadline) = st.old_turn_drain_deadline
        && now >= deadline
    {
        release_old_turn_barge_in_gate(st);
    }

    // 0b. Speaker playback drain alignment after `TurnComplete`: transition to Silent / Ready
    // (or Listening in Hands-Free) only once `!playback_cursor().is_playing` or bounded failsafe.
    if st.awaiting_playback_drain {
        let drained = !ctx.deps.audio.playback_cursor().is_playing;
        let timed_out = st
            .playback_drain_deadline
            .is_some_and(|deadline| now >= deadline);
        if drained || timed_out {
            if timed_out && !drained {
                let _ = ctx.deps.audio.clear_playback();
            }
            finish_turn_playback_drain(ctx, st, &settings);
        }
    }

    // 0c. Deferred post-approval hands-free restoration (when physical PTT was still depressed
    //     at `ApprovalResume`). Retries cleanly until `PttRuntime` returns to `Idle` or timeout.
    if st.pending_hands_free_resume_after_ptt_release {
        if st
            .pending_hands_free_resume_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            st.clear_hands_free_resume_intent();
        } else {
            let _ = attempt_resume_hands_free_after_approval(ctx, st).await;
        }
    }

    // 1. Hands-Free VAD hangover -> emit `activityEnd` after user pauses speech.
    if st.input_mode == MODE_HANDS_FREE
        && st.activity_open
        && let Some(last_voice) = st.hands_free_last_voice_at
        && now.saturating_duration_since(last_voice) >= ctx.vad_hangover_duration()
    {
        flush_uplink_pcm(ctx, st).await;
        send_activity_end_if_open(ctx, st).await;
        st.hands_free_voice_detected = false;
    }

    // 2. Hands-Free continuous silence timeout (default 18s) -> pause countdown while the
    //    active conversation has an in-flight delegated background task, server turn, or playback
    //    drain; also silently refresh `PttRuntime::Latched` keepalive while actively conversing /
    //    running background tasks so `> 60s` hands-free sessions are not dropped by the watchdog.
    if st.input_mode == MODE_HANDS_FREE {
        let active_conv = ctx.active_conv_id();
        let has_active_bg = ctx
            .deps
            .task_bus
            .has_active_tasks_for_conversation(&active_conv);
        let hands_free_busy = has_active_bg
            || st.server_turn_in_flight
            || st.awaiting_playback_drain
            || ctx.get_state() == LiveSessionState::Speaking
            || ctx.deps.audio.is_playing();
        if (hands_free_busy || st.activity_open)
            && st
                .last_ptt_keepalive_at
                .is_none_or(|t| now.saturating_duration_since(t) >= HANDS_FREE_PTT_KEEPALIVE_INTERVAL)
        {
            (ctx.deps.on_refresh_ptt_latch_keepalive)();
            st.last_ptt_keepalive_at = Some(now);
        }
        if hands_free_busy {
            st.hands_free_silence_deadline =
                Some(now + ctx.hands_free_silence_duration(&settings));
        } else if let Some(deadline) = st.hands_free_silence_deadline
            && now >= deadline
        {
            exit_hands_free_to_warm_standby(ctx, st, &settings, true).await;
        }
    }

    // 3. Idle warm-standby sleep timeout (default 45s) -> close WS, drop keepalive/jitter, enter Sleeping.
    if st.input_mode == MODE_IDLE
        && st.client.is_some()
        && ctx.get_state() == LiveSessionState::Ready
        && !ctx.deps.audio.is_playing()
        && let Some(deadline) = st.idle_sleep_deadline
        && now >= deadline
    {
        enter_idle_sleep(ctx, st).await;
    }
}

async fn attempt_resume_hands_free_after_approval(
    ctx: &LiveActorCtx,
    st: &mut ActorState,
) -> bool {
    if !st.resume_hands_free_after_approval {
        return false;
    }
    let settings = ctx.load_settings();
    if st.client.is_none()
        || ctx.fallback_active.load(Ordering::Acquire)
        || settings.voice.voice_transport_mode != VoiceTransportMode::Live
        || st.has_pending_emergency_stop(ctx)
        || ctx.shutdown.is_cancelled()
    {
        st.clear_hands_free_resume_intent();
        return false;
    }
    if st.approval_paused
        || ctx.approval_paused.load(Ordering::Acquire)
        || ctx.live_uplink_blocked_for_approval.load(Ordering::Acquire)
        || st.input_mode != MODE_IDLE
    {
        return false;
    }

    if !(ctx.deps.on_restore_ptt_latch)() {
        // Physical PTT key is still depressed (e.g., user has not released Right Option after
        // physical PTT voice approval): defer restoration with a bounded failsafe timeout.
        st.pending_hands_free_resume_after_ptt_release = true;
        st.pending_hands_free_resume_deadline
            .get_or_insert_with(|| Instant::now() + ctx.hands_free_resume_timeout_duration());
        return false;
    }

    // `PttRuntime` is now silently in `PttState::Latched`; re-enable Live capture hardware.
    ctx.deps.audio.set_playback_keepalive(true);
    ctx.deps
        .audio
        .set_playout_jitter_ms(DEFAULT_PLAYOUT_JITTER_MS);
    ctx.capturing_live.store(true, Ordering::Release);

    let mic_res = ctx.ensure_mic_started(&settings).await;
    if st.has_pending_emergency_stop(ctx)
        || ctx.shutdown.is_cancelled()
        || ctx.approval_paused.load(Ordering::Acquire)
        || ctx.live_uplink_blocked_for_approval.load(Ordering::Acquire)
    {
        ctx.capturing_live.store(false, Ordering::Release);
        ctx.stop_mic_awaited().await;
        (ctx.deps.on_reset_ptt)();
        if st.has_pending_emergency_stop(ctx) || ctx.shutdown.is_cancelled() {
            st.clear_hands_free_resume_intent();
        }
        return false;
    }

    if let Err(err) = mic_res {
        ctx.capturing_live.store(false, Ordering::Release);
        (ctx.deps.on_reset_ptt)();
        st.clear_hands_free_resume_intent();
        st.input_mode = MODE_IDLE;
        ctx.active_mode.store(MODE_IDLE, Ordering::Release);
        if st.client.is_some() {
            ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
            st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(&settings));
        }
        (ctx.deps.on_notice)(
            "live_hands_free_resume_mic_failed".to_owned(),
            format!("审批结束后恢复免提开麦失败，已回退待机：{err}"),
        );
        return false;
    }

    st.clear_hands_free_resume_intent();
    st.input_mode = MODE_HANDS_FREE;
    ctx.active_mode.store(MODE_HANDS_FREE, Ordering::Release);
    st.activity_is_hands_free = true;
    st.hands_free_voice_detected = false;
    st.effective_speech_samples_in_activity = 0;
    st.hands_free_last_voice_at = None;
    st.idle_sleep_deadline = None;
    st.hands_free_silence_deadline =
        Some(Instant::now() + ctx.hands_free_silence_duration(&settings));

    let conv_id = ctx.active_conv_id();
    if !conv_id.is_empty() {
        ctx.deps.task_bus.mark_live_session_tainted(&conv_id);
        ctx.deps
            .runtime
            .update_input_axis(&conv_id, InputAxis::VadListening);
    }

    let is_speaking = st.server_turn_in_flight
        || st.awaiting_playback_drain
        || ctx.get_state() == LiveSessionState::Speaking
        || ctx.deps.audio.playback_cursor().is_playing;
    if !is_speaking {
        ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Listening);
    }
    true
}

fn finish_turn_playback_drain(
    ctx: &LiveActorCtx,
    st: &mut ActorState,
    settings: &AppSettings,
) {
    st.clear_playback_drain_wait();
    let conv_id = ctx.active_conv_id();
    if !conv_id.is_empty() {
        ctx.deps
            .runtime
            .update_speech_axis(&conv_id, SpeechAxis::Silent);
        ctx.deps.runtime.emit_conversation_event(&conv_id, |seq| {
            AgentEvent::SpeechStopped {
                turn_id: String::new(),
                seq,
            }
        });
    }
    if st.input_mode == MODE_HANDS_FREE {
        ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Listening);
        st.hands_free_silence_deadline =
            Some(Instant::now() + ctx.hands_free_silence_duration(settings));
    } else if st.client.is_some() {
        ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
        st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(settings));
    }
}

async fn exit_hands_free_to_warm_standby(
    ctx: &LiveActorCtx,
    st: &mut ActorState,
    settings: &AppSettings,
    reset_ptt: bool,
) {
    flush_uplink_pcm(ctx, st).await;
    send_activity_end_if_open(ctx, st).await;
    ctx.stop_mic_awaited().await;
    if st.has_pending_emergency_stop(ctx) {
        return;
    }
    st.input_mode = MODE_IDLE;
    ctx.active_mode.store(MODE_IDLE, Ordering::Release);
    st.hands_free_voice_detected = false;
    st.hands_free_silence_deadline = None;
    st.hands_free_last_voice_at = None;
    st.last_ptt_keepalive_at = None;
    if reset_ptt {
        (ctx.deps.on_reset_ptt)();
    }

    let conv_id = ctx.active_conv_id();
    if !conv_id.is_empty() {
        ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
    }
    if st.client.is_some() {
        let still_speaking = st.server_turn_in_flight
            || st.awaiting_playback_drain
            || ctx.deps.audio.playback_cursor().is_playing;
        if still_speaking {
            // Required-3: stay in `Speaking` while model reply or tail audio is still playing
            // out; `finish_turn_playback_drain` will transition to `Ready` & arm idle sleep once
            // the playback ring actually drains.
            if !st.server_turn_in_flight && !st.awaiting_playback_drain {
                st.awaiting_playback_drain = true;
                st.playback_drain_deadline =
                    Some(Instant::now() + ctx.playback_drain_failsafe_duration());
            }
            ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Speaking);
            st.idle_sleep_deadline = None;
        } else {
            ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
            st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(settings));
        }
    }
}

async fn enter_idle_sleep(ctx: &LiveActorCtx, st: &mut ActorState) {
    st.clear_hands_free_resume_intent();
    st.clear_playback_drain_wait();
    st.idle_sleep_deadline = None;
    st.hands_free_silence_deadline = None;
    st.uplink_pcm_buf.clear();
    st.activity_open = false;
    st.server_turn_in_flight = false;
    st.awaiting_old_turn_end = false;
    st.new_turn_uplink_sent_after_barge_in = false;
    st.old_turn_drain_deadline = None;
    st.input_mode = MODE_IDLE;
    ctx.active_mode.store(MODE_IDLE, Ordering::Release);
    ctx.stop_mic_awaited().await;
    ctx.deps.task_bus.detach_ws_session(Some(st.ws_session_gen));
    if let Some(mut client) = st.client.take() {
        client.shutdown().await;
    }
    if st.has_pending_emergency_stop(ctx) {
        return;
    }
    // Flush any remaining tail, restore default 0ms jitter, and release AEC3 keepalive so OS
    // audio hardware idles cleanly (0 mic, 0 output, 0 WS).
    ctx.deps.audio.flush_playback();
    ctx.deps.audio.set_playout_jitter_ms(0);
    ctx.deps.audio.set_playback_keepalive(false);
    ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Sleeping);
}

fn perform_local_barge_in(ctx: &LiveActorCtx, st: &mut ActorState, reason: InterruptReason) {
    st.clear_playback_drain_wait();
    let _ = ctx.deps.audio.clear_playback();
    st.turn_epoch = ctx.deps.audio.playback_epoch();
    if st.server_turn_in_flight {
        if let Some(client) = st.client.as_ref() {
            client.mark_local_barge_in();
        }
        st.server_turn_in_flight = false;
        st.awaiting_old_turn_end = true;
        st.new_turn_uplink_sent_after_barge_in = false;
        st.old_turn_drain_deadline = None;
    }
    persist_active_turn(ctx, st, true, Some(reason));
    let conv_id = ctx.active_conv_id();
    if !conv_id.is_empty() {
        ctx.deps
            .runtime
            .update_speech_axis(&conv_id, SpeechAxis::Silent);
        ctx.deps.runtime.emit_conversation_event(&conv_id, |seq| {
            AgentEvent::SpeechStopped {
                turn_id: String::new(),
                seq,
            }
        });
    }
}

fn persist_active_turn(
    ctx: &LiveActorCtx,
    st: &mut ActorState,
    interrupted: bool,
    interrupt_reason: Option<InterruptReason>,
) {
    let Some(turn) = st.active_turn.take() else {
        return;
    };
    let conv_id = turn.conversation_id.clone();
    if conv_id.is_empty() {
        return;
    }
    ctx.deps.runtime.emit_conversation_event(&conv_id, |seq| {
        AgentEvent::DraftCommitted {
            turn_id: turn.turn_id.clone(),
            seq,
        }
    });
    if !turn.has_content() {
        return;
    }
    let req = LiveTurnPersistRequest {
        conversation_id: conv_id,
        turn_id: Some(turn.turn_id),
        user_transcript: turn.user_transcript,
        assistant_transcript: turn.assistant_transcript,
        provenance: turn.provenance,
        interrupted,
        interrupt_reason,
        usage: turn.usage,
    };
    if let Err(err) = ctx.deps.runtime.persist_live_turn(req)
        && !matches!(err, AgentError::Storage(StorageError::NotFound(_)))
    {
        (ctx.deps.on_notice)(
            "live_persist_failed".to_owned(),
            format!("Live 对话持久化失败：{err}"),
        );
    }
}

async fn flush_uplink_pcm(ctx: &LiveActorCtx, st: &mut ActorState) {
    if st.uplink_pcm_buf.is_empty() {
        return;
    }
    let Some(client) = st.client.as_ref() else {
        return;
    };
    let all = std::mem::take(&mut st.uplink_pcm_buf);
    let mut sent_any = false;
    for chunk in all.chunks(LIVE_UPLINK_BATCH_SAMPLES) {
        if let Err(err) = client.send_audio_chunk_16k(chunk).await {
            (ctx.deps.on_notice)(
                "live_uplink_send_failed".to_owned(),
                format!("Live 音频上行发送失败：{err}"),
            );
            break;
        }
        sent_any = true;
    }
    if sent_any && st.awaiting_old_turn_end {
        st.new_turn_uplink_sent_after_barge_in = true;
    }
}

async fn attempt_reconnect_or_fallback(ctx: &LiveActorCtx, st: &mut ActorState, reason: &str) {
    st.clear_playback_drain_wait();
    let was_activity_open = st.activity_open;
    st.activity_open = false;
    st.server_turn_in_flight = false;
    st.awaiting_old_turn_end = false;
    st.new_turn_uplink_sent_after_barge_in = false;
    st.old_turn_drain_deadline = None;

    ctx.deps.task_bus.detach_ws_session(Some(st.ws_session_gen));
    if let Some(mut old) = st.client.take() {
        old.shutdown().await;
    }
    if st.has_pending_emergency_stop(ctx) {
        return;
    }
    ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Reconnecting);
    let settings = ctx.load_settings();

    for (idx, &backoff_ms) in LIVE_RECONNECT_BACKOFFS_MS.iter().enumerate() {
        let attempt = idx + 1;
        tokio::select! {
            biased;
            _ = ctx.shutdown.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
        }
        if st.has_pending_emergency_stop(ctx) {
            return;
        }
        let Ok(live_cfg) = ctx.build_live_config(&settings) else {
            break;
        };
        if let Ok(mut client) = GeminiLiveClient::connect(live_cfg, ctx.shutdown.clone()).await {
            if st.has_pending_emergency_stop(ctx) {
                client.shutdown().await;
                return;
            }
            st.ws_session_gen = st.ws_session_gen.saturating_add(1);
            ctx.deps
                .task_bus
                .attach_ws_session(st.ws_session_gen, client.sender());
            st.client = Some(client);
            if was_activity_open && st.input_mode != MODE_IDLE {
                if let Some(c) = st.client.as_ref()
                    && c.send_activity_start().await.is_ok()
                {
                    st.activity_open = true;
                    ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Listening);
                    flush_uplink_pcm(ctx, st).await;
                } else {
                    ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
                }
            } else {
                ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Ready);
            }
            (ctx.deps.on_notice)(
                "live_reconnected".to_owned(),
                format!("Live 会话已续连（第 {attempt} 次尝试）"),
            );
            return;
        }
    }

    trigger_fallback(ctx, st, format!("{reason}，重连耗尽，已自动回退标准级联语音")).await;
}

async fn trigger_fallback(ctx: &LiveActorCtx, st: &mut ActorState, reason: String) {
    st.clear_hands_free_resume_intent();
    st.clear_playback_drain_wait();
    st.cancel_pending_connect();
    ctx.deps.task_bus.detach_ws_session(Some(st.ws_session_gen));
    if let Some(mut client) = st.client.take() {
        client.shutdown().await;
    }

    let buffered_pcm_16k = std::mem::take(&mut st.uplink_pcm_buf);
    let utterance_ended = st.pending_hold_ended;
    let was_hands_free = st.input_mode == MODE_HANDS_FREE;
    let still_capturing = st.input_mode == MODE_HOLD;

    st.pending_hold_ended = false;
    st.hands_free_voice_detected = false;
    st.activity_open = false;
    st.server_turn_in_flight = false;
    st.awaiting_old_turn_end = false;
    st.new_turn_uplink_sent_after_barge_in = false;
    st.old_turn_drain_deadline = None;
    st.input_mode = MODE_IDLE;
    ctx.active_mode.store(MODE_IDLE, Ordering::Release);
    st.hands_free_silence_deadline = None;
    st.hands_free_last_voice_at = None;
    st.idle_sleep_deadline = None;
    let dropped_turn = st.active_turn.take();

    // Transfer capture ownership cleanly without async `stop_capture()` races:
    // - If user is still holding PTT, only flip `capturing_live = false` so the 100Hz audio sink
    //   immediately routes live frames to Cascade without closing the mic;
    // - Otherwise, await `stop_capture()` BEFORE invoking `on_fallback` and reset latched PTT.
    if still_capturing {
        ctx.capturing_live.store(false, Ordering::Release);
    } else {
        ctx.stop_mic_awaited().await;
        if was_hands_free {
            (ctx.deps.on_reset_ptt)();
        }
    }

    // Immediately release Live jitter & keepalive so Cascade owns the audio path cleanly.
    let _ = ctx.deps.audio.clear_playback();
    ctx.deps.audio.set_playout_jitter_ms(0);
    ctx.deps.audio.set_playback_keepalive(false);
    if st.has_pending_emergency_stop(ctx) {
        return;
    }
    ctx.fallback_active.store(true, Ordering::Release);
    ctx.set_state(st.processed_emergency_stop_seq, LiveSessionState::Fallback);

    if let Some(turn) = dropped_turn
        && !turn.conversation_id.is_empty()
    {
        ctx.deps
            .runtime
            .emit_conversation_event(&turn.conversation_id, |seq| AgentEvent::DraftCancelled {
                turn_id: turn.turn_id,
                seq,
            });
    }
    let conv_id = ctx.active_conv_id();
    if !conv_id.is_empty() {
        if !still_capturing {
            ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
        }
        ctx.deps
            .runtime
            .update_speech_axis(&conv_id, SpeechAxis::Silent);
    }

    (ctx.deps.on_notice)("live_fallback_cascade".to_owned(), reason.clone());
    (ctx.deps.on_fallback)(LiveFallbackHandoff {
        reason,
        buffered_pcm_16k,
        utterance_ended: utterance_ended || (was_hands_free && !still_capturing),
        still_capturing,
    });
}

fn append_transcript(acc: &mut String, incoming: &str) {
    let trimmed = incoming.trim();
    if trimmed.is_empty() {
        return;
    }
    if acc.is_empty() {
        acc.push_str(trimmed);
    } else if trimmed.starts_with(acc.as_str()) {
        // Server sent cumulative transcript rather than delta.
        *acc = trimmed.to_owned();
    } else {
        if !acc.ends_with(' ') && !trimmed.starts_with(' ') && trimmed.is_ascii() && acc.is_ascii()
        {
            acc.push(' ');
        }
        acc.push_str(trimmed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use furifuri_agent::{AgentRuntimeConfig, MockLlmProvider, ToolRegistry};
    use furifuri_core::{
        BlobStore, ConversationStore, ItemContent, SecretSource, SecretStatus, StorageError,
        TurnInput, TurnStatus,
    };
    use furifuri_storage::{JsonSettingsStore, SqliteConversationStore};
    use furifuri_voice::gemini_live::test_mock_server::{
        spawn_barge_in_interleave_server, spawn_r2_no_interrupted_or_silent_hold_server,
        spawn_scripted_live_server, spawn_slow_handshake_live_server,
    };
    use std::path::PathBuf;

    struct StaticSecretStore(Mutex<Option<String>>);

    impl SecretStore for StaticSecretStore {
        fn get_secret(&self, _key: SecretKey) -> Result<Option<String>, StorageError> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn set_secret(
            &self,
            _key: SecretKey,
            value: &str,
        ) -> Result<SecretStatus, StorageError> {
            *self.0.lock().unwrap() = Some(value.to_owned());
            Ok(SecretStatus {
                has_key: true,
                source: SecretSource::Memory,
                masked_hint: Some("AIza...mock".to_owned()),
            })
        }
        fn clear_secret(&self, _key: SecretKey) -> Result<(), StorageError> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
        fn status(&self, _key: SecretKey) -> Result<SecretStatus, StorageError> {
            let has = self.0.lock().unwrap().is_some();
            Ok(SecretStatus {
                has_key: has,
                source: if has {
                    SecretSource::Memory
                } else {
                    SecretSource::None
                },
                masked_hint: has.then(|| "AIza...mock".to_owned()),
            })
        }
    }

    struct TestFixture {
        dir: PathBuf,
        store: Arc<SqliteConversationStore>,
        _settings: Arc<JsonSettingsStore>,
        runtime: AgentRuntime,
        audio: Arc<AudioEngine>,
        coordinator: LiveCoordinator,
        fallbacks: Arc<Mutex<Vec<LiveFallbackHandoff>>>,
        ptt_resets: Arc<AtomicU64>,
        notices: Arc<Mutex<Vec<(String, String)>>>,
        shutdown: CancellationToken,
    }

    impl TestFixture {
        fn new(label: &str, rt_handle: &tokio::runtime::Handle) -> Self {
            Self::new_with_audio(label, rt_handle, Arc::new(AudioEngine::with_no_devices_for_test()))
        }

        fn new_with_audio(
            label: &str,
            rt_handle: &tokio::runtime::Handle,
            audio: Arc<AudioEngine>,
        ) -> Self {
            let nonce = LIVE_SEG_NONCE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "furifuri-live-coord-{label}-{}-{nonce}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();

            let store = Arc::new(SqliteConversationStore::open(dir.join("live.sqlite")).unwrap());
            store
                .create_conversation("conv-live-1", "Live Test", 1000)
                .unwrap();
            let settings = Arc::new(JsonSettingsStore::new(dir.join("settings.json")));
            let mut app_settings = AppSettings::default();
            app_settings.voice.voice_transport_mode = VoiceTransportMode::Live;
            app_settings.provider.force_direct = true;
            settings.save_settings(&app_settings).unwrap();

            let secrets: Arc<dyn SecretStore> = Arc::new(StaticSecretStore(Mutex::new(Some(
                "AIzaMockLiveTestKey123".into(),
            ))));
            let blobs = Arc::new(BlobStore::open(dir.join("blobs")).unwrap());
            let mock_llm = MockLlmProvider::new();
            mock_llm.push_text_reply("Cascade follow-up reply");

            let runtime = AgentRuntime::new(
                Arc::clone(&store) as Arc<dyn ConversationStore>,
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                Arc::clone(&secrets),
                blobs,
                Arc::new(mock_llm),
                Arc::new(ToolRegistry::new()),
                AgentRuntimeConfig::default(),
            );
            let fallbacks = Arc::new(Mutex::new(Vec::new()));
            let ptt_resets = Arc::new(AtomicU64::new(0));
            let notices = Arc::new(Mutex::new(Vec::new()));
            let shutdown = CancellationToken::new();

            let fb_clone = Arc::clone(&fallbacks);
            let reset_clone = Arc::clone(&ptt_resets);
            let notice_clone = Arc::clone(&notices);
            let notice_for_bus = Arc::clone(&notices);
            let task_bus = LiveTaskBus::new(
                runtime.clone(),
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                Some(Arc::clone(&store) as Arc<dyn MemoryStore>),
                Arc::new(move |code, msg| {
                    notice_for_bus.lock().unwrap().push((code, msg));
                }),
            );
            let coordinator = LiveCoordinator::spawn(
                rt_handle,
                LiveCoordinatorDeps {
                    runtime: runtime.clone(),
                    task_bus,
                    audio: Arc::clone(&audio),
                    capture_lifecycle_lock: Arc::new(Mutex::new(())),
                    settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
                    secrets,
                    memory_store: Some(Arc::clone(&store) as Arc<dyn MemoryStore>),
                    voice_mock_mode: Arc::new(AtomicBool::new(true)),
                    active_conversation_id: Arc::new(|| "conv-live-1".to_owned()),
                    on_reset_ptt: Arc::new(move || {
                        reset_clone.fetch_add(1, Ordering::AcqRel);
                    }),
                    on_restore_ptt_latch: Arc::new(|| true),
                    on_refresh_ptt_latch_keepalive: Arc::new(|| {}),
                    on_fallback: Arc::new(move |handoff| {
                        fb_clone.lock().unwrap().push(handoff);
                    }),
                    on_notice: Arc::new(move |code, msg| {
                        notice_clone.lock().unwrap().push((code, msg));
                    }),
                },
                shutdown.clone(),
            );

            Self {
                dir,
                store,
                _settings: settings,
                runtime,
                audio,
                coordinator,
                fallbacks,
                ptt_resets,
                notices,
                shutdown,
            }
        }
    }

    impl Drop for TestFixture {
        fn drop(&mut self) {
            self.shutdown.cancel();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn wait_until<F>(timeout: Duration, mut pred: F) -> bool
    where
        F: FnMut() -> bool,
    {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        pred()
    }

    fn test_rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("build test tokio runtime")
    }

    #[test]
    fn live_coordinator_hold_hands_free_barge_in_sleep_sqlite_and_fast_shutdown() {
        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_task) = spawn_scripted_live_server(0).await;

            let handle = tokio::runtime::Handle::current();
            let fx = TestFixture::new("e2e", &handle);
            fx.coordinator.set_endpoint_override(Some(ws_url));
            // Short test timers: 220ms idle sleep, 160ms hands-free silence, 60ms VAD hangover.
            fx.coordinator.set_timing_overrides(
                Some(Duration::from_millis(220)),
                Some(Duration::from_millis(160)),
                Some(Duration::from_millis(60)),
            );

            // 1. Hold mode turn: PttStarted -> HoldEngaged -> PCM -> PttEnded(false)
            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            assert!(fx.audio.is_playback_keepalive());
            assert_eq!(fx.audio.playout_jitter_ms(), DEFAULT_PLAYOUT_JITTER_MS);
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[120i16; 640], true, 0.2);
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(2), || !fx.coordinator.is_capturing_live()).await,
                "Hold release must immediately stop capture"
            );
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 1
                })
                .await,
                "Hold Live turn must persist into SQLite"
            );
            assert_eq!(
                fx.coordinator.resumption_handle().as_deref(),
                Some("resume-h-1")
            );

            // 2. Interleaved Cascade turn via AgentRuntime::send_turn -> must allocate ord = 2 with zero conflict!
            let cascade_handle = fx
                .runtime
                .send_turn(
                    "conv-live-1",
                    TurnInput::text("级联插话测试", InputProvenance::UserTyped),
                )
                .await
                .unwrap();
            cascade_handle.wait().await.unwrap();
            assert_eq!(fx.store.list_turns("conv-live-1").unwrap().len(), 2);

            // 3. Tap-to-Latch Hands-Free turn -> VAD speech -> hangover -> silence auto-exit (resets PTT!)
            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx.coordinator.on_ptt_latched();
            fx.coordinator.push_capture_frame(&[250i16; 640], true, 0.25);

            // Wait for VAD hangover (60ms) -> activityEnd -> server reply -> SQLite turn #3
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 3
                })
                .await,
                "Hands-Free Live turn must persist into SQLite"
            );

            // Continuous silence (160ms) must exit hands-free cleanly to warm Ready, stop mic, AND reset PTT!
            assert!(
                wait_until(Duration::from_secs(2), || {
                    !fx.coordinator.is_capturing_live()
                        && fx.ptt_resets.load(Ordering::Acquire) >= 1
                })
                .await,
                "Hands-free silence timeout must stop capture AND reset PttRuntime"
            );

            // 4. Idle sleep (220ms) must close WS, drop keepalive & jitter, keep resumption_handle, enter Sleeping!
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Sleeping
                })
                .await,
                "Idle timeout must transition Live to Sleeping"
            );
            assert!(
                !fx.audio.is_playback_keepalive(),
                "Sleeping must disable AEC3 playback keepalive"
            );
            assert_eq!(
                fx.audio.playout_jitter_ms(),
                0,
                "Sleeping must restore default 0ms jitter"
            );
            assert_eq!(
                fx.coordinator.resumption_handle().as_deref(),
                Some("resume-h-2"),
                "Sleeping must retain resumption handle for fast wake"
            );

            // Verify SQLite turn ordering and hands-free tainted_context invariant.
            let turns = fx.store.list_turns("conv-live-1").unwrap();
            assert_eq!(
                turns.iter().map(|t| t.ord).collect::<Vec<_>>(),
                vec![1, 2, 3]
            );
            assert_eq!(turns[0].status, TurnStatus::Completed);
            assert_eq!(turns[2].status, TurnStatus::Completed);
            let hf_items = fx.store.list_turn_items(&turns[2].id).unwrap();
            assert_eq!(hf_items.len(), 2);
            for item in hf_items {
                match item.decode_content().unwrap() {
                    ItemContent::Text {
                        tainted_context, ..
                    } => assert!(
                        tainted_context,
                        "Hands-Free Live turn items must be persisted with tainted_context = true"
                    ),
                    other => panic!("unexpected item: {other:?}"),
                }
            }

            // 5. Shutdown strictly <= 25ms.
            let t0 = Instant::now();
            fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            assert!(
                t0.elapsed() <= Duration::from_millis(35),
                "shutdown took too long: {:?}",
                t0.elapsed()
            );
            assert_eq!(fx.coordinator.state(), LiveSessionState::Disconnected);
            server_task.abort();
        });
    }

    /// [Required-3] Adversarial interleaving regression:
    /// Turn 1 speaking -> local barge-in + short Turn 2 (< 1 RTT) activityEnd ->
    /// server sends Turn 1 stale audio/caption + delayed Turn 1 interrupted: true ->
    /// server sends Turn 2 inputTranscription + Turn 2 audio + outputTranscription + turnComplete.
    /// Verifies 0 stale Turn 1 contamination, 0 lost Turn 2 transcripts/audio, and exact SQLite
    /// persistence of Turn 1 (`Interrupted`) and Turn 2 (`Completed`).
    #[test]
    fn required3_barge_in_delayed_interrupted_preserves_turn2_and_blocks_turn1_residual() {
        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_task) = spawn_barge_in_interleave_server().await;
            let handle = tokio::runtime::Handle::current();
            let fx = TestFixture::new("req3-barge-in", &handle);
            fx.coordinator.set_endpoint_override(Some(ws_url));

            // Turn 1: Hold -> speak -> release -> wait for Turn 1 Speaking.
            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[100i16; 640], true, 0.2);
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Speaking
                })
                .await
            );
            let epoch_before = fx.audio.playback_epoch();

            // Local barge-in + immediate short Turn 2 (< 1 RTT) finishing BEFORE server interrupted!
            fx.coordinator.on_ptt_started();
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[220i16; 640], true, 0.25);
            fx.coordinator.on_ptt_ended(false);

            // Wait for BOTH Turn 1 (Interrupted) and Turn 2 (Completed) to persist cleanly in SQLite!
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 2
                })
                .await,
                "both Turn 1 (Interrupted) and Turn 2 (Completed) must persist"
            );
            assert!(fx.audio.playback_epoch() > epoch_before);

            let turns = fx.store.list_turns("conv-live-1").unwrap();
            assert_eq!(turns[0].status, TurnStatus::Interrupted);
            assert_eq!(turns[1].status, TurnStatus::Completed);

            let t2_items = fx.store.list_turn_items(&turns[1].id).unwrap();
            assert_eq!(t2_items.len(), 2);
            let texts: Vec<String> = t2_items
                .iter()
                .map(|i| match i.decode_content().unwrap() {
                    ItemContent::Text { markdown, .. } => markdown,
                    other => panic!("unexpected: {other:?}"),
                })
                .collect();
            assert_eq!(texts[0], "第二轮短促打断");
            assert_eq!(texts[1], "第二轮完整回答");
            assert!(
                !texts[1].contains("旧轮残留垃圾"),
                "stale Turn 1 residual caption MUST NOT pollute Turn 2"
            );

            fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            server_task.abort();
        });
    }

    /// [Required-4] Adversarial slow-handshake regression:
    /// 1. Hold utterance spoken AND released during a 250ms `setupComplete` delay must replay
    ///    `activityStart -> audio -> activityEnd` without losing speech;
    /// 2. Silent Tap-to-Latch (`< 250ms`, zero VAD) during a slow handshake must NEVER send a
    ///    blind `activityStart` / `activityEnd`.
    #[test]
    fn required4_slow_handshake_preserves_hold_speech_and_skips_blind_silent_tap_activity() {
        let rt = test_rt();
        rt.block_on(async {
            // Case A: Hold completed during 250ms slow handshake -> zero audio lost!
            let (ws_url_a, frames_a, server_a) = spawn_slow_handshake_live_server(250).await;
            let handle = tokio::runtime::Handle::current();
            let fx_a = TestFixture::new("req4-slow-hold", &handle);
            fx_a.coordinator.set_endpoint_override(Some(ws_url_a));

            fx_a.coordinator.on_ptt_started();
            // Wait briefly for actor to enter Connecting & arm capturing_live.
            assert!(
                wait_until(Duration::from_secs(1), || fx_a.coordinator.is_capturing_live()).await
            );
            fx_a.coordinator.push_capture_frame(&[333i16; 640], true, 0.25);
            fx_a.coordinator.on_ptt_ended(false);

            // Handshake finishes ~250ms later -> must flush buffered audio and persist Turn 1!
            assert!(
                wait_until(Duration::from_secs(3), || {
                    fx_a.store.list_turns("conv-live-1").unwrap().len() == 1
                })
                .await,
                "Hold speech released during slow 250ms handshake must NOT be dropped"
            );
            {
                let recorded = frames_a.lock().unwrap();
                let saw_start = recorded
                    .iter()
                    .any(|v| v.pointer("/realtimeInput/activityStart").is_some());
                let saw_audio = recorded
                    .iter()
                    .any(|v| v.pointer("/realtimeInput/audio/data").is_some());
                let saw_end = recorded
                    .iter()
                    .any(|v| v.pointer("/realtimeInput/activityEnd").is_some());
                assert!(saw_start && saw_audio && saw_end);
            }
            fx_a.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            server_a.abort();

            // Case B: Silent Tap-to-Latch during slow 150ms handshake -> ZERO blind activityStart!
            let (ws_url_b, frames_b, server_b) = spawn_slow_handshake_live_server(150).await;
            let fx_b = TestFixture::new("req4-silent-tap", &handle);
            fx_b.coordinator.set_endpoint_override(Some(ws_url_b));
            fx_b.coordinator.set_timing_overrides(
                None,
                Some(Duration::from_millis(200)),
                Some(Duration::from_millis(60)),
            );

            fx_b.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(1), || fx_b.coordinator.is_capturing_live()).await
            );
            // Push silent frames (vad_active=false, rms=0.001) and tap-latch quickly.
            fx_b.coordinator
                .push_capture_frame(&[0i16; 320], false, 0.001);
            fx_b.coordinator.on_ptt_latched();

            // Wait until handshake finishes AND hands-free silence exits cleanly.
            assert!(
                wait_until(Duration::from_secs(2), || {
                    !fx_b.coordinator.is_capturing_live()
                        && fx_b.ptt_resets.load(Ordering::Acquire) >= 1
                })
                .await
            );
            {
                let recorded = frames_b.lock().unwrap();
                assert!(
                    !recorded
                        .iter()
                        .any(|v| v.pointer("/realtimeInput/activityStart").is_some()),
                    "silent Tap-to-Latch must NEVER send blind activityStart"
                );
                assert!(
                    !recorded
                        .iter()
                        .any(|v| v.pointer("/realtimeInput/activityEnd").is_some()),
                    "silent Tap-to-Latch must NEVER send blind activityEnd"
                );
            }
            assert_eq!(fx_b.store.list_turns("conv-live-1").unwrap().len(), 0);
            fx_b.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            server_b.abort();
        });
    }

    /// [Required-4 & Required-5] Connection failure hands off buffered speech losslessly to
    /// Cascade, releases keepalive/jitter, and `StopSpeech` / `InterruptTurn` / `SettingsUpdated(Cascade)`
    /// cleanly reset `PttRuntime`, clear playback, and restore default audio/axes state.
    #[test]
    fn live_coordinator_fallback_handoff_and_mode_switch_reset_ptt_and_audio_state() {
        let rt = test_rt();
        rt.block_on(async {
            // 1. Unreachable endpoint during Hold with buffered PCM -> lossless handoff + 0ms jitter!
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let closed_addr = listener.local_addr().unwrap();
            drop(listener);

            let handle = tokio::runtime::Handle::current();
            let fx = TestFixture::new("fallback", &handle);
            fx.coordinator
                .set_endpoint_override(Some(format!("ws://{closed_addr}/ws/dead")));

            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(1), || fx.coordinator.is_capturing_live()
                    || fx.coordinator.is_in_fallback())
                .await
            );
            fx.coordinator.push_capture_frame(&[444i16; 320], true, 0.2);

            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Fallback
                })
                .await,
                "unreachable endpoint must transition LiveCoordinator into Fallback"
            );
            assert!(fx.coordinator.is_in_fallback());
            assert!(!fx.audio.is_playback_keepalive());
            assert_eq!(fx.audio.playout_jitter_ms(), 0);
            {
                let fbs = fx.fallbacks.lock().unwrap();
                assert_eq!(fbs.len(), 1);
                assert!(fbs[0].still_capturing);
            }
            assert!(
                fx.notices
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(code, _)| code == "live_fallback_cascade")
            );
            fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;

            // 2. Active Hands-Free -> `SettingsUpdated(Cascade)` & `InterruptTurn` reset PTT,
            //    clear playback, reset jitter=0, keepalive=false, and axes -> Off/Silent.
            let (ws_url, server_task) = spawn_scripted_live_server(500).await;
            let fx2 = TestFixture::new("req5-sync", &handle);
            fx2.coordinator.set_endpoint_override(Some(ws_url));
            fx2.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx2.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx2.coordinator.on_ptt_latched();
            assert_eq!(fx2.audio.playout_jitter_ms(), DEFAULT_PLAYOUT_JITTER_MS);

            // InterruptTurn exits hands-free & resets PTT!
            fx2.coordinator.on_interrupt_turn();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    !fx2.coordinator.is_capturing_live()
                        && fx2.ptt_resets.load(Ordering::Acquire) == 1
                })
                .await
            );
            assert_eq!(fx2.runtime.state_axes().input, InputAxis::Off);

            // Re-enter hands-free, then switch settings Live -> Cascade -> full cleanup!
            fx2.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx2.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx2.coordinator.on_ptt_latched();
            let epoch_before_switch = fx2.audio.playback_epoch();
            let mut cascade_settings = AppSettings::default();
            cascade_settings.voice.voice_transport_mode = VoiceTransportMode::Cascade;
            fx2.coordinator.on_settings_updated(cascade_settings);

            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx2.coordinator.state() == LiveSessionState::Disconnected
                        && !fx2.audio.is_playback_keepalive()
                        && fx2.audio.playout_jitter_ms() == 0
                        && fx2.audio.playback_epoch() > epoch_before_switch
                        && fx2.ptt_resets.load(Ordering::Acquire) >= 2
                })
                .await,
                "Live -> Cascade switch must disconnect, clear playback, reset jitter/keepalive/PTT"
            );
            assert_eq!(fx2.runtime.state_axes().input, InputAxis::Off);
            assert_eq!(fx2.runtime.state_axes().speech, SpeechAxis::Silent);

            fx2.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            server_task.abort();
        });
    }

    /// [Required-5] Real `PttRuntime` integration test: after hands-free silence auto-exit,
    /// `PttRuntime` is cleanly reset to `Idle` and the next physical PTT press emits `Started`
    /// rather than being swallowed by a stale `Latched` state.
    #[test]
    fn required5_hands_free_silence_exit_resets_real_ptt_runtime_for_next_press() {
        use furifuri_ptt::{CancelReason, PttConfig, PttEvent, PttRuntime, PttState};
        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_task) = spawn_scripted_live_server(0).await;
            let ptt = Arc::new(PttRuntime::new(PttConfig::default()));
            let started_count = Arc::new(AtomicU64::new(0));

            let nonce = LIVE_SEG_NONCE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "furifuri-live-coord-ptt-sync-{}-{nonce}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();

            let store = Arc::new(SqliteConversationStore::open(dir.join("live.sqlite")).unwrap());
            store.create_conversation("conv-ptt", "PTT", 1000).unwrap();
            let settings = Arc::new(JsonSettingsStore::new(dir.join("settings.json")));
            let mut app_settings = AppSettings::default();
            app_settings.voice.voice_transport_mode = VoiceTransportMode::Live;
            app_settings.provider.force_direct = true;
            settings.save_settings(&app_settings).unwrap();
            let secrets: Arc<dyn SecretStore> = Arc::new(StaticSecretStore(Mutex::new(Some(
                "AIzaMockPttSyncKey".into(),
            ))));
            let blobs = Arc::new(BlobStore::open(dir.join("blobs")).unwrap());
            let runtime = AgentRuntime::new(
                Arc::clone(&store) as Arc<dyn ConversationStore>,
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                Arc::clone(&secrets),
                blobs,
                Arc::new(MockLlmProvider::new()),
                Arc::new(ToolRegistry::new()),
                AgentRuntimeConfig::default(),
            );
            let audio = Arc::new(AudioEngine::with_no_devices_for_test());
            let shutdown = CancellationToken::new();

            let ptt_for_reset = Arc::clone(&ptt);
            let task_bus = LiveTaskBus::new(
                runtime.clone(),
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                None,
                Arc::new(|_, _| {}),
            );
            let coordinator = Arc::new(LiveCoordinator::spawn(
                &tokio::runtime::Handle::current(),
                LiveCoordinatorDeps {
                    runtime,
                    task_bus,
                    audio,
                    capture_lifecycle_lock: Arc::new(Mutex::new(())),
                    settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
                    secrets,
                    memory_store: None,
                    voice_mock_mode: Arc::new(AtomicBool::new(true)),
                    active_conversation_id: Arc::new(|| "conv-ptt".to_owned()),
                    on_reset_ptt: Arc::new(move || {
                        let _ = ptt_for_reset.cancel(CancelReason::ExplicitCancel);
                    }),
                    on_restore_ptt_latch: Arc::new(|| true),
                    on_refresh_ptt_latch_keepalive: Arc::new(|| {}),
                    on_fallback: Arc::new(|_| {}),
                    on_notice: Arc::new(|_, _| {}),
                },
                shutdown.clone(),
            ));
            coordinator.set_endpoint_override(Some(ws_url));
            coordinator.set_timing_overrides(
                None,
                Some(Duration::from_millis(120)),
                Some(Duration::from_millis(50)),
            );

            let coord_sub = Arc::clone(&coordinator);
            let started_sub = Arc::clone(&started_count);
            let sub_id = ptt.subscribe(Arc::new(move |ev| match ev {
                PttEvent::Started { .. } => {
                    started_sub.fetch_add(1, Ordering::AcqRel);
                    coord_sub.on_ptt_started();
                }
                PttEvent::Latched { .. } => coord_sub.on_ptt_latched(),
                PttEvent::Ended { mode, .. } => {
                    coord_sub.on_ptt_ended(mode == furifuri_ptt::PttSessionMode::TapToLatch);
                }
                PttEvent::Cancelled { .. } => coord_sub.on_ptt_cancelled(),
                _ => {}
            }));

            // Short tap (< 250ms) -> enters Latched hands-free!
            ptt.simulate_key_down();
            tokio::time::sleep(Duration::from_millis(30)).await;
            ptt.simulate_key_up();
            assert_eq!(ptt.snapshot().state, PttState::Latched);
            assert_eq!(started_count.load(Ordering::Acquire), 1);

            // Wait for 120ms silence exit -> PttRuntime MUST automatically return to Idle!
            assert!(
                wait_until(Duration::from_secs(2), || {
                    ptt.snapshot().state == PttState::Idle && !coordinator.is_capturing_live()
                })
                .await,
                "18s silence exit must reset PttRuntime from Latched back to Idle"
            );

            // Next physical PTT press MUST emit a fresh `PttEvent::Started` (#2)!
            ptt.simulate_key_down();
            assert_eq!(started_count.load(Ordering::Acquire), 2);
            let _ = ptt.cancel(CancelReason::ExplicitCancel);

            ptt.unsubscribe(sub_id);
            coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            shutdown.cancel();
            server_task.abort();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// [Required-R2-1 Case A] Server NEVER sends `interrupted: true` after local barge-in —
    /// directly emits Turn 2 `inputTranscription` + audio + `outputTranscription` + `turnComplete`.
    /// Verifies Turn 1 persists as `Interrupted`, Turn 2 completes cleanly (zero black-holing),
    /// and Turn 3 also completes with zero cascading deadlock!
    #[test]
    fn required_r2_1_no_interrupted_from_server_does_not_deadlock_turn2_or_turn3() {
        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_task) =
                spawn_r2_no_interrupted_or_silent_hold_server(false).await;
            let handle = tokio::runtime::Handle::current();
            let fx = TestFixture::new("r2-no-interrupted", &handle);
            fx.coordinator.set_endpoint_override(Some(ws_url));

            // Turn 1: Hold -> speak -> release -> wait for Speaking (server never sends turnComplete).
            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[150i16; 640], true, 0.2);
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Speaking
                })
                .await
            );

            // Turn 2: Local barge-in -> server skips `interrupted: true` and directly returns Turn 2!
            fx.coordinator.on_ptt_started();
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[260i16; 640], true, 0.25);
            fx.coordinator.on_ptt_ended(false);

            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 2
                })
                .await,
                "Turn 2 must NOT be black-holed when server omits interrupted: true"
            );

            // Turn 3: Normal follow-up turn must also succeed without any poisoned server_turn_in_flight!
            fx.coordinator.on_ptt_started();
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[310i16; 640], true, 0.25);
            fx.coordinator.on_ptt_ended(false);

            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 3
                })
                .await,
                "Turn 3 must complete cleanly with zero cascading silence deadlock"
            );

            let turns = fx.store.list_turns("conv-live-1").unwrap();
            assert_eq!(turns[0].status, TurnStatus::Interrupted);
            assert_eq!(turns[1].status, TurnStatus::Completed);
            assert_eq!(turns[2].status, TurnStatus::Completed);

            let extract_texts = |turn_id: &str| -> Vec<String> {
                fx.store
                    .list_turn_items(turn_id)
                    .unwrap()
                    .into_iter()
                    .map(|i| match i.decode_content().unwrap() {
                        ItemContent::Text { markdown, .. } => markdown,
                        other => panic!("unexpected item: {other:?}"),
                    })
                    .collect()
            };
            assert_eq!(extract_texts(&turns[1].id), vec!["第2轮直出", "第2轮完整回复"]);
            assert_eq!(extract_texts(&turns[2].id), vec!["第3轮直出", "第3轮完整回复"]);

            fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            server_task.abort();
        });
    }

    /// [Required-R2-1 Case B] Silent Hold (`>= 250ms`, server emits zero reply) released, then
    /// user presses PTT again for a normal Turn 2 question -> MUST NOT falsely trigger barge-in
    /// or deadlock Turn 2!
    #[test]
    fn required_r2_1_silent_hold_release_does_not_deadlock_next_turn() {
        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_task) =
                spawn_r2_no_interrupted_or_silent_hold_server(true).await;
            let handle = tokio::runtime::Handle::current();
            let fx = TestFixture::new("r2-silent-hold", &handle);
            fx.coordinator.set_endpoint_override(Some(ws_url));

            // Turn 1: Silent Hold >= 250ms -> server sends zero output.
            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[0i16; 640], false, 0.001);
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(1), || {
                    fx.coordinator.state() == LiveSessionState::Ready
                })
                .await
            );
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert_eq!(fx.store.list_turns("conv-live-1").unwrap().len(), 0);

            // Turn 2: Real spoken question -> MUST NOT trigger false barge-in or silence deadlock!
            fx.coordinator.on_ptt_started();
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[400i16; 640], true, 0.25);
            fx.coordinator.on_ptt_ended(false);

            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 1
                })
                .await,
                "Turn 2 after silent Hold release must complete cleanly without silence deadlock"
            );
            let turns = fx.store.list_turns("conv-live-1").unwrap();
            assert_eq!(turns[0].status, TurnStatus::Completed);
            let texts: Vec<String> = fx
                .store
                .list_turn_items(&turns[0].id)
                .unwrap()
                .into_iter()
                .map(|i| match i.decode_content().unwrap() {
                    ItemContent::Text { markdown, .. } => markdown,
                    other => panic!("unexpected item: {other:?}"),
                })
                .collect();
            assert_eq!(texts, vec!["静音松手后的正常提问", "正常收到并回复"]);

            fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            server_task.abort();
        });
    }

    /// [Required-R2-2] Verifies:
    /// 1. `trigger_fallback` with an active turn emits `AgentEvent::DraftCancelled`, AND when the
    ///    user already released Hold before handshake failed, `handoff.utterance_ended == true && !handoff.still_capturing`
    ///    (so `AgentHost` passes `open_hw_capture: false` with zero hardware mic open);
    /// 2. Guarded `on_reset_ptt` resets `PttRuntime` from `Latched` -> `Idle` WITHOUT reentering
    ///    `LiveCommand::PttCancelled`, so an in-flight hands-free turn waiting for server reply is
    ///    NEVER cancelled!
    #[test]
    fn required_r2_2_fallback_emits_draft_cancelled_and_reset_ptt_never_reenters_cancel() {
        use furifuri_ptt::{CancelReason, PttConfig, PttEvent, PttRuntime, PttState};
        let rt = test_rt();
        rt.block_on(async {
            // Part A: `trigger_fallback` emits `DraftCancelled` & ended Hold handoff sets
            // `utterance_ended = true, still_capturing = false` (so Cascade skips hw mic open).
            // Accept TCP and hold for 120ms before closing so `on_ptt_ended(false)` deterministically
            // arrives while the async Live handshake is still in progress!
            let slow_fail_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let slow_fail_addr = slow_fail_listener.local_addr().unwrap();
            let slow_fail_server = tokio::spawn(async move {
                if let Ok((sock, _)) = slow_fail_listener.accept().await {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    drop(sock);
                }
            });

            let handle = tokio::runtime::Handle::current();
            let fx = TestFixture::new("r2-draft-cancel", &handle);
            fx.coordinator
                .set_endpoint_override(Some(format!("ws://{slow_fail_addr}/ws/fail-late")));
            let mut ev_rx = fx.runtime.subscribe_conversation_events();

            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(1), || {
                    fx.coordinator.is_capturing_live()
                })
                .await
            );
            fx.coordinator.push_capture_frame(&[500i16; 320], true, 0.2);
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(1), || {
                    !fx.coordinator.is_capturing_live()
                })
                .await
            );

            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Fallback
                })
                .await
            );

            let mut saw_draft_cancelled = false;
            while let Ok(env) = ev_rx.try_recv() {
                if matches!(env.event, AgentEvent::DraftCancelled { .. }) {
                    saw_draft_cancelled = true;
                }
            }
            assert!(
                saw_draft_cancelled,
                "trigger_fallback dropping a non-empty active_turn MUST emit AgentEvent::DraftCancelled"
            );
            {
                let fbs = fx.fallbacks.lock().unwrap();
                assert_eq!(fbs.len(), 1);
                assert!(
                    fbs[0].utterance_ended,
                    "ended Hold fallback must set utterance_ended = true"
                );
                assert!(
                    !fbs[0].still_capturing,
                    "ended Hold fallback must signal still_capturing = false so Cascade skips hw mic open"
                );
                assert_eq!(
                    fbs[0].buffered_pcm_16k.len(),
                    320,
                    "ended Hold fallback must losslessly hand off buffered PCM"
                );
            }
            fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            slow_fail_server.abort();

            // Part B: Hands-free silence timeout calls `on_reset_ptt` while Turn 1 is awaiting
            // delayed server reply -> suppression guard prevents reentrant `PttCancelled`, so
            // `PttRuntime` resets to `Idle` AND Turn 1 STILL completes as `Completed`!
            let (ws_url, server_task) = spawn_scripted_live_server(220).await;
            let ptt = Arc::new(PttRuntime::new(PttConfig::default()));
            let suppress_cancel = Arc::new(AtomicBool::new(false));
            let reentrant_cancels = Arc::new(AtomicU64::new(0));

            let nonce = LIVE_SEG_NONCE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "furifuri-live-coord-r2-reenter-{}-{nonce}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();

            let store = Arc::new(SqliteConversationStore::open(dir.join("live.sqlite")).unwrap());
            store
                .create_conversation("conv-r2-hf", "HF Reenter", 1000)
                .unwrap();
            let settings = Arc::new(JsonSettingsStore::new(dir.join("settings.json")));
            let mut app_settings = AppSettings::default();
            app_settings.voice.voice_transport_mode = VoiceTransportMode::Live;
            app_settings.provider.force_direct = true;
            settings.save_settings(&app_settings).unwrap();
            let secrets: Arc<dyn SecretStore> = Arc::new(StaticSecretStore(Mutex::new(Some(
                "AIzaMockR2ReenterKey".into(),
            ))));
            let blobs = Arc::new(BlobStore::open(dir.join("blobs")).unwrap());
            let runtime = AgentRuntime::new(
                Arc::clone(&store) as Arc<dyn ConversationStore>,
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                Arc::clone(&secrets),
                blobs,
                Arc::new(MockLlmProvider::new()),
                Arc::new(ToolRegistry::new()),
                AgentRuntimeConfig::default(),
            );
            let audio = Arc::new(AudioEngine::with_no_devices_for_test());
            let shutdown = CancellationToken::new();

            let ptt_reset = Arc::clone(&ptt);
            let suppress_reset = Arc::clone(&suppress_cancel);
            let task_bus = LiveTaskBus::new(
                runtime.clone(),
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                None,
                Arc::new(|_, _| {}),
            );
            let coordinator = Arc::new(LiveCoordinator::spawn(
                &tokio::runtime::Handle::current(),
                LiveCoordinatorDeps {
                    runtime,
                    task_bus,
                    audio,
                    capture_lifecycle_lock: Arc::new(Mutex::new(())),
                    settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
                    secrets,
                    memory_store: None,
                    voice_mock_mode: Arc::new(AtomicBool::new(true)),
                    active_conversation_id: Arc::new(|| "conv-r2-hf".to_owned()),
                    on_reset_ptt: Arc::new(move || {
                        suppress_reset.store(true, Ordering::Release);
                        let _ = ptt_reset.cancel(CancelReason::ExplicitCancel);
                        suppress_reset.store(false, Ordering::Release);
                    }),
                    on_restore_ptt_latch: Arc::new(|| true),
                    on_refresh_ptt_latch_keepalive: Arc::new(|| {}),
                    on_fallback: Arc::new(|_| {}),
                    on_notice: Arc::new(|_, _| {}),
                },
                shutdown.clone(),
            ));
            coordinator.set_endpoint_override(Some(ws_url));
            // VAD hangover 50ms -> sends activityEnd; hands-free silence 120ms -> calls on_reset_ptt
            // BEFORE the server's 220ms delayed reply arrives!
            coordinator.set_timing_overrides(
                None,
                Some(Duration::from_millis(120)),
                Some(Duration::from_millis(50)),
            );

            let coord_sub = Arc::clone(&coordinator);
            let suppress_sub = Arc::clone(&suppress_cancel);
            let reenter_sub = Arc::clone(&reentrant_cancels);
            let sub_id = ptt.subscribe(Arc::new(move |ev| match ev {
                PttEvent::Started { .. } => coord_sub.on_ptt_started(),
                PttEvent::Latched { .. } => coord_sub.on_ptt_latched(),
                PttEvent::Ended { mode, .. } => {
                    coord_sub.on_ptt_ended(mode == furifuri_ptt::PttSessionMode::TapToLatch);
                }
                PttEvent::Cancelled { .. } => {
                    if suppress_sub.load(Ordering::Acquire) {
                        return;
                    }
                    reenter_sub.fetch_add(1, Ordering::AcqRel);
                    coord_sub.on_ptt_cancelled();
                }
                _ => {}
            }));

            // Short tap -> Latched hands-free, wait for Listening, speak one phrase!
            ptt.simulate_key_down();
            tokio::time::sleep(Duration::from_millis(25)).await;
            ptt.simulate_key_up();
            assert_eq!(ptt.snapshot().state, PttState::Latched);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            coordinator.push_capture_frame(&[280i16; 640], true, 0.25);

            // Silence timeout (120ms) fires while server reply (220ms) is in flight -> resets PttRuntime!
            assert!(
                wait_until(Duration::from_secs(2), || {
                    ptt.snapshot().state == PttState::Idle && !coordinator.is_capturing_live()
                })
                .await
            );
            // Server's 220ms reply MUST still complete Turn 1 as `Completed` with ZERO reentrant cancels!
            assert!(
                wait_until(Duration::from_secs(2), || {
                    store.list_turns("conv-r2-hf").unwrap().len() == 1
                })
                .await,
                "hands-free turn awaiting server reply must NOT be cancelled by on_reset_ptt"
            );
            assert_eq!(
                reentrant_cancels.load(Ordering::Acquire),
                0,
                "on_reset_ptt must NEVER forward a spurious PttCancelled back into LiveCoordinator"
            );
            let turns = store.list_turns("conv-r2-hf").unwrap();
            assert_eq!(turns[0].status, TurnStatus::Completed);

            ptt.unsubscribe(sub_id);
            coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            shutdown.cancel();
            server_task.abort();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// M5-PR2a End-to-End Mock Live WS Test:
    /// 1. Validates `setup.tools` registers all 4 safe Live tools (`delegate_task` = `NON_BLOCKING`,
    ///    `task_status` / `cancel_task` / `recall_user_memories` = `BLOCKING`) & `systemInstruction`;
    /// 2. User Utterance #1 triggers `delegate_task` (Task A, `requires_gui = true`) asynchronously
    ///    while User Utterance #2 (Task B) completes a concurrent chat turn with Live;
    /// 3. Task A finishes -> `BackgroundTasks` projection updates (`Completed`), SQLite persists
    ///    all turns + completion summary card with monotonic `ord`, and Live WS receives
    ///    `toolResponse(id="call-bg-a", scheduling="WHEN_IDLE")`;
    /// 4. Server simulates model self-excitation (`delegate_task` after `toolResponse`) -> Rust
    ///    blocks it with `SILENT` `self_excitation_blocked`, then server emits proactive summary!
    #[test]
    fn m5_pr2a_e2e_async_delegation_concurrent_chat_when_idle_and_anti_self_excitation() {
        use furifuri_agent::{AgentTool, MockStep, MockStreamChunk, ToolContext, ToolOutput};
        use furifuri_core::{BackgroundTaskStatus, CancelPolicy};
        use furifuri_voice::gemini_live::test_mock_server::spawn_m5_pr2a_delegation_e2e_server;
        use serde_json::{Value, json};
        use std::future::Future;
        use std::pin::Pin;

        struct SlowCalcGuiTool;
        impl AgentTool for SlowCalcGuiTool {
            fn name(&self) -> &str {
                "calc_gui_sim"
            }
            fn description(&self) -> &str {
                "Simulated GUI calculator tool."
            }
            fn parameters_schema(&self) -> Value {
                json!({"type": "object", "properties": {}})
            }
            fn cancel_policy(&self) -> CancelPolicy {
                CancelPolicy::Abortable
            }
            fn requires_gui_lease(&self) -> bool {
                true
            }
            fn execute<'a>(
                &'a self,
                _args: Value,
                _ctx: ToolContext,
            ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, furifuri_agent::AgentError>> + Send + 'a>>
            {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(180)).await;
                    Ok(ToolOutput::ok(json!({ "result": "42" })))
                })
            }
        }

        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, recording, server_task) = spawn_m5_pr2a_delegation_e2e_server().await;
            let nonce = LIVE_SEG_NONCE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "furifuri-m5-pr2a-e2e-{}-{nonce}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();

            let store = Arc::new(SqliteConversationStore::open(dir.join("e2e.sqlite")).unwrap());
            store
                .create_conversation("conv-e2e-bus", "M5-PR2a E2E", 1000)
                .unwrap();
            let settings = Arc::new(JsonSettingsStore::new(dir.join("settings.json")));
            let mut app_settings = AppSettings::default();
            app_settings.voice.voice_transport_mode = VoiceTransportMode::Live;
            app_settings.provider.force_direct = true;
            settings.save_settings(&app_settings).unwrap();

            let secrets: Arc<dyn SecretStore> = Arc::new(StaticSecretStore(Mutex::new(Some(
                "AIzaMockLiveE2eKey123".into(),
            ))));
            let blobs = Arc::new(BlobStore::open(dir.join("blobs")).unwrap());
            let mock_llm = MockLlmProvider::new();
            // Thinker step for Task A: invoke slow GUI tool (180ms), then produce final summary!
            mock_llm.push_step(MockStep::new(vec![MockStreamChunk::function_call(
                "thinker-c1",
                "calc_gui_sim",
                json!({}),
                None,
            )]));
            mock_llm.push_text_reply("计算器已完成计算，结果是 42。");

            let mut registry = ToolRegistry::new();
            registry.register(Arc::new(SlowCalcGuiTool));

            let runtime = AgentRuntime::new(
                Arc::clone(&store) as Arc<dyn ConversationStore>,
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                Arc::clone(&secrets),
                blobs,
                Arc::new(mock_llm),
                Arc::new(registry),
                AgentRuntimeConfig::default(),
            );
            let audio = Arc::new(AudioEngine::with_no_devices_for_test());
            let shutdown = CancellationToken::new();
            let task_bus = LiveTaskBus::new(
                runtime.clone(),
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                Some(Arc::clone(&store) as Arc<dyn MemoryStore>),
                Arc::new(|_, _| {}),
            );
            let coordinator = LiveCoordinator::spawn(
                &tokio::runtime::Handle::current(),
                LiveCoordinatorDeps {
                    runtime: runtime.clone(),
                    task_bus: task_bus.clone(),
                    audio,
                    capture_lifecycle_lock: Arc::new(Mutex::new(())),
                    settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
                    secrets,
                    memory_store: Some(Arc::clone(&store) as Arc<dyn MemoryStore>),
                    voice_mock_mode: Arc::new(AtomicBool::new(true)),
                    active_conversation_id: Arc::new(|| "conv-e2e-bus".to_owned()),
                    on_reset_ptt: Arc::new(|| {}),
                    on_restore_ptt_latch: Arc::new(|| true),
                    on_refresh_ptt_latch_keepalive: Arc::new(|| {}),
                    on_fallback: Arc::new(|_| {}),
                    on_notice: Arc::new(|_, _| {}),
                },
                shutdown.clone(),
            );
            coordinator.set_endpoint_override(Some(ws_url));

            // 1. Utterance #1 -> triggers Task A (`delegate_task`, requires_gui=true)
            coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            coordinator.on_ptt_hold_engaged();
            coordinator.push_capture_frame(&[200i16; 640], true, 0.22);
            coordinator.on_ptt_ended(false);

            // Wait until Task A is queued/running in LiveTaskBus!
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.task_bus().active_task_count() == 1
                })
                .await,
                "Task A must be active in LiveTaskBus"
            );

            // Verify setup frame declared all 4 safe Live tools and system guidance.
            {
                let rec = recording.lock().unwrap();
                let setup = rec.setup_frame.as_ref().expect("setup frame recorded");
                let decls = setup
                    .pointer("/setup/tools/0/functionDeclarations")
                    .and_then(Value::as_array)
                    .expect("functionDeclarations present in setup");
                assert_eq!(decls.len(), 4);
                assert_eq!(decls[0]["name"], json!("delegate_task"));
                assert_eq!(decls[0]["behavior"], json!("NON_BLOCKING"));
                let sys_text = setup
                    .pointer("/setup/systemInstruction/parts/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                assert!(sys_text.contains("delegate_task"));
                assert!(sys_text.contains("requires_gui"));
            }

            // 2. Utterance #2 (Task B) — concurrent chat while Task A is STILL running!
            coordinator.on_ptt_started();
            coordinator.on_ptt_hold_engaged();
            coordinator.push_capture_frame(&[240i16; 640], true, 0.25);
            coordinator.on_ptt_ended(false);

            // Wait for BOTH toolResponse(WHEN_IDLE for Task A) AND self-excitation block
            // AND proactive spoken announcement turn!
            assert!(
                wait_until(Duration::from_secs(4), || {
                    let rec = recording.lock().unwrap();
                    rec.tool_responses.len() >= 2 && coordinator.task_bus().active_task_count() == 0
                })
                .await,
                "expected WHEN_IDLE toolResponse + SILENT self-excitation block"
            );

            // Verify recorded toolResponses on the wire.
            {
                let rec = recording.lock().unwrap();
                let first_fr = &rec.tool_responses[0]["toolResponse"]["functionResponses"][0];
                assert_eq!(first_fr["id"], json!("call-bg-a"));
                assert_eq!(first_fr["name"], json!("delegate_task"));
                assert_eq!(first_fr["scheduling"], json!("WHEN_IDLE"));
                assert_eq!(first_fr["response"]["ok"], json!(true));
                assert!(
                    first_fr["response"]["summary"]
                        .as_str()
                        .unwrap_or("")
                        .contains("42")
                );

                let second_fr = &rec.tool_responses[1]["toolResponse"]["functionResponses"][0];
                assert_eq!(second_fr["id"], json!("call-self-excite"));
                assert_eq!(second_fr["scheduling"], json!("SILENT"));
                assert_eq!(
                    second_fr["response"]["error"],
                    json!("self_excitation_blocked")
                );
            }

            // Verify BackgroundTasks snapshot reached Completed with summary.
            let snaps = coordinator.task_bus().list_snapshots();
            assert_eq!(snaps.len(), 1);
            assert_eq!(snaps[0].status, BackgroundTaskStatus::Completed);
            assert!(snaps[0].summary.as_deref().unwrap_or("").contains("42"));

            // Wait for proactive spoken announcement turn to persist into SQLite cleanly.
            assert!(
                wait_until(Duration::from_secs(2), || {
                    store
                        .list_turns("conv-e2e-bus")
                        .unwrap()
                        .iter()
                        .any(|t| t.id.starts_with("bg-summary-"))
                        && store.list_turns("conv-e2e-bus").unwrap().len() >= 5
                })
                .await,
                "SQLite must persist Live turns, Task A turn, summary card, and proactive announcement"
            );

            // Verify strictly monotonic unique `ord` across all interleaved turns!
            let turns = store.list_turns("conv-e2e-bus").unwrap();
            let ords: Vec<u64> = turns.iter().map(|t| t.ord).collect();
            for pair in ords.windows(2) {
                assert!(
                    pair[1] > pair[0],
                    "turn ords must be strictly increasing with zero collisions: {ords:?}"
                );
            }

            coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            shutdown.cancel();
            server_task.abort();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// M5-PR2a Required-1 Adversarial Regression:
    /// 1. Barge-in window stale `InputTranscription("旧轮残留原话")` arriving BEFORE Turn 2 uplink
    ///    must be dropped completely and NEVER pollute Turn 2's `raw_user_transcript` or bump
    ///    `user_utterance_seq`;
    /// 2. Pure silent Hold (`&[0i16; 640]`, `vad_active=false`, `rms=0.0`) release MUST NOT
    ///    increment `user_utterance_seq`;
    /// 3. Single-frame 10ms transient noise (`160` samples < `480`) in Hands-Free mode MUST NOT
    ///    increment `user_utterance_seq`.
    #[test]
    fn required1_barge_in_drops_stale_input_transcription_and_silent_hold_does_not_bump_utterance_seq()
    {
        use furifuri_voice::gemini_live::test_mock_server::spawn_m5_pr2a_r1_barge_in_stale_input_server;

        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_task) = spawn_m5_pr2a_r1_barge_in_stale_input_server().await;
            let handle = tokio::runtime::Handle::current();
            let fx = TestFixture::new("m5-r1-guard", &handle);
            fx.coordinator.set_endpoint_override(Some(ws_url));
            fx.coordinator.set_timing_overrides(
                None,
                Some(Duration::from_secs(5)),
                Some(Duration::from_millis(50)),
            );

            // 1. Pure silent Hold (all-zero PCM, rms=0.0, vad=false) -> MUST NOT bump user_utterance_seq!
            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Listening
                        && fx.coordinator.is_capturing_live()
                })
                .await
            );
            fx.coordinator.on_ptt_hold_engaged();
            tokio::time::sleep(Duration::from_millis(20)).await;
            fx.coordinator.push_capture_frame(&[0i16; 640], false, 0.0);
            tokio::time::sleep(Duration::from_millis(30)).await;
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(2), || !fx.coordinator.is_capturing_live()).await
            );
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert_eq!(
                fx.coordinator.task_bus().user_utterance_seq(),
                0,
                "pure silent Hold (rms == 0.0) MUST NOT increment user_utterance_seq"
            );

            // 2. Single-frame 10ms transient click in Hands-Free (160 samples < 480) -> MUST NOT bump!
            fx.coordinator.on_ptt_started();
            fx.coordinator.on_ptt_latched();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.is_capturing_live()
                        && fx.coordinator.active_mode.load(Ordering::Acquire) == MODE_HANDS_FREE
                })
                .await
            );
            fx.coordinator.push_capture_frame(&[300i16; 160], false, 0.08);
            // Wait for 50ms VAD hangover to emit activityEnd.
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert_eq!(
                fx.coordinator.task_bus().user_utterance_seq(),
                0,
                "10ms single-frame transient click in Hands-Free MUST NOT increment user_utterance_seq"
            );
            fx.coordinator.on_ptt_ended(true);
            assert!(
                wait_until(Duration::from_secs(2), || !fx.coordinator.is_capturing_live()).await
            );

            // 3. Real Turn 1 speech -> enters Speaking -> barge-in starts Turn 2 (activityStart triggers
            //    stale Turn 1 InputTranscription("旧轮残留原话") BEFORE Turn 2 sends uplink!)
            fx.coordinator.on_ptt_started();
            fx.coordinator.on_ptt_hold_engaged();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.is_capturing_live()
                        && fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx.coordinator.push_capture_frame(&[400i16; 640], true, 0.25);
            tokio::time::sleep(Duration::from_millis(30)).await;
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Speaking
                })
                .await
            );
            let seq_after_t1 = fx.coordinator.task_bus().user_utterance_seq();
            assert_eq!(seq_after_t1, 1);

            // Local barge-in: send activityStart ONLY (no audio yet) -> wait briefly for server's
            // stale Turn 1 InputTranscription("旧轮残留原话") to arrive and be DROPPED!
            fx.coordinator.on_ptt_started();
            fx.coordinator.on_ptt_hold_engaged();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.is_capturing_live()
                        && fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert_eq!(
                fx.coordinator.task_bus().raw_user_transcript(),
                "",
                "stale Turn 1 InputTranscription during barge-in window MUST be dropped"
            );
            assert_eq!(
                fx.coordinator.task_bus().user_utterance_seq(),
                1,
                "stale Turn 1 InputTranscription MUST NOT prematurely bump Turn 2 utterance_seq"
            );

            // Now speak Turn 2 and release -> Turn 2's clean InputTranscription persists without stale contamination!
            fx.coordinator.push_capture_frame(&[420i16; 640], true, 0.28);
            tokio::time::sleep(Duration::from_millis(30)).await;
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 2
                })
                .await
            );
            assert_eq!(fx.coordinator.task_bus().user_utterance_seq(), 2);
            assert_eq!(
                fx.coordinator.task_bus().raw_user_transcript(),
                "第二轮干净原话"
            );
            let turns = fx.store.list_turns("conv-live-1").unwrap();
            let t2_items = fx.store.list_turn_items(&turns[1].id).unwrap();
            let user_text = match t2_items[0].decode_content().unwrap() {
                ItemContent::Text { markdown, .. } => markdown,
                other => panic!("unexpected: {other:?}"),
            };
            assert_eq!(user_text, "第二轮干净原话");
            assert!(
                !user_text.contains("旧轮残留原话"),
                "Turn 2 user transcript must have zero stale Turn 1 contamination"
            );

            fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            server_task.abort();
        });
    }

    /// M5-PR3 (closes M5-PR1 Follow-up-2): Every `LiveSessionState` transition pushes
    /// `AgentEvent::LiveSessionStateChanged` -> `UiPatchCoalescer` -> `SessionProjection`
    /// in real time with zero polling.
    #[test]
    fn live_session_state_transitions_push_to_projection_realtime() {
        use furifuri_core::{
            CoalescerConfig, StateAxesSnapshot, UiPatchCoalescer, project_agent_event,
        };

        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_task) = spawn_scripted_live_server(0).await;
            let handle = tokio::runtime::Handle::current();
            let fx = TestFixture::new("live-state-push", &handle);
            fx.coordinator.set_endpoint_override(Some(ws_url));
            fx.coordinator.set_timing_overrides(
                Some(Duration::from_millis(160)),
                Some(Duration::from_secs(5)),
                Some(Duration::from_millis(50)),
            );

            let mut event_rx = fx.runtime.subscribe_events();
            let observed_states = Arc::new(Mutex::new(Vec::<LiveSessionState>::new()));
            let coalescer = Arc::new(Mutex::new(UiPatchCoalescer::new(CoalescerConfig::clamped(
                16,
            ))));
            coalescer.lock().unwrap().hydrate_conversation(
                "conv-live-1",
                Vec::new(),
                StateAxesSnapshot::default(),
            );
            let obs_clone = Arc::clone(&observed_states);
            let coal_clone = Arc::clone(&coalescer);
            let pump = tokio::spawn(async move {
                let mut seq_cursor = 0u64;
                let mut ts = 1_000u64;
                while let Ok(ev) = event_rx.recv().await {
                    if let AgentEvent::LiveSessionStateChanged { state, .. } = &ev {
                        obs_clone.lock().unwrap().push(*state);
                    }
                    let streams = project_agent_event(&ev, &mut seq_cursor);
                    let mut c = coal_clone.lock().unwrap();
                    for se in streams {
                        ts += 1;
                        let _ = c.ingest(se, ts);
                    }
                }
            });

            // 1. Hold turn: Connecting -> Listening -> Speaking -> Ready -> Sleeping
            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[220i16; 640], true, 0.25);
            fx.coordinator.on_ptt_ended(false);

            // Wait for sleep after idle timeout (160ms).
            assert!(
                wait_until(Duration::from_secs(3), || {
                    coalescer.lock().unwrap().get_snapshot().live_session_state
                        == LiveSessionState::Sleeping
                })
                .await,
                "projection must receive Sleeping transition via real-time push"
            );

            // 2. Emergency stop -> Disconnected pushed immediately.
            fx.coordinator.on_emergency_stop();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coalescer.lock().unwrap().get_snapshot().live_session_state
                        == LiveSessionState::Disconnected
                })
                .await,
                "projection must receive Disconnected transition on EmergencyStop"
            );

            // 3. Invalid endpoint -> Connecting -> Fallback pushed automatically.
            fx.coordinator
                .set_endpoint_override(Some("ws://127.0.0.1:1/unreachable".to_owned()));
            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(3), || {
                    coalescer.lock().unwrap().get_snapshot().live_session_state
                        == LiveSessionState::Fallback
                })
                .await,
                "projection must receive Fallback transition on connection failure"
            );

            let recorded = observed_states.lock().unwrap().clone();
            assert!(
                recorded.contains(&LiveSessionState::Connecting),
                "missing Connecting in {recorded:?}"
            );
            assert!(
                recorded.contains(&LiveSessionState::Listening),
                "missing Listening in {recorded:?}"
            );
            assert!(
                recorded.contains(&LiveSessionState::Speaking),
                "missing Speaking in {recorded:?}"
            );
            assert!(
                recorded.contains(&LiveSessionState::Ready),
                "missing Ready in {recorded:?}"
            );
            assert!(
                recorded.contains(&LiveSessionState::Sleeping),
                "missing Sleeping in {recorded:?}"
            );
            assert!(
                recorded.contains(&LiveSessionState::Disconnected),
                "missing Disconnected in {recorded:?}"
            );
            assert!(
                recorded.contains(&LiveSessionState::Fallback),
                "missing Fallback in {recorded:?}"
            );

            pump.abort();
            fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            server_task.abort();
        });
    }

    /// M5-PR3 (closes M5-PR1 Follow-up-2): `TurnComplete` calls `flush_playback()` and holds
    /// `SpeechAxis::Speaking` + `LiveSessionState::Speaking` until `!playback_cursor().is_playing`,
    /// while Barge-in immediately clears playback and resets to `SpeechAxis::Silent`, and a
    /// bounded failsafe prevents hanging if an output ring stalls.
    #[test]
    fn turn_complete_waits_for_playback_drain_and_barge_in_interrupts_immediately() {
        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_task) = spawn_scripted_live_server(0).await;
            let handle = tokio::runtime::Handle::current();
            let (audio_engine, virtual_out) =
                AudioEngine::with_virtual_output_for_test(24_000, 96_000);
            let fx = TestFixture::new_with_audio("turn-drain", &handle, Arc::new(audio_engine));
            fx.coordinator.set_endpoint_override(Some(ws_url));
            fx.coordinator.set_timing_overrides(
                Some(Duration::from_secs(10)),
                Some(Duration::from_secs(10)),
                Some(Duration::from_millis(50)),
            );

            // --- Part A: TurnComplete keeps Speaking while virtual ring still has samples ---
            let flush_before = virtual_out.flush_seq();
            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[300i16; 640], true, 0.25);
            fx.coordinator.on_ptt_ended(false);

            // Wait for server TurnComplete to persist the turn and invoke flush_playback().
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 1
                        && virtual_out.flush_seq() > flush_before
                })
                .await,
                "TurnComplete must persist turn and invoke flush_playback()"
            );

            // Even after 100ms, because the virtual playback ring has NOT drained, BOTH
            // SpeechAxis::Speaking and LiveSessionState::Speaking MUST remain active!
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(fx.audio.playback_cursor().is_playing);
            assert_eq!(fx.coordinator.state(), LiveSessionState::Speaking);
            assert!(
                matches!(fx.runtime.state_axes().speech, SpeechAxis::Speaking { .. }),
                "SpeechAxis must remain Speaking until speaker ring drains"
            );

            // Now drain the virtual playback ring -> SpeechAxis transitions to Silent & Live to Ready!
            assert!(virtual_out.drain_all() > 0);
            assert!(!fx.audio.playback_cursor().is_playing);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Ready
                        && fx.runtime.state_axes().speech == SpeechAxis::Silent
                })
                .await,
                "after ring drains, SpeechAxis must become Silent and LiveSessionState Ready"
            );

            // --- Part B: Barge-in during playback drain immediately clears & transitions ---
            let flush_before_t2 = virtual_out.flush_seq();
            fx.coordinator.on_ptt_started();
            fx.coordinator.on_ptt_hold_engaged();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx.coordinator.push_capture_frame(&[320i16; 640], true, 0.25);
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 2
                        && virtual_out.flush_seq() > flush_before_t2
                        && fx.audio.playback_cursor().is_playing
                })
                .await
            );
            assert_eq!(fx.coordinator.state(), LiveSessionState::Speaking);

            // Trigger immediate barge-in WITHOUT draining the virtual ring -> must zero immediately!
            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    !fx.audio.playback_cursor().is_playing
                        && fx.runtime.state_axes().speech == SpeechAxis::Silent
                        && fx.coordinator.state() == LiveSessionState::Listening
                })
                .await,
                "barge-in during playback drain must immediately clear playback, set SpeechAxis::Silent, and enter Listening"
            );
            fx.coordinator.on_ptt_cancelled();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Ready
                })
                .await
            );

            // --- Part C: Bounded failsafe unsticks an undrained audio ring ---
            fx.coordinator
                .set_playback_drain_failsafe_override(Some(Duration::from_millis(120)));
            let flush_before_t3 = virtual_out.flush_seq();
            fx.coordinator.on_ptt_started();
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[340i16; 640], true, 0.25);
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 3
                        && virtual_out.flush_seq() > flush_before_t3
                })
                .await
            );
            // Do NOT drain virtual_out -> failsafe (120ms) must clear playback & restore Ready/Silent!
            assert!(
                wait_until(Duration::from_secs(2), || {
                    !fx.audio.playback_cursor().is_playing
                        && fx.runtime.state_axes().speech == SpeechAxis::Silent
                        && fx.coordinator.state() == LiveSessionState::Ready
                })
                .await,
                "bounded failsafe must clear stalled playback ring and return to Silent/Ready"
            );

            fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            server_task.abort();
        });
    }

    /// M5-PR3 [Required-1]: Switching / creating / deleting the active conversation while Live is
    /// speaking or awaiting playback drain MUST immediately clear playback, reset `LiveSessionState`
    /// to `Disconnected`, clear `resumption_handle`, and NEVER write Conversation A's turn into
    /// Conversation B's SQLite table.
    #[test]
    fn m5_pr3_required_1_conversation_reset_isolates_live_turn_and_never_cross_writes_sqlite() {
        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_task) = spawn_scripted_live_server(0).await;
            let handle = tokio::runtime::Handle::current();
            let (audio_engine, virtual_out) =
                AudioEngine::with_virtual_output_for_test(24_000, 96_000);
            let nonce = LIVE_SEG_NONCE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "furifuri-live-coord-conv-switch-{}-{nonce}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();

            let store = Arc::new(SqliteConversationStore::open(dir.join("live.sqlite")).unwrap());
            store.create_conversation("conv-a", "Conv A", 1000).unwrap();
            store.create_conversation("conv-b", "Conv B", 1001).unwrap();
            let settings = Arc::new(JsonSettingsStore::new(dir.join("settings.json")));
            let mut app_settings = AppSettings::default();
            app_settings.voice.voice_transport_mode = VoiceTransportMode::Live;
            app_settings.provider.force_direct = true;
            settings.save_settings(&app_settings).unwrap();

            let secrets: Arc<dyn SecretStore> = Arc::new(StaticSecretStore(Mutex::new(Some(
                "AIzaMockLiveConvSwitch".into(),
            ))));
            let blobs = Arc::new(BlobStore::open(dir.join("blobs")).unwrap());
            let runtime = AgentRuntime::new(
                Arc::clone(&store) as Arc<dyn ConversationStore>,
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                Arc::clone(&secrets),
                blobs,
                Arc::new(MockLlmProvider::new()),
                Arc::new(ToolRegistry::new()),
                AgentRuntimeConfig::default(),
            );
            let audio = Arc::new(audio_engine);
            let active_conv = Arc::new(Mutex::new("conv-a".to_owned()));
            let ptt_resets = Arc::new(AtomicU64::new(0));
            let notices = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
            let shutdown = CancellationToken::new();

            let task_bus = LiveTaskBus::new(
                runtime.clone(),
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                Some(Arc::clone(&store) as Arc<dyn MemoryStore>),
                Arc::new(|_, _| {}),
            );
            let active_conv_reader = Arc::clone(&active_conv);
            let ptt_reset_clone = Arc::clone(&ptt_resets);
            let notice_clone = Arc::clone(&notices);
            let coordinator = LiveCoordinator::spawn(
                &handle,
                LiveCoordinatorDeps {
                    runtime: runtime.clone(),
                    task_bus,
                    audio: Arc::clone(&audio),
                    capture_lifecycle_lock: Arc::new(Mutex::new(())),
                    settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
                    secrets,
                    memory_store: Some(Arc::clone(&store) as Arc<dyn MemoryStore>),
                    voice_mock_mode: Arc::new(AtomicBool::new(true)),
                    active_conversation_id: Arc::new(move || {
                        active_conv_reader.lock().unwrap().clone()
                    }),
                    on_reset_ptt: Arc::new(move || {
                        ptt_reset_clone.fetch_add(1, Ordering::AcqRel);
                    }),
                    on_restore_ptt_latch: Arc::new(|| true),
                    on_refresh_ptt_latch_keepalive: Arc::new(|| {}),
                    on_fallback: Arc::new(|_| {}),
                    on_notice: Arc::new(move |c, m| {
                        notice_clone.lock().unwrap().push((c, m));
                    }),
                },
                shutdown.clone(),
            );
            coordinator.set_endpoint_override(Some(ws_url));
            coordinator.set_timing_overrides(
                Some(Duration::from_secs(10)),
                Some(Duration::from_secs(10)),
                Some(Duration::from_millis(50)),
            );

            // 1. Start Live turn in Conv A -> enters Speaking & awaits playback drain (ring undrained).
            let flush_before = virtual_out.flush_seq();
            coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            coordinator.on_ptt_hold_engaged();
            coordinator.push_capture_frame(&[280i16; 640], true, 0.25);
            coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    store.list_turns("conv-a").unwrap().len() == 1
                        && virtual_out.flush_seq() > flush_before
                        && audio.playback_cursor().is_playing
                })
                .await
            );
            assert_eq!(coordinator.state(), LiveSessionState::Speaking);
            assert_eq!(coordinator.resumption_handle().as_deref(), Some("resume-h-1"));

            // 2. Switch conversation Conv A -> Conv B while Conv A is mid-playback drain!
            coordinator.on_conversation_reset(false);
            *active_conv.lock().unwrap() = "conv-b".to_owned();

            // Synchronously disconnected, playback cleared, resumption_handle wiped, axes reset.
            assert_eq!(coordinator.state(), LiveSessionState::Disconnected);
            assert!(!audio.playback_cursor().is_playing);
            assert_eq!(coordinator.resumption_handle(), None);
            assert_eq!(runtime.state_axes().speech, SpeechAxis::Silent);
            assert_eq!(runtime.state_axes().input, InputAxis::Off);

            // Wait several ticks -> Conv B must remain 100% clean (0 turns, Disconnected).
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(coordinator.state(), LiveSessionState::Disconnected);
            assert_eq!(
                store.list_turns("conv-b").unwrap().len(),
                0,
                "Conv A turn MUST NEVER leak into Conv B SQLite"
            );
            assert_eq!(store.list_turns("conv-a").unwrap().len(), 1);

            // 3. Mid-utterance active turn in Conv B, then delete Conv B -> discard_active_turn = true
            //    must NOT write into newly active Conv C and must produce 0 live_persist_failed notices.
            store.create_conversation("conv-c", "Conv C", 1002).unwrap();
            coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            coordinator.on_ptt_latched();
            coordinator.push_capture_frame(&[300i16; 640], true, 0.25);
            coordinator.on_conversation_reset(true);
            assert!(store.delete_conversation("conv-b").unwrap());
            *active_conv.lock().unwrap() = "conv-c".to_owned();
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(coordinator.state(), LiveSessionState::Disconnected);
            assert_eq!(store.list_turns("conv-c").unwrap().len(), 0);
            assert!(
                !notices
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(code, _)| code == "live_persist_failed"),
                "deleting active conversation must not emit live_persist_failed notice"
            );
            assert!(ptt_resets.load(Ordering::Acquire) >= 1);

            coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            shutdown.cancel();
            server_task.abort();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// M5-PR3 [Required-2]: Concurrent `transition_live_state_guarded` vs
    /// `transition_live_state_force_disconnect` + state readers MUST never deadlock and MUST
    /// preserve strict `seq` ordering so `SessionProjection.live_session_state` ALWAYS converges
    /// to `Disconnected` after the final emergency stop.
    #[test]
    fn m5_pr3_required_2_atomic_state_lock_prevents_seq_reordering_and_stale_projection() {
        use furifuri_core::{
            CoalescerConfig, StateAxesSnapshot, UiPatchCoalescer, project_agent_event,
        };

        let rt = test_rt();
        rt.block_on(async {
            let handle = tokio::runtime::Handle::current();
            let fx = TestFixture::new("atomic-seq", &handle);
            let mut event_rx = fx.runtime.subscribe_events();
            let coalescer = Arc::new(Mutex::new(UiPatchCoalescer::new(CoalescerConfig::clamped(
                16,
            ))));
            coalescer.lock().unwrap().hydrate_conversation(
                "conv-live-1",
                Vec::new(),
                StateAxesSnapshot::default(),
            );

            let state = Arc::new(Mutex::new(LiveSessionState::Disconnected));
            let estop_seq = Arc::new(AtomicU64::new(0));

            let coal_pump = Arc::clone(&coalescer);
            let pump = tokio::spawn(async move {
                let mut seq_cursor = 0u64;
                let mut ts = 1_000u64;
                while let Ok(ev) = event_rx.recv().await {
                    let streams = project_agent_event(&ev, &mut seq_cursor);
                    let mut c = coal_pump.lock().unwrap();
                    for se in streams {
                        ts += 1;
                        let _ = c.ingest(se, ts);
                    }
                }
            });

            // Hammer guarded state writes concurrently with forced emergency disconnects and
            // simulated hydration reads (`state.lock()`), then finish with a final force disconnect.
            let mut workers = Vec::new();
            for worker_id in 0..4u64 {
                let st_w = Arc::clone(&state);
                let es_w = Arc::clone(&estop_seq);
                let rt_w = fx.runtime.clone();
                workers.push(std::thread::spawn(move || {
                    let states = [
                        LiveSessionState::Connecting,
                        LiveSessionState::Listening,
                        LiveSessionState::Speaking,
                        LiveSessionState::Ready,
                    ];
                    for i in 0..150u64 {
                        let processed = es_w.load(Ordering::Acquire);
                        let target = states[((worker_id + i) as usize) % states.len()];
                        transition_live_state_guarded(
                            &st_w,
                            &es_w,
                            processed,
                            target,
                            &rt_w,
                            "conv-live-1",
                        );
                        if i % 15 == 0 {
                            let _ = transition_live_state_force_disconnect(
                                &st_w,
                                &es_w,
                                &rt_w,
                                "conv-live-1",
                            );
                        }
                    }
                }));
            }
            for w in workers {
                w.join().expect("worker thread must not panic or deadlock");
            }

            // Final authoritative emergency stop -> both state AND projection MUST end at Disconnected.
            let _ = transition_live_state_force_disconnect(
                &state,
                &estop_seq,
                &fx.runtime,
                "conv-live-1",
            );
            assert_eq!(*state.lock().unwrap(), LiveSessionState::Disconnected);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coalescer.lock().unwrap().get_snapshot().live_session_state
                        == LiveSessionState::Disconnected
                })
                .await,
                "projection live_session_state MUST converge strictly to Disconnected"
            );

            pump.abort();
            fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
        });
    }

    /// M5-PR3 [Required-3]:
    /// 1. Tapping PTT to exit Hands-Free while model audio is still draining keeps
    ///    `LiveSessionState::Speaking` (never prematurely jumping to `Ready`) until the ring
    ///    actually drains, then transitions to `Ready` + `SpeechAxis::Silent`.
    /// 2. Rapid `enter_approval_pause() -> exit_approval_pause()` during playback drain clears
    ///    `awaiting_playback_drain` even on the early-return path so subsequent 25ms ticks never
    ///    mis-clear a newly started speaking turn.
    #[test]
    fn m5_pr3_required_3_hands_free_tap_exit_keeps_speaking_and_rapid_approval_clears_drain() {
        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_task) = spawn_scripted_live_server(0).await;
            let handle = tokio::runtime::Handle::current();
            let (audio_engine, virtual_out) =
                AudioEngine::with_virtual_output_for_test(24_000, 96_000);
            let fx = TestFixture::new_with_audio("req3-drain-races", &handle, Arc::new(audio_engine));
            fx.coordinator.set_endpoint_override(Some(ws_url));
            fx.coordinator.set_timing_overrides(
                Some(Duration::from_secs(10)),
                Some(Duration::from_secs(10)),
                Some(Duration::from_millis(50)),
            );

            // --- Part A: Tap-to-Latch Hands-Free -> TurnComplete while ring undrained -> tap exit ---
            let flush_before = virtual_out.flush_seq();
            fx.coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx.coordinator.on_ptt_latched();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.active_mode.load(Ordering::Acquire) == MODE_HANDS_FREE
                })
                .await
            );
            fx.coordinator.push_capture_frame(&[260i16; 640], true, 0.25);

            // Wait for VAD hangover (50ms) -> server reply + TurnComplete with ring undrained.
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 1
                        && virtual_out.flush_seq() > flush_before
                        && fx.audio.playback_cursor().is_playing
                })
                .await
            );
            assert_eq!(fx.coordinator.state(), LiveSessionState::Speaking);

            // User taps PTT to exit Hands-Free while tail audio is STILL playing out!
            fx.coordinator.on_ptt_ended(true);
            assert!(
                wait_until(Duration::from_secs(2), || !fx.coordinator.is_capturing_live()).await
            );
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(fx.runtime.state_axes().input, InputAxis::Off);
            assert_eq!(
                fx.coordinator.state(),
                LiveSessionState::Speaking,
                "exiting hands-free while tail audio is draining MUST preserve LiveSessionState::Speaking"
            );
            assert!(matches!(
                fx.runtime.state_axes().speech,
                SpeechAxis::Speaking { .. }
            ));

            // Drain virtual playback ring -> now transitions cleanly to Silent & Ready!
            assert!(virtual_out.drain_all() > 0);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Ready
                        && fx.runtime.state_axes().speech == SpeechAxis::Silent
                })
                .await
            );

            // --- Part B: Rapid enter_approval_pause -> exit_approval_pause during playback drain ---
            let flush_before_t2 = virtual_out.flush_seq();
            fx.coordinator.on_ptt_started();
            fx.coordinator.on_ptt_hold_engaged();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            fx.coordinator.push_capture_frame(&[280i16; 640], true, 0.25);
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 2
                        && virtual_out.flush_seq() > flush_before_t2
                        && fx.audio.playback_cursor().is_playing
                })
                .await
            );
            assert_eq!(fx.coordinator.state(), LiveSessionState::Speaking);

            // Fire rapid enter + immediate exit BEFORE actor runs ApprovalPause (hits early-return path).
            fx.coordinator.enter_approval_pause();
            fx.coordinator.exit_approval_pause();

            // Must converge cleanly to Ready + Silent with zero stuck drain flag.
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Ready
                        && fx.runtime.state_axes().speech == SpeechAxis::Silent
                        && !fx.audio.playback_cursor().is_playing
                })
                .await
            );

            // Now start Turn 3 and verify subsequent 25ms ticks NEVER prematurely clear Turn 3's Speaking!
            let flush_before_t3 = virtual_out.flush_seq();
            fx.coordinator.on_ptt_started();
            fx.coordinator.on_ptt_hold_engaged();
            fx.coordinator.push_capture_frame(&[300i16; 640], true, 0.25);
            fx.coordinator.on_ptt_ended(false);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.store.list_turns("conv-live-1").unwrap().len() == 3
                        && virtual_out.flush_seq() > flush_before_t3
                        && fx.audio.playback_cursor().is_playing
                })
                .await
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(
                fx.coordinator.state(),
                LiveSessionState::Speaking,
                "stale awaiting_playback_drain from Turn 2 must never kill Turn 3 Speaking"
            );
            assert!(virtual_out.drain_all() > 0);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    fx.coordinator.state() == LiveSessionState::Ready
                        && fx.runtime.state_axes().speech == SpeechAxis::Silent
                })
                .await
            );

            // --- Part C (Required-R2-1): ApprovalResume when !was_awaiting_drain MUST NOT
            // clobber Cascade SpeechAxis::Synthesizing or emit a spurious SpeechStopped ---
            let mut ev_rx = fx.runtime.subscribe_events();
            fx.coordinator.enter_approval_pause();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    while let Ok(ev) = ev_rx.try_recv() {
                        if matches!(ev, AgentEvent::SpeechStopped { .. }) {
                            return true;
                        }
                    }
                    false
                })
                .await,
                "ApprovalPause should process and emit SpeechStopped before resuming"
            );
            // Drain any remaining pause events, then simulate Cascade TTS synthesis starting.
            while ev_rx.try_recv().is_ok() {}
            fx.runtime
                .update_speech_axis("conv-live-1", SpeechAxis::Synthesizing);
            fx.coordinator.exit_approval_pause();
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert!(!fx.coordinator.is_approval_paused());
            assert_eq!(
                fx.runtime.state_axes().speech,
                SpeechAxis::Synthesizing,
                "ApprovalResume without awaiting_playback_drain must not overwrite Cascade Synthesizing"
            );
            let mut spurious_speech_stopped = false;
            while let Ok(ev) = ev_rx.try_recv() {
                if matches!(ev, AgentEvent::SpeechStopped { .. }) {
                    spurious_speech_stopped = true;
                }
            }
            assert!(
                !spurious_speech_stopped,
                "ApprovalResume without awaiting_playback_drain must not emit spurious SpeechStopped"
            );
            fx.runtime
                .update_speech_axis("conv-live-1", SpeechAxis::Silent);

            fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            server_task.abort();
        });
    }

    /// M5-HandsFree-Polish Fix 2: While a delegated background task is active (`has_active_tasks()`),
    /// hands-free silence timeout MUST pause (extending `hands_free_silence_deadline`) so the user
    /// can wait quietly or chat anytime without being kicked out of hands-free. Once all tasks and
    /// playback finish, the silence window resumes and exits to warm `Ready` standby + resets PTT.
    #[test]
    fn m5_hands_free_silence_paused_while_background_task_active_and_exits_after_completion() {
        use furifuri_agent::{AgentTool, MockStep, MockStreamChunk, ToolContext, ToolOutput};
        use furifuri_core::{
            ActionEgress, ActionReversibility, ActionRisk, ActionScope, ApprovalPolicy,
            CancelPolicy,
        };
        use furifuri_ptt::{CancelReason, PttConfig, PttEvent, PttRuntime, PttState};
        use furifuri_voice::gemini_live::test_mock_server::spawn_m5_pr2b_ironwall_live_server;
        use serde_json::{Value, json};
        use std::future::Future;
        use std::pin::Pin;

        struct GatedBackgroundTool {
            started: Arc<AtomicBool>,
            release: Arc<tokio::sync::Notify>,
        }
        impl AgentTool for GatedBackgroundTool {
            fn name(&self) -> &str {
                "gated_bg_silence_probe"
            }
            fn description(&self) -> &str {
                "Waits on a Notify gate to test hands-free silence pause during active background tasks."
            }
            fn parameters_schema(&self) -> Value {
                json!({ "type": "object" })
            }
            fn cancel_policy(&self) -> CancelPolicy {
                CancelPolicy::Abortable
            }
            fn approval_policy(&self) -> ApprovalPolicy {
                ApprovalPolicy::Never
            }
            fn action_risk(&self) -> ActionRisk {
                ActionRisk {
                    reversibility: ActionReversibility::ReadOnly,
                    egress: ActionEgress::None,
                    scope: ActionScope::Session,
                }
            }
            fn execute<'a>(
                &'a self,
                _args: Value,
                _ctx: ToolContext,
            ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, AgentError>> + Send + 'a>> {
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    started.store(true, Ordering::Release);
                    release.notified().await;
                    Ok(ToolOutput::ok(json!({ "done": true })))
                })
            }
        }

        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_push_tx, _recorded, server_task) =
                spawn_m5_pr2b_ironwall_live_server().await;
            let nonce = LIVE_SEG_NONCE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "furifuri-live-coord-hf-bg-silence-{}-{nonce}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();

            let store = Arc::new(SqliteConversationStore::open(dir.join("live.sqlite")).unwrap());
            store
                .create_conversation("conv-hf-bg", "HF Bg Silence", 1000)
                .unwrap();
            let settings = Arc::new(JsonSettingsStore::new(dir.join("settings.json")));
            let mut app_settings = AppSettings::default();
            app_settings.voice.voice_transport_mode = VoiceTransportMode::Live;
            app_settings.provider.force_direct = true;
            settings.save_settings(&app_settings).unwrap();
            let secrets: Arc<dyn SecretStore> = Arc::new(StaticSecretStore(Mutex::new(Some(
                "AIzaMockHfBgSilenceKey".into(),
            ))));
            let blobs = Arc::new(BlobStore::open(dir.join("blobs")).unwrap());

            let started = Arc::new(AtomicBool::new(false));
            let release = Arc::new(tokio::sync::Notify::new());
            let mut registry = ToolRegistry::new();
            registry.register(Arc::new(GatedBackgroundTool {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }));
            let mock_llm = MockLlmProvider::new();
            mock_llm.push_step(MockStep::new(vec![MockStreamChunk::function_call(
                "bg-s-1",
                "gated_bg_silence_probe",
                json!({}),
                None,
            )]));
            mock_llm.push_text_reply("后台任务已完成");

            let runtime = AgentRuntime::new(
                Arc::clone(&store) as Arc<dyn ConversationStore>,
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                Arc::clone(&secrets),
                blobs,
                Arc::new(mock_llm),
                Arc::new(registry),
                AgentRuntimeConfig::default(),
            );
            let audio = Arc::new(AudioEngine::with_no_devices_for_test());
            let ptt = Arc::new(PttRuntime::new(PttConfig::default()));
            let suppress_cancel = Arc::new(AtomicBool::new(false));
            let shutdown = CancellationToken::new();

            let task_bus = LiveTaskBus::new(
                runtime.clone(),
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                None,
                Arc::new(|_, _| {}),
            );
            let ptt_reset = Arc::clone(&ptt);
            let suppress_reset = Arc::clone(&suppress_cancel);
            let ptt_restore = Arc::clone(&ptt);
            let coordinator = Arc::new(LiveCoordinator::spawn(
                &tokio::runtime::Handle::current(),
                LiveCoordinatorDeps {
                    runtime: runtime.clone(),
                    task_bus: task_bus.clone(),
                    audio,
                    capture_lifecycle_lock: Arc::new(Mutex::new(())),
                    settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
                    secrets,
                    memory_store: None,
                    voice_mock_mode: Arc::new(AtomicBool::new(true)),
                    active_conversation_id: Arc::new(|| "conv-hf-bg".to_owned()),
                    on_reset_ptt: Arc::new(move || {
                        suppress_reset.store(true, Ordering::Release);
                        let _ = ptt_reset.cancel(CancelReason::ExplicitCancel);
                        suppress_reset.store(false, Ordering::Release);
                    }),
                    on_restore_ptt_latch: Arc::new(move || ptt_restore.restore_latch_silent()),
                    on_refresh_ptt_latch_keepalive: Arc::new(|| {}),
                    on_fallback: Arc::new(|_| {}),
                    on_notice: Arc::new(|_, _| {}),
                },
                shutdown.clone(),
            ));
            coordinator.set_endpoint_override(Some(ws_url));
            coordinator.set_timing_overrides(
                Some(Duration::from_secs(10)),
                Some(Duration::from_millis(120)),
                Some(Duration::from_millis(40)),
            );

            let coord_sub = Arc::clone(&coordinator);
            let suppress_sub = Arc::clone(&suppress_cancel);
            let sub_id = ptt.subscribe(Arc::new(move |ev| match ev {
                PttEvent::Started { .. } => coord_sub.on_ptt_started(),
                PttEvent::Latched { .. } => coord_sub.on_ptt_latched(),
                PttEvent::Ended { mode, .. } => {
                    coord_sub.on_ptt_ended(mode == furifuri_ptt::PttSessionMode::TapToLatch);
                }
                PttEvent::Cancelled { .. } if !suppress_sub.load(Ordering::Acquire) => {
                    coord_sub.on_ptt_cancelled();
                }
                _ => {}
            }));

            // 1. Short tap enters Hands-Free Latched mode and speaks a phrase to unlock delegation.
            ptt.simulate_key_down();
            tokio::time::sleep(Duration::from_millis(20)).await;
            ptt.simulate_key_up();
            assert_eq!(ptt.snapshot().state, PttState::Latched);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            coordinator.push_capture_frame(&[280i16; 640], true, 0.25);
            let _ = server_push_tx.send(json!({
                "serverContent": {
                    "inputTranscription": { "text": "跑一个耗时后台任务", "finished": true }
                }
            }));
            let _ = server_push_tx.send(json!({
                "toolCall": {
                    "functionCalls": [{
                        "id": "call-bg-silence-1",
                        "name": "delegate_task",
                        "args": {
                            "goal": "运行耗时任务",
                            "requires_gui": false,
                            "label": "耗时任务"
                        }
                    }]
                }
            }));
            assert!(
                wait_until(Duration::from_secs(2), || {
                    started.load(Ordering::Acquire)
                        && task_bus.has_active_tasks_for_conversation("conv-hf-bg")
                })
                .await
            );

            // 2. Stay silent for 280ms (> 2x the 120ms hands-free silence timeout) while task runs!
            tokio::time::sleep(Duration::from_millis(280)).await;
            assert!(
                task_bus.has_active_tasks_for_conversation("conv-hf-bg"),
                "background task should still be active"
            );
            assert!(
                !task_bus.has_active_tasks_for_conversation("conv-other"),
                "unrelated conversation must never observe conv-hf-bg active tasks"
            );
            assert!(
                !task_bus.has_active_tasks_for_conversation(""),
                "empty conversation ID must fail-closed to false"
            );
            assert_eq!(
                ptt.snapshot().state,
                PttState::Latched,
                "PttRuntime MUST remain Latched while background task is active"
            );
            assert!(
                coordinator.is_capturing_live(),
                "Hands-Free mic MUST remain online while background task is active"
            );
            assert_eq!(
                coordinator.state(),
                LiveSessionState::Listening,
                "LiveSessionState MUST stay Listening during active background task"
            );

            // 3. Release background task -> completes -> after 120ms silence window expires,
            //    Hands-Free exits cleanly to warm Ready standby and resets PttRuntime to Idle!
            release.notify_one();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    !task_bus.has_active_tasks_for_conversation("conv-hf-bg")
                })
                .await
            );
            assert!(
                wait_until(Duration::from_secs(2), || {
                    !coordinator.is_capturing_live()
                        && coordinator.state() == LiveSessionState::Ready
                        && ptt.snapshot().state == PttState::Idle
                        && runtime.state_axes().input == InputAxis::Off
                })
                .await,
                "Hands-Free must auto-exit to warm Ready standby and reset PttRuntime after task completes and silence window elapses"
            );

            ptt.unsubscribe(sub_id);
            coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            shutdown.cancel();
            server_task.abort();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// M5-HandsFree-Polish Fix 3: Verifies bounded deferred restoration timeout (gives up cleanly
    /// if `on_restore_ptt_latch` stays `false`) AND verifies `StopSpeech`, `InterruptTurn`,
    /// `EmergencyStop`, and `SettingsUpdated(Cascade)` all unconditionally clear
    /// `resume_hands_free_after_approval`.
    #[test]
    fn m5_hands_free_polish_resume_timeout_and_clear_intent_guards() {
        let rt = test_rt();
        rt.block_on(async {
            let (ws_url, server_task) = spawn_scripted_live_server(0).await;
            let nonce = LIVE_SEG_NONCE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "furifuri-live-coord-hf-guards-{}-{nonce}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();

            let store = Arc::new(SqliteConversationStore::open(dir.join("live.sqlite")).unwrap());
            store
                .create_conversation("conv-hf-guards", "HF Guards", 1000)
                .unwrap();
            let settings = Arc::new(JsonSettingsStore::new(dir.join("settings.json")));
            let mut app_settings = AppSettings::default();
            app_settings.voice.voice_transport_mode = VoiceTransportMode::Live;
            app_settings.provider.force_direct = true;
            settings.save_settings(&app_settings).unwrap();
            let secrets: Arc<dyn SecretStore> = Arc::new(StaticSecretStore(Mutex::new(Some(
                "AIzaMockHfGuardsKey".into(),
            ))));
            let blobs = Arc::new(BlobStore::open(dir.join("blobs")).unwrap());
            let runtime = AgentRuntime::new(
                Arc::clone(&store) as Arc<dyn ConversationStore>,
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                Arc::clone(&secrets),
                blobs,
                Arc::new(MockLlmProvider::new()),
                Arc::new(ToolRegistry::new()),
                AgentRuntimeConfig::default(),
            );
            let audio = Arc::new(AudioEngine::with_no_devices_for_test());
            let allow_restore = Arc::new(AtomicBool::new(false));
            let voice_mock_mode = Arc::new(AtomicBool::new(true));
            let reset_count = Arc::new(AtomicU64::new(0));
            let notices = Arc::new(Mutex::new(Vec::<String>::new()));
            let shutdown = CancellationToken::new();
            let task_bus = LiveTaskBus::new(
                runtime.clone(),
                Arc::clone(&settings) as Arc<dyn SettingsStore>,
                None,
                Arc::new(|_, _| {}),
            );
            let allow_restore_cb = Arc::clone(&allow_restore);
            let reset_cb = Arc::clone(&reset_count);
            let notices_cb = Arc::clone(&notices);
            let coordinator = LiveCoordinator::spawn(
                &tokio::runtime::Handle::current(),
                LiveCoordinatorDeps {
                    runtime: runtime.clone(),
                    task_bus,
                    audio,
                    capture_lifecycle_lock: Arc::new(Mutex::new(())),
                    settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
                    secrets,
                    memory_store: None,
                    voice_mock_mode: Arc::clone(&voice_mock_mode),
                    active_conversation_id: Arc::new(|| "conv-hf-guards".to_owned()),
                    on_reset_ptt: Arc::new(move || {
                        reset_cb.fetch_add(1, Ordering::AcqRel);
                    }),
                    on_restore_ptt_latch: Arc::new(move || {
                        allow_restore_cb.load(Ordering::Acquire)
                    }),
                    on_refresh_ptt_latch_keepalive: Arc::new(|| {}),
                    on_fallback: Arc::new(|_| {}),
                    on_notice: Arc::new(move |code, _| {
                        notices_cb.lock().unwrap().push(code);
                    }),
                },
                shutdown.clone(),
            );
            coordinator.set_endpoint_override(Some(ws_url));
            coordinator.set_timing_overrides(
                Some(Duration::from_secs(10)),
                Some(Duration::from_secs(10)),
                Some(Duration::from_millis(50)),
            );
            coordinator.set_hands_free_resume_timeout_override(Some(Duration::from_millis(80)));

            // 1. Timeout guard: enter Hands-Free -> ApprovalPause -> ApprovalResume while
            //    `allow_restore == false` -> after 80ms timeout expires, flipping `allow_restore`
            //    back to `true` MUST NOT unexpectedly reopen mic (gave up cleanly at Ready)!
            coordinator.on_ptt_started();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.state() == LiveSessionState::Listening
                })
                .await
            );
            coordinator.on_ptt_latched();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.active_mode.load(Ordering::Acquire) == MODE_HANDS_FREE
                })
                .await
            );
            coordinator.enter_approval_pause();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.is_approval_paused()
                        && coordinator.state() == LiveSessionState::Ready
                })
                .await
            );
            coordinator.exit_approval_pause();
            tokio::time::sleep(Duration::from_millis(140)).await;
            allow_restore.store(true, Ordering::Release);
            coordinator.try_resume_hands_free_after_approval();
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert!(
                !coordinator.is_capturing_live(),
                "timed-out deferred restore must give up cleanly and stay in Ready"
            );
            assert_eq!(coordinator.state(), LiveSessionState::Ready);

            // 2. StopSpeech during approval pause clears resume_hands_free_after_approval!
            coordinator.on_ptt_started();
            coordinator.on_ptt_latched();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.active_mode.load(Ordering::Acquire) == MODE_HANDS_FREE
                })
                .await
            );
            coordinator.enter_approval_pause();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.is_approval_paused()
                        && coordinator.state() == LiveSessionState::Ready
                })
                .await
            );
            coordinator.on_stop_speech();
            coordinator.exit_approval_pause();
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert!(
                !coordinator.is_capturing_live(),
                "StopSpeech during approval pause must clear resume_hands_free_after_approval"
            );
            assert_eq!(coordinator.state(), LiveSessionState::Ready);

            // 2b. Hardware mic open failure during post-approval restore gracefully rolls back
            //     `PttRuntime` via `on_reset_ptt`, stays in `Ready`/`MODE_IDLE`, and emits notice!
            coordinator.on_ptt_started();
            coordinator.on_ptt_latched();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.active_mode.load(Ordering::Acquire) == MODE_HANDS_FREE
                })
                .await
            );
            coordinator.enter_approval_pause();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.is_approval_paused()
                        && coordinator.state() == LiveSessionState::Ready
                })
                .await
            );
            let resets_before_mic_fail = reset_count.load(Ordering::Acquire);
            voice_mock_mode.store(false, Ordering::Release);
            coordinator.exit_approval_pause();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    reset_count.load(Ordering::Acquire) > resets_before_mic_fail
                        && notices
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|c| c == "live_hands_free_resume_mic_failed")
                })
                .await,
                "mic open failure on hands-free resume must call on_reset_ptt and emit notice"
            );
            assert!(!coordinator.is_capturing_live());
            assert_eq!(coordinator.state(), LiveSessionState::Ready);
            voice_mock_mode.store(true, Ordering::Release);

            // 3. SettingsUpdated(Live -> Cascade) during approval pause clears resume intent!
            coordinator.on_ptt_started();
            coordinator.on_ptt_latched();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.active_mode.load(Ordering::Acquire) == MODE_HANDS_FREE
                })
                .await
            );
            coordinator.enter_approval_pause();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.is_approval_paused()
                        && coordinator.state() == LiveSessionState::Ready
                })
                .await
            );
            let mut cascade_settings = app_settings.clone();
            cascade_settings.voice.voice_transport_mode = VoiceTransportMode::Cascade;
            settings.save_settings(&cascade_settings).unwrap();
            coordinator.on_settings_updated(cascade_settings);
            coordinator.exit_approval_pause();
            assert!(
                wait_until(Duration::from_secs(2), || {
                    coordinator.state() == LiveSessionState::Disconnected
                })
                .await
            );
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert!(!coordinator.is_capturing_live());
            assert_eq!(coordinator.state(), LiveSessionState::Disconnected);

            coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
            shutdown.cancel();
            server_task.abort();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
