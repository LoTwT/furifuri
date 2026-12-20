//! Physical key-state probing abstraction used by the 50ms stuck-mic watchdog.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::binding::PttBinding;

/// Probes the current physical hardware state of the bound PTT key/combination.
pub trait KeyStateProbe: Send + Sync {
    /// Returns:
    /// - `Some(true)` if the configured binding is physically depressed right now.
    /// - `Some(false)` if the configured binding is physically released.
    /// - `None` if probing is unavailable on this platform/environment.
    fn is_binding_pressed(&self, binding: &PttBinding) -> Option<bool>;
}

const STATE_RELEASED: u8 = 0;
const STATE_PRESSED: u8 = 1;
const STATE_UNAVAILABLE: u8 = 2;

/// Deterministic mock probe for unit tests and offline verification.
#[derive(Debug)]
pub struct MockKeyStateProbe {
    state: AtomicU8,
}

impl MockKeyStateProbe {
    pub fn new(initially_pressed: bool) -> Self {
        Self {
            state: AtomicU8::new(if initially_pressed {
                STATE_PRESSED
            } else {
                STATE_RELEASED
            }),
        }
    }

    pub fn unavailable() -> Self {
        Self {
            state: AtomicU8::new(STATE_UNAVAILABLE),
        }
    }

    pub fn set_pressed(&self, pressed: bool) {
        self.state.store(
            if pressed {
                STATE_PRESSED
            } else {
                STATE_RELEASED
            },
            Ordering::Release,
        );
    }

    pub fn set_unavailable(&self) {
        self.state.store(STATE_UNAVAILABLE, Ordering::Release);
    }
}

impl Default for MockKeyStateProbe {
    fn default() -> Self {
        Self::new(false)
    }
}

impl KeyStateProbe for MockKeyStateProbe {
    fn is_binding_pressed(&self, _binding: &PttBinding) -> Option<bool> {
        match self.state.load(Ordering::Acquire) {
            STATE_RELEASED => Some(false),
            STATE_PRESSED => Some(true),
            _ => None,
        }
    }
}

/// Returns the native OS physical key-state probe for the current platform.
pub fn system_key_state_probe() -> Arc<dyn KeyStateProbe> {
    crate::platform::system_key_state_probe()
}
