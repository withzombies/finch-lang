//! Modular lint rule registry and shared emission context.

pub(crate) mod boolean_status;
pub mod booleans;
pub mod collection_copies;
pub mod control_flow;
pub mod file_length;
pub mod imports;
pub mod loops;
pub mod matches;
pub mod mutability;
pub mod nesting;
pub mod perf_and_concurrency;
pub mod recursion;
pub mod signatures;
pub mod statements;
pub mod tuples;
mod values;

use std::collections::BTreeSet;

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, SourceMap, Span};
use finch_sema::visit;
use finch_sema::{FuncKind, HirBlock, HirExpr, HirFunction};
use finch_syntax::ast::{self, Expr, ExprKind, IfCondition, Stmt, StmtKind};

use crate::CheckedModules;
use crate::suppression::SuppressionMap;
use crate::{LintCode, LintConfig, LintFix};

/// Shared context threaded through every lint pass.
pub struct LintContext<'a> {
    pub source_map: &'a SourceMap,
    pub config: &'a LintConfig,
    pub suppressions: &'a SuppressionMap,
    pub only_files: Option<&'a BTreeSet<FileId>>,
    pub diagnostics: DiagnosticBag,
    pub(crate) fixes: Vec<LintFix>,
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
            fixes: Vec::new(),
        }
    }

    /// Apply a typed rule once per user-written function, method or getter.
    fn for_each_body(
        &mut self,
        modules: &CheckedModules,
        mut check: impl FnMut(&HirFunction, &HirBlock, &mut Self),
    ) {
        for func in modules.values().flat_map(|module| module.callables()) {
            if matches!(
                func.kind,
                FuncKind::SynthesizedInit
                    | FuncKind::SynthesizedCopy
                    | FuncKind::SynthesizedTraitMethod
                    | FuncKind::TraitRequirement
            ) {
                continue;
            }
            if let Some(body) = &func.body
                && self.should_lint_file(func.span.file)
            {
                check(func, body, self);
            }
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
    ) -> bool {
        self.emit_warning_with_candidates(code, span, &[span], message, label, help, None)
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
    ) -> bool {
        if !self.should_lint_file(primary_span.file) {
            return false;
        }
        if !self.config.is_enabled(code) {
            return false;
        }
        if self
            .suppressions
            .is_suppressed_any(self.source_map, suppression_spans, code)
        {
            return false;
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
        true
    }

    /// Attach an edit only to a warning that survived file and suppression checks.
    pub(crate) fn fix(
        &mut self,
        code: LintCode,
        primary: Span,
        span: Span,
        text: impl Into<String>,
    ) {
        if let Some(fix) = LintFix::new(self.source_map, code, primary, span, text.into()) {
            self.fixes.push(fix);
        }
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

pub fn walk_hir_block(block: &HirBlock, f: &mut impl FnMut(&HirExpr)) {
    visit::visit_block(block, &mut |expr: &HirExpr| {
        f(expr);
        true
    });
}

pub fn walk_hir_expr(root: &HirExpr, f: &mut impl FnMut(&HirExpr)) {
    visit::visit_expr(root, &mut |expr: &HirExpr| {
        f(expr);
        true
    });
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
                for e in p.expressions() {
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
