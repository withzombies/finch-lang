//! Expression AST nodes.

use finch_diagnostics::Span;

use crate::lexer::token::IntBase;

use super::{Block, Ident, NodeId, Pattern, TypeExpr};

/// A spanned expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    pub id: NodeId,
    pub kind: ExprKind,
    pub span: Span,
}

/// Unary prefix operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    Neg,    // -
    Not,    // !
    BitNot, // ~
}

/// Binary infix operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    // Arithmetic & wrapping
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    WrapAdd,
    WrapSub,
    WrapMul,
    // Comparison
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    // Logical
    And,
    Or,
    // Bitwise
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    // Nil coalescing
    Coalesce,
    // Ranges
    RangeHalfOpen, // ..<
    RangeClosed,   // ...
}

/// Assignment and compound assignment operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssignOp {
    Assign,    // =
    AddAssign, // +=
    SubAssign, // -=
    MulAssign, // *=
    DivAssign, // /=
    RemAssign, // %=
}

/// Single argument in a function or method call (including trailing closures).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallArg {
    pub label: Option<Ident>,
    pub value: Expr,
    pub is_trailing_closure: bool,
    pub span: Span,
}

/// Element of a tuple literal `(a, b)` or `(low: a, high: b)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TupleElem {
    pub label: Option<Ident>,
    pub value: Expr,
    pub span: Span,
}

/// Label slot inside a method/function selector such as `scoped(_:onExit:)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectorLabel {
    Unnamed(Span),
    Named(Ident),
}

/// Parameter declared in a closure header `{ x, y in ... }` or `{ (a: Int) -> Bool in ... }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureParam {
    pub name: Ident,
    pub ty: Option<TypeExpr>,
    pub span: Span,
}

/// Segment of an interpolated string expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StringPart {
    Literal(String),
    Expr(Expr),
}

/// Single arm of a `match` expression: `case <pattern> [if <guard>] => <body>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchArm {
    pub id: NodeId,
    pub pattern: Pattern,
    pub guard: Option<Expr>,
    pub body: Expr,
    pub span: Span,
}

/// Condition element inside `if`, `guard`, or `while` headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IfCondition {
    /// Ordinary boolean expression.
    Expr(Expr),
    /// Optional unwrapping binding (`if let x = expr` or shorthand `if let x`).
    Let {
        name: Ident,
        ty: Option<TypeExpr>,
        /// `None` for shorthand `guard let score else` / `if let score`.
        value: Option<Expr>,
        span: Span,
    },
    /// Pattern matching binding (`if case let .ok(v) = res`).
    Case {
        pattern: Pattern,
        value: Expr,
        span: Span,
    },
}

/// Member accessed via optional chaining `?.`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionalMember {
    Field(Ident),
    TupleIndex { index: u32, span: Span },
}

/// Kinds of expressions in Finch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprKind {
    IntLit {
        raw: String,
        value: u128,
        base: IntBase,
    },
    FloatLit {
        raw: String,
    },
    BoolLit(bool),
    NilLit,
    StringLit(String),
    InterpolatedString(Vec<StringPart>),
    Ident(Ident),
    SelfVal,
    SelfType,
    /// Wildcard `_`, only valid as an assignment target (`_ = expr`, `(a, _) = pair`).
    Wildcard,
    /// Implicit leading-dot member/enum case (`.ok`, `.none`, `.nfc`).
    ImplicitMember(Ident),
    /// Parenthesized expression `(expr)`. Kept explicit so `(fetchUser()?).name`
    /// is structurally distinct from `fetchUser()?.name`.
    Grouped(Box<Expr>),
    /// Tuple literal `()`, `(a, b)`, `(low: a, high: b)`.
    Tuple(Vec<TupleElem>),
    /// Array literal `[1, 2, 3]` or `[]`.
    ArrayLit(Vec<Expr>),
    /// Dictionary literal `["a": 1]` or `[:]`.
    DictLit(Vec<(Expr, Expr)>),
    /// Prefix unary expression (`-x`, `!flag`, `~mask`).
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
    },
    /// Infix binary expression.
    Binary {
        op: BinaryOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    /// Member access `receiver.field`.
    FieldAccess {
        receiver: Box<Expr>,
        field: Ident,
    },
    /// Positional tuple index `receiver.0`.
    TupleIndex {
        receiver: Box<Expr>,
        index: u32,
        index_span: Span,
    },
    /// Optional chaining `receiver?.member`.
    OptionalChain {
        receiver: Box<Expr>,
        member: OptionalMember,
    },
    /// Explicit generic type specialization in expression position (not a call),
    /// e.g. `Result<Int, Never>.ok(42)`.
    TypeApply {
        target: Box<Expr>,
        type_args: Vec<TypeExpr>,
    },
    /// Call expression `callee<T>(args) { ... } label: { ... }`.
    Call {
        callee: Box<Expr>,
        type_args: Vec<TypeExpr>,
        args: Vec<CallArg>,
    },
    /// Bound or unbound function/method selector (`cache.lookup(for:)`, `scoped(_:onExit:)`).
    MethodSelector {
        receiver: Option<Box<Expr>>,
        name: Ident,
        labels: Vec<SelectorLabel>,
    },
    /// Subscript `receiver[index]`.
    Index {
        receiver: Box<Expr>,
        index: Box<Expr>,
    },
    /// Postfix error propagation `expr?`.
    Propagate(Box<Expr>),
    /// Postfix force-unwrap `expr!`.
    ForceUnwrap(Box<Expr>),
    /// Closure expression `{ x, y in body }`.
    Closure {
        params: Vec<ClosureParam>,
        ret_ty: Option<Box<TypeExpr>>,
        body: Block,
    },
    /// Block expression `{ stmts... }`.
    Block(Block),
    /// Conditional expression `if cond { ... } else { ... }`.
    If {
        conditions: Vec<IfCondition>,
        then_branch: Block,
        else_branch: Option<Box<Expr>>,
    },
    /// Exhaustive `match` expression.
    Match {
        subject: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    /// Built-in test expectation `#expect(expr)` with captured source text.
    Expect {
        expr: Box<Expr>,
        source_text: String,
    },
    /// Placeholder produced on parse error recovery.
    Error,
}
