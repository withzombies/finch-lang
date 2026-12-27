//! Numeric literal lexing (decimal, hex, binary, octal integers and floats).

use std::borrow::Cow;

use finch_diagnostics::{Diagnostic, DiagnosticBag, codes};

use super::cursor::Cursor;
use super::token::{IntBase, TokenKind};

/// Lexes an integer or floating-point literal starting at an ASCII digit.
pub fn lex_number(cursor: &mut Cursor<'_>, bag: &mut DiagnosticBag) -> TokenKind {
    let start = cursor.pos();

    // Check for explicit radix prefix: 0x, 0b, 0o
    if cursor.peek() == Some('0') {
        match cursor.peek_second() {
            Some('x' | 'X') => {
                cursor.bump();
                cursor.bump();
                return lex_based_int(cursor, start, IntBase::Hex, 16, bag);
            }
            Some('b' | 'B') => {
                cursor.bump();
                cursor.bump();
                return lex_based_int(cursor, start, IntBase::Binary, 2, bag);
            }
            Some('o' | 'O') => {
                cursor.bump();
                cursor.bump();
                return lex_based_int(cursor, start, IntBase::Octal, 8, bag);
            }
            _ => {}
        }
    }

    // Decimal digits and `_` separators
    cursor.eat_while(|c| c.is_ascii_digit() || c == '_');

    let mut is_float = false;

    // Fractional part: `.` followed by an ASCII digit (avoiding `0..<4`, `0...4`, `42.abs()`)
    if cursor.peek() == Some('.') && cursor.peek_second().is_some_and(|c| c.is_ascii_digit()) {
        is_float = true;
        cursor.bump(); // consume '.'
        cursor.eat_while(|c| c.is_ascii_digit() || c == '_');
    }

    // Exponent part: `e` or `E` with optional `+`/`-`
    if matches!(cursor.peek(), Some('e' | 'E')) {
        is_float = true;
        cursor.bump();
        if matches!(cursor.peek(), Some('+' | '-')) {
            cursor.bump();
        }
        let exp_start = cursor.pos();
        cursor.eat_while(|c| c.is_ascii_digit() || c == '_');
        let exp_slice = cursor.slice_from(exp_start);
        if !exp_slice.chars().any(|c| c.is_ascii_digit()) {
            let span = cursor.span_from(start);
            bag.emit(
                Diagnostic::error("expected digits in floating-point exponent")
                    .with_code(codes::E0002)
                    .with_primary_label(span, "missing exponent digits"),
            );
            // Keep the token for editor recovery without diagnosing it twice.
            return TokenKind::FloatLit {
                raw: cursor.slice_from(start).to_owned(),
            };
        }
    }

    let raw_slice = cursor.slice_from(start);
    let raw = raw_slice.to_string();
    let span = cursor.span_from(start);

    if is_float {
        match float_literal_value(&raw) {
            Some(n) if n.is_finite() => {}
            Some(_) => bag.emit(
                Diagnostic::error("floating-point literal overflows `Float64`")
                    .with_code(codes::E0002)
                    .with_primary_label(span, "this number rounds to infinity"),
            ),
            None => bag.emit(
                Diagnostic::error("invalid floating-point literal")
                    .with_code(codes::E0002)
                    .with_primary_label(span, "malformed float literal"),
            ),
        }
        TokenKind::FloatLit { raw }
    } else {
        let value = parse_u128_digits(&raw, 10, span, bag);
        TokenKind::IntLit {
            raw,
            value,
            base: IntBase::Decimal,
        }
    }
}

/// The number that the text of a float literal stands for, with its
/// separators ignored. `None` if the text is not a number.
pub fn float_literal_value(raw: &str) -> Option<f64> {
    strip_underscores(raw).parse().ok()
}

fn strip_underscores(raw: &str) -> Cow<'_, str> {
    if raw.contains('_') {
        Cow::Owned(raw.chars().filter(|&c| c != '_').collect())
    } else {
        Cow::Borrowed(raw)
    }
}

fn lex_based_int(
    cursor: &mut Cursor<'_>,
    start: usize,
    base: IntBase,
    radix: u32,
    bag: &mut DiagnosticBag,
) -> TokenKind {
    let digits_start = cursor.pos();
    cursor.eat_while(|c| c.is_ascii_alphanumeric() || c == '_');
    let digits_raw = cursor.slice_from(digits_start);
    let raw = cursor.slice_from(start).to_string();
    let span = cursor.span_from(start);

    let mut digits = digits_raw.chars().filter(|&ch| ch != '_').peekable();
    let has_digit = digits.peek().is_some();
    let error = if let Some(bad) = digits.find(|ch| !ch.is_digit(radix)) {
        Some((
            format!(
                "invalid digit `{bad}` in {} integer literal",
                base_name(base)
            ),
            "invalid digit for base",
        ))
    } else if !has_digit {
        Some((
            format!(
                "expected at least one digit after {} prefix",
                base_name(base)
            ),
            "missing digits",
        ))
    } else {
        None
    };
    if let Some((message, label)) = error {
        bag.emit(
            Diagnostic::error(message)
                .with_code(codes::E0001)
                .with_primary_label(span, label),
        );
        return TokenKind::IntLit {
            raw,
            value: 0,
            base,
        };
    }

    let value = parse_u128_digits(digits_raw, radix, span, bag);
    TokenKind::IntLit { raw, value, base }
}

fn parse_u128_digits(
    digits_raw: &str,
    radix: u32,
    span: finch_diagnostics::Span,
    bag: &mut DiagnosticBag,
) -> u128 {
    let cleaned = strip_underscores(digits_raw);
    match u128::from_str_radix(&cleaned, radix) {
        Ok(v) => v,
        Err(_) => {
            bag.emit(
                Diagnostic::error("integer literal overflows maximum supported width")
                    .with_code(codes::E0001)
                    .with_primary_label(span, "integer literal too large"),
            );
            0
        }
    }
}

fn base_name(base: IntBase) -> &'static str {
    match base {
        IntBase::Decimal => "decimal",
        IntBase::Hex => "hexadecimal",
        IntBase::Binary => "binary",
        IntBase::Octal => "octal",
    }
}
