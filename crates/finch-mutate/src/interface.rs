//! What a transform sees of a program and what it can say about it.
//!
//! This part speaks of Finch alone: no type of the compiler and nothing about
//! tests. It can become a module for Finch programs later.

use std::fmt;

/// One known way to change a program.
pub trait Transform: Sync {
    /// `border`, as the report and `// finch-mutate: allow(border)` name it.
    fn name(&self) -> &'static str;
    /// Every other form of `here`. None if the transform has nothing to say.
    fn forms(&self, here: Place<'_>, make: &mut Make<'_>);
    /// The reason in the report if `form` never gave another value in a test.
    fn unseen(&self, _form: &str) -> &'static str {
        "it never gives another value"
    }
}

/// An operator between two values. `x += e` has the one before the `=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operator {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    WrapAdd,
    WrapSub,
    WrapMul,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    /// `a..<b`
    HalfOpen,
    /// `a...b`
    Closed,
    /// `a ?? b`
    Fallback,
}

/// An operator before one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sign {
    /// `-a`
    Minus,
    /// `!a`
    Not,
}

/// A statement that can be left out or replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Statement {
    /// A call whose result nobody uses.
    Call,
    /// `x = e`
    Store,
    /// `for x in items { .. }`
    Loop,
    Continue,
}

/// A value that the program computes at a place. It stays where it is, so it
/// runs once and in the order of the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operand {
    /// The one that is written first, or the only one.
    First,
    Second,
}

/// A number that a person wrote.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Number {
    Int(i128),
    Float(f64),
}

impl Number {
    /// The same number with the other sign, if there is one.
    pub(crate) fn opposite(self) -> Self {
        match self {
            Self::Int(value) => Self::Int(value.saturating_neg()),
            Self::Float(value) => Self::Float(-value),
        }
    }
}

/// `-0.0` and `0.0` are two forms, as their texts are.
impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(value) => write!(f, "{value}"),
            Self::Float(value) => write!(f, "{value:?}"),
        }
    }
}

/// What else a person could have called in place of a declaration of the library.
#[derive(Debug, PartialEq, Eq)]
pub struct Neighbor {
    /// The kind of change that offers it.
    pub kind: &'static str,
    /// The full name of what a person wrote.
    pub written: &'static str,
    /// The full name of another declaration, or a value such as `self`.
    pub instead: &'static str,
    /// What a test could try.
    pub question: &'static str,
}

/// What stands at a place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum What {
    /// `a < b`
    Binary(Operator),
    /// `-a`
    Unary(Sign),
    /// `-12`, which is one number
    Negative(Number),
    /// `x += e`
    Update(Operator),
    Statement(Statement),
    /// `save()?`, which has no value
    Try,
    /// `true`
    Truth(bool),
    /// `12`
    Number(Number),
    /// Something else that has other forms: a condition or a call.
    Other,
}

/// One place of a program that a person wrote.
#[derive(Debug, Clone, Copy)]
pub struct Place<'a> {
    pub(crate) what: What,
    pub(crate) is_condition: bool,
    pub(crate) is_unwrapped: bool,
    pub(crate) text: &'a str,
    pub(crate) neighbors: &'a [&'static Neighbor],
}

impl<'a> Place<'a> {
    pub(crate) fn new(what: What, text: &'a str) -> Self {
        Self {
            what,
            is_condition: false,
            is_unwrapped: false,
            text,
            neighbors: &[],
        }
    }

    /// `a < b`: an operator and its two sides. The types of the sides do not
    /// matter, so `price + tax` is one too.
    pub fn binary(self) -> Option<(Operator, Operand, Operand)> {
        match self.what {
            What::Binary(operator) => Some((operator, Operand::First, Operand::Second)),
            _ => None,
        }
    }

    /// `-a` or `!a`.
    pub fn unary(self) -> Option<(Sign, Operand)> {
        match self.what {
            What::Unary(sign) => Some((sign, Operand::First)),
            What::Negative(_) => Some((Sign::Minus, Operand::First)),
            _ => None,
        }
    }

    /// The operator of `x += e`.
    pub fn update(self) -> Option<Operator> {
        match self.what {
            What::Update(operator) => Some(operator),
            _ => None,
        }
    }

    /// `true` or `false`.
    pub fn truth(self) -> Option<bool> {
        match self.what {
            What::Truth(value) => Some(value),
            _ => None,
        }
    }

    pub fn number(self) -> Option<Number> {
        match self.what {
            What::Number(number) | What::Negative(number) => Some(number),
            _ => None,
        }
    }

    /// Whether an `if`, `guard`, `while` or match arm decides by this value. A
    /// `while true` decides nothing.
    pub fn is_condition(self) -> bool {
        self.is_condition
    }

    /// What could stand here in place of a call of the library.
    pub fn neighbors(self) -> impl Iterator<Item = &'static Neighbor> {
        self.neighbors.iter().copied()
    }

    pub fn statement(self) -> Option<Statement> {
        match self.what {
            What::Statement(statement) => Some(statement),
            _ => None,
        }
    }

    /// `save()?`, where only an error counts.
    pub fn is_try(self) -> bool {
        self.what == What::Try
    }

    /// Whether an `if let`, a `guard let`, a `while let` or a `?.` asks this
    /// optional for its value.
    pub fn is_unwrapped(self) -> bool {
        self.is_unwrapped
    }

    /// The source of the place.
    pub fn text(self) -> &'a str {
        self.text
    }
}

/// What else could stand at a place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Form {
    /// The same operands with another operator.
    Operator(Operator),
    /// One operand alone.
    Only(Operand),
    /// `true` or `false` in place of a condition.
    Truth(bool),
    /// The opposite of a condition.
    Reversed,
    Number(Number),
    /// `x = e` in place of `x += e`.
    Store,
    Neighbor(&'static Neighbor),
    /// Nothing in place of a statement.
    LeftOut,
    /// `nil` in place of an optional.
    Nil,
    /// `break` in place of a statement.
    Break,
    /// `_ = f()` in place of `f()?`.
    Ignored,
}

/// Collects the forms of one place. A form that the types do not allow is left
/// out, so a transform need not ask about them.
pub struct Make<'a> {
    pub(crate) add: &'a mut dyn FnMut(Form),
}

impl Make<'_> {
    /// The same operands with another operator, also in `x += e`.
    pub fn operator(&mut self, operator: Operator) {
        (self.add)(Form::Operator(operator));
    }

    /// One operand and nothing else.
    pub fn only(&mut self, operand: Operand) {
        (self.add)(Form::Only(operand));
    }

    /// A fixed answer.
    pub fn truth(&mut self, value: bool) {
        (self.add)(Form::Truth(value));
    }

    /// The opposite answer.
    pub fn reversed(&mut self) {
        (self.add)(Form::Reversed);
    }

    pub fn number(&mut self, number: Number) {
        (self.add)(Form::Number(number));
    }

    /// `x = e` for `x += e`.
    pub fn store(&mut self) {
        (self.add)(Form::Store);
    }

    /// The program goes on without the statement.
    pub fn left_out(&mut self) {
        (self.add)(Form::LeftOut);
    }

    /// The loop ends here.
    pub fn ends_loop(&mut self) {
        (self.add)(Form::Break);
    }

    /// An optional has no value.
    pub fn nil(&mut self) {
        (self.add)(Form::Nil);
    }

    /// The error of `f()?` does not end the function.
    pub fn ignored(&mut self) {
        (self.add)(Form::Ignored);
    }

    /// One of the [neighbors](Place::neighbors) of the place.
    pub fn neighbor(&mut self, neighbor: &'static Neighbor) {
        (self.add)(Form::Neighbor(neighbor));
    }
}
