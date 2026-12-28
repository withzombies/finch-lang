//! Operators whose two sides always run.

use finch_sema::Ty;
use finch_sema::hir::{AssignOp, BinaryOp, ChangeStep, HirExpr, HirExprKind, HirStmt, HirStmtKind};

use super::{Build, Saved, is_plain};

/// Both sides of `a + b`, which is a call for a type of a library.
fn sides(expr: &mut HirExpr) -> Option<[&mut HirExpr; 2]> {
    match &mut expr.kind {
        HirExprKind::Binary { lhs, rhs, .. } => Some([lhs, rhs]),
        HirExprKind::Call {
            receiver: Some(receiver),
            args,
            ..
        } => match args.as_mut_slice() {
            [arg] => Some([receiver, arg]),
            _ => None,
        },
        _ => None,
    }
}

/// The type of both sides.
pub(crate) fn side_type(expr: &HirExpr) -> Option<&Ty> {
    match &expr.kind {
        HirExprKind::Binary { lhs, .. } => Some(&lhs.ty),
        HirExprKind::Call {
            receiver: Some(receiver),
            args,
            ..
        } if args.len() == 1 => Some(&receiver.ty),
        _ => None,
    }
}

/// `a op b` with other operators. `op` is the written one.
pub(crate) fn operators(
    mut build: Build<'_>,
    mut expr: HirExpr,
    op: BinaryOp,
    others: Vec<(u32, BinaryOp)>,
) -> HirExpr {
    let nothing = build.truth(false);
    let Some(written) =
        sides(&mut expr).map(|sides| sides.map(|side| std::mem::replace(side, nothing.clone())))
    else {
        return expr;
    };
    let mut stmts = Vec::new();
    let [first, second] = written;
    let first = build.save(&mut stmts, "first", first);
    let second = build.save(&mut stmts, "second", second);
    if let Some([lhs, rhs]) = sides(&mut expr) {
        *lhs = build.read(&first);
        *rhs = build.read(&second);
    }
    let mut before = Vec::new();
    let mut after = Vec::new();
    let ty = expr.ty.clone();
    let value = build.save(&mut after, "value", expr);
    for &(number, other) in &others {
        note_difference(
            &mut build,
            (&mut before, &mut after),
            number,
            (op, other),
            [&first, &second, &value],
        );
    }
    before.append(&mut after);
    let written = build.block_expr(before, build.read(&value));
    debug_assert_eq!(written.ty, ty);
    let result = others
        .into_iter()
        .rev()
        .fold(written, |rest, (number, other)| {
            let form =
                build
                    .tools
                    .operation(other, build.read(&first), build.read(&second), build.span);
            build.if_on(number, form, rest)
        });
    build.block_expr(stmts, result)
}

/// Note whether `other` gives another value than `op` for these two operands.
/// What can stop the program is said before the operator runs.
fn note_difference(
    build: &mut Build<'_>,
    (before, after): (&mut Vec<HirStmt>, &mut Vec<HirStmt>),
    number: u32,
    (op, other): (BinaryOp, BinaryOp),
    [first, second, value]: [&Saved; 3],
) {
    let ty = &first.ty;
    if !is_plain(ty) {
        // A second operator would run code that the test did not ask for.
        build.note(before, number, ChangeStep::RunsOther);
        return;
    }
    let mut notes = Vec::new();
    build.note(&mut notes, number, ChangeStep::HasOtherValue);
    let is = |build: &Build<'_>, side: &Saved, op, number| {
        build.compare(op, build.read(side), build.number(number, ty))
    };
    let checked = matches!(
        op,
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem
    );
    if !checked || *ty == Ty::Float64 {
        // Neither of these can stop the program.
        let form = build
            .tools
            .operation(other, build.read(first), build.read(second), build.span);
        let form = build.save(after, "other", form);
        let differs = build.compare(BinaryOp::Ne, build.read(value), build.read(&form));
        build.note_if(after, differs, notes);
        if checked {
            // The two zeros of a float are equal and print differently.
            let mut notes = Vec::new();
            build.note(&mut notes, number, ChangeStep::RunsOther);
            let is_zero = is(build, value, BinaryOp::Eq, 0);
            build.note_if(after, is_zero, notes);
        }
        return;
    }
    let is_same = match op {
        BinaryOp::Add | BinaryOp::Sub => is(build, second, BinaryOp::Eq, 0),
        // Both stop, or both give zero, or both give `a` with the same sign.
        _ => {
            let no_zero = is(build, second, BinaryOp::Ne, 0);
            let zero = is(build, first, BinaryOp::Eq, 0);
            let zero = build.compare(BinaryOp::And, zero, no_zero);
            if op == BinaryOp::Rem {
                zero
            } else {
                let one = is(build, second, BinaryOp::Eq, 1);
                let is_same = build.compare(BinaryOp::Or, zero, one);
                if matches!(ty, Ty::Int(kind) if kind.is_signed()) {
                    let minus_one = is(build, second, BinaryOp::Eq, -1);
                    build.compare(BinaryOp::Or, is_same, minus_one)
                } else {
                    is_same
                }
            }
        }
    };
    let differs = build.not(is_same);
    build.note_if(before, differs, notes);
}

/// `a..<b` as `a...b`, and the other way. The two have different types, so the
/// other form has another end: `a..<(b + 1)` counts as far as `a...b`.
pub(crate) fn range(mut build: Build<'_>, mut expr: HirExpr, op: BinaryOp, number: u32) -> HirExpr {
    let HirExprKind::Binary { rhs, .. } = &mut expr.kind else {
        return expr;
    };
    let Ty::Int(kind) = rhs.ty else {
        return expr;
    };
    let ty = rhs.ty.clone();
    let mut stmts = Vec::new();
    let nothing = build.truth(false);
    let end = build.save(&mut stmts, "end", std::mem::replace(&mut **rhs, nothing));
    let (step, last) = if op == BinaryOp::RangeHalfOpen {
        (BinaryOp::WrapAdd, kind.max_i128())
    } else {
        (BinaryOp::WrapSub, kind.min_i128())
    };
    let one = build.number(1, &ty);
    let moved = build.plain(step, build.read(&end), one, ty.clone());
    // No number comes after the last one, and no program counts that far.
    let is_last = build.compare(BinaryOp::Eq, build.read(&end), build.number(last, &ty));
    let stays = build.block(Vec::new(), Some(build.read(&end)));
    let other = build.choose(is_last, stays, moved);
    let mut notes = Vec::new();
    build.note(&mut notes, number, ChangeStep::HasOtherValue);
    let written = build.block_expr(notes, build.read(&end));
    let result = build.if_on(number, other, written);
    **rhs = build.block_expr(stmts, result);
    expr
}

/// `x += e` with other operators, or as `x = e`. The place and the value stand
/// in each form, because the program evaluates them inside of the update.
pub(crate) fn update(build: Build<'_>, stmt: HirStmt, others: Vec<(u32, AssignOp)>) -> HirStmt {
    let mut notes = Vec::new();
    let mut forms = Vec::new();
    for (number, other) in others {
        build.note(&mut notes, number, ChangeStep::RunsOther);
        let mut copy = stmt.clone();
        build.tools.separate_closures(&mut copy);
        if let HirStmtKind::Assign { op, .. } = &mut copy.kind {
            *op = other;
        }
        forms.push((number, build.block(vec![copy], None)));
    }
    notes.push(stmt);
    let written = build.expr(HirExprKind::Block(build.block(notes, None)), Ty::Void);
    let chosen = forms
        .into_iter()
        .rev()
        .fold(written, |rest, (number, form)| {
            build.choose(build.is_on(number), form, rest)
        });
    build.stmt(HirStmtKind::Expr(chosen))
}
