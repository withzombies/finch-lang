//! `L0010` (`deep-nesting`): flags control-flow and closure block nesting depth
//! exceeding [`MAX_NESTING_DEPTH`] (4) inside any function, method, initializer,
//! or computed property body.
//!
//! Counts `if`/`else`, `match`, `for`, `while`, `scoped` (via its closure
//! arguments), and closure bodies. `if ... else if ...` chains stay at the same
//! nesting depth rather than adding +1 per `else if`.

use finch_diagnostics::Span;
use finch_syntax::ast::visit::{Visitor, walk_bodies, walk_conditions, walk_expr, walk_stmt};
use finch_syntax::ast::{self, Decl, Expr, ExprKind, Stmt, StmtKind};

use crate::LintCode;
use crate::rules::LintContext;

/// Maximum permitted control-flow / closure nesting depth before `L0010` fires.
pub const MAX_NESTING_DEPTH: usize = 4;

/// Runs `L0010` (`deep-nesting`) on a parsed AST source file.
pub fn check_file(file: &ast::SourceFile, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0010) || !ctx.should_lint_file(file.file) {
        return;
    }

    let mut visitor = NestingVisitor {
        ctx,
        depth: 0,
        reported_in_subtree: false,
    };
    visitor.visit_source_file(file);
}

struct NestingVisitor<'a, 'b> {
    ctx: &'a mut LintContext<'b>,
    depth: usize,
    reported_in_subtree: bool,
}

impl<'ast> NestingVisitor<'_, '_> {
    fn report(&mut self, span: Span, kind: &str) {
        self.reported_in_subtree = true;
        let depth = self.depth;
        self.ctx.emit_warning(
            LintCode::L0010,
            span,
            format!("{kind} nesting depth is {depth} (maximum recommended is {MAX_NESTING_DEPTH})"),
            format!("nesting depth reaches {depth} here"),
            "flatten with `guard let ... else`, `?` propagation, or helper functions",
        );
    }

    fn enter_nested(&mut self, span: Span, kind: &str, f: impl FnOnce(&mut Self)) {
        let outside = (self.depth, self.reported_in_subtree);
        self.depth = self.depth.saturating_add(1);
        if self.depth > MAX_NESTING_DEPTH && !self.reported_in_subtree {
            self.report(span, kind);
        }
        f(self);
        (self.depth, self.reported_in_subtree) = outside;
    }

    /// `else if` stays at the level of the first `if`. A chain is reported
    /// once, and that report also covers everything after it in the chain.
    fn visit_if(&mut self, expr: &'ast Expr) {
        let outside = (self.depth, self.reported_in_subtree);
        let nested = self.depth.saturating_add(1);
        let mut chain_reported = false;
        let mut next = Some(expr);
        while let Some(current) = next {
            let ExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } = &current.kind
            else {
                self.depth = nested;
                self.reported_in_subtree |= chain_reported;
                self.visit_expr(current);
                break;
            };
            walk_conditions(self, conditions);
            self.depth = nested;
            if chain_reported {
                self.reported_in_subtree = true;
            } else if nested > MAX_NESTING_DEPTH && !self.reported_in_subtree {
                chain_reported = true;
                self.report(current.span, "`if` block");
            }
            self.visit_block(then_branch);
            (self.depth, self.reported_in_subtree) = outside;
            next = else_branch.as_deref();
        }
        (self.depth, self.reported_in_subtree) = outside;
    }
}

impl<'ast> Visitor<'ast> for NestingVisitor<'_, '_> {
    /// Each body starts at depth zero, wherever it is declared.
    fn visit_decl(&mut self, decl: &'ast Decl) {
        let outside = (self.depth, self.reported_in_subtree);
        (self.depth, self.reported_in_subtree) = (0, false);
        walk_bodies(self, decl);
        (self.depth, self.reported_in_subtree) = outside;
    }

    // `guard ... else` flattens control flow, so its exit block keeps the depth.
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match &stmt.kind {
            StmtKind::While { conditions, body } => {
                walk_conditions(self, conditions);
                self.enter_nested(stmt.span, "`while` loop", |v| v.visit_block(body));
            }
            StmtKind::For { iterable, body, .. } => {
                self.visit_expr(iterable);
                self.enter_nested(stmt.span, "`for` loop", |v| v.visit_block(body));
            }
            _ => walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        match &expr.kind {
            ExprKind::Closure { body, .. } => {
                self.enter_nested(expr.span, "closure", |v| v.visit_block(body));
            }
            ExprKind::If { .. } => self.visit_if(expr),
            ExprKind::Match { subject, arms } => {
                self.visit_expr(subject);
                self.enter_nested(expr.span, "`match` expression", |v| {
                    for arm in arms {
                        if let Some(g) = &arm.guard {
                            v.visit_expr(g);
                        }
                        match &arm.body.kind {
                            ExprKind::Closure {
                                params,
                                ret_ty: None,
                                body,
                            } if params.is_empty() => v.visit_block(body),
                            _ => v.visit_expr(&arm.body),
                        }
                    }
                });
            }
            ExprKind::Call { callee, args, .. }
                if matches!(&callee.kind, ExprKind::Ident(id) if id.name == "scoped")
                    && args
                        .iter()
                        .any(|a| matches!(&a.value.kind, ExprKind::Closure { .. })) =>
            {
                self.enter_nested(expr.span, "`scoped` block", |v| {
                    for arg in args {
                        match &arg.value.kind {
                            ExprKind::Closure { body, .. } => v.visit_block(body),
                            _ => v.visit_expr(&arg.value),
                        }
                    }
                });
            }
            _ => walk_expr(self, expr),
        }
    }
}
