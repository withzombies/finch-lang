//! Insert or remove one array element. Both consume the caller's claim and
//! return the resulting owned handle. A unique buffer keeps its storage and
//! shifts the elements after the edit. Any other owner forces a copy.

use core::ptr::copy;

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, buffer_len};

use super::array::{
    ArrayMeta, ElemOps, alloc_array_buffer, array_elem_ptr, copy_around, read_array_meta,
    rt_array_push, with_aligned_temp,
};
use super::elem::{Transfer, release, transfer};
use crate::arc::header::{rt_rc_dec, try_demote_unique_cow_buffer};

/// The position an insertion uses. One before the start or past the end moves
/// to the nearest end.
#[cfg_attr(kani, kani::ensures(|at: &usize| *at as i128 == (index as i128).clamp(0, len as i128)))]
pub(crate) fn insertion_index(index: isize, len: usize) -> usize {
    usize::try_from(index).map_or(0, |at| at.min(len))
}

/// Moves the last element to `index` and every element from there up by one.
///
/// # Safety
/// - `buf` must be a uniquely owned, live `Array` buffer with matching `meta`.
/// - `index < (*buf).len`.
// KANI: proof_array_move_last
pub(crate) unsafe fn move_last_to(buf: *mut BufferHeader, meta: &ArrayMeta, index: usize) {
    let size = meta.ops.elem_size;
    // SAFETY: Every slot named here is below the length of a buffer that only
    // the caller can reach. `copy` permits the overlap between the two ranges.
    // KANI: proof_array_move_last
    unsafe {
        let last = (*buf).len - 1;
        if size == 0 || index == last {
            return;
        }
        let slot = array_elem_ptr(buf, meta, index);
        with_aligned_temp(size, meta.ops.elem_align, |moved| {
            transfer(
                &meta.ops,
                array_elem_ptr(buf, meta, last),
                moved,
                1,
                Transfer::Move,
            );
            copy(slot, slot.add(size), (last - index) * size);
            transfer(&meta.ops, moved, slot, 1, Transfer::Move);
        });
    }
}

/// Returns `buf` with `*elem_ptr` inserted before `index`. See
/// [`insertion_index`] for an index outside the array.
///
/// # Safety
/// The same requirements as [`rt_array_push`].
#[unsafe(no_mangle)]
// KANI: proof_array_insert_order
pub unsafe extern "C" fn rt_array_insert(
    buf: *mut BufferHeader,
    elem_ptr: *const u8,
    ops: *const ElemOps,
    index: isize,
) -> *mut BufferHeader {
    // SAFETY: The caller satisfies the append. Its result has only this owner
    // and holds at least the new element, so the clamped index is below its length.
    // KANI: proof_array_insert_order
    unsafe {
        let index = insertion_index(index, buffer_len(buf));
        let buf = rt_array_push(buf, elem_ptr, ops);
        move_last_to(buf, &read_array_meta(buf), index);
        buf
    }
}

/// Returns `buf` without the element at `index`, or `buf` itself if there is
/// no such element. The removed value is released after the edit is complete.
///
/// # Safety
/// `buf` must be null or a live owned `Array` handle (1 claim transferred).
#[unsafe(no_mangle)]
// KANI: proof_array_remove_claims
pub unsafe extern "C" fn rt_array_remove(
    buf: *mut BufferHeader,
    index: isize,
) -> *mut BufferHeader {
    // SAFETY: `buffer_len` accepts null.
    // KANI: proof_array_remove_claims
    let len = unsafe { buffer_len(buf) };
    let Some(index) = usize::try_from(index).ok().filter(|&at| at < len) else {
        return buf;
    };
    // SAFETY: The array has an element, so `buf` is live and holds metadata.
    // KANI: proof_array_remove_claims
    unsafe {
        let meta = read_array_meta(buf);
        if try_demote_unique_cow_buffer(buf) {
            remove_in_place(buf, &meta, index);
            buf
        } else {
            let rest = copy_without(buf, &meta, index);
            rt_rc_dec(buf.cast::<ObjHeader>());
            rest
        }
    }
}

/// # Safety
/// The same requirements as [`move_last_to`].
// KANI: proof_array_remove_claims
unsafe fn remove_in_place(buf: *mut BufferHeader, meta: &ArrayMeta, index: usize) {
    let ops = &meta.ops;
    // SAFETY: The removed value moves to separate storage before its slot is
    // overwritten. The length then covers only the elements that remain.
    // KANI: proof_array_remove_claims
    unsafe {
        let last = (*buf).len - 1;
        let slot = array_elem_ptr(buf, meta, index);
        with_aligned_temp(ops.elem_size, ops.elem_align, |removed| {
            transfer(ops, slot, removed, 1, Transfer::Move);
            if index < last && ops.elem_size > 0 {
                copy(
                    slot.add(ops.elem_size),
                    slot,
                    (last - index) * ops.elem_size,
                );
            }
            (*buf).len = last;
            release(ops, removed);
        });
    }
}

/// # Safety
/// `buf` must be a live `Array` buffer with matching `meta` and
/// `index < (*buf).len`. The caller keeps its claim.
// KANI: proof_array_remove_claims
unsafe fn copy_without(
    buf: *mut BufferHeader,
    meta: &ArrayMeta,
    index: usize,
) -> *mut BufferHeader {
    // SAFETY: The caller's claim keeps every source element alive. The new
    // buffer has one slot for each, and its length covers them only after
    // each owns its claim.
    // KANI: proof_array_remove_claims
    unsafe {
        let rest = (*buf).len - 1;
        if rest == 0 {
            return EMPTY_BUFFER_HANDLE;
        }
        let next = alloc_array_buffer(rest, meta.ops);
        copy_around(buf, meta, index, next, index);
        (*next).len = rest;
        next
    }
}
