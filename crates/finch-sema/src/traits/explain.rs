//! Says which small trait is missing, and why a type needs it.

use finch_diagnostics::Diagnostic;

use super::{conformances_overlap, satisfies_trait};
use crate::assoc::WhereEnv;
use crate::collect::{ImplInfo, SemaContext};
use crate::hir::HirConformance;
use crate::ids::{DefId, WellKnown};
use crate::ty::Ty;

/// The supertraits that `ty` does not implement. One that it does implement
/// reports its own, and `refused` holds those that have an error already.
pub(super) fn missing_supertraits(
    ctx: &SemaContext,
    ty: &Ty,
    supertraits: &[DefId],
    refused: &[&ImplInfo],
    env: &WhereEnv,
) -> Vec<DefId> {
    let mut pending: Vec<_> = supertraits.iter().rev().copied().collect();
    let mut missing = Vec::new();
    while let Some(bound) = pending.pop() {
        let refused_here = |imp: &&ImplInfo| {
            imp.trait_def == Some(bound) && conformances_overlap(&imp.target_ty, ty)
        };
        if missing.contains(&bound)
            || satisfies_trait(ctx, ty, bound, env)
            || refused.iter().any(refused_here)
        {
            continue;
        }
        missing.push(bound);
        // A cursor is a sequence and a sequence is iterable without a block.
        if matches!(
            WellKnown::from_def_id(bound),
            Some(WellKnown::Cursor | WellKnown::Sequence)
        ) {
            continue;
        }
        if let Some(info) = ctx.traits.get(&bound) {
            pending.extend(info.supertraits.iter().rev());
        }
    }
    missing
}

/// Lists every missing supertrait at once, with what its implementation needs.
pub(super) fn supertraits_error(
    ctx: &SemaContext,
    conf: &HirConformance,
    missing: &[DefId],
    env: &WhereEnv,
) -> Diagnostic {
    let target = ctx.display_ty(&conf.target_ty);
    let name = ctx.def_name(conf.trait_def);
    let names = missing.iter().map(|&t| format!("`{}`", ctx.def_name(t)));
    let names = joined(&names.collect::<Vec<_>>());
    let plural = if missing.len() == 1 { "" } else { "s" };
    let mut error = Diagnostic::error(format!(
        "`{target}` implements `{name}` and not its supertrait{plural} {names}"
    ))
    .with_code("E0266")
    .with_primary_label(conf.span, format!("`{name}` needs {names}"));
    let params: Vec<_> = conf.generics.iter().map(|g| g.name.as_str()).collect();
    let params = match &params[..] {
        [] => String::new(),
        params => format!("<{}>", params.join(", ")),
    };
    for &bound in missing {
        if bound == WellKnown::Send.def_id() {
            error = ctx.explain_missing_send(error, &conf.target_ty, env);
            continue;
        }
        let Some(info) = ctx.traits.get(&bound) else {
            continue;
        };
        let bound = &info.name;
        let required = info.methods.iter().map(|id| &ctx.funcs[id]);
        let required: Vec<_> = required
            .filter(|sig| !sig.has_body)
            .map(|sig| format!("`{}`", sig.callable_key))
            .collect();
        error = error.with_help(if conf.is_synthesized {
            format!("name `{bound}` beside `{name}`, or write `impl{params} {bound} for {target}`")
        } else if required.is_empty() {
            format!("write `impl{params} {bound} for {target} {{}}`")
        } else {
            let required = joined(&required);
            format!(
                "put {required} of `{bound}` into this block, or write `impl{params} {bound} for {target}`"
            )
        });
    }
    error
}

/// `a`, `a and b`, `a, b and c`.
fn joined(names: &[String]) -> String {
    match names {
        [first @ .., before, last] => {
            let first: String = first.iter().map(|name| format!("{name}, ")).collect();
            format!("{first}{before} and {last}")
        }
        names => names.concat(),
    }
}
