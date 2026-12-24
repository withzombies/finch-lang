//! Which variables read through another local.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use finch_abi::symbols;

use super::{changes_borrowed, changes_local};
use crate::ir::{
    AggregateKind, BasicBlock, BlockId, LocalId, LocalKind, MirCallee, MirConst, MirFunction,
    MirModule, MirType, Operand, Place, Rvalue, StatementKind, Terminator, TerminatorKind,
};

/// Let variables of `func` read without a claim where a holder is certain.
/// The parameters are decided and last uses are already moves. Returns how
/// many locals borrow.
pub(in crate::passes) fn locals(module: &MirModule, func: &mut MirFunction) -> usize {
    let mut borrows = candidates(module, func);
    // Removing one local can remove its copies, so repeat until all agree.
    while !borrows.is_empty() {
        let mut check = Holders {
            module,
            func,
            borrows: &borrows,
            failed: BTreeSet::new(),
        };
        check.run();
        let failed = check.failed;
        if failed.is_empty() {
            break;
        }
        borrows.retain(|local| !failed.contains(local));
    }
    borrows.extend(literals(module, func));
    for &local in &borrows {
        func.locals[local.index()].is_borrowed = true;
    }
    // Nothing can move out of a slot without a claim.
    let borrowed: Vec<_> = func.locals.iter().map(|decl| decl.is_borrowed).collect();
    let keep = |op: &mut Operand| {
        if let Some(local) = op.moved()
            && borrowed[local.index()]
        {
            *op = Operand::copy_local(local);
        }
    };
    for block in &mut func.blocks {
        // An early release of a temporary value has nothing to release.
        block.statements.retain(|stmt| {
            !matches!(&stmt.kind, StatementKind::RcDec { place, .. }
                if place.whole().is_some_and(|local| borrowed[local.index()]))
        });
        for stmt in &mut block.statements {
            stmt.kind.for_each_operand_mut(keep);
        }
        if let Some(term) = &mut block.terminator {
            term.kind.for_each_operand_mut(keep);
        }
    }
    borrows.len()
}

/// Locals whose every value was read from another local, and that nothing
/// changes, publishes or retains by name.
fn candidates(module: &MirModule, func: &MirFunction) -> BTreeSet<LocalId> {
    let mut found: BTreeSet<_> = (0..func.locals.len() as u32)
        .map(LocalId::new)
        .filter(|&local| {
            matches!(
                func.locals[local.index()].kind,
                LocalKind::User | LocalKind::Temp
            ) && func.owns_claim(module, local)
        })
        .collect();
    for decl in &func.locals {
        if let Some(tracked) = decl.kind.tracked_slot() {
            found.remove(&tracked);
        }
    }
    for local in func.exit_actions.iter().filter_map(|a| a.resource_local) {
        found.remove(&local);
    }
    let mut read = BTreeSet::new();
    let mut moves = Vec::new();
    for block in &func.blocks {
        for stmt in &block.statements {
            match &stmt.kind {
                StatementKind::Assign { dest, value } => {
                    if let Rvalue::IsUnique(place) = value {
                        found.remove(&place.local);
                    }
                    let Some(local) = dest.whole() else {
                        if changes_local(dest) {
                            found.remove(&dest.local);
                        }
                        continue;
                    };
                    if !found.contains(&local) {
                        continue;
                    }
                    match value {
                        Rvalue::Use(Operand::Copy(from)) if holds(module, func, local, from) => {
                            read.insert(local);
                        }
                        Rvalue::Use(Operand::Move(from)) if from.is_local() => {
                            read.insert(local);
                            moves.push((from.local, local));
                        }
                        value if has_no_claim(module, func, value) => {}
                        _ => {
                            found.remove(&local);
                        }
                    }
                }
                // Storing a weak reference ends a claim that it was given.
                StatementKind::WeakStore { value, .. } => {
                    if let Some(place) = value.place() {
                        found.remove(&place.local);
                    }
                }
                StatementKind::RcInc(place)
                | StatementKind::MakeShared(place)
                | StatementKind::MakeSharedLeaves(place)
                    if place.is_local() =>
                {
                    found.remove(&place.local);
                }
                _ => {}
            }
        }
        if let Some(Terminator {
            kind:
                TerminatorKind::Call {
                    callee,
                    args,
                    dest,
                    handoff,
                    ..
                },
            ..
        }) = &block.terminator
        {
            if let Some(dest) = dest
                && changes_local(dest)
            {
                found.remove(&dest.local);
            }
            let publishes = handoff.is_some() || callee.is_cross_task_publication();
            for (index, arg) in args.iter().enumerate() {
                if (publishes || changes_borrowed(callee, index))
                    && let Some(place) = arg.place()
                {
                    found.remove(&place.local);
                }
            }
            for site in handoff.iter().flat_map(|meta| &meta.args) {
                for alias in &site.aliases {
                    found.remove(alias);
                }
            }
        }
    }
    // A slot that only gets values without a reference saves nothing.
    found.retain(|local| read.contains(local));
    // A value that moves in from an owner brings its claim along.
    loop {
        let before = found.len();
        for (from, to) in &moves {
            if !found.contains(from) && !func.is_borrowed(*from) {
                found.remove(to);
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

/// Locals that only pass a text literal to runtime routines that read it. The
/// program holds the literal, so these need no string of their own.
///
/// Any other use could retain it. That would be correct, but tasks that share
/// nothing would then meet at the count of one literal.
pub(in crate::passes) fn literals(module: &MirModule, func: &MirFunction) -> Vec<LocalId> {
    let mut uses: BTreeMap<LocalId, [usize; 2]> = BTreeMap::new();
    let mut allowed = |local: LocalId| uses.entry(local).or_default()[0] += 1;
    for block in &func.blocks {
        for stmt in &block.statements {
            match &stmt.kind {
                StatementKind::Assign {
                    dest,
                    value: Rvalue::Use(Operand::Const(MirConst::String(_))),
                } => dest.whole().into_iter().for_each(&mut allowed),
                StatementKind::RcDec { place, .. } => {
                    place.whole().into_iter().for_each(&mut allowed);
                }
                _ => {}
            }
        }
        if let Some(Terminator {
            kind:
                TerminatorKind::Call {
                    callee: MirCallee::Runtime(name),
                    args,
                    ..
                },
            ..
        }) = &block.terminator
        {
            for (index, arg) in args.iter().enumerate() {
                if symbols::only_reads_text(name, index)
                    && let Some(local) = arg.place().and_then(Place::whole)
                {
                    allowed(local);
                }
            }
        }
    }
    for block in &func.blocks {
        let mut used = |place: &Place| {
            if let Some([_, all]) = uses.get_mut(&place.local) {
                *all += 1;
            }
        };
        for stmt in &block.statements {
            stmt.kind.for_each_place(&mut used);
        }
        if let Some(term) = &block.terminator {
            term.kind.for_each_place(&mut used);
        }
    }
    let tracked = |local| {
        let slots = func.locals.iter().filter_map(|d| d.kind.tracked_slot());
        let resources = func.exit_actions.iter().filter_map(|a| a.resource_local);
        slots.chain(resources).any(|other| other == local)
    };
    uses.retain(|&local, [allowed, all]| {
        let decl = &func.locals[local.index()];
        allowed == all
            && decl.ty == MirType::String
            && matches!(decl.kind, LocalKind::User | LocalKind::Temp)
            && func.owns_claim(module, local)
            && !tracked(local)
    });
    uses.into_keys().collect()
}

/// Can `local` borrow what it reads from `from`? A function releases its
/// locals from the last to the first. The holder has to come after the
/// borrower in that order, as it does today.
fn holds(module: &MirModule, func: &MirFunction, local: LocalId, from: &Place) -> bool {
    module.place_is_lendable(func, from) && from.local < local
}

/// A constant or enum case without a reference needs no holder.
fn has_no_claim(module: &MirModule, func: &MirFunction, value: &Rvalue) -> bool {
    let free = |op: &Operand| match op {
        Operand::Const(MirConst::String(text)) => text.is_empty(),
        Operand::Const(_) => true,
        _ => module
            .operand_ty(func, op)
            .is_some_and(|ty| !ty.needs_arc(module)),
    };
    match value {
        Rvalue::Use(op) => free(op),
        Rvalue::Aggregate { kind, operands } => {
            !matches!(kind, AggregateKind::Array(_)) && operands.iter().all(free)
        }
        _ => false,
    }
}

/// What a borrower reads at one point of the function.
#[derive(Clone, PartialEq, Eq)]
enum Reading {
    /// These locals keep it alive.
    Held(BTreeSet<LocalId>),
    /// A holder gave its value up.
    Lost,
}

/// Follow the holder of each borrower along all paths.
struct Holders<'a> {
    module: &'a MirModule,
    func: &'a MirFunction,
    borrows: &'a BTreeSet<LocalId>,
    failed: BTreeSet<LocalId>,
}

type State = BTreeMap<LocalId, Reading>;

impl Holders<'_> {
    fn run(&mut self) {
        let func = self.func;
        let mut entries: Vec<Option<State>> = vec![None; func.blocks.len()];
        entries[BlockId::ENTRY.index()] = Some(State::new());
        let mut queued = vec![false; func.blocks.len()];
        queued[BlockId::ENTRY.index()] = true;
        let mut pending = VecDeque::from([BlockId::ENTRY]);
        while let Some(bb) = pending.pop_front() {
            queued[bb.index()] = false;
            let Some(mut state) = entries[bb.index()].clone() else {
                continue;
            };
            let block = &func.blocks[bb.index()];
            self.block(block, &mut state);
            let successors = block.terminator.iter().flat_map(|t| t.kind.successors());
            for next in successors {
                let changed = match &mut entries[next.index()] {
                    slot @ None => {
                        *slot = Some(state.clone());
                        true
                    }
                    Some(entry) => join(entry, &state),
                };
                if changed && !queued[next.index()] {
                    queued[next.index()] = true;
                    pending.push_back(next);
                }
            }
        }
    }

    fn block(&mut self, block: &BasicBlock, state: &mut State) {
        for stmt in &block.statements {
            self.statement(&stmt.kind, state);
        }
        if let Some(term) = &block.terminator {
            self.terminator(&term.kind, state);
        }
    }

    fn statement(&mut self, stmt: &StatementKind, state: &mut State) {
        match stmt {
            StatementKind::Assign { dest, value } => {
                value.for_each_place(|place| self.read(place, state));
                let reading = dest
                    .whole()
                    .filter(|local| self.borrows.contains(local))
                    .map(|local| (local, self.reading(local, value, state)));
                value.for_each_operand(|op| self.taken(op, state));
                let Some((local, reading)) = reading else {
                    if !dest.is_local() {
                        self.read(dest, state);
                    }
                    if changes_local(dest) {
                        lose(dest.local, state);
                    }
                    return;
                };
                self.end(local, state);
                state.insert(local, reading);
            }
            StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
                self.end(*local, state);
                lose(*local, state);
            }
            StatementKind::RcDec { place, .. } => {
                self.read(place, state);
                match place.whole() {
                    Some(local) if self.borrows.contains(&local) => self.end(local, state),
                    _ if changes_local(place) => lose(place.local, state),
                    _ => {}
                }
            }
            _ => {
                stmt.for_each_place(|place| self.read(place, state));
                stmt.for_each_operand(|op| self.taken(op, state));
            }
        }
    }

    fn terminator(&mut self, term: &TerminatorKind, state: &mut State) {
        term.for_each_place(|place| self.read(place, state));
        match term {
            TerminatorKind::Call {
                callee,
                args,
                dest,
                handoff,
                ..
            } => {
                // The callee owns these from the start. It could release one
                // while it still reads another argument through it.
                for arg in args {
                    if let Some(holder) = arg.moved() {
                        let code = match callee {
                            MirCallee::Closure(place) => Some(place),
                            _ => None,
                        };
                        for other in args.iter().filter_map(Operand::place).chain(code) {
                            if holders(other.local, state).is_some_and(|all| all.contains(&holder))
                            {
                                self.failed.insert(other.local);
                            }
                        }
                    }
                }
                for (index, arg) in args.iter().enumerate() {
                    self.taken(arg, state);
                    if changes_borrowed(callee, index)
                        && let Some(place) = arg.place()
                    {
                        lose(place.local, state);
                    }
                }
                for site in handoff.iter().flat_map(|meta| &meta.args) {
                    for &alias in &site.aliases {
                        lose(alias, state);
                    }
                }
                if let Some(dest) = dest
                    && changes_local(dest)
                {
                    lose(dest.local, state);
                }
            }
            TerminatorKind::Return
            | TerminatorKind::PropagateError { .. }
            | TerminatorKind::PropagateCancel => {
                term.for_each_operand(|op| self.taken(op, state));
                for local in state.keys().copied().collect::<Vec<_>>() {
                    self.end(local, state);
                }
            }
            _ => {}
        }
    }

    /// A read needs a holder.
    fn read(&mut self, place: &Place, state: &State) {
        if self.borrows.contains(&place.local) && holders(place.local, state).is_none() {
            self.failed.insert(place.local);
        }
    }

    /// Who keeps the value of a new borrower alive. A copy of a borrower has
    /// the same holders. It does not matter what happens to its source.
    fn reading(&mut self, local: LocalId, value: &Rvalue, state: &State) -> Reading {
        let Rvalue::Use(Operand::Copy(from) | Operand::Move(from)) = value else {
            return Reading::Held(BTreeSet::new());
        };
        if self.borrows.contains(&from.local) {
            state.get(&from.local).cloned().unwrap_or(Reading::Lost)
        } else if self
            .module
            .place_ty_ref(self.func, from)
            .is_some_and(|ty| !ty.needs_arc(self.module))
        {
            Reading::Held(BTreeSet::new())
        } else {
            if matches!(value, Rvalue::Use(Operand::Move(_))) && !self.func.is_borrowed(from.local)
            {
                // The source turned out to own its value, and gives it away.
                self.failed.insert(local);
            }
            Reading::Held(BTreeSet::from([from.local]))
        }
    }

    /// An operand empties its local.
    fn taken(&mut self, op: &Operand, state: &mut State) {
        if let Some(local) = op.moved() {
            state.remove(&local);
            lose(local, state);
        }
    }

    /// With a claim, a variable would release its value here. If a program
    /// can notice when that happens, a holder has to last until then.
    fn end(&mut self, local: LocalId, state: &mut State) {
        if state.remove(&local) == Some(Reading::Lost)
            && self.func.locals[local.index()]
                .ty
                .release_is_observable(self.module)
        {
            self.failed.insert(local);
        }
    }
}

fn holders(local: LocalId, state: &State) -> Option<&BTreeSet<LocalId>> {
    match state.get(&local) {
        Some(Reading::Held(holders)) => Some(holders),
        Some(Reading::Lost) | None => None,
    }
}

/// A local no longer has the value that others read through it.
fn lose(holder: LocalId, state: &mut State) {
    for reading in state.values_mut() {
        if matches!(reading, Reading::Held(holders) if holders.contains(&holder)) {
            *reading = Reading::Lost;
        }
    }
}

/// A path without the local cannot read it afterwards.
fn join(entry: &mut State, incoming: &State) -> bool {
    let mut changed = false;
    for (&local, reading) in incoming {
        match (entry.get_mut(&local), reading) {
            (None, reading) => {
                entry.insert(local, reading.clone());
                changed = true;
            }
            (Some(Reading::Lost), _) => {}
            (Some(entry @ Reading::Held(_)), Reading::Lost) => {
                *entry = Reading::Lost;
                changed = true;
            }
            (Some(Reading::Held(entry)), Reading::Held(more)) => {
                let before = entry.len();
                entry.extend(more);
                changed |= entry.len() != before;
            }
        }
    }
    changed
}
