//! Deterministic, scriptable mock implementations of [`SttProvider`], [`TtsProvider`],
//! and [`PlaybackSink`] for offline testing and downstream voice orchestration (`PR5a`–`PR5c`).

use std::collections::{HashMap, VecDeque};
use std::f32::consts::TAU;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use furifuri_core::SpeechSegment;
use futures_util::future::BoxFuture;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::error::VoiceError;
use crate::traits::{PlaybackSink, SttProvider, SttSession, TtsProvider, TtsStreamSession};
use crate::types::{
    DEFAULT_TTS_SAMPLE_RATE_HZ, HotwordSet, PlaybackCursor, SttSessionConfig, TranscriptEvent,
    TtsAudioChunk, TtsOutputRouting, TtsSessionConfig,
};

// ============================================================================
// MockSttProvider
// ============================================================================

/// Scripted action executed by a [`MockSttProvider`] session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockSttStep {
    /// Emit a [`TranscriptEvent`] to `next_event()`.
    Event(TranscriptEvent),
    /// Pause before continuing the script (interruptible by `cancel()`).
    Delay(Duration),
    /// Wait until the caller invokes `finish_input()` before executing subsequent steps.
    WaitForFinish,
    /// Fail the session with the given [`VoiceError`].
    Error(VoiceError),
}

struct MockSttState {
    default_steps: Vec<MockSttStep>,
    queued_scripts: VecDeque<Vec<MockSttStep>>,
    open_errors: VecDeque<VoiceError>,
    recorded_configs: Vec<SttSessionConfig>,
}

/// Deterministic, scriptable [`SttProvider`] recording hotwords, configs, and pushed PCM counts.
#[derive(Clone)]
pub struct MockSttProvider {
    state: Arc<Mutex<MockSttState>>,
    open_count: Arc<AtomicUsize>,
    total_pushed_samples: Arc<AtomicUsize>,
    finish_count: Arc<AtomicUsize>,
    cancel_count: Arc<AtomicUsize>,
}

impl Default for MockSttProvider {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl MockSttProvider {
    /// Creates a mock STT provider whose sessions replay `default_steps`.
    pub fn new(default_steps: Vec<MockSttStep>) -> Self {
        Self {
            state: Arc::new(Mutex::new(MockSttState {
                default_steps,
                queued_scripts: VecDeque::new(),
                open_errors: VecDeque::new(),
                recorded_configs: Vec::new(),
            })),
            open_count: Arc::new(AtomicUsize::new(0)),
            total_pushed_samples: Arc::new(AtomicUsize::new(0)),
            finish_count: Arc::new(AtomicUsize::new(0)),
            cancel_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Queues distinct per-session scripts consumed in FIFO order by subsequent `open()` calls.
    pub fn with_session_scripts(self, scripts: Vec<Vec<MockSttStep>>) -> Self {
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.queued_scripts.extend(scripts);
        }
        self
    }

    /// Queues an error to be returned immediately by the next `open()` call.
    pub fn with_open_error(self, err: VoiceError) -> Self {
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.open_errors.push_back(err);
        }
        self
    }

    pub fn open_count(&self) -> usize {
        self.open_count.load(Ordering::Acquire)
    }

    pub fn total_pushed_samples(&self) -> usize {
        self.total_pushed_samples.load(Ordering::Acquire)
    }

    pub fn finish_count(&self) -> usize {
        self.finish_count.load(Ordering::Acquire)
    }

    pub fn cancel_count(&self) -> usize {
        self.cancel_count.load(Ordering::Acquire)
    }

    pub fn recorded_configs(&self) -> Vec<SttSessionConfig> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recorded_configs
            .clone()
    }

    pub fn recorded_hotwords(&self) -> Vec<HotwordSet> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recorded_configs
            .iter()
            .map(|c| c.hotwords.clone())
            .collect()
    }
}

impl SttProvider for MockSttProvider {
    fn provider_id(&self) -> &str {
        "mock-stt"
    }

    fn open(
        &self,
        config: SttSessionConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn SttSession>, VoiceError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            self.open_count.fetch_add(1, Ordering::AcqRel);

            let (steps, open_err) = {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                guard.recorded_configs.push(config);
                let err = guard.open_errors.pop_front();
                let steps = guard
                    .queued_scripts
                    .pop_front()
                    .unwrap_or_else(|| guard.default_steps.clone());
                (steps, err)
            };

            if let Some(err) = open_err {
                return Err(err);
            }

            let session_cancel = cancel.child_token();
            let finish_notify = Arc::new(Notify::new());
            let finish_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (event_tx, event_rx) = mpsc::channel(64);

            let bg_cancel = session_cancel.clone();
            let bg_finish_notify = Arc::clone(&finish_notify);
            let bg_finish_flag = Arc::clone(&finish_flag);
            tokio::spawn(async move {
                for step in steps {
                    if bg_cancel.is_cancelled() {
                        break;
                    }
                    match step {
                        MockSttStep::Event(ev) => {
                            let send_ok = tokio::select! {
                                biased;
                                _ = bg_cancel.cancelled() => false,
                                res = event_tx.send(Ok(ev)) => res.is_ok(),
                            };
                            if !send_ok {
                                break;
                            }
                        }
                        MockSttStep::Delay(dur) => {
                            let completed = tokio::select! {
                                biased;
                                _ = bg_cancel.cancelled() => false,
                                _ = tokio::time::sleep(dur) => true,
                            };
                            if !completed {
                                break;
                            }
                        }
                        MockSttStep::WaitForFinish => {
                            if !bg_finish_flag.load(Ordering::Acquire) {
                                let notified = bg_finish_notify.notified();
                                if !bg_finish_flag.load(Ordering::Acquire) {
                                    let ok = tokio::select! {
                                        biased;
                                        _ = bg_cancel.cancelled() => false,
                                        _ = notified => true,
                                    };
                                    if !ok {
                                        break;
                                    }
                                }
                            }
                        }
                        MockSttStep::Error(err) => {
                            tokio::select! {
                                biased;
                                _ = bg_cancel.cancelled() => (),
                                _ = event_tx.send(Err(err)) => (),
                            }
                            break;
                        }
                    }
                }
            });

            Ok(Box::new(MockSttSession {
                event_rx,
                cancel: session_cancel,
                finish_notify,
                finish_flag,
                total_pushed_samples: Arc::clone(&self.total_pushed_samples),
                finish_count: Arc::clone(&self.finish_count),
                cancel_count: Arc::clone(&self.cancel_count),
                closed: false,
            }) as Box<dyn SttSession>)
        })
    }
}

struct MockSttSession {
    event_rx: mpsc::Receiver<Result<TranscriptEvent, VoiceError>>,
    cancel: CancellationToken,
    finish_notify: Arc<Notify>,
    finish_flag: Arc<std::sync::atomic::AtomicBool>,
    total_pushed_samples: Arc<AtomicUsize>,
    finish_count: Arc<AtomicUsize>,
    cancel_count: Arc<AtomicUsize>,
    closed: bool,
}

impl Drop for MockSttSession {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl SttSession for MockSttSession {
    fn push_audio_16k<'a>(
        &'a mut self,
        pcm_i16: &'a [i16],
    ) -> BoxFuture<'a, Result<(), VoiceError>> {
        Box::pin(async move {
            if self.cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            self.total_pushed_samples
                .fetch_add(pcm_i16.len(), Ordering::AcqRel);
            Ok(())
        })
    }

    fn finish_input(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            if self.cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            if !self.finish_flag.swap(true, Ordering::AcqRel) {
                self.finish_count.fetch_add(1, Ordering::AcqRel);
                self.finish_notify.notify_waiters();
            }
            Ok(())
        })
    }

    fn cancel(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            self.closed = true;
            self.cancel_count.fetch_add(1, Ordering::AcqRel);
            self.cancel.cancel();
            Ok(())
        })
    }

    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<TranscriptEvent>, VoiceError>> {
        Box::pin(async move {
            if self.closed {
                return Ok(None);
            }
            match self.event_rx.recv().await {
                Some(Ok(ev)) => Ok(Some(ev)),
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

// ============================================================================
// MockTtsProvider
// ============================================================================

struct MockTtsState {
    output_routing: TtsOutputRouting,
    sample_rate_hz: u32,
    samples_per_segment: usize,
    chunks_per_segment: usize,
    frequency_hz: f32,
    segment_delay: Duration,
    segment_failures: HashMap<usize, VoiceError>,
    open_errors: VecDeque<VoiceError>,
    enqueued_segments: Vec<SpeechSegment>,
}

/// Deterministic, scriptable [`TtsProvider`] synthesizing sine-wave PCM chunks with
/// configurable [`TtsOutputRouting`], delays, and per-segment failure / 429 injection.
#[derive(Clone)]
pub struct MockTtsProvider {
    state: Arc<Mutex<MockTtsState>>,
    open_count: Arc<AtomicUsize>,
    cancel_count: Arc<AtomicUsize>,
}

impl Default for MockTtsProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl MockTtsProvider {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockTtsState {
                output_routing: TtsOutputRouting::InProcessPcm,
                sample_rate_hz: DEFAULT_TTS_SAMPLE_RATE_HZ,
                samples_per_segment: 4_800, // 200ms @ 24kHz
                chunks_per_segment: 2,
                frequency_hz: 440.0,
                segment_delay: Duration::ZERO,
                segment_failures: HashMap::new(),
                open_errors: VecDeque::new(),
                enqueued_segments: Vec::new(),
            })),
            open_count: Arc::new(AtomicUsize::new(0)),
            cancel_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn with_output_routing(self, routing: TtsOutputRouting) -> Self {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .output_routing = routing;
        self
    }

    pub fn with_sample_rate_hz(self, sample_rate_hz: u32) -> Self {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sample_rate_hz = sample_rate_hz.max(1);
        self
    }

    pub fn with_samples_per_segment(self, samples_per_segment: usize) -> Self {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .samples_per_segment = samples_per_segment.max(1);
        self
    }

    pub fn with_chunks_per_segment(self, chunks_per_segment: usize) -> Self {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chunks_per_segment = chunks_per_segment.max(1);
        self
    }

    pub fn with_frequency_hz(self, frequency_hz: f32) -> Self {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .frequency_hz = frequency_hz;
        self
    }

    pub fn with_segment_delay(self, delay: Duration) -> Self {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .segment_delay = delay;
        self
    }

    /// Injects a [`VoiceError`] when synthesizing the 0-based `segment_index` of a session
    /// (e.g. `0` for first-segment failure or `1` for mid-stream 429 injection).
    pub fn with_failure_at_segment(self, segment_index: usize, err: VoiceError) -> Self {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .segment_failures
            .insert(segment_index, err);
        self
    }

    /// Queues an error to be returned immediately by the next `open_session()` call.
    pub fn with_open_error(self, err: VoiceError) -> Self {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open_errors
            .push_back(err);
        self
    }

    pub fn open_count(&self) -> usize {
        self.open_count.load(Ordering::Acquire)
    }

    pub fn cancel_count(&self) -> usize {
        self.cancel_count.load(Ordering::Acquire)
    }

    pub fn enqueued_segments(&self) -> Vec<SpeechSegment> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .enqueued_segments
            .clone()
    }
}

/// Generates a deterministic mono sine wave (`f32`, amplitude 0.25).
pub fn generate_sine_pcm(sample_rate_hz: u32, frequency_hz: f32, sample_count: usize) -> Vec<f32> {
    let sr = sample_rate_hz.max(1) as f32;
    let mut out = Vec::with_capacity(sample_count);
    for i in 0..sample_count {
        let t = (i as f32) / sr;
        out.push(0.25 * (TAU * frequency_hz * t).sin());
    }
    out
}

enum MockTtsCmd {
    Enqueue(SpeechSegment),
    Flush,
}

impl TtsProvider for MockTtsProvider {
    fn provider_id(&self) -> &str {
        "mock-tts"
    }

    fn output_routing(&self) -> TtsOutputRouting {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .output_routing
    }

    fn open_session(
        &self,
        _config: TtsSessionConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn TtsStreamSession>, VoiceError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            self.open_count.fetch_add(1, Ordering::AcqRel);

            let (
                routing,
                sample_rate_hz,
                samples_per_segment,
                chunks_per_segment,
                frequency_hz,
                segment_delay,
                segment_failures,
                open_err,
            ) = {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                let open_err = guard.open_errors.pop_front();
                (
                    guard.output_routing,
                    guard.sample_rate_hz,
                    guard.samples_per_segment,
                    guard.chunks_per_segment,
                    guard.frequency_hz,
                    guard.segment_delay,
                    guard.segment_failures.clone(),
                    open_err,
                )
            };

            if let Some(err) = open_err {
                return Err(err);
            }

            let session_cancel = cancel.child_token();
            let (cmd_tx, mut cmd_rx) = mpsc::channel::<MockTtsCmd>(64);
            let (out_tx, out_rx) = mpsc::channel::<Result<TtsAudioChunk, VoiceError>>(32);

            let bg_cancel = session_cancel.clone();
            let state_ref = Arc::clone(&self.state);
            tokio::spawn(async move {
                let mut seg_idx: usize = 0;
                loop {
                    let next_cmd = tokio::select! {
                        biased;
                        _ = bg_cancel.cancelled() => break,
                        cmd = cmd_rx.recv() => cmd,
                    };
                    let Some(cmd) = next_cmd else {
                        break;
                    };
                    match cmd {
                        MockTtsCmd::Flush => break,
                        MockTtsCmd::Enqueue(segment) => {
                            {
                                let mut guard =
                                    state_ref.lock().unwrap_or_else(|p| p.into_inner());
                                guard.enqueued_segments.push(segment.clone());
                            }
                            let current_idx = seg_idx;
                            seg_idx += 1;

                            if !segment_delay.is_zero() {
                                let ok = tokio::select! {
                                    biased;
                                    _ = bg_cancel.cancelled() => false,
                                    _ = tokio::time::sleep(segment_delay) => true,
                                };
                                if !ok {
                                    break;
                                }
                            }

                            if let Some(err) = segment_failures.get(&current_idx) {
                                tokio::select! {
                                    biased;
                                    _ = bg_cancel.cancelled() => (),
                                    _ = out_tx.send(Err(err.clone())) => (),
                                }
                                break;
                            }

                            let pcm = generate_sine_pcm(
                                sample_rate_hz,
                                frequency_hz,
                                samples_per_segment,
                            );
                            let chunk_size = pcm.len().div_ceil(chunks_per_segment).max(1);
                            let total_chunks = pcm.len().div_ceil(chunk_size);

                            for (idx, slice) in pcm.chunks(chunk_size).enumerate() {
                                let chunk = TtsAudioChunk {
                                    segment_id: segment.segment_id.clone(),
                                    pcm_f32: slice.to_vec(),
                                    sample_rate_hz,
                                    channels: 1,
                                    is_segment_end: idx + 1 == total_chunks,
                                };
                                let ok = tokio::select! {
                                    biased;
                                    _ = bg_cancel.cancelled() => false,
                                    res = out_tx.send(Ok(chunk)) => res.is_ok(),
                                };
                                if !ok {
                                    return;
                                }
                            }
                        }
                    }
                }
            });

            Ok(Box::new(MockTtsSession {
                cmd_tx: Some(cmd_tx),
                out_rx,
                routing,
                cancel: session_cancel,
                cancel_count: Arc::clone(&self.cancel_count),
                closed: false,
            }) as Box<dyn TtsStreamSession>)
        })
    }
}

struct MockTtsSession {
    cmd_tx: Option<mpsc::Sender<MockTtsCmd>>,
    out_rx: mpsc::Receiver<Result<TtsAudioChunk, VoiceError>>,
    routing: TtsOutputRouting,
    cancel: CancellationToken,
    cancel_count: Arc<AtomicUsize>,
    closed: bool,
}

impl Drop for MockTtsSession {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl TtsStreamSession for MockTtsSession {
    fn enqueue_segment(&mut self, segment: SpeechSegment) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            if self.cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            let Some(tx) = self.cmd_tx.as_ref() else {
                return Err(VoiceError::Cancelled);
            };
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => Err(VoiceError::Cancelled),
                res = tx.send(MockTtsCmd::Enqueue(segment)) => {
                    res.map_err(|_| VoiceError::Internal("mock TTS session closed".into()))
                }
            }
        })
    }

    fn flush(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            if self.cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            if let Some(tx) = self.cmd_tx.take() {
                let _ = tx.send(MockTtsCmd::Flush).await;
            }
            Ok(())
        })
    }

    fn cancel(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
        Box::pin(async move {
            self.closed = true;
            self.cmd_tx = None;
            self.cancel_count.fetch_add(1, Ordering::AcqRel);
            self.cancel.cancel();
            Ok(())
        })
    }

    fn output_routing(&self) -> TtsOutputRouting {
        self.routing
    }

    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<TtsAudioChunk>, VoiceError>> {
        Box::pin(async move {
            if self.closed {
                return Ok(None);
            }
            match self.out_rx.recv().await {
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

// ============================================================================
// MockPlaybackSink
// ============================================================================

/// Recorded PCM write accepted by [`MockPlaybackSink`].
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedPcmWrite {
    pub segment_id: String,
    pub epoch: u64,
    pub sample_count: usize,
    pub sample_rate_hz: u32,
    pub channels: u16,
}

struct MockPlaybackState {
    writes: Vec<RecordedPcmWrite>,
    cursor: PlaybackCursor,
    push_delay: Duration,
}

/// Deterministic [`PlaybackSink`] for offline voice orchestration and barge-in tests.
#[derive(Clone)]
pub struct MockPlaybackSink {
    epoch: Arc<AtomicU64>,
    state: Arc<Mutex<MockPlaybackState>>,
}

impl Default for MockPlaybackSink {
    fn default() -> Self {
        Self::new()
    }
}

impl MockPlaybackSink {
    pub fn new() -> Self {
        Self {
            epoch: Arc::new(AtomicU64::new(0)),
            state: Arc::new(Mutex::new(MockPlaybackState {
                writes: Vec::new(),
                cursor: PlaybackCursor::default(),
                push_delay: Duration::ZERO,
            })),
        }
    }

    pub fn with_push_delay(self, delay: Duration) -> Self {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_delay = delay;
        self
    }

    pub fn recorded_writes(&self) -> Vec<RecordedPcmWrite> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .writes
            .clone()
    }

    pub fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
}

impl PlaybackSink for MockPlaybackSink {
    fn push_segment_pcm<'a>(
        &'a self,
        segment_id: &'a str,
        epoch: u64,
        samples: &'a [f32],
        sample_rate_hz: u32,
        channels: u16,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), VoiceError>> {
        Box::pin(async move {
            if samples.is_empty() {
                return Ok(());
            }
            if cancel.is_cancelled() || self.epoch.load(Ordering::Acquire) != epoch {
                return Err(VoiceError::Cancelled);
            }

            let delay = self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push_delay;
            if !delay.is_zero() {
                let completed = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => false,
                    _ = tokio::time::sleep(delay) => true,
                };
                if !completed || self.epoch.load(Ordering::Acquire) != epoch {
                    return Err(VoiceError::Cancelled);
                }
            }

            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if cancel.is_cancelled() || self.epoch.load(Ordering::Acquire) != epoch {
                return Err(VoiceError::Cancelled);
            }

            let denom = u64::from(sample_rate_hz.max(1)) * u64::from(channels.max(1));
            let delta_ms = (samples.len() as u64).saturating_mul(1_000) / denom;
            if guard.cursor.segment_id.as_deref() != Some(segment_id) {
                guard.cursor.segment_id = Some(segment_id.to_owned());
                guard.cursor.played_ms = delta_ms;
            } else {
                guard.cursor.played_ms = guard.cursor.played_ms.saturating_add(delta_ms);
            }
            guard.cursor.epoch = epoch;
            guard.cursor.is_playing = true;
            guard.writes.push(RecordedPcmWrite {
                segment_id: segment_id.to_owned(),
                epoch,
                sample_count: samples.len(),
                sample_rate_hz,
                channels,
            });
            Ok(())
        })
    }

    fn clear_playback(&self) -> Result<u64, VoiceError> {
        let next = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.cursor = PlaybackCursor {
            segment_id: None,
            epoch: next,
            played_ms: 0,
            is_playing: false,
        };
        Ok(next)
    }

    fn playback_cursor(&self) -> PlaybackCursor {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cursor
            .clone()
    }
}
