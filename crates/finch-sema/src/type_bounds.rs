//! Validate generic bounds after inference and conformance collection.
//! Even an empty table or a type nested inside an optional needs usable
//! implementations before the backend can build its descriptors.

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::HirGenericParam;
use crate::isolation::{ReferenceSharing, class_sharing};
use crate::traits::satisfies_trait;
use crate::visit::{visit_block, visit_expr};
use crate::{
    CallTarget, DefId, Diagnostic, DiagnosticBag, HirExpr, HirExprKind, HirFunction, HirModule,
    Span, Ty, WellKnown,
};
use std::collections::{HashMap, HashSet};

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
                    if crate::ranges::report_walk(self, ty, req_trait, span, bag) {
                        continue;
                    }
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
                    if req_trait == WellKnown::Send.def_id() {
                        diag = self.explain_missing_send(diag, ty, env);
                    }
                    bag.emit(diag);
                }
            }
        }
    }

    /// Explain a failed `Send` bound. Point at the field that keeps the value
    /// in one task and say what to change.
    pub(crate) fn explain_missing_send(
        &self,
        diag: Diagnostic,
        ty: &Ty,
        env: &WhereEnv,
    ) -> Diagnostic {
        let Some(part) = self.task_local_part(ty, env, &mut HashSet::new()) else {
            return diag;
        };
        let diag = match part.span {
            Some(span) => diag.with_secondary_label(span, "this field keeps it in one task"),
            None => diag,
        };
        diag.with_note(part.reason).with_help(part.advice)
    }

    fn task_local_part(
        &self,
        ty: &Ty,
        env: &WhereEnv,
        visited: &mut HashSet<Ty>,
    ) -> Option<TaskLocal> {
        let ty = env.normalize(self, ty);
        if satisfies_trait(self, &ty, WellKnown::Send.def_id(), env) || !visited.insert(ty.clone())
        {
            return None;
        }
        let cause = |reason: String, advice| {
            Some(TaskLocal {
                reason,
                advice,
                span: None,
            })
        };
        let bind = |generics: &[HirGenericParam], args: &[Ty]| -> HashMap<_, _> {
            let ids = generics.iter().map(|p| p.id);
            ids.zip(args.iter().cloned()).collect()
        };
        let name = self.display_ty(&ty);
        let (owner, fields, subst) = match &ty {
            Ty::Fn { .. } => {
                return cause(
                    format!("`{name}` can capture values that it changes"),
                    "write the type as `((Input) -> Output) & Send`",
                );
            }
            Ty::Existential { .. } => {
                return cause(
                    format!("the value behind `{name}` may belong to one task"),
                    "write the type as `any Trait & Send`",
                );
            }
            Ty::Param { .. } | Ty::AssocProj { .. } => {
                return cause(
                    format!("nothing requires `{name}` to be `Send`"),
                    "add the bound to the declaration, as in `<T: Send>`",
                );
            }
            Ty::Class { def, args } => {
                let class = self.classes.get(def)?;
                match class_sharing(self, class) {
                    ReferenceSharing::Mutable(field) => {
                        let span = class
                            .fields
                            .iter()
                            .find(|f| f.name == field)
                            .map(|f| f.span);
                        return Some(TaskLocal {
                            reason: format!("class `{}` has mutable field `{field}`", class.name),
                            advice: "declare the field with `let`, keep shared state in an `actor` or a `Mutex`, or do this work in one task",
                            span: span.filter(|span| !span.is_dummy()),
                        });
                    }
                    ReferenceSharing::Cursor => {
                        return cause(
                            format!("class `{}` is a cursor and belongs to one task", class.name),
                            "share the collection and open a new cursor in each task",
                        );
                    }
                    ReferenceSharing::Isolated | ReferenceSharing::CheckFields => {}
                }
                (&class.name, &class.fields, bind(&class.generics, args))
            }
            Ty::Struct { def, args } => {
                let value = self.structs.get(def)?;
                (&value.name, &value.fields, bind(&value.generics, args))
            }
            Ty::Enum { def, args } => {
                let choice = self.enums.get(def)?;
                let subst = bind(&choice.generics, args);
                let mut payloads = choice.cases.iter().flat_map(|case| &case.payload);
                return payloads.find_map(|payload| {
                    self.task_local_part(&payload.substitute(&subst, None), env, visited)
                });
            }
            _ => {
                let mut found = None;
                ty.all_parts(&ty, &mut |part, _| {
                    found = self.task_local_part(part, env, visited);
                    found.is_none()
                });
                return found.or_else(|| {
                    cause(
                        format!("`{name}` belongs to one task"),
                        "use it in the task that made it",
                    )
                });
            }
        };
        fields.iter().find_map(|field| {
            let mut part =
                self.task_local_part(&field.ty.substitute(&subst, None), env, visited)?;
            part.reason = format!("field `{owner}.{}`: {}", field.name, part.reason);
            Some(part)
        })
    }
}

/// The stored value that keeps its owner in one task.
struct TaskLocal {
    reason: String,
    advice: &'static str,
    span: Option<Span>,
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

pub(crate) fn check_declarations(
    ctx: &mut SemaContext,
    module: &HirModule,
    bag: &mut DiagnosticBag,
) {
    let env = WhereEnv::default();
    for binding in &module.module_lets {
        ctx.look_from(binding.span, false);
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
        ctx.look_from(span, false);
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
        ctx.look_from(e.span, false);
        let env = WhereEnv::build(ctx, &e.generics, &[], e.span, bag);
        let mut bounds = Bounds::new(ctx, &env, bag);
        for case in &e.cases {
            for ty in &case.payload {
                bounds.check(ty, case.span);
            }
        }
    }
    for alias in &module.type_aliases {
        ctx.look_from(alias.span, false);
        let env = WhereEnv::build(ctx, &alias.generics, &[], alias.span, bag);
        Bounds::new(ctx, &env, bag).check(&alias.target, alias.span);
    }
}
