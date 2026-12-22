//! A call through a generic bound or `any Trait` selects its implementation
//! later, possibly in another module. The caller can only check a contract
//! that the trait's own signature fixes. An implementation that would ask
//! more of its callers is refused, so a new one never breaks a distant call.

use super::{
    ClosureEnforcer, ValueShareProof,
    calls::{checked_at_call, needs_contract},
    dispatchers::is_trait_method,
    summaries::Summary,
};
use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{FuncKind, HirBlock, HirFunction, ParamSummary, ShareRequirement};
use crate::ids::LocalId;
use crate::traits::is_ty_send;
use crate::ty::Ty;
use finch_diagnostics::{Diagnostic, Span};

/// The parameter that a trait method may not give to another task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Parameter {
    name: String,
    method: String,
    /// The declaration that would let several tasks use the value.
    promise: String,
    span: Span,
}

impl Parameter {
    pub(super) fn span(&self) -> Span {
        self.span
    }

    pub(super) fn error(&self, crossing: Span) -> Diagnostic {
        let Self {
            name,
            method,
            promise,
            span,
        } = self;
        Diagnostic::error(format!(
            "trait method `{method}` cannot share parameter `{name}` with another task"
        ))
        .with_code("E0421")
        .with_primary_label(crossing, format!("`{name}` may reach another task here"))
        .with_secondary_label(
            *span,
            "callers through the trait may pass a value that only their own task can use",
        )
        .with_help(format!("use `{name}` on the calling task, or {promise}"))
    }
}

/// Callers then prove the value shareable where they supply it.
pub(super) fn promise(ctx: &SemaContext, ty: &Ty, place: &str) -> String {
    let sendable = |ty: &Ty| ctx.display_ty(&ty.clone().with_function_send(true));
    match ty {
        Ty::Fn { .. } => format!("declare it as `{}` in {place}", sendable(ty)),
        Ty::Struct { def, .. } => {
            let plain = ctx.structs.get(def).and_then(|s| {
                let field = s
                    .fields
                    .iter()
                    .find(|f| f.ty.function_is_send() == Some(false))?;
                Some(format!(
                    "declare the field `{}.{}` as `{}`",
                    s.name,
                    field.name,
                    sendable(&field.ty)
                ))
            });
            plain.unwrap_or_else(|| "make every field of its type `Send`".to_string())
        }
        Ty::Param { name, .. } => format!("require `{name}: Send` in {place}"),
        _ => format!("give the parameter a `Send` type in {place}"),
    }
}

/// Visit the open types which [`needs_contract`] defers to a caller.
pub(super) fn open_types<'a>(ty: &'a Ty, out: &mut Vec<&'a Ty>) {
    match ty {
        Ty::Param { .. } | Ty::AssocProj { .. } | Ty::SelfTy => out.push(ty),
        Ty::Array(item) | Ty::Set(item) | Ty::Optional(item) => open_types(item, out),
        Ty::Dict(a, b) | Ty::Result { ok: a, err: b } => {
            open_types(a, out);
            open_types(b, out);
        }
        _ => {}
    }
}

/// Callers owe a requirement no proof. In return they never supply a
/// function that shares its argument, so an implementation may give any
/// value to its callbacks.
pub(super) fn declare(func: &HirFunction, summaries: &mut [ParamSummary]) {
    if is_trait_method(func) {
        for summary in summaries {
            summary.called_unchecked = true;
        }
    }
}

/// A default body answers for its own tasks, like any other implementation.
/// Its inferred need must not leak into the contract of the requirement.
pub(super) fn keep_declared(func: &HirFunction, computed: &mut [ParamSummary]) {
    if func.kind == FuncKind::TraitDefault {
        for summary in computed {
            summary.crosses_task = false;
            summary.reaches_task = false;
            summary.required_sharing = ShareRequirement::Local;
        }
    }
}

/// Parameters whose inferred use asks for a proof that no caller through
/// the trait would give.
pub(super) fn unchecked(
    ctx: &SemaContext,
    env: &WhereEnv,
    func: &HirFunction,
    body: &HirBlock,
) -> Vec<(LocalId, Parameter)> {
    let inferred;
    let used = match func.kind {
        FuncKind::TraitDefault => {
            inferred = Summary::inferred(ctx, func, body, true);
            Some(&inferred)
        }
        FuncKind::TraitImplMethod => ctx.callback_summaries.get(&func.def_id),
        _ => return Vec::new(),
    };
    let owner = func.trait_def.and_then(|def| ctx.traits.get(&def));
    let method = owner.map_or_else(
        || func.name.clone(),
        |tr| format!("{}.{}", tr.name, func.name),
    );
    func.params
        .iter()
        .zip(used.into_iter().flatten())
        .filter(|(param, used)| {
            (used.crosses_task || used.required_sharing != ShareRequirement::Local)
                && !is_ty_send(ctx, &param.ty, env)
        })
        .map(|(param, _)| {
            let parameter = Parameter {
                name: param.int_name.clone(),
                method: method.clone(),
                promise: promise(ctx, &param.ty, "the trait and its implementations"),
                span: param.span,
            };
            (param.local_id, parameter)
        })
        .collect()
}

impl ClosureEnforcer<'_> {
    /// Mark the parameters before checking the body. The error then points
    /// at the use that crosses, including through an alias or a helper.
    pub(super) fn refuse_unchecked(&mut self, params: &[(LocalId, Parameter)]) {
        self.checks_open_types = !params.is_empty();
        for (id, param) in params {
            let ty = &self.locals[id.index()].ty;
            // Other types cannot cross here in any function. Those already
            // have an error with advice for the type.
            if checked_at_call(ty) || needs_contract(ty, true) {
                self.value_share
                    .insert(*id, ValueShareProof::HiddenByTrait(param.clone()));
            }
        }
    }
}
