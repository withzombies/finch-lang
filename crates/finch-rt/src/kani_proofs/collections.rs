//! Bounded Kani proofs covering every `unsafe` operation in `crates/finch-rt/src/collections/**`:
//! - `mod.rs`: `rt_buffer_borrow_pin`, `rt_buffer_borrow_unpin`
//! - `array.rs`: `next_growth_cap`, `shared_cow_push_cap`, `compute_array_layout`,
//!   `alloc_array_buffer`, `array_meta_ptr`/`array_elem_ptr`, `with_aligned_temp`,
//!   `rt_array_len`, `rt_array_data_ptr`, `rt_array_get`, `rt_array_set`, `array_free_storage_only`
//! - `dict.rs`: `capacity_for_entries`, `dict_should_grow`, `dict_probe_next`,
//!   `compute_dict_layout`, `alloc_dict_buffer`, `dict_insert_owned_in_place`,
//!   `dict_probe`, `rt_dict_get`, `dict_backward_shift_remove`, `dict_free_storage_only`
//! - `set.rs`: `capacity_for_elements`, `set_should_grow`, `set_probe_next`,
//!   `compute_set_layout`, `alloc_set_buffer`, `set_insert_owned_in_place`,
//!   `set_probe`, `rt_set_contains`, `set_backward_shift_remove`, `set_free_storage_only`
//! - `string.rs`: `validate_raw_utf8_input`, `validate_utf8_slice_range`,
//!   `string_from_str`, `string_as_bytes`, `string_as_str`, `rt_string_byte_len`,
//!   `rt_string_bytes_ptr`, `rt_string_eq`, `rt_string_cmp`, `string_free_storage_only`

use core::sync::atomic::Ordering;

use finch_abi::{
    BUFFER_HEADER_SIZE, BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, TypeDesc, TypeFlags,
};

use crate::collections::array::{
    ArrayMeta, ElemOps, alloc_array_buffer, array_elem_ops_copy, array_elem_ptr,
    array_free_storage_only, array_get_with_meta, array_meta_ptr, array_set_in_place_kernel,
    compute_array_layout, next_growth_cap, rt_array_data_ptr, rt_array_len, shared_cow_push_cap,
    with_aligned_temp,
};
use crate::collections::dict::{
    DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1, DictMeta, DictOps, alloc_dict_buffer,
    checked_capacity_for_entries, compute_dict_layout, dict_backward_shift_remove,
    dict_free_storage_only, dict_get_with_meta, dict_insert_with_meta, dict_meta_ptr, dict_probe,
    dict_probe_next, dict_should_grow, rt_dict_get, rt_dict_len,
};
use crate::collections::set::{
    SetMeta, SetOps, alloc_set_buffer, checked_capacity_for_elements, compute_set_layout,
    rt_set_contains, rt_set_len, set_backward_shift_remove, set_free_storage_only,
    set_insert_with_meta, set_meta_ptr, set_probe, set_probe_next, set_should_grow,
};
use crate::collections::string::{
    rt_string_byte_len, rt_string_bytes_ptr, rt_string_cmp, rt_string_eq, rt_string_has_prefix,
    rt_string_has_suffix, string_as_bytes, string_as_str, string_free_storage_only,
    string_from_str, validate_raw_utf8_input, validate_utf8_slice_range,
};
use crate::collections::{rt_buffer_borrow_pin, rt_buffer_borrow_unpin};

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

/// Fast collision-exploring hash for symbolic `i64` keys in Kani proofs
/// (allows CBMC to exhaustively exercise both distinct buckets AND hash
/// collisions without inverting cryptographic SipHash rounds).
unsafe extern "C" fn kani_i64_hash(key_ptr: *const u8, _seed0: u64, _seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `i64`.
    unsafe { core::ptr::read(key_ptr.cast::<i64>()) as u64 }
}

unsafe extern "C" fn kani_i64_eq(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `i64`s.
    unsafe { core::ptr::read(lhs.cast::<i64>()) == core::ptr::read(rhs.cast::<i64>()) }
}

static KANI_BUF_DESC: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_0000_0010,
    size: BUFFER_HEADER_SIZE,
    align: 8,
    payload_offset: 0,
    flags: TypeFlags::SHAREABLE.union(TypeFlags::VARIABLE_SIZE),
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

/// Ownership through arrays, sets, and either side of a dictionary entry.
/// A private acyclic element and a shareable cyclic one need distinct flags.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_collection_ownership_descriptors() {
    use crate::collections::ElementOwnership;

    fn check(desc: &TypeDesc, send: bool, cycle: bool) {
        assert_eq!(desc.flags.is_shareable(), send);
        assert_eq!(desc.flags.can_cycle(), cycle);
        assert_eq!(desc.flags.reaches_cycle(), cycle);
        assert!(desc.flags.is_variable_size());
        assert!(desc.destroy_fields.is_some() && desc.visit_strong.is_some());
    }

    let element = || ElemOps {
        ownership: ElementOwnership {
            is_send: kani::any(),
            reaches_cycle: kani::any(),
        },
        ..array_elem_ops_copy::<i64>()
    };
    let key = element();
    let val = element();
    let dict = DictOps {
        key,
        val,
        hash: kani_i64_hash,
        eq: kani_i64_eq,
    };
    let set = SetOps {
        key,
        hash: kani_i64_hash,
        eq: kani_i64_eq,
    };
    let k = key.ownership;
    let v = val.ownership;
    // SAFETY: Each fresh buffer has a valid header and initialized metadata.
    // No elements are stored. Release each raw allocation exactly once.
    unsafe {
        let a = alloc_array_buffer(1, key);
        check((*a).header.desc(), k.is_send, k.reaches_cycle);
        assert_eq!((*array_meta_ptr(a)).ops.ownership, k);
        array_free_storage_only(a.cast());

        let s = alloc_set_buffer(8, set, DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1);
        check((*s).header.desc(), k.is_send, k.reaches_cycle);
        assert_eq!((*set_meta_ptr(s)).ops.key.ownership, k);
        set_free_storage_only(s.cast());

        let d = alloc_dict_buffer(8, dict, DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1);
        check(
            (*d).header.desc(),
            k.is_send && v.is_send,
            k.reaches_cycle || v.reaches_cycle,
        );
        assert_eq!((*dict_meta_ptr(d)).ops.key.ownership, k);
        assert_eq!((*dict_meta_ptr(d)).ops.val.ownership, v);
        dict_free_storage_only(d.cast());
    }
    #[cfg(kani)]
    {
        kani::cover!(!k.is_send && !k.reaches_cycle, "private acyclic elements");
        kani::cover!(k.is_send && k.reaches_cycle, "shareable cyclic elements");
        kani::cover!(k.reaches_cycle && !v.reaches_cycle, "cycle through a key");
        kani::cover!(!k.reaches_cycle && v.reaches_cycle, "cycle through a value");
    }
}

/// A pin is independent of the strong count and pins already held by a
/// different caller. Include the last possible increment before overflow.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_collections_buffer_borrow_pin_conservation() {
    let depth = usize::from(kani::any::<u8>() % 5);
    let base: usize = kani::any();
    kani::assume(base <= usize::MAX - depth);
    if base > usize::MAX - depth {
        return;
    }
    let shared: bool = kani::any();
    let buf = if shared {
        BufferHeader::new_shared(&KANI_BUF_DESC, 1, 4)
    } else {
        BufferHeader::new_local(&KANI_BUF_DESC, 1, 4)
    };
    let ptr = (&raw const buf).cast_mut();
    buf.foreign_borrows.store(base, Ordering::Relaxed);
    let strong = buf.header.raw_count_word(Ordering::Acquire);
    #[cfg(kani)]
    {
        use super::ffi_and_io::{can_pin, can_unpin};
        assert_eq!(can_pin(ptr), base != usize::MAX);
        assert_eq!(can_unpin(ptr), base != 0);
    }
    // SAFETY: Null has no storage. The stack header stays live while we
    // acquire up to four pins and surrender exactly those pins in reverse.
    unsafe {
        rt_buffer_borrow_pin(EMPTY_BUFFER_HANDLE);
        rt_buffer_borrow_unpin(EMPTY_BUFFER_HANDLE);
        for i in 0..depth {
            rt_buffer_borrow_pin(ptr);
            assert!(
                buf.foreign_borrows.load(Ordering::Acquire) == base + i + 1,
                "a manual pin must survive the entry point"
            );
            assert!(!buf.is_uniquely_owned());
        }
        for i in (0..depth).rev() {
            rt_buffer_borrow_unpin(ptr);
            assert!(
                buf.foreign_borrows.load(Ordering::Acquire) == base + i,
                "unpin must surrender exactly one manual pin"
            );
        }
    }
    assert_eq!(buf.header.raw_count_word(Ordering::Acquire), strong);
    assert_eq!(buf.is_uniquely_owned(), base == 0);
    #[cfg(kani)]
    {
        kani::cover!(depth == 0 && base == 0, "only the empty buffer");
        kani::cover!(
            shared && base == 0 && depth == 4,
            "last pin on shared storage"
        );
        kani::cover!(
            !shared && base == 1 && depth > 0,
            "another caller still holds a pin"
        );
        kani::cover!(
            base == usize::MAX - 1 && depth == 1,
            "last representable pin"
        );
        kani::cover!(base == usize::MAX, "saturated count accepts no new pin");
    }
}

/// Proves `next_growth_cap` overflow safety across ALL `usize` inputs AND
/// `shared_cow_push_cap` capacity preservation (`len < cap => new_cap == cap`),
/// ruling out exponential capacity blowup on repeated aliased CoW pushes.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_array_growth_cap_and_shared_cow_preservation() {
    let current_cap: usize = kani::any();
    let required: usize = kani::any();

    let grown = next_growth_cap(current_cap, required);
    assert!(grown >= 4);
    assert!(grown >= required);
    assert!(grown >= current_cap);
    if current_cap <= usize::MAX / 2 {
        assert!(grown >= current_cap * 2);
    } else {
        assert_eq!(grown, usize::MAX);
    }

    let len: usize = kani::any();
    let cap: usize = kani::any();
    let valid_buf = len <= cap;
    kani::assume(valid_buf);
    if !valid_buf {
        return;
    }

    let cow_cap = shared_cow_push_cap(len, cap);
    if len < cap {
        assert_eq!(cow_cap, cap);
    } else {
        assert!(cow_cap >= 4);
        assert!(cow_cap >= len.saturating_add(1));
        assert!(cow_cap >= cap);
    }
}

/// Proves `compute_array_layout` alignment/overflow invariants and `with_aligned_temp`
/// alignment guarantees across symbolic ZST, scalar, and 16B-aligned layouts.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_array_layout_and_temp_alignment() {
    let elem_size: usize = kani::any();
    let elem_align_shift: u32 = kani::any();
    let cap: usize = kani::any();
    let layout_ok = elem_size <= 64 && elem_align_shift <= 4 && cap <= 32;
    kani::assume(layout_ok);
    if !layout_ok {
        return;
    }
    let elem_align = 1usize << elem_align_shift;
    let sym_ops = ElemOps {
        elem_size,
        elem_align,
        retain: None,
        release: None,
        visit_strong: None,
        ownership: finch_abi::collections::ElementOwnership::SHARED_LEAF,
    };
    if let Some((data_offset, layout)) = compute_array_layout(cap, sym_ops) {
        assert_eq!(data_offset % elem_align, 0);
        assert!(layout.align() >= elem_align);
        assert!(layout.size() >= data_offset + cap * elem_size);
    }

    let tmp_kind: u8 = kani::any();
    let kind_ok = tmp_kind < 3;
    kani::assume(kind_ok);
    if !kind_ok {
        return;
    }
    let (tmp_size, tmp_align) = match tmp_kind {
        0 => (0usize, 1usize),
        1 => (8usize, 8usize),
        _ => (16usize, 16usize),
    };
    // SAFETY: `tmp_align` is a power of two and `tmp_size <= 16`.
    unsafe {
        with_aligned_temp(tmp_size, tmp_align, |tmp| {
            assert!(!tmp.is_null());
            assert_eq!(tmp.addr() % tmp_align, 0);
        });
    }
}

/// Proves live `alloc_array_buffer` / `array_meta_ptr` / `array_elem_ptr` /
/// `rt_array_get` / `array_set_in_place_kernel` / `array_free_storage_only`
/// operations on symbolic `i64` values and null empty-array handles.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_array_layout_and_cow_operations() {
    let ops = array_elem_ops_copy::<i64>();
    let v0: i64 = kani::any();
    let v1: i64 = kani::any();
    let v2: i64 = kani::any();

    // SAFETY: Buffer is allocated with capacity 2 and freed once via `array_free_storage_only`.
    unsafe {
        assert_eq!(rt_array_len(EMPTY_BUFFER_HANDLE), 0);
        assert!(rt_array_data_ptr(EMPTY_BUFFER_HANDLE).is_null());
        assert!(alloc_array_buffer(0, ops).is_null());

        let arr = alloc_array_buffer(2, ops);
        assert!(!arr.is_null());
        let stored_meta = *array_meta_ptr(arr);
        assert_eq!(stored_meta.ops.elem_size, ops.elem_size);
        assert_eq!(stored_meta.ops.elem_align, ops.elem_align);
        let meta = ArrayMeta { ops, ..stored_meta };
        assert!(!rt_array_data_ptr(arr).is_null());

        array_elem_ptr(arr, &meta, 0).cast::<i64>().write(v0);
        array_elem_ptr(arr, &meta, 1).cast::<i64>().write(v1);
        (*arr).len = 2;
        assert_eq!(rt_array_len(arr), 2);

        let mut got0 = 0i64;
        array_get_with_meta(arr, &meta, 0, core::ptr::addr_of_mut!(got0).cast::<u8>());
        assert_eq!(got0, v0);

        array_set_in_place_kernel(arr, &meta, 1, core::ptr::addr_of!(v2).cast::<u8>());
        let mut got1 = 0i64;
        array_get_with_meta(arr, &meta, 1, core::ptr::addr_of_mut!(got1).cast::<u8>());
        assert_eq!(got1, v2);

        array_free_storage_only(arr.cast::<ObjHeader>());
    }
}

/// Proves `Dictionary` power-of-two capacity math, overflow-free 75% load factor
/// (`!dict_should_grow(len, cap) => len < cap`, guaranteeing an empty probe
/// terminator slot), full-period linear probe wrapping, and non-overlapping
/// aligned `(states, keys, vals)` layout calculation.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(12))]
pub(super) fn proof_dict_capacity_load_factor_and_layout() {
    let entries: usize = kani::any();
    if let Some(sized) = checked_capacity_for_entries(entries) {
        assert!(sized >= 8);
        assert!(sized.is_power_of_two());
        assert!(sized > entries);
        assert!(entries <= (sized >> 2) * 3);
    } else {
        assert!(entries > (usize::MAX >> 2));
    }

    let cap_shift: u32 = kani::any();
    let shift_ok = (3..usize::BITS).contains(&cap_shift);
    kani::assume(shift_ok);
    if !shift_ok {
        return;
    }
    let cap = 1usize << cap_shift;
    let threshold = (cap >> 2) * 3;
    assert!(threshold < cap);

    let len: usize = kani::any();
    if !dict_should_grow(len, cap) {
        assert!(len < threshold);
        assert!(len < cap);
    }

    let small_cap = 8usize;
    let start: usize = kani::any();
    let start_ok = start < small_cap;
    kani::assume(start_ok);
    if !start_ok {
        return;
    }
    let mut cur = start;
    let mut mask = 0u8;
    for _ in 0..small_cap {
        assert!(cur < small_cap);
        mask |= 1u8 << cur;
        cur = dict_probe_next(cur, small_cap);
    }
    assert_eq!(mask, 0xFF);
    assert_eq!(cur, start);

    let ops = DictOps {
        key: array_elem_ops_copy::<i64>(),
        val: array_elem_ops_copy::<i64>(),
        hash: kani_i64_hash,
        eq: kani_i64_eq,
    };
    let Some((states_off, keys_off, vals_off, layout)) = compute_dict_layout(small_cap, ops) else {
        return;
    };
    assert!(states_off + small_cap <= keys_off);
    assert_eq!(keys_off % ops.key.elem_align, 0);
    assert!(keys_off + small_cap * ops.key.elem_size <= vals_off);
    assert_eq!(vals_off % ops.val.elem_align, 0);
    assert!(vals_off + small_cap * ops.val.elem_size <= layout.size());
}

/// Proves live `Dictionary` kernel operations (`alloc_dict_buffer`,
/// `dict_insert_owned_in_place`, `rt_dict_get`, `dict_probe`,
/// `dict_backward_shift_remove`, `dict_free_storage_only`) across symbolic keys
/// covering all 8 buckets, equal keys, and distinct-key hash collisions.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_dict_cow_insert_get_and_remove() {
    let ops = DictOps {
        key: array_elem_ops_copy::<i64>(),
        val: array_elem_ops_copy::<i64>(),
        hash: kani_i64_hash,
        eq: kani_i64_eq,
    };
    let mut k1: i64 = 3;
    let mut k2: i64 = kani::any();
    let keys_ok = (0..=11).contains(&k2);
    kani::assume(keys_ok);
    if !keys_ok {
        return;
    }
    let mut v1: i64 = kani::any();
    let mut v2: i64 = kani::any();

    // SAFETY: All dictionary buffers are allocated with capacity 8 and freed once.
    unsafe {
        assert_eq!(rt_dict_len(EMPTY_BUFFER_HANDLE), 0);
        let mut out_val = 0i64;
        assert!(!rt_dict_get(
            EMPTY_BUFFER_HANDLE,
            core::ptr::addr_of!(k1).cast::<u8>(),
            core::ptr::addr_of_mut!(out_val).cast::<u8>(),
        ));

        let d = alloc_dict_buffer(8, ops, DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1);
        assert!(!d.is_null());
        let stored_meta = *dict_meta_ptr(d);
        assert_eq!(stored_meta.ops.key.elem_size, ops.key.elem_size);
        assert_eq!(stored_meta.ops.val.elem_size, ops.val.elem_size);
        let meta = DictMeta { ops, ..stored_meta };

        dict_insert_with_meta(
            d,
            &meta,
            core::ptr::addr_of_mut!(k1).cast::<u8>(),
            core::ptr::addr_of_mut!(v1).cast::<u8>(),
        );
        dict_insert_with_meta(
            d,
            &meta,
            core::ptr::addr_of_mut!(k2).cast::<u8>(),
            core::ptr::addr_of_mut!(v2).cast::<u8>(),
        );

        let mut got2 = 0i64;
        assert!(dict_get_with_meta(
            d,
            &meta,
            core::ptr::addr_of!(k2).cast::<u8>(),
            core::ptr::addr_of_mut!(got2).cast::<u8>(),
        ));
        assert_eq!(got2, v2);

        if k1 == k2 {
            assert_eq!(rt_dict_len(d), 1);
        } else {
            assert_eq!(rt_dict_len(d), 2);
            let slot1 = dict_probe(d, &meta, core::ptr::addr_of!(k1).cast::<u8>());
            assert!(slot1.is_ok());
            if let Ok(found_slot) = slot1 {
                dict_backward_shift_remove(d, &meta, found_slot);
            }
            assert_eq!(rt_dict_len(d), 1);
            assert!(!dict_get_with_meta(
                d,
                &meta,
                core::ptr::addr_of!(k1).cast::<u8>(),
                core::ptr::addr_of_mut!(got2).cast::<u8>(),
            ));
            assert!(dict_get_with_meta(
                d,
                &meta,
                core::ptr::addr_of!(k2).cast::<u8>(),
                core::ptr::addr_of_mut!(got2).cast::<u8>(),
            ));
            assert_eq!(got2, v2);
        }

        dict_free_storage_only(d.cast::<ObjHeader>());
    }
}

/// Proves `Set` power-of-two capacity math, overflow-free 75% load factor
/// (`!set_should_grow(len, cap) => len < cap`), linear-probe wrapping, and layout
/// non-overlap.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_set_capacity_and_layout_invariants() {
    let count: usize = kani::any();
    if let Some(sized) = checked_capacity_for_elements(count) {
        assert!(sized >= 8 && sized.is_power_of_two() && sized > count);
        assert!(count <= (sized >> 2) * 3);
    } else {
        assert!(count > (usize::MAX >> 2));
    }

    let cap_shift: u32 = kani::any();
    let shift_ok = (3..usize::BITS).contains(&cap_shift);
    kani::assume(shift_ok);
    if !shift_ok {
        return;
    }
    let cap = 1usize << cap_shift;
    let len: usize = kani::any();
    if !set_should_grow(len, cap) {
        assert!(len < cap);
    }

    let ops = SetOps {
        key: array_elem_ops_copy::<i64>(),
        hash: kani_i64_hash,
        eq: kani_i64_eq,
    };
    let small_cap = 8usize;
    let start: usize = kani::any();
    let start_ok = start < small_cap;
    kani::assume(start_ok);
    if !start_ok {
        return;
    }
    assert!(set_probe_next(start, small_cap) < small_cap);

    if let Some((states_off, keys_off, layout)) = compute_set_layout(small_cap, ops) {
        assert!(states_off + small_cap <= keys_off);
        assert_eq!(keys_off % ops.key.elem_align, 0);
        assert!(keys_off + small_cap * ops.key.elem_size <= layout.size());
    }
}

/// Proves live `alloc_set_buffer` / `set_insert_owned_in_place` /
/// `rt_set_contains` / `set_backward_shift_remove` / `set_free_storage_only`
/// across symbolic elements covering all 8 buckets, duplicates, and collisions.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_set_capacity_layout_and_cow_operations() {
    let ops = SetOps {
        key: array_elem_ops_copy::<i64>(),
        hash: kani_i64_hash,
        eq: kani_i64_eq,
    };

    let mut e1: i64 = 3;
    let mut e2: i64 = kani::any();
    let elems_ok = (0..=11).contains(&e2);
    kani::assume(elems_ok);
    if !elems_ok {
        return;
    }
    // SAFETY: Buffer is allocated with capacity 8 and freed once via `set_free_storage_only`.
    unsafe {
        assert_eq!(rt_set_len(EMPTY_BUFFER_HANDLE), 0);
        assert!(!rt_set_contains(
            EMPTY_BUFFER_HANDLE,
            core::ptr::addr_of!(e1).cast::<u8>(),
        ));

        let s = alloc_set_buffer(8, ops, DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1);
        assert!(!s.is_null());
        let stored_meta = *set_meta_ptr(s);
        assert_eq!(stored_meta.ops.key.elem_size, ops.key.elem_size);
        let meta = SetMeta { ops, ..stored_meta };

        set_insert_with_meta(s, &meta, core::ptr::addr_of_mut!(e1).cast::<u8>());
        set_insert_with_meta(s, &meta, core::ptr::addr_of_mut!(e2).cast::<u8>());
        assert!(set_probe(s, &meta, core::ptr::addr_of!(e1).cast::<u8>()).is_ok());
        assert!(set_probe(s, &meta, core::ptr::addr_of!(e2).cast::<u8>()).is_ok());

        if let Ok(slot1) = set_probe(s, &meta, core::ptr::addr_of!(e1).cast::<u8>()) {
            set_backward_shift_remove(s, &meta, slot1);
        }
        if e1 == e2 {
            assert_eq!(rt_set_len(s), 0);
        } else {
            assert_eq!(rt_set_len(s), 1);
            assert!(set_probe(s, &meta, core::ptr::addr_of!(e1).cast::<u8>()).is_err());
            assert!(set_probe(s, &meta, core::ptr::addr_of!(e2).cast::<u8>()).is_ok());
        }

        set_free_storage_only(s.cast::<ObjHeader>());
    }
}

/// Proves `validate_raw_utf8_input`, `string_from_str`, `string_as_bytes`,
/// `string_as_str`, `validate_utf8_slice_range`, and `string_free_storage_only`
/// across symbolic 1..=4 byte buffers, null/empty pointers, and symbolic `(start, end)`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_string_utf8_validation_and_slice_bounds() {
    // 1. Null & zero-length raw C-ABI UTF-8 input validation.
    // SAFETY: Null pointers are explicitly handled by `validate_raw_utf8_input`.
    unsafe {
        assert_eq!(validate_raw_utf8_input(core::ptr::null(), 0), Ok(""));
        assert!(validate_raw_utf8_input(core::ptr::null(), 3).is_err());
    }

    // 2. Symbolic 1..=4 byte buffer + symbolic `(start, end)` UTF-8 slicing.
    let buf: [u8; 4] = kani::any();
    let len: usize = kani::any();
    let len_ok = len <= 4;
    kani::assume(len_ok);
    if !len_ok {
        return;
    }

    let start: usize = kani::any();
    let end: usize = kani::any();
    let idx_ok = start <= 5 && end <= 5;
    kani::assume(idx_ok);
    if !idx_ok {
        return;
    }

    // SAFETY: `buf.as_ptr()` is readable for `len <= 4` bytes.
    let validated = unsafe { validate_raw_utf8_input(buf.as_ptr(), len) };
    let std_str = core::str::from_utf8(&buf[..len]);
    assert_eq!(validated.is_ok(), std_str.is_ok());

    if let Ok(s) = validated {
        let handle = string_from_str(s);
        // SAFETY: `handle` is null (when `len == 0`) or a live Finch `String` buffer.
        unsafe {
            assert_eq!(rt_string_byte_len(handle), len);
            assert!(!rt_string_bytes_ptr(handle).is_null());
            assert_eq!(string_as_bytes(handle).len(), len);
            let live_str = string_as_str(handle);
            assert_eq!(live_str.len(), len);

            let sliced = validate_utf8_slice_range(live_str, start, end);
            let expected_ok = start <= end
                && end <= len
                && live_str.is_char_boundary(start)
                && live_str.is_char_boundary(end);
            assert_eq!(sliced.is_some(), expected_ok);
            if let Some(sub) = sliced {
                assert_eq!(sub.len(), end - start);
            }

            string_free_storage_only(handle.cast::<ObjHeader>());
        }
    }
}

/// Reading a byte array through the FFI preserves both the bytes and the
/// UTF-8 result, including the error position. Three bytes need at most
/// three iterations and the final loop test. Kani checks this bound too.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_string_from_utf8_array_slice_kernel() {
    let raw: [u8; 3] = kani::any();
    let len: usize = kani::any();
    let len_ok = len <= 3;
    kani::assume(len_ok);
    if !len_ok {
        return;
    }

    let ops = array_elem_ops_copy::<u8>();
    // SAFETY: Null pointers are explicitly guarded; `arr` has capacity 3 and is freed once.
    unsafe {
        let empty = EMPTY_BUFFER_HANDLE.cast::<ObjHeader>().cast_const();
        assert!(crate::ffi::Input::from_slot(&empty).bytes().is_empty());

        let arr = alloc_array_buffer(3, ops);
        assert!(!arr.is_null());
        let stored_meta = *array_meta_ptr(arr);
        let meta = ArrayMeta { ops, ..stored_meta };
        for (i, &byte) in raw.iter().enumerate() {
            if i < len {
                array_elem_ptr(arr, &meta, i).write(byte);
            }
        }
        (*arr).len = len;

        let slot = arr.cast::<ObjHeader>().cast_const();
        let input = crate::ffi::Input::from_slot(&slot);
        let borrowed = input.bytes();
        assert_eq!(borrowed.len(), len);
        for (i, &byte) in borrowed.iter().enumerate() {
            assert_eq!(byte, raw[i]);
        }

        let decoded = input.text();
        assert!(
            decoded == core::str::from_utf8(&raw[..len]),
            "array text must preserve UTF-8 results"
        );
        #[cfg(kani)]
        {
            kani::cover!(len == 0, "decode an empty array");
            kani::cover!(
                len == 3 && raw[0] == 0xe2 && decoded.is_ok(),
                "decode a three-byte scalar"
            );
            kani::cover!(
                len > 0 && raw[len - 1] == 0 && decoded.is_ok(),
                "keep a trailing NUL as data"
            );
            kani::cover!(decoded.is_err(), "refuse malformed UTF-8");
        }
        if let Ok(s) = decoded {
            let handle = string_from_str(s);
            assert_eq!(string_as_bytes(handle), s.as_bytes());
            if !handle.is_null() {
                string_free_storage_only(handle.cast::<ObjHeader>());
            }
        }

        array_free_storage_only(arr.cast::<ObjHeader>());
    }
}

/// Check the ABI conversion across the full Int domain. Exercise each C
/// entry point at Int.min on empty or multi-byte input.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_string_cluster_counts() {
    use crate::collections::string::{
        rt_string_drop_first, rt_string_drop_last, rt_string_prefix, rt_string_suffix,
    };
    let count: i64 = kani::any();
    let n = crate::collections::string::cluster_count_from_abi(count as usize);
    assert_eq!(n, if count < 0 { 0 } else { count as usize });
    let from_end: bool = kani::any();
    let drop: bool = kani::any();
    let text = if kani::any() { "" } else { "é" };
    let input = string_from_str(text);
    let bits = i64::MIN as usize;
    // SAFETY: Input and result are either the empty sentinel or fresh, live
    // strings. Each nonempty buffer is deallocated exactly once below.
    unsafe {
        let output = match (from_end, drop) {
            (false, false) => rt_string_prefix(input, bits),
            (true, false) => rt_string_suffix(input, bits),
            (false, true) => rt_string_drop_first(input, bits),
            (true, true) => rt_string_drop_last(input, bits),
        };
        let expected = if drop { text } else { "" };
        assert_eq!(string_as_str(output), expected);
        assert_eq!(output.is_null(), expected.is_empty());
        if !output.is_null() {
            string_free_storage_only(output.cast::<ObjHeader>());
        }
        if !input.is_null() {
            string_free_storage_only(input.cast::<ObjHeader>());
        }
    }
}

/// Proves `rt_string_eq`, `rt_string_cmp`, `rt_string_has_prefix`, `rt_string_has_suffix`,
/// and `string_from_str` / `string_free_storage_only` across null handles
/// and symbolic ASCII bytes.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_string_concat_cmp_and_c_abi_null_guards() {
    let b0: u8 = kani::any();
    let b1: u8 = kani::any();
    let ascii_ok = b0 < 0x80 && b1 < 0x80;
    kani::assume(ascii_ok);
    if !ascii_ok {
        return;
    }

    let a_bytes = [b0];
    let b_bytes = [b1];
    let ab_bytes = [b0, b1];
    let Ok(a_str) = core::str::from_utf8(&a_bytes) else {
        return;
    };
    let Ok(b_str) = core::str::from_utf8(&b_bytes) else {
        return;
    };
    let Ok(ab_str) = core::str::from_utf8(&ab_bytes) else {
        return;
    };

    let a = string_from_str(a_str);
    let b = string_from_str(b_str);
    let ab = string_from_str(ab_str);

    // SAFETY: All handles are live `String` buffers allocated above and freed below.
    unsafe {
        assert!(rt_string_eq(EMPTY_BUFFER_HANDLE, EMPTY_BUFFER_HANDLE));
        assert_eq!(rt_string_cmp(EMPTY_BUFFER_HANDLE, EMPTY_BUFFER_HANDLE), 0);
        assert_eq!(rt_string_eq(a, b), b0 == b1);
        assert_eq!(rt_string_cmp(a, a), 0);
        assert_eq!(rt_string_cmp(a, b) < 0, b0 < b1);
        assert_eq!(rt_string_cmp(a, b) > 0, b0 > b1);
        assert!(rt_string_has_prefix(ab, a));
        assert!(rt_string_has_suffix(ab, b));

        string_free_storage_only(ab.cast::<ObjHeader>());
        string_free_storage_only(a.cast::<ObjHeader>());
        string_free_storage_only(b.cast::<ObjHeader>());
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_collection_ownership_descriptors();
    proof_collections_buffer_borrow_pin_conservation();
    proof_array_growth_cap_and_shared_cow_preservation();
    proof_array_layout_and_temp_alignment();
    proof_array_layout_and_cow_operations();
    proof_dict_capacity_load_factor_and_layout();
    proof_dict_cow_insert_get_and_remove();
    proof_set_capacity_and_layout_invariants();
    proof_set_capacity_layout_and_cow_operations();
    proof_string_utf8_validation_and_slice_bounds();
    proof_string_from_utf8_array_slice_kernel();
    proof_string_concat_cmp_and_c_abi_null_guards();
    proof_string_cluster_counts();
}
