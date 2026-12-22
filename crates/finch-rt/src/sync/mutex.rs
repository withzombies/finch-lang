//! Task-owned [`Mutex<T>`] allowing arbitrary suspension while held,
//! committed-grant cancellation handoff, and dead-lock-free 2..=10
//! [`with_locks_slice`] / `with_locks_2`..`with_locks_10` acquisition
//! (`guide/src/stdlib/sync.md`, `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`, historical design archive: `book/plan.md` lines 838–893).

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use finch_abi::CallStatus;

use crate::sync::bridge::{
    CancelMaskGuard, Clock, Interruption, RuntimeClock, TaskId, WaiterHandle, scheduler_hooks,
};
use crate::sync::diagnostics::{LockDiagnostics, WaitReason, global_lock_diagnostics};

static NEXT_MUTEX_ID: AtomicU64 = AtomicU64::new(1);

/// Errors returned by task-owned mutex and multi-mutex operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutexError {
    /// Task was interrupted (cancelled or targeted scope interruption) before
    /// obtaining a lock or before installing replacements.
    Interrupted(Interruption),
    /// Current task attempted to recursively acquire a mutex it already owns.
    RecursiveAcquisition {
        mutex_id: u64,
        first_site: String,
        second_site: String,
    },
    /// `with_locks` received two handles referring to the same underlying mutex.
    DuplicateMutex { mutex_id: u64 },
    /// `with_locks` received fewer than 2 or more than 10 mutexes.
    InvalidLockCount { count: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaiterState {
    Queued,
    Granted,
    Withdrawn,
}

struct MutexWaiter {
    task_id: TaskId,
    waiter: WaiterHandle,
    site: String,
    state: WaiterState,
}

struct MutexQueueState {
    owner: Option<TaskId>,
    owner_site: String,
    waiters: VecDeque<Arc<StdMutex<MutexWaiter>>>,
}

/// Type-erased lock core shared by `Mutex<T>` and `with_locks_*` across
/// heterogeneous payload types (`A`, `B`, ..., `J`).
pub struct RawMutexCore {
    id: u64,
    queue: StdMutex<MutexQueueState>,
    diagnostics: Arc<LockDiagnostics>,
    clock: Arc<dyn Clock>,
}

impl RawMutexCore {
    fn new(diagnostics: Arc<LockDiagnostics>, clock: Arc<dyn Clock>) -> Self {
        Self {
            id: NEXT_MUTEX_ID.fetch_add(1, Ordering::Relaxed),
            queue: StdMutex::new(MutexQueueState {
                owner: None,
                owner_site: String::new(),
                waiters: VecDeque::new(),
            }),
            diagnostics,
            clock,
        }
    }

    /// Global stable identity used for total-order locking in `with_locks`.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Returns the `TaskId` of the current owner, if locked.
    pub fn owner(&self) -> Option<TaskId> {
        let st = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        st.owner
    }

    /// Returns the current number of queued waiters.
    pub fn waiter_count(&self) -> usize {
        let st = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        st.waiters
            .iter()
            .filter(|w| w.lock().unwrap_or_else(|e| e.into_inner()).state == WaiterState::Queued)
            .count()
    }

    /// Checks whether `task_id` currently owns this mutex, returning its first
    /// acquisition site if so.
    pub fn check_recursive(&self, task_id: TaskId) -> Option<String> {
        let st = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if st.owner == Some(task_id) {
            Some(st.owner_site.clone())
        } else {
            None
        }
    }

    /// Acquires this mutex following the committed-grant rule
    /// (`guide/src/stdlib/prelude.md#scoped`):
    ///
    /// - If cancellation is already pending BEFORE assignment on the
    ///   uncontended path, returns `Err(MutexError::Interrupted)` with 0 grants
    ///   and 0 unlocks owed.
    /// - If withdrawal wins while queued, unlinks from queue and returns
    ///   `Err(MutexError::Interrupted)` with 0 unlocks owed.
    /// - Once ownership is assigned (uncontended or via direct handoff from
    ///   `unlock`), returns `Ok(())` **even if cancellation arrived before
    ///   resumption** so the caller arms cleanup before checking cancellation
    ///   and unlocks exactly once!
    pub fn lock_at_with_hooks<G, R>(
        &self,
        site: &str,
        on_after_uncontended_assign: G,
        on_resume_after_park: R,
    ) -> Result<(), MutexError>
    where
        G: FnOnce(),
        R: FnOnce(),
    {
        let hooks = scheduler_hooks();
        let me = hooks.current_task_id();

        // Check recursive acquisition BEFORE checking cancellation so self-lock
        // bugs are always diagnosed immediately with both sites (`guide/src/stdlib/sync.md`).
        {
            let st = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if st.owner == Some(me) {
                return Err(MutexError::RecursiveAcquisition {
                    mutex_id: self.id,
                    first_site: st.owner_site.clone(),
                    second_site: site.to_string(),
                });
            }
        }

        // Uncontended cancellation check BEFORE assignment.
        if let Some(intr) = hooks.check_interruption() {
            return Err(MutexError::Interrupted(intr));
        }

        let waiter_entry = {
            let mut st = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if st.owner == Some(me) {
                return Err(MutexError::RecursiveAcquisition {
                    mutex_id: self.id,
                    first_site: st.owner_site.clone(),
                    second_site: site.to_string(),
                });
            }
            if st.owner.is_none() {
                let now_ns = self.clock.now_ns();
                st.owner = Some(me);
                st.owner_site = site.to_string();
                self.diagnostics.record_acquire(self.id, me, site, now_ns);
                drop(st);
                on_after_uncontended_assign();
                return Ok(());
            }

            // Contended path: register wait entry under queue lock.
            let waiter = hooks.create_waiter();
            let now_ns = self.clock.now_ns();
            let entry = Arc::new(StdMutex::new(MutexWaiter {
                task_id: me,
                waiter,
                site: site.to_string(),
                state: WaiterState::Queued,
            }));
            st.waiters.push_back(Arc::clone(&entry));
            self.diagnostics.record_wait_start(
                me,
                WaitReason::Mutex { mutex_id: self.id },
                site,
                now_ns,
                waiter.generation,
            );
            (entry, waiter)
        };

        let (entry, mut current_waiter) = waiter_entry;
        let mut resume_hook = Some(on_resume_after_park);

        loop {
            super::actor::waits::check_mutex_wait(me);
            let _wait_res = hooks.park_waiter(&current_waiter, /* respect_cancel = */ true);
            hooks.retire_waiter(&current_waiter);

            if let Some(cb) = resume_hook.take() {
                cb();
            }

            let mut st = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let mut w = entry.lock().unwrap_or_else(|e| e.into_inner());
            match w.state {
                WaiterState::Granted => {
                    // Ownership was ALREADY committed to us by `unlock`!
                    // Do NOT withdraw even if cancellation is pending.
                    self.diagnostics.record_wait_end(me, w.waiter.generation);
                    return Ok(());
                }
                WaiterState::Queued => {
                    if let Some(intr) = hooks.check_interruption() {
                        // Withdrawal wins before grant: unlink cleanly and owe nothing.
                        w.state = WaiterState::Withdrawn;
                        let wait_gen = w.waiter.generation;
                        drop(w);
                        st.waiters.retain(|item| !Arc::ptr_eq(item, &entry));
                        self.diagnostics.record_wait_end(me, wait_gen);
                        return Err(MutexError::Interrupted(intr));
                    }
                    // Spurious wake while still queued: refresh waiter and park again.
                    let old_gen = w.waiter.generation;
                    let fresh = hooks.create_waiter();
                    w.waiter = fresh;
                    let site_copy = w.site.clone();
                    drop(w);
                    let now_ns = self.clock.now_ns();
                    self.diagnostics.record_wait_end(me, old_gen);
                    self.diagnostics.record_wait_start(
                        me,
                        WaitReason::Mutex { mutex_id: self.id },
                        &site_copy,
                        now_ns,
                        fresh.generation,
                    );
                    current_waiter = fresh;
                }
                WaiterState::Withdrawn => {
                    return Err(MutexError::Interrupted(
                        hooks
                            .check_interruption()
                            .unwrap_or(Interruption::Cancelled),
                    ));
                }
            }
        }
    }

    /// Standard lock acquisition at source location `site`.
    pub fn lock_at(&self, site: &str) -> Result<(), MutexError> {
        self.lock_at_with_hooks(site, || {}, || {})
    }

    /// Releases this mutex, either marking it free or handing ownership
    /// directly to the next live waiter and waking it **outside** the queue lock.
    ///
    /// Bounded, non-parking, free of user callbacks (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`).
    pub fn unlock(&self) {
        let me = scheduler_hooks().current_task_id();
        let next_wake = {
            let mut st = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(
                st.owner,
                Some(me),
                "task {} attempted to unlock mutex {} owned by {:?}",
                me.0,
                self.id,
                st.owner
            );

            // Pop the front live waiter (withdrawn waiters already unlinked
            // themselves, so this is O(1) in steady state).
            let mut granted_waiter: Option<WaiterHandle> = None;
            while let Some(front) = st.waiters.pop_front() {
                let mut w = front.lock().unwrap_or_else(|e| e.into_inner());
                if w.state == WaiterState::Queued {
                    w.state = WaiterState::Granted;
                    let next_owner = w.task_id;
                    let next_site = w.site.clone();
                    let next_handle = w.waiter;
                    drop(w);

                    let now_ns = self.clock.now_ns();
                    st.owner = Some(next_owner);
                    st.owner_site = next_site.clone();
                    self.diagnostics.record_handoff(
                        self.id,
                        next_owner,
                        &next_site,
                        now_ns,
                        next_handle.generation,
                    );
                    granted_waiter = Some(next_handle);
                    break;
                }
            }

            if granted_waiter.is_none() {
                st.owner = None;
                st.owner_site.clear();
                self.diagnostics.record_unlock(self.id);
            }
            granted_waiter
        };

        if let Some(waiter) = next_wake {
            scheduler_hooks().wake_waiter(&waiter);
        }
    }
}

/// RAII cleanup guard representing one committed mutex grant.
///
/// Dropping this guard releases the mutex exactly once with cancellation masked.
pub struct MutexGrant<'a> {
    core: &'a RawMutexCore,
}

impl<'a> MutexGrant<'a> {
    /// Acquires `core` at `site` and immediately arms RAII unlock cleanup.
    pub fn acquire(core: &'a RawMutexCore, site: &str) -> Result<Self, MutexError> {
        core.lock_at(site)?;
        Ok(Self { core })
    }
}

impl Drop for MutexGrant<'_> {
    fn drop(&mut self) {
        let _mask = CancelMaskGuard::enter();
        self.core.unlock();
    }
}

struct MutexInner<T> {
    core: RawMutexCore,
    /// Locked ONLY during instantaneous snapshot/install steps while the
    /// Finch task holds `core`, NEVER across user closures or parking!
    value: StdMutex<T>,
}

/// Shareable handle to a task-owned Finch `Mutex<T>` (`guide/src/stdlib/sync.md`).
///
/// Cloning the handle produces an alias to the same underlying mutex.
pub struct Mutex<T> {
    inner: Arc<MutexInner<T>>,
}

impl<T> Clone for Mutex<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T: Send> Mutex<T> {
    /// Creates a new task-owned mutex protecting `initial` using the global
    /// diagnostics registry and active runtime clock.
    pub fn new(initial: T) -> Self {
        Self::with_diagnostics_and_clock(initial, global_lock_diagnostics(), Arc::new(RuntimeClock))
    }

    /// Creates a new task-owned mutex wired to an explicit [`LockDiagnostics`]
    /// registry and [`Clock`] (e.g., [`crate::sync::bridge::FakeClock`]).
    pub fn with_diagnostics_and_clock(
        initial: T,
        diagnostics: Arc<LockDiagnostics>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            inner: Arc::new(MutexInner {
                core: RawMutexCore::new(diagnostics, clock),
                value: StdMutex::new(initial),
            }),
        }
    }

    /// Returns this mutex's global stable identity.
    pub fn id(&self) -> u64 {
        self.inner.core.id()
    }

    /// Returns the underlying lock core (for multi-lock ordering).
    pub fn core(&self) -> &RawMutexCore {
        &self.inner.core
    }

    /// Returns the current owning `TaskId`, if locked.
    pub fn owner(&self) -> Option<TaskId> {
        self.inner.core.owner()
    }

    /// Returns the number of queued waiters.
    pub fn waiter_count(&self) -> usize {
        self.inner.core.waiter_count()
    }

    /// Acquires the mutex at `site`, returning a committed [`MutexGrant`] guard.
    pub fn lock_at(&self, site: &str) -> Result<MutexGrant<'_>, MutexError> {
        MutexGrant::acquire(&self.inner.core, site)
    }

    /// Acquires the mutex with deterministic test hooks for uncontended
    /// post-assign cancellation and contended post-park pause.
    pub fn lock_at_with_hooks<G, R>(
        &self,
        site: &str,
        on_after_uncontended_assign: G,
        on_resume_after_park: R,
    ) -> Result<MutexGrant<'_>, MutexError>
    where
        G: FnOnce(),
        R: FnOnce(),
    {
        self.inner.core.lock_at_with_hooks(
            site,
            on_after_uncontended_assign,
            on_resume_after_park,
        )?;
        Ok(MutexGrant {
            core: &self.inner.core,
        })
    }

    /// Takes a snapshot copy of the protected value while the caller holds the
    /// mutex.
    pub fn snapshot(&self) -> T
    where
        T: Clone,
    {
        self.inner
            .value
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Installs `replacement` into the protected slot while the caller holds
    /// the mutex.
    pub fn install(&self, replacement: T) {
        let mut slot = self.inner.value.lock().unwrap_or_else(|e| e.into_inner());
        *slot = replacement;
    }

    /// Returns a snapshot of the protected value (`state.read()`).
    pub fn read(&self) -> Result<T, MutexError>
    where
        T: Clone,
    {
        self.read_at("<mutex.read>")
    }

    /// Returns a snapshot of the protected value, recording `site` in lock
    /// diagnostics.
    pub fn read_at(&self, site: &str) -> Result<T, MutexError>
    where
        T: Clone,
    {
        let grant = self.lock_at(site)?;
        if let Some(intr) = scheduler_hooks().check_interruption() {
            drop(grant);
            return Err(MutexError::Interrupted(intr));
        }
        let val = self.snapshot();
        drop(grant);
        Ok(val)
    }

    /// Acquires the mutex, invokes `transform(old)` once on the calling task
    /// (allowing arbitrary suspension), installs the returned replacement,
    /// unlocks, and returns the **previous** value (`state.update { old in ... }`).
    pub fn update<F>(&self, transform: F) -> Result<T, MutexError>
    where
        T: Clone,
        F: FnOnce(T) -> Result<T, Interruption>,
    {
        self.update_at("<mutex.update>", transform)
    }

    /// Source-located variant of [`Self::update`].
    pub fn update_at<F>(&self, site: &str, transform: F) -> Result<T, MutexError>
    where
        T: Clone,
        F: FnOnce(T) -> Result<T, Interruption>,
    {
        self.with_lock_at(site, |old| {
            let prev = old.clone();
            let next = transform(old)?;
            Ok((next, prev))
        })
    }

    /// Acquires the mutex, invokes `work(old)` once on the calling task
    /// (allowing arbitrary suspension), installs `replacement`, unlocks, and
    /// returns `reply` (`state.withLock { old in (replacement, reply) }`).
    ///
    /// - If cancellation is observed after grant and before body entry, skips
    ///   `work` and unlocks once.
    /// - If cancellation is observed during `work` (before installation),
    ///   unlocks once and leaves the original value unchanged.
    /// - Once installed, the replacement survives cancellation.
    pub fn with_lock<R, F>(&self, work: F) -> Result<R, MutexError>
    where
        T: Clone,
        F: FnOnce(T) -> Result<(T, R), Interruption>,
    {
        self.with_lock_at("<mutex.withLock>", work)
    }

    /// Source-located variant of [`Self::with_lock`].
    pub fn with_lock_at<R, F>(&self, site: &str, work: F) -> Result<R, MutexError>
    where
        T: Clone,
        F: FnOnce(T) -> Result<(T, R), Interruption>,
    {
        self.with_lock_at_with_hooks(site, || {}, || {}, work)
    }

    /// Test-hooked variant of [`Self::with_lock_at`] allowing deterministic
    /// cancellation injection right after grant assignment or before resumption.
    pub fn with_lock_at_with_hooks<R, G, H, F>(
        &self,
        site: &str,
        on_after_uncontended_assign: G,
        on_resume_after_park: H,
        work: F,
    ) -> Result<R, MutexError>
    where
        T: Clone,
        G: FnOnce(),
        H: FnOnce(),
        F: FnOnce(T) -> Result<(T, R), Interruption>,
    {
        // Step 1: Acquire committed grant and immediately arm cleanup guard.
        let grant =
            self.lock_at_with_hooks(site, on_after_uncontended_assign, on_resume_after_park)?;

        // Step 2: Check cancellation AFTER arming cleanup and BEFORE body entry.
        if let Some(intr) = scheduler_hooks().check_interruption() {
            drop(grant);
            return Err(MutexError::Interrupted(intr));
        }

        // Step 3: Snapshot and run user closure (may park freely).
        let old = self.snapshot();
        let (replacement, reply) = match work(old) {
            Ok(pair) => pair,
            Err(intr) => {
                drop(grant);
                return Err(MutexError::Interrupted(intr));
            }
        };

        // Step 4: Check cancellation right before installation; if cancelled,
        // leave the original value in place.
        if let Some(intr) = scheduler_hooks().check_interruption() {
            drop(grant);
            return Err(MutexError::Interrupted(intr));
        }

        // Step 5: Install replacement in one non-parking masked step and unlock.
        {
            let _mask = CancelMaskGuard::enter();
            self.install(replacement);
        }
        drop(grant);
        Ok(reply)
    }
}

// ---------------------------------------------------------------------------
// Multi-mutex acquisition (`sync.withLocks`, 2..=10 mutexes)
// ---------------------------------------------------------------------------

/// RAII guard holding 2..=10 mutex grants acquired in ascending global ID order
/// and unlocking them in **reverse acquisition order** on drop.
pub struct MultiMutexGuard<'a> {
    /// Acquired lock cores in ascending acquisition order.
    acquired: Vec<&'a RawMutexCore>,
}

impl<'a> MultiMutexGuard<'a> {
    /// Returns the acquired cores in acquisition order (useful for testing
    /// global total-order consistency).
    pub fn acquired_ids(&self) -> Vec<u64> {
        self.acquired.iter().map(|c| c.id()).collect()
    }

    /// Disarms the guard without unlocking the acquired mutexes while freeing
    /// the guard's internal tracking vector cleanly (used by C ABI
    /// `rt_mutex_lock_multi`, where release is handled by `rt_mutex_unlock_multi`).
    pub fn disarm(mut self) {
        self.acquired.clear();
    }
}

impl Drop for MultiMutexGuard<'_> {
    fn drop(&mut self) {
        let _mask = CancelMaskGuard::enter();
        for core in self.acquired.drain(..).rev() {
            core.unlock();
        }
    }
}

/// Validates and acquires `2..=10` distinct mutex cores in ascending stable ID
/// order (`guide/src/actors-locks-and-cleanup.md#deadlock-free-multi-locking-with-syncwithlocks`, historical design archive: `book/plan.md` lines 852–870).
///
/// - Rejects `count < 2 || count > 10` before taking any lock.
/// - Rejects duplicate handles/aliases before taking any lock.
/// - Rejects recursive acquisition by `current_task_id()` before taking any lock.
/// - Releases already-acquired prefix in **reverse acquisition order** if any
///   step is cancelled (including when a direct handoff wins a race with
///   cancellation: the new grant is included in reverse-order cleanup!).
pub fn acquire_multi_cores<'a>(
    cores: &[&'a RawMutexCore],
    site: &str,
) -> Result<MultiMutexGuard<'a>, MutexError> {
    acquire_multi_cores_with_hook(cores, site, |_, _| {})
}

/// Test-hooked variant of [`acquire_multi_cores`] invoking `on_step(step_index,
/// mutex_id)` immediately after each step's grant is acquired (before checking
/// cancellation for that step).
pub fn acquire_multi_cores_with_hook<'a, H>(
    cores: &[&'a RawMutexCore],
    site: &str,
    mut on_after_step_grant: H,
) -> Result<MultiMutexGuard<'a>, MutexError>
where
    H: FnMut(usize, u64),
{
    let count = cores.len();
    if !(2..=10).contains(&count) {
        return Err(MutexError::InvalidLockCount { count });
    }

    let hooks = scheduler_hooks();
    let me = hooks.current_task_id();

    // Step 1: Detect duplicates and recursive ownership BEFORE taking any lock.
    let mut seen = HashSet::with_capacity(count);
    for core in cores {
        let id = core.id();
        if !seen.insert(id) {
            return Err(MutexError::DuplicateMutex { mutex_id: id });
        }
        if let Some(first_site) = core.check_recursive(me) {
            return Err(MutexError::RecursiveAcquisition {
                mutex_id: id,
                first_site,
                second_site: site.to_string(),
            });
        }
    }

    // Step 2: Sort by global stable `mutex_id` ascending.
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by_key(|&idx| cores[idx].id());

    // Step 3: Acquire sequentially, arming reverse-order cleanup for every grant.
    let mut guard = MultiMutexGuard {
        acquired: Vec::with_capacity(count),
    };

    for (step, &orig_idx) in order.iter().enumerate() {
        if let Some(intr) = hooks.check_interruption() {
            drop(guard);
            return Err(MutexError::Interrupted(intr));
        }

        let core = cores[orig_idx];
        core.lock_at(site)?;
        // Grant committed! Immediately arm cleanup in `guard`.
        guard.acquired.push(core);
        on_after_step_grant(step, core.id());

        // Check cancellation right after arming cleanup (catches direct handoff
        // racing cancellation — `guard` will unlock this new grant AND all
        // previously acquired locks in reverse order!).
        if let Some(intr) = hooks.check_interruption() {
            drop(guard);
            return Err(MutexError::Interrupted(intr));
        }
    }

    Ok(guard)
}

/// Acquires `2..=10` homogeneous `Mutex<T>` handles in global ID order while
/// preserving caller argument order for snapshots and replacements.
pub fn with_locks_slice<T, R, F>(
    mutexes: &[&Mutex<T>],
    site: &str,
    work: F,
) -> Result<R, MutexError>
where
    T: Clone + Send,
    F: FnOnce(Vec<T>) -> Result<(Vec<T>, R), Interruption>,
{
    let cores: Vec<&RawMutexCore> = mutexes.iter().map(|m| m.core()).collect();
    let guard = acquire_multi_cores(&cores, site)?;

    // Snapshot in caller argument order.
    let snapshots: Vec<T> = mutexes.iter().map(|m| m.snapshot()).collect();
    let (replacements, reply) = match work(snapshots) {
        Ok(pair) => pair,
        Err(intr) => {
            drop(guard);
            return Err(MutexError::Interrupted(intr));
        }
    };
    assert_eq!(
        replacements.len(),
        mutexes.len(),
        "with_locks replacement count must match mutex count"
    );

    if let Some(intr) = scheduler_hooks().check_interruption() {
        drop(guard);
        return Err(MutexError::Interrupted(intr));
    }

    // Install all replacements atomically (masked, no parking/polls) before
    // unlocking any mutex.
    {
        let _mask = CancelMaskGuard::enter();
        for (m, new_val) in mutexes.iter().zip(replacements) {
            m.install(new_val);
        }
    }
    drop(guard);
    Ok(reply)
}

macro_rules! define_with_locks_n {
    (
        $fn_name:ident,
        [ $( ($ty:ident, $param:ident, $snap:ident, $repl:ident) ),+ ]
    ) => {
        /// Locks the supplied distinct mutexes in global stable ID order,
        /// passes snapshots in caller argument order to `work`, installs all
        /// replacements atomically before unlocking, and unlocks in reverse
        /// acquisition order (`guide/src/actors-locks-and-cleanup.md#deadlock-free-multi-locking-with-syncwithlocks`).
        #[allow(clippy::too_many_arguments)]
        pub fn $fn_name<$($ty: Clone + Send,)+ R, F>(
            $($param: &Mutex<$ty>,)+
            work: F,
        ) -> Result<R, MutexError>
        where
            F: FnOnce($($ty,)+) -> Result<(($($ty,)+), R), Interruption>,
        {
            let cores = [ $($param.core(),)+ ];
            let guard = acquire_multi_cores(&cores, concat!("<sync.", stringify!($fn_name), ">"))?;

            $( let $snap = $param.snapshot(); )+
            let (($($repl,)+), reply) = match work($($snap,)+) {
                Ok(pair) => pair,
                Err(intr) => {
                    drop(guard);
                    return Err(MutexError::Interrupted(intr));
                }
            };

            if let Some(intr) = scheduler_hooks().check_interruption() {
                drop(guard);
                return Err(MutexError::Interrupted(intr));
            }

            {
                let _mask = CancelMaskGuard::enter();
                $( $param.install($repl); )+
            }
            drop(guard);
            Ok(reply)
        }
    };
}

define_with_locks_n!(with_locks_2, [(A, m0, s0, r0), (B, m1, s1, r1)]);
define_with_locks_n!(
    with_locks_3,
    [(A, m0, s0, r0), (B, m1, s1, r1), (C, m2, s2, r2)]
);
define_with_locks_n!(
    with_locks_4,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3)
    ]
);
define_with_locks_n!(
    with_locks_5,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4)
    ]
);
define_with_locks_n!(
    with_locks_6,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4),
        (F0, m5, s5, r5)
    ]
);
define_with_locks_n!(
    with_locks_7,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4),
        (F0, m5, s5, r5),
        (G, m6, s6, r6)
    ]
);
define_with_locks_n!(
    with_locks_8,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4),
        (F0, m5, s5, r5),
        (G, m6, s6, r6),
        (H, m7, s7, r7)
    ]
);
define_with_locks_n!(
    with_locks_9,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4),
        (F0, m5, s5, r5),
        (G, m6, s6, r6),
        (H, m7, s7, r7),
        (I, m8, s8, r8)
    ]
);
define_with_locks_n!(
    with_locks_10,
    [
        (A, m0, s0, r0),
        (B, m1, s1, r1),
        (C, m2, s2, r2),
        (D, m3, s3, r3),
        (E, m4, s4, r4),
        (F0, m5, s5, r5),
        (G, m6, s6, r6),
        (H, m7, s7, r7),
        (I, m8, s8, r8),
        (J, m9, s9, r9)
    ]
);

// ---------------------------------------------------------------------------
// C ABI exports matching `finch_abi::symbols`
// ---------------------------------------------------------------------------

/// Opaque C ABI handle for a Finch task-owned `Mutex`.
pub struct RtMutex {
    mutex: Mutex<usize>,
}

/// Validates a C ABI `mutexes[0..count]` pointer array (`2..=10`, all non-null) and
/// extracts their `&RawMutexCore` references.
///
/// # Safety
/// If `mutexes` is non-null and `count` is in `2..=10`, `mutexes` must point to `count`
/// readable `*mut RtMutex` elements where every non-null element points to a live `RtMutex`.
// KANI: proof_mutex_c_abi_multi_collect_and_reverse_unlock_order
pub(crate) unsafe fn collect_mutex_cores<'a>(
    mutexes: *const *mut RtMutex,
    count: usize,
) -> Option<Vec<&'a RawMutexCore>> {
    if mutexes.is_null() || !(2..=10).contains(&count) {
        return None;
    }
    // SAFETY: Caller guarantees `mutexes` points to `count` valid pointers.
    // KANI: proof_mutex_c_abi_multi_collect_and_reverse_unlock_order
    let ptrs = unsafe { std::slice::from_raw_parts(mutexes, count) };
    let mut cores = Vec::with_capacity(count);
    for &p in ptrs {
        if p.is_null() {
            return None;
        }
        // SAFETY: Each element is a valid live `RtMutex` pointer.
        // KANI: proof_mutex_c_abi_multi_collect_and_reverse_unlock_order
        cores.push(unsafe { (*p).mutex.core() });
    }
    Some(cores)
}

/// Allocates a new task-owned `Mutex` initialized with `initial_word`
/// (`finch_abi::symbols::RT_MUTEX_NEW`).
// KANI: proof_mutex_c_abi_single_lifecycle_and_free
#[unsafe(no_mangle)]
pub extern "C" fn rt_mutex_new(initial_word: usize) -> *mut RtMutex {
    Box::into_raw(Box::new(RtMutex {
        mutex: Mutex::new(initial_word),
    }))
}

/// Acquires `mutex` with committed-grant semantics
/// (`finch_abi::symbols::RT_MUTEX_LOCK`).
///
/// Returns `CallStatus::Ok` (0) when the lock is acquired (committed grant —
/// caller MUST arm `rt_mutex_unlock` before checking cancellation!),
/// `CallStatus::Cancel` (2) if withdrawn before grant, or aborts on recursive
/// self-acquisition.
///
/// # Safety
/// `mutex` must be a valid live pointer returned by `rt_mutex_new`.
// KANI: proof_mutex_c_abi_single_lifecycle_and_free
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_mutex_lock(mutex: *mut RtMutex) -> u8 {
    if mutex.is_null() {
        std::process::abort();
    }
    // SAFETY: Caller guarantees `mutex` is a valid live `RtMutex` pointer.
    // KANI: proof_mutex_c_abi_single_lifecycle_and_free
    let core = unsafe { (*mutex).mutex.core() };
    match core.lock_at("<ffi.rt_mutex_lock>") {
        Ok(()) => CallStatus::Ok.as_u8(),
        Err(MutexError::Interrupted(_)) => CallStatus::Cancel.as_u8(),
        Err(error) => crate::trap::mutex(&error),
    }
}

/// Releases `mutex` (`finch_abi::symbols::RT_MUTEX_UNLOCK`).
///
/// # Safety
/// `mutex` must be a valid live pointer currently owned by the calling task.
// KANI: proof_mutex_c_abi_single_lifecycle_and_free
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_mutex_unlock(mutex: *mut RtMutex) {
    if mutex.is_null() {
        std::process::abort();
    }
    // SAFETY: Caller guarantees `mutex` is a valid live `RtMutex` pointer owned
    // by the calling task.
    // KANI: proof_mutex_c_abi_single_lifecycle_and_free
    let core = unsafe { (*mutex).mutex.core() };
    core.unlock();
}

/// Acquires `count` (`2..=10`) distinct mutexes in global stable ID order
/// (`finch_abi::symbols::RT_MUTEX_LOCK_MULTI`).
///
/// Returns `CallStatus::Ok` (0) when all `count` locks are held,
/// `CallStatus::Cancel` (2) if cancelled during partial acquisition (after
/// unlocking the acquired prefix in reverse order), or aborts on invalid count,
/// duplicate mutex handles, or recursive acquisition.
///
/// # Safety
/// `mutexes` must point to a valid array of `count` non-null `RtMutex` pointers.
// KANI: proof_mutex_c_abi_multi_collect_and_reverse_unlock_order
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_mutex_lock_multi(mutexes: *const *mut RtMutex, count: usize) -> u8 {
    // SAFETY: Caller guarantees `mutexes` covers `count` live `RtMutex` pointers.
    // KANI: proof_mutex_c_abi_multi_collect_and_reverse_unlock_order
    let Some(cores) = (unsafe { collect_mutex_cores(mutexes, count) }) else {
        std::process::abort();
    };

    match acquire_multi_cores(&cores, "<ffi.rt_mutex_lock_multi>") {
        Ok(guard) => {
            // Keep locks held across FFI return without leaking `guard`'s `Vec`;
            // caller releases via `rt_mutex_unlock_multi`.
            guard.disarm();
            CallStatus::Ok.as_u8()
        }
        Err(MutexError::Interrupted(_)) => CallStatus::Cancel.as_u8(),
        Err(error) => crate::trap::mutex(&error),
    }
}

/// Releases `count` (`2..=10`) mutexes previously acquired by
/// `rt_mutex_lock_multi` in reverse global ID acquisition order
/// (`finch_abi::symbols::RT_MUTEX_UNLOCK_MULTI`).
///
/// # Safety
/// `mutexes` must point to a valid array of `count` non-null `RtMutex` pointers
/// currently owned by the calling task.
// KANI: proof_mutex_c_abi_multi_collect_and_reverse_unlock_order
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_mutex_unlock_multi(mutexes: *const *mut RtMutex, count: usize) {
    // SAFETY: Caller guarantees `mutexes` covers `count` live `RtMutex` pointers.
    // KANI: proof_mutex_c_abi_multi_collect_and_reverse_unlock_order
    let Some(mut cores) = (unsafe { collect_mutex_cores(mutexes, count) }) else {
        std::process::abort();
    };
    // Sort descending by global ID = exact reverse acquisition order.
    cores.sort_by_key(|c| std::cmp::Reverse(c.id()));
    let _mask = CancelMaskGuard::enter();
    for core in cores {
        core.unlock();
    }
}

/// Frees a C ABI `RtMutex` allocated by `rt_mutex_new`.
///
/// # Safety
/// `mutex` must be null or a valid pointer from `rt_mutex_new` not yet freed.
// KANI: proof_mutex_c_abi_single_lifecycle_and_free
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_mutex_free(mutex: *mut RtMutex) {
    if !mutex.is_null() {
        // SAFETY: Caller transfers ownership from `rt_mutex_new`.
        // KANI: proof_mutex_c_abi_single_lifecycle_and_free
        unsafe { drop(Box::from_raw(mutex)) };
    }
}
