//! Basic-block terminators, callees, and trap reasons.

use std::borrow::Cow;

use finch_abi::{symbols, traps};
use finch_diagnostics::Span;

use crate::ir::MirModule;
use crate::ir::func::{HandoffArg, HandoffMeta, HandoffMode, MirFunction};
use crate::ir::place::{MirConst, Operand, Place};
use crate::ir::types::{BlockId, FuncId, WitnessTableId};

/// Target of a [`TerminatorKind::Call`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MirCallee {
    /// Direct static call to a MIR function in the current module.
    Direct(FuncId),
    /// Indirect trait dispatch through a static [`WitnessTableDef`](crate::ir::WitnessTableDef) slot.
    Witness {
        /// Witness table index for this statically known implementation.
        table: WitnessTableId,
        /// Method slot index inside the witness table.
        slot: usize,
    },
    /// Indirect dispatch through the first argument's existential box.
    DynamicWitness {
        /// Selected requirement, checked independently of the slot.
        requirement: u32,
        /// Absolute method slot across all bounds in declaration order.
        slot: usize,
    },
    /// Call to a canonical `finch-rt` C ABI symbol (`finch_abi::symbols::RT_*`).
    Runtime(String),
    /// A trusted private declaration with a compiler-owned ABI contract.
    Builtin(finch_abi::builtins::BuiltinId),
    /// Call to a generated C/Rust FFI wrapper symbol via the native stack bridge.
    Foreign(String),
    /// Indirect call through a capturing closure place.
    Closure(Place),
    /// Indirect call through a non-capturing function pointer place.
    FnPtr(Place),
}

/// Which arguments the runtime takes across a task boundary.
#[derive(Clone, Copy)]
pub(crate) enum Publication {
    /// A channel can receive shared values or a private graph by transfer.
    Channel,
    /// A factory or request closure follows the borrowed handles.
    Service { callback: usize },
    /// A closure, or a constant thunk followed by its captures.
    Spawn,
}

impl Publication {
    /// Position of the payload in a direct source method call.
    pub(crate) fn payload(self) -> usize {
        match self {
            Self::Channel | Self::Spawn => 1,
            Self::Service { callback } => callback,
        }
    }

    pub(crate) fn contains(self, index: usize) -> bool {
        index == self.payload() || (matches!(self, Self::Spawn) && index > self.payload())
    }

    /// The thunk in a `par let` spawn is the only variadic form.
    pub(crate) fn accepts(self, args: &[Operand]) -> bool {
        args.len() == self.payload() + 1
            || (matches!(self, Self::Spawn)
                && matches!(args, [_, Operand::Const(MirConst::FnPtr(_)), ..]))
    }

    /// Spawn and service calls accept a checked callback at this position.
    /// A thunk's captures have independent handoff modes.
    pub(crate) fn is_callback(self, index: usize) -> bool {
        !matches!(self, Self::Channel) && index == self.payload()
    }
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

    /// Runtime effects are independent of a call's explicit cancellation edge.
    /// Resolve private builtins by declaration identity, never by spelling.
    pub fn may_block_or_suspend(&self) -> bool {
        match self {
            Self::Runtime(name) => symbols::lookup_runtime_symbol(name).is_some_and(|s| s.parks),
            Self::Builtin(id) => id.declaration().effects.may_block_or_suspend(),
            Self::Direct(_)
            | Self::Witness { .. }
            | Self::DynamicWitness { .. }
            | Self::Foreign(_)
            | Self::Closure(_)
            | Self::FnPtr(_) => false,
        }
    }

    /// A service factory follows both scope and client. Other operations
    /// borrow only the receiver before their payload.
    pub(crate) fn publication(&self) -> Option<Publication> {
        match self.runtime_name()? {
            symbols::RT_SCOPE_SPAWN | symbols::RT_TEST_AFTERWARDS => Some(Publication::Spawn),
            symbols::RT_CHANNEL_SEND => Some(Publication::Channel),
            symbols::RT_SERVICE_CALL => Some(Publication::Service { callback: 1 }),
            symbols::RT_SERVICE_SERVE => Some(Publication::Service { callback: 2 }),
            _ => None,
        }
    }

    /// Does the runtime give an argument to another task?
    pub fn is_cross_task_publication(&self) -> bool {
        self.publication().is_some()
    }

    /// Preserve ownership decisions made before ARC rewrote last uses.
    /// For raw MIR without metadata, lowering and verification must agree
    /// on which operands actually cross the task boundary.
    pub(crate) fn handoff_args<'a>(
        &self,
        module: &MirModule,
        func: &MirFunction,
        operands: &[Operand],
        explicit: Option<&'a HandoffMeta>,
    ) -> Cow<'a, [HandoffArg]> {
        if let Some(site) = explicit {
            return Cow::Borrowed(&site.args);
        }
        let Some(publication) = self.publication() else {
            return Cow::Borrowed(&[]);
        };
        let mut inferred = Vec::new();
        for (arg_index, operand) in operands.iter().enumerate() {
            if !publication.contains(arg_index) {
                continue;
            }
            let mode = match operand {
                // An ARC literal (for example, a string captured by a raw
                // thunk) creates a fresh claim. The thunk pointer itself
                // needs no ARC and is filtered out below.
                Operand::Move(_) | Operand::Const(_) => HandoffMode::Transfer,
                Operand::Copy(_) => HandoffMode::ShareCopy,
            };
            if module
                .operand_ty(func, operand)
                .is_some_and(|ty| ty.needs_arc(module))
            {
                inferred.push(HandoffArg {
                    arg_index,
                    mode,
                    aliases: Vec::new(),
                    relies_on_drain: false,
                });
            }
        }
        Cow::Owned(inferred)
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    /// `value!` found `nil`.
    ForceUnwrapNil,
    /// A checked integer conversion would lose bits.
    ConversionOutOfRange,
    /// A closure that consumes its captures was called a second time.
    ConsumedClosure,
    /// A call was cancelled while the field that it changes had no value.
    EmptyField,
}

impl TrapReason {
    /// The reason as the trap table records it. [`traps::message`] gives its
    /// text, for native programs and for the interpreter.
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Self::IntegerOverflow => traps::OVERFLOW,
            Self::DivisionByZero => traps::DIVISION_BY_ZERO,
            Self::IndexOutOfBounds => traps::INDEX,
            Self::InvalidCallStatus => traps::CALL_STATUS,
            Self::AssertionFailed => traps::ASSERTION,
            Self::PreconditionFailed => traps::PRECONDITION,
            Self::Unreachable => traps::UNREACHABLE,
            Self::ForceUnwrapNil => traps::NIL,
            Self::ConversionOutOfRange => traps::CONVERSION,
            Self::ConsumedClosure => traps::CONSUMED,
            Self::EmptyField => traps::EMPTY_FIELD,
        }
    }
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
        /// Describes publication of this call's arguments. Kept with the call
        /// across block splits. Ordinary calls need no allocation.
        handoff: Option<Box<HandoffMeta>>,
    },
}

impl TerminatorKind {
    /// A call that cannot fail or stop and has no result.
    pub fn call(callee: MirCallee, args: Vec<Operand>, ok: BlockId) -> Self {
        Self::Call {
            callee,
            args,
            dest: None,
            ok,
            err: None,
            cancel: None,
            commits_grant: false,
            handoff: None,
        }
    }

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
}

/// Visit the operands and places of a terminator.
macro_rules! terminator_visitors {
    ($operands:ident, $places:ident, $place:ident $(, $mut:tt)?) => {
        /// Every operand that the terminator reads.
        pub fn $operands<'a>(&'a $($mut)? self, mut f: impl FnMut(&'a $($mut)? Operand)) {
            match self {
                Self::SwitchInt { discr: op, .. } | Self::PropagateError { error: Some(op) } => {
                    f(op);
                }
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

        /// Every place of an operand, a call's destination and its callee.
        pub fn $places<'a>(&'a $($mut)? self, mut f: impl FnMut(&'a $($mut)? Place)) {
            if let Self::Call { callee, args, dest, .. } = self {
                for arg in args {
                    if let Some(p) = arg.$place() {
                        f(p);
                    }
                }
                if let Some(p) = dest {
                    f(p);
                }
                if let MirCallee::Closure(p) | MirCallee::FnPtr(p) = callee {
                    f(p);
                }
            } else {
                self.$operands(|op| {
                    if let Some(p) = op.$place() {
                        f(p);
                    }
                });
            }
        }
    };
}

impl TerminatorKind {
    terminator_visitors!(for_each_operand, for_each_place, place);
    terminator_visitors!(for_each_operand_mut, for_each_place_mut, place_mut, mut);

    /// Returns `true` if executing this terminator calls a function.
    pub fn does_work(&self) -> bool {
        matches!(self, Self::Call { .. })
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

    /// Continues in `target`.
    pub const fn goto(target: BlockId, span: Span) -> Self {
        Self::new(TerminatorKind::Goto(target), span)
    }

    /// Creates a terminator with [`Span::DUMMY`].
    pub const fn dummy(kind: TerminatorKind) -> Self {
        Self {
            kind,
            span: Span::DUMMY,
        }
    }
}
