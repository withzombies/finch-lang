//! Basic-block terminators, callees, and trap reasons.

use finch_abi::symbols;
use finch_diagnostics::Span;

use crate::ir::place::{Operand, Place};
use crate::ir::types::{BlockId, FuncId, WitnessTableId};

/// Target of a [`TerminatorKind::Call`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MirCallee {
    /// Direct static call to a MIR function in the current module.
    Direct(FuncId),
    /// Indirect trait dispatch through a static [`WitnessTableDef`](crate::ir::WitnessTableDef) slot.
    Witness {
        /// Witness table index (or dynamic witness table extracted from existential).
        table: WitnessTableId,
        /// Method slot index inside the witness table.
        slot: usize,
    },
    /// Call to a canonical `finch-rt` C ABI symbol (`finch_abi::symbols::RT_*`).
    Runtime(String),
    /// Call to a generated C/Rust FFI wrapper symbol via the native stack bridge.
    Foreign(String),
    /// Indirect call through a capturing closure place.
    Closure(Place),
    /// Indirect call through a non-capturing function pointer place.
    FnPtr(Place),
}

impl MirCallee {
    /// Constructs a [`MirCallee::Runtime`] from a symbol name (e.g. `finch_abi::symbols::RT_PRINT_I64`).
    pub fn runtime(name: impl Into<String>) -> Self {
        Self::Runtime(name.into())
    }

    /// Constructs a [`MirCallee::Foreign`] from a wrapper symbol name.
    pub fn foreign(name: impl Into<String>) -> Self {
        Self::Foreign(name.into())
    }

    /// Returns `true` if this callee is a known cross-task publication runtime
    /// primitive (`rt_channel_send`, `rt_scope_spawn`, `rt_service_call`).
    pub fn is_cross_task_publication(&self) -> bool {
        match self {
            Self::Runtime(name) => matches!(
                name.as_str(),
                symbols::RT_CHANNEL_SEND | symbols::RT_SCOPE_SPAWN | symbols::RT_SERVICE_CALL
            ),
            _ => false,
        }
    }

    /// Returns the runtime symbol name if this is a [`MirCallee::Runtime`].
    pub fn runtime_name(&self) -> Option<&str> {
        match self {
            Self::Runtime(name) => Some(name.as_str()),
            _ => None,
        }
    }
}

/// Reason attached to [`TerminatorKind::Trap`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TrapReason {
    /// Checked integer arithmetic overflow (`+`, `-`, `*`, unary `-`).
    IntegerOverflow,
    /// Integer division or remainder by zero (or `MIN / -1`).
    DivisionByZero,
    /// Array or slice index out of bounds.
    IndexOutOfBounds,
    /// Invalid runtime `CallStatus` tag returned across ABI boundary.
    InvalidCallStatus,
    /// `assert` failure.
    AssertionFailed,
    /// `precondition` failure.
    PreconditionFailed,
    /// Unreachable branch reached at runtime.
    Unreachable,
    /// Custom diagnostic trap reason.
    Custom(String),
}

/// Control-flow terminator ending a [`BasicBlock`](crate::ir::BasicBlock).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminatorKind {
    /// Unconditional jump to `target`.
    Goto(BlockId),
    /// Multi-way integer/boolean/discriminant branch.
    SwitchInt {
        /// Discriminant operand (integer or boolean).
        discr: Operand,
        /// `(value, target_block)` match arms.
        targets: Vec<(i128, BlockId)>,
        /// Fallback block when no arm matches.
        otherwise: BlockId,
    },
    /// Return normally from the function, moving the value out of `_0`.
    Return,
    /// Propagate an ordinary `Result` error (`CallStatus::Err`) to the caller.
    ///
    /// `error` is `Some(op)` when propagating a newly constructed error value,
    /// or `None` when forwarding a callee's already-active error outcome.
    PropagateError {
        /// Optional error payload moved to the caller's error outcome slot.
        error: Option<Operand>,
    },
    /// Propagate task cancellation or targeted scope interruption (`CallStatus::Cancel`).
    PropagateCancel,
    /// Unrecoverable trap (no cleanup guarantee, never unwinds Rust frames).
    Trap {
        /// Structured reason for diagnostics / Cranelift trap code.
        reason: TrapReason,
    },
    /// Statically unreachable point (e.g. after matching empty `Never`).
    Unreachable,
    /// Three-way function or runtime call with explicit `ok`, `err`, and `cancel` edges.
    ///
    /// - `dest` is initialized ONLY on the `ok` edge.
    /// - Consumed `Move` arguments transfer ownership on entry (across all edges).
    /// - When `commits_grant` is `true` (e.g. mutex/semaphore acquisition inside
    ///   `scoped(acquire:)`), the `ok` edge carries a committed grant that MUST
    ///   be adopted by `ArmExitAction` before any `PollCheck` or exit (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`; historical design archive: `book/plan.md`).
    Call {
        /// Call target.
        callee: MirCallee,
        /// Flat call arguments evaluated left-to-right.
        args: Vec<Operand>,
        /// Destination place initialized on the `ok` edge (`None` for void/ignored).
        dest: Option<Place>,
        /// Success continuation block.
        ok: BlockId,
        /// Optional error continuation block (`CallStatus::Err`).
        err: Option<BlockId>,
        /// Optional cancellation continuation block (`CallStatus::Cancel`).
        cancel: Option<BlockId>,
        /// `true` if a normal return from this call commits an acquisition grant
        /// that must be armed with `ArmExitAction` before any cancellation poll.
        commits_grant: bool,
    },
}

impl TerminatorKind {
    /// Returns all outgoing successor [`BlockId`]s of this terminator.
    pub fn successors(&self) -> Vec<BlockId> {
        match self {
            Self::Goto(bb) => vec![*bb],
            Self::SwitchInt {
                targets, otherwise, ..
            } => {
                let mut succs: Vec<BlockId> = targets.iter().map(|(_, bb)| *bb).collect();
                succs.push(*otherwise);
                succs
            }
            Self::Call {
                ok, err, cancel, ..
            } => {
                let mut succs = vec![*ok];
                if let Some(e) = err {
                    succs.push(*e);
                }
                if let Some(c) = cancel {
                    succs.push(*c);
                }
                succs
            }
            Self::Return
            | Self::PropagateError { .. }
            | Self::PropagateCancel
            | Self::Trap { .. }
            | Self::Unreachable => Vec::new(),
        }
    }

    /// Visits every [`Operand`] read by this terminator immutably.
    pub fn for_each_operand(&self, mut f: impl FnMut(&Operand)) {
        match self {
            Self::SwitchInt { discr, .. } => f(discr),
            Self::PropagateError { error: Some(op) } => f(op),
            Self::Call { args, .. } => {
                for arg in args {
                    f(arg);
                }
            }
            Self::Goto(_)
            | Self::Return
            | Self::PropagateError { error: None }
            | Self::PropagateCancel
            | Self::Trap { .. }
            | Self::Unreachable => {}
        }
    }

    /// Visits every [`Operand`] read by this terminator mutably.
    pub fn for_each_operand_mut(&mut self, mut f: impl FnMut(&mut Operand)) {
        match self {
            Self::SwitchInt { discr, .. } => f(discr),
            Self::PropagateError { error: Some(op) } => f(op),
            Self::Call { args, .. } => {
                for arg in args {
                    f(arg);
                }
            }
            Self::Goto(_)
            | Self::Return
            | Self::PropagateError { error: None }
            | Self::PropagateCancel
            | Self::Trap { .. }
            | Self::Unreachable => {}
        }
    }
}

/// A MIR terminator paired with its source [`Span`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terminator {
    /// Terminator control-flow operation.
    pub kind: TerminatorKind,
    /// Source location for diagnostics and verification reports.
    pub span: Span,
}

impl Terminator {
    /// Creates a terminator with an explicit source span.
    pub const fn new(kind: TerminatorKind, span: Span) -> Self {
        Self { kind, span }
    }

    /// Creates a terminator with [`Span::DUMMY`].
    pub const fn dummy(kind: TerminatorKind) -> Self {
        Self {
            kind,
            span: Span::DUMMY,
        }
    }
}
