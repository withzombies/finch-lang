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
//! 1. `GREEN_TASKS` map lock is held only to look up/insert/remove `Arc<GreenTaskSlot>`
//!    and is always released before acquiring `GreenTaskSlot::state`.
//! 2. `GreenTaskSlot::state` may acquire `Task::park`'s internal lock, never the reverse.
//! 3. `RuntimeInner::enqueue_task` is always invoked AFTER releasing both locks.
//! 4. Neither lock is ever held across a green-thread context switch (`park_current_task`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::Duration;

use crate::sched::OsPoller;
use crate::sched::park::{WaitPolicy, WakeDecision, WakeReason};
use crate::sched::poller_kqueue::TimerToken;
use crate::sched::task::{Task, TaskId as SchedTaskId};
use crate::sched::worker::{RuntimeInner, active_runtime_inner, current_task, park_current_task};
use crate::sync::bridge::{
    Interruption, SchedulerHooks, ScopeId, TaskId as SyncTaskId, TimerHandle, WaitResult,
    WaiterHandle, default_scheduler_hooks, register_scheduler_hooks,
};

/// High-bit namespace tag distinguishing green-thread `TaskId`s from fallback OS-thread `TaskId`s.
const GREEN_TASK_ID_BIT: u64 = 1u64 << 63;

/// High-bit namespace tag distinguishing `kqueue`-backed `TimerHandle`s from fallback `TimerWheel` handles.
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
    ancestor_cancelled: bool,
    targeted_interrupts: Vec<ScopeId>,
    next_waiter_gen: u64,
    active_waiter_gen: Option<u64>,
    woken_waiter_gen: Option<u64>,
    /// Active `sched::ParkStateMachine` wait generation while parked inside `park_waiter`.
    parked_sched_gen: Option<u64>,
}

impl GreenWaitState {
    fn new() -> Self {
        Self {
            ancestor_cancelled: false,
            targeted_interrupts: Vec::new(),
            next_waiter_gen: 0,
            active_waiter_gen: None,
            woken_waiter_gen: None,
            parked_sched_gen: None,
        }
    }

    fn sync_from_sched_park(&mut self, task: &Task) {
        if !self.ancestor_cancelled && task.park.has_unconditional_cancel() {
            self.ancestor_cancelled = true;
        }
        let sched_scope = task.park.targeted_cancel_scope();
        if sched_scope != 0 {
            let sid = ScopeId(sched_scope);
            if !self.targeted_interrupts.contains(&sid) {
                self.targeted_interrupts.push(sid);
            }
        }
    }

    fn interruption(&mut self, task: &Task, policy: WaitPolicy) -> Option<Interruption> {
        if !policy.wakes_on_cancel(task.park.is_cancel_masked()) {
            return None;
        }
        self.sync_from_sched_park(task);
        Interruption::pending(self.ancestor_cancelled, &self.targeted_interrupts, None)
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
    runtime: Weak<RuntimeInner>,
    state: Mutex<GreenWaitState>,
}

impl GreenTaskSlot {
    fn new(task: &Arc<Task>, runtime: &Arc<RuntimeInner>) -> Self {
        Self {
            task: Arc::downgrade(task),
            runtime: Arc::downgrade(runtime),
            state: Mutex::new(GreenWaitState::new()),
        }
    }
}

struct KqueueTimerEntry {
    poller: Weak<OsPoller>,
    token: TimerToken,
}

enum TimerEntryState {
    Arming,
    Armed(KqueueTimerEntry),
    FiredBeforeArmComplete,
}

/// Unified [`SchedulerHooks`] routing green-thread operations to `rt-sched` and
/// external OS-thread operations to the default OS-thread fallback.
pub struct GreenThreadSchedulerHooks {
    green_tasks: Mutex<HashMap<SyncTaskId, Arc<GreenTaskSlot>>>,
    next_kqueue_timer_id: AtomicU64,
    kqueue_timers: Mutex<HashMap<u64, TimerEntryState>>,
}

static GREEN_HOOKS: LazyLock<GreenThreadSchedulerHooks> =
    LazyLock::new(GreenThreadSchedulerHooks::new);

impl GreenThreadSchedulerHooks {
    fn new() -> Self {
        Self {
            green_tasks: Mutex::new(HashMap::new()),
            next_kqueue_timer_id: AtomicU64::new(1),
            kqueue_timers: Mutex::new(HashMap::new()),
        }
    }

    fn register_green_task<'a>(
        &self,
        task: &'a Arc<Task>,
        runtime: &Arc<RuntimeInner>,
    ) -> &'a Weak<GreenTaskSlot> {
        task.sync_registration.slot.get_or_init(|| {
            let mut map = self.green_tasks.lock().unwrap_or_else(|e| e.into_inner());
            let slot = map
                .entry(to_sync_task_id(task.id))
                .or_insert_with(|| Arc::new(GreenTaskSlot::new(task, runtime)));
            Arc::downgrade(slot)
        })
    }

    fn lookup_green_slot(&self, id: SyncTaskId) -> Option<Arc<GreenTaskSlot>> {
        let map = self.green_tasks.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&id).cloned()
    }

    fn remove_green_task(&self, id: SchedTaskId) {
        let sync_id = to_sync_task_id(id);
        let mut map = self.green_tasks.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&sync_id);
    }

    /// Returns `(sync_id, task, slot)` when called from inside an active green thread.
    fn current_green_context(&self) -> Option<(SyncTaskId, Arc<Task>, Arc<GreenTaskSlot>)> {
        let task = current_task()?;
        // Spawned children register before enqueue, roots on their first
        // call. Reuse that slot even if this task changed workers.
        let slot = match task.sync_registration.slot.get() {
            Some(registered) => registered,
            None => self.register_green_task(&task, &active_runtime_inner()?),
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

impl SchedulerHooks for GreenThreadSchedulerHooks {
    fn current_task_id(&self) -> SyncTaskId {
        if let Some((sync_id, _, _)) = self.current_green_context() {
            sync_id
        } else {
            default_scheduler_hooks().current_task_id()
        }
    }

    fn spawn_child_task(&self, work: Box<dyn FnOnce(SyncTaskId) + Send + 'static>) -> SyncTaskId {
        if let (Some(_), Some(rt)) = (current_task(), active_runtime_inner()) {
            let sched_id = SchedTaskId::next();
            let child_sync_id = to_sync_task_id(sched_id);
            let rt_for_reg = Arc::clone(&rt);

            let spawn_res = rt.spawn_task_with_id(
                sched_id,
                move || {
                    work(child_sync_id);
                },
                |task| {
                    // Register the child's bridge slot BEFORE the task is enqueued so
                    // immediate parent cancellation before first start always finds it.
                    self.register_green_task(task, &rt_for_reg);
                },
            );
            if let Err(err) = spawn_res {
                eprintln!("finch runtime fatal: failed to spawn green-thread child task: {err}");
                std::process::abort();
            }
            child_sync_id
        } else {
            default_scheduler_hooks().spawn_child_task(work)
        }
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
                if let Some(intr) = st.interruption(&task, policy) {
                    return WaitResult::Interrupted(intr);
                }
                if st.active_waiter_gen != Some(waiter.generation) {
                    return WaitResult::Woken;
                }

                // Transition `Running -> Parking(sched_gen)` while still holding `slot.state`
                // so any concurrent `wake_waiter` or `notify_task_interrupted` observes
                // `parked_sched_gen` and delivers `RecordedPending` / `EnqueueOnce`.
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
                        && let Some(rt) = slot.runtime.upgrade()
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

    fn wait_is_pending(&self, waiter: WaiterHandle) -> bool {
        if !is_green_task_id(waiter.task_id) {
            return default_scheduler_hooks().wait_is_pending(waiter);
        }
        let Some(slot) = self.lookup_green_slot(waiter.task_id) else {
            return false;
        };
        let Some(task) = slot.task.upgrade() else {
            return false;
        };
        let mut state = slot.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sync_from_sched_park(&task);
        state.active_waiter_gen == Some(waiter.generation)
            && state.woken_waiter_gen != Some(waiter.generation)
            && !state.ancestor_cancelled
            && state.targeted_interrupts.is_empty()
    }

    fn check_interruption(&self) -> Option<Interruption> {
        if let Some((_, task, slot)) = self.current_green_context() {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            st.interruption(&task, WaitPolicy::FollowMask)
        } else {
            default_scheduler_hooks().check_interruption()
        }
    }

    fn outer_interruption(&self, local: ScopeId) -> Option<Interruption> {
        if let Some((_, task, slot)) = self.current_green_context() {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            st.sync_from_sched_park(&task);
            Interruption::pending(st.ancestor_cancelled, &st.targeted_interrupts, Some(local))
        } else {
            default_scheduler_hooks().outer_interruption(local)
        }
    }

    fn consume_targeted_interrupt(&self, scope_id: ScopeId) -> bool {
        if let Some((_, task, slot)) = self.current_green_context() {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            let removed_bridge =
                if let Some(pos) = st.targeted_interrupts.iter().position(|&id| id == scope_id) {
                    st.targeted_interrupts.remove(pos);
                    true
                } else {
                    false
                };
            let removed_sched = task.park.consume_targeted_cancel(scope_id.0);
            removed_bridge || removed_sched
        } else {
            default_scheduler_hooks().consume_targeted_interrupt(scope_id)
        }
    }

    fn set_cancel_masked(&self, masked: bool) -> bool {
        if let Some(task) = current_task() {
            task.park.set_cancel_masked(masked)
        } else {
            default_scheduler_hooks().set_cancel_masked(masked)
        }
    }

    fn is_cancel_masked(&self) -> bool {
        if let Some(task) = current_task() {
            task.park.is_cancel_masked()
        } else {
            default_scheduler_hooks().is_cancel_masked()
        }
    }

    fn notify_task_interrupted(&self, task_id: SyncTaskId, cause: Interruption) {
        if !is_green_task_id(task_id) {
            default_scheduler_hooks().notify_task_interrupted(task_id, cause);
            return;
        }

        let Some(slot) = self.lookup_green_slot(task_id) else {
            return;
        };

        let mut to_enqueue: Option<(Arc<RuntimeInner>, Arc<Task>)> = None;
        {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            let sched_scope_id = match cause {
                Interruption::Cancelled => {
                    st.ancestor_cancelled = true;
                    0
                }
                Interruption::Targeted(scope_id) => {
                    if !st.targeted_interrupts.contains(&scope_id) {
                        st.targeted_interrupts.push(scope_id);
                    }
                    scope_id.0
                }
            };

            if let Some(task) = slot.task.upgrade() {
                // Propagate into `task.park` so BOTH `park_waiter` waits AND direct
                // `kqueue` waits (`Socket::read`, `sleep_current_task`) wake immediately!
                let decision = task.park.request_cancel(sched_scope_id);
                if decision == WakeDecision::EnqueueOnce
                    && let Some(rt) = slot.runtime.upgrade()
                {
                    to_enqueue = Some((rt, task));
                }
            }
        }

        if let Some((rt, task)) = to_enqueue {
            rt.enqueue_task(task);
        }
    }

    fn schedule_timer(
        &self,
        deadline_ns: u64,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> TimerHandle {
        if let (Some(_), Some(rt)) = (current_task(), active_runtime_inner()) {
            let now = self.now_ns();
            let dur = Duration::from_nanos(deadline_ns.saturating_sub(now));
            let key = self.next_kqueue_timer_id.fetch_add(1, Ordering::Relaxed);
            let handle = TimerHandle(key | KQUEUE_TIMER_BIT);

            self.kqueue_timers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, TimerEntryState::Arming);

            let wrapped_cb: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
                {
                    let mut timers = GREEN_HOOKS
                        .kqueue_timers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    match timers.get(&key) {
                        Some(TimerEntryState::Arming) => {
                            timers.insert(key, TimerEntryState::FiredBeforeArmComplete);
                        }
                        _ => {
                            timers.remove(&key);
                        }
                    }
                }
                callback();
            });

            match rt.poller.schedule_callback_timer(dur, wrapped_cb) {
                Ok(token) => {
                    let mut timers = self.kqueue_timers.lock().unwrap_or_else(|e| e.into_inner());
                    match timers.get(&key) {
                        Some(TimerEntryState::Arming) => {
                            timers.insert(
                                key,
                                TimerEntryState::Armed(KqueueTimerEntry {
                                    poller: Arc::downgrade(&rt.poller),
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
                    self.kqueue_timers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&key);
                }
            }
            return handle;
        }
        default_scheduler_hooks().schedule_timer(deadline_ns, callback)
    }

    fn cancel_timer(&self, handle: TimerHandle) {
        if !is_kqueue_timer(handle) {
            default_scheduler_hooks().cancel_timer(handle);
            return;
        }
        let key = handle.0 & !KQUEUE_TIMER_BIT;
        let entry = self
            .kqueue_timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        if let Some(TimerEntryState::Armed(entry)) = entry
            && let Some(poller) = entry.poller.upgrade()
        {
            poller.cancel_timer(entry.token);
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
