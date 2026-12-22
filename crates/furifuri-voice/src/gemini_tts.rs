//! Gemini streaming Text-to-Speech provider (`gemini-3.8-flash-lite-tts` / `gemini-3.8-flash-tts`).
//!
//! Wire protocol (verified against `generativelanguage.googleapis.com`):
//! - Endpoint: `POST {base}/v1beta/models/{model}:streamGenerateContent?alt=sse` (also supports
//!   single-JSON `:generateContent` responses);
//! - Auth: `x-goog-api-key` HTTP header only (never `?key=`);
//! - Transport: reuses [`furifuri_net::build_http_client`] (explicit `rustls/ring`, proxy-aware,
//!   no total request `.timeout()`, using `connect_timeout` + idle `read_timeout`) and
//!   [`furifuri_net::SseFrameDecoder`];
//! - Audio decoding: supports both streaming `audio/l16; rate=<Hz>; channels=<N>` (case-insensitive
//!   parameter parsing, never hardcoding 24kHz, s16le -> `Vec<f32>`) and RIFF `audio/wav` payloads,
//!   while safely ignoring trailing empty text frames (`parts: [{"text": ""}]`, `finishReason: "STOP"`);
//! - Bounded concurrent prefetch (`max_in_flight = 2` by default) with strict FIFO output ordering
//!   and cancel-safe [`TtsStreamSession::next_chunk`].

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use furifuri_core::SpeechSegment;
use furifuri_net::SseFrameDecoder;
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::error::VoiceError;
use crate::traits::{TtsProvider, TtsStreamSession};
use crate::types::{TtsAudioChunk, TtsOutputRouting, TtsSessionConfig};

/// Default bounded number of concurrent in-flight TTS segment synthesis requests.
pub const DEFAULT_TTS_MAX_IN_FLIGHT: usize = 2;

/// Low sampling temperature sent to Gemini TTS to preserve prosody, pace, and timbre
/// consistency across progressive speech segments (including Bridge / Tail Handoff clips).
pub const DEFAULT_TTS_TEMPERATURE: f32 = 0.2;

/// Default TCP/TLS connection timeout for Gemini TTS requests.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Command channel capacity from `enqueue_segment` / `flush` to the session coordinator.
const CMD_CHANNEL_CAPACITY: usize = 64;

/// Output chunk channel capacity from coordinator to `next_chunk`.
const OUTPUT_CHANNEL_CAPACITY: usize = 32;

/// Per-segment worker channel capacity for streaming prefetched PCM chunks.
const SEGMENT_CHANNEL_CAPACITY: usize = 16;

/// Decoded PCM audio samples with explicit sample rate and channel count.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedPcm {
    pub pcm_f32: Vec<f32>,
    pub sample_rate_hz: u32,
    pub channels: u16,
}

/// Parsed audio MIME specification from Gemini `inlineData.mimeType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioMimeFormat {
    L16 { sample_rate_hz: u32, channels: u16 },
    Wav,
}

/// Streaming Gemini TTS provider.
#[derive(Debug, Clone)]
pub struct GeminiTtsProvider {
    max_in_flight: usize,
}

impl Default for GeminiTtsProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl GeminiTtsProvider {
    pub fn new() -> Self {
        Self {
            max_in_flight: DEFAULT_TTS_MAX_IN_FLIGHT,
        }
    }

    /// Overrides the bounded concurrent prefetch limit (clamped to at least 1).
    pub fn with_max_in_flight(mut self, max_in_flight: usize) -> Self {
        self.max_in_flight = max_in_flight.max(1);
        self
    }

    pub fn max_in_flight(&self) -> usize {
        self.max_in_flight
    }
}

fn normalize_model_segment(model: &str) -> Result<String, VoiceError> {
    let trimmed = model.trim().trim_start_matches('/');
    let seg = trimmed.strip_prefix("models/").unwrap_or(trimmed);
    if seg.is_empty() {
        return Err(VoiceError::InvalidConfig(
            "Gemini TTS model name must not be empty".into(),
        ));
    }
    Ok(seg.to_owned())
}

/// Builds the Gemini TTS SSE streaming URL (never appends `?key=`).
pub fn build_tts_stream_url(base_url: &str, model: &str) -> Result<String, VoiceError> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(VoiceError::InvalidConfig(
            "Gemini TTS api_base_url must not be empty".into(),
        ));
    }
    let model_seg = normalize_model_segment(model)?;
    Ok(format!(
        "{base}/v1beta/models/{model_seg}:streamGenerateContent?alt=sse"
    ))
}

/// Deterministically derives a strictly positive `i32` acoustic seed from a Gemini TTS voice
/// name using 64-bit FNV-1a so every segment synthesized with the same voice / session shares
/// identical sampling stability across stateless HTTP requests.
pub fn derive_tts_session_seed(voice: &str) -> i32 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = FNV_OFFSET_BASIS;
    for byte in voice.trim().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    let folded = ((hash ^ (hash >> 32)) & 0x7fff_ffff) as i32;
    if folded == 0 { 1 } else { folded }
}

/// Builds the exact Gemini TTS request JSON body for a single [`SpeechSegment`] using an
/// explicit sampling `seed` and [`DEFAULT_TTS_TEMPERATURE`].
pub fn build_tts_request_body_with_seed(spoken_text: &str, voice: &str, seed: i32) -> Value {
    // Round f32 -> f64 to 3 decimals so JSON serializes cleanly as `0.2` instead of
    // IEEE-754 f32 widening noise (`0.20000000298023224`).
    let temperature = (f64::from(DEFAULT_TTS_TEMPERATURE) * 1_000.0).round() / 1_000.0;
    json!({
        "contents": [
            {
                "role": "user",
                "parts": [
                    { "text": spoken_text }
                ]
            }
        ],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "temperature": temperature,
            "seed": seed,
            "speechConfig": {
                "voiceConfig": {
                    "prebuiltVoiceConfig": {
                        "voiceName": voice
                    }
                }
            }
        }
    })
}

/// Builds the exact Gemini TTS request JSON body for a single [`SpeechSegment`] with
/// [`DEFAULT_TTS_TEMPERATURE`] and a deterministic voice-derived session seed.
pub fn build_tts_request_body(spoken_text: &str, voice: &str) -> Value {
    build_tts_request_body_with_seed(spoken_text, voice, derive_tts_session_seed(voice))
}

/// Parses a Gemini `inlineData.mimeType` string case-insensitively (never hardcoding 24kHz).
pub fn parse_audio_mime_type(
    mime_type: &str,
    fallback_sample_rate_hz: u32,
) -> Result<AudioMimeFormat, VoiceError> {
    let mut parts = mime_type.split(';');
    let media_type = parts
        .next()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    match media_type.as_str() {
        "audio/l16" | "audio/pcm" => {
            let mut rate: Option<u32> = None;
            let mut channels: u16 = 1;
            for param in parts {
                if let Some((k, v)) = param.split_once('=') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim().trim_matches('"');
                    match key.as_str() {
                        "rate" | "samplerate" => {
                            let parsed = val.parse::<u32>().map_err(|_| {
                                VoiceError::Internal(format!(
                                    "invalid sample rate `{val}` in audio mimeType `{mime_type}`"
                                ))
                            })?;
                            if parsed == 0 {
                                return Err(VoiceError::Internal(format!(
                                    "zero sample rate in audio mimeType `{mime_type}`"
                                )));
                            }
                            rate = Some(parsed);
                        }
                        "channels" => {
                            let parsed = val.parse::<u16>().map_err(|_| {
                                VoiceError::Internal(format!(
                                    "invalid channel count `{val}` in audio mimeType `{mime_type}`"
                                ))
                            })?;
                            if parsed == 0 {
                                return Err(VoiceError::Internal(format!(
                                    "zero channels in audio mimeType `{mime_type}`"
                                )));
                            }
                            channels = parsed;
                        }
                        _ => {}
                    }
                }
            }
            let sample_rate_hz = rate.unwrap_or(fallback_sample_rate_hz);
            if sample_rate_hz == 0 {
                return Err(VoiceError::Internal(format!(
                    "missing sample rate in audio mimeType `{mime_type}`"
                )));
            }
            Ok(AudioMimeFormat::L16 {
                sample_rate_hz,
                channels,
            })
        }
        "audio/wav" | "audio/x-wav" | "audio/wave" => Ok(AudioMimeFormat::Wav),
        other => Err(VoiceError::Unsupported(format!(
            "unsupported TTS audio mimeType `{other}`"
        ))),
    }
}

/// Decodes little-endian signed 16-bit PCM bytes (`s16le`) into normalized `f32` samples.
pub fn decode_s16le_to_f32(bytes: &[u8]) -> Vec<f32> {
    let (pairs, _) = bytes.as_chunks::<2>();
    let mut out = Vec::with_capacity(pairs.len());
    for &pair in pairs {
        let sample = i16::from_le_bytes(pair);
        out.push((sample as f32 / 32_768.0).clamp(-1.0, 1.0));
    }
    out
}

/// Parses a RIFF WAVE (`audio/wav`) payload into normalized `f32` PCM plus real sample rate
/// and channel count. Shared with [`crate::os_tts`] for Windows WinRT speech streams.
pub fn parse_wav_pcm_f32(wav_bytes: &[u8]) -> Result<DecodedPcm, VoiceError> {
    if wav_bytes.len() < 12 {
        return Err(VoiceError::Internal(
            "WAV payload shorter than 12-byte RIFF header".into(),
        ));
    }
    if &wav_bytes[0..4] != b"RIFF" || &wav_bytes[8..12] != b"WAVE" {
        return Err(VoiceError::Internal(
            "invalid WAV header: missing RIFF/WAVE signature".into(),
        ));
    }

    let mut audio_format: Option<u16> = None;
    let mut channels: Option<u16> = None;
    let mut sample_rate_hz: Option<u32> = None;
    let mut bits_per_sample: Option<u16> = None;
    let mut data_slice: Option<&[u8]> = None;

    let mut offset = 12usize;
    while offset <= wav_bytes.len().saturating_sub(8) {
        let chunk_id = &wav_bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            wav_bytes[offset + 4],
            wav_bytes[offset + 5],
            wav_bytes[offset + 6],
            wav_bytes[offset + 7],
        ]) as usize;
        let payload_start = offset + 8;

        if chunk_id == b"fmt " {
            if payload_start + 16 > wav_bytes.len() || chunk_size < 16 {
                return Err(VoiceError::Internal(
                    "WAV `fmt ` chunk truncated (expected >= 16 bytes)".into(),
                ));
            }
            let fmt_bytes = &wav_bytes[payload_start..payload_start + chunk_size.min(wav_bytes.len() - payload_start)];
            let mut fmt_tag = u16::from_le_bytes([fmt_bytes[0], fmt_bytes[1]]);
            let ch = u16::from_le_bytes([fmt_bytes[2], fmt_bytes[3]]);
            let sr = u32::from_le_bytes([fmt_bytes[4], fmt_bytes[5], fmt_bytes[6], fmt_bytes[7]]);
            let bps = u16::from_le_bytes([fmt_bytes[14], fmt_bytes[15]]);

            // Handle WAVE_FORMAT_EXTENSIBLE (0xFFFE) by inspecting the 2-byte subformat code.
            if fmt_tag == 0xFFFE && fmt_bytes.len() >= 26 {
                fmt_tag = u16::from_le_bytes([fmt_bytes[24], fmt_bytes[25]]);
            }

            audio_format = Some(fmt_tag);
            channels = Some(ch);
            sample_rate_hz = Some(sr);
            bits_per_sample = Some(bps);
        } else if chunk_id == b"data" {
            // Streaming WAV generators (e.g. WinRT SpeechSynthesisStream) may write 0 or
            // 0xFFFFFFFF for chunk_size to indicate data runs until EOF.
            let payload_end = if chunk_size == 0 || chunk_size == u32::MAX as usize {
                wav_bytes.len()
            } else {
                payload_start.saturating_add(chunk_size).min(wav_bytes.len())
            };
            data_slice = Some(&wav_bytes[payload_start..payload_end]);
            break;
        }

        // Advance to next chunk (RIFF chunks are 2-byte aligned).
        let padded = chunk_size.saturating_add(chunk_size & 1);
        match payload_start.checked_add(padded) {
            Some(next) if next > offset && next <= wav_bytes.len() => offset = next,
            _ => break,
        }
    }

    let fmt_tag = audio_format
        .ok_or_else(|| VoiceError::Internal("WAV payload missing `fmt ` chunk".into()))?;
    let channels = channels
        .filter(|&c| c > 0)
        .ok_or_else(|| VoiceError::Internal("WAV payload has invalid zero channel count".into()))?;
    let sample_rate_hz = sample_rate_hz
        .filter(|&sr| sr > 0)
        .ok_or_else(|| VoiceError::Internal("WAV payload has invalid zero sample rate".into()))?;
    let bits_per_sample = bits_per_sample
        .ok_or_else(|| VoiceError::Internal("WAV payload missing bits_per_sample".into()))?;
    let data = data_slice
        .ok_or_else(|| VoiceError::Internal("WAV payload missing `data` chunk".into()))?;

    let pcm_f32 = match (fmt_tag, bits_per_sample) {
        (1, 8) => data
            .iter()
            .map(|&b| ((b as f32 - 128.0) / 128.0).clamp(-1.0, 1.0))
            .collect(),
        (1, 16) => decode_s16le_to_f32(data),
        (1, 24) => data
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&b| {
                let raw = (b[0] as i32) | ((b[1] as i32) << 8) | ((b[2] as i32) << 16);
                let signed = (raw << 8) >> 8;
                (signed as f32 / 8_388_608.0).clamp(-1.0, 1.0)
            })
            .collect(),
        (1, 32) => data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| {
                let sample = i32::from_le_bytes(b);
                (sample as f32 / 2_147_483_648.0).clamp(-1.0, 1.0)
            })
            .collect(),
        (3, 32) => data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| {
                let sample = f32::from_le_bytes(b);
                if sample.is_finite() {
                    sample.clamp(-1.0, 1.0)
                } else {
                    0.0
                }
            })
            .collect(),
        (fmt, bps) => {
            return Err(VoiceError::Unsupported(format!(
                "unsupported WAV format tag {fmt} with {bps}-bit samples"
            )));
        }
    };

    Ok(DecodedPcm {
        pcm_f32,
        sample_rate_hz,
        channels,
    })
}

/// Downmixes interleaved multi-channel PCM into mono `f32` samples.
#[allow(dead_code)]
pub(crate) fn downmix_interleaved_to_mono(samples: &[f32], channels: u16) -> Vec<f32> {
    let ch = usize::from(channels);
    if ch <= 1 {
        return samples.to_vec();
    }
    let frames = samples.len() / ch;
    let mut mono = Vec::with_capacity(frames);
    let inv = 1.0 / (ch as f32);
    for frame in samples.chunks_exact(ch) {
        let sum: f32 = frame.iter().copied().sum();
        mono.push((sum * inv).clamp(-1.0, 1.0));
    }
    mono
}

/// Parses HTTP `Retry-After` seconds or Gemini error JSON `retryDelay` (e.g. `"2.5s"`).
pub fn parse_retry_after_ms(header_value: Option<&str>, body: &str) -> Option<u64> {
    if let Some(raw) = header_value.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(secs) = raw.parse::<u64>() {
            return Some(secs.saturating_mul(1_000));
        }
        if let Ok(secs_f) = raw.parse::<f64>()
            && secs_f.is_finite()
            && secs_f >= 0.0
        {
            return Some((secs_f * 1_000.0).round() as u64);
        }
    }

    if let Ok(val) = serde_json::from_str::<Value>(body)
        && let Some(details) = val
            .get("error")
            .and_then(|e| e.get("details"))
            .and_then(Value::as_array)
    {
        for detail in details {
            if let Some(delay_str) = detail.get("retryDelay").and_then(Value::as_str)
                && let Some(secs_str) = delay_str.trim().strip_suffix('s')
                && let Ok(secs_f) = secs_str.parse::<f64>()
                && secs_f.is_finite()
                && secs_f >= 0.0
            {
                return Some((secs_f * 1_000.0).round() as u64);
            }
        }
    }

    None
}

fn classify_http_status_error(
    status: u16,
    retry_after_header: Option<&str>,
    body: &str,
    api_key: &str,
) -> VoiceError {
    let summary = extract_error_summary(body, status);
    let err = match status {
        401 | 403 => VoiceError::AuthError(summary),
        408 | 429 | 500 | 502 | 503 | 504 => VoiceError::Retryable {
            message: summary,
            retry_after_ms: parse_retry_after_ms(retry_after_header, body),
        },
        400 => {
            if body.contains("API_KEY_INVALID") || body.contains("PERMISSION_DENIED") {
                VoiceError::AuthError(summary)
            } else {
                VoiceError::Internal(summary)
            }
        }
        _ => VoiceError::Internal(summary),
    };
    err.redacted(&[api_key])
}

fn extract_error_summary(body: &str, status: u16) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(body)
        && let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    {
        return format!("Gemini TTS HTTP {status}: {msg}");
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        format!("Gemini TTS request failed with HTTP {status}")
    } else {
        let snippet: String = trimmed.chars().take(240).collect();
        format!("Gemini TTS HTTP {status}: {snippet}")
    }
}

enum TtsCommand {
    Enqueue(SpeechSegment),
    Flush,
}

struct InFlightSegment {
    rx: mpsc::Receiver<Result<TtsAudioChunk, VoiceError>>,
}

struct SharedTtsContext {
    client: reqwest::Client,
    url: String,
    voice: String,
    session_seed: i32,
    fallback_sample_rate_hz: u32,
    api_key: String,
}

impl TtsProvider for GeminiTtsProvider {
    fn provider_id(&self) -> &str {
        "gemini-tts"
    }

    fn output_routing(&self) -> TtsOutputRouting {
        TtsOutputRouting::InProcessPcm
    }

    fn open_session(
        &self,
        config: TtsSessionConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn TtsStreamSession>, VoiceError>> {
        let max_in_flight = self.max_in_flight;
        Box::pin(async move {
            let api_key = config
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .ok_or_else(|| VoiceError::AuthError("missing Gemini API key for TTS".into()))?
                .to_owned();

            let voice = config.voice.trim();
            if voice.is_empty() {
                return Err(VoiceError::InvalidConfig(
                    "Gemini TTS voice name must not be empty".into(),
                ));
            }

            let url = build_tts_stream_url(&config.provider.api_base_url, &config.model)?;

            let read_timeout = Duration::from_millis(config.request_timeout_ms.max(1_000));
            let connect_timeout = DEFAULT_CONNECT_TIMEOUT.min(read_timeout);
            let (client, _decision) =
                furifuri_net::build_http_client(&config.provider, connect_timeout, read_timeout)?;

            let shared = Arc::new(SharedTtsContext {
                client,
                url,
                voice: voice.to_owned(),
                session_seed: derive_tts_session_seed(voice),
                fallback_sample_rate_hz: config.sample_rate_hz,
                api_key,
            });

            let caller_cancel = cancel.child_token();
            let (cmd_tx, cmd_rx) = mpsc::channel(CMD_CHANNEL_CAPACITY);
            let (output_tx, output_rx) = mpsc::channel(OUTPUT_CHANNEL_CAPACITY);

            let coordinator_cancel = caller_cancel.clone();
            tokio::spawn(async move {
                run_tts_coordinator(shared, max_in_flight, cmd_rx, output_tx, coordinator_cancel)
                    .await;
            });

            Ok(Box::new(GeminiTtsSession {
                cmd_tx: Some(cmd_tx),
                output_rx,
                caller_cancel,
                closed: false,
            }) as Box<dyn TtsStreamSession>)
        })
    }
}

/// Active cancel-safe Gemini TTS session with bounded concurrent prefetch and strict FIFO order.
pub struct GeminiTtsSession {
    cmd_tx: Option<mpsc::Sender<TtsCommand>>,
    output_rx: mpsc::Receiver<Result<TtsAudioChunk, VoiceError>>,
    caller_cancel: CancellationToken,
    closed: bool,
}

impl Drop for GeminiTtsSession {
    fn drop(&mut self) {
        self.caller_cancel.cancel();
    }
}

impl TtsStreamSession for GeminiTtsSession {
    fn enqueue_segment(&mut self, segment: SpeechSegment) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            if self.caller_cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            let Some(tx) = self.cmd_tx.as_ref() else {
                return Ok(());
            };
            tokio::select! {
                biased;
                _ = self.caller_cancel.cancelled() => Err(VoiceError::Cancelled),
                res = tx.send(TtsCommand::Enqueue(segment)) => {
                    // If the coordinator already exited due to an upstream error (e.g. 429/401),
                    // do NOT mask it with `Cancelled` or a generic error; let `next_chunk()`
                    // deliver the authoritative upstream `VoiceError` queued in `output_rx`.
                    if res.is_err() && self.caller_cancel.is_cancelled() {
                        Err(VoiceError::Cancelled)
                    } else {
                        Ok(())
                    }
                }
            }
        })
    }

    fn flush(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            if self.caller_cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            if let Some(tx) = self.cmd_tx.take() {
                let _ = tx.send(TtsCommand::Flush).await;
            }
            Ok(())
        })
    }

    fn cancel(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            self.closed = true;
            self.cmd_tx = None;
            self.caller_cancel.cancel();
            self.output_rx.close();
            while self.output_rx.try_recv().is_ok() {}
            Ok(())
        })
    }

    fn output_routing(&self) -> TtsOutputRouting {
        TtsOutputRouting::InProcessPcm
    }

    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<TtsAudioChunk>, VoiceError>> {
        Box::pin(async move {
            if self.closed {
                return Ok(None);
            }
            // Cancel-safe: dropping this future inside `tokio::select!` only cancels the
            // channel receive wait and never drops decoded chunks or aborts synthesis.
            match self.output_rx.recv().await {
                Some(Ok(chunk)) => Ok(Some(chunk)),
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

fn spawn_segment_worker(
    shared: Arc<SharedTtsContext>,
    segment: SpeechSegment,
    cancel: CancellationToken,
) -> InFlightSegment {
    let (tx, rx) = mpsc::channel(SEGMENT_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        if let Err(err) = synthesize_segment(&shared, &segment, &tx, &cancel).await
            && !matches!(err, VoiceError::Cancelled)
            && !cancel.is_cancelled()
        {
            let _ = tx.send(Err(err)).await;
        }
    });
    InFlightSegment { rx }
}

async fn run_tts_coordinator(
    shared: Arc<SharedTtsContext>,
    max_in_flight: usize,
    mut cmd_rx: mpsc::Receiver<TtsCommand>,
    output_tx: mpsc::Sender<Result<TtsAudioChunk, VoiceError>>,
    caller_cancel: CancellationToken,
) {
    // Separate child token for in-flight segment workers so internal error-driven abort
    // NEVER cancels `caller_cancel` (preserving upstream Retryable/AuthError for callers).
    let workers_cancel = caller_cancel.child_token();
    let mut pending_segments: VecDeque<SpeechSegment> = VecDeque::new();
    let mut in_flight: VecDeque<InFlightSegment> = VecDeque::new();
    let mut ready_item: Option<Result<TtsAudioChunk, VoiceError>> = None;
    let mut flushed = false;
    let mut cmd_closed = false;

    loop {
        while in_flight.len() < max_in_flight {
            let Some(seg) = pending_segments.pop_front() else {
                break;
            };
            if seg.spoken_text.trim().is_empty() {
                continue;
            }
            in_flight.push_back(spawn_segment_worker(
                Arc::clone(&shared),
                seg,
                workers_cancel.child_token(),
            ));
        }

        if ready_item.is_none()
            && in_flight.is_empty()
            && pending_segments.is_empty()
            && (flushed || cmd_closed)
        {
            break;
        }

        let has_ready = ready_item.is_some();
        let can_poll_front = !has_ready && !in_flight.is_empty();

        tokio::select! {
            biased;

            _ = caller_cancel.cancelled() => {
                workers_cancel.cancel();
                break;
            }

            maybe_cmd = cmd_rx.recv(), if !cmd_closed => {
                match maybe_cmd {
                    Some(TtsCommand::Enqueue(seg)) => {
                        if !flushed {
                            pending_segments.push_back(seg);
                        }
                    }
                    Some(TtsCommand::Flush) => {
                        flushed = true;
                    }
                    None => {
                        cmd_closed = true;
                    }
                }
            }

            permit = output_tx.reserve(), if has_ready => {
                match permit {
                    Ok(permit) => {
                        if let Some(item) = ready_item.take() {
                            let is_err = item.is_err();
                            permit.send(item);
                            if is_err {
                                // Abort any prefetched/in-flight requests immediately on error,
                                // without cancelling `caller_cancel`.
                                workers_cancel.cancel();
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        workers_cancel.cancel();
                        break;
                    }
                }
            }

            maybe_chunk = async {
                in_flight.front_mut().unwrap().rx.recv().await
            }, if can_poll_front => {
                match maybe_chunk {
                    Some(item) => {
                        ready_item = Some(item);
                    }
                    None => {
                        in_flight.pop_front();
                    }
                }
            }
        }
    }

    workers_cancel.cancel();
}

struct SegmentDecodeState {
    segment_id: String,
    fallback_sample_rate_hz: u32,
    pending_odd_byte: Option<u8>,
    emitted_any_audio: bool,
    emitted_segment_end: bool,
    last_sample_rate_hz: u32,
    last_channels: u16,
}

impl SegmentDecodeState {
    fn new(segment_id: String, fallback_sample_rate_hz: u32) -> Self {
        Self {
            segment_id,
            fallback_sample_rate_hz,
            pending_odd_byte: None,
            emitted_any_audio: false,
            emitted_segment_end: false,
            last_sample_rate_hz: fallback_sample_rate_hz,
            last_channels: 1,
        }
    }

    fn process_response_payload(
        &mut self,
        payload: &Value,
        api_key: &str,
    ) -> Result<Vec<TtsAudioChunk>, VoiceError> {
        if let Some(err_obj) = payload.get("error") {
            let status = err_obj.get("code").and_then(Value::as_u64).unwrap_or(500) as u16;
            let raw = payload.to_string();
            return Err(classify_http_status_error(status, None, &raw, api_key));
        }

        let mut chunks = Vec::new();
        let Some(candidates) = payload.get("candidates").and_then(Value::as_array) else {
            return Ok(chunks);
        };
        if candidates.is_empty() {
            return Ok(chunks);
        }

        let candidate = &candidates[0];
        let finish_reason = candidate
            .get("finishReason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "FINISH_REASON_UNSPECIFIED");

        if let Some(parts) = candidate
            .get("content")
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
        {
            for part in parts {
                if let Some(inline_data) = part.get("inlineData") {
                    let mime_type = inline_data
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            VoiceError::Internal("Gemini TTS inlineData missing mimeType".into())
                        })?;
                    let b64_data = inline_data
                        .get("data")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            VoiceError::Internal("Gemini TTS inlineData missing data".into())
                        })?;
                    let compact: String = b64_data.chars().filter(|c| !c.is_whitespace()).collect();
                    let raw_bytes = base64::engine::general_purpose::STANDARD
                        .decode(compact.as_bytes())
                        .map_err(|err| {
                            VoiceError::Internal(format!(
                                "failed to decode Gemini TTS base64 audio: {err}"
                            ))
                        })?;

                    if raw_bytes.is_empty() {
                        continue;
                    }

                    match parse_audio_mime_type(mime_type, self.fallback_sample_rate_hz)? {
                        AudioMimeFormat::L16 {
                            sample_rate_hz,
                            channels,
                        } => {
                            let mut combined = Vec::with_capacity(
                                raw_bytes.len() + usize::from(self.pending_odd_byte.is_some()),
                            );
                            if let Some(prev) = self.pending_odd_byte.take() {
                                combined.push(prev);
                            }
                            combined.extend_from_slice(&raw_bytes);
                            if combined.len() % 2 == 1 {
                                self.pending_odd_byte = combined.pop();
                            }
                            let pcm_f32 = decode_s16le_to_f32(&combined);
                            if !pcm_f32.is_empty() {
                                self.emitted_any_audio = true;
                                self.last_sample_rate_hz = sample_rate_hz;
                                self.last_channels = channels;
                                chunks.push(TtsAudioChunk {
                                    segment_id: self.segment_id.clone(),
                                    pcm_f32,
                                    sample_rate_hz,
                                    channels,
                                    is_segment_end: false,
                                });
                            }
                        }
                        AudioMimeFormat::Wav => {
                            let decoded = parse_wav_pcm_f32(&raw_bytes)?;
                            if !decoded.pcm_f32.is_empty() {
                                self.emitted_any_audio = true;
                                self.last_sample_rate_hz = decoded.sample_rate_hz;
                                self.last_channels = decoded.channels;
                                chunks.push(TtsAudioChunk {
                                    segment_id: self.segment_id.clone(),
                                    pcm_f32: decoded.pcm_f32,
                                    sample_rate_hz: decoded.sample_rate_hz,
                                    channels: decoded.channels,
                                    is_segment_end: false,
                                });
                            }
                        }
                    }
                } else if part.get("text").is_some() {
                    // Real Gemini TTS SSE streams emit a trailing `parts: [{"text": ""}]` +
                    // `finishReason: "STOP"` frame with no inlineData. Safely ignore it.
                    continue;
                }
            }
        }

        if let Some(reason) = finish_reason {
            if is_safety_finish_reason(reason) && !self.emitted_any_audio {
                return Err(VoiceError::Internal(format!(
                    "Gemini TTS blocked audio output (finishReason={reason})"
                )));
            }
            if reason == "STOP" && self.emitted_any_audio {
                if let Some(last) = chunks.last_mut() {
                    last.is_segment_end = true;
                    self.emitted_segment_end = true;
                } else if !self.emitted_segment_end {
                    self.emitted_segment_end = true;
                    chunks.push(TtsAudioChunk {
                        segment_id: self.segment_id.clone(),
                        pcm_f32: Vec::new(),
                        sample_rate_hz: self.last_sample_rate_hz,
                        channels: self.last_channels,
                        is_segment_end: true,
                    });
                }
            }
        }

        Ok(chunks)
    }

    fn finish_eof(&mut self) -> Result<Option<TtsAudioChunk>, VoiceError> {
        if !self.emitted_any_audio {
            return Err(VoiceError::Internal(format!(
                "Gemini TTS stream for segment `{}` completed without any audio data",
                self.segment_id
            )));
        }
        if !self.emitted_segment_end {
            self.emitted_segment_end = true;
            return Ok(Some(TtsAudioChunk {
                segment_id: self.segment_id.clone(),
                pcm_f32: Vec::new(),
                sample_rate_hz: self.last_sample_rate_hz,
                channels: self.last_channels,
                is_segment_end: true,
            }));
        }
        Ok(None)
    }
}

fn is_safety_finish_reason(reason: &str) -> bool {
    matches!(
        reason,
        "SAFETY"
            | "RECITATION"
            | "PROHIBITED_CONTENT"
            | "BLOCKLIST"
            | "SPII"
            | "AUDIO_SAFETY"
    )
}

async fn send_chunk_checked(
    tx: &mpsc::Sender<Result<TtsAudioChunk, VoiceError>>,
    chunk: TtsAudioChunk,
    cancel: &CancellationToken,
) -> Result<(), VoiceError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(VoiceError::Cancelled),
        res = tx.send(Ok(chunk)) => res.map_err(|_| VoiceError::Cancelled),
    }
}

async fn synthesize_segment(
    shared: &SharedTtsContext,
    segment: &SpeechSegment,
    tx: &mpsc::Sender<Result<TtsAudioChunk, VoiceError>>,
    cancel: &CancellationToken,
) -> Result<(), VoiceError> {
    if cancel.is_cancelled() {
        return Err(VoiceError::Cancelled);
    }

    let body = build_tts_request_body_with_seed(
        &segment.spoken_text,
        &shared.voice,
        shared.session_seed,
    );
    let req_fut = shared
        .client
        .post(&shared.url)
        .header("x-goog-api-key", &shared.api_key)
        .header("content-type", "application/json")
        .json(&body)
        .send();

    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(VoiceError::Cancelled),
        res = req_fut => res.map_err(|err| {
            VoiceError::NetworkError(format!("Gemini TTS HTTP request failed: {err}"))
                .redacted(&[shared.api_key.as_str()])
        })?,
    };

    let status = response.status();
    let retry_after_header = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if !status.is_success() {
        let err_body = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(VoiceError::Cancelled),
            res = response.text() => res.unwrap_or_default(),
        };
        return Err(classify_http_status_error(
            status.as_u16(),
            retry_after_header.as_deref(),
            &err_body,
            &shared.api_key,
        ));
    }

    let mut decode_state =
        SegmentDecodeState::new(segment.segment_id.clone(), shared.fallback_sample_rate_hz);

    if content_type.contains("text/event-stream") {
        let mut decoder = SseFrameDecoder::new();
        let mut stream = response.bytes_stream();

        loop {
            let next_item = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(VoiceError::Cancelled),
                item = stream.next() => item,
            };

            let Some(bytes_res) = next_item else {
                break;
            };
            let bytes = bytes_res.map_err(|err| {
                VoiceError::NetworkError(format!("Gemini TTS SSE stream read error: {err}"))
                    .redacted(&[shared.api_key.as_str()])
            })?;

            let sse_events = decoder.push(&bytes).map_err(|err| {
                VoiceError::Internal(format!("Gemini TTS SSE decode error: {err}"))
            })?;
            for ev in sse_events {
                let trimmed = ev.data.trim();
                if trimmed.is_empty() || trimmed == "[DONE]" {
                    continue;
                }
                let payload: Value = serde_json::from_str(trimmed).map_err(|err| {
                    VoiceError::Internal(format!("invalid Gemini TTS SSE JSON frame: {err}"))
                        .redacted(&[shared.api_key.as_str()])
                })?;
                let chunks = decode_state.process_response_payload(&payload, &shared.api_key)?;
                for chunk in chunks {
                    send_chunk_checked(tx, chunk, cancel).await?;
                }
            }
        }

        if let Some(last_ev) = decoder
            .finish()
            .map_err(|err| VoiceError::Internal(format!("Gemini TTS SSE tail error: {err}")))?
        {
            let trimmed = last_ev.data.trim();
            if !trimmed.is_empty() && trimmed != "[DONE]" {
                let payload: Value = serde_json::from_str(trimmed).map_err(|err| {
                    VoiceError::Internal(format!("invalid Gemini TTS SSE final JSON frame: {err}"))
                        .redacted(&[shared.api_key.as_str()])
                })?;
                let chunks = decode_state.process_response_payload(&payload, &shared.api_key)?;
                for chunk in chunks {
                    send_chunk_checked(tx, chunk, cancel).await?;
                }
            }
        }
    } else {
        // Non-streaming JSON response (e.g. `:generateContent` or single `audio/wav` payload).
        let raw_bytes = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(VoiceError::Cancelled),
            res = response.bytes() => res.map_err(|err| {
                VoiceError::NetworkError(format!("Gemini TTS body read error: {err}"))
                    .redacted(&[shared.api_key.as_str()])
            })?,
        };
        let payload: Value = serde_json::from_slice(&raw_bytes).map_err(|err| {
            VoiceError::Internal(format!("invalid Gemini TTS JSON response: {err}"))
                .redacted(&[shared.api_key.as_str()])
        })?;
        match &payload {
            Value::Array(items) => {
                for item in items {
                    let chunks = decode_state.process_response_payload(item, &shared.api_key)?;
                    for chunk in chunks {
                        send_chunk_checked(tx, chunk, cancel).await?;
                    }
                }
            }
            _ => {
                let chunks = decode_state.process_response_payload(&payload, &shared.api_key)?;
                for chunk in chunks {
                    send_chunk_checked(tx, chunk, cancel).await?;
                }
            }
        }
    }

    if let Some(tail_chunk) = decode_state.finish_eof()? {
        send_chunk_checked(tx, tail_chunk, cancel).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_test_wav_16bit(sample_rate_hz: u32, channels: u16, samples: &[i16]) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let byte_rate = sample_rate_hz * u32::from(channels) * 2;
        let block_align = channels * 2;
        // Include an extra `JUNK` chunk before `data` to test chunk skipping.
        let junk_payload = b"ABCD";
        let riff_size = 4 + (8 + 16) + (8 + junk_payload.len() as u32) + (8 + data_len);

        let mut buf = Vec::with_capacity((riff_size + 8) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate_hz.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"JUNK");
        buf.extend_from_slice(&(junk_payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(junk_payload);
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_len.to_le_bytes());
        for &s in samples {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        buf
    }

    #[test]
    fn parses_l16_mime_case_insensitively_without_hardcoding_24khz() {
        assert_eq!(
            parse_audio_mime_type("audio/l16; rate=24000; channels=1", 16_000).unwrap(),
            AudioMimeFormat::L16 {
                sample_rate_hz: 24_000,
                channels: 1
            }
        );
        assert_eq!(
            parse_audio_mime_type("AUDIO/L16; Channels=2; RATE=48000", 24_000).unwrap(),
            AudioMimeFormat::L16 {
                sample_rate_hz: 48_000,
                channels: 2
            }
        );
        assert_eq!(
            parse_audio_mime_type("audio/wav", 24_000).unwrap(),
            AudioMimeFormat::Wav
        );
    }

    #[test]
    fn parses_wav_with_extra_chunks_and_trailing_empty_text_stop_frame() {
        let wav = build_test_wav_16bit(22_050, 1, &[0, 16_384, -16_384, 32_767]);
        let decoded = parse_wav_pcm_f32(&wav).unwrap();
        assert_eq!(decoded.sample_rate_hz, 22_050);
        assert_eq!(decoded.channels, 1);
        assert_eq!(decoded.pcm_f32.len(), 4);
        assert!((decoded.pcm_f32[1] - 0.5).abs() < 1e-4);
        assert!((decoded.pcm_f32[2] + 0.5).abs() < 1e-4);

        let mut state = SegmentDecodeState::new("seg-1".into(), 24_000);
        let b64_l16 = base64::engine::general_purpose::STANDARD
            .encode([0x00u8, 0x40, 0x00, 0xC0]);
        let frame1 = json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "inlineData": {
                            "mimeType": "audio/l16; rate=16000; channels=1",
                            "data": b64_l16
                        }
                    }]
                }
            }]
        });
        let chunks1 = state.process_response_payload(&frame1, "secret").unwrap();
        assert_eq!(chunks1.len(), 1);
        assert_eq!(chunks1[0].sample_rate_hz, 16_000);
        assert!(!chunks1[0].is_segment_end);

        // Trailing empty text + STOP must succeed and emit segment-end marker.
        let frame2 = json!({
            "candidates": [{
                "content": { "parts": [{ "text": "" }] },
                "finishReason": "STOP"
            }]
        });
        let chunks2 = state.process_response_payload(&frame2, "secret").unwrap();
        assert_eq!(chunks2.len(), 1);
        assert!(chunks2[0].is_segment_end);
        assert!(state.finish_eof().unwrap().is_none());
    }

    #[test]
    fn retry_after_parsing_and_request_schema() {
        assert_eq!(parse_retry_after_ms(Some("4"), ""), Some(4_000));
        assert_eq!(parse_retry_after_ms(Some("1.5"), ""), Some(1_500));
        assert_eq!(
            parse_retry_after_ms(None, r#"{"error":{"details":[{"retryDelay":"2.5s"}]}}"#),
            Some(2_500)
        );

        let url = build_tts_stream_url(
            "https://generativelanguage.googleapis.com",
            "gemini-3.8-flash-lite-tts",
        )
        .unwrap();
        assert_eq!(
            url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.8-flash-lite-tts:streamGenerateContent?alt=sse"
        );
        assert!(!url.contains("key="));

        let body = build_tts_request_body("你好世界", "Kore");
        assert_eq!(body["contents"][0]["parts"][0]["text"], "你好世界");
        assert_eq!(body["generationConfig"]["responseModalities"], json!(["AUDIO"]));
        assert_eq!(body["generationConfig"]["temperature"], json!(0.2));
        assert!((DEFAULT_TTS_TEMPERATURE - 0.2).abs() < f32::EPSILON);
        let kore_seed = derive_tts_session_seed("Kore");
        assert!(kore_seed > 0);
        assert_eq!(body["generationConfig"]["seed"], json!(kore_seed));
        assert_eq!(
            body["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
            "Kore"
        );

        // Repeated builds and distinct segments for the same voice share an identical seed.
        let seg_a = build_tts_request_body("第一段正文", "Kore");
        let seg_b = build_tts_request_body("收尾总结句。", "Kore");
        assert_eq!(seg_a["generationConfig"]["seed"], seg_b["generationConfig"]["seed"]);
        assert_eq!(
            seg_a["generationConfig"]["temperature"],
            seg_b["generationConfig"]["temperature"]
        );
        assert_eq!(derive_tts_session_seed("Kore"), derive_tts_session_seed(" Kore "));
        assert_ne!(derive_tts_session_seed("Kore"), derive_tts_session_seed("Aoede"));

        // Explicit seed helper honors caller-provided seed.
        let custom = build_tts_request_body_with_seed("桥接句", "Aoede", 42_424);
        assert_eq!(custom["generationConfig"]["seed"], json!(42_424));
        assert_eq!(custom["generationConfig"]["temperature"], json!(0.2));
    }
}
