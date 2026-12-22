//! Typed code-unit buffers and scalar validation at the Unicode boundary.

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
use core::sync::atomic::Ordering::Relaxed;

use crate::batteries::text_rt::valid_scalar;
use crate::collections::array::{array_bytes, array_free_storage_only, array_from_slice};
use crate::collections::string::STRING_TYPE_DESC;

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
    let (short, long) = (array_from_slice(&words), array_from_slice(&[value]));
    // SAFETY: Both arrays hold initialized integers of the indicated size and
    // are freed after the final borrow.
    unsafe {
        assert!(array_bytes(&core::ptr::null(), 2).is_empty());
        assert!((*short).len == 2 && (*short).cap == 2, "reserve once");
        let slot = short.cast::<finch_abi::ObjHeader>().cast_const();
        assert!(array_bytes(&slot, 4).is_empty(), "another element type");
        let bytes = array_bytes(&slot, 2);
        assert_eq!(bytes.len(), 4);
        assert_eq!(u16::from_ne_bytes([bytes[0], bytes[1]]), words[0]);
        assert_eq!(u16::from_ne_bytes([bytes[2], bytes[3]]), words[1]);
        let slot = long.cast::<finch_abi::ObjHeader>().cast_const();
        assert_eq!(array_bytes(&slot, 4), &value.to_ne_bytes());
        // Only the descriptor tells a string from an array. Give one to this
        // buffer for a moment, so that everything else still fits.
        let kind = &(*long).header.tagged_desc;
        let array = kind.swap((&raw const STRING_TYPE_DESC).cast_mut(), Relaxed);
        let other = array_bytes(&slot, 4).len();
        kind.store(array, Relaxed);
        assert!(other == 0, "a string has no array elements");
        array_free_storage_only(short.cast());
        array_free_storage_only(long.cast());
    }
    #[cfg(kani)]
    kani::cover!(words[0] == 0xd83d && value > 0x10ffff, "any code unit");
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_terminal_palette();
    proof_unicode_scalar();
    proof_unicode_units_adapter();
}
