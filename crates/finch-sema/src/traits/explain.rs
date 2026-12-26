//! Says which small trait is missing, and why a type needs it.

use std::cell::RefCell;

use finch_diagnostics::{Diagnostic, Span};

use super::{
    conformances_overlap, match_conformance_head, satisfies_builtin_trait, satisfies_trait,
};
use crate::assoc::WhereEnv;
use crate::collect::{ImplInfo, SemaContext};
use crate::hir::{HirConformance, HirWherePredicate};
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

/// More steps than this say nothing that a reader still needs.
const MAX_STEPS: usize = 8;

impl SemaContext {
    /// Marks `span`, where `ty` had to conform to `bound`, and says which trait
    /// is missing and how `bound` leads to it.
    pub(crate) fn explain_missing(
        &self,
        error: Diagnostic,
        span: Span,
        ty: &Ty,
        bound: DefId,
        env: &WhereEnv,
    ) -> Diagnostic {
        let shown = self.display_ty(ty);
        let name = self.def_name(bound);
        let label = format!("`{shown}` does not conform to `{name}`");
        if bound == WellKnown::Send.def_id() {
            return self.explain_missing_send(error.with_primary_label(span, label), ty, env);
        }
        let mut why = Why {
            ctx: self,
            env,
            steps: Vec::new(),
            seen: Vec::new(),
        };
        let last = why.follow(ty, bound);
        let mut steps = why.steps.into_iter();
        let mut error = match steps.next() {
            Some(first) => {
                // The label names the type already.
                let first = first.replacen(&format!("`{shown}` has no"), "it has no", 1);
                error.with_primary_label(span, format!("{label}: {first}"))
            }
            None => error.with_primary_label(span, label),
        };
        for step in steps {
            error = error.with_note(step);
        }
        let Some((ty, bound)) = last else {
            return error;
        };
        let (shown, bound) = (self.display_ty(&ty), self.def_name(bound));
        match ty {
            Ty::Param { .. } => error.with_help(format!(
                "add the bound where `{shown}` is declared, as in `<{shown}: {bound}>`"
            )),
            Ty::AssocProj { .. } => {
                error.with_help(format!("add the condition `where {shown}: {bound}`"))
            }
            _ => error,
        }
    }
}

/// The steps from a missing bound to the small trait behind it.
struct Why<'a> {
    ctx: &'a SemaContext,
    env: &'a WhereEnv,
    steps: Vec<String>,
    /// Two implementations can need each other. Say so once.
    seen: Vec<(Ty, DefId)>,
}

impl Why<'_> {
    /// Returns the type and the trait at the end of the way.
    fn follow(&mut self, ty: &Ty, bound: DefId) -> Option<(Ty, DefId)> {
        let ctx = self.ctx;
        let ty = self.env.normalize(ctx, ty);
        let lacks = |ty: &Ty, bound| !satisfies_trait(ctx, ty, bound, self.env);
        let question = (ty.clone(), bound);
        if self.steps.len() >= MAX_STEPS || self.seen.contains(&question) || !lacks(&ty, bound) {
            return None;
        }
        self.seen.push(question);
        // A native type can depend on its parts, as `[T]: Equatable` does.
        let part = RefCell::new(None);
        if let Some(known) = WellKnown::from_def_id(bound) {
            satisfies_builtin_trait(&ty, known, |part_ty, needed| {
                let missing = lacks(part_ty, needed);
                if missing && *part_ty != ty {
                    part.borrow_mut()
                        .get_or_insert_with(|| (part_ty.clone(), needed));
                }
                !missing
            });
        }
        if let Some((part, needed)) = part.into_inner() {
            return self.step(&ty, bound, part, needed);
        }
        // An implementation exists, and one of its conditions does not hold.
        for &id in ctx.conformances_for_trait(bound) {
            let Some(conf) = ctx.conformance(id) else {
                continue;
            };
            let Some(subst) = match_conformance_head(&conf.target_ty, &ty) else {
                continue;
            };
            let bounds = conf.generics.iter().flat_map(|param| {
                let arg = subst.get(&param.id).cloned();
                let pair = |&needed: &DefId| arg.clone().map(|arg| (arg, needed));
                param.bounds.iter().filter_map(pair).collect::<Vec<_>>()
            });
            let apply = |part: &Ty| {
                let part = part.substitute(&subst, Some(&ty));
                self.env.normalize(ctx, &part)
            };
            let conditions = conf.where_predicates.iter().filter_map(|p| match p {
                HirWherePredicate::Bound { ty, trait_def } => Some((apply(ty), *trait_def)),
                HirWherePredicate::Equal { .. } => None,
            });
            if let Some((part, needed)) = bounds.chain(conditions).find(|(t, b)| lacks(t, *b)) {
                return self.step(&ty, bound, part, needed);
            }
            for predicate in &conf.where_predicates {
                if let HirWherePredicate::Equal { lhs, rhs } = predicate
                    && !self.env.are_equal(ctx, &apply(lhs), &apply(rhs))
                {
                    let shown = [&ty, lhs, rhs, &apply(lhs)].map(|t| ctx.display_ty(t));
                    let [ty, lhs, rhs, found] = shown;
                    self.steps.push(format!(
                        "`{ty}` conforms to `{}` only if `{lhs} == {rhs}`, and `{lhs}` is `{found}`",
                        ctx.def_name(bound)
                    ));
                    return None;
                }
            }
        }
        // Nothing implements it, and a supertrait is missing too.
        let supertraits = ctx.traits.get(&bound).map(|info| &info.supertraits);
        if !matches!(ty, Ty::Param { .. } | Ty::AssocProj { .. })
            && let Some(&needed) = supertraits
                .into_iter()
                .flatten()
                .find(|&&needed| lacks(&ty, needed))
        {
            return self.step(&ty, bound, ty.clone(), needed);
        }
        Some((ty, bound))
    }

    /// `ty` lacks `bound` because `part` lacks `needed`.
    fn step(&mut self, ty: &Ty, bound: DefId, part: Ty, needed: DefId) -> Option<(Ty, DefId)> {
        let ctx = self.ctx;
        let [shown, part_shown] = [ty, &part].map(|t| ctx.display_ty(t));
        let [bound_name, needed_name] = [bound, needed].map(|t| ctx.def_name(t));
        self.steps.push(if *ty == part {
            format!("`{shown}` has no `{needed_name}`, which `{bound_name}` needs")
        } else if bound == needed {
            format!("`{shown}` conforms to `{bound_name}` only if `{part_shown}` does")
        } else {
            format!(
                "`{shown}` conforms to `{bound_name}` only if `{part_shown}` conforms to `{needed_name}`"
            )
        });
        self.follow(&part, needed)
    }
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
