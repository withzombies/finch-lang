//! `# ` hidden-line unwrapping, top-level chunk classification, import/declaration
//! hoisting, and `func main()` statement wrapping for Finch doctests.

use core::fmt::Write as _;

use finch_diagnostics::{DiagnosticBag, FileId};
use finch_syntax::lexer::lex;
use finch_syntax::lexer::newlines::insert_virtual_semicolons;
use finch_syntax::lexer::token::{Keyword, Token, TokenKind};

use super::PreparedDoctest;
use super::lint;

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
        let rest = line.get(ws_len..).unwrap_or("");

        if rest == "#" {
            // Standalone `#` -> empty line preserving line alignment.
        } else if let Some(after_hash) =
            rest.strip_prefix("# ").or_else(|| rest.strip_prefix("#\t"))
        {
            if let Some(indent) = line.get(..ws_len) {
                out.push_str(indent);
            }
            out.push_str(after_hash);
        } else {
            out.push_str(line);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkKind {
    Import,
    Decl,
    LetBinding { is_discard: bool },
    Statement,
}

#[derive(Debug, Clone)]
pub(super) struct SourceChunk {
    kind: ChunkKind,
    pub(super) start: usize,
    pub(super) text: String,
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

pub(super) fn prepare(raw: &str, projection: &mut lint::Projection) -> PreparedDoctest {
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
        while let Some(tok) = tokens.get(i)
            && matches!(
                tok.kind,
                TokenKind::VirtualSemi | TokenKind::Semi | TokenKind::Eof
            )
        {
            i += 1;
        }
        let Some(start_tok) = tokens.get(i) else {
            break;
        };
        let start_byte = start_tok.span.start.0 as usize;

        // Attach leading `///` doc comments to the item that follows.
        while let Some(tok) = tokens.get(i)
            && matches!(tok.kind, TokenKind::DocComment(_) | TokenKind::VirtualSemi)
        {
            i += 1;
        }
        if tokens
            .get(i)
            .is_none_or(|t| matches!(t.kind, TokenKind::Eof))
        {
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

    while let Some(tok) = tokens.get(i) {
        match tok.kind {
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

    while let Some(tok) = tokens.get(i) {
        if matches!(tok.kind, TokenKind::Eof) {
            return i.saturating_sub(1).max(start);
        }
        if matches!(tok.kind, TokenKind::Hash) {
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

    while let Some(tok) = tokens.get(i) {
        match tok.kind {
            TokenKind::Eof => return i.saturating_sub(1).max(start),
            TokenKind::LBrace => brace_depth += 1,
            TokenKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
            }
            TokenKind::LParen | TokenKind::DimensionStart | TokenKind::FieldStart => {
                paren_depth += 1;
            }
            TokenKind::RParen | TokenKind::DimensionEnd | TokenKind::FieldEnd => {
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
    source.get(start..end).map(ToString::to_string)
}
