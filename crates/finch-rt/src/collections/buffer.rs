//! The allocation behind every array, table and string. Each kind chooses its
//! own layout and growth. Creating, enlarging and freeing the buffer is the
//! same for all of them.
//!
//! An edit first asks `try_demote_unique_cow_buffer` whether its claim is the
//! only one. If so, it changes the buffer in place or enlarges it. Otherwise
//! it copies what it keeps and then releases the claim.

use core::ptr::copy_nonoverlapping;
use std::alloc::{Layout, alloc, dealloc, handle_alloc_error, realloc};

use finch_abi::{BufferHeader, ObjHeader, TypeDesc};

use crate::arc::header::{record_allocation, record_deallocation};

/// Allocates a local buffer with one claim and writes its header.
///
/// # Safety
/// `layout` must have room for the header and at least its alignment. The
/// caller initializes what follows, up to `len` elements.
// KANI: proof_array_layout_and_cow_operations
pub(super) unsafe fn allocate(
    layout: Layout,
    desc: &'static TypeDesc,
    len: usize,
    cap: usize,
) -> *mut BufferHeader {
    // SAFETY: The layout includes the header, so it is not empty.
    // KANI: proof_array_layout_and_cow_operations
    let buf = unsafe { alloc(layout) }.cast::<BufferHeader>();
    if buf.is_null() {
        handle_alloc_error(layout);
    }
    // SAFETY: The new allocation is aligned and has room for the header.
    // KANI: proof_array_layout_and_cow_operations
    unsafe { buf.write(BufferHeader::new_local(desc, len, cap)) };
    record_allocation();
    buf
}

/// The allocator can often extend a buffer of this many bytes in place. It
/// takes longer than a copy to find out for a smaller one.
const WORTH_EXTENDING: usize = 4096;

/// Enlarges a buffer, which may move it. Header, metadata and elements keep
/// their offsets, and the elements their claims.
///
/// # Safety
/// The caller must be the only owner of `buf`, allocated with layout `old`,
/// and not use its old address again. `new` must have the same alignment and
/// be large enough for `cap` elements.
#[cold]
#[inline(never)]
// KANI: proof_string_append_growth
pub(super) unsafe fn enlarge(
    buf: *mut BufferHeader,
    old: Layout,
    new: Layout,
    cap: usize,
) -> *mut BufferHeader {
    let next = if old.size() >= WORTH_EXTENDING {
        // SAFETY: `old` is the layout of this allocation. The new one is
        // larger and has the same alignment.
        // KANI: proof_array_enlarge_large
        unsafe { realloc(buf.cast(), old, new.size()) }
    } else {
        // SAFETY: As above, and the new allocation is separate. Bytes without
        // a value are only copied.
        // KANI: proof_string_append_growth
        unsafe {
            let next = alloc(new);
            if !next.is_null() {
                copy_nonoverlapping(buf.cast::<u8>(), next, old.size());
                dealloc(buf.cast(), old);
            }
            next
        }
    };
    if next.is_null() {
        handle_alloc_error(new);
    }
    let buf = next.cast::<BufferHeader>();
    // SAFETY: The initialized header is at the new address.
    // KANI: proof_string_append_growth
    unsafe { (*buf).cap = cap };
    buf
}

/// Returns the storage of a buffer that owns nothing any more.
///
/// # Safety
/// `buf` must have been allocated with `layout` and must not be used again.
// KANI: proof_array_layout_and_cow_operations
pub(super) unsafe fn free(buf: *mut ObjHeader, layout: Layout) {
    record_deallocation();
    // SAFETY: The caller gives up the allocation with its original layout.
    // KANI: proof_array_layout_and_cow_operations
    unsafe { dealloc(buf.cast(), layout) };
}
