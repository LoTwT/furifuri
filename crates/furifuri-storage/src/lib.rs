//! Persistence implementations for Furifuri:
//! - [`SqliteConversationStore`]: SQLite WAL [`furifuri_core::ConversationStore`] with a
//!   dedicated single writer thread, concurrent read-only connections, `PRAGMA user_version`
//!   migrations, automatic `blob_refs` tracking, and atomic transactional crash recovery.
//! - [`InMemorySecretStore`] and [`OsKeyringSecretStore`]: [`furifuri_core::SecretStore`]
//!   implementations backed by zeroizing in-memory storage (for tests) and macOS Keychain /
//!   Windows Credential Manager (for production).
//! - [`JsonSettingsStore`]: Atomic temp-file-and-rename [`furifuri_core::SettingsStore`]
//!   with backward-tolerant field defaults and Windows transient-lock retries.

pub mod secret;
pub mod settings;
pub mod sqlite;

pub use secret::{
    GEMINI_API_KEY_ENV_VARS, InMemorySecretStore, KEYRING_SERVICE_NAME, MAX_SECRET_BYTES,
    OsKeyringSecretStore, env_vars_for_key, is_native_keyring_backend,
    verify_native_keyring_backend,
};
pub use settings::{JsonSettingsStore, RENAME_RETRY_DELAYS_MS};
pub use sqlite::{CURRENT_SCHEMA_VERSION, MAX_MEMORIES, SqliteConversationStore};

pub const CRATE_NAME: &str = "furifuri-storage";

/// Returns the bundled SQLite version string compiled into `rusqlite`.
pub fn bundled_sqlite_version() -> &'static str {
    rusqlite::version()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_identity_and_sqlite_version_are_available() {
        assert_eq!(CRATE_NAME, "furifuri-storage");
        assert!(!bundled_sqlite_version().is_empty());
    }
}
