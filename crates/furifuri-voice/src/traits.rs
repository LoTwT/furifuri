//! Frozen async and sync traits for `furifuri-voice` providers, playback sinks,
//! tail summarization, system media probing, and deterministic clocks.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use furifuri_core::{MediaActivity, SpeechSegment};
use futures_util::future::BoxFuture;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::error::VoiceError;
use crate::types::{
    PlaybackCursor, SttSessionConfig, TailSummaryRequest, TranscriptEvent, TtsAudioChunk,
    TtsOutputRouting, TtsSessionConfig,
};

/// Object-safe streaming Speech-to-Text provider abstraction.
pub trait SttProvider: Send + Sync {
    /// Stable provider identifier (e.g. `"gemini-stt"`, `"mock-stt"`).
    fn provider_id(&self) -> &str;

    /// Opens a streaming STT session with immutable [`SttSessionConfig`] (including hotwords).
    fn open(
        &self,
        config: SttSessionConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn SttSession>, VoiceError>>;
}

/// Active streaming STT session accepting 16kHz mono i16 PCM frames and yielding transcript events.
pub trait SttSession: Send {
    /// Pushes a chunk of 16kHz mono signed 16-bit PCM audio into the STT stream.
    fn push_audio_16k<'a>(
        &'a mut self,
        pcm_i16: &'a [i16],
    ) -> BoxFuture<'a, Result<(), VoiceError>>;

    /// Signals end of user audio input so the provider finalizes pending speech.
    fn finish_input(&mut self) -> BoxFuture<'_, Result<(), VoiceError>>;

    /// Immediately aborts the STT session and closes underlying transport resources.
    fn cancel(&mut self) -> BoxFuture<'_, Result<(), VoiceError>>;

    /// Yields the next [`TranscriptEvent`], or `Ok(None)` once the session ends cleanly.
    ///
    /// # Cancel Safety
    ///
    /// Implementations MUST be driven by a background task + bounded/unbounded channel so
    /// dropping the returned future inside `tokio::select!` never drops buffered transcript
    /// events or tears down the underlying transport connection.
    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<TranscriptEvent>, VoiceError>>;
}

/// Object-safe streaming Text-to-Speech provider abstraction.
pub trait TtsProvider: Send + Sync {
    /// Stable provider identifier (e.g. `"gemini-tts"`, `"os-native-tts"`, `"mock-tts"`).
    fn provider_id(&self) -> &str;

    /// Declares whether this provider emits in-process PCM or speaks directly via OS audio.
    fn output_routing(&self) -> TtsOutputRouting;

    /// Opens a streaming TTS session consuming [`SpeechSegment`]s for a turn or block.
    fn open_session(
        &self,
        config: TtsSessionConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn TtsStreamSession>, VoiceError>>;
}

/// Active streaming TTS session consuming sanitized [`SpeechSegment`]s and emitting audio chunks.
pub trait TtsStreamSession: Send {
    /// Enqueues a sanitized [`SpeechSegment`] for synthesis.
    fn enqueue_segment(&mut self, segment: SpeechSegment) -> BoxFuture<'_, Result<(), VoiceError>>;

    /// Signals that no further segments will be enqueued for this session.
    fn flush(&mut self) -> BoxFuture<'_, Result<(), VoiceError>>;

    /// Immediately cancels in-flight synthesis and discards queued segments.
    fn cancel(&mut self) -> BoxFuture<'_, Result<(), VoiceError>>;

    /// Returns the active output routing mode of this session.
    fn output_routing(&self) -> TtsOutputRouting;

    /// Yields the next decoded [`TtsAudioChunk`], or `Ok(None)` when synthesis completes.
    ///
    /// # Cancel Safety
    ///
    /// Implementations MUST be driven by a background task + channel so dropping the returned
    /// future inside `tokio::select!` never drops decoded PCM chunks or terminates the
    /// underlying synthesis stream prematurely.
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<TtsAudioChunk>, VoiceError>>;
}

/// Backpressure-retry-friendly audio playback sink abstraction.
///
/// Decouples `furifuri-voice` from `furifuri-audio` so the voice crate stays free of OS audio
/// driver dependencies while supporting cancellation-aware ring-buffer writes and epoch clearing.
pub trait PlaybackSink: Send + Sync {
    /// Pushes decoded `f32` PCM samples tagged with `(segment_id, epoch)` into the playback buffer,
    /// yielding/retrying on backpressure until written or `cancel` fires.
    ///
    /// # Contract
    ///
    /// - When `samples` is empty, implementations MUST return `Ok(())` immediately without blocking.
    /// - When `epoch` is stale (superseded by [`Self::clear_playback`]) or `cancel` is triggered,
    ///   implementations MUST return `Err(VoiceError::Cancelled)`.
    #[allow(clippy::too_many_arguments)]
    fn push_segment_pcm<'a>(
        &'a self,
        segment_id: &'a str,
        epoch: u64,
        samples: &'a [f32],
        sample_rate_hz: u32,
        channels: u16,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), VoiceError>>;

    /// Immediately clears buffered playback audio (barge-in / stop) and returns the new epoch.
    fn clear_playback(&self) -> Result<u64, VoiceError>;

    /// Returns the latest playback cursor for caption tracking and barge-in offset estimation.
    fn playback_cursor(&self) -> PlaybackCursor;
}

/// Lightweight fast-model summarizer for Progressive `Tail Handoff`.
pub trait TailSummarizer: Send + Sync {
    /// Summarizes `request.remaining_text` into a short natural spoken continuation that
    /// does not repeat `request.already_spoken_text`.
    fn summarize_tail(
        &self,
        request: TailSummaryRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<String, VoiceError>>;
}

/// Probe reporting whether other system media (music/video) is currently playing.
pub trait MediaActivityProbe: Send + Sync {
    fn probe(&self) -> MediaActivity;
}

/// Default no-op media activity probe returning [`MediaActivity::Unknown`].
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopMediaActivityProbe;

impl MediaActivityProbe for NoopMediaActivityProbe {
    fn probe(&self) -> MediaActivity {
        MediaActivity::Unknown
    }
}

/// Controllable monotonic clock abstraction for deterministic timeouts and follow-up timers.
pub trait VoiceClock: Send + Sync {
    /// Returns current monotonic time in milliseconds.
    fn now_ms(&self) -> u64;

    /// Sleeps for `duration` or until `cancel` triggers.
    /// Returns `true` if the full duration elapsed, or `false` if cancelled first.
    fn sleep(&self, duration: Duration, cancel: CancellationToken) -> BoxFuture<'_, bool>;
}

/// Production [`VoiceClock`] backed by [`std::time::Instant`] and [`tokio::time::sleep`].
#[derive(Debug)]
pub struct SystemVoiceClock {
    origin: Instant,
}

impl Default for SystemVoiceClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemVoiceClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl VoiceClock for SystemVoiceClock {
    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    fn sleep(&self, duration: Duration, cancel: CancellationToken) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return false;
            }
            if duration.is_zero() {
                return true;
            }
            tokio::select! {
                _ = cancel.cancelled() => false,
                _ = tokio::time::sleep(duration) => true,
            }
        })
    }
}

struct MockClockState {
    now_ms: u64,
    waiters: Vec<(u64, oneshot::Sender<()>)>,
}

/// Deterministic controllable [`VoiceClock`] for unit tests (zero wall-clock sleeps).
pub struct MockVoiceClock {
    state: Mutex<MockClockState>,
}

impl Default for MockVoiceClock {
    fn default() -> Self {
        Self::new(0)
    }
}

impl MockVoiceClock {
    pub fn new(start_ms: u64) -> Self {
        Self {
            state: Mutex::new(MockClockState {
                now_ms: start_ms,
                waiters: Vec::new(),
            }),
        }
    }

    /// Advances virtual time by `delta_ms`, waking all sleepers whose deadlines are reached.
    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        let (now, due) = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.now_ms = guard.now_ms.saturating_add(delta_ms);
            let now = guard.now_ms;
            let mut due = Vec::new();
            let mut remaining = Vec::new();
            for (deadline, tx) in guard.waiters.drain(..) {
                if deadline <= now {
                    due.push(tx);
                } else {
                    remaining.push((deadline, tx));
                }
            }
            guard.waiters = remaining;
            (now, due)
        };
        for tx in due {
            let _ = tx.send(());
        }
        now
    }

    /// Monotonically moves virtual time forward to at least `target_ms`.
    pub fn set_ms(&self, target_ms: u64) -> u64 {
        let delta = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            target_ms.saturating_sub(guard.now_ms)
        };
        self.advance_ms(delta)
    }
}

impl VoiceClock for MockVoiceClock {
    fn now_ms(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .now_ms
    }

    fn sleep(&self, duration: Duration, cancel: CancellationToken) -> BoxFuture<'_, bool> {
        let rx_opt = {
            if cancel.is_cancelled() {
                None
            } else if duration.is_zero() {
                Some(None)
            } else {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                // Round non-zero sub-millisecond durations up to at least 1ms so virtual clock
                // sleepers never hang or spin at a zero-ms delta.
                let delta_ms = (duration.as_millis().min(u64::MAX as u128) as u64).max(1);
                let deadline = guard.now_ms.saturating_add(delta_ms);
                let (tx, rx) = oneshot::channel();
                guard.waiters.push((deadline, tx));
                Some(Some(rx))
            }
        };

        Box::pin(async move {
            let Some(maybe_rx) = rx_opt else {
                return false;
            };
            let Some(rx) = maybe_rx else {
                return !cancel.is_cancelled();
            };
            tokio::select! {
                _ = cancel.cancelled() => false,
                res = rx => res.is_ok(),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn mock_voice_clock_advances_deterministically_and_respects_cancellation() {
        let clock = Arc::new(MockVoiceClock::new(1_000));
        assert_eq!(clock.now_ms(), 1_000);

        let clock_a = Arc::clone(&clock);
        let cancel_a = CancellationToken::new();
        let handle_a = tokio::spawn(async move {
            clock_a
                .sleep(Duration::from_millis(600), cancel_a)
                .await
        });

        let clock_b = Arc::clone(&clock);
        let cancel_b = CancellationToken::new();
        let cancel_b_trigger = cancel_b.clone();
        let handle_b = tokio::spawn(async move {
            clock_b
                .sleep(Duration::from_millis(6_000), cancel_b)
                .await
        });

        // Yield once so both tasks register their deadlines.
        tokio::task::yield_now().await;

        // Cancel B before its deadline.
        cancel_b_trigger.cancel();
        assert!(!handle_b.await.unwrap());

        // Advance past A's 600ms deadline.
        assert_eq!(clock.advance_ms(600), 1_600);
        assert!(handle_a.await.unwrap());
        assert_eq!(clock.set_ms(2_000), 2_000);
        assert_eq!(clock.set_ms(1_500), 2_000);

        // Non-zero sub-millisecond duration rounds up to 1ms and wakes on advance_ms(1).
        let clock_sub = Arc::clone(&clock);
        let sub_handle = tokio::spawn(async move {
            clock_sub
                .sleep(Duration::from_micros(250), CancellationToken::new())
                .await
        });
        tokio::task::yield_now().await;
        assert!(!sub_handle.is_finished());
        assert_eq!(clock.advance_ms(1), 2_001);
        assert!(sub_handle.await.unwrap());
    }

    #[test]
    fn traits_are_object_safe_and_noop_media_probe_returns_unknown() {
        fn assert_dyn<T: ?Sized>() {}
        assert_dyn::<dyn SttProvider>();
        assert_dyn::<dyn SttSession>();
        assert_dyn::<dyn TtsProvider>();
        assert_dyn::<dyn TtsStreamSession>();
        assert_dyn::<dyn PlaybackSink>();
        assert_dyn::<dyn TailSummarizer>();
        assert_dyn::<dyn MediaActivityProbe>();
        assert_dyn::<dyn VoiceClock>();

        assert_eq!(NoopMediaActivityProbe.probe(), MediaActivity::Unknown);
        let _sys = SystemVoiceClock::new().now_ms();
    }
}
