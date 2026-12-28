//! Which expressions of a typed body a person wrote.
//!
//! The typed tree does not say it: a default argument, a derived `copy` and
//! `x?.y` all put nodes there. The tree of the parser does, and a typed
//! expression keeps the span of the one that it came from. So a typed node
//! counts only if the parser has a node of the same sort with the same span.

use std::collections::{HashMap, HashSet};

use finch_diagnostics::Span;
use finch_syntax::ast::visit::{self, Visitor};
use finch_syntax::ast::{
    AssignOp, BinaryOp, Block, Expr, ExprKind, IfCondition, Stmt, StmtKind, UnaryOp,
};

/// What the parser found at a span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Binary {
        op: BinaryOp,
        first: Span,
        second: Span,
    },
    Unary {
        op: UnaryOp,
        operand: Span,
    },
    Truth,
    Number,
}

#[derive(Default)]
pub(crate) struct WrittenNodes {
    expressions: HashMap<Span, Source>,
    updates: HashMap<Span, AssignOp>,
    conditions: HashSet<Span>,
}

impl WrittenNodes {
    pub(crate) fn of(body: &Block) -> Self {
        let mut nodes = Self::default();
        nodes.visit_block(body);
        nodes
    }

    pub(crate) fn expression(&self, span: Span) -> Option<Source> {
        self.expressions.get(&span).copied()
    }

    /// The operator of the compound assignment at `span`.
    pub(crate) fn update(&self, span: Span) -> Option<AssignOp> {
        self.updates.get(&span).copied()
    }

    pub(crate) fn is_condition(&self, span: Span) -> bool {
        self.conditions.contains(&span)
    }

    fn condition(&mut self, expr: &Expr) {
        self.conditions.insert(without_parentheses(expr).span);
    }
}

fn is_endless(conditions: &[IfCondition]) -> bool {
    matches!(conditions, [IfCondition::Expr(expr)]
        if matches!(without_parentheses(expr).kind, ExprKind::BoolLit(true)))
}

/// The type checker drops parentheses and keeps the span of what they hold.
fn without_parentheses(mut expr: &Expr) -> &Expr {
    while let ExprKind::Grouped(inner) = &expr.kind {
        expr = inner;
    }
    expr
}

impl<'ast> Visitor<'ast> for WrittenNodes {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match &stmt.kind {
            StmtKind::Assign { op, .. } => {
                self.updates.insert(stmt.span, *op);
            }
            // `while true` decides nothing. Only what is in it can end the loop,
            // and what follows depends on that.
            StmtKind::While { conditions, body } if is_endless(conditions) => {
                return self.visit_block(body);
            }
            _ => {}
        }
        visit::walk_stmt(self, stmt);
    }

    fn visit_condition(&mut self, condition: &'ast IfCondition) {
        if let IfCondition::Expr(expr) = condition {
            self.condition(expr);
        }
        visit::walk_condition(self, condition);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        let source = match &expr.kind {
            ExprKind::Binary { op, lhs, rhs } => Some(Source::Binary {
                op: *op,
                first: lhs.span,
                second: rhs.span,
            }),
            ExprKind::Unary { op, operand } => Some(Source::Unary {
                op: *op,
                operand: operand.span,
            }),
            ExprKind::BoolLit(_) => Some(Source::Truth),
            ExprKind::IntLit { .. } | ExprKind::FloatLit { .. } => Some(Source::Number),
            ExprKind::Match { arms, .. } => {
                for guard in arms.iter().filter_map(|arm| arm.guard.as_ref()) {
                    self.condition(guard);
                }
                None
            }
            // Only a test has one, and it is a claim of the test.
            ExprKind::Check { .. } => return,
            _ => None,
        };
        if let Some(source) = source {
            self.expressions.insert(expr.span, source);
        }
        visit::walk_expr(self, expr);
    }
}
