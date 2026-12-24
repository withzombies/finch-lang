//! Storage for scalars captured by same-task closures.
//!
//! A closure literal can first be bound to a local and escape later. Check the
//! actual uses in verified, monomorphized MIR, including aliases in callees.
//! A frame owns both its mutable cells and every environment referring to
//! them. No pointer into that frame may be published, returned or retained.

use std::collections::{HashMap, HashSet};

use finch_abi::OBJ_HEADER_SIZE;
use finch_mir::{
    ClassDef, ClassKind, FuncId, LocalId, LocalKind, MirCallee, MirFunction, MirModule, MirType,
    Operand, Place, Rvalue, StatementKind, TerminatorKind,
};

use crate::layout::{PTR_SIZE, code_word};

/// Budget stack space conservatively, including rejected candidates. This
/// also caps the number of control-flow traversals per function.
const MAX_CAPTURE_BYTES_PER_FRAME: usize = 4 * 1024;

type Slot = (FuncId, LocalId);

pub(super) struct FrameCaptures(HashSet<Slot>);

impl FrameCaptures {
    pub(super) fn infer(module: &MirModule) -> Self {
        if !module.classes.iter().any(environment)
            || module
                .classes
                .iter()
                .enumerate()
                .any(|(index, c)| c.id.index() != index)
        {
            return Self(HashSet::new());
        }
        let mut flow = Flow::default();
        for (index, f) in module.functions.iter().enumerate() {
            if f.id.index() != index {
                return Self(HashSet::new());
            }
            if f.locals.iter().any(|l| tracked(module, &l.ty)) {
                flow.visit(module, f);
            }
        }
        // Propagate escapes back to their sources. A recursive forwarding
        // helper is safe exactly when none of its reachable uses can escape.
        let mut pending: Vec<_> = flow.escapes.iter().copied().collect();
        while let Some(slot) = pending.pop() {
            for &source in flow.sources.get(&slot).into_iter().flatten() {
                if flow.escapes.insert(source) {
                    pending.push(source);
                }
            }
        }
        flow.sites.retain(|slot| !flow.escapes.contains(slot));
        Self(flow.sites)
    }

    pub(super) fn contains(&self, function: FuncId, dest: &Place) -> bool {
        dest.is_local() && self.0.contains(&(function, dest.local))
    }
}

fn environment(class: &ClassDef) -> bool {
    class.kind == ClassKind::ClosureEnv
        && !class.is_send
        && !class.can_cycle
        && !class.reaches_cycle
        && !class.has_drop
        && class.drop_fn.is_none()
}

fn is_cell(class: &ClassDef) -> bool {
    environment(class)
        && matches!(&class.fields[..], [field] if field.is_mutable && !field.is_weak && field.ty.is_plain_scalar())
}

fn tracked(module: &MirModule, ty: &MirType) -> bool {
    match ty {
        MirType::Closure { .. } => true,
        MirType::Class(id) => module.class_def(*id).is_some_and(environment),
        _ => false,
    }
}

/// Fields containing a plain number or boolean are values. Other reads of
/// the cell, the closure or its environment may pass the reference onward.
fn reference(module: &MirModule, f: &MirFunction, place: &Place) -> Option<Slot> {
    let ty = &f.local_decl(place.local)?.ty;
    if !tracked(module, ty)
        || (!place.is_local()
            && module
                .place_ty(f, place)
                .is_some_and(|t| t.is_plain_scalar()))
    {
        return None;
    }
    Some((f.id, place.local))
}

fn closure(f: &MirFunction, local: LocalId) -> Option<&MirType> {
    let decl = f.local_decl(local)?;
    (!decl.is_weak && matches!(decl.ty, MirType::Closure { .. })).then_some(&decl.ty)
}

#[derive(Default)]
struct Flow {
    sites: HashSet<Slot>,
    sources: HashMap<Slot, Vec<Slot>>,
    escapes: HashSet<Slot>,
}

impl Flow {
    fn visit(&mut self, module: &MirModule, f: &MirFunction) {
        let sites = Sites::find(module, f);
        let source = |p: &Place| reference(module, f, p);
        for block in &f.blocks {
            for stmt in &block.statements {
                match &stmt.kind {
                    StatementKind::Assign { dest, value } => {
                        if !dest.is_local() {
                            self.escapes.extend(source(dest));
                        }
                        match value {
                            Rvalue::Use(op) => {
                                self.alias(
                                    module,
                                    f,
                                    op,
                                    dest.is_local().then_some((f, dest.local)),
                                );
                            }
                            Rvalue::AllocClosure { func, captures }
                                if dest.is_local()
                                    && sites.closures.contains(&dest.local)
                                    && let Some((env, cells)) =
                                        sites.captures(module, f, dest.local, *func, captures) =>
                            {
                                let closure = (f.id, dest.local);
                                self.sites.insert(closure);
                                self.forward(closure, env);
                                for cell in cells {
                                    self.sites.insert(cell);
                                    // An escaping sibling forces the entire group
                                    // back to ordinary, independently owned ARC.
                                    self.forward(cell, closure);
                                    self.forward(closure, cell);
                                }
                            }
                            _ => value.for_each_place(|p| self.escapes.extend(source(p))),
                        }
                    }
                    StatementKind::WeakStore { dest, value } => {
                        self.escapes.extend(source(dest));
                        self.escapes.extend(value.place().and_then(source));
                    }
                    StatementKind::WeakClear(p)
                    | StatementKind::MakeShared(p)
                    | StatementKind::MakeSharedLeaves(p) => self.escapes.extend(source(p)),
                    StatementKind::RcInc(_)
                    | StatementKind::RcDec { .. }
                    | StatementKind::FlushSuspects
                    | StatementKind::StorageLive(_)
                    | StatementKind::StorageDead(_)
                    | StatementKind::ArmExitAction(_)
                    | StatementKind::ConsumeExitAction(_)
                    | StatementKind::SetCancelMask(_)
                    | StatementKind::SetKeyCallback(_)
                    | StatementKind::PollCheck => {}
                }
            }
            if let Some(term) = &block.terminator {
                self.terminator(module, f, &term.kind);
            }
        }
    }

    fn terminator(&mut self, module: &MirModule, f: &MirFunction, term: &TerminatorKind) {
        let source = |p: &Place| reference(module, f, p);
        let TerminatorKind::Call {
            callee,
            args,
            dest,
            handoff,
            commits_grant,
            ..
        } = term
        else {
            term.for_each_operand(|op| self.escapes.extend(op.place().and_then(source)));
            return;
        };
        if let Some(dest) = dest
            && !dest.is_local()
        {
            self.escapes.extend(source(dest));
        }
        // Calls in tail position must keep the creator's frame live too.
        // Direct helpers can forward local closures to other known helpers.
        let target = match callee {
            MirCallee::Direct(id) if handoff.is_none() && !commits_grant => module
                .function(*id)
                .filter(|t| t.actor_guard.is_none() && t.params.len() == args.len()),
            // Invocation uses the environment only for this synchronous call.
            // We checked its entry point when examining the allocation.
            MirCallee::Closure(p) if p.is_local() && closure(f, p.local).is_some() => None,
            MirCallee::Closure(p) | MirCallee::FnPtr(p) => {
                self.escapes.extend(source(p));
                None
            }
            _ => None,
        };
        for (i, arg) in args.iter().enumerate() {
            self.alias(module, f, arg, target.map(|t| (t, t.params[i])));
        }
    }

    /// Follow copies of whole closures. Extracting the cell or environment
    /// itself, including for a second level of capture, ends the proof.
    fn alias(
        &mut self,
        module: &MirModule,
        f: &MirFunction,
        op: &Operand,
        to: Option<(&MirFunction, LocalId)>,
    ) {
        let Some(p) = op.place() else { return };
        let Some(from) = reference(module, f, p) else {
            return;
        };
        if p.is_local()
            && let Some((target, local)) = to
            && local != LocalId::RETURN_PLACE
            && let Some(ty) = closure(f, p.local)
            && closure(target, local) == Some(ty)
        {
            self.forward(from, (target.id, local));
        } else {
            self.escapes.insert(from);
        }
    }

    fn forward(&mut self, source: Slot, dest: Slot) {
        self.sources.entry(dest).or_default().push(source);
    }
}

#[derive(Default)]
struct Sites {
    cells: HashSet<LocalId>,
    closures: HashSet<LocalId>,
}

impl Sites {
    /// A stack slot cannot stand for two simultaneously live instances.
    /// Require one definition and rule out any re-entry to its block.
    fn find(module: &MirModule, f: &MirFunction) -> Self {
        let mut sites = Self::default();
        if !f
            .locals
            .iter()
            .any(|l| matches!(l.ty, MirType::Closure { .. }))
        {
            return sites;
        }
        let mut definitions = vec![0u8; f.locals.len()];
        for param in &f.params {
            definitions[param.index()] = 1;
        }
        let mut record = |dest: &Place| {
            if dest.is_local()
                && let Some(count) = definitions.get_mut(dest.local.index())
            {
                *count = count.saturating_add(1);
            }
        };
        let mut budget = MAX_CAPTURE_BYTES_PER_FRAME;
        for block in &f.blocks {
            let mut once = None;
            for stmt in &block.statements {
                let StatementKind::Assign { dest, value } = &stmt.kind else {
                    continue;
                };
                record(dest);
                let Some(local) = f.local_decl(dest.local) else {
                    return Self::default();
                };
                if !dest.is_local()
                    || !matches!(local.kind, LocalKind::Temp | LocalKind::User)
                    || local.is_weak
                {
                    continue;
                }
                let (kind, words) = match value {
                    Rvalue::AllocClass { class_id, fields }
                        if let Some(class) = module.class_def(*class_id)
                            && is_cell(class)
                            && matches!(&fields[..], [op] if module.operand_ty(f, op).as_ref() == Some(&class.fields[0].ty))
                            && local.ty == MirType::Class(*class_id) =>
                    {
                        (&mut sites.cells, 1 + code_word(module) / PTR_SIZE)
                    }
                    Rvalue::AllocClosure { captures, .. }
                        if !captures.is_empty() && matches!(local.ty, MirType::Closure { .. }) =>
                    {
                        (
                            &mut sites.closures,
                            captures.len() + code_word(module) / PTR_SIZE,
                        )
                    }
                    _ => continue,
                };
                let Some(remaining) = budget.checked_sub(OBJ_HEADER_SIZE + PTR_SIZE * words) else {
                    return Self::default();
                };
                budget = remaining;
                if *once.get_or_insert_with(|| !reentered(f, block.id)) {
                    kind.insert(dest.local);
                }
            }
            if let Some(TerminatorKind::Call {
                dest: Some(dest), ..
            }) = block.terminator.as_ref().map(|t| &t.kind)
            {
                record(dest);
            }
        }
        let unique = |id: &LocalId| definitions[id.index()] == 1;
        sites.cells.retain(unique);
        sites.closures.retain(unique);
        sites
    }

    /// Only plain scalars and cells owned by this activation may inhabit a
    /// frame environment. In particular, a borrowed cell from an enclosing
    /// closure cannot be captured again.
    fn captures(
        &self,
        module: &MirModule,
        f: &MirFunction,
        dest: LocalId,
        func: FuncId,
        captures: &[Operand],
    ) -> Option<(Slot, Vec<Slot>)> {
        let target = module.function(func)?;
        let (&env, args) = target.params.split_first()?;
        let input = target.local_decl(env)?;
        let MirType::Class(id) = input.ty else {
            return None;
        };
        let MirType::Closure {
            abi, params, ret, ..
        } = closure(f, dest)?
        else {
            return None;
        };
        let class = module.class_def(id)?;
        if !environment(class)
            || !abi.matches_entry(target)
            || input.is_weak
            || target.actor_guard.is_some()
            || target.return_ty != **ret
            || args.len() != params.len()
            || !args
                .iter()
                .zip(params)
                .all(|(&id, ty)| target.local_decl(id).is_some_and(|l| l.ty == *ty))
            || class.fields.len() != captures.len()
        {
            return None;
        }
        let mut cells = Vec::new();
        for (op, field) in captures.iter().zip(&class.fields) {
            if field.is_weak || field.is_mutable || module.operand_ty(f, op)? != field.ty {
                return None;
            }
            if !field.ty.is_plain_scalar() {
                let p = op.place()?;
                if !p.is_local() || !self.cells.contains(&p.local) {
                    return None;
                }
                cells.push((f.id, p.local));
            }
        }
        // An environment of immutable scalars has no cell, but can use
        // the same frame when none of its aliases escape.
        Some(((func, env), cells))
    }
}

fn reentered(f: &MirFunction, start: finch_mir::BlockId) -> bool {
    let mut seen = HashSet::new();
    let mut pending = vec![start];
    while let Some(block) = pending.pop() {
        let Some(term) = f.block(block).and_then(|b| b.terminator.as_ref()) else {
            return true;
        };
        for target in term.kind.successors() {
            if target == start {
                return true;
            }
            if seen.insert(target) {
                pending.push(target);
            }
        }
    }
    false
}

#[cfg(test)]
mod tests;
