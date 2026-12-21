//! Secret storage implementations (`InMemorySecretStore` and `OsKeyringSecretStore`)
//! implementing [`furifuri_core::SecretStore`].
//!
//! Security invariants:
//! - Automated unit tests MUST use [`InMemorySecretStore`] or mock backends and never touch
//!   the real OS Keychain / Windows Credential Manager.
//! - Each [`SecretKey`] maps to a dedicated single keyring entry (never bundled JSON).
//! - Secrets are rejected above [`MAX_SECRET_BYTES`] (1,024 bytes, safely below Windows
//!   `CredWriteW`'s 2,560-byte UTF-16LE hard ceiling).
//! - Environment variables (`FURIFURI_GEMINI_API_KEY` > `GEMINI_API_KEY`) override storage
//!   reads without ever persisting to disk or OS keychain.
//! - Cached secrets live in [`zeroize::Zeroizing<String>`] and `Debug` never prints plaintext.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

use furifuri_core::{
    SecretKey, SecretSource, SecretStatus, SecretStore, StorageError, mask_secret_hint,
};
use zeroize::Zeroizing;

/// Default OS keyring service identifier for Furifuri credentials.
pub const KEYRING_SERVICE_NAME: &str = "dev.eruoo.furifuri";

/// Hard upper bound for stored secrets in UTF-8 bytes.
///
/// Windows `CredWriteW` enforces a 2,560-byte credential blob cap and `keyring` encodes
/// passwords as UTF-16LE (up to 2 bytes per ASCII char, 2-4 bytes per scalar), so 1,024 UTF-8
/// bytes stays safely within platform limits on both macOS and Windows.
pub const MAX_SECRET_BYTES: usize = 1024;

/// Environment variables checked in priority order for [`SecretKey::GeminiApiKey`].
pub const GEMINI_API_KEY_ENV_VARS: &[&str] = &["FURIFURI_GEMINI_API_KEY", "GEMINI_API_KEY"];

/// Validates a secret value before persisting it to any store.
fn validate_secret_value(value: &str) -> Result<(), StorageError> {
    if value.trim().is_empty() {
        return Err(StorageError::InvalidInput(
            "secret value must not be empty".to_owned(),
        ));
    }
    if value.len() > MAX_SECRET_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "secret length ({} bytes) exceeds maximum allowed {MAX_SECRET_BYTES} bytes",
            value.len()
        )));
    }
    Ok(())
}

/// Returns the ordered list of environment variable names checked for `key`.
pub fn env_vars_for_key(key: SecretKey) -> &'static [&'static str] {
    match key {
        SecretKey::GeminiApiKey => GEMINI_API_KEY_ENV_VARS,
    }
}

/// Checks whether the compiled `keyring` default backend is a real native OS credential store
/// rather than `keyring::mock::MockCredential`.
///
/// Constructing a `keyring::Entry` is a pure in-memory operation and does not invoke OS
/// Keychain or Credential Manager syscalls.
pub fn verify_native_keyring_backend() -> Result<(), StorageError> {
    let entry = keyring::Entry::new(KEYRING_SERVICE_NAME, "backend_probe").map_err(|err| {
        StorageError::SecretUnavailable(format!("failed to instantiate keyring entry: {err}"))
    })?;
    let cred = entry.get_credential();
    if cred.is::<keyring::mock::MockCredential>() {
        return Err(StorageError::SecretUnavailable(
            "keyring resolved to mock credential backend instead of a native OS credential store"
                .to_owned(),
        ));
    }

    #[cfg(target_os = "macos")]
    if !cred.is::<keyring::macos::MacCredential>() {
        return Err(StorageError::SecretUnavailable(
            "expected macOS Keychain backend (MacCredential)".to_owned(),
        ));
    }

    #[cfg(target_os = "windows")]
    if !cred.is::<keyring::windows::WinCredential>() {
        return Err(StorageError::SecretUnavailable(
            "expected Windows Credential Manager backend (WinCredential)".to_owned(),
        ));
    }

    Ok(())
}

/// Returns `true` when [`verify_native_keyring_backend`] succeeds.
pub fn is_native_keyring_backend() -> bool {
    verify_native_keyring_backend().is_ok()
}

/// Thread-safe, zeroizing in-memory [`SecretStore`] for automated tests (`cargo test` / `nsh test`).
///
/// Never accesses the OS Keychain or process environment by default so tests remain hermetic
/// and trigger zero OS permission prompts.
pub struct InMemorySecretStore {
    secrets: Mutex<HashMap<SecretKey, Zeroizing<String>>>,
}

impl Default for InMemorySecretStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemorySecretStore {
    pub fn new() -> Self {
        Self {
            secrets: Mutex::new(HashMap::new()),
        }
    }

    /// Creates an in-memory store pre-populated with validated secrets (convenience for tests).
    pub fn with_initial(
        entries: impl IntoIterator<Item = (SecretKey, String)>,
    ) -> Result<Self, StorageError> {
        let store = Self::new();
        for (key, value) in entries {
            store.set_secret(key, &value)?;
        }
        Ok(store)
    }
}

impl fmt::Debug for InMemorySecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.secrets.lock().map(|m| m.len()).unwrap_or(0);
        f.debug_struct("InMemorySecretStore")
            .field("stored_keys", &count)
            .finish()
    }
}

impl SecretStore for InMemorySecretStore {
    fn get_secret(&self, key: SecretKey) -> Result<Option<String>, StorageError> {
        let guard = self
            .secrets
            .lock()
            .map_err(|_| StorageError::Backend("in-memory secret store lock poisoned".to_owned()))?;
        Ok(guard.get(&key).map(|z| z.as_str().to_owned()))
    }

    fn set_secret(&self, key: SecretKey, value: &str) -> Result<SecretStatus, StorageError> {
        validate_secret_value(value)?;
        let masked_hint = mask_secret_hint(value);
        let mut guard = self
            .secrets
            .lock()
            .map_err(|_| StorageError::Backend("in-memory secret store lock poisoned".to_owned()))?;
        guard.insert(key, Zeroizing::new(value.to_owned()));
        Ok(SecretStatus {
            has_key: true,
            source: SecretSource::Memory,
            masked_hint,
        })
    }

    fn clear_secret(&self, key: SecretKey) -> Result<(), StorageError> {
        let mut guard = self
            .secrets
            .lock()
            .map_err(|_| StorageError::Backend("in-memory secret store lock poisoned".to_owned()))?;
        // Dropping the removed Zeroizing<String> zeroes its heap buffer immediately.
        guard.remove(&key);
        Ok(())
    }

    fn status(&self, key: SecretKey) -> Result<SecretStatus, StorageError> {
        let guard = self
            .secrets
            .lock()
            .map_err(|_| StorageError::Backend("in-memory secret store lock poisoned".to_owned()))?;
        match guard.get(&key) {
            Some(val) => Ok(SecretStatus {
                has_key: true,
                source: SecretSource::Memory,
                masked_hint: mask_secret_hint(val.as_str()),
            }),
            None => Ok(SecretStatus {
                has_key: false,
                source: SecretSource::None,
                masked_hint: None,
            }),
        }
    }
}

/// Internal low-level keyring operations trait so [`OsKeyringSecretStore`] can be thoroughly
/// unit-tested (caching, env precedence, size gate, error mapping) without touching real OS
/// Keychain / Credential Manager.
trait KeyringBackend: Send + Sync {
    fn get_password(&self, service: &str, account: &str) -> Result<Option<String>, StorageError>;
    fn set_password(&self, service: &str, account: &str, value: &str) -> Result<(), StorageError>;
    fn delete_password(&self, service: &str, account: &str) -> Result<(), StorageError>;
}

struct NativeKeyringBackend;

impl KeyringBackend for NativeKeyringBackend {
    fn get_password(&self, service: &str, account: &str) -> Result<Option<String>, StorageError> {
        let entry = keyring::Entry::new(service, account).map_err(map_keyring_err)?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(map_keyring_err(err)),
        }
    }

    fn set_password(&self, service: &str, account: &str, value: &str) -> Result<(), StorageError> {
        let entry = keyring::Entry::new(service, account).map_err(map_keyring_err)?;
        entry.set_password(value).map_err(map_keyring_err)
    }

    fn delete_password(&self, service: &str, account: &str) -> Result<(), StorageError> {
        let entry = keyring::Entry::new(service, account).map_err(map_keyring_err)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(map_keyring_err(err)),
        }
    }
}

fn map_keyring_err(err: keyring::Error) -> StorageError {
    match err {
        keyring::Error::NoStorageAccess(inner) => {
            StorageError::SecretUnavailable(format!("OS credential store inaccessible: {inner}"))
        }
        keyring::Error::PlatformFailure(inner) => {
            StorageError::SecretUnavailable(format!("OS credential store error: {inner}"))
        }
        keyring::Error::TooLong(attr, limit) => StorageError::InvalidInput(format!(
            "keyring attribute `{attr}` exceeds platform limit of {limit}"
        )),
        keyring::Error::Invalid(attr, reason) => {
            StorageError::InvalidInput(format!("invalid keyring attribute `{attr}`: {reason}"))
        }
        keyring::Error::BadEncoding(_) => {
            StorageError::Serialization("stored credential is not valid UTF-8".to_owned())
        }
        keyring::Error::Ambiguous(_) => StorageError::Conflict(
            "multiple OS credential entries matched the same service and account".to_owned(),
        ),
        keyring::Error::NoEntry => {
            StorageError::NotFound("no matching OS credential entry".to_owned())
        }
        other => StorageError::SecretUnavailable(other.to_string()),
    }
}

type EnvLookup = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Production [`SecretStore`] backed by macOS Keychain (`apple-native`) and Windows Credential
/// Manager (`windows-native`).
///
/// Features:
/// - Service name defaults to [`KEYRING_SERVICE_NAME`] (`"dev.eruoo.furifuri"`), one secret per
///   OS keyring entry (`account = key.as_str()`).
/// - Environment variable priority override (`FURIFURI_GEMINI_API_KEY` > `GEMINI_API_KEY`)
///   returning [`SecretSource::EnvVar`] without ever writing to disk or keychain.
/// - Process-wide read-once cache backed by [`zeroize::Zeroizing<String>`] serialized under a
///   mutex (minimizing macOS Keychain prompts and protecting Windows Credential Manager against
///   concurrent access races).
/// - Strict [`MAX_SECRET_BYTES`] (1,024 bytes) write gate.
/// - Redacted [`fmt::Debug`] implementation that never prints plaintext secrets.
pub struct OsKeyringSecretStore {
    service_name: String,
    account_suffix: Option<String>,
    backend: Box<dyn KeyringBackend>,
    env_lookup: EnvLookup,
    cache: Mutex<HashMap<SecretKey, Option<Zeroizing<String>>>>,
}

impl Default for OsKeyringSecretStore {
    fn default() -> Self {
        Self::new()
    }
}

impl OsKeyringSecretStore {
    /// Creates an [`OsKeyringSecretStore`] bound to [`KEYRING_SERVICE_NAME`].
    ///
    /// In release builds (`not(debug_assertions)`), panics if `keyring` resolved to the mock
    /// backend rather than a native OS credential store.
    pub fn new() -> Self {
        Self::with_service(KEYRING_SERVICE_NAME)
    }

    /// Fallible constructor that always verifies a native OS keyring backend is active.
    pub fn try_new() -> Result<Self, StorageError> {
        verify_native_keyring_backend()?;
        Ok(Self::with_service(KEYRING_SERVICE_NAME))
    }

    /// Creates a store targeting a custom keyring service name (e.g. `"dev.eruoo.furifuri.probe"`).
    ///
    /// In release builds (`not(debug_assertions)`), panics if `keyring` resolved to the mock
    /// backend rather than a native OS credential store.
    pub fn with_service(service_name: impl Into<String>) -> Self {
        #[cfg(not(debug_assertions))]
        assert!(
            is_native_keyring_backend(),
            "release builds of furifuri-storage must use a native OS keyring backend, never mock"
        );
        Self {
            service_name: service_name.into(),
            account_suffix: None,
            backend: Box::new(NativeKeyringBackend),
            env_lookup: Box::new(|name| std::env::var(name).ok()),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Appends an isolated suffix to each keyring account name (e.g. for hardware probe scripts).
    pub fn with_account_suffix(mut self, suffix: impl Into<String>) -> Self {
        let suffix = suffix.into();
        self.account_suffix = if suffix.trim().is_empty() {
            None
        } else {
            Some(suffix)
        };
        self
    }

    /// Disables environment variable overrides (useful for hardware probes that must verify
    /// real OS keychain round-trips even when `GEMINI_API_KEY` is exported in the shell).
    pub fn without_env_override(mut self) -> Self {
        self.env_lookup = Box::new(|_| None);
        self
    }

    /// Overrides the environment lookup function (useful for hermetic tests and custom config).
    pub fn with_env_lookup(
        mut self,
        lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.env_lookup = Box::new(lookup);
        self
    }

    /// Returns the keyring service name used by this store.
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    /// Returns the OS keyring account name for `key` (one secret per entry).
    pub fn account_name(&self, key: SecretKey) -> String {
        match &self.account_suffix {
            Some(suffix) => format!("{}.{suffix}", key.as_str()),
            None => key.as_str().to_owned(),
        }
    }

    /// Clears the process-local cache (zeroing cached buffers) without modifying OS keychain.
    pub fn clear_cache(&self) -> Result<(), StorageError> {
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| StorageError::Backend("keyring cache mutex poisoned".to_owned()))?;
        cache.clear();
        Ok(())
    }

    fn lookup_env(&self, key: SecretKey) -> Option<Zeroizing<String>> {
        for var_name in env_vars_for_key(key) {
            if let Some(val) = (self.env_lookup)(var_name)
                && !val.trim().is_empty()
            {
                return Some(Zeroizing::new(val));
            }
        }
        None
    }

    fn get_keychain_cached(
        &self,
        key: SecretKey,
    ) -> Result<Option<Zeroizing<String>>, StorageError> {
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| StorageError::Backend("keyring cache mutex poisoned".to_owned()))?;
        if let Some(cached) = cache.get(&key) {
            return Ok(cached.clone());
        }

        let account = self.account_name(key);
        let loaded = self
            .backend
            .get_password(&self.service_name, &account)?
            .map(Zeroizing::new);
        cache.insert(key, loaded.clone());
        Ok(loaded)
    }

    #[cfg(test)]
    fn with_custom_backend(
        service_name: impl Into<String>,
        backend: Box<dyn KeyringBackend>,
        env_lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            service_name: service_name.into(),
            account_suffix: None,
            backend,
            env_lookup: Box::new(env_lookup),
            cache: Mutex::new(HashMap::new()),
        }
    }
}

impl fmt::Debug for OsKeyringSecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cached_keys = self.cache.lock().map(|m| m.len()).unwrap_or(0);
        f.debug_struct("OsKeyringSecretStore")
            .field("service_name", &self.service_name)
            .field("account_suffix", &self.account_suffix)
            .field("cached_slots", &cached_keys)
            .finish()
    }
}

impl SecretStore for OsKeyringSecretStore {
    fn get_secret(&self, key: SecretKey) -> Result<Option<String>, StorageError> {
        if let Some(env_val) = self.lookup_env(key) {
            return Ok(Some(env_val.as_str().to_owned()));
        }
        Ok(self
            .get_keychain_cached(key)?
            .map(|z| z.as_str().to_owned()))
    }

    fn set_secret(&self, key: SecretKey, value: &str) -> Result<SecretStatus, StorageError> {
        validate_secret_value(value)?;
        let account = self.account_name(key);

        {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| StorageError::Backend("keyring cache mutex poisoned".to_owned()))?;
            self.backend.set_password(&self.service_name, &account, value)?;
            cache.insert(key, Some(Zeroizing::new(value.to_owned())));
        }

        // Reflect effective active status (if an env override is set, report EnvVar;
        // otherwise report Keychain with masked hint).
        self.status(key)
    }

    fn clear_secret(&self, key: SecretKey) -> Result<(), StorageError> {
        let account = self.account_name(key);
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| StorageError::Backend("keyring cache mutex poisoned".to_owned()))?;
        self.backend.delete_password(&self.service_name, &account)?;
        cache.insert(key, None);
        Ok(())
    }

    fn status(&self, key: SecretKey) -> Result<SecretStatus, StorageError> {
        if let Some(env_val) = self.lookup_env(key) {
            return Ok(SecretStatus {
                has_key: true,
                source: SecretSource::EnvVar,
                masked_hint: mask_secret_hint(env_val.as_str()),
            });
        }

        match self.get_keychain_cached(key)? {
            Some(val) => Ok(SecretStatus {
                has_key: true,
                source: SecretSource::Keychain,
                masked_hint: mask_secret_hint(val.as_str()),
            }),
            None => Ok(SecretStatus {
                has_key: false,
                source: SecretSource::None,
                masked_hint: None,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockBackend {
        entries: Mutex<HashMap<(String, String), Zeroizing<String>>>,
        reads: AtomicUsize,
        writes: AtomicUsize,
        deletes: AtomicUsize,
    }

    impl MockBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entries: Mutex::new(HashMap::new()),
                reads: AtomicUsize::new(0),
                writes: AtomicUsize::new(0),
                deletes: AtomicUsize::new(0),
            })
        }
    }

    struct ArcBackend(Arc<MockBackend>);

    impl KeyringBackend for ArcBackend {
        fn get_password(
            &self,
            service: &str,
            account: &str,
        ) -> Result<Option<String>, StorageError> {
            self.0.reads.fetch_add(1, Ordering::Relaxed);
            let map = self.0.entries.lock().unwrap();
            Ok(map
                .get(&(service.to_owned(), account.to_owned()))
                .map(|z| z.as_str().to_owned()))
        }

        fn set_password(
            &self,
            service: &str,
            account: &str,
            value: &str,
        ) -> Result<(), StorageError> {
            self.0.writes.fetch_add(1, Ordering::Relaxed);
            let mut map = self.0.entries.lock().unwrap();
            map.insert(
                (service.to_owned(), account.to_owned()),
                Zeroizing::new(value.to_owned()),
            );
            Ok(())
        }

        fn delete_password(&self, service: &str, account: &str) -> Result<(), StorageError> {
            self.0.deletes.fetch_add(1, Ordering::Relaxed);
            let mut map = self.0.entries.lock().unwrap();
            map.remove(&(service.to_owned(), account.to_owned()));
            Ok(())
        }
    }

    #[test]
    fn in_memory_secret_store_crud_limits_and_debug_redaction() {
        let store = InMemorySecretStore::new();
        assert_eq!(store.get_secret(SecretKey::GeminiApiKey).unwrap(), None);
        assert_eq!(
            store.status(SecretKey::GeminiApiKey).unwrap(),
            SecretStatus {
                has_key: false,
                source: SecretSource::None,
                masked_hint: None,
            }
        );

        let secret = "AIzaSyD-secret-inmemory-token-9xQp";
        let status = store
            .set_secret(SecretKey::GeminiApiKey, secret)
            .expect("set valid secret");
        assert!(status.has_key);
        assert_eq!(status.source, SecretSource::Memory);
        assert_eq!(status.masked_hint.as_deref(), Some("AIza...9xQp"));
        assert_eq!(
            store.get_secret(SecretKey::GeminiApiKey).unwrap().as_deref(),
            Some(secret)
        );

        // Debug must never leak plaintext.
        let debug_out = format!("{store:?}");
        assert!(!debug_out.contains(secret));
        assert!(!debug_out.contains("inmemory-token"));

        // Reject empty and > 1024 byte values; accept exactly 1024 bytes.
        assert!(matches!(
            store.set_secret(SecretKey::GeminiApiKey, "   "),
            Err(StorageError::InvalidInput(_))
        ));
        let exact_max = "k".repeat(MAX_SECRET_BYTES);
        store
            .set_secret(SecretKey::GeminiApiKey, &exact_max)
            .expect("1024 bytes must be accepted");
        let too_long = "k".repeat(MAX_SECRET_BYTES + 1);
        assert!(matches!(
            store.set_secret(SecretKey::GeminiApiKey, &too_long),
            Err(StorageError::InvalidInput(_))
        ));

        store.clear_secret(SecretKey::GeminiApiKey).unwrap();
        assert_eq!(store.get_secret(SecretKey::GeminiApiKey).unwrap(), None);
        // Clearing a missing entry is idempotent.
        store.clear_secret(SecretKey::GeminiApiKey).unwrap();
    }

    #[test]
    fn os_keyring_store_caches_single_read_refreshes_on_write_clear_and_redacts_debug() {
        let backend = MockBackend::new();
        backend.entries.lock().unwrap().insert(
            (KEYRING_SERVICE_NAME.to_owned(), "gemini_api_key".to_owned()),
            Zeroizing::new("AIzaSyD-initial-keychain-val-1111".to_owned()),
        );

        let store = OsKeyringSecretStore::with_custom_backend(
            KEYRING_SERVICE_NAME,
            Box::new(ArcBackend(Arc::clone(&backend))),
            |_| None,
        );

        // Repeated reads + status calls must hit the underlying backend only once.
        assert_eq!(
            store.get_secret(SecretKey::GeminiApiKey).unwrap().as_deref(),
            Some("AIzaSyD-initial-keychain-val-1111")
        );
        assert_eq!(
            store.get_secret(SecretKey::GeminiApiKey).unwrap().as_deref(),
            Some("AIzaSyD-initial-keychain-val-1111")
        );
        let status = store.status(SecretKey::GeminiApiKey).unwrap();
        assert_eq!(status.source, SecretSource::Keychain);
        assert_eq!(status.masked_hint.as_deref(), Some("AIza...1111"));
        assert_eq!(backend.reads.load(Ordering::Relaxed), 1);

        // Debug must never reveal the cached secret.
        let debug_out = format!("{store:?}");
        assert!(!debug_out.contains("initial-keychain-val"));
        assert!(!debug_out.contains("AIzaSyD"));

        // Overwrite updates both backend and cache without extra reads.
        let updated_secret = "AIzaSyD-updated-keychain-val-2222";
        let updated_status = store
            .set_secret(SecretKey::GeminiApiKey, updated_secret)
            .unwrap();
        assert_eq!(updated_status.source, SecretSource::Keychain);
        assert_eq!(updated_status.masked_hint.as_deref(), Some("AIza...2222"));
        assert_eq!(
            store.get_secret(SecretKey::GeminiApiKey).unwrap().as_deref(),
            Some(updated_secret)
        );
        assert_eq!(backend.writes.load(Ordering::Relaxed), 1);
        assert_eq!(backend.reads.load(Ordering::Relaxed), 1);

        // Clear removes from backend and caches `None` so subsequent reads do not re-query.
        store.clear_secret(SecretKey::GeminiApiKey).unwrap();
        assert_eq!(store.get_secret(SecretKey::GeminiApiKey).unwrap(), None);
        assert_eq!(
            store.status(SecretKey::GeminiApiKey).unwrap(),
            SecretStatus {
                has_key: false,
                source: SecretSource::None,
                masked_hint: None,
            }
        );
        assert_eq!(backend.deletes.load(Ordering::Relaxed), 1);
        assert_eq!(backend.reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn env_var_precedence_overrides_keychain_without_writing_to_backend() {
        let backend = MockBackend::new();
        let store_both = OsKeyringSecretStore::with_custom_backend(
            KEYRING_SERVICE_NAME,
            Box::new(ArcBackend(Arc::clone(&backend))),
            |name| match name {
                "FURIFURI_GEMINI_API_KEY" => Some("AIzaSyD-furifuri-override-AAAA".to_owned()),
                "GEMINI_API_KEY" => Some("AIzaSyD-generic-fallback-BBBB".to_owned()),
                _ => None,
            },
        );

        assert_eq!(
            store_both
                .get_secret(SecretKey::GeminiApiKey)
                .unwrap()
                .as_deref(),
            Some("AIzaSyD-furifuri-override-AAAA")
        );
        let status = store_both.status(SecretKey::GeminiApiKey).unwrap();
        assert!(status.has_key);
        assert_eq!(status.source, SecretSource::EnvVar);
        assert_eq!(status.masked_hint.as_deref(), Some("AIza...AAAA"));
        // Env override must neither read nor write the underlying keychain backend.
        assert_eq!(backend.reads.load(Ordering::Relaxed), 0);
        assert_eq!(backend.writes.load(Ordering::Relaxed), 0);
        assert!(backend.entries.lock().unwrap().is_empty());

        // When FURIFURI_GEMINI_API_KEY is empty, fall back to GEMINI_API_KEY.
        let store_fallback = OsKeyringSecretStore::with_custom_backend(
            KEYRING_SERVICE_NAME,
            Box::new(ArcBackend(Arc::clone(&backend))),
            |name| match name {
                "FURIFURI_GEMINI_API_KEY" => Some("   ".to_owned()),
                "GEMINI_API_KEY" => Some("AIzaSyD-generic-fallback-BBBB".to_owned()),
                _ => None,
            },
        );
        assert_eq!(
            store_fallback
                .get_secret(SecretKey::GeminiApiKey)
                .unwrap()
                .as_deref(),
            Some("AIzaSyD-generic-fallback-BBBB")
        );
        assert_eq!(
            store_fallback
                .status(SecretKey::GeminiApiKey)
                .unwrap()
                .masked_hint
                .as_deref(),
            Some("AIza...BBBB")
        );
    }

    #[test]
    fn os_keyring_store_enforces_1024_byte_write_gate_and_maps_no_entry() {
        let backend = MockBackend::new();
        let store = OsKeyringSecretStore::with_custom_backend(
            KEYRING_SERVICE_NAME,
            Box::new(ArcBackend(Arc::clone(&backend))),
            |_| None,
        );

        let oversized = "x".repeat(MAX_SECRET_BYTES + 1);
        assert!(matches!(
            store.set_secret(SecretKey::GeminiApiKey, &oversized),
            Err(StorageError::InvalidInput(_))
        ));
        assert_eq!(backend.writes.load(Ordering::Relaxed), 0);

        // Missing entry maps cleanly to Ok(None).
        assert_eq!(store.get_secret(SecretKey::GeminiApiKey).unwrap(), None);
        assert_eq!(
            map_keyring_err(keyring::Error::NoEntry),
            StorageError::NotFound("no matching OS credential entry".to_owned())
        );
    }

    #[test]
    fn native_keyring_backend_is_configured_on_supported_desktop_platforms() {
        // Entry construction is purely in-memory and does not touch the OS keychain.
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            verify_native_keyring_backend()
                .expect("macOS and Windows builds must resolve to a native keyring backend");
            assert!(is_native_keyring_backend());
        }
    }
}
