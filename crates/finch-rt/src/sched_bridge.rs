//! Cooperative M:N green-thread bridge implementing [`crate::sync::bridge::SchedulerHooks`].
//!
//! Automatically installed when a [`crate::sched::Runtime`] boots:
//! - When executing inside a green thread on a Finch worker OS thread, `Scope`,
//!   `Mutex`, `Semaphore`, `Channel`, `Service`, and `withTimeout` cooperatively
//!   park/resume on the green-thread stack via [`crate::sched::park::ParkStateMachine`],
//!   spawn children onto the M:N work-stealing runtime, and schedule timers on
//!   the runtime's dedicated `kqueue` reactor — never blocking OS worker threads.
//! - When executing on an ordinary Rust OS thread outside `Runtime` (such as
//!   standalone unit tests using `run_in_fresh_task`), every hook delegates
//!   transparently to the default OS-thread + `Condvar` + timer-thread backend.
//!
//! # Synchronization & Lock Order
//! To eliminate deadlocks, locks are strictly ordered:
//! 1. A `GREEN_TASKS` shard lock is held only to look up/insert/remove `Arc<GreenTaskSlot>`
//!    and is always released before acquiring `GreenTaskSlot::state`.
//! 2. `GreenTaskSlot::state` may acquire `Task::park`'s internal lock, never the reverse.
//! 3. `RuntimeInner::enqueue_task` is always invoked AFTER releasing both locks.
//! 4. Neither lock is ever held across a green-thread context switch (`park_current_task`).

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use crate::sched::park::{WaitPolicy, WakeDecision, WakeReason};
use crate::sched::poller_kqueue::TimerToken;
use crate::sched::task::{Task, TaskId as SchedTaskId};
use crate::sched::worker::{
    RuntimeInner, WorkerSlot, current_task, park_current_task, read_current_task,
    with_current_worker,
};
use crate::sync::actor::registry::{SHARDS, Shard, shard_of};
use crate::sync::bridge::{
    Interruption, PendingWait, SchedulerHooks, ScopeId, Seat, TaskId as SyncTaskId, TimerHandle,
    WaitResult, WaiterHandle, default_scheduler_hooks, register_scheduler_hooks,
    run_timer_callback,
};
use crate::sync::ids::{Block, Ids};

/// High-bit namespace tag distinguishing green-thread `TaskId`s from fallback OS-thread `TaskId`s.
const GREEN_TASK_ID_BIT: u64 = 1u64 << 63;

/// High bit distinguishing native reactor handles from fallback host timers.
const KQUEUE_TIMER_BIT: u64 = 1u64 << 63;

#[inline]
fn to_sync_task_id(id: SchedTaskId) -> SyncTaskId {
    debug_assert_eq!(
        id.0 & GREEN_TASK_ID_BIT,
        0,
        "sched TaskId overflowed bit 63"
    );
    SyncTaskId(id.0 | GREEN_TASK_ID_BIT)
}

#[inline]
fn is_green_task_id(id: SyncTaskId) -> bool {
    (id.0 & GREEN_TASK_ID_BIT) != 0
}

#[inline]
fn is_kqueue_timer(handle: TimerHandle) -> bool {
    (handle.0 & KQUEUE_TIMER_BIT) != 0
}

struct GreenWaitState {
    next_waiter_gen: u64,
    active_waiter_gen: Option<u64>,
    woken_waiter_gen: Option<u64>,
    /// Active `sched::ParkStateMachine` wait generation while parked inside `park_waiter`.
    parked_sched_gen: Option<u64>,
}

impl GreenWaitState {
    fn new() -> Self {
        Self {
            next_waiter_gen: 0,
            active_waiter_gen: None,
            woken_waiter_gen: None,
            parked_sched_gen: None,
        }
    }
}

/// The registry owns the slot until the task completes. A weak link lets
/// the running task reach the exact same state as a remote waker without
/// extending its lifetime when a TaskHandle outlives execution.
#[derive(Default)]
pub(crate) struct TaskRegistration {
    slot: OnceLock<Weak<GreenTaskSlot>>,
}

struct GreenTaskSlot {
    task: Weak<Task>,
    /// The worker of its first registration, which knows the runtime. A
    /// direct reference would make all tasks write to one count.
    worker: Arc<WorkerSlot>,
    state: Mutex<GreenWaitState>,
}

impl GreenTaskSlot {
    fn new(task: &Arc<Task>, worker: &Arc<WorkerSlot>) -> Self {
        Self {
            task: Arc::downgrade(task),
            worker: Arc::clone(worker),
            state: Mutex::new(GreenWaitState::new()),
        }
    }
}

struct KqueueTimerEntry {
    /// The worker that set the timer. It leads to the poller, whose own
    /// reference count all workers would otherwise write to.
    worker: Arc<WorkerSlot>,
    token: TimerToken,
}

impl KqueueTimerEntry {
    fn cancel(self) {
        let owner = &self.worker.runtime;
        let own = with_current_worker(|runtime, _| {
            let same = std::ptr::eq(Arc::as_ptr(runtime), owner.as_ptr());
            if same {
                runtime.poller.cancel_timer(self.token);
            }
            same
        });
        if own != Some(true)
            && let Some(runtime) = owner.upgrade()
        {
            runtime.poller.cancel_timer(self.token);
        }
    }
}

enum TimerEntryState {
    Arming,
    Armed(KqueueTimerEntry),
    FiredBeforeArmComplete,
}

/// Unified [`SchedulerHooks`] routing green-thread operations to `rt-sched` and
/// external OS-thread operations to the default OS-thread fallback.
pub struct GreenThreadSchedulerHooks(());

thread_local! {
    static TIMER_IDS: Block = const { Cell::new((0, 0)) };
}
static NEXT_TIMER_ID: Ids = Ids::new(&TIMER_IDS);

static KQUEUE_TIMERS: [Shard<HashMap<u64, TimerEntryState>>; SHARDS] =
    [const { Shard::new() }; SHARDS];

fn kqueue_timers(key: u64) -> MutexGuard<'static, HashMap<u64, TimerEntryState>> {
    KQUEUE_TIMERS[shard_of(key, SHARDS)].lock()
}

/// Every live task, for wakes and interruptions from other tasks. Independent
/// tasks use different shards.
static GREEN_TASKS: [Shard<HashMap<SyncTaskId, Arc<GreenTaskSlot>>>; SHARDS] =
    [const { Shard::new() }; SHARDS];

fn green_tasks(id: SyncTaskId) -> MutexGuard<'static, HashMap<SyncTaskId, Arc<GreenTaskSlot>>> {
    GREEN_TASKS[shard_of(id.0, SHARDS)].lock()
}

static GREEN_HOOKS: LazyLock<GreenThreadSchedulerHooks> =
    LazyLock::new(GreenThreadSchedulerHooks::new);

impl GreenThreadSchedulerHooks {
    fn new() -> Self {
        Self(())
    }

    /// Starts a child on this runtime.
    fn spawn_green(
        &self,
        work: Box<dyn FnOnce(SyncTaskId) + Send + 'static>,
        seat: Seat,
    ) -> SyncTaskId {
        let mut work = Some(work);
        let spawned = with_current_worker(|runtime, worker| {
            let work = work.take()?;
            let sched_id = SchedTaskId::next();
            let id = to_sync_task_id(sched_id);
            // Register the child's bridge slot BEFORE the task is enqueued so
            // immediate parent cancellation before first start always finds it.
            let register = |task: &Arc<Task>| {
                self.register_green_task(task, worker);
            };
            if let Err(err) = runtime.spawn_task_with_id(sched_id, move || work(id), register, seat)
            {
                eprintln!("finch runtime fatal: failed to spawn green-thread child task: {err}");
                std::process::abort();
            }
            Some(id)
        });
        match (spawned.flatten(), work) {
            (Some(id), _) => id,
            (None, Some(work)) => default_scheduler_hooks().spawn_child_task(work),
            (None, None) => std::process::abort(),
        }
    }

    fn register_green_task<'a>(
        &self,
        task: &'a Arc<Task>,
        worker: &Arc<WorkerSlot>,
    ) -> &'a Weak<GreenTaskSlot> {
        task.sync_registration.slot.get_or_init(|| {
            let id = to_sync_task_id(task.id);
            let mut map = green_tasks(id);
            let slot = map
                .entry(id)
                .or_insert_with(|| Arc::new(GreenTaskSlot::new(task, worker)));
            Arc::downgrade(slot)
        })
    }

    fn lookup_green_slot(&self, id: SyncTaskId) -> Option<Arc<GreenTaskSlot>> {
        // A task that retires its own wait has a direct way to its slot.
        let own = read_current_task(|task| {
            (to_sync_task_id(task.id) == id)
                .then(|| task.sync_registration.slot.get()?.upgrade())
                .flatten()
        });
        own.flatten().or_else(|| green_tasks(id).get(&id).cloned())
    }

    fn remove_green_task(&self, id: SchedTaskId) {
        let sync_id = to_sync_task_id(id);
        let slot = green_tasks(sync_id).remove(&sync_id);
        drop(slot);
    }

    /// Returns `(sync_id, task, slot)` when called from inside an active green thread.
    fn current_green_context(&self) -> Option<(SyncTaskId, Arc<Task>, Arc<GreenTaskSlot>)> {
        let task = current_task()?;
        // Spawned children register before enqueue, roots on their first
        // call. Reuse that slot even if this task changed workers.
        let slot = match task.sync_registration.slot.get() {
            Some(registered) => registered,
            None => with_current_worker(|_, worker| self.register_green_task(&task, worker))?,
        }
        .upgrade()?;
        Some((to_sync_task_id(task.id), task, slot))
    }
}

/// Registers the cooperative M:N green-thread [`SchedulerHooks`] bridge once.
///
/// Safe to call repeatedly; subsequent calls are no-ops.
pub fn install_green_thread_hooks() {
    let _ = register_scheduler_hooks(&*GREEN_HOOKS);
}

/// Removes a completed green thread's bridge slot from the global registry.
pub(crate) fn unregister_green_task(id: SchedTaskId) {
    GREEN_HOOKS.remove_green_task(id);
}

pub(crate) fn release_idle_storage() {
    // Hold only one registry lock at a time. Another runtime may
    // register a task or retire a timer during this shutdown.
    for shard in &GREEN_TASKS {
        crate::sync::release_empty_map(&mut shard.lock());
    }
    for shard in &KQUEUE_TIMERS {
        crate::sync::release_empty_map(&mut shard.lock());
    }
}

impl SchedulerHooks for GreenThreadSchedulerHooks {
    fn current_task_id(&self) -> SyncTaskId {
        // A registered task needs no reference to itself for its own ID.
        let known = read_current_task(|task| {
            let registered = task.sync_registration.slot.get().is_some();
            registered.then(|| to_sync_task_id(task.id))
        });
        if let Some(sync_id) = known.flatten() {
            sync_id
        } else if let Some((sync_id, _, _)) = self.current_green_context() {
            sync_id
        } else {
            default_scheduler_hooks().current_task_id()
        }
    }

    fn spawn_child_task(&self, work: Box<dyn FnOnce(SyncTaskId) + Send + 'static>) -> SyncTaskId {
        self.spawn_green(work, Seat::Even)
    }

    fn is_crowded(&self) -> bool {
        with_current_worker(|_, worker| worker.has_pinned()).unwrap_or(false)
    }

    fn seat_child_task(
        &self,
        work: Box<dyn FnOnce(SyncTaskId) + Send + 'static>,
        seat: Seat,
    ) -> SyncTaskId {
        self.spawn_green(work, seat)
    }

    fn create_waiter(&self) -> WaiterHandle {
        if let Some((sync_id, _, slot)) = self.current_green_context() {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            st.next_waiter_gen = st.next_waiter_gen.wrapping_add(1).max(1);
            let generation = st.next_waiter_gen;
            st.active_waiter_gen = Some(generation);
            if st.woken_waiter_gen != Some(generation) {
                st.woken_waiter_gen = None;
            }
            WaiterHandle {
                task_id: sync_id,
                generation,
            }
        } else {
            default_scheduler_hooks().create_waiter()
        }
    }

    fn park_with_policy(&self, waiter: &WaiterHandle, policy: WaitPolicy) -> WaitResult {
        if !is_green_task_id(waiter.task_id) {
            return default_scheduler_hooks().park_with_policy(waiter, policy);
        }

        let Some((sync_id, task, slot)) = self.current_green_context() else {
            return default_scheduler_hooks().park_with_policy(waiter, policy);
        };
        debug_assert_eq!(
            sync_id, waiter.task_id,
            "park_waiter called with WaiterHandle belonging to a different task"
        );

        loop {
            let sched_gen = {
                let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.woken_waiter_gen == Some(waiter.generation) {
                    return WaitResult::Woken;
                }
                if let Some(intr) = task.park.interruption(policy, None) {
                    return WaitResult::Interrupted(intr);
                }
                if st.active_waiter_gen != Some(waiter.generation) {
                    return WaitResult::Woken;
                }

                // Keep the waiter lock through registration so a matching
                // wake sees parked_sched_gen. Cancellation is sticky in the
                // park state and is checked again at the context switch.
                let sched_gen = task.park.prepare_with_policy(policy);
                st.parked_sched_gen = Some(sched_gen);
                sched_gen
            };

            // Yield cooperatively onto the worker's scheduler stack with zero locks held.
            let _outcome = park_current_task(sched_gen);

            {
                let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.parked_sched_gen == Some(sched_gen) {
                    st.parked_sched_gen = None;
                }
            }
        }
    }

    fn wake_waiter(&self, waiter: &WaiterHandle) -> bool {
        if !is_green_task_id(waiter.task_id) {
            return default_scheduler_hooks().wake_waiter(waiter);
        }

        let Some(slot) = self.lookup_green_slot(waiter.task_id) else {
            return false;
        };

        let mut to_enqueue: Option<(Arc<RuntimeInner>, Arc<Task>)> = None;
        let matched = {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.active_waiter_gen == Some(waiter.generation) {
                st.woken_waiter_gen = Some(waiter.generation);
                if let Some(sched_gen) = st.parked_sched_gen
                    && let Some(task) = slot.task.upgrade()
                {
                    let decision = task.park.wake(sched_gen, WakeReason::Ready);
                    if decision == WakeDecision::EnqueueOnce
                        && let Some(rt) = slot.worker.runtime.upgrade()
                    {
                        to_enqueue = Some((rt, task));
                    }
                }
                true
            } else {
                false
            }
        };

        if let Some((rt, task)) = to_enqueue {
            rt.enqueue_task(task);
        }
        matched
    }

    fn retire_waiter(&self, waiter: &WaiterHandle) {
        if !is_green_task_id(waiter.task_id) {
            default_scheduler_hooks().retire_waiter(waiter);
            return;
        }
        if let Some(slot) = self.lookup_green_slot(waiter.task_id) {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.active_waiter_gen == Some(waiter.generation) {
                st.active_waiter_gen = None;
            }
            if st.woken_waiter_gen == Some(waiter.generation) {
                st.woken_waiter_gen = None;
            }
        }
    }

    fn pending_wait(&self, waiter: WaiterHandle) -> Option<PendingWait> {
        if !is_green_task_id(waiter.task_id) {
            return default_scheduler_hooks().pending_wait(waiter);
        }
        let slot = self.lookup_green_slot(waiter.task_id)?;
        let task = slot.task.upgrade()?;
        let state = slot.state.lock().unwrap_or_else(|e| e.into_inner());
        let same = state.active_waiter_gen == Some(waiter.generation)
            && state.woken_waiter_gen != Some(waiter.generation);
        same.then(|| task.park.pending_wait())?
    }

    fn current_hold(&self) -> Option<ScopeId> {
        read_current_task(|task| task.park.hold_mark())
            .unwrap_or_else(|| default_scheduler_hooks().current_hold())
    }

    fn check_interruption(&self) -> Option<Interruption> {
        read_current_task(|task| task.park.interruption(WaitPolicy::FollowMask, None))
            .unwrap_or_else(|| default_scheduler_hooks().check_interruption())
    }

    fn outer_interruption(&self, local: ScopeId) -> Option<Interruption> {
        if let Some(task) = current_task() {
            task.park
                .interruption(WaitPolicy::ForwardToChildren, Some(local))
        } else {
            default_scheduler_hooks().outer_interruption(local)
        }
    }

    fn consume_targeted_interrupt(&self, scope_id: ScopeId) -> bool {
        if let Some(task) = current_task() {
            task.park.consume_targeted_cancel(scope_id.0)
        } else {
            default_scheduler_hooks().consume_targeted_interrupt(scope_id)
        }
    }

    fn set_cancel_masked(&self, masked: bool) -> bool {
        read_current_task(|task| task.set_cancel_masked(masked))
            .unwrap_or_else(|| default_scheduler_hooks().set_cancel_masked(masked))
    }

    fn is_cancel_masked(&self) -> bool {
        read_current_task(|task| task.park.is_cancel_masked())
            .unwrap_or_else(|| default_scheduler_hooks().is_cancel_masked())
    }

    fn notify_task_interrupted(&self, task_id: SyncTaskId, cause: Interruption) {
        if !is_green_task_id(task_id) {
            default_scheduler_hooks().notify_task_interrupted(task_id, cause);
            return;
        }

        let Some(slot) = self.lookup_green_slot(task_id) else {
            return;
        };

        // A direct Runtime::cancel and an interruption from an enclosing
        // scope must update the same state, including when an earlier
        // targeted interruption is already pending.
        if let (Some(rt), Some(task)) = (slot.worker.runtime.upgrade(), slot.task.upgrade()) {
            let target = match cause {
                Interruption::Cancelled => 0,
                Interruption::Targeted(scope) => scope.0,
            };
            rt.cancel_task(&task, target);
        }
    }

    fn schedule_timer(
        &self,
        deadline_ns: u64,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> TimerHandle {
        let mut callback = Some(callback);
        let handle = with_current_worker(|runtime, worker| {
            let callback = callback.take()?;
            let now = self.now_ns();
            let dur = Duration::from_nanos(deadline_ns.saturating_sub(now));
            let key = NEXT_TIMER_ID.next();
            let handle = TimerHandle(key | KQUEUE_TIMER_BIT);

            kqueue_timers(key).insert(key, TimerEntryState::Arming);

            let wrapped_cb: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
                {
                    let mut timers = kqueue_timers(key);
                    match timers.get(&key) {
                        Some(TimerEntryState::Arming) => {
                            timers.insert(key, TimerEntryState::FiredBeforeArmComplete);
                        }
                        _ => {
                            timers.remove(&key);
                        }
                    }
                }
                run_timer_callback(callback);
            });

            match runtime.poller.schedule_callback_timer(dur, wrapped_cb) {
                Ok(token) => {
                    let mut timers = kqueue_timers(key);
                    match timers.get(&key) {
                        Some(TimerEntryState::Arming) => {
                            timers.insert(
                                key,
                                TimerEntryState::Armed(KqueueTimerEntry {
                                    worker: Arc::clone(worker),
                                    token,
                                }),
                            );
                        }
                        _ => {
                            timers.remove(&key);
                        }
                    }
                }
                Err(_) => {
                    kqueue_timers(key).remove(&key);
                }
            }
            Some(handle)
        });
        match (handle.flatten(), callback) {
            (Some(handle), _) => handle,
            (None, Some(callback)) => {
                default_scheduler_hooks().schedule_timer(deadline_ns, callback)
            }
            (None, None) => std::process::abort(),
        }
    }

    fn cancel_timer(&self, handle: TimerHandle) {
        if !is_kqueue_timer(handle) {
            default_scheduler_hooks().cancel_timer(handle);
            return;
        }
        let key = handle.0 & !KQUEUE_TIMER_BIT;
        let entry = kqueue_timers(key).remove(&key);
        if let Some(TimerEntryState::Armed(entry)) = entry {
            entry.cancel();
        }
    }

    fn now_ns(&self) -> u64 {
        default_scheduler_hooks().now_ns()
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use crate::sched::{Runtime, RuntimeConfig, yield_current_task};
    use std::sync::mpsc;

    #[test]
    fn a_panicking_clock_callback_cannot_stop_reactor_timers_or_socket_wakes() {
        use crate::io::Socket;
        use crate::sched::{ParkState, TaskTerminal};
        use crate::sync::{Clock, RuntimeClock};
        use std::time::Instant;

        const WAIT: Duration = Duration::from_secs(5);
        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let (socket, peer) = mpsc::channel();
        let (read, byte) = mpsc::channel();
        let reader = runtime
            .spawn(move || {
                let (input, output) = Socket::pair().unwrap();
                socket.send(output).unwrap();
                read.send(input.read_byte()).unwrap();
            })
            .unwrap();
        let peer = peer.recv_timeout(WAIT).unwrap();
        // Make the read depend on a reactor wake, even on a fast machine.
        let start = Instant::now();
        while !matches!(reader.task().park.state(), ParkState::Parked { .. }) {
            assert!(start.elapsed() < WAIT, "reader never parked");
            std::thread::yield_now();
        }

        let (send, recv) = mpsc::channel();
        let submit = runtime
            .spawn(move || {
                for panic_after in [true, false] {
                    let send = send.clone();
                    let handle = RuntimeClock.schedule_timer(
                        0,
                        Box::new(move || {
                            let id = GREEN_HOOKS.current_task_id();
                            send.send((id, GREEN_HOOKS.check_interruption())).unwrap();
                            if panic_after {
                                GREEN_HOOKS.notify_task_interrupted(id, Interruption::Cancelled);
                                panic!("unwinding a Rust clock callback");
                            }
                        }),
                    );
                    assert!(is_kqueue_timer(handle));
                }
            })
            .unwrap();
        let first = recv.recv_timeout(WAIT).unwrap();
        let second = recv.recv_timeout(WAIT).unwrap();
        assert_ne!(first.0, second.0);
        assert_eq!(second.1, None);
        peer.write_all(&[42]).unwrap();
        assert_eq!(byte.recv_timeout(WAIT).unwrap().unwrap(), 42);
        assert_eq!(submit.join_blocking(), TaskTerminal::Completed);
        assert_eq!(reader.join_blocking(), TaskTerminal::Completed);
    }

    #[test]
    fn cached_registration_matches_remote_wakes_and_expires_before_task_handle() {
        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 2,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let (send, receive) = mpsc::channel();
        let handle = runtime
            .spawn(move || {
                let (id, _, slot) = GREEN_HOOKS.current_green_context().unwrap();
                let registered = GREEN_HOOKS.lookup_green_slot(id).unwrap();
                assert!(Arc::ptr_eq(&slot, &registered));

                let old = GREEN_HOOKS.create_waiter();
                assert!(GREEN_HOOKS.wake_waiter(&old));
                assert_eq!(GREEN_HOOKS.park_waiter(&old, true), WaitResult::Woken);
                GREEN_HOOKS.retire_waiter(&old);
                yield_current_task();

                let current = GREEN_HOOKS.create_waiter();
                send.send((old, current, Arc::downgrade(&slot))).unwrap();
                assert_eq!(GREEN_HOOKS.park_waiter(&current, true), WaitResult::Woken);
                GREEN_HOOKS.retire_waiter(&current);
                let (_, _, after) = GREEN_HOOKS.current_green_context().unwrap();
                assert!(Arc::ptr_eq(&after, &slot));
            })
            .unwrap();

        let (old, current, weak) = receive.recv_timeout(Duration::from_secs(10)).unwrap();
        // Shutting down a second runtime must preserve this registration.
        Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            ..RuntimeConfig::default()
        })
        .unwrap()
        .shutdown();
        assert_eq!(old.task_id, current.task_id);
        assert_ne!(old.generation, current.generation);
        assert!(!GREEN_HOOKS.wake_waiter(&old));
        assert!(GREEN_HOOKS.wait_is_pending(current));
        assert!(GREEN_HOOKS.wake_waiter(&current));
        runtime.wait_idle();
        assert!(GREEN_HOOKS.lookup_green_slot(current.task_id).is_none());
        assert!(weak.upgrade().is_none());
        assert!(!GREEN_HOOKS.wake_waiter(&current));
        assert_eq!(handle.terminal_count(), 1);
    }

    #[test]
    fn a_pending_local_signal_cannot_hide_a_second_runtime_cancellation() {
        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let local = ScopeId(27);
        let outer = ScopeId(9);
        let (ready, started) = mpsc::channel();
        let (signal, signalled) = mpsc::channel();
        let (send, receive) = mpsc::channel();
        let handle = runtime
            .spawn(move || {
                GREEN_HOOKS.set_cancel_masked(true);
                ready.send(()).unwrap();
                signalled.recv_timeout(Duration::from_secs(5)).unwrap();
                let masked = GREEN_HOOKS.check_interruption();
                let forwarded = GREEN_HOOKS.outer_interruption(local);
                GREEN_HOOKS.set_cancel_masked(false);
                let first = GREEN_HOOKS.check_interruption();
                GREEN_HOOKS.consume_targeted_interrupt(local);
                let next = GREEN_HOOKS.check_interruption();
                GREEN_HOOKS.consume_targeted_interrupt(outer);
                let after = GREEN_HOOKS.check_interruption();
                send.send((masked, forwarded, first, next, after)).unwrap();
            })
            .unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        runtime.cancel(&handle, local.0);
        runtime.cancel(&handle, outer.0);
        runtime.cancel(&handle, local.0);
        signal.send(()).unwrap();
        let result = receive.recv_timeout(Duration::from_secs(5)).unwrap();
        runtime.wait_idle();
        let outer = Some(Interruption::Targeted(outer));
        let local = Some(Interruption::Targeted(local));
        assert_eq!(result, (None, outer, local, outer, None));
    }

    #[test]
    fn unlinked_green_boundary_preserves_outer_timeout_through_local_cancellation() {
        use crate::scope::{
            BodyOutcome, Cancellation, TimeoutError, WithCancellationOutcome, WithTimeoutOutcome,
            with_cancellation, with_timeout_on_clock,
        };
        use crate::sync::FakeClock;

        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let (send, receive) = mpsc::channel();
        runtime
            .spawn(move || {
                let clock = FakeClock::new(0);
                let stop = Cancellation::new();
                let result = with_timeout_on_clock(100, &clock, None, |outer| {
                    let inner = with_cancellation(&stop, None, |_| {
                        stop.cancel();
                        clock.advance_and_fire_ms(100);
                        BodyOutcome::<(), ()>::Result(Err(()))
                    });
                    let cause = Interruption::Targeted(outer.id());
                    assert_eq!(inner, WithCancellationOutcome::AncestorInterrupted(cause));
                    assert_eq!(GREEN_HOOKS.check_interruption(), Some(cause));
                    BodyOutcome::<(), ()>::Interrupted(cause)
                });
                assert_eq!(
                    result,
                    WithTimeoutOutcome::Result(Err(TimeoutError::Expired))
                );
                assert_eq!(clock.pending_timer_count(), 0);
                assert_eq!(stop.active_registration_count(), 0);
                send.send(GREEN_HOOKS.check_interruption()).unwrap();
            })
            .unwrap();
        assert_eq!(receive.recv_timeout(Duration::from_secs(10)).unwrap(), None);
        runtime.wait_idle();
    }

    #[test]
    fn child_cancelled_before_its_first_poll_observes_the_registered_slot() {
        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let (send, receive) = mpsc::channel();
        runtime
            .spawn(move || {
                let id = GREEN_HOOKS.spawn_child_task(Box::new(move |id| {
                    let (running, _, slot) = GREEN_HOOKS.current_green_context().unwrap();
                    assert_eq!(id, running);
                    assert!(Arc::ptr_eq(
                        &slot,
                        &GREEN_HOOKS.lookup_green_slot(id).unwrap()
                    ));
                    send.send(GREEN_HOOKS.check_interruption()).unwrap();
                }));
                // The parent still holds the only permit.
                GREEN_HOOKS.notify_task_interrupted(id, Interruption::Cancelled);
            })
            .unwrap();
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(10)).unwrap(),
            Some(Interruption::Cancelled)
        );
        runtime.wait_idle();
    }
}
