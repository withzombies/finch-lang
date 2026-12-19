//! Typed code-unit buffers and scalar validation at the Unicode boundary.

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

use crate::batteries::text_rt::{initialize_utf16, valid_scalar, word_bytes};
use crate::collections::array::{
    ARRAY_ACYCLIC_DESC, alloc_array_buffer_raw, array_elem_ops_copy, array_elem_ptr,
    array_free_storage_only, array_meta_ptr,
};

#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_terminal_palette() {
    let index = kani::any::<u8>();
    let [r, g, b] = crate::batteries::term_rt::palette(index);
    if index >= 232 {
        assert!(r == g && g == b);
        assert!((8..=238).contains(&r));
    }
    if index == 16 {
        assert_eq!([r, g, b], [0; 3]);
    }
    if index == 231 {
        assert_eq!([r, g, b], [255; 3]);
    }
}

#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_unicode_scalar() {
    let n = kani::any::<i64>();
    let valid = (0..=0x10ffff).contains(&n) && !(0xd800..=0xdfff).contains(&n);
    assert_eq!(valid_scalar(n), u8::from(valid));
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_unicode_units_adapter() {
    let words = [kani::any::<u16>(), kani::any::<u16>()];
    let value = kani::any::<u32>();
    let short = alloc_array_buffer_raw(2, array_elem_ops_copy::<u16>(), &ARRAY_ACYCLIC_DESC);
    let long = alloc_array_buffer_raw(1, array_elem_ops_copy::<u32>(), &ARRAY_ACYCLIC_DESC);
    assert!(!short.is_null() && !long.is_null());
    // SAFETY: Both fresh buffers use the exact indicated primitive sizes.
    // Each is initialized before reading and freed after the final borrow.
    unsafe {
        assert!(word_bytes(&core::ptr::null(), 2).is_empty());
        let slot = short.cast::<finch_abi::ObjHeader>().cast_const();
        assert!(word_bytes(&slot, 2).is_empty());
        initialize_utf16(short, &words);
        let bytes = word_bytes(&slot, 2);
        assert_eq!(bytes.len(), 4);
        assert_eq!(u16::from_ne_bytes([bytes[0], bytes[1]]), words[0]);
        assert_eq!(u16::from_ne_bytes([bytes[2], bytes[3]]), words[1]);
        let meta = *array_meta_ptr(long);
        array_elem_ptr(long, &meta, 0).cast::<u32>().write(value);
        (*long).len = 1;
        let slot = long.cast::<finch_abi::ObjHeader>().cast_const();
        assert_eq!(word_bytes(&slot, 4), &value.to_ne_bytes());
        array_free_storage_only(short.cast());
        array_free_storage_only(long.cast());
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_terminal_palette();
    proof_unicode_scalar();
    proof_unicode_units_adapter();
}
