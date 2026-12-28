//! Expression AST nodes.

use finch_diagnostics::Span;

use crate::lexer::token::{IntBase, PunctKind, TokenKind};

use super::{Block, Ident, NodeId, Pattern, TypeExpr};

/// A spanned expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    pub id: NodeId,
    pub kind: ExprKind,
    pub span: Span,
}

impl Expr {
    /// The expression inside of all parentheses. The type checker drops them and
    /// keeps the span of what they hold.
    pub fn without_parentheses(&self) -> &Self {
        let mut expr = self;
        while let ExprKind::Grouped(inner) = &expr.kind {
            expr = inner;
        }
        expr
    }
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

impl BinaryOp {
    /// Whether the right side is evaluated only if the left one leaves the
    /// result open.
    pub const fn is_lazy(self) -> bool {
        matches!(self, Self::And | Self::Or | Self::Coalesce)
    }

    /// Its spelling, such as `<=`.
    pub fn text(self) -> &'static str {
        PunctKind::ALL
            .iter()
            .find(|&&kind| {
                Self::from_token(&kind.into()).is_some_and(|(operator, ..)| operator == self)
            })
            .map_or("", |kind| kind.text())
    }

    /// The operation that a token stands for between two operands, with its
    /// left and right binding power. A left-associative operator binds its
    /// right side one tighter and the right-associative `??` equally. The
    /// parser and the rules for line ends both ask here.
    pub const fn from_token(kind: &TokenKind) -> Option<(Self, u8, u8)> {
        Some(match kind {
            TokenKind::PipePipe => (Self::Or, 10, 11),
            TokenKind::AmpAmp => (Self::And, 20, 21),

            TokenKind::EqEq => (Self::Eq, 30, 31),
            TokenKind::BangEq => (Self::Ne, 30, 31),
            TokenKind::Lt => (Self::Lt, 30, 31),
            TokenKind::LtEq => (Self::Le, 30, 31),
            TokenKind::Gt => (Self::Gt, 30, 31),
            TokenKind::GtEq => (Self::Ge, 30, 31),

            // Right-associative nil-coalescing (`a ?? b ?? c` == `a ?? (b ?? c)`)
            TokenKind::QuestionQuestion => (Self::Coalesce, 35, 35),

            // Range formation (`0..<limit + 1` == `0..<(limit + 1)`)
            TokenKind::DotDotLt => (Self::RangeHalfOpen, 40, 41),
            TokenKind::DotDotDot => (Self::RangeClosed, 40, 41),

            // Additive & bitwise OR/XOR
            TokenKind::Plus => (Self::Add, 50, 51),
            TokenKind::Minus => (Self::Sub, 50, 51),
            TokenKind::AmpPlus => (Self::WrapAdd, 50, 51),
            TokenKind::AmpMinus => (Self::WrapSub, 50, 51),
            TokenKind::Pipe => (Self::BitOr, 50, 51),
            TokenKind::Caret => (Self::BitXor, 50, 51),

            // Multiplicative & bitwise AND
            TokenKind::Star => (Self::Mul, 60, 61),
            TokenKind::Slash => (Self::Div, 60, 61),
            TokenKind::Percent => (Self::Rem, 60, 61),
            TokenKind::AmpStar => (Self::WrapMul, 60, 61),
            TokenKind::Amp => (Self::BitAnd, 60, 61),

            // Bitwise shifts
            TokenKind::LtLt => (Self::Shl, 70, 71),
            TokenKind::GtGt => (Self::Shr, 70, 71),

            _ => return None,
        })
    }
}

/// Assignment and compound assignment operators. The lazy operators have none:
/// an assignment always stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssignOp {
    Assign,        // =
    AddAssign,     // +=
    SubAssign,     // -=
    MulAssign,     // *=
    DivAssign,     // /=
    RemAssign,     // %=
    WrapAddAssign, // &+=
    WrapSubAssign, // &-=
    WrapMulAssign, // &*=
    BitAndAssign,  // &=
    BitOrAssign,   // |=
    BitXorAssign,  // ^=
    ShlAssign,     // <<=
    ShrAssign,     // >>=
}

impl AssignOp {
    /// The operation applied to the old value before a compound store.
    pub const fn binary(self) -> Option<BinaryOp> {
        match self {
            Self::Assign => None,
            Self::AddAssign => Some(BinaryOp::Add),
            Self::SubAssign => Some(BinaryOp::Sub),
            Self::MulAssign => Some(BinaryOp::Mul),
            Self::DivAssign => Some(BinaryOp::Div),
            Self::RemAssign => Some(BinaryOp::Rem),
            Self::WrapAddAssign => Some(BinaryOp::WrapAdd),
            Self::WrapSubAssign => Some(BinaryOp::WrapSub),
            Self::WrapMulAssign => Some(BinaryOp::WrapMul),
            Self::BitAndAssign => Some(BinaryOp::BitAnd),
            Self::BitOrAssign => Some(BinaryOp::BitOr),
            Self::BitXorAssign => Some(BinaryOp::BitXor),
            Self::ShlAssign => Some(BinaryOp::Shl),
            Self::ShrAssign => Some(BinaryOp::Shr),
        }
    }

    /// Its spelling, such as `+=`.
    pub fn text(self) -> &'static str {
        PunctKind::ALL
            .iter()
            .find(|&&kind| Self::from_token(&kind.into()) == Some(self))
            .map_or("", |kind| kind.text())
    }

    /// The assignment that a token stands for. The parser, the rules for line
    /// ends and the formatter all ask here.
    pub const fn from_token(kind: &TokenKind) -> Option<Self> {
        Some(match kind {
            TokenKind::Eq => Self::Assign,
            TokenKind::PlusEq => Self::AddAssign,
            TokenKind::MinusEq => Self::SubAssign,
            TokenKind::StarEq => Self::MulAssign,
            TokenKind::SlashEq => Self::DivAssign,
            TokenKind::PercentEq => Self::RemAssign,
            TokenKind::AmpPlusEq => Self::WrapAddAssign,
            TokenKind::AmpMinusEq => Self::WrapSubAssign,
            TokenKind::AmpStarEq => Self::WrapMulAssign,
            TokenKind::AmpEq => Self::BitAndAssign,
            TokenKind::PipeEq => Self::BitOrAssign,
            TokenKind::CaretEq => Self::BitXorAssign,
            TokenKind::LtLtEq => Self::ShlAssign,
            TokenKind::GtGtEq => Self::ShrAssign,
            _ => return None,
        })
    }
}

/// Single argument in a function or method call (including trailing closures).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallArg {
    pub label: Option<Ident>,
    /// The caller's `move` marker. The value retains its own span for name lookup.
    pub move_span: Option<Span>,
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

/// A string segment. The same representation is used with typed expressions
/// in HIR, so visitors cannot lose dynamic width and precision operands.
pub type StringPart = Interpolation<Expr>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Interpolation<E> {
    Literal(String),
    Formatted(Box<FormatField<E>>),
}

impl<E> Interpolation<E> {
    /// All subexpressions, in evaluation order.
    pub fn expressions(&self) -> impl Iterator<Item = &E> {
        match self {
            Self::Literal(_) => [None, None, None],
            Self::Formatted(field) => [
                Some(&field.value),
                field.width.as_ref(),
                field.precision.as_ref(),
            ],
        }
        .into_iter()
        .flatten()
    }

    /// Mutable counterpart for capture and effect inference.
    pub fn expressions_mut(&mut self) -> impl Iterator<Item = &mut E> {
        match self {
            Self::Literal(_) => [None, None, None],
            Self::Formatted(field) => [
                Some(&mut field.value),
                field.width.as_mut(),
                field.precision.as_mut(),
            ],
        }
        .into_iter()
        .flatten()
    }
}

/// The source label includes whitespace up to the next suffix token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatField<E> {
    pub span: Span,
    pub value: E,
    pub label: Option<(String, Span)>,
    pub conversion: Option<(FormatConversion, Span)>,
    pub spec: FormatSpec,
    /// Both literal and dynamic dimensions are ordinary integer expressions.
    pub width: Option<E>,
    pub precision: Option<E>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatConversion {
    Display,
    Debug,
}

impl<E> FormatField<E> {
    /// An unformatted label (`{expr=}`) requests Debug by default.
    pub fn uses_debug(&self) -> bool {
        match self.conversion {
            Some((conversion, _)) => conversion == FormatConversion::Debug,
            None => self.label.is_some() && self.spec.colon.is_none(),
        }
    }
}

/// Literal flags and their individual source locations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FormatSpec {
    pub colon: Option<Span>,
    pub fill: Option<(String, Span)>,
    pub align: Option<(char, Span)>,
    pub sign: Option<(char, Span)>,
    pub alternate: Option<Span>,
    pub zero: Option<Span>,
    pub group: Option<(char, Span)>,
    pub decimal_point: Option<Span>,
    pub kind: Option<(char, Span)>,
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

impl MatchArm {
    /// The block of `case .a => { ... }`. The parser cannot tell it from a
    /// closure without parameters. It is one only where a function is expected.
    pub fn block(&self) -> Option<&Block> {
        match &self.body.kind {
            ExprKind::Closure {
                params,
                ret_ty: None,
                body,
            } if params.is_empty() => Some(body),
            _ => None,
        }
    }
}

/// Condition element inside `if`, `guard`, or `while` headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IfCondition {
    /// Ordinary boolean expression.
    Expr(Expr),
    /// Optional unwrapping binding (`if let x = expr`, `if let (a, _) = expr`
    /// or shorthand `if let x`). The pattern holds only names, `_` and tuples.
    Let {
        pattern: Pattern,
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

impl IfCondition {
    /// Whether these are the conditions of `while true`, which decide nothing.
    /// Only what is in the loop can end it.
    pub fn are_endless(conditions: &[Self]) -> bool {
        matches!(conditions, [Self::Expr(expr)]
            if matches!(expr.without_parentheses().kind, ExprKind::BoolLit(true)))
    }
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
    /// Set literal `#{1, 2, 3}` or `#{}`.
    SetLit(Vec<Expr>),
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
    /// `#expect(expr)` or `#require(expr)` with its source text.
    Check {
        kind: CheckKind,
        expr: Box<Expr>,
        source_text: String,
    },
    /// Placeholder produced on parse error recovery.
    Error,
}

/// What a check of a test does with its operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckKind {
    /// `#expect(condition)`.
    Expect,
    /// `#require(value)` gives an optional or a `Result` back without its
    /// wrapper, or ends the test.
    Require,
    /// The call that the compiler makes of a test returning a `Result`. It
    /// expects `.ok`, and the source text names the test.
    TestCall,
    /// A call that gets the `testing.Draw` of the test. The compiler adds this.
    /// It gives back the value of the call, and tells the report about it.
    Drawn,
}
