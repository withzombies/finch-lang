//! Bounded OS thread pool for declared blocking FFI and disk/file operations
//! (`guide/src/green-threads.md`, `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).
//!
//! Key safety & ownership invariants:
//! - Bounded worker thread count and bounded pending queue capacity (no unbounded thread explosion).
//! - Every queued job owns its input buffers/closures inside an `Arc` state record until native
//!   execution actually completes, even if the waiting green thread cancels early!
//! - A job cancelled *before* dispatch is skipped and destroyed exactly once without running.
//! - A job cancelled *after* dispatch runs to completion on the pool worker, which then drops the
//!   owned inputs and any unclaimed result exactly once.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use crate::sched::park::{WakeDecision, WakeReason};
use crate::sched::poller::EnqueueCallback;
use crate::sched::task::Task;
use crate::sync::bridge::try_callback;

pub(crate) const JOB_QUEUED: u8 = 0;
const JOB_RUNNING: u8 = 1;
const JOB_COMPLETED: u8 = 2;
const JOB_CANCELLED_BEFORE_START: u8 = 3;

/// Dispatch and abandonment compete for the same pending job. Only its
/// winner may own the closure (run it, or drop it without dispatch).
pub(crate) fn claim_pending(state: &AtomicU8, dispatch: bool) -> bool {
    let next = if dispatch {
        JOB_RUNNING
    } else {
        JOB_CANCELLED_BEFORE_START
    };
    state
        .compare_exchange(JOB_QUEUED, next, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// Errors returned when submitting or awaiting a blocking pool job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockingError {
    /// The bounded queue is full, or others already wait in line for a place.
    /// Only a caller that cannot wait gets this answer.
    QueueFull,
    /// Pool has shut down.
    ShutDown,
    /// Calling task was cancelled while waiting for the blocking job.
    Cancelled,
    /// The limit of the call passed first.
    TimedOut,
    /// The system started no thread and the pool has none that could do the job.
    NoThread,
    /// The job ended without a result, because it panicked.
    Failed,
}

struct JobWaiter {
    task: Arc<Task>,
    wait_gen: u64,
    on_enqueue: EnqueueCallback,
}

impl JobWaiter {
    fn wake(self) {
        if self.task.park.wake(self.wait_gen, WakeReason::Ready) == WakeDecision::EnqueueOnce {
            (self.on_enqueue)(self.task);
        }
    }
}

struct JobCompletion<T> {
    result: Option<T>,
    done: bool,
    waiter: Option<JobWaiter>,
}

/// Shared handle to an in-flight or queued blocking job.
pub struct BlockingJobHandle<T: Send + 'static> {
    ticket: Option<u64>,
    state: AtomicU8,
    completion: Mutex<JobCompletion<T>>,
    cv: Condvar,
}

impl<T: Send + 'static> BlockingJobHandle<T> {
    pub(crate) fn new(ticket: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            ticket,
            state: AtomicU8::new(JOB_QUEUED),
            completion: Mutex::new(JobCompletion {
                result: None,
                done: false,
                waiter: None,
            }),
            cv: Condvar::new(),
        })
    }

    /// Attempts to cancel the job *before* a pool worker dispatches it.
    ///
    /// Returns `true` if cancelled before start (the native closure will NOT execute);
    /// returns `false` if the pool worker already began running or finished it.
    pub fn try_cancel_before_start(&self) -> bool {
        claim_pending(&self.state, false)
    }

    /// Returns `true` if the job finished running on a pool worker.
    pub fn is_completed(&self) -> bool {
        self.state.load(Ordering::Acquire) == JOB_COMPLETED
    }

    /// Registers a green-thread waiter to be woken when the job finishes.
    ///
    /// Returns `true` if the job already completed (caller should NOT park).
    pub fn register_task_waiter(
        &self,
        task: Arc<Task>,
        wait_gen: u64,
        on_enqueue: EnqueueCallback,
    ) -> bool {
        let mut comp = self.completion.lock().unwrap_or_else(|e| e.into_inner());
        if comp.done {
            return true;
        }
        comp.waiter = Some(JobWaiter {
            task,
            wait_gen,
            on_enqueue,
        });
        false
    }

    /// Clears a previously registered green-thread waiter (e.g. on cancellation).
    pub fn clear_task_waiter(&self) {
        let mut comp = self.completion.lock().unwrap_or_else(|e| e.into_inner());
        comp.waiter = None;
    }

    /// Poll a single-consumer job without racing completion publication.
    /// The inner None means native execution ended without a value.
    pub(crate) fn try_take_completion(&self) -> Option<Option<T>> {
        let mut comp = self.completion.lock().unwrap_or_else(|e| e.into_inner());
        comp.done.then(|| comp.result.take())
    }

    /// Takes the produced result if completed; returns `None` if not yet finished or already taken.
    pub fn take_result(&self) -> Option<T> {
        self.completion
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .result
            .take()
    }

    /// Blocks an OS thread until the job completes and takes its result.
    /// Returns `None` after cancellation before dispatch, an unwinding Rust
    /// panic in the job, or a previous caller taking the result. Panics are
    /// reported by the Rust panic hook and are not rethrown on the waiter.
    pub fn wait_blocking(&self) -> Option<T> {
        let mut comp = self.completion.lock().unwrap_or_else(|e| e.into_inner());
        while !comp.done {
            comp = self.cv.wait(comp).unwrap_or_else(|e| e.into_inner());
        }
        comp.result.take()
    }

    pub(crate) fn finish(&self, value: Option<T>) {
        self.state.store(JOB_COMPLETED, Ordering::Release);
        let waiter = {
            let mut comp = self.completion.lock().unwrap_or_else(|e| e.into_inner());
            comp.result = value;
            comp.done = true;
            self.cv.notify_all();
            comp.waiter.take()
        };
        if let Some(w) = waiter {
            w.wake();
        }
    }
}

/// Count a worker from dequeue until just before completion is published.
/// Counting only inside the user closure could hide a dispatched job from
/// a concurrent submitter and strand two mutually dependent jobs.
pub(crate) struct Dispatch<'a>(&'a AtomicUsize);

impl<'a> Dispatch<'a> {
    pub(crate) fn new(active: &'a AtomicUsize) -> Self {
        active.fetch_add(1, Ordering::AcqRel);
        Self(active)
    }
}

impl Drop for Dispatch<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Decide before adding the next job. Queued jobs already have first
/// claim on idle workers. Avoid summing potentially large caller limits.
pub(crate) fn needs_worker(workers: usize, active: usize, queued: usize, limit: usize) -> bool {
    workers < limit && queued >= workers.saturating_sub(active)
}

type BoxedJob = Box<dyn FnOnce(Option<Dispatch<'_>>) + Send + 'static>;

struct QueuedJob {
    ticket: Option<u64>,
    run: BoxedJob,
}

// Only stack-independent wait registrations live here. Jobs and input
// buffers are built after admission. The head owns the next vacancy,
// including while resuming from a wake. Abandonment hands it forward.
pub(crate) struct Admissions<W> {
    next_ticket: u64,
    entries: VecDeque<(u64, Option<W>)>,
}

impl<W> Admissions<W> {
    pub(crate) fn new() -> Self {
        Self {
            next_ticket: 1,
            entries: VecDeque::new(),
        }
    }

    pub(crate) fn allocate_ticket(&mut self) -> u64 {
        let ticket = self.next_ticket;
        self.next_ticket = self.next_ticket.wrapping_add(1);
        ticket
    }

    pub(crate) fn push(&mut self) -> u64 {
        let ticket = self.allocate_ticket();
        self.entries.push_back((ticket, None));
        ticket
    }

    /// A new ticket stands at the end and a granted one at the front. Search
    /// from both sides, so that a long line costs neither of them a full scan.
    fn position(&self, ticket: &u64) -> Option<usize> {
        let is = |i: &usize| self.entries.get(*i).is_some_and(|(key, _)| *key == *ticket);
        let last = self.entries.len().checked_sub(1)?;
        (0..=last / 2).find_map(|i| [i, last - i].into_iter().find(is))
    }

    pub(crate) fn owns(&self, ticket: Option<&u64>) -> bool {
        match (ticket, self.entries.front()) {
            (Some(key), Some((head, _))) => *key == *head,
            (None, None) => true,
            _ => false,
        }
    }

    pub(crate) fn register(&mut self, ticket: &u64, waiter: Option<W>) {
        if let Some((_, slot)) = self.position(ticket).and_then(|i| self.entries.get_mut(i)) {
            *slot = waiter;
        }
    }

    pub(crate) fn remove(&mut self, ticket: &u64) {
        if let Some(i) = self.position(ticket) {
            self.entries.remove(i);
        }
    }

    pub(crate) fn notify_head(&mut self, available: bool) -> Option<W> {
        if !available {
            return None;
        }
        self.entries
            .front_mut()
            .and_then(|(_, waiter)| waiter.take())
    }
}

struct PoolQueue {
    jobs: VecDeque<QueuedJob>,
    workers: Vec<JoinHandle<()>>,
    waiting: Admissions<JobWaiter>,
    shutdown: bool,
    max_queue: usize,
}

impl PoolQueue {
    fn next_waiter(&mut self) -> Option<JobWaiter> {
        self.waiting.notify_head(self.jobs.len() < self.max_queue)
    }
}

/// A pending submitter claims space in FIFO order. Drop covers timeout,
/// cancellation after a grant and errors from timer registration.
pub(crate) struct Admission<'a> {
    pool: &'a BlockingPool,
    ticket: u64,
}

impl Admission<'_> {
    pub(crate) fn ready(&self) -> bool {
        let q = self.pool.queue.0.lock().unwrap_or_else(|e| e.into_inner());
        q.shutdown || (q.jobs.len() < q.max_queue && q.waiting.owns(Some(&self.ticket)))
    }

    pub(crate) fn register_task_waiter(
        &self,
        task: Arc<Task>,
        wait_gen: u64,
        on_enqueue: EnqueueCallback,
    ) -> bool {
        let mut q = self.pool.queue.0.lock().unwrap_or_else(|e| e.into_inner());
        if q.shutdown || (q.jobs.len() < q.max_queue && q.waiting.owns(Some(&self.ticket))) {
            return true;
        }
        q.waiting.register(
            &self.ticket,
            Some(JobWaiter {
                task,
                wait_gen,
                on_enqueue,
            }),
        );
        false
    }

    pub(crate) fn clear_task_waiter(&self) {
        let mut q = self.pool.queue.0.lock().unwrap_or_else(|e| e.into_inner());
        q.waiting.register(&self.ticket, None);
    }

    pub(crate) fn submit<T, F>(self, job: F) -> Result<Arc<BlockingJobHandle<T>>, BlockingError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.pool.submit_inner(job, Some(self.ticket), true)
    }
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        let wake = {
            let mut q = self.pool.queue.0.lock().unwrap_or_else(|e| e.into_inner());
            q.waiting.remove(&self.ticket);
            q.next_waiter()
        };
        if let Some(waiter) = wake {
            waiter.wake();
        }
    }
}

/// Bounded thread pool for blocking foreign calls and filesystem operations.
pub struct BlockingPool {
    queue: Arc<(Mutex<PoolQueue>, Condvar)>,
    max_threads: usize,
    active_jobs: Arc<AtomicUsize>,
    completed_jobs: Arc<AtomicUsize>,
    skipped_cancelled_jobs: Arc<AtomicUsize>,
}

impl BlockingPool {
    /// Creates a bounded blocking pool with `max_threads` OS workers and `max_queue` capacity.
    pub fn new(max_threads: usize, max_queue: usize) -> Self {
        let max_threads = max_threads.max(1);
        let max_queue = max_queue.max(1);
        let queue = Arc::new((
            Mutex::new(PoolQueue {
                jobs: VecDeque::with_capacity(max_queue.min(64)),
                workers: Vec::new(),
                waiting: Admissions::new(),
                shutdown: false,
                max_queue,
            }),
            Condvar::new(),
        ));
        let active_jobs = Arc::new(AtomicUsize::new(0));
        let completed_jobs = Arc::new(AtomicUsize::new(0));
        let skipped_cancelled_jobs = Arc::new(AtomicUsize::new(0));

        Self {
            queue,
            max_threads,
            active_jobs,
            completed_jobs,
            skipped_cancelled_jobs,
        }
    }

    /// Submits an owned blocking closure to the bounded pool.
    ///
    /// Lazily spawns OS worker threads up to `max_threads`. Returns `Err(BlockingError::QueueFull)`
    /// if the pending queue is saturated, or `Err(BlockingError::ShutDown)` after shutdown.
    pub fn submit<T, F>(&self, job: F) -> Result<Arc<BlockingJobHandle<T>>, BlockingError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.submit_inner(job, None, false)
    }

    /// Like `submit`, for a job that `cancel_queued` can take back.
    pub(crate) fn submit_revocable<T, F>(
        &self,
        job: F,
    ) -> Result<Arc<BlockingJobHandle<T>>, BlockingError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let ticket = self
            .queue
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiting
            .allocate_ticket();
        self.submit_inner(job, Some(ticket), false)
    }

    pub(crate) fn admission(&self) -> Admission<'_> {
        let ticket = self
            .queue
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiting
            .push();
        Admission { pool: self, ticket }
    }

    /// Drop a job that has not started on this task and give its place to the
    /// next in line. The job must own everything that it uses.
    pub(crate) fn cancel_queued<T: Send + 'static>(&self, handle: &BlockingJobHandle<T>) {
        if handle.ticket.is_some() && handle.try_cancel_before_start() {
            self.remove_cancelled(handle);
        }
    }

    /// The second half of `cancel_queued`, after the caller cancelled the job.
    pub(crate) fn remove_cancelled<T: Send + 'static>(&self, handle: &BlockingJobHandle<T>) {
        let Some(ticket) = handle.ticket else { return };
        let (cancelled, wake) = {
            let mut q = self.queue.0.lock().unwrap_or_else(|e| e.into_inner());
            let index = q.jobs.iter().position(|entry| entry.ticket == Some(ticket));
            (index.and_then(|i| q.jobs.remove(i)), q.next_waiter())
        };
        if let Some(waiter) = wake {
            waiter.wake();
        }
        // The dispatch CAS lost. The normal cancellation branch drops
        // the arguments and closes completion exactly once. If a worker
        // already dequeued it, the worker runs that branch instead.
        if let Some(entry) = cancelled {
            (entry.run)(None);
        }
    }

    fn submit_inner<T, F>(
        &self,
        job: F,
        ticket: Option<u64>,
        in_line: bool,
    ) -> Result<Arc<BlockingJobHandle<T>>, BlockingError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let handle = BlockingJobHandle::<T>::new(ticket);
        let handle_for_worker = Arc::clone(&handle);
        let completed_counter = Arc::clone(&self.completed_jobs);
        let skipped_counter = Arc::clone(&self.skipped_cancelled_jobs);

        let boxed: BoxedJob = Box::new(move |dispatch| {
            // Atomically claim Queued -> Running. If cancelled before start, drop `job` once
            // without running it!
            if !claim_pending(&handle_for_worker.state, true) {
                skipped_counter.fetch_add(1, Ordering::Relaxed);
                // A cancelled capture may run its own destructor. Finish
                // the cancellation even if that destructor unwinds.
                let _ = try_callback(|| drop(job));
                drop(dispatch);
                handle_for_worker.finish(None);
                return;
            }

            let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            drop(dispatch);
            completed_counter.fetch_add(1, Ordering::Relaxed);

            // Publish completion before releasing the payload. A final
            // release can run user code and must leave the worker available
            // for the next job, even when the caller abandoned its handle.
            match output {
                Ok(value) => {
                    handle_for_worker.finish(Some(value));
                    let _ = try_callback(|| drop(handle_for_worker));
                }
                Err(payload) => {
                    handle_for_worker.finish(None);
                    let _ = try_callback(|| drop(payload));
                }
            }
        });

        {
            let (lock, cv) = &*self.queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            if q.shutdown {
                return Err(BlockingError::ShutDown);
            }
            if q.jobs.len() >= q.max_queue || !q.waiting.owns(ticket.as_ref().filter(|_| in_line)) {
                return Err(BlockingError::QueueFull);
            }
            // Register the handle under the same lock as dequeue and
            // shutdown. A failed first start must never orphan a job.
            if needs_worker(
                q.workers.len(),
                self.active_jobs(),
                q.jobs.len(),
                self.max_threads,
            ) {
                // pthread_create can use more than a task's entire stack
                // (notably with Darwin's instrumentation). Only startup
                // uses the native stack. No green-thread wait runs there.
                match super::native::on_worker(|| self.spawn_worker(q.workers.len())) {
                    Ok(worker) => q.workers.push(worker),
                    Err(_) if q.workers.is_empty() => return Err(BlockingError::NoThread),
                    Err(_) => {} // The existing workers can still drain the queue.
                }
            }
            q.jobs.push_back(QueuedJob { ticket, run: boxed });
            cv.notify_one();
        }

        Ok(handle)
    }

    fn spawn_worker(&self, idx: usize) -> std::io::Result<JoinHandle<()>> {
        let active = Arc::clone(&self.active_jobs);
        let queue = Arc::clone(&self.queue);
        let builder = thread::Builder::new().name(format!("finch-blocking-{idx}"));
        builder.spawn(move || {
            let (lock, cv) = &*queue;
            loop {
                let (next_job, wake) = {
                    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while q.jobs.is_empty() && !q.shutdown {
                        q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                    let next = q.jobs.pop_front().map(|job| (job, Dispatch::new(&active)));
                    (next, q.next_waiter())
                };
                if let Some(waiter) = wake {
                    waiter.wake();
                }
                match next_job {
                    Some((job, dispatch)) => (job.run)(Some(dispatch)),
                    None => break,
                }
            }
        })
    }

    #[cfg(all(test, not(any(miri, kani))))]
    pub(crate) fn waiting_submitters(&self) -> usize {
        self.queue
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiting
            .entries
            .len()
    }

    #[cfg(test)]
    pub(crate) fn queued_jobs(&self) -> usize {
        self.queue
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .len()
    }

    /// Number of jobs currently executing on pool threads.
    pub fn active_jobs(&self) -> usize {
        self.active_jobs.load(Ordering::Acquire)
    }

    /// Total number of jobs executed to completion.
    pub fn completed_jobs(&self) -> usize {
        self.completed_jobs.load(Ordering::Acquire)
    }

    /// Total number of queued jobs cancelled before dispatch and skipped cleanly.
    pub fn skipped_cancelled_jobs(&self) -> usize {
        self.skipped_cancelled_jobs.load(Ordering::Acquire)
    }

    /// Shuts down the pool and joins all spawned blocking OS threads.
    pub fn shutdown(&self) {
        let (waiting, handles) = {
            let (lock, cv) = &*self.queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.shutdown = true;
            cv.notify_all();
            (
                std::mem::take(&mut q.waiting.entries),
                std::mem::take(&mut q.workers),
            )
        };
        for (_, waiter) in waiting {
            if let Some(waiter) = waiter {
                waiter.wake();
            }
        }
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for BlockingPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn serial_jobs_reuse_one_thread_even_when_the_pool_can_grow() {
        let pool = BlockingPool::new(8, 8);
        for n in 0..32 {
            let job = pool.submit(move || n).unwrap();
            assert_eq!(job.wait_blocking(), Some(n));
            assert_eq!(pool.active_jobs(), 0);
        }
        assert_eq!(pool.queue.0.lock().unwrap().workers.len(), 1);
        assert_eq!(pool.completed_jobs(), 32);
        pool.shutdown();
    }

    #[test]
    fn concurrent_jobs_grow_to_the_bound_before_reusing_workers() {
        use std::sync::mpsc;
        use std::time::Duration;

        fn receive<T>(receiver: &mpsc::Receiver<T>) -> T {
            if cfg!(miri) {
                // Miri detects deadlock directly. A timed wait on macOS
                // reads the host wall clock, which isolation forbids.
                receiver.recv().unwrap()
            } else {
                receiver.recv_timeout(Duration::from_secs(5)).unwrap()
            }
        }

        let pool = BlockingPool::new(3, 4);
        let (started, starts) = mpsc::channel();
        let mut jobs = Vec::new();
        for n in 0..3 {
            let (release, wait) = mpsc::channel();
            let send = started.clone();
            let job = pool
                .submit(move || {
                    send.send(n).unwrap();
                    receive(&wait);
                    n
                })
                .unwrap();
            jobs.push((job, release));
        }
        for _ in 0..3 {
            receive(&starts);
        }
        assert_eq!(pool.active_jobs(), 3);
        let queued = pool.submit(|| 99).unwrap();
        assert_eq!(pool.queued_jobs(), 1);
        for (n, (job, release)) in jobs.into_iter().enumerate() {
            release.send(()).unwrap();
            assert_eq!(job.wait_blocking(), Some(n));
        }
        assert_eq!(queued.wait_blocking(), Some(99));
        assert_eq!(pool.active_jobs(), 0);
        assert_eq!(pool.completed_jobs(), 4);
        pool.shutdown();
    }

    #[test]
    fn unwinding_cleanup_cannot_strand_a_cancelled_job_or_the_next_job() {
        use std::sync::{Weak, mpsc};

        struct PanicOnDrop(
            &'static str,
            Weak<BlockingPool>,
            mpsc::Sender<(&'static str, usize)>,
        );
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                // Reenter the queue to prove no pool lock spans the release.
                let Some(pool) = self.1.upgrade() else {
                    // A failed worker left the job in the queue at teardown.
                    return;
                };
                let remaining = pool.queued_jobs();
                self.2.send((self.0, remaining)).unwrap();
                panic!("unwinding {} cleanup", self.0);
            }
        }

        let pool = Arc::new(BlockingPool::new(1, 5));
        let (send, recv) = mpsc::channel();
        let witness = |name| PanicOnDrop(name, Arc::downgrade(&pool), send.clone());
        // Keep all later work queued until cancellation and abandonment commit.
        let (release, gate) = mpsc::channel();
        let first = pool.submit(move || gate.recv().unwrap()).unwrap();
        let capture = witness("cancelled");
        let cancelled = pool.submit(move || drop(capture)).unwrap();
        assert!(cancelled.try_cancel_before_start());
        let payload = witness("payload");
        let failed = pool
            .submit::<(), _>(move || std::panic::panic_any(payload))
            .unwrap();
        let result = witness("unclaimed");
        drop(pool.submit(move || result).unwrap());
        let last = pool.submit(|| 42).unwrap();

        release.send(()).unwrap();
        // Join before inspecting handles. A dead worker fails the test
        // without an unbounded wait for a missing completion.
        pool.shutdown();
        assert!(first.is_completed());
        assert!(cancelled.is_completed());
        assert!(failed.is_completed());
        assert!(last.is_completed());
        assert_eq!(cancelled.wait_blocking(), None);
        assert_eq!(failed.wait_blocking(), None);
        assert_eq!(last.wait_blocking(), Some(42));
        assert_eq!(pool.active_jobs(), 0);
        assert_eq!(pool.skipped_cancelled_jobs(), 1);
        assert_eq!(pool.completed_jobs(), 4);
        assert_eq!(
            recv.try_iter().collect::<Vec<_>>(),
            [("cancelled", 3), ("payload", 2), ("unclaimed", 1)]
        );
    }

    #[test]
    fn cancels_queued_job_before_dispatch_and_retains_running_job_inputs() {
        let pool = BlockingPool::new(1, 4);
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let dropped_flag = Arc::new(AtomicUsize::new(0));

        struct DropWitness(Arc<AtomicUsize>);
        impl Drop for DropWitness {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
        }

        // First job occupies the single pool worker.
        let e1 = Arc::clone(&entered);
        let r1 = Arc::clone(&release);
        let w1 = DropWitness(Arc::clone(&dropped_flag));
        let h1 = pool
            .submit(move || {
                let _owned = w1;
                e1.wait();
                r1.wait();
                42i32
            })
            .unwrap();
        entered.wait();

        // Second job sits queued while worker is busy -> cancel it before dispatch!
        let skipped_ran = Arc::new(AtomicUsize::new(0));
        let sr = Arc::clone(&skipped_ran);
        let w2 = DropWitness(Arc::clone(&dropped_flag));
        let h2 = pool
            .submit(move || {
                let _owned = w2;
                sr.fetch_add(1, Ordering::AcqRel);
                99i32
            })
            .unwrap();
        assert!(h2.try_cancel_before_start());

        // Attempting to cancel already-running h1 returns false; owned witness stays live!
        assert!(!h1.try_cancel_before_start());
        assert_eq!(dropped_flag.load(Ordering::Acquire), 0);

        // Release job 1 and drain pool.
        release.wait();
        assert_eq!(h1.wait_blocking(), Some(42));
        assert_eq!(h2.wait_blocking(), None);
        pool.shutdown();

        assert_eq!(skipped_ran.load(Ordering::Acquire), 0);
        assert_eq!(pool.skipped_cancelled_jobs(), 1);
        assert_eq!(dropped_flag.load(Ordering::Acquire), 2);
    }

    unsafe extern "C" fn never(_: *mut std::ffi::c_void) -> ! {
        std::process::abort()
    }

    /// Follow the parking protocol of the scheduler on an OS thread. Miri
    /// cannot switch stacks, but the queue sees the same calls and wakes.
    struct Parker(Arc<Task>);

    impl Parker {
        fn new() -> Self {
            let task = Task::unstarted(
                crate::sched::task::TaskId::next(),
                Box::new(|| ()),
                never,
                false,
            );
            task.park.claim_runnable().unwrap();
            Self(task)
        }

        fn wait(&self, register: impl FnOnce(Arc<Task>, u64, EnqueueCallback) -> bool) {
            use crate::sched::park::ParkCommit;
            let (send, woken) = std::sync::mpsc::channel();
            let enqueue: EnqueueCallback = Arc::new(move |_| send.send(()).unwrap());
            let generation = self.0.park.prepare_wait();
            if register(self.0.clone(), generation, enqueue) {
                self.0.park.abort_wait_before_switch(generation);
                return;
            }
            if self.0.park.commit_park_after_switch(generation) == ParkCommit::Parked {
                // Miri has no clock here and reports a lost wake as a deadlock.
                let woke = if cfg!(miri) {
                    woken.recv().is_ok()
                } else {
                    let limit = std::time::Duration::from_secs(60);
                    woken.recv_timeout(limit).is_ok()
                };
                assert!(woke, "nobody woke the waiter");
            }
            self.0.park.claim_runnable().unwrap();
            self.0.park.retire_after_resume(generation);
        }
    }

    #[test]
    fn a_crowded_queue_loses_no_wake_and_gives_every_place_back() {
        let pool = Arc::new(BlockingPool::new(2, 1));
        let ran = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|n| {
                let (pool, ran) = (pool.clone(), ran.clone());
                std::thread::spawn(move || {
                    let parker = Parker::new();
                    let mut expected = 0;
                    for round in 0..3 {
                        let ticket = pool.admission();
                        while !ticket.ready() {
                            parker.wait(|t, g, e| ticket.register_task_waiter(t, g, e));
                        }
                        // Some callers leave with the grant, some after they
                        // submitted. Both must hand the place to the next one.
                        if (n + round) % 4 == 0 {
                            continue;
                        }
                        let ran = ran.clone();
                        let input = Box::new(n);
                        let job = ticket
                            .submit(move || {
                                ran.fetch_add(1, Ordering::Relaxed);
                                *input
                            })
                            .unwrap();
                        if (n + round) % 4 == 1 {
                            pool.cancel_queued(&job);
                        }
                        let answer = loop {
                            if let Some(answer) = job.try_take_completion() {
                                break answer;
                            }
                            parker.wait(|t, g, e| job.register_task_waiter(t, g, e));
                        };
                        assert!(answer.is_none_or(|value| value == n));
                        expected += usize::from(answer.is_some());
                    }
                    expected
                })
            })
            .collect();
        let expected: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
        assert!(pool.queue.0.lock().unwrap().waiting.entries.is_empty());
        assert_eq!(pool.queued_jobs(), 0);
        pool.shutdown();
        assert_eq!(ran.load(Ordering::Relaxed), expected);
    }

    #[test]
    fn a_ticket_is_found_anywhere_in_a_long_line() {
        let mut line = Admissions::new();
        let tickets: Vec<_> = (0..7).map(|_| line.push()).collect();
        for (n, ticket) in tickets.iter().enumerate() {
            assert_eq!(line.position(ticket), Some(n));
            line.register(ticket, Some(n));
        }
        for gone in [3, 6, 0] {
            line.remove(&tickets[gone]);
            assert_eq!(line.position(&tickets[gone]), None);
        }
        for next in [1, 2, 4, 5] {
            assert!(line.owns(Some(&tickets[next])));
            assert_eq!(line.notify_head(true), Some(next));
            line.remove(&tickets[next]);
        }
        assert_eq!(line.position(&tickets[1]), None);
    }
}
