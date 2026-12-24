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

use finch_diagnostics::{DiagnosticBag, FileId, SourceFile, SourceMap, Span};
use finch_syntax::ast::visit::{self, Visitor};
use finch_syntax::ast::{self, Decl, DeclKind, ImplItem, Stmt};
use finch_syntax::lexer::token::TokenKind;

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

/// Finds the first `//` line comment outside strings, raw strings, and block comments
/// on a single line, using the Finch lexer's token spans.
fn find_trailing_line_comment(line: &str) -> Option<&str> {
    if !line.contains("//") {
        return None;
    }
    let mut bag = DiagnosticBag::new();
    let tokens = finch_syntax::lex(FileId::new(0), line, &mut bag);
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
            DeclKind::Struct(ast::StructDecl { computed_props, .. })
            | DeclKind::Class(ast::ClassDecl { computed_props, .. }) => {
                for prop in computed_props {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_string_with_slashes_is_not_split_as_comment() {
        let line = r##"let url = #"https://example.com"#"##;
        assert_eq!(find_trailing_line_comment(line), None);

        let src = r##"let url = #"https://example.com"#"##;
        let parsed = parse_file_suppressions(src);
        assert!(parsed.line_allows.is_empty());
        assert!(parsed.file_allows.is_empty());
    }

    #[test]
    fn raw_string_with_trailing_allow_comment_parses_directive() {
        let src = r##"let url = #"https://example.com"# // finch-lint: allow(L0001)"##;
        let parsed = parse_file_suppressions(src);
        assert_eq!(
            parsed.line_allows.get(&0),
            Some(&BTreeSet::from([LintCode::L0001]))
        );

        let multi_hash = r###"let s = ##"https://example.com/#"//finch-lint: allow(L0002)"## // finch-lint: allow(L0003)"###;
        let parsed_multi = parse_file_suppressions(multi_hash);
        assert_eq!(
            parsed_multi.line_allows.get(&0),
            Some(&BTreeSet::from([LintCode::L0003]))
        );
    }

    #[test]
    fn block_comment_and_f_string_with_slashes_do_not_hide_trailing_allow() {
        let line = r#"let s = f"{x}//not_comment" /* // finch-lint: allow(L0002) */ // finch-lint: allow(L0001)"#;
        let parsed = parse_file_suppressions(line);
        assert_eq!(
            parsed.line_allows.get(&0),
            Some(&BTreeSet::from([LintCode::L0001]))
        );
        assert_eq!(
            find_trailing_line_comment("let x = 1 /* // nested /* // */ */"),
            None
        );
        assert_eq!(find_trailing_line_comment("let x = 1 /// doc"), None);
    }

    #[test]
    fn visitor_collects_enclosing_decl_stmt_if_and_match_spans() {
        let src = "\
func demo(_ x: Int) -> Int {
    // finch-lint: allow(L0001)
    let y = match x {
        case 0 => 1
        case _ => 2
    }
    if y > 0 {
        return y
    }
    return 0
}
";
        let mut sm = SourceMap::new();
        let fid = sm.add_file("test.finch", src.to_string());
        let mut bag = DiagnosticBag::new();
        let ast_file = finch_syntax::parse_source(fid, src, &mut bag);
        assert!(bag.is_empty(), "unexpected parse errors: {bag:?}");

        let mut asts = BTreeMap::new();
        asts.insert(fid, &ast_file);
        let map = SuppressionMap::build(&sm, &asts);
        let entry = map.get(fid).expect("file entry");
        // Line 2 (`let y = match x { ... }`) should produce an enclosing span covering the match body.
        assert!(entry.span_allows.iter().any(|(sp, rules)| {
            rules.contains(&LintCode::L0001)
                && sm.get(fid).unwrap().line_index(sp.start) == 2
                && sp.len() > 20
        }));
    }
}
