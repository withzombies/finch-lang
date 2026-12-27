//! What each function does that storage without a value has to care about.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use finch_abi::symbols;
use finch_diagnostics::Span;

use super::Noise;
use super::closures::{Closures, Origin};
use crate::ir::{
    BasicBlock, BlockId, ClassId, FieldDef, FuncId, MirCallee, MirConst, MirFunction, MirModule,
    MirType, Operand, Place, Projection, Rvalue, Statement, StatementKind, Terminator,
    TerminatorKind, VisibleReleases,
};

/// A field of every object of a class.
pub(super) type Field = (ClassId, usize);

/// What one function, or a part of one, does itself.
#[derive(Default, Clone)]
pub(super) struct Facts {
    /// The first thing in the way of any field.
    noise: Option<(Noise, Span)>,
    reads: BTreeMap<Field, Span>,
    /// The functions that it runs, and where.
    runs: BTreeMap<FuncId, Span>,
    /// Closures that it gives to a function, which may call them.
    gives: Vec<Given>,
    /// Closures that it calls, or gives to code that does.
    calls: Vec<(Origin, Span)>,
}

#[derive(Clone)]
struct Given {
    to: FuncId,
    /// Parameters come first, then what a closure captured.
    input: usize,
    closure: Origin,
    at: Span,
}

/// The facts of all functions.
pub(super) struct Program<'a> {
    module: &'a MirModule,
    releases: Releases,
    facts: Vec<Facts>,
    /// Which closures among its inputs each function calls.
    called: Vec<BTreeSet<usize>>,
}

impl<'a> Program<'a> {
    pub(super) fn of(module: &'a MirModule) -> Self {
        let mut program = Self {
            module,
            releases: Releases::of(module),
            facts: Vec::new(),
            called: vec![BTreeSet::new(); module.functions.len()],
        };
        let facts = module.functions.iter().map(|func| program.function(func));
        program.facts = facts.collect();
        program.follow_closures();
        program
    }

    fn function(&self, func: &MirFunction) -> Facts {
        let mut gather = Gather::of(self.module, self, func);
        if func.actor_guard.is_some() {
            gather.noise(Noise::Waits, func.span);
        }
        if !func.exit_actions.is_empty() {
            gather.noise(Noise::Cleanup, func.span);
        }
        // A cancellation cannot begin here, and no call here can fail. So the
        // code behind these exits does not run.
        let mut seen = BTreeSet::new();
        let mut pending = vec![BlockId::ENTRY];
        while let Some(at) = pending.pop() {
            if seen.insert(at)
                && let Some(block) = func.block(at)
                && let Some(term) = &block.terminator
            {
                gather.block(block);
                pending.extend(ordinary_exits(&term.kind));
            }
        }
        gather.finish()
    }

    /// A function calls a closure too if it gives the closure to one that does.
    fn follow_closures(&mut self) {
        for (called, facts) in self.called.iter_mut().zip(&self.facts) {
            let own = facts.calls.iter().flat_map(|(origin, _)| &origin.inputs);
            called.extend(own);
        }
        let mut changed = true;
        while changed {
            changed = false;
            for (index, facts) in self.facts.iter().enumerate() {
                for given in &facts.gives {
                    if self.calls_input(given) {
                        for input in &given.closure.inputs {
                            changed |= self.called[index].insert(*input);
                        }
                    }
                }
            }
        }
    }

    fn calls_input(&self, given: &Given) -> bool {
        let called = self.called.get(given.to.index());
        called.is_none_or(|called| called.contains(&given.input))
    }

    /// Whether the runtime, which knows nothing about closures inside of its
    /// arguments, can call one of these.
    fn takes_closures(&self, body: FuncId) -> bool {
        let params = self.module.function(body).map_or(0, |f| f.params.len());
        let called = self.called.get(body.index());
        called.is_none_or(|called| called.iter().any(|input| *input < params))
    }

    /// The first thing that keeps `fields` from giving up their values while
    /// `start` runs. `made` has what the closures of the same function captured.
    pub(super) fn search(
        &self,
        start: &Facts,
        made: &Facts,
        fields: &BTreeSet<Field>,
    ) -> Option<(Noise, Span)> {
        let mut seen = BTreeSet::new();
        let mut pending = Vec::new();
        // Only what is known here. A function gets its inputs from a caller,
        // but nobody looks at the callers of the function that asks.
        let called = start.calls.iter().map(|(origin, at)| (origin, *at));
        let given = start.gives.iter().filter(|given| self.calls_input(given));
        let mut own = called.chain(given.map(|given| (&given.closure, given.at)));
        if let Some((_, at)) = own.find(|(origin, _)| !origin.inputs.is_empty()) {
            return Some((Noise::Closure, at));
        }
        if let Some(found) = self.visit(start, fields, &mut pending) {
            return Some(found);
        }
        while let Some((next, at)) = pending.pop() {
            if !seen.insert(next) {
                continue;
            }
            let Some(facts) = self.facts.get(next.index()) else {
                return Some((Noise::Foreign, at));
            };
            let captured = made.gives.iter().filter(|given| given.to == next);
            for given in captured.filter(|given| self.calls_input(given)) {
                if given.closure.is_unknown || !given.closure.inputs.is_empty() {
                    return Some((Noise::Closure, given.at));
                }
                let bodies = given.closure.bodies.iter();
                pending.extend(bodies.map(|body| (*body, given.at)));
            }
            if let Some(found) = self.visit(facts, fields, &mut pending) {
                return Some(found);
            }
        }
        None
    }

    fn visit(
        &self,
        facts: &Facts,
        fields: &BTreeSet<Field>,
        pending: &mut Vec<(FuncId, Span)>,
    ) -> Option<(Noise, Span)> {
        if facts.noise.is_some() {
            return facts.noise;
        }
        if let Some(at) = fields.iter().find_map(|field| facts.reads.get(field)) {
            return Some((Noise::Reads, *at));
        }
        pending.extend(facts.runs.iter().map(|(id, at)| (*id, *at)));
        for (origin, at) in &facts.calls {
            if origin.is_unknown || origin.bodies.iter().any(|body| self.takes_closures(*body)) {
                return Some((Noise::Closure, *at));
            }
            pending.extend(origin.bodies.iter().map(|body| (*body, *at)));
        }
        for given in facts.gives.iter().filter(|given| self.calls_input(given)) {
            if given.closure.is_unknown {
                return Some((Noise::Closure, given.at));
            }
            // The function that gets them calls them, and gives them no
            // closure that it does not know.
            pending.extend(given.closure.bodies.iter().map(|body| (*body, given.at)));
        }
        None
    }
}

/// Collects the facts of a function, block by block.
pub(super) struct Gather<'a> {
    module: &'a MirModule,
    func: &'a MirFunction,
    closures: Closures<'a>,
    facts: Facts,
}

impl<'a> Gather<'a> {
    pub(super) fn of(module: &'a MirModule, program: &Program<'_>, func: &'a MirFunction) -> Self {
        let mut facts = Facts::default();
        // Any value of the function can end anywhere in it.
        for decl in &func.locals {
            for drop in program.releases.drops(module, &decl.ty).iter() {
                facts.runs.entry(*drop).or_insert(decl.span);
            }
        }
        Self {
            module,
            func,
            closures: Closures::of(module, func),
            facts,
        }
    }

    pub(super) fn finish(self) -> Facts {
        self.facts
    }

    /// What every closure of the function captures, wherever it is made.
    pub(super) fn made(
        module: &'a MirModule,
        program: &Program<'_>,
        func: &'a MirFunction,
    ) -> Facts {
        let mut all = Self::of(module, program, func);
        for stmt in func.blocks.iter().flat_map(|block| &block.statements) {
            all.statement(stmt, false);
        }
        all.facts
    }

    pub(super) fn noise(&mut self, noise: Noise, at: Span) {
        self.facts.noise.get_or_insert((noise, at));
    }

    fn block(&mut self, block: &BasicBlock) {
        for stmt in &block.statements {
            self.statement(stmt, true);
        }
        if let Some(term) = &block.terminator {
            self.terminator(term, true);
        }
    }

    pub(super) fn read(&mut self, place: &Place, at: Span) {
        for_each_field(self.module, self.func, place, |field| {
            self.facts.reads.entry(field).or_insert(at);
        });
    }

    pub(super) fn statement(&mut self, stmt: &Statement, reads: bool) {
        if reads {
            stmt.kind
                .for_each_place(|place| self.read(place, stmt.span));
        }
        if let StatementKind::Assign { value, .. } = &stmt.kind {
            self.value(value, stmt.span);
        }
    }

    /// A new closure can call what it captures.
    pub(super) fn value(&mut self, value: &Rvalue, at: Span) {
        if let Rvalue::AllocClosure { func, captures } = value {
            let params = self.module.function(*func).map_or(0, |f| f.params.len());
            self.give(*func, params, captures, at);
        }
    }

    fn give(&mut self, to: FuncId, first: usize, args: &[Operand], at: Span) {
        for (index, arg) in args.iter().enumerate() {
            if let Some(closure) = self.closures.operand(arg) {
                self.facts.gives.push(Given {
                    to,
                    input: first + index,
                    closure,
                    at,
                });
            }
        }
    }

    pub(super) fn terminator(&mut self, term: &Terminator, reads: bool) {
        let at = term.span;
        if reads {
            term.kind.for_each_place(|place| self.read(place, at));
        }
        match &term.kind {
            TerminatorKind::PropagateError { .. } | TerminatorKind::PropagateCancel => {
                self.noise(Noise::Fails, at);
            }
            TerminatorKind::Call {
                callee, args, err, ..
            } => {
                if err.is_some() {
                    self.noise(Noise::Fails, at);
                }
                self.call(callee, args, at);
            }
            _ => {}
        }
    }

    fn call(&mut self, callee: &MirCallee, args: &[Operand], at: Span) {
        let method = |table, slot: usize| {
            let table = self.module.witness_table(table)?;
            table.methods.get(slot).copied()
        };
        let known = match callee {
            MirCallee::Direct(id) => Some(*id),
            MirCallee::Witness { table, slot } => method(*table, *slot),
            _ => None,
        };
        if let Some(id) = known {
            self.facts.runs.entry(id).or_insert(at);
            self.give(id, 0, args, at);
            return;
        }
        match callee {
            MirCallee::Runtime(_) | MirCallee::Builtin(_) => self.runtime(callee, args, at),
            MirCallee::Closure(place) => {
                self.facts.calls.push((self.closures.place(place), at));
                let given = args.iter().filter_map(|arg| self.closures.operand(arg));
                self.facts.calls.extend(given.map(|origin| (origin, at)));
            }
            MirCallee::FnPtr(_) => self.noise(Noise::Closure, at),
            MirCallee::DynamicWitness { .. } => self.noise(Noise::TraitObject, at),
            MirCallee::Direct(_) | MirCallee::Witness { .. } | MirCallee::Foreign(_) => {
                self.noise(Noise::Foreign, at);
            }
        }
    }

    fn runtime(&mut self, callee: &MirCallee, args: &[Operand], at: Span) {
        // The check in a loop finds no cancellation while they are held back.
        // A loop ends its own scope, which waits for children only, and
        // starting one counts as a wait.
        let harmless = [symbols::RT_POLL_CHECK, symbols::RT_SCOPE_DRAIN];
        let name = callee.runtime_name();
        if callee.may_block_or_suspend() && !name.is_some_and(|name| harmless.contains(&name)) {
            self.noise(Noise::Waits, at);
        }
        for arg in args {
            if matches!(arg, Operand::Const(MirConst::FnPtr(_))) {
                self.noise(Noise::Closure, at);
            }
            // The runtime can call any closure that it gets.
            if let Some(origin) = self.closures.operand(arg) {
                self.facts.calls.push((origin, at));
            }
            // It compares the keys of a dictionary with their own methods.
            if let Some(MirType::Dict(key, _) | MirType::Set(key)) =
                self.module.operand_ty(self.func, arg)
                && let Some(&(hash, equals)) = self.module.key_callbacks.get(&*key)
            {
                self.facts.runs.entry(hash).or_insert(at);
                self.facts.runs.entry(equals).or_insert(at);
            }
        }
    }
}

/// Where the code goes on if nothing fails and nobody cancels.
pub(super) fn ordinary_exits(term: &TerminatorKind) -> Vec<BlockId> {
    match term {
        TerminatorKind::Call { ok, .. } => vec![*ok],
        other => other.successors(),
    }
}

/// Whether the function ends here and its caller goes on.
pub(super) const fn leaves(term: &TerminatorKind) -> bool {
    matches!(
        term,
        TerminatorKind::Return
            | TerminatorKind::PropagateError { .. }
            | TerminatorKind::PropagateCancel
    )
}

/// The field of the object closest to `place`.
pub(super) fn field(module: &MirModule, func: &MirFunction, place: &Place) -> Option<Field> {
    let mut last = None;
    for_each_field(module, func, place, |field| last = Some(field));
    last
}

/// Every field of an object on the way to `place`.
fn for_each_field(
    module: &MirModule,
    func: &MirFunction,
    place: &Place,
    mut found: impl FnMut(Field),
) {
    for (steps, step) in place.projections.iter().enumerate() {
        if let Projection::ClassField(index) = step {
            let object = Place {
                local: place.local,
                projections: place.projections[..steps].to_vec(),
            };
            if let Some(MirType::Class(id)) = module.place_ty_ref(func, &object) {
                found((*id, *index));
            }
        }
    }
}

/// Which `drop` methods run when a value ends.
struct Releases {
    visible: VisibleReleases,
    all: Rc<BTreeSet<FuncId>>,
    known: std::cell::RefCell<HashMap<MirType, Rc<BTreeSet<FuncId>>>>,
}

impl Releases {
    fn of(module: &MirModule) -> Self {
        Self {
            visible: VisibleReleases::of(module, &module.functions),
            all: Rc::new(module.classes.iter().filter_map(|c| c.drop_fn).collect()),
            known: std::cell::RefCell::default(),
        }
    }

    fn drops(&self, module: &MirModule, ty: &MirType) -> Rc<BTreeSet<FuncId>> {
        if self.all.is_empty() || !self.visible.contains(ty) {
            return Rc::default();
        }
        if let Some(found) = self.known.borrow().get(ty) {
            return Rc::clone(found);
        }
        let found = find_drops(module, ty).map_or_else(|| Rc::clone(&self.all), Rc::new);
        self.known
            .borrow_mut()
            .insert(ty.clone(), Rc::clone(&found));
        found
    }
}

/// The `drop` methods of everything that a value can own, or nothing if the
/// type does not tell what that is. Types can contain each other.
fn find_drops(module: &MirModule, ty: &MirType) -> Option<BTreeSet<FuncId>> {
    use crate::ir::ClassKind::{Actor, ClosureEnv, MutexStorage, User};
    let strong = |fields: &'_ [FieldDef]| -> Vec<MirType> {
        let fields = fields.iter().filter(|field| !field.is_weak);
        fields.map(|field| field.ty.clone()).collect()
    };
    let mut found = BTreeSet::new();
    let mut seen = HashSet::new();
    let mut pending = vec![ty.clone()];
    while let Some(ty) = pending.pop() {
        if !seen.insert(ty.clone()) {
            continue;
        }
        match ty {
            MirType::Void
            | MirType::Bool
            | MirType::Int { .. }
            | MirType::Float64
            | MirType::String
            | MirType::FnPtr { .. }
            | MirType::RawPtr => {}
            MirType::Array(item) | MirType::Set(item) => pending.push(*item),
            MirType::Dict(key, value) => pending.extend([*key, *value]),
            MirType::Tuple(items) => pending.extend(items),
            MirType::Struct(id) => pending.extend(strong(&module.struct_def(id)?.fields)),
            MirType::Enum(id) => {
                let variants = module.enum_def(id)?.variants.iter();
                pending.extend(variants.flat_map(|variant| variant.fields.clone()));
            }
            MirType::Class(id) => {
                let class = module.class_def(id)?;
                if !matches!(class.kind, User | Actor | ClosureEnv | MutexStorage) {
                    return None;
                }
                found.extend(class.drop_fn);
                pending.extend(strong(&class.fields));
            }
            MirType::Closure { .. }
            | MirType::Existential { .. }
            | MirType::Stream(_)
            | MirType::OpaqueHandle(_) => return None,
        }
    }
    Some(found)
}
