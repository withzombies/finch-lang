//! Finds the implementation of a trait that applies to a type.

use std::cell::Cell;
use std::collections::HashMap;

use super::builtin::{
    builtin_iterable_item, is_iter_projection, iter_projection, satisfies_builtin_trait,
};
use super::erased::{erased_bounds, supports_erased_bound};
use super::send::is_ty_send;
use crate::assoc::WhereEnv;
use crate::collect::{FuncSig, SemaContext};
use crate::hir::HirConformance;
use crate::ids::{ConformanceId, DefId, TypeParamId, WellKnown};
use crate::ty::Ty;

/// Looks up the inferred associated-type binding `base.assoc_name` for `trait_def`
/// from the stored conformances and built-in iterables (`Array`, `String`, `Range`, `Dict`, `Set`).
///
/// `LowerCtx::project` in `finch-mir` answers the same question for the concrete
/// types of a lowered program. This one also takes open types, such as `S` and
/// `Self`, and leaves it to `WhereEnv` to normalize the answer. Change the two together.
pub fn lookup_assoc_binding(
    ctx: &SemaContext,
    base: &Ty,
    trait_def: DefId,
    assoc_name: &str,
) -> Option<Ty> {
    let iter = WellKnown::Iterable.def_id();
    let sequence = WellKnown::Sequence.def_id();
    let cursor = WellKnown::Cursor.def_id();
    if (trait_def == iter || trait_def == sequence) && assoc_name == "Iter" {
        if is_iter_projection(base)
            || ctx.conformances_for_trait(cursor).iter().any(|&id| {
                ctx.conformance(id)
                    .is_some_and(|c| match_conformance_head(&c.target_ty, base).is_some())
            })
        {
            return Some(base.clone());
        }
        if builtin_iterable_item(base).is_some() {
            return Some(iter_projection(base.clone()));
        }
        // The method requirement lives on Sequence, but its cursor type
        // is interchangeable with the associated type on Iterable.
        if trait_def == iter
            && !matches!(base, Ty::Param { .. } | Ty::SelfTy)
            && let Some(ty) = lookup_assoc_binding(ctx, base, sequence, "Iter")
        {
            return Some(ty);
        }
        if trait_def == sequence && matches!(base, Ty::Param { .. } | Ty::SelfTy) {
            return Some(iter_projection(base.clone()));
        }
    }
    if trait_def == cursor
        && assoc_name == "Item"
        && let Ty::AssocProj { base: iter_src, .. } = base
        && is_iter_projection(base)
    {
        return builtin_iterable_item(iter_src);
    }

    // Search concrete & generic conformances indexed by trait_def
    for &id in ctx.conformances_for_trait(trait_def) {
        let Some(conf) = ctx.conformance(id) else {
            continue;
        };
        if let Some(subst) = match_conformance_head(&conf.target_ty, base)
            && let Some(bound_ty) = conf.assoc_bindings.get(assoc_name)
        {
            return Some(bound_ty.substitute(&subst, Some(base)));
        }
    }
    None
}

/// Matches a conformance head `head` (possibly containing generic `Ty::Param`s) against concrete `target`.
pub fn match_conformance_head(head: &Ty, target: &Ty) -> Option<HashMap<TypeParamId, Ty>> {
    let mut subst = HashMap::new();
    if match_head_inner(head, target, &mut subst) {
        Some(subst)
    } else {
        None
    }
}

fn match_head_inner(head: &Ty, target: &Ty, subst: &mut HashMap<TypeParamId, Ty>) -> bool {
    match (head, target) {
        (Ty::Param { id, .. }, actual) => {
            if let Some(prev) = subst.get(id) {
                prev == actual
            } else {
                subst.insert(*id, actual.clone());
                true
            }
        }
        _ if head.same_labels_and_transfers(target) => head
            .all_parts(target, &mut |h, t| match_head_inner(h, t, subst))
            .unwrap_or_else(|| head == target),
        _ => false,
    }
}

/// The conditions of nested types end long before this.
const MAX_SEARCHES: usize = 128;

thread_local! {
    /// How many implementations wait for the answer to one of their conditions.
    /// One search stays on one thread, as the native stack that it fills.
    static SEARCHES: Cell<usize> = const { Cell::new(0) };
}

struct Search;

impl Search {
    /// `None` if too many searches for an implementation are open.
    fn enter() -> Option<Self> {
        let open = SEARCHES.get();
        (open < MAX_SEARCHES).then(|| {
            SEARCHES.set(open + 1);
            Self
        })
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        SEARCHES.set(SEARCHES.get() - 1);
    }
}

/// Matching the nominal type alone is insufficient: a conditional impl
/// provides methods only when the receiver satisfies its bounds.
fn applicable_substitution(
    ctx: &SemaContext,
    conf: &HirConformance,
    receiver: &Ty,
    env: &WhereEnv,
) -> Option<HashMap<TypeParamId, Ty>> {
    // A condition can ask for the same trait of another type. If that has no
    // end, the implementation does not apply.
    let _search = Search::enter()?;
    match_applicable_conformance(
        conf,
        receiver,
        |ty, bound| satisfies_trait(ctx, ty, bound, env),
        |left, right| env.are_equal(ctx, left, right),
    )
}

/// Both a checked call and an implicit operation such as final release must
/// match the full implementation head and all of its conditions. The checker
/// can rely on assumed bounds, while specialization has concrete types.
pub fn match_applicable_conformance(
    conf: &HirConformance,
    receiver: &Ty,
    satisfies: impl Fn(&Ty, DefId) -> bool,
    equal: impl Fn(&Ty, &Ty) -> bool,
) -> Option<HashMap<TypeParamId, Ty>> {
    let subst = match_conformance_head(&conf.target_ty, receiver)?;
    for param in &conf.generics {
        let arg = subst.get(&param.id)?;
        if !param.bounds.iter().all(|&bound| satisfies(arg, bound)) {
            return None;
        }
    }
    for predicate in &conf.where_predicates {
        let apply = |ty: &Ty| ty.substitute(&subst, Some(receiver));
        if !predicate.holds(apply, &satisfies, &equal) {
            return None;
        }
    }
    Some(subst)
}

/// Finds the unique applicable conformance and the receiver's type arguments.
pub fn find_conformance<'a>(
    ctx: &'a SemaContext,
    ty: &Ty,
    trait_def: DefId,
    where_env: &WhereEnv,
) -> Option<(&'a HirConformance, HashMap<TypeParamId, Ty>)> {
    let norm = where_env.normalize(ctx, ty);
    let by_trait = ctx.conformances_for_trait(trait_def);
    if by_trait.is_empty() {
        return None;
    }
    if let Some(head) = crate::collect::TypeHead::for_ty(&norm) {
        let by_head = ctx
            .conformance_index
            .by_head
            .get(&head)
            .map_or(&[][..], Vec::as_slice);
        if by_head.len() + ctx.conformance_index.blanket.len() < by_trait.len() {
            return by_head
                .iter()
                .chain(ctx.conformance_index.blanket.iter())
                .filter_map(|&id| ctx.conformance(id))
                .filter(|conf| conf.trait_def == trait_def)
                .find_map(|conf| {
                    applicable_substitution(ctx, conf, &norm, where_env).map(|subst| (conf, subst))
                });
        }
    }
    by_trait
        .iter()
        .filter_map(|&id| ctx.conformance(id))
        .find_map(|conf| {
            applicable_substitution(ctx, conf, &norm, where_env).map(|subst| (conf, subst))
        })
}

/// Checks whether `ty` satisfies trait `trait_def` in `where_env` (including derived `Send`,
/// built-in primitive/container conformances, user conformances, and generic bounds).
pub fn satisfies_trait(ctx: &SemaContext, ty: &Ty, trait_def: DefId, where_env: &WhereEnv) -> bool {
    let norm = where_env.normalize(ctx, ty);
    if norm.is_error() {
        return true;
    }

    // 1. `Send` is compiler-derived (`guide/src/isolation-and-sending.md#value-sharing-with-send`)!
    if trait_def == WellKnown::Send.def_id() {
        return is_ty_send(ctx, &norm, where_env);
    }

    // 2. An erased receiver can call individual object-safe methods. To
    // stand in for T: Trait it must support the entire inherited contract.
    if let Ty::Existential { traits, .. } = &norm
        && erased_bounds(ctx, traits).contains(&trait_def)
    {
        return supports_erased_bound(ctx, trait_def);
    }

    // 3. Check generic and associated-type bounds.
    if where_env.has_bound(ctx, &norm, trait_def) {
        return true;
    }

    // 4. Built-in conformances for primitives & containers.
    if let Some(wk) = WellKnown::from_def_id(trait_def)
        && satisfies_builtin_trait(&norm, wk, |ty, bound| {
            satisfies_trait(ctx, ty, bound, where_env)
        })
    {
        return true;
    }

    // 5. Explicit & synthesized conformances.
    find_conformance(ctx, &norm, trait_def, where_env).is_some()
}

/// Concrete implementations select the declared method or its trait default.
/// Generic bounds and existential receivers retain the requirement for dispatch.
#[derive(Debug)]
pub struct TraitMethod {
    pub conformance: Option<ConformanceId>,
    pub trait_def: DefId,
    pub method: DefId,
    pub mapping: Vec<usize>,
}

/// The trait methods with this name that `receiver_ty` has. `accept` picks
/// the full names that fit and says which argument each parameter takes.
pub fn lookup_trait_method_on_ty(
    ctx: &SemaContext,
    receiver_ty: &Ty,
    base_name: &str,
    accept: impl Fn(&FuncSig) -> Option<Vec<usize>>,
    where_env: &WhereEnv,
    is_static: bool,
) -> Vec<TraitMethod> {
    let mut matches = Vec::new();
    let norm = where_env.normalize(ctx, receiver_ty);
    let mut consider = |trait_def, conf: Option<&HirConformance>| {
        let Some(info) = ctx.traits.get(&trait_def) else {
            return;
        };
        for &requirement in &info.methods {
            let sig = &ctx.funcs[&requirement];
            if sig.is_static != is_static || sig.name != base_name {
                continue;
            }
            let Some(mapping) = accept(sig) else {
                continue;
            };
            // Resolve conditional bounds only for selectors that could be called.
            if let Some(conf) = conf
                && applicable_substitution(ctx, conf, &norm, where_env).is_none()
            {
                return;
            }
            let method = conf
                .and_then(|c| c.method_impls.get(&sig.callable_key))
                .copied()
                .unwrap_or(requirement);
            matches.push(TraitMethod {
                conformance: conf.map(|c| c.id),
                trait_def,
                method,
                mapping,
            });
        }
    };
    for bound in where_env.bounds_of(ctx, &norm) {
        consider(bound, None);
    }
    if !is_static && let Ty::Existential { traits, .. } = &norm {
        for bound in erased_bounds(ctx, traits) {
            consider(bound, None);
        }
    }
    ctx.for_each_receiver_conformance(&norm, |conf| {
        consider(conf.trait_def, Some(conf));
    });
    matches.sort_by_key(|m| (m.trait_def, m.method));
    matches.dedup_by_key(|m| (m.trait_def, m.method));
    matches
}
