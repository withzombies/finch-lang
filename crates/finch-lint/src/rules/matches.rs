//! `L0003` (`collapsible-match`): detects verbose 2-arm `match` expressions on
//! `Result` and `Optional` replaceable by standard combinators (`.unwrapOr(...)`,
//! `??`, `mapError { _ in ... }?`, `.isOk()`, `.isErr()`, `!= nil`, `== nil`).

use finch_diagnostics::Span;
use finch_sema::hir::{HirCondition, HirPatLiteral, HirStringPart};
use finch_sema::{
    CallTarget, FuncKind, HirBlock, HirExpr, HirExprKind, HirFunction, HirMatchArm, HirPattern,
    HirPatternKind, HirStmtKind, LocalId, Ty, TypedPackage, WellKnown,
};

use crate::LintCode;
use crate::rules::{LintContext, walk_hir_block, walk_hir_expr};

/// Runs `L0003` (`collapsible-match`) across all non-synthesized HIR bodies in `package`.
pub fn check_package(package: &TypedPackage, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0003) {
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
    let HirExprKind::Match { subject, arms } = &expr.kind else {
        return;
    };
    if arms.len() != 2 || arms.iter().any(|a| a.guard.is_some()) {
        return;
    }
    let (Some(a0), Some(a1)) = (arms.first(), arms.get(1)) else {
        return;
    };

    match &subject.ty {
        Ty::Result { .. } => check_result_match(expr.span, subject, a0, a1, ctx),
        Ty::Optional(_) => check_optional_match(expr.span, subject, a0, a1, ctx),
        _ => {}
    }
}

#[derive(Debug, Clone, Copy)]
enum PayloadPat {
    Wildcard,
    Binding(LocalId),
}

fn classify_result_arm(pat: &HirPattern) -> Option<(bool, PayloadPat)> {
    let HirPatternKind::EnumCase {
        case_name, args, ..
    } = &pat.kind
    else {
        return None;
    };
    let is_ok = match case_name.as_str() {
        "ok" => true,
        "err" => false,
        _ => return None,
    };
    if args.len() != 1 {
        return None;
    }
    let payload = match &args.first()?.kind {
        HirPatternKind::Wildcard => PayloadPat::Wildcard,
        HirPatternKind::Binding(id) => PayloadPat::Binding(*id),
        _ => return None,
    };
    Some((is_ok, payload))
}

fn classify_optional_arm(pat: &HirPattern) -> Option<Option<PayloadPat>> {
    match &pat.kind {
        HirPatternKind::Literal(HirPatLiteral::Nil) => Some(None),
        HirPatternKind::EnumCase {
            case_name, args, ..
        } if case_name == "none" && args.is_empty() => Some(None),
        HirPatternKind::EnumCase {
            case_name, args, ..
        } if case_name == "some" && args.len() == 1 => {
            let payload = match &args.first()?.kind {
                HirPatternKind::Wildcard => PayloadPat::Wildcard,
                HirPatternKind::Binding(id) => PayloadPat::Binding(*id),
                _ => return None,
            };
            Some(Some(payload))
        }
        _ => None,
    }
}

fn check_result_match(
    match_span: Span,
    subject: &HirExpr,
    a0: &HirMatchArm,
    a1: &HirMatchArm,
    ctx: &mut LintContext<'_>,
) {
    let (Some((ok0, pat0)), Some((ok1, pat1))) = (
        classify_result_arm(&a0.pattern),
        classify_result_arm(&a1.pattern),
    ) else {
        return;
    };
    if ok0 == ok1 {
        return;
    }
    let (ok_pat, ok_arm, err_pat, err_arm) = if ok0 {
        (pat0, a0, pat1, a1)
    } else {
        (pat1, a1, pat0, a0)
    };

    let subj = ctx.snippet_or(subject.span, "result");

    // 1. Boolean literal arms: `.ok(_) => true; .err(_) => false` -> `.isOk()` / `.isErr()`
    if let (Some((ok_bool, ok_ret)), Some((err_bool, err_ret))) =
        (as_bool_arm(&ok_arm.body), as_bool_arm(&err_arm.body))
        && ok_bool != err_bool
        && ok_ret == err_ret
    {
        let method = if ok_bool { "isOk()" } else { "isErr()" };
        let prefix = if ok_ret { "return " } else { "" };
        ctx.emit_warning(
            LintCode::L0003,
            match_span,
            "collapsible `match` on `Result` returning boolean literals",
            "can be simplified with a boolean helper method",
            format!("replace with `{prefix}{subj}.{method}`"),
        );
        return;
    }

    // 2. `case let .ok(v) => v; case .err(_) => d` -> `x.unwrapOr(d)`
    if let PayloadPat::Binding(ok_id) = ok_pat
        && matches!(unwrap_single_expr(&ok_arm.body).kind, HirExprKind::Local(id) if id == ok_id)
        && let Some(default_expr) = as_pure_value_expr(&err_arm.body)
        && !payload_used_in_expr(err_pat, default_expr)
    {
        let default_text = ctx.snippet_or(default_expr.span, "defaultValue");
        ctx.emit_warning(
            LintCode::L0003,
            match_span,
            "collapsible `match` on `Result` supplying a fallback value",
            "can be simplified with `.unwrapOr(...)`",
            format!("replace with `{subj}.unwrapOr({default_text})`"),
        );
        return;
    }

    // 3. `case .ok(_) => {}; case .err(_) => return .err(e)` -> `let _ = x.mapError { _ in e }?`
    if is_empty_void(&ok_arm.body)
        && let Some(err_val) = as_return_result_err(&err_arm.body, ctx)
        && !payload_used_in_expr(err_pat, err_val)
    {
        let err_text = ctx.snippet_or(err_val.span, "err");
        ctx.emit_warning(
            LintCode::L0003,
            match_span,
            "collapsible `match` on `Result` discarding `.ok` and mapping `.err`",
            "can be simplified with `.mapError` and `?`",
            format!("replace with `let _ = {subj}.mapError {{ _ in {err_text} }}?`"),
        );
    }
}

fn check_optional_match(
    match_span: Span,
    subject: &HirExpr,
    a0: &HirMatchArm,
    a1: &HirMatchArm,
    ctx: &mut LintContext<'_>,
) {
    let (Some(c0), Some(c1)) = (
        classify_optional_arm(&a0.pattern),
        classify_optional_arm(&a1.pattern),
    ) else {
        return;
    };
    let (some_pat, some_arm, nil_arm) = match (c0, c1) {
        (Some(p), None) => (p, a0, a1),
        (None, Some(p)) => (p, a1, a0),
        _ => return,
    };

    let subj = ctx.snippet_or(subject.span, "value");

    // 1. Boolean literal arms: `.some(_) => true; nil => false` -> `x != nil` / `x == nil`
    if let (Some((some_bool, some_ret)), Some((nil_bool, nil_ret))) =
        (as_bool_arm(&some_arm.body), as_bool_arm(&nil_arm.body))
        && some_bool != nil_bool
        && some_ret == nil_ret
    {
        let op = if some_bool { "!=" } else { "==" };
        let prefix = if some_ret { "return " } else { "" };
        ctx.emit_warning(
            LintCode::L0003,
            match_span,
            "collapsible `match` on optional returning boolean literals",
            "can be simplified with a `nil` comparison",
            format!("replace with `{prefix}{subj} {op} nil`"),
        );
        return;
    }

    // 2. `case let .some(v) => v; case nil => d` -> `x ?? d`
    if let PayloadPat::Binding(some_id) = some_pat
        && matches!(unwrap_single_expr(&some_arm.body).kind, HirExprKind::Local(id) if id == some_id)
        && let Some(default_expr) = as_pure_value_expr(&nil_arm.body)
    {
        let default_text = ctx.snippet_or(default_expr.span, "defaultValue");
        ctx.emit_warning(
            LintCode::L0003,
            match_span,
            "collapsible `match` on optional supplying a fallback value",
            "can be simplified with `??`",
            format!("replace with `{subj} ?? {default_text}`"),
        );
    }
}

fn unwrap_single_expr(mut expr: &HirExpr) -> &HirExpr {
    loop {
        match &expr.kind {
            HirExprKind::Block(block) if block.stmts.is_empty() => {
                if let Some(tail) = &block.tail_expr {
                    expr = tail;
                    continue;
                }
                break;
            }
            HirExprKind::Block(block) if block.stmts.len() == 1 && block.tail_expr.is_none() => {
                if let Some(stmt) = block.stmts.first()
                    && let HirStmtKind::Expr(inner) = &stmt.kind
                {
                    expr = inner;
                    continue;
                }
                break;
            }
            _ => break,
        }
    }
    expr
}

/// Returns `Some((bool_val, is_return))` for `true`/`false` or `return true`/`return false`.
fn as_bool_arm(expr: &HirExpr) -> Option<(bool, bool)> {
    let inner = unwrap_single_expr(expr);
    if let HirExprKind::BoolLit(b) = inner.kind {
        return Some((b, false));
    }
    if let HirExprKind::Block(block) = &inner.kind
        && block.stmts.len() == 1
        && block.tail_expr.is_none()
        && let HirStmtKind::Return(Some(ret_expr)) = &block.stmts.first()?.kind
        && let HirExprKind::BoolLit(b) = unwrap_single_expr(ret_expr).kind
    {
        return Some((b, true));
    }
    None
}

fn is_empty_void(expr: &HirExpr) -> bool {
    match unwrap_single_expr(expr).kind {
        HirExprKind::Block(ref b) => b.stmts.is_empty() && b.tail_expr.is_none(),
        HirExprKind::Tuple(ref elems) => elems.is_empty(),
        _ => false,
    }
}

fn as_pure_value_expr(expr: &HirExpr) -> Option<&HirExpr> {
    let inner = unwrap_single_expr(expr);
    if let HirExprKind::Block(b) = &inner.kind
        && (!b.stmts.is_empty() || b.tail_expr.is_none())
    {
        return None;
    }
    if contains_control_flow(inner) {
        return None;
    }
    Some(inner)
}

fn as_return_result_err<'a>(expr: &'a HirExpr, ctx: &LintContext<'_>) -> Option<&'a HirExpr> {
    let inner = unwrap_single_expr(expr);
    let HirExprKind::Block(block) = &inner.kind else {
        return None;
    };
    if block.stmts.len() != 1 || block.tail_expr.is_some() {
        return None;
    }
    let HirStmtKind::Return(Some(ret_val)) = &block.stmts.first()?.kind else {
        return None;
    };
    let ret_inner = unwrap_single_expr(ret_val);
    let HirExprKind::Call {
        target: CallTarget::EnumVariant { enum_def, tag },
        args,
        ..
    } = &ret_inner.kind
    else {
        return None;
    };
    if *enum_def != WellKnown::Result.def_id() || args.len() != 1 {
        return None;
    }
    let is_err_variant = match ctx.source_map.snippet(ret_inner.span) {
        Some(snip) => {
            let head = snip.split('(').next().unwrap_or("").trim();
            head.ends_with(".err")
        }
        None => *tag == 1,
    };
    if is_err_variant { args.first() } else { None }
}

fn payload_used_in_expr(pat: PayloadPat, expr: &HirExpr) -> bool {
    let PayloadPat::Binding(target_id) = pat else {
        return false;
    };
    let mut used = false;
    walk_hir_expr(expr, &mut |e| {
        if matches!(e.kind, HirExprKind::Local(id) if id == target_id) {
            used = true;
        }
    });
    used
}

fn contains_control_flow(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::Block(b) => block_contains_control_flow(b),
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            conditions.iter().any(cond_contains_control_flow)
                || block_contains_control_flow(then_branch)
                || else_branch.as_deref().is_some_and(contains_control_flow)
        }
        HirExprKind::Match { subject, arms } => {
            contains_control_flow(subject)
                || arms.iter().any(|a| {
                    a.guard.as_ref().is_some_and(contains_control_flow)
                        || contains_control_flow(&a.body)
                })
        }
        HirExprKind::Call {
            callee,
            receiver,
            args,
            ..
        } => {
            callee.as_deref().is_some_and(contains_control_flow)
                || receiver.as_deref().is_some_and(contains_control_flow)
                || args.iter().any(contains_control_flow)
        }
        HirExprKind::Unary { operand, .. }
        | HirExprKind::FieldAccess {
            receiver: operand, ..
        }
        | HirExprKind::ComputedPropAccess {
            receiver: operand, ..
        }
        | HirExprKind::TupleIndex {
            receiver: operand, ..
        }
        | HirExprKind::OptionalChainField {
            receiver: operand, ..
        }
        | HirExprKind::OptionalChainTupleIndex {
            receiver: operand, ..
        }
        | HirExprKind::Propagate(operand)
        | HirExprKind::ForceUnwrap(operand)
        | HirExprKind::BoxExistential { inner: operand, .. }
        | HirExprKind::Expect { expr: operand, .. } => contains_control_flow(operand),
        HirExprKind::Binary { lhs, rhs, .. }
        | HirExprKind::Index {
            receiver: lhs,
            index: rhs,
            ..
        } => contains_control_flow(lhs) || contains_control_flow(rhs),
        HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
            elems.iter().any(contains_control_flow)
        }
        HirExprKind::DictLit(entries) => entries
            .iter()
            .any(|(k, v)| contains_control_flow(k) || contains_control_flow(v)),
        HirExprKind::OptionalChainCall { receiver, args, .. } => {
            contains_control_flow(receiver) || args.iter().any(contains_control_flow)
        }
        HirExprKind::InterpolatedString(parts) => parts.iter().any(|p| match p {
            HirStringPart::Expr(e) => contains_control_flow(e),
            HirStringPart::Literal(_) => false,
        }),
        // Closures capture their own `return`.
        HirExprKind::Closure { .. } => false,
        _ => false,
    }
}

fn cond_contains_control_flow(cond: &HirCondition) -> bool {
    match cond {
        HirCondition::Expr(e)
        | HirCondition::Let { value: e, .. }
        | HirCondition::Case { value: e, .. } => contains_control_flow(e),
    }
}

fn block_contains_control_flow(block: &HirBlock) -> bool {
    for stmt in &block.stmts {
        match &stmt.kind {
            HirStmtKind::Return(_) | HirStmtKind::Break | HirStmtKind::Continue => return true,
            HirStmtKind::Let { init: Some(e), .. }
            | HirStmtKind::Var { init: Some(e), .. }
            | HirStmtKind::ParLet { init: e, .. }
            | HirStmtKind::Assign { value: e, .. }
            | HirStmtKind::Expr(e) => {
                if contains_control_flow(e) {
                    return true;
                }
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                if conditions.iter().any(cond_contains_control_flow)
                    || block_contains_control_flow(else_body)
                {
                    return true;
                }
            }
            HirStmtKind::While { conditions, body } => {
                if conditions.iter().any(cond_contains_control_flow)
                    || block_contains_control_flow(body)
                {
                    return true;
                }
            }
            HirStmtKind::For { iterable, body, .. } => {
                if contains_control_flow(iterable) || block_contains_control_flow(body) {
                    return true;
                }
            }
            HirStmtKind::Let { init: None, .. } | HirStmtKind::Var { init: None, .. } => {}
        }
    }
    block
        .tail_expr
        .as_deref()
        .is_some_and(contains_control_flow)
}
