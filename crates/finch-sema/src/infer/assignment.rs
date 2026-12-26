//! `=` and the assignments of the operators.
//!
//! `a op= b` stands for `a = a op b` and evaluates the place once, so the
//! operator decides which types fit. `??=` is the exception, because the
//! result of `??` has lost the optional that the place holds.

use super::*;

impl FnChecker<'_> {
    pub(super) fn check_assignment(
        &mut self,
        target: &AssignTarget,
        op: AssignOp,
        value: &Expr,
        span: Span,
    ) -> HirStmtKind {
        let before = self.bag.diagnostics().len();
        let (target, mut ty) = self.check_assign_target(target);
        // The parser has refused `_ += 1` and `(a, b) += c`.
        let is_place = !matches!(
            target,
            HirAssignTarget::Wildcard | HirAssignTarget::Tuple(_)
        );
        if op != AssignOp::Assign && !is_place {
            ty = Ty::Error;
        }
        let known = !matches!(ty, Ty::Error | Ty::Infer(_));
        let value = if op.binary() == Some(BinaryOp::Coalesce) && known {
            self.check_default(&target, &ty, value, span)
        } else {
            let checked = self.check_value(value, known.then_some(&ty));
            if !ty.is_error() && !checked.ty.is_error() && !self.invalid_array_operands(&ty, before)
            {
                let error =
                    self.compound_assignment_error(op, &target, &ty, &checked.ty, value.span, span);
                match error {
                    Some(error) => self.bag.emit(error),
                    None => self.check_fits(&ty, &checked, value.span, "assignment"),
                }
            }
            checked
        };
        HirStmtKind::Assign { target, op, value }
    }

    /// The value that `place ??= value` stores. An entry of a dictionary
    /// stores `value` itself, because only reading it gives an optional.
    fn check_default(
        &mut self,
        target: &HirAssignTarget,
        ty: &Ty,
        value: &Expr,
        span: Span,
    ) -> HirExpr {
        let is_entry = matches!(target, HirAssignTarget::Index { is_dict: true, .. });
        let payload = match self.where_env.normalize(self.ctx, ty) {
            _ if is_entry => ty.clone(),
            Ty::Optional(payload) => *payload,
            other => {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "`??=` needs a place that can be `nil`, and this is `{}`",
                        self.ctx.display_ty(&other)
                    ))
                    .with_code("E0331")
                    .with_primary_label(span, "this place always has a value"),
                );
                self.check_expr(value, None);
                return HirExpr::error(value.span);
            }
        };
        let default = self.check_value(value, Some(&payload));
        self.check_fits(&payload, &default, value.span, "`??=` value");
        if is_entry || default.ty.is_error() {
            return default;
        }
        let span = default.span;
        HirExpr {
            kind: HirExprKind::some(default),
            ty: Ty::optional(payload),
            span,
        }
    }
}
