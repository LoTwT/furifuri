//! Shared network error types and secret-redaction utilities.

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

/// Errors produced by `furifuri-net` HTTP client, proxy, and TLS configuration builders.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NetError {
    #[error("invalid proxy configuration: {0}")]
    InvalidProxy(String),

    #[error("failed to build HTTP client: {0}")]
    HttpClient(String),

    #[error("failed to initialize rustls client config: {0}")]
    TlsConfig(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secrets_replaces_non_empty_secrets_and_ignores_blank_entries() {
        let key = "AIzaSySecretKeyValue1234567890";
        let input = format!("upstream failed for {key} (retry)");
        let out = redact_secrets(&input, &["", "   ", key]);
        assert!(!out.contains(key));
        assert_eq!(out, "upstream failed for [REDACTED] (retry)");
    }
}
