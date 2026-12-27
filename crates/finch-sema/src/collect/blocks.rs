//! One `impl` block can hold the methods of a trait and of its supertraits.
//! It is divided into one implementation for each trait, so that every later
//! pass sees what separate blocks would give.

use std::collections::BTreeMap;

use finch_diagnostics::{Diagnostic, DiagnosticBag, codes};

use super::{FuncSig, SemaContext};
use crate::hir::Vis;
use crate::ids::{DefId, WellKnown};

/// Moves each method that a supertrait declares into an implementation of that
/// supertrait, with the parameters and conditions of the block. A method that
/// no trait declares stays, and `traits::check_methods` reports it. Returns the
/// implementations.
pub(super) fn divide(ctx: &mut SemaContext, block: DefId, bag: &mut DiagnosticBag) -> Vec<DefId> {
    let info = &ctx.impls[&block];
    let Some(own) = info.trait_def else {
        return vec![];
    };
    let declares = |bound: &DefId, method: &FuncSig| {
        ctx.traits.get(bound).is_some_and(|t| {
            let mut keys = t.methods.iter().map(|id| &ctx.funcs[id].callable_key);
            keys.any(|key| *key == method.callable_key)
        })
    };
    let mut kept = Vec::new();
    let mut moved: BTreeMap<usize, Vec<DefId>> = BTreeMap::new();
    let mut supertraits = None;
    for &id in &info.methods {
        let method = &ctx.funcs[&id];
        if declares(&own, method) {
            kept.push(id);
            continue;
        }
        let supertraits: &mut Vec<_> = supertraits.get_or_insert_with(|| {
            let bounds = crate::traits::erased_bounds(ctx, &[own]).into_iter();
            bounds.filter(|bound| *bound != own).collect()
        });
        let owners = supertraits.iter().enumerate();
        let owners: Vec<_> = owners.filter(|(_, t)| declares(t, method)).collect();
        match owners[..] {
            [] => kept.push(id),
            [(at, _)] => moved.entry(at).or_default().push(id),
            [(_, first), (_, second), ..] => {
                let [own, first, second] = [own, *first, *second].map(|t| ctx.def_name(t));
                bag.emit(
                    Diagnostic::error(format!(
                        "`{}` is a method of `{first}` and of `{second}`, and `{own}` needs both",
                        method.callable_key,
                    ))
                    .with_code(codes::E0275)
                    .with_primary_label(method.span, "this could implement either one")
                    .with_help(format!(
                        "write a separate `impl` for `{first}` and for `{second}`"
                    )),
                );
            }
        }
    }
    let supertraits = supertraits.unwrap_or_default();
    let moved = moved.into_iter().map(|(at, ids)| (supertraits[at], ids));
    let mut parts = vec![(own, block, kept)];
    parts.extend(moved.map(|(bound, ids)| (bound, ctx.def_gen.next_id(), ids)));
    let ids = parts.iter().map(|(_, part, _)| *part).collect();
    for (bound, part, methods) in parts {
        if part != block {
            let mut implementation = ctx.impls[&block].clone();
            implementation.def_id = part;
            implementation.trait_def = Some(bound);
            // An error about this part points at the method that makes it.
            implementation.span = ctx.funcs[&methods[0]].span;
            ctx.impls.insert(part, implementation);
            let vis = ctx.defs.get(&bound).map_or(Vis::Private, |d| d.vis);
            for id in &methods {
                if let Some(sig) = ctx.funcs.get_mut(id) {
                    sig.trait_def = Some(bound);
                    sig.impl_id = Some(part);
                    sig.vis = vis;
                }
                if let Some(def) = ctx.defs.get_mut(id) {
                    def.vis = vis;
                }
            }
        }
        let Some(implementation) = ctx.impls.get_mut(&part) else {
            continue;
        };
        implementation.methods = methods;
        if bound == WellKnown::Drop.def_id()
            && let Some(nominal) = implementation.target_nominal
        {
            let span = implementation.span;
            ctx.check_test_impl(nominal, span, "a `Drop` implementation", bag);
        }
    }
    ids
}
