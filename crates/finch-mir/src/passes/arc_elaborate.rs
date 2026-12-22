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

use crate::ir::{
    BlockId, FuncId, HandoffMeta, HandoffMode, LocalId, LocalKind, MirCallee, MirConst,
    MirFunction, MirModule, MirType, Operand, Place, Projection, Rvalue, ScopeId, Statement,
    StatementKind, Terminator, TerminatorKind,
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
    let mut stats = ArcElaborateStats::default();
    let orig_local_count = func.locals.len();

    // 1. Promote last-use copies first so the forward analysis sees moves on
    // every path, including a last use on just one branch of a conditional.
    promote_last_use_copies(module, func, calls, &mut stats);

    // 2. Forward initialization analysis over the post-promotion CFG.
    let (init_in, maybe_init_locals) = compute_init_states(module, func);

    // 3. Allocate `DropFlag` locals for every ARC local that reaches `MaybeInit`.
    let mut drop_flags: BTreeMap<LocalId, LocalId> = BTreeMap::new();
    for local in maybe_init_locals {
        if local == LocalId::RETURN_PLACE || !local_needs_arc(module, func, local) {
            continue;
        }
        let decl_span = func.locals[local.index()].span;
        let decl_scope = func.locals[local.index()].scope;
        let flag = func.add_local(
            MirType::Bool,
            LocalKind::DropFlag { tracked: local },
            true,
            Some(format!("drop_flag_{}", local.raw())),
            decl_span,
            decl_scope,
        );
        drop_flags.insert(local, flag);
        stats.drop_flags_materialized += 1;
    }

    // Initialize drop flags at the start of `bb0`.
    if !drop_flags.is_empty() {
        let mut init_stmts = Vec::with_capacity(drop_flags.len());
        for (&tracked, &flag) in &drop_flags {
            let is_param = func.params.contains(&tracked);
            init_stmts.push(Statement::assign(
                Place::local(flag),
                Rvalue::Use(Operand::const_bool(is_param)),
                func.span,
            ));
        }
        init_stmts.append(&mut func.blocks[BlockId::ENTRY.index()].statements);
        func.blocks[BlockId::ENTRY.index()].statements = init_stmts;
    }

    // Track post-call landing-pad actions (`RcDec` of borrowed `Move` args, strict
    // replacement of overwritten initialized `dest` locals, and `drop_flag = true` sets).
    let mut call_edge_actions: Vec<CallEdgeAction> = Vec::new();

    // 4. Elaborate each original basic block.
    for (b_idx, incoming) in init_in.into_iter().enumerate() {
        let bb = BlockId::new(b_idx as u32);
        let Some(mut cur_init) = incoming else {
            continue; // Unreachable block.
        };

        let old_stmts = std::mem::take(&mut func.blocks[b_idx].statements);
        let old_term = func.blocks[b_idx].terminator.take();

        let mut active_bb = bb;

        for stmt in old_stmts {
            // Skip synthetic `drop_flag` initializations we just prepended in `bb0`.
            if b_idx == BlockId::ENTRY.index()
                && let StatementKind::Assign { dest, .. } = &stmt.kind
                && dest.is_local()
                && dest.local.index() >= orig_local_count
            {
                func.blocks[active_bb.index()].statements.push(stmt);
                continue;
            }

            let span = stmt.span;

            match stmt.kind {
                StatementKind::Assign { dest, value } => {
                    // rt_array_set borrows its input. A plain read needs neither a
                    // retain nor a temporary. A subscript read already yields +1.
                    if dest.is_array_element()
                        && let Rvalue::Use(Operand::Copy(src)) = &value
                        && !src.is_array_element()
                        && !module.place_is_weak(func, src)
                    {
                        func.blocks[active_bb.index()]
                            .statements
                            .push(Statement::assign(dest, value, span));
                        continue;
                    }
                    let mut pre_stmts = Vec::new();
                    let mut post_move_flag_clears = Vec::new();
                    value.for_each_operand(|op| {
                        elaborate_operand(
                            module,
                            func,
                            op,
                            &mut cur_init,
                            &drop_flags,
                            span,
                            &mut pre_stmts,
                            &mut post_move_flag_clears,
                            &mut stats,
                        );
                    });

                    func.blocks[active_bb.index()].statements.extend(pre_stmts);

                    // Strict replacement ordering if the destination holds a live or possibly live ARC value.
                    let dest_arc_ty = if !module.place_is_weak(func, &dest) {
                        module
                            .place_ty(func, &dest)
                            .filter(|ty| ty.needs_arc(module))
                    } else {
                        None
                    };

                    if let Some(d_ty) = dest_arc_ty {
                        let scope = func.locals[dest.local.index()].scope;
                        if dest.is_array_element() {
                            // rt_array_set retains its own copy and releases the old
                            // element after installation. Drop only the RHS claim.
                            // Borrow a moved local directly to avoid a second owner.
                            let cyclic = d_ty.reaches_cycle(module);
                            let (rhs, fresh) = match value {
                                Rvalue::Use(Operand::Move(src)) if src.is_local() => {
                                    (src.local, false)
                                }
                                value => {
                                    let tmp = func.add_local(
                                        d_ty,
                                        LocalKind::Temp,
                                        false,
                                        None,
                                        span,
                                        scope,
                                    );
                                    func.blocks[active_bb.index()]
                                        .statements
                                        .push(Statement::assign(Place::local(tmp), value, span));
                                    (tmp, true)
                                }
                            };
                            let stmts = &mut func.blocks[active_bb.index()].statements;
                            stmts.push(Statement::assign(
                                dest,
                                Rvalue::Use(Operand::copy_local(rhs)),
                                span,
                            ));
                            stmts.push(Statement::rc_dec(Place::local(rhs), cyclic, span));
                            stmts.extend(post_move_flag_clears);
                            if fresh {
                                stmts.push(Statement::new(StatementKind::StorageDead(rhs), span));
                            }
                        } else {
                            let local = dest.is_local().then_some(dest.local);
                            let previous = local.map_or(InitState::Init, |id| cur_init[id.index()]);
                            // Keep the common first assignment in place. Other
                            // writes must finish evaluating before touching dest.
                            let staged = if previous == InitState::Uninit {
                                None
                            } else {
                                Some(func.add_local(
                                    d_ty,
                                    LocalKind::Temp,
                                    true,
                                    Some("replace_new".into()),
                                    span,
                                    scope,
                                ))
                            };
                            let target = staged.map_or_else(|| dest.clone(), Place::local);
                            let stmts = &mut func.blocks[active_bb.index()].statements;
                            stmts.push(Statement::assign(target, value, span));
                            stmts.extend(post_move_flag_clears);
                            if let Some(value) = staged {
                                let write = PendingWrite {
                                    dest,
                                    value,
                                    previous,
                                };
                                active_bb = write.commit(
                                    module,
                                    func,
                                    active_bb,
                                    &drop_flags,
                                    span,
                                    &mut stats,
                                );
                            }
                            if let Some(local) = local {
                                cur_init[local.index()] = InitState::Init;
                                if let Some(&flag) = drop_flags.get(&local) {
                                    func.blocks[active_bb.index()]
                                        .statements
                                        .push(set_flag(flag, true, span));
                                }
                            }
                        }
                    } else {
                        // Non-ARC destination (or weak property): keep assignment directly.
                        let d_local = dest.is_local().then_some(dest.local);
                        func.blocks[active_bb.index()]
                            .statements
                            .push(Statement::assign(dest, value, span));
                        func.blocks[active_bb.index()]
                            .statements
                            .extend(post_move_flag_clears);
                        if let Some(dl) = d_local {
                            cur_init[dl.index()] = InitState::Init;
                        }
                    }
                }
                StatementKind::WeakStore { dest, value } => {
                    let mut pre_stmts = Vec::new();
                    let mut post_clears = Vec::new();
                    elaborate_operand(
                        module,
                        func,
                        &value,
                        &mut cur_init,
                        &drop_flags,
                        span,
                        &mut pre_stmts,
                        &mut post_clears,
                        &mut stats,
                    );
                    func.blocks[active_bb.index()].statements.extend(pre_stmts);
                    func.blocks[active_bb.index()]
                        .statements
                        .push(Statement::new(
                            StatementKind::WeakStore { dest, value },
                            span,
                        ));
                    func.blocks[active_bb.index()]
                        .statements
                        .extend(post_clears);
                }
                StatementKind::RcDec { place, cyclic } => {
                    // Snapshot releases may precede final cycle specialization.
                    let cyclic = cyclic
                        || module
                            .place_ty_ref(func, &place)
                            .is_some_and(|ty| ty.reaches_cycle(module));
                    let local = place.is_local().then_some(place.local);
                    let stmts = &mut func.blocks[active_bb.index()].statements;
                    stmts.push(Statement::new(StatementKind::RcDec { place, cyclic }, span));
                    if let Some(local) = local {
                        cur_init[local.index()] = InitState::Uninit;
                        clear_drop_flag(stmts, local, &drop_flags, span);
                    }
                }
                // A lexical edge is a cleanup point even when the containing
                // function continues. StorageDead itself stays an assertion:
                // any required release precedes it in the elaborated MIR.
                StatementKind::StorageDead(local) => {
                    let state = cur_init[local.index()];
                    if state != InitState::Uninit
                        && local_needs_arc(module, func, local)
                        && !func.borrowed_params.contains(&local)
                    {
                        let cyclic = func.locals[local.index()].ty.reaches_cycle(module);
                        active_bb = release_live_local(
                            func,
                            active_bb,
                            (local, state),
                            &drop_flags,
                            cyclic,
                            Storage::End,
                            span,
                        );
                        stats.rc_decs_inserted += 1;
                    } else {
                        // The iteration may have skipped the first read of a
                        // par let. Re-establish the empty slot on this edge
                        // too, before it meets a path that joined the task.
                        let stmts = &mut func.blocks[active_bb.index()].statements;
                        stmts.push(stmt);
                        clear_drop_flag(stmts, local, &drop_flags, span);
                    }
                    cur_init[local.index()] = InitState::Uninit;
                }
                other => {
                    func.blocks[active_bb.index()]
                        .statements
                        .push(Statement::new(other, span));
                }
            }
        }

        // 5. Elaborate terminator (operands + exit ARC cleanup!).
        let Some(mut term) = old_term else {
            continue;
        };
        let t_span = term.span;

        match &mut term.kind {
            TerminatorKind::Return => {
                active_bb = emit_exit_cleanup(
                    module,
                    func,
                    active_bb,
                    &cur_init,
                    &drop_flags,
                    true,
                    None,
                    t_span,
                    &mut stats,
                );
                func.blocks[active_bb.index()].terminator = Some(term);
            }
            TerminatorKind::PropagateError { error } => {
                let mut moved_err = None;
                if let Some(op) = error {
                    let mut pre = Vec::new();
                    let mut post = Vec::new();
                    elaborate_operand(
                        module,
                        func,
                        op,
                        &mut cur_init,
                        &drop_flags,
                        t_span,
                        &mut pre,
                        &mut post,
                        &mut stats,
                    );
                    func.blocks[active_bb.index()].statements.extend(pre);
                    func.blocks[active_bb.index()].statements.extend(post);
                    if let Some(p) = op.place()
                        && p.is_local()
                    {
                        moved_err = Some(p.local);
                    }
                }
                active_bb = emit_exit_cleanup(
                    module,
                    func,
                    active_bb,
                    &cur_init,
                    &drop_flags,
                    false,
                    moved_err,
                    t_span,
                    &mut stats,
                );
                func.blocks[active_bb.index()].terminator = Some(term);
            }
            TerminatorKind::PropagateCancel => {
                active_bb = emit_exit_cleanup(
                    module,
                    func,
                    active_bb,
                    &cur_init,
                    &drop_flags,
                    false,
                    None,
                    t_span,
                    &mut stats,
                );
                func.blocks[active_bb.index()].terminator = Some(term);
            }
            TerminatorKind::Call {
                callee,
                args,
                dest,
                ok,
                err,
                cancel,
                handoff,
                ..
            } => {
                let mut pre = Vec::new();
                let mut post = Vec::new();
                let mut borrowed_move_decs: Vec<(LocalId, InitState)> = Vec::new();
                for (arg_idx, arg) in args.iter_mut().enumerate() {
                    if calls.consumes(callee, arg_idx) {
                        elaborate_operand(
                            module,
                            func,
                            arg,
                            &mut cur_init,
                            &drop_flags,
                            t_span,
                            &mut pre,
                            &mut post,
                            &mut stats,
                        );
                    } else {
                        // Evaluating a nonempty literal or a subscript produces
                        // a fresh owned handle, even when the callee borrows it.
                        // Give that claim the same cleanup as a borrowed move.
                        let owned = match arg {
                            Operand::Const(MirConst::String(text)) if !text.is_empty() => {
                                Some(MirType::String)
                            }
                            Operand::Copy(p) | Operand::Move(p) if p.is_array_element() => module
                                .place_ty_ref(func, p)
                                .filter(|ty| ty.needs_arc(module))
                                .cloned(),
                            _ => None,
                        };
                        if let Some(ty) = owned {
                            let local = func.add_local(
                                ty,
                                LocalKind::Temp,
                                false,
                                None,
                                t_span,
                                ScopeId::ROOT,
                            );
                            let value = std::mem::replace(arg, Operand::copy_local(local));
                            pre.push(Statement::assign(
                                Place::local(local),
                                Rvalue::Use(value),
                                t_span,
                            ));
                            borrowed_move_decs.push((local, InitState::Init));
                        } else if let Operand::Move(place) = arg {
                            let local = place.local;
                            let is_local = place.is_local();
                            if is_local && local_needs_arc(module, func, local) {
                                let prev = cur_init[local.index()];
                                cur_init[local.index()] = InitState::Uninit;
                                if prev != InitState::Uninit
                                    && !borrowed_move_decs.iter().any(|(l, _)| *l == local)
                                {
                                    borrowed_move_decs.push((local, prev));
                                }
                                // Rewrite to `Copy` so `verify.rs` and codegen see that the
                                // runtime call borrows `local` and the landing pad `RcDec`s it.
                                *arg = Operand::Copy(place.clone());
                            }
                        }
                    }
                }
                func.blocks[active_bb.index()].statements.extend(pre);
                // Clear drop flags for consumed moved arguments BEFORE the call.
                func.blocks[active_bb.index()].statements.extend(post);

                retire_handoff_aliases(&mut cur_init, handoff.as_deref());
                let mut dest_replace = None;
                let mut dest_flag_set: Option<LocalId> = None;
                if let Some(d) = dest
                    && d.is_local()
                {
                    let d_local = d.local;
                    if local_needs_arc(module, func, d_local) {
                        let prev_state = cur_init[d_local.index()];
                        let aliases_borrowed_move =
                            borrowed_move_decs.iter().any(|(l, _)| *l == d_local);
                        if matches!(prev_state, InitState::Init | InitState::MaybeInit)
                            || aliases_borrowed_move
                        {
                            // Redirect return value into a fresh temporary so any borrowed
                            // argument referencing `d_local` stays valid across the call,
                            // and perform strict replacement on the `ok` landing pad.
                            let d_ty = func.locals[d_local.index()].ty.clone();
                            let scope = func.locals[d_local.index()].scope;
                            let ret_tmp = func.add_local(
                                d_ty,
                                LocalKind::Temp,
                                true,
                                Some("call_ret_tmp".into()),
                                t_span,
                                scope,
                            );
                            *d = Place::local(ret_tmp);
                            dest_replace = Some(PendingWrite {
                                dest: Place::local(d_local),
                                value: ret_tmp,
                                previous: prev_state,
                            });
                        }
                    }
                    dest_flag_set = drop_flags.get(&d_local).copied();
                }

                if !borrowed_move_decs.is_empty()
                    || dest_replace.is_some()
                    || dest_flag_set.is_some()
                {
                    call_edge_actions.push(CallEdgeAction {
                        call_bb: active_bb,
                        orig_ok: *ok,
                        orig_err: *err,
                        orig_cancel: *cancel,
                        borrowed_move_decs,
                        dest_replace,
                        dest_flag_set,
                        span: t_span,
                    });
                }

                func.blocks[active_bb.index()].terminator = Some(term);
            }
            TerminatorKind::SwitchInt { discr, .. } => {
                let mut pre = Vec::new();
                let mut post = Vec::new();
                elaborate_operand(
                    module,
                    func,
                    discr,
                    &mut cur_init,
                    &drop_flags,
                    t_span,
                    &mut pre,
                    &mut post,
                    &mut stats,
                );
                func.blocks[active_bb.index()].statements.extend(pre);
                func.blocks[active_bb.index()].statements.extend(post);
                func.blocks[active_bb.index()].terminator = Some(term);
            }
            _ => {
                func.blocks[active_bb.index()].terminator = Some(term);
            }
        }
    }

    // 6. Wire post-call landing pads for borrowed `Move` releases, overwritten
    //    `dest` strict replacements, and `drop_flag = true` sets.
    for action in call_edge_actions {
        let span = action.span;

        // `ok` edge: release borrowed `Move` args first (in case `dest` aliased one),
        // then perform strict replacement of `dest`, then set `drop_flag = true`.
        let ok_entry = func.add_block();
        let mut cur_bb = ok_entry;
        cur_bb = emit_borrowed_move_decs(
            module,
            func,
            cur_bb,
            &action.borrowed_move_decs,
            &drop_flags,
            span,
            &mut stats,
        );
        if let Some(write) = action.dest_replace {
            cur_bb = write.commit(module, func, cur_bb, &drop_flags, span, &mut stats);
        }
        if let Some(flag) = action.dest_flag_set {
            func.blocks[cur_bb.index()]
                .statements
                .push(set_flag(flag, true, span));
        }
        func.blocks[cur_bb.index()].terminator =
            Some(Terminator::new(TerminatorKind::Goto(action.orig_ok), span));

        // `err` / `cancel` edges only need borrowed `Move` releases (dest was not written).
        let mut cleanup_edge = |target| {
            if action.borrowed_move_decs.is_empty() {
                return target;
            }
            let entry = func.add_block();
            let end = emit_borrowed_move_decs(
                module,
                func,
                entry,
                &action.borrowed_move_decs,
                &drop_flags,
                span,
                &mut stats,
            );
            func.blocks[end.index()].terminator =
                Some(Terminator::new(TerminatorKind::Goto(target), span));
            entry
        };
        let new_err = action.orig_err.map(&mut cleanup_edge);
        let new_cancel = action.orig_cancel.map(cleanup_edge);

        if let Some(term) = &mut func.blocks[action.call_bb.index()].terminator
            && let TerminatorKind::Call {
                ok, err, cancel, ..
            } = &mut term.kind
        {
            *ok = ok_entry;
            *err = new_err;
            *cancel = new_cancel;
        }
    }

    stats
}

/// The new claim is already in `value`. Statements arrive here after the
/// RHS has run. Calls arrive only on success, after releasing borrowed moves.
/// Both paths must install the new value before releasing any displaced one.
struct PendingWrite {
    dest: Place,
    value: LocalId,
    previous: InitState,
}

impl PendingWrite {
    fn commit(
        self,
        module: &MirModule,
        func: &mut MirFunction,
        at: BlockId,
        flags: &BTreeMap<LocalId, LocalId>,
        span: Span,
        stats: &mut ArcElaborateStats,
    ) -> BlockId {
        let new = self.value;
        let install = |dest| Statement::assign(dest, Rvalue::Use(Operand::move_local(new)), span);
        let finish = Statement::new(StatementKind::StorageDead(new), span);
        let write_empty = |block: &mut crate::ir::BasicBlock| {
            block.statements.push(install(self.dest.clone()));
            block.statements.push(finish.clone());
        };
        let (replace, next) = match self.previous {
            InitState::Uninit => {
                write_empty(&mut func.blocks[at.index()]);
                return at;
            }
            InitState::Init => (at, at),
            InitState::MaybeInit => {
                let occupied = func.add_block();
                let empty = func.add_block();
                let next = func.add_block();
                branch_on_flag(func, at, flags[&self.dest.local], occupied, empty, span);
                write_empty(&mut func.blocks[empty.index()]);
                for edge in [empty, occupied] {
                    func.blocks[edge.index()].terminator =
                        Some(Terminator::new(TerminatorKind::Goto(next), span));
                }
                (occupied, next)
            }
        };

        let slot = &func.locals[new.index()];
        let cyclic = slot.ty.reaches_cycle(module);
        let old = func.add_local(
            slot.ty.clone(),
            LocalKind::Temp,
            true,
            Some("replace_old".into()),
            span,
            slot.scope,
        );
        let previous = if self.dest.is_local() {
            Operand::move_local(self.dest.local)
        } else {
            // A field transfers its claim to the temporary. The matching
            // store follows without a retain or a call in between.
            Operand::Copy(self.dest.clone())
        };
        let stmts = &mut func.blocks[replace.index()].statements;
        stmts.push(Statement::assign(
            Place::local(old),
            Rvalue::Use(previous),
            span,
        ));
        stmts.push(install(self.dest));
        stmts.push(Statement::rc_dec(Place::local(old), cyclic, span));
        stmts.push(Statement::new(StatementKind::StorageDead(old), span));
        stmts.push(finish);
        stats.replacements_ordered += 1;
        stats.rc_decs_inserted += 1;
        next
    }
}

fn set_flag(flag: LocalId, value: bool, span: Span) -> Statement {
    Statement::assign(
        Place::local(flag),
        Rvalue::Use(Operand::const_bool(value)),
        span,
    )
}

fn branch_on_flag(
    func: &mut MirFunction,
    at: BlockId,
    flag: LocalId,
    occupied: BlockId,
    empty: BlockId,
    span: Span,
) {
    func.blocks[at.index()].terminator = Some(Terminator::new(
        TerminatorKind::SwitchInt {
            discr: Operand::copy_local(flag),
            targets: vec![(1, occupied)],
            otherwise: empty,
        },
        span,
    ));
}

struct CallEdgeAction {
    call_bb: BlockId,
    orig_ok: BlockId,
    orig_err: Option<BlockId>,
    orig_cancel: Option<BlockId>,
    borrowed_move_decs: Vec<(LocalId, InitState)>,
    dest_replace: Option<PendingWrite>,
    dest_flag_set: Option<LocalId>,
    span: Span,
}

/// Only the ownership part of a callee signature is needed during ARC.
/// Index the exceptional (+0) parameters before detaching the function bodies.
/// This also handles calls into the very body being rewritten.
#[derive(Default)]
pub(super) struct CallConventions {
    borrowed: BTreeSet<(FuncId, LocalId)>,
}

impl CallConventions {
    pub(super) fn for_module(module: &MirModule) -> Self {
        let mut calls = Self::default();
        for func in &module.functions {
            calls.record(func);
        }
        calls
    }

    pub(super) fn for_function(module: &MirModule, func: &MirFunction) -> Self {
        let mut calls = Self::for_module(module);
        calls.record(func);
        calls
    }

    fn record(&mut self, func: &MirFunction) {
        self.borrowed
            .extend(func.borrowed_params.iter().map(|&p| (func.id, p)));
    }

    /// Does the callee consume a +1 claim on this argument?
    fn consumes(&self, callee: &MirCallee, arg_idx: usize) -> bool {
        match callee {
            MirCallee::Direct(id) => !self
                .borrowed
                .contains(&(*id, LocalId::new((arg_idx + 1) as u32))),
            // The unboxing thunk borrows the box and retains its payload
            // for the method. Extra arguments pass through as owned values.
            MirCallee::DynamicWitness { .. } => arg_idx != 0,
            MirCallee::Witness { .. } | MirCallee::Closure(_) | MirCallee::FnPtr(_) => true,
            MirCallee::Foreign(_) => false,
            MirCallee::Builtin(id) => id.declaration().params.get(arg_idx).is_some_and(|param| {
                param.ty.input_ownership() == finch_abi::builtins::Ownership::Owned
            }),
            MirCallee::Runtime(sym) => match sym.as_str() {
                // CoW collection mutators consume `arg[0]` (the buffer receiver) and borrow `arg[1..]`.
                symbols::RT_ARRAY_PUSH
                | symbols::RT_ARRAY_SET
                | symbols::RT_ARRAY_POP
                | symbols::RT_ARRAY_INSERT
                | symbols::RT_ARRAY_REMOVE
                | symbols::RT_DICT_INSERT
                | symbols::RT_DICT_REMOVE
                | "rt_dict_merge"
                | "rt_set_union"
                | "rt_set_subtracting"
                | "rt_set_symmetric_difference"
                | symbols::RT_STRING_CONCAT
                | symbols::RT_SET_INSERT
                | symbols::RT_SET_REMOVE => arg_idx == 0,
                // `rt_scope_signal_err(scope, err_val)` boxes `err_val` without `RcInc`.
                symbols::RT_SCOPE_SIGNAL_ERR => arg_idx == 1,
                // The other task owns a claim, even if the sender keeps a copy.
                _ => callee.publication().is_some_and(|p| p.contains(arg_idx)),
            },
        }
    }
}

fn emit_borrowed_move_decs(
    module: &MirModule,
    func: &mut MirFunction,
    mut cur_bb: BlockId,
    decs: &[(LocalId, InitState)],
    drop_flags: &BTreeMap<LocalId, LocalId>,
    span: Span,
    stats: &mut ArcElaborateStats,
) -> BlockId {
    for &(local, state) in decs {
        if state != InitState::Uninit {
            let cyclic = func.locals[local.index()].ty.reaches_cycle(module);
            cur_bb = release_live_local(
                func,
                cur_bb,
                (local, state),
                drop_flags,
                cyclic,
                Storage::Reuse,
                span,
            );
            stats.rc_decs_inserted += 1;
        }
    }
    cur_bb
}

#[allow(clippy::too_many_arguments)]
fn elaborate_operand(
    module: &MirModule,
    func: &MirFunction,
    op: &Operand,
    cur_init: &mut [InitState],
    drop_flags: &BTreeMap<LocalId, LocalId>,
    span: Span,
    pre_stmts: &mut Vec<Statement>,
    post_move_flag_clears: &mut Vec<Statement>,
    stats: &mut ArcElaborateStats,
) {
    match op {
        Operand::Const(_) => {}
        Operand::Move(place) => {
            if place.is_local() && local_needs_arc(module, func, place.local) {
                cur_init[place.local.index()] = InitState::Uninit;
                if let Some(&flag) = drop_flags.get(&place.local) {
                    post_move_flag_clears.push(set_flag(flag, false, span));
                }
            }
        }
        Operand::Copy(place) => {
            let ty_needs_arc = module
                .place_ty_ref(func, place)
                .is_some_and(|ty| ty.needs_arc(module))
                && !module.place_is_weak(func, place);
            if !ty_needs_arc {
                return;
            }

            // A terminal array subscript lowers to rt_array_get, which
            // already returns an owned copy. Retaining that place would
            // issue a second get and leak both of its claims.
            if place.is_array_element() {
                return;
            }

            // Remaining `Copy` operands after Phase 1 need `RcInc`; `Move` promotion
            // already happened in `promote_last_use_copies` before `compute_init_states`.
            pre_stmts.push(Statement::rc_inc(place.clone(), span));
            stats.rc_incs_inserted += 1;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_exit_cleanup(
    module: &MirModule,
    func: &mut MirFunction,
    mut active_bb: BlockId,
    cur_init: &[InitState],
    drop_flags: &BTreeMap<LocalId, LocalId>,
    is_normal_return: bool,
    moved_error_local: Option<LocalId>,
    span: Span,
    stats: &mut ArcElaborateStats,
) -> BlockId {
    // A denied request never armed its guard. On other exits keep the
    // turn until all aliases into the actor's private state have gone.
    let guard = func.actor_guard.and_then(|id| {
        let statements = &mut func.blocks[active_bb.index()].statements;
        if matches!(statements.last().map(|s| &s.kind), Some(StatementKind::ConsumeExitAction(action)) if *action == id) {
            let receiver = func.exit_actions.get(id.index())?.resource_local?;
            statements.pop();
            Some((id,receiver))
        } else { None }
    });

    // Release owned ARC locals in reverse declaration/scope order.
    let mut to_release = Vec::new();
    for idx in (0..cur_init.len()).rev() {
        let local = LocalId::new(idx as u32);
        if is_normal_return && local == LocalId::RETURN_PLACE {
            continue;
        }
        if moved_error_local == Some(local) || func.borrowed_params.contains(&local) {
            continue;
        }
        if !local_needs_arc(module, func, local) {
            continue;
        }
        match cur_init[idx] {
            InitState::Uninit => {}
            InitState::Init | InitState::MaybeInit => {
                to_release.push((local, cur_init[idx]));
            }
        }
    }

    // The receiver is pinned, including on paths returning self. It
    // must remain alive across the wakeup of the next waiting task.
    if let Some((_, receiver)) = guard {
        to_release.sort_by_key(|(local, _)| *local == receiver);
    }
    for (local, state) in to_release {
        if let Some((action, receiver)) = guard
            && local == receiver
        {
            let after = func.add_block();
            let block = &mut func.blocks[active_bb.index()];
            block
                .statements
                .push(Statement::new(StatementKind::FlushSuspects, span));
            block.statements.push(Statement::new(
                StatementKind::ConsumeExitAction(action),
                span,
            ));
            block.terminator = Some(Terminator::new(
                TerminatorKind::Call {
                    callee: MirCallee::runtime(symbols::RT_ACTOR_EXIT),
                    args: vec![Operand::copy_local(receiver)],
                    dest: None,
                    ok: after,
                    err: None,
                    cancel: None,
                    commits_grant: false,
                    handoff: None,
                },
                span,
            ));
            active_bb = after;
            func.blocks[active_bb.index()]
                .statements
                .push(Statement::new(StatementKind::SetCancelMask(false), span));
        }
        let cyclic = func.locals[local.index()].ty.reaches_cycle(module);
        active_bb = release_live_local(
            func,
            active_bb,
            (local, state),
            drop_flags,
            cyclic,
            Storage::End,
            span,
        );
        stats.rc_decs_inserted += 1;
    }

    active_bb
}

enum Storage {
    /// A call can use the same slot as its next destination.
    Reuse,
    /// A lexical edge or a function exit ends this storage lifetime.
    End,
}

/// Release a binding only on paths where it has a claim.
/// A path that transferred ownership (or never initialized the binding)
/// skips the release. Both paths arrive with the flag clear.
fn release_live_local(
    func: &mut MirFunction,
    active: BlockId,
    (local, state): (LocalId, InitState),
    drop_flags: &BTreeMap<LocalId, LocalId>,
    cyclic: bool,
    storage: Storage,
    span: Span,
) -> BlockId {
    let (release, next) = if state == InitState::MaybeInit {
        let release = func.add_block();
        let next = func.add_block();
        branch_on_flag(func, active, drop_flags[&local], release, next, span);
        func.blocks[release.index()].terminator =
            Some(Terminator::new(TerminatorKind::Goto(next), span));
        (release, next)
    } else {
        (active, active)
    };
    let stmts = &mut func.blocks[release.index()].statements;
    stmts.push(Statement::rc_dec(Place::local(local), cyclic, span));
    if matches!(storage, Storage::End) {
        stmts.push(Statement::new(StatementKind::StorageDead(local), span));
    }
    // StorageDead invalidates the previous flag proof. Establish the cleared
    // flag after it so the next merge can still distinguish an earlier exit.
    clear_drop_flag(stmts, local, drop_flags, span);
    next
}

fn clear_drop_flag(
    stmts: &mut Vec<Statement>,
    local: LocalId,
    drop_flags: &BTreeMap<LocalId, LocalId>,
    span: Span,
) {
    if let Some(&flag) = drop_flags.get(&local) {
        stmts.push(set_flag(flag, false, span));
    }
}

// ---------------------------------------------------------------------------
// Phase 1: Last-Use Copy -> Move Promotion
// ---------------------------------------------------------------------------

fn pinned_locals(module: &MirModule, func: &MirFunction) -> BTreeSet<LocalId> {
    // Locals pinned live for `scoped` `onExit` actions or user-declared `Drop`
    // resource bindings cannot be last-use-moved out before `ConsumeExitAction`,
    // explicit reassignment, or scope exit (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`).
    let mut pinned_resources: BTreeSet<LocalId> = func
        .exit_actions
        .iter()
        .filter_map(|ea| ea.resource_local)
        .collect();
    pinned_resources.extend(&func.borrowed_params);
    for (idx, decl) in func.locals.iter().enumerate() {
        // A read can be the last use in the dataflow graph without
        // being the end of a named binding's observable lifetime.
        if decl.kind == LocalKind::User && decl.ty.release_is_observable(module) {
            pinned_resources.insert(LocalId::new(idx as u32));
        }
    }

    // A handoff retires its own aliases. Last-use promotion cannot move one
    // of them away first, even if no other instruction reads it.
    for (_, meta) in func.handoffs() {
        for arg in &meta.args {
            pinned_resources.extend(&arg.aliases);
        }
    }
    pinned_resources
}

fn promote_last_use_copies(
    module: &MirModule,
    func: &mut MirFunction,
    calls: &CallConventions,
    stats: &mut ArcElaborateStats,
) {
    let pinned = pinned_locals(module, func);
    let live_out = compute_live_out(func);
    // Reuse one live set per block. Replacing Copy with Move preserves the
    // place read, so both have the same backwards liveness transfer.
    for (block, mut live) in func.blocks.iter_mut().zip(live_out) {
        if let Some(term) = &mut block.terminator {
            match &mut term.kind {
                TerminatorKind::Call { callee, args, .. } => {
                    let mut use_counts: BTreeMap<LocalId, usize> = BTreeMap::new();
                    let mut borrowed_locals = BTreeSet::new();
                    for (idx, arg) in args.iter().enumerate() {
                        if let Some(p) = arg.place() {
                            *use_counts.entry(p.local).or_insert(0) += 1;
                            if !calls.consumes(callee, idx) {
                                borrowed_locals.insert(p.local);
                            }
                        }
                    }
                    let callee_base = match callee {
                        MirCallee::Closure(p) | MirCallee::FnPtr(p) => Some(p.local),
                        _ => None,
                    };
                    for (idx, arg) in args.iter_mut().enumerate() {
                        if !calls.consumes(callee, idx) {
                            if let Some(p) = arg.place()
                                && let Some(cnt) = use_counts.get_mut(&p.local)
                            {
                                *cnt = cnt.saturating_sub(1);
                            }
                            continue;
                        }
                        if let Operand::Copy(p) = arg
                            && borrowed_locals.contains(&p.local)
                        {
                            if let Some(cnt) = use_counts.get_mut(&p.local) {
                                *cnt = cnt.saturating_sub(1);
                            }
                            continue;
                        }
                        try_promote_operand(
                            module,
                            &func.locals,
                            arg,
                            &live,
                            &pinned,
                            callee_base,
                            &mut use_counts,
                            stats,
                        );
                    }
                }
                TerminatorKind::PropagateError { error: Some(op) } => {
                    try_promote_operand(
                        module,
                        &func.locals,
                        op,
                        &live,
                        &pinned,
                        None,
                        &mut BTreeMap::new(),
                        stats,
                    );
                }
                _ => {}
            }
            transfer_terminator_liveness(term, &mut live);
        }

        // A short-lived snapshot can be the last read of the old value
        // in `x = x.copy(...)`. Moving x into it would release x before
        // installing its replacement. Keep a distinct claim for that read.
        let mut snapshots = BTreeSet::new();
        for stmt in block.statements.iter_mut().rev() {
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
                    let mut use_counts = count_rvalue_local_uses(value);
                    value.for_each_operand_mut(|op| {
                        try_promote_operand(
                            module,
                            &func.locals,
                            op,
                            &live,
                            &pinned,
                            Some(dest.local),
                            &mut use_counts,
                            stats,
                        );
                    });
                }
                StatementKind::WeakStore { dest, value } => {
                    try_promote_operand(
                        module,
                        &func.locals,
                        value,
                        &live,
                        &pinned,
                        Some(dest.local),
                        &mut BTreeMap::new(),
                        stats,
                    );
                }
                _ => {}
            }
            transfer_statement_liveness(stmt, &mut live);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_promote_operand(
    module: &MirModule,
    locals: &[crate::ir::LocalDecl],
    op: &mut Operand,
    live_after: &BTreeSet<LocalId>,
    pinned_resources: &BTreeSet<LocalId>,
    protected_local: Option<LocalId>,
    remaining_uses: &mut BTreeMap<LocalId, usize>,
    stats: &mut ArcElaborateStats,
) {
    match op {
        Operand::Const(_) => {}
        Operand::Move(p) => {
            if let Some(cnt) = remaining_uses.get_mut(&p.local) {
                *cnt = cnt.saturating_sub(1);
            }
        }
        Operand::Copy(place) => {
            let rem = if let Some(cnt) = remaining_uses.get_mut(&place.local) {
                *cnt = cnt.saturating_sub(1);
                *cnt
            } else {
                0
            };
            if !place.is_local() {
                return;
            }
            let local = place.local;
            let is_arc = locals
                .get(local.index())
                .is_some_and(|d| !d.is_weak && d.ty.needs_arc(module));
            if !is_arc {
                return;
            }
            if rem == 0
                && !live_after.contains(&local)
                && !pinned_resources.contains(&local)
                && protected_local != Some(local)
            {
                *op = Operand::Move(Place::local(local));
                stats.copies_promoted_to_moves += 1;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Dataflow Helpers (Liveness & Forward Init)
// ---------------------------------------------------------------------------

fn compute_live_out(func: &MirFunction) -> Vec<BTreeSet<LocalId>> {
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
                transfer_terminator_liveness(term, &mut cur);
            }
            for stmt in block.statements.iter().rev() {
                transfer_statement_liveness(stmt, &mut cur);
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

fn transfer_statement_liveness(stmt: &Statement, live: &mut BTreeSet<LocalId>) {
    match &stmt.kind {
        StatementKind::Assign { dest, value } => {
            if dest.is_local() {
                live.remove(&dest.local);
            } else {
                add_place_uses(dest, live);
            }
            value.for_each_place(|p| add_place_uses(p, live));
        }
        StatementKind::WeakStore { dest, value } => {
            add_place_uses(dest, live);
            if let Some(p) = value.place() {
                add_place_uses(p, live);
            }
        }
        StatementKind::WeakClear(p)
        | StatementKind::RcInc(p)
        | StatementKind::RcDec { place: p, .. }
        | StatementKind::MakeShared(p)
        | StatementKind::MakeSharedLeaves(p) => {
            add_place_uses(p, live);
        }
        StatementKind::StorageLive(l) | StatementKind::StorageDead(l) => {
            live.remove(l);
        }
        StatementKind::FlushSuspects
        | StatementKind::ArmExitAction(_)
        | StatementKind::ConsumeExitAction(_)
        | StatementKind::SetCancelMask(_)
        | StatementKind::PollCheck => {}
    }
}

fn transfer_terminator_liveness(term: &Terminator, live: &mut BTreeSet<LocalId>) {
    if let TerminatorKind::Call { dest, callee, .. } = &term.kind {
        if let Some(d) = dest {
            if d.is_local() {
                live.remove(&d.local);
            } else {
                add_place_uses(d, live);
            }
        }
        if let MirCallee::Closure(cp) | MirCallee::FnPtr(cp) = callee {
            add_place_uses(cp, live);
        }
    }

    if matches!(term.kind, TerminatorKind::Return) {
        live.insert(LocalId::RETURN_PLACE);
    }
    term.kind.for_each_operand(|op| {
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

fn count_rvalue_local_uses(rv: &Rvalue) -> BTreeMap<LocalId, usize> {
    let mut counts = BTreeMap::new();
    rv.for_each_place(|p| *counts.entry(p.local).or_insert(0) += 1);
    counts
}

fn compute_init_states(
    module: &MirModule,
    func: &MirFunction,
) -> (Vec<Option<Vec<InitState>>>, BTreeSet<LocalId>) {
    let n_locals = func.locals.len();
    let mut entry_state = vec![InitState::Uninit; n_locals];
    for &p in &func.params {
        entry_state[p.index()] = InitState::Init;
    }

    let mut init_in: Vec<Option<Vec<InitState>>> = vec![None; func.blocks.len()];
    init_in[BlockId::ENTRY.index()] = Some(entry_state);
    let mut maybe_init_locals = BTreeSet::new();

    let mut worklist = VecDeque::new();
    worklist.push_back(BlockId::ENTRY);

    while let Some(bb) = worklist.pop_front() {
        let Some(mut state) = init_in[bb.index()].clone() else {
            continue;
        };
        let block = &func.blocks[bb.index()];
        for stmt in &block.statements {
            match &stmt.kind {
                StatementKind::Assign { dest, value } => {
                    value.for_each_operand(|op| {
                        if let Operand::Move(p) = op
                            && p.is_local()
                            && local_needs_arc(module, func, p.local)
                        {
                            state[p.local.index()] = InitState::Uninit;
                        }
                    });
                    if dest.is_local() {
                        state[dest.local.index()] = InitState::Init;
                    }
                }
                StatementKind::WeakStore { value, .. } => {
                    if let Operand::Move(p) = value
                        && p.is_local()
                        && local_needs_arc(module, func, p.local)
                    {
                        state[p.local.index()] = InitState::Uninit;
                    }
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

        let Some(term) = &block.terminator else {
            continue;
        };

        let mut outgoing = Vec::new();
        match &term.kind {
            TerminatorKind::Call {
                args,
                dest,
                ok,
                err,
                cancel,
                handoff,
                ..
            } => {
                for arg in args {
                    if let Operand::Move(p) = arg
                        && p.is_local()
                        && local_needs_arc(module, func, p.local)
                    {
                        state[p.local.index()] = InitState::Uninit;
                    }
                }
                retire_handoff_aliases(&mut state, handoff.as_deref());
                let mut ok_state = state.clone();
                if let Some(d) = dest
                    && d.is_local()
                {
                    ok_state[d.local.index()] = InitState::Init;
                }
                outgoing.push((*ok, ok_state));
                if let Some(e) = err {
                    outgoing.push((*e, state.clone()));
                }
                if let Some(c) = cancel {
                    outgoing.push((*c, state));
                }
            }
            _ => {
                term.kind.for_each_operand(|op| {
                    if let Operand::Move(p) = op
                        && p.is_local()
                        && local_needs_arc(module, func, p.local)
                    {
                        state[p.local.index()] = InitState::Uninit;
                    }
                });
                for succ in term.kind.successors() {
                    outgoing.push((succ, state.clone()));
                }
            }
        }

        for (succ, succ_state) in outgoing {
            match &mut init_in[succ.index()] {
                None => {
                    init_in[succ.index()] = Some(succ_state);
                    worklist.push_back(succ);
                }
                Some(existing) => {
                    let mut changed = false;
                    for (idx, (e, &inc)) in existing.iter_mut().zip(&succ_state).enumerate() {
                        let joined = e.join(inc);
                        if joined == InitState::MaybeInit {
                            maybe_init_locals.insert(LocalId::new(idx as u32));
                        }
                        if joined != *e {
                            *e = joined;
                            changed = true;
                        }
                    }
                    if changed {
                        worklist.push_back(succ);
                    }
                }
            }
        }
    }

    // Record any local that is `MaybeInit` at any block entry.
    for st in init_in.iter().flatten() {
        for (idx, &s) in st.iter().enumerate() {
            if s == InitState::MaybeInit {
                maybe_init_locals.insert(LocalId::new(idx as u32));
            }
        }
    }

    (init_in, maybe_init_locals)
}

fn local_needs_arc(module: &MirModule, func: &MirFunction, local: LocalId) -> bool {
    func.local_decl(local)
        .is_some_and(|d| !d.is_weak && d.ty.needs_arc(module))
}
