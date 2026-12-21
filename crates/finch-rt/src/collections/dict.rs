//! Open-addressed Copy-on-Write `Dictionary<K, V>` (`guide/src/basics.md`,
//! `guide/src/stdlib/intro.md#value-vs-reference-semantics`, `guide/src/stdlib/intro.md#value-vs-reference-semantics`).
//!
//! Layout:
//! - Empty dictionary is represented by `EMPTY_BUFFER_HANDLE` (`null`).
//! - Non-empty / pre-allocated dictionaries use a single heap allocation:
//!   - `BufferHeader` at offset 0 (`len` = live entries, `cap` = power-of-two bucket count).
//!   - `DictMeta` immediately after `BufferHeader`.
//!   - `states: [u8; cap]` (`0 = Empty`, `1 = Occupied`).
//!   - `keys: [K; cap]` aligned to `ops.key.elem_align`.
//!   - `vals: [V; cap]` aligned to `ops.val.elem_align`.
//! - Uses linear probing with backward-shift deletion (no tombstones).
//! - `rt_dict_get` returns `bool` presence + writes owned `V` to `out_val`,
//!   preserving `Dictionary<K, V?>` distinction between `.some(nil)` and `.none`.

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
use crate::collections::array::{
    ElemOps, array_elem_ops_copy, array_elem_ops_string, with_aligned_temp,
};
use crate::collections::string::{rt_string_eq, rt_string_hash, siphash_1_3};

/// Unique static `TypeDesc::type_id` for CoW `Dictionary` buffers.
pub const DICT_TYPE_ID: u64 = 0x4649_4E43_485F_4449; // "FINCH_DI"

const SLOT_EMPTY: u8 = 0;
const SLOT_OCCUPIED: u8 = 1;
const MIN_DICT_CAP: usize = 8;

/// Default deterministic SipHash seeds for runtime hash tables.
pub const DEFAULT_HASH_SEED0: u64 = 0x0706_0504_0302_0100;
pub const DEFAULT_HASH_SEED1: u64 = 0x0f0e_0d0c_0b0a_0908;

pub use finch_abi::collections::{DictOps, KeyEqFn, KeyHashFn};

/// # Safety
/// `key_ptr` must point to a readable `*const BufferHeader` Finch `String` handle.
// KANI: proof_dict_cow_insert_get_and_remove
unsafe extern "C" fn string_key_hash(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `*const BufferHeader`.
    // KANI: proof_dict_cow_insert_get_and_remove
    let handle = unsafe { core::ptr::read(key_ptr.cast::<*const BufferHeader>()) };
    // SAFETY: `handle` is null or a valid Finch `String` buffer.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { rt_string_hash(handle, seed0, seed1) }
}

/// # Safety
/// `lhs` and `rhs` must each point to a readable `*const BufferHeader` Finch `String` handle.
// KANI: proof_dict_cow_insert_get_and_remove
unsafe extern "C" fn string_key_eq(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `*const BufferHeader`.
    // KANI: proof_dict_cow_insert_get_and_remove
    let a = unsafe { core::ptr::read(lhs.cast::<*const BufferHeader>()) };
    // SAFETY: Caller guarantees `rhs` points to a readable `*const BufferHeader`.
    // KANI: proof_dict_cow_insert_get_and_remove
    let b = unsafe { core::ptr::read(rhs.cast::<*const BufferHeader>()) };
    // SAFETY: Both handles are null or valid Finch `String` buffers.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { rt_string_eq(a, b) }
}

/// # Safety
/// `key_ptr` must point to a readable `i64`.
// KANI: proof_dict_cow_insert_get_and_remove
unsafe extern "C" fn i64_key_hash(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `i64`.
    // KANI: proof_dict_cow_insert_get_and_remove
    let v = unsafe { core::ptr::read(key_ptr.cast::<i64>()) };
    siphash_1_3(&v.to_le_bytes(), seed0, seed1)
}

/// # Safety
/// `lhs` and `rhs` must each point to a readable `i64`.
// KANI: proof_dict_cow_insert_get_and_remove
unsafe extern "C" fn i64_key_eq(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `i64`s.
    // KANI: proof_dict_cow_insert_get_and_remove
    let a = unsafe { core::ptr::read(lhs.cast::<i64>()) };
    // SAFETY: Caller guarantees `rhs` points to a readable `i64`.
    // KANI: proof_dict_cow_insert_get_and_remove
    let b = unsafe { core::ptr::read(rhs.cast::<i64>()) };
    a == b
}

/// Convenience [`DictOps`] for Finch `String` keys (exact UTF-8 byte hash/eq)
/// paired with arbitrary value [`ElemOps`].
pub const fn dict_ops_string_key(val: ElemOps) -> DictOps {
    DictOps {
        key: array_elem_ops_string(),
        val,
        hash: string_key_hash,
        eq: string_key_eq,
    }
}

/// Convenience [`DictOps`] for `i64` keys paired with arbitrary value [`ElemOps`].
pub const fn dict_ops_i64_key(val: ElemOps) -> DictOps {
    DictOps {
        key: array_elem_ops_copy::<i64>(),
        val,
        hash: i64_key_hash,
        eq: i64_key_eq,
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct DictMeta {
    pub(crate) ops: DictOps,
    pub(crate) seed0: u64,
    pub(crate) seed1: u64,
    pub(crate) states_offset: usize,
    pub(crate) keys_offset: usize,
    pub(crate) vals_offset: usize,
    pub(crate) total_alloc_size: usize,
    pub(crate) alloc_align: usize,
}

const DICT_META_OFFSET: usize = BUFFER_HEADER_SIZE;
const DICT_PREFIX_SIZE: usize = DICT_META_OFFSET + core::mem::size_of::<DictMeta>();

/// Checked power-of-two bucket count keeping load factor `<= 75%`
/// (`cap >= ceil(entries * 4 / 3)` and `cap >= MIN_DICT_CAP`).
///
/// Returns `None` when `entries` is so large that no `usize` power of two can
/// satisfy `entries <= (cap >> 2) * 3`, preventing silent bucket-count truncation
/// or `next_power_of_two()` overflow.
pub(crate) fn checked_capacity_for_entries(entries: usize) -> Option<usize> {
    let min_buckets = entries.checked_mul(4)?.checked_add(2)? / 3;
    min_buckets.max(MIN_DICT_CAP).checked_next_power_of_two()
}

pub(crate) fn capacity_for_entries(entries: usize) -> usize {
    checked_capacity_for_entries(entries).unwrap_or_else(|| {
        eprintln!("finch runtime trap: dict capacity overflow");
        std::process::abort();
    })
}

/// Returns `true` when inserting a new entry into a power-of-two `cap` table
/// with `len` live entries requires growing to keep load factor strictly `< 75%`
/// and guarantee at least one `SLOT_EMPTY` probe terminator (`len < cap`).
#[inline]
pub(crate) const fn dict_should_grow(len: usize, cap: usize) -> bool {
    len >= (cap >> 2) * 3
}

/// Advances a linear-probing slot index modulo power-of-two `cap`.
#[inline]
pub(crate) const fn dict_probe_next(slot: usize, cap: usize) -> usize {
    (slot + 1) & (cap - 1)
}

pub(crate) fn compute_dict_layout(
    cap: usize,
    ops: DictOps,
) -> Option<(usize, usize, usize, Layout)> {
    assert!(cap.is_power_of_two() && cap >= MIN_DICT_CAP);
    assert!(ops.key.elem_align != 0 && ops.key.elem_align.is_power_of_two());
    assert!(ops.val.elem_align != 0 && ops.val.elem_align.is_power_of_two());

    let alloc_align = core::mem::align_of::<BufferHeader>()
        .max(ops.key.elem_align)
        .max(ops.val.elem_align);

    let states_offset = DICT_PREFIX_SIZE;
    let after_states = states_offset.checked_add(cap)?;
    let keys_offset = aligned_payload_offset(after_states, ops.key.elem_align);
    let keys_bytes = cap.checked_mul(ops.key.elem_size)?;
    let after_keys = keys_offset.checked_add(keys_bytes)?;
    let vals_offset = aligned_payload_offset(after_keys, ops.val.elem_align);
    let vals_bytes = cap.checked_mul(ops.val.elem_size)?;
    let total_size = vals_offset.checked_add(vals_bytes)?;

    let layout = Layout::from_size_align(total_size, alloc_align).ok()?;
    Some((states_offset, keys_offset, vals_offset, layout))
}

/// # Safety
/// `buf` must point to a valid non-null `Dict` buffer allocation.
#[inline]
// KANI: proof_dict_cow_insert_get_and_remove
pub(crate) unsafe fn dict_meta_ptr(buf: *mut BufferHeader) -> *mut DictMeta {
    // SAFETY: `DictMeta` is placed at `BUFFER_HEADER_SIZE` (40), 8-byte aligned.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { buf.cast::<u8>().add(DICT_META_OFFSET).cast::<DictMeta>() }
}

/// # Safety
/// `buf` must be a valid `Dict` buffer with matching `meta` and `slot < (*buf).cap`.
#[inline]
// KANI: proof_dict_cow_insert_get_and_remove
pub(crate) unsafe fn dict_state_ptr(
    buf: *mut BufferHeader,
    meta: &DictMeta,
    slot: usize,
) -> *mut u8 {
    // SAFETY: `slot < cap`, and `states` occupies `states_offset..states_offset + cap`.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { buf.cast::<u8>().add(meta.states_offset + slot) }
}

/// # Safety
/// `buf` must be a valid `Dict` buffer with matching `meta` and `slot < (*buf).cap`.
#[inline]
// KANI: proof_dict_cow_insert_get_and_remove
pub(crate) unsafe fn dict_key_ptr(buf: *mut BufferHeader, meta: &DictMeta, slot: usize) -> *mut u8 {
    // SAFETY: `slot < cap` within aligned `keys` region.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe {
        buf.cast::<u8>()
            .add(meta.keys_offset + slot * meta.ops.key.elem_size)
    }
}

/// # Safety
/// `buf` must be a valid `Dict` buffer with matching `meta` and `slot < (*buf).cap`.
#[inline]
// KANI: proof_dict_cow_insert_get_and_remove
pub(crate) unsafe fn dict_val_ptr(buf: *mut BufferHeader, meta: &DictMeta, slot: usize) -> *mut u8 {
    // SAFETY: `slot < cap` within aligned `vals` region.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe {
        buf.cast::<u8>()
            .add(meta.vals_offset + slot * meta.ops.val.elem_size)
    }
}

/// # Safety
/// `obj` must be a valid `Dict` buffer whose entries have already been moved or released.
// KANI: proof_dict_cow_insert_get_and_remove
pub(crate) unsafe fn dict_free_storage_only(obj: *mut ObjHeader) {
    if obj.is_null() {
        return;
    }
    let bh = obj.cast::<BufferHeader>();
    // SAFETY: `bh` points to a valid `Dict` buffer with initialized `DictMeta`.
    // KANI: proof_dict_cow_insert_get_and_remove
    let meta = unsafe { *dict_meta_ptr(bh) };
    let Ok(layout) = Layout::from_size_align(meta.total_alloc_size, meta.alloc_align) else {
        eprintln!("finch runtime trap: corrupted dict layout metadata");
        std::process::abort();
    };
    record_deallocation();
    // SAFETY: `bh` was allocated with `layout` via the global allocator.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe {
        dealloc(obj.cast::<u8>(), layout);
    }
}

extern "C" fn dict_destroy_and_dealloc(payload: *mut u8) {
    if payload.is_null() {
        return;
    }
    let bh = payload.cast::<BufferHeader>();
    // SAFETY: `payload_offset == 0`, so `bh` is the valid `BufferHeader` base.
    // KANI: proof_dict_cow_insert_get_and_remove
    let (cap, meta) = unsafe { ((*bh).cap, *dict_meta_ptr(bh)) };
    for slot in 0..cap {
        // SAFETY: `slot < cap`.
        // KANI: proof_dict_cow_insert_get_and_remove
        let state = unsafe { *dict_state_ptr(bh, &meta, slot) };
        if state == SLOT_OCCUPIED {
            if let Some(release_k) = meta.ops.key.release {
                // SAFETY: Slot is occupied so key is initialized.
                // KANI: proof_dict_cow_insert_get_and_remove
                let k = unsafe { dict_key_ptr(bh, &meta, slot) };
                // SAFETY: Release owned key once.
                // KANI: proof_dict_cow_insert_get_and_remove
                unsafe {
                    release_k(k);
                }
            }
            if let Some(release_v) = meta.ops.val.release {
                // SAFETY: Slot is occupied so value is initialized.
                // KANI: proof_dict_cow_insert_get_and_remove
                let v = unsafe { dict_val_ptr(bh, &meta, slot) };
                // SAFETY: Release owned value once.
                // KANI: proof_dict_cow_insert_get_and_remove
                unsafe {
                    release_v(v);
                }
            }
        }
    }
    // SAFETY: All occupied entries released; free raw storage.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe {
        dict_free_storage_only(payload.cast::<ObjHeader>());
    }
}

extern "C" fn dict_visit_strong(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    if payload.is_null() {
        return;
    }
    let bh = payload.cast::<BufferHeader>();
    // SAFETY: `payload_offset == 0`, so `bh` is a valid live `Dict` buffer.
    // KANI: proof_dict_cow_insert_get_and_remove
    let (cap, meta) = unsafe { ((*bh).cap, *dict_meta_ptr(bh)) };
    for slot in 0..cap {
        // SAFETY: `slot < cap`.
        // KANI: proof_dict_cow_insert_get_and_remove
        if unsafe { *dict_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
            if let Some(visit_k) = meta.ops.key.visit_strong {
                // SAFETY: Slot is occupied so key is initialized.
                // KANI: proof_dict_cow_insert_get_and_remove
                let k = unsafe { dict_key_ptr(bh, &meta, slot) };
                // SAFETY: Visit strong key child.
                // KANI: proof_dict_cow_insert_get_and_remove
                unsafe {
                    visit_k(k, cb, ctx);
                }
            }
            if let Some(visit_v) = meta.ops.val.visit_strong {
                // SAFETY: Slot is occupied so value is initialized.
                // KANI: proof_dict_cow_insert_get_and_remove
                let v = unsafe { dict_val_ptr(bh, &meta, slot) };
                // SAFETY: Visit strong value child.
                // KANI: proof_dict_cow_insert_get_and_remove
                unsafe {
                    visit_v(v, cb, ctx);
                }
            }
        }
    }
}

/// Descriptor for shareable, acyclic CoW `Dictionary` buffers.
pub static DICT_TYPE_DESC: TypeDesc = TypeDesc {
    type_id: DICT_TYPE_ID,
    size: DICT_PREFIX_SIZE,
    align: core::mem::align_of::<BufferHeader>(),
    payload_offset: 0,
    flags: TypeFlags::SHAREABLE.union(TypeFlags::VARIABLE_SIZE),
    drop_hook: None,
    destroy_fields: Some(dict_destroy_and_dealloc),
    visit_strong: Some(dict_visit_strong),
    promote_children: None,
};

static DICT_CYCLIC_DESC: TypeDesc = TypeDesc {
    flags: CYCLIC_FLAGS,
    ..DICT_TYPE_DESC
};

static DESCRIPTORS: BufferDescriptors = BufferDescriptors::new(&DICT_TYPE_DESC, &DICT_CYCLIC_DESC);

fn ensure_dict_free_hook_registered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        register_variable_storage_free_hook(DICT_TYPE_ID, dict_free_storage_only);
    });
}

/// Pure `Once`-free raw allocation kernel for a `Local(1)` dictionary buffer.
pub(crate) fn alloc_dict_buffer_raw(
    cap: usize,
    ops: DictOps,
    seed0: u64,
    seed1: u64,
) -> *mut BufferHeader {
    let Some((states_offset, keys_offset, vals_offset, layout)) = compute_dict_layout(cap, ops)
    else {
        eprintln!("finch runtime trap: dict allocation size overflow");
        std::process::abort();
    };
    // SAFETY: `layout.size() > 0` and alignment is a valid power of two.
    // KANI: proof_dict_cow_insert_get_and_remove
    let raw = unsafe { alloc(layout) };
    if raw.is_null() {
        handle_alloc_error(layout);
    }
    let bh = raw.cast::<BufferHeader>();
    // SAFETY: `bh` is aligned and large enough for header, meta, and `cap` state bytes.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe {
        bh.write(BufferHeader::new_local(
            DESCRIPTORS.select(ops.key.ownership.pair(ops.val.ownership)),
            0,
            cap,
        ));
        dict_meta_ptr(bh).write(DictMeta {
            ops,
            seed0,
            seed1,
            states_offset,
            keys_offset,
            vals_offset,
            total_alloc_size: layout.size(),
            alloc_align: layout.align(),
        });
        core::ptr::write_bytes(raw.add(states_offset), SLOT_EMPTY, cap);
    }
    record_allocation();
    bh
}

fn alloc_dict_buffer(cap: usize, ops: DictOps, seed0: u64, seed1: u64) -> *mut BufferHeader {
    ensure_dict_free_hook_registered();
    alloc_dict_buffer_raw(cap, ops, seed0, seed1)
}

/// Probes `buf` for `key_ptr`, returning `Ok(existing_slot)` if found or
/// `Err(empty_slot)` for the first empty slot along the probe chain.
///
/// # Safety
/// `buf` must be a non-null, live `Dict` buffer with load < 100%, and `key_ptr`
/// must point to a valid key of the dictionary's key type.
// KANI: proof_dict_cow_insert_get_and_remove
pub(crate) unsafe fn dict_probe(
    buf: *mut BufferHeader,
    meta: &DictMeta,
    key_ptr: *const u8,
) -> Result<usize, usize> {
    // SAFETY: `buf` is non-null and `cap` is a power of two >= 8.
    // KANI: proof_dict_cow_insert_get_and_remove
    let cap = unsafe { (*buf).cap };
    let mask = cap - 1;
    // SAFETY: Caller guarantees `key_ptr` is a valid key.
    // KANI: proof_dict_cow_insert_get_and_remove
    let hash = unsafe { (meta.ops.hash)(key_ptr, meta.seed0, meta.seed1) };
    let mut slot = (hash as usize) & mask;
    loop {
        // SAFETY: `slot < cap`.
        // KANI: proof_dict_cow_insert_get_and_remove
        let state = unsafe { *dict_state_ptr(buf, meta, slot) };
        if state == SLOT_EMPTY {
            return Err(slot);
        }
        // SAFETY: Slot is occupied so stored key is initialized.
        // KANI: proof_dict_cow_insert_get_and_remove
        let existing_key = unsafe { dict_key_ptr(buf, meta, slot) };
        // SAFETY: Both `existing_key` and `key_ptr` are valid keys.
        // KANI: proof_dict_cow_insert_get_and_remove
        if unsafe { (meta.ops.eq)(existing_key, key_ptr) } {
            return Ok(slot);
        }
        slot = dict_probe_next(slot, cap);
    }
}

/// Meta-parameterized in-place insertion kernel shared by `dict_insert_owned_in_place`
/// and Kani proofs.
///
/// # Safety
/// `dst` must be exclusively owned with spare capacity matching `meta`; `key_bytes`
/// and `val_bytes` must each hold one owned claim ready to be moved into `dst`.
// KANI: proof_dict_cow_insert_get_and_remove
pub(crate) unsafe fn dict_insert_with_meta(
    dst: *mut BufferHeader,
    meta: &DictMeta,
    key_bytes: *mut u8,
    val_bytes: *mut u8,
) {
    let ops = meta.ops;
    // SAFETY: `dst` has spare capacity and `key_bytes` is a valid key.
    // KANI: proof_dict_cow_insert_get_and_remove
    match unsafe { dict_probe(dst, meta, key_bytes) } {
        Ok(slot) => {
            // Existing key: strict replacement order (install new value before releasing old).
            // SAFETY: `slot` is occupied.
            // KANI: proof_dict_cow_insert_get_and_remove
            let val_slot = unsafe { dict_val_ptr(dst, meta, slot) };
            // SAFETY: Valid value layout.
            // KANI: proof_dict_cow_insert_get_and_remove
            unsafe {
                with_aligned_temp(ops.val.elem_size, ops.val.elem_align, |old_val_tmp| {
                    if ops.val.elem_size > 0 {
                        core::ptr::copy_nonoverlapping(val_slot, old_val_tmp, ops.val.elem_size);
                        core::ptr::copy_nonoverlapping(val_bytes, val_slot, ops.val.elem_size);
                    }
                    // Release displaced old value and redundant incoming key AFTER write.
                    if let Some(release_k) = ops.key.release {
                        release_k(key_bytes);
                    }
                    if let Some(release_v) = ops.val.release {
                        release_v(old_val_tmp);
                    }
                });
            }
        }
        Err(slot) => {
            // New key: move owned bytes into empty slot and increment `len`.
            // SAFETY: `slot` is empty and within `cap`.
            // KANI: proof_dict_cow_insert_get_and_remove
            unsafe {
                if ops.key.elem_size > 0 {
                    core::ptr::copy_nonoverlapping(
                        key_bytes,
                        dict_key_ptr(dst, meta, slot),
                        ops.key.elem_size,
                    );
                }
                if ops.val.elem_size > 0 {
                    core::ptr::copy_nonoverlapping(
                        val_bytes,
                        dict_val_ptr(dst, meta, slot),
                        ops.val.elem_size,
                    );
                }
                *dict_state_ptr(dst, meta, slot) = SLOT_OCCUPIED;
                (*dst).len += 1;
            }
        }
    }
}

/// Inserts an owned `(key_bytes, val_bytes)` pair directly into an exclusively
/// owned `dst` buffer that is guaranteed to have spare load capacity.
///
/// If `key_bytes` already exists, follows strict replacement order: replaces
/// the value, then releases the incoming duplicate key and the displaced old value.
///
/// # Safety
/// `dst` must be exclusively owned with spare capacity; `key_bytes` and
/// `val_bytes` must each hold one owned claim ready to be moved into `dst`.
// KANI: proof_dict_cow_insert_get_and_remove
pub(crate) unsafe fn dict_insert_owned_in_place(
    dst: *mut BufferHeader,
    key_bytes: *mut u8,
    val_bytes: *mut u8,
) {
    // SAFETY: `dst` is a live `Dict` buffer.
    // KANI: proof_dict_cow_insert_get_and_remove
    let meta = unsafe { *dict_meta_ptr(dst) };
    // SAFETY: `dst` matches `meta` and has spare capacity.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe {
        dict_insert_with_meta(dst, &meta, key_bytes, val_bytes);
    }
}

/// Collects raw `(key_ptr, val_ptr)` pairs for all occupied entries in `buf`
/// (unordered, `guide/src/strings-and-collections.md#make-ordering-explicit`).
///
/// # Safety
/// `buf` must be null or a valid, live `Dict` buffer whose entries stay alive
/// for the lifetime of the returned pointers.
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe fn dict_entries(buf: *const BufferHeader) -> Vec<(*const u8, *const u8)> {
    if buf.is_null() {
        return Vec::new();
    }
    let bh = buf.cast_mut();
    // SAFETY: Non-null `buf` is a valid live `Dict` buffer.
    // KANI: proof_dict_cow_insert_get_and_remove
    let (len, cap, meta) = unsafe { ((*bh).len, (*bh).cap, *dict_meta_ptr(bh)) };
    let mut out = Vec::with_capacity(len);
    for slot in 0..cap {
        // SAFETY: `slot < cap`.
        // KANI: proof_dict_cow_insert_get_and_remove
        if unsafe { *dict_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
            // SAFETY: Occupied slot holds initialized key & value.
            // KANI: proof_dict_cow_insert_get_and_remove
            let k = unsafe { dict_key_ptr(bh, &meta, slot).cast_const() };
            // SAFETY: Occupied slot holds initialized key & value.
            // KANI: proof_dict_cow_insert_get_and_remove
            let v = unsafe { dict_val_ptr(bh, &meta, slot).cast_const() };
            out.push((k, v));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// C ABI Exports (`finch_abi::symbols::RT_DICT_*`)
// ---------------------------------------------------------------------------

/// Allocates a new empty CoW `Dictionary` buffer sized for at least `cap` entries.
///
/// Returns `EMPTY_BUFFER_HANDLE` (`null`) when `cap == 0`.
///
/// # Safety
/// `ops` must be a valid non-null pointer to a [`DictOps`] table.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_dict_new(cap: usize, ops: *const DictOps) -> *mut BufferHeader {
    if cap == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    if ops.is_null() {
        eprintln!("finch runtime trap: rt_dict_new called with null DictOps");
        std::process::abort();
    }
    // SAFETY: Caller guarantees `ops` is non-null and valid.
    // KANI: proof_dict_cow_insert_get_and_remove
    let ops_val = unsafe { *ops };
    let buckets = capacity_for_entries(cap);
    alloc_dict_buffer(buckets, ops_val, DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1)
}

/// Returns the number of key-value entries in `buf` in O(1) time (`0` for null).
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Dictionary` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_dict_len(buf: *const BufferHeader) -> usize {
    // SAFETY: `buffer_len` safely handles null.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { buffer_len(buf) }
}

/// Meta-parameterized lookup kernel shared by `rt_dict_get` and Kani proofs.
///
/// # Safety
/// - `bh` must be a live non-null `Dict` buffer matching `meta`.
/// - `key_ptr` must be a valid readable key; if `out_val` is non-null, it must be writable.
// KANI: proof_dict_cow_insert_get_and_remove
pub(crate) unsafe fn dict_get_with_meta(
    bh: *mut BufferHeader,
    meta: &DictMeta,
    key_ptr: *const u8,
    out_val: *mut u8,
) -> bool {
    // SAFETY: `bh` is live and `key_ptr` is a valid key.
    // KANI: proof_dict_cow_insert_get_and_remove
    match unsafe { dict_probe(bh, meta, key_ptr) } {
        Ok(slot) => {
            if !out_val.is_null() {
                // SAFETY: `slot` is occupied.
                // KANI: proof_dict_cow_insert_get_and_remove
                let src = unsafe { dict_val_ptr(bh, meta, slot) };
                if meta.ops.val.elem_size > 0 {
                    // SAFETY: Caller guarantees `out_val` is writable.
                    // KANI: proof_dict_cow_insert_get_and_remove
                    unsafe {
                        core::ptr::copy_nonoverlapping(src, out_val, meta.ops.val.elem_size);
                    }
                }
                if let Some(retain_v) = meta.ops.val.retain {
                    // SAFETY: Acquire caller's claim on copied value.
                    // KANI: proof_dict_cow_insert_get_and_remove
                    unsafe {
                        retain_v(out_val);
                    }
                }
            }
            true
        }
        Err(_) => false,
    }
}

/// Looks up `key_ptr` in `buf`.
///
/// Returns `true` and copies + retains the associated value into `out_val` when
/// the key is present (preserving `.some(nil)` for optional value types `V?`).
/// Returns `false` when the key is absent (`.none`). Never demotes `buf`.
///
/// # Safety
/// - `buf` must be null or a valid, live CoW `Dictionary` `BufferHeader`.
/// - `key_ptr` must point to a valid readable key of the dictionary's key type.
/// - If `out_val` is non-null, it must be writable for `val.elem_size` bytes
///   aligned to `val.elem_align`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_dict_get(
    buf: *const BufferHeader,
    key_ptr: *const u8,
    out_val: *mut u8,
) -> bool {
    if buf.is_null() {
        return false;
    }
    let bh = buf.cast_mut();
    // SAFETY: Non-null `buf` is a live `Dict` buffer.
    // KANI: proof_dict_cow_insert_get_and_remove
    if unsafe { (*bh).len } == 0 {
        return false;
    }
    // SAFETY: `bh` has initialized `DictMeta`.
    // KANI: proof_dict_cow_insert_get_and_remove
    let meta = unsafe { *dict_meta_ptr(bh) };
    // SAFETY: `bh` matches `meta` and `key_ptr`/`out_val` satisfy caller contract.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { dict_get_with_meta(bh, &meta, key_ptr, out_val) }
}

/// Inserts or replaces `(key_ptr, val_ptr)` in `buf` using Copy-on-Write
/// semantics, consuming one owned claim on `buf` and returning the resulting
/// owned handle.
///
/// # Safety
/// - `buf` must be null or a live owned `Dictionary` handle (1 claim transferred).
/// - `key_ptr` and `val_ptr` must point to valid readable key and value bytes.
/// - `ops` must be a valid non-null pointer to [`DictOps`] matching `buf`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_dict_insert(
    buf: *mut BufferHeader,
    key_ptr: *const u8,
    val_ptr: *const u8,
    ops: *const DictOps,
) -> *mut BufferHeader {
    if ops.is_null() {
        eprintln!("finch runtime trap: rt_dict_insert called with null DictOps");
        std::process::abort();
    }
    // SAFETY: Caller guarantees `ops` is non-null and valid.
    // KANI: proof_dict_cow_insert_get_and_remove
    let ops_val = unsafe { *ops };

    // Copy & retain incoming key and value BEFORE mutating/resizing `buf`.
    // SAFETY: `ops_val` specifies valid key & value layouts.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe {
        with_aligned_temp(ops_val.key.elem_size, ops_val.key.elem_align, |k_tmp| {
            if ops_val.key.elem_size > 0 {
                core::ptr::copy_nonoverlapping(key_ptr, k_tmp, ops_val.key.elem_size);
            }
            if let Some(retain_k) = ops_val.key.retain {
                retain_k(k_tmp);
            }

            with_aligned_temp(ops_val.val.elem_size, ops_val.val.elem_align, |v_tmp| {
                if ops_val.val.elem_size > 0 {
                    core::ptr::copy_nonoverlapping(val_ptr, v_tmp, ops_val.val.elem_size);
                }
                if let Some(retain_v) = ops_val.val.retain {
                    retain_v(v_tmp);
                }

                if buf.is_null() {
                    let new_buf = alloc_dict_buffer(
                        MIN_DICT_CAP,
                        ops_val,
                        DEFAULT_HASH_SEED0,
                        DEFAULT_HASH_SEED1,
                    );
                    dict_insert_owned_in_place(new_buf, k_tmp, v_tmp);
                    return new_buf;
                }

                let len = (*buf).len;
                let cap = (*buf).cap;
                let meta = *dict_meta_ptr(buf);

                if try_demote_unique_cow_buffer(buf) {
                    // Check if updating an existing key (does not increase `len`) or
                    // inserting a new key within 75% load factor.
                    let existing = dict_probe(buf, &meta, k_tmp).is_ok();
                    if existing || !dict_should_grow(len, cap) {
                        dict_insert_owned_in_place(buf, k_tmp, v_tmp);
                        buf
                    } else {
                        // Unique grow: move existing entries without extra retain/release.
                        let new_cap = (cap * 2).max(MIN_DICT_CAP);
                        let new_buf = alloc_dict_buffer(new_cap, meta.ops, meta.seed0, meta.seed1);
                        for slot in 0..cap {
                            if *dict_state_ptr(buf, &meta, slot) == SLOT_OCCUPIED {
                                let k = dict_key_ptr(buf, &meta, slot);
                                let v = dict_val_ptr(buf, &meta, slot);
                                dict_insert_owned_in_place(new_buf, k, v);
                            }
                        }
                        dict_insert_owned_in_place(new_buf, k_tmp, v_tmp);
                        // Free old unique buffer storage only (entries were moved!).
                        dict_free_storage_only(buf.cast::<ObjHeader>());
                        new_buf
                    }
                } else {
                    // Shared or pinned: CoW clone with element retains.
                    let needs_grow = dict_should_grow(len, cap);
                    let new_cap = if needs_grow {
                        (cap * 2).max(MIN_DICT_CAP)
                    } else {
                        cap
                    };
                    let new_buf = alloc_dict_buffer(new_cap, meta.ops, meta.seed0, meta.seed1);
                    for slot in 0..cap {
                        if *dict_state_ptr(buf, &meta, slot) == SLOT_OCCUPIED {
                            let src_k = dict_key_ptr(buf, &meta, slot);
                            let src_v = dict_val_ptr(buf, &meta, slot);
                            with_aligned_temp(
                                ops_val.key.elem_size,
                                ops_val.key.elem_align,
                                |ck| {
                                    if ops_val.key.elem_size > 0 {
                                        core::ptr::copy_nonoverlapping(
                                            src_k,
                                            ck,
                                            ops_val.key.elem_size,
                                        );
                                    }
                                    if let Some(retain_k) = ops_val.key.retain {
                                        retain_k(ck);
                                    }
                                    with_aligned_temp(
                                        ops_val.val.elem_size,
                                        ops_val.val.elem_align,
                                        |cv| {
                                            if ops_val.val.elem_size > 0 {
                                                core::ptr::copy_nonoverlapping(
                                                    src_v,
                                                    cv,
                                                    ops_val.val.elem_size,
                                                );
                                            }
                                            if let Some(retain_v) = ops_val.val.retain {
                                                retain_v(cv);
                                            }
                                            dict_insert_owned_in_place(new_buf, ck, cv);
                                        },
                                    );
                                },
                            );
                        }
                    }
                    dict_insert_owned_in_place(new_buf, k_tmp, v_tmp);
                    // Release caller's claim on old shared buffer.
                    rt_rc_dec(buf.cast::<ObjHeader>());
                    new_buf
                }
            })
        })
    }
}

/// Pure backward-shift deletion kernel closing the hole at `found_slot` while
/// preserving linear-probing chains and decrementing `(*buf).len`.
///
/// # Safety
/// `buf` must be an exclusively owned live `Dict` buffer with matching `meta`,
/// `found_slot < (*buf).cap` currently occupied, and `(*buf).len > 0`.
// KANI: proof_dict_cow_insert_get_and_remove
pub(crate) unsafe fn dict_backward_shift_remove(
    buf: *mut BufferHeader,
    meta: &DictMeta,
    found_slot: usize,
) {
    let ops = meta.ops;
    // SAFETY: `buf` is exclusively owned and `cap` is a power of two >= 8.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe {
        let cap = (*buf).cap;
        let len = (*buf).len;
        let mask = cap - 1;
        let mut hole = found_slot;
        let mut cur = (hole + 1) & mask;
        while *dict_state_ptr(buf, meta, cur) == SLOT_OCCUPIED {
            let cur_key = dict_key_ptr(buf, meta, cur);
            let home = ((ops.hash)(cur_key, meta.seed0, meta.seed1) as usize) & mask;
            let dist_cur = cur.wrapping_sub(home) & mask;
            let dist_hole = hole.wrapping_sub(home) & mask;
            if dist_hole < dist_cur {
                if ops.key.elem_size > 0 {
                    core::ptr::copy_nonoverlapping(
                        cur_key,
                        dict_key_ptr(buf, meta, hole),
                        ops.key.elem_size,
                    );
                }
                if ops.val.elem_size > 0 {
                    core::ptr::copy_nonoverlapping(
                        dict_val_ptr(buf, meta, cur),
                        dict_val_ptr(buf, meta, hole),
                        ops.val.elem_size,
                    );
                }
                *dict_state_ptr(buf, meta, hole) = SLOT_OCCUPIED;
                hole = cur;
            }
            cur = (cur + 1) & mask;
        }
        *dict_state_ptr(buf, meta, hole) = SLOT_EMPTY;
        (*buf).len = len - 1;
    }
}

/// Removes `key_ptr` from `buf` using Copy-on-Write semantics, consuming one
/// owned claim on `buf` and returning the replacement handle
/// (`guide/src/strings-and-collections.md#distinguishing-nil-values-from-absent-keys-k-v`).
///
/// Removing a missing key leaves `buf` unchanged with zero allocation.
///
/// # Safety
/// - `buf` must be null or a live owned `Dictionary` handle (1 claim transferred).
/// - `key_ptr` must point to a valid readable key of the dictionary's key type.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_dict_remove(
    buf: *mut BufferHeader,
    key_ptr: *const u8,
) -> *mut BufferHeader {
    if buf.is_null() {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: Non-null `buf` is a live `Dict` buffer.
    // KANI: proof_dict_cow_insert_get_and_remove
    let (len, cap, meta) = unsafe { ((*buf).len, (*buf).cap, *dict_meta_ptr(buf)) };
    if len == 0 {
        return buf;
    }

    // Check presence first; missing key is an O(1) no-op without CoW copying!
    // SAFETY: `buf` is live and `key_ptr` is a valid key.
    // KANI: proof_dict_cow_insert_get_and_remove
    let Ok(found_slot) = (unsafe { dict_probe(buf, &meta, key_ptr) }) else {
        return buf;
    };

    let ops = meta.ops;

    // SAFETY: Caller transferred exclusive claim on `buf`.
    // KANI: proof_dict_cow_insert_get_and_remove
    if unsafe { try_demote_unique_cow_buffer(buf) } {
        // Stash displaced key & value, perform backward-shift deletion, THEN release.
        // SAFETY: Valid layouts and `found_slot` is occupied.
        // KANI: proof_dict_cow_insert_get_and_remove
        unsafe {
            with_aligned_temp(ops.key.elem_size, ops.key.elem_align, |old_k| {
                with_aligned_temp(ops.val.elem_size, ops.val.elem_align, |old_v| {
                    if ops.key.elem_size > 0 {
                        core::ptr::copy_nonoverlapping(
                            dict_key_ptr(buf, &meta, found_slot),
                            old_k,
                            ops.key.elem_size,
                        );
                    }
                    if ops.val.elem_size > 0 {
                        core::ptr::copy_nonoverlapping(
                            dict_val_ptr(buf, &meta, found_slot),
                            old_v,
                            ops.val.elem_size,
                        );
                    }

                    // Backward-shift deletion preserving linear-probing chains.
                    dict_backward_shift_remove(buf, &meta, found_slot);

                    // Release displaced key & value AFTER table mutation is complete.
                    if let Some(release_k) = ops.key.release {
                        release_k(old_k);
                    }
                    if let Some(release_v) = ops.val.release {
                        release_v(old_v);
                    }
                });
            });

            if (*buf).len == 0 {
                dict_free_storage_only(buf.cast::<ObjHeader>());
                EMPTY_BUFFER_HANDLE
            } else {
                buf
            }
        }
    } else {
        // Shared or pinned: CoW copy all entries except `found_slot`.
        if len == 1 {
            // SAFETY: Release caller's claim on old shared buffer.
            // KANI: proof_dict_cow_insert_get_and_remove
            unsafe {
                rt_rc_dec(buf.cast::<ObjHeader>());
            }
            return EMPTY_BUFFER_HANDLE;
        }
        let new_cap = capacity_for_entries(len - 1);
        let new_buf = alloc_dict_buffer(new_cap, ops, meta.seed0, meta.seed1);
        for slot in 0..cap {
            if slot == found_slot {
                continue;
            }
            // SAFETY: `slot < cap`.
            // KANI: proof_dict_cow_insert_get_and_remove
            if unsafe { *dict_state_ptr(buf, &meta, slot) } == SLOT_OCCUPIED {
                // SAFETY: Occupied slot holds initialized key & value.
                // KANI: proof_dict_cow_insert_get_and_remove
                unsafe {
                    let src_k = dict_key_ptr(buf, &meta, slot);
                    let src_v = dict_val_ptr(buf, &meta, slot);
                    with_aligned_temp(ops.key.elem_size, ops.key.elem_align, |ck| {
                        if ops.key.elem_size > 0 {
                            core::ptr::copy_nonoverlapping(src_k, ck, ops.key.elem_size);
                        }
                        if let Some(retain_k) = ops.key.retain {
                            retain_k(ck);
                        }
                        with_aligned_temp(ops.val.elem_size, ops.val.elem_align, |cv| {
                            if ops.val.elem_size > 0 {
                                core::ptr::copy_nonoverlapping(src_v, cv, ops.val.elem_size);
                            }
                            if let Some(retain_v) = ops.val.retain {
                                retain_v(cv);
                            }
                            dict_insert_owned_in_place(new_buf, ck, cv);
                        });
                    });
                }
            }
        }
        // SAFETY: Release caller's claim on old shared buffer AFTER clone completes.
        // KANI: proof_dict_cow_insert_get_and_remove
        unsafe {
            rt_rc_dec(buf.cast::<ObjHeader>());
        }
        new_buf
    }
}

/// Exported `KeyHashFn` for Finch `String` keys.
///
/// # Safety
/// `key_ptr` must point to a readable `*const BufferHeader` Finch `String` handle.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_key_hash_string(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `*const BufferHeader`.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { string_key_hash(key_ptr, seed0, seed1) }
}

/// Exported `KeyEqFn` for Finch `String` keys.
///
/// # Safety
/// `lhs` and `rhs` must each point to a readable `*const BufferHeader` Finch `String` handle.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_key_eq_string(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `*const BufferHeader`s.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { string_key_eq(lhs, rhs) }
}

/// Exported `KeyHashFn` for 64-bit integer keys (`Int`/`UInt`/`Int64`/`UInt64`).
///
/// # Safety
/// `key_ptr` must point to a readable `i64`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_key_hash_i64(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `i64`.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { i64_key_hash(key_ptr, seed0, seed1) }
}

/// Exported `KeyEqFn` for 64-bit integer keys.
///
/// # Safety
/// `lhs` and `rhs` must each point to a readable `i64`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_key_eq_i64(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `i64`s.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { i64_key_eq(lhs, rhs) }
}

/// Exported `KeyHashFn` for 1-byte scalar keys (`Bool`, `Int8`, `UInt8`).
///
/// # Safety
/// `key_ptr` must point to a readable `u8`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_key_hash_u8(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `u8`.
    // KANI: proof_dict_cow_insert_get_and_remove
    let b = unsafe { *key_ptr };
    siphash_1_3(&[b], seed0, seed1)
}

/// Exported `KeyEqFn` for 1-byte scalar keys (`Bool`, `Int8`, `UInt8`).
///
/// # Safety
/// `lhs` and `rhs` must each point to a readable `u8`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_key_eq_u8(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `u8`s.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { *lhs == *rhs }
}

/// Exported `KeyHashFn` for 32-bit integer keys (`Int32`, `UInt32`).
///
/// # Safety
/// `key_ptr` must point to a readable `u32`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_key_hash_u32(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `u32`.
    // KANI: proof_dict_cow_insert_get_and_remove
    let v = unsafe { core::ptr::read(key_ptr.cast::<u32>()) };
    siphash_1_3(&v.to_le_bytes(), seed0, seed1)
}

/// Exported `KeyEqFn` for 32-bit integer keys (`Int32`, `UInt32`).
///
/// # Safety
/// `lhs` and `rhs` must each point to a readable `u32`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_key_eq_u32(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `u32`s.
    // KANI: proof_dict_cow_insert_get_and_remove
    unsafe { core::ptr::read(lhs.cast::<u32>()) == core::ptr::read(rhs.cast::<u32>()) }
}

/// Returns `true` if `key_ptr` is present in `buf` without copying the value.
///
/// # Safety
/// - `buf` must be null or a valid, live CoW `Dictionary` `BufferHeader`.
/// - `key_ptr` must point to a readable key matching `buf`'s key type.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_dict_contains_key(
    buf: *const BufferHeader,
    key_ptr: *const u8,
) -> bool {
    if buf.is_null() {
        return false;
    }
    let bh = buf.cast_mut();
    // SAFETY: Non-null `buf` is a live `Dict` buffer.
    // KANI: proof_dict_cow_insert_get_and_remove
    let (len, cap, meta) = unsafe { ((*bh).len, (*bh).cap, *dict_meta_ptr(bh)) };
    if len == 0 || cap == 0 {
        return false;
    }
    let mask = cap - 1;
    // SAFETY: `key_ptr` is valid for `meta.ops.hash`.
    // KANI: proof_dict_cow_insert_get_and_remove
    let hash = unsafe { (meta.ops.hash)(key_ptr, meta.seed0, meta.seed1) };
    let mut idx = (hash as usize) & mask;
    for _ in 0..cap {
        // SAFETY: `idx < cap`.
        // KANI: proof_dict_cow_insert_get_and_remove
        let st = unsafe { *dict_state_ptr(bh, &meta, idx) };
        if st == SLOT_EMPTY {
            return false;
        }
        // SAFETY: Occupied slot holds a valid key.
        // KANI: proof_dict_cow_insert_get_and_remove
        let slot_k = unsafe { dict_key_ptr(bh, &meta, idx) };
        // SAFETY: Both pointers are valid for `meta.ops.eq`.
        // KANI: proof_dict_cow_insert_get_and_remove
        if unsafe { (meta.ops.eq)(slot_k, key_ptr) } {
            return true;
        }
        idx = (idx + 1) & mask;
    }
    false
}

/// Returns a newly owned `Array<K>` containing all keys in `buf`.
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Dictionary` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_dict_keys_array(buf: *const BufferHeader) -> *mut BufferHeader {
    if buf.is_null() {
        return EMPTY_BUFFER_HANDLE;
    }
    let bh = buf.cast_mut();
    // SAFETY: Non-null `buf` is a live `Dict` buffer.
    // KANI: proof_dict_cow_insert_get_and_remove
    let (len, cap, meta) = unsafe { ((*bh).len, (*bh).cap, *dict_meta_ptr(bh)) };
    if len == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    let mut arr = EMPTY_BUFFER_HANDLE;
    for slot in 0..cap {
        // SAFETY: `slot < cap`.
        // KANI: proof_dict_cow_insert_get_and_remove
        if unsafe { *dict_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
            // SAFETY: Occupied slot holds a valid key matching `meta.ops.key`.
            // KANI: proof_dict_cow_insert_get_and_remove
            unsafe {
                let kptr = dict_key_ptr(bh, &meta, slot);
                arr = crate::collections::array::rt_array_push(arr, kptr, &meta.ops.key);
            }
        }
    }
    arr
}

/// Returns a newly owned `Array<V>` containing all values in `buf`.
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Dictionary` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_dict_values_array(buf: *const BufferHeader) -> *mut BufferHeader {
    if buf.is_null() {
        return EMPTY_BUFFER_HANDLE;
    }
    let bh = buf.cast_mut();
    // SAFETY: Non-null `buf` is a live `Dict` buffer.
    // KANI: proof_dict_cow_insert_get_and_remove
    let (len, cap, meta) = unsafe { ((*bh).len, (*bh).cap, *dict_meta_ptr(bh)) };
    if len == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    let mut arr = EMPTY_BUFFER_HANDLE;
    for slot in 0..cap {
        // SAFETY: `slot < cap`.
        // KANI: proof_dict_cow_insert_get_and_remove
        if unsafe { *dict_state_ptr(bh, &meta, slot) } == SLOT_OCCUPIED {
            // SAFETY: Occupied slot holds a valid value matching `meta.ops.val`.
            // KANI: proof_dict_cow_insert_get_and_remove
            unsafe {
                let vptr = dict_val_ptr(bh, &meta, slot);
                arr = crate::collections::array::rt_array_push(arr, vptr, &meta.ops.val);
            }
        }
    }
    arr
}

/// Merges `rhs` entries into `lhs` (overwriting colliding keys with `rhs` values).
///
/// Consumes one owned claim on `lhs` and borrows `rhs`.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Dictionary` handles of the same `<K, V>`.
#[unsafe(no_mangle)]
// KANI: proof_dict_cow_insert_get_and_remove
pub unsafe extern "C" fn rt_dict_merge(
    lhs: *mut BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    if rhs.is_null() {
        return lhs;
    }
    let rbh = rhs.cast_mut();
    // SAFETY: Non-null `rhs` is a live `Dict` buffer.
    // KANI: proof_dict_cow_insert_get_and_remove
    let (rlen, rcap, rmeta) = unsafe { ((*rbh).len, (*rbh).cap, *dict_meta_ptr(rbh)) };
    if rlen == 0 {
        return lhs;
    }
    let mut acc = lhs;
    for slot in 0..rcap {
        // SAFETY: `slot < rcap`.
        // KANI: proof_dict_cow_insert_get_and_remove
        if unsafe { *dict_state_ptr(rbh, &rmeta, slot) } == SLOT_OCCUPIED {
            // SAFETY: Occupied slot holds valid key & value matching `rmeta.ops`.
            // KANI: proof_dict_cow_insert_get_and_remove
            unsafe {
                let kptr = dict_key_ptr(rbh, &rmeta, slot);
                let vptr = dict_val_ptr(rbh, &rmeta, slot);
                acc = rt_dict_insert(acc, kptr, vptr, &rmeta.ops);
            }
        }
    }
    acc
}
