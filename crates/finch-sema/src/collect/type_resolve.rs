//! Type expression, path, generic parameter, and `where`-clause resolution.

use std::collections::HashMap;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};
use finch_syntax::ast::{
    self, GenericParam, Path, TypeExpr, TypeKind, WhereClause, WherePredicate,
};

use super::test_files::ModuleNames;
use super::{DefKind, SemaContext};
use crate::hints;
use crate::hir::{HirGenericParam, HirWherePredicate, bind_generics};
use crate::ids::{DefId, ModuleId, TypeParamId, WellKnown};
use crate::ty::{BuiltinType, TupleFieldTy, Ty, TypeNames};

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
                    .with_code(codes::E0211)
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
                .with_code(codes::E0212)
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
    let (last, prefix) = path.segments.split_last()?;
    let module = ast::dotted(prefix);
    let found = if prefix.is_empty() {
        lookup_bare_type(ctx, mid, &last.name, path.span, path.span, bag)
    } else {
        lookup_qualified_type(ctx, mid, &module, &last.name, last.span, path.span, bag)
    };
    match found {
        Ok(Some(def)) => Some(def),
        Ok(None) => {
            report_missing_type(ctx, mid, &module, last, path.span, bag);
            None
        }
        Err(Reported) => None,
    }
}

/// The user already knows why there is no result.
pub(crate) struct Reported;

/// Where a bare type name was found. The caller decides what to record and
/// what to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeLookup {
    /// Declared in the module itself.
    Module(DefId),
    /// Declared in the prelude, where every type is public.
    Prelude(DefId),
    /// Public in exactly one imported standard module.
    StdImport(DefId),
    /// Public in several imported standard modules, with their names.
    Ambiguous(Vec<(String, DefId)>),
    None,
}

impl SemaContext {
    /// The type that a bare `name` means in `mid`: one of the module, of the
    /// prelude or of an imported standard module, in that order.
    pub fn lookup_unqualified_type(&self, mid: ModuleId, name: &str) -> TypeLookup {
        match self.modules.get(&mid) {
            Some(scope) => self.lookup_unqualified_type_among(mid, scope, name),
            None => TypeLookup::None,
        }
    }

    /// The same lookup over one view of the names of `mid`, which an editor
    /// narrows to the names that ordinary code can see.
    pub fn lookup_unqualified_type_among(
        &self,
        mid: ModuleId,
        names: &ModuleNames,
        name: &str,
    ) -> TypeLookup {
        if let Some(&id) = names.types.get(name) {
            return TypeLookup::Module(id);
        }
        let prelude = self.modules.get(&ModuleId::PRELUDE);
        if let Some(&id) = prelude.and_then(|m| m.types.get(name)) {
            return TypeLookup::Prelude(id);
        }
        match self.imported_std_type(mid, &names.imports, name) {
            Ok(Some(id)) => TypeLookup::StdImport(id),
            Ok(None) => TypeLookup::None,
            Err(matches) => TypeLookup::Ambiguous(matches),
        }
    }
}

/// The type that a bare `name` means in `mid`: one of the module, of the
/// prelude or of an imported standard module. Errors point `at` the name.
/// The whole `used` path credits the import.
fn lookup_bare_type(
    ctx: &mut SemaContext,
    mid: ModuleId,
    name: &str,
    at: Span,
    used: Span,
    bag: &mut DiagnosticBag,
) -> Result<Option<DefId>, Reported> {
    match ctx.lookup_unqualified_type(mid, name) {
        TypeLookup::Module(id) => Ok(Some(id)),
        TypeLookup::Prelude(id) => {
            if let Some(m) = ctx.modules.get_mut(&mid) {
                m.consulted_prelude.insert(name.to_owned());
            }
            Ok(Some(id))
        }
        TypeLookup::StdImport(id) => {
            ctx.note_imported_type(mid, id, used);
            Ok(Some(id))
        }
        TypeLookup::None => Ok(None),
        TypeLookup::Ambiguous(matches) => {
            let quals: Vec<String> = matches
                .iter()
                .map(|(m, _)| format!("`{m}.{name}`"))
                .collect();
            bag.emit(
                Diagnostic::error(format!(
                    "ambiguous type `{name}`: imported from multiple standard modules ({})",
                    quals.join(", ")
                ))
                .with_code(codes::E0213)
                .with_primary_label(at, "ambiguous type name")
                .with_help(format!("qualify the type as {}", quals.join(" or "))),
            );
            Err(Reported)
        }
    }
}

/// The module that `prefix` names in `mid`: an import, by the name after its
/// last dot or by its full name.
fn imported_module(ctx: &SemaContext, mid: ModuleId, prefix: &str) -> Option<ModuleId> {
    let scope = ctx.modules.get(&mid)?;
    scope.imported_names.get(prefix).copied().or_else(|| {
        let named = ctx.module_by_name.get(prefix).copied();
        named.filter(|target| scope.imports.contains(target))
    })
}

/// The type `name` of the imported module `prefix`, which another module can
/// name only if it is `pub`. `None` if there is no such module or type.
fn lookup_qualified_type(
    ctx: &mut SemaContext,
    mid: ModuleId,
    prefix: &str,
    name: &str,
    at: Span,
    used: Span,
    bag: &mut DiagnosticBag,
) -> Result<Option<DefId>, Reported> {
    let Some(target) = imported_module(ctx, mid, prefix) else {
        return Ok(None);
    };
    let Some(&id) = ctx.modules.get(&target).and_then(|m| m.types.get(name)) else {
        return Ok(None);
    };
    ctx.note_import(mid, target, used);
    if !ctx.can_see(ctx.defs[&id].vis, target, mid) {
        bag.emit(
            Diagnostic::error(format!("type `{name}` is private to module `{prefix}`"))
                .with_code(codes::E0216)
                .with_primary_label(at, "private type cannot be accessed here")
                .with_secondary_label(ctx.defs[&id].span, "declared private here"),
        );
        return Err(Reported);
    }
    Ok(Some(id))
}

/// Say why `name`, or `prefix.name` if `prefix` is not empty, gives no type
/// after both lookups found none.
fn report_missing_type(
    ctx: &mut SemaContext,
    mid: ModuleId,
    prefix: &str,
    name: &ast::Ident,
    span: Span,
    bag: &mut DiagnosticBag,
) {
    if prefix.is_empty() {
        let name = &name.name;
        if let Some(diag) = ctx
            .test_file_item_error(mid, name, span)
            .or_else(|| ctx.test_std_item_error(mid, name, span, true))
        {
            bag.emit(diag);
            return;
        }
        let mut diag = Diagnostic::error(format!("cannot find type `{name}` in this scope"))
            .with_code(codes::E0213)
            .with_primary_label(span, "not found in scope");
        if let Some(hint) = hints::type_name(name) {
            diag = diag.with_help(hint);
        } else if let Some(mod_name) = crate::resolve::stdlib_import_suggestion(ctx, name, true) {
            diag = diag.with_help(format!(
                "add `import {mod_name}` and use `{mod_name}.{name}`"
            ));
        }
        bag.emit(diag);
        return;
    }

    let Some(target) = imported_module(ctx, mid, prefix) else {
        if let Some(diag) = ctx.test_import_error(mid, prefix, span) {
            bag.emit(diag);
        } else if crate::module_loader::stdlib_module_id(prefix).is_some() {
            bag.emit(
                Diagnostic::error(format!("module `{prefix}` is not imported"))
                    .with_code(codes::E0214)
                    .with_primary_label(span, format!("use of unimported module `{prefix}`"))
                    .with_help(format!("add `import {prefix}` at the top of this file")),
            );
        } else {
            bag.emit(
                Diagnostic::error(format!("cannot find module `{prefix}`"))
                    .with_code(codes::E0214)
                    .with_primary_label(span, "unknown module qualifier"),
            );
        }
        return;
    };

    ctx.note_import(mid, target, span);
    let error = ctx.test_file_item_error(target, &name.name, name.span);
    bag.emit(error.unwrap_or_else(|| {
        Diagnostic::error(format!("module `{prefix}` has no type `{}`", name.name))
            .with_code(codes::E0215)
            .with_primary_label(name.span, "not found in module")
    }));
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

/// The name of a type, a free function, a generic parameter or an imported
/// module. Lookup finds the built-in types first, so nothing could use a
/// declaration with such a name, or it would hide `Int.max`.
pub(super) fn refuse_builtin_name(ident: &ast::Ident, bag: &mut DiagnosticBag) {
    let name = &ident.name;
    if BuiltinType::from_name(name).is_none() {
        return;
    }
    bag.emit(
        Diagnostic::error(format!(
            "`{name}` is a built-in type, and nothing else can have its name"
        ))
        .with_code(codes::E0209)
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
        Some(supplied.iter().map(|p| p.name.clone()).collect())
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
    .with_code(codes::E0367)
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
        && let Some(builtin) = BuiltinType::from_name(first_name)
    {
        if !check_written_arity(first, builtin.params(), bag) {
            return Ty::Error;
        }
        let args = (first.args.iter()).map(|arg| resolve_type_expr(ctx, scope, arg, bag));
        return builtin.instantiate(args, self_ty);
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
        && tinfo.assoc_type(first_name).is_some()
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
    let dotted = |prefix: &[ast::TypePathSegment]| {
        let names: Vec<_> = prefix.iter().map(|s| s.name.name.as_str()).collect();
        names.join(".")
    };
    let mut resolved_def: Option<(DefId, usize)> = None;
    for split in (1..=segments.len()).rev() {
        let Some((last, prefix)) = segments[..split].split_last() else {
            continue;
        };
        let name = &last.name.name;
        let found = if prefix.is_empty() {
            lookup_bare_type(ctx, mid, name, last.span, span, bag)
        } else {
            lookup_qualified_type(ctx, mid, &dotted(prefix), name, last.span, span, bag)
        };
        match found {
            Ok(Some(id)) => {
                resolved_def = Some((id, split));
                break;
            }
            Ok(None) => {}
            Err(Reported) => return Ty::Error,
        }
    }

    let Some((def_id, consumed)) = resolved_def else {
        if let Some((last, prefix)) = segments.split_last() {
            report_missing_type(ctx, mid, &dotted(prefix), &last.name, span, bag);
        }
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
        return crate::traits::item_projection(crate::traits::iter_projection(base));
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
                && let Some(ainfo) = tinfo.assoc_type(prev_assoc)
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
                    if tinfo.assoc_type(assoc_name).is_some() {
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
            .with_code(codes::E0240)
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
            .with_code(codes::E0241)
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
                .is_some_and(|info| info.assoc_type(assoc_name).is_some())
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
        DefKind::Enum if def_id == WellKnown::Never.def_id() => Ty::Never,
        DefKind::Enum => {
            // `T?` and `Result<T, E>` keep their representation when the
            // caller has reported a wrong number of arguments.
            let mut args = args;
            if def_id == WellKnown::Optional.def_id() {
                args.resize(1, Ty::Error);
            } else if def_id == WellKnown::Result.def_id() {
                args.resize(2, Ty::Error);
            }
            crate::infer::enum_type(def_id, args)
        }
        DefKind::Opaque => {
            check_atomic_argument(def_id, &args, span, bag);
            Ty::Opaque { def: def_id, args }
        }
        DefKind::TypeAlias => {
            if let Some(ta) = ctx.type_aliases.get(&def_id) {
                let subst = bind_generics(&ta.generics, &args);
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
                .with_code(codes::E0217)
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
                .with_code(codes::E0371)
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
                        .with_code(codes::E0242)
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
                        .with_code(codes::E0243)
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
                .with_code(codes::E0368)
                .with_primary_label(bound.span, "only `Send` can follow a function type")
                .with_help("use `any` with a trait whose method does this work"),
            ),
            None => {}
        }
    }
    is_send
}
