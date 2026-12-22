//! Byte budgets for grouped numeric output. Neither a zero group nor
//! a length too large for the platform may be accepted.

use super::{grouped_layout, grouped_len};

// Only digits after the first can introduce separators. Accumulate the
// full byte count in a wider type before narrowing back to a platform size.
pub(super) fn exact_grouping(digits: usize, group: usize, out: Option<usize>) -> bool {
    if group == 0 {
        return out.is_none();
    }
    let separators = if digits == 0 { 0 } else { (digits - 1) / group };
    out == usize::try_from(digits as u128 + separators as u128).ok()
}

// All digit counts for both rendering groups and three boundary divisors.
// The contract does not assume that a caller supplies a valid divisor.
#[cfg_attr(kani, kani::proof_for_contract(super::grouped_len))]
#[cfg_attr(not(kani), test)]
fn proof_grouped_len() {
    #[cfg(kani)]
    {
        let digits: usize = kani::any();
        let group = match kani::any::<u8>() {
            0 => 0,
            1 => 1,
            2 => 3,
            3 => 4,
            _ => usize::MAX,
        };
        let bytes = grouped_len(digits, group);
        kani::cover!(
            group == 0 && digits == 0 && bytes.is_none(),
            "an invalid group is refused even with no digits"
        );
        kani::cover!(
            group == 3 && digits == 4 && bytes == Some(5),
            "start a second decimal group"
        );
        kani::cover!(
            group == 4 && digits == 5 && bytes == Some(6),
            "start a second radix group"
        );
        kani::cover!(
            group == 1 && digits == usize::MAX && bytes.is_none(),
            "the separator bytes overflow"
        );
    }
    #[cfg(not(kani))]
    for digits in [0, 1, 3, 4, 5, usize::MAX] {
        for group in [0, 1, 3, 4, usize::MAX] {
            assert!(exact_grouping(digits, group, grouped_len(digits, group)));
        }
    }
}

// Positive multiples of group+1 are exactly the widths skipped when an
// extra digit also inserts a separator. This oracle does not invert the
// length formula used by the production padding code.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub_verified(super::grouped_len))]
#[cfg_attr(not(kani), test)]
fn proof_grouped_padding() {
    #[cfg(kani)]
    let cases = [(
        usize::from(kani::any::<u8>()),
        usize::from(kani::any::<u8>()),
        kani::any::<usize>(),
    )];
    #[cfg(not(kani))]
    let cases = [
        (0, 0, 0),
        (2, 4, 0),
        (1, 5, 1),
        (5, 0, usize::MAX),
        (3, 12, 6),
    ];
    for (digits, width, suffix) in cases {
        for group in [3usize, 4] {
            let layout = grouped_layout(digits, width, group, suffix);
            let original = digits + digits.saturating_sub(1) / group;
            let minimum = width + usize::from(width > 0 && width.is_multiple_of(group + 1));
            let target = original.max(minimum);
            let expected = usize::try_from(target as u128 + suffix as u128).ok();
            assert!(
                layout.map(|(_, bytes)| bytes) == expected,
                "reserve the smallest attainable width and the full suffix"
            );
            if let Some((count, _)) = layout {
                // Reading from the right, each full chunk of group+1
                // bytes contains one separator. The rest are digits.
                assert!(
                    count >= digits && count == target - target / (group + 1),
                    "return enough digits to fill the grouped byte budget"
                );
            }
            #[cfg(kani)]
            {
                kani::cover!(original > width && layout.is_some(), "keep a wider integer");
                kani::cover!(
                    width > original && minimum > width && layout.is_some(),
                    "padding crosses a separator"
                );
                kani::cover!(layout.is_none(), "ungrouped suffix would overflow");
            }
        }
    }
}
