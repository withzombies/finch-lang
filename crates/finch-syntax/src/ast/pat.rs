//! Pattern AST nodes for `match`, `let`/`var` destructuring, and `for` loops.

use finch_diagnostics::Span;

use crate::lexer::token::IntBase;

use super::{Ident, NodeId, Path};

/// A spanned pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    pub id: NodeId,
    pub kind: PatternKind,
    pub span: Span,
}

/// Literal values permitted inside patterns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatLiteral {
    Int {
        raw: String,
        value: u128,
        base: IntBase,
        negated: bool,
    },
    Float {
        raw: String,
        negated: bool,
    },
    Bool(bool),
    String(String),
    Nil,
}

/// Kinds of patterns in Finch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternKind {
    /// Wildcard pattern `_`.
    Wildcard,
    /// Variable binding `x` or `let x`.
    Binding { name: Ident, is_let: bool },
    /// Literal pattern (`42`, `-1`, `true`, `"ok"`, `nil`).
    Literal(PatLiteral),
    /// Tuple destructuring pattern `(a, b)` or `(name, _)`.
    Tuple(Vec<Pattern>),
    /// Enum case pattern such as `.ok(.some(user))`, `case let .found(value)`,
    /// `.absent`, or `Lookup.stale(_, _)`.
    EnumCase {
        /// Optional qualifying enum path (e.g. `Some(Lookup)` in `Lookup.found(x)`).
        path: Option<Path>,
        case_name: Ident,
        args: Vec<Pattern>,
        /// True when introduced with `let` before the pattern (`case let .ok(v)`).
        has_leading_let: bool,
    },
    /// Alternative patterns joined with `|`: `.a | .b`.
    Or(Vec<Pattern>),
    /// Placeholder produced on parse error recovery.
    Error,
}
