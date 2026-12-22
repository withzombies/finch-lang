//! Inserting and removing one element. Each byte value names its own claim
//! in the callback log, so a lost, doubled or misplaced element shows up in
//! either the result or the log. `fixtures` lists the event digits.
#[cfg(kani)]
use super::fixtures;
use super::fixtures::{BYTE_OPS, EVENTS, pair, retire, retire_original};
use crate::collections::array::{
    read_array_meta, rt_array_data_ptr, rt_array_len, rt_array_new, rt_array_push,
};
use crate::collections::array_edit::{
    insertion_index, move_last_to, rt_array_insert, rt_array_remove,
};
use crate::kani_proofs::table::{both_choices, no_leak};
use core::{ptr, sync::atomic::Ordering::Relaxed};

pub(super) fn run_smoke_proofs() {
    proof_insertion_index_contract();
    proof_array_move_last();
    proof_array_push_second();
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

/// Moving the last element down keeps the order of all the others, without
/// touching their claims.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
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
pub(in crate::kani_proofs) fn proof_array_move_last() {
    #[cfg(kani)]
    check_move(kani::any(), kani::any_where(|at| *at < 3));
    #[cfg(not(kani))]
    for index in 0..3 {
        check_move([1, 2, 3], index);
    }
}

fn check_move(values: [u8; 3], index: usize) {
    // SAFETY: The fixture initializes all three slots before publishing the
    // length and is the buffer's only owner.
    unsafe {
        let array = rt_array_new(3, &BYTE_OPS);
        let slots = rt_array_data_ptr(array).cast_mut().cast::<[u8; 3]>();
        slots.write(values);
        (*array).len = 3;
        EVENTS.store(0, Relaxed);
        move_last_to(array, &read_array_meta(array), index);
        let [first, second, last] = values;
        let expected = match index {
            0 => [last, first, second],
            1 => [first, last, second],
            _ => values,
        };
        assert!(slots.read() == expected, "insert lost the order");
        assert!(EVENTS.load(Relaxed) == 0, "moving changed a claim");
        retire(array);
    }
    #[cfg(kani)]
    {
        kani::cover!(index == 0 && values == [1, 2, 3], "shift every element");
        kani::cover!(index == 1, "shift one element");
        kani::cover!(index == 2, "already in place");
    }
}

/// A second element is a copy of the first one, read from its slot in the old
/// array. Growth moves the first element and a shared array lends it, so both
/// need the old slot until the new element is stored.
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
pub(in crate::kani_proofs) fn proof_array_push_second() {
    both_choices(|copy| both_choices(|full| check_second(copy, full)));
}

fn check_second(copy: bool, full: bool) {
    let first = 5u8;
    // SAFETY: The fixture initializes the slot before publishing the length.
    // The slot is live on entry, and afterwards only with a second claim.
    unsafe {
        let old = rt_array_new(if full { 1 } else { 2 }, &BYTE_OPS);
        let slot = rt_array_data_ptr(old).cast_mut();
        slot.write(first);
        (*old).len = 1;
        if copy {
            (*old).header.count.store(2, Relaxed);
        }
        EVENTS.store(0, Relaxed);
        let next = rt_array_push(old, slot, &BYTE_OPS);
        let in_place = !copy && !full;
        assert!((next == old) == in_place, "push chose wrong storage");
        assert!(
            EVENTS.load(Relaxed) == if copy { 11 } else { 1 },
            "push retained wrong claims"
        );
        let data = rt_array_data_ptr(next);
        assert!(
            rt_array_len(next) == 2 && data.read() == first && data.add(1).read() == first,
            "push lost an element"
        );
        retire(next);
        if copy {
            assert!(
                rt_array_len(old) == 1 && slot.read() == first,
                "old snapshot changed"
            );
            retire(old);
        }
    }
    no_leak();
    #[cfg(kani)]
    {
        kani::cover!(!copy && !full, "append in place");
        kani::cover!(!copy && full, "move to a larger array");
        kani::cover!(copy && !full, "copy a shared array");
        kani::cover!(copy && full, "copy a full shared array");
    }
}

/// Stands in for an append with spare capacity, so that the solver can check
/// every index and value. `proof_array_push_second` runs the real append.
// SAFETY: The caller owns `buf` with room for one more byte.
#[cfg(kani)]
unsafe extern "C" fn append_byte(
    buf: *mut finch_abi::BufferHeader,
    elem: *const u8,
    _: *const crate::collections::ElemOps,
) -> *mut finch_abi::BufferHeader {
    // SAFETY: See above. The new slot is written before it is published.
    unsafe {
        let len = (*buf).len;
        assert!(len < (*buf).cap, "model needs spare capacity");
        rt_array_data_ptr(buf)
            .cast_mut()
            .add(len)
            .write(elem.read());
        (*buf).len = len + 1;
    }
    buf
}

/// An insertion measures the array before it appends, clamps the index to
/// that length and moves the new element there.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::rt_array_push, append_byte)
)]
pub(in crate::kani_proofs) fn proof_array_insert_order() {
    #[cfg(kani)]
    check_insert(kani::any(), kani::any(), false);
    #[cfg(not(kani))]
    for index in [isize::MIN, 0, 1, 2, isize::MAX] {
        check_insert(0x24, index, false);
        check_insert(0x24, index, true);
    }
}

fn check_insert(value: u8, index: isize, copy: bool) {
    let first = value & 127;
    let added = !first;
    // SAFETY: The fixture initializes the slot before publishing the length.
    // A copied array leaves exactly one owner of the original.
    unsafe {
        let old = rt_array_new(2, &BYTE_OPS);
        let slot = rt_array_data_ptr(old).cast_mut();
        slot.write(first);
        (*old).len = 1;
        if copy {
            (*old).header.count.store(2, Relaxed);
        }
        EVENTS.store(0, Relaxed);
        let next = rt_array_insert(old, ptr::from_ref(&added), &BYTE_OPS, index);
        assert!(rt_array_len(next) == 2, "insert changed the wrong length");
        let data = rt_array_data_ptr(next);
        let expected = if index <= 0 {
            [added, first]
        } else {
            [first, added]
        };
        assert!(
            [data.read(), data.add(1).read()] == expected,
            "insert chose the wrong position"
        );
        assert!((next != old) == copy, "insert chose wrong storage");
        #[cfg(not(kani))]
        assert!(
            EVENTS.load(Relaxed) == if copy { 21 } else { 2 },
            "insert retained wrong claims"
        );
        retire(next);
        if copy {
            assert!(
                rt_array_len(old) == 1 && slot.read() == first,
                "old snapshot changed"
            );
            retire(old);
        }
    }
    #[cfg(kani)]
    {
        kani::cover!(index < 0, "clamp to the start");
        kani::cover!(index == 1, "insert at the end");
        kani::cover!(index > 1, "clamp to the end");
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
