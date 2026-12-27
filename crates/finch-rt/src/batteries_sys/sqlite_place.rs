//! Where a SQLite statement runs.
//!
//! SQLite works on the thread that calls it. A task that has started never
//! leaves its worker, so the other started tasks of this worker would wait
//! until the statement ends, and one of them may be the task that has to
//! cancel it. If there are others, a statement therefore runs on a thread of
//! its own while its task sleeps. A short read is not worth two thread
//! switches. It begins on the worker, and if it takes too long it stops and
//! begins again on the other thread. A statement that writes cannot do that,
//! because stopping it can undo a whole transaction. It stays on the worker only
//! if its program shows that it is short, see `sqlite_short`.

use std::cell::{Cell, RefCell};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::ffi::bridge::complete_on;
use crate::sched::blocking_pool::{BlockingError, BlockingPool};
use crate::sched::native::foreign;
use crate::sched::worker::{current_task, worker_has_other_tasks};
use crate::sched::{Task, worker};
use crate::scope::deadline;

use super::sqlite_rt::{SQL_BRIDGE_FAILURE, SQL_BRIDGE_MOVE};

/// A result code for the wire and its text.
type Failure = (u8, String);

/// How long a read may keep the other tasks of its worker waiting.
const SHORT: Duration = Duration::from_millis(1);

/// Each connection runs one statement at a time, so this many connections can
/// work at once. A thread starts only when all others are busy.
const THREADS: usize = 256;
const QUEUE: usize = 1024;

/// The task that waits for the statement on this thread.
struct Caller {
    task: Arc<Task>,
    limit: Option<Instant>,
}

thread_local! {
    static CALLER: RefCell<Option<Caller>> = const { RefCell::new(None) };
    /// When the statement on this worker has to move to another thread.
    static MOVES_AT: Cell<Option<Instant>> = const { Cell::new(None) };
    /// Whether this thread ends the work of a cancelled task.
    static CLEANING_UP: Cell<bool> = const { Cell::new(false) };
}

/// Clears both, also if the work panics.
struct Reset;

impl Drop for Reset {
    fn drop(&mut self) {
        MOVES_AT.set(None);
        CALLER.with_borrow_mut(|caller| *caller = None);
    }
}

/// Runs `work` as if its task had no deadline and were not cancelled. Otherwise
/// a `ROLLBACK` for a cancelled task would be refused.
pub(super) fn cleaning_up<R>(work: impl FnOnce() -> R) -> R {
    /// Also if the work panics.
    struct Before(bool);
    impl Drop for Before {
        fn drop(&mut self) {
            CLEANING_UP.set(self.0);
        }
    }
    let _before = Before(CLEANING_UP.replace(true));
    work()
}

/// The deadline of the task that waits for this statement.
pub(super) fn limit() -> Option<Instant> {
    if CLEANING_UP.get() {
        return None;
    }
    CALLER
        .with_borrow(|caller| caller.as_ref().map(|c| c.limit))
        .unwrap_or_else(deadline::current)
}

pub(super) fn is_expired() -> bool {
    deadline::expired_at(limit())
}

/// Whether that task is cancelled or out of time.
pub(super) fn is_stopped() -> bool {
    if CLEANING_UP.get() {
        return false;
    }
    is_expired()
        || CALLER
            .with_borrow(|caller| caller.as_ref().map(|c| c.task.park.is_cancel_active()))
            .unwrap_or_else(worker::current_task_cancelled)
}

/// Whether this statement may only do a short read here.
pub(super) fn is_trial() -> bool {
    MOVES_AT.get().is_some()
}

/// This statement is certain to be short, so it ends where it began.
pub(super) fn stay() {
    MOVES_AT.set(None);
}

/// When the short read on this worker must relocate to the blocking pool.
pub(super) fn moves_at() -> Option<Instant> {
    MOVES_AT.get()
}

/// Whether the short read has taken too long.
pub(super) fn must_move() -> bool {
    MOVES_AT.get().is_some_and(|end| end <= Instant::now())
}

#[cfg(test)]
pub(super) fn with_test_trial<R>(budget: Duration, f: impl FnOnce() -> R) -> R {
    let _reset = Reset;
    MOVES_AT.set(Some(Instant::now() + budget));
    f()
}

#[cfg(test)]
pub(super) fn with_test_caller<R>(
    task: Arc<Task>,
    limit: Option<Instant>,
    f: impl FnOnce() -> R,
) -> R {
    let _reset = Reset;
    CALLER.with_borrow_mut(|slot| *slot = Some(Caller { task, limit }));
    f()
}

/// Runs `work`, which reports `SQL_BRIDGE_MOVE` if it has to begin again on
/// another thread. `can_begin_again` is false if it never can.
pub(super) fn run<F>(can_begin_again: bool, work: F) -> Result<Vec<u8>, Failure>
where
    F: Fn() -> Result<Vec<u8>, Failure> + Send + 'static,
{
    if !worker_has_other_tasks() {
        return foreign(work);
    }
    if can_begin_again {
        let reset = Reset;
        MOVES_AT.set(Some(Instant::now() + SHORT));
        let answer = foreign(&work);
        drop(reset);
        if !matches!(answer, Err((SQL_BRIDGE_MOVE, _))) {
            return answer;
        }
    }
    let Some(task) = current_task() else {
        return foreign(work);
    };
    let caller = Caller {
        task,
        limit: deadline::current(),
    };
    static POOL: OnceLock<BlockingPool> = OnceLock::new();
    let pool = POOL.get_or_init(|| BlockingPool::new(THREADS, QUEUE));
    complete_on(pool, move || {
        let _reset = Reset;
        CALLER.with_borrow_mut(|slot| *slot = Some(caller));
        work()
    })
    .unwrap_or_else(|error| {
        let why = match error {
            BlockingError::Failed => "the SQLite call failed inside the runtime",
            _ => "no thread for SQLite",
        };
        Err((SQL_BRIDGE_FAILURE, why.to_owned()))
    })
}
