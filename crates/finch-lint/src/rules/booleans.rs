//! `L0006` (`redundant-bool-expr`): detects
//! - `if cond { return true } else { return false }` (or inverted)
//! - `if cond { true } else { false }` (or inverted)
//! - `expr == true` / `expr == false` (and `true == expr` / `false == expr`)
//!   on `Bool` operands.

use super::values::simple;
use finch_sema::hir::HirCondition;
use finch_sema::{HirBlock, HirExpr, HirExprKind, HirStmtKind, Ty};
use finch_syntax::ast::{BinaryOp, UnaryOp};

use crate::rules::{LintContext, walk_hir_block};
use crate::{CheckedModules, LintCode};

/// Runs `L0006` (`redundant-bool-expr`) across all non-synthesized HIR bodies in `modules`.
pub fn check_modules(modules: &CheckedModules, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0006) {
        return;
    }
    ctx.for_each_body(modules, |_, body, ctx| {
        walk_hir_block(body, &mut |e| check_expr(e, ctx))
    });
}

fn check_expr(expr: &HirExpr, ctx: &mut LintContext<'_>) {
    match &expr.kind {
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch: Some(else_expr),
        } => {
            if conditions.len() != 1 {
                return;
            }
            let Some(HirCondition::Expr(cond)) = conditions.first() else {
                return;
            };
            let HirExprKind::Block(else_block) = &else_expr.kind else {
                return;
            };
            if let (Some((then_val, then_ret)), Some((else_val, else_ret))) =
                (as_bool_block(then_branch), as_bool_block(else_block))
                && then_val != else_val
                && then_ret == else_ret
            {
                let cond_text = ctx.snippet_or(cond.span, "cond");
                let replacement = if then_val {
                    cond_text.to_string()
                } else {
                    negate_text(cond, cond_text)
                };
                let prefix = if then_ret { "return " } else { "" };
                if ctx.emit_warning(
                    LintCode::L0006,
                    expr.span,
                    "redundant boolean `if`/`else` expression",
                    "branches just return boolean literals",
                    format!("replace with `{prefix}{replacement}`"),
                ) && simple(cond)
                {
                    ctx.fix(
                        LintCode::L0006,
                        expr.span,
                        expr.span,
                        format!("{prefix}{replacement}"),
                    );
                }
            }
        }
        HirExprKind::Binary {
            op: op @ (BinaryOp::Eq | BinaryOp::Ne),
            lhs,
            rhs,
        } if lhs.ty == Ty::Bool && rhs.ty == Ty::Bool => {
            let (other, lit) = match (&lhs.kind, &rhs.kind) {
                (HirExprKind::BoolLit(b), _) => (rhs.as_ref(), *b),
                (_, HirExprKind::BoolLit(b)) => (lhs.as_ref(), *b),
                _ => return,
            };
            let other_text = ctx.snippet_or(other.span, "expr");
            let replacement = if lit == (*op == BinaryOp::Eq) {
                if simple(other) {
                    other_text.to_owned()
                } else {
                    format!("({other_text})")
                }
            } else {
                negate_text(other, other_text)
            };
            if ctx.emit_warning(
                LintCode::L0006,
                expr.span,
                format!("redundant comparison with `{lit}`"),
                "boolean literal comparison is unnecessary",
                format!("replace with `{replacement}`"),
            ) {
                ctx.fix(LintCode::L0006, expr.span, expr.span, replacement);
            }
        }
        HirExprKind::Unary {
            op: UnaryOp::Not,
            operand,
        } => {
            if let HirExprKind::Unary {
                op: UnaryOp::Not,
                operand: inner,
            } = &operand.kind
                && let Some(text) = ctx.source_map.snippet(inner.span)
            {
                let replacement = if simple(inner) {
                    text.to_owned()
                } else {
                    format!("({text})")
                };
                if ctx.emit_warning(
                    LintCode::L0006,
                    expr.span,
                    "double negation of a boolean",
                    "two negations cancel",
                    format!("replace with `{replacement}`"),
                ) {
                    ctx.fix(LintCode::L0006, expr.span, expr.span, replacement);
                }
            }
        }
        _ => {}
    }
}

fn as_bool_block(block: &HirBlock) -> Option<(bool, bool)> {
    if block.stmts.len() == 1 && block.tail_expr.is_none() {
        match &block.stmts.first()?.kind {
            HirStmtKind::Return(Some(e)) => {
                if let HirExprKind::BoolLit(b) = e.kind {
                    return Some((b, true));
                }
            }
            HirStmtKind::Expr(e) => {
                if let HirExprKind::BoolLit(b) = e.kind {
                    return Some((b, false));
                }
            }
            _ => {}
        }
    } else if block.stmts.is_empty()
        && let Some(tail) = &block.tail_expr
        && let HirExprKind::BoolLit(b) = tail.kind
    {
        return Some((b, false));
    }
    None
}

fn negate_text(expr: &HirExpr, text: &str) -> String {
    if !simple(expr) {
        format!("!({text})")
    } else {
        format!("!{text}")
    }
}
