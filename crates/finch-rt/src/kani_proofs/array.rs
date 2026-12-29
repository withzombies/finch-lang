//! Direct array ownership checks. A live child has an independent owner,
//! so neither the destruction worklist nor cycle detection should run.
//! The proofs run the element callbacks and check ARC counts and layout.
//! For edits that leave the input alive Kani can use exact-size local
//! storage. New buffers always use the runtime allocator.
//! See `fixtures::specialize` for the checked metadata projection on erased callbacks.
pub(super) mod edit;
mod fixtures;
#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
use super::table::{both_choices, no_leak};
use crate::arc::header::rt_rc_dec;
use crate::collections::array::{
    rt_array_data_ptr, rt_array_len, rt_array_new, rt_array_pop, rt_array_push, rt_array_set,
    rt_array_slice,
};
use core::{ptr, sync::atomic::Ordering::Relaxed};
use finch_abi::ObjHeader;
use fixtures::{BYTE_OPS, EVENTS, LEAF, OPS, assert_pair, retire, with_slots};

// A valid array operation must not enter the fatal bounds diagnostic.
// Treat a trap as a counterexample before formatting its stack trace.
#[cfg(kani)]
pub(super) fn reject_bounds(_: core::fmt::Arguments<'_>) -> ! {
    panic!("in-bounds array operation trapped")
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_array_owned_edges();
    proof_array_visit_and_destroy();
    proof_array_release_unvisited();
    proof_visit_in_pieces();
    proof_array_push_first();
    proof_array_set_snapshot();
    proof_array_pop_transfer();
    proof_array_slice_claims();
    proof_array_temporary_storage();
    edit::run_smoke_proofs();
}

/// Exercise both sides of the 128-byte threshold and the heap guard's Drop.
/// The two sentinels check that the full requested extent is usable.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_array_temporary_storage() {
    #[cfg(kani)]
    check_temp(kani::any(), kani::any());
    #[cfg(not(kani))]
    for heap in [false, true] {
        check_temp(heap, 97);
    }
}

fn check_temp(heap: bool, value: u8) {
    let size = if heap { 129 } else { 128 };
    // SAFETY: Both layouts fit, with valid alignment. No reference escapes.
    let pair = unsafe {
        crate::collections::array::with_aligned_temp(size, 8, |slot| {
            assert!(
                !slot.is_null() && slot.cast::<u64>().is_aligned(),
                "temporary storage invalid"
            );
            let last = slot.add(size - 1);
            slot.write(value);
            last.write(!value);
            (slot.read(), last.read())
        })
    };
    assert!(
        pair == (value, !value),
        "temporary slot lost a boundary byte"
    );
    #[cfg(kani)]
    {
        kani::cover!(heap, "first heap size");
        kani::cover!(!heap, "last inline size");
    }
}

extern "C" fn record(child: *mut ObjHeader, ctx: *mut u8) {
    // SAFETY: The visitor supplies a live exclusive pair through every call.
    let seen = unsafe { &mut *ctx.cast::<(usize, *mut ObjHeader)>() };
    seen.0 += 1;
    seen.1 = child;
}

/// One borrowed element is either empty or points at an independently
/// owned acyclic leaf. Get acquires a claim only for the live child.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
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
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(kani, kani::stub(crate::trap::at_caller, reject_bounds))]
pub(super) fn proof_array_owned_edges() {
    #[cfg(kani)]
    check_edges(kani::any());
    #[cfg(not(kani))]
    for present in [false, true] {
        check_edges(present);
    }
}

fn check_edges(present: bool) {
    let leaf = ObjHeader::new_local(&LEAF);
    let handle = if present {
        ptr::from_ref(&leaf).cast_mut()
    } else {
        ptr::null_mut()
    };
    let mut copy = ptr::null_mut::<ObjHeader>();
    let owners = 1 + isize::from(present);
    // SAFETY: Install one initialized element of exactly the operations'
    // type. Every stored or returned handle has its own claim.
    unsafe {
        let array = rt_array_new(1, &OPS);
        rt_array_data_ptr(array)
            .cast_mut()
            .cast::<*mut ObjHeader>()
            .write(handle);
        if present {
            leaf.count.store(owners, Relaxed);
        }
        (*array).len = 1;
        crate::collections::array::rt_array_get(array, 0, ptr::from_mut(&mut copy).cast());
        assert!(copy == handle, "get returned a different child");
        assert!(
            leaf.raw_count_word(Relaxed) == owners + isize::from(present),
            "get missed its own claim"
        );
        rt_rc_dec(copy);
        rt_rc_dec(handle);
        retire(array);
        assert!(leaf.raw_count_word(Relaxed) == 1, "get leaked a child");
    }
    #[cfg(kani)]
    {
        kani::cover!(present, "live handle retained by get");
        kani::cover!(!present, "null slot read without a claim");
    }
}

/// Visit reports the live child once. Destruction drops the array claim once.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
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
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::child_meta)
)]
pub(super) fn proof_array_visit_and_destroy() {
    #[cfg(kani)]
    check_walk(kani::any());
    #[cfg(not(kani))]
    for present in [false, true] {
        check_walk(present);
    }
}

fn check_walk(present: bool) {
    let leaf = ObjHeader::new_local(&LEAF);
    let handle = if present {
        ptr::from_ref(&leaf).cast_mut()
    } else {
        ptr::null_mut()
    };
    let mut seen = (0usize, ptr::null_mut::<ObjHeader>());
    let owners = 1 + isize::from(present);
    // SAFETY: Install one initialized element of exactly the operations'
    // type. Every stored or returned handle has its own claim.
    unsafe {
        let array = rt_array_new(1, &OPS);
        rt_array_data_ptr(array)
            .cast_mut()
            .cast::<*mut ObjHeader>()
            .write(handle);
        (*array).len = 1;
        if present {
            leaf.count.store(owners, Relaxed);
        }
        let desc = &crate::collections::array::ARRAY_ACYCLIC_DESC;
        assert!(ptr::eq((*array).header.desc(), desc));
        assert!(desc.visit_strong.is_some() && desc.destroy_fields.is_some());
        if let Some(visit) = desc.visit_strong {
            visit(array.cast(), record, ptr::from_mut(&mut seen).cast());
        }
        assert!(
            seen.0 == usize::from(present) && seen.1 == handle,
            "wrong array traversal"
        );
        assert!(
            leaf.raw_count_word(Relaxed) == owners,
            "traversal changed ownership"
        );
        if let Some(destroy) = desc.destroy_fields {
            destroy(array.cast());
        }
        assert!(
            leaf.raw_count_word(Relaxed) == 1,
            "destruction leaked a child"
        );
    }
    #[cfg(kani)]
    {
        kani::cover!(present, "live element visited and retired");
        kani::cover!(!present, "null element omitted");
    }
}

/// The collector releases the bytes of a secret array, whose callback
/// overwrites them, and leaves an ordinary array alone.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::secret_meta)
)]
pub(super) fn proof_array_release_unvisited() {
    let bytes: [u8; 2] = [kani::any(), kani::any()];
    // SAFETY: The array has room for both bytes and one owner, who frees it.
    unsafe {
        let array = rt_array_new(2, &fixtures::SECRET_OPS);
        let data = rt_array_data_ptr(array).cast_mut();
        data.cast::<[u8; 2]>().write(bytes);
        (*array).len = 2;
        crate::collections::array::release_unvisited(array.cast());
        assert!(
            data.cast::<[u8; 2]>().read() == [0, 0],
            "the collector left a secret byte"
        );
        crate::collections::array::array_free_storage_only(array.cast());
    }
    #[cfg(kani)]
    kani::cover!(bytes[0] != 0 && bytes[1] != 0, "both bytes held a value");
}

// SAFETY: This has the contract of the function that it replaces.
#[cfg(kani)]
pub(super) unsafe fn only_collections(
    _: &finch_abi::TypeDesc,
    _: *mut u8,
    _: finch_abi::VisitCallbackFn,
    _: *mut u8,
) {
    panic!("a collection is visited in pieces")
}

/// Two pieces together report each child once, wherever the cut is.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::child_meta)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::visit::visit_whole, only_collections)
)]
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
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_visit_in_pieces() {
    #[cfg(kani)]
    {
        let cut = kani::any();
        kani::assume(cut <= 4);
        check_pieces(cut);
    }
    #[cfg(not(kani))]
    for cut in 0..=4 {
        check_pieces(cut);
    }
}

extern "C" fn tally(child: *mut ObjHeader, ctx: *mut u8) {
    // SAFETY: The check lends its pair of a child and two counts.
    let (first, seen) = unsafe { &mut *ctx.cast::<(*mut ObjHeader, [usize; 2])>() };
    seen[usize::from(child != *first)] += 1;
}

fn check_pieces(cut: usize) {
    use crate::collections::{array::ARRAY_ACYCLIC_DESC as DESC, visit::visit_some};
    let leaves = [ObjHeader::new_local(&LEAF), ObjHeader::new_local(&LEAF)];
    let [a, b] = [&raw const leaves[0], &raw const leaves[1]].map(<*const _>::cast_mut);
    let mut seen = (a, [0usize; 2]);
    let ctx = ptr::from_mut(&mut seen).cast();
    // SAFETY: Install three initialized elements of exactly the operations'
    // type. The visits borrow them. The storage goes without their claims.
    unsafe {
        let array = rt_array_new(3, &OPS);
        let slots = rt_array_data_ptr(array).cast_mut().cast::<*mut ObjHeader>();
        slots.write(a);
        slots.add(1).write(ptr::null_mut());
        slots.add(2).write(b);
        (*array).len = 3;
        let next = visit_some(&DESC, array.cast(), 0..cut, tally, ctx);
        assert!(
            next == (cut < 3).then_some(cut),
            "say where the next piece starts"
        );
        if let Some(next) = next {
            let end = visit_some(&DESC, array.cast(), next..next + 3, tally, ctx);
            assert!(end.is_none(), "the second piece is the last");
        }
        crate::collections::array::array_free_storage_only(array.cast());
    }
    let [first, last] = seen.1;
    assert!(first == 1 && last == 1, "the pieces report each child once");
    #[cfg(kani)]
    {
        kani::cover!(cut == 0, "an empty piece");
        kani::cover!(cut == 1, "a cut in the middle");
        kani::cover!(cut == 4, "one piece for all");
    }
}

/// The empty handle grows into an owned buffer with one initialized slot.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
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
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::u32_meta)
)]
#[cfg_attr(kani, kani::stub(crate::trap::at_caller, reject_bounds))]
pub(super) fn proof_array_push_first() {
    let ops = crate::collections::array::array_elem_ops_copy::<u32>();
    // SAFETY: The input is an empty handle and one readable u32. The
    // returned array is owned by this fixture until its final release.
    unsafe {
        #[cfg(kani)]
        let value: u32 = kani::any();
        #[cfg(not(kani))]
        let value: u32 = 23;
        let old = rt_array_push(core::ptr::null_mut(), ptr::from_ref(&value).cast(), &ops);
        assert!(rt_array_len(old) == 1, "first push length");
        let mut result = 0u32;
        crate::collections::array::rt_array_get(old, 0, ptr::from_mut(&mut result).cast());
        assert!(result == value);
        #[cfg(kani)]
        {
            kani::cover!(value == 0, "zero");
            kani::cover!(value == u32::MAX, "all bits set");
        }
        retire(old);
    }
}
/// A unique tail moves. A shared one needs a claim for both it and the copied prefix.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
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
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta)
)]
pub(super) fn proof_array_pop_transfer() {
    #[cfg(kani)]
    check_pop(kani::any(), kani::any());
    #[cfg(not(kani))]
    for copy in [true, false] {
        check_pop(0x24, copy);
    }
}

fn check_pop(value: u8, copy: bool) {
    let first = value & 127;
    with_slots::<2>(&[first, !first], BYTE_OPS, copy, |original| {
        EVENTS.store(0, Relaxed);
        let mut array = original;
        let mut last = first;
        // SAFETY: Pop owns a claim and has separate output storage. The first
        // slot is still live after the second element moves to the caller.
        unsafe {
            assert!(rt_array_pop(&mut array, &mut last), "pop reported empty");
            assert!(last == !first, "pop must return the tail");
            assert!(
                rt_array_len(array) == 1 && rt_array_data_ptr(array).read() == first,
                "pop lost the prefix"
            );
            assert!((array != original) == copy, "pop chose wrong storage");
            assert!(
                EVENTS.load(Relaxed) == if copy { 21 } else { 0 },
                "pop retained wrong claims"
            );
            if copy {
                assert!((*array).cap == 1, "pop must copy only the prefix");
                retire(array);
                assert_pair(original, first);
            }
        }
    });
    no_leak();
    #[cfg(kani)]
    {
        kani::cover!(!copy, "move unique tail");
        kani::cover!(copy, "retain tail and copied prefix");
    }
}

/// A one-slot assignment can overwrite itself. Retain the input before releasing the displaced value.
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
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta)
)]
pub(super) fn proof_array_set_snapshot() {
    #[cfg(kani)]
    check_set(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for copy in [false, true] {
        check_set(0x24, copy, false);
        check_set(0x24, copy, true);
    }
}

fn check_set(value: u8, copy: bool, aliases: bool) {
    let first = value & 127;
    let other = !first;
    with_slots::<1>(&[first], BYTE_OPS, copy, |old| {
        EVENTS.store(0, Relaxed);
        // SAFETY: Both possible inputs remain live through the call.
        // The extra claim on a shared input keeps its original slot live.
        unsafe {
            let slot = rt_array_data_ptr(old);
            let replacement = if aliases { slot } else { ptr::from_ref(&other) };
            let next = rt_array_set(old, 0, replacement);
            assert!(rt_array_len(next) == 1, "set changed length");
            assert!(
                rt_array_data_ptr(next).read() == if aliases { first } else { other },
                "set lost the replacement"
            );
            assert!((next != old) == copy, "set chose wrong storage");
            let keep = if aliases { 1 } else { 2 };
            assert!(
                EVENTS.load(Relaxed) == if copy { keep } else { keep * 10 + 3 },
                "set retained or released wrong claims"
            );
            if copy {
                retire(next);
                assert!(
                    rt_array_len(old) == 1 && slot.read() == first,
                    "old snapshot changed"
                );
            }
        }
    });
    no_leak();
    #[cfg(kani)]
    {
        kani::cover!(!copy && aliases, "unique self-assignment");
        kani::cover!(!copy && !aliases, "replace in place");
        kani::cover!(copy && aliases, "self-assignment with a snapshot");
        kani::cover!(copy && !aliases, "replace while preserving a snapshot");
    }
}

/// A borrowed range gets independent storage and a claim for its selected slot.
/// The whole array is shared instead, with one more claim on the buffer.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::read_array_meta, fixtures::byte_meta)
)]
pub(super) fn proof_array_slice_claims() {
    // Keep each offset concrete while Kani varies the first byte.
    both_choices(|second| {
        #[cfg(kani)]
        check_slice(kani::any(), second);
        #[cfg(not(kani))]
        for value in [0, 0x24, 127] {
            check_slice(value, second);
        }
    });
}

fn check_slice(value: u8, second: bool) {
    let first = value & 127;
    let start = usize::from(second);
    with_slots::<2>(&[first, !first], BYTE_OPS, false, |original| {
        EVENTS.store(0, Relaxed);
        // SAFETY: Both one-element ranges and the trailing empty range are
        // in bounds. The caller keeps the original and owns the returned copy.
        unsafe {
            assert!(rt_array_slice(original, 2, 2).is_null());
            let array = rt_array_slice(original, start, start + 1);
            assert!(
                rt_array_len(array) == 1 && array != original,
                "wrong slice storage or length"
            );
            assert!((*array).cap == 1, "a slice allocates only its range");
            assert!(
                EVENTS.load(Relaxed) == if second { 2 } else { 1 },
                "slice retained wrong elements"
            );
            assert!(
                rt_array_data_ptr(array).read() == if second { !first } else { first },
                "wrong slice start"
            );
            retire(array);
            assert!(rt_array_slice(original, 0, 2) == original);
            assert!(
                (*original).header.count.swap(1, Relaxed) == 2
                    && EVENTS.load(Relaxed) == if second { 2 } else { 1 },
                "a whole slice takes one claim on the array"
            );
            assert_pair(original, first);
        }
    });
    no_leak();
    #[cfg(kani)]
    {
        kani::cover!(!second && first == 0, "copy leading zero");
        kani::cover!(
            second && first == 127,
            "copy tail with only its high bit set"
        );
    }
}
