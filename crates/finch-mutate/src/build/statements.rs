//! Statements that are left out or replaced, and values that are missing.

use finch_sema::hir::{ChangeStep, HirBlock, HirExpr, HirExprKind, HirStmt, HirStmtKind};
use finch_sema::{BuiltinProperty, Ty};

use super::{Build, is_effect_free};

/// What a program does with a change on: nothing, or `other`.
pub(crate) fn instead(
    build: &Build<'_>,
    number: u32,
    other: Option<HirStmtKind>,
    mut written: HirStmt,
) -> HirStmt {
    let mut notes = Vec::new();
    if let HirStmtKind::For { iterable, body, .. } = &mut written.kind
        && is_effect_free(iterable)
    {
        // Without a round nobody can notice that the loop is gone.
        let mut round = Vec::new();
        build.note(&mut round, number, ChangeStep::HasOtherValue);
        body.stmts.splice(0..0, round);
    } else {
        build.note(&mut notes, number, ChangeStep::RunsOther);
    }
    let ty = if other.is_some() { Ty::Never } else { Ty::Void };
    let typed = |block: HirBlock| HirBlock {
        ty: ty.clone(),
        ..block
    };
    let other = other.into_iter().map(|kind| build.stmt(kind)).collect();
    notes.push(written);
    let written = build.expr(
        HirExprKind::Block(typed(build.block(notes, None))),
        ty.clone(),
    );
    let chosen = build.choose(
        build.is_on(number),
        typed(build.block(other, None)),
        written,
    );
    build.stmt(HirStmtKind::Expr(chosen))
}

/// `cache.clear()` at the end of a block without a value, or left out.
pub(crate) fn left_out(build: &Build<'_>, number: u32, written: HirExpr) -> HirExpr {
    let mut notes = Vec::new();
    build.note(&mut notes, number, ChangeStep::RunsOther);
    let written = build.block_expr(notes, written);
    build.choose(build.is_on(number), build.block(Vec::new(), None), written)
}

/// An optional that is `nil` with each of `numbers`.
pub(crate) fn missing(mut build: Build<'_>, value: HirExpr, numbers: Vec<u32>) -> HirExpr {
    let ty = value.ty.clone();
    let nil = |build: &Build<'_>| build.expr(HirExprKind::NilLit, ty.clone());
    let mut stmts = Vec::new();
    let is_free = is_effect_free(&value);
    let mut differs = Vec::new();
    for &number in &numbers {
        if !is_free {
            build.note(&mut stmts, number, ChangeStep::RunsOther);
        }
        build.note(&mut differs, number, ChangeStep::HasOtherValue);
    }
    let value = build.save(&mut stmts, "value", value);
    let is_there = build.asks(&value, BuiltinProperty::IsSome);
    build.note_if(&mut stmts, is_there, differs);
    let result = build.read(&value);
    let written = build.block_expr(stmts, result);
    numbers.into_iter().rev().fold(written, |rest, number| {
        build.if_on(number, nil(&build), rest)
    })
}

/// `f()?` of a function without a value goes on after an error.
pub(crate) fn ignored(mut build: Build<'_>, mut expr: HirExpr, number: u32) -> HirExpr {
    let HirExprKind::Propagate(inner) = &mut expr.kind else {
        return expr;
    };
    let mut stmts = Vec::new();
    let nothing = build.truth(false);
    let written = std::mem::replace(&mut **inner, nothing);
    let result = build.save(&mut stmts, "result", written);
    **inner = build.read(&result);
    let failed = build.asks(&result, BuiltinProperty::IsErr);
    let mut notes = Vec::new();
    build.note(&mut notes, number, ChangeStep::HasOtherValue);
    build.note_if(&mut stmts, failed, notes);
    let nothing = build.block(Vec::new(), None);
    stmts.push(build.stmt(HirStmtKind::Expr(build.choose(
        build.is_on(number),
        nothing,
        expr,
    ))));
    build.expr(HirExprKind::Block(build.block(stmts, None)), Ty::Void)
}
