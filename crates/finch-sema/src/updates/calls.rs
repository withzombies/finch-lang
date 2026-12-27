//! Calls that a caller can evaluate itself.
//!
//! In `shop.order = shop.order.adding(x)` the field still holds the old
//! collection while the call runs, so the callee would have to copy it. If
//! the callee only returns an updated value, the caller can apply the update
//! after the field has given up its claim.

use super::storage::Declarations;
use crate::hir::{
    CallTarget, FuncKind, HirExpr, HirExprKind, HirFunction, HirStmtKind, HirStringPart,
};
use crate::{LocalId, Ty};

/// Calls expanded inside each other. Finch programs rarely nest updates
/// deeper, and a recursive function must not expand forever.
pub const MAX_DEPTH: usize = 4;

pub struct Expansion<'f> {
    pub body: &'f HirExpr,
    /// The callee's name for the receiver and each argument, in order.
    pub params: Vec<LocalId>,
}

/// The receiver and arguments of a call, in evaluation order.
pub fn call_inputs(call: &HirExpr) -> impl Iterator<Item = &HirExpr> {
    let (receiver, args) = match &call.kind {
        HirExprKind::Call { receiver, args, .. } => (receiver.as_deref(), args.as_slice()),
        _ => (None, &[][..]),
    };
    receiver.into_iter().chain(args)
}

/// The names that a function gives to its [`call_inputs`].
pub fn input_names(function: &HirFunction) -> impl Iterator<Item = LocalId> {
    let own = function.locals.iter().filter(|local| local.is_self);
    own.map(|local| local.id)
        .chain(function.params.iter().map(|param| param.local_id))
}

/// The body of `function` if a caller at `depth` can evaluate `call` itself.
/// `passes_unchanged` compares the type of a parameter with an argument. An
/// ordinary call would also convert the argument.
pub fn expansion<'f>(
    call: &HirExpr,
    function: &'f HirFunction,
    depth: usize,
    declarations: &impl Declarations,
    passes_unchanged: impl Fn(&Ty, &HirExpr) -> bool,
) -> Option<Expansion<'f>> {
    let HirExprKind::Call {
        receiver,
        target: CallTarget::Direct {
            static_receiver, ..
        },
        args,
        ..
    } = &call.kind
    else {
        return None;
    };
    let body = single_expression(function)?;
    let has_owner = match receiver.as_deref().map(|value| &value.ty) {
        None => !function.is_static || static_receiver.is_some(),
        Some(Ty::Struct { .. } | Ty::Enum { .. }) => true,
        // An actor has to run its methods in a turn of their own.
        Some(Ty::Class { def, .. }) => declarations
            .class(*def)
            .is_some_and(|class| !class.is_actor()),
        Some(_) => false,
    };
    let params: Vec<_> = input_names(function).collect();
    let matches = params.len() == call_inputs(call).count()
        && function
            .params
            .iter()
            .zip(args)
            .all(|(param, arg)| passes_unchanged(&param.ty, arg));
    (depth < MAX_DEPTH && has_owner && matches).then_some(Expansion { body, params })
}

/// The result of a function whose whole body is one expression that names
/// nothing but its parameters.
pub fn single_expression(function: &HirFunction) -> Option<&HirExpr> {
    let own = match function.kind {
        FuncKind::Free | FuncKind::StaticMethod => 0,
        FuncKind::InherentMethod => usize::from(!function.is_static),
        _ => return None,
    };
    if function.locals.len() != function.params.len() + own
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
    // Any other result type would need a conversion on return.
    (result.ty == function.ret_ty && is_portable(result)).then_some(result)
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
        | HirExprKind::Constant(_)
        | HirExprKind::Local(_)
        | HirExprKind::ModuleLet(_)
        | HirExprKind::EnumUnit { .. }
        | HirExprKind::FuncRef { receiver: None, .. } => true,
        HirExprKind::InterpolatedString(parts) => parts
            .iter()
            .flat_map(HirStringPart::expressions)
            .all(|expr| is_portable(expr)),
        HirExprKind::Tuple(items) | HirExprKind::ArrayLit(items) => items.iter().all(is_portable),
        HirExprKind::DictLit(entries) => entries
            .iter()
            .all(|(key, value)| is_portable(key) && is_portable(value)),
        HirExprKind::Unary { operand, .. } => is_portable(operand),
        HirExprKind::Binary { lhs, rhs, .. } => is_portable(lhs) && is_portable(rhs),
        HirExprKind::FieldAccess { receiver, .. }
        | HirExprKind::TupleIndex { receiver, .. }
        | HirExprKind::ComputedPropAccess { receiver, .. } => is_portable(receiver),
        HirExprKind::Index {
            receiver, index, ..
        } => is_portable(receiver) && is_portable(index),
        HirExprKind::ConvertFunction(inner) | HirExprKind::BoxExistential { inner, .. } => {
            is_portable(inner)
        }
        HirExprKind::Call {
            callee: None,
            receiver,
            args,
            ..
        } => receiver.as_deref().is_none_or(is_portable) && args.iter().all(is_portable),
        _ => false,
    }
}
