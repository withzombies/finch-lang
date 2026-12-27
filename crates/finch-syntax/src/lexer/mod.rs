//! Lexical analysis for Finch source files.

#[cfg(any(kani, test))]
mod contracts;
pub mod cursor;
mod fields;
pub mod newlines;
pub mod numbers;
pub use numbers::float_literal_value;
mod parenthesized;
pub mod strings;
pub mod token;

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, Span, codes};

use self::cursor::Cursor;
use self::token::{Keyword, PunctKind, Token, TokenKind};

/// Lexes `source` into a complete token stream ending with [`TokenKind::Eof`].
pub fn lex(file_id: FileId, source: &str, bag: &mut DiagnosticBag) -> Vec<Token> {
    let mut cursor = Cursor::new(file_id, source);
    let mut tokens = Vec::new();
    lex_loop(&mut cursor, &mut tokens, bag, Mode::File);

    let eof_pos = cursor.pos();
    let (ws, nl) = (false, false);
    tokens.push(Token::new(
        TokenKind::Eof,
        cursor.span(eof_pos, eof_pos),
        ws,
        nl,
    ));
    tokens
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    File,
    /// The former `\(expr)`, which is always an error.
    OldField,
    Field,
    Dimension,
}

/// Reuse normal expression lexing inside format fields and their dimensions.
/// A nested call, subscript, dictionary or closure owns its delimiters.
fn lex_loop(
    cursor: &mut Cursor<'_>,
    out: &mut Vec<Token>,
    bag: &mut DiagnosticBag,
    mode: Mode,
) -> Span {
    if cursor.nesting >= crate::MAX_NESTING {
        let span = cursor.span_from(cursor.pos());
        bag.emit(crate::too_deep(span));
        cursor.faults.too_deep = true;
        cursor.eat_while(|_| true);
        return span;
    }
    cursor.nesting += 1;
    let result = lex_tokens(cursor, out, bag, mode);
    cursor.nesting -= 1;
    result
}

fn lex_tokens(
    cursor: &mut Cursor<'_>,
    out: &mut Vec<Token>,
    bag: &mut DiagnosticBag,
    mode: Mode,
) -> Span {
    let mut depth: usize = 0;

    loop {
        let (has_ws, has_nl) = skip_whitespace_and_comments(cursor, out, bag);

        let start = cursor.pos();
        let Some(ch) = cursor.peek() else {
            if mode == Mode::OldField {
                cursor.faults.unterminated = true;
                bag.emit(
                    Diagnostic::error("unterminated string interpolation; expected `)`")
                        .with_code(codes::E0003)
                        .with_primary_label(cursor.span(start, start), "missing `)`"),
                );
            }
            if matches!(mode, Mode::Field | Mode::Dimension) {
                fields::missing_brace(cursor, bag);
            }
            return cursor.span(start, start);
        };

        if mode == Mode::OldField && ch == ')' && depth == 0 {
            cursor.bump();
            return cursor.span_from(start);
        }

        if depth == 0 && matches!(mode, Mode::Field | Mode::Dimension) {
            if cursor.eat('}') {
                return cursor.span_from(start);
            }
            if ch == '"' && fields::after_value(out) {
                fields::missing_brace(cursor, bag);
                return cursor.span(start, start);
            }
            if mode == Mode::Field {
                if ch == ':' && !fields::trailing_closure_label(out, cursor) {
                    cursor.bump();
                    out.push(Token::new(
                        TokenKind::Colon,
                        cursor.span_from(start),
                        has_ws,
                        has_nl,
                    ));
                    return fields::lex_spec(cursor, out, bag);
                }
                if ch == '!'
                    && let Some(next) = cursor.peek_second()
                    && next.is_ascii_alphabetic()
                    && (fields::after_value(out)
                        || out.last().is_some_and(|t| t.kind == TokenKind::Eq))
                {
                    cursor.bump();
                    cursor.bump();
                    out.push(Token::new(
                        TokenKind::FormatConversion(next),
                        cursor.span_from(start),
                        has_ws,
                        has_nl,
                    ));
                    continue;
                }
            }
        }

        // Raw strings: one or more `#` immediately followed by `"`
        if ch == '#' {
            let hash_count = count_raw_string_hashes(cursor);
            if hash_count > 0 {
                strings::lex_string(cursor, hash_count, has_ws, has_nl, out, bag);
                continue;
            }
        }

        // A lowercase prefix must be adjacent to the opening quote.
        if ch == '"' || cursor.starts_with("f\"") {
            strings::lex_string(cursor, 0, has_ws, has_nl, out, bag);
            continue;
        }

        // Numbers
        if ch.is_ascii_digit() {
            let kind = numbers::lex_number(cursor, bag);
            out.push(Token::new(kind, cursor.span_from(start), has_ws, has_nl));
            continue;
        }

        // Identifiers & keywords
        if is_ident_start(ch) {
            cursor.bump();
            cursor.eat_while(is_ident_continue);
            let text = cursor.slice_from(start);
            let kind = match Keyword::parse(text) {
                Some(kw) => TokenKind::Kw(kw),
                None => TokenKind::Ident(text.to_string()),
            };
            out.push(Token::new(kind, cursor.span_from(start), has_ws, has_nl));
            continue;
        }

        // Operators and punctuation (longest-match)
        if let Some(kind) = PunctKind::eat(cursor).map(TokenKind::from) {
            if mode != Mode::File {
                match kind {
                    TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                    TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                        depth = depth.saturating_sub(1)
                    }
                    _ => {}
                }
            }
            out.push(Token::new(kind, cursor.span_from(start), has_ws, has_nl));
            continue;
        }

        // Unknown character
        cursor.bump();
        let span = cursor.span_from(start);
        bag.emit(
            Diagnostic::error(format!("unexpected character `{ch}`"))
                .with_code(codes::E0000)
                .with_primary_label(span, "unrecognized token"),
        );
    }
}

/// Skips spaces, tabs, newlines, `//` line comments, and nestable `/* ... */` block comments.
/// Emits `///` doc comments directly into `out` so declarations can attach them.
/// Returns `(has_leading_whitespace, has_leading_newline)` for the token that follows.
fn skip_whitespace_and_comments(
    cursor: &mut Cursor<'_>,
    out: &mut Vec<Token>,
    bag: &mut DiagnosticBag,
) -> (bool, bool) {
    let mut has_ws = false;
    let mut has_nl = false;

    loop {
        match cursor.peek() {
            Some(' ' | '\t' | '\u{000B}' | '\u{000C}') => {
                has_ws = true;
                cursor.bump();
            }
            Some('\n') => {
                has_ws = true;
                has_nl = true;
                cursor.bump();
            }
            Some('\r') => {
                has_ws = true;
                has_nl = true;
                cursor.bump();
                cursor.eat('\n');
            }
            Some('/') if cursor.peek_second() == Some('/') => {
                // Distinguish `///` doc comment from `//` and `////` ordinary comments
                if cursor.starts_with("///") && cursor.peek_nth(3) != Some('/') {
                    let doc_start = cursor.pos();
                    cursor.eat_str("///");
                    let content_start = cursor.pos();
                    cursor.eat_while(|c| c != '\n' && c != '\r');
                    let raw_content = cursor.slice_from(content_start);
                    let content = raw_content
                        .strip_prefix(' ')
                        .unwrap_or(raw_content)
                        .to_string();
                    let span = cursor.span_from(doc_start);
                    out.push(Token::new(
                        TokenKind::DocComment(content),
                        span,
                        has_ws,
                        has_nl,
                    ));
                    // Reset leading whitespace/newline tracking after emitting doc comment token
                    has_ws = false;
                    has_nl = false;
                } else {
                    has_ws = true;
                    cursor.eat_str("//");
                    cursor.eat_while(|c| c != '\n' && c != '\r');
                }
            }
            Some('/') if cursor.peek_second() == Some('*') => {
                has_ws = true;
                let comment_start = cursor.pos();
                let (closed, saw_newline) = skip_block_comment(cursor);
                has_nl |= saw_newline;
                if !closed {
                    bag.emit(
                        Diagnostic::error("unterminated block comment")
                            .with_code(codes::E0007)
                            .with_primary_label(
                                cursor.span_from(comment_start),
                                "block comment is never closed with `*/`",
                            ),
                    );
                }
            }
            _ => break,
        }
    }

    (has_ws, has_nl)
}

/// Skips the block comment whose `/*` is next, with the comments nested in
/// it. Returns whether its `*/` was found and whether it held a newline.
pub fn skip_block_comment(cursor: &mut Cursor<'_>) -> (bool, bool) {
    cursor.eat_str("/*");
    let mut depth: usize = 1;
    let mut saw_newline = false;
    while depth > 0 && !cursor.is_eof() {
        if cursor.eat_str("/*") {
            depth = depth.saturating_add(1);
        } else if cursor.eat_str("*/") {
            depth -= 1;
        } else if matches!(cursor.bump(), Some('\n' | '\r')) {
            saw_newline = true;
        }
    }
    (depth == 0, saw_newline)
}

/// If the cursor is positioned at one or more `#` followed immediately by `"`,
/// returns the count of `#` delimiters; otherwise returns `0`.
pub fn count_raw_string_hashes(cursor: &Cursor<'_>) -> usize {
    let mut i = 0;
    while cursor.peek_byte_at(i) == Some(b'#') {
        i += 1;
    }
    if i > 0 && cursor.peek_byte_at(i) == Some(b'"') {
        i
    } else {
        0
    }
}

pub fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic()
}

pub fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}
