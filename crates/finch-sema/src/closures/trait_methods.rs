//! A call through a generic bound or `any Trait` selects its implementation
//! later, possibly in another module. The caller can only check a contract
//! that the trait's own signature fixes. An implementation that would ask
//! more of its callers is refused, so a new one never breaks a distant call.

use super::{
    ClosureEnforcer, ValueShareProof,
    calls::{checked_at_call, needs_contract},
    summaries::Summary,
};
use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{FuncKind, HirBlock, HirFunction, HirParam, ParamSummary, ShareRequirement};
use crate::ids::{LocalId, WellKnown};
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
fn promise(ctx: &SemaContext, ty: &Ty) -> String {
    let sendable = |ty: &Ty| ctx.display_ty(&ty.clone().with_function_send(true));
    match ty {
        Ty::Fn { .. } => format!(
            "declare it as `{}` in the trait and its implementations",
            sendable(ty)
        ),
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
        Ty::Param { name, .. } => format!("require `{name}: Send` in the trait"),
        _ => "give the parameter a `Send` type in the trait".to_string(),
    }
}

/// Follow a projection such as `S.Iter.Item` back to `S`.
fn root(mut ty: &Ty) -> &Ty {
    while let Ty::AssocProj { base, .. } = ty {
        ty = base;
    }
    ty
}

/// Visit the open types which [`needs_contract`] defers to a caller.
fn open_types<'a>(ty: &'a Ty, out: &mut Vec<&'a Ty>) {
    match ty {
        Ty::Param { .. } | Ty::AssocProj { .. } => out.push(ty),
        Ty::Array(item) | Ty::Set(item) | Ty::Optional(item) => open_types(item, out),
        Ty::Dict(a, b) | Ty::Result { ok: a, err: b } => {
            open_types(a, out);
            open_types(b, out);
        }
        _ => {}
    }
}

fn has_function_of(ty: &Ty, target: &Ty) -> bool {
    let takes = |p: &Ty| p.find_component(|part| part == target).is_some();
    ty.find_component(|t| matches!(t, Ty::Fn { params, .. } if params.iter().any(takes)))
        .is_some()
}

/// In `each<T>(_ item: T, _ body: (T) -> Int)` the caller supplies both the
/// value and a function that could send it to a task. Ask for the same proof
/// as an ordinary generic function. Without such a function in the signature
/// the caller owes nothing. This reads only the requirement, never its
/// implementations.
fn required_sharing(
    ctx: &SemaContext,
    env: &WhereEnv,
    params: &[HirParam],
    ty: &Ty,
) -> ShareRequirement {
    let mut open = Vec::new();
    open_types(ty, &mut open);
    let mut need = ShareRequirement::Local;
    for part in open {
        if !params.iter().any(|p| has_function_of(&p.ty, root(part))) {
            continue;
        }
        let items = [WellKnown::Iterable, WellKnown::Cursor]
            .iter()
            .any(|t| env.has_bound(ctx, part, t.def_id()));
        need = need.max(if items && part == ty {
            ShareRequirement::Elements
        } else {
            ShareRequirement::Value
        });
    }
    need
}

/// Fix what callers of a requirement must prove before reading any body.
/// Other effects of a default body are still inferred.
pub(super) fn declare(ctx: &SemaContext, func: &HirFunction, summaries: &mut [ParamSummary]) {
    if !matches!(
        func.kind,
        FuncKind::TraitRequirement | FuncKind::TraitDefault
    ) {
        return;
    }
    let env = WhereEnv::for_function(ctx, func);
    for (param, summary) in func.params.iter().zip(summaries) {
        summary.required_sharing = required_sharing(ctx, &env, &func.params, &param.ty);
        // A reducer can receive its previous result on another task.
        summary.feeds_result_back = matches!(&param.ty, Ty::Fn { params, ret, .. }
            if params.first() == Some(ret.as_ref()) && needs_contract(ret, true));
    }
}

/// A default body answers for its own tasks, like any other implementation.
/// Its inferred need must not leak into the contract of the requirement.
pub(super) fn keep_declared(func: &HirFunction, computed: &mut [ParamSummary]) {
    if func.kind == FuncKind::TraitDefault {
        for summary in computed {
            summary.crosses_task = false;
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
    let (requirement, used) = match func.kind {
        FuncKind::TraitDefault => {
            inferred = Summary::inferred(ctx, func, body, true);
            (Some(func.def_id), Some(inferred.as_slice()))
        }
        FuncKind::TraitImplMethod => {
            let requirement = func
                .trait_def
                .and_then(|def| ctx.traits.get(&def))
                .and_then(|tr| {
                    tr.methods.iter().copied().find(|id| {
                        ctx.funcs
                            .get(id)
                            .is_some_and(|f| f.callable_key == func.callable_key)
                    })
                });
            let used = ctx.callback_summaries.get(&func.def_id);
            (requirement, used.map(Vec::as_slice))
        }
        _ => return Vec::new(),
    };
    let declared = requirement.and_then(|id| ctx.callback_summaries.get(&id));
    let owner = func.trait_def.and_then(|def| ctx.traits.get(&def));
    let method = owner.map_or_else(
        || func.name.clone(),
        |tr| format!("{}.{}", tr.name, func.name),
    );
    func.params
        .iter()
        .zip(used.unwrap_or_default())
        .enumerate()
        .filter(|(index, (param, used))| {
            let allowed = declared
                .and_then(|d| d.get(*index))
                .map_or(ShareRequirement::Local, |d| d.required_sharing);
            (used.crosses_task || used.required_sharing > allowed)
                && !is_ty_send(ctx, &param.ty, env)
        })
        .map(|(_, (param, _))| {
            let parameter = Parameter {
                name: param.int_name.clone(),
                method: method.clone(),
                promise: promise(ctx, &param.ty),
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
