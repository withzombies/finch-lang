//! Ownership & ARC elaboration pass (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`; historical design archive: `book/mir.md`, `book/memory.md`).
//!
//! Transforms high-level unelaborated MIR into explicit ARC MIR by:
//! 1. Computing backwards liveness and promoting last-use `Copy(local)` of ARC
//!    values to `Move(local)` (eliminating redundant retain/release pairs).
//! 2. Inserting `RcInc` for remaining `Copy` operands of ARC types.
//! 3. Enforcing **strict replacement ordering** on overwrites of initialized
//!    locals and projected places (`evaluate replacement -> stash displaced old
//!    claims in temporaries -> write entire destination -> RcDec displaced
//!    temporaries`, `guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`; historical design archive: `book/memory.md#what-cleanup-sees-during-assignment`).
//! 4. Materializing boolean `DropFlag` locals when incoming CFG branches
//!    disagree on whether an ARC local is initialized, emitting guarded
//!    `SwitchInt` cleanups at exits and overwrites.
//! 5. Emitting reverse-order scope/exit `RcDec` + `StorageDead` before `Return`,
//!    `PropagateError`, and `PropagateCancel`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use finch_abi::symbols;
use finch_diagnostics::Span;

use super::last_use;
use crate::ir::{
    BlockId, FuncId, HandoffMeta, HandoffMode, LocalDecl, LocalId, LocalKind, MirCallee, MirConst,
    MirFunction, MirModule, MirType, Operand, Place, Rvalue, ScopeId, Statement, StatementKind,
    Terminator, TerminatorKind,
};

/// Summary statistics returned by [`run_arc_elaboration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArcElaborateStats {
    /// Number of last-use `Copy` operands promoted to `Move`.
    pub copies_promoted_to_moves: usize,
    /// Number of `RcInc` statements inserted.
    pub rc_incs_inserted: usize,
    /// Number of `RcDec` statements inserted.
    pub rc_decs_inserted: usize,
    /// Number of boolean `DropFlag` locals materialized for conditional initialization.
    pub drop_flags_materialized: usize,
    /// Number of assignments lowered through strict replacement-ordering temporaries.
    pub replacements_ordered: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitState {
    Uninit,
    Init,
    MaybeInit,
}

impl InitState {
    pub(crate) const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Uninit, Self::Uninit) => Self::Uninit,
            (Self::Init, Self::Init) => Self::Init,
            _ => Self::MaybeInit,
        }
    }
}

/// Handoff lowering releases transfer aliases before publication, on every
/// outcome. Account for those releases before planning a call's destination
/// replacement or merging its successors with paths that bypass the call.
pub(crate) fn retire_handoff_aliases(state: &mut [InitState], handoff: Option<&HandoffMeta>) {
    let Some(site) = handoff else { return };
    for arg in &site.args {
        if arg.mode == HandoffMode::Transfer {
            for alias in &arg.aliases {
                // The verifier diagnoses malformed metadata with its source span.
                if let Some(slot) = state.get_mut(alias.index()) {
                    *slot = InitState::Uninit;
                }
            }
        }
    }
}

/// Runs ARC ownership elaboration on `func`.
pub fn run_arc_elaboration(module: &MirModule, func: &mut MirFunction) -> ArcElaborateStats {
    let calls = CallConventions::for_function(module, func);
    elaborate(module, func, &calls)
}

pub(super) fn elaborate(
    module: &MirModule,
    func: &mut MirFunction,
    calls: &CallConventions,
) -> ArcElaborateStats {
    let promoted = last_use::move_last_uses(module, func, calls);
    insert_claims(module, func, calls, promoted)
}

/// Last uses are already moves, so the forward analysis sees them on every
/// path, including a last use on just one branch of a conditional.
pub(super) fn insert_claims(
    module: &MirModule,
    func: &mut MirFunction,
    calls: &CallConventions,
    promoted: usize,
) -> ArcElaborateStats {
    let init_in = compute_init_states(module, func);
    let mut elaborator = Elaborator {
        module,
        func,
        calls,
        flags: BTreeMap::new(),
        init: Vec::new(),
        at: BlockId::ENTRY,
        edges: Vec::new(),
        stats: ArcElaborateStats {
            copies_promoted_to_moves: promoted,
            ..ArcElaborateStats::default()
        },
    };
    let flags = elaborator.add_drop_flags(&init_in);
    for (index, init) in init_in.into_iter().enumerate() {
        // Leave out blocks that no path reaches.
        if let Some(init) = init {
            elaborator.at = BlockId::new(index as u32);
            elaborator.init = init;
            elaborator.block(if index == 0 { flags } else { 0 });
        }
    }
    for edge in std::mem::take(&mut elaborator.edges) {
        elaborator.land(edge);
    }
    elaborator.stats
}

/// What has to happen after a call returns, before its successors run.
struct CallEdge {
    call: BlockId,
    ok: BlockId,
    err: Option<BlockId>,
    cancel: Option<BlockId>,
    /// Moved arguments that the callee only borrowed.
    borrowed: Vec<(LocalId, InitState)>,
    replaces: Option<PendingWrite>,
    sets: Option<LocalId>,
    span: Span,
}

/// The new claim is already in `value`. Statements arrive here after the
/// RHS has run. Calls arrive only on success, after releasing borrowed moves.
/// Both paths must install the new value before releasing any displaced one.
struct PendingWrite {
    dest: Place,
    value: LocalId,
    previous: InitState,
}

enum Storage {
    /// A call can use the same slot as its next destination.
    Reuse,
    /// A lexical edge or a function exit ends this storage lifetime.
    End,
}

/// Only the ownership part of a callee signature is needed during ARC.
/// Index the exceptional (+0) parameters before detaching the function bodies.
/// This also handles calls into the very body being rewritten.
#[derive(Default)]
pub(super) struct CallConventions {
    borrowed: BTreeSet<(FuncId, LocalId)>,
    lent: BTreeSet<(FuncId, LocalId)>,
}

impl CallConventions {
    pub(super) fn of(functions: &[MirFunction]) -> Self {
        let mut calls = Self::default();
        for func in functions {
            calls.record(func);
        }
        calls
    }

    pub(super) fn for_function(module: &MirModule, func: &MirFunction) -> Self {
        let mut calls = Self::of(&module.functions);
        calls.record(func);
        calls
    }

    fn record(&mut self, func: &MirFunction) {
        self.borrowed
            .extend(func.borrowed_params.iter().map(|&p| (func.id, p)));
        let lent = func.params.iter().filter(|&&p| func.is_borrowed(p));
        self.lent.extend(lent.map(|&p| (func.id, p)));
    }

    /// Does the function borrow an ordinary value here? It runs any code, so
    /// the caller has to hold the argument until it returns.
    pub(super) fn lends(&self, module: &MirModule, callee: &MirCallee, index: usize) -> bool {
        match callee {
            MirCallee::Direct(id) => self.lent.contains(&(*id, LocalId::new((index + 1) as u32))),
            _ => module.lends_receiver(callee, index),
        }
    }

    /// Does the callee consume a +1 claim on an argument that is not lent?
    pub(super) fn consumes(&self, callee: &MirCallee, arg_idx: usize) -> bool {
        match callee {
            MirCallee::Direct(id) => !self
                .borrowed
                .contains(&(*id, LocalId::new((arg_idx + 1) as u32))),
            _ => takes_claim(callee, arg_idx),
        }
    }
}

/// Does a call take the claim of an argument, if the function that it names
/// does not say anything else?
pub(crate) fn takes_claim(callee: &MirCallee, arg_idx: usize) -> bool {
    match callee {
        MirCallee::Direct(_)
        | MirCallee::Witness { .. }
        | MirCallee::Closure(_)
        | MirCallee::FnPtr(_) => true,
        // The unboxing thunk borrows the box and retains its payload
        // for the method. Extra arguments pass through as owned values.
        MirCallee::DynamicWitness { .. } => arg_idx != 0,
        MirCallee::Foreign(_) => false,
        MirCallee::Builtin(id) => id.declaration().params.get(arg_idx).is_some_and(|param| {
            param.ty.input_ownership() == finch_abi::builtins::Ownership::Owned
        }),
        // The other task owns a claim, even if the sender keeps a copy.
        MirCallee::Runtime(name) => callee.publication().map_or_else(
            || symbols::takes_argument(name, arg_idx),
            |publication| publication.contains(arg_idx),
        ),
    }
}

/// Rewrites one function, block by block. New statements go to `at`, which
/// moves on when a conditional release splits a block.
struct Elaborator<'a> {
    module: &'a MirModule,
    func: &'a mut MirFunction,
    calls: &'a CallConventions,
    /// The flag of each local that holds a claim on some paths only.
    flags: BTreeMap<LocalId, LocalId>,
    init: Vec<InitState>,
    at: BlockId,
    edges: Vec<CallEdge>,
    stats: ArcElaborateStats,
}

impl Elaborator<'_> {
    fn emit(&mut self, statement: Statement) {
        self.func.push(self.at, statement);
    }

    fn assign(&mut self, dest: impl Into<Place>, value: Rvalue, span: Span) {
        self.emit(Statement::assign(dest.into(), value, span));
    }

    fn end_storage(&mut self, local: LocalId, span: Span) {
        self.emit(Statement::new(StatementKind::StorageDead(local), span));
    }

    fn set_flag(&mut self, flag: LocalId, value: bool, span: Span) {
        self.assign(flag, Rvalue::Use(Operand::const_bool(value)), span);
    }

    fn goto(&mut self, target: BlockId, span: Span) {
        self.func
            .terminate(self.at, TerminatorKind::Goto(target), span);
    }

    fn temp(
        &mut self,
        ty: MirType,
        mutable: bool,
        name: &str,
        span: Span,
        scope: ScopeId,
    ) -> LocalId {
        let name = (!name.is_empty()).then(|| name.to_owned());
        self.func
            .add_local(ty, LocalKind::Temp, mutable, name, span, scope)
    }

    /// Branch on whether a local holds a claim. The next statements go to
    /// the block where it does.
    fn if_occupied(&mut self, local: LocalId, occupied: BlockId, empty: BlockId, span: Span) {
        let branch = TerminatorKind::SwitchInt {
            discr: Operand::copy_local(self.flags[&local]),
            targets: vec![(1, occupied)],
            otherwise: empty,
        };
        self.func.terminate(self.at, branch, span);
        self.at = occupied;
    }

    /// Add a flag for every claim that only some paths hold, and set them all
    /// at the start of the function. Returns how many there are.
    fn add_drop_flags(&mut self, init_in: &[Option<Vec<InitState>>]) -> usize {
        for index in 1..self.func.locals.len() {
            let local = LocalId::new(index as u32);
            let partial = |state: &Vec<InitState>| state[index] == InitState::MaybeInit;
            if !init_in.iter().flatten().any(partial) || !self.func.owns_claim(self.module, local) {
                continue;
            }
            let (span, scope) = (self.func.locals[index].span, self.func.locals[index].scope);
            let flag = self.func.add_local(
                MirType::Bool,
                LocalKind::DropFlag { tracked: local },
                true,
                Some(format!("drop_flag_{index}")),
                span,
                scope,
            );
            self.flags.insert(local, flag);
        }
        let count = self.flags.len();
        self.stats.drop_flags_materialized += count;
        let span = self.func.span;
        let set = |(tracked, &flag)| {
            let value = Operand::const_bool(self.func.params.contains(tracked));
            Statement::assign(Place::local(flag), Rvalue::Use(value), span)
        };
        let statements: Vec<_> = self.flags.iter().map(set).collect();
        self.func.blocks[BlockId::ENTRY.index()]
            .statements
            .splice(..0, statements);
        count
    }

    /// Rewrite the block at `at`, whose first statements may set flags.
    fn block(&mut self, flags: usize) {
        let block = &mut self.func.blocks[self.at.index()];
        let mut statements = std::mem::take(&mut block.statements).into_iter();
        let terminator = block.terminator.take();
        block.statements.extend(statements.by_ref().take(flags));
        for statement in statements {
            self.statement(statement);
        }
        if let Some(terminator) = terminator {
            self.terminator(terminator);
        }
    }

    /// Give one operand its own claim. A flag to clear once the value has
    /// moved goes to `cleared`.
    fn operand(&mut self, op: &Operand, cleared: &mut Vec<LocalId>, span: Span) {
        if let Operand::Copy(place) = op {
            // A terminal array subscript lowers to rt_array_get, which
            // already returns an owned copy. Retaining that place would
            // issue a second get and leak both of its claims.
            if !place.is_array_element() && self.owned_type(place).is_some() {
                self.emit(Statement::rc_inc(place.clone(), span));
                self.stats.rc_incs_inserted += 1;
            }
        } else if let Some(local) = op.moved()
            && self.func.owns_claim(self.module, local)
        {
            self.init[local.index()] = InitState::Uninit;
            cleared.extend(self.flags.get(&local));
        }
    }

    fn clear(&mut self, flags: Vec<LocalId>, span: Span) {
        for flag in flags {
            self.set_flag(flag, false, span);
        }
    }

    /// The type of a place that owns a counted reference.
    fn owned_type(&self, place: &Place) -> Option<&MirType> {
        let ty = self.module.place_ty_ref(self.func, place)?;
        (ty.needs_arc(self.module) && !self.module.place_is_weak(self.func, place)).then_some(ty)
    }

    fn statement(&mut self, stmt: Statement) {
        let span = stmt.span;
        match stmt.kind {
            StatementKind::Assign { dest, value } => self.assignment(dest, value, span),
            StatementKind::WeakStore { ref value, .. } => {
                let mut cleared = Vec::new();
                self.operand(value, &mut cleared, span);
                self.emit(stmt);
                self.clear(cleared, span);
            }
            StatementKind::RcDec { place, cyclic } => {
                // Snapshot releases may precede final cycle specialization.
                let ty = self.module.place_ty_ref(self.func, &place);
                let cyclic = cyclic || ty.is_some_and(|ty| ty.reaches_cycle(self.module));
                let local = place.whole();
                self.emit(Statement::rc_dec(place, cyclic, span));
                if let Some(local) = local {
                    self.init[local.index()] = InitState::Uninit;
                    self.clear_flag_of(local, span);
                }
            }
            // A lexical edge is a cleanup point even when the containing
            // function continues. StorageDead itself stays an assertion:
            // any required release precedes it in the elaborated MIR.
            StatementKind::StorageDead(local) => {
                let state = std::mem::replace(&mut self.init[local.index()], InitState::Uninit);
                if state != InitState::Uninit
                    && self.func.owns_claim(self.module, local)
                    && !self.func.borrowed_params.contains(&local)
                {
                    self.release(local, state, Storage::End, span);
                } else {
                    // The iteration may have skipped the first read of a
                    // par let. Re-establish the empty slot on this edge
                    // too, before it meets a path that joined the task.
                    self.emit(stmt);
                    self.clear_flag_of(local, span);
                }
            }
            _ => self.emit(stmt),
        }
    }

    fn assignment(&mut self, dest: Place, value: Rvalue, span: Span) {
        // A borrower reads the value of its holder. The slot had no claim
        // before, so there is nothing to replace either.
        if let Some(local) = dest.whole()
            && self.func.is_borrowed(local)
        {
            self.assign(dest, value, span);
            self.init[local.index()] = InitState::Init;
            return;
        }
        // rt_array_set borrows its input. A plain read needs neither a
        // retain nor a temporary. A subscript read already yields +1.
        if dest.is_array_element()
            && let Rvalue::Use(Operand::Copy(source)) = &value
            && !source.is_array_element()
            && !self.module.place_is_weak(self.func, source)
        {
            self.assign(dest, value, span);
            return;
        }
        let mut cleared = Vec::new();
        value.for_each_operand(|op| self.operand(op, &mut cleared, span));

        let local = dest.whole();
        let Some(ty) = self.owned_type(&dest).cloned() else {
            self.assign(dest, value, span);
            self.clear(cleared, span);
            if let Some(local) = local {
                self.init[local.index()] = InitState::Init;
            }
            return;
        };
        let scope = self.func.locals[dest.local.index()].scope;
        if dest.is_array_element() {
            // rt_array_set retains its own copy and releases the old
            // element after installation. Drop only the RHS claim.
            // Borrow a moved local directly to avoid a second owner.
            let cyclic = ty.reaches_cycle(self.module);
            let moved = match &value {
                Rvalue::Use(op) => op.moved(),
                _ => None,
            };
            let source = moved.unwrap_or_else(|| {
                let fresh = self.temp(ty, false, "", span, scope);
                self.assign(fresh, value, span);
                fresh
            });
            self.assign(dest, Rvalue::Use(Operand::copy_local(source)), span);
            self.emit(Statement::rc_dec(Place::local(source), cyclic, span));
            self.clear(cleared, span);
            if moved.is_none() {
                self.end_storage(source, span);
            }
            return;
        }
        // Keep the common first assignment in place. Other
        // writes must finish evaluating before touching dest.
        let previous = local.map_or(InitState::Init, |id| self.init[id.index()]);
        if previous == InitState::Uninit {
            self.assign(dest, value, span);
            self.clear(cleared, span);
        } else {
            let staged = self.temp(ty, true, "replace_new", span, scope);
            self.assign(staged, value, span);
            self.clear(cleared, span);
            let write = PendingWrite {
                dest,
                value: staged,
                previous,
            };
            self.commit(write, span);
        }
        if let Some(local) = local {
            self.init[local.index()] = InitState::Init;
            if let Some(&flag) = self.flags.get(&local) {
                self.set_flag(flag, true, span);
            }
        }
    }

    fn terminator(&mut self, mut term: Terminator) {
        let span = term.span;
        match &mut term.kind {
            TerminatorKind::Return => self.exit(true, None, span),
            TerminatorKind::PropagateCancel => self.exit(false, None, span),
            TerminatorKind::PropagateError { error } => {
                let mut cleared = Vec::new();
                if let Some(op) = error {
                    self.operand(op, &mut cleared, span);
                }
                self.clear(cleared, span);
                let error = error.as_ref().and_then(Operand::place);
                self.exit(false, error.and_then(Place::whole), span);
            }
            TerminatorKind::SwitchInt { discr, .. } => {
                let mut cleared = Vec::new();
                self.operand(discr, &mut cleared, span);
                self.clear(cleared, span);
            }
            TerminatorKind::Call { .. } => self.call(&mut term.kind, span),
            TerminatorKind::Goto(_) | TerminatorKind::Trap { .. } | TerminatorKind::Unreachable => {
            }
        }
        self.func.blocks[self.at.index()].terminator = Some(term);
    }

    fn call(&mut self, call: &mut TerminatorKind, span: Span) {
        let TerminatorKind::Call {
            callee,
            args,
            dest,
            ok,
            err,
            cancel,
            handoff,
            ..
        } = call
        else {
            return;
        };
        let mut cleared = Vec::new();
        let mut borrowed: Vec<(LocalId, InitState)> = Vec::new();
        let lent: Vec<_> = (0..args.len())
            .map(|index| self.calls.lends(self.module, callee, index))
            .collect();
        // A closure lends its environment to the call, which could replace
        // the field that the closure came from.
        if self.module.lends_receivers
            && let MirCallee::Closure(place) = callee
            && !self.module.place_is_fixed(self.func, place)
        {
            let local = self.pin(place.clone(), span);
            if let Some(local) = local {
                *place = Place::local(local);
                borrowed.push((local, InitState::Init));
            }
        }
        for (index, arg) in args.iter_mut().enumerate() {
            if !lent[index] && self.calls.consumes(callee, index) {
                self.operand(arg, &mut cleared, span);
                continue;
            }
            // Evaluating a nonempty literal or a subscript produces
            // a fresh owned handle, even when the callee borrows it.
            // Give that claim the same cleanup as a borrowed move.
            let fresh = match arg {
                Operand::Const(MirConst::String(text)) if !text.is_empty() => Some(MirType::String),
                Operand::Copy(p) | Operand::Move(p) if p.is_array_element() => {
                    let ty = self.module.place_ty_ref(self.func, p);
                    ty.filter(|ty| ty.needs_arc(self.module)).cloned()
                }
                _ => None,
            };
            // The called function could replace a `var` field while it still
            // reads the old value, so that argument needs a claim.
            let replaceable = lent[index]
                && fresh.is_none()
                && matches!(arg, Operand::Copy(p) if !self.module.place_is_fixed(self.func, p));
            if replaceable
                && let Some(place) = arg.place().cloned()
                && let Some(local) = self.pin(place, span)
            {
                *arg = Operand::copy_local(local);
                borrowed.push((local, InitState::Init));
            } else if let Some(ty) = fresh {
                let local = self.temp(ty, false, "", span, ScopeId::ROOT);
                let value = std::mem::replace(arg, Operand::copy_local(local));
                // The program holds a literal for a routine that only reads.
                let reads = matches!((&value, &*callee), (Operand::Const(_), MirCallee::Runtime(name))
                    if symbols::only_reads_text(name, index));
                self.func.locals[local.index()].is_borrowed = reads;
                self.assign(local, Rvalue::Use(value), span);
                if !reads {
                    borrowed.push((local, InitState::Init));
                }
            } else if let Some(local) = arg.moved()
                && self.func.owns_claim(self.module, local)
            {
                // The call reads the local. Its successors release it.
                *arg = Operand::copy_local(local);
                let state = std::mem::replace(&mut self.init[local.index()], InitState::Uninit);
                if state != InitState::Uninit && !borrowed.iter().any(|&(id, _)| id == local) {
                    borrowed.push((local, state));
                }
            }
        }
        // A function releases its parameters from the last to the first.
        if lent.contains(&true) {
            borrowed.reverse();
        }
        // The callee owns these arguments on every exit.
        self.clear(cleared, span);
        retire_handoff_aliases(&mut self.init, handoff.as_deref());

        let mut replaces = None;
        let result = dest.as_ref().and_then(Place::whole);
        if let Some(local) = result
            && self.func.owns_claim(self.module, local)
        {
            let previous = self.init[local.index()];
            if previous != InitState::Uninit || borrowed.iter().any(|&(id, _)| id == local) {
                // Redirect the result into a fresh temporary, so that a borrowed
                // argument in this local stays valid across the call.
                let LocalDecl { ty, scope, .. } = &self.func.locals[local.index()];
                let (ty, scope) = (ty.clone(), *scope);
                let value = self.temp(ty, true, "call_ret_tmp", span, scope);
                *dest = Some(Place::local(value));
                replaces = Some(PendingWrite {
                    dest: Place::local(local),
                    value,
                    previous,
                });
            }
        }
        let sets = result.and_then(|local| self.flags.get(&local).copied());
        if !borrowed.is_empty() || replaces.is_some() || sets.is_some() {
            self.edges.push(CallEdge {
                call: self.at,
                ok: *ok,
                err: *err,
                cancel: *cancel,
                borrowed,
                replaces,
                sets,
                span,
            });
        }
    }

    /// Hold the value at a place that can be replaced, in a local of its own.
    fn pin(&mut self, place: Place, span: Span) -> Option<LocalId> {
        let ty = self.owned_type(&place).cloned()?;
        let local = self.temp(ty, false, "", span, ScopeId::ROOT);
        self.emit(Statement::rc_inc(place.clone(), span));
        self.stats.rc_incs_inserted += 1;
        self.assign(local, Rvalue::Use(Operand::Copy(place)), span);
        Some(local)
    }

    /// Put the work that follows a call on its edges. The result may replace
    /// the value that a borrowed argument came from, so release that first.
    /// An error or cancellation has not written the result.
    fn land(&mut self, edge: CallEdge) {
        let span = edge.span;
        let success = self.func.add_block();
        self.at = success;
        self.release_all(&edge.borrowed, span);
        if let Some(write) = edge.replaces {
            self.commit(write, span);
        }
        if let Some(flag) = edge.sets {
            self.set_flag(flag, true, span);
        }
        self.goto(edge.ok, span);

        let mut failure = |target| {
            if edge.borrowed.is_empty() {
                return target;
            }
            let entry = self.func.add_block();
            self.at = entry;
            self.release_all(&edge.borrowed, span);
            self.goto(target, span);
            entry
        };
        let errors = edge.err.map(&mut failure);
        let cancels = edge.cancel.map(failure);
        if let Some(term) = &mut self.func.blocks[edge.call.index()].terminator
            && let TerminatorKind::Call {
                ok, err, cancel, ..
            } = &mut term.kind
        {
            (*ok, *err, *cancel) = (success, errors, cancels);
        }
    }

    fn release_all(&mut self, locals: &[(LocalId, InitState)], span: Span) {
        for &(local, state) in locals {
            self.release(local, state, Storage::Reuse, span);
        }
    }

    fn commit(&mut self, write: PendingWrite, span: Span) {
        let PendingWrite {
            dest,
            value,
            previous,
        } = write;
        let install = |this: &mut Self, dest| {
            this.assign(dest, Rvalue::Use(Operand::move_local(value)), span);
        };
        let next = match previous {
            InitState::Uninit => {
                install(self, dest);
                self.end_storage(value, span);
                return;
            }
            InitState::Init => None,
            InitState::MaybeInit => {
                let [occupied, empty, next] = [(); 3].map(|()| self.func.add_block());
                self.if_occupied(dest.local, occupied, empty, span);
                self.at = empty;
                install(self, dest.clone());
                self.end_storage(value, span);
                self.goto(next, span);
                self.at = occupied;
                self.goto(next, span);
                Some(next)
            }
        };

        let LocalDecl { ty, scope, .. } = &self.func.locals[value.index()];
        let (ty, scope) = (ty.clone(), *scope);
        let cyclic = ty.reaches_cycle(self.module);
        let old = self.temp(ty, true, "replace_old", span, scope);
        // A field transfers its claim to the temporary. The matching
        // store follows without a retain or a call in between.
        let displaced = match dest.whole() {
            Some(local) => Operand::move_local(local),
            None => Operand::Copy(dest.clone()),
        };
        self.assign(old, Rvalue::Use(displaced), span);
        install(self, dest);
        self.emit(Statement::rc_dec(Place::local(old), cyclic, span));
        self.end_storage(old, span);
        self.end_storage(value, span);
        self.stats.replacements_ordered += 1;
        self.stats.rc_decs_inserted += 1;
        self.at = next.unwrap_or(self.at);
    }

    /// Release what the function still owns, in reverse declaration order.
    fn exit(&mut self, returns: bool, moved_error: Option<LocalId>, span: Span) {
        // A denied request never armed its guard. On other exits keep the
        // turn until all aliases into the actor's private state have gone.
        let guard = self.func.actor_guard.and_then(|id| {
            let receiver = self.func.exit_actions.get(id.index())?.resource_local?;
            let consumes = |s: &mut Statement| s.kind == StatementKind::ConsumeExitAction(id);
            let statements = &mut self.func.blocks[self.at.index()].statements;
            let action = statements.pop_if(consumes)?;
            Some((receiver, action.kind))
        });

        let mut to_release: Vec<_> = (0..self.init.len())
            .rev()
            .map(|index| (LocalId::new(index as u32), self.init[index]))
            .filter(|&(local, state)| {
                state != InitState::Uninit
                    && !(returns && local == LocalId::RETURN_PLACE)
                    && moved_error != Some(local)
                    && !self.func.borrowed_params.contains(&local)
                    && self.func.owns_claim(self.module, local)
            })
            .collect();
        // The receiver is pinned, including on paths returning self. It
        // must remain alive across the wakeup of the next waiting task.
        if let Some((receiver, _)) = guard {
            to_release.sort_by_key(|&(local, _)| local == receiver);
        }
        for (local, state) in to_release {
            if let Some((receiver, action)) = &guard
                && local == *receiver
            {
                let after = self.func.add_block();
                self.emit(Statement::new(StatementKind::FlushSuspects, span));
                self.emit(Statement::new(action.clone(), span));
                let callee = MirCallee::runtime(symbols::RT_ACTOR_EXIT);
                let args = vec![Operand::copy_local(local)];
                self.func
                    .terminate(self.at, TerminatorKind::call(callee, args, after), span);
                self.at = after;
                self.emit(Statement::new(StatementKind::SetCancelMask(false), span));
            }
            self.release(local, state, Storage::End, span);
        }
        for index in 0..self.func.locals.len() {
            if self.func.locals[index].is_weak {
                let slot = Place::local(LocalId::new(index as u32));
                self.emit(Statement::new(StatementKind::WeakClear(slot), span));
            }
        }
    }

    /// Release a binding only on paths where it has a claim.
    /// A path that transferred ownership (or never initialized the binding)
    /// skips the release. Both paths arrive with the flag clear.
    fn release(&mut self, local: LocalId, state: InitState, storage: Storage, span: Span) {
        let next = (state == InitState::MaybeInit).then(|| {
            let (release, next) = (self.func.add_block(), self.func.add_block());
            self.if_occupied(local, release, next, span);
            self.goto(next, span);
            next
        });
        let cyclic = self.func.locals[local.index()]
            .ty
            .reaches_cycle(self.module);
        self.emit(Statement::rc_dec(Place::local(local), cyclic, span));
        if matches!(storage, Storage::End) {
            self.end_storage(local, span);
        }
        // StorageDead invalidates the previous flag proof. Establish the cleared
        // flag after it so the next merge can still distinguish an earlier exit.
        self.clear_flag_of(local, span);
        self.stats.rc_decs_inserted += 1;
        self.at = next.unwrap_or(self.at);
    }

    fn clear_flag_of(&mut self, local: LocalId, span: Span) {
        if let Some(&flag) = self.flags.get(&local) {
            self.set_flag(flag, false, span);
        }
    }
}

fn empty_moved(claims: &[bool], op: &Operand, state: &mut [InitState]) {
    if let Some(local) = op.moved().filter(|local| claims[local.index()]) {
        state[local.index()] = InitState::Uninit;
    }
}

/// What a statement leaves in each slot.
pub(super) fn apply_statement(claims: &[bool], kind: &StatementKind, state: &mut [InitState]) {
    kind.for_each_operand(|op| empty_moved(claims, op, state));
    match kind {
        StatementKind::Assign { dest, .. } if dest.is_local() => {
            state[dest.local.index()] = InitState::Init;
        }
        StatementKind::RcDec { place, .. } if place.is_local() => {
            state[place.local.index()] = InitState::Uninit;
        }
        StatementKind::StorageLive(l) | StatementKind::StorageDead(l) => {
            state[l.index()] = InitState::Uninit;
        }
        _ => {}
    }
}

/// Which locals hold a value at the start of each block, or nothing for a
/// block that no path reaches.
pub(super) fn compute_init_states(
    module: &MirModule,
    func: &MirFunction,
) -> Vec<Option<Vec<InitState>>> {
    let claims: Vec<_> = func.locals.iter().map(|d| d.owns_claim(module)).collect();
    let mut entry = vec![InitState::Uninit; func.locals.len()];
    for &param in &func.params {
        entry[param.index()] = InitState::Init;
    }
    let mut init_in: Vec<Option<Vec<InitState>>> = vec![None; func.blocks.len()];
    init_in[BlockId::ENTRY.index()] = Some(entry);
    let mut queued = vec![false; func.blocks.len()];
    queued[BlockId::ENTRY.index()] = true;
    let mut worklist = VecDeque::from([BlockId::ENTRY]);

    while let Some(bb) = worklist.pop_front() {
        queued[bb.index()] = false;
        let Some(mut state) = init_in[bb.index()].clone() else {
            continue;
        };
        let block = &func.blocks[bb.index()];
        for stmt in &block.statements {
            apply_statement(&claims, &stmt.kind, &mut state);
        }
        let Some(term) = &block.terminator else {
            continue;
        };
        term.kind
            .for_each_operand(|op| empty_moved(&claims, op, &mut state));
        // Only the first edge of a call, for success, has its result.
        let mut success = None;
        if let TerminatorKind::Call { dest, handoff, .. } = &term.kind {
            retire_handoff_aliases(&mut state, handoff.as_deref());
            success = dest.as_ref().and_then(Place::whole);
        }
        for (index, successor) in term.kind.successors().into_iter().enumerate() {
            let mut state = state.clone();
            if index == 0
                && let Some(dest) = success
            {
                state[dest.index()] = InitState::Init;
            }
            let changed = match &mut init_in[successor.index()] {
                slot @ None => {
                    *slot = Some(state);
                    true
                }
                Some(existing) => {
                    let mut changed = false;
                    for (slot, incoming) in existing.iter_mut().zip(state) {
                        let joined = slot.join(incoming);
                        if joined != *slot {
                            *slot = joined;
                            changed = true;
                        }
                    }
                    changed
                }
            };
            if changed && !queued[successor.index()] {
                queued[successor.index()] = true;
                worklist.push_back(successor);
            }
        }
    }
    init_in
}
