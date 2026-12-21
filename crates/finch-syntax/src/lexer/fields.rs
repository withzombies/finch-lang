//! Brace fields share the expression lexer. After the format colon, every
//! character (even a space) is significant until a nested dimension or `}`.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use unicode_segmentation::UnicodeSegmentation;

use super::cursor::Cursor;
use super::token::{Keyword, Token, TokenKind};
use super::{Mode, lex_loop, strings};

pub(super) fn after_value(tokens: &[Token]) -> bool {
    tokens.last().is_some_and(|t| {
        matches!(
            &t.kind,
            TokenKind::Ident(_)
                | TokenKind::IntLit { .. }
                | TokenKind::FloatLit { .. }
                | TokenKind::StringLit(_)
                | TokenKind::StringEnd
                | TokenKind::Kw(Keyword::True | Keyword::False | Keyword::Nil | Keyword::SelfLower)
                | TokenKind::RParen
                | TokenKind::RBracket
                | TokenKind::RBrace
                | TokenKind::FormatConversion(_)
                | TokenKind::Question
                | TokenKind::Bang
        )
    })
}

/// A second trailing closure, as in `scoped { ... } onExit: { ... }`.
pub(super) fn trailing_closure_label(tokens: &[Token], cursor: &Cursor<'_>) -> bool {
    matches!(
        tokens,
        [
            ..,
            Token {
                kind: TokenKind::RBrace,
                ..
            },
            Token {
                kind: TokenKind::Ident(_),
                ..
            }
        ]
    ) && cursor
        .rest()
        .strip_prefix(':')
        .is_some_and(|s| s.trim_start().starts_with('{'))
}

pub(super) fn missing_brace(cursor: &Cursor<'_>, bag: &mut DiagnosticBag) {
    bag.emit(
        Diagnostic::error("unterminated f-string field")
            .with_code("E0014")
            .with_primary_label(cursor.span_from(cursor.pos()), "expected `}` here")
            .with_help("use `{{` or `}}` to print a literal brace"),
    );
}

/// Consume a doubled brace or diagnose a lone closing brace. An opening
/// brace that starts a real interpolation is left to the expression lexer.
pub(super) fn literal_brace(cursor: &mut Cursor<'_>, bag: &mut DiagnosticBag) -> Option<char> {
    let start = cursor.pos();
    if cursor.eat_str("{{") {
        return Some('{');
    }
    if cursor.eat('}') {
        if !cursor.eat('}') {
            bag.emit(
                Diagnostic::error("unmatched `}` in f-string")
                    .with_code("E0014")
                    .with_primary_label(cursor.span_from(start), "double this brace to write `}}`"),
            );
        }
        return Some('}');
    }
    None
}

pub(super) fn interpolation(
    cursor: &mut Cursor<'_>,
    bag: &mut DiagnosticBag,
    brace: bool,
    formatted: bool,
    open: Span,
) -> (Vec<Token>, Span) {
    if formatted && !brace {
        bag.emit(
            Diagnostic::error("parenthesized interpolation is unavailable in f-strings")
                .with_code("E0014")
                .with_primary_label(open, "use `{expression}` in an f-string"),
        );
    }
    let mut tokens = Vec::new();
    let close = lex_loop(
        cursor,
        &mut tokens,
        bag,
        if brace {
            Mode::Field
        } else {
            Mode::Interpolation
        },
    );
    (tokens, close)
}

pub(super) fn lex_spec(
    cursor: &mut Cursor<'_>,
    out: &mut Vec<Token>,
    bag: &mut DiagnosticBag,
) -> Span {
    loop {
        let start = cursor.pos();
        match cursor.peek() {
            Some('}') => {
                cursor.bump();
                return cursor.span_from(start);
            }
            Some('{') => {
                cursor.bump();
                out.push(Token::new(
                    TokenKind::InterpStart,
                    cursor.span_from(start),
                    false,
                    false,
                ));
                let mut tokens = Vec::new();
                let close = lex_loop(cursor, &mut tokens, bag, Mode::Dimension);
                out.extend(tokens);
                out.push(Token::new(TokenKind::InterpEnd, close, false, false));
            }
            Some('"' | '\n' | '\r') | None => {
                missing_brace(cursor, bag);
                return cursor.span_from(start);
            }
            Some(_) => {
                let atom = if cursor.eat('\\') {
                    let mut text = String::new();
                    strings::parse_escape_body(cursor, start, &mut text, bag);
                    text
                } else if let Some(grapheme) = cursor.rest().graphemes(true).next() {
                    cursor.eat_str(grapheme);
                    grapheme.to_owned()
                } else {
                    missing_brace(cursor, bag);
                    return cursor.span_from(start);
                };
                out.push(Token::new(
                    TokenKind::FormatAtom(atom),
                    cursor.span_from(start),
                    false,
                    false,
                ));
            }
        }
    }
}
