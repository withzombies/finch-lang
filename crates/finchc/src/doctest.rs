//! Rust-book-style Markdown doctest runner for Finch (`finchc doctest` / `finch doctest`).
//!
//! Discovers fenced ` ```finch ` code blocks inside `.md` files, strips `# ` hidden
//! setup lines (without touching `#if`, `#elseif`, `#else`, `#endif`, `#expect`, or
//! raw strings `#"..."#`), hoists top-level `import` and declaration items while
//! auto-wrapping bare statements inside `func main()`, and checks every block through
//! the full `finch-sema` + `finch-mir` pipeline. Ordinary and `no_run` examples
//! also run `finch-lint` on that same typed package. Use `--run` to execute
//! runnable snippets, `--extended` to include design checks and `--deny-warnings`
//! to fail on lint warnings.

use core::fmt::Write as _;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::backend::{LoweredProgram, Product};
use finch_abi::SupportedTarget;
use finch_bindgen::validate_target;
use finch_codegen::{LinkOptions, compile_verified, link_executable};
use finch_diagnostics::{ColorMode, DiagnosticBag, DiagnosticEmitter, FileId};
use finch_lint::LintConfig;
use finch_sema::{PackageInput, SemaConfig, check_package};
use finch_syntax::lexer::lex;
use finch_syntax::lexer::newlines::insert_virtual_semicolons;
use finch_syntax::lexer::token::{Keyword, Token, TokenKind};
use serde_json::Value as JsonValue;

use crate::driver::DriverError;
use crate::runtime_locator::{RuntimeSearchConfig, locate_runtime_lib};
use crate::stdlib_docs::{Origins, Reference};

pub mod command;
mod lint;

static DOCTEST_RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Execution/check mode parsed from a Markdown fenced code block info string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DoctestMode {
    /// Default (` ```finch `): must pass `finch-sema` + `finch-mir`; executes if `--run`.
    Check,
    /// ` ```finch,no_run `: must pass `finch-sema` + `finch-mir`, never executed.
    NoRun,
    /// ` ```finch,compile_fail `: must fail `finch-syntax`, `finch-sema`, or `finch-mir`.
    CompileFail,
    /// ` ```finch,ignore `: skipped and counted as ignored.
    Ignore,
}

impl DoctestMode {
    /// Returns a concise display label for this mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::NoRun => "no_run",
            Self::CompileFail => "compile_fail",
            Self::Ignore => "ignore",
        }
    }
}

/// A single extracted ` ```finch ` code block from a Markdown document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctestBlock {
    /// Path to the Markdown chapter or standard library source containing the fence.
    pub file: PathBuf,
    /// 1-based line number of the opening fence line in `file`.
    pub start_line: usize,
    /// 1-based index of this Finch doctest block within the rendered chapter.
    pub index: usize,
    /// Parsed doctest mode (`Check`, `NoRun`, `CompileFail`, `Ignore`).
    pub mode: DoctestMode,
    /// Raw contents inside the fence (before stripping `# ` hidden lines).
    pub raw_source: String,
}

impl DoctestBlock {
    /// Formats a crisp Rust-style location label such as `guide/src/basics.md:45 (doctest #3)`.
    pub fn display_label(&self) -> String {
        format!(
            "{}:{} (doctest #{})",
            self.file.display(),
            self.start_line,
            self.index
        )
    }
}

/// Prepared Finch source ready for semantic analysis and MIR lowering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedDoctest {
    /// Final compilable Finch source code.
    pub source: String,
    /// Whether bare statements were wrapped inside a generated function.
    pub wrapped: bool,
    /// Whether the prepared source defines a top-level `func main`.
    pub has_main: bool,
    /// Whether the prepared source contains at least one `@Test` function.
    pub has_test: bool,
}

/// Options controlling `run_doctests`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DoctestOptions {
    /// File or directory to scan for `.md` files (`None` auto-discovers `guide/src`, `doc`, or `README.md`).
    pub path: Option<PathBuf>,
    /// When `true`, compile and execute runnable `Check` doctests and assert exit code 0.
    pub run: bool,
    /// Also run the opt-in group from `finch lint --extended`.
    pub extended: bool,
    /// Treat each block with unsuppressed lint warnings as one failed doctest.
    pub deny_warnings: bool,
    /// Build executed doctests in release mode.
    pub release: bool,
    /// Explicit path to `libfinch_rt.a` (used when `--run` is enabled).
    pub runtime_lib: Option<PathBuf>,
    /// Optional target triple override.
    pub target: Option<String>,
    /// Substring of the chapter path or the source label `<file>:<line> (doctest #<n>)`.
    pub filter: Option<String>,
}

/// Recorded failure for a single Markdown doctest block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctestFailure {
    /// Path to the Markdown chapter or standard library source containing the fence.
    pub file: PathBuf,
    /// 1-based line number of the opening fence.
    pub start_line: usize,
    /// 1-based block index within the rendered chapter.
    pub index: usize,
    /// Mode of the failing block.
    pub mode: DoctestMode,
    /// Human-readable reason / rendered compiler diagnostic.
    pub reason: String,
}

impl DoctestFailure {
    /// Formats `<file>:<line> (doctest #<index>)`.
    pub fn display_label(&self) -> String {
        format!(
            "{}:{} (doctest #{})",
            self.file.display(),
            self.start_line,
            self.index
        )
    }
}

/// Summary report returned by [`run_doctests`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DoctestReport {
    /// Number of `.md` files scanned.
    pub files_scanned: usize,
    /// Number of doctest blocks that passed.
    pub passed: usize,
    /// Number of doctest blocks that failed.
    pub failed: usize,
    /// Number of doctest blocks skipped via `ignore` (or filter).
    pub ignored: usize,
    /// Detailed failure entries in deterministic execution order.
    pub failures: Vec<DoctestFailure>,
    /// Rendered lint diagnostics in chapter and original source order.
    pub warnings: Vec<String>,
}

impl DoctestReport {
    /// Returns `true` when zero doctests failed.
    pub const fn all_passed(&self) -> bool {
        self.failed == 0
    }

    /// Formats a human-readable summary and any failure diagnostics.
    pub fn render(&self) -> String {
        self.render_warnings() + &self.render_results()
    }

    fn render_warnings(&self) -> String {
        if self.warnings.is_empty() {
            return String::new();
        }
        let summary = finch_lint::format_summary("doctest", self.warnings.len());
        format!("{}{}\n", self.warnings.join("\n"), summary)
    }

    fn render_results(&self) -> String {
        let mut out = String::new();
        for failure in &self.failures {
            let _ = writeln!(
                out,
                "---- {} [{}] FAILED ----",
                failure.display_label(),
                failure.mode.as_str()
            );
            out.push_str(&failure.reason);
            if !failure.reason.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
        let status = if self.all_passed() { "ok" } else { "FAILED" };
        let _ = writeln!(
            out,
            "doctest result: {status}. {} passed; {} failed; {} ignored ({} file(s))",
            self.passed, self.failed, self.ignored, self.files_scanned
        );
        out
    }
}

/// Parses a Markdown code fence info string (the text after ```` ``` ```` or `~~~`).
///
/// Returns `Some(DoctestMode)` when the first comma- or whitespace-delimited token is
/// `"finch"`, and `None` for any other language (such as `"rust"`, `"swift"`, `"sh"`,
/// or `"finchx"`).
pub fn parse_fence_info(info: &str) -> Option<DoctestMode> {
    let trimmed = info.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut tokens = trimmed
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|tok| !tok.is_empty());

    let lang = tokens.next()?;
    if lang != "finch" {
        return None;
    }

    let mut mode = DoctestMode::Check;
    for modifier in tokens {
        match modifier {
            "ignore" => return Some(DoctestMode::Ignore),
            "compile_fail" => mode = DoctestMode::CompileFail,
            "no_run" if mode != DoctestMode::CompileFail => {
                mode = DoctestMode::NoRun;
            }
            _ => {}
        }
    }

    Some(mode)
}

/// Unwraps Rust-book-style `# ` hidden setup lines from a Finch doctest snippet.
///
/// Rules:
/// - A line matching `^[ \t]*#$` becomes an empty line `""` (preserving exact line count).
/// - A line matching `^[ \t]*#[ \t](.*)$` removes the `# ` / `#\t` prefix (preserving
///   leading indentation and exact line count).
/// - Compiler directives (`#if`, `#elseif`, `#else`, `#endif`, `#expect`) and raw string
///   delimiters (`#"..."#`, `##"..."##`) are NEVER stripped.
pub fn unwrap_hidden_lines(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity(raw.len());
    let mut first = true;
    for raw_line in raw.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;

        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let ws_len = line
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();
        let rest = &line[ws_len..];

        if rest == "#" {
            // Standalone `#` -> empty line preserving line alignment.
        } else if let Some(after_hash) =
            rest.strip_prefix("# ").or_else(|| rest.strip_prefix("#\t"))
        {
            out.push_str(&line[..ws_len]);
            out.push_str(after_hash);
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Extracts all Finch fenced code blocks from a Markdown document in source order.
///
/// Properly tracks outer fence character (`` ` `` or `~`) and length so nested fences
/// inside outer non-Finch blocks (e.g. ```` ````markdown ```` showing ```` ```finch ````)
/// are not misclassified.
pub fn extract_markdown_doctests(path: &Path, markdown: &str) -> Vec<DoctestBlock> {
    extract_fences(path, markdown, &Origins::new())
}

/// Expand once for both the CLI and mdBook. Parse the final chapter, so an
/// enclosing Markdown fence, hidden line or repeated snippet keeps its meaning.
fn chapter_doctests(
    reference: &mut Reference,
    path: &Path,
    markdown: &mut String,
    target: SupportedTarget,
) -> Result<Vec<DoctestBlock>, DriverError> {
    let origins = reference.expand(path, markdown, target)?;
    Ok(extract_fences(path, markdown, &origins))
}

pub(crate) fn extract_fences(path: &Path, markdown: &str, origins: &Origins) -> Vec<DoctestBlock> {
    struct ActiveFence {
        fence_char: char,
        fence_len: usize,
        finch_mode: Option<DoctestMode>,
        start_line: usize,
        start_byte: usize,
        body: String,
    }

    let mut blocks = Vec::new();
    let mut active: Option<ActiveFence> = None;
    let mut finch_index: usize = 0;
    let mut offset = 0;

    for (zero_idx, raw_line) in markdown.split('\n').enumerate() {
        let line_no = zero_idx + 1;
        let start_byte = offset;
        offset += raw_line.len() + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if let Some(mut fence) = active.take() {
            if is_closing_fence(line, fence.fence_char, fence.fence_len) {
                if let Some(mode) = fence.finch_mode {
                    finch_index += 1;
                    let (file, start_line) = origins
                        .get(&fence.start_byte)
                        .cloned()
                        .unwrap_or_else(|| (path.to_owned(), fence.start_line));
                    blocks.push(DoctestBlock {
                        file,
                        start_line,
                        index: finch_index,
                        mode,
                        raw_source: fence.body,
                    });
                }
            } else {
                if line_no > fence.start_line + 1 {
                    fence.body.push('\n');
                }
                fence.body.push_str(line);
                active = Some(fence);
            }
            continue;
        }

        if let Some((fence_char, fence_len, info)) = parse_opening_fence(line) {
            let finch_mode = parse_fence_info(info);
            active = Some(ActiveFence {
                fence_char,
                fence_len,
                finch_mode,
                start_line: line_no,
                start_byte,
                body: String::new(),
            });
        }
    }

    blocks
}

/// Parses a CommonMark-style opening code fence (`   ```info` or `~~~info`).
fn parse_opening_fence(line: &str) -> Option<(char, usize, &str)> {
    let leading_spaces = line.bytes().take_while(|b| *b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let rest = &line[leading_spaces..];
    let first = rest.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let fence_len = rest.chars().take_while(|c| *c == first).count();
    if fence_len < 3 {
        return None;
    }
    let info = &rest[fence_len..];
    // Per CommonMark, backtick info strings cannot contain backticks.
    if first == '`' && info.contains('`') {
        return None;
    }
    Some((first, fence_len, info))
}

/// Checks whether `line` closes a fence opened with `(fence_char, fence_len)`.
fn is_closing_fence(line: &str, fence_char: char, fence_len: usize) -> bool {
    let leading_spaces = line.bytes().take_while(|b| *b == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let rest = &line[leading_spaces..];
    let count = rest.chars().take_while(|c| *c == fence_char).count();
    if count < fence_len {
        return false;
    }
    rest[count..].chars().all(|c| c == ' ' || c == '\t')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkKind {
    Import,
    Decl,
    LetBinding { is_discard: bool },
    Statement,
}

#[derive(Debug, Clone)]
struct SourceChunk {
    kind: ChunkKind,
    start: usize,
    text: String,
}

/// Prepares a raw doctest snippet for compilation:
/// 1. Strips `# ` hidden lines via [`unwrap_hidden_lines`].
/// 2. Scans top-level items using the Finch lexer and virtual-semicolon rules.
/// 3. Compiles pure declaration modules as-is, or hoists `import`s and top-level
///    declarations while wrapping bare statements inside `func main()` (or
///    `func __doctest_main()` if `func main` is already declared).
pub fn prepare_doctest_source(raw: &str) -> PreparedDoctest {
    prepare(raw, &mut lint::Projection::default())
}

fn prepare(raw: &str, projection: &mut lint::Projection) -> PreparedDoctest {
    let unwrapped = unwrap_hidden_lines(raw);
    if unwrapped.trim().is_empty() {
        return PreparedDoctest {
            source: unwrapped,
            wrapped: false,
            has_main: false,
            has_test: false,
        };
    }

    let mut lex_bag = DiagnosticBag::new();
    let raw_tokens = lex(FileId(0), &unwrapped, &mut lex_bag);
    if lex_bag.has_errors() {
        // Preserve raw lexical error intact for `finch-sema` / `compile_fail`.
        return PreparedDoctest {
            source: unwrapped,
            wrapped: false,
            has_main: false,
            has_test: false,
        };
    }

    let tokens = insert_virtual_semicolons(raw_tokens);
    let (chunks, has_main, has_test, has_func, has_pub_or_type) =
        classify_top_level_chunks(&unwrapped, &tokens);

    if chunks.is_empty() {
        return PreparedDoctest {
            source: unwrapped,
            wrapped: false,
            has_main: false,
            has_test: false,
        };
    }

    let has_statements = chunks.iter().any(|c| match c.kind {
        ChunkKind::Statement => true,
        ChunkKind::LetBinding { is_discard } => is_discard || !has_func,
        ChunkKind::Import | ChunkKind::Decl => false,
    });

    // Pure declaration modules (including module-level `let` alongside a `func` or `pub`)
    // compile completely unchanged with exact original line offsets.
    if !has_statements {
        return PreparedDoctest {
            source: unwrapped,
            wrapped: false,
            has_main,
            has_test,
        };
    }

    // If there are only `pub`/type decls and no statements, we already returned above.
    let _ = has_pub_or_type;

    let mut imports = Vec::new();
    let mut decls = Vec::new();
    let mut stmts = Vec::new();

    for chunk in chunks {
        match chunk.kind {
            ChunkKind::Import => imports.push(chunk),
            ChunkKind::Decl => decls.push(chunk),
            ChunkKind::LetBinding { .. } | ChunkKind::Statement => stmts.push(chunk),
        }
    }

    let mut out = String::with_capacity(unwrapped.len() + 64);
    projection.begin(&unwrapped, &mut out);
    for group in [&imports, &decls] {
        for item in group {
            projection.write(item, &mut out, "");
        }
        if !group.is_empty() {
            out.push('\n');
        }
    }

    let wrapper_name = if has_main { "__doctest_main" } else { "main" };
    let _ = writeln!(out, "func {wrapper_name}() {{");
    for stmt in &stmts {
        projection.write(stmt, &mut out, "    ");
    }
    out.push_str("}\n");

    PreparedDoctest {
        source: out,
        wrapped: true,
        has_main: true,
        has_test,
    }
}

fn classify_top_level_chunks(
    source: &str,
    tokens: &[Token],
) -> (Vec<SourceChunk>, bool, bool, bool, bool) {
    let mut chunks = Vec::new();
    let mut has_main = false;
    let mut has_test = false;
    let mut has_func = false;
    let mut has_pub_or_type = false;

    let len = tokens.len();
    let mut i = 0;

    while i < len {
        // Skip separators and EOF.
        while i < len
            && matches!(
                tokens[i].kind,
                TokenKind::VirtualSemi | TokenKind::Semi | TokenKind::Eof
            )
        {
            i += 1;
        }
        if i >= len {
            break;
        }

        let chunk_start_tok = i;
        let start_byte = tokens[chunk_start_tok].span.start.0 as usize;

        // Attach leading `///` doc comments to the item that follows.
        while i < len
            && matches!(
                tokens[i].kind,
                TokenKind::DocComment(_) | TokenKind::VirtualSemi
            )
        {
            i += 1;
        }
        if i >= len || matches!(tokens[i].kind, TokenKind::Eof) {
            break;
        }

        let (kind, end_idx) = match classify_item_head(tokens, i) {
            ItemHead::Import(index) => (ChunkKind::Import, consume_until_stmt_end(tokens, index)),
            ItemHead::CondDirective => (ChunkKind::Statement, consume_cond_block(tokens, i)),
            ItemHead::BlockDecl {
                is_func,
                is_main,
                is_test,
                is_pub_or_type,
            } => {
                has_func |= is_func;
                has_main |= is_main;
                has_test |= is_test;
                has_pub_or_type |= is_pub_or_type;
                (ChunkKind::Decl, consume_block_decl(tokens, i))
            }
            ItemHead::LineDecl { is_pub_or_type } => {
                has_pub_or_type |= is_pub_or_type;
                (ChunkKind::Decl, consume_until_stmt_end(tokens, i))
            }
            ItemHead::LetBinding { is_discard } => (
                ChunkKind::LetBinding { is_discard },
                consume_until_stmt_end(tokens, i),
            ),
            ItemHead::Statement => (ChunkKind::Statement, consume_until_stmt_end(tokens, i)),
        };
        if let Some(text) = slice_source(source, start_byte, token_end(tokens, end_idx)) {
            chunks.push(SourceChunk {
                kind,
                start: start_byte,
                text,
            });
        }
        i = end_idx + 1;
    }

    (chunks, has_main, has_test, has_func, has_pub_or_type)
}

#[derive(Debug, Clone, Copy)]
enum ItemHead {
    Import(usize),
    CondDirective,
    BlockDecl {
        is_func: bool,
        is_main: bool,
        is_test: bool,
        is_pub_or_type: bool,
    },
    LineDecl {
        is_pub_or_type: bool,
    },
    LetBinding {
        is_discard: bool,
    },
    Statement,
}

fn classify_item_head(tokens: &[Token], mut idx: usize) -> ItemHead {
    let mut is_test = false;
    if matches!(tokens.get(idx).map(|t| &t.kind), Some(TokenKind::At))
        && matches!(
            tokens.get(idx + 1).map(|t| &t.kind),
            Some(TokenKind::Ident(name)) if name == "Test"
        )
    {
        is_test = true;
        idx += 2;
        if matches!(tokens.get(idx).map(|t| &t.kind), Some(TokenKind::LParen)) {
            let mut depth = 0usize;
            while let Some(token) = tokens.get(idx) {
                idx += 1;
                match token.kind {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        while matches!(
            tokens.get(idx).map(|t| &t.kind),
            Some(TokenKind::VirtualSemi)
        ) {
            idx += 1;
        }
    }

    let mut is_pub = false;
    if matches!(
        tokens.get(idx).map(|t| &t.kind),
        Some(TokenKind::Kw(Keyword::Pub))
    ) {
        is_pub = true;
        idx += 1;
    }

    match tokens.get(idx).map(|t| &t.kind) {
        Some(TokenKind::Kw(Keyword::Import)) if !is_pub => ItemHead::Import(idx),
        Some(TokenKind::Ident(name))
            if name == "actor"
                && matches!(
                    tokens.get(idx + 1).map(|t| &t.kind),
                    Some(TokenKind::Ident(_))
                ) =>
        {
            ItemHead::BlockDecl {
                is_func: false,
                is_main: false,
                is_test: false,
                is_pub_or_type: true,
            }
        }
        Some(TokenKind::Kw(Keyword::Func)) => {
            let is_main = matches!(
                tokens.get(idx + 1).map(|t| &t.kind),
                Some(TokenKind::Ident(name)) if name == "main"
            );
            ItemHead::BlockDecl {
                is_func: true,
                is_main,
                is_test,
                is_pub_or_type: is_pub,
            }
        }
        Some(
            TokenKind::Kw(Keyword::Struct)
            | TokenKind::Kw(Keyword::Class)
            | TokenKind::Kw(Keyword::Enum)
            | TokenKind::Kw(Keyword::Trait)
            | TokenKind::Kw(Keyword::Impl),
        ) => ItemHead::BlockDecl {
            is_func: false,
            is_main: false,
            is_test,
            is_pub_or_type: true,
        },
        Some(TokenKind::Kw(Keyword::Typealias)) => ItemHead::LineDecl {
            is_pub_or_type: true,
        },
        Some(TokenKind::Kw(Keyword::Let)) if is_pub => ItemHead::LineDecl {
            is_pub_or_type: true,
        },
        Some(TokenKind::Kw(Keyword::Let)) => {
            let is_discard = matches!(
                tokens.get(idx + 1).map(|t| &t.kind),
                Some(TokenKind::Kw(Keyword::Underscore))
            );
            ItemHead::LetBinding { is_discard }
        }
        Some(TokenKind::Hash)
            if matches!(
                tokens.get(idx + 1).map(|t| &t.kind),
                Some(TokenKind::Kw(Keyword::If))
            ) =>
        {
            ItemHead::CondDirective
        }
        _ => ItemHead::Statement,
    }
}

fn consume_block_decl(tokens: &[Token], start: usize) -> usize {
    let mut i = start;
    let mut brace_depth: usize = 0;
    let mut saw_lbrace = false;

    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Eof => return i.saturating_sub(1).max(start),
            TokenKind::LBrace => {
                brace_depth += 1;
                saw_lbrace = true;
            }
            TokenKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
                if saw_lbrace && brace_depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }

    tokens.len().saturating_sub(1).max(start)
}

fn consume_cond_block(tokens: &[Token], start: usize) -> usize {
    let mut i = start;
    let mut depth: usize = 0;

    while i < tokens.len() {
        if matches!(tokens[i].kind, TokenKind::Eof) {
            return i.saturating_sub(1).max(start);
        }
        if matches!(tokens[i].kind, TokenKind::Hash) {
            match tokens.get(i + 1).map(|t| &t.kind) {
                Some(TokenKind::Kw(Keyword::If)) => {
                    depth += 1;
                    i += 2;
                    continue;
                }
                Some(TokenKind::Ident(name)) if name == "endif" => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return (i + 1).min(tokens.len().saturating_sub(1));
                    }
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        i += 1;
    }

    tokens.len().saturating_sub(1).max(start)
}

fn consume_until_stmt_end(tokens: &[Token], start: usize) -> usize {
    let mut i = start;
    let mut brace_depth: usize = 0;
    let mut paren_depth: usize = 0;
    let mut bracket_depth: usize = 0;

    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Eof => return i.saturating_sub(1).max(start),
            TokenKind::LBrace => brace_depth += 1,
            TokenKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
            }
            TokenKind::LParen | TokenKind::InterpStart | TokenKind::FieldStart => paren_depth += 1,
            TokenKind::RParen | TokenKind::InterpEnd | TokenKind::FieldEnd => {
                paren_depth = paren_depth.saturating_sub(1);
            }
            TokenKind::LBracket => bracket_depth += 1,
            TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
            TokenKind::VirtualSemi | TokenKind::Semi
                if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 =>
            {
                // Keep `else` attached to `if`/`guard` across a newline.
                let next_is_else = matches!(
                    tokens.get(i + 1).map(|t| &t.kind),
                    Some(TokenKind::Kw(Keyword::Else))
                );
                if !next_is_else {
                    return i.saturating_sub(1).max(start);
                }
            }
            _ => {}
        }
        i += 1;
    }

    tokens.len().saturating_sub(1).max(start)
}

fn token_end(tokens: &[Token], idx: usize) -> usize {
    tokens.get(idx).map_or(0, |t| t.span.end.0 as usize)
}

fn slice_source(source: &str, start: usize, end: usize) -> Option<String> {
    if start <= end
        && end <= source.len()
        && source.is_char_boundary(start)
        && source.is_char_boundary(end)
    {
        Some(source[start..end].to_string())
    } else {
        None
    }
}

/// Discovers Markdown (`.md`) files under `target_path` in deterministic sorted order.
pub fn discover_markdown_files(target_path: Option<&Path>) -> Result<Vec<PathBuf>, DriverError> {
    let root = match target_path {
        Some(p) => p.to_path_buf(),
        None => default_doctest_root()?,
    };

    if !root.exists() {
        return Err(DriverError::Io {
            action: "locate doctest path",
            path: root,
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "path does not exist"),
        });
    }

    let mut files = Vec::new();
    if root.is_file() {
        files.push(root);
    } else {
        collect_markdown_recursive(&root, &mut files)?;
        files.sort();
    }
    Ok(files)
}

fn default_doctest_root() -> Result<PathBuf, DriverError> {
    for candidate in ["guide/src", "doc", "README.md"] {
        let p = PathBuf::from(candidate);
        if p.exists() {
            return Ok(p);
        }
    }
    Err(DriverError::Io {
        action: "discover default doctest path (tried `guide/src`, `doc`, `README.md`)",
        path: PathBuf::from("guide/src"),
        source: std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no default Markdown documentation directory found",
        ),
    })
}

fn collect_markdown_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), DriverError> {
    let entries = fs::read_dir(dir).map_err(|source| DriverError::Io {
        action: "read directory",
        path: dir.to_path_buf(),
        source,
    })?;

    let mut paths = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(|source| DriverError::Io {
            action: "read directory entry",
            path: dir.to_path_buf(),
            source,
        })?;
        paths.push(entry.path());
    }
    paths.sort();

    for path in paths {
        if path.is_dir() {
            // Skip build output & git metadata directories.
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && matches!(name, "target" | ".git" | ".finch-cache" | "node_modules")
            {
                continue;
            }
            collect_markdown_recursive(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
    Ok(())
}

/// Runs Finch Markdown doctests according to `opts` and returns a structured [`DoctestReport`].
pub fn run_doctests(opts: &DoctestOptions, color: ColorMode) -> Result<DoctestReport, DriverError> {
    let target = validate_target(opts.target.as_deref())?;
    let files = discover_markdown_files(opts.path.as_deref())?;

    let runtime_lib = if opts.run {
        Some(locate_runtime_lib(&RuntimeSearchConfig {
            target: Some(target),
            explicit_path: opts.runtime_lib.clone(),
            env_override: None,
            exe_path_override: None,
            workspace_search_start: None,
            source_checkout_override: None,
            release: opts.release,
            allow_cargo_build: true,
        })?)
    } else {
        None
    };

    let mut report = DoctestReport {
        files_scanned: files.len(),
        ..DoctestReport::default()
    };

    let mut reference = Reference::default();
    let mut blocks = Vec::new();
    for file in &files {
        let mut markdown = fs::read_to_string(file).map_err(|source| DriverError::Io {
            action: "read markdown file",
            path: file.clone(),
            source,
        })?;

        for block in chapter_doctests(&mut reference, file, &mut markdown, target)? {
            if opts.filter.as_ref().is_some_and(|filter| {
                !file.to_string_lossy().contains(filter) && !block.display_label().contains(filter)
            }) {
                report.ignored += 1;
            } else {
                blocks.push(block);
            }
        }
    }
    report.check(blocks, target, opts, runtime_lib.as_deref(), color)?;
    Ok(report)
}

impl DoctestReport {
    /// The editor reloads the entire book on a single edit. Check independent
    /// snippets concurrently with a bounded number of compiler instances. Keep
    /// native execution serial because examples may use files or a shared port.
    fn check(
        &mut self,
        mut blocks: Vec<DoctestBlock>,
        target: SupportedTarget,
        opts: &DoctestOptions,
        runtime: Option<&Path>,
        color: ColorMode,
    ) -> Result<(), DriverError> {
        let total = blocks.len();
        blocks.retain(|block| block.mode != DoctestMode::Ignore);
        self.ignored += total - blocks.len();
        let workers = if runtime.is_some() {
            1
        } else {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .min(6)
                .min(blocks.len())
        };
        let next = AtomicUsize::new(0);
        let config = LintConfig {
            target,
            extended: opts.extended,
            deny_warnings: opts.deny_warnings,
            ..LintConfig::default()
        };
        let check = || {
            let mut findings = Vec::new();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(block) = blocks.get(i) else { break };
                let mut warnings = Vec::new();
                let error = check_single_doctest(
                    block,
                    &config,
                    opts.release,
                    runtime,
                    color,
                    &mut warnings,
                )
                .err();
                if error.is_some() || !warnings.is_empty() {
                    findings.push((i, warnings, error));
                }
            }
            findings
        };
        let mut findings = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 1..workers {
                // A build on a resource-constrained host can keep going with
                // fewer workers. The calling thread also drains the same queue.
                let worker = std::thread::Builder::new().stack_size(16 * 1024 * 1024);
                if let Ok(handle) = worker.spawn_scoped(scope, check) {
                    handles.push(handle);
                }
            }
            let mut findings = check();
            for handle in handles {
                findings.extend(handle.join().map_err(|_| DriverError::Io {
                    action: "check Finch examples in",
                    path: PathBuf::from("<book>"),
                    source: std::io::Error::other("a doctest worker terminated unexpectedly"),
                })?);
            }
            Ok::<_, DriverError>(findings)
        })?;
        // Publish diagnostics in chapter and source order, regardless of
        // which blocks finished first.
        findings.sort_unstable_by_key(|(i, ..)| *i);
        self.passed += blocks.len();
        for (i, warnings, error) in findings {
            self.warnings.extend(warnings);
            if let Some(reason) = error {
                self.passed -= 1;
                self.failed += 1;
                let block = &blocks[i];
                self.failures.push(DoctestFailure {
                    file: block.file.clone(),
                    start_line: block.start_line,
                    index: block.index,
                    mode: block.mode,
                    reason,
                });
            }
        }
        Ok(())
    }
}

fn check_single_doctest(
    block: &DoctestBlock,
    config: &LintConfig,
    release: bool,
    runtime_lib: Option<&Path>,
    color: ColorMode,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let target = config.target;
    let mut projection = lint::Projection::default();
    let prepared = prepare(&block.raw_source, &mut projection);
    let virtual_name = block.display_label();
    let pkg_input = PackageInput::single_file(virtual_name, prepared.source);
    let sema = check_package(&pkg_input, SemaConfig { target });
    let expect_failure = block.mode == DoctestMode::CompileFail;
    if !sema.is_ok() {
        if expect_failure {
            return Ok(());
        }
        return Err(DiagnosticEmitter::new(&sema.source_map, color).render_bag(&sema.diagnostics));
    }

    if !expect_failure {
        *warnings = projection.warnings(block, &sema, config, color);
    }
    let product = if prepared.has_main {
        Product::Binary
    } else if prepared.has_test {
        Product::Tests
    } else {
        Product::Library
    };
    let program = match product.lower(sema, target, release) {
        Err(_) if expect_failure => return Ok(()),
        Err(error) => return Err(DiagnosticEmitter::new(&error.source_map, color).render_bag(&error.diagnostics)),
        Ok(_) if expect_failure => return Err(
            "expected doctest marked `compile_fail` to fail compilation, but it succeeded with 0 errors"
                .to_string(),
        ),
        Ok(program) => program,
    };

    if config.deny_warnings && !warnings.is_empty() {
        return Err("lint warnings denied by --deny-warnings".to_string());
    }
    if block.mode == DoctestMode::Check
        && (prepared.has_main || prepared.has_test)
        && let Some(rt_lib) = runtime_lib
    {
        compile_and_execute_doctest(program, rt_lib)?;
    }
    Ok(())
}

fn compile_and_execute_doctest(program: LoweredProgram, runtime_lib: &Path) -> Result<(), String> {
    let target = program.options.target;
    let compiled = compile_verified(&program.mir, &program.options)
        .map_err(|err| format!("codegen failed for doctest: {err}"))?;

    let seq = DOCTEST_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let bin_path = std::env::temp_dir().join(format!("finch_doctest_{pid}_{seq}"));

    let link_opts = LinkOptions::new(target, bin_path).with_runtime_lib(runtime_lib.to_path_buf());
    let linked = link_executable(&compiled, &link_opts)
        .map_err(|err| format!("linking failed for doctest: {err}"))?;

    let output_res = ProcessCommand::new(&linked.output_path).output();
    let _ = fs::remove_file(&linked.output_path);

    let output = output_res.map_err(|err| format!("failed to execute doctest binary: {err}"))?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "doctest exited with non-zero status ({})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        ));
    }

    Ok(())
}

/// Checks an mdBook custom preprocessor `[context, book]` JSON payload and returns
/// the verification [`DoctestReport`] alongside the expanded serialized `book`
/// JSON (suitable for writing to `stdout` when `report.all_passed()`).
///
/// Supports both mdBook v0.5 (`book["items"]`) and mdBook v0.4 (`book["sections"]`),
/// traversing chapters and nested `sub_items` recursively while skipping non-chapter
/// entries (`PartTitle`, `Separator`).
pub fn check_mdbook_preprocessor_json(
    input_json: &str,
    target: Option<&str>,
    release: bool,
    color: ColorMode,
) -> Result<(DoctestReport, String), DriverError> {
    check_mdbook(
        input_json,
        &DoctestOptions {
            target: target.map(str::to_owned),
            release,
            ..DoctestOptions::default()
        },
        color,
    )
}

fn check_mdbook(
    input_json: &str,
    opts: &DoctestOptions,
    color: ColorMode,
) -> Result<(DoctestReport, String), DriverError> {
    let resolved_target = validate_target(opts.target.as_deref())?;
    let mut root: JsonValue = serde_json::from_str(input_json).map_err(|err| DriverError::Io {
        action: "parse mdBook preprocessor JSON from",
        path: PathBuf::from("<stdin>"),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, err),
    })?;

    let Some(pair) = root.as_array() else {
        return Err(DriverError::Io {
            action: "validate mdBook preprocessor JSON from",
            path: PathBuf::from("<stdin>"),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected a 2-element JSON array `[context, book]`",
            ),
        });
    };
    let (Some(_context), Some(book)) = (pair.first(), pair.get(1)) else {
        return Err(DriverError::Io {
            action: "validate mdBook preprocessor JSON from",
            path: PathBuf::from("<stdin>"),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected a 2-element JSON array `[context, book]`",
            ),
        });
    };
    if pair.len() != 2 {
        return Err(DriverError::Io {
            action: "validate mdBook preprocessor JSON from",
            path: PathBuf::from("<stdin>"),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "expected a 2-element JSON array `[context, book]`, got {} elements",
                    pair.len()
                ),
            ),
        });
    }

    let key = if book.get("items").is_some() {
        "items"
    } else {
        "sections"
    };
    let book = &mut root[1];
    let Some(items) = book.get_mut(key).and_then(JsonValue::as_array_mut) else {
        return Err(DriverError::Io {
            action: "validate mdBook book JSON from",
            path: PathBuf::from("<stdin>"),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected `book.items` (mdBook 0.5+) or `book.sections` (mdBook 0.4) array",
            ),
        });
    };

    let mut report = DoctestReport::default();
    let mut blocks = Vec::new();
    collect_mdbook_items(
        items,
        resolved_target,
        &mut report,
        &mut Reference::default(),
        &mut blocks,
    )?;
    report.check(blocks, resolved_target, opts, None, color)?;

    let book_json = serde_json::to_string(book).map_err(|err| DriverError::Io {
        action: "serialize mdBook book JSON to",
        path: PathBuf::from("<stdout>"),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, err),
    })?;

    Ok((report, book_json))
}

fn collect_mdbook_items(
    items: &mut [JsonValue],
    target: SupportedTarget,
    report: &mut DoctestReport,
    reference: &mut Reference,
    blocks: &mut Vec<DoctestBlock>,
) -> Result<(), DriverError> {
    for item in items {
        let Some(chapter) = item.get_mut("Chapter").and_then(JsonValue::as_object_mut) else {
            continue;
        };

        report.files_scanned += 1;

        let chapter_label = chapter
            .get("source_path")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                chapter
                    .get("path")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                chapter
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("<chapter>");
        let chapter_path = PathBuf::from(chapter_label);

        if let Some(JsonValue::String(content)) = chapter.get_mut("content") {
            blocks.extend(chapter_doctests(reference, &chapter_path, content, target)?);
        }

        if let Some(sub_items) = chapter
            .get_mut("sub_items")
            .and_then(JsonValue::as_array_mut)
        {
            collect_mdbook_items(sub_items, target, report, reference, blocks)?;
        }
    }
    Ok(())
}

/// Runs the mdBook custom preprocessor protocol on `stdin` / `stdout` / `stderr`.
///
/// Reads `[context, book]` JSON from `stdin`, checks every ` ```finch ` block in
/// every chapter through `finch-syntax` + `finch-sema` + `finch-mir`, and:
/// - On success: writes warnings and a concise summary to `stderr`, emits the
///   book with standard library markers expanded to `stdout`, and returns `Ok(0)`.
/// - On failure: writes all rendered diagnostics to `stderr` (leaving `stdout`
///   empty) and returns `Ok(1)` so `mdbook build` / `mdbook serve` aborts.
pub fn run_mdbook_preprocessor(
    target: Option<&str>,
    release: bool,
    color: ColorMode,
) -> Result<u8, DriverError> {
    run_preprocessor(
        &DoctestOptions {
            target: target.map(str::to_owned),
            release,
            ..DoctestOptions::default()
        },
        color,
    )
}

/// Both CLI drivers use the same warning policy and keep mdBook stdout JSON-only.
pub fn execute(
    opts: &DoctestOptions,
    mdbook_preprocessor: bool,
    color: ColorMode,
) -> Result<u8, DriverError> {
    if mdbook_preprocessor {
        return run_preprocessor(opts, color);
    }
    let report = run_doctests(opts, color)?;
    eprint!("{}", report.render_warnings());
    print!("{}", report.render_results());
    Ok(u8::from(!report.all_passed()))
}

fn run_preprocessor(opts: &DoctestOptions, color: ColorMode) -> Result<u8, DriverError> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|source| DriverError::Io {
            action: "read mdBook preprocessor JSON from",
            path: PathBuf::from("<stdin>"),
            source,
        })?;

    let (report, book_json) = check_mdbook(&input, opts, color)?;
    eprint!("{}", report.render_warnings());

    if report.all_passed() {
        if report.ignored > 0 {
            eprintln!(
                "[finch-doctest] Checked {} Finch code blocks across {} chapters (0 errors, {} ignored)",
                report.passed, report.files_scanned, report.ignored
            );
        } else {
            eprintln!(
                "[finch-doctest] Checked {} Finch code blocks across {} chapters (0 errors)",
                report.passed, report.files_scanned
            );
        }
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(book_json.as_bytes())
            .and_then(|()| stdout.flush())
            .map_err(|source| DriverError::Io {
                action: "write mdBook book JSON to",
                path: PathBuf::from("<stdout>"),
                source,
            })?;
        Ok(0)
    } else {
        eprint!(
            "[finch-doctest] {} Finch code block(s) failed across {} chapters:\n{}",
            report.failed,
            report.files_scanned,
            report.render_results()
        );
        Ok(1)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parses_fence_info_modes_accurately() {
        assert_eq!(parse_fence_info("finch"), Some(DoctestMode::Check));
        assert_eq!(parse_fence_info("  finch  "), Some(DoctestMode::Check));
        assert_eq!(parse_fence_info("finch,no_run"), Some(DoctestMode::NoRun));
        assert_eq!(parse_fence_info("finch no_run"), Some(DoctestMode::NoRun));
        assert_eq!(
            parse_fence_info("finch,compile_fail"),
            Some(DoctestMode::CompileFail)
        );
        assert_eq!(parse_fence_info("finch,ignore"), Some(DoctestMode::Ignore));
        assert_eq!(
            parse_fence_info("finch,no_run,ignore"),
            Some(DoctestMode::Ignore)
        );
        assert_eq!(parse_fence_info("rust"), None);
        assert_eq!(parse_fence_info("swift"), None);
        assert_eq!(parse_fence_info("finchx"), None);
        assert_eq!(parse_fence_info(""), None);
    }

    #[test]
    fn unwraps_hidden_lines_preserving_directives_and_raw_strings() {
        let input = "\
# func helper() -> Int { 42 }
#
    # let hidden = 1
#if os(macOS)
let raw = #\"hello # world\"#
let raw2 = ##\"nested\"##
#expect(helper() == 42)
#elseif os(Linux)
let other = 2
#else
let fallback = 3
#endif";
        let out = unwrap_hidden_lines(input);
        assert_eq!(
            out.lines().count(),
            input.lines().count(),
            "line count must stay 1-to-1"
        );
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines[0], "func helper() -> Int { 42 }");
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], "    let hidden = 1");
        assert_eq!(lines[3], "#if os(macOS)");
        assert_eq!(lines[4], "let raw = #\"hello # world\"#");
        assert_eq!(lines[5], "let raw2 = ##\"nested\"##");
        assert_eq!(lines[6], "#expect(helper() == 42)");
        assert_eq!(lines[7], "#elseif os(Linux)");
        assert_eq!(lines[9], "#else");
        assert_eq!(lines[11], "#endif");
    }

    #[test]
    fn extracts_blocks_with_nested_fences_and_exact_line_numbers() {
        let md = "\
# Sample Chapter

```finch
let a = 1
```

````markdown
```finch
this is inside an outer markdown block and must not be extracted
```
````

```finch,compile_fail
let bad: Int = \"nope\"
```

~~~finch,ignore
pub func synopsisOnly() -> Void
~~~
";
        let blocks = extract_markdown_doctests(Path::new("guide/src/demo.md"), md);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].start_line, 3);
        assert_eq!(blocks[0].index, 1);
        assert_eq!(blocks[0].mode, DoctestMode::Check);
        assert_eq!(blocks[0].raw_source, "let a = 1");

        assert_eq!(blocks[1].start_line, 13);
        assert_eq!(blocks[1].index, 2);
        assert_eq!(blocks[1].mode, DoctestMode::CompileFail);

        assert_eq!(blocks[2].start_line, 17);
        assert_eq!(blocks[2].index, 3);
        assert_eq!(blocks[2].mode, DoctestMode::Ignore);
    }

    #[test]
    fn generated_diagnostics_name_the_source_fence_and_check_the_rendered_body() {
        let chapter = Path::new("guide/src/api/fixture.md");
        let source = Path::new("stdlib/fixture/example.finch");
        let heading = "# Generated example\n\n";
        let rendered = format!("{heading}```finch\nmissingFromExample()\n```\n");
        let origins = Origins::from([(heading.len(), (source.to_owned(), 8))]);
        let blocks = extract_fences(chapter, &rendered, &origins);
        let mut report = DoctestReport::default();
        report
            .check(
                blocks,
                SupportedTarget::MacOsArm64,
                &DoctestOptions::default(),
                None,
                ColorMode::Plain,
            )
            .unwrap();
        assert_eq!(report.failed, 1);
        let failure = &report.failures[0];
        assert_eq!(failure.file, source);
        assert_eq!(failure.start_line, 8);
        assert!(
            failure
                .reason
                .contains("stdlib/fixture/example.finch:8 (doctest #1)")
        );
        assert!(failure.reason.contains("missingFromExample"));
        assert!(!report.render().contains("fixture.md"));
    }

    #[test]
    fn doctest_lint_keeps_source_order_and_statement_scope_after_hoisting() {
        let markdown = r#"# Chapter

```finch
# // finch-lint: allow(L0001)
var allowed = 1
# let tag = "🐦"; var visible = 2
import sync // finch-lint: allow(unused-import)
import json
var inline = 3 // finch-lint: allow(never-mutated-var)
print(allowed + visible + inline)
```

```finch,no_run
# // finch-lint: allow(L0001)
#
var first = 1
var second = 2
print(first + second)
```

```finch,ignore
var ignored = 1
```

```finch,compile_fail
var illegal = 1
print(missing)
```
"#;
        let blocks = extract_markdown_doctests(Path::new("guide/chapter.md"), markdown);
        let mut report = DoctestReport::default();
        let opts = DoctestOptions {
            deny_warnings: true,
            ..DoctestOptions::default()
        };
        report
            .check(
                blocks,
                SupportedTarget::MacOsArm64,
                &opts,
                None,
                ColorMode::Plain,
            )
            .unwrap();
        assert_eq!(
            (report.passed, report.failed, report.ignored),
            (2, 1, 1),
            "{}",
            report.render()
        );
        assert_eq!(report.warnings.len(), 2, "{}", report.render());
        // The second statement has moved into main. The source column still
        // includes the hidden prefix and counts the bird as one character.
        assert!(report.warnings[0].contains("guide/chapter.md:6:18"));
        assert!(report.warnings[0].contains("var visible = 2"));
        assert!(report.warnings[1].contains("guide/chapter.md:8:1"));
        assert!(report.warnings[1].contains("import json"));
    }

    #[test]
    fn doctest_lint_uses_the_original_stdlib_line_even_with_identical_examples() {
        let rendered = "```finch\nfunc main() {\n    var count = 42\n    print(count)\n}\n```\n";
        let origins = Origins::from([
            (0, (PathBuf::from("stdlib/a/one.finch"), 3)),
            (rendered.len(), (PathBuf::from("stdlib/b/two.finch"), 12)),
        ]);
        let blocks = extract_fences(Path::new("reference.md"), &rendered.repeat(2), &origins);
        let mut report = DoctestReport::default();
        report
            .check(
                blocks,
                SupportedTarget::MacOsArm64,
                &DoctestOptions::default(),
                None,
                ColorMode::Plain,
            )
            .unwrap();
        assert_eq!(report.passed, 2, "{}", report.render());
        assert_eq!(report.warnings.len(), 2);
        assert!(report.warnings[0].contains("stdlib/a/one.finch:5:8"));
        assert!(report.warnings[1].contains("stdlib/b/two.finch:14:8"));
        assert!(report.warnings[1].contains("//     var count = 42"));
        assert!(!report.render().contains("reference.md"));
    }

    #[test]
    fn preserves_test_only_imports_and_contextual_actor_declarations() {
        for attr in ["@Test import json", "@Test\nimport json"] {
            let source = format!(
                "{attr}\nactor Box {{}}\n@Test func encodes() {{ #expect(json.encode(2).isOk) }}"
            );
            let prepared = prepare_doctest_source(&source);
            assert_eq!(prepared.source, source);
            assert!(prepared.has_test && !prepared.has_main && !prepared.wrapped);
            let mixed = prepare_doctest_source(&format!("{attr}\nactor Box {{}}\nprint(2)"));
            assert!(mixed.source.starts_with(attr), "{}", mixed.source);
            assert!(
                mixed.source.find("actor Box") < mixed.source.find("func main"),
                "{}",
                mixed.source
            );
            assert!(mixed.has_main && !mixed.has_test);
        }
    }

    #[test]
    fn auto_wraps_statements_and_hoists_imports_and_decls() {
        let pure_mod = "func add(_ a: Int, _ b: Int) -> Int {\n    a + b\n}\n";
        let prep_mod = prepare_doctest_source(pure_mod);
        assert!(!prep_mod.wrapped);
        assert!(!prep_mod.has_main);
        assert_eq!(prep_mod.source, pure_mod);

        let mixed = "\
import tasks
struct Item {
    let value: Int
}
let item = Item(value: 42)
assert(item.value == 42)";
        let prep_mixed = prepare_doctest_source(mixed);
        assert!(prep_mixed.wrapped);
        assert!(prep_mixed.has_main);
        assert!(prep_mixed.source.starts_with("import tasks\n"));
        assert!(prep_mixed.source.contains("struct Item {"));
        assert!(prep_mixed.source.contains("func main() {"));
        assert!(prep_mixed.source.contains("    let item = Item(value: 42)"));
    }

    #[test]
    fn runs_doctests_across_all_modes_and_reports_failures_crisply() {
        let tmp = TempDir::new().expect("tempdir");
        let md_path = tmp.path().join("sample.md");
        fs::write(
            &md_path,
            "\
# Doctest Demo

```finch
# func compute() -> Int { 42 }
let answer = compute()
assert(answer == 42)
```

```finch,no_run
func main() {
    print(\"checked but not run\")
}
```

```finch,compile_fail
let wrong: Int = \"not an int\"
```

```finch,ignore
// Bare API signature synopsis
func map<U>(_ transform: (T) -> U) -> [U]
```
",
        )
        .expect("write md");

        let report = run_doctests(
            &DoctestOptions {
                path: Some(md_path.clone()),
                run: false,
                ..DoctestOptions::default()
            },
            ColorMode::Plain,
        )
        .expect("run doctests");

        assert!(report.all_passed(), "{}", report.render());
        assert_eq!(report.files_scanned, 1);
        assert_eq!(report.passed, 3);
        assert_eq!(report.failed, 0);
        assert_eq!(report.ignored, 1);

        // Verify compile_fail fails when code compiles cleanly, and Check fails on type error.
        let bad_md = tmp.path().join("bad.md");
        fs::write(
            &bad_md,
            "\
```finch,compile_fail
let valid = 1 + 2
```

```finch
let oops: Int = true
```
",
        )
        .expect("write bad md");

        let bad_report = run_doctests(
            &DoctestOptions {
                path: Some(bad_md),
                run: false,
                ..DoctestOptions::default()
            },
            ColorMode::Plain,
        )
        .expect("run bad doctests");

        assert!(!bad_report.all_passed());
        assert_eq!(bad_report.passed, 0);
        assert_eq!(bad_report.failed, 2);
        assert!(
            bad_report.failures[0]
                .display_label()
                .contains("doctest #1")
        );
        assert!(
            bad_report.failures[1]
                .display_label()
                .contains("doctest #2")
        );
    }

    #[test]
    fn doctest_run_mode_executes_wrapped_and_main_blocks() {
        let tmp = TempDir::new().expect("tempdir");
        let md_path = tmp.path().join("exec.md");
        fs::write(
            &md_path,
            "\
```finch
var sum = 0
for i in 1...5 {
    sum += i
}
assert(sum == 15)
```

```finch
func main() {
    let x = 20 + 22
    precondition(x == 42)
}
```
",
        )
        .expect("write exec md");

        let report = run_doctests(
            &DoctestOptions {
                path: Some(md_path),
                run: true,
                ..DoctestOptions::default()
            },
            ColorMode::Plain,
        )
        .expect("run doctests with --run");

        assert!(report.all_passed(), "{}", report.render());
        assert_eq!(report.passed, 2);
        assert_eq!(report.failed, 0);
    }

    #[test]
    fn mdbook_preprocessor_checks_v05_items_and_nested_sub_items() {
        let payload = serde_json::json!([
            {
                "root": "/book",
                "config": {},
                "renderer": "html",
                "mdbook_version": "0.5.1"
            },
            {
                "items": [
                    { "PartTitle": "Part I" },
                    {
                        "Chapter": {
                            "name": "Basics",
                            "content": "# Basics\n\n```finch\nlet x: Int = 1 + 2\nassert(x == 3)\n```\n\n```finch,compile_fail\nlet bad: Int = \"nope\"\n```\n",
                            "number": [1],
                            "sub_items": [
                                {
                                    "Chapter": {
                                        "name": "Nested",
                                        "content": "```finch,no_run\nfunc helper() -> Int { 42 }\n```\n\n```finch,ignore\n// synopsis\n```\n",
                                        "number": [1, 1],
                                        "sub_items": [],
                                        "path": "nested/sub.md",
                                        "source_path": "nested/sub.md",
                                        "parent_names": ["Basics"]
                                    }
                                }
                            ],
                            "path": "basics.md",
                            "source_path": "basics.md",
                            "parent_names": []
                        }
                    },
                    "Separator",
                    {
                        "Chapter": {
                            "name": "Draft",
                            "content": "",
                            "number": [2],
                            "sub_items": [],
                            "path": null,
                            "source_path": null,
                            "parent_names": []
                        }
                    }
                ]
            }
        ]);

        let (report, book_json) =
            check_mdbook_preprocessor_json(&payload.to_string(), None, false, ColorMode::Plain)
                .expect("mdbook check");

        assert!(report.all_passed(), "{}", report.render());
        assert_eq!(report.files_scanned, 3);
        assert_eq!(report.passed, 3);
        assert_eq!(report.failed, 0);
        assert_eq!(report.ignored, 1);

        let parsed_out: JsonValue = serde_json::from_str(&book_json).expect("valid json");
        assert_eq!(parsed_out, payload[1]);
    }

    #[test]
    fn mdbook_preprocessor_supports_v04_sections_and_reports_failures() {
        let payload = serde_json::json!([
            { "root": "/book", "renderer": "html", "mdbook_version": "0.4.40" },
            {
                "sections": [
                    {
                        "Chapter": {
                            "name": "Broken",
                            "content": "# Broken\n\n```finch\nlet x: Int = \"oops\"\n```\n\n```finch,compile_fail\nlet valid = 42\n```\n",
                            "sub_items": [],
                            "path": "broken.md",
                            "source_path": "broken.md"
                        }
                    }
                ]
            }
        ]);

        let (report, _book_json) =
            check_mdbook_preprocessor_json(&payload.to_string(), None, false, ColorMode::Plain)
                .expect("mdbook check");

        assert!(!report.all_passed());
        assert_eq!(report.files_scanned, 1);
        assert_eq!(report.passed, 0);
        assert_eq!(report.failed, 2);
        assert!(report.failures[0].display_label().contains("broken.md:3"));
        assert!(report.failures[1].display_label().contains("broken.md:7"));

        // Invalid payloads return a clean DriverError instead of panicking.
        assert!(check_mdbook_preprocessor_json("not json", None, false, ColorMode::Plain).is_err());
        assert!(check_mdbook_preprocessor_json("{}", None, false, ColorMode::Plain).is_err());
        assert!(check_mdbook_preprocessor_json("[{}]", None, false, ColorMode::Plain).is_err());
    }
}
