//! Shared Finch spellings and native standard library documentation for the
//! editor and the book's generated reference.

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::collect::{DefKind, FuncSig, ParamSig, SemaContext};
use crate::{DefId, FuncKind, Ty, WellKnown};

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
        | DefKind::TypeAlias => native_doc(&def.name),
        DefKind::AssocType => {
            let tr = ctx
                .traits
                .values()
                .find(|t| t.assoc_types.iter().any(|a| a.def_id == def_id))?;
            native_doc(&format!("{}.{}", tr.name, def.name))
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
                        .find_map(|(&bucket, ids)| ids.contains(&def_id).then_some(bucket))
                })
                .or_else(|| ctx.modules.get(&def.module_id).map(|m| m.name.as_str()))?;
            native_doc(&format!("{owner}.{}", def.name))
        }
        _ => None,
    }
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
    let default_suffix = if p.default_expr.is_some() || p.default_const.is_some() {
        " = ..."
    } else {
        ""
    };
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

    if !sig.generics.is_empty() {
        out.push('<');
        for (i, gp) in sig.generics.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&gp.name);
            if !gp.bounds.is_empty() {
                out.push_str(": ");
                let bounds: Vec<String> = gp.bounds.iter().map(|b| ctx.def_name(*b)).collect();
                out.push_str(&bounds.join(" & "));
            }
        }
        out.push('>');
    }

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

/// Returns built-in property definitions `(name, type_display, doc)` for `ty`.
pub fn builtin_properties_for_ty(
    ctx: &SemaContext,
    ty: &Ty,
) -> Vec<(String, String, &'static str)> {
    let item = |elem: &Ty| format!("{}?", ctx.display_ty(elem));
    let bound: String;
    let range: [(&str, &str, &'static str); 3];
    let properties: &[(&str, &str, &'static str)] = match ty {
        Ty::String => &[
            (
                "count",
                "Int",
                "Number of extended grapheme clusters in this string.",
            ),
            (
                "isEmpty",
                "Bool",
                "Returns `true` if the string has zero bytes.",
            ),
            ("utf8", "Utf8View", "UTF-8 byte view of the string."),
            (
                "utf16",
                "Utf16View",
                "UTF-16 code units. Supplementary scalars occupy two units.",
            ),
            (
                "utf32",
                "Utf32View",
                "UTF-32 code units, one per Unicode scalar.",
            ),
            (
                "scalars",
                "ScalarView",
                "Unicode scalar value view of the string.",
            ),
        ],
        Ty::Array(elem) => &[
            ("count", "Int", "Number of elements in the array."),
            ("isEmpty", "Bool", "Returns `true` if the array is empty."),
            (
                "first",
                &item(elem),
                "First element of the array, or `nil` if empty.",
            ),
            (
                "last",
                &item(elem),
                "Last element of the array, or `nil` if empty.",
            ),
        ],
        Ty::Dict(_, _) | Ty::Set(_) => &[
            ("count", "Int", "Number of entries in the collection."),
            (
                "isEmpty",
                "Bool",
                "Returns `true` if the collection is empty.",
            ),
        ],
        Ty::Optional(_) => &[
            (
                "isSome",
                "Bool",
                "Returns `true` if the optional holds a value.",
            ),
            ("isNone", "Bool", "Returns `true` if the optional is `nil`."),
        ],
        Ty::Result { .. } => &[
            ("isOk", "Bool", "Returns `true` if this result is `.ok`."),
            ("isErr", "Bool", "Returns `true` if this result is `.err`."),
        ],
        Ty::Float64 => &[
            (
                "isNaN",
                "Bool",
                native_doc("Float64.isNaN")
                    .unwrap_or("Tests for a NaN, which compares unequal even to itself."),
            ),
            (
                "isInfinite",
                "Bool",
                native_doc("Float64.isInfinite").unwrap_or("Checks for positive or negative infinity."),
            ),
            (
                "isFinite",
                "Bool",
                native_doc("Float64.isFinite").unwrap_or(
                    "Returns `true` for finite values, including signed zeros and subnormal numbers.",
                ),
            ),
            (
                "isSignNegative",
                "Bool",
                native_doc("Float64.isSignNegative")
                    .unwrap_or("Tests the sign bit, including on negative zero and NaNs."),
            ),
        ],
        Ty::Opaque { def, .. } if WellKnown::is_string_view(*def) => &[
            ("count", "Int", "Number of units in this view."),
            ("isEmpty", "Bool", "Returns `true` if this view is empty."),
        ],
        Ty::Opaque { args, .. } if ty.is_range() => {
            bound = args.first().map_or_else(String::new, |t| ctx.display_ty(t));
            range = [
                (
                    "lowerBound",
                    bound.as_str(),
                    "The bound before the operator, exactly as written.",
                ),
                (
                    "upperBound",
                    bound.as_str(),
                    "The bound after the operator, exactly as written. `...` includes it and `..<` does not.",
                ),
                (
                    "isEmpty",
                    "Bool",
                    "Returns `true` if a range of integers contains no value.",
                ),
            ];
            let integers = matches!(args.first(), Some(Ty::Int(_)));
            &range[..if integers { 3 } else { 2 }]
        }
        _ => &[],
    };
    properties
        .iter()
        .map(|&(name, ty, doc)| (name.to_owned(), ty.to_owned(), doc))
        .collect()
}
