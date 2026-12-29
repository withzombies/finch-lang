//! Set algebra on real tables. An operation gets one claim on its left
//! operand and borrows the right one. Each proof checks the elements, the
//! storage of the result and both operands afterwards.

use super::super::table::*;
use crate::collections::set::*;
use crate::collections::table::{Table, free_storage};
use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

type Operation = unsafe extern "C" fn(*mut BufferHeader, *const BufferHeader) -> *mut BufferHeader;

/// The same operation on bit masks.
type Oracle = fn(u8, u8) -> u8;

/// One bit for each element, read from the buckets without a callback.
// SAFETY: The caller holds a claim on this byte set, or passes null.
unsafe fn elements(set: *const BufferHeader) -> u8 {
    let mut bits = 0u8;
    // SAFETY: See above. Every occupied bucket holds one byte.
    unsafe {
        if let Some(table) = Table::<SetOps>::open(set) {
            table.for_each(|entry| bits |= 1 << *entry.key);
            assert!(table.len() == bits.count_ones() as usize, "count each once");
        }
    }
    bits
}

/// Checks a finished edit of `lhs`, which held `before` and one claim or two.
/// The result now has the elements `after` and lies in `lhs` unless a change
/// had to spare another owner. The stack storage of `lhs` is never freed.
// SAFETY: The caller passes the consumed operand and the live result.
unsafe fn check_edit(
    lhs: *mut BufferHeader,
    shared: bool,
    out: *mut BufferHeader,
    [before, after]: [u8; 2],
) {
    // SAFETY: See above. A copy has one owner and is freed once.
    unsafe {
        assert!(
            elements(out) == after,
            "the result has exactly its elements"
        );
        let copied = shared && before != after;
        assert!((out != lhs) == copied, "copy only for another owner");
        if copied {
            assert!(claims(out) == 1, "the result has one owner");
            assert!(claims(lhs) == 1, "release the consumed claim once");
            assert!(elements(lhs) == before, "the other owner keeps its set");
            free_storage::<SetOps>(out.cast());
        } else {
            let held = if shared { 2 } else { 1 };
            assert!(claims(lhs) == held, "the claim moves into the result");
        }
    }
}

/// For subtraction and symmetric difference, the number of owners chooses
/// between editing buckets and building a new table. Give each traversal a
/// separate proof, with both right operands in each.
fn check(operation: Operation, oracle: Oracle, shared: bool) {
    both_choices(|subset| check_operands(operation, oracle, shared, subset));
}

/// Run `operation` on {1, 2} and on {2} or {2, 3}.
fn check_operands(operation: Operation, oracle: Oracle, shared: bool, subset: bool) {
    let mut left = ByteSet::of([1, 2]).shared(shared);
    let (mut right, other) = if subset {
        (ByteSet::of([2]), 4)
    } else {
        (ByteSet::of([2, 3]), 12)
    };
    let lhs = (&raw mut left).cast::<BufferHeader>();
    let rhs = (&raw mut right).cast::<BufferHeader>();
    // SAFETY: The operation consumes one claim on the left table and borrows
    // the right one.
    unsafe {
        let out = operation(lhs, rhs);
        check_edit(lhs, shared, out, [6, oracle(6, other)]);
        let kept = claims(rhs) == 1 && elements(rhs) == other;
        assert!(kept, "the right operand is only read");
    }
    no_leak();
    #[cfg(kani)]
    {
        kani::cover!(subset, "every right element is common");
        kani::cover!(!subset, "each side has its own element");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::table::Table::allocate_with, arena::allocate)
)]
#[cfg_attr(kani, kani::stub(crate::collections::table::free_storage, arena::free))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::table::edit::duplicate, unexpected_copy)
)]
pub(in crate::kani_proofs) fn proof_set_union() {
    check(rt_set_union, |a, b| a | b, false);
}

/// Another owner keeps the left set. The first new element copies it.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::table::Table::allocate_with, arena::allocate)
)]
#[cfg_attr(kani, kani::stub(crate::collections::table::free_storage, arena::free))]
pub(in crate::kani_proofs) fn proof_set_union_shared() {
    check(rt_set_union, |a, b| a | b, true);
}

/// Remove each right key from the unique left set in turn.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::unwind(9),
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    ),
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    ),
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp),
    kani::stub(crate::collections::table::Table::allocate_with, arena::allocate),
    kani::stub(crate::collections::table::free_storage, arena::free),
    kani::stub(crate::collections::table::edit::duplicate, unexpected_copy),
    kani::solver(minisat)
)]
pub(in crate::kani_proofs) fn proof_set_subtracting() {
    check(rt_set_subtracting, |a, b| a & !b, false);
}

/// Another owner keeps the original set while the result is built.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::unwind(9),
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    ),
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    ),
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp),
    kani::stub(crate::collections::table::Table::allocate_with, arena::allocate),
    kani::stub(crate::collections::table::free_storage, arena::free),
    kani::stub(crate::collections::table::edit::duplicate, unexpected_copy),
    kani::solver(minisat)
)]
pub(in crate::kani_proofs) fn proof_set_subtracting_shared() {
    check(rt_set_subtracting, |a, b| a & !b, true);
}

/// Removing the last element frees the table while the right operand is still
/// being read. The edit then returns null, which must replace the old handle.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::table::Table::allocate_with, arena::allocate)
)]
#[cfg_attr(kani, kani::stub(crate::collections::table::free_storage, arena::free))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::table::edit::duplicate, unexpected_copy)
)]
pub(in crate::kani_proofs) fn proof_set_subtract_last() {
    let key = 2u8;
    let mut right = ByteSet::of([key]);
    // SAFETY: The new set has one owner, which the operation consumes. The
    // right operand is only read.
    unsafe {
        let lhs = rt_set_insert(EMPTY_BUFFER_HANDLE, &key, &SET_OPS);
        let rhs = (&raw mut right).cast::<BufferHeader>();
        assert!(claims(lhs) == 1 && elements(lhs) == 4);
        let out = rt_set_subtracting(lhs, rhs);
        assert!(out.is_null(), "an empty result has no table");
        assert!(claims(rhs) == 1 && elements(rhs) == 4);
        #[cfg(kani)]
        kani::cover!(out.is_null(), "free the table and return null");
    }
    no_leak();
}

/// Toggle each right key in place.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::unwind(9),
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    ),
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    ),
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp),
    kani::stub(crate::collections::table::Table::allocate_with, arena::allocate),
    kani::stub(crate::collections::table::free_storage, arena::free),
    kani::stub(crate::collections::table::edit::duplicate, unexpected_copy),
    kani::solver(minisat)
)]
pub(in crate::kani_proofs) fn proof_set_symmetric_difference() {
    check(rt_set_symmetric_difference, |a, b| a ^ b, false);
}

/// With another owner, select the exclusive keys from both sides.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::unwind(9),
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    ),
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    ),
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp),
    kani::stub(crate::collections::table::Table::allocate_with, arena::allocate),
    kani::stub(crate::collections::table::free_storage, arena::free),
    kani::stub(crate::collections::table::edit::duplicate, unexpected_copy),
    kani::solver(minisat)
)]
pub(in crate::kani_proofs) fn proof_set_symmetric_difference_shared() {
    check(rt_set_symmetric_difference, |a, b| a ^ b, true);
}

/// An intersection borrows both operands and always makes a new set.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::table::Table::allocate_with, arena::allocate)
)]
#[cfg_attr(kani, kani::stub(crate::collections::table::free_storage, arena::free))]
pub(in crate::kani_proofs) fn proof_set_intersection() {
    both_choices(|equal| {
        let mut left = ByteSet::of([1, 2]);
        let mut right = ByteSet::of(if equal { [2, 1] } else { [2, 3] });
        let lhs = (&raw mut left).cast::<BufferHeader>();
        let rhs = (&raw mut right).cast::<BufferHeader>();
        // SAFETY: Two live byte sets. The result has one owner.
        unsafe {
            let out = rt_set_intersection(lhs, rhs);
            let bits = elements(out);
            let common = if equal { 6 } else { 4 };
            assert!(bits == common, "keep the common elements");
            assert!(out != lhs && out != rhs && claims(out) == 1);
            assert!(claims(lhs) == 1 && elements(lhs) == 6);
            let original = if equal { 6 } else { 12 };
            assert!(
                claims(rhs) == 1 && elements(rhs) == original,
                "intersection preserves the borrowed right set"
            );
            #[cfg(kani)]
            {
                kani::cover!(equal && bits == 6, "same elements in opposite order");
                kani::cover!(!equal && bits == 4, "one exclusive element on each side");
            }
            free_storage::<SetOps>(out.cast());
        }
        no_leak();
    });
}

/// A larger right operand makes the runtime select the remaining elements of
/// the left one. The left table is then given up, even without another owner.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, dispose_byte_set)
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::table::Table::allocate_with, arena::allocate)
)]
#[cfg_attr(kani, kani::stub(crate::collections::table::free_storage, arena::free))]
pub(in crate::kani_proofs) fn proof_set_subtract_larger() {
    both_choices(|whole| {
        both_owner_counts(|shared| {
            if whole {
                check_larger(ByteSet::of([1]), ByteSet::of([1, 2]), shared, [2, 6]);
            } else {
                let right = ByteSet::of([2, 3, 4]);
                check_larger(ByteSet::of([1, 2]), right, shared, [6, 28]);
            }
            #[cfg(kani)]
            {
                kani::cover!(!shared && !whole, "keep an element and free the operand");
                kani::cover!(!shared && whole, "free the operand and return an empty set");
                kani::cover!(
                    shared && !whole,
                    "keep an element and preserve the other claim"
                );
                kani::cover!(shared && whole, "nothing left for this owner");
            }
        });
    });
}

/// The solver keeps the left table on the stack, where it knows the callbacks.
/// `dispose_byte_set` then stands in for the destructor and counts the free.
fn check_larger(left: ByteSet, mut right: ByteSet, shared: bool, [before, other]: [u8; 2]) {
    let left = left.shared(shared);
    #[cfg(kani)]
    let mut left = left;
    #[cfg(kani)]
    let lhs = {
        crate::arc::header::record_allocation();
        (&raw mut left).cast::<BufferHeader>()
    };
    #[cfg(not(kani))]
    let lhs = left.boxed();
    let rhs = (&raw mut right).cast::<BufferHeader>();
    // SAFETY: The operation consumes one claim on the left table. A second
    // one keeps it for the later checks.
    unsafe {
        let out = rt_set_subtracting(lhs, rhs);
        let rest = before & !other;
        assert!(elements(out) == rest, "select the elements that remain");
        assert!(out.is_null() == (rest == 0), "an empty result has no table");
        if shared {
            assert!(claims(lhs) == 1, "release the consumed claim once");
            assert!(elements(lhs) == before, "the other owner keeps its set");
            crate::arc::header::rt_rc_dec(lhs.cast());
        }
        if !out.is_null() {
            assert!(claims(out) == 1, "the result has one owner");
            free_storage::<SetOps>(out.cast());
        }
        assert!(claims(rhs) == 1, "the right operand is only read");
        assert!(elements(rhs) == other);
    }
    no_leak();
}

/// Without a common element the consumed claim comes back as the result.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
pub(in crate::kani_proofs) fn proof_set_subtract_disjoint() {
    both_owner_counts(|shared| {
        let mut left = ByteSet::of([1]).shared(shared);
        let mut right = ByteSet::of([3, 2]);
        let lhs = (&raw mut left).cast::<BufferHeader>();
        let rhs = (&raw mut right).cast::<BufferHeader>();
        // SAFETY: The operation consumes one claim on the left table and
        // borrows the right table, which lives until the last assertion.
        unsafe {
            let out = rt_set_subtracting(lhs, rhs);
            check_edit(lhs, shared, out, [2, 2]);
            assert!(
                claims(rhs) == 1 && elements(rhs) == 12,
                "keep the borrowed set unchanged"
            );
        }
        no_leak();
        #[cfg(kani)]
        {
            kani::cover!(shared, "another owner");
            kani::cover!(!shared, "no other owner");
        }
    });
}

/// Both operands can name one table with two claims. The borrowed claim must
/// survive, and so must the elements that the operation still has to read.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::table::Table::allocate_with, arena::allocate)
)]
#[cfg_attr(kani, kani::stub(crate::collections::table::free_storage, arena::free))]
pub(in crate::kani_proofs) fn proof_set_algebra_aliases() {
    let operations: [(Operation, bool); 3] = [
        (rt_set_union, true),
        (rt_set_subtracting, false),
        (rt_set_symmetric_difference, false),
    ];
    let choice = usize::from(kani::any::<u8>() % 3);
    for (at, (operation, keeps)) in operations.into_iter().enumerate() {
        if cfg!(kani) && at != choice {
            continue;
        }
        let mut table = ByteSet::of([1, 2]).shared(true);
        let set = (&raw mut table).cast::<BufferHeader>();
        // SAFETY: The operation consumes one of two claims. Without a copy
        // the result is that same claim again.
        unsafe {
            let out = operation(set, set);
            assert!(out == if keeps { set } else { EMPTY_BUFFER_HANDLE });
            assert!(
                claims(set) == if keeps { 2 } else { 1 },
                "the borrowed operand keeps its own claim"
            );
            assert!(elements(set) == 6, "the borrowed operand is unchanged");
        }
        no_leak();
    }
    #[cfg(kani)]
    {
        kani::cover!(choice == 0, "union with itself");
        kani::cover!(choice == 1, "difference with itself");
        kani::cover!(choice == 2, "symmetric difference with itself");
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn smoke() {
    proof_set_union();
    proof_set_union_shared();
    proof_set_subtracting();
    proof_set_subtracting_shared();
    proof_set_subtract_last();
    proof_set_symmetric_difference();
    proof_set_symmetric_difference_shared();
    proof_set_intersection();
    proof_set_subtract_larger();
    proof_set_subtract_disjoint();
    proof_set_algebra_aliases();
}

/// All 64 ordered pairs of subsets of three elements, with a shared and an
/// unshared left operand, against the bit operations.
#[cfg(all(test, not(kani)))]
#[test]
fn native_algebra_all_three_key_subsets() {
    use crate::arc::header::{rt_rc_dec, rt_rc_inc};

    fn build(mask: u8) -> *mut BufferHeader {
        (1..=3u8)
            .filter(|key| mask & 1 << key != 0)
            .fold(EMPTY_BUFFER_HANDLE, |set, key| {
                // SAFETY: Each insertion consumes the previous byte set.
                unsafe { rt_set_insert(set, &key, &SET_OPS) }
            })
    }

    // SAFETY: Every handle built here is consumed once. Null has no claim.
    let release = |set: *mut BufferHeader| unsafe { rt_rc_dec(set.cast()) };
    let edits: [(Operation, Oracle); 3] = [
        (rt_set_union, |a, b| a | b),
        (rt_set_subtracting, |a, b| a & !b),
        (rt_set_symmetric_difference, |a, b| a ^ b),
    ];
    for (a, b) in (0..64u8).map(|pair| (pair % 8 * 2, pair / 8 * 2)) {
        let (l, r) = (build(a), build(b));
        // SAFETY: Each edit gets its own claim on the left operand.
        unsafe {
            for (edit, oracle) in edits {
                let unique = edit(build(a), r);
                assert_eq!(elements(unique), oracle(a, b));
                release(unique);
                rt_rc_inc(l.cast());
                let copied = edit(l, r);
                assert_eq!(elements(copied), oracle(a, b));
                release(copied);
                rt_rc_inc(l.cast());
                let own = edit(l, l);
                assert_eq!(elements(own), oracle(a, a));
                release(own);
                assert_eq!((elements(l), elements(r)), (a, b));
            }
            let common = rt_set_intersection(l, r);
            assert_eq!(elements(common), a & b);
            assert_eq!((elements(l), elements(r)), (a, b));
            release(common);
            assert_eq!(rt_set_is_subset(l, r), a & !b == 0);
            assert_eq!(rt_set_is_disjoint(l, r), a & b == 0);
        }
        release(l);
        release(r);
    }
}
