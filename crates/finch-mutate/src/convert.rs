//! The words of the interface and those of the typed tree.

use finch_sema::Ty;
use finch_sema::hir::{AssignOp, BinaryOp, HirExpr, HirExprKind, UnaryOp};
use finch_sema::rewrite::Tools;

use crate::build::{can_save, side_type};
use crate::interface::{Form, Number, Operator, Sign, What};
use crate::written::Source;

/// One row for each operator, read in both directions.
const OPERATORS: [(Operator, BinaryOp); 24] = [
    (Operator::Add, BinaryOp::Add),
    (Operator::Sub, BinaryOp::Sub),
    (Operator::Mul, BinaryOp::Mul),
    (Operator::Div, BinaryOp::Div),
    (Operator::Rem, BinaryOp::Rem),
    (Operator::WrapAdd, BinaryOp::WrapAdd),
    (Operator::WrapSub, BinaryOp::WrapSub),
    (Operator::WrapMul, BinaryOp::WrapMul),
    (Operator::Eq, BinaryOp::Eq),
    (Operator::Ne, BinaryOp::Ne),
    (Operator::Lt, BinaryOp::Lt),
    (Operator::Le, BinaryOp::Le),
    (Operator::Gt, BinaryOp::Gt),
    (Operator::Ge, BinaryOp::Ge),
    (Operator::And, BinaryOp::And),
    (Operator::Or, BinaryOp::Or),
    (Operator::BitAnd, BinaryOp::BitAnd),
    (Operator::BitOr, BinaryOp::BitOr),
    (Operator::BitXor, BinaryOp::BitXor),
    (Operator::Shl, BinaryOp::Shl),
    (Operator::Shr, BinaryOp::Shr),
    (Operator::HalfOpen, BinaryOp::RangeHalfOpen),
    (Operator::Closed, BinaryOp::RangeClosed),
    (Operator::Fallback, BinaryOp::Coalesce),
];

const ASSIGNMENTS: [AssignOp; 13] = [
    AssignOp::AddAssign,
    AssignOp::SubAssign,
    AssignOp::MulAssign,
    AssignOp::DivAssign,
    AssignOp::RemAssign,
    AssignOp::WrapAddAssign,
    AssignOp::WrapSubAssign,
    AssignOp::WrapMulAssign,
    AssignOp::BitAndAssign,
    AssignOp::BitOrAssign,
    AssignOp::BitXorAssign,
    AssignOp::ShlAssign,
    AssignOp::ShrAssign,
];

/// The word of the interface.
pub(crate) fn known(op: BinaryOp) -> Option<Operator> {
    let row = OPERATORS.iter().find(|(_, written)| *written == op);
    row.map(|(operator, _)| *operator)
}

pub(crate) fn written(operator: Operator) -> BinaryOp {
    let row = OPERATORS.iter().find(|(known, _)| *known == operator);
    row.map_or(BinaryOp::Coalesce, |(_, op)| *op)
}

/// The assignment that a form of `x += e` makes.
pub(crate) fn assignment(form: Form) -> Option<AssignOp> {
    match form {
        Form::Store => Some(AssignOp::Assign),
        Form::Operator(operator) => {
            let op = Some(written(operator));
            ASSIGNMENTS.into_iter().find(|assign| assign.binary() == op)
        }
        _ => None,
    }
}

/// What the typed expression is, if it is still what the source says.
pub(crate) fn what(source: Source, expr: &HirExpr) -> Option<What> {
    match (source, &expr.kind) {
        (Source::Binary { op, .. }, _) => known(op).map(What::Binary),
        (Source::Unary { op, .. }, kind) => match (op, kind) {
            (UnaryOp::Neg, HirExprKind::IntLit { .. }) => number(expr).map(What::Negative),
            (UnaryOp::Neg, _) => Some(What::Unary(Sign::Minus)),
            (UnaryOp::Not, _) => Some(What::Unary(Sign::Not)),
            (UnaryOp::BitNot, _) => None,
        },
        (Source::Try, HirExprKind::Propagate(inner)) => {
            let is_result = matches!(inner.ty, Ty::Result { .. });
            (is_result && expr.ty == Ty::Void).then_some(What::Try)
        }
        (Source::Truth, HirExprKind::BoolLit(value)) => Some(What::Truth(*value)),
        (Source::Number, _) => number(expr).map(What::Number),
        (Source::Truth | Source::Named | Source::Try, _) => None,
    }
}

fn number(expr: &HirExpr) -> Option<Number> {
    match expr.kind {
        HirExprKind::IntLit { value, .. } => Some(Number::Int(value)),
        HirExprKind::FloatLit(value) => Some(Number::Float(value)),
        _ => None,
    }
}

/// A literal of the type `ty`, if the type has the number.
pub(crate) fn literal(number: Number, ty: &Ty) -> Option<HirExprKind> {
    match (number, ty) {
        (Number::Int(value), Ty::Int(kind)) => kind
            .fits_i128(value)
            .then_some(HirExprKind::IntLit { value, kind: *kind }),
        (Number::Float(value), Ty::Float64) => Some(HirExprKind::FloatLit(value)),
        _ => None,
    }
}

/// Whether `form` is a program with the types of this place. What it refuses
/// has no meaning there, such as `-` for texts, so nobody hears of it.
pub(crate) fn fits(form: Form, what: What, expr: &HirExpr, tools: &dyn Tools) -> bool {
    if let HirExprKind::Binary { lhs, rhs, .. } = &expr.kind
        && (lhs.ty.is_never() || rhs.ty.is_never())
    {
        return false;
    }
    let is_answer = expr.ty == Ty::Bool;
    match (what, form) {
        (_, Form::Truth(_) | Form::Reversed) => is_answer,
        (_, Form::Nil) => matches!(expr.ty, Ty::Optional(_)),
        (What::Try, Form::Ignored) => true,
        (_, Form::Neighbor(_)) => can_save(expr),
        (_, Form::Number(number)) => literal(number, &expr.ty).is_some(),
        (What::Negative(number), Form::Only(_)) => {
            number.opposite() != number && literal(number.opposite(), &expr.ty).is_some()
        }
        (What::Unary(Sign::Not), Form::Only(_)) => is_answer,
        (What::Unary(Sign::Minus), Form::Only(_)) => true,
        (What::Binary(Operator::Fallback), Form::Only(_)) => true,
        (What::Binary(_), Form::Only(_)) => is_answer,
        (What::Binary(Operator::And | Operator::Or), Form::Operator(_)) => is_answer,
        // `x == nil` is a question about `x` alone, and has the opposite too.
        (What::Binary(Operator::Eq | Operator::Ne), Form::Operator(_)) => is_answer,
        (What::Binary(Operator::HalfOpen), Form::Operator(_)) => {
            side_type(expr).is_some_and(Ty::is_int)
        }
        // `0...0` of an unsigned type has no `..<` with another end.
        (What::Binary(Operator::Closed), Form::Operator(_)) => {
            side_type(expr).is_some_and(|ty| matches!(ty, Ty::Int(kind) if kind.is_signed()))
        }
        (What::Binary(_), Form::Operator(operator)) => {
            side_type(expr).is_some_and(|ty| tools.has_operator(written(operator), ty))
        }
        _ => false,
    }
}
