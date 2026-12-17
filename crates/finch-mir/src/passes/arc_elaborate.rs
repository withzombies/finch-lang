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

use finch_diagnostics::Span;

use crate::ir::{
    BasicBlock, BlockId, LocalId, LocalKind, MirCallee, MirFunction, MirModule, MirType, Operand,
    Place, Projection, Rvalue, Statement, StatementKind, Terminator, TerminatorKind,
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
enum InitState {
    Uninit,
    Init,
    MaybeInit,
}

impl InitState {
    const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Uninit, Self::Uninit) => Self::Uninit,
            (Self::Init, Self::Init) => Self::Init,
            _ => Self::MaybeInit,
        }
    }
}

/// Runs ARC ownership elaboration on `func`.
pub fn run_arc_elaboration(module: &MirModule, func: &mut MirFunction) -> ArcElaborateStats {
    let mut stats = ArcElaborateStats::default();
    let orig_local_count = func.locals.len();

    // Locals pinned live for `scoped` `onExit` actions or user-declared `Drop`
    // resource bindings cannot be last-use-moved out before `ConsumeExitAction`,
    // explicit reassignment, or scope exit (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`).
    let mut pinned_resources: BTreeSet<LocalId> = func
        .exit_actions
        .iter()
        .filter_map(|ea| ea.resource_local)
        .collect();
    for (idx, decl) in func.locals.iter().enumerate() {
        let is_drop_class = match &decl.ty {
            MirType::Class(cid) => module.class_def(*cid).is_some_and(|c| c.has_drop),
            MirType::OpaqueHandle(oid) => module.opaque_def(*oid).is_some_and(|o| o.has_drop),
            _ => false,
        };
        if matches!(decl.kind, LocalKind::User) && is_drop_class {
            pinned_resources.insert(LocalId::new(idx as u32));
        }
    }

    // 1. Backwards liveness + Phase 1: Last-use `Copy -> Move` promotion!
    //    Running promotion BEFORE `compute_init_states` ensures downstream blocks
    //    and merge points see exact post-move initialization states (including
    //    materializing drop flags if a local is last-use moved on only one branch!).
    let (_live_in, live_out) = compute_liveness(func);
    promote_last_use_copies(module, func, &live_out, &pinned_resources, &mut stats);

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

    // Track `Call` destinations with drop flags that need `flag = true` on `ok` edge.
    let mut ok_edge_flag_sets: Vec<(BlockId, BlockId, LocalId, Span)> = Vec::new();

    // 4. Elaborate each original basic block.
    let orig_block_count = func.blocks.len();
    for b_idx in 0..orig_block_count {
        let bb = BlockId::new(b_idx as u32);
        let Some(mut cur_init) = init_in[b_idx].clone() else {
            continue; // Unreachable block.
        };
        let block_live_out = &live_out[b_idx];

        let old_stmts = std::mem::take(&mut func.blocks[b_idx].statements);
        let old_term = func.blocks[b_idx].terminator.take();

        // Precompute exact "live after statement `i`" sets inside this block.
        let live_after =
            compute_intra_block_live_after(&old_stmts, old_term.as_ref(), block_live_out);

        let mut active_bb = bb;

        for (s_idx, stmt) in old_stmts.into_iter().enumerate() {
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
            let live_next = &live_after[s_idx];

            match stmt.kind {
                StatementKind::Assign { dest, mut value } => {
                    // (a) Count occurrences of each local in this RHS so a local used twice
                    //     in the same rvalue is only promoted to Move on its LAST occurrence!
                    let mut use_counts = count_rvalue_local_uses(&value);
                    let mut pre_stmts = Vec::new();
                    let mut post_move_flag_clears = Vec::new();

                    // Also ensure we don't last-use-move a local that is `dest`'s base!
                    let dest_base = dest.local;

                    value.for_each_operand_mut(|op| {
                        elaborate_operand(
                            module,
                            func,
                            op,
                            live_next,
                            &pinned_resources,
                            if !dest.is_local() {
                                Some(dest_base)
                            } else {
                                None
                            },
                            &mut use_counts,
                            &mut cur_init,
                            &drop_flags,
                            span,
                            &mut pre_stmts,
                            &mut post_move_flag_clears,
                            &mut stats,
                        );
                    });

                    func.blocks[active_bb.index()].statements.extend(pre_stmts);

                    // (b) Strict replacement ordering if `dest` holds a live/maybe-live ARC value!
                    let dest_arc_ty = if !module.place_is_weak(func, &dest) {
                        module
                            .place_ty(func, &dest)
                            .filter(|ty| ty.needs_arc(module))
                    } else {
                        None
                    };

                    if dest.is_local()
                        && let Some(d_ty) = dest_arc_ty
                    {
                        let d_local = dest.local;
                        let d_state = cur_init[d_local.index()];
                        let cyclic = d_ty.reaches_cycle(module);
                        let scope = func.locals[d_local.index()].scope;

                        match d_state {
                            InitState::Uninit => {
                                func.blocks[active_bb.index()]
                                    .statements
                                    .push(Statement::assign(dest, value, span));
                                func.blocks[active_bb.index()]
                                    .statements
                                    .extend(post_move_flag_clears);
                                cur_init[d_local.index()] = InitState::Init;
                                if let Some(&flag) = drop_flags.get(&d_local) {
                                    func.blocks[active_bb.index()].statements.push(
                                        Statement::assign(
                                            Place::local(flag),
                                            Rvalue::Use(Operand::const_bool(true)),
                                            span,
                                        ),
                                    );
                                }
                            }
                            InitState::Init => {
                                // Strict replacement order:
                                // 1. Evaluate replacement into `_new`
                                // 2. Stash displaced old claim into `_old = Move(dest)`
                                // 3. Write entire destination `dest = Move(_new)`
                                // 4. Release displaced `_old` (`RcDec(_old)`)
                                let new_tmp = func.add_local(
                                    d_ty.clone(),
                                    LocalKind::Temp,
                                    true,
                                    Some("replace_new".into()),
                                    span,
                                    scope,
                                );
                                let old_tmp = func.add_local(
                                    d_ty,
                                    LocalKind::Temp,
                                    true,
                                    Some("replace_old".into()),
                                    span,
                                    scope,
                                );
                                let stmts = &mut func.blocks[active_bb.index()].statements;
                                stmts.push(Statement::assign(Place::local(new_tmp), value, span));
                                stmts.extend(post_move_flag_clears);
                                stmts.push(Statement::assign(
                                    Place::local(old_tmp),
                                    Rvalue::Use(Operand::move_local(d_local)),
                                    span,
                                ));
                                stmts.push(Statement::assign(
                                    Place::local(d_local),
                                    Rvalue::Use(Operand::move_local(new_tmp)),
                                    span,
                                ));
                                stmts.push(Statement::rc_dec(Place::local(old_tmp), cyclic, span));
                                stmts.push(Statement::new(
                                    StatementKind::StorageDead(old_tmp),
                                    span,
                                ));
                                stmts.push(Statement::new(
                                    StatementKind::StorageDead(new_tmp),
                                    span,
                                ));
                                cur_init[d_local.index()] = InitState::Init;
                                if let Some(&flag) = drop_flags.get(&d_local) {
                                    stmts.push(Statement::assign(
                                        Place::local(flag),
                                        Rvalue::Use(Operand::const_bool(true)),
                                        span,
                                    ));
                                }
                                stats.replacements_ordered += 1;
                                stats.rc_decs_inserted += 1;
                            }
                            InitState::MaybeInit => {
                                // Guarded strict replacement using `_df`:
                                let flag = drop_flags[&d_local];
                                let new_tmp = func.add_local(
                                    d_ty.clone(),
                                    LocalKind::Temp,
                                    true,
                                    Some("replace_new".into()),
                                    span,
                                    scope,
                                );
                                let old_tmp = func.add_local(
                                    d_ty,
                                    LocalKind::Temp,
                                    true,
                                    Some("replace_old".into()),
                                    span,
                                    scope,
                                );
                                {
                                    let stmts = &mut func.blocks[active_bb.index()].statements;
                                    stmts.push(Statement::assign(
                                        Place::local(new_tmp),
                                        value,
                                        span,
                                    ));
                                    stmts.extend(post_move_flag_clears);
                                }
                                let bb_was_init = func.add_block();
                                let bb_was_uninit = func.add_block();
                                let bb_cont = func.add_block();
                                func.blocks[active_bb.index()].terminator = Some(Terminator::new(
                                    TerminatorKind::SwitchInt {
                                        discr: Operand::copy_local(flag),
                                        targets: vec![(1, bb_was_init)],
                                        otherwise: bb_was_uninit,
                                    },
                                    span,
                                ));

                                // Branch: previously initialized -> stash, write, release displaced.
                                {
                                    let stmts = &mut func.blocks[bb_was_init.index()].statements;
                                    stmts.push(Statement::assign(
                                        Place::local(old_tmp),
                                        Rvalue::Use(Operand::move_local(d_local)),
                                        span,
                                    ));
                                    stmts.push(Statement::assign(
                                        Place::local(d_local),
                                        Rvalue::Use(Operand::move_local(new_tmp)),
                                        span,
                                    ));
                                    stmts.push(Statement::rc_dec(
                                        Place::local(old_tmp),
                                        cyclic,
                                        span,
                                    ));
                                    stmts.push(Statement::new(
                                        StatementKind::StorageDead(old_tmp),
                                        span,
                                    ));
                                    stmts.push(Statement::new(
                                        StatementKind::StorageDead(new_tmp),
                                        span,
                                    ));
                                    stmts.push(Statement::assign(
                                        Place::local(flag),
                                        Rvalue::Use(Operand::const_bool(true)),
                                        span,
                                    ));
                                    func.blocks[bb_was_init.index()].terminator =
                                        Some(Terminator::new(TerminatorKind::Goto(bb_cont), span));
                                }

                                // Branch: previously uninitialized -> write directly, set flag.
                                {
                                    let stmts = &mut func.blocks[bb_was_uninit.index()].statements;
                                    stmts.push(Statement::assign(
                                        Place::local(d_local),
                                        Rvalue::Use(Operand::move_local(new_tmp)),
                                        span,
                                    ));
                                    stmts.push(Statement::new(
                                        StatementKind::StorageDead(new_tmp),
                                        span,
                                    ));
                                    stmts.push(Statement::assign(
                                        Place::local(flag),
                                        Rvalue::Use(Operand::const_bool(true)),
                                        span,
                                    ));
                                    func.blocks[bb_was_uninit.index()].terminator =
                                        Some(Terminator::new(TerminatorKind::Goto(bb_cont), span));
                                }

                                active_bb = bb_cont;
                                cur_init[d_local.index()] = InitState::Init;
                                stats.replacements_ordered += 1;
                                stats.rc_decs_inserted += 1;
                            }
                        }
                    } else if !dest.is_local()
                        && let Some(d_ty) = dest_arc_ty
                    {
                        // Projected destination (e.g. `screen->state = ScreenState(2, nil)`):
                        // 1. Evaluate replacement into `_new`
                        // 2. Stash displaced old claim into `_old = Copy(dest)` (transfers claim)
                        // 3. Install entire replacement: `dest = Move(_new)`
                        // 4. Release displaced `_old` (`RcDec(_old)`) AFTER write completes!
                        let cyclic = d_ty.reaches_cycle(module);
                        let scope = func.locals[dest.local.index()].scope;
                        let new_tmp = func.add_local(
                            d_ty.clone(),
                            LocalKind::Temp,
                            true,
                            Some("replace_new".into()),
                            span,
                            scope,
                        );
                        let old_tmp = func.add_local(
                            d_ty,
                            LocalKind::Temp,
                            true,
                            Some("replace_old".into()),
                            span,
                            scope,
                        );
                        let stmts = &mut func.blocks[active_bb.index()].statements;
                        stmts.push(Statement::assign(Place::local(new_tmp), value, span));
                        stmts.extend(post_move_flag_clears);
                        stmts.push(Statement::assign(
                            Place::local(old_tmp),
                            Rvalue::Use(Operand::Copy(dest.clone())),
                            span,
                        ));
                        stmts.push(Statement::assign(
                            dest,
                            Rvalue::Use(Operand::move_local(new_tmp)),
                            span,
                        ));
                        stmts.push(Statement::rc_dec(Place::local(old_tmp), cyclic, span));
                        stmts.push(Statement::new(StatementKind::StorageDead(old_tmp), span));
                        stmts.push(Statement::new(StatementKind::StorageDead(new_tmp), span));
                        stats.replacements_ordered += 1;
                        stats.rc_decs_inserted += 1;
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
                StatementKind::WeakStore { dest, mut value } => {
                    let mut use_counts = BTreeMap::new();
                    if let Some(p) = value.place() {
                        *use_counts.entry(p.local).or_insert(0) += 1;
                    }
                    let mut pre_stmts = Vec::new();
                    let mut post_clears = Vec::new();
                    elaborate_operand(
                        module,
                        func,
                        &mut value,
                        live_next,
                        &pinned_resources,
                        Some(dest.local),
                        &mut use_counts,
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
                    if place.is_local() {
                        cur_init[place.local.index()] = InitState::Uninit;
                    }
                    func.blocks[active_bb.index()]
                        .statements
                        .push(Statement::new(StatementKind::RcDec { place, cyclic }, span));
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
                    let mut use_counts = BTreeMap::new();
                    if let Some(p) = op.place() {
                        *use_counts.entry(p.local).or_insert(0) += 1;
                    }
                    let empty_live = BTreeSet::new();
                    let mut pre = Vec::new();
                    let mut post = Vec::new();
                    elaborate_operand(
                        module,
                        func,
                        op,
                        &empty_live,
                        &pinned_resources,
                        None,
                        &mut use_counts,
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
                ..
            } => {
                let mut use_counts = BTreeMap::new();
                for arg in args.iter() {
                    if let Some(p) = arg.place() {
                        *use_counts.entry(p.local).or_insert(0) += 1;
                    }
                }
                let callee_base = match callee {
                    MirCallee::Closure(p) | MirCallee::FnPtr(p) => Some(p.local),
                    _ => None,
                };
                let mut pre = Vec::new();
                let mut post = Vec::new();
                for arg in args.iter_mut() {
                    elaborate_operand(
                        module,
                        func,
                        arg,
                        block_live_out,
                        &pinned_resources,
                        callee_base,
                        &mut use_counts,
                        &mut cur_init,
                        &drop_flags,
                        t_span,
                        &mut pre,
                        &mut post,
                        &mut stats,
                    );
                }
                func.blocks[active_bb.index()].statements.extend(pre);
                // Clear drop flags for moved arguments BEFORE the call (consumed on entry!).
                func.blocks[active_bb.index()].statements.extend(post);

                if let Some(d) = dest
                    && d.is_local()
                    && let Some(&flag) = drop_flags.get(&d.local)
                {
                    ok_edge_flag_sets.push((active_bb, *ok, flag, t_span));
                }

                func.blocks[active_bb.index()].terminator = Some(term);
            }
            TerminatorKind::SwitchInt { discr, .. } => {
                let mut use_counts = BTreeMap::new();
                if let Some(p) = discr.place() {
                    *use_counts.entry(p.local).or_insert(0) += 1;
                }
                let mut pre = Vec::new();
                let mut post = Vec::new();
                elaborate_operand(
                    module,
                    func,
                    discr,
                    block_live_out,
                    &pinned_resources,
                    None,
                    &mut use_counts,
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

    // 6. Wire `flag = true` landing pads for `Call` destinations with drop flags.
    for (call_bb, orig_ok, flag, span) in ok_edge_flag_sets {
        let pad_bb = func.add_block();
        func.blocks[pad_bb.index()]
            .statements
            .push(Statement::assign(
                Place::local(flag),
                Rvalue::Use(Operand::const_bool(true)),
                span,
            ));
        func.blocks[pad_bb.index()].terminator =
            Some(Terminator::new(TerminatorKind::Goto(orig_ok), span));

        if let Some(term) = &mut func.blocks[call_bb.index()].terminator
            && let TerminatorKind::Call { ok, .. } = &mut term.kind
        {
            *ok = pad_bb;
        }
    }

    stats
}

#[allow(clippy::too_many_arguments)]
fn elaborate_operand(
    module: &MirModule,
    func: &MirFunction,
    op: &mut Operand,
    live_after: &BTreeSet<LocalId>,
    pinned_resources: &BTreeSet<LocalId>,
    protected_local: Option<LocalId>,
    remaining_uses_in_inst: &mut BTreeMap<LocalId, usize>,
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
            if let Some(cnt) = remaining_uses_in_inst.get_mut(&place.local) {
                *cnt = cnt.saturating_sub(1);
            }
            if place.is_local() && local_needs_arc(module, func, place.local) {
                cur_init[place.local.index()] = InitState::Uninit;
                if let Some(&flag) = drop_flags.get(&place.local) {
                    post_move_flag_clears.push(Statement::assign(
                        Place::local(flag),
                        Rvalue::Use(Operand::const_bool(false)),
                        span,
                    ));
                }
            }
        }
        Operand::Copy(place) => {
            let rem = if let Some(cnt) = remaining_uses_in_inst.get_mut(&place.local) {
                *cnt = cnt.saturating_sub(1);
                *cnt
            } else {
                0
            };

            let ty_needs_arc = module
                .place_ty(func, place)
                .is_some_and(|ty| ty.needs_arc(module))
                && !module.place_is_weak(func, place);
            if !ty_needs_arc {
                return;
            }

            // Remaining `Copy` operands after Phase 1 need `RcInc`; `Move` promotion
            // already happened in `promote_last_use_copies` before `compute_init_states`.
            let _ = (live_after, pinned_resources, protected_local, rem);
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
    // Release owned ARC locals in reverse declaration/scope order.
    let mut to_release = Vec::new();
    for idx in (0..cur_init.len()).rev() {
        let local = LocalId::new(idx as u32);
        if is_normal_return && local == LocalId::RETURN_PLACE {
            continue;
        }
        if moved_error_local == Some(local) {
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

    for (local, state) in to_release {
        let cyclic = func.locals[local.index()].ty.reaches_cycle(module);
        match state {
            InitState::Init => {
                let stmts = &mut func.blocks[active_bb.index()].statements;
                stmts.push(Statement::rc_dec(Place::local(local), cyclic, span));
                if let Some(&flag) = drop_flags.get(&local) {
                    stmts.push(Statement::assign(
                        Place::local(flag),
                        Rvalue::Use(Operand::const_bool(false)),
                        span,
                    ));
                }
                stmts.push(Statement::new(StatementKind::StorageDead(local), span));
                stats.rc_decs_inserted += 1;
            }
            InitState::MaybeInit => {
                let flag = drop_flags[&local];
                let bb_drop = func.add_block();
                let bb_next = func.add_block();

                func.blocks[active_bb.index()].terminator = Some(Terminator::new(
                    TerminatorKind::SwitchInt {
                        discr: Operand::copy_local(flag),
                        targets: vec![(1, bb_drop)],
                        otherwise: bb_next,
                    },
                    span,
                ));

                {
                    let stmts = &mut func.blocks[bb_drop.index()].statements;
                    stmts.push(Statement::rc_dec(Place::local(local), cyclic, span));
                    stmts.push(Statement::assign(
                        Place::local(flag),
                        Rvalue::Use(Operand::const_bool(false)),
                        span,
                    ));
                    stmts.push(Statement::new(StatementKind::StorageDead(local), span));
                    func.blocks[bb_drop.index()].terminator =
                        Some(Terminator::new(TerminatorKind::Goto(bb_next), span));
                }

                active_bb = bb_next;
                stats.rc_decs_inserted += 1;
            }
            InitState::Uninit => {}
        }
    }

    active_bb
}

// ---------------------------------------------------------------------------
// Phase 1: Last-Use Copy -> Move Promotion
// ---------------------------------------------------------------------------

fn promote_last_use_copies(
    module: &MirModule,
    func: &mut MirFunction,
    live_out: &[BTreeSet<LocalId>],
    pinned_resources: &BTreeSet<LocalId>,
    stats: &mut ArcElaborateStats,
) {
    // Also avoid promoting any local listed as a transferred alias in `handoff_sites`
    // before its handoff site retires it, or any `ShareCopy` argument.
    let mut protected_handoff: BTreeSet<LocalId> = BTreeSet::new();
    for meta in func.handoff_sites.values() {
        for h_arg in &meta.args {
            for &alias in &h_arg.aliases {
                protected_handoff.insert(alias);
            }
        }
    }

    for (block, block_live_out) in func.blocks.iter_mut().zip(live_out.iter()) {
        let live_after = compute_intra_block_live_after(
            &block.statements,
            block.terminator.as_ref(),
            block_live_out,
        );
        for (s_idx, stmt) in block.statements.iter_mut().enumerate() {
            let live_next = &live_after[s_idx];
            match &mut stmt.kind {
                StatementKind::Assign { dest, value } => {
                    let mut use_counts = count_rvalue_local_uses(value);
                    let protected_base = (!dest.is_local()).then_some(dest.local);
                    // Also never promote `dest = Copy(dest)` (self-assignment) into `dest = Move(dest)`
                    // if `dest` is already live — keep `Copy` so strict replacement secures `_new`!
                    let self_dest = dest.is_local().then_some(dest.local);
                    value.for_each_operand_mut(|op| {
                        try_promote_operand(
                            module,
                            &func.locals,
                            op,
                            live_next,
                            pinned_resources,
                            &protected_handoff,
                            protected_base,
                            self_dest,
                            &mut use_counts,
                            stats,
                        );
                    });
                }
                StatementKind::WeakStore { dest, value } => {
                    let mut use_counts = BTreeMap::new();
                    if let Some(p) = value.place() {
                        *use_counts.entry(p.local).or_insert(0) += 1;
                    }
                    try_promote_operand(
                        module,
                        &func.locals,
                        value,
                        live_next,
                        pinned_resources,
                        &protected_handoff,
                        Some(dest.local),
                        None,
                        &mut use_counts,
                        stats,
                    );
                }
                _ => {}
            }
        }

        if let Some(term) = &mut block.terminator {
            match &mut term.kind {
                TerminatorKind::Call { callee, args, .. } => {
                    let mut use_counts = BTreeMap::new();
                    for arg in args.iter() {
                        if let Some(p) = arg.place() {
                            *use_counts.entry(p.local).or_insert(0) += 1;
                        }
                    }
                    let callee_base = match callee {
                        MirCallee::Closure(p) | MirCallee::FnPtr(p) => Some(p.local),
                        _ => None,
                    };
                    for arg in args.iter_mut() {
                        try_promote_operand(
                            module,
                            &func.locals,
                            arg,
                            block_live_out,
                            pinned_resources,
                            &protected_handoff,
                            callee_base,
                            None,
                            &mut use_counts,
                            stats,
                        );
                    }
                }
                TerminatorKind::PropagateError { error: Some(op) } => {
                    let mut use_counts = BTreeMap::new();
                    if let Some(p) = op.place() {
                        *use_counts.entry(p.local).or_insert(0) += 1;
                    }
                    let empty = BTreeSet::new();
                    try_promote_operand(
                        module,
                        &func.locals,
                        op,
                        &empty,
                        pinned_resources,
                        &protected_handoff,
                        None,
                        None,
                        &mut use_counts,
                        stats,
                    );
                }
                _ => {}
            }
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
    protected_handoff: &BTreeSet<LocalId>,
    protected_local: Option<LocalId>,
    self_dest: Option<LocalId>,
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
                && !protected_handoff.contains(&local)
                && protected_local != Some(local)
                && self_dest != Some(local)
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

fn compute_liveness(func: &MirFunction) -> (Vec<BTreeSet<LocalId>>, Vec<BTreeSet<LocalId>>) {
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

    (live_in, live_out)
}

fn compute_intra_block_live_after(
    stmts: &[Statement],
    term: Option<&Terminator>,
    live_out: &BTreeSet<LocalId>,
) -> Vec<BTreeSet<LocalId>> {
    let mut result = vec![BTreeSet::new(); stmts.len()];
    let mut cur = live_out.clone();
    if let Some(t) = term {
        transfer_terminator_liveness(t, &mut cur);
    }
    for i in (0..stmts.len()).rev() {
        result[i] = cur.clone();
        transfer_statement_liveness(&stmts[i], &mut cur);
    }
    result
}

fn transfer_statement_liveness(stmt: &Statement, live: &mut BTreeSet<LocalId>) {
    match &stmt.kind {
        StatementKind::Assign { dest, value } => {
            if dest.is_local() {
                live.remove(&dest.local);
            } else {
                add_place_uses(dest, live);
            }
            value.for_each_operand(|op| {
                if let Some(p) = op.place() {
                    add_place_uses(p, live);
                }
            });
            match value {
                Rvalue::Discriminant(p) | Rvalue::IsUnique(p) | Rvalue::WeakLoad(p) => {
                    add_place_uses(p, live);
                }
                _ => {}
            }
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
    if let TerminatorKind::Call {
        dest: Some(d),
        callee,
        ..
    } = &term.kind
    {
        if d.is_local() {
            live.remove(&d.local);
        } else {
            add_place_uses(d, live);
        }
        if let MirCallee::Closure(cp) | MirCallee::FnPtr(cp) = callee {
            add_place_uses(cp, live);
        }
    } else if let TerminatorKind::Call { callee, .. } = &term.kind
        && let MirCallee::Closure(cp) | MirCallee::FnPtr(cp) = callee
    {
        add_place_uses(cp, live);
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
    rv.for_each_operand(|op| {
        if let Some(p) = op.place() {
            *counts.entry(p.local).or_insert(0) += 1;
        }
    });
    match rv {
        Rvalue::Discriminant(p) | Rvalue::IsUnique(p) | Rvalue::WeakLoad(p) => {
            *counts.entry(p.local).or_insert(0) += 1;
        }
        _ => {}
    }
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

#[allow(dead_code)]
fn _assert_block_ref(_: &BasicBlock) {}
