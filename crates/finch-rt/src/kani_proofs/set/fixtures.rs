//! Eight-bucket set fixtures, callback contracts and checks for the
//! scalar set-algebra oracle. None of these helpers are runtime exports.

use crate::collections::array::array_elem_ops_copy;
use crate::collections::dict::rt_key_eq_u8;
use crate::collections::set::*;
#[cfg(kani)]
use core::sync::atomic::Ordering::Relaxed;
#[cfg(any(kani, test))]
use finch_abi::EMPTY_BUFFER_HANDLE;
use finch_abi::{BufferHeader, ObjHeader};

// Each action that decrements a claim leaves a live owner of an acyclic
// object. Reaching the worklist or recording a cycle is a proof failure.
#[cfg(kani)]
pub(super) fn unexpected_arc_path(_: *mut ObjHeader) {
    assert!(false, "non-final acyclic release left the fast path");
}

// The only temporaries in these byte-table operations are one-byte slots.
// Both sides of a nested CoW copy must retain distinct addresses.
#[cfg(kani)]
pub(super) unsafe fn byte_temp<R>(size: usize, align: usize, f: impl FnOnce(*mut u8) -> R) -> R {
    assert!(size == 1 && align == 1);
    let mut byte = core::mem::MaybeUninit::<u8>::uninit();
    f(byte.as_mut_ptr())
}

pub(super) fn key<T>(k: &T) -> *const u8 {
    core::ptr::from_ref(k).cast()
}

// Force colliding keys to wrap from the last bucket to the first.
pub(super) unsafe extern "C" fn last_bucket(_: *const u8, _: u64, _: u64) -> u64 {
    7
}

pub(super) const OPS: SetOps = SetOps {
    key: array_elem_ops_copy::<u8>(),
    hash: last_bucket,
    eq: rt_key_eq_u8,
};

// Exact header, metadata, slot states and key storage for an eight-bucket
// set. Borrow the whole fixture to preserve provenance across its regions.
#[repr(C)]
pub(super) struct Table<T> {
    pub(super) header: BufferHeader,
    pub(super) meta: SetMeta,
    pub(super) states: [u8; 8],
    pub(super) keys: [T; 8],
}

impl<T> Table<T> {
    pub(super) fn meta(ops: SetOps) -> SetMeta {
        SetMeta {
            ops,
            seed0: 1,
            seed1: 2,
            states_offset: core::mem::offset_of!(Self, states),
            keys_offset: core::mem::offset_of!(Self, keys),
            total_alloc_size: size_of::<Self>(),
            alloc_align: align_of::<Self>(),
        }
    }
}

pub(super) type Pair = Table<u8>;

impl Pair {
    pub(super) fn new(a: u8, b: u8) -> Self {
        assert_ne!(a, b);
        Self {
            header: BufferHeader::new_local(&SET_TYPE_DESC, 2, 8),
            meta: Self::meta(OPS),
            states: [1, 0, 0, 0, 0, 0, 0, 1],
            keys: [b, 0, 0, 0, 0, 0, 0, a],
        }
    }

    pub(super) fn single(a: u8) -> Self {
        let mut value = Self::new(a, a ^ 1);
        value.header.len = 1;
        value.states[0] = 0;
        value
    }

    pub(super) fn handle(&self) -> *const BufferHeader {
        core::ptr::from_ref(self).cast()
    }
}

pub(super) extern "C" fn count_child(child: *mut ObjHeader, ctx: *mut u8) {
    // SAFETY: Only used for a synchronous traversal with a live output slot.
    unsafe {
        let found = &mut *ctx.cast::<*mut ObjHeader>();
        assert!(found.is_null(), "visit a single occupied slot once");
        *found = child;
    }
}

// End the Kani fixture at the exact storage handoff. Reject premature or
// repeated disposal. The raw deallocator runs in the reserve proof and
// on the actual box in native and Miri smoke.
#[cfg(kani)]
pub(super) unsafe fn observe_free(obj: *mut ObjHeader) {
    // SAFETY: This final callback owns the dead header in the stack fixture.
    assert_eq!(unsafe { (*obj).count.swap(1, Relaxed) }, 0);
}

#[cfg(kani)]
pub(super) fn unexpected_allocation(_: usize, _: SetOps, _: u64, _: u64) -> *mut BufferHeader {
    panic!("unexpected resize of a unique set with space");
}

// Model a byte resource whose release invalidates its slot.
pub(super) unsafe extern "C" fn invalidate(k: *mut u8) {
    // SAFETY: The sole caller passes an owned byte for destruction.
    unsafe {
        assert_eq!(*k, 1);
        *k = 0;
    }
}

// The traversals feed each returned handle back into the next insertion.
// Check that chain in Kani with an independent oracle: one immutable token
// per possible subset of byte keys 1, 2 and 3. The traversal must treat
// each token as opaque. Real inserts have their own proofs. Native smoke
// and Miri allocate the actual result and read back every member.
#[cfg(kani)]
static MASKS: [u64; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

#[cfg(kani)]
fn token(mask: u8) -> *mut BufferHeader {
    if mask == 0 {
        EMPTY_BUFFER_HANDLE
    } else {
        (&raw const MASKS[mask as usize]).cast_mut().cast()
    }
}

#[cfg(kani)]
pub(super) unsafe extern "C" fn collect_byte(
    out: *mut BufferHeader,
    value: *const u8,
    ops: *const SetOps,
) -> *mut BufferHeader {
    // SAFETY: Live byte slot and operation table. The accumulator is null
    // initially, then the most recent insertion's token.
    unsafe {
        assert_eq!((*ops).key.elem_size, 1);
        let byte = *value;
        assert!((1..=3).contains(&byte));
        token(output_bits(out) | (1 << byte))
    }
}

/// # Safety
/// The output is the sole result of a byte set traversal, or its Kani token.
pub(super) unsafe fn output_bits(out: *mut BufferHeader) -> u8 {
    if out.is_null() {
        return 0;
    }
    #[cfg(kani)]
    {
        // SAFETY: The handle denotes an immutable aligned MASKS entry.
        let bits = unsafe { *out.cast::<u64>() } as u8;
        assert_eq!(out, token(bits), "forward the previous result");
        bits
    }
    #[cfg(not(kani))]
    // SAFETY: This owns the sole result claim, containing plain bytes.
    unsafe {
        let mut bits = 0u8;
        for k in set_elements(out) {
            bits |= 1u8 << *k;
        }
        assert_eq!(rt_set_len(out), bits.count_ones() as usize);
        crate::arc::header::rt_rc_dec(out.cast());
        bits
    }
}

pub(super) fn operands(equal: bool) -> (Pair, Pair, u8, u8) {
    let x = if equal { 1 } else { 3 };
    let left = Pair::new(1, 2);
    let right = Pair::new(2, x);
    let a = (1 << 1) | (1 << 2);
    let b = (1 << 2) | (1 << x);
    (left, right, a, b)
}

// Independently check real C ABI results against the algebra proof's bit
// oracle on all 64 ordered pairs, including empty and disjoint operands.
#[cfg(all(test, not(kani)))]
#[test]
fn native_algebra_all_three_key_subsets() {
    use crate::arc::header::rt_rc_dec;

    fn build(mask: u8) -> *mut BufferHeader {
        let mut set = EMPTY_BUFFER_HANDLE;
        for byte in 1..=3u8 {
            if mask & (1 << byte) != 0 {
                // SAFETY: The current owner transfers a byte table on each call.
                set = unsafe { rt_set_insert(set, &byte, &OPS) };
            }
        }
        set
    }

    for a in (0u8..16).step_by(2) {
        let l = build(a);
        for b in (0u8..16).step_by(2) {
            let r = build(b);
            // SAFETY: Operations borrow two live inputs. Consume each
            // independent result, then the right input, exactly once.
            unsafe {
                assert_eq!(output_bits(rt_set_union(l, r)), a | b);
                assert_eq!(output_bits(rt_set_intersection(l, r)), a & b);
                assert_eq!(output_bits(rt_set_subtracting(l, r)), a & !b);
                assert_eq!(output_bits(rt_set_symmetric_difference(l, r)), a ^ b);
                assert_eq!(rt_set_is_subset(l, r), a & !b == 0);
                assert_eq!(rt_set_is_disjoint(l, r), a & b == 0);
                rt_rc_dec(r.cast());
            }
        }
        // SAFETY: Same-input aliases are borrowed. Release the original last.
        unsafe {
            assert_eq!(output_bits(rt_set_union(l, l)), a);
            assert_eq!(output_bits(rt_set_symmetric_difference(l, l)), 0);
            rt_rc_dec(l.cast());
        }
    }
}
