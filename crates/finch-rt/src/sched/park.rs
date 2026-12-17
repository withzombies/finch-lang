//! Generation-counted task parking state machine (`book/scheduler.md`).
//!
//! Solves the "dangerous interval before sleep" where readiness, cancellation,
//! timeout, close, or a committed lock/semaphore grant arrives after a task
//! publishes its wait registration (`Parking(gen)`) but before the executing
//! worker finishes saving the task's CPU registers onto its scheduler stack.
//!
//! State transitions (all synchronized under one `Mutex`):
//! - `Running` -> `Parking(gen)` via `prepare_wait`
//! - `Parking(gen)` + wake/cancel -> record `pending_wake = true` (do NOT enqueue!)
//! - `Parking(gen)` + retry succeeds before switch -> `Running`, bump `gen`
//! - `Parking(gen)` + scheduler owns saved context (`commit_park_after_switch`):
//!     - if `pending_wake` (or unmasked cancel): `Runnable` + enqueue ONCE
//!     - else: `Parked(gen)`
//! - `Parked(gen)` + wake/cancel -> `Runnable` + enqueue ONCE
//! - `Runnable` + worker claims task (`claim_runnable`) -> `Running`
//! - Any stale `gen` event -> ignored without state change
//!
//! Committed grants (`WakeReason::Grant { payload }`) are stored independently of
//! wake/cancellation flags so simultaneous cancellation and grant preserve BOTH facts.

use std::sync::Mutex;

/// Execution/wait lifecycle state of a green thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkState {
    /// Currently executing on its owning OS worker.
    Running,
    /// Wait registration published with `generation`; worker is retrying/switching out.
    Parking { generation: u64 },
    /// Context saved and owned by scheduler; waiting to be woken on `generation`.
    Parked { generation: u64 },
    /// Enqueued on a scheduler run queue, awaiting claim by a worker.
    Runnable,
    /// Task has finished executing; stack is reclaimed by the scheduler.
    Completed,
}

/// Reason a wait registration was woken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeReason {
    /// I/O, channel, timer, or manual readiness arrived.
    Ready,
    /// Task or scope cancellation arrived (`scope_id == 0` for untargeted cancel).
    Cancelled { scope_id: u64 },
    /// Wait timeout expired.
    TimedOut,
    /// Underlying resource (socket, listener, file, channel) was closed.
    Closed,
    /// A committed ownership grant (e.g. `Mutex` or `Semaphore` permit) was assigned.
    Grant { payload: usize },
}

/// Compact bitmask of all wake reasons observed during a wait cycle.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WakeReasons(u8);

impl WakeReasons {
    pub const EMPTY: Self = Self(0);
    pub const READY: Self = Self(1 << 0);
    pub const CANCELLED: Self = Self(1 << 1);
    pub const TIMED_OUT: Self = Self(1 << 2);
    pub const CLOSED: Self = Self(1 << 3);
    pub const GRANT: Self = Self(1 << 4);

    /// Inserts `other` bits into `self`.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Returns `true` if all bits of `other` are set.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns `true` if no wake reason bit is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Decision returned by `wake` or `request_cancel` indicating whether the caller
/// must enqueue the task onto the scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeDecision {
    /// Event generation did not match the current wait or task was not waiting.
    IgnoredStale,
    /// Event was recorded while the task was still `Parking`, `Runnable`, or masked.
    /// Caller MUST NOT enqueue the task.
    RecordedPending,
    /// Transitioned `Parked -> Runnable`; caller MUST enqueue the task exactly once.
    EnqueueOnce,
}

/// Decision returned by `commit_park_after_switch` on the worker's scheduler stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkCommit {
    /// Task transitioned `Parking -> Parked`; leave it off run queues.
    Parked,
    /// A wake or unmasked cancel arrived during `Parking`; transitioned `Parking -> Runnable`,
    /// so the worker MUST enqueue the task immediately once.
    EnqueueNow,
}

/// Complete outcome retired when a wait finishes (either after resume or after a
/// pre-switch retry succeeds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitOutcome {
    /// Combined wake reason flags observed for this wait generation.
    pub reasons: WakeReasons,
    /// Committed grant payload, preserved even when cancellation also arrived.
    pub committed_grant: Option<usize>,
    /// Whether unmasked cancellation is currently active on the task.
    pub cancel_requested: bool,
    /// First recorded targeted scope cancellation ID, if any (`0` if untargeted).
    pub targeted_cancel_scope: u64,
}

#[derive(Debug)]
pub(crate) struct ParkInner {
    state: ParkState,
    generation: u64,
    pending_wake: bool,
    pending_reasons: WakeReasons,
    committed_grant: Option<usize>,
    unconditional_cancel: bool,
    targeted_scopes: Vec<u64>,
    cancel_requested: bool,
    targeted_cancel_scope: u64,
    cancel_mask_depth: u32,
    park_respect_cancel: bool,
    total_enqueues: usize,
}

impl ParkInner {
    pub(crate) fn new_runnable() -> Self {
        Self {
            state: ParkState::Runnable,
            generation: 0,
            pending_wake: false,
            pending_reasons: WakeReasons::EMPTY,
            committed_grant: None,
            unconditional_cancel: false,
            targeted_scopes: Vec::new(),
            cancel_requested: false,
            targeted_cancel_scope: 0,
            cancel_mask_depth: 0,
            park_respect_cancel: true,
            total_enqueues: 1,
        }
    }

    pub(crate) fn new_running() -> Self {
        Self {
            state: ParkState::Running,
            generation: 0,
            pending_wake: false,
            pending_reasons: WakeReasons::EMPTY,
            committed_grant: None,
            unconditional_cancel: false,
            targeted_scopes: Vec::new(),
            cancel_requested: false,
            targeted_cancel_scope: 0,
            cancel_mask_depth: 0,
            park_respect_cancel: true,
            total_enqueues: 0,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn state(&self) -> ParkState {
        self.state
    }

    pub(crate) fn claim_runnable(&mut self) -> Result<(), ParkState> {
        if self.state == ParkState::Runnable {
            self.state = ParkState::Running;
            Ok(())
        } else {
            Err(self.state)
        }
    }

    pub(crate) fn commit_yield_after_switch(&mut self) {
        assert_eq!(
            self.state,
            ParkState::Running,
            "commit_yield_after_switch requires Running state, found {:?}",
            self.state
        );
        self.state = ParkState::Runnable;
        self.total_enqueues += 1;
    }

    pub(crate) fn mark_completed(&mut self) {
        self.state = ParkState::Completed;
        self.generation = self.generation.wrapping_add(1);
    }

    fn record_cancel(&mut self, scope_id: u64) {
        if scope_id == 0 {
            self.unconditional_cancel = true;
        } else if !self.targeted_scopes.contains(&scope_id) {
            self.targeted_scopes.push(scope_id);
        }
        self.recompute_cancel_flags();
    }

    fn recompute_cancel_flags(&mut self) {
        self.cancel_requested = self.unconditional_cancel || !self.targeted_scopes.is_empty();
        self.targeted_cancel_scope = self.targeted_scopes.first().copied().unwrap_or(0);
    }
}

/// Synchronized generation-counted parking handshake for a single green thread.
#[derive(Debug)]
pub struct ParkStateMachine {
    inner: Mutex<ParkInner>,
}

impl ParkStateMachine {
    /// Creates a new state machine initialized in `Runnable` (for a freshly spawned task).
    pub fn new_runnable() -> Self {
        Self {
            inner: Mutex::new(ParkInner::new_runnable()),
        }
    }

    /// Creates a new state machine initialized in `Running` (useful for unit tests).
    pub fn new_running() -> Self {
        Self {
            inner: Mutex::new(ParkInner::new_running()),
        }
    }

    /// Returns a snapshot of the current `ParkState`.
    pub fn state(&self) -> ParkState {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).state
    }

    /// Returns the current wait generation counter.
    pub fn generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Returns the total number of times this task transitioned into `Runnable`.
    pub fn total_enqueues(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_enqueues
    }

    /// Returns `true` if cancellation was requested and is currently unmasked.
    pub fn is_cancel_active(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cancel_requested && inner.cancel_mask_depth == 0
    }

    /// Returns `true` if cancellation was requested (even if currently masked).
    pub fn is_cancel_sticky(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_requested
    }

    /// Returns the targeted cancellation scope ID (`0` if untargeted or not cancelled).
    pub fn targeted_cancel_scope(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .targeted_cancel_scope
    }

    /// Sets or clears cancellation masking (supports nested `scoped` cleanup masks).
    ///
    /// Returns the previous mask state (`true` if previously masked).
    pub fn set_cancel_masked(&self, masked: bool) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let was_masked = inner.cancel_mask_depth > 0;
        if masked {
            inner.cancel_mask_depth = inner.cancel_mask_depth.saturating_add(1);
        } else {
            inner.cancel_mask_depth = inner.cancel_mask_depth.saturating_sub(1);
        }
        was_masked
    }

    /// Returns `true` if cancellation is currently masked (`cancel_mask_depth > 0`).
    pub fn is_cancel_masked(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_mask_depth
            > 0
    }

    /// Returns `true` if unconditional (ancestor/task) cancellation has been requested.
    pub fn has_unconditional_cancel(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unconditional_cancel
    }

    /// Removes a targeted scope cancellation once its owning scope has drained.
    ///
    /// Unconditional cancellation and outer targeted scopes remain intact.
    pub fn consume_targeted_cancel(&self, scope_id: u64) -> bool {
        if scope_id == 0 {
            return false;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = inner.targeted_scopes.iter().position(|&id| id == scope_id) {
            inner.targeted_scopes.remove(pos);
            inner.recompute_cancel_flags();
            true
        } else {
            false
        }
    }

    /// Transitions `Running -> Parking(gen)` and returns the fresh wait `generation`.
    ///
    /// Callers MUST publish wait interest with this `generation`, then recheck
    /// cancellation and retry the nonblocking operation before switching out.
    pub fn prepare_wait(&self) -> u64 {
        self.prepare_wait_with_cancel_policy(true)
    }

    /// Transitions `Running -> Parking(gen)` with an explicit cancellation wake policy.
    ///
    /// When `respect_cancel` is `false` (e.g. an uninterruptible or masked wait),
    /// cancellation requests are still recorded without waking the parked task.
    pub fn prepare_wait_with_cancel_policy(&self, respect_cancel: bool) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            inner.state,
            ParkState::Running,
            "prepare_wait requires Running state, found {:?}",
            inner.state
        );
        inner.generation = inner.generation.wrapping_add(1);
        let gen_id = inner.generation;
        inner.state = ParkState::Parking { generation: gen_id };
        inner.pending_wake = false;
        inner.pending_reasons = WakeReasons::EMPTY;
        inner.committed_grant = None;
        inner.park_respect_cancel = respect_cancel;
        gen_id
    }

    /// Delivers a generation-tagged wake event (readiness, timeout, close, grant, or cancel).
    ///
    /// - Events for an old generation are ignored (`WakeDecision::IgnoredStale`).
    /// - Events arriving during `Parking(gen)` set `pending_wake = true` WITHOUT enqueuing.
    /// - Events arriving during `Parked(gen)` transition to `Runnable` and return `EnqueueOnce`.
    /// - Committed grants and cancellation arriving together both persist without double-enqueue.
    pub fn wake(&self, expected_gen: u64, reason: WakeReason) -> WakeDecision {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.generation != expected_gen {
            return WakeDecision::IgnoredStale;
        }

        match reason {
            WakeReason::Ready => inner.pending_reasons.insert(WakeReasons::READY),
            WakeReason::TimedOut => inner.pending_reasons.insert(WakeReasons::TIMED_OUT),
            WakeReason::Closed => inner.pending_reasons.insert(WakeReasons::CLOSED),
            WakeReason::Grant { payload } => {
                inner.pending_reasons.insert(WakeReasons::GRANT);
                inner.committed_grant = Some(payload);
            }
            WakeReason::Cancelled { scope_id } => {
                inner.record_cancel(scope_id);
                if inner.cancel_mask_depth > 0 || !inner.park_respect_cancel {
                    return WakeDecision::RecordedPending;
                }
                inner.pending_reasons.insert(WakeReasons::CANCELLED);
            }
        }

        match inner.state {
            ParkState::Parking { generation } if generation == expected_gen => {
                inner.pending_wake = true;
                WakeDecision::RecordedPending
            }
            ParkState::Parked { generation } if generation == expected_gen => {
                inner.state = ParkState::Runnable;
                inner.total_enqueues += 1;
                WakeDecision::EnqueueOnce
            }
            ParkState::Runnable => WakeDecision::RecordedPending,
            ParkState::Running
            | ParkState::Completed
            | ParkState::Parking { .. }
            | ParkState::Parked { .. } => WakeDecision::IgnoredStale,
        }
    }

    /// Requests sticky task cancellation independently of the active wait generation.
    ///
    /// If cancellation is currently masked (`onExit` / drain), records the cause
    /// without waking the masked wait (`book/scheduler.md#interrupting-a-wait`).
    pub fn request_cancel(&self, scope_id: u64) -> WakeDecision {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.record_cancel(scope_id);
        if inner.cancel_mask_depth > 0 || !inner.park_respect_cancel {
            return WakeDecision::RecordedPending;
        }
        inner.pending_reasons.insert(WakeReasons::CANCELLED);

        match inner.state {
            ParkState::Parking { .. } => {
                inner.pending_wake = true;
                WakeDecision::RecordedPending
            }
            ParkState::Parked { .. } => {
                inner.state = ParkState::Runnable;
                inner.total_enqueues += 1;
                WakeDecision::EnqueueOnce
            }
            ParkState::Runnable | ParkState::Running | ParkState::Completed => {
                WakeDecision::RecordedPending
            }
        }
    }

    /// Retires a `Parking(gen)` registration before switching when a nonblocking retry
    /// succeeds (or immediate cancellation/close is observed prior to switching).
    ///
    /// Bumps the generation so any late event targeting `expected_gen` is discarded as stale,
    /// and returns any `committed_grant` or `cancel_requested` observed in the interim.
    pub fn abort_wait_before_switch(&self, expected_gen: u64) -> WaitOutcome {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            inner.state,
            ParkState::Parking {
                generation: expected_gen
            },
            "abort_wait_before_switch requires Parking({expected_gen}), found {:?}",
            inner.state
        );
        let outcome = WaitOutcome {
            reasons: inner.pending_reasons,
            committed_grant: inner.committed_grant.take(),
            cancel_requested: inner.cancel_requested && inner.cancel_mask_depth == 0,
            targeted_cancel_scope: inner.targeted_cancel_scope,
        };
        inner.state = ParkState::Running;
        inner.generation = inner.generation.wrapping_add(1);
        inner.pending_wake = false;
        inner.pending_reasons = WakeReasons::EMPTY;
        inner.park_respect_cancel = true;
        outcome
    }

    /// Called ONLY on the worker's scheduler stack after `context_switch` has saved
    /// the task's registers.
    ///
    /// Transitions `Parking(gen) -> Runnable` (returning `EnqueueNow`) if a wake or
    /// unmasked cancellation arrived before the switch completed, otherwise enters
    /// `Parked(gen)` (returning `Parked`).
    pub fn commit_park_after_switch(&self, expected_gen: u64) -> ParkCommit {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            inner.state,
            ParkState::Parking {
                generation: expected_gen
            },
            "commit_park_after_switch requires Parking({expected_gen}), found {:?}",
            inner.state
        );
        let unmasked_cancel =
            inner.park_respect_cancel && inner.cancel_requested && inner.cancel_mask_depth == 0;
        if inner.pending_wake || unmasked_cancel {
            if unmasked_cancel {
                inner.pending_reasons.insert(WakeReasons::CANCELLED);
            }
            inner.state = ParkState::Runnable;
            inner.total_enqueues += 1;
            ParkCommit::EnqueueNow
        } else {
            inner.state = ParkState::Parked {
                generation: expected_gen,
            };
            ParkCommit::Parked
        }
    }

    /// Transitions `Running -> Runnable` on cooperative yield from the scheduler stack.
    pub fn commit_yield_after_switch(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .commit_yield_after_switch();
    }

    /// Claims a `Runnable` task for exclusive execution on one OS worker (`Runnable -> Running`).
    pub fn claim_runnable(&self) -> Result<(), ParkState> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .claim_runnable()
    }

    /// Retires the completed wait generation after the task resumes execution.
    ///
    /// Advances `generation` so any duplicate late event for `expected_gen` is ignored,
    /// and returns both any `committed_grant` and any pending unmasked cancellation.
    pub fn retire_after_resume(&self, expected_gen: u64) -> WaitOutcome {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            inner.state,
            ParkState::Running,
            "retire_after_resume requires Running state, found {:?}",
            inner.state
        );
        debug_assert_eq!(inner.generation, expected_gen);
        let outcome = WaitOutcome {
            reasons: inner.pending_reasons,
            committed_grant: inner.committed_grant.take(),
            cancel_requested: inner.cancel_requested && inner.cancel_mask_depth == 0,
            targeted_cancel_scope: inner.targeted_cancel_scope,
        };
        inner.generation = inner.generation.wrapping_add(1);
        inner.pending_wake = false;
        inner.pending_reasons = WakeReasons::EMPTY;
        inner.park_respect_cancel = true;
        outcome
    }

    /// Marks the task `Completed` on the scheduler stack after its entry finishes.
    pub fn mark_completed(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mark_completed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_during_parking_defers_enqueue_until_scheduler_owns_context() {
        let pm = ParkStateMachine::new_running();
        let gen1 = pm.prepare_wait();
        assert_eq!(pm.state(), ParkState::Parking { generation: gen1 });

        // Wake arrives BEFORE context switch finishes: must NOT enqueue yet!
        assert_eq!(
            pm.wake(gen1, WakeReason::Ready),
            WakeDecision::RecordedPending
        );
        assert_eq!(pm.total_enqueues(), 0);

        // Scheduler finishes saving context: immediately transitions to Runnable & enqueues once.
        assert_eq!(pm.commit_park_after_switch(gen1), ParkCommit::EnqueueNow);
        assert_eq!(pm.state(), ParkState::Runnable);
        assert_eq!(pm.total_enqueues(), 1);

        // Duplicate wake while already Runnable does NOT double-enqueue.
        assert_eq!(
            pm.wake(gen1, WakeReason::Ready),
            WakeDecision::RecordedPending
        );
        assert_eq!(pm.total_enqueues(), 1);

        pm.claim_runnable().expect("claim");
        let outcome = pm.retire_after_resume(gen1);
        assert!(outcome.reasons.contains(WakeReasons::READY));
        assert!(!outcome.cancel_requested);

        // Stale event for gen1 is ignored after retirement.
        let gen2 = pm.prepare_wait();
        assert_eq!(pm.commit_park_after_switch(gen2), ParkCommit::Parked);
        assert_eq!(pm.wake(gen1, WakeReason::Ready), WakeDecision::IgnoredStale);
        assert_eq!(pm.state(), ParkState::Parked { generation: gen2 });
    }

    #[test]
    fn committed_grant_and_cancellation_both_preserved_with_single_enqueue() {
        let pm = ParkStateMachine::new_running();
        let gen1 = pm.prepare_wait();
        assert_eq!(pm.commit_park_after_switch(gen1), ParkCommit::Parked);

        // Grant arrives first -> transitions Parked -> Runnable and enqueues once.
        assert_eq!(
            pm.wake(
                gen1,
                WakeReason::Grant {
                    payload: 0xDEAD_BEEF
                }
            ),
            WakeDecision::EnqueueOnce
        );
        assert_eq!(pm.total_enqueues(), 1);

        // Cancellation arrives before dispatch -> recorded without second enqueue!
        assert_eq!(pm.request_cancel(77), WakeDecision::RecordedPending);
        assert_eq!(pm.total_enqueues(), 1);

        pm.claim_runnable().expect("claim");
        let outcome = pm.retire_after_resume(gen1);
        assert_eq!(outcome.committed_grant, Some(0xDEAD_BEEF));
        assert!(outcome.cancel_requested);
        assert_eq!(outcome.targeted_cancel_scope, 77);
        assert!(outcome.reasons.contains(WakeReasons::GRANT));
        assert!(outcome.reasons.contains(WakeReasons::CANCELLED));
    }

    #[test]
    fn masked_cleanup_leaves_cancel_pending_without_waking() {
        let pm = ParkStateMachine::new_running();
        assert!(!pm.set_cancel_masked(true));
        let gen1 = pm.prepare_wait();
        assert_eq!(pm.commit_park_after_switch(gen1), ParkCommit::Parked);

        // Cancel arrives during masked drain: stays Parked!
        assert_eq!(pm.request_cancel(9), WakeDecision::RecordedPending);
        assert_eq!(pm.state(), ParkState::Parked { generation: gen1 });
        assert!(!pm.is_cancel_active());
        assert!(pm.is_cancel_sticky());

        // Drain completion wakes it normally.
        assert_eq!(pm.wake(gen1, WakeReason::Ready), WakeDecision::EnqueueOnce);
        pm.claim_runnable().unwrap();
        let outcome = pm.retire_after_resume(gen1);
        assert!(!outcome.cancel_requested);

        // Unmasking restores pending cancellation visibility.
        assert!(pm.set_cancel_masked(false));
        assert!(pm.is_cancel_active());
        assert_eq!(pm.targeted_cancel_scope(), 9);
    }

    #[test]
    fn park_state_machine_recovers_from_poisoned_mutex() {
        use std::sync::Arc;

        let pm = Arc::new(ParkStateMachine::new_running());
        let pm_clone = Arc::clone(&pm);
        let _ = std::thread::spawn(move || {
            let _g = pm_clone.inner.lock().unwrap();
            panic!("poison park mutex");
        })
        .join();
        assert!(pm.inner.is_poisoned());

        assert_eq!(pm.state(), ParkState::Running);
        let gen1 = pm.prepare_wait();
        assert_eq!(pm.generation(), gen1);
        assert_eq!(pm.commit_park_after_switch(gen1), ParkCommit::Parked);
        assert_eq!(pm.wake(gen1, WakeReason::Ready), WakeDecision::EnqueueOnce);
        pm.claim_runnable().unwrap();
        let outcome = pm.retire_after_resume(gen1);
        assert!(outcome.reasons.contains(WakeReasons::READY));
        pm.mark_completed();
        assert_eq!(pm.state(), ParkState::Completed);
    }
}
