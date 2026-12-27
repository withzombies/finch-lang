//! Collects types, traits and aliases with their members.

use std::collections::HashSet;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};
use finch_syntax::ast::{self, EnumDecl, TraitDecl, TypeAliasDecl, TypeDecl, TypeDeclKind};

use super::functions::collect_func_sig;
use super::type_resolve::{
    TypeScope, refuse_builtin_name, resolve_generic_params, resolve_trait_path, resolve_type_expr,
    resolve_where_clause,
};
use super::{
    ComputedPropInfo, DefKind, EnumCaseInfo, EnumInfo, FieldInfo, FunctionBodies, RecordInfo,
    SemaContext, TraitInfo, TypeAliasInfo, record_ty, to_vis,
};
use crate::hir::{FuncKind, HirGenericParam, PayloadDefault, Vis};
use crate::ids::{ModuleId, PackageId, WellKnown};
use crate::ty::Ty;

#[allow(clippy::too_many_arguments)]
pub(super) fn register_type_stub(
    ctx: &mut SemaContext,
    home: (ModuleId, PackageId),
    ident: &ast::Ident,
    vis: Vis,
    kind: DefKind,
    params: &[ast::GenericParam],
    span: Span,
    bag: &mut DiagnosticBag,
) {
    refuse_builtin_name(ident, bag);
    let (mid, _) = home;
    if let Some(&prev_id) = ctx.modules.get(&mid).and_then(|m| m.types.get(&ident.name)) {
        let prev_span = ctx.defs[&prev_id].span;
        bag.emit(
            Diagnostic::error(format!(
                "duplicate type or trait declaration `{}`",
                ident.name
            ))
            .with_code(codes::E0210)
            .with_primary_label(ident.span, "redeclared here")
            .with_secondary_label(prev_span, "first declared here"),
        );
        return;
    }
    // The module itself, also when its own files are being tested.
    let scope = ctx.modules.get(&mid);
    let id = WellKnown::DECLARED_IN_FINCH
        .iter()
        .filter(|(_, name, _)| *name == ident.name)
        .find(|(owner, ..)| scope.is_some_and(|m| m.is_toolchain_source_of(*owner)))
        .map(|(.., known)| known.def_id())
        .filter(|known| !ctx.defs.contains_key(known))
        .unwrap_or_else(|| ctx.def_gen.next_id());
    let params = params.iter().map(|p| p.name.name.clone()).collect();
    ctx.type_params.insert(id, params);
    ctx.register_def(id, home, &ident.name, vis, kind, span);
    ctx.set_name_span(id, ident.span);
    if let Some(m) = ctx.modules.get_mut(&mid) {
        m.types.insert(ident.name.clone(), id);
    }
}

pub(super) fn check_supertrait_cycles(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    let mut roots: Vec<_> = ctx.traits.keys().copied().collect();
    roots.sort_unstable();
    let graph = crate::graph::Dependencies::build(roots, |id| {
        ctx.traits
            .get(&id)
            .into_iter()
            .flat_map(|info| info.supertraits.iter().copied())
    });
    for cycle in graph.cycles {
        if let Some(info) = cycle.first().and_then(|id| ctx.traits.get(id)) {
            let mut diagnostic =
                Diagnostic::error(format!("cycle in supertraits of `{}`", info.name))
                    .with_code(codes::E0376)
                    .with_primary_label(info.span, "this trait requires itself");
            for id in cycle.iter().skip(1) {
                if let Some(other) = ctx.traits.get(id) {
                    diagnostic =
                        diagnostic.with_secondary_label(other.span, "also part of this cycle");
                }
            }
            bag.emit(diagnostic);
        }
    }
}

/// A trait repeats a method that one of its supertraits declares. A type would have both,
/// and nobody could call the lower one: with its trait as a bound, the call can mean either.
pub(super) fn check_repeated_methods(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    let mut traits: Vec<_> = ctx.traits.values().collect();
    traits.sort_unstable_by_key(|info| info.def_id);
    // The package of an imported trait has checked it. Its source is not here to point at.
    for info in traits.into_iter().filter(|info| !info.span.is_dummy()) {
        let bounds = crate::traits::erased_bounds(ctx, &[info.def_id]);
        let supertraits: Vec<_> = bounds
            .iter()
            .filter(|bound| **bound != info.def_id)
            .filter_map(|bound| ctx.traits.get(bound))
            .collect();
        for method in info.methods.iter().filter_map(|id| ctx.funcs.get(id)) {
            let key = &method.callable_key;
            let mut first = None;
            let mut places = Vec::new();
            for upper in &supertraits {
                let same = upper.methods.iter().filter_map(|id| ctx.funcs.get(id));
                for repeated in same.filter(|other| other.callable_key == *key) {
                    first.get_or_insert(&upper.name);
                    if !repeated.span.is_dummy() {
                        places.push((repeated.span, format!("`{}` declares it here", upper.name)));
                    }
                }
            }
            let Some(upper) = first else { continue };
            let name = &info.name;
            let kind = if key.is_property {
                "property"
            } else {
                "method"
            };
            let error = Diagnostic::error(format!(
                "`{key}` of `{name}` is already a {kind} of its supertrait `{upper}`"
            ))
            .with_code(codes::E0281)
            .with_primary_label(
                method.span,
                format!("a `{name}` has this {kind} from `{upper}`"),
            )
            .with_help(format!(
                "remove it here, or give it another name. A default body belongs in `{upper}`"
            ));
            bag.emit(places.into_iter().fold(error, |error, (span, text)| {
                error.with_secondary_label(span, text)
            }));
        }
    }
}

pub(super) fn collect_type_alias(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    ta: &TypeAliasDecl,
    bag: &mut DiagnosticBag,
) {
    ctx.look_from(ta.span, false);
    let Some(&def_id) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.types.get(&ta.name.name))
    else {
        return;
    };
    let generics = resolve_generic_params(ctx, mid, &ta.generics, bag);
    let params = generics.iter().collect();
    let scope = TypeScope {
        module: mid,
        params: &params,
        self_ty: None,
        in_trait: None,
    };
    let target = resolve_type_expr(ctx, scope, &ta.target, bag);
    ctx.type_aliases.insert(
        def_id,
        TypeAliasInfo {
            def_id,
            module_id: mid,
            package_id: pkg_id,
            name: ta.name.name.clone(),
            vis: to_vis(ta.vis),
            generics,
            target,
            span: ta.span,
        },
    );
}

/// Type arguments for a declaration's own generic parameters, e.g. Box<T>.
pub(crate) fn generic_args(generics: &[HirGenericParam]) -> Vec<Ty> {
    generics.iter().map(HirGenericParam::ty).collect()
}

/// Resolve fields and accessors in their owner's generic environment.
pub(super) fn collect_properties<'src>(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    owner: &'src TypeDecl,
    bodies: &mut FunctionBodies<'src>,
    bag: &mut DiagnosticBag,
) {
    let kind = owner.kind.keyword();
    let name = &owner.name.name;
    let Some(&def_id) = ctx.modules.get(&mid).and_then(|m| m.types.get(name)) else {
        return;
    };
    let generics = resolve_generic_params(ctx, mid, &owner.generics, bag);
    let type_params = generics.iter().collect();
    let self_ty = record_ty(owner.kind, def_id, generic_args(&generics));

    let scope = TypeScope {
        module: mid,
        params: &type_params,
        self_ty: Some(&self_ty),
        in_trait: None,
    };
    let where_predicates = resolve_where_clause(ctx, scope, owner.where_clause.as_ref(), bag);
    let mut fields = Vec::with_capacity(owner.fields.len());
    let mut seen_names = HashSet::new();
    for (idx, f) in owner.fields.iter().enumerate() {
        if !seen_names.insert(&f.name.name) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate field `{}` in {kind} `{name}`",
                    f.name.name
                ))
                .with_code(codes::E0218)
                .with_primary_label(f.name.span, "duplicate field"),
            );
        }
        // The parser has said where `weak` may stand (E0105). What it may
        // hold is checked in `validate_weak_fields`.
        let ty = resolve_type_expr(ctx, scope, &f.ty, bag);

        if ty.is_noncopyable() {
            let invalid_storage = match owner.kind {
                TypeDeclKind::Struct => Some("a struct field"),
                _ if f.is_var => Some("a replaceable `var` field"),
                TypeDeclKind::Class | TypeDeclKind::Actor => None,
            };
            if let Some(reason) = invalid_storage {
                bag.emit(crate::noncopyable::storage_error(ctx, &ty, f.span, reason));
            }
        }
        fields.push(FieldInfo {
            index: idx,
            name: f.name.name.clone(),
            vis: to_vis(f.vis),
            is_var: f.is_var,
            is_weak: f.is_weak,
            ty,
            default_expr: f.default.clone(),
            default_const: None,
            span: f.span,
            name_span: f.name.span,
        });
    }

    let mut computed_props = Vec::with_capacity(owner.computed_props.len());
    for cp in &owner.computed_props {
        if !seen_names.insert(&cp.name.name) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate property `{}` in {kind} `{name}`",
                    cp.name.name
                ))
                .with_code(codes::E0218)
                .with_primary_label(cp.name.span, "duplicate property"),
            );
        }
        let ty = resolve_type_expr(ctx, scope, &cp.ty, bag);
        let pdef = ctx.def_gen.next_id();
        ctx.register_def(
            pdef,
            (mid, pkg_id),
            &cp.name.name,
            to_vis(cp.vis),
            DefKind::ComputedProp,
            cp.span,
        );
        ctx.set_name_span(pdef, cp.name.span);
        bodies.record(pdef, Some(&cp.body));
        computed_props.push(ComputedPropInfo {
            def_id: pdef,
            owner_def: def_id,
            name: cp.name.name.clone(),
            vis: to_vis(cp.vis),
            ty,
            span: cp.span,
        });
    }

    ctx.add_record(RecordInfo {
        def_id,
        kind: owner.kind,
        module_id: mid,
        package_id: pkg_id,
        name: name.clone(),
        vis: to_vis(owner.vis),
        generics,
        where_predicates,
        fields,
        computed_props,
        synthesized_trait_paths: owner.synthesized_traits.clone(),
        memberwise: None,
        has_explicit_init: false,
        span: owner.span,
    });
}

pub(super) fn collect_enum(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    e: &EnumDecl,
    bag: &mut DiagnosticBag,
) {
    let Some(&def_id) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.types.get(&e.name.name))
    else {
        return;
    };
    let generics = resolve_generic_params(ctx, mid, &e.generics, bag);
    let params = generics.iter().collect();
    let self_ty = Ty::Enum {
        def: def_id,
        args: generic_args(&generics),
    };

    let scope = TypeScope {
        module: mid,
        params: &params,
        self_ty: Some(&self_ty),
        in_trait: None,
    };
    let where_predicates = resolve_where_clause(ctx, scope, e.where_clause.as_ref(), bag);
    let mut cases = Vec::with_capacity(e.cases.len());
    let mut seen = HashSet::new();
    for (idx, c) in e.cases.iter().enumerate() {
        if !seen.insert(c.name.name.clone()) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate case `{}` in enum `{}`",
                    c.name.name, e.name.name
                ))
                .with_code(codes::E0221)
                .with_primary_label(c.name.span, "duplicate case"),
            );
        }
        let payload = c
            .payload
            .iter()
            .map(|p| resolve_type_expr(ctx, scope, &p.ty, bag))
            .collect();
        for ty in &payload {
            if Ty::is_noncopyable(ty) {
                bag.emit(crate::noncopyable::storage_error(
                    ctx,
                    ty,
                    c.span,
                    "an enum payload",
                ));
            }
        }
        let mut keys = HashSet::new();
        let labels = c
            .payload
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let label = p.label.as_ref();
                let key = label.map_or_else(|| format!("_{i}"), |l| l.name.clone());
                if !keys.insert(key.clone()) {
                    bag.emit(
                        Diagnostic::error(format!("duplicate enum payload key `{key}`"))
                            .with_code(codes::E0221)
                            .with_primary_label(
                                label.map_or(c.span, |l| l.span),
                                "each payload needs a distinct key",
                            ),
                    );
                }
                label.map(|l| l.name.clone())
            })
            .collect();
        cases.push(EnumCaseInfo {
            labels,
            data_record: None,
            tag: idx as u32,
            name: c.name.name.clone(),
            payload,
            defaults: c
                .payload
                .iter()
                .map(|p| {
                    p.default
                        .clone()
                        .map(|expr| PayloadDefault { expr, value: None })
                })
                .collect(),
            span: c.span,
            name_span: c.name.span,
        });
    }

    ctx.enums.insert(
        def_id,
        EnumInfo {
            def_id,
            module_id: mid,
            package_id: pkg_id,
            name: e.name.name.clone(),
            vis: to_vis(e.vis),
            generics,
            where_predicates,
            cases,
            synthesized_trait_paths: e.synthesized_traits.clone(),
            span: e.span,
        },
    );
}

pub(super) fn collect_trait_head(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    t: &TraitDecl,
    bag: &mut DiagnosticBag,
) {
    let Some(&def_id) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.types.get(&t.name.name))
    else {
        return;
    };
    let generics = resolve_generic_params(ctx, mid, &t.generics, bag);
    let mut supertraits = Vec::new();
    for sup in &t.supertraits {
        if let Some(sdef) = resolve_trait_path(ctx, mid, &sup.path, bag) {
            supertraits.push(sdef);
        }
    }

    let mut assoc_types = Vec::new();
    let mut seen_assocs = HashSet::new();
    for at in &t.assoc_types {
        if !seen_assocs.insert(at.name.name.clone()) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate associated type `{}` in trait `{}`",
                    at.name.name, t.name.name
                ))
                .with_code(codes::E0222)
                .with_primary_label(at.name.span, "duplicate associated type"),
            );
            continue;
        }
        let mut bounds = Vec::new();
        for b in &at.bounds {
            if let Some(bdef) = resolve_trait_path(ctx, mid, &b.path, bag) {
                bounds.push(bdef);
            }
        }
        let vis = to_vis(t.vis);
        let info = ctx.add_assoc_type((mid, pkg_id), &at.name.name, vis, bounds, at.span);
        ctx.set_name_span(info.def_id, at.name.span);
        assoc_types.push(info);
    }

    ctx.traits.insert(
        def_id,
        TraitInfo {
            generics,
            supertraits,
            assoc_types,
            ..TraitInfo::new(def_id, (mid, pkg_id), &t.name.name, to_vis(t.vis), t.span)
        },
    );
}

pub(super) fn collect_trait_methods<'src>(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    t: &'src TraitDecl,
    bodies: &mut FunctionBodies<'src>,
    bag: &mut DiagnosticBag,
) {
    let Some((def_id, generics)) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.types.get(&t.name.name))
        .and_then(|id| ctx.traits.get(id))
        .map(|info| (info.def_id, info.generics.clone()))
    else {
        return;
    };
    let mut method_ids = Vec::new();
    for m in &t.methods {
        let mdef = collect_func_sig(
            ctx,
            (mid, pkg_id),
            m,
            if m.body.is_some() {
                FuncKind::TraitDefault
            } else {
                FuncKind::TraitRequirement
            },
            to_vis(t.vis),
            Some(def_id),
            Some(Ty::SelfTy),
            Some(def_id),
            None,
            &generics.iter().collect(),
            bag,
        );
        bodies.record(mdef, m.body.as_ref());
        method_ids.push(mdef);
    }

    if let Some(tinfo) = ctx.traits.get_mut(&def_id) {
        tinfo.methods = method_ids;
    }
}

/// Validates that every `weak var` class property holds an optional `class` reference (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).
pub(super) fn validate_weak_fields(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    for cinfo in ctx.classes.values() {
        for f in &cinfo.fields {
            if !f.is_weak {
                continue;
            }
            match &f.ty {
                Ty::Optional(inner)
                    if !cinfo.is_actor()
                        && matches!(inner.as_ref(), Ty::Class { .. })
                        && !ctx.is_actor(inner) => {}
                Ty::Error => {}
                other => {
                    bag.emit(
                        Diagnostic::error(format!(
                            "`weak var {}` must have an optional class type, found `{}`",
                            f.name,
                            ctx.display_ty(other)
                        ))
                        .with_code(codes::E0219)
                        .with_primary_label(
                            f.span,
                            "weak properties are only allowed for optional class references (e.g. `Node?`)",
                        ),
                    );
                }
            }
        }
    }
}
