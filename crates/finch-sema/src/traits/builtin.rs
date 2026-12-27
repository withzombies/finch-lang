//! What the types of the language conform to without an `impl`: iteration,
//! `Send`, and the traits whose operations the compiler emits.

use super::search::satisfies_trait;
use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::ids::{DefId, WellKnown};
use crate::isolation::StoredFields;
use crate::ty::{TupleFieldTy, Ty};

/// `base.Iter`, the cursor that a traversal of `base` reads from.
pub fn iter_projection(base: Ty) -> Ty {
    Ty::AssocProj {
        base: Box::new(base),
        trait_def: WellKnown::Iterable.def_id(),
        assoc_name: "Iter".to_string(),
    }
}

/// Whether `ty` is `S.Iter`. `Iterable` and `Sequence` both declare it, for one cursor.
pub fn is_iter_projection(ty: &Ty) -> bool {
    matches!(ty, Ty::AssocProj { trait_def, assoc_name, .. }
        if (*trait_def == WellKnown::Iterable.def_id() || *trait_def == WellKnown::Sequence.def_id())
            && assoc_name == "Iter")
}

/// `cursor.Item`, the value that each step of `cursor` gives.
pub fn item_projection(cursor: Ty) -> Ty {
    Ty::AssocProj {
        base: Box::new(cursor),
        trait_def: WellKnown::Cursor.def_id(),
        assoc_name: "Item".to_string(),
    }
}

/// The cursor and the item of a `for` loop over `source`, which is normalized.
/// `None` if `source` cannot be iterated.
pub(crate) fn iteration_types(ctx: &SemaContext, env: &WhereEnv, source: &Ty) -> Option<(Ty, Ty)> {
    if let Some(item) = builtin_iterable_item(source) {
        return Some((iter_projection(source.clone()), item));
    }
    if !satisfies_trait(ctx, source, WellKnown::Iterable.def_id(), env) {
        return None;
    }
    // A cursor borrows the current position. A Sequence opens one
    // fresh cursor, and a scoped Iterable supplies its own factory.
    let cursor = if satisfies_trait(ctx, source, WellKnown::Cursor.def_id(), env) {
        source.clone()
    } else {
        env.normalize(ctx, &iter_projection(source.clone()))
    };
    let item = env.normalize(ctx, &item_projection(cursor.clone()));
    Some((cursor, item))
}

/// Returns the item type yielded by a built-in iterable (`Array<T>`, `String`, `Range<UInt8>`, `Dict`, `Set`, views).
pub fn builtin_iterable_item(ty: &Ty) -> Option<Ty> {
    match ty {
        Ty::Array(elem) => Some((**elem).clone()),
        Ty::Set(elem) => Some((**elem).clone()),
        Ty::String => Some(Ty::String),
        Ty::Dict(k, v) => Some(Ty::Tuple(vec![
            TupleFieldTy {
                label: None,
                ty: (**k).clone(),
            },
            TupleFieldTy {
                label: None,
                ty: (**v).clone(),
            },
        ])),
        _ if ty.is_range() => ty.walked_range_element().cloned(),
        Ty::Opaque { def, args } => {
            if *def == WellKnown::Utf8View.def_id() {
                Some(Ty::u8())
            } else if *def == WellKnown::Utf16View.def_id() {
                Some(Ty::Int(crate::ty::IntKind::UInt16))
            } else if *def == WellKnown::Utf32View.def_id() {
                Some(Ty::Int(crate::ty::IntKind::UInt32))
            } else if *def == WellKnown::ScalarView.def_id() {
                Some(Ty::well_known_opaque(WellKnown::UnicodeScalar, vec![]))
            } else if *def == WellKnown::Stream.def_id() {
                args.first().cloned()
            } else {
                None
            }
        }
        _ => None,
    }
}

/// The trait methods that the compiler itself supplies for a type of the
/// language, such as `1.compare(2)` or `Int.zero()`. No conformance stands
/// behind such a call, so MIR must lower each pair directly: the test
/// `every_intrinsic_method_lowers` in `finch-mir` calls each one. A trait's
/// other methods stay out until MIR lowers them too.
pub fn intrinsic_methods() -> impl Iterator<Item = (WellKnown, WellKnown)> {
    use crate::hir::BinaryOp::{Add, Div, Mul, Rem, Sub};
    const NAMED: [(WellKnown, WellKnown); 13] = [
        (WellKnown::Debug, WellKnown::DebugDescriptionMethod),
        (WellKnown::Display, WellKnown::DisplayDescriptionMethod),
        (WellKnown::Encode, WellKnown::EncodeMethod),
        (WellKnown::Equatable, WellKnown::EquatableEqualsMethod),
        (WellKnown::Hashable, WellKnown::HashableHashMethod),
        (WellKnown::Comparable, WellKnown::ComparableCompareMethod),
        (WellKnown::Iterable, WellKnown::IterableCursorMethod),
        (WellKnown::Sequence, WellKnown::SequenceIterMethod),
        (WellKnown::Iterable, WellKnown::IterableWithCursorMethod),
        (WellKnown::Cursor, WellKnown::CursorNextMethod),
        (WellKnown::Decode, WellKnown::DecodeMethod),
        (WellKnown::Decode, WellKnown::DecodeVisitFieldsMethod),
        (WellKnown::Zero, WellKnown::ZeroZeroMethod),
    ];
    let operators = [Add, Sub, Mul, Div, Rem]
        .into_iter()
        .filter_map(crate::operators::binary);
    NAMED
        .into_iter()
        .chain(operators)
        .chain([crate::operators::NEGATION])
}

/// The compiler-supplied method `name` of `ty`, called on a value or, for a
/// static one, on the type. The declaration gives the name.
pub(crate) fn intrinsic_method(
    ctx: &SemaContext,
    ty: &Ty,
    name: &str,
    is_static: bool,
    where_env: &WhereEnv,
) -> Option<(WellKnown, WellKnown)> {
    intrinsic_methods().find(|(required, method)| {
        ctx.funcs
            .get(&method.def_id())
            .is_some_and(|sig| sig.name == name && sig.is_static == is_static)
            && satisfies_trait(ctx, ty, required.def_id(), where_env)
    })
}

/// Checks derived `Send` conformance for any semantic type (`guide/src/isolation-and-sending.md#value-sharing-with-send`).
pub fn is_ty_send(ctx: &SemaContext, ty: &Ty, where_env: &WhereEnv) -> bool {
    let norm = where_env.normalize(ctx, ty);
    match &norm {
        Ty::Error | Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
        // A plain function type admits mutable captures. `& Send` was checked
        // where the closure was converted to it.
        Ty::Fn { is_send, .. } => *is_send,
        Ty::Existential { is_send, .. } => *is_send,
        Ty::Param { .. } | Ty::AssocProj { .. } => {
            where_env.has_bound(ctx, &norm, WellKnown::Send.def_id())
        }
        Ty::Array(_)
        | Ty::Set(_)
        | Ty::Optional(_)
        | Ty::Dict(..)
        | Ty::Result { .. }
        | Ty::Tuple(_)
        | Ty::Struct { .. }
        | Ty::Class { .. }
        | Ty::Enum { .. }
        | Ty::Opaque { .. } => {
            is_ty_send_visiting(ctx, &norm, where_env, &mut StoredFields::default())
        }
        Ty::SelfTy | Ty::Infer(_) => false,
    }
}

/// A declared type answers from its facts. The isolation pass has not derived
/// those of this package while its bodies are checked, so what the type stores
/// decides until then.
///
/// That includes the imported types that it stores. The facts of `Slot<E>`
/// refuse a field of type `E.Conn`, but the holder of a `Slot<Notes>` names
/// the implementation, and the type that it chose may be `Send`.
fn is_ty_send_visiting(
    ctx: &SemaContext,
    ty: &Ty,
    where_env: &WhereEnv,
    visiting: &mut StoredFields,
) -> bool {
    let check =
        |part: &Ty, path: &mut StoredFields| is_ty_send_visiting(ctx, part, where_env, path);
    match ty {
        Ty::Struct { def, args }
        | Ty::Class { def, args }
        | Ty::Enum { def, args }
        | Ty::Opaque { def, args } => {
            let nominal = || ctx.type_facts.get(def).filter(|_| !visiting.in_holder());
            let handle = ctx.opaques.get(def).map(|opaque| &opaque.facts);
            if let Some(facts) = handle.or_else(nominal) {
                facts.is_send_for(args, |arg| check(arg, visiting))
            } else if let Some(class) = ctx.classes.get(def) {
                crate::isolation::class_sharing(ctx, class).allows(|| visiting.all(ctx, ty, check))
            } else {
                visiting.all(ctx, ty, check)
            }
        }
        Ty::Array(_)
        | Ty::Set(_)
        | Ty::Optional(_)
        | Ty::Dict(..)
        | Ty::Result { .. }
        | Ty::Tuple(_) => ty.all_children(|part| check(part, visiting)),
        _ => is_ty_send(ctx, ty, where_env),
    }
}

/// Primitive and container conformances. Resolve component bounds in the
/// same environment as the outer type, including handwritten implementations.
pub fn satisfies_builtin_trait(
    ty: &Ty,
    wk: WellKnown,
    satisfies: impl Fn(&Ty, DefId) -> bool,
) -> bool {
    let part = |part: &Ty| satisfies(part, wk.def_id());
    match wk {
        WellKnown::Display => match ty {
            // An error parameter can be `Never`, as in `TimeoutError<Never>`.
            Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
            Ty::Enum { args, .. } if ty.is_prelude_error() => args.iter().all(part),
            _ => ty.is_unicode_scalar(),
        },
        WellKnown::Debug => match ty {
            _ if ty.is_unicode_scalar() || ty.is_range() => true,
            Ty::Enum { args, .. } if ty.is_prelude_enum() => args.iter().all(part),
            Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
            Ty::Optional(_) | Ty::Array(_) | Ty::Set(_) | Ty::Dict(..) | Ty::Result { .. } => {
                ty.all_children(part)
            }
            _ => false,
        },
        WellKnown::Equatable => match ty {
            Ty::Void | Ty::Never | Ty::String => true,
            _ if ty.has_scalar_equality() => true,
            Ty::Optional(_)
            | Ty::Array(_)
            | Ty::Set(_)
            | Ty::Dict(..)
            | Ty::Result { .. }
            | Ty::Tuple(_) => ty.all_children(part),
            // Prelude cases have only primitive fields, other prelude errors
            // or a payload supplied by a type argument.
            Ty::Enum { args, .. } if ty.is_prelude_enum() => args.iter().all(part),
            _ => false,
        },
        WellKnown::Hashable => match ty {
            Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
            Ty::Optional(_) | Ty::Array(_) | Ty::Set(_) | Ty::Tuple(_) => ty.all_children(part),
            _ => false,
        },
        WellKnown::Comparable => match ty {
            Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
            Ty::Optional(_) | Ty::Array(_) | Ty::Tuple(_) => ty.all_children(part),
            _ => false,
        },
        WellKnown::Addable
        | WellKnown::Additive
        | WellKnown::Signed
        | WellKnown::Multiplicative
        | WellKnown::Divisible
        | WellKnown::Remainder
        | WellKnown::Zero => crate::operators::builtin(wk, ty),
        WellKnown::Encode | WellKnown::Decode => match ty {
            Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
            Ty::Optional(_) | Ty::Array(_) => ty.all_children(part),
            Ty::Dict(k, v) => *k.as_ref() == Ty::String && part(v),
            _ => false,
        },
        WellKnown::Cursor => is_iter_projection(ty),
        WellKnown::Sequence => {
            (builtin_iterable_item(ty).is_some()
                && ty.nominal_def() != Some(WellKnown::Stream.def_id()))
                || satisfies(ty, WellKnown::Cursor.def_id())
        }
        WellKnown::Iterable => {
            builtin_iterable_item(ty).is_some() || satisfies(ty, WellKnown::Sequence.def_id())
        }
        _ => false,
    }
}
