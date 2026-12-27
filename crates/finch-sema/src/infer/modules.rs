//! Checks every body of a package and builds the typed modules.

use std::collections::{BTreeMap, HashMap};

use finch_diagnostics::{Diagnostic, DiagnosticBag, codes};
use finch_syntax::ast::TypeDeclKind;

use super::{check_callable, check_default, check_function_body, constants};
use crate::collect::{FieldInfo, FunctionBodies, SemaContext};
use crate::hir::{
    HirEnum, HirExpr, HirField, HirGenericParam, HirImpl, HirModule, HirRecord, HirTrait,
    HirTypeAlias, HirWherePredicate,
};
use crate::ids::{DefId, ModuleId, WellKnown};

fn group_by_module(
    declarations: impl Iterator<Item = (ModuleId, DefId)>,
) -> HashMap<ModuleId, Vec<DefId>> {
    let mut groups: HashMap<ModuleId, Vec<DefId>> = HashMap::new();
    for (module, id) in declarations {
        groups.entry(module).or_default().push(id);
    }
    groups
}

/// Evaluates all constant expressions (module `let` constants, field defaults, parameter defaults)
/// and type-checks every function, method, initializer, and computed property, producing the
/// complete `BTreeMap<ModuleId, HirModule>`.
pub fn check_all_bodies(
    ctx: &mut SemaContext,
    bodies: &FunctionBodies<'_>,
    bag: &mut DiagnosticBag,
) -> BTreeMap<ModuleId, HirModule> {
    // Step 1: Check and evaluate module `let`s and the defaults of struct fields and parameters.
    let mut constants = constants::evaluate_all(ctx, bag);

    // Step 2: Pre-group declaration IDs by owning module once in O(|decls|)
    // instead of scanning every declaration map per module in O(|modules| * |decls|).
    let mut records_by_mod = group_by_module(ctx.records().map(|r| (r.module_id, r.def_id)));
    let mut enums_by_mod = group_by_module(ctx.enums.values().map(|e| (e.module_id, e.def_id)));
    let aliases = ctx.type_aliases.values();
    let mut aliases_by_mod = group_by_module(aliases.map(|a| (a.module_id, a.def_id)));
    let mut traits_by_mod = group_by_module(ctx.traits.values().map(|t| (t.module_id, t.def_id)));
    let mut impls_by_mod = group_by_module(ctx.impls.values().map(|i| (i.module_id, i.def_id)));

    // Step 3: Build typed HIR for each user module in topological order.
    let order = ctx.topo_order.clone();
    let mut hir_modules = BTreeMap::new();

    for mid in order {
        ctx.show_tests();
        let Some(scope) = ctx.modules.get(&mid).cloned() else {
            continue;
        };
        let imports = scope.names(false).imports.clone();
        let test_files = ctx.test_files_of(&scope);

        let module_lets = constants.lets.remove(&mid).unwrap_or_default();

        // Check structs, classes and actors, with their getters and field defaults.
        let mut structs = Vec::new();
        let mut classes = Vec::new();
        for id in records_by_mod.remove(&mid).unwrap_or_default() {
            let Some(record) = ctx.record(id).cloned() else {
                continue;
            };
            let self_ty = record.self_ty();
            let bounds = (&record.generics[..], &record.where_predicates[..]);
            let (list, fields) = match record.kind {
                // The defaults of a struct are constants and evaluated above.
                TypeDeclKind::Struct => {
                    let defaults = constants.fields.remove(&id).unwrap_or_default();
                    let fields = record.fields.into_iter().zip(defaults);
                    let fields = fields.map(|(f, default)| hir_field(f, default)).collect();
                    (&mut structs, fields)
                }
                TypeDeclKind::Class | TypeDeclKind::Actor => (
                    &mut classes,
                    check_class_fields(ctx, mid, bounds, record.fields, bag),
                ),
            };
            let mut computed_props = Vec::new();
            for cp in record.computed_props {
                let sig = cp.getter_signature(mid, scope.package_id, &self_ty, bounds);
                computed_props.push(check_callable(ctx, bodies, sig, None, bag));
            }
            list.push(HirRecord {
                def_id: id,
                kind: record.kind,
                module_id: mid,
                name: record.name,
                vis: record.vis,
                generics: record.generics,
                where_predicates: record.where_predicates,
                fields,
                computed_props,
                memberwise: record.memberwise,
                span: record.span,
            });
        }

        // Enums
        let enums: Vec<HirEnum> = enums_by_mod
            .remove(&mid)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| ctx.enums.get(&id))
            .map(HirEnum::from)
            .collect();

        // Type aliases
        let type_aliases: Vec<HirTypeAlias> = aliases_by_mod
            .remove(&mid)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| ctx.type_aliases.get(&id))
            .map(|ta| HirTypeAlias {
                def_id: ta.def_id,
                module_id: mid,
                name: ta.name.clone(),
                vis: ta.vis,
                generics: ta.generics.clone(),
                target: ta.target.clone(),
                span: ta.span,
            })
            .collect();

        // Traits (including checking default method bodies ONCE against trait bounds!)
        let mut traits = Vec::new();
        for t_id in traits_by_mod.remove(&mid).unwrap_or_default() {
            let Some(t) = ctx.traits.get(&t_id).cloned() else {
                continue;
            };
            let mut methods = Vec::new();
            for &mdef in &t.methods {
                let hf = check_function_body(ctx, bodies, mdef, Some(t.def_id), bag);
                methods.push(hf);
            }
            traits.push(HirTrait {
                def_id: t.def_id,
                module_id: mid,
                name: t.name,
                vis: t.vis,
                generics: t.generics,
                supertraits: t.supertraits,
                assoc_types: t
                    .assoc_types
                    .into_iter()
                    .map(|a| crate::hir::HirAssocType {
                        def_id: a.def_id,
                        name: a.name,
                        bounds: a.bounds,
                        span: a.span,
                    })
                    .collect(),
                methods,
                span: t.span,
            });
        }

        // Impls (methods + inits)
        let mut impls = Vec::new();
        for imp_id in impls_by_mod.remove(&mid).unwrap_or_default() {
            let Some(imp) = ctx.impls.get(&imp_id).cloned() else {
                continue;
            };
            let mut methods = Vec::new();
            for &idef in &imp.inits {
                let hf = check_function_body(ctx, bodies, idef, None, bag);
                methods.push(hf);
            }
            for &mdef in &imp.methods {
                let hf = check_function_body(ctx, bodies, mdef, imp.trait_def, bag);
                methods.push(hf);
            }
            impls.push(HirImpl {
                def_id: imp.def_id,
                module_id: mid,
                generics: imp.generics,
                trait_def: imp.trait_def,
                target_ty: imp.target_ty,
                where_predicates: imp.where_predicates,
                methods,
                is_synthesized: imp.is_synthesized,
                span: imp.span,
            });
        }

        // Free functions (skip compiler-seeded intrinsics without Finch bodies)
        let mut functions = Vec::new();
        let mut fn_ids: Vec<DefId> = scope.funcs_by_base.values().flatten().copied().collect();
        fn_ids.extend_from_slice(&scope.test_cases);
        fn_ids.sort();
        fn_ids.dedup();
        for fdef in fn_ids {
            if fdef.raw() < WellKnown::FIRST_USER_DEF
                || ctx.funcs.get(&fdef).is_some_and(|f| !f.has_body)
            {
                continue;
            }
            functions.push(check_function_body(ctx, bodies, fdef, None, bag));
        }
        ctx.show_tests();

        let consulted: Vec<String> = ctx
            .modules
            .get(&mid)
            .map(|m| {
                let mut v: Vec<String> = m.consulted_prelude.iter().cloned().collect();
                v.sort();
                v
            })
            .unwrap_or_default();

        hir_modules.insert(
            mid,
            HirModule {
                id: mid,
                files: scope.files,
                package_id: scope.package_id,
                name: scope.name,
                imports,
                test_imports: scope.test_imports,
                test_files,
                import_uses: ctx.modules[&mid].import_references(),
                structs,
                classes,
                enums,
                traits,
                type_aliases,
                impls,
                functions,
                module_lets,
                consulted_prelude_names: consulted,
            },
        );
    }

    let classes = hir_modules.values().flat_map(|m| &m.classes);
    constants::classes::check(ctx, classes, bag);
    hir_modules
}

/// The default of a class field runs for each new object, so any expression
/// is allowed. Those of structs are constants and were checked with them.
fn check_class_fields(
    ctx: &mut SemaContext,
    mid: ModuleId,
    bounds: (&[HirGenericParam], &[HirWherePredicate]),
    fields: Vec<FieldInfo>,
    bag: &mut DiagnosticBag,
) -> Vec<HirField> {
    fields
        .into_iter()
        .map(|f| {
            let default_expr = f
                .default_expr
                .as_ref()
                .map(|e| check_default(ctx, mid, bounds, (e, &f.ty), bag));
            if f.ty.is_noncopyable()
                && let Some(default) = &default_expr
                && !crate::noncopyable::fresh_storage(default)
            {
                bag.emit(
                    Diagnostic::error(format!(
                        "cannot copy storage into the default of field `{}`",
                        f.name
                    ))
                    .with_code(codes::E0442)
                    .with_primary_label(default.span, "this field must have its own storage")
                    .with_help(
                        "construct fresh storage here, or move an owned local at initialization",
                    ),
                );
            }
            hir_field(f, default_expr)
        })
        .collect()
}

fn hir_field(f: FieldInfo, default_expr: Option<HirExpr>) -> HirField {
    HirField {
        has_default: f.has_default(),
        index: f.index,
        name: f.name,
        vis: f.vis,
        is_var: f.is_var,
        is_weak: f.is_weak,
        ty: f.ty,
        default_const: f.default_const,
        default_expr,
        span: f.span,
    }
}
