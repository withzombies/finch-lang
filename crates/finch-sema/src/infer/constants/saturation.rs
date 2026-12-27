//! Constant integer saturation. All concrete integer widths fit inside an
//! i128. The only wider intermediate, a pair of large unsigned factors, can
//! safely saturate to i128::MAX before clamping to the target width.

use crate::{IntKind, WellKnown};

/// Whether `fold` computes this method. Its table is the only list.
pub(super) fn folds(operation: WellKnown) -> bool {
    fold(operation, IntKind::Int, 0, 0).is_some()
}

/// The result of a saturating method, or why a constant cannot have it.
/// `None` for every other method.
pub(crate) fn fold(
    operation: WellKnown,
    kind: IntKind,
    value: i128,
    argument: i128,
) -> Option<Result<i128, &'static str>> {
    let clamp = |n: i128| n.clamp(kind.min_i128(), kind.max_i128());
    let result = match operation {
        WellKnown::IntSatAddMethod => clamp(value + argument),
        WellKnown::IntSatSubMethod => clamp(value - argument),
        WellKnown::IntSatMulMethod => clamp(value.saturating_mul(argument)),
        WellKnown::IntSatNegMethod | WellKnown::IntSatAbsMethod if !kind.is_signed() => {
            return Some(Err(
                "saturating negation and absolute value require a signed receiver",
            ));
        }
        WellKnown::IntSatNegMethod => clamp(-value),
        WellKnown::IntSatAbsMethod => clamp(value.abs()),
        WellKnown::IntSatDivMethod => match value.checked_div(argument) {
            Some(quotient) => clamp(quotient),
            None => return Some(Err("division by zero in constant expression")),
        },
        WellKnown::IntSatPowMethod => {
            let Ok(mut n) = u64::try_from(argument) else {
                return Some(Err("power exponent must be a UInt"));
            };
            let mut base = value;
            let mut result = 1i128;
            while n != 0 {
                if n & 1 != 0 {
                    result = clamp(result.saturating_mul(base));
                }
                n >>= 1;
                if n != 0 {
                    base = clamp(base.saturating_mul(base));
                }
            }
            result
        }
        _ => return None,
    };
    Some(Ok(result))
}
