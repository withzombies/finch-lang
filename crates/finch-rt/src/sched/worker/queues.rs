//! Queue operations under a single worker's local lock.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::STEAL_BATCH_LIMIT;

pub(crate) struct LocalQueues<T> {
    /// Unstarted tasks available to the owner, peers and sysmon.
    pub(crate) stealable: VecDeque<T>,
    /// Suspended stacks that only their owner can resume.
    pub(crate) pinned: VecDeque<T>,
}

/// Remember the source lane even if the task was pinned after publication.
pub(crate) enum Dispatch<T> {
    Pinned(T),
    Fresh(T),
}

impl<T> Dispatch<T> {
    /// After unlocking, debit only the task about to run. The rest of a
    /// transferred batch is still counted as unstarted.
    pub(crate) fn into_task(self, unstarted: &AtomicUsize) -> T {
        match self {
            Self::Pinned(task) => task,
            Self::Fresh(task) => {
                let previous = unstarted.fetch_sub(1, Ordering::AcqRel);
                debug_assert!(previous > 0);
                task
            }
        }
    }
}

impl<T> LocalQueues<T> {
    pub(crate) fn new() -> Self {
        Self {
            stealable: VecDeque::new(),
            pinned: VecDeque::new(),
        }
    }

    /// Alternate priority so a polling parent and its children both progress.
    /// A new task stays in its lane if `may_start` leaves it to another worker.
    pub(crate) fn pop_local(
        &mut self,
        tick: usize,
        may_start: impl FnOnce(&T) -> bool,
    ) -> Option<Dispatch<T>> {
        let turn = self.pinned.is_empty() || !tick.is_multiple_of(2);
        if turn && self.stealable.front().is_some_and(may_start) {
            return self.stealable.pop_front().map(Dispatch::Fresh);
        }
        self.pinned.pop_front().map(Dispatch::Pinned)
    }

    /// Take half the fresh lane from the back, rounded up and capped.
    /// A single-task steal needs no temporary allocation.
    pub(crate) fn steal_batch(&mut self) -> Option<(Dispatch<T>, Vec<T>)> {
        let first = self.stealable.pop_back()?;
        let extra = (self.stealable.len() / 2).min(STEAL_BATCH_LIMIT - 1);
        let mut rest = Vec::with_capacity(extra);
        for _ in 0..extra {
            if let Some(task) = self.stealable.pop_back() {
                rest.push(task);
            }
        }
        Some((Dispatch::Fresh(first), rest))
    }

    pub(crate) fn accept_stolen(&mut self, rest: Vec<T>) {
        self.stealable.extend(rest);
    }
}

/// The worker snapshot contains the thief. Rotate first, then skip the
/// thief by index so the first position can still select a peer.
pub(crate) fn peer_order(thief: usize, seed: usize, workers: usize) -> impl Iterator<Item = usize> {
    let start = (thief + seed % workers) % workers;
    (start..workers)
        .chain(0..start)
        .filter(move |&i| i != thief)
}

#[test]
fn capped_steals_append_in_reverse_order_behind_existing_fresh_work() {
    let mut owner = LocalQueues::new();
    let mut peer = LocalQueues::new();
    let count = STEAL_BATCH_LIMIT * 2 + 2;
    owner.stealable.extend(1..=count);
    owner.pinned.push_back(0);
    peer.stealable.push_back(count + 1);
    let unstarted = AtomicUsize::new(count + 1);
    let (first, rest) = owner.steal_batch().unwrap();
    peer.accept_stolen(rest);
    assert_eq!(first.into_task(&unstarted), count);
    assert_eq!(unstarted.load(Ordering::Acquire), count);
    let left = count - STEAL_BATCH_LIMIT;
    assert!(owner.stealable.into_iter().eq(1..=left));
    assert_eq!(owner.pinned, [0]);
    assert_eq!(peer.stealable.pop_front(), Some(count + 1));
    assert!(peer.stealable.into_iter().eq((left + 1..count).rev()));
    assert!(peer.pinned.is_empty());
}
