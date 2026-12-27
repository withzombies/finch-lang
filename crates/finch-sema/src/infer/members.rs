//! What stands before a dot, and the member after it.

use std::collections::HashMap;

use finch_diagnostics::{Diagnostic, Span, codes};
use finch_syntax::ast::{self, Expr, ExprKind};

use super::{FnChecker, TypeReceiver, bare_integer_type, results};
use crate::hir::{HirExpr, HirExprKind};
use crate::ty::{IntKind, Ty};

impl FnChecker<'_> {
    /// A type before the dot, local or from a module, including `Self`, an
    /// explicit type application or a specialized alias.
    pub(super) fn type_receiver<'e>(&mut self, receiver: &'e Expr) -> Option<TypeReceiver<'e>> {
        let (base, type_args) = match &receiver.kind {
            ExprKind::TypeApply { target, type_args } => (target.as_ref(), type_args.as_slice()),
            _ => (receiver, &[][..]),
        };
        let (requested, visible) = match &base.kind {
            ExprKind::SelfType => (self.self_ty.as_ref()?.nominal_def()?, true),
            ExprKind::Ident(name) if self.lookup_local(&name.name).is_none() => {
                (self.lookup_type_def_unqualified(name)?, true)
            }
            ExprKind::FieldAccess { .. } => {
                let (_, _, id, visible) = self.module_type(base)?;
                (id, visible)
            }
            _ => return None,
        };
        let def = self.resolve_alias_def(requested)?;
        Some(TypeReceiver {
            base,
            type_args,
            requested,
            def,
            visible,
        })
    }

    pub(super) fn reject_private_receiver(&mut self, receiver: &TypeReceiver<'_>) -> bool {
        if !receiver.visible {
            let name = self.ctx.def_name(receiver.requested);
            self.report_private_type(&name, receiver.base.span);
        }
        !receiver.visible
    }

    /// `Type.case` without parentheses.
    pub(super) fn enum_unit_reference(
        &mut self,
        receiver: &TypeReceiver<'_>,
        field: &ast::Ident,
        expected: Option<&Ty>,
        span: Span,
    ) -> Option<HirExpr> {
        let &TypeReceiver {
            base,
            type_args,
            requested,
            def,
            ..
        } = receiver;
        let case = self
            .ctx
            .enums
            .get(&def)?
            .cases
            .iter()
            .find(|c| c.name == field.name)?;
        let case = case.clone();
        let tag = case.tag;
        if self.reject_private_receiver(receiver) {
            return Some(HirExpr::error(span));
        }
        self.check_enum_unit(&case, span);
        let mut args = self.resolve_types(type_args);
        if let Some(target) = self.call_alias_target(requested, &args, span) {
            let Some((_, fixed)) = target.nominal() else {
                return Some(HirExpr::error(span));
            };
            args = fixed;
        }
        if matches!(base.kind, ExprKind::SelfType) {
            // `Self` has the arguments of the `impl`.
            args = self
                .self_ty
                .as_ref()
                .map(Ty::nominal_args)
                .unwrap_or_default();
        }
        let name = self.ctx.def_name(def);
        let params = self.ctx.nominal_generics(def).to_vec();
        if !self.check_explicit_type_arg_arity(&name, params.len(), args.len(), span) {
            return Some(HirExpr::error(span));
        }
        if args.is_empty() && !params.is_empty() {
            let Some(known) = self.expected_arguments(def, expected) else {
                self.uninferred_case(&name, &params, &HashMap::new(), &field.name, span);
                return Some(HirExpr::error(span));
            };
            args = known;
        }
        self.check_generic_param_bounds(&name, &params, &args, span);
        let ty = results::enum_type(def, args);
        Some(HirExpr {
            kind: HirExprKind::EnumUnit {
                enum_def: def,
                tag,
                name_span: field.span,
            },
            ty,
            span,
        })
    }

    pub(super) fn integer_limit(
        &mut self,
        receiver: &Expr,
        field: &ast::Ident,
    ) -> Option<(IntKind, i128)> {
        let base = match &receiver.kind {
            ExprKind::FieldAccess { receiver, .. } => receiver,
            _ => receiver,
        };
        let ExprKind::Ident(name) = &base.kind else {
            return None;
        };
        if self.lookup_local(&name.name).is_some() || self.type_params.ids.contains_key(&name.name)
        {
            return None;
        }
        if !matches!(field.name.as_str(), "min" | "max") {
            return None;
        }
        let kind = match self.module_type(receiver) {
            Some((_, _, id, visible)) => self.ctx.integer_alias(id).filter(|_| visible)?,
            None => bare_integer_type(self.ctx, self.module_id, receiver)?,
        };
        let mut limits = kind.limits().into_iter();
        let (_, value) = limits.find(|(name, _)| *name == field.name)?;
        Some((kind, value))
    }

    pub(super) fn check_field_access(
        &mut self,
        receiver: &Expr,
        field: &ast::Ident,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        if let Some((kind, value)) = self.integer_limit(receiver, field) {
            return HirExpr {
                kind: HirExprKind::IntLit { value, kind },
                ty: Ty::Int(kind),
                span,
            };
        }
        // Check if receiver is a module qualifier (`scores.value`, `math.gcd`) or enum qualifier (`Lookup.absent`)!
        if let ExprKind::Ident(ident) = &receiver.kind
            && self.lookup_local(&ident.name).is_none()
            && let Some(tmid) = self.imported_module(ident)
        {
            // Module-qualified module `let`
            if let Some(&ml_id) = self
                .ctx
                .modules
                .get(&tmid)
                .and_then(|m| m.values.get(&field.name))
            {
                let info = &self.ctx.module_lets[&ml_id];
                if !self.ctx.can_see(info.vis, tmid, self.module_id) {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "binding `{}.{}` is private",
                            ident.name, field.name
                        ))
                        .with_code(codes::E0339)
                        .with_primary_label(field.span, "private module binding"),
                    );
                }
                return HirExpr {
                    kind: HirExprKind::ModuleLet(ml_id),
                    ty: info.ty.clone(),
                    span,
                };
            }
            // Module-qualified bare function value reference (`math.gcd`, `strings.isAscii`)
            if let Some(defs) = self
                .ctx
                .modules
                .get(&tmid)
                .and_then(|m| m.funcs_by_base.get(&field.name))
                && defs.len() == 1
            {
                let fdef = defs[0];
                let sig = &self.ctx.funcs[&fdef];
                if !self.ctx.can_see(sig.vis, tmid, self.module_id) {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "function `{}.{}` is private to module `{}`",
                            ident.name, field.name, ident.name
                        ))
                        .with_code(codes::E0234)
                        .with_primary_label(field.span, "private function"),
                    );
                    return HirExpr::error(span);
                }
                return self.function_reference(fdef, None, expected, span);
            }
        }
        if let Some(owner) = self.type_receiver(receiver) {
            let found = self
                .enum_unit_reference(&owner, field, expected, span)
                .or_else(|| self.static_let_reference(&owner, field, span));
            if let Some(found) = found {
                return found;
            }
        }
        if let Some(error) = self.unusable_member(receiver, field, None, expected, span) {
            return error;
        }

        let rec = self.check_expr(receiver, None);
        let rec_ty = self.where_env.normalize(self.ctx, &rec.ty);

        self.check_property(rec, rec_ty, field, expected, span)
    }
}
