//! Typed code-unit buffers and scalar validation at the Unicode boundary.

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
use core::sync::atomic::Ordering::Relaxed;

use crate::batteries::bytes_rt::find_bytes;
use crate::batteries::text_rt::valid_scalar;
use crate::collections::array::{
    array_bytes, array_free_storage_only, array_from_slice, rt_array_same_bytes,
};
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

/// The first match, for every text of four bytes and every needle of three.
/// The needle can overlap itself, so a wrong table skips a match or invents one.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub(super) fn proof_byte_search() {
    let data = [
        kani::any::<u8>(),
        kani::any::<u8>(),
        kani::any::<u8>(),
        kani::any::<u8>(),
    ];
    let needle = [kani::any::<u8>(), kani::any::<u8>(), kani::any::<u8>()];
    let at =
        |i: usize| data[i] == needle[0] && data[i + 1] == needle[1] && data[i + 2] == needle[2];
    let expected = if at(0) {
        0
    } else if at(1) {
        1
    } else {
        -1
    };
    let found = find_bytes(&data, &needle, 0);
    assert!(found == expected, "find the first match and only a match");
    let later = find_bytes(&data, &needle, 1);
    assert!(
        later == if at(1) { 1 } else { -1 },
        "count the offset from the start of the data"
    );
    #[cfg(kani)]
    {
        kani::cover!(found == 0 && later == 1, "a match that overlaps the next");
        kani::cover!(
            found == 1 && data[0] == needle[0] && data[1] == needle[1],
            "a match that begins inside a failed one"
        );
        kani::cover!(found == -1, "no match");
    }
}

/// Finch passes the start as a signed word. Every value outside the data is a miss.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_byte_search_start() {
    let from = kani::any::<i64>();
    let found = find_bytes(&[7, 7], &[7], from);
    let inside = from == 0 || from == 1;
    assert!(
        found == if inside { from } else { -1 },
        "refuse a start outside the data"
    );
    #[cfg(kani)]
    {
        kani::cover!(found == 1, "a start inside the data");
        kani::cover!(from < 0, "a negative start");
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
        let other = array_from_slice(&[words[1], words[0]]);
        let same = rt_array_same_bytes(short, other);
        assert!(same == (words[0] == words[1]), "equal numbers");
        assert!(rt_array_same_bytes(short, short));
        let null = core::ptr::null();
        assert!(rt_array_same_bytes(null, null) && !rt_array_same_bytes(short, null));
        array_free_storage_only(other.cast());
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
    proof_byte_search();
    proof_byte_search_start();
    proof_terminal_palette();
    proof_unicode_scalar();
    proof_unicode_units_adapter();
}
