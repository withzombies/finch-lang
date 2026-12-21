//! Copy-on-Write (CoW) collections (`String`, `Array`, `Dictionary`, `Set`)
//! and FFI buffer borrow pinning (`rt_buffer_borrow_pin`, `rt_buffer_borrow_unpin`).

pub mod array;
pub mod array_par;
pub mod dict;
mod ownership;
pub mod set;
pub(crate) mod storage;
pub mod string;

use finch_abi::BufferHeader;

pub use array::{
    ElemOps, ElemReleaseFn, ElemRetainFn, ElemVisitFn, ElementOwnership, array_elem_ops_copy,
    array_elem_ops_rc, rt_array_get, rt_array_len, rt_array_new, rt_array_pop, rt_array_push,
    rt_array_set, rt_array_slice,
};
pub use dict::{
    DictOps, KeyEqFn, KeyHashFn, dict_entries, dict_ops_i64_key, dict_ops_string_key, rt_dict_get,
    rt_dict_insert, rt_dict_len, rt_dict_new, rt_dict_remove,
};
pub use set::{
    SetOps, rt_set_contains, rt_set_insert, rt_set_len, rt_set_new, rt_set_remove, set_elements,
    set_ops_i64, set_ops_string,
};
pub use string::{
    NormalizationForm, StringGraphemeCursor, rt_string_byte_len, rt_string_bytes_ptr,
    rt_string_cluster_count, rt_string_cmp, rt_string_concat, rt_string_eq, rt_string_from_bool,
    rt_string_from_i64, rt_string_from_utf8, rt_string_from_utf8_array,
    rt_string_from_utf8_lossy_array, rt_string_hash, rt_string_next_cluster, rt_string_normalize,
    rt_string_prefix, rt_string_slice_utf8, rt_string_suffix, siphash_1_3, string_as_bytes,
    string_as_str, string_from_str, string_from_utf8, string_scalar_count,
};

/// Pins a CoW buffer against in-place mutation, relocation, or lazy demotion
/// while a foreign FFI call holds a raw pointer into its storage (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`,
/// `guide/src/stdlib/intro.md#value-vs-reference-semantics`).
///
/// Null (`EMPTY_BUFFER_HANDLE`) is a safe no-op.
///
/// # Safety
/// If `buf` is non-null, it must point to a live `BufferHeader`. Every pin must
/// be paired with a matching [`rt_buffer_borrow_unpin`].
#[unsafe(no_mangle)]
// KANI: proof_collections_buffer_borrow_pin_conservation
pub unsafe extern "C" fn rt_buffer_borrow_pin(buf: *mut BufferHeader) {
    if buf.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `buf` is a live `BufferHeader`.
    // KANI: proof_collections_buffer_borrow_pin_conservation
    unsafe {
        (*buf).acquire_foreign_borrow();
    }
}

/// Releases one previously acquired foreign borrow pin on a CoW buffer.
///
/// Null (`EMPTY_BUFFER_HANDLE`) is a safe no-op.
///
/// # Safety
/// If `buf` is non-null, it must point to a live `BufferHeader` previously
/// pinned by [`rt_buffer_borrow_pin`].
#[unsafe(no_mangle)]
// KANI: proof_collections_buffer_borrow_pin_conservation
pub unsafe extern "C" fn rt_buffer_borrow_unpin(buf: *mut BufferHeader) {
    if buf.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `buf` is a live `BufferHeader` with an active pin.
    // KANI: proof_collections_buffer_borrow_pin_conservation
    unsafe {
        (*buf).release_foreign_borrow();
    }
}
