//! Generation-counted task parking state machine (`guide/src/green-threads.md`).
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

use crate::sched::requests::Requests;
use crate::scope::deadline::Deadline;
use crate::sync::bridge::{Interruption, PendingWait, ScopeId};
use crate::sync::hold::Hold;
use crate::sync::interruptions::PendingInterruptions;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// When a pending cancellation should wake a parked task. A drain can
/// forward cancellation to its children while its own cleanup stays masked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitPolicy {
    FollowMask,
    IgnoreCancellation,
    ForwardToChildren,
}

impl WaitPolicy {
    pub(crate) fn normal(respect_cancel: bool) -> Self {
        if respect_cancel {
            Self::FollowMask
        } else {
            Self::IgnoreCancellation
        }
    }

    pub(crate) fn wakes_on_cancel(self, masked: bool) -> bool {
        match self {
            Self::FollowMask => !masked,
            Self::IgnoreCancellation => false,
            Self::ForwardToChildren => true,
        }
    }
}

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
    signals: PendingInterruptions,
    hold: Hold,
    wait_policy: WaitPolicy,
    total_enqueues: usize,
}

impl ParkInner {
    pub(crate) fn new_runnable() -> Self {
        Self {
            state: ParkState::Runnable,
            total_enqueues: 1,
            ..Self::new_running()
        }
    }

    pub(crate) fn new_running() -> Self {
        Self {
            state: ParkState::Running,
            generation: 0,
            pending_wake: false,
            pending_reasons: WakeReasons::EMPTY,
            committed_grant: None,
            signals: PendingInterruptions::default(),
            hold: Hold::default(),
            wait_policy: WaitPolicy::FollowMask,
            total_enqueues: 0,
        }
    }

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

    /// Publish before releasing the park lock. A delivery that loses a
    /// generation race and removal of only one target both need the
    /// actual remaining signal set, regardless of the wake decision.
    pub(crate) fn update_signals<R>(
        &mut self,
        flag: &AtomicBool,
        change: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let result = change(self);
        flag.store(self.is_cancel_sticky(), Ordering::Release);
        result
    }

    pub(crate) fn consume_targeted_cancel(&mut self, scope_id: u64) -> bool {
        self.signals.consume(ScopeId(scope_id))
    }

    fn record_cancel(&mut self, scope_id: u64) {
        self.signals.record(if scope_id == 0 {
            Interruption::Cancelled
        } else {
            Interruption::Targeted(ScopeId(scope_id))
        });
    }

    pub(crate) fn total_enqueues(&self) -> usize {
        self.total_enqueues
    }

    pub(crate) fn is_cancel_active(&self) -> bool {
        self.interruption(WaitPolicy::FollowMask, None).is_some()
    }

    pub(crate) fn is_cancel_sticky(&self) -> bool {
        self.signals.any()
    }

    pub(crate) fn set_cancel_masked(&mut self, masked: bool) -> bool {
        self.hold.set_cleanup(masked)
    }

    fn interruption(&self, policy: WaitPolicy, local: Option<ScopeId>) -> Option<Interruption> {
        self.hold.pending(&self.signals, policy, local)
    }

    pub(crate) fn begin_callback(&mut self, mark: ScopeId, limit: Option<Deadline>) {
        self.hold.begin_callback(mark, limit);
    }

    pub(crate) fn end_callback(&mut self) -> Option<Deadline> {
        self.hold.end_callback()
    }

    pub(crate) fn prepare_with_policy(&mut self, policy: WaitPolicy) -> u64 {
        assert_eq!(
            self.state,
            ParkState::Running,
            "prepare_wait requires Running state, found {:?}",
            self.state
        );
        self.generation = self.generation.wrapping_add(1);
        let gen_id = self.generation;
        self.state = ParkState::Parking { generation: gen_id };
        self.pending_wake = false;
        self.pending_reasons = WakeReasons::EMPTY;
        self.committed_grant = None;
        self.wait_policy = policy;
        gen_id
    }

    pub(crate) fn wake(&mut self, expected_gen: u64, reason: WakeReason) -> WakeDecision {
        if self.generation != expected_gen {
            return WakeDecision::IgnoredStale;
        }

        match reason {
            WakeReason::Ready => self.pending_reasons.insert(WakeReasons::READY),
            WakeReason::TimedOut => self.pending_reasons.insert(WakeReasons::TIMED_OUT),
            WakeReason::Closed => self.pending_reasons.insert(WakeReasons::CLOSED),
            WakeReason::Grant { payload } => {
                self.pending_reasons.insert(WakeReasons::GRANT);
                self.committed_grant = Some(payload);
            }
            WakeReason::Cancelled { scope_id } => {
                self.record_cancel(scope_id);
                if !self.cancel_wakes_waiter() {
                    return WakeDecision::RecordedPending;
                }
                self.pending_reasons.insert(WakeReasons::CANCELLED);
            }
        }
        self.deliver_wake()
    }

    pub(crate) fn request_cancel(&mut self, scope_id: u64) -> WakeDecision {
        self.record_cancel(scope_id);
        if !self.cancel_wakes_waiter() {
            return WakeDecision::RecordedPending;
        }
        self.pending_reasons.insert(WakeReasons::CANCELLED);
        // A cancellation stays pending even between wait generations.
        match self.deliver_wake() {
            WakeDecision::IgnoredStale => WakeDecision::RecordedPending,
            decision => decision,
        }
    }

    fn cancel_wakes_waiter(&self) -> bool {
        self.interruption(self.wait_policy, None).is_some()
    }

    // Both a readiness event and a cancellation must respect the same
    // handover. Enqueuing before the worker saves the context is invalid.
    fn deliver_wake(&mut self) -> WakeDecision {
        match self.state {
            ParkState::Parking { .. } => {
                self.pending_wake = true;
                WakeDecision::RecordedPending
            }
            ParkState::Parked { .. } => {
                self.state = ParkState::Runnable;
                self.total_enqueues += 1;
                WakeDecision::EnqueueOnce
            }
            ParkState::Runnable => WakeDecision::RecordedPending,
            ParkState::Running | ParkState::Completed => WakeDecision::IgnoredStale,
        }
    }

    pub(crate) fn abort_wait_before_switch(&mut self, expected_gen: u64) -> WaitOutcome {
        assert_eq!(
            self.state,
            ParkState::Parking {
                generation: expected_gen
            }
        );
        self.state = ParkState::Running;
        self.retire_after_resume(expected_gen)
    }

    pub(crate) fn commit_park_after_switch(&mut self, expected_gen: u64) -> ParkCommit {
        assert_eq!(
            self.state,
            ParkState::Parking {
                generation: expected_gen
            },
            "commit_park_after_switch requires Parking({expected_gen}), found {:?}",
            self.state
        );
        let wake_for_cancel = self.cancel_wakes_waiter();
        if self.pending_wake || wake_for_cancel {
            if wake_for_cancel {
                self.pending_reasons.insert(WakeReasons::CANCELLED);
            }
            self.state = ParkState::Runnable;
            self.total_enqueues += 1;
            ParkCommit::EnqueueNow
        } else {
            self.state = ParkState::Parked {
                generation: expected_gen,
            };
            ParkCommit::Parked
        }
    }

    pub(crate) fn retire_after_resume(&mut self, expected_gen: u64) -> WaitOutcome {
        assert_eq!(
            self.state,
            ParkState::Running,
            "retire_after_resume requires Running state, found {:?}",
            self.state
        );
        debug_assert_eq!(self.generation, expected_gen);
        let outcome = WaitOutcome {
            reasons: self.pending_reasons,
            committed_grant: self.committed_grant.take(),
            cancel_requested: self.is_cancel_active(),
            targeted_cancel_scope: self.signals.first_target(),
        };
        self.generation = self.generation.wrapping_add(1);
        self.pending_wake = false;
        self.pending_reasons = WakeReasons::EMPTY;
        self.wait_policy = WaitPolicy::FollowMask;
        outcome
    }
}

/// Synchronized generation-counted parking handshake for a single green thread.
#[derive(Debug)]
pub struct ParkStateMachine {
    inner: Mutex<ParkInner>,
    // A loop usually has no cancellation to examine. Publish just the
    // presence of a signal under the same lock that orders its delivery
    // and retirement. Targets and mask depth stay behind that lock.
    has_signal: AtomicBool,
    /// What the loops of the task test. It is here so that no signal can be
    /// recorded without it. The task and the collector use the other bits.
    pub(crate) requests: Requests,
}

impl ParkStateMachine {
    /// Every change of the signals goes this way.
    fn change_signals<R>(&self, change: impl FnOnce(&mut ParkInner) -> R) -> R {
        let result = self.lock().update_signals(&self.has_signal, change);
        if self.is_cancel_sticky() {
            self.requests.raise(Requests::CANCEL);
        }
        result
    }

    /// A signal may act again that a cleanup or a key callback held back.
    /// A loop in there has cleared the bit.
    fn raise_if_active(&self) {
        if self.is_cancel_active() {
            self.requests.raise(Requests::CANCEL);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ParkInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Creates a new state machine initialized in `Runnable` (for a freshly spawned task).
    pub fn new_runnable() -> Self {
        Self {
            inner: Mutex::new(ParkInner::new_runnable()),
            has_signal: AtomicBool::new(false),
            requests: Requests::new(),
        }
    }

    /// Creates a new state machine initialized in `Running` (useful for unit tests).
    pub fn new_running() -> Self {
        Self {
            inner: Mutex::new(ParkInner::new_running()),
            has_signal: AtomicBool::new(false),
            requests: Requests::new(),
        }
    }

    /// Returns a snapshot of the current `ParkState`.
    pub fn state(&self) -> ParkState {
        self.lock().state()
    }

    /// Returns the current wait generation counter.
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// Returns the total number of times this task transitioned into `Runnable`.
    pub fn total_enqueues(&self) -> usize {
        self.lock().total_enqueues()
    }

    /// Returns `true` if cancellation was requested and is currently unmasked.
    pub fn is_cancel_active(&self) -> bool {
        self.is_cancel_sticky() && self.lock().is_cancel_active()
    }

    /// Returns `true` if cancellation was requested (even if currently masked).
    pub fn is_cancel_sticky(&self) -> bool {
        self.has_signal.load(Ordering::Acquire)
    }

    /// Returns the targeted cancellation scope ID (`0` if untargeted or not cancelled).
    pub fn targeted_cancel_scope(&self) -> u64 {
        self.lock().signals.first_target()
    }

    /// Sets or clears cancellation masking (supports nested `scoped` cleanup masks).
    ///
    /// Returns the previous mask state (`true` if previously masked).
    pub fn set_cancel_masked(&self, masked: bool) -> bool {
        let previous = self.lock().set_cancel_masked(masked);
        if !masked {
            self.raise_if_active();
        }
        previous
    }

    /// Returns `true` while a cleanup holds back every cancellation.
    pub fn is_cancel_masked(&self) -> bool {
        self.lock().hold.in_cleanup()
    }

    /// Hold back what comes from outside of a key callback. `mark` is a fresh
    /// scope ID and `limit` the deadline around the task.
    pub(crate) fn begin_callback(&self, mark: ScopeId, limit: Option<Deadline>) {
        self.lock().begin_callback(mark, limit);
    }

    /// Let everything act again that an outer callback does not hold back.
    pub(crate) fn end_callback(&self) -> Option<Deadline> {
        let limit = self.lock().end_callback();
        self.raise_if_active();
        limit
    }

    pub(crate) fn hold_mark(&self) -> Option<ScopeId> {
        self.lock().hold.mark()
    }

    /// The current wait, unless a signal ends it. The hold belongs to the same
    /// moment.
    pub(crate) fn pending_wait(&self) -> Option<PendingWait> {
        let inner = self.lock();
        inner.hold.pending_wait(&inner.signals)
    }

    /// Returns `true` if unconditional (ancestor/task) cancellation has been requested.
    pub fn has_unconditional_cancel(&self) -> bool {
        self.lock().signals.cancelled()
    }

    /// Removes a targeted scope cancellation once its owning scope has drained.
    ///
    /// Unconditional cancellation and outer targeted scopes remain intact.
    pub fn consume_targeted_cancel(&self, scope_id: u64) -> bool {
        if scope_id == 0 {
            return false;
        }
        self.change_signals(|inner| inner.consume_targeted_cancel(scope_id))
    }

    /// Scope waits and descriptor waits observe the same pending signals.
    pub(crate) fn interruption(
        &self,
        policy: WaitPolicy,
        local: Option<ScopeId>,
    ) -> Option<Interruption> {
        if !self.is_cancel_sticky() {
            return None;
        }
        self.lock().interruption(policy, local)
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
        self.prepare_with_policy(WaitPolicy::normal(respect_cancel))
    }

    pub(crate) fn prepare_with_policy(&self, policy: WaitPolicy) -> u64 {
        self.lock().prepare_with_policy(policy)
    }

    /// Delivers a generation-tagged wake event (readiness, timeout, close, grant, or cancel).
    ///
    /// - Events for an old generation are ignored (`WakeDecision::IgnoredStale`).
    /// - Events arriving during `Parking(gen)` set `pending_wake = true` WITHOUT enqueuing.
    /// - Events arriving during `Parked(gen)` transition to `Runnable` and return `EnqueueOnce`.
    /// - Committed grants and cancellation arriving together both persist without double-enqueue.
    pub fn wake(&self, expected_gen: u64, reason: WakeReason) -> WakeDecision {
        if matches!(reason, WakeReason::Cancelled { .. }) {
            self.change_signals(|inner| inner.wake(expected_gen, reason))
        } else {
            self.lock().wake(expected_gen, reason)
        }
    }

    /// Requests sticky task cancellation independently of the active wait generation.
    ///
    /// A masked wait normally records the cause without waking. Only a drain
    /// still responsible for forwarding cancellation requests a wake.
    pub fn request_cancel(&self, scope_id: u64) -> WakeDecision {
        self.change_signals(|inner| inner.request_cancel(scope_id))
    }

    /// Retires a `Parking(gen)` registration before switching when a nonblocking retry
    /// succeeds (or immediate cancellation/close is observed prior to switching).
    ///
    /// Bumps the generation so any late event targeting `expected_gen` is discarded as stale,
    /// and returns any `committed_grant` or `cancel_requested` observed in the interim.
    pub fn abort_wait_before_switch(&self, expected_gen: u64) -> WaitOutcome {
        self.lock().abort_wait_before_switch(expected_gen)
    }

    /// Called ONLY on the worker's scheduler stack after `context_switch` has saved
    /// the task's registers.
    ///
    /// Transitions `Parking(gen) -> Runnable` (returning `EnqueueNow`) if a wake or
    /// cancellation that should wake this wait arrived before the switch, otherwise enters
    /// `Parked(gen)` (returning `Parked`).
    pub fn commit_park_after_switch(&self, expected_gen: u64) -> ParkCommit {
        self.lock().commit_park_after_switch(expected_gen)
    }

    /// Transitions `Running -> Runnable` on cooperative yield from the scheduler stack.
    pub fn commit_yield_after_switch(&self) {
        self.lock().commit_yield_after_switch();
    }

    /// Claims a `Runnable` task for exclusive execution on one OS worker (`Runnable -> Running`).
    pub fn claim_runnable(&self) -> Result<(), ParkState> {
        self.lock().claim_runnable()
    }

    /// Retires the completed wait generation after the task resumes execution.
    ///
    /// Advances `generation` so any duplicate late event for `expected_gen` is ignored,
    /// and returns both any `committed_grant` and any pending unmasked cancellation.
    pub fn retire_after_resume(&self, expected_gen: u64) -> WaitOutcome {
        self.lock().retire_after_resume(expected_gen)
    }

    /// Marks the task `Completed` on the scheduler stack after its entry finishes.
    pub fn mark_completed(&self) {
        self.lock().mark_completed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_wake_or_retired_signal_cannot_hide_a_concurrent_cancellation() {
        for _ in 0..if cfg!(miri) { 1 } else { 32 } {
            let park = ParkStateMachine::new_running();
            let old = park.prepare_wait();
            park.abort_wait_before_switch(old);
            let current = park.prepare_wait();
            park.set_cancel_masked(true);
            park.set_cancel_masked(true);
            park.request_cancel(1);
            std::thread::scope(|threads| {
                threads.spawn(|| park.wake(current, WakeReason::Cancelled { scope_id: 2 }));
                threads.spawn(|| park.request_cancel(3));
                assert!(park.consume_targeted_cancel(1));
                assert_eq!(
                    park.wake(old, WakeReason::Cancelled { scope_id: 4 }),
                    WakeDecision::IgnoredStale
                );
            });
            assert!(park.is_cancel_sticky());
            park.set_cancel_masked(false);
            assert!(!park.is_cancel_active());
            park.set_cancel_masked(false);
            assert!(park.is_cancel_active());
            assert!(park.consume_targeted_cancel(2));
            assert!(park.is_cancel_active());
            assert!(park.consume_targeted_cancel(3));
            assert!(!park.is_cancel_sticky());
            assert!(!park.is_cancel_active());
            assert!(!park.abort_wait_before_switch(current).cancel_requested);
        }
    }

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

        // Ordinary masked cleanup stays parked when a cancellation arrives.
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
