//! Exercise the exported dictionary operations on real allocations and
//! typed, stack-backed tables with complete metadata and initialized slots.
//! The collision tests use a fixed home bucket. The key adapters are
//! checked separately against the canonical byte encoding of each key.
#[cfg(not(kani))]
use super::kani;
use crate::collections::dict::*;
use crate::collections::string::{alloc_string_buffer_raw, siphash_1_3, string_free_storage_only};
use core::sync::atomic::Ordering::Relaxed;
use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader};

mod fixtures;
use fixtures::*;

// Native smoke defaults would otherwise skip the owned return, one array
// projection and actual removal of a shared singleton.
fn both_choices(run: impl Fn(bool)) {
    #[cfg(kani)]
    run(kani::any());
    #[cfg(not(kani))]
    {
        run(false);
        run(true);
    }
}

/// Full-width equality for each key width. The asymmetric byte fixtures
/// detect a swapped seed, a truncated value or use of the wrong endianness.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_dict_scalar_key_adapters() {
    let left: u64 = kani::any();
    #[cfg(kani)]
    let right: u64 = kani::any();
    // Also distinguish keys differing only in the high byte bit in native smoke.
    #[cfg(not(kani))]
    let right = 0x80_u64;
    // SAFETY: Every input pointer borrows a live aligned key of the declared width.
    unsafe {
        let eq8 = rt_key_eq_u8(bytes(&(left as u8)), bytes(&(right as u8)));
        let eq32 = rt_key_eq_u32(bytes(&(left as u32)), bytes(&(right as u32)));
        let eq64 = rt_key_eq_i64(bytes(&(left as i64)), bytes(&(right as i64)));
        assert_eq!(
            eq8,
            (left ^ right) & 0xff == 0,
            "compare all eight key bits"
        );
        assert_eq!(
            eq32,
            (left ^ right) & 0xffff_ffff == 0,
            "compare all 32 key bits"
        );
        assert_eq!(eq64, left == right, "compare all 64 key bits");
        assert_eq!(
            rt_key_hash_u8(bytes(&0xceu8), A, B),
            siphash_1_3(&[0xce], A, B),
            "hash a single byte"
        );
        assert_eq!(
            rt_key_hash_u32(bytes(&0xfe12_3456u32), A, B),
            siphash_1_3(&[0x56, 0x34, 0x12, 0xfe], A, B),
            "hash four little-endian bytes"
        );
        assert_eq!(
            rt_key_hash_i64(bytes(&(-2i64)), A, B),
            siphash_1_3(&[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff], A, B),
            "hash eight signed key bytes"
        );
        #[cfg(kani)]
        {
            kani::cover!(eq64 && left > i64::MAX as u64, "equal negative keys");
            kani::cover!(eq32 && !eq64, "different high words");
            kani::cover!(eq8 && !eq32, "different upper 24 bits");
            kani::cover!(!eq8 && left ^ right == 0x80, "different top byte bit");
        }
    }
}

/// Distinct handles can compare equal. Equal byte lengths are insufficient.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_dict_string_key_adapters() {
    both_choices(|same| {
        let left = alloc_string_buffer_raw("é");
        let right = alloc_string_buffer_raw(if same { "é" } else { "è" });
        let empty = EMPTY_BUFFER_HANDLE;
        // SAFETY: The two live string allocations and the null sentinel are
        // stored in aligned handle slots. No claim escapes these lookups.
        unsafe {
            let equal = rt_key_eq_string(bytes(&left), bytes(&right));
            assert_eq!(equal, same, "compare the encoded string bytes");
            assert!(!rt_key_eq_string(bytes(&left), bytes(&empty)));
            assert!(rt_key_eq_string(bytes(&empty), bytes(&empty)));
            assert_eq!(
                rt_key_hash_string(bytes(&left), A, B),
                siphash_1_3(&[0xc3, 0xa9], A, B),
                "hash UTF-8 bytes through the string handle"
            );
            assert_eq!(
                rt_key_hash_string(bytes(&empty), A, B),
                siphash_1_3(&[], A, B),
                "hash the empty string sentinel"
            );
            #[cfg(kani)]
            {
                kani::cover!(
                    left != right && equal,
                    "equal strings with distinct handles"
                );
                kani::cover!(left != right && !equal, "unequal strings of equal length");
            }
            string_free_storage_only(left.cast());
            string_free_storage_only(right.cast());
        }
    });
}

/// Exercise the exported lookup paths on a wrapped collision chain.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_dict_lookup_wrappers() {
    let value: u8 = kani::any();
    let mut out = 77u8;
    let mut data = Bytes::pair(value);
    let d = (&raw mut data).cast::<BufferHeader>();
    // SAFETY: The fixture holds two complete byte entries with valid
    // offsets. None of these observations consumes a claim on the fixture.
    unsafe {
        assert_eq!(rt_dict_len(d), 2, "count both colliding keys");
        let hit = rt_dict_contains_key(d, &9);
        let miss = rt_dict_contains_key(d, &5);
        assert!(
            hit && !miss,
            "probe past a collision and stop at the first hole"
        );
        assert!(!rt_dict_get(d, &5, &raw mut out));
        assert_eq!(out, 77, "a miss leaves the output untouched");
        assert!(rt_dict_get(d, &9, core::ptr::null_mut()));
        assert!(rt_dict_get(d, &9, &raw mut out));
        assert_eq!(out, value, "return the value past a wrapped collision");
        #[cfg(kani)]
        {
            kani::cover!(hit && out == 0, "zero is a present value");
            kani::cover!(!miss && out == u8::MAX, "wrapped probe and a miss");
        }
    }
}

/// Allocation and final storage release are real. During symbolic runs only,
/// skip registration of the collector hook, which no scalar fixture needs.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::dict::alloc_dict_buffer,
        crate::collections::dict::alloc_dict_buffer_raw
    )
)]
pub(super) fn proof_dict_allocation_wrappers() {
    both_choices(|small| {
        let ops = byte_ops();
        let reserve = if small { 1 } else { 6 };
        // SAFETY: The operations describe byte keys and values. No reference
        // or callback survives destruction of the one owned allocation.
        unsafe {
            let empty = rt_dict_new(0, &ops);
            assert!(empty.is_null());
            assert!(!rt_dict_contains_key(empty, &9));
            assert!(!rt_dict_get(empty, &9, core::ptr::null_mut()));
            let d = rt_dict_new(reserve, &ops);
            assert!(!d.is_null());
            assert_eq!((*d).cap, 8, "reserve the minimum eight buckets");
            assert_eq!(rt_dict_len(d), 0, "reserve without creating entries");
            let meta = *dict_meta_ptr(d);
            // Check the typed collision fixture against the actual heap layout.
            assert_eq!(meta.states_offset, core::mem::offset_of!(Bytes, states));
            assert_eq!(meta.keys_offset, core::mem::offset_of!(Bytes, keys));
            assert_eq!(meta.vals_offset, core::mem::offset_of!(Bytes, values));
            assert_eq!(meta.total_alloc_size, size_of::<Bytes>());
            assert_eq!(meta.alloc_align, align_of::<Bytes>());
            assert_eq!(meta.seed0, DEFAULT_HASH_SEED0);
            assert_eq!(meta.seed1, DEFAULT_HASH_SEED1);
            let slot = usize::from(kani::any::<u8>() & 7);
            assert_eq!(
                *dict_state_ptr(d, &meta, slot),
                0,
                "initialize all buckets as empty"
            );
            #[cfg(kani)]
            {
                kani::cover!(
                    empty.is_null() && reserve == 1 && slot == 0,
                    "zero-capacity sentinel"
                );
                kani::cover!(
                    reserve == 6 && (*d).cap == 8 && slot == 7,
                    "full initial load threshold"
                );
            }
            dict_free_storage_only(d.cast());
        }
        #[cfg(kani)]
        assert_eq!(crate::arc::header::live_allocations(), 0);
    });
}

/// Exercise insertion through the actual metadata pointer and both
/// branches of the byte-copy kernel.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_dict_owned_insertion() {
    let value: u8 = kani::any();
    let mut data = Bytes::pair(44);
    let d = (&raw mut data).cast::<BufferHeader>();
    // SAFETY: The fixture owns all slots. At most three are occupied.
    unsafe {
        put(d, 5, value);
        assert_eq!(rt_dict_len(d), 3, "advance length on first insertion");
        assert_eq!(data.states[1], 1, "mark the next vacant bucket occupied");
        assert_eq!(data.keys[1], 5, "install the third colliding key");
        assert_eq!(
            data.values[1], value,
            "install the new value at the matching slot"
        );
        put(d, 9, value);
        assert_eq!(rt_dict_len(d), 3, "replace without inserting a duplicate");
        assert_eq!(data.values[0], value, "replace the existing value");
        assert_eq!(data.values[7], 15, "preserve the first colliding entry");
    }
    #[cfg(kani)]
    {
        kani::cover!(data.values[0] == 0, "replace with zero");
        kani::cover!(data.values[1] == u8::MAX, "store the largest byte");
    }
}

/// Editing a unique table with spare slots needs no allocation.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::dict::alloc_dict_buffer, unexpected_allocation)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_dict_unique_edit() {
    let value: u8 = kani::any();
    let mut data = Bytes::pair(44);
    let d = (&raw mut data).cast::<BufferHeader>();
    // SAFETY: Byte slots have no release hooks. Removing the first of two
    // entries leaves live storage. No operation can free this fixture.
    unsafe {
        let written = rt_dict_insert(d, &9, &value, &byte_ops());
        assert_eq!(written, d, "reuse unique storage for replacement");
        assert_eq!(data.values[0], value, "replace after the wrapped collision");
        let removed = rt_dict_remove(d, &3);
        assert_eq!(removed, d, "reuse unique storage for deletion");
        assert_eq!(data.header.len, 1, "remove exactly one key");
        assert_eq!(
            data.keys[7], 9,
            "close the hole across the end of the table"
        );
        assert_eq!(data.values[7], value, "move each value with its key");
        assert_eq!(data.states[0], 0, "clear the vacated wrapped bucket");
    }
    #[cfg(kani)]
    {
        kani::cover!(data.values[7] == 0, "move zero through a wrapped hole");
        kani::cover!(data.values[7] == 255, "preserve all eight bits");
    }
}

/// A borrowed entries array must expose exactly the occupied key/value pairs,
/// never a stale byte from an empty bucket. The traversal order is internal.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_dict_live_entries() {
    let value: u8 = kani::any();
    let data = Bytes::pair(value);
    // SAFETY: data is a live read-only dictionary fixture throughout iteration.
    unsafe {
        assert!(dict_entries(EMPTY_BUFFER_HANDLE).is_empty());
        let pairs = dict_entries((&raw const data).cast());
        assert_eq!(pairs.len(), 2, "expose exactly two occupied buckets");
        let a = (*pairs[0].0, *pairs[0].1);
        let b = (*pairs[1].0, *pairs[1].1);
        assert!(
            (a == (3, 15) && b == (9, value)) || (b == (3, 15) && a == (9, value)),
            "pair each borrowed key with its own value"
        );
        #[cfg(kani)]
        {
            kani::cover!(value == 15 && a.1 == b.1, "distinct keys, equal values");
            kani::cover!(value == 0 && a.1 != b.1, "zero payload is still occupied");
        }
    }
}

/// Removing a shared singleton consumes exactly the caller's claim.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::dict::alloc_dict_buffer, unexpected_allocation)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_dict_shared_singleton() {
    both_choices(|remove| {
        let mut data = Bytes::single(3, 15);
        data.header.header.count.store(2, Relaxed);
        let d = (&raw mut data).cast::<BufferHeader>();
        // SAFETY: One unconsumed alias keeps the source alive on either path.
        unsafe {
            let key = if remove { 3 } else { 4 };
            let result = rt_dict_remove(d, &key);
            assert_eq!(
                result.is_null(),
                remove,
                "only a matching singleton becomes empty"
            );
            assert_eq!(
                data.header.header.count.load(Relaxed),
                if remove { 1 } else { 2 },
                "consume the original claim only on removal"
            );
            assert_eq!(data.header.len, 1);
            #[cfg(kani)]
            {
                kani::cover!(remove && result.is_null(), "remove the sole entry");
                kani::cover!(!remove && result == d, "missing key preserves both claims");
            }
        }
    });
}

/// A shared pair produces a private table containing only the survivor.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::dict::alloc_dict_buffer,
        crate::collections::dict::alloc_dict_buffer_raw
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::dict::dict_insert_owned_in_place, insert_byte)
)]
pub(super) fn proof_dict_shared_remove() {
    let value: u8 = kani::any();
    let mut data = Bytes::pair(value);
    data.header.header.count.store(2, Relaxed);
    let d = (&raw mut data).cast::<BufferHeader>();
    // SAFETY: Two local aliases own the fixture. The operation consumes one
    // claim and leaves the original live. The new scalar allocation is freed once.
    unsafe {
        let removed = rt_dict_remove(d, &3);
        assert_eq!(
            data.header.header.count.load(Relaxed),
            1,
            "release only the caller's original claim"
        );
        assert_eq!(data.header.len, 2, "preserve the source length");
        assert_eq!(data.states[7], 1, "do not remove an aliased key");
        assert!(
            !removed.is_null() && removed != d,
            "copy a shared table before removal"
        );
        assert_eq!(rt_dict_len(removed), 1, "copy only the surviving key");
        let meta = *dict_meta_ptr(removed);
        assert_eq!(
            *dict_key_ptr(removed, &meta, 7),
            9,
            "rehash the retained key"
        );
        assert_eq!(
            *dict_val_ptr(removed, &meta, 7),
            value,
            "copy its value into the new table"
        );
        #[cfg(kani)]
        {
            kani::cover!(
                value == 0 && !removed.is_null(),
                "retain a zero-valued entry"
            );
            kani::cover!(
                value == 255 && !removed.is_null(),
                "retain the largest byte"
            );
        }
        dict_free_storage_only(removed.cast());
    }
    #[cfg(kani)]
    assert_eq!(crate::arc::header::live_allocations(), 0);
}

/// A second colliding key belongs only to the new table.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::dict::alloc_dict_buffer,
        crate::collections::dict::alloc_dict_buffer_raw
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::dict::dict_insert_owned_in_place, insert_byte)
)]
pub(super) fn proof_dict_shared_insert() {
    let value: u8 = kani::any();
    let mut data = Bytes::single(3, 15);
    data.header.header.count.store(2, Relaxed);
    let d = (&raw mut data).cast::<BufferHeader>();
    // SAFETY: Two local aliases own the fixture. The operation consumes one
    // claim and leaves the original live. The new scalar allocation is freed once.
    unsafe {
        let inserted = rt_dict_insert(d, &9, &value, &byte_ops());
        assert_eq!(
            data.header.header.count.load(Relaxed),
            1,
            "release one original claim on insertion"
        );
        assert_eq!(data.header.len, 1, "leave the shared source length alone");
        assert_eq!(data.states[0], 0, "do not insert into an aliased table");
        assert!(
            !inserted.is_null() && inserted != d,
            "copy a shared table before insertion"
        );
        assert_eq!(
            rt_dict_len(inserted),
            2,
            "retain the original and incoming keys"
        );
        let meta = *dict_meta_ptr(inserted);
        assert_eq!(
            *dict_key_ptr(inserted, &meta, 7),
            3,
            "copy the original key first"
        );
        assert_eq!(
            *dict_val_ptr(inserted, &meta, 7),
            15,
            "preserve the original value"
        );
        assert_eq!(
            *dict_key_ptr(inserted, &meta, 0),
            9,
            "insert beyond the collision"
        );
        assert_eq!(
            *dict_val_ptr(inserted, &meta, 0),
            value,
            "pair the new value with its own key"
        );
        #[cfg(kani)]
        {
            kani::cover!(value == 0 && inserted != d, "insert a colliding zero");
            kani::cover!(value == 255 && inserted != d, "insert the largest byte");
        }
        dict_free_storage_only(inserted.cast());
    }
    #[cfg(kani)]
    assert_eq!(crate::arc::header::live_allocations(), 0);
}

/// A right-hand entry replaces a key beyond a collision, preserving the
/// unrelated first key and the borrowed right table.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::dict::alloc_dict_buffer, unexpected_allocation)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_dict_merge_right_wins() {
    let value: u8 = kani::any();
    let mut left = Bytes::pair(44);
    let right = Bytes::single(9, value);
    let lhs = (&raw mut left).cast::<BufferHeader>();
    let rhs = (&raw const right).cast::<BufferHeader>();
    // SAFETY: Matching independent byte tables. The unique left table has
    // spare capacity. The right table remains borrowed for this operation.
    unsafe {
        let merged = rt_dict_merge(lhs, rhs);
        assert_eq!(merged, lhs, "merge into the unique left table");
        assert_eq!(left.header.len, 2, "do not duplicate the common key");
        assert_eq!(left.values[7], 15, "keep the unrelated left value");
        assert_eq!(left.values[0], value, "right value wins on duplicate keys");
        assert_eq!(right.values[7], value, "preserve borrowed right storage");
    }
    #[cfg(kani)]
    {
        kani::cover!(left.values[0] == 0, "replace with zero");
        kani::cover!(left.values[0] == 255, "replace with all bits set");
    }
}

/// Walk occupied slots into fresh key and value arrays, copying only the
/// selected side of each bucket.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::array::alloc_array_buffer,
        crate::collections::array::alloc_array_buffer_raw
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_dict_projection_arrays() {
    both_choices(|keys| {
        use crate::collections::array::{array_free_storage_only, rt_array_data_ptr, rt_array_len};
        let value: u8 = kani::any();
        let data = Bytes::single(3, value);
        let d = (&raw const data).cast::<BufferHeader>();
        // SAFETY: A single live byte entry is borrowed for the projection.
        // The returned array owns one initialized byte and has no drop hooks.
        unsafe {
            let array = if keys {
                rt_dict_keys_array(d)
            } else {
                rt_dict_values_array(d)
            };
            assert!(!array.is_null());
            assert_eq!(
                rt_array_len(array),
                1,
                "project only occupied dictionary slots"
            );
            let first = *rt_array_data_ptr(array);
            assert_eq!(
                first,
                if keys { 3 } else { value },
                "project the requested side of the entry"
            );
            #[cfg(kani)]
            {
                kani::cover!(keys && first == 3 && value != 3, "read the key");
                kani::cover!(!keys && first == 255, "read the value");
            }
            array_free_storage_only(array.cast());
        }
        #[cfg(kani)]
        assert_eq!(crate::arc::header::live_allocations(), 0);
    });
}

/// The descriptor exposes the two outgoing claims only if present.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_dict_visit_children() {
    both_choices(|empty| {
        let mut key = ObjHeader::new_local(&LEAF);
        let mut value = ObjHeader::new_local(&LEAF);
        let mut seen = Seen {
            key: &raw mut key,
            value: &raw mut value,
            keys: 0,
            values: 0,
            unknown: 0,
        };
        let child = if empty {
            core::ptr::null_mut()
        } else {
            seen.value
        };
        let mut data = Handles::single(seen.key, child);
        if let Some(visit) = DICT_TYPE_DESC.visit_strong {
            visit((&raw mut data).cast(), count_child, (&raw mut seen).cast());
        }
        assert_eq!(seen.unknown, 0, "only report live dictionary children");
        assert_eq!(key.count.load(Relaxed), 1, "borrow the visited key");
        assert_eq!(value.count.load(Relaxed), 1, "borrow the visited value");
        assert_eq!(seen.keys, 1, "visit the occupied key once");
        assert_eq!(
            seen.values,
            usize::from(!empty),
            "visit only a present value"
        );
        #[cfg(kani)]
        {
            kani::cover!(seen.values == 1 && !empty, "visit both owners");
            kani::cover!(seen.values == 0 && empty, "null value has no child claim");
        }
    });
}

/// One extra claim keeps each child alive while the dictionary releases
/// both of its owned slots and requests final storage disposal.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::dict::dict_free_storage_only, observe_final_free)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_dict_release_children() {
    both_choices(|shared| {
        let mut key = ObjHeader::new_local(&LEAF);
        let mut value = ObjHeader::new_local(&LEAF);
        key.count.store(2, Relaxed);
        value.count.store(if shared { 3 } else { 2 }, Relaxed);
        let data = Handles::single(&raw mut key, &raw mut value);
        data.header.header.count.store(0, Relaxed);
        #[cfg(kani)]
        let mut disposal = Disposal::watch(data, if shared { 2 } else { 1 });
        #[cfg(kani)]
        let d = (&raw mut disposal).cast::<Handles>();
        #[cfg(not(kani))]
        let d = {
            // The repr(C) box and its recorded layout match. Transfer ownership
            // to the runtime, which releases this table through the global allocator.
            crate::arc::header::record_allocation();
            Box::into_raw(Box::new(data))
        };
        if let Some(destroy) = DICT_TYPE_DESC.destroy_fields {
            destroy(d.cast());
        }
        assert_eq!(
            key.count.load(Relaxed),
            1,
            "release exactly one owned key claim"
        );
        assert_eq!(
            value.count.load(Relaxed),
            if shared { 2 } else { 1 },
            "release exactly one present value claim"
        );
        #[cfg(kani)]
        {
            assert!(
                disposal.requested,
                "request disposal after releasing both children"
            );
            kani::cover!(value.count.load(Relaxed) == 1, "one surviving owner");
            kani::cover!(value.count.load(Relaxed) == 2, "two surviving owners");
        }
    });
}

/// A membership-only lookup borrows. A returned handle receives one new
/// claim while the dictionary's original key and value stay live.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_dict_retained_lookup() {
    both_choices(|want| {
        let mut key = ObjHeader::new_local(&LEAF);
        let mut value = ObjHeader::new_local(&LEAF);
        let query = &raw mut key;
        let stored = &raw mut value;
        let data = Handles::single(query, stored);
        let mut out = core::ptr::null_mut::<ObjHeader>();
        let dest = if want {
            (&raw mut out).cast()
        } else {
            core::ptr::null_mut()
        };
        // SAFETY: Both stored handles are live and the optional output has
        // separate aligned storage. A successful returned claim is released once.
        unsafe {
            assert!(rt_dict_get((&raw const data).cast(), bytes(&query), dest));
            assert_eq!(
                out,
                if want { stored } else { core::ptr::null_mut() },
                "write only a requested handle"
            );
            assert_eq!(
                value.count.load(Relaxed),
                if want { 2 } else { 1 },
                "retain a requested owned value once"
            );
            assert_eq!(key.count.load(Relaxed), 1, "borrow the lookup key");
            #[cfg(kani)]
            {
                kani::cover!(want && out == stored, "read an owned handle");
                kani::cover!(!want && out.is_null(), "presence only");
            }
            if want {
                crate::arc::header::rt_rc_dec(out);
            }
        }
        assert_eq!(
            value.count.load(Relaxed),
            1,
            "preserve the dictionary's value"
        );
    });
}

/// Replacing a value retains the incoming claim before releasing the
/// displaced claim, even when both inputs point into the dictionary.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::dict::alloc_dict_buffer, unexpected_allocation)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        unexpected_final_release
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
    kani::stub(crate::collections::array::with_aligned_temp, handle_temp)
)]
pub(super) fn proof_dict_replace_children() {
    both_choices(|alias| {
        let mut key = ObjHeader::new_local(&LEAF);
        let mut old = ObjHeader::new_local(&LEAF);
        let mut new = ObjHeader::new_local(&LEAF);
        // Self-replacement must keep the sole slot claim alive through the
        // update. A distinct replacement leaves one external owner instead.
        if !alias {
            old.count.store(2, Relaxed);
        }
        let original = &raw mut old;
        let incoming = &raw mut new;
        let mut data = Handles::single(&raw mut key, original);
        let ops = data.meta.ops;
        let table = &raw mut data;
        // SAFETY: The unique table has one occupied slot. The key and
        // optionally the incoming value borrow that slot. The runtime must
        // copy and retain each input before modifying the existing value.
        unsafe {
            let k = (&raw const (*table).keys[7]).cast();
            let v = if alias {
                (&raw const (*table).values[7]).cast()
            } else {
                bytes(&incoming)
            };
            let updated = rt_dict_insert(table.cast(), k, v, &ops);
            assert_eq!(updated, table.cast(), "reuse the unique handle table");
        }
        assert_eq!(data.header.len, 1, "preserve length on replacement");
        assert_eq!(
            data.values[7],
            if alias { original } else { incoming },
            "install the incoming handle"
        );
        assert_eq!(
            key.count.load(Relaxed),
            1,
            "balance the duplicate key claim"
        );
        assert_eq!(
            old.count.load(Relaxed),
            1,
            "release only the displaced value"
        );
        assert_eq!(
            new.count.load(Relaxed),
            if alias { 1 } else { 2 },
            "retain a distinct replacement"
        );
        #[cfg(kani)]
        {
            kani::cover!(
                alias && data.values[7] == original,
                "write back the borrowed slot"
            );
            kani::cover!(
                !alias && data.values[7] == incoming,
                "replace with a distinct handle"
            );
        }
    });
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_dict_scalar_key_adapters();
    proof_dict_string_key_adapters();
    proof_dict_lookup_wrappers();
    proof_dict_allocation_wrappers();
    proof_dict_owned_insertion();
    proof_dict_unique_edit();
    proof_dict_live_entries();
    proof_dict_shared_remove();
    proof_dict_shared_insert();
    proof_dict_shared_singleton();
    proof_dict_merge_right_wins();
    proof_dict_projection_arrays();
    proof_dict_release_children();
    proof_dict_visit_children();
    proof_dict_retained_lookup();
    proof_dict_replace_children();
}
