//! Full-duplex Gemini Live (`gemini-live-1`) `BidiGenerateContent` WebSocket client.
//!
//! Protocol & security invariants:
//! - Reuses [`crate::ws_proxy::connect_websocket`] (direct / HTTP `CONNECT` / `SOCKS5h` +
//!   `rustls/ring`, zero `aws-lc-sys`);
//! - API key is sent strictly via the `x-goog-api-key` HTTP upgrade header (never in URL query
//!   strings, and scrubbed from all diagnostics via [`furifuri_net::redact_secrets`]);
//! - Disables server-side automatic activity detection (`automaticActivityDetection.disabled = true`)
//!   so Rust PTT / VAD explicitly frames turns with `activityStart` / `activityEnd`;
//! - Supports `sessionResumption`, `contextWindowCompression.slidingWindow`, `goAway`,
//!   `inputAudioTranscription`, `outputAudioTranscription`, `usageMetadata`, and full
//!   `toolCall` / `toolCallCancellation` / `toolResponse` (including `scheduling`) wire DTOs;
//! - Drops residual downlink audio after local barge-in or server `interrupted: true` until the
//!   next turn begins;
//! - Hard `<= 25ms` shutdown budget so closing Live never threatens the host `150ms` quit deadline.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use furifuri_core::{
    DEFAULT_GEMINI_API_BASE_URL, DEFAULT_LIVE_MODEL, LiveFunctionDeclaration, LiveSessionEvent,
    LiveToolCall, LiveToolCallCancellation, LiveToolResponse, LiveUsageMetadata, ProviderConfig,
};
use furifuri_net::redact_secrets;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::VoiceError;
use crate::gemini_stt::build_gemini_live_ws_url;
use crate::ws_proxy::{
    ProxyWebSocketStream, WsMessage, WsProxyRoute, connect_websocket, parse_proxy_route,
};

/// Default downlink sample rate emitted by Gemini Live (`audio/pcm;rate=24000`).
pub const LIVE_OUTPUT_SAMPLE_RATE_HZ: u32 = 24_000;

/// Uplink PCM sample rate required by Gemini Live (`audio/pcm;rate=16000`).
pub const LIVE_INPUT_SAMPLE_RATE_HZ: u32 = 16_000;

/// Hard upper bound for graceful shutdown of the WebSocket session (keeps host within `150ms`).
pub const LIVE_SHUTDOWN_HARD_BUDGET: Duration = Duration::from_millis(25);

/// Internal graceful WS close wait before aborting the background I/O task.
const LIVE_GRACEFUL_CLOSE_WAIT: Duration = Duration::from_millis(16);

/// Bounded drain window after `ActivityEnd` / `ClientContentTurnComplete` while a prior local
/// barge-in is awaiting the old turn's `interrupted: true` / `turnComplete: true` boundary.
/// If the server skips `interrupted: true` entirely, this guarantees zero permanent audio silence.
pub const LIVE_BARGE_IN_DRAIN_FAILSAFE: Duration = Duration::from_millis(280);

/// Bounded uplink command channel capacity.
const LIVE_CMD_CHANNEL_CAPACITY: usize = 256;

/// Bounded downlink event channel capacity.
const LIVE_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Configuration for opening a [`GeminiLiveClient`] session.
///
/// Implements manual [`std::fmt::Debug`] so `api_key`, `extra_secrets_to_redact`, and any
/// proxy credentials in `provider_config` are never formatted in plaintext.
#[derive(Clone)]
pub struct GeminiLiveConfig {
    /// Base HTTP/HTTPS/WS/WSS URL (defaults to `DEFAULT_GEMINI_API_BASE_URL`).
    pub api_base_url: String,
    /// Optional explicit full `ws://` or `wss://` endpoint URL override (for mock tests or gateways).
    pub endpoint_url: Option<String>,
    /// Gemini API key (passed strictly via `x-goog-api-key` upgrade header).
    pub api_key: String,
    /// Additional host secrets (e.g. proxy credentials) to scrub from all post-connect diagnostics.
    pub extra_secrets_to_redact: Vec<String>,
    /// Live model name (e.g. `"gemini-live-1"`, normalized to `"models/{model}"`).
    pub model: String,
    /// Optional prebuilt voice name (mapped from `VoiceSettings::tts_voice`, e.g. `"Kore"`).
    pub voice_name: Option<String>,
    /// Optional system instruction (Persona + concise spoken guidance).
    pub system_instruction: Option<String>,
    /// Optional session resumption handle from a previous `SessionResumptionUpdate`.
    pub resumption_handle: Option<String>,
    /// Optional Live tool declarations (defaults to empty in M5-PR1; populated by M5-PR2a).
    pub tools: Vec<LiveFunctionDeclaration>,
    /// Provider network/proxy configuration reused by [`connect_websocket`].
    pub provider_config: ProviderConfig,
    /// TCP/TLS/WS handshake timeout.
    pub connect_timeout: Duration,
    /// Setup handshake (`setupComplete`) timeout.
    pub setup_timeout: Duration,
}

impl std::fmt::Debug for GeminiLiveConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_key = if self.api_key.trim().is_empty() {
            ""
        } else {
            "[REDACTED]"
        };
        f.debug_struct("GeminiLiveConfig")
            .field("api_base_url", &self.api_base_url)
            .field("endpoint_url", &self.endpoint_url)
            .field("api_key", &redacted_key)
            .field("extra_secrets_count", &self.extra_secrets_to_redact.len())
            .field("model", &self.model)
            .field("voice_name", &self.voice_name)
            .field("has_system_instruction", &self.system_instruction.is_some())
            .field("has_resumption_handle", &self.resumption_handle.is_some())
            .field("tools_count", &self.tools.len())
            .field("has_proxy", &self.provider_config.proxy_url.is_some())
            .field("force_direct", &self.provider_config.force_direct)
            .field("connect_timeout", &self.connect_timeout)
            .field("setup_timeout", &self.setup_timeout)
            .finish()
    }
}

impl Default for GeminiLiveConfig {
    fn default() -> Self {
        Self {
            api_base_url: DEFAULT_GEMINI_API_BASE_URL.to_owned(),
            endpoint_url: None,
            api_key: String::new(),
            extra_secrets_to_redact: Vec::new(),
            model: DEFAULT_LIVE_MODEL.to_owned(),
            voice_name: None,
            system_instruction: None,
            resumption_handle: None,
            tools: Vec::new(),
            provider_config: ProviderConfig::default(),
            connect_timeout: Duration::from_secs(10),
            setup_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug)]
enum LiveOutboundCmd {
    JsonText(String),
    ActivityEnd(String),
    ClientContentTurnComplete(String),
    Shutdown,
}

/// Cloneable uplink sender handle for [`GeminiLiveClient`] allowing full-duplex concurrent sends
/// while another task awaits [`GeminiLiveClient::next_event`].
#[derive(Clone)]
pub struct GeminiLiveSender {
    cmd_tx: mpsc::Sender<LiveOutboundCmd>,
    drop_audio_until_next_turn: Arc<AtomicBool>,
    local_barge_in_pending: Arc<AtomicBool>,
    new_turn_uplink_sent: Arc<AtomicBool>,
}

impl GeminiLiveSender {
    /// Sends a 16 kHz mono signed 16-bit PCM chunk over `realtimeInput.audio`.
    pub async fn send_audio_chunk_16k(&self, pcm_i16: &[i16]) -> Result<(), VoiceError> {
        if pcm_i16.is_empty() {
            return Ok(());
        }
        let payload = build_audio_chunk_frame(pcm_i16);
        self.cmd_tx
            .send(LiveOutboundCmd::JsonText(payload))
            .await
            .map_err(|_| VoiceError::Internal("Gemini Live session is closed".into()))
    }

    /// Non-blocking variant of [`Self::send_audio_chunk_16k`] suitable for high-frequency audio loops.
    pub fn try_send_audio_chunk_16k(&self, pcm_i16: &[i16]) -> Result<(), VoiceError> {
        if pcm_i16.is_empty() {
            return Ok(());
        }
        let payload = build_audio_chunk_frame(pcm_i16);
        self.cmd_tx
            .try_send(LiveOutboundCmd::JsonText(payload))
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => {
                    VoiceError::Internal("Gemini Live uplink queue full".into())
                }
                mpsc::error::TrySendError::Closed(_) => {
                    VoiceError::Internal("Gemini Live session is closed".into())
                }
            })
    }

    /// Sends `realtimeInput.activityStart` marking the start of user speech.
    pub async fn send_activity_start(&self) -> Result<(), VoiceError> {
        let payload = serde_json::to_string(&json!({
            "realtimeInput": {
                "activityStart": {}
            }
        }))
        .unwrap_or_default();
        self.cmd_tx
            .send(LiveOutboundCmd::JsonText(payload))
            .await
            .map_err(|_| VoiceError::Internal("Gemini Live session is closed".into()))
    }

    /// Sends `realtimeInput.activityEnd` marking the end of user speech and arming downlink audio.
    pub async fn send_activity_end(&self) -> Result<(), VoiceError> {
        let payload = serde_json::to_string(&json!({
            "realtimeInput": {
                "activityEnd": {}
            }
        }))
        .unwrap_or_default();
        self.cmd_tx
            .send(LiveOutboundCmd::ActivityEnd(payload))
            .await
            .map_err(|_| VoiceError::Internal("Gemini Live session is closed".into()))
    }

    /// Sends a text `clientContent` user turn (or context turn when `turn_complete == false`).
    pub async fn send_client_content_text(
        &self,
        text: &str,
        turn_complete: bool,
    ) -> Result<(), VoiceError> {
        let payload = serde_json::to_string(&json!({
            "clientContent": {
                "turns": [
                    {
                        "role": "user",
                        "parts": [{ "text": text }]
                    }
                ],
                "turnComplete": turn_complete
            }
        }))
        .map_err(|err| VoiceError::Internal(format!("serialize clientContent: {err}")))?;

        let cmd = if turn_complete {
            LiveOutboundCmd::ClientContentTurnComplete(payload)
        } else {
            LiveOutboundCmd::JsonText(payload)
        };
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|_| VoiceError::Internal("Gemini Live session is closed".into()))
    }

    /// Sends `toolResponse.functionResponses[]` (including optional `scheduling` wire field).
    pub async fn send_tool_responses(
        &self,
        responses: Vec<LiveToolResponse>,
    ) -> Result<(), VoiceError> {
        if responses.is_empty() {
            return Ok(());
        }
        let payload = serde_json::to_string(&json!({
            "toolResponse": {
                "functionResponses": responses
            }
        }))
        .map_err(|err| VoiceError::Internal(format!("serialize toolResponse: {err}")))?;
        self.cmd_tx
            .send(LiveOutboundCmd::JsonText(payload))
            .await
            .map_err(|_| VoiceError::Internal("Gemini Live session is closed".into()))
    }

    /// Marks a local barge-in so any in-flight downlink audio chunks from the interrupted turn
    /// are immediately discarded until the server closes that interrupted turn (`interrupted: true`
    /// or `turnComplete: true`) or proves entry into the new turn (`inputTranscription` / `toolCall`
    /// after new-turn uplink), or the bounded drain failsafe expires.
    pub fn mark_local_barge_in(&self) {
        self.new_turn_uplink_sent.store(false, Ordering::Release);
        self.drop_audio_until_next_turn
            .store(true, Ordering::Release);
        self.local_barge_in_pending.store(true, Ordering::Release);
    }

    /// Explicitly clears any active local barge-in audio suppression gate (e.g. when the
    /// coordinator observes new-turn server activity or the bounded drain failsafe fires).
    pub fn clear_local_barge_in_gate(&self) {
        self.local_barge_in_pending.store(false, Ordering::Release);
        self.new_turn_uplink_sent.store(false, Ordering::Release);
        self.drop_audio_until_next_turn
            .store(false, Ordering::Release);
    }

    /// Returns whether residual downlink audio is currently being dropped after barge-in/interrupt.
    pub fn is_dropping_residual_audio(&self) -> bool {
        self.drop_audio_until_next_turn.load(Ordering::Acquire)
    }
}

/// Active full-duplex Gemini Live WebSocket session.
pub struct GeminiLiveClient {
    sender: GeminiLiveSender,
    event_rx: mpsc::Receiver<LiveSessionEvent>,
    task_cancel: CancellationToken,
    task_handle: Option<JoinHandle<()>>,
}

impl GeminiLiveClient {
    /// Connects to Gemini Live via `ws_proxy`, sends the `setup` frame, waits for `setupComplete`,
    /// and starts the full-duplex background reader/writer task.
    pub async fn connect(
        config: GeminiLiveConfig,
        cancel: CancellationToken,
    ) -> Result<Self, VoiceError> {
        let api_key = config.api_key.trim().to_owned();
        if api_key.is_empty() {
            return Err(VoiceError::AuthError(
                "Gemini API key is required for Gemini Live".into(),
            ));
        }

        let ws_url = resolve_live_ws_url(&config)?;
        let setup_json = build_live_setup_frame(&config)?;

        let mut all_secrets: Vec<String> = Vec::with_capacity(1 + config.extra_secrets_to_redact.len());
        all_secrets.push(api_key.clone());
        for s in &config.extra_secrets_to_redact {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !all_secrets.iter().any(|existing| existing == trimmed) {
                all_secrets.push(trimmed.to_owned());
            }
        }
        if let Some(proxy_url) = config.provider_config.proxy_url.as_deref()
            && let Ok(WsProxyRoute::HttpConnect(ep) | WsProxyRoute::Socks5h(ep)) =
                parse_proxy_route(proxy_url)
        {
            if let Some(u) = ep.username.filter(|s| !s.is_empty()) {
                all_secrets.push(u);
            }
            if let Some(p) = ep.password.filter(|s| !s.is_empty()) {
                all_secrets.push(p);
            }
        }
        let secret_refs: Vec<&str> = all_secrets.iter().map(String::as_str).collect();

        let headers = vec![("x-goog-api-key".to_owned(), api_key.clone())];
        let mut ws = connect_websocket(
            &ws_url,
            &headers,
            &config.provider_config,
            config.connect_timeout,
            None,
            &secret_refs,
            cancel.clone(),
        )
        .await?;

        // Send initial setup frame.
        ws.send(WsMessage::Text(setup_json.into()))
            .await
            .map_err(|err| {
                VoiceError::NetworkError(format!("failed to send Live setup frame: {err}"))
                    .redacted(&secret_refs)
            })?;

        // Await `setupComplete` before surfacing a ready session so connection/auth/model errors
        // trigger fast automatic fallback to Cascade.
        let (event_tx, event_rx) = mpsc::channel(LIVE_EVENT_CHANNEL_CAPACITY);
        let drop_audio = Arc::new(AtomicBool::new(false));
        let local_barge_in_pending = Arc::new(AtomicBool::new(false));
        let new_turn_uplink_sent = Arc::new(AtomicBool::new(false));
        let pre_events = await_setup_complete(
            &mut ws,
            config.setup_timeout,
            &cancel,
            &secret_refs,
            &drop_audio,
            &local_barge_in_pending,
            &new_turn_uplink_sent,
        )
        .await?;

        for ev in pre_events {
            let _ = event_tx.send(ev).await;
        }

        let (cmd_tx, cmd_rx) = mpsc::channel(LIVE_CMD_CHANNEL_CAPACITY);
        let task_cancel = cancel.child_token();
        let loop_cancel = task_cancel.clone();
        let loop_drop_audio = Arc::clone(&drop_audio);
        let loop_barge_in = Arc::clone(&local_barge_in_pending);
        let loop_new_turn_uplink = Arc::clone(&new_turn_uplink_sent);

        let task_handle = tokio::spawn(async move {
            run_live_io_loop(
                ws,
                cmd_rx,
                event_tx,
                loop_drop_audio,
                loop_barge_in,
                loop_new_turn_uplink,
                all_secrets,
                loop_cancel,
            )
            .await;
        });

        Ok(Self {
            sender: GeminiLiveSender {
                cmd_tx,
                drop_audio_until_next_turn: drop_audio,
                local_barge_in_pending,
                new_turn_uplink_sent,
            },
            event_rx,
            task_cancel,
            task_handle: Some(task_handle),
        })
    }

    /// Returns a cloneable uplink sender handle for concurrent full-duplex writes.
    pub fn sender(&self) -> GeminiLiveSender {
        self.sender.clone()
    }

    /// Sends a 16 kHz mono signed 16-bit PCM chunk over `realtimeInput.audio`.
    pub async fn send_audio_chunk_16k(&self, pcm_i16: &[i16]) -> Result<(), VoiceError> {
        self.sender.send_audio_chunk_16k(pcm_i16).await
    }

    /// Non-blocking uplink send for 16 kHz PCM16 frames.
    pub fn try_send_audio_chunk_16k(&self, pcm_i16: &[i16]) -> Result<(), VoiceError> {
        self.sender.try_send_audio_chunk_16k(pcm_i16)
    }

    /// Sends `realtimeInput.activityStart`.
    pub async fn send_activity_start(&self) -> Result<(), VoiceError> {
        self.sender.send_activity_start().await
    }

    /// Sends `realtimeInput.activityEnd`.
    pub async fn send_activity_end(&self) -> Result<(), VoiceError> {
        self.sender.send_activity_end().await
    }

    /// Sends a text `clientContent` turn.
    pub async fn send_client_content_text(
        &self,
        text: &str,
        turn_complete: bool,
    ) -> Result<(), VoiceError> {
        self.sender
            .send_client_content_text(text, turn_complete)
            .await
    }

    /// Sends `toolResponse.functionResponses[]`.
    pub async fn send_tool_responses(
        &self,
        responses: Vec<LiveToolResponse>,
    ) -> Result<(), VoiceError> {
        self.sender.send_tool_responses(responses).await
    }

    /// Marks local barge-in to drop residual downlink audio chunks until the old turn closes.
    pub fn mark_local_barge_in(&self) {
        self.sender.mark_local_barge_in();
    }

    /// Explicitly clears any active local barge-in downlink audio suppression gate.
    pub fn clear_local_barge_in_gate(&self) {
        self.sender.clear_local_barge_in_gate();
    }

    /// Cancel-safe receive of the next [`LiveSessionEvent`] from the background I/O task.
    pub async fn next_event(&mut self) -> Option<LiveSessionEvent> {
        self.event_rx.recv().await
    }

    /// Gracefully shuts down the WebSocket and background task within a hard `<= 25ms` budget.
    pub async fn shutdown(&mut self) {
        let _ = self.sender.cmd_tx.try_send(LiveOutboundCmd::Shutdown);
        self.task_cancel.cancel();

        if let Some(mut handle) = self.task_handle.take()
            && tokio::time::timeout(LIVE_GRACEFUL_CLOSE_WAIT, &mut handle)
                .await
                .is_err()
        {
            handle.abort();
        }
    }
}

impl Drop for GeminiLiveClient {
    fn drop(&mut self) {
        let _ = self.sender.cmd_tx.try_send(LiveOutboundCmd::Shutdown);
        self.task_cancel.cancel();
        if let Some(handle) = self.task_handle.take() {
            handle.abort();
        }
    }
}

/// Resolves the WebSocket URL for Gemini Live, supporting explicit `ws://` / `wss://` endpoint
/// overrides (for local Mock tests) as well as standard `api_base_url` derivation.
pub fn resolve_live_ws_url(config: &GeminiLiveConfig) -> Result<String, VoiceError> {
    if let Some(ref explicit) = config.endpoint_url {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let parsed = Url::parse(trimmed).map_err(|err| {
                VoiceError::InvalidConfig(format!("invalid Gemini Live endpoint_url: {err}"))
            })?;
            match parsed.scheme() {
                "ws" | "wss" => {}
                other => {
                    return Err(VoiceError::InvalidConfig(format!(
                        "unsupported Gemini Live endpoint_url scheme `{other}` (expected ws or wss)"
                    )));
                }
            }
            if parsed.query_pairs().any(|(k, _)| k.eq_ignore_ascii_case("key")) {
                return Err(VoiceError::InvalidConfig(
                    "Gemini Live endpoint_url must never embed API keys in query string".into(),
                ));
            }
            return Ok(trimmed.to_owned());
        }
    }
    build_gemini_live_ws_url(&config.api_base_url)
}

fn normalize_live_model(model: &str) -> Result<String, VoiceError> {
    let trimmed = model.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(VoiceError::InvalidConfig(
            "Gemini Live model name must not be empty".into(),
        ));
    }
    if trimmed.starts_with("models/") {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("models/{trimmed}"))
    }
}

/// Builds the serialized Gemini Live `setup` JSON frame.
pub fn build_live_setup_frame(config: &GeminiLiveConfig) -> Result<String, VoiceError> {
    let model = normalize_live_model(&config.model)?;

    let mut generation_config = Map::new();
    generation_config.insert("responseModalities".to_owned(), json!(["AUDIO"]));
    if let Some(voice) = config
        .voice_name
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        generation_config.insert(
            "speechConfig".to_owned(),
            json!({
                "voiceConfig": {
                    "prebuiltVoiceConfig": {
                        "voiceName": voice
                    }
                }
            }),
        );
    }

    let mut setup = Map::new();
    setup.insert("model".to_owned(), Value::String(model));
    setup.insert(
        "generationConfig".to_owned(),
        Value::Object(generation_config),
    );

    if let Some(sys) = config
        .system_instruction
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        setup.insert(
            "systemInstruction".to_owned(),
            json!({
                "parts": [{ "text": sys }]
            }),
        );
    }

    setup.insert("inputAudioTranscription".to_owned(), json!({}));
    setup.insert("outputAudioTranscription".to_owned(), json!({}));
    setup.insert(
        "realtimeInputConfig".to_owned(),
        json!({
            "automaticActivityDetection": {
                "disabled": true
            }
        }),
    );

    if let Some(handle) = config
        .resumption_handle
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        setup.insert(
            "sessionResumption".to_owned(),
            json!({
                "handle": handle
            }),
        );
    } else {
        setup.insert("sessionResumption".to_owned(), json!({}));
    }

    setup.insert(
        "contextWindowCompression".to_owned(),
        json!({
            "slidingWindow": {}
        }),
    );

    if !config.tools.is_empty() {
        setup.insert(
            "tools".to_owned(),
            json!([
                {
                    "functionDeclarations": config.tools
                }
            ]),
        );
    }

    serde_json::to_string(&json!({ "setup": Value::Object(setup) }))
        .map_err(|err| VoiceError::Internal(format!("failed to serialize setup frame: {err}")))
}

fn build_audio_chunk_frame(pcm_i16: &[i16]) -> String {
    let mut bytes = Vec::with_capacity(pcm_i16.len() * 2);
    for &s in pcm_i16 {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    let data_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    serde_json::to_string(&json!({
        "realtimeInput": {
            "audio": {
                "mimeType": "audio/pcm;rate=16000",
                "data": data_b64
            }
        }
    }))
    .unwrap_or_default()
}

async fn await_setup_complete(
    ws: &mut ProxyWebSocketStream,
    timeout: Duration,
    cancel: &CancellationToken,
    secrets: &[&str],
    drop_audio: &AtomicBool,
    local_barge_in_pending: &AtomicBool,
    new_turn_uplink_sent: &AtomicBool,
) -> Result<Vec<LiveSessionEvent>, VoiceError> {
    let timeout_ms = timeout.as_millis().min(u64::MAX as u128) as u64;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut collected = Vec::new();

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(VoiceError::StartupTimeout { timeout_ms });
        }

        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(VoiceError::Cancelled),
            res = tokio::time::timeout(remaining, ws.next()) => {
                match res {
                    Ok(item) => item,
                    Err(_) => return Err(VoiceError::StartupTimeout { timeout_ms }),
                }
            }
        };

        match next {
            Some(Ok(WsMessage::Text(text))) => {
                let events = parse_server_json_events_with_barge_in(
                    text.as_str(),
                    drop_audio,
                    local_barge_in_pending,
                    new_turn_uplink_sent,
                );
                let got_setup = events
                    .iter()
                    .any(|e| matches!(e, LiveSessionEvent::SetupComplete));
                collected.extend(events);
                if got_setup {
                    return Ok(collected);
                }
            }
            Some(Ok(WsMessage::Binary(bin))) => {
                if let Ok(text) = std::str::from_utf8(&bin) {
                    let events = parse_server_json_events_with_barge_in(
                        text,
                        drop_audio,
                        local_barge_in_pending,
                        new_turn_uplink_sent,
                    );
                    let got_setup = events
                        .iter()
                        .any(|e| matches!(e, LiveSessionEvent::SetupComplete));
                    collected.extend(events);
                    if got_setup {
                        return Ok(collected);
                    }
                }
            }
            Some(Ok(WsMessage::Ping(payload))) => {
                let _ = ws.send(WsMessage::Pong(payload)).await;
            }
            Some(Ok(WsMessage::Pong(_))) | Some(Ok(WsMessage::Frame(_))) => {}
            Some(Ok(WsMessage::Close(frame))) => {
                let reason = frame
                    .map(|f| format!("code={} reason={}", f.code, f.reason))
                    .unwrap_or_else(|| "closed by server".to_owned());
                return Err(VoiceError::NetworkError(format!(
                    "Gemini Live closed before setupComplete ({reason})"
                ))
                .redacted(secrets));
            }
            Some(Err(err)) => {
                return Err(VoiceError::NetworkError(format!(
                    "Gemini Live read error during setup: {err}"
                ))
                .redacted(secrets));
            }
            None => {
                return Err(VoiceError::NetworkError(
                    "Gemini Live stream ended before setupComplete".into(),
                ));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_live_io_loop(
    mut ws: ProxyWebSocketStream,
    mut cmd_rx: mpsc::Receiver<LiveOutboundCmd>,
    event_tx: mpsc::Sender<LiveSessionEvent>,
    drop_audio: Arc<AtomicBool>,
    local_barge_in_pending: Arc<AtomicBool>,
    new_turn_uplink_sent: Arc<AtomicBool>,
    secrets: Vec<String>,
    cancel: CancellationToken,
) {
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let mut disconnect_reason: Option<String> = None;
    let mut barge_in_drain_deadline: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = tokio::time::timeout(
                    Duration::from_millis(10),
                    ws.send(WsMessage::Close(None)),
                )
                .await;
                break;
            }
            _ = sleep_until_opt(barge_in_drain_deadline) => {
                barge_in_drain_deadline = None;
                if local_barge_in_pending.swap(false, Ordering::AcqRel) {
                    new_turn_uplink_sent.store(false, Ordering::Release);
                    drop_audio.store(false, Ordering::Release);
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(LiveOutboundCmd::JsonText(text)) => {
                        if local_barge_in_pending.load(Ordering::Acquire) {
                            new_turn_uplink_sent.store(true, Ordering::Release);
                        }
                        if let Err(err) = ws.send(WsMessage::Text(text.into())).await {
                            disconnect_reason = Some(redact_secrets(
                                &format!("write failed: {err}"),
                                &secret_refs,
                            ));
                            break;
                        }
                    }
                    Some(LiveOutboundCmd::ActivityEnd(text)) => {
                        if local_barge_in_pending.load(Ordering::Acquire) {
                            new_turn_uplink_sent.store(true, Ordering::Release);
                            barge_in_drain_deadline =
                                Some(tokio::time::Instant::now() + LIVE_BARGE_IN_DRAIN_FAILSAFE);
                        } else {
                            drop_audio.store(false, Ordering::Release);
                        }
                        if let Err(err) = ws.send(WsMessage::Text(text.into())).await {
                            disconnect_reason = Some(redact_secrets(
                                &format!("write activityEnd failed: {err}"),
                                &secret_refs,
                            ));
                            break;
                        }
                    }
                    Some(LiveOutboundCmd::ClientContentTurnComplete(text)) => {
                        if local_barge_in_pending.load(Ordering::Acquire) {
                            new_turn_uplink_sent.store(true, Ordering::Release);
                            barge_in_drain_deadline =
                                Some(tokio::time::Instant::now() + LIVE_BARGE_IN_DRAIN_FAILSAFE);
                        } else {
                            drop_audio.store(false, Ordering::Release);
                        }
                        if let Err(err) = ws.send(WsMessage::Text(text.into())).await {
                            disconnect_reason = Some(redact_secrets(
                                &format!("write clientContent failed: {err}"),
                                &secret_refs,
                            ));
                            break;
                        }
                    }
                    Some(LiveOutboundCmd::Shutdown) | None => {
                        let _ = tokio::time::timeout(
                            Duration::from_millis(10),
                            ws.send(WsMessage::Close(None)),
                        )
                        .await;
                        break;
                    }
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(WsMessage::Text(text))) => {
                        let events = parse_server_json_events_with_barge_in(
                            text.as_str(),
                            &drop_audio,
                            &local_barge_in_pending,
                            &new_turn_uplink_sent,
                        );
                        if !local_barge_in_pending.load(Ordering::Acquire) {
                            barge_in_drain_deadline = None;
                        }
                        for ev in events {
                            if event_tx.send(ev).await.is_err() {
                                return;
                            }
                        }
                    }
                    Some(Ok(WsMessage::Binary(bin))) => {
                        if let Ok(text) = std::str::from_utf8(&bin) {
                            let events = parse_server_json_events_with_barge_in(
                                text,
                                &drop_audio,
                                &local_barge_in_pending,
                                &new_turn_uplink_sent,
                            );
                            if !local_barge_in_pending.load(Ordering::Acquire) {
                                barge_in_drain_deadline = None;
                            }
                            for ev in events {
                                if event_tx.send(ev).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Some(Ok(WsMessage::Ping(payload))) => {
                        let _ = ws.send(WsMessage::Pong(payload)).await;
                    }
                    Some(Ok(WsMessage::Pong(_))) | Some(Ok(WsMessage::Frame(_))) => {}
                    Some(Ok(WsMessage::Close(frame))) => {
                        let raw = frame
                            .map(|f| format!("closed: code={} reason={}", f.code, f.reason))
                            .unwrap_or_else(|| "closed by remote peer".to_owned());
                        disconnect_reason = Some(redact_secrets(&raw, &secret_refs));
                        break;
                    }
                    Some(Err(err)) => {
                        disconnect_reason = Some(redact_secrets(
                            &format!("read error: {err}"),
                            &secret_refs,
                        ));
                        break;
                    }
                    None => {
                        disconnect_reason = Some("stream ended".to_owned());
                        break;
                    }
                }
            }
        }
    }

    if let Some(reason) = disconnect_reason {
        let _ = event_tx.try_send(LiveSessionEvent::Disconnected { reason });
    }
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

/// Parses a Gemini Live server JSON message into zero or more typed [`LiveSessionEvent`]s,
/// enforcing `drop_audio_until_next_turn` across `interrupted` / `turnComplete`.
pub fn parse_server_json_events(
    raw_json: &str,
    drop_audio_until_next_turn: &AtomicBool,
) -> Vec<LiveSessionEvent> {
    let no_local_barge_in = AtomicBool::new(false);
    let no_uplink = AtomicBool::new(false);
    parse_server_json_events_with_barge_in(
        raw_json,
        drop_audio_until_next_turn,
        &no_local_barge_in,
        &no_uplink,
    )
}

fn parse_server_json_events_with_barge_in(
    raw_json: &str,
    drop_audio_until_next_turn: &AtomicBool,
    local_barge_in_pending: &AtomicBool,
    new_turn_uplink_sent: &AtomicBool,
) -> Vec<LiveSessionEvent> {
    let Ok(root) = serde_json::from_str::<Value>(raw_json) else {
        return Vec::new();
    };
    let Some(obj) = root.as_object() else {
        return Vec::new();
    };

    let mut out = Vec::new();

    if obj.contains_key("setupComplete") {
        out.push(LiveSessionEvent::SetupComplete);
    }

    if let Some(sc) = obj.get("serverContent").and_then(Value::as_object) {
        if sc
            .get("interrupted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            if local_barge_in_pending.swap(false, Ordering::AcqRel) {
                // Delayed ack for our local barge-in closes the old turn cleanly; immediately
                // unblock downlink audio for the new turn that follows!
                new_turn_uplink_sent.store(false, Ordering::Release);
                drop_audio_until_next_turn.store(false, Ordering::Release);
            } else {
                // Server-initiated interruption with no pending local barge-in: drop any residual
                // trailing audio of this turn until `turnComplete` or next `activityEnd`.
                drop_audio_until_next_turn.store(true, Ordering::Release);
            }
            out.push(LiveSessionEvent::Interrupted);
        }

        if let Some(it) = sc.get("inputTranscription").and_then(Value::as_object) {
            let text = it
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let finished = it
                .get("finished")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !text.trim().is_empty()
                && local_barge_in_pending.load(Ordering::Acquire)
                && new_turn_uplink_sent.load(Ordering::Acquire)
            {
                // Ordered WS stream proved server entered the new turn (even if server skipped
                // `interrupted: true`): unblock downlink audio BEFORE parsing `modelTurn` in the
                // same or subsequent frames!
                local_barge_in_pending.store(false, Ordering::Release);
                new_turn_uplink_sent.store(false, Ordering::Release);
                drop_audio_until_next_turn.store(false, Ordering::Release);
            }
            if !text.is_empty() || finished {
                out.push(LiveSessionEvent::InputTranscription { text, finished });
            }
        }

        if let Some(ot) = sc.get("outputTranscription").and_then(Value::as_object) {
            let text = ot
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let finished = ot
                .get("finished")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !text.is_empty() || finished {
                out.push(LiveSessionEvent::OutputTranscription { text, finished });
            }
        }

        if let Some(parts) = sc
            .get("modelTurn")
            .and_then(|mt| mt.get("parts"))
            .and_then(Value::as_array)
        {
            for part in parts {
                let Some(inline) = part.get("inlineData").and_then(Value::as_object) else {
                    continue;
                };
                let mime = inline
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !mime.to_ascii_lowercase().starts_with("audio/pcm") {
                    continue;
                }
                if drop_audio_until_next_turn.load(Ordering::Acquire) {
                    continue;
                }
                let Some(b64) = inline.get("data").and_then(Value::as_str) else {
                    continue;
                };
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    let sample_rate_hz = parse_pcm_sample_rate(mime);
                    let pcm_i16 = decode_pcm16_le(&bytes);
                    if !pcm_i16.is_empty() {
                        out.push(LiveSessionEvent::AudioChunk {
                            pcm_i16,
                            sample_rate_hz,
                        });
                    }
                }
            }
        }

        if sc
            .get("turnComplete")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            local_barge_in_pending.store(false, Ordering::Release);
            new_turn_uplink_sent.store(false, Ordering::Release);
            drop_audio_until_next_turn.store(false, Ordering::Release);
            out.push(LiveSessionEvent::TurnComplete);
        }
    }

    if let Some(tc) = obj.get("toolCall").and_then(Value::as_object)
        && let Some(arr) = tc.get("functionCalls").and_then(Value::as_array)
    {
        if !arr.is_empty()
            && local_barge_in_pending.load(Ordering::Acquire)
            && new_turn_uplink_sent.load(Ordering::Acquire)
        {
            local_barge_in_pending.store(false, Ordering::Release);
            new_turn_uplink_sent.store(false, Ordering::Release);
            drop_audio_until_next_turn.store(false, Ordering::Release);
        }
        let mut calls = Vec::with_capacity(arr.len());
        for entry in arr {
            if let Ok(call) = serde_json::from_value::<LiveToolCall>(entry.clone()) {
                calls.push(call);
            }
        }
        if !calls.is_empty() {
            out.push(LiveSessionEvent::ToolCall(calls));
        }
    }

    if let Some(cancel_val) = obj.get("toolCallCancellation")
        && let Ok(cancellation) =
            serde_json::from_value::<LiveToolCallCancellation>(cancel_val.clone())
    {
        out.push(LiveSessionEvent::ToolCallCancellation(cancellation));
    }

    if let Some(sru) = obj
        .get("sessionResumptionUpdate")
        .and_then(Value::as_object)
    {
        let new_handle = sru
            .get("newHandle")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let resumable = sru
            .get("resumable")
            .and_then(Value::as_bool)
            .unwrap_or(new_handle.is_some());
        out.push(LiveSessionEvent::SessionResumptionUpdate {
            new_handle,
            resumable,
        });
    }

    if let Some(ga) = obj.get("goAway").and_then(Value::as_object) {
        let time_left_ms = ga.get("timeLeft").and_then(parse_protobuf_duration_ms);
        out.push(LiveSessionEvent::GoAway { time_left_ms });
    }

    if let Some(um) = obj.get("usageMetadata")
        && let Ok(usage) = serde_json::from_value::<LiveUsageMetadata>(um.clone())
    {
        out.push(LiveSessionEvent::UsageMetadata(usage));
    }

    out
}

fn parse_pcm_sample_rate(mime: &str) -> u32 {
    for part in mime.split(';').skip(1) {
        let trimmed = part.trim();
        if let Some(val) = trimmed
            .strip_prefix("rate=")
            .or_else(|| trimmed.strip_prefix("RATE="))
            && let Ok(rate) = val.trim().parse::<u32>()
            && rate >= 8_000
        {
            return rate;
        }
    }
    LIVE_OUTPUT_SAMPLE_RATE_HZ
}

fn decode_pcm16_le(bytes: &[u8]) -> Vec<i16> {
    let (chunks, _) = bytes.as_chunks::<2>();
    let mut out = Vec::with_capacity(chunks.len());
    for &[lo, hi] in chunks {
        out.push(i16::from_le_bytes([lo, hi]));
    }
    out
}

fn parse_protobuf_duration_ms(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    let s = value.as_str()?.trim();
    if let Some(ms_str) = s.strip_suffix("ms") {
        return ms_str.trim().parse::<f64>().ok().and_then(|v| {
            (v.is_finite() && v >= 0.0).then_some(v.round() as u64)
        });
    }
    if let Some(sec_str) = s.strip_suffix('s') {
        return sec_str.trim().parse::<f64>().ok().and_then(|v| {
            (v.is_finite() && v >= 0.0).then_some((v * 1_000.0).round() as u64)
        });
    }
    s.parse::<u64>().ok()
}

/// Offline local WebSocket mock server helper for integration tests in downstream workspace
/// crates (e.g. `furifuri-native::live_coordinator`) without adding new Cargo dependencies.
#[doc(hidden)]
pub mod test_mock_server {
    use base64::Engine as _;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    /// Spawns a local offline mock Gemini Live server on `127.0.0.1:0` that replies to `setup`
    /// with `setupComplete` and replies to every `activityEnd` with 24kHz PCM16 audio,
    /// `inputTranscription`, `outputTranscription`, `sessionResumptionUpdate`, and `turnComplete`.
    /// When `hold_turn_open_ms > 0`, emits audio chunks + partial output transcription and pauses
    /// before `turnComplete` so callers can exercise mid-speech local barge-in.
    pub async fn spawn_scripted_live_server(hold_turn_open_ms: u64) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock ws");
        let addr = listener.local_addr().expect("mock ws local addr");
        let ws_url = format!("ws://{addr}/ws/live");

        let handle = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let Ok(mut ws) = accept_async(tcp).await else {
                        return;
                    };
                    // Consume initial setup frame.
                    if ws.next().await.is_none() {
                        return;
                    }
                    if ws
                        .send(WsMsg::Text(json!({"setupComplete": {}}).to_string().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }

                    let mut turn_idx = 0u32;
                    while let Some(Ok(WsMsg::Text(msg))) = ws.next().await {
                        let Ok(val) = serde_json::from_str::<Value>(msg.as_str()) else {
                            continue;
                        };
                        if val.pointer("/realtimeInput/activityEnd").is_some() {
                            turn_idx += 1;
                            let pcm_bytes: Vec<u8> = [200i16, -200, 150, -150]
                                .iter()
                                .flat_map(|s| s.to_le_bytes())
                                .collect();
                            let b64 =
                                base64::engine::general_purpose::STANDARD.encode(&pcm_bytes);

                            if hold_turn_open_ms > 0 {
                                let _ = ws
                                    .send(WsMsg::Text(
                                        json!({
                                            "serverContent": {
                                                "inputTranscription": { "text": format!("用户第{turn_idx}轮"), "finished": true },
                                                "outputTranscription": { "text": format!("正在播报第{turn_idx}轮"), "finished": false },
                                                "modelTurn": {
                                                    "parts": [{
                                                        "inlineData": {
                                                            "mimeType": "audio/pcm;rate=24000",
                                                            "data": b64
                                                        }
                                                    }]
                                                }
                                            }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                                tokio::time::sleep(std::time::Duration::from_millis(
                                    hold_turn_open_ms,
                                ))
                                .await;
                                let _ = ws
                                    .send(WsMsg::Text(
                                        json!({
                                            "serverContent": {
                                                "turnComplete": true
                                            }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            } else {
                                let _ = ws
                                    .send(WsMsg::Text(
                                        json!({
                                            "sessionResumptionUpdate": {
                                                "newHandle": format!("resume-h-{turn_idx}"),
                                                "resumable": true
                                            },
                                            "serverContent": {
                                                "inputTranscription": { "text": format!("用户第{turn_idx}轮"), "finished": true },
                                                "outputTranscription": { "text": format!("助手第{turn_idx}轮回复"), "finished": true },
                                                "modelTurn": {
                                                    "parts": [{
                                                        "inlineData": {
                                                            "mimeType": "audio/pcm;rate=24000",
                                                            "data": b64
                                                        }
                                                    }]
                                                },
                                                "turnComplete": true
                                            }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                });
            }
        });

        (ws_url, handle)
    }

    /// Spawns a local mock Gemini Live server that delays `setupComplete` by `setup_delay_ms`,
    /// records every received JSON frame into the returned vector, and responds to each
    /// `activityEnd` with audio + transcripts + `turnComplete`.
    pub async fn spawn_slow_handshake_live_server(
        setup_delay_ms: u64,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind slow ws");
        let addr = listener.local_addr().expect("slow ws local addr");
        let ws_url = format!("ws://{addr}/ws/live");
        let recorded: std::sync::Arc<std::sync::Mutex<Vec<Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let rec_clone = std::sync::Arc::clone(&recorded);

        let handle = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let rec = std::sync::Arc::clone(&rec_clone);
                tokio::spawn(async move {
                    let Ok(mut ws) = accept_async(tcp).await else {
                        return;
                    };
                    if let Some(Ok(WsMsg::Text(setup))) = ws.next().await
                        && let Ok(v) = serde_json::from_str::<Value>(setup.as_str())
                    {
                        rec.lock().unwrap().push(v);
                    }
                    if setup_delay_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(setup_delay_ms)).await;
                    }
                    if ws
                        .send(WsMsg::Text(json!({"setupComplete": {}}).to_string().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    while let Some(Ok(WsMsg::Text(msg))) = ws.next().await {
                        let Ok(val) = serde_json::from_str::<Value>(msg.as_str()) else {
                            continue;
                        };
                        let is_end = val.pointer("/realtimeInput/activityEnd").is_some();
                        rec.lock().unwrap().push(val);
                        if is_end {
                            let pcm_bytes: Vec<u8> = [300i16, -300, 150, -150]
                                .iter()
                                .flat_map(|s| s.to_le_bytes())
                                .collect();
                            let b64 =
                                base64::engine::general_purpose::STANDARD.encode(&pcm_bytes);
                            let _ = ws
                                .send(WsMsg::Text(
                                    json!({
                                        "serverContent": {
                                            "inputTranscription": { "text": "慢握手发言", "finished": true },
                                            "outputTranscription": { "text": "慢握手回复", "finished": true },
                                            "modelTurn": {
                                                "parts": [{
                                                    "inlineData": {
                                                        "mimeType": "audio/pcm;rate=24000",
                                                        "data": b64
                                                    }
                                                }]
                                            },
                                            "turnComplete": true
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                        }
                    }
                });
            }
        });

        (ws_url, recorded, handle)
    }

    /// Spawns an adversarial mock Gemini Live server testing `[Required-3]` barge-in interleaving:
    /// - Turn 1 `activityEnd` -> emits Turn 1 partial audio & output transcription and holds Turn 1 open;
    /// - Turn 2 `activityEnd` (short `< 1 RTT` utterance after local barge-in) -> FIRST emits Turn 1
    ///   stale residual audio (`[9999, -9999]`) + Turn 1 stale output transcription + delayed Turn 1
    ///   `interrupted: true`, AND THEN emits Turn 2 `inputTranscription` + Turn 2 audio (`[424, -424]`)
    ///   + Turn 2 `outputTranscription` + Turn 2 `turnComplete`!
    pub async fn spawn_barge_in_interleave_server() -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind barge-in ws");
        let addr = listener.local_addr().expect("barge-in ws addr");
        let ws_url = format!("ws://{addr}/ws/live");

        let handle = tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = accept_async(tcp).await else {
                return;
            };
            if ws.next().await.is_none() {
                return;
            }
            let _ = ws
                .send(WsMsg::Text(json!({"setupComplete": {}}).to_string().into()))
                .await;

            let encode_pcm = |samples: &[i16]| -> String {
                let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                base64::engine::general_purpose::STANDARD.encode(&bytes)
            };

            let mut activity_end_count = 0u32;
            while let Some(Ok(WsMsg::Text(msg))) = ws.next().await {
                let Ok(val) = serde_json::from_str::<Value>(msg.as_str()) else {
                    continue;
                };
                if val.pointer("/realtimeInput/activityEnd").is_some() {
                    activity_end_count += 1;
                    if activity_end_count == 1 {
                        // Start Turn 1 speaking (intentionally no turnComplete yet).
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "inputTranscription": { "text": "第一轮问题", "finished": true },
                                        "outputTranscription": { "text": "第一轮开场白", "finished": false },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": encode_pcm(&[1000, -1000, 1000, -1000])
                                                }
                                            }]
                                        }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    } else if activity_end_count == 2 {
                        // 1. Stale residual Turn 1 audio + caption arriving AFTER Turn 2 activityEnd!
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "outputTranscription": { "text": "【旧轮残留垃圾】", "finished": false },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": encode_pcm(&[9999, -9999, 9999, -9999])
                                                }
                                            }]
                                        }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;

                        // 2. Delayed Turn 1 interrupted: true!
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "interrupted": true
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;

                        // 3. Turn 2 real response (inputTranscription + audio + outputTranscription + turnComplete).
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "inputTranscription": { "text": "第二轮短促打断", "finished": true },
                                        "outputTranscription": { "text": "第二轮完整回答", "finished": true },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": encode_pcm(&[424, -424, 424, -424])
                                                }
                                            }]
                                        },
                                        "turnComplete": true
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                }
            }
        });

        (ws_url, handle)
    }

    /// Spawns a mock Gemini Live server for `[Required-R2-1]` testing:
    /// - `mode_no_interrupted`: Turn 1 starts speaking without `turnComplete`; Turn 2 `activityEnd`
    ///   receives NO `interrupted: true` — server directly emits Turn 2 `inputTranscription`, audio,
    ///   `outputTranscription`, `turnComplete`; Turn 3 replies normally as well.
    /// - `mode_silent_first_turn`: Turn 1 `activityEnd` produces zero server response (silent hold);
    ///   Turn 2 `activityEnd` emits normal `inputTranscription` + audio + `outputTranscription` + `turnComplete`.
    pub async fn spawn_r2_no_interrupted_or_silent_hold_server(
        silent_first_turn: bool,
    ) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind r2 mock ws");
        let addr = listener.local_addr().expect("r2 mock ws addr");
        let ws_url = format!("ws://{addr}/ws/live");

        let handle = tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = accept_async(tcp).await else {
                return;
            };
            if ws.next().await.is_none() {
                return;
            }
            let _ = ws
                .send(WsMsg::Text(json!({"setupComplete": {}}).to_string().into()))
                .await;

            let encode_pcm = |samples: &[i16]| -> String {
                let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                base64::engine::general_purpose::STANDARD.encode(&bytes)
            };

            let mut end_idx = 0u32;
            while let Some(Ok(WsMsg::Text(msg))) = ws.next().await {
                let Ok(val) = serde_json::from_str::<Value>(msg.as_str()) else {
                    continue;
                };
                if val.pointer("/realtimeInput/activityEnd").is_some() {
                    end_idx += 1;
                    if silent_first_turn {
                        if end_idx == 1 {
                            // Silent Hold >= 250ms: server emits nothing for Turn 1.
                            continue;
                        }
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "inputTranscription": { "text": "静音松手后的正常提问", "finished": true },
                                        "outputTranscription": { "text": "正常收到并回复", "finished": true },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": encode_pcm(&[512, -512, 512, -512])
                                                }
                                            }]
                                        },
                                        "turnComplete": true
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    } else if end_idx == 1 {
                        // Turn 1 speaking without turnComplete.
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "inputTranscription": { "text": "第一轮", "finished": true },
                                        "outputTranscription": { "text": "第一轮正在播报", "finished": false },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": encode_pcm(&[900, -900, 900, -900])
                                                }
                                            }]
                                        }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    } else {
                        // Turn 2 & Turn 3: server NEVER emits `interrupted: true` for Turn 1 —
                        // directly emits the new turn's inputTranscription + audio + output + turnComplete!
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "inputTranscription": { "text": format!("第{end_idx}轮直出"), "finished": true },
                                        "outputTranscription": { "text": format!("第{end_idx}轮完整回复"), "finished": true },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": encode_pcm(&[400, -400, 400, -400])
                                                }
                                            }]
                                        },
                                        "turnComplete": true
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                }
            }
        });

        (ws_url, handle)
    }

    /// Recorded frames captured by [`spawn_m5_pr2a_delegation_e2e_server`].
    #[derive(Debug, Default)]
    pub struct DelegationE2eRecording {
        pub setup_frame: Option<Value>,
        pub tool_responses: Vec<Value>,
        pub activity_ends: usize,
    }

    /// Spawns a local mock Gemini Live WS server exercising the full M5-PR2a async loop:
    /// 1. Captures initial `setup` frame (for validating the 4 whitelisted Live tools & prompt);
    /// 2. Utterance #1 `activityEnd` -> emits `inputTranscription("帮我打开计算器")` +
    ///    `toolCall([delegate_task(call_id="call-bg-a", requires_gui=true)])` + brief ack audio + `turnComplete`;
    /// 3. Utterance #2 `activityEnd` (Task B while Task A runs!) -> immediately replies
    ///    `inputTranscription("顺便聊下今天天气")` + `outputTranscription("今天天气很不错")` + `turnComplete`;
    /// 4. When client sends `toolResponse(id="call-bg-a", scheduling="WHEN_IDLE")` ->
    ///    first sends a self-excitation trap `toolCall([delegate_task(call_id="call-self-excite")])`
    ///    (expecting immediate `SILENT` rejection `self_excitation_blocked`), then emits proactive
    ///    spoken summary `outputTranscription("后台任务已经帮你完成啦")` + `turnComplete`.
    pub async fn spawn_m5_pr2a_delegation_e2e_server() -> (
        String,
        std::sync::Arc<std::sync::Mutex<DelegationE2eRecording>>,
        JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind m5-pr2a mock ws");
        let addr = listener.local_addr().expect("m5-pr2a mock ws addr");
        let ws_url = format!("ws://{addr}/ws/live");
        let recording = std::sync::Arc::new(std::sync::Mutex::new(
            DelegationE2eRecording::default(),
        ));
        let rec_clone = std::sync::Arc::clone(&recording);

        let handle = tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = accept_async(tcp).await else {
                return;
            };

            // Read setup frame
            if let Some(Ok(WsMsg::Text(setup_msg))) = ws.next().await
                && let Ok(val) = serde_json::from_str::<Value>(setup_msg.as_str())
            {
                rec_clone.lock().unwrap().setup_frame = Some(val);
            }
            let _ = ws
                .send(WsMsg::Text(json!({"setupComplete": {}}).to_string().into()))
                .await;

            let encode_pcm = |samples: &[i16]| -> String {
                let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                base64::engine::general_purpose::STANDARD.encode(&bytes)
            };

            let mut utterance_idx = 0usize;
            while let Some(Ok(WsMsg::Text(msg))) = ws.next().await {
                let Ok(val) = serde_json::from_str::<Value>(msg.as_str()) else {
                    continue;
                };

                if val.pointer("/realtimeInput/activityEnd").is_some() {
                    utterance_idx += 1;
                    rec_clone.lock().unwrap().activity_ends = utterance_idx;
                    if utterance_idx == 1 {
                        // Task A: emit inputTranscription, then NON_BLOCKING delegate_task, then brief spoken ack.
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "inputTranscription": { "text": "帮我打开计算器算一下", "finished": true }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "toolCall": {
                                        "functionCalls": [{
                                            "id": "call-bg-a",
                                            "name": "delegate_task",
                                            "args": {
                                                "goal": "打开计算器并完成计算任务",
                                                "requires_gui": true,
                                                "label": "计算器后台任务"
                                            }
                                        }]
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "outputTranscription": { "text": "好的，我后台帮你处理，我们可以继续聊。", "finished": true },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": encode_pcm(&[300, -300, 300, -300])
                                                }
                                            }]
                                        },
                                        "turnComplete": true
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    } else if utterance_idx == 2 {
                        // Task B: concurrent free chat while Task A is still running in background!
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "inputTranscription": { "text": "顺便聊下今天天气", "finished": true },
                                        "outputTranscription": { "text": "今天天气很不错，适合散步。", "finished": true },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": encode_pcm(&[400, -400, 400, -400])
                                                }
                                            }]
                                        },
                                        "turnComplete": true
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                } else if let Some(fr_list) =
                    val.pointer("/toolResponse/functionResponses").and_then(Value::as_array)
                {
                    rec_clone.lock().unwrap().tool_responses.push(val.clone());

                    let is_bg_a_result = fr_list.iter().any(|fr| {
                        fr.get("id").and_then(Value::as_str) == Some("call-bg-a")
                    });
                    let is_self_excite_reply = fr_list.iter().any(|fr| {
                        fr.get("id").and_then(Value::as_str) == Some("call-self-excite")
                    });

                    if is_bg_a_result {
                        // Simulate a model trying to self-excite right after WHEN_IDLE toolResponse!
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "toolCall": {
                                        "functionCalls": [{
                                            "id": "call-self-excite",
                                            "name": "delegate_task",
                                            "args": {
                                                "goal": "自激重复任务",
                                                "requires_gui": false
                                            }
                                        }]
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    } else if is_self_excite_reply {
                        // After self-excitation is blocked, proactively announce Task A completion!
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "outputTranscription": { "text": "后台任务已经帮你完成啦。", "finished": true },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": encode_pcm(&[500, -500, 500, -500])
                                                }
                                            }]
                                        },
                                        "turnComplete": true
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                }
            }
        });

        (ws_url, recording, handle)
    }

    /// Spawns a mock Gemini Live WS server for `M5-PR2a Required-1` barge-in regression:
    /// 1. Turn 1 `activityEnd` -> emits Turn 1 audio + output (no turnComplete) so client enters Speaking;
    /// 2. On Turn 2 `activityStart` (BEFORE Turn 2 `activityEnd` / uplink), server injects a stale
    ///    Turn 1 `inputTranscription("旧轮残留原话")` followed by `interrupted: true`;
    /// 3. On Turn 2 `activityEnd`, server emits Turn 2 `inputTranscription("第二轮干净原话")` +
    ///    `outputTranscription("收到第二轮")` + `turnComplete`.
    pub async fn spawn_m5_pr2a_r1_barge_in_stale_input_server() -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind r1 barge-in mock ws");
        let addr = listener.local_addr().expect("r1 barge-in mock ws addr");
        let ws_url = format!("ws://{addr}/ws/live");

        let handle = tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = accept_async(tcp).await else {
                return;
            };
            if ws.next().await.is_none() {
                return;
            }
            let _ = ws
                .send(WsMsg::Text(json!({"setupComplete": {}}).to_string().into()))
                .await;

            let encode_pcm = |samples: &[i16]| -> String {
                let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                base64::engine::general_purpose::STANDARD.encode(&bytes)
            };

            let mut start_count = 0usize;
            let mut end_count = 0usize;
            while let Some(Ok(WsMsg::Text(msg))) = ws.next().await {
                let Ok(val) = serde_json::from_str::<Value>(msg.as_str()) else {
                    continue;
                };
                if val.pointer("/realtimeInput/activityStart").is_some() {
                    start_count += 1;
                    // start #1 = silent Hold, start #2 = 10ms HF click, start #3 = Turn 1 speech,
                    // start #4 = Turn 2 local barge-in!
                    if start_count == 4 {
                        // Inject stale Turn 1 inputTranscription BEFORE Turn 2 uplink/activityEnd!
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "inputTranscription": { "text": "旧轮残留原话", "finished": true }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "interrupted": true
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                } else if val.pointer("/realtimeInput/activityEnd").is_some() {
                    end_count += 1;
                    // end #1 = pure silent Hold (server emits nothing),
                    // end #2 = 10ms transient HF click (server emits nothing),
                    // end #3 = real Turn 1 speech, end #4 = real Turn 2 speech.
                    if end_count == 3 {
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "inputTranscription": { "text": "第一轮语音", "finished": true },
                                        "outputTranscription": { "text": "正在播报第一轮", "finished": false },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": encode_pcm(&[800, -800, 800, -800])
                                                }
                                            }]
                                        }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    } else if end_count == 4 {
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({
                                    "serverContent": {
                                        "inputTranscription": { "text": "第二轮干净原话", "finished": true },
                                        "outputTranscription": { "text": "收到第二轮", "finished": true },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": encode_pcm(&[500, -500, 500, -500])
                                                }
                                            }]
                                        },
                                        "turnComplete": true
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                }
            }
        });

        (ws_url, handle)
    }

    /// Recorded client-to-server wire traffic captured by [`spawn_m5_pr2b_ironwall_live_server`].
    #[derive(Debug, Default)]
    pub struct M5Pr2bRecordedTraffic {
        pub all_client_frames: Vec<Value>,
        pub audio_chunk_count: usize,
        pub client_content_frames: Vec<Value>,
        pub tool_response_frames: Vec<Value>,
    }

    /// Spawns a controllable local Mock Gemini Live WebSocket server for `M5-PR2b` full-duplex
    /// approval ironwall, physical PTT routing, and `EmergencyStop <= 80ms` tests.
    ///
    /// Automatically replies `{"setupComplete": {}}` to the client's `setup` frame, records all
    /// client frames (audio chunks, `clientContent`, `toolResponse`), and forwards any JSON
    /// server frames pushed over the returned unbounded channel directly to the Live client.
    pub async fn spawn_m5_pr2b_ironwall_live_server() -> (
        String,
        tokio::sync::mpsc::UnboundedSender<Value>,
        std::sync::Arc<std::sync::Mutex<M5Pr2bRecordedTraffic>>,
        JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind m5-pr2b ironwall mock ws");
        let addr = listener.local_addr().expect("m5-pr2b ironwall mock ws addr");
        let ws_url = format!("ws://{addr}/ws/live");

        let (server_push_tx, mut server_push_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(M5Pr2bRecordedTraffic::default()));
        let rec_clone = std::sync::Arc::clone(&recorded);

        let handle = tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = accept_async(tcp).await else {
                return;
            };
            if let Some(Ok(WsMsg::Text(setup_msg))) = ws.next().await
                && let Ok(val) = serde_json::from_str::<Value>(setup_msg.as_str())
            {
                rec_clone
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .all_client_frames
                    .push(val);
            }
            let _ = ws
                .send(WsMsg::Text(json!({"setupComplete": {}}).to_string().into()))
                .await;

            loop {
                tokio::select! {
                    maybe_out = server_push_rx.recv() => {
                        match maybe_out {
                            Some(payload) => {
                                if ws.send(WsMsg::Text(payload.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    maybe_in = ws.next() => {
                        match maybe_in {
                            Some(Ok(WsMsg::Text(msg))) => {
                                if let Ok(val) = serde_json::from_str::<Value>(msg.as_str()) {
                                    let mut rec = rec_clone.lock().unwrap_or_else(|p| p.into_inner());
                                    if val.pointer("/realtimeInput/audio").is_some() {
                                        rec.audio_chunk_count += 1;
                                    }
                                    if val.get("clientContent").is_some() {
                                        rec.client_content_frames.push(val.clone());
                                    }
                                    if val.get("toolResponse").is_some() {
                                        rec.tool_response_frames.push(val.clone());
                                    }
                                    rec.all_client_frames.push(val);
                                }
                            }
                            Some(Ok(WsMsg::Close(_))) | None => break,
                            _ => {}
                        }
                    }
                }
            }
        });

        (ws_url, server_push_tx, recorded, handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use furifuri_core::{LiveToolBehavior, LiveToolScheduling};
    use std::sync::Mutex;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    #[test]
    fn setup_frame_includes_expected_live_fields_and_optional_tools_and_resumption() {
        let cfg = GeminiLiveConfig {
            api_key: "AIzaSecretTestKey9999".into(),
            model: "gemini-live-1".into(),
            voice_name: Some("Kore".into()),
            system_instruction: Some("Be concise and warm.".into()),
            resumption_handle: Some("resume-tok-42".into()),
            tools: vec![LiveFunctionDeclaration {
                name: "delegate_task".into(),
                description: "Delegate desktop task".into(),
                parameters: Some(json!({"type": "OBJECT"})),
                behavior: Some(LiveToolBehavior::NonBlocking),
            }],
            ..GeminiLiveConfig::default()
        };

        let raw = build_live_setup_frame(&cfg).unwrap();
        assert!(
            !raw.contains("AIzaSecretTestKey9999"),
            "setup frame must never leak API key"
        );
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        let setup = parsed.get("setup").unwrap();
        assert_eq!(setup["model"], "models/gemini-live-1");
        assert_eq!(setup["generationConfig"]["responseModalities"], json!(["AUDIO"]));
        assert_eq!(
            setup["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]
                ["voiceName"],
            "Kore"
        );
        assert_eq!(
            setup["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
            true
        );
        assert_eq!(setup["sessionResumption"]["handle"], "resume-tok-42");
        assert!(setup["contextWindowCompression"].get("slidingWindow").is_some());
        assert!(setup.get("inputAudioTranscription").is_some());
        assert!(setup.get("outputAudioTranscription").is_some());
        assert_eq!(
            setup["tools"][0]["functionDeclarations"][0]["behavior"],
            "NON_BLOCKING"
        );
    }

    #[test]
    fn gemini_live_config_debug_redacts_api_key_and_extra_secrets() {
        let cfg = GeminiLiveConfig {
            api_key: "AIzaSyTopSecretLiveKey987654321".into(),
            extra_secrets_to_redact: vec!["proxy-pass-ultra-secret".into()],
            provider_config: ProviderConfig {
                proxy_url: Some("http://user:proxy-pass-ultra-secret@127.0.0.1:7890".into()),
                ..ProviderConfig::default()
            },
            ..GeminiLiveConfig::default()
        };
        let formatted = format!("{cfg:?}");
        assert!(formatted.contains("[REDACTED]"));
        assert!(
            !formatted.contains("AIzaSyTopSecretLiveKey987654321"),
            "GeminiLiveConfig Debug must never print plaintext api_key: {formatted}"
        );
        assert!(
            !formatted.contains("proxy-pass-ultra-secret"),
            "GeminiLiveConfig Debug must never print proxy password: {formatted}"
        );

        let empty_cfg = GeminiLiveConfig::default();
        assert!(!format!("{empty_cfg:?}").contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn local_barge_in_short_utterance_blocks_stale_audio_and_unblocks_turn2_on_delayed_interrupted()
    {
        let (ws_url, server_task) = test_mock_server::spawn_barge_in_interleave_server().await;
        let cancel = CancellationToken::new();
        let mut client = GeminiLiveClient::connect(
            GeminiLiveConfig {
                endpoint_url: Some(ws_url),
                api_key: "AIzaMockBargeInTestKey".into(),
                provider_config: ProviderConfig {
                    force_direct: true,
                    ..ProviderConfig::default()
                },
                ..GeminiLiveConfig::default()
            },
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(
            client.next_event().await,
            Some(LiveSessionEvent::SetupComplete)
        );

        // Turn 1: send activityStart + activityEnd -> receive Turn 1 speaking audio.
        client.send_activity_start().await.unwrap();
        client.send_activity_end().await.unwrap();
        let mut saw_t1_audio = false;
        while !saw_t1_audio {
            if let Some(LiveSessionEvent::AudioChunk { pcm_i16, .. }) = client.next_event().await {
                assert_eq!(pcm_i16, vec![1000, -1000, 1000, -1000]);
                saw_t1_audio = true;
            }
        }

        // Local barge-in + short Turn 2 (< 1 RTT) completing BEFORE Turn 1's interrupted arrives!
        client.mark_local_barge_in();
        client.send_activity_start().await.unwrap();
        client.send_audio_chunk_16k(&[123, -123]).await.unwrap();
        client.send_activity_end().await.unwrap();

        let mut received_audio: Vec<Vec<i16>> = Vec::new();
        let mut saw_delayed_interrupted = false;
        let mut saw_turn2_complete = false;
        while !saw_turn2_complete {
            let ev = tokio::time::timeout(Duration::from_secs(2), client.next_event())
                .await
                .unwrap()
                .unwrap();
            match ev {
                LiveSessionEvent::AudioChunk { pcm_i16, .. } => {
                    received_audio.push(pcm_i16);
                }
                LiveSessionEvent::Interrupted => saw_delayed_interrupted = true,
                LiveSessionEvent::TurnComplete => saw_turn2_complete = true,
                _ => {}
            }
        }

        assert!(saw_delayed_interrupted);
        // Stale Turn 1 chunk [9999, -9999, ...] MUST be dropped, and Turn 2 chunk [424, -424, ...] MUST arrive!
        assert_eq!(received_audio, vec![vec![424, -424, 424, -424]]);

        client.shutdown().await;
        server_task.abort();
    }

    #[test]
    fn resolve_live_ws_url_rejects_embedded_query_key() {
        let cfg = GeminiLiveConfig {
            endpoint_url: Some("ws://127.0.0.1:9999/ws?key=AIzaBadLeak".into()),
            ..GeminiLiveConfig::default()
        };
        assert!(resolve_live_ws_url(&cfg).is_err());
    }

    #[tokio::test]
    async fn mock_live_ws_full_duplex_audio_transcriptions_barge_in_tools_resumption_and_fast_shutdown()
    {
        let secret_key = "AIzaMockLiveSecretKey123456";
        let captured_headers: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_uris: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let received_frames: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_url = format!("ws://{addr}/ws/mock-live");

        // Spawn local offline mock Gemini Live server handling 2 connections (initial + resume).
        let srv_headers = Arc::clone(&captured_headers);
        let srv_uris = Arc::clone(&captured_uris);
        let srv_frames = Arc::clone(&received_frames);
        let server_task = tokio::spawn(async move {
            for conn_idx in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                let hdr_clone = Arc::clone(&srv_headers);
                let uri_clone = Arc::clone(&srv_uris);
                let mut ws = accept_hdr_async(tcp, move |req: &Request, resp: Response| {
                    uri_clone.lock().unwrap().push(req.uri().to_string());
                    if let Some(val) = req.headers().get("x-goog-api-key") {
                        hdr_clone.lock().unwrap().push((
                            "x-goog-api-key".to_owned(),
                            val.to_str().unwrap_or_default().to_owned(),
                        ));
                    }
                    Ok(resp)
                })
                .await
                .unwrap();

                // Expect setup frame first.
                if let Some(Ok(WsMessage::Text(setup_txt))) = ws.next().await {
                    let parsed: Value = serde_json::from_str(setup_txt.as_str()).unwrap();
                    srv_frames.lock().unwrap().push(parsed);
                }
                ws.send(WsMessage::Text(json!({"setupComplete": {}}).to_string().into()))
                    .await
                    .unwrap();

                if conn_idx == 0 {
                    // Wait for activityStart, audio chunk, and activityEnd.
                    while let Some(Ok(WsMessage::Text(msg))) = ws.next().await {
                        let val: Value = serde_json::from_str(msg.as_str()).unwrap();
                        let is_activity_end = val
                            .pointer("/realtimeInput/activityEnd")
                            .is_some();
                        let is_tool_resp = val.get("toolResponse").is_some();
                        srv_frames.lock().unwrap().push(val);

                        if is_activity_end {
                            // Emit input/output transcriptions + 24kHz PCM16 audio chunk + usage + turnComplete.
                            let pcm_samples: [i16; 4] = [100, -200, 300, -400];
                            let mut pcm_bytes = Vec::new();
                            for s in pcm_samples {
                                pcm_bytes.extend_from_slice(&s.to_le_bytes());
                            }
                            let pcm_b64 =
                                base64::engine::general_purpose::STANDARD.encode(&pcm_bytes);

                            ws.send(WsMessage::Text(
                                json!({
                                    "serverContent": {
                                        "inputTranscription": { "text": "你好 Live", "finished": true },
                                        "outputTranscription": { "text": "你好！", "finished": true },
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": pcm_b64
                                                }
                                            }]
                                        },
                                        "turnComplete": true
                                    },
                                    "usageMetadata": {
                                        "promptTokenCount": 12,
                                        "responseTokenCount": 24,
                                        "totalTokenCount": 36
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();

                            // Emit interrupted + residual audio chunk (MUST be dropped by client!)
                            ws.send(WsMessage::Text(
                                json!({
                                    "serverContent": {
                                        "interrupted": true
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                            ws.send(WsMessage::Text(
                                json!({
                                    "serverContent": {
                                        "modelTurn": {
                                            "parts": [{
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": pcm_b64
                                                }
                                            }]
                                        }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();

                            // Emit toolCall + toolCallCancellation
                            ws.send(WsMessage::Text(
                                json!({
                                    "toolCall": {
                                        "functionCalls": [{
                                            "id": "call-live-1",
                                            "name": "ping_tool",
                                            "args": { "x": 1 }
                                        }]
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                            ws.send(WsMessage::Text(
                                json!({
                                    "toolCallCancellation": { "ids": ["call-live-old"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        }

                        if is_tool_resp {
                            // Emit sessionResumptionUpdate + goAway
                            ws.send(WsMessage::Text(
                                json!({
                                    "sessionResumptionUpdate": {
                                        "newHandle": "handle-next-777",
                                        "resumable": true
                                    },
                                    "goAway": { "timeLeft": "15s" }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                            break;
                        }
                    }
                } else {
                    // Second connection (resumption): stay open silently to verify <= 25ms shutdown.
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        });

        let cancel = CancellationToken::new();
        let mut client = GeminiLiveClient::connect(
            GeminiLiveConfig {
                endpoint_url: Some(ws_url.clone()),
                api_key: secret_key.into(),
                model: "gemini-live-1".into(),
                voice_name: Some("Kore".into()),
                provider_config: ProviderConfig {
                    force_direct: true,
                    ..ProviderConfig::default()
                },
                ..GeminiLiveConfig::default()
            },
            cancel.clone(),
        )
        .await
        .unwrap();

        // 1. SetupComplete received & header auth verified (zero key in URI).
        assert_eq!(
            client.next_event().await,
            Some(LiveSessionEvent::SetupComplete)
        );
        {
            let uris = captured_uris.lock().unwrap();
            assert!(!uris[0].contains(secret_key));
            let hdrs = captured_headers.lock().unwrap();
            assert_eq!(hdrs[0], ("x-goog-api-key".to_owned(), secret_key.to_owned()));
        }

        // 2. Uplink 16kHz PCM + activityStart/activityEnd.
        client.send_activity_start().await.unwrap();
        client.send_audio_chunk_16k(&[100, 200, -150, 50]).await.unwrap();
        client.send_activity_end().await.unwrap();

        // 3. Downlink audio, transcriptions, usage, interrupted (dropping residual chunk), tools.
        let mut saw_audio = false;
        let mut audio_chunks = 0usize;
        let mut saw_in_tx = false;
        let mut saw_out_tx = false;
        let mut saw_turn_complete = false;
        let mut saw_usage = false;
        let mut saw_interrupted = false;
        let mut saw_tool_call = false;
        let mut saw_tool_cancel = false;

        while !(saw_tool_call && saw_tool_cancel) {
            let ev = tokio::time::timeout(Duration::from_secs(2), client.next_event())
                .await
                .expect("timed out awaiting mock Live events")
                .expect("unexpected EOF");
            match ev {
                LiveSessionEvent::AudioChunk {
                    pcm_i16,
                    sample_rate_hz,
                } => {
                    assert_eq!(sample_rate_hz, 24_000);
                    assert_eq!(pcm_i16, vec![100, -200, 300, -400]);
                    saw_audio = true;
                    audio_chunks += 1;
                }
                LiveSessionEvent::InputTranscription { text, finished } => {
                    assert_eq!(text, "你好 Live");
                    assert!(finished);
                    saw_in_tx = true;
                }
                LiveSessionEvent::OutputTranscription { text, finished } => {
                    assert_eq!(text, "你好！");
                    assert!(finished);
                    saw_out_tx = true;
                }
                LiveSessionEvent::TurnComplete => saw_turn_complete = true,
                LiveSessionEvent::UsageMetadata(u) => {
                    assert_eq!(u.total_token_count, 36);
                    saw_usage = true;
                }
                LiveSessionEvent::Interrupted => saw_interrupted = true,
                LiveSessionEvent::ToolCall(calls) => {
                    assert_eq!(calls.len(), 1);
                    assert_eq!(calls[0].id, "call-live-1");
                    assert_eq!(calls[0].name, "ping_tool");
                    saw_tool_call = true;
                }
                LiveSessionEvent::ToolCallCancellation(c) => {
                    assert_eq!(c.ids, vec!["call-live-old".to_owned()]);
                    saw_tool_cancel = true;
                }
                _ => {}
            }
        }

        assert!(saw_audio && saw_in_tx && saw_out_tx && saw_turn_complete && saw_usage);
        assert!(saw_interrupted);
        assert_eq!(
            audio_chunks, 1,
            "residual audio chunk after `interrupted: true` MUST be dropped"
        );

        // 4. Send toolResponse with scheduling and receive resumption + goAway.
        client
            .send_tool_responses(vec![LiveToolResponse {
                id: "call-live-1".into(),
                name: "ping_tool".into(),
                response: json!({"pong": true}),
                scheduling: Some(LiveToolScheduling::WhenIdle),
            }])
            .await
            .unwrap();

        let mut resumed_handle: Option<String> = None;
        let mut saw_go_away = false;
        while resumed_handle.is_none() || !saw_go_away {
            let ev = tokio::time::timeout(Duration::from_secs(2), client.next_event())
                .await
                .unwrap()
                .unwrap();
            match ev {
                LiveSessionEvent::SessionResumptionUpdate {
                    new_handle,
                    resumable,
                } => {
                    assert!(resumable);
                    resumed_handle = new_handle;
                }
                LiveSessionEvent::GoAway { time_left_ms } => {
                    assert_eq!(time_left_ms, Some(15_000));
                    saw_go_away = true;
                }
                _ => {}
            }
        }
        assert_eq!(resumed_handle.as_deref(), Some("handle-next-777"));

        let t_shut1 = tokio::time::Instant::now();
        client.shutdown().await;
        assert!(
            t_shut1.elapsed() <= LIVE_SHUTDOWN_HARD_BUDGET + Duration::from_millis(15),
            "first shutdown exceeded budget: {:?}",
            t_shut1.elapsed()
        );

        // 5. Reconnect carrying `sessionResumption.handle` and verify hard <= 25ms shutdown
        //    against a silent server.
        let mut client2 = GeminiLiveClient::connect(
            GeminiLiveConfig {
                endpoint_url: Some(ws_url),
                api_key: secret_key.into(),
                model: "gemini-live-1".into(),
                resumption_handle: resumed_handle,
                provider_config: ProviderConfig {
                    force_direct: true,
                    ..ProviderConfig::default()
                },
                ..GeminiLiveConfig::default()
            },
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(
            client2.next_event().await,
            Some(LiveSessionEvent::SetupComplete)
        );

        let t_shut2 = tokio::time::Instant::now();
        client2.shutdown().await;
        let elapsed2 = t_shut2.elapsed();
        assert!(
            elapsed2 <= LIVE_SHUTDOWN_HARD_BUDGET,
            "shutdown() took {:?}, must be <= {:?}",
            elapsed2,
            LIVE_SHUTDOWN_HARD_BUDGET
        );

        // Verify the second setup frame carried the resumption handle and toolResponse carried WHEN_IDLE.
        {
            let frames = received_frames.lock().unwrap();
            assert!(
                frames.iter().any(|f| {
                    f.pointer("/toolResponse/functionResponses/0/scheduling")
                        == Some(&json!("WHEN_IDLE"))
                }),
                "toolResponse must serialize scheduling=WHEN_IDLE"
            );
            assert!(
                frames.iter().any(|f| {
                    f.pointer("/setup/sessionResumption/handle") == Some(&json!("handle-next-777"))
                }),
                "reconnected setup frame must carry sessionResumption.handle"
            );
        }

        server_task.abort();
    }

    #[tokio::test]
    async fn r2_barge_in_gate_auto_releases_on_new_input_transcription_and_280ms_failsafe() {
        // Part A: Unit check that non-empty `inputTranscription` after new-turn uplink immediately
        // unlocks `drop_audio_until_next_turn` BEFORE parsing `modelTurn` in the SAME JSON frame.
        let drop_audio = AtomicBool::new(true);
        let local_barge_in = AtomicBool::new(true);
        let new_turn_uplink = AtomicBool::new(true);
        let pcm_bytes: Vec<u8> = [777i16, -777i16]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&pcm_bytes);
        let same_frame = json!({
            "serverContent": {
                "inputTranscription": { "text": "新一轮转写", "finished": true },
                "modelTurn": {
                    "parts": [{
                        "inlineData": {
                            "mimeType": "audio/pcm;rate=24000",
                            "data": b64
                        }
                    }]
                },
                "turnComplete": true
            }
        })
        .to_string();
        let evs = parse_server_json_events_with_barge_in(
            &same_frame,
            &drop_audio,
            &local_barge_in,
            &new_turn_uplink,
        );
        assert!(!local_barge_in.load(Ordering::Acquire));
        assert!(!drop_audio.load(Ordering::Acquire));
        assert!(evs.iter().any(|e| matches!(
            e,
            LiveSessionEvent::AudioChunk { pcm_i16, sample_rate_hz: 24_000 }
                if pcm_i16 == &[777i16, -777i16]
        )));

        // Part B: Real local Mock WS where server skips BOTH `interrupted: true` AND
        // `inputTranscription` — the 280ms drain failsafe must still unlock Turn 2 audio!
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_url = format!("ws://{addr}/ws/failsafe");
        let b64_clone = b64.clone();
        let server_task = tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                return;
            };
            if ws.next().await.is_none() {
                return;
            }
            let _ = ws
                .send(WsMessage::Text(
                    json!({"setupComplete": {}}).to_string().into(),
                ))
                .await;
            while let Some(Ok(WsMessage::Text(msg))) = ws.next().await {
                if msg.contains("activityEnd") {
                    // Wait slightly past 280ms failsafe, then emit audio with NO interrupted & NO inputTranscription.
                    tokio::time::sleep(Duration::from_millis(320)).await;
                    let _ = ws
                        .send(WsMessage::Text(
                            json!({
                                "serverContent": {
                                    "modelTurn": {
                                        "parts": [{
                                            "inlineData": {
                                                "mimeType": "audio/pcm;rate=24000",
                                                "data": b64_clone
                                            }
                                        }]
                                    },
                                    "turnComplete": true
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await;
                    break;
                }
            }
        });

        let cancel = CancellationToken::new();
        let mut client = GeminiLiveClient::connect(
            GeminiLiveConfig {
                endpoint_url: Some(ws_url),
                api_key: "AIzaMockFailsafeKey".into(),
                provider_config: ProviderConfig {
                    force_direct: true,
                    ..ProviderConfig::default()
                },
                ..GeminiLiveConfig::default()
            },
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(
            client.next_event().await,
            Some(LiveSessionEvent::SetupComplete)
        );
        client.mark_local_barge_in();
        client.send_activity_start().await.unwrap();
        client.send_activity_end().await.unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(2), client.next_event())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev,
            LiveSessionEvent::AudioChunk {
                pcm_i16: vec![777, -777],
                sample_rate_hz: 24_000,
            }
        );
        client.shutdown().await;
        server_task.abort();
    }
}
