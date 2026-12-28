//! Interprocedural fixed-point callback summary inference, closure capture analysis,
//! stored-closure value-level sharing proofs, consuming (`sending`) capture invocation
//! bounds, pending `par let` capture resolution, and `Scope` non-escape verification
//! (`guide/src/functions-and-closures.md#closures`, `guide/src/green-threads.md#structured-parallelism-with-par-let`, `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`).

mod calls;
mod captures;
mod dispatchers;
mod enforce;
mod factories;
mod summaries;
mod trait_methods;

pub(crate) use calls::{CallTargets, has_elements};

use std::collections::BTreeMap;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{HirClosureCapture, HirExpr, HirExprKind, HirModule};
use crate::ids::{DefId, ModuleId};
use crate::traits::is_ty_send;
use crate::ty::Ty;
use enforce::check_fn_closures;

/// Value-level sharing status for a local holding a closure or struct containing closures
/// (`guide/src/functions-and-closures.md#capturing-values-in-closures`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ValueShareProof {
    /// Proven safe to share across tasks (e.g. `Job(run: { answer })`, capture-free closure).
    ProvenShareable,
    /// Safe to share, because each use that shares it obliges the callers of
    /// this function to prove it. A `move` ends that: `summaries` asks nothing
    /// of a caller for a value that one task takes over.
    ProvenByCallers,
    /// Proven NOT safe to share (e.g. `makeCounter()`, `Job(run: makeCounter())`, mutable slot or task-local capture).
    UnsafeToShare { reason: String, span: Span },
    /// A trait method's parameter. Its callers were never told that it crosses.
    HiddenByTrait(trait_methods::Parameter),
    /// Opaque / unknown origin (e.g. return value of an unanalyzed call) -> usable locally, rejected for sharing!
    Unknown,
}

fn child_scope_error(span: Span) -> Diagnostic {
    Diagnostic::error("child task cannot capture parent `Scope`")
        .with_code(codes::E0420)
        .with_primary_label(span, "this scope belongs to the parent task")
        .with_help("open a nested `withScope` inside the child to start more tasks")
}

impl ValueShareProof {
    fn consumed_capture(cap: &HirClosureCapture) -> Self {
        Self::UnsafeToShare {
            reason: format!("consumes captured `{}`", cap.name),
            span: cap.span,
        }
    }

    fn mutable_capture(cap: &HirClosureCapture) -> Self {
        Self::UnsafeToShare {
            reason: format!("captures mutable `var {}`", cap.name),
            span: cap.span,
        }
    }

    fn task_local_capture(ctx: &SemaContext, cap: &HirClosureCapture) -> Self {
        Self::UnsafeToShare {
            reason: format!(
                "captures task-local `{}` (`{}`)",
                cap.name,
                ctx.display_ty(&cap.ty)
            ),
            span: cap.span,
        }
    }

    fn is_proven(&self) -> bool {
        matches!(self, Self::ProvenShareable | Self::ProvenByCallers)
    }

    /// What is still known about a value after `move`. A transfer does not
    /// change the captures of a closure, so a fact about them stays true.
    fn after_move(&self) -> Self {
        match self {
            Self::ProvenShareable | Self::UnsafeToShare { .. } => self.clone(),
            Self::ProvenByCallers | Self::HiddenByTrait(_) | Self::Unknown => Self::Unknown,
        }
    }

    fn join(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::ProvenShareable, Self::ProvenShareable) => Self::ProvenShareable,
            (a, b) if a.is_proven() && b.is_proven() => Self::ProvenByCallers,
            (u @ (Self::UnsafeToShare { .. } | Self::HiddenByTrait(_)), _)
            | (_, u @ (Self::UnsafeToShare { .. } | Self::HiddenByTrait(_))) => u.clone(),
            _ => Self::Unknown,
        }
    }
}

/// Runs fixed-point callback summary inference and enforces all closure, stored-closure,
/// `par let`, consuming-capture, and `Scope`-escape rules across `hir_modules`.
pub fn analyze_closures_and_callbacks(
    ctx: &mut SemaContext,
    hir_modules: &mut BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    let imported = ctx.callback_summaries.clone();
    let start = bag.len();
    loop {
        summaries::infer(ctx, hir_modules.values().flat_map(HirModule::callables));
        let factories = factories::infer(ctx, hir_modules);
        let mut confined = Vec::new();
        for f in hir_modules.values_mut().flat_map(HirModule::callables_mut) {
            let found = check_fn_closures(ctx, &factories, f, bag);
            if !found.is_empty() {
                confined.push((f.def_id, found));
            }
        }
        if confined.is_empty() {
            return;
        }
        // A helper calls these parameters with a value that it cannot prove
        // shareable. That is safe if every caller passes a function that
        // keeps the value on its task. Check them again under that rule.
        for (function, found) in confined {
            let known = ctx.confined_callbacks.entry(function).or_default();
            known.extend(found);
        }
        ctx.callback_summaries.clone_from(&imported);
        bag.split_off(start);
    }
}

// `CallTarget::static_callee_def` is the one resolved identity that drives
// dependency tracking, inference and the use-site checks for callback
// arguments. A call through `any Trait` has none and is skipped today: no
// callback summary is looked up for it. That is kept as it is until it is
// decided whether the summary of the requirement should stand in.

/// Inference has already put ordinary arguments into parameter order. Only
/// intrinsic signatures that omit defaulted slots need an explicit mapping.
/// `None` keeps the original indices, including during error recovery.
pub(crate) fn align_arg_param_indices(
    ctx: &SemaContext,
    callee_def: Option<DefId>,
    args: &[HirExpr],
    num_sums: usize,
) -> Option<Vec<usize>> {
    if args.len() >= num_sums {
        return None;
    }
    let sig = ctx.funcs.get(&callee_def?)?;
    if sig.params.len() != num_sums {
        return None;
    }
    let is_default: Vec<bool> = sig.params.iter().map(|p| p.has_default()).collect();
    fn rec(
        params: &[crate::collect::ParamSig],
        is_default: &[bool],
        args: &[HirExpr],
        pi: usize,
        ai: usize,
        out: &mut Vec<usize>,
    ) -> bool {
        if ai == args.len() {
            return is_default[pi..].iter().all(|&d| d);
        }
        if pi == params.len() || params.len() - pi < args.len() - ai {
            return false;
        }
        let arg_is_fn = matches!(args[ai].ty, Ty::Fn { .. });
        let param_is_fn = matches!(params[pi].ty, Ty::Fn { .. });
        let param_is_generic = matches!(params[pi].ty, Ty::Param { .. });
        let compat = arg_is_fn == param_is_fn
            || param_is_generic
            || matches!(args[ai].ty, Ty::Error | Ty::Never)
            || matches!(params[pi].ty, Ty::Error);
        if compat {
            out.push(pi);
            if rec(params, is_default, args, pi + 1, ai + 1, out) {
                return true;
            }
            out.pop();
        }
        if is_default[pi] && rec(params, is_default, args, pi + 1, ai, out) {
            return true;
        }
        false
    }
    let mut out = Vec::with_capacity(args.len());
    rec(&sig.params, &is_default, args, 0, 0, &mut out).then_some(out)
}

/// In `post(box.x)` the caller reads `box.x` before `post` can spawn.
/// A callee that shares this result needs no access to `box`. The same holds
/// for a method result in `post(box.read())` or `post(box.read()?)`. A
/// surrounding `par let` still moves evaluation of the entire call into the child.
fn is_send_projection(ctx: &SemaContext, env: &WhereEnv, arg: &HirExpr) -> bool {
    let mut source = arg;
    while let HirExprKind::Propagate(inner)
    | HirExprKind::ForceUnwrap(inner)
    | HirExprKind::Check { expr: inner, .. } = &source.kind
    {
        source = inner;
    }
    matches!(
        source.kind,
        HirExprKind::FieldAccess { .. }
            | HirExprKind::ComputedPropAccess { .. }
            | HirExprKind::TupleIndex { .. }
            | HirExprKind::Call {
                receiver: Some(_),
                ..
            }
    ) && is_ty_send(ctx, &arg.ty, env)
}
