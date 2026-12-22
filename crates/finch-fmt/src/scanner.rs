//! Lossless source scanner for Finch formatting.
//!
//! Unlike [`finch_syntax::lexer::lex`], which discards ordinary comments,
//! whitespace, and raw literal spellings, this scanner preserves every byte of
//! the input as a stream of lossless [`Item`] spans so the formatter can
//! normalize whitespace and indentation while keeping comments, `#if`
//! directives, strings (including multiline, raw, and interpolated strings),
//! and numeric literals completely intact.

#[cfg(any(kani, test))]
mod contracts;

use finch_syntax::FileId;
use finch_syntax::lexer::cursor::Cursor;
use finch_syntax::lexer::strings::has_escape_hashes;
use finch_syntax::lexer::token::Keyword;
pub use finch_syntax::lexer::token::PunctKind;
use finch_syntax::lexer::{count_raw_string_hashes, is_ident_continue, is_ident_start};

/// Kind of a lossless scanned item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Newline,
    Spaces,
    DocComment,
    LineComment,
    BlockComment,
    StringLit,
    Number,
    Kw(Keyword),
    Ident,
    Punct(PunctKind),
    Other,
}

/// A single lossless slice of the original source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item<'src> {
    pub kind: ItemKind,
    pub text: &'src str,
}

impl<'src> Item<'src> {
    pub const fn is_trivia(&self) -> bool {
        matches!(
            self.kind,
            ItemKind::Spaces
                | ItemKind::Newline
                | ItemKind::LineComment
                | ItemKind::DocComment
                | ItemKind::BlockComment
        )
    }

    pub const fn is_comment(&self) -> bool {
        matches!(
            self.kind,
            ItemKind::LineComment | ItemKind::DocComment | ItemKind::BlockComment
        )
    }

    pub const fn is_code(&self) -> bool {
        !self.is_trivia()
    }
}

/// Scans `source` losslessly into an ordered sequence of [`Item`] slices.
pub fn scan(source: &str) -> Vec<Item<'_>> {
    let mut cursor = Cursor::new(FileId::new(0), source);
    let mut items = Vec::new();
    while let Some(ch) = cursor.peek() {
        let start = cursor.pos();
        let kind = scan_item(&mut cursor, ch);
        items.push(Item {
            kind,
            text: cursor.slice_from(start),
        });
    }
    items
}

/// Move past the item that starts with `ch`.
fn scan_item(cursor: &mut Cursor<'_>, ch: char) -> ItemKind {
    if matches!(ch, '\n' | '\r') {
        cursor.bump();
        if ch == '\r' {
            cursor.eat('\n');
        }
        return ItemKind::Newline;
    }

    // Horizontal whitespace
    if matches!(ch, ' ' | '\t' | '\u{000B}' | '\u{000C}') {
        cursor.eat_while(|c| matches!(c, ' ' | '\t' | '\u{000B}' | '\u{000C}'));
        return ItemKind::Spaces;
    }

    // Line comments (`//`, `///`, `////`)
    if cursor.starts_with("//") {
        let is_doc = cursor.starts_with("///") && cursor.peek_nth(3) != Some('/');
        cursor.eat_while(|c| c != '\n' && c != '\r');
        return if is_doc {
            ItemKind::DocComment
        } else {
            ItemKind::LineComment
        };
    }

    // Nestable block comments (`/* ... */`)
    if cursor.starts_with("/*") {
        skip_block_comment(cursor);
        return ItemKind::BlockComment;
    }

    // Standard, multiline, formatted or raw strings (`#"..."#`, `#"""..."""#`)
    if skip_any_string(cursor, ch) {
        return ItemKind::StringLit;
    }

    if ch.is_ascii_digit() {
        skip_number(cursor);
        return ItemKind::Number;
    }

    if is_ident_start(ch) {
        let start = cursor.pos();
        cursor.bump();
        cursor.eat_while(is_ident_continue);
        return Keyword::parse(cursor.slice_from(start)).map_or(ItemKind::Ident, ItemKind::Kw);
    }

    if let Some(punct) = PunctKind::eat(cursor) {
        return ItemKind::Punct(punct);
    }

    cursor.bump();
    ItemKind::Other
}

/// Skip a string of any form, if one starts here.
fn skip_any_string(cursor: &mut Cursor<'_>, ch: char) -> bool {
    let hash_count = count_raw_string_hashes(cursor);
    let found = hash_count > 0 || ch == '"' || cursor.starts_with("f\"");
    if found {
        skip_string_literal(cursor, hash_count);
    }
    found
}

#[cfg_attr(kani, kani::ensures(|result: &bool| *result == contracts::closing_suffix(cursor, quote_bytes, hash_count)))]
fn has_closing_hashes(cursor: &Cursor<'_>, quote_bytes: usize, hash_count: usize) -> bool {
    for i in 0..hash_count {
        if cursor.peek_byte_at(quote_bytes.saturating_add(i)) != Some(b'#') {
            return false;
        }
    }
    true
}

fn skip_block_comment(cursor: &mut Cursor<'_>) {
    if !cursor.eat_str("/*") {
        return;
    }
    let mut depth: usize = 1;
    while depth > 0 && !cursor.is_eof() {
        if cursor.eat_str("/*") {
            depth = depth.saturating_add(1);
        } else if cursor.eat_str("*/") {
            depth = depth.saturating_sub(1);
        } else {
            let _ = cursor.bump();
        }
    }
}

fn skip_string_literal(cursor: &mut Cursor<'_>, hash_count: usize) {
    if cursor.starts_with("f\"") {
        // Delegate nested Finch expressions and specs to the real lexer.
        // The original byte slice, including debug labels, stays intact.
        let mut input = Cursor::new(FileId::new(0), cursor.rest());
        finch_syntax::lexer::strings::lex_string(
            &mut input,
            0,
            false,
            false,
            &mut Vec::new(),
            &mut finch_syntax::DiagnosticBag::new(),
        );
        let _ = cursor.eat_str(input.slice_from(0));
        return;
    }
    for _ in 0..hash_count {
        let _ = cursor.bump();
    }
    if cursor.eat_str("\"\"\"") {
        skip_multiline_string_body(cursor, hash_count);
    } else if cursor.eat('"') {
        skip_singleline_string_body(cursor, hash_count);
    }
}

fn skip_singleline_string_body(cursor: &mut Cursor<'_>, hash_count: usize) {
    while let Some(ch) = cursor.peek() {
        if ch == '"' && has_closing_hashes(cursor, 1, hash_count) {
            let _ = cursor.bump();
            for _ in 0..hash_count {
                let _ = cursor.bump();
            }
            return;
        }
        if ch == '\n' || ch == '\r' {
            return;
        }
        if ch == '\\' && has_escape_hashes(cursor, hash_count) {
            let _ = cursor.bump();
            for _ in 0..hash_count {
                let _ = cursor.bump();
            }
            if cursor.eat('(') {
                skip_interpolation_body(cursor);
            } else {
                skip_escape_tail(cursor);
            }
            continue;
        }
        let _ = cursor.bump();
    }
}

fn skip_multiline_string_body(cursor: &mut Cursor<'_>, hash_count: usize) {
    // Opening `"""` is followed by optional horizontal whitespace and a newline.
    cursor.eat_while(|c| c == ' ' || c == '\t');
    if !cursor.eat_str("\r\n") {
        let _ = cursor.eat('\n');
    }

    let mut starts_at_newline = true;
    let mut has_content = false;

    while !cursor.is_eof() {
        if starts_at_newline
            && !has_content
            && cursor.starts_with("\"\"\"")
            && has_closing_hashes(cursor, 3, hash_count)
        {
            let _ = cursor.eat_str("\"\"\"");
            for _ in 0..hash_count {
                let _ = cursor.bump();
            }
            return;
        }

        let Some(ch) = cursor.peek() else {
            return;
        };

        if ch == '\n' || ch == '\r' {
            if ch == '\r' {
                let _ = cursor.bump();
                let _ = cursor.eat('\n');
            } else {
                let _ = cursor.bump();
            }
            starts_at_newline = true;
            has_content = false;
            continue;
        }

        if ch == '\\' && has_escape_hashes(cursor, hash_count) {
            let _ = cursor.bump();
            for _ in 0..hash_count {
                let _ = cursor.bump();
            }

            // Line continuation: `\` + hashes + optional spaces/tabs + newline
            let saved = cursor.clone();
            cursor.eat_while(|c| c == ' ' || c == '\t');
            if cursor.eat_str("\r\n") || cursor.eat('\n') {
                starts_at_newline = true;
                has_content = false;
                continue;
            }
            *cursor = saved;

            if cursor.eat('(') {
                skip_interpolation_body(cursor);
                starts_at_newline = false;
                has_content = true;
            } else {
                has_content = true;
                skip_escape_tail(cursor);
            }
            continue;
        }

        let _ = cursor.bump();
        if !has_content && (ch == ' ' || ch == '\t') {
            // Still in leading indentation of this multiline string line.
        } else {
            has_content = true;
        }
    }
}

fn skip_escape_tail(cursor: &mut Cursor<'_>) {
    if let Some(esc) = cursor.bump()
        && esc == 'u'
        && cursor.eat('{')
    {
        cursor.eat_while(|c| c != '}' && c != '\n' && c != '\r');
        let _ = cursor.eat('}');
    }
}

fn skip_interpolation_body(cursor: &mut Cursor<'_>) {
    let mut paren_depth: usize = 0;

    while let Some(ch) = cursor.peek() {
        if ch == ')' && paren_depth == 0 {
            let _ = cursor.bump();
            return;
        }
        if ch == '/' && cursor.peek_second() == Some('/') {
            cursor.eat_while(|c| c != '\n' && c != '\r');
            continue;
        }
        if ch == '/' && cursor.peek_second() == Some('*') {
            skip_block_comment(cursor);
            continue;
        }
        if skip_any_string(cursor, ch) {
            continue;
        }
        if ch == '(' {
            paren_depth = paren_depth.saturating_add(1);
            let _ = cursor.bump();
            continue;
        }
        if ch == ')' {
            paren_depth = paren_depth.saturating_sub(1);
            let _ = cursor.bump();
            continue;
        }
        let _ = cursor.bump();
    }
}

fn skip_number(cursor: &mut Cursor<'_>) {
    if cursor.peek() == Some('0')
        && matches!(
            cursor.peek_second(),
            Some('x' | 'X' | 'b' | 'B' | 'o' | 'O')
        )
    {
        let _ = cursor.bump();
        let _ = cursor.bump();
        cursor.eat_while(|c| c.is_ascii_alphanumeric() || c == '_');
        return;
    }

    cursor.eat_while(|c| c.is_ascii_digit() || c == '_');

    if cursor.peek() == Some('.') && cursor.peek_second().is_some_and(|c| c.is_ascii_digit()) {
        let _ = cursor.bump();
        cursor.eat_while(|c| c.is_ascii_digit() || c == '_');
    }

    if matches!(cursor.peek(), Some('e' | 'E')) {
        let _ = cursor.bump();
        if matches!(cursor.peek(), Some('+' | '-')) {
            let _ = cursor.bump();
        }
        cursor.eat_while(|c| c.is_ascii_digit() || c == '_');
    }
}

#[cfg(test)]
mod tests {
    use super::{ItemKind, scan};

    #[test]
    fn scan_is_100_percent_lossless() {
        let sample = "/// doc\n// line\n/* outer /* inner */ */\nfunc f() -> String {\n    let r = #\"raw \\#(x)\"#\n    return \"hi \\(a + \"nested\")\"\n}\n";
        let items = scan(sample);
        let reconstructed: String = items.iter().map(|i| i.text).collect();
        assert_eq!(reconstructed, sample);
    }

    #[test]
    fn distinguishes_doc_comments_from_ordinary_comments() {
        let items = scan("/// doc\n//// banner\n// note\n");
        let kinds: Vec<ItemKind> = items
            .iter()
            .filter(|i| i.kind != ItemKind::Newline)
            .map(|i| i.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![
                ItemKind::DocComment,
                ItemKind::LineComment,
                ItemKind::LineComment,
            ]
        );
    }

    #[test]
    fn lossless_scan_and_format_with_utf8_raw_strings_and_directives() {
        let sample = "#if os(macOS)\n/// café 🦀 doc\nfunc greet() -> String {\n    let a = ##\"raw \"# 🦀\"##\n    return a\n}\n#endif\n";
        let items = scan(sample);
        let reconstructed: String = items.iter().map(|i| i.text).collect();
        assert_eq!(reconstructed, sample);

        if let Ok(outcome) =
            crate::format_source("test.finch", sample, &crate::FormatConfig::default())
        {
            assert!(outcome.formatted.contains("##\"raw \"# 🦀\"##"));
            assert!(outcome.formatted.contains("/// café 🦀 doc"));
        } else {
            assert_eq!(reconstructed, "");
        }
    }
}
