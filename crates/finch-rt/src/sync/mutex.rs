//! Task-owned [`Mutex<T>`] allowing arbitrary suspension while held,
//! committed-grant cancellation handoff, and dead-lock-free 2..=10
//! [`with_locks_slice`] / `with_locks_2`..`with_locks_10` acquisition
//! (`guide/src/stdlib/sync.md`, `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`, historical design archive: `book/plan.md` lines 838–893).

pub use super::multi_lock::{
    MultiMutexGuard, acquire_multi_cores, acquire_multi_cores_with_hook, with_locks_2,
    with_locks_3, with_locks_4, with_locks_5, with_locks_6, with_locks_7, with_locks_8,
    with_locks_9, with_locks_10, with_locks_slice,
};
use std::cell::Cell;
use std::ffi::c_void;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex as StdMutex, TryLockError};

#[cfg(any(kani, feature = "kani-check"))]
use finch_abi::TypeDesc;
use finch_abi::{CallStatus, MUTEX_VALUE_OFFSET, OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, ObjHeader};

// Kani only replaces the lock primitive. Both builds use the same queue.
#[cfg(kani)]
use crate::kani_proofs::weak::{StateGuard as QueueGuard, StateLock as QueueLock};
#[cfg(not(kani))]
use std::sync::{Mutex as QueueLock, MutexGuard as QueueGuard};

#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
use crate::sync::bridge::Clock;
use crate::sync::bridge::{CancelMaskGuard, Interruption, TaskId, WaiterHandle, scheduler_hooks};
use crate::sync::diagnostics::{LockDiagnostics, Owner, OwnerRecord, global_lock_diagnostics};
use crate::sync::ids::{Block, Ids};
use crate::sync::wait_list::{WaitList, Woken};

thread_local! {
    static MUTEX_IDS: Block = const { Cell::new((0, 0)) };
}
static NEXT_MUTEX_ID: Ids = Ids::new(&MUTEX_IDS);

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

/// How long a task lets running tasks go first. After that it is given the
/// mutex at the next unlock.
const PATIENCE_NS: u64 = 1_000_000;

/// How often a task looks at a taken mutex again before it sleeps. The pause
/// doubles each time. All of them take a few microseconds, about as long as
/// it takes to sleep and wake up. Kani has no model of the pause.
const LOOKS: u32 = if cfg!(kani) { 0 } else { 10 };

/// A turn that has already lasted this long may well wait for something, and
/// is not worth another look.
const SHORT_TURN_NS: u64 = 10_000;

/// How often a thread tries to take the queue lock before it blocks. Whoever
/// has the lock only changes a few words.
const TRIES: u32 = if cfg!(kani) { 0 } else { 8 };

/// Leave the processor's caches alone for a while. Each round is twice as
/// long as the one before.
fn pause(round: u32) {
    for _ in 0..1 << round {
        std::hint::spin_loop();
    }
}

/// A task in the queue, where it asked for the lock and since when.
#[derive(Clone, Copy)]
struct Waiting {
    task: TaskId,
    site: &'static str,
    since_ns: u64,
}

/// What an unlock does for the task that has waited longest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Handoff {
    /// It becomes the owner now.
    Assign,
    /// The mutex is free. The task is woken and may find it taken again.
    Wake,
    /// The mutex is free and an earlier wake is still on its way.
    Coming,
}

impl Handoff {
    /// Switching to a waiting task takes far longer than most turns. A
    /// running task may therefore take a free mutex first, but only until
    /// the oldest wait has lasted [`PATIENCE_NS`].
    pub(crate) fn choose(waited_ns: u64, called: bool) -> Self {
        match (waited_ns >= PATIENCE_NS, called) {
            (true, _) => Self::Assign,
            (false, false) => Self::Wake,
            (false, true) => Self::Coming,
        }
    }
}

/// What the queue lock protects. It is the only authority over the owner.
pub(crate) struct MutexQueueState {
    owner: Option<Owner>,
    waiters: WaitList<Waiting>,
    /// The oldest waiter was woken and has not looked at the mutex since.
    /// This is always true while the mutex is free and somebody waits.
    called: bool,
    /// A copy of the owner for reports, made when a task first has to wait.
    record: Option<Arc<OwnerRecord>>,
    /// The address of the object with this mutex, if the search for
    /// unreachable actors reads the value. The next owner has to report it.
    note: Option<NonZeroUsize>,
}

impl MutexQueueState {
    const fn new(owner: Option<Owner>) -> Self {
        Self {
            owner,
            waiters: WaitList::new(),
            called: false,
            record: None,
            note: None,
        }
    }

    /// Every change of the owner goes through here.
    fn set_owner(&mut self, owner: Option<Owner>) {
        self.owner = owner;
        if let Some(record) = &self.record {
            record.set(owner);
        }
    }

    fn owned_by(&self, task: TaskId) -> Option<Owner> {
        self.owner.filter(|owner| owner.task == task)
    }
}

/// Tests can give a mutex its own registry and clock.
#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
struct Fixture {
    diagnostics: Arc<LockDiagnostics>,
    clock: Arc<dyn Clock>,
}

/// Type-erased lock core shared by `Mutex<T>` and `with_locks_*` across
/// heterogeneous payload types (`A`, `B`, ..., `J`).
///
/// Taking and releasing a free mutex touches this core and the calling task.
/// Only a task that has to wait enters the registry for reports.
pub struct RawMutexCore {
    id: u64,
    queue: QueueLock<MutexQueueState>,
    #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
    fixture: Option<Box<Fixture>>,
}

impl RawMutexCore {
    fn new() -> Self {
        Self {
            id: NEXT_MUTEX_ID.next(),
            queue: QueueLock::new(MutexQueueState::new(None)),
            #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
            fixture: None,
        }
    }

    #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
    fn with_fixture(fixture: Fixture) -> Self {
        Self {
            id: NEXT_MUTEX_ID.next(),
            queue: QueueLock::new(MutexQueueState::new(None)),
            fixture: Some(Box::new(fixture)),
        }
    }

    fn lock_queue(&self) -> QueueGuard<'_, MutexQueueState> {
        for round in 0..TRIES {
            match self.queue.try_lock() {
                Ok(state) => return state,
                Err(TryLockError::Poisoned(error)) => return error.into_inner(),
                Err(TryLockError::WouldBlock) => pause(round),
            }
        }
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Most turns are over long before a task could sleep and wake again. So
    /// give one that has just begun a moment to end. This decides nothing: the
    /// caller finds the mutex free or taken as if it had come later.
    fn lock_queue_after_short_turn(&self, me: TaskId) -> QueueGuard<'_, MutexQueueState> {
        for round in 0..LOOKS {
            let state = self.lock_queue();
            let is_short = |owner: Owner| {
                owner.task != me && self.now_ns().saturating_sub(owner.since_ns) < SHORT_TURN_NS
            };
            if !state.owner.is_some_and(is_short) {
                return state;
            }
            drop(state);
            pause(round);
        }
        self.lock_queue()
    }

    fn diagnostics(&self) -> &LockDiagnostics {
        #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
        if let Some(fixture) = &self.fixture {
            return &fixture.diagnostics;
        }
        global_lock_diagnostics()
    }

    fn now_ns(&self) -> u64 {
        #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
        if let Some(fixture) = &self.fixture {
            return fixture.clock.now_ns();
        }
        scheduler_hooks().now_ns()
    }

    /// Global stable identity used for total-order locking in `with_locks`.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Returns the `TaskId` of the current owner, if locked.
    pub fn owner(&self) -> Option<TaskId> {
        self.lock_queue().owner.map(|owner| owner.task)
    }

    /// Returns the current number of queued waiters.
    pub fn waiter_count(&self) -> usize {
        self.lock_queue().waiters.len()
    }

    /// Checks whether `task_id` currently owns this mutex, returning its first
    /// acquisition site if so.
    pub fn check_recursive(&self, task_id: TaskId) -> Option<&'static str> {
        self.lock_queue().owned_by(task_id).map(|owner| owner.site)
    }

    /// Acquires this mutex following the committed-grant rule
    /// (`guide/src/stdlib/prelude.md#scoped`):
    ///
    /// - If cancellation is already pending BEFORE assignment on the
    ///   uncontended path, returns `Err(MutexError::Interrupted)` with 0 grants
    ///   and 0 unlocks owed.
    /// - If withdrawal wins while queued, unlinks from queue and returns
    ///   `Err(MutexError::Interrupted)` with 0 unlocks owed.
    /// - A queued task that finds the mutex free when it wakes takes it if it
    ///   has waited longest.
    /// - Once ownership is assigned (uncontended or via direct handoff from
    ///   `unlock`), returns `Ok(())` **even if cancellation arrived before
    ///   resumption** so the caller arms cleanup before checking cancellation
    ///   and unlocks exactly once!
    pub fn lock_at_with_hooks<G, R>(
        &self,
        site: &'static str,
        on_after_uncontended_assign: G,
        on_resume_after_park: R,
    ) -> Result<(), MutexError>
    where
        G: FnOnce(),
        R: FnOnce(),
    {
        let hooks = scheduler_hooks();
        let me = hooks.current_task_id();

        // Read before the queue lock, which stays a leaf for this. A signal
        // that arrives later finds a waiter or a committed owner.
        let interrupted = hooks.check_interruption();
        let (mut ticket, since_ns, mut holder) = {
            let mut st = self.lock_queue_after_short_turn(me);
            // Recursion comes before cancellation, so that self-lock bugs are
            // always diagnosed with both sites (`guide/src/stdlib/sync.md`).
            if let Some(first) = st.owned_by(me) {
                return Err(self.recursive(first.site, site));
            }
            if let Some(intr) = interrupted {
                return Err(MutexError::Interrupted(intr));
            }
            if st.owner.is_none() {
                st.set_owner(Some(Owner {
                    task: me,
                    site,
                    since_ns: self.now_ns(),
                }));
                let note = st.note.take();
                drop(st);
                // The search must know before the value changes.
                if let Some(obj) = note {
                    crate::arc::actors::report_note(obj.get());
                }
                on_after_uncontended_assign();
                return Ok(());
            }
            let since_ns = self.now_ns();
            let ticket = st.waiters.push(Waiting {
                task: me,
                site,
                since_ns,
            });
            let holder = self.start_wait(&mut st, ticket.waiter, site, since_ns);
            (ticket, since_ns, holder)
        };
        let mut resume_hook = Some(on_resume_after_park);

        loop {
            super::actor::waits::check_mutex_wait(me, holder);
            ticket.park();
            if let Some(cb) = resume_hook.take() {
                cb();
            }

            let mut st = self.lock_queue_after_short_turn(me);
            let generation = ticket.waiter.generation;
            let first = st.waiters.is_first(&ticket);
            if first {
                st.called = false;
            }
            // Take it even if this task was cancelled meanwhile. The caller
            // checks that next, and its unlock wakes the task behind.
            if first && st.owner.is_none() {
                st.waiters.pop();
                st.set_owner(Some(Owner {
                    task: me,
                    site,
                    since_ns: self.now_ns(),
                }));
                self.diagnostics().record_wait_end(me, generation);
                drop(st);
                super::actor::waits::wait_is_over(me);
                return Ok(());
            }
            let woken = st.waiters.check(&mut ticket);
            self.diagnostics().record_wait_end(me, generation);
            // To park again continues the same wait.
            if matches!(woken, Woken::Waiting) {
                holder = self.start_wait(&mut st, ticket.waiter, site, since_ns);
                continue;
            }
            drop(st);
            super::actor::waits::wait_is_over(me);
            match woken {
                // Ownership was ALREADY committed to us by `unlock`!
                // Do NOT withdraw even if cancellation is pending.
                Woken::Answered => return Ok(()),
                // Withdrawal wins before grant and owes nothing.
                Woken::Interrupted(intr, _) => return Err(MutexError::Interrupted(intr)),
                Woken::Waiting => {}
            }
        }
    }

    pub(super) fn recursive(&self, first: &str, second: &str) -> MutexError {
        MutexError::RecursiveAcquisition {
            mutex_id: self.id,
            first_site: first.to_string(),
            second_site: second.to_string(),
        }
    }

    /// Publish the wait before this task looks for a cycle. The last task to
    /// close a cycle then sees all the others. Returns the owner it waits for.
    fn start_wait(
        &self,
        st: &mut MutexQueueState,
        waiter: WaiterHandle,
        site: &'static str,
        since_ns: u64,
    ) -> Option<TaskId> {
        let owner = st.owner;
        let record = st
            .record
            .get_or_insert_with(|| OwnerRecord::new(self.id, owner));
        self.diagnostics()
            .wait_for_mutex(waiter, record, site, since_ns);
        owner.map(|owner| owner.task)
    }

    /// Standard lock acquisition at source location `site`.
    pub fn lock_at(&self, site: &'static str) -> Result<(), MutexError> {
        self.lock_at_with_hooks(site, || {}, || {})
    }

    /// Releases this mutex. The oldest waiter is woken **outside** the queue
    /// lock. It becomes the owner here once it has waited for a while, and
    /// otherwise takes the free mutex unless a running task was faster.
    ///
    /// Bounded, non-parking, free of user callbacks (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`).
    pub fn unlock(&self) {
        let me = scheduler_hooks().current_task_id();
        let next_wake = {
            let mut st = self.lock_queue();
            assert!(
                st.owned_by(me).is_some(),
                "task {} attempted to unlock mutex {} owned by {:?}",
                me.0,
                self.id,
                st.owner.map(|owner| owner.task)
            );
            self.pass_on(&mut st)
        };

        if let Some(waiter) = next_wake {
            scheduler_hooks().wake_waiter(&waiter);
        }
    }
}

impl RawMutexCore {
    /// The end of a turn. Returns the task to wake.
    fn pass_on(&self, st: &mut MutexQueueState) -> Option<WaiterHandle> {
        let Some((waiter, &first)) = st.waiters.first() else {
            st.set_owner(None);
            return None;
        };
        let now = self.now_ns();
        let handoff = Handoff::choose(now.saturating_sub(first.since_ns), st.called);
        st.called = handoff != Handoff::Assign;
        if handoff == Handoff::Assign {
            st.waiters.pop();
            st.set_owner(Some(Owner {
                task: first.task,
                site: first.site,
                since_ns: now,
            }));
        } else {
            st.set_owner(None);
        }
        (handoff != Handoff::Coming).then_some(waiter)
    }
}

impl RawMutexCore {
    /// Leaves a note on this mutex, unless a task owns it, waits for it or is
    /// about to. The next owner then reports `obj`. Never waits.
    pub(crate) fn note_if_free(&self, obj: usize) -> bool {
        let mut state = match self.queue.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        // A free mutex with waiters goes to one of them, which looks for no
        // note.
        if state.owner.is_some() || state.waiters.first().is_some() {
            return false;
        }
        state.note = NonZeroUsize::new(obj);
        true
    }
}

/// [`RawMutexCore::note_if_free`] for the mutex at `obj`.
///
/// # Safety
/// `obj` is a live object with a lock from [`rt_mutex_init`].
// KANI: proof_mutex_note
pub(crate) unsafe fn note_if_free(obj: *const RtMutex) -> bool {
    // SAFETY: The caller lends the object with its lock.
    // KANI: proof_mutex_note
    let core = unsafe { &(*obj).core };
    core.note_if_free(obj.addr())
}

/// The number of the mutex at `obj`.
///
/// # Safety
/// `obj` is a live object with a lock from [`rt_mutex_init`].
// KANI: proof_mutex_in_its_object
pub(crate) unsafe fn id_of(obj: *const RtMutex) -> u64 {
    // SAFETY: The caller lends the object. The number never changes.
    // KANI: proof_mutex_in_its_object
    unsafe { (*obj).core.id }
}

/// RAII cleanup guard representing one committed mutex grant.
///
/// Dropping this guard releases the mutex exactly once with cancellation masked.
pub struct MutexGrant<'a> {
    core: &'a RawMutexCore,
}

impl<'a> MutexGrant<'a> {
    /// Acquires `core` at `site` and immediately arms RAII unlock cleanup.
    pub fn acquire(core: &'a RawMutexCore, site: &'static str) -> Result<Self, MutexError> {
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
        Self {
            inner: Arc::new(MutexInner {
                core: RawMutexCore::new(),
                value: StdMutex::new(initial),
            }),
        }
    }

    /// Creates a new task-owned mutex wired to an explicit [`LockDiagnostics`]
    /// registry and [`Clock`] (e.g., [`crate::sync::bridge::FakeClock`]).
    #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
    pub fn with_diagnostics_and_clock(
        initial: T,
        diagnostics: Arc<LockDiagnostics>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            inner: Arc::new(MutexInner {
                core: RawMutexCore::with_fixture(Fixture { diagnostics, clock }),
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
    pub fn lock_at(&self, site: &'static str) -> Result<MutexGrant<'_>, MutexError> {
        MutexGrant::acquire(&self.inner.core, site)
    }

    /// Acquires the mutex with deterministic test hooks for uncontended
    /// post-assign cancellation and contended post-park pause.
    pub fn lock_at_with_hooks<G, R>(
        &self,
        site: &'static str,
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
    pub fn read_at(&self, site: &'static str) -> Result<T, MutexError>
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
    pub fn update_at<F>(&self, site: &'static str, transform: F) -> Result<T, MutexError>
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
    pub fn with_lock_at<R, F>(&self, site: &'static str, work: F) -> Result<R, MutexError>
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
        site: &'static str,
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
// C ABI exports matching `finch_abi::symbols`
// ---------------------------------------------------------------------------

/// The object of a `Mutex` in a program. The header and the lock are at the
/// start of one allocation, and the value follows at [`MUTEX_VALUE_OFFSET`].
/// Whoever has a claim on the object can use the lock.
#[repr(C)]
pub struct RtMutex {
    header: ObjHeader,
    core: RawMutexCore,
}

const _: () = {
    assert!(std::mem::offset_of!(RtMutex, core) == OBJ_HEADER_SIZE);
    assert!(align_of::<RtMutex>() == OBJ_HEADER_ALIGN);
    // The proofs replace the lock primitive, which changes the size.
    assert!(cfg!(kani) || size_of::<RtMutex>() <= MUTEX_VALUE_OFFSET);
};

#[cfg(test)]
impl RtMutex {
    pub(crate) fn is_noted(&self) -> bool {
        self.core.lock_queue().note.is_some()
    }
}

#[cfg(any(kani, feature = "kani-check"))]
impl RtMutex {
    pub(crate) fn owner(&self) -> Option<TaskId> {
        self.core.owner()
    }

    /// The line that took the lock.
    pub(crate) fn held_at(&self) -> Option<&'static str> {
        self.core.lock_queue().owner.map(|owner| owner.site)
    }

    pub(crate) fn with_owner(desc: &'static TypeDesc, owner: Option<TaskId>) -> Self {
        let core = RawMutexCore::new();
        if let Ok(mut state) = core.queue.try_lock() {
            state.set_owner(owner.map(|task| Owner {
                task,
                site: "proof",
                since_ns: 0,
            }));
        }
        Self {
            header: ObjHeader::new_shared(desc),
            core,
        }
    }

    pub(crate) fn hold_queue(&self) -> Option<impl Sized + '_> {
        self.core.queue.try_lock().ok()
    }

    pub(crate) fn take_note(&self) -> Option<usize> {
        let note = self.core.lock_queue().note.take();
        note.map(NonZeroUsize::get)
    }
}

/// Validates a C ABI `mutexes[0..count]` pointer array (`2..=10`, all non-null) and
/// extracts their `&RawMutexCore` references.
///
/// # Safety
/// If `mutexes` is non-null and `count` is in `2..=10`, `mutexes` must point to `count`
/// readable `*mut RtMutex` elements where every non-null element points to a live `RtMutex`.
// KANI: proof_mutex_c_abi_multi
pub(crate) unsafe fn collect_mutex_cores<'a>(
    mutexes: *const *mut RtMutex,
    count: usize,
) -> Option<Vec<&'a RawMutexCore>> {
    if mutexes.is_null() || !(2..=10).contains(&count) {
        return None;
    }
    // SAFETY: Caller guarantees `mutexes` points to `count` valid pointers.
    // KANI: proof_mutex_c_abi_multi
    let ptrs = unsafe { std::slice::from_raw_parts(mutexes, count) };
    let mut cores = Vec::with_capacity(count);
    for &p in ptrs {
        if p.is_null() {
            return None;
        }
        // SAFETY: Each element is a valid live `RtMutex` pointer.
        // KANI: proof_mutex_c_abi_multi
        cores.push(unsafe { &(*p).core });
    }
    Some(cores)
}

/// Makes the lock of a new object (`finch_abi::symbols::RT_MUTEX_INIT`).
///
/// # Safety
/// `mutex` is an object with room for a lock behind its header. No other task
/// can reach it, and it has no lock yet.
// KANI: proof_mutex_in_its_object
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_mutex_init(mutex: *mut RtMutex) {
    // SAFETY: The caller lends the room for the lock, which holds no value.
    // KANI: proof_mutex_in_its_object
    unsafe { (&raw mut (*mutex).core).write(RawMutexCore::new()) };
}

/// The address of a mutex, for a list of several
/// (`finch_abi::symbols::RT_MUTEX_ADDRESS`). It is no claim, so its type does
/// not name a counted object.
#[unsafe(no_mangle)]
pub extern "C" fn rt_mutex_address(mutex: *mut RtMutex) -> *mut c_void {
    mutex.cast()
}

/// The place in the source that takes a lock, for the report of a deadlock.
/// Every lock passes here, so this does not check the text.
///
/// # Safety
/// `site` is null, or `len` bytes of UTF-8 that stay unchanged for the life of
/// the process. The compiler writes them from a `String`.
// KANI: proof_mutex_c_abi_single
unsafe fn call_site(site: *const u8, len: usize) -> &'static str {
    if site.is_null() {
        return "<unknown>";
    }
    // SAFETY: The caller supplies static UTF-8.
    // KANI: proof_mutex_c_abi_single
    unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(site, len)) }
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
/// `mutex` must be a valid live pointer whose lock `rt_mutex_init` made. The
/// site is as for [`call_site`].
// KANI: proof_mutex_c_abi_single
#[runtime(parks, names_caller)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_mutex_lock(
    mutex: *mut RtMutex,
    site: *const u8,
    site_len: usize,
) -> u8 {
    if mutex.is_null() {
        std::process::abort();
    }
    // SAFETY: Caller guarantees `mutex` is a valid live `RtMutex` pointer.
    // KANI: proof_mutex_c_abi_single
    let core = unsafe { &(*mutex).core };
    // SAFETY: The caller supplies static text.
    // KANI: proof_mutex_c_abi_single
    let site = unsafe { call_site(site, site_len) };
    match core.lock_at(site) {
        Ok(()) => CallStatus::Ok.as_u8(),
        Err(MutexError::Interrupted(_)) => CallStatus::Cancel.as_u8(),
        Err(error) => crate::trap::mutex(&error),
    }
}

/// Releases `mutex` (`finch_abi::symbols::RT_MUTEX_UNLOCK`).
///
/// # Safety
/// `mutex` must be a valid live pointer currently owned by the calling task.
// KANI: proof_mutex_c_abi_single
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_mutex_unlock(mutex: *mut RtMutex) {
    if mutex.is_null() {
        std::process::abort();
    }
    // SAFETY: Caller guarantees `mutex` is a valid live `RtMutex` pointer owned
    // by the calling task.
    // KANI: proof_mutex_c_abi_single
    let core = unsafe { &(*mutex).core };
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
/// The site is as for [`call_site`].
// KANI: proof_mutex_c_abi_multi
#[runtime(parks, names_caller)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_mutex_lock_multi(
    mutexes: *const *mut RtMutex,
    count: usize,
    site: *const u8,
    site_len: usize,
) -> u8 {
    // SAFETY: Caller guarantees `mutexes` covers `count` live `RtMutex` pointers.
    // KANI: proof_mutex_c_abi_multi
    let Some(cores) = (unsafe { collect_mutex_cores(mutexes, count) }) else {
        std::process::abort();
    };

    // SAFETY: The caller supplies static text.
    // KANI: proof_mutex_c_abi_multi
    let site = unsafe { call_site(site, site_len) };
    match acquire_multi_cores(&cores, site) {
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
// KANI: proof_mutex_c_abi_multi
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_mutex_unlock_multi(mutexes: *const *mut RtMutex, count: usize) {
    // SAFETY: Caller guarantees `mutexes` covers `count` live `RtMutex` pointers.
    // KANI: proof_mutex_c_abi_multi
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

/// Ends the lock of an object that is being destroyed
/// (`finch_abi::symbols::RT_MUTEX_DESTROY`). The object keeps its memory.
///
/// # Safety
/// The last claim on `mutex` is gone. Its lock came from [`rt_mutex_init`] and
/// ends here for the first time.
// KANI: proof_mutex_in_its_object
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_mutex_destroy(mutex: *mut RtMutex) {
    // SAFETY: The caller gives up the only access to the lock.
    // KANI: proof_mutex_in_its_object
    unsafe { (&raw mut (*mutex).core).drop_in_place() };
}

#[cfg(test)]
mod tests;
