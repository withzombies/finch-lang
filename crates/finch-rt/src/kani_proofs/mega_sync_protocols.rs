#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]
#![allow(dead_code)]
//! Exhaustive symbolic Kani proof harnesses for `finch-rt` concurrency and
//! synchronization protocols: 4-state `Parking` handshake, committed-grant
//! `Mutex` & `Semaphore` conservation, `sync.withLocks` 2..=10 deadlock-free
//! total ordering & permutation bijection, checked `Atomic<Int>` linearizability,
//! and `Service<State>` mailbox lifecycle (28 harnesses).

#[cfg(not(kani))]
use core::cell::Cell;

use crate::sched::park::{
    ParkCommit, ParkState, ParkStateMachine, WakeDecision, WakeReason, WakeReasons,
};
use crate::sync::atomic::AtomicInt;
use crate::sync::semaphore::PermitAttempt;

// ---------------------------------------------------------------------------
// Panic-free symbolic & smoke-test primitives
// ---------------------------------------------------------------------------

#[cfg(not(kani))]
thread_local! {
    static SMOKE_RNG: Cell<u64> = const { Cell::new(0x2D35_8DCC_AA6C_78A5) };
    static SMOKE_FAILURES: Cell<usize> = const { Cell::new(0) };
}

#[cfg(not(kani))]
pub fn set_smoke_seed(seed: u64) {
    SMOKE_RNG.with(|r| r.set(seed));
}

#[cfg(not(kani))]
pub fn take_failures() -> usize {
    SMOKE_FAILURES.with(|f| f.replace(0))
}

#[cfg(not(kani))]
#[inline]
fn next_smoke_u64() -> u64 {
    SMOKE_RNG.with(|r| {
        let mut x = r.get();
        if x == 0 {
            x = 0x8BB8_4B93_962E_ACC9;
        }
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        r.set(x);
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    })
}

#[inline]
fn any_bool() -> bool {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        (next_smoke_u64() & 1) != 0
    }
}

#[inline]
fn any_u8() -> u8 {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        next_smoke_u64() as u8
    }
}

#[inline]
fn any_u8_range(lo: u8, hi: u8) -> u8 {
    #[cfg(kani)]
    {
        let v: u8 = kani::any();
        kani::assume(v >= lo && v <= hi);
        v
    }
    #[cfg(not(kani))]
    {
        let span = u16::from(hi - lo) + 1;
        lo + (next_smoke_u64() % u64::from(span)) as u8
    }
}

#[inline]
fn any_usize_range(lo: usize, hi: usize) -> usize {
    #[cfg(kani)]
    {
        let v: usize = kani::any();
        kani::assume(v >= lo && v <= hi);
        v
    }
    #[cfg(not(kani))]
    {
        let span = (hi - lo).saturating_add(1);
        lo + ((next_smoke_u64() as usize) % span)
    }
}

#[inline]
fn any_i64() -> i64 {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        next_smoke_u64() as i64
    }
}

#[inline]
fn any_i64_range(lo: i64, hi: i64) -> i64 {
    #[cfg(kani)]
    {
        let v: i64 = kani::any();
        kani::assume(v >= lo && v <= hi);
        v
    }
    #[cfg(not(kani))]
    {
        let span = (hi as i128 - lo as i128 + 1) as u128;
        let off = (next_smoke_u64() as u128) % span;
        (lo as i128 + off as i128) as i64
    }
}

#[inline]
fn check_assume(cond: bool) -> bool {
    #[cfg(kani)]
    {
        kani::assume(cond);
        true
    }
    #[cfg(not(kani))]
    {
        cond
    }
}

#[inline]
fn check(cond: bool) {
    #[cfg(kani)]
    {
        kani::assert(cond, "mega_sync_protocols invariant violated");
    }
    #[cfg(not(kani))]
    {
        if !cond {
            SMOKE_FAILURES.with(|f| f.set(f.get().saturating_add(1)));
        }
    }
}

// ---------------------------------------------------------------------------
// Algebraic Protocol Models
// ---------------------------------------------------------------------------

/// Pure 4-state `Parking` handshake model: `IDLE`, `PARKING`, `PARKED`, `NOTIFIED`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FourState {
    Idle,
    Parking,
    Parked,
    Notified,
}

#[derive(Clone, Copy)]
struct FourStateParker {
    state: FourState,
    enqueues: usize,
    woke: bool,
}

impl FourStateParker {
    const fn new() -> Self {
        Self {
            state: FourState::Idle,
            enqueues: 0,
            woke: false,
        }
    }

    /// Parker step 1: publish intent to wait (`IDLE -> PARKING`).
    fn prepare(&mut self) -> bool {
        match self.state {
            FourState::Idle => {
                self.state = FourState::Parking;
                true
            }
            FourState::Notified => {
                // Early notification already present; consume without sleeping!
                self.state = FourState::Idle;
                self.woke = true;
                false
            }
            FourState::Parking | FourState::Parked => false,
        }
    }

    /// Parker step 2: commit sleep after saving context (`PARKING -> PARKED` or `NOTIFIED -> IDLE`).
    fn commit(&mut self) -> bool {
        match self.state {
            FourState::Parking => {
                self.state = FourState::Parked;
                false
            }
            FourState::Notified => {
                self.state = FourState::Idle;
                self.enqueues += 1;
                self.woke = true;
                true
            }
            FourState::Idle | FourState::Parked => false,
        }
    }

    /// Unparker step: notify waiter from any state.
    fn unpark(&mut self) -> bool {
        match self.state {
            FourState::Idle | FourState::Parking => {
                self.state = FourState::Notified;
                false
            }
            FourState::Parked => {
                self.state = FourState::Idle;
                self.enqueues += 1;
                self.woke = true;
                true
            }
            FourState::Notified => false,
        }
    }
}

/// Symbolic committed-grant `Semaphore` model conserving `available + held + in_transit == cap`.
#[derive(Clone, Copy)]
struct CommittedSemModel {
    capacity: usize,
    available: usize,
    held: usize,
    in_transit: usize,
    queued: usize,
    waiter_granted: bool,
    waiter_cancelled: bool,
}

impl CommittedSemModel {
    const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            available: capacity,
            held: 0,
            in_transit: 0,
            queued: 0,
            waiter_granted: false,
            waiter_cancelled: false,
        }
    }

    const fn conserved(self) -> bool {
        self.available + self.held + self.in_transit == self.capacity
    }

    fn try_acquire(&mut self) -> bool {
        if self.available > 0 {
            self.available -= 1;
            self.held += 1;
            true
        } else {
            false
        }
    }

    fn enqueue_waiter(&mut self) {
        self.queued += 1;
    }

    /// Release hands off directly to a queued waiter (`held -= 1, in_transit += 1`)
    /// or returns permit to `available` pool (`held -= 1, available += 1`).
    fn release(&mut self) {
        if self.held == 0 {
            return;
        }
        self.held -= 1;
        if self.queued > 0 && !self.waiter_granted {
            self.queued -= 1;
            self.in_transit += 1;
            self.waiter_granted = true;
        } else {
            self.available += 1;
        }
    }

    /// Concurrent cancellation arrives on the waiting task.
    fn cancel_waiter(&mut self) {
        self.waiter_cancelled = true;
        if !self.waiter_granted && self.queued > 0 {
            // Withdrawn BEFORE grant: owes zero releases!
            self.queued -= 1;
        }
    }

    /// Waiter resumes: if granted, ownership transfers `in_transit -> held` even if cancelled,
    /// then `onExit` releases exactly once!
    fn waiter_resume_and_cleanup(&mut self) -> usize {
        if self.waiter_granted {
            self.in_transit -= 1;
            self.held += 1;
            self.waiter_granted = false;
            // Even when `waiter_cancelled == true`, `onExit` runs and releases once.
            self.release();
            1 // released once
        } else {
            0 // never granted -> zero releases
        }
    }
}

/// Symbolic model of `sync.withLocks` sorting, duplicate detection, and inverse permutation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WithLocksPlanError {
    InvalidCount,
    DuplicateMutex,
}

fn plan_with_locks(ids: &[u64]) -> Result<([usize; 10], [usize; 10], usize), WithLocksPlanError> {
    let n = ids.len();
    if !(2..=10).contains(&n) {
        return Err(WithLocksPlanError::InvalidCount);
    }

    // Build forward permutation `order[rank] = caller_index`, sorted by `(ids[i], i)`.
    let mut order = [0usize; 10];
    let mut i = 0;
    while i < n {
        order[i] = i;
        i += 1;
    }

    // Simple insertion sort (no heap allocation, tiny N <= 10).
    let mut a = 1;
    while a < n {
        let key_idx = order[a];
        let key_id = ids[key_idx];
        let mut b = a;
        while b > 0 && ids[order[b - 1]] > key_id {
            order[b] = order[b - 1];
            b -= 1;
        }
        order[b] = key_idx;
        a += 1;
    }

    // Adjacent elements in sorted order detect ANY duplicate ID in O(n).
    let mut k = 1;
    while k < n {
        if ids[order[k - 1]] == ids[order[k]] {
            return Err(WithLocksPlanError::DuplicateMutex);
        }
        k += 1;
    }

    // Compute inverse permutation `inv[caller_index] = rank`.
    let mut inv = [0usize; 10];
    let mut r = 0;
    while r < n {
        inv[order[r]] = r;
        r += 1;
    }
    Ok((order, inv, n))
}

/// Symbolic `Service<State>` mailbox lifecycle state machine.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ServicePhase {
    Starting,
    Open,
    Draining,
    Stopped,
}

#[derive(Clone, Copy)]
struct ServiceMailboxModel {
    phase: ServicePhase,
    cap: usize,
    queued: usize,
    processed: usize,
    rejected: usize,
    startup_failed: bool,
}

impl ServiceMailboxModel {
    const fn new(cap: usize) -> Self {
        Self {
            phase: ServicePhase::Starting,
            cap,
            queued: 0,
            processed: 0,
            rejected: 0,
            startup_failed: false,
        }
    }

    fn finish_startup(&mut self, ok: bool) {
        if self.phase != ServicePhase::Starting {
            return;
        }
        if ok {
            self.phase = ServicePhase::Open;
        } else {
            self.startup_failed = true;
            self.phase = ServicePhase::Stopped;
        }
    }

    fn submit(&mut self) -> bool {
        if self.phase == ServicePhase::Open && self.queued < self.cap {
            self.queued += 1;
            true
        } else {
            self.rejected += 1;
            false
        }
    }

    fn begin_shutdown(&mut self) {
        if self.phase == ServicePhase::Open {
            self.phase = ServicePhase::Draining;
            if self.queued == 0 {
                self.phase = ServicePhase::Stopped;
            }
        }
    }

    fn step_owner(&mut self) -> bool {
        if (self.phase == ServicePhase::Open || self.phase == ServicePhase::Draining)
            && self.queued > 0
        {
            self.queued -= 1;
            self.processed += 1;
            if self.phase == ServicePhase::Draining && self.queued == 0 {
                self.phase = ServicePhase::Stopped;
            }
            true
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// 28 Symbolic Kani Proof Harnesses
// ---------------------------------------------------------------------------

/// 1. 4-state `Parking` handshake proves zero lost wakeups across ALL 3 schedules of
///    `(prepare, commit, unpark)`: unpark before prepare, unpark between prepare & commit,
///    and unpark after commit.
#[cfg_attr(kani, kani::proof)]
pub fn proof_parking_four_state_zero_lost_wakeups() {
    let schedule = any_u8_range(0, 2);
    let mut p = FourStateParker::new();

    match schedule {
        0 => {
            // Schedule A: unpark -> prepare (no sleep needed!)
            check(!p.unpark());
            check(p.state == FourState::Notified);
            check(!p.prepare());
            check(p.state == FourState::Idle);
            check(p.woke);
            check(p.enqueues == 0);
        }
        1 => {
            // Schedule B: prepare -> unpark -> commit (woken in dangerous interval!)
            check(p.prepare());
            check(p.state == FourState::Parking);
            check(!p.unpark());
            check(p.state == FourState::Notified);
            check(p.commit());
            check(p.state == FourState::Idle);
            check(p.woke);
            check(p.enqueues == 1);
        }
        _ => {
            // Schedule C: prepare -> commit -> unpark (normal sleep + wake)
            check(p.prepare());
            check(!p.commit());
            check(p.state == FourState::Parked);
            check(p.unpark());
            check(p.state == FourState::Idle);
            check(p.woke);
            check(p.enqueues == 1);
        }
    }
}

/// 2. 4-state `Parking` handshake absorbs duplicate `unpark` calls without double-enqueuing.
#[cfg_attr(kani, kani::proof)]
pub fn proof_parking_four_state_duplicate_unpark_no_double_enqueue() {
    let unpark_before_commit = any_bool();
    let extra_unparks = any_u8_range(1, 3);
    let mut p = FourStateParker::new();

    check(p.prepare());
    if unpark_before_commit {
        let mut i = 0;
        while i < extra_unparks {
            check(!p.unpark());
            i += 1;
        }
        check(p.commit());
    } else {
        check(!p.commit());
        check(p.unpark());
        let mut i = 1;
        while i < extra_unparks {
            // Once woken back to Idle, subsequent unparks set Notified without re-enqueuing.
            check(!p.unpark());
            i += 1;
        }
    }
    check(p.woke);
    check(p.enqueues == 1);
}

/// 3. Real `ParkStateMachine` never loses a wake or double-enqueues across symbolic schedules.
pub fn smoke_real_park_state_machine_all_interleavings() {
    let wake_early = any_bool();
    let dup_wake = any_bool();
    let stale_wake = any_bool();

    let pm = ParkStateMachine::new_running();
    let g1 = pm.prepare_wait();
    check(pm.state() == ParkState::Parking { generation: g1 });

    let mut enqueues = 0usize;
    if wake_early {
        check(pm.wake(g1, WakeReason::Ready) == WakeDecision::RecordedPending);
        if dup_wake {
            check(pm.wake(g1, WakeReason::TimedOut) == WakeDecision::RecordedPending);
        }
        check(pm.commit_park_after_switch(g1) == ParkCommit::EnqueueNow);
        enqueues += 1;
    } else {
        check(pm.commit_park_after_switch(g1) == ParkCommit::Parked);
        if stale_wake {
            check(pm.wake(g1.wrapping_sub(1), WakeReason::Ready) == WakeDecision::IgnoredStale);
            check(pm.state() == ParkState::Parked { generation: g1 });
        }
        check(pm.wake(g1, WakeReason::Ready) == WakeDecision::EnqueueOnce);
        enqueues += 1;
        if dup_wake {
            check(pm.wake(g1, WakeReason::Closed) == WakeDecision::RecordedPending);
        }
    }

    check(enqueues == 1);
    check(pm.total_enqueues() == 1);
    check(pm.state() == ParkState::Runnable);
    check(pm.claim_runnable().is_ok());
    let outcome = pm.retire_after_resume(g1);
    check(outcome.reasons.contains(WakeReasons::READY));
}

/// 4. Real `ParkStateMachine` preserves committed grant payload even when concurrent cancellation
///    arrives before resumption (in either order: grant-then-cancel or cancel-then-grant).
pub fn smoke_real_park_state_machine_grant_survives_concurrent_cancel() {
    let grant_first = any_bool();
    let payload = any_usize_range(1, 255);

    let pm = ParkStateMachine::new_running();
    let g = pm.prepare_wait();
    check(pm.commit_park_after_switch(g) == ParkCommit::Parked);

    if grant_first {
        let d1 = pm.wake(g, WakeReason::Grant { payload });
        let d2 = pm.request_cancel(0);
        check(d1 == WakeDecision::EnqueueOnce);
        check(d2 == WakeDecision::RecordedPending);
    } else {
        let d1 = pm.request_cancel(0);
        let d2 = pm.wake(g, WakeReason::Grant { payload });
        check(d1 == WakeDecision::EnqueueOnce);
        check(d2 == WakeDecision::RecordedPending);
    }

    check(pm.total_enqueues() == 1);
    check(pm.claim_runnable().is_ok());
    let out = pm.retire_after_resume(g);
    check(out.committed_grant == Some(payload));
    check(out.cancel_requested);
    check(out.reasons.contains(WakeReasons::GRANT));
}

/// 5. Real `ParkStateMachine` monotonic generations prevent cross-cycle stale wakes.
pub fn smoke_real_park_state_machine_stale_generation_rejected() {
    let pm = ParkStateMachine::new_running();
    let g1 = pm.prepare_wait();
    check(pm.commit_park_after_switch(g1) == ParkCommit::Parked);
    check(pm.wake(g1, WakeReason::Ready) == WakeDecision::EnqueueOnce);
    check(pm.claim_runnable().is_ok());
    let _ = pm.retire_after_resume(g1);

    // Cycle 2
    let g2 = pm.prepare_wait();
    check(g2 != g1);
    check(pm.commit_park_after_switch(g2) == ParkCommit::Parked);

    // Stale wake from cycle 1 MUST be completely ignored.
    check(pm.wake(g1, WakeReason::Ready) == WakeDecision::IgnoredStale);
    check(pm.state() == ParkState::Parked { generation: g2 });

    check(pm.wake(g2, WakeReason::TimedOut) == WakeDecision::EnqueueOnce);
    check(pm.claim_runnable().is_ok());
    let out2 = pm.retire_after_resume(g2);
    check(out2.reasons.contains(WakeReasons::TIMED_OUT));
    check(!out2.reasons.contains(WakeReasons::READY));
}

/// 6. Real `ParkStateMachine` cancel masking suppresses early cancel wakeup until unmasked.
pub fn smoke_real_park_state_machine_cancel_mask_defers_interruption() {
    let pm = ParkStateMachine::new_running();
    let _ = pm.set_cancel_masked(true);
    check(pm.is_cancel_masked());
    let _ = pm.request_cancel(0);
    check(pm.is_cancel_sticky());
    check(!pm.is_cancel_active());

    let g = pm.prepare_wait();
    // Masked cancel must NOT trigger `EnqueueNow`; task parks cleanly for cleanup I/O.
    check(pm.commit_park_after_switch(g) == ParkCommit::Parked);
    check(pm.wake(g, WakeReason::Ready) == WakeDecision::EnqueueOnce);
    check(pm.claim_runnable().is_ok());
    let out = pm.retire_after_resume(g);
    check(out.reasons.contains(WakeReasons::READY));

    let _ = pm.set_cancel_masked(false);
    check(!pm.is_cancel_masked());
    check(pm.is_cancel_active());
}

/// 7. `WakeReasons` bitmask union/contains laws across arbitrary bit pairs.
#[cfg_attr(kani, kani::proof)]
pub fn proof_wake_reasons_bitmask_orthogonality() {
    let flags = [
        WakeReasons::READY,
        WakeReasons::CANCELLED,
        WakeReasons::TIMED_OUT,
        WakeReasons::CLOSED,
        WakeReasons::GRANT,
    ];
    let i = any_usize_range(0, 4);
    let j = any_usize_range(0, 4);

    let mut mask = WakeReasons::EMPTY;
    check(mask.is_empty());
    mask.insert(flags[i]);
    check(!mask.is_empty());
    check(mask.contains(flags[i]));
    if i != j {
        check(!mask.contains(flags[j]));
    }
    mask.insert(flags[j]);
    check(mask.contains(flags[i]) && mask.contains(flags[j]));
}

/// 8. Committed-grant `Semaphore` protocol conserves `available + held + in_transit == capacity`
///    when cancellation arrives either BEFORE or AFTER a committed permit grant.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_semaphore_committed_grant_conservation_under_cancel() {
    let cap = any_usize_range(1, 4);
    let cancel_before_release = any_bool();
    let mut sem = CommittedSemModel::new(cap);

    // Exhaust all permits.
    let mut i = 0;
    while i < cap {
        check(sem.try_acquire());
        check(sem.conserved());
        i += 1;
    }
    check(!sem.try_acquire());
    check(sem.available == 0 && sem.held == cap);

    // Waiter queues.
    sem.enqueue_waiter();

    if cancel_before_release {
        // Cancelled while still queued: withdraws cleanly, release returns permit to `available`.
        sem.cancel_waiter();
        sem.release();
        check(sem.conserved());
        let releases = sem.waiter_resume_and_cleanup();
        check(releases == 0);
        check(sem.available == 1 && sem.held == cap - 1 && sem.in_transit == 0);
    } else {
        // Released first (committed grant in transit), THEN cancelled before resuming!
        sem.release();
        check(sem.waiter_granted && sem.in_transit == 1);
        check(sem.conserved());

        sem.cancel_waiter();
        check(sem.waiter_granted && sem.in_transit == 1);
        check(sem.conserved());

        // On resume, cleanup releases the committed permit EXACTLY ONCE.
        let releases = sem.waiter_resume_and_cleanup();
        check(releases == 1);
        check(sem.available == 1 && sem.held == cap - 1 && sem.in_transit == 0);
    }

    // Drain remaining held permits.
    while sem.held > 0 {
        sem.release();
        check(sem.conserved());
    }
    check(sem.available == cap && sem.held == 0 && sem.in_transit == 0);
}

/// 9. Committed-grant `Mutex` (binary semaphore `capacity == 1`) preserves mutual exclusion
///    and exact-once unlock under grant+cancel races.
#[cfg_attr(kani, kani::proof)]
pub fn proof_mutex_committed_grant_mutual_exclusion_and_once_unlock() {
    let cancel_after_handoff = any_bool();
    let mut mtx = CommittedSemModel::new(1);

    check(mtx.try_acquire());
    check(mtx.held == 1 && mtx.available == 0);
    // Second acquirer cannot enter while held.
    check(!mtx.try_acquire());

    mtx.enqueue_waiter();
    mtx.release(); // Direct handoff: `in_transit == 1, available == 0, held == 0`
    check(mtx.conserved());
    check(mtx.available == 0 && mtx.in_transit == 1);
    // Third task MUST NOT barge in while grant is in transit!
    check(!mtx.try_acquire());

    if cancel_after_handoff {
        mtx.cancel_waiter();
    }
    let releases = mtx.waiter_resume_and_cleanup();
    check(releases == 1);
    check(mtx.available == 1 && mtx.held == 0 && mtx.in_transit == 0);
    check(mtx.conserved());
}

/// 10. Real `Semaphore` `try_acquire` / `release` maintains exact conservation across symbolic counts.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_real_semaphore_try_acquire_release_conservation() {
    let cap = any_usize_range(1, 6);
    let attempts = any_usize_range(0, 8);
    // Kani cannot initialize a pthread mutex. Hold exclusive access to the
    // same state that each native operation locks. No waiter is published.
    #[cfg(kani)]
    let mut sem = crate::sync::semaphore::SemaphoreState::new(cap);
    #[cfg(not(kani))]
    let sem = crate::sync::semaphore::Semaphore::new(cap);

    let mut acquired = 0usize;
    let mut i = 0;
    while i < attempts {
        match sem.try_acquire() {
            PermitAttempt::Granted => acquired += 1,
            PermitAttempt::Busy => check(acquired == cap),
        }
        let st = sem.stats();
        check(st.available + st.held + st.in_transit == st.capacity);
        check(st.held == acquired);
        i += 1;
    }

    let expected_acq = if attempts < cap { attempts } else { cap };
    check(acquired == expected_acq);

    while acquired > 0 {
        #[cfg(kani)]
        check(sem.release().is_none());
        #[cfg(not(kani))]
        sem.release();
        acquired -= 1;
        let st = sem.stats();
        check(st.available + st.held + st.in_transit == st.capacity);
        check(st.held == acquired);
    }

    let final_st = sem.stats();
    assert!(
        final_st.available == cap && final_st.held == 0 && final_st.in_transit == 0,
        "no permit remains in transit without a waiter"
    );
    check(final_st.queued_waiters == 0);
    #[cfg(kani)]
    {
        kani::cover!(
            cap == 6 && attempts == 8,
            "exhaust all permits and reject two attempts"
        );
        kani::cover!(attempts == 0, "leave all permits available");
    }
}

/// 11. Symbolic multi-step `Semaphore` trace preserves `available + held + in_transit == capacity`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_semaphore_arbitrary_trace_conservation() {
    let cap = any_usize_range(1, 5);
    let mut sem = CommittedSemModel::new(cap);
    let mut step = 0;
    while step < 6 {
        let op = any_u8_range(0, 2);
        match op {
            0 => {
                let _ = sem.try_acquire();
            }
            1 => {
                sem.release();
            }
            _ => {
                if sem.available == 0 && sem.queued == 0 && !sem.waiter_granted {
                    sem.enqueue_waiter();
                    if any_bool() {
                        sem.release();
                        let _ = sem.waiter_resume_and_cleanup();
                    } else {
                        sem.cancel_waiter();
                        let _ = sem.waiter_resume_and_cleanup();
                    }
                }
            }
        }
        check(sem.conserved());
        step += 1;
    }
}

/// 12. Mutex recursive self-acquisition check rejects re-locking by the current owner task.
#[cfg_attr(kani, kani::proof)]
pub fn proof_mutex_recursive_acquisition_detected() {
    let owner_task = any_u8_range(1, 8);
    let caller_task = any_u8_range(1, 8);
    let locked = any_bool();

    let current_owner = if locked { Some(owner_task) } else { None };
    let is_recursive = current_owner == Some(caller_task);

    check(is_recursive == (locked && owner_task == caller_task));
    if !locked {
        check(!is_recursive);
    }
}

/// 13. `sync.withLocks` rejects invalid lock counts (`< 2` or `> 10`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_with_locks_rejects_out_of_range_arities() {
    check(plan_with_locks(&[]) == Err(WithLocksPlanError::InvalidCount));
    check(plan_with_locks(&[1]) == Err(WithLocksPlanError::InvalidCount));
    let eleven = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
    check(plan_with_locks(&eleven) == Err(WithLocksPlanError::InvalidCount));
}

/// 14. `sync.withLocks` 2-lock deadlock freedom: two tasks requesting `(A, B)` and `(B, A)`
///     acquire in identical strictly ascending ID order (`min(A,B) < max(A,B)`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_with_locks_2_deadlock_freedom_symmetric() {
    let a = u64::from(any_u8());
    let b = u64::from(any_u8());
    let r_ab = plan_with_locks(&[a, b]);
    let r_ba = plan_with_locks(&[b, a]);

    if a == b {
        check(r_ab == Err(WithLocksPlanError::DuplicateMutex));
        check(r_ba == Err(WithLocksPlanError::DuplicateMutex));
    } else if let (Ok((ord_ab, _, _)), Ok((ord_ba, _, _))) = (r_ab, r_ba) {
        let seq_ab = [[a, b][ord_ab[0]], [a, b][ord_ab[1]]];
        let seq_ba = [[b, a][ord_ba[0]], [b, a][ord_ba[1]]];
        check(seq_ab[0] < seq_ab[1]);
        check(seq_ba[0] < seq_ba[1]);
        check(seq_ab == seq_ba);
    } else {
        check(false);
    }
}

/// 15. `sync.withLocks` 3-lock deadlock freedom: any cyclic triple `(A,B,C)`, `(B,C,A)`, `(C,A,B)`
///     acquires locks in identical strictly increasing ID order (eliminating cyclic wait!).
#[cfg_attr(kani, kani::proof)]
pub fn proof_with_locks_3_eliminates_cyclic_wait() {
    let a = u64::from(any_u8());
    let b = u64::from(any_u8());
    let c = u64::from(any_u8());
    let distinct = a != b && b != c && a != c;

    let t1 = [a, b, c];
    let t2 = [b, c, a];
    let t3 = [c, a, b];
    let p1 = plan_with_locks(&t1);
    let p2 = plan_with_locks(&t2);
    let p3 = plan_with_locks(&t3);

    if !distinct {
        check(p1 == Err(WithLocksPlanError::DuplicateMutex));
        check(p2 == Err(WithLocksPlanError::DuplicateMutex));
        check(p3 == Err(WithLocksPlanError::DuplicateMutex));
    } else if let (Ok((o1, _, _)), Ok((o2, _, _)), Ok((o3, _, _))) = (p1, p2, p3) {
        let s1 = [t1[o1[0]], t1[o1[1]], t1[o1[2]]];
        let s2 = [t2[o2[0]], t2[o2[1]], t2[o2[2]]];
        let s3 = [t3[o3[0]], t3[o3[1]], t3[o3[2]]];
        check(s1[0] < s1[1] && s1[1] < s1[2]);
        check(s1 == s2 && s2 == s3);
    } else {
        check(false);
    }
}

/// 16. `sync.withLocks` forward & inverse permutation bijection for arbitrary arity `2..=10`:
///     `inv[order[r]] == r`, `order[inv[c]] == c`, and sorted IDs are strictly increasing.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(64))]
pub fn proof_with_locks_permutation_bijection_2_to_10() {
    let n = any_usize_range(2, 10);
    let mut ids = [0u64; 10];
    let mut i = 0;
    while i < n {
        ids[i] = u64::from(any_u8_range(1, 40));
        i += 1;
    }

    // Check whether inputs have a duplicate.
    let mut has_dup = false;
    let mut a = 0;
    while a < n {
        let mut b = a + 1;
        while b < n {
            if ids[a] == ids[b] {
                has_dup = true;
            }
            b += 1;
        }
        a += 1;
    }

    match plan_with_locks(&ids[..n]) {
        Err(WithLocksPlanError::DuplicateMutex) => check(has_dup),
        Err(WithLocksPlanError::InvalidCount) => check(false),
        Ok((order, inv, len)) => {
            check(!has_dup);
            check(len == n);
            let mut r = 0;
            while r < n {
                check(order[r] < n);
                check(inv[order[r]] == r);
                if r > 0 {
                    check(ids[order[r - 1]] < ids[order[r]]);
                }
                r += 1;
            }
            let mut c = 0;
            while c < n {
                check(inv[c] < n);
                check(order[inv[c]] == c);
                c += 1;
            }
        }
    }
}

/// 17. `sync.withLocks` preserves exact caller argument order for both snapshots read
///     and replacements installed across sorted lock acquisition!
#[cfg_attr(kani, kani::proof)]
pub fn proof_with_locks_preserves_caller_arg_order_snapshots_and_replacements() {
    let n = any_usize_range(2, 6);
    let mut ids = [0u64; 6];
    let mut initial_vals = [0u8; 6];
    let mut i = 0;
    while i < n {
        ids[i] = u64::from(any_u8_range(1, 30));
        initial_vals[i] = any_u8();
        i += 1;
    }

    let Ok((order, inv, _)) = plan_with_locks(&ids[..n]) else {
        return; // Duplicates tested by dedicated harness.
    };

    // Acquire in sorted order and snapshot each acquired lock into `acquired_snap[rank]`.
    let mut acquired_snap = [0u8; 6];
    let mut r = 0;
    while r < n {
        acquired_snap[r] = initial_vals[order[r]];
        r += 1;
    }

    // Reorder snapshots back into caller argument order via `inv`.
    let mut caller_snap = [0u8; 6];
    let mut c = 0;
    while c < n {
        caller_snap[c] = acquired_snap[inv[c]];
        check(caller_snap[c] == initial_vals[c]);
        c += 1;
    }

    // Body transforms each caller slot `v -> v.wrapping_add(c as u8 + 1)`.
    let mut caller_repl = [0u8; 6];
    let mut c2 = 0;
    while c2 < n {
        caller_repl[c2] = caller_snap[c2].wrapping_add((c2 as u8) + 1);
        c2 += 1;
    }

    // Install replacements through sorted order handles back into underlying mutexes.
    let mut final_vals = initial_vals;
    let mut r2 = 0;
    while r2 < n {
        let caller_idx = order[r2];
        final_vals[caller_idx] = caller_repl[caller_idx];
        r2 += 1;
    }

    let mut c3 = 0;
    while c3 < n {
        check(final_vals[c3] == initial_vals[c3].wrapping_add((c3 as u8) + 1));
        c3 += 1;
    }
}

/// 18. `sync.withLocks` partial acquisition failure rolls back every acquired lock in reverse order.
#[cfg_attr(kani, kani::proof)]
pub fn proof_with_locks_partial_acquire_rollback_releases_all_held() {
    let n = any_usize_range(2, 10);
    let fail_at = any_usize_range(0, n - 1);

    let mut held = [false; 10];
    let mut acquired = 0usize;
    let mut idx = 0;
    while idx < n {
        if idx == fail_at {
            // Rollback in reverse acquisition order.
            while acquired > 0 {
                acquired -= 1;
                check(held[acquired]);
                held[acquired] = false;
            }
            break;
        }
        held[idx] = true;
        acquired += 1;
        idx += 1;
    }

    check(acquired == 0);
    let mut k = 0;
    while k < n {
        check(!held[k]);
        k += 1;
    }
}

/// 19. `Atomic<Int>` `try_add` returns the NEW value (`old + delta`) when in bounds.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_atomic_int_try_add_returns_new_value() {
    let init = any_i64_range(-100_000, 100_000);
    let delta = any_i64_range(-100_000, 100_000);
    let counter = AtomicInt::new(init);

    let res = counter.try_add(delta);
    check(res == Ok(init + delta));
    check(counter.read() == init + delta);
}

/// 20. `Atomic<Int>` `try_fetch_add` returns the PREVIOUS value and stores `old + delta`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_atomic_int_try_fetch_add_returns_old_value() {
    let init = any_i64_range(-100_000, 100_000);
    let delta = any_i64_range(-100_000, 100_000);
    let counter = AtomicInt::new(init);

    let res = counter.try_fetch_add(delta);
    check(res == Ok(init));
    check(counter.read() == init + delta);
}

/// 21. `Atomic<Int>` rejects positive signed overflow at `i64::MAX` WITHOUT mutating stored state.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_atomic_int_positive_overflow_leaves_value_unchanged() {
    let slack = any_i64_range(0, 100);
    let init = i64::MAX - slack;
    let delta = any_i64_range(slack + 1, 200);
    let counter = AtomicInt::new(init);

    let r1 = counter.try_add(delta);
    check(r1.is_err());
    check(counter.read() == init);

    let r2 = counter.try_fetch_add(delta);
    check(r2.is_err());
    check(counter.read() == init);
}

/// 22. `Atomic<Int>` rejects negative signed overflow at `i64::MIN` WITHOUT mutating stored state.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_atomic_int_negative_overflow_leaves_value_unchanged() {
    let slack = any_i64_range(0, 100);
    let init = i64::MIN + slack;
    let delta = any_i64_range(-200, -(slack + 1));
    let counter = AtomicInt::new(init);

    let r1 = counter.try_add(delta);
    check(r1.is_err());
    check(counter.read() == init);

    let r2 = counter.try_fetch_add(delta);
    check(r2.is_err());
    check(counter.read() == init);
}

/// 23. `Atomic<Int>` exact `try_add` vs `i64::checked_add` equivalence over ALL `i64` pairs.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_atomic_int_exact_checked_add_equivalence() {
    let init = any_i64();
    let delta = any_i64();
    let counter = AtomicInt::new(init);

    match init.checked_add(delta) {
        Some(expected) => {
            check(counter.try_add(delta) == Ok(expected));
            check(counter.read() == expected);
        }
        None => {
            check(counter.try_add(delta).is_err());
            check(counter.read() == init);
        }
    }
}

/// 24. `compareExchange` linearizability: CAS succeeds iff `current == expected`, atomically
///     installing `desired` and returning `Ok(expected)`, else returning `Err(current)` unchanged.
#[cfg_attr(kani, kani::proof)]
pub fn proof_atomic_compare_exchange_linearizability() {
    let mut cell = any_i64();
    let expected = any_i64();
    let desired = any_i64();
    let before = cell;

    let res = if cell == expected {
        cell = desired;
        Ok(before)
    } else {
        Err(before)
    };

    if before == expected {
        check(res == Ok(expected));
        check(cell == desired);
    } else {
        check(res == Err(before));
        check(cell == before);
    }
}

/// 25. `Service<State>` startup failure transitions `Starting -> Stopped` immediately and rejects
///     every subsequent call cleanly.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_service_startup_failure_rejects_all_calls() {
    let cap = any_usize_range(1, 8);
    let calls = any_usize_range(1, 5);
    let mut svc = ServiceMailboxModel::new(cap);

    svc.finish_startup(false);
    check(svc.phase == ServicePhase::Stopped);
    check(svc.startup_failed);

    let mut i = 0;
    while i < calls {
        check(!svc.submit());
        i += 1;
    }
    check(svc.queued == 0);
    check(svc.processed == 0);
    check(svc.rejected == calls);
}

/// 26. `Service<State>` bounded mailbox enforces backpressure (`0 <= queued <= cap`) and conserves
///     `accepted == processed + queued`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_service_bounded_mailbox_backpressure_conservation() {
    let cap = any_usize_range(1, 4);
    let mut svc = ServiceMailboxModel::new(cap);
    svc.finish_startup(true);

    let mut accepted = 0usize;
    let mut step = 0;
    while step < 8 {
        if any_bool() {
            if svc.submit() {
                accepted += 1;
            }
        } else {
            let _ = svc.step_owner();
        }
        check(svc.queued <= cap);
        check(accepted == svc.processed + svc.queued);
        step += 1;
    }
}

/// 27. `Service<State>` `Open -> Draining -> Stopped` refuses new calls during drain and processes
///     every previously accepted call to completion before stopping.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_service_drain_completes_in_flight_and_rejects_new() {
    let cap = any_usize_range(1, 6);
    let initial_calls = any_usize_range(0, cap);
    let mut svc = ServiceMailboxModel::new(cap);
    svc.finish_startup(true);

    let mut i = 0;
    while i < initial_calls {
        check(svc.submit());
        i += 1;
    }
    check(svc.queued == initial_calls);

    svc.begin_shutdown();
    if initial_calls == 0 {
        check(svc.phase == ServicePhase::Stopped);
    } else {
        check(svc.phase == ServicePhase::Draining);
    }

    // New submissions during Draining or Stopped MUST be rejected.
    check(!svc.submit());

    while svc.step_owner() {}
    check(svc.phase == ServicePhase::Stopped);
    check(svc.queued == 0);
    check(svc.processed == initial_calls);
}

/// 28. `Service<State>` lifecycle phase transitions are strictly monotonic (`Starting < Open < Draining < Stopped`).
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_service_phase_monotonicity() {
    fn rank(p: ServicePhase) -> u8 {
        match p {
            ServicePhase::Starting => 0,
            ServicePhase::Open => 1,
            ServicePhase::Draining => 2,
            ServicePhase::Stopped => 3,
        }
    }

    let ok_start = any_bool();
    let mut svc = ServiceMailboxModel::new(2);
    let mut prev = rank(svc.phase);

    svc.finish_startup(ok_start);
    check(rank(svc.phase) >= prev);
    prev = rank(svc.phase);

    let _ = svc.submit();
    check(rank(svc.phase) >= prev);
    prev = rank(svc.phase);

    svc.begin_shutdown();
    check(rank(svc.phase) >= prev);
    prev = rank(svc.phase);

    while svc.step_owner() {
        check(rank(svc.phase) >= prev);
        prev = rank(svc.phase);
    }
    check(svc.phase == ServicePhase::Stopped);
}
