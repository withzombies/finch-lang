//! Set, append, insert, pop or remove one array element, or append a whole
//! array. Each edit consumes the caller's claim and returns the claim on the
//! result. A unique buffer keeps its storage or is enlarged. Any other owner
//! forces a copy, which goes directly to the final places.

use core::ptr::copy;
use core::sync::atomic::Ordering::Relaxed;

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, buffer_len};

use super::array::{
    ArrayMeta, ElemOps, alloc_array_buffer, array_elem_ptr, copy_range, copy_slots, enlarge,
    extend, next_growth_cap, read_array_meta, shared_cow_push_cap, with_aligned_temp,
};
use super::copies;
use super::elem::{self, Transfer, release, transfer};
use crate::arc::header::{
    admits_child, rt_rc_dec, rt_rc_inc, share_child, try_edit_unique_cow_buffer,
};

/// Returns a CoW `Array` with `index` replaced by `*elem_ptr`.
///
/// Consumes one owned claim on `buf` and returns the resulting owned handle.
/// Traps (aborts) if `index >= len`. Follows strict replacement ordering
/// (`guide/src/actors-locks-and-cleanup.md#static-checks-on-onexit`): retains the new value
/// and installs it completely before releasing the displaced old element.
///
/// # Safety
/// - `buf` must be a live owned `Array` handle (1 claim transferred to this call).
/// - `elem_ptr` must point to a valid readable element of the array's element type.
#[runtime(takes(0), names_caller)]
#[unsafe(no_mangle)]
// KANI: proof_array_set_snapshot
pub unsafe extern "C" fn rt_array_set(
    buf: *mut BufferHeader,
    index: usize,
    elem_ptr: *const u8,
) -> *mut BufferHeader {
    // SAFETY: `buffer_len` safely handles null.
    // KANI: proof_array_set_snapshot
    let len = unsafe { buffer_len(buf) };
    if index >= len {
        crate::trap::at_caller(format_args!(
            "array index {index} out of bounds for length {len}"
        ));
    }
    // SAFETY: `index < len` implies `buf` is non-null and live. Only a buffer
    // without other owners is changed. The copy takes every element before
    // the claim that keeps them alive is released, so `elem_ptr` may point
    // into the old buffer.
    // KANI: proof_array_set_snapshot
    unsafe {
        let meta = read_array_meta(buf);
        if can_edit(buf, &meta) {
            share_child(buf, elem_ptr, &meta.ops);
            debug_assert!(admits_child(buf, elem_ptr, &meta.ops));
            elem::replace(&meta.ops, array_elem_ptr(buf, &meta, index), elem_ptr);
            return buf;
        }
        let next = alloc_array_buffer(len, meta.ops);
        copy_with(buf, &meta, index, elem_ptr, index + 1, next);
        next
    }
}

/// Whether the caller can change `buf` in place. A shared one stays shared.
///
/// # Safety
/// `buf` must be a live `Array` buffer with matching `meta`, a claim that
/// belongs to the caller and no other use of that claim.
#[inline]
// KANI: proof_array_set_snapshot
unsafe fn can_edit(buf: *mut BufferHeader, meta: &ArrayMeta) -> bool {
    // SAFETY: The caller owns the claim. The metadata describes the elements.
    // KANI: proof_array_set_snapshot
    unsafe { try_edit_unique_cow_buffer(buf, meta.ops.retain.is_some()) }
}

/// Fills `next` with a copy of `*elem` at `index`, the elements before
/// `index` and those from `rest` on, and releases the claim on `buf`.
///
/// # Safety
/// - `buf` must be a live `Array` buffer with matching `meta`, a claim that
///   belongs to the caller and `index <= rest <= (*buf).len`.
/// - `elem` must hold an initialized element, which may be in `buf`.
/// - `next` must be a new array for the same elements with room for them.
// KANI: proof_array_push_second
unsafe fn copy_with(
    buf: *mut BufferHeader,
    meta: &ArrayMeta,
    index: usize,
    elem: *const u8,
    rest: usize,
    next: *mut BufferHeader,
) {
    // SAFETY: The claim keeps every source element alive until the end. The
    // new length covers its elements only after each owns its own claim.
    // KANI: proof_array_push_second
    unsafe {
        let len = (*buf).len;
        let slot = array_elem_ptr(next, meta, index);
        transfer(&meta.ops, elem, slot, 1, Transfer::Copy);
        copy_slots(buf, meta, 0..index, next, 0);
        copy_slots(buf, meta, rest..len, next, index + 1);
        (*next).len = index + 1 + (len - rest);
        copies::record(index + (len - rest));
        rt_rc_dec(buf.cast::<ObjHeader>());
    }
}

/// Appends `*elem_ptr` to `buf` using Copy-on-Write semantics, consuming one
/// owned claim on `buf` and returning the resulting owned handle.
///
/// # Safety
/// - `buf` must be null or a live owned `Array` handle (1 claim transferred).
/// - `elem_ptr` must point to a valid readable element of the array's type,
///   which may be in `buf`.
/// - `ops` must be a valid non-null pointer to [`ElemOps`] matching `buf`.
#[runtime(takes(0))]
#[unsafe(no_mangle)]
// KANI: proof_array_push_second
pub unsafe extern "C" fn rt_array_push(
    buf: *mut BufferHeader,
    elem_ptr: *const u8,
    ops: *const ElemOps,
) -> *mut BufferHeader {
    if ops.is_null() {
        eprintln!("finch runtime trap: rt_array_push called with null ElemOps");
        std::process::abort();
    }
    // SAFETY: The caller satisfies the contract of an insertion.
    // KANI: proof_array_push_second
    unsafe {
        if buf.is_null() {
            let first = alloc_array_buffer(next_growth_cap(0, 1), *ops);
            append(first, &read_array_meta(first), 0, elem_ptr);
            return first;
        }
        let len = (*buf).len;
        if len < (*buf).cap {
            let meta = read_array_meta(buf);
            if can_edit(buf, &meta) {
                share_child(buf, elem_ptr, &meta.ops);
                append(buf, &meta, len, elem_ptr);
                return buf;
            }
        }
        insert_at(buf, len, elem_ptr)
    }
}

/// Appends every element of `more` to `buf`, consuming one owned claim on
/// `buf` and returning the resulting owned handle.
///
/// There is one allocation at most and one copy of the bytes. Only counted
/// elements need more work. An empty handle has no room of its own, so the
/// result is then `more` itself, as for a slice of a whole array.
///
/// # Safety
/// - `buf` must be null or a live owned `Array` handle (1 claim transferred).
/// - `more` must be null or a live `Array` of the same element type with a
///   claim of its own during the call. It may be the same array as `buf`.
#[runtime(takes(0))]
#[unsafe(no_mangle)]
// KANI: proof_array_append_all
pub unsafe extern "C" fn rt_array_append_all(
    buf: *mut BufferHeader,
    more: *mut BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Both handles are null or live. A second claim on the same array
    // makes `can_edit` refuse, so an edit in place reads from another array.
    // Without the edit, every element is copied before the old claim goes.
    // KANI: proof_array_append_all
    unsafe {
        let count = buffer_len(more);
        if count == 0 {
            return buf;
        }
        if buf.is_null() {
            rt_rc_inc(more.cast::<ObjHeader>());
            return more;
        }
        let (meta, added) = (read_array_meta(buf), read_array_meta(more));
        if can_edit(buf, &meta) {
            debug_assert!(buf != more);
            share_children(buf, more, &added, count);
            let from = array_elem_ptr(more, &added, 0);
            return extend(buf, &meta.ops, from, count, Transfer::Copy);
        }
        join(buf, &meta, more, &added)
    }
}

/// Copies both arrays into a new one of the right size and releases the claim
/// on `buf`. As in `rt_array_push`, spare room of the old array is kept.
///
/// # Safety
/// `buf` and `more` must be live arrays for the same elements with matching
/// `meta` and `added`, each with a claim during the call. The one on `buf`
/// belongs to the caller. Both may be the same array.
// KANI: proof_array_append_all
unsafe fn join(
    buf: *mut BufferHeader,
    meta: &ArrayMeta,
    more: *mut BufferHeader,
    added: &ArrayMeta,
) -> *mut BufferHeader {
    // SAFETY: The claims keep every source element alive until the end. The
    // new length covers its elements only after each owns its own claim.
    // KANI: proof_array_append_all
    unsafe {
        let (len, count) = ((*buf).len, (*more).len);
        let needed = len.saturating_add(count);
        let next = alloc_array_buffer(needed.max((*buf).cap), meta.ops);
        copy_slots(buf, meta, 0..len, next, 0);
        copy_slots(more, added, 0..count, next, len);
        (*next).len = needed;
        copies::record(len);
        rt_rc_dec(buf.cast::<ObjHeader>());
        next
    }
}

/// Shares the elements of `more` that are about to be written into `buf`, if
/// `buf` is shared. A shared `more` has only shared elements already.
///
/// # Safety
/// `buf` must be a live buffer that only the caller can reach, and `more` a
/// live array with matching `meta` and `count` elements.
// KANI: proof_array_append_shared
pub(crate) unsafe fn share_children(
    buf: *mut BufferHeader,
    more: *mut BufferHeader,
    meta: &ArrayMeta,
    count: usize,
) {
    // SAFETY: The elements are initialized. What is private in them belongs
    // to the current task, because `more` is private too.
    // KANI: proof_array_append_shared
    unsafe {
        if meta.ops.retain.is_some()
            && (*buf).header.count.load(Relaxed) < 0
            && (*more).header.count.load(Relaxed) > 0
        {
            for i in 0..count {
                share_child(buf, array_elem_ptr(more, meta, i), &meta.ops);
            }
        }
        debug_assert!(
            (0..count).all(|i| admits_child(buf, array_elem_ptr(more, meta, i), &meta.ops)),
            "a shared array takes only shared elements"
        );
    }
}

/// Stores a copy of `*elem` at `len` and makes it the last element.
///
/// # Safety
/// - Only the caller may be able to reach `buf`, an array with matching `meta`,
///   `len` elements and more than `len` slots.
/// - `elem` must point to an initialized element for `ops`.
#[inline]
// KANI: proof_array_push_with_room
unsafe fn append(buf: *mut BufferHeader, meta: &ArrayMeta, len: usize, elem: *const u8) {
    // SAFETY: The slot at `len` is within the capacity and owns nothing yet.
    // KANI: proof_array_push_with_room
    unsafe {
        debug_assert!(admits_child(buf, elem, &meta.ops));
        let slot = array_elem_ptr(buf, meta, len);
        transfer(&meta.ops, elem, slot, 1, Transfer::Copy);
        (*buf).len = len + 1;
    }
}

/// Returns `buf` with a copy of `*elem` before `index`, consuming the
/// caller's claim.
///
/// # Safety
/// - `buf` must be a live `Array` buffer with a claim that belongs to the
///   caller and `index <= (*buf).len`.
/// - `elem` must hold an initialized element, which may be in `buf`.
// KANI: proof_array_push_second
unsafe fn insert_at(
    mut buf: *mut BufferHeader,
    index: usize,
    elem: *const u8,
) -> *mut BufferHeader {
    // SAFETY: Only a buffer without other owners is changed. The temporary
    // slot owns the new element while the buffer moves and its elements are
    // shifted, because `elem` may be one of them.
    // KANI: proof_array_push_second
    unsafe {
        let meta = &read_array_meta(buf);
        let (ops, size) = (&meta.ops, meta.ops.elem_size);
        let (len, cap) = ((*buf).len, (*buf).cap);
        if !can_edit(buf, meta) {
            let next = alloc_array_buffer(shared_cow_push_cap(len, cap), *ops);
            copy_with(buf, meta, index, elem, index, next);
            return next;
        }
        share_child(buf, elem, ops);
        with_aligned_temp(size, ops.elem_align, |new| {
            transfer(ops, elem, new, 1, Transfer::Copy);
            if len == cap {
                buf = enlarge(buf, meta, len + 1);
            }
            let slot = array_elem_ptr(buf, meta, index);
            if size > 0 {
                copy(slot, slot.add(size), (len - index) * size);
            }
            debug_assert!(admits_child(buf, new, ops));
            transfer(ops, new, slot, 1, Transfer::Move);
            (*buf).len = len + 1;
        });
        buf
    }
}

/// The position an insertion uses. One before the start or past the end moves
/// to the nearest end.
#[cfg_attr(kani, kani::ensures(|at: &usize| *at as i128 == (index as i128).clamp(0, len as i128)))]
pub(crate) fn insertion_index(index: isize, len: usize) -> usize {
    usize::try_from(index).map_or(0, |at| at.min(len))
}

/// Returns `buf` with `*elem_ptr` inserted before `index`. See
/// [`insertion_index`] for an index outside the array.
///
/// # Safety
/// The same requirements as [`rt_array_push`].
#[runtime(takes(0))]
#[unsafe(no_mangle)]
// KANI: proof_array_insert_order
pub unsafe extern "C" fn rt_array_insert(
    buf: *mut BufferHeader,
    elem_ptr: *const u8,
    ops: *const ElemOps,
    index: isize,
) -> *mut BufferHeader {
    // SAFETY: The caller satisfies the insertion, and the clamped index is at
    // most the length. In the empty array it is the end.
    // KANI: proof_array_insert_order
    unsafe {
        if buf.is_null() {
            return rt_array_push(buf, elem_ptr, ops);
        }
        insert_at(buf, insertion_index(index, (*buf).len), elem_ptr)
    }
}

/// Pops the last element of `*buf_inout` using Copy-on-Write semantics,
/// writing the owned popped element to `out_elem` and updating `*buf_inout`.
///
/// Returns `true` if an element was popped, or `false` if the array was empty.
///
/// # Safety
/// - `buf_inout` must be a valid non-null pointer holding an owned `Array` handle.
/// - If the array is non-empty, `out_elem` must be valid and writable for
///   `elem_size` bytes aligned to `elem_align`.
// KANI: proof_array_pop_transfer
pub unsafe extern "C" fn rt_array_pop(
    buf_inout: *mut *mut BufferHeader,
    out_elem: *mut u8,
) -> bool {
    if buf_inout.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees `buf_inout` is valid and readable.
    // KANI: proof_array_pop_transfer
    let buf = unsafe { *buf_inout };
    // SAFETY: `buffer_len` safely handles null.
    // KANI: proof_array_pop_transfer
    let len = unsafe { buffer_len(buf) };
    if len == 0 {
        return false;
    }

    let last = len - 1;
    // SAFETY: The array has an element, so `buf` is live. Its last element
    // moves to the caller only if there is no other owner. Otherwise the
    // caller gets a copy, and its slot is updated before the old claim is
    // released.
    // KANI: proof_array_pop_transfer
    unsafe {
        let meta = read_array_meta(buf);
        let slot = array_elem_ptr(buf, &meta, last);
        if can_edit(buf, &meta) {
            transfer(&meta.ops, slot, out_elem, 1, Transfer::Move);
            (*buf).len = last;
        } else {
            transfer(&meta.ops, slot, out_elem, 1, Transfer::Copy);
            *buf_inout = copy_range(buf, &meta, 0..last);
            copies::record(last);
            rt_rc_dec(buf.cast::<ObjHeader>());
        }
    }
    true
}

/// Returns `buf` without the element at `index`, or `buf` itself if there is
/// no such element. The removed value is released after the edit is complete.
///
/// # Safety
/// `buf` must be null or a live owned `Array` handle (1 claim transferred).
#[runtime(takes(0))]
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
    let last = len - 1;
    // SAFETY: The array has an element, so `buf` is live. Only a buffer
    // without other owners is changed. The copy takes the elements that
    // remain before the claim that keeps them alive is released.
    // KANI: proof_array_remove_claims
    unsafe {
        let meta = read_array_meta(buf);
        if can_edit(buf, &meta) {
            remove_in_place(buf, &meta, index);
            return buf;
        }
        let rest = if last == 0 {
            EMPTY_BUFFER_HANDLE
        } else {
            let next = alloc_array_buffer(last, meta.ops);
            copy_slots(buf, &meta, 0..index, next, 0);
            copy_slots(buf, &meta, index + 1..len, next, index);
            (*next).len = last;
            copies::record(last);
            next
        };
        rt_rc_dec(buf.cast::<ObjHeader>());
        rest
    }
}

/// # Safety
/// `buf` must be a live `Array` buffer with matching `meta`,
/// `index < (*buf).len` and no owner but the caller.
// KANI: proof_array_remove_claims
unsafe fn remove_in_place(buf: *mut BufferHeader, meta: &ArrayMeta, index: usize) {
    let (ops, size) = (&meta.ops, meta.ops.elem_size);
    // SAFETY: The removed value moves to separate storage before its slot is
    // overwritten. The length then covers only the elements that remain.
    // KANI: proof_array_remove_claims
    unsafe {
        let last = (*buf).len - 1;
        let slot = array_elem_ptr(buf, meta, index);
        with_aligned_temp(size, ops.elem_align, |removed| {
            transfer(ops, slot, removed, 1, Transfer::Move);
            if size > 0 {
                copy(slot.add(size), slot, (last - index) * size);
            }
            (*buf).len = last;
            release(ops, removed);
        });
    }
}
