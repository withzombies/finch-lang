//! How the compiler supplies a trait of a type that declares none itself.
//! `finch_sema::traits::satisfies_builtin_trait` says which types conform.
//! This module says what code such a conformance becomes, once for every
//! caller. A new conformance needs an arm here and one in the emitter.

use finch_diagnostics::Span;
use finch_sema::{Ty, WellKnown};

use super::LowerCtx;

/// The code of a conformance that no declaration supplies.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Strategy {
    /// A few instructions or runtime calls. It never calls Finch code.
    Inline,
    /// A walk over the parts of the value, at the place of the call. A part
    /// can have an implementation that a program wrote.
    Structural,
    /// A call of a function that the compiler writes once for the type.
    Synthesized,
}

fn strategy(conformance: WellKnown, ty: &Ty) -> Option<Strategy> {
    use Strategy::{Inline, Structural, Synthesized};
    let found = match conformance {
        WellKnown::Display => match ty {
            Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => Inline,
            _ if ty.is_unicode_scalar() => Inline,
            _ if ty.is_prelude_error() => Synthesized,
            _ => return None,
        },
        WellKnown::Debug => match ty {
            Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => Inline,
            _ if ty.is_unicode_scalar() => Inline,
            Ty::Optional(_) | Ty::Result { .. } => Structural,
            Ty::Array(_) | Ty::Set(_) | Ty::Dict(..) => Structural,
            _ if ty.is_prelude_enum() || ty.is_range() => Synthesized,
            _ => return None,
        },
        WellKnown::Equatable => match ty {
            Ty::Void | Ty::Never | Ty::String => Inline,
            _ if ty.has_scalar_equality() => Inline,
            Ty::Optional(_) | Ty::Result { .. } | Ty::Tuple(_) => Structural,
            Ty::Array(_) | Ty::Set(_) | Ty::Dict(..) => Structural,
            _ if ty.is_prelude_enum() => Synthesized,
            _ => return None,
        },
        WellKnown::Hashable => match ty {
            Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => Inline,
            Ty::Optional(_) | Ty::Array(_) | Ty::Set(_) | Ty::Tuple(_) => Structural,
            _ => return None,
        },
        WellKnown::Comparable => match ty {
            Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => Inline,
            Ty::Optional(_) | Ty::Array(_) | Ty::Tuple(_) => Structural,
            _ => return None,
        },
        WellKnown::Encode | WellKnown::Decode => match ty {
            Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => Synthesized,
            Ty::Optional(_) | Ty::Array(_) | Ty::Set(_) => Synthesized,
            Ty::Dict(key, _) if **key == Ty::String => Synthesized,
            _ => return None,
        },
        WellKnown::ListDecoder | WellKnown::RecordDecoder if *ty == Ty::Never => Synthesized,
        _ => return None,
    };
    Some(found)
}

impl LowerCtx<'_> {
    /// How to lower `conformance` for `ty` when the compiler supplies it, or
    /// `None` when it does not. A struct or enum of the program has a
    /// declaration, which conformance lookup finds.
    pub(super) fn builtin_lowering(&self, conformance: WellKnown, ty: &Ty) -> Option<Strategy> {
        let found = strategy(conformance, ty);
        debug_assert!(
            found.is_none() || self.concrete_bound(ty, conformance.def_id()),
            "{} has no {conformance:?} in the type checker",
            self.package.display_ty(ty)
        );
        found
    }

    /// Whether the code goes to the place of the call, without a function.
    pub(super) fn lowers_in_place(&self, conformance: WellKnown, ty: &Ty) -> bool {
        matches!(
            self.builtin_lowering(conformance, ty),
            Some(Strategy::Inline | Strategy::Structural)
        )
    }

    /// The checker accepted a use of `conformance` that nothing implements.
    pub(super) fn missing_implementation(&mut self, conformance: WellKnown, ty: &Ty, span: Span) {
        let shown = self.package.display_ty(ty);
        let message = format!("missing {conformance:?} implementation for {shown}");
        self.emit_internal_error(message, span);
    }
}
