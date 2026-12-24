//! Execution permit accounting, worker state machine, and `sysmon` background monitor
//! (`guide/src/green-threads.md`).
//!
//! `sysmon` performs two jobs without requiring cooperation from stuck workers:
//! 1. **Fairness**: flags tasks running longer than `fairness_quantum` (~10 ms default)
//!    for their current `dispatch_epoch` so `rt_poll_check` yields cooperatively.
//! 2. **Blocking foreign-call recovery**: atomically transitions
//!    `InForeign(g) -> HandedOff(g)` after `foreign_handoff_threshold`, drains the
//!    blocked worker's stealable local lane to the global queue, transfers its execution
//!    permit once (conserving `available + in_use == total_permits`), and wakes/spawns
//!    a spare worker so timers, `kqueue` sockets, and queued tasks keep making progress.

use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::sched::task::{Task, TaskId};

/// Runtime tuning parameters for workers, permits, `sysmon`, and the blocking pool.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Number of execution permits and initial OS workers. Zero selects one.
    pub worker_permits: usize,
    /// Maximum additional spare OS workers spawned to compensate for handed-off foreign calls.
    pub max_spare_workers: usize,
    /// Cooperative fairness time slice before `sysmon` flags a running task to yield.
    pub fairness_quantum: Duration,
    /// Duration in direct foreign code before `sysmon` hands off the worker's execution permit.
    pub foreign_handoff_threshold: Duration,
    /// Interval between `sysmon` scans while a worker needs monitoring.
    pub sysmon_tick: Duration,
    /// Maximum OS threads in the bounded `BlockingPool`.
    pub blocking_pool_threads: usize,
    /// Maximum queued jobs in the bounded `BlockingPool`.
    pub blocking_pool_queue: usize,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .max(1);
        Self {
            worker_permits: cpus,
            max_spare_workers: (cpus * 4).max(8),
            fairness_quantum: Duration::from_millis(10),
            foreign_handoff_threshold: Duration::from_millis(10),
            sysmon_tick: Duration::from_millis(2),
            blocking_pool_threads: (cpus * 2).clamp(4, 32),
            blocking_pool_queue: 256,
        }
    }
}

/// The monitor needs a clock only while a worker is executing a task or
/// holding a permit across a native call. Arm the notification *before*
/// reading the worker registry and the individual control records. A worker
/// publishes Running under its control lock before checking `armed`, so the
/// scan sees that state or the worker sees the arm (or both).
#[derive(Default)]
pub(super) struct Monitor {
    armed: AtomicBool,
    lock: Mutex<()>,
    cv: Condvar,
}

impl Monitor {
    pub(super) fn begin_scan(&self) {
        self.armed.store(true, Ordering::Release);
    }

    pub(super) fn worker_started(&self) {
        if self.armed.load(Ordering::Acquire) {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.armed.swap(false, Ordering::AcqRel) {
                self.cv.notify_one();
            }
        }
    }

    pub(super) fn wait(&self, active: bool, tick: Duration, shutdown: &AtomicBool) {
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if active {
            self.armed.store(false, Ordering::Release);
        }
        while self.armed.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        // Coalesce short dispatches into a single tick. Interrupt the tick
        // immediately on shutdown even for a long configured interval.
        let _wait = self
            .cv
            .wait_timeout_while(guard, tick, |()| !shutdown.load(Ordering::Acquire))
            .unwrap_or_else(|e| e.into_inner());
    }

    pub(super) fn wake_for_shutdown(&self) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_one();
    }
}

/// Snapshot of execution permit conservation and handoff telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermitStats {
    pub total_permits: usize,
    pub available_permits: usize,
    pub in_use_permits: usize,
    pub waiting_for_permit: usize,
    pub handoff_count: usize,
    pub permit_wait_count: usize,
}

struct PermitWaiter {
    granted: Mutex<bool>,
    cv: Condvar,
}

struct PermitInner {
    total: usize,
    available: usize,
    in_use: usize,
    waiters: VecDeque<Arc<PermitWaiter>>,
}

/// Fair execution-permit pool enforcing `available + in_use == total_permits` at every step.
pub struct PermitPool {
    inner: Mutex<PermitInner>,
    /// Copies of the counts in `inner`, written under its lock. Workers read
    /// them at every dispatch and before they sleep.
    available: AtomicUsize,
    waiting: AtomicUsize,
    handoff_count: AtomicUsize,
    permit_wait_count: AtomicUsize,
}

/// Publishes the counts at the end of every change.
struct PermitGuard<'a> {
    pool: &'a PermitPool,
    inner: MutexGuard<'a, PermitInner>,
}

impl Deref for PermitGuard<'_> {
    type Target = PermitInner;

    fn deref(&self) -> &PermitInner {
        &self.inner
    }
}

impl DerefMut for PermitGuard<'_> {
    fn deref_mut(&mut self) -> &mut PermitInner {
        &mut self.inner
    }
}

impl Drop for PermitGuard<'_> {
    fn drop(&mut self) {
        // Reads change nothing and leave the shared words alone.
        let publish = |word: &AtomicUsize, now: usize| {
            if word.load(Ordering::Relaxed) != now {
                word.store(now, Ordering::SeqCst);
            }
        };
        publish(&self.pool.available, self.inner.available);
        publish(&self.pool.waiting, self.inner.waiters.len());
    }
}

impl PermitPool {
    /// Creates a new pool with `total_permits` (minimum `1`).
    pub fn new(total_permits: usize) -> Self {
        let total = total_permits.max(1);
        Self {
            inner: Mutex::new(PermitInner {
                total,
                available: total,
                in_use: 0,
                waiters: VecDeque::new(),
            }),
            available: AtomicUsize::new(total),
            waiting: AtomicUsize::new(0),
            handoff_count: AtomicUsize::new(0),
            permit_wait_count: AtomicUsize::new(0),
        }
    }

    fn lock(&self) -> PermitGuard<'_> {
        PermitGuard {
            pool: self,
            inner: self.inner.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

    /// Permits that nobody holds. A worker that publishes work or a permit
    /// and one that is about to sleep read this in one global order.
    pub(crate) fn available(&self) -> usize {
        self.available.load(Ordering::SeqCst)
    }

    pub(crate) fn handoffs(&self) -> usize {
        self.handoff_count.load(Ordering::Acquire)
    }

    /// Attempts to immediately acquire a permit if available and no returning pinned
    /// worker is waiting ahead in the fair queue.
    pub fn try_acquire(&self) -> bool {
        let mut inner = self.lock();
        if inner.available > 0 && inner.waiters.is_empty() {
            inner.available -= 1;
            inner.in_use += 1;
            debug_assert_eq!(inner.available + inner.in_use, inner.total);
            true
        } else {
            false
        }
    }

    /// Fairly acquires a permit in FIFO order (used by `HandedOff -> WaitingForPermit`
    /// workers returning from a handed-off foreign call, or pinned workers with pending work).
    ///
    /// Returns `true` if a permit was acquired, or `false` if aborted due to `shutdown`.
    pub fn acquire_fair(&self, shutdown: &AtomicBool) -> bool {
        let waiter = {
            let mut inner = self.lock();
            if inner.available > 0 && inner.waiters.is_empty() {
                inner.available -= 1;
                inner.in_use += 1;
                debug_assert_eq!(inner.available + inner.in_use, inner.total);
                return true;
            }
            if shutdown.load(Ordering::Acquire) {
                return false;
            }
            let w = Arc::new(PermitWaiter {
                granted: Mutex::new(false),
                cv: Condvar::new(),
            });
            inner.waiters.push_back(Arc::clone(&w));
            self.permit_wait_count.fetch_add(1, Ordering::Relaxed);
            w
        };

        let mut granted = waiter.granted.lock().unwrap_or_else(|e| e.into_inner());
        while !*granted && !shutdown.load(Ordering::Acquire) {
            granted = waiter.cv.wait(granted).unwrap_or_else(|e| e.into_inner());
        }
        if *granted {
            return true;
        }
        drop(granted);

        // Shutdown interrupted wait: check under pool lock whether a permit was transferred
        // concurrently so we never leak a permit!
        let mut inner = self.lock();
        let already_granted = *waiter.granted.lock().unwrap_or_else(|e| e.into_inner());
        if already_granted {
            // Release the transferred permit cleanly back to the pool.
            inner.in_use -= 1;
            inner.available += 1;
            debug_assert_eq!(inner.available + inner.in_use, inner.total);
            false
        } else {
            inner.waiters.retain(|w| !Arc::ptr_eq(w, &waiter));
            false
        }
    }

    /// Releases one held execution permit, directly transferring it to the oldest
    /// `WaitingForPermit` waiter if any exist.
    ///
    /// Returns `true` if the permit was transferred directly to a waiter, or `false`
    /// if returned to `available`.
    pub fn release(&self) -> bool {
        let transferred = {
            let mut inner = self.lock();
            assert!(
                inner.in_use > 0,
                "permit pool underflow: release called with in_use == 0"
            );
            if let Some(front) = inner.waiters.pop_front() {
                // Publish the grant before releasing the pool lock. A waiter
                // cancelling during shutdown must find itself queued or see
                // a grant that it can return to the pool.
                *front.granted.lock().unwrap_or_else(|e| e.into_inner()) = true;
                // Direct transfer keeps `in_use` unchanged and preserves `available + in_use == total`.
                debug_assert_eq!(inner.available + inner.in_use, inner.total);
                Some(front)
            } else {
                inner.in_use -= 1;
                inner.available += 1;
                debug_assert_eq!(inner.available + inner.in_use, inner.total);
                None
            }
        };

        if let Some(waiter) = transferred {
            waiter.cv.notify_one();
            true
        } else {
            false
        }
    }

    /// Records a `sysmon` foreign handoff and releases the stuck worker's permit once.
    pub fn release_from_handoff(&self) -> bool {
        self.handoff_count.fetch_add(1, Ordering::AcqRel);
        self.release()
    }

    /// Returns `true` if any returning worker is currently waiting for a permit.
    pub fn has_waiters(&self) -> bool {
        self.waiting.load(Ordering::SeqCst) != 0
    }

    /// Wakes all waiters so they can observe a `shutdown` flag promptly.
    pub fn notify_all_waiters(&self) {
        let waiters: Vec<_> = {
            let inner = self.lock();
            inner.waiters.iter().cloned().collect()
        };
        for w in waiters {
            // Pair with the check before wait so shutdown cannot slip
            // between the check and registration on the condition variable.
            let _guard = w.granted.lock().unwrap_or_else(|e| e.into_inner());
            w.cv.notify_all();
        }
    }

    /// Returns a consistent snapshot of permit accounting and handoff telemetry.
    pub fn stats(&self) -> PermitStats {
        let inner = self.lock();
        debug_assert_eq!(inner.available + inner.in_use, inner.total);
        PermitStats {
            total_permits: inner.total,
            available_permits: inner.available,
            in_use_permits: inner.in_use,
            waiting_for_permit: inner.waiters.len(),
            handoff_count: self.handoff_count.load(Ordering::Acquire),
            permit_wait_count: self.permit_wait_count.load(Ordering::Acquire),
        }
    }
}

/// Lifecycle state of an OS worker (`guide/src/green-threads.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerState {
    /// Parked without an execution permit waiting for runnable work.
    Idle,
    /// Executing a Finch green thread with an active permit.
    Running {
        task_id: TaskId,
        task_epoch: u64,
        started_at: Instant,
    },
    /// Executing direct native code (`rt_ffi_call`) while still holding its permit.
    InForeign {
        foreign_gen: u64,
        task_id: TaskId,
        entered_at: Instant,
    },
    /// Still inside direct native code after `sysmon` handed off its execution permit.
    HandedOff { foreign_gen: u64, task_id: TaskId },
    /// Returned from a handed-off foreign call; reacquiring a permit fairly before resuming Finch.
    WaitingForPermit { foreign_gen: u64, task_id: TaskId },
    /// Worker loop has exited during runtime shutdown.
    Shutdown,
}

/// Per-worker synchronized control record observed by both the worker and `sysmon`.
pub struct WorkerControl {
    pub state: WorkerState,
    pub foreign_gen: u64,
    pub current_task: Option<Arc<Task>>,
    pub total_foreign_time: Duration,
    pub handoff_count: usize,
}

impl WorkerControl {
    pub fn new() -> Self {
        Self {
            state: WorkerState::Idle,
            foreign_gen: 0,
            current_task: None,
            total_foreign_time: Duration::ZERO,
            handoff_count: 0,
        }
    }
}

impl Default for WorkerControl {
    fn default() -> Self {
        Self::new()
    }
}

/// Diagnostic snapshot of one worker for stall/task dumps (`guide/src/green-threads.md`).
#[derive(Debug, Clone)]
pub struct WorkerDump {
    pub worker_index: usize,
    pub state: WorkerState,
    pub stealable_len: usize,
    pub pinned_len: usize,
    pub handoff_count: usize,
    pub total_foreign_time: Duration,
}

/// Diagnostic snapshot of the entire runtime scheduler.
#[derive(Debug, Clone)]
pub struct RuntimeDump {
    pub permits: PermitStats,
    pub global_stealable_len: usize,
    pub live_tasks: usize,
    pub workers: Vec<WorkerDump>,
}

/// Background monitor thread driving cooperative fairness yields and
/// `InForeign(g) -> HandedOff(g)` execution-permit recovery.
pub(super) fn sysmon_loop(runtime: &Arc<crate::sched::worker::RuntimeInner>) {
    let tick = runtime.config.sysmon_tick;
    let fairness_quantum = runtime.config.fairness_quantum;
    let handoff_threshold = runtime.config.foreign_handoff_threshold;

    while !runtime.is_shutdown() {
        runtime.monitor().begin_scan();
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
                    // Ensure timers and reactor sockets stay active independently of the stuck worker.
                    runtime.poller.wake();
                }
            }
        }
        runtime.wait_monitor(active, tick);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_dispatch_after_an_idle_scan_is_remembered_until_the_next_tick() {
        let monitor = Monitor::default();
        monitor.begin_scan();
        assert!(monitor.armed.load(Ordering::Acquire));
        monitor.worker_started();
        monitor.worker_started();
        assert!(!monitor.armed.load(Ordering::Acquire));
        monitor.begin_scan();
        assert!(monitor.armed.load(Ordering::Acquire));
    }

    #[test]
    fn shutdown_and_permit_transfer_never_lose_a_grant() {
        let iterations = if cfg!(miri) { 2 } else { 64 };
        for _ in 0..iterations {
            let pool = PermitPool::new(1);
            let shutdown = AtomicBool::new(false);
            assert!(pool.try_acquire());
            std::thread::scope(|s| {
                s.spawn(|| {
                    if pool.acquire_fair(&shutdown) {
                        pool.release();
                    }
                });
                while !pool.has_waiters() {
                    std::thread::yield_now();
                }
                s.spawn(|| {
                    shutdown.store(true, Ordering::Release);
                    pool.notify_all_waiters();
                });
                pool.release();
            });
            let stats = pool.stats();
            assert_eq!(stats.waiting_for_permit, 0);
            assert_eq!(stats.available_permits, 1);
            assert_eq!(stats.in_use_permits, 0);
        }
    }

    #[test]
    fn shutdown_wakes_a_queued_worker_before_the_permit_is_released() {
        let pool = PermitPool::new(1);
        let shutdown = AtomicBool::new(false);
        assert!(pool.try_acquire());
        std::thread::scope(|s| {
            let waiter = s.spawn(|| pool.acquire_fair(&shutdown));
            while !pool.has_waiters() {
                std::thread::yield_now();
            }
            shutdown.store(true, Ordering::Release);
            pool.notify_all_waiters();
            assert!(!waiter.join().unwrap());
        });
        assert!(!pool.release());
        assert_eq!(pool.stats().available_permits, 1);
    }

    #[test]
    fn permit_pool_recovers_from_poisoned_mutex() {
        let pool = Arc::new(PermitPool::new(2));
        let p2 = Arc::clone(&pool);
        let _ = std::thread::spawn(move || {
            let _g = p2.inner.lock().unwrap();
            panic!("poison permit pool");
        })
        .join();
        assert!(pool.inner.is_poisoned());

        assert!(pool.try_acquire());
        let stats = pool.stats();
        assert_eq!(stats.in_use_permits, 1);
        assert_eq!(stats.available_permits, 1);
        assert!(!pool.has_waiters());
        assert!(!pool.release());
        assert_eq!(pool.stats().available_permits, 2);
    }
}
