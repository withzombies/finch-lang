//! Modular lint rule registry and shared emission context.

pub mod booleans;
pub mod control_flow;
pub mod loops;
pub mod matches;
pub mod mutability;
pub mod nesting;
pub mod perf_and_concurrency;
pub mod signatures;

use std::collections::BTreeSet;

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, SourceMap, Span};
use finch_sema::hir::HirCondition;
use finch_sema::{HirBlock, HirExpr, HirExprKind, HirStmt, HirStmtKind};
use finch_syntax::ast::{self, Expr, ExprKind, IfCondition, Stmt, StmtKind};

use crate::suppression::SuppressionMap;
use crate::{LintCode, LintConfig};

/// Shared context threaded through every lint pass.
pub struct LintContext<'a> {
    pub source_map: &'a SourceMap,
    pub config: &'a LintConfig,
    pub suppressions: &'a SuppressionMap,
    pub only_files: Option<&'a BTreeSet<FileId>>,
    pub diagnostics: DiagnosticBag,
}

impl<'a> LintContext<'a> {
    pub fn new(
        source_map: &'a SourceMap,
        config: &'a LintConfig,
        suppressions: &'a SuppressionMap,
        only_files: Option<&'a BTreeSet<FileId>>,
    ) -> Self {
        Self {
            source_map,
            config,
            suppressions,
            only_files,
            diagnostics: DiagnosticBag::new(),
        }
    }

    /// Returns `true` if `file` should be linted under `only_files`.
    pub fn should_lint_file(&self, file: FileId) -> bool {
        if file.is_dummy() {
            return false;
        }
        match self.only_files {
            Some(set) => set.contains(&file),
            None => true,
        }
    }

    /// Emits a warning diagnostic if the rule is enabled and not suppressed at `span`.
    pub fn emit_warning(
        &mut self,
        code: LintCode,
        span: Span,
        message: impl Into<String>,
        label: impl Into<String>,
        help: impl Into<String>,
    ) {
        self.emit_warning_with_candidates(code, span, &[span], message, label, help, None);
    }

    /// Emits a warning diagnostic checking suppression against all `suppression_spans`,
    /// with an optional secondary label.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_warning_with_candidates(
        &mut self,
        code: LintCode,
        primary_span: Span,
        suppression_spans: &[Span],
        message: impl Into<String>,
        label: impl Into<String>,
        help: impl Into<String>,
        secondary: Option<(Span, String)>,
    ) {
        if !self.should_lint_file(primary_span.file) {
            return;
        }
        if self.config.is_allowed(code) {
            return;
        }
        if self
            .suppressions
            .is_suppressed_any(self.source_map, suppression_spans, code)
        {
            return;
        }
        let mut diag = Diagnostic::warning(format!("{} [{}]", message.into(), code.name()))
            .with_code(code.code())
            .with_primary_label(primary_span, label)
            .with_note(format!("help: {}", help.into()));
        if let Some((sec_span, sec_msg)) = secondary
            && !sec_span.is_dummy()
        {
            diag = diag.with_secondary_label(sec_span, sec_msg);
        }
        self.diagnostics.emit(diag);
    }

    /// Returns a trimmed source snippet for `span`, or `fallback` if unavailable.
    pub fn snippet_or<'b>(&'b self, span: Span, fallback: &'b str) -> &'b str {
        self.source_map
            .snippet(span)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback)
    }
}

/// Strips outer parenthesized grouping `(expr)`.
pub fn unwrap_grouped(mut expr: &Expr) -> &Expr {
    while let ExprKind::Grouped(inner) = &expr.kind {
        expr = inner;
    }
    expr
}

/// Visits every `HirExpr` inside a `HirBlock` in pre-order (including inside nested blocks and closures).
pub fn walk_hir_block<F>(block: &HirBlock, f: &mut F)
where
    F: FnMut(&HirExpr),
{
    for stmt in &block.stmts {
        walk_hir_stmt(stmt, f);
    }
    if let Some(tail) = &block.tail_expr {
        walk_hir_expr(tail, f);
    }
}

/// Visits every `HirExpr` inside a `HirStmt` in pre-order.
pub fn walk_hir_stmt<F>(stmt: &HirStmt, f: &mut F)
where
    F: FnMut(&HirExpr),
{
    match &stmt.kind {
        HirStmtKind::Let { init: Some(e), .. }
        | HirStmtKind::Var { init: Some(e), .. }
        | HirStmtKind::ParLet { init: e, .. }
        | HirStmtKind::Return(Some(e))
        | HirStmtKind::Expr(e) => walk_hir_expr(e, f),
        HirStmtKind::Assign { value, .. } => {
            walk_hir_expr(value, f);
        }
        HirStmtKind::Guard {
            conditions,
            else_body,
        } => {
            for c in conditions {
                walk_hir_condition(c, f);
            }
            walk_hir_block(else_body, f);
        }
        HirStmtKind::While { conditions, body } => {
            for c in conditions {
                walk_hir_condition(c, f);
            }
            walk_hir_block(body, f);
        }
        HirStmtKind::For { iterable, body, .. } => {
            walk_hir_expr(iterable, f);
            walk_hir_block(body, f);
        }
        HirStmtKind::Let { init: None, .. }
        | HirStmtKind::Var { init: None, .. }
        | HirStmtKind::Return(None)
        | HirStmtKind::Break
        | HirStmtKind::Continue => {}
    }
}

fn walk_hir_condition<F>(cond: &HirCondition, f: &mut F)
where
    F: FnMut(&HirExpr),
{
    match cond {
        HirCondition::Expr(e)
        | HirCondition::Let { value: e, .. }
        | HirCondition::Case { value: e, .. } => walk_hir_expr(e, f),
    }
}

/// Visits `expr` and all nested `HirExpr`s in pre-order.
pub fn walk_hir_expr<F>(expr: &HirExpr, f: &mut F)
where
    F: FnMut(&HirExpr),
{
    f(expr);
    match &expr.kind {
        HirExprKind::InterpolatedString(parts) => {
            for part in parts {
                if let finch_sema::hir::HirStringPart::Expr(e) = part {
                    walk_hir_expr(e, f);
                }
            }
        }
        HirExprKind::FuncRef {
            receiver: Some(r), ..
        } => walk_hir_expr(r, f),
        HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
            for e in elems {
                walk_hir_expr(e, f);
            }
        }
        HirExprKind::DictLit(entries) => {
            for (k, v) in entries {
                walk_hir_expr(k, f);
                walk_hir_expr(v, f);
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
        | HirExprKind::Expect { expr: operand, .. } => walk_hir_expr(operand, f),
        HirExprKind::Binary { lhs, rhs, .. }
        | HirExprKind::Index {
            receiver: lhs,
            index: rhs,
            ..
        } => {
            walk_hir_expr(lhs, f);
            walk_hir_expr(rhs, f);
        }
        HirExprKind::OptionalChainCall { receiver, args, .. } => {
            walk_hir_expr(receiver, f);
            for a in args {
                walk_hir_expr(a, f);
            }
        }
        HirExprKind::Call {
            callee,
            receiver,
            args,
            ..
        } => {
            if let Some(c) = callee {
                walk_hir_expr(c, f);
            }
            if let Some(r) = receiver {
                walk_hir_expr(r, f);
            }
            for a in args {
                walk_hir_expr(a, f);
            }
        }
        HirExprKind::Closure { body, .. } | HirExprKind::Block(body) => walk_hir_block(body, f),
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            for c in conditions {
                walk_hir_condition(c, f);
            }
            walk_hir_block(then_branch, f);
            if let Some(eb) = else_branch {
                walk_hir_expr(eb, f);
            }
        }
        HirExprKind::Match { subject, arms } => {
            walk_hir_expr(subject, f);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    walk_hir_expr(g, f);
                }
                walk_hir_expr(&arm.body, f);
            }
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

/// Visits every `ast::Block` inside a slice of declarations.
pub fn walk_ast_decls_blocks<F>(decls: &[ast::Decl], f: &mut F)
where
    F: FnMut(&ast::Block),
{
    for decl in decls {
        match &decl.kind {
            ast::DeclKind::Func(func) => {
                if let Some(body) = &func.body {
                    walk_ast_block(body, f);
                }
            }
            ast::DeclKind::Struct(s) => {
                for prop in &s.computed_props {
                    walk_ast_block(&prop.body, f);
                }
            }
            ast::DeclKind::Class(c) => {
                for prop in &c.computed_props {
                    walk_ast_block(&prop.body, f);
                }
            }
            ast::DeclKind::Trait(t) => {
                for m in &t.methods {
                    if let Some(body) = &m.body {
                        walk_ast_block(body, f);
                    }
                }
            }
            ast::DeclKind::Impl(imp) => {
                for item in &imp.items {
                    match item {
                        ast::ImplItem::Init(init) => walk_ast_block(&init.body, f),
                        ast::ImplItem::Method(m) => {
                            if let Some(body) = &m.body {
                                walk_ast_block(body, f);
                            }
                        }
                    }
                }
            }
            ast::DeclKind::ModuleLet(m) => walk_ast_expr_blocks(&m.init, f),
            ast::DeclKind::Import(_)
            | ast::DeclKind::Enum(_)
            | ast::DeclKind::TypeAlias(_)
            | ast::DeclKind::Error => {}
        }
    }
}

fn walk_ast_block<F>(block: &ast::Block, f: &mut F)
where
    F: FnMut(&ast::Block),
{
    f(block);
    for stmt in &block.stmts {
        walk_ast_stmt_blocks(stmt, f);
    }
}

fn walk_ast_stmt_blocks<F>(stmt: &Stmt, f: &mut F)
where
    F: FnMut(&ast::Block),
{
    match &stmt.kind {
        StmtKind::Let { init: Some(e), .. }
        | StmtKind::Var { init: Some(e), .. }
        | StmtKind::ParLet { init: e, .. }
        | StmtKind::Assign { value: e, .. }
        | StmtKind::Return(Some(e))
        | StmtKind::Expr { expr: e, .. } => walk_ast_expr_blocks(e, f),
        StmtKind::Guard {
            conditions,
            else_body,
        } => {
            for c in conditions {
                walk_ast_cond_blocks(c, f);
            }
            walk_ast_block(else_body, f);
        }
        StmtKind::While { conditions, body } => {
            for c in conditions {
                walk_ast_cond_blocks(c, f);
            }
            walk_ast_block(body, f);
        }
        StmtKind::For { iterable, body, .. } => {
            walk_ast_expr_blocks(iterable, f);
            walk_ast_block(body, f);
        }
        StmtKind::Decl(d) => walk_ast_decls_blocks(core::slice::from_ref(d.as_ref()), f),
        StmtKind::Let { init: None, .. }
        | StmtKind::Var { init: None, .. }
        | StmtKind::Return(None)
        | StmtKind::Break
        | StmtKind::Continue
        | StmtKind::Error => {}
    }
}

fn walk_ast_cond_blocks<F>(cond: &IfCondition, f: &mut F)
where
    F: FnMut(&ast::Block),
{
    match cond {
        IfCondition::Expr(e) | IfCondition::Case { value: e, .. } => walk_ast_expr_blocks(e, f),
        IfCondition::Let { value: Some(e), .. } => walk_ast_expr_blocks(e, f),
        IfCondition::Let { value: None, .. } => {}
    }
}

fn walk_ast_expr_blocks<F>(expr: &Expr, f: &mut F)
where
    F: FnMut(&ast::Block),
{
    match &expr.kind {
        ExprKind::Block(b) | ExprKind::Closure { body: b, .. } => walk_ast_block(b, f),
        ExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            for c in conditions {
                walk_ast_cond_blocks(c, f);
            }
            walk_ast_block(then_branch, f);
            if let Some(eb) = else_branch {
                walk_ast_expr_blocks(eb, f);
            }
        }
        ExprKind::Match { subject, arms } => {
            walk_ast_expr_blocks(subject, f);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    walk_ast_expr_blocks(g, f);
                }
                walk_ast_expr_blocks(&arm.body, f);
            }
        }
        ExprKind::Call { callee, args, .. } => {
            walk_ast_expr_blocks(callee, f);
            for a in args {
                walk_ast_expr_blocks(&a.value, f);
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
        | ExprKind::Expect { expr: inner, .. } => walk_ast_expr_blocks(inner, f),
        ExprKind::Binary { lhs, rhs, .. }
        | ExprKind::Index {
            receiver: lhs,
            index: rhs,
        } => {
            walk_ast_expr_blocks(lhs, f);
            walk_ast_expr_blocks(rhs, f);
        }
        ExprKind::Tuple(elems) => {
            for e in elems {
                walk_ast_expr_blocks(&e.value, f);
            }
        }
        ExprKind::ArrayLit(elems) => {
            for e in elems {
                walk_ast_expr_blocks(e, f);
            }
        }
        ExprKind::DictLit(entries) => {
            for (k, v) in entries {
                walk_ast_expr_blocks(k, f);
                walk_ast_expr_blocks(v, f);
            }
        }
        ExprKind::InterpolatedString(parts) => {
            for p in parts {
                if let ast::StringPart::Expr(e) = p {
                    walk_ast_expr_blocks(e, f);
                }
            }
        }
        ExprKind::MethodSelector {
            receiver: Some(r), ..
        } => walk_ast_expr_blocks(r, f),
        _ => {}
    }
}
