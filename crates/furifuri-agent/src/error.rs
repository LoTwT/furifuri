//! Structured error types and secret-redaction helpers for `furifuri-agent`.

use furifuri_core::{BlobStoreError, StorageError, TurnFailureKind};
use thiserror::Error;

/// Redacts any occurrence of non-empty secret values from diagnostic messages and URLs.
pub fn redact_secrets(input: &str, secrets: &[&str]) -> String {
    let mut sanitized = input.to_owned();
    for secret in secrets {
        let trimmed = secret.trim();
        if !trimmed.is_empty() {
            sanitized = sanitized.replace(trimmed, "[REDACTED]");
        }
    }
    sanitized
}

/// Top-level error type for `furifuri-agent` runtime, provider, and tool operations.
#[derive(Debug, Error)]
pub enum AgentError {
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    #[error("blob store error: {0}")]
    Blob(#[from] BlobStoreError),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("provider failure ({kind:?}): {message}")]
    Provider {
        kind: TurnFailureKind,
        message: String,
    },

    #[error("inline image payload ({total_bytes} bytes) exceeds Gemini 14 MiB limit ({limit_bytes} bytes)")]
    InlineImageLimitExceeded {
        total_bytes: usize,
        limit_bytes: usize,
    },

    #[error("invalid proxy configuration: {0}")]
    InvalidProxy(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("turn `{0}` is not active")]
    TurnNotActive(String),

    #[error("tool `{name}` failed: {message}")]
    ToolExecution { name: String, message: String },

    #[error("operation cancelled")]
    Cancelled,

    #[error("internal agent error: {0}")]
    Internal(String),
}

impl AgentError {
    /// Maps any [`AgentError`] into a structured [`TurnFailureKind`] suitable for
    /// [`furifuri_core::AgentEvent::TurnFailed`] and persistence.
    pub fn failure_kind(&self) -> TurnFailureKind {
        match self {
            Self::Provider { kind, .. } => kind.clone(),
            Self::Cancelled => TurnFailureKind::Cancelled,
            Self::Storage(_)
            | Self::Blob(_)
            | Self::Json(_)
            | Self::InlineImageLimitExceeded { .. }
            | Self::InvalidProxy(_)
            | Self::InvalidInput(_)
            | Self::TurnNotActive(_)
            | Self::ToolExecution { .. }
            | Self::Internal(_) => TurnFailureKind::Internal,
        }
    }

    /// Constructs a provider failure while ensuring no secret leaks into the message.
    pub fn provider(kind: TurnFailureKind, message: impl Into<String>, secrets: &[&str]) -> Self {
        Self::Provider {
            kind,
            message: redact_secrets(&message.into(), secrets),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secrets_scrubs_api_keys_from_errors() {
        let key = "AIzaSySecretKeyValue1234567890";
        let err = AgentError::provider(
            TurnFailureKind::AuthError,
            format!("request failed with key {key} in diagnostic"),
            &[key],
        );
        let display = err.to_string();
        assert!(!display.contains(key));
        assert!(display.contains("[REDACTED]"));
        assert_eq!(err.failure_kind(), TurnFailureKind::AuthError);
    }
}
