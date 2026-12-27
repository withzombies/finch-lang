//! L0027 is opt-in. A `Bool` may describe the payload (e.g. whether it was
//! cached). Only inspect values returned by this function. A local tuple,
//! an argument and a closure's own returns are separate decisions.

use std::collections::BTreeMap;

use finch_diagnostics::Span;
use finch_sema::visit::Visitor;
use finch_sema::{
    BuiltinProperty, HirBlock, HirExpr, HirExprKind as Expr, HirFunction, HirPatternKind, HirStmt,
    HirStmtKind, LocalId, Ty, WellKnown,
};
use finch_syntax::ast::UnaryOp;

use super::LintContext;
use crate::LintCode;

/// Only keep the source locations needed for one advisory per function.
#[derive(Clone, Copy, Default)]
struct Evidence {
    named: Option<Span>,
    success: Option<Span>,
    failure: Option<(Span, bool)>,
}

impl Evidence {
    fn merge(&mut self, other: Self) {
        self.named = self.named.or(other.named);
        self.success = self.success.or(other.success);
        // Prefer a failure that actually uses a placeholder.
        if self.failure.is_none() || matches!(other.failure, Some((_, true))) {
            self.failure = other.failure;
        }
    }
}

/// Never follow arbitrary calls or assignments. An immutable binding can
/// preserve a tuple or a test of one particular value without re-evaluation.
#[derive(Clone, Copy)]
enum Binding {
    Pair(Evidence),
    Test(LocalId),
    Placeholder,
}

pub(crate) struct Returns<'a> {
    func: &'a HirFunction,
    flag: usize,
    labeled: bool,
    bindings: BTreeMap<LocalId, Binding>,
    explicit: Evidence,
}

impl<'a> Returns<'a> {
    pub(crate) fn new(func: &'a HirFunction) -> Option<Self> {
        let Ty::Tuple(fields) = &func.ret_ty else {
            return None;
        };
        let [a, b] = fields.as_slice() else {
            return None;
        };
        let flag = match (&a.ty, &b.ty) {
            (Ty::Bool, Ty::Bool) => return None,
            (Ty::Bool, _) => 0,
            (_, Ty::Bool) => 1,
            _ => return None,
        };
        // An explicit label like `fromCache` supplies better information than
        // a placeholder or a verb in the function name.
        let label = fields[flag].label.as_deref();
        if label.is_some_and(|s| !status_name(s)) {
            return None;
        }
        Some(Self {
            func,
            flag,
            labeled: label.is_some(),
            bindings: BTreeMap::new(),
            explicit: Evidence::default(),
        })
    }

    pub(crate) fn on_statement(&mut self, stmt: &HirStmt) {
        match &stmt.kind {
            HirStmtKind::Return(Some(expr)) => {
                let mut evidence = Evidence::default();
                self.collect(expr, &mut evidence);
                self.explicit.merge(evidence);
            }
            HirStmtKind::Let {
                pattern,
                init: Some(init),
            } => {
                if let HirPatternKind::Binding(id) = pattern.kind {
                    self.remember(id, init);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn finish(self, body: &HirBlock, ctx: &mut LintContext<'_>) {
        let func = self.func;
        let flag = self.flag;
        let Ty::Tuple(fields) = &func.ret_ty else {
            return;
        };
        let mut evidence = self.explicit;
        self.tail(body, &mut evidence);

        let (primary, reason, secondary) = if let Some(span) = evidence.named {
            (
                span,
                "this flag appears to describe success or failure",
                None,
            )
        } else if let (Some(success), Some((failure, placeholder))) =
            (evidence.success, evidence.failure)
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

        let help = match &fields[1 - flag].ty {
            Ty::Optional(_) => {
                "return one enum. The optional already distinguishes a value from `nil`. Use `Result<T, E>` if the caller needs a reason"
            }
            Ty::Result { .. } => {
                "return one enum. `Result<T, E>` already distinguishes `.ok` from `.err`. Use a named enum for other outcomes"
            }
            _ => {
                "return one enum so each case carries only the data it needs. Use `T?` for absence, `Result<T, E>` for errors, or a named enum for distinct outcomes"
            }
        };
        ctx.emit_warning_with_candidates(
            LintCode::L0027,
            primary,
            &[func.span, primary],
            format!(
                "`{}` returns a value with a possible success flag",
                func.name
            ),
            reason,
            help,
            secondary,
        );
    }
}

impl Visitor<'_> for Returns<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        self.on_statement(stmt);
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        !matches!(expr.kind, Expr::Closure { .. })
    }
}

impl Returns<'_> {
    fn remember(&mut self, id: LocalId, init: &HirExpr) {
        let binding = if init.ty == self.func.ret_ty {
            let mut evidence = Evidence::default();
            self.collect(init, &mut evidence);
            Binding::Pair(evidence)
        } else if let Some(source) = self.presence_test(init) {
            // A saved Boolean describes a snapshot. A var may hold a new
            // value by the time the pair is returned.
            if self
                .func
                .locals
                .get(source.index())
                .is_none_or(|local| local.is_var)
            {
                return;
            }
            Binding::Test(source)
        } else if self.placeholder(init) {
            Binding::Placeholder
        } else {
            return;
        };
        self.bindings.insert(id, binding);
    }

    fn tail(&self, block: &HirBlock, evidence: &mut Evidence) {
        if let Some(expr) = &block.tail_expr {
            self.collect(expr, evidence);
        }
    }

    // Follow value-producing branches only. The visitor handles explicit
    // returns nested in statements, including guard and loop bodies.
    fn collect(&self, expr: &HirExpr, evidence: &mut Evidence) {
        match &expr.kind {
            Expr::Block(block) => self.tail(block, evidence),
            Expr::If {
                then_branch,
                else_branch,
                ..
            } => {
                self.tail(then_branch, evidence);
                if let Some(other) = else_branch {
                    self.collect(other, evidence);
                }
            }
            Expr::Match { arms, .. } => {
                for arm in arms {
                    self.collect(&arm.body, evidence);
                }
            }
            Expr::Tuple(parts) if parts.len() == 2 => {
                let flag = &parts[self.flag];
                let value = &parts[1 - self.flag];
                if self.labeled || self.reports_status(flag, value) {
                    evidence.named = Some(flag.span);
                } else if let Expr::BoolLit(success) = flag.kind {
                    if success {
                        evidence.success = Some(expr.span);
                    } else {
                        let placeholder = self.placeholder(value);
                        if placeholder || evidence.failure.is_none() {
                            evidence.failure = Some((expr.span, placeholder));
                        }
                    }
                }
            }
            // A named success field remains part of the signature even
            // when the body simply forwards another function's reply.
            _ if self.labeled && expr.ty == self.func.ret_ty => evidence.named = Some(expr.span),
            Expr::Local(id) => {
                if let Some(Binding::Pair(pair)) = self.bindings.get(id) {
                    evidence.merge(*pair);
                }
            }
            _ => {}
        }
    }

    fn placeholder(&self, value: &HirExpr) -> bool {
        is_placeholder(value)
            || matches!(value.kind, Expr::Local(id) if matches!(self.bindings.get(&id), Some(Binding::Placeholder)))
    }

    fn reports_status(&self, flag: &HirExpr, value: &HirExpr) -> bool {
        let flag = unnegated(flag);
        let named = match &flag.kind {
            Expr::Local(id) => self
                .func
                .locals
                .get(id.index())
                .is_some_and(|l| status_name(&l.name)),
            Expr::FieldAccess { field_name, .. } => status_name(field_name),
            _ => false,
        };
        named || matches!(value.kind, Expr::Local(id) if self.presence_test(flag) == Some(id))
    }

    fn presence_test(&self, flag: &HirExpr) -> Option<LocalId> {
        match &unnegated(flag).kind {
            Expr::Local(id) => match self.bindings.get(id) {
                Some(Binding::Test(target)) => Some(*target),
                _ => None,
            },
            // `(item, other.isSome)` and lookalike user fields stay quiet.
            Expr::FieldAccess {
                receiver,
                builtin:
                    Some(
                        BuiltinProperty::IsSome
                        | BuiltinProperty::IsNone
                        | BuiltinProperty::IsOk
                        | BuiltinProperty::IsErr,
                    ),
                ..
            } => match receiver.kind {
                Expr::Local(id) => Some(id),
                _ => None,
            },
            _ => None,
        }
    }
}

fn unnegated(mut expr: &HirExpr) -> &HirExpr {
    while let Expr::Unary {
        op: UnaryOp::Not,
        operand,
    } = &expr.kind
    {
        expr = operand;
    }
    expr
}

fn status_name(name: &str) -> bool {
    matches!(
        name,
        "ok" | "success"
            | "succeeded"
            | "didSucceed"
            | "isSuccess"
            | "isSuccessful"
            | "wasSuccessful"
            | "status"
            | "failed"
            | "didFail"
            | "isFailure"
            | "failure"
            | "found"
            | "wasFound"
            | "didFind"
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
        Expr::EnumUnit {
            enum_def, tag: 0, ..
        } => *enum_def == WellKnown::Optional.def_id(),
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
