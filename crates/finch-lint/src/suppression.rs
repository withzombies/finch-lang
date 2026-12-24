//! Inline and file-header lint suppression parser (`// finch-lint: allow(...)`).
//!
//! Supported forms:
//! - Line above an item or statement (skipping intervening comments, doc comments,
//!   and `@Test` attributes, stopping at blank lines):
//!   ```finch,ignore
//!   // finch-lint: allow(L0001, c-style-index-loop)
//!   var count = 0
//!   ```
//! - Trailing inline comment on the same line:
//!   ```finch,ignore
//!   var count = 0 // finch-lint: allow(never-mutated-var)
//!   ```
//! - File-header comment before any code line (separated from the first declaration
//!   by a blank line, or placed directly above a leading `import` declaration):
//!   ```finch,ignore
//!   // finch-lint: allow(L0005)
//!
//!   func wide(...) {}
//!   ```

use std::collections::{BTreeMap, BTreeSet};

use finch_diagnostics::{FileId, SourceFile, SourceMap, Span};
use finch_syntax::ast::{self, Decl, DeclKind, ImplItem, Stmt, StmtKind};

use crate::LintCode;

/// Parsed suppressions for a single source file.
#[derive(Debug, Clone, Default)]
pub struct FileSuppressions {
    pub file_allows: BTreeSet<LintCode>,
    pub line_allows: BTreeMap<usize, BTreeSet<LintCode>>,
    pub span_allows: Vec<(Span, BTreeSet<LintCode>)>,
}

/// Suppression lookup table covering all files in a [`SourceMap`].
#[derive(Debug, Clone, Default)]
pub struct SuppressionMap {
    files: BTreeMap<FileId, FileSuppressions>,
}

impl SuppressionMap {
    /// Parses all `// finch-lint: allow(...)` directives in `source_map` and attaches
    /// item/statement suppressions to enclosing AST spans where available.
    pub fn build(source_map: &SourceMap, asts: &BTreeMap<FileId, &ast::SourceFile>) -> Self {
        let mut files = BTreeMap::new();
        for (id, ast_file) in asts {
            let Some(sf) = source_map.get(*id) else {
                continue;
            };
            let mut entry = parse_file_suppressions(sf.source());
            if !entry.line_allows.is_empty() {
                let mut enclosing = Vec::new();
                collect_ast_spans(&ast_file.decls, &mut enclosing);
                for span in enclosing {
                    if span.is_dummy() || span.file != sf.id() {
                        continue;
                    }
                    let line_idx = sf.line_index(span.start);
                    if let Some(rules) = entry.line_allows.get(&line_idx) {
                        entry.span_allows.push((span, rules.clone()));
                    }
                }
            }
            files.insert(sf.id(), entry);
        }
        Self { files }
    }

    /// Returns `true` if `code` is suppressed at `span`.
    pub fn is_suppressed(&self, source_map: &SourceMap, span: Span, code: LintCode) -> bool {
        if span.is_dummy() {
            return false;
        }
        let Some(entry) = self.files.get(&span.file) else {
            return false;
        };
        if entry.file_allows.contains(&code) {
            return true;
        }
        if let Some(sf) = source_map.get(span.file) {
            let line_idx = sf.line_index(span.start);
            if entry
                .line_allows
                .get(&line_idx)
                .is_some_and(|rules| rules.contains(&code))
            {
                return true;
            }
        }
        entry
            .span_allows
            .iter()
            .any(|(enclosing, rules)| enclosing.contains_span(span) && rules.contains(&code))
    }

    /// Returns `true` if `code` is suppressed at any of the candidate `spans`.
    pub fn is_suppressed_any(
        &self,
        source_map: &SourceMap,
        spans: &[Span],
        code: LintCode,
    ) -> bool {
        spans
            .iter()
            .any(|&span| self.is_suppressed(source_map, span, code))
    }

    /// Returns the parsed suppressions for `file_id`, if present.
    pub fn get(&self, file_id: FileId) -> Option<&FileSuppressions> {
        self.files.get(&file_id)
    }

    /// Convenience wrapper reading line index from a single [`SourceFile`].
    pub fn is_suppressed_in_file(&self, file: &SourceFile, span: Span, code: LintCode) -> bool {
        if span.is_dummy() || span.file != file.id() {
            return false;
        }
        let Some(entry) = self.files.get(&file.id()) else {
            return false;
        };
        if entry.file_allows.contains(&code) {
            return true;
        }
        let line_idx = file.line_index(span.start);
        if entry
            .line_allows
            .get(&line_idx)
            .is_some_and(|rules| rules.contains(&code))
        {
            return true;
        }
        entry
            .span_allows
            .iter()
            .any(|(enclosing, rules)| enclosing.contains_span(span) && rules.contains(&code))
    }
}

/// Parses `// finch-lint: allow(...)` directives directly from source text.
pub fn parse_file_suppressions(source: &str) -> FileSuppressions {
    let lines: Vec<&str> = source.split('\n').collect();
    let mut out = FileSuppressions::default();

    let mut seen_code = false;
    let mut pending_rules: BTreeSet<LintCode> = BTreeSet::new();
    let mut pending_started_before_code = false;

    for (idx, raw_line) in lines.iter().enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();

        if trimmed.is_empty() {
            if !pending_rules.is_empty() && !seen_code && pending_started_before_code {
                out.file_allows.extend(pending_rules.iter().copied());
            }
            pending_rules.clear();
            pending_started_before_code = false;
            continue;
        }

        if let Some(comment_body) = trimmed.strip_prefix("//") {
            // Skip `///` doc comments as directives (they can still sit between a
            // `// finch-lint: allow(...)` and the item it annotates).
            if !comment_body.starts_with('/')
                && let Some(parsed) = parse_allow_directive(comment_body)
            {
                if pending_rules.is_empty() {
                    pending_started_before_code = !seen_code;
                }
                pending_rules.extend(parsed);
            }
            continue;
        }

        // Allow `@Test` attribute lines between a suppression comment and its `func`.
        if trimmed == "@Test" {
            seen_code = true;
            continue;
        }

        let is_import = trimmed.starts_with("import ") || trimmed.starts_with("import\t");
        if !pending_rules.is_empty() {
            if !seen_code && pending_started_before_code && is_import {
                out.file_allows.extend(pending_rules.iter().copied());
            } else {
                out.line_allows
                    .entry(idx)
                    .or_default()
                    .extend(pending_rules.iter().copied());
            }
            pending_rules.clear();
            pending_started_before_code = false;
        }
        seen_code = true;

        // Check for a trailing `// finch-lint: allow(...)` on the same code line.
        if let Some(comment_body) = find_trailing_line_comment(line)
            && !comment_body.starts_with('/')
            && let Some(parsed) = parse_allow_directive(comment_body)
        {
            out.line_allows.entry(idx).or_default().extend(parsed);
        }
    }

    // A directive at EOF in a comment-only file becomes a file-level allow.
    if !pending_rules.is_empty() && !seen_code && pending_started_before_code {
        out.file_allows.extend(pending_rules);
    }

    out
}

/// Parses the body of a line comment (with leading `//` stripped) for
/// `finch-lint: allow(rule1, rule2, ...)`.
pub fn parse_allow_directive(comment_body: &str) -> Option<BTreeSet<LintCode>> {
    let rest = comment_body.trim_start();
    let rest = rest.strip_prefix("finch-lint:")?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix("allow")?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('(')?;
    let close_idx = rest.find(')')?;
    let inner = rest.get(..close_idx)?;

    let mut rules = BTreeSet::new();
    for raw_token in inner.split(',') {
        let token = raw_token.trim();
        if token.is_empty() {
            continue;
        }
        if token.eq_ignore_ascii_case("all") {
            rules.extend(LintCode::ALL);
        } else if let Some(code) = LintCode::parse(token) {
            rules.insert(code);
        }
    }

    if rules.is_empty() { None } else { Some(rules) }
}

/// Finds the first `//` outside double-quoted string literals on a single line.
fn find_trailing_line_comment(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;

    while i < bytes.len() {
        let b = *bytes.get(i)?;
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            return line.get(i + 2..);
        }
        i += 1;
    }

    None
}

fn collect_ast_spans(decls: &[Decl], out: &mut Vec<Span>) {
    for decl in decls {
        out.push(decl.span);
        match &decl.kind {
            DeclKind::Func(f) => {
                out.push(f.span);
                if let Some(body) = &f.body {
                    collect_block_spans(&body.stmts, out);
                }
            }
            DeclKind::Struct(s) => {
                for prop in &s.computed_props {
                    out.push(prop.span);
                    collect_block_spans(&prop.body.stmts, out);
                }
            }
            DeclKind::Class(c) => {
                for prop in &c.computed_props {
                    out.push(prop.span);
                    collect_block_spans(&prop.body.stmts, out);
                }
            }
            DeclKind::Trait(t) => {
                for m in &t.methods {
                    out.push(m.span);
                    if let Some(body) = &m.body {
                        collect_block_spans(&body.stmts, out);
                    }
                }
            }
            DeclKind::Impl(imp) => {
                for item in &imp.items {
                    match item {
                        ImplItem::Init(init) => {
                            out.push(init.span);
                            collect_block_spans(&init.body.stmts, out);
                        }
                        ImplItem::Method(m) => {
                            out.push(m.span);
                            if let Some(body) = &m.body {
                                collect_block_spans(&body.stmts, out);
                            }
                        }
                        ImplItem::Constant(binding) => out.push(binding.span),
                    }
                }
            }
            DeclKind::ModuleLet(m) => {
                out.push(m.span);
            }
            DeclKind::Import(_) | DeclKind::Enum(_) | DeclKind::TypeAlias(_) | DeclKind::Error => {}
        }
    }
}

fn collect_block_spans(stmts: &[Stmt], out: &mut Vec<Span>) {
    for stmt in stmts {
        out.push(stmt.span);
        match &stmt.kind {
            StmtKind::Guard { else_body, .. } => collect_block_spans(&else_body.stmts, out),
            StmtKind::While { body, .. } | StmtKind::For { body, .. } => {
                collect_block_spans(&body.stmts, out);
            }
            StmtKind::Decl(inner) => collect_ast_spans(core::slice::from_ref(inner.as_ref()), out),
            StmtKind::Let { init: Some(e), .. }
            | StmtKind::Var { init: Some(e), .. }
            | StmtKind::ParLet { init: e, .. }
            | StmtKind::Assign { value: e, .. }
            | StmtKind::Return(Some(e))
            | StmtKind::Expr { expr: e, .. } => collect_expr_spans(e, out),
            StmtKind::Let { init: None, .. }
            | StmtKind::Var { init: None, .. }
            | StmtKind::Return(None)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Error => {}
        }
    }
}

fn collect_expr_spans(expr: &ast::Expr, out: &mut Vec<Span>) {
    match &expr.kind {
        ast::ExprKind::Block(b) => collect_block_spans(&b.stmts, out),
        ast::ExprKind::Closure { body, .. } => collect_block_spans(&body.stmts, out),
        ast::ExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            out.push(expr.span);
            collect_block_spans(&then_branch.stmts, out);
            if let Some(eb) = else_branch {
                collect_expr_spans(eb, out);
            }
        }
        ast::ExprKind::Match { subject, arms } => {
            out.push(expr.span);
            collect_expr_spans(subject, out);
            for arm in arms {
                out.push(arm.span);
                collect_expr_spans(&arm.body, out);
            }
        }
        ast::ExprKind::Call { callee, args, .. } => {
            collect_expr_spans(callee, out);
            for arg in args {
                collect_expr_spans(&arg.value, out);
            }
        }
        ast::ExprKind::Grouped(inner)
        | ast::ExprKind::Unary { operand: inner, .. }
        | ast::ExprKind::Propagate(inner)
        | ast::ExprKind::ForceUnwrap(inner)
        | ast::ExprKind::FieldAccess {
            receiver: inner, ..
        }
        | ast::ExprKind::TupleIndex {
            receiver: inner, ..
        }
        | ast::ExprKind::OptionalChain {
            receiver: inner, ..
        }
        | ast::ExprKind::Expect { expr: inner, .. } => collect_expr_spans(inner, out),
        ast::ExprKind::Binary { lhs, rhs, .. }
        | ast::ExprKind::Index {
            receiver: lhs,
            index: rhs,
        } => {
            collect_expr_spans(lhs, out);
            collect_expr_spans(rhs, out);
        }
        ast::ExprKind::Tuple(elems) => {
            for e in elems {
                collect_expr_spans(&e.value, out);
            }
        }
        ast::ExprKind::ArrayLit(elems) => {
            for e in elems {
                collect_expr_spans(e, out);
            }
        }
        ast::ExprKind::DictLit(entries) => {
            for (k, v) in entries {
                collect_expr_spans(k, out);
                collect_expr_spans(v, out);
            }
        }
        ast::ExprKind::InterpolatedString(parts) => {
            for part in parts {
                for e in part.expressions() {
                    collect_expr_spans(e, out);
                }
            }
        }
        _ => {}
    }
}
