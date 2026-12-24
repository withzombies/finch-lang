//! Identifiers that tasks take without touching a shared word.
//!
//! Each OS thread reserves a block and hands out its numbers one by one. An
//! ID is unique and increases on one thread. Nothing else may be read from
//! the order of two IDs, because the blocks of two threads interleave.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::LocalKey;

const BLOCK: u64 = 1024;

/// The number of the block that an ID comes from. One thread hands out all IDs
/// of a block.
pub(crate) fn block_of(id: u64) -> u64 {
    id.saturating_sub(1) / BLOCK
}

/// The unused rest of a thread's block, as the next ID and the end.
pub(crate) type Block = Cell<(u64, u64)>;

pub(crate) struct Ids {
    reserved: AtomicU64,
    block: &'static LocalKey<Block>,
}

impl Ids {
    /// Zero stays free, because it means "none" at several boundaries.
    pub(crate) const fn new(block: &'static LocalKey<Block>) -> Self {
        Self {
            reserved: AtomicU64::new(1),
            block,
        }
    }

    pub(crate) fn next(&self) -> u64 {
        self.block.with(|block| {
            let (id, rest) = take(block.get(), || {
                self.reserved.fetch_add(BLOCK, Ordering::Relaxed)
            });
            block.set(rest);
            id
        })
    }
}

/// Takes one ID and starts the block that `reserve` returns if none is left.
pub(crate) fn take((next, end): (u64, u64), reserve: impl FnOnce() -> u64) -> (u64, (u64, u64)) {
    if next < end {
        return (next, (next + 1, end));
    }
    let first = reserve();
    (first, (first + 1, first.saturating_add(BLOCK)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    thread_local! {
        static LOCAL: Block = const { Cell::new((0, 0)) };
    }
    static IDS: Ids = Ids::new(&LOCAL);

    #[test]
    fn threads_never_share_an_id_and_each_sees_its_own_increase() {
        let count = if cfg!(miri) { BLOCK + 2 } else { 3 * BLOCK + 7 };
        let threads: Vec<_> = (0..4)
            .map(|_| std::thread::spawn(move || (0..count).map(|_| IDS.next()).collect::<Vec<_>>()))
            .collect();
        let mut seen = HashSet::new();
        for thread in threads {
            let ids = thread.join().unwrap();
            assert!(ids[0] > 0 && ids.is_sorted_by(|a, b| a < b));
            assert!(ids.into_iter().all(|id| seen.insert(id)));
        }
    }
}
