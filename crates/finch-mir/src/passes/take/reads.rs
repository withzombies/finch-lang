//! Which parts of a local some path reads later.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::rc::Rc;

use crate::ir::{
    BasicBlock, BlockId, LocalId, MirCallee, MirFunction, Operand, Place, Projection, Rvalue,
    StatementKind, TerminatorKind,
};

/// The parts that are read after a point of the function. It only knows the
/// locals that it follows, and says nothing about others.
#[derive(Clone)]
pub(super) struct Reads {
    followed: Rc<[bool]>,
    names: Rc<RefCell<Names>>,
    parts: Parts,
}

/// A number for each part that is read anywhere in the function. A struct can
/// hold thousands, and every block needs to know about all of them.
#[derive(Default)]
struct Names {
    numbers: HashMap<Place, usize>,
    /// The numbers of the parts of each local.
    of_local: HashMap<LocalId, Vec<(usize, Rc<Place>)>>,
}

impl Names {
    fn number(&mut self, place: Place) -> usize {
        if let Some(&number) = self.numbers.get(&place) {
            return number;
        }
        let number = self.numbers.len();
        let parts = self.of_local.entry(place.local).or_default();
        parts.push((number, Rc::new(place.clone())));
        self.numbers.insert(place, number);
        number
    }
}

/// One bit for each number.
#[derive(Clone, Default)]
struct Parts(Vec<u64>);

impl Parts {
    fn contains(&self, number: usize) -> bool {
        let word = self.0.get(number / 64);
        word.is_some_and(|word| word & (1 << (number % 64)) != 0)
    }

    fn insert(&mut self, number: usize) {
        if self.0.len() <= number / 64 {
            self.0.resize(number / 64 + 1, 0);
        }
        self.0[number / 64] |= 1 << (number % 64);
    }

    fn remove(&mut self, number: usize) {
        if let Some(word) = self.0.get_mut(number / 64) {
            *word &= !(1 << (number % 64));
        }
    }

    /// Returns whether anything was new.
    fn add(&mut self, more: &Self) -> bool {
        if self.0.len() < more.0.len() {
            self.0.resize(more.0.len(), 0);
        }
        let mut changed = false;
        for (word, more) in self.0.iter_mut().zip(&more.0) {
            changed |= *more & !*word != 0;
            *word |= more;
        }
        changed
    }
}

/// For each block, what is read after its last statement. Follows `locals`
/// and everything that is copied out of them.
pub(super) fn reads_after(func: &MirFunction, locals: BTreeSet<LocalId>) -> Vec<Reads> {
    let empty = Reads {
        followed: followed(func, locals),
        names: Rc::default(),
        parts: Parts::default(),
    };
    let mut starts = vec![empty.clone(); func.blocks.len()];
    let mut ends = starts.clone();
    let mut before = vec![Vec::new(); func.blocks.len()];
    for block in &func.blocks {
        for next in block.terminator.iter().flat_map(|t| t.kind.successors()) {
            before[next.index()].push(block.id);
        }
    }
    let mut waits = vec![true; func.blocks.len()];
    let mut pending: VecDeque<BlockId> = func.blocks.iter().rev().map(|block| block.id).collect();
    while let Some(id) = pending.pop_front() {
        waits[id.index()] = false;
        let block = &func.blocks[id.index()];
        let end = empty.before_terminator(block, &starts);
        let mut start = end.clone();
        for stmt in block.statements.iter().rev() {
            start.before_statement(&stmt.kind);
        }
        ends[id.index()] = end;
        // More is read at the start of a block with every round, never less.
        if starts[id.index()].parts.add(&start.parts) {
            for &previous in &before[id.index()] {
                if !std::mem::replace(&mut waits[previous.index()], true) {
                    pending.push_back(previous);
                }
            }
        }
    }
    ends
}

fn followed(func: &MirFunction, locals: BTreeSet<LocalId>) -> Rc<[bool]> {
    let mut copies = vec![Vec::new(); func.locals.len()];
    for stmt in func.blocks.iter().flat_map(|block| &block.statements) {
        if let StatementKind::Assign {
            dest,
            value: Rvalue::Use(op),
        } = &stmt.kind
            && let Some(from) = op.place()
        {
            copies[from.local.index()].push(dest.local);
        }
    }
    let mut followed = vec![false; func.locals.len()];
    let mut pending: Vec<_> = locals.into_iter().collect();
    while let Some(local) = pending.pop() {
        if !std::mem::replace(&mut followed[local.index()], true) {
            pending.extend(&copies[local.index()]);
        }
    }
    followed.into()
}

impl Reads {
    /// Is any part of `place`, or a value around it, read later?
    pub(super) fn contains(&self, place: &Place) -> bool {
        !self.overlapping(place).is_empty()
    }

    fn overlapping(&self, place: &Place) -> Vec<Rc<Place>> {
        let names = self.names.borrow();
        let parts = names.of_local.get(&place.local).into_iter().flatten();
        parts
            .filter(|(number, part)| {
                self.parts.contains(*number)
                    && (part.is_prefix_of(place) || place.is_prefix_of(part))
            })
            .map(|(_, part)| Rc::clone(part))
            .collect()
    }

    /// Reading through an object, an enum case or an array reads the handle
    /// or the enum that the local holds.
    fn read(&mut self, place: &Place) {
        for step in &place.projections {
            if let Projection::Index(index) = step {
                self.read(&Place::local(*index));
            }
        }
        if self.followed[place.local.index()] {
            let number = self.names.borrow_mut().number(place.inline_part());
            self.parts.insert(number);
        }
    }

    fn write(&mut self, dest: &Place) {
        if dest.is_inline() {
            let names = self.names.borrow();
            for (number, part) in names.of_local.get(&dest.local).into_iter().flatten() {
                if dest.is_prefix_of(part) {
                    self.parts.remove(*number);
                }
            }
        } else {
            self.read(dest);
        }
    }

    /// Go back over a statement.
    pub(super) fn before_statement(&mut self, stmt: &StatementKind) {
        match stmt {
            StatementKind::Assign {
                dest,
                value: Rvalue::Use(Operand::Copy(from) | Operand::Move(from)),
            } if dest.is_inline() && from.is_inline() => {
                // A copy is read as far as its own parts are.
                let known = self.followed[dest.local.index()];
                let later: Vec<Vec<Projection>> = self
                    .overlapping(dest)
                    .iter()
                    .map(|part| {
                        let rest = part.projections.get(dest.projections.len()..);
                        rest.unwrap_or_default().to_vec()
                    })
                    .collect();
                self.write(dest);
                if !known {
                    self.read(from);
                }
                for rest in later {
                    let mut part = from.clone();
                    part.projections.extend(rest);
                    self.read(&part);
                }
            }
            StatementKind::Assign { dest, value } => {
                self.write(dest);
                value.for_each_place(|place| self.read(place));
            }
            StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
                self.write(&Place::local(*local));
            }
            _ => stmt.for_each_place(|place| self.read(place)),
        }
    }

    /// What is read from the end of the block on. `starts` has the same for
    /// the start of every block.
    fn before_terminator(&self, block: &BasicBlock, starts: &[Self]) -> Self {
        let mut reads = self.clone();
        let Some(term) = block.terminator.as_ref().map(|term| &term.kind) else {
            return reads;
        };
        if let TerminatorKind::Call {
            callee,
            dest,
            ok,
            err,
            cancel,
            ..
        } = term
        {
            // Only the ordinary exit brings a value. The others leave the
            // old one in place.
            reads.parts.clone_from(&starts[ok.index()].parts);
            if let Some(dest) = dest {
                reads.write(dest);
            }
            for next in err.iter().chain(cancel) {
                reads.parts.add(&starts[next.index()].parts);
            }
            if let MirCallee::Closure(place) | MirCallee::FnPtr(place) = callee {
                reads.read(place);
            }
        } else {
            for next in term.successors() {
                reads.parts.add(&starts[next.index()].parts);
            }
        }
        if matches!(term, TerminatorKind::Return) {
            reads.read(&Place::local(LocalId::RETURN_PLACE));
        }
        term.for_each_operand(|op| {
            if let Some(place) = op.place() {
                reads.read(place);
            }
        });
        reads
    }
}
