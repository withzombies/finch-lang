//! MIR rvalues, arithmetic/logical operators, and basic-block statements.

use finch_diagnostics::Span;

use crate::ir::place::{Operand, Place};
use crate::ir::types::{
    ClassId, EnumId, ExitActionId, FuncId, LocalId, MirType, StructId, WitnessTableId,
};

/// Unary value operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    /// Checked integer negation (traps on `MIN` overflow) or float negation.
    Neg,
    /// Boolean logical negation (`!`).
    Not,
    /// Bitwise complement (`~`).
    BitNot,
    /// Explicit checked or truncating integer width/sign conversion.
    IntCast {
        /// Target bit width.
        to_bits: u8,
        /// Target signedness.
        to_signed: bool,
    },
    /// Convert integer to `Float64`.
    IntToFloat,
    /// Convert `Float64` to integer.
    FloatToInt {
        /// Target bit width.
        to_bits: u8,
        /// Target signedness.
        to_signed: bool,
    },
    /// Bitwise IEEE-754 binary64 reinterpretation: `Float64` -> `UInt64`.
    FloatToBits,
    /// Bitwise IEEE-754 binary64 reinterpretation: `UInt64` -> `Float64`.
    BitsToFloat,
}

/// Binary value operations, explicitly distinguishing checked trapping
/// arithmetic (`+`, `-`, `*`, `/`, `%`) from wrapping arithmetic (`&+`, `&-`, `&*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    /// Checked integer addition (traps on overflow in both debug and release).
    Add,
    /// Checked integer subtraction (traps on overflow).
    Sub,
    /// Checked integer multiplication (traps on overflow).
    Mul,
    /// Checked integer division (traps on zero divisor and `MIN / -1`).
    Div,
    /// Checked integer remainder (traps on zero divisor and `MIN % -1`).
    Rem,
    /// Two's-complement wrapping addition (`&+`).
    WrapAdd,
    /// Two's-complement wrapping subtraction (`&-`).
    WrapSub,
    /// Two's-complement wrapping multiplication (`&*`).
    WrapMul,
    /// Does the exact sum lie outside the operands' type? Never traps.
    AddOverflows,
    /// Does the exact difference lie outside the operands' type?
    SubOverflows,
    /// Does the exact product lie outside the operands' type?
    MulOverflows,
    /// IEEE-754 `Float64` addition.
    FAdd,
    /// IEEE-754 `Float64` subtraction.
    FSub,
    /// IEEE-754 `Float64` multiplication.
    FMul,
    /// IEEE-754 `Float64` division.
    FDiv,
    /// Equality comparison (`==`).
    Eq,
    /// Inequality comparison (`!=`).
    Ne,
    /// Less-than comparison (`<`).
    Lt,
    /// Less-than-or-equal comparison (`<=`).
    Le,
    /// Greater-than comparison (`>`).
    Gt,
    /// Greater-than-or-equal comparison (`>=`).
    Ge,
    /// Bitwise AND (`&`).
    BitAnd,
    /// Bitwise OR (`|`).
    BitOr,
    /// Bitwise XOR (`^`).
    BitXor,
    /// Bitwise left shift (`<<`).
    Shl,
    /// Bitwise right shift (`>>`).
    Shr,
}

impl BinaryOp {
    /// Returns `true` if this operation traps on overflow or invalid operands.
    pub const fn is_checked(self) -> bool {
        matches!(
            self,
            Self::Add | Self::Sub | Self::Mul | Self::Div | Self::Rem
        )
    }

    /// Returns `true` if this operation is explicit wrapping arithmetic (`&+`, `&-`, `&*`).
    pub const fn is_wrapping(self) -> bool {
        matches!(self, Self::WrapAdd | Self::WrapSub | Self::WrapMul)
    }

    /// Returns `true` if this operation yields a `Bool` result.
    pub const fn is_comparison(self) -> bool {
        matches!(
            self,
            Self::Eq | Self::Ne | Self::Lt | Self::Le | Self::Gt | Self::Ge
        )
    }
}

/// Kind of composite aggregate constructed by [`Rvalue::Aggregate`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AggregateKind {
    /// Tuple value `(a, b, ...)`.
    Tuple,
    /// Struct value `StructName(field0, field1, ...)`.
    Struct(StructId),
    /// Enum variant value `EnumName.variant(payload...)`.
    Enum {
        /// Target enum definition.
        enum_id: EnumId,
        /// Variant discriminant tag.
        tag: u32,
    },
    /// Fixed-size array literal buffer `[e0, e1, ...]` with element type `MirType`.
    Array(MirType),
}

/// Right-hand-side expression evaluated by [`StatementKind::Assign`].
///
/// All operands inside an `Rvalue` are flat; complex expressions are lowered
/// into temporaries during HIR->MIR construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rvalue {
    /// Direct use of a flat operand (`Const`, `Copy`, or `Move`).
    Use(Operand),
    /// Unary operation on one operand.
    UnaryOp {
        /// Operator.
        op: UnaryOp,
        /// Input operand.
        operand: Operand,
    },
    /// Binary operation on two operands.
    BinaryOp {
        /// Operator.
        op: BinaryOp,
        /// Left operand.
        lhs: Operand,
        /// Right operand.
        rhs: Operand,
    },
    /// Construct a tuple, struct, enum variant, or array literal from field operands.
    Aggregate {
        /// Aggregate kind.
        kind: AggregateKind,
        /// Field/element operands in declaration order.
        operands: Vec<Operand>,
    },
    /// Heap-allocate a reference-counted `class` instance with initialized fields.
    AllocClass {
        /// Class layout ID.
        class_id: ClassId,
        /// Initial field values in declaration order.
        fields: Vec<Operand>,
    },
    /// Allocate a closure `{ func, env }` capturing the given operands.
    AllocClosure {
        /// Closure entry function ID.
        func: FuncId,
        /// Captured values moved/copied into the closure environment.
        captures: Vec<Operand>,
    },
    /// Read the integer discriminant tag of an `Enum` place.
    Discriminant(Place),
    /// Check CoW uniqueness (`strong_count == 1` and no foreign borrow) of an ARC buffer/object.
    IsUnique(Place),
    /// Compare two borrowed array handles, without retaining or comparing
    /// elements. False if an intervening operation replaced the buffer.
    SameBuffer(Place, Place),
    /// Box a concrete value into a 2-word `any Trait` existential with a static witness table.
    BoxExistential {
        /// Concrete value operand.
        operand: Operand,
        /// Static trait witness table for the concrete type.
        witness: WitnessTableId,
    },
    /// Atomically upgrade a `weak var` place into an optional strong reference (`Class?`).
    WeakLoad(Place),
}

impl Rvalue {
    /// Combine two operands.
    pub const fn binary(op: BinaryOp, lhs: Operand, rhs: Operand) -> Self {
        Self::BinaryOp { op, lhs, rhs }
    }

    /// Widen or narrow an integer.
    pub const fn int_cast(to_bits: u8, to_signed: bool, operand: Operand) -> Self {
        let op = UnaryOp::IntCast { to_bits, to_signed };
        Self::UnaryOp { op, operand }
    }

    /// Construct an enum case from its payload.
    pub const fn variant(enum_id: EnumId, tag: u32, operands: Vec<Operand>) -> Self {
        let kind = AggregateKind::Enum { enum_id, tag };
        Self::Aggregate { kind, operands }
    }

    /// All reads, including borrowed places that do not take an ARC claim.
    pub fn for_each_place<'a>(&'a self, mut f: impl FnMut(&'a Place)) {
        match self {
            Self::Discriminant(p) | Self::IsUnique(p) | Self::WeakLoad(p) => f(p),
            Self::SameBuffer(a, b) => {
                f(a);
                f(b);
            }
            _ => self.for_each_operand(|op| {
                if let Some(p) = op.place() {
                    f(p);
                }
            }),
        }
    }

    /// Rewrite every source place without changing its ownership convention.
    pub fn for_each_place_mut(&mut self, mut f: impl FnMut(&mut Place)) {
        match self {
            Self::Discriminant(p) | Self::IsUnique(p) | Self::WeakLoad(p) => f(p),
            Self::SameBuffer(a, b) => {
                f(a);
                f(b);
            }
            _ => self.for_each_operand_mut(|op| {
                if let Some(p) = op.place_mut() {
                    f(p);
                }
            }),
        }
    }

    /// Visits every [`Operand`] inside this rvalue immutably.
    pub fn for_each_operand<'a>(&'a self, mut f: impl FnMut(&'a Operand)) {
        match self {
            Self::Use(op) | Self::UnaryOp { operand: op, .. } => f(op),
            Self::BinaryOp { lhs, rhs, .. } => {
                f(lhs);
                f(rhs);
            }
            Self::Aggregate { operands, .. }
            | Self::AllocClass {
                fields: operands, ..
            }
            | Self::AllocClosure {
                captures: operands, ..
            } => {
                for op in operands {
                    f(op);
                }
            }
            Self::BoxExistential { operand, .. } => f(operand),
            Self::Discriminant(_)
            | Self::IsUnique(_)
            | Self::SameBuffer(..)
            | Self::WeakLoad(_) => {}
        }
    }

    /// Visits every [`Operand`] inside this rvalue mutably.
    pub fn for_each_operand_mut(&mut self, mut f: impl FnMut(&mut Operand)) {
        match self {
            Self::Use(op) | Self::UnaryOp { operand: op, .. } => f(op),
            Self::BinaryOp { lhs, rhs, .. } => {
                f(lhs);
                f(rhs);
            }
            Self::Aggregate { operands, .. }
            | Self::AllocClass {
                fields: operands, ..
            }
            | Self::AllocClosure {
                captures: operands, ..
            } => {
                for op in operands {
                    f(op);
                }
            }
            Self::BoxExistential { operand, .. } => f(operand),
            Self::Discriminant(_)
            | Self::IsUnique(_)
            | Self::SameBuffer(..)
            | Self::WeakLoad(_) => {}
        }
    }
}

/// Non-branching MIR statement executed sequentially within a [`BasicBlock`](crate::ir::BasicBlock).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatementKind {
    /// Evaluate `value` and write it into `dest`.
    Assign {
        /// Target storage place.
        dest: Place,
        /// Evaluated rvalue.
        value: Rvalue,
    },
    /// Store an optional strong class reference into a `weak var` property without retaining the target.
    WeakStore {
        /// Target weak field place.
        dest: Place,
        /// Optional strong class operand (`.some(obj)` or `nil`).
        value: Operand,
    },
    /// Clear a `weak var` slot to `nil` and release its weak control block claim.
    WeakClear(Place),
    /// Increment strong reference count(s) of the ARC value at `place`.
    RcInc(Place),
    /// Decrement strong reference count(s) of the ARC value at `place`.
    ///
    /// When `cyclic` is `true`, routes through the cycle-aware release helper
    /// (`rt_rc_dec_cyclic`) that may buffer suspects on the task's local list.
    RcDec {
        /// Place being released.
        place: Place,
        /// Whether this release may produce a local cycle collector suspect.
        cyclic: bool,
    },
    /// Promote an ARC root and its reachable local children to shared/atomic mode
    /// before copying across tasks (`guide/src/isolation-and-sending.md#value-sharing-with-send`; historical design archive: `book/handoff.md`).
    MakeShared(Place),
    /// Promote aliased shareable leaf descendants of an exclusively transferred
    /// (`sending`) graph before cross-task publication (`guide/src/isolation-and-sending.md#exclusive-ownership-transfer-with-sending`; historical design archive: `book/handoff.md`).
    MakeSharedLeaves(Place),
    /// Drain the current task's local cycle-collector suspect buffer and pending
    /// destruction worklist while outgoing roots remain live (historical design archive: `book/handoff.md`).
    FlushSuspects,
    /// Arm a `scoped` `onExit` cleanup obligation (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`; historical design archive: `book/mir.md#scoped-operations`).
    /// Must occur immediately on grant handoff before any `PollCheck`.
    ArmExitAction(ExitActionId),
    /// Mark an armed `scoped` `onExit` obligation as consumed before invoking its body.
    ConsumeExitAction(ExitActionId),
    /// Toggle cancellation masking (`true` during mandatory cleanup / drains, `false` to restore).
    SetCancelMask(bool),
    /// Mark the start of a local slot's storage lifetime.
    StorageLive(LocalId),
    /// Assert the end of a local slot's storage lifetime.
    ///
    /// `StorageDead` is strictly a lifetime assertion and never releases an ARC
    /// claim by itself (historical design archive: `book/mir.md#verifier-and-optimizer-boundaries`).
    StorageDead(LocalId),
    /// Cooperative poll at a handoff followed by a separate cancellation
    /// check. Loops use a `Call` terminator with a cancellation successor.
    PollCheck,
}

/// A MIR statement paired with its source [`Span`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// Statement operation.
    pub kind: StatementKind,
    /// Source location for diagnostics and verification reports.
    pub span: Span,
}

impl Statement {
    /// Creates a statement with an explicit source span.
    pub const fn new(kind: StatementKind, span: Span) -> Self {
        Self { kind, span }
    }

    /// Creates a statement with [`Span::DUMMY`].
    pub const fn dummy(kind: StatementKind) -> Self {
        Self {
            kind,
            span: Span::DUMMY,
        }
    }

    /// Convenience constructor for `Assign`.
    pub const fn assign(dest: Place, value: Rvalue, span: Span) -> Self {
        Self::new(StatementKind::Assign { dest, value }, span)
    }

    /// Convenience constructor for `RcInc`.
    pub const fn rc_inc(place: Place, span: Span) -> Self {
        Self::new(StatementKind::RcInc(place), span)
    }

    /// Convenience constructor for `RcDec`.
    pub const fn rc_dec(place: Place, cyclic: bool, span: Span) -> Self {
        Self::new(StatementKind::RcDec { place, cyclic }, span)
    }
}
