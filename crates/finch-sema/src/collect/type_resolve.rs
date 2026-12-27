//! Type expression, path, generic parameter, and `where`-clause resolution.

use super::*;
use crate::ty::TypeNames;

/// Generic parameters that a declaration can name, with their inline bounds.
#[derive(Debug, Default, Clone)]
pub(crate) struct TypeParams {
    pub ids: HashMap<String, TypeParamId>,
    pub bounds: HashMap<TypeParamId, Vec<DefId>>,
}

impl TypeParams {
    /// Add `generics`. A parameter hides an earlier one with the same name.
    pub fn extend<'a>(&mut self, generics: impl IntoIterator<Item = &'a HirGenericParam>) {
        for g in generics {
            self.ids.insert(g.name.clone(), g.id);
            self.bounds.insert(g.id, g.bounds.clone());
        }
    }
}

impl<'a> FromIterator<&'a HirGenericParam> for TypeParams {
    fn from_iter<I: IntoIterator<Item = &'a HirGenericParam>>(generics: I) -> Self {
        let mut params = Self::default();
        params.extend(generics);
        params
    }
}

/// What a written type can refer to besides the declarations of its module.
#[derive(Clone, Copy)]
pub(crate) struct TypeScope<'a> {
    pub module: ModuleId,
    pub params: &'a TypeParams,
    pub self_ty: Option<&'a Ty>,
    pub in_trait: Option<DefId>,
}

/// Resolves a list of generic parameters into [`HirGenericParam`]s.
pub fn resolve_generic_params(
    ctx: &mut SemaContext,
    mid: ModuleId,
    params: &[GenericParam],
    bag: &mut DiagnosticBag,
) -> Vec<HirGenericParam> {
    let mut out: Vec<HirGenericParam> = Vec::with_capacity(params.len());
    for gp in params {
        refuse_builtin_name(&gp.name, bag);
        if out.iter().any(|g| g.name == gp.name.name) {
            bag.emit(
                Diagnostic::error(format!("duplicate generic parameter `{}`", gp.name.name))
                    .with_code("E0211")
                    .with_primary_label(gp.name.span, "duplicate type parameter"),
            );
            continue;
        }
        let id = ctx.alloc_type_param();
        let mut bounds = Vec::new();
        for b in &gp.bounds {
            if let Some(tdef) = resolve_trait_path(ctx, mid, &b.path, bag) {
                bounds.push(tdef);
            }
        }
        out.push(HirGenericParam {
            id,
            name: gp.name.name.clone(),
            bounds,
        });
    }
    out
}

/// Resolves a trait [`Path`] in `mid` (local module, imported module, or prelude).
pub fn resolve_trait_path(
    ctx: &mut SemaContext,
    mid: ModuleId,
    path: &Path,
    bag: &mut DiagnosticBag,
) -> Option<DefId> {
    let def_id = resolve_type_path_def(ctx, mid, path, bag)?;
    if ctx.traits.contains_key(&def_id)
        || ctx
            .defs
            .get(&def_id)
            .is_some_and(|d| d.kind == DefKind::Trait)
    {
        Some(def_id)
    } else {
        bag.emit(
            Diagnostic::error(format!("`{}` is not a trait", ctx.def_name(def_id)))
                .with_code("E0212")
                .with_primary_label(path.span, "expected a trait"),
        );
        None
    }
}

/// Resolves a [`Path`] to a nominal type/trait/alias [`DefId`], enforcing `pub` visibility across modules.
pub fn resolve_type_path_def(
    ctx: &mut SemaContext,
    mid: ModuleId,
    path: &Path,
    bag: &mut DiagnosticBag,
) -> Option<DefId> {
    if path.segments.len() == 1 {
        let name = &path.segments[0].name;
        if let Some(&id) = ctx.modules.get(&mid).and_then(|m| m.types.get(name)) {
            return Some(id);
        }
        if let Some(&id) = ctx
            .modules
            .get(&ModuleId::PRELUDE)
            .and_then(|m| m.types.get(name))
        {
            if !ctx.defs[&id].vis.is_pub() && !ctx.is_trusted_stdlib_module(mid) {
                emit_private_prelude_type(name, id, path.span, bag);
            } else if let Some(m) = ctx.modules.get_mut(&mid) {
                m.consulted_prelude.insert(name.clone());
            }
            return Some(id);
        }
        match ctx.lookup_imported_std_type(mid, name) {
            Ok(Some(id)) => {
                ctx.note_imported_type(mid, id, path.span);
                return Some(id);
            }
            Err(matches) => {
                let quals: Vec<String> = matches
                    .iter()
                    .map(|(m, _)| format!("`{m}.{name}`"))
                    .collect();
                bag.emit(
                    Diagnostic::error(format!(
                        "ambiguous type `{name}`: imported from multiple standard modules ({})",
                        quals.join(", ")
                    ))
                    .with_code("E0213")
                    .with_primary_label(path.span, "ambiguous type name")
                    .with_help(format!("qualify the type as {}", quals.join(" or "))),
                );
                return None;
            }
            Ok(None) => {}
        }
        if let Some(diag) = ctx
            .test_file_item_error(mid, name, path.span)
            .or_else(|| ctx.test_std_item_error(mid, name, path.span, true))
        {
            bag.emit(diag);
            return None;
        }
        let mut diag = Diagnostic::error(format!("cannot find type `{name}` in this scope"))
            .with_code("E0213")
            .with_primary_label(path.span, "not found in scope");
        if let Some(hint) = hints::type_name(name) {
            diag = diag.with_help(hint);
        } else if let Some(mod_name) = crate::resolve::stdlib_import_suggestion(ctx, name, true) {
            diag = diag.with_help(format!(
                "add `import {mod_name}` and use `{mod_name}.{name}`"
            ));
        }
        bag.emit(diag);
        return None;
    }

    // Qualified path: `module.Type` or `a.b.Type`
    let type_seg = path.segments.last()?;
    let mod_prefix = ast::dotted(&path.segments[..path.segments.len() - 1]);

    let target_mid = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.imported_names.get(&mod_prefix).copied())
        .or_else(|| {
            // Also check full module name if imported
            ctx.module_by_name.get(&mod_prefix).copied().filter(|tid| {
                ctx.modules
                    .get(&mid)
                    .is_some_and(|m| m.imports.contains(tid))
            })
        });

    let Some(target_mid) = target_mid else {
        if let Some(diag) = ctx.test_import_error(mid, &mod_prefix, path.span) {
            bag.emit(diag);
        } else if crate::module_loader::stdlib_module_id(&mod_prefix).is_some() {
            bag.emit(
                Diagnostic::error(format!("module `{mod_prefix}` is not imported"))
                    .with_code("E0214")
                    .with_primary_label(
                        path.span,
                        format!("use of unimported module `{mod_prefix}`"),
                    )
                    .with_help(format!("add `import {mod_prefix}` at the top of this file")),
            );
        } else {
            bag.emit(
                Diagnostic::error(format!("cannot find module `{mod_prefix}`"))
                    .with_code("E0214")
                    .with_primary_label(path.span, "unknown module qualifier"),
            );
        }
        return None;
    };

    ctx.note_import(mid, target_mid, path.span);
    let Some(&def_id) = ctx
        .modules
        .get(&target_mid)
        .and_then(|m| m.types.get(&type_seg.name))
    else {
        let error = ctx.test_file_item_error(target_mid, &type_seg.name, type_seg.span);
        bag.emit(error.unwrap_or_else(|| {
            Diagnostic::error(format!(
                "module `{mod_prefix}` has no type `{}`",
                type_seg.name
            ))
            .with_code("E0215")
            .with_primary_label(type_seg.span, "not found in module")
        }));
        return None;
    };

    if target_mid != mid && !ctx.defs[&def_id].vis.is_pub() {
        bag.emit(
            Diagnostic::error(format!(
                "type `{}` is private to module `{mod_prefix}`",
                type_seg.name
            ))
            .with_code("E0216")
            .with_primary_label(type_seg.span, "private type cannot be accessed here")
            .with_secondary_label(ctx.defs[&def_id].span, "declared private here"),
        );
        return None;
    }

    Some(def_id)
}

/// Resolves an AST [`TypeExpr`] to a semantic [`Ty`].
pub(crate) fn resolve_type_expr(
    ctx: &mut SemaContext,
    scope: TypeScope<'_>,
    te: &TypeExpr,
    bag: &mut DiagnosticBag,
) -> Ty {
    let resolved = match &te.kind {
        TypeKind::Optional(inner) => Ty::optional(resolve_type_expr(ctx, scope, inner, bag)),
        TypeKind::Array(inner) => Ty::array(resolve_type_expr(ctx, scope, inner, bag)),
        TypeKind::Dict { key, value } => {
            let k = resolve_type_expr(ctx, scope, key, bag);
            let v = resolve_type_expr(ctx, scope, value, bag);
            Ty::dict(k, v)
        }
        TypeKind::Tuple(elems) => {
            if elems.is_empty() {
                return Ty::Void;
            }
            let fields = elems
                .iter()
                .map(|e| TupleFieldTy {
                    label: e.label.as_ref().map(|l| l.name.clone()),
                    ty: resolve_type_expr(ctx, scope, &e.ty, bag),
                })
                .collect();
            Ty::Tuple(fields)
        }
        TypeKind::Func {
            params,
            ret,
            bounds,
        } => {
            let p_tys = params
                .iter()
                .map(|p| resolve_type_expr(ctx, scope, p, bag))
                .collect();
            let r_ty = resolve_type_expr(ctx, scope, ret, bag);
            Ty::Fn {
                params: p_tys,
                ret: Box::new(r_ty),
                is_send: resolve_function_bounds(ctx, scope.module, bounds, bag),
            }
        }
        TypeKind::Existential(bounds) => {
            let mut traits: Vec<_> = bounds
                .iter()
                .filter_map(|b| resolve_trait_path(ctx, scope.module, &b.path, bag))
                .collect();
            // Every value of `any Clock` conforms to `Clock`. If that needs
            // `Send`, the conversion to `any Clock` has checked it. So
            // `any Clock` and `any Clock & Send` are one type.
            let is_send = ctx.implies_send(&traits);
            traits.retain(|&bound| bound != WellKnown::Send.def_id());
            Ty::Existential { traits, is_send }
        }
        TypeKind::Path { segments } => resolve_type_path(ctx, scope, segments, te.span, bag),
        TypeKind::Error => Ty::Error,
    };
    if !resolved.fits_expansion(None, None) {
        bag.emit(crate::ty::expansion_error(te.span));
        return Ty::Error;
    }
    if let Some(payload) = crate::noncopyable::noncopyable_payload(&resolved) {
        bag.emit(crate::noncopyable::storage_error(
            ctx,
            payload,
            te.span,
            "a copyable type",
        ));
    }
    resolved
}

pub(super) const NO_PARAMS: &[&str] = &[];

pub(super) fn builtin_type_params(name: &str) -> Option<&'static [&'static str]> {
    match name {
        "Void" | "Never" | "Bool" | "Float64" | "String" | "Self" => Some(&[]),
        "Array" | "Set" | "Optional" => Some(&["T"]),
        "Dictionary" | "Map" => Some(&["K", "V"]),
        "Result" => Some(&["T", "E"]),
        other => IntKind::from_name(other).map(|_| &[][..]),
    }
}

/// The name of a type, a free function, a generic parameter or an imported
/// module. Lookup finds the built-in types first, so nothing could use a
/// declaration with such a name, or it would hide `Int.max`.
pub(super) fn refuse_builtin_name(ident: &ast::Ident, bag: &mut DiagnosticBag) {
    let name = &ident.name;
    if builtin_type_params(name).is_none() {
        return;
    }
    bag.emit(
        Diagnostic::error(format!(
            "`{name}` is a built-in type, and nothing else can have its name"
        ))
        .with_code("E0209")
        .with_primary_label(ident.span, "choose another name")
        .with_help(format!(
            "`{name}` always means the built-in type, also in this module"
        )),
    );
}

pub(crate) fn check_type_arity(
    name: &str,
    expected: usize,
    found: usize,
    span: Span,
    bag: &mut DiagnosticBag,
) -> bool {
    if found == expected {
        return true;
    }
    bag.emit(type_arity_error(name, expected, found, span));
    false
}

impl SemaContext {
    /// The type parameters of a declaration, also of one that the compiler
    /// supplies. `None` if it is no type that takes arguments.
    fn written_params(&self, def: DefId) -> Option<Vec<String>> {
        if let Some(params) = self.type_params.get(&def) {
            return Some(params.clone());
        }
        let supplied = (self.enums.get(&def).map(|t| &t.generics))
            .or_else(|| self.opaques.get(&def).map(|t| &t.generics))
            .or_else(|| self.type_aliases.get(&def).map(|t| &t.generics))?;
        Some(match supplied.as_slice() {
            // The compiler numbers the parameters of its own types.
            [only] if only.name == "T0" => vec!["T".to_string()],
            params => params.iter().map(|p| p.name.clone()).collect(),
        })
    }
}

pub(super) fn type_arity_error(
    name: &str,
    expected: usize,
    found: usize,
    span: Span,
) -> Diagnostic {
    Diagnostic::error(format!(
        "wrong number of generic arguments for `{name}`: expected {expected}, found {found}"
    ))
    .with_code("E0367")
    .with_primary_label(span, format!("expected {expected} generic argument(s)"))
}

pub(super) fn resolve_type_path(
    ctx: &mut SemaContext,
    scope: TypeScope<'_>,
    segments: &[ast::TypePathSegment],
    span: Span,
    bag: &mut DiagnosticBag,
) -> Ty {
    let TypeScope {
        module: mid,
        self_ty,
        in_trait,
        ..
    } = scope;
    if segments.is_empty() {
        return Ty::Error;
    }

    let first = &segments[0];
    let first_name = first.name.name.as_str();

    // A type annotation, unlike a constructor call, cannot infer missing
    // arguments. Check arity before substitution, even inside an alias.
    if segments.len() == 1
        && let Some(params) = builtin_type_params(first_name)
    {
        if !check_written_arity(first, params, bag) {
            return Ty::Error;
        }
        let mut args = first
            .args
            .iter()
            .map(|arg| resolve_type_expr(ctx, scope, arg, bag));
        let mut arg = || args.next().unwrap_or(Ty::Error);
        return match first_name {
            "Void" => Ty::Void,
            "Never" => Ty::Never,
            "Bool" => Ty::Bool,
            "Float64" => Ty::Float64,
            "String" => Ty::String,
            "Self" => self_ty.cloned().unwrap_or(Ty::SelfTy),
            "Array" => Ty::array(arg()),
            "Dictionary" | "Map" => Ty::dict(arg(), arg()),
            "Set" => Ty::set(arg()),
            "Optional" => Ty::optional(arg()),
            "Result" => Ty::result(arg(), arg()),
            other => IntKind::from_name(other).map_or(Ty::Error, Ty::Int),
        };
    }

    // 2. Check if first segment is `Self` or a generic type parameter -> possibly projected (`C.Item`, `A.Iter.Item`).
    let parameter = scope.params.ids.get(first_name);
    if first_name == "Self" || parameter.is_some() {
        if !check_written_arity(first, NO_PARAMS, bag) {
            return Ty::Error;
        }
        let mut base = match parameter {
            Some(&id) if first_name != "Self" => Ty::Param {
                id,
                name: first_name.to_string(),
            },
            _ => self_ty.cloned().unwrap_or(Ty::SelfTy),
        };
        for seg in &segments[1..] {
            let assoc_name = seg.name.name.as_str();
            let found_trait =
                find_assoc_trait_for_base(ctx, scope, &base, assoc_name, seg.span, bag);
            base = project_type(base, found_trait, assoc_name);
        }
        return base;
    }

    // 3. Inside a trait body, bare associated type name (`Item`, `Iter`) means `Self.Item`.
    if segments.len() == 1
        && let Some(tdef) = in_trait
        && let Some(tinfo) = ctx.traits.get(&tdef)
        && tinfo.assoc_types.iter().any(|a| a.name == first_name)
    {
        return Ty::AssocProj {
            base: Box::new(self_ty.cloned().unwrap_or(Ty::SelfTy)),
            trait_def: tdef,
            assoc_name: first_name.to_string(),
        };
    }

    // 4. Otherwise resolve as a nominal type path (possibly module-qualified like `geometry.Interval` or `Uuid.Id`)
    // and optional trailing associated projections (`Scores.Iter.Item`).
    // Try longest module-qualified prefix first.
    let mut resolved_def: Option<(DefId, usize)> = None;

    // Check if segments[0..k] is `module.Type` or `Type`.
    for split in (1..=segments.len()).rev() {
        let candidate_path = Path {
            segments: segments[..split].iter().map(|s| s.name.clone()).collect(),
            span,
        };
        if split == 1 {
            let n = &segments[0].name.name;
            if let Some(&id) = ctx.modules.get(&mid).and_then(|m| m.types.get(n)) {
                resolved_def = Some((id, 1));
                break;
            }
            if let Some(&id) = ctx
                .modules
                .get(&ModuleId::PRELUDE)
                .and_then(|m| m.types.get(n))
            {
                if !ctx.defs[&id].vis.is_pub() && !ctx.is_trusted_stdlib_module(mid) {
                    emit_private_prelude_type(n, id, segments[0].span, bag);
                } else if let Some(m) = ctx.modules.get_mut(&mid) {
                    m.consulted_prelude.insert(n.clone());
                }
                resolved_def = Some((id, 1));
                break;
            }
            match ctx.lookup_imported_std_type(mid, n) {
                Ok(Some(id)) => {
                    ctx.note_imported_type(mid, id, span);
                    resolved_def = Some((id, 1));
                    break;
                }
                Err(matches) => {
                    let quals: Vec<String> =
                        matches.iter().map(|(m, _)| format!("`{m}.{n}`")).collect();
                    bag.emit(
                        Diagnostic::error(format!(
                            "ambiguous type `{n}`: imported from multiple standard modules ({})",
                            quals.join(", ")
                        ))
                        .with_code("E0213")
                        .with_primary_label(segments[0].span, "ambiguous type name")
                        .with_help(format!("qualify the type as {}", quals.join(" or "))),
                    );
                    return Ty::Error;
                }
                Ok(None) => {}
            }
        } else {
            let mod_prefix = ast::dotted(&candidate_path.segments[..split - 1]);
            let target_mid = ctx
                .modules
                .get(&mid)
                .and_then(|m| m.imported_names.get(&mod_prefix).copied());
            if let Some(tmid) = target_mid
                && let Some(&id) = ctx
                    .modules
                    .get(&tmid)
                    .and_then(|m| m.types.get(&segments[split - 1].name.name))
            {
                if tmid != mid && !ctx.defs[&id].vis.is_pub() {
                    bag.emit(
                        Diagnostic::error(format!(
                            "type `{}` is private to module `{mod_prefix}`",
                            segments[split - 1].name.name
                        ))
                        .with_code("E0216")
                        .with_primary_label(segments[split - 1].span, "private type")
                        .with_secondary_label(ctx.defs[&id].span, "declared private here"),
                    );
                    return Ty::Error;
                }
                ctx.note_import(mid, tmid, span);
                resolved_def = Some((id, split));
                break;
            }
        }
    }

    let Some((def_id, consumed)) = resolved_def else {
        // Re-run resolve_type_path_def to emit an accurate diagnostic.
        let full_path = Path {
            segments: segments.iter().map(|s| s.name.clone()).collect(),
            span,
        };
        let _ = resolve_type_path_def(ctx, mid, &full_path, bag);
        return Ty::Error;
    };

    let nominal = &segments[consumed - 1];
    let params = ctx.written_params(def_id);
    let count = params.as_ref().map_or(0, Vec::len);
    if let Some(params) = params
        && !check_written_arity(nominal, &params, bag)
    {
        // Retain the receiver identity for completions while the user
        // types `Atomic` or `Mutex`. An error argument cannot reach MIR.
        if ctx.opaques.contains_key(&def_id) && consumed == segments.len() {
            return Ty::Opaque {
                def: def_id,
                args: vec![Ty::Error; count],
            };
        }
        return Ty::Error;
    }
    let type_args: Vec<Ty> = nominal
        .args
        .iter()
        .map(|a| resolve_type_expr(ctx, scope, a, bag))
        .collect();

    let mut base = instantiate_nominal(ctx, def_id, type_args, span, bag);

    // Apply any remaining segments as associated type projections (`Scores.Iter.Item`).
    for seg in &segments[consumed..] {
        let assoc_name = seg.name.name.as_str();
        let found_trait = find_assoc_trait_for_base(ctx, scope, &base, assoc_name, seg.span, bag);
        base = project_type(base, found_trait, assoc_name);
    }

    base
}

/// A type annotation gives an argument for each parameter in `params`.
pub(super) fn check_written_arity(
    segment: &ast::TypePathSegment,
    params: &[impl AsRef<str>],
    bag: &mut DiagnosticBag,
) -> bool {
    let name = &segment.name.name;
    let found = segment.args.len();
    if found == params.len() {
        return true;
    }
    let form = if params.is_empty() {
        format!("write `{name}`")
    } else {
        let params: Vec<_> = params.iter().map(AsRef::as_ref).collect();
        format!("write the full form, `{name}<{}>`", params.join(", "))
    };
    bag.emit(type_arity_error(name, params.len(), found, segment.span).with_help(form));
    false
}

/// The shorthand `S.Item` for an iterable is exactly `S.Iter.Item`. Keep
/// one representation so generic bounds and where-equalities agree.
pub(super) fn project_type(base: Ty, found: Option<DefId>, name: &str) -> Ty {
    let trait_def = found.unwrap_or_default();
    if name == "Item" && trait_def == WellKnown::Iterable.def_id() {
        return Ty::AssocProj {
            base: Box::new(crate::traits::iter_projection(base)),
            trait_def: WellKnown::Cursor.def_id(),
            assoc_name: "Item".to_owned(),
        };
    }
    Ty::AssocProj {
        base: Box::new(base),
        trait_def,
        assoc_name: name.to_string(),
    }
}

pub(super) fn find_assoc_trait_for_base(
    ctx: &SemaContext,
    scope: TypeScope<'_>,
    base: &Ty,
    assoc_name: &str,
    span: Span,
    bag: &mut DiagnosticBag,
) -> Option<DefId> {
    let mut candidate_traits: Vec<DefId> = Vec::new();
    match base {
        Ty::Param { id, .. } => {
            if let Some(bounds) = scope.params.bounds.get(id) {
                for &b in bounds {
                    collect_traits_with_assoc(ctx, b, assoc_name, &mut candidate_traits);
                }
            }
        }
        Ty::SelfTy => {
            if let Some(tdef) = scope.in_trait {
                collect_traits_with_assoc(ctx, tdef, assoc_name, &mut candidate_traits);
            }
        }
        Ty::AssocProj {
            trait_def,
            assoc_name: prev_assoc,
            ..
        } => {
            if let Some(tinfo) = ctx.traits.get(trait_def)
                && let Some(ainfo) = tinfo.assoc_types.iter().find(|a| a.name == *prev_assoc)
            {
                for &b in &ainfo.bounds {
                    collect_traits_with_assoc(ctx, b, assoc_name, &mut candidate_traits);
                }
            }
        }
        _ => {
            // Inside an `impl` of a trait, `Self.Item` means what it means in the trait.
            if scope.self_ty == Some(base)
                && let Some(tdef) = scope.in_trait
            {
                collect_traits_with_assoc(ctx, tdef, assoc_name, &mut candidate_traits);
            }
            // Restrict concrete lookups to relevant declarations when known.
            let every = candidate_traits.is_empty();
            for imp in ctx.impls.values().filter(|imp| every && ctx.sees(imp.span)) {
                if let Some(trait_def) = imp.trait_def
                    && crate::traits::match_conformance_head(&imp.target_ty, base).is_some()
                {
                    collect_traits_with_assoc(ctx, trait_def, assoc_name, &mut candidate_traits);
                }
            }
            if every && (crate::traits::builtin_iterable_item(base).is_some() || base.is_range()) {
                collect_traits_with_assoc(
                    ctx,
                    WellKnown::Iterable.def_id(),
                    assoc_name,
                    &mut candidate_traits,
                );
            }
            if candidate_traits.is_empty() {
                // An alias is resolved before any implementation is known.
                for tinfo in ctx.traits.values() {
                    if tinfo.assoc_types.iter().any(|a| a.name == assoc_name) {
                        candidate_traits.push(tinfo.def_id);
                    }
                }
            }
        }
    }

    // Sequence.Iter and Iterable.Iter share one associated type. For a
    // cursor, its own Item always wins over the derived shorthand.
    if assoc_name == "Iter" && candidate_traits.contains(&WellKnown::Iterable.def_id()) {
        candidate_traits.retain(|t| *t != WellKnown::Sequence.def_id());
    }
    if assoc_name == "Item" && candidate_traits.contains(&WellKnown::Cursor.def_id()) {
        candidate_traits.retain(|t| *t != WellKnown::Iterable.def_id());
    }
    candidate_traits.sort();
    candidate_traits.dedup();

    if candidate_traits.len() == 1 {
        Some(candidate_traits[0])
    } else if candidate_traits.len() > 1 {
        let names: Vec<String> = candidate_traits.iter().map(|&d| ctx.def_name(d)).collect();
        bag.emit(
            Diagnostic::error(format!(
                "ambiguous associated type `{assoc_name}` (provided by traits: {})",
                names.join(", ")
            ))
            .with_code("E0240")
            .with_primary_label(span, "ambiguous associated type projection")
            .with_help(if assoc_name == "Item" {
                format!(
                    "write `{}.Iter.Item` to name the loop element",
                    ctx.display_ty(base)
                )
            } else {
                "choose a bound that supplies just one associated type with this name".to_string()
            }),
        );
        Some(candidate_traits[0])
    } else {
        bag.emit(
            Diagnostic::error(format!(
                "type `{}` has no associated type `{assoc_name}`",
                ctx.display_ty(base)
            ))
            .with_code("E0241")
            .with_primary_label(span, "no associated type found on bounds of base type"),
        );
        None
    }
}

pub(super) fn collect_traits_with_assoc(
    ctx: &SemaContext,
    trait_def: DefId,
    assoc_name: &str,
    out: &mut Vec<DefId>,
) {
    // Walk each bound once, including when recovering from an invalid cycle.
    for id in crate::traits::erased_bounds(ctx, &[trait_def]) {
        if (id == WellKnown::Iterable.def_id() && assoc_name == "Item")
            || ctx
                .traits
                .get(&id)
                .is_some_and(|info| info.assoc_types.iter().any(|a| a.name == assoc_name))
        {
            out.push(id);
        }
    }
}

/// Expands a nominal `DefId` (including `typealias` substitution preserving original owner!) into a `Ty`.
pub fn instantiate_nominal(
    ctx: &SemaContext,
    def_id: DefId,
    args: Vec<Ty>,
    span: Span,
    bag: &mut DiagnosticBag,
) -> Ty {
    let Some(info) = ctx.defs.get(&def_id) else {
        return Ty::Error;
    };
    match info.kind {
        DefKind::Struct => Ty::Struct { def: def_id, args },
        DefKind::Class => Ty::Class { def: def_id, args },
        DefKind::Enum => {
            if def_id == WellKnown::Never.def_id() {
                Ty::Never
            } else if def_id == WellKnown::Optional.def_id() {
                Ty::optional(args.into_iter().next().unwrap_or(Ty::Error))
            } else if def_id == WellKnown::Result.def_id() {
                let mut it = args.into_iter();
                let ok = it.next().unwrap_or(Ty::Error);
                let err = it.next().unwrap_or(Ty::Error);
                Ty::result(ok, err)
            } else {
                Ty::Enum { def: def_id, args }
            }
        }
        DefKind::Opaque => {
            check_atomic_argument(def_id, &args, span, bag);
            Ty::Opaque { def: def_id, args }
        }
        DefKind::TypeAlias => {
            if let Some(ta) = ctx.type_aliases.get(&def_id) {
                let mut subst = HashMap::new();
                for (gp, arg) in ta.generics.iter().zip(args) {
                    subst.insert(gp.id, arg);
                }
                if !subst.is_empty() && !ta.target.fits_expansion(Some(&subst), None) {
                    bag.emit(crate::ty::expansion_error(span));
                    return Ty::Error;
                }
                ta.target.substitute(&subst, None)
            } else {
                Ty::Error
            }
        }
        DefKind::Trait => {
            bag.emit(
                Diagnostic::error(format!(
                    "trait `{}` cannot be used directly as a concrete type",
                    info.name
                ))
                .with_code("E0217")
                .with_primary_label(
                    span,
                    format!(
                        "use `any {}` or a generic bound `T: {}`",
                        info.name, info.name
                    ),
                ),
            );
            Ty::Error
        }
        _ => Ty::Error,
    }
}

/// The constructor and the annotation must agree on the one payload
/// supported by the atomic load, store and arithmetic operations.
pub(crate) fn check_atomic_argument(
    def: DefId,
    args: &[Ty],
    span: Span,
    bag: &mut DiagnosticBag,
) -> bool {
    if def == WellKnown::Atomic.def_id()
        && let [ty] = args
        && !ty.contains_error()
        && *ty != Ty::int()
    {
        bag.emit(
            Diagnostic::error("`Atomic` only supports `Int`")
                .with_code("E0371")
                .with_primary_label(span, "expected `Atomic<Int>`")
                .with_help("use a Mutex for other shareable payload types"),
        );
        return false;
    }
    true
}

/// Resolves and validates a trailing `where` clause (`guide/src/traits-and-generics.md#associated-types-and-where-clauses`).
/// Rejects direct bounds (`where T: Scored`) and direct parameter equalities (`where T == U`).
pub(crate) fn resolve_where_clause(
    ctx: &mut SemaContext,
    scope: TypeScope<'_>,
    clause: Option<&WhereClause>,
    bag: &mut DiagnosticBag,
) -> Vec<HirWherePredicate> {
    let Some(clause) = clause else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for pred in &clause.predicates {
        match pred {
            WherePredicate::Bound { ty, bounds, span } => {
                let resolved_ty = resolve_type_expr(ctx, scope, ty, bag);
                if !resolved_ty.is_error() && !resolved_ty.mentions_assoc_proj() {
                    bag.emit(
                        Diagnostic::error(format!(
                            "direct bound on `{}` must be written inline on the generic parameter, not in a `where` clause",
                            ctx.display_ty(&resolved_ty)
                        ))
                        .with_code("E0242")
                        .with_primary_label(*span, "direct bounds belong inline, e.g. `<T: Scored>`"),
                    );
                }
                for b in bounds {
                    if let Some(tdef) = resolve_trait_path(ctx, scope.module, &b.path, bag) {
                        out.push(HirWherePredicate::Bound {
                            ty: resolved_ty.clone(),
                            trait_def: tdef,
                        });
                    }
                }
            }
            WherePredicate::Equal { lhs, rhs, span } => {
                let l_ty = resolve_type_expr(ctx, scope, lhs, bag);
                let r_ty = resolve_type_expr(ctx, scope, rhs, bag);
                if !l_ty.is_error()
                    && !r_ty.is_error()
                    && !l_ty.mentions_assoc_proj()
                    && !r_ty.mentions_assoc_proj()
                {
                    bag.emit(
                        Diagnostic::error(
                            "`where` equality constraints must involve an associated type",
                        )
                        .with_code("E0243")
                        .with_primary_label(
                            *span,
                            "reuse one generic parameter instead of `where T == U`",
                        ),
                    );
                }
                out.push(HirWherePredicate::Equal {
                    lhs: l_ty,
                    rhs: r_ty,
                });
            }
        }
    }
    out
}

/// A closure can promise only that several tasks may call it.
pub(super) fn resolve_function_bounds(
    ctx: &mut SemaContext,
    mid: ModuleId,
    bounds: &[ast::TraitBound],
    bag: &mut DiagnosticBag,
) -> bool {
    let mut is_send = false;
    for bound in bounds {
        match resolve_trait_path(ctx, mid, &bound.path, bag) {
            Some(def) if def == WellKnown::Send.def_id() => is_send = true,
            Some(def) => bag.emit(
                Diagnostic::error(format!(
                    "a function type cannot conform to `{}`",
                    ctx.def_name(def)
                ))
                .with_code("E0368")
                .with_primary_label(bound.span, "only `Send` can follow a function type")
                .with_help("use `any` with a trait whose method does this work"),
            ),
            None => {}
        }
    }
    is_send
}
