//! Inserting and removing one element. Each byte value names its own claim
//! in the callback log, so a lost, doubled or misplaced element shows up in
//! either the result or the log. `fixtures` lists the event digits.
use super::fixtures::{BYTE_OPS, EVENTS, pair, retire, retire_original};
#[cfg(kani)]
use super::{fixtures, reject_bounds};
use crate::collections::array::{rt_array_data_ptr, rt_array_len, rt_array_new};
use crate::collections::array_edit::{insertion_index, rt_array_insert, rt_array_remove};
use core::{ptr, sync::atomic::Ordering::Relaxed};

pub(super) fn run_smoke_proofs() {
    proof_insertion_index_contract();
    proof_array_insert_order();
    proof_array_remove_claims();
}

#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::collections::array_edit::insertion_index)
)]
pub(in crate::kani_proofs) fn proof_insertion_index_contract() {
    #[cfg(kani)]
    check_index(kani::any(), kani::any());
    #[cfg(not(kani))]
    for index in [isize::MIN, -1, 0, 1, 2, 3, isize::MAX] {
        for len in [0, 2, usize::MAX] {
            check_index(index, len);
        }
    }
}

fn check_index(index: isize, len: usize) {
    let at = insertion_index(index, len);
    assert!(at <= len, "insertion past the end");
    #[cfg(kani)]
    {
        kani::cover!(index < 0 && at == 0, "before the start");
        kani::cover!(index > 0 && at == len && len > 0, "at or past the end");
        kani::cover!(at > 0 && at < len, "between two elements");
    }
}

/// The new element lands at the clamped index and the others keep their
/// order. A unique buffer takes one claim. A shared one also needs a claim
/// for every element it copies.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        fixtures::reject_nested_drop
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta)
)]
#[cfg_attr(kani, kani::stub(crate::trap::at_caller, reject_bounds))]
pub(in crate::kani_proofs) fn proof_array_insert_order() {
    #[cfg(kani)]
    check_insert(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for index in [isize::MIN, 0, 1, 2, isize::MAX] {
        check_insert(0x24, index, false);
        check_insert(0x24, index, true);
    }
}

fn check_insert(value: u8, index: isize, copy: bool) {
    let first = value & 127;
    let added = first ^ 1;
    // SAFETY: The fixture initializes both slots before publishing the
    // length. A copied array leaves exactly one owner of the original.
    unsafe {
        let old = rt_array_new(3, &BYTE_OPS);
        let slots = rt_array_data_ptr(old).cast_mut();
        slots.write(first);
        slots.add(1).write(!first);
        (*old).len = 2;
        if copy {
            (*old).header.count.store(2, Relaxed);
        }
        EVENTS.store(0, Relaxed);
        let next = rt_array_insert(old, ptr::from_ref(&added), &BYTE_OPS, index);
        assert!(rt_array_len(next) == 3, "insert changed the wrong length");
        let data = rt_array_data_ptr(next);
        let result = [data.read(), data.add(1).read(), data.add(2).read()];
        let expected = match index {
            ..=0 => [added, first, !first],
            1 => [first, added, !first],
            2.. => [first, !first, added],
        };
        assert!(result == expected, "insert lost the order");
        assert!((next != old) == copy, "insert chose wrong storage");
        assert!(
            EVENTS.load(Relaxed) == if copy { 112 } else { 1 },
            "insert retained wrong claims"
        );
        retire(next);
        if copy {
            retire_original(old, first);
        }
    }
    #[cfg(kani)]
    {
        kani::cover!(!copy && index == 0, "shift every element in place");
        kani::cover!(copy && index == 1, "split a shared array");
        kani::cover!(!copy && index > 2, "clamp to the end");
    }
}

/// Removing from a unique buffer releases only the removed element. Copying
/// a shared one retains only those that remain. A missing index does neither.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        fixtures::reject_nested_drop
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta)
)]
pub(in crate::kani_proofs) fn proof_array_remove_claims() {
    #[cfg(kani)]
    check_remove(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for index in [isize::MIN, -1, 0, 1, 2, isize::MAX] {
        check_remove(0x24, index, false);
        check_remove(0x24, index, true);
    }
}

fn check_remove(value: u8, index: isize, copy: bool) {
    let first = value & 127;
    let old = pair(first, copy);
    // SAFETY: Removal consumes one of the fixture's claims. The snapshot
    // keeps the other one and both of its elements.
    unsafe {
        let next = rt_array_remove(old, index);
        let events = EVENTS.load(Relaxed);
        if index == 0 || index == 1 {
            let kept = if index == 0 { !first } else { first };
            assert!(
                rt_array_len(next) == 1 && rt_array_data_ptr(next).read() == kept,
                "remove kept the wrong element"
            );
            assert!((next != old) == copy, "remove chose wrong storage");
            let expected = match (copy, index) {
                (false, 0) => 3,
                (false, _) => 4,
                (true, 0) => 2,
                (true, _) => 1,
            };
            assert!(events == expected, "remove changed wrong claims");
            retire(next);
            if copy {
                retire_original(old, first);
            }
        } else {
            assert!(
                next == old && events == 0,
                "a missing index changed the array"
            );
            if copy {
                (*old).header.count.store(1, Relaxed);
            }
            retire_original(old, first);
        }
    }
    #[cfg(kani)]
    {
        kani::cover!(!copy && index == 0, "close the gap in place");
        kani::cover!(copy && index == 1, "copy around the removed element");
        kani::cover!(index < 0, "before the start");
        kani::cover!(index > 1, "past the end");
    }
}
