//! `#expect`, `#require` and the call of a test that returns a `Result`.

use finch_diagnostics::{Diagnostic, Span};
use finch_syntax::ast::Expr;

use super::FnChecker;
use crate::hir::{CheckKind, CheckSource, HirExpr, HirExprKind};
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
                        .with_code("E0380")
                        .with_primary_label(span, format!("this is a `{name}`"))
                        .with_help("a value that is always there needs no check"),
                );
                Ty::Error
            }
        }
    }
}
