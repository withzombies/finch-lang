//! `L0006` (`redundant-bool-expr`): detects
//! - `if cond { return true } else { return false }` (or inverted)
//! - `if cond { true } else { false }` (or inverted)
//! - `expr == true` / `expr == false` (and `true == expr` / `false == expr`)
//!   on `Bool` operands.

use finch_sema::hir::HirCondition;
use finch_sema::{
    FuncKind, HirBlock, HirExpr, HirExprKind, HirFunction, HirStmtKind, Ty, TypedPackage,
};
use finch_syntax::ast::BinaryOp;

use crate::LintCode;
use crate::rules::{LintContext, walk_hir_block};

/// Runs `L0006` (`redundant-bool-expr`) across all non-synthesized HIR bodies in `package`.
pub fn check_package(package: &TypedPackage, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0006) {
        return;
    }
    for module in package.modules.values() {
        for func in &module.functions {
            check_function(func, ctx);
        }
        for imp in &module.impls {
            if imp.is_synthesized {
                continue;
            }
            for method in &imp.methods {
                check_function(method, ctx);
            }
        }
        for tr in &module.traits {
            for method in &tr.methods {
                check_function(method, ctx);
            }
        }
        for s in &module.structs {
            for prop in &s.computed_props {
                if ctx.should_lint_file(prop.span.file) {
                    walk_hir_block(&prop.body, &mut |e| check_expr(e, ctx));
                }
            }
        }
        for c in &module.classes {
            for prop in &c.computed_props {
                if ctx.should_lint_file(prop.span.file) {
                    walk_hir_block(&prop.body, &mut |e| check_expr(e, ctx));
                }
            }
        }
    }
}

fn check_function(func: &HirFunction, ctx: &mut LintContext<'_>) {
    if matches!(
        func.kind,
        FuncKind::SynthesizedInit
            | FuncKind::SynthesizedCopy
            | FuncKind::SynthesizedTraitMethod
            | FuncKind::TraitRequirement
    ) {
        return;
    }
    let Some(body) = &func.body else {
        return;
    };
    if !ctx.should_lint_file(func.span.file) {
        return;
    }
    walk_hir_block(body, &mut |e| check_expr(e, ctx));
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
                ctx.emit_warning(
                    LintCode::L0006,
                    expr.span,
                    "redundant boolean `if`/`else` expression",
                    "branches just return boolean literals",
                    format!("replace with `{prefix}{replacement}`"),
                );
            }
        }
        HirExprKind::Binary {
            op: BinaryOp::Eq,
            lhs,
            rhs,
        } if lhs.ty == Ty::Bool && rhs.ty == Ty::Bool => {
            let (other, lit) = match (&lhs.kind, &rhs.kind) {
                (HirExprKind::BoolLit(b), _) => (rhs.as_ref(), *b),
                (_, HirExprKind::BoolLit(b)) => (lhs.as_ref(), *b),
                _ => return,
            };
            let other_text = ctx.snippet_or(other.span, "expr");
            let replacement = if lit {
                other_text.to_string()
            } else {
                negate_text(other, other_text)
            };
            ctx.emit_warning(
                LintCode::L0006,
                expr.span,
                format!("redundant equality comparison with `{lit}`"),
                "boolean literal comparison is unnecessary",
                format!("replace with `{replacement}`"),
            );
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
    if matches!(expr.kind, HirExprKind::Binary { .. }) {
        format!("!({text})")
    } else {
        format!("!{text}")
    }
}
