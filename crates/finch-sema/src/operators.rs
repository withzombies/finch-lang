//! The arithmetic operators that a standard trait gives to a type
//! (`guide/src/traits-and-generics.md#arithmetic-operators`).
//!
//! `a + b` on a struct is a call of `Addable.adding`, as `a < b` is a call
//! of `Comparable.compare`. Both sides and the result have one type, so the
//! left operand alone selects the method.

use crate::hir::BinaryOp;
use crate::ids::WellKnown;
use crate::ty::Ty;

/// The traits behind the signs, one for each, and `Zero`, from which `sum()`
/// starts. Their methods take values and never wait.
pub const TRAITS: [WellKnown; 7] = [
    WellKnown::Addable,
    WellKnown::Additive,
    WellKnown::Signed,
    WellKnown::Multiplicative,
    WellKnown::Divisible,
    WellKnown::Remainder,
    WellKnown::Zero,
];

/// The trait and method that unary `-` calls.
pub const NEGATION: (WellKnown, WellKnown) = (WellKnown::Signed, WellKnown::SignedNegatedMethod);

/// The trait and method that a binary operator calls on a library type.
pub const fn binary(op: BinaryOp) -> Option<(WellKnown, WellKnown)> {
    Some(match op {
        BinaryOp::Add => (WellKnown::Addable, WellKnown::AddableAddingMethod),
        BinaryOp::Sub => (WellKnown::Additive, WellKnown::AdditiveSubtractingMethod),
        BinaryOp::Mul => (
            WellKnown::Multiplicative,
            WellKnown::MultiplicativeMultipliedMethod,
        ),
        BinaryOp::Div => (WellKnown::Divisible, WellKnown::DivisibleDividedMethod),
        BinaryOp::Rem => (WellKnown::Remainder, WellKnown::RemainderRemainderMethod),
        _ => return None,
    })
}

/// The operator that a method of these traits stands for, if `method` is one.
pub const fn of_method(method: WellKnown) -> Option<BinaryOp> {
    Some(match method {
        WellKnown::AddableAddingMethod => BinaryOp::Add,
        WellKnown::AdditiveSubtractingMethod => BinaryOp::Sub,
        WellKnown::MultiplicativeMultipliedMethod => BinaryOp::Mul,
        WellKnown::DivisibleDividedMethod => BinaryOp::Div,
        WellKnown::RemainderRemainderMethod => BinaryOp::Rem,
        _ => return None,
    })
}

/// Whether a type of the language has the trait. The compiler then emits the
/// operation itself. Texts and arrays have `+` alone and no zero. `Float64`
/// has no `%`, and an unsigned integer has no negation.
pub fn builtin(wk: WellKnown, ty: &Ty) -> bool {
    let number = ty.is_int() || *ty == Ty::Float64;
    match wk {
        WellKnown::Addable => number || matches!(ty, Ty::String | Ty::Array(_)),
        WellKnown::Additive
        | WellKnown::Multiplicative
        | WellKnown::Divisible
        | WellKnown::Zero => number,
        WellKnown::Signed => matches!(ty, Ty::Int(kind) if kind.is_signed()) || *ty == Ty::Float64,
        WellKnown::Remainder => ty.is_int(),
        _ => false,
    }
}
