//! The range contract covers the entire usize domain. The caller checks
//! two consecutive claims from one shared cursor. Kani serializes atomics,
//! so a native test also races two workers against that same implementation.
use crate::collections::array_par::shares::{pack, take_first, take_half, unpack};
use crate::collections::array_par::{chunk_range, claim_chunk};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Stay within the unprocessed suffix. Only the last range may be short.
/// This specification never adds grain to a possibly large start index.
pub(crate) const fn exact_chunk(
    start: usize,
    grain: usize,
    len: usize,
    range: Option<(usize, usize)>,
) -> bool {
    match range {
        Some((lo, hi)) => {
            lo == start
                && start < len
                && lo <= hi
                && hi <= len
                && hi - lo <= grain
                && (hi == len || hi - lo == grain)
        }
        None => start >= len,
    }
}

fn check_range(start: usize, grain: usize, len: usize) {
    let range = chunk_range(start, grain, len);
    assert!(
        exact_chunk(start, grain, len, range),
        "a chunk ends at the full grain or the end of the array"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            start == 4 && grain == 4 && len == 8 && range == Some((4, 8)),
            "exact fit"
        );
        kani::cover!(
            start == 8 && grain == 4 && len == 10 && range == Some((8, 10)),
            "partial tail"
        );
        kani::cover!(
            start == usize::MAX - 1
                && grain > 1
                && len == usize::MAX
                && range == Some((start, len)),
            "the full grain would wrap"
        );
        kani::cover!(
            start > len && range.is_none(),
            "a worker arrives after the tail"
        );
    }
}

#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::collections::array_par::chunk_range)
)]
pub(super) fn proof_array_chunk_contract() {
    #[cfg(kani)]
    check_range(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for start in [0, 1, 4, 8, 11, usize::MAX - 1, usize::MAX] {
        for len in [0, 4, 8, 10, usize::MAX] {
            for grain in [0, 1, 4, 9, usize::MAX] {
                check_range(start, grain, len);
            }
        }
    }
}

fn check_shares(next: u32, end: u32) {
    let word = pack(next, end);
    assert!(unpack(word) == (next, end), "a word keeps both ends");
    let first = take_first(word);
    let half = take_half(word);
    if next == end {
        assert!(
            first.is_none() && half.is_none(),
            "an empty word has no item"
        );
        return;
    }
    assert!(
        first == Some((next, pack(next + 1, end))),
        "a worker takes the first item and leaves the others"
    );
    let Some((kept, taken)) = half else {
        panic!("a word with items can be divided");
    };
    let ((from, middle), (start, to)) = (unpack(kept), unpack(taken));
    assert!(
        from == next && middle == start && to == end && from <= middle,
        "the two halves meet and lose no item"
    );
    assert!(
        start < to && to - start >= middle - from,
        "the idle worker gets the larger half"
    );
    #[cfg(kani)]
    {
        kani::cover!(from == middle, "the last item moves");
        kani::cover!(end == u32::MAX && next == 0, "all indices of a word");
    }
}

/// Both changes of a word, for all items that it can hold. Each is stored with
/// one compare-exchange, so every item leaves the word once.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_array_shares_divide_exactly() {
    #[cfg(kani)]
    {
        let end = kani::any();
        let next = kani::any();
        kani::assume(next <= end);
        check_shares(next, end);
    }
    #[cfg(not(kani))]
    for (next, end) in [
        (0, 0),
        (0, 1),
        (3, 10),
        (7, 7),
        (0, u32::MAX),
        (u32::MAX - 1, u32::MAX),
    ] {
        check_shares(next, end);
    }
}

fn check_claims(start: usize, grain: usize, len: usize, stop: bool) {
    let cursor = AtomicUsize::new(start);
    let failed = AtomicBool::new(false);
    let first = claim_chunk(&cursor, &failed, grain, len);
    let middle = start + grain.min(len - start);
    assert!(
        first == (start < len).then_some((start, middle)),
        "the first worker receives the requested prefix"
    );
    let after_first = cursor.load(Ordering::Relaxed);
    if stop {
        failed.store(true, Ordering::Release);
    }
    let second = claim_chunk(&cursor, &failed, grain, len);
    if stop {
        assert!(
            second.is_none() && cursor.load(Ordering::Relaxed) == after_first,
            "a worker observing failure must leave the cursor untouched"
        );
    } else {
        let end = middle + grain.min(len - middle);
        assert!(
            second == (middle < len).then_some((middle, end)),
            "the next worker resumes at the exact boundary or stops"
        );
    }
    #[cfg(kani)]
    {
        kani::cover!(
            len == 64 && grain == 4 && second == Some((4, 8)),
            "adjacent chunks"
        );
        kani::cover!(
            len == 17 && grain == 2 && second == Some((16, 17)),
            "second worker takes the tail"
        );
        kani::cover!(
            stop && middle < len && second.is_none(),
            "failure leaves work unclaimed"
        );
        kani::cover!(
            len == usize::MAX
                && start == len - 7
                && grain == len / 8
                && first == Some((start, len))
                && !stop
                && second.is_none(),
            "an oversized job stays exhausted"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub_verified(crate::collections::array_par::chunk_range))]
#[cfg_attr(kani, kani::unwind(3))]
pub(super) fn proof_array_chunk_claims() {
    #[cfg(kani)]
    {
        let len: usize = kani::any();
        // The job chooses at least one element and at most one eighth
        // of the array per worker. Include every possible first index.
        let grain = kani::any::<usize>().clamp(1, (len / 8).max(1));
        check_claims(kani::any::<usize>().min(len), grain, len, kani::any());
    }
    #[cfg(not(kani))]
    for (start, grain, len) in [
        (0, 1, 0),
        (0, 4, 64),
        (14, 2, 17),
        (9, 1, 10),
        (usize::MAX - 7, usize::MAX / 8, usize::MAX),
        (0, usize::MAX / 8, usize::MAX),
    ] {
        check_claims(start, grain, len, true);
        check_claims(start, grain, len, false);
    }
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    proof_array_chunk_contract();
    proof_array_chunk_claims();
    proof_array_shares_divide_exactly();
}

#[test]
fn chunk_ranges_and_worker_claims() {
    smoke();
}
