//! Validate generic bounds after inference and conformance collection.
//! Even an empty table or a type nested inside an optional needs usable
//! implementations before the backend can build its descriptors.

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::HirGenericParam;
use crate::traits::satisfies_trait;
use crate::visit::{visit_block, visit_expr};
use crate::{
    CallTarget, DefId, Diagnostic, DiagnosticBag, HirExpr, HirExprKind, HirFunction, HirModule,
    Span, Ty, WellKnown,
};
use std::collections::HashSet;

impl SemaContext {
    pub(crate) fn nominal_generics(&self, id: DefId) -> &[HirGenericParam] {
        if let Some(s) = self.structs.get(&id) {
            &s.generics
        } else if let Some(c) = self.classes.get(&id) {
            &c.generics
        } else if let Some(e) = self.enums.get(&id) {
            &e.generics
        } else if let Some(o) = self.opaques.get(&id) {
            &o.generics
        } else if let Some(a) = self.type_aliases.get(&id) {
            &a.generics
        } else {
            &[]
        }
    }

    pub(crate) fn check_type_arguments<'a>(
        &self,
        owner_name: &str,
        bindings: impl IntoIterator<Item = (&'a HirGenericParam, &'a Ty)>,
        env: &WhereEnv,
        span: Span,
        bag: &mut DiagnosticBag,
    ) {
        for (gp, ty) in bindings {
            crate::noncopyable::check_type_argument(self, ty, span, &gp.name, bag);
            if ty.is_error() || ty.contains_infer() {
                continue;
            }
            for &req_trait in &gp.bounds {
                if !satisfies_trait(self, ty, req_trait, env) {
                    let extra_note = if req_trait == WellKnown::Send.def_id() {
                        self.explain_non_send(ty)
                    } else {
                        None
                    };
                    let mut diag = Diagnostic::error(format!(
                        "type `{}` does not satisfy required bound `{}` for parameter `{}` of `{owner_name}`",
                        self.display_ty(ty),
                        self.def_name(req_trait),
                        gp.name,
                    ))
                    .with_code("E0368")
                    .with_primary_label(
                        span,
                        format!(
                            "`{}` does not conform to `{}`",
                            self.display_ty(ty),
                            self.def_name(req_trait)
                        ),
                    );
                    if let Some(note) = extra_note {
                        diag = diag.with_note(note);
                    }
                    bag.emit(diag);
                }
            }
        }
    }

    fn explain_non_send(&self, ty: &Ty) -> Option<String> {
        match ty {
            Ty::Fn { is_send: false, .. } => Some(
                "a plain function type admits mutable captures. A sendable one is written `((Input) -> Output) & Send`"
                    .to_string(),
            ),
            Ty::Class { def, .. } => Some(format!(
                "class `{}` is task-local and cannot be shared across tasks",
                self.def_name(*def)
            )),
            Ty::Struct { def, .. } => {
                if let Some(s) = self.structs.get(def) {
                    for f in &s.fields {
                        if matches!(f.ty, Ty::Fn { is_send: false, .. }) {
                            return Some(format!(
                                "struct `{}` has unrestricted function field `{}: {}`, preventing derived `Send`",
                                s.name,
                                f.name,
                                self.display_ty(&f.ty)
                            ));
                        }
                        if matches!(f.ty, Ty::Class { .. }) {
                            return Some(format!(
                                "struct `{}` contains task-local class field `{}: {}`",
                                s.name,
                                f.name,
                                self.display_ty(&f.ty)
                            ));
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }
}

/// One cache per declaration. Never reuse a conclusion under a different
/// function's bounds, even if the printed types have the same spelling.
struct Bounds<'a> {
    ctx: &'a SemaContext,
    env: &'a WhereEnv,
    bag: &'a mut DiagnosticBag,
    checked: HashSet<Ty>,
}

impl<'a> Bounds<'a> {
    fn new(ctx: &'a SemaContext, env: &'a WhereEnv, bag: &'a mut DiagnosticBag) -> Self {
        Self {
            ctx,
            env,
            bag,
            checked: HashSet::new(),
        }
    }

    fn check(&mut self, ty: &Ty, span: Span) {
        ty.visit_components(|part| match part {
            Ty::Dict(key, _) | Ty::Set(key) => {
                if self.checked.contains(part) || key.contains_error() || key.contains_infer() {
                    return;
                }
                self.checked.insert(part.clone());
                if !satisfies_trait(self.ctx, key, WellKnown::Hashable.def_id(), self.env) {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "dictionary keys and set elements must conform to `Hashable`, but `{}` does not",
                            self.ctx.display_ty(key)
                        ))
                        .with_code("E0372")
                        .with_primary_label(span, "this collection needs both hashing and equality")
                        .with_help("choose a Hashable key or add a Hashable bound to the generic parameter")
                    );
                }
            }
            Ty::Struct { def, args } | Ty::Class { def, args } | Ty::Enum { def, args }
                if !args.is_empty() && !self.checked.contains(part) =>
            {
                let generics = self.ctx.nominal_generics(*def);
                if generics.iter().any(|p| !p.bounds.is_empty()) {
                    self.checked.insert(part.clone());
                    self.ctx.check_type_arguments(&self.ctx.def_name(*def), generics.iter().zip(args), self.env, span, self.bag);
                }
            }
            _ => {}
        });
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        // A temporary closure or a specialization can have no named binding.
        // Type arguments of a generic call need not appear in its return type.
        self.check(&expr.ty, expr.span);
        let type_args = match &expr.kind {
            HirExprKind::FuncRef { type_args, .. } => type_args,
            HirExprKind::Call {
                target:
                    CallTarget::Direct {
                        static_receiver,
                        type_args,
                        ..
                    }
                    | CallTarget::TraitConformance {
                        static_receiver,
                        type_args,
                        ..
                    }
                    | CallTarget::GenericTrait {
                        static_receiver,
                        type_args,
                        ..
                    },
                ..
            } => {
                if let Some(receiver) = static_receiver {
                    self.check(receiver, expr.span);
                }
                type_args
            }
            _ => return true,
        };
        for ty in type_args {
            self.check(ty, expr.span);
        }
        true
    }
}

pub(crate) fn check_function(
    ctx: &SemaContext,
    function: &HirFunction,
    env: &WhereEnv,
    bag: &mut DiagnosticBag,
) {
    let mut bounds = Bounds::new(ctx, env, bag);
    for parameter in &function.params {
        bounds.check(&parameter.ty, parameter.span);
    }
    bounds.check(&function.ret_ty, function.span);
    for local in &function.locals {
        if !local.is_param {
            bounds.check(&local.ty, local.span);
        }
    }
    if let Some(body) = &function.body {
        visit_block(body, &mut |expr: &HirExpr| bounds.expression(expr));
    }
}

pub(crate) fn check_declarations(ctx: &SemaContext, module: &HirModule, bag: &mut DiagnosticBag) {
    let env = WhereEnv::default();
    for binding in &module.module_lets {
        let mut bounds = Bounds::new(ctx, &env, bag);
        bounds.check(&binding.ty, binding.span);
        visit_expr(&binding.init, &mut |expr: &HirExpr| bounds.expression(expr));
    }
    for (generics, fields, span) in module
        .structs
        .iter()
        .map(|s| (&s.generics, &s.fields, s.span))
        .chain(
            module
                .classes
                .iter()
                .map(|c| (&c.generics, &c.fields, c.span)),
        )
    {
        let env = WhereEnv::build(ctx, generics, &[], span, bag);
        let mut bounds = Bounds::new(ctx, &env, bag);
        for field in fields {
            bounds.check(&field.ty, field.span);
            if let Some(default) = &field.default_expr {
                visit_expr(default, &mut |expr: &HirExpr| bounds.expression(expr));
            }
        }
    }
    for e in &module.enums {
        let env = WhereEnv::build(ctx, &e.generics, &[], e.span, bag);
        let mut bounds = Bounds::new(ctx, &env, bag);
        for case in &e.cases {
            for ty in &case.payload {
                bounds.check(ty, case.span);
            }
        }
    }
    for alias in &module.type_aliases {
        let env = WhereEnv::build(ctx, &alias.generics, &[], alias.span, bag);
        Bounds::new(ctx, &env, bag).check(&alias.target, alias.span);
    }
}
