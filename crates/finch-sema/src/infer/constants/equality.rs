//! `ConstValue` has structural equality for the compiler's own data
//! structures. Source `==` must agree with the runtime Equatable witness.

use super::{ConstValue, SemaContext, WellKnown};

pub(super) fn equals(
    ctx: &SemaContext,
    lhs: &ConstValue,
    rhs: &ConstValue,
) -> Result<bool, String> {
    use ConstValue::*;
    match (lhs, rhs) {
        (FloatBits(a), FloatBits(b)) => Ok(f64::from_bits(*a) == f64::from_bits(*b)),
        (Tuple(a), Tuple(b)) => {
            if a.len() != b.len() {
                return Ok(false);
            }
            for (left, right) in a.iter().zip(b) {
                if !equals(ctx, left, right)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        // Absence tests need no equality operation on the wrapped type.
        (Nil, Nil) => Ok(true),
        (Nil, _) | (_, Nil) => Ok(false),
        (OptionalSome(a), OptionalSome(b)) => equals(ctx, a, b),
        (EnumUnit { enum_def, .. }, EnumUnit { .. }) => {
            // A derived implementation compares payload-free cases by tag.
            // A handwritten witness may make different cases equivalent.
            let derived = ctx.impls.values().any(|implementation| {
                implementation.target_nominal == Some(*enum_def)
                    && implementation.trait_def == Some(WellKnown::Equatable.def_id())
                    && implementation.is_synthesized
            });
            if !derived {
                return Err(format!(
                    "move this comparison into a function to call `{}.equals` at runtime",
                    ctx.def_name(*enum_def)
                ));
            }
            Ok(lhs == rhs)
        }
        _ => Ok(lhs == rhs),
    }
}
