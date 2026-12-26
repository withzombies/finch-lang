//! Copy-on-Write (CoW) collections (`String`, `Array`, `Dictionary`, `Set`)
//! and FFI buffer borrow pinning (`rt_buffer_borrow_pin`, `rt_buffer_borrow_unpin`).

pub mod array;
pub mod array_edit;
pub mod array_par;
mod buffer;
pub mod copies;
pub mod dict;
pub(crate) mod elem;
pub mod keys;
mod ownership;
pub(crate) mod pin;
pub(crate) mod seed;
pub mod set;
pub(crate) mod storage;
pub mod string;
pub(crate) mod table;
pub(crate) mod visit;

pub use array::{
    ElemOps, ElemReleaseFn, ElemRetainFn, ElemVisitFn, ElementOwnership, array_elem_ops_copy,
    array_elem_ops_rc, rt_array_get, rt_array_len, rt_array_new, rt_array_pop, rt_array_push,
    rt_array_same_bytes, rt_array_set, rt_array_slice,
};
pub use array_edit::{rt_array_append_all, rt_array_insert, rt_array_remove};
pub use dict::{
    DictOps, KeyEqFn, KeyHashFn, dict_entries, dict_ops_i64_key, dict_ops_string_key, rt_dict_get,
    rt_dict_insert, rt_dict_len, rt_dict_merge, rt_dict_new, rt_dict_remove,
};
pub use pin::{rt_buffer_borrow_pin, rt_buffer_borrow_unpin};
pub use seed::rt_hash_word;
pub use set::{
    SetOps, rt_set_contains, rt_set_insert, rt_set_intersection, rt_set_len, rt_set_new,
    rt_set_remove, rt_set_subtracting, rt_set_symmetric_difference, rt_set_union, set_elements,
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
