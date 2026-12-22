//! Type expression AST nodes (`T?`, `[T]`, `[K: V]`, tuples, functions,
//! existentials `any Trait & Send`, associated projections `T.Iter.Item`).

use finch_diagnostics::Span;

use super::{Ident, NodeId, Path};

/// A spanned type expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeExpr {
    pub id: NodeId,
    pub kind: TypeKind,
    pub span: Span,
}

/// One segment in a named or projected type path, e.g. `Result<T, E>` or `T.Iter.Item`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypePathSegment {
    pub name: Ident,
    pub args: Vec<TypeExpr>,
    pub span: Span,
}

/// Element of a tuple type `(A, B)` or `(low: Int, high: Int)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TupleTypeElem {
    pub label: Option<Ident>,
    pub ty: TypeExpr,
    pub span: Span,
}

/// Kinds of type expressions in Finch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeKind {
    /// Named type or associated-type projection path: `Int`, `Result<T, E>`,
    /// `geometry.Interval`, `T.Iter.Item`, `Self`.
    Path { segments: Vec<TypePathSegment> },
    /// Optional shorthand `T?`.
    Optional(Box<TypeExpr>),
    /// Array shorthand `[T]`.
    Array(Box<TypeExpr>),
    /// Dictionary shorthand `[K: V]`.
    Dict {
        key: Box<TypeExpr>,
        value: Box<TypeExpr>,
    },
    /// Tuple type `()`, `(A, B)`, or `(low: Int, high: Int)`.
    Tuple(Vec<TupleTypeElem>),
    /// Function type `(A, B) -> C` or `((A, B) -> C) & Send`.
    Func {
        params: Vec<TypeExpr>,
        ret: Box<TypeExpr>,
        /// Bounds after the closing parenthesis. Only `Send` has a meaning.
        bounds: Vec<TraitBound>,
    },
    /// Existential type `any Trait` or `any Trait & Send`.
    Existential(Vec<TraitBound>),
    /// Placeholder produced on parse error recovery.
    Error,
}

/// A trait bound such as `Scored`, `Json.Serialize`, or `Comparable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitBound {
    pub path: Path,
    pub args: Vec<TypeExpr>,
    pub span: Span,
}

/// A named generic type parameter, e.g. `T: Scored & Send`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenericParam {
    pub id: NodeId,
    pub name: Ident,
    pub bounds: Vec<TraitBound>,
    pub span: Span,
}

/// Trailing `where` clause constraining associated types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhereClause {
    pub predicates: Vec<WherePredicate>,
    pub span: Span,
}

/// A single requirement in a `where` clause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WherePredicate {
    /// Type equality requirement: `C.Item == D.Input` or `C.Item == Int`.
    Equal {
        lhs: TypeExpr,
        rhs: TypeExpr,
        span: Span,
    },
    /// Trait bound requirement: `C.Item: Scored & Send`.
    Bound {
        ty: TypeExpr,
        bounds: Vec<TraitBound>,
        span: Span,
    },
}
