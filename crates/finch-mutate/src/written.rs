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
    AssignOp, AssignTarget, BinaryOp, Block, Expr, ExprKind, IfCondition, Stmt, StmtKind, UnaryOp,
};

use crate::interface::Statement;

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
    /// `f()?`
    Try,
    /// A call, a property or a case, which has a name.
    Named,
}

#[derive(Default)]
pub(crate) struct WrittenNodes {
    expressions: HashMap<Span, Source>,
    updates: HashMap<Span, AssignOp>,
    conditions: HashSet<Span>,
    statements: HashMap<Span, Statement>,
    /// Optionals that something asks for their value.
    unwrapped: HashSet<Span>,
    /// Uses of `?.` with a `nil` that has the same effect as one around them.
    covered: HashSet<Span>,
    /// For each loop around the walk, whether it is a `while true`.
    loops: Vec<bool>,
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

    /// The statement at `span`. A call has the span of the call itself, since
    /// it can also be the end of a block.
    pub(crate) fn statement(&self, span: Span) -> Option<Statement> {
        self.statements.get(&span).copied()
    }

    pub(crate) fn is_unwrapped(&self, span: Span) -> bool {
        self.unwrapped.contains(&span)
    }

    /// `if let x = a?.b` asks one question, as `a?.b?.c` does.
    fn unwraps(&mut self, expr: &Expr) {
        let span = expr.without_parentheses().span;
        self.unwrapped.insert(span);
        self.covered.insert(span);
    }

    fn loop_body(&mut self, body: &Block, is_endless: bool) {
        self.loops.push(is_endless);
        self.visit_block(body);
        self.loops.pop();
    }

    fn known_statement(&mut self, stmt: &Stmt) {
        let is_call = |expr: &Expr| match &expr.without_parentheses().kind {
            ExprKind::Call { .. } => true,
            ExprKind::Propagate(inner) => {
                matches!(inner.without_parentheses().kind, ExprKind::Call { .. })
            }
            _ => false,
        };
        let (span, statement) = match &stmt.kind {
            StmtKind::Expr { expr, .. } if is_call(expr) => {
                (expr.without_parentheses().span, Statement::Call)
            }
            StmtKind::Assign {
                op: AssignOp::Assign,
                target,
                value,
            } => match target {
                AssignTarget::Wildcard(_) if is_call(value) => (stmt.span, Statement::Call),
                AssignTarget::Wildcard(_) => return,
                _ => (stmt.span, Statement::Store),
            },
            StmtKind::For { .. } => (stmt.span, Statement::Loop),
            // A `break` could be the only way out of a `while true`, and then
            // the function needs a value after it.
            StmtKind::Continue if self.loops.last() == Some(&false) => {
                (stmt.span, Statement::Continue)
            }
            _ => return,
        };
        self.statements.insert(span, statement);
    }

    fn condition(&mut self, expr: &Expr) {
        self.conditions.insert(expr.without_parentheses().span);
    }
}

impl<'ast> Visitor<'ast> for WrittenNodes {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        self.known_statement(stmt);
        match &stmt.kind {
            StmtKind::Assign { op, .. } => {
                self.updates.insert(stmt.span, *op);
            }
            // `while true` decides nothing. Only what is in it can end the loop,
            // and what follows depends on that.
            StmtKind::While { conditions, body } if IfCondition::are_endless(conditions) => {
                return self.loop_body(body, true);
            }
            StmtKind::While { conditions, body } => {
                visit::walk_conditions(self, conditions);
                return self.loop_body(body, false);
            }
            StmtKind::For {
                pattern,
                iterable,
                body,
            } => {
                self.visit_pattern(pattern);
                self.visit_expr(iterable);
                return self.loop_body(body, false);
            }
            _ => {}
        }
        visit::walk_stmt(self, stmt);
    }

    fn visit_condition(&mut self, condition: &'ast IfCondition) {
        if let IfCondition::Expr(expr) = condition {
            self.condition(expr);
        }
        if let IfCondition::Let {
            value: Some(value), ..
        } = condition
        {
            self.unwraps(value);
        }
        visit::walk_condition(self, condition);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        match &expr.kind {
            ExprKind::OptionalChain { receiver, .. } if !self.covered.contains(&expr.span) => {
                self.unwraps(receiver);
            }
            ExprKind::OptionalChain { receiver, .. } => {
                self.covered.insert(receiver.without_parentheses().span);
            }
            // The fallback stands for each `nil` before it.
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                ..
            } => {
                self.covered.insert(lhs.without_parentheses().span);
            }
            _ => {}
        }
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
            ExprKind::Propagate(_) => Some(Source::Try),
            ExprKind::Call { .. }
            | ExprKind::FieldAccess { .. }
            | ExprKind::OptionalChain { .. }
            | ExprKind::ImplicitMember(_) => Some(Source::Named),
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
