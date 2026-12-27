//! Collects `impl` blocks and the constants inside them.

use std::collections::BTreeMap;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};
use finch_syntax::ast::{ImplDecl, ImplItem, ModuleLetDecl};

use super::functions::{collect_func_sig, collect_init_sig, record_binding};
use super::type_resolve::{
    TypeScope, resolve_generic_params, resolve_trait_path, resolve_type_expr, resolve_where_clause,
};
use super::{
    ConstantOwner, DefKind, FunctionBodies, ImplInfo, SemaContext, blocks, properties, to_vis,
};
use crate::hir::{FuncKind, Vis};
use crate::ids::{DefId, ModuleId, PackageId, WellKnown};
use crate::ty::Ty;

/// `impl<T: B> A for T` and `impl<T: A> B for T` need each other, so no type
/// can have either. A search for an implementation would not end.
pub(super) fn check_blanket_cycles(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    let mut needs: BTreeMap<DefId, (Vec<DefId>, Span)> = BTreeMap::new();
    for info in ctx.impls.values() {
        let (Some(trait_def), Ty::Param { id, .. }) = (info.trait_def, &info.target_ty) else {
            continue;
        };
        // A `where` clause can only ask for a trait of an associated type.
        // That is another type and can end the search.
        let own = info.generics.iter().filter(|param| param.id == *id);
        let entry = needs.entry(trait_def).or_insert((vec![], info.span));
        entry
            .0
            .extend(own.flat_map(|param| param.bounds.iter().copied()));
        entry.1 = entry.1.min(info.span);
    }
    let graph = crate::graph::Dependencies::build(needs.keys().copied(), |id| {
        let bounds = needs.get(&id).into_iter().flat_map(|(bounds, _)| bounds);
        bounds.copied().filter(|bound| needs.contains_key(bound))
    });
    for cycle in graph.cycles {
        let names: Vec<_> = cycle.iter().map(|id| ctx.def_name(*id)).collect();
        let Some((_, span)) = cycle.first().and_then(|id| needs.get(id)) else {
            continue;
        };
        let message = match &names[..] {
            [only] => format!("this implementation of `{only}` needs `{only}` itself"),
            names => format!(
                "the implementations of `{}` for every type need each other",
                names.join("` and `")
            ),
        };
        let mut error = Diagnostic::error(message)
            .with_code(codes::E0376)
            .with_primary_label(*span, "so no type can use it")
            .with_help("implement one of the traits for the types that have it");
        for id in &cycle[1..] {
            error = error.with_secondary_label(needs[id].1, "also part of this cycle");
        }
        bag.emit(error);
    }
}

/// A constant of a type. Its written type can name the parameters of the
/// `impl`, and `scope` has them.
pub(super) fn collect_static_let(
    ctx: &mut SemaContext,
    pkg_id: PackageId,
    binding: &ModuleLetDecl,
    owner: ConstantOwner,
    scope: TypeScope<'_>,
    bag: &mut DiagnosticBag,
) {
    let def_id = ctx.def_gen.next_id();
    ctx.register_def(
        def_id,
        (scope.module, pkg_id),
        &binding.name.name,
        to_vis(binding.vis),
        DefKind::ModuleLet,
        binding.span,
    );
    ctx.set_name_span(def_id, binding.name.span);
    record_binding(
        ctx,
        def_id,
        (scope.module, pkg_id),
        binding,
        Some((owner, scope)),
        bag,
    );
    ctx.static_lets
        .entry(owner.nominal)
        .or_default()
        .push(def_id);
}

/// These types are seeded in the prelude for name lookup. Only their canonical
/// standard-library source owns inherent APIs.
pub(super) fn owns_seeded_type(ctx: &SemaContext, module: ModuleId, nominal: DefId) -> bool {
    let owner = match WellKnown::from_def_id(nominal) {
        Some(WellKnown::Socket | WellKnown::Listener | WellKnown::File | WellKnown::Reader) => {
            ModuleId::STD_IO
        }
        Some(WellKnown::JsonError) => ModuleId::STD_JSON,
        Some(WellKnown::TimeoutError) => ModuleId::STD_TASKS,
        // `streams` exposes the name, and the adapters on `Stream` are
        // inherent methods written in stdlib/ranges.
        Some(WellKnown::Stream) => ModuleId::STD_RANGES,
        _ => return false,
    };
    let module = ctx.modules.get(&module);
    module.is_some_and(|m| m.is_toolchain_source_of(owner))
}

/// Registers what an `impl` block is for, before any signature is resolved.
/// A signature can name an associated type of a type whose block comes later.
pub(super) fn collect_impl_head(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    imp: &ImplDecl,
    bag: &mut DiagnosticBag,
) -> DefId {
    let generics = resolve_generic_params(ctx, mid, &imp.generics, bag);
    let params = generics.iter().collect();
    let trait_def = imp
        .trait_ref
        .as_ref()
        .and_then(|tr| resolve_trait_path(ctx, mid, &tr.path, bag));
    let scope = TypeScope {
        module: mid,
        params: &params,
        self_ty: None,
        in_trait: None,
    };
    let target_ty = resolve_type_expr(ctx, scope, &imp.target_ty, bag);
    let def_id = ctx.def_gen.next_id();
    ctx.impls.insert(
        def_id,
        ImplInfo {
            def_id,
            module_id: mid,
            package_id: pkg_id,
            generics,
            trait_def,
            target_nominal: target_ty.nominal_def(),
            target_ty,
            where_predicates: vec![],
            methods: vec![],
            inits: vec![],
            is_synthesized: false,
            span: imp.span,
        },
    );
    def_id
}

/// Resolves the conditions and members of the block that [`collect_impl_head`] registered.
pub(super) fn collect_impl<'src>(
    ctx: &mut SemaContext,
    impl_def: DefId,
    imp: &'src ImplDecl,
    bodies: &mut FunctionBodies<'src>,
    bag: &mut DiagnosticBag,
) {
    let ImplInfo {
        module_id: mid,
        package_id: pkg_id,
        generics,
        trait_def,
        target_ty,
        target_nominal,
        ..
    } = ctx.impls[&impl_def].clone();
    let params = generics.iter().collect();
    let scope = TypeScope {
        module: mid,
        params: &params,
        self_ty: Some(&target_ty),
        in_trait: trait_def,
    };
    let where_predicates = resolve_where_clause(ctx, scope, imp.where_clause.as_ref(), bag);

    // Enforce inherent `impl Type` ownership rule (`guide/src/structs-and-classes.md`, `guide/src/traits-and-generics.md`):
    // ONLY the defining module of the underlying nominal type (resolving through typealias!)
    // may write an inherent `impl Type`.
    if trait_def.is_none()
        && let Some(nom_def) = target_nominal
        && let Some(owner_mod) = ctx.def_module(nom_def)
        && owner_mod != mid
        && !owns_seeded_type(ctx, mid, nom_def)
    {
        bag.emit(
            Diagnostic::error(format!(
                "inherent `impl {}` is only allowed in its defining module `{}`",
                ctx.def_name(nom_def),
                ctx.modules
                    .get(&owner_mod)
                    .map(|m| m.name.as_str())
                    .unwrap_or("<external>")
            ))
            .with_code(codes::E0225)
            .with_primary_label(
                imp.target_ty.span,
                "cannot define inherent `impl` for a type from another module",
            )
            .with_help("define a free function or implement a local trait instead"),
        );
    }
    let built_in = trait_def.is_none() && imp.trait_ref.is_none() && target_nominal.is_none();
    // A constant has its own error below.
    let has_constant = (imp.items.iter()).any(|item| matches!(item, ImplItem::Constant(_)));
    if built_in && !has_constant && !target_ty.is_error() && !ctx.is_trusted_stdlib_module(mid) {
        bag.emit(
            Diagnostic::error(format!(
                "inherent `impl {}` is not allowed, because the type is built in",
                ctx.display_ty(&target_ty)
            ))
            .with_code(codes::E0225)
            .with_primary_label(
                imp.target_ty.span,
                "only the standard library gives this type methods of its own",
            )
            .with_help("define a free function or implement a local trait instead"),
        );
    }

    let mut methods = Vec::new();
    let mut inits = Vec::new();

    for item in &imp.items {
        match item {
            ImplItem::Init(init) => {
                if trait_def.is_some() {
                    bag.emit(
                        Diagnostic::error(
                            "`init` is not allowed inside a trait conformance `impl`",
                        )
                        .with_code(codes::E0226)
                        .with_primary_label(
                            init.span,
                            "move `init` into an inherent `impl Type` block",
                        ),
                    );
                    continue;
                }
                let idef = collect_init_sig(
                    ctx,
                    (mid, pkg_id),
                    init,
                    target_nominal,
                    &target_ty,
                    impl_def,
                    &params,
                    bag,
                );
                bodies.record(idef, Some(&init.body));
                inits.push(idef);
                if let Some(nom) = target_nominal {
                    ctx.check_test_impl(nom, init.span, "an initializer", bag);
                    ctx.explicit_inits.entry(nom).or_default().push(idef);
                    ctx.mark_explicit_init(nom);
                }
            }
            ImplItem::Method(m) => {
                let kind = if trait_def.is_some() {
                    FuncKind::TraitImplMethod
                } else if m.is_static {
                    FuncKind::StaticMethod
                } else {
                    FuncKind::InherentMethod
                };
                let vis = if let Some(td) = trait_def {
                    ctx.defs.get(&td).map(|d| d.vis).unwrap_or(Vis::Private)
                } else {
                    to_vis(m.vis)
                };
                let mdef = collect_func_sig(
                    ctx,
                    (mid, pkg_id),
                    m,
                    kind,
                    vis,
                    target_nominal,
                    Some(target_ty.clone()),
                    trait_def,
                    Some(impl_def),
                    &params,
                    bag,
                );
                bodies.record(mdef, m.body.as_ref());
                methods.push(mdef);
                if trait_def.is_none()
                    && let Some(nom) = target_nominal
                {
                    ctx.inherent_methods.entry(nom).or_default().push(mdef);
                }
            }
            ImplItem::Constant(binding) => {
                // The parser reported one in a trait conformance, and a
                // foreign or unknown type has an error above.
                if trait_def.is_some() || imp.trait_ref.is_some() || target_ty.is_error() {
                    continue;
                }
                let Some(nominal) = target_nominal else {
                    bag.emit(
                        Diagnostic::error(format!(
                            "`static let {}` needs a struct, class, actor or enum of this module",
                            binding.name.name
                        ))
                        .with_code(codes::E0225)
                        .with_primary_label(imp.target_ty.span, "this type has no constants")
                        .with_help("declare the constant with a module-level `let`"),
                    );
                    continue;
                };
                {
                    let owner = ConstantOwner {
                        nominal,
                        impl_id: impl_def,
                    };
                    let scope = TypeScope {
                        module: mid,
                        params: &params,
                        self_ty: Some(&target_ty),
                        in_trait: None,
                    };
                    collect_static_let(ctx, pkg_id, binding, owner, scope, bag);
                }
            }
        }
    }

    if let Some(info) = ctx.impls.get_mut(&impl_def) {
        info.where_predicates = where_predicates;
        info.methods = methods;
        info.inits = inits;
    }
    let parts = blocks::divide(ctx, impl_def, bag);
    properties::read_from_type(ctx, &parts, imp.target_ty.span, bodies);
}
