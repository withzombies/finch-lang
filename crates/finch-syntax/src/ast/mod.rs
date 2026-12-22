//! Spanned Abstract Syntax Tree (AST) for Finch.

pub mod decl;
pub mod expr;
pub mod pat;
pub mod stmt;
pub mod ty;
pub mod visit;

use finch_diagnostics::{FileId, Span};

pub use self::decl::*;
pub use self::expr::*;
pub use self::pat::*;
pub use self::stmt::*;
pub use self::ty::*;

/// Unique dense node identifier assigned to AST nodes within a parsed file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u32);

impl NodeId {
    /// Sentinel identifier for synthetic or placeholder AST nodes.
    pub const DUMMY: Self = Self(u32::MAX);

    /// Creates a `NodeId` from a raw `u32`.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw `u32` value.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Monotonic allocator for [`NodeId`] values during parsing.
#[derive(Debug, Default, Clone)]
pub struct NodeIdGen {
    next: u32,
}

impl NodeIdGen {
    /// Creates a new generator starting at `NodeId(0)`.
    pub const fn new() -> Self {
        Self { next: 0 }
    }

    /// Allocates and returns the next unique [`NodeId`].
    pub fn next_id(&mut self) -> NodeId {
        let id = NodeId(self.next);
        self.next = self.next.saturating_add(1);
        id
    }
}

/// A spanned identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Ident {
    pub name: String,
    pub span: Span,
}

impl Ident {
    /// Creates a new spanned identifier.
    pub fn new(name: impl Into<String>, span: Span) -> Self {
        Self {
            name: name.into(),
            span,
        }
    }
}

/// Declaration visibility (`pub` or module-private by default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Visibility {
    Private,
    Pub(Span),
}

impl Visibility {
    /// Returns `true` if this declaration is marked `pub`.
    pub const fn is_pub(self) -> bool {
        matches!(self, Self::Pub(_))
    }
}

/// A dot-separated path such as `Point`, `geometry.Interval`, or `Json.Serialize`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Path {
    pub segments: Vec<Ident>,
    pub span: Span,
}

impl Path {
    /// Creates a single-segment path from an identifier.
    pub fn from_ident(ident: Ident) -> Self {
        let span = ident.span;
        Self {
            segments: vec![ident],
            span,
        }
    }

    /// The path as it is written, `a.b.C`.
    pub fn dotted(&self) -> String {
        dotted(&self.segments)
    }

    /// Returns the simple name if this path has exactly one segment.
    pub fn as_single(&self) -> Option<&str> {
        if self.segments.len() == 1 {
            Some(self.segments[0].name.as_str())
        } else {
            None
        }
    }
}

/// Join names with dots, as in `a.b.C`.
pub fn dotted(names: &[Ident]) -> String {
    names
        .iter()
        .map(|name| name.name.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

/// Root AST node for a single parsed `.finch` source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    pub file: FileId,
    pub decls: Vec<Decl>,
    pub span: Span,
    /// High-water mark for recursive visitors, including nodes built by
    /// iterative parsing of operator and receiver chains.
    pub tree_height: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_id_gen_saturates_without_panicking() {
        let mut id_gen = NodeIdGen { next: u32::MAX - 1 };
        assert_eq!(id_gen.next_id(), NodeId(u32::MAX - 1));
        assert_eq!(id_gen.next_id(), NodeId::DUMMY);
        assert_eq!(id_gen.next_id(), NodeId::DUMMY);
    }
}
