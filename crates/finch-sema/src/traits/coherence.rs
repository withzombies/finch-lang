//! Accepts or refuses each implementation of a trait, before anything uses it.

use std::collections::{BTreeMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};

use super::search::satisfies_trait;
use super::{explain, methods};
use crate::assoc::{WhereEnv, infer_assoc_bindings};
use crate::collect::{ImplInfo, SemaContext};
use crate::hir::HirConformance;
use crate::ids::{ConformanceId, DefId, PackageId, WellKnown};
use crate::language_forms::FormTrait;
use crate::ty::Ty;

/// Checks all trait conformances (handwritten + compiler-synthesized):
/// - Orphan / package coherence rule (preserving original nominal owner through `typealias`)
/// - Duplicate concrete and overlapping conditional conformance rejection
/// - Special `DefId` trait rules (`Send`, `Cursor`, `Drop`)
/// - Local associated-type inference (once per conformance)
/// - Method signature, label, `static`/instance dispatch, and default method selection
pub fn check_traits_and_coherence(ctx: &mut SemaContext, bag: &mut DiagnosticBag) {
    let external_confs: Vec<HirConformance> = ctx
        .conformances
        .drain(..)
        .filter(|c| ctx.external_module_ids.contains(&c.module_id))
        .collect();
    ctx.conformance_index = Default::default();
    for conf in external_confs {
        ctx.register_conformance(conf);
    }
    let external_conf_count = ctx.conformances.len();
    let mut accepted = Vec::new();
    let impls: Vec<ImplInfo> = ctx.impls.values().cloned().collect();
    for imp in &impls {
        let Some(trait_def) = imp.trait_def else {
            continue;
        };
        if imp.target_ty.is_error() {
            continue;
        }
        let trait_name = ctx.def_name(trait_def);

        // 1. Forbid manual `impl Send for T` (`guide/src/isolation-and-sending.md#value-sharing-with-send`).
        if trait_def == WellKnown::Send.def_id() {
            bag.emit(
                Diagnostic::error(
                    "`Send` is derived by the compiler and cannot be implemented manually",
                )
                .with_code(codes::E0260)
                .with_primary_label(imp.span, "manual `impl Send` is forbidden in safe Finch"),
            );
            continue;
        }

        // An operator works on values. A class could change its receiver, and
        // `a += b` would replace an object that others still hold.
        if crate::operators::TRAITS
            .iter()
            .any(|wk| wk.def_id() == trait_def)
            && !matches!(imp.target_ty, Ty::Struct { .. })
        {
            // One block of `Additive` also stands for `Addable`. One message is enough.
            let is_part = impls.iter().any(|outer| {
                outer.def_id != imp.def_id
                    && outer.trait_def.is_some()
                    && outer.span.file == imp.span.file
                    && outer.span.start <= imp.span.start
                    && imp.span.end <= outer.span.end
            });
            if is_part {
                continue;
            }
            bag.emit(
                Diagnostic::error(format!(
                    "only a `struct` can implement `{trait_name}`, found `{}`",
                    ctx.display_ty(&imp.target_ty)
                ))
                .with_code(codes::E0280)
                .with_primary_label(
                    imp.span,
                    "an operator takes two values and gives a new one. Give this type a named method instead",
                ),
            );
            continue;
        }

        // `x[k] = v` replaces `x`. Whoever else holds an object would not see it.
        if ctx
            .form_trait(trait_def)
            .is_some_and(FormTrait::replaces_the_value)
            && matches!(imp.target_ty, Ty::Class { .. })
        {
            bag.emit(
                Diagnostic::error(format!(
                    "only a value type can implement `{trait_name}`, found the class `{}`",
                    ctx.display_ty(&imp.target_ty)
                ))
                .with_code(codes::E0280)
                .with_primary_label(
                    imp.span,
                    "an assignment such as `x[k] = v` gives `x` a new value and leaves the old one as it was",
                )
                .with_help("make this type a `struct`, or implement only `Lookup` and give the class a method that writes"),
            );
            continue;
        }

        // 2. Special `DefId` rule: standard `Cursor` requires a `class` receiver (`guide/src/stdlib/streams.md#the-pull-model-iterablecursorin`).
        if trait_def == WellKnown::Cursor.def_id()
            && (!matches!(imp.target_ty, Ty::Class { .. }) || ctx.is_actor(&imp.target_ty))
        {
            bag.emit(
                Diagnostic::error(format!(
                    "only a `class` can implement the standard `Cursor` trait, found `{}`",
                    ctx.display_ty(&imp.target_ty)
                ))
                .with_code(codes::E0261)
                .with_primary_label(
                    imp.span,
                    "change this type to a `class` to implement `Cursor`",
                ),
            );
            continue;
        }

        // 3. Special `DefId` rule: standard `Drop` requires a `class` in its defining module (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`).
        if trait_def == WellKnown::Drop.def_id() {
            match imp.target_ty {
                Ty::Class { def, .. } if !ctx.is_actor(&imp.target_ty) => {
                    if ctx.def_module(def) != Some(imp.module_id) {
                        bag.emit(
                            Diagnostic::error(format!(
                                "`Drop` for class `{}` may only be implemented in its defining module",
                                ctx.def_name(def)
                            ))
                            .with_code(codes::E0262)
                            .with_primary_label(imp.span, "must be in the class's defining module"),
                        );
                        continue;
                    }
                }
                _ => {
                    bag.emit(
                        Diagnostic::error(format!(
                            "only a `class` can implement `Drop`, found `{}`",
                            ctx.display_ty(&imp.target_ty)
                        ))
                        .with_code(codes::E0263)
                        .with_primary_label(
                            imp.span,
                            "`Drop` is only allowed on classes; hold a resource class inside a struct instead",
                        ),
                    );
                    continue;
                }
            }
        }

        // 4. Package coherence (orphan) rule (`guide/src/traits-and-generics.md#coherence-one-field-wrappers-and-typealias`, `guide/src/traits-and-generics.md#coherence-one-field-wrappers-and-typealias`):
        // The package defining EITHER the trait OR the nominal target type may write `impl Trait for Type`.
        let trait_pkg = ctx.def_package(trait_def);
        let target_pkg = imp.target_nominal.and_then(|d| ctx.def_package(d));
        // Checking a standard library directory loads it as the root package.
        // Its verified sources still own the prelude's traits and types.
        let implementing_pkg = if ctx
            .modules
            .get(&imp.module_id)
            .is_some_and(|m| !m.trusted_toolchain.is_empty())
        {
            PackageId::STD
        } else {
            imp.package_id
        };
        let owns_package = |pkg| pkg == Some(implementing_pkg) || pkg == Some(imp.package_id);
        let owns_trait = owns_package(trait_pkg);
        let owns_target = owns_package(target_pkg);
        if !owns_trait && !owns_target {
            bag.emit(
                Diagnostic::error(format!(
                    "cannot implement foreign trait `{trait_name}` for foreign type `{}`",
                    ctx.display_ty(&imp.target_ty)
                ))
                .with_code(codes::E0264)
                .with_primary_label(
                    imp.span,
                    "neither the trait nor the underlying nominal type belongs to this package",
                )
                .with_help("wrap the foreign type in a local one-field `struct` instead (a `typealias` preserves the original owner)"),
            );
            continue;
        }

        // 5. Overlap / duplicate conformance detection across files & synthesized + handwritten impls.
        let mut overlapped = false;
        for &prev_id in ctx.conformances_for_trait(trait_def) {
            let Some(prev_imp) = ctx.conformance(prev_id) else {
                continue;
            };
            if conformances_overlap(&prev_imp.target_ty, &imp.target_ty) {
                overlapped = true;
                let kind_note = if prev_imp.is_synthesized || imp.is_synthesized {
                    "conflicts with compiler-synthesized implementation"
                } else {
                    "conflicting or overlapping implementation"
                };
                bag.emit(
                    Diagnostic::error(format!(
                        "conflicting implementations of trait `{trait_name}` for `{}`",
                        ctx.display_ty(&imp.target_ty)
                    ))
                    .with_code(codes::E0265)
                    .with_primary_label(imp.span, kind_note)
                    .with_secondary_label(prev_imp.span, "previous implementation here"),
                );
                break;
            }
        }
        if overlapped {
            continue;
        }

        if let Some(other) = both_subscripts(ctx, imp, trait_def) {
            bag.emit(
                Diagnostic::error(format!(
                    "`{}` cannot implement both `Lookup` and `Indexed`",
                    ctx.display_ty(&imp.target_ty)
                ))
                .with_code(codes::E0282)
                .with_primary_label(imp.span, "`x[...]` would have two meanings")
                .with_secondary_label(other, "the brackets are taken here")
                .with_help("keep one, and give the other a method with a name of its own"),
            );
            continue;
        }

        // 6. Infer associated-type bindings ONCE per conformance (`guide/src/getting-started.md#running-single-file-scripts-with-finchc`).
        ctx.metrics.assoc_binding_computations += 1;
        let assoc_bindings = infer_assoc_bindings(ctx, imp, trait_def, bag);

        // The methods are checked below. Their signatures can name an associated
        // type of any other implementation, so all of those must be known first.
        let id = ctx.register_conformance(HirConformance {
            module_id: imp.module_id,
            package_id: imp.package_id,
            trait_def,
            target_ty: imp.target_ty.clone(),
            generics: imp.generics.clone(),
            where_predicates: imp.where_predicates.clone(),
            assoc_bindings,
            method_impls: BTreeMap::new(),
            is_synthesized: imp.is_synthesized,
            span: imp.span,
            id: ConformanceId::new(0),
        });
        accepted.push((id, imp));
    }

    check_iteration_conflicts(ctx, bag);

    // 8. Validate associated-type projections, bounds (e.g. `associatedtype Iter: Cursor`) and supertraits!
    ctx.separate_test_implementations();
    let known: HashSet<_> = accepted.iter().map(|(_, imp)| imp.def_id).collect();
    let refused: Vec<_> = impls
        .iter()
        .filter(|i| !known.contains(&i.def_id))
        .collect();
    let conf_count = ctx.conformances.len();
    for idx in external_conf_count..conf_count {
        let Some((target_ty, trait_def, generics, where_predicates, assoc_names, span)) =
            ctx.conformances.get(idx).map(|conf| {
                (
                    conf.target_ty.clone(),
                    conf.trait_def,
                    conf.generics.clone(),
                    conf.where_predicates.clone(),
                    conf.assoc_bindings.keys().cloned().collect::<Vec<_>>(),
                    conf.span,
                )
            })
        else {
            continue;
        };
        ctx.look_from(span, false);
        let mut where_env = WhereEnv::build(ctx, &generics, &where_predicates, span, bag);
        let mut normalized_bindings = Vec::with_capacity(assoc_names.len());
        for assoc_name in assoc_names {
            let proj = Ty::AssocProj {
                base: Box::new(target_ty.clone()),
                trait_def,
                assoc_name: assoc_name.clone(),
            };
            let norm_ty = where_env.normalize_checked(ctx, &proj, span, bag);
            normalized_bindings.push((assoc_name, norm_ty));
        }
        if !normalized_bindings.is_empty()
            && let Some(conf_mut) = ctx.conformances.get_mut(idx)
        {
            for (name, norm_ty) in &normalized_bindings {
                conf_mut
                    .assoc_bindings
                    .insert(name.clone(), norm_ty.clone());
            }
        }
        let Some(tinfo) = ctx.traits.get(&trait_def) else {
            continue;
        };
        let trait_name = tinfo.name.clone();
        let supertraits = tinfo.supertraits.clone();
        let assoc_specs: Vec<(String, Vec<DefId>)> = tinfo
            .assoc_types
            .iter()
            .map(|a| (a.name.clone(), a.bounds.clone()))
            .collect();
        let missing =
            explain::missing_supertraits(ctx, &target_ty, &supertraits, &refused, &where_env);
        if !missing.is_empty()
            && let Some(conf) = ctx.conformances.get(idx)
        {
            bag.emit(explain::supertraits_error(ctx, conf, &missing, &where_env));
        }
        // Check associated-type bounds
        for (assoc_name, bounds) in assoc_specs {
            if let Some((_, bound_ty)) = normalized_bindings.iter().find(|(n, _)| *n == assoc_name)
            {
                if bound_ty.contains_error() {
                    continue;
                }
                for req_trait in bounds {
                    if !satisfies_trait(ctx, bound_ty, req_trait, &where_env) {
                        let error = Diagnostic::error(format!(
                            "associated type `{assoc_name}` = `{}` in `impl {trait_name} for {}` does not satisfy bound `{}`",
                            ctx.display_ty(bound_ty),
                            ctx.display_ty(&target_ty),
                            ctx.def_name(req_trait)
                        ))
                        .with_code(codes::E0267);
                        bag.emit(ctx.explain_missing(error, span, bound_ty, req_trait, &where_env));
                    }
                }
            }
        }
    }

    // 9. Validate required & default methods and build `method_impls`.
    for (id, imp) in accepted {
        ctx.look_from(imp.span, false);
        let Some(conf) = ctx.conformance(id) else {
            continue;
        };
        let methods = methods::check_methods(ctx, imp, conf, bag);
        if let Some(conf) = ctx.conformances.get_mut(id.raw() as usize) {
            conf.method_impls = methods;
        }
    }
    ctx.show_tests();
}

/// A type that walks itself already has the standard method of each of these
/// shapes, so its own method of the same name and labels is refused.
fn check_iteration_conflicts(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    // The requirement, the traits that supply it and why a second one is refused.
    const STANDARD: [(WellKnown, &[WellKnown], &str); 3] = [
        (
            WellKnown::SequenceIterMethod,
            &[WellKnown::Cursor],
            "a cursor's `iter()` returns the same cursor",
        ),
        (
            WellKnown::IterableCursorMethod,
            &[WellKnown::Cursor, WellKnown::Sequence],
            "a sequence's `cursor(in:)` already forwards to `iter()`",
        ),
        (
            WellKnown::IterableWithCursorMethod,
            &[WellKnown::Cursor, WellKnown::Sequence, WellKnown::Iterable],
            "the standard `withCursor` method owns and drains the traversal",
        ),
    ];
    for imp in ctx.impls.values() {
        let implements = |wk: &WellKnown| {
            ctx.conformances_for_trait(wk.def_id()).iter().any(|&id| {
                ctx.conformance(id)
                    .is_some_and(|c| conformances_overlap(&c.target_ty, &imp.target_ty))
            })
        };
        for def in &imp.methods {
            let Some(sig) = ctx.funcs.get(def).filter(|sig| !sig.is_static) else {
                continue;
            };
            let conflict = STANDARD.iter().find(|(requirement, suppliers, _)| {
                ctx.funcs
                    .get(&requirement.def_id())
                    .is_some_and(|standard| standard.callable_key == sig.callable_key)
                    && suppliers.iter().any(implements)
            });
            if let Some((_, _, reason)) = conflict {
                bag.emit(Diagnostic::error(format!("conflicting iteration method `{}`", sig.callable_key))
                    .with_code(codes::E0279)
                    .with_primary_label(sig.span, *reason)
                    .with_help("remove the redundant method or use a separate collection type to open a new position"));
            }
        }
    }
}

/// `x[k]` reads by key or by index, never both. The place of the other one.
fn both_subscripts(ctx: &SemaContext, imp: &ImplInfo, trait_def: DefId) -> Option<Span> {
    let other = match ctx.form_trait(trait_def)? {
        FormTrait::Lookup => FormTrait::Indexed,
        FormTrait::Indexed => FormTrait::Lookup,
        _ => return None,
    };
    let others = ctx.form_traits.iter().filter(|(_, of)| *of == other);
    others
        .flat_map(|&(def, _)| ctx.conformances_for_trait(def))
        .filter_map(|&id| ctx.conformance(id))
        .find(|found| conformances_overlap(&found.target_ty, &imp.target_ty))
        .map(|found| found.span)
}

/// Checks whether two `impl` target types can match a common concrete instantiation
/// (conservative structural unification for disjoint conditional conformances, `guide/src/traits-and-generics.md#coherence-one-field-wrappers-and-typealias`).
pub(super) fn conformances_overlap(a: &Ty, b: &Ty) -> bool {
    match (a, b) {
        (Ty::Param { .. }, _) | (_, Ty::Param { .. }) => true,
        _ if a.same_labels_and_transfers(b) => a
            .all_parts(b, &mut conformances_overlap)
            .unwrap_or_else(|| a == b),
        _ => false,
    }
}
