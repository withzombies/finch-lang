//! One path for a task that hands owned work to a bounded pool of threads.
//!
//! The task waits in line for a place, submits its job and waits for the
//! result. Both waits park the task, so its worker runs other tasks. They end
//! on cancellation and at the limit, and then leave no place occupied.
//!
//! A parked caller never holds a place that another caller needs. It gives its
//! ticket back when it submits, and it submits one job at a time. The job
//! itself runs on a pool thread without a Finch task, where a nested call runs
//! directly. So no job can wait for a second place behind itself.

use crate::sched::blocking_pool::{BlockingError, BlockingPool};

use super::IoError;
use super::deadline::{Deadline, check, park, park_uninterruptible};

fn stopped(error: IoError) -> BlockingError {
    match error {
        IoError::Cancelled => BlockingError::Cancelled,
        IoError::TimedOut => BlockingError::TimedOut,
        _ => BlockingError::ShutDown,
    }
}

/// `prepare` runs once the caller has a place. Copies of its buffers belong
/// there, so that a long line of waiting tasks does not hold them.
///
/// Without a `limit` only the job, a cancellation or the deadline around the
/// task ends the wait. The timer of that deadline cancels the task.
pub(crate) fn run<T, F>(
    pool: &BlockingPool,
    limit: Option<Deadline>,
    prepare: impl FnOnce() -> F,
) -> Result<T, BlockingError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    run_with_policy(pool, limit, true, prepare)
}

/// Waits for capacity and completion without abandoning borrowed stack storage.
/// Pending cancellation stays latched without interrupting either wait, and the
/// job is submitted at most once across spurious wakes.
pub(crate) fn run_to_completion<T, F>(pool: &BlockingPool, job: F) -> Result<T, BlockingError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    run_with_policy(pool, None, false, || job)
}

fn run_with_policy<T, F>(
    pool: &BlockingPool,
    limit: Option<Deadline>,
    interruptible: bool,
    prepare: impl FnOnce() -> F,
) -> Result<T, BlockingError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if interruptible {
        check(limit).map_err(stopped)?;
    }
    let ticket = pool.admission();
    while !ticket.ready() {
        if interruptible {
            check(limit)
                .and_then(|()| park::<()>(limit, &[], None, Some(&ticket)))
                .map_err(stopped)?;
        } else {
            park_uninterruptible::<()>(None, Some(&ticket));
        }
    }
    // The ticket stays at the head until we submit or leave this function,
    // even if cancellation arrives after the grant.
    if interruptible {
        check(limit).map_err(stopped)?;
    }
    let handle = ticket.submit(prepare())?;
    let error = loop {
        if let Some(result) = handle.try_take_completion() {
            return result.ok_or(BlockingError::Failed);
        }
        if interruptible {
            if let Err(error) = check(limit).and_then(|()| park(limit, &[], Some(&handle), None)) {
                break stopped(error);
            }
        } else {
            park_uninterruptible(Some(&handle), None);
        }
    };
    // A job that has not started gives its place back now. One that runs keeps
    // what it owns until it ends. If it ended just before, its effect happened,
    // so report the result and not the cancellation.
    pool.cancel_queued(&handle);
    handle.try_take_completion().flatten().ok_or(error)
}
