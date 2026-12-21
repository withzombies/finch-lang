//! The synchronous file worker owns a private, non-SQPOLL ring. Only the
//! current batch is queued, in order. The submission head tells us which
//! entries the kernel accepted, even if the enter syscall was interrupted.
//! Releasing a caller's borrow requires a matching CQE for *each* of them.

use std::io::ErrorKind;

/// Access is exclusive and the operation drains every accepted entry.
/// The worker may reuse its ring only if no unsubmitted pointer remains.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Cache<T> {
    Uninitialized,
    Ready(T),
    Unavailable,
}

impl<T> Cache<T> {
    pub(crate) fn access<R>(
        &mut self,
        run: impl FnOnce(&mut T) -> R,
        queued: impl FnOnce(&mut T) -> usize,
    ) -> Option<R> {
        let Self::Ready(ring) = self else { return None };
        let result = run(ring);
        if queued(ring) != 0 {
            *self = Self::Uninitialized;
        }
        Some(result)
    }
}

pub(crate) const SINGLE_OP_UDATA: u64 = 1;
pub(crate) const LINK_READ_UDATA: u64 = 2;
pub(crate) const LINK_TIMEOUT_UDATA: u64 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Batch {
    Single,
    TimedRead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    /// Retry an interrupted enter, or wait for another completion.
    Enter,
    /// The read was accepted alone. Never submit a detached LinkTimeout.
    CancelRead,
    /// Wait for accepted work without submitting anything else.
    Drain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// No operation was accepted. Discard the queued entries before returning.
    Reject,
    Wait(Command),
    Complete {
        result: i32,
        timer: Option<i32>,
    },
}

pub(crate) struct Pending {
    batch: Batch,
    accepted: usize,
    result: Option<i32>,
    timer: Option<i32>,
}

impl Pending {
    pub(crate) fn new(batch: Batch) -> Self {
        Self {
            batch,
            accepted: 0,
            result: None,
            timer: None,
        }
    }

    /// Observe the SQ before reading completions. The linked read is first.
    pub(crate) fn observe_queue(&mut self, queued: usize) {
        let count = 1 + usize::from(self.batch == Batch::TimedRead);
        self.accepted = self.accepted.max(count.saturating_sub(queued));
    }

    pub(crate) fn record(&mut self, tag: u64, value: i32) {
        let data = match self.batch {
            Batch::Single => SINGLE_OP_UDATA,
            Batch::TimedRead => LINK_READ_UDATA,
        };
        if tag == data && self.accepted > 0 {
            self.result.get_or_insert(value);
        } else if tag == LINK_TIMEOUT_UDATA && self.accepted == 2 {
            self.timer.get_or_insert(value);
        }
    }

    pub(crate) fn next(&self, command: Command, error: Option<ErrorKind>) -> Next {
        if let Some(result) = self.result
            && (self.accepted == 1 || self.timer.is_some())
        {
            return Next::Complete {
                result,
                timer: self.timer,
            };
        }
        // An interruption while draining cannot restart submission or
        // repeat a cancellation request.
        if command != Command::Enter {
            return Next::Wait(Command::Drain);
        }
        if self.batch == Batch::TimedRead && self.accepted == 1 {
            return Next::Wait(Command::CancelRead);
        }
        match error {
            None | Some(ErrorKind::Interrupted) => Next::Wait(Command::Enter),
            Some(_) if self.accepted == 0 => Next::Reject,
            Some(_) => Next::Wait(Command::Drain),
        }
    }
}

/// Drive real queue operations or a deterministic test transcript. Once an
/// enter failed after submission, never queue a second copy of the work.
#[cfg(any(target_os = "linux", test))]
pub(super) fn finish(
    batch: Batch,
    mut turn: impl FnMut(Command, &mut Pending) -> std::io::Result<()>,
) -> std::io::Result<(i32, Option<i32>)> {
    use std::io;
    let mut pending = Pending::new(batch);
    let mut command = Command::Enter;
    loop {
        let error = turn(command, &mut pending).err();
        match pending.next(command, error.as_ref().map(io::Error::kind)) {
            Next::Complete { result, timer } => return Ok((result, timer)),
            Next::Reject => {
                return Err(error.unwrap_or_else(|| io::Error::from_raw_os_error(libc::EIO)));
            }
            Next::Wait(next) => command = next,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn interrupted_then_rejected_submission_drops_queue_before_fallback() {
        let mut cache = Cache::Ready(0);
        let mut calls = 0;
        let result = cache.access(
            |queued| {
                *queued = 1;
                finish(Batch::Single, |cmd, pending| {
                    calls += 1;
                    assert!(calls <= 2);
                    assert_eq!(cmd, Command::Enter);
                    pending.observe_queue(*queued);
                    let errno = if calls == 1 { libc::EINTR } else { libc::EPERM };
                    Err(io::Error::from_raw_os_error(errno))
                })
            },
            |queued| *queued,
        );
        assert_eq!(calls, 2);
        assert_eq!(
            result.unwrap().unwrap_err().raw_os_error(),
            Some(libc::EPERM)
        );
        assert_eq!(cache, Cache::Uninitialized);
        assert_eq!(cache.access(|_| true, |_| 0), None);
        let mut unavailable = Cache::<usize>::Unavailable;
        assert_eq!(unavailable.access(|_| true, |_| 0), None);
    }

    #[test]
    fn accepted_work_survives_a_wait_error_and_a_spurious_wake() {
        let mut commands = [Command::Enter, Command::Drain, Command::Drain].into_iter();
        let result = finish(Batch::Single, |cmd, pending| {
            assert_eq!(commands.next(), Some(cmd));
            pending.observe_queue(0);
            match commands.len() {
                2 => Err(io::Error::from_raw_os_error(libc::EIO)),
                1 => {
                    pending.record(LINK_TIMEOUT_UDATA, -1);
                    Err(io::Error::from_raw_os_error(libc::EINTR))
                }
                _ => {
                    pending.record(SINGLE_OP_UDATA, 7);
                    Ok(())
                }
            }
        });
        assert_eq!(result.unwrap(), (7, None));
        assert_eq!(commands.len(), 0);
    }

    #[test]
    fn a_split_batch_cancels_once_then_waits_for_the_read() {
        let mut commands = [Command::Enter, Command::CancelRead, Command::Drain].into_iter();
        let mut cache = Cache::Ready(1);
        let result = cache.access(
            |queued| {
                finish(Batch::TimedRead, |cmd, pending| {
                    assert_eq!(commands.next(), Some(cmd));
                    pending.observe_queue(*queued);
                    if cmd == Command::CancelRead {
                        pending.record(LINK_TIMEOUT_UDATA, 0);
                    }
                    if cmd == Command::Drain {
                        pending.record(LINK_READ_UDATA, -libc::ECANCELED);
                    }
                    Ok(())
                })
            },
            |queued| *queued,
        );
        assert_eq!(result.unwrap().unwrap(), (-libc::ECANCELED, None));
        assert_eq!(cache, Cache::Uninitialized);
        assert_eq!(commands.len(), 0);
    }

    #[test]
    fn timer_and_read_can_finish_in_separate_turns() {
        let mut calls = 0;
        let result = finish(Batch::TimedRead, |cmd, pending| {
            calls += 1;
            assert!(calls <= 2);
            assert_eq!(cmd, Command::Enter);
            pending.observe_queue(0);
            if calls == 1 {
                pending.record(LINK_TIMEOUT_UDATA, -libc::ECANCELED);
                Err(io::Error::from_raw_os_error(libc::EINTR))
            } else {
                pending.record(LINK_TIMEOUT_UDATA, 0);
                pending.record(LINK_READ_UDATA, 3);
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
        });
        assert_eq!(result.unwrap(), (3, Some(-libc::ECANCELED)));
    }
}
