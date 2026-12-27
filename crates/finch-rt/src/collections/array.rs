//! Generic Copy-on-Write `Array` (`guide/src/stdlib/intro.md#value-vs-reference-semantics`, `guide/src/stdlib/intro.md#value-vs-reference-semantics`).
//!
//! Layout:
//! - Empty array is represented by `EMPTY_BUFFER_HANDLE` (`null`).
//! - Non-empty / pre-allocated arrays use a single heap allocation containing:
//!   - `BufferHeader` at offset 0 (40 bytes, 8-byte aligned).
//!   - `ArrayMeta` at offset `BUFFER_HEADER_SIZE` (storing `ElemOps`, element
//!     data offset, total allocation size, and allocation alignment).
//!   - Contiguous element storage starting at `meta.data_offset`, aligned to
//!     `max(8, ops.elem_align)`.
//!
//! CoW invariants:
//! - Reads (`rt_array_len`, `rt_array_get`, `rt_array_slice`) never demote or mutate.
//! - Out-of-bounds `rt_array_get`, `rt_array_set`, and `rt_array_slice` trap (abort).
//! - Mutations (`rt_array_push`, `rt_array_set`, `rt_array_pop`) consume one
//!   owned claim on the input buffer handle and return the resulting owned handle.
//! - On proven exclusive access (`try_edit_unique_cow_buffer`), unique
//!   unpinned buffers lazily demote `Shared(1) -> Local(1)` and reuse storage in
//!   place when capacity permits (leaving elements in their existing RC modes).
//! - An incoming element is copied and retained before the old buffer is given
//!   up, so it may be an entry of the same array
//!   (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::ops::Range;

use finch_abi::{
    BUFFER_HEADER_SIZE, BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, TypeDesc, TypeFlags,
    VisitCallbackFn, buffer_len,
};

use super::buffer;
use super::elem::{Transfer, transfer};
use super::ownership::{BufferDescriptors, CYCLIC_FLAGS};
use crate::arc::header::{rt_rc_dec, rt_rc_inc};

pub use super::array_edit::{rt_array_pop, rt_array_push, rt_array_set};

/// Storage ID shared by private and shareable acyclic CoW arrays.
pub const ARRAY_ACYCLIC_TYPE_ID: u64 = 0x4649_4E43_485F_4152; // "FINCH_AR"

/// Storage ID shared by private and shareable cyclic CoW arrays.
pub const ARRAY_CYCLIC_TYPE_ID: u64 = 0x4649_4E43_485F_4143; // "FINCH_AC"

pub(crate) use finch_abi::collections::ArrayMeta;
use finch_abi::collections::{ARRAY_PREFIX_SIZE, array_data_offset};
pub use finch_abi::collections::{
    ElemOps, ElemReleaseFn, ElemRetainFn, ElemVisitFn, ElementOwnership,
};

/// Convenience [`ElemOps`] for trivially copyable Rust types (e.g. `i64`, `u64`, `bool`).
pub const fn array_elem_ops_copy<T: Copy>() -> ElemOps {
    ElemOps {
        elem_size: core::mem::size_of::<T>(),
        elem_align: core::mem::align_of::<T>(),
        retain: None,
        release: None,
        visit_strong: None,
        ownership: ElementOwnership::SHARED_LEAF,
    }
}

/// # Safety
/// `elem_ptr` must point to a readable `*mut ObjHeader` (null or live ARC handle).
// KANI: proof_array_owned_edges
unsafe extern "C" fn rc_handle_retain(elem_ptr: *const u8) {
    // SAFETY: Caller guarantees `elem_ptr` points to a readable `*mut ObjHeader`.
    // KANI: proof_array_owned_edges
    let handle = unsafe { core::ptr::read(elem_ptr.cast::<*mut ObjHeader>()) };
    if !handle.is_null() {
        // SAFETY: Stored ARC handle is live.
        // KANI: proof_array_owned_edges
        unsafe {
            rt_rc_inc(handle);
        }
    }
}

/// # Safety
/// `elem_ptr` must point to an owned `*mut ObjHeader` (null or live ARC handle).
// KANI: proof_array_visit_and_destroy
unsafe extern "C" fn rc_handle_release(elem_ptr: *mut u8) {
    // SAFETY: Caller guarantees `elem_ptr` points to a readable `*mut ObjHeader`.
    // KANI: proof_array_visit_and_destroy
    let handle = unsafe { core::ptr::read(elem_ptr.cast::<*mut ObjHeader>()) };
    if !handle.is_null() {
        // SAFETY: Owned ARC handle slot is being released once.
        // KANI: proof_array_visit_and_destroy
        unsafe {
            rt_rc_dec(handle);
        }
    }
}

/// # Safety
/// `elem_ptr` must point to a readable `*mut ObjHeader` (null or live ARC handle).
// KANI: proof_array_visit_and_destroy
unsafe extern "C" fn rc_handle_visit(elem_ptr: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: Caller guarantees `elem_ptr` points to a readable `*mut ObjHeader`.
    // KANI: proof_array_visit_and_destroy
    let handle = unsafe { core::ptr::read(elem_ptr.cast::<*mut ObjHeader>()) };
    if !handle.is_null() {
        cb(handle, ctx);
    }
}

/// Convenience [`ElemOps`] for ARC heap object / CoW buffer handles (`*mut ObjHeader`
/// or `*mut BufferHeader`). An untyped handle may be task-local and cyclic.
/// Set `ownership` explicitly when the concrete type is known.
pub const fn array_elem_ops_rc() -> ElemOps {
    ElemOps {
        elem_size: core::mem::size_of::<*mut ObjHeader>(),
        elem_align: core::mem::align_of::<*mut ObjHeader>(),
        retain: Some(rc_handle_retain),
        release: Some(rc_handle_release),
        visit_strong: Some(rc_handle_visit),
        ownership: ElementOwnership::UNKNOWN,
    }
}

/// Native string arrays and string keys have known, shareable leaves.
pub(crate) const fn array_elem_ops_string() -> ElemOps {
    ElemOps {
        ownership: ElementOwnership::SHARED_LEAF,
        ..array_elem_ops_rc()
    }
}

/// The layout of the whole allocation.
fn stored_layout(meta: &ArrayMeta) -> Layout {
    Layout::from_size_align(meta.total_alloc_size, meta.alloc_align).unwrap_or_else(|_| {
        eprintln!("finch runtime trap: corrupted array layout metadata");
        std::process::abort();
    })
}

const ARRAY_META_OFFSET: usize = BUFFER_HEADER_SIZE;

pub(crate) fn compute_array_layout(cap: usize, ops: ElemOps) -> Option<(usize, Layout)> {
    assert!(
        ops.elem_align != 0 && ops.elem_align.is_power_of_two(),
        "array element alignment must be a non-zero power of two"
    );
    let alloc_align = core::mem::align_of::<BufferHeader>().max(ops.elem_align);
    let data_offset = array_data_offset(ops.elem_align);
    let elem_bytes = cap.checked_mul(ops.elem_size)?;
    let total_size = data_offset.checked_add(elem_bytes)?;
    let layout = Layout::from_size_align(total_size, alloc_align).ok()?;
    Some((data_offset, layout))
}

/// # Safety
/// `buf` must point to a valid non-null `Array` buffer allocation.
#[inline]
// KANI: proof_array_layout_and_cow_operations
pub(crate) unsafe fn array_meta_ptr(buf: *mut BufferHeader) -> *mut ArrayMeta {
    // SAFETY: `ArrayMeta` is placed immediately after `BufferHeader` at 8-byte alignment.
    // KANI: proof_array_layout_and_cow_operations
    unsafe { buf.cast::<u8>().add(ARRAY_META_OFFSET).cast::<ArrayMeta>() }
}

/// Read a copy before any mutation of the header or the element slots.
///
/// # Safety
/// The buffer is live, non-null, and has initialized array metadata.
#[inline]
// KANI: proof_array_owned_edges
pub(crate) unsafe fn read_array_meta(buf: *mut BufferHeader) -> ArrayMeta {
    // SAFETY: This is the metadata stored when the array was initialized.
    // KANI: proof_array_owned_edges
    unsafe { *array_meta_ptr(buf) }
}

/// # Safety
/// `buf` must be a valid `Array` buffer with matching `meta` and `index <= (*buf).cap`.
#[inline]
// KANI: proof_array_layout_and_cow_operations
pub(crate) unsafe fn array_elem_ptr(
    buf: *mut BufferHeader,
    meta: &ArrayMeta,
    index: usize,
) -> *mut u8 {
    // SAFETY: `index <= cap`, and `data_offset + index * elem_size` is within allocation.
    // KANI: proof_array_layout_and_cow_operations
    unsafe {
        buf.cast::<u8>()
            .add(meta.data_offset)
            .add(index * meta.ops.elem_size)
    }
}

/// Returns a pointer to the contiguous element storage of a non-null `Array` buffer
/// (or null if `buf` is empty).
///
/// # Safety
/// `buf` must be null or a valid, live Finch `Array` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_array_layout_and_cow_operations
pub unsafe extern "C" fn rt_array_data_ptr(buf: *const BufferHeader) -> *const u8 {
    if buf.is_null() {
        return core::ptr::null();
    }
    // SAFETY: Caller guarantees `buf` is a live `Array` buffer allocation.
    // KANI: proof_array_layout_and_cow_operations
    let meta = unsafe { &*array_meta_ptr(buf.cast_mut()) };
    // SAFETY: `meta.data_offset` lies within the array buffer allocation.
    // KANI: proof_array_layout_and_cow_operations
    unsafe { buf.cast::<u8>().add(meta.data_offset) }
}

/// Borrows the elements of an array as bytes, for as long as the slot with its
/// handle. Any other buffer, and an array whose elements do not have the size
/// `width`, gives no bytes.
///
/// # Safety
/// A non-null slot must hold a live buffer that nobody changes during the
/// borrow. Elements of that size must be initialized and have no padding.
// KANI: proof_unicode_units_adapter
pub(crate) unsafe fn array_bytes(slot: &*const ObjHeader, width: usize) -> &[u8] {
    let buf = (*slot).cast::<BufferHeader>().cast_mut();
    // SAFETY: The caller keeps the buffer live. Only an array has metadata,
    // and its elements are adjacent. Their size fits, since they exist.
    // KANI: proof_unicode_units_adapter
    unsafe {
        let len = buffer_len(buf);
        let is_array = |id| matches!(id, ARRAY_ACYCLIC_TYPE_ID | ARRAY_CYCLIC_TYPE_ID);
        if len == 0 || !is_array((*buf).header.desc().type_id) {
            return &[];
        }
        let meta = read_array_meta(buf);
        if meta.ops.elem_size != width {
            return &[];
        }
        core::slice::from_raw_parts(array_elem_ptr(buf, &meta, 0), len * width)
    }
}

/// Frees only the raw backing allocation of an array buffer without releasing
/// its initialized elements.
///
/// # Safety
/// `buf` must be a valid array buffer whose elements have already been moved or
/// handled by the cycle collector.
// KANI: proof_array_layout_and_cow_operations
pub(crate) unsafe fn array_free_storage_only(buf: *mut ObjHeader) {
    if buf.is_null() {
        return;
    }
    // SAFETY: The array's metadata records the layout of this allocation.
    // KANI: proof_array_layout_and_cow_operations
    unsafe {
        let layout = stored_layout(&read_array_meta(buf.cast()));
        buffer::free(buf, layout);
    }
}

/// Releases every element. The slots own nothing afterwards.
///
/// # Safety
/// `buf` must be a live array with matching `meta` that only the caller can
/// reach, and whose elements still own their claims.
// KANI: proof_array_visit_and_destroy
unsafe fn release_elements(buf: *mut BufferHeader, meta: &ArrayMeta) {
    if let Some(release) = meta.ops.release {
        // SAFETY: The caller owns `len` initialized elements.
        // KANI: proof_array_visit_and_destroy
        unsafe {
            for i in 0..(*buf).len {
                release(array_elem_ptr(buf, meta, i));
            }
        }
    }
}

/// Releases the elements of an array in a dead cycle if the collector cannot
/// see what they own. It has released the elements with strong references.
/// The bytes of a secret array have none, but must be overwritten. Any other
/// object stays as it is. For a compiled type the visitor reaches every claim
/// that the release callback gives up. A weak reference is a field of a class,
/// whose own destructor ends it, and never part of an element.
///
/// # Safety
/// `obj` must be a live object that only the collector can reach.
// KANI: proof_array_release_unvisited
pub(crate) unsafe fn release_unvisited(obj: *mut ObjHeader) {
    let buf = obj.cast::<BufferHeader>();
    // SAFETY: Only an array has metadata. Without a visitor, none of its
    // elements was given to the collector.
    // KANI: proof_array_release_unvisited
    unsafe {
        if !matches!(
            (*obj).desc().type_id,
            ARRAY_ACYCLIC_TYPE_ID | ARRAY_CYCLIC_TYPE_ID
        ) {
            return;
        }
        let meta = read_array_meta(buf);
        if meta.ops.visit_strong.is_none() {
            release_elements(buf, &meta);
        }
    }
}

extern "C" fn array_destroy_and_dealloc(payload: *mut u8) {
    if payload.is_null() {
        return;
    }
    let bh = payload.cast::<BufferHeader>();
    // SAFETY: `payload_offset == 0`, so `bh` is the valid `BufferHeader` base.
    // Free the raw storage after all initialized elements are released.
    // KANI: proof_array_visit_and_destroy
    unsafe {
        release_elements(bh, &read_array_meta(bh));
        array_free_storage_only(payload.cast::<ObjHeader>());
    }
}

extern "C" fn array_visit_strong(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    if payload.is_null() {
        return;
    }
    // SAFETY: `payload_offset == 0`, so this is a valid live `Array` buffer.
    // KANI: proof_array_visit_and_destroy
    unsafe { visit_range(payload.cast(), 0..usize::MAX, cb, ctx) };
}

/// Visits the elements in `range` and returns the length.
///
/// # Safety
/// `bh` is a live array that nobody changes during the call.
// KANI: proof_array_visit_and_destroy
pub(crate) unsafe fn visit_range(
    bh: *mut BufferHeader,
    range: core::ops::Range<usize>,
    cb: VisitCallbackFn,
    ctx: *mut u8,
) -> usize {
    // SAFETY: The caller lends a live array.
    // KANI: proof_array_visit_and_destroy
    let (len, meta) = unsafe { ((*bh).len, read_array_meta(bh)) };
    let Some(visit) = meta.ops.visit_strong else {
        return 0;
    };
    for i in range.start..range.end.min(len) {
        // SAFETY: `0..len` are initialized elements inside `bh`.
        // KANI: proof_array_visit_and_destroy
        let elem = unsafe { array_elem_ptr(bh, &meta, i) };
        // SAFETY: Element `i` is initialized and live.
        // KANI: proof_array_visit_and_destroy
        unsafe {
            visit(elem, cb, ctx);
        }
    }
    len
}

/// Static descriptor for acyclic CoW `Array` buffers (`SHAREABLE | VARIABLE_SIZE`).
pub static ARRAY_ACYCLIC_DESC: TypeDesc = TypeDesc {
    type_id: ARRAY_ACYCLIC_TYPE_ID,
    size: ARRAY_PREFIX_SIZE,
    align: core::mem::align_of::<BufferHeader>(),
    payload_offset: 0,
    flags: TypeFlags::SHAREABLE.union(TypeFlags::VARIABLE_SIZE),
    drop_hook: None,
    destroy_fields: Some(array_destroy_and_dealloc),
    visit_strong: Some(array_visit_strong),
    promote_children: None,
};

/// Static descriptor for cyclic CoW `Array` buffers (`CAN_CYCLE | REACHES_CYCLE | VARIABLE_SIZE`).
pub static ARRAY_CYCLIC_DESC: TypeDesc = TypeDesc {
    type_id: ARRAY_CYCLIC_TYPE_ID,
    flags: CYCLIC_FLAGS,
    ..ARRAY_ACYCLIC_DESC
};

static DESCRIPTORS: BufferDescriptors =
    BufferDescriptors::new(&ARRAY_ACYCLIC_DESC, &ARRAY_CYCLIC_DESC);

/// Runs `f` with a properly aligned temporary byte slot of `(size, align)`
/// (stack-backed for small elements, heap-backed for large/over-aligned ones).
///
/// # Safety
/// `align` must be a non-zero power of two, and `size` must not overflow `Layout`.
// KANI: proof_array_temporary_storage
pub(crate) unsafe fn with_aligned_temp<R>(
    size: usize,
    align: usize,
    f: impl FnOnce(*mut u8) -> R,
) -> R {
    if size == 0 {
        return f(core::ptr::without_provenance_mut(align.max(1)));
    }
    if size <= 128 && align <= 16 {
        #[repr(C, align(16))]
        struct StackBuf([core::mem::MaybeUninit<u8>; 128]);
        let mut buf = StackBuf([core::mem::MaybeUninit::uninit(); 128]);
        f(buf.0.as_mut_ptr().cast::<u8>())
    } else {
        let Ok(layout) = Layout::from_size_align(size, align) else {
            eprintln!("finch runtime trap: invalid temp slot layout");
            std::process::abort();
        };
        // SAFETY: `size > 0` and `align` is a valid power of two.
        // KANI: proof_array_temporary_storage
        let raw = unsafe { alloc(layout) };
        if raw.is_null() {
            handle_alloc_error(layout);
        }
        struct HeapTempGuard {
            ptr: *mut u8,
            layout: Layout,
        }
        impl Drop for HeapTempGuard {
            fn drop(&mut self) {
                // SAFETY: `ptr` was allocated with `self.layout`.
                // KANI: proof_array_temporary_storage
                unsafe {
                    dealloc(self.ptr, self.layout);
                }
            }
        }
        let _guard = HeapTempGuard { ptr: raw, layout };
        f(raw)
    }
}

/// The offset of the elements and the layout for a new or larger array. Traps
/// if it cannot exist.
fn allocation_layout(cap: usize, ops: ElemOps) -> (usize, Layout) {
    compute_array_layout(cap, ops).unwrap_or_else(|| {
        eprintln!("finch runtime trap: array allocation size overflow");
        std::process::abort();
    })
}

/// Allocate a local array buffer.
pub(crate) fn alloc_array_buffer(cap: usize, ops: ElemOps) -> *mut BufferHeader {
    if cap == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    let (data_offset, layout) = allocation_layout(cap, ops);
    // SAFETY: The layout has room for the header, the metadata and `cap`
    // elements. None of them is initialized yet, so the length is zero.
    // KANI: proof_array_layout_and_cow_operations
    unsafe {
        let buf = buffer::allocate(layout, DESCRIPTORS.select(ops.ownership), 0, cap);
        array_meta_ptr(buf).write(ArrayMeta {
            ops,
            data_offset,
            total_alloc_size: layout.size(),
            alloc_align: layout.align(),
        });
        buf
    }
}

/// Gives an array room for at least `needed` elements. Its elements and their
/// claims stay as they are.
///
/// # Safety
/// The caller must be the only owner of `buf`, a live array with matching
/// `meta` and fewer than `needed` slots. Its old address is not used again.
// KANI: proof_array_enlarge
pub(crate) unsafe fn enlarge(
    buf: *mut BufferHeader,
    meta: &ArrayMeta,
    needed: usize,
) -> *mut BufferHeader {
    // SAFETY: The same operations give the same offset and alignment, and
    // the metadata records the current layout.
    // KANI: proof_array_enlarge
    unsafe {
        let cap = next_growth_cap((*buf).cap, needed);
        let (_, layout) = allocation_layout(cap, meta.ops);
        let buf = buffer::enlarge(buf, stored_layout(meta), layout, cap);
        (*array_meta_ptr(buf)).total_alloc_size = layout.size();
        buf
    }
}

/// Adds `count` elements at the end of an array that only the caller can
/// reach. The empty handle becomes a new array.
///
/// # Safety
/// - `buf` must be null or a live array for `ops` without another owner. Its
///   old address is not used again.
/// - `from` must hold `count` initialized elements outside `buf`. After a
///   move they own nothing.
// KANI: proof_array_builder_publication
pub(crate) unsafe fn extend(
    mut buf: *mut BufferHeader,
    ops: &ElemOps,
    from: *const u8,
    count: usize,
    how: Transfer,
) -> *mut BufferHeader {
    if count == 0 {
        return buf;
    }
    // SAFETY: The buffer has room for the new elements before they are
    // written.
    // KANI: proof_array_builder_publication
    unsafe {
        let needed = buffer_len(buf).saturating_add(count);
        if buf.is_null() {
            buf = alloc_array_buffer(next_growth_cap(0, needed), *ops);
        } else if needed > (*buf).cap {
            buf = enlarge(buf, &read_array_meta(buf), needed);
        }
        fill(buf, ops, from, count, how);
    }
    buf
}

/// Adds `count` elements at the end of an array that has room for them.
///
/// # Safety
/// As for [`extend`], with a live `buf`.
// KANI: proof_array_builder_publication
pub(crate) unsafe fn fill(
    buf: *mut BufferHeader,
    ops: &ElemOps,
    from: *const u8,
    count: usize,
    how: Transfer,
) {
    // SAFETY: The free slots follow the last element. The length covers the
    // new ones only after they are written.
    // KANI: proof_array_builder_publication
    unsafe {
        let len = (*buf).len;
        let slot = array_elem_ptr(buf, &read_array_meta(buf), len);
        transfer(ops, from, slot, count, how);
        (*buf).len = len + count;
    }
}

/// Copies plain values, which must not contain a Finch reference, into a new
/// array of exactly that capacity.
pub(crate) fn array_from_slice<T: Copy>(values: &[T]) -> *mut BufferHeader {
    let ops = array_elem_ops_copy::<T>();
    let buf = alloc_array_buffer(values.len(), ops);
    if !values.is_empty() {
        let from = values.as_ptr().cast();
        // SAFETY: The new array has this element type and room for every value.
        // KANI: proof_unicode_units_adapter
        unsafe { fill(buf, &ops, from, values.len(), Transfer::Copy) };
    }
    buf
}

fn u8_parts_len(parts: &[&[u8]; 3]) -> Option<usize> {
    let total = parts[0]
        .len()
        .checked_add(parts[1].len())?
        .checked_add(parts[2].len())?;
    (total != 0).then_some(total)
}

/// Copy up to three slices into a new Finch byte array (`Array<UInt8>`) without
/// an intermediate vector. An append needs two slices. A replacement within a
/// value also keeps a suffix.
pub(crate) fn alloc_u8_array_parts(parts: [&[u8]; 3]) -> *mut ObjHeader {
    let Some(total) = u8_parts_len(&parts) else {
        return EMPTY_BUFFER_HANDLE.cast();
    };
    let ops = array_elem_ops_copy::<u8>();
    let bytes = alloc_array_buffer(total, ops);
    for part in parts.iter().filter(|part| !part.is_empty()) {
        // SAFETY: The new byte array has no other owner and room for each
        // part, which is initialized and lies outside it.
        // KANI: proof_batteries_wire_read_and_alloc_u8_array
        unsafe { fill(bytes, &ops, part.as_ptr(), part.len(), Transfer::Copy) };
    }
    bytes.cast()
}

/// Copy an arbitrary slice of byte slices into one new Finch byte array
/// (`Array<UInt8>`) without an intermediate vector.
pub(crate) fn alloc_u8_array_slices(parts: &[&[u8]]) -> *mut ObjHeader {
    let mut total = 0usize;
    for part in parts {
        let Some(next) = total.checked_add(part.len()) else {
            return EMPTY_BUFFER_HANDLE.cast();
        };
        total = next;
    }
    if total == 0 {
        return EMPTY_BUFFER_HANDLE.cast();
    }
    let ops = array_elem_ops_copy::<u8>();
    let bytes = alloc_array_buffer(total, ops);
    for part in parts.iter().filter(|part| !part.is_empty()) {
        // SAFETY: The new byte array has no other owner and room for each
        // part, which is initialized and lies outside it.
        // KANI: proof_batteries_wire_read_and_alloc_u8_array
        unsafe { fill(bytes, &ops, part.as_ptr(), part.len(), Transfer::Copy) };
    }
    bytes.cast()
}

/// Allocate a Finch byte array (`Array<UInt8>`) of `cap` bytes, zero-initialize
/// its payload, and let `fill_fn` write into it directly. The returned `usize`
/// becomes the array's length (clamped to `cap`; `0` frees and returns empty).
/// On `Err`, releases the buffer cleanly without leaking.
pub(crate) fn try_alloc_u8_array_truncating<E>(
    cap: usize,
    fill_fn: impl FnOnce(&mut [u8]) -> Result<usize, E>,
) -> Result<*mut ObjHeader, E> {
    if cap == 0 {
        let _ = fill_fn(&mut [])?;
        return Ok(EMPTY_BUFFER_HANDLE.cast());
    }
    let ops = array_elem_ops_copy::<u8>();
    let buf = alloc_array_buffer(cap, ops);
    // SAFETY: `buf` is a freshly allocated, uniquely owned byte array with
    // `cap` writable bytes starting at `data`. Zero-initializing before
    // constructing `&mut [u8]` prevents exposing uninitialized memory.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let written = unsafe {
        let data = array_elem_ptr(buf, &read_array_meta(buf), 0);
        core::ptr::write_bytes(data, 0, cap);
        let slice = core::slice::from_raw_parts_mut(data, cap);
        fill_fn(slice)
    };
    match written {
        Ok(0) => {
            // SAFETY: Nothing else has seen `buf`, and its bytes own nothing.
            // KANI: proof_batteries_wire_read_and_alloc_u8_array
            unsafe { array_free_storage_only(buf.cast()) };
            Ok(EMPTY_BUFFER_HANDLE.cast())
        }
        Ok(len) => {
            // SAFETY: `buf` is uniquely owned and `len.min(cap) <= (*buf).cap`.
            // KANI: proof_batteries_wire_read_and_alloc_u8_array
            unsafe { (*buf).len = len.min(cap) };
            Ok(buf.cast())
        }
        Err(err) => {
            // SAFETY: Nothing else has seen `buf`, and its bytes own nothing.
            // KANI: proof_batteries_wire_read_and_alloc_u8_array
            unsafe { array_free_storage_only(buf.cast()) };
            Err(err)
        }
    }
}

/// Allocate a Finch byte array (`Array<UInt8>`) of exact length `len`,
/// zero-initialize its payload, and let `fill_fn` write directly into it.
pub(crate) fn try_alloc_u8_array_with<E>(
    len: usize,
    fill_fn: impl FnOnce(&mut [u8]) -> Result<(), E>,
) -> Result<*mut ObjHeader, E> {
    try_alloc_u8_array_truncating(len, |buf| fill_fn(buf).map(|()| len))
}

/// Growable, uniquely owned Finch byte array (`Array<UInt8>`) writer that
/// streams output straight into its final `BufferHeader` without a trailing copy.
pub(crate) struct U8ArrayBuilder {
    buf: *mut BufferHeader,
}

// SAFETY: `U8ArrayBuilder` holds sole, unaliased ownership of an acyclic
// `Array<UInt8>` buffer containing plain initialized bytes (no Finch edges).
// Moving the builder transfers that exclusive ownership across threads.
// KANI: proof_batteries_wire_read_and_alloc_u8_array
unsafe impl Send for U8ArrayBuilder {}

impl U8ArrayBuilder {
    pub(crate) fn with_capacity(cap: usize) -> Self {
        let buf = if cap == 0 {
            EMPTY_BUFFER_HANDLE
        } else {
            alloc_array_buffer(cap, array_elem_ops_copy::<u8>())
        };
        Self { buf }
    }

    pub(crate) fn len(&self) -> usize {
        // SAFETY: `self.buf` is null or uniquely owned by this builder.
        // KANI: proof_batteries_wire_read_and_alloc_u8_array
        unsafe { buffer_len(self.buf) }
    }

    pub(crate) fn extend_from_slice(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let ops = array_elem_ops_copy::<u8>();
        // SAFETY: `self.buf` is null or uniquely owned; `bytes` lies outside it.
        // KANI: proof_batteries_wire_read_and_alloc_u8_array
        unsafe {
            self.buf = extend(self.buf, &ops, bytes.as_ptr(), bytes.len(), Transfer::Copy);
        }
    }

    pub(crate) fn finish(mut self) -> *mut ObjHeader {
        let out = self.buf;
        self.buf = EMPTY_BUFFER_HANDLE;
        out.cast()
    }
}

impl std::io::Write for U8ArrayBuilder {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for U8ArrayBuilder {
    fn drop(&mut self) {
        if !self.buf.is_null() {
            // SAFETY: Only this builder has seen `self.buf`, which it has not
            // handed out, and the bytes own nothing.
            // KANI: proof_batteries_wire_read_and_alloc_u8_array
            unsafe { array_free_storage_only(self.buf.cast()) };
        }
    }
}

pub(crate) fn alloc_u8_array_from_parts(prefix: &[u8], payload: &[u8]) -> *mut ObjHeader {
    alloc_u8_array_parts([prefix, payload, &[]])
}

/// Allocate a Finch byte array (`Array<UInt8>`) by copying a single slice.
pub(crate) fn alloc_u8_array(bytes: &[u8]) -> *mut ObjHeader {
    alloc_u8_array_from_parts(&[], bytes)
}

/// Allocates a new `Local(1)` cyclic-capable array buffer (`Array<Node>`) with
/// capacity `cap`.
pub fn array_new_cyclic(cap: usize, mut ops: ElemOps) -> *mut BufferHeader {
    ops.ownership.reaches_cycle = true;
    alloc_array_buffer(cap, ops)
}

#[inline]
pub(crate) fn next_growth_cap(current_cap: usize, required: usize) -> usize {
    let doubled = current_cap.saturating_mul(2).max(4);
    doubled.max(required)
}

/// The capacity of the buffer that replaces one in `rt_array_push`. A copy of
/// a buffer with spare room keeps its capacity. Doubling it each time would
/// let repeated pushes to a shared array grow without bound.
#[inline]
pub(crate) fn shared_cow_push_cap(len: usize, cap: usize) -> usize {
    if len < cap {
        cap
    } else {
        next_growth_cap(cap, len.saturating_add(1))
    }
}

// ---------------------------------------------------------------------------
// C ABI Exports (`finch_abi::symbols::RT_ARRAY_*`)
// ---------------------------------------------------------------------------

/// Allocates a new empty CoW `Array` buffer with initial capacity `cap`.
///
/// Returns `EMPTY_BUFFER_HANDLE` (`null`) when `cap == 0`.
///
/// # Safety
/// `ops` must be a valid non-null pointer to an [`ElemOps`] table.
#[unsafe(no_mangle)]
// KANI: proof_array_owned_edges
pub unsafe extern "C" fn rt_array_new(cap: usize, ops: *const ElemOps) -> *mut BufferHeader {
    if cap == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    if ops.is_null() {
        eprintln!("finch runtime trap: rt_array_new called with null ElemOps");
        std::process::abort();
    }
    // SAFETY: Caller guarantees `ops` is non-null and valid.
    // KANI: proof_array_owned_edges
    let ops_val = unsafe { *ops };
    alloc_array_buffer(cap, ops_val)
}

/// Returns the number of elements in `buf` in O(1) time (`0` for null).
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Array` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_array_layout_and_cow_operations
pub unsafe extern "C" fn rt_array_len(buf: *const BufferHeader) -> usize {
    // SAFETY: `buffer_len` safely handles null and reads `(*buf).len`.
    // KANI: proof_array_layout_and_cow_operations
    unsafe { buffer_len(buf) }
}

/// Whether two arrays of integers hold the same numbers. Integers are equal if their
/// bytes are, so this needs no loop over the elements.
///
/// # Safety
/// Both must be null or live arrays with the same element type, which is an integer.
/// Nobody may change them during the call.
#[unsafe(no_mangle)]
// KANI: proof_unicode_units_adapter
pub unsafe extern "C" fn rt_array_same_bytes(
    lhs: *const BufferHeader,
    rhs: *const BufferHeader,
) -> bool {
    // SAFETY: The caller keeps both arrays live and unchanged.
    // KANI: proof_unicode_units_adapter
    unsafe {
        let count = buffer_len(lhs);
        if count != buffer_len(rhs) {
            return false;
        }
        if count == 0 || core::ptr::eq(lhs, rhs) {
            return true;
        }
        let width = read_array_meta(lhs.cast_mut()).ops.elem_size;
        let (a, b) = (lhs.cast::<ObjHeader>(), rhs.cast::<ObjHeader>());
        array_bytes(&a, width) == array_bytes(&b, width)
    }
}

/// Copies the element at `index` for the caller. Proofs with known [`ElemOps`]
/// call it directly, so the solver need not guess the callbacks.
///
/// # Safety
/// - `buf` must be a live non-null `Array` buffer matching `meta`.
/// - `index < (*buf).len` and `out_elem` must be writable for `meta.ops.elem_size` bytes.
// KANI: proof_array_layout_and_cow_operations
pub(crate) unsafe fn array_get_with_meta(
    buf: *const BufferHeader,
    meta: &ArrayMeta,
    index: usize,
    out_elem: *mut u8,
) {
    // SAFETY: The slot is initialized and `out_elem` is separate storage.
    // KANI: proof_array_layout_and_cow_operations
    unsafe {
        let slot = array_elem_ptr(buf.cast_mut(), meta, index);
        transfer(&meta.ops, slot, out_elem, 1, Transfer::Copy);
    }
}

/// Reads the element at `index` into `out_elem`, retaining it if `ElemOps::retain`
/// is set. Traps (aborts) if `index >= len`.
///
/// Never demotes or mutates `buf`.
///
/// # Safety
/// - `buf` must be null or a valid, live CoW `Array` `BufferHeader`.
/// - `out_elem` must be a valid writable buffer of at least `elem_size` bytes
///   aligned to `elem_align`.
#[runtime(names_caller)]
#[unsafe(no_mangle)]
// KANI: proof_array_owned_edges
pub unsafe extern "C" fn rt_array_get(buf: *const BufferHeader, index: usize, out_elem: *mut u8) {
    // SAFETY: `buffer_len` safely handles null.
    // KANI: proof_array_owned_edges
    let len = unsafe { buffer_len(buf) };
    if index >= len {
        crate::trap::at_caller(format_args!(
            "array index {index} out of bounds for length {len}"
        ));
    }
    // SAFETY: `index < len` implies `buf` is non-null and live.
    // KANI: proof_array_owned_edges
    let meta = unsafe { read_array_meta(buf.cast_mut()) };
    // SAFETY: `buf` matches `meta`, `index < len`, and `out_elem` is writable.
    // KANI: proof_array_owned_edges
    unsafe {
        array_get_with_meta(buf, &meta, index, out_elem);
    }
}

/// Copies a range of elements into another array, starting at `at`.
///
/// # Safety
/// - `buf` must be a live `Array` buffer with matching `meta` that holds the
///   range. The caller keeps its claim.
/// - `to` must be another array for the same elements with uninitialized room
///   for all of them.
// KANI: proof_array_slice_claims
pub(super) unsafe fn copy_slots(
    buf: *mut BufferHeader,
    meta: &ArrayMeta,
    range: Range<usize>,
    to: *mut BufferHeader,
    at: usize,
) {
    // SAFETY: Every source slot is initialized. Both arrays have the same
    // operations, so their elements start at the same offset.
    // KANI: proof_array_slice_claims
    unsafe {
        transfer(
            &meta.ops,
            array_elem_ptr(buf, meta, range.start),
            array_elem_ptr(to, meta, at),
            range.len(),
            Transfer::Copy,
        );
    }
}

/// Copies a range of elements into a new array of exactly that capacity. An
/// empty range gives the empty handle.
///
/// # Safety
/// `buf` must be a live `Array` buffer with matching `meta` that holds the
/// range.
// KANI: proof_array_slice_claims
pub(super) unsafe fn copy_range(
    buf: *mut BufferHeader,
    meta: &ArrayMeta,
    range: Range<usize>,
) -> *mut BufferHeader {
    if range.is_empty() {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: The new array has a slot for each element. Its length covers
    // them only after each owns its claim.
    // KANI: proof_array_slice_claims
    unsafe {
        let count = range.len();
        let next = alloc_array_buffer(count, meta.ops);
        copy_slots(buf, meta, range, next, 0);
        (*next).len = count;
        next
    }
}

/// Returns an owned CoW `Array` containing the half-open slice `start..<end`
/// of borrowed array `buf`, which is `buf` itself if that is all of it. Traps
/// (aborts) if `start > end || end > len`.
///
/// Never demotes or consumes `buf`.
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Array` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_array_slice_claims
pub unsafe extern "C" fn rt_array_slice(
    buf: *const BufferHeader,
    start: usize,
    end: usize,
) -> *mut BufferHeader {
    // SAFETY: `buffer_len` safely handles null.
    // KANI: proof_array_slice_claims
    let len = unsafe { buffer_len(buf) };
    if start > end || end > len {
        crate::trap::at_caller(format_args!(
            "array slice {start}..<{end} out of bounds for length {len}"
        ));
    }
    if start == end {
        return EMPTY_BUFFER_HANDLE;
    }
    let buf = buf.cast_mut();
    // SAFETY: The range is not empty, so `buf` is live and holds it. An edit
    // of the whole array through either claim makes a copy first.
    // KANI: proof_array_slice_claims
    unsafe {
        if end - start == len {
            rt_rc_inc(buf.cast());
            return buf;
        }
        copy_range(buf, &read_array_meta(buf), start..end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::header::rt_rc_inc;

    #[test]
    fn repeated_aliased_cow_push_does_not_exponentially_grow_capacity() {
        let ops = array_elem_ops_copy::<i64>();
        let mut field = EMPTY_BUFFER_HANDLE;

        // Simulate `self.items = self.items.appending(i)` 64 times:
        // retain `field` (rc = 2) before `rt_array_push`, then release old `field` after overwrite.
        for i in 0..64i64 {
            // SAFETY: `field` is null or a live `Array<i64>` buffer.
            unsafe {
                if !field.is_null() {
                    rt_rc_inc(field.cast::<ObjHeader>());
                }
                let next = rt_array_push(field, (&i as *const i64).cast::<u8>(), &ops);
                if !field.is_null() {
                    rt_rc_dec(field.cast::<ObjHeader>());
                }
                field = next;
                assert_eq!(rt_array_len(field), (i + 1) as usize);
                // Capacity must stay proportional to len (never 2^i!).
                let cap = (*field).cap;
                assert!(
                    cap <= 128,
                    "unexpected exponential capacity growth at step {i}: cap={cap}"
                );
            }
        }

        // SAFETY: `field` has 64 initialized `i64` elements.
        unsafe {
            assert_eq!(rt_array_len(field), 64);
            assert_eq!((*field).cap, 64);
            for i in 0..64usize {
                let mut val = -1i64;
                rt_array_get(field, i, (&mut val as *mut i64).cast::<u8>());
                assert_eq!(val, i as i64);
            }
            rt_rc_dec(field.cast::<ObjHeader>());
        }
    }
}
