//! Modular lint rule registry and shared emission context.

pub(crate) mod boolean_status;
pub(crate) mod booleans;
pub(crate) mod collection_copies;
pub(crate) mod control_flow;
mod field_copies;
pub(crate) mod file_length;
pub(crate) mod imports;
pub(crate) mod later_reads;
pub(crate) mod loops;
pub(crate) mod matches;
pub(crate) mod mutability;
pub(crate) mod nesting;
pub(crate) mod operators;
pub(crate) mod perf_and_concurrency;
mod quiet;
pub(crate) mod recursion;
pub(crate) mod signatures;
pub(crate) mod statements;
pub(crate) mod test_guards;
mod test_matches;
pub(crate) mod tuples;
mod values;
pub(crate) mod variable_copies;

use std::collections::{BTreeSet, HashMap, HashSet};

use finch_diagnostics::{
    Diagnostic, DiagnosticBag, DiagnosticCode, FileId, SourceMap, Span, Suggestion, TextEdit,
};
use finch_sema::visit::{self, Visitor as HirVisitor};
use finch_sema::{
    DefId, ExitEffectSummary, FuncKind, HirBlock, HirConformance, HirExpr, HirExprKind,
    HirFunction, HirStmt, HirStmtKind, ParamSummary,
};
use finch_syntax::ast::visit::Visitor;
use finch_syntax::ast::{self, Expr, ExprKind};

use crate::CheckedModules;
use crate::fixes::has_comment;
use crate::suppression::SuppressionMap;
use crate::{LintCode, LintConfig};

/// Shared context threaded through every lint pass.
pub struct LintContext<'a> {
    pub source_map: &'a SourceMap,
    pub config: &'a LintConfig,
    pub suppressions: &'a SuppressionMap,
    pub only_files: Option<&'a BTreeSet<FileId>>,
    pub diagnostics: DiagnosticBag,
    /// Files whose warnings get no edit.
    pub(crate) unfixable_files: BTreeSet<FileId>,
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
            unfixable_files: BTreeSet::new(),
        }
    }

    /// Apply a typed rule once per user-written function, method or getter,
    /// to the body as it stands in the program.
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
            if let Some(body) = func.written_body()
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
            .with_code(DiagnosticCode::new(code.code()))
            .with_primary_label(primary_span, label)
            .with_note(format!("help: {}", help.into()));
        if let Some((sec_span, sec_msg)) = secondary {
            diag = diag.with_secondary_label(sec_span, sec_msg);
        }
        self.diagnostics.emit(diag);
        true
    }

    /// Attach an edit of `span` to the warning just emitted at `primary`. Call
    /// this only if the warning survived the file and suppression checks.
    pub(crate) fn fix(
        &mut self,
        code: LintCode,
        primary: Span,
        span: Span,
        text: impl Into<String>,
    ) {
        let text = text.into();
        // Source trivia is not represented in HIR. Leave a suggestion when
        // an edit would have to decide where a comment or directive belongs.
        let applies = self.source_map.snippet(span).is_some_and(|original| {
            let slashes = original.contains("//") || original.contains("/*");
            !original.is_empty() && original != text && !(slashes && has_comment(span, original))
        });
        if applies {
            self.attach(code, primary, TextEdit { span, text });
        }
    }

    /// Like [`Self::fix`], for an edit that keeps the source of `kept` word for
    /// word, so that comments in there do not prevent it.
    pub(crate) fn fix_around(
        &mut self,
        code: LintCode,
        span: Span,
        kept: Span,
        text: impl Into<String>,
    ) {
        let edges = [
            Span::new(span.file, span.start, kept.start),
            Span::new(span.file, kept.end, span.end),
        ];
        let applies = edges.into_iter().all(|edge| {
            let original = self.source_map.snippet(edge);
            original.is_some_and(|original| !has_comment(edge, original))
        });
        if applies {
            let text = text.into();
            self.attach(code, span, TextEdit { span, text });
        }
    }

    fn attach(&mut self, code: LintCode, primary: Span, edit: TextEdit) {
        if !code.fixable()
            || primary.file != edit.span.file
            || self.unfixable_files.contains(&primary.file)
        {
            return;
        }
        let last = self.diagnostics.len().saturating_sub(1);
        for mut warning in self.diagnostics.split_off(last) {
            if warning.code.is_some_and(|c| c.as_str() == code.code())
                && warning.primary_span() == Some(primary)
            {
                // The note has the help text. An empty message prints nothing.
                let fix = Suggestion::safe_fix("", vec![edit.clone()]);
                warning = warning.with_suggestion(fix);
            }
            self.diagnostics.emit(warning);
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

/// Run all per-body typed HIR lint passes in a single traversal per function body.
pub(crate) fn run_hir_body_passes(
    modules: &CheckedModules,
    conformances: &[HirConformance],
    exit_summaries: &HashMap<DefId, ExitEffectSummary>,
    callback_summaries: &HashMap<DefId, Vec<ParamSummary>>,
    ctx: &mut LintContext<'_>,
) {
    let check_l1 = !ctx.config.is_allowed(LintCode::L0001);
    let index_loops =
        (!ctx.config.is_allowed(LintCode::L0002)).then(|| loops::CountDefs::new(modules));
    let check_l3 = !ctx.config.is_allowed(LintCode::L0003);
    let check_l6 = !ctx.config.is_allowed(LintCode::L0006);
    let check_l12 = !ctx.config.is_allowed(LintCode::L0012);
    let check_l16 = !ctx.config.is_allowed(LintCode::L0016);
    let check_l27 = ctx.config.is_enabled(LintCode::L0027);
    let check_l30 = ctx.config.is_enabled(LintCode::L0030);
    let perf = perf_and_concurrency::PerfTables::new(
        modules,
        exit_summaries,
        callback_summaries,
        ctx.config,
    );
    let check_l29 = ctx.config.is_enabled(LintCode::L0029);
    let check_l32 = ctx.config.is_enabled(LintCode::L0032);
    let check_l33 = ctx.config.is_enabled(LintCode::L0033);
    let check_l34 = ctx.config.is_enabled(LintCode::L0034);
    let program = (check_l29 || check_l32 || check_l33 || check_l34)
        .then(|| collection_copies::Program::new(modules, conformances));

    ctx.for_each_body(modules, |func, body, ctx| {
        // These two follow what runs.
        if let (Some(program), Some(body)) = (&program, &func.body) {
            if check_l33 {
                later_reads::check_body(program, func, body, ctx);
            }
            if check_l34 {
                field_copies::check_body(program, exit_summaries, body, ctx);
            }
        }
        let mut mutability = check_l1.then(|| mutability::MutabilityCollector::new(&func.locals));
        let mut tuples = check_l16.then(|| tuples::TupleUses::new(&func.locals));
        let mut swaps = statements::StatementSwaps::default();
        let mut status = check_l27
            .then(|| boolean_status::Returns::new(func))
            .flatten();
        let mut par_inits = HashSet::new();

        {
            let mut visitor = FusedBodyVisitor {
                ctx,
                mutability: mutability.as_mut(),
                tuples: tuples.as_mut(),
                swaps: &mut swaps,
                index_loops: index_loops.as_ref(),
                check_matches: check_l3,
                check_booleans: check_l6,
                check_single_line_if: check_l12,
                check_variable_copies: check_l30,
                status: status.as_mut(),
                perf: perf.as_ref(),
                copies: program.as_ref().filter(|_| check_l29),
                test_matches: program.as_ref().filter(|_| check_l32),
                par_inits: &mut par_inits,
                loop_depth: 0,
                closure_depth: 0,
                skip_tuple_depth: 0,
                concurrent_depth: 0,
            };
            visit::visit_block(body, &mut visitor);
        }

        if let Some(m) = mutability {
            m.finish(ctx);
        }
        if let Some(t) = tuples {
            t.finish(ctx);
        }
        swaps.finish(ctx);
        if let Some(s) = status {
            s.finish(body, ctx);
        }
    });
}

struct FusedBodyVisitor<'a, 's, 'r> {
    ctx: &'a mut LintContext<'s>,
    mutability: Option<&'a mut mutability::MutabilityCollector>,
    tuples: Option<&'a mut tuples::TupleUses<'r>>,
    swaps: &'a mut statements::StatementSwaps,
    index_loops: Option<&'a loops::CountDefs>,
    check_matches: bool,
    check_booleans: bool,
    check_single_line_if: bool,
    check_variable_copies: bool,
    status: Option<&'a mut boolean_status::Returns<'r>>,
    perf: Option<&'a perf_and_concurrency::PerfTables>,
    copies: Option<&'a collection_copies::Program<'r>>,
    test_matches: Option<&'a collection_copies::Program<'r>>,
    par_inits: &'a mut HashSet<*const HirExpr>,
    loop_depth: usize,
    closure_depth: usize,
    skip_tuple_depth: usize,
    concurrent_depth: usize,
}

impl HirVisitor<'_> for FusedBodyVisitor<'_, '_, '_> {
    fn enter_block(&mut self, block: &HirBlock) {
        self.swaps.on_enter_block(block, self.ctx);
        if let Some(counts) = self.index_loops {
            loops::check_block(block, counts, self.ctx);
        }
        if let Some(program) = self.test_matches {
            test_matches::check(block, program, self.ctx);
        }
        if self.check_single_line_if {
            control_flow::check_hir_block_enter(block, self.ctx);
        }
        if self.check_variable_copies {
            variable_copies::check_block(block, self.ctx);
        }
    }

    fn statement(&mut self, stmt: &HirStmt) {
        if let Some(m) = self.mutability.as_deref_mut() {
            m.on_statement(stmt);
        }
        if let Some(t) = self.tuples.as_deref_mut() {
            t.on_statement(stmt);
        }
        self.swaps.on_statement(stmt, self.ctx);
        test_guards::check(stmt, self.ctx);
        if self.closure_depth == 0
            && let Some(s) = self.status.as_deref_mut()
        {
            s.on_statement(stmt);
        }
        if self.check_single_line_if {
            control_flow::check_hir_stmt(stmt, self.ctx);
        }
        if self.perf.is_some()
            && let HirStmtKind::ParLet { init, .. } = &stmt.kind
        {
            self.par_inits.insert(std::ptr::from_ref(init));
        }
        if self.loop_depth > 0
            && let Some(program) = self.copies
        {
            collection_copies::check_loop_statement(program, stmt, self.ctx);
        }
    }

    fn loop_body(&mut self, body: &HirBlock) -> bool {
        self.loop_depth = self.loop_depth.saturating_add(1);
        visit::visit_block(body, self);
        self.loop_depth = self.loop_depth.saturating_sub(1);
        false
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        let is_par_init = self.perf.is_some() && self.par_inits.remove(&std::ptr::from_ref(expr));
        if is_par_init {
            self.concurrent_depth = self.concurrent_depth.saturating_add(1);
        }

        if let Some(m) = self.mutability.as_deref_mut() {
            m.on_expression(expr);
        }
        let skip_tuple_receiver = if self.skip_tuple_depth == 0
            && let Some(t) = self.tuples.as_deref_mut()
        {
            !t.on_expression(expr)
        } else {
            false
        };
        self.swaps.on_expression(expr, self.ctx);
        if self.check_matches {
            matches::check_expr(expr, self.ctx);
        }
        if self.check_booleans {
            booleans::check_expr(expr, self.ctx);
        }

        let is_closure = matches!(expr.kind, HirExprKind::Closure { .. });
        if is_closure {
            self.closure_depth = self.closure_depth.saturating_add(1);
        }

        if let HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
            ..
        } = &expr.kind
            && let Some(perf) = self.perf
        {
            perf.check_call(
                expr,
                target,
                args,
                self.loop_depth,
                self.concurrent_depth,
                self.ctx,
            );
            if let Some(c) = callee {
                visit::visit_expr(c, self);
            }
            if let Some(r) = receiver {
                visit::visit_expr(r, self);
            }
            let enters_concurrency = perf.is_concurrency_scope_call(target);
            for arg in args {
                let runs_apart =
                    enters_concurrency && perf_and_concurrency::is_closure_arg_expr(arg);
                let saved = self.concurrent_depth;
                self.concurrent_depth = saved.saturating_add(usize::from(runs_apart));
                visit::visit_expr(arg, self);
                self.concurrent_depth = saved;
            }
        } else if skip_tuple_receiver {
            self.skip_tuple_depth = self.skip_tuple_depth.saturating_add(1);
            visit::walk_expr(expr, self);
            self.skip_tuple_depth = self.skip_tuple_depth.saturating_sub(1);
        } else {
            visit::walk_expr(expr, self);
        }

        if is_closure {
            self.closure_depth = self.closure_depth.saturating_sub(1);
        }
        if is_par_init {
            self.concurrent_depth = self.concurrent_depth.saturating_sub(1);
        }
        false
    }
}

/// Run the surface AST lint passes on signatures (`L0004`, `L0005`) in one
/// shared block walk per file.
pub(crate) fn check_ast_blocks_fused(file: &ast::SourceFile, ctx: &mut LintContext<'_>) {
    if !ctx.should_lint_file(file.file) {
        return;
    }
    let check_l4 = !ctx.config.is_allowed(LintCode::L0004);
    let check_l5 = !ctx.config.is_allowed(LintCode::L0005);
    if !check_l4 && !check_l5 {
        return;
    }
    signatures::check_top_decls(file, check_l4, check_l5, ctx);
    walk_ast_blocks(file, |block| {
        signatures::check_block_nested_decls(block, check_l4, check_l5, ctx);
    });
}
