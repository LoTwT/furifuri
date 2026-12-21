//! Live native runtime host composing `furifuri-storage`, `furifuri-agent`, and
//! `furifuri-core` behind a single unified `BlobStore` (`${dataDir}/blobs`) and shared
//! 30Hz `UiPatchCoalescer`.
//!
//! Threading & lifecycle invariants:
//! - `nsh_core::data_dir()` is ONLY queried on the NSH engine thread (never inside Tokio
//!   worker threads) and cached once per process; pure `cargo test` falls back to a
//!   process-isolated temporary directory.
//! - `UiBridge` and `AgentBridge` share the exact same `Arc<BlobStore>` and
//!   `Arc<Mutex<UiPatchCoalescer>>`.
//! - Background `AgentRuntime` events are filtered strictly by active conversation ownership
//!   before entering the shared `UiPatchCoalescer`, then wake the NSH engine thread via a
//!   capacity-1 coalescing [`DirtySignal`] (`dirty + closed + waker`) throttled to ~30ms
//!   (zero polling timers when idle).
//! - [`AgentHost::shutdown`] enforces a strict `<= 150ms` total deadline, dynamically
//!   allocating remaining budget across turn closure, event pump drain, SQLite shutdown
//!   (`NO_CKPT_ON_CLOSE`), and Tokio runtime teardown, and is idempotent.

use std::collections::HashMap;
use std::fs;
use std::future::Future;
#[cfg(any(debug_assertions, test))]
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use furifuri_agent::{
    AgentError, AgentLlmProvider, AgentRuntime, AgentRuntimeConfig, ApprovalResolution,
    ConnectivityReport, GeminiProvider, InterruptSummary, ToolRegistry, redact_secrets,
};
#[cfg(debug_assertions)]
use furifuri_agent::{MockLlmProvider, MockStep, MockStreamChunk, RecordTurnCheckpointTool};
use furifuri_core::{
    AgentEvent, AppSettings, BlobStore, ConversationStore, ConversationSummary,
    DEFAULT_MAX_BLOB_BYTES, IngestResult, InterruptReason, RunAxis, SecretKey, SecretStatus,
    SecretStore, SessionProjection, SettingsStore, StateAxesSnapshot, TurnFailureKind, TurnInput,
    UiPatchCoalescer, project_agent_event, project_items_to_blocks,
};
use furifuri_storage::{
    InMemorySecretStore, JsonSettingsStore, OsKeyringSecretStore, SqliteConversationStore,
};
#[cfg(debug_assertions)]
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Draft staging grace window for startup orphan blob GC (24 hours).
pub(crate) const BLOB_GC_STAGING_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Total wall-clock deadline enforced by [`AgentHost::shutdown`].
const SHUTDOWN_TOTAL_BUDGET: Duration = Duration::from_millis(150);
/// Upper bound on active turn closure inside `shutdown()` (also used by `delete_conversation`).
const SHUTDOWN_TURN_CLOSE_CAP: Duration = Duration::from_millis(80);
/// Upper bound on event pump drain inside `shutdown()`.
const SHUTDOWN_PUMP_DRAIN_CAP: Duration = Duration::from_millis(15);
/// Minimum budget reserved for downstream SQLite + Tokio teardown when allocating turn/pump budgets.
const SHUTDOWN_POST_TURN_RESERVE: Duration = Duration::from_millis(40);
const SHUTDOWN_POST_PUMP_RESERVE: Duration = Duration::from_millis(30);
/// Upper bound on Tokio runtime `shutdown_timeout`.
const SHUTDOWN_TOKIO_CAP: Duration = Duration::from_millis(50);

/// Per-stage timing diagnostics recorded by [`AgentHost::shutdown`].
#[derive(Debug, Clone, Copy, Default)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct ShutdownTimings {
    pub(crate) turn_ms: f64,
    pub(crate) pump_ms: f64,
    pub(crate) store_ms: f64,
    pub(crate) tokio_ms: f64,
    pub(crate) total_ms: f64,
}

/// Capacity-1 coalescing wakeup primitive (`dirty + closed + waker`) driving the NSH engine
/// thread's `spawn` patch-delivery task without an unbounded queue or idle polling timer.
pub(crate) struct DirtySignal {
    inner: Mutex<DirtySignalState>,
}

struct DirtySignalState {
    dirty: bool,
    closed: bool,
    waker: Option<Waker>,
}

impl DirtySignal {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(DirtySignalState {
                dirty: false,
                closed: false,
                waker: None,
            }),
        }
    }

    /// Marks the signal dirty and wakes any waiting engine task. Repeated calls before the
    /// task polls coalesce into a single wakeup.
    pub(crate) fn notify(&self) {
        let waker = {
            let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if state.closed {
                return;
            }
            state.dirty = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Permanently closes the signal and wakes any waiting task so it exits immediately.
    pub(crate) fn close(&self) {
        let waker = {
            let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            state.closed = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Returns `true` once [`Self::close`] has been invoked.
    pub(crate) fn is_closed(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .closed
    }

    /// Resolves to `true` when dirty patches are ready to flush, or `false` once closed.
    pub(crate) fn wait(self: &Arc<Self>) -> WaitDirtyFuture {
        WaitDirtyFuture {
            signal: Arc::clone(self),
        }
    }
}

pub(crate) struct WaitDirtyFuture {
    signal: Arc<DirtySignal>,
}

impl Future for WaitDirtyFuture {
    type Output = bool;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.signal.inner.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return Poll::Ready(false);
        }
        if state.dirty {
            state.dirty = false;
            return Poll::Ready(true);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[cfg(any(debug_assertions, test))]
#[derive(Debug, Clone)]
struct OverrideDataDir {
    path: PathBuf,
    cleanup_owned: bool,
}

static ACTIVE_PATCH_SIGNAL: Mutex<Option<Arc<DirtySignal>>> = Mutex::new(None);
/// Cached `(data_dir, has_native_data_dir)` captured once on the NSH engine thread.
static CACHED_DATA_DIR: Mutex<Option<(PathBuf, bool)>> = Mutex::new(None);
#[cfg(any(debug_assertions, test))]
static OVERRIDE_DATA_DIR: Mutex<Option<OverrideDataDir>> = Mutex::new(None);
static SHARED_COALESCER: OnceLock<Arc<Mutex<UiPatchCoalescer>>> = OnceLock::new();
static SHARED_BLOB_STORE: Mutex<Option<Arc<BlobStore>>> = Mutex::new(None);
static HOST_SLOT: Mutex<Option<Arc<AgentHost>>> = Mutex::new(None);
#[cfg(test)]
static LAST_SHUTDOWN_TIMINGS: Mutex<Option<ShutdownTimings>> = Mutex::new(None);
static GLOBAL_NONCE: AtomicU64 = AtomicU64::new(1);

/// Resolved data directory plus host-provenance flags captured on the NSH engine thread.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedDataDir {
    pub(crate) path: PathBuf,
    pub(crate) has_native_data_dir: bool,
    pub(crate) is_override: bool,
}

/// Installs the active engine-thread [`DirtySignal`] used by the background event pump.
pub(crate) fn install_patch_signal(signal: Arc<DirtySignal>) {
    let mut slot = ACTIVE_PATCH_SIGNAL
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    *slot = Some(signal);
}

/// Clears the global patch signal slot only if it still points to `signal`.
pub(crate) fn clear_patch_signal_if_matches(signal: &Arc<DirtySignal>) {
    let mut slot = ACTIVE_PATCH_SIGNAL
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, signal)) {
        *slot = None;
    }
}

/// Clears and returns any active patch signal so shutdown can close it immediately.
pub(crate) fn take_active_patch_signal() -> Option<Arc<DirtySignal>> {
    ACTIVE_PATCH_SIGNAL
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
}

/// Wakes the active engine-thread patch pump if any subscriber is attached.
pub(crate) fn notify_patch_signal() {
    let signal = ACTIVE_PATCH_SIGNAL
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if let Some(sig) = signal {
        sig.notify();
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Captures `nsh_core::data_dir()` strictly on the calling (NSH engine) thread and caches both
/// the resolved directory and whether the host supplied a native `data_dir` (`true` in desktop
/// `nsh dev` / `nsh run` / packaged builds; `false` in headless `nsh test` and `cargo test`).
///
/// MUST NEVER be called from a Tokio background thread.
pub(crate) fn capture_data_dir_on_engine_thread() -> ResolvedDataDir {
    #[cfg(any(debug_assertions, test))]
    if let Some(overridden) = OVERRIDE_DATA_DIR
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        return ResolvedDataDir {
            path: overridden.path,
            has_native_data_dir: false,
            is_override: true,
        };
    }

    let mut cached = CACHED_DATA_DIR.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((dir, has_native)) = cached.as_ref() {
        return ResolvedDataDir {
            path: dir.clone(),
            has_native_data_dir: *has_native,
            is_override: false,
        };
    }

    let (resolved, has_native_data_dir) = match nsh_core::data_dir() {
        Some(dir) => (dir, true),
        None => (
            std::env::temp_dir().join(format!("furifuri-data-{}", std::process::id())),
            false,
        ),
    };
    let _ = fs::create_dir_all(&resolved);
    *cached = Some((resolved.clone(), has_native_data_dir));
    ResolvedDataDir {
        path: resolved,
        has_native_data_dir,
        is_override: false,
    }
}

/// Decides whether the default [`AgentHost`] must use [`InMemorySecretStore`] rather than
/// [`OsKeyringSecretStore`] so headless `nsh test`, `cargo test`, and overridden mock runs
/// never trigger OS Keychain prompts or touch production credentials.
fn should_use_in_memory_secret_store(
    is_test_cfg: bool,
    has_native_data_dir: bool,
    is_override: bool,
) -> bool {
    is_test_cfg || !has_native_data_dir || is_override
}

fn build_default_secret_store_for(
    is_test_cfg: bool,
    has_native_data_dir: bool,
    is_override: bool,
) -> Arc<dyn SecretStore> {
    if should_use_in_memory_secret_store(is_test_cfg, has_native_data_dir, is_override) {
        Arc::new(InMemorySecretStore::new())
    } else {
        Arc::new(OsKeyringSecretStore::new())
    }
}

/// Returns the process-wide shared `UiPatchCoalescer` used by both `UiBridge` and `AgentBridge`.
pub(crate) fn shared_coalescer() -> Arc<Mutex<UiPatchCoalescer>> {
    Arc::clone(SHARED_COALESCER.get_or_init(|| Arc::new(Mutex::new(UiPatchCoalescer::default()))))
}

/// Returns the process-wide shared `BlobStore` rooted at `${dataDir}/blobs`, used by both
/// `UiBridge` and `AgentBridge`. Must be first initialized on the engine thread.
pub(crate) fn shared_blob_store() -> Arc<BlobStore> {
    {
        let guard = SHARED_BLOB_STORE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(store) = guard.as_ref() {
            return Arc::clone(store);
        }
    }

    let resolved = capture_data_dir_on_engine_thread();
    let blobs_dir = resolved.path.join("blobs");
    let store = Arc::new(
        BlobStore::open(blobs_dir.clone())
            .unwrap_or_else(|_| BlobStore::new(blobs_dir, DEFAULT_MAX_BLOB_BYTES)),
    );

    let mut guard = SHARED_BLOB_STORE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Arc::clone(existing);
    }
    *guard = Some(Arc::clone(&store));
    store
}

#[cfg(any(debug_assertions, test))]
fn replace_shared_blob_store(store: Arc<BlobStore>) {
    let mut guard = SHARED_BLOB_STORE.lock().unwrap_or_else(|p| p.into_inner());
    *guard = Some(store);
}

/// Returns the active [`AgentHost`], lazily initializing it on the calling (engine) thread.
pub(crate) fn ensure_host() -> Result<Arc<AgentHost>, String> {
    {
        let guard = HOST_SLOT.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(host) = guard.as_ref() {
            return Ok(Arc::clone(host));
        }
    }

    let resolved = capture_data_dir_on_engine_thread();
    let blobs = shared_blob_store();
    let coalescer = shared_coalescer();
    let created = Arc::new(AgentHost::open_default(resolved, blobs, coalescer)?);

    let mut guard = HOST_SLOT.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = guard.as_ref().map(Arc::clone) {
        // Another caller initialized first; shut down the redundant instance cleanly.
        drop(guard);
        created.shutdown();
        return Ok(existing);
    }
    *guard = Some(Arc::clone(&created));
    Ok(created)
}

/// Shuts down and clears the active global [`AgentHost`] within the `<= 150ms` budget.
/// Idempotent and panic-free.
pub(crate) fn shutdown_global_host() -> bool {
    if let Some(sig) = take_active_patch_signal() {
        sig.close();
    }
    let host = HOST_SLOT
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(host) = host {
        let timings = host.shutdown();
        #[cfg(test)]
        {
            *LAST_SHUTDOWN_TIMINGS
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(timings);
        }
        let _ = timings;
    }
    true
}

#[cfg(test)]
pub(crate) fn last_shutdown_timings() -> Option<ShutdownTimings> {
    *LAST_SHUTDOWN_TIMINGS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

struct ProjectionRoutingState {
    active_conversation_id: String,
    turn_to_conversation: HashMap<String, String>,
    seq_cursor: u64,
}

/// Live composition of SQLite storage, JSON settings, secret store, shared `BlobStore`,
/// shared `UiPatchCoalescer`, dedicated Tokio runtime, and `AgentRuntime`.
pub(crate) struct AgentHost {
    store: Arc<SqliteConversationStore>,
    settings: Arc<JsonSettingsStore>,
    secrets: Arc<dyn SecretStore>,
    blobs: Arc<BlobStore>,
    coalescer: Arc<Mutex<UiPatchCoalescer>>,
    runtime: AgentRuntime,
    routing: Arc<Mutex<ProjectionRoutingState>>,
    shutdown_token: CancellationToken,
    tokio_rt: Mutex<Option<tokio::runtime::Runtime>>,
    event_pump_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    next_nonce: AtomicU64,
}

impl AgentHost {
    /// Opens the default [`AgentHost`] backed by SQLite WAL, JSON settings, `GeminiProvider`,
    /// `ToolRegistry::with_builtin_tools()`, and an appropriate [`SecretStore`] (`OsKeyringSecretStore`
    /// only when running with a native host `data_dir` outside `cfg(test)` and test overrides;
    /// otherwise `InMemorySecretStore` so headless `nsh test` / `cargo test` never touch OS Keychain).
    pub(crate) fn open_default(
        resolved: ResolvedDataDir,
        blobs: Arc<BlobStore>,
        coalescer: Arc<Mutex<UiPatchCoalescer>>,
    ) -> Result<Self, String> {
        let provider: Arc<dyn AgentLlmProvider> =
            Arc::new(GeminiProvider::new().with_blob_store(Arc::clone(&blobs)));
        let secrets = build_default_secret_store_for(
            cfg!(test),
            resolved.has_native_data_dir,
            resolved.is_override,
        );

        Self::open_with_components(
            resolved.path,
            blobs,
            coalescer,
            secrets,
            provider,
            ToolRegistry::with_builtin_tools(),
            None,
            BLOB_GC_STAGING_GRACE,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_with_components(
        data_dir: PathBuf,
        blobs: Arc<BlobStore>,
        coalescer: Arc<Mutex<UiPatchCoalescer>>,
        secrets: Arc<dyn SecretStore>,
        provider: Arc<dyn AgentLlmProvider>,
        tools: ToolRegistry,
        system_instruction: Option<String>,
        blob_gc_grace: Duration,
    ) -> Result<Self, String> {
        fs::create_dir_all(&data_dir).map_err(|err| {
            format!(
                "failed to create data_dir `{}`: {err}",
                data_dir.display()
            )
        })?;

        let sqlite_path = data_dir.join("furifuri.sqlite");
        let store = Arc::new(
            SqliteConversationStore::open(&sqlite_path)
                .map_err(|err| format!("failed to open SQLite store: {err}"))?,
        );

        // Startup self-healing: close any turns left in Running after a hard crash.
        let now_ms = now_unix_ms();
        let _ = store.recover_in_flight_turns(now_ms);

        // Safe orphan blob reclamation (preserves referenced blobs and recent drafts).
        if let Ok(referenced) = store.list_referenced_blob_ids() {
            let _ = blobs.gc_unreferenced(&referenced, blob_gc_grace, SystemTime::now());
        }

        let settings_store = Arc::new(JsonSettingsStore::new(data_dir.join("settings.json")));
        let mut settings = settings_store.load_settings().unwrap_or_default();

        // Resolve or bootstrap the initial active conversation.
        let active_conversation_id = resolve_or_create_active_conversation(
            store.as_ref(),
            settings_store.as_ref(),
            &mut settings,
            now_ms,
        )?;

        // Hydrate the shared UiPatchCoalescer with persisted history for the active conversation.
        let initial_items = if active_conversation_id.is_empty() {
            Vec::new()
        } else {
            store.list_items(&active_conversation_id).unwrap_or_default()
        };
        let initial_blocks = project_items_to_blocks(&initial_items);
        {
            let mut guard = coalescer.lock().unwrap_or_else(|p| p.into_inner());
            guard.hydrate_conversation(
                active_conversation_id.clone(),
                initial_blocks,
                StateAxesSnapshot::default(),
            );
        }

        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("furifuri-agent-rt")
            .build()
            .map_err(|err| format!("failed to build Tokio runtime: {err}"))?;

        let runtime_config = AgentRuntimeConfig {
            event_channel_capacity: 2048,
            system_instruction,
            ..AgentRuntimeConfig::default()
        };

        let runtime = AgentRuntime::new(
            Arc::clone(&store) as Arc<dyn ConversationStore>,
            Arc::clone(&settings_store) as Arc<dyn SettingsStore>,
            Arc::clone(&secrets),
            Arc::clone(&blobs),
            provider,
            Arc::new(tools),
            runtime_config,
        );

        let routing = Arc::new(Mutex::new(ProjectionRoutingState {
            active_conversation_id,
            turn_to_conversation: HashMap::new(),
            seq_cursor: 0,
        }));

        let shutdown_token = CancellationToken::new();
        let event_rx = runtime.subscribe_events();
        let pump_handle = tokio_rt.spawn(run_event_pump(
            event_rx,
            Arc::clone(&coalescer),
            Arc::clone(&routing),
            Arc::clone(&store),
            shutdown_token.clone(),
        ));

        Ok(Self {
            store,
            settings: settings_store,
            secrets,
            blobs,
            coalescer,
            runtime,
            routing,
            shutdown_token,
            tokio_rt: Mutex::new(Some(tokio_rt)),
            event_pump_handle: Mutex::new(Some(pump_handle)),
            next_nonce: AtomicU64::new(1),
        })
    }

    pub(crate) fn blobs(&self) -> &Arc<BlobStore> {
        &self.blobs
    }

    #[cfg(test)]
    pub(crate) fn store(&self) -> &Arc<SqliteConversationStore> {
        &self.store
    }

    fn alloc_id(&self, prefix: &str) -> String {
        let nonce = self.next_nonce.fetch_add(1, Ordering::Relaxed);
        let global = GLOBAL_NONCE.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{nonce}-{global}", now_unix_ms())
    }

    /// Runs an async future on this host's dedicated Tokio runtime without panicking even if
    /// invoked from a caller thread that already has a Tokio runtime context.
    fn block_on<F, T>(&self, fut: F) -> Result<T, String>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let handle = {
            let guard = self.tokio_rt.lock().unwrap_or_else(|p| p.into_inner());
            let Some(rt) = guard.as_ref() else {
                return Err("agent runtime has been shut down".to_owned());
            };
            rt.handle().clone()
        };

        if tokio::runtime::Handle::try_current().is_ok() {
            let (tx, rx) = mpsc::sync_channel(1);
            handle.spawn(async move {
                let res = fut.await;
                let _ = tx.send(res);
            });
            rx.recv()
                .map_err(|_| "agent runtime task cancelled before completion".to_owned())
        } else {
            Ok(handle.block_on(fut))
        }
    }

    pub(crate) fn get_settings(&self) -> AppSettings {
        let mut loaded = self.settings.load_settings().unwrap_or_default();
        let active = self
            .routing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active_conversation_id
            .clone();
        if !active.is_empty() {
            loaded.active_conversation_id = Some(active);
        }
        loaded
    }

    pub(crate) fn save_settings(&self, settings: AppSettings) -> Result<AppSettings, String> {
        self.settings
            .save_settings(&settings)
            .map_err(|err| format!("failed to save settings: {err}"))?;
        Ok(settings)
    }

    pub(crate) fn set_api_key(&self, api_key: &str) -> Result<SecretStatus, String> {
        self.secrets
            .set_secret(SecretKey::GeminiApiKey, api_key)
            .map_err(|err| redact_secrets(&err.to_string(), &[api_key]))
    }

    pub(crate) fn clear_api_key(&self) -> SecretStatus {
        let _ = self.secrets.clear_secret(SecretKey::GeminiApiKey);
        self.get_secret_status()
    }

    pub(crate) fn get_secret_status(&self) -> SecretStatus {
        self.secrets
            .status(SecretKey::GeminiApiKey)
            .unwrap_or_default()
    }

    /// Runs `AgentRuntime::test_connectivity` on the background Tokio runtime and awaits the
    /// result asynchronously without blocking the NSH engine / QuickJS thread.
    pub(crate) async fn test_connectivity_async(
        self: Arc<Self>,
        model: Option<String>,
    ) -> ConnectivityReport {
        let settings = self.get_settings();
        let fallback_model = model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(settings.provider.primary_model.as_str())
            .to_owned();
        let fallback_provider = settings.provider.provider_id.clone();
        let fallback_endpoint = settings.provider.api_base_url.clone();
        let fallback_proxy =
            !settings.provider.force_direct && settings.provider.proxy_url.is_some();

        let handle = {
            let guard = self.tokio_rt.lock().unwrap_or_else(|p| p.into_inner());
            match guard.as_ref() {
                Some(rt) => rt.handle().clone(),
                None => {
                    return ConnectivityReport {
                        ok: false,
                        provider_id: fallback_provider,
                        model: fallback_model,
                        latency_ms: 0,
                        endpoint: fallback_endpoint,
                        used_proxy: fallback_proxy,
                        error_kind: Some(TurnFailureKind::Cancelled),
                        message: "Agent runtime has been shut down".to_owned(),
                    };
                }
            }
        };

        let (tx, rx) = tokio::sync::oneshot::channel();
        let runtime = self.runtime.clone();
        let cancel_token = self.shutdown_token.child_token();
        handle.spawn(async move {
            let res = runtime.test_connectivity(model, cancel_token).await;
            let _ = tx.send(res);
        });

        match rx.await {
            Ok(Ok(report)) => report,
            Ok(Err(err)) => {
                let api_key = self
                    .secrets
                    .get_secret(SecretKey::GeminiApiKey)
                    .ok()
                    .flatten();
                let sanitized = match api_key.as_deref() {
                    Some(secret) => redact_secrets(&err.to_string(), &[secret]),
                    None => err.to_string(),
                };
                ConnectivityReport {
                    ok: false,
                    provider_id: fallback_provider,
                    model: fallback_model,
                    latency_ms: 0,
                    endpoint: fallback_endpoint,
                    used_proxy: fallback_proxy,
                    error_kind: Some(err.failure_kind()),
                    message: sanitized,
                }
            }
            Err(_) => ConnectivityReport {
                ok: false,
                provider_id: fallback_provider,
                model: fallback_model,
                latency_ms: 0,
                endpoint: fallback_endpoint,
                used_proxy: fallback_proxy,
                error_kind: Some(TurnFailureKind::Cancelled),
                message: "Connectivity probe cancelled".to_owned(),
            },
        }
    }

    pub(crate) fn list_conversations(&self, include_archived: bool) -> Vec<ConversationSummary> {
        self.store
            .list_conversations(include_archived)
            .unwrap_or_default()
    }

    pub(crate) fn create_conversation(&self, title: Option<String>) -> Result<ConversationSummary, String> {
        let id = self.alloc_id("conv");
        let resolved_title = title
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "New Chat".to_owned());
        let now_ms = now_unix_ms();
        let summary = self
            .store
            .create_conversation(&id, &resolved_title, now_ms)
            .map_err(|err| format!("failed to create conversation: {err}"))?;

        self.hydrate_active_conversation(&id, Vec::new());
        self.persist_active_conversation_id(Some(id));
        Ok(summary)
    }

    pub(crate) fn rename_conversation(
        &self,
        conversation_id: &str,
        title: &str,
    ) -> Result<ConversationSummary, String> {
        let trimmed = title.trim();
        let now_ms = now_unix_ms();
        self.store
            .rename_conversation(conversation_id, trimmed, now_ms)
            .map_err(|err| err.to_string())
    }

    pub(crate) fn switch_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<SessionProjection, String> {
        let Some(record) = self
            .store
            .get_conversation(conversation_id)
            .map_err(|err| err.to_string())?
        else {
            return Err(format!("conversation not found: {conversation_id}"));
        };

        let blocks = project_items_to_blocks(&record.items);
        let projection = self.hydrate_active_conversation(conversation_id, blocks);
        self.persist_active_conversation_id(Some(conversation_id.to_owned()));
        Ok(projection)
    }

    pub(crate) fn delete_conversation(&self, conversation_id: &str) -> bool {
        // Stop any active foreground turn in the target conversation before deleting it.
        if self.runtime.active_turn_id(conversation_id).is_some() {
            let rt = self.runtime.clone();
            let cid = conversation_id.to_owned();
            let _ = self.block_on(async move {
                let _ = tokio::time::timeout(
                    SHUTDOWN_TURN_CLOSE_CAP,
                    rt.interrupt_turn(&cid, InterruptReason::UserCancel),
                )
                .await;
            });
        }

        let removed = self
            .store
            .delete_conversation(conversation_id)
            .unwrap_or(false);
        if !removed {
            return false;
        }

        let was_active = {
            let mut r = self.routing.lock().unwrap_or_else(|p| p.into_inner());
            r.turn_to_conversation
                .retain(|_, cid| cid != conversation_id);
            r.active_conversation_id == conversation_id
        };

        if was_active {
            let remaining = self.store.list_conversations(false).unwrap_or_default();
            if let Some(next) = remaining.first() {
                let items = self.store.list_items(&next.id).unwrap_or_default();
                let blocks = project_items_to_blocks(&items);
                self.hydrate_active_conversation(&next.id, blocks);
                self.persist_active_conversation_id(Some(next.id.clone()));
            } else {
                self.hydrate_active_conversation("", Vec::new());
                self.persist_active_conversation_id(None);
            }
        }

        true
    }

    pub(crate) fn send_turn(
        &self,
        requested_conversation_id: Option<String>,
        mut input: TurnInput,
    ) -> Result<(String, String, u64), String> {
        let conv_id = match requested_conversation_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        {
            Some(explicit) => {
                if self
                    .store
                    .get_conversation(&explicit)
                    .map_err(|err| err.to_string())?
                    .is_none()
                {
                    return Err(format!("conversation not found: {explicit}"));
                }
                explicit
            }
            None => {
                let current = self
                    .routing
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .active_conversation_id
                    .clone();
                if current.is_empty()
                    || self
                        .store
                        .get_conversation(&current)
                        .ok()
                        .flatten()
                        .is_none()
                {
                    let created = self.create_conversation(None)?;
                    created.id
                } else {
                    current
                }
            }
        };

        let turn_id = input
            .client_turn_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.alloc_id("turn"));
        input.client_turn_id = Some(turn_id.clone());

        // Pre-register `(turn_id -> conversation_id)` BEFORE invoking `AgentRuntime::send_turn`
        // so the background event pump immediately knows ownership when `TurnStarted` arrives.
        {
            let mut r = self.routing.lock().unwrap_or_else(|p| p.into_inner());
            r.turn_to_conversation
                .insert(turn_id.clone(), conv_id.clone());
        }

        let runtime = self.runtime.clone();
        let conv_for_rt = conv_id.clone();
        let res = self.block_on(async move { runtime.send_turn(conv_for_rt, input).await })?;
        match res {
            Ok(handle) => {
                let epoch = self
                    .coalescer
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get_snapshot()
                    .epoch;
                Ok((handle.conversation_id, handle.turn_id, epoch))
            }
            Err(err) => {
                self.routing
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .turn_to_conversation
                    .remove(&turn_id);
                Err(err.to_string())
            }
        }
    }

    pub(crate) fn interrupt_turn(
        &self,
        conversation_id: Option<String>,
        requested_turn_id: Option<String>,
        reason: InterruptReason,
    ) -> InterruptSummary {
        let conv_id = conversation_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                self.routing
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .active_conversation_id
                    .clone()
            });

        if conv_id.is_empty() {
            return InterruptSummary {
                interrupted: false,
                turn_id: None,
                synthetic_tool_results: 0,
                closed_approvals: 0,
                closure: None,
            };
        }

        let requested = requested_turn_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let active_turn = self.runtime.active_turn_id(&conv_id);
        match (requested.as_deref(), active_turn.as_deref()) {
            (Some(req), Some(act)) if req == act => {}
            (Some(_), _) => {
                // Strict guard: never interrupt a different active turn when a specific
                // `turn_id` was requested and does not match.
                return InterruptSummary {
                    interrupted: false,
                    turn_id: None,
                    synthetic_tool_results: 0,
                    closed_approvals: 0,
                    closure: None,
                };
            }
            (None, Some(_)) => {}
            (None, None) => {
                return InterruptSummary {
                    interrupted: false,
                    turn_id: None,
                    synthetic_tool_results: 0,
                    closed_approvals: 0,
                    closure: None,
                };
            }
        }

        let runtime = self.runtime.clone();
        match self.block_on(async move { runtime.interrupt_turn(&conv_id, reason).await }) {
            Ok(Ok(summary)) => summary,
            _ => InterruptSummary {
                interrupted: false,
                turn_id: None,
                synthetic_tool_results: 0,
                closed_approvals: 0,
                closure: None,
            },
        }
    }

    pub(crate) fn resolve_approval(
        &self,
        request_id: &str,
        approved: bool,
        reason: Option<String>,
    ) -> Result<ApprovalResolution, AgentError> {
        self.runtime.resolve_approval(request_id, approved, reason)
    }

    /// Gracefully closes active turns, drains SQLite, and shuts down the Tokio runtime
    /// dynamically within a single shared `150ms` deadline. Idempotent and panic-free.
    pub(crate) fn shutdown(&self) -> ShutdownTimings {
        let shutdown_start = Instant::now();
        let deadline = shutdown_start + SHUTDOWN_TOTAL_BUDGET;
        let remaining = || deadline.saturating_duration_since(Instant::now());

        self.shutdown_token.cancel();

        // 1 & 2. Cancel active turns & background tasks, then drain the event pump, dynamically
        // capping each stage from the remaining deadline budget so SQLite and Tokio are never
        // starved by fixed reservations.
        let runtime = self.runtime.clone();
        let pump_handle = self
            .event_pump_handle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();

        let (turn_dur, pump_dur) = self
            .block_on(async move {
                let turn_budget = deadline
                    .saturating_duration_since(Instant::now())
                    .saturating_sub(SHUTDOWN_POST_TURN_RESERVE)
                    .min(SHUTDOWN_TURN_CLOSE_CAP);
                let turn_start = Instant::now();
                let _ = tokio::time::timeout(turn_budget, runtime.shutdown()).await;
                let turn_elapsed = turn_start.elapsed();

                let pump_start = Instant::now();
                if let Some(handle) = pump_handle {
                    let pump_budget = deadline
                        .saturating_duration_since(Instant::now())
                        .saturating_sub(SHUTDOWN_POST_PUMP_RESERVE)
                        .min(SHUTDOWN_PUMP_DRAIN_CAP);
                    let _ = tokio::time::timeout(pump_budget, handle).await;
                }
                let pump_elapsed = pump_start.elapsed();
                (turn_elapsed, pump_elapsed)
            })
            .unwrap_or((Duration::ZERO, Duration::ZERO));

        // 3. Drain SQLite writer thread and close connections (NO_CKPT_ON_CLOSE avoids exit fsync).
        let store_start = Instant::now();
        let _ = self.store.shutdown();
        let store_dur = store_start.elapsed();

        // 4. Shut down dedicated Tokio runtime using only the remaining budget (capped at 50ms).
        let tokio_start = Instant::now();
        let rt = self
            .tokio_rt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(rt) = rt {
            let tokio_budget = remaining().min(SHUTDOWN_TOKIO_CAP);
            rt.shutdown_timeout(tokio_budget);
        }
        let tokio_dur = tokio_start.elapsed();

        ShutdownTimings {
            turn_ms: turn_dur.as_secs_f64() * 1000.0,
            pump_ms: pump_dur.as_secs_f64() * 1000.0,
            store_ms: store_dur.as_secs_f64() * 1000.0,
            tokio_ms: tokio_dur.as_secs_f64() * 1000.0,
            total_ms: shutdown_start.elapsed().as_secs_f64() * 1000.0,
        }
    }

    fn hydrate_active_conversation(
        &self,
        conversation_id: &str,
        blocks: Vec<furifuri_core::BlockSnapshot>,
    ) -> SessionProjection {
        let mut axes = self.runtime.state_axes();
        if conversation_id.is_empty() || self.runtime.active_turn_id(conversation_id).is_none() {
            axes.run = RunAxis::Idle;
        }

        // Always lock `routing` BEFORE `coalescer` to match `ingest_routed_event` lock order
        // and guarantee zero cross-conversation event leakage across switches.
        let mut r = self.routing.lock().unwrap_or_else(|p| p.into_inner());
        r.active_conversation_id = conversation_id.to_owned();
        r.seq_cursor = 0;

        let mut c = self.coalescer.lock().unwrap_or_else(|p| p.into_inner());
        c.hydrate_conversation(conversation_id.to_owned(), blocks, axes)
    }

    fn persist_active_conversation_id(&self, active_id: Option<String>) {
        let mut current = self.settings.load_settings().unwrap_or_default();
        if current.active_conversation_id != active_id {
            current.active_conversation_id = active_id;
            let _ = self.settings.save_settings(&current);
        }
    }
}

fn resolve_or_create_active_conversation(
    store: &SqliteConversationStore,
    settings_store: &JsonSettingsStore,
    settings: &mut AppSettings,
    now_ms: u64,
) -> Result<String, String> {
    if let Some(existing_id) = settings
        .active_conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && store
            .get_conversation(existing_id)
            .ok()
            .flatten()
            .is_some()
    {
        return Ok(existing_id.to_owned());
    }

    let existing = store.list_conversations(false).unwrap_or_default();
    if let Some(first) = existing.first() {
        settings.active_conversation_id = Some(first.id.clone());
        let _ = settings_store.save_settings(settings);
        return Ok(first.id.clone());
    }

    let nonce = GLOBAL_NONCE.fetch_add(1, Ordering::Relaxed);
    let initial_id = format!("conv-{now_ms}-{nonce}");
    store
        .create_conversation(&initial_id, "New Chat", now_ms)
        .map_err(|err| format!("failed to bootstrap initial conversation: {err}"))?;
    settings.active_conversation_id = Some(initial_id.clone());
    let _ = settings_store.save_settings(settings);
    Ok(initial_id)
}

fn is_immediate_flush_event(ev: &AgentEvent) -> bool {
    matches!(
        ev,
        AgentEvent::TurnCompleted { .. }
            | AgentEvent::TurnInterrupted { .. }
            | AgentEvent::TurnFailed { .. }
            | AgentEvent::ApprovalRequested { .. }
            | AgentEvent::ApprovalResolved { .. }
    )
}

fn coalescer_has_pending(coalescer: &Arc<Mutex<UiPatchCoalescer>>) -> bool {
    coalescer
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .pending_op_count()
        > 0
}

fn ingest_routed_event(
    ev: &AgentEvent,
    coalescer: &Arc<Mutex<UiPatchCoalescer>>,
    routing: &Arc<Mutex<ProjectionRoutingState>>,
    store: &Arc<SqliteConversationStore>,
) -> (bool, u64) {
    let turn_id = ev.turn_id();
    let fallback_conv = if !turn_id.is_empty() {
        let known = {
            let r = routing.lock().unwrap_or_else(|p| p.into_inner());
            r.turn_to_conversation.get(turn_id).cloned()
        };
        match known {
            Some(c) => Some(c),
            None => store
                .get_turn(turn_id)
                .ok()
                .flatten()
                .map(|t| t.conversation_id),
        }
    } else {
        None
    };

    let mut r = routing.lock().unwrap_or_else(|p| p.into_inner());
    if !turn_id.is_empty() {
        if let Some(conv) = fallback_conv {
            r.turn_to_conversation
                .entry(turn_id.to_owned())
                .or_insert(conv);
        }
        let owner = r.turn_to_conversation.get(turn_id).map(String::as_str);
        if owner != Some(r.active_conversation_id.as_str()) {
            return (false, furifuri_core::DEFAULT_COALESCE_WINDOW_MS);
        }
    }

    let stream_events = project_agent_event(ev, &mut r.seq_cursor);
    if stream_events.is_empty() {
        return (false, furifuri_core::DEFAULT_COALESCE_WINDOW_MS);
    }

    let mut c = coalescer.lock().unwrap_or_else(|p| p.into_inner());
    let now_ms = now_unix_ms();
    let mut accepted_any = false;
    for se in stream_events {
        if matches!(c.ingest(se, now_ms), IngestResult::Accepted { .. }) {
            accepted_any = true;
        }
    }
    (accepted_any, c.config().window_ms)
}

async fn run_event_pump(
    mut event_rx: broadcast::Receiver<AgentEvent>,
    coalescer: Arc<Mutex<UiPatchCoalescer>>,
    routing: Arc<Mutex<ProjectionRoutingState>>,
    store: Arc<SqliteConversationStore>,
    shutdown: CancellationToken,
) {
    let mut last_notified: Option<tokio::time::Instant> = None;
    let mut pending_deadline: Option<tokio::time::Instant> = None;

    loop {
        enum Wake {
            Shutdown,
            Event(Box<Result<AgentEvent, broadcast::error::RecvError>>),
            FlushTimer,
        }

        let wake = match pending_deadline {
            None => {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => Wake::Shutdown,
                    res = event_rx.recv() => Wake::Event(Box::new(res)),
                }
            }
            Some(deadline) => {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => Wake::Shutdown,
                    _ = tokio::time::sleep_until(deadline) => Wake::FlushTimer,
                    res = event_rx.recv() => Wake::Event(Box::new(res)),
                }
            }
        };

        match wake {
            Wake::Shutdown => {
                while let Ok(ev) = event_rx.try_recv() {
                    ingest_routed_event(&ev, &coalescer, &routing, &store);
                }
                if coalescer_has_pending(&coalescer) {
                    notify_patch_signal();
                }
                break;
            }
            Wake::FlushTimer => {
                pending_deadline = None;
                if coalescer_has_pending(&coalescer) {
                    notify_patch_signal();
                    last_notified = Some(tokio::time::Instant::now());
                }
            }
            Wake::Event(boxed) => match *boxed {
                Ok(ev) => {
                    let immediate = is_immediate_flush_event(&ev);
                    let (accepted_any, window_ms) =
                        ingest_routed_event(&ev, &coalescer, &routing, &store);
                    if !accepted_any {
                        continue;
                    }
                    let now = tokio::time::Instant::now();
                    let window = Duration::from_millis(window_ms);
                    let due_now = immediate
                        || match last_notified {
                            None => true,
                            Some(prev) => now.saturating_duration_since(prev) >= window,
                        };
                    if due_now {
                        notify_patch_signal();
                        last_notified = Some(now);
                        pending_deadline = None;
                    } else if pending_deadline.is_none() {
                        let base = last_notified.unwrap_or(now);
                        pending_deadline = Some(base + window);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    if coalescer_has_pending(&coalescer) {
                        notify_patch_signal();
                    }
                    break;
                }
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Debug-only isolated Mock Runtime hook (disabled in release builds)
// ---------------------------------------------------------------------------

#[cfg(any(debug_assertions, test))]
fn strip_posix_tmp_prefix(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed == "/tmp" || trimmed == "\\tmp" {
        return Some("");
    }
    trimmed
        .strip_prefix("/tmp/")
        .or_else(|| trimmed.strip_prefix("\\tmp\\"))
        .or_else(|| trimmed.strip_prefix("/tmp\\"))
        .or_else(|| trimmed.strip_prefix("\\tmp/"))
        .map(|rest| rest.trim_start_matches(['/', '\\']))
}

/// Maps `TestMockRuntimeConfig.data_dir` to a host-appropriate candidate path before
/// `std::path::absolute` normalization.
///
/// On Windows, NSH 0.10.0's sandboxed QuickJS runtime does not expose `os.tmpdir()` or
/// host `TEMP`/`TMP` in `process.env`, so JS test helpers may fall back to POSIX `/tmp/...`.
/// Remapping POSIX `/tmp` prefixes under `temp_dir` ensures a writable drive-lettered path
/// whose `BlobRecord.file_url` (`file:///C:/...`) passes `decode_file_uri`.
#[cfg(any(debug_assertions, test))]
fn remap_mock_data_dir_candidate(
    raw_data_dir: Option<&str>,
    is_windows: bool,
    temp_dir: &Path,
) -> PathBuf {
    match raw_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            if is_windows && let Some(rest) = strip_posix_tmp_prefix(raw) {
                if rest.is_empty() {
                    temp_dir.to_path_buf()
                } else {
                    let mut joined = temp_dir.to_path_buf();
                    for segment in rest.split(['/', '\\']).filter(|s| !s.is_empty()) {
                        joined.push(segment);
                    }
                    joined
                }
            } else {
                PathBuf::from(raw)
            }
        }
        None => {
            let nonce = GLOBAL_NONCE.fetch_add(1, Ordering::Relaxed);
            temp_dir.join(format!(
                "furifuri-mock-data-{}-{nonce}",
                std::process::id()
            ))
        }
    }
}

/// Resolves `TestMockRuntimeConfig.data_dir` into an absolute path using `std::path::absolute`
/// (avoiding `fs::canonicalize`'s Windows `\\?\` verbatim prefix).
#[cfg(any(debug_assertions, test))]
fn resolve_test_mock_data_dir(raw_data_dir: Option<&str>) -> Result<PathBuf, String> {
    let candidate = remap_mock_data_dir_candidate(
        raw_data_dir,
        cfg!(target_os = "windows"),
        &std::env::temp_dir(),
    );
    std::path::absolute(&candidate).map_err(|err| {
        format!(
            "failed to resolve absolute mock data_dir `{}`: {err}",
            candidate.display()
        )
    })
}

#[cfg(debug_assertions)]
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TestMockRuntimeConfig {
    /// Explicit isolated data directory (pass the same path across two calls to test restart).
    pub data_dir: Option<String>,
    /// Optional API key pre-seeded into `InMemorySecretStore` (zero OS Keychain access).
    pub initial_api_key: Option<String>,
    /// Optional system instruction passed to `AgentRuntimeConfig`.
    pub system_instruction: Option<String>,
    /// Optional coalescing window in milliseconds (clamped to 16..=33ms).
    pub coalesce_window_ms: Option<u64>,
    /// Optional simulated delay for `record_turn_checkpoint` (`MustComplete`) in milliseconds.
    pub checkpoint_delay_ms: Option<u64>,
    /// Scripted FIFO steps for `MockLlmProvider`.
    pub steps: Vec<MockStepSpec>,
    /// Optional custom report returned by `test_connectivity`.
    pub connectivity: Option<MockConnectivitySpec>,
}

#[cfg(debug_assertions)]
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct MockStepSpec {
    pub chunks: Vec<MockChunkSpec>,
    pub finish_reason: Option<String>,
    pub usage: Option<furifuri_core::UsageStats>,
}

#[cfg(debug_assertions)]
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum MockChunkSpec {
    Text {
        text: String,
    },
    Thought {
        text: String,
        #[serde(default)]
        thought_signature: Option<String>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        #[serde(default)]
        args: serde_json::Value,
        #[serde(default)]
        thought_signature: Option<String>,
    },
    Usage {
        usage: furifuri_core::UsageStats,
    },
    Delay {
        ms: u64,
    },
    Error {
        kind: String,
        message: String,
        #[serde(default)]
        retry_after_ms: Option<u64>,
        #[serde(default)]
        finish_reason: Option<String>,
    },
}

#[cfg(debug_assertions)]
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct MockConnectivitySpec {
    pub ok: bool,
    pub provider_id: String,
    pub model: String,
    pub latency_ms: u64,
    pub endpoint: String,
    pub used_proxy: bool,
    pub error_kind: Option<String>,
    pub message: String,
}

#[cfg(debug_assertions)]
impl Default for MockConnectivitySpec {
    fn default() -> Self {
        Self {
            ok: true,
            provider_id: "mock".to_owned(),
            model: furifuri_core::DEFAULT_PRIMARY_MODEL.to_owned(),
            latency_ms: 1,
            endpoint: furifuri_core::DEFAULT_GEMINI_API_BASE_URL.to_owned(),
            used_proxy: false,
            error_kind: None,
            message: "Mock provider connectivity probe succeeded".to_owned(),
        }
    }
}

#[cfg(debug_assertions)]
fn parse_failure_kind(
    raw: &str,
    retry_after_ms: Option<u64>,
    finish_reason: Option<String>,
) -> Result<TurnFailureKind, String> {
    match raw {
        "retryable" => Ok(TurnFailureKind::Retryable { retry_after_ms }),
        "safety_blocked" => Ok(TurnFailureKind::SafetyBlocked {
            finish_reason: finish_reason.unwrap_or_else(|| "SAFETY".to_owned()),
        }),
        "malformed_function_call" => Ok(TurnFailureKind::MalformedFunctionCall),
        "empty_candidate" => Ok(TurnFailureKind::EmptyCandidate),
        "auth_error" => Ok(TurnFailureKind::AuthError),
        "network_error" => Ok(TurnFailureKind::NetworkError),
        "cancelled" => Ok(TurnFailureKind::Cancelled),
        "internal" => Ok(TurnFailureKind::Internal),
        other => Err(format!("unknown TurnFailureKind `{other}`")),
    }
}

#[cfg(debug_assertions)]
pub(crate) fn configure_test_mock_runtime_from_json(config_json: &str) -> Result<bool, String> {
    let config: TestMockRuntimeConfig = serde_json::from_str(config_json)
        .map_err(|err| format!("invalid mock runtime config JSON: {err}"))?;

    let mock = Arc::new(MockLlmProvider::new());
    for step_spec in config.steps {
        let mut chunks = Vec::with_capacity(step_spec.chunks.len());
        for chunk in step_spec.chunks {
            match chunk {
                MockChunkSpec::Text { text } => chunks.push(MockStreamChunk::Text(text)),
                MockChunkSpec::Thought {
                    text,
                    thought_signature,
                } => chunks.push(MockStreamChunk::Thought {
                    text,
                    thought_signature,
                }),
                MockChunkSpec::FunctionCall {
                    call_id,
                    name,
                    args,
                    thought_signature,
                } => {
                    let args_val = if args.is_null() {
                        serde_json::json!({})
                    } else {
                        args
                    };
                    chunks.push(MockStreamChunk::function_call(
                        call_id,
                        name,
                        args_val,
                        thought_signature,
                    ));
                }
                MockChunkSpec::Usage { usage } => chunks.push(MockStreamChunk::Usage(usage)),
                MockChunkSpec::Delay { ms } => {
                    chunks.push(MockStreamChunk::Delay(Duration::from_millis(ms)))
                }
                MockChunkSpec::Error {
                    kind,
                    message,
                    retry_after_ms,
                    finish_reason,
                } => {
                    let parsed_kind = parse_failure_kind(&kind, retry_after_ms, finish_reason)?;
                    chunks.push(MockStreamChunk::Error {
                        kind: parsed_kind,
                        message,
                    });
                }
            }
        }
        let mut step = MockStep::new(chunks);
        if let Some(reason) = step_spec.finish_reason {
            step.finish_reason = Some(reason);
        }
        if let Some(usage) = step_spec.usage {
            step = step.with_usage(usage);
        }
        mock.push_step(step);
    }

    if let Some(conn) = config.connectivity {
        let error_kind = match conn.error_kind.as_deref() {
            Some(raw) => Some(parse_failure_kind(raw, None, None)?),
            None => None,
        };
        mock.set_connectivity_report(ConnectivityReport {
            ok: conn.ok,
            provider_id: conn.provider_id,
            model: conn.model,
            latency_ms: conn.latency_ms,
            endpoint: conn.endpoint,
            used_proxy: conn.used_proxy,
            error_kind,
            message: conn.message,
        });
    }

    let data_dir = resolve_test_mock_data_dir(config.data_dir.as_deref())?;

    let mut tools = ToolRegistry::with_builtin_tools();
    if let Some(delay_ms) = config.checkpoint_delay_ms
        && delay_ms > 0
    {
        tools.register(Arc::new(RecordTurnCheckpointTool::with_delay(
            Duration::from_millis(delay_ms),
        )));
    }

    let secrets = Arc::new(InMemorySecretStore::new());
    if let Some(key) = config
        .initial_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        secrets
            .set_secret(SecretKey::GeminiApiKey, key)
            .map_err(|err| redact_secrets(&err.to_string(), &[key]))?;
    }

    install_test_host_with_cleanup(
        data_dir,
        secrets,
        mock,
        tools,
        config.system_instruction,
        config.coalesce_window_ms,
        BLOB_GC_STAGING_GRACE,
        true,
    )?;

    Ok(true)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn install_test_host(
    data_dir: PathBuf,
    secrets: Arc<dyn SecretStore>,
    provider: Arc<dyn AgentLlmProvider>,
    tools: ToolRegistry,
    system_instruction: Option<String>,
    coalesce_window_ms: Option<u64>,
    blob_gc_grace: Duration,
) -> Result<Arc<AgentHost>, String> {
    install_test_host_with_cleanup(
        data_dir,
        secrets,
        provider,
        tools,
        system_instruction,
        coalesce_window_ms,
        blob_gc_grace,
        false,
    )
}

#[cfg(any(debug_assertions, test))]
#[allow(clippy::too_many_arguments)]
fn install_test_host_with_cleanup(
    data_dir: PathBuf,
    secrets: Arc<dyn SecretStore>,
    provider: Arc<dyn AgentLlmProvider>,
    tools: ToolRegistry,
    system_instruction: Option<String>,
    coalesce_window_ms: Option<u64>,
    blob_gc_grace: Duration,
    cleanup_owned: bool,
) -> Result<Arc<AgentHost>, String> {
    // Shut down any previous active host cleanly before rebinding the shared stores.
    let previous = HOST_SLOT
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(prev) = previous {
        prev.shutdown();
    }

    *OVERRIDE_DATA_DIR
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(OverrideDataDir {
        path: data_dir.clone(),
        cleanup_owned,
    });

    let blobs = Arc::new(
        BlobStore::open(data_dir.join("blobs"))
            .map_err(|err| format!("failed to open test BlobStore: {err}"))?,
    );
    replace_shared_blob_store(Arc::clone(&blobs));

    let coalescer = shared_coalescer();
    {
        let mut guard = coalescer.lock().unwrap_or_else(|p| p.into_inner());
        guard.reset();
        if let Some(window_ms) = coalesce_window_ms {
            guard.set_window_ms(window_ms);
        }
    }

    let host = Arc::new(AgentHost::open_with_components(
        data_dir,
        blobs,
        coalescer,
        secrets,
        provider,
        tools,
        system_instruction,
        blob_gc_grace,
    )?);

    *HOST_SLOT.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&host));
    Ok(host)
}

#[cfg(any(debug_assertions, test))]
fn is_safe_whitelisted_test_dir(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }

    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }

    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !name.starts_with("furifuri-test-") && !name.starts_with("furifuri-mock-data-") {
        return false;
    }

    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(canon_parent) = fs::canonicalize(parent) else {
        return false;
    };

    let mut allowed_parents = Vec::new();
    if let Ok(temp_canon) = fs::canonicalize(std::env::temp_dir()) {
        allowed_parents.push(temp_canon);
    }
    #[cfg(unix)]
    if let Ok(tmp_canon) = fs::canonicalize("/tmp") {
        allowed_parents.push(tmp_canon);
    }

    allowed_parents.iter().any(|allowed| allowed == &canon_parent)
}

#[cfg(any(debug_assertions, test))]
fn cleanup_whitelisted_test_dir(path: &Path) -> bool {
    if !is_safe_whitelisted_test_dir(path) {
        return false;
    }

    // Brief retry on Windows for transient antivirus/search-indexer handles, then give up silently.
    let retry_delays_ms: &[u64] = if cfg!(target_os = "windows") {
        &[20, 20, 20]
    } else {
        &[]
    };

    for attempt in 0..=retry_delays_ms.len() {
        match fs::remove_dir_all(path) {
            Ok(()) => return true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) if attempt < retry_delays_ms.len() => {
                std::thread::sleep(Duration::from_millis(retry_delays_ms[attempt]));
            }
            Err(_) => return false,
        }
    }
    false
}

#[cfg(any(debug_assertions, test))]
pub(crate) fn reset_test_runtime_state() -> bool {
    // Capture `(path, cleanup_owned)` first, close the global host (releasing SQLite handles),
    // then clear the override slot and finally reclaim only whitelisted owned test directories.
    let override_entry = OVERRIDE_DATA_DIR
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    shutdown_global_host();
    *OVERRIDE_DATA_DIR
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = None;
    *SHARED_BLOB_STORE
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = None;
    shared_coalescer()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .reset();

    if let Some(entry) = override_entry
        && entry.cleanup_owned
    {
        cleanup_whitelisted_test_dir(&entry.path);
    }
    true
}

#[cfg(test)]
pub(crate) fn test_bridge_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Wake, Waker};

    use super::*;

    struct CountWaker(AtomicUsize);
    impl Wake for CountWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn dirty_signal_coalesces_many_notifications_into_one_wake_and_exits_on_close() {
        let signal = Arc::new(DirtySignal::new());
        let wakes = Arc::new(CountWaker(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&wakes));
        let mut cx = Context::from_waker(&waker);

        let mut wait_fut = signal.wait();
        assert!(matches!(Pin::new(&mut wait_fut).poll(&mut cx), Poll::Pending));
        assert_eq!(wakes.0.load(Ordering::Acquire), 0);

        // 100 background notifications coalesce into a single wakeup.
        let bg = Arc::clone(&signal);
        std::thread::spawn(move || {
            for _ in 0..100 {
                bg.notify();
            }
        })
        .join()
        .unwrap();

        assert_eq!(wakes.0.load(Ordering::Acquire), 1);
        assert!(matches!(
            Pin::new(&mut wait_fut).poll(&mut cx),
            Poll::Ready(true)
        ));

        // Next wait is Pending until closed; close wakes immediately and returns Ready(false).
        assert!(!signal.is_closed());
        let mut wait_fut2 = signal.wait();
        assert!(matches!(Pin::new(&mut wait_fut2).poll(&mut cx), Poll::Pending));
        signal.close();
        assert!(signal.is_closed());
        assert_eq!(wakes.0.load(Ordering::Acquire), 2);
        assert!(matches!(
            Pin::new(&mut wait_fut2).poll(&mut cx),
            Poll::Ready(false)
        ));

        // Notifications after close are ignored.
        signal.notify();
        assert!(signal.is_closed());
        let mut wait_fut3 = signal.wait();
        assert!(matches!(
            Pin::new(&mut wait_fut3).poll(&mut cx),
            Poll::Ready(false)
        ));
    }

    #[test]
    fn default_secret_store_uses_in_memory_without_native_data_dir_or_under_override() {
        // Production desktop host (not cfg(test), native data_dir present, no override) -> OS keyring.
        assert!(!should_use_in_memory_secret_store(false, true, false));
        // Headless nsh test (not cfg(test), no native data_dir) -> InMemorySecretStore.
        assert!(should_use_in_memory_secret_store(false, false, false));
        // Debug override data_dir active -> InMemorySecretStore.
        assert!(should_use_in_memory_secret_store(false, true, true));
        // cargo test (cfg(test) == true) -> InMemorySecretStore.
        assert!(should_use_in_memory_secret_store(true, true, false));

        // Verify both non-cfg(test) headless/override branches instantiate InMemorySecretStore
        // (never returning SecretSource::EnvVar or touching OS Keychain).
        for (has_native, is_override) in [(false, false), (true, true)] {
            let store = build_default_secret_store_for(false, has_native, is_override);
            let initial = store.status(SecretKey::GeminiApiKey).unwrap();
            assert!(!initial.has_key);
            assert_eq!(initial.source, furifuri_core::SecretSource::None);
            assert_ne!(initial.source, furifuri_core::SecretSource::EnvVar);

            let saved = store
                .set_secret(SecretKey::GeminiApiKey, "AIzaSyD-headless-guard-1234")
                .unwrap();
            assert!(saved.has_key);
            assert_eq!(saved.source, furifuri_core::SecretSource::Memory);
        }

        // Outside an NSH engine context, capture_data_dir_on_engine_thread reports has_native_data_dir == false.
        let _lock = test_bridge_lock();
        reset_test_runtime_state();
        let resolved = capture_data_dir_on_engine_thread();
        assert!(!resolved.has_native_data_dir);
        assert!(!resolved.is_override);
    }

    #[test]
    fn mock_data_dir_normalization_remaps_posix_tmp_on_windows_and_roundtrips_file_uri() {
        use furifuri_core::{decode_file_uri, decode_file_uri_for_target};

        // 1. Windows target remaps POSIX `/tmp/...` and `\tmp\...` under the Windows temp dir
        //    so resulting `file:///` URIs carry a valid drive letter without `\\?\` prefixes.
        let win_temp = Path::new(r"C:\Users\runner\AppData\Local\Temp");
        let remapped = remap_mock_data_dir_candidate(
            Some("/tmp/furifuri-test-main-stream-recovery-42"),
            true,
            win_temp,
        );
        let remapped_url = format!(
            "file:///{}/blobs/sample.png",
            remapped.to_string_lossy().replace('\\', "/")
        );
        let decoded_win = decode_file_uri_for_target(&remapped_url, true)
            .expect("remapped Windows mock data_dir must produce a valid Windows file:// URI");
        assert_eq!(
            decoded_win,
            r"C:\Users\runner\AppData\Local\Temp\furifuri-test-main-stream-recovery-42\blobs\sample.png"
        );
        assert!(!decoded_win.starts_with(r"\\?\"));

        let remapped_backslash =
            remap_mock_data_dir_candidate(Some(r"\tmp\nested\case-2"), true, win_temp);
        assert_eq!(
            remapped_backslash.to_string_lossy().replace('\\', "/"),
            "C:/Users/runner/AppData/Local/Temp/nested/case-2"
        );

        let remapped_bare = remap_mock_data_dir_candidate(Some("/tmp"), true, win_temp);
        assert_eq!(remapped_bare, win_temp);

        // Existing Windows drive paths and non-`/tmp` prefixes are preserved as-is.
        let explicit_win = remap_mock_data_dir_candidate(
            Some(r"D:\custom-temp\furifuri-test-1"),
            true,
            win_temp,
        );
        assert_eq!(explicit_win, PathBuf::from(r"D:\custom-temp\furifuri-test-1"));
        let non_tmp_posix =
            remap_mock_data_dir_candidate(Some("/tmp-other/case-3"), true, win_temp);
        assert_eq!(non_tmp_posix, PathBuf::from("/tmp-other/case-3"));

        // 2. POSIX target preserves `/tmp/...` unchanged.
        let posix_preserved = remap_mock_data_dir_candidate(
            Some("/tmp/furifuri-test-posix-1"),
            false,
            Path::new("/var/tmp"),
        );
        assert_eq!(posix_preserved, PathBuf::from("/tmp/furifuri-test-posix-1"));
        assert_eq!(
            decode_file_uri_for_target(
                &format!("file://{}/blobs/a.png", posix_preserved.to_string_lossy()),
                false
            )
            .unwrap(),
            "/tmp/furifuri-test-posix-1/blobs/a.png"
        );

        // 3. `resolve_test_mock_data_dir` returns an absolute path (without `\\?\`) for relative,
        //    empty, and `/tmp/...` inputs, and real `BlobStore` `file_url` round-trips cleanly
        //    through host `decode_file_uri`.
        let rel_resolved = resolve_test_mock_data_dir(Some("relative-mock-dir/sub")).unwrap();
        assert!(rel_resolved.is_absolute());
        assert!(!rel_resolved.to_string_lossy().starts_with(r"\\?\"));

        let empty_resolved = resolve_test_mock_data_dir(Some("   ")).unwrap();
        assert!(empty_resolved.is_absolute());
        assert!(!empty_resolved.to_string_lossy().starts_with(r"\\?\"));

        let nonce = GLOBAL_NONCE.fetch_add(1, Ordering::Relaxed);
        let raw_tmp = format!("/tmp/furifuri-path-norm-roundtrip-{}-{nonce}", std::process::id());
        let resolved_tmp = resolve_test_mock_data_dir(Some(&raw_tmp)).unwrap();
        assert!(resolved_tmp.is_absolute());
        assert!(!resolved_tmp.to_string_lossy().starts_with(r"\\?\"));

        // Deterministic across repeated calls (required for restart-persistence E2E tests).
        assert_eq!(
            resolve_test_mock_data_dir(Some(&raw_tmp)).unwrap(),
            resolved_tmp
        );

        let blobs = BlobStore::open(resolved_tmp.join("blobs")).unwrap();
        let record = blobs.put(b"png-placeholder-bytes", "image/png").unwrap();
        let decoded = decode_file_uri(&record.file_url)
            .expect("BlobStore file_url under resolved mock data_dir must pass decode_file_uri");
        assert_eq!(decoded, record.path);
        assert!(decoded.is_file());
        let _ = fs::remove_dir_all(&resolved_tmp);
    }

    #[test]
    fn whitelisted_test_dir_cleanup_allows_temp_and_unix_tmp_and_rejects_unsafe_paths() {
        let nonce = GLOBAL_NONCE.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();

        // 1. Whitelisted directory under `std::env::temp_dir()` is accepted and deleted.
        let allowed_temp = std::env::temp_dir().join(format!("furifuri-test-cleanup-{pid}-{nonce}"));
        fs::create_dir_all(allowed_temp.join("blobs")).unwrap();
        assert!(is_safe_whitelisted_test_dir(&allowed_temp));
        assert!(cleanup_whitelisted_test_dir(&allowed_temp));
        assert!(!allowed_temp.exists());

        // 2. Whitelisted `furifuri-mock-data-*` under `std::env::temp_dir()` is accepted and deleted.
        let allowed_mock =
            std::env::temp_dir().join(format!("furifuri-mock-data-{pid}-{nonce}"));
        fs::create_dir_all(&allowed_mock).unwrap();
        assert!(is_safe_whitelisted_test_dir(&allowed_mock));
        assert!(cleanup_whitelisted_test_dir(&allowed_mock));
        assert!(!allowed_mock.exists());

        // 3. On Unix (including macOS where temp_dir() is /var/folders/... while /tmp -> /private/tmp),
        //    `/tmp/furifuri-test-*` is also accepted and deleted cleanly.
        #[cfg(unix)]
        {
            let allowed_unix_tmp =
                PathBuf::from(format!("/tmp/furifuri-test-unix-tmp-{pid}-{nonce}"));
            fs::create_dir_all(allowed_unix_tmp.join("nested")).unwrap();
            assert!(is_safe_whitelisted_test_dir(&allowed_unix_tmp));
            assert!(cleanup_whitelisted_test_dir(&allowed_unix_tmp));
            assert!(!allowed_unix_tmp.exists());
        }

        // 4. Reject non-whitelisted prefixes (including `furifuri-data-<pid>` fallback dir).
        let non_whitelisted =
            std::env::temp_dir().join(format!("furifuri-data-guard-{pid}-{nonce}"));
        fs::create_dir_all(&non_whitelisted).unwrap();
        assert!(!is_safe_whitelisted_test_dir(&non_whitelisted));
        assert!(!cleanup_whitelisted_test_dir(&non_whitelisted));
        assert!(non_whitelisted.exists());
        let _ = fs::remove_dir_all(&non_whitelisted);

        // 5. Reject nested subdirectories whose parent is NOT directly temp_dir / `/tmp`.
        let nested_outer = std::env::temp_dir().join(format!("furifuri-outer-{pid}-{nonce}"));
        let nested_inner = nested_outer.join("furifuri-test-nested");
        fs::create_dir_all(&nested_inner).unwrap();
        assert!(!is_safe_whitelisted_test_dir(&nested_inner));
        assert!(!cleanup_whitelisted_test_dir(&nested_inner));
        assert!(nested_inner.exists());
        let _ = fs::remove_dir_all(&nested_outer);

        // 6. Reject relative paths and `..` traversal paths.
        assert!(!is_safe_whitelisted_test_dir(Path::new("furifuri-test-relative")));
        let traversal = std::env::temp_dir()
            .join("sub")
            .join("..")
            .join(format!("furifuri-test-trav-{pid}-{nonce}"));
        assert!(!is_safe_whitelisted_test_dir(&traversal));

        // 7. Reject symlinks even when placed in temp_dir with a whitelisted prefix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let real_target =
                std::env::temp_dir().join(format!("furifuri-real-target-{pid}-{nonce}"));
            let sym_path =
                std::env::temp_dir().join(format!("furifuri-test-symlink-{pid}-{nonce}"));
            fs::create_dir_all(&real_target).unwrap();
            symlink(&real_target, &sym_path).unwrap();
            assert!(!is_safe_whitelisted_test_dir(&sym_path));
            assert!(!cleanup_whitelisted_test_dir(&sym_path));
            assert!(sym_path.symlink_metadata().is_ok());
            assert!(real_target.exists());
            let _ = fs::remove_file(&sym_path);
            let _ = fs::remove_dir_all(&real_target);
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    fn reset_test_runtime_state_reclaims_owned_mock_dir_but_preserves_unowned_install_dir() {
        let _lock = test_bridge_lock();
        let nonce = GLOBAL_NONCE.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();

        // Owned via `configure_test_mock_runtime_from_json` -> deleted by `reset_test_runtime_state`.
        let owned_dir =
            std::env::temp_dir().join(format!("furifuri-test-owned-reset-{pid}-{nonce}"));
        let cfg = serde_json::json!({
            "data_dir": owned_dir.to_string_lossy(),
            "steps": []
        });
        configure_test_mock_runtime_from_json(&cfg.to_string()).unwrap();
        assert!(owned_dir.join("furifuri.sqlite").exists());
        assert!(reset_test_runtime_state());
        assert!(
            !owned_dir.exists(),
            "reset_test_runtime_state must delete owned whitelisted mock data_dir after SQLite shutdown"
        );

        // Unowned via `install_test_host` (Rust RAII TempDataDir) -> preserved by `reset_test_runtime_state`.
        let unowned_dir =
            std::env::temp_dir().join(format!("furifuri-test-unowned-reset-{pid}-{nonce}"));
        fs::create_dir_all(&unowned_dir).unwrap();
        let _host = install_test_host(
            unowned_dir.clone(),
            Arc::new(InMemorySecretStore::new()),
            Arc::new(MockLlmProvider::new()),
            ToolRegistry::with_builtin_tools(),
            None,
            None,
            BLOB_GC_STAGING_GRACE,
        )
        .unwrap();
        assert!(reset_test_runtime_state());
        assert!(
            unowned_dir.exists(),
            "install_test_host directories (cleanup_owned=false) must be left to Rust RAII"
        );
        let _ = fs::remove_dir_all(&unowned_dir);
    }
}
