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

use finch_diagnostics::Span;

use crate::ir::term::Publication;
use crate::ir::{
    BlockId, ClassKind, HandoffArg, HandoffMeta, HandoffMode, LocalId, LocalKind, MirFunction,
    MirModule, Operand, Place, Rvalue, Statement, StatementKind, Terminator, TerminatorKind,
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
    let mut retirements = Vec::new();
    let mut claims = Vec::with_capacity(outgoing.len());

    // Finish preparing every outgoing slot before releasing any of its owners.
    for h_arg in outgoing.iter() {
        let Some(arg_op) = args.get_mut(h_arg.arg_index) else {
            continue;
        };
        let Some(arg_ty) = module.operand_ty(func, arg_op) else {
            continue;
        };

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

                // Different payloads can have a common sender-side owner.
                for &alias in &h_arg.aliases {
                    if retired_aliases.insert(alias) {
                        // Leave malformed metadata intact for the located verifier error.
                        let Some(decl) = func.local_decl(alias) else {
                            continue;
                        };
                        let alias_ty = &decl.ty;
                        let cyclic = alias_ty.reaches_cycle(module) || alias_ty.can_cycle(module);
                        retirements.push((alias, cyclic));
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

        claims.push(Outgoing {
            local: outgoing_local,
            reaches_cycle: arg_ty.reaches_cycle(module),
            relies_on_drain: h_arg.relies_on_drain,
            promotion: promotion_for(
                callee.publication(),
                h_arg,
                || arg_ty.needs_arc(module),
                || arg_ty.has_shareable_leaves(module),
            ),
        });
    }
    // The operand of a projected shared copy is now Move(temp). Preserve
    // the original mode so verification never infers a transfer from it.
    if let std::borrow::Cow::Owned(args) = outgoing {
        *handoff = Some(Box::new(HandoffMeta { args }));
    }

    let flags = func.locals.iter().enumerate().filter_map(|(index, decl)| {
        if let LocalKind::DropFlag { tracked } = decl.kind
            && retired_aliases.contains(&tracked)
        {
            return Some(LocalId::new(index as u32));
        }
        None
    });
    let block = &mut func.blocks[bb.index()];
    block.statements.extend(prep_stmts);
    emit_barriers(&retirements, flags, &claims, |barrier| {
        block.statements.push(barrier.statement(span, stats));
    });
    stats.sites_lowered += 1;
}

/// Keep the entire receiver graph private except for its shareable leaves
/// on an exclusive handoff. Service adapters retain their callbacks, whereas
/// spawn consumes a moved closure once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Promotion {
    Whole,
    Leaves,
}

pub(crate) fn promotion_for(
    publication: Option<Publication>,
    arg: &HandoffArg,
    needs_arc: impl FnOnce() -> bool,
    has_leaves: impl FnOnce() -> bool,
) -> Option<Promotion> {
    let shared = arg.mode == HandoffMode::ShareCopy
        || matches!(publication, Some(Publication::Service { callback }) if callback == arg.arg_index);
    if shared {
        needs_arc().then_some(Promotion::Whole)
    } else {
        has_leaves().then_some(Promotion::Leaves)
    }
}

pub(crate) struct Outgoing {
    pub local: LocalId,
    pub reaches_cycle: bool,
    pub relies_on_drain: bool,
    pub promotion: Option<Promotion>,
}

/// The only effects permitted between outgoing slot preparation and the
/// consuming call. Keep selection and ordering separate from MIR encoding.
#[derive(Clone, Copy)]
pub(crate) enum Barrier {
    Release(LocalId, bool),
    End(LocalId),
    Disarm(LocalId),
    Drain,
    Promote(LocalId, Promotion),
}

impl Barrier {
    fn statement(self, span: Span, stats: &mut HandoffStats) -> Statement {
        let op = match self {
            Self::Release(alias, cyclic) => {
                stats.aliases_retired += 1;
                return Statement::rc_dec(Place::local(alias), cyclic, span);
            }
            Self::End(alias) => StatementKind::StorageDead(alias),
            Self::Disarm(flag) => {
                return Statement::assign(
                    Place::local(flag),
                    Rvalue::Use(Operand::const_bool(false)),
                    span,
                );
            }
            Self::Drain => {
                stats.flushes_inserted += 1;
                StatementKind::FlushSuspects
            }
            Self::Promote(local, Promotion::Whole) => {
                stats.make_shared_inserted += 1;
                StatementKind::MakeShared(Place::local(local))
            }
            Self::Promote(local, Promotion::Leaves) => {
                stats.make_shared_leaves_inserted += 1;
                StatementKind::MakeSharedLeaves(Place::local(local))
            }
        };
        Statement::new(op, span)
    }
}

/// Complete one publication site. All private outgoing slots are live before
/// the first old claim is dropped. Every flag is cleared before the drain,
/// and only promotions may follow it before the consuming call.
pub(crate) fn emit_barriers(
    retirements: &[(LocalId, bool)],
    flags: impl Iterator<Item = LocalId>,
    claims: &[Outgoing],
    mut emit: impl FnMut(Barrier),
) {
    let mut needs_flush = claims
        .iter()
        .any(|arg| arg.reaches_cycle || arg.relies_on_drain);
    for &(alias, cyclic) in retirements {
        needs_flush |= cyclic;
        emit(Barrier::Release(alias, cyclic));
        emit(Barrier::End(alias));
    }
    // A path bypassing the call may still own the slot. On this path
    // subsequent conditional cleanup must not release it a second time.
    if !retirements.is_empty() {
        for flag in flags {
            emit(Barrier::Disarm(flag));
        }
    }
    if needs_flush {
        emit(Barrier::Drain);
    }
    for claim in claims {
        if let Some(kind) = claim.promotion {
            emit(Barrier::Promote(claim.local, kind));
        }
    }
}
