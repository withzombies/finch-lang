//! Shared Finch spellings and native standard library documentation for the
//! editor and the book's generated reference.

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::collect::{DefKind, FuncSig, ParamSig, SemaContext};
use crate::hir::{HirGenericParam, HirWherePredicate};
use crate::infer::properties::{BuiltinProperty, RANGE_BOUNDS, range_bound};
use crate::ty::TypeNames;
use crate::{DefId, FuncKind, Ty};

const NATIVE_DOCS_TSV: &str = include_str!("../../../stdlib/native-docs.tsv");

/// Parses and validates every row in `stdlib/native-docs.tsv`.
pub fn parse_native_docs() -> Result<HashMap<&'static str, &'static str>, String> {
    let mut result = HashMap::new();
    for line in NATIVE_DOCS_TSV.lines() {
        let Some((key, doc)) = line.split_once('\t') else {
            return Err(format!(
                "expected a tab after the name in stdlib/native-docs.tsv: {line}"
            ));
        };
        if key.is_empty() || doc.trim().is_empty() || result.insert(key, doc).is_some() {
            return Err(format!(
                "empty or duplicate entry in stdlib/native-docs.tsv: {key}"
            ));
        }
    }
    Ok(result)
}

fn native_docs_map() -> &'static HashMap<&'static str, &'static str> {
    static DOCS: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    DOCS.get_or_init(|| parse_native_docs().unwrap_or_default())
}

/// Looks up a curated explanation in `stdlib/native-docs.tsv` by surface key
/// (such as `"Mutex"`, `"Array.parMap"`, `"Result.case.ok"`, or `"tasks.sleep"`).
pub fn native_doc(key: &str) -> Option<&'static str> {
    native_docs_map().get(key).copied()
}

/// Looks up a curated explanation for a compiler-seeded enum variant.
pub fn native_doc_for_enum_case(enum_name: &str, case_name: &str) -> Option<&'static str> {
    native_doc(&format!("{enum_name}.case.{case_name}"))
}

/// Looks up a curated explanation in `stdlib/native-docs.tsv` for a compiler-seeded
/// [`DefId`] (types, traits, associated types, methods, and module functions).
pub fn native_doc_for_def(ctx: &SemaContext, def_id: DefId) -> Option<&'static str> {
    native_doc(&native_doc_key_for_def(ctx, def_id)?)
}

/// The surface key of a compiler-seeded [`DefId`] in `stdlib/native-docs.tsv`,
/// whether or not the file has a row for it.
pub fn native_doc_key_for_def(ctx: &SemaContext, def_id: DefId) -> Option<String> {
    let def = ctx.defs.get(&def_id)?;
    if !def.span.is_dummy() {
        return None;
    }
    match def.kind {
        DefKind::Struct
        | DefKind::Class
        | DefKind::Opaque
        | DefKind::Trait
        | DefKind::Enum
        | DefKind::TypeAlias => Some(def.name.clone()),
        DefKind::AssocType => {
            let tr = ctx
                .traits
                .values()
                .find(|t| t.assoc_types.iter().any(|a| a.def_id == def_id))?;
            Some(format!("{}.{}", tr.name, def.name))
        }
        DefKind::FreeFunc
        | DefKind::Init
        | DefKind::InherentMethod
        | DefKind::StaticMethod
        | DefKind::TraitMethod => {
            let sig = ctx.funcs.get(&def_id)?;
            let nominal_owner = sig
                .owner_def
                .or(sig.trait_def)
                .and_then(|id| ctx.defs.get(&id))
                .map(|d| d.name.as_str());
            let owner = nominal_owner
                .or_else(|| {
                    ctx.builtin_methods
                        .iter()
                        .find_map(|(owner, ids)| ids.contains(&def_id).then_some(owner.key()))
                })
                .or_else(|| ctx.modules.get(&def.module_id).map(|m| m.name.as_str()))?;
            Some(format!("{owner}.{}", def.name))
        }
        _ => None,
    }
}

/// `<T: A & B, U>`, or nothing for a declaration without type parameters.
pub fn format_generics(names: &impl TypeNames, generics: &[HirGenericParam]) -> String {
    if generics.is_empty() {
        return String::new();
    }
    let one = |param: &HirGenericParam| {
        if param.bounds.is_empty() {
            return param.name.clone();
        }
        let bounds: Vec<String> = param.bounds.iter().map(|b| names.name_of(*b)).collect();
        format!("{}: {}", param.name, bounds.join(" & "))
    };
    let all: Vec<String> = generics.iter().map(one).collect();
    format!("<{}>", all.join(", "))
}

/// `T: Trait` or `A == B`.
pub fn format_where_predicate(names: &impl TypeNames, predicate: &HirWherePredicate) -> String {
    match predicate {
        HirWherePredicate::Equal { lhs, rhs } => {
            format!("{} == {}", lhs.display_with(names), rhs.display_with(names))
        }
        HirWherePredicate::Bound { ty, trait_def } => {
            format!("{}: {}", ty.display_with(names), names.name_of(*trait_def))
        }
    }
}

/// ` where T: Trait, A == B` with its leading space, or nothing.
/// [`format_func_sig`] leaves the clause out, so a caller adds it.
pub fn format_where(names: &impl TypeNames, predicates: &[HirWherePredicate]) -> String {
    if predicates.is_empty() {
        return String::new();
    }
    let all: Vec<String> = predicates
        .iter()
        .map(|p| format_where_predicate(names, p))
        .collect();
    format!(" where {}", all.join(", "))
}

/// Formats a single [`ParamSig`] in Finch surface syntax (with external label,
/// internal name, type, and default marker).
pub fn format_param_sig(ctx: &SemaContext, p: &ParamSig) -> String {
    let label_part = match &p.ext_label {
        Some(lbl) if lbl == &p.int_name => p.int_name.clone(),
        Some(lbl) => format!("{lbl} {}", p.int_name),
        None => format!("_ {}", p.int_name),
    };
    let ty_str = ctx.display_ty(&p.ty);
    let variadic_suffix = if p.is_variadic { "..." } else { "" };
    let default_suffix = if p.has_default() { " = ..." } else { "" };
    format!("{label_part}: {ty_str}{variadic_suffix}{default_suffix}")
}

/// Formats a complete function/method/initializer signature from [`FuncSig`].
pub fn format_func_sig(ctx: &SemaContext, sig: &FuncSig) -> String {
    let mut out = String::new();
    if sig.is_test {
        out.push_str("@Test\n");
    }
    if sig.vis.is_pub() {
        out.push_str("pub ");
    }
    if sig.callable_key.is_property {
        let ty = ctx.display_ty(&sig.ret_ty);
        out.push_str(&format!("var {}: {ty}", sig.name));
        return out;
    }
    if sig.is_static && !matches!(sig.kind, FuncKind::Init | FuncKind::SynthesizedInit) {
        out.push_str("static ");
    }

    match sig.kind {
        FuncKind::Init | FuncKind::SynthesizedInit => {
            out.push_str("init");
        }
        _ => {
            out.push_str("func ");
            out.push_str(&sig.name);
        }
    }

    out.push_str(&format_generics(ctx, &sig.generics));

    out.push('(');
    for (i, p) in sig.params.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&format_param_sig(ctx, p));
    }
    out.push(')');

    if !matches!(sig.kind, FuncKind::Init | FuncKind::SynthesizedInit)
        && !matches!(sig.ret_ty, Ty::Void)
    {
        out.push_str(" -> ");
        out.push_str(&ctx.display_ty(&sig.ret_ty));
    } else if matches!(sig.kind, FuncKind::Init | FuncKind::SynthesizedInit)
        && let Some(owner) = &sig.owner_ty
    {
        out.push_str(" -> ");
        out.push_str(&ctx.display_ty(owner));
    }

    out
}

/// What the bounds of a range say, in the order of [`RANGE_BOUNDS`].
const RANGE_BOUND_DOCS: [&str; 2] = [
    "The bound before the operator, exactly as written.",
    "The bound after the operator, exactly as written. `...` includes it and `..<` does not.",
];

/// Returns built-in property definitions `(name, type_display, doc)` for `ty`.
pub fn builtin_properties_for_ty(
    ctx: &SemaContext,
    ty: &Ty,
) -> Vec<(String, String, &'static str)> {
    let bounds = range_bound(ty).into_iter().flat_map(|bound| {
        let stored = RANGE_BOUNDS.into_iter().zip(RANGE_BOUND_DOCS);
        stored.map(|(name, doc)| (name.to_owned(), ctx.display_ty(bound), doc))
    });
    let builtin = BuiltinProperty::all_for(ty).map(|property| {
        let shown = ctx.display_ty(&property.ty(ty));
        (property.name().to_owned(), shown, property.doc(ty))
    });
    bounds.chain(builtin).collect()
}
