//! Reads of a `static let` through its type.

use super::*;

impl FnChecker<'_> {
    pub(super) fn static_let_reference(
        &mut self,
        receiver: &TypeReceiver<'_>,
        field: &ast::Ident,
        span: Span,
    ) -> Option<HirExpr> {
        let id = self.ctx.static_let(receiver.def, &field.name)?;
        if self.reject_private_receiver(receiver) {
            return Some(HirExpr::error(span));
        }
        let binding = &self.ctx.module_lets[&id];
        let (ty, owner) = (binding.ty.clone(), binding.owner?);
        if binding.module_id != self.module_id && !binding.vis.is_pub() {
            self.bag.emit(
                Diagnostic::error(format!(
                    "constant `{}` is private",
                    self.ctx.binding_name(id)
                ))
                .with_code("E0339")
                .with_primary_label(field.span, "private constant")
                .with_secondary_label(self.ctx.module_lets[&id].span, "declared private here"),
            );
            return Some(HirExpr::error(span));
        }
        let Some(owner_ty) = self.constant_owner(receiver, span) else {
            return Some(HirExpr::error(span));
        };
        let declared = self.ctx.impls.get(&owner.impl_id)?.target_ty.clone();
        let subst = crate::traits::match_conformance_head(&declared, &owner_ty).unwrap_or_default();
        let name = self.ctx.binding_name(id);
        self.check_impl_bounds(
            owner.impl_id,
            ("constant", &name),
            &subst,
            Some(&owner_ty),
            span,
        );
        Some(HirExpr {
            kind: HirExprKind::ModuleLet(id),
            ty: ty.substitute(&subst, Some(&owner_ty)),
            span,
        })
    }

    /// `Page.size` of a generic type does not say which `Page` it reads.
    fn constant_owner(&mut self, receiver: &TypeReceiver<'_>, span: Span) -> Option<Ty> {
        if matches!(receiver.base.kind, ExprKind::SelfType) {
            return self.self_ty.clone();
        }
        let args = self.resolve_types(receiver.type_args);
        let ty = match self.call_alias_target(receiver.requested, &args, span) {
            Some(ty) => ty,
            None => {
                let name = self.ctx.def_name(receiver.def);
                let params = self.ctx.nominal_generics(receiver.def).to_vec();
                if args.is_empty() && !params.is_empty() {
                    self.bag.emit(
                        Diagnostic::error(format!("cannot infer type arguments for `{name}`"))
                            .with_code("E0367")
                            .with_primary_label(receiver.base.span, "supply the type arguments"),
                    );
                    return None;
                }
                if !self.check_explicit_type_arg_arity(&name, params.len(), args.len(), span) {
                    return None;
                }
                self.check_generic_param_bounds(&name, &params, &args, span);
                crate::collect::instantiate_nominal(self.ctx, receiver.def, args, span, self.bag)
            }
        };
        (!ty.is_error()).then_some(ty)
    }

    /// For a call or a leading dot that names a constant.
    pub(super) fn constant_help(&self, nominal: DefId, name: &str) -> Option<String> {
        let id = self.ctx.static_let(nominal, name)?;
        Some(format!(
            "`{name}` is a constant; write `{}`",
            self.ctx.binding_name(id)
        ))
    }
}
