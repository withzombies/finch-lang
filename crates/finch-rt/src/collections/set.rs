//! Copy-on-Write `Set<T>` (`guide/src/basics.md`,
//! `guide/src/stdlib/intro.md#value-vs-reference-semantics`).
//!
//! The empty set is `EMPTY_BUFFER_HANDLE` (`null`). Any other one is a
//! [`Table`] whose values have no size. Of two equal elements the set keeps
//! the one it already holds.

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, TypeDesc, buffer_len};

use super::array::{ElemOps, ElementOwnership, array_elem_ops_copy, array_elem_ops_string};
use super::elem::Transfer;
use super::keys::{rt_key_eq_i64, rt_key_eq_string, rt_key_hash_i64, rt_key_hash_string};
use super::ownership::{BufferDescriptors, CYCLIC_FLAGS};
use super::table::{self, DEFAULT_SEEDS, Entry, KeyEqFn, KeyHashFn, Table, TableOps};
use crate::arc::header::{rt_rc_dec, try_demote_unique_cow_buffer};

pub use finch_abi::collections::SetOps;

/// Unique static `TypeDesc::type_id` for CoW `Set` buffers.
pub const SET_TYPE_ID: u64 = 0x4649_4E43_485F_5345; // "FINCH_SE"

/// Descriptor for shareable, acyclic CoW `Set` buffers.
pub static SET_TYPE_DESC: TypeDesc = table::descriptor::<SetOps>(SET_TYPE_ID);

static SET_CYCLIC_DESC: TypeDesc = TypeDesc {
    flags: CYCLIC_FLAGS,
    ..SET_TYPE_DESC
};

static DESCRIPTORS: BufferDescriptors = BufferDescriptors::new(&SET_TYPE_DESC, &SET_CYCLIC_DESC);

impl TableOps for SetOps {
    const NAME: &'static str = "set";

    fn key(&self) -> &ElemOps {
        &self.key
    }

    fn val(&self) -> &ElemOps {
        const { &array_elem_ops_copy::<()>() }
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

/// [`SetOps`] for `Set<String>`, compared by UTF-8 bytes.
pub const fn set_ops_string() -> SetOps {
    SetOps {
        key: array_elem_ops_string(),
        hash: rt_key_hash_string,
        eq: rt_key_eq_string,
    }
}

/// [`SetOps`] for `Set<Int>` (`i64`).
pub const fn set_ops_i64() -> SetOps {
    SetOps {
        key: array_elem_ops_copy::<i64>(),
        hash: rt_key_hash_i64,
        eq: rt_key_eq_i64,
    }
}

/// Collects pointers to all occupied elements in `buf` (unordered).
///
/// # Safety
/// `buf` must be null or a valid, live `Set` buffer whose elements stay alive
/// while the returned pointers are used.
// KANI: proof_set_iteration
pub unsafe fn set_elements(buf: *const BufferHeader) -> Vec<*const u8> {
    // SAFETY: The caller keeps the elements alive while the result is used.
    // KANI: proof_set_iteration
    let Some(table) = (unsafe { Table::<SetOps>::open(buf) }) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(table.len());
    table.for_each(|entry| out.push(entry.key.cast_const()));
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
// KANI: proof_set_reserve
pub unsafe extern "C" fn rt_set_new(cap: usize, ops: *const SetOps) -> *mut BufferHeader {
    if cap == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    if ops.is_null() {
        eprintln!("finch runtime trap: rt_set_new called with null SetOps");
        std::process::abort();
    }
    // SAFETY: Caller guarantees `ops` is valid.
    // KANI: proof_set_reserve
    let ops = unsafe { *ops };
    Table::allocate(table::capacity::<SetOps>(cap), ops, DEFAULT_SEEDS).buf
}

/// Returns the number of elements in `buf` in O(1) time (`0` for null).
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Set` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_set_reserve
pub unsafe extern "C" fn rt_set_len(buf: *const BufferHeader) -> usize {
    // SAFETY: `buffer_len` safely handles null.
    // KANI: proof_set_reserve
    unsafe { buffer_len(buf) }
}

/// Returns `true` if `key_ptr` is a member of `buf`. Never demotes `buf`.
///
/// # Safety
/// - `buf` must be null or a valid, live CoW `Set` `BufferHeader`.
/// - `key_ptr` must point to a valid readable key of the set's element type.
#[unsafe(no_mangle)]
// KANI: proof_set_relations
pub unsafe extern "C" fn rt_set_contains(buf: *const BufferHeader, key_ptr: *const u8) -> bool {
    // SAFETY: The caller satisfies the same contract.
    // KANI: proof_set_relations
    unsafe { table::contains::<SetOps>(buf, key_ptr) }
}

/// Inserts `key_ptr` into `buf` using Copy-on-Write semantics, consuming one
/// owned claim on `buf` and returning the resulting owned handle.
///
/// If `key_ptr` is already present in `buf`, returns `buf` untouched without
/// an allocation or copy.
///
/// # Safety
/// - `buf` must be null or a live owned `Set` handle (1 claim transferred).
/// - `key_ptr` must point to a valid readable element.
/// - `ops` must be a valid non-null pointer to [`SetOps`] matching `buf`.
#[unsafe(no_mangle)]
// KANI: proof_set_unique_edit
pub unsafe extern "C" fn rt_set_insert(
    buf: *mut BufferHeader,
    key_ptr: *const u8,
    ops: *const SetOps,
) -> *mut BufferHeader {
    if ops.is_null() {
        eprintln!("finch runtime trap: rt_set_insert called with null SetOps");
        std::process::abort();
    }
    // SAFETY: The caller transfers its claim on `buf` and keeps the element
    // initialized until it has been copied. The value has no bytes, so its
    // address only has to be aligned.
    // KANI: proof_set_unique_edit
    unsafe {
        let entry = Entry::borrowed(key_ptr, core::ptr::dangling());
        let Some(table) = Table::<SetOps>::open(buf) else {
            return Table::singleton(*ops, entry);
        };
        match table.find(key_ptr) {
            Ok(_) => buf,
            Err(vacant) => table.insert(vacant, entry),
        }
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
// KANI: proof_set_unique_edit
pub unsafe extern "C" fn rt_set_remove(
    buf: *mut BufferHeader,
    key_ptr: *const u8,
) -> *mut BufferHeader {
    // SAFETY: The caller transfers its claim and supplies a matching element.
    // KANI: proof_set_unique_edit
    unsafe { Table::<SetOps>::open(buf).map_or(buf, |table| table.remove(key_ptr)) }
}

/// Copies all elements of `buf` into a newly owned Finch `Array<T>`.
///
/// # Safety
/// `buf` must be null or a valid, live CoW `Set` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_set_to_array
pub unsafe extern "C" fn rt_set_to_array(buf: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: The caller keeps the table live for the call.
    // KANI: proof_set_to_array
    unsafe { table::column::<SetOps>(buf, |ops, entry| (ops.key, entry.key)) }
}

/// Feeds each element of a borrowed set to `edit`, which consumes the
/// previous result and returns the next one, starting with `out`.
///
/// # Safety
/// `set` must be null or a live `Set` handle with a claim that `edit` does
/// not consume. An edit of another claim on it then makes a copy.
// KANI: proof_set_union
unsafe fn fold(
    set: *const BufferHeader,
    mut out: *mut BufferHeader,
    mut edit: impl FnMut(*mut BufferHeader, *const u8, &SetOps) -> *mut BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: The caller keeps the table live and unchanged.
    // KANI: proof_set_union
    if let Some(table) = unsafe { Table::<SetOps>::open(set) } {
        table.for_each(|entry| out = edit(out, entry.key, &table.meta.ops));
    }
    out
}

/// Adds the elements of `rhs` to `lhs`, consuming one claim on `lhs` and
/// borrowing `rhs`. The result keeps the storage of a unique `lhs`.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same
/// element type. If both name one buffer, `rhs` must have its own claim.
#[unsafe(no_mangle)]
// KANI: proof_set_union
pub unsafe extern "C" fn rt_set_union(
    lhs: *mut BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: `rhs` has its own claim. Each insertion gets a live element.
    // KANI: proof_set_union
    unsafe { fold(rhs, lhs, |out, key, ops| rt_set_insert(out, key, ops)) }
}

/// Copies those elements of each source whose membership in the set next to
/// it is `present`. The sources must not have such an element in common.
///
/// # Safety
/// All handles must be null or live `Set` handles of the same element type.
/// If the first source is null, the others must be null too.
// KANI: proof_set_intersection
unsafe fn select<const N: usize>(
    sources: [[*const BufferHeader; 2]; N],
    present: bool,
) -> *mut BufferHeader {
    // SAFETY: Every set is only read. The new table has no other owner yet,
    // and even with all the elements it keeps an empty bucket.
    // KANI: proof_set_intersection
    unsafe {
        let first = sources
            .first()
            .map_or(EMPTY_BUFFER_HANDLE.cast_const(), |pair| pair[0]);
        let Some(first) = Table::<SetOps>::open(first) else {
            return EMPTY_BUFFER_HANDLE;
        };
        let most = sources.iter().fold(0, |sum: usize, [from, _]| {
            sum.saturating_add(buffer_len(*from))
        });
        let cap = table::capacity::<SetOps>(most);
        let out = Table::allocate(cap, first.meta.ops, DEFAULT_SEEDS);
        for [from, other] in &sources {
            if let Some(table) = Table::<SetOps>::open(*from) {
                table.for_each(|entry| {
                    if rt_set_contains(*other, entry.key) == present {
                        out.add(entry, Transfer::Copy);
                    }
                });
            }
        }
        if out.len() == 0 {
            table::free_storage::<SetOps>(out.buf.cast());
            return EMPTY_BUFFER_HANDLE;
        }
        out.compact()
    }
}

/// Returns a newly owned `Set<T>` equal to `lhs ∩ rhs`. Borrows both operands.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same element type.
#[unsafe(no_mangle)]
// KANI: proof_set_intersection
pub unsafe extern "C" fn rt_set_intersection(
    lhs: *const BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Both operands are borrowed for the call.
    // KANI: proof_set_intersection
    unsafe { select([[lhs, rhs]], true) }
}

/// Whether to edit `lhs` for one element of `rhs` after the other. The first
/// edit copies a shared set as a whole, which pays only for a few edits.
///
/// # Safety
/// `lhs` and `rhs` must be null or live `Set` handles. The caller owns a
/// claim on `lhs`.
// KANI: proof_set_symmetric_difference
unsafe fn edits_in_turn(lhs: *mut BufferHeader, rhs: *const BufferHeader) -> bool {
    // SAFETY: Both handles are null or live.
    // KANI: proof_set_symmetric_difference
    unsafe {
        buffer_len(rhs) <= buffer_len(lhs) / 8 || lhs.is_null() || try_demote_unique_cow_buffer(lhs)
    }
}

/// Removes the elements of `rhs` from `lhs`, consuming one claim on `lhs`
/// and borrowing `rhs`. The result keeps the storage of a unique `lhs`,
/// unless selecting the remaining elements takes less work.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same
/// element type. If both name one buffer, `rhs` must have its own claim.
#[unsafe(no_mangle)]
// KANI: proof_set_subtracting
pub unsafe extern "C" fn rt_set_subtracting(
    lhs: *mut BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Both handles are null or live, and `rhs` has its own claim. Sets
    // with a common element are not null. The last path only reads `lhs` and
    // then releases the claim it was given.
    // KANI: proof_set_subtracting
    unsafe {
        if rt_set_is_disjoint(lhs, rhs) {
            return lhs;
        }
        if buffer_len(rhs) <= buffer_len(lhs) && edits_in_turn(lhs, rhs) {
            return compact(fold(rhs, lhs, |out, key, _| rt_set_remove(out, key)));
        }
        let rest = select([[lhs, rhs]], false);
        rt_rc_dec(lhs.cast());
        rest
    }
}

/// Returns `(lhs \ rhs) ∪ (rhs \ lhs)`, consuming one claim on `lhs` and
/// borrowing `rhs`. The result keeps the storage of a unique `lhs`.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same
/// element type. If both name one buffer, `rhs` must have its own claim.
#[unsafe(no_mangle)]
// KANI: proof_set_symmetric_difference
pub unsafe extern "C" fn rt_set_symmetric_difference(
    lhs: *mut BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: `rhs` has its own claim. Its elements are distinct, so none of
    // them is added and removed again. The second path only reads `lhs` and
    // then releases the claim it was given.
    // KANI: proof_set_symmetric_difference
    unsafe {
        if edits_in_turn(lhs, rhs) {
            return compact(fold(rhs, lhs, |out, key, ops| {
                if rt_set_contains(out, key) {
                    rt_set_remove(out, key)
                } else {
                    rt_set_insert(out, key, ops)
                }
            }));
        }
        let out = select([[lhs, rhs], [rhs, lhs]], false);
        rt_rc_dec(lhs.cast());
        out
    }
}

/// Gives back most of the space after removing many elements at once.
///
/// # Safety
/// The caller owns a claim on `set`, or passes null. The result has it.
// KANI: proof_set_subtracting
unsafe fn compact(set: *mut BufferHeader) -> *mut BufferHeader {
    // SAFETY: The claim moves into the result.
    // KANI: proof_set_subtracting
    unsafe { Table::<SetOps>::open(set).map_or(set, |table| table.compact()) }
}

/// Whether the membership in `rhs` is `present` for every element of `lhs`.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same element type.
// KANI: proof_set_relations
unsafe fn all_members(lhs: *const BufferHeader, rhs: *const BufferHeader, present: bool) -> bool {
    // SAFETY: Both sets are live and only read.
    // KANI: proof_set_relations
    unsafe {
        Table::<SetOps>::open(lhs)
            .is_none_or(|table| table.all(|_, entry| rt_set_contains(rhs, entry.key) == present))
    }
}

/// Returns `true` if every element of `lhs` is contained in `rhs`.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same element type.
#[unsafe(no_mangle)]
// KANI: proof_set_relations
pub unsafe extern "C" fn rt_set_is_subset(
    lhs: *const BufferHeader,
    rhs: *const BufferHeader,
) -> bool {
    // SAFETY: Both sets are null or live and only read.
    // KANI: proof_set_relations
    unsafe { buffer_len(lhs) <= buffer_len(rhs) && all_members(lhs, rhs, true) }
}

/// Returns `true` if `lhs` and `rhs` share no common elements.
///
/// # Safety
/// `lhs` and `rhs` must be null or valid, live CoW `Set` handles of the same element type.
#[unsafe(no_mangle)]
// KANI: proof_set_relations
pub unsafe extern "C" fn rt_set_is_disjoint(
    lhs: *const BufferHeader,
    rhs: *const BufferHeader,
) -> bool {
    // SAFETY: Both sets are null or live and only read. Visit the smaller
    // one and look up its elements in the other.
    // KANI: proof_set_relations
    unsafe {
        if buffer_len(lhs) <= buffer_len(rhs) {
            all_members(lhs, rhs, false)
        } else {
            all_members(rhs, lhs, false)
        }
    }
}
