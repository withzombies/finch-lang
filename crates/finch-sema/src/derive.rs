//! Compiler synthesis for `: Encode`, `: Decode`, `: Debug`, `: Equatable`,
//! and `: Hashable` on concrete `struct` and `enum` declarations (`guide/src/json-and-rust-interop.md#synthesizing-encode-decode-and-debug`).
//!
//! Synthesized `impl` blocks are inserted **before** coherence checking so
//! duplicate synthesized + handwritten conformances are diagnosed uniformly.

use std::collections::{HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::collect::{
    DefKind, EnumInfo, FieldInfo, FuncSig, ImplInfo, ParamSig, SemaContext, StructInfo,
    resolve_trait_path,
};
use crate::hir::{FuncKind, HirGenericParam, Vis};
use crate::ids::{CallableKey, DefId, ModuleId, PackageId, WellKnown};
use crate::ty::Ty;

/// Metadata about a synthesized conformance so we can validate field-level
/// conformances once coherence checking finishes.
#[derive(Debug, Clone)]
pub struct PendingSynthesisCheck {
    pub owner_def: DefId,
    pub trait_def: DefId,
    pub trait_span: Span,
    pub is_enum: bool,
}

/// Expands all `: Trait1, Trait2` synthesis lists on structs, classes, and enums
/// into typed `ImplInfo` entries BEFORE coherence checking (`guide/src/stdlib/codecs.md#compiler-synthesis--encode-decode-debug`).
pub fn expand_synthesized_traits(
    ctx: &mut SemaContext,
    bag: &mut DiagnosticBag,
) -> Vec<PendingSynthesisCheck> {
    let mut pending = Vec::new();

    // 1. Structs
    let struct_ids: Vec<DefId> = ctx.structs.keys().copied().collect();
    for sid in struct_ids {
        let s = ctx.structs[&sid].clone();
        if s.synthesized_trait_paths.is_empty() {
            continue;
        }
        let target_ty = Ty::Struct {
            def: sid,
            args: s
                .generics
                .iter()
                .map(|g| Ty::Param {
                    id: g.id,
                    name: g.name.clone(),
                })
                .collect(),
        };
        let mut seen: HashMap<DefId, Span> = HashMap::new();
        for path in &s.synthesized_trait_paths {
            let Some(tdef) = resolve_trait_path(ctx, s.module_id, path, bag) else {
                continue;
            };
            if let Some(&prev_span) = seen.get(&tdef) {
                bag.emit(
                    Diagnostic::error(format!(
                        "duplicate synthesized trait `{}` on `{}`",
                        ctx.def_name(tdef),
                        s.name
                    ))
                    .with_code("E0250")
                    .with_primary_label(path.span, "listed more than once")
                    .with_secondary_label(prev_span, "first listed here"),
                );
                continue;
            }
            seen.insert(tdef, path.span);

            let Some(wk) = WellKnown::from_def_id(tdef).filter(|w| w.is_synthesizable_trait())
            else {
                bag.emit(
                    Diagnostic::error(format!(
                        "trait `{}` does not support compiler synthesis on `{}`",
                        ctx.def_name(tdef),
                        s.name
                    ))
                    .with_code("E0251")
                    .with_primary_label(
                        path.span,
                        format!(
                            "no synthesis rule for `{}`; write `impl {} for {}` explicitly",
                            ctx.def_name(tdef),
                            ctx.def_name(tdef),
                            s.name
                        ),
                    ),
                );
                continue;
            };

            // Enforce `Decode` record eligibility (`guide/src/stdlib/codecs.md#synthesis--decoding-rules`).
            if wk == WellKnown::Decode && !check_decode_eligibility(ctx, &s, path.span, bag) {
                continue;
            }

            insert_synthesized_impl(
                ctx,
                s.module_id,
                s.package_id,
                sid,
                target_ty.clone(),
                s.generics.clone(),
                wk,
                path.span,
            );
            pending.push(PendingSynthesisCheck {
                owner_def: sid,
                trait_def: tdef,
                trait_span: path.span,
                is_enum: false,
            });
        }
    }

    // 2. Enums
    let enum_ids: Vec<DefId> = ctx.enums.keys().copied().collect();
    for eid in enum_ids {
        let mut e = ctx.enums[&eid].clone();
        if e.synthesized_trait_paths.is_empty() {
            continue;
        }
        let target_ty = Ty::Enum {
            def: eid,
            args: e
                .generics
                .iter()
                .map(|g| Ty::Param {
                    id: g.id,
                    name: g.name.clone(),
                })
                .collect(),
        };
        let mut seen: HashMap<DefId, Span> = HashMap::new();
        for path in &e.synthesized_trait_paths.clone() {
            let Some(tdef) = resolve_trait_path(ctx, e.module_id, path, bag) else {
                continue;
            };
            if let Some(&prev_span) = seen.get(&tdef) {
                bag.emit(
                    Diagnostic::error(format!(
                        "duplicate synthesized trait `{}` on `{}`",
                        ctx.def_name(tdef),
                        e.name
                    ))
                    .with_code("E0250")
                    .with_primary_label(path.span, "listed more than once")
                    .with_secondary_label(prev_span, "first listed here"),
                );
                continue;
            }
            seen.insert(tdef, path.span);

            let Some(wk) = WellKnown::from_def_id(tdef).filter(|w| w.is_synthesizable_trait())
            else {
                bag.emit(
                    Diagnostic::error(format!(
                        "trait `{}` does not support compiler synthesis on `{}`",
                        ctx.def_name(tdef),
                        e.name
                    ))
                    .with_code("E0251")
                    .with_primary_label(
                        path.span,
                        format!(
                            "no synthesis rule for `{}`; write `impl {} for {}` explicitly",
                            ctx.def_name(tdef),
                            ctx.def_name(tdef),
                            e.name
                        ),
                    ),
                );
                continue;
            };

            if matches!(wk, WellKnown::Encode | WellKnown::Decode) {
                derive_case_records(ctx, &mut e, wk, path.span);
            }
            insert_synthesized_impl(
                ctx,
                e.module_id,
                e.package_id,
                eid,
                target_ty.clone(),
                e.generics.clone(),
                wk,
                path.span,
            );
            pending.push(PendingSynthesisCheck {
                owner_def: eid,
                trait_def: tdef,
                trait_span: path.span,
                is_enum: true,
            });
        }
        ctx.enums.insert(eid, e);
    }

    // 3. Classes: reject synthesis requests on classes (`guide/src/json-and-rust-interop.md#synthesizing-encode-decode-and-debug`).
    let class_ids: Vec<DefId> = ctx.classes.keys().copied().collect();
    for cid in class_ids {
        let c = ctx.classes[&cid].clone();
        for path in &c.synthesized_trait_paths {
            bag.emit(
                Diagnostic::error(format!(
                    "compiler synthesis is only supported on `struct` and `enum`, not class `{}`",
                    c.name
                ))
                .with_code("E0252")
                .with_primary_label(path.span, "write an explicit `impl` for a class"),
            );
        }
    }

    pending
}

/// Checks `Decode` record eligibility (`guide/src/stdlib/codecs.md#synthesis--decoding-rules`):
/// - Must have a synthesized memberwise initializer (no explicit `init`).
/// - Every stored field must be visible at the struct's visibility level
///   (for `pub struct`, every stored field must be `pub` even if it has a default!).
fn check_decode_eligibility(
    ctx: &SemaContext,
    s: &crate::collect::StructInfo,
    trait_span: Span,
    bag: &mut DiagnosticBag,
) -> bool {
    if s.has_explicit_init {
        bag.emit(
            Diagnostic::error(format!(
                "cannot synthesize `Decode` for `{}` because an explicit initializer suppresses memberwise construction",
                s.name
            ))
            .with_code("E0253")
            .with_primary_label(trait_span, "synthesized `Decode` requires memberwise construction")
            .with_help("use a separate input struct or write a handwritten `impl Decode` calling a validating factory"),
        );
        return false;
    }

    if s.vis.is_pub() {
        let private_fields: Vec<&crate::collect::FieldInfo> =
            s.fields.iter().filter(|f| !f.vis.is_pub()).collect();
        if !private_fields.is_empty() {
            let pub_labels: Vec<String> = s
                .fields
                .iter()
                .filter(|f| f.vis.is_pub())
                .map(|f| format!("{}:", f.name))
                .collect();
            let ctor_sig = format!("{}({})", s.name, pub_labels.join(""));
            let first = private_fields[0];
            bag.emit(
                Diagnostic::error(format!(
                    "cannot synthesize `Decode` for public struct `{}` because private field `{}` is not part of its public initializer `{ctor_sig}`",
                    s.name, first.name
                ))
                .with_code("E0254")
                .with_primary_label(trait_span, "cannot synthesize `Decode` with private stored fields")
                .with_secondary_label(
                    first.span,
                    format!("`{ctor_sig}` has no `{}:` argument", first.name),
                )
                .with_help("use a separate input record or write a handwritten `impl Decode`"),
            );
            let _ = ctx;
            return false;
        }
    }

    true
}

/// A payload is an ordinary nested record to every codec. Keep its identity
/// out of module name lookup and share it between Encode and Decode.
/// The enum's synthesis check already validates all payload types.
fn derive_case_records(ctx: &mut SemaContext, e: &mut EnumInfo, wk: WellKnown, span: Span) {
    for case in &mut e.cases {
        if case.payload.is_empty() {
            continue;
        }
        let def = *case.data_record.get_or_insert_with(|| {
            let def = ctx.def_gen.next_id();
            let name = format!("{}${}", e.name, case.name);
            ctx.register_def(
                def,
                e.module_id,
                e.package_id,
                &name,
                Vis::Private,
                DefKind::Struct,
                case.span,
            );
            let fields = case
                .payload
                .iter()
                .enumerate()
                .map(|(index, ty)| FieldInfo {
                    index,
                    name: case
                        .labels
                        .get(index)
                        .cloned()
                        .flatten()
                        .unwrap_or_else(|| format!("_{index}")),
                    ty: ty.clone(),
                    vis: Vis::Private,
                    is_var: false,
                    is_weak: false,
                    default_expr: None,
                    default_const: None,
                    span: case.span,
                })
                .collect();
            ctx.structs.insert(
                def,
                StructInfo {
                    def_id: def,
                    module_id: e.module_id,
                    package_id: e.package_id,
                    name,
                    vis: Vis::Private,
                    generics: e.generics.clone(),
                    fields,
                    computed_props: vec![],
                    synthesized_trait_paths: vec![],
                    synthesized_ops: None,
                    has_explicit_init: false,
                    span: case.span,
                },
            );
            def
        });
        let target = Ty::Struct {
            def,
            args: crate::collect::generic_args(&e.generics),
        };
        insert_synthesized_impl(
            ctx,
            e.module_id,
            e.package_id,
            def,
            target,
            e.generics.clone(),
            wk,
            span,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_synthesized_impl(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    owner_def: DefId,
    target_ty: Ty,
    generics: Vec<HirGenericParam>,
    wk: WellKnown,
    span: Span,
) {
    let trait_def = wk.def_id();
    let impl_def = ctx.def_gen.next_id();
    let mut methods = Vec::new();

    let trait_method_ids = ctx
        .traits
        .get(&trait_def)
        .map(|t| t.methods.clone())
        .unwrap_or_default();

    for req_id in trait_method_ids {
        let req = ctx.funcs[&req_id].clone();
        let mdef = ctx.def_gen.next_id();
        ctx.register_def(
            mdef,
            mid,
            pkg_id,
            &req.name,
            Vis::Pub,
            DefKind::TraitImplMethod,
            span,
        );
        let subst = HashMap::new();
        let params: Vec<ParamSig> = req
            .params
            .iter()
            .map(|p| ParamSig {
                ext_label: p.ext_label.clone(),
                int_name: p.int_name.clone(),
                ty: p.ty.substitute(&subst, Some(&target_ty)),
                is_sending: p.is_sending,
                is_variadic: p.is_variadic,
                default_expr: None,
                default_const: None,
                span,
            })
            .collect();
        let ret_ty = req.ret_ty.substitute(&subst, Some(&target_ty));
        let key = CallableKey::new(
            &req.name,
            params.iter().map(|p| p.ext_label.clone()).collect(),
        );
        ctx.funcs.insert(
            mdef,
            FuncSig {
                def_id: mdef,
                module_id: mid,
                package_id: pkg_id,
                kind: FuncKind::SynthesizedTraitMethod,
                name: req.name.clone(),
                callable_key: key,
                vis: Vis::Pub,
                is_test: false,
                is_static: req.is_static,
                owner_def: Some(owner_def),
                owner_ty: Some(target_ty.clone()),
                trait_def: Some(trait_def),
                impl_id: Some(impl_def),
                generics: req.generics.clone(),
                where_predicates: vec![],
                params,
                ret_ty,
                ret_sending: false,
                has_body: true,
                is_external_ffi: false,
                ffi_c_symbol: None,
                ffi_is_blocking: false,
                span,
            },
        );
        methods.push(mdef);
    }

    ctx.impls.insert(
        impl_def,
        ImplInfo {
            def_id: impl_def,
            module_id: mid,
            package_id: pkg_id,
            generics,
            trait_def: Some(trait_def),
            target_ty,
            target_nominal: Some(owner_def),
            where_predicates: vec![],
            methods,
            inits: vec![],
            is_synthesized: true,
            span,
        },
    );
    ctx.metrics.synthesized_impl_count += 1;
}

/// Verifies after coherence checking that every stored field / enum payload of a
/// synthesized type conforms to the requested trait (`guide/src/json-and-rust-interop.md#validated-wrappers`).
///
/// Visits all stored fields in declaration order (including private fields, skipping
/// computed properties) and reports missing conformances at the offending field!
pub fn verify_synthesized_field_bounds(
    ctx: &SemaContext,
    pending: &[PendingSynthesisCheck],
    bag: &mut DiagnosticBag,
) {
    let mut visited = HashSet::new();

    for check in pending {
        if !visited.insert((check.owner_def, check.trait_def)) {
            continue;
        }
        let trait_name = ctx.def_name(check.trait_def);
        if check.is_enum {
            let Some(e) = ctx.enums.get(&check.owner_def) else {
                continue;
            };
            let where_env = crate::assoc::WhereEnv::build(
                ctx,
                &e.generics,
                &[],
                e.span,
                &mut DiagnosticBag::new(),
            );
            for c in &e.cases {
                for pty in &c.payload {
                    if !pty.is_error()
                        && !crate::traits::satisfies_trait(ctx, pty, check.trait_def, &where_env)
                    {
                        bag.emit(
                            Diagnostic::error(format!(
                                "cannot synthesize `{trait_name}` for `{}`: payload type `{}` in case `{}` does not conform to `{trait_name}`",
                                e.name,
                                ctx.display_ty(pty),
                                c.name
                            ))
                            .with_code("E0255")
                            .with_primary_label(
                                c.span,
                                format!("`{}` does not implement `{trait_name}`", ctx.display_ty(pty)),
                            )
                            .with_secondary_label(
                                check.trait_span,
                                format!("synthesis of `{trait_name}` requested here"),
                            ),
                        );
                    }
                }
            }
        } else {
            let Some(s) = ctx.structs.get(&check.owner_def) else {
                continue;
            };
            let where_env = crate::assoc::WhereEnv::build(
                ctx,
                &s.generics,
                &[],
                s.span,
                &mut DiagnosticBag::new(),
            );
            for field in &s.fields {
                if !field.ty.is_error()
                    && !crate::traits::satisfies_trait(ctx, &field.ty, check.trait_def, &where_env)
                {
                    bag.emit(
                        Diagnostic::error(format!(
                            "cannot synthesize `{trait_name}` for `{}`: stored field `{}` of type `{}` does not conform to `{trait_name}`",
                            s.name,
                            field.name,
                            ctx.display_ty(&field.ty)
                        ))
                        .with_code("E0255")
                        .with_primary_label(
                            field.span,
                            format!(
                                "`{}` does not implement `{trait_name}`",
                                ctx.display_ty(&field.ty)
                            ),
                        )
                        .with_secondary_label(
                            check.trait_span,
                            format!("synthesis of `{trait_name}` requested here"),
                        ),
                    );
                }
            }
        }
    }
}
