//! Methods that only replace fields, such as
//! `func adding(_ x: Int) -> Order { self.copy(items: self.items.appending(x)) }`.
//!
//! The compiler evaluates such a body in its caller, where the old value can
//! give up its collection. `finch lint` uses the same test to find the
//! methods that cannot.

use crate::LocalId;
use crate::hir::{CallTarget, FuncKind, HirExpr, HirExprKind, HirFunction, HirStmtKind};

pub struct StructCopy<'e> {
    pub receiver: &'e HirExpr,
    /// The declaration index of the field each argument replaces.
    pub supplied: &'e [usize],
    pub args: &'e [HirExpr],
}

/// The parts of a synthesized `copy` call.
pub fn struct_copy(expr: &HirExpr) -> Option<StructCopy<'_>> {
    let HirExprKind::Call {
        receiver: Some(receiver),
        target: CallTarget::StructCopy {
            supplied_fields, ..
        },
        args,
        ..
    } = &expr.kind
    else {
        return None;
    };
    Some(StructCopy {
        receiver,
        supplied: supplied_fields,
        args,
    })
}

/// An expression that means the same in any function: it cannot return,
/// bind a name or capture one.
fn is_portable(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::IntLit { .. }
        | HirExprKind::FloatLit(_)
        | HirExprKind::BoolLit(_)
        | HirExprKind::NilLit
        | HirExprKind::StringLit(_)
        | HirExprKind::Local(_)
        | HirExprKind::ModuleLet(_)
        | HirExprKind::EnumUnit { .. } => true,
        HirExprKind::Tuple(items) | HirExprKind::ArrayLit(items) => items.iter().all(is_portable),
        HirExprKind::Unary { operand, .. } => is_portable(operand),
        HirExprKind::Binary { lhs, rhs, .. } => is_portable(lhs) && is_portable(rhs),
        HirExprKind::FieldAccess { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
            is_portable(receiver)
        }
        HirExprKind::Index {
            receiver, index, ..
        } => is_portable(receiver) && is_portable(index),
        HirExprKind::BoxExistential { inner, .. } => is_portable(inner),
        HirExprKind::Call {
            callee: None,
            receiver,
            args,
            ..
        } => receiver.as_deref().is_none_or(is_portable) && args.iter().all(is_portable),
        _ => false,
    }
}

/// The `self` binding and the copy, if that is the whole body and it names
/// nothing but its own parameters.
pub fn single_copy(function: &HirFunction) -> Option<(LocalId, StructCopy<'_>)> {
    if function.kind != FuncKind::InherentMethod
        || function.is_static
        || function.locals.len() != function.params.len() + 1
        || function
            .locals
            .iter()
            .any(|local| local.needs_mutable_box || local.is_sending)
    {
        return None;
    }
    let body = function.body.as_ref()?;
    let result = match (body.stmts.as_slice(), &body.tail_expr) {
        ([], Some(tail)) => &**tail,
        ([only], None) => match &only.kind {
            HirStmtKind::Return(Some(value)) => value,
            _ => return None,
        },
        _ => return None,
    };
    let self_id = function.locals.iter().find(|local| local.is_self)?.id;
    let copy = struct_copy(result)?;
    let from_self = matches!(copy.receiver.kind, HirExprKind::Local(id) if id == self_id);
    (from_self && copy.args.iter().all(is_portable)).then_some((self_id, copy))
}
