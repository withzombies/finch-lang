//! Which worker starts a new task. A started task never leaves its worker, so
//! this is the only moment to keep the workers even.
//!
//! Queue lengths and idle threads say nothing here. The tasks of a server wait
//! nearly all the time, and so the worker of its accept loop looks as free as
//! the others while it owns nearly every connection. What counts is how many
//! live tasks each worker owns.

use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

/// Whether a worker that owns `own` live tasks may start one more, although a
/// free worker owns only `other`.
///
/// It may be ahead by one, and by an eighth of a larger number. So a parent and
/// its short child stay together without waking another thread, and a small
/// difference between crowded workers does not send every short task away.
/// After the start the worker owns at most `other + other / 8 + 2`.
#[cfg_attr(kani, kani::ensures(|may: &bool| *may
    == (own as u128 <= other as u128 + other as u128 / 8 + 1)))]
pub(crate) fn may_start(own: usize, other: usize) -> bool {
    own <= other.saturating_add(other / 8).saturating_add(1)
}

/// What a worker does, for the others to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Phase {
    /// It has no permit. Before it sleeps it looks for work once more.
    Resting,
    /// It has a permit and looks at the queues next.
    Looking,
    /// It runs a task, perhaps a long calculation or a blocking call.
    Running,
}

/// Written by one worker only, and read by others when they start a task.
pub(super) struct Load {
    /// Tasks that have started here and have not ended.
    live: AtomicUsize,
    phase: AtomicU8,
}

impl Load {
    pub(super) const fn new() -> Self {
        Self {
            live: AtomicUsize::new(0),
            phase: AtomicU8::new(Phase::Resting as u8),
        }
    }

    pub(super) fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    pub(super) fn task_started(&self) {
        self.live.store(self.live() + 1, Ordering::Relaxed);
    }

    pub(super) fn task_ended(&self) {
        self.live
            .store(self.live().saturating_sub(1), Ordering::Relaxed);
    }

    /// Whoever published a task and then still reads an earlier phase comes
    /// before this worker's next look at the queues, which will find the task.
    pub(super) fn enter(&self, phase: Phase) {
        self.phase.store(phase as u8, Ordering::SeqCst);
    }

    /// Whether this worker can take a new task before the one that asks.
    pub(super) fn can_take(&self, permit_is_free: bool) -> bool {
        let phase = self.phase.load(Ordering::SeqCst);
        phase == Phase::Looking as u8 || (phase == Phase::Resting as u8 && permit_is_free)
    }
}
