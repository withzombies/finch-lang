//! Wait for a child without blocking its caller's worker. A task which
//! has already run is pinned, including the peer responsible for cancelling
//! this call. A spare OS worker cannot take that peer off the blocked one.

use std::sync::{Arc, MutexGuard};
use std::time::Instant;

use super::Fault;
use super::owner::{Shared, State};
use crate::sched::park::WakeReason;
use crate::sched::poller_kqueue::RegisteredWaiter;
use crate::sched::worker::{active_runtime_inner, current_task, park_current_task};

impl Shared {
    /// The reader checks data, EOF and child status and arms its wait
    /// under the same mutex the process owner uses to publish a change.
    pub(super) fn wait<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        end: Option<Instant>,
    ) -> Result<MutexGuard<'a, State>, Fault> {
        let (Some(task), Some(rt)) = (current_task(), active_runtime_inner()) else {
            // A standalone Rust caller has no green thread or enclosing
            // cancellation. Wait for the owner or the requested timeout.
            return Ok(match end {
                Some(limit) => {
                    self.changed
                        .wait_timeout(state, limit.saturating_duration_since(Instant::now()))
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.changed.wait(state).unwrap_or_else(|e| e.into_inner()),
            });
        };
        if task.park.is_cancel_active() {
            return Err(Fault::cancelled());
        }

        let wait_gen = task.park.prepare_wait();
        let on_enqueue = rt.enqueue_callback();
        let timer = if let Some(limit) = end {
            let left = limit.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let _ = task.park.abort_wait_before_switch(wait_gen);
                return Ok(state);
            }
            match rt
                .poller
                .schedule_timer(left, task.clone(), wait_gen, on_enqueue.clone())
            {
                Ok(timer) => Some(timer),
                Err(_) => {
                    let _ = task.park.abort_wait_before_switch(wait_gen);
                    return Err(Fault::system("could not schedule the child wait timeout"));
                }
            }
        } else {
            None
        };
        state.waiters.push(RegisteredWaiter {
            task: task.clone(),
            wait_gen,
            on_enqueue,
        });
        drop(state);

        // The scheduler also observes a cancellation or a wake between
        // publication and this switch. The owner never retains stack pointers.
        let outcome = park_current_task(wait_gen);
        if let Some(timer) = timer {
            rt.poller.cancel_timer(timer);
        }
        let mut state = self.lock();
        state
            .waiters
            .retain(|w| w.wait_gen != wait_gen || !Arc::ptr_eq(&w.task, &task));
        if outcome.cancel_requested {
            return Err(Fault::cancelled());
        }
        Ok(state)
    }

    /// A late wake is tied to the old generation. Detach before delivery
    /// so the caller can consume the update and register again immediately.
    pub(super) fn notify(&self, mut state: MutexGuard<'_, State>) {
        let waiters = std::mem::take(&mut state.waiters);
        drop(state);
        self.changed.notify_all();
        for waiter in waiters {
            waiter.deliver(WakeReason::Ready);
        }
    }
}

/// A perpetually ready pipe may make progress without parking, even when
/// another task wants to cancel the operation.
pub(super) fn yield_if_requested() {
    if current_task().is_some_and(|task| task.is_yield_requested()) {
        crate::sched::worker::yield_current_task();
    }
}

pub(super) fn check_writer() -> Result<(), Fault> {
    yield_if_requested();
    crate::io::deadline::check_cancellation().map_err(|_| Fault::cancelled())
}

/// Descriptors are borrowed until the poller has disarmed every interest.
/// The short deadline also lets a caller notice close or a child exit
/// when descendants still hold an end of the pipe.
pub(super) fn pipes(fds: &mut [nix::poll::PollFd<'_>], ms: u16) -> Result<(), Fault> {
    use crate::io::{IoError, deadline::Deadline};
    use crate::sched::poller_kqueue::PollDirection;
    use nix::poll::{PollFlags, poll};
    use std::os::fd::{AsFd, AsRawFd};

    if current_task().is_none() {
        // The child monitor runs on a dedicated OS thread.
        return match poll(fds, ms) {
            Ok(_) | Err(nix::errno::Errno::EINTR) => Ok(()),
            Err(e) => Err(std::io::Error::from(e).into()),
        };
    }
    let interests = fds
        .iter()
        .map(|fd| {
            let direction = if fd.events().contains(PollFlags::POLLOUT) {
                PollDirection::Write
            } else {
                PollDirection::Read
            };
            (fd.as_fd().as_raw_fd(), direction)
        })
        .collect::<Vec<_>>();
    Deadline::new(i64::from(ms))
        .and_then(|until| until.wait(&interests))
        .map_err(|error| match error {
            IoError::Cancelled => Fault::cancelled(),
            _ => Fault::system("could not wait on process pipes"),
        })
}
