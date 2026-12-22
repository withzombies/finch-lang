//! Local mistakes detectable from the typed tree. Share one walk for
//! statements, adjacent-statement patterns and comparisons.

use std::collections::BTreeMap;

use finch_diagnostics::Span;
use finch_sema::hir::{HirAssignTarget, HirCondition};
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    CallTarget, HirBlock, HirExpr, HirExprKind as Expr, HirPatternKind, HirStmt,
    HirStmtKind as Stmt, LocalId, Ty,
};
use finch_syntax::ast::{AssignOp, BinaryOp};

use super::{LintContext, values};
use crate::{CheckedModules, LintCode};

pub fn check_modules(modules: &CheckedModules, ctx: &mut LintContext<'_>) {
    ctx.for_each_body(modules, |_, body, ctx| {
        let mut pass = Checks {
            ctx,
            swaps: BTreeMap::new(),
        };
        visit::visit_block(body, &mut pass);
        for swap in pass.swaps.into_values().filter(|s| s.reads == 1) {
            swap.warn(ctx);
        }
    });
}

struct Checks<'a, 's> {
    ctx: &'a mut LintContext<'s>,
    swaps: BTreeMap<LocalId, Swap>,
}

impl Visitor<'_> for Checks<'_, '_> {
    fn enter_block(&mut self, block: &HirBlock) {
        if !self.ctx.config.is_allowed(LintCode::L0019) {
            for group in block.stmts.windows(3) {
                if let Some((id, swap)) = Swap::recognize(group) {
                    self.swaps.insert(id, swap);
                }
            }
        }
    }

    fn statement(&mut self, stmt: &HirStmt) {
        match &stmt.kind {
            // A tail expression returned by a function, an explicit `let _`,
            // and an expression followed by `?` are all different from this.
            Stmt::Expr(e) if matches!(e.ty, Ty::Result { .. }) => {
                self.ctx.emit_warning(LintCode::L0018, e.span, "discarded a `Result` without handling failure",
                    "an error here would be lost", "handle the result, propagate it with `?`, or write `let _ = ...` to discard it explicitly");
            }
            Stmt::Expr(e)
                if matches!(
                    e.kind,
                    Expr::Call {
                        target: CallTarget::StructCopy { .. },
                        ..
                    }
                ) =>
            {
                self.ctx.emit_warning(
                    LintCode::L0023,
                    e.span,
                    "the replacement struct is discarded",
                    "`copy` leaves the original value unchanged",
                    "bind, assign or return the new value",
                );
            }
            Stmt::Assign {
                target: HirAssignTarget::Local(id),
                op: AssignOp::Assign,
                value,
            } if matches!(value.kind, Expr::Local(read) if *id == read) => {
                self.ctx.emit_warning(
                    LintCode::L0020,
                    stmt.span,
                    "assignment of a local to itself",
                    "this leaves the value unchanged",
                    "check the source and destination names",
                );
            }
            Stmt::For { iterable, .. } => empty_range(iterable, self.ctx),
            _ => {}
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        if let Expr::Local(id) | Expr::Move { local: id, .. } = expr.kind
            && let Some(candidate) = self.swaps.get_mut(&id)
        {
            candidate.reads += 1;
        }
        if let Expr::If {
            conditions,
            else_branch: Some(other),
            ..
        } = &expr.kind
            && let Expr::If {
                conditions: later, ..
            } = &other.kind
            && let ([HirCondition::Expr(a)], [HirCondition::Expr(b)]) =
                (conditions.as_slice(), later.as_slice())
            && same_test(a, b)
        {
            self.ctx.emit_warning_with_candidates(
                LintCode::L0025,
                b.span,
                &[expr.span, b.span],
                "this `else if` repeats the preceding condition",
                "the first test already ruled this out",
                "check the second condition or remove the unreachable branch",
                Some((a.span, "first tested here".into())),
            );
        }
        values::check(expr, self.ctx);
        true
    }
}

// Only compare direct local reads and built-in scalar literals. Matching
// source text is insufficient for getters, calls or overloaded comparisons.
fn same_test(a: &HirExpr, b: &HirExpr) -> bool {
    fn atom(a: &HirExpr, b: &HirExpr) -> bool {
        match (&a.kind, &b.kind) {
            (Expr::Local(x), Expr::Local(y)) => {
                x == y && matches!(a.ty, Ty::Int(_) | Ty::Bool | Ty::String)
            }
            (Expr::IntLit { value: x, .. }, Expr::IntLit { value: y, .. }) => x == y,
            (Expr::StringLit(x), Expr::StringLit(y)) => x == y,
            (Expr::BoolLit(x), Expr::BoolLit(y)) => x == y,
            _ => false,
        }
    }
    match (&a.kind, &b.kind) {
        (Expr::Local(x), Expr::Local(y)) => x == y,
        (
            Expr::Binary { op, lhs, rhs },
            Expr::Binary {
                op: other,
                lhs: l,
                rhs: r,
            },
        ) => {
            op == other
                && matches!(
                    op,
                    BinaryOp::Eq
                        | BinaryOp::Ne
                        | BinaryOp::Lt
                        | BinaryOp::Le
                        | BinaryOp::Gt
                        | BinaryOp::Ge
                )
                && atom(lhs, l)
                && atom(rhs, r)
        }
        _ => false,
    }
}

fn empty_range(iterable: &HirExpr, ctx: &mut LintContext<'_>) {
    let Expr::Binary { op, lhs, rhs } = &iterable.kind else {
        return;
    };
    let (Expr::IntLit { value: lo, .. }, Expr::IntLit { value: hi, .. }) = (&lhs.kind, &rhs.kind)
    else {
        return;
    };
    if (*op == BinaryOp::RangeHalfOpen && lo >= hi) || (*op == BinaryOp::RangeClosed && lo > hi) {
        ctx.emit_warning(
            LintCode::L0026,
            iterable.span,
            "this range supplies no values to the loop",
            "the first value is already past the end",
            "check the endpoint and whether the loop should count down",
        );
    }
}

struct Swap {
    spans: [Span; 3],
    left: Span,
    right: Span,
    reads: usize,
}

impl Swap {
    fn recognize(group: &[HirStmt]) -> Option<(LocalId, Self)> {
        let [one, two, three] = group else {
            return None;
        };
        let Stmt::Let {
            pattern,
            init: Some(origin),
        } = &one.kind
        else {
            return None;
        };
        let HirPatternKind::Binding(tmp) = pattern.kind else {
            return None;
        };
        let Expr::Local(left) = origin.kind else {
            return None;
        };
        let Stmt::Assign {
            target: HirAssignTarget::Local(dst),
            op: AssignOp::Assign,
            value: next,
        } = &two.kind
        else {
            return None;
        };
        let Expr::Local(right) = next.kind else {
            return None;
        };
        let Stmt::Assign {
            target: HirAssignTarget::Local(last),
            op: AssignOp::Assign,
            value: end,
        } = &three.kind
        else {
            return None;
        };
        if *dst != left
            || *last != right
            || left == right
            || tmp == left
            || tmp == right
            || !matches!(end.kind, Expr::Local(id) if id == tmp)
            || origin.ty != next.ty
            || origin.ty != pattern.ty
        {
            return None;
        }
        Some((
            tmp,
            Self {
                spans: [one.span, two.span, three.span],
                left: origin.span,
                right: next.span,
                reads: 0,
            },
        ))
    }

    fn warn(self, ctx: &mut LintContext<'_>) {
        let [start, _, end] = self.spans;
        let (Some(left), Some(right), Some(span)) = (
            ctx.source_map.snippet(self.left),
            ctx.source_map.snippet(self.right),
            start.merge(end),
        ) else {
            return;
        };
        let replacement = format!("({left}, {right}) = ({right}, {left})");
        if ctx.emit_warning_with_candidates(
            LintCode::L0019,
            start,
            &self.spans,
            "these assignments swap two locals",
            "temporary only used for this swap",
            format!("use `{replacement}`"),
            Some((end, "temporary read here".into())),
        ) {
            ctx.fix(LintCode::L0019, start, span, replacement);
        }
    }
}
