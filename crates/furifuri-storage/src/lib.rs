//! SQLite persistence (`ConversationStore`), OS keychain (`SecretStore`), and settings storage
//! for Furifuri.
//!
//! Full implementations land in M1-PR1; this skeleton crate locks Batch 2 dependencies and
//! verifies cross-platform compilation against `furifuri-core`.

use std::marker::PhantomData;

use furifuri_core::{AppSettings, StorageError};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::Zeroize;

pub const CRATE_NAME: &str = "furifuri-storage";

/// Placeholder storage bootstrap error demonstrating `thiserror` linkage.
#[derive(Debug, Error)]
pub enum StorageBootstrapError {
    #[error("core storage error: {0}")]
    Core(#[from] StorageError),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Compile-time probe confirming Batch 2 storage dependencies (`furifuri-core`, `rusqlite`,
/// `keyring`, `zeroize`, `serde`, `serde_json`, `thiserror`) are linked and available on
/// all target platforms.
#[derive(Debug, Default)]
pub struct StorageDependencyProbe {
    _sqlite_conn: PhantomData<rusqlite::Connection>,
    _keyring_entry: PhantomData<keyring::Entry>,
}

/// Serializable metadata envelope verifying `serde` + `serde_json` + `furifuri-core` linkage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageSettingsEnvelope {
    pub schema_version: u32,
    pub settings: AppSettings,
}

impl StorageSettingsEnvelope {
    pub fn to_json(&self) -> Result<String, StorageBootstrapError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Minimal zeroizing secret buffer probe for M1-PR1 keychain adapters.
#[derive(Debug, Clone, Zeroize)]
#[zeroize(drop)]
pub struct ZeroizedSecretBuffer {
    inner: String,
}

impl ZeroizedSecretBuffer {
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            inner: value.into(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

/// Returns the bundled SQLite version string compiled into `rusqlite`.
pub fn bundled_sqlite_version() -> &'static str {
    rusqlite::version()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_skeleton_dependencies_link() {
        assert_eq!(CRATE_NAME, "furifuri-storage");
        assert!(!bundled_sqlite_version().is_empty());

        let conn = rusqlite::Connection::open_in_memory().expect("in-memory sqlite should open");
        let one: i64 = conn
            .query_row("SELECT 1", [], |row| row.get(0))
            .expect("basic query should succeed");
        assert_eq!(one, 1);

        let envelope = StorageSettingsEnvelope {
            schema_version: 1,
            settings: AppSettings::default(),
        };
        assert!(envelope.to_json().unwrap().contains("gemini"));

        let secret = ZeroizedSecretBuffer::new("probe-secret");
        assert!(!secret.is_empty());
        let _probe = StorageDependencyProbe::default();
    }
}
