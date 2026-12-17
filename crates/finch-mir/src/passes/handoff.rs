//! Pre-send publication & handoff barrier lowering pass (`guide/src/isolation-and-sending.md#exclusive-ownership-transfer-with-sending`; historical design archive: `book/handoff.md`).
//!
//! Runs after ownership elaboration (`arc_elaborate`) on every cross-task
//! publication call (`rt_channel_send`, `rt_scope_spawn`, `rt_service_call`, or
//! explicit `MirFunction::handoff_sites`):
//!
//! 1. Moves each transferred (`sending`) root into a private outgoing slot.
//! 2. Emits `RcDec` + `StorageDead` on all redundant sender-side aliases
//!    **before** `FlushSuspects`, and strips any stale downstream drops of
//!    those aliases on successor blocks.
//! 3. Emits `FlushSuspects` when any outgoing payload has `reaches_cycle`,
//!    `relies_on_drain`, or retired a cyclic alias; omits it for proven acyclic
//!    payloads with no incoming cycle dependency.
//! 4. Emits `MakeShared` (for shared copies across tasks) or `MakeSharedLeaves`
//!    (for exclusive `sending` transfers with shareable ARC descendants) right
//!    before the consuming call.

use std::collections::{BTreeSet, VecDeque};

use crate::ir::{
    BlockId, HandoffArg, HandoffMeta, HandoffMode, LocalId, LocalKind, MirFunction, MirModule,
    Operand, Place, Rvalue, Statement, StatementKind, TerminatorKind,
};

/// Summary statistics returned by [`run_handoff_lowering`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HandoffStats {
    /// Number of cross-task publication sites lowered.
    pub sites_lowered: usize,
    /// Number of redundant sender-side aliases retired before `FlushSuspects`.
    pub aliases_retired: usize,
    /// Number of `FlushSuspects` barriers inserted.
    pub flushes_inserted: usize,
    /// Number of `MakeShared` barriers inserted.
    pub make_shared_inserted: usize,
    /// Number of `MakeSharedLeaves` barriers inserted.
    pub make_shared_leaves_inserted: usize,
}

/// Lowers cross-task publication barriers on `func`.
pub fn run_handoff_lowering(module: &MirModule, func: &mut MirFunction) -> HandoffStats {
    let mut stats = HandoffStats::default();

    // Collect every publication block: explicit `handoff_sites` + implicit runtime publication calls.
    let mut sites: Vec<(BlockId, HandoffMeta)> = Vec::new();
    for block in &func.blocks {
        let Some(term) = &block.terminator else {
            continue;
        };
        let TerminatorKind::Call { callee, args, .. } = &term.kind else {
            continue;
        };
        if let Some(meta) = func.handoff_sites.get(&block.id) {
            sites.push((block.id, meta.clone()));
        } else if callee.is_cross_task_publication() {
            // Synthesize default handoff metadata for ARC arguments of implicit publication calls.
            let mut inferred = Vec::new();
            for (idx, arg) in args.iter().enumerate() {
                if let Some(p) = arg.place()
                    && let Some(ty) = module.place_ty(func, p)
                    && ty.needs_arc(module)
                {
                    let mode = match arg {
                        Operand::Move(_) => HandoffMode::Transfer,
                        Operand::Copy(_) => HandoffMode::ShareCopy,
                        Operand::Const(_) => continue,
                    };
                    inferred.push(HandoffArg {
                        arg_index: idx,
                        mode,
                        aliases: Vec::new(),
                        relies_on_drain: false,
                    });
                }
            }
            if !inferred.is_empty() {
                sites.push((block.id, HandoffMeta { args: inferred }));
            }
        }
    }

    for (bb, meta) in sites {
        lower_publication_site(module, func, bb, &meta, &mut stats);
    }

    stats
}

fn lower_publication_site(
    module: &MirModule,
    func: &mut MirFunction,
    bb: BlockId,
    meta: &HandoffMeta,
    stats: &mut HandoffStats,
) {
    let Some(term) = func.blocks[bb.index()].terminator.clone() else {
        return;
    };
    let TerminatorKind::Call {
        callee,
        mut args,
        dest,
        ok,
        err,
        cancel,
        commits_grant,
    } = term.kind
    else {
        return;
    };
    let span = term.span;

    let mut prep_stmts: Vec<Statement> = Vec::new();
    let mut retired_aliases: BTreeSet<LocalId> = BTreeSet::new();
    let mut needs_flush = false;
    let mut outgoing_promotions: Vec<(LocalId, HandoffMode, crate::ir::MirType)> = Vec::new();

    // Step 1: Materialize private outgoing slots & retire redundant sender-side aliases
    //         BEFORE any `FlushSuspects`!
    for h_arg in &meta.args {
        let Some(arg_op) = args.get_mut(h_arg.arg_index) else {
            continue;
        };
        let Some(arg_ty) = operand_ty(module, func, arg_op) else {
            continue;
        };

        if arg_ty.reaches_cycle(module) || h_arg.relies_on_drain {
            needs_flush = true;
        }

        // Materialize private outgoing slot for Transfer arguments (or ensure local for promotion).
        let outgoing_local = match h_arg.mode {
            HandoffMode::Transfer => {
                let slot = func.add_local(
                    arg_ty.clone(),
                    LocalKind::Temp,
                    true,
                    Some("handoff_msg".into()),
                    span,
                    crate::ir::ScopeId::ROOT,
                );
                let orig_op = std::mem::replace(arg_op, Operand::move_local(slot));
                // Force a move into the private outgoing slot.
                let move_op = match orig_op {
                    Operand::Copy(p) | Operand::Move(p) => Operand::Move(p),
                    other => other,
                };
                prep_stmts.push(Statement::assign(
                    Place::local(slot),
                    Rvalue::Use(move_op),
                    span,
                ));

                // Retire every redundant sender-side alias BEFORE FlushSuspects!
                for &alias in &h_arg.aliases {
                    if retired_aliases.insert(alias) {
                        let alias_ty = &func.locals[alias.index()].ty;
                        let cyclic = alias_ty.reaches_cycle(module) || alias_ty.can_cycle(module);
                        if cyclic {
                            needs_flush = true;
                        }
                        prep_stmts.push(Statement::rc_dec(Place::local(alias), cyclic, span));
                        prep_stmts.push(Statement::new(StatementKind::StorageDead(alias), span));
                        stats.aliases_retired += 1;
                    }
                }

                slot
            }
            HandoffMode::ShareCopy => {
                if let Some(p) = arg_op.place()
                    && p.is_local()
                {
                    p.local
                } else {
                    let slot = func.add_local(
                        arg_ty.clone(),
                        LocalKind::Temp,
                        true,
                        Some("handoff_copy".into()),
                        span,
                        crate::ir::ScopeId::ROOT,
                    );
                    let orig_op = std::mem::replace(arg_op, Operand::move_local(slot));
                    prep_stmts.push(Statement::assign(
                        Place::local(slot),
                        Rvalue::Use(orig_op),
                        span,
                    ));
                    slot
                }
            }
        };

        outgoing_promotions.push((outgoing_local, h_arg.mode, arg_ty));
    }

    // Step 2: Emit `FlushSuspects` if any outgoing payload reaches a cycle,
    //         relies on draining a dead incoming ring, or retired a cyclic alias.
    if needs_flush {
        prep_stmts.push(Statement::new(StatementKind::FlushSuspects, span));
        stats.flushes_inserted += 1;
    }

    // Step 3: Emit count promotions (`MakeShared` / `MakeSharedLeaves`) AFTER
    //         `FlushSuspects` and IMMEDIATELY before the consuming send call.
    for (slot, mode, ty) in outgoing_promotions {
        match mode {
            HandoffMode::ShareCopy => {
                if ty.needs_arc(module) {
                    prep_stmts.push(Statement::new(
                        StatementKind::MakeShared(Place::local(slot)),
                        span,
                    ));
                    stats.make_shared_inserted += 1;
                }
            }
            HandoffMode::Transfer => {
                if ty.has_shareable_leaves(module) {
                    prep_stmts.push(Statement::new(
                        StatementKind::MakeSharedLeaves(Place::local(slot)),
                        span,
                    ));
                    stats.make_shared_leaves_inserted += 1;
                }
            }
        }
    }

    func.blocks[bb.index()].statements.extend(prep_stmts);
    func.blocks[bb.index()].terminator = Some(crate::ir::Terminator::new(
        TerminatorKind::Call {
            callee,
            args,
            dest,
            ok,
            err,
            cancel,
            commits_grant,
        },
        span,
    ));

    // Step 4: Remove any stale downstream `RcDec` / `StorageDead` on retired aliases
    //         in blocks reachable strictly after `bb` so no double-drop occurs!
    if !retired_aliases.is_empty() {
        strip_downstream_drops(func, ok, err, cancel, &retired_aliases);
    }

    stats.sites_lowered += 1;
}

fn strip_downstream_drops(
    func: &mut MirFunction,
    ok: BlockId,
    err: Option<BlockId>,
    cancel: Option<BlockId>,
    retired: &BTreeSet<LocalId>,
) {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(ok);
    if let Some(e) = err {
        queue.push_back(e);
    }
    if let Some(c) = cancel {
        queue.push_back(c);
    }

    while let Some(bb) = queue.pop_front() {
        if !visited.insert(bb) {
            continue;
        }
        // Stop stripping an alias if it is re-initialized along a successor block.
        let mut still_retired = retired.clone();
        let block = &mut func.blocks[bb.index()];
        let old_stmts = std::mem::take(&mut block.statements);
        let mut kept = Vec::with_capacity(old_stmts.len());
        for stmt in old_stmts {
            match &stmt.kind {
                StatementKind::Assign { dest, .. } if dest.is_local() => {
                    still_retired.remove(&dest.local);
                    kept.push(stmt);
                }
                StatementKind::RcDec { place, .. }
                    if place.is_local() && still_retired.contains(&place.local) =>
                {
                    // Drop already retired before `FlushSuspects`!
                }
                StatementKind::StorageDead(l) if still_retired.contains(l) => {
                    // Already marked dead before `FlushSuspects`!
                }
                _ => kept.push(stmt),
            }
        }
        block.statements = kept;

        if let Some(term) = &block.terminator {
            for succ in term.kind.successors() {
                if !visited.contains(&succ) {
                    queue.push_back(succ);
                }
            }
        }
    }
}

fn operand_ty(module: &MirModule, func: &MirFunction, op: &Operand) -> Option<crate::ir::MirType> {
    match op {
        Operand::Const(c) => Some(c.ty()),
        Operand::Copy(p) | Operand::Move(p) => module.place_ty(func, p),
    }
}
