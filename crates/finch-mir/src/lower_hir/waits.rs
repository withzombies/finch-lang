//! Find a child whose parent has nothing left to do but wait.
//!
//! Such a child can run on its parent's stack. The parent saves a task and
//! gives up no overlap. Between the launch and the first read of this child
//! it may only read values, including the answers of earlier children.
//! A call or an allocation could overlap with the child, so either one
//! keeps the child on a stack of its own.
//!
//! The same holds for a `scope.spawn` that ends the body of `withScope`.
use std::collections::HashSet;

use finch_diagnostics::Span;
use finch_sema::hir::{HirAssignTarget, HirCondition, HirStringPart};
use finch_sema::{
    CallTarget, HirBlock, HirExpr, HirExprKind, HirStmtKind, LocalId as SemaLocalId, Ty, WellKnown,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Next {
    /// The value is ready or belongs to another child. Keep looking.
    Read,
    /// The parent needs this child now.
    Waits,
    /// The parent could make progress of its own.
    Works,
}

impl Next {
    fn then(self, next: impl FnOnce() -> Self) -> Self {
        if self == Self::Read { next() } else { self }
    }

    /// The operation after its operands is work unless they already wait.
    fn before_work(self) -> Self {
        self.then(|| Self::Works)
    }
}

/// `index` is the position of the `par let` that binds `child`.
pub(super) fn parent_only_waits(block: &HirBlock, index: usize, child: SemaLocalId) -> bool {
    let next = match block.stmts.get(index + 1) {
        Some(stmt) => match &stmt.kind {
            HirStmtKind::Let {
                init: Some(value), ..
            }
            | HirStmtKind::Var {
                init: Some(value), ..
            }
            | HirStmtKind::Assign {
                target: HirAssignTarget::Local(_) | HirAssignTarget::Wildcard,
                value,
                ..
            }
            | HirStmtKind::Return(Some(value))
            | HirStmtKind::Expr(value) => expr(value, child),
            HirStmtKind::Guard { conditions, .. } => condition(conditions, child),
            // Leaving the block waits for every child.
            HirStmtKind::Return(None) => Next::Waits,
            _ => Next::Works,
        },
        None => block
            .tail_expr
            .as_ref()
            .map_or(Next::Waits, |value| expr(value, child)),
    };
    next == Next::Waits
}

fn condition(conditions: &[HirCondition], child: SemaLocalId) -> Next {
    conditions.first().map_or(Next::Works, |first| {
        expr(first.value(), child).before_work()
    })
}

fn all<'a>(values: impl IntoIterator<Item = &'a HirExpr>, child: SemaLocalId) -> Next {
    values
        .into_iter()
        .fold(Next::Read, |found, value| found.then(|| expr(value, child)))
}

/// Follow evaluation order. An unlisted expression counts as work, which
/// costs a task and never an opportunity to run in parallel.
fn expr(value: &HirExpr, child: SemaLocalId) -> Next {
    match &value.kind {
        HirExprKind::Local(id) if *id == child => Next::Waits,
        HirExprKind::Local(_)
        | HirExprKind::IntLit { .. }
        | HirExprKind::FloatLit(_)
        | HirExprKind::BoolLit(_)
        | HirExprKind::IsQuiet(_)
        | HirExprKind::NilLit
        | HirExprKind::StringLit(_)
        | HirExprKind::Constant(_)
        | HirExprKind::EnumUnit { .. } => Next::Read,
        HirExprKind::Move { local, .. } if *local == child => Next::Waits,
        HirExprKind::Unary { operand, .. } => expr(operand, child),
        HirExprKind::FieldAccess { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
            expr(receiver, child)
        }
        // The right side of `&&`, `||` and `??` can be skipped. If it waits
        // or works, the parent may go on working while the child runs. A
        // right side that only reads leaves the parent nothing to do.
        HirExprKind::Binary { op, lhs, rhs } if op.is_lazy() => {
            expr(lhs, child).then(|| match expr(rhs, child) {
                Next::Read => Next::Read,
                Next::Waits | Next::Works => Next::Works,
            })
        }
        // Comparing or joining larger values can take real time.
        HirExprKind::Binary { lhs, rhs, .. } => {
            let operands = all([&**lhs, &**rhs], child);
            if scalar(lhs) && scalar(rhs) {
                operands
            } else {
                operands.before_work()
            }
        }
        HirExprKind::Tuple(items) => all(items, child),
        HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
        } => {
            let operands = all(
                callee
                    .as_deref()
                    .into_iter()
                    .chain(receiver.as_deref())
                    .chain(args),
                child,
            );
            if matches!(target, CallTarget::EnumVariant { .. }) {
                operands
            } else {
                operands.before_work()
            }
        }
        HirExprKind::ArrayLit(items) => all(items, child).before_work(),
        HirExprKind::Index {
            receiver, index, ..
        } => all([&**receiver, &**index], child).before_work(),
        HirExprKind::Propagate(inner)
        | HirExprKind::ForceUnwrap(inner)
        | HirExprKind::ConvertFunction(inner)
        | HirExprKind::BoxExistential { inner, .. }
        | HirExprKind::ComputedPropAccess {
            receiver: inner, ..
        }
        | HirExprKind::Match { subject: inner, .. }
        | HirExprKind::Check { expr: inner, .. } => expr(inner, child).before_work(),
        HirExprKind::If { conditions, .. } => condition(conditions, child),
        HirExprKind::InterpolatedString(parts) => parts
            .iter()
            .find_map(|part| match part {
                HirStringPart::Literal(_) => None,
                HirStringPart::Formatted(field) => Some(expr(&field.value, child)),
            })
            .map_or(Next::Works, Next::before_work),
        _ => Next::Works,
    }
}

fn scalar(value: &HirExpr) -> bool {
    matches!(value.ty, Ty::Bool | Ty::Int(_) | Ty::Float64)
}

/// Collect each `scope.spawn` after which this `withScope` body is over.
pub(super) fn last_spawns(body: &HirExpr, found: &mut HashSet<Span>) {
    if let HirExprKind::Closure { params, body, .. } = &body.kind
        && let Some(scope) = params.first()
    {
        last_in_block(body, scope.local_id, found);
    }
}

fn last_in_block(block: &HirBlock, scope: SemaLocalId, found: &mut HashSet<Span>) {
    // Leaving a block with a `par let` waits for that child first. It might
    // depend on the spawned one, which nobody would have started.
    if block
        .stmts
        .iter()
        .any(|stmt| matches!(stmt.kind, HirStmtKind::ParLet { .. }))
    {
        return;
    }
    match (
        block.tail_expr.as_deref(),
        block.stmts.last().map(|stmt| &stmt.kind),
    ) {
        (Some(value), _) | (None, Some(HirStmtKind::Expr(value))) => {
            last_in_expr(value, scope, found);
        }
        _ => {}
    }
}

fn last_in_expr(value: &HirExpr, scope: SemaLocalId, found: &mut HashSet<Span>) {
    match &value.kind {
        HirExprKind::Call {
            receiver: Some(receiver),
            target: CallTarget::Direct { def_id, .. },
            args,
            ..
        } if *def_id == WellKnown::ScopeSpawnMethod.def_id()
            && matches!(receiver.kind, HirExprKind::Local(id) if id == scope)
            && matches!(args.as_slice(), [arg] if matches!(arg.kind, HirExprKind::Closure { .. })) =>
        {
            found.insert(value.span);
        }
        HirExprKind::Block(block) => last_in_block(block, scope, found),
        HirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            last_in_block(then_branch, scope, found);
            if let Some(other) = else_branch {
                last_in_expr(other, scope, found);
            }
        }
        HirExprKind::Match { arms, .. } => {
            for arm in arms {
                last_in_expr(&arm.body, scope, found);
            }
        }
        _ => {}
    }
}
