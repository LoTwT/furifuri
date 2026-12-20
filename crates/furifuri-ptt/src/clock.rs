//! Monotonic clock abstraction for deterministic state-machine testing and runtime timing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Monotonic clock returning elapsed time since an arbitrary epoch.
pub trait Clock: Send + Sync {
    fn now(&self) -> Duration;
}

/// Production monotonic clock backed by [`std::time::Instant`].
#[derive(Debug)]
pub struct SystemClock {
    epoch: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.epoch.elapsed()
    }
}

/// Controllable deterministic clock for unit tests and offline probes.
#[derive(Debug, Default)]
pub struct MockClock {
    nanos: AtomicU64,
}

impl MockClock {
    pub fn new() -> Self {
        Self {
            nanos: AtomicU64::new(0),
        }
    }

    pub fn at(initial: Duration) -> Self {
        Self {
            nanos: AtomicU64::new(duration_to_nanos(initial)),
        }
    }

    pub fn advance(&self, delta: Duration) -> Duration {
        let delta_ns = duration_to_nanos(delta);
        let prev = self.nanos.fetch_add(delta_ns, Ordering::AcqRel);
        Duration::from_nanos(prev.saturating_add(delta_ns))
    }

    pub fn set(&self, value: Duration) {
        self.nanos.store(duration_to_nanos(value), Ordering::Release);
    }
}

impl Clock for MockClock {
    fn now(&self) -> Duration {
        Duration::from_nanos(self.nanos.load(Ordering::Acquire))
    }
}

fn duration_to_nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}
