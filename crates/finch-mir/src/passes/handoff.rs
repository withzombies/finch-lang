//! Pre-send publication & handoff barrier lowering pass (`guide/src/isolation-and-sending.md#sender-side-alias-invalidation`; historical design archive: `book/handoff.md`).
//!
//! Runs after ownership elaboration (`arc_elaborate`) on every cross-task
//! publication call, including service factories and requests:
//!
//! 1. Moves each transferred (`move`) root into a private outgoing slot.
//! 2. Emits `RcDec` + `StorageDead` on all redundant sender-side aliases
//!    **before** `FlushSuspects`. ARC has already accounted for the retirement
//!    when planning cleanup on each path out of the call.
//! 3. Emits `FlushSuspects` when any outgoing payload has `reaches_cycle`,
//!    `relies_on_drain`, or retired a cyclic alias; omits it for proven acyclic
//!    payloads with no incoming cycle dependency.
//! 4. Emits `MakeShared` (for shared copies and service callbacks) or `MakeSharedLeaves`
//!    (for exclusive `move` transfers with shareable ARC descendants) right
//!    before the consuming call.

use std::collections::BTreeSet;

use crate::ir::{
    BlockId, ClassKind, HandoffMode, LocalId, LocalKind, MirFunction, MirModule, Operand, Place,
    Rvalue, Statement, StatementKind, Terminator, TerminatorKind,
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

/// An actor handle starts shared. Flush local cycle candidates and publish
/// the shareable parts of each field before the handle can leave its creator.
/// Both explicit and synthesized initializers emit AllocClass.
pub(super) fn publish_initial_state(module: &MirModule, func: &mut MirFunction) {
    for block in &mut func.blocks {
        let mut insertions = Vec::new();
        for (idx, stmt) in block.statements.iter().enumerate() {
            let StatementKind::Assign {
                dest,
                value: Rvalue::AllocClass { class_id, .. },
            } = &stmt.kind
            else {
                continue;
            };
            let Some(actor) = module
                .class_def(*class_id)
                .filter(|c| c.kind == ClassKind::Actor)
            else {
                continue;
            };
            // The caller can keep an alias of a Send field. A private
            // field belongs exclusively to the actor, including across
            // turns. Promoting its entire graph would hide private cycles.
            insertions.push((idx, Statement::new(StatementKind::FlushSuspects, stmt.span)));
            for (field, info) in actor.fields.iter().enumerate() {
                if info.ty.needs_arc(module) {
                    let place = dest.clone().class_field(field);
                    let kind = if info.ty.is_send(module) {
                        StatementKind::MakeShared(place)
                    } else {
                        StatementKind::MakeSharedLeaves(place)
                    };
                    insertions.push((idx, Statement::new(kind, stmt.span)));
                }
            }
        }
        if insertions.is_empty() {
            continue;
        }
        let old = std::mem::take(&mut block.statements);
        block.statements.reserve(old.len() + insertions.len());
        let mut pending = insertions.into_iter().peekable();
        for (idx, stmt) in old.into_iter().enumerate() {
            block.statements.push(stmt);
            while let Some((_, publication)) = pending.next_if(|(at, _)| *at == idx) {
                block.statements.push(publication);
            }
        }
    }
}

/// Lowers cross-task publication barriers on `func`.
pub fn run_handoff_lowering(module: &MirModule, func: &mut MirFunction) -> HandoffStats {
    let mut stats = HandoffStats::default();

    for index in 0..func.blocks.len() {
        let block = &mut func.blocks[index];
        if !matches!(block.terminator.as_ref().map(|t| &t.kind),
            Some(TerminatorKind::Call { callee, handoff, .. })
            if handoff.is_some() || callee.is_cross_task_publication())
        {
            continue;
        }
        // Own the call while introducing outgoing slots in its function.
        if let Some(mut term) = block.terminator.take() {
            let bb = block.id;
            lower_publication_site(module, func, bb, &mut term, &mut stats);
            func.blocks[index].terminator = Some(term);
        }
    }
    stats
}

fn lower_publication_site(
    module: &MirModule,
    func: &mut MirFunction,
    bb: BlockId,
    term: &mut Terminator,
    stats: &mut HandoffStats,
) {
    let TerminatorKind::Call {
        callee,
        args,
        handoff,
        ..
    } = &mut term.kind
    else {
        return;
    };
    let outgoing = callee.handoff_args(module, func, args, handoff.as_deref());
    if outgoing.is_empty() {
        return;
    }
    let span = term.span;

    let mut prep_stmts: Vec<Statement> = Vec::new();
    let mut retired_aliases: BTreeSet<LocalId> = BTreeSet::new();
    let mut needs_flush = false;
    let mut outgoing_promotions = Vec::new();

    // Step 1: Materialize private outgoing slots & retire redundant sender-side aliases
    //         BEFORE any `FlushSuspects`!
    for h_arg in outgoing.iter() {
        let Some(arg_op) = args.get_mut(h_arg.arg_index) else {
            continue;
        };
        let Some(arg_ty) = module.operand_ty(func, arg_op) else {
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
                        // Leave malformed metadata intact for the located verifier error.
                        let Some(decl) = func.local_decl(alias) else {
                            continue;
                        };
                        let alias_ty = &decl.ty;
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

        // A spawn consumes its environment once. A moved private capture
        // must keep local counts. Service adapters retain shared callbacks.
        let shared = h_arg.mode == HandoffMode::ShareCopy
            || matches!(
                callee.publication(),
                Some(crate::ir::term::Publication::Service { callback }) if callback == h_arg.arg_index
            );
        let place = Place::local(outgoing_local);
        if shared && arg_ty.needs_arc(module) {
            outgoing_promotions.push(StatementKind::MakeShared(place));
            stats.make_shared_inserted += 1;
        } else if !shared && arg_ty.has_shareable_leaves(module) {
            outgoing_promotions.push(StatementKind::MakeSharedLeaves(place));
            stats.make_shared_leaves_inserted += 1;
        }
    }

    // On a path that bypasses this call a retired local may still own its
    // value. Keep ARC's conditional cleanup flags in sync after the release.
    if !retired_aliases.is_empty() {
        for (index, decl) in func.locals.iter().enumerate() {
            if let LocalKind::DropFlag { tracked } = decl.kind
                && retired_aliases.contains(&tracked)
            {
                prep_stmts.push(Statement::assign(
                    Place::local(LocalId::new(index as u32)),
                    Rvalue::Use(Operand::const_bool(false)),
                    span,
                ));
            }
        }
    }

    // Step 2: Emit `FlushSuspects` if any outgoing payload reaches a cycle,
    //         relies on draining a dead incoming ring, or retired a cyclic alias.
    if needs_flush {
        prep_stmts.push(Statement::new(StatementKind::FlushSuspects, span));
        stats.flushes_inserted += 1;
    }

    // Step 3: Emit count promotions (`MakeShared` / `MakeSharedLeaves`) AFTER
    //         `FlushSuspects` and IMMEDIATELY before the consuming send call.
    prep_stmts.extend(
        outgoing_promotions
            .into_iter()
            .map(|kind| Statement::new(kind, span)),
    );
    func.blocks[bb.index()].statements.extend(prep_stmts);
    stats.sites_lowered += 1;
}
