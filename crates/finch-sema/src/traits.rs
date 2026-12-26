//! Trait coherence checking, built-in trait rules (`Cursor`, `Drop`, `Send`),
//! default & static trait method validation, conditional conformance overlap checking,
//! and existential (`any Trait`) object-safety (`guide/src/traits-and-generics.md`, `guide/src/traits-and-generics.md#coherence-one-field-wrappers-and-typealias`).

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::assoc::{WhereEnv, infer_assoc_bindings};
use crate::collect::{FuncSig, ImplInfo, SemaContext};
use crate::hir::{HirConformance, HirGenericParam, HirWherePredicate};
use crate::ids::{CallableKey, ConformanceId, DefId, PackageId, TypeParamId, WellKnown};
use crate::isolation::StoredFields;
use crate::ty::{TupleFieldTy, Ty};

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
                .with_code("E0260")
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
            bag.emit(
                Diagnostic::error(format!(
                    "only a `struct` can implement `{trait_name}`, found `{}`",
                    ctx.display_ty(&imp.target_ty)
                ))
                .with_code("E0280")
                .with_primary_label(
                    imp.span,
                    "an operator takes two values and gives a new one. Give this type a named method instead",
                ),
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
                .with_code("E0261")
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
                            .with_code("E0262")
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
                        .with_code("E0263")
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
                .with_code("E0264")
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
                    .with_code("E0265")
                    .with_primary_label(imp.span, kind_note)
                    .with_secondary_label(prev_imp.span, "previous implementation here"),
                );
                break;
            }
        }
        if overlapped {
            continue;
        }

        // 6. Infer associated-type bindings ONCE per conformance (`guide/src/getting-started.md#running-single-file-scripts-with-finchc`).
        ctx.metrics.assoc_binding_computations += 1;
        let assoc_bindings = infer_assoc_bindings(ctx, imp, trait_def, bag);

        // 7. Validate required & default methods and build `method_impls`.
        let method_impls = validate_conformance_methods(ctx, imp, trait_def, &assoc_bindings, bag);

        ctx.register_conformance(HirConformance {
            module_id: imp.module_id,
            package_id: imp.package_id,
            trait_def,
            target_ty: imp.target_ty.clone(),
            generics: imp.generics.clone(),
            where_predicates: imp.where_predicates.clone(),
            assoc_bindings,
            method_impls,
            is_synthesized: imp.is_synthesized,
            span: imp.span,
            id: ConformanceId::new(0),
        });
    }

    check_iteration_conflicts(ctx, bag);

    // 8. Validate associated-type projections, bounds (e.g. `associatedtype Iter: Cursor`) and supertraits!
    ctx.separate_test_implementations();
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
        // Check supertraits
        for sup in supertraits {
            if !satisfies_trait(ctx, &target_ty, sup, &where_env) {
                bag.emit(
                    Diagnostic::error(format!(
                        "type `{}` must also implement supertrait `{}` to implement `{trait_name}`",
                        ctx.display_ty(&target_ty),
                        ctx.def_name(sup),
                    ))
                    .with_code("E0266")
                    .with_primary_label(
                        span,
                        format!("missing supertrait `{}`", ctx.def_name(sup)),
                    ),
                );
            }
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
                        bag.emit(
                            Diagnostic::error(format!(
                                "associated type `{assoc_name}` = `{}` in `impl {trait_name} for {}` does not satisfy bound `{}`",
                                ctx.display_ty(bound_ty),
                                ctx.display_ty(&target_ty),
                                ctx.def_name(req_trait)
                            ))
                            .with_code("E0267")
                            .with_primary_label(
                                span,
                                format!(
                                    "`{}` does not conform to `{}`",
                                    ctx.display_ty(bound_ty),
                                    ctx.def_name(req_trait)
                                ),
                            ),
                        );
                    }
                }
            }
        }
    }
    for idx in external_conf_count..conf_count {
        let Some(span) = ctx.conformances.get(idx).map(|conf| conf.span) else {
            continue;
        };
        ctx.look_from(span, false);
        if let Some(conf) = ctx.conformances.get(idx) {
            check_method_conditions(ctx, conf, bag);
        }
    }
    ctx.show_tests();
}

/// A caller that knows only the trait checks the conditions that the trait
/// states. A method that needs more would run without them, for example with
/// a value that is not `Send`. So the conditions of each method must follow
/// from those of the trait and of the implementation.
fn check_method_conditions(ctx: &SemaContext, conf: &HirConformance, bag: &mut DiagnosticBag) {
    let Some(info) = ctx.traits.get(&conf.trait_def) else {
        return;
    };
    for requirement in &info.methods {
        let req = &ctx.funcs[requirement];
        let Some(method) = conf.method_impls.get(&req.callable_key) else {
            continue;
        };
        let method = &ctx.funcs[method];
        if method.def_id == req.def_id
            || method.generics.len() != req.generics.len()
            || (method.where_predicates.is_empty()
                && method.generics.iter().all(|p| p.bounds.is_empty()))
        {
            continue;
        }
        // Contradictions are reported where the conditions are written.
        let mut reported = DiagnosticBag::new();
        let outer = WhereEnv::build(
            ctx,
            &conf.generics,
            &conf.where_predicates,
            conf.span,
            &mut reported,
        );
        // What the caller has checked, in the names of the implementation.
        let names = req.generics.iter().zip(&method.generics);
        let subst = names.clone().map(|(r, m)| (r.id, m.ty())).collect();
        // The associated types that the implementation binds are concrete here.
        let own = |ty: &Ty| outer.normalize(ctx, &ty.substitute(&subst, Some(&conf.target_ty)));
        let mut generics = conf.generics.clone();
        generics.extend(names.map(|(r, m)| HirGenericParam {
            bounds: r.bounds.clone(),
            ..m.clone()
        }));
        let mut known = conf.where_predicates.clone();
        known.extend(req.where_predicates.iter().map(|p| match p {
            HirWherePredicate::Equal { lhs, rhs } => HirWherePredicate::Equal {
                lhs: own(lhs),
                rhs: own(rhs),
            },
            HirWherePredicate::Bound { ty, trait_def } => HirWherePredicate::Bound {
                ty: own(ty),
                trait_def: *trait_def,
            },
        }));
        let env = WhereEnv::build(ctx, &generics, &known, method.span, &mut reported);

        let bounds = method.generics.iter().flat_map(|p| {
            let bound = |&trait_def| HirWherePredicate::Bound {
                ty: p.ty(),
                trait_def,
            };
            p.bounds.iter().map(bound)
        });
        for condition in bounds.chain(method.where_predicates.iter().cloned()) {
            let (follows, shown) = match &condition {
                HirWherePredicate::Bound { ty, trait_def } => (
                    satisfies_trait(ctx, ty, *trait_def, &env),
                    format!("{}: {}", ctx.display_ty(ty), ctx.def_name(*trait_def)),
                ),
                HirWherePredicate::Equal { lhs, rhs } => (
                    env.are_equal(ctx, lhs, rhs),
                    format!("{} == {}", ctx.display_ty(lhs), ctx.display_ty(rhs)),
                ),
            };
            if !follows {
                bag.emit(
                    Diagnostic::error(format!(
                        "method `{}` needs `{shown}`, which trait `{}` does not promise",
                        method.callable_key, info.name
                    ))
                    .with_code("E0271")
                    .with_primary_label(
                        method.span,
                        "a caller that knows only the trait cannot check this",
                    )
                    .with_secondary_label(req.span, "the trait declares the method here")
                    .with_help("add the condition to the method in the trait, or remove it here"),
                );
            }
        }
    }
}

/// Checks whether two `impl` target types can match a common concrete instantiation
/// (conservative structural unification for disjoint conditional conformances, `guide/src/traits-and-generics.md#coherence-one-field-wrappers-and-typealias`).
fn check_iteration_conflicts(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    for imp in ctx.impls.values() {
        let implements = |wk: WellKnown| {
            ctx.conformances_for_trait(wk.def_id()).iter().any(|&id| {
                ctx.conformance(id)
                    .is_some_and(|c| conformances_overlap(&c.target_ty, &imp.target_ty))
            })
        };
        let cursor = implements(WellKnown::Cursor);
        let sequence = cursor || implements(WellKnown::Sequence);
        for def in &imp.methods {
            let Some(sig) = ctx.funcs.get(def) else {
                continue;
            };
            if sig.is_static {
                continue;
            }
            let conflict = match sig.name.as_str() {
                "iter" if cursor && sig.params.is_empty() => {
                    Some("a cursor's `iter()` returns the same cursor")
                }
                "cursor"
                    if sequence
                        && sig.params.len() == 1
                        && sig.params[0].ext_label.as_deref() == Some("in") =>
                {
                    Some("a sequence's `cursor(in:)` already forwards to `iter()`")
                }
                "withCursor"
                    if (sequence || implements(WellKnown::Iterable))
                        && sig.params.len() == 1
                        && sig.params[0].ext_label.is_none() =>
                {
                    Some("the standard `withCursor` method owns and drains the traversal")
                }
                _ => None,
            };
            if let Some(reason) = conflict {
                bag.emit(Diagnostic::error(format!("conflicting iteration method `{}`", sig.callable_key))
                    .with_code("E0279")
                    .with_primary_label(sig.span, reason)
                    .with_help("remove the redundant method or use a separate collection type to open a new position"));
            }
        }
    }
}

fn conformances_overlap(a: &Ty, b: &Ty) -> bool {
    match (a, b) {
        (Ty::Param { .. }, _) | (_, Ty::Param { .. }) => true,
        _ if a.same_labels_and_transfers(b) => a
            .all_parts(b, &mut conformances_overlap)
            .unwrap_or_else(|| a == b),
        _ => false,
    }
}

/// The associated types that the target of `imp` binds for each supertrait of `trait_def`.
/// A missing implementation is reported by the supertrait check.
fn inherited_bindings(
    ctx: &SemaContext,
    imp: &ImplInfo,
    trait_def: DefId,
) -> Vec<(DefId, BTreeMap<String, Ty>)> {
    let mut supers = HashSet::new();
    crate::assoc::add_supertraits(ctx, &mut supers, trait_def);
    supers.remove(&trait_def);
    let mut out: Vec<_> = ctx
        .impls
        .values()
        .filter(|other| other.target_ty == imp.target_ty)
        .filter_map(|other| {
            let sup = other.trait_def.filter(|sup| supers.contains(sup))?;
            // The implementation of the supertrait reports its own errors.
            let bindings = infer_assoc_bindings(ctx, other, sup, &mut DiagnosticBag::new());
            Some((sup, bindings))
        })
        .collect();
    out.sort_by_key(|(sup, _)| *sup);
    out
}

fn validate_conformance_methods(
    ctx: &SemaContext,
    imp: &ImplInfo,
    trait_def: DefId,
    assoc_bindings: &BTreeMap<String, Ty>,
    bag: &mut DiagnosticBag,
) -> BTreeMap<CallableKey, DefId> {
    let mut selected = BTreeMap::new();
    let Some(tinfo) = ctx.traits.get(&trait_def) else {
        return selected;
    };

    let mut impl_by_key: HashMap<CallableKey, DefId> = HashMap::new();
    for &mid in &imp.methods {
        let sig = &ctx.funcs[&mid];
        if impl_by_key.insert(sig.callable_key.clone(), mid).is_some() {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate method `{}` in `impl {} for {}`",
                    sig.callable_key,
                    tinfo.name,
                    ctx.display_ty(&imp.target_ty)
                ))
                .with_code("E0268")
                .with_primary_label(sig.span, "duplicate method implementation"),
            );
        }
    }

    let req_keys: HashMap<CallableKey, DefId> = tinfo
        .methods
        .iter()
        .map(|&m| (ctx.funcs[&m].callable_key.clone(), m))
        .collect();

    // A requirement can name an associated type of a supertrait. Conformances are not
    // stored yet, so take those from the supertrait's own implementation.
    let inherited = inherited_bindings(ctx, imp, trait_def);
    let resolve = |ty: &Ty| {
        let own = substitute_assoc(ty, trait_def, &imp.target_ty, assoc_bindings);
        inherited.iter().fold(own, |ty, (sup, bindings)| {
            substitute_assoc(&ty, *sup, &imp.target_ty, bindings)
        })
    };

    // Check every requirement of the trait.
    for &req_id in &tinfo.methods {
        let req = &ctx.funcs[&req_id];
        if let Some(&impl_mid) = impl_by_key.get(&req.callable_key) {
            let impl_sig = &ctx.funcs[&impl_mid];
            // 1. Check static vs instance dispatch (`guide/src/traits-and-generics.md#static-trait-methods`).
            if req.is_static != impl_sig.is_static {
                let msg = if req.is_static {
                    format!(
                        "trait requirement `{}` is `static`, but implementation omits `static`",
                        req.callable_key
                    )
                } else {
                    format!(
                        "trait requirement `{}` is an instance method, but implementation is marked `static`",
                        req.callable_key
                    )
                };
                bag.emit(
                    Diagnostic::error(msg)
                        .with_code("E0269")
                        .with_primary_label(impl_sig.span, "mismatched `static` modifier")
                        .with_secondary_label(req.span, "trait requirement declared here"),
                );
            }

            // 2. Check generic parameter count. `check_method_conditions` compares the bounds.
            if req.generics.len() != impl_sig.generics.len() {
                bag.emit(
                    Diagnostic::error(format!(
                        "method `{}` has {} generic parameter(s), but trait `{}` requires {}",
                        impl_sig.callable_key,
                        impl_sig.generics.len(),
                        tinfo.name,
                        req.generics.len()
                    ))
                    .with_code("E0270")
                    .with_primary_label(impl_sig.span, "generic parameter count mismatch"),
                );
            } else {
                let mut subst = HashMap::new();
                for (rp, ip) in req.generics.iter().zip(impl_sig.generics.iter()) {
                    subst.insert(rp.id, ip.ty());
                }

                // 3. Compare parameter types & return type after substituting `Self` and assoc bindings.
                for (rp, ip) in req.params.iter().zip(impl_sig.params.iter()) {
                    let expected = resolve(&rp.ty.substitute(&subst, Some(&imp.target_ty)));
                    if !expected.is_error() && !ip.ty.is_error() && expected != ip.ty {
                        bag.emit(
                            Diagnostic::error(format!(
                                "parameter `{}` of `{}` has type `{}`, expected `{}` to match trait `{}`",
                                ip.int_name,
                                impl_sig.callable_key,
                                ctx.display_ty(&ip.ty),
                                ctx.display_ty(&expected),
                                tinfo.name
                            ))
                            .with_code("E0272")
                            .with_primary_label(ip.span, format!("expected `{}`", ctx.display_ty(&expected))),
                        );
                    }
                }
                let expected_ret = resolve(&req.ret_ty.substitute(&subst, Some(&imp.target_ty)));
                if !expected_ret.is_error()
                    && !impl_sig.ret_ty.is_error()
                    && expected_ret != impl_sig.ret_ty
                {
                    bag.emit(
                        Diagnostic::error(format!(
                            "return type of `{}` is `{}`, expected `{}` to match trait `{}`",
                            impl_sig.callable_key,
                            ctx.display_ty(&impl_sig.ret_ty),
                            ctx.display_ty(&expected_ret),
                            tinfo.name
                        ))
                        .with_code("E0273")
                        .with_primary_label(
                            impl_sig.span,
                            format!("expected return type `{}`", ctx.display_ty(&expected_ret)),
                        ),
                    );
                }
            }

            selected.insert(req.callable_key.clone(), impl_mid);
        } else if req.has_body {
            // Trait provides a default method body!
            selected.insert(req.callable_key.clone(), req_id);
        } else {
            // Missing required method (`impl Debug for AccessToken {}` rejected here!).
            bag.emit(
                Diagnostic::error(format!(
                    "missing required method `{}` in `impl {} for {}`",
                    req.callable_key,
                    tinfo.name,
                    ctx.display_ty(&imp.target_ty)
                ))
                .with_code("E0274")
                .with_primary_label(
                    imp.span,
                    format!("missing implementation of `{}`", req.callable_key),
                )
                .with_help("implement the missing method, or request compiler synthesis on the type declaration"),
            );
        }
    }

    // Warn/reject methods in `impl Trait for Type` that are not part of `Trait`.
    for &mid in &imp.methods {
        let sig = &ctx.funcs[&mid];
        if !req_keys.contains_key(&sig.callable_key) {
            bag.emit(
                Diagnostic::error(format!(
                    "method `{}` is not a member of trait `{}`",
                    sig.callable_key, tinfo.name
                ))
                .with_code("E0275")
                .with_primary_label(sig.span, "not declared in trait"),
            );
        }
    }

    selected
}

fn substitute_assoc(
    ty: &Ty,
    trait_def: DefId,
    target_ty: &Ty,
    bindings: &BTreeMap<String, Ty>,
) -> Ty {
    match ty {
        Ty::AssocProj {
            base,
            trait_def: pt,
            assoc_name,
        } if *pt == trait_def && (base.as_ref() == &Ty::SelfTy || base.as_ref() == target_ty) => {
            bindings
                .get(assoc_name)
                .cloned()
                .unwrap_or_else(|| ty.clone())
        }
        Ty::AssocProj { .. } => ty.clone(),
        _ => ty.map_children(|child| substitute_assoc(child, trait_def, target_ty, bindings)),
    }
}

/// Looks up the inferred associated-type binding `base.assoc_name` for `trait_def`
/// from the stored conformances and built-in iterables (`Array`, `String`, `Range`, `Dict`, `Set`).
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

pub(crate) fn iter_projection(base: Ty) -> Ty {
    Ty::AssocProj {
        base: Box::new(base),
        trait_def: WellKnown::Iterable.def_id(),
        assoc_name: "Iter".to_string(),
    }
}

pub(crate) fn is_iter_projection(ty: &Ty) -> bool {
    matches!(ty, Ty::AssocProj { trait_def, assoc_name, .. }
        if (*trait_def == WellKnown::Iterable.def_id() || *trait_def == WellKnown::Sequence.def_id())
            && assoc_name == "Iter")
}

/// Returns the item type yielded by a built-in iterable (`Array<T>`, `String`, `Range<UInt8>`, `Dict`, `Set`, views).
pub fn builtin_iterable_item(ty: &Ty) -> Option<Ty> {
    match ty {
        Ty::Array(elem) => Some((**elem).clone()),
        Ty::Set(elem) => Some((**elem).clone()),
        Ty::String => Some(Ty::String),
        Ty::Dict(k, v) => Some(Ty::Tuple(vec![
            TupleFieldTy {
                label: None,
                ty: (**k).clone(),
            },
            TupleFieldTy {
                label: None,
                ty: (**v).clone(),
            },
        ])),
        _ if ty.is_range() => ty.walked_range_element().cloned(),
        Ty::Opaque { def, args } => {
            if *def == WellKnown::Utf8View.def_id() {
                Some(Ty::u8())
            } else if *def == WellKnown::Utf16View.def_id() {
                Some(Ty::Int(crate::ty::IntKind::UInt16))
            } else if *def == WellKnown::Utf32View.def_id() {
                Some(Ty::Int(crate::ty::IntKind::UInt32))
            } else if *def == WellKnown::ScalarView.def_id() {
                Some(Ty::well_known_opaque(WellKnown::UnicodeScalar, vec![]))
            } else if *def == WellKnown::Stream.def_id() {
                args.first().cloned()
            } else {
                None
            }
        }
        _ => None,
    }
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

/// Matching the nominal type alone is insufficient: a conditional impl
/// provides methods only when the receiver satisfies its bounds.
fn applicable_substitution(
    ctx: &SemaContext,
    conf: &HirConformance,
    receiver: &Ty,
    env: &WhereEnv,
) -> Option<HashMap<TypeParamId, Ty>> {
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
        let valid = match predicate {
            crate::hir::HirWherePredicate::Equal { lhs, rhs } => equal(&apply(lhs), &apply(rhs)),
            crate::hir::HirWherePredicate::Bound { ty, trait_def } => {
                satisfies(&apply(ty), *trait_def)
            }
        };
        if !valid {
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

/// Checks derived `Send` conformance for any semantic type (`guide/src/isolation-and-sending.md#value-sharing-with-send`).
pub fn is_ty_send(ctx: &SemaContext, ty: &Ty, where_env: &WhereEnv) -> bool {
    let norm = where_env.normalize(ctx, ty);
    match &norm {
        Ty::Error | Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
        // A plain function type admits mutable captures. `& Send` was checked
        // where the closure was converted to it.
        Ty::Fn { is_send, .. } => *is_send,
        Ty::Array(inner) | Ty::Set(inner) | Ty::Optional(inner) => {
            is_ty_send(ctx, inner, where_env)
        }
        Ty::Dict(k, v) => is_ty_send(ctx, k, where_env) && is_ty_send(ctx, v, where_env),
        Ty::Result { ok, err } => is_ty_send(ctx, ok, where_env) && is_ty_send(ctx, err, where_env),
        Ty::Tuple(fields) => fields.iter().all(|f| is_ty_send(ctx, &f.ty, where_env)),
        Ty::Existential { is_send, .. } => *is_send,
        Ty::Param { .. } | Ty::AssocProj { .. } => {
            where_env.has_bound(ctx, &norm, WellKnown::Send.def_id())
        }
        Ty::Struct { def, args }
        | Ty::Class { def, args }
        | Ty::Enum { def, args }
        | Ty::Opaque { def, args } => {
            if let Some(facts) = ctx.type_facts.get(def) {
                if !facts.is_send {
                    return false;
                }
                facts
                    .send_conditional_params
                    .iter()
                    .all(|&idx| args.get(idx).is_none_or(|a| is_ty_send(ctx, a, where_env)))
            } else {
                // Before isolation pass computes user type_facts, derive on demand conservatively.
                is_ty_send_visiting(ctx, &norm, where_env, &mut StoredFields::default())
            }
        }
        Ty::SelfTy | Ty::Infer(_) => false,
    }
}

fn is_ty_send_visiting(
    ctx: &SemaContext,
    ty: &Ty,
    where_env: &WhereEnv,
    visiting: &mut StoredFields,
) -> bool {
    match ty {
        Ty::Struct { def, args }
        | Ty::Class { def, args }
        | Ty::Enum { def, args }
        | Ty::Opaque { def, args } => {
            let check = |field: &Ty, path: &mut StoredFields| {
                is_ty_send_visiting(ctx, field, where_env, path)
            };
            if let Some(c) = ctx.classes.get(def) {
                crate::isolation::class_sharing(ctx, c).allows(|| visiting.all(ctx, ty, check))
            } else if let Some(o) = ctx.opaques.get(def) {
                o.facts.is_send
                    && o.facts
                        .send_conditional_params
                        .iter()
                        .all(|&idx| args.get(idx).is_none_or(|arg| check(arg, visiting)))
            } else {
                visiting.all(ctx, ty, check)
            }
        }
        Ty::Array(i) | Ty::Set(i) | Ty::Optional(i) => {
            is_ty_send_visiting(ctx, i, where_env, visiting)
        }
        Ty::Dict(k, v) => {
            is_ty_send_visiting(ctx, k, where_env, visiting)
                && is_ty_send_visiting(ctx, v, where_env, visiting)
        }
        Ty::Result { ok, err } => {
            is_ty_send_visiting(ctx, ok, where_env, visiting)
                && is_ty_send_visiting(ctx, err, where_env, visiting)
        }
        Ty::Tuple(fields) => fields
            .iter()
            .all(|f| is_ty_send_visiting(ctx, &f.ty, where_env, visiting)),
        _ => is_ty_send(ctx, ty, where_env),
    }
}

/// Primitive and container conformances. Resolve component bounds in the
/// same environment as the outer type, including handwritten implementations.
pub fn satisfies_builtin_trait(
    ty: &Ty,
    wk: WellKnown,
    satisfies: impl Fn(&Ty, DefId) -> bool,
) -> bool {
    match wk {
        WellKnown::Display => match ty {
            // An error parameter can be `Never`, as in `TimeoutError<Never>`.
            Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
            Ty::Enum { args, .. } if ty.is_prelude_error() => args
                .iter()
                .all(|arg| satisfies(arg, WellKnown::Display.def_id())),
            _ => ty.is_unicode_scalar(),
        },
        WellKnown::Debug => match ty {
            _ if ty.is_unicode_scalar() || ty.is_range() => true,
            Ty::Enum { args, .. } if ty.is_prelude_enum() => args
                .iter()
                .all(|arg| satisfies(arg, WellKnown::Debug.def_id())),
            Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
            Ty::Optional(inner) | Ty::Array(inner) | Ty::Set(inner) => {
                satisfies(inner, WellKnown::Debug.def_id())
            }
            Ty::Dict(k, v) => {
                satisfies(k, WellKnown::Debug.def_id()) && satisfies(v, WellKnown::Debug.def_id())
            }
            Ty::Result { ok, err } => {
                satisfies(ok, WellKnown::Debug.def_id())
                    && satisfies(err, WellKnown::Debug.def_id())
            }
            _ => false,
        },
        WellKnown::Equatable => match ty {
            Ty::Void | Ty::Never | Ty::String => true,
            _ if ty.has_scalar_equality() => true,
            Ty::Optional(inner) | Ty::Array(inner) | Ty::Set(inner) => {
                satisfies(inner, WellKnown::Equatable.def_id())
            }
            Ty::Dict(k, v) => {
                satisfies(k, WellKnown::Equatable.def_id())
                    && satisfies(v, WellKnown::Equatable.def_id())
            }
            Ty::Result { ok, err } => {
                satisfies(ok, WellKnown::Equatable.def_id())
                    && satisfies(err, WellKnown::Equatable.def_id())
            }
            // Prelude cases have only primitive fields, other prelude errors
            // or a payload supplied by a type argument.
            Ty::Enum { args, .. } if ty.is_prelude_enum() => args
                .iter()
                .all(|arg| satisfies(arg, WellKnown::Equatable.def_id())),
            Ty::Tuple(fields) => fields
                .iter()
                .all(|f| satisfies(&f.ty, WellKnown::Equatable.def_id())),
            _ => false,
        },
        WellKnown::Hashable => match ty {
            Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::String => true,
            Ty::Optional(inner) | Ty::Array(inner) | Ty::Set(inner) => {
                satisfies(inner, WellKnown::Hashable.def_id())
            }
            Ty::Tuple(fields) => fields
                .iter()
                .all(|f| satisfies(&f.ty, WellKnown::Hashable.def_id())),
            _ => false,
        },
        WellKnown::Comparable => match ty {
            Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
            Ty::Optional(inner) | Ty::Array(inner) => {
                satisfies(inner, WellKnown::Comparable.def_id())
            }
            Ty::Tuple(fields) => fields
                .iter()
                .all(|f| satisfies(&f.ty, WellKnown::Comparable.def_id())),
            _ => false,
        },
        WellKnown::Additive
        | WellKnown::Signed
        | WellKnown::Multiplicative
        | WellKnown::Divisible => crate::operators::builtin(wk, ty),
        WellKnown::Encode | WellKnown::Decode => match ty {
            Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
            Ty::Optional(inner) | Ty::Array(inner) => satisfies(inner, wk.def_id()),
            Ty::Dict(k, v) => *k.as_ref() == Ty::String && satisfies(v, wk.def_id()),
            _ => false,
        },
        WellKnown::DefaultTrait => matches!(
            ty,
            Ty::Int(_)
                | Ty::Float64
                | Ty::Bool
                | Ty::String
                | Ty::Array(_)
                | Ty::Dict(_, _)
                | Ty::Set(_)
                | Ty::Optional(_)
        ),
        WellKnown::Cursor => is_iter_projection(ty),
        WellKnown::Sequence => {
            (builtin_iterable_item(ty).is_some()
                && ty.nominal_def() != Some(WellKnown::Stream.def_id()))
                || satisfies(ty, WellKnown::Cursor.def_id())
        }
        WellKnown::Iterable => {
            builtin_iterable_item(ty).is_some() || satisfies(ty, WellKnown::Sequence.def_id())
        }
        _ => false,
    }
}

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

pub(crate) fn erased_bounds(ctx: &SemaContext, traits: &[DefId]) -> Vec<DefId> {
    inherited_traits(traits, |id| {
        ctx.traits.get(&id).map_or(&[], |t| &t.supertraits)
    })
}

/// Only bounds used in conditional implementations need this fact after
/// checking. Some requirements live in the prelude and have no HIR body.
pub(crate) fn erased_impl_bounds(ctx: &SemaContext) -> HashSet<DefId> {
    let mut bounds = HashSet::new();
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
fn supports_erased_bound(ctx: &SemaContext, root: DefId) -> bool {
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
        ObjectSafetyError::RuntimeOnly => {
            Diagnostic::error("`Drop.drop()` can only be invoked by the runtime on final release")
                .with_code("E0276")
                .with_primary_label(call_span, "direct calls to `drop()` are forbidden")
        }
        ObjectSafetyError::Static => Diagnostic::error(format!(
            "cannot call static trait method `{method}` through erased existential `any {trait_name}`"
        ))
        .with_code("E0277")
        .with_primary_label(call_span, "erased receiver has no concrete type; use a named generic parameter `<T: Trait>`"),
        ObjectSafetyError::Generic => Diagnostic::error(format!(
            "cannot call generic trait method `{method}` through erased existential `any {trait_name}`"
        ))
        .with_code("E0277")
        .with_primary_label(call_span, "generic methods require a concrete receiver or named generic parameter"),
        ObjectSafetyError::AssociatedType => Diagnostic::error(format!(
            "cannot call `{method}` through `any {trait_name}` because erasure hides its associated type"
        ))
        .with_code("E0277")
        .with_primary_label(call_span, "keep the receiver generic (e.g. `<C: Cursor>`) to access associated types"),
        ObjectSafetyError::SelfType => Diagnostic::error(format!(
            "cannot call `{method}` through `any {trait_name}` because its signature uses `Self`"
        ))
        .with_code("E0277")
        .with_primary_label(call_span, "keep this call generic with `<T: Trait>`"),
    };
    bag.emit(diagnostic);
    false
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
