//! Move, copy or release stored elements through their [`ElemOps`]. Every
//! collection edit is built from these steps, so the size check, the byte
//! copy and the claim that belongs to it are written once.

use core::ptr;

use super::array::{ElemOps, with_aligned_temp};

/// What happens to the claims of elements written to a new place.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transfer {
    /// The claims go with the bytes. The source slots own nothing afterwards.
    Move,
    /// The source keeps its claims, and each copy takes its own.
    Copy,
}

/// Writes `count` consecutive elements from `from` to `to`.
///
/// # Safety
/// Both ranges must lie in live storage for elements of `ops` and must not
/// overlap. The source is initialized. After a move it must not be used as
/// an owner again.
#[inline]
// KANI: proof_array_owned_edges
pub(crate) unsafe fn transfer(
    ops: &ElemOps,
    from: *const u8,
    to: *mut u8,
    count: usize,
    how: Transfer,
) {
    // Both ranges exist, so their size in bytes fits.
    let bytes = count * ops.elem_size;
    if bytes > 0 {
        // SAFETY: The caller provides two separate ranges of this size.
        // KANI: proof_array_owned_edges
        unsafe { ptr::copy_nonoverlapping(from, to, bytes) };
    }
    if how == Transfer::Copy && ops.retain.is_some() {
        for i in 0..count {
            // SAFETY: Slot `i` holds a copy whose source is still owned.
            // KANI: proof_array_owned_edges
            unsafe { retain(ops, to.add(i * ops.elem_size)) };
        }
    }
}

/// Acquires a claim for the element whose bytes are in `slot`.
///
/// # Safety
/// `slot` must hold an initialized element of `ops` that some owner keeps
/// alive during the call.
#[inline]
// KANI: proof_array_owned_edges
pub(crate) unsafe fn retain(ops: &ElemOps, slot: *const u8) {
    if let Some(retain) = ops.retain {
        // SAFETY: The callback was made for this element type.
        // KANI: proof_array_owned_edges
        unsafe { retain(slot) };
    }
}

/// Releases the claim held by one element. The slot owns nothing afterwards.
///
/// # Safety
/// `slot` must hold an initialized, owned element of `ops`.
#[inline]
// KANI: proof_array_set_snapshot
pub(crate) unsafe fn release(ops: &ElemOps, slot: *mut u8) {
    if let Some(release) = ops.release {
        // SAFETY: The caller gives up the claim in this slot.
        // KANI: proof_array_set_snapshot
        unsafe { release(slot) };
    }
}

/// Replaces the element in `slot` with a copy of `new`, which may be the same
/// slot. The old element is released last, because that can run a user hook
/// and because `new` may depend on the old element's claim.
///
/// # Safety
/// `slot` must hold an owned element of `ops` that nobody else can reach.
/// `new` must hold an initialized element of the same type.
// KANI: proof_array_set_snapshot
pub(crate) unsafe fn replace(ops: &ElemOps, slot: *mut u8, new: *const u8) {
    // SAFETY: The temporary slot keeps the old claim while `slot` is
    // overwritten. `copy` permits `new` and `slot` to be the same address.
    // KANI: proof_array_set_snapshot
    unsafe {
        with_aligned_temp(ops.elem_size, ops.elem_align, |old| {
            transfer(ops, slot, old, 1, Transfer::Move);
            if ops.elem_size > 0 {
                ptr::copy(new, slot, ops.elem_size);
            }
            retain(ops, slot);
            release(ops, old);
        });
    }
}
