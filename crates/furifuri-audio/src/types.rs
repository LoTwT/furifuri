//! Core data types shared across the Rust audio graph and NSH bridge.

use furifuri_core::AudioTransport;

/// Target capture sample rate (16 kHz mono PCM for STT and AEC3).
pub const CAPTURE_SAMPLE_RATE_HZ: u32 = 16_000;

/// Number of samples per 10 ms frame at [`CAPTURE_SAMPLE_RATE_HZ`].
pub const CAPTURE_FRAME_SAMPLES: usize = (CAPTURE_SAMPLE_RATE_HZ / 100) as usize; // 160

/// Default UI meter cadence in milliseconds (25 Hz, within the 20–30 Hz contract).
pub const DEFAULT_METER_INTERVAL_MS: u64 = 40;

/// Default idle timeout before automatically releasing the open output stream (3 seconds).
pub const DEFAULT_IDLE_OUTPUT_RELEASE_MS: u64 = 3_000;

/// Default streaming downlink playout jitter buffer pre-roll in milliseconds (~70 ms, within 60–80 ms),
/// enabled explicitly during active full-duplex Live sessions (default engine jitter is `0` ms so
/// standard Cascade TTS / short clips never stall).
pub const DEFAULT_PLAYOUT_JITTER_MS: u64 = 70;

/// Real-time lock-free linear de-click fade-out duration in milliseconds on barge-in clear.
pub const DEFAULT_DECLICK_FADE_MS: u32 = 2;

/// Direction of an audio endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioDeviceKind {
    Input,
    Output,
}

/// Metadata describing a host audio endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    /// Stable host device identifier (fallback to name if unavailable).
    pub id: String,
    /// Human-readable device name.
    pub name: String,
    /// Whether this endpoint is currently the system default for its direction.
    pub is_default: bool,
    /// Input or output endpoint.
    pub kind: AudioDeviceKind,
    /// Default sample rate in Hz, if reported by the host.
    pub sample_rate_hz: Option<u32>,
    /// Default channel count, if reported by the host.
    pub channels: Option<u16>,
    /// Physical transport bus type of this audio endpoint (`BuiltIn`, `Usb`, `Bluetooth`, etc.).
    pub transport: AudioTransport,
}

/// Enumerated host audio devices split by direction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioDeviceList {
    pub inputs: Vec<AudioDeviceInfo>,
    pub outputs: Vec<AudioDeviceInfo>,
}

/// 20–30 Hz downsampled control-plane audio meter snapshot.
///
/// Raw PCM stays strictly inside `furifuri-audio`; only this lightweight snapshot
/// crosses the Rust ↔ QuickJS boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AudioMeterSnapshot {
    /// Normalized capture RMS in `[0.0, 1.0]`.
    pub in_rms: f32,
    /// Normalized playback RMS in `[0.0, 1.0]`.
    pub out_rms: f32,
    /// Lightweight voice activity flag derived from cleaned capture frames.
    pub vad_active: bool,
    /// Whether a microphone capture stream is currently open and active.
    pub capturing: bool,
    /// Whether playback audio is currently active in the output ring buffer.
    pub playing: bool,
}

/// Configuration for an explicit capture session (`start_capture`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureConfig {
    /// Optional explicit input device ID or exact name (e.g., selecting the built-in
    /// microphone while output goes to a Bluetooth headset). `None` follows the system default.
    pub device_id: Option<String>,
    /// Enable pure-Rust `sonora` AEC3 echo cancellation.
    pub aec_enabled: bool,
    /// Enable `sonora` noise suppression.
    pub noise_suppression: bool,
    /// Enable `sonora` AGC2 digital gain control.
    pub agc2_enabled: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            device_id: None,
            aec_enabled: true,
            noise_suppression: true,
            agc2_enabled: true,
        }
    }
}

/// Processed 10 ms capture frame (16 kHz mono) staying strictly inside the Rust data plane.
#[derive(Debug, Clone)]
pub struct CaptureFrame {
    /// Cleaned 16 kHz mono floating-point samples in `[-1.0, 1.0]`.
    pub pcm_f32: [f32; CAPTURE_FRAME_SAMPLES],
    /// Cleaned 16 kHz mono signed 16-bit PCM samples.
    pub pcm_i16: [i16; CAPTURE_FRAME_SAMPLES],
    /// Post-AEC/NS frame RMS in `[0.0, 1.0]`.
    pub rms: f32,
    /// Voice activity detection state for this frame.
    pub vad_active: bool,
}

/// Timing and device telemetry returned when capture starts.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureStartReport {
    pub device_id: String,
    pub device_name: String,
    pub native_sample_rate_hz: u32,
    pub native_channels: u16,
    pub open_ms: f64,
}

/// Timing telemetry returned when capture stops.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureStopReport {
    pub was_capturing: bool,
    pub close_ms: f64,
}

/// Timing telemetry returned when playback is interrupted via `clear_playback`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackClearReport {
    /// Number of queued samples discarded immediately.
    pub discarded_samples: usize,
    /// Elapsed wall-clock time for the lock-free clear operation in milliseconds.
    pub clear_ms: f64,
}

/// Converts a normalized `f32` PCM sample (`[-1.0, 1.0]`) into `i16`.
#[inline]
pub fn f32_to_i16(sample: f32) -> i16 {
    let clamped = sample.clamp(-1.0, 1.0);
    if clamped >= 1.0 {
        i16::MAX
    } else if clamped <= -1.0 {
        i16::MIN
    } else {
        (clamped * 32768.0).round() as i16
    }
}
