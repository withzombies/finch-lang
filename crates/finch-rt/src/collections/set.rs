//! Open-addressed Copy-on-Write `Set<T>` (`guide/src/basics.md`, `guide/src/stdlib/intro.md#value-vs-reference-semantics`).
//!
//! Shares the same single-allocation linear-probing + backward-shift deletion
//! architecture as `Dictionary<K, V>`, storing only `states: [u8; cap]` and
//! `keys: [T; cap]` with zero tombstone overhead.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};

use finch_abi::{
    BUFFER_HEADER_SIZE, BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, TypeDesc, TypeFlags,
    VisitCallbackFn, aligned_payload_offset, buffer_len,
};

use super::ownership::{BufferDescriptors, CYCLIC_FLAGS};
use crate::arc::header::{
    record_allocation, record_deallocation, register_variable_storage_free_hook, rt_rc_dec,
    try_demote_unique_cow_buffer,
};
use crate::collections::array::{array_elem_ops_copy, array_elem_ops_string, with_aligned_temp};
use crate::collections::dict::{DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1};
use crate::collections::string::{rt_string_eq, rt_string_hash, siphash_1_3};

/// Unique static `TypeDesc::type_id` for CoW `Set` buffers.
pub const SET_TYPE_ID: u64 = 0x4649_4E43_485F_5345; // "FINCH_SE"

const SLOT_EMPTY: u8 = 0;
const SLOT_OCCUPIED: u8 = 1;
const MIN_SET_CAP: usize = 8;

pub use finch_abi::collections::SetOps;

/// # Safety
/// `key_ptr` must point to a readable `*const BufferHeader` Finch `String` handle.
// KANI: proof_set_capacity_layout_and_cow_operations
unsafe extern "C" fn set_string_hash(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `*const BufferHeader`.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let handle = unsafe { core::ptr::read(key_ptr.cast::<*const BufferHeader>()) };
    // SAFETY: `handle` is null or a valid Finch `String` buffer.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe { rt_string_hash(handle, seed0, seed1) }
}

/// # Safety
/// `lhs` and `rhs` must each point to a readable `*const BufferHeader` Finch `String` handle.
// KANI: proof_set_capacity_layout_and_cow_operations
unsafe extern "C" fn set_string_eq(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `*const BufferHeader`.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let a = unsafe { core::ptr::read(lhs.cast::<*const BufferHeader>()) };
    // SAFETY: Caller guarantees `rhs` points to a readable `*const BufferHeader`.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let b = unsafe { core::ptr::read(rhs.cast::<*const BufferHeader>()) };
    // SAFETY: Both handles are null or valid Finch `String` buffers.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe { rt_string_eq(a, b) }
}

/// # Safety
/// `key_ptr` must point to a readable `i64`.
// KANI: proof_set_capacity_layout_and_cow_operations
unsafe extern "C" fn set_i64_hash(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `i64`.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let v = unsafe { core::ptr::read(key_ptr.cast::<i64>()) };
    siphash_1_3(&v.to_le_bytes(), seed0, seed1)
}

/// # Safety
/// `lhs` and `rhs` must each point to a readable `i64`.
// KANI: proof_set_capacity_layout_and_cow_operations
unsafe extern "C" fn set_i64_eq(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `i64`s.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let a = unsafe { core::ptr::read(lhs.cast::<i64>()) };
    // SAFETY: Caller guarantees `rhs` points to a readable `i64`.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let b = unsafe { core::ptr::read(rhs.cast::<i64>()) };
    a == b
}

/// Convenience [`SetOps`] for `Set<String>` (exact UTF-8 byte equality/hashing).
pub const fn set_ops_string() -> SetOps {
    SetOps {
        key: array_elem_ops_string(),
        hash: set_string_hash,
        eq: set_string_eq,
    }
}

/// Convenience [`SetOps`] for `Set<Int>` (`i64`).
pub const fn set_ops_i64() -> SetOps {
    SetOps {
        key: array_elem_ops_copy::<i64>(),
        hash: set_i64_hash,
        eq: set_i64_eq,
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetMeta {
    pub(crate) ops: SetOps,
    pub(crate) seed0: u64,
    pub(crate) seed1: u64,
    pub(crate) states_offset: usize,
    pub(crate) keys_offset: usize,
    pub(crate) total_alloc_size: usize,
    pub(crate) alloc_align: usize,
}

const SET_META_OFFSET: usize = BUFFER_HEADER_SIZE;
const SET_PREFIX_SIZE: usize = SET_META_OFFSET + core::mem::size_of::<SetMeta>();

/// Checked power-of-two bucket count keeping load factor `<= 75%`
/// (`cap >= ceil(count * 4 / 3)` and `cap >= MIN_SET_CAP`).
///
/// Returns `None` when `count` is so large that no `usize` power of two can
/// satisfy `count <= (cap >> 2) * 3`, preventing silent bucket-count truncation
/// or `next_power_of_two()` overflow.
pub(crate) fn checked_capacity_for_elements(count: usize) -> Option<usize> {
    let min_buckets = count.checked_mul(4)?.checked_add(2)? / 3;
    min_buckets.max(MIN_SET_CAP).checked_next_power_of_two()
}

pub(crate) fn capacity_for_elements(count: usize) -> usize {
    checked_capacity_for_elements(count).unwrap_or_else(|| {
        eprintln!("finch runtime trap: set capacity overflow");
        std::process::abort();
    })
}

/// Returns `true` when inserting a new element into a power-of-two `cap` set
/// with `len` live elements requires growing to maintain `< 75%` load factor.
#[inline]
pub(crate) const fn set_should_grow(len: usize, cap: usize) -> bool {
    len >= (cap >> 2) * 3
}

/// Advances a linear-probing slot index modulo power-of-two `cap`.
#[inline]
pub(crate) const fn set_probe_next(slot: usize, cap: usize) -> usize {
    (slot + 1) & (cap - 1)
}

pub(crate) fn compute_set_layout(cap: usize, ops: SetOps) -> Option<(usize, usize, Layout)> {
    assert!(cap.is_power_of_two() && cap >= MIN_SET_CAP);
    assert!(ops.key.elem_align != 0 && ops.key.elem_align.is_power_of_two());

    let alloc_align = core::mem::align_of::<BufferHeader>().max(ops.key.elem_align);
    let states_offset = SET_PREFIX_SIZE;
    let after_states = states_offset.checked_add(cap)?;
    let keys_offset = aligned_payload_offset(after_states, ops.key.elem_align);
    let keys_bytes = cap.checked_mul(ops.key.elem_size)?;
    let total_size = keys_offset.checked_add(keys_bytes)?;
    let layout = Layout::from_size_align(total_size, alloc_align).ok()?;
    Some((states_offset, keys_offset, layout))
}

/// # Safety
/// `buf` must point to a valid non-null `Set` buffer allocation.
#[inline]
// KANI: proof_set_capacity_layout_and_cow_operations
pub(crate) unsafe fn set_meta_ptr(buf: *mut BufferHeader) -> *mut SetMeta {
    // SAFETY: `SetMeta` is placed at `BUFFER_HEADER_SIZE` (40), 8-byte aligned.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe { buf.cast::<u8>().add(SET_META_OFFSET).cast::<SetMeta>() }
}

/// # Safety
/// `buf` must be a valid `Set` buffer with matching `meta` and `slot < (*buf).cap`.
#[inline]
// KANI: proof_set_capacity_layout_and_cow_operations
pub(crate) unsafe fn set_state_ptr(buf: *mut BufferHeader, meta: &SetMeta, slot: usize) -> *mut u8 {
    // SAFETY: `slot < cap` within `states` region.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe { buf.cast::<u8>().add(meta.states_offset + slot) }
}

/// # Safety
/// `buf` must be a valid `Set` buffer with matching `meta` and `slot < (*buf).cap`.
#[inline]
// KANI: proof_set_capacity_layout_and_cow_operations
pub(crate) unsafe fn set_key_ptr(buf: *mut BufferHeader, meta: &SetMeta, slot: usize) -> *mut u8 {
    // SAFETY: `slot < cap` within aligned `keys` region.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe {
        buf.cast::<u8>()
            .add(meta.keys_offset + slot * meta.ops.key.elem_size)
    }
}

/// # Safety
/// `obj` must be a valid `Set` buffer whose elements have already been moved or released.
// KANI: proof_set_capacity_layout_and_cow_operations
pub(crate) unsafe fn set_free_storage_only(obj: *mut ObjHeader) {
    if obj.is_null() {
        return;
    }
    let bh = obj.cast::<BufferHeader>();
    // SAFETY: `bh` points to a valid `Set` buffer with initialized `SetMeta`.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let meta = unsafe { *set_meta_ptr(bh) };
    let Ok(layout) = Layout::from_size_align(meta.total_alloc_size, meta.alloc_align) else {
        eprintln!("finch runtime trap: corrupted set layout metadata");
        std::process::abort();
    };
    record_deallocation();
    // SAFETY: `bh` was allocated with `layout` via the global allocator.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe {
        dealloc(obj.cast::<u8>(), layout);
    }
}

extern "C" fn set_destroy_and_dealloc(payload: *mut u8) {
    if payload.is_null() {
        return;
    }
    let bh = payload.cast::<BufferHeader>();
    // SAFETY: `payload_offset == 0`, so `bh` is the valid `BufferHeader` base.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let (cap, meta) = unsafe { ((*bh).cap, *set_meta_ptr(bh)) };
    if let Some(release_k) = meta.ops.key.release {
        for slot in 0..cap {
            // SAFETY: `slot < cap`.
            // KANI: proof_set_capacity_layout_and_cow_operations
            if unsafe { *set_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
                // SAFETY: Occupied slot holds an initialized key.
                // KANI: proof_set_capacity_layout_and_cow_operations
                let k = unsafe { set_key_ptr(bh, &meta, slot) };
                // SAFETY: Release owned key once.
                // KANI: proof_set_capacity_layout_and_cow_operations
                unsafe {
                    release_k(k);
                }
            }
        }
    }
    // SAFETY: All occupied elements released; free raw storage.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe {
        set_free_storage_only(payload.cast::<ObjHeader>());
    }
}

extern "C" fn set_visit_strong(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    if payload.is_null() {
        return;
    }
    let bh = payload.cast::<BufferHeader>();
    // SAFETY: `payload_offset == 0`, so `bh` is a valid live `Set` buffer.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let (cap, meta) = unsafe { ((*bh).cap, *set_meta_ptr(bh)) };
    if let Some(visit_k) = meta.ops.key.visit_strong {
        for slot in 0..cap {
            // SAFETY: `slot < cap`.
            // KANI: proof_set_capacity_layout_and_cow_operations
            if unsafe { *set_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
                // SAFETY: Occupied slot holds an initialized key.
                // KANI: proof_set_capacity_layout_and_cow_operations
                let k = unsafe { set_key_ptr(bh, &meta, slot) };
                // SAFETY: Visit strong element.
                // KANI: proof_set_capacity_layout_and_cow_operations
                unsafe {
                    visit_k(k, cb, ctx);
                }
            }
        }
    }
}

/// Descriptor for shareable, acyclic CoW `Set` buffers.
pub static SET_TYPE_DESC: TypeDesc = TypeDesc {
    type_id: SET_TYPE_ID,
    size: SET_PREFIX_SIZE,
    align: core::mem::align_of::<BufferHeader>(),
    payload_offset: 0,
    flags: TypeFlags::SHAREABLE.union(TypeFlags::VARIABLE_SIZE),
    drop_hook: None,
    destroy_fields: Some(set_destroy_and_dealloc),
    visit_strong: Some(set_visit_strong),
    promote_children: None,
};

static SET_CYCLIC_DESC: TypeDesc = TypeDesc {
    flags: CYCLIC_FLAGS,
    ..SET_TYPE_DESC
};

static DESCRIPTORS: BufferDescriptors = BufferDescriptors::new(&SET_TYPE_DESC, &SET_CYCLIC_DESC);

fn ensure_set_free_hook_registered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        register_variable_storage_free_hook(SET_TYPE_ID, set_free_storage_only);
    });
}

/// Pure `Once`-free raw allocation kernel for a `Local(1)` set buffer.
pub(crate) fn alloc_set_buffer_raw(
    cap: usize,
    ops: SetOps,
    seed0: u64,
    seed1: u64,
) -> *mut BufferHeader {
    let Some((states_offset, keys_offset, layout)) = compute_set_layout(cap, ops) else {
        eprintln!("finch runtime trap: set allocation size overflow");
        std::process::abort();
    };
    // SAFETY: `layout.size() > 0` and alignment is a valid power of two.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let raw = unsafe { alloc(layout) };
    if raw.is_null() {
        handle_alloc_error(layout);
    }
    let bh = raw.cast::<BufferHeader>();
    // SAFETY: `bh` is aligned and large enough for header, meta, and `cap` state bytes.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe {
        bh.write(BufferHeader::new_local(
            DESCRIPTORS.select(ops.key.ownership),
            0,
            cap,
        ));
        set_meta_ptr(bh).write(SetMeta {
            ops,
            seed0,
            seed1,
            states_offset,
            keys_offset,
            total_alloc_size: layout.size(),
            alloc_align: layout.align(),
        });
        core::ptr::write_bytes(raw.add(states_offset), SLOT_EMPTY, cap);
    }
    record_allocation();
    bh
}

fn alloc_set_buffer(cap: usize, ops: SetOps, seed0: u64, seed1: u64) -> *mut BufferHeader {
    ensure_set_free_hook_registered();
    alloc_set_buffer_raw(cap, ops, seed0, seed1)
}

/// Probes `buf` for `key_ptr`, returning `Ok(existing_slot)` or `Err(empty_slot)`.
///
/// # Safety
/// `buf` must be a non-null, live `Set` buffer with load < 100%, and `key_ptr`
/// must point to a valid element of the set's key type.
// KANI: proof_set_capacity_layout_and_cow_operations
pub(crate) unsafe fn set_probe(
    buf: *mut BufferHeader,
    meta: &SetMeta,
    key_ptr: *const u8,
) -> Result<usize, usize> {
    // SAFETY: `buf` is non-null and `cap` is a power of two >= 8.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let cap = unsafe { (*buf).cap };
    let mask = cap - 1;
    // SAFETY: Caller guarantees `key_ptr` is a valid key.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let hash = unsafe { (meta.ops.hash)(key_ptr, meta.seed0, meta.seed1) };
    let mut slot = (hash as usize) & mask;
    loop {
        // SAFETY: `slot < cap`.
        // KANI: proof_set_capacity_layout_and_cow_operations
        let state = unsafe { *set_state_ptr(buf, meta, slot) };
        if state == SLOT_EMPTY {
            return Err(slot);
        }
        // SAFETY: Slot is occupied so stored key is initialized.
        // KANI: proof_set_capacity_layout_and_cow_operations
        let existing_key = unsafe { set_key_ptr(buf, meta, slot) };
        // SAFETY: Both keys are valid.
        // KANI: proof_set_capacity_layout_and_cow_operations
        if unsafe { (meta.ops.eq)(existing_key, key_ptr) } {
            return Ok(slot);
        }
        slot = set_probe_next(slot, cap);
    }
}

/// Meta-parameterized in-place insertion kernel shared by `set_insert_owned_in_place`
/// and Kani proofs.
///
/// # Safety
/// `dst` must be exclusively owned with spare capacity matching `meta`; `key_bytes`
/// must hold one owned claim ready to be moved into `dst`.
// KANI: proof_set_capacity_layout_and_cow_operations
pub(crate) unsafe fn set_insert_with_meta(
    dst: *mut BufferHeader,
    meta: &SetMeta,
    key_bytes: *mut u8,
) {
    let ops = meta.ops;
    // SAFETY: `dst` has spare capacity and `key_bytes` is a valid key.
    // KANI: proof_set_capacity_layout_and_cow_operations
    match unsafe { set_probe(dst, meta, key_bytes) } {
        Ok(_) => {
            // Already present: release the redundant owned incoming key.
            if let Some(release_k) = ops.key.release {
                // SAFETY: `key_bytes` holds one redundant owned claim.
                // KANI: proof_set_capacity_layout_and_cow_operations
                unsafe {
                    release_k(key_bytes);
                }
            }
        }
        Err(slot) => {
            // SAFETY: `slot` is empty and within `cap`.
            // KANI: proof_set_capacity_layout_and_cow_operations
            unsafe {
                if ops.key.elem_size > 0 {
                    core::ptr::copy_nonoverlapping(
                        key_bytes,
                        set_key_ptr(dst, meta, slot),
                        ops.key.elem_size,
                    );
                }
                *set_state_ptr(dst, meta, slot) = SLOT_OCCUPIED;
                (*dst).len += 1;
            }
        }
    }
}

/// Inserts an owned `key_bytes` directly into an exclusively owned `dst` buffer
/// with spare load capacity.
///
/// # Safety
/// `dst` must be exclusively owned with spare capacity; `key_bytes` must hold
/// one owned claim ready to be moved into `dst`.
// KANI: proof_set_capacity_layout_and_cow_operations
pub(crate) unsafe fn set_insert_owned_in_place(dst: *mut BufferHeader, key_bytes: *mut u8) {
    // SAFETY: `dst` is a live `Set` buffer.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let meta = unsafe { *set_meta_ptr(dst) };
    // SAFETY: `dst` matches `meta` and has spare capacity.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe {
        set_insert_with_meta(dst, &meta, key_bytes);
    }
}

/// Collects pointers to all occupied elements in `buf` (unordered).
///
/// # Safety
/// `buf` must be null or a valid, live `Set` buffer.
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe fn set_elements(buf: *const BufferHeader) -> Vec<*const u8> {
    if buf.is_null() {
        return Vec::new();
    }
    let bh = buf.cast_mut();
    // SAFETY: Non-null `buf` is a live `Set` buffer.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let (len, cap, meta) = unsafe { ((*bh).len, (*bh).cap, *set_meta_ptr(bh)) };
    let mut out = Vec::with_capacity(len);
    for slot in 0..cap {
        // SAFETY: `slot < cap`.
        // KANI: proof_set_capacity_layout_and_cow_operations
        if unsafe { *set_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
            // SAFETY: Occupied slot holds an initialized key.
            // KANI: proof_set_capacity_layout_and_cow_operations
            out.push(unsafe { set_key_ptr(bh, &meta, slot).cast_const() });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// C ABI Exports (`finch_abi::symbols::RT_SET_*`)
// ---------------------------------------------------------------------------

/// Allocates a new empty CoW `Set` buffer sized for at least `cap` elements.
///
/// Returns `EMPTY_BUFFER_HANDLE` (`null`) when `cap == 0`.
///
/// # Safety
/// `ops` must be a valid non-null pointer to a [`SetOps`] table.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_new(cap: usize, ops: *const SetOps) -> *mut BufferHeader {
    if cap == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    if ops.is_null() {
        eprintln!("finch runtime trap: rt_set_new called with null SetOps");
        std::process::abort();
    }
    // SAFETY: Caller guarantees `ops` is valid.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let ops_val = unsafe { *ops };
    let buckets = capacity_for_elements(cap);
    alloc_set_buffer(buckets, ops_val, DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1)
}

/// Returns the number of elements in `buf` in O(1) time (`0` for null).
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Set` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_len(buf: *const BufferHeader) -> usize {
    // SAFETY: `buffer_len` safely handles null.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe { buffer_len(buf) }
}

/// Returns `true` if `key_ptr` is a member of `buf`. Never demotes `buf`.
///
/// # Safety
/// - `buf` must be null or a valid, live CoW `Set` `BufferHeader`.
/// - `key_ptr` must point to a valid readable key of the set's element type.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_contains(buf: *const BufferHeader, key_ptr: *const u8) -> bool {
    if buf.is_null() {
        return false;
    }
    let bh = buf.cast_mut();
    // SAFETY: Non-null `buf` is a live `Set` buffer.
    // KANI: proof_set_capacity_layout_and_cow_operations
    if unsafe { (*bh).len } == 0 {
        return false;
    }
    // SAFETY: `bh` has initialized `SetMeta`.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let meta = unsafe { *set_meta_ptr(bh) };
    // SAFETY: `bh` is live and `key_ptr` is a valid key.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe { set_probe(bh, &meta, key_ptr).is_ok() }
}

/// Inserts `key_ptr` into `buf` using Copy-on-Write semantics, consuming one
/// owned claim on `buf` and returning the resulting owned handle.
///
/// If `key_ptr` is already present in `buf`, returns `buf` untouched with zero
/// allocation or CoW copy!
///
/// # Safety
/// - `buf` must be null or a live owned `Set` handle (1 claim transferred).
/// - `key_ptr` must point to a valid readable element.
/// - `ops` must be a valid non-null pointer to [`SetOps`] matching `buf`.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_insert(
    buf: *mut BufferHeader,
    key_ptr: *const u8,
    ops: *const SetOps,
) -> *mut BufferHeader {
    if ops.is_null() {
        eprintln!("finch runtime trap: rt_set_insert called with null SetOps");
        std::process::abort();
    }
    // SAFETY: Caller guarantees `ops` is valid.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let ops_val = unsafe { *ops };

    // Fast path: if already present, return `buf` untouched (zero alloc/copy!).
    if !buf.is_null() {
        // SAFETY: `buf` is live and `key_ptr` is valid.
        // KANI: proof_set_capacity_layout_and_cow_operations
        let meta = unsafe { *set_meta_ptr(buf) };
        // SAFETY: `buf` is live and `key_ptr` is valid.
        // KANI: proof_set_capacity_layout_and_cow_operations
        if unsafe { (*buf).len > 0 && set_probe(buf, &meta, key_ptr).is_ok() } {
            return buf;
        }
    }

    // Copy & retain incoming key BEFORE modifying/resizing `buf`.
    // SAFETY: `ops_val.key` specifies valid layout parameters.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe {
        with_aligned_temp(ops_val.key.elem_size, ops_val.key.elem_align, |k_tmp| {
            if ops_val.key.elem_size > 0 {
                core::ptr::copy_nonoverlapping(key_ptr, k_tmp, ops_val.key.elem_size);
            }
            if let Some(retain_k) = ops_val.key.retain {
                retain_k(k_tmp);
            }

            if buf.is_null() {
                let new_buf =
                    alloc_set_buffer(MIN_SET_CAP, ops_val, DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1);
                set_insert_owned_in_place(new_buf, k_tmp);
                return new_buf;
            }

            let len = (*buf).len;
            let cap = (*buf).cap;
            let meta = *set_meta_ptr(buf);

            if try_demote_unique_cow_buffer(buf) {
                if !set_should_grow(len, cap) {
                    set_insert_owned_in_place(buf, k_tmp);
                    buf
                } else {
                    let new_cap = (cap * 2).max(MIN_SET_CAP);
                    let new_buf = alloc_set_buffer(new_cap, meta.ops, meta.seed0, meta.seed1);
                    for slot in 0..cap {
                        if *set_state_ptr(buf, &meta, slot) == SLOT_OCCUPIED {
                            let k = set_key_ptr(buf, &meta, slot);
                            set_insert_owned_in_place(new_buf, k);
                        }
                    }
                    set_insert_owned_in_place(new_buf, k_tmp);
                    set_free_storage_only(buf.cast::<ObjHeader>());
                    new_buf
                }
            } else {
                let needs_grow = set_should_grow(len, cap);
                let new_cap = if needs_grow {
                    (cap * 2).max(MIN_SET_CAP)
                } else {
                    cap
                };
                let new_buf = alloc_set_buffer(new_cap, meta.ops, meta.seed0, meta.seed1);
                for slot in 0..cap {
                    if *set_state_ptr(buf, &meta, slot) == SLOT_OCCUPIED {
                        let src_k = set_key_ptr(buf, &meta, slot);
                        with_aligned_temp(ops_val.key.elem_size, ops_val.key.elem_align, |ck| {
                            if ops_val.key.elem_size > 0 {
                                core::ptr::copy_nonoverlapping(src_k, ck, ops_val.key.elem_size);
                            }
                            if let Some(retain_k) = ops_val.key.retain {
                                retain_k(ck);
                            }
                            set_insert_owned_in_place(new_buf, ck);
                        });
                    }
                }
                set_insert_owned_in_place(new_buf, k_tmp);
                rt_rc_dec(buf.cast::<ObjHeader>());
                new_buf
            }
        })
    }
}

/// Pure backward-shift deletion kernel closing the hole at `found_slot` while
/// preserving linear-probing chains and decrementing `(*buf).len`.
///
/// # Safety
/// `buf` must be an exclusively owned live `Set` buffer with matching `meta`,
/// `found_slot < (*buf).cap` currently occupied, and `(*buf).len > 0`.
// KANI: proof_set_capacity_layout_and_cow_operations
pub(crate) unsafe fn set_backward_shift_remove(
    buf: *mut BufferHeader,
    meta: &SetMeta,
    found_slot: usize,
) {
    let ops = meta.ops;
    // SAFETY: `buf` is exclusively owned and `cap` is a power of two >= 8.
    // KANI: proof_set_capacity_layout_and_cow_operations
    unsafe {
        let cap = (*buf).cap;
        let len = (*buf).len;
        let mask = cap - 1;
        let mut hole = found_slot;
        let mut cur = (hole + 1) & mask;
        while *set_state_ptr(buf, meta, cur) == SLOT_OCCUPIED {
            let cur_key = set_key_ptr(buf, meta, cur);
            let home = ((ops.hash)(cur_key, meta.seed0, meta.seed1) as usize) & mask;
            let dist_cur = cur.wrapping_sub(home) & mask;
            let dist_hole = hole.wrapping_sub(home) & mask;
            if dist_hole < dist_cur {
                if ops.key.elem_size > 0 {
                    core::ptr::copy_nonoverlapping(
                        cur_key,
                        set_key_ptr(buf, meta, hole),
                        ops.key.elem_size,
                    );
                }
                *set_state_ptr(buf, meta, hole) = SLOT_OCCUPIED;
                hole = cur;
            }
            cur = (cur + 1) & mask;
        }
        *set_state_ptr(buf, meta, hole) = SLOT_EMPTY;
        (*buf).len = len - 1;
    }
}

/// Removes `key_ptr` from `buf` using Copy-on-Write semantics, consuming one
/// owned claim on `buf` and returning the replacement handle.
///
/// Removing a missing element leaves `buf` unchanged with zero allocation.
///
/// # Safety
/// - `buf` must be null or a live owned `Set` handle (1 claim transferred).
/// - `key_ptr` must point to a valid readable element.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_remove(
    buf: *mut BufferHeader,
    key_ptr: *const u8,
) -> *mut BufferHeader {
    if buf.is_null() {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: Non-null `buf` is a live `Set` buffer.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let (len, cap, meta) = unsafe { ((*buf).len, (*buf).cap, *set_meta_ptr(buf)) };
    if len == 0 {
        return buf;
    }

    // SAFETY: `buf` is live and `key_ptr` is valid.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let Ok(found_slot) = (unsafe { set_probe(buf, &meta, key_ptr) }) else {
        return buf;
    };

    let ops = meta.ops;

    // SAFETY: Caller transferred exclusive claim on `buf`.
    // KANI: proof_set_capacity_layout_and_cow_operations
    if unsafe { try_demote_unique_cow_buffer(buf) } {
        // SAFETY: Valid layout and `found_slot` is occupied.
        // KANI: proof_set_capacity_layout_and_cow_operations
        unsafe {
            with_aligned_temp(ops.key.elem_size, ops.key.elem_align, |old_k| {
                if ops.key.elem_size > 0 {
                    core::ptr::copy_nonoverlapping(
                        set_key_ptr(buf, &meta, found_slot),
                        old_k,
                        ops.key.elem_size,
                    );
                }

                set_backward_shift_remove(buf, &meta, found_slot);

                if let Some(release_k) = ops.key.release {
                    release_k(old_k);
                }
            });

            if (*buf).len == 0 {
                set_free_storage_only(buf.cast::<ObjHeader>());
                EMPTY_BUFFER_HANDLE
            } else {
                buf
            }
        }
    } else {
        if len == 1 {
            // SAFETY: Release caller's claim on old shared buffer.
            // KANI: proof_set_capacity_layout_and_cow_operations
            unsafe {
                rt_rc_dec(buf.cast::<ObjHeader>());
            }
            return EMPTY_BUFFER_HANDLE;
        }
        let new_cap = capacity_for_elements(len - 1);
        let new_buf = alloc_set_buffer(new_cap, ops, meta.seed0, meta.seed1);
        for slot in 0..cap {
            if slot == found_slot {
                continue;
            }
            // SAFETY: `slot < cap`.
            // KANI: proof_set_capacity_layout_and_cow_operations
            if unsafe { *set_state_ptr(buf, &meta, slot) } == SLOT_OCCUPIED {
                // SAFETY: Occupied slot holds an initialized key.
                // KANI: proof_set_capacity_layout_and_cow_operations
                unsafe {
                    let src_k = set_key_ptr(buf, &meta, slot);
                    with_aligned_temp(ops.key.elem_size, ops.key.elem_align, |ck| {
                        if ops.key.elem_size > 0 {
                            core::ptr::copy_nonoverlapping(src_k, ck, ops.key.elem_size);
                        }
                        if let Some(retain_k) = ops.key.retain {
                            retain_k(ck);
                        }
                        set_insert_owned_in_place(new_buf, ck);
                    });
                }
            }
        }
        // SAFETY: Release caller's claim on old shared buffer.
        // KANI: proof_set_capacity_layout_and_cow_operations
        unsafe {
            rt_rc_dec(buf.cast::<ObjHeader>());
        }
        new_buf
    }
}

/// Copies all elements of `buf` into a newly owned Finch `Array<T>`.
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Set` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_to_array(buf: *const BufferHeader) -> *mut BufferHeader {
    if buf.is_null() {
        return EMPTY_BUFFER_HANDLE;
    }
    let bh = buf.cast_mut();
    // SAFETY: Non-null `buf` is a live `Set` buffer.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let (len, cap, meta) = unsafe { ((*bh).len, (*bh).cap, *set_meta_ptr(bh)) };
    if len == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    let mut arr = EMPTY_BUFFER_HANDLE;
    for slot in 0..cap {
        // SAFETY: `slot < cap`.
        // KANI: proof_set_capacity_layout_and_cow_operations
        if unsafe { *set_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
            // SAFETY: Occupied slot holds a valid key matching `meta.ops.key`.
            // KANI: proof_set_capacity_layout_and_cow_operations
            unsafe {
                let kptr = set_key_ptr(bh, &meta, slot);
                arr = crate::collections::array::rt_array_push(arr, kptr, &meta.ops.key);
            }
        }
    }
    arr
}

/// Returns a newly owned `Set<T>` equal to `lhs ∪ rhs`. Borrows both operands.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same element type.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_union(
    lhs: *const BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    let mut out = EMPTY_BUFFER_HANDLE;
    for src in [lhs, rhs] {
        if src.is_null() {
            continue;
        }
        let bh = src.cast_mut();
        // SAFETY: Non-null `src` is a live `Set` buffer.
        // KANI: proof_set_capacity_layout_and_cow_operations
        let (cap, meta) = unsafe { ((*bh).cap, *set_meta_ptr(bh)) };
        for slot in 0..cap {
            // SAFETY: `slot < cap`.
            // KANI: proof_set_capacity_layout_and_cow_operations
            if unsafe { *set_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
                // SAFETY: Occupied slot holds a valid key matching `meta.ops`.
                // KANI: proof_set_capacity_layout_and_cow_operations
                unsafe {
                    let kptr = set_key_ptr(bh, &meta, slot);
                    out = rt_set_insert(out, kptr, &meta.ops);
                }
            }
        }
    }
    out
}

/// Returns a newly owned `Set<T>` equal to `lhs ∩ rhs`. Borrows both operands.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same element type.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_intersection(
    lhs: *const BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    if lhs.is_null() || rhs.is_null() {
        return EMPTY_BUFFER_HANDLE;
    }
    let bh = lhs.cast_mut();
    // SAFETY: Non-null `lhs` is a live `Set` buffer.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let (cap, meta) = unsafe { ((*bh).cap, *set_meta_ptr(bh)) };
    let mut out = EMPTY_BUFFER_HANDLE;
    for slot in 0..cap {
        // SAFETY: `slot < cap`.
        // KANI: proof_set_capacity_layout_and_cow_operations
        if unsafe { *set_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
            // SAFETY: Occupied slot holds a valid key matching `meta.ops`.
            // KANI: proof_set_capacity_layout_and_cow_operations
            unsafe {
                let kptr = set_key_ptr(bh, &meta, slot);
                if rt_set_contains(rhs, kptr) {
                    out = rt_set_insert(out, kptr, &meta.ops);
                }
            }
        }
    }
    out
}

/// Returns a newly owned `Set<T>` equal to `lhs \ rhs`. Borrows both operands.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same element type.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_subtracting(
    lhs: *const BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    if lhs.is_null() {
        return EMPTY_BUFFER_HANDLE;
    }
    let bh = lhs.cast_mut();
    // SAFETY: Non-null `lhs` is a live `Set` buffer.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let (cap, meta) = unsafe { ((*bh).cap, *set_meta_ptr(bh)) };
    let mut out = EMPTY_BUFFER_HANDLE;
    for slot in 0..cap {
        // SAFETY: `slot < cap`.
        // KANI: proof_set_capacity_layout_and_cow_operations
        if unsafe { *set_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
            // SAFETY: Occupied slot holds a valid key matching `meta.ops`.
            // KANI: proof_set_capacity_layout_and_cow_operations
            unsafe {
                let kptr = set_key_ptr(bh, &meta, slot);
                if !rt_set_contains(rhs, kptr) {
                    out = rt_set_insert(out, kptr, &meta.ops);
                }
            }
        }
    }
    out
}

/// Returns a newly owned `Set<T>` equal to `(lhs \ rhs) ∪ (rhs \ lhs)`. Borrows both operands.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same element type.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_symmetric_difference(
    lhs: *const BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    let mut out = EMPTY_BUFFER_HANDLE;
    for (src, other) in [(lhs, rhs), (rhs, lhs)] {
        if src.is_null() {
            continue;
        }
        let bh = src.cast_mut();
        // SAFETY: Non-null `src` is a live `Set` buffer.
        // KANI: proof_set_capacity_layout_and_cow_operations
        let (cap, meta) = unsafe { ((*bh).cap, *set_meta_ptr(bh)) };
        for slot in 0..cap {
            // SAFETY: `slot < cap`.
            // KANI: proof_set_capacity_layout_and_cow_operations
            if unsafe { *set_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
                // SAFETY: Occupied slot holds a valid key matching `meta.ops`.
                // KANI: proof_set_capacity_layout_and_cow_operations
                unsafe {
                    let kptr = set_key_ptr(bh, &meta, slot);
                    if !rt_set_contains(other, kptr) {
                        out = rt_set_insert(out, kptr, &meta.ops);
                    }
                }
            }
        }
    }
    out
}

/// Returns `true` if every element of `lhs` is contained in `rhs`.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same element type.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_is_subset(
    lhs: *const BufferHeader,
    rhs: *const BufferHeader,
) -> bool {
    if lhs.is_null() {
        return true;
    }
    let bh = lhs.cast_mut();
    // SAFETY: Non-null `lhs` is a live `Set` buffer.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let (len, cap, meta) = unsafe { ((*bh).len, (*bh).cap, *set_meta_ptr(bh)) };
    if len == 0 {
        return true;
    }
    // SAFETY: `buffer_len` safely handles null `rhs`.
    // KANI: proof_set_capacity_layout_and_cow_operations
    if len > unsafe { buffer_len(rhs) } {
        return false;
    }
    for slot in 0..cap {
        // SAFETY: `slot < cap`.
        // KANI: proof_set_capacity_layout_and_cow_operations
        if unsafe { *set_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
            // SAFETY: Occupied slot holds a valid key.
            // KANI: proof_set_capacity_layout_and_cow_operations
            let kptr = unsafe { set_key_ptr(bh, &meta, slot) };
            // SAFETY: `rhs` and `kptr` are valid.
            // KANI: proof_set_capacity_layout_and_cow_operations
            if !unsafe { rt_set_contains(rhs, kptr) } {
                return false;
            }
        }
    }
    true
}

/// Returns `true` if `lhs` and `rhs` share no common elements.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same element type.
#[unsafe(no_mangle)]
// KANI: proof_set_capacity_layout_and_cow_operations
pub unsafe extern "C" fn rt_set_is_disjoint(
    lhs: *const BufferHeader,
    rhs: *const BufferHeader,
) -> bool {
    if lhs.is_null() || rhs.is_null() {
        return true;
    }
    let bh = lhs.cast_mut();
    // SAFETY: Non-null `lhs` is a live `Set` buffer.
    // KANI: proof_set_capacity_layout_and_cow_operations
    let (cap, meta) = unsafe { ((*bh).cap, *set_meta_ptr(bh)) };
    for slot in 0..cap {
        // SAFETY: `slot < cap`.
        // KANI: proof_set_capacity_layout_and_cow_operations
        if unsafe { *set_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
            // SAFETY: Occupied slot holds a valid key.
            // KANI: proof_set_capacity_layout_and_cow_operations
            let kptr = unsafe { set_key_ptr(bh, &meta, slot) };
            // SAFETY: `rhs` and `kptr` are valid.
            // KANI: proof_set_capacity_layout_and_cow_operations
            if unsafe { rt_set_contains(rhs, kptr) } {
                return false;
            }
        }
    }
    true
}
