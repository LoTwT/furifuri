//! Lock-free, real-time-safe SPSC ring buffer with sub-millisecond atomic clear.
//!
//! Designed for audio callback threads:
//! - Zero heap allocations after construction.
//! - Wait-free `pop_slice` / `push_slice` using monotonic `u64` cursors.
//! - Instant `clear()` advances an atomic discard watermark so the audio callback
//!   immediately stops playing stale samples without blocking or locking.

use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

struct RingStorage {
    buffer: UnsafeCell<Box<[f32]>>,
    mask: usize,
    capacity: usize,
    /// Monotonic count of samples written by the producer.
    write_pos: AtomicU64,
    /// Monotonic count of samples consumed (read or skipped) by the consumer.
    read_pos: AtomicU64,
    /// Monotonic watermark set by `clear()`; samples at indices `< discard_before`
    /// are immediately skipped by the consumer and treated as cleared.
    discard_before: AtomicU64,
}

// SAFETY: `RingStorage` enforces strict SPSC ownership:
// - Producer only writes slots in `[write_pos, read_pos + capacity)`.
// - Consumer only reads slots in `[max(read_pos, discard_before), write_pos)`.
// The two index intervals are disjoint modulo `capacity`, synchronized via
// Release/Acquire orderings on `write_pos`, `read_pos`, and `discard_before`.
unsafe impl Sync for RingStorage {}
unsafe impl Send for RingStorage {}

impl RingStorage {
    fn new(min_capacity: usize) -> Self {
        let capacity = min_capacity.max(2).next_power_of_two();
        Self {
            buffer: UnsafeCell::new(vec![0.0; capacity].into_boxed_slice()),
            mask: capacity - 1,
            capacity,
            write_pos: AtomicU64::new(0),
            read_pos: AtomicU64::new(0),
            discard_before: AtomicU64::new(0),
        }
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    fn occupied_len(&self) -> usize {
        let d = self.discard_before.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire).max(d);
        let w = self.write_pos.load(Ordering::Acquire);
        w.saturating_sub(r) as usize
    }

    /// Immediately discards all currently queued samples without blocking.
    /// Returns the number of queued samples discarded.
    #[inline]
    fn clear(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let prev_d = self.discard_before.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire).max(prev_d);
        let discarded = w.saturating_sub(r) as usize;
        // Advance discard watermark monotonically so a concurrent reader skips
        // everything written up to `w` on its very next read.
        self.discard_before.fetch_max(w, Ordering::Release);
        discarded
    }
}

/// Producer endpoint of a lock-free SPSC `f32` audio ring buffer.
pub struct RingProducer {
    storage: Arc<RingStorage>,
}

/// Consumer endpoint of a lock-free SPSC `f32` audio ring buffer.
pub struct RingConsumer {
    storage: Arc<RingStorage>,
}

/// Thread-safe handle for instant `clear()` and occupancy inspection from any control thread.
#[derive(Clone)]
pub struct RingControl {
    storage: Arc<RingStorage>,
}

/// Creates a lock-free SPSC ring buffer with capacity rounded up to a power of two.
pub fn spsc_ring(min_capacity: usize) -> (RingProducer, RingConsumer, RingControl) {
    let storage = Arc::new(RingStorage::new(min_capacity));
    (
        RingProducer {
            storage: Arc::clone(&storage),
        },
        RingConsumer {
            storage: Arc::clone(&storage),
        },
        RingControl { storage },
    )
}

impl RingProducer {
    /// Total sample capacity of the ring buffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.storage.capacity()
    }

    /// Number of currently unconsumed, non-discarded samples.
    #[inline]
    pub fn occupied_len(&self) -> usize {
        self.storage.occupied_len()
    }

    /// Number of samples that can be written right now without overwriting unread slots.
    #[inline]
    pub fn free_len(&self) -> usize {
        let w = self.storage.write_pos.load(Ordering::Relaxed);
        let r = self.storage.read_pos.load(Ordering::Acquire);
        self.storage
            .capacity
            .saturating_sub(w.saturating_sub(r) as usize)
    }

    /// Writes as many samples from `src` as fit without blocking or allocating.
    /// Returns the number of samples written.
    #[inline]
    pub fn push_slice(&mut self, src: &[f32]) -> usize {
        if src.is_empty() {
            return 0;
        }
        let w = self.storage.write_pos.load(Ordering::Relaxed);
        let r = self.storage.read_pos.load(Ordering::Acquire);
        let free = self
            .storage
            .capacity
            .saturating_sub(w.saturating_sub(r) as usize);
        let to_write = src.len().min(free);
        if to_write == 0 {
            return 0;
        }

        let mask = self.storage.mask;
        let cap = self.storage.capacity;
        let start = (w as usize) & mask;
        let first = to_write.min(cap - start);
        let second = to_write - first;

        // SAFETY: Exclusive SPSC producer ownership over `[w, w + to_write)`.
        unsafe {
            let buf = &mut *self.storage.buffer.get();
            buf[start..start + first].copy_from_slice(&src[..first]);
            if second > 0 {
                buf[..second].copy_from_slice(&src[first..to_write]);
            }
        }

        self.storage
            .write_pos
            .store(w + to_write as u64, Ordering::Release);
        to_write
    }

    /// Returns the monotonic count of samples written by the producer.
    #[inline]
    pub fn write_cursor(&self) -> u64 {
        self.storage.write_pos.load(Ordering::Acquire)
    }

    /// Immediately discards all queued samples.
    #[inline]
    pub fn clear(&self) -> usize {
        self.storage.clear()
    }
}

impl RingConsumer {
    /// Number of currently available samples after applying any pending `clear()`.
    #[inline]
    pub fn occupied_len(&self) -> usize {
        self.storage.occupied_len()
    }

    /// Wait-free, zero-allocation read into `dst`.
    /// Returns the number of samples popped (caller should zero-fill `dst[popped..]`).
    #[inline]
    pub fn pop_slice(&mut self, dst: &mut [f32]) -> usize {
        let r = self.storage.read_pos.load(Ordering::Relaxed);
        let d = self.storage.discard_before.load(Ordering::Acquire);
        let w = self.storage.write_pos.load(Ordering::Acquire);

        let effective_r = r.max(d).min(w);
        let avail = w.saturating_sub(effective_r) as usize;
        let to_read = dst.len().min(avail);

        if to_read > 0 {
            let mask = self.storage.mask;
            let cap = self.storage.capacity;
            let start = (effective_r as usize) & mask;
            let first = to_read.min(cap - start);
            let second = to_read - first;

            // SAFETY: Producer has published `[effective_r, w)` via Release on `write_pos`
            // and will not overwrite any slot `< read_pos + capacity`.
            unsafe {
                let buf = &*self.storage.buffer.get();
                dst[..first].copy_from_slice(&buf[start..start + first]);
                if second > 0 {
                    dst[first..to_read].copy_from_slice(&buf[..second]);
                }
            }
        }

        let new_r = effective_r + to_read as u64;
        if new_r != r {
            self.storage.read_pos.store(new_r, Ordering::Release);
        }
        to_read
    }

    /// Pops samples into `dst` and fills any remaining tail with `0.0` silence.
    /// Returns the number of non-silence samples read from the buffer.
    #[inline]
    pub fn pop_or_silence(&mut self, dst: &mut [f32]) -> usize {
        let n = self.pop_slice(dst);
        if n < dst.len() {
            dst[n..].fill(0.0);
        }
        n
    }
}

impl RingControl {
    /// Immediately discards all currently queued samples in O(1) without locking.
    #[inline]
    pub fn clear(&self) -> usize {
        self.storage.clear()
    }

    /// Returns the number of queued, non-discarded samples.
    #[inline]
    pub fn occupied_len(&self) -> usize {
        self.storage.occupied_len()
    }

    /// Returns `true` when no non-discarded samples remain queued.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.occupied_len() == 0
    }

    /// Monotonic count of samples written by the producer.
    #[inline]
    pub fn write_cursor(&self) -> u64 {
        self.storage.write_pos.load(Ordering::Acquire)
    }

    /// Monotonic consumer-side effective read cursor (`max(read_pos, discard_before)`).
    ///
    /// Advances strictly as the audio output callback consumes samples or when
    /// `clear()` discards queued audio, never ahead of actual playback.
    #[inline]
    pub fn effective_read_cursor(&self) -> u64 {
        let d = self.storage.discard_before.load(Ordering::Acquire);
        let r = self.storage.read_pos.load(Ordering::Acquire);
        r.max(d)
    }
}
