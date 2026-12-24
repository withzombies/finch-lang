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
pub mod variable_copies;

use std::collections::BTreeSet;

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, SourceMap, Span};
use finch_sema::visit;
use finch_sema::{FuncKind, HirBlock, HirExpr, HirFunction};
use finch_syntax::ast::visit::Visitor;
use finch_syntax::ast::{self, Expr, ExprKind};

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

/// Visits every block of code in `file`.
pub fn walk_ast_blocks<'ast>(file: &'ast ast::SourceFile, f: impl FnMut(&'ast ast::Block)) {
    struct Blocks<F>(F);
    impl<'ast, F: FnMut(&'ast ast::Block)> Visitor<'ast> for Blocks<F> {
        fn visit_decl(&mut self, decl: &'ast ast::Decl) {
            ast::visit::walk_bodies(self, decl);
        }

        fn visit_block(&mut self, block: &'ast ast::Block) {
            (self.0)(block);
            ast::visit::walk_block(self, block);
        }
    }
    Blocks(f).visit_source_file(file);
}
