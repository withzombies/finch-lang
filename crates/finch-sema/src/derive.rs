//! Compiler synthesis for `: Encode`, `: Decode`, `: Debug`, `: Equatable`,
//! and `: Hashable` on concrete `struct` and `enum` declarations (`guide/src/json-and-rust-interop.md#synthesizing-encode-decode-and-debug`).
//!
//! Synthesized `impl` blocks are inserted **before** coherence checking so
//! duplicate synthesized + handwritten conformances are diagnosed uniformly.

use std::collections::{HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use finch_syntax::ast::Path;

use crate::assoc::WhereEnv;
use crate::collect::{
    DefKind, EnumInfo, FieldInfo, FuncSig, ImplInfo, ParamSig, SemaContext, StoredKind, StructInfo,
    generic_args, resolve_trait_path,
};
use crate::hir::{FuncKind, HirGenericParam, HirWherePredicate, Vis};
use crate::ids::{DefId, ModuleId, PackageId, WellKnown};
use crate::traits::satisfies_trait;
use crate::ty::Ty;

/// Metadata about a synthesized conformance so we can validate field-level
/// conformances once coherence checking finishes.
#[derive(Debug, Clone)]
pub struct PendingSynthesisCheck {
    pub owner_def: DefId,
    pub trait_def: DefId,
    pub trait_span: Span,
}

/// Expands all `: Trait1, Trait2` synthesis lists on structs, classes, and enums
/// into typed `ImplInfo` entries BEFORE coherence checking (`guide/src/stdlib/codecs.md#compiler-synthesis--encode-decode-debug`).
pub fn expand_synthesized_traits(
    ctx: &mut SemaContext,
    bag: &mut DiagnosticBag,
) -> Vec<PendingSynthesisCheck> {
    let mut pending = Vec::new();

    // 1. Structs
    let struct_ids = declared(&ctx.structs);
    for sid in struct_ids {
        let s = ctx.structs[&sid].clone();
        if s.synthesized_trait_paths.is_empty() {
            continue;
        }
        let owner = Owner {
            def: sid,
            module: s.module_id,
            package: s.package_id,
            name: s.name.clone(),
            ty: Ty::Struct {
                def: sid,
                args: generic_args(&s.generics),
            },
            generics: s.generics.clone(),
            where_predicates: s.where_predicates.clone(),
        };
        // Enforce `Decode` record eligibility (`guide/src/stdlib/codecs.md#synthesis--decoding-rules`).
        let eligible = |ctx: &mut SemaContext, wk, span, bag: &mut DiagnosticBag| {
            wk != WellKnown::Decode || check_decode_eligibility(ctx, &s, span, bag)
        };
        let paths = &s.synthesized_trait_paths;
        synthesize(ctx, &owner, paths, eligible, bag, &mut pending);
    }

    // 2. Enums
    let enum_ids = declared(&ctx.enums);
    for eid in enum_ids {
        let mut e = ctx.enums[&eid].clone();
        if e.synthesized_trait_paths.is_empty() {
            continue;
        }
        let owner = Owner {
            def: eid,
            module: e.module_id,
            package: e.package_id,
            name: e.name.clone(),
            ty: Ty::Enum {
                def: eid,
                args: generic_args(&e.generics),
            },
            generics: e.generics.clone(),
            where_predicates: e.where_predicates.clone(),
        };
        let paths = e.synthesized_trait_paths.clone();
        let case_records = |ctx: &mut SemaContext, wk, span, _: &mut DiagnosticBag| {
            if matches!(wk, WellKnown::Encode | WellKnown::Decode) {
                derive_case_records(ctx, &mut e, wk, span);
            }
            true
        };
        synthesize(ctx, &owner, &paths, case_records, bag, &mut pending);
        ctx.enums.insert(eid, e);
    }

    // 3. Classes: reject synthesis requests on classes (`guide/src/json-and-rust-interop.md#synthesizing-encode-decode-and-debug`).
    let class_ids = declared(&ctx.classes);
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

/// What synthesis needs to know of the struct or enum that asks for it.
struct Owner {
    def: DefId,
    module: ModuleId,
    package: PackageId,
    name: String,
    ty: Ty,
    generics: Vec<HirGenericParam>,
    where_predicates: Vec<HirWherePredicate>,
}

/// Adds the conformances that `owner` lists after its name and queues the
/// check of its stored parts. `prepare` does what only one kind of owner
/// needs and answers whether the trait is to be synthesized.
fn synthesize(
    ctx: &mut SemaContext,
    owner: &Owner,
    paths: &[Path],
    mut prepare: impl FnMut(&mut SemaContext, WellKnown, Span, &mut DiagnosticBag) -> bool,
    bag: &mut DiagnosticBag,
    pending: &mut Vec<PendingSynthesisCheck>,
) {
    let mut seen = HashMap::new();
    for path in paths {
        let Some(wk) = requested_trait(ctx, owner.module, &owner.name, path, &mut seen, bag) else {
            continue;
        };
        if !prepare(ctx, wk, path.span, bag) {
            continue;
        }
        insert_synthesized_impl(
            ctx,
            owner.module,
            owner.package,
            owner.def,
            owner.ty.clone(),
            (owner.generics.clone(), owner.where_predicates.clone()),
            wk,
            path.span,
        );
        pending.push(PendingSynthesisCheck {
            owner_def: owner.def,
            trait_def: wk.def_id(),
            trait_span: path.span,
        });
    }
}

/// Derived declarations take the next free IDs, so visit the owners in a fixed
/// order. The editor and the compiler then agree on every ID.
fn declared<T>(owners: &HashMap<DefId, T>) -> Vec<DefId> {
    let mut ids: Vec<DefId> = owners.keys().copied().collect();
    ids.sort_unstable();
    ids
}

/// A trait in the header of `owner` that the compiler can implement.
fn requested_trait(
    ctx: &mut SemaContext,
    module: ModuleId,
    owner: &str,
    path: &Path,
    seen: &mut HashMap<DefId, Span>,
    bag: &mut DiagnosticBag,
) -> Option<WellKnown> {
    let id = resolve_trait_path(ctx, module, path, bag)?;
    let name = ctx.def_name(id);
    if let Some(&first) = seen.get(&id) {
        bag.emit(
            Diagnostic::error(format!("duplicate synthesized trait `{name}` on `{owner}`"))
                .with_code("E0250")
                .with_primary_label(path.span, "listed more than once")
                .with_secondary_label(first, "first listed here"),
        );
        return None;
    }
    seen.insert(id, path.span);
    let known = WellKnown::from_def_id(id).filter(|known| known.is_synthesizable_trait());
    if known.is_none() {
        bag.emit(
            Diagnostic::error(format!(
                "trait `{name}` does not support compiler synthesis on `{owner}`"
            ))
            .with_code("E0251")
            .with_primary_label(
                path.span,
                format!(
                    "no synthesis rule for `{name}`; write `impl {name} for {owner}` explicitly"
                ),
            ),
        );
    }
    known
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
                    where_predicates: e.where_predicates.clone(),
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
            args: generic_args(&e.generics),
        };
        insert_synthesized_impl(
            ctx,
            e.module_id,
            e.package_id,
            def,
            target,
            (e.generics.clone(), e.where_predicates.clone()),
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
    (generics, where_predicates): (Vec<HirGenericParam>, Vec<HirWherePredicate>),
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
                ty: p.ty.substitute(&subst, Some(&target_ty)),
                default_expr: None,
                default_const: None,
                span,
                ..p.clone()
            })
            .collect();
        let ret_ty = req.ret_ty.substitute(&subst, Some(&target_ty));
        let kind = FuncKind::SynthesizedTraitMethod;
        ctx.funcs.insert(
            mdef,
            FuncSig {
                vis: Vis::Pub,
                is_static: req.is_static,
                owner_def: Some(owner_def),
                owner_ty: Some(target_ty.clone()),
                trait_def: Some(trait_def),
                impl_id: Some(impl_def),
                generics: req.generics,
                has_body: true,
                ..FuncSig::new(mdef, (mid, pkg_id), kind, &req.name, params, ret_ty, span)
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
            where_predicates,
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
    ctx: &mut SemaContext,
    pending: &[PendingSynthesisCheck],
    bag: &mut DiagnosticBag,
) {
    let mut visited = HashSet::new();

    for check in pending {
        if !visited.insert((check.owner_def, check.trait_def)) {
            continue;
        }
        ctx.look_from(check.trait_span, false);
        let ctx = &*ctx;
        let trait_name = ctx.def_name(check.trait_def);
        let (owner, generics, conditions, span) = if let Some(e) = ctx.enums.get(&check.owner_def) {
            (&e.name, &e.generics, &e.where_predicates, e.span)
        } else if let Some(s) = ctx.structs.get(&check.owner_def) {
            (&s.name, &s.generics, &s.where_predicates, s.span)
        } else {
            continue;
        };
        let where_env = WhereEnv::build(ctx, generics, conditions, span, &mut DiagnosticBag::new());
        for part in ctx.stored_parts(check.owner_def).into_iter().flatten() {
            let (ty, span) = (part.ty, part.span);
            if ty.is_error() || satisfies_trait(ctx, ty, check.trait_def, &where_env) {
                continue;
            }
            // How to name the stored value.
            let (what, place) = match part.kind {
                StoredKind::Payload => (
                    "payload type".to_string(),
                    format!(" in case `{}`", part.name),
                ),
                StoredKind::StructField | StoredKind::ClassField => (
                    format!("stored field `{}` of type", part.name),
                    String::new(),
                ),
            };
            let shown = ctx.display_ty(ty);
            let error = Diagnostic::error(format!(
                "cannot synthesize `{trait_name}` for `{owner}`: {what} `{shown}`{place} does not conform to `{trait_name}`"
            ))
            .with_code("E0255");
            bag.emit(
                ctx.explain_missing(error, span, ty, check.trait_def, &where_env)
                    .with_secondary_label(
                        check.trait_span,
                        format!("synthesis of `{trait_name}` requested here"),
                    ),
            );
        }
    }
}
