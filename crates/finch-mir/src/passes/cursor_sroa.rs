//! Scalar Replacement of Aggregates (SROA) for non-escaping direct `Range` and
//! `Array` cursors (`guide/src/stdlib/streams.md#the-pull-model-iterablecursorin`; historical design archive: `book/mir.md#cursor-placement`, `book/cranelift.md#an-array-cursor-as-a-loop`).
//!
//! When a concrete `ClassKind::RangeCursor` or `ClassKind::ArrayCursor`
//! allocation does not escape the enclosing function (no external calls, no
//! storage into heap/aggregate slots, no identity observation, no return):
//! - Replaces the heap `AllocClass` with direct scalar field locals
//!   (e.g. `index`, `bound`, `snapshot`, `len`).
//! - Rewrites every `ClassField(i)` projection on the cursor (and its local
//!   aliases) to the corresponding scalar local.
//! - Eliminates cursor heap allocation and per-step cursor `RcInc`/`RcDec`
//!   while preserving `snapshot` ARC ownership and back-edge `PollCheck`!
//! - Elides redundant traversal scopes (`rt_scope_begin`/`cancel`/`drain`/`end`)
//!   that never spawn a child or escape to any factory.

use std::collections::{BTreeMap, BTreeSet};

use finch_abi::symbols;

use crate::ir::{
    ClassId, ClassKind, LocalId, LocalKind, MirCallee, MirFunction, MirModule, Operand, Place,
    Projection, Rvalue, Statement, StatementKind, TerminatorKind,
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

/// Runs direct `Range` / `Array` cursor scalar replacement and unused traversal
/// scope elision on `func`.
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
                    ClassKind::RangeCursor { .. } | ClassKind::ArrayCursor { .. }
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
        // Build transitive alias set of `root_local`.
        let mut aliases = BTreeSet::new();
        aliases.insert(root_local);
        loop {
            let mut added = false;
            for block in &func.blocks {
                for stmt in &block.statements {
                    if let StatementKind::Assign {
                        dest,
                        value: Rvalue::Use(Operand::Copy(src) | Operand::Move(src)),
                    } = &stmt.kind
                        && dest.is_local()
                        && src.is_local()
                        && aliases.contains(&src.local)
                        && aliases.insert(dest.local)
                    {
                        added = true;
                    }
                }
            }
            if !added {
                break;
            }
        }

        if !cursor_escapes(func, root_local, &aliases) {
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
fn cursor_escapes(func: &MirFunction, root_local: LocalId, aliases: &BTreeSet<LocalId>) -> bool {
    if aliases.contains(&LocalId::RETURN_PLACE) {
        return true;
    }
    for &param in &func.params {
        if aliases.contains(&param) {
            return true;
        }
    }

    let place_is_bare_alias = |p: &Place| p.is_local() && aliases.contains(&p.local);
    let place_is_valid_field_proj = |p: &Place| {
        aliases.contains(&p.local)
            && matches!(p.projections.first(), Some(Projection::ClassField(_)))
    };

    let check_place_non_escaping = |p: &Place| -> bool {
        if !aliases.contains(&p.local) {
            return true;
        }
        // Bare cursor place escapes; projected `ClassField` access is safe to rewrite!
        place_is_valid_field_proj(p)
    };

    for block in &func.blocks {
        for stmt in &block.statements {
            match &stmt.kind {
                StatementKind::Assign { dest, value } => {
                    // Single AllocClass definition of root_local is allowed.
                    if dest.is_local()
                        && dest.local == root_local
                        && matches!(value, Rvalue::AllocClass { .. })
                    {
                        let mut field_uses_alias = false;
                        value.for_each_operand(|op| {
                            if let Some(p) = op.place()
                                && !check_place_non_escaping(p)
                            {
                                field_uses_alias = true;
                            }
                        });
                        if field_uses_alias {
                            return true;
                        }
                        continue;
                    }

                    // Pure local alias copy/move within `aliases` is allowed.
                    if place_is_bare_alias(dest)
                        && let Rvalue::Use(Operand::Copy(src) | Operand::Move(src)) = value
                        && place_is_bare_alias(src)
                    {
                        continue;
                    }

                    // Any other write directly to an alias local means non-SROA merge/redef.
                    if place_is_bare_alias(dest) {
                        return true;
                    }
                    if !check_place_non_escaping(dest) {
                        return true;
                    }

                    let mut escaped = false;
                    value.for_each_operand(|op| {
                        if let Some(p) = op.place()
                            && !check_place_non_escaping(p)
                        {
                            escaped = true;
                        }
                    });
                    match value {
                        Rvalue::Discriminant(p) | Rvalue::IsUnique(p) | Rvalue::WeakLoad(p)
                            if !check_place_non_escaping(p) =>
                        {
                            escaped = true;
                        }
                        _ => {}
                    }
                    if escaped {
                        return true;
                    }
                }
                StatementKind::RcInc(p) | StatementKind::RcDec { place: p, .. } => {
                    // Cursor-level RcInc/RcDec can only be lowered safely when there is a
                    // single alias (otherwise dropping one alias in already-elaborated MIR
                    // could drop or leak owned fields like `Array<T>` snapshots).
                    if p.is_local() && aliases.contains(&p.local) && aliases.len() > 1 {
                        return true;
                    }
                    if aliases.contains(&p.local) && !p.is_local() && !place_is_valid_field_proj(p)
                    {
                        return true;
                    }
                }
                StatementKind::StorageLive(_) | StatementKind::StorageDead(_) => {}
                StatementKind::WeakStore { dest, value } => {
                    if !check_place_non_escaping(dest) {
                        return true;
                    }
                    if let Some(p) = value.place()
                        && !check_place_non_escaping(p)
                    {
                        return true;
                    }
                }
                StatementKind::WeakClear(p)
                | StatementKind::MakeShared(p)
                | StatementKind::MakeSharedLeaves(p) => {
                    if !check_place_non_escaping(p) {
                        return true;
                    }
                }
                StatementKind::FlushSuspects
                | StatementKind::ArmExitAction(_)
                | StatementKind::ConsumeExitAction(_)
                | StatementKind::SetCancelMask(_)
                | StatementKind::PollCheck => {}
            }
        }

        if let Some(term) = &block.terminator {
            let mut escaped = false;
            term.kind.for_each_operand(|op| {
                if let Some(p) = op.place()
                    && !check_place_non_escaping(p)
                {
                    escaped = true;
                }
            });
            if let TerminatorKind::Call {
                dest: Some(d),
                callee,
                ..
            } = &term.kind
            {
                if !check_place_non_escaping(d) {
                    escaped = true;
                }
                if let MirCallee::Closure(cp) | MirCallee::FnPtr(cp) = callee
                    && !check_place_non_escaping(cp)
                {
                    escaped = true;
                }
            } else if let TerminatorKind::Call { callee, .. } = &term.kind
                && let MirCallee::Closure(cp) | MirCallee::FnPtr(cp) = callee
                && !check_place_non_escaping(cp)
            {
                escaped = true;
            }
            if escaped {
                return true;
            }
        }
    }

    false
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

    // Allocate one scalar local per class field.
    let mut field_locals = Vec::with_capacity(class_def.fields.len());
    for field in &class_def.fields {
        let local = func.add_local(
            field.ty.clone(),
            LocalKind::Temp,
            true,
            Some(format!("{base_name}_{}", field.name)),
            root_decl.span,
            root_decl.scope,
        );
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
            match &mut stmt.kind {
                StatementKind::Assign { dest, value } => {
                    if dest.is_local()
                        && dest.local == cand.root_local
                        && let Rvalue::AllocClass { fields, .. } = value
                    {
                        for (i, field_op) in fields.drain(..).enumerate() {
                            if let Some((scalar_local, _)) = field_locals.get(i) {
                                let mut op = field_op;
                                if let Some(p) = op.place_mut() {
                                    rewrite_place(p);
                                }
                                new_stmts.push(Statement::assign(
                                    Place::local(*scalar_local),
                                    Rvalue::Use(op),
                                    stmt.span,
                                ));
                            }
                        }
                        stats.cursors_replaced += 1;
                        continue;
                    }

                    // Drop alias copy/move statements inside the cursor alias set.
                    if dest.is_local()
                        && cand.aliases.contains(&dest.local)
                        && let Rvalue::Use(Operand::Copy(src) | Operand::Move(src)) = value
                        && src.is_local()
                        && cand.aliases.contains(&src.local)
                    {
                        continue;
                    }

                    rewrite_place(dest);
                    value.for_each_operand_mut(|op| {
                        if let Some(p) = op.place_mut() {
                            rewrite_place(p);
                        }
                    });
                    match value {
                        Rvalue::Discriminant(p) | Rvalue::IsUnique(p) | Rvalue::WeakLoad(p) => {
                            rewrite_place(p);
                        }
                        _ => {}
                    }
                    new_stmts.push(stmt);
                }
                StatementKind::RcInc(p) => {
                    if p.is_local() && cand.aliases.contains(&p.local) {
                        stats.cursor_rc_ops_eliminated += 1;
                        continue;
                    }
                    rewrite_place(p);
                    new_stmts.push(stmt);
                }
                StatementKind::RcDec { place, .. } => {
                    if place.is_local() && cand.aliases.contains(&place.local) {
                        stats.cursor_rc_ops_eliminated += 1;
                        // If scalarizing already-elaborated MIR for a single-owner cursor,
                        // lower the cursor's final release into releases of its owned ARC fields
                        // (e.g. `Array<T>` snapshot) so snapshot ownership is preserved!
                        if cand.aliases.len() == 1 {
                            for (scalar_local, fty) in field_locals.iter().rev() {
                                if fty.needs_arc(module) {
                                    new_stmts.push(Statement::rc_dec(
                                        Place::local(*scalar_local),
                                        fty.reaches_cycle(module),
                                        stmt.span,
                                    ));
                                }
                            }
                        }
                        continue;
                    }
                    rewrite_place(place);
                    new_stmts.push(stmt);
                }
                StatementKind::StorageLive(l) | StatementKind::StorageDead(l) => {
                    if cand.aliases.contains(l) {
                        continue;
                    }
                    new_stmts.push(stmt);
                }
                StatementKind::WeakStore { dest, value } => {
                    rewrite_place(dest);
                    if let Some(p) = value.place_mut() {
                        rewrite_place(p);
                    }
                    new_stmts.push(stmt);
                }
                StatementKind::WeakClear(p)
                | StatementKind::MakeShared(p)
                | StatementKind::MakeSharedLeaves(p) => {
                    rewrite_place(p);
                    new_stmts.push(stmt);
                }
                StatementKind::FlushSuspects
                | StatementKind::ArmExitAction(_)
                | StatementKind::ConsumeExitAction(_)
                | StatementKind::SetCancelMask(_)
                | StatementKind::PollCheck => {
                    new_stmts.push(stmt);
                }
            }
        }
        block.statements = new_stmts;

        if let Some(term) = &mut block.terminator {
            term.kind.for_each_operand_mut(|op| {
                if let Some(p) = op.place_mut() {
                    rewrite_place(p);
                }
            });
            if let TerminatorKind::Call { dest, callee, .. } = &mut term.kind {
                if let Some(d) = dest {
                    rewrite_place(d);
                }
                if let MirCallee::Closure(cp) | MirCallee::FnPtr(cp) = callee {
                    rewrite_place(cp);
                }
            }
        }
    }
}

/// Elides runtime traversal scopes (`rt_scope_begin` / `cancel` / `drain` / `end`)
/// whose scope local is NEVER passed to `rt_scope_spawn` or any other function.
fn elide_unused_traversal_scopes(func: &mut MirFunction, stats: &mut CursorSroaStats) {
    // 1. Collect all locals produced by `rt_scope_begin`.
    let mut scope_locals = BTreeSet::new();
    for block in &func.blocks {
        if let Some(term) = &block.terminator
            && let TerminatorKind::Call {
                callee,
                dest: Some(dest),
                ..
            } = &term.kind
            && callee.runtime_name() == Some(symbols::RT_SCOPE_BEGIN)
            && dest.is_local()
            && !func
                .local_decl(dest.local)
                .and_then(|d| d.name.as_deref())
                .is_some_and(|n| n.starts_with("par_"))
        {
            scope_locals.insert(dest.local);
        }
    }

    if scope_locals.is_empty() {
        return;
    }

    // 2. Filter out any scope local used anywhere outside the 4 lifecycle calls
    //    (`rt_scope_begin`, `rt_scope_cancel`, `rt_scope_drain`, `rt_scope_end`).
    let mut used_scopes = BTreeSet::new();
    for block in &func.blocks {
        for stmt in &block.statements {
            match &stmt.kind {
                StatementKind::Assign { dest, value } => {
                    if scope_locals.contains(&dest.local) {
                        used_scopes.insert(dest.local);
                    }
                    value.for_each_operand(|op| {
                        if let Some(p) = op.place()
                            && scope_locals.contains(&p.local)
                        {
                            used_scopes.insert(p.local);
                        }
                    });
                }
                StatementKind::RcInc(p)
                | StatementKind::RcDec { place: p, .. }
                | StatementKind::MakeShared(p)
                | StatementKind::MakeSharedLeaves(p)
                | StatementKind::WeakClear(p)
                    if scope_locals.contains(&p.local) =>
                {
                    used_scopes.insert(p.local);
                }
                StatementKind::WeakStore { dest, value } => {
                    if scope_locals.contains(&dest.local) {
                        used_scopes.insert(dest.local);
                    }
                    if let Some(p) = value.place()
                        && scope_locals.contains(&p.local)
                    {
                        used_scopes.insert(p.local);
                    }
                }
                _ => {}
            }
        }
        if let Some(term) = &block.terminator {
            let is_lifecycle = match &term.kind {
                TerminatorKind::Call { callee, .. } => matches!(
                    callee.runtime_name(),
                    Some(
                        symbols::RT_SCOPE_BEGIN
                            | symbols::RT_SCOPE_CANCEL
                            | symbols::RT_SCOPE_DRAIN
                            | symbols::RT_SCOPE_END
                    )
                ),
                _ => false,
            };
            if !is_lifecycle {
                term.kind.for_each_operand(|op| {
                    if let Some(p) = op.place()
                        && scope_locals.contains(&p.local)
                    {
                        used_scopes.insert(p.local);
                    }
                });
            }
        }
    }

    let unused: BTreeSet<LocalId> = scope_locals.difference(&used_scopes).copied().collect();
    if unused.is_empty() {
        return;
    }

    // 3. Replace lifecycle calls on unused scope locals with direct `Goto(ok)`,
    //    and remove matched `SetCancelMask(true)` / `SetCancelMask(false)` around
    //    the elided `rt_scope_drain` -> `rt_scope_end` -> `done` sequence.
    let mut unmask_blocks = BTreeSet::new();
    for block in &mut func.blocks {
        let Some(term) = &block.terminator else {
            continue;
        };
        let TerminatorKind::Call {
            callee,
            args,
            dest,
            ok,
            ..
        } = &term.kind
        else {
            continue;
        };
        let ok_target = *ok;
        let span = term.span;
        match callee.runtime_name() {
            Some(symbols::RT_SCOPE_BEGIN) => {
                if let Some(d) = dest
                    && d.is_local()
                    && unused.contains(&d.local)
                {
                    block.terminator = Some(crate::ir::Terminator::new(
                        TerminatorKind::Goto(ok_target),
                        span,
                    ));
                    stats.scopes_elided += 1;
                }
            }
            Some(symbols::RT_SCOPE_CANCEL) => {
                if let Some(p) = args.first().and_then(Operand::place)
                    && p.is_local()
                    && unused.contains(&p.local)
                {
                    block.terminator = Some(crate::ir::Terminator::new(
                        TerminatorKind::Goto(ok_target),
                        span,
                    ));
                }
            }
            Some(symbols::RT_SCOPE_DRAIN) => {
                if let Some(p) = args.first().and_then(Operand::place)
                    && p.is_local()
                    && unused.contains(&p.local)
                {
                    // Remove trailing `SetCancelMask(true)` emitted right before `rt_scope_drain`.
                    if matches!(
                        block.statements.last().map(|s| &s.kind),
                        Some(StatementKind::SetCancelMask(true))
                    ) {
                        block.statements.pop();
                    }
                    block.terminator = Some(crate::ir::Terminator::new(
                        TerminatorKind::Goto(ok_target),
                        span,
                    ));
                }
            }
            Some(symbols::RT_SCOPE_END) => {
                if let Some(p) = args.first().and_then(Operand::place)
                    && p.is_local()
                    && unused.contains(&p.local)
                {
                    unmask_blocks.insert(ok_target);
                    block.terminator = Some(crate::ir::Terminator::new(
                        TerminatorKind::Goto(ok_target),
                        span,
                    ));
                }
            }
            _ => {}
        }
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
