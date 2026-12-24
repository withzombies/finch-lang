//! A single monotonic budget across lookup, staggered TCP attempts and DNS
//! transport. Owned descriptors live until after all registrations retire.

use std::os::fd::RawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::sched::blocking_pool::{Admission, BlockingJobHandle};
use crate::sched::poller::{PollDirection, PollToken};
use crate::sched::worker::{
    active_runtime_inner, current_task, current_task_cancelled, park_current_task,
    read_current_task, with_current_worker,
};

use super::IoError;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Deadline(Instant);

impl Deadline {
    pub(crate) fn new(ms: i64) -> Result<Self, IoError> {
        check_cancellation()?;
        if ms <= 0 {
            return Err(IoError::TimedOut);
        }
        let bound = Instant::now()
            .checked_add(Duration::from_millis(ms as u64))
            .ok_or(IoError::InvalidInput)?;
        Ok(Self(task_limit().map_or(bound, |outer| outer.min(bound))))
    }

    pub(crate) fn until(self, bound: Instant) -> Self {
        Self(self.0.min(bound))
    }

    pub(crate) fn remaining(self) -> Result<Duration, IoError> {
        check_cancellation()?;
        self.0
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or(IoError::TimedOut)
    }

    /// Returns on readiness, timer or a spurious wake. The caller retries
    /// its nonblocking operation and checks the original deadline.
    pub(crate) fn wait(self, fds: &[(RawFd, PollDirection)]) -> Result<(), IoError> {
        park::<()>(Some(self), fds, None, None)
    }
}

/// Fail once the task is cancelled or an optional limit has passed.
pub(crate) fn check(limit: Option<Deadline>) -> Result<(), IoError> {
    match limit {
        Some(limit) => limit.remaining().map(drop),
        None => check_cancellation(),
    }
}

/// Park until one of the sources is ready, the limit passes or the task is
/// cancelled. A wake can be spurious, so the caller checks its source again.
pub(super) fn park<T: Send + 'static>(
    limit: Option<Deadline>,
    fds: &[(RawFd, PollDirection)],
    job: Option<&BlockingJobHandle<T>>,
    ticket: Option<&Admission<'_>>,
) -> Result<(), IoError> {
    check_cancellation()?;
    let left = limit.map(|limit| limit.0.saturating_duration_since(Instant::now()));
    if left.is_some_and(|left| left.is_zero()) {
        return Ok(());
    }
    let Some(task) = current_task() else {
        // Standalone host callers have no Finch poller.
        let pause = Duration::from_millis(1);
        std::thread::sleep(left.map_or(pause, |left| left.min(pause)));
        return Ok(());
    };
    let Some((poller, on_enqueue)) =
        with_current_worker(|rt, worker| (Arc::clone(&rt.poller), worker.enqueue_callback()))
            .or_else(|| {
                active_runtime_inner().map(|rt| (Arc::clone(&rt.poller), rt.enqueue_callback()))
            })
    else {
        let pause = Duration::from_millis(1);
        std::thread::sleep(left.map_or(pause, |left| left.min(pause)));
        return Ok(());
    };
    let generation = task.park.prepare_wait();
    let mut registrations: Vec<(PollToken, PollDirection)> = Vec::with_capacity(fds.len());
    let mut timer = None;
    let mut switched = false;
    let result = (|| {
        if job.is_some_and(|j| {
            j.register_task_waiter(task.clone(), generation, Arc::clone(&on_enqueue))
        }) {
            return Ok(());
        }
        if ticket.is_some_and(|t| {
            t.register_task_waiter(task.clone(), generation, Arc::clone(&on_enqueue))
        }) {
            return Ok(());
        }
        for (i, &(fd, direction)) in fds.iter().enumerate() {
            // Linux watches a descriptor once, with one token for both directions.
            let known = fds[..i].iter().position(|(earlier, _)| *earlier == fd);
            let token = known.map_or_else(|| poller.register_fd(fd), |at| registrations[at].0);
            registrations.push((token, direction));
            poller
                .arm_waiter(
                    token,
                    direction,
                    task.clone(),
                    generation,
                    Arc::clone(&on_enqueue),
                )
                .map_err(|_| IoError::Closed)?;
        }
        if let Some(limit) = limit {
            let Some(left) = limit.0.checked_duration_since(Instant::now()) else {
                return Ok(());
            };
            timer = Some(
                poller
                    .schedule_timer(left, task.clone(), generation, Arc::clone(&on_enqueue))
                    .map_err(|_| IoError::Closed)?,
            );
        }
        check_cancellation()?;
        switched = true;
        let outcome = park_current_task(generation);
        if outcome.cancel_requested {
            Err(IoError::Cancelled)
        } else {
            Ok(())
        }
    })();
    if !switched {
        let _ = task.park.abort_wait_before_switch(generation);
    }
    if let Some(job) = job {
        job.clear_task_waiter();
    }
    if let Some(ticket) = ticket {
        ticket.clear_task_waiter();
    }
    if let Some(token) = timer {
        poller.cancel_timer(token);
    }
    for &(token, direction) in &registrations {
        poller.disarm_waiter(token, direction, generation);
    }
    for (token, _) in registrations {
        // A second close of a shared token does nothing.
        poller.close_token(token);
    }
    check_cancellation()?;
    result
}

/// Parks the current task until a blocking-pool ticket or job wakes it,
/// holding pending cancellation back until the wait completes.
pub(super) fn park_uninterruptible<T: Send + 'static>(
    job: Option<&BlockingJobHandle<T>>,
    ticket: Option<&Admission<'_>>,
) {
    let Some(task) = current_task() else {
        std::thread::sleep(Duration::from_millis(1));
        return;
    };
    let Some(on_enqueue) = with_current_worker(|_, worker| worker.enqueue_callback())
        .or_else(|| active_runtime_inner().map(|rt| rt.enqueue_callback()))
    else {
        std::thread::sleep(Duration::from_millis(1));
        return;
    };
    let generation = task.park.prepare_wait_with_cancel_policy(false);
    let ready = job.is_some_and(|j| {
        j.register_task_waiter(Arc::clone(&task), generation, Arc::clone(&on_enqueue))
    }) || ticket
        .is_some_and(|t| t.register_task_waiter(Arc::clone(&task), generation, on_enqueue));
    if ready {
        let _ = task.park.abort_wait_before_switch(generation);
    } else {
        park_current_task(generation);
    }
    if let Some(job) = job {
        job.clear_task_waiter();
    }
    if let Some(ticket) = ticket {
        ticket.clear_task_waiter();
    }
}

/// The deadline around this task, unless cancellation is held back.
pub(crate) fn task_limit() -> Option<Instant> {
    if read_current_task(|t| t.park.is_cancel_masked()).unwrap_or(false) {
        return None;
    }
    crate::scope::deadline::current()
}

/// What is left until the deadline around this task, if it applies here.
pub(crate) fn remaining_millis() -> Option<i64> {
    task_limit()?;
    crate::scope::deadline::remaining_millis()
}

pub(crate) fn check_cancellation() -> Result<(), IoError> {
    // An enclosing timeout unwinds to its own boundary (.expired).
    // Only exhaustion of this operation's budget becomes .timedOut.
    if current_task_cancelled() || task_limit().is_some_and(|limit| limit <= Instant::now()) {
        Err(IoError::Cancelled)
    } else {
        Ok(())
    }
}
