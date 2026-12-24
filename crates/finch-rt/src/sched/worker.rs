//! M:N green-thread scheduler runtime, worker loops, work stealing, and C ABI entry points.
//!
//! Design invariants (`guide/src/green-threads.md`):
//! - Reclaim each guarded root stack from the worker's scheduler stack on exit.
//! - Each worker has two synchronized local lanes:
//!   - `stealable`: never-started tasks eligible for work stealing and `sysmon` rescue.
//!   - `pinned`: active suspended stack continuations pinned to their starting OS worker
//!     (stack migration remains OFF until proven safe).
//! - A worker with more live tasks than a free one leaves it the next new task
//!   (`spread`).
//! - Dedicated `kqueue` reactor thread keeps socket readiness and timers independent of
//!   any worker blocked in foreign code.
//! - Background `sysmon` thread drives cooperative fairness yields and `InForeign(g) ->
//!   HandedOff(g)` permit handoff + spare worker wakeup.

use core::cell::Cell;
use core::ffi::c_void;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use finch_abi::CallStatus;

use crate::sched::OsPoller;
use crate::sched::blocking_pool::BlockingPool;
use crate::sched::cli_flags::{parse_c_argv, set_par_map_default};
use crate::sched::context::{CpuContext, context_switch};
use crate::sched::park::{ParkCommit, WaitOutcome, WakeDecision, WakeReasons};
use crate::sched::poller_kqueue::EnqueueCallback;
use crate::sched::requests::Poll;
use crate::sched::segments::SparePool;
use crate::sched::stack::GuardedStack;
use crate::sched::sysmon::{
    Monitor, PermitPool, PermitStats, RuntimeConfig, RuntimeDump, WorkerControl, WorkerDump,
    WorkerState,
};
use crate::sched::task::{Task, TaskHandle, TaskId, TaskTerminal};
use crate::sync::bridge::Seat;

pub(crate) mod queues;
pub(crate) mod spread;
use queues::{Dispatch, LocalQueues, peer_order};
use spread::{Load, Phase, Windows, leaves_to, may_start};

const STEAL_BATCH_LIMIT: usize = 16;
const GLOBAL_POLL_CADENCE: usize = 8;

/// Reason a green thread switched back onto its worker's scheduler stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskExitAction {
    Yield,
    Park { wait_gen: u64 },
    Complete,
}

/// Shared worker metadata accessible from peer workers, poller, and `sysmon`.
pub(crate) struct WorkerSlot {
    pub(crate) index: usize,
    /// For wakes of tasks that were registered on this worker.
    pub(crate) runtime: Weak<RuntimeInner>,
    local: Mutex<LocalQueues<Arc<Task>>>,
    /// The length of the stealable lane when its lock was last released.
    /// Thieves pass over a worker with nothing to take.
    fresh: AtomicUsize,
    load: Load,
    /// How often another thread had to wake this one.
    #[cfg(test)]
    wakes: AtomicUsize,
    pub(crate) control: Mutex<WorkerControl>,
    sleeping: Mutex<bool>,
    /// True from before the last look at the queues until the wake.
    asleep: AtomicBool,
    /// This worker was woken to look for unstarted work and holds the
    /// runtime's only place in `searching`.
    searches: AtomicBool,
    wake_cv: Condvar,
}

impl WorkerSlot {
    fn new(index: usize, runtime: Weak<RuntimeInner>) -> Self {
        Self {
            index,
            runtime,
            local: Mutex::new(LocalQueues::new()),
            fresh: AtomicUsize::new(0),
            load: Load::new(),
            #[cfg(test)]
            wakes: AtomicUsize::new(0),
            control: Mutex::new(WorkerControl::new()),
            sleeping: Mutex::new(false),
            asleep: AtomicBool::new(false),
            searches: AtomicBool::new(false),
            wake_cv: Condvar::new(),
        }
    }

    fn with_queues<R>(&self, f: impl FnOnce(&mut LocalQueues<Arc<Task>>) -> R) -> R {
        let mut queues = self.local.lock().unwrap_or_else(|e| e.into_inner());
        let result = f(&mut queues);
        self.fresh.store(queues.stealable.len(), Ordering::Relaxed);
        result
    }

    /// Only a sleeping worker can accept a notification. An Idle control
    /// record can also mean the worker has claimed a task but has yet to
    /// publish Running. A wake sent to that worker could strand a second
    /// task indefinitely if the first waits for it at a native barrier.
    fn wake(&self) -> bool {
        self.wake_for(false)
    }

    /// Whoever publishes work and then reads false here comes before the
    /// worker's own last look at the queues, which will find that work.
    fn is_asleep(&self) -> bool {
        self.asleep.load(Ordering::SeqCst)
    }

    fn wake_for(&self, search: bool) -> bool {
        if !self.is_asleep() {
            return false;
        }
        let mut sleeping = self.sleeping.lock().unwrap_or_else(|e| e.into_inner());
        if !*sleeping {
            return false;
        }
        *sleeping = false;
        self.asleep.store(false, Ordering::SeqCst);
        self.searches.store(search, Ordering::Relaxed);
        self.wake_cv.notify_one();
        #[cfg(test)]
        self.wakes.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Recheck the queues and permit after announcing the sleep. Either
    /// we see a new arrival or the sender sees a sleeping worker. Pinned
    /// work always joins the fair permit queue, even with no free permit.
    /// New work that belongs on another worker does not keep this one awake,
    /// but that worker may be asleep and must hear of it.
    fn wait_if_idle(&self, runtime: &Arc<RuntimeInner>) {
        runtime.end_search(self);
        let mut sleeping = self.sleeping.lock().unwrap_or_else(|e| e.into_inner());
        self.asleep.store(true, Ordering::SeqCst);
        let startable = runtime.has_startable();
        if runtime.shutdown.load(Ordering::SeqCst)
            || self.has_pinned()
            || (startable && runtime.may_start_on(self))
        {
            self.asleep.store(false, Ordering::SeqCst);
            return;
        }
        *sleeping = true;
        if startable {
            // Two workers that wake each other must not hold their own locks.
            drop(sleeping);
            runtime.wake_idle_worker(Some(self.index));
            sleeping = self.sleeping.lock().unwrap_or_else(|e| e.into_inner());
        }
        while *sleeping {
            sleeping = self
                .wake_cv
                .wait(sleeping)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(crate) fn has_pinned(&self) -> bool {
        self.with_queues(|queues| !queues.pinned.is_empty())
    }
}

/// Thread-local context active only while executing inside a Finch worker OS thread.
pub(crate) struct WorkerTls {
    pub(crate) runtime: Arc<RuntimeInner>,
    pub(crate) worker: Arc<WorkerSlot>,
    sched_ctx: CpuContext,
    pub(crate) native_call_stack: GuardedStack,
    current_task: *const Task,
    exit_action: Option<TaskExitAction>,
    holds_permit: bool,
}

thread_local! {
    static ACTIVE_WORKER_TLS: Cell<*mut WorkerTls> = const { Cell::new(std::ptr::null_mut()) };
    static NATIVE_STACK_BUSY: Cell<bool> = const { Cell::new(false) };
}

static DEFAULT_RUNTIME: OnceLock<Mutex<Option<Weak<RuntimeInner>>>> = OnceLock::new();

fn default_runtime_slot() -> &'static Mutex<Option<Weak<RuntimeInner>>> {
    DEFAULT_RUNTIME.get_or_init(|| Mutex::new(None))
}

/// Registers `rt` as the process's current active runtime for C ABI entry points.
fn install_default_runtime(rt: &Arc<RuntimeInner>) {
    let mut slot = default_runtime_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *slot = Some(Arc::downgrade(rt));
}

/// Reads `current_task` from a raw `WorkerTls` pointer (returning null if `tls_ptr` is null).
///
/// # Safety
/// A non-null pointer must be aligned, point into live worker-local storage
/// for a `WorkerTls` and allow reads of the initialized `current_task` field.
/// This copies the pointer without following it or borrowing the whole worker.
// KANI: proof_worker_tls_null_and_field_access_safety
pub(crate) unsafe fn read_tls_current_task_ptr(tls_ptr: *mut WorkerTls) -> *const Task {
    if tls_ptr.is_null() {
        std::ptr::null()
    } else {
        // SAFETY: The caller guarantees the field is readable and initialized.
        // KANI: proof_worker_tls_null_and_field_access_safety
        unsafe { (*tls_ptr).current_task }
    }
}

/// Updates `holds_permit` on a raw `WorkerTls` pointer, returning `true` if updated.
///
/// # Safety
/// A non-null pointer must be aligned and point into live worker-local storage
/// for a `WorkerTls` with exclusive write access to the `holds_permit` field.
// KANI: proof_worker_tls_null_and_field_access_safety
pub(crate) unsafe fn set_tls_holds_permit(tls_ptr: *mut WorkerTls, holds: bool) -> bool {
    if tls_ptr.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees exclusive thread-local access to `tls_ptr`.
    // KANI: proof_worker_tls_null_and_field_access_safety
    unsafe {
        (*tls_ptr).holds_permit = holds;
    }
    true
}

/// Exercise the two raw field accesses without starting an OS worker or
/// mapping a stack. Keep the fields private to this module.
#[cfg(any(test, kani, feature = "kani-check"))]
pub(crate) fn check_tls_fields(running: bool, prior: bool, holds: bool) {
    let mut storage = std::mem::MaybeUninit::<WorkerTls>::uninit();
    let ptr = storage.as_mut_ptr();
    // Compare the address of a real slot without initializing or reading a task.
    let slot = std::mem::MaybeUninit::<Task>::uninit();
    let task = if running {
        slot.as_ptr()
    } else {
        std::ptr::null()
    };
    // SAFETY: The storage is aligned and exclusively owned. Initialize both
    // fields before reading them. Never form a reference to or drop the
    // partially initialized worker.
    // KANI: proof_worker_tls_null_and_field_access_safety
    unsafe {
        (&raw mut (*ptr).current_task).write(task);
        (&raw mut (*ptr).holds_permit).write(prior);
        assert!(
            read_tls_current_task_ptr(ptr) == task,
            "read current worker task"
        );
        assert!(
            set_tls_holds_permit(ptr, holds),
            "live worker accepts permit update"
        );
        assert!(
            (*ptr).holds_permit == holds,
            "assign requested permit state"
        );
        assert!((*ptr).current_task == task, "permit update preserves task");
    }
}

/// Maps cancellation-active status to the C ABI `CallStatus` byte for `rt_poll_check`/`rt_yield_now`.
pub(crate) const fn poll_call_status(cancel_active: bool) -> u8 {
    if cancel_active {
        CallStatus::Cancel.as_u8()
    } else {
        CallStatus::Ok.as_u8()
    }
}

/// Converts a signed C ABI millisecond sleep count into a non-negative `Duration`.
pub(crate) fn millis_to_sleep_duration(millis: i64) -> Duration {
    if millis <= 0 {
        Duration::ZERO
    } else {
        Duration::from_millis(millis as u64)
    }
}

/// Returns the active runtime from TLS (if on a green-thread worker) or the default runtime.
pub(crate) fn active_runtime_inner() -> Option<Arc<RuntimeInner>> {
    let from_tls = ACTIVE_WORKER_TLS.with(|cell| {
        let ptr = cell.get();
        if ptr.is_null() {
            None
        } else {
            // SAFETY: `ptr` points to the live `WorkerTls` on the current worker OS thread's
            // scheduler stack for the entire lifetime of the worker loop.
            // KANI: proof_worker_tls_null_and_field_access_safety
            Some(Arc::clone(unsafe { &(*ptr).runtime }))
        }
    });
    if from_tls.is_some() {
        return from_tls;
    }
    default_runtime_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(Weak::upgrade)
}

/// Lends the runtime and the slot of this worker to a task that runs on it.
/// All workers write to the count of a cloned runtime, so work that every
/// child needs borrows it. The callback must not park.
pub(crate) fn with_current_worker<R>(
    f: impl FnOnce(&Arc<RuntimeInner>, &Arc<WorkerSlot>) -> R,
) -> Option<R> {
    ACTIVE_WORKER_TLS.with(|cell| {
        let ptr = cell.get();
        // SAFETY: `ptr` is null or this worker's live record. Its runtime and
        // worker never change while the pointer is installed.
        // KANI: proof_worker_tls_null_and_field_access_safety
        let (runtime, worker) = unsafe {
            if read_tls_current_task_ptr(ptr).is_null() {
                return None;
            }
            (&(*ptr).runtime, &(*ptr).worker)
        };
        Some(f(runtime, worker))
    })
}

/// Returns a clone of the currently executing green thread's `Arc<Task>`, if running
/// inside a Finch green thread.
pub fn current_task() -> Option<Arc<Task>> {
    ACTIVE_WORKER_TLS.with(|cell| {
        let ptr = cell.get();
        // SAFETY: `ptr` is null or valid on the active worker thread; `current_task` is non-null
        // only while a task is actively executing with a live `Arc<Task>` held on the worker's
        // scheduler stack.
        // KANI: proof_worker_tls_null_and_field_access_safety
        unsafe {
            let task_ptr = read_tls_current_task_ptr(ptr);
            if task_ptr.is_null() {
                None
            } else {
                Arc::increment_strong_count(task_ptr);
                Some(Arc::from_raw(task_ptr))
            }
        }
    })
}

/// Read a value from the running task without cloning its Arc. Finish
/// the read before yielding. The result cannot borrow the task.
pub(crate) fn read_current_task<R>(read: impl FnOnce(&Task) -> R) -> Option<R> {
    ACTIVE_WORKER_TLS.with(|cell| {
        // SAFETY: TLS is null or points at this worker's live record.
        // A non-null current task has a strong Arc on the scheduler stack
        // throughout this dispatch. No reference escapes the callback.
        // KANI: proof_worker_tls_null_and_field_access_safety
        unsafe { read_tls_current_task_ptr(cell.get()).as_ref() }.map(read)
    })
}

/// Returns the current green thread's `TaskId`, or `None` if called on an external OS thread.
pub fn current_task_id() -> Option<TaskId> {
    read_current_task(|task| task.id)
}

/// Makes the running task yield at its next poll.
pub(crate) fn request_own_yield() {
    read_current_task(|task| task.request_yield_for_epoch(task.dispatch_epoch()));
}

/// Whether the running task should end soon, because it is cancelled or its
/// time is over.
pub(crate) fn current_task_must_end() -> bool {
    current_task_cancelled() || crate::scope::deadline::expired()
}

/// Whether another task has started on this worker and has not ended. It can
/// only go on here.
pub(crate) fn worker_has_other_tasks() -> bool {
    with_current_worker(|_, worker| worker.load.live() > 1).unwrap_or(false)
}

pub(crate) fn current_task_cancelled() -> bool {
    read_current_task(|task| task.park.is_cancel_active()).unwrap_or(false)
}

/// Returns the current OS worker index, or `None` if called outside a Finch worker thread.
pub fn current_worker_index() -> Option<usize> {
    ACTIVE_WORKER_TLS.with(|cell| {
        let ptr = cell.get();
        if ptr.is_null() {
            None
        } else {
            // SAFETY: `ptr` points to this worker thread's live `WorkerTls`.
            // KANI: proof_worker_tls_null_and_field_access_safety
            Some(unsafe { (&*ptr).worker.index })
        }
    })
}

/// Shared internal state of an M:N `Runtime`.
pub(crate) struct RuntimeInner {
    began: Instant,
    pub(crate) config: RuntimeConfig,
    pub(crate) permits: PermitPool,
    global_stealable: Mutex<VecDeque<Arc<Task>>>,
    /// The length of the global queue when its lock was last released.
    global_fresh: AtomicUsize,
    // Includes unstarted tasks in flight between queues during a batch
    // steal or foreign handoff. Moving a batch never changes this count.
    unstarted: AtomicUsize,
    /// One place for each worker that may ever start, filled in order and
    /// read without a lock at every spawn and steal.
    workers: Box<[OnceLock<Arc<WorkerSlot>>]>,
    /// The filled places in `workers`. A new worker is counted before it can
    /// fall asleep, in the same global order as the sleep itself.
    started: AtomicUsize,
    /// Workers are added one at a time. A new thread and a shutdown both
    /// wait for this, so that neither can miss a half registered worker.
    adding_worker: Mutex<()>,
    /// Zero or one worker that was woken and has not found work yet. While
    /// there is one, a new task wakes nobody else. A searcher that finds
    /// work wakes the next one if more is left.
    searching: AtomicUsize,
    worker_threads: Mutex<Vec<JoinHandle<()>>>,
    pub(crate) poller: Arc<OsPoller>,
    pub(crate) blocking_pool: Arc<BlockingPool>,
    live_tasks: AtomicUsize,
    all_done_lock: Mutex<()>,
    all_done_cv: Condvar,
    shutdown: AtomicBool,
    monitor: Monitor,
    poller_thread: Mutex<Option<JoinHandle<()>>>,
    sysmon_thread: Mutex<Option<JoinHandle<()>>>,
}

impl RuntimeInner {
    fn new(mut config: RuntimeConfig) -> io::Result<Arc<Self>> {
        // The permit pool has a minimum of one permit. Its initial worker
        // must exist even when the host disables spare threads.
        config.worker_permits = config.worker_permits.max(1);
        let poller = Arc::new(OsPoller::new()?);
        let blocking_pool = Arc::new(BlockingPool::new(
            config.blocking_pool_threads,
            config.blocking_pool_queue,
        ));
        let permits = PermitPool::new(config.worker_permits);
        let most = config
            .worker_permits
            .saturating_add(config.max_spare_workers);
        let workers = (0..most).map(|_| OnceLock::new()).collect();
        Ok(Arc::new(Self {
            began: Instant::now(),
            config,
            permits,
            global_stealable: Mutex::new(VecDeque::new()),
            global_fresh: AtomicUsize::new(0),
            unstarted: AtomicUsize::new(0),
            workers,
            started: AtomicUsize::new(0),
            adding_worker: Mutex::new(()),
            searching: AtomicUsize::new(0),
            worker_threads: Mutex::new(Vec::new()),
            poller,
            blocking_pool,
            live_tasks: AtomicUsize::new(0),
            all_done_lock: Mutex::new(()),
            all_done_cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            monitor: Monitor::default(),
            poller_thread: Mutex::new(None),
            sysmon_thread: Mutex::new(None),
        }))
    }

    fn start_background_threads(self: &Arc<Self>) -> io::Result<()> {
        // Spawn initial OS worker threads (one per execution permit).
        for _ in 0..self.config.worker_permits {
            self.spawn_worker_thread()?;
        }

        // Spawn dedicated OS reactor thread (independent of any stuck worker!).
        let rt_poller = Arc::clone(self);
        let poller_thread_name = if cfg!(target_os = "linux") {
            "finch-io-uring-poller"
        } else {
            "finch-kqueue-poller"
        };
        let poller_handle = thread::Builder::new()
            .name(poller_thread_name.to_owned())
            .spawn(move || {
                let signals = crate::scope::signals::SignalWatch::attach(&rt_poller.poller);
                while !rt_poller.shutdown.load(Ordering::Acquire) {
                    let _ = rt_poller.poller.poll_once(signals.timeout());
                    crate::scope::signals::dispatch_pending();
                }
            })?;
        *self.poller_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(poller_handle);

        // Spawn `sysmon` background monitor thread.
        let rt_sysmon = Arc::clone(self);
        let sysmon_handle = thread::Builder::new()
            .name("finch-sysmon".to_owned())
            .spawn(move || {
                sysmon_loop(&rt_sysmon);
            })?;
        *self.sysmon_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(sysmon_handle);

        Ok(())
    }

    fn workers(&self) -> impl Iterator<Item = &Arc<WorkerSlot>> {
        let started = self.started.load(Ordering::SeqCst);
        self.workers.iter().take(started).filter_map(OnceLock::get)
    }

    fn worker(&self, index: usize) -> Option<&Arc<WorkerSlot>> {
        self.workers.get(index)?.get()
    }

    fn spawn_worker_thread(self: &Arc<Self>) -> io::Result<Option<usize>> {
        let _adding = self.adding_worker.lock().unwrap_or_else(|e| e.into_inner());
        let count = self.started.load(Ordering::SeqCst);
        if self.shutdown.load(Ordering::SeqCst) || count >= self.workers.len() {
            return Ok(None);
        }
        // Free permits and Idle states were sampled separately. A worker
        // can claim the last permit between those reads. While serializing
        // spawns, replace only workers still in a handed-off foreign call.
        let target = self.config.worker_permits;
        if count >= target {
            let handed_off = self
                .workers()
                .filter(|w| {
                    matches!(
                        w.control.lock().unwrap_or_else(|e| e.into_inner()).state,
                        WorkerState::HandedOff { .. }
                    )
                })
                .count();
            if count - handed_off >= target {
                return Ok(None);
            }
        }
        let native_call_stack = GuardedStack::allocate_native_call_stack()?;
        let idx = count;
        let slot = Arc::new(WorkerSlot::new(idx, Arc::downgrade(self)));
        // Do not advertise an idle worker if the OS refused the thread.
        // Keep registration and saving the join handle together, so a
        // concurrent shutdown sees both or prevents this spawn.
        let worker = Arc::clone(&slot);
        let rt = Arc::clone(self);
        // Waking work from a running task can start a spare worker.
        // Keep pthread startup off that task's small stack.
        let handle = super::native::on_worker(|| {
            thread::Builder::new()
                .name(format!("finch-worker-{idx}"))
                .spawn(move || worker_thread_main(rt, worker, native_call_stack))
        })?;
        self.worker_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handle);
        let _ = self.workers[idx].set(slot);
        self.started.store(count + 1, Ordering::SeqCst);
        Ok(Some(idx))
    }

    /// Returns a reusable `EnqueueCallback` that schedules a woken task back onto this runtime.
    pub(crate) fn enqueue_callback(self: &Arc<Self>) -> EnqueueCallback {
        let rt = Arc::clone(self);
        Arc::new(move |task: Arc<Task>| {
            rt.enqueue_task(task);
        })
    }

    /// Enqueues a `Runnable` task into its pinned worker's lane (if already started) or
    /// into a stealable lane / global queue (if unstarted), and wakes an appropriate worker.
    pub(crate) fn enqueue_task(self: &Arc<Self>, task: Arc<Task>) {
        if let Some(pinned_idx) = task.pinned_worker()
            && let Some(w) = self.worker(pinned_idx)
        {
            w.with_queues(|queues| queues.pinned.push_back(task));
            w.wake();
            return;
        }

        // A Rust host may spawn on a different runtime from a Finch worker.
        // Only use the local queue if that worker belongs to this runtime.
        let placement = ACTIVE_WORKER_TLS.with(move |cell| {
            let ptr = cell.get();
            if ptr.is_null() {
                return Err(task);
            }
            // SAFETY: The worker and runtime handles live for the entire
            // worker loop and never change while the TLS pointer is installed.
            // KANI: proof_worker_tls_null_and_field_access_safety
            let (runtime, worker) = unsafe { (&(*ptr).runtime, &(*ptr).worker) };
            if !Arc::ptr_eq(runtime, self) {
                return Err(task);
            }
            self.offer_stealable(Some(worker), task);
            Ok(worker.index)
        });

        match placement {
            Ok(caller_idx) => self.wake_idle_worker(Some(caller_idx)),
            Err(task) => {
                self.offer_stealable(None, task);
                self.wake_idle_worker(None);
            }
        }
    }

    /// Explicitly places an unstarted task on the specified worker when possible.
    pub(crate) fn enqueue_local_stealable(self: &Arc<Self>, worker_idx: usize, task: Arc<Task>) {
        let owner = self.worker(worker_idx);
        self.offer_stealable(owner.map(Arc::as_ref), task);
        self.wake_idle_worker(owner.map(|w| w.index));
    }

    fn offer_stealable(&self, owner: Option<&WorkerSlot>, task: Arc<Task>) {
        debug_assert!(task.pinned_worker().is_none());
        // Publish under the queue lock so a claim cannot debit the task first.
        let publish = |queue: &mut VecDeque<Arc<Task>>| {
            queue.push_back(task);
            self.unstarted.fetch_add(1, Ordering::SeqCst);
        };
        if let Some(worker) = owner {
            worker.with_queues(|queues| publish(&mut queues.stealable));
        } else {
            self.with_global(publish);
        }
    }

    fn with_global<R>(&self, f: impl FnOnce(&mut VecDeque<Arc<Task>>) -> R) -> R {
        let mut queue = self
            .global_stealable
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let result = f(&mut queue);
        self.global_fresh.store(queue.len(), Ordering::Relaxed);
        result
    }

    fn has_stealable(&self) -> bool {
        self.unstarted.load(Ordering::SeqCst) != 0
    }

    /// Unstarted work and a permit for another worker to run it.
    fn has_startable(&self) -> bool {
        self.has_stealable() && self.permits.available() > 0
    }

    /// Whether this worker should start a new task, or leave it to one that
    /// owns fewer and can take it now. The worker with the fewest always may.
    fn may_start_on(&self, worker: &WorkerSlot) -> bool {
        let own = worker.load.live();
        // Most parents with short children end here and look at nobody else.
        if may_start(own, 0) {
            return true;
        }
        let newest = self.newest_window();
        let own = worker.load.owned(newest);
        let permit_is_free = self.permits.available() > 0;
        // Read the tasks after the phase, so that they are at least as recent.
        // Two workers could otherwise each think that the other owns fewer.
        !self.workers().any(|other| {
            other.index != worker.index
                && other.load.can_take(permit_is_free)
                && leaves_to(own, other.load.owned(newest))
        })
    }

    /// The last window in which some worker ran a task. It stands still while
    /// all sleep, so that a decision cannot change behind their backs, and it
    /// needs no clock.
    fn newest_window(&self) -> u32 {
        self.workers().map(|w| w.load.window()).max().unwrap_or(0)
    }

    /// The sleeping worker that should start the next task. There is none if
    /// one that is awake should, because it looks before it sleeps.
    fn next_to_wake(&self, avoid: Option<usize>) -> Option<&Arc<WorkerSlot>> {
        let newest = self.newest_window();
        let asleep = || self.workers().filter(|w| w.is_asleep());
        let least = asleep().map(|w| w.load.owned(newest).weight).min()?;
        asleep()
            .filter(|w| may_start(w.load.owned(newest).weight, least))
            .min_by_key(|w| (w.load.live(), Some(w.index) == avoid))
            .filter(|w| self.may_start_on(w))
    }

    /// Give up the place as searcher. The caller must then look for
    /// startable work once more, because others relied on this worker.
    fn end_search(&self, worker: &WorkerSlot) {
        if worker.searches.load(Ordering::Relaxed) {
            worker.searches.store(false, Ordering::Relaxed);
            self.searching.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// The worker found something to run. Let the next one look for more.
    fn pass_on_search(self: &Arc<Self>, worker: &WorkerSlot) {
        self.end_search(worker);
        if self.has_startable() {
            self.wake_idle_worker(Some(worker.index));
        }
    }

    /// Call after publishing a task or a permit. Wakes the worker that
    /// should start the next task, and `avoid` only if no other has as few. Every
    /// check below is sequentially consistent with those of a worker that falls asleep.
    fn wake_idle_worker(self: &Arc<Self>, avoid: Option<usize>) {
        loop {
            // Whoever searches looks again before it gives up. So there is no
            // need to find out who else could.
            if self.searching.load(Ordering::SeqCst) != 0 && self.workers().any(|w| w.is_asleep()) {
                return;
            }
            let Some(next) = self.next_to_wake(avoid) else {
                break;
            };
            let place = self
                .searching
                .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst);
            if place.is_err() {
                return;
            }
            if next.wake_for(true) {
                return;
            }
            // Someone may have counted on this search and then found that
            // the place was taken. Look again after giving it back.
            self.searching.fetch_sub(1, Ordering::SeqCst);
            if !self.has_startable() {
                return;
            }
        }
        // A worker between tasks or already waking up can take work. Only
        // spawn a spare if a foreign call left a permit with no such worker.
        if self.permits.available() > 0
            && (self.permits.handoffs() > 0 || self.workers().count() < self.config.worker_permits)
            && !self.workers().any(|w| {
                matches!(
                    w.control.lock().unwrap_or_else(|e| e.into_inner()).state,
                    WorkerState::Idle
                )
            })
        {
            let _ = self.spawn_worker_thread();
        }
    }

    /// A handoff can leave multiple permits available at the same time.
    fn wake_or_spawn_for_handoff(self: &Arc<Self>) {
        if self.workers().any(|w| w.wake()) {
            return;
        }
        let waking = self
            .workers()
            .filter(|w| {
                matches!(
                    w.control.lock().unwrap_or_else(|e| e.into_inner()).state,
                    WorkerState::Idle
                )
            })
            .count();
        if self.permits.available() > waking {
            let _ = self.spawn_worker_thread();
        }
    }

    fn next_task_for_worker(&self, worker: &WorkerSlot, tick: usize) -> Option<Arc<Task>> {
        let may_start = || self.may_start_on(worker);
        // Periodically give global work priority over both local lanes.
        let dispatch = if tick.is_multiple_of(GLOBAL_POLL_CADENCE)
            && self.global_fresh.load(Ordering::Relaxed) != 0
            && may_start()
            && let Some(task) = self.pop_global_batch(worker)
        {
            task
        } else {
            let local = worker
                .with_queues(|queues| queues.pop_local(tick, |task| task.near || may_start()));
            if local.is_none() && !(self.has_stealable() && may_start()) {
                return None;
            }
            local
                .or_else(|| self.pop_global_batch(worker))
                .or_else(|| self.steal_from_peer(worker, tick))?
        };
        Some(dispatch.into_task(&self.unstarted))
    }

    fn pop_global_batch(&self, worker: &WorkerSlot) -> Option<Dispatch<Arc<Task>>> {
        if self.global_fresh.load(Ordering::Relaxed) == 0 {
            return None;
        }
        self.with_global(|global| {
            let first = global.pop_front()?;
            let extra_count = (global.len() / 2).min(STEAL_BATCH_LIMIT.saturating_sub(1));
            if extra_count > 0 {
                worker.with_queues(|local| local.stealable.extend(global.drain(..extra_count)));
            }
            Some(Dispatch::Fresh(first))
        })
    }

    fn steal_from_peer(&self, thief: &WorkerSlot, seed: usize) -> Option<Dispatch<Arc<Task>>> {
        let n = self.workers().count();
        if n <= 1 {
            return None;
        }
        for victim_idx in peer_order(thief.index, seed, n) {
            let Some(victim) = self.worker(victim_idx) else {
                continue;
            };
            if victim.fresh.load(Ordering::Relaxed) == 0 {
                continue;
            }
            let Some((first, rest)) = victim.with_queues(LocalQueues::steal_batch) else {
                continue;
            };
            if !rest.is_empty() {
                thief.with_queues(|queues| queues.accept_stolen(rest));
            }
            return Some(first);
        }
        None
    }

    pub(crate) fn spawn_task<F>(self: &Arc<Self>, f: F) -> io::Result<TaskHandle>
    where
        F: FnOnce() + Send + 'static,
    {
        self.spawn_task_with_id(TaskId::next(), f, |_| {}, Seat::Even)
    }

    /// Allocates a new green thread with `id`, invokes `before_enqueue(&task)` while
    /// the task is not yet runnable, and enqueues it onto the scheduler. A task
    /// placed away goes to the global queue, after the tasks of this worker.
    pub(crate) fn spawn_task_with_id<F, R>(
        self: &Arc<Self>,
        id: TaskId,
        f: F,
        before_enqueue: R,
        seat: Seat,
    ) -> io::Result<TaskHandle>
    where
        F: FnOnce() + Send + 'static,
        R: FnOnce(&Arc<Task>),
    {
        let near = seat == Seat::Near;
        let task = Task::unstarted(id, Box::new(f), finch_task_entry_trampoline, near);
        before_enqueue(&task);
        self.live_tasks.fetch_add(1, Ordering::AcqRel);
        let handle = TaskHandle::new(Arc::clone(&task));
        if seat == Seat::Away {
            self.offer_stealable(None, task);
            self.wake_idle_worker(current_worker_index());
        } else {
            self.enqueue_task(task);
        }
        Ok(handle)
    }

    pub(crate) fn spawn_task_on_worker_stealable<F>(
        self: &Arc<Self>,
        worker_idx: usize,
        f: F,
    ) -> io::Result<TaskHandle>
    where
        F: FnOnce() + Send + 'static,
    {
        let task = Task::unstarted(
            TaskId::next(),
            Box::new(f),
            finch_task_entry_trampoline,
            false,
        );
        self.live_tasks.fetch_add(1, Ordering::AcqRel);
        let handle = TaskHandle::new(Arc::clone(&task));
        self.enqueue_local_stealable(worker_idx, task);
        Ok(handle)
    }

    pub(crate) fn cancel_task(self: &Arc<Self>, task: &Arc<Task>, scope_id: u64) {
        let decision = task.request_cancel(scope_id);
        if decision == WakeDecision::EnqueueOnce {
            self.enqueue_task(Arc::clone(task));
        }
    }

    pub(crate) fn dump(&self) -> RuntimeDump {
        let permits = self.permits.stats();
        let global_stealable_len = self
            .global_stealable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let mut workers_dump = Vec::new();
        for w in self.workers() {
            let (stealable_len, pinned_len) =
                w.with_queues(|q| (q.stealable.len(), q.pinned.len()));
            let ctrl = w.control.lock().unwrap_or_else(|e| e.into_inner());
            workers_dump.push(WorkerDump {
                worker_index: w.index,
                state: ctrl.state,
                stealable_len,
                pinned_len,
                handoff_count: ctrl.handoff_count,
                total_foreign_time: ctrl.total_foreign_time,
            });
        }
        RuntimeDump {
            permits,
            global_stealable_len,
            live_tasks: self.live_tasks.load(Ordering::Acquire),
            workers: workers_dump,
        }
    }

    fn mark_task_finished(&self) {
        let prev = self.live_tasks.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            let _guard = self.all_done_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.all_done_cv.notify_all();
        }
    }

    fn wait_all_tasks_idle(&self) {
        let mut guard = self.all_done_lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.live_tasks.load(Ordering::Acquire) > 0 {
            guard = self
                .all_done_cv
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn shutdown(&self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        self.poller.wake();
        self.monitor.wake_for_shutdown();
        self.permits.notify_all_waiters();
        drop(self.adding_worker.lock());
        for w in self.workers() {
            w.wake();
        }
        if let Some(h) = self
            .sysmon_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = h.join();
        }
        if let Some(h) = self
            .poller_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = h.join();
        }
        let handles: Vec<_> = {
            let mut wt = self
                .worker_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *wt)
        };
        for h in handles {
            let _ = h.join();
        }
        self.blocking_pool.shutdown();
        crate::sched_bridge::release_idle_storage();
        crate::sync::actor::waits::release_idle_storage();
    }
}

/// Public handle to a running Finch M:N green-thread runtime.
pub struct Runtime {
    inner: Arc<RuntimeInner>,
}

impl Runtime {
    /// Boots a new M:N runtime with the given configuration.
    pub fn with_config(config: RuntimeConfig) -> io::Result<Self> {
        crate::sched_bridge::install_green_thread_hooks();
        // On partial startup failure Runtime::drop stops any threads
        // already running before returning the error to the host.
        let runtime = Self {
            inner: RuntimeInner::new(config)?,
        };
        runtime.inner.start_background_threads()?;
        install_default_runtime(&runtime.inner);
        Ok(runtime)
    }

    /// Boots a new M:N runtime with default configuration.
    pub fn new() -> io::Result<Self> {
        Self::with_config(RuntimeConfig::default())
    }

    /// Spawns a new stealable green thread onto the runtime.
    pub fn spawn<F>(&self, f: F) -> io::Result<TaskHandle>
    where
        F: FnOnce() + Send + 'static,
    {
        self.inner.spawn_task(f)
    }

    /// Spawns a stealable green thread directly onto a specific worker's local stealable lane.
    pub fn spawn_on_worker_stealable<F>(&self, worker_idx: usize, f: F) -> io::Result<TaskHandle>
    where
        F: FnOnce() + Send + 'static,
    {
        self.inner.spawn_task_on_worker_stealable(worker_idx, f)
    }

    /// Requests sticky cancellation on `handle` (`scope_id == 0` for untargeted cancellation).
    pub fn cancel(&self, handle: &TaskHandle, scope_id: u64) {
        self.inner.cancel_task(handle.task(), scope_id);
    }

    /// Blocks the calling OS thread until all currently live green threads finish.
    pub fn wait_idle(&self) {
        self.inner.wait_all_tasks_idle();
    }

    /// Returns a snapshot of execution permit conservation and handoff counters.
    pub fn permit_stats(&self) -> PermitStats {
        self.inner.permits.stats()
    }

    /// Returns a diagnostic snapshot of workers, queues, permits, and foreign-call states.
    pub fn dump(&self) -> RuntimeDump {
        self.inner.dump()
    }

    /// Returns a shared handle to this runtime's OS reactor (`KqueuePoller` / `IoUringPoller`).
    pub fn poller(&self) -> Arc<OsPoller> {
        Arc::clone(&self.inner.poller)
    }

    /// Returns a shared handle to this runtime's bounded `BlockingPool`.
    pub fn blocking_pool(&self) -> Arc<BlockingPool> {
        Arc::clone(&self.inner.blocking_pool)
    }

    /// Returns the total number of spawned OS workers (initial + spare).
    pub fn worker_count(&self) -> usize {
        self.inner.started.load(Ordering::SeqCst)
    }

    /// Cleanly shuts down background threads, workers, and the blocking pool.
    pub fn shutdown(self) {
        self.inner.shutdown();
    }

    /// Cleanly shuts down all threads and returns final execution permit statistics
    /// (guaranteeing `available_permits == total_permits` and `in_use_permits == 0`).
    pub fn shutdown_with_stats(self) -> PermitStats {
        self.inner.shutdown();
        self.inner.permits.stats()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.inner.shutdown();
    }
}

/// Rust `extern "C"` task entry invoked by `_finch_task_trampoline` on the task's guarded stack.
///
/// # Safety
/// - `arg` must be the valid `*const Task` pointer installed by `Task::new`.
/// - Must run inside a Finch worker thread with valid `ACTIVE_WORKER_TLS`.
/// - Never returns or unwinds across the context switch.
// KANI: proof_worker_context_switch_and_stack_reclaim_state
unsafe extern "C" fn finch_task_entry_trampoline(arg: *mut c_void) -> ! {
    #[cfg(finch_sanitize = "address")]
    super::asan::enter_task();
    let task_ptr = arg.cast::<Task>();
    // SAFETY: `task_ptr` is kept alive by the worker's `Arc<Task>` on the scheduler stack
    // until after this trampoline switches back to the scheduler.
    // KANI: proof_worker_context_switch_and_stack_reclaim_state
    let task: &Task = unsafe { &*task_ptr };
    super::segments::start(&task.floor, task.root_bounds());

    // SAFETY: This is the task's first and only launch; take the entry closure once.
    // KANI: proof_task_take_once_slot_and_context_ptr
    let entry_opt = unsafe { task.take_entry() };

    let terminal = match entry_opt {
        Some(entry) => {
            // Never allow Rust unwinding to cross a context switch (`guide/src/green-threads.md`).
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(entry)) {
                Ok(()) => TaskTerminal::Completed,
                Err(payload) => {
                    let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                        (*s).to_owned()
                    } else if let Some(s) = payload.downcast_ref::<String>() {
                        s.clone()
                    } else {
                        "green thread panicked".to_owned()
                    };
                    TaskTerminal::Panicked(msg)
                }
            }
        }
        None => TaskTerminal::Completed,
    };

    crate::scope::context::clear(task);
    // An ordinary Finch safe point. Reclaim unreachable actors even when
    // the program never explicitly requests a cycle-collection pass.
    crate::arc::actors::collect_sometimes();
    crate::arc::cycles::finish_task();
    crate::batteries_sys::dispose::flush(true);
    task.publish_terminal(terminal);

    // Switch back to the worker's scheduler stack for final state transition & stack reclamation.
    switch_to_scheduler(TaskExitAction::Complete);
    // Scheduler never resumes a completed task; abort if control ever returns here.
    std::process::abort();
}

/// Switches the currently executing green thread back onto its worker's scheduler stack.
///
/// Must NOT be called while holding any scheduler or resource mutex.
// The terminal ASan handoff destroys this continuation's fake stack.
// Keep the Saved return slot and the remaining switch on the physical stack.
#[cfg_attr(finch_sanitize = "address", sanitize(address = "off"))]
fn switch_to_scheduler(action: TaskExitAction) {
    // The worker reuses its native stack for the very next task. Never
    // save a context there or let a borrowed TLS lease migrate with a task.
    if NATIVE_STACK_BUSY.get() {
        eprintln!("Finch runtime error: cannot suspend on a worker's native stack");
        std::process::abort();
    }
    let (task_ctx, sched_ctx) = ACTIVE_WORKER_TLS.with(|cell| {
        let tls_ptr = cell.get();
        assert!(
            !tls_ptr.is_null(),
            "switch_to_scheduler called outside a Finch worker thread"
        );
        // SAFETY: `tls_ptr` belongs exclusively to this worker OS thread.
        // KANI: proof_worker_context_switch_and_stack_reclaim_state
        unsafe {
            let tls = &mut *tls_ptr;
            assert!(
                !tls.current_task.is_null(),
                "switch_to_scheduler called with no active task"
            );
            tls.exit_action = Some(action);
            (
                (*tls.current_task).context_ptr(),
                &tls.sched_ctx as *const CpuContext,
            )
        }
    });

    // Carry the current segment through this task's suspended frame. The
    // worker may run many other tasks before this invocation resumes.
    let active = super::segments::suspend();
    #[cfg(finch_sanitize = "address")]
    let saved = super::asan::to_worker(action == TaskExitAction::Complete);
    // SAFETY: `task_ctx` is owned exclusively by this worker (`executing_workers == 1`),
    // `sched_ctx` is the worker's live scheduler context, and no locks are held across switch.
    // KANI: proof_asm_context_switch_roundtrip_and_aapcs64_preservation
    unsafe { context_switch(task_ctx, sched_ctx) };
    #[cfg(finch_sanitize = "address")]
    saved.resume();
    super::segments::resume(active);
}

/// Cooperatively yields the currently executing green thread back to its worker's run queue.
pub fn yield_current_task() {
    let on_green = ACTIVE_WORKER_TLS.with(|c| {
        let p = c.get();
        // SAFETY: `p` is either null or points to this worker thread's live `WorkerTls`.
        // KANI: proof_worker_tls_null_and_field_access_safety
        unsafe { !read_tls_current_task_ptr(p).is_null() }
    });
    if on_green {
        switch_to_scheduler(TaskExitAction::Yield);
    } else {
        thread::yield_now();
    }
}

/// Parks the currently executing green thread for `wait_gen` (already published via
/// `task.park.prepare_wait()`) and retires the wait upon resumption.
pub fn park_current_task(wait_gen: u64) -> WaitOutcome {
    let Some(task) = current_task() else {
        return WaitOutcome {
            reasons: WakeReasons::EMPTY,
            committed_grant: None,
            cancel_requested: false,
            targeted_cancel_scope: 0,
        };
    };
    switch_to_scheduler(TaskExitAction::Park { wait_gen });
    task.park.retire_after_resume(wait_gen)
}

/// Spawns a new green thread on the currently active runtime (for nested task spawns from
/// inside green threads).
pub fn spawn_current<F>(f: F) -> io::Result<TaskHandle>
where
    F: FnOnce() + Send + 'static,
{
    let rt = active_runtime_inner()
        .ok_or_else(|| io::Error::other("no active Finch runtime available for spawn"))?;
    rt.spawn_task(f)
}

/// Parks the current green thread for `duration` using a reactor timer,
/// returning `true` if completed normally or `false` if interrupted by cancellation.
pub fn sleep_current_task(duration: Duration) -> bool {
    // The `==` or `hash` of a key cannot be interrupted, because its caller
    // expects an answer. The mask holds back a deadline like a cancellation.
    let limit = crate::io::deadline::task_limit();
    let duration = match limit.map(|end| end.saturating_duration_since(Instant::now())) {
        Some(remaining) if remaining.is_zero() => return false,
        Some(remaining) => duration.min(remaining),
        None => duration,
    };
    if duration.is_zero() {
        yield_current_task();
        return !current_task_cancelled();
    }

    let Some(task) = current_task() else {
        thread::sleep(duration);
        return true;
    };
    let Some(rt) = active_runtime_inner() else {
        thread::sleep(duration);
        return !task.park.is_cancel_active();
    };

    if task.park.is_cancel_active() {
        return false;
    }

    let wait_gen = task.park.prepare_wait();
    let timer_res =
        rt.poller
            .schedule_timer(duration, Arc::clone(&task), wait_gen, rt.enqueue_callback());
    let Ok(timer_token) = timer_res else {
        let _ = task.park.abort_wait_before_switch(wait_gen);
        return false;
    };

    // Recheck cancellation after publishing timer interest (`guide/src/green-threads.md`).
    if task.park.is_cancel_active() {
        rt.poller.cancel_timer(timer_token);
        let _ = task.park.abort_wait_before_switch(wait_gen);
        return false;
    }

    let outcome = park_current_task(wait_gen);
    rt.poller.cancel_timer(timer_token);
    !outcome.cancel_requested
        && outcome.reasons.contains(WakeReasons::TIMED_OUT)
        && !crate::scope::deadline::expired_at(limit)
}

/// RAII guard bracketing a blocking C/OS call with `enter_worker_foreign()` /
/// `exit_worker_foreign()` so `sysmon` can transition the worker from
/// `InForeign(g)` to `HandedOff(g)` and release its execution permit while the
/// OS thread is blocked.
///
/// Acts as a no-op when called outside a Finch worker OS thread (or when the
/// worker is not currently in `WorkerState::Running`). Callers must not hold
/// any scheduler lock across `enter()` or `drop()`.
pub(crate) struct WorkerForeignGuard {
    entry: Option<(Arc<WorkerSlot>, u64)>,
}

impl WorkerForeignGuard {
    /// Enters the current worker's `InForeign(g)` boundary if executing on a Finch worker thread.
    pub(crate) fn enter() -> Self {
        Self {
            entry: enter_worker_foreign(),
        }
    }
}

impl Drop for WorkerForeignGuard {
    fn drop(&mut self) {
        if let Some((worker, foreign_gen)) = self.entry.take() {
            exit_worker_foreign(&worker, foreign_gen);
        }
    }
}

/// Enters the direct foreign-call boundary on the current worker (`Running -> InForeign(g)`),
/// returning `(worker_slot, foreign_gen)` if running on a Finch worker thread.
pub(crate) fn enter_worker_foreign() -> Option<(Arc<WorkerSlot>, u64)> {
    ACTIVE_WORKER_TLS.with(|cell| {
        let ptr = cell.get();
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` points to this worker thread's live `WorkerTls`.
        // KANI: proof_worker_tls_null_and_field_access_safety
        let worker = unsafe { Arc::clone(&(*ptr).worker) };
        let mut ctrl = worker.control.lock().unwrap_or_else(|e| e.into_inner());
        let task_id = match ctrl.state {
            WorkerState::Running { task_id, .. } => task_id,
            _ => return None,
        };
        ctrl.foreign_gen = ctrl.foreign_gen.wrapping_add(1).max(1);
        let gen_id = ctrl.foreign_gen;
        ctrl.state = WorkerState::InForeign {
            foreign_gen: gen_id,
            task_id,
            entered_at: Instant::now(),
        };
        drop(ctrl);
        Some((worker, gen_id))
    })
}

/// Exits the direct foreign-call boundary (`InForeign(g) -> Running` or
/// `HandedOff(g) -> WaitingForPermit -> Running` acquiring a permit fairly).
pub(crate) fn exit_worker_foreign(worker: &Arc<WorkerSlot>, expected_gen: u64) {
    let Some(rt) = active_runtime_inner() else {
        return;
    };
    let need_permit = {
        let mut ctrl = worker.control.lock().unwrap_or_else(|e| e.into_inner());
        let task_epoch = ctrl.current_task.as_ref().map_or(0, |t| t.dispatch_epoch());
        match ctrl.state {
            WorkerState::InForeign {
                foreign_gen,
                task_id,
                entered_at,
            } if foreign_gen == expected_gen => {
                ctrl.total_foreign_time += entered_at.elapsed();
                ctrl.state = WorkerState::Running {
                    task_id,
                    task_epoch,
                    started_at: Instant::now(),
                };
                None
            }
            WorkerState::HandedOff {
                foreign_gen,
                task_id,
            } if foreign_gen == expected_gen => {
                ctrl.state = WorkerState::WaitingForPermit {
                    foreign_gen,
                    task_id,
                };
                Some((task_id, task_epoch))
            }
            _ => return,
        }
    };

    if let Some((task_id, task_epoch)) = need_permit {
        // `sysmon` already released our previous permit when transitioning `InForeign -> HandedOff`.
        ACTIVE_WORKER_TLS.with(|cell| {
            let ptr = cell.get();
            // SAFETY: `ptr` is null or points to this worker thread's exclusively owned `WorkerTls`.
            // KANI: proof_worker_tls_null_and_field_access_safety
            let _ = unsafe { set_tls_holds_permit(ptr, false) };
        });

        let acquired = rt.permits.acquire_fair(&rt.shutdown);
        ACTIVE_WORKER_TLS.with(|cell| {
            let ptr = cell.get();
            // SAFETY: `ptr` is null or points to this worker thread's exclusively owned `WorkerTls`.
            // KANI: proof_worker_tls_null_and_field_access_safety
            let _ = unsafe { set_tls_holds_permit(ptr, acquired) };
        });

        let mut ctrl = worker.control.lock().unwrap_or_else(|e| e.into_inner());
        ctrl.state = WorkerState::Running {
            task_id,
            task_epoch,
            started_at: Instant::now(),
        };
        drop(ctrl);
        rt.monitor.worker_started();
    }
}

/// A nested call already on the native stack must continue from the current
/// stack pointer. Switching back to the top would overwrite its caller.
pub(crate) fn with_worker_native_stack<R>(f: impl FnOnce(Option<&GuardedStack>) -> R) -> R {
    ACTIVE_WORKER_TLS.with(|cell| {
        let ptr = cell.get();
        if ptr.is_null() {
            return f(None);
        }
        NATIVE_STACK_BUSY.with(|busy| {
            let Some(_lease) = super::native::claim(busy) else {
                return f(None);
            };
            // SAFETY: `ptr` points to this worker thread's live `WorkerTls` and `native_call_stack`
            // is exclusively owned by this OS worker thread for the lifetime of the lease.
            // KANI: proof_worker_tls_null_and_field_access_safety
            let stack_ref = unsafe { &(*ptr).native_call_stack };
            super::segments::without_floor(|| f(Some(stack_ref)))
        })
    })
}

/// A task that never starts never needs a stack. The first worker to run it
/// takes one of its own empty roots or maps a new one.
fn root_stack(spare: &mut SparePool<GuardedStack>) -> GuardedStack {
    spare
        .take()
        .map_or_else(GuardedStack::allocate_default, Ok)
        .unwrap_or_else(|error| {
            eprintln!("finch runtime fatal: failed to create a green-thread stack: {error}");
            std::process::abort()
        })
}

fn worker_thread_main(
    runtime: Arc<RuntimeInner>,
    worker: Arc<WorkerSlot>,
    native_call_stack: GuardedStack,
) {
    #[cfg(not(any(miri, kani)))]
    let _trap_stack = super::traps::AltStack::new();
    let mut tls = Box::new(WorkerTls {
        runtime: Arc::clone(&runtime),
        worker: Arc::clone(&worker),
        sched_ctx: CpuContext::default(),
        native_call_stack,
        current_task: std::ptr::null(),
        exit_action: None,
        holds_permit: false,
    });
    let tls_ptr: *mut WorkerTls = &mut *tls;
    ACTIVE_WORKER_TLS.with(|cell| cell.set(tls_ptr));

    drop(runtime.adding_worker.lock());
    let mut dispatch_tick: usize = 0;
    let mut windows = Windows::new(runtime.began);
    // A task stays on the worker that starts it, so its root comes back here.
    let mut spare_roots = SparePool::new();

    while !runtime.shutdown.load(Ordering::Acquire) {
        // Acquire an execution permit before claiming work.
        let mut owed_dispatch = worker.has_pinned();
        let acquired = if owed_dispatch {
            // The wait for a permit can be long. Leave the search to others.
            if worker.searches.load(Ordering::Relaxed) {
                runtime.pass_on_search(&worker);
            }
            runtime.permits.acquire_fair(&runtime.shutdown)
        } else {
            runtime.permits.try_acquire()
        };

        if !acquired {
            // Wait until woken by new work, permit release, or shutdown.
            worker.wait_if_idle(&runtime);
            continue;
        }

        // We hold 1 execution permit! Run tasks until queue is empty, shutdown, or a
        // returning pinned worker is waiting fairly for a permit.
        tls.holds_permit = true;
        worker.load.enter(Phase::Looking);
        let mut released_to_waiter = false;
        while !runtime.shutdown.load(Ordering::Acquire) {
            // A fair grant buys at least one dispatch. Returning immediately
            // to the queue can pass the same permit among pinned workers
            // indefinitely without resuming any of their tasks.
            if !owed_dispatch && runtime.permits.has_waiters() {
                if tls.holds_permit {
                    worker.load.enter(Phase::Resting);
                    runtime.permits.release();
                    tls.holds_permit = false;
                }
                released_to_waiter = true;
                break;
            }

            dispatch_tick = dispatch_tick.wrapping_add(1);
            let Some(task) = runtime.next_task_for_worker(&worker, dispatch_tick) else {
                break;
            };

            // Claim exclusive execution (`Runnable -> Running`).
            if task.park.claim_runnable().is_err() {
                continue;
            }
            owed_dispatch = false;
            let pinned_idx = task.pin_to_worker(worker.index);
            debug_assert_eq!(
                pinned_idx, worker.index,
                "invariant violation: worker {} executed task pinned to worker {}",
                worker.index, pinned_idx
            );
            let epoch = task.begin_execution();
            let started_at = Instant::now();
            let window = windows.at(started_at);
            if epoch == 1 {
                worker.load.task_starts(&task.runs, window);
            } else {
                worker.load.task_resumes(&task.runs, window);
            }
            worker.load.enter(Phase::Running);
            // SAFETY: claim_runnable and begin_execution above make this
            // worker the only one that can touch the suspended task.
            // KANI: proof_task_take_once_slot_and_context_ptr
            unsafe { task.prepare_stack(|| root_stack(&mut spare_roots)) };

            {
                let mut ctrl = worker.control.lock().unwrap_or_else(|e| e.into_inner());
                ctrl.current_task = Some(Arc::clone(&task));
                ctrl.state = WorkerState::Running {
                    task_id: task.id,
                    task_epoch: epoch,
                    started_at,
                };
            }

            runtime.monitor.worker_started();
            // A pinned continuation can take a worker that woke for other
            // work. Pass on that wake before entering possibly blocking code.
            runtime.pass_on_search(&worker);
            tls.current_task = Arc::as_ptr(&task);
            tls.exit_action = None;

            #[cfg(finch_sanitize = "address")]
            let saved = super::asan::to_task(&task);
            // SAFETY: `tls.sched_ctx` is exclusively owned by this worker OS thread,
            // `task` is exclusively claimed (`executing_workers == 1`), and zero locks
            // are held across `context_switch`.
            // KANI: proof_worker_context_switch_and_stack_reclaim_state
            unsafe {
                context_switch(&mut tls.sched_ctx, task.context_ptr());
            }
            #[cfg(finch_sanitize = "address")]
            saved.back_on_worker(&task);

            // Back on the OS worker's scheduler stack!
            tls.current_task = std::ptr::null();
            let action = tls.exit_action.take().unwrap_or(TaskExitAction::Yield);

            {
                let mut ctrl = worker.control.lock().unwrap_or_else(|e| e.into_inner());
                ctrl.current_task = None;
                ctrl.state = WorkerState::Idle;
            }
            task.end_execution();

            match action {
                TaskExitAction::Yield => {
                    task.clear_yield_request();
                    task.park.commit_yield_after_switch();
                    worker.with_queues(|queues| queues.pinned.push_back(task));
                }
                TaskExitAction::Park { wait_gen } => {
                    match task.park.commit_park_after_switch(wait_gen) {
                        ParkCommit::EnqueueNow => {
                            worker.with_queues(|queues| queues.pinned.push_back(task));
                        }
                        ParkCommit::Parked => {
                            // Task stays off all run queues until woken by poller/waker.
                        }
                    }
                }
                TaskExitAction::Complete => {
                    task.park.mark_completed();
                    crate::sched_bridge::unregister_green_task(task.id);
                    // SAFETY: Task is permanently `Completed` and we are executing on the
                    // worker's scheduler stack; reclaiming its guarded stack is sound.
                    // KANI: proof_worker_context_switch_and_stack_reclaim_state
                    if let Some(stack) = unsafe { task.take_completed_stack() } {
                        #[cfg(finch_sanitize = "address")]
                        super::asan::retire_root(&stack);
                        drop(spare_roots.put(stack));
                    }
                    worker.load.task_ended(&task.runs);
                    drop(task);
                    runtime.mark_task_finished();
                }
            }
            worker.load.enter(Phase::Looking);
        }

        if !released_to_waiter {
            worker.load.enter(Phase::Resting);
            if tls.holds_permit {
                tls.holds_permit = false;
                let transferred = runtime.permits.release();
                if !transferred && runtime.has_stealable() {
                    runtime.wake_idle_worker(Some(worker.index));
                }
            }
            // Sleep if there is genuinely no work visible right now.
            worker.wait_if_idle(&runtime);
        }
    }

    worker
        .control
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .state = WorkerState::Shutdown;
    ACTIVE_WORKER_TLS.with(|cell| cell.set(std::ptr::null_mut()));
}

fn sysmon_loop(runtime: &Arc<RuntimeInner>) {
    let tick = runtime.config.sysmon_tick;
    let fairness_quantum = runtime.config.fairness_quantum;
    let handoff_threshold = runtime.config.foreign_handoff_threshold;

    while !runtime.shutdown.load(Ordering::Acquire) {
        runtime.monitor.begin_scan();
        let mut active = false;
        for worker in runtime.workers() {
            enum MonitorAction {
                None,
                RequestYield { task: Arc<Task>, epoch: u64 },
                HandedOff,
            }

            let action = {
                let mut ctrl = worker.control.lock().unwrap_or_else(|e| e.into_inner());
                active |= matches!(
                    ctrl.state,
                    WorkerState::Running { .. } | WorkerState::InForeign { .. }
                );
                match ctrl.state {
                    WorkerState::Running {
                        task_epoch,
                        started_at,
                        ..
                    } if started_at.elapsed() >= fairness_quantum => {
                        if let Some(task) = ctrl.current_task.clone() {
                            MonitorAction::RequestYield {
                                task,
                                epoch: task_epoch,
                            }
                        } else {
                            MonitorAction::None
                        }
                    }
                    WorkerState::InForeign {
                        foreign_gen,
                        task_id,
                        entered_at,
                    } if entered_at.elapsed() >= handoff_threshold => {
                        // Atomically transition InForeign(g) -> HandedOff(g)!
                        ctrl.state = WorkerState::HandedOff {
                            foreign_gen,
                            task_id,
                        };
                        ctrl.handoff_count += 1;
                        MonitorAction::HandedOff
                    }
                    _ => MonitorAction::None,
                }
            };

            match action {
                MonitorAction::None => {}
                MonitorAction::RequestYield { task, epoch } => {
                    task.request_yield_for_epoch(epoch);
                }
                MonitorAction::HandedOff => {
                    // Drain eligible unstarted tasks from the stuck worker's stealable lane
                    // into the global ready queue; pinned continuations remain explicitly tracked.
                    let rescued: Vec<Arc<Task>> =
                        worker.with_queues(|queues| queues.stealable.drain(..).collect());
                    if !rescued.is_empty() {
                        runtime.with_global(|queue| queue.extend(rescued));
                    }

                    // Transfer the worker's execution permit once and wake/spawn a spare worker.
                    let transferred = runtime.permits.release_from_handoff();
                    if !transferred {
                        runtime.wake_or_spawn_for_handoff();
                    }
                    // Ensure timers and `kqueue` sockets stay active independently of the stuck worker.
                    runtime.poller.wake();
                }
            }
        }
        runtime.monitor.wait(active, tick, &runtime.shutdown);
    }
}

// ---------------------------------------------------------------------------
// C ABI Exports matching `finch_abi::symbols`
// ---------------------------------------------------------------------------

/// Boots the Finch M:N runtime, validates `--finch-par-map-default=N` startup flags
/// before entering `entry`, runs `entry` as the root green thread, and returns its exit code.
///
/// # Safety
/// - `argc` / `argv` must satisfy `parse_c_argv` preconditions.
/// - `entry`, if `Some`, must be a valid `extern "C" fn() -> i32` function pointer that
///   does not unwind across the C ABI boundary.
// SAFETY: The shared ABI registry reserves this symbol for this entry point.
// KANI: proof_worker_c_abi_entry_and_poll_guards
#[unsafe(export_name = finch_abi::runtime_abi!(entry))]
pub unsafe extern "C" fn rt_runtime_main(
    argc: i32,
    argv: *const *const libc::c_char,
    entry: Option<unsafe extern "C" fn() -> i32>,
) -> i32 {
    // SAFETY: Caller guarantees valid C `argc`/`argv` for program startup.
    // KANI: proof_cli_flags_parse_c_argv_null_and_bounds
    let flags = match unsafe { parse_c_argv(argc, argv) } {
        Ok(flags) => flags,
        Err(err) => {
            eprintln!("finch runtime error: {err}");
            return 2;
        }
    };
    set_par_map_default(flags.par_map_default);

    let Some(entry_fn) = entry else {
        return 0;
    };

    // Before any thread starts, and before anything reads the limit.
    #[cfg(not(any(miri, kani)))]
    super::open_files::raise_limit();

    #[cfg(not(any(miri, kani)))]
    let _streams = match crate::core_io::reserve_standard_streams() {
        Ok(streams) => streams,
        Err(_) => return 1,
    };

    #[cfg(not(any(miri, kani)))]
    let _trap_guard = super::traps::install();

    // Install before starting any tasks and restore after shutting down.
    #[cfg(not(any(miri, kani)))]
    let _pipe_guard = match crate::scope::signals::ignore_broken_pipe() {
        Ok(guard) => guard,
        Err(errno) => {
            eprintln!(
                "finch runtime could not configure SIGPIPE: {}",
                std::io::Error::from_raw_os_error(errno)
            );
            return 1;
        }
    };

    let rt = match Runtime::new() {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("finch runtime bootstrap failed: {err}");
            return 1;
        }
    };

    let exit_code = Arc::new(std::sync::atomic::AtomicI32::new(0));
    let exit_code_clone = Arc::clone(&exit_code);
    let handle = match rt.spawn(move || {
        // SAFETY: Caller guarantees `entry_fn` is a valid C-ABI Finch entry point.
        // KANI: proof_worker_c_abi_entry_and_poll_guards
        let code = unsafe { entry_fn() };
        exit_code_clone.store(code, Ordering::Release);
    }) {
        Ok(h) => h,
        Err(err) => {
            eprintln!("finch runtime failed to spawn root task: {err}");
            rt.shutdown();
            return 1;
        }
    };

    let terminal = handle.join_blocking();
    rt.wait_idle();
    rt.shutdown();

    match terminal {
        TaskTerminal::Completed => exit_code.load(Ordering::Acquire),
        TaskTerminal::Panicked(msg) => {
            eprintln!("finch root task panicked: {msg}");
            101
        }
    }
}

/// Cooperative loop-back-edge poll point checking cancellation and `sysmon` fairness yields.
/// Compiled code comes here only while the word of [`super::requests`] is not zero.
///
/// Returns `CallStatus::Cancel` (`2`) if unmasked cancellation is active, else `CallStatus::Ok` (`0`).
///
/// # Safety
/// `_task` may be null or a valid task pointer; the active task is resolved from worker TLS.
// KANI: proof_worker_c_abi_entry_and_poll_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_poll_check(_task: *mut c_void) -> u8 {
    use crate::sched::requests::Requests;
    let due = |task: &Task| task.park.requests.take(Requests::COLLECT) != 0;
    if read_current_task(due).unwrap_or(true) {
        if crate::arc::worklist::is_destroying() {
            // The outer release finishes first. Look again after it.
            read_current_task(|task| task.park.requests.raise(Requests::COLLECT));
        }
        crate::arc::cycles::collect_if_due();
    }
    poll_call_status(interrupted_at_poll())
}

/// Use the same cancellation and fairness check in native loops and
/// generated Finch loops. Call only where it is safe to switch workers.
pub(crate) fn interrupted_at_poll() -> bool {
    match read_current_task(Task::poll) {
        None | Some(Poll::Continue) => false,
        Some(Poll::Cancelled) => true,
        Some(Poll::Yield) => yield_and_check(),
    }
}

/// Pays for a new root before the running task goes on. The caller has no turn
/// or lock for this call yet, so this is a better moment than its next poll.
#[cold]
#[inline(never)]
pub(crate) fn pay_now() {
    if with_current_worker(|_, _| ()).is_some() {
        crate::arc::actors::pay_for_roots();
    }
}

/// Every loop polls and few polls yield. Keep the frame of the switch out of
/// the common path.
#[cold]
#[inline(never)]
fn yield_and_check() -> bool {
    crate::arc::actors::pay_for_roots();
    crate::arc::actors::collect_sometimes();
    yield_current_task();
    // Another task may have cancelled us during the yield.
    current_task_cancelled()
}

/// Voluntarily yields the calling green thread to the scheduler.
///
/// Returns `CallStatus::Cancel` (`2`) if cancelled, else `CallStatus::Ok` (`0`).
///
/// # Safety
/// `_task` may be null or a valid task pointer.
// KANI: proof_worker_c_abi_entry_and_poll_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_yield_now(_task: *mut c_void) -> u8 {
    poll_call_status(yield_and_check())
}

/// Suspends the calling green thread for `millis` milliseconds using a reactor timer.
///
/// Returns `CallStatus::Cancel` (`2`) if interrupted by cancellation, else `CallStatus::Ok` (`0`).
///
/// # Safety
/// `_task` may be null or a valid task pointer.
// KANI: proof_worker_c_abi_entry_and_poll_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_sleep_ms(_task: *mut c_void, millis: i64) -> u8 {
    let dur = millis_to_sleep_duration(millis);
    poll_call_status(!sleep_current_task(dur))
}

/// Sets (`masked != 0`) or clears (`masked == 0`) cancellation masking for `scoped` cleanup.
///
/// Returns `1` if cancellation was previously masked, `0` otherwise. Never parks.
///
/// # Safety
/// `_task` may be null or a valid task pointer.
// KANI: proof_worker_c_abi_entry_and_poll_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scoped_mask_set(_task: *mut c_void, masked: u8) -> u8 {
    u8::from(mask_cancellation(masked != 0))
}

/// Delay the cancellation of the current task while it stores bytes that have
/// already left a link. Only `keeping` in the io and tls modules calls this.
/// The mask counts, so pairs nest with each other and with cleanups, and the
/// caller has no earlier state to hand back. A `scoped` or a lock that ends
/// inside leaves the delay in place. Returns whether there was a mask before.
#[unsafe(no_mangle)]
pub extern "C" fn rt_keep_begin() -> i64 {
    i64::from(mask_cancellation(true))
}

/// End the innermost delay. A cancellation that waited acts at the next check.
#[unsafe(no_mangle)]
pub extern "C" fn rt_keep_end() -> i64 {
    i64::from(mask_cancellation(false))
}

/// Delay the cancellation of the current task until the matching call with
/// `false`. Pairs can nest. Returns whether it was already delayed.
pub(crate) fn mask_cancellation(masked: bool) -> bool {
    let Some(task) = current_task() else {
        return false;
    };
    let previous = task.set_cancel_masked(masked);
    if !masked {
        crate::batteries_sys::dispose::flush(false);
    }
    previous
}

/// Begin (`begins != 0`) or end the `==` or `hash` of a key. Its caller cannot
/// be cancelled halfway, so a cancellation or a deadline from outside waits for
/// the end. Calls nest. Never parks.
#[unsafe(no_mangle)]
pub extern "C" fn rt_key_callback_set(begins: u8) {
    let Some(task) = current_task() else {
        return;
    };
    if begins != 0 {
        let limit = crate::scope::deadline::exchange(&task, None);
        task.park.begin_callback(crate::scope::scope::mark(), limit);
    } else {
        let limit = task.end_callback();
        crate::scope::deadline::exchange(&task, limit);
    }
}

/// A call reported a cancellation to code that holds it back. Stop with the
/// line of that code instead of an illegal instruction.
#[cold]
#[unsafe(no_mangle)]
pub extern "C" fn rt_held_cancel() {
    crate::trap::held_cancel()
}

/// A wait on a native lock may have consumed the remaining budget.
pub(crate) fn cancellation_pending() -> bool {
    current_task().is_some_and(|task| {
        task.park.is_cancel_active()
            || (!task.park.is_cancel_masked() && crate::scope::deadline::expired())
    })
}

/// Returns `1` for unmasked cancellation or an expired request budget.
/// A native wait can observe the deadline before the timer callback runs.
///
/// # Safety
/// `_task` may be null or a valid task pointer.
// KANI: proof_worker_c_abi_entry_and_poll_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_cancel_is_requested(_task: *mut c_void) -> u8 {
    u8::from(cancellation_pending())
}

#[cfg(test)]
mod idle_tests;
#[cfg(all(test, not(any(miri, kani))))]
mod spread_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn fall_asleep(slot: &WorkerSlot) {
        *slot.sleeping.lock().unwrap() = true;
        slot.asleep.store(true, Ordering::SeqCst);
    }

    #[cfg(not(any(miri, kani)))]
    fn add_workers(runtime: &RuntimeInner, slots: [Arc<WorkerSlot>; 2]) {
        for (place, slot) in runtime.workers.iter().zip(slots) {
            assert!(place.set(slot).is_ok());
            runtime.started.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn assigning_the_same_permit_twice_preserves_the_task() {
        for running in [false, true] {
            for holds in [false, true] {
                check_tls_fields(running, holds, holds);
            }
        }
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn zero_requested_permits_still_boots_one_worker_without_spares() -> io::Result<()> {
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: 0,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })?;
        assert_eq!(rt.worker_count(), 1);
        assert_eq!(
            rt.spawn(yield_current_task)?.join_blocking(),
            TaskTerminal::Completed
        );
        let inner = Arc::clone(&rt.inner);
        assert_eq!(rt.shutdown_with_stats().available_permits, 1);
        assert_eq!(inner.spawn_worker_thread()?, None);
        Ok(())
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn a_worker_between_claim_and_dispatch_cannot_swallow_a_peers_wake() -> io::Result<()> {
        let runtime = RuntimeInner::new(RuntimeConfig::default())?;
        let claiming = Arc::new(WorkerSlot::new(0, Weak::new()));
        let idle = Arc::new(WorkerSlot::new(1, Weak::new()));
        fall_asleep(&idle);
        add_workers(&runtime, [Arc::clone(&claiming), Arc::clone(&idle)]);
        // Both control records still say Idle. Only the peer is asleep.
        let ready = Task::new(Box::new(|| {}), finch_task_entry_trampoline)?;
        runtime.enqueue_task(ready);
        assert!(!*idle.sleeping.lock().unwrap());
        assert!(runtime.has_stealable());
        // Both possible waiters must also see work published before they slept.
        claiming.wait_if_idle(&runtime);
        idle.wait_if_idle(&runtime);
        runtime.shutdown();
        Ok(())
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn spawning_from_another_runtime_preserves_the_target_worker_pool() -> io::Result<()> {
        let config = RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        };
        let a = Runtime::with_config(config.clone())?;
        let b = Runtime::with_config(config)?;
        let target = Arc::clone(&b.inner);
        let (tx, rx) = std::sync::mpsc::channel();
        let parent = a.spawn(move || {
            let expected = Arc::clone(&target);
            target
                .spawn_task(move || {
                    let correct =
                        active_runtime_inner().is_some_and(|rt| Arc::ptr_eq(&rt, &expected));
                    tx.send(correct).unwrap();
                })
                .unwrap();
        })?;
        assert_eq!(parent.join_blocking(), TaskTerminal::Completed);
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        a.wait_idle();
        b.wait_idle();
        Ok(())
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn pre_pinning_a_local_child_still_debits_its_stealable_lane_once() -> io::Result<()> {
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })?;
        rt.spawn(|| {
            // No peer can take the child before its parent pins it.
            let child = spawn_current(yield_current_task).unwrap();
            child.task().pin_to_worker(0);
        })?;
        rt.wait_idle();
        assert_eq!(rt.inner.unstarted.load(Ordering::Acquire), 0);
        Ok(())
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn stealing_considers_every_peer_on_each_dispatch() -> io::Result<()> {
        let runtime = RuntimeInner::new(RuntimeConfig::default())?;
        let thief = Arc::new(WorkerSlot::new(0, Weak::new()));
        let peer = Arc::new(WorkerSlot::new(1, Weak::new()));
        add_workers(&runtime, [Arc::clone(&thief), Arc::clone(&peer)]);
        for seed in [0, 1, 2, usize::MAX] {
            let task = Task::new(Box::new(|| {}), finch_task_entry_trampoline)?;
            runtime.offer_stealable(Some(&peer), Arc::clone(&task));
            let stolen = runtime.next_task_for_worker(&thief, seed);
            assert!(
                stolen.is_some_and(|found| Arc::ptr_eq(&found, &task)),
                "seed {seed}"
            );
            assert!(!runtime.has_stealable());
        }
        runtime.shutdown();
        Ok(())
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn global_poll_precedes_both_local_lanes_and_batches_stay_counted() -> io::Result<()> {
        let runtime = RuntimeInner::new(RuntimeConfig::default())?;
        let owner = Arc::new(WorkerSlot::new(0, Weak::new()));
        let peer = Arc::new(WorkerSlot::new(1, Weak::new()));
        add_workers(&runtime, [Arc::clone(&owner), Arc::clone(&peer)]);
        let make = || Task::new(Box::new(|| {}), finch_task_entry_trampoline);
        let pinned = make()?;
        pinned.pin_to_worker(0);
        runtime.enqueue_task(Arc::clone(&pinned));
        let local = make()?;
        let remote = make()?;
        runtime.offer_stealable(Some(&owner), Arc::clone(&local));
        runtime.offer_stealable(Some(&peer), Arc::clone(&remote));
        let global = [make()?, make()?, make()?];
        for task in &global {
            runtime.offer_stealable(None, Arc::clone(task));
        }

        let early = runtime.next_task_for_worker(&owner, 4);
        assert_eq!(early.map(|task| task.id), Some(pinned.id));
        runtime.enqueue_task(Arc::clone(&pinned));

        // The eighth tick takes global[0] and appends global[1] locally.
        // After the local lanes drain, global[2] still precedes a steal.
        for (tick, expected, remaining) in [
            (8, &global[0], 4),
            (9, &local, 3),
            (10, &pinned, 3),
            (11, &global[1], 2),
            (12, &global[2], 1),
            (13, &remote, 0),
        ] {
            let next = runtime.next_task_for_worker(&owner, tick);
            assert_eq!(next.map(|task| task.id), Some(expected.id));
            assert_eq!(runtime.unstarted.load(Ordering::Acquire), remaining);
        }
        assert!(runtime.next_task_for_worker(&owner, 14).is_none());
        runtime.shutdown();
        Ok(())
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn a_queued_task_has_no_stack_until_a_worker_runs_it() -> io::Result<()> {
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })?;
        let (tell, started) = std::sync::mpsc::channel();
        let (resume, gate) = std::sync::mpsc::channel::<()>();
        // Hold the only worker while the second task waits in its queue.
        let running = rt.spawn(move || {
            let _ = tell.send(());
            let _ = gate.recv();
        })?;
        started.recv().expect("first task started");
        let empty = super::super::segments::Bounds::default();
        let queued = rt.spawn(yield_current_task)?;
        assert_ne!(running.task().root_bounds(), empty);
        assert_eq!(queued.task().root_bounds(), empty);
        resume.send(()).expect("first task still waits");
        rt.wait_idle();
        assert_ne!(queued.task().root_bounds(), empty);
        assert_eq!(queued.join_blocking(), TaskTerminal::Completed);
        rt.shutdown();
        Ok(())
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn successive_tasks_reuse_an_empty_root_per_worker_and_keep_their_own_handles() -> io::Result<()>
    {
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: 2,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })?;
        let first = rt.spawn(yield_current_task)?;
        rt.wait_idle();
        let mut roots = vec![first.task().root_bounds()];
        for i in 0..256 {
            let handle = rt.spawn_on_worker_stealable(i % 2, yield_current_task)?;
            assert_ne!(handle.id(), first.id());
            rt.wait_idle();
            let bounds = handle.task().root_bounds();
            if !roots.contains(&bounds) {
                roots.push(bounds);
            }
            assert_eq!(handle.join_blocking(), TaskTerminal::Completed);
            assert_eq!(handle.terminal_count(), 1);
        }
        assert!(roots.len() <= 2, "each worker reuses its own root");
        assert_eq!(first.join_blocking(), TaskTerminal::Completed);
        assert_eq!(first.terminal_count(), 1);
        rt.shutdown();
        Ok(())
    }

    #[test]
    fn worker_helpers_handle_outside_green_thread_without_panicking() {
        let outcome = park_current_task(1);
        assert_eq!(outcome.reasons, WakeReasons::EMPTY);
        assert_eq!(outcome.committed_grant, None);
        assert!(!outcome.cancel_requested);

        assert!(enter_worker_foreign().is_none());
        drop(WorkerForeignGuard::enter());

        // SAFETY: Null entry / null argv are explicitly handled by `rt_runtime_main`.
        unsafe {
            assert_eq!(rt_runtime_main(0, std::ptr::null(), None), 0);
            assert_eq!(rt_scoped_mask_set(std::ptr::null_mut(), 1), 0);
            assert_eq!(rt_cancel_is_requested(std::ptr::null_mut()), 0);
        }
    }

    #[test]
    fn a_notification_reserves_one_sleeping_worker() {
        let slot = WorkerSlot::new(0, Weak::new());
        assert!(!slot.wake());
        fall_asleep(&slot);
        assert!(slot.wake());
        assert!(!slot.wake());
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn tight_spawn_burst_wakes_all_workers_without_spurious_spares() {
        use std::collections::BTreeSet;

        const WORKERS: usize = 8;
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: WORKERS,
            max_spare_workers: 4,
            ..RuntimeConfig::default()
        })
        .expect("boot 8-worker runtime");

        // Give initial workers a moment to settle into Idle before the burst.
        thread::sleep(Duration::from_millis(10));

        let arrived = Arc::new(AtomicUsize::new(0));
        let seen_workers = Arc::new(Mutex::new(BTreeSet::<usize>::new()));
        let extra_done = Arc::new(AtomicUsize::new(0));

        let arrived_parent = Arc::clone(&arrived);
        let seen_parent = Arc::clone(&seen_workers);
        let extra_parent = Arc::clone(&extra_done);
        let start = Instant::now();

        let parent = rt
            .spawn(move || {
                // Tightly spawn 7 barrier peers + 8 short follow-up tasks from one worker.
                for _ in 0..(WORKERS - 1) {
                    let a = Arc::clone(&arrived_parent);
                    let s = Arc::clone(&seen_parent);
                    spawn_current(move || {
                        if let Some(idx) = current_worker_index() {
                            s.lock().unwrap_or_else(|e| e.into_inner()).insert(idx);
                        }
                        a.fetch_add(1, Ordering::AcqRel);
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while a.load(Ordering::Acquire) < WORKERS && Instant::now() < deadline {
                            thread::yield_now();
                        }
                    })
                    .expect("spawn barrier peer");
                }
                for _ in 0..WORKERS {
                    let e = Arc::clone(&extra_parent);
                    spawn_current(move || {
                        e.fetch_add(1, Ordering::AcqRel);
                    })
                    .expect("spawn extra task");
                }

                if let Some(idx) = current_worker_index() {
                    seen_parent
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(idx);
                }
                arrived_parent.fetch_add(1, Ordering::AcqRel);
                let deadline = Instant::now() + Duration::from_secs(2);
                while arrived_parent.load(Ordering::Acquire) < WORKERS && Instant::now() < deadline
                {
                    thread::yield_now();
                }
            })
            .expect("spawn parent");

        let _ = parent.join_blocking();
        rt.wait_idle();
        let elapsed = start.elapsed();

        assert_eq!(arrived.load(Ordering::Acquire), WORKERS);
        assert_eq!(extra_done.load(Ordering::Acquire), WORKERS);
        assert_eq!(rt.inner.unstarted.load(Ordering::Acquire), 0);
        // A spawn request based on a stale free-permit observation cannot
        // grow the pool without an outstanding foreign handoff.
        assert!(rt.inner.spawn_worker_thread().unwrap().is_none());
        assert_eq!(
            seen_workers.lock().unwrap_or_else(|e| e.into_inner()).len(),
            WORKERS,
            "all {WORKERS} workers must wake concurrently during a tight spawn burst (elapsed={elapsed:?})"
        );
        assert_eq!(
            rt.worker_count(),
            WORKERS,
            "tight spawn burst must not spawn spare OS threads when idle workers are merely waking"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "burst barrier timed out: {elapsed:?}"
        );

        let stats = rt.shutdown_with_stats();
        assert_eq!(stats.available_permits, stats.total_permits);
        assert_eq!(stats.in_use_permits, 0);
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn pinned_foreign_returns_each_get_a_dispatch_before_releasing_again() -> io::Result<()> {
        use std::sync::mpsc;

        const N: usize = 4;
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: N,
            foreign_handoff_threshold: Duration::from_millis(1),
            sysmon_tick: Duration::from_millis(1),
            ..RuntimeConfig::default()
        })?;
        let timeout = Duration::from_secs(3);
        let (completed, resumed) = mpsc::channel();
        let mut returns = Vec::new();
        for _ in 0..N {
            let (release, wait) = mpsc::channel();
            returns.push(release);
            let completed = completed.clone();
            rt.spawn(move || {
                let guard = WorkerForeignGuard::enter();
                let _ = wait.recv_timeout(timeout);
                drop(guard);
                yield_current_task();
                let _ = completed.send(());
            })?;
        }

        // Hold the sole permit until every returning worker is in the FIFO.
        let deadline = Instant::now() + timeout;
        while rt.permit_stats().handoff_count < N || !rt.inner.permits.try_acquire() {
            assert!(Instant::now() < deadline, "{:?}", rt.dump());
            thread::yield_now();
        }
        for release in returns {
            release.send(()).unwrap();
        }
        while rt.permit_stats().waiting_for_permit < N {
            assert!(Instant::now() < deadline, "{:?}", rt.dump());
            thread::yield_now();
        }
        assert!(rt.inner.permits.release());
        for _ in 0..N {
            resumed.recv_timeout(timeout).expect("pinned task resumed");
        }
        assert_eq!(rt.shutdown_with_stats().available_permits, 1);
        Ok(())
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn worker_foreign_guard_triggers_sysmon_handoff() {
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 2,
            foreign_handoff_threshold: Duration::from_millis(5),
            sysmon_tick: Duration::from_millis(2),
            ..RuntimeConfig::default()
        })
        .expect("boot 1-worker runtime");

        let entered = Arc::new(AtomicBool::new(false));
        let task2_ran = Arc::new(AtomicBool::new(false));

        let entered_c = Arc::clone(&entered);
        let task2_c = Arc::clone(&task2_ran);
        let h1 = rt
            .spawn(move || {
                let _foreign = WorkerForeignGuard::enter();
                entered_c.store(true, Ordering::Release);
                let deadline = Instant::now() + Duration::from_secs(2);
                while !task2_c.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(2));
                }
            })
            .expect("spawn foreign task");

        let deadline = Instant::now() + Duration::from_secs(2);
        while !entered.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::yield_now();
        }
        assert!(entered.load(Ordering::Acquire));

        let task2_c2 = Arc::clone(&task2_ran);
        let h2 = rt
            .spawn(move || {
                task2_c2.store(true, Ordering::Release);
            })
            .expect("spawn peer task");

        let _ = h2.join_blocking();
        let _ = h1.join_blocking();
        rt.wait_idle();

        assert!(task2_ran.load(Ordering::Acquire));
        assert!(rt.permit_stats().handoff_count >= 1);
        assert!(rt.worker_count() >= 2);

        let stats = rt.shutdown_with_stats();
        assert_eq!(stats.available_permits, stats.total_permits);
        assert_eq!(stats.in_use_permits, 0);
    }
}
