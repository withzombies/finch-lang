//! Statement and block AST nodes.

use finch_diagnostics::Span;

use super::{AssignOp, Decl, Expr, Ident, IfCondition, NodeId, Pattern, TypeExpr};

/// A braced block `{ stmt1; stmt2; ... }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub id: NodeId,
    pub stmts: Vec<Stmt>,
    pub span: Span,
}

impl Block {
    /// If this block consists of a single expression statement without a trailing semicolon,
    /// returns that expression (Finch's implicit single-expression return form).
    pub fn single_expr(&self) -> Option<&Expr> {
        if self.stmts.len() == 1
            && let StmtKind::Expr {
                expr,
                has_semi: false,
            } = &self.stmts[0].kind
        {
            return Some(expr);
        }
        None
    }
}

/// Target of an assignment statement (`x = 1`, `_ = expr`, `(a, b) = (b, a)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignTarget {
    /// Place expression (`x`, `obj.field`, `arr[i]`).
    Place(Expr),
    /// Discarded assignment `_ = expr`.
    Wildcard(Span),
    /// Tuple destructuring/swap target `(left, right) = (right, left)`.
    Tuple {
        elems: Vec<AssignTarget>,
        span: Span,
    },
}

/// A spanned statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stmt {
    pub id: NodeId,
    pub kind: StmtKind,
    pub span: Span,
}

/// Statement kinds in Finch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StmtKind {
    /// Immutable local binding `let pat [: Ty] [= init]`.
    Let {
        pattern: Pattern,
        ty: Option<TypeExpr>,
        init: Option<Expr>,
    },
    /// Mutable local binding `var pat [: Ty] [= init]`.
    Var {
        pattern: Pattern,
        ty: Option<TypeExpr>,
        init: Option<Expr>,
    },
    /// Scoped parallel child binding `par let name [: Ty] = call()[?]`.
    ParLet {
        name: Ident,
        ty: Option<TypeExpr>,
        /// Child expression (with outer `?` stripped when `propagates` is `true`).
        init: Expr,
        /// `true` when declared with trailing `?` for immediate scope error signalling.
        propagates: bool,
        /// Span of the trailing `?` when `propagates` is `true`.
        propagate_span: Option<Span>,
    },
    /// Assignment or compound assignment (`x = y`, `x += 1`, `(a, b) = (b, a)`, `_ = f()`).
    Assign {
        target: AssignTarget,
        op: AssignOp,
        value: Expr,
    },
    /// `return [expr]`.
    Return(Option<Expr>),
    /// `guard <conditions> else { ... }`.
    Guard {
        conditions: Vec<IfCondition>,
        else_body: Block,
    },
    /// `while <conditions> { ... }`.
    While {
        conditions: Vec<IfCondition>,
        body: Block,
    },
    /// `for <pattern> in <iterable> { ... }`.
    For {
        pattern: Pattern,
        iterable: Expr,
        body: Block,
    },
    /// `break`.
    Break,
    /// `continue`.
    Continue,
    /// A declaration inside a function. The parser has reported an error.
    Decl(Box<Decl>),
    /// Expression statement.
    Expr { expr: Expr, has_semi: bool },
    /// Placeholder produced on parse error recovery.
    Error,
}
