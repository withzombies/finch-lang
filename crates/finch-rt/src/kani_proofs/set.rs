//! Direct checks of the set ABI. In Kani allocations use the normal buffer
//! kernels without registering the process-wide free hook. Every heap buffer
//! has explicit cleanup. Only the native smoke tests run the registry.

use core::sync::atomic::Ordering::Relaxed;
use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader};

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
mod fixtures;
use crate::collections::set::*;
use crate::collections::string::{alloc_string_buffer_raw, siphash_1_3, string_free_storage_only};
use fixtures::*;

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_arc_path)
)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_set_key_adapters() {
    let integers = set_ops_i64();
    let a: i64 = kani::any();
    let b: i64 = kani::any();
    let strings = set_ops_string();
    let left = alloc_string_buffer_raw("é");
    let equal: bool = kani::any();
    let right = alloc_string_buffer_raw(if equal { "é" } else { "e\u{301}" });
    // SAFETY: Both adapters read naturally aligned keys of the declared type.
    // Each allocated string is live through the last lookup and freed once.
    unsafe {
        assert!(
            (integers.eq)(key(&a), key(&b)) == (a == b),
            "compare all bits of both integer keys"
        );
        let digest = (integers.hash)(key(&-2i64), 1, 2);
        assert_eq!(
            digest,
            siphash_1_3(&[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff], 1, 2)
        );
        let matched = (strings.eq)(key(&left), key(&right));
        assert_eq!(matched, equal, "match only equal UTF-8 byte strings");
        assert!(!(strings.eq)(key(&left), key(&EMPTY_BUFFER_HANDLE)));
        let hash = (strings.hash)(key(&left), 1, 2);
        assert_eq!(hash, siphash_1_3("é".as_bytes(), 1, 2));
        #[cfg(kani)]
        {
            kani::cover!(
                matched && left != right,
                "different buffers with equal bytes"
            );
            kani::cover!(
                !matched && a != b,
                "distinct keys including canonically equivalent UTF-8"
            );
        }
        string_free_storage_only(left.cast());
        string_free_storage_only(right.cast());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_set_relations() {
    let x: u8 = kani::any();
    let y: u8 = kani::any();
    let left = Pair::new(1, 2);
    let y = if y == x { y ^ 1 } else { y };
    let right = Pair::new(x, y);
    let (l, r) = (left.handle(), right.handle());
    // SAFETY: l and r point into live tables with the same byte key ops.
    unsafe {
        let subset = rt_set_is_subset(l, r);
        let disjoint = rt_set_is_disjoint(l, r);
        let first = x == 1 || y == 1;
        let second = x == 2 || y == 2;
        assert!(subset == (first && second), "match every member for subset");
        assert!(
            disjoint != (first || second),
            "reject overlap at either bucket"
        );
        assert!(rt_set_is_subset(EMPTY_BUFFER_HANDLE, r));
        assert!(!rt_set_is_subset(l, EMPTY_BUFFER_HANDLE));
        assert!(rt_set_is_disjoint(l, EMPTY_BUFFER_HANDLE));
        #[cfg(kani)]
        {
            kani::cover!(subset && x == 2, "same two keys in opposite bucket order");
            kani::cover!(!subset && !disjoint, "exactly one member shared");
            kani::cover!(disjoint, "no members shared");
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(kani, kani::stub(crate::collections::set::rt_set_insert, collect_byte))]
pub(super) fn proof_set_union() {
    let equal = kani::any();
    let (left, right, a, b) = operands(equal);
    // SAFETY: Read-only tables with byte keys. Consume the output once.
    let keys = unsafe { output_bits(rt_set_union(left.handle(), right.handle())) };
    assert!(keys == (a | b), "union emits all keys");
    #[cfg(kani)]
    {
        kani::cover!(equal && keys == 6, "same keys in opposite order");
        kani::cover!(!equal && keys == 14, "one exclusive key per input");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(kani, kani::stub(crate::collections::set::rt_set_insert, collect_byte))]
pub(super) fn proof_set_intersection() {
    let equal = kani::any();
    let (left, right, a, b) = operands(equal);
    // SAFETY: Read-only tables with byte keys. Consume the output once.
    let keys = unsafe { output_bits(rt_set_intersection(left.handle(), right.handle())) };
    assert!(keys == (a & b), "intersection emits common keys");
    #[cfg(kani)]
    {
        kani::cover!(equal && keys == 6, "same keys in opposite order");
        kani::cover!(!equal && keys == 4, "one exclusive key per input");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(kani, kani::stub(crate::collections::set::rt_set_insert, collect_byte))]
pub(super) fn proof_set_subtracting() {
    let equal = kani::any();
    let (left, right, a, b) = operands(equal);
    // SAFETY: Read-only tables with byte keys. Consume the output once.
    let keys = unsafe { output_bits(rt_set_subtracting(left.handle(), right.handle())) };
    assert!(keys == (a & !b), "subtraction emits left-exclusive keys");
    #[cfg(kani)]
    {
        kani::cover!(equal && keys == 0, "same keys in opposite order");
        kani::cover!(!equal && keys == 2, "one exclusive key per input");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(kani, kani::stub(crate::collections::set::rt_set_insert, collect_byte))]
pub(super) fn proof_set_symmetric_difference() {
    let equal = kani::any();
    let (left, right, a, b) = operands(equal);
    // SAFETY: Read-only tables with byte keys. Consume the output once.
    let keys = unsafe { output_bits(rt_set_symmetric_difference(left.handle(), right.handle())) };
    assert!(
        keys == (a ^ b),
        "symmetric difference emits only exclusive keys"
    );
    #[cfg(kani)]
    {
        kani::cover!(equal && keys == 0, "same keys in opposite order");
        kani::cover!(!equal && keys == 10, "one exclusive key per input");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::set::set_free_storage_only, observe_free)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_arc_path)
)]
pub(super) fn proof_set_key_lifetime() {
    let child = alloc_string_buffer_raw("a");
    let aliased: bool = kani::any();
    let owners = if aliased { 2 } else { 1 };
    // SAFETY: Local header for an immutable string. One claim transfers to
    // the set, and the external owners keep the child alive for inspection.
    unsafe { (*child).header.count.store(owners + 1, Relaxed) };
    type Handles = Table<*mut BufferHeader>;
    let mut data = Handles {
        header: BufferHeader::new_local(&SET_TYPE_DESC, 1, 8),
        meta: Handles::meta(SetOps {
            hash: last_bucket,
            ..set_ops_string()
        }),
        states: [0, 0, 0, 0, 0, 0, 0, 1],
        keys: [EMPTY_BUFFER_HANDLE; 8],
    };
    data.keys[7] = child;
    let mut seen = core::ptr::null_mut::<ObjHeader>();
    if let Some(visit) = SET_TYPE_DESC.visit_strong {
        visit((&raw mut data).cast(), count_child, (&raw mut seen).cast());
    }
    assert!(seen == child.cast(), "enumerate the retained child");
    // SAFETY: The synchronous visit borrows the occupied key.
    assert_eq!(unsafe { (*child).header.count.load(Relaxed) }, owners + 1);
    data.header.header.count.store(0, Relaxed);
    #[cfg(kani)]
    let set = &raw mut data;
    #[cfg(not(kani))]
    let set = {
        crate::arc::header::record_allocation();
        Box::into_raw(Box::new(data))
    };
    if let Some(destroy) = SET_TYPE_DESC.destroy_fields {
        destroy(set.cast());
    }
    // SAFETY: All remaining claims belong to this fixture. No other
    // reference to the string survives cleanup.
    unsafe {
        let remaining = (*child).header.count.load(Relaxed);
        assert!(
            remaining == owners,
            "release one occupied key at destruction"
        );
        #[cfg(kani)]
        {
            assert_eq!(
                data.header.header.count.load(Relaxed),
                1,
                "request storage disposal"
            );
            kani::cover!(remaining == 1, "one surviving owner");
            kani::cover!(remaining == 2, "two surviving owners");
        }
        (*child).header.count.store(1, Relaxed);
        string_free_storage_only(child.cast());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::set::alloc_set_buffer, alloc_set_buffer_raw)
)]
pub(super) fn proof_set_reserve() {
    let x: u8 = kani::any();
    // SAFETY: OPS describes plain bytes. Newly reserved tables have no
    // initialized elements and can be deallocated without any releases.
    unsafe {
        assert!(rt_set_new(0, &OPS).is_null());
        let small = rt_set_new(6, &OPS);
        assert_eq!(rt_set_len(small), 0);
        assert_eq!((*small).cap, 8);
        assert!(!rt_set_contains(small, &x));
        let larger = rt_set_new(7, &OPS);
        assert!((*larger).cap == 16, "reserve across the growth boundary");
        assert_eq!(rt_set_len(larger), 0);
        assert!(!rt_set_contains(larger, &x));
        #[cfg(kani)]
        {
            kani::cover!((*small).cap == 8 && x == 0, "six keys fit");
            kani::cover!(
                (*larger).cap == 16 && x == 255,
                "the seventh needs a larger table"
            );
        }
        set_free_storage_only(small.cast());
        set_free_storage_only(larger.cast());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::set::alloc_set_buffer, unexpected_allocation)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_set_unique_edit() {
    let x: u8 = kani::any();
    let mut table = Pair::single(1);
    let s = (&raw mut table).cast::<BufferHeader>();
    let ops = OPS;
    // SAFETY: One claim on a live single-key table. Inserting a second byte
    // fits without resizing. Removing one present key leaves a live singleton.
    unsafe {
        let edited = rt_set_insert(s, &0, &ops);
        assert_eq!(edited, s, "reuse the unique set");
        assert_eq!(table.header.len, 2, "insert a fresh key");
        assert!(
            rt_set_insert(s, &0, &ops) == s,
            "duplicate preserves the original handle"
        );
        assert_eq!(table.header.len, 2, "duplicate insert is a no-op");
        let removed = rt_set_remove(s, &1);
        assert_eq!(removed, s, "remove from the unique table in place");
        assert_eq!(table.header.len, 1);
        assert_eq!(table.states[0], 0);
        assert_eq!(table.keys[7], 0, "close the gap across the bucket boundary");
        let present = rt_set_contains(s, &x);
        assert_eq!(present, x == 0);
        #[cfg(kani)]
        {
            kani::cover!(!present && x == 1, "old key absent");
            kani::cover!(present && x == 0, "zero survives the wraparound shift");
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::set::alloc_set_buffer, unexpected_allocation)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_set_shared_singleton() {
    let x: u8 = kani::any();
    let mut table = Pair::single(1);
    table.header.header.count.store(2, Relaxed);
    let s = (&raw mut table).cast::<BufferHeader>();
    // SAFETY: One alias keeps the table alive. Even a hit cannot drop it.
    unsafe {
        let out = rt_set_remove(s, &x);
        let claims = table.header.header.count.load(Relaxed);
        assert_eq!(out, if x == 1 { EMPTY_BUFFER_HANDLE } else { s });
        assert!(
            claims == if x == 1 { 1 } else { 2 },
            "only a match consumes one claim"
        );
        assert_eq!(table.header.len, 1);
        assert_eq!(table.states[7], 1);
        #[cfg(kani)]
        {
            kani::cover!(
                out.is_null() && claims == 1,
                "drop one claim on a shared singleton"
            );
            kani::cover!(out == s && claims == 2, "no-op preserves both claims");
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::set::alloc_set_buffer, alloc_set_buffer_raw)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_set_shared_remove() {
    let x: u8 = kani::any();
    let mut table = Pair::new(1, 2);
    table.header.header.count.store(2, Relaxed);
    let s = (&raw mut table).cast::<BufferHeader>();
    // SAFETY: Two local claims on a live pair. Drop the private result
    // allocation only. One original claim keeps the stack fixture live.
    unsafe {
        let out = rt_set_remove(s, &1);
        assert!(
            !out.is_null() && out != s,
            "detach the result from its alias"
        );
        assert_eq!(
            table.header.header.count.load(Relaxed),
            1,
            "release the old set once"
        );
        assert_eq!(table.header.len, 2);
        assert_eq!(table.states[7], 1);
        assert_eq!(rt_set_len(out), 1);
        let found = rt_set_contains(out, &x);
        assert!(found == (x == 2), "copy only the surviving key");
        #[cfg(kani)]
        {
            kani::cover!(found && x == 2, "copied key remains findable");
            kani::cover!(!found && x == 1, "removed key absent from detached set");
        }
        set_free_storage_only(out.cast());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_set_owned_duplicate() {
    let mut table = Pair::single(1);
    table.meta.ops.key.release = Some(invalidate);
    let s = (&raw mut table).cast::<BufferHeader>();
    let mut incoming = 1u8;
    // SAFETY: Transfer a separate owned byte into an exclusive table
    // with a spare slot. Invalidate the single surviving slot manually.
    unsafe {
        set_insert_owned_in_place(s, &raw mut incoming);
        assert!(incoming == 0, "release the redundant owned key");
        assert_eq!(table.keys[7], 1, "retain the original equal key");
        assert_eq!(table.header.len, 1);
        #[cfg(kani)]
        kani::cover!(
            incoming == 0 && table.keys[7] == 1,
            "consume only the redundant claim"
        );
        invalidate(&raw mut table.keys[7]);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_set_iteration() {
    let x: u8 = kani::any();
    let y = x ^ 1;
    let table = Pair::new(x, y);
    let s = table.handle();
    // SAFETY: All borrowed element pointers stay live until the last use.
    unsafe {
        assert!(set_elements(EMPTY_BUFFER_HANDLE).is_empty());
        let borrowed = set_elements(s);
        assert_eq!(borrowed.len(), 2, "borrow each occupied key");
        let (a, b) = (*borrowed[0], *borrowed[1]);
        assert!(
            (a == x && b == y) || (a == y && b == x),
            "read each distinct key once"
        );
        #[cfg(kani)]
        {
            kani::cover!(a != b && x == 0, "zero is a valid key");
            kani::cover!(a != b && x == 255, "all key bits preserved");
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::array::alloc_array_buffer,
        crate::collections::array::alloc_array_buffer_raw
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_set_to_array() {
    use crate::collections::array::{array_free_storage_only, rt_array_data_ptr, rt_array_len};
    let x: u8 = kani::any();
    let table = Pair::single(x);
    // SAFETY: A live byte table. The new array owns one trivially copyable key.
    unsafe {
        assert!(rt_set_to_array(EMPTY_BUFFER_HANDLE).is_null());
        let array = rt_set_to_array(table.handle());
        assert_eq!(rt_array_len(array), 1, "copy the occupied key");
        let copied = *rt_array_data_ptr(array);
        assert_eq!(copied, x, "preserve the key's byte value");
        #[cfg(kani)]
        {
            kani::cover!(copied == 0, "copy zero");
            kani::cover!(copied == 255, "copy all bits");
        }
        array_free_storage_only(array.cast());
    }
}

/// Inserting into a shared singleton must detach, copy its old key, and
/// consume exactly one of its two original claims.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::set::alloc_set_buffer, alloc_set_buffer_raw)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_arc_path)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_set_shared_insert() {
    let x: u8 = kani::any();
    let mut table = Pair::single(1);
    table.header.header.count.store(2, Relaxed);
    let s = (&raw mut table).cast::<BufferHeader>();
    let ops = OPS;
    // SAFETY: One unconsumed claim keeps the original table live. The
    // result must be a new heap allocation containing only plain bytes.
    unsafe {
        let out = rt_set_insert(s, &2, &ops);
        assert!(!out.is_null() && out != s);
        assert!(
            table.header.header.count.load(Relaxed) == 1,
            "consume the old set once on insertion"
        );
        assert_eq!(table.header.len, 1);
        assert_eq!(table.keys[7], 1);
        assert_eq!(rt_set_len(out), 2);
        let found = rt_set_contains(out, &x);
        assert_eq!(
            found,
            x == 1 || x == 2,
            "preserve both keys in the detached result"
        );
        #[cfg(kani)]
        {
            kani::cover!(found && x == 1, "old member copied");
            kani::cover!(found && x == 2, "new member added");
        }
        set_free_storage_only(out.cast());
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_set_key_adapters();
    proof_set_relations();
    proof_set_intersection();
    proof_set_subtracting();
    proof_set_symmetric_difference();
    proof_set_key_lifetime();
    proof_set_reserve();
    proof_set_unique_edit();
    proof_set_shared_singleton();
    proof_set_shared_remove();
    proof_set_union();
    proof_set_owned_duplicate();
    proof_set_iteration();
    proof_set_to_array();
    proof_set_shared_insert();
}
