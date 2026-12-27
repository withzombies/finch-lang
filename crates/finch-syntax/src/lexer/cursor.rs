//! Low-level UTF-8 byte cursor for the Finch lexer.

use finch_diagnostics::{BytePos, FileId, Span};

/// What went wrong in the input read so far. The reader of an old `\(`
/// field asks this of its own stretch of input.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Faults {
    /// A string or an old field has no end.
    pub unterminated: bool,
    /// The nesting limit was reached and the rest of the input skipped.
    pub too_deep: bool,
    /// A brace field is malformed, or a string uses an old field.
    pub field: bool,
}

impl Faults {
    /// Add the faults of a stretch that was read apart.
    pub(super) fn add(&mut self, inner: Self) {
        self.unterminated |= inner.unterminated;
        self.too_deep |= inner.too_deep;
        self.field |= inner.field;
    }
}

/// UTF-8 character cursor over a single source file's text.
#[derive(Debug, Clone)]
pub struct Cursor<'a> {
    file_id: FileId,
    src: &'a str,
    pos: usize,
    pub(super) nesting: usize,
    /// Inside `\(...)`, which the outermost use may have to read again.
    pub(super) in_old_field: bool,
    pub(super) faults: Faults,
}

impl<'a> Cursor<'a> {
    /// Creates a new cursor positioned at byte offset 0.
    pub fn new(file_id: FileId, src: &'a str) -> Self {
        Self {
            file_id,
            src,
            pos: 0,
            nesting: 0,
            in_old_field: false,
            faults: Faults::default(),
        }
    }

    /// Returns the full source string.
    pub fn source(&self) -> &'a str {
        self.src
    }

    /// Returns the current byte offset.
    pub fn pos(&self) -> usize {
        self.pos
    }

    /// Returns the remaining unread source slice.
    pub fn rest(&self) -> &'a str {
        self.src.get(self.pos..).unwrap_or("")
    }

    /// Returns to an earlier offset at a character boundary.
    pub(super) fn go_back(&mut self, pos: usize) {
        debug_assert!(pos <= self.pos && self.src.is_char_boundary(pos));
        self.pos = pos;
    }

    /// Returns `true` if the cursor has reached the end of input.
    pub fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    /// Peeks the next UTF-8 character without advancing.
    pub fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    /// Peeks the second UTF-8 character ahead without advancing.
    pub fn peek_second(&self) -> Option<char> {
        let mut chars = self.rest().chars();
        chars.next()?;
        chars.next()
    }

    /// Peeks the `n`-th character ahead (`0` = current char).
    pub fn peek_nth(&self, n: usize) -> Option<char> {
        self.rest().chars().nth(n)
    }

    /// Peeks the byte at `pos + offset` without advancing.
    #[cfg_attr(kani, kani::ensures(|value: &Option<u8>| super::contracts::byte_matches(self, offset, *value)))]
    pub fn peek_byte_at(&self, offset: usize) -> Option<u8> {
        self.pos
            .checked_add(offset)
            .and_then(|idx| self.src.as_bytes().get(idx))
            .copied()
    }

    /// Returns `true` if the unread input starts with `prefix`.
    pub fn starts_with(&self, prefix: &str) -> bool {
        self.rest().starts_with(prefix)
    }

    /// Advances by one UTF-8 character and returns it.
    pub fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    /// Consumes `expected` if it is the next character.
    pub fn eat(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.pos += expected.len_utf8();
            true
        } else {
            false
        }
    }

    /// Consumes `prefix` if the unread input starts with it.
    pub fn eat_str(&mut self, prefix: &str) -> bool {
        if self.starts_with(prefix) {
            self.pos += prefix.len();
            true
        } else {
            false
        }
    }

    /// Consumes characters while `predicate` returns `true`.
    pub fn eat_while(&mut self, mut predicate: impl FnMut(char) -> bool) {
        while let Some(ch) = self.peek() {
            if predicate(ch) {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    /// Returns the slice from `start` up to the current cursor position.
    pub fn slice_from(&self, start: usize) -> &'a str {
        self.src.get(start..self.pos).unwrap_or("")
    }

    /// Builds a [`Span`] from `start` to `end` in this file.
    pub fn span(&self, start: usize, end: usize) -> Span {
        let s = start.min(end);
        let e = start.max(end);
        Span::new(self.file_id, BytePos(s as u32), BytePos(e as u32))
    }

    /// Builds a [`Span`] from `start` to the current position.
    pub fn span_from(&self, start: usize) -> Span {
        self.span(start, self.pos)
    }
}

#[cfg(test)]
mod tests {
    use finch_diagnostics::{DiagnosticBag, FileId};

    use super::Cursor;
    use crate::lexer::lex;

    #[test]
    fn cursor_handles_multibyte_utf8_bytes_peeks_and_spans() {
        let src = "let café = #\"raw 🦀\"# // note\n";
        let mut cur = Cursor::new(FileId::new(0), src);
        assert!(!cur.is_eof());
        assert_eq!(cur.peek(), Some('l'));
        assert_eq!(cur.peek_second(), Some('e'));
        assert_eq!(cur.peek_nth(2), Some('t'));
        assert_eq!(cur.peek_byte_at(0), Some(b'l'));
        assert_eq!(cur.peek_byte_at(usize::MAX), None);

        assert!(cur.eat_str("let "));
        let ident_start = cur.pos();
        cur.eat_while(|c| !c.is_whitespace());
        assert_eq!(cur.slice_from(ident_start), "café");
        let sp = cur.span_from(ident_start);
        assert_eq!(sp.len() as usize, "café".len());
        // Reversed span arguments are normalized cleanly.
        assert_eq!(cur.span(cur.pos(), ident_start), sp);

        while cur.bump().is_some() {}
        assert!(cur.is_eof());
        assert_eq!(cur.peek(), None);
        assert_eq!(cur.peek_byte_at(0), None);
        assert_eq!(cur.rest(), "");
    }

    #[test]
    fn lexer_handles_raw_strings_nested_comments_and_numbers_under_miri() {
        let src = r##"
/* outer /* nested */ comment */
let hex = 0xFF_01
let raw = #"café 🦀 \(hex)"#
let interp = f"v={hex &+ 1}"
"##;
        let mut bag = DiagnosticBag::new();
        let tokens = lex(FileId::new(0), src, &mut bag);
        assert!(!bag.has_errors());
        assert!(tokens.len() > 8);
    }
}
