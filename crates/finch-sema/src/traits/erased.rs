//! Supertraits, and which traits `any Trait` can stand for.

use std::collections::HashSet;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};

use crate::collect::{FuncSig, SemaContext};
use crate::ids::{DefId, WellKnown};
use crate::ty::Ty;

/// Visit each bound and its supertraits once, in declaration order. Finish
/// the first bound before the next so `any A` uses a prefix of `any A & B`.
/// Both semantic lookup and MIR witness layout use this ordering.
pub fn inherited_traits<'a>(
    roots: &[DefId],
    supertraits: impl Fn(DefId) -> &'a [DefId],
) -> Vec<DefId> {
    if let [single] = roots
        && *single != WellKnown::Send.def_id()
        && supertraits(*single).is_empty()
    {
        return roots.to_vec();
    }
    let mut pending: Vec<_> = roots.iter().rev().copied().collect();
    let mut ordered = Vec::with_capacity(roots.len());
    let mut seen = HashSet::new();
    while let Some(bound) = pending.pop() {
        if !seen.insert(bound) || bound == WellKnown::Send.def_id() {
            continue;
        }
        ordered.push(bound);
        pending.extend(supertraits(bound).iter().rev());
    }
    ordered
}

/// Whether a value that conforms to all of `traits` is always `Send`.
pub fn needs_send<'a>(traits: &[DefId], supertraits: impl Fn(DefId) -> &'a [DefId]) -> bool {
    let send = WellKnown::Send.def_id();
    let mut pending = traits.to_vec();
    let mut seen = HashSet::new();
    while let Some(bound) = pending.pop() {
        if bound == send {
            return true;
        }
        if seen.insert(bound) {
            pending.extend(supertraits(bound));
        }
    }
    false
}

pub(crate) fn erased_bounds(ctx: &SemaContext, traits: &[DefId]) -> Vec<DefId> {
    inherited_traits(traits, |id| {
        ctx.traits.get(&id).map_or(&[], |t| &t.supertraits)
    })
}

/// Only bounds used in conditional implementations need this fact after
/// checking. Some requirements live in the prelude and have no HIR body.
/// `satisfies_builtin_trait` puts the first two on the parts of a value.
pub(crate) fn erased_impl_bounds(ctx: &SemaContext) -> HashSet<DefId> {
    let mut bounds = HashSet::from([WellKnown::Display, WellKnown::Debug].map(WellKnown::def_id));
    for conf in &ctx.conformances {
        for param in &conf.generics {
            bounds.extend(param.bounds.iter().copied());
        }
        for predicate in &conf.where_predicates {
            if let crate::hir::HirWherePredicate::Bound { trait_def, .. } = predicate {
                bounds.insert(*trait_def);
            }
        }
    }
    bounds.retain(|&bound| supports_erased_bound(ctx, bound));
    bounds
}

/// A generic body may call any requirement, including a supertrait's.
/// For example, a pair of `any Equatable` values need not have the same
/// concrete type, so neither can supply the other's `Self` argument.
pub(super) fn supports_erased_bound(ctx: &SemaContext, root: DefId) -> bool {
    erased_bounds(ctx, &[root]).iter().all(|bound| {
        ctx.traits.get(bound).is_some_and(|info| {
            info.methods.iter().all(|id| {
                ctx.funcs
                    .get(id)
                    .is_some_and(|sig| object_safety(sig).is_ok())
            })
        })
    })
}

enum ObjectSafetyError {
    RuntimeOnly,
    Static,
    Generic,
    AssociatedType,
    SelfType,
}

fn object_safety(sig: &FuncSig) -> Result<(), ObjectSafetyError> {
    if sig.def_id == WellKnown::DropMethod.def_id() {
        return Err(ObjectSafetyError::RuntimeOnly);
    }
    if sig.is_static {
        return Err(ObjectSafetyError::Static);
    }
    if !sig.generics.is_empty() {
        return Err(ObjectSafetyError::Generic);
    }
    let mentions =
        |test: fn(&Ty) -> bool| test(&sig.ret_ty) || sig.params.iter().any(|p| test(&p.ty));
    if mentions(Ty::mentions_assoc_proj) {
        return Err(ObjectSafetyError::AssociatedType);
    }
    if mentions(Ty::mentions_self) {
        return Err(ObjectSafetyError::SelfType);
    }
    Ok(())
}

/// A direct method call only needs its own slot in an existential's table.
pub fn check_existential_object_safety(
    sig: &FuncSig,
    trait_name: &str,
    call_span: Span,
    bag: &mut DiagnosticBag,
) -> bool {
    let Err(reason) = object_safety(sig) else {
        return true;
    };
    let method = &sig.callable_key;
    let diagnostic = match reason {
        ObjectSafetyError::RuntimeOnly => crate::hints::runtime_only_drop(call_span),
        ObjectSafetyError::Static => Diagnostic::error(format!(
            "cannot call static trait method `{method}` through erased existential `any {trait_name}`"
        ))
        .with_code(codes::E0277)
        .with_primary_label(call_span, "erased receiver has no concrete type; use a named generic parameter `<T: Trait>`"),
        ObjectSafetyError::Generic => Diagnostic::error(format!(
            "cannot call generic trait method `{method}` through erased existential `any {trait_name}`"
        ))
        .with_code(codes::E0277)
        .with_primary_label(call_span, "generic methods require a concrete receiver or named generic parameter"),
        ObjectSafetyError::AssociatedType => Diagnostic::error(format!(
            "cannot call `{method}` through `any {trait_name}` because erasure hides its associated type"
        ))
        .with_code(codes::E0277)
        .with_primary_label(call_span, "keep the receiver generic (e.g. `<C: Cursor>`) to access associated types"),
        ObjectSafetyError::SelfType => Diagnostic::error(format!(
            "cannot call `{method}` through `any {trait_name}` because its signature uses `Self`"
        ))
        .with_code(codes::E0277)
        .with_primary_label(call_span, "keep this call generic with `<T: Trait>`"),
    };
    bag.emit(diagnostic);
    false
}
