//! Constant integer saturation. All concrete integer widths fit inside an
//! i128. The only wider intermediate, a pair of large unsigned factors, can
//! safely saturate to i128::MAX before clamping to the target width.

use crate::{IntKind, WellKnown};

pub(crate) fn fold(
    operation: WellKnown,
    kind: IntKind,
    value: i128,
    argument: i128,
) -> Result<i128, &'static str> {
    let clamp = |n: i128| n.clamp(kind.min_i128(), kind.max_i128());
    let result = match operation {
        WellKnown::IntSatAddMethod => clamp(value + argument),
        WellKnown::IntSatSubMethod => clamp(value - argument),
        WellKnown::IntSatMulMethod => clamp(value.saturating_mul(argument)),
        WellKnown::IntSatNegMethod | WellKnown::IntSatAbsMethod if !kind.is_signed() => {
            return Err("saturating negation and absolute value require a signed receiver");
        }
        WellKnown::IntSatNegMethod => clamp(-value),
        WellKnown::IntSatAbsMethod => clamp(value.abs()),
        WellKnown::IntSatDivMethod => clamp(
            value
                .checked_div(argument)
                .ok_or("division by zero in constant expression")?,
        ),
        WellKnown::IntSatPowMethod => {
            let mut n = u64::try_from(argument).map_err(|_| "power exponent must be a UInt")?;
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
        _ => return Err("unsupported integer method in constant expression"),
    };
    Ok(result)
}
