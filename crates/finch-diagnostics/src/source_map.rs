//! Multi-file source registry with UTF-8 line/column lookup and snippet slicing.

use core::fmt;
use core::ops::Range;
use std::borrow::Cow;

use crate::span::{BytePos, FileId, Span};

/// One-based line and Unicode scalar column location within a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LineCol {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number measured in UTF-8 Unicode scalar values (`char`s).
    pub col: usize,
}

impl fmt::Display for LineCol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.col)
    }
}

/// An indexed UTF-8 source file stored inside a [`SourceMap`].
#[derive(Debug, Clone)]
pub struct SourceFile {
    id: FileId,
    name: Cow<'static, str>,
    source: Cow<'static, str>,
    line_starts: Vec<u32>,
}

impl SourceFile {
    fn new(id: FileId, name: Cow<'static, str>, source: Cow<'static, str>) -> Self {
        assert!(
            source.len() <= u32::MAX as usize,
            "source file `{name}` exceeds 4 GiB BytePos limit"
        );
        let mut line_starts = vec![0u32];
        for (idx, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push((idx + 1) as u32);
            }
        }
        Self {
            id,
            name,
            source,
            line_starts,
        }
    }

    /// File identifier in the owning [`SourceMap`].
    pub const fn id(&self) -> FileId {
        self.id
    }

    /// Display path or virtual name of this file.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Full UTF-8 source text.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Total length in UTF-8 bytes.
    pub fn byte_len(&self) -> u32 {
        self.source.len() as u32
    }

    /// Returns `true` if the file has zero bytes.
    pub fn is_empty(&self) -> bool {
        self.source.is_empty()
    }

    /// Total number of logical lines (at least `1`).
    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// Span covering the entire file.
    pub fn full_span(&self) -> Span {
        Span::from_offsets(self.id, 0, self.byte_len())
    }

    /// Returns the 0-based line index containing `pos`.
    pub fn line_index(&self, pos: BytePos) -> usize {
        let clamped = pos.to_usize().min(self.source.len()) as u32;
        match self.line_starts.binary_search(&clamped) {
            Ok(idx) => idx,
            Err(next) => next.saturating_sub(1),
        }
    }

    /// Converts a byte offset into a 1-based `(line, col)` location.
    ///
    /// Out-of-bounds offsets are clamped to EOF; mid-character offsets resolve
    /// cleanly to the enclosing character's column without panicking.
    pub fn line_col(&self, pos: BytePos) -> LineCol {
        let byte_offset = pos.to_usize().min(self.source.len());
        let line_idx = self.line_index(BytePos(byte_offset as u32));
        let line_start = self.line_starts.get(line_idx).copied().unwrap_or(0) as usize;
        let rel = byte_offset.saturating_sub(line_start);

        let line_slice = self.source.get(line_start..).unwrap_or("");
        let mut col = 1usize;
        for (char_idx, ch) in line_slice.char_indices() {
            if ch == '\n' || char_idx + ch.len_utf8() > rel {
                break;
            }
            col += 1;
        }

        LineCol {
            line: line_idx + 1,
            col,
        }
    }

    /// Returns the byte range of 0-based `line_index`, stripping trailing `\n` or `\r\n`.
    pub fn line_range(&self, line_index: usize) -> Option<Range<usize>> {
        let start = *self.line_starts.get(line_index)? as usize;
        let raw_end = self
            .line_starts
            .get(line_index + 1)
            .map(|&b| b as usize)
            .unwrap_or(self.source.len());
        let mut end = raw_end;
        let bytes = self.source.as_bytes();
        if end > start && bytes.get(end - 1) == Some(&b'\n') {
            end -= 1;
            if end > start && bytes.get(end - 1) == Some(&b'\r') {
                end -= 1;
            }
        }
        Some(start..end)
    }

    /// Returns the source text of 0-based `line_index` without trailing line endings.
    pub fn line_text(&self, line_index: usize) -> Option<&str> {
        let range = self.line_range(line_index)?;
        self.source.get(range)
    }

    /// Slices the exact UTF-8 snippet covered by `span`, returning `None` if
    /// the file ID mismatches, bounds exceed the file, or offsets do not fall
    /// on UTF-8 character boundaries.
    pub fn slice(&self, span: Span) -> Option<&str> {
        if span.file != self.id {
            return None;
        }
        self.source.get(span.range())
    }
}

/// Multi-file source registry mapping [`FileId`]s to [`SourceFile`] contents.
#[derive(Debug, Default, Clone)]
pub struct SourceMap {
    files: Vec<SourceFile>,
}

impl SourceMap {
    /// Creates an empty source map.
    pub fn new() -> Self {
        Self { files: Vec::new() }
    }

    /// Registers a new source file and returns its assigned [`FileId`].
    pub fn add_file(&mut self, name: impl Into<String>, source: impl Into<String>) -> FileId {
        self.push_cow_file(Cow::Owned(name.into()), Cow::Owned(source.into()))
    }

    /// Registers a static UTF-8 source file without copying its name or source bytes.
    pub fn add_static_file(&mut self, name: &'static str, source: &'static str) -> FileId {
        self.push_cow_file(Cow::Borrowed(name), Cow::Borrowed(source))
    }

    fn push_cow_file(&mut self, name: Cow<'static, str>, source: Cow<'static, str>) -> FileId {
        assert!(
            self.files.len() < u32::MAX as usize,
            "SourceMap exceeded maximum number of files"
        );
        let id = FileId::new(self.files.len() as u32);
        self.files.push(SourceFile::new(id, name, source));
        id
    }

    /// Looks up a registered source file by [`FileId`].
    pub fn get(&self, id: FileId) -> Option<&SourceFile> {
        if id.is_dummy() {
            return None;
        }
        self.files.get(id.raw() as usize)
    }

    /// Number of files currently registered.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Slice of all registered source files.
    pub fn files(&self) -> &[SourceFile] {
        &self.files
    }

    /// Resolves `(file, pos)` to a 1-based [`LineCol`].
    pub fn lookup_line_col(&self, file: FileId, pos: BytePos) -> Option<LineCol> {
        self.get(file).map(|f| f.line_col(pos))
    }

    /// Resolves the start of `span` to its [`SourceFile`] and 1-based [`LineCol`].
    pub fn lookup_span_start(&self, span: Span) -> Option<(&SourceFile, LineCol)> {
        let file = self.get(span.file)?;
        Some((file, file.line_col(span.start)))
    }

    /// Returns the UTF-8 source slice for `span`, if valid.
    pub fn snippet(&self, span: Span) -> Option<&str> {
        self.get(span.file)?.slice(span)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_and_crlf_line_col_lookup() {
        let mut sm = SourceMap::new();
        let f = sm.add_file("demo.finch", "let a = 1\r\nlet b = 2\nlet c = 3");
        let file = sm.get(f).unwrap();

        assert_eq!(file.line_count(), 3);
        assert_eq!(file.line_text(0), Some("let a = 1"));
        assert_eq!(file.line_text(1), Some("let b = 2"));
        assert_eq!(file.line_text(2), Some("let c = 3"));
        assert_eq!(file.line_text(3), None);

        assert_eq!(file.line_col(BytePos(0)), LineCol { line: 1, col: 1 });
        assert_eq!(file.line_col(BytePos(4)), LineCol { line: 1, col: 5 });
        // Start of line 2 right after \r\n (offset 11).
        assert_eq!(file.line_col(BytePos(11)), LineCol { line: 2, col: 1 });
        assert_eq!(file.line_col(BytePos(15)), LineCol { line: 2, col: 5 });
        // Start of line 3 right after \n (offset 21).
        assert_eq!(file.line_col(BytePos(21)), LineCol { line: 3, col: 1 });
        // EOF clamped cleanly.
        assert_eq!(file.line_col(BytePos(999)), LineCol { line: 3, col: 10 });
    }

    #[test]
    fn utf8_multibyte_column_and_slicing() {
        let mut sm = SourceMap::new();
        // "let café = 42" -> 'é' is 2 bytes (offsets 7..9).
        let src = "let café = 42\nprint(\"🦀\")\n";
        let f = sm.add_file("utf8.finch", src);

        let e_accent_offset = src.find('é').unwrap() as u32;
        // 'é' starts at col 8 (2 bytes); mid-char byte resolves to enclosing col 8.
        assert_eq!(
            sm.lookup_line_col(f, BytePos(e_accent_offset)),
            Some(LineCol { line: 1, col: 8 })
        );
        assert_eq!(
            sm.lookup_line_col(f, BytePos(e_accent_offset + 1)),
            Some(LineCol { line: 1, col: 8 })
        );

        let eq_offset = src.find('=').unwrap() as u32;
        // Characters before '=': 'l','e','t',' ','c','a','f','é',' ' -> 9 chars, so '=' is col 10.
        assert_eq!(
            sm.lookup_line_col(f, BytePos(eq_offset)),
            Some(LineCol { line: 1, col: 10 })
        );

        let crab_offset = src.find('🦀').unwrap() as u32;
        // Line 2: p r i n t ( " 🦀 -> col 8; all interior bytes of '🦀' stay at col 8.
        for delta in 0..('🦀'.len_utf8() as u32) {
            assert_eq!(
                sm.lookup_line_col(f, BytePos(crab_offset + delta)),
                Some(LineCol { line: 2, col: 8 })
            );
        }
        // Closing quote immediately after '🦀' is col 9.
        assert_eq!(
            sm.lookup_line_col(f, BytePos(crab_offset + '🦀'.len_utf8() as u32)),
            Some(LineCol { line: 2, col: 9 })
        );

        let crab_span = Span::from_offsets(f, crab_offset, crab_offset + '🦀'.len_utf8() as u32);
        assert_eq!(sm.snippet(crab_span), Some("🦀"));

        // Non-char-boundary slice returns None rather than panicking.
        let bad_span = Span::from_offsets(f, crab_offset + 1, crab_offset + 2);
        assert_eq!(sm.snippet(bad_span), None);
    }

    #[test]
    fn multi_file_registry_and_dummy_guard() {
        let mut sm = SourceMap::new();
        let f0 = sm.add_file("a.finch", "func a() {}");
        let f1 = sm.add_file("b.finch", "func b() {}");

        assert_eq!(sm.file_count(), 2);
        assert!(sm.get(FileId::DUMMY).is_none());
        assert_eq!(sm.snippet(Span::DUMMY), None);
        assert_eq!(sm.snippet(Span::from_offsets(f0, 5, 6)), Some("a"));
        assert_eq!(sm.snippet(Span::from_offsets(f1, 5, 6)), Some("b"));
        // Cross-file slice rejected.
        assert_eq!(
            sm.get(f0).unwrap().slice(Span::from_offsets(f1, 5, 6)),
            None
        );
    }

    #[test]
    fn out_of_bounds_inverted_and_empty_file_spans_never_panic() {
        let mut sm = SourceMap::new();
        let empty = sm.add_file("empty.finch", "");
        let nonempty = sm.add_file("short.finch", "let café = 1\n");

        // Empty file queries with huge offsets
        let empty_file = sm.get(empty).unwrap();
        assert_eq!(empty_file.line_count(), 1);
        assert_eq!(empty_file.line_text(0), Some(""));
        assert_eq!(empty_file.line_text(1), None);
        assert_eq!(
            empty_file.line_col(BytePos(u32::MAX)),
            LineCol { line: 1, col: 1 }
        );
        assert_eq!(sm.snippet(Span::from_offsets(empty, 0, 100)), None);
        assert_eq!(sm.snippet(Span::from_offsets(empty, 50, u32::MAX)), None);

        // Non-empty file queries with out-of-bounds and manually inverted spans
        let oob = Span::from_offsets(nonempty, 1_000, 2_000);
        assert_eq!(sm.snippet(oob), None);
        assert_eq!(
            sm.lookup_line_col(nonempty, BytePos(u32::MAX)),
            Some(LineCol { line: 2, col: 1 })
        );

        let inverted = Span {
            file: nonempty,
            start: BytePos(10),
            end: BytePos(2),
        };
        assert_eq!(inverted.len(), 0);
        assert_eq!(sm.snippet(inverted), None);

        // Unknown file id never panics
        let unknown = FileId::new(999);
        assert!(sm.get(unknown).is_none());
        assert_eq!(sm.lookup_line_col(unknown, BytePos(0)), None);
        assert_eq!(sm.snippet(Span::from_offsets(unknown, 0, 5)), None);
    }

    #[test]
    fn add_static_file_borrows_without_copying() {
        static NAME: &str = "stdlib/core/math.finch";
        static SRC: &str = "pub func abs(_ x: Int) -> Int { x }\n";
        let mut sm = SourceMap::new();
        let id = sm.add_static_file(NAME, SRC);
        let file = sm.get(id).unwrap();
        assert!(std::ptr::eq(file.name(), NAME));
        assert!(std::ptr::eq(file.source(), SRC));
        assert_eq!(file.line_count(), 2);
        assert_eq!(
            file.line_text(0),
            Some("pub func abs(_ x: Int) -> Int { x }")
        );
    }
}
