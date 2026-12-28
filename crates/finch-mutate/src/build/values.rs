//! Places whose other forms need no second operand.

use finch_sema::Ty;
use finch_sema::hir::{BinaryOp, ChangeStep, HirExpr, HirExprKind, UnaryOp};

use super::{Build, is_plain};

/// The other forms of an answer.
#[derive(Default)]
pub(crate) struct Answers {
    /// The program asks nothing and goes on with this answer.
    pub fixed: Vec<(u32, bool)>,
    pub reversed: Vec<u32>,
}

impl Answers {
    pub(crate) fn is_some(&self) -> bool {
        !self.fixed.is_empty() || !self.reversed.is_empty()
    }
}

/// A condition, a comparison for equality, `!a`, or a written `true`.
pub(crate) fn answers(
    mut build: Build<'_>,
    expr: HirExpr,
    forms: Answers,
    is_free: bool,
) -> HirExpr {
    let mut stmts = Vec::new();
    if !is_free {
        // It can also end the function, so say it before.
        for (number, _) in &forms.fixed {
            build.note(&mut stmts, *number, ChangeStep::RunsOther);
        }
    }
    let answer = build.save(&mut stmts, "answer", expr);
    for value in [true, false] {
        let numbers = forms.fixed.iter().filter(|(_, fixed)| *fixed == value);
        let mut notes = Vec::new();
        for (number, _) in numbers {
            build.note(&mut notes, *number, ChangeStep::HasOtherValue);
        }
        if !notes.is_empty() {
            let read = build.read(&answer);
            let differs = if value { build.not(read) } else { read };
            build.note_if(&mut stmts, differs, notes);
        }
    }
    let mut result = build.read(&answer);
    for number in forms.reversed.into_iter().rev() {
        let mut notes = Vec::new();
        build.note(&mut notes, number, ChangeStep::HasOtherValue);
        let other = build.not(build.read(&answer));
        result = build.if_on(number, other, build.block_expr(notes, result));
    }
    let asked = build.block_expr(stmts, result);
    let fixed = forms.fixed.into_iter().rev();
    fixed.fold(asked, |rest, (number, value)| {
        build.if_on(number, build.truth(value), rest)
    })
}

/// A literal and other ones of its type.
pub(crate) fn literals(
    build: Build<'_>,
    expr: HirExpr,
    others: Vec<(u32, HirExprKind)>,
) -> HirExpr {
    let mut stmts = Vec::new();
    for (number, _) in &others {
        build.note(&mut stmts, *number, ChangeStep::HasOtherValue);
    }
    let ty = expr.ty.clone();
    let written = build.block_expr(stmts, expr);
    others
        .into_iter()
        .rev()
        .fold(written, |rest, (number, kind)| {
            build.if_on(number, build.expr(kind, ty.clone()), rest)
        })
}

/// `-a` as `a`, where `operand` takes the value out of the expression.
pub(crate) fn unsigned(mut build: Build<'_>, mut expr: HirExpr, number: u32) -> HirExpr {
    let is_operator = matches!(&expr.kind, HirExprKind::Unary { .. });
    let Some(operand) = negated(&mut expr) else {
        return expr;
    };
    let ty = operand.ty.clone();
    let is_builtin = is_operator && is_plain(&ty);
    let mut stmts = Vec::new();
    let written = std::mem::replace(operand, build.truth(false));
    let value = build.save(&mut stmts, "value", written);
    if let Some(operand) = negated(&mut expr) {
        *operand = build.read(&value);
    }
    let mut notes = Vec::new();
    if is_builtin {
        let zero = build.number(0, &ty);
        let mut differs = Vec::new();
        build.note(&mut differs, number, ChangeStep::HasOtherValue);
        let is_other = build.compare(BinaryOp::Ne, build.read(&value), zero);
        build.note_if(&mut notes, is_other, differs);
    }
    if !is_builtin || ty == Ty::Float64 {
        // The two zeros of a float are equal and print differently.
        build.note(&mut notes, number, ChangeStep::RunsOther);
    }
    let rest = build.block_expr(notes, expr);
    let result = build.if_on(number, build.read(&value), rest);
    build.block_expr(stmts, result)
}

/// The operand of `-a`, which is a call for a type of a library.
fn negated(expr: &mut HirExpr) -> Option<&mut HirExpr> {
    match &mut expr.kind {
        HirExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => Some(operand),
        HirExprKind::Call {
            receiver: Some(receiver),
            args,
            ..
        } if args.is_empty() => Some(receiver),
        _ => None,
    }
}
