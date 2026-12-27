//! Semantic checks for storage with exactly one owner. Calls borrow raw
//! storage unless a checked callee requires a transfer. Ownership and the
//! lifetime of those borrows are handled in `ownership`.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};

use crate::collect::SemaContext;
use crate::ty::Ty;

/// Work with borrowed field types. No materialized payload list is required.
pub(crate) fn first_noncopyable<'a>(types: impl IntoIterator<Item = &'a Ty>) -> Option<&'a Ty> {
    types.into_iter().find(|ty| ty.is_noncopyable())
}

/// Immediate children that would need to support copying. Function types
/// describe a borrow contract, not an aggregate containing their arguments.
/// A class owns its own fields and a copy of its reference never copies them.
/// Generic substitutions must still be copyable, including for classes.
pub(crate) fn noncopyable_payload(ty: &Ty) -> Option<&Ty> {
    match ty {
        Ty::Array(t) | Ty::Optional(t) | Ty::Set(t) => t.is_noncopyable().then_some(t),
        Ty::Dict(k, v) | Ty::Result { ok: k, err: v } => {
            first_noncopyable([k.as_ref(), v.as_ref()])
        }
        Ty::Tuple(fields) => first_noncopyable(fields.iter().map(|f| &f.ty)),
        Ty::Struct { args, .. }
        | Ty::Enum { args, .. }
        | Ty::Opaque { args, .. }
        | Ty::Class { args, .. } => first_noncopyable(args),
        _ => None,
    }
}

pub(crate) fn storage_error(ctx: &SemaContext, ty: &Ty, span: Span, context: &str) -> Diagnostic {
    Diagnostic::error(format!(
        "{context} cannot store noncopyable `{}`",
        ctx.display_ty(ty)
    ))
    .with_code(codes::E0440)
    .with_primary_label(span, "this would allow copying the storage")
    .with_help("store it in a `let` field of a class or actor and copy a reference to that owner")
}

pub(crate) fn check_type_argument(
    ctx: &SemaContext,
    ty: &Ty,
    span: Span,
    name: &str,
    bag: &mut DiagnosticBag,
) {
    if ty.is_noncopyable() {
        bag.emit(Diagnostic::error(format!(
            "noncopyable `{}` cannot be substituted for generic parameter `{name}`", ctx.display_ty(ty)
        )).with_code(codes::E0441)
          .with_primary_label(span, "generic arguments must be copyable, even with a `Send` bound")
          .with_help("pass a reference to the owner, or declare the concrete storage type as a borrowed parameter"));
    }
}

/// Raw storage can only be newly owned when every reachable value comes
/// from a typed, statically checked constructor or factory invocation.
pub(crate) fn fresh_storage(value: &crate::HirExpr) -> bool {
    use crate::{CallTarget, HirExprKind};
    match &value.kind {
        HirExprKind::Call {
            target: CallTarget::Direct { .. } | CallTarget::TraitConformance { .. },
            ..
        } => true,
        HirExprKind::Block(block) => block.tail_expr.as_deref().is_some_and(fresh_storage),
        HirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            then_branch.tail_expr.as_deref().is_some_and(fresh_storage)
                && else_branch.as_deref().is_some_and(fresh_storage)
        }
        HirExprKind::Match { arms, .. } => arms.iter().all(|a| fresh_storage(&a.body)),
        _ => value.ty.is_never() || value.ty.is_error(),
    }
}
