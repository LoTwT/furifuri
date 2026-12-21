//! Frozen voice pipeline error taxonomy and mapping to [`furifuri_core::TurnFailureKind`].

use furifuri_core::TurnFailureKind;
use furifuri_net::{NetError, redact_secrets};
use thiserror::Error;

/// Unified error type for STT, TTS, playback sink, follow-up, and voice orchestration operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VoiceError {
    #[error("voice authentication error: {0}")]
    AuthError(String),

    #[error("voice network error: {0}")]
    NetworkError(String),

    #[error("retryable voice error: {message}")]
    Retryable {
        message: String,
        retry_after_ms: Option<u64>,
    },

    #[error("voice session startup timed out after {timeout_ms}ms")]
    StartupTimeout { timeout_ms: u64 },

    #[error("voice session finalize timed out after {timeout_ms}ms")]
    FinalizeTimeout { timeout_ms: u64 },

    #[error("no suitable voice available: {0}")]
    NoVoice(String),

    #[error("voice permission denied: {0}")]
    PermissionDenied(String),

    #[error("voice capability unsupported: {0}")]
    Unsupported(String),

    #[error("invalid voice configuration: {0}")]
    InvalidConfig(String),

    #[error("voice operation cancelled")]
    Cancelled,

    #[error("internal voice error: {0}")]
    Internal(String),
}

impl VoiceError {
    /// Maps this [`VoiceError`] into a structured [`TurnFailureKind`] suitable for
    /// control-plane `TurnFailed` events and persistence.
    pub fn to_turn_failure_kind(&self) -> TurnFailureKind {
        match self {
            Self::AuthError(_) => TurnFailureKind::AuthError,
            Self::NetworkError(_) => TurnFailureKind::NetworkError,
            Self::Retryable { retry_after_ms, .. } => TurnFailureKind::Retryable {
                retry_after_ms: *retry_after_ms,
            },
            Self::StartupTimeout { .. } | Self::FinalizeTimeout { .. } => {
                TurnFailureKind::Retryable {
                    retry_after_ms: None,
                }
            }
            Self::Cancelled => TurnFailureKind::Cancelled,
            Self::NoVoice(_)
            | Self::PermissionDenied(_)
            | Self::Unsupported(_)
            | Self::InvalidConfig(_)
            | Self::Internal(_) => TurnFailureKind::Internal,
        }
    }

    /// Returns `true` when the failure is transient and eligible for automatic retry/fallback.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Retryable { .. }
                | Self::NetworkError(_)
                | Self::StartupTimeout { .. }
                | Self::FinalizeTimeout { .. }
        )
    }

    /// Scrubs any secret substrings from the diagnostic message inside this error.
    pub fn redacted(self, secrets: &[&str]) -> Self {
        match self {
            Self::AuthError(m) => Self::AuthError(redact_secrets(&m, secrets)),
            Self::NetworkError(m) => Self::NetworkError(redact_secrets(&m, secrets)),
            Self::Retryable {
                message,
                retry_after_ms,
            } => Self::Retryable {
                message: redact_secrets(&message, secrets),
                retry_after_ms,
            },
            Self::NoVoice(m) => Self::NoVoice(redact_secrets(&m, secrets)),
            Self::PermissionDenied(m) => Self::PermissionDenied(redact_secrets(&m, secrets)),
            Self::Unsupported(m) => Self::Unsupported(redact_secrets(&m, secrets)),
            Self::InvalidConfig(m) => Self::InvalidConfig(redact_secrets(&m, secrets)),
            Self::Internal(m) => Self::Internal(redact_secrets(&m, secrets)),
            other @ (Self::StartupTimeout { .. }
            | Self::FinalizeTimeout { .. }
            | Self::Cancelled) => other,
        }
    }
}

impl From<&VoiceError> for TurnFailureKind {
    fn from(value: &VoiceError) -> Self {
        value.to_turn_failure_kind()
    }
}

impl From<VoiceError> for TurnFailureKind {
    fn from(value: VoiceError) -> Self {
        value.to_turn_failure_kind()
    }
}

impl From<NetError> for VoiceError {
    fn from(value: NetError) -> Self {
        match value {
            NetError::InvalidProxy(msg) => Self::InvalidConfig(msg),
            NetError::HttpClient(msg) | NetError::TlsConfig(msg) => Self::NetworkError(msg),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_error_maps_to_turn_failure_kind_and_redacts_secrets() {
        assert_eq!(
            VoiceError::AuthError("bad key".into()).to_turn_failure_kind(),
            TurnFailureKind::AuthError
        );
        assert_eq!(
            VoiceError::NetworkError("reset".into()).to_turn_failure_kind(),
            TurnFailureKind::NetworkError
        );
        assert_eq!(
            VoiceError::Retryable {
                message: "429".into(),
                retry_after_ms: Some(1500),
            }
            .to_turn_failure_kind(),
            TurnFailureKind::Retryable {
                retry_after_ms: Some(1500),
            }
        );
        assert_eq!(
            VoiceError::StartupTimeout { timeout_ms: 5000 }.to_turn_failure_kind(),
            TurnFailureKind::Retryable {
                retry_after_ms: None
            }
        );
        assert_eq!(
            VoiceError::FinalizeTimeout { timeout_ms: 3000 }.to_turn_failure_kind(),
            TurnFailureKind::Retryable {
                retry_after_ms: None
            }
        );
        assert_eq!(
            VoiceError::Cancelled.to_turn_failure_kind(),
            TurnFailureKind::Cancelled
        );
        assert_eq!(
            VoiceError::NoVoice("missing".into()).to_turn_failure_kind(),
            TurnFailureKind::Internal
        );
        assert_eq!(
            VoiceError::PermissionDenied("mic".into()).to_turn_failure_kind(),
            TurnFailureKind::Internal
        );
        assert_eq!(
            VoiceError::Unsupported("os".into()).to_turn_failure_kind(),
            TurnFailureKind::Internal
        );

        let key = "AIzaSyVoiceSecret9999999";
        let err = VoiceError::NetworkError(format!("connect failed with {key}")).redacted(&[key]);
        assert!(!err.to_string().contains(key));
        assert!(err.to_string().contains("[REDACTED]"));
    }
}
