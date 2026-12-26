//! `=` and the assignments of the operators.
//!
//! `a op= b` stands for `a = a op b` and evaluates the place once, so the
//! operator decides which types fit.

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
        let value_expr = self.check_value(value, known.then_some(&ty));
        if !ty.is_error() && !value_expr.ty.is_error() && !self.invalid_array_operands(&ty, before)
        {
            let error =
                self.compound_assignment_error(op, &target, &ty, &value_expr.ty, value.span, span);
            match error {
                Some(error) => self.bag.emit(error),
                None => self.check_fits(&ty, &value_expr, value.span, "assignment"),
            }
        }
        HirStmtKind::Assign {
            target,
            op,
            value: value_expr,
        }
    }
}
