//! `guard let x = e else { #expect(false); return }` is `let x = #require(e)`.
//! The long form cannot say what was missing or which error there was.

use finch_diagnostics::Span;
use finch_sema::hir::{CheckKind, HirCondition};
use finch_sema::{
    CallTarget, HirBlock, HirExpr, HirExprKind as Expr, HirPattern, HirPatternKind, HirStmt,
    HirStmtKind as Stmt, WellKnown,
};

use super::LintContext;
use crate::LintCode;

pub(crate) fn check(stmt: &HirStmt, ctx: &mut LintContext<'_>) {
    let Stmt::Guard {
        conditions,
        else_body,
    } = &stmt.kind
    else {
        return;
    };
    let [condition] = conditions.as_slice() else {
        return;
    };
    if !only_fails(else_body) {
        return;
    }
    let Some((name, value)) = parts(condition, stmt.span) else {
        return;
    };
    let edit = replacement(name, value.span, ctx);
    if ctx.emit_warning(
        LintCode::L0032,
        stmt.span,
        "this guard only fails the test",
        "`#expect(false)` does not say what was wrong",
        "use `#require(...)`. It gives the value or ends the test, and shows what it found",
    ) && let Some(edit) = edit
    {
        ctx.fix(LintCode::L0032, stmt.span, stmt.span, edit);
    }
}

/// `#expect(false)`, and then nothing but the way out.
pub(super) fn only_fails(body: &HirBlock) -> bool {
    let tail = body.tail_expr.as_deref();
    let [first, rest @ ..] = body.stmts.as_slice() else {
        return false;
    };
    // `return #expect(false)`
    if let Stmt::Return(Some(value)) = &first.kind {
        return rest.is_empty() && tail.is_none() && is_failure(value);
    }
    matches!(&first.kind, Stmt::Expr(first) if is_failure(first))
        && tail.is_none()
        && match rest {
            [last] => match &last.kind {
                Stmt::Return(value) => value.as_ref().is_none_or(is_fixed),
                Stmt::Break | Stmt::Continue => true,
                _ => false,
            },
            _ => false,
        }
}

/// `#expect(false)`.
pub(super) fn is_failure(check: &HirExpr) -> bool {
    matches!(
        &check.kind,
        Expr::Check { kind: CheckKind::Expect, expr, .. }
            if matches!(expr.kind, Expr::BoolLit(false))
    )
}

/// The value of a `return` that nobody misses when the test ends here.
fn is_fixed(value: &HirExpr) -> bool {
    match &value.kind {
        Expr::NilLit
        | Expr::BoolLit(_)
        | Expr::IntLit { .. }
        | Expr::FloatLit(_)
        | Expr::StringLit(_)
        | Expr::EnumUnit { .. }
        | Expr::Local(_) => true,
        Expr::Tuple(parts) | Expr::ArrayLit(parts) => parts.iter().all(is_fixed),
        Expr::Call {
            target: CallTarget::EnumVariant { .. },
            args,
            ..
        } => args.iter().all(is_fixed),
        _ => false,
    }
}

/// What the guard binds, if anything, and the value it takes apart.
fn parts(condition: &HirCondition, guard: Span) -> Option<(Option<Span>, &HirExpr)> {
    // The name and its type are what stands between `let` and `=`.
    if let Some((_, value)) = condition.optional_binding() {
        return (guard.start < value.span.start).then_some((Some(guard), value));
    }
    match condition {
        HirCondition::Expr(value) => Some((None, value)),
        HirCondition::Case { pattern, value } => {
            let HirPatternKind::EnumCase {
                enum_def,
                case_name,
                args,
                ..
            } = &pattern.kind
            else {
                return None;
            };
            let holds_value = (*enum_def == WellKnown::Optional.def_id() && case_name == "some")
                || (*enum_def == WellKnown::Result.def_id() && case_name == "ok");
            let [inside] = args.as_slice() else {
                return None;
            };
            if !holds_value || !always_matches(inside) {
                return None;
            }
            let name = !matches!(inside.kind, HirPatternKind::Wildcard);
            Some((name.then_some(inside.span), value))
        }
    }
}

pub(super) fn always_matches(pattern: &HirPattern) -> bool {
    match &pattern.kind {
        HirPatternKind::Wildcard | HirPatternKind::Binding(_) => true,
        HirPatternKind::Tuple(parts) => parts.iter().all(always_matches),
        _ => false,
    }
}

fn replacement(name: Option<Span>, value: Span, ctx: &LintContext<'_>) -> Option<String> {
    let value_text = ctx.source_map.snippet(value)?;
    let Some(name) = name else {
        return Some(format!("#require({value_text})"));
    };
    let text = if name.start < value.start && name.end > value.end {
        let head = ctx
            .source_map
            .snippet(Span::new(name.file, name.start, value.start))?;
        head.strip_prefix("guard")?
            .trim_start()
            .strip_prefix("let")?
            .trim()
            .strip_suffix('=')?
            .trim_end()
    } else {
        ctx.source_map.snippet(name)?
    };
    Some(format!("let {text} = #require({value_text})"))
}
