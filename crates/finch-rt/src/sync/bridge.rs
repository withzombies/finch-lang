//! Pluggable scheduler hook bridge, wait registration handshake, and monotonic
//! / controllable test clocks for `scope` and `sync`.
//!
//! When `finch-rt`'s M:N scheduler (`rt-sched`) is wired in during runtime
//! initialization, it calls [`register_scheduler_hooks`] once with its static
//! implementation. Until then (and in standalone unit/stress tests), a complete
//! multi-threaded OS-thread + `Condvar` + timer-thread fallback is active so
//! every scope, cancellation, timeout, mutex, semaphore, channel, and service
//! invariant runs for real.

use super::hold::Hold;
use super::interruptions::PendingInterruptions;
use crate::sched::park::WaitPolicy;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};
use std::thread;

mod timers;
use timers::HostTimers;

/// Unique non-zero identifier for a Finch task (green thread or OS test thread).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId(pub u64);

/// Unique non-zero identifier for a structured scope or cancellation boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScopeId(pub u64);

/// Unique identifier for a scheduled timer registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TimerHandle(pub u64);

/// A generation-counted wait registration belonging to a specific task.
///
/// The generation prevents stale wakes from a retired wait from accidentally
/// waking a subsequent park on the same task (`guide/src/green-threads.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WaiterHandle {
    pub task_id: TaskId,
    pub generation: u64,
}

/// Cause of a task interruption delivered through cooperative checks or wakes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Interruption {
    /// Unconditional task or ancestor cancellation. Always overrides local
    /// scope failures and local timeouts.
    Cancelled,
    /// Targeted interruption aimed at a specific scope (`par let ...?`
    /// sibling failure, `withTimeout` expiry, or `withCancellation` handle).
    Targeted(ScopeId),
}

/// Outcome of parking a task on a [`WaiterHandle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitResult {
    /// The waiter was woken explicitly via [`SchedulerHooks::wake_waiter`].
    Woken,
    /// The park was interrupted by cancellation or a targeted scope signal.
    Interrupted(Interruption),
}

/// Where a new task should start. A started task never leaves its thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seat {
    /// On the thread that comes first, unless a free one has fewer tasks.
    Even,
    /// Next to its parent if possible, however many tasks are there. This is
    /// for short work that hands every result to a task on the same thread.
    Near,
    /// Behind the tasks that wait for this thread, so that an idle one comes
    /// first.
    Away,
}

/// A wait that has not ended, at the moment of the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingWait {
    /// The mark of the key callback that the task is in. Only what began after
    /// it can end the wait with a cancellation.
    pub hold: Option<ScopeId>,
}

/// Pluggable scheduler interface used by `scope` and `sync`.
///
/// `rt-sched` implements this trait and registers it via
/// [`register_scheduler_hooks`].
pub trait SchedulerHooks: Send + Sync + 'static {
    /// Returns the `TaskId` of the currently executing task.
    fn current_task_id(&self) -> TaskId;

    /// Spawns a new child task and returns its assigned `TaskId` synchronously
    /// before or as the child becomes runnable.
    fn spawn_child_task(&self, work: Box<dyn FnOnce(TaskId) + Send + 'static>) -> TaskId;

    /// Like [`Self::spawn_child_task`], with a wish where the child starts.
    fn seat_child_task(
        &self,
        work: Box<dyn FnOnce(TaskId) + Send + 'static>,
        _seat: Seat,
    ) -> TaskId {
        self.spawn_child_task(work)
    }

    /// Whether other tasks that cannot leave this thread wait for it.
    fn is_crowded(&self) -> bool {
        false
    }

    /// Allocates a fresh generation-counted wait registration for the current task.
    fn create_waiter(&self) -> WaiterHandle;

    /// Parks the current task on `waiter` until woken via [`Self::wake_waiter`]
    /// or (when `respect_cancel` is `true` and cancellation is not masked) until
    /// an interruption is pending.
    ///
    /// If [`Self::wake_waiter`] already fired for `waiter`'s generation before
    /// `park_waiter` is entered, this returns [`WaitResult::Woken`] immediately
    /// without sleeping.
    fn park_waiter(&self, waiter: &WaiterHandle, respect_cancel: bool) -> WaitResult {
        self.park_with_policy(waiter, WaitPolicy::normal(respect_cancel))
    }

    /// A drain forwards the first interruption without ever dropping its
    /// cancellation mask. Normal callers should use [`Self::park_waiter`].
    fn park_with_policy(&self, waiter: &WaiterHandle, policy: WaitPolicy) -> WaitResult;

    /// Wakes a previously created waiter if its generation is still active.
    ///
    /// Returns `true` if the wake matched the active generation, `false` if the
    /// waiter was already retired or stale.
    fn wake_waiter(&self, waiter: &WaiterHandle) -> bool;

    /// Retires `waiter` so any future late wakes for its generation are ignored.
    fn retire_waiter(&self, waiter: &WaiterHandle);

    /// Can a mandatory dependency still be proved for this exact generation?
    /// Unknown scheduler implementations conservatively decline the proof.
    fn pending_wait(&self, _waiter: WaiterHandle) -> Option<PendingWait> {
        None
    }

    fn wait_is_pending(&self, waiter: WaiterHandle) -> bool {
        self.pending_wait(waiter).is_some()
    }

    /// The mark of the current task's innermost key callback, which holds back
    /// what began before it.
    fn current_hold(&self) -> Option<ScopeId> {
        None
    }

    /// Checks whether the current task has an observable interruption.
    ///
    /// Returns `None` while cancellation is masked. When unmasked, unconditional
    /// [`Interruption::Cancelled`] takes precedence over any targeted interrupt.
    fn check_interruption(&self) -> Option<Interruption>;

    /// Inspect pending interruption while resolving a boundary, excluding
    /// the boundary's own signal. Never consume a signal or lift a cleanup
    /// mask. Ordinary waits and cancellation points use `check_interruption`.
    fn outer_interruption(&self, local: ScopeId) -> Option<Interruption>;

    /// Removes `scope_id` from the current task's pending targeted interruptions
    /// without disturbing outer targets or ancestor cancellation.
    ///
    /// Returns `true` if `scope_id` was present.
    fn consume_targeted_interrupt(&self, scope_id: ScopeId) -> bool;

    /// Sets cancellation masking for the current task, returning the previous
    /// masked state.
    ///
    /// Implementations should track nesting so nested masked regions never
    /// unmask an enclosing masked drain.
    fn set_cancel_masked(&self, masked: bool) -> bool;

    /// Returns `true` if cancellation is currently masked on the calling task.
    fn is_cancel_masked(&self) -> bool;

    /// Delivers an interruption (`Cancelled` or `Targeted(scope_id)`) to
    /// `task_id` and wakes its active cancellable waiter if any.
    fn notify_task_interrupted(&self, task_id: TaskId, cause: Interruption);

    /// Schedules a one-shot timer firing `callback` at `deadline_ns` on the
    /// monotonic clock.
    fn schedule_timer(
        &self,
        deadline_ns: u64,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> TimerHandle;

    /// Cancels a previously scheduled timer if it has not yet fired.
    fn cancel_timer(&self, handle: TimerHandle);

    /// Returns the current monotonic clock reading in nanoseconds.
    fn now_ns(&self) -> u64;
}

/// Clock abstraction supporting both the real scheduler monotonic clock and
/// deterministic fake clocks in tests (historical design archive: `book/plan.md` lines 878 & 990).
pub trait Clock: Send + Sync {
    /// Current monotonic time in nanoseconds.
    fn now_ns(&self) -> u64;

    /// Schedules `callback` to fire at `deadline_ns`.
    fn schedule_timer(
        &self,
        deadline_ns: u64,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> TimerHandle;

    /// Cancels a scheduled timer if not yet fired.
    fn cancel_timer(&self, handle: TimerHandle);
}

/// Default clock delegating to the active [`SchedulerHooks`].
///
/// Finch runs callbacks on a shared timer or reactor thread. Keep callbacks
/// short and nonblocking. They may add or cancel other timers. An unwinding
/// Rust panic ends that callback without stopping delivery to other callers.
#[derive(Debug, Default, Clone, Copy)]
pub struct RuntimeClock;

impl Clock for RuntimeClock {
    fn now_ns(&self) -> u64 {
        scheduler_hooks().now_ns()
    }

    fn schedule_timer(
        &self,
        deadline_ns: u64,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> TimerHandle {
        scheduler_hooks().schedule_timer(deadline_ns, callback)
    }

    fn cancel_timer(&self, handle: TimerHandle) {
        scheduler_hooks().cancel_timer(handle)
    }
}

#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
struct FakeTimerEntry {
    id: TimerHandle,
    deadline_ns: u64,
    callback: Option<Box<dyn FnOnce() + Send + 'static>>,
}

#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
struct FakeClockState {
    now_ns: u64,
    next_timer_id: u64,
    timers: Vec<FakeTimerEntry>,
}

/// Deterministic controllable test clock for timeout races and lock stall dumps.
///
/// Timers scheduled on `FakeClock` never fire asynchronously on a background
/// thread; tests advance time with [`Self::advance_ms`] / [`Self::advance_ns`]
/// and explicitly deliver due callbacks with [`Self::fire_due_timers`] (or
/// [`Self::advance_and_fire_ms`]) to force exact interleavings.
#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
pub struct FakeClock {
    state: Mutex<FakeClockState>,
}

#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
impl FakeClock {
    /// Creates a new fake clock initialized to `start_ms` milliseconds.
    pub fn new(start_ms: u64) -> Self {
        Self {
            state: Mutex::new(FakeClockState {
                now_ns: start_ms.saturating_mul(1_000_000),
                next_timer_id: 1,
                timers: Vec::new(),
            }),
        }
    }

    /// Returns the current fake clock time in milliseconds.
    pub fn now_ms(&self) -> u64 {
        self.now_ns() / 1_000_000
    }

    /// Advances the clock by `delta_ns` nanoseconds **without** firing timers.
    pub fn advance_ns(&self, delta_ns: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.now_ns = st.now_ns.saturating_add(delta_ns);
    }

    /// Advances the clock by `delta_ms` milliseconds **without** firing timers.
    pub fn advance_ms(&self, delta_ms: u64) {
        self.advance_ns(delta_ms.saturating_mul(1_000_000));
    }

    /// Sets the clock to an absolute timestamp in milliseconds without firing
    /// timers.
    pub fn set_ms(&self, absolute_ms: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.now_ns = absolute_ms.saturating_mul(1_000_000);
    }

    /// Fires all pending timers whose `deadline_ns <= now_ns` in deadline order,
    /// invoking callbacks **outside** the clock lock. Returns the number fired.
    pub fn fire_due_timers(&self) -> usize {
        let due = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = st.now_ns;
            let mut ready = Vec::new();
            let mut remaining = Vec::with_capacity(st.timers.len());
            for entry in st.timers.drain(..) {
                if entry.deadline_ns <= now {
                    ready.push(entry);
                } else {
                    remaining.push(entry);
                }
            }
            st.timers = remaining;
            ready.sort_by_key(|e| (e.deadline_ns, e.id));
            ready
        };
        let count = due.len();
        for mut entry in due {
            if let Some(cb) = entry.callback.take() {
                cb();
            }
        }
        count
    }

    /// Advances the clock by `delta_ms` milliseconds and immediately fires all
    /// timers due at or before the new time.
    pub fn advance_and_fire_ms(&self, delta_ms: u64) -> usize {
        self.advance_ms(delta_ms);
        self.fire_due_timers()
    }

    /// Returns the number of live (unfired, uncancelled) timers registered on
    /// this clock.
    pub fn pending_timer_count(&self) -> usize {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.timers.len()
    }
}

#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
impl Clock for FakeClock {
    fn now_ns(&self) -> u64 {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.now_ns
    }

    fn schedule_timer(
        &self,
        deadline_ns: u64,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> TimerHandle {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = TimerHandle(st.next_timer_id);
        st.next_timer_id += 1;
        st.timers.push(FakeTimerEntry {
            id,
            deadline_ns,
            callback: Some(callback),
        });
        id
    }

    fn cancel_timer(&self, handle: TimerHandle) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // A capture may cancel another timer when it is dropped.
        let removed = st
            .timers
            .iter()
            .position(|e| e.id == handle)
            .map(|i| st.timers.swap_remove(i));
        drop(st);
        drop(removed);
    }
}

/// RAII guard that masks task cancellation for mandatory cleanup/drain and
/// pops one mask level on drop.
pub struct CancelMaskGuard {
    _private: (),
}

impl CancelMaskGuard {
    /// Enters a cancellation-masked region on the current task.
    pub fn enter() -> Self {
        let _ = scheduler_hooks().set_cancel_masked(true);
        Self { _private: () }
    }
}

impl Drop for CancelMaskGuard {
    fn drop(&mut self) {
        let _ = scheduler_hooks().set_cancel_masked(false);
    }
}

// ---------------------------------------------------------------------------
// Global hook registration
// ---------------------------------------------------------------------------

static REGISTERED_HOOKS: OnceLock<&'static dyn SchedulerHooks> = OnceLock::new();
static DEFAULT_HOOKS: LazyLock<DefaultSchedulerHooks> = LazyLock::new(DefaultSchedulerHooks::new);

/// Registers the external M:N scheduler hooks (`rt-sched`).
///
/// May be called at most once before runtime concurrency primitives run.
pub fn register_scheduler_hooks(
    hooks: &'static dyn SchedulerHooks,
) -> Result<(), &'static dyn SchedulerHooks> {
    REGISTERED_HOOKS.set(hooks)
}

/// Returns the active [`SchedulerHooks`] implementation (either the registered
/// M:N scheduler or the default multi-threaded OS-thread + `Condvar` fallback).
pub fn scheduler_hooks() -> &'static dyn SchedulerHooks {
    REGISTERED_HOOKS.get().copied().unwrap_or(&*DEFAULT_HOOKS)
}

/// Returns the default OS-thread fallback [`SchedulerHooks`] for delegation when
/// calls originate outside a green thread.
pub(crate) fn default_scheduler_hooks() -> &'static DefaultSchedulerHooks {
    &DEFAULT_HOOKS
}

/// Resets cancellation / targeted-interrupt flags on the current OS thread's
/// default task control block and assigns it a fresh `TaskId`.
///
/// Useful in unit tests that want isolated task identities on a reused test
/// runner thread.
pub fn run_in_fresh_task<R, F: FnOnce(TaskId) -> R>(f: F) -> R {
    let hooks = &*DEFAULT_HOOKS;
    let fresh = hooks.allocate_task_id();
    hooks.ensure_tcb(fresh);
    let _task = HostTaskGuard::enter(Some(fresh));
    f(fresh)
}

// ---------------------------------------------------------------------------
// Default multi-threaded OS-thread + Condvar + Timer-thread SchedulerHooks
// ---------------------------------------------------------------------------

thread_local! {
    static CURRENT_TASK_ID: std::cell::Cell<Option<TaskId>> = const { std::cell::Cell::new(None) };
}

/// Restore any enclosing host task and retire only this invocation's
/// registration. Timer callbacks need a task only if they use scheduler hooks.
struct HostTaskGuard(Option<TaskId>);

impl HostTaskGuard {
    fn enter(id: Option<TaskId>) -> Self {
        Self(CURRENT_TASK_ID.replace(id))
    }
}

impl Drop for HostTaskGuard {
    fn drop(&mut self) {
        if let Some(id) = CURRENT_TASK_ID.replace(self.0) {
            DEFAULT_HOOKS.remove_tcb(id);
        }
    }
}

/// Run outside runtime locks. The Rust panic hook observes unwinding as
/// usual, but cleanup must continue even if the panic payload's destructor
/// reenters the runtime or itself unwinds.
pub(crate) fn try_callback<T>(callback: impl FnOnce() -> T) -> Option<T> {
    let mut payload = match catch_unwind(AssertUnwindSafe(callback)) {
        Ok(value) => return Some(value),
        Err(payload) => payload,
    };
    while let Err(next) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        payload = next;
    }
    None
}

/// Timer workers and reactors serve many independent callers. Retire the
/// callback's task only after releasing any panic payload.
pub(crate) fn run_timer_callback(callback: Box<dyn FnOnce() + Send + 'static>) {
    let _task = HostTaskGuard::enter(None);
    let _ = try_callback(callback);
}

struct TaskState {
    signals: PendingInterruptions,
    hold: Hold,
    next_generation: u64,
    active_waiter_gen: Option<u64>,
    woken_gen: Option<u64>,
}

impl TaskState {
    fn new() -> Self {
        Self {
            signals: PendingInterruptions::default(),
            hold: Hold::default(),
            next_generation: 0,
            active_waiter_gen: None,
            woken_gen: None,
        }
    }

    fn interruption(&self, policy: WaitPolicy) -> Option<Interruption> {
        self.hold.pending(&self.signals, policy, None)
    }
}

struct TaskControlBlock {
    state: Mutex<TaskState>,
    condvar: Condvar,
}

impl TaskControlBlock {
    fn new() -> Self {
        Self {
            state: Mutex::new(TaskState::new()),
            condvar: Condvar::new(),
        }
    }
}

/// Default multi-threaded OS-thread + `Condvar` + timer-thread implementation
/// of [`SchedulerHooks`].
pub struct DefaultSchedulerHooks {
    next_task_id: AtomicU64,
    tasks: Mutex<HashMap<TaskId, Arc<TaskControlBlock>>>,
    timers: Arc<HostTimers>,
}

impl DefaultSchedulerHooks {
    fn new() -> Self {
        Self {
            next_task_id: AtomicU64::new(1),
            tasks: Mutex::new(HashMap::new()),
            timers: HostTimers::new(),
        }
    }

    fn allocate_task_id(&self) -> TaskId {
        TaskId(self.next_task_id.fetch_add(1, Ordering::Relaxed))
    }

    fn ensure_tcb(&self, id: TaskId) -> Arc<TaskControlBlock> {
        let mut map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(id)
                .or_insert_with(|| Arc::new(TaskControlBlock::new())),
        )
    }

    fn lookup_tcb(&self, id: TaskId) -> Option<Arc<TaskControlBlock>> {
        let map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&id).cloned()
    }

    fn remove_tcb(&self, id: TaskId) {
        let mut map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let retired = map.remove(&id);
        drop(map);
        drop(retired);
    }

    fn current_tcb(&self) -> (TaskId, Arc<TaskControlBlock>) {
        let id = self.current_task_id();
        let tcb = self.ensure_tcb(id);
        (id, tcb)
    }
}

impl SchedulerHooks for DefaultSchedulerHooks {
    fn current_task_id(&self) -> TaskId {
        CURRENT_TASK_ID.with(|cell| {
            if let Some(id) = cell.get() {
                id
            } else {
                let id = self.allocate_task_id();
                self.ensure_tcb(id);
                cell.set(Some(id));
                id
            }
        })
    }

    fn spawn_child_task(&self, work: Box<dyn FnOnce(TaskId) + Send + 'static>) -> TaskId {
        let child_id = self.allocate_task_id();
        self.ensure_tcb(child_id);
        let spawn_result = thread::Builder::new()
            .name(format!("finch-task-{}", child_id.0))
            .spawn(move || {
                let _task = HostTaskGuard::enter(Some(child_id));
                work(child_id);
            });
        if let Err(err) = spawn_result {
            eprintln!("finch runtime fatal: failed to spawn OS thread for Finch child task: {err}");
            std::process::abort();
        }
        child_id
    }

    fn create_waiter(&self) -> WaiterHandle {
        let (task_id, tcb) = self.current_tcb();
        let mut st = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
        st.next_generation = st.next_generation.wrapping_add(1).max(1);
        let generation = st.next_generation;
        st.active_waiter_gen = Some(generation);
        if st.woken_gen != Some(generation) {
            st.woken_gen = None;
        }
        WaiterHandle {
            task_id,
            generation,
        }
    }

    fn park_with_policy(&self, waiter: &WaiterHandle, policy: WaitPolicy) -> WaitResult {
        let tcb = self.ensure_tcb(waiter.task_id);
        let mut st = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.woken_gen == Some(waiter.generation) {
                return WaitResult::Woken;
            }
            if let Some(intr) = st.interruption(policy) {
                return WaitResult::Interrupted(intr);
            }
            if st.active_waiter_gen != Some(waiter.generation) {
                return WaitResult::Woken;
            }
            st = tcb.condvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn wake_waiter(&self, waiter: &WaiterHandle) -> bool {
        let Some(tcb) = self.lookup_tcb(waiter.task_id) else {
            return false;
        };
        let mut st = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.active_waiter_gen == Some(waiter.generation) {
            st.woken_gen = Some(waiter.generation);
            tcb.condvar.notify_all();
            true
        } else {
            false
        }
    }

    fn retire_waiter(&self, waiter: &WaiterHandle) {
        if let Some(tcb) = self.lookup_tcb(waiter.task_id) {
            let mut st = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.active_waiter_gen == Some(waiter.generation) {
                st.active_waiter_gen = None;
            }
            if st.woken_gen == Some(waiter.generation) {
                st.woken_gen = None;
            }
        }
    }

    fn pending_wait(&self, waiter: WaiterHandle) -> Option<PendingWait> {
        let tcb = self.lookup_tcb(waiter.task_id)?;
        let state = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
        let same = state.active_waiter_gen == Some(waiter.generation)
            && state.woken_gen != Some(waiter.generation);
        same.then(|| state.hold.pending_wait(&state.signals))?
    }

    fn current_hold(&self) -> Option<ScopeId> {
        let (_, tcb) = self.current_tcb();
        let state = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
        state.hold.mark()
    }

    fn check_interruption(&self) -> Option<Interruption> {
        let (_, tcb) = self.current_tcb();
        let st = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
        st.interruption(WaitPolicy::FollowMask)
    }

    fn outer_interruption(&self, local: ScopeId) -> Option<Interruption> {
        let (_, tcb) = self.current_tcb();
        let st = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
        st.hold
            .pending(&st.signals, WaitPolicy::ForwardToChildren, Some(local))
    }

    fn consume_targeted_interrupt(&self, scope_id: ScopeId) -> bool {
        let (_, tcb) = self.current_tcb();
        let mut st = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
        st.signals.consume(scope_id)
    }

    fn set_cancel_masked(&self, masked: bool) -> bool {
        let (_, tcb) = self.current_tcb();
        let mut st = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
        st.hold.set_cleanup(masked)
    }

    fn is_cancel_masked(&self) -> bool {
        let (_, tcb) = self.current_tcb();
        let st = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
        st.hold.in_cleanup()
    }

    fn notify_task_interrupted(&self, task_id: TaskId, cause: Interruption) {
        // Task IDs are published only after registration. A late cancel
        // must not recreate a retired task with no owner to release it.
        let Some(tcb) = self.lookup_tcb(task_id) else {
            return;
        };
        let mut st = tcb.state.lock().unwrap_or_else(|e| e.into_inner());
        st.signals.record(cause);
        tcb.condvar.notify_all();
    }

    fn schedule_timer(
        &self,
        deadline_ns: u64,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> TimerHandle {
        self.timers.schedule(deadline_ns, callback)
    }

    fn cancel_timer(&self, handle: TimerHandle) {
        self.timers.cancel(handle);
    }

    fn now_ns(&self) -> u64 {
        self.timers.now_ns()
    }
}
