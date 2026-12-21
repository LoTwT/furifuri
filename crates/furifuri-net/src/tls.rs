//! Process-cached `rustls::ClientConfig` and `tokio_rustls::TlsConnector` constructors.
//!
//! Always constructs TLS configs explicitly via
//! `ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))`
//! with OS native roots (`rustls-native-certs`), NEVER calling the implicit global
//! `ClientConfig::builder()` (which panics when no process-global `CryptoProvider` is installed
//! or risks pulling `aws-lc-sys`).
//!
//! Only successful `Arc<ClientConfig>` instances are cached so transient certificate-store
//! load errors are never permanently latched for the lifetime of the process.

use std::sync::{Arc, Mutex};

use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

use crate::error::NetError;

static SHARED_DEFAULT_TLS_CONFIG: Mutex<Option<Arc<ClientConfig>>> = Mutex::new(None);
static SHARED_WS_TLS_CONFIG: Mutex<Option<Arc<ClientConfig>>> = Mutex::new(None);

fn build_tls_client_config_from_certs(
    certs: Vec<CertificateDer<'static>>,
    errors: Vec<String>,
    alpn_protocols: &[&[u8]],
) -> Result<Arc<ClientConfig>, NetError> {
    let mut root_store = RootCertStore::empty();
    let (added, _ignored) = root_store.add_parsable_certificates(certs);
    if added == 0 {
        let detail = if errors.is_empty() {
            "no parsable OS native root certificates found".to_owned()
        } else {
            errors.join("; ")
        };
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

fn get_or_try_init_cached<F>(
    cache: &Mutex<Option<Arc<ClientConfig>>>,
    init: F,
) -> Result<Arc<ClientConfig>, NetError>
where
    F: FnOnce() -> Result<Arc<ClientConfig>, NetError>,
{
    {
        let guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(existing));
        }
    }

    let created = init()?;
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Ok(Arc::clone(existing));
    }
    *guard = Some(Arc::clone(&created));
    Ok(created)
}

/// Constructs a `rustls::ClientConfig` backed explicitly by the `ring` crypto provider and
/// OS native root certificates (`rustls-native-certs`), optionally setting `alpn_protocols`.
pub fn build_tls_client_config(alpn_protocols: &[&[u8]]) -> Result<Arc<ClientConfig>, NetError> {
    let native = rustls_native_certs::load_native_certs();
    let errors = native.errors.iter().map(ToString::to_string).collect();
    build_tls_client_config_from_certs(native.certs, errors, alpn_protocols)
}

/// Returns the process-wide cached `rustls::ClientConfig` (explicit `ring` + native roots).
/// Transient load failures are NOT cached and will retry on subsequent calls.
pub fn shared_tls_client_config() -> Result<Arc<ClientConfig>, NetError> {
    get_or_try_init_cached(&SHARED_DEFAULT_TLS_CONFIG, || build_tls_client_config(&[]))
}

/// Returns the process-wide cached `rustls::ClientConfig` pinned to `http/1.1` ALPN
/// for WSS (`tokio-tungstenite`) upgrades. Transient load failures are NOT cached.
pub fn shared_ws_tls_client_config() -> Result<Arc<ClientConfig>, NetError> {
    get_or_try_init_cached(&SHARED_WS_TLS_CONFIG, || {
        build_tls_client_config(&[b"http/1.1"])
    })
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
        let ws2 =
            shared_ws_tls_client_config().expect("cached ws rustls ClientConfig should return");
        assert!(Arc::ptr_eq(&ws1, &ws2));
        assert_eq!(ws1.alpn_protocols, vec![b"http/1.1".to_vec()]);

        let _ = shared_tls_connector().expect("default connector");
        let _ = shared_ws_tls_connector().expect("ws connector");
    }

    #[test]
    fn zero_parsable_certs_errors_and_transient_errors_are_not_cached() {
        let err = build_tls_client_config_from_certs(Vec::new(), Vec::new(), &[])
            .expect_err("zero root certificates must return NetError::TlsConfig");
        assert!(matches!(err, NetError::TlsConfig(_)));

        // Transient Err must NOT be cached; a subsequent Ok call succeeds and caches its Arc.
        let local_cache: Mutex<Option<Arc<ClientConfig>>> = Mutex::new(None);
        let first = get_or_try_init_cached(&local_cache, || {
            Err(NetError::TlsConfig("transient".into()))
        });
        assert!(matches!(first, Err(NetError::TlsConfig(_))));

        let second = get_or_try_init_cached(&local_cache, || build_tls_client_config(&[]))
            .expect("retry after transient error must succeed");
        let third = get_or_try_init_cached(&local_cache, || {
            Err(NetError::TlsConfig("should not be called once cached".into()))
        })
        .expect("cached Arc must be returned without calling init");
        assert!(Arc::ptr_eq(&second, &third));
    }
}
