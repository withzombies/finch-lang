//! Visibility leak checks across public declarations.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};

use super::SemaContext;
use crate::hir::{FuncKind, Vis};
use crate::ids::{DefId, ModuleId, WellKnown};
use crate::ty::Ty;

/// Whether the program declares `def_id` and other modules can name it. The
/// standard library and other packages are checked where they are built.
fn is_exported_user_def(ctx: &SemaContext, def_id: DefId, module_id: ModuleId, vis: Vis) -> bool {
    def_id.raw() >= WellKnown::FIRST_USER_DEF
        && !ctx.external_module_ids.contains(&module_id)
        && vis.is_pub()
}

/// Checks that public signatures do not expose module-private nominal types (`guide/src/modules-and-workspaces.md#directory-as-module-and-pub-visibility`).
pub(super) fn check_visibility_leaks(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    // Public functions & methods
    for f in ctx.funcs.values() {
        // Only check user-declared public methods/functions
        if !is_exported_user_def(ctx, f.def_id, f.module_id, f.vis)
            || !matches!(
                f.kind,
                FuncKind::Free | FuncKind::InherentMethod | FuncKind::StaticMethod | FuncKind::Init
            )
        {
            continue;
        }
        // If method on a private type, skip (the type itself isn't exported)
        if let Some(odef) = f.owner_def
            && ctx.defs.get(&odef).is_some_and(|d| !d.vis.is_pub())
        {
            continue;
        }
        for p in &f.params {
            check_ty_not_private(ctx, &p.ty, f.module_id, p.span, &f.name, bag);
        }
        check_ty_not_private(ctx, &f.ret_ty, f.module_id, f.span, &f.name, bag);
    }

    // Public fields & computed properties of a public struct, class or actor
    let structs = ctx.structs.values().map(|s| (s.def_id, s.module_id, s.vis));
    let classes = ctx.classes.values().map(|c| (c.def_id, c.module_id, c.vis));
    for (def_id, module_id, vis) in structs.chain(classes) {
        if !is_exported_user_def(ctx, def_id, module_id, vis) {
            continue;
        }
        for field in ctx.stored_fields(def_id) {
            if field.vis.is_pub() {
                check_ty_not_private(ctx, &field.ty, module_id, field.span, &field.name, bag);
            }
        }
        for cp in ctx.computed_properties(def_id) {
            if cp.vis.is_pub() {
                check_ty_not_private(ctx, &cp.ty, module_id, cp.span, &cp.name, bag);
            }
        }
    }

    // Public enum payloads
    for e in ctx.enums.values() {
        if !is_exported_user_def(ctx, e.def_id, e.module_id, e.vis) {
            continue;
        }
        for c in &e.cases {
            for p in &c.payload {
                check_ty_not_private(ctx, p, e.module_id, c.span, &c.name, bag);
            }
        }
    }

    // Public type aliases
    for ta in ctx.type_aliases.values() {
        if is_exported_user_def(ctx, ta.def_id, ta.module_id, ta.vis) {
            check_ty_not_private(ctx, &ta.target, ta.module_id, ta.span, &ta.name, bag);
        }
    }

    // Public trait method signatures
    for tr in ctx.traits.values() {
        if !is_exported_user_def(ctx, tr.def_id, tr.module_id, tr.vis) {
            continue;
        }
        for &mid in &tr.methods {
            let Some(m) = ctx.funcs.get(&mid) else {
                continue;
            };
            for p in &m.params {
                check_ty_not_private(ctx, &p.ty, tr.module_id, p.span, &m.name, bag);
            }
            check_ty_not_private(ctx, &m.ret_ty, tr.module_id, m.span, &m.name, bag);
        }
    }

    // Public module `let` and `static let` constants with explicit type annotations
    // (unannotated `pub let` / `pub static let` bindings are checked once their
    // initializer type is inferred).
    for ml in ctx.module_lets.values() {
        if !is_exported_user_def(ctx, ml.def_id, ml.module_id, ml.vis) {
            continue;
        }
        if let Some(owner) = ml.owner
            && ctx
                .defs
                .get(&owner.nominal)
                .is_some_and(|d| !d.vis.is_pub())
        {
            continue;
        }
        if let Some(ty) = &ml.annotated_ty {
            check_ty_not_private(ctx, ty, ml.module_id, ml.span, &ml.name, bag);
        }
    }
}

/// Report each private type or trait of `decl_mod` that `ty` names anywhere,
/// for the public declaration `decl_name` at `span`.
pub(crate) fn check_ty_not_private(
    ctx: &SemaContext,
    ty: &Ty,
    decl_mod: ModuleId,
    span: Span,
    decl_name: &str,
    bag: &mut DiagnosticBag,
) {
    let mut check = |kind: &str, def: &DefId| {
        if let Some(info) = ctx.defs.get(def)
            && info.module_id == decl_mod
            && !info.vis.is_pub()
        {
            let name = &info.name;
            bag.emit(
                Diagnostic::error(format!(
                    "public declaration `{decl_name}` exposes private {kind} `{name}`"
                ))
                .with_code(codes::E0229)
                .with_primary_label(span, format!("exposes private {kind} `{name}`"))
                .with_secondary_label(info.span, "declared private here"),
            );
        }
    };
    ty.visit_components(|part| match part {
        Ty::Struct { def, .. } | Ty::Class { def, .. } | Ty::Enum { def, .. } => check("type", def),
        Ty::AssocProj { trait_def, .. } => check("trait", trait_def),
        Ty::Existential { traits, .. } => traits.iter().for_each(|def| check("trait", def)),
        _ => {}
    });
}
