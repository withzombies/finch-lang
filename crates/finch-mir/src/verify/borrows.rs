//! A borrowed local reads a value without a claim of its own.
//!
//! Follow the holders of each one along all paths of the elaborated function.
//! A holder is a local whose value cannot change while the borrower reads it,
//! or a borrowed parameter, which the caller holds. Every release and move is
//! an instruction here, so this does not depend on how
//! [`crate::passes::borrow`] came to its decisions.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::structure::known_callee;
use super::{Reporter, VerifyErrorKind};
use crate::ir::{
    AggregateKind, BasicBlock, BlockId, FuncId, LocalId, LocalKind, MirCallee, MirConst,
    MirFunction, MirModule, MirType, Operand, Place, Projection, Rvalue, StatementKind,
    TerminatorKind,
};
use crate::passes::arc_elaborate::takes_claim;
use crate::passes::borrow::{changes_borrowed, changes_local};
use crate::pretty::format_place;

/// The locals that keep the value of each borrower alive. A borrower without
/// an entry has none.
type State = BTreeMap<LocalId, BTreeSet<LocalId>>;

/// A call through a pointer hands its arguments over. One through a table or a
/// closure lends the receiver or the environment, and hands over the rest.
pub(super) fn check_entries(module: &MirModule, report: &mut Reporter<'_>) {
    let hooks = module.classes.iter().filter_map(|c| c.drop_fn.as_ref());
    // The runtime lends the keys that it hashes and compares. A callback that
    // owns its parameters takes a claim of its own first.
    let mut pointers: BTreeSet<_> = hooks.copied().collect();
    pointers.extend(module.entry_fn);
    let mut point = |op: &Operand| {
        if let Operand::Const(MirConst::FnPtr(id)) = op {
            pointers.insert(*id);
        }
    };
    let methods = module.witness_tables.iter().flat_map(|t| &t.methods);
    let mut unnamed: BTreeSet<_> = methods.copied().collect();
    for block in module.functions.iter().flat_map(|func| &func.blocks) {
        for stmt in &block.statements {
            stmt.kind.for_each_operand(&mut point);
            if let StatementKind::Assign {
                value: Rvalue::AllocClosure { func, .. },
                ..
            } = &stmt.kind
            {
                unnamed.insert(*func);
            }
        }
        if let Some(term) = &block.terminator {
            term.kind.for_each_operand(&mut point);
        }
    }
    let mut expect = |id: &FuncId, lent: &dyn Fn(&MirFunction, usize) -> bool, caller: &str| {
        let Some(func) = module.function(*id) else {
            return;
        };
        for (index, &param) in func.params.iter().enumerate() {
            if !func.owns_claim(module, param) && !func.is_borrowed(param)
                || func.borrowed_params.contains(&param)
                || lent(func, index) == func.is_borrowed(param)
            {
                continue;
            }
            let (does, wants) = if func.is_borrowed(param) {
                ("borrows", "hands it over")
            } else {
                ("owns", "lends it")
            };
            report.error(
                VerifyErrorKind::InvalidBorrow { local: param },
                format!("`{}` {does} {param}, but {caller} {wants}", func.symbol),
            );
        }
    };
    for id in &pointers {
        expect(id, &|_, _| false, "a caller that only has its address");
    }
    for id in &unnamed {
        let lent = |_: &MirFunction, index| module.lends_receivers && index == 0;
        expect(id, &lent, "a call through a table or a closure");
    }
}

/// The function that runs instead of a body whose task has to stop gets the
/// same arguments. If the two disagree on who owns one, it is released twice
/// or never.
pub(super) fn check_stops(module: &MirModule, report: &mut Reporter<'_>) {
    for func in &module.functions {
        let Some(stop) = func.stop.and_then(|id| module.function(id)) else {
            continue;
        };
        for (&param, &same) in func.params.iter().zip(&stop.params) {
            if func.is_borrowed(param) != stop.is_borrowed(same) {
                report.error(
                    VerifyErrorKind::InvalidBorrow { local: param },
                    format!(
                        "`{}` and `{}` disagree on who owns {param}",
                        func.symbol, stop.symbol
                    ),
                );
            }
        }
    }
}

pub(super) fn check(module: &MirModule, func: &MirFunction, report: &mut Reporter<'_>) {
    let borrows = func.locals.iter().any(|decl| decl.is_borrowed);
    let lends = func.blocks.iter().any(|block| {
        matches!(block.terminator.as_ref().map(|t| &t.kind),
            Some(TerminatorKind::Call { callee, .. })
                if module.lends_receivers || known_callee(module, func, callee)
                    .is_some_and(|f| f.params.iter().any(|&p| f.is_borrowed(p))))
    });
    let mut checker = Checker {
        module,
        func,
        state: State::new(),
        retained: Vec::new(),
        report: None,
    };
    checker.report = Some(report);
    checker.declarations();
    if !borrows && !lends {
        return;
    }
    let report = checker.report.take();

    let mut entries: Vec<Option<State>> = vec![None; func.blocks.len()];
    entries[BlockId::ENTRY.index()] = Some(State::new());
    let mut queued = vec![false; func.blocks.len()];
    queued[BlockId::ENTRY.index()] = true;
    let mut pending = VecDeque::from([BlockId::ENTRY]);
    while let Some(bb) = pending.pop_front() {
        queued[bb.index()] = false;
        let Some(state) = &entries[bb.index()] else {
            continue;
        };
        checker.state = state.clone();
        let block = &func.blocks[bb.index()];
        checker.block(block);
        for next in block.terminator.iter().flat_map(|t| t.kind.successors()) {
            let changed = match &mut entries[next.index()] {
                slot @ None => {
                    *slot = Some(checker.state.clone());
                    true
                }
                Some(entry) => join(entry, &checker.state),
            };
            if changed && !queued[next.index()] {
                queued[next.index()] = true;
                pending.push_back(next);
            }
        }
    }
    checker.report = report;
    for (block, entry) in func.blocks.iter().zip(entries) {
        if let Some(state) = entry {
            checker.state = state;
            checker.block(block);
        }
    }
}

/// Every path has to leave a borrower with a holder, and each of the holders
/// of any path has to stay.
fn join(entry: &mut State, incoming: &State) -> bool {
    let before: usize = entry.values().map(BTreeSet::len).sum();
    let count = entry.len();
    entry.retain(|local, _| incoming.contains_key(local));
    let mut changed = entry.len() != count;
    for (local, holders) in entry.iter_mut() {
        holders.extend(&incoming[local]);
    }
    changed |= entry.values().map(BTreeSet::len).sum::<usize>() != before;
    changed
}

struct Checker<'a, 'r, 'f> {
    module: &'a MirModule,
    func: &'a MirFunction,
    state: State,
    /// Claims made in this block that no instruction has taken yet.
    retained: Vec<Place>,
    /// Absent until the state at the start of every block is known.
    report: Option<&'r mut Reporter<'f>>,
}

impl Checker<'_, '_, '_> {
    fn reject(&mut self, local: LocalId, message: impl FnOnce() -> String) {
        if let Some(report) = &mut self.report {
            report.error(VerifyErrorKind::InvalidBorrow { local }, message());
        }
    }

    fn declarations(&mut self) {
        for (index, decl) in self.func.locals.iter().enumerate() {
            let local = LocalId::new(index as u32);
            if !decl.is_borrowed {
                continue;
            }
            let allowed = matches!(
                decl.kind,
                LocalKind::Param | LocalKind::User | LocalKind::Temp
            );
            if !allowed || decl.is_weak || self.func.borrowed_params.contains(&local) {
                self.reject(local, || format!("{local} cannot be borrowed"));
            }
            if decl.kind == LocalKind::Param && self.func.actor_guard.is_some() {
                self.reject(local, || {
                    format!(
                        "actor method borrows {local}, but has to keep it until the next task wakes"
                    )
                });
            }
            if self
                .func
                .exit_actions
                .iter()
                .any(|action| action.resource_local == Some(local))
            {
                self.reject(local, || {
                    format!("a cleanup has to own its resource {local}")
                });
            }
        }
        for block in &self.func.blocks {
            for (index, stmt) in block.statements.iter().enumerate() {
                if let Some(report) = &mut self.report {
                    report.at(block.id, Some(index), stmt.span);
                }
                if let StatementKind::Assign { dest, .. } = &stmt.kind {
                    self.fixed_field(dest);
                }
            }
        }
    }

    /// Others can borrow from a `let` field, so nothing may write to one.
    fn fixed_field(&mut self, dest: &Place) {
        let object = dest
            .projections
            .iter()
            .rposition(|step| matches!(step, Projection::ClassField(_)));
        let Some(at) = object else { return };
        let owner = Place {
            local: dest.local,
            projections: dest.projections[..at].to_vec(),
        };
        if let (Projection::ClassField(field), Some(MirType::Class(id))) = (
            dest.projections[at],
            self.module.place_ty_ref(self.func, &owner),
        ) && self
            .module
            .class_def(*id)
            .is_some_and(|class| class.is_fixed(field))
        {
            self.reject(dest.local, || {
                format!("write to `{}`, which is a `let` field", format_place(dest))
            });
        }
    }

    fn block(&mut self, block: &BasicBlock) {
        self.retained.clear();
        for (index, stmt) in block.statements.iter().enumerate() {
            if let Some(report) = &mut self.report {
                report.at(block.id, Some(index), stmt.span);
            }
            // `old = o.f; o.f = new` moves the claim of a field into `old`.
            let next = block.statements.get(index + 1).map(|stmt| &stmt.kind);
            if let StatementKind::Assign {
                dest,
                value: Rvalue::Use(Operand::Copy(field)),
            } = &stmt.kind
                && matches!(next, Some(StatementKind::Assign { dest, .. }) if dest == field)
                && !changes_local(field)
                && dest.whole().is_some_and(|id| !self.func.is_borrowed(id))
                && !self.retained.contains(field)
            {
                self.read(field);
                self.lose(dest.local);
                continue;
            }
            self.statement(&stmt.kind);
        }
        if let Some(term) = &block.terminator {
            if let Some(report) = &mut self.report {
                report.at(block.id, None, term.span);
            }
            self.terminator(&term.kind);
        }
    }

    fn statement(&mut self, stmt: &StatementKind) {
        match stmt {
            StatementKind::Assign { dest, value } => {
                value.for_each_place(|place| self.read(place));
                if let Rvalue::IsUnique(place) = value
                    && self.func.is_borrowed(place.local)
                {
                    self.reject(place.local, || {
                        format!("a count of one says nothing about borrowed {}", place.local)
                    });
                }
                if let Rvalue::Take(place) = value {
                    if self.func.is_borrowed(place.local) {
                        self.reject(place.local, || {
                            format!("take a part of borrowed {}", place.local)
                        });
                    }
                    self.lose(place.local);
                }
                if !dest.is_local() {
                    self.read(dest);
                }
                if let Some(local) = dest.whole()
                    && self.func.is_borrowed(local)
                {
                    self.borrow(local, value);
                    return;
                }
                if self.func.is_borrowed(dest.local) && changes_local(dest) {
                    self.reject(dest.local, || format!("write into borrowed {}", dest.local));
                }
                // Storing an element makes the runtime add its own claim.
                let element = dest.is_array_element() && matches!(value, Rvalue::Use(_));
                value.for_each_operand(|op| {
                    if !element || matches!(op, Operand::Move(_)) {
                        self.take(op);
                    }
                });
                if changes_local(dest) {
                    self.lose(dest.local);
                }
            }
            StatementKind::WeakStore { dest, value } => {
                self.read(dest);
                value.place().into_iter().for_each(|place| self.read(place));
                self.take(value);
            }
            StatementKind::RcInc(place) => {
                self.read(place);
                self.retained.push(place.clone());
            }
            StatementKind::RcDec { place, .. } => {
                self.read(place);
                if self.func.is_borrowed(place.local) && changes_local(place) {
                    self.reject(place.local, || {
                        format!("release of borrowed {}", place.local)
                    });
                }
                if changes_local(place) {
                    self.lose(place.local);
                }
            }
            StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
                self.state.remove(local);
                self.lose(*local);
            }
            _ => stmt.for_each_place(|place| self.read(place)),
        }
    }

    fn terminator(&mut self, term: &TerminatorKind) {
        term.for_each_place(|place| self.read(place));
        let TerminatorKind::Call {
            callee,
            args,
            dest,
            handoff,
            ..
        } = term
        else {
            term.for_each_operand(|op| self.take(op));
            return;
        };
        let target = known_callee(self.module, self.func, callee);
        let module = self.module;
        let lent = |index: usize| match callee {
            MirCallee::Direct(_) => {
                target.is_some_and(|f| f.params.get(index).is_some_and(|&p| f.is_borrowed(p)))
            }
            _ => module.lends_receiver(callee, index),
        };
        // The caller also keeps a mutex or an atomic that it passes.
        let storage = |index: usize| {
            target.is_some_and(|f| {
                f.params
                    .get(index)
                    .is_some_and(|param| f.borrowed_params.contains(param))
            })
        };
        let given: BTreeSet<_> = args.iter().filter_map(Operand::moved).collect();
        if let MirCallee::Closure(place) = callee
            && self.module.lends_receivers
        {
            self.lend(&Operand::Copy(place.clone()), &given);
        }
        for (index, arg) in args.iter().enumerate() {
            let place = arg.place();
            if lent(index) {
                self.lend(arg, &given);
            } else if takes_claim(callee, index) && !storage(index) {
                self.take(arg);
            } else if let Some(local) = arg.moved().filter(|&id| self.func.is_borrowed(id)) {
                self.reject(local, || format!("move out of borrowed {local}"));
            }
            if changes_borrowed(callee, index)
                && let Some(place) = place
            {
                if self.func.is_borrowed(place.local) {
                    self.reject(place.local, || {
                        format!("{} is borrowed, and this call writes into it", place.local)
                    });
                }
                self.lose(place.local);
            }
        }
        for site in callee
            .handoff_args(self.module, self.func, args, handoff.as_deref())
            .iter()
        {
            let argument = args.get(site.arg_index).and_then(Operand::place);
            let whole = argument.and_then(Place::whole);
            for local in whole.into_iter().chain(site.aliases.iter().copied()) {
                if self.func.is_borrowed(local) {
                    self.reject(local, || {
                        format!("another task cannot borrow {local} from this one")
                    });
                }
            }
            if lent(site.arg_index) {
                self.reject(
                    self.func.params.first().copied().unwrap_or_default(),
                    || {
                        format!(
                            "argument #{} goes to another task and cannot be lent",
                            site.arg_index
                        )
                    },
                );
            }
        }
        for local in given {
            self.lose(local);
        }
        if let Some(dest) = dest {
            if self.func.is_borrowed(dest.local) && changes_local(dest) {
                self.reject(dest.local, || {
                    format!(
                        "a call returns a claim, which borrowed {} cannot hold",
                        dest.local
                    )
                });
            }
            if changes_local(dest) {
                self.lose(dest.local);
            }
        }
    }

    /// The caller holds a lent argument until the call returns.
    fn lend(&mut self, arg: &Operand, given: &BTreeSet<LocalId>) {
        let place = match arg {
            Operand::Const(_) => return,
            Operand::Move(place) => {
                self.reject(place.local, || {
                    format!("`{}` moves into a borrowed parameter", format_place(place))
                });
                return;
            }
            Operand::Copy(place) => place,
        };
        if !self.counted(place) {
            return;
        }
        if !self.module.place_is_fixed(self.func, place) {
            self.reject(place.local, || {
                format!(
                    "the called function could replace `{}`, which it borrows",
                    format_place(place)
                )
            });
        }
        let mut holders = self.state.get(&place.local).cloned().unwrap_or_default();
        holders.insert(place.local);
        if let Some(local) = holders.intersection(given).next() {
            self.reject(*local, || {
                format!("the call takes {local} and borrows from it")
            });
        }
    }

    /// Read a value into a borrowed local.
    fn borrow(&mut self, local: LocalId, value: &Rvalue) {
        let from = match value {
            Rvalue::Use(Operand::Copy(from)) => from,
            // The program holds a text literal until its end.
            Rvalue::Use(Operand::Const(_)) => {
                self.state.insert(local, BTreeSet::new());
                return;
            }
            Rvalue::Aggregate { kind, operands }
                if !matches!(kind, AggregateKind::Array(_))
                    && operands.iter().all(|op| self.is_free(op)) =>
            {
                self.state.insert(local, BTreeSet::new());
                return;
            }
            _ => {
                self.reject(local, || {
                    format!("borrowed {local} takes a value that nobody else holds")
                });
                return;
            }
        };
        if !self.module.place_is_lendable(self.func, from) {
            self.reject(local, || {
                format!(
                    "{local} borrows `{}`, which can be replaced",
                    format_place(from)
                )
            });
        }
        // A parameter is held by the caller. Another borrower passes its
        // holders on.
        let holders =
            if self.func.is_borrowed(from.local) && !self.func.params.contains(&from.local) {
                match self.state.get(&from.local) {
                    Some(holders) => holders.clone(),
                    None => {
                        self.state.remove(&local);
                        return;
                    }
                }
            } else {
                BTreeSet::from([from.local])
            };
        self.state.insert(local, holders);
    }

    fn is_free(&self, op: &Operand) -> bool {
        match op {
            Operand::Const(_) => true,
            Operand::Copy(place) | Operand::Move(place) => !self.counted(place),
        }
    }

    fn counted(&self, place: &Place) -> bool {
        self.module
            .place_ty_ref(self.func, place)
            .is_some_and(|ty| ty.needs_arc(self.module))
    }

    fn read(&mut self, place: &Place) {
        let local = place.local;
        if self.func.is_borrowed(local)
            && !self.func.params.contains(&local)
            && !self.state.contains_key(&local)
        {
            self.reject(local, || {
                format!("{local} is read after its holder gave the value up")
            });
        }
    }

    /// An instruction takes the claim of an operand.
    fn take(&mut self, op: &Operand) {
        match op {
            Operand::Move(place) => {
                if self.func.is_borrowed(place.local) {
                    self.reject(place.local, || {
                        format!("move out of borrowed {}", place.local)
                    });
                }
                if place.is_local() {
                    self.lose(place.local);
                }
            }
            Operand::Copy(place)
                if self.func.is_borrowed(place.local)
                    && !place.is_array_element()
                    && !self.module.place_is_weak(self.func, place)
                    && self.counted(place) =>
            {
                if let Some(at) = self.retained.iter().position(|made| made == place) {
                    self.retained.swap_remove(at);
                } else {
                    self.reject(place.local, || {
                        format!(
                            "`{}` is kept without a claim of its own",
                            format_place(place)
                        )
                    });
                }
            }
            _ => {}
        }
    }

    fn lose(&mut self, holder: LocalId) {
        self.state.retain(|_, holders| !holders.contains(&holder));
    }
}
