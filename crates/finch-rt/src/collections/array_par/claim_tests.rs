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
