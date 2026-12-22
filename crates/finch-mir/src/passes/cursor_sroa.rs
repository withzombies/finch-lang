//! Scalar replacement for non-escaping range, array and string cursors.
//!
//! A cursor stays on the heap if a call, a return or storage in another
//! aggregate can expose its identity. Otherwise each field gets one local
//! shared by all aliases. This removes cursor allocation and reference-count
//! updates while preserving ARC ownership of the snapshot and loop polls.
//!
//! An unused traversal scope can also disappear when it never starts a
//! child or escapes to a factory.

use std::collections::{BTreeMap, BTreeSet};

use finch_abi::symbols;

use crate::ir::{
    ClassId, ClassKind, LocalId, LocalKind, MirCallee, MirFunction, MirModule, MirType, Operand,
    Place, Projection, Rvalue, Statement, StatementKind, Terminator, TerminatorKind,
};

/// Summary statistics returned by [`run_cursor_sroa`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorSroaStats {
    /// Number of cursor `AllocClass` instances scalar-replaced into field locals.
    pub cursors_replaced: usize,
    /// Number of cursor `RcInc`/`RcDec` statements eliminated.
    pub cursor_rc_ops_eliminated: usize,
    /// Number of unused traversal scopes elided.
    pub scopes_elided: usize,
}

struct CursorCandidate {
    root_local: LocalId,
    class_id: ClassId,
    aliases: BTreeSet<LocalId>,
}

/// Replaces eligible local cursors and removes unused traversal scopes.
pub fn run_cursor_sroa(module: &MirModule, func: &mut MirFunction) -> CursorSroaStats {
    let mut stats = CursorSroaStats::default();

    let candidates = find_non_escaping_cursors(module, func);
    for cand in candidates {
        replace_cursor(module, func, &cand, &mut stats);
    }

    elide_unused_traversal_scopes(func, &mut stats);
    stats
}

fn find_non_escaping_cursors(module: &MirModule, func: &MirFunction) -> Vec<CursorCandidate> {
    let mut alloc_counts: BTreeMap<LocalId, (ClassId, usize)> = BTreeMap::new();
    for block in &func.blocks {
        for stmt in &block.statements {
            if let StatementKind::Assign {
                dest,
                value: Rvalue::AllocClass { class_id, .. },
            } = &stmt.kind
                && dest.is_local()
                && let Some(class_def) = module.class_def(*class_id)
                && matches!(
                    class_def.kind,
                    ClassKind::RangeCursor { .. }
                        | ClassKind::ArrayCursor { .. }
                        | ClassKind::StringCursor
                )
            {
                let entry = alloc_counts.entry(dest.local).or_insert((*class_id, 0));
                entry.1 += 1;
            }
        }
    }

    let mut result = Vec::new();
    for (root_local, (class_id, count)) in alloc_counts {
        if count != 1 {
            continue;
        }
        let aliases = func.with_copies([root_local]);

        // An alias can outlive the name which created the snapshot. If a
        // release can run Drop or clear a weak reference, ARC must determine
        // which of the aliases owns the final claim on each path.
        let shared_observable = aliases.len() > 1
            && module.class_def(class_id).is_some_and(|def| {
                def.fields
                    .iter()
                    .any(|field| field.ty.release_is_observable(module))
            });
        if !cursor_escapes(func, root_local, &aliases, shared_observable) {
            result.push(CursorCandidate {
                root_local,
                class_id,
                aliases,
            });
        }
    }

    result
}

/// Returns `true` if any local in `aliases` escapes or is used in a way that
/// prevents scalar replacement of its fields.
fn cursor_escapes(
    func: &MirFunction,
    root_local: LocalId,
    aliases: &BTreeSet<LocalId>,
    shared_observable: bool,
) -> bool {
    if aliases.contains(&LocalId::RETURN_PLACE) || func.params.iter().any(|p| aliases.contains(p)) {
        return true;
    }
    let is_alias = |p: &Place| p.whole().is_some_and(|id| aliases.contains(&id));
    let escapes = |p: &Place| aliases.contains(&p.local) && !is_cursor_field(p);

    for block in &func.blocks {
        for stmt in &block.statements {
            let mut escaped = false;
            match &stmt.kind {
                StatementKind::Assign { dest, value } if is_alias(dest) => match value {
                    // The definition and copies between aliases disappear.
                    // Any other write means that an alias has two sources.
                    Rvalue::AllocClass { .. } if dest.local == root_local => {
                        value.for_each_place(|p| escaped |= escapes(p));
                    }
                    Rvalue::Use(Operand::Copy(source) | Operand::Move(source)) => {
                        escaped = !is_alias(source);
                    }
                    _ => escaped = true,
                },
                // Counting a whole cursor can only be lowered safely when there is a
                // single alias (otherwise dropping one alias in already-elaborated MIR
                // could drop or leak owned fields like `Array<T>` snapshots).
                StatementKind::RcInc(p) | StatementKind::RcDec { place: p, .. } if is_alias(p) => {
                    escaped = aliases.len() > 1;
                }
                StatementKind::StorageDead(local) => {
                    escaped = shared_observable && aliases.contains(local);
                }
                kind => kind.for_each_place(|p| escaped |= escapes(p)),
            }
            if escaped {
                return true;
            }
        }

        match block.terminator.as_ref().map(|term| &term.kind) {
            Some(TerminatorKind::Call {
                callee, dest, args, ..
            }) => {
                let args = args.iter().filter_map(Operand::place);
                if call_exposes_cursor(callee, dest.as_ref(), args, |id| aliases.contains(&id)) {
                    return true;
                }
            }
            Some(kind) => {
                let mut escaped = false;
                kind.for_each_place(|p| escaped |= escapes(p));
                if escaped {
                    return true;
                }
            }
            None => {}
        }
    }
    false
}

/// A callee can retain the cursor even when the caller discards its result.
/// Field accesses can be rewritten to use the individual field locals.
pub(crate) fn call_exposes_cursor<'a>(
    callee: &MirCallee,
    dest: Option<&Place>,
    mut args: impl Iterator<Item = &'a Place>,
    is_alias: impl Fn(LocalId) -> bool,
) -> bool {
    let escapes = |p: &Place| is_alias(p.local) && !is_cursor_field(p);
    dest.is_some_and(escapes)
        || matches!(callee, MirCallee::Closure(p) | MirCallee::FnPtr(p) if escapes(p))
        || args.any(escapes)
}

fn is_cursor_field(p: &Place) -> bool {
    matches!(p.projections.first(), Some(Projection::ClassField(_)))
}

fn replace_cursor(
    module: &MirModule,
    func: &mut MirFunction,
    cand: &CursorCandidate,
    stats: &mut CursorSroaStats,
) {
    let Some(class_def) = module.class_def(cand.class_id) else {
        return;
    };
    let root_decl = func.locals[cand.root_local.index()].clone();
    let base_name = root_decl
        .name
        .clone()
        .unwrap_or_else(|| format!("cursor_{}", cand.root_local.raw()));

    // Allocate one scalar local per class field. A function releases its
    // locals in reverse order when it returns, so the snapshot takes the place
    // of the cursor.
    let mut replaces_root = false;
    let mut field_locals = Vec::with_capacity(class_def.fields.len());
    for field in &class_def.fields {
        let name = Some(format!("{base_name}_{}", field.name));
        let ty = field.ty.clone();
        let local = if !replaces_root && ty.needs_arc(module) {
            replaces_root = true;
            let root = &mut func.locals[cand.root_local.index()];
            (root.ty, root.name, root.is_mutable) = (ty, name, true);
            cand.root_local
        } else {
            let (kind, span) = (LocalKind::Temp, root_decl.span);
            func.add_local(ty, kind, true, name, span, root_decl.scope)
        };
        field_locals.push((local, field.ty.clone()));
    }

    let rewrite_place = |p: &mut Place| {
        if cand.aliases.contains(&p.local)
            && let Some(Projection::ClassField(idx)) = p.projections.first().copied()
            && let Some((scalar_local, _)) = field_locals.get(idx)
        {
            p.local = *scalar_local;
            p.projections.remove(0);
        }
    };

    for block in &mut func.blocks {
        let old_stmts = std::mem::take(&mut block.statements);
        let mut new_stmts = Vec::with_capacity(old_stmts.len());

        for mut stmt in old_stmts {
            let is_alias = |p: &Place| p.whole().is_some_and(|id| cand.aliases.contains(&id));
            // The owned fields of a cursor that has one name end with it.
            let owned = |stmts: &mut Vec<Statement>,
                         end: &dyn Fn(LocalId, &MirType) -> Statement| {
                if cand.aliases.len() == 1 {
                    for (local, ty) in field_locals.iter().rev() {
                        if ty.needs_arc(module) {
                            stmts.push(end(*local, ty));
                        }
                    }
                }
            };
            let span = stmt.span;
            match &mut stmt.kind {
                StatementKind::Assign { dest, value } if is_alias(dest) => {
                    // Copies between aliases disappear.
                    if let Rvalue::AllocClass { fields, .. } = value {
                        for (mut op, (local, _)) in fields.drain(..).zip(&field_locals) {
                            if let Some(p) = op.place_mut() {
                                rewrite_place(p);
                            }
                            let dest = Place::local(*local);
                            new_stmts.push(Statement::assign(dest, Rvalue::Use(op), span));
                        }
                        stats.cursors_replaced += 1;
                    }
                }
                StatementKind::RcInc(p) if is_alias(p) => stats.cursor_rc_ops_eliminated += 1,
                StatementKind::RcDec { place, .. } if is_alias(place) => {
                    stats.cursor_rc_ops_eliminated += 1;
                    owned(&mut new_stmts, &|local, ty| {
                        Statement::rc_dec(Place::local(local), ty.reaches_cycle(module), span)
                    });
                }
                // Before ARC elaboration this marker may be the only
                // indication that the cursor's snapshot ends here.
                StatementKind::StorageDead(l) if cand.aliases.contains(l) => {
                    owned(&mut new_stmts, &|local, _| {
                        Statement::new(StatementKind::StorageDead(local), span)
                    });
                }
                StatementKind::StorageLive(l) if cand.aliases.contains(l) => {}
                kind => {
                    kind.for_each_place_mut(rewrite_place);
                    new_stmts.push(stmt);
                }
            }
        }
        block.statements = new_stmts;

        if let Some(term) = &mut block.terminator {
            term.kind.for_each_place_mut(rewrite_place);
        }
    }
}

/// The call that begins, cancels, drains or ends a scope held in a local.
fn scope_call(kind: &TerminatorKind) -> Option<(&str, LocalId)> {
    let TerminatorKind::Call {
        callee, args, dest, ..
    } = kind
    else {
        return None;
    };
    let name = callee.runtime_name()?;
    let scope = match name {
        symbols::RT_SCOPE_BEGIN => dest.as_ref(),
        symbols::RT_SCOPE_CANCEL | symbols::RT_SCOPE_DRAIN | symbols::RT_SCOPE_END => {
            args.first().and_then(Operand::place)
        }
        _ => None,
    };
    Some((name, scope?.whole()?))
}

/// Elides runtime traversal scopes (`rt_scope_begin` / `cancel` / `drain` / `end`)
/// whose scope local is NEVER passed to `rt_scope_spawn` or any other function.
fn elide_unused_traversal_scopes(func: &mut MirFunction, stats: &mut CursorSroaStats) {
    let terminators = || {
        let blocks = func.blocks.iter();
        blocks.filter_map(|block| Some(&block.terminator.as_ref()?.kind))
    };
    let mut unused: BTreeSet<_> = terminators()
        .filter_map(scope_call)
        .filter(|(name, _)| *name == symbols::RT_SCOPE_BEGIN)
        .map(|(_, scope)| scope)
        .collect();
    if unused.is_empty() {
        return;
    }
    for stmt in func.blocks.iter().flat_map(|block| &block.statements) {
        stmt.kind.for_each_place(|p| {
            unused.remove(&p.local);
        });
    }
    for kind in terminators() {
        // A drain with a destination reports a failure of its children.
        let reports = matches!(kind, TerminatorKind::Call { dest: Some(_), callee, .. }
            if callee.runtime_name() == Some(symbols::RT_SCOPE_DRAIN));
        if reports || scope_call(kind).is_none() {
            kind.for_each_place(|p| {
                unused.remove(&p.local);
            });
        }
    }
    if unused.is_empty() {
        return;
    }

    // Continue after each of the calls, without the masks around the wait.
    let mut unmask_blocks = BTreeSet::new();
    for block in &mut func.blocks {
        let Some(term) = &block.terminator else {
            continue;
        };
        let (Some((name, scope)), TerminatorKind::Call { ok, .. }) =
            (scope_call(&term.kind), &term.kind)
        else {
            continue;
        };
        if !unused.contains(&scope) {
            continue;
        }
        match name {
            symbols::RT_SCOPE_BEGIN => stats.scopes_elided += 1,
            symbols::RT_SCOPE_DRAIN => {
                let masks = |s: &mut Statement| s.kind == StatementKind::SetCancelMask(true);
                block.statements.pop_if(masks);
            }
            symbols::RT_SCOPE_END => {
                unmask_blocks.insert(*ok);
            }
            _ => {}
        }
        block.terminator = Some(Terminator::goto(*ok, term.span));
    }

    for bb in unmask_blocks {
        let stmts = &mut func.blocks[bb.index()].statements;
        if let Some(pos) = stmts
            .iter()
            .position(|s| matches!(s.kind, StatementKind::SetCancelMask(false)))
        {
            stmts.remove(pos);
        }
    }

    for scope in &mut func.scopes {
        if let Some(local) = scope.child_scope_local
            && unused.contains(&local)
        {
            scope.child_scope_local = None;
        }
    }
}
