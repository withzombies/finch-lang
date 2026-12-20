//! L0027 is opt-in. A `Bool` may describe the payload (e.g. whether it was
//! cached). Only inspect values returned by this function. A local tuple,
//! an argument and a closure's own returns are separate decisions.

use finch_diagnostics::Span;
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    HirBlock, HirExpr, HirExprKind as Expr, HirFunction, HirStmt, HirStmtKind, Ty, WellKnown,
};
use finch_syntax::ast::UnaryOp;

use super::LintContext;
use crate::{CheckedModules, LintCode};

pub(crate) fn check_modules(modules: &CheckedModules, ctx: &mut LintContext<'_>) {
    if !ctx.config.is_enabled(LintCode::L0027) {
        return;
    }
    ctx.for_each_body(modules, check_function);
}

fn check_function(func: &HirFunction, body: &HirBlock, ctx: &mut LintContext<'_>) {
    let Ty::Tuple(fields) = &func.ret_ty else {
        return;
    };
    let [a, b] = fields.as_slice() else { return };
    let flag = match (&a.ty, &b.ty) {
        (Ty::Bool, Ty::Bool) => return,
        (Ty::Bool, _) => 0,
        (_, Ty::Bool) => 1,
        _ => return,
    };
    // An explicit label like `fromCache` supplies better information than
    // a placeholder or a verb in the function name.
    let label = fields[flag].label.as_deref();
    if label.is_some_and(|s| !status_name(s)) {
        return;
    }

    let mut returns = Returns {
        func,
        flag,
        labeled: label.is_some(),
        named: None,
        success: None,
        failure: None,
    };
    returns.tail(body);
    visit::visit_block(body, &mut returns);

    let (primary, reason, secondary) = if let Some(span) = returns.named {
        (
            span,
            "this flag appears to describe success or failure",
            None,
        )
    } else if let (Some(success), Some((failure, placeholder))) = (returns.success, returns.failure)
        && (placeholder || operation(&func.name))
    {
        let why = if placeholder {
            "a placeholder accompanies `false`"
        } else {
            "this operation returns `false` here"
        };
        (
            failure,
            why,
            Some((success, "and a value with `true` here".to_owned())),
        )
    } else {
        return;
    };

    ctx.emit_warning_with_candidates(
            LintCode::L0027, primary, &[func.span, primary],
            format!("`{}` returns a value with a possible success flag", func.name),
            reason,
            "return one enum so the payload belongs to the right case. Use `T?` for absence, `Result<T, E>` for errors, or a named enum for distinct outcomes",
            secondary,
        );
}

struct Returns<'a> {
    func: &'a HirFunction,
    flag: usize,
    labeled: bool,
    named: Option<Span>,
    success: Option<Span>,
    failure: Option<(Span, bool)>,
}

impl Visitor for Returns<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        if let HirStmtKind::Return(Some(expr)) = &stmt.kind {
            self.value(expr);
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        !matches!(expr.kind, Expr::Closure { .. })
    }
}

impl Returns<'_> {
    fn tail(&mut self, block: &HirBlock) {
        if let Some(expr) = &block.tail_expr {
            self.value(expr);
        }
    }

    // Follow value-producing branches only. The visitor handles explicit
    // returns nested in statements, including guard and loop bodies.
    fn value(&mut self, expr: &HirExpr) {
        match &expr.kind {
            Expr::Block(block) => self.tail(block),
            Expr::If {
                then_branch,
                else_branch,
                ..
            } => {
                self.tail(then_branch);
                if let Some(other) = else_branch {
                    self.value(other);
                }
            }
            Expr::Match { arms, .. } => {
                for arm in arms {
                    self.value(&arm.body);
                }
            }
            Expr::Tuple(parts) if parts.len() == 2 => {
                let flag = &parts[self.flag];
                let value = &parts[1 - self.flag];
                if self.labeled || reports_status(self.func, flag, value) {
                    self.named = Some(flag.span);
                    return;
                }
                match &flag.kind {
                    Expr::BoolLit(true) => self.success = Some(expr.span),
                    Expr::BoolLit(false) => {
                        let placeholder = is_placeholder(value);
                        if placeholder || self.failure.is_none() {
                            self.failure = Some((expr.span, placeholder));
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn reports_status(func: &HirFunction, flag: &HirExpr, value: &HirExpr) -> bool {
    match &flag.kind {
        Expr::Local(id) => func
            .locals
            .iter()
            .any(|l| l.id == *id && status_name(&l.name)),
        Expr::FieldAccess {
            receiver,
            field_name,
            ..
        } => {
            // T? / Result already encode the answer. Require the same local,
            // so `(item, other.isSome)` stays quiet.
            let presence = matches!(field_name.as_str(), "isSome" | "isNone" | "isOk" | "isErr")
                && matches!(receiver.ty, Ty::Optional(_) | Ty::Result { .. })
                && matches!((&value.kind, &receiver.kind), (Expr::Local(a), Expr::Local(b)) if a == b);
            presence || status_name(field_name)
        }
        _ => false,
    }
}

fn status_name(name: &str) -> bool {
    matches!(
        name,
        "ok" | "success"
            | "succeeded"
            | "didSucceed"
            | "isSuccess"
            | "failed"
            | "failure"
            | "found"
            | "wasFound"
            | "matched"
            | "valid"
            | "isValid"
    )
}

fn operation(name: &str) -> bool {
    // Match whole camelCase or snake_case words ("findItem", "hpStaticFind"),
    // not substrings like the "try" in "entry".
    const VERBS: &[&str] = &[
        "try", "find", "lookup", "parse", "decode", "reserve", "fetch", "read", "pop", "take",
    ];
    let mut start = 0;
    for (end, c) in name.char_indices().chain([(name.len(), '_')]) {
        if c == '_' || c.is_ascii_uppercase() {
            let word = &name[start..end];
            if VERBS.iter().any(|verb| word.eq_ignore_ascii_case(verb)) {
                return true;
            }
            start = end + usize::from(c == '_');
        }
    }
    false
}

fn is_placeholder(value: &HirExpr) -> bool {
    match &value.kind {
        Expr::NilLit | Expr::IntLit { value: -1 | 0, .. } | Expr::FloatLit(0.0) => true,
        Expr::EnumUnit { enum_def, tag: 0 } => *enum_def == WellKnown::Optional.def_id(),
        Expr::Unary {
            op: UnaryOp::Neg,
            operand,
        } => matches!(operand.kind, Expr::IntLit { value: 1, .. }),
        Expr::StringLit(s) => s.is_empty(),
        Expr::ArrayLit(a) => a.is_empty(),
        Expr::DictLit(d) => d.is_empty(),
        _ => false,
    }
}
