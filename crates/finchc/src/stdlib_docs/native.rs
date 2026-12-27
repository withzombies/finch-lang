//! Public declarations without a Finch source span. Compiler registrations
//! supply signatures. Explanations are keyed by the surface name in the book.

use super::{Item, Kind, Module};
use finch_sema::{
    ConstValue, DefId, IntKind, Ty, TypeParamId, WellKnown,
    collect::{DefInfo, FuncSig, SemaContext},
    hir::{HirGenericParam, HirWherePredicate},
    presentation::{builtin_properties_for_ty, format_func_sig, parse_native_docs},
};
use std::collections::{BTreeMap, HashMap};

pub(super) fn docs() -> Result<HashMap<&'static str, &'static str>, String> {
    parse_native_docs()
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
        format!("{name}{}", params(ctx, &h.generics))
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

/// The prelude page of a type that has no declaration.
pub(super) fn page_name(ty: &Ty) -> Option<&'static str> {
    Some(match ty {
        Ty::Array(_) => "Array",
        Ty::Dict(..) => "Dictionary",
        Ty::Set(_) => "Set",
        Ty::Int(n) => n.as_str(),
        Ty::Bool => "Bool",
        Ty::Float64 => "Float64",
        Ty::String => "String",
        Ty::Void => "Void",
        _ => return None,
    })
}

/// The page for the name that owns a method. The checker files the methods
/// of a dictionary under `Dict`. Every other owner has the name of its page.
pub(super) fn bucket_page(owner: &str) -> &str {
    if owner == "Dict" {
        page_name(&Ty::Dict(param("K"), param("V"))).unwrap_or(owner)
    } else {
        owner
    }
}

pub(super) fn primitives(ctx: &SemaContext, module: &mut Module) -> Result<(), String> {
    for (sig, ty, doc) in [
        (
            "String",
            Ty::String,
            "UTF-8 text. Iteration and `count` use extended grapheme clusters.",
        ),
        (
            "Array<Element>",
            Ty::Array(param("Element")),
            "An ordered collection, also written `[Element]`. Indexing starts at zero.",
        ),
        (
            "Dictionary<K, V>",
            Ty::Dict(param("K"), param("V")),
            "An unordered collection of key and value pairs. Use `[K: V]` for the short spelling.",
        ),
        (
            "Set<Element>",
            Ty::Set(param("Element")),
            "An unordered collection that keeps each value once.",
        ),
        (
            "Float64",
            Ty::Float64,
            "A double-precision floating-point value.",
        ),
        ("Bool", Ty::Bool, "Either `true` or `false`."),
        (
            "Void",
            Ty::Void,
            "The empty tuple `()`. A function with no result returns this value.",
        ),
    ] {
        let name = page_name(&ty).ok_or_else(|| format!("no page for `{sig}`"))?;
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
    Ok(())
}

/// Constructors the checker handles itself: module, type, call and text.
const INITIALIZERS: &[(&str, &str, &str, &str)] = &[
    ("prelude", "Set", "Set<Element>()", "Create an empty set."),
    (
        "prelude",
        "Atomic",
        "Atomic(_ initial: Int)",
        "Start a shared counter at the given value.",
    ),
    (
        "prelude",
        "Mutex",
        "Mutex(_ initial: T)",
        "Place the initial value under the lock.",
    ),
    (
        "prelude",
        "Semaphore",
        "Semaphore(_ permits: Int)",
        "Start with the given number of permits.",
    ),
    (
        "prelude",
        "Service",
        "Service<State>()",
        "Create a handle. Start its owner with `scope.serve`.",
    ),
    (
        "prelude",
        "Cancellation",
        "Cancellation()",
        "Create a fresh cancellation token.",
    ),
    ("prelude", "Hasher", "Hasher()", "Create an empty hasher."),
    (
        "tasks",
        "Pool",
        "tasks.Pool(limit: Int)",
        "Create a quota to reuse across `tasks.withPool` calls.",
    ),
];

pub(super) fn has_initializer(module: &str, owner: &str) -> bool {
    INITIALIZERS
        .iter()
        .any(|&(m, o, ..)| m == module && o == owner)
}

/// A row for a type that has moved or changed its name is an error, like a
/// missing explanation.
pub(super) fn initializers(modules: &mut BTreeMap<String, Module>) -> Result<(), String> {
    for &(module, owner, sig, doc) in INITIALIZERS {
        let item = modules
            .get_mut(module)
            .and_then(|m| m.owner(owner))
            .ok_or_else(|| format!("missing type {module}.{owner} for its initializer"))?;
        item.members
            .push(Item::new(Kind::Initializer, "init", sig.into(), doc.into()));
    }
    Ok(())
}
