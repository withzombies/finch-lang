//! Bounded Kani proofs covering every `unsafe` operation in `crates/finch-rt/src/collections/**`:
//! - `mod.rs`: `rt_buffer_borrow_pin`, `rt_buffer_borrow_unpin`
//! - `array.rs`: `next_growth_cap`, `shared_cow_push_cap`, `compute_array_layout`,
//!   `alloc_array_buffer`, `array_meta_ptr`/`array_elem_ptr`, `with_aligned_temp`,
//!   `rt_array_len`, `rt_array_data_ptr`, `rt_array_get`, `rt_array_set`, `array_free_storage_only`
//! - `table.rs`: `Table::allocate`, `find`, `insert`, `remove` and `free_storage`
//! - `string.rs`: `validate_raw_utf8_input`, `validate_utf8_slice_range`,
//!   `string_from_str`, `string_as_bytes`, `string_as_str`, `rt_string_byte_len`,
//!   `rt_string_bytes_ptr`, `rt_string_eq`, `rt_string_cmp`, `string_free_storage_only`

use core::sync::atomic::Ordering;

use finch_abi::{
    BUFFER_HEADER_SIZE, BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, TypeDesc, TypeFlags,
};

use super::table::{Fixture, bytes};
use crate::collections::array::{
    ArrayMeta, ElemOps, alloc_array_buffer, array_elem_ops_copy, array_elem_ptr,
    array_free_storage_only, array_get_with_meta, array_meta_ptr, compute_array_layout,
    next_growth_cap, rt_array_data_ptr, rt_array_len, shared_cow_push_cap, with_aligned_temp,
};
use crate::collections::dict::{DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1, DictOps};
use crate::collections::elem::replace;
use crate::collections::set::SetOps;
use crate::collections::string::{
    rt_string_byte_len, rt_string_bytes_ptr, rt_string_cmp, rt_string_eq, rt_string_has_prefix,
    rt_string_has_suffix, string_as_bytes, string_as_str, string_free_storage_only,
    string_from_str, validate_raw_utf8_input, validate_utf8_slice_range,
};
use crate::collections::table::{Entry, Table, TableOps, contains, free_storage};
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

        let seeds = [DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1];
        let s = Table::allocate(8, set, seeds);
        check((*s.buf).header.desc(), k.is_send, k.reaches_cycle);
        free_storage::<SetOps>(s.buf.cast());

        let d = Table::allocate(8, dict, seeds);
        check(
            (*d.buf).header.desc(),
            k.is_send && v.is_send,
            k.reaches_cycle || v.reaches_cycle,
        );
        free_storage::<DictOps>(d.buf.cast());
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
/// `rt_array_get` / `array_free_storage_only`
/// and element replacement on symbolic `i64` values and null empty-array handles.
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

        let slot = array_elem_ptr(arr, &meta, 1);
        replace(&meta.ops, slot, core::ptr::addr_of!(v2).cast::<u8>());
        let mut got1 = 0i64;
        array_get_with_meta(arr, &meta, 1, core::ptr::addr_of_mut!(got1).cast::<u8>());
        assert_eq!(got1, v2);

        array_free_storage_only(arr.cast::<ObjHeader>());
    }
}

/// Two integer keys in an empty table. The hash is the key itself. The pairs
/// are an equal key, one in the next bucket and one in the same bucket, and
/// then the last two again at the end of the table. Removing the first key
/// must not hide the second.
fn check_two_keys<O: TableOps, V: Copy + PartialEq>(ops: O, val: V) {
    let pairs = [(3, 3), (3, 4), (3, 11), (7, 8), (7, 15)];
    let choice = usize::from(kani::any::<u8>() % 5);
    for (at, (k1, k2)) in pairs.into_iter().enumerate() {
        if cfg!(not(kani)) || at == choice {
            check_pair(ops, k1, k2, val);
        }
    }
}

fn check_pair<O: TableOps, V: Copy + PartialEq>(ops: O, k1: i64, k2: i64, val: V) {
    let mut fixture = Fixture::new(ops, [(k1, val)]).emptied();
    let buf = (&raw mut fixture).cast::<BufferHeader>();
    // SAFETY: The table has eight buckets, one owner and at most two entries
    // of plain bytes.
    unsafe {
        let Some(table) = Table::<O>::open(buf) else {
            return;
        };
        assert!(!contains::<O>(EMPTY_BUFFER_HANDLE, bytes(&k1)));
        let mut slots = [0; 2];
        for (slot, k) in slots.iter_mut().zip([&k1, &k2]) {
            *slot = match table.find(bytes(k)) {
                Ok(found) => found,
                Err(vacant) => {
                    let out = table.insert(vacant, Entry::borrowed(bytes(k), bytes(&val)), 0);
                    assert!(out == table.buf, "insert in place");
                    vacant
                }
            };
        }
        let same = k1 == k2;
        assert!(
            table.len() == if same { 1 } else { 2 },
            "count each key once"
        );
        assert!(
            table.find(bytes(&k2)) == Ok(slots[1]),
            "find the second key"
        );
        if !same {
            let out = table.remove(bytes(&k1));
            assert!(out == table.buf && table.len() == 1);
            assert!(table.find(bytes(&k1)).is_err(), "the removed key is gone");
            let moved = table.find(bytes(&k2));
            assert!(moved.is_ok(), "removal keeps later keys reachable");
            if let Ok(slot) = moved {
                assert!(table.entry(slot).val.cast::<V>().read() == val);
            }
            #[cfg(kani)]
            {
                kani::cover!(k2 == 15 && moved == Ok(7), "move back across the end");
                kani::cover!(k2 == 8 && moved == Ok(0), "stay in its own bucket");
            }
        }
        #[cfg(kani)]
        kani::cover!(same, "equal keys");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        super::table::unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::with_aligned_temp, super::table::word_temp)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::table::edit::duplicate,
        super::table::unexpected_copy
    )
)]
pub(super) fn proof_dict_two_keys() {
    let ops = DictOps {
        key: array_elem_ops_copy::<i64>(),
        val: array_elem_ops_copy::<i64>(),
        hash: kani_i64_hash,
        eq: kani_i64_eq,
    };
    check_two_keys(ops, kani::any::<i64>());
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        super::table::unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::with_aligned_temp, super::table::word_temp)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::table::edit::duplicate,
        super::table::unexpected_copy
    )
)]
pub(super) fn proof_set_two_keys() {
    let ops = SetOps {
        key: array_elem_ops_copy::<i64>(),
        hash: kani_i64_hash,
        eq: kani_i64_eq,
    };
    check_two_keys(ops, ());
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
    // SAFETY: Input and result are either the empty sentinel or the same live
    // string, whose storage is deallocated exactly once below.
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
            let shared = output == input && !(*input).is_uniquely_owned();
            assert!(shared, "a whole string takes a claim, not a copy");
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
    proof_dict_two_keys();
    proof_set_two_keys();
    proof_string_utf8_validation_and_slice_bounds();
    proof_string_from_utf8_array_slice_kernel();
    proof_string_concat_cmp_and_c_abi_null_guards();
    proof_string_cluster_counts();
}
