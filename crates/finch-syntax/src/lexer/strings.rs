//! String literal lexing: standard `"..."`, multiline `"""..."""`, raw `#"..."#`,
//! Unicode escapes `\u{HEX}`, and nested `\(expr)` / `\#(expr)` interpolation.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use super::cursor::Cursor;
use super::fields;
use super::token::{Token, TokenKind};

/// Internal piece collected while scanning a string literal before emitting tokens.
enum RawPart {
    Text {
        text: String,
        /// Byte offset of each line's start within the source file (used for multiline indentation diagnostics).
        line_spans: Vec<(usize, usize)>,
        /// Raw lines before indentation stripping (only used for multiline strings).
        raw_lines: Vec<RawLine>,
    },
    Interp {
        formatted: bool,
        open_span: Span,
        tokens: Vec<Token>,
        close_span: Span,
    },
}

/// One raw segment of a multiline string line, keeping escape vs literal distinction
/// so indentation stripping only inspects leading literal whitespace.
struct RawLine {
    /// True if this line starts at a real newline boundary (not immediately after an interpolation on the same line).
    starts_at_newline: bool,
    /// Byte offset in the source file where this line begins.
    byte_start: usize,
    /// Leading literal horizontal whitespace before the first non-whitespace or escape character.
    leading_ws: String,
    /// Remaining content of this line after `leading_ws`.
    rest: String,
    /// True if this line had a non-empty escape or non-whitespace character (so it is not blank).
    has_content: bool,
    /// True if this line ended with a literal newline that should be preserved in output.
    ends_with_newline: bool,
    /// True if this line ends immediately before an interpolation on the same line.
    continues_to_interp: bool,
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
    // Consume opening `#`s
    for _ in 0..hash_count {
        cursor.bump();
    }

    // Check for multiline `"""`
    let is_multiline = cursor.starts_with("\"\"\"");
    if is_multiline {
        cursor.eat_str("\"\"\"");
        let open_end = cursor.pos();
        lex_multiline_string(
            cursor,
            start,
            open_end,
            hash_count,
            has_leading_whitespace,
            has_leading_newline,
            out,
            bag,
            formatted,
        );
    } else {
        cursor.eat('"');
        let open_end = cursor.pos();
        lex_singleline_string(
            cursor,
            start,
            open_end,
            hash_count,
            has_leading_whitespace,
            has_leading_newline,
            out,
            bag,
            formatted,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn lex_singleline_string(
    cursor: &mut Cursor<'_>,
    start: usize,
    open_end: usize,
    hash_count: usize,
    has_leading_whitespace: bool,
    has_leading_newline: bool,
    out: &mut Vec<Token>,
    bag: &mut DiagnosticBag,
    formatted: bool,
) {
    let mut parts: Vec<RawPart> = Vec::new();
    let mut buf = String::new();
    let mut seg_start = open_end;
    let mut has_interp = false;

    while let Some(ch) = cursor.peek() {
        if ch == '"' && has_closing_hashes(cursor, 1, hash_count) {
            let close_start = cursor.pos();
            cursor.bump(); // '"'
            for _ in 0..hash_count {
                cursor.bump();
            }
            let close_end = cursor.pos();

            if !has_interp {
                out.push(Token::new(
                    TokenKind::StringLit(buf),
                    cursor.span(start, close_end),
                    has_leading_whitespace,
                    has_leading_newline,
                ));
                return;
            }

            if !buf.is_empty() {
                parts.push(RawPart::Text {
                    text: std::mem::take(&mut buf),
                    line_spans: vec![(seg_start, close_start)],
                    raw_lines: Vec::new(),
                });
            }

            emit_interpolated(
                cursor,
                start,
                open_end,
                close_start,
                close_end,
                has_leading_whitespace,
                has_leading_newline,
                parts,
                out,
            );
            return;
        }

        if ch == '\n' || ch == '\r' {
            break;
        }

        if formatted && let Some(literal) = fields::literal_brace(cursor, bag) {
            buf.push(literal);
            continue;
        }
        let field = formatted && ch == '{';
        if field || (ch == '\\' && has_escape_hashes(cursor, hash_count)) {
            let esc_start = cursor.pos();
            cursor.bump();
            for _ in 0..hash_count {
                cursor.bump();
            }
            if field || cursor.eat('(') {
                has_interp = true;
                let open_interp_span = cursor.span(esc_start, cursor.pos());
                if !buf.is_empty() {
                    parts.push(RawPart::Text {
                        text: std::mem::take(&mut buf),
                        line_spans: vec![(seg_start, esc_start)],
                        raw_lines: Vec::new(),
                    });
                }
                let (interp_tokens, close_interp_span) =
                    fields::interpolation(cursor, bag, field, formatted, open_interp_span);
                parts.push(RawPart::Interp {
                    formatted: field,
                    open_span: open_interp_span,
                    tokens: interp_tokens,
                    close_span: close_interp_span,
                });
                seg_start = cursor.pos();
            } else {
                parse_escape_body(cursor, esc_start, &mut buf, bag);
            }
        } else {
            cursor.bump();
            buf.push(ch);
        }
    }

    // Unterminated single-line string literal
    let end = cursor.pos();
    bag.emit(
        Diagnostic::error("unterminated string literal")
            .with_code("E0003")
            .with_primary_label(cursor.span(start, end), "string literal is not closed"),
    );
    if !has_interp {
        out.push(Token::new(
            TokenKind::StringLit(buf),
            cursor.span(start, end),
            has_leading_whitespace,
            has_leading_newline,
        ));
    } else {
        if !buf.is_empty() {
            parts.push(RawPart::Text {
                text: buf,
                line_spans: vec![(seg_start, end)],
                raw_lines: Vec::new(),
            });
        }
        emit_interpolated(
            cursor,
            start,
            open_end,
            end,
            end,
            has_leading_whitespace,
            has_leading_newline,
            parts,
            out,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn lex_multiline_string(
    cursor: &mut Cursor<'_>,
    start: usize,
    open_end: usize,
    hash_count: usize,
    has_leading_whitespace: bool,
    has_leading_newline: bool,
    out: &mut Vec<Token>,
    bag: &mut DiagnosticBag,
    formatted: bool,
) {
    // Opening `"""` must be followed by optional spaces/tabs and then a newline.
    cursor.eat_while(|c| c == ' ' || c == '\t');
    if cursor.starts_with("\r\n") {
        cursor.eat_str("\r\n");
    } else if !cursor.eat('\n') {
        bag.emit(
            Diagnostic::error("multi-line string literal content must begin on a new line")
                .with_code("E0004")
                .with_primary_label(
                    cursor.span(start, cursor.pos()),
                    "expected newline after opening `\"\"\"`",
                ),
        );
    }

    let mut parts: Vec<RawPart> = Vec::new();
    let mut current_lines: Vec<RawLine> = Vec::new();
    let mut seg_start = cursor.pos();
    let mut cur_line = RawLine {
        starts_at_newline: true,
        byte_start: cursor.pos(),
        leading_ws: String::new(),
        rest: String::new(),
        has_content: false,
        ends_with_newline: false,
        continues_to_interp: false,
    };
    let mut has_interp = false;
    let mut closing_indent: Option<String> = None;
    let mut close_start = cursor.pos();
    let mut close_end = cursor.pos();

    while !cursor.is_eof() {
        // Check if current position (at start of line after only leading_ws) is closing `"""` + hashes
        if cur_line.starts_at_newline
            && !cur_line.has_content
            && cursor.starts_with("\"\"\"")
            && has_closing_hashes(cursor, 3, hash_count)
        {
            closing_indent = Some(cur_line.leading_ws.clone());
            close_start = cursor.pos();
            cursor.eat_str("\"\"\"");
            for _ in 0..hash_count {
                cursor.bump();
            }
            close_end = cursor.pos();

            // The newline immediately preceding the closing delimiter line is NOT part of the value.
            if let Some(last) = current_lines.last_mut() {
                last.ends_with_newline = false;
            }
            break;
        }

        let Some(ch) = cursor.peek() else {
            break;
        };

        if ch == '\n' || ch == '\r' {
            if ch == '\r' {
                cursor.bump();
                cursor.eat('\n');
            } else {
                cursor.bump();
            }
            cur_line.ends_with_newline = true;
            current_lines.push(cur_line);
            cur_line = RawLine {
                starts_at_newline: true,
                byte_start: cursor.pos(),
                leading_ws: String::new(),
                rest: String::new(),
                has_content: false,
                ends_with_newline: false,
                continues_to_interp: false,
            };
            continue;
        }

        if formatted && let Some(literal) = fields::literal_brace(cursor, bag) {
            cur_line.has_content = true;
            cur_line.rest.push(literal);
            continue;
        }
        let field = formatted && ch == '{';
        if field || (ch == '\\' && has_escape_hashes(cursor, hash_count)) {
            let esc_start = cursor.pos();
            cursor.bump();
            for _ in 0..hash_count {
                cursor.bump();
            }

            // Line continuation: `\` followed by optional horizontal whitespace and newline
            let saved = cursor.clone();
            cursor.eat_while(|c| c == ' ' || c == '\t');
            if !field && (cursor.starts_with("\r\n") || cursor.peek() == Some('\n')) {
                if cursor.starts_with("\r\n") {
                    cursor.eat_str("\r\n");
                } else {
                    cursor.bump();
                }
                cur_line.ends_with_newline = false;
                current_lines.push(cur_line);
                cur_line = RawLine {
                    starts_at_newline: true,
                    byte_start: cursor.pos(),
                    leading_ws: String::new(),
                    rest: String::new(),
                    has_content: false,
                    ends_with_newline: false,
                    continues_to_interp: false,
                };
                continue;
            }
            *cursor = saved;

            if field || cursor.eat('(') {
                has_interp = true;
                let open_interp_span = cursor.span(esc_start, cursor.pos());
                cur_line.has_content = true;
                cur_line.continues_to_interp = true;
                current_lines.push(cur_line);
                parts.push(RawPart::Text {
                    text: String::new(),
                    line_spans: vec![(seg_start, esc_start)],
                    raw_lines: std::mem::take(&mut current_lines),
                });

                let (interp_tokens, close_interp_span) =
                    fields::interpolation(cursor, bag, field, formatted, open_interp_span);
                parts.push(RawPart::Interp {
                    formatted: field,
                    open_span: open_interp_span,
                    tokens: interp_tokens,
                    close_span: close_interp_span,
                });

                seg_start = cursor.pos();
                cur_line = RawLine {
                    starts_at_newline: false,
                    byte_start: cursor.pos(),
                    leading_ws: String::new(),
                    rest: String::new(),
                    has_content: true,
                    ends_with_newline: false,
                    continues_to_interp: false,
                };
            } else {
                cur_line.has_content = true;
                parse_escape_body(cursor, esc_start, &mut cur_line.rest, bag);
            }
            continue;
        }

        // Ordinary character
        cursor.bump();
        if !cur_line.has_content && (ch == ' ' || ch == '\t') {
            cur_line.leading_ws.push(ch);
        } else {
            cur_line.has_content = true;
            cur_line.rest.push(ch);
        }
    }

    let indent_prefix = match closing_indent {
        Some(prefix) => prefix,
        None => {
            close_start = cursor.pos();
            close_end = cursor.pos();
            bag.emit(
                Diagnostic::error("unterminated multi-line string literal")
                    .with_code("E0003")
                    .with_primary_label(
                        cursor.span(start, close_end),
                        "multi-line string literal is not closed with `\"\"\"`",
                    ),
            );
            String::new()
        }
    };

    if !current_lines.is_empty() {
        parts.push(RawPart::Text {
            text: String::new(),
            line_spans: vec![(seg_start, close_start)],
            raw_lines: current_lines,
        });
    }

    // Apply closing-delimiter indentation stripping to all raw lines.
    for part in &mut parts {
        if let RawPart::Text {
            text, raw_lines, ..
        } = part
        {
            for line in raw_lines.iter() {
                if !line.starts_at_newline {
                    text.push_str(&line.rest);
                    if line.ends_with_newline {
                        text.push('\n');
                    }
                    continue;
                }

                if !line.has_content && !line.continues_to_interp {
                    // Blank line: ignore its whitespace; keep newline if present.
                    if line.ends_with_newline {
                        text.push('\n');
                    }
                    continue;
                }

                if let Some(stripped) = line.leading_ws.strip_prefix(&indent_prefix) {
                    text.push_str(stripped);
                } else {
                    let src = cursor.source();
                    let err_end = if !line.leading_ws.is_empty() {
                        line.byte_start + line.leading_ws.len()
                    } else {
                        src.get(line.byte_start..)
                            .and_then(|s| s.chars().next())
                            .map_or(line.byte_start, |ch| line.byte_start + ch.len_utf8())
                    };
                    let clamped_end = err_end.min(src.len());
                    bag.emit(
                        Diagnostic::error("insufficient indentation of line in multi-line string literal")
                            .with_code("E0005")
                            .with_primary_label(
                                cursor.span(line.byte_start, clamped_end),
                                format!(
                                    "line must start with at least the indentation of closing `\"\"\"` ({} whitespace characters)",
                                    indent_prefix.len()
                                ),
                            ),
                    );
                    text.push_str(&line.leading_ws);
                }

                text.push_str(&line.rest);
                if line.ends_with_newline {
                    text.push('\n');
                }
            }
        }
    }

    if !has_interp {
        let combined = parts
            .into_iter()
            .filter_map(|p| match p {
                RawPart::Text { text, .. } => Some(text),
                RawPart::Interp { .. } => None,
            })
            .collect::<String>();
        out.push(Token::new(
            TokenKind::StringLit(combined),
            cursor.span(start, close_end),
            has_leading_whitespace,
            has_leading_newline,
        ));
    } else {
        emit_interpolated(
            cursor,
            start,
            open_end,
            close_start,
            close_end,
            has_leading_whitespace,
            has_leading_newline,
            parts,
            out,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_interpolated(
    cursor: &Cursor<'_>,
    start: usize,
    open_end: usize,
    close_start: usize,
    close_end: usize,
    has_leading_whitespace: bool,
    has_leading_newline: bool,
    parts: Vec<RawPart>,
    out: &mut Vec<Token>,
) {
    out.push(Token::new(
        TokenKind::StringStart,
        cursor.span(start, open_end),
        has_leading_whitespace,
        has_leading_newline,
    ));

    for part in parts {
        match part {
            RawPart::Text {
                text, line_spans, ..
            } => {
                if !text.is_empty() {
                    let span = line_spans
                        .first()
                        .map(|&(s, e)| cursor.span(s, e))
                        .unwrap_or_else(|| cursor.span(open_end, close_start));
                    out.push(Token::new(
                        TokenKind::StringSegment(text),
                        span,
                        false,
                        false,
                    ));
                }
            }
            RawPart::Interp {
                formatted,
                open_span,
                tokens,
                close_span,
            } => {
                out.push(Token::new(
                    if formatted {
                        TokenKind::FieldStart
                    } else {
                        TokenKind::InterpStart
                    },
                    open_span,
                    false,
                    false,
                ));
                out.extend(tokens);
                out.push(Token::new(
                    if formatted {
                        TokenKind::FieldEnd
                    } else {
                        TokenKind::InterpEnd
                    },
                    close_span,
                    false,
                    false,
                ));
            }
        }
    }

    out.push(Token::new(
        TokenKind::StringEnd,
        cursor.span(close_start, close_end),
        false,
        false,
    ));
}

fn has_closing_hashes(cursor: &Cursor<'_>, quote_len: usize, hash_count: usize) -> bool {
    for i in 0..hash_count {
        if cursor.peek_byte_at(quote_len + i) != Some(b'#') {
            return false;
        }
    }
    true
}

pub fn has_escape_hashes(cursor: &Cursor<'_>, hash_count: usize) -> bool {
    for i in 0..hash_count {
        if cursor.peek_byte_at(1 + i) != Some(b'#') {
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
                    .with_code("E0006")
                    .with_primary_label(cursor.span_from(esc_start), "unknown escape sequence"),
            );
        }
        None => {
            bag.emit(
                Diagnostic::error("unterminated escape sequence in string literal")
                    .with_code("E0006")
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
                .with_code("E0006")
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
                .with_code("E0006")
                .with_primary_label(cursor.span_from(esc_start), "missing closing `}`"),
        );
        return;
    }

    let span = cursor.span_from(esc_start);
    if hex.is_empty() || hex.len() > 8 {
        bag.emit(
            Diagnostic::error("Unicode scalar escape must contain 1 to 8 hexadecimal digits")
                .with_code("E0006")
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
                .with_code("E0006")
                .with_primary_label(span, "invalid Unicode scalar"),
            );
        }
    }
}
