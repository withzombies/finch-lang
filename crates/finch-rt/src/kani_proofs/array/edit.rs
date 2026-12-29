//! Array edits. The byte fixtures log retains and releases by the high bit
//! of each element. Read the resulting bytes too, since distinct elements
//! can log the same event.
#[cfg(kani)]
use super::fixtures;
use super::fixtures::{BYTE_OPS, EVENTS, LEAF, OPS, pair, retire, retire_original};
use crate::collections::array::{
    alloc_array_buffer, array_elem_ops_copy, array_elem_ptr, array_free_storage_only,
    compute_array_layout, enlarge, read_array_meta, rt_array_data_ptr, rt_array_len, rt_array_new,
    rt_array_push, rt_array_set,
};
#[cfg(kani)]
use crate::collections::array_edit::share_children;
use crate::collections::array_edit::{
    insertion_index, rt_array_append_all, rt_array_insert, rt_array_remove,
};
#[cfg(not(kani))]
use crate::kani_proofs::kani;
use crate::kani_proofs::table::{both_choices, both_owner_counts, no_leak};
use core::{ptr, sync::atomic::Ordering::Relaxed};
use finch_abi::ObjHeader;
use finch_abi::collections::array_data_offset;

pub(super) fn run_smoke_proofs() {
    proof_insertion_index_contract();
    proof_array_enlarge();
    proof_array_enlarge_large();
    proof_array_push_second();
    proof_array_push_with_room();
    proof_array_direct_read();
    proof_array_direct_edit();
    proof_array_append_all();
    proof_array_append_all_with_room();
    proof_array_spare_capacity();
    proof_array_append_alias();
    proof_array_append_shared();
    proof_array_insert_order();
    proof_array_insert_full();
    proof_array_insert_full_start();
    proof_array_insert_full_end();
    proof_array_insert_copy();
    proof_array_remove_claims();
    proof_array_shared_edit();
    proof_array_shared_set();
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

/// A full array moves to a larger allocation with its elements. No claim
/// changes, and the metadata describes the layout that has to be freed.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta)
)]
pub(in crate::kani_proofs) fn proof_array_enlarge() {
    let values: [u8; 2] = [kani::any(), kani::any()];
    // SAFETY: The fixture initializes both slots and is the only owner.
    unsafe {
        let old = rt_array_new(2, &BYTE_OPS);
        rt_array_data_ptr(old)
            .cast_mut()
            .cast::<[u8; 2]>()
            .write(values);
        (*old).len = 2;
        EVENTS.store(0, Relaxed);
        let next = enlarge(old, &read_array_meta(old), 3);
        assert!(
            (*next).len == 2 && (*next).cap == 4,
            "enlarge to twice the size"
        );
        assert!(
            rt_array_data_ptr(next).cast::<[u8; 2]>().read() == values,
            "enlarge lost an element"
        );
        assert!(EVENTS.load(Relaxed) == 0, "enlarging changed a claim");
        let layout = compute_array_layout(4, BYTE_OPS).map(|(_, layout)| layout.size());
        assert!(
            layout == Some(read_array_meta(next).total_alloc_size),
            "the metadata has the new layout"
        );
        retire(next);
    }
    no_leak();
    #[cfg(kani)]
    kani::cover!(values == [1, 2], "move two elements");
}

/// An array of at least 4096 bytes grows through a reallocation, which has to
/// keep both ends and leave room for every new slot. Kani copies as many bytes
/// as the old layout has, so one that is too large reads past the allocation.
/// Miri compares the whole layout.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta)
)]
pub(in crate::kani_proofs) fn proof_array_enlarge_large() {
    const FULL: usize = 4096;
    let ends: [u8; 2] = [kani::any(), kani::any()];
    // SAFETY: The fixture is the only owner. It reads only the two slots that
    // it initialized, and writes to the last slot of the larger array.
    unsafe {
        let old = rt_array_new(FULL, &BYTE_OPS);
        let slots = rt_array_data_ptr(old).cast_mut();
        slots.write(ends[0]);
        slots.add(FULL - 1).write(ends[1]);
        (*old).len = FULL;
        EVENTS.store(0, Relaxed);
        let next = enlarge(old, &read_array_meta(old), FULL + 1);
        assert!(
            (*next).len == FULL && (*next).cap == 2 * FULL,
            "enlarge to twice the size"
        );
        let slots = rt_array_data_ptr(next).cast_mut();
        assert!(
            [slots.read(), slots.add(FULL - 1).read()] == ends,
            "enlarge lost an element"
        );
        slots.add(2 * FULL - 1).write(0);
        assert!(EVENTS.load(Relaxed) == 0, "enlarging changed a claim");
        retire(next);
    }
    no_leak();
    #[cfg(kani)]
    kani::cover!(ends == [1, 2], "reallocate a large array");
}

/// Push a copy of the only element in a full array. The source slot may
/// move during growth. A second owner must keep the old slot alive.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::solver(minisat),
    kani::unwind(2),
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        fixtures::reject_nested_drop
    ),
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    ),
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta),
    kani::stub(
        crate::collections::array::with_aligned_temp,
        crate::kani_proofs::table::byte_temp
    ),
    kani::stub(crate::collections::array::enlarge, fixtures::enlarge_bytes)
)]
pub(in crate::kani_proofs) fn proof_array_push_second() {
    push_cases(true);
}

/// With room for a second element, only another owner can force a copy.
/// Separate the two capacities so each proof has one allocation size.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::solver(minisat),
    kani::unwind(2),
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        fixtures::reject_nested_drop
    ),
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    ),
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta),
    kani::stub(crate::collections::array::enlarge, reject_growth)
)]
pub(in crate::kani_proofs) fn proof_array_push_with_room() {
    push_cases(false);
}

fn push_cases(full: bool) {
    both_owner_counts(|copy| {
        #[cfg(kani)]
        check_second(kani::any(), copy, full);
        #[cfg(not(kani))]
        for first in [0, 5, 127, 128, 255] {
            check_second(first, copy, full);
        }
    });
}

fn check_second(first: u8, copy: bool, full: bool) {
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
        // Enlarging may keep the address or change it.
        assert!(
            (next == old) != copy || (full && !copy),
            "push chose wrong storage"
        );
        let retain = if first < 128 { 1 } else { 2 };
        assert!(
            EVENTS.load(Relaxed) == if copy { 11 * retain } else { retain },
            "push retained wrong claims"
        );
        assert!(full || (*next).cap == 2, "push must keep spare capacity");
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
        kani::cover!(!copy && first == 0, "the only owner appends zero");
        kani::cover!(
            copy && first == u8::MAX,
            "another owner keeps the largest byte"
        );
    }
}

/// Compiled code finds an element from the handle, the index and the type
/// alone. The runtime stores it there, whatever the type demands.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub(in crate::kani_proofs) fn proof_array_direct_read() {
    check_direct_read::<u8>(kani::any(), kani::any());
    check_direct_read::<(u8, i64)>((kani::any(), 1), (kani::any(), 2));
    check_direct_read::<u128>(kani::any(), kani::any());
}

fn check_direct_read<T: Copy + PartialEq>(first: T, second: T) {
    let ops = array_elem_ops_copy::<T>();
    let array = alloc_array_buffer(2, ops);
    // SAFETY: The new array has room for two elements of this type and one
    // owner, which frees it at the end.
    unsafe {
        let meta = read_array_meta(array);
        array_elem_ptr(array, &meta, 0).cast::<T>().write(first);
        array_elem_ptr(array, &meta, 1).cast::<T>().write(second);
        (*array).len = 2;
        // The two steps of `lower/elements.rs` in finch-codegen.
        let start = array.cast::<u8>().add(array_data_offset(align_of::<T>()));
        let element = |index: usize| start.add(index * size_of::<T>()).cast::<T>().read();
        assert!(
            element(0) == first && element(1) == second,
            "compiled code reads what the runtime stored"
        );
        array_free_storage_only(array.cast());
    }
    #[cfg(kani)]
    kani::cover!(first != second, "two different elements");
}

/// Compiled code edits an array of plain values itself if its count is one
/// and nothing borrows it. The runtime has to come to the same decision and
/// the same array.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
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
    kani::stub(crate::collections::array::read_array_meta, fixtures::plain_meta)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::array::with_aligned_temp,
        crate::kani_proofs::table::byte_temp
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::enlarge, fixtures::enlarge_bytes)
)]
#[cfg_attr(kani, kani::stub(crate::trap::at_caller, super::reject_bounds))]
pub(in crate::kani_proofs) fn proof_array_direct_edit() {
    both_choices(|push| check_direct_edit(push, kani::any()));
}

fn check_direct_edit(push: bool, value: u8) {
    let ops = array_elem_ops_copy::<u8>();
    // SAFETY: Both arrays have room for two bytes and one owner. The first
    // byte is initialized before the length covers it.
    unsafe {
        let [compiled, runtime] = [(); 2].map(|()| {
            let array = alloc_array_buffer(2, ops);
            rt_array_data_ptr(array).cast_mut().write(7);
            (*array).len = 1;
            array
        });
        let private = (*compiled).header.count.load(Relaxed) == 1
            && (*compiled).foreign_borrows.load(Relaxed) == 0;
        assert!(private, "a new array belongs to one task");
        // The steps of `lower/elements.rs` in finch-codegen.
        let index = usize::from(push);
        let start = compiled.cast::<u8>().add(array_data_offset(1));
        start.add(index).write(value);
        if push {
            (*compiled).len += 1;
        }
        let edited = if push {
            rt_array_push(runtime, &raw const value, &raw const ops)
        } else {
            rt_array_set(runtime, 0, &raw const value)
        };
        assert!(
            edited == runtime,
            "the runtime edits in place where compiled code does"
        );
        assert!(
            (*edited).len == (*compiled).len
                && (*edited).header.count.load(Relaxed) == 1
                && rt_array_data_ptr(edited).add(index).read() == start.add(index).read()
                && rt_array_data_ptr(edited).read() == start.read(),
            "both edits leave the same array"
        );
        array_free_storage_only(compiled.cast());
        array_free_storage_only(edited.cast());
    }
    #[cfg(kani)]
    {
        kani::cover!(push, "append in place");
        kani::cover!(!push, "replace in place");
    }
}

/// Add both elements of `more` to a full array. Enlarge it once if it
/// has only one owner. Otherwise copy the old elements as well.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::solver(minisat),
    kani::unwind(3),
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        fixtures::reject_nested_drop
    ),
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    ),
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta),
    kani::stub(crate::collections::array::enlarge, fixtures::enlarge_bytes)
)]
pub(in crate::kani_proofs) fn proof_array_append_all() {
    append_cases(true);
}

/// The two new elements fit exactly. Neither ownership case needs growth.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::solver(minisat),
    kani::unwind(3),
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        fixtures::reject_nested_drop
    ),
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    ),
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta),
    kani::stub(crate::collections::array::enlarge, reject_growth)
)]
pub(in crate::kani_proofs) fn proof_array_append_all_with_room() {
    append_cases(false);
}

fn append_cases(full: bool) {
    both_owner_counts(|copy| {
        #[cfg(kani)]
        check_append_all(kani::any(), copy, full);
        #[cfg(not(kani))]
        for bytes in [[255, 0], [128, 0]] {
            check_append_all(bytes, copy, full);
        }
    });
}

fn check_append_all(bytes: [u8; 2], copy: bool, full: bool) {
    // The prefix and the last byte log the same retain event. Choose them
    // independently so taking the prefix from the wrong array is visible.
    let prefix = bytes[0] | 128;
    let first = bytes[1] & 127;
    // SAFETY: The fixture initializes the slot before publishing the length
    // and keeps a claim on both operands of a copy.
    unsafe {
        let more = pair(first, false);
        let old = rt_array_new(if full { 1 } else { 3 }, &BYTE_OPS);
        let slot = rt_array_data_ptr(old).cast_mut();
        slot.write(prefix);
        (*old).len = 1;
        if copy {
            (*old).header.count.store(2, Relaxed);
        }
        let next = rt_array_append_all(old, more);
        assert!(
            (next == old) != copy || (full && !copy),
            "append all chose wrong storage"
        );
        assert!(
            EVENTS.load(Relaxed) == if copy { 212 } else { 12 },
            "append all retained wrong claims"
        );
        assert!(
            full || (*next).cap == 3,
            "append all must keep spare capacity"
        );
        assert!(rt_array_len(next) == 3, "append all set a wrong length");
        // One comparison of the whole would need another round of unwinding.
        let [a, b, c] = rt_array_data_ptr(next).cast::<[u8; 3]>().read();
        assert!(
            a == prefix && b == first && c == !first,
            "append all lost the order"
        );
        retire(next);
        retire_original(more, first);
        if copy {
            assert!(
                rt_array_len(old) == 1 && slot.read() == prefix,
                "old snapshot changed"
            );
            retire(old);
        }
    }
    no_leak();
    #[cfg(kani)]
    {
        kani::cover!(!copy, "the only owner appends");
        kani::cover!(copy, "another owner keeps the original");
        kani::cover!(copy && prefix != !first, "copy two distinct ends");
    }
}

/// A shared array can hold another byte and still have a spare slot.
/// Push its only byte or append the array to itself. Both copies must
/// keep that last slot for the next edit.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::solver(minisat),
    kani::unwind(2),
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        fixtures::reject_nested_drop
    ),
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    ),
    kani::stub(crate::collections::array::read_array_meta, fixtures::plain_meta),
    kani::stub(crate::collections::array::enlarge, reject_growth)
)]
pub(in crate::kani_proofs) fn proof_array_spare_capacity() {
    #[cfg(kani)]
    check_spare_capacity(kani::any(), kani::any());
    #[cfg(not(kani))]
    both_choices(|whole| check_spare_capacity(whole, 42));
}

fn check_spare_capacity(whole: bool, byte: u8) {
    let ops = array_elem_ops_copy::<u8>();
    // SAFETY: Initialize one slot before publishing it. One of two claims
    // goes to the edit. The other keeps the source alive through both reads.
    unsafe {
        let old = rt_array_new(3, &ops);
        let slot = rt_array_data_ptr(old).cast_mut();
        slot.write(byte);
        (*old).len = 1;
        (*old).header.count.store(2, Relaxed);
        let next = if whole {
            rt_array_append_all(old, old)
        } else {
            rt_array_push(old, slot, &ops)
        };
        assert!(next != old && rt_array_len(next) == 2);
        assert!((*next).cap == 3, "a copy must keep the remaining slot");
        let data = rt_array_data_ptr(next);
        assert!(data.read() == byte && data.add(1).read() == byte);
        assert!(rt_array_len(old) == 1 && (*old).cap == 3 && slot.read() == byte);
        retire(next);
        retire(old);
    }
    no_leak();
    #[cfg(kani)]
    {
        kani::cover!(!whole, "a push leaves room");
        kani::cover!(whole, "appending the whole array leaves room");
    }
}

/// The two cases in which one array serves twice. An operand that is also the
/// old array is read to its end before a claim goes. An empty handle takes a
/// claim on the operand and copies nothing.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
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
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::enlarge, fixtures::enlarge_bytes)
)]
pub(in crate::kani_proofs) fn proof_array_append_alias() {
    both_choices(|nothing| {
        if nothing {
            check_append_to_nothing(kani::any());
        } else {
            check_append_itself(kani::any());
        }
    });
}

fn check_append_itself(value: u8) {
    let first = value & 127;
    let old = pair(first, true);
    // SAFETY: One claim is consumed. The other one keeps the operand alive.
    unsafe {
        let next = rt_array_append_all(old, old);
        assert!(next != old, "an array cannot grow while it is read");
        let [a, b, c, d] = rt_array_data_ptr(next).cast::<[u8; 4]>().read();
        assert!(
            a == first && b == !first && c == first && d == !first,
            "an array appended to itself lost an element"
        );
        assert!(
            EVENTS.load(Relaxed) == 1212 && rt_array_len(next) == 4,
            "each copy of an element has its own claim"
        );
        retire(next);
        retire_original(old, first);
    }
    no_leak();
    #[cfg(kani)]
    kani::cover!(first == 1, "append an array to itself");
}

fn check_append_to_nothing(value: u8) {
    let first = value & 127;
    let more = pair(first, false);
    // SAFETY: The result is a second claim on `more`.
    unsafe {
        assert!(rt_array_append_all(more, ptr::null_mut()) == more);
        let next = rt_array_append_all(ptr::null_mut(), more);
        assert!(
            next == more && (*more).header.count.load(Relaxed) == 2,
            "an empty handle takes a claim on the operand"
        );
        assert!(EVENTS.load(Relaxed) == 0, "no element was copied");
        (*more).header.count.store(1, Relaxed);
        retire_original(more, first);
    }
    no_leak();
    #[cfg(kani)]
    kani::cover!(first == 1, "append an array to nothing");
}

/// A shared array takes the children of a private one only after they are
/// shared. Both arrays own a claim on the child afterwards.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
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
    kani::stub(
        crate::arc::cycles::unlink_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::child_meta)
)]
pub(in crate::kani_proofs) fn proof_array_append_shared() {
    #[cfg(kani)]
    check_append_shared(kani::any());
    #[cfg(not(kani))]
    for private in [false, true] {
        check_append_shared(private);
    }
}

fn check_append_shared(private: bool) {
    let mut first = ObjHeader::new_local(&LEAF);
    let mut second = ObjHeader::new_local(&LEAF);
    first.count.store(-2, Relaxed);
    second.count.store(if private { 2 } else { -2 }, Relaxed);
    // SAFETY: This frame keeps a claim on both children. Each array owns the
    // second claim on one of them.
    unsafe {
        let array = rt_array_new(2, &OPS);
        let slots = rt_array_data_ptr(array).cast_mut().cast::<*mut ObjHeader>();
        slots.write(&raw mut first);
        (*array).len = 1;
        (*array).header.count.store(-1, Relaxed);
        let more = rt_array_new(1, &OPS);
        let child: *mut ObjHeader = &raw mut second;
        rt_array_data_ptr(more)
            .cast_mut()
            .cast::<*mut ObjHeader>()
            .write(child);
        (*more).len = 1;
        if !private {
            (*more).header.count.store(-1, Relaxed);
        }
        // Kani takes the step that differs from other appends. The smoke test
        // and Miri run the whole function.
        #[cfg(kani)]
        let next = {
            share_children(array, more, &read_array_meta(more), 1);
            assert!(
                second.count.load(Relaxed) == -2,
                "sharing a child changes no claim"
            );
            crate::arc::rt_rc_inc(child);
            slots.add(1).write(child);
            (*array).len = 2;
            array
        };
        #[cfg(not(kani))]
        let next = rt_array_append_all(array, more);
        assert!(
            next == array && (*next).header.count.load(Relaxed) == -1,
            "the only claim on a shared array edits in place"
        );
        assert!(
            second.count.load(Relaxed) == -3,
            "an appended child is shared and has a new owner"
        );
        assert!(
            first.count.load(Relaxed) == -2,
            "the old child keeps its claims"
        );
        assert!(
            (*next).len == 2 && slots.add(1).read() == child,
            "store the new child"
        );
        retire(next);
        retire(more);
    }
    #[cfg(kani)]
    {
        kani::cover!(private, "append a private child");
        kani::cover!(!private, "append a shared child");
    }
}

/// Insertion into the spare slot must neither copy nor grow this buffer.
/// A single symbolic index exercises clamping and the shift together.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array_edit::copy_with, reject_copy)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::array::with_aligned_temp,
        crate::kani_proofs::table::byte_temp
    )
)]
#[cfg_attr(kani, kani::stub(crate::collections::array::enlarge, reject_growth))]
pub(in crate::kani_proofs) fn proof_array_insert_order() {
    #[cfg(kani)]
    {
        let index: isize = kani::any();
        check_insert(kani::any(), index, false);
        kani::cover!(index < 0, "clamp to the start");
        kani::cover!(index == 0, "insert at the start");
        kani::cover!(index == 1, "insert between two elements");
        kani::cover!(index == 2, "insert at the end");
        kani::cover!(index > 2, "clamp to the end");
    }
    #[cfg(not(kani))]
    for index in [isize::MIN, -1, 0, 1, 2, 3, isize::MAX] {
        check_insert([7, 42], index, false);
    }
}

/// A full array is enlarged before the elements move. Each position has a
/// proof of its own, because three moves in new storage at once took more than
/// 8 GB. `proof_insertion_index_contract` checks every other index.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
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
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::array::with_aligned_temp,
        crate::kani_proofs::table::byte_temp
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::enlarge, fixtures::enlarge_bytes)
)]
pub(in crate::kani_proofs) fn proof_array_insert_full() {
    check_insert(kani::any(), 1, true);
    #[cfg(kani)]
    kani::cover!(true, "insert between two elements");
}

/// The same before the first element, where both others move.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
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
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::array::with_aligned_temp,
        crate::kani_proofs::table::byte_temp
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::enlarge, fixtures::enlarge_bytes)
)]
pub(in crate::kani_proofs) fn proof_array_insert_full_start() {
    check_insert(kani::any(), -1, true);
    #[cfg(kani)]
    kani::cover!(true, "clamp to the start");
}

/// The same behind the last element, where none moves.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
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
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::array::with_aligned_temp,
        crate::kani_proofs::table::byte_temp
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::enlarge, fixtures::enlarge_bytes)
)]
pub(in crate::kani_proofs) fn proof_array_insert_full_end() {
    check_insert(kani::any(), 3, true);
    #[cfg(kani)]
    kani::cover!(true, "clamp to the end");
}

/// A shared array lends its elements to the copy, which takes a claim for
/// each of them and has the new one between them.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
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
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::array::with_aligned_temp,
        crate::kani_proofs::table::byte_temp
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::enlarge, fixtures::enlarge_bytes)
)]
pub(in crate::kani_proofs) fn proof_array_insert_copy() {
    both_choices(|start| check_insert_copy(kani::any(), start));
}

fn check_insert_copy(value: u8, start: bool) {
    let first = value & 127;
    let added = !first;
    // SAFETY: The fixture initializes the slot before publishing the length.
    // The original keeps one owner.
    unsafe {
        let old = rt_array_new(2, &BYTE_OPS);
        rt_array_data_ptr(old).cast_mut().write(first);
        (*old).len = 1;
        (*old).header.count.store(2, Relaxed);
        EVENTS.store(0, Relaxed);
        let index = if start { 0 } else { 1 };
        let next = rt_array_insert(old, ptr::from_ref(&added), &BYTE_OPS, index);
        assert!(next != old && rt_array_len(next) == 2, "insert into a copy");
        let expected = if start {
            [added, first]
        } else {
            [first, added]
        };
        assert!(
            rt_array_data_ptr(next).cast::<[u8; 2]>().read() == expected,
            "insert lost the order"
        );
        assert!(EVENTS.load(Relaxed) == 21, "insert retained wrong claims");
        retire(next);
        assert!(
            rt_array_len(old) == 1 && rt_array_data_ptr(old).read() == first,
            "old snapshot changed"
        );
        retire(old);
    }
    no_leak();
    #[cfg(kani)]
    {
        kani::cover!(start, "copy behind the new element");
        kani::cover!(!start, "copy before the new element");
    }
}

fn check_insert(values: [u8; 2], index: isize, full: bool) {
    let [first, added] = values.map(|value| value & 127);
    // SAFETY: The fixture initializes both slots before publishing the length.
    unsafe {
        let old = rt_array_new(if full { 2 } else { 3 }, &BYTE_OPS);
        let slots = rt_array_data_ptr(old).cast_mut().cast::<[u8; 2]>();
        slots.write([first, !first]);
        (*old).len = 2;
        EVENTS.store(0, Relaxed);
        let next = rt_array_insert(old, ptr::from_ref(&added), &BYTE_OPS, index);
        assert!(rt_array_len(next) == 3, "insert changed the wrong length");
        let expected = match index {
            ..=0 => [added, first, !first],
            1 => [first, added, !first],
            _ => [first, !first, added],
        };
        assert!(
            rt_array_data_ptr(next).cast::<[u8; 3]>().read() == expected,
            "insert lost the order"
        );
        assert!(full || next == old, "insert left its storage");
        assert!(EVENTS.load(Relaxed) == 1, "insert retained wrong claims");
        retire(next);
    }
    no_leak();
}

/// Removing from a unique buffer releases only the removed element. Copying
/// a shared one retains only those that remain. A missing index does neither.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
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

/// These pushes, appends and insertions fit in the original allocation.
#[cfg(kani)]
fn reject_growth(
    _: *mut finch_abi::BufferHeader,
    _: &crate::collections::array::ArrayMeta,
    _: usize,
) -> *mut finch_abi::BufferHeader {
    panic!("an array with room must not grow")
}

/// The buffer has one owner, so insertion and replacement must edit it in place.
#[cfg(kani)]
unsafe fn reject_copy(
    _: *mut finch_abi::BufferHeader,
    _: &crate::collections::array::ArrayMeta,
    _: usize,
    _: *const u8,
    _: usize,
    _: *mut finch_abi::BufferHeader,
) {
    panic!("a unique array must not be copied");
}

/// There is room behind the last element and no other claim, so an append must
/// not take the general path, which copies or enlarges the array.
#[cfg(kani)]
unsafe fn reject_insert(
    _: *mut finch_abi::BufferHeader,
    _: usize,
    _: *const u8,
) -> *mut finch_abi::BufferHeader {
    panic!("append in the free slot");
}

/// An edit of a shared array leaves it shared. The new child has to be shared
/// before the write, which `admits_child` checks at each store.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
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
    kani::stub(
        crate::arc::cycles::unlink_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::child_meta)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array_edit::insert_at, reject_insert)
)]
#[cfg_attr(kani, kani::stub(crate::trap::at_caller, super::reject_bounds))]
pub(in crate::kani_proofs) fn proof_array_shared_edit() {
    #[cfg(kani)]
    check_shared_edit(false, kani::any());
    #[cfg(not(kani))]
    for private in [false, true] {
        check_shared_edit(false, private);
    }
}

/// The same for a replacement, which also releases the old child.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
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
    kani::stub(
        crate::arc::cycles::unlink_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::child_meta)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array_edit::copy_with, reject_copy)
)]
#[cfg_attr(kani, kani::stub(crate::trap::at_caller, super::reject_bounds))]
pub(in crate::kani_proofs) fn proof_array_shared_set() {
    #[cfg(kani)]
    check_shared_edit(true, kani::any());
    #[cfg(not(kani))]
    for private in [false, true] {
        check_shared_edit(true, private);
    }
}

fn check_shared_edit(replaces: bool, private: bool) {
    let mut first = ObjHeader::new_local(&LEAF);
    let mut second = ObjHeader::new_local(&LEAF);
    first.count.store(-2, Relaxed);
    second.count.store(if private { 1 } else { -1 }, Relaxed);
    // SAFETY: This frame keeps a claim on both children. The array owns the
    // second claim on the first one and has room for another child.
    unsafe {
        let array = rt_array_new(2, &OPS);
        let slots = rt_array_data_ptr(array).cast_mut().cast::<*mut ObjHeader>();
        slots.write(&raw mut first);
        (*array).len = 1;
        (*array).header.count.store(-1, Relaxed);
        let child: *mut ObjHeader = &raw mut second;
        let from = (&raw const child).cast();
        let next = if replaces {
            rt_array_set(array, 0, from)
        } else {
            rt_array_push(array, from, &OPS)
        };
        assert!(next == array, "edit the only claim in place");
        assert!(
            (*next).header.count.load(Relaxed) == -1,
            "an edited array stays shared"
        );
        assert!(
            second.count.load(Relaxed) == -2,
            "the stored child is shared and has two owners"
        );
        assert!(
            first.count.load(Relaxed) == if replaces { -1 } else { -2 },
            "release only the replaced child"
        );
        let at = usize::from(!replaces);
        assert!(slots.add(at).read() == child, "store the new child");
        retire(next);
    }
    #[cfg(kani)]
    {
        kani::cover!(private, "store a private child");
        kani::cover!(!private, "store a shared child");
    }
}
