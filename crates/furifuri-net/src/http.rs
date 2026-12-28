//! Shared `reqwest` HTTP client constructor with `rustls` (`ring` + native roots),
//! explicit proxy policy, and streaming-safe timeouts.
//!
//! Intentionally NEVER sets a total request `.timeout(...)`, using `connect_timeout` +
//! idle `read_timeout` so long-lived SSE / audio streams are not cut off mid-response.

use std::time::Duration;

use furifuri_core::ProviderConfig;

use crate::error::NetError;
use crate::proxy::{ProxyDecision, resolve_proxy_decision};

/// Builds a streaming-safe [`reqwest::Client`] for an already-resolved [`ProxyDecision`],
/// honoring `connect_timeout` and idle `read_timeout` (never setting total `.timeout()`).
pub fn build_http_client_for_decision(
    decision: &ProxyDecision,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<reqwest::Client, NetError> {
    // Intentionally NEVER call `.timeout(...)` on streaming/long-lived clients.
    let mut builder = reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout);

    match decision {
        ProxyDecision::Direct => {
            builder = builder.no_proxy();
        }
        ProxyDecision::Explicit { url, .. } => {
            let proxy =
                reqwest::Proxy::all(url).map_err(|err| NetError::InvalidProxy(err.to_string()))?;
            builder = builder.no_proxy().proxy(proxy);
        }
        ProxyDecision::SystemOrDirect => {}
    }

    builder
        .build()
        .map_err(|err| NetError::HttpClient(err.to_string()))
}

/// Builds a streaming-safe [`reqwest::Client`] honoring [`ProviderConfig`] proxy policy,
/// `connect_timeout`, and idle `read_timeout` (never setting total `.timeout()`).
pub fn build_http_client(
    config: &ProviderConfig,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<(reqwest::Client, ProxyDecision), NetError> {
    let decision = resolve_proxy_decision(config);
    let client = build_http_client_for_decision(&decision, connect_timeout, read_timeout)?;
    Ok((client, decision))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_http_client_supports_direct_and_rejects_malformed_proxy() {
        let direct_cfg = ProviderConfig {
            force_direct: true,
            ..ProviderConfig::default()
        };
        let (_client, decision) = build_http_client(
            &direct_cfg,
            Duration::from_secs(5),
            Duration::from_secs(30),
        )
        .expect("direct client should build");
        assert_eq!(decision, ProxyDecision::Direct);

        let bad_proxy_cfg = ProviderConfig {
            force_direct: false,
            proxy_url: Some("http://[::1".into()),
            ..ProviderConfig::default()
        };
        let err = build_http_client(
            &bad_proxy_cfg,
            Duration::from_secs(5),
            Duration::from_secs(30),
        )
        .expect_err("malformed proxy URL should fail");
        assert!(matches!(err, NetError::InvalidProxy(_)));
    }
}
