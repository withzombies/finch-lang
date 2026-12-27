//! String literal lexing: standard `"..."`, multiline `"""..."""`, raw `#"..."#`,
//! Unicode escapes `\u{HEX}`, and the fields of f-strings. The former spellings
//! `\(expr)` and `\#(expr)` are read whole so that they give one error.

use finch_diagnostics::{Diagnostic, DiagnosticBag, codes};

use super::cursor::Cursor;
use super::fields::{self, FieldTokens};
use super::parenthesized::OldFields;
use super::token::{Token, TokenKind};

/// A piece of a literal, collected before its tokens are emitted.
enum Part {
    Text { text: String, span: (usize, usize) },
    Field(FieldTokens),
}

/// Part of one line of a multiline string. It keeps literal indentation apart
/// from escapes, because the closing delimiter removes only the former.
#[derive(Default)]
struct RawLine {
    /// The line begins here, and not after a field on the same line.
    starts_at_newline: bool,
    byte_start: usize,
    /// Literal spaces and tabs before the first other character or escape.
    leading_ws: String,
    /// The content after `leading_ws`.
    rest: String,
    /// False for a blank line, which loses its spaces.
    has_content: bool,
    /// The value includes the newline that ends this line.
    ends_with_newline: bool,
}

impl RawLine {
    fn starting_at(byte_start: usize) -> Self {
        Self {
            starts_at_newline: true,
            byte_start,
            ..Self::default()
        }
    }
}

/// The literal being read, from its first character to its last.
struct Literal {
    start: usize,
    /// The end of the opening delimiter.
    open_end: usize,
    hash_count: usize,
    formatted: bool,
    has_leading_whitespace: bool,
    has_leading_newline: bool,
    parts: Vec<Part>,
    old: OldFields,
}

/// Lexes a standard, raw, or multiline string literal (possibly interpolated),
/// appending all produced tokens to `out`.
pub fn lex_string(
    cursor: &mut Cursor<'_>,
    hash_count: usize,
    has_leading_whitespace: bool,
    has_leading_newline: bool,
    out: &mut Vec<Token>,
    bag: &mut DiagnosticBag,
) {
    let start = cursor.pos();
    let formatted = hash_count == 0 && cursor.eat('f');
    eat_hashes(cursor, hash_count);
    let is_multiline = cursor.eat_str("\"\"\"");
    if !is_multiline {
        cursor.eat('"');
    }
    let open_end = cursor.pos();
    let literal = Literal {
        start,
        open_end,
        hash_count,
        formatted,
        has_leading_whitespace,
        has_leading_newline,
        parts: Vec::new(),
        old: OldFields::new(start, open_end, hash_count, formatted),
    };
    if is_multiline {
        literal.lex_multiline(cursor, out, bag);
    } else {
        literal.lex_singleline(cursor, out, bag);
    }
}

impl Literal {
    fn lex_singleline(
        mut self,
        cursor: &mut Cursor<'_>,
        out: &mut Vec<Token>,
        bag: &mut DiagnosticBag,
    ) {
        let mut text = String::new();
        let mut seg_start = self.open_end;
        let mut closed = false;
        let mut close_start = cursor.pos();

        while let Some(ch) = cursor.peek() {
            if ch == '"' && has_hashes(cursor, 1, self.hash_count) {
                cursor.bump();
                eat_hashes(cursor, self.hash_count);
                closed = true;
                break;
            }
            if ch == '\n' || ch == '\r' {
                break;
            }
            if self.formatted
                && let Some(literal) = fields::literal_brace(cursor, bag)
            {
                text.push(literal);
            } else if let Some((escape, field)) = self.begin_escape(cursor, ch) {
                if let Some(body) = self.escape_body(cursor, escape, field, &mut text, bag) {
                    let span = (seg_start, escape);
                    let text = std::mem::take(&mut text);
                    self.parts.push(Part::Text { text, span });
                    self.parts.push(Part::Field(body));
                    seg_start = cursor.pos();
                }
            } else {
                cursor.bump();
                text.push(ch);
            }
            close_start = cursor.pos();
        }

        self.old.report(cursor, close_start, bag);
        if !closed {
            cursor.faults.unterminated = true;
            bag.emit(
                Diagnostic::error("unterminated string literal")
                    .with_code(codes::E0003)
                    .with_primary_label(
                        cursor.span(self.start, close_start),
                        "string literal is not closed",
                    ),
            );
        }
        let span = (seg_start, close_start);
        self.parts.push(Part::Text { text, span });
        self.emit(cursor, close_start, out);
    }

    fn lex_multiline(
        mut self,
        cursor: &mut Cursor<'_>,
        out: &mut Vec<Token>,
        bag: &mut DiagnosticBag,
    ) {
        // Opening `"""` must be followed by optional spaces/tabs and then a newline.
        cursor.eat_while(|c| c == ' ' || c == '\t');
        if !cursor.eat_str("\r\n") && !cursor.eat('\n') {
            bag.emit(
                Diagnostic::error("multi-line string literal content must begin on a new line")
                    .with_code(codes::E0004)
                    .with_primary_label(
                        cursor.span(self.start, cursor.pos()),
                        "expected newline after opening `\"\"\"`",
                    ),
            );
        }

        // The indentation is known only at the end, so each text part waits
        // with its lines and its place in `parts`.
        let mut texts: Vec<(usize, Vec<RawLine>)> = Vec::new();
        let mut lines: Vec<RawLine> = Vec::new();
        let mut seg_start = cursor.pos();
        let mut line = RawLine::starting_at(cursor.pos());
        let mut closing_indent: Option<String> = None;
        let mut close_start = cursor.pos();

        while let Some(ch) = cursor.peek() {
            if line.starts_at_newline
                && !line.has_content
                && cursor.starts_with("\"\"\"")
                && has_hashes(cursor, 3, self.hash_count)
            {
                closing_indent = Some(line.leading_ws);
                close_start = cursor.pos();
                cursor.eat_str("\"\"\"");
                eat_hashes(cursor, self.hash_count);
                // The newline immediately preceding the closing delimiter line is NOT part of the value.
                if let Some(last) = lines.last_mut() {
                    last.ends_with_newline = false;
                }
                break;
            }

            if ch == '\n' || ch == '\r' {
                cursor.bump();
                if ch == '\r' {
                    cursor.eat('\n');
                }
                line.ends_with_newline = true;
                lines.push(line);
                line = RawLine::starting_at(cursor.pos());
                continue;
            }

            if self.formatted
                && let Some(literal) = fields::literal_brace(cursor, bag)
            {
                line.has_content = true;
                line.rest.push(literal);
                continue;
            }
            if let Some((escape, field)) = self.begin_escape(cursor, ch) {
                // Line continuation: `\` followed by optional horizontal whitespace and newline
                let saved = cursor.clone();
                cursor.eat_while(|c| c == ' ' || c == '\t');
                if !field && (cursor.eat_str("\r\n") || cursor.eat('\n')) {
                    lines.push(line);
                    line = RawLine::starting_at(cursor.pos());
                    continue;
                }
                *cursor = saved;

                line.has_content = true;
                if let Some(body) = self.escape_body(cursor, escape, field, &mut line.rest, bag) {
                    lines.push(line);
                    texts.push((self.parts.len(), std::mem::take(&mut lines)));
                    self.parts.push(Part::Text {
                        text: String::new(),
                        span: (seg_start, escape),
                    });
                    self.parts.push(Part::Field(body));
                    seg_start = cursor.pos();
                    line = RawLine {
                        starts_at_newline: false,
                        has_content: true,
                        ..RawLine::starting_at(cursor.pos())
                    };
                }
                continue;
            }

            // Ordinary character
            cursor.bump();
            if !line.has_content && (ch == ' ' || ch == '\t') {
                line.leading_ws.push(ch);
            } else {
                line.has_content = true;
                line.rest.push(ch);
            }
        }

        let indent = closing_indent.unwrap_or_else(|| {
            close_start = cursor.pos();
            cursor.faults.unterminated = true;
            bag.emit(
                Diagnostic::error("unterminated multi-line string literal")
                    .with_code(codes::E0003)
                    .with_primary_label(
                        cursor.span(self.start, close_start),
                        "multi-line string literal is not closed with `\"\"\"`",
                    ),
            );
            String::new()
        });
        self.old.report(cursor, close_start, bag);

        texts.push((self.parts.len(), lines));
        self.parts.push(Part::Text {
            text: String::new(),
            span: (seg_start, close_start),
        });
        for (at, lines) in texts {
            if let Some(Part::Text { text, .. }) = self.parts.get_mut(at) {
                *text = strip_indentation(cursor, &lines, &indent, bag);
            }
        }
        self.emit(cursor, close_start, out);
    }

    /// Consume the start of an escape or a field. Returns its offset, and
    /// true for a field.
    fn begin_escape(&self, cursor: &mut Cursor<'_>, ch: char) -> Option<(usize, bool)> {
        let field = self.formatted && ch == '{';
        if !(field || ch == '\\' && has_hashes(cursor, 1, self.hash_count)) {
            return None;
        }
        let start = cursor.pos();
        cursor.bump();
        eat_hashes(cursor, self.hash_count);
        Some((start, field))
    }

    /// Read what follows. An escape adds to `text`.
    fn escape_body(
        &mut self,
        cursor: &mut Cursor<'_>,
        start: usize,
        field: bool,
        text: &mut String,
        bag: &mut DiagnosticBag,
    ) -> Option<FieldTokens> {
        if field {
            Some(fields::field(cursor, bag))
        } else if cursor.eat('(') {
            self.old.read(cursor, start, bag)
        } else {
            parse_escape_body(cursor, start, text, bag);
            None
        }
    }

    /// Emit one token for plain text, or the start, the parts and the end of
    /// a string with fields. The cursor is after the closing delimiter.
    fn emit(self, cursor: &Cursor<'_>, close_start: usize, out: &mut Vec<Token>) {
        let end = cursor.pos();
        let mut parts = self.parts;
        let mut first = |kind, end| {
            let span = cursor.span(self.start, end);
            let (space, newline) = (self.has_leading_whitespace, self.has_leading_newline);
            out.push(Token::new(kind, span, space, newline));
        };
        if let [Part::Text { text, .. }] = parts.as_mut_slice() {
            first(TokenKind::StringLit(std::mem::take(text)), end);
            return;
        }
        first(TokenKind::StringStart, self.open_end);
        for part in parts {
            match part {
                Part::Text { text, .. } if text.is_empty() => {}
                Part::Text { text, span } => {
                    let span = cursor.span(span.0, span.1);
                    out.push(Token::new(
                        TokenKind::StringSegment(text),
                        span,
                        false,
                        false,
                    ));
                }
                Part::Field(field) => {
                    out.push(Token::new(TokenKind::FieldStart, field.open, false, false));
                    out.extend(field.tokens);
                    out.push(Token::new(TokenKind::FieldEnd, field.close, false, false));
                }
            }
        }
        let span = cursor.span(close_start, end);
        out.push(Token::new(TokenKind::StringEnd, span, false, false));
    }
}

/// The text of `lines` without the indentation of the closing delimiter.
fn strip_indentation(
    cursor: &Cursor<'_>,
    lines: &[RawLine],
    indent: &str,
    bag: &mut DiagnosticBag,
) -> String {
    let mut text = String::new();
    for line in lines {
        // A blank line keeps only its newline.
        if line.has_content {
            if let Some(stripped) = line.leading_ws.strip_prefix(indent) {
                text.push_str(stripped);
            } else if line.starts_at_newline {
                let width = if line.leading_ws.is_empty() {
                    let rest = cursor.source().get(line.byte_start..);
                    rest.and_then(|s| s.chars().next())
                        .map_or(0, char::len_utf8)
                } else {
                    line.leading_ws.len()
                };
                bag.emit(
                    Diagnostic::error("insufficient indentation of line in multi-line string literal")
                        .with_code(codes::E0005)
                        .with_primary_label(
                            cursor.span(line.byte_start, line.byte_start + width),
                            format!(
                                "line must start with at least the indentation of closing `\"\"\"` ({} whitespace characters)",
                                indent.len()
                            ),
                        ),
                );
                text.push_str(&line.leading_ws);
            }
            text.push_str(&line.rest);
        }
        if line.ends_with_newline {
            text.push('\n');
        }
    }
    text
}

fn eat_hashes(cursor: &mut Cursor<'_>, count: usize) {
    for _ in 0..count {
        cursor.bump();
    }
}

/// True if `count` hashes follow the next `offset` bytes. An offset past
/// the end of the address space is past the end of the input.
#[cfg_attr(kani, kani::ensures(|result: &bool| *result == super::contracts::hashes_follow(cursor, offset, count)))]
pub(super) fn has_hashes(cursor: &Cursor<'_>, offset: usize, count: usize) -> bool {
    for i in 0..count {
        if cursor.peek_byte_at(offset.saturating_add(i)) != Some(b'#') {
            return false;
        }
    }
    true
}

pub(super) fn parse_escape_body(
    cursor: &mut Cursor<'_>,
    esc_start: usize,
    buf: &mut String,
    bag: &mut DiagnosticBag,
) {
    match cursor.bump() {
        Some('"') => buf.push('"'),
        Some('\'') => buf.push('\''),
        Some('\\') => buf.push('\\'),
        Some('n') => buf.push('\n'),
        Some('r') => buf.push('\r'),
        Some('t') => buf.push('\t'),
        Some('0') => buf.push('\0'),
        Some('u') => parse_unicode_escape(cursor, esc_start, buf, bag),
        Some(other) => {
            bag.emit(
                Diagnostic::error(format!("invalid escape sequence `\\{other}`"))
                    .with_code(codes::E0006)
                    .with_primary_label(cursor.span_from(esc_start), "unknown escape sequence"),
            );
        }
        None => {
            bag.emit(
                Diagnostic::error("unterminated escape sequence in string literal")
                    .with_code(codes::E0006)
                    .with_primary_label(cursor.span_from(esc_start), "incomplete escape"),
            );
        }
    }
}

fn parse_unicode_escape(
    cursor: &mut Cursor<'_>,
    esc_start: usize,
    buf: &mut String,
    bag: &mut DiagnosticBag,
) {
    if !cursor.eat('{') {
        bag.emit(
            Diagnostic::error("expected `{` after `\\u` in Unicode scalar escape")
                .with_code(codes::E0006)
                .with_primary_label(cursor.span_from(esc_start), "expected `{HEX}`"),
        );
        return;
    }

    let hex_start = cursor.pos();
    cursor.eat_while(|c| c.is_ascii_hexdigit());
    let hex = cursor.slice_from(hex_start);

    if !cursor.eat('}') {
        bag.emit(
            Diagnostic::error("unterminated Unicode scalar escape; expected `}`")
                .with_code(codes::E0006)
                .with_primary_label(cursor.span_from(esc_start), "missing closing `}`"),
        );
        return;
    }

    let span = cursor.span_from(esc_start);
    if hex.is_empty() || hex.len() > 8 {
        bag.emit(
            Diagnostic::error("Unicode scalar escape must contain 1 to 8 hexadecimal digits")
                .with_code(codes::E0006)
                .with_primary_label(span, "invalid Unicode scalar escape"),
        );
        return;
    }

    match u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
        Some(ch) => buf.push(ch),
        None => {
            bag.emit(
                Diagnostic::error(format!(
                    "`\\u{{{hex}}}` is not a valid Unicode scalar value"
                ))
                .with_code(codes::E0006)
                .with_primary_label(span, "invalid Unicode scalar"),
            );
        }
    }
}
