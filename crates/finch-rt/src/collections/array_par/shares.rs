//! The items of a claimed chunk that its worker has not begun.
//!
//! Neighbors can take much longer than the rest, for example the largest files
//! of a sorted list. Once all chunks are claimed, a worker without work
//! therefore takes half of what another one still has.
//!
//! One atomic word holds both ends. Its worker takes items from the front and
//! others take them from the back, so every item leaves the word once. The
//! indices are those of the array, so an old value of the word can come back
//! only if the same items are still free.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::sharded::Padded;

/// The items `next..end` in one word.
pub(crate) const fn pack(next: u32, end: u32) -> u64 {
    (next as u64) << 32 | end as u64
}

pub(crate) const fn unpack(word: u64) -> (u32, u32) {
    ((word >> 32) as u32, word as u32)
}

/// The first item of the word and what is left.
pub(crate) const fn take_first(word: u64) -> Option<(u32, u64)> {
    let (next, end) = unpack(word);
    if next >= end {
        return None;
    }
    Some((next, pack(next + 1, end)))
}

/// What stays in the word and the larger half from its back. At least one item
/// always stays with the owner so thieves never steal or ping-pong a sole item.
pub(crate) const fn take_half(word: u64) -> Option<(u64, u64)> {
    let (next, end) = unpack(word);
    if next >= end || end - next < 2 {
        return None;
    }
    let middle = next + (end - next) / 2;
    Some((pack(next, middle), pack(middle, end)))
}

/// One word for each worker, on a cache line of its own.
pub(crate) struct Shares {
    words: Box<[Padded<AtomicU64>]>,
    /// How many words have items (plus in-flight refills publishing stolen items).
    /// Without any, nobody needs to look.
    open: AtomicUsize,
}

impl Shares {
    /// `None` if chunks stay whole, because they have one item or their
    /// indices do not fit in a word.
    pub(crate) fn new(len: usize, grain: usize, workers: usize) -> Option<Self> {
        (grain > 1 && u32::try_from(len).is_ok()).then(|| Self {
            words: (0..workers).map(|_| Padded(AtomicU64::new(0))).collect(),
            open: AtomicUsize::new(0),
        })
    }

    /// Offer the items `lo..hi` of a chunk. The word of `worker` is empty.
    pub(crate) fn put(&self, worker: usize, lo: usize, hi: usize) {
        if lo >= hi {
            return;
        }
        if let Some(slot) = self.words.get(worker) {
            self.open.fetch_add(1, Ordering::AcqRel);
            slot.0.store(pack(lo as u32, hi as u32), Ordering::Release);
        }
    }

    /// Approximate number of items currently remaining in `worker`'s word.
    pub(crate) fn remaining(&self, worker: usize) -> usize {
        let Some(slot) = self.words.get(worker) else {
            return 0;
        };
        let (next, end) = unpack(slot.0.load(Ordering::Acquire));
        end.saturating_sub(next) as usize
    }

    #[cfg(any(test, kani, feature = "kani-check"))]
    pub(crate) fn open_count(&self) -> usize {
        self.open.load(Ordering::Acquire)
    }

    /// The next item of `worker`.
    pub(crate) fn next(&self, worker: usize) -> Option<usize> {
        self.change(worker, take_first).map(|item| item as usize)
    }

    /// Move half of what another worker has to the empty word of `worker`.
    pub(crate) fn refill(&self, worker: usize, failed: &AtomicBool) -> bool {
        let count = self.words.len();
        if count <= 1 || self.open.load(Ordering::Acquire) == 0 || failed.load(Ordering::Acquire) {
            return false;
        }
        // Reserve `worker`'s open count before stealing so `self.open` never
        // transiently drops to zero if the victim finishes its remaining item
        // before `taken` is stored in `words[worker]`.
        self.open.fetch_add(1, Ordering::AcqRel);
        for step in 1..count {
            let other = (worker + step) % count;
            let half = |word| take_half(word).map(|(kept, taken)| (taken, kept));
            if let Some(taken) = self.change(other, half) {
                if let Some(slot) = self.words.get(worker) {
                    slot.0.store(taken, Ordering::Release);
                }
                return true;
            }
        }
        self.open.fetch_sub(1, Ordering::AcqRel);
        false
    }

    /// Replace a word by the second part of `take`. The first is the answer.
    fn change<T>(&self, worker: usize, take: impl Fn(u64) -> Option<(T, u64)>) -> Option<T> {
        let place = &self.words.get(worker)?.0;
        let mut word = place.load(Ordering::Acquire);
        loop {
            let (taken, rest) = take(word)?;
            match place.compare_exchange_weak(word, rest, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    let (next, end) = unpack(rest);
                    if next == end {
                        self.open.fetch_sub(1, Ordering::AcqRel);
                    }
                    return Some(taken);
                }
                Err(now) => word = now,
            }
        }
    }
}
