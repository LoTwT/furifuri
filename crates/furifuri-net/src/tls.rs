//! Process-cached `rustls::ClientConfig` and `tokio_rustls::TlsConnector` constructors.
//!
//! Always constructs TLS configs explicitly via
//! `ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))`
//! with OS native roots (`rustls-native-certs`), NEVER calling the implicit global
//! `ClientConfig::builder()` (which panics when no process-global `CryptoProvider` is installed
//! or risks pulling `aws-lc-sys`).

use std::sync::{Arc, OnceLock};

use rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

use crate::error::NetError;

static SHARED_DEFAULT_TLS_CONFIG: OnceLock<Result<Arc<ClientConfig>, NetError>> = OnceLock::new();
static SHARED_WS_TLS_CONFIG: OnceLock<Result<Arc<ClientConfig>, NetError>> = OnceLock::new();

/// Constructs a `rustls::ClientConfig` backed explicitly by the `ring` crypto provider and
/// OS native root certificates (`rustls-native-certs`), optionally setting `alpn_protocols`.
pub fn build_tls_client_config(alpn_protocols: &[&[u8]]) -> Result<Arc<ClientConfig>, NetError> {
    let mut root_store = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    let (added, _ignored) = root_store.add_parsable_certificates(native.certs);
    if added == 0 && !native.errors.is_empty() {
        let detail = native
            .errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        return Err(NetError::TlsConfig(format!(
            "failed to load OS native root certificates: {detail}"
        )));
    }

    // Furifuri enforces zero `aws-lc-sys` across all targets; `ring` is intentionally selected.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| NetError::TlsConfig(err.to_string()))?
        .with_root_certificates(root_store)
        .with_no_client_auth();

    if !alpn_protocols.is_empty() {
        config.alpn_protocols = alpn_protocols.iter().map(|p| p.to_vec()).collect();
    }

    Ok(Arc::new(config))
}

/// Returns the process-wide cached `rustls::ClientConfig` (explicit `ring` + native roots).
pub fn shared_tls_client_config() -> Result<Arc<ClientConfig>, NetError> {
    SHARED_DEFAULT_TLS_CONFIG
        .get_or_init(|| build_tls_client_config(&[]))
        .clone()
}

/// Returns the process-wide cached `rustls::ClientConfig` pinned to `http/1.1` ALPN
/// for WSS (`tokio-tungstenite`) upgrades.
pub fn shared_ws_tls_client_config() -> Result<Arc<ClientConfig>, NetError> {
    SHARED_WS_TLS_CONFIG
        .get_or_init(|| build_tls_client_config(&[b"http/1.1"]))
        .clone()
}

/// Returns a `tokio_rustls::TlsConnector` wrapping [`shared_tls_client_config`].
pub fn shared_tls_connector() -> Result<TlsConnector, NetError> {
    Ok(TlsConnector::from(shared_tls_client_config()?))
}

/// Returns a `tokio_rustls::TlsConnector` wrapping [`shared_ws_tls_client_config`].
pub fn shared_ws_tls_connector() -> Result<TlsConnector, NetError> {
    Ok(TlsConnector::from(shared_ws_tls_client_config()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_tls_configs_cache_arc_and_set_ws_alpn_without_global_crypto_provider() {
        let c1 = shared_tls_client_config().expect("default rustls ClientConfig should build");
        let c2 = shared_tls_client_config().expect("cached rustls ClientConfig should return");
        assert!(Arc::ptr_eq(&c1, &c2));
        assert!(c1.alpn_protocols.is_empty());

        let ws1 = shared_ws_tls_client_config().expect("ws rustls ClientConfig should build");
        let ws2 = shared_ws_tls_client_config().expect("cached ws rustls ClientConfig should return");
        assert!(Arc::ptr_eq(&ws1, &ws2));
        assert_eq!(ws1.alpn_protocols, vec![b"http/1.1".to_vec()]);

        let _ = shared_tls_connector().expect("default connector");
        let _ = shared_ws_tls_connector().expect("ws connector");
    }
}
