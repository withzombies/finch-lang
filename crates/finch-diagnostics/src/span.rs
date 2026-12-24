//! Byte-offset source locations (`FileId`, `BytePos`, `Span`).

use core::fmt;
use core::ops::Range;

/// Opaque identifier of a source file registered in a [`crate::SourceMap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(pub u32);

impl FileId {
    /// Sentinel file ID for synthetic or non-file diagnostics.
    pub const DUMMY: Self = Self(u32::MAX);

    /// Creates a `FileId` from a raw `u32`.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw `u32` index.
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// Returns `true` if this is [`FileId::DUMMY`].
    pub const fn is_dummy(self) -> bool {
        self.0 == Self::DUMMY.0
    }
}

/// Zero-based UTF-8 byte offset within a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct BytePos(pub u32);

impl BytePos {
    /// Byte offset `0` (start of file).
    pub const ZERO: Self = Self(0);

    /// Creates a `BytePos` from a raw `u32` byte offset.
    pub const fn new(offset: u32) -> Self {
        Self(offset)
    }

    /// Converts the byte offset to `usize`.
    pub const fn to_usize(self) -> usize {
        self.0 as usize
    }

    /// Returns the raw `u32` byte offset.
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// Checked addition of a byte delta.
    pub const fn checked_add(self, delta: u32) -> Option<Self> {
        match self.0.checked_add(delta) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Checked subtraction of a byte delta.
    pub const fn checked_sub(self, delta: u32) -> Option<Self> {
        match self.0.checked_sub(delta) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Saturating addition of a byte delta.
    pub const fn saturating_add(self, delta: u32) -> Self {
        Self(self.0.saturating_add(delta))
    }

    /// Saturating subtraction of a byte delta.
    pub const fn saturating_sub(self, delta: u32) -> Self {
        Self(self.0.saturating_sub(delta))
    }
}

impl From<u32> for BytePos {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

/// Half-open UTF-8 byte range `[start, end)` within a specific source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Span {
    /// Owning source file.
    pub file: FileId,
    /// Inclusive start byte offset.
    pub start: BytePos,
    /// Exclusive end byte offset (`>= start`).
    pub end: BytePos,
}

impl Span {
    /// Sentinel span for synthetic nodes or non-located diagnostics.
    pub const DUMMY: Self = Self {
        file: FileId::DUMMY,
        start: BytePos::ZERO,
        end: BytePos::ZERO,
    };

    /// Creates a new span `[start, end)` in `file`.
    ///
    /// Panics if `start > end`.
    #[cfg_attr(kani, kani::requires(start.0 <= end.0))]
    #[cfg_attr(kani, kani::ensures(|s| s.file.0 == file.0 && s.start.0 == start.0 && s.end.0 == end.0))]
    pub const fn new(file: FileId, start: BytePos, end: BytePos) -> Self {
        assert!(start.0 <= end.0, "Span start must not exceed end");
        Self { file, start, end }
    }

    /// Creates a span from raw `u32` offsets.
    ///
    /// Panics if `start > end`.
    pub const fn from_offsets(file: FileId, start: u32, end: u32) -> Self {
        Self::new(file, BytePos(start), BytePos(end))
    }

    /// Creates a zero-width point span at `pos`.
    pub const fn point(file: FileId, pos: BytePos) -> Self {
        Self {
            file,
            start: pos,
            end: pos,
        }
    }

    /// Returns `true` if this span uses [`FileId::DUMMY`].
    pub const fn is_dummy(self) -> bool {
        self.file.is_dummy()
    }

    /// Returns `true` if `start == end`.
    pub const fn is_empty(self) -> bool {
        self.start.0 == self.end.0
    }

    /// Byte length of this span (`end - start`).
    pub const fn len(self) -> u32 {
        self.end.0.saturating_sub(self.start.0)
    }

    /// Returns the half-open `usize` byte range for slicing `&str`.
    pub const fn range(self) -> Range<usize> {
        self.start.to_usize()..self.end.to_usize()
    }

    /// Merges two spans into their minimal enclosing span.
    ///
    /// - If both belong to the same non-dummy file, returns `Some` covering
    ///   `min(start)..max(end)`.
    /// - If one is dummy and the other is real, returns `Some(real)`.
    /// - If both are dummy, returns `Some(Span::DUMMY)`.
    /// - If they belong to two different real files, returns `None`.
    pub const fn merge(self, other: Self) -> Option<Self> {
        if self.is_dummy() && other.is_dummy() {
            return Some(Self::DUMMY);
        }
        if self.is_dummy() {
            return Some(other);
        }
        if other.is_dummy() {
            return Some(self);
        }
        if self.file.0 != other.file.0 {
            return None;
        }
        let start = if self.start.0 <= other.start.0 {
            self.start
        } else {
            other.start
        };
        let end = if self.end.0 >= other.end.0 {
            self.end
        } else {
            other.end
        };
        Some(Self {
            file: self.file,
            start,
            end,
        })
    }

    /// Merges `self` with `other`, falling back to `self` if they come from
    /// different files.
    pub const fn merge_or_self(self, other: Self) -> Self {
        match self.merge(other) {
            Some(merged) => merged,
            None => self,
        }
    }

    /// Returns `true` if byte position `pos` lies within this span.
    ///
    /// For non-empty spans this checks `start <= pos < end`.
    /// For zero-width point spans this checks `pos == start`.
    pub const fn contains(self, pos: BytePos) -> bool {
        if self.is_empty() {
            pos.0 == self.start.0
        } else {
            self.start.0 <= pos.0 && pos.0 < self.end.0
        }
    }

    /// Returns `true` if `other` is in the same file and completely inside `self`.
    pub const fn contains_span(self, other: Self) -> bool {
        self.file.0 == other.file.0 && self.start.0 <= other.start.0 && other.end.0 <= self.end.0
    }

    /// Returns `true` if `self` and `other` share a file and overlap.
    pub const fn overlaps(self, other: Self) -> bool {
        if self.file.0 != other.file.0 {
            return false;
        }
        if self.is_empty() {
            return other.contains(self.start);
        }
        if other.is_empty() {
            return self.contains(other.start);
        }
        self.start.0 < other.end.0 && other.start.0 < self.end.0
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_dummy() {
            f.write_str("<dummy>")
        } else {
            write!(f, "file#{}:{}..{}", self.file.0, self.start.0, self.end.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_basics_and_contains() {
        let f0 = FileId::new(0);
        let span = Span::from_offsets(f0, 4, 10);
        assert!(!span.is_dummy());
        assert!(!span.is_empty());
        assert_eq!(span.len(), 6);
        assert_eq!(span.range(), 4..10);

        assert!(!span.contains(BytePos(3)));
        assert!(span.contains(BytePos(4)));
        assert!(span.contains(BytePos(9)));
        assert!(!span.contains(BytePos(10)));

        let pt = Span::point(f0, BytePos(4));
        assert!(pt.is_empty());
        assert!(pt.contains(BytePos(4)));
        assert!(!pt.contains(BytePos(5)));
    }

    #[test]
    fn span_merge_and_overlap() {
        let f0 = FileId::new(0);
        let f1 = FileId::new(1);

        let a = Span::from_offsets(f0, 2, 6);
        let b = Span::from_offsets(f0, 8, 15);
        assert_eq!(a.merge(b), Some(Span::from_offsets(f0, 2, 15)));
        assert_eq!(b.merge(a), Some(Span::from_offsets(f0, 2, 15)));
        assert!(!a.overlaps(b));

        let c = Span::from_offsets(f0, 5, 10);
        assert!(a.overlaps(c));
        assert!(c.overlaps(b));

        let other_file = Span::from_offsets(f1, 2, 6);
        assert_eq!(a.merge(other_file), None);
        assert_eq!(a.merge_or_self(other_file), a);
        assert!(!a.overlaps(other_file));

        assert_eq!(Span::DUMMY.merge(a), Some(a));
        assert_eq!(a.merge(Span::DUMMY), Some(a));
    }

    #[test]
    fn span_contains_span() {
        let f0 = FileId::new(0);
        let outer = Span::from_offsets(f0, 2, 20);
        let inner = Span::from_offsets(f0, 5, 12);
        let crossing = Span::from_offsets(f0, 15, 25);

        assert!(outer.contains_span(inner));
        assert!(outer.contains_span(outer));
        assert!(!outer.contains_span(crossing));
        assert!(!inner.contains_span(outer));
    }

    #[test]
    #[should_panic(expected = "start must not exceed end")]
    fn span_rejects_inverted_offsets() {
        let _ = Span::from_offsets(FileId::new(0), 10, 5);
    }
}
