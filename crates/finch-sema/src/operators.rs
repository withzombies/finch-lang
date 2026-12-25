//! The arithmetic operators that a standard trait gives to a type
//! (`guide/src/traits-and-generics.md#arithmetic-operators`).
//!
//! `a + b` on a struct is a call of `Additive.adding`, as `a < b` is a call
//! of `Comparable.compare`. Both sides and the result have one type, so the
//! left operand alone selects the method.

use crate::hir::BinaryOp;
use crate::ids::WellKnown;
use crate::ty::Ty;

/// The four traits, each after the one it refines.
pub const TRAITS: [WellKnown; 4] = [
    WellKnown::Additive,
    WellKnown::Signed,
    WellKnown::Multiplicative,
    WellKnown::Divisible,
];

/// The trait and method that unary `-` calls.
pub const NEGATION: (WellKnown, WellKnown) = (WellKnown::Signed, WellKnown::SignedNegatedMethod);

/// The trait and method that a binary operator calls on a library type.
pub const fn binary(op: BinaryOp) -> Option<(WellKnown, WellKnown)> {
    Some(match op {
        BinaryOp::Add => (WellKnown::Additive, WellKnown::AdditiveAddingMethod),
        BinaryOp::Sub => (WellKnown::Additive, WellKnown::AdditiveSubtractingMethod),
        BinaryOp::Mul => (
            WellKnown::Multiplicative,
            WellKnown::MultiplicativeMultipliedMethod,
        ),
        BinaryOp::Div => (WellKnown::Divisible, WellKnown::DivisibleDividedMethod),
        BinaryOp::Rem => (WellKnown::Divisible, WellKnown::DivisibleRemainderMethod),
        _ => return None,
    })
}

/// The operator that a method of these traits stands for, if `method` is one.
pub const fn of_method(method: WellKnown) -> Option<BinaryOp> {
    Some(match method {
        WellKnown::AdditiveAddingMethod => BinaryOp::Add,
        WellKnown::AdditiveSubtractingMethod => BinaryOp::Sub,
        WellKnown::MultiplicativeMultipliedMethod => BinaryOp::Mul,
        WellKnown::DivisibleDividedMethod => BinaryOp::Div,
        WellKnown::DivisibleRemainderMethod => BinaryOp::Rem,
        _ => return None,
    })
}

/// Whether a number of the language has the trait. The compiler then emits
/// the instruction itself. `Float64` has no `%`, and an unsigned integer has
/// no negation.
pub fn builtin(wk: WellKnown, ty: &Ty) -> bool {
    match wk {
        WellKnown::Additive | WellKnown::Multiplicative => ty.is_int() || *ty == Ty::Float64,
        WellKnown::Signed => matches!(ty, Ty::Int(kind) if kind.is_signed()) || *ty == Ty::Float64,
        WellKnown::Divisible => ty.is_int(),
        _ => false,
    }
}
