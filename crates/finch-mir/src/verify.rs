//! Formal dataflow MIR verifier (`guide/src/isolation-and-sending.md`,
//! `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`,
//! `guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`;
//! internal verifier invariants in historical design archive `book/mir.md`,
//! `book/memory.md`, `book/handoff.md`, `book/plan.md`).
//!
//! Runs structural and forward abstract-interpretation checks over the CFG
//! before Cranelift lowering, rejecting:
//! - Uninitialized or post-move reads (`Use`, `Copy`, `Move`, `RcInc`, `RcDec`).
//! - Live owned ARC slots leaked at `Return`, `PropagateError`, `PropagateCancel`,
//!   or discarded by `StorageDead`.
//! - Unconsumed armed `ExitAction`s, double-arming, or double-consumption.
//! - Undrained runtime child scopes (`rt_scope_begin` without `rt_scope_drain`).
//! - `PollCheck`, parking calls, or exits placed between a `commits_grant: true`
//!   acquisition call and `ArmExitAction` (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`; historical design archive: `book/plan.md`).
//! - Displaced `RcDec` executed before destination writes complete
//!   (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`; historical design archive: `book/memory.md#what-cleanup-sees-during-assignment`).
//! - Missing `FlushSuspects` before cross-task publication of a `reaches_cycle`
//!   or `relies_on_drain` payload, candidate-producing `RcDec` after
//!   `FlushSuspects`, or live sender-side aliases at handoff (`guide/src/isolation-and-sending.md#exclusive-ownership-transfer-with-sending`; historical design archive: `book/handoff.md`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use finch_abi::symbols;
use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::ir::{
    BlockId, ExitActionId, LocalId, LocalKind, MirCallee, MirFunction, MirModule, Operand, Place,
    Projection, Rvalue, Statement, StatementKind, Terminator, TerminatorKind,
};
use crate::pretty::format_place;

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
}

impl VerifyErrorKind {
    /// Stable diagnostic code (`MIR001`..`MIR015`).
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

/// Verifies every function in `module`, returning all verification errors found.
pub fn verify_module(module: &MirModule) -> Result<(), Vec<VerifyError>> {
    let mut errors = Vec::new();
    for func in &module.functions {
        if let Err(mut fn_errors) = verify_function(module, func) {
            errors.append(&mut fn_errors);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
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
    let mut errors = Vec::new();
    check_structure(module, func, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }

    run_dataflow_verification(module, func, &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

// ---------------------------------------------------------------------------
// Structural Verification
// ---------------------------------------------------------------------------

fn check_structure(module: &MirModule, func: &MirFunction, errors: &mut Vec<VerifyError>) {
    let push_struct_err = |errors: &mut Vec<VerifyError>,
                           block: BlockId,
                           stmt: Option<usize>,
                           span: Span,
                           msg: String| {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block,
            stmt_index: stmt,
            kind: VerifyErrorKind::InvalidStructure(msg.clone()),
            span,
            message: msg,
        });
    };

    if func.locals.is_empty() {
        push_struct_err(
            errors,
            BlockId::ENTRY,
            None,
            func.span,
            "function is missing reserved return slot `_0`".to_owned(),
        );
        return;
    }

    if func.locals[0].kind != LocalKind::Return {
        push_struct_err(
            errors,
            BlockId::ENTRY,
            None,
            func.locals[0].span,
            "local `_0` must have `LocalKind::Return`".to_owned(),
        );
    }

    if func.locals[0].ty != func.return_ty {
        push_struct_err(
            errors,
            BlockId::ENTRY,
            None,
            func.locals[0].span,
            "local `_0` type does not match `MirFunction::return_ty`".to_owned(),
        );
    }

    if func.blocks.is_empty() {
        push_struct_err(
            errors,
            BlockId::ENTRY,
            None,
            func.span,
            "function has no entry basic block `bb0`".to_owned(),
        );
        return;
    }

    if func.scopes.is_empty() {
        push_struct_err(
            errors,
            BlockId::ENTRY,
            None,
            func.span,
            "function has no root scope `scope#0`".to_owned(),
        );
    }

    for &param_id in &func.params {
        if param_id.index() >= func.locals.len() || param_id == LocalId::RETURN_PLACE {
            push_struct_err(
                errors,
                BlockId::ENTRY,
                None,
                func.span,
                format!("invalid parameter local {param_id}"),
            );
        }
    }

    let check_place = |place: &Place,
                       bb: BlockId,
                       stmt_idx: Option<usize>,
                       span: Span,
                       errors: &mut Vec<VerifyError>| {
        if place.local.index() >= func.locals.len() {
            push_struct_err(
                errors,
                bb,
                stmt_idx,
                span,
                format!("out-of-bounds local {} in place", place.local),
            );
            return;
        }
        for proj in &place.projections {
            if let Projection::Index(idx_local) = proj
                && idx_local.index() >= func.locals.len()
            {
                push_struct_err(
                    errors,
                    bb,
                    stmt_idx,
                    span,
                    format!("out-of-bounds index local {idx_local}"),
                );
            }
        }
        if module.place_ty(func, place).is_none() {
            push_struct_err(
                errors,
                bb,
                stmt_idx,
                span,
                format!("invalid projection on place `{}`", format_place(place)),
            );
        }
    };

    for (b_idx, block) in func.blocks.iter().enumerate() {
        let bb = BlockId::new(b_idx as u32);
        if block.id != bb {
            push_struct_err(
                errors,
                bb,
                None,
                func.span,
                format!("block at index {b_idx} has mismatched id {}", block.id),
            );
        }

        for (s_idx, stmt) in block.statements.iter().enumerate() {
            match &stmt.kind {
                StatementKind::Assign { dest, value } => {
                    check_place(dest, bb, Some(s_idx), stmt.span, errors);
                    value.for_each_operand(|op| {
                        if let Some(p) = op.place() {
                            check_place(p, bb, Some(s_idx), stmt.span, errors);
                        }
                    });
                    match value {
                        Rvalue::Discriminant(p) | Rvalue::IsUnique(p) | Rvalue::WeakLoad(p) => {
                            check_place(p, bb, Some(s_idx), stmt.span, errors);
                        }
                        Rvalue::AllocClass { class_id, .. }
                            if module.class_def(*class_id).is_none() =>
                        {
                            push_struct_err(
                                errors,
                                bb,
                                Some(s_idx),
                                stmt.span,
                                format!("unknown class id {class_id}"),
                            );
                        }
                        Rvalue::BoxExistential { witness, .. }
                            if module.witness_table(*witness).is_none() =>
                        {
                            push_struct_err(
                                errors,
                                bb,
                                Some(s_idx),
                                stmt.span,
                                format!("unknown witness table id {witness}"),
                            );
                        }
                        _ => {}
                    }
                }
                StatementKind::WeakStore { dest, value } => {
                    check_place(dest, bb, Some(s_idx), stmt.span, errors);
                    if let Some(p) = value.place() {
                        check_place(p, bb, Some(s_idx), stmt.span, errors);
                    }
                }
                StatementKind::WeakClear(p)
                | StatementKind::RcInc(p)
                | StatementKind::RcDec { place: p, .. }
                | StatementKind::MakeShared(p)
                | StatementKind::MakeSharedLeaves(p) => {
                    check_place(p, bb, Some(s_idx), stmt.span, errors);
                }
                StatementKind::ArmExitAction(id) | StatementKind::ConsumeExitAction(id) => {
                    if id.index() >= func.exit_actions.len() {
                        push_struct_err(
                            errors,
                            bb,
                            Some(s_idx),
                            stmt.span,
                            format!("out-of-bounds exit action {id}"),
                        );
                    }
                }
                StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
                    if local.index() >= func.locals.len() {
                        push_struct_err(
                            errors,
                            bb,
                            Some(s_idx),
                            stmt.span,
                            format!("out-of-bounds local {local}"),
                        );
                    }
                }
                StatementKind::FlushSuspects
                | StatementKind::SetCancelMask(_)
                | StatementKind::PollCheck => {}
            }
        }

        match &block.terminator {
            None => {
                push_struct_err(
                    errors,
                    bb,
                    None,
                    func.span,
                    format!("basic block {bb} is missing a terminator"),
                );
            }
            Some(term) => {
                for succ in term.kind.successors() {
                    if succ.index() >= func.blocks.len() {
                        push_struct_err(
                            errors,
                            bb,
                            None,
                            term.span,
                            format!("terminator targets out-of-bounds block {succ}"),
                        );
                    }
                }
                term.kind.for_each_operand(|op| {
                    if let Some(p) = op.place() {
                        check_place(p, bb, None, term.span, errors);
                    }
                });
                if let TerminatorKind::Call {
                    dest: Some(p),
                    callee,
                    ..
                } = &term.kind
                {
                    check_place(p, bb, None, term.span, errors);
                    if let MirCallee::Closure(cp) | MirCallee::FnPtr(cp) = callee {
                        check_place(cp, bb, None, term.span, errors);
                    }
                } else if let TerminatorKind::Call { callee, .. } = &term.kind
                    && let MirCallee::Closure(cp) | MirCallee::FnPtr(cp) = callee
                {
                    check_place(cp, bb, None, term.span, errors);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Forward Dataflow Lattice & Abstract Interpretation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Uninit,
    Moved,
    Init,
    MaybeInit,
}

impl SlotState {
    /// Monotone join over the finite lattice:
    /// `Uninit < Moved < MaybeInit`, `Uninit < Init < MaybeInit`.
    const fn join(self, other: Self) -> Self {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArmState {
    Unarmed,
    Armed,
    MaybeArmed,
}

impl ArmState {
    const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unarmed, Self::Unarmed) => Self::Unarmed,
            (Self::Armed, Self::Armed) => Self::Armed,
            _ => Self::MaybeArmed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushState {
    /// `FlushSuspects` ran on every incoming path with no subsequent suspect-producing effect.
    Clean,
    /// At least one incoming path has not executed `FlushSuspects`.
    NotFlushed,
    /// `FlushSuspects` ran, then a candidate-producing `RcDec` / `PollCheck` intervened.
    DirtyAfterFlush,
}

impl FlushState {
    /// Monotone join: `Clean < NotFlushed < DirtyAfterFlush`.
    const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Clean, Self::Clean) => Self::Clean,
            (Self::DirtyAfterFlush, _) | (_, Self::DirtyAfterFlush) => Self::DirtyAfterFlush,
            _ => Self::NotFlushed,
        }
    }
}

/// Abstract state at a CFG point.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BlockState {
    slots: Vec<SlotState>,
    /// `DropFlag` locals currently synchronized with their `tracked` local
    /// (`flag == true <=> tracked == Init`).
    synced_flags: BTreeSet<LocalId>,
    /// `DropFlag`s awaiting `flag = true` or `flag = false` immediately after tracked update.
    pending_flag_true: BTreeSet<LocalId>,
    pending_flag_false: BTreeSet<LocalId>,
    /// `DropFlag`s cleared to `false` immediately before a block terminator (`Call`)
    /// that moves the tracked local on entry (resynchronized by `apply_operand_move`).
    pre_cleared_flags: BTreeSet<LocalId>,
    armed_actions: Vec<ArmState>,
    active_scopes: BTreeSet<LocalId>,
    pending_grant: Option<BlockId>,
    flush_state: FlushState,
    cancel_masked: bool,
    /// Maps a temporary local holding a displaced old claim back to the place it came from,
    /// until that place is overwritten.
    displaced_from: BTreeMap<LocalId, BTreeSet<Place>>,
}

impl BlockState {
    fn entry(func: &MirFunction) -> Self {
        let mut slots = vec![SlotState::Uninit; func.locals.len()];
        for &param in &func.params {
            slots[param.index()] = SlotState::Init;
        }
        Self {
            slots,
            synced_flags: BTreeSet::new(),
            pending_flag_true: BTreeSet::new(),
            pending_flag_false: BTreeSet::new(),
            pre_cleared_flags: BTreeSet::new(),
            armed_actions: vec![ArmState::Unarmed; func.exit_actions.len()],
            active_scopes: BTreeSet::new(),
            pending_grant: None,
            flush_state: FlushState::NotFlushed,
            cancel_masked: func.is_exit_action,
            displaced_from: BTreeMap::new(),
        }
    }

    /// Joins `incoming` into `self`. Returns `true` if `self` changed.
    fn join_from(&mut self, incoming: &Self) -> bool {
        let mut changed = false;

        for (slot, &inc) in self.slots.iter_mut().zip(&incoming.slots) {
            let next = slot.join(inc);
            if next != *slot {
                *slot = next;
                changed = true;
            }
        }

        if !self.pre_cleared_flags.is_empty() {
            self.pre_cleared_flags.clear();
            changed = true;
        }
        let next_synced: BTreeSet<LocalId> = self
            .synced_flags
            .intersection(&incoming.synced_flags)
            .copied()
            .collect();
        if next_synced != self.synced_flags {
            self.synced_flags = next_synced;
            changed = true;
        }

        for &f in &incoming.pending_flag_true {
            if self.pending_flag_true.insert(f) {
                changed = true;
            }
        }
        for &f in &incoming.pending_flag_false {
            if self.pending_flag_false.insert(f) {
                changed = true;
            }
        }

        for (arm, &inc) in self.armed_actions.iter_mut().zip(&incoming.armed_actions) {
            let next = arm.join(inc);
            if next != *arm {
                *arm = next;
                changed = true;
            }
        }

        for &sc in &incoming.active_scopes {
            if self.active_scopes.insert(sc) {
                changed = true;
            }
        }

        let next_grant = match (self.pending_grant, incoming.pending_grant) {
            (None, None) => None,
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (Some(a), Some(b)) => Some(a.min(b)),
        };
        if next_grant != self.pending_grant {
            self.pending_grant = next_grant;
            changed = true;
        }

        let next_flush = self.flush_state.join(incoming.flush_state);
        if next_flush != self.flush_state {
            self.flush_state = next_flush;
            changed = true;
        }

        if incoming.cancel_masked && !self.cancel_masked {
            self.cancel_masked = true;
            changed = true;
        }

        for (tmp, places) in &incoming.displaced_from {
            let entry = self.displaced_from.entry(*tmp).or_default();
            for p in places {
                if entry.insert(p.clone()) {
                    changed = true;
                }
            }
        }

        changed
    }
}

fn run_dataflow_verification(
    module: &MirModule,
    func: &MirFunction,
    errors: &mut Vec<VerifyError>,
) {
    // Map tracked local -> list of DropFlag locals tracking it.
    let mut tracked_to_flags: BTreeMap<LocalId, Vec<LocalId>> = BTreeMap::new();
    for (idx, decl) in func.locals.iter().enumerate() {
        if let LocalKind::DropFlag { tracked } = decl.kind {
            tracked_to_flags
                .entry(tracked)
                .or_default()
                .push(LocalId::new(idx as u32));
        }
    }

    let mut entry_states: Vec<Option<BlockState>> = vec![None; func.blocks.len()];
    entry_states[BlockId::ENTRY.index()] = Some(BlockState::entry(func));

    let mut worklist = VecDeque::new();
    worklist.push_back(BlockId::ENTRY);

    // Phase 1: Fixed-point iteration (without recording diagnostics).
    while let Some(bb) = worklist.pop_front() {
        let Some(mut state) = entry_states[bb.index()].clone() else {
            continue;
        };
        let block = &func.blocks[bb.index()];
        let mut dummy_errors = Vec::new();
        let outgoing = transfer_block(
            module,
            func,
            block,
            &tracked_to_flags,
            &mut state,
            &mut dummy_errors,
            false,
        );
        for (succ, succ_state) in outgoing {
            match &mut entry_states[succ.index()] {
                None => {
                    entry_states[succ.index()] = Some(succ_state);
                    worklist.push_back(succ);
                }
                Some(existing) => {
                    if existing.join_from(&succ_state) {
                        worklist.push_back(succ);
                    }
                }
            }
        }
    }

    // Phase 2: Final deterministic diagnostic pass over all reachable blocks.
    for (idx, block) in func.blocks.iter().enumerate() {
        let Some(mut state) = entry_states[idx].clone() else {
            continue;
        };
        let _ = transfer_block(
            module,
            func,
            block,
            &tracked_to_flags,
            &mut state,
            errors,
            true,
        );
    }
}

fn transfer_block(
    module: &MirModule,
    func: &MirFunction,
    block: &crate::ir::BasicBlock,
    tracked_to_flags: &BTreeMap<LocalId, Vec<LocalId>>,
    state: &mut BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) -> Vec<(BlockId, BlockState)> {
    // Intra-block replacement-order tracking:
    // 1. Direct `RcDec(P)` followed by `Assign(P, ...)` in the same block without an
    //    intervening write to `P` (or `StorageDead`) is a release-before-install bug!
    let mut rc_dec_places_in_block: BTreeMap<Place, (usize, Span)> = BTreeMap::new();
    // 2. Partial field writes to a base place `B` (e.g. `B.f0 = ...`): if `RcDec`
    //    releases a claim displaced from `B` (or a sibling field of `B`) before
    //    a subsequent write `B.f1 = ...`, flag interleaved replacement!
    let mut partial_writes_before_rc_dec: Vec<(Place, usize, Span)> = Vec::new();
    let mut rc_dec_displaced_parents: Vec<(Place, usize, Span)> = Vec::new();
    let mut recent_rc_inc_places: BTreeSet<Place> = BTreeSet::new();

    for (s_idx, stmt) in block.statements.iter().enumerate() {
        transfer_statement(
            module,
            func,
            block.id,
            s_idx,
            stmt,
            tracked_to_flags,
            state,
            &mut rc_dec_places_in_block,
            &mut partial_writes_before_rc_dec,
            &mut rc_dec_displaced_parents,
            &mut recent_rc_inc_places,
            errors,
            emit_errors,
        );
    }

    let Some(term) = &block.terminator else {
        return Vec::new();
    };

    transfer_terminator(
        module,
        func,
        block.id,
        term,
        tracked_to_flags,
        state,
        errors,
        emit_errors,
    )
}

#[allow(clippy::too_many_arguments)]
fn transfer_statement(
    module: &MirModule,
    func: &MirFunction,
    bb: BlockId,
    s_idx: usize,
    stmt: &Statement,
    tracked_to_flags: &BTreeMap<LocalId, Vec<LocalId>>,
    state: &mut BlockState,
    rc_dec_places_in_block: &mut BTreeMap<Place, (usize, Span)>,
    partial_writes_before_rc_dec: &mut Vec<(Place, usize, Span)>,
    rc_dec_displaced_parents: &mut Vec<(Place, usize, Span)>,
    recent_rc_inc_places: &mut BTreeSet<Place>,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    match &stmt.kind {
        StatementKind::Assign { dest, value } => {
            // 1. Check all operand reads in RHS before updating destination.
            check_rvalue_reads(
                module,
                func,
                bb,
                s_idx,
                stmt.span,
                value,
                state,
                errors,
                emit_errors,
            );

            // Detect stashing a displaced old claim into a temporary local:
            // `_old = Move(P)` or `_old = Copy(P)` where `P` is a projected/ARC place
            // and `P` was NOT just explicitly retained via `RcInc(P)` for a fresh copy.
            let mut stashed_source: Option<Place> = None;
            if dest.is_local()
                && let Rvalue::Use(Operand::Move(src) | Operand::Copy(src)) = value
            {
                let was_fresh_copy = matches!(value, Rvalue::Use(Operand::Copy(_)))
                    && recent_rc_inc_places.remove(src);
                let src_needs_arc = module
                    .place_ty(func, src)
                    .is_some_and(|ty| ty.needs_arc(module));
                if src_needs_arc && !was_fresh_copy {
                    // Only treat whole-local Move as displacement if the source is an ARC place
                    // that might be overwritten (or any projected place like `screen.state` or
                    // `screen.state.token`).
                    if !src.is_local() || matches!(value, Rvalue::Use(Operand::Move(_))) {
                        stashed_source = Some(src.clone());
                    }
                }
            }
            recent_rc_inc_places.clear();

            // Apply moves in RHS operands.
            apply_rvalue_moves(module, func, value, tracked_to_flags, state);

            // 2. Check base local of projected destination (must be initialized!).
            if !dest.is_local() {
                check_place_base_initialized(
                    func,
                    bb,
                    Some(s_idx),
                    stmt.span,
                    dest,
                    state,
                    errors,
                    emit_errors,
                );
            }

            // 3. Check replacement ordering violations on this write!
            // (a) Direct release-before-install: `RcDec(dest)` ran earlier in this block
            //     and now `dest` is overwritten!
            if let Some(&(dec_idx, dec_span)) = rc_dec_places_in_block.get(dest) {
                if emit_errors {
                    errors.push(VerifyError {
                        function: func.symbol.clone(),
                        block: bb,
                        stmt_index: Some(dec_idx),
                        kind: VerifyErrorKind::DisplacedRcDecBeforeWriteComplete {
                            place: dest.clone(),
                        },
                        span: dec_span,
                        message: format!(
                            "displaced `RcDec({})` executed before destination write completed",
                            format_place(dest)
                        ),
                    });
                }
                rc_dec_places_in_block.remove(dest);
            }

            // (b) Interleaved field writes around `RcDec`:
            // If a prior `RcDec` released a claim whose parent/root overlaps `dest`'s parent,
            // AND we had already written a sibling field of that same parent before the `RcDec`,
            // then `RcDec` ran BETWEEN field writes of a single replacement!
            if let Some(dest_parent) = dest.parent() {
                for (dec_origin, dec_idx, dec_span) in rc_dec_displaced_parents.iter() {
                    let shares_parent = dec_origin == &dest_parent
                        || dec_origin.parent().as_ref() == Some(&dest_parent)
                        || dest_parent.is_prefix_of(dec_origin);
                    let had_sibling_write =
                        partial_writes_before_rc_dec.iter().any(|(w, w_idx, _)| {
                            *w_idx < *dec_idx
                                && w != dest
                                && w.parent().as_ref() == Some(&dest_parent)
                        });
                    if shares_parent && had_sibling_write && emit_errors {
                        errors.push(VerifyError {
                            function: func.symbol.clone(),
                            block: bb,
                            stmt_index: Some(*dec_idx),
                            kind: VerifyErrorKind::DisplacedRcDecBeforeWriteComplete {
                                place: dest_parent.clone(),
                            },
                            span: *dec_span,
                            message: format!(
                                "displaced `RcDec` for `{}` ran between field writes of `{}`",
                                format_place(dec_origin),
                                format_place(&dest_parent)
                            ),
                        });
                    }
                }
                partial_writes_before_rc_dec.push((dest.clone(), s_idx, stmt.span));
            }

            // 4. Clear any pending displaced claims whose source place is now overwritten by `dest`.
            for places in state.displaced_from.values_mut() {
                places.retain(|p| !dest.is_prefix_of(p));
            }
            state.displaced_from.retain(|_, places| !places.is_empty());

            // Record newly stashed displaced claim (if RHS moved/copied an ARC place into temp).
            if let Some(src) = stashed_source {
                // Only record as pending displacement if `src` is a projected place (class/struct
                // field) OR `src` was moved out of a mutable local that could be overwritten.
                let track_displacement = !src.is_local()
                    || func
                        .local_decl(src.local)
                        .is_some_and(|d| d.is_mutable && d.kind != LocalKind::Temp);
                if track_displacement {
                    state
                        .displaced_from
                        .entry(dest.local)
                        .or_default()
                        .insert(src);
                }
            }

            // 5. Update destination local initialization state & drop-flag sync.
            if dest.is_local() {
                let local = dest.local;
                state.slots[local.index()] = SlotState::Init;

                // Update drop flags tracking `local`.
                if let Some(flags) = tracked_to_flags.get(&local) {
                    for &f in flags {
                        state.synced_flags.remove(&f);
                        state.pending_flag_false.remove(&f);
                        state.pre_cleared_flags.remove(&f);
                        state.pending_flag_true.insert(f);
                    }
                }

                // If `local` itself is a `DropFlag`, check synchronization!
                if let Some(decl) = func.local_decl(local)
                    && let LocalKind::DropFlag { tracked } = decl.kind
                    && let Rvalue::Use(Operand::Const(crate::ir::MirConst::Bool(val))) = value
                {
                    let tracked_state = state.slots[tracked.index()];
                    if *val && tracked_state == SlotState::Init {
                        state.pending_flag_true.remove(&local);
                        state.pre_cleared_flags.remove(&local);
                        state.synced_flags.insert(local);
                    } else if !*val && !tracked_state.is_live() {
                        state.pending_flag_false.remove(&local);
                        state.pre_cleared_flags.remove(&local);
                        state.synced_flags.insert(local);
                    } else if !*val && tracked_state == SlotState::Init {
                        state.synced_flags.remove(&local);
                        state.pre_cleared_flags.insert(local);
                    } else {
                        state.synced_flags.remove(&local);
                        state.pre_cleared_flags.remove(&local);
                    }
                }
            }
        }
        StatementKind::WeakStore { dest, value } => {
            check_place_base_initialized(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                dest,
                state,
                errors,
                emit_errors,
            );
            check_operand_read(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                value,
                state,
                errors,
                emit_errors,
            );
            apply_operand_move(module, func, value, tracked_to_flags, state);
        }
        StatementKind::WeakClear(place) => {
            check_place_base_initialized(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                place,
                state,
                errors,
                emit_errors,
            );
        }
        StatementKind::RcInc(place) => {
            check_place_read(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                place,
                state,
                errors,
                emit_errors,
            );
            // An explicit `RcInc` on a local means this local holds an independent
            // copied retain rather than an unretained displaced claim awaiting an
            // overwrite of its source place.
            if place.is_local() {
                state.displaced_from.remove(&place.local);
            }
            recent_rc_inc_places.insert(place.clone());
        }
        StatementKind::RcDec { place, cyclic } => {
            check_place_read(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                place,
                state,
                errors,
                emit_errors,
            );

            // Replacement-order check:
            // If `place` is a temporary holding a displaced claim from a projected place `P`
            // (e.g. `screen.state` or `screen.state.token`) that has NOT YET been overwritten,
            // then releasing it now violates replacement ordering!
            if place.is_local()
                && let Some(origin_places) = state.displaced_from.remove(&place.local)
            {
                for origin in origin_places {
                    if !origin.is_local() {
                        // Projected place `origin` has not been overwritten yet!
                        if emit_errors {
                            errors.push(VerifyError {
                                function: func.symbol.clone(),
                                block: bb,
                                stmt_index: Some(s_idx),
                                kind: VerifyErrorKind::DisplacedRcDecBeforeWriteComplete {
                                    place: origin.clone(),
                                },
                                span: stmt.span,
                                message: format!(
                                    "displaced `RcDec({})` (from `{}`) ran before `{}` was overwritten",
                                    format_place(place),
                                    format_place(&origin),
                                    format_place(&origin)
                                ),
                            });
                        }
                        rc_dec_displaced_parents.push((origin, s_idx, stmt.span));
                    } else {
                        // Whole local `origin` was moved into `place` and released; if `origin`
                        // is still uninitialized and overwritten later in this block, catch it!
                        rc_dec_places_in_block.insert(origin, (s_idx, stmt.span));
                    }
                }
            } else if !place.is_local() {
                // Direct `RcDec` of a projected field (e.g. `screen.state.token`):
                // record it so if `place` is subsequently overwritten in this block, we reject it!
                rc_dec_places_in_block.insert(place.clone(), (s_idx, stmt.span));
                rc_dec_displaced_parents.push((place.clone(), s_idx, stmt.span));
            }

            // Releasing a whole local releases its owned claim.
            if place.is_local() {
                let local = place.local;
                state.slots[local.index()] = SlotState::Uninit;
                if let Some(flags) = tracked_to_flags.get(&local) {
                    for &f in flags {
                        state.synced_flags.remove(&f);
                        state.pending_flag_true.remove(&f);
                        state.pending_flag_false.insert(f);
                    }
                }
            }

            // A cyclic `RcDec` can repopulate the local collector's suspect list!
            if *cyclic && state.flush_state == FlushState::Clean {
                state.flush_state = FlushState::DirtyAfterFlush;
            }
        }
        StatementKind::MakeShared(place) | StatementKind::MakeSharedLeaves(place) => {
            check_place_read(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                place,
                state,
                errors,
                emit_errors,
            );
        }
        StatementKind::FlushSuspects => {
            state.flush_state = FlushState::Clean;
        }
        StatementKind::ArmExitAction(id) => {
            let cur = state.armed_actions[id.index()];
            if cur != ArmState::Unarmed && emit_errors {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: Some(s_idx),
                    kind: VerifyErrorKind::DoubleArmExitAction { action: *id },
                    span: stmt.span,
                    message: format!("exit action {id} is already armed on an incoming path"),
                });
            }
            state.armed_actions[id.index()] = ArmState::Armed;
            // Arming an exit action adopts any pending committed grant!
            state.pending_grant = None;
        }
        StatementKind::ConsumeExitAction(id) => {
            let cur = state.armed_actions[id.index()];
            if cur != ArmState::Armed && emit_errors {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: Some(s_idx),
                    kind: VerifyErrorKind::ConsumeUnarmedExitAction { action: *id },
                    span: stmt.span,
                    message: format!(
                        "cannot consume exit action {id}: action is not definitely armed"
                    ),
                });
            }
            state.armed_actions[id.index()] = ArmState::Unarmed;
        }
        StatementKind::SetCancelMask(masked) => {
            state.cancel_masked = *masked;
        }
        StatementKind::StorageLive(local) => {
            // Starting a fresh storage lifetime resets the slot to Uninit.
            if state.slots[local.index()].is_live()
                && local_needs_arc(module, func, *local)
                && emit_errors
            {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: Some(s_idx),
                    kind: VerifyErrorKind::LeakedArcLocal { local: *local },
                    span: stmt.span,
                    message: format!(
                        "`StorageLive({local})` overwrites a live owned ARC slot without releasing it"
                    ),
                });
            }
            state.slots[local.index()] = SlotState::Uninit;
            rc_dec_places_in_block.remove(&Place::local(*local));
        }
        StatementKind::StorageDead(local) => {
            // `StorageDead` is strictly a lifetime assertion and never releases a claim.
            if state.slots[local.index()].is_live()
                && local_needs_arc(module, func, *local)
                && emit_errors
            {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: Some(s_idx),
                    kind: VerifyErrorKind::LeakedArcLocal { local: *local },
                    span: stmt.span,
                    message: format!(
                        "`StorageDead({local})` reached while owned ARC slot is still live"
                    ),
                });
            }
            state.slots[local.index()] = SlotState::Uninit;
            state.displaced_from.remove(local);
            rc_dec_places_in_block.remove(&Place::local(*local));
        }
        StatementKind::PollCheck => {
            if let Some(grant_block) = state.pending_grant
                && emit_errors
            {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: Some(s_idx),
                    kind: VerifyErrorKind::PollBeforeArmingGrant { grant_block },
                    span: stmt.span,
                    message: format!(
                        "`PollCheck` placed between committed grant from {grant_block} and `ArmExitAction`"
                    ),
                });
            }
            if state.flush_state == FlushState::Clean {
                state.flush_state = FlushState::DirtyAfterFlush;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn transfer_terminator(
    module: &MirModule,
    func: &MirFunction,
    bb: BlockId,
    term: &Terminator,
    tracked_to_flags: &BTreeMap<LocalId, Vec<LocalId>>,
    state: &mut BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) -> Vec<(BlockId, BlockState)> {
    match &term.kind {
        TerminatorKind::Goto(target) => vec![(*target, state.clone())],
        TerminatorKind::SwitchInt {
            discr,
            targets,
            otherwise,
        } => {
            check_operand_read(func, bb, None, term.span, discr, state, errors, emit_errors);

            // Check if `discr` is a synchronized `DropFlag` local for path-sensitive refinement!
            let refined_tracked = discr.place().and_then(|p| {
                if !p.is_local() {
                    return None;
                }
                if !state.synced_flags.contains(&p.local) {
                    return None;
                }
                match func.local_decl(p.local)?.kind {
                    LocalKind::DropFlag { tracked } => Some(tracked),
                    _ => None,
                }
            });

            apply_operand_move(module, func, discr, tracked_to_flags, state);

            let mut outgoing = Vec::with_capacity(targets.len() + 1);
            let mut has_true_arm = false;
            let mut has_false_arm = false;
            for &(val, target) in targets {
                let mut edge_state = state.clone();
                if let Some(tracked) = refined_tracked {
                    if val == 1 {
                        has_true_arm = true;
                        edge_state.slots[tracked.index()] = SlotState::Init;
                    } else if val == 0 {
                        has_false_arm = true;
                        edge_state.slots[tracked.index()] = SlotState::Uninit;
                    }
                }
                outgoing.push((target, edge_state));
            }
            let mut otherwise_state = state.clone();
            if let Some(tracked) = refined_tracked {
                if has_true_arm && !has_false_arm {
                    otherwise_state.slots[tracked.index()] = SlotState::Uninit;
                } else if has_false_arm && !has_true_arm {
                    otherwise_state.slots[tracked.index()] = SlotState::Init;
                }
            }
            outgoing.push((*otherwise, otherwise_state));
            outgoing
        }
        TerminatorKind::Return => {
            check_exit_invariants(
                module,
                func,
                bb,
                term.span,
                state,
                true,
                None,
                errors,
                emit_errors,
            );
            Vec::new()
        }
        TerminatorKind::PropagateError { error } => {
            let moved_error_local = if let Some(op) = error {
                check_operand_read(func, bb, None, term.span, op, state, errors, emit_errors);
                apply_operand_move(module, func, op, tracked_to_flags, state);
                op.place().and_then(|p| p.is_local().then_some(p.local))
            } else {
                None
            };
            check_exit_invariants(
                module,
                func,
                bb,
                term.span,
                state,
                false,
                moved_error_local,
                errors,
                emit_errors,
            );
            Vec::new()
        }
        TerminatorKind::PropagateCancel => {
            check_exit_invariants(
                module,
                func,
                bb,
                term.span,
                state,
                false,
                None,
                errors,
                emit_errors,
            );
            Vec::new()
        }
        TerminatorKind::Trap { .. } | TerminatorKind::Unreachable => Vec::new(),
        TerminatorKind::Call {
            callee,
            args,
            dest,
            ok,
            err,
            cancel,
            commits_grant,
        } => {
            // Check closure/fnptr callee place if indirect.
            if let MirCallee::Closure(cp) | MirCallee::FnPtr(cp) = callee {
                check_place_read(func, bb, None, term.span, cp, state, errors, emit_errors);
            }

            // A parking/cancellable call while a committed grant is unarmed violates grant safety!
            let call_may_park = cancel.is_some()
                || callee
                    .runtime_name()
                    .and_then(symbols::lookup_runtime_symbol)
                    .is_some_and(|sym| sym.may_park);
            if call_may_park
                && let Some(grant_block) = state.pending_grant
                && emit_errors
            {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: None,
                    kind: VerifyErrorKind::PollBeforeArmingGrant { grant_block },
                    span: term.span,
                    message: format!(
                        "cancellable/parking call placed between committed grant from {grant_block} and `ArmExitAction`"
                    ),
                });
            }

            // Check all arguments are initialized.
            for arg in args {
                check_operand_read(func, bb, None, term.span, arg, state, errors, emit_errors);
            }

            // Cross-task handoff barrier verification (`guide/src/isolation-and-sending.md#exclusive-ownership-transfer-with-sending`; historical design archive: `book/handoff.md`).
            check_handoff_barriers(
                module,
                func,
                bb,
                term.span,
                callee,
                args,
                state,
                errors,
                emit_errors,
            );

            // Apply consumed argument moves (ownership transfers on entry across ALL edges!).
            for arg in args {
                apply_operand_move(module, func, arg, tracked_to_flags, state);
            }

            // Track runtime scope lifecycle (`rt_scope_begin` / `rt_scope_drain`).
            let runtime_name = callee.runtime_name();
            if runtime_name == Some(symbols::RT_SCOPE_DRAIN)
                && let Some(first_arg) = args.first().and_then(Operand::place)
                && first_arg.is_local()
            {
                state.active_scopes.remove(&first_arg.local);
            }

            // Non-promotion calls invalidate `FlushState::Clean`.
            let preserves_flush = matches!(
                runtime_name,
                Some(
                    symbols::RT_MAKE_SHARED
                        | symbols::RT_MAKE_SHARED_LEAVES
                        | symbols::RT_FLUSH_SUSPECTS
                )
            );
            if !preserves_flush && state.flush_state == FlushState::Clean {
                state.flush_state = FlushState::DirtyAfterFlush;
            }

            // Check destination base if projected.
            if let Some(dest_place) = dest
                && !dest_place.is_local()
            {
                check_place_base_initialized(
                    func,
                    bb,
                    None,
                    term.span,
                    dest_place,
                    state,
                    errors,
                    emit_errors,
                );
            }

            let mut outgoing = Vec::new();

            // `ok` edge: initializes `dest`, registers scope if `rt_scope_begin`, sets pending grant if `commits_grant`.
            let mut ok_state = state.clone();
            if let Some(dest_place) = dest {
                if dest_place.is_local() {
                    ok_state.slots[dest_place.local.index()] = SlotState::Init;
                    if let Some(flags) = tracked_to_flags.get(&dest_place.local) {
                        for &f in flags {
                            ok_state.synced_flags.remove(&f);
                            ok_state.pending_flag_false.remove(&f);
                            ok_state.pending_flag_true.insert(f);
                        }
                    }
                    if runtime_name == Some(symbols::RT_SCOPE_BEGIN) {
                        ok_state.active_scopes.insert(dest_place.local);
                    }
                }
                for places in ok_state.displaced_from.values_mut() {
                    places.retain(|p| !dest_place.is_prefix_of(p));
                }
                ok_state
                    .displaced_from
                    .retain(|_, places| !places.is_empty());
            }
            if *commits_grant {
                ok_state.pending_grant = Some(bb);
            }
            outgoing.push((*ok, ok_state));

            // `err` and `cancel` edges: `dest` is NOT initialized!
            if let Some(err_bb) = err {
                outgoing.push((*err_bb, state.clone()));
            }
            if let Some(cancel_bb) = cancel {
                outgoing.push((*cancel_bb, state.clone()));
            }

            outgoing
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_handoff_barriers(
    module: &MirModule,
    func: &MirFunction,
    bb: BlockId,
    span: Span,
    callee: &MirCallee,
    args: &[Operand],
    state: &BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    let meta = func.handoff_sites.get(&bb);
    let is_pub = meta.is_some() || callee.is_cross_task_publication();
    if !is_pub || !emit_errors {
        return;
    }

    if let Some(meta) = meta {
        for h_arg in &meta.args {
            // Check that every transferred alias is already released/moved before the send.
            for &alias in &h_arg.aliases {
                if state.slots[alias.index()].is_live() {
                    errors.push(VerifyError {
                        function: func.symbol.clone(),
                        block: bb,
                        stmt_index: None,
                        kind: VerifyErrorKind::LiveAliasAtHandoff { alias },
                        span,
                        message: format!(
                            "transferred alias `{alias}` is still live at cross-task handoff (must be `RcDec` + `StorageDead` before `FlushSuspects`)"
                        ),
                    });
                }
            }

            let arg_reaches_cycle = args
                .get(h_arg.arg_index)
                .and_then(|op| operand_ty(module, func, op))
                .is_some_and(|ty| ty.reaches_cycle(module));

            if arg_reaches_cycle || h_arg.relies_on_drain {
                match state.flush_state {
                    FlushState::Clean => {}
                    FlushState::NotFlushed => {
                        errors.push(VerifyError {
                            function: func.symbol.clone(),
                            block: bb,
                            stmt_index: None,
                            kind: VerifyErrorKind::MissingFlushSuspects {
                                arg_index: h_arg.arg_index,
                            },
                            span,
                            message: format!(
                                "cross-task publication of argument #{} requires `FlushSuspects` before handoff",
                                h_arg.arg_index
                            ),
                        });
                    }
                    FlushState::DirtyAfterFlush => {
                        errors.push(VerifyError {
                            function: func.symbol.clone(),
                            block: bb,
                            stmt_index: None,
                            kind: VerifyErrorKind::EffectAfterFlushSuspects,
                            span,
                            message: "candidate-producing `RcDec` or `PollCheck` intervened after `FlushSuspects` before cross-task handoff".to_owned(),
                        });
                    }
                }
            }
        }
    } else {
        // Fallback for publication calls without explicit `handoff_sites` metadata:
        // inspect all arguments for `reaches_cycle`.
        for (idx, arg) in args.iter().enumerate() {
            let arg_reaches_cycle =
                operand_ty(module, func, arg).is_some_and(|ty| ty.reaches_cycle(module));
            if arg_reaches_cycle {
                match state.flush_state {
                    FlushState::Clean => {}
                    FlushState::NotFlushed => {
                        errors.push(VerifyError {
                            function: func.symbol.clone(),
                            block: bb,
                            stmt_index: None,
                            kind: VerifyErrorKind::MissingFlushSuspects { arg_index: idx },
                            span,
                            message: format!(
                                "cross-task publication of cyclic-reaching argument #{idx} requires `FlushSuspects`"
                            ),
                        });
                    }
                    FlushState::DirtyAfterFlush => {
                        errors.push(VerifyError {
                            function: func.symbol.clone(),
                            block: bb,
                            stmt_index: None,
                            kind: VerifyErrorKind::EffectAfterFlushSuspects,
                            span,
                            message: "candidate-producing `RcDec` or `PollCheck` intervened after `FlushSuspects` before cross-task handoff".to_owned(),
                        });
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_exit_invariants(
    module: &MirModule,
    func: &MirFunction,
    bb: BlockId,
    span: Span,
    state: &BlockState,
    is_normal_return: bool,
    moved_error_local: Option<LocalId>,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    if !emit_errors {
        return;
    }

    if let Some(grant_block) = state.pending_grant {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block: bb,
            stmt_index: None,
            kind: VerifyErrorKind::PollBeforeArmingGrant { grant_block },
            span,
            message: format!(
                "function exits while committed grant from {grant_block} has not been armed with `ArmExitAction`"
            ),
        });
    }

    if is_normal_return
        && !func.return_ty.is_void()
        && state.slots[LocalId::RETURN_PLACE.index()] != SlotState::Init
    {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block: bb,
            stmt_index: None,
            kind: VerifyErrorKind::UninitializedReturnSlot,
            span,
            message: "function returns normally without definitely initializing `_0`".to_owned(),
        });
    }

    // Check for leaked live ARC locals.
    for (idx, decl) in func.locals.iter().enumerate() {
        let local = LocalId::new(idx as u32);
        if is_normal_return && local == LocalId::RETURN_PLACE {
            continue;
        }
        if moved_error_local == Some(local) {
            continue;
        }
        if !decl.is_weak && decl.ty.needs_arc(module) && state.slots[idx].is_live() {
            errors.push(VerifyError {
                function: func.symbol.clone(),
                block: bb,
                stmt_index: None,
                kind: VerifyErrorKind::LeakedArcLocal { local },
                span,
                message: format!("owned ARC local `{local}` is still live at function exit"),
            });
        }
    }

    // Check for unconsumed armed exit actions.
    for (idx, &arm) in state.armed_actions.iter().enumerate() {
        if arm != ArmState::Unarmed {
            let action = ExitActionId::new(idx as u32);
            errors.push(VerifyError {
                function: func.symbol.clone(),
                block: bb,
                stmt_index: None,
                kind: VerifyErrorKind::UnconsumedExitAction { action },
                span,
                message: format!("armed exit action {action} was not consumed before exit"),
            });
        }
    }

    // Check for undrained runtime child scopes.
    for &scope_local in &state.active_scopes {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block: bb,
            stmt_index: None,
            kind: VerifyErrorKind::UndrainedChildScope { scope_local },
            span,
            message: format!(
                "child scope `{scope_local}` was started with `rt_scope_begin` but not drained before exit"
            ),
        });
    }

    // Check balanced cancel masking (normal functions must restore mask to false).
    if !func.is_exit_action && state.cancel_masked {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block: bb,
            stmt_index: None,
            kind: VerifyErrorKind::UnbalancedCancelMask,
            span,
            message: "function exited with cancellation mask still active (`SetCancelMask(true)`)"
                .to_owned(),
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn check_rvalue_reads(
    module: &MirModule,
    func: &MirFunction,
    bb: BlockId,
    s_idx: usize,
    span: Span,
    rv: &Rvalue,
    state: &BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    let _ = module;
    rv.for_each_operand(|op| {
        check_operand_read(func, bb, Some(s_idx), span, op, state, errors, emit_errors);
    });
    match rv {
        Rvalue::Discriminant(p) | Rvalue::IsUnique(p) | Rvalue::WeakLoad(p) => {
            check_place_read(func, bb, Some(s_idx), span, p, state, errors, emit_errors);
        }
        _ => {}
    }
}

fn apply_rvalue_moves(
    module: &MirModule,
    func: &MirFunction,
    rv: &Rvalue,
    tracked_to_flags: &BTreeMap<LocalId, Vec<LocalId>>,
    state: &mut BlockState,
) {
    rv.for_each_operand(|op| apply_operand_move(module, func, op, tracked_to_flags, state));
}

#[allow(clippy::too_many_arguments)]
fn check_operand_read(
    func: &MirFunction,
    bb: BlockId,
    stmt_idx: Option<usize>,
    span: Span,
    op: &Operand,
    state: &BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    if let Some(place) = op.place() {
        check_place_read(func, bb, stmt_idx, span, place, state, errors, emit_errors);
    }
}

#[allow(clippy::too_many_arguments)]
fn check_place_read(
    func: &MirFunction,
    bb: BlockId,
    stmt_idx: Option<usize>,
    span: Span,
    place: &Place,
    state: &BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    check_place_base_initialized(func, bb, stmt_idx, span, place, state, errors, emit_errors);
    for proj in &place.projections {
        if let Projection::Index(idx_local) = proj {
            check_local_initialized(
                func,
                bb,
                stmt_idx,
                span,
                *idx_local,
                state,
                errors,
                emit_errors,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_place_base_initialized(
    func: &MirFunction,
    bb: BlockId,
    stmt_idx: Option<usize>,
    span: Span,
    place: &Place,
    state: &BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    check_local_initialized(
        func,
        bb,
        stmt_idx,
        span,
        place.local,
        state,
        errors,
        emit_errors,
    );
}

#[allow(clippy::too_many_arguments)]
fn check_local_initialized(
    func: &MirFunction,
    bb: BlockId,
    stmt_idx: Option<usize>,
    span: Span,
    local: LocalId,
    state: &BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    if !emit_errors {
        return;
    }
    if func.local_decl(local).is_some_and(|d| d.ty.is_void()) {
        return;
    }
    match state.slots[local.index()] {
        SlotState::Init => {}
        SlotState::Moved => {
            errors.push(VerifyError {
                function: func.symbol.clone(),
                block: bb,
                stmt_index: stmt_idx,
                kind: VerifyErrorKind::PostMoveUse { local },
                span,
                message: format!("use of local `{local}` after its value was moved"),
            });
        }
        SlotState::Uninit | SlotState::MaybeInit => {
            errors.push(VerifyError {
                function: func.symbol.clone(),
                block: bb,
                stmt_index: stmt_idx,
                kind: VerifyErrorKind::UninitializedRead { local },
                span,
                message: format!(
                    "read of uninitialized or conditionally initialized local `{local}`"
                ),
            });
        }
    }
}

fn apply_operand_move(
    module: &MirModule,
    func: &MirFunction,
    op: &Operand,
    tracked_to_flags: &BTreeMap<LocalId, Vec<LocalId>>,
    state: &mut BlockState,
) {
    let Operand::Move(place) = op else {
        return;
    };
    if place.is_local() {
        let local = place.local;
        if func.local_decl(local).is_some_and(|d| !d.ty.is_void()) {
            state.slots[local.index()] = SlotState::Moved;
            if let Some(flags) = tracked_to_flags.get(&local) {
                for &f in flags {
                    if state.pre_cleared_flags.remove(&f) {
                        state.pending_flag_true.remove(&f);
                        state.pending_flag_false.remove(&f);
                        state.synced_flags.insert(f);
                    } else {
                        state.synced_flags.remove(&f);
                        state.pending_flag_true.remove(&f);
                        state.pending_flag_false.insert(f);
                    }
                }
            }
        }
        // If `local` was holding a displaced claim and was moved somewhere else,
        // keep tracking only if still relevant; moving out clears its own slot.
        let _ = module;
    }
}

fn local_needs_arc(module: &MirModule, func: &MirFunction, local: LocalId) -> bool {
    func.local_decl(local)
        .is_some_and(|d| !d.is_weak && d.ty.needs_arc(module))
}

fn operand_ty(module: &MirModule, func: &MirFunction, op: &Operand) -> Option<crate::ir::MirType> {
    match op {
        Operand::Const(c) => Some(c.ty()),
        Operand::Copy(p) | Operand::Move(p) => module.place_ty(func, p),
    }
}
