//! Gemini Live streaming Speech-to-Text provider (`gemini-transcribe-live-1`).
//!
//! Wire protocol (verified against `generativelanguage.googleapis.com`):
//! - Endpoint: `wss://{host}/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent`
//!   (supports custom `api_base_url` with `https://` -> `wss://` and `http://` -> `ws://` mapping);
//! - Auth: `x-goog-api-key` HTTP upgrade header only (never `?key=`);
//! - First frame `setup`: `model`, `inputAudioTranscription` (omitting `customVocabulary` when
//!   empty), and `realtimeInputConfig.automaticActivityDetection.disabled`;
//! - Buffers audio received before `{ "setupComplete": {} }` in a bounded pre-buffer and flushes
//!   immediately once `setupComplete` arrives (zero word loss);
//! - Batches 10ms `i16` frames into 40–100ms s16le Base64 `realtimeInput.audio` JSON text frames
//!   with `activityStart` / `activityEnd` framing in [`ActivityMode::Manual`];
//! - Parses both WebSocket `Text` and `Binary` UTF-8 JSON frames from the server;
//! - Cancel-safe [`SttSession::next_event`] driven by a dedicated background Tokio task + bounded
//!   channel.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use base64::Engine as _;
use furifuri_core::SensitivityLevel;
use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::time::Sleep;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::VoiceError;
use crate::traits::{SttProvider, SttSession};
use crate::types::{ActivityMode, HotwordSet, SttSessionConfig, TranscriptEvent};
use crate::ws_proxy::{ProxyWebSocketStream, WsMessage, connect_websocket, format_authority};

/// Production Gemini Live BidiGenerateContent WebSocket path.
pub const GEMINI_LIVE_WS_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

/// Maximum custom vocabulary entries permitted in `inputAudioTranscription.customVocabulary`.
pub const MAX_CUSTOM_VOCABULARY: usize = 1_000;

/// Target packet size (60ms at 16kHz = 960 samples, squarely within 40–100ms).
const AUDIO_BATCH_TARGET_SAMPLES: usize = 960;

/// Maximum samples per outgoing WebSocket audio frame (100ms at 16kHz = 1600 samples).
const AUDIO_BATCH_MAX_SAMPLES: usize = 1_600;

/// Flush interval for partial sub-60ms audio buffers so live speech never stalls.
const AUDIO_PARTIAL_FLUSH_INTERVAL: Duration = Duration::from_millis(60);

/// Maximum pre-buffered samples retained while awaiting `setupComplete` (10 seconds at 16kHz).
const MAX_PREBUFFER_SAMPLES: usize = 16_000 * 10;

/// Maximum time to wait for a graceful WebSocket close handshake on shutdown/cancel.
const WS_CLOSE_TIMEOUT: Duration = Duration::from_millis(200);

/// Bounded command channel capacity from caller to background WS task.
const CMD_CHANNEL_CAPACITY: usize = 256;

/// Bounded event channel capacity from background WS task to `next_event()`.
const EVENT_CHANNEL_CAPACITY: usize = 128;

/// Streaming Gemini Live STT provider (`gemini-transcribe-live-1`).
#[derive(Debug, Default, Clone)]
pub struct GeminiLiveSttProvider;

impl GeminiLiveSttProvider {
    pub fn new() -> Self {
        Self
    }
}

/// Converts an `api_base_url` (`https://`, `http://`, `wss://`, or `ws://`) into the
/// Gemini Live WebSocket endpoint URL (never appending `?key=`).
pub fn build_gemini_live_ws_url(api_base_url: &str) -> Result<String, VoiceError> {
    let trimmed = api_base_url.trim();
    if trimmed.is_empty() {
        return Err(VoiceError::InvalidConfig(
            "Gemini STT api_base_url must not be empty".into(),
        ));
    }

    let parsed = Url::parse(trimmed).map_err(|err| {
        VoiceError::InvalidConfig(format!("invalid Gemini STT api_base_url: {err}"))
    })?;

    let ws_scheme = match parsed.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        other => {
            return Err(VoiceError::InvalidConfig(format!(
                "unsupported Gemini STT base URL scheme `{other}`"
            )));
        }
    };

    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| VoiceError::InvalidConfig("Gemini STT base URL missing host".into()))?;

    let authority = match parsed.port() {
        Some(port) => format_authority(host, port),
        None => host.to_owned(),
    };

    let path = if parsed.path().contains("/ws/") {
        parsed.path().to_owned()
    } else {
        let base_path = parsed.path().trim_end_matches('/');
        format!("{base_path}{GEMINI_LIVE_WS_PATH}")
    };

    Ok(format!("{ws_scheme}://{authority}{path}"))
}

fn normalize_gemini_model(model: &str) -> Result<String, VoiceError> {
    let trimmed = model.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(VoiceError::InvalidConfig(
            "Gemini STT model name must not be empty".into(),
        ));
    }
    if trimmed.starts_with("models/") {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("models/{trimmed}"))
    }
}

fn looks_like_secret_term(term: &str, api_key: &str) -> bool {
    if !api_key.is_empty() && term.contains(api_key) {
        return true;
    }
    let lower = term.to_ascii_lowercase();
    term.contains("AIza")
        || term.contains("sk-")
        || term.contains("ghp_")
        || term.contains("github_pat_")
        || lower.contains("bearer ")
        || term.contains("-----BEGIN")
}

/// Filters blank, duplicate, or potentially sensitive hotwords and caps at 1,000 terms.
pub fn sanitize_hotwords(hotwords: &HotwordSet, api_key: &str) -> Vec<String> {
    if !hotwords.sensitivity_filtered
        && matches!(
            hotwords.max_sensitivity,
            SensitivityLevel::Sensitive | SensitivityLevel::Secret
        )
    {
        return Vec::new();
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in &hotwords.terms {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            continue;
        }
        if looks_like_secret_term(trimmed, api_key) {
            continue;
        }
        if seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
            if out.len() >= MAX_CUSTOM_VOCABULARY {
                break;
            }
        }
    }
    out
}

/// Builds the exact Gemini Live `setup` JSON frame for `gemini-transcribe-live-1`.
pub fn build_setup_frame(
    model: &str,
    activity_mode: ActivityMode,
    hotwords: &HotwordSet,
    api_key: &str,
) -> Result<Value, VoiceError> {
    let normalized_model = normalize_gemini_model(model)?;
    let vocab = sanitize_hotwords(hotwords, api_key);

    let mut transcription = Map::new();
    if !vocab.is_empty() {
        transcription.insert(
            "customVocabulary".to_owned(),
            Value::Array(vocab.into_iter().map(Value::String).collect()),
        );
    }

    let auto_vad_disabled = matches!(activity_mode, ActivityMode::Manual);

    Ok(json!({
        "setup": {
            "model": normalized_model,
            "inputAudioTranscription": Value::Object(transcription),
            "realtimeInputConfig": {
                "automaticActivityDetection": {
                    "disabled": auto_vad_disabled
                }
            }
        }
    }))
}

fn build_audio_frame(pcm_i16: &[i16], sample_rate_hz: u32) -> String {
    let mut raw_le = Vec::with_capacity(pcm_i16.len() * 2);
    for &sample in pcm_i16 {
        raw_le.extend_from_slice(&sample.to_le_bytes());
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&raw_le);
    json!({
        "realtimeInput": {
            "audio": {
                "mimeType": format!("audio/pcm;rate={sample_rate_hz}"),
                "data": encoded
            }
        }
    })
    .to_string()
}

fn build_activity_start_frame() -> String {
    json!({ "realtimeInput": { "activityStart": {} } }).to_string()
}

fn build_activity_end_frame() -> String {
    json!({ "realtimeInput": { "activityEnd": {} } }).to_string()
}

enum SttCommand {
    PushAudio(Vec<i16>),
    FinishInput,
    Cancel,
}

impl SttProvider for GeminiLiveSttProvider {
    fn provider_id(&self) -> &str {
        "gemini-stt"
    }

    fn open(
        &self,
        config: SttSessionConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn SttSession>, VoiceError>> {
        Box::pin(async move {
            let api_key = config
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .ok_or_else(|| VoiceError::AuthError("missing Gemini API key for STT".into()))?
                .to_owned();

            if config.sample_rate_hz == 0 {
                return Err(VoiceError::InvalidConfig(
                    "STT sample_rate_hz must be non-zero".into(),
                ));
            }

            let ws_url = build_gemini_live_ws_url(&config.provider.api_base_url)?;
            let setup_json =
                build_setup_frame(&config.model, config.activity_mode, &config.hotwords, &api_key)?
                    .to_string();

            let startup_timeout = Duration::from_millis(config.startup_timeout_ms.max(1));
            let open_started = Instant::now();
            let headers = vec![("x-goog-api-key".to_owned(), api_key.clone())];

            let mut ws_stream = connect_websocket(
                &ws_url,
                &headers,
                &config.provider,
                startup_timeout,
                None,
                &[api_key.as_str()],
                cancel.clone(),
            )
            .await?;

            // Send initial `setup` frame immediately over the established WS stream.
            let send_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(VoiceError::Cancelled),
                res = ws_stream.send(WsMessage::Text(setup_json.into())) => {
                    res.map_err(|err| {
                        VoiceError::NetworkError(format!("failed to send STT setup frame: {err}"))
                            .redacted(&[api_key.as_str()])
                    })
                }
            };
            send_res?;

            let session_cancel = cancel.child_token();
            let (cmd_tx, cmd_rx) = mpsc::channel(CMD_CHANNEL_CAPACITY);
            let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);

            let remaining_startup = startup_timeout
                .checked_sub(open_started.elapsed())
                .unwrap_or(Duration::from_millis(1))
                .max(Duration::from_millis(1));

            let bg_cancel = session_cancel.clone();
            tokio::spawn(async move {
                run_stt_session_loop(
                    ws_stream,
                    config,
                    api_key,
                    remaining_startup,
                    cmd_rx,
                    event_tx,
                    bg_cancel,
                )
                .await;
            });

            Ok(Box::new(GeminiLiveSttSession {
                cmd_tx,
                event_rx,
                cancel: session_cancel,
                closed: false,
            }) as Box<dyn SttSession>)
        })
    }
}

/// Active cancel-safe Gemini Live STT session backed by an independent Tokio I/O task.
pub struct GeminiLiveSttSession {
    cmd_tx: mpsc::Sender<SttCommand>,
    event_rx: mpsc::Receiver<Result<TranscriptEvent, VoiceError>>,
    cancel: CancellationToken,
    closed: bool,
}

impl Drop for GeminiLiveSttSession {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl SttSession for GeminiLiveSttSession {
    fn push_audio_16k<'a>(
        &'a mut self,
        pcm_i16: &'a [i16],
    ) -> BoxFuture<'a, Result<(), VoiceError>> {
        Box::pin(async move {
            if self.cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            if pcm_i16.is_empty() {
                return Ok(());
            }
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => Err(VoiceError::Cancelled),
                res = self.cmd_tx.send(SttCommand::PushAudio(pcm_i16.to_vec())) => {
                    res.map_err(|_| VoiceError::NetworkError("STT background task closed".into()))
                }
            }
        })
    }

    fn finish_input(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            if self.cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => Err(VoiceError::Cancelled),
                res = self.cmd_tx.send(SttCommand::FinishInput) => {
                    res.map_err(|_| VoiceError::NetworkError("STT background task closed".into()))
                }
            }
        })
    }

    fn cancel(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            self.closed = true;
            self.cancel.cancel();
            self.event_rx.close();
            while self.event_rx.try_recv().is_ok() {}
            let _ = self.cmd_tx.try_send(SttCommand::Cancel);
            Ok(())
        })
    }

    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<TranscriptEvent>, VoiceError>> {
        Box::pin(async move {
            if self.closed {
                return Ok(None);
            }
            // Cancel-safe: dropping this future inside `tokio::select!` only cancels the
            // channel receive wait and never loses events or disturbs the background WS task.
            match self.event_rx.recv().await {
                Some(Ok(event)) => Ok(Some(event)),
                Some(Err(err)) => {
                    self.closed = true;
                    Err(err)
                }
                None => {
                    self.closed = true;
                    Ok(None)
                }
            }
        })
    }
}

async fn send_ws_text(
    ws: &mut ProxyWebSocketStream,
    text: String,
    api_key: &str,
) -> Result<(), VoiceError> {
    ws.send(WsMessage::Text(text.into())).await.map_err(|err| {
        VoiceError::NetworkError(format!("WebSocket send failed: {err}")).redacted(&[api_key])
    })
}

async fn flush_audio_batches(
    ws: &mut ProxyWebSocketStream,
    pcm_accum: &mut VecDeque<i16>,
    sample_rate_hz: u32,
    activity_mode: ActivityMode,
    activity_started: &mut bool,
    flush_all: bool,
    api_key: &str,
) -> Result<(), VoiceError> {
    while !pcm_accum.is_empty() && (flush_all || pcm_accum.len() >= AUDIO_BATCH_TARGET_SAMPLES) {
        if matches!(activity_mode, ActivityMode::Manual) && !*activity_started {
            send_ws_text(ws, build_activity_start_frame(), api_key).await?;
            *activity_started = true;
        }
        let take_len = pcm_accum.len().min(AUDIO_BATCH_MAX_SAMPLES);
        let chunk: Vec<i16> = pcm_accum.drain(..take_len).collect();
        let frame = build_audio_frame(&chunk, sample_rate_hz);
        send_ws_text(ws, frame, api_key).await?;
    }
    Ok(())
}

async fn close_ws_with_timeout(ws: &mut ProxyWebSocketStream) {
    let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, ws.close(None)).await;
}

async fn emit_error_and_close(
    ws: &mut ProxyWebSocketStream,
    event_tx: &mpsc::Sender<Result<TranscriptEvent, VoiceError>>,
    err: VoiceError,
) {
    close_ws_with_timeout(ws).await;
    let _ = event_tx.send(Err(err)).await;
}

async fn run_stt_session_loop(
    mut ws: ProxyWebSocketStream,
    config: SttSessionConfig,
    api_key: String,
    remaining_startup: Duration,
    mut cmd_rx: mpsc::Receiver<SttCommand>,
    event_tx: mpsc::Sender<Result<TranscriptEvent, VoiceError>>,
    cancel: CancellationToken,
) {
    let mut setup_complete = false;
    let mut activity_started = false;
    let mut finish_requested = false;
    let mut activity_ended = false;
    let mut saw_final = false;
    let mut saw_end_of_turn = false;
    let mut last_partial: Option<String> = None;

    let mut pre_buffer: VecDeque<i16> = VecDeque::new();
    let mut pcm_accum: VecDeque<i16> = VecDeque::new();

    let startup_sleep = tokio::time::sleep(remaining_startup);
    tokio::pin!(startup_sleep);

    let mut finalize_sleep: Option<std::pin::Pin<Box<Sleep>>> = None;
    let mut flush_sleep: Option<std::pin::Pin<Box<Sleep>>> = None;

    let mut cmd_closed = false;

    loop {
        let has_finalize_timer = finalize_sleep.is_some();
        let has_flush_timer = flush_sleep.is_some();

        tokio::select! {
            biased;

            _ = cancel.cancelled() => {
                close_ws_with_timeout(&mut ws).await;
                break;
            }

            maybe_msg = ws.next() => {
                match maybe_msg {
                    Some(Ok(WsMessage::Text(text))) => {
                        match handle_server_json(
                            text.as_str(),
                            &mut ws,
                            &config,
                            &api_key,
                            &mut setup_complete,
                            &mut activity_started,
                            &mut activity_ended,
                            finish_requested,
                            &mut pre_buffer,
                            &mut pcm_accum,
                            &mut flush_sleep,
                            &mut finalize_sleep,
                            &mut last_partial,
                            &mut saw_final,
                            &mut saw_end_of_turn,
                            &event_tx,
                        ).await {
                            ServerAction::Continue => {}
                            ServerAction::FinishClean => {
                                close_ws_with_timeout(&mut ws).await;
                                break;
                            }
                            ServerAction::Fail(err) => {
                                emit_error_and_close(&mut ws, &event_tx, err).await;
                                break;
                            }
                        }
                    }
                    Some(Ok(WsMessage::Binary(bytes))) => {
                        // Real Gemini Live production servers emit UTF-8 JSON inside Binary frames.
                        match std::str::from_utf8(&bytes) {
                            Ok(text) => {
                                match handle_server_json(
                                    text,
                                    &mut ws,
                                    &config,
                                    &api_key,
                                    &mut setup_complete,
                                    &mut activity_started,
                                    &mut activity_ended,
                                    finish_requested,
                                    &mut pre_buffer,
                                    &mut pcm_accum,
                                    &mut flush_sleep,
                                    &mut finalize_sleep,
                                    &mut last_partial,
                                    &mut saw_final,
                                    &mut saw_end_of_turn,
                                    &event_tx,
                                ).await {
                                    ServerAction::Continue => {}
                                    ServerAction::FinishClean => {
                                        close_ws_with_timeout(&mut ws).await;
                                        break;
                                    }
                                    ServerAction::Fail(err) => {
                                        emit_error_and_close(&mut ws, &event_tx, err).await;
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                emit_error_and_close(
                                    &mut ws,
                                    &event_tx,
                                    VoiceError::Internal(format!(
                                        "non-UTF-8 binary frame from Gemini Live STT: {err}"
                                    )),
                                ).await;
                                break;
                            }
                        }
                    }
                    Some(Ok(WsMessage::Ping(payload))) => {
                        if let Err(err) = ws.send(WsMessage::Pong(payload)).await {
                            emit_error_and_close(
                                &mut ws,
                                &event_tx,
                                VoiceError::NetworkError(format!("WebSocket pong failed: {err}"))
                                    .redacted(&[api_key.as_str()]),
                            ).await;
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Pong(_))) | Some(Ok(WsMessage::Frame(_))) => {}
                    Some(Ok(WsMessage::Close(frame))) => {
                        if saw_end_of_turn {
                            break;
                        }
                        if finish_requested {
                            if let Some(partial) = last_partial.take().filter(|s| !s.trim().is_empty()) {
                                let _ = event_tx.send(Ok(TranscriptEvent::Final {
                                    text: partial,
                                    language_code: None,
                                })).await;
                                saw_final = true;
                            }
                            if saw_final {
                                let _ = event_tx.send(Ok(TranscriptEvent::EndOfTurn)).await;
                                break;
                            }
                        }
                        let err = map_close_frame_error(frame.as_ref(), &api_key);
                        let _ = event_tx.send(Err(err)).await;
                        break;
                    }
                    Some(Err(err)) => {
                        let voice_err = VoiceError::NetworkError(format!(
                            "Gemini Live STT stream error: {err}"
                        ))
                        .redacted(&[api_key.as_str()]);
                        let _ = event_tx.send(Err(voice_err)).await;
                        break;
                    }
                    None => {
                        if saw_end_of_turn {
                            break;
                        }
                        if finish_requested {
                            if let Some(partial) = last_partial.take().filter(|s| !s.trim().is_empty()) {
                                let _ = event_tx.send(Ok(TranscriptEvent::Final {
                                    text: partial,
                                    language_code: None,
                                })).await;
                                saw_final = true;
                            }
                            if saw_final {
                                let _ = event_tx.send(Ok(TranscriptEvent::EndOfTurn)).await;
                                break;
                            }
                        }
                        let _ = event_tx
                            .send(Err(VoiceError::NetworkError(
                                "Gemini Live STT stream closed unexpectedly".into(),
                            )))
                            .await;
                        break;
                    }
                }
            }

            _ = &mut startup_sleep, if !setup_complete => {
                emit_error_and_close(
                    &mut ws,
                    &event_tx,
                    VoiceError::StartupTimeout {
                        timeout_ms: config.startup_timeout_ms,
                    },
                ).await;
                break;
            }

            _ = async {
                if let Some(timer) = finalize_sleep.as_mut() {
                    timer.as_mut().await;
                }
            }, if has_finalize_timer => {
                if let Some(partial) = last_partial.take().filter(|s| !s.trim().is_empty()) {
                    let _ = event_tx.send(Ok(TranscriptEvent::Final {
                        text: partial,
                        language_code: None,
                    })).await;
                    saw_final = true;
                }
                if saw_final {
                    if !saw_end_of_turn {
                        let _ = event_tx.send(Ok(TranscriptEvent::EndOfTurn)).await;
                    }
                    close_ws_with_timeout(&mut ws).await;
                } else {
                    emit_error_and_close(
                        &mut ws,
                        &event_tx,
                        VoiceError::FinalizeTimeout {
                            timeout_ms: config.finalize_timeout_ms,
                        },
                    ).await;
                }
                break;
            }

            _ = async {
                if let Some(timer) = flush_sleep.as_mut() {
                    timer.as_mut().await;
                }
            }, if has_flush_timer => {
                flush_sleep = None;
                if setup_complete && !pcm_accum.is_empty()
                    && let Err(err) = flush_audio_batches(
                        &mut ws,
                        &mut pcm_accum,
                        config.sample_rate_hz,
                        config.activity_mode,
                        &mut activity_started,
                        true,
                        &api_key,
                    ).await
                {
                    emit_error_and_close(&mut ws, &event_tx, err).await;
                    break;
                }
            }

            maybe_cmd = cmd_rx.recv(), if !cmd_closed => {
                match maybe_cmd {
                    Some(SttCommand::Cancel) => {
                        close_ws_with_timeout(&mut ws).await;
                        break;
                    }
                    Some(SttCommand::PushAudio(samples)) => {
                        if finish_requested {
                            continue;
                        }
                        if !setup_complete {
                            for s in samples {
                                if pre_buffer.len() >= MAX_PREBUFFER_SAMPLES {
                                    pre_buffer.pop_front();
                                }
                                pre_buffer.push_back(s);
                            }
                        } else {
                            pcm_accum.extend(samples);
                            if pcm_accum.len() >= AUDIO_BATCH_TARGET_SAMPLES {
                                flush_sleep = None;
                                if let Err(err) = flush_audio_batches(
                                    &mut ws,
                                    &mut pcm_accum,
                                    config.sample_rate_hz,
                                    config.activity_mode,
                                    &mut activity_started,
                                    false,
                                    &api_key,
                                ).await {
                                    emit_error_and_close(&mut ws, &event_tx, err).await;
                                    break;
                                }
                            }
                            if !pcm_accum.is_empty() && flush_sleep.is_none() {
                                flush_sleep = Some(Box::pin(tokio::time::sleep(
                                    AUDIO_PARTIAL_FLUSH_INTERVAL,
                                )));
                            }
                        }
                    }
                    Some(SttCommand::FinishInput) => {
                        if finish_requested {
                            continue;
                        }
                        finish_requested = true;
                        flush_sleep = None;
                        if setup_complete {
                            if let Err(err) = finalize_audio_output(
                                &mut ws,
                                &mut pcm_accum,
                                config.sample_rate_hz,
                                config.activity_mode,
                                &mut activity_started,
                                &mut activity_ended,
                                &api_key,
                            ).await {
                                emit_error_and_close(&mut ws, &event_tx, err).await;
                                break;
                            }
                            finalize_sleep = Some(Box::pin(tokio::time::sleep(
                                Duration::from_millis(config.finalize_timeout_ms.max(1)),
                            )));
                        }
                    }
                    None => {
                        cmd_closed = true;
                    }
                }
            }
        }
    }
}

async fn finalize_audio_output(
    ws: &mut ProxyWebSocketStream,
    pcm_accum: &mut VecDeque<i16>,
    sample_rate_hz: u32,
    activity_mode: ActivityMode,
    activity_started: &mut bool,
    activity_ended: &mut bool,
    api_key: &str,
) -> Result<(), VoiceError> {
    if !pcm_accum.is_empty() {
        flush_audio_batches(
            ws,
            pcm_accum,
            sample_rate_hz,
            activity_mode,
            activity_started,
            true,
            api_key,
        )
        .await?;
    }
    if matches!(activity_mode, ActivityMode::Manual) && !*activity_ended {
        if !*activity_started {
            send_ws_text(ws, build_activity_start_frame(), api_key).await?;
            *activity_started = true;
        }
        send_ws_text(ws, build_activity_end_frame(), api_key).await?;
        *activity_ended = true;
    }
    Ok(())
}

enum ServerAction {
    Continue,
    FinishClean,
    Fail(VoiceError),
}

#[allow(clippy::too_many_arguments)]
async fn handle_server_json(
    raw_text: &str,
    ws: &mut ProxyWebSocketStream,
    config: &SttSessionConfig,
    api_key: &str,
    setup_complete: &mut bool,
    activity_started: &mut bool,
    activity_ended: &mut bool,
    finish_requested: bool,
    pre_buffer: &mut VecDeque<i16>,
    pcm_accum: &mut VecDeque<i16>,
    flush_sleep: &mut Option<std::pin::Pin<Box<Sleep>>>,
    finalize_sleep: &mut Option<std::pin::Pin<Box<Sleep>>>,
    last_partial: &mut Option<String>,
    saw_final: &mut bool,
    saw_end_of_turn: &mut bool,
    event_tx: &mpsc::Sender<Result<TranscriptEvent, VoiceError>>,
) -> ServerAction {
    let payload: Value = match serde_json::from_str(raw_text) {
        Ok(v) => v,
        Err(err) => {
            return ServerAction::Fail(
                VoiceError::Internal(format!("invalid JSON frame from Gemini Live STT: {err}"))
                    .redacted(&[api_key]),
            );
        }
    };

    if payload.get("setupComplete").is_some() && !*setup_complete {
        *setup_complete = true;
        if !pre_buffer.is_empty() {
            pcm_accum.append(pre_buffer);
        }
        if finish_requested {
            if let Err(err) = finalize_audio_output(
                ws,
                pcm_accum,
                config.sample_rate_hz,
                config.activity_mode,
                activity_started,
                activity_ended,
                api_key,
            )
            .await
            {
                return ServerAction::Fail(err);
            }
            *finalize_sleep = Some(Box::pin(tokio::time::sleep(Duration::from_millis(
                config.finalize_timeout_ms.max(1),
            ))));
        } else if !pcm_accum.is_empty() {
            // Flush all pre-buffered speech immediately so startup audio incurs zero extra delay.
            if let Err(err) = flush_audio_batches(
                ws,
                pcm_accum,
                config.sample_rate_hz,
                config.activity_mode,
                activity_started,
                true,
                api_key,
            )
            .await
            {
                return ServerAction::Fail(err);
            }
            *flush_sleep = None;
        }
    }

    if let Some(go_away) = payload.get("goAway") {
        let time_left = go_away
            .get("timeLeft")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return ServerAction::Fail(VoiceError::Retryable {
            message: format!("Gemini Live STT server requested goAway (timeLeft={time_left})"),
            retry_after_ms: None,
        });
    }

    if let Some(server_content) = payload.get("serverContent") {
        if let Some(interim_text) = server_content
            .get("interimInputTranscription")
            .and_then(|v| v.get("text"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            *last_partial = Some(interim_text.to_owned());
            if event_tx
                .send(Ok(TranscriptEvent::Partial {
                    text: interim_text.to_owned(),
                }))
                .await
                .is_err()
            {
                return ServerAction::FinishClean;
            }
        }

        if let Some(input_tx) = server_content.get("inputTranscription")
            && let Some(final_text) = input_tx
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        {
            let language_code = input_tx
                .get("languageCode")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            *last_partial = None;
            *saw_final = true;
            if event_tx
                .send(Ok(TranscriptEvent::Final {
                    text: final_text.to_owned(),
                    language_code,
                }))
                .await
                .is_err()
            {
                return ServerAction::FinishClean;
            }
        }

        let gen_complete = server_content
            .get("generationComplete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let turn_complete = server_content
            .get("turnComplete")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if gen_complete || turn_complete {
            *saw_end_of_turn = true;
            if event_tx
                .send(Ok(TranscriptEvent::EndOfTurn))
                .await
                .is_err()
            {
                return ServerAction::FinishClean;
            }
            if finish_requested || matches!(config.activity_mode, ActivityMode::AutoEndpoint) {
                return ServerAction::FinishClean;
            }
        }
    }

    ServerAction::Continue
}

fn map_close_frame_error(
    frame: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame>,
    api_key: &str,
) -> VoiceError {
    if let Some(f) = frame {
        let code_u16: u16 = f.code.into();
        let reason = f.reason.as_str();
        let reason_lower = reason.to_ascii_lowercase();
        if code_u16 == 1008
            || reason_lower.contains("api key")
            || reason_lower.contains("unauthorized")
            || reason_lower.contains("permission")
            || reason_lower.contains("unauthenticated")
        {
            return VoiceError::AuthError(format!(
                "Gemini Live STT closed with auth/policy error ({code_u16}): {reason}"
            ))
            .redacted(&[api_key]);
        }
        return VoiceError::NetworkError(format!(
            "Gemini Live STT closed prematurely ({code_u16}): {reason}"
        ))
        .redacted(&[api_key]);
    }
    VoiceError::NetworkError("Gemini Live STT closed without close frame".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_live_ws_url_for_https_and_http_without_key_query() {
        let prod =
            build_gemini_live_ws_url("https://generativelanguage.googleapis.com").unwrap();
        assert_eq!(
            prod,
            "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
        );
        assert!(!prod.contains("?key="));

        let local = build_gemini_live_ws_url("http://127.0.0.1:18080/").unwrap();
        assert_eq!(
            local,
            "ws://127.0.0.1:18080/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
        );

        let v6 = build_gemini_live_ws_url("http://[::1]:19090").unwrap();
        assert_eq!(
            v6,
            "ws://[::1]:19090/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
        );
    }

    #[test]
    fn setup_frame_omits_empty_vocab_filters_secrets_and_sets_vad_flag() {
        let api_key = "AIzaSyTestSecretKey12345";
        let empty = build_setup_frame(
            "gemini-transcribe-live-1",
            ActivityMode::Manual,
            &HotwordSet::empty(),
            api_key,
        )
        .unwrap();
        assert_eq!(empty["setup"]["model"], "models/gemini-transcribe-live-1");
        assert_eq!(empty["setup"]["inputAudioTranscription"], json!({}));
        assert_eq!(
            empty["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
            json!(true)
        );

        let hw = HotwordSet::new(
            vec![
                "  Furifuri  ".into(),
                "".into(),
                "   ".into(),
                "Furifuri".into(),
                "AIzaSyLeakedKey".into(),
                api_key.into(),
                "sonora".into(),
            ],
            SensitivityLevel::Normal,
            true,
        );
        let auto_frame = build_setup_frame(
            "models/gemini-transcribe-live-1",
            ActivityMode::AutoEndpoint,
            &hw,
            api_key,
        )
        .unwrap();
        assert_eq!(
            auto_frame["setup"]["inputAudioTranscription"]["customVocabulary"],
            json!(["Furifuri", "sonora"])
        );
        assert_eq!(
            auto_frame["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
            json!(false)
        );

        // Unfiltered sensitive hotword set must be dropped entirely.
        let unsafe_hw = HotwordSet::new(
            vec!["Password123".into()],
            SensitivityLevel::Secret,
            false,
        );
        let safe_frame = build_setup_frame(
            "gemini-transcribe-live-1",
            ActivityMode::Manual,
            &unsafe_hw,
            api_key,
        )
        .unwrap();
        assert_eq!(safe_frame["setup"]["inputAudioTranscription"], json!({}));
    }
}
