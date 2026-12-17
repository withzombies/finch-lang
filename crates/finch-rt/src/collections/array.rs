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
//! - Incoming elements are copied & retained *before* resizing or mutating, so
//!   pushing an element that aliases an entry in the same array across a
//!   reallocation preserves its claim cleanly (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};

use finch_abi::{
    BUFFER_HEADER_SIZE, BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, TypeDesc, TypeFlags,
    VisitCallbackFn, aligned_payload_offset, buffer_len,
};

use crate::arc::header::{
    record_allocation, record_deallocation, register_variable_storage_free_hook, rt_rc_dec,
    rt_rc_inc, try_demote_unique_cow_buffer,
};

/// Unique static `TypeDesc::type_id` for acyclic CoW `Array` buffers (`SHAREABLE`).
pub const ARRAY_ACYCLIC_TYPE_ID: u64 = 0x4649_4E43_485F_4152; // "FINCH_AR"

/// Unique static `TypeDesc::type_id` for cyclic CoW `Array` buffers (`CAN_CYCLE`).
pub const ARRAY_CYCLIC_TYPE_ID: u64 = 0x4649_4E43_485F_4143; // "FINCH_AC"

/// Element retain hook invoked when copying an element into a new slot or out to a caller.
pub type ElemRetainFn = unsafe extern "C" fn(elem_ptr: *const u8);

/// Element release hook invoked when an element slot is overwritten or destroyed.
pub type ElemReleaseFn = unsafe extern "C" fn(elem_ptr: *mut u8);

/// Strong-child visitor for an element slot (used during promotion and cycle collection).
pub type ElemVisitFn = unsafe extern "C" fn(elem_ptr: *mut u8, cb: VisitCallbackFn, ctx: *mut u8);

/// Runtime element operations table describing one concrete element type `T`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ElemOps {
    /// `size_of::<T>()` in bytes (may be `0` for zero-sized types).
    pub elem_size: usize,
    /// `align_of::<T>()` in bytes (must be a non-zero power of two).
    pub elem_align: usize,
    /// Optional retain hook (`None` for trivially copyable scalar elements).
    pub retain: Option<ElemRetainFn>,
    /// Optional release hook (`None` for trivially copyable scalar elements).
    pub release: Option<ElemReleaseFn>,
    /// Optional strong-child visitor (`None` for leaf/scalar elements).
    pub visit_strong: Option<ElemVisitFn>,
}

/// Convenience [`ElemOps`] for trivially copyable Rust types (e.g. `i64`, `u64`, `bool`).
pub const fn array_elem_ops_copy<T: Copy>() -> ElemOps {
    ElemOps {
        elem_size: core::mem::size_of::<T>(),
        elem_align: core::mem::align_of::<T>(),
        retain: None,
        release: None,
        visit_strong: None,
    }
}

/// # Safety
/// `elem_ptr` must point to a readable `*mut ObjHeader` (null or live ARC handle).
// KANI: proof_array_layout_and_cow_operations
unsafe extern "C" fn rc_handle_retain(elem_ptr: *const u8) {
    // SAFETY: Caller guarantees `elem_ptr` points to a readable `*mut ObjHeader`.
    let handle = unsafe { core::ptr::read(elem_ptr.cast::<*mut ObjHeader>()) };
    if !handle.is_null() {
        // SAFETY: Stored ARC handle is live.
        unsafe {
            rt_rc_inc(handle);
        }
    }
}

/// # Safety
/// `elem_ptr` must point to an owned `*mut ObjHeader` (null or live ARC handle).
// KANI: proof_array_layout_and_cow_operations
unsafe extern "C" fn rc_handle_release(elem_ptr: *mut u8) {
    // SAFETY: Caller guarantees `elem_ptr` points to a readable `*mut ObjHeader`.
    let handle = unsafe { core::ptr::read(elem_ptr.cast::<*mut ObjHeader>()) };
    if !handle.is_null() {
        // SAFETY: Owned ARC handle slot is being released once.
        unsafe {
            rt_rc_dec(handle);
        }
    }
}

/// # Safety
/// `elem_ptr` must point to a readable `*mut ObjHeader` (null or live ARC handle).
// KANI: proof_array_layout_and_cow_operations
unsafe extern "C" fn rc_handle_visit(elem_ptr: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: Caller guarantees `elem_ptr` points to a readable `*mut ObjHeader`.
    let handle = unsafe { core::ptr::read(elem_ptr.cast::<*mut ObjHeader>()) };
    if !handle.is_null() {
        cb(handle, ctx);
    }
}

/// Convenience [`ElemOps`] for ARC heap object / CoW buffer handles (`*mut ObjHeader`
/// or `*mut BufferHeader`).
pub const fn array_elem_ops_rc() -> ElemOps {
    ElemOps {
        elem_size: core::mem::size_of::<*mut ObjHeader>(),
        elem_align: core::mem::align_of::<*mut ObjHeader>(),
        retain: Some(rc_handle_retain),
        release: Some(rc_handle_release),
        visit_strong: Some(rc_handle_visit),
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
    unsafe { buf.cast::<u8>().add(ARRAY_META_OFFSET).cast::<ArrayMeta>() }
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
    let meta = unsafe { *array_meta_ptr(bh) };
    let Ok(layout) = Layout::from_size_align(meta.total_alloc_size, meta.alloc_align) else {
        eprintln!("finch runtime trap: corrupted array layout metadata");
        std::process::abort();
    };
    record_deallocation();
    // SAFETY: `bh` was allocated with `layout` via the global allocator.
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
    // KANI: proof_array_layout_and_cow_operations
    let (len, meta) = unsafe { ((*bh).len, *array_meta_ptr(bh)) };
    if let Some(release) = meta.ops.release {
        for i in 0..len {
            // SAFETY: `0..len` are initialized elements inside `bh`.
            let elem = unsafe { array_elem_ptr(bh, &meta, i) };
            // SAFETY: Element `i` is initialized and owned by `bh`.
            unsafe {
                release(elem);
            }
        }
    }
    // SAFETY: All initialized elements have been released; free raw storage.
    // KANI: proof_array_layout_and_cow_operations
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
    // KANI: proof_array_layout_and_cow_operations
    let (len, meta) = unsafe { ((*bh).len, *array_meta_ptr(bh)) };
    if let Some(visit) = meta.ops.visit_strong {
        for i in 0..len {
            // SAFETY: `0..len` are initialized elements inside `bh`.
            let elem = unsafe { array_elem_ptr(bh, &meta, i) };
            // SAFETY: Element `i` is initialized and live.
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
    size: ARRAY_PREFIX_SIZE,
    align: core::mem::align_of::<BufferHeader>(),
    payload_offset: 0,
    flags: TypeFlags::CAN_CYCLE
        .union(TypeFlags::REACHES_CYCLE)
        .union(TypeFlags::VARIABLE_SIZE),
    drop_hook: None,
    destroy_fields: Some(array_destroy_and_dealloc),
    visit_strong: Some(array_visit_strong),
    promote_children: None,
};

fn ensure_array_free_hooks_registered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        register_variable_storage_free_hook(ARRAY_ACYCLIC_TYPE_ID, array_free_storage_only);
        register_variable_storage_free_hook(ARRAY_CYCLIC_TYPE_ID, array_free_storage_only);
    });
}

/// Runs `f` with a properly aligned temporary byte slot of `(size, align)`
/// (stack-backed for small elements, heap-backed for large/over-aligned ones).
///
/// # Safety
/// `align` must be a non-zero power of two, and `size` must not overflow `Layout`.
// KANI: proof_array_layout_and_cow_operations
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
        // KANI: proof_array_layout_and_cow_operations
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
                // KANI: proof_array_layout_and_cow_operations
                unsafe {
                    dealloc(self.ptr, self.layout);
                }
            }
        }
        let _guard = HeapTempGuard { ptr: raw, layout };
        f(raw)
    }
}

/// Pure `Once`-free raw allocation kernel for a `Local(1)` array buffer.
pub(crate) fn alloc_array_buffer_raw(
    cap: usize,
    ops: ElemOps,
    desc: &'static TypeDesc,
) -> *mut BufferHeader {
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
        bh.write(BufferHeader::new_local(desc, 0, cap));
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

/// Allocates a new `Local(1)` array buffer with capacity `cap` and `len = 0`.
fn alloc_array_buffer(cap: usize, ops: ElemOps, desc: &'static TypeDesc) -> *mut BufferHeader {
    if cap == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    ensure_array_free_hooks_registered();
    alloc_array_buffer_raw(cap, ops, desc)
}

/// Allocates a new `Local(1)` cyclic-capable array buffer (`Array<Node>`) with
/// capacity `cap`.
pub fn array_new_cyclic(cap: usize, ops: ElemOps) -> *mut BufferHeader {
    alloc_array_buffer(cap, ops, &ARRAY_CYCLIC_DESC)
}

#[inline]
pub(crate) fn next_growth_cap(current_cap: usize, required: usize) -> usize {
    let doubled = current_cap.saturating_mul(2).max(4);
    doubled.max(required)
}

/// Computes the target capacity for a shared/pinned CoW `rt_array_push`:
/// preserves `cap` whenever `len < cap` to rule out exponential capacity blowup
/// under repeated aliased CoW pushes, growing only when full (`len >= cap`).
#[inline]
pub(crate) fn shared_cow_push_cap(len: usize, cap: usize) -> usize {
    if len < cap {
        cap
    } else {
        next_growth_cap(cap, len.saturating_add(1))
    }
}

/// # Safety
/// If `buf` is non-null, it must carry a valid `'static` `TypeDesc` pointer.
#[inline]
// KANI: proof_array_layout_and_cow_operations
unsafe fn desc_for_existing_or_default(buf: *const BufferHeader) -> &'static TypeDesc {
    if buf.is_null() {
        &ARRAY_ACYCLIC_DESC
    } else {
        // SAFETY: Non-null `buf` carries a valid `'static` `TypeDesc`.
        unsafe { (*buf).header.desc() }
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
// KANI: proof_array_layout_and_cow_operations
pub unsafe extern "C" fn rt_array_new(cap: usize, ops: *const ElemOps) -> *mut BufferHeader {
    if cap == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    if ops.is_null() {
        eprintln!("finch runtime trap: rt_array_new called with null ElemOps");
        std::process::abort();
    }
    // SAFETY: Caller guarantees `ops` is non-null and valid.
    // KANI: proof_array_layout_and_cow_operations
    let ops_val = unsafe { *ops };
    alloc_array_buffer(cap, ops_val, &ARRAY_ACYCLIC_DESC)
}

/// Returns the number of elements in `buf` in O(1) time (`0` for null).
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Array` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_array_layout_and_cow_operations
pub unsafe extern "C" fn rt_array_len(buf: *const BufferHeader) -> usize {
    // SAFETY: `buffer_len` safely handles null and reads `(*buf).len`.
    unsafe { buffer_len(buf) }
}

/// Pure `ArrayMeta`-parameterized element read kernel (allows callers and Kani
/// proofs with statically known [`ElemOps`] to avoid dynamic function-pointer
/// over-approximation while sharing the exact production copy + retain code).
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
    // SAFETY: `index < len <= cap`.
    let src = unsafe { array_elem_ptr(buf.cast_mut(), meta, index) };
    if meta.ops.elem_size > 0 {
        // SAFETY: Caller guarantees `out_elem` is writable for `elem_size` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(src, out_elem, meta.ops.elem_size);
        }
    }
    if let Some(retain) = meta.ops.retain {
        // SAFETY: `out_elem` now holds a copy of element `index`; acquire caller's claim.
        // KANI: proof_array_layout_and_cow_operations
        unsafe {
            retain(out_elem);
        }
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
// KANI: proof_array_layout_and_cow_operations
pub unsafe extern "C" fn rt_array_get(buf: *const BufferHeader, index: usize, out_elem: *mut u8) {
    // SAFETY: `buffer_len` safely handles null.
    let len = unsafe { buffer_len(buf) };
    if index >= len {
        eprintln!("finch runtime trap: array index {index} out of bounds for length {len}");
        std::process::abort();
    }
    // SAFETY: `index < len` implies `buf` is non-null and live.
    // KANI: proof_array_layout_and_cow_operations
    let meta = unsafe { *array_meta_ptr(buf.cast_mut()) };
    // SAFETY: `buf` matches `meta`, `index < len`, and `out_elem` is writable.
    unsafe {
        array_get_with_meta(buf, &meta, index, out_elem);
    }
}

/// Pure unique-in-place replacement-order swap kernel: saves the displaced
/// element into a temporary slot, writes `new_tmp` completely into `buf[index]`,
/// and only then runs `ops.release` on the displaced old value.
///
/// # Safety
/// - `buf` must be a uniquely owned, live `Array` buffer with matching `meta`.
/// - `index < (*buf).len` and `new_tmp` must point to an owned element of `meta.ops`.
// KANI: proof_array_layout_and_cow_operations
pub(crate) unsafe fn array_set_in_place_kernel(
    buf: *mut BufferHeader,
    meta: &ArrayMeta,
    index: usize,
    new_tmp: *const u8,
) {
    let ops = meta.ops;
    // SAFETY: Caller guarantees `buf` is unique and `index < len`.
    // KANI: proof_array_layout_and_cow_operations
    unsafe {
        let slot = array_elem_ptr(buf, meta, index);
        with_aligned_temp(ops.elem_size, ops.elem_align, |old_tmp| {
            if ops.elem_size > 0 {
                // Save displaced element, install new element completely first.
                core::ptr::copy_nonoverlapping(slot, old_tmp, ops.elem_size);
                core::ptr::copy_nonoverlapping(new_tmp, slot, ops.elem_size);
            }
            // Release displaced element ONLY AFTER replacement is visible.
            if let Some(release) = ops.release {
                release(old_tmp);
            }
        });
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
// KANI: proof_array_layout_and_cow_operations
pub unsafe extern "C" fn rt_array_set(
    buf: *mut BufferHeader,
    index: usize,
    elem_ptr: *const u8,
) -> *mut BufferHeader {
    // SAFETY: `buffer_len` safely handles null.
    // KANI: proof_array_layout_and_cow_operations
    let len = unsafe { buffer_len(buf) };
    if index >= len {
        eprintln!("finch runtime trap: array index {index} out of bounds for length {len}");
        std::process::abort();
    }
    // SAFETY: `index < len` implies `buf` is non-null and live.
    // KANI: proof_array_layout_and_cow_operations
    let meta = unsafe { *array_meta_ptr(buf) };
    let ops = meta.ops;

    // Step 1: copy & retain incoming element into a temporary slot BEFORE mutating
    // (protects against self-aliasing `arr[i] = arr[j]` and ensures strict replacement order).
    // SAFETY: `ops.elem_size` and `ops.elem_align` are valid layout parameters.
    // KANI: proof_array_layout_and_cow_operations
    unsafe {
        with_aligned_temp(ops.elem_size, ops.elem_align, |new_tmp| {
            if ops.elem_size > 0 {
                core::ptr::copy_nonoverlapping(elem_ptr, new_tmp, ops.elem_size);
            }
            if let Some(retain) = ops.retain {
                retain(new_tmp);
            }

            // Step 2: attempt exclusive in-place update (with lazy CoW demotion).
            if try_demote_unique_cow_buffer(buf) {
                array_set_in_place_kernel(buf, &meta, index, new_tmp);
                buf
            } else {
                // Shared or pinned: copy-on-write snapshot allocation.
                let desc = desc_for_existing_or_default(buf);
                let new_buf = alloc_array_buffer(len, ops, desc);
                let new_meta = *array_meta_ptr(new_buf);
                for i in 0..len {
                    let dst = array_elem_ptr(new_buf, &new_meta, i);
                    if i == index {
                        if ops.elem_size > 0 {
                            core::ptr::copy_nonoverlapping(new_tmp, dst, ops.elem_size);
                        }
                    } else {
                        let src = array_elem_ptr(buf, &meta, i);
                        if ops.elem_size > 0 {
                            core::ptr::copy_nonoverlapping(src, dst, ops.elem_size);
                        }
                        if let Some(retain) = ops.retain {
                            retain(dst);
                        }
                    }
                }
                (*new_buf).len = len;
                // Release caller's claim on old shared buffer AFTER new buffer is complete.
                rt_rc_dec(buf.cast::<ObjHeader>());
                new_buf
            }
        })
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
// KANI: proof_array_layout_and_cow_operations
pub unsafe extern "C" fn rt_array_push(
    buf: *mut BufferHeader,
    elem_ptr: *const u8,
    ops: *const ElemOps,
) -> *mut BufferHeader {
    if ops.is_null() {
        eprintln!("finch runtime trap: rt_array_push called with null ElemOps");
        std::process::abort();
    }
    // SAFETY: Caller guarantees `ops` is valid.
    // KANI: proof_array_layout_and_cow_operations
    let ops_val = unsafe { *ops };

    // Step 1: evaluate, copy, and own the incoming element BEFORE modifying or
    // resizing `buf` so an incoming element aliasing `buf[i]` stays valid across realloc!
    // SAFETY: `ops_val` specifies valid size & alignment.
    unsafe {
        with_aligned_temp(ops_val.elem_size, ops_val.elem_align, |new_tmp| {
            if ops_val.elem_size > 0 {
                core::ptr::copy_nonoverlapping(elem_ptr, new_tmp, ops_val.elem_size);
            }
            if let Some(retain) = ops_val.retain {
                retain(new_tmp);
            }

            if buf.is_null() {
                let new_buf = alloc_array_buffer(4, ops_val, &ARRAY_ACYCLIC_DESC);
                let new_meta = *array_meta_ptr(new_buf);
                let dst = array_elem_ptr(new_buf, &new_meta, 0);
                if ops_val.elem_size > 0 {
                    core::ptr::copy_nonoverlapping(new_tmp, dst, ops_val.elem_size);
                }
                (*new_buf).len = 1;
                return new_buf;
            }

            let len = (*buf).len;
            let cap = (*buf).cap;
            let meta = *array_meta_ptr(buf);

            if try_demote_unique_cow_buffer(buf) {
                if len < cap {
                    // Fast path: unique, unpinned, spare capacity -> append in place!
                    let dst = array_elem_ptr(buf, &meta, len);
                    if ops_val.elem_size > 0 {
                        core::ptr::copy_nonoverlapping(new_tmp, dst, ops_val.elem_size);
                    }
                    (*buf).len = len + 1;
                    buf
                } else {
                    // Unique, unpinned, full -> allocate larger buffer & MOVE prefix.
                    let desc = desc_for_existing_or_default(buf);
                    let new_cap = next_growth_cap(cap, len + 1);
                    let new_buf = alloc_array_buffer(new_cap, ops_val, desc);
                    let new_meta = *array_meta_ptr(new_buf);
                    if len > 0 && ops_val.elem_size > 0 {
                        let src = array_elem_ptr(buf, &meta, 0);
                        let dst = array_elem_ptr(new_buf, &new_meta, 0);
                        core::ptr::copy_nonoverlapping(src, dst, len * ops_val.elem_size);
                    }
                    let tail_dst = array_elem_ptr(new_buf, &new_meta, len);
                    if ops_val.elem_size > 0 {
                        core::ptr::copy_nonoverlapping(new_tmp, tail_dst, ops_val.elem_size);
                    }
                    (*new_buf).len = len + 1;
                    // Retire old unique buffer WITHOUT releasing moved elements again!
                    array_free_storage_only(buf.cast::<ObjHeader>());
                    new_buf
                }
            } else {
                // Shared or pinned -> CoW copy with element retains.
                // Preserve `cap` whenever `len < cap` so repeated aliased CoW pushes
                // (e.g. `self.items = self.items.appending(x)`) only double capacity
                // when actually full, avoiding O(2^n) capacity blowup.
                let desc = desc_for_existing_or_default(buf);
                let new_cap = shared_cow_push_cap(len, cap);
                let new_buf = alloc_array_buffer(new_cap, ops_val, desc);
                let new_meta = *array_meta_ptr(new_buf);
                for i in 0..len {
                    let src = array_elem_ptr(buf, &meta, i);
                    let dst = array_elem_ptr(new_buf, &new_meta, i);
                    if ops_val.elem_size > 0 {
                        core::ptr::copy_nonoverlapping(src, dst, ops_val.elem_size);
                    }
                    if let Some(retain) = ops_val.retain {
                        retain(dst);
                    }
                }
                let tail_dst = array_elem_ptr(new_buf, &new_meta, len);
                if ops_val.elem_size > 0 {
                    core::ptr::copy_nonoverlapping(new_tmp, tail_dst, ops_val.elem_size);
                }
                (*new_buf).len = len + 1;
                // Release caller's claim on old shared buffer.
                rt_rc_dec(buf.cast::<ObjHeader>());
                new_buf
            }
        })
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
// KANI: proof_array_layout_and_cow_operations
pub unsafe extern "C" fn rt_array_pop(
    buf_inout: *mut *mut BufferHeader,
    out_elem: *mut u8,
) -> bool {
    if buf_inout.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees `buf_inout` is valid and readable.
    // KANI: proof_array_layout_and_cow_operations
    let buf = unsafe { *buf_inout };
    // SAFETY: `buffer_len` safely handles null.
    let len = unsafe { buffer_len(buf) };
    if len == 0 {
        return false;
    }

    // SAFETY: `len > 0` implies `buf` is non-null and live.
    // KANI: proof_array_layout_and_cow_operations
    let meta = unsafe { *array_meta_ptr(buf) };
    let ops = meta.ops;
    let last_idx = len - 1;

    // SAFETY: `buf` is owned exclusively by caller's claim in `*buf_inout`.
    if unsafe { try_demote_unique_cow_buffer(buf) } {
        // Move last element directly to caller without extra retain/release.
        // SAFETY: `last_idx < len`.
        let src = unsafe { array_elem_ptr(buf, &meta, last_idx) };
        if ops.elem_size > 0 {
            // SAFETY: Caller guarantees `out_elem` is writable.
            unsafe {
                core::ptr::copy_nonoverlapping(src, out_elem, ops.elem_size);
            }
        }
        // SAFETY: `buf` is uniquely owned.
        // KANI: proof_array_layout_and_cow_operations
        unsafe {
            (*buf).len = last_idx;
        }
        true
    } else {
        // Shared or pinned: copy & retain popped element, then CoW copy prefix.
        // SAFETY: `last_idx < len`.
        // KANI: proof_array_layout_and_cow_operations
        let src = unsafe { array_elem_ptr(buf, &meta, last_idx) };
        if ops.elem_size > 0 {
            // SAFETY: Caller guarantees `out_elem` is writable.
            unsafe {
                core::ptr::copy_nonoverlapping(src, out_elem, ops.elem_size);
            }
        }
        if let Some(retain) = ops.retain {
            // SAFETY: Acquire caller's claim on popped element.
            // KANI: proof_array_layout_and_cow_operations
            unsafe {
                retain(out_elem);
            }
        }

        let replacement = if last_idx == 0 {
            EMPTY_BUFFER_HANDLE
        } else {
            // SAFETY: `buf` carries a valid `'static` `TypeDesc`.
            // KANI: proof_array_layout_and_cow_operations
            let desc = unsafe { desc_for_existing_or_default(buf) };
            let new_buf = alloc_array_buffer(last_idx, ops, desc);
            // SAFETY: `new_buf` is newly allocated with capacity `last_idx`.
            let new_meta = unsafe { *array_meta_ptr(new_buf) };
            for i in 0..last_idx {
                // SAFETY: `i < last_idx < len`.
                unsafe {
                    let s = array_elem_ptr(buf, &meta, i);
                    let d = array_elem_ptr(new_buf, &new_meta, i);
                    if ops.elem_size > 0 {
                        core::ptr::copy_nonoverlapping(s, d, ops.elem_size);
                    }
                    if let Some(retain) = ops.retain {
                        retain(d);
                    }
                }
            }
            // SAFETY: All `last_idx` elements are initialized.
            // KANI: proof_array_layout_and_cow_operations
            unsafe {
                (*new_buf).len = last_idx;
            }
            new_buf
        };

        // SAFETY: Update caller's slot first, then release old shared claim.
        // KANI: proof_array_layout_and_cow_operations
        unsafe {
            *buf_inout = replacement;
            rt_rc_dec(buf.cast::<ObjHeader>());
        }
        true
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
// KANI: proof_array_layout_and_cow_operations
pub unsafe extern "C" fn rt_array_slice(
    buf: *const BufferHeader,
    start: usize,
    end: usize,
) -> *mut BufferHeader {
    // SAFETY: `buffer_len` safely handles null.
    let len = unsafe { buffer_len(buf) };
    if start > end || end > len {
        eprintln!("finch runtime trap: array slice {start}..<{end} out of bounds for length {len}");
        std::process::abort();
    }
    let slice_len = end - start;
    if slice_len == 0 {
        return EMPTY_BUFFER_HANDLE;
    }

    // SAFETY: `slice_len > 0` implies `buf` is non-null and live.
    // KANI: proof_array_layout_and_cow_operations
    let meta = unsafe { *array_meta_ptr(buf.cast_mut()) };
    let ops = meta.ops;
    // SAFETY: `buf` carries a valid `'static` `TypeDesc`.
    let desc = unsafe { desc_for_existing_or_default(buf) };
    let new_buf = alloc_array_buffer(slice_len, ops, desc);
    // SAFETY: `new_buf` is newly allocated with capacity `slice_len`.
    let new_meta = unsafe { *array_meta_ptr(new_buf) };

    if let Some(byte_len) = slice_len.checked_mul(ops.elem_size)
        && byte_len > 0
    {
        // SAFETY: `start + slice_len <= len`, `new_buf` is freshly allocated with capacity
        // `slice_len`, and source and destination allocations do not overlap.
        // KANI: proof_array_layout_and_cow_operations
        unsafe {
            let src = array_elem_ptr(buf.cast_mut(), &meta, start);
            let dst = array_elem_ptr(new_buf, &new_meta, 0);
            core::ptr::copy_nonoverlapping(src, dst, byte_len);
        }
    }
    if let Some(retain) = ops.retain {
        for i in 0..slice_len {
            // SAFETY: `i < slice_len` and the element was just copied into `new_buf`.
            // KANI: proof_array_layout_and_cow_operations
            unsafe {
                retain(array_elem_ptr(new_buf, &new_meta, i));
            }
        }
    }
    // SAFETY: All `slice_len` elements are initialized.
    // KANI: proof_array_layout_and_cow_operations
    unsafe {
        (*new_buf).len = slice_len;
    }
    new_buf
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
