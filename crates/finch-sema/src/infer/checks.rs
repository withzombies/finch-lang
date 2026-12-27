//! `#expect`, `#require`, the call of a test that returns a `Result` and the
//! values that a test draws.

use finch_diagnostics::{Diagnostic, Span, codes};
use finch_syntax::ast::{Expr, ExprKind};

use super::FnChecker;
use crate::hir::{CheckKind, CheckSource, HirExpr, HirExprKind};
use crate::ids::{DefId, LocalId};
use crate::ty::Ty;

impl FnChecker<'_> {
    pub(super) fn test_check(
        &mut self,
        kind: CheckKind,
        expr: &Expr,
        source_text: &str,
        span: Span,
    ) -> HirExpr {
        let expected = (kind == CheckKind::Expect).then_some(&Ty::Bool);
        let operand = self.check_expr(expr, expected);
        let ty = match kind {
            CheckKind::TestCall => Ty::Void,
            CheckKind::Expect => {
                self.check_assignable(&Ty::Bool, &operand.ty, expr.span, "`#expect` condition");
                Ty::Void
            }
            CheckKind::Require => self.required_ty(&operand.ty, expr.span),
            CheckKind::Drawn => operand.ty.clone(),
        };
        HirExpr {
            kind: HirExprKind::Check {
                kind,
                expr: Box::new(operand),
                source: CheckSource {
                    text: source_text.to_owned(),
                    start: expr.span.start,
                },
            },
            ty,
            span,
        }
    }

    /// Check a call that hands on the `testing.Draw` of this test. The report
    /// shows its value and not the parts inside, which may be many.
    pub(super) fn drawn_call(&mut self, expr: &Expr, expected: Option<&Ty>) -> Option<HirExpr> {
        let draw = self.draw?;
        if self.discards || !self.hands_on(draw, expr) {
            return None;
        }
        self.draw = None;
        let call = self.check_expr(expr, expected);
        self.draw = Some(draw);
        if matches!(call.ty, Ty::Void | Ty::Never | Ty::Error) || call.ty.is_noncopyable() {
            return Some(call);
        }
        let (ty, span) = (call.ty.clone(), call.span);
        Some(HirExpr {
            kind: HirExprKind::Check {
                kind: CheckKind::Drawn,
                expr: Box::new(call),
                source: CheckSource {
                    text: String::new(),
                    start: span.start,
                },
            },
            ty,
            span,
        })
    }

    /// The private function that makes a `testing.Draw`. Only the call that the
    /// compiler makes of a test can name it, as `.start()`.
    pub(super) fn new_draw(&self, expected: &Ty) -> Option<DefId> {
        if !self.is_drawing_case || !self.ctx.is_draw(expected) {
            return None;
        }
        let methods = self.ctx.inherent_methods.get(&expected.nominal_def()?)?;
        let is_start = |method: &&DefId| {
            let sig = &self.ctx.funcs[*method];
            sig.is_static && sig.name == "start"
        };
        methods.iter().find(is_start).copied()
    }

    /// Whether `draw` is the receiver or an argument of this call.
    fn hands_on(&self, draw: LocalId, expr: &Expr) -> bool {
        let is_draw = |expr: &Expr| match &expr.kind {
            ExprKind::Ident(name) => self.lookup_local(&name.name) == Some(draw),
            _ => false,
        };
        let ExprKind::Call { callee, args, .. } = &expr.kind else {
            return false;
        };
        let receiver = match &callee.kind {
            ExprKind::FieldAccess { receiver, .. } => is_draw(receiver),
            _ => false,
        };
        receiver || args.iter().any(|arg| is_draw(&arg.value))
    }

    /// What `#require` gives back.
    fn required_ty(&mut self, operand: &Ty, span: Span) -> Ty {
        match self.where_env.normalize(self.ctx, operand) {
            Ty::Optional(value) => *value,
            Ty::Result { ok, .. } => *ok,
            Ty::Bool => Ty::Void,
            Ty::Error => Ty::Error,
            // The operand never gives a value, so nothing after it runs.
            Ty::Never => Ty::Never,
            other => {
                let name = self.ctx.display_ty(&other);
                self.bag.emit(
                    Diagnostic::error("`#require` needs an optional, a `Result` or a `Bool`")
                        .with_code(codes::E0380)
                        .with_primary_label(span, format!("this is a `{name}`"))
                        .with_help("a value that is always there needs no check"),
                );
                Ty::Error
            }
        }
    }
}
