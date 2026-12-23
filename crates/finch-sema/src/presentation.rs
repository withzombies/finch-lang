//! Shared Finch spellings for the editor and the book's generated reference.

use crate::collect::{FuncSig, ParamSig, SemaContext};
use crate::{FuncKind, Ty, WellKnown};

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
                "Returns `true` if this `Float64` is IEEE-754 NaN.",
            ),
            (
                "isInfinite",
                "Bool",
                "Returns `true` if this `Float64` is positive or negative infinity.",
            ),
            (
                "isFinite",
                "Bool",
                "Returns `true` if this `Float64` is neither infinite nor NaN.",
            ),
            (
                "isSignNegative",
                "Bool",
                "Returns `true` if the IEEE-754 sign bit is set (including `-0.0`).",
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
