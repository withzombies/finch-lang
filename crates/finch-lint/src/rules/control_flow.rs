//! `L0011` (`prefer-guard-early-return`) and `L0012` (`single-line-if-else-statement`).
//!
//! - `L0011` runs on the parsed surface AST to flag:
//!   1. A `for` or `while` loop whose last statement is an `if` / `if let` (with
//!      no `else` branch) whose body has `>= 3` statements or contains another
//!      control-flow construct (`if`, `match`, `for`, `while`).
//!   2. An `if let` (with no `else` branch) that directly wraps only another
//!      `if let` (with no `else` branch).
//! - `L0012` runs on typed HIR so it accurately distinguishes value-producing
//!   tail expressions (e.g. `func f() -> Int { if a { 1 } else { 2 } }`) from
//!   statement-level `if ... else` (including single-statement `Void`/`Never`
//!   bodies) compressed onto one source line.

use std::collections::BTreeSet;

use finch_diagnostics::Span;
use finch_sema::visit;
use finch_sema::{HirBlock, HirExpr, HirExprKind, HirStmt, HirStmtKind, Ty};
use finch_syntax::ast::visit::Visitor;
use finch_syntax::ast::{self, Block, Expr, ExprKind, IfCondition, NodeId, Stmt, StmtKind};

use crate::rules::{LintContext, unwrap_grouped};
use crate::{CheckedModules, LintCode};

/// Runs `L0011` (`prefer-guard-early-return`) on a parsed AST source file.
pub fn check_file(file: &ast::SourceFile, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0011) || !ctx.should_lint_file(file.file) {
        return;
    }

    let mut flagged: BTreeSet<NodeId> = BTreeSet::new();
    let mut visitor = GuardVisitor {
        ctx,
        flagged: &mut flagged,
        stmt: None,
    };
    visitor.visit_source_file(file);
}

struct GuardVisitor<'a, 'b, 'c> {
    ctx: &'a mut LintContext<'b>,
    flagged: &'c mut BTreeSet<NodeId>,
    /// The statement whose value is the next expression.
    stmt: Option<Span>,
}

impl<'ast> GuardVisitor<'_, '_, '_> {
    fn check_loop_body(&mut self, body: &'ast Block, loop_span: Span) {
        if let Some(last_stmt) = body.stmts.last()
            && let StmtKind::Expr { expr, .. } = &last_stmt.kind
        {
            let inner = unwrap_grouped(expr);
            if let ExprKind::If {
                then_branch,
                else_branch: None,
                ..
            } = &inner.kind
                && (then_branch.stmts.len() >= 3 || block_contains_control_flow(then_branch))
                && self.flagged.insert(inner.id)
            {
                self.ctx.emit_warning_with_candidates(
                    LintCode::L0011,
                    inner.span,
                    &[last_stmt.span, inner.span, loop_span],
                    "trailing `if` wraps the rest of the loop body; prefer `guard ... else { continue }`",
                    "flatten this `if` with `guard ... else { continue }`",
                    "replace with `guard ... else { continue }` (or `return`) to reduce indentation",
                    None,
                );
            }
        }
        self.visit_block(body);
    }
}

impl<'ast> Visitor<'ast> for GuardVisitor<'_, '_, '_> {
    fn visit_decl(&mut self, decl: &'ast ast::Decl) {
        ast::visit::walk_bodies(self, decl);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match &stmt.kind {
            StmtKind::While { conditions, body } => {
                ast::visit::walk_conditions(self, conditions);
                self.check_loop_body(body, stmt.span);
            }
            StmtKind::For { iterable, body, .. } => {
                self.visit_expr(iterable);
                self.check_loop_body(body, stmt.span);
            }
            StmtKind::Guard { .. } | StmtKind::Decl(_) => ast::visit::walk_stmt(self, stmt),
            _ => {
                self.stmt = Some(stmt.span);
                ast::visit::walk_stmt(self, stmt);
                self.stmt = None;
            }
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        let statement = self.stmt.take();
        if let ExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } = &expr.kind
            && else_branch.is_none()
            && has_let_condition(conditions)
            && wraps_only_if_let(then_branch)
            && self.flagged.insert(expr.id)
        {
            let candidates: [Span; 2] = [statement.unwrap_or(expr.span), expr.span];
            self.ctx.emit_warning_with_candidates(
                        LintCode::L0011,
                        expr.span,
                        &candidates,
                        "nested `if let` pyramid can be flattened with `guard let`",
                        "nested `if let` starts here",
                        "replace with `guard let ... else { return }` (or `continue`) or combine conditions with `,`",
                        None,
                    );
        }
        ast::visit::walk_expr(self, expr);
    }
}

fn has_let_condition(conditions: &[IfCondition]) -> bool {
    conditions
        .iter()
        .any(|c| matches!(c, IfCondition::Let { .. }))
}

fn wraps_only_if_let(block: &Block) -> bool {
    if block.stmts.len() != 1 {
        return false;
    }
    let Some(first) = block.stmts.first() else {
        return false;
    };
    let StmtKind::Expr { expr, .. } = &first.kind else {
        return false;
    };
    let inner = unwrap_grouped(expr);
    matches!(
        &inner.kind,
        ExprKind::If {
            conditions,
            else_branch: None,
            ..
        } if has_let_condition(conditions)
    )
}

fn block_contains_control_flow(block: &Block) -> bool {
    block.stmts.iter().any(|stmt| match &stmt.kind {
        StmtKind::For { .. } | StmtKind::While { .. } => true,
        StmtKind::Expr { expr, .. }
        | StmtKind::Let {
            init: Some(expr), ..
        }
        | StmtKind::Var {
            init: Some(expr), ..
        }
        | StmtKind::ParLet { init: expr, .. }
        | StmtKind::Assign { value: expr, .. }
        | StmtKind::Return(Some(expr)) => matches!(
            unwrap_grouped(expr).kind,
            ExprKind::If { .. } | ExprKind::Match { .. }
        ),
        _ => false,
    })
}

/// Runs `L0012` (`single-line-if-else-statement`) across all non-synthesized HIR bodies in `modules`.
pub fn check_modules(modules: &CheckedModules, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0012) {
        return;
    }
    ctx.for_each_body(modules, |_, body, ctx| {
        visit::visit_block(body, &mut SingleLineIfs(ctx));
    });
}

struct SingleLineIfs<'a, 'b>(&'a mut LintContext<'b>);

impl visit::Visitor<'_> for SingleLineIfs<'_, '_> {
    fn enter_block(&mut self, block: &HirBlock) {
        // In Finch HIR, a single-statement `{ if cond { a() } else { b() } }` block lowers
        // to `tail_expr` even when its type is `Void` or `Never` (no value produced).
        // Real value-producing tail expressions (e.g. `func f() -> Int { if a { 1 } else { 2 } }`)
        // are intentionally skipped.
        if let Some(tail) = &block.tail_expr
            && matches!(tail.ty, Ty::Void | Ty::Never)
        {
            maybe_flag_single_line_if(tail, tail.span, self.0);
        }
    }

    fn statement(&mut self, stmt: &HirStmt) {
        if let HirStmtKind::Expr(expr) = &stmt.kind {
            maybe_flag_single_line_if(expr, stmt.span, self.0);
        }
    }
}

fn maybe_flag_single_line_if(expr: &HirExpr, stmt_span: Span, ctx: &mut LintContext<'_>) {
    let HirExprKind::If {
        else_branch: Some(otherwise),
        ..
    } = &expr.kind
    else {
        return;
    };
    // Optional chains have a compiler-generated nil branch. There is
    // no source-level if/else statement for the user to format.
    if otherwise.span != Span::DUMMY && is_single_line(ctx, expr.span) {
        ctx.emit_warning_with_candidates(
            LintCode::L0012,
            expr.span,
            &[stmt_span, expr.span],
            "statement-level `if`/`else` should not be written on a single line",
            "single-line `if`/`else` statement",
            "format the `if`/`else` blocks across multiple lines (or bind with `let x = if ...` when computing a value)",
            None,
        );
    }
}

fn is_single_line(ctx: &LintContext<'_>, span: Span) -> bool {
    ctx.source_map
        .snippet(span)
        .is_some_and(|s| !s.is_empty() && !s.contains('\n') && !s.contains('\r'))
}
