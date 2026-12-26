//! Nobody reads a value after [`Rvalue::Take`] or a call took it.
//!
//! Follow the empty parts along all paths of the elaborated function. A read
//! of such a part, or of a value around it, would find an empty array where
//! the program wrote a full one, and nothing else would notice. Only a
//! release may look at it. The pass that empties parts uses its own analysis
//! of later reads. This check goes forward and shares no code with it.
//!
//! [`StatementKind::Vacated`] says the same of storage whose value goes to the
//! next call. The value in a mutex is not gone with the function, so no path
//! may leave before the closure returns a new one.

use std::collections::{BTreeSet, VecDeque};

use super::{Reporter, VerifyErrorKind};
use crate::ir::{
    BasicBlock, BlockId, LocalId, MirCallee, MirFunction, MirModule, MirType, Operand, Place,
    Projection, Rvalue, StatementKind, TerminatorKind,
};
use crate::pretty::format_place;

#[derive(Clone, Default)]
struct State {
    /// The parts that are empty on some path. None of them contains another.
    empty: BTreeSet<Place>,
    /// On all paths a cancellation from outside waits.
    held: bool,
}

impl State {
    /// The storage of a mutex that is empty.
    fn mutex(&self) -> Option<&Place> {
        self.empty.iter().find(|place| in_object(place))
    }
}

pub(super) fn in_object(place: &Place) -> bool {
    let crosses = |step: &Projection| matches!(step, Projection::ClassField(_));
    place.projections.iter().any(crosses)
}

pub(super) fn check(module: &MirModule, func: &MirFunction, report: &mut Reporter<'_>) {
    if !func.blocks.iter().any(takes) {
        return;
    }
    let mut checker = Checker {
        module,
        func,
        state: State::default(),
        report: None,
    };
    let mut entries: Vec<Option<State>> = vec![None; func.blocks.len()];
    entries[BlockId::ENTRY.index()] = Some(State::default());
    let mut pending = VecDeque::from([BlockId::ENTRY]);
    while let Some(bb) = pending.pop_front() {
        let Some(state) = &entries[bb.index()] else {
            continue;
        };
        checker.state = state.clone();
        checker.block(&func.blocks[bb.index()], |next, state| {
            let changed = match &mut entries[next.index()] {
                slot @ None => {
                    *slot = Some(state.clone());
                    true
                }
                Some(entry) => join(entry, state),
            };
            if changed && !pending.contains(&next) {
                pending.push_back(next);
            }
        });
    }
    checker.report = Some(report);
    for (block, entry) in func.blocks.iter().zip(entries) {
        if let Some(state) = entry {
            checker.state = state;
            checker.block(block, |_, _| {});
        }
    }
}

fn takes(block: &BasicBlock) -> bool {
    block.statements.iter().any(|stmt| {
        matches!(
            stmt.kind,
            StatementKind::Vacated(_)
                | StatementKind::Assign {
                    value: Rvalue::Take(_),
                    ..
                }
        )
    })
}

/// What is empty on one path counts as empty.
fn join(entry: &mut State, incoming: &State) -> bool {
    let mut changed = entry.held && !incoming.held;
    entry.held &= incoming.held;
    for place in &incoming.empty {
        changed |= mark(&mut entry.empty, place.clone());
    }
    changed
}

fn mark(state: &mut BTreeSet<Place>, place: Place) -> bool {
    if state.iter().any(|empty| empty.is_prefix_of(&place)) {
        return false;
    }
    state.retain(|empty| !place.is_prefix_of(empty));
    state.insert(place)
}

struct Checker<'a, 'r, 'f> {
    module: &'a MirModule,
    func: &'a MirFunction,
    state: State,
    /// Absent until the state at the start of every block is known.
    report: Option<&'r mut Reporter<'f>>,
}

impl Checker<'_, '_, '_> {
    /// A read through an object, an enum case or an array reads the handle or
    /// the enum that the local holds.
    fn read(&mut self, place: &Place) {
        for step in &place.projections {
            if let Projection::Index(index) = step {
                self.read(&Place::local(*index));
            }
        }
        let Some(report) = &mut self.report else {
            return;
        };
        let part = place.inline_part();
        let overlaps = |empty: &&Place| empty.is_prefix_of(&part) || part.is_prefix_of(empty);
        if let Some(empty) = self.state.empty.iter().find(overlaps) {
            report.error(
                VerifyErrorKind::ReadAfterTake {
                    place: empty.clone(),
                },
                format!(
                    "`{}` is read after `{}` was taken out of it",
                    format_place(place),
                    format_place(empty)
                ),
            );
        }
    }

    fn write(&mut self, dest: &Place) {
        if !dest.is_inline() {
            self.read(dest);
            return;
        }
        let empty = &mut self.state.empty;
        empty.retain(|empty| !dest.is_prefix_of(empty));
        let around = empty.iter().find(|empty| empty.is_prefix_of(dest));
        let Some(around) = around.cloned() else {
            return;
        };
        // The other parts of the value around it stay empty.
        self.state.empty.remove(&around);
        let mut at = around;
        for step in &dest.projections[at.projections.len()..] {
            for index in 0..self.parts(&at) {
                if Projection::Field(index) != *step {
                    self.state.empty.insert(at.clone().field(index));
                }
            }
            at.projections.push(*step);
        }
    }

    fn parts(&self, place: &Place) -> usize {
        match self.module.place_ty_ref(self.func, place) {
            Some(MirType::Struct(id)) => self.module.struct_def(*id).map_or(0, |d| d.fields.len()),
            Some(MirType::Tuple(items)) => items.len(),
            _ => 0,
        }
    }

    /// The local ends. A mutex that it names does not.
    fn forget(&mut self, local: LocalId) {
        let stays = |empty: &Place| empty.local != local || in_object(empty);
        self.state.empty.retain(stays);
    }

    /// Other tasks go on with a mutex after this function has left.
    fn leaves_mutex(&mut self, how: &str) {
        if let Some(empty) = self.state.mutex()
            && let Some(report) = &mut self.report
        {
            let place = format_place(empty);
            report.error(
                VerifyErrorKind::ReadAfterTake {
                    place: empty.clone(),
                },
                format!("`{place}` stays without a value if {how}"),
            );
        }
    }

    /// A moved local is gone, and so are its empty parts.
    fn moved(&mut self, op: &Operand) {
        if let Some(local) = op.moved() {
            self.forget(local);
        }
    }

    fn block(&mut self, block: &BasicBlock, mut leave: impl FnMut(BlockId, &State)) {
        for (index, stmt) in block.statements.iter().enumerate() {
            if let Some(report) = &mut self.report {
                report.at(block.id, Some(index), stmt.span);
            }
            self.statement(&stmt.kind);
        }
        let Some(term) = &block.terminator else {
            return;
        };
        if let Some(report) = &mut self.report {
            report.at(block.id, None, term.span);
        }
        term.kind.for_each_operand(|op| {
            if let Some(place) = op.place() {
                self.read(place);
            }
        });
        term.kind.for_each_operand(|op| self.moved(op));
        match &term.kind {
            TerminatorKind::Call {
                callee,
                dest,
                ok,
                err,
                cancel,
                ..
            } => {
                if let MirCallee::Closure(place) | MirCallee::FnPtr(place) = callee {
                    self.read(place);
                }
                let stops = |callee: &MirCallee| {
                    !matches!(callee, MirCallee::Runtime(_)) || callee.may_block_or_suspend()
                };
                if !self.state.held && stops(callee) {
                    self.leaves_mutex("a cancellation stops this call");
                }
                // Only the ordinary exit brings a value.
                for next in err.iter().chain(cancel) {
                    leave(*next, &self.state);
                }
                if let Some(dest) = dest {
                    self.write(dest);
                }
                leave(*ok, &self.state);
            }
            TerminatorKind::Return => self.read(&Place::local(LocalId::RETURN_PLACE)),
            TerminatorKind::PropagateError { .. } | TerminatorKind::PropagateCancel => {
                self.leaves_mutex("the function leaves here");
            }
            other => {
                for next in other.successors() {
                    leave(next, &self.state);
                }
            }
        }
    }

    fn statement(&mut self, stmt: &StatementKind) {
        match stmt {
            StatementKind::Assign { dest, value } => self.assign(dest, value),
            // The empty part holds no reference, so there is nothing to count.
            StatementKind::RcInc(place) => {
                if !place.is_inline() {
                    self.read(place);
                }
            }
            StatementKind::RcDec { place, .. } => match place.whole() {
                Some(local) => self.forget(local),
                None if place.is_inline() => {}
                None => self.read(place),
            },
            StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
                self.forget(*local);
            }
            StatementKind::Vacated(place) => {
                mark(&mut self.state.empty, place.clone());
            }
            StatementKind::Filled(place) => self.write(place),
            StatementKind::SetKeyCallback(begins) => self.state.held = *begins,
            _ => stmt.for_each_place(|place| self.read(place)),
        }
    }

    fn assign(&mut self, dest: &Place, value: &Rvalue) {
        if let Rvalue::Use(Operand::Copy(from) | Operand::Move(from)) | Rvalue::Take(from) = value
            && from.is_inline()
            && dest.is_inline()
        {
            // The new value has the same empty parts.
            let same = |empty: &Place| {
                let rest = if empty.is_prefix_of(from) {
                    &[]
                } else if from.is_prefix_of(empty) {
                    &empty.projections[from.projections.len()..]
                } else {
                    return None;
                };
                let mut place = dest.clone();
                place.projections.extend(rest);
                Some(place)
            };
            let copied: Vec<_> = self.state.empty.iter().filter_map(same).collect();
            value.for_each_operand(|op| self.moved(op));
            self.write(dest);
            for place in copied {
                mark(&mut self.state.empty, place);
            }
            if matches!(value, Rvalue::Take(_)) {
                mark(&mut self.state.empty, from.clone());
            }
            return;
        }
        value.for_each_place(|place| self.read(place));
        value.for_each_operand(|op| self.moved(op));
        self.write(dest);
        // Nobody may look at the case around a payload that is gone.
        if let Rvalue::Take(from) = value {
            mark(&mut self.state.empty, from.inline_part());
        }
    }
}
