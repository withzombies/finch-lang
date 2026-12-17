//! Lexical analysis for Finch source files.

pub mod cursor;
pub mod newlines;
pub mod numbers;
pub mod strings;
pub mod token;

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, Span};

use self::cursor::Cursor;
use self::token::{Keyword, Token, TokenKind};

/// Lexes `source` into a complete token stream ending with [`TokenKind::Eof`].
pub fn lex(file_id: FileId, source: &str, bag: &mut DiagnosticBag) -> Vec<Token> {
    let mut cursor = Cursor::new(file_id, source);
    let mut tokens = Vec::new();
    lex_loop(&mut cursor, &mut tokens, bag, false);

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

/// Lexes an interpolated expression inside `\(...\)` until the matching `)` at depth 0.
fn lex_interpolation(cursor: &mut Cursor<'_>, bag: &mut DiagnosticBag) -> (Vec<Token>, Span) {
    let mut tokens = Vec::new();
    let close_span = lex_loop(cursor, &mut tokens, bag, true);
    (tokens, close_span)
}

/// Main lexer loop. When `stop_at_interp_rparen` is `true`, stops upon consuming
/// the matching `)` at paren depth 0 and returns its span.
fn lex_loop(
    cursor: &mut Cursor<'_>,
    out: &mut Vec<Token>,
    bag: &mut DiagnosticBag,
    stop_at_interp_rparen: bool,
) -> Span {
    let mut paren_depth: usize = 0;

    loop {
        let (has_ws, has_nl) = skip_whitespace_and_comments(cursor, out, bag);

        if cursor.is_eof() {
            let p = cursor.pos();
            if stop_at_interp_rparen {
                bag.emit(
                    Diagnostic::error("unterminated string interpolation; expected `)`")
                        .with_code("E0003")
                        .with_primary_label(cursor.span(p, p), "missing `)`"),
                );
            }
            return cursor.span(p, p);
        }

        let start = cursor.pos();
        let ch = cursor.peek().expect("checked non-eof");

        // Handle closing `)` of string interpolation
        if stop_at_interp_rparen && ch == ')' && paren_depth == 0 {
            cursor.bump();
            return cursor.span_from(start);
        }

        // Raw strings: one or more `#` immediately followed by `"`
        if ch == '#' {
            let hash_count = count_raw_string_hashes(cursor);
            if hash_count > 0 {
                strings::lex_string(
                    cursor,
                    hash_count,
                    has_ws,
                    has_nl,
                    out,
                    bag,
                    lex_interpolation,
                );
                continue;
            }
        }

        // Standard or multiline strings
        if ch == '"' {
            strings::lex_string(cursor, 0, has_ws, has_nl, out, bag, lex_interpolation);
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
        if let Some(kind) = lex_punct(cursor) {
            if stop_at_interp_rparen {
                match kind {
                    TokenKind::LParen => paren_depth += 1,
                    TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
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
                .with_code("E0000")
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
                cursor.eat_str("/*");
                let mut depth: usize = 1;
                while depth > 0 && !cursor.is_eof() {
                    if cursor.starts_with("/*") {
                        cursor.eat_str("/*");
                        depth += 1;
                    } else if cursor.starts_with("*/") {
                        cursor.eat_str("*/");
                        depth -= 1;
                    } else {
                        let c = cursor.bump();
                        if matches!(c, Some('\n' | '\r')) {
                            has_nl = true;
                        }
                    }
                }
                if depth > 0 {
                    bag.emit(
                        Diagnostic::error("unterminated block comment")
                            .with_code("E0007")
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

/// If the cursor is positioned at one or more `#` followed immediately by `"`,
/// returns the count of `#` delimiters; otherwise returns `0`.
fn count_raw_string_hashes(cursor: &Cursor<'_>) -> usize {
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

fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic()
}

fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn lex_punct(cursor: &mut Cursor<'_>) -> Option<TokenKind> {
    // 3-character operators first (longest-match)
    if cursor.eat_str("..<") {
        return Some(TokenKind::DotDotLt);
    }
    if cursor.eat_str("...") {
        return Some(TokenKind::DotDotDot);
    }

    // 2-character operators
    let two_char = [
        ("?.", TokenKind::QuestionDot),
        ("??", TokenKind::QuestionQuestion),
        ("&+", TokenKind::AmpPlus),
        ("&-", TokenKind::AmpMinus),
        ("&*", TokenKind::AmpStar),
        ("->", TokenKind::Arrow),
        ("=>", TokenKind::FatArrow),
        ("+=", TokenKind::PlusEq),
        ("-=", TokenKind::MinusEq),
        ("*=", TokenKind::StarEq),
        ("/=", TokenKind::SlashEq),
        ("%=", TokenKind::PercentEq),
        ("==", TokenKind::EqEq),
        ("!=", TokenKind::BangEq),
        ("<=", TokenKind::LtEq),
        (">=", TokenKind::GtEq),
        ("&&", TokenKind::AmpAmp),
        ("||", TokenKind::PipePipe),
        ("<<", TokenKind::LtLt),
        (">>", TokenKind::GtGt),
    ];
    for (pat, kind) in two_char {
        if cursor.eat_str(pat) {
            return Some(kind);
        }
    }

    // 1-character operators & punctuation
    let kind = match cursor.peek()? {
        '?' => TokenKind::Question,
        '!' => TokenKind::Bang,
        '+' => TokenKind::Plus,
        '-' => TokenKind::Minus,
        '*' => TokenKind::Star,
        '/' => TokenKind::Slash,
        '%' => TokenKind::Percent,
        '<' => TokenKind::Lt,
        '>' => TokenKind::Gt,
        '&' => TokenKind::Amp,
        '|' => TokenKind::Pipe,
        '^' => TokenKind::Caret,
        '~' => TokenKind::Tilde,
        '=' => TokenKind::Eq,
        ':' => TokenKind::Colon,
        ',' => TokenKind::Comma,
        '.' => TokenKind::Dot,
        ';' => TokenKind::Semi,
        '@' => TokenKind::At,
        '#' => TokenKind::Hash,
        '(' => TokenKind::LParen,
        ')' => TokenKind::RParen,
        '[' => TokenKind::LBracket,
        ']' => TokenKind::RBracket,
        '{' => TokenKind::LBrace,
        '}' => TokenKind::RBrace,
        _ => return None,
    };
    cursor.bump();
    Some(kind)
}
