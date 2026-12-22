//! Exercise the set ABI with real allocations and explicit cleanup.

use core::sync::atomic::Ordering::Relaxed;
use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader};

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
mod algebra;
use super::table::*;
use crate::collections::set::*;
use crate::collections::string::{siphash_1_3, string_free_storage_only, string_from_str};
use crate::collections::table::free_storage;

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_set_key_adapters() {
    let integers = set_ops_i64();
    let a: i64 = kani::any();
    let b: i64 = kani::any();
    let strings = set_ops_string();
    let left = string_from_str("é");
    let equal: bool = kani::any();
    let right = string_from_str(if equal { "é" } else { "e\u{301}" });
    // SAFETY: Both adapters read naturally aligned keys of the declared type.
    // Each allocated string is live through the last lookup and freed once.
    unsafe {
        assert!(
            (integers.eq)(bytes(&a), bytes(&b)) == (a == b),
            "compare all bits of both integer keys"
        );
        let digest = (integers.hash)(bytes(&-2i64), 1, 2);
        assert_eq!(
            digest,
            siphash_1_3(&[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff], 1, 2)
        );
        let matched = (strings.eq)(bytes(&left), bytes(&right));
        assert_eq!(matched, equal, "match only equal UTF-8 byte strings");
        assert!(!(strings.eq)(bytes(&left), bytes(&EMPTY_BUFFER_HANDLE)));
        let hash = (strings.hash)(bytes(&left), 1, 2);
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
    let left = ByteSet::of([1, 2]);
    let y = if y == x { y ^ 1 } else { y };
    let right = ByteSet::of([x, y]);
    let (l, r) = ((&raw const left).cast(), (&raw const right).cast());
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
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::table::free_storage, release_stack)
)]
pub(super) fn proof_set_key_lifetime() {
    let child = string_from_str("a");
    let aliased: bool = kani::any();
    let owners = if aliased { 2 } else { 1 };
    // SAFETY: Local header for an immutable string. One claim transfers to
    // the set, and the external owners keep the child alive for inspection.
    unsafe { (*child).header.count.store(owners + 1, Relaxed) };
    let ops = SetOps {
        hash: last_bucket,
        ..set_ops_string()
    };
    let mut set = Fixture::new(ops, [(child, ())]);
    let mut seen = core::ptr::null_mut::<ObjHeader>();
    if let Some(visit) = SET_TYPE_DESC.visit_strong {
        visit((&raw mut set).cast(), count_child, (&raw mut seen).cast());
    }
    assert!(seen == child.cast(), "enumerate the retained child");
    assert_eq!(claims(child), owners + 1);
    set.destroy();
    let remaining = claims(child);
    assert!(
        remaining == owners,
        "release one occupied key at destruction"
    );
    #[cfg(kani)]
    {
        kani::cover!(remaining == 1, "one surviving owner");
        kani::cover!(remaining == 2, "two surviving owners");
    }
    // SAFETY: The remaining claims all belong to this proof.
    unsafe { string_free_storage_only(child.cast()) };
    no_leak();
}

/// Record the only child that a visit may report.
extern "C" fn count_child(child: *mut ObjHeader, ctx: *mut u8) {
    // SAFETY: The visit runs synchronously with a live output slot.
    let found = unsafe { &mut *ctx.cast::<*mut ObjHeader>() };
    assert!(found.is_null(), "visit a single occupied slot once");
    *found = child;
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub(super) fn proof_set_reserve() {
    let x: u8 = kani::any();
    // SAFETY: SET_OPS describes plain bytes. Newly reserved tables have no
    // initialized elements and can be deallocated without any releases.
    unsafe {
        assert!(rt_set_new(0, &SET_OPS).is_null());
        let small = rt_set_new(6, &SET_OPS);
        assert_eq!(rt_set_len(small), 0);
        assert_eq!((*small).cap, 8);
        assert!(!rt_set_contains(small, &x));
        let larger = rt_set_new(7, &SET_OPS);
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
        free_storage::<SetOps>(small.cast());
        free_storage::<SetOps>(larger.cast());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_set_unique_edit() {
    let x: u8 = kani::any();
    let mut table = ByteSet::of([1]);
    let s = (&raw mut table).cast::<BufferHeader>();
    let ops = SET_OPS;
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
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_set_shared_singleton() {
    let x: u8 = kani::any();
    let mut table = ByteSet::of([1]).shared(true);
    let s = (&raw mut table).cast::<BufferHeader>();
    // SAFETY: One alias keeps the table alive. Even a hit cannot drop it.
    unsafe {
        let out = rt_set_remove(s, &x);
        let held = claims(s);
        assert_eq!(out, if x == 1 { EMPTY_BUFFER_HANDLE } else { s });
        assert!(
            held == if x == 1 { 1 } else { 2 },
            "only a match consumes one claim"
        );
        assert_eq!(table.header.len, 1);
        assert_eq!(table.states[7], 1);
        #[cfg(kani)]
        {
            kani::cover!(
                out.is_null() && held == 1,
                "drop one claim on a shared singleton"
            );
            kani::cover!(out == s && held == 2, "no-op preserves both claims");
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_set_shared_remove() {
    let x: u8 = kani::any();
    let mut table = ByteSet::of([1, 2]).shared(true);
    let s = (&raw mut table).cast::<BufferHeader>();
    // SAFETY: Two local claims on a live pair. Drop the private result
    // allocation only. One original claim keeps the stack fixture live.
    unsafe {
        let out = rt_set_remove(s, &1);
        assert!(
            !out.is_null() && out != s,
            "detach the result from its alias"
        );
        assert_eq!(claims(s), 1, "release the old set once");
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
        free_storage::<SetOps>(out.cast());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_set_iteration() {
    let x: u8 = kani::any();
    let y = x ^ 1;
    let table = ByteSet::of([x, y]);
    let s = (&raw const table).cast();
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
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_set_to_array() {
    use crate::collections::array::{array_free_storage_only, rt_array_data_ptr, rt_array_len};
    let x: u8 = kani::any();
    let table = ByteSet::of([x]);
    // SAFETY: A live byte table. The new array owns one trivially copyable key.
    unsafe {
        assert!(rt_set_to_array(EMPTY_BUFFER_HANDLE).is_null());
        let array = rt_set_to_array((&raw const table).cast());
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
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_set_shared_insert() {
    let x: u8 = kani::any();
    let mut table = ByteSet::of([1]).shared(true);
    let s = (&raw mut table).cast::<BufferHeader>();
    let ops = SET_OPS;
    // SAFETY: One unconsumed claim keeps the original table live. The
    // result must be a new heap allocation containing only plain bytes.
    unsafe {
        let out = rt_set_insert(s, &2, &ops);
        assert!(!out.is_null() && out != s);
        assert!(claims(s) == 1, "consume the old set once on insertion");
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
        free_storage::<SetOps>(out.cast());
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_set_key_adapters();
    proof_set_relations();
    algebra::smoke();
    proof_set_key_lifetime();
    proof_set_reserve();
    proof_set_unique_edit();
    proof_set_shared_singleton();
    proof_set_shared_remove();
    proof_set_iteration();
    proof_set_to_array();
    proof_set_shared_insert();
}
