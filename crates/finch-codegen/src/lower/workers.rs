//! Threads that compile function bodies while the caller builds the next ones.
//!
//! A job starts only after all earlier jobs have started, so a job may wait for
//! the result of an earlier one. The caller takes jobs too when it would have to
//! wait. Without a second thread it does all of them.
//!
//! One process can build several programs at the same time. Then they share the
//! cores: together they have no more helping threads than one build would have.

use std::any::Any;
use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{Builder, Scope, available_parallelism};

/// Jobs that wait for a thread, for each thread. A job holds the whole IR of a
/// function, which is much larger than its machine code.
const WAITING: usize = 2;
/// Cranelift may recurse, and the main thread has 8 MiB for that.
const STACK_BYTES: usize = 16 * 1024 * 1024;

/// The helping threads of all builds in this process that share the cores.
static SHARED: AtomicUsize = AtomicUsize::new(0);

/// A place among the [`SHARED`] threads.
struct Place;

impl Place {
    fn take(limit: usize) -> Option<Self> {
        let add = |count| (count < limit).then_some(count + 1);
        SHARED
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, add)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        SHARED.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Work that a thread can do on its own.
pub(super) trait Job: Send {
    type Output: Send;
    fn run(self) -> Self::Output;
}

type Finished<T> = Result<T, Box<dyn Any + Send>>;

struct Waiting<J: Job> {
    jobs: VecDeque<(J, SyncSender<Finished<J::Output>>)>,
    idle: usize,
    closed: bool,
}

struct Queue<J: Job> {
    waiting: Mutex<Waiting<J>>,
    changed: Condvar,
}

/// The result of one job.
pub(super) struct Ticket<T>(Receiver<Finished<T>>);

pub(super) struct Workers<'scope, J: Job> {
    queue: Arc<Queue<J>>,
    /// Starts a thread for the queue, if there may be one more now.
    start: Box<dyn Fn(Arc<Queue<J>>) -> bool + 'scope>,
    running: usize,
    /// How many may run for this build.
    limit: usize,
}

impl<J: Job> Queue<J> {
    fn lock(&self) -> MutexGuard<'_, Waiting<J>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Does the oldest job, if there is one.
    fn help(&self) -> bool {
        let next = self.lock().jobs.pop_front();
        let Some((job, done)) = next else {
            return false;
        };
        perform(job, &done);
        true
    }

    fn work(&self) {
        let mut waiting = self.lock();
        while !waiting.closed {
            if let Some((job, done)) = waiting.jobs.pop_front() {
                drop(waiting);
                perform(job, &done);
                waiting = self.lock();
                continue;
            }
            waiting.idle += 1;
            waiting = self
                .changed
                .wait(waiting)
                .unwrap_or_else(PoisonError::into_inner);
            waiting.idle -= 1;
        }
    }
}

/// A panic belongs to the job. It goes on where the result is taken.
fn perform<J: Job>(job: J, done: &SyncSender<Finished<J::Output>>) {
    let result = catch_unwind(AssertUnwindSafe(|| job.run()));
    // After a failure nobody takes the results of later jobs.
    let _ = done.send(result);
}

impl<'scope, J: Job + 'scope> Workers<'scope, J> {
    /// `threads` counts the calling thread. The others start when there is
    /// work for them. Without a number there is one for each core that no other
    /// build uses.
    pub(super) fn new<'env>(
        scope: &'scope Scope<'scope, 'env>,
        threads: Option<NonZeroUsize>,
    ) -> Self {
        let is_shared = threads.is_none();
        let threads = threads
            .or_else(|| available_parallelism().ok())
            .map_or(1, NonZeroUsize::get);
        let limit = threads - 1;
        let start = move |queue: Arc<Queue<J>>| {
            let place = is_shared.then(|| Place::take(limit));
            if matches!(place, Some(None)) {
                return false;
            }
            Builder::new()
                .name("finch codegen".to_owned())
                .stack_size(STACK_BYTES)
                .spawn_scoped(scope, move || {
                    let _place = place;
                    queue.work();
                })
                .is_ok()
        };
        Self::starting(Box::new(start), limit)
    }

    /// Does everything in the calling thread.
    #[cfg(test)]
    pub(super) fn none() -> Self {
        Self::starting(Box::new(|_| false), 0)
    }

    fn starting(start: Box<dyn Fn(Arc<Queue<J>>) -> bool + 'scope>, limit: usize) -> Self {
        Self {
            queue: Arc::new(Queue {
                waiting: Mutex::new(Waiting {
                    jobs: VecDeque::new(),
                    idle: 0,
                    closed: false,
                }),
                changed: Condvar::new(),
            }),
            start,
            running: 0,
            limit,
        }
    }

    pub(super) fn submit(&mut self, job: J) -> Ticket<J::Output> {
        let (done, result) = sync_channel(1);
        let (idle, length) = {
            let mut waiting = self.queue.lock();
            waiting.jobs.push_back((job, done));
            (waiting.idle, waiting.jobs.len())
        };
        if idle > 0 {
            self.queue.changed.notify_one();
        } else if self.running < self.limit && (self.start)(Arc::clone(&self.queue)) {
            self.running += 1;
        }
        if length > WAITING * self.running {
            self.queue.help();
        }
        Ticket(result)
    }

    /// The result of a job if it has finished.
    pub(super) fn poll<T>(&self, ticket: &Ticket<T>) -> Option<T> {
        match ticket.0.try_recv() {
            Ok(result) => Some(result.unwrap_or_else(|panic| resume_unwind(panic))),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => None,
        }
    }

    /// The result of a job, after doing other jobs while it is not ready.
    pub(super) fn wait<T>(&self, ticket: &Ticket<T>) -> Option<T> {
        loop {
            if let Some(result) = self.poll(ticket) {
                return Some(result);
            }
            if !self.queue.help() {
                let result = ticket.0.recv().ok()?;
                return Some(result.unwrap_or_else(|panic| resume_unwind(panic)));
            }
        }
    }
}

/// After a failure the jobs that have not started are not needed.
impl<J: Job> Drop for Workers<'_, J> {
    fn drop(&mut self) {
        let mut waiting = self.queue.lock();
        waiting.closed = true;
        let unused = std::mem::take(&mut waiting.jobs);
        drop(waiting);
        self.queue.changed.notify_all();
        drop(unused);
    }
}
