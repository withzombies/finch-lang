//! Public declarations without a Finch source span. Compiler registrations
//! supply signatures. Explanations are keyed by the surface name in the book.

use super::{Item, Kind, Module};
use finch_sema::{
    ConstValue, DefId, IntKind, Ty, TypeParamId, WellKnown,
    collect::{DefInfo, FuncSig, SemaContext},
    hir::{HirGenericParam, HirWherePredicate},
    presentation::{builtin_properties_for_ty, format_func_sig},
};
use std::collections::HashMap;

pub(super) fn docs() -> Result<HashMap<&'static str, &'static str>, String> {
    let mut result = HashMap::new();
    for line in include_str!("../../../../stdlib/native-docs.tsv").lines() {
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

pub(super) fn bounds(ctx: &SemaContext, ids: &[DefId]) -> String {
    if ids.is_empty() {
        return String::new();
    }
    let names = ids.iter().map(|&id| ctx.def_name(id)).collect::<Vec<_>>();
    format!(": {}", names.join(" & "))
}

fn params(ctx: &SemaContext, generics: &[HirGenericParam]) -> String {
    if generics.is_empty() {
        return String::new();
    }
    let names = generics
        .iter()
        .map(|p| format!("{}{}", p.name, bounds(ctx, &p.bounds)))
        .collect::<Vec<_>>();
    format!("<{}>", names.join(", "))
}

pub(super) fn type_signature(ctx: &SemaContext, def: &DefInfo) -> String {
    let name = &def.name;
    let id = &def.id;
    if let Some(t) = ctx.traits.get(id) {
        format!(
            "pub trait {name}{}{}",
            params(ctx, &t.generics),
            bounds(ctx, &t.supertraits)
        )
    } else if let Some(e) = ctx.enums.get(id) {
        format!("pub enum {name}{}", params(ctx, &e.generics))
    } else if let Some(alias) = ctx.type_aliases.get(id) {
        format!(
            "pub typealias {name}{} = {}",
            params(ctx, &alias.generics),
            ctx.display_ty(&alias.target)
        )
    } else if *id == WellKnown::Atomic.def_id() {
        "Atomic<Int>".to_owned()
    } else if let Some(h) = ctx.opaques.get(id) {
        // Opaque runtime handles register placeholder type names (T0).
        // Keep the type parameter spelling consistent with their methods.
        match name.as_str() {
            "Service" => "Service<State>".to_owned(),
            "Mutex" | "Feeder" => format!("{name}<T: Send>"),
            "Range" | "ClosedRange" | "Stream" => format!("{name}<T>"),
            _ => format!("{name}{}", params(ctx, &h.generics)),
        }
    } else {
        name.clone()
    }
}

pub(super) fn signature(ctx: &SemaContext, sig: &FuncSig) -> String {
    let mut signature = format_func_sig(ctx, sig);
    for p in &sig.params {
        let value = match p.default_const {
            Some(ConstValue::Int { value, .. }) => value.to_string(),
            Some(ConstValue::Bool(value)) => value.to_string(),
            _ => continue,
        };
        signature = signature.replacen(" = ...", &format!(" = {value}"), 1);
    }
    if !sig.where_predicates.is_empty() {
        let clauses = sig
            .where_predicates
            .iter()
            .map(|c| match c {
                HirWherePredicate::Equal { lhs, rhs } => {
                    format!("{} == {}", ctx.display_ty(lhs), ctx.display_ty(rhs))
                }
                HirWherePredicate::Bound { ty, trait_def } => {
                    format!("{}: {}", ctx.display_ty(ty), ctx.def_name(*trait_def))
                }
            })
            .collect::<Vec<_>>();
        signature.push_str(&format!(" where {}", clauses.join(", ")));
    }
    signature
}

fn param(name: &str) -> Box<Ty> {
    Box::new(Ty::Param {
        id: TypeParamId::default(),
        name: name.to_owned(),
    })
}

fn properties(ctx: &SemaContext, item: &mut Item, ty: Ty) {
    for (name, ty, doc) in builtin_properties_for_ty(ctx, &ty) {
        item.members.push(Item::new(
            Kind::Property,
            &name,
            format!("var {name}: {ty}"),
            doc.to_owned(),
        ));
    }
}

/// The bounds have the element type. Only integers can tell if any value fits.
pub(super) fn range_properties(ctx: &SemaContext, item: &mut Item, range: WellKnown) {
    let of = |element| Ty::well_known_opaque(range, vec![element]);
    properties(ctx, item, of(*param("T")));
    let mut integers = Item::new(item.kind, &item.name, String::new(), String::new());
    properties(ctx, &mut integers, of(Ty::int()));
    integers
        .members
        .retain(|p| item.members.iter().all(|known| known.name != p.name));
    item.members.append(&mut integers.members);
}

pub(super) fn primitives(ctx: &SemaContext, module: &mut Module) {
    for (name, sig, ty, doc) in [
        (
            "String",
            "String",
            Ty::String,
            "UTF-8 text. Iteration and `count` use extended grapheme clusters.",
        ),
        (
            "Array",
            "Array<Element>",
            Ty::Array(param("Element")),
            "An ordered collection, also written `[Element]`. Indexing starts at zero.",
        ),
        (
            "Dictionary",
            "Dictionary<K, V>",
            Ty::Dict(param("K"), param("V")),
            "An unordered collection of key and value pairs. Use `[K: V]` for the short spelling.",
        ),
        (
            "Set",
            "Set<Element>",
            Ty::Set(param("Element")),
            "An unordered collection that keeps each value once.",
        ),
        (
            "Float64",
            "Float64",
            Ty::Float64,
            "A double-precision floating-point value.",
        ),
        ("Bool", "Bool", Ty::Bool, "Either `true` or `false`."),
        (
            "Void",
            "Void",
            Ty::Void,
            "The empty tuple `()`. A function with no result returns this value.",
        ),
    ] {
        let mut item = Item::new(Kind::Primitive, name, sig.into(), doc.into());
        properties(ctx, &mut item, ty);
        module.add(item);
    }
    for int in [
        IntKind::Int,
        IntKind::UInt,
        IntKind::Int8,
        IntKind::Int16,
        IntKind::Int32,
        IntKind::Int64,
        IntKind::UInt8,
        IntKind::UInt16,
        IntKind::UInt32,
        IntKind::UInt64,
    ] {
        let name = int.as_str();
        let sign = if int.is_signed() {
            "signed"
        } else {
            "unsigned"
        };
        let mut doc = format!("A {}-bit {sign} integer.", int.bits());
        if int == IntKind::Int {
            doc.push_str(" The instance methods below also work on fixed-width integers. `Self` means the receiver's type.");
        } else {
            doc.push_str(" See `Int` for shared integer methods.");
        }
        let mut item = Item::new(Kind::Primitive, name, name.into(), doc);
        for (member, value, note) in [
            ("min", int.min_i128(), "Smallest representable value."),
            ("max", int.max_i128(), "Largest representable value."),
        ] {
            let magnitude = format!("{:X}", value.unsigned_abs());
            let hex = magnitude
                .chars()
                .enumerate()
                .map(|(i, c)| {
                    if i > 0 && (magnitude.len() - i).is_multiple_of(4) {
                        format!("_{c}")
                    } else {
                        c.to_string()
                    }
                })
                .collect::<String>();
            let minus = if value < 0 { "-" } else { "" };
            item.members.push(Item::new(
                Kind::Property,
                member,
                format!("{name}.{member}"),
                format!("{note} `{minus}0x{hex}`"),
            ));
        }
        module.add(item);
    }
    if let Some(item) = module.owner("Optional") {
        properties(ctx, item, Ty::Optional(param("T")));
    }
    if let Some(item) = module.owner("Result") {
        properties(
            ctx,
            item,
            Ty::Result {
                ok: param("T"),
                err: param("E"),
            },
        );
    }
    for (&id, ty) in &ctx.opaques {
        if WellKnown::is_string_view(id)
            && let Some(item) = module.owner(&ty.name)
        {
            properties(
                ctx,
                item,
                Ty::Opaque {
                    def: id,
                    args: Vec::new(),
                },
            );
        }
    }
    for (owner, name, kind, sig, doc) in [
        (
            "Float64",
            "fromBits",
            Kind::Static,
            "static func fromBits(_ bits: UInt64) -> Float64",
            "Interpret a binary64 bit pattern without converting its numeric value.",
        ),
        (
            "Set",
            "from",
            Kind::Static,
            "static func from(_ values: [Element]) -> Set<Element>",
            "Collect unique elements from an array.",
        ),
        (
            "Set",
            "init",
            Kind::Initializer,
            "Set<Element>()",
            "Create an empty set.",
        ),
        (
            "Atomic",
            "init",
            Kind::Initializer,
            "Atomic(_ initial: Int)",
            "Start a shared counter at the given value.",
        ),
        (
            "Mutex",
            "init",
            Kind::Initializer,
            "Mutex(_ initial: T)",
            "Place the initial value under the lock.",
        ),
        (
            "Semaphore",
            "init",
            Kind::Initializer,
            "Semaphore(_ permits: Int)",
            "Start with the given number of permits.",
        ),
        (
            "Service",
            "init",
            Kind::Initializer,
            "Service<State>()",
            "Create a handle. Start its owner with `scope.serve`.",
        ),
        (
            "Cancellation",
            "init",
            Kind::Initializer,
            "Cancellation()",
            "Create a fresh cancellation token.",
        ),
        (
            "Hasher",
            "init",
            Kind::Initializer,
            "Hasher()",
            "Create an empty hasher.",
        ),
    ] {
        if let Some(item) = module.owner(owner) {
            item.members
                .push(Item::new(kind, name, sig.into(), doc.into()));
        }
    }
}
