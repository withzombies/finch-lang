//! `ConstValue` has structural equality for the compiler's own data
//! structures. Source `==` must agree with the runtime Equatable witness.

use std::collections::HashMap;

use crate::collect::SemaContext;
use crate::hir::ConstValue;
use crate::ids::{DefId, WellKnown};

/// A derived implementation compares and hashes the parts. A handwritten one
/// is code, which may make different values equal.
fn is_derived(ctx: &SemaContext, nominal: DefId, required: WellKnown) -> bool {
    // The compiler supplies the operations of `Result`.
    nominal == WellKnown::Result.def_id()
        || ctx.impls.values().any(|implementation| {
            implementation.target_nominal == Some(nominal)
                && implementation.trait_def == Some(required.def_id())
                && implementation.is_synthesized
        })
        || ctx.conformances.iter().any(|conf| {
            conf.trait_def == required.def_id()
                && conf.is_synthesized
                && conf.target_ty.nominal_def() == Some(nominal)
        })
}

const fn nominal(value: &ConstValue) -> Option<DefId> {
    match value {
        ConstValue::Struct {
            struct_def: def, ..
        }
        | ConstValue::EnumUnit { enum_def: def, .. }
        | ConstValue::EnumCase { enum_def: def, .. } => Some(*def),
        _ => None,
    }
}

/// The `equals` of the type. Between two values written as `Float64`, `==`
/// follows IEEE 754 instead, see `operators::same_float`.
pub(super) fn equals(
    ctx: &SemaContext,
    lhs: &ConstValue,
    rhs: &ConstValue,
) -> Result<bool, String> {
    use ConstValue::*;
    if let Some(def) = nominal(lhs)
        && !is_derived(ctx, def, WellKnown::Equatable)
    {
        return Err(format!(
            "move this comparison into a function to call `{}.equals` at runtime",
            ctx.def_name(def)
        ));
    }
    match (lhs, rhs) {
        // Inside another value a NaN equals itself.
        (FloatBits(a), FloatBits(b)) => {
            let (a, b) = (f64::from_bits(*a), f64::from_bits(*b));
            Ok(a == b || a.is_nan() && b.is_nan())
        }
        // Absence tests need no equality operation on the wrapped type.
        (Nil, _) | (_, Nil) => Ok(lhs == rhs),
        (EnumCase { tag: a, .. }, EnumCase { tag: b, .. }) if a != b => Ok(false),
        (Dict(a), Dict(b)) => dictionaries(ctx, a, b),
        (Tuple(_), Tuple(_))
        | (Array(_), Array(_))
        | (Struct { .. }, Struct { .. })
        | (EnumCase { .. }, EnumCase { .. })
        | (OptionalSome(_), OptionalSome(_)) => {
            let (a, b) = (lhs.children(), rhs.children());
            if a.len() != b.len() {
                return Ok(false);
            }
            for (left, right) in a.into_iter().zip(b) {
                if !equals(ctx, left, right)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(lhs == rhs),
    }
}

/// Order does not matter, and the last of two equal keys counts. The keys
/// passed `check_key`, so equal ones have equal parts.
fn dictionaries(
    ctx: &SemaContext,
    lhs: &[(ConstValue, ConstValue)],
    rhs: &[(ConstValue, ConstValue)],
) -> Result<bool, String> {
    if lhs.iter().chain(rhs).any(|(key, _)| has_float(key)) {
        return Err("move this comparison into a function, because its keys are floats".into());
    }
    let entries = |entries: &[(ConstValue, ConstValue)]| -> HashMap<ConstValue, ConstValue> {
        entries.iter().cloned().collect()
    };
    let (left, right) = (entries(lhs), entries(rhs));
    if left.len() != right.len() {
        return Ok(false);
    }
    // One pair can differ while another cannot be compared here. The first of
    // them in the source decides.
    for (key, _) in lhs {
        match (left.get(key), right.get(key)) {
            (Some(value), Some(other)) if equals(ctx, value, other)? => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// `0.0 == -0.0`, but their bits differ.
fn has_float(key: &ConstValue) -> bool {
    matches!(key, ConstValue::FloatBits(_)) || key.children().into_iter().any(has_float)
}

/// A dictionary compares its keys while it is built.
pub(super) fn check_key(ctx: &SemaContext, key: &ConstValue) -> Result<(), String> {
    if let Some(def) = nominal(key) {
        for (required, action, method) in [
            (WellKnown::Equatable, "comparing", "equals"),
            (WellKnown::Hashable, "hashing", "hash"),
        ] {
            if !is_derived(ctx, def, required) {
                return Err(format!(
                    "{action} keys would run `{}.{method}`, and a constant cannot run code",
                    ctx.def_name(def)
                ));
            }
        }
    }
    key.children()
        .into_iter()
        .try_for_each(|part| check_key(ctx, part))
}
