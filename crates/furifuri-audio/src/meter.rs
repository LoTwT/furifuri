//! 20–30 Hz control-plane audio meter downsampler and Waker-based subscription bus.
//!
//! Ensures raw PCM never crosses the UI boundary while allowing NSH engine-thread
//! tasks to receive coalesced meter snapshots without busy-polling or touching
//! `!Send` JS callbacks from real-time audio threads.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use crate::types::{AudioMeterSnapshot, DEFAULT_METER_INTERVAL_MS};

/// Downsamples high-rate 10 ms (100 Hz) DSP frames into a 20–30 Hz UI cadence.
#[derive(Debug, Clone)]
pub struct MeterDownsampler {
    min_interval: Duration,
    last_emit: Option<Instant>,
    peak_in_rms: f32,
    peak_out_rms: f32,
    vad_seen: bool,
    last_capturing: bool,
    last_playing: bool,
}

impl MeterDownsampler {
    /// Creates a downsampler enforcing `interval_ms` (clamped to `[33ms, 50ms]` -> 20–30 Hz).
    pub fn new(interval_ms: u64) -> Self {
        let clamped_ms = interval_ms.clamp(33, 50);
        Self {
            min_interval: Duration::from_millis(clamped_ms),
            last_emit: None,
            peak_in_rms: 0.0,
            peak_out_rms: 0.0,
            vad_seen: false,
            last_capturing: false,
            last_playing: false,
        }
    }

    pub fn interval(&self) -> Duration {
        self.min_interval
    }

    /// Feeds one frame observation at timestamp `now`.
    /// Returns `Some(snapshot)` when the 20–30 Hz emit window elapses OR when
    /// `capturing` / `playing` transitions immediately.
    pub fn push(&mut self, now: Instant, sample: AudioMeterSnapshot) -> Option<AudioMeterSnapshot> {
        self.peak_in_rms = self.peak_in_rms.max(sample.in_rms);
        self.peak_out_rms = self.peak_out_rms.max(sample.out_rms);
        self.vad_seen |= sample.vad_active;

        let state_changed =
            sample.capturing != self.last_capturing || sample.playing != self.last_playing;
        let window_elapsed = self
            .last_emit
            .is_none_or(|prev| now.saturating_duration_since(prev) >= self.min_interval);

        if state_changed || window_elapsed {
            let emitted = AudioMeterSnapshot {
                in_rms: if sample.capturing {
                    self.peak_in_rms.clamp(0.0, 1.0)
                } else {
                    0.0
                },
                out_rms: if sample.playing {
                    self.peak_out_rms.clamp(0.0, 1.0)
                } else {
                    0.0
                },
                vad_active: sample.capturing && self.vad_seen,
                capturing: sample.capturing,
                playing: sample.playing,
            };
            self.last_emit = Some(now);
            self.peak_in_rms = 0.0;
            self.peak_out_rms = 0.0;
            self.vad_seen = false;
            self.last_capturing = sample.capturing;
            self.last_playing = sample.playing;
            Some(emitted)
        } else {
            None
        }
    }
}

impl Default for MeterDownsampler {
    fn default() -> Self {
        Self::new(DEFAULT_METER_INTERVAL_MS)
    }
}

struct SubscriberSlot {
    id: u64,
    waker: Option<Waker>,
}

struct MeterBusInner {
    version: u64,
    latest: AudioMeterSnapshot,
    next_id: u64,
    closed: bool,
    subscribers: Vec<SubscriberSlot>,
}

/// Coalescing broadcast bus delivering latest [`AudioMeterSnapshot`] updates via `Waker`.
#[derive(Clone)]
pub struct MeterBus {
    inner: Arc<Mutex<MeterBusInner>>,
}

impl Default for MeterBus {
    fn default() -> Self {
        Self::new()
    }
}

impl MeterBus {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MeterBusInner {
                version: 0,
                latest: AudioMeterSnapshot::default(),
                next_id: 1,
                closed: false,
                subscribers: Vec::new(),
            })),
        }
    }

    /// Reads the latest snapshot without subscribing.
    pub fn latest(&self) -> AudioMeterSnapshot {
        self.inner
            .lock()
            .map(|guard| guard.latest)
            .unwrap_or_default()
    }

    /// Publishes a new snapshot and wakes all waiting async subscribers.
    pub fn publish(&self, snapshot: AudioMeterSnapshot) {
        let wakers: Vec<Waker> = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            guard.latest = snapshot;
            guard.version = guard.version.wrapping_add(1);
            guard
                .subscribers
                .iter_mut()
                .filter_map(|slot| slot.waker.take())
                .collect()
        };
        for waker in wakers {
            waker.wake();
        }
    }

    /// Marks the bus closed and wakes all waiting subscribers so they exit cleanly.
    pub fn close(&self) {
        let wakers: Vec<Waker> = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            guard.closed = true;
            guard
                .subscribers
                .iter_mut()
                .filter_map(|slot| slot.waker.take())
                .collect()
        };
        for waker in wakers {
            waker.wake();
        }
    }

    /// Creates a new async subscriber handle starting at the current snapshot version.
    pub fn subscribe(&self) -> MeterSubscription {
        let (id, seen_version) = {
            let mut guard = self.inner.lock().expect("meter bus lock");
            let id = guard.next_id;
            guard.next_id = guard.next_id.wrapping_add(1);
            guard.subscribers.push(SubscriberSlot { id, waker: None });
            (id, guard.version)
        };
        MeterSubscription {
            bus: self.clone(),
            id,
            seen_version,
        }
    }
}

/// Async subscriber that yields coalesced [`AudioMeterSnapshot`] updates on any executor.
pub struct MeterSubscription {
    bus: MeterBus,
    id: u64,
    seen_version: u64,
}

impl MeterSubscription {
    /// Returns the latest snapshot immediately.
    pub fn current(&self) -> AudioMeterSnapshot {
        self.bus.latest()
    }

    /// Waits asynchronously until a newer snapshot is published, or `None` when closed.
    pub fn recv(&mut self) -> NextMeterFuture<'_> {
        NextMeterFuture { sub: self }
    }
}

impl Drop for MeterSubscription {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.bus.inner.lock() {
            guard.subscribers.retain(|slot| slot.id != self.id);
        }
    }
}

/// Future returned by [`MeterSubscription::recv`].
pub struct NextMeterFuture<'a> {
    sub: &'a mut MeterSubscription,
}

impl Future for NextMeterFuture<'_> {
    type Output = Option<AudioMeterSnapshot>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Ok(mut guard) = self.sub.bus.inner.lock() else {
            return Poll::Ready(None);
        };
        if guard.version != self.sub.seen_version {
            let snap = guard.latest;
            let version = guard.version;
            drop(guard);
            self.sub.seen_version = version;
            return Poll::Ready(Some(snap));
        }
        if guard.closed {
            return Poll::Ready(None);
        }
        if let Some(slot) = guard.subscribers.iter_mut().find(|s| s.id == self.sub.id) {
            slot.waker = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}
