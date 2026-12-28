//! Comments that allow what a tool reports, such as `// finch-lint: allow(...)`.
//!
//! `finch lint` and `finch mutate` each have their own [`Allowed`] names. The
//! comment can stand:
//! - on a line above an item or statement. Other comments and `@Test` may come
//!   between, but no blank line,
//! - at the end of the line itself,
//! - before all code of the file, for the whole file. A blank line follows, or
//!   an `import`.

use std::collections::{BTreeMap, BTreeSet};

use finch_diagnostics::{DiagnosticBag, FileId, SourceMap, Span};

use crate::ast::visit::{self, Visitor};
use crate::ast::{self, Decl, DeclKind, ImplItem, Stmt};
use crate::lexer::token::TokenKind;

/// A name that a comment can allow.
pub trait Allowed: Copy + Ord {
    /// The word before the colon.
    const TOOL: &'static str;
    /// What `allow(all)` stands for.
    fn all() -> Vec<Self>;
    fn parse(name: &str) -> Option<Self>;
}

/// The comments of one source file.
#[derive(Debug, Clone)]
pub struct FileAllows<C> {
    pub file_allows: BTreeSet<C>,
    pub line_allows: BTreeMap<usize, BTreeSet<C>>,
    pub span_allows: Vec<(Span, BTreeSet<C>)>,
}

impl<C> Default for FileAllows<C> {
    fn default() -> Self {
        Self {
            file_allows: BTreeSet::new(),
            line_allows: BTreeMap::new(),
            span_allows: Vec::new(),
        }
    }
}

/// The comments of all files in a [`SourceMap`].
#[derive(Debug, Clone)]
pub struct AllowMap<C> {
    files: BTreeMap<FileId, FileAllows<C>>,
}

impl<C: Allowed> AllowMap<C> {
    /// Reads all comments in `source_map` and attaches
    /// those above an item or statement to enclosing AST spans where available.
    pub fn build(source_map: &SourceMap, asts: &BTreeMap<FileId, &ast::SourceFile>) -> Self {
        let mut files = BTreeMap::new();
        for (id, ast_file) in asts {
            let Some(sf) = source_map.get(*id) else {
                continue;
            };
            let mut entry = parse_file_allows(sf.source());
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

    /// Returns `true` if `code` is allowed at `span`.
    pub fn is_allowed(&self, source_map: &SourceMap, span: Span, code: C) -> bool {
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

    /// Returns `true` if `code` is allowed at any of the candidate `spans`.
    pub fn is_allowed_any(&self, source_map: &SourceMap, spans: &[Span], code: C) -> bool {
        spans
            .iter()
            .any(|&span| self.is_allowed(source_map, span, code))
    }

    /// Returns the comments of `file_id`, if present.
    pub fn get(&self, file_id: FileId) -> Option<&FileAllows<C>> {
        self.files.get(&file_id)
    }
}

/// Reads the comments from source text.
pub fn parse_file_allows<C: Allowed>(source: &str) -> FileAllows<C> {
    let lines: Vec<&str> = source.split('\n').collect();
    let mut out = FileAllows::default();

    let mut seen_code = false;
    let mut pending_rules: BTreeSet<C> = BTreeSet::new();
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
            // `// tool: allow(...)` and the item it annotates).
            if !comment_body.starts_with('/')
                && let Some(parsed) = parse_allow_directive::<C>(comment_body)
            {
                if pending_rules.is_empty() {
                    pending_started_before_code = !seen_code;
                }
                pending_rules.extend(parsed);
            }
            continue;
        }

        // Allow `@Test` attribute lines between a comment and its `func`.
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

        // Check for a trailing `// tool: allow(...)` on the same code line.
        if let Some(comment_body) = find_trailing_line_comment(line)
            && !comment_body.starts_with('/')
            && let Some(parsed) = parse_allow_directive::<C>(comment_body)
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
/// `tool: allow(name1, name2, ...)`.
pub fn parse_allow_directive<C: Allowed>(comment_body: &str) -> Option<BTreeSet<C>> {
    let rest = comment_body.trim_start();
    let rest = rest.strip_prefix(C::TOOL)?.strip_prefix(':')?;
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
            rules.extend(C::all());
        } else if let Some(code) = C::parse(token) {
            rules.insert(code);
        }
    }

    if rules.is_empty() { None } else { Some(rules) }
}

/// Finds the first `//` line comment outside strings, raw strings, and block comments
/// on a single line, using the Finch lexer's token spans.
fn find_trailing_line_comment(line: &str) -> Option<&str> {
    if !line.contains("//") {
        return None;
    }
    let mut bag = DiagnosticBag::new();
    let tokens = crate::lex(FileId::new(0), line, &mut bag);
    let mut cursor = 0usize;
    for tok in tokens {
        if tok.kind == TokenKind::Eof {
            break;
        }
        let start = tok.span.start.to_usize();
        let end = tok.span.end.to_usize();
        if start > cursor
            && let Some(comment) = find_line_comment_in_gap(line, cursor, start)
        {
            return Some(comment);
        }
        cursor = cursor.max(end);
    }
    if cursor < line.len() {
        return find_line_comment_in_gap(line, cursor, line.len());
    }
    None
}

/// Scans a lexer-skipped gap `[from..to]` (whitespace and comments only) for the
/// first `//` outside nestable `/* ... */` block comments.
fn find_line_comment_in_gap(line: &str, from: usize, to: usize) -> Option<&str> {
    let bytes = line.as_bytes().get(from..to)?;
    let mut i = 0usize;
    let mut block_depth = 0usize;

    while i < bytes.len() {
        let b = *bytes.get(i)?;
        let next = bytes.get(i + 1).copied();
        if b == b'/' && next == Some(b'*') {
            block_depth = block_depth.saturating_add(1);
            i += 2;
            continue;
        }
        if block_depth > 0 {
            if b == b'*' && next == Some(b'/') {
                block_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if b == b'/' && next == Some(b'/') {
            return line.get(from + i + 2..);
        }
        i += 1;
    }

    None
}

fn collect_ast_spans(decls: &[Decl], out: &mut Vec<Span>) {
    let mut collector = SpanCollector(out);
    for decl in decls {
        collector.visit_decl(decl);
    }
}

struct SpanCollector<'a>(&'a mut Vec<Span>);

impl<'ast> Visitor<'ast> for SpanCollector<'_> {
    fn visit_decl(&mut self, decl: &'ast Decl) {
        self.0.push(decl.span);
        match &decl.kind {
            DeclKind::Func(f) => self.0.push(f.span),
            DeclKind::Type(t) => {
                for prop in &t.computed_props {
                    self.0.push(prop.span);
                }
            }
            DeclKind::Trait(t) => {
                for m in &t.methods {
                    self.0.push(m.span);
                }
            }
            DeclKind::Impl(imp) => {
                for item in &imp.items {
                    match item {
                        ImplItem::Init(init) => self.0.push(init.span),
                        ImplItem::Method(m) => self.0.push(m.span),
                        ImplItem::Constant(binding) => self.0.push(binding.span),
                    }
                }
            }
            DeclKind::ModuleLet(m) => self.0.push(m.span),
            DeclKind::Import(_) | DeclKind::Enum(_) | DeclKind::TypeAlias(_) | DeclKind::Error => {}
        }
        visit::walk_bodies(self, decl);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        self.0.push(stmt.span);
        visit::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'ast ast::Expr) {
        match &expr.kind {
            ast::ExprKind::If { .. } => self.0.push(expr.span),
            ast::ExprKind::Match { arms, .. } => {
                self.0.push(expr.span);
                for arm in arms {
                    self.0.push(arm.span);
                }
            }
            _ => {}
        }
        visit::walk_expr(self, expr);
    }

    fn visit_pattern(&mut self, _: &'ast ast::Pattern) {}

    fn visit_type(&mut self, _: &'ast ast::TypeExpr) {}
}
