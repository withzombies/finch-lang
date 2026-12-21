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

use finch_syntax::lexer::token::Keyword;

/// Punctuation and operator kinds in longest-match order matching `finch-syntax`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PunctKind {
    // 3-character
    DotDotLt,  // ..<
    DotDotDot, // ...
    // 2-character
    QuestionDot,      // ?.
    QuestionQuestion, // ??
    AmpPlus,          // &+
    AmpMinus,         // &-
    AmpStar,          // &*
    Arrow,            // ->
    FatArrow,         // =>
    PlusEq,           // +=
    MinusEq,          // -=
    StarEq,           // *=
    SlashEq,          // /=
    PercentEq,        // %=
    EqEq,             // ==
    BangEq,           // !=
    LtEq,             // <=
    GtEq,             // >=
    AmpAmp,           // &&
    PipePipe,         // ||
    LtLt,             // <<
    GtGt,             // >>
    // 1-character
    Question, // ?
    Bang,     // !
    Plus,     // +
    Minus,    // -
    Star,     // *
    Slash,    // /
    Percent,  // %
    Lt,       // <
    Gt,       // >
    Amp,      // &
    Pipe,     // |
    Caret,    // ^
    Tilde,    // ~
    Eq,       // =
    Colon,    // :
    Comma,    // ,
    Dot,      // .
    Semi,     // ;
    At,       // @
    Hash,     // #
    LParen,   // (
    RParen,   // )
    LBracket, // [
    RBracket, // ]
    LBrace,   // {
    RBrace,   // }
}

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
    let mut cursor = ScanCursor::new(source);
    let mut items = Vec::new();

    while let Some(ch) = cursor.peek() {
        let start = cursor.pos;

        // Newlines
        if ch == '\n' {
            cursor.bump();
            items.push(Item {
                kind: ItemKind::Newline,
                text: cursor.slice_from(start),
            });
            continue;
        }
        if ch == '\r' {
            cursor.bump();
            cursor.eat('\n');
            items.push(Item {
                kind: ItemKind::Newline,
                text: cursor.slice_from(start),
            });
            continue;
        }

        // Horizontal whitespace
        if matches!(ch, ' ' | '\t' | '\u{000B}' | '\u{000C}') {
            cursor.eat_while(|c| matches!(c, ' ' | '\t' | '\u{000B}' | '\u{000C}'));
            items.push(Item {
                kind: ItemKind::Spaces,
                text: cursor.slice_from(start),
            });
            continue;
        }

        // Line comments (`//`, `///`, `////`)
        if ch == '/' && cursor.peek_second() == Some('/') {
            let is_doc = cursor.starts_with("///") && cursor.peek_nth_char(3) != Some('/');
            cursor.eat_while(|c| c != '\n' && c != '\r');
            items.push(Item {
                kind: if is_doc {
                    ItemKind::DocComment
                } else {
                    ItemKind::LineComment
                },
                text: cursor.slice_from(start),
            });
            continue;
        }

        // Nestable block comments (`/* ... */`)
        if ch == '/' && cursor.peek_second() == Some('*') {
            skip_block_comment(&mut cursor);
            items.push(Item {
                kind: ItemKind::BlockComment,
                text: cursor.slice_from(start),
            });
            continue;
        }

        // Raw strings (`#"..."#`, `#"""..."""#`, etc.)
        if ch == '#' {
            let hash_count = count_raw_string_hashes(&cursor);
            if hash_count > 0 {
                skip_string_literal(&mut cursor, hash_count);
                items.push(Item {
                    kind: ItemKind::StringLit,
                    text: cursor.slice_from(start),
                });
                continue;
            }
        }

        // Standard, multiline or formatted strings
        if ch == '"' || cursor.starts_with("f\"") {
            skip_string_literal(&mut cursor, 0);
            items.push(Item {
                kind: ItemKind::StringLit,
                text: cursor.slice_from(start),
            });
            continue;
        }

        // Numeric literals
        if ch.is_ascii_digit() {
            skip_number(&mut cursor);
            items.push(Item {
                kind: ItemKind::Number,
                text: cursor.slice_from(start),
            });
            continue;
        }

        // Identifiers & keywords
        if is_ident_start(ch) {
            cursor.bump();
            cursor.eat_while(is_ident_continue);
            let text = cursor.slice_from(start);
            let kind = match Keyword::parse(text) {
                Some(kw) => ItemKind::Kw(kw),
                None => ItemKind::Ident,
            };
            items.push(Item { kind, text });
            continue;
        }

        // Operators and punctuation
        if let Some(punct) = scan_punct(&mut cursor) {
            items.push(Item {
                kind: ItemKind::Punct(punct),
                text: cursor.slice_from(start),
            });
            continue;
        }

        // Fallback for unrecognized characters
        cursor.bump();
        items.push(Item {
            kind: ItemKind::Other,
            text: cursor.slice_from(start),
        });
    }

    items
}

#[derive(Clone)]
struct ScanCursor<'src> {
    src: &'src str,
    pos: usize,
}

impl<'src> ScanCursor<'src> {
    const fn new(src: &'src str) -> Self {
        Self { src, pos: 0 }
    }

    fn rest(&self) -> &'src str {
        self.src.get(self.pos..).unwrap_or("")
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn peek_second(&self) -> Option<char> {
        let mut chars = self.rest().chars();
        let _ = chars.next()?;
        chars.next()
    }

    fn peek_nth_char(&self, n: usize) -> Option<char> {
        self.rest().chars().nth(n)
    }

    fn peek_byte_at(&self, offset: usize) -> Option<u8> {
        self.src
            .as_bytes()
            .get(self.pos.checked_add(offset)?)
            .copied()
    }

    fn starts_with(&self, pat: &str) -> bool {
        self.rest().starts_with(pat)
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos = self.pos.saturating_add(ch.len_utf8());
        Some(ch)
    }

    fn eat(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            let _ = self.bump();
            true
        } else {
            false
        }
    }

    fn eat_str(&mut self, pat: &str) -> bool {
        if self.starts_with(pat) {
            self.pos = self.pos.saturating_add(pat.len());
            true
        } else {
            false
        }
    }

    fn eat_while(&mut self, mut pred: impl FnMut(char) -> bool) {
        while let Some(ch) = self.peek() {
            if pred(ch) {
                let _ = self.bump();
            } else {
                break;
            }
        }
    }

    fn slice_from(&self, start: usize) -> &'src str {
        self.src.get(start..self.pos).unwrap_or("")
    }
}

fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic()
}

fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn count_raw_string_hashes(cursor: &ScanCursor<'_>) -> usize {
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

#[cfg_attr(kani, kani::ensures(|result: &bool| *result == contracts::closing_suffix(cursor, quote_bytes, hash_count)))]
fn has_closing_hashes(cursor: &ScanCursor<'_>, quote_bytes: usize, hash_count: usize) -> bool {
    for i in 0..hash_count {
        if cursor.peek_byte_at(quote_bytes.saturating_add(i)) != Some(b'#') {
            return false;
        }
    }
    true
}

fn has_escape_hashes(cursor: &ScanCursor<'_>, hash_count: usize) -> bool {
    for i in 0..hash_count {
        if cursor.peek_byte_at(1usize.saturating_add(i)) != Some(b'#') {
            return false;
        }
    }
    true
}

fn skip_block_comment(cursor: &mut ScanCursor<'_>) {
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

fn skip_string_literal(cursor: &mut ScanCursor<'_>, hash_count: usize) {
    if cursor.starts_with("f\"") {
        // Delegate nested Finch expressions and specs to the real lexer.
        // The original byte slice, including debug labels, stays intact.
        let mut input =
            finch_syntax::lexer::cursor::Cursor::new(finch_syntax::FileId::new(0), cursor.rest());
        finch_syntax::lexer::strings::lex_string(
            &mut input,
            0,
            false,
            false,
            &mut Vec::new(),
            &mut finch_syntax::DiagnosticBag::new(),
        );
        cursor.pos += input.pos();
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

fn skip_singleline_string_body(cursor: &mut ScanCursor<'_>, hash_count: usize) {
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

fn skip_multiline_string_body(cursor: &mut ScanCursor<'_>, hash_count: usize) {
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

fn skip_escape_tail(cursor: &mut ScanCursor<'_>) {
    if let Some(esc) = cursor.bump()
        && esc == 'u'
        && cursor.eat('{')
    {
        cursor.eat_while(|c| c != '}' && c != '\n' && c != '\r');
        let _ = cursor.eat('}');
    }
}

fn skip_interpolation_body(cursor: &mut ScanCursor<'_>) {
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
        if ch == '#' {
            let hash_count = count_raw_string_hashes(cursor);
            if hash_count > 0 {
                skip_string_literal(cursor, hash_count);
                continue;
            }
        }
        if ch == '"' || cursor.starts_with("f\"") {
            skip_string_literal(cursor, 0);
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

fn skip_number(cursor: &mut ScanCursor<'_>) {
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

fn scan_punct(cursor: &mut ScanCursor<'_>) -> Option<PunctKind> {
    if cursor.eat_str("..<") {
        return Some(PunctKind::DotDotLt);
    }
    if cursor.eat_str("...") {
        return Some(PunctKind::DotDotDot);
    }

    let two_char = [
        ("?.", PunctKind::QuestionDot),
        ("??", PunctKind::QuestionQuestion),
        ("&+", PunctKind::AmpPlus),
        ("&-", PunctKind::AmpMinus),
        ("&*", PunctKind::AmpStar),
        ("->", PunctKind::Arrow),
        ("=>", PunctKind::FatArrow),
        ("+=", PunctKind::PlusEq),
        ("-=", PunctKind::MinusEq),
        ("*=", PunctKind::StarEq),
        ("/=", PunctKind::SlashEq),
        ("%=", PunctKind::PercentEq),
        ("==", PunctKind::EqEq),
        ("!=", PunctKind::BangEq),
        ("<=", PunctKind::LtEq),
        (">=", PunctKind::GtEq),
        ("&&", PunctKind::AmpAmp),
        ("||", PunctKind::PipePipe),
        ("<<", PunctKind::LtLt),
        (">>", PunctKind::GtGt),
    ];
    for (pat, kind) in two_char {
        if cursor.eat_str(pat) {
            return Some(kind);
        }
    }

    let kind = match cursor.peek()? {
        '?' => PunctKind::Question,
        '!' => PunctKind::Bang,
        '+' => PunctKind::Plus,
        '-' => PunctKind::Minus,
        '*' => PunctKind::Star,
        '/' => PunctKind::Slash,
        '%' => PunctKind::Percent,
        '<' => PunctKind::Lt,
        '>' => PunctKind::Gt,
        '&' => PunctKind::Amp,
        '|' => PunctKind::Pipe,
        '^' => PunctKind::Caret,
        '~' => PunctKind::Tilde,
        '=' => PunctKind::Eq,
        ':' => PunctKind::Colon,
        ',' => PunctKind::Comma,
        '.' => PunctKind::Dot,
        ';' => PunctKind::Semi,
        '@' => PunctKind::At,
        '#' => PunctKind::Hash,
        '(' => PunctKind::LParen,
        ')' => PunctKind::RParen,
        '[' => PunctKind::LBracket,
        ']' => PunctKind::RBracket,
        '{' => PunctKind::LBrace,
        '}' => PunctKind::RBrace,
        _ => return None,
    };
    let _ = cursor.bump();
    Some(kind)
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
