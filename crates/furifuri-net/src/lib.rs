//! Shared networking, TLS (`rustls` + `ring` + native roots), proxy resolution,
//! secret redaction, and byte-level SSE frame decoding substrate for Furifuri.
//!
//! Shared cleanly by `furifuri-agent` and `furifuri-voice` with zero dependency cycles
//! and zero `aws-lc-sys` native crypto dependencies.

pub mod error;
pub mod http;
pub mod proxy;
pub mod sse;
pub mod tls;

pub use error::{NetError, redact_secrets};
pub use http::{build_http_client, build_http_client_for_decision};
pub use proxy::{
    ProxyDecision, ProxySource, normalize_proxy_url, resolve_proxy_decision,
    resolve_proxy_decision_with_env,
};
pub use sse::{SseDecodeError, SseEvent, SseFrameDecoder};
pub use tls::{
    build_tls_client_config, shared_tls_client_config, shared_tls_connector,
    shared_ws_tls_client_config, shared_ws_tls_connector,
};

pub const CRATE_NAME: &str = "furifuri-net";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_identity_smoke() {
        assert_eq!(CRATE_NAME, "furifuri-net");
    }
}
