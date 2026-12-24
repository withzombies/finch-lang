//! Visibility leak checks across public declarations.

use super::*;

/// Checks that public signatures do not expose module-private nominal types (`guide/src/modules-and-workspaces.md#directory-as-module-and-pub-visibility`).
pub(super) fn check_visibility_leaks(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    // Public functions & methods
    for f in ctx.funcs.values() {
        if f.def_id.raw() < WellKnown::FIRST_USER_DEF
            || ctx.external_module_ids.contains(&f.module_id)
            || !f.vis.is_pub()
            || f.kind == FuncKind::SynthesizedInit
            || f.kind == FuncKind::SynthesizedCopy
        {
            continue;
        }
        // Only check user-declared public methods/functions
        if matches!(
            f.kind,
            FuncKind::Free | FuncKind::InherentMethod | FuncKind::StaticMethod | FuncKind::Init
        ) {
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
    }

    // Public struct fields & computed properties
    for s in ctx.structs.values() {
        if s.def_id.raw() < WellKnown::FIRST_USER_DEF
            || ctx.external_module_ids.contains(&s.module_id)
            || !s.vis.is_pub()
        {
            continue;
        }
        for field in &s.fields {
            if field.vis.is_pub() {
                check_ty_not_private(ctx, &field.ty, s.module_id, field.span, &field.name, bag);
            }
        }
        for cp in &s.computed_props {
            if cp.vis.is_pub() {
                check_ty_not_private(ctx, &cp.ty, s.module_id, cp.span, &cp.name, bag);
            }
        }
    }

    // Public class/actor fields & computed properties
    for c in ctx.classes.values() {
        if c.def_id.raw() < WellKnown::FIRST_USER_DEF
            || ctx.external_module_ids.contains(&c.module_id)
            || !c.vis.is_pub()
        {
            continue;
        }
        for field in &c.fields {
            if field.vis.is_pub() {
                check_ty_not_private(ctx, &field.ty, c.module_id, field.span, &field.name, bag);
            }
        }
        for cp in &c.computed_props {
            if cp.vis.is_pub() {
                check_ty_not_private(ctx, &cp.ty, c.module_id, cp.span, &cp.name, bag);
            }
        }
    }

    // Public enum payloads
    for e in ctx.enums.values() {
        if e.def_id.raw() < WellKnown::FIRST_USER_DEF
            || ctx.external_module_ids.contains(&e.module_id)
            || !e.vis.is_pub()
        {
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
        if ta.def_id.raw() < WellKnown::FIRST_USER_DEF
            || ctx.external_module_ids.contains(&ta.module_id)
            || !ta.vis.is_pub()
        {
            continue;
        }
        check_ty_not_private(ctx, &ta.target, ta.module_id, ta.span, &ta.name, bag);
    }

    // Public trait method signatures
    for tr in ctx.traits.values() {
        if tr.def_id.raw() < WellKnown::FIRST_USER_DEF
            || ctx.external_module_ids.contains(&tr.module_id)
            || !tr.vis.is_pub()
        {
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
        if ml.def_id.raw() < WellKnown::FIRST_USER_DEF
            || ctx.external_module_ids.contains(&ml.module_id)
            || !ml.vis.is_pub()
        {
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

pub(crate) fn check_ty_not_private(
    ctx: &SemaContext,
    ty: &Ty,
    decl_mod: ModuleId,
    span: Span,
    decl_name: &str,
    bag: &mut DiagnosticBag,
) {
    match ty {
        Ty::Struct { def, args } | Ty::Class { def, args } | Ty::Enum { def, args } => {
            if let Some(info) = ctx.defs.get(def)
                && info.module_id == decl_mod
                && !info.vis.is_pub()
            {
                bag.emit(
                    Diagnostic::error(format!(
                        "public declaration `{decl_name}` exposes private type `{}`",
                        info.name
                    ))
                    .with_code("E0229")
                    .with_primary_label(span, format!("exposes private type `{}`", info.name))
                    .with_secondary_label(info.span, "declared private here"),
                );
            }
            for a in args {
                check_ty_not_private(ctx, a, decl_mod, span, decl_name, bag);
            }
        }
        Ty::Opaque { args, .. } => {
            for a in args {
                check_ty_not_private(ctx, a, decl_mod, span, decl_name, bag);
            }
        }
        Ty::Array(inner) | Ty::Set(inner) | Ty::Optional(inner) => {
            check_ty_not_private(ctx, inner, decl_mod, span, decl_name, bag);
        }
        Ty::Dict(k, v) => {
            check_ty_not_private(ctx, k, decl_mod, span, decl_name, bag);
            check_ty_not_private(ctx, v, decl_mod, span, decl_name, bag);
        }
        Ty::Result { ok, err } => {
            check_ty_not_private(ctx, ok, decl_mod, span, decl_name, bag);
            check_ty_not_private(ctx, err, decl_mod, span, decl_name, bag);
        }
        Ty::Tuple(fields) => {
            for f in fields {
                check_ty_not_private(ctx, &f.ty, decl_mod, span, decl_name, bag);
            }
        }
        Ty::Fn { params, ret, .. } => {
            for p in params {
                check_ty_not_private(ctx, p, decl_mod, span, decl_name, bag);
            }
            check_ty_not_private(ctx, ret, decl_mod, span, decl_name, bag);
        }
        Ty::AssocProj {
            base, trait_def, ..
        } => {
            if let Some(info) = ctx.defs.get(trait_def)
                && info.module_id == decl_mod
                && !info.vis.is_pub()
            {
                bag.emit(
                    Diagnostic::error(format!(
                        "public declaration `{decl_name}` exposes private trait `{}`",
                        info.name
                    ))
                    .with_code("E0229")
                    .with_primary_label(span, format!("exposes private trait `{}`", info.name))
                    .with_secondary_label(info.span, "declared private here"),
                );
            }
            check_ty_not_private(ctx, base, decl_mod, span, decl_name, bag);
        }
        Ty::Existential { traits, .. } => {
            for t in traits {
                if let Some(info) = ctx.defs.get(t)
                    && info.module_id == decl_mod
                    && !info.vis.is_pub()
                {
                    bag.emit(
                        Diagnostic::error(format!(
                            "public declaration `{decl_name}` exposes private trait `{}`",
                            info.name
                        ))
                        .with_code("E0229")
                        .with_primary_label(span, format!("exposes private trait `{}`", info.name)),
                    );
                }
            }
        }
        _ => {}
    }
}
