//! L0017, L0021, L0022 and L0024. Match the compiler's built-in types and
//! local identities. A method named count or a user-defined equality may
//! have side effects, even if two expressions look the same.

use finch_sema::hir::HirCondition;
use finch_sema::{HirExpr, HirExprKind as Expr, Ty, WellKnown};
use finch_syntax::ast::BinaryOp as Op;

use super::LintContext;
use crate::LintCode;

pub(super) fn check(e: &HirExpr, ctx: &mut LintContext<'_>) {
    match &e.kind {
        Expr::Binary { op, lhs, rhs } => {
            if matches!(op, Op::And | Op::Or) {
                boolean_operand(e, *op, lhs, rhs, ctx);
            } else if matches!(op, Op::Eq | Op::Ne | Op::Lt | Op::Gt | Op::Le | Op::Ge) {
                if same_local(lhs, rhs) && matches!(lhs.ty, Ty::Int(_) | Ty::String | Ty::Bool) {
                    let answer = matches!(op, Op::Eq | Op::Le | Op::Ge);
                    ctx.emit_warning(
                        LintCode::L0021,
                        e.span,
                        format!("this comparison of a local with itself is always `{answer}`"),
                        "the operands are the same binding",
                        "check which value belongs on the other side of the comparison",
                    );
                }
                empty(e, *op, lhs, rhs, ctx);
            }
        }
        Expr::If {
            conditions,
            then_branch,
            else_branch: Some(other),
        } => {
            let [HirCondition::Let { local, value }] = conditions.as_slice() else {
                return;
            };
            let Expr::Block(other) = &other.kind else {
                return;
            };
            let (Some(yes), Some(no)) = (&then_branch.tail_expr, &other.tail_expr) else {
                return;
            };
            if !then_branch.stmts.is_empty()
                || !other.stmts.is_empty()
                || !matches!(yes.kind, Expr::Local(id) if id == *local)
                || !matches!(&value.ty, Ty::Optional(inner) if **inner == e.ty)
                || no.ty != e.ty
            {
                return;
            }
            let Some(a) = ctx.source_map.snippet(value.span) else {
                return;
            };
            let Some(b) = ctx.source_map.snippet(no.span) else {
                return;
            };
            let help = format!("use `{a} ?? {b}` to evaluate the fallback only when needed");
            if ctx.emit_warning(
                LintCode::L0024,
                e.span,
                "this `if let` just supplies a default",
                "the success branch returns the bound value",
                help,
            ) && simple(value)
                && simple(no)
            {
                ctx.fix(LintCode::L0024, e.span, e.span, format!("({a} ?? {b})"));
            }
        }
        _ => {}
    }
}

fn same_local(lhs: &HirExpr, rhs: &HirExpr) -> bool {
    matches!((&lhs.kind, &rhs.kind), (Expr::Local(a), Expr::Local(b)) if a == b)
}

/// Bare expressions that stay unambiguous when inserted at another precedence.
pub(super) fn simple(expr: &HirExpr) -> bool {
    matches!(
        expr.kind,
        Expr::Local(_)
            | Expr::ModuleLet(_)
            | Expr::Unary {
                op: finch_syntax::ast::UnaryOp::Not,
                ..
            }
            | Expr::IntLit { .. }
            | Expr::BoolLit(_)
            | Expr::StringLit(_)
            | Expr::FieldAccess { .. }
            | Expr::ComputedPropAccess { .. }
            | Expr::Index { .. }
            | Expr::Call { .. }
            | Expr::TupleIndex { .. }
            | Expr::ForceUnwrap(_)
            | Expr::Propagate(_)
    )
}

fn empty(e: &HirExpr, op: Op, lhs: &HirExpr, rhs: &HirExpr, ctx: &mut LintContext<'_>) {
    let (count, negate) = match (&lhs.kind, op, &rhs.kind) {
        (_, Op::Eq, Expr::IntLit { value: 0, .. }) => (lhs, false),
        (Expr::IntLit { value: 0, .. }, Op::Eq, _) => (rhs, false),
        (_, Op::Gt | Op::Ne, Expr::IntLit { value: 0, .. }) => (lhs, true),
        (Expr::IntLit { value: 0, .. }, Op::Lt | Op::Ne, _) => (rhs, true),
        _ => return,
    };
    let Expr::FieldAccess {
        receiver,
        field_name,
        ..
    } = &count.kind
    else {
        return;
    };
    let builtin = matches!(
        receiver.ty,
        Ty::String | Ty::Array(_) | Ty::Dict(..) | Ty::Set(_)
    ) || matches!(receiver.ty, Ty::Opaque { def, .. } if WellKnown::is_string_view(def));
    if !builtin || field_name != "count" {
        return;
    }
    // Reuse the access as written, including grouping on the receiver.
    let Some(base) = ctx
        .source_map
        .snippet(count.span)
        .and_then(|s| s.strip_suffix(".count"))
    else {
        return;
    };
    let replacement = format!("{}{base}.isEmpty", if negate { "!" } else { "" });
    if ctx.emit_warning(
        LintCode::L0017,
        e.span,
        "use `isEmpty` to test for an empty collection or string",
        "only emptiness matters here",
        format!("replace with `{replacement}`"),
    ) {
        ctx.fix(LintCode::L0017, e.span, e.span, replacement);
    }
}

fn boolean_operand(e: &HirExpr, op: Op, lhs: &HirExpr, rhs: &HirExpr, ctx: &mut LintContext<'_>) {
    let identity = op == Op::And;
    let keep = match (&lhs.kind, &rhs.kind) {
        // x && true, x || false, true && x, false || x
        (_, Expr::BoolLit(b)) if *b == identity => lhs,
        (Expr::BoolLit(b), _) if *b == identity => rhs,
        _ if same_local(lhs, rhs) => lhs,
        // A literal on the left can short-circuit the right side. Never
        // remove a potentially effectful left operand from `work() && false`.
        (Expr::BoolLit(_), _) => {
            ctx.emit_warning(
                LintCode::L0022,
                e.span,
                "the right operand can never run",
                "the left operand determines the result",
                "check the condition or remove the unreachable operand",
            );
            return;
        }
        _ => return,
    };
    let Some(text) = ctx.source_map.snippet(keep.span) else {
        return;
    };
    let replacement = if simple(keep) {
        text.to_owned()
    } else {
        format!("({text})")
    };
    if ctx.emit_warning(
        LintCode::L0022,
        e.span,
        "one operand leaves this condition unchanged",
        "redundant boolean operand",
        format!("replace with `{replacement}`"),
    ) {
        ctx.fix(LintCode::L0022, e.span, e.span, replacement);
    }
}
