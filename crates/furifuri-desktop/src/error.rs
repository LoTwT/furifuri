//! Error types for deterministic desktop action and screen capture validation and execution.

use thiserror::Error;

/// Errors produced by desktop action validation, indexing, screen capture, or native OS execution.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DesktopActionError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("blocked by security policy: {0}")]
    SecurityBlocked(String),
    #[error("sensitive application blocked: {0}")]
    SensitiveAppBlocked(String),
    #[error("disabled by user privacy setting: {0}")]
    DisabledByUser(String),
    #[error("permission required: {0}")]
    PermissionRequired(String),
    #[error("unsupported OS version: {0}")]
    UnsupportedOs(String),
    #[error("path not found: {0}")]
    NotFound(String),
    #[error("desktop operation timed out: {0}")]
    TimedOut(String),
    #[error("desktop action failed: {0}")]
    ExecutionFailed(String),
    #[error("unsupported platform: {0}")]
    UnsupportedPlatform(String),
}

/// Canonical error alias shared by desktop action and screen capture executors.
pub type DesktopError = DesktopActionError;
