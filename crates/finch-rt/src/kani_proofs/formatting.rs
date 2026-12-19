//! Checked arithmetic and representation invariants for formatted fields.

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

use crate::batteries::format_rt::{grouped_len, magnitude, unsigned_decimal};
use finch_abi::formatting::FormatFlags;

#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_format_field_limits() {
    let n = kani::any::<i64>();
    let bits = n as u64;
    let spec = FormatFlags::decode(n);
    assert_eq!(FormatFlags::decode(spec.encode()), spec);
    assert_eq!(magnitude(n, true), bits);
    assert_eq!(i128::from(magnitude(n, false)), i128::from(n).abs());

    let count = kani::any::<usize>();
    let group = if kani::any::<bool>() { 3 } else { 4 };
    let full = count as u128 + count.saturating_sub(1) as u128 / group as u128;
    assert_eq!(grouped_len(count, group), usize::try_from(full).ok());
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_format_field_limits();
    proof_unsigned_decimal();
}

/// Recover every eight-bit unsigned value through the production formatter
/// and check the boundary whose high bit used to turn into a minus sign.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(22))]
pub(super) fn proof_unsigned_decimal() {
    let n: u8 = kani::any();
    let (digits, first) = unsigned_decimal(u64::from(n));
    assert!(first < 20 && (n == 0 || digits[first] != b'0'));
    let mut recovered = 0u16;
    for &digit in &digits[first..] {
        assert!(digit.is_ascii_digit());
        recovered = recovered * 10 + u16::from(digit - b'0');
    }
    assert_eq!(recovered, u16::from(n));
    assert_eq!(
        unsigned_decimal(magnitude(-1, true)),
        (*b"18446744073709551615", 0)
    );
}
