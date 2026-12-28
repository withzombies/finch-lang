//! Statements that are left out, replaced or stored another way.

use finch_diagnostics::Span;
use finch_sema::Ty;
use finch_sema::hir::{AssignOp, HirAssignTarget, HirExpr, HirExprKind, HirStmt, HirStmtKind};

use super::{Body, nothing};
use crate::build;
use crate::convert::{assignment, known};
use crate::interface::{Form, Place, Statement, What};
use crate::unchanged::{can_leave_out, is_part_of_hash};

impl Body<'_, '_> {
    /// Whether the walk came to a copy of a statement that has its forms already.
    fn is_copy(&mut self, span: Span) -> bool {
        match self.copies.get_mut(&span) {
            Some(left) if *left > 0 => {
                *left -= 1;
                true
            }
            _ => false,
        }
    }

    /// Whether `expr` is a call, also with a `?`, that a test could miss.
    fn is_call(&self, expr: &HirExpr) -> bool {
        let call = match &expr.kind {
            HirExprKind::Propagate(inner) => inner,
            _ => expr,
        };
        match &call.kind {
            HirExprKind::Call { target, .. } => {
                let stays = self.is_hash && is_part_of_hash(target);
                !stays && !expr.ty.is_never() && can_leave_out(target, self.module, self.tools)
            }
            _ => false,
        }
    }

    /// `x += e`
    pub(super) fn update(&mut self, stmt: &mut HirStmt) {
        let HirStmtKind::Assign { op, value, .. } = &stmt.kind else {
            return;
        };
        if self.is_copy(stmt.span) {
            return;
        }
        let Some(operator) = op.binary().and_then(known) else {
            return;
        };
        if self.nodes.update(stmt.span) != Some(*op) {
            return;
        }
        let text = self.forms.text(stmt.span);
        let place = Place::new(What::Update(operator), &text);
        let tools = &self.tools;
        let ty = &value.ty;
        let forms = self.forms.of(
            stmt.span,
            place,
            |form| {
                assignment(form)
                    .is_some_and(|op| op.binary().is_none_or(|op| tools.has_operator(op, ty)))
            },
            |form| assignment(form).map_or("", AssignOp::text).to_owned(),
        );
        let others: Vec<_> = forms
            .into_iter()
            .filter_map(|(number, form)| Some((number, assignment(form)?)))
            .collect();
        if others.is_empty() {
            return;
        }
        *self.copies.entry(stmt.span).or_default() += others.len() + 1;
        let span = stmt.span;
        let written = std::mem::replace(
            stmt,
            HirStmt {
                kind: HirStmtKind::Break,
                span,
            },
        );
        *stmt = build::update(self.build(span), written, others);
    }

    /// A statement that can be left out, or a jump.
    pub(super) fn other_statement(&mut self, stmt: &mut HirStmt) {
        let (statement, span) = match &stmt.kind {
            HirStmtKind::Expr(call) if self.is_call(call) => (Statement::Call, call.span),
            HirStmtKind::Assign {
                target: HirAssignTarget::Wildcard,
                value,
                ..
            } if self.is_call(value) => (Statement::Call, stmt.span),
            HirStmtKind::Assign { target, .. } if self.can_keep(target) => {
                (Statement::Store, stmt.span)
            }
            HirStmtKind::For { .. } => (Statement::Loop, stmt.span),
            HirStmtKind::Continue => (Statement::Continue, stmt.span),
            _ => return,
        };
        if self.nodes.statement(span) != Some(statement) || self.is_copy(span) {
            return;
        }
        // The kinds of the catalog have one form each for a statement.
        let Some((number, form)) = self.statement_forms(statement, span).pop() else {
            return;
        };
        self.copies.insert(span, 1);
        let other = match form {
            Form::Break => Some(HirStmtKind::Break),
            _ => None,
        };
        let written = std::mem::replace(
            stmt,
            HirStmt {
                kind: HirStmtKind::Break,
                span,
            },
        );
        *stmt = build::instead(&self.build(span), number, other, written);
    }

    fn statement_forms(&mut self, statement: Statement, span: Span) -> Vec<(u32, Form)> {
        let text = self.forms.text(span);
        let place = Place::new(What::Statement(statement), &text);
        self.forms.of(
            span,
            place,
            |form| matches!(form, Form::LeftOut | Form::Break),
            |form| match form {
                Form::Break => "break".to_owned(),
                _ => String::new(),
            },
        )
    }

    /// Whether `target` has a value before the assignment, so that it can stay.
    fn can_keep(&self, target: &HirAssignTarget) -> bool {
        match target {
            HirAssignTarget::Local(local) => !self.open.contains(local),
            // An `init` gives each field its first value.
            HirAssignTarget::Field { .. } => !self.is_init,
            HirAssignTarget::Index { .. } => true,
            HirAssignTarget::Tuple(parts) => parts.iter().all(|part| self.can_keep(part)),
            HirAssignTarget::Wildcard => true,
        }
    }

    /// A call at the end of a block without a value.
    pub(super) fn last_call(&mut self, tail: &mut HirExpr) {
        let span = tail.span;
        let is_written = self.nodes.statement(span) == Some(Statement::Call);
        if !is_written || tail.ty != Ty::Void || !self.is_call(tail) || self.is_copy(span) {
            return;
        }
        if let Some((number, _)) = self.statement_forms(Statement::Call, span).pop() {
            self.copies.insert(span, 1);
            let written = std::mem::replace(tail, nothing(span));
            *tail = build::left_out(&self.build(span), number, written);
        }
    }
}
