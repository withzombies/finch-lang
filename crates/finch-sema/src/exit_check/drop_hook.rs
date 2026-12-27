//! Checks `Drop.drop` and the methods behind operators.

use std::collections::HashSet;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};

use super::emit_exit_violation_diag;
use crate::collect::SemaContext;
use crate::hir::{
    ExitViolationKind, HirAssignTarget, HirBlock, HirExpr, HirExprKind, HirFunction, HirStmt,
    HirStmtKind,
};
use crate::ids::LocalId;
use crate::visit;

/// A sign must not hide a wait: the method behind an operator cannot
/// suspend, block a worker or start a task. It may allocate and may trap.
pub(super) fn verify_operator(ctx: &SemaContext, method: &HirFunction, bag: &mut DiagnosticBag) {
    use ExitViolationKind::{BlocksWorker, Parks, PendingParLetJoin, SpawnsChild};
    let Some(required) = method
        .trait_def
        .filter(|&def| crate::operators::TRAITS.iter().any(|wk| wk.def_id() == def))
    else {
        return;
    };
    let Some(sum) = ctx.exit_summaries.get(&method.def_id) else {
        return;
    };
    let does = if sum.can_park {
        "can suspend"
    } else if sum.can_block {
        "can block a worker thread"
    } else if sum.can_spawn {
        "can start a task"
    } else {
        return;
    };
    let mut error = Diagnostic::error(format!(
        "`{}.{}` {does}",
        ctx.def_name(required),
        method.name
    ))
    .with_code(codes::E0446)
    .with_primary_label(
        method.span,
        "the method behind an operator must not wait, block or start a task",
    );
    for reason in &sum.reasons {
        if matches!(
            reason.kind,
            Parks | PendingParLetJoin | BlocksWorker | SpawnsChild
        ) {
            let chain = reason.call_chain.join(" -> ");
            error = error.with_note(if reason.call_chain.len() > 1 {
                format!("{} ({chain})", reason.detail)
            } else {
                reason.detail.clone()
            });
        }
    }
    bag.emit(error);
}

/// Verifies `impl Drop for Class` `drop()` hook:
/// 1. Full `onExit` exit-safety checks (`ctx.exit_summaries[m.def_id].is_exit_safe()`).
/// 2. Prevents `self` resurrection (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`):
///    allows `self.field` reads/calls, rejects passing/storing/returning/capturing bare `self`!
pub(super) fn verify_drop_hook(ctx: &SemaContext, m: &HirFunction, bag: &mut DiagnosticBag) {
    if let Some(sum) = ctx.exit_summaries.get(&m.def_id)
        && !sum.is_exit_safe()
    {
        emit_exit_violation_diag("Drop.drop", m.span, sum, bag);
    }

    let Some(body) = &m.body else {
        return;
    };
    let Some(self_loc) = m.locals.iter().find(|l| l.is_self).map(|l| l.id) else {
        return;
    };
    check_no_self_resurrection_block(body, self_loc, bag);
}

fn check_no_self_resurrection_block(blk: &HirBlock, self_loc: LocalId, bag: &mut DiagnosticBag) {
    let mut checker = SelfResurrectionChecker {
        self_loc,
        allowed_field_receivers: HashSet::new(),
        bag,
    };
    visit::visit_block(blk, &mut checker);
}

struct SelfResurrectionChecker<'a> {
    self_loc: LocalId,
    /// Expression pointers of `self` receivers that belong directly to a stored
    /// field assignment target (`self.field = ...`), exempted when `visit_stmt`
    /// walks `HirAssignTarget::Field`.
    allowed_field_receivers: HashSet<usize>,
    bag: &'a mut DiagnosticBag,
}

impl SelfResurrectionChecker<'_> {
    fn allow_direct_self_field_targets(&mut self, target: &HirAssignTarget) {
        match target {
            HirAssignTarget::Field { receiver, .. } => {
                if matches!(receiver.kind, HirExprKind::Local(loc) if loc == self.self_loc) {
                    self.allowed_field_receivers
                        .insert(std::ptr::from_ref(receiver.as_ref()) as usize);
                }
            }
            HirAssignTarget::Tuple(parts) => {
                for part in parts {
                    self.allow_direct_self_field_targets(part);
                }
            }
            HirAssignTarget::Index { .. }
            | HirAssignTarget::Local(_)
            | HirAssignTarget::Wildcard => {}
        }
    }

    fn emit_resurrection(&mut self, span: Span) {
        self.bag.emit(
            Diagnostic::error("cannot retain, return, pass, or capture `self` inside `Drop.drop()`")
                .with_code(codes::E0431)
                .with_primary_label(span, "resurrection of dying `self` is forbidden")
                .with_help(
                    "access initialized fields directly (e.g. `self.slot.disable()`) instead of passing `self`",
                ),
        );
    }
}

impl visit::Visitor<'_> for SelfResurrectionChecker<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        if let HirStmtKind::Assign { target, .. } = &stmt.kind {
            self.allow_direct_self_field_targets(target);
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::FieldAccess { receiver, .. } if matches!(receiver.kind, HirExprKind::Local(loc) if loc == self.self_loc) =>
            {
                // Direct stored field access `self.field` is legal; skip walking the bare `self` local.
                false
            }
            HirExprKind::Local(loc) if *loc == self.self_loc => {
                let addr = std::ptr::from_ref(expr) as usize;
                if !self.allowed_field_receivers.remove(&addr) {
                    self.emit_resurrection(expr.span);
                }
                false
            }
            HirExprKind::Move { local, .. } if *local == self.self_loc => {
                self.emit_resurrection(expr.span);
                false
            }
            HirExprKind::Closure { captures, .. } => {
                let mut captured_self = false;
                for cap in captures {
                    if cap.local == self.self_loc {
                        captured_self = true;
                        self.bag.emit(
                            Diagnostic::error(
                                "cannot capture `self` in a closure inside `Drop.drop()`",
                            )
                            .with_code(codes::E0431)
                            .with_primary_label(
                                cap.span,
                                "capturing `self` could resurrect the dying instance",
                            ),
                        );
                    }
                }
                !captured_self
            }
            _ => true,
        }
    }
}
