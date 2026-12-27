//! The variables behind an expression.

use std::collections::HashSet;

use crate::LocalId;
use crate::hir::{
    HirAssignTarget, HirCondition, HirExpr, HirExprKind, HirPattern, HirStmt, HirStmtKind,
};
use crate::visit::{Visitor, visit_expr};

/// The variables that an expression declares, and those that it uses.
#[derive(Default)]
pub struct Names {
    pub declared: HashSet<LocalId>,
    /// In the order of the first use.
    pub used: Vec<LocalId>,
    /// The variables that it assigns, also in part, or moves away. `None` is
    /// a place without a variable.
    pub changed: Vec<Option<LocalId>>,
}

impl Names {
    pub fn of(expr: &HirExpr) -> Self {
        let mut names = Self::default();
        visit_expr(expr, &mut names);
        names
    }

    fn uses(&mut self, id: LocalId) {
        if !self.used.contains(&id) {
            self.used.push(id);
        }
    }

    fn changes(&mut self, target: &HirAssignTarget) {
        match target {
            HirAssignTarget::Local(id) => {
                self.uses(*id);
                self.changed.push(Some(*id));
            }
            HirAssignTarget::Field { receiver, .. } | HirAssignTarget::Index { receiver, .. } => {
                self.changed.push(root(receiver));
            }
            HirAssignTarget::Tuple(parts) => parts.iter().for_each(|part| self.changes(part)),
            HirAssignTarget::Wildcard => {}
        }
    }

    fn conditions(&mut self, conditions: &[HirCondition]) {
        for condition in conditions {
            if let HirCondition::Let { local, .. } = condition {
                self.declared.insert(*local);
            }
        }
    }
}

impl Visitor<'_> for Names {
    fn statement(&mut self, statement: &HirStmt) {
        match &statement.kind {
            HirStmtKind::ParLet { local, .. } => {
                self.declared.insert(*local);
            }
            HirStmtKind::Guard { conditions, .. } | HirStmtKind::While { conditions, .. } => {
                self.conditions(conditions);
            }
            HirStmtKind::Assign { target, .. } => self.changes(target),
            _ => {}
        }
    }

    fn pattern(&mut self, pattern: &HirPattern) {
        pattern.for_each_binding(&mut |id, _| {
            self.declared.insert(id);
        });
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::Local(id) => self.uses(*id),
            HirExprKind::Move { local: id, .. } => {
                self.uses(*id);
                self.changed.push(Some(*id));
            }
            HirExprKind::If { conditions, .. } => self.conditions(conditions),
            HirExprKind::Closure {
                params,
                captures,
                locals,
                ..
            } => {
                self.declared.extend(params.iter().map(|p| p.local_id));
                self.declared.extend(locals.iter().map(|local| local.id));
                for capture in captures {
                    self.uses(capture.local);
                }
            }
            _ => {}
        }
        true
    }
}

/// The variable that a place starts from.
fn root(place: &HirExpr) -> Option<LocalId> {
    match &place.kind {
        HirExprKind::Local(id) => Some(*id),
        HirExprKind::FieldAccess { receiver, .. }
        | HirExprKind::TupleIndex { receiver, .. }
        | HirExprKind::Index { receiver, .. } => root(receiver),
        _ => None,
    }
}
