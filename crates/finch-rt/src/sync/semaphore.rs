//! Counting [`Semaphore`] conserving `available + held + in_transit == capacity`
//! with committed-grant handoff (`guide/src/stdlib/sync.md#semaphore-and-permitattempt`,
//! `guide/src/stdlib/prelude.md#scoped`,
//! historical design archive: `book/plan.md` lines 812–822 & 886–893).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use finch_abi::{CallStatus, ObjHeader, TypeDesc};

use crate::arc::header::rt_rc_dec_acyclic;
use crate::arc::rt_handle::{destroy_boxed, handle_desc, handle_ref, new_handle};

use crate::sync::bridge::{CancelMaskGuard, Interruption, TaskId, WaiterHandle, scheduler_hooks};

/// Result of an immediate nonblocking [`Semaphore::try_acquire`] attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermitAttempt {
    /// A permit was acquired immediately (`available -= 1, held += 1`).
    Granted,
    /// No permits were available; caller owes no release.
    Busy,
}

/// Snapshot of semaphore conservation counters.
///
/// Always satisfies `available + held + in_transit == capacity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemaphoreStats {
    pub capacity: usize,
    pub available: usize,
    pub held: usize,
    pub in_transit: usize,
    pub queued_waiters: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SemWaiterState {
    Queued,
    Granted,
    Withdrawn,
}

struct SemWaiter {
    _task_id: TaskId,
    waiter: WaiterHandle,
    state: SemWaiterState,
}

pub(crate) struct SemaphoreState {
    permits: PermitCounts,
    waiters: VecDeque<Arc<Mutex<SemWaiter>>>,
}

impl SemaphoreState {
    pub(crate) fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "Semaphore capacity must be positive");
        Self {
            permits: PermitCounts::new(capacity),
            waiters: VecDeque::new(),
        }
    }

    pub(crate) fn stats(&self) -> SemaphoreStats {
        self.permits.assert_conserved();
        let queued_waiters = self
            .waiters
            .iter()
            .filter(|w| w.lock().unwrap_or_else(|e| e.into_inner()).state == SemWaiterState::Queued)
            .count();
        SemaphoreStats {
            capacity: self.permits.capacity,
            available: self.permits.available,
            held: self.permits.held,
            in_transit: self.permits.in_transit,
            queued_waiters,
        }
    }

    pub(crate) fn try_acquire(&mut self) -> PermitAttempt {
        self.permits.try_take()
    }

    /// Commit the grant under the mutex. The caller wakes the waiter after unlocking.
    pub(crate) fn release(&mut self) -> Option<WaiterHandle> {
        let mut granted: Option<WaiterHandle> = None;
        while let Some(front) = self.waiters.pop_front() {
            let mut w = front.lock().unwrap_or_else(|e| e.into_inner());
            if w.state == SemWaiterState::Queued {
                w.state = SemWaiterState::Granted;
                granted = Some(w.waiter);
                break;
            }
        }
        self.permits.release(granted.is_some());
        granted
    }
}

/// All transitions run while the semaphore mutex is held. Keeping the
/// arithmetic separate lets the verifier exercise real handoffs without
/// modeling the system mutex or the task scheduler.
pub(crate) struct PermitCounts {
    pub(crate) capacity: usize,
    pub(crate) available: usize,
    pub(crate) held: usize,
    pub(crate) in_transit: usize,
}

impl PermitCounts {
    pub(crate) const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            available: capacity,
            held: 0,
            in_transit: 0,
        }
    }

    pub(crate) fn try_take(&mut self) -> PermitAttempt {
        if self.available == 0 {
            return PermitAttempt::Busy;
        }
        self.available -= 1;
        self.held += 1;
        self.assert_conserved();
        PermitAttempt::Granted
    }

    pub(crate) fn release(&mut self, handoff: bool) {
        assert!(
            self.held > 0,
            "Semaphore::release called when held == 0 (over-release)"
        );
        self.held -= 1;
        if handoff {
            self.in_transit += 1;
        } else {
            self.available += 1;
        }
        self.assert_conserved();
    }

    pub(crate) fn accept_grant(&mut self) {
        self.in_transit -= 1;
        self.held += 1;
        self.assert_conserved();
    }

    fn assert_conserved(&self) {
        debug_assert_eq!(self.available + self.held + self.in_transit, self.capacity);
    }
}

/// Shareable handle to a counting [`Semaphore`] conserving
/// `available + held + in_transit == capacity`.
#[derive(Clone)]
pub struct Semaphore {
    inner: Arc<Mutex<SemaphoreState>>,
}

/// RAII cleanup guard representing one committed semaphore permit.
///
/// Releases the permit exactly once on drop with cancellation masked.
pub struct PermitGuard<'a> {
    sem: &'a Semaphore,
}

impl Drop for PermitGuard<'_> {
    fn drop(&mut self) {
        let _mask = CancelMaskGuard::enter();
        self.sem.release();
    }
}

impl Semaphore {
    /// Creates a new semaphore with `capacity` initial available permits.
    ///
    /// Panics if `capacity == 0`.
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SemaphoreState::new(capacity))),
        }
    }

    /// Returns a consistent snapshot of conservation counters.
    pub fn stats(&self) -> SemaphoreStats {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.stats()
    }

    /// Immediate nonblocking permit attempt (`rt_semaphore_try_acquire`).
    ///
    /// Never parks and never looks like cancellation.
    pub fn try_acquire(&self) -> PermitAttempt {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.try_acquire()
    }

    /// Blocking (cancellably parking) permit acquisition with committed-grant
    /// semantics (`guide/src/stdlib/prelude.md#scoped`).
    ///
    /// Returns `Ok(PermitGuard)` once a permit is committed to the calling task
    /// (even if cancellation arrived after assignment and before resumption!).
    pub fn acquire(&self) -> Result<PermitGuard<'_>, Interruption> {
        self.acquire_with_hooks(|| {}, || {})
    }

    /// Test-hooked variant of [`Self::acquire`] allowing deterministic
    /// cancellation injection right after uncontended assignment or right
    /// between grant handoff and waiter resumption (historical design archive: `book/plan.md` line 812).
    pub fn acquire_with_hooks<G, R>(
        &self,
        on_after_uncontended_assign: G,
        on_resume_after_park: R,
    ) -> Result<PermitGuard<'_>, Interruption>
    where
        G: FnOnce(),
        R: FnOnce(),
    {
        let hooks = scheduler_hooks();
        let me = hooks.current_task_id();

        // Check cancellation BEFORE uncontended assignment.
        if let Some(intr) = hooks.check_interruption() {
            return Err(intr);
        }

        let waiter_pair = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.waiters.is_empty() && st.permits.try_take() == PermitAttempt::Granted {
                drop(st);
                on_after_uncontended_assign();
                return Ok(PermitGuard { sem: self });
            }

            let waiter = hooks.create_waiter();
            let entry = Arc::new(Mutex::new(SemWaiter {
                _task_id: me,
                waiter,
                state: SemWaiterState::Queued,
            }));
            st.waiters.push_back(Arc::clone(&entry));
            (entry, waiter)
        };

        let (entry, mut current_waiter) = waiter_pair;
        let mut resume_hook = Some(on_resume_after_park);

        loop {
            let _ = hooks.park_waiter(&current_waiter, /* respect_cancel = */ true);
            hooks.retire_waiter(&current_waiter);

            if let Some(cb) = resume_hook.take() {
                cb();
            }

            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut w = entry.lock().unwrap_or_else(|e| e.into_inner());
            match w.state {
                SemWaiterState::Granted => {
                    // Transition committed in-transit permit to held!
                    st.permits.accept_grant();
                    return Ok(PermitGuard { sem: self });
                }
                SemWaiterState::Queued => {
                    if let Some(intr) = hooks.check_interruption() {
                        // Withdrew before grant: unlink cleanly and owe nothing.
                        w.state = SemWaiterState::Withdrawn;
                        drop(w);
                        st.waiters.retain(|item| !Arc::ptr_eq(item, &entry));
                        st.permits.assert_conserved();
                        return Err(intr);
                    }
                    // Spurious wake while still queued: re-arm waiter.
                    let fresh = hooks.create_waiter();
                    w.waiter = fresh;
                    current_waiter = fresh;
                }
                SemWaiterState::Withdrawn => {
                    return Err(hooks
                        .check_interruption()
                        .unwrap_or(Interruption::Cancelled));
                }
            }
        }
    }

    /// Releases one held permit, either granting it directly to the front live
    /// waiter (`held -= 1, in_transit += 1`) OR returning it to `available`
    /// (`held -= 1, available += 1`). Never does both!
    pub fn release(&self) {
        let next_wake = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.release()
        };

        if let Some(waiter) = next_wake {
            scheduler_hooks().wake_waiter(&waiter);
        }
    }

    /// Scoped `gate.withPermit { work }` helper: acquires a permit, arms
    /// release cleanup BEFORE checking cancellation, skips `work` (still
    /// releasing once!) if cancelled right after grant, and releases on exit.
    pub fn with_permit<T, F>(&self, work: F) -> Result<T, Interruption>
    where
        F: FnOnce() -> Result<T, Interruption>,
    {
        self.with_permit_with_hooks(|| {}, || {}, work)
    }

    /// Test-hooked variant of [`Self::with_permit`].
    pub fn with_permit_with_hooks<T, G, R, F>(
        &self,
        on_after_uncontended_assign: G,
        on_resume_after_park: R,
        work: F,
    ) -> Result<T, Interruption>
    where
        G: FnOnce(),
        R: FnOnce(),
        F: FnOnce() -> Result<T, Interruption>,
    {
        let guard = self.acquire_with_hooks(on_after_uncontended_assign, on_resume_after_park)?;
        if let Some(intr) = scheduler_hooks().check_interruption() {
            drop(guard);
            return Err(intr);
        }
        let result = work();
        drop(guard);
        result
    }

    /// Scoped `gate.tryWithPermit { work }` helper (`guide/src/actors-locks-and-cleanup.md#concurrency-limits-with-semaphore`).
    ///
    /// - Returns `Ok(None)` when busy (0 work calls, 0 releases).
    /// - When granted, arms cleanup BEFORE checking cancellation; if cancelled
    ///   before body entry, skips `work` and releases once, returning `Err(intr)`.
    /// - Otherwise runs `work` once and releases once.
    pub fn try_with_permit<T, F>(&self, work: F) -> Result<Option<T>, Interruption>
    where
        F: FnOnce() -> Result<T, Interruption>,
    {
        match self.try_acquire() {
            PermitAttempt::Busy => Ok(None),
            PermitAttempt::Granted => {
                let guard = PermitGuard { sem: self };
                if let Some(intr) = scheduler_hooks().check_interruption() {
                    drop(guard);
                    return Err(intr);
                }
                let val = work()?;
                drop(guard);
                Ok(Some(val))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// C ABI exports matching `finch_abi::symbols`
// ---------------------------------------------------------------------------

/// Each owner keeps the semaphore alive independently of permit grants.
pub type RtSemaphore = ObjHeader;

static SEMAPHORE_DESC: TypeDesc = handle_desc(0x4649_4E43_485F_5350, destroy_boxed::<Semaphore>);

/// # Safety
/// The caller keeps a live semaphore claim throughout the borrow.
// SAFETY: Callers borrow the handle from a live owner of the semaphore.
// KANI: proof_semaphore_c_abi_lifecycle_and_permit_conservation
pub(crate) unsafe fn semaphore<'a>(sem: *const RtSemaphore) -> &'a Semaphore {
    // SAFETY: The owner keeps the handle and its boxed payload alive.
    // KANI: proof_semaphore_c_abi_lifecycle_and_permit_conservation
    match unsafe { handle_ref::<Semaphore>(sem, &SEMAPHORE_DESC) } {
        Some(value) => value,
        None => std::process::abort(),
    }
}

/// Allocates a new `Semaphore` with `capacity` permits
/// (`finch_abi::symbols::RT_SEMAPHORE_NEW`).
///
/// Aborts if `capacity == 0`.
// KANI: proof_semaphore_c_abi_lifecycle_and_permit_conservation
#[unsafe(no_mangle)]
pub extern "C" fn rt_semaphore_new(capacity: usize) -> *mut RtSemaphore {
    if capacity == 0 {
        crate::trap::semaphore_without_permits();
    }
    new_handle(&SEMAPHORE_DESC, Semaphore::new(capacity))
}

/// Acquires one permit with committed-grant semantics
/// (`finch_abi::symbols::RT_SEMAPHORE_ACQUIRE`).
///
/// Returns `CallStatus::Ok` (0) when a permit is committed (caller MUST arm
/// `rt_semaphore_release` before checking cancellation!) or `CallStatus::Cancel`
/// (2) if withdrawn before assignment.
///
/// # Safety
/// `sem` must be a valid live pointer returned by `rt_semaphore_new`.
// KANI: proof_semaphore_c_abi_lifecycle_and_permit_conservation
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_semaphore_acquire(sem: *mut RtSemaphore) -> u8 {
    // SAFETY: Caller holds a semaphore claim for the duration of this call.
    // KANI: proof_semaphore_c_abi_lifecycle_and_permit_conservation
    let sem_ref = unsafe { semaphore(sem) };
    match sem_ref.acquire() {
        Ok(guard) => {
            std::mem::forget(guard);
            CallStatus::Ok.as_u8()
        }
        Err(_) => CallStatus::Cancel.as_u8(),
    }
}

/// Nonblocking immediate permit attempt
/// (`finch_abi::symbols::RT_SEMAPHORE_TRY_ACQUIRE`).
///
/// Returns `1` for [`PermitAttempt::Granted`] and `0` for [`PermitAttempt::Busy`].
///
/// # Safety
/// `sem` must be a valid live pointer returned by `rt_semaphore_new`.
// KANI: proof_semaphore_c_abi_lifecycle_and_permit_conservation
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_semaphore_try_acquire(sem: *mut RtSemaphore) -> u8 {
    // SAFETY: Caller holds a semaphore claim for the duration of this call.
    // KANI: proof_semaphore_c_abi_lifecycle_and_permit_conservation
    let sem_ref = unsafe { semaphore(sem) };
    match sem_ref.try_acquire() {
        PermitAttempt::Granted => 1,
        PermitAttempt::Busy => 0,
    }
}

/// Releases one held permit (`finch_abi::symbols::RT_SEMAPHORE_RELEASE`).
///
/// # Safety
/// `sem` must be a valid live pointer returned by `rt_semaphore_new`, and the
/// caller must own one held permit.
// KANI: proof_semaphore_c_abi_lifecycle_and_permit_conservation
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_semaphore_release(sem: *mut RtSemaphore) {
    // SAFETY: Caller holds a semaphore claim for the duration of this call.
    // KANI: proof_semaphore_c_abi_lifecycle_and_permit_conservation
    let sem_ref = unsafe { semaphore(sem) };
    sem_ref.release();
}

/// Releases one handle claim. Only `rt_semaphore_release` returns a permit.
///
/// # Safety
/// `sem` must be null or a live handle, with one claim transferred to this call.
// KANI: proof_semaphore_c_abi_lifecycle_and_permit_conservation
pub unsafe fn rt_semaphore_free(sem: *mut RtSemaphore) {
    // SAFETY: The caller transfers one live claim or null.
    // KANI: proof_semaphore_c_abi_lifecycle_and_permit_conservation
    unsafe { rt_rc_dec_acyclic(sem) };
}
