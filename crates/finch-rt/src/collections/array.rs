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
//! - On proven exclusive access (`try_demote_unique_cow_buffer`), unique
//!   unpinned buffers lazily demote `Shared(1) -> Local(1)` and reuse storage in
//!   place when capacity permits (leaving elements in their existing RC modes).
//! - An incoming element is copied and retained before the old buffer is given
//!   up, so it may be an entry of the same array
//!   (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};

use finch_abi::{
    BUFFER_HEADER_SIZE, BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, TypeDesc, TypeFlags,
    VisitCallbackFn, aligned_payload_offset, buffer_len,
};

use super::elem::{self, Transfer, transfer};
use super::ownership::{BufferDescriptors, CYCLIC_FLAGS};
use crate::arc::header::{
    record_allocation, record_deallocation, rt_rc_dec, rt_rc_inc, try_demote_unique_cow_buffer,
};

/// Storage ID shared by private and shareable acyclic CoW arrays.
pub const ARRAY_ACYCLIC_TYPE_ID: u64 = 0x4649_4E43_485F_4152; // "FINCH_AR"

/// Storage ID shared by private and shareable cyclic CoW arrays.
pub const ARRAY_CYCLIC_TYPE_ID: u64 = 0x4649_4E43_485F_4143; // "FINCH_AC"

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

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct ArrayMeta {
    pub(crate) ops: ElemOps,
    pub(crate) data_offset: usize,
    pub(crate) total_alloc_size: usize,
    pub(crate) alloc_align: usize,
}

const ARRAY_META_OFFSET: usize = BUFFER_HEADER_SIZE;
const ARRAY_PREFIX_SIZE: usize = ARRAY_META_OFFSET + core::mem::size_of::<ArrayMeta>();

pub(crate) fn compute_array_layout(cap: usize, ops: ElemOps) -> Option<(usize, Layout)> {
    assert!(
        ops.elem_align != 0 && ops.elem_align.is_power_of_two(),
        "array element alignment must be a non-zero power of two"
    );
    let alloc_align = core::mem::align_of::<BufferHeader>().max(ops.elem_align);
    let data_offset = aligned_payload_offset(ARRAY_PREFIX_SIZE, ops.elem_align);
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

/// Frees only the raw backing allocation of an array buffer without releasing
/// its initialized elements (used after moving elements on resize and during
/// cycle-collector white sweep).
///
/// # Safety
/// `buf` must be a valid array buffer whose elements have already been moved or
/// handled by the cycle collector.
// KANI: proof_array_layout_and_cow_operations
pub(crate) unsafe fn array_free_storage_only(buf: *mut ObjHeader) {
    if buf.is_null() {
        return;
    }
    let bh = buf.cast::<BufferHeader>();
    // SAFETY: `bh` points to a valid `Array` buffer with initialized `ArrayMeta`.
    // KANI: proof_array_layout_and_cow_operations
    let meta = unsafe { read_array_meta(bh) };
    let Ok(layout) = Layout::from_size_align(meta.total_alloc_size, meta.alloc_align) else {
        eprintln!("finch runtime trap: corrupted array layout metadata");
        std::process::abort();
    };
    record_deallocation();
    // SAFETY: `bh` was allocated with `layout` via the global allocator.
    // KANI: proof_array_layout_and_cow_operations
    unsafe {
        dealloc(buf.cast::<u8>(), layout);
    }
}

extern "C" fn array_destroy_and_dealloc(payload: *mut u8) {
    if payload.is_null() {
        return;
    }
    let bh = payload.cast::<BufferHeader>();
    // SAFETY: `payload_offset == 0`, so `bh` is the valid `BufferHeader` base.
    // KANI: proof_array_visit_and_destroy
    let (len, meta) = unsafe { ((*bh).len, read_array_meta(bh)) };
    if let Some(release) = meta.ops.release {
        for i in 0..len {
            // SAFETY: `0..len` are initialized elements inside `bh`.
            // KANI: proof_array_visit_and_destroy
            let elem = unsafe { array_elem_ptr(bh, &meta, i) };
            // SAFETY: Element `i` is initialized and owned by `bh`.
            // KANI: proof_array_visit_and_destroy
            unsafe {
                release(elem);
            }
        }
    }
    // SAFETY: All initialized elements have been released; free raw storage.
    // KANI: proof_array_visit_and_destroy
    unsafe {
        array_free_storage_only(payload.cast::<ObjHeader>());
    }
}

extern "C" fn array_visit_strong(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    if payload.is_null() {
        return;
    }
    let bh = payload.cast::<BufferHeader>();
    // SAFETY: `payload_offset == 0`, so `bh` is a valid live `Array` buffer.
    // KANI: proof_array_visit_and_destroy
    let (len, meta) = unsafe { ((*bh).len, read_array_meta(bh)) };
    if let Some(visit) = meta.ops.visit_strong {
        for i in 0..len {
            // SAFETY: `0..len` are initialized elements inside `bh`.
            // KANI: proof_array_visit_and_destroy
            let elem = unsafe { array_elem_ptr(bh, &meta, i) };
            // SAFETY: Element `i` is initialized and live.
            // KANI: proof_array_visit_and_destroy
            unsafe {
                visit(elem, cb, ctx);
            }
        }
    }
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

/// Allocate a local array buffer.
pub(crate) fn alloc_array_buffer(cap: usize, ops: ElemOps) -> *mut BufferHeader {
    if cap == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    let Some((data_offset, layout)) = compute_array_layout(cap, ops) else {
        eprintln!("finch runtime trap: array allocation size overflow");
        std::process::abort();
    };
    // SAFETY: `layout.size() >= ARRAY_PREFIX_SIZE > 0`.
    // KANI: proof_array_layout_and_cow_operations
    let raw = unsafe { alloc(layout) };
    if raw.is_null() {
        handle_alloc_error(layout);
    }
    let bh = raw.cast::<BufferHeader>();
    // SAFETY: `bh` is aligned to `layout.align() >= 8` and has room for header + meta.
    // KANI: proof_array_layout_and_cow_operations
    unsafe {
        bh.write(BufferHeader::new_local(
            DESCRIPTORS.select(ops.ownership),
            0,
            cap,
        ));
        array_meta_ptr(bh).write(ArrayMeta {
            ops,
            data_offset,
            total_alloc_size: layout.size(),
            alloc_align: layout.align(),
        });
    }
    record_allocation();
    bh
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
    // SAFETY: `index < len` implies `buf` is non-null and live.
    // KANI: proof_array_set_snapshot
    let meta = unsafe { read_array_meta(buf) };
    let ops = &meta.ops;
    // SAFETY: Only a buffer without other owners is changed. The snapshot
    // copies every element before the claim that keeps them alive is
    // released, so `elem_ptr` may point into the old buffer.
    // KANI: proof_array_set_snapshot
    unsafe {
        if try_demote_unique_cow_buffer(buf) {
            elem::replace(ops, array_elem_ptr(buf, &meta, index), elem_ptr);
            return buf;
        }
        let next = alloc_array_buffer(len, *ops);
        let next_meta = read_array_meta(next);
        let slot = array_elem_ptr(next, &next_meta, index);
        transfer(ops, elem_ptr, slot, 1, Transfer::Copy);
        copy_around(buf, &meta, index, next, index + 1);
        (*next).len = len;
        rt_rc_dec(buf.cast::<ObjHeader>());
        next
    }
}

/// Copies the elements before `index` to the start of `to`, and those after it
/// to `rest_at` and up.
///
/// # Safety
/// - `buf` must be a live `Array` buffer with matching `meta` and
///   `index < (*buf).len`. The caller keeps its claim.
/// - `to` must be a new buffer for the same elements with room for both parts.
// KANI: proof_array_set_snapshot
pub(crate) unsafe fn copy_around(
    buf: *mut BufferHeader,
    meta: &ArrayMeta,
    index: usize,
    to: *mut BufferHeader,
    rest_at: usize,
) {
    let after = index + 1;
    // SAFETY: Every source slot is initialized, and the caller provides
    // the destination slots in a separate allocation.
    // KANI: proof_array_set_snapshot
    unsafe {
        let to_meta = read_array_meta(to);
        for (from, at, count) in [(0, 0, index), (after, rest_at, (*buf).len - after)] {
            transfer(
                &meta.ops,
                array_elem_ptr(buf, meta, from),
                array_elem_ptr(to, &to_meta, at),
                count,
                Transfer::Copy,
            );
        }
    }
}

/// Appends `*elem_ptr` to `buf` using Copy-on-Write semantics, consuming one
/// owned claim on `buf` and returning the resulting owned handle.
///
/// - When `buf` is unique and unpinned (lazily demoting `Shared(1) -> Local(1)`):
///   - Reuses `buf` in place if `len < cap`.
///   - Otherwise grows into a new buffer by moving elements without extra retains,
///     while preserving any aliased incoming element (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).
/// - When `buf` is shared or pinned (`foreign_borrows > 0`):
///   - Allocates a fresh `Local(1)` snapshot, retains copied elements, appends
///     the new element, and releases the caller's claim on `buf`.
///
/// # Safety
/// - `buf` must be null or a live owned `Array` handle (1 claim transferred).
/// - `elem_ptr` must point to a valid readable element of the array's type.
/// - `ops` must be a valid non-null pointer to [`ElemOps`] matching `buf`.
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
    // SAFETY: Only a buffer without other owners is changed. A full or shared
    // one is replaced. The new element is copied before the old buffer is
    // given up, so `elem_ptr` may point into it.
    // KANI: proof_array_push_second
    unsafe {
        if buf.is_null() {
            let first = alloc_array_buffer(next_growth_cap(0, 1), *ops);
            append(first, &*ops, 0, elem_ptr);
            return first;
        }
        let meta = read_array_meta(buf);
        let (len, cap) = ((*buf).len, (*buf).cap);
        let unique = try_demote_unique_cow_buffer(buf);
        if unique && len < cap {
            append(buf, &meta.ops, len, elem_ptr);
            return buf;
        }
        let next = alloc_array_buffer(shared_cow_push_cap(len, cap), meta.ops);
        let next_meta = read_array_meta(next);
        append(next, &meta.ops, len, elem_ptr);
        let how = if unique {
            Transfer::Move
        } else {
            Transfer::Copy
        };
        let (from, to) = (
            array_elem_ptr(buf, &meta, 0),
            array_elem_ptr(next, &next_meta, 0),
        );
        transfer(&meta.ops, from, to, len, how);
        if unique {
            array_free_storage_only(buf.cast::<ObjHeader>());
        } else {
            rt_rc_dec(buf.cast::<ObjHeader>());
        }
        next
    }
}

/// Stores a copy of `*elem` at `len` and makes it the last element.
///
/// # Safety
/// - Only the caller may be able to reach `buf`, an array with elements for
///   `ops` and more than `len` slots. The caller fills those before `len`.
/// - `elem` must point to an initialized element for `ops`.
#[inline]
// KANI: proof_array_push_second
unsafe fn append(buf: *mut BufferHeader, ops: &ElemOps, len: usize, elem: *const u8) {
    // SAFETY: The slot at `len` is within the capacity and owns nothing yet.
    // KANI: proof_array_push_second
    unsafe {
        let slot = array_elem_ptr(buf, &read_array_meta(buf), len);
        transfer(ops, elem, slot, 1, Transfer::Copy);
        (*buf).len = len + 1;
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
#[unsafe(no_mangle)]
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
        if try_demote_unique_cow_buffer(buf) {
            transfer(&meta.ops, slot, out_elem, 1, Transfer::Move);
            (*buf).len = last;
        } else {
            transfer(&meta.ops, slot, out_elem, 1, Transfer::Copy);
            *buf_inout = copy_range(buf, &meta, 0, last);
            rt_rc_dec(buf.cast::<ObjHeader>());
        }
    }
    true
}

/// Copies `count` elements from `start` into a new array of exactly that
/// capacity. No elements give the empty handle.
///
/// # Safety
/// `buf` must be a live `Array` buffer with matching `meta` that holds at
/// least `start + count` elements.
// KANI: proof_array_slice_claims
unsafe fn copy_range(
    buf: *mut BufferHeader,
    meta: &ArrayMeta,
    start: usize,
    count: usize,
) -> *mut BufferHeader {
    if count == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: The source elements are initialized. The length covers the
    // new ones only after each owns its claim.
    // KANI: proof_array_slice_claims
    unsafe {
        let next = alloc_array_buffer(count, meta.ops);
        let next_meta = read_array_meta(next);
        let (from, to) = (
            array_elem_ptr(buf, meta, start),
            array_elem_ptr(next, &next_meta, 0),
        );
        transfer(&meta.ops, from, to, count, Transfer::Copy);
        (*next).len = count;
        next
    }
}

/// Returns a newly owned CoW `Array` containing the half-open slice `start..<end`
/// of borrowed array `buf`. Traps (aborts) if `start > end || end > len`.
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
    // SAFETY: The range is not empty, so `buf` is live and holds it.
    // KANI: proof_array_slice_claims
    unsafe {
        let buf = buf.cast_mut();
        copy_range(buf, &read_array_meta(buf), start, end - start)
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
