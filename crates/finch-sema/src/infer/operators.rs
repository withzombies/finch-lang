//! Comparisons, arithmetic and the traits behind the signs.

use finch_diagnostics::{Diagnostic, Span, codes};
use finch_syntax::ast::{BinaryOp, Expr, ExprKind};

use super::FnChecker;
use super::assignability::is_absent_literal;
use super::methods::{array_operand_error, presence_test, supports_operator};
use crate::hir::{CallTarget, HirExpr, HirExprKind};
use crate::ids::WellKnown;
use crate::traits::satisfies_trait;
use crate::ty::Ty;

impl FnChecker<'_> {
    pub(super) fn check_comparison(
        &mut self,
        op: BinaryOp,
        lhs: &Expr,
        rhs: &Expr,
        span: Span,
    ) -> HirExpr {
        let equality = matches!(op, BinaryOp::Eq | BinaryOp::Ne);
        let (left, right) = if equality && matches!(lhs.kind, ExprKind::NilLit) {
            let right = self.check_expr(rhs, None);
            (self.check_expr(lhs, Some(&right.ty)), right)
        } else {
            let left = self.check_expr(lhs, None);
            let right = if equality && self.refuse_optional_case(op, (lhs, &left.ty), rhs) {
                HirExpr::error(rhs.span)
            } else {
                self.check_expr(rhs, Some(&left.ty))
            };
            (left, right)
        };
        if !left.ty.is_error() && !right.ty.is_error() {
            let refused =
                equality && self.refuse_optional_operand(op, (lhs, &left.ty), (rhs, &right.ty));
            if !refused {
                self.check_assignable(&left.ty, &right.ty, rhs.span, "comparison operand");
            }
            // Testing for absence never calls equality on the wrapped value.
            // The same HIR as .isNone/.isSome also preserves short lifetimes.
            if equality && matches!(left.ty, Ty::Optional(_)) {
                let is_some = op == BinaryOp::Ne;
                if is_absent_literal(&right) {
                    return presence_test(left, is_some, span);
                }
                if is_absent_literal(&left) {
                    return presence_test(right, is_some, span);
                }
            }
            let required = if equality {
                WellKnown::Equatable
            } else {
                WellKnown::Comparable
            };
            if !satisfies_trait(self.ctx, &left.ty, required.def_id(), &self.where_env) {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "comparison requires `{}` to conform to `{}`",
                        self.ctx.display_ty(&left.ty),
                        self.ctx.def_name(required.def_id())
                    ))
                    .with_code(codes::E0356)
                    .with_primary_label(
                        span,
                        if matches!(left.ty, Ty::Existential { .. }) {
                            "erased values can have different concrete types. Compare before erasure or use one named type parameter"
                        } else if equality {
                            "provide an Equatable implementation or compare individual values"
                        } else {
                            "implement Comparable or compare a property that has an order"
                        },
                    ),
                );
            }
        }
        HirExpr {
            kind: HirExprKind::Binary {
                op,
                lhs: Box::new(left),
                rhs: Box::new(right),
            },
            ty: Ty::Bool,
            span,
        }
    }

    pub(super) fn check_binary(
        &mut self,
        op: BinaryOp,
        lhs: &Expr,
        rhs: &Expr,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        match op {
            BinaryOp::Coalesce => {
                // `opt ?? fallback`: lhs is `T?`, rhs is `T`, result is `T`.
                let exp_lhs = expected.map(|t| Ty::optional(t.clone()));
                let hl = self.check_expr(lhs, exp_lhs.as_ref());
                let inner = self.unwrap_optional_ty(&hl.ty, lhs.span);
                let hr = self.check_value(rhs, Some(&inner));
                self.check_assignable(&inner, &hr.ty, rhs.span, "nil-coalescing fallback");
                return HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        lhs: Box::new(hl),
                        rhs: Box::new(hr),
                    },
                    ty: inner,
                    span,
                };
            }
            BinaryOp::And | BinaryOp::Or => {
                let hl = self.check_expr(lhs, Some(&Ty::Bool));
                let hr = self.check_expr(rhs, Some(&Ty::Bool));
                self.check_assignable(&Ty::Bool, &hl.ty, lhs.span, "logical operand");
                self.check_assignable(&Ty::Bool, &hr.ty, rhs.span, "logical operand");
                return HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        lhs: Box::new(hl),
                        rhs: Box::new(hr),
                    },
                    ty: Ty::Bool,
                    span,
                };
            }
            BinaryOp::RangeHalfOpen | BinaryOp::RangeClosed => {
                let hl = self.check_expr(lhs, Some(&Ty::int()));
                let hr = self.check_expr(rhs, Some(&hl.ty));
                self.check_assignable(&hl.ty, &hr.ty, rhs.span, "range upper bound");
                let wk = if op == BinaryOp::RangeHalfOpen {
                    WellKnown::Range
                } else {
                    WellKnown::ClosedRange
                };
                return HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        lhs: Box::new(hl.clone()),
                        rhs: Box::new(hr),
                    },
                    ty: Ty::well_known_opaque(wk, vec![hl.ty]),
                    span,
                };
            }
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge => {
                return self.check_comparison(op, lhs, rhs, span);
            }
            _ => {}
        }

        // Arithmetic, and `+` for strings and arrays
        let before = self.bag.diagnostics().len();
        let (hl, hr) = if op == BinaryOp::Add
            && matches!(&lhs.kind, ExprKind::ArrayLit(items) if items.is_empty())
            && !matches!(expected, Some(Ty::Array(_)))
        {
            // `[]` says nothing about its elements, and evaluating it does nothing.
            let hr = self.check_expr(rhs, None);
            (self.check_expr(lhs, Some(&hr.ty)), hr)
        } else {
            let hl = self.check_expr(lhs, expected);
            let hr = self.check_expr(rhs, Some(&hl.ty));
            (hl, hr)
        };
        let ty = if hl.ty.is_error()
            || hr.ty.is_error()
            || self.invalid_array_operands(&hl.ty, before)
        {
            Ty::Error
        } else if hl.ty == hr.ty && (supports_operator(op, &hl.ty) || self.has_operator(op, &hl.ty))
        {
            hl.ty.clone()
        } else if let Some(error) = array_operand_error(self.ctx, op, &hl.ty, &hr.ty, rhs.span) {
            self.bag.emit(error.with_code(codes::E0356));
            Ty::Error
        } else if hl.ty == Ty::Float64 && hr.ty == Ty::Float64 {
            self.bag.emit(
                Diagnostic::error("this operator requires integer operands")
                    .with_code(codes::E0356)
                    .with_primary_label(
                        span,
                        "`Float64` supports arithmetic with `+`, `-`, `*` and `/`",
                    ),
            );
            Ty::Error
        } else if hl.ty == hr.ty {
            let mut error = Diagnostic::error(format!(
                "this operator is not defined for `{}`",
                self.ctx.display_ty(&hl.ty)
            ))
            .with_code(codes::E0356)
            .with_primary_label(span, "unsupported operation on this type");
            if let Some((required, _)) = crate::operators::binary(op)
                && (hl.ty.nominal_def().is_some() || matches!(hl.ty, Ty::Param { .. }))
            {
                error = error.with_help(self.sign_help(required, &hl.ty));
            }
            self.bag.emit(error);
            Ty::Error
        } else {
            let mut error = Diagnostic::error(format!(
                "mismatched operand types `{}` and `{}` for binary operator",
                self.ctx.display_ty(&hl.ty),
                self.ctx.display_ty(&hr.ty)
            ))
            .with_code(codes::E0356)
            .with_primary_label(
                span,
                "operand types must match exactly (no implicit numeric conversions)",
            );
            if self.has_operator(op, &hl.ty) && !supports_operator(op, &hl.ty) {
                error = error.with_help(format!(
                    "both sides of this operator are `{}`. Use a method for another type",
                    self.ctx.display_ty(&hl.ty)
                ));
            }
            self.bag.emit(error);
            Ty::Error
        };

        self.operation(op, hl, hr, ty, span)
    }

    /// `lhs op rhs` for an arithmetic operator with a result of type `ty`.
    /// Where a method does the work, this is a call of it, so that every later
    /// check treats both spellings the same: `appending` for an array, and
    /// otherwise the method of the standard trait. `Binary` remains for the
    /// numbers and texts of the language and for a reported error.
    pub(super) fn operation(
        &self,
        op: BinaryOp,
        lhs: HirExpr,
        rhs: HirExpr,
        ty: Ty,
        span: Span,
    ) -> HirExpr {
        if op == BinaryOp::Add && matches!(ty, Ty::Array(_)) {
            return crate::updates::join_arrays(lhs, &rhs, span);
        }
        let sign = crate::operators::binary(op);
        if let Some(target) = sign.and_then(|sign| self.sign_target(sign, &ty)) {
            return crate::updates::operator_call(target, lhs, vec![rhs], span);
        }
        HirExpr {
            ty,
            kind: HirExprKind::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
            span,
        }
    }

    /// The method that a sign calls on `ty`, unless the compiler emits the
    /// operation itself.
    pub(super) fn sign_target(
        &self,
        (required, method): (WellKnown, WellKnown),
        ty: &Ty,
    ) -> Option<CallTarget> {
        let ty = self.where_env.normalize(self.ctx, ty);
        if crate::operators::builtin(required, &ty) {
            return None;
        }
        let key = &self.ctx.funcs.get(&method.def_id())?.callable_key;
        let is_trait = |of| of == required.def_id();
        let (_, target) = self.trait_method_target(&ty, key, false, is_trait)?;
        Some(target)
    }

    /// How `ty` gets the operator that `required` stands for.
    pub(super) fn sign_help(&self, required: WellKnown, ty: &Ty) -> String {
        let required = self.ctx.def_name(required.def_id());
        match ty {
            Ty::Param { name, .. } => format!("add `{required}` to the bounds of `{name}`"),
            _ => format!("`{required}` gives this operator to a struct that implements it"),
        }
    }

    /// Whether a standard trait gives `ty` this operator, as `Comparable`
    /// gives `<`. A number of the language answers through the same traits.
    pub(super) fn has_operator(&self, op: BinaryOp, ty: &Ty) -> bool {
        crate::operators::binary(op).is_some_and(|(required, _)| {
            satisfies_trait(self.ctx, ty, required.def_id(), &self.where_env)
        })
    }
}
