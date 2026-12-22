//! Error types for deterministic desktop action validation and execution.

use thiserror::Error;

/// Errors produced by desktop action validation, indexing, or native OS execution.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DesktopActionError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("blocked by security policy: {0}")]
    SecurityBlocked(String),
    #[error("path not found: {0}")]
    NotFound(String),
    #[error("desktop action failed: {0}")]
    ExecutionFailed(String),
    #[error("unsupported platform: {0}")]
    UnsupportedPlatform(String),
}
