//! Typed error definitions for `furifuri-audio`.

use thiserror::Error;

/// Errors returned by local audio device enumeration, stream setup, and DSP operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AudioError {
    /// No physical or virtual audio input device is available on the host.
    #[error("no audio input device available")]
    NoInputDevice,

    /// No physical or virtual audio output device is available on the host.
    #[error("no audio output device available")]
    NoOutputDevice,

    /// A specifically requested device identifier or name could not be matched.
    #[error("audio device not found: {0}")]
    DeviceNotFound(String),

    /// Failed to query supported device configurations or build a `cpal` stream.
    #[error("failed to build audio stream: {0}")]
    StreamBuild(String),

    /// Failed to start playback or capture on an opened `cpal` stream.
    #[error("failed to start audio stream: {0}")]
    StreamPlay(String),

    /// The device reported a sample format not supported by the engine.
    #[error("unsupported audio sample format: {0}")]
    UnsupportedSampleFormat(String),

    /// Invalid configuration or input parameters supplied by the caller.
    #[error("invalid audio configuration: {0}")]
    InvalidConfig(String),

    /// Underlying `sonora` APM processing error.
    #[error("audio processing error: {0}")]
    Processing(String),

    /// Playback was cancelled or superseded by a newer barge-in epoch.
    #[error("playback cancelled or superseded by newer epoch")]
    PlaybackCancelled,

    /// The audio engine control thread has already shut down.
    #[error("audio engine is closed")]
    EngineClosed,
}
