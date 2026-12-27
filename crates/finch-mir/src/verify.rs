//! Formal dataflow MIR verifier (`guide/src/isolation-and-sending.md`,
//! `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`,
//! `guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`;
//! internal verifier invariants in historical design archive `book/mir.md`,
//! `book/memory.md`, `book/handoff.md`, `book/plan.md`).
//!
//! Runs structural and forward abstract-interpretation checks over the CFG
//! before Cranelift lowering, rejecting:
//! - Closure entries, arguments and call edges with incompatible calling conventions.
//! - A type that is marked as `Send` and holds something that is not.
//! - A call that writes its result into a slot with an incompatible type.
//! - Uninitialized or post-move reads (`Use`, `Copy`, `Move`, `RcInc`, `RcDec`).
//! - Live owned ARC slots leaked at `Return`, `PropagateError`, `PropagateCancel`,
//!   or discarded by `StorageDead`.
//! - Unconsumed armed `ExitAction`s, double-arming, or double-consumption.
//! - Undrained runtime child scopes (`rt_scope_begin` without `rt_scope_drain`).
//! - Scheduler calls that discard cancellation or continue down the success edge.
//! - A borrowed local that is read after its holder gave the value up, or that
//!   stores, moves or releases a claim that it does not have.
//! - `PollCheck`, parking calls, or exits placed between a `commits_grant: true`
//!   acquisition call and `ArmExitAction` (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`; historical design archive: `book/plan.md`).
//! - Displaced `RcDec` executed before destination writes complete
//!   (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`; historical design archive: `book/memory.md#what-cleanup-sees-during-assignment`).
//! - Missing `FlushSuspects` before cross-task publication of a `reaches_cycle`
//!   or `relies_on_drain` payload, candidate-producing `RcDec` after
//!   `FlushSuspects`, or live sender-side aliases at handoff (`guide/src/isolation-and-sending.md#exclusive-ownership-transfer-with-sending`; historical design archive: `book/handoff.md`).

mod borrows;
mod closures;
mod ends;
mod flow;
pub(crate) mod grants;
mod quiet;
mod sharing;
mod state;
mod storage;
mod structure;
mod taken;

use std::fmt;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::ir::{
    BlockId, ExitActionId, LocalId, MirFunction, MirModule, MirType, Place, Statement,
    StatementKind,
};
use crate::passes::handoff::Promotion;

pub(crate) use storage::check_storage_borrows;

/// Specific MIR invariant violated during verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyErrorKind {
    /// Structural CFG, ID, or type-layout mismatch.
    InvalidStructure(String),
    /// Read, retain, or release of an uninitialized or conditionally initialized local.
    UninitializedRead {
        /// Offending local slot.
        local: LocalId,
    },
    /// Read, move, retain, or release of a local whose value was already moved out.
    PostMoveUse {
        /// Offending local slot.
        local: LocalId,
    },
    /// Owned ARC local still live at function exit or `StorageDead`.
    LeakedArcLocal {
        /// Leaked local slot.
        local: LocalId,
    },
    /// Function returned normally with a non-`Void` return slot `_0` uninitialized.
    UninitializedReturnSlot,
    /// Function exited while a `scoped` `onExit` action was still armed.
    UnconsumedExitAction {
        /// Unconsumed action ID.
        action: ExitActionId,
    },
    /// `ArmExitAction` executed for an action that is already armed on an incoming path.
    DoubleArmExitAction {
        /// Already-armed action ID.
        action: ExitActionId,
    },
    /// `ConsumeExitAction` executed when the action is not definitely armed.
    ConsumeUnarmedExitAction {
        /// Unarmed action ID.
        action: ExitActionId,
    },
    /// Function exited while a runtime child scope (`rt_scope_begin`) remained undrained.
    UndrainedChildScope {
        /// Scope handle local that was never drained.
        scope_local: LocalId,
    },
    /// `PollCheck`, parking/cancellable call, or exit occurred between a
    /// `commits_grant: true` call and `ArmExitAction`.
    PollBeforeArmingGrant {
        /// Block containing the `commits_grant: true` acquisition call.
        grant_block: BlockId,
    },
    /// Displaced `RcDec` executed before destination write(s) completed
    /// (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`; historical design archive: `book/memory.md#what-cleanup-sees-during-assignment`).
    DisplacedRcDecBeforeWriteComplete {
        /// Destination place whose write had not finished when `RcDec` ran.
        place: Place,
    },
    /// Cross-task publication of a `reaches_cycle` or `relies_on_drain` payload
    /// lacks a dominating `FlushSuspects`.
    MissingFlushSuspects {
        /// Argument index in `Call::args`.
        arg_index: usize,
    },
    /// Candidate-producing `RcDec { cyclic: true }` or `PollCheck` intervened
    /// after `FlushSuspects` and before the consuming publication call.
    EffectAfterFlushSuspects,
    /// A sender-side alias of a transferred (`sending`) argument is still live
    /// at the cross-task publication call.
    LiveAliasAtHandoff {
        /// Still-live sender alias local.
        alias: LocalId,
    },
    /// Function exited with cancellation masking still active (`SetCancelMask(true)`).
    UnbalancedCancelMask,
    /// A borrowed mutex or counter escaped or lost its owner.
    InvalidStorageBorrow { local: LocalId },
    /// A local reads a value without a claim, and nothing is certain to keep
    /// the value alive. Or it gave away a claim that it does not have.
    InvalidBorrow { local: LocalId },
    /// A part of a local is read, although a `Take` emptied it on some path.
    /// The program would lose data and nothing would report it.
    ReadAfterTake {
        /// The part that is empty.
        place: Place,
    },
}

impl VerifyErrorKind {
    /// Stable diagnostic code (`MIR001`..`MIR018`).
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidStructure(_) => "MIR001",
            Self::UninitializedRead { .. } => "MIR002",
            Self::PostMoveUse { .. } => "MIR003",
            Self::LeakedArcLocal { .. } => "MIR004",
            Self::UninitializedReturnSlot => "MIR005",
            Self::UnconsumedExitAction { .. } => "MIR006",
            Self::DoubleArmExitAction { .. } => "MIR007",
            Self::ConsumeUnarmedExitAction { .. } => "MIR008",
            Self::UndrainedChildScope { .. } => "MIR009",
            Self::PollBeforeArmingGrant { .. } => "MIR010",
            Self::DisplacedRcDecBeforeWriteComplete { .. } => "MIR011",
            Self::MissingFlushSuspects { .. } => "MIR012",
            Self::EffectAfterFlushSuspects => "MIR013",
            Self::LiveAliasAtHandoff { .. } => "MIR014",
            Self::UnbalancedCancelMask => "MIR015",
            Self::InvalidStorageBorrow { .. } => "MIR016",
            Self::InvalidBorrow { .. } => "MIR017",
            Self::ReadAfterTake { .. } => "MIR018",
        }
    }
}

/// Structured MIR verification error with block location and source span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyError {
    /// Function symbol where verification failed.
    pub function: String,
    /// Basic block where the violation was observed.
    pub block: BlockId,
    /// Statement index inside `block` (`None` if terminator or function-level).
    pub stmt_index: Option<usize>,
    /// Violation kind.
    pub kind: VerifyErrorKind,
    /// Source span for diagnostics.
    pub span: Span,
    /// Human-readable explanation.
    pub message: String,
}

impl VerifyError {
    /// Converts this verification error into a [`Diagnostic`].
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut diag = Diagnostic::error(format!(
            "MIR verification failed in `{}` at {}: {}",
            self.function, self.block, self.message
        ))
        .with_code(self.kind.code());
        if !self.span.is_dummy() {
            diag = diag.with_primary_label(self.span, self.message.clone());
        }
        diag
    }
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}] {} ({}",
            self.kind.code(),
            self.function,
            self.block
        )?;
        if let Some(idx) = self.stmt_index {
            write!(f, " stmt #{idx}")?;
        }
        write!(f, "): {}", self.message)
    }
}

impl std::error::Error for VerifyError {}

/// Collects what a check finds, together with where it is looking.
struct Reporter<'a> {
    function: &'a str,
    block: BlockId,
    statement: Option<usize>,
    span: Span,
    errors: Vec<VerifyError>,
}

impl<'a> Reporter<'a> {
    fn new(function: &'a str, span: Span) -> Self {
        Self {
            function,
            block: BlockId::ENTRY,
            statement: None,
            span,
            errors: Vec::new(),
        }
    }

    fn at(&mut self, block: BlockId, statement: Option<usize>, span: Span) {
        (self.block, self.statement, self.span) = (block, statement, span);
    }

    fn error(&mut self, kind: VerifyErrorKind, message: impl Into<String>) {
        self.errors.push(VerifyError {
            function: self.function.to_owned(),
            block: self.block,
            stmt_index: self.statement,
            kind,
            span: self.span,
            message: message.into(),
        });
    }

    fn invalid(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.error(VerifyErrorKind::InvalidStructure(message.clone()), message);
    }

    fn finish(self) -> Result<(), Vec<VerifyError>> {
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(self.errors)
        }
    }
}

/// Verifies every function in `module`, returning all verification errors found.
pub fn verify_module(module: &MirModule) -> Result<(), Vec<VerifyError>> {
    let mut report = Reporter::new(&module.name, Span::DUMMY);
    if let Some(entry) = module.entry_fn
        && module.function(entry).map(|f| f.id) != Some(entry)
    {
        report.invalid("process entry point does not reference a function in this module");
    }
    sharing::check(module, &mut report);
    borrows::check_entries(module, &mut report);
    borrows::check_stops(module, &mut report);
    for func in &module.functions {
        if let Err(errors) = verify_function(module, func) {
            report.errors.extend(errors);
        }
    }
    report.finish()
}

/// Verifies a single [`MirFunction`] against `module` and emits any failures into `bag`.
pub fn verify_function_diagnostics(
    module: &MirModule,
    func: &MirFunction,
    bag: &mut DiagnosticBag,
) -> bool {
    match verify_function(module, func) {
        Ok(()) => true,
        Err(errs) => {
            for e in errs {
                bag.emit(e.to_diagnostic());
            }
            false
        }
    }
}

/// Verifies structural and dataflow invariants for a single [`MirFunction`].
pub fn verify_function(module: &MirModule, func: &MirFunction) -> Result<(), Vec<VerifyError>> {
    let mut report = Reporter::new(&func.symbol, func.span);
    structure::check(module, func, &mut report);
    report.errors.extend(check_storage_borrows(module, func));
    if report.errors.is_empty() {
        flow::check(module, func, &mut report);
        borrows::check(module, func, &mut report);
        taken::check(module, func, &mut report);
        ends::check_ends(module, func, &mut report);
    }
    report.finish()
}

/// A closure can drop its Send guarantee. A boxed value can drop that or trailing bounds without
/// changing its slot layout. Other conversions must explicitly box again.
pub(crate) fn compatible_value(expected: &MirType, actual: &MirType) -> bool {
    match (expected, actual) {
        (
            MirType::Existential { traits, is_send },
            MirType::Existential {
                traits: source,
                is_send: send,
            },
        ) => (!is_send || *send) && source.starts_with(traits),
        (
            MirType::Closure {
                abi,
                params,
                ret,
                is_send,
            },
            MirType::Closure {
                abi: source_abi,
                params: source_params,
                ret: source_ret,
                is_send: send,
            },
        ) => {
            (!is_send || *send) && abi == source_abi && params == source_params && ret == source_ret
        }
        _ => expected == actual,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
enum SlotState {
    Uninit,
    Moved,
    Init,
    MaybeInit,
}

#[cfg(any(kani, test))]
mod slot_contracts;

impl SlotState {
    /// A slot is readable only if every path initialized it. Even a single
    /// initialized path leaves a possible ARC obligation. With no live claim,
    /// a move on either path takes precedence over an uninitialized diagnostic.
    #[cfg_attr(kani, kani::ensures(|result| slot_contracts::valid(self, other, *result)))]
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Uninit, Self::Uninit) => Self::Uninit,
            (Self::Moved, Self::Moved)
            | (Self::Uninit, Self::Moved)
            | (Self::Moved, Self::Uninit) => Self::Moved,
            (Self::Init, Self::Init) => Self::Init,
            _ => Self::MaybeInit,
        }
    }

    const fn is_live(self) -> bool {
        matches!(self, Self::Init | Self::MaybeInit)
    }
}

/// Update every local before asking the worklist to revisit this block.
/// Both predecessors describe the same function's local table.
fn join_slots(slots: &mut [SlotState], incoming: &[SlotState]) -> bool {
    let mut changed = false;
    for (slot, &inc) in slots.iter_mut().zip(incoming) {
        let next = slot.join(inc);
        if next != *slot {
            *slot = next;
            changed = true;
        }
    }
    changed
}

fn promotion(stmt: &Statement) -> Option<(&Place, Promotion)> {
    match &stmt.kind {
        StatementKind::MakeShared(place) => Some((place, Promotion::Whole)),
        StatementKind::MakeSharedLeaves(place) => Some((place, Promotion::Leaves)),
        _ => None,
    }
}

/// Scan backwards through the final group of promotions. A collector drain,
/// release or write can invalidate an earlier promotion's guarantee.
pub(crate) fn valid_promotion<'a>(
    reversed: impl Iterator<Item = Option<(&'a Place, Promotion)>>,
    target: Option<&Place>,
    expected: Option<Promotion>,
) -> bool {
    let mut found = false;
    for item in reversed {
        let Some((place, kind)) = item else { break };
        if target == Some(place) {
            if Some(kind) != expected {
                // A leaf promotion cannot undo an earlier root promotion.
                return false;
            }
            found = true;
        }
    }
    found == expected.is_some()
}
