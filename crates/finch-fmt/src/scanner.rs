//! Lossless source scanner for Finch formatting.
//!
//! Unlike [`finch_syntax::lexer::lex`], which discards ordinary comments,
//! whitespace, and raw literal spellings, this scanner preserves every byte of
//! the input as a stream of lossless [`Item`] spans so the formatter can
//! normalize whitespace and indentation while keeping comments, `#if`
//! directives, strings (including multiline, raw strings and f-strings),
//! and numeric literals completely intact.

use finch_syntax::lexer::cursor::Cursor;
use finch_syntax::lexer::numbers::lex_number;
use finch_syntax::lexer::strings::lex_string;
use finch_syntax::lexer::token::Keyword;
pub use finch_syntax::lexer::token::PunctKind;
use finch_syntax::lexer::{
    count_raw_string_hashes, is_ident_continue, is_ident_start, skip_block_comment,
};
use finch_syntax::{DiagnosticBag, FileId};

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
        lex_number(cursor, &mut DiagnosticBag::new());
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

/// Skip a string of any form, if one starts here. The lexer reads it, so
/// that the two cannot disagree on where it ends.
fn skip_any_string(cursor: &mut Cursor<'_>, ch: char) -> bool {
    let hash_count = count_raw_string_hashes(cursor);
    let found = hash_count > 0 || ch == '"' || cursor.starts_with("f\"");
    if found {
        let (mut tokens, mut bag) = (Vec::new(), DiagnosticBag::new());
        lex_string(cursor, hash_count, false, false, &mut tokens, &mut bag);
    }
    found
}

#[cfg(test)]
mod tests {
    use finch_syntax::FileId;
    use finch_syntax::lexer::count_raw_string_hashes;
    use finch_syntax::lexer::cursor::Cursor;
    use finch_syntax::lexer::strings::lex_string;

    use super::{ItemKind, scan};

    #[test]
    fn scan_is_100_percent_lossless() {
        let sample = "/// doc\n// line\n/* outer /* inner */ */\nfunc f() -> String {\n    let r = #\"raw \\(x)\"#\n    return f\"hi {a + \"nested\"}\"\n}\n";
        let items = scan(sample);
        let reconstructed: String = items.iter().map(|i| i.text).collect();
        assert_eq!(reconstructed, sample);
    }

    /// The formatter scans only text that lexed cleanly, but the two must
    /// still agree on where a malformed string ends.
    #[test]
    fn a_malformed_string_ends_where_the_lexer_ends_it() {
        let cases = [
            // Unterminated: up to the newline, or to the end for `"""`.
            ("\"abc\nx", "\"abc"),
            ("#\"abc\nx", "#\"abc"),
            ("##\"a\"#\nx", "##\"a\"#"),
            ("\"\"\"\nabc\nx", "\"\"\"\nabc\nx"),
            ("#\"\"\"\nabc\n\"\"\"\nx", "#\"\"\"\nabc\n\"\"\"\nx"),
            // The former `\(`: the expression is read to its parenthesis.
            ("\"a \\(\"b\") c\" d", "\"a \\(\"b\") c\""),
            ("\"a \\(b\" c", "\"a \\(b\""),
            // A bad `\u{` ends after its hexadecimal digits.
            ("\"\\u{12\"34\"", "\"\\u{12\""),
            ("\"\\u{zz}\" x", "\"\\u{zz}\""),
        ];
        for (source, expected) in cases {
            let mut cursor = Cursor::new(FileId::new(0), source);
            let hashes = count_raw_string_hashes(&cursor);
            let (mut tokens, mut bag) = (Vec::new(), finch_syntax::DiagnosticBag::new());
            lex_string(&mut cursor, hashes, false, false, &mut tokens, &mut bag);
            assert_eq!(cursor.slice_from(0), expected, "lexer on {source:?}");
            assert!(bag.has_errors(), "{source:?} is malformed");
            let items = scan(source);
            assert_eq!(items.first().map(|item| item.text), Some(expected));
            assert_eq!(
                items.first().map(|item| item.kind),
                Some(ItemKind::StringLit)
            );
        }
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
