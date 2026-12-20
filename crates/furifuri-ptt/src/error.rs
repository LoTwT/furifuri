//! Error types for `furifuri-ptt`.

use std::fmt;

/// Errors produced when configuring or activating a PTT hotkey backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PttError {
    /// The requested global hotkey is already registered by another application or registration.
    HotkeyConflict { binding: String, detail: String },
    /// The requested binding configuration is invalid (e.g. combo without modifiers).
    InvalidBinding { detail: String },
    /// The platform backend requires activation or teardown on the OS main thread.
    MainThreadRequired { detail: String },
    /// Current operating system has no native PTT backend implementation.
    UnsupportedPlatform,
    /// Underlying OS API returned an error.
    PlatformError { code: i32, detail: String },
    /// Listener is already running.
    AlreadyRunning,
}

impl PttError {
    /// Machine-readable error code for bridge/UI diagnostics.
    pub fn code(&self) -> &'static str {
        match self {
            Self::HotkeyConflict { .. } => "PTT_HOTKEY_CONFLICT",
            Self::InvalidBinding { .. } => "PTT_INVALID_BINDING",
            Self::MainThreadRequired { .. } => "PTT_MAIN_THREAD_REQUIRED",
            Self::UnsupportedPlatform => "PTT_UNSUPPORTED_PLATFORM",
            Self::PlatformError { .. } => "PTT_PLATFORM_ERROR",
            Self::AlreadyRunning => "PTT_ALREADY_RUNNING",
        }
    }

    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::HotkeyConflict { .. })
    }
}

impl fmt::Display for PttError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HotkeyConflict { binding, detail } => {
                write!(f, "hotkey conflict for `{binding}`: {detail}")
            }
            Self::InvalidBinding { detail } => write!(f, "invalid PTT binding: {detail}"),
            Self::MainThreadRequired { detail } => write!(f, "main thread required: {detail}"),
            Self::UnsupportedPlatform => write!(f, "PTT backend is unsupported on this platform"),
            Self::PlatformError { code, detail } => {
                write!(f, "platform PTT error ({code}): {detail}")
            }
            Self::AlreadyRunning => write!(f, "PTT listener is already running"),
        }
    }
}

impl std::error::Error for PttError {}
