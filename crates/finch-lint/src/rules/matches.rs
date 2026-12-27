//! `L0003` (`collapsible-match`): detects verbose 2-arm `match` expressions on
//! `Result` and `Optional` replaceable by standard combinators (`.unwrapOr(...)`,
//! `??`, `mapError { _ in ... }?`, `.isOk()`, `.isErr()`, `!= nil`, `== nil`).

use finch_diagnostics::Span;
use finch_sema::hir::HirPatLiteral;
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    CallTarget, HirExpr, HirExprKind, HirMatchArm, HirPattern, HirPatternKind, HirStmt,
    HirStmtKind, LocalId, Ty, WellKnown,
};

use crate::LintCode;
use crate::rules::{LintContext, walk_hir_expr};

pub(crate) fn check_expr(expr: &HirExpr, ctx: &mut LintContext<'_>) {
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

// The cases of `Optional` and `Result` in the order of the prelude. A test
// compares them with the checked prelude.
const OPTIONAL_NONE: u32 = 0;
const OPTIONAL_SOME: u32 = 1;
const RESULT_OK: u32 = 0;
const RESULT_ERR: u32 = 1;

#[derive(Debug, Clone, Copy)]
enum PayloadPat {
    Wildcard,
    Binding(LocalId),
}

/// The case that an arm selects and what it does with the one value inside.
/// The subject has passed the type check, so the tag belongs to its type.
fn case_of(pat: &HirPattern) -> Option<(u32, Option<PayloadPat>)> {
    let (tag, args) = match &pat.kind {
        HirPatternKind::Literal(HirPatLiteral::Nil) => return Some((OPTIONAL_NONE, None)),
        HirPatternKind::EnumCase { tag, args, .. } => (*tag, args.as_slice()),
        _ => return None,
    };
    let payload = match args {
        [] => None,
        [arg] => Some(match arg.kind {
            HirPatternKind::Wildcard => PayloadPat::Wildcard,
            HirPatternKind::Binding(id) => PayloadPat::Binding(id),
            _ => return None,
        }),
        _ => return None,
    };
    Some((tag, payload))
}

fn check_result_match(
    match_span: Span,
    subject: &HirExpr,
    a0: &HirMatchArm,
    a1: &HirMatchArm,
    ctx: &mut LintContext<'_>,
) {
    let (ok_pat, ok_arm, err_pat, err_arm) = match (case_of(&a0.pattern), case_of(&a1.pattern)) {
        (Some((RESULT_OK, Some(ok))), Some((RESULT_ERR, Some(err)))) => (ok, a0, err, a1),
        (Some((RESULT_ERR, Some(err))), Some((RESULT_OK, Some(ok)))) => (ok, a1, err, a0),
        _ => return,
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
        && let Some(err_val) = as_return_result_err(&err_arm.body)
        && !contains_move(err_val)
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
    let (some_pat, some_arm, nil_arm) = match (case_of(&a0.pattern), case_of(&a1.pattern)) {
        (Some((OPTIONAL_SOME, Some(p))), Some((OPTIONAL_NONE, None))) => (p, a0, a1),
        (Some((OPTIONAL_NONE, None)), Some((OPTIONAL_SOME, Some(p)))) => (p, a1, a0),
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
    if contains_control_flow(inner) || contains_move(inner) {
        return None;
    }
    Some(inner)
}

fn as_return_result_err(expr: &HirExpr) -> Option<&HirExpr> {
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
    let [err_val] = args.as_slice() else {
        return None;
    };
    (*enum_def == WellKnown::Result.def_id() && *tag == RESULT_ERR).then_some(err_val)
}

fn payload_used_in_expr(pat: PayloadPat, expr: &HirExpr) -> bool {
    let PayloadPat::Binding(target_id) = pat else {
        return false;
    };
    let mut used = false;
    walk_hir_expr(expr, &mut |e| {
        if matches!(e.kind, HirExprKind::Local(id) | HirExprKind::Move { local: id, .. } if id == target_id)
        {
            used = true;
        }
    });
    used
}

// Moving a fallback into an eager argument or a callback can change when it
// consumes its captures, even for an expression without explicit control flow.
fn contains_move(expr: &HirExpr) -> bool {
    let mut found = false;
    walk_hir_expr(expr, &mut |e| {
        found |= matches!(e.kind, HirExprKind::Move { .. })
    });
    found
}

/// A `return`, `break` or `continue` that would leave the arm. A closure
/// keeps its own.
fn contains_control_flow(expr: &HirExpr) -> bool {
    struct Finder {
        found: bool,
    }

    impl Visitor<'_> for Finder {
        fn statement(&mut self, stmt: &HirStmt) {
            self.found |= matches!(
                stmt.kind,
                HirStmtKind::Return(_) | HirStmtKind::Break | HirStmtKind::Continue
            );
        }

        fn expression(&mut self, expr: &HirExpr) -> bool {
            !self.found && !matches!(expr.kind, HirExprKind::Closure { .. })
        }
    }

    let mut finder = Finder { found: false };
    visit::visit_expr(expr, &mut finder);
    finder.found
}

#[cfg(test)]
mod tests {
    use finch_sema::{PackageInput, SemaConfig, WellKnown, check_package};

    use super::{OPTIONAL_NONE, OPTIONAL_SOME, RESULT_ERR, RESULT_OK};

    #[test]
    fn case_tags_follow_the_prelude() {
        let input = PackageInput::single_file("main.finch", "func main() {}");
        let sema = check_package(&input, SemaConfig::default());
        assert!(sema.is_ok());
        let cases = |owner: WellKnown| {
            let enums = &sema.package.prelude_enums;
            let found = enums.iter().find(|e| e.def_id == owner.def_id());
            let cases = &found.expect("a prelude enum").cases;
            let tags: Vec<_> = cases.iter().map(|c| (c.name.clone(), c.tag)).collect();
            tags
        };
        let named = |pairs: [(&str, u32); 2]| pairs.map(|(name, tag)| (name.to_owned(), tag));
        assert_eq!(
            cases(WellKnown::Optional),
            named([("none", OPTIONAL_NONE), ("some", OPTIONAL_SOME)])
        );
        assert_eq!(
            cases(WellKnown::Result),
            named([("ok", RESULT_OK), ("err", RESULT_ERR)])
        );
    }
}
