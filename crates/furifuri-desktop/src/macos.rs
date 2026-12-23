//! macOS AppKit / Foundation implementation of [`DesktopActionExecutor`].
//!
//! Strictly uses modern non-deprecated `NSWorkspace` APIs:
//! - `NSWorkspace::openApplicationAtURL_configuration_completionHandler`
//! - `NSWorkspace::URLForApplicationWithBundleIdentifier`
//! - `NSWorkspace::openURL`
//! - `NSWorkspace::activateFileViewerSelectingURLs`
//! - `NSWorkspace::runningApplications`
//! - `NSBundle::bundleWithPath` (read-only Info.plist extraction)

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs;
use std::mem::{MaybeUninit, size_of};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::autoreleasepool;
use objc2_app_kit::{
    NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration,
};
use objc2_foundation::{NSArray, NSBundle, NSError, NSString, NSURL};

use crate::app_index::AppEntry;
use crate::error::DesktopActionError;
use crate::executor::{
    DesktopActionExecutor, ProtectedProcessContext, QUIT_POLL_INTERVAL, QUIT_POLL_MAX_STEPS,
    QuitAppOutcome, RunningAppEntry, is_protected_core_bundle_id, is_protected_running_app,
    is_user_applications_accessory_bundle,
};
use crate::url_guard::validate_and_normalize_url;

/// Darwin `PROC_PIDT_SHORTBSDINFO` flavor constant from `<sys/proc_info.h>`.
const PROC_PIDT_SHORTBSDINFO: i32 = 13;

/// Maximum ancestor chain depth walked up toward PID 1 (prevents infinite loops on corrupted info).
const MAX_ANCESTOR_HOPS: usize = 64;

/// Exact macOS ABI layout of `struct proc_bsdshortinfo` (`<sys/proc_info.h>`, 64 bytes).
#[repr(C)]
struct ProcBsdShortInfo {
    pbsi_pid: u32,
    pbsi_ppid: u32,
    pbsi_pgid: u32,
    pbsi_status: u32,
    pbsi_comm: [u8; 16],
    pbsi_flags: u32,
    pbsi_uid: u32,
    pbsi_gid: u32,
    pbsi_ruid: u32,
    pbsi_rgid: u32,
    pbsi_svuid: u32,
    pbsi_svgid: u32,
    pbsi_rfu: u32,
}

unsafe extern "C" {
    fn getppid() -> i32;
    fn proc_pidinfo(
        pid: i32,
        flavor: i32,
        arg: u64,
        buffer: *mut c_void,
        buffersize: i32,
    ) -> i32;
}

/// Queries the parent PID of `pid` on macOS via `libproc`'s `proc_pidinfo(PROC_PIDT_SHORTBSDINFO)`.
/// Returns `None` for invalid PIDs, PID <= 1, or exited processes. Zero external crates and zero
/// child processes.
fn parent_pid_of(pid: i32) -> Option<i32> {
    if pid <= 1 {
        return None;
    }
    let mut info = MaybeUninit::<ProcBsdShortInfo>::zeroed();
    let expected = size_of::<ProcBsdShortInfo>() as i32;
    // SAFETY: `info` is a valid aligned `ProcBsdShortInfo` buffer of size `expected`, and
    // `proc_pidinfo` is provided by macOS libSystem.
    let written = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDT_SHORTBSDINFO,
            0,
            info.as_mut_ptr().cast::<c_void>(),
            expected,
        )
    };
    if written < expected {
        return None;
    }
    // SAFETY: `proc_pidinfo` wrote the full `ProcBsdShortInfo` structure.
    let info = unsafe { info.assume_init() };
    let ppid = i32::try_from(info.pbsi_ppid).ok()?;
    (ppid > 0 && ppid != pid).then_some(ppid)
}

/// Walks the process tree upward from `getppid()` to PID 1 on macOS, collecting all ancestor PIDs
/// so `quit_app` can never terminate the host terminal / IDE / launcher running `nsh dev`.
pub fn collect_ancestor_pids() -> HashSet<i32> {
    let mut ancestors = HashSet::new();
    // SAFETY: `getppid` is an async-signal-safe POSIX syscall with no preconditions.
    let mut cur = unsafe { getppid() };
    for _ in 0..MAX_ANCESTOR_HOPS {
        if cur <= 1 || !ancestors.insert(cur) {
            break;
        }
        match parent_pid_of(cur) {
            Some(next) if next > 1 => cur = next,
            _ => break,
        }
    }
    ancestors
}

fn current_process_bundle_id() -> Option<String> {
    autoreleasepool(|_| {
        NSBundle::mainBundle()
            .bundleIdentifier()
            .map(|s| s.to_string().trim().to_owned())
            .filter(|s| !s.is_empty())
    })
}

/// Bounded directory recursion depth below each application root (prevents full-disk walks).
const MAX_SCAN_DEPTH: usize = 2;

/// Short TTL cache for local app index scans so back-to-back `approval_summary` + `execute`
/// calls stay fast while still observing newly installed applications.
const INDEX_CACHE_TTL: Duration = Duration::from_secs(5);

/// Maximum time to wait for `NSWorkspace::openApplicationAtURL` completion callback.
const LAUNCH_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

struct CachedAppIndex {
    captured_at: Instant,
    entries: Vec<AppEntry>,
}

/// Production macOS executor backed by `NSWorkspace` and bounded `.app` bundle scanning.
///
/// Uses a dedicated single-flight `refresh_lock` to prevent concurrent cold directory scans
/// from stacking up, and wraps Foundation / AppKit calls in `autoreleasepool` on worker threads.
pub struct MacOsDesktopExecutor {
    index_cache: Mutex<Option<CachedAppIndex>>,
    refresh_lock: Mutex<()>,
}

impl Default for MacOsDesktopExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsDesktopExecutor {
    pub fn new() -> Self {
        Self {
            index_cache: Mutex::new(None),
            refresh_lock: Mutex::new(()),
        }
    }

    /// Scans local application roots and running regular apps fresh without consulting cache.
    pub fn scan_apps_fresh(&self) -> Vec<AppEntry> {
        autoreleasepool(|_| {
            let mut by_key: HashMap<String, AppEntry> = HashMap::new();
            let mut visited_dirs: HashSet<PathBuf> = HashSet::new();

            for root in default_app_scan_roots() {
                scan_dir_bounded(&root, 0, &mut visited_dirs, &mut by_key);
            }

            // Ensure Finder is always indexed even in headless CLI sessions.
            let finder_path = Path::new("/System/Library/CoreServices/Finder.app");
            if finder_path.is_dir()
                && let Some(entry) = inspect_app_bundle(finder_path)
            {
                upsert_app_entry(&mut by_key, entry);
            }

            // Include running regular GUI applications (covers apps launched from non-standard paths).
            let workspace = NSWorkspace::sharedWorkspace();
            let running = workspace.runningApplications();
            let running_count = running.count();
            for idx in 0..running_count {
                let app = running.objectAtIndex(idx);
                if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
                    continue;
                }
                let Some(bundle_url) = app.bundleURL() else {
                    continue;
                };
                let Some(ns_path) = bundle_url.path() else {
                    continue;
                };
                let app_path = PathBuf::from(ns_path.to_string());
                if let Some(mut entry) = inspect_app_bundle(&app_path) {
                    if let Some(loc) = app.localizedName() {
                        let loc_str = loc.to_string();
                        if !loc_str.trim().is_empty()
                            && loc_str != entry.display_name
                            && !entry.aliases.iter().any(|a| a.eq_ignore_ascii_case(&loc_str))
                        {
                            entry.aliases.push(loc_str);
                        }
                    }
                    upsert_app_entry(&mut by_key, entry);
                } else {
                    let bundle_id = app
                        .bundleIdentifier()
                        .map(|s| s.to_string())
                        .unwrap_or_default();
                    let display_name = app
                        .localizedName()
                        .map(|s| s.to_string())
                        .or_else(|| {
                            app_path
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .map(ToOwned::to_owned)
                        })
                        .unwrap_or_default();
                    if !display_name.is_empty() {
                        upsert_app_entry(
                            &mut by_key,
                            AppEntry::new(display_name, bundle_id, app_path),
                        );
                    }
                }
            }

            let mut entries: Vec<AppEntry> = by_key.into_values().collect();
            entries.sort_by(|a, b| {
                a.display_name
                    .to_lowercase()
                    .cmp(&b.display_name.to_lowercase())
                    .then_with(|| a.bundle_id.cmp(&b.bundle_id))
                    .then_with(|| a.app_path.cmp(&b.app_path))
            });
            entries
        })
    }
}

impl DesktopActionExecutor for MacOsDesktopExecutor {
    fn list_indexed_apps(&self) -> Result<Vec<AppEntry>, DesktopActionError> {
        {
            let guard = self.index_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = guard.as_ref()
                && cached.captured_at.elapsed() < INDEX_CACHE_TTL
            {
                return Ok(cached.entries.clone());
            }
        }

        // Single-flight refresh: serialize cold scans and re-check cache once acquired.
        let _refresh_guard = self.refresh_lock.lock().unwrap_or_else(|p| p.into_inner());
        {
            let guard = self.index_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = guard.as_ref()
                && cached.captured_at.elapsed() < INDEX_CACHE_TTL
            {
                return Ok(cached.entries.clone());
            }
        }

        let entries = self.scan_apps_fresh();
        {
            let mut guard = self.index_cache.lock().unwrap_or_else(|p| p.into_inner());
            *guard = Some(CachedAppIndex {
                captured_at: Instant::now(),
                entries: entries.clone(),
            });
        }
        Ok(entries)
    }

    fn protected_process_context(&self) -> ProtectedProcessContext {
        ProtectedProcessContext {
            self_pid: std::process::id() as i32,
            self_bundle_id: current_process_bundle_id(),
            ancestor_pids: collect_ancestor_pids(),
        }
    }

    fn list_running_apps(&self) -> Result<Vec<RunningAppEntry>, DesktopActionError> {
        let protected_ctx = self.protected_process_context();
        let home_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        Ok(autoreleasepool(|_| {
            let workspace = NSWorkspace::sharedWorkspace();
            let running = workspace.runningApplications();
            let count = running.count();
            let mut entries = Vec::new();

            for idx in 0..count {
                let app = running.objectAtIndex(idx);
                if app.isTerminated() {
                    continue;
                }
                let pid = app.processIdentifier();
                if pid <= 0 {
                    continue;
                }

                let policy = app.activationPolicy();
                let is_self_or_ancestor =
                    pid == protected_ctx.self_pid || protected_ctx.ancestor_pids.contains(&pid);
                let bundle_path = app
                    .bundleURL()
                    .and_then(|u| u.path())
                    .map(|p| PathBuf::from(p.to_string()));
                let bundle_id = app
                    .bundleIdentifier()
                    .map(|s| s.to_string().trim().to_owned())
                    .unwrap_or_default();

                let include_as_regular = policy == NSApplicationActivationPolicy::Regular;
                let include_as_user_accessory = policy == NSApplicationActivationPolicy::Accessory
                    && !is_protected_core_bundle_id(&bundle_id)
                    && bundle_path.as_deref().is_some_and(|p| {
                        is_user_applications_accessory_bundle(p, home_dir.as_deref())
                    });

                if !include_as_regular && !include_as_user_accessory && !is_self_or_ancestor {
                    continue;
                }

                let entry = if let Some(ref app_path) = bundle_path
                    && let Some(mut inspected) = inspect_app_bundle(app_path)
                {
                    if inspected.bundle_id.is_empty() && !bundle_id.is_empty() {
                        inspected.bundle_id = bundle_id.clone();
                    }
                    if let Some(loc) = app.localizedName() {
                        let loc_str = loc.to_string();
                        if !loc_str.trim().is_empty()
                            && !loc_str.eq_ignore_ascii_case(&inspected.display_name)
                            && !inspected
                                .aliases
                                .iter()
                                .any(|a| a.eq_ignore_ascii_case(&loc_str))
                        {
                            inspected.aliases.push(loc_str);
                        }
                    }
                    inspected
                } else {
                    let app_path = bundle_path.unwrap_or_default();
                    let display_name = app
                        .localizedName()
                        .map(|s| s.to_string().trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            app_path
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or_default();
                    if display_name.is_empty() && bundle_id.is_empty() {
                        continue;
                    }
                    AppEntry::new(display_name, bundle_id, app_path)
                };

                entries.push(RunningAppEntry {
                    pid,
                    entry,
                    is_accessory: policy == NSApplicationActivationPolicy::Accessory,
                });
            }

            entries.sort_by(|a, b| {
                a.entry
                    .display_name
                    .to_lowercase()
                    .cmp(&b.entry.display_name.to_lowercase())
                    .then_with(|| a.entry.bundle_id.cmp(&b.entry.bundle_id))
                    .then_with(|| a.pid.cmp(&b.pid))
            });
            entries
        }))
    }

    fn quit_app(
        &self,
        target: &RunningAppEntry,
        cancel_check: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<QuitAppOutcome, DesktopActionError> {
        let protected_ctx = self.protected_process_context();
        if let Some(reason) = is_protected_running_app(target, &protected_ctx) {
            return Err(DesktopActionError::SecurityBlocked(format!(
                "refused to quit protected application `{}` ({reason})",
                target.entry.display_name
            )));
        }

        if cancel_check() {
            return Err(DesktopActionError::TimedOut(
                "quit_app cancelled before sending terminate request".to_owned(),
            ));
        }

        // Send strictly gentle `NSRunningApplication::terminate()` — NEVER `forceTerminate()`.
        let initial_outcome = autoreleasepool(|_| -> Result<Option<QuitAppOutcome>, DesktopActionError> {
            let Some(app) =
                NSRunningApplication::runningApplicationWithProcessIdentifier(target.pid)
            else {
                return Ok(Some(QuitAppOutcome::AlreadyNotRunning));
            };

            // Guard against PID reuse between enumeration and termination.
            if !target.entry.bundle_id.trim().is_empty() {
                let live_bid = app
                    .bundleIdentifier()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                if !live_bid.is_empty()
                    && !live_bid.eq_ignore_ascii_case(target.entry.bundle_id.trim())
                {
                    return Ok(Some(QuitAppOutcome::AlreadyNotRunning));
                }
            }

            if app.isTerminated() {
                return Ok(Some(QuitAppOutcome::Terminated));
            }

            if !app.terminate() {
                return Err(DesktopActionError::ExecutionFailed(format!(
                    "NSRunningApplication::terminate returned false for `{}` ({})",
                    target.entry.display_name, target.entry.bundle_id
                )));
            }

            if app.isTerminated() {
                return Ok(Some(QuitAppOutcome::Terminated));
            }

            Ok(None)
        })?;

        if let Some(done) = initial_outcome {
            return Ok(done);
        }

        // Poll `isTerminated()` up to 400ms (8 x 50ms), checking `cancel_check` each step.
        for _ in 0..QUIT_POLL_MAX_STEPS {
            if cancel_check() {
                return Err(DesktopActionError::TimedOut(
                    "quit_app cancelled while awaiting termination".to_owned(),
                ));
            }
            std::thread::sleep(QUIT_POLL_INTERVAL);
            if cancel_check() {
                return Err(DesktopActionError::TimedOut(
                    "quit_app cancelled while awaiting termination".to_owned(),
                ));
            }

            let terminated = autoreleasepool(|_| {
                match NSRunningApplication::runningApplicationWithProcessIdentifier(target.pid) {
                    None => true,
                    Some(app) => app.isTerminated(),
                }
            });
            if terminated {
                return Ok(QuitAppOutcome::Terminated);
            }
        }

        Ok(QuitAppOutcome::PendingAppConfirmation)
    }

    fn launch_app(&self, entry: &AppEntry) -> Result<(), DesktopActionError> {
        let rx = autoreleasepool(|_| -> Result<mpsc::Receiver<Result<(), String>>, DesktopActionError> {
            let workspace = NSWorkspace::sharedWorkspace();
            let app_url = if entry.app_path.exists() {
                let ns_path = NSString::from_str(&entry.app_path.to_string_lossy());
                NSURL::fileURLWithPath(&ns_path)
            } else if !entry.bundle_id.trim().is_empty() {
                let ns_bundle_id = NSString::from_str(&entry.bundle_id);
                workspace
                    .URLForApplicationWithBundleIdentifier(&ns_bundle_id)
                    .ok_or_else(|| {
                        DesktopActionError::NotFound(format!(
                            "application bundle `{}` could not be located on macOS",
                            entry.bundle_id
                        ))
                    })?
            } else {
                return Err(DesktopActionError::NotFound(format!(
                    "application `{}` does not exist at `{}`",
                    entry.display_name,
                    entry.app_path.display()
                )));
            };

            let config = NSWorkspaceOpenConfiguration::configuration();
            let (tx, rx) = mpsc::sync_channel::<Result<(), String>>(1);
            let tx_slot = Arc::new(Mutex::new(Some(tx)));

            let block = RcBlock::new(move |app: *mut NSRunningApplication, err: *mut NSError| {
                let outcome = if !err.is_null() {
                    // SAFETY: `err` is guaranteed non-null and valid for the callback duration.
                    let ns_err = unsafe { &*err };
                    Err(ns_err.localizedDescription().to_string())
                } else if app.is_null() {
                    Err("NSWorkspace openApplication completed with null app and null error"
                        .to_owned())
                } else {
                    Ok(())
                };
                if let Some(sender) = tx_slot.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    let _ = sender.send(outcome);
                }
            });

            workspace.openApplicationAtURL_configuration_completionHandler(
                &app_url,
                &config,
                Some(&block),
            );
            Ok(rx)
        })?;

        match rx.recv_timeout(LAUNCH_WAIT_TIMEOUT) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(DesktopActionError::ExecutionFailed(format!(
                "failed to launch `{}` ({}): {msg}",
                entry.display_name, entry.bundle_id
            ))),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Launch request was accepted by LaunchServices; do not fail if activation is slow.
                Ok(())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(DesktopActionError::ExecutionFailed(
                format!(
                    "launch completion channel disconnected for `{}`",
                    entry.display_name
                ),
            )),
        }
    }

    fn open_url(&self, normalized_url: &str) -> Result<(), DesktopActionError> {
        autoreleasepool(|_| {
            let validated = validate_and_normalize_url(normalized_url)?;
            let ns_str = NSString::from_str(&validated.normalized);
            let ns_url = NSURL::URLWithString(&ns_str).ok_or_else(|| {
                DesktopActionError::InvalidArgument(format!(
                    "failed to construct NSURL for `{}`",
                    validated.normalized
                ))
            })?;

            let workspace = NSWorkspace::sharedWorkspace();
            if workspace.openURL(&ns_url) {
                Ok(())
            } else {
                Err(DesktopActionError::ExecutionFailed(format!(
                    "NSWorkspace::openURL returned false for `{}`",
                    validated.normalized
                )))
            }
        })
    }

    fn reveal_path(&self, path: &Path) -> Result<(), DesktopActionError> {
        autoreleasepool(|_| {
            let ns_path = NSString::from_str(&path.to_string_lossy());
            let ns_url = NSURL::fileURLWithPath(&ns_path);
            let urls = NSArray::from_retained_slice(&[ns_url]);
            let workspace = NSWorkspace::sharedWorkspace();
            workspace.activateFileViewerSelectingURLs(&urls);
            Ok(())
        })
    }
}

fn default_app_scan_roots() -> Vec<PathBuf> {
    let mut roots = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
        PathBuf::from("/System/Applications/Utilities"),
    ];
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(home).join("Applications"));
    }
    roots
}

fn scan_dir_bounded(
    dir: &Path,
    depth: usize,
    visited_dirs: &mut HashSet<PathBuf>,
    by_key: &mut HashMap<String, AppEntry>,
) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(canonical_dir) = fs::canonicalize(dir) else {
        return;
    };
    if !visited_dirs.insert(canonical_dir) {
        // Safely break symlink cycles and duplicate root visits.
        return;
    }

    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };

    for entry in read_dir.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };

        let is_app = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));

        if is_app {
            // Accept both direct `.app` directories and symlinks pointing to `.app` directories.
            if (file_type.is_dir() || (file_type.is_symlink() && path.is_dir()))
                && let Some(app_entry) = inspect_app_bundle(&path)
            {
                upsert_app_entry(by_key, app_entry);
            }
            // Never recurse inside an `.app` bundle.
            continue;
        }

        if depth < MAX_SCAN_DEPTH && file_type.is_dir() && !file_type.is_symlink() {
            scan_dir_bounded(&path, depth + 1, visited_dirs, by_key);
        }
    }
}

fn read_bundle_string_key(bundle: &NSBundle, key: &str) -> Option<String> {
    let ns_key = NSString::from_str(key);
    let obj = bundle.objectForInfoDictionaryKey(&ns_key)?;
    let ns_str = obj.downcast::<NSString>().ok()?;
    let value = ns_str.to_string();
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn inspect_app_bundle(app_path: &Path) -> Option<AppEntry> {
    let stem = app_path.file_stem()?.to_str()?.trim().to_owned();
    if stem.is_empty() {
        return None;
    }

    let ns_path = NSString::from_str(&app_path.to_string_lossy());
    let bundle = NSBundle::bundleWithPath(&ns_path)?;
    let bundle_id = bundle
        .bundleIdentifier()
        .map(|s| s.to_string().trim().to_owned())
        .unwrap_or_default();
    let cf_display_name = read_bundle_string_key(&bundle, "CFBundleDisplayName");
    let cf_bundle_name = read_bundle_string_key(&bundle, "CFBundleName");

    let display_name = cf_display_name
        .clone()
        .or_else(|| cf_bundle_name.clone())
        .unwrap_or_else(|| stem.clone());

    let mut aliases = Vec::new();
    for candidate in [cf_display_name, cf_bundle_name, Some(stem)]
        .into_iter()
        .flatten()
    {
        if !candidate.eq_ignore_ascii_case(&display_name)
            && !aliases.iter().any(|a: &String| a.eq_ignore_ascii_case(&candidate))
        {
            aliases.push(candidate);
        }
    }

    Some(AppEntry {
        display_name,
        bundle_name: read_bundle_string_key(&bundle, "CFBundleName"),
        bundle_id,
        app_path: app_path.to_path_buf(),
        aliases,
    })
}

fn upsert_app_entry(by_key: &mut HashMap<String, AppEntry>, entry: AppEntry) {
    let key = if !entry.bundle_id.trim().is_empty() {
        entry.bundle_id.trim().to_lowercase()
    } else {
        fs::canonicalize(&entry.app_path)
            .unwrap_or_else(|_| entry.app_path.clone())
            .to_string_lossy()
            .to_lowercase()
    };

    match by_key.get_mut(&key) {
        Some(existing) => {
            for alias in entry.aliases {
                if !alias.eq_ignore_ascii_case(&existing.display_name)
                    && !existing
                        .aliases
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(&alias))
                {
                    existing.aliases.push(alias);
                }
            }
            if !entry.display_name.eq_ignore_ascii_case(&existing.display_name)
                && !existing
                    .aliases
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(&entry.display_name))
            {
                existing.aliases.push(entry.display_name);
            }
        }
        None => {
            by_key.insert(key, entry);
        }
    }
}
