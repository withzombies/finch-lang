//! Which parameters a function keeps.

use std::collections::{BTreeMap, BTreeSet};

use super::ends::Ends;
use super::entries::{add_entries, lends_unnamed};
use super::{BorrowStats, changes_borrowed, changes_local};
use crate::ir::{
    FuncId, LocalId, MirCallee, MirConst, MirFunction, MirModule, Operand, Place, Rvalue,
    Statement, StatementKind, TerminatorKind,
};
use crate::passes::arc_elaborate::CallConventions;
use crate::passes::last_use;

type Param = (FuncId, usize);

/// Lend every parameter of a known function that the function does not keep.
/// The bodies are complete, but no reference is counted in them yet.
pub(in crate::passes) fn parameters(
    module: &mut MirModule,
    functions: &mut Vec<MirFunction>,
    stats: &mut BorrowStats,
) {
    // Code that calls through a pointer hands its arguments over.
    let mut fixed: BTreeSet<FuncId> = module.entry_fn.into_iter().collect();
    fixed.extend(module.classes.iter().filter_map(|class| class.drop_fn));
    fixed.extend(module.key_callbacks.values().flat_map(|&(a, b)| [a, b]));
    let methods = module
        .witness_tables
        .iter()
        .flat_map(|table| &table.methods);
    let mut unnamed: BTreeSet<FuncId> = methods.copied().collect();
    let mut called = BTreeSet::new();
    for func in functions.iter() {
        for block in &func.blocks {
            for stmt in &block.statements {
                if let StatementKind::Assign {
                    value: Rvalue::AllocClosure { func, .. },
                    ..
                } = &stmt.kind
                {
                    unnamed.insert(*func);
                }
                stmt.kind.for_each_operand(|op| fixed.extend(pointer(op)));
            }
            if let Some(term) = &block.terminator {
                term.kind.for_each_operand(|op| fixed.extend(pointer(op)));
                if let TerminatorKind::Call {
                    callee: MirCallee::Direct(id),
                    ..
                } = &term.kind
                {
                    called.insert(*id);
                }
            }
        }
    }

    let mut flow = Flow::default();
    let mut candidates = Vec::new();
    for func in functions.iter_mut() {
        for (index, &param) in func.params.iter().enumerate() {
            if !func.owns_claim(module, param) || func.borrowed_params.contains(&param) {
                continue;
            }
            // A function that is only called through a table or a closure
            // follows that convention, and needs no second entry then.
            let wanted = called.contains(&func.id)
                || unnamed.contains(&func.id) && lends_unnamed(module, index);
            if fixed.contains(&func.id) || func.actor_guard.is_some() || !wanted {
                flow.kept.insert((func.id, index));
            } else {
                candidates.push((func.id, index));
            }
        }
        flow.visit(module, func);
    }
    flow.propagate();
    for (id, index) in candidates {
        if !flow.kept.contains(&(id, index)) {
            let func = &mut functions[id.index()];
            let param = func.params[index];
            func.locals[param.index()].is_borrowed = true;
            stats.parameters += 1;
        }
    }
    // This function runs instead of a body whose task has to stop. It gets the
    // same arguments, so it has to release exactly those that the body owns.
    for index in 0..functions.len() {
        let func = &functions[index];
        let Some(stop) = func.stop else { continue };
        let lent: Vec<_> = func.params.iter().map(|&p| func.is_borrowed(p)).collect();
        let stop = &mut functions[stop.index()];
        for (&param, lent) in stop.params.iter().zip(lent) {
            stop.locals[param.index()].is_borrowed = lent;
        }
    }
    add_entries(module, functions, stats);
}

fn pointer(op: &Operand) -> Option<FuncId> {
    match op {
        Operand::Const(MirConst::FnPtr(id)) => Some(*id),
        _ => None,
    }
}

/// Which parameters are kept, and which are kept if another one is.
#[derive(Default)]
struct Flow {
    kept: BTreeSet<Param>,
    /// From a parameter to those that are kept with it.
    sources: BTreeMap<Param, BTreeSet<Param>>,
}

impl Flow {
    fn propagate(&mut self) {
        let mut pending: Vec<_> = self.kept.iter().copied().collect();
        while let Some(target) = pending.pop() {
            for &source in self.sources.get(&target).into_iter().flatten() {
                if self.kept.insert(source) {
                    pending.push(source);
                }
            }
        }
    }

    fn visit(&mut self, module: &MirModule, func: &mut MirFunction) {
        let params: Vec<_> = (0..func.params.len())
            .filter(|&index| {
                let param = func.params[index];
                func.owns_claim(module, param)
                    && !func.borrowed_params.contains(&param)
                    && !self.kept.contains(&(func.id, index))
            })
            .collect();
        if params.is_empty() {
            return;
        }
        // The usual convention shows where each claim would go. A claim that
        // a call could take but only copies is no reason to hand it over.
        let (uses, ends) = last_use::with_temporary_last_use_moves(
            module,
            func,
            &CallConventions::default(),
            |owned, live_out| {
                (
                    Uses::of(module, owned),
                    Ends::with_live_out(owned, live_out),
                )
            },
        );
        for &index in &params {
            let at = (func.id, index);
            if ends.before_work(func.params[index]) {
                self.kept.insert(at);
                continue;
            }
            let observed = module
                .visible_releases
                .contains(&func.locals[func.params[index].index()].ty);
            let mut names = BTreeSet::from([func.params[index]]);
            let mut pending = vec![func.params[index]];
            while let Some(name) = pending.pop() {
                let Some(use_) = uses.0.get(&name) else {
                    continue;
                };
                if use_.kept || (use_.writes > 1 || use_.writes == 1 && names.len() == 1) {
                    self.kept.insert(at);
                }
                // An owned parameter ends where its claim goes: in the function
                // that gets it, or with the variable or temporary value that
                // takes it. If a program can see that, it must not happen
                // later.
                let leaves = use_.lent || !use_.passed.is_empty() || !use_.copies.is_empty();
                if observed && leaves {
                    self.kept.insert(at);
                }
                for &callee in &use_.passed {
                    self.sources.entry(callee).or_default().insert(at);
                }
                pending.extend(use_.copies.iter().filter(|&&copy| names.insert(copy)));
            }
        }
        // A function releases what it still owns from the last parameter to
        // the first. The caller releases a borrowed one after that. Keep the
        // order where a program can see it.
        let visible = params.iter().filter(|&&index| {
            let ty = &func.locals[func.params[index].index()].ty;
            module.visible_releases.contains(ty)
        });
        let visible: Vec<_> = visible.collect();
        for (at, &&first) in visible.iter().enumerate() {
            for &&later in &visible[at + 1..] {
                self.sources
                    .entry((func.id, first))
                    .or_default()
                    .insert((func.id, later));
            }
        }
    }
}

/// Where the claim of one local can go.
#[derive(Default)]
struct Use {
    kept: bool,
    writes: usize,
    /// The last use lends it to a function that has no name.
    lent: bool,
    copies: Vec<LocalId>,
    passed: Vec<Param>,
}

struct Uses(BTreeMap<LocalId, Use>);

impl Uses {
    fn of(module: &MirModule, func: &MirFunction) -> Self {
        let mut uses = Self(BTreeMap::new());
        for action in &func.exit_actions {
            uses.keep(action.resource_local);
        }
        for block in &func.blocks {
            for stmt in &block.statements {
                uses.statement(stmt);
            }
            if let Some(term) = &block.terminator {
                uses.terminator(module, func, &term.kind);
            }
        }
        uses
    }

    fn at(&mut self, local: LocalId) -> &mut Use {
        self.0.entry(local).or_default()
    }

    fn keep(&mut self, locals: impl IntoIterator<Item = LocalId>) {
        for local in locals {
            self.at(local).kept = true;
        }
    }

    /// A write to part of a local changes the value that it holds. A write
    /// to a field of an object that it refers to does not.
    fn write(&mut self, dest: &Place) {
        if dest.is_local() {
            self.at(dest.local).writes += 1;
        } else if changes_local(dest) {
            self.at(dest.local).kept = true;
        }
    }

    fn statement(&mut self, stmt: &Statement) {
        match &stmt.kind {
            StatementKind::Assign { dest, value } => {
                self.write(dest);
                match (value, dest.whole()) {
                    (Rvalue::Use(Operand::Move(from)), Some(to))
                        if from.is_local() && to != LocalId::RETURN_PLACE =>
                    {
                        self.at(from.local).copies.push(to);
                    }
                    (Rvalue::IsUnique(place), _) => self.keep([place.local]),
                    _ => value.for_each_operand(|op| self.keep(taken(op))),
                }
            }
            StatementKind::WeakStore { value, .. } => self.keep(taken(value)),
            StatementKind::RcDec { place, .. } | StatementKind::RcInc(place) => {
                self.keep([place.local]);
            }
            StatementKind::StorageLive(local) => self.keep([*local]),
            _ => {}
        }
    }

    fn terminator(&mut self, module: &MirModule, func: &MirFunction, term: &TerminatorKind) {
        let TerminatorKind::Call {
            callee,
            args,
            dest,
            handoff,
            ..
        } = term
        else {
            term.for_each_operand(|op| self.keep(taken(op)));
            return;
        };
        if let Some(dest) = dest {
            self.write(dest);
        }
        for site in handoff.iter().flat_map(|meta| &meta.args) {
            self.keep(site.aliases.iter().copied());
        }
        let conventions = CallConventions::default();
        for (index, arg) in args.iter().enumerate() {
            if changes_borrowed(callee, index) {
                self.keep(arg.place().map(|place| place.local));
            }
            let Some(local) = taken(arg) else { continue };
            match callee {
                MirCallee::Direct(id) if handoff.is_none() && arg.moved().is_some() => {
                    self.at(local).passed.push((*id, index));
                }
                // Lent for the call. A release that can be seen must come
                // right after it, so the function has to own the value.
                _ if module.lends_receiver(callee, index) && handoff.is_none() => {
                    self.at(local).lent |= arg.moved().is_some();
                }
                _ if conventions.consumes(callee, index) || handoff.is_some() => {
                    self.at(local).kept = true;
                }
                _ => {}
            }
        }
        // Another task takes these, whatever the operand looks like.
        for site in callee
            .handoff_args(module, func, args, handoff.as_deref())
            .iter()
        {
            let place = args.get(site.arg_index).and_then(Operand::place);
            self.keep(place.and_then(Place::whole));
        }
    }
}

/// The local whose claim, or part of it, an operand takes.
fn taken(op: &Operand) -> Option<LocalId> {
    match op {
        Operand::Move(place) => Some(place.local),
        Operand::Copy(_) | Operand::Const(_) => None,
    }
}
