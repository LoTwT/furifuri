//! Standalone real OS Keychain / Windows Credential Manager hardware probe.
//!
//! Intended for interactive manual acceptance (e.g. `LO-WINDOWS` Session 1 or local macOS)
//! and never invoked by `cargo test`. Writes to an isolated temporary probe account under
//! service `dev.eruoo.furifuri.probe`, verifies fresh round-trip readback and masked
//! `SecretStatus`, and always cleans up the probe credential before exiting.

use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use furifuri_core::{SecretKey, SecretSource, SecretStore};
use furifuri_storage::{OsKeyringSecretStore, verify_native_keyring_backend};

const PROBE_SERVICE: &str = "dev.eruoo.furifuri.probe";

struct CleanupGuard {
    service: String,
    suffix: String,
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        let cleaner = OsKeyringSecretStore::with_service(self.service.clone())
            .with_account_suffix(self.suffix.clone())
            .without_env_override();
        let _ = cleaner.clear_secret(SecretKey::GeminiApiKey);
    }
}

fn run_probe() -> Result<(), String> {
    verify_native_keyring_backend()
        .map_err(|err| format!("native keyring backend check failed: {err}"))?;

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let suffix = format!("probe-{}-{nonce}", std::process::id());
    let _cleanup = CleanupGuard {
        service: PROBE_SERVICE.to_owned(),
        suffix: suffix.clone(),
    };

    let probe_secret = format!("AIzaSyProbe-{}-{nonce}-Z9xQ", std::process::id());

    let writer = OsKeyringSecretStore::with_service(PROBE_SERVICE)
        .with_account_suffix(&suffix)
        .without_env_override();

    println!(
        "[secret_probe] service={} account={}",
        writer.service_name(),
        writer.account_name(SecretKey::GeminiApiKey)
    );

    // 1. Confirm fresh account starts absent (`Ok(None)`).
    if writer
        .get_secret(SecretKey::GeminiApiKey)
        .map_err(|e| format!("initial read failed: {e}"))?
        .is_some()
    {
        return Err("expected probe account to start empty".to_owned());
    }

    // 2. Write synthetic secret and check returned SecretStatus mask.
    let write_status = writer
        .set_secret(SecretKey::GeminiApiKey, &probe_secret)
        .map_err(|e| format!("set_secret failed: {e}"))?;
    if !write_status.has_key || write_status.source != SecretSource::Keychain {
        return Err(format!("unexpected write status: {write_status:?}"));
    }
    let expected_mask = "AIza...Z9xQ";
    if write_status.masked_hint.as_deref() != Some(expected_mask) {
        return Err(format!(
            "unexpected masked_hint: got {:?}, expected Some({expected_mask:?})",
            write_status.masked_hint
        ));
    }

    // 3. Re-read through a fresh OsKeyringSecretStore instance (cold cache) to verify real OS
    //    persistence rather than in-process cache hit.
    let reader = OsKeyringSecretStore::with_service(PROBE_SERVICE)
        .with_account_suffix(&suffix)
        .without_env_override();
    let roundtripped = reader
        .get_secret(SecretKey::GeminiApiKey)
        .map_err(|e| format!("cold readback failed: {e}"))?
        .ok_or_else(|| "cold readback returned None after set_secret".to_owned())?;
    if roundtripped != probe_secret {
        return Err("cold readback secret did not match written probe secret".to_owned());
    }

    let read_status = reader
        .status(SecretKey::GeminiApiKey)
        .map_err(|e| format!("status check failed: {e}"))?;
    if !read_status.has_key
        || read_status.source != SecretSource::Keychain
        || read_status.masked_hint.as_deref() != Some(expected_mask)
    {
        return Err(format!("unexpected readback status: {read_status:?}"));
    }

    // 4. Delete probe entry and confirm absence from a third fresh instance.
    reader
        .clear_secret(SecretKey::GeminiApiKey)
        .map_err(|e| format!("clear_secret failed: {e}"))?;

    let verifier = OsKeyringSecretStore::with_service(PROBE_SERVICE)
        .with_account_suffix(&suffix)
        .without_env_override();
    if verifier
        .get_secret(SecretKey::GeminiApiKey)
        .map_err(|e| format!("post-delete read failed: {e}"))?
        .is_some()
    {
        return Err("probe credential still present after clear_secret".to_owned());
    }

    println!(
        "[secret_probe] PASS native backend verified, round-trip matched, masked_hint={expected_mask}, cleaned up"
    );
    Ok(())
}

fn main() -> ExitCode {
    match run_probe() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("[secret_probe] FAIL: {err}");
            ExitCode::FAILURE
        }
    }
}
