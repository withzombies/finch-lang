//! Turn the last read of a counted value into a move, so that its claim goes
//! to the new owner without a retain and a release.

use std::collections::{BTreeMap, BTreeSet};

use crate::ir::{
    LocalId, LocalKind, MirCallee, MirFunction, MirModule, Operand, Place, Projection, Rvalue,
    StatementKind, TerminatorKind,
};

use super::arc_elaborate::{CallConventions, InitState, apply_statement, compute_init_states};

/// Turn every last use in `func` into a move, except where the old value of a
/// variable has to stay until its replacement is stored. Returns how many
/// moves there are. Every pass that counts references starts from this result,
/// so the two steps are not available on their own.
pub(super) fn move_last_uses(
    module: &MirModule,
    func: &mut MirFunction,
    calls: &CallConventions,
) -> usize {
    let live_out = compute_live_out(func);
    let promoted = promote_with_live_out(module, func, calls, &live_out, None);
    promoted.saturating_sub(keep_replaced_until_written(module, func))
}

/// Recorded operand position promoted from `Copy` to `Move` during temporary analysis.
pub(super) enum PromotedSite {
    TermArg {
        bb: usize,
        arg_idx: usize,
    },
    TermError {
        bb: usize,
    },
    Stmt {
        bb: usize,
        stmt_idx: usize,
        op_ord: usize,
    },
}

/// Temporarily applies default-convention last-use `Copy -> Move` promotion on `func`
/// without cloning `MirFunction`, invokes `f(func, &live_out)`, and restores every
/// promoted operand back to `Operand::Copy`.
pub(super) fn with_temporary_last_use_moves<R>(
    module: &MirModule,
    func: &mut MirFunction,
    calls: &CallConventions,
    f: impl FnOnce(&MirFunction, &[BTreeSet<LocalId>]) -> R,
) -> R {
    let live_out = compute_live_out(func);
    let mut sites = Vec::new();
    promote_with_live_out(module, func, calls, &live_out, Some(&mut sites));
    keep_replaced_until_written(module, func);
    let result = f(func, &live_out);
    for site in sites {
        match site {
            PromotedSite::TermArg { bb, arg_idx } => {
                if let Some(TerminatorKind::Call { args, .. }) = func
                    .blocks
                    .get_mut(bb)
                    .and_then(|b| b.terminator.as_mut())
                    .map(|t| &mut t.kind)
                    && let Some(op) = args.get_mut(arg_idx)
                {
                    restore_copy(op);
                }
            }
            PromotedSite::TermError { bb } => {
                if let Some(TerminatorKind::PropagateError { error: Some(op) }) = func
                    .blocks
                    .get_mut(bb)
                    .and_then(|b| b.terminator.as_mut())
                    .map(|t| &mut t.kind)
                {
                    restore_copy(op);
                }
            }
            PromotedSite::Stmt {
                bb,
                stmt_idx,
                op_ord,
            } => {
                if let Some(stmt) = func
                    .blocks
                    .get_mut(bb)
                    .and_then(|b| b.statements.get_mut(stmt_idx))
                {
                    match &mut stmt.kind {
                        StatementKind::Assign { value, .. } => {
                            let mut cur = 0usize;
                            value.for_each_operand_mut(|op| {
                                if cur == op_ord {
                                    restore_copy(op);
                                }
                                cur += 1;
                            });
                        }
                        StatementKind::WeakStore { value, .. } if op_ord == 0 => {
                            restore_copy(value);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    result
}

fn restore_copy(op: &mut Operand) {
    if let Operand::Move(place) = op {
        *op = Operand::Copy(place.clone());
    }
}

/// Promote every last use in `func` and return how many there were.
fn promote_with_live_out(
    module: &MirModule,
    func: &mut MirFunction,
    calls: &CallConventions,
    live_out: &[BTreeSet<LocalId>],
    mut recorded: Option<&mut Vec<PromotedSite>>,
) -> usize {
    let mut last = LastUse {
        claims: func.locals.iter().map(|d| d.owns_claim(module)).collect(),
        pinned: pinned_locals(module, func),
        promoted: 0,
    };
    let lent = func
        .blocks
        .iter()
        .map(|block| match block.terminator.as_ref().map(|t| &t.kind) {
            Some(TerminatorKind::Call { callee, args, .. }) => (0..args.len())
                .map(|index| calls.lends(module, callee, index))
                .collect(),
            _ => Vec::new(),
        });
    let lent: Vec<Vec<bool>> = lent.collect();
    // Reuse one live set per block. Replacing Copy with Move preserves the
    // place read, so both have the same backwards liveness transfer.
    for (bb_idx, ((block, live_ref), lent)) in func
        .blocks
        .iter_mut()
        .zip(live_out.iter())
        .zip(lent)
        .enumerate()
    {
        let mut live = live_ref.clone();
        if let Some(term) = &mut block.terminator {
            match &mut term.kind {
                TerminatorKind::Call { callee, args, .. } => {
                    // The callee reads a borrowed argument and its own place
                    // after it takes the others.
                    let is_boxed = matches!(callee, MirCallee::DynamicWitness { .. });
                    let mut uses = Uses::new();
                    let mut kept = BTreeSet::new();
                    for (index, arg) in args.iter().enumerate() {
                        if let Some(p) = arg.place() {
                            *uses.entry(p.local).or_insert(0) += 1;
                            if lent[index] || !calls.consumes(callee, index) {
                                kept.insert(p.local);
                            }
                        }
                    }
                    // The caller holds a lent argument until the call returns.
                    // After its last use it is released there, and not at
                    // the end of the function. If a call gets the same value
                    // more than once, the first lent use holds it: parameters
                    // end from the last to the first, so that one ends last.
                    let mut held = BTreeMap::new();
                    for (index, arg) in args.iter().enumerate() {
                        if let Some(local) = arg.place().and_then(Place::whole)
                            && lent[index]
                            && !(is_boxed && index == 0)
                        {
                            held.entry(local).or_insert(index);
                        }
                    }
                    if let MirCallee::Closure(p) | MirCallee::FnPtr(p) = callee {
                        kept.insert(p.local);
                        held.remove(&p.local);
                    }
                    for (index, arg) in args.iter_mut().enumerate() {
                        let before = last.promoted;
                        if arg.place().and_then(|p| held.get(&p.local)) == Some(&index) {
                            last.operand(arg, &live, |_| false, &mut Uses::new());
                        } else {
                            last.operand(arg, &live, |local| kept.contains(&local), &mut uses);
                        }
                        if last.promoted > before
                            && let Some(sites) = recorded.as_deref_mut()
                        {
                            sites.push(PromotedSite::TermArg {
                                bb: bb_idx,
                                arg_idx: index,
                            });
                        }
                    }
                }
                TerminatorKind::PropagateError { error: Some(op) } => {
                    let before = last.promoted;
                    last.operand(op, &live, |_| false, &mut Uses::new());
                    if last.promoted > before
                        && let Some(sites) = recorded.as_deref_mut()
                    {
                        sites.push(PromotedSite::TermError { bb: bb_idx });
                    }
                }
                _ => {}
            }
            transfer_terminator(&term.kind, &mut live);
        }

        // A short-lived snapshot can be the last read of the old value
        // in `x = x.copy(...)`. Moving x into it would release x before
        // installing its replacement. Keep a distinct claim for that read.
        let mut snapshots = BTreeSet::new();
        for (stmt_idx, stmt) in block.statements.iter_mut().enumerate().rev() {
            match &mut stmt.kind {
                StatementKind::RcDec { place, .. } if place.is_local() => {
                    snapshots.insert(place.local);
                }
                StatementKind::Assign {
                    dest,
                    value: Rvalue::Use(Operand::Copy(_)),
                } if dest.is_local() && snapshots.remove(&dest.local) => {}
                StatementKind::Assign { dest, value } => {
                    // Keep operand evaluation order within the instruction.
                    // Only the last use may consume a repeated operand. Also
                    // preserve the destination for projections and x = x.
                    let mut uses = Uses::new();
                    value.for_each_place(|p| *uses.entry(p.local).or_insert(0) += 1);
                    let mut op_ord = 0usize;
                    value.for_each_operand_mut(|op| {
                        let before = last.promoted;
                        last.operand(op, &live, |local| local == dest.local, &mut uses);
                        if last.promoted > before
                            && let Some(sites) = recorded.as_deref_mut()
                        {
                            sites.push(PromotedSite::Stmt {
                                bb: bb_idx,
                                stmt_idx,
                                op_ord,
                            });
                        }
                        op_ord += 1;
                    });
                }
                StatementKind::WeakStore { dest, value } => {
                    let keeps = |local| local == dest.local;
                    let before = last.promoted;
                    last.operand(value, &live, keeps, &mut Uses::new());
                    if last.promoted > before
                        && let Some(sites) = recorded.as_deref_mut()
                    {
                        sites.push(PromotedSite::Stmt {
                            bb: bb_idx,
                            stmt_idx,
                            op_ord: 0,
                        });
                    }
                }
                _ => {}
            }
            transfer_statement(&stmt.kind, &mut live);
        }
    }
    last.promoted
}

/// In `x = x.map { ... }` the call saves `x` and ends that snapshot before the
/// result is stored. Moving `x` into the snapshot would release the old value
/// before its replacement is in place. Give such a snapshot a claim of its own
/// and return how many moves this took back.
///
/// If the call consumes the snapshot, nothing is left to release at its end.
/// Then the move stays, so that `x = x.appending(y)` can reuse the storage.
fn keep_replaced_until_written(module: &MirModule, func: &mut MirFunction) -> usize {
    let claims: Vec<_> = func.locals.iter().map(|d| d.owns_claim(module)).collect();
    // The snapshot and the local that it took its value from.
    let snapshot = |kind: &StatementKind| match kind {
        StatementKind::Assign {
            dest,
            value: Rvalue::Use(value),
        } => Some((
            dest.whole()?,
            value.moved().filter(|source| claims[source.index()])?,
        )),
        _ => None,
    };
    let sources: BTreeMap<_, _> = func
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .filter_map(|stmt| snapshot(&stmt.kind))
        .collect();
    let ends_one =
        func.blocks.iter().flat_map(|block| &block.statements).any(
            |stmt| matches!(&stmt.kind, StatementKind::StorageDead(l) if sources.contains_key(l)),
        );
    if !ends_one {
        return 0;
    }

    let mut early = BTreeSet::new();
    for (block, state) in func.blocks.iter().zip(compute_init_states(module, func)) {
        let Some(mut state) = state else { continue };
        let mut ended = BTreeMap::new();
        for stmt in &block.statements {
            match &stmt.kind {
                StatementKind::StorageDead(local) if state[local.index()] != InitState::Uninit => {
                    if let Some(source) = sources.get(local) {
                        ended.insert(*source, *local);
                    }
                }
                StatementKind::Assign { dest, .. } if dest.is_local() => {
                    early.extend(ended.remove(&dest.local).map(|local| (local, dest.local)));
                }
                _ => {}
            }
            apply_statement(&claims, &stmt.kind, &mut state);
        }
    }

    let mut kept = 0;
    for stmt in func.blocks.iter_mut().flat_map(|b| &mut b.statements) {
        if let Some(pair) = snapshot(&stmt.kind)
            && early.contains(&pair)
            && let StatementKind::Assign { value, .. } = &mut stmt.kind
        {
            *value = Rvalue::Use(Operand::copy_local(pair.1));
            kept += 1;
        }
    }
    kept
}

/// How often the rest of an instruction reads each local.
type Uses = BTreeMap<LocalId, usize>;

struct LastUse {
    /// Which locals own a counted reference.
    claims: Vec<bool>,
    pinned: BTreeSet<LocalId>,
    promoted: usize,
}

impl LastUse {
    fn operand(
        &mut self,
        op: &mut Operand,
        live_after: &BTreeSet<LocalId>,
        keeps: impl Fn(LocalId) -> bool,
        remaining: &mut Uses,
    ) {
        let Some(place) = op.place() else { return };
        let left = remaining.get_mut(&place.local).map_or(0, |count| {
            *count = count.saturating_sub(1);
            *count
        });
        if let Operand::Copy(place) = op
            && let Some(local) = place.whole()
            && left == 0
            && self.claims[local.index()]
            && !live_after.contains(&local)
            && !self.pinned.contains(&local)
            && !keeps(local)
        {
            *op = Operand::move_local(local);
            self.promoted += 1;
        }
    }
}

fn pinned_locals(module: &MirModule, func: &MirFunction) -> BTreeSet<LocalId> {
    // Locals pinned live for `scoped` `onExit` actions or user-declared `Drop`
    // resource bindings cannot be last-use-moved out before `ConsumeExitAction`,
    // explicit reassignment, or scope exit (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`).
    let mut pinned: BTreeSet<LocalId> = func
        .exit_actions
        .iter()
        .filter_map(|ea| ea.resource_local)
        .collect();
    pinned.extend(&func.borrowed_params);
    for (idx, decl) in func.locals.iter().enumerate() {
        // A read can be the last use in the dataflow graph without
        // being the end of a named binding's observable lifetime. A local that
        // the compiler made, such as the result of `map`, has no name.
        let named = decl.kind == LocalKind::User && decl.name.is_some();
        if named && module.release_is_visible(&decl.ty) {
            pinned.insert(LocalId::new(idx as u32));
        }
    }

    // A handoff retires its own aliases. Last-use promotion cannot move one
    // of them away first, even if no other instruction reads it.
    for (_, meta) in func.handoffs() {
        for arg in &meta.args {
            pinned.extend(&arg.aliases);
        }
    }
    pinned
}

pub(super) fn compute_live_out(func: &MirFunction) -> Vec<BTreeSet<LocalId>> {
    let n = func.blocks.len();
    let mut live_in = vec![BTreeSet::new(); n];
    let mut live_out = vec![BTreeSet::new(); n];

    let mut changed = true;
    while changed {
        changed = false;
        for b_idx in (0..n).rev() {
            let block = &func.blocks[b_idx];
            let mut out = BTreeSet::new();
            if let Some(term) = &block.terminator {
                for succ in term.kind.successors() {
                    if let Some(succ_in) = live_in.get(succ.index()) {
                        out.extend(succ_in.iter().copied());
                    }
                }
            }

            let mut cur = out.clone();
            if let Some(term) = &block.terminator {
                transfer_terminator(&term.kind, &mut cur);
            }
            for stmt in block.statements.iter().rev() {
                transfer_statement(&stmt.kind, &mut cur);
            }

            if out != live_out[b_idx] {
                live_out[b_idx] = out;
                changed = true;
            }
            if cur != live_in[b_idx] {
                live_in[b_idx] = cur;
                changed = true;
            }
        }
    }

    live_out
}

pub(super) fn transfer_statement(kind: &StatementKind, live: &mut BTreeSet<LocalId>) {
    match kind {
        StatementKind::Assign { dest, value } if dest.is_local() => {
            live.remove(&dest.local);
            value.for_each_place(|p| add_place_uses(p, live));
        }
        StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
            live.remove(local);
        }
        _ => kind.for_each_place(|p| add_place_uses(p, live)),
    }
}

pub(super) fn transfer_terminator(kind: &TerminatorKind, live: &mut BTreeSet<LocalId>) {
    match kind {
        TerminatorKind::Call { dest, callee, .. } => {
            match dest {
                Some(dest) if dest.is_local() => {
                    live.remove(&dest.local);
                }
                Some(dest) => add_place_uses(dest, live),
                None => {}
            }
            if let MirCallee::Closure(p) | MirCallee::FnPtr(p) = callee {
                add_place_uses(p, live);
            }
        }
        TerminatorKind::Return => {
            live.insert(LocalId::RETURN_PLACE);
        }
        _ => {}
    }
    kind.for_each_operand(|op| {
        if let Some(p) = op.place() {
            add_place_uses(p, live);
        }
    });
}

fn add_place_uses(place: &Place, live: &mut BTreeSet<LocalId>) {
    live.insert(place.local);
    for proj in &place.projections {
        if let Projection::Index(idx) = proj {
            live.insert(*idx);
        }
    }
}
