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
use finch_sema::{
    FuncKind, HirBlock, HirExpr, HirExprKind, HirFunction, HirStmt, HirStmtKind, Ty, TypedPackage,
};
use finch_syntax::ast::{
    self, Block, Expr, ExprKind, IfCondition, NodeId, Stmt, StmtKind, StringPart,
};

use crate::LintCode;
use crate::rules::{LintContext, unwrap_grouped};

/// Runs `L0011` (`prefer-guard-early-return`) on a parsed AST source file.
pub fn check_file(file: &ast::SourceFile, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0011) || !ctx.should_lint_file(file.file) {
        return;
    }

    let mut flagged: BTreeSet<NodeId> = BTreeSet::new();
    let mut visitor = GuardVisitor {
        ctx,
        flagged: &mut flagged,
    };
    visitor.visit_decls(&file.decls);
}

struct GuardVisitor<'a, 'b, 'c> {
    ctx: &'a mut LintContext<'b>,
    flagged: &'c mut BTreeSet<NodeId>,
}

impl GuardVisitor<'_, '_, '_> {
    fn visit_decls(&mut self, decls: &[ast::Decl]) {
        for decl in decls {
            match &decl.kind {
                ast::DeclKind::Func(func) => {
                    if let Some(body) = &func.body {
                        self.visit_block(body);
                    }
                }
                ast::DeclKind::Struct(s) => {
                    for prop in &s.computed_props {
                        self.visit_block(&prop.body);
                    }
                }
                ast::DeclKind::Class(c) => {
                    for prop in &c.computed_props {
                        self.visit_block(&prop.body);
                    }
                }
                ast::DeclKind::Trait(t) => {
                    for m in &t.methods {
                        if let Some(body) = &m.body {
                            self.visit_block(body);
                        }
                    }
                }
                ast::DeclKind::Impl(imp) => {
                    for item in &imp.items {
                        match item {
                            ast::ImplItem::Init(init) => self.visit_block(&init.body),
                            ast::ImplItem::Method(m) => {
                                if let Some(body) = &m.body {
                                    self.visit_block(body);
                                }
                            }
                        }
                    }
                }
                ast::DeclKind::ModuleLet(m) => self.visit_expr(&m.init, None),
                ast::DeclKind::Import(_)
                | ast::DeclKind::Enum(_)
                | ast::DeclKind::TypeAlias(_)
                | ast::DeclKind::Error => {}
            }
        }
    }

    fn visit_block(&mut self, block: &Block) {
        for stmt in &block.stmts {
            self.visit_stmt(stmt);
        }
    }

    fn check_loop_body(&mut self, body: &Block, loop_span: Span) {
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

    fn visit_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Expr { expr, .. } => self.visit_expr(expr, Some(stmt.span)),
            StmtKind::Let { init: Some(e), .. }
            | StmtKind::Var { init: Some(e), .. }
            | StmtKind::ParLet { init: e, .. }
            | StmtKind::Assign { value: e, .. }
            | StmtKind::Return(Some(e)) => self.visit_expr(e, Some(stmt.span)),
            StmtKind::Guard {
                conditions,
                else_body,
            } => {
                for c in conditions {
                    self.visit_cond(c);
                }
                self.visit_block(else_body);
            }
            StmtKind::While { conditions, body } => {
                for c in conditions {
                    self.visit_cond(c);
                }
                self.check_loop_body(body, stmt.span);
            }
            StmtKind::For { iterable, body, .. } => {
                self.visit_expr(iterable, None);
                self.check_loop_body(body, stmt.span);
            }
            StmtKind::Decl(d) => self.visit_decls(core::slice::from_ref(d.as_ref())),
            StmtKind::Let { init: None, .. }
            | StmtKind::Var { init: None, .. }
            | StmtKind::Return(None)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Error => {}
        }
    }

    fn visit_cond(&mut self, cond: &IfCondition) {
        match cond {
            IfCondition::Expr(e) | IfCondition::Case { value: e, .. } => self.visit_expr(e, None),
            IfCondition::Let { value: Some(e), .. } => self.visit_expr(e, None),
            IfCondition::Let { value: None, .. } => {}
        }
    }

    fn visit_expr(&mut self, expr: &Expr, stmt_span: Option<Span>) {
        match &expr.kind {
            ExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                if else_branch.is_none()
                    && has_let_condition(conditions)
                    && wraps_only_if_let(then_branch)
                    && self.flagged.insert(expr.id)
                {
                    let candidates: [Span; 2] = [stmt_span.unwrap_or(expr.span), expr.span];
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
                for c in conditions {
                    self.visit_cond(c);
                }
                self.visit_block(then_branch);
                if let Some(eb) = else_branch {
                    self.visit_expr(eb, None);
                }
            }
            ExprKind::Block(b) | ExprKind::Closure { body: b, .. } => self.visit_block(b),
            ExprKind::Match { subject, arms } => {
                self.visit_expr(subject, None);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.visit_expr(g, None);
                    }
                    self.visit_expr(&arm.body, None);
                }
            }
            ExprKind::Call { callee, args, .. } => {
                self.visit_expr(callee, None);
                for a in args {
                    self.visit_expr(&a.value, None);
                }
            }
            ExprKind::Grouped(inner)
            | ExprKind::Unary { operand: inner, .. }
            | ExprKind::FieldAccess {
                receiver: inner, ..
            }
            | ExprKind::TupleIndex {
                receiver: inner, ..
            }
            | ExprKind::OptionalChain {
                receiver: inner, ..
            }
            | ExprKind::Propagate(inner)
            | ExprKind::ForceUnwrap(inner)
            | ExprKind::TypeApply { target: inner, .. }
            | ExprKind::Expect { expr: inner, .. } => self.visit_expr(inner, None),
            ExprKind::Binary { lhs, rhs, .. }
            | ExprKind::Index {
                receiver: lhs,
                index: rhs,
            } => {
                self.visit_expr(lhs, None);
                self.visit_expr(rhs, None);
            }
            ExprKind::Tuple(elems) => {
                for e in elems {
                    self.visit_expr(&e.value, None);
                }
            }
            ExprKind::ArrayLit(elems) => {
                for e in elems {
                    self.visit_expr(e, None);
                }
            }
            ExprKind::DictLit(entries) => {
                for (k, v) in entries {
                    self.visit_expr(k, None);
                    self.visit_expr(v, None);
                }
            }
            ExprKind::InterpolatedString(parts) => {
                for p in parts {
                    if let StringPart::Expr(e) = p {
                        self.visit_expr(e, None);
                    }
                }
            }
            ExprKind::MethodSelector {
                receiver: Some(r), ..
            } => self.visit_expr(r, None),
            _ => {}
        }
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

/// Runs `L0012` (`single-line-if-else-statement`) across all non-synthesized HIR bodies in `package`.
pub fn check_package(package: &TypedPackage, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0012) {
        return;
    }
    for module in package.modules.values() {
        for func in &module.functions {
            check_hir_function(func, ctx);
        }
        for imp in &module.impls {
            if imp.is_synthesized {
                continue;
            }
            for method in &imp.methods {
                check_hir_function(method, ctx);
            }
        }
        for tr in &module.traits {
            for method in &tr.methods {
                check_hir_function(method, ctx);
            }
        }
        for s in &module.structs {
            for prop in &s.computed_props {
                if ctx.should_lint_file(prop.span.file) {
                    check_hir_block(&prop.body, ctx);
                }
            }
        }
        for c in &module.classes {
            for prop in &c.computed_props {
                if ctx.should_lint_file(prop.span.file) {
                    check_hir_block(&prop.body, ctx);
                }
            }
        }
    }
}

fn check_hir_function(func: &HirFunction, ctx: &mut LintContext<'_>) {
    if matches!(
        func.kind,
        FuncKind::SynthesizedInit | FuncKind::SynthesizedCopy | FuncKind::SynthesizedTraitMethod
    ) {
        return;
    }
    if !ctx.should_lint_file(func.span.file) {
        return;
    }
    if let Some(body) = &func.body {
        check_hir_block(body, ctx);
    }
}

fn check_hir_block(block: &HirBlock, ctx: &mut LintContext<'_>) {
    for stmt in &block.stmts {
        check_hir_stmt(stmt, ctx);
    }
    if let Some(tail) = &block.tail_expr {
        // In Finch HIR, a single-statement `{ if cond { a() } else { b() } }` block lowers
        // to `tail_expr` even when its type is `Void` or `Never` (no value produced).
        // Real value-producing tail expressions (e.g. `func f() -> Int { if a { 1 } else { 2 } }`)
        // are intentionally skipped.
        if matches!(tail.ty, Ty::Void | Ty::Never) {
            maybe_flag_single_line_if(tail, tail.span, ctx);
        }
        check_hir_expr(tail, ctx);
    }
}

fn check_hir_stmt(stmt: &HirStmt, ctx: &mut LintContext<'_>) {
    match &stmt.kind {
        HirStmtKind::Expr(expr) => {
            maybe_flag_single_line_if(expr, stmt.span, ctx);
            check_hir_expr(expr, ctx);
        }
        HirStmtKind::Let { init: Some(e), .. }
        | HirStmtKind::Var { init: Some(e), .. }
        | HirStmtKind::ParLet { init: e, .. }
        | HirStmtKind::Return(Some(e)) => check_hir_expr(e, ctx),
        HirStmtKind::Assign { value, .. } => check_hir_expr(value, ctx),
        HirStmtKind::Guard {
            conditions,
            else_body,
        } => {
            for c in conditions {
                check_hir_condition(c, ctx);
            }
            check_hir_block(else_body, ctx);
        }
        HirStmtKind::While { conditions, body } => {
            for c in conditions {
                check_hir_condition(c, ctx);
            }
            check_hir_block(body, ctx);
        }
        HirStmtKind::For { iterable, body, .. } => {
            check_hir_expr(iterable, ctx);
            check_hir_block(body, ctx);
        }
        HirStmtKind::Let { init: None, .. }
        | HirStmtKind::Var { init: None, .. }
        | HirStmtKind::Return(None)
        | HirStmtKind::Break
        | HirStmtKind::Continue => {}
    }
}

fn check_hir_condition(cond: &finch_sema::hir::HirCondition, ctx: &mut LintContext<'_>) {
    match cond {
        finch_sema::hir::HirCondition::Expr(e)
        | finch_sema::hir::HirCondition::Let { value: e, .. }
        | finch_sema::hir::HirCondition::Case { value: e, .. } => check_hir_expr(e, ctx),
    }
}

fn check_hir_expr(expr: &HirExpr, ctx: &mut LintContext<'_>) {
    match &expr.kind {
        HirExprKind::Block(b) | HirExprKind::Closure { body: b, .. } => check_hir_block(b, ctx),
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            for c in conditions {
                check_hir_condition(c, ctx);
            }
            check_hir_block(then_branch, ctx);
            if let Some(eb) = else_branch {
                check_hir_expr(eb, ctx);
            }
        }
        HirExprKind::Match { subject, arms } => {
            check_hir_expr(subject, ctx);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    check_hir_expr(g, ctx);
                }
                check_hir_expr(&arm.body, ctx);
            }
        }
        HirExprKind::Call {
            callee,
            receiver,
            args,
            ..
        } => {
            if let Some(c) = callee {
                check_hir_expr(c, ctx);
            }
            if let Some(r) = receiver {
                check_hir_expr(r, ctx);
            }
            for a in args {
                check_hir_expr(a, ctx);
            }
        }
        HirExprKind::OptionalChainCall { receiver, args, .. } => {
            check_hir_expr(receiver, ctx);
            for a in args {
                check_hir_expr(a, ctx);
            }
        }
        HirExprKind::InterpolatedString(parts) => {
            for p in parts {
                if let finch_sema::hir::HirStringPart::Expr(e) = p {
                    check_hir_expr(e, ctx);
                }
            }
        }
        HirExprKind::FuncRef {
            receiver: Some(r), ..
        } => check_hir_expr(r, ctx),
        HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
            for e in elems {
                check_hir_expr(e, ctx);
            }
        }
        HirExprKind::DictLit(entries) => {
            for (k, v) in entries {
                check_hir_expr(k, ctx);
                check_hir_expr(v, ctx);
            }
        }
        HirExprKind::Unary { operand, .. }
        | HirExprKind::FieldAccess {
            receiver: operand, ..
        }
        | HirExprKind::ComputedPropAccess {
            receiver: operand, ..
        }
        | HirExprKind::TupleIndex {
            receiver: operand, ..
        }
        | HirExprKind::OptionalChainField {
            receiver: operand, ..
        }
        | HirExprKind::OptionalChainTupleIndex {
            receiver: operand, ..
        }
        | HirExprKind::Propagate(operand)
        | HirExprKind::ForceUnwrap(operand)
        | HirExprKind::BoxExistential { inner: operand, .. }
        | HirExprKind::Expect { expr: operand, .. } => check_hir_expr(operand, ctx),
        HirExprKind::Binary { lhs, rhs, .. }
        | HirExprKind::Index {
            receiver: lhs,
            index: rhs,
            ..
        } => {
            check_hir_expr(lhs, ctx);
            check_hir_expr(rhs, ctx);
        }
        HirExprKind::IntLit { .. }
        | HirExprKind::FloatLit(_)
        | HirExprKind::BoolLit(_)
        | HirExprKind::NilLit
        | HirExprKind::StringLit(_)
        | HirExprKind::Local(_)
        | HirExprKind::ModuleLet(_)
        | HirExprKind::FuncRef { receiver: None, .. }
        | HirExprKind::EnumUnit { .. }
        | HirExprKind::Error => {}
    }
}

fn maybe_flag_single_line_if(expr: &HirExpr, stmt_span: Span, ctx: &mut LintContext<'_>) {
    let HirExprKind::If {
        else_branch: Some(_),
        ..
    } = &expr.kind
    else {
        return;
    };
    if is_single_line(ctx, expr.span) {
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
