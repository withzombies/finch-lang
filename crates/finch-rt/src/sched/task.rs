//! Green-thread `Task` control block, identity, completion slot, and invariants.
//!
//! Each `Task` owns:
//! - A globally unique `TaskId`
//! - Its `GuardedStack` (reclaimed ONLY on the worker's scheduler stack after exit)
//! - Its saved `CpuContext` (accessed exclusively by its currently executing worker)
//! - Its `ParkStateMachine` (generation-counted wait & cancellation state)
//! - Its worker affinity (`UNPINNED` while stealable before first start, pinned to
//!   its starting worker once its stack is active — keeping stack migration off!)
//! - Runtime invariant detectors asserting at most one executing worker at a time
//!   and exactly one terminal outcome.

use core::cell::{Cell, UnsafeCell};
use core::ffi::c_void;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::sched::context::{CpuContext, TaskEntryFn};
use crate::sched::park::{ParkStateMachine, WakeDecision};
use crate::sched::requests::{Poll, Requests};
use crate::sched::segments::Floor;
use crate::sched::stack::GuardedStack;
use crate::scope::deadline::Deadline;
use crate::sync::ids::{Block, Ids};

/// Sentinel worker index meaning the task has never started and may be stolen by any worker.
pub const UNPINNED_WORKER: usize = usize::MAX;

/// The first worker owns the stack. Every later claim returns that owner.
pub(crate) fn claim_worker(pinned: &AtomicUsize, worker: usize) -> usize {
    match pinned.compare_exchange(UNPINNED_WORKER, worker, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => worker,
        Err(existing) => existing,
    }
}

thread_local! {
    static TASK_IDS: Block = const { Cell::new((0, 0)) };
}
static NEXT_TASK_ID: Ids = Ids::new(&TASK_IDS);

/// Globally unique non-zero identifier for a green thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId(pub u64);

impl TaskId {
    /// Allocates a fresh unique non-zero `TaskId`.
    pub fn next() -> Self {
        Self(NEXT_TASK_ID.next())
    }
}

/// Terminal outcome of a completed green thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskTerminal {
    /// Task closure returned normally.
    Completed,
    /// Task closure panicked (caught before crossing a context switch).
    Panicked(String),
}

struct CompletionSlot {
    terminal: Option<TaskTerminal>,
}

/// Heap-allocated green thread control block.
pub struct Task {
    /// Unique task identifier.
    pub id: TaskId,
    /// Generation-counted parking and cancellation state machine.
    pub park: ParkStateMachine,
    /// Compared with the stack pointer by every checked function entry.
    /// Lives here and not in the worker, so a cancellation needs no search
    /// for the worker and cannot reach a thread that has gone.
    pub(super) floor: Floor,
    /// The active task can look up its own cancellation state without
    /// searching the scheduler-wide table on every call.
    pub(crate) sync_registration: crate::sched_bridge::TaskRegistration,
    /// Immutable snapshots of task-scoped values at child launch.
    pub(crate) bindings: Mutex<crate::scope::context::Snapshot>,
    /// Earliest active request deadline, inherited at launch.
    pub(crate) deadline: Mutex<Option<crate::scope::deadline::Deadline>>,
    /// Parents above this task, including those that share its stack.
    pub(crate) nesting: AtomicU32,
    /// The test case that it belongs to, inherited at launch. Zero for none.
    pub(crate) test_case: AtomicU64,
    /// Items that it copied because a buffer had a second owner, for
    /// [`crate::collections::copies`]. Only the task itself uses it.
    pub(crate) copied_items: AtomicI64,
    /// Its parent wants it on the same worker. See [`Seat::Near`].
    pub(super) near: bool,
    /// When it ran lately, for its worker only. See [`super::worker::spread::Runs`].
    pub(super) runs: AtomicU64,
    /// Worker index once started (`UNPINNED_WORKER` while unstarted and stealable).
    pinned_worker: AtomicUsize,
    /// Monotonic dispatch epoch incremented each time a worker begins running this task.
    dispatch_epoch: AtomicU64,
    /// Epoch flagged by `sysmon` when this task exceeds its cooperative fairness quantum.
    yield_requested_epoch: AtomicU64,
    /// Concurrent execution guard: must never exceed `1`.
    executing_workers: AtomicUsize,
    /// Terminal publication guard: must equal `1` upon completion.
    terminal_count: AtomicUsize,
    /// Saved CPU context (only mutated while exclusively owned by one worker).
    context: UnsafeCell<CpuContext>,
    /// Written with the stack on first dispatch and installed on first entry.
    /// Each suspended continuation saves the active bounds.
    root_bounds: OnceLock<super::segments::Bounds>,
    /// Runs on the new stack when a worker first dispatches this task.
    trampoline: TaskEntryFn,
    // A parked task can resume on a linked segment, far from its root.
    #[cfg(finch_sanitize = "address")]
    pub(super) resume_bounds: Mutex<super::segments::Bounds>,
    /// Empty until a worker first runs the task, so a queued child costs only
    /// its closure. Taken and dropped ONLY on the scheduler stack on completion.
    stack: UnsafeCell<Option<GuardedStack>>,
    /// Entry closure (taken once by the task trampoline on first start).
    entry: UnsafeCell<Option<Box<dyn FnOnce() + Send + 'static>>>,
    /// Synchronized completion notification for joiners and root shutdown.
    completion: Mutex<CompletionSlot>,
    completion_cv: Condvar,
}

/// Takes the value out of an exclusively accessed `UnsafeCell<Option<T>>` once.
///
/// # Safety
/// Caller must hold exclusive access to `cell` (no concurrent reads or writes).
// KANI: proof_task_take_once_slot_and_context_ptr
pub(crate) unsafe fn take_once_slot<T>(cell: &UnsafeCell<Option<T>>) -> Option<T> {
    // SAFETY: Caller guarantees exclusive access to `cell`.
    // KANI: proof_task_take_once_slot_and_context_ptr
    unsafe { (*cell.get()).take() }
}

/// Fill an empty slot and report whether this call did it. A task switches
/// between workers' queues many times but receives one stack.
#[cfg_attr(kani, kani::modifies(slot))]
#[cfg_attr(kani, kani::ensures(|made: &bool| slot.is_some() && *made == old(slot.is_none())))]
pub(crate) fn fill_once<T>(slot: &mut Option<T>, make: impl FnOnce() -> T) -> bool {
    let empty = slot.is_none();
    if empty {
        *slot = Some(make());
    }
    empty
}

// SAFETY: `Task` synchronizes all cross-thread state via atomics, `ParkStateMachine`,
// `OnceLock` and mutexes. The `UnsafeCell` fields (`context`, `stack`, `entry`) are
// exclusively accessed by the single worker that owns execution (enforced by
// `ParkStateMachine::claim_runnable` and checked by `executing_workers`).
// KANI: proof_task_exclusive_ownership_and_send_sync
unsafe impl Send for Task {}
// SAFETY: Same synchronization invariant as `Send`: `UnsafeCell` fields are never
// concurrently accessed from two threads.
// KANI: proof_task_exclusive_ownership_and_send_sync
unsafe impl Sync for Task {}

impl Task {
    /// Allocates a fresh stealable green thread with a default guarded stack.
    pub fn new(
        entry: Box<dyn FnOnce() + Send + 'static>,
        trampoline_entry: TaskEntryFn,
    ) -> std::io::Result<Arc<Self>> {
        Self::new_with_id(TaskId::next(), entry, trampoline_entry)
    }

    /// Allocates a stealable green thread with a pre-assigned `TaskId`.
    pub fn new_with_id(
        id: TaskId,
        entry: Box<dyn FnOnce() + Send + 'static>,
        trampoline_entry: TaskEntryFn,
    ) -> std::io::Result<Arc<Self>> {
        Ok(Self::unstarted(id, entry, trampoline_entry, false))
    }

    /// Registers, completion, park state, entry and task identity are
    /// initialized afresh on every spawn. The stack arrives on first dispatch.
    pub(super) fn unstarted(
        id: TaskId,
        entry: Box<dyn FnOnce() + Send + 'static>,
        trampoline_entry: TaskEntryFn,
        near: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            park: ParkStateMachine::new_runnable(),
            floor: Floor::new(),
            sync_registration: Default::default(),
            bindings: Mutex::new(crate::scope::context::Snapshot::capture()),
            nesting: AtomicU32::new(crate::scope::nesting::below_current()),
            copied_items: AtomicI64::new(0),
            deadline: Mutex::new(crate::scope::deadline::snapshot()),
            test_case: AtomicU64::new(crate::test_case::of_current_task()),
            near,
            runs: AtomicU64::new(0),
            pinned_worker: AtomicUsize::new(UNPINNED_WORKER),
            dispatch_epoch: AtomicU64::new(0),
            yield_requested_epoch: AtomicU64::new(0),
            executing_workers: AtomicUsize::new(0),
            terminal_count: AtomicUsize::new(0),
            context: UnsafeCell::new(CpuContext::default()),
            root_bounds: OnceLock::new(),
            trampoline: trampoline_entry,
            #[cfg(finch_sanitize = "address")]
            resume_bounds: Mutex::new(super::segments::Bounds::default()),
            stack: UnsafeCell::new(None),
            entry: UnsafeCell::new(Some(entry)),
            completion: Mutex::new(CompletionSlot { terminal: None }),
            completion_cv: Condvar::new(),
        })
    }

    /// Give the task its stack and first register state. Only an empty
    /// mapping may arrive here. Later dispatches change nothing.
    ///
    /// # Safety
    /// The caller has claimed this task's execution and it is not running.
    // KANI: proof_task_take_once_slot_and_context_ptr
    pub(super) unsafe fn prepare_stack(self: &Arc<Self>, make: impl FnOnce() -> GuardedStack) {
        // SAFETY: The execution claim gives this worker the only access.
        // KANI: proof_task_take_once_slot_and_context_ptr
        let slot = unsafe { &mut *self.stack.get() };
        if !fill_once(slot, make) {
            return;
        }
        let Some(stack) = slot.as_ref() else {
            return;
        };
        let bounds = super::segments::Bounds::of(stack);
        let _ = self.root_bounds.set(bounds);
        #[cfg(finch_sanitize = "address")]
        {
            *self.resume_bounds.lock().unwrap_or_else(|e| e.into_inner()) = bounds;
        }
        let task_raw = Arc::as_ptr(self) as *mut c_void;
        // SAFETY: The same claim covers the saved registers of a task that
        // has never run.
        // KANI: proof_task_take_once_slot_and_context_ptr
        unsafe {
            *self.context.get() = CpuContext::init_for_task(stack, self.trampoline, task_raw);
        }
    }

    /// Empty bounds before the first dispatch.
    pub(super) fn root_bounds(&self) -> super::segments::Bounds {
        self.root_bounds.get().copied().unwrap_or_default()
    }

    /// Record a cancellation, then make the next recursive call look for it.
    /// The caller enqueues the task if the decision says so.
    pub(crate) fn request_cancel(&self, scope_id: u64) -> WakeDecision {
        let decision = self.park.request_cancel(scope_id);
        self.floor.mark();
        decision
    }

    /// Only the running task changes its own mask. A check during the cleanup
    /// may have removed the mark of a cancellation that counts again now.
    pub(crate) fn set_cancel_masked(&self, masked: bool) -> bool {
        let previous = self.park.set_cancel_masked(masked);
        if !masked {
            self.mark_if_cancelled();
        }
        previous
    }

    /// As the end of a mask, for a key callback.
    pub(super) fn end_callback(&self) -> Option<Deadline> {
        let limit = self.park.end_callback();
        self.mark_if_cancelled();
        limit
    }

    fn mark_if_cancelled(&self) {
        if self.park.is_cancel_active() {
            self.floor.mark();
        }
    }

    /// Returns `Some(worker_idx)` if this task's stack is already active and pinned,
    /// or `None` if it has never started and is eligible for stealing.
    pub fn pinned_worker(&self) -> Option<usize> {
        let idx = self.pinned_worker.load(Ordering::Acquire);
        if idx == UNPINNED_WORKER {
            None
        } else {
            Some(idx)
        }
    }

    /// Only the scheduler can choose the owner, after claiming execution.
    /// An outside caller cannot know which worker will win a steal.
    pub(super) fn pin_to_worker(&self, worker_idx: usize) -> usize {
        claim_worker(&self.pinned_worker, worker_idx)
    }

    /// Marks the beginning of exclusive execution on a worker, returning the fresh dispatch epoch.
    ///
    /// Panics if another worker is concurrently executing this task.
    pub fn begin_execution(&self) -> u64 {
        let prev = self.executing_workers.fetch_add(1, Ordering::AcqRel);
        assert_eq!(
            prev, 0,
            "invariant violation: task {:?} entered execution on two workers simultaneously",
            self.id
        );
        self.dispatch_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Marks the end of exclusive execution on the worker's scheduler stack.
    pub fn end_execution(&self) {
        let prev = self.executing_workers.fetch_sub(1, Ordering::AcqRel);
        assert_eq!(
            prev, 1,
            "invariant violation: task {:?} exited execution without active owner",
            self.id
        );
    }

    /// Returns the current dispatch epoch.
    pub fn dispatch_epoch(&self) -> u64 {
        self.dispatch_epoch.load(Ordering::Acquire)
    }

    /// Called by `sysmon` to cooperatively ask `self` to yield on `expected_epoch`.
    pub fn request_yield_for_epoch(&self, expected_epoch: u64) {
        if self.dispatch_epoch.load(Ordering::Acquire) == expected_epoch {
            self.yield_requested_epoch
                .store(expected_epoch, Ordering::Release);
            // A late one only makes the next dispatch look once.
            self.park.requests.raise(Requests::YIELD);
        }
    }

    /// The check of a loop, for the task that runs.
    pub(super) fn poll(&self) -> Poll {
        let cancelled = || self.park.is_cancel_active();
        let yields = || self.is_yield_requested();
        self.park.requests.settle(cancelled, yields)
    }

    /// Returns `true` if `sysmon` requested a fairness yield for the *current* dispatch epoch.
    pub fn is_yield_requested(&self) -> bool {
        let epoch = self.dispatch_epoch.load(Ordering::Acquire);
        epoch != 0 && self.yield_requested_epoch.load(Ordering::Acquire) == epoch
    }

    /// Clears a consumed fairness yield request for the current epoch.
    pub fn clear_yield_request(&self) {
        self.yield_requested_epoch.store(0, Ordering::Release);
    }

    /// Returns a raw pointer to the task's `CpuContext`.
    ///
    /// # Safety
    /// Caller must be the single executing worker owning this task.
    // KANI: proof_task_take_once_slot_and_context_ptr
    pub unsafe fn context_ptr(&self) -> *mut CpuContext {
        self.context.get()
    }

    /// Takes the initial task closure once from the task trampoline.
    ///
    /// # Safety
    /// Must be called exactly once by the executing task trampoline on first launch.
    // KANI: proof_task_take_once_slot_and_context_ptr
    pub unsafe fn take_entry(&self) -> Option<Box<dyn FnOnce() + Send + 'static>> {
        // SAFETY: Caller guarantees exclusive execution on the task's first start.
        // KANI: proof_task_take_once_slot_and_context_ptr
        unsafe { take_once_slot(&self.entry) }
    }

    /// Reclaims and drops the task's `GuardedStack` (`munmap`).
    ///
    /// # Safety
    /// MUST ONLY be called from the worker's scheduler stack after the task has
    /// permanently switched out and will never resume again.
    // KANI: proof_task_take_once_slot_and_context_ptr
    pub unsafe fn reclaim_stack_on_scheduler(&self) {
        // SAFETY: The caller guarantees this task can never run again.
        // KANI: proof_task_take_once_slot_and_context_ptr
        drop(unsafe { self.take_completed_stack() });
    }

    /// Detach a completed task's root, even if a join handle outlives it.
    ///
    /// # Safety
    /// The caller must be back on the scheduler stack after the final
    /// context switch and must have permanently disabled task resumption.
    // KANI: proof_task_take_once_slot_and_context_ptr
    pub(super) unsafe fn take_completed_stack(&self) -> Option<GuardedStack> {
        // SAFETY: Task has completed and switched back onto the scheduler stack;
        // no thread will ever access this stack again.
        // KANI: proof_task_take_once_slot_and_context_ptr
        unsafe { take_once_slot(&self.stack) }
    }

    /// Publishes the task's single terminal outcome and wakes any OS-thread joiners.
    pub fn publish_terminal(&self, outcome: TaskTerminal) {
        let prev = self.terminal_count.fetch_add(1, Ordering::AcqRel);
        assert_eq!(
            prev, 0,
            "invariant violation: task {:?} published terminal outcome more than once",
            self.id
        );
        let mut slot = self.completion.lock().unwrap_or_else(|e| e.into_inner());
        slot.terminal = Some(outcome);
        self.completion_cv.notify_all();
    }

    /// Returns how many times a terminal outcome was published (`0` or `1`).
    pub fn terminal_count(&self) -> usize {
        self.terminal_count.load(Ordering::Acquire)
    }

    /// Blocks an external OS thread until this task finishes and returns its terminal outcome.
    pub fn wait_blocking(&self) -> TaskTerminal {
        let mut slot = self.completion.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(terminal) = slot.terminal.clone() {
                return terminal;
            }
            slot = self
                .completion_cv
                .wait(slot)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Returns the terminal outcome if the task has already completed.
    pub fn try_terminal(&self) -> Option<TaskTerminal> {
        self.completion
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .terminal
            .clone()
    }
}

/// Join handle returned by `Runtime::spawn` for observing task completion & cancellation.
#[derive(Clone)]
pub struct TaskHandle {
    task: Arc<Task>,
}

impl TaskHandle {
    /// Creates a handle wrapping `task`.
    pub fn new(task: Arc<Task>) -> Self {
        Self { task }
    }

    /// Returns the underlying task's unique `TaskId`.
    pub fn id(&self) -> TaskId {
        self.task.id
    }

    /// Returns a reference to the underlying `Arc<Task>`.
    pub fn task(&self) -> &Arc<Task> {
        &self.task
    }

    /// Blocks the calling OS thread until this task finishes.
    pub fn join_blocking(&self) -> TaskTerminal {
        self.task.wait_blocking()
    }

    /// Returns how many terminal outcomes were published for this task (`1` after completion).
    pub fn terminal_count(&self) -> usize {
        self.task.terminal_count()
    }
}

#[cfg(not(any(miri, kani)))]
#[test]
fn repeated_and_competing_claims_keep_the_first_worker() -> std::io::Result<()> {
    extern "C" fn never_entered(_: *mut c_void) -> ! {
        std::process::abort()
    }
    let task = Task::new(Box::new(|| {}), never_entered)?;
    assert_eq!(task.pinned_worker(), None);
    assert_eq!(task.park.claim_runnable(), Ok(()));
    assert_eq!(task.pin_to_worker(1), 1);
    assert_eq!(task.pinned_worker(), Some(1));
    assert_eq!(task.pin_to_worker(1), 1);
    assert_eq!(task.pin_to_worker(0), 1);
    assert_eq!(task.pinned_worker(), Some(1));
    Ok(())
}
