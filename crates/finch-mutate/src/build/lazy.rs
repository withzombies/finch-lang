//! `a && b` and `a || b`, whose right side does not always run.

use finch_sema::Ty;
use finch_sema::hir::{BinaryOp, ChangeStep, HirExpr, HirExprKind};

use super::{Build, is_effect_free};

/// The other forms of `a && b` or `a || b`.
#[derive(Default)]
pub(crate) struct LazyForms {
    pub other_operator: Option<u32>,
    pub only_first: Option<u32>,
    pub only_second: Option<u32>,
}

impl LazyForms {
    pub(crate) fn is_some(&self) -> bool {
        let all = [self.other_operator, self.only_first, self.only_second];
        all.iter().any(Option::is_some)
    }
}

/// `b` stands once in the result, behind a question of its own:
///
/// ```text
/// let a = if on(only second) { true } else { .. };
/// let runs = if on(other operator) { !a } else if on(only first) { false } else { a };
/// let v = if runs { b } else { a };
/// ```
///
/// That is `a && b`. For `a || b` each fixed value and each question is the
/// opposite. In every form `a` is the result if `b` does not run.
pub(crate) fn lazy(
    mut build: Build<'_>,
    expr: HirExpr,
    forms: LazyForms,
    (is_first_free, is_second_free): (bool, bool),
) -> HirExpr {
    let HirExprKind::Binary { op, lhs, rhs } = expr.kind else {
        return expr;
    };
    let is_and = op == BinaryOp::And;
    // What `a` has to be so that `b` runs.
    let goes_on = |build: &Build<'_>, value: HirExpr| {
        if is_and { value } else { build.not(value) }
    };
    let [other_operator, only_first, only_second] =
        [forms.other_operator, forms.only_first, forms.only_second];
    let mut stmts = Vec::new();
    let mut first = *lhs;
    if let Some(number) = only_second {
        if !is_first_free {
            build.note(&mut stmts, number, ChangeStep::RunsOther);
        }
        first = build.if_on(number, build.truth(is_and), first);
    }
    let first = build.save(&mut stmts, "first", first);

    let mut runs = goes_on(&build, build.read(&first));
    if let Some(number) = only_first {
        runs = build.if_on(number, build.truth(false), runs);
    }
    if let Some(number) = other_operator {
        let opposite = build.not(goes_on(&build, build.read(&first)));
        runs = build.if_on(number, opposite, runs);
    }
    let runs = build.save(&mut stmts, "runs", runs);

    // Before `b`, which can end the function.
    let note_all = |build: &Build<'_>, numbers: [Option<u32>; 2], step| {
        let mut notes = Vec::new();
        for number in numbers.into_iter().flatten() {
            build.note(&mut notes, number, step);
        }
        notes
    };
    let would_run = note_all(&build, [other_operator, only_second], ChangeStep::RunsOther);
    if !would_run.is_empty() {
        let stops = build.not(goes_on(&build, build.read(&first)));
        build.note_if(&mut stmts, stops, would_run);
    }
    let would_skip = note_all(&build, [other_operator, only_first], ChangeStep::RunsOther);
    if !is_second_free && !would_skip.is_empty() {
        let goes_on = goes_on(&build, build.read(&first));
        build.note_if(&mut stmts, goes_on, would_skip);
    }

    let second = build.block(Vec::new(), Some(*rhs));
    let value = build.choose(build.read(&runs), second, build.read(&first));
    let value = build.save(&mut stmts, "value", value);
    // If `b` ran, `a` is the result without it.
    let differs = note_all(
        &build,
        [other_operator, only_first],
        ChangeStep::HasOtherValue,
    );
    if !differs.is_empty() {
        let is_other = build.plain(
            BinaryOp::Ne,
            build.read(&value),
            build.read(&first),
            Ty::Bool,
        );
        build.note_if(&mut stmts, is_other, differs);
    }
    let result = build.read(&value);
    build.block_expr(stmts, result)
}

/// What [`lazy`] needs to know of both sides before anything in them changes.
pub(crate) fn free_sides(expr: &HirExpr) -> (bool, bool) {
    match &expr.kind {
        HirExprKind::Binary { lhs, rhs, .. } => (is_effect_free(lhs), is_effect_free(rhs)),
        _ => (false, false),
    }
}
