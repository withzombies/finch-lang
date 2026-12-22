//! Copy-on-Write `Dictionary<K, V>` (`guide/src/basics.md`,
//! `guide/src/stdlib/intro.md#value-vs-reference-semantics`).
//!
//! The empty dictionary is `EMPTY_BUFFER_HANDLE` (`null`). Any other one is a
//! [`Table`], which also explains the storage and the ownership of an edit.
//! `rt_dict_get` returns presence separately from the value, so that a
//! `Dictionary<K, V?>` can tell a stored `nil` from an absent key.

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, TypeDesc, buffer_len};

use super::array::{ElemOps, ElementOwnership, array_elem_ops_copy, array_elem_ops_string};
use super::elem::{self, Transfer};
use super::keys::{rt_key_eq_i64, rt_key_eq_string, rt_key_hash_i64, rt_key_hash_string};
use super::ownership::{BufferDescriptors, CYCLIC_FLAGS};
use super::table::{self, DEFAULT_SEEDS, Entry, Table, TableOps};

pub use super::table::{DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1, KeyEqFn, KeyHashFn};
pub use finch_abi::collections::DictOps;

/// Unique static `TypeDesc::type_id` for CoW `Dictionary` buffers.
pub const DICT_TYPE_ID: u64 = 0x4649_4E43_485F_4449; // "FINCH_DI"

/// Descriptor for shareable, acyclic CoW `Dictionary` buffers.
pub static DICT_TYPE_DESC: TypeDesc = table::descriptor::<DictOps>(DICT_TYPE_ID);

static DICT_CYCLIC_DESC: TypeDesc = TypeDesc {
    flags: CYCLIC_FLAGS,
    ..DICT_TYPE_DESC
};

static DESCRIPTORS: BufferDescriptors = BufferDescriptors::new(&DICT_TYPE_DESC, &DICT_CYCLIC_DESC);

impl TableOps for DictOps {
    const NAME: &'static str = "dict";

    fn key(&self) -> &ElemOps {
        &self.key
    }

    fn val(&self) -> &ElemOps {
        &self.val
    }

    fn hash(&self) -> KeyHashFn {
        self.hash
    }

    fn eq(&self) -> KeyEqFn {
        self.eq
    }

    fn descriptor(ownership: ElementOwnership) -> &'static TypeDesc {
        DESCRIPTORS.select(ownership)
    }
}

/// [`DictOps`] for Finch `String` keys, compared by their UTF-8 bytes, with
/// any value type.
pub const fn dict_ops_string_key(val: ElemOps) -> DictOps {
    DictOps {
        key: array_elem_ops_string(),
        val,
        hash: rt_key_hash_string,
        eq: rt_key_eq_string,
    }
}

/// [`DictOps`] for `i64` keys with any value type.
pub const fn dict_ops_i64_key(val: ElemOps) -> DictOps {
    DictOps {
        key: array_elem_ops_copy::<i64>(),
        val,
        hash: rt_key_hash_i64,
        eq: rt_key_eq_i64,
    }
}

/// Collects raw `(key_ptr, val_ptr)` pairs for all occupied entries in `buf`
/// (unordered, `guide/src/strings-and-collections.md#make-ordering-explicit`).
///
/// # Safety
/// `buf` must be null or a valid, live `Dict` buffer whose entries stay alive
/// for the lifetime of the returned pointers.
// KANI: proof_dict_live_entries
pub unsafe fn dict_entries(buf: *const BufferHeader) -> Vec<(*const u8, *const u8)> {
    // SAFETY: The caller keeps the entries alive while the result is used.
    // KANI: proof_dict_live_entries
    let Some(table) = (unsafe { Table::<DictOps>::open(buf) }) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(table.len());
    table.for_each(|entry| out.push((entry.key.cast_const(), entry.val.cast_const())));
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
// KANI: proof_dict_allocation_wrappers
pub unsafe extern "C" fn rt_dict_new(cap: usize, ops: *const DictOps) -> *mut BufferHeader {
    if cap == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    if ops.is_null() {
        eprintln!("finch runtime trap: rt_dict_new called with null DictOps");
        std::process::abort();
    }
    // SAFETY: Caller guarantees `ops` is non-null and valid.
    // KANI: proof_dict_allocation_wrappers
    let ops = unsafe { *ops };
    Table::allocate(table::capacity::<DictOps>(cap), ops, DEFAULT_SEEDS).buf
}

/// Returns the number of key-value entries in `buf` in O(1) time (`0` for null).
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Dictionary` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_dict_lookup_wrappers
pub unsafe extern "C" fn rt_dict_len(buf: *const BufferHeader) -> usize {
    // SAFETY: `buffer_len` safely handles null.
    // KANI: proof_dict_lookup_wrappers
    unsafe { buffer_len(buf) }
}

/// Returns `true` if `key_ptr` is present in `buf` without copying the value.
///
/// # Safety
/// - `buf` must be null or a valid, live CoW `Dictionary` `BufferHeader`.
/// - `key_ptr` must point to a readable key matching `buf`'s key type.
#[unsafe(no_mangle)]
// KANI: proof_dict_lookup_wrappers
pub unsafe extern "C" fn rt_dict_contains_key(
    buf: *const BufferHeader,
    key_ptr: *const u8,
) -> bool {
    // SAFETY: The caller satisfies the same contract.
    // KANI: proof_dict_lookup_wrappers
    unsafe { table::contains::<DictOps>(buf, key_ptr) }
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
// KANI: proof_dict_lookup_wrappers
pub unsafe extern "C" fn rt_dict_get(
    buf: *const BufferHeader,
    key_ptr: *const u8,
    out_val: *mut u8,
) -> bool {
    // SAFETY: The table is live for the call. A present value is initialized,
    // and the caller provides separate storage for the copy.
    // KANI: proof_dict_retained_lookup
    unsafe {
        if buffer_len(buf) == 0 {
            return false;
        }
        let Some(table) = Table::<DictOps>::open(buf) else {
            return false;
        };
        let Ok(slot) = table.find(key_ptr) else {
            return false;
        };
        if !out_val.is_null() {
            let val = table.entry(slot).val;
            elem::transfer(&table.meta.ops.val, val, out_val, 1, Transfer::Copy);
        }
        true
    }
}

/// Inserts or replaces `(key_ptr, val_ptr)` in `buf` using Copy-on-Write
/// semantics, consuming one owned claim on `buf` and returning the resulting
/// owned handle. A key that is already present stays, with the new value.
///
/// # Safety
/// - `buf` must be null or a live owned `Dictionary` handle (1 claim transferred).
/// - `key_ptr` and `val_ptr` must point to valid readable key and value bytes.
/// - `ops` must be a valid non-null pointer to [`DictOps`] matching `buf`.
#[unsafe(no_mangle)]
// KANI: proof_dict_unique_edit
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
    // SAFETY: The caller transfers its claim on `buf` and keeps the new key
    // and value initialized until they have been copied.
    // KANI: proof_dict_unique_edit
    unsafe {
        let entry = Entry::borrowed(key_ptr, val_ptr);
        let Some(table) = Table::<DictOps>::open(buf) else {
            return Table::singleton(*ops, entry);
        };
        match table.find(key_ptr) {
            Ok(slot) => table.replace(slot, val_ptr),
            Err(vacant) => table.insert(vacant, entry),
        }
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
// KANI: proof_dict_unique_edit
pub unsafe extern "C" fn rt_dict_remove(
    buf: *mut BufferHeader,
    key_ptr: *const u8,
) -> *mut BufferHeader {
    // SAFETY: The caller transfers its claim and supplies a matching key.
    // KANI: proof_dict_unique_edit
    unsafe { Table::<DictOps>::open(buf).map_or(buf, |table| table.remove(key_ptr)) }
}

/// Returns a newly owned `Array<K>` containing all keys in `buf`.
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Dictionary` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_dict_projection_arrays
pub unsafe extern "C" fn rt_dict_keys_array(buf: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: The caller keeps the table live for the call.
    // KANI: proof_dict_projection_arrays
    unsafe { table::column::<DictOps>(buf, |ops, entry| (ops.key, entry.key)) }
}

/// Returns a newly owned `Array<V>` containing all values in `buf`.
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Dictionary` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_dict_projection_arrays
pub unsafe extern "C" fn rt_dict_values_array(buf: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: The caller keeps the table live for the call.
    // KANI: proof_dict_projection_arrays
    unsafe { table::column::<DictOps>(buf, |ops, entry| (ops.val, entry.val)) }
}

/// Merges `rhs` entries into `lhs` (overwriting colliding keys with `rhs` values).
///
/// Consumes one owned claim on `lhs` and borrows `rhs`.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Dictionary` handles of the
/// same `<K, V>`. If both name one buffer, `rhs` must have its own claim.
#[unsafe(no_mangle)]
// KANI: proof_dict_merge_right_wins
pub unsafe extern "C" fn rt_dict_merge(
    lhs: *mut BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    let mut out = lhs;
    // SAFETY: `rhs` has its own claim, so an edit of `out` never writes to
    // it. Each insertion consumes the previous result.
    // KANI: proof_dict_merge_right_wins
    unsafe {
        if let Some(table) = Table::<DictOps>::open(rhs) {
            table.for_each(|entry| {
                out = rt_dict_insert(out, entry.key, entry.val, &table.meta.ops);
            });
        }
    }
    out
}
