use super::shares::Shares;
use super::{AtomicBool, AtomicUsize, auto_grain, claim_chunk};
use crate::collections::array::{array_elem_ops_copy, compute_array_layout};

#[test]
fn a_zero_size_array_cannot_reissue_work_after_its_last_chunk() {
    // A zero-size element costs no bytes. The ABI describes this entire
    // logical range without allocating an oversized backing store.
    let len = usize::MAX;
    assert!(compute_array_layout(len, array_elem_ops_copy::<()>()).is_some());
    assert!(compute_array_layout(len, array_elem_ops_copy::<u8>()).is_none());
    let grain = auto_grain(len, 1);
    let cursor = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let next = || claim_chunk(&cursor, &failed, grain, len);
    for index in 0..8 {
        assert_eq!(next(), Some((index * grain, (index + 1) * grain)));
    }
    assert_eq!(next(), Some((8 * grain, len)));
    assert_eq!(
        next(),
        None,
        "a completed job must never hand out an old chunk"
    );
}

#[test]
fn workers_partition_short_tails_without_duplicate_or_missing_indices() {
    use std::sync::Barrier;
    use std::thread;
    for len in [5, 1_003, usize::MAX] {
        let grain = auto_grain(len, 2);
        let cursor = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let ready = Barrier::new(2);
        let worker = || {
            let mut chunks = Vec::new();
            ready.wait();
            while let Some(interval) = claim_chunk(&cursor, &failed, grain, len) {
                chunks.push(interval);
                assert!(chunks.len() <= len.div_ceil(grain));
                thread::yield_now();
            }
            chunks
        };
        let mut chunks = thread::scope(|scope| {
            let peer = scope.spawn(worker);
            let mut chunks = worker();
            chunks.extend(peer.join().expect("peer completed"));
            chunks
        });
        chunks.sort_unstable();
        let mut next = 0;
        for (lo, hi) in chunks {
            assert_eq!(lo, next);
            assert_eq!(hi - lo, (len - lo).min(grain));
            next = hi;
        }
        assert_eq!(next, len);
    }
}

#[test]
fn ordinary_jobs_have_room_for_one_miss_per_worker() {
    let limit = isize::MAX as usize;
    for len in [1, 4, 8, 15, 16, 17, 255, 256, limit - 1, limit] {
        for workers in [1, 2, 7, 64, len, limit, usize::MAX / 8, usize::MAX] {
            let grain = auto_grain(len, workers);
            let hits = len.div_ceil(grain);
            let participants = 1 + super::helper_count(len, grain, workers);
            let maximum = (hits as u128 + participants as u128) * grain as u128;
            assert!(maximum <= usize::MAX as u128);
        }
    }
}

/// Every worker takes items from its own word and then from the others.
#[test]
fn shared_chunks_hand_out_every_item_once() {
    use std::sync::Barrier;
    use std::thread;
    const WORKERS: usize = 4;
    let len = if cfg!(miri) { 60 } else { 20_000 };
    for grain in [2, 7, len / 2, len] {
        let shares = Shares::new(len, grain, WORKERS).expect("divisible chunks");
        let cursor = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let ready = Barrier::new(WORKERS);
        let work = |worker: usize| {
            let mut items = Vec::new();
            ready.wait();
            loop {
                if let Some((lo, hi)) = claim_chunk(&cursor, &failed, grain, len) {
                    shares.put(worker, lo, hi);
                } else if !shares.refill(worker, &failed) {
                    return items;
                }
                let mut last = None;
                while let Some(item) = shares.next(worker) {
                    assert!(
                        last.is_none_or(|last| item == last + 1),
                        "a run has no gaps"
                    );
                    last = Some(item);
                    items.push(item);
                    if item % 3 == 0 {
                        thread::yield_now();
                    }
                }
            }
        };
        let work = &work;
        let mut items: Vec<_> = thread::scope(|scope| {
            let tasks: Vec<_> = (0..WORKERS).map(|w| scope.spawn(move || work(w))).collect();
            let done = tasks.into_iter().map(|t| t.join().expect("a worker"));
            done.flatten().collect()
        });
        items.sort_unstable();
        assert!(items.iter().copied().eq(0..len), "grain {grain}");
    }
}

#[test]
fn chunks_stay_whole_if_their_items_cannot_be_named() {
    assert!(Shares::new(10, 1, 4).is_none());
    assert!(Shares::new(usize::MAX, 9, 4).is_none());
    assert!(Shares::new(u32::MAX as usize, 9, 4).is_some());
}

#[test]
fn a_failed_job_divides_nothing() {
    let shares = Shares::new(100, 50, 2).expect("divisible chunks");
    shares.put(0, 0, 50);
    assert!(!shares.refill(1, &AtomicBool::new(true)));
    assert!(shares.refill(1, &AtomicBool::new(false)));
    assert_eq!((shares.next(0), shares.next(1)), (Some(0), Some(25)));
}

#[test]
fn sole_item_never_ping_pongs_and_open_never_drops_to_zero_early() {
    let failed = AtomicBool::new(false);
    let shares = Shares::new(10, 2, 3).expect("divisible chunks");

    // 1. A 1-item slot is never stolen and `open` stays 1 until its owner drains it.
    shares.put(0, 5, 6);
    assert_eq!(shares.open_count(), 1);
    assert!(!shares.refill(1, &failed));
    assert_eq!(shares.open_count(), 1);
    assert_eq!(shares.next(0), Some(5));
    assert_eq!(shares.open_count(), 0);

    // 2. A 2-item slot splits cleanly (1 kept, 1 stolen), keeping `open` > 0
    // even after the victim finishes its sole remaining item first.
    shares.put(0, 2, 4);
    assert_eq!(shares.open_count(), 1);
    assert!(shares.refill(1, &failed));
    assert_eq!(shares.open_count(), 2);
    // Neither 1-item slot can be stolen by worker 2, while `open` stays 2.
    assert!(!shares.refill(2, &failed));
    assert_eq!(shares.open_count(), 2);
    assert_eq!(shares.next(0), Some(2));
    assert_eq!(shares.next(0), None);
    assert_eq!(shares.open_count(), 1);
    assert_eq!(shares.next(1), Some(3));
    assert_eq!(shares.next(1), None);
    assert_eq!(shares.open_count(), 0);
}
