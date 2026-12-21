//! Async agent runtime, Gemini streaming provider, and tool loop for Furifuri.
//!
//! Full implementations land in M1-PR2; this skeleton crate depends only on `furifuri-core`
//! (never on `furifuri-storage`) and pre-locks Batch 2 async/HTTP dependencies using
//! `reqwest` + `rustls` (`ring` crypto backend, native system root certificates).

use std::marker::PhantomData;

use base64::Engine as _;
use furifuri_core::{ProviderConfig, TurnFailureKind};
use futures_util::future;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

pub const CRATE_NAME: &str = "furifuri-agent";

/// Placeholder agent bootstrap error demonstrating `thiserror` + `furifuri-core` linkage.
#[derive(Debug, Error)]
pub enum AgentBootstrapError {
    #[error("http client error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("turn failure: {0:?}")]
    TurnFailure(TurnFailureKind),
}

/// Compile-time probe confirming Batch 2 agent dependencies (`furifuri-core`, `reqwest`
/// rustls-native-roots, `tokio`, `tokio-util`, `futures-util`, `base64`, `serde`,
/// `serde_json`, `thiserror`) link cleanly across macOS and Windows targets.
#[derive(Debug, Default)]
pub struct AgentDependencyProbe {
    _client: PhantomData<reqwest::Client>,
    _cancel: PhantomData<CancellationToken>,
}

/// Serializable provider probe descriptor verifying `serde` + `serde_json` + `furifuri-core`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProviderProbe {
    pub config: ProviderConfig,
}

impl AgentProviderProbe {
    pub fn to_json(&self) -> Result<String, AgentBootstrapError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Builds a baseline `reqwest::Client` using `rustls` native roots.
pub fn build_probe_http_client() -> Result<reqwest::Client, AgentBootstrapError> {
    Ok(reqwest::Client::builder().build()?)
}

/// Minimal base64 helper probe verifying the `base64` crate links cleanly.
pub fn encode_probe_base64(input: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(input)
}

/// Minimal async probe verifying `tokio` + `tokio-util` + `futures-util` link cleanly.
pub async fn async_probe_cancelled(token: &CancellationToken) -> bool {
    future::ready(token.is_cancelled()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn agent_skeleton_dependencies_link() {
        assert_eq!(CRATE_NAME, "furifuri-agent");
        assert_eq!(encode_probe_base64(b"furifuri"), "ZnVyaWZ1cmk=");

        let probe_cfg = AgentProviderProbe {
            config: ProviderConfig::default(),
        };
        assert!(probe_cfg.to_json().unwrap().contains("gemini"));

        let token = CancellationToken::new();
        assert!(!async_probe_cancelled(&token).await);
        token.cancel();
        assert!(async_probe_cancelled(&token).await);

        let _client = build_probe_http_client().expect("rustls reqwest client should build");
        let _probe = AgentDependencyProbe::default();
    }
}
