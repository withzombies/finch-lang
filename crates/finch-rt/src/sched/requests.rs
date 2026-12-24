//! One word in each task that says whether its loops have to stop and look.
//!
//! A loop checks before every next round. Compiled code loads this word and
//! goes on if it is zero. Otherwise it calls `rt_poll_check`, which finds out
//! what is wanted. The word belongs to the task, not to its worker.
//!
//! A bit only says that a reason *may* exist. No request can be lost:
//!
//! 1. Whoever wants something publishes the reason first and then sets the
//!    bit with [`Requests::raise`], a read-modify-write with release order.
//! 2. The task clears the bit first with [`Requests::take`], a
//!    read-modify-write with acquire order, and then looks for the reason.
//!
//! All changes of one word have a single order. If the bit was set before the
//! task cleared it, the clearing reads that value or a later one from the
//! same chain of read-modify-writes, so the task also sees the reason. If the
//! bit was set after that, it is still there for the next round. Setting the
//! bit is never skipped because it is set already: the task may be about to
//! clear it without seeing the new reason.
//!
//! A reason that exists but cannot act yet does not keep the bit, or a loop in
//! a cleanup would look again in every round. Whatever ends the delay has to
//! set the bit again:
//!
//! | Bit | Set by | Set again by |
//! | --- | --- | --- |
//! | `CANCEL` | each new signal of [`super::park::ParkStateMachine`], also from a deadline | the end of a cleanup or a key callback, and a poll that reports the cancellation |
//! | `YIELD` | `Task::request_yield_for_epoch` | a poll that reports a cancellation instead |
//! | `COLLECT` | a candidate that fills the task's list | a poll below an unfinished release |
//!
//! The load in compiled code needs no order of its own, because the look at
//! the reason comes after `take`. A load can miss a bit that was set a moment
//! ago, as the reads of the single reasons could. The next round sees it.

use std::sync::atomic::{AtomicU32, Ordering};

/// What a poll found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Poll {
    Continue,
    Cancelled,
    /// Another task should get a turn.
    Yield,
}

#[derive(Debug)]
pub(crate) struct Requests(AtomicU32);

impl Requests {
    pub(crate) const CANCEL: u32 = 1;
    pub(crate) const YIELD: u32 = 1 << 1;
    /// The task's list of possible cycles is long enough for a pass.
    pub(crate) const COLLECT: u32 = 1 << 2;

    pub(crate) const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    /// Set the bits after their reason is visible.
    pub(crate) fn raise(&self, why: u32) {
        self.0.fetch_or(why, Ordering::Release);
    }

    /// Clear the bits before looking for their reason. Returns those that
    /// were set.
    pub(crate) fn take(&self, why: u32) -> u32 {
        if self.0.load(Ordering::Relaxed) & why == 0 {
            return 0;
        }
        self.0.fetch_and(!why, Ordering::AcqRel) & why
    }

    /// Settle a cancellation and a turn for others. A cancellation goes first
    /// and sets its bit again. The next check then looks for both reasons, so
    /// a wanted turn waits behind it.
    pub(crate) fn settle(
        &self,
        cancelled: impl FnOnce() -> bool,
        yields: impl FnOnce() -> bool,
    ) -> Poll {
        if self.take(Self::CANCEL | Self::YIELD) == 0 {
            return Poll::Continue;
        }
        if cancelled() {
            self.raise(Self::CANCEL);
            Poll::Cancelled
        } else if yields() {
            Poll::Yield
        } else {
            Poll::Continue
        }
    }

    /// Where compiled code reads the bits.
    fn word(&self) -> *const u32 {
        self.0.as_ptr()
    }
}

/// The address of the word that the loops of a function test. Compiled code
/// asks once for each call of a function that has a loop. A call runs in one
/// task from its start to its end, and the task outlives it.
///
/// Code without a task gets a word that is always set. Its candidates for a
/// collection belong to the thread, so `rt_poll_check` looks in every round.
#[unsafe(no_mangle)]
pub extern "C" fn rt_poll_word() -> *const u32 {
    static NO_TASK: Requests = Requests(AtomicU32::new(Requests::COLLECT));
    super::worker::read_current_task(|task| task.park.requests.word())
        .unwrap_or_else(|| NO_TASK.word())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn a_cancellation_stays_and_goes_before_a_turn() {
        let requests = Requests::new();
        let never = || panic!("no bit, no question");
        assert_eq!(requests.settle(never, never), Poll::Continue);
        requests.raise(Requests::CANCEL | Requests::YIELD | Requests::COLLECT);
        assert_eq!(requests.settle(|| true, || true), Poll::Cancelled);
        assert_eq!(requests.settle(|| false, || true), Poll::Yield);
        assert_eq!(requests.settle(never, never), Poll::Continue);
        assert_eq!(requests.take(Requests::COLLECT), Requests::COLLECT);
        assert_eq!(requests.take(Requests::COLLECT), 0);
    }

    #[test]
    fn code_without_a_task_always_looks() {
        let word = rt_poll_word();
        // SAFETY: The word of a thread without a task is static.
        assert_ne!(unsafe { word.read() }, 0);
        // SAFETY: A null pointer means the task that runs here, if any.
        assert_eq!(
            unsafe { super::super::rt_poll_check(std::ptr::null_mut()) },
            0
        );
        // SAFETY: As above.
        assert_ne!(unsafe { word.read() }, 0);
    }

    /// The word that compiled code reads is not zero after every request, and
    /// zero again as soon as nothing is left to do.
    #[cfg(not(any(miri, kani)))]
    #[test]
    fn the_word_follows_every_request_of_a_running_task() -> std::io::Result<()> {
        use crate::arc::cycles::{DEFAULT_CYCLE_THRESHOLD, suspect_count_current};
        use crate::arc::header::rt_rc_dec_cyclic;
        use crate::sched::{Runtime, RuntimeConfig, TaskTerminal, rt_poll_check};
        use finch_abi::{CallStatus, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags};
        static NODE: TypeDesc = TypeDesc {
            type_id: 0x5245_5155_4553_5453,
            size: OBJ_HEADER_SIZE,
            align: 8,
            payload_offset: OBJ_HEADER_SIZE,
            flags: TypeFlags::IS_CLASS
                .union(TypeFlags::CAN_CYCLE)
                .union(TypeFlags::REACHES_CYCLE),
            drop_hook: None,
            destroy_fields: None,
            visit_strong: None,
            promote_children: None,
        };
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            // Nobody but this test asks for a turn.
            fairness_quantum: std::time::Duration::from_secs(3600),
            ..RuntimeConfig::default()
        })?;
        let ran = rt.spawn(|| {
            let Some(task) = crate::sched::current_task() else {
                panic!("no task");
            };
            let word = rt_poll_word();
            // SAFETY: This task outlives its own word.
            let asks = || unsafe { word.read() } != 0;
            // SAFETY: A null pointer means the task that runs here.
            let poll = || unsafe { rt_poll_check(std::ptr::null_mut()) };
            let (ok, cancel) = (CallStatus::Ok.as_u8(), CallStatus::Cancel.as_u8());
            assert!(!asks());

            task.request_yield_for_epoch(task.dispatch_epoch());
            assert!(asks());
            assert!(poll() == ok && !asks(), "a turn was given");

            task.set_cancel_masked(true);
            task.request_cancel(17);
            assert!(asks());
            assert!(poll() == ok && !asks(), "a cleanup holds it back");
            task.set_cancel_masked(false);
            assert!(asks(), "the end of the cleanup asks again");
            assert!(poll() == cancel && asks(), "it stays until the scope ends");
            task.request_yield_for_epoch(task.dispatch_epoch());
            assert_eq!(poll(), cancel);
            task.park.consume_targeted_cancel(17);
            let epoch = task.dispatch_epoch();
            assert!(poll() == ok && !asks());
            assert!(task.dispatch_epoch() > epoch, "the turn waited behind it");

            let mut nodes: Vec<_> = (0..DEFAULT_CYCLE_THRESHOLD)
                .map(|_| ObjHeader::new_local(&NODE))
                .collect();
            for (index, node) in nodes.iter_mut().enumerate() {
                assert!(!asks(), "the list is not full after {index}");
                node.count.store(2, Ordering::Relaxed);
                // SAFETY: One of two claims goes. The other one stays here.
                unsafe { rt_rc_dec_cyclic(node) };
            }
            assert!(asks(), "a full list asks for a pass");
            assert_eq!(suspect_count_current(), DEFAULT_CYCLE_THRESHOLD);
            assert!(poll() == ok && !asks());
            assert_eq!(suspect_count_current(), 0);
        })?;
        assert_eq!(ran.join_blocking(), TaskTerminal::Completed);
        rt.shutdown();
        Ok(())
    }

    /// The reasons travel with relaxed order, so that only the word can make
    /// them visible.
    #[test]
    fn a_request_survives_a_race_with_the_poll_that_clears_an_old_one() {
        for _ in 0..if cfg!(miri) { 16 } else { 2_000 } {
            let requests = Requests::new();
            let (cancelled, wanted) = (AtomicBool::new(false), AtomicBool::new(false));
            requests.raise(Requests::CANCEL);
            std::thread::scope(|threads| {
                threads.spawn(|| {
                    cancelled.store(true, Ordering::Relaxed);
                    requests.raise(Requests::CANCEL);
                });
                threads.spawn(|| {
                    wanted.store(true, Ordering::Relaxed);
                    requests.raise(Requests::YIELD);
                });
                let mut found = (false, false);
                while found != (true, true) {
                    match requests.settle(
                        || !found.0 && cancelled.load(Ordering::Relaxed),
                        || !found.1 && wanted.load(Ordering::Relaxed),
                    ) {
                        Poll::Cancelled => found.0 = true,
                        Poll::Yield => found.1 = true,
                        Poll::Continue => std::thread::yield_now(),
                    }
                }
            });
        }
    }
}
