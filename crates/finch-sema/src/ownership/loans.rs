//! Which types can hold a borrow, a lent body or a supervisor.

use super::BorrowKind;
use super::references::References;
use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::ids::{DefId, WellKnown};
use crate::isolation::StoredFields;
use crate::ty::Ty;

/// Only `http` declares the type that a call lends to its callback. A
/// `BodyReader` of the program has ordinary rules.
fn is_response_body(ty: &Ty) -> bool {
    ty.nominal_def() == Some(WellKnown::BodyReader.def_id())
}

/// Whether a callback that receives a `ty` borrows a body. A type of the program
/// with a reader in one of its fields is an ordinary value: whoever puts a
/// borrowed reader into one keeps the loan of that reader.
pub(super) fn carries_response_body(ty: &Ty) -> bool {
    match ty {
        Ty::Optional(t) | Ty::Set(t) | Ty::Array(t) => carries_response_body(t),
        Ty::Result { ok: k, err: v } | Ty::Dict(k, v) => {
            carries_response_body(k) || carries_response_body(v)
        }
        Ty::Tuple(fields) => fields.iter().any(|f| carries_response_body(&f.ty)),
        _ => is_response_body(ty),
    }
}

pub(super) fn response_body_loan_params(fn_ty: &Ty) -> Vec<usize> {
    let Ty::Fn { params, .. } = fn_ty else {
        return Vec::new();
    };
    params
        .iter()
        .enumerate()
        .filter_map(|(idx, pty)| carries_response_body(pty).then_some(idx))
        .collect()
}

pub(super) fn takes_response_body_callback(ctx: &SemaContext, def: DefId) -> bool {
    ctx.funcs.get(&def).is_some_and(|sig| {
        sig.params
            .iter()
            .any(|p| !response_body_loan_params(&p.ty).is_empty())
    })
}

pub(super) fn may_hold_borrow(
    ctx: &SemaContext,
    references: &References,
    env: &WhereEnv,
    kind: BorrowKind,
    ty: &Ty,
    visiting: &mut StoredFields,
) -> bool {
    if !references.carries(ty) {
        return false;
    }
    if kind == BorrowKind::Supervisor && ty.is_scope() {
        return true;
    }
    if kind == BorrowKind::Traversal
        && (is_response_body(ty)
            || crate::traits::satisfies_trait(ctx, ty, WellKnown::Cursor.def_id(), env))
    {
        return true;
    }
    let holds =
        |ty: &Ty, path: &mut StoredFields| may_hold_borrow(ctx, references, env, kind, ty, path);
    match ty {
        Ty::Fn { .. } | Ty::Param { .. } | Ty::SelfTy | Ty::Existential { .. } => true,
        Ty::AssocProj {
            trait_def,
            assoc_name,
            ..
        } => *trait_def != WellKnown::Cursor.def_id() || assoc_name != "Item",
        Ty::Optional(t) | Ty::Set(t) | Ty::Array(t) => holds(t, visiting),
        Ty::Result { ok: k, err: v } | Ty::Dict(k, v) => holds(k, visiting) || holds(v, visiting),
        Ty::Tuple(fields) => fields.iter().any(|f| holds(&f.ty, visiting)),
        Ty::Class { .. } | Ty::Struct { .. } | Ty::Enum { .. } => visiting.any(ctx, ty, holds),
        // A lazy stream retains its source, even after mapping to a
        // different item type. Other opaque handles such as Service<State>
        // have no stored supervisor merely because State mentions Scope.
        Ty::Opaque { def, args } => match kind {
            BorrowKind::Supervisor => *def == WellKnown::Stream.def_id(),
            BorrowKind::Traversal => args.iter().any(|t| holds(t, visiting)),
        },
        _ => false,
    }
}
