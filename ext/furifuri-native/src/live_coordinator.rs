//! Independent full-duplex Gemini Live coordinator (`M5-PR1`).
//!
//! Keeps all Live session orchestration, Hold / Tap-to-Latch hands-free state transitions,
//! local Rust VAD framing, AEC3 keepalive management, idle sleep (`45s`), `GoAway` /
//! `SessionResumption` reconnects, automatic Cascade fallback, and per-turn SQLite persistence
//! strictly isolated from `agent_host.rs`.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use furifuri_agent::{
    AgentRuntime, LiveTurnPersistRequest, build_effective_system_instruction_with_persona_and_memories,
};
use furifuri_audio::{AudioEngine, CaptureConfig, PlaybackTag};
use furifuri_core::{
    AgentEvent, AppSettings, InputAxis, InputProvenance, InterruptReason, LiveSessionEvent,
    LiveSessionState, LiveUsageMetadata, MemoryStore, OutputSafetyMode, SecretKey, SecretStore,
    SegmentKind, SettingsStore, SpeechAxis, SpeechMode, SpeechSegment, UsageStats,
    VoiceTransportMode,
};
use furifuri_voice::gemini_live::{
    GeminiLiveClient, GeminiLiveConfig, LIVE_SHUTDOWN_HARD_BUDGET,
};
use tokio::sync::mpsc as tokio_mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Batch target for 16 kHz uplink frames (~40ms = 640 samples) before sending a WS audio frame.
const LIVE_UPLINK_BATCH_SAMPLES: usize = 640;

/// Maximum pre-buffered 16 kHz samples retained while awaiting Live `connect()` (5s @ 16kHz).
const LIVE_MAX_PREBUFFER_SAMPLES: usize = 16_000 * 5;

/// Default local VAD silence hangover in Hands-Free mode before emitting `activityEnd`.
const DEFAULT_HANDS_FREE_VAD_HANGOVER: Duration = Duration::from_millis(800);

/// Default cleaned-frame RMS threshold for Hands-Free speech onset & local barge-in.
const DEFAULT_HANDS_FREE_RMS_THRESHOLD: f32 = 0.035;

/// Maximum automatic reconnect attempts on `GoAway` / transient disconnect before Cascade fallback.
const MAX_LIVE_RECONNECT_ATTEMPTS: u32 = 2;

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
    StopSpeech,
    EmergencyStop,
    SettingsUpdated(Box<AppSettings>),
}

/// Callback dependencies injected by `AgentHost` (or offline test harnesses) into [`LiveCoordinator`].
pub(crate) struct LiveCoordinatorDeps {
    pub(crate) runtime: AgentRuntime,
    pub(crate) audio: Arc<AudioEngine>,
    pub(crate) settings: Arc<dyn SettingsStore>,
    pub(crate) secrets: Arc<dyn SecretStore>,
    pub(crate) memory_store: Option<Arc<dyn MemoryStore>>,
    pub(crate) voice_mock_mode: Arc<AtomicBool>,
    /// Resolves the active conversation ID for persisting Live turns and projecting UI events.
    pub(crate) active_conversation_id: Arc<dyn Fn() -> String + Send + Sync>,
    /// Invoked when Live encounters a non-recoverable error and falls back to Cascade.
    pub(crate) on_fallback: Arc<dyn Fn(String) + Send + Sync>,
    /// Emits a concise diagnostic/user notice (level code, message).
    pub(crate) on_notice: Arc<dyn Fn(String, String) + Send + Sync>,
}

/// Thread-safe handle driving the independent Gemini Live full-duplex actor task.
pub(crate) struct LiveCoordinator {
    state: Arc<Mutex<LiveSessionState>>,
    fallback_active: Arc<AtomicBool>,
    capturing_live: Arc<AtomicBool>,
    active_mode: Arc<AtomicU8>,
    #[cfg(test)]
    resumption_handle: Arc<Mutex<Option<String>>>,
    #[cfg(test)]
    endpoint_override: Arc<Mutex<Option<String>>>,
    #[cfg(test)]
    idle_sleep_override: Arc<Mutex<Option<Duration>>>,
    #[cfg(test)]
    hands_free_silence_override: Arc<Mutex<Option<Duration>>>,
    #[cfg(test)]
    vad_hangover_override: Arc<Mutex<Option<Duration>>>,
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
        let active_mode = Arc::new(AtomicU8::new(MODE_IDLE));
        let resumption_handle = Arc::new(Mutex::new(None));
        let endpoint_override = Arc::new(Mutex::new(None));
        let idle_sleep_override = Arc::new(Mutex::new(None));
        let hands_free_silence_override = Arc::new(Mutex::new(None));
        let vad_hangover_override = Arc::new(Mutex::new(None));
        let shutdown_token = parent_shutdown.child_token();

        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
        let (audio_tx, audio_rx) = tokio_mpsc::channel(256);

        let audio = Arc::clone(&deps.audio);
        let actor_ctx = LiveActorCtx {
            deps,
            state: Arc::clone(&state),
            fallback_active: Arc::clone(&fallback_active),
            capturing_live: Arc::clone(&capturing_live),
            active_mode: Arc::clone(&active_mode),
            resumption_handle: Arc::clone(&resumption_handle),
            endpoint_override: Arc::clone(&endpoint_override),
            idle_sleep_override: Arc::clone(&idle_sleep_override),
            hands_free_silence_override: Arc::clone(&hands_free_silence_override),
            vad_hangover_override: Arc::clone(&vad_hangover_override),
            shutdown: shutdown_token.clone(),
        };

        let handle = rt_handle.spawn(run_live_actor(actor_ctx, cmd_rx, audio_rx));

        Self {
            state,
            fallback_active,
            capturing_live,
            active_mode,
            #[cfg(test)]
            resumption_handle,
            #[cfg(test)]
            endpoint_override,
            #[cfg(test)]
            idle_sleep_override,
            #[cfg(test)]
            hands_free_silence_override,
            #[cfg(test)]
            vad_hangover_override,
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

    /// Non-blocking 100Hz capture frame ingestion from `AudioEngine::set_capture_frame_sink`.
    pub(crate) fn push_capture_frame(&self, pcm_i16: &[i16], vad_active: bool, rms: f32) {
        if !self.capturing_live.load(Ordering::Acquire) {
            return;
        }
        let _ = self.audio_tx.try_send(LiveAudioFrame {
            pcm_i16: pcm_i16.to_vec(),
            vad_active,
            rms,
        });
    }

    pub(crate) fn on_ptt_started(&self) {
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

    pub(crate) fn on_emergency_stop(&self) {
        self.capturing_live.store(false, Ordering::Release);
        self.active_mode.store(MODE_IDLE, Ordering::Release);
        self.audio.set_playback_keepalive(false);
        let _ = self.audio.clear_playback();
        let _ = self.cmd_tx.send(LiveCommand::EmergencyStop);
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
    /// releasing `set_playback_keepalive(false)` and closing the WebSocket.
    pub(crate) async fn shutdown(&self, budget: Duration) {
        let capped = budget.min(LIVE_SHUTDOWN_HARD_BUDGET);
        self.capturing_live.store(false, Ordering::Release);
        self.active_mode.store(MODE_IDLE, Ordering::Release);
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
        *self.state.lock().unwrap_or_else(|p| p.into_inner()) = LiveSessionState::Disconnected;
    }
}

struct LiveActorCtx {
    deps: LiveCoordinatorDeps,
    state: Arc<Mutex<LiveSessionState>>,
    fallback_active: Arc<AtomicBool>,
    capturing_live: Arc<AtomicBool>,
    active_mode: Arc<AtomicU8>,
    resumption_handle: Arc<Mutex<Option<String>>>,
    endpoint_override: Arc<Mutex<Option<String>>>,
    idle_sleep_override: Arc<Mutex<Option<Duration>>>,
    hands_free_silence_override: Arc<Mutex<Option<Duration>>>,
    vad_hangover_override: Arc<Mutex<Option<Duration>>>,
    shutdown: CancellationToken,
}

impl LiveActorCtx {
    fn set_state(&self, next: LiveSessionState) {
        *self.state.lock().unwrap_or_else(|p| p.into_inner()) = next;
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

    fn active_conv_id(&self) -> String {
        (self.deps.active_conversation_id)()
    }

    fn start_mic_if_live(&self, settings: &AppSettings) {
        if self.deps.voice_mock_mode.load(Ordering::Acquire) {
            return;
        }
        if self.deps.audio.is_capturing() {
            return;
        }
        let cfg = CaptureConfig {
            device_id: settings.voice.input_device_id.clone(),
            ..CaptureConfig::default()
        };
        let audio = Arc::clone(&self.deps.audio);
        tokio::task::spawn_blocking(move || {
            let _ = audio.start_capture(cfg);
        });
    }

    fn stop_mic_if_live(&self) {
        self.capturing_live.store(false, Ordering::Release);
        if self.deps.voice_mock_mode.load(Ordering::Acquire) {
            return;
        }
        if !self.deps.audio.is_capturing() {
            return;
        }
        let audio = Arc::clone(&self.deps.audio);
        tokio::task::spawn_blocking(move || {
            let _ = audio.stop_capture();
        });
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

        let memories = self
            .deps
            .memory_store
            .as_ref()
            .and_then(|ms| ms.list_memories().ok())
            .unwrap_or_default();
        let system_instruction = build_effective_system_instruction_with_persona_and_memories(
            Some("请使用简洁、自然的口语回答，适合全双工实时语音交流。"),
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
            model: settings.voice.live_model.clone(),
            voice_name: Some(settings.voice.tts_voice.clone()),
            system_instruction,
            resumption_handle,
            tools: Vec::new(),
            provider_config: settings.provider.clone(),
            connect_timeout: Duration::from_secs(8),
            setup_timeout: Duration::from_secs(8),
        })
    }
}

struct LiveTurnAccumulator {
    turn_id: String,
    provenance: InputProvenance,
    user_transcript: String,
    assistant_transcript: String,
    usage: Option<UsageStats>,
    segment_id: String,
}

impl LiveTurnAccumulator {
    fn new(provenance: InputProvenance) -> Self {
        let nonce = LIVE_SEG_NONCE.fetch_add(1, Ordering::Relaxed);
        Self {
            turn_id: format!("live-turn-{nonce}"),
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

struct ActorState {
    client: Option<GeminiLiveClient>,
    input_mode: u8,
    activity_open: bool,
    turn_epoch: u64,
    uplink_pcm_buf: Vec<i16>,
    active_turn: Option<LiveTurnAccumulator>,
    idle_sleep_deadline: Option<Instant>,
    hands_free_silence_deadline: Option<Instant>,
    hands_free_last_voice_at: Option<Instant>,
}

impl ActorState {
    fn new(initial_epoch: u64) -> Self {
        Self {
            client: None,
            input_mode: MODE_IDLE,
            activity_open: false,
            turn_epoch: initial_epoch,
            uplink_pcm_buf: Vec::with_capacity(LIVE_UPLINK_BATCH_SAMPLES * 2),
            active_turn: None,
            idle_sleep_deadline: None,
            hands_free_silence_deadline: None,
            hands_free_last_voice_at: None,
        }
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
                if let Some(mut client) = st.client.take() {
                    client.shutdown().await;
                }
                ctx.stop_mic_if_live();
                ctx.deps.audio.set_playback_keepalive(false);
                ctx.set_state(LiveSessionState::Disconnected);
                break;
            }
            Some(cmd) = cmd_rx.recv() => {
                handle_command(&ctx, &mut st, cmd).await;
            }
            Some(frame) = audio_rx.recv() => {
                handle_audio_frame(&ctx, &mut st, frame).await;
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

async fn next_live_event(client: &mut Option<GeminiLiveClient>) -> Option<LiveSessionEvent> {
    match client.as_mut() {
        Some(c) => c.next_event().await,
        None => std::future::pending().await,
    }
}

async fn handle_command(ctx: &LiveActorCtx, st: &mut ActorState, cmd: LiveCommand) {
    match cmd {
        LiveCommand::PttStarted => {
            let settings = ctx.load_settings();
            ctx.fallback_active.store(false, Ordering::Release);
            st.idle_sleep_deadline = None;
            st.hands_free_silence_deadline = None;
            st.hands_free_last_voice_at = None;
            st.input_mode = MODE_HOLD;
            ctx.active_mode.store(MODE_HOLD, Ordering::Release);

            // Local barge-in if model is currently speaking or playback is active.
            if ctx.get_state() == LiveSessionState::Speaking || ctx.deps.audio.is_playing() {
                perform_local_barge_in(ctx, st, InterruptReason::UserBargeIn);
            }

            // Ensure AEC3 keepalive is enabled before capture/playback begins.
            ctx.deps.audio.set_playback_keepalive(true);
            ctx.capturing_live.store(true, Ordering::Release);
            ctx.start_mic_if_live(&settings);

            let conv_id = ctx.active_conv_id();
            if !conv_id.is_empty() {
                ctx.deps
                    .runtime
                    .update_input_axis(&conv_id, InputAxis::PttListening);
            }

            if st.client.is_none()
                && let Err(reason) = ensure_connected(ctx, st, &settings).await
            {
                trigger_fallback(ctx, st, reason).await;
                return;
            }

            st.active_turn = Some(LiveTurnAccumulator::new(InputProvenance::UserVoice));
            st.turn_epoch = ctx.deps.audio.playback_epoch();
            ctx.set_state(LiveSessionState::Listening);

            if let Some(client) = st.client.as_ref() {
                if let Err(err) = client.send_activity_start().await {
                    trigger_fallback(ctx, st, format!("Live 发送开始语音失败：{err}")).await;
                    return;
                }
                st.activity_open = true;
                flush_uplink_pcm(ctx, st).await;
            }
        }
        LiveCommand::PttHoldEngaged => {
            if st.input_mode == MODE_HOLD
                && let Some(turn) = st.active_turn.as_mut()
            {
                turn.provenance = InputProvenance::UserVoice;
            }
        }
        LiveCommand::PttLatched => {
            if st.input_mode == MODE_IDLE {
                return;
            }
            let settings = ctx.load_settings();
            st.input_mode = MODE_HANDS_FREE;
            ctx.active_mode.store(MODE_HANDS_FREE, Ordering::Release);
            if let Some(turn) = st.active_turn.as_mut() {
                turn.provenance = InputProvenance::UserVoiceHandsFree;
            } else {
                st.active_turn = Some(LiveTurnAccumulator::new(
                    InputProvenance::UserVoiceHandsFree,
                ));
            }
            let now = Instant::now();
            st.hands_free_silence_deadline = Some(now + ctx.hands_free_silence_duration(&settings));
            st.hands_free_last_voice_at = Some(now);
            let conv_id = ctx.active_conv_id();
            if !conv_id.is_empty() {
                ctx.deps
                    .runtime
                    .update_input_axis(&conv_id, InputAxis::VadListening);
            }
        }
        LiveCommand::PttEnded { was_latch } => {
            let settings = ctx.load_settings();
            if st.input_mode == MODE_HOLD && !was_latch {
                flush_uplink_pcm(ctx, st).await;
                if st.activity_open
                    && let Some(client) = st.client.as_ref()
                {
                    let _ = client.send_activity_end().await;
                    st.activity_open = false;
                }
                // Immediately release microphone after Hold release; WS stays warm for 45s.
                ctx.stop_mic_if_live();
                st.input_mode = MODE_IDLE;
                ctx.active_mode.store(MODE_IDLE, Ordering::Release);
                let conv_id = ctx.active_conv_id();
                if !conv_id.is_empty() {
                    ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
                }
                if ctx.get_state() == LiveSessionState::Listening {
                    ctx.set_state(LiveSessionState::Ready);
                }
                st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(&settings));
            } else if st.input_mode == MODE_HANDS_FREE || was_latch {
                exit_hands_free_to_warm_standby(ctx, st, &settings).await;
            }
        }
        LiveCommand::PttCancelled => {
            let settings = ctx.load_settings();
            st.uplink_pcm_buf.clear();
            if st.activity_open
                && let Some(client) = st.client.as_ref()
            {
                let _ = client.send_activity_end().await;
                st.activity_open = false;
            }
            ctx.stop_mic_if_live();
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
                ctx.set_state(LiveSessionState::Ready);
                st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(&settings));
            }
        }
        LiveCommand::StopSpeech => {
            perform_local_barge_in(ctx, st, InterruptReason::UserCancel);
            if st.input_mode == MODE_IDLE && st.client.is_some() {
                let settings = ctx.load_settings();
                ctx.set_state(LiveSessionState::Ready);
                st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(&settings));
            }
        }
        LiveCommand::EmergencyStop => {
            st.uplink_pcm_buf.clear();
            st.activity_open = false;
            st.input_mode = MODE_IDLE;
            ctx.active_mode.store(MODE_IDLE, Ordering::Release);
            st.hands_free_silence_deadline = None;
            st.hands_free_last_voice_at = None;
            st.idle_sleep_deadline = None;
            ctx.stop_mic_if_live();
            perform_local_barge_in(ctx, st, InterruptReason::UserCancel);
            if let Some(mut client) = st.client.take() {
                client.shutdown().await;
            }
            ctx.deps.audio.set_playback_keepalive(false);
            let conv_id = ctx.active_conv_id();
            if !conv_id.is_empty() {
                ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
            }
            ctx.set_state(LiveSessionState::Disconnected);
        }
        LiveCommand::SettingsUpdated(settings) => {
            if settings.voice.voice_transport_mode != VoiceTransportMode::Live {
                // Immediately release hardware & WS when user switches back to Cascade.
                st.uplink_pcm_buf.clear();
                st.activity_open = false;
                st.input_mode = MODE_IDLE;
                ctx.active_mode.store(MODE_IDLE, Ordering::Release);
                st.hands_free_silence_deadline = None;
                st.idle_sleep_deadline = None;
                ctx.stop_mic_if_live();
                if let Some(mut client) = st.client.take() {
                    client.shutdown().await;
                }
                ctx.deps.audio.set_playback_keepalive(false);
                ctx.set_state(LiveSessionState::Disconnected);
            }
        }
    }
}

async fn handle_audio_frame(ctx: &LiveActorCtx, st: &mut ActorState, frame: LiveAudioFrame) {
    if st.input_mode == MODE_IDLE {
        return;
    }

    match st.input_mode {
        MODE_HOLD => {
            st.uplink_pcm_buf.extend_from_slice(&frame.pcm_i16);
            if st.uplink_pcm_buf.len() > LIVE_MAX_PREBUFFER_SAMPLES {
                let excess = st.uplink_pcm_buf.len() - LIVE_MAX_PREBUFFER_SAMPLES;
                st.uplink_pcm_buf.drain(..excess);
            }
            if st.uplink_pcm_buf.len() >= LIVE_UPLINK_BATCH_SAMPLES {
                flush_uplink_pcm(ctx, st).await;
            }
        }
        MODE_HANDS_FREE => {
            let settings = ctx.load_settings();
            let now = Instant::now();
            let speech_detected = frame.vad_active || frame.rms >= DEFAULT_HANDS_FREE_RMS_THRESHOLD;

            if speech_detected {
                st.hands_free_last_voice_at = Some(now);
                st.hands_free_silence_deadline =
                    Some(now + ctx.hands_free_silence_duration(&settings));

                // Local immediate barge-in on AEC3-cleaned speech while model is speaking.
                if ctx.get_state() == LiveSessionState::Speaking || ctx.deps.audio.is_playing() {
                    perform_local_barge_in(ctx, st, InterruptReason::UserBargeIn);
                }

                if !st.activity_open {
                    if st.active_turn.is_none() {
                        st.active_turn = Some(LiveTurnAccumulator::new(
                            InputProvenance::UserVoiceHandsFree,
                        ));
                    }
                    st.turn_epoch = ctx.deps.audio.playback_epoch();
                    ctx.set_state(LiveSessionState::Listening);
                    if let Some(client) = st.client.as_ref()
                        && client.send_activity_start().await.is_ok()
                    {
                        st.activity_open = true;
                    }
                }
            }

            if st.activity_open {
                st.uplink_pcm_buf.extend_from_slice(&frame.pcm_i16);
                if st.uplink_pcm_buf.len() >= LIVE_UPLINK_BATCH_SAMPLES {
                    flush_uplink_pcm(ctx, st).await;
                }
            }
        }
        _ => {}
    }
}

async fn handle_live_event(ctx: &LiveActorCtx, st: &mut ActorState, ev: LiveSessionEvent) {
    let settings = ctx.load_settings();
    match ev {
        LiveSessionEvent::SetupComplete => {
            if ctx.get_state() == LiveSessionState::Connecting
                || ctx.get_state() == LiveSessionState::Reconnecting
            {
                ctx.set_state(LiveSessionState::Ready);
            }
        }
        LiveSessionEvent::AudioChunk {
            pcm_i16,
            sample_rate_hz,
        } => {
            if pcm_i16.is_empty() {
                return;
            }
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
                ctx.set_state(LiveSessionState::Speaking);
                let conv_id = ctx.active_conv_id();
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
            if let Some(turn) = st.active_turn.as_mut() {
                append_transcript(&mut turn.user_transcript, &text);
                let conv_id = ctx.active_conv_id();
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
            let turn = st.active_turn.get_or_insert_with(|| {
                let prov = if st.input_mode == MODE_HANDS_FREE {
                    InputProvenance::UserVoiceHandsFree
                } else {
                    InputProvenance::UserVoice
                };
                LiveTurnAccumulator::new(prov)
            });
            append_transcript(&mut turn.assistant_transcript, &text);
            let conv_id = ctx.active_conv_id();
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
            if let Some(turn) = st.active_turn.as_mut() {
                turn.usage = Some(convert_live_usage(meta));
            }
        }
        LiveSessionEvent::TurnComplete => {
            // Release any sub-70ms playout jitter tail immediately.
            ctx.deps.audio.flush_playback();
            persist_active_turn(ctx, st, false, None);
            let conv_id = ctx.active_conv_id();
            if !conv_id.is_empty() {
                ctx.deps
                    .runtime
                    .update_speech_axis(&conv_id, SpeechAxis::Silent);
            }
            if st.input_mode == MODE_HANDS_FREE {
                ctx.set_state(LiveSessionState::Listening);
                st.hands_free_silence_deadline =
                    Some(Instant::now() + ctx.hands_free_silence_duration(&settings));
            } else {
                ctx.set_state(LiveSessionState::Ready);
                st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(&settings));
            }
        }
        LiveSessionEvent::Interrupted => {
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
        // M5-PR1 intentionally does not register Live background delegation tools (M5-PR2a).
        LiveSessionEvent::ToolCall(_) | LiveSessionEvent::ToolCallCancellation(_) => {}
    }
}

async fn handle_timers(ctx: &LiveActorCtx, st: &mut ActorState) {
    let now = Instant::now();
    let settings = ctx.load_settings();

    // 1. Hands-Free VAD hangover -> emit `activityEnd` after user pauses speech.
    if st.input_mode == MODE_HANDS_FREE
        && st.activity_open
        && let Some(last_voice) = st.hands_free_last_voice_at
        && now.saturating_duration_since(last_voice) >= ctx.vad_hangover_duration()
    {
        flush_uplink_pcm(ctx, st).await;
        if let Some(client) = st.client.as_ref() {
            let _ = client.send_activity_end().await;
        }
        st.activity_open = false;
    }

    // 2. Hands-Free continuous silence timeout (default 18s) -> exit latch to warm standby.
    if st.input_mode == MODE_HANDS_FREE
        && ctx.get_state() != LiveSessionState::Speaking
        && !ctx.deps.audio.is_playing()
        && let Some(deadline) = st.hands_free_silence_deadline
        && now >= deadline
    {
        exit_hands_free_to_warm_standby(ctx, st, &settings).await;
    }

    // 3. Idle warm-standby sleep timeout (default 45s) -> close WS, drop keepalive, enter Sleeping.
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

async fn exit_hands_free_to_warm_standby(
    ctx: &LiveActorCtx,
    st: &mut ActorState,
    settings: &AppSettings,
) {
    flush_uplink_pcm(ctx, st).await;
    if st.activity_open
        && let Some(client) = st.client.as_ref()
    {
        let _ = client.send_activity_end().await;
        st.activity_open = false;
    }
    ctx.stop_mic_if_live();
    st.input_mode = MODE_IDLE;
    ctx.active_mode.store(MODE_IDLE, Ordering::Release);
    st.hands_free_silence_deadline = None;
    st.hands_free_last_voice_at = None;

    let conv_id = ctx.active_conv_id();
    if !conv_id.is_empty() {
        ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
    }
    if st.client.is_some() {
        ctx.set_state(LiveSessionState::Ready);
        st.idle_sleep_deadline = Some(Instant::now() + ctx.idle_sleep_duration(settings));
    }
}

async fn enter_idle_sleep(ctx: &LiveActorCtx, st: &mut ActorState) {
    st.idle_sleep_deadline = None;
    st.hands_free_silence_deadline = None;
    st.uplink_pcm_buf.clear();
    st.activity_open = false;
    st.input_mode = MODE_IDLE;
    ctx.active_mode.store(MODE_IDLE, Ordering::Release);
    ctx.stop_mic_if_live();

    if let Some(mut client) = st.client.take() {
        client.shutdown().await;
    }
    // Release AEC3 keepalive so OS audio hardware idles cleanly (0 mic, 0 output, 0 WS).
    ctx.deps.audio.set_playback_keepalive(false);
    ctx.set_state(LiveSessionState::Sleeping);
}

fn perform_local_barge_in(ctx: &LiveActorCtx, st: &mut ActorState, reason: InterruptReason) {
    let _ = ctx.deps.audio.clear_playback();
    st.turn_epoch = ctx.deps.audio.playback_epoch();
    if let Some(client) = st.client.as_ref() {
        client.mark_local_barge_in();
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
    let conv_id = ctx.active_conv_id();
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
    if let Err(err) = ctx.deps.runtime.persist_live_turn(req) {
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
    let chunk = std::mem::take(&mut st.uplink_pcm_buf);
    if let Err(err) = client.send_audio_chunk_16k(&chunk).await {
        (ctx.deps.on_notice)(
            "live_uplink_send_failed".to_owned(),
            format!("Live 音频上行发送失败：{err}"),
        );
    }
}

async fn ensure_connected(
    ctx: &LiveActorCtx,
    st: &mut ActorState,
    settings: &AppSettings,
) -> Result<(), String> {
    ctx.set_state(LiveSessionState::Connecting);
    let live_cfg = ctx.build_live_config(settings)?;
    match GeminiLiveClient::connect(live_cfg, ctx.shutdown.clone()).await {
        Ok(client) => {
            st.client = Some(client);
            ctx.set_state(LiveSessionState::Ready);
            Ok(())
        }
        Err(err) => Err(format!("Live 通道连接失败（已自动回退标准级联）：{err}")),
    }
}

async fn attempt_reconnect_or_fallback(ctx: &LiveActorCtx, st: &mut ActorState, reason: &str) {
    if let Some(mut old) = st.client.take() {
        old.shutdown().await;
    }
    ctx.set_state(LiveSessionState::Reconnecting);
    let settings = ctx.load_settings();

    for attempt in 1..=MAX_LIVE_RECONNECT_ATTEMPTS {
        if ctx.shutdown.is_cancelled() {
            return;
        }
        let Ok(live_cfg) = ctx.build_live_config(&settings) else {
            break;
        };
        if let Ok(client) = GeminiLiveClient::connect(live_cfg, ctx.shutdown.clone()).await {
            st.client = Some(client);
            ctx.set_state(LiveSessionState::Ready);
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
    if let Some(mut client) = st.client.take() {
        client.shutdown().await;
    }
    st.uplink_pcm_buf.clear();
    st.activity_open = false;
    st.input_mode = MODE_IDLE;
    ctx.active_mode.store(MODE_IDLE, Ordering::Release);
    st.hands_free_silence_deadline = None;
    st.idle_sleep_deadline = None;
    ctx.stop_mic_if_live();
    // Immediately release keepalive & playback so Cascade owns the audio path cleanly.
    ctx.deps.audio.set_playback_keepalive(false);
    let _ = ctx.deps.audio.clear_playback();
    ctx.fallback_active.store(true, Ordering::Release);
    ctx.set_state(LiveSessionState::Fallback);

    let conv_id = ctx.active_conv_id();
    if !conv_id.is_empty() {
        ctx.deps.runtime.update_input_axis(&conv_id, InputAxis::Off);
        ctx.deps
            .runtime
            .update_speech_axis(&conv_id, SpeechAxis::Silent);
    }

    (ctx.deps.on_notice)("live_fallback_cascade".to_owned(), reason.clone());
    (ctx.deps.on_fallback)(reason);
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
    use furifuri_voice::gemini_live::test_mock_server::spawn_scripted_live_server;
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
        fallbacks: Arc<Mutex<Vec<String>>>,
        notices: Arc<Mutex<Vec<(String, String)>>>,
        shutdown: CancellationToken,
    }

    impl TestFixture {
        fn new(label: &str, rt_handle: &tokio::runtime::Handle) -> Self {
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

            let secrets: Arc<dyn SecretStore> =
                Arc::new(StaticSecretStore(Mutex::new(Some("AIzaMockLiveTestKey123".into()))));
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
            let audio = Arc::new(AudioEngine::with_no_devices_for_test());
            let fallbacks = Arc::new(Mutex::new(Vec::new()));
            let notices = Arc::new(Mutex::new(Vec::new()));
            let shutdown = CancellationToken::new();

            let fb_clone = Arc::clone(&fallbacks);
            let notice_clone = Arc::clone(&notices);
            let coordinator = LiveCoordinator::spawn(
                rt_handle,
                LiveCoordinatorDeps {
                    runtime: runtime.clone(),
                    audio: Arc::clone(&audio),
                    settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
                    secrets,
                    memory_store: Some(Arc::clone(&store) as Arc<dyn MemoryStore>),
                    voice_mock_mode: Arc::new(AtomicBool::new(true)),
                    active_conversation_id: Arc::new(|| "conv-live-1".to_owned()),
                    on_fallback: Arc::new(move |reason| {
                        fb_clone.lock().unwrap().push(reason);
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

        // 1. Hold mode turn: PttStarted -> PCM -> PttEnded(false)
        fx.coordinator.on_ptt_started();
        assert!(
            wait_until(Duration::from_secs(2), || {
                fx.coordinator.state() == LiveSessionState::Listening
            })
            .await
        );
        assert!(fx.audio.is_playback_keepalive());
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

        // 3. Tap-to-Latch Hands-Free turn -> VAD speech -> hangover -> silence auto-exit -> SQLite ord = 3 (tainted!)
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

        // Continuous silence (160ms) must exit hands-free cleanly to warm Ready & stop mic.
        assert!(
            wait_until(Duration::from_secs(2), || {
                !fx.coordinator.is_capturing_live()
            })
            .await,
            "Hands-free silence timeout must stop capture automatically"
        );

        // 4. Idle sleep (220ms) must close WS, drop keepalive, keep resumption_handle, enter Sleeping!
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

    #[test]
    fn live_coordinator_local_barge_in_advances_epoch_and_persists_interrupted_turn() {
        let rt = test_rt();
        rt.block_on(async {
        let (ws_url, server_task) = spawn_scripted_live_server(500).await;
        let handle = tokio::runtime::Handle::current();
        let fx = TestFixture::new("barge-in", &handle);
        fx.coordinator.set_endpoint_override(Some(ws_url));

        // Start a Hold turn and release -> mock server starts speaking and holds open 500ms.
        fx.coordinator.on_ptt_started();
        assert!(
            wait_until(Duration::from_secs(2), || {
                fx.coordinator.state() == LiveSessionState::Listening
            })
            .await
        );
        fx.coordinator.push_capture_frame(&[100i16; 640], true, 0.2);
        fx.coordinator.on_ptt_ended(false);

        assert!(
            wait_until(Duration::from_secs(2), || {
                fx.coordinator.state() == LiveSessionState::Speaking
            })
            .await,
            "expected LiveCoordinator to enter Speaking"
        );
        let epoch_before = fx.audio.playback_epoch();

        // User barges in mid-speech via new PTT press!
        fx.coordinator.on_ptt_started();
        assert!(
            wait_until(Duration::from_secs(2), || {
                fx.audio.playback_epoch() > epoch_before
                    && fx.store.list_turns("conv-live-1").unwrap().len() == 1
            })
            .await,
            "local barge-in must advance playback epoch and persist interrupted turn"
        );
        let turns = fx.store.list_turns("conv-live-1").unwrap();
        assert_eq!(turns[0].status, TurnStatus::Interrupted);

        fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
        server_task.abort();
        });
    }

    #[test]
    fn live_coordinator_connection_failure_falls_back_to_cascade_and_releases_keepalive() {
        let rt = test_rt();
        rt.block_on(async {
        // Bind and immediately drop a std TcpListener so the port refuses connections immediately.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);

        let handle = tokio::runtime::Handle::current();
        let fx = TestFixture::new("fallback", &handle);
        fx.coordinator
            .set_endpoint_override(Some(format!("ws://{closed_addr}/ws/dead")));

        fx.coordinator.on_ptt_started();

        assert!(
            wait_until(Duration::from_secs(2), || {
                fx.coordinator.state() == LiveSessionState::Fallback
            })
            .await,
            "unreachable endpoint must transition LiveCoordinator into Fallback"
        );
        assert!(fx.coordinator.is_in_fallback());
        assert!(
            !fx.audio.is_playback_keepalive(),
            "Fallback must immediately release AEC3 playback keepalive"
        );
        assert!(
            !fx.fallbacks.lock().unwrap().is_empty(),
            "Fallback must invoke Cascade handoff callback"
        );
        assert!(
            fx.notices
                .lock()
                .unwrap()
                .iter()
                .any(|(code, _)| code == "live_fallback_cascade")
        );

        let t0 = Instant::now();
        fx.coordinator.shutdown(LIVE_SHUTDOWN_HARD_BUDGET).await;
        assert!(t0.elapsed() <= Duration::from_millis(35));
        });
    }
}
