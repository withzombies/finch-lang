//! Follow every slot, cleanup and scope along all paths of a function.
//!
//! The first pass finds the state at the start of each block. The second
//! visits each block once, in source order, and reports what is wrong.

use std::collections::{BTreeMap, BTreeSet};

use finch_abi::symbols;
use finch_diagnostics::Span;

use crate::ir::{
    BasicBlock, BlockId, ExitActionId, HandoffMeta, LocalId, LocalKind, MirCallee, MirConst,
    MirFunction, MirModule, Operand, Place, Projection, Rvalue, Statement, StatementKind,
    Terminator, TerminatorKind,
};
use crate::passes::handoff::{Promotion, promotion_for};
use crate::pretty::format_place;

use super::state::{ArmState, BlockState, Dataflow, Flags, FlushState};
use super::{Reporter, SlotState, VerifyErrorKind, promotion, valid_promotion};

/// Report every violation on a path that can run.
pub(super) fn check(module: &MirModule, func: &MirFunction, report: &mut Reporter<'_>) {
    let mut flags = Flags::new();
    for (index, decl) in func.locals.iter().enumerate() {
        if let Some(tracked) = decl.kind.tracked_slot() {
            let flag = LocalId::new(index as u32);
            flags.entry(tracked).or_default().push(flag);
        }
    }
    let mut checker = Checker {
        module,
        func,
        flags,
        state: BlockState::entry(func),
        report: None,
    };
    let mut flow = Dataflow::new(func);
    while let Some(bb) = flow.worklist.pop_front() {
        flow.queued[bb.index()] = false;
        if let Some(state) = &flow.entries[bb.index()] {
            checker.state = state.clone();
            checker.block(&func.blocks[bb.index()], Some(&mut flow));
        }
    }

    // Report in source block order, even when loops needed repeated visits.
    // The fixed point is final. Consume each input and skip all edge updates.
    checker.report = Some(report);
    for (block, entry) in func.blocks.iter().zip(flow.entries) {
        if let Some(state) = entry {
            checker.state = state;
            checker.block(block, None);
        }
    }
}

/// The order of writes and releases inside one block.
#[derive(Default)]
struct Order {
    /// A release of `P` followed by an assignment to `P`, without another
    /// write or `StorageDead` in between, ran before the installation.
    released: BTreeMap<Place, (usize, Span)>,
    /// A replacement of a base can write its fields one by one. A release of
    /// a claim that came from the base, or from a sibling field, must not
    /// run between two of them.
    field_writes: Vec<(Place, usize)>,
    displaced: Vec<(Place, usize, Span)>,
    /// Places retained since the last assignment.
    retained: BTreeSet<Place>,
}

struct Checker<'a, 'r, 'f> {
    module: &'a MirModule,
    func: &'a MirFunction,
    flags: Flags,
    state: BlockState,
    /// Absent until the state at the start of every block is known.
    report: Option<&'r mut Reporter<'f>>,
}

impl Checker<'_, '_, '_> {
    fn error(&mut self, kind: VerifyErrorKind, message: impl FnOnce() -> String) {
        if let Some(report) = &mut self.report {
            report.error(kind, message());
        }
    }

    /// Report a release that ran too early, where it ran.
    fn early_release(&mut self, (index, span): (usize, Span), place: &Place, message: String) {
        if let Some(report) = &mut self.report {
            let here = (report.block, report.statement, report.span);
            report.at(here.0, Some(index), span);
            report.error(
                VerifyErrorKind::DisplacedRcDecBeforeWriteComplete {
                    place: place.clone(),
                },
                message,
            );
            report.at(here.0, here.1, here.2);
        }
    }

    fn set(&mut self, local: LocalId, value: SlotState) {
        self.state.overwrite(local, value, &self.flags);
    }

    fn move_out(&mut self, op: &Operand) {
        self.state.move_out(self.func, op, &self.flags);
    }

    fn read_operand(&mut self, op: &Operand) {
        if let Some(place) = op.place() {
            self.read(place);
        }
    }

    /// Ordinary Void reads carry no data. An explicit resource local at
    /// ArmExitAction still needs a successful acquisition, even for Void.
    fn read(&mut self, place: &Place) {
        if self.report.is_none() {
            return;
        }
        let indices = place.projections.iter().filter_map(|step| match step {
            Projection::Index(index) => Some(*index),
            _ => None,
        });
        for local in std::iter::once(place.local).chain(indices) {
            if !self.func.local_decl(local).is_some_and(|d| d.ty.is_void()) {
                self.initialized(local);
            }
        }
    }

    fn initialized(&mut self, local: LocalId) {
        // A weak slot starts empty, which is a value.
        if self.func.local_decl(local).is_some_and(|d| d.is_weak) {
            return;
        }
        match self.state.slots[local.index()] {
            SlotState::Init => {}
            SlotState::Moved => self.error(VerifyErrorKind::PostMoveUse { local }, || {
                format!("use of local `{local}` after its value was moved")
            }),
            SlotState::Uninit | SlotState::MaybeInit => {
                self.error(VerifyErrorKind::UninitializedRead { local }, || {
                    format!("read of uninitialized or conditionally initialized local `{local}`")
                });
            }
        }
    }

    fn block(&mut self, block: &BasicBlock, flow: Option<&mut Dataflow>) {
        let mut order = Order::default();
        for (index, stmt) in block.statements.iter().enumerate() {
            if let Some(report) = &mut self.report {
                report.at(block.id, Some(index), stmt.span);
            }
            self.statement(index, stmt, &mut order);
        }
        if let Some(term) = &block.terminator {
            if let Some(report) = &mut self.report {
                report.at(block.id, None, term.span);
            }
            self.terminator(block, term, flow);
        }
    }

    fn statement(&mut self, index: usize, stmt: &Statement, order: &mut Order) {
        match &stmt.kind {
            StatementKind::Assign { dest, value } => self.assign(index, dest, value, order),
            StatementKind::WeakStore { dest, value } => {
                self.read(dest);
                self.read_operand(value);
                self.move_out(value);
            }
            StatementKind::WeakClear(place)
            | StatementKind::MakeShared(place)
            | StatementKind::MakeSharedLeaves(place) => self.read(place),
            StatementKind::RcInc(place) => {
                self.read(place);
                // An explicit `RcInc` on a local means this local holds an independent
                // copied retain rather than an unretained displaced claim awaiting an
                // overwrite of its source place.
                if let Some(local) = place.whole() {
                    self.state.displaced_from.remove(&local);
                }
                order.retained.insert(place.clone());
            }
            StatementKind::RcDec { place, cyclic } => {
                self.read(place);
                self.release(index, stmt.span, place, order);
                // A cyclic `RcDec` can repopulate the local collector's suspect list!
                if *cyclic {
                    self.state.dirty_flush();
                }
            }
            StatementKind::FlushSuspects => self.state.flush_state = FlushState::Clean,
            StatementKind::ArmExitAction(id) => {
                let action = *id;
                let before =
                    std::mem::replace(&mut self.state.armed_actions[id.index()], ArmState::Armed);
                if before != ArmState::Unarmed {
                    self.error(VerifyErrorKind::DoubleArmExitAction { action }, || {
                        format!("exit action {id} is already armed on an incoming path")
                    });
                }
                let resource = self.func.exit_actions[id.index()].resource_local;
                if let Some(local) = resource {
                    self.initialized(local);
                }
                let guard = self.func.actor_guard;
                let allowed = self.state.pending_grants.arm(action, resource, guard);
                if !allowed
                    && before == ArmState::Unarmed
                    && let Some(report) = &mut self.report
                {
                    report.invalid("actor cleanup requires a granted turn on every incoming path");
                }
            }
            StatementKind::ConsumeExitAction(id) => {
                let action = *id;
                let before =
                    std::mem::replace(&mut self.state.armed_actions[id.index()], ArmState::Unarmed);
                if before != ArmState::Armed {
                    self.error(VerifyErrorKind::ConsumeUnarmedExitAction { action }, || {
                        format!("cannot consume exit action {id}: action is not definitely armed")
                    });
                }
            }
            StatementKind::SetCancelMask(masked) => self.state.cancel_masked = *masked,
            StatementKind::SetKeyCallback(begins) => self.state.key_callback = *begins,
            // See `taken`.
            StatementKind::Vacated(_) | StatementKind::Filled(_) => {}
            // Starting a fresh storage lifetime resets the slot. Neither marker
            // releases a claim.
            StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
                let local = *local;
                let ends = matches!(stmt.kind, StatementKind::StorageDead(_));
                if self.state.slots[local.index()].is_live()
                    && self.func.owns_claim(self.module, local)
                {
                    self.error(VerifyErrorKind::LeakedArcLocal { local }, || {
                        if ends {
                            format!("`StorageDead({local})` reached while owned ARC slot is still live")
                        } else {
                            format!("`StorageLive({local})` overwrites a live owned ARC slot without releasing it")
                        }
                    });
                }
                self.set(local, SlotState::Uninit);
                if ends {
                    self.state.displaced_from.remove(&local);
                }
                order.released.remove(&Place::local(local));
            }
            StatementKind::PollCheck => {
                if let Some(grant_block) = self.state.pending_grants.first() {
                    self.error(VerifyErrorKind::PollBeforeArmingGrant { grant_block }, || {
                        format!("`PollCheck` placed between committed grant from {grant_block} and `ArmExitAction`")
                    });
                }
                self.state.dirty_flush();
            }
        }
    }

    fn assign(&mut self, index: usize, dest: &Place, value: &Rvalue, order: &mut Order) {
        value.for_each_place(|place| self.read(place));
        let stashed = self.stashed_source(dest, value, order);
        order.retained.clear();
        value.for_each_operand(|op| self.move_out(op));
        // The base of a field has to exist.
        if !dest.is_local() {
            self.read(dest);
        }
        if self.report.is_some() {
            self.check_write_order(index, dest, order);
        }
        self.state.finish_write(dest);
        if let Some(source) = stashed {
            let waiting = self.state.displaced_from.entry(dest.local).or_default();
            waiting.insert(source);
        }

        let Some(local) = dest.whole() else { return };
        self.set(local, SlotState::Init);
        if let Some(decl) = self.func.local_decl(local)
            && let Some(tracked) = decl.kind.tracked_slot()
            && let Rvalue::Use(Operand::Const(MirConst::Bool(value))) = value
        {
            let tracked = self.state.slots[tracked.index()];
            let join = matches!(decl.kind, LocalKind::JoinFlag { .. });
            if (*value && tracked == SlotState::Init) || (!value && (join || !tracked.is_live())) {
                self.state.synced_flags.insert(local);
            } else if !value && tracked == SlotState::Init {
                self.state.pre_cleared_flags.insert(local);
            }
        }
    }

    /// `_old = Move(P)` or `_old = Copy(P)` keeps the claim of `P` while
    /// another value takes its place, unless `P` was retained for this copy.
    fn stashed_source(&self, dest: &Place, value: &Rvalue, order: &mut Order) -> Option<Place> {
        dest.whole()?;
        let (source, moved) = match value {
            Rvalue::Use(Operand::Copy(place)) => (place, false),
            Rvalue::Use(Operand::Move(place)) => (place, true),
            _ => return None,
        };
        if !moved && (source.is_array_element() || order.retained.contains(source)) {
            return None;
        }
        // A whole local counts only if it is moved out of a variable that
        // another value could overwrite.
        let replaceable = !source.is_local()
            || moved
                && self
                    .func
                    .local_decl(source.local)
                    .is_some_and(|d| d.is_mutable && d.kind != LocalKind::Temp);
        let counted = self
            .module
            .place_ty_ref(self.func, source)
            .is_some_and(|ty| ty.needs_arc(self.module));
        (replaceable && counted).then(|| source.clone())
    }

    fn check_write_order(&mut self, index: usize, dest: &Place, order: &mut Order) {
        if let Some(at) = order.released.remove(dest) {
            let place = format_place(dest);
            let message =
                format!("displaced `RcDec({place})` executed before destination write completed");
            self.early_release(at, dest, message);
        }
        // A release between two sibling writes splits one replacement.
        let Some(parent) = dest.parent() else { return };
        for (origin, at, span) in &order.displaced {
            let sibling = |(write, index): &(Place, usize)| {
                index < at
                    && write != dest
                    && write.projections.len() == dest.projections.len()
                    && parent.is_prefix_of(write)
            };
            if parent.is_prefix_of(origin) && order.field_writes.iter().any(sibling) {
                let message = format!(
                    "displaced `RcDec` for `{}` ran between field writes of `{}`",
                    format_place(origin),
                    format_place(&parent)
                );
                self.early_release((*at, *span), &parent, message);
            }
        }
        order.field_writes.push((dest.clone(), index));
    }

    /// Releasing a temporary that holds the claim of a place must wait until
    /// that place has its new value.
    fn release(&mut self, index: usize, span: Span, place: &Place, order: &mut Order) {
        let Some(local) = place.whole() else {
            // Reject a later overwrite of the same field in this block.
            order.released.insert(place.clone(), (index, span));
            order.displaced.push((place.clone(), index, span));
            return;
        };
        for origin in self
            .state
            .displaced_from
            .remove(&local)
            .into_iter()
            .flatten()
        {
            if self.report.is_none() {
                break;
            }
            if origin.is_local() {
                // Catch a later overwrite of the whole local in this block.
                order.released.insert(origin, (index, span));
            } else {
                let from = format_place(&origin);
                let message = format!(
                    "displaced `RcDec({})` (from `{from}`) ran before `{from}` was overwritten",
                    format_place(place)
                );
                self.early_release((index, span), &origin, message);
                order.displaced.push((origin, index, span));
            }
        }
        self.set(local, SlotState::Uninit);
    }

    fn terminator(&mut self, block: &BasicBlock, term: &Terminator, flow: Option<&mut Dataflow>) {
        match &term.kind {
            TerminatorKind::Goto(target) => {
                if let Some(flow) = flow {
                    flow.propagate(*target, &self.state);
                }
            }
            TerminatorKind::SwitchInt {
                discr,
                targets,
                otherwise,
            } => {
                self.read_operand(discr);
                if let Some(flow) = flow {
                    self.switch(discr, targets, *otherwise, flow);
                }
            }
            TerminatorKind::Return => self.exit(true, None),
            TerminatorKind::PropagateError { error } => {
                if let Some(op) = error {
                    self.read_operand(op);
                    self.move_out(op);
                }
                let moved = error.as_ref().and_then(Operand::place);
                self.exit(false, moved.and_then(Place::whole));
            }
            TerminatorKind::PropagateCancel => self.exit(false, None),
            TerminatorKind::Trap { .. } | TerminatorKind::Unreachable => {}
            TerminatorKind::Call { .. } => self.call(block, &term.kind, flow),
        }
    }

    fn switch(
        &mut self,
        discr: &Operand,
        targets: &[(i128, BlockId)],
        otherwise: BlockId,
        flow: &mut Dataflow,
    ) {
        // A fresh join may still replace an owned result from a prior
        // iteration. Only the drop flag can rule out that old claim.
        let tracked = discr.place().and_then(Place::whole).and_then(|flag| {
            if !self.state.synced_flags.contains(&flag) {
                return None;
            }
            let kind = self.func.local_decl(flag)?.kind;
            let index = kind.tracked_slot()?.index();
            let on_false = match kind {
                LocalKind::DropFlag { .. } => SlotState::Uninit,
                _ => self.state.slots[index],
            };
            Some((index, on_false))
        });
        self.move_out(discr);
        let refinement = tracked.map(|(at, on_false)| (at, self.state.slots[at], on_false));
        let mut has_true_arm = false;
        let mut has_false_arm = false;
        for &(value, target) in targets {
            if let Some((at, old, on_false)) = refinement {
                self.state.slots[at] = match value {
                    1 => {
                        has_true_arm = true;
                        SlotState::Init
                    }
                    0 => {
                        has_false_arm = true;
                        on_false
                    }
                    _ => old,
                };
            }
            flow.propagate(target, &self.state);
        }
        if let Some((at, old, on_false)) = refinement {
            self.state.slots[at] = match (has_true_arm, has_false_arm) {
                (true, false) => on_false,
                (false, true) => SlotState::Init,
                _ => old,
            };
        }
        flow.propagate(otherwise, &self.state);
    }

    fn call(&mut self, block: &BasicBlock, term: &TerminatorKind, flow: Option<&mut Dataflow>) {
        let TerminatorKind::Call {
            callee,
            args,
            dest,
            ok,
            err,
            cancel,
            commits_grant,
            handoff,
        } = term
        else {
            return;
        };
        if let MirCallee::Closure(place) | MirCallee::FnPtr(place) = callee {
            self.read(place);
        }
        // A runtime call may park even if it has no cancellation edge.
        if let Some(grant_block) = self.state.pending_grants.before_call(callee, *cancel) {
            self.error(VerifyErrorKind::PollBeforeArmingGrant { grant_block }, || {
                format!("cancellable/parking call placed between committed grant from {grant_block} and `ArmExitAction`")
            });
        }
        for arg in args {
            self.read_operand(arg);
        }
        self.handoff(block, callee, args, handoff.as_deref());

        // The callee owns a moved argument on every exit.
        for arg in args {
            self.move_out(arg);
        }
        let runtime = callee.runtime_name();
        if runtime == Some(symbols::RT_SCOPE_DRAIN)
            && let Some(scope) = args.first().and_then(Operand::place)
            && let Some(scope) = scope.whole()
        {
            self.state.active_scopes.remove(&scope);
        }
        if !matches!(
            runtime,
            Some(
                symbols::RT_MAKE_SHARED
                    | symbols::RT_MAKE_SHARED_LEAVES
                    | symbols::RT_FLUSH_SUSPECTS
            )
        ) {
            self.state.dirty_flush();
        }
        if let Some(place) = dest
            && !place.is_local()
        {
            self.read(place);
        }

        let Some(flow) = flow else { return };
        // Only the success edge has the result, a new scope or a grant.
        // Failure edges still need the state after argument consumption.
        // Single-successor calls can update this block's scratch in place.
        let failure = (err.is_some() || cancel.is_some()).then(|| self.state.clone());
        if let Some(place) = dest {
            if let Some(local) = place.whole() {
                self.set(local, SlotState::Init);
                if runtime == Some(symbols::RT_SCOPE_BEGIN) {
                    self.state.active_scopes.insert(local);
                }
            }
            self.state.finish_write(place);
        }
        if *commits_grant {
            let grants = &mut self.state.pending_grants;
            grants.commit(block.id, runtime, args, dest.as_ref());
        }
        flow.propagate(*ok, &self.state);
        if let Some(failure) = failure {
            for target in err.iter().chain(cancel) {
                flow.propagate(*target, &failure);
            }
        }
    }

    /// Before another task sees an argument, its old aliases must be gone,
    /// suspects flushed and the value promoted.
    fn handoff(
        &mut self,
        block: &BasicBlock,
        callee: &MirCallee,
        args: &[Operand],
        meta: Option<&HandoffMeta>,
    ) {
        if self.report.is_none() {
            return;
        }
        let (module, func) = (self.module, self.func);
        for arg in callee.handoff_args(module, func, args, meta).iter() {
            let mut needs_flush = arg.relies_on_drain;
            for &alias in &arg.aliases {
                // The alias can be a cyclic owner of an acyclic buffer.
                if let Some(decl) = func.local_decl(alias) {
                    needs_flush |= decl.ty.reaches_cycle(module) || decl.ty.can_cycle(module);
                }
                let slot = self.state.slots.get(alias.index());
                if slot.is_some_and(|slot| slot.is_live()) {
                    self.error(VerifyErrorKind::LiveAliasAtHandoff { alias }, || {
                        format!("transferred alias `{alias}` is still live at cross-task handoff (must be `RcDec` + `StorageDead` before `FlushSuspects`)")
                    });
                }
            }
            let index = arg.arg_index;
            if let Some(op) = args.get(index)
                && let Some(ty) = module.operand_ty(func, op)
            {
                needs_flush |= ty.reaches_cycle(module);
                let expected = promotion_for(
                    callee.publication(),
                    arg,
                    || ty.needs_arc(module),
                    || ty.has_shareable_leaves(module),
                );
                let promotions = block.statements.iter().rev().map(promotion);
                if !valid_promotion(promotions, op.place(), expected)
                    && let Some(report) = &mut self.report
                {
                    let operation = match expected {
                        Some(Promotion::Whole) => "`MakeShared`",
                        Some(Promotion::Leaves) => "`MakeSharedLeaves`",
                        None => "no promotion",
                    };
                    report.invalid(format!(
                        "argument #{index} requires {operation} in the final promotion group before handoff"
                    ));
                }
            }
            match self.state.flush_state {
                FlushState::NotFlushed if needs_flush => {
                    self.error(VerifyErrorKind::MissingFlushSuspects { arg_index: index }, || {
                        format!("cross-task publication of argument #{index} requires `FlushSuspects` before handoff")
                    });
                }
                FlushState::DirtyAfterFlush if needs_flush => {
                    self.error(VerifyErrorKind::EffectAfterFlushSuspects, || {
                        "candidate-producing `RcDec` or `PollCheck` intervened after `FlushSuspects` before cross-task handoff".into()
                    });
                }
                _ => {}
            }
        }
    }

    /// Nothing may be left when the function ends: no grant without a
    /// cleanup, no claim, no armed action, no running child and no mask.
    fn exit(&mut self, returns: bool, moved_error: Option<LocalId>) {
        let Some(report) = self.report.as_deref_mut() else {
            return;
        };
        let (func, state) = (self.func, &self.state);
        if let Some(grant_block) = state.pending_grants.first() {
            report.error(VerifyErrorKind::PollBeforeArmingGrant { grant_block }, format!(
                "function exits while committed grant from {grant_block} has not been armed with `ArmExitAction`"
            ));
        }
        if returns
            && !func.return_ty.is_void()
            && state.slots[LocalId::RETURN_PLACE.index()] != SlotState::Init
        {
            report.error(
                VerifyErrorKind::UninitializedReturnSlot,
                "function returns normally without definitely initializing `_0`",
            );
        }
        for (index, decl) in func.locals.iter().enumerate() {
            let local = LocalId::new(index as u32);
            let leaves = (returns && local == LocalId::RETURN_PLACE) || moved_error == Some(local);
            if state.slots[index].is_live()
                && !leaves
                && !func.borrowed_params.contains(&local)
                && decl.owns_claim(self.module)
            {
                report.error(
                    VerifyErrorKind::LeakedArcLocal { local },
                    format!("owned ARC local `{local}` is still live at function exit"),
                );
            }
        }
        for (index, &arm) in state.armed_actions.iter().enumerate() {
            if arm != ArmState::Unarmed {
                let action = ExitActionId::new(index as u32);
                report.error(
                    VerifyErrorKind::UnconsumedExitAction { action },
                    format!("armed exit action {action} was not consumed before exit"),
                );
            }
        }
        for &scope_local in &state.active_scopes {
            report.error(VerifyErrorKind::UndrainedChildScope { scope_local }, format!(
                "child scope `{scope_local}` was started with `rt_scope_begin` but not drained before exit"
            ));
        }
        if state.key_callback {
            report.error(
                VerifyErrorKind::UnbalancedCancelMask,
                "function exited while it holds back a cancellation (`SetKeyCallback(true)`)",
            );
        }
        // Only a cleanup function may leave with the mask set.
        if !func.is_exit_action && state.cancel_masked {
            report.error(
                VerifyErrorKind::UnbalancedCancelMask,
                "function exited with cancellation mask still active (`SetCancelMask(true)`)",
            );
        }
    }
}
