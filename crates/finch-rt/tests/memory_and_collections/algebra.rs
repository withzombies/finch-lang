//! Set algebra on large tables. The left operand has one claim or two, and
//! the right one is small, similar or larger.

use super::*;
use finch_abi::EMPTY_BUFFER_HANDLE;
use finch_abi::symbols::{
    RT_SET_INTERSECTION, RT_SET_SUBTRACTING, RT_SET_SYMMETRIC_DIFFERENCE, RT_SET_UNION,
    consumes_first_argument,
};
use finch_rt::collections::set::{
    rt_set_contains, rt_set_intersection, rt_set_len, rt_set_new, rt_set_remove,
    rt_set_subtracting, rt_set_symmetric_difference, rt_set_union, set_ops_i64,
};
use std::ops::Range;

/// A set of the numbers in the range, with space for exactly those.
fn numbers(range: Range<i64>) -> *mut BufferHeader {
    let ops = set_ops_i64();
    let count = range.clone().count();
    // SAFETY: Each insertion consumes the previous set.
    unsafe {
        range.fold(rt_set_new(count, &ops), |set, key| {
            rt_set_insert(set, (&raw const key).cast(), &ops)
        })
    }
}

#[test]
fn set_algebra_keeps_other_owners_and_leaves_no_sparse_table() {
    const COUNT: i64 = if cfg!(miri) { 64 } else { 4096 };
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    for right in [
        0..0,
        7..8,
        0..COUNT,
        0..COUNT - 1,
        1..COUNT + 1,
        COUNT / 2..COUNT * 2,
        COUNT..COUNT + 9,
    ] {
        for shared in [false, true] {
            for symmetric in [false, true] {
                let lhs = numbers(0..COUNT);
                let rhs = numbers(right.clone());
                // SAFETY: The operation consumes one claim on the left set.
                // Every result and both operands are released once.
                unsafe {
                    if shared {
                        rt_rc_inc(lhs.cast());
                    }
                    let out = if symmetric {
                        rt_set_symmetric_difference(lhs, rhs)
                    } else {
                        rt_set_subtracting(lhs, rhs)
                    };
                    let mut len = 0;
                    for key in 0..COUNT * 2 {
                        let (left, right) = (key < COUNT, right.contains(&key));
                        let expected = left && !right || symmetric && right && !left;
                        let slot = (&raw const key).cast();
                        assert_eq!(rt_set_contains(out, slot), expected, "{key} {right:?}");
                        len += usize::from(expected);
                    }
                    assert_eq!(rt_set_len(out), len);
                    if len == 0 {
                        assert_eq!(out, EMPTY_BUFFER_HANDLE);
                    } else {
                        // A reader visits every bucket, also the empty ones.
                        assert!((*out).cap <= 8 * len.max(8), "{} of {len}", (*out).cap);
                    }
                    if shared {
                        assert_eq!(rt_set_len(lhs), usize::try_from(COUNT).unwrap());
                        rt_rc_dec(lhs.cast());
                    }
                    rt_rc_dec(out.cast());
                    rt_rc_dec(rhs.cast());
                }
            }
        }
    }
    assert_eq!(snap.delta_live(), 0);
}

/// A copy of a nearly empty table is a small one. The other owner keeps its
/// table with all the entries.
#[test]
fn removal_from_a_sparse_shared_set_copies_to_a_small_one() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    // SAFETY: Each removal consumes one claim. The other is released below.
    unsafe {
        let middle = 1_i64;
        let mut set = numbers(0..64);
        for key in 3_i64..64 {
            set = rt_set_remove(set, (&raw const key).cast());
        }
        rt_rc_inc(set.cast());
        let rest = rt_set_remove(set, (&raw const middle).cast());
        assert!((*set).cap > 8 && (*rest).cap == 8);
        for key in 0_i64..64 {
            let slot = (&raw const key).cast();
            assert_eq!(rt_set_contains(set, slot), key < 3);
            assert_eq!(rt_set_contains(rest, slot), key == 0 || key == 2);
        }
        rt_rc_dec(set.cast());
        rt_rc_dec(rest.cast());
    }
    assert_eq!(snap.delta_live(), 0);
}

/// Compiled code and the interpreter release the left operand of every
/// function that is not in the list of the consuming ones.
#[test]
fn the_compiler_knows_which_set_operations_consume_a_claim() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    // SAFETY: Each operand has the claims that are released below. An
    // operation that consumes one leaves the other.
    unsafe {
        for name in [
            RT_SET_UNION,
            RT_SET_INTERSECTION,
            RT_SET_SUBTRACTING,
            RT_SET_SYMMETRIC_DIFFERENCE,
        ] {
            let (lhs, rhs) = (numbers(0..4), numbers(2..6));
            rt_rc_inc(lhs.cast());
            let out = match name {
                RT_SET_UNION => rt_set_union(lhs, rhs),
                RT_SET_INTERSECTION => rt_set_intersection(lhs, rhs),
                RT_SET_SUBTRACTING => rt_set_subtracting(lhs, rhs),
                _ => rt_set_symmetric_difference(lhs, rhs),
            };
            let left = (*lhs).header.strong_count(Ordering::Acquire);
            assert_eq!(left == 1, consumes_first_argument(name), "{name}");
            assert_eq!((*rhs).header.strong_count(Ordering::Acquire), 1, "{name}");
            for _ in 0..left {
                rt_rc_dec(lhs.cast());
            }
            rt_rc_dec(rhs.cast());
            rt_rc_dec(out.cast());
        }
    }
    assert_eq!(snap.delta_live(), 0);
}
