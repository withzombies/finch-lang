//! Swiftc-style virtual statement separator rules for newlines.
//!
//! A newline terminates a statement at block/top level (`grouping_depth == 0`)
//! unless:
//! - We are inside `(...)`, `[...]`, or an f-string field.
//! - The previous token forces continuation (trailing binary/assignment
//!   operators, commas, `:`, `->`, `=>`, `.`, `?.`, opening delimiters, etc.).
//! - The next token forces continuation (leading `.`, `?.`, `where`, `->`).

use finch_diagnostics::Span;

use super::token::{Keyword, Token, TokenKind};

/// Returns `true` if a newline immediately AFTER `kind` does NOT terminate a statement.
pub fn is_trailing_continuation(kind: &TokenKind) -> bool {
    matches!(
        kind,
        // Arithmetic, wrapping, bitwise, comparison, logical, nil-coalesce, range
        TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Percent
            | TokenKind::AmpPlus
            | TokenKind::AmpMinus
            | TokenKind::AmpStar
            | TokenKind::EqEq
            | TokenKind::BangEq
            | TokenKind::Lt
            | TokenKind::LtEq
            | TokenKind::Gt
            | TokenKind::GtEq
            | TokenKind::AmpAmp
            | TokenKind::PipePipe
            | TokenKind::Amp
            | TokenKind::Pipe
            | TokenKind::Caret
            | TokenKind::Tilde
            | TokenKind::LtLt
            | TokenKind::GtGt
            | TokenKind::QuestionQuestion
            | TokenKind::DotDotLt
            | TokenKind::DotDotDot
            // Assignments
            | TokenKind::Eq
            | TokenKind::PlusEq
            | TokenKind::MinusEq
            | TokenKind::StarEq
            | TokenKind::SlashEq
            | TokenKind::PercentEq
            // Delimiters & structural continuations
            | TokenKind::Comma
            | TokenKind::Colon
            | TokenKind::Arrow
            | TokenKind::FatArrow
            | TokenKind::Dot
            | TokenKind::QuestionDot
            | TokenKind::LParen
            | TokenKind::LBracket
            | TokenKind::LBrace
            | TokenKind::At
            | TokenKind::Hash
            | TokenKind::Semi
            | TokenKind::VirtualSemi
            | TokenKind::StringStart
            | TokenKind::DimensionStart | TokenKind::FieldStart
            | TokenKind::DocComment(_)
    )
}

/// Returns `true` if a newline immediately BEFORE `kind` does NOT terminate a statement.
pub fn is_leading_continuation(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Dot
            | TokenKind::QuestionDot
            | TokenKind::Kw(Keyword::Where)
            | TokenKind::Arrow
            | TokenKind::RParen
            | TokenKind::RBracket
            | TokenKind::RBrace
            | TokenKind::Semi
            | TokenKind::VirtualSemi
            | TokenKind::DimensionEnd
            | TokenKind::FieldEnd
            | TokenKind::StringEnd
            | TokenKind::Eof
    )
}

/// Determines whether a newline between `prev` and `next` terminates a statement
/// at the given `(...)`, `[...]` and f-string field grouping depth.
pub fn newline_terminates_stmt(prev: &TokenKind, next: &TokenKind, grouping_depth: usize) -> bool {
    if grouping_depth > 0 {
        return false;
    }
    if is_trailing_continuation(prev) || is_leading_continuation(next) {
        return false;
    }
    true
}

/// Inserts [`TokenKind::VirtualSemi`] tokens wherever a newline acts as a statement
/// terminator according to Finch's Swiftc-style newline rules.
///
/// Useful for diagnostics, debugging, and unit testing statement boundary detection.
pub fn insert_virtual_semicolons(tokens: Vec<Token>) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::with_capacity(tokens.len());
    let mut grouping_depth: usize = 0;

    for tok in tokens {
        if tok.has_leading_newline
            && let Some(prev) = out.last()
            && newline_terminates_stmt(&prev.kind, &tok.kind, grouping_depth)
        {
            let vspan = Span::point(prev.span.file, prev.span.end);
            out.push(Token::new(TokenKind::VirtualSemi, vspan, false, false));
        }

        match tok.kind {
            TokenKind::LParen
            | TokenKind::LBracket
            | TokenKind::DimensionStart
            | TokenKind::FieldStart => {
                grouping_depth += 1;
            }
            TokenKind::RParen
            | TokenKind::RBracket
            | TokenKind::DimensionEnd
            | TokenKind::FieldEnd => {
                grouping_depth = grouping_depth.saturating_sub(1);
            }
            _ => {}
        }

        out.push(tok);
    }

    out
}
