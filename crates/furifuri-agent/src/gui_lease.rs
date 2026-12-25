//! Shared `Semaphore(1)` GUI lease (`SharedGuiLease`) and sticky per-conversation taint
//! state (`ConversationTaintState`) for safe concurrency between foreground Cascade/text
//! turns and Live-delegated async background tasks.
//!
//! ## Anti-Deadlock Reentrancy Design
//! When a `requires_gui == true` background task acquires [`SharedGuiLease`] at the outer
//! task boundary, it propagates lease ownership via `ToolContext.gui_lease_held = true`
//! (and optionally [`SharedGuiLease::scope_held`] for same-task awaits). Any GUI/AX tool
//! executed inside that task checks `acquire_or_reenter(...)` and re-enters without
//! re-acquiring the outer `Semaphore(1)`, eliminating self-deadlock while still strictly
//! serializing all other concurrent callers (foreground Cascade turns, unleased background
//! tasks, etc.) and honoring `CancellationToken` immediately while waiting.

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::error::AgentError;

static NEXT_GUI_LEASE_ID: AtomicU64 = AtomicU64::new(1);

tokio::task_local! {
    static HELD_GUI_LEASE_ID: u64;
}

/// RAII guard holding a [`SharedGuiLease`] permit (or representing a reentrant pass-through
/// when the enclosing task already owns the lease).
#[derive(Debug)]
pub struct GuiLeaseGuard {
    _permit: Option<OwnedSemaphorePermit>,
    reentrant: bool,
}

impl GuiLeaseGuard {
    /// Returns `true` when this guard represents a reentrant pass-through inside a task that
    /// already holds the outer [`SharedGuiLease`].
    pub fn is_reentrant(&self) -> bool {
        self.reentrant
    }
}

/// Process-shared `Semaphore(1)` lease serializing all desktop GUI / Accessibility reads and
/// writes (`read_ui`, `capture_screen`, `open_app`, `open_url`, `quit_app`, `focus_and_type`,
/// `press_element`, `submit_element`, `run_ui_sequence`).
#[derive(Debug, Clone)]
pub struct SharedGuiLease {
    id: u64,
    semaphore: Arc<Semaphore>,
}

impl Default for SharedGuiLease {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedGuiLease {
    /// Creates a new single-permit (`Semaphore(1)`) GUI lease.
    pub fn new() -> Self {
        Self {
            id: NEXT_GUI_LEASE_ID.fetch_add(1, Ordering::Relaxed),
            semaphore: Arc::new(Semaphore::new(1)),
        }
    }

    /// Returns the number of currently available permits (`1` when free, `0` when held).
    pub fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }

    /// Returns `true` when the current Tokio task is running inside [`Self::scope_held`] for
    /// this exact [`SharedGuiLease`] instance.
    pub fn is_held_in_current_task(&self) -> bool {
        HELD_GUI_LEASE_ID
            .try_with(|&held_id| held_id == self.id)
            .unwrap_or(false)
    }

    /// Runs `fut` inside a task-local scope marking this [`SharedGuiLease`] as already held by
    /// the current Tokio task (caller must hold a live [`GuiLeaseGuard`]).
    pub async fn scope_held<F>(&self, fut: F) -> F::Output
    where
        F: Future,
    {
        HELD_GUI_LEASE_ID.scope(self.id, fut).await
    }

    /// Attempts to acquire the GUI lease without waiting.
    pub fn try_acquire(&self) -> Option<GuiLeaseGuard> {
        Arc::clone(&self.semaphore)
            .try_acquire_owned()
            .ok()
            .map(|permit| GuiLeaseGuard {
                _permit: Some(permit),
                reentrant: false,
            })
    }

    /// Acquires the single GUI permit while reacting immediately to `cancel`.
    ///
    /// Returns [`AgentError::Cancelled`] without blocking if `cancel` is already cancelled or
    /// fires while waiting for another holder to release the lease.
    pub async fn acquire_cancelled(
        &self,
        cancel: &CancellationToken,
    ) -> Result<GuiLeaseGuard, AgentError> {
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        let sem = Arc::clone(&self.semaphore);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(AgentError::Cancelled),
            res = sem.acquire_owned() => match res {
                Ok(permit) => Ok(GuiLeaseGuard {
                    _permit: Some(permit),
                    reentrant: false,
                }),
                Err(_) => Err(AgentError::Cancelled),
            },
        }
    }

    /// Acquires the GUI lease, or returns a zero-cost reentrant guard if `already_held` is
    /// `true` or the current task is executing inside [`Self::scope_held`].
    ///
    /// Always checks `cancel.is_cancelled()` first so cancelled calls fail fast even when
    /// reentering.
    pub async fn acquire_or_reenter(
        &self,
        already_held: bool,
        cancel: &CancellationToken,
    ) -> Result<GuiLeaseGuard, AgentError> {
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        if already_held || self.is_held_in_current_task() {
            return Ok(GuiLeaseGuard {
                _permit: None,
                reentrant: true,
            });
        }
        self.acquire_cancelled(cancel).await
    }
}

/// Thread-safe sticky taint tracker indexed by `conversation_id`, shared across
/// `AgentRuntime`, `LiveTaskBus`, and `LiveCoordinator` so taint propagates bidirectionally
/// between Cascade turns, background delegated tasks, and active Gemini Live sessions.
#[derive(Debug, Clone, Default)]
pub struct ConversationTaintState {
    tainted_conversations: Arc<Mutex<HashSet<String>>>,
}

impl ConversationTaintState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `conversation_id` as sticky-tainted until cleared/reset.
    pub fn mark_tainted(&self, conversation_id: &str) {
        let trimmed = conversation_id.trim();
        if trimmed.is_empty() {
            return;
        }
        self.tainted_conversations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(trimmed.to_owned());
    }

    /// Returns `true` when `conversation_id` has been tainted by any Cascade turn,
    /// background task, tainting tool (`read_ui` / `capture_screen`), or hands-free session.
    pub fn is_tainted(&self, conversation_id: &str) -> bool {
        let trimmed = conversation_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.tainted_conversations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(trimmed)
    }

    /// Clears sticky taint for `conversation_id` (used when deleting or resetting a conversation).
    pub fn clear(&self, conversation_id: &str) {
        self.tainted_conversations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(conversation_id.trim());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn gui_lease_serializes_concurrent_callers_reenters_without_deadlock_and_cancels_waiters()
    {
        let lease = SharedGuiLease::new();
        assert_eq!(lease.available_permits(), 1);

        // 1. Reentrant outer lease (both via `scope_held` and via `already_held = true`) must NOT deadlock.
        let outer_cancel = CancellationToken::new();
        let outer_guard = lease.acquire_cancelled(&outer_cancel).await.unwrap();
        assert!(!outer_guard.is_reentrant());
        assert_eq!(lease.available_permits(), 0);

        let via_flag = lease
            .acquire_or_reenter(true, &outer_cancel)
            .await
            .expect("reentrant flag must not deadlock");
        assert!(via_flag.is_reentrant());
        drop(via_flag);

        lease
            .scope_held(async {
                assert!(lease.is_held_in_current_task());
                let via_scope = lease
                    .acquire_or_reenter(false, &outer_cancel)
                    .await
                    .expect("task_local scope must not deadlock");
                assert!(via_scope.is_reentrant());
            })
            .await;

        // 2. Cancelled waiter while lease is held must exit immediately without blocking.
        let waiter_cancel = CancellationToken::new();
        let trigger = waiter_cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let err = lease
            .acquire_cancelled(&waiter_cancel)
            .await
            .expect_err("cancelled waiter must fail fast");
        assert!(matches!(err, AgentError::Cancelled));
        assert!(
            started.elapsed() < Duration::from_millis(120),
            "cancelled waiter took too long: {:?}",
            started.elapsed()
        );

        drop(outer_guard);
        assert_eq!(lease.available_permits(), 1);

        // 3. Two concurrent unleased callers strictly serialize with max concurrency == 1.
        let active = Arc::new(AtomicUsize::new(0));
        let max_observed = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let l = lease.clone();
            let active_c = Arc::clone(&active);
            let max_c = Arc::clone(&max_observed);
            handles.push(tokio::spawn(async move {
                let tok = CancellationToken::new();
                let _g = l.acquire_cancelled(&tok).await.unwrap();
                let cur = active_c.fetch_add(1, Ordering::AcqRel) + 1;
                max_c.fetch_max(cur, Ordering::AcqRel);
                tokio::time::sleep(Duration::from_millis(15)).await;
                active_c.fetch_sub(1, Ordering::AcqRel);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(max_observed.load(Ordering::Acquire), 1);
        assert_eq!(lease.available_permits(), 1);
    }

    #[test]
    fn conversation_taint_state_is_sticky_per_conversation() {
        let state = ConversationTaintState::new();
        assert!(!state.is_tainted("conv-1"));
        assert!(!state.is_tainted("conv-2"));

        state.mark_tainted("conv-1");
        assert!(state.is_tainted("conv-1"));
        assert!(!state.is_tainted("conv-2"));

        state.clear("conv-1");
        assert!(!state.is_tainted("conv-1"));
    }
}
