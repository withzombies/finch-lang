//! Top-level declaration collection for types, traits, functions, `impl`s, and constants.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn register_type_stub(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    ident: &ast::Ident,
    vis: Vis,
    kind: DefKind,
    params: &[ast::GenericParam],
    span: Span,
    declares_time: bool,
    bag: &mut DiagnosticBag,
) {
    refuse_builtin_name(ident, bag);
    if let Some(&prev_id) = ctx.modules.get(&mid).and_then(|m| m.types.get(&ident.name)) {
        let prev_span = ctx.defs[&prev_id].span;
        bag.emit(
            Diagnostic::error(format!(
                "duplicate type or trait declaration `{}`",
                ident.name
            ))
            .with_code("E0210")
            .with_primary_label(ident.span, "redeclared here")
            .with_secondary_label(prev_span, "first declared here"),
        );
        return;
    }
    // Native calls such as `tasks.sleep` name this type in their signatures.
    let duration = WellKnown::Duration.def_id();
    let id = if ident.name == "Duration" && declares_time && !ctx.defs.contains_key(&duration) {
        duration
    } else {
        ctx.def_gen.next_id()
    };
    let params = params.iter().map(|p| p.name.name.clone()).collect();
    ctx.type_params.insert(id, params);
    ctx.register_def(id, mid, pkg_id, &ident.name, vis, kind, span);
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
                    .with_code("E0376")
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
            .with_code("E0281")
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
            .with_code("E0376")
            .with_primary_label(*span, "so no type can use it")
            .with_help("implement one of the traits for the types that have it");
        for id in &cycle[1..] {
            error = error.with_secondary_label(needs[id].1, "also part of this cycle");
        }
        bag.emit(error);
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

pub(super) enum PropertyOwner<'src> {
    Struct(&'src StructDecl),
    Class(&'src ClassDecl),
}

/// Resolve fields and accessors in their owner's generic environment.
pub(super) fn collect_properties<'src>(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    owner: PropertyOwner<'src>,
    bodies: &mut FunctionBodies<'src>,
    bag: &mut DiagnosticBag,
) {
    let (kind, name, params, conditions, stored, computed) = match owner {
        PropertyOwner::Struct(s) => (
            "struct",
            &s.name.name,
            &s.generics,
            &s.where_clause,
            &s.fields,
            &s.computed_props,
        ),
        PropertyOwner::Class(c) => (
            if c.is_actor { "actor" } else { "class" },
            &c.name.name,
            &c.generics,
            &c.where_clause,
            &c.fields,
            &c.computed_props,
        ),
    };
    let Some(&def_id) = ctx.modules.get(&mid).and_then(|m| m.types.get(name)) else {
        return;
    };
    let generics = resolve_generic_params(ctx, mid, params, bag);
    let type_params = generics.iter().collect();
    let args = generic_args(&generics);
    let self_ty = match owner {
        PropertyOwner::Struct(_) => Ty::Struct { def: def_id, args },
        PropertyOwner::Class(_) => Ty::Class { def: def_id, args },
    };

    let scope = TypeScope {
        module: mid,
        params: &type_params,
        self_ty: Some(&self_ty),
        in_trait: None,
    };
    let where_predicates = resolve_where_clause(ctx, scope, conditions.as_ref(), bag);
    let mut fields = Vec::with_capacity(stored.len());
    let mut seen_names = HashSet::new();
    for (idx, f) in stored.iter().enumerate() {
        if !seen_names.insert(&f.name.name) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate field `{}` in {kind} `{name}`",
                    f.name.name
                ))
                .with_code("E0218")
                .with_primary_label(f.name.span, "duplicate field"),
            );
        }
        if f.is_weak {
            match owner {
                PropertyOwner::Struct(_) => bag.emit(
                    Diagnostic::error("`weak` properties are only allowed on `class` declarations")
                        .with_code("E0219")
                        .with_primary_label(f.span, "`weak` is not permitted on a `struct` field"),
                ),
                PropertyOwner::Class(_) if !f.is_var => bag.emit(
                    Diagnostic::error("`weak` properties must be declared with `weak var`")
                        .with_code("E0219")
                        .with_primary_label(
                            f.span,
                            "weak references can become `nil` and require `var`",
                        ),
                ),
                PropertyOwner::Class(_) => {}
            }
        }
        let ty = resolve_type_expr(ctx, scope, &f.ty, bag);

        if ty.is_noncopyable() {
            let invalid_storage = match owner {
                PropertyOwner::Struct(_) => Some("a struct field"),
                PropertyOwner::Class(_) if f.is_var => Some("a replaceable `var` field"),
                PropertyOwner::Class(_) => None,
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
        });
    }

    let mut computed_props = Vec::with_capacity(computed.len());
    for cp in computed {
        if !seen_names.insert(&cp.name.name) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate property `{}` in {kind} `{name}`",
                    cp.name.name
                ))
                .with_code("E0218")
                .with_primary_label(cp.name.span, "duplicate property"),
            );
        }
        let ty = resolve_type_expr(ctx, scope, &cp.ty, bag);
        let pdef = ctx.def_gen.next_id();
        ctx.register_def(
            pdef,
            mid,
            pkg_id,
            &cp.name.name,
            to_vis(cp.vis),
            DefKind::ComputedProp,
            cp.span,
        );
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

    match owner {
        PropertyOwner::Struct(s) => {
            ctx.structs.insert(
                def_id,
                StructInfo {
                    def_id,
                    module_id: mid,
                    package_id: pkg_id,
                    name: s.name.name.clone(),
                    vis: to_vis(s.vis),
                    generics,
                    where_predicates,
                    fields,
                    computed_props,
                    synthesized_trait_paths: s.synthesized_traits.clone(),
                    synthesized_ops: None,
                    has_explicit_init: false,
                    span: s.span,
                },
            );
        }
        PropertyOwner::Class(c) => {
            ctx.classes.insert(
                def_id,
                ClassInfo {
                    def_id,
                    is_actor: c.is_actor,
                    module_id: mid,
                    package_id: pkg_id,
                    name: c.name.name.clone(),
                    vis: to_vis(c.vis),
                    generics,
                    where_predicates,
                    fields,
                    computed_props,
                    synthesized_trait_paths: c.synthesized_traits.clone(),
                    synthesized_init: None,
                    has_explicit_init: false,
                    span: c.span,
                },
            );
        }
    }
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
                .with_code("E0221")
                .with_primary_label(c.name.span, "duplicate case"),
            );
        }
        let payload = c
            .payload
            .iter()
            .map(|p| resolve_type_expr(ctx, scope, p, bag))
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
            .labels
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let key = label
                    .as_ref()
                    .map_or_else(|| format!("_{i}"), |l| l.name.clone());
                if !keys.insert(key.clone()) {
                    bag.emit(
                        Diagnostic::error(format!("duplicate enum payload key `{key}`"))
                            .with_code("E0221")
                            .with_primary_label(
                                label.as_ref().map_or(c.span, |l| l.span),
                                "each payload needs a distinct key",
                            ),
                    );
                }
                label.as_ref().map(|l| l.name.clone())
            })
            .collect();
        cases.push(EnumCaseInfo {
            labels,
            data_record: None,
            tag: idx as u32,
            name: c.name.name.clone(),
            payload,
            defaults: c
                .defaults
                .iter()
                .map(|d| d.clone().map(|expr| PayloadDefault { expr, value: None }))
                .collect(),
            span: c.span,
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
                .with_code("E0222")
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
        let aid = ctx.def_gen.next_id();
        ctx.register_def(
            aid,
            mid,
            pkg_id,
            &at.name.name,
            to_vis(t.vis),
            DefKind::AssocType,
            at.span,
        );
        assoc_types.push(AssocTypeInfo {
            def_id: aid,
            name: at.name.name.clone(),
            bounds,
            span: at.span,
        });
    }

    ctx.traits.insert(
        def_id,
        TraitInfo {
            def_id,
            module_id: mid,
            package_id: pkg_id,
            name: t.name.name.clone(),
            vis: to_vis(t.vis),
            generics,
            supertraits,
            assoc_types,
            methods: vec![],
            span: t.span,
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
            mid,
            pkg_id,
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

pub(super) fn collect_free_func<'src>(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    f: &'src FuncDecl,
    bodies: &mut FunctionBodies<'src>,
    bag: &mut DiagnosticBag,
) {
    if f.name.name == "init" {
        bag.emit(
            Diagnostic::error("`init` declarations are only allowed inside `impl Type` blocks")
                .with_code("E0223")
                .with_primary_label(f.span, "standalone `init` is not permitted"),
        );
        return;
    }
    refuse_builtin_name(&f.name, bag);
    let fdef = collect_func_sig(
        ctx,
        mid,
        pkg_id,
        f,
        FuncKind::Free,
        to_vis(f.vis),
        None,
        None,
        None,
        None,
        &TypeParams::default(),
        bag,
    );
    bodies.record(fdef, f.body.as_ref());
    let key = ctx.funcs[&fdef].callable_key.clone();
    ctx.show_tests();
    if let Some(m) = ctx.modules.get_mut(&mid) {
        m.funcs.entry(key).or_default().push(fdef);
        m.funcs_by_base
            .entry(f.name.name.clone())
            .or_default()
            .push(fdef);
    }
    if f.is_test {
        collect_test_cases(ctx, mid, pkg_id, f, fdef, bodies, bag);
    }
}

/// A test draws all of its values or none, and only then it has tries.
fn draw_misuse(f: &FuncDecl, draw: Option<usize>) -> Option<Diagnostic> {
    let refused = |message: &str| Diagnostic::error(message).with_code("E0237");
    let Some(draw) = draw else {
        return f.test_options.tries.map(|_| {
            refused("only a test that draws values has `tries:`").with_primary_label(
                f.test_attr_span.unwrap_or(f.name.span),
                "take a `testing.Draw`, or remove `tries:`",
            )
        });
    };
    let instead = "use `draw.int(in:)`, or `@Test(arguments: [...])` without a `testing.Draw`";
    let other = f
        .params
        .iter()
        .enumerate()
        .find(|(index, _)| *index != draw);
    let extra = other.map(|(_, param)| param.span);
    let extra = extra.or_else(|| f.generics.first().map(|param| param.span));
    let extra = extra.or_else(|| f.test_cases.first().map(|case| case.span));
    extra.map(|span| {
        refused("a test that draws values takes nothing else").with_primary_label(span, instead)
    })
}

/// `.start()`, which makes the `testing.Draw` of a test. Only a case that the
/// compiler generated may call it.
fn new_draw(span: Span) -> Expr {
    let expr = |kind| Expr {
        id: ast::NodeId::DUMMY,
        span,
        kind,
    };
    expr(ast::ExprKind::Call {
        callee: Box::new(expr(ast::ExprKind::ImplicitMember(ast::Ident::new(
            "start", span,
        )))),
        type_args: Vec::new(),
        args: Vec::new(),
    })
}

pub(super) fn collect_test_cases(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    f: &FuncDecl,
    fdef: DefId,
    bodies: &mut FunctionBodies<'_>,
    bag: &mut DiagnosticBag,
) {
    let params = &ctx.funcs[&fdef].params;
    let draw = params.iter().position(|param| ctx.is_draw(&param.ty));
    if let Some(why) = draw_misuse(f, draw) {
        bag.emit(why);
        return;
    }
    if !f.generics.is_empty() || (f.test_cases.is_empty() && !f.params.is_empty() && draw.is_none())
    {
        bag.emit(
            Diagnostic::error("a test requires concrete arguments for every parameter")
                .with_code("E0238")
                .with_primary_label(
                    f.name.span,
                    "use a nongeneric signature and supply `@Test(arguments: [...])`",
                ),
        );
        return;
    }
    let returns_result = match &ctx.funcs[&fdef].ret_ty {
        Ty::Void | Ty::Error => false,
        Ty::Result { ok, .. } if matches!(**ok, Ty::Void | Ty::Error) => true,
        _ => {
            bag.emit(
                Diagnostic::error("a test returns nothing or `Result<Void, E>`")
                    .with_code("E0238")
                    .with_primary_label(
                        f.ret_ty.as_ref().map_or(f.name.span, |ty| ty.span),
                        "nothing would read this value",
                    ),
            );
            return;
        }
    };
    // The harness calls a test directly if it has no arguments and no result.
    let only = ast::TestCase {
        name: f.name.name.clone(),
        arguments: draw.map(|_| new_draw(f.name.span)).into_iter().collect(),
        span: f.name.span,
    };
    let mut test_options = f.test_options.clone();
    if draw.is_some() {
        test_options.tries.get_or_insert(ast::USUAL_TRIES);
    }
    let cases = if (returns_result || draw.is_some()) && f.test_cases.is_empty() {
        std::slice::from_ref(&only)
    } else {
        &f.test_cases
    };
    for (index, case) in cases.iter().enumerate() {
        let is_row = !f.test_cases.is_empty();
        if case.arguments.len() != f.params.len() || (is_row && f.params.is_empty()) {
            bag.emit(
                Diagnostic::error(format!(
                    "test case {index} supplies {} arguments for {} parameters",
                    case.arguments.len(),
                    f.params.len(),
                ))
                .with_code("E0238")
                .with_primary_label(case.span, "supply one value per parameter")
                .with_secondary_label(f.name.span, "test declared here"),
            );
            continue;
        }
        // Each row is a real zero-argument test calling the checked body.
        // Normal call checking supplies contextual types, labels, ownership
        // checks and diagnostics using the original argument spans.
        let id = ast::NodeId::DUMMY;
        let span = case.span;
        let callee = Expr {
            id,
            span,
            kind: ast::ExprKind::Ident(ast::Ident::new(&f.name.name, span)),
        };
        let args = f
            .params
            .iter()
            .zip(&case.arguments)
            .map(|(param, expr)| ast::CallArg {
                label: param
                    .external_label()
                    .map(|label| ast::Ident::new(label, expr.span)),
                value: expr.clone(),
                move_span: None,
                is_trailing_closure: false,
                span: expr.span,
            })
            .collect();
        let expr = Expr {
            id,
            span,
            kind: ast::ExprKind::Call {
                callee: Box::new(callee),
                type_args: Vec::new(),
                args,
            },
        };
        let expr = if returns_result {
            let kind = ast::ExprKind::Check {
                kind: ast::CheckKind::TestCall,
                expr: Box::new(expr),
                source_text: case.name.clone(),
            };
            Expr { id, span, kind }
        } else {
            expr
        };
        let stmt = ast::Stmt {
            id,
            span,
            kind: ast::StmtKind::Expr {
                expr,
                has_semi: true,
            },
        };
        let wrapper = FuncDecl {
            id,
            span,
            doc: None,
            is_test: true,
            test_attr_span: f.test_attr_span,
            test_cases: Vec::new(),
            test_options: test_options.clone(),
            vis: ast::Visibility::Private,
            is_static: false,
            is_property: false,
            name: ast::Ident::new(&case.name, span),
            generics: Vec::new(),
            params: Vec::new(),
            ret_ty: None,
            where_clause: None,
            body: Some(Block {
                id,
                span,
                stmts: vec![stmt],
            }),
        };
        let def = collect_func_sig(
            ctx,
            mid,
            pkg_id,
            &wrapper,
            FuncKind::Free,
            Vis::Private,
            None,
            None,
            None,
            None,
            &TypeParams::default(),
            bag,
        );
        if let Some(body) = wrapper.body {
            bodies.blocks.insert(def, Cow::Owned(body));
        }
        if let Some(scope) = ctx.modules.get_mut(&mid) {
            scope.test_cases.push(def);
        }
    }
}

pub(super) fn collect_module_let(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    ml: &ModuleLetDecl,
    bag: &mut DiagnosticBag,
) {
    let def_id = ctx.def_gen.next_id();
    ctx.register_def(
        def_id,
        mid,
        pkg_id,
        &ml.name.name,
        to_vis(ml.vis),
        DefKind::ModuleLet,
        ml.span,
    );
    record_binding(ctx, def_id, (mid, pkg_id), ml, None, bag);
    ctx.show_tests();
    if let Some(m) = ctx.modules.get_mut(&mid) {
        if let Some(&prev) = m.values.get(&ml.name.name) {
            let prev_span = ctx.defs[&prev].span;
            bag.emit(
                Diagnostic::error(format!("duplicate module binding `{}`", ml.name.name))
                    .with_code("E0224")
                    .with_primary_label(ml.name.span, "redeclared here")
                    .with_secondary_label(prev_span, "first declared here"),
            );
        } else {
            m.values.insert(ml.name.name.clone(), def_id);
        }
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
        scope.module,
        pkg_id,
        &binding.name.name,
        to_vis(binding.vis),
        DefKind::ModuleLet,
        binding.span,
    );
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

pub(super) fn record_binding(
    ctx: &mut SemaContext,
    def_id: DefId,
    (module_id, package_id): (ModuleId, PackageId),
    binding: &ModuleLetDecl,
    owner: Option<(ConstantOwner, TypeScope<'_>)>,
    bag: &mut DiagnosticBag,
) {
    let params = TypeParams::default();
    let scope = owner.map_or(
        TypeScope {
            module: module_id,
            params: &params,
            self_ty: None,
            in_trait: None,
        },
        |(_, scope)| scope,
    );
    let annotated_ty = binding
        .ty
        .as_ref()
        .map(|te| resolve_type_expr(ctx, scope, te, bag));
    ctx.module_lets.insert(
        def_id,
        ModuleLetInfo {
            def_id,
            module_id,
            package_id,
            name: binding.name.name.clone(),
            vis: to_vis(binding.vis),
            owner: owner.map(|(owner, _)| owner),
            is_var: binding.is_var,
            annotated_ty: annotated_ty.clone(),
            ty: annotated_ty.unwrap_or(Ty::Error),
            ast_init: binding.init.clone(),
            const_val: None,
            const_error: None,
            span: binding.span,
        },
    );
}

pub(super) fn emit_private_prelude_type(
    name: &str,
    id: DefId,
    span: Span,
    bag: &mut DiagnosticBag,
) {
    let mut diag = Diagnostic::error(format!("type `{name}` is internal to the standard library"))
        .with_code("E0216")
        .with_primary_label(span, "private to the standard library");
    if id == WellKnown::Channel.def_id() {
        diag = diag.with_help("use a stream for a sequence of values or a service for requests");
    }
    bag.emit(diag);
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
        Some(WellKnown::Stream) => ModuleId::STD_RANGES,
        _ => return false,
    };
    let module = ctx.modules.get(&module);
    module.is_some_and(|m| m.trusted_toolchain.as_slice() == [owner])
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
            .with_code("E0225")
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
            .with_code("E0225")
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
                        .with_code("E0226")
                        .with_primary_label(
                            init.span,
                            "move `init` into an inherent `impl Type` block",
                        ),
                    );
                    continue;
                }
                let idef = collect_init_sig(
                    ctx,
                    mid,
                    pkg_id,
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
                    if let Some(s) = ctx.structs.get_mut(&nom) {
                        s.has_explicit_init = true;
                    }
                    if let Some(c) = ctx.classes.get_mut(&nom) {
                        c.has_explicit_init = true;
                    }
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
                    mid,
                    pkg_id,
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
                        .with_code("E0225")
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

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_func_sig(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    f: &FuncDecl,
    kind: FuncKind,
    vis: Vis,
    owner_def: Option<DefId>,
    owner_ty: Option<Ty>,
    trait_def: Option<DefId>,
    impl_id: Option<DefId>,
    outer: &TypeParams,
    bag: &mut DiagnosticBag,
) -> DefId {
    let def_id = ctx.def_gen.next_id();
    let dkind = match kind {
        FuncKind::Free => DefKind::FreeFunc,
        FuncKind::InherentMethod => DefKind::InherentMethod,
        FuncKind::StaticMethod => DefKind::StaticMethod,
        FuncKind::Init => DefKind::Init,
        FuncKind::TraitRequirement | FuncKind::TraitDefault => DefKind::TraitMethod,
        FuncKind::TraitImplMethod | FuncKind::SynthesizedTraitMethod => DefKind::TraitImplMethod,
        FuncKind::SynthesizedInit => DefKind::SynthesizedInit,
        FuncKind::SynthesizedCopy => DefKind::SynthesizedCopy,
    };
    ctx.register_def(def_id, mid, pkg_id, &f.name.name, vis, dkind, f.span);

    let generics = resolve_generic_params(ctx, mid, &f.generics, bag);
    let mut type_params = outer.clone();
    type_params.extend(&generics);
    let scope = TypeScope {
        module: mid,
        params: &type_params,
        self_ty: owner_ty.as_ref(),
        in_trait: trait_def,
    };
    let params = collect_params(ctx, scope, &f.params, bag);
    let ret_ty = match &f.ret_ty {
        Some(rt) => resolve_type_expr(ctx, scope, rt, bag),
        None => Ty::Void,
    };
    let where_predicates = resolve_where_clause(ctx, scope, f.where_clause.as_ref(), bag);
    let mut callable = FuncSig::new(
        def_id,
        (mid, pkg_id),
        kind,
        &f.name.name,
        params,
        ret_ty,
        f.span,
    );
    callable.callable_key.is_property = f.is_property;

    ctx.funcs.insert(
        def_id,
        FuncSig {
            vis,
            is_test: f.is_test,
            test_options: f.test_options.clone(),
            is_static: f.is_static,
            owner_def,
            owner_ty,
            trait_def,
            impl_id,
            generics,
            where_predicates,
            has_body: f.body.is_some(),
            ..callable
        },
    );

    def_id
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_init_sig(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    init: &InitDecl,
    owner_def: Option<DefId>,
    owner_ty: &Ty,
    impl_id: DefId,
    outer: &TypeParams,
    bag: &mut DiagnosticBag,
) -> DefId {
    let def_id = ctx.def_gen.next_id();
    let vis = to_vis(init.vis);
    ctx.register_def(def_id, mid, pkg_id, "init", vis, DefKind::Init, init.span);
    let scope = TypeScope {
        module: mid,
        params: outer,
        self_ty: Some(owner_ty),
        in_trait: None,
    };
    let params = collect_params(ctx, scope, &init.params, bag);
    let where_predicates = resolve_where_clause(ctx, scope, init.where_clause.as_ref(), bag);
    let ret_ty = owner_ty.clone();
    ctx.funcs.insert(
        def_id,
        FuncSig {
            vis,
            is_static: true,
            owner_def,
            owner_ty: Some(owner_ty.clone()),
            impl_id: Some(impl_id),
            where_predicates,
            has_body: true,
            ..FuncSig::new(
                def_id,
                (mid, pkg_id),
                FuncKind::Init,
                "init",
                params,
                ret_ty,
                init.span,
            )
        },
    );
    def_id
}

pub(super) fn collect_params(
    ctx: &mut SemaContext,
    scope: TypeScope<'_>,
    params: &[Param],
    bag: &mut DiagnosticBag,
) -> Vec<ParamSig> {
    let mut out = Vec::with_capacity(params.len());
    let mut seen_names = HashSet::new();
    for (idx, p) in params.iter().enumerate() {
        if !seen_names.insert(p.int_name.name.clone()) {
            bag.emit(
                Diagnostic::error(format!("duplicate parameter name `{}`", p.int_name.name))
                    .with_code("E0227")
                    .with_primary_label(p.int_name.span, "duplicate parameter"),
            );
        }
        if p.is_variadic && idx + 1 != params.len() {
            bag.emit(
                Diagnostic::error("variadic parameter must be the final parameter")
                    .with_code("E0228")
                    .with_primary_label(p.span, "variadic parameter only permitted at end of list"),
            );
        }
        let mut ty = resolve_type_expr(ctx, scope, &p.ty, bag);
        if p.is_variadic {
            ty = Ty::array(ty);
        }
        let label = p.external_label().map(ToString::to_string);
        out.push(ParamSig {
            is_variadic: p.is_variadic,
            default_expr: p.default.clone(),
            ..ParamSig::new(label, p.int_name.name.clone(), ty, p.span)
        });
    }
    out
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
                    if !cinfo.is_actor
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
                        .with_code("E0219")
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
